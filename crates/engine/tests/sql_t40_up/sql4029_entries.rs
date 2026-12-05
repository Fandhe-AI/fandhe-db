//! SCHEMA 配下の索引・`DROP TABLE`・`ALTER TABLE` の入口別の固定（SQL-80・TABLE-27 のポインタ、Issue #4029。
//! 設計記録: `docs/design/explicit-transaction.md`「#4029 の実装記録」）。オラクルは同じ DDL を autocommit で確定させた世界。

use crate::sql3737_common::copy_in;
use crate::sql3746_common::{shown, tx_as, tx_ok};
use crate::sql4029_common::*;

pub(crate) const COPY_NEW: &str = "COPY s.t (id, body) FROM STDIN\n50\tn50\n51\tn51\n";
pub(crate) const COPY_DUP: &str = "COPY s.t (id, body) FROM STDIN\n50\tb1\n51\tb1\n";

/// DDL 自体の結果と確定後の状態が、入口（簡易・拡張・暗黙 Tx）によらず autocommit と一致する。
#[test]
fn ddl_itself_matches_autocommit_for_every_entry() {
    for d in DDLS {
        let (oracle, _g) = world("sql4029-ddl-o", false);
        let want_r = shown(&auto_as(&oracle, "alice", d.sql));
        let want_s = state(&oracle, "alice");
        assert!(want_r.starts_with("ok"), "{}: {want_r}", d.name);
        for entry in [Entry::Simple, Entry::Ext] {
            let (core, _g) = world("sql4029-ddl-t", false);
            let (mut session, mut txn) = begin_alice(&core);
            let r = run_stmt(&core, &mut session, &mut txn, entry, d.sql, None);
            assert_eq!(shown(&r), want_r, "{} {entry:?}", d.name);
            tx_ok(&core, &mut session, &mut txn, "COMMIT");
            assert_eq!(state(&core, "alice"), want_s, "{} {entry:?}", d.name);
        }
        // 暗黙 Tx（複数文メッセージ）。
        let (core, _g) = world("sql4029-ddl-i", false);
        implicit(
            &core,
            &[d.sql, "SELECT id FROM s.public_nosuch_probe"],
            None,
        )
        .unwrap_err();
        assert_eq!(
            state(&core, "alice"),
            state(&world("sql4029-ddl-i0", false).0, "alice"),
            "{}: failed implicit message leaves nothing",
            d.name
        );
        let (core, _g) = world("sql4029-ddl-i2", false);
        implicit(&core, &[d.sql], None).unwrap_or_else(|e| panic!("{}: {e}", d.name));
        assert_eq!(state(&core, "alice"), want_s, "{} implicit", d.name);
    }
}

/// `ROLLBACK` の後は何も残らない。
#[test]
fn rollback_leaves_nothing_for_every_entry() {
    let (base, _gb) = world("sql4029-rb-base", false);
    let want = state(&base, "alice");
    for d in DDLS {
        for entry in [Entry::Simple, Entry::Ext] {
            let (core, _g) = world("sql4029-rb", false);
            let (mut session, mut txn) = begin_alice(&core);
            run_stmt(&core, &mut session, &mut txn, entry, d.sql, None).expect(d.sql);
            tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
            assert_eq!(state(&core, "alice"), want, "{} {entry:?}", d.name);
        }
    }
}

/// 観測用: DDL を積んだ Tx（`target`）か、DDL を確定させた世界の DDL を積まない Tx で、後続文を流した結果の列。
fn follow_run(d: &Ddl, follow: &str, entry: Entry, target: bool) -> Vec<String> {
    let (core, _g) = world("sql4029-follow", false);
    if !target {
        auto_ok(&core, d.sql);
    }
    let (mut session, mut txn) = begin_alice(&core);
    let pre = if entry == Entry::ExtBefore {
        ext_parse_pub(&core, &mut session, &mut txn, follow)
    } else {
        None
    };
    let mut out = Vec::new();
    if target {
        let r = tx_as(&core, "alice", &mut session, &mut txn, d.sql);
        out.push(shown_tx(&r, &txn));
    }
    let r = run_stmt(&core, &mut session, &mut txn, entry, follow, pre.as_ref());
    out.push(shown_tx(&r, &txn));
    let c = tx_as(&core, "alice", &mut session, &mut txn, "COMMIT");
    out.push(shown(&c));
    out.push(state(&core, "alice"));
    out
}

