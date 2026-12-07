//! 確定済みの SCHEMA の配下へ Tx で表を作った後（#3607 の印）の拡張クエリの受理（SQL-80・TABLE-27 のポインタ、Issue #4033。親 #3700）。
//!
//! 作成を autocommit で先に確定させた世界（オラクル）と同じ文列を拡張クエリで流し、結果・Tx の状態・`COMMIT` 後の中身の一致を確かめる。
//! 未修飾の `t` は `se.t`（`se, public`）または `public.t`（`public, se`）へ解決され、他方は変わらない。

use crate::sql4032_common::*;

#[test]
fn confirmed_schema_creation_matches_the_autocommit_world_for_extended_queries() {
    let ddl = format!("CREATE TABLE se.t {T_DEF}");
    for set in [
        "SET search_path = se, public",
        "SET search_path = public, se",
    ] {
        for stmt in [
            "INSERT INTO t (id, body) VALUES (5, 'five')",
            "SELECT id, body FROM t ORDER BY id",
            "UPDATE t SET body = 'u'",
            "DELETE FROM t",
            "TRUNCATE t",
            "EXPLAIN SELECT id FROM t",
        ] {
            let mut got = Vec::new();
            for world in [World::Oracle, World::Target] {
                let (core, _g) = base_world(&format!("sql4033-conf-{world:?}"), true);
                if world == World::Oracle {
                    auto(&core, "alice", &ddl);
                }
                let mut s = session_for("alice");
                let mut txn = core.new_session_transaction();
                tx_ok(&core, &mut s, &mut txn, "BEGIN");
                if world == World::Target {
                    tx_ok(&core, &mut s, &mut txn, &ddl);
                }
                let mut out = Vec::new();
                for q in [
                    set,
                    "INSERT INTO se.t (id, body) VALUES (1, 'new')",
                    stmt,
                    "SELECT id, body FROM t ORDER BY id",
                ] {
                    let r = wire_ext(&core, "alice", &mut s, &mut txn, q);
                    out.push(normalize(&format!("{} [{:?}]", verdict(&r), txn.status())));
                }
                tx_ok(&core, &mut s, &mut txn, "COMMIT");
                out.push(read(&core, "alice", "SELECT id, body FROM t ORDER BY id"));
                out.push(read(
                    &core,
                    "alice",
                    "SELECT id, body FROM se.t ORDER BY id",
                ));
                got.push(out);
            }
            assert_eq!(got[0], got[1], "{set} / {stmt}");
        }
    }
}
