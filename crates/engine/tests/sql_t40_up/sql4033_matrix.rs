//! 同じ Tx で作った SCHEMA の配下に表・型を作った Tx の拡張クエリ（Parse・Describe・Bind・Execute）の受理
//! （SQL-80・TABLE-27 のポインタ、Issue #4033。親 #3700。設計記録: `docs/design/explicit-transaction.md` の「#4033 の実装記録」）。
//!
//! 作成を autocommit で先に確定させた世界（オラクル）と同じ Tx で作った世界で同じ文列を拡張クエリで流し、結果・件数・
//! SQLSTATE・Tx の状態・`COMMIT` 後の中身の一致を確かめる。絶対値も持つ。

use std::sync::Arc;

use crate::sql4032_common::*;
use crate::sql4032_matrix::{AFTER, CASES};

/// 簡易クエリ（#4032）と同じ表で、拡張クエリの結果がオラクルと一致する。
#[test]
fn extended_queries_after_populating_match_the_autocommit_world() {
    for (name, ddls, set, stmt, want) in CASES {
        let has_table = ddls.iter().any(|d| d.starts_with("CREATE TABLE s.t"));
        let mut stmts: Vec<&str> = vec![set];
        if has_table {
            stmts.push("INSERT INTO s.t (id, body) VALUES (10, 's10')");
        }
        stmts.push(stmt);
        let label = format!("sql4033-{name}");
        let o = run_pop(&label, World::Oracle, Entry::Extended, ddls, &stmts, AFTER);
        let t = run_pop(&label, World::Target, Entry::Extended, ddls, &stmts, AFTER);
        let oo: Vec<_> = o.iter().map(|v| normalize(v)).collect();
        let tt: Vec<_> = t.iter().map(|v| normalize(v)).collect();
        assert_eq!(oo, tt, "{name}");
        let last = &t[stmts.len() - 1];
        assert!(last.contains(want), "{name}: {last}");
        assert!(!t.iter().any(|v| v.contains('#')), "{name}: {t:?}");
    }
}

/// DDL の前に Parse した文を、DDL の後に Describe・Bind・Execute する（P0: 未修飾の `t` は `s.t`。`public.t` は変わらない）。
#[test]
fn statements_parsed_before_the_ddl_resolve_to_the_new_table() {
    for stmt in [
        "SELECT id, body FROM t ORDER BY id",
        "INSERT INTO t (id, body) VALUES (5, 'five')",
        "UPDATE t SET body = 'u'",
        "DELETE FROM t",
    ] {
        let mut got = Vec::new();
        for world in [World::Oracle, World::Target] {
            let (core, _g) = base_world(&format!("sql4033-pre-{world:?}"), true);
            if world == World::Oracle {
                auto(&core, "alice", "CREATE SCHEMA s");
                auto(&core, "alice", &format!("CREATE TABLE s.t {T_DEF}"));
                auto(
                    &core,
                    "alice",
                    "INSERT INTO s.t (id, body) VALUES (1, 'new')",
                );
            }
            let mut s = session_for("alice");
            let mut txn = core.new_session_transaction();
            tx_ok(&core, &mut s, &mut txn, "BEGIN");
            tx_ok(&core, &mut s, &mut txn, PATH_FIRST);
            let pre = match world {
                World::Oracle => None,
                World::Target => Some(Arc::new(
                    core.parse_sql_prepared_with_declared_in_txn(&s, &txn, stmt, &[])
                        .expect("parse"),
                )),
            };
            if world == World::Target {
                tx_ok(&core, &mut s, &mut txn, "CREATE SCHEMA s");
                tx_ok(
                    &core,
                    &mut s,
                    &mut txn,
                    &format!("CREATE TABLE s.t {T_DEF}"),
                );
                tx_ok(
                    &core,
                    &mut s,
                    &mut txn,
                    "INSERT INTO s.t (id, body) VALUES (1, 'new')",
                );
            }
            let r = match pre {
                Some(p) => (|| {
                    core.describe_prepared_in_txn(&s, &txn, &p)?;
                    let refreshed = core.refresh_prepared_in_txn(&s, &txn, &p)?;
                    let parsed = core.bind_refreshed_in_txn(&s, &txn, &refreshed, &[])?;
                    core.execute_prepared_in_txn(
                        &ctx("alice"),
                        &mut s,
                        &mut txn,
                        &refreshed,
                        &parsed,
                    )
                })(),
                None => wire_ext(&core, "alice", &mut s, &mut txn, stmt),
            };
            let v = verdict(&r);
            tx_ok(&core, &mut s, &mut txn, "COMMIT");
            got.push((
                normalize(&v),
                read(&core, "alice", "SELECT id, body FROM t ORDER BY id"),
                read(&core, "alice", "SELECT id, body FROM s.t ORDER BY id"),
            ));
        }
        assert_eq!(got[0], got[1], "{stmt}");
        assert!(got[1].1.contains("Text(\"a\")"), "{stmt}: {got:?}");
    }
}