fn ext_parse_pub<'a>(
    core: &'a engine::core::EngineCore,
    s: &mut engine::sql::mode::SessionState,
    t: &mut engine::sql::transaction::SessionTransaction<'a>,
    sql: &str,
) -> Option<std::sync::Arc<engine::core::PreparedSql>> {
    crate::sql3746_common::ext_parse(core, s, t, sql).ok()
}

/// 確定後の状態の期待。Tx が失敗した（`COMMIT` が中止になる）ときは DDL ごと巻き戻る。
fn assert_state(t_state: &str, o_state: &str, failed: bool, base: &str, tag: &str) {
    if failed {
        assert_eq!(t_state, base, "{tag}: failed Tx rolls everything back");
    } else {
        assert_eq!(t_state, o_state, "{tag}");
    }
}

fn is_create(d: &Ddl) -> bool {
    d.name.starts_with("create_")
}

fn base_state() -> String {
    state(&world("sql4029-base", false).0, "alice")
}

/// 受理される組（閉じる印の無い組）の後続文は、DDL を確定させた世界の DDL を積まない Tx と一致する。
#[test]
fn follow_statements_match_oracle() {
    let base = base_state();
    for d in DDLS.iter().filter(|d| d.name != "drop_index") {
        for follow in FOLLOWS {
            for entry in [Entry::Simple, Entry::Ext, Entry::ExtBefore] {
                if is_create(d) && entry != Entry::Simple {
                    continue;
                }
                let t = follow_run(d, follow, entry, true);
                let o = follow_run(d, follow, entry, false);
                let tag = format!("{} | {follow} | {entry:?}", d.name);
                assert!(t[0].starts_with("ok"), "{tag}: {}", t[0]);
                assert_eq!(t[1], o[0], "{tag}: follow");
                assert_eq!(t[2], o[1], "{tag}: commit");
                assert_state(&t[3], &o[2], t[1].contains("[Failed]"), &base, &tag);
            }
        }
    }
}

const CLOSED_CREATED: &str = "0A000: not supported inside an explicit transaction: this statement is not supported after creating a relation inside a schema in a transaction block yet [Failed]";
const CLOSED_DDL: &str = "0A000: not supported inside an explicit transaction: this statement is not supported after DDL inside a transaction block yet [Failed]";

/// 索引の作成の後の拡張クエリは固定文言で閉じる（簡易クエリは受理。上のテストが固定する）。
// tracked: #3700
#[test]
fn extended_follow_after_create_index_is_closed() {
    let base = base_state();
    for d in DDLS.iter().filter(|d| is_create(d)) {
        for follow in FOLLOWS {
            for entry in [Entry::Ext, Entry::ExtBefore] {
                let t = follow_run(d, follow, entry, true);
                let o = follow_run(d, follow, entry, false);
                let tag = format!("{} | {follow} | {entry:?}", d.name);
                assert_eq!(t[1], CLOSED_CREATED, "{tag}");
                assert!(t[2].starts_with("25P02"), "{tag}: {}", t[2]);
                assert_eq!(t[3], base, "{tag}: nothing committed");
                assert!(!o[0].starts_with("0A000"), "{tag}: oracle accepts");
            }
        }
    }
}

