//! 3 テナント（alice・bob・carol）の境界の固定（SQL-80 のポインタ、Issue #3826。設計記録:
//! `docs/design/explicit-transaction.md`「#3826 の実装記録」）。他テナントの行・SCHEMA・同名オブジェクトの有無で、
//! alice の応答・確定後の状態が変わらない。未コミットの定義は他セッション・他テナントに見えない。

use crate::sql3746_common::{shown, tx_ok};
use crate::sql3826_common::*;

/// 他テナントの行・SCHEMA の有無で、各ケースの alice の応答と確定後の状態が変わらない。
#[test]
fn responses_do_not_depend_on_other_tenants_objects() {
    for case in CASES {
        for entry in [Entry::Simple, Entry::Ext] {
            let with = observe(case, entry, true, "sql3826-t1", true);
            let without = observe(case, entry, true, "sql3826-t2", false);
            assert_eq!(with, without, "{} {entry:?}", case.0);
            for secret in ["777", "bobonly", "carol", "1001", "2001"] {
                assert!(!with.join("|").contains(secret), "{}: {secret}", case.0);
            }
        }
    }
}

/// 他テナントの SCHEMA を本文が指す形は、誰も持たない世界と同じ結果・文言になる。
#[test]
fn other_tenants_schema_looks_absent() {
    let forms = [
        "CREATE VIEW x (a) AS SELECT id FROM bobonly.t",
        "CREATE OR REPLACE VIEW v AS SELECT id, n FROM bobonly.t",
    ];
    for form in forms {
        let run = |others: bool, label: &str| {
            let (core, _g) = world(label, others);
            let (mut s, mut txn) = begin_alice(&core);
            tx_ok(&core, &mut s, &mut txn, "CREATE SEQUENCE zz");
            let r = run_stmt(&core, &mut s, &mut txn, Entry::Simple, form, None);
            shown_tx(&r, &txn)
        };
        let (a, b) = (run(true, "sql3826-s1"), run(false, "sql3826-s2"));
        assert_eq!(a, b, "{form}");
        assert!(a.starts_with("3F000") || a.starts_with("42P01"), "{a}");
        assert!(!a.contains("777"), "{a}");
    }
}

/// 未コミットのビュー定義は、同じテナントの別セッションにも他テナントにも見えず、COMMIT 後は他テナントが自分の行だけを読む。
#[test]
fn uncommitted_definition_is_invisible_and_rows_stay_per_tenant() {
    let (core, _g) = world("sql3826-inv", true);
    let (mut s, mut txn) = begin_alice(&core);
    tx_ok(
        &core,
        &mut s,
        &mut txn,
        "CREATE VIEW base1 AS SELECT id, n FROM t",
    );
    tx_ok(
        &core,
        &mut s,
        &mut txn,
        "CREATE VIEW x (a, b) AS SELECT id, n FROM base1 WHERE n > 0 WITH CHECK OPTION",
    );
    for who in ["alice", "bob", "carol"] {
        for name in ["x", "base1"] {
            let r = shown(&auto_as(&core, who, &format!("SELECT * FROM {name}")));
            assert!(r.starts_with("42P01: "), "{who} {name}: {r}");
        }
    }
    tx_ok(&core, &mut s, &mut txn, "COMMIT");
    for (who, want) in [
        ("alice", "1;2"),
        ("bob", "1001;1002"),
        ("carol", "2001;2002"),
    ] {
        match auto_as(&core, who, "SELECT a FROM x ORDER BY a") {
            Ok(engine::sql::SqlOutcome::Query(q)) => {
                assert_eq!(crate::sql3737_common::rows_text(&q), want, "{who}")
            }
            other => panic!("{who}: {other:?}"),
        }
    }
    assert_eq!(ids_of(&core, "bob", "t"), Ok(vec![1001, 1002]));
    assert_eq!(ids_of(&core, "carol", "t"), Ok(vec![2001, 2002]));
}
