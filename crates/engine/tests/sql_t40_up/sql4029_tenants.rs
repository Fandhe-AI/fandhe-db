//! 3 テナント（alice・bob・carol）の世界で、他テナントの同名の SCHEMA・表・索引の有無が、SCHEMA 配下の索引・
//! `DROP TABLE`・`ALTER TABLE` の各入口の応答に現れないことの固定（SQL-80・TABLE-27 のポインタ、Issue #4029。
//! 設計記録: `docs/design/explicit-transaction.md`「#4029 の実装記録」）。

use crate::sql3737_common::copy_in;
use crate::sql3746_common::{shown, tx_as, tx_ok};
use crate::sql4029_common::*;
use crate::sql4029_entries::COPY_NEW;

/// alice の 1 つの DDL を各入口（簡易・拡張・暗黙 Tx・COPY の後・autocommit）で流した応答と確定後の状態。
/// `others` は bob・carol の世界の有無。
fn alice_responses(others: bool, sql: &str) -> Vec<String> {
    let mut out = Vec::new();
    for entry in [Entry::Simple, Entry::Ext] {
        let (core, _g) = world("sql4029-ten", others);
        let (mut session, mut txn) = begin_alice(&core);
        let r = run_stmt(&core, &mut session, &mut txn, entry, sql, None);
        out.push(shown_tx(&r, &txn));
        out.push(shown(&tx_as(
            &core,
            "alice",
            &mut session,
            &mut txn,
            "COMMIT",
        )));
        out.push(state(&core, "alice"));
    }
    let (core, _g) = world("sql4029-ten-i", others);
    out.push(format!("{:?}", implicit(&core, &[sql], None)));
    out.push(format!(
        "{:?}",
        implicit(&core, &[sql, "SELECT id FROM s.t"], None)
    ));
    out.push(state(&core, "alice"));
    let (core, _g) = world("sql4029-ten-c", others);
    let (mut session, mut txn) = begin_alice(&core);
    out.push(copy_in(&core, "alice", &mut session, &mut txn, COPY_NEW));
    let r = tx_as(&core, "alice", &mut session, &mut txn, sql);
    out.push(shown_tx(&r, &txn));
    let _ = tx_as(&core, "alice", &mut session, &mut txn, "COMMIT");
    out.push(state(&core, "alice"));
    let (core, _g) = world("sql4029-ten-a", others);
    out.push(shown(&auto_as(&core, "alice", sql)));
    out
}

/// alice が持つ SCHEMA・表・索引を指す DDL の応答は、bob・carol が同名を持つかどうかで変わらない。
#[test]
fn responses_do_not_depend_on_other_tenants_objects() {
    for d in DDLS {
        assert_eq!(
            alice_responses(true, d.sql),
            alice_responses(false, d.sql),
            "{}",
            d.name
        );
    }
}

/// alice が自分に無い名前（bob だけが持つ SCHEMA `bobonly`）を指す DDL の応答は、他テナントの有無で変わらず、
/// 文言に他テナントの名前（`bob`・`carol`）を含まない。
#[test]
fn absent_names_look_the_same_whether_or_not_others_have_them() {
    let forms = [
        "DROP TABLE bobonly.t",
        "DROP TABLE IF EXISTS bobonly.t",
        "CREATE INDEX x ON bobonly.t (id)",
        "CREATE UNIQUE INDEX x ON bobonly.t (id)",
        "DROP INDEX bobonly.i",
        "ALTER TABLE bobonly.t ADD COLUMN c INTEGER",
    ];
    for sql in forms {
        let with = alice_responses(true, sql);
        let without = alice_responses(false, sql);
        assert_eq!(with, without, "{sql}");
        for line in &with {
            for name in ["bob ", "carol", "bob,", "bob\""] {
                assert!(!line.contains(name), "{sql}: {line}");
            }
        }
    }
}

/// alice の DDL を確定させても、bob・carol の行・列・索引・`public.t` は変わらない。未コミットの間も見えない。
#[test]
fn committing_alice_ddl_leaves_other_tenants_untouched() {
    let (fresh, _gf) = world("sql4029-ten-fresh", true);
    let bob_ids = ids_of(&fresh, "bob", "s.t");
    let want_bob = state(&fresh, "bob");
    let want_carol = state(&fresh, "carol");
    for d in DDLS {
        for entry in [Entry::Simple, Entry::Ext] {
            let (core, _g) = world("sql4029-ten-iso", true);
            let (mut session, mut txn) = begin_alice(&core);
            run_stmt(&core, &mut session, &mut txn, entry, d.sql, None).expect(d.sql);
            assert_eq!(ids_of(&core, "bob", "s.t"), bob_ids, "{}", d.name);
            tx_ok(&core, &mut session, &mut txn, "COMMIT");
            assert_eq!(state(&core, "bob"), want_bob, "{} {entry:?}", d.name);
            assert_eq!(state(&core, "carol"), want_carol, "{} {entry:?}", d.name);
        }
    }
}