/// `DROP INDEX` の後の非 DDL 文は、どの入口でも固定文言で閉じる。名前・存在・件数を含まない。
// intentional: docs/design/explicit-transaction.md
#[test]
fn follow_after_drop_index_is_closed_for_every_entry() {
    let base = base_state();
    let d = DDLS.iter().find(|d| d.name == "drop_index").expect("ddl");
    for follow in FOLLOWS {
        for entry in [Entry::Simple, Entry::Ext, Entry::ExtBefore] {
            let t = follow_run(d, follow, entry, true);
            let tag = format!("{follow} | {entry:?}");
            assert_eq!(t[1], CLOSED_DDL, "{tag}");
            assert!(t[2].starts_with("25P02"), "{tag}: {}", t[2]);
            assert_eq!(t[3], base, "{tag}: nothing committed");
        }
    }
}

/// 暗黙 Tx（複数文の簡易クエリ）。`DDL; 後続文` と `後続文; DDL` を、DDL を確定させた世界・先に後続文を確定させた世界と比べる。
/// 失敗したメッセージは全体が戻る。`DROP INDEX` の後の後続文だけが固定文言で閉じる。
// intentional: docs/design/explicit-transaction.md
#[test]
fn implicit_transaction_messages_match_oracle() {
    let base = base_state();
    for d in DDLS {
        for follow in FOLLOWS {
            let tag = format!("{} | {follow}", d.name);
            // DDL の後に後続文。
            let (core, _g) = world("sql4029-imp-a", false);
            let t = implicit(&core, &[d.sql, follow], None);
            let t_state = state(&core, "alice");
            let (oracle, _go) = world("sql4029-imp-ao", false);
            auto_ok(&oracle, d.sql);
            let o = implicit(&oracle, &[follow], None);
            if d.name == "drop_index" {
                let e = t.expect_err(&tag);
                assert!(
                    e.starts_with(&CLOSED_DDL[..CLOSED_DDL.len() - " [Failed]".len()]),
                    "{tag}: {e}"
                );
                assert_eq!(t_state, base, "{tag}: whole message rolled back");
                assert!(o.is_ok(), "{tag}: oracle accepts");
                continue;
            }
            assert_eq!(t, o, "{tag}: after");
            assert_state(&t_state, &state(&oracle, "alice"), t.is_err(), &base, &tag);
            // 後続文の後に DDL。
            let (core, _g) = world("sql4029-imp-b", false);
            let t = implicit(&core, &[follow, d.sql], None);
            let (oracle, _go) = world("sql4029-imp-bo", false);
            auto_ok(&oracle, follow);
            let o = shown_auto(&oracle, d.sql);
            assert_eq!(t.is_ok(), o.starts_with("ok"), "{tag}: before");
            if t.is_ok() {
                assert_eq!(
                    state(&core, "alice"),
                    state(&oracle, "alice"),
                    "{tag}: before"
                );
            }
        }
    }
}

fn shown_auto(core: &engine::core::EngineCore, sql: &str) -> String {
    shown(&auto_as(core, "alice", sql))
}

/// `COPY ... FROM STDIN` の後に DDL を流す（同じ Tx）。結果と確定後の状態は、COPY を確定させてから DDL を autocommit で
/// 流した世界と一致する。重複行を入れた後の一意索引・一意制約は両方で `23505`（失敗した Tx は COPY ごと戻る）。
#[test]
fn ddl_after_copy_matches_oracle() {
    let base = base_state();
    for d in DDLS {
        for c in [COPY_NEW, COPY_DUP] {
            let tag = format!("{} | {}", d.name, c.replace('\n', "/"));
            let (core, _g) = world("sql4029-cp-t", false);
            let (mut session, mut txn) = begin_alice(&core);
            let cr = copy_in(&core, "alice", &mut session, &mut txn, c);
            let r = tx_as(&core, "alice", &mut session, &mut txn, d.sql);
            let t_ddl = shown(&r);
            let failed = r.is_err();
            let _ = tx_as(&core, "alice", &mut session, &mut txn, "COMMIT");
            let t_state = state(&core, "alice");
            let (oracle, _go) = world("sql4029-cp-o", false);
            let (mut s2, mut x2) = begin_alice(&oracle);
            let cr2 = copy_in(&oracle, "alice", &mut s2, &mut x2, c);
            tx_ok(&oracle, &mut s2, &mut x2, "COMMIT");
            let o_ddl = shown_auto(&oracle, d.sql);
            assert_eq!(cr, cr2, "{tag}: copy");
            assert_eq!(t_ddl, o_ddl, "{tag}: ddl");
            assert_state(&t_state, &state(&oracle, "alice"), failed, &base, &tag);
            // 重複した本文の COPY の後の一意索引・一意制約。
            if c == COPY_DUP
                && (d.name == "create_unique_index_body" || d.name == "alter_add_unique")
            {
                assert!(t_ddl.starts_with("23505"), "{tag}: {t_ddl}");
            }
        }
    }
}

/// 観測用: DDL（積む側のみ）→ COPY → `COMMIT` と確定後の状態。
fn copy_after_run(d: &Ddl, copy: &str, target: bool) -> Vec<String> {
    let (core, _g) = world("sql4029-ca", false);
    if !target {
        auto_ok(&core, d.sql);
    }
    let (mut session, mut txn) = begin_alice(&core);
    let mut out = Vec::new();
    if target {
        let r = tx_as(&core, "alice", &mut session, &mut txn, d.sql);
        out.push(shown_tx(&r, &txn));
    }
    out.push(copy_in(&core, "alice", &mut session, &mut txn, copy));
    out.push(shown(&tx_as(
        &core,
        "alice",
        &mut session,
        &mut txn,
        "COMMIT",
    )));
    out.push(state(&core, "alice"));
    out
}

const COPY_TO: &str = "COPY s.t TO STDOUT";

/// DDL の後の `COPY FROM`・`COPY TO`（閉じる印の無い組）は、DDL を確定させた世界の DDL を積まない Tx と一致する。
#[test]
fn copy_after_ddl_matches_oracle() {
    let base = base_state();
    for d in DDLS
        .iter()
        .filter(|d| d.name != "drop_index" && d.name != "drop_table")
    {
        for c in [COPY_NEW, COPY_TO] {
            let t = copy_after_run(d, c, true);
            let o = copy_after_run(d, c, false);
            let tag = format!("{} | {}", d.name, &c[..10]);
            assert_eq!(t[1], o[0], "{tag}: copy");
            assert_eq!(t[2], o[1], "{tag}: commit");
            assert_state(&t[3], &o[2], !t[1].starts_with("COPY "), &base, &tag);
        }
    }
}

/// `DROP INDEX`・`DROP TABLE` の後の `COPY` は固定文言で閉じ、Tx 全体が戻る。
// tracked: #3693
// intentional: docs/design/explicit-transaction.md
#[test]
fn copy_after_drop_is_closed() {
    let base = base_state();
    for name in ["drop_index", "drop_table"] {
        let d = DDLS.iter().find(|d| d.name == name).expect("ddl");
        for c in [COPY_NEW, COPY_TO] {
            let t = copy_after_run(d, c, true);
            let tag = format!("{name} | {}", &c[..10]);
            assert_eq!(t[1], CLOSED_DDL.trim_end_matches(" [Failed]"), "{tag}");
            assert!(t[2].starts_with("25P02"), "{tag}: {}", t[2]);
            assert_eq!(t[3], base, "{tag}: nothing committed");
        }
    }
}

/// `ROLLBACK` の後は、簡易・拡張・COPY を挟んでも何も残らない。
#[test]
fn rollback_after_copy_and_ddl_leaves_nothing() {
    let base = base_state();
    for d in DDLS {
        let (core, _g) = world("sql4029-rbc", false);
        let (mut session, mut txn) = begin_alice(&core);
        let _ = copy_in(&core, "alice", &mut session, &mut txn, COPY_NEW);
        let _ = tx_as(&core, "alice", &mut session, &mut txn, d.sql);
        tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
        assert_eq!(state(&core, "alice"), base, "{}", d.name);
    }
}
