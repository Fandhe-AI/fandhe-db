//! 作り直しの後の参照が、他テナントの行・存在に応答を左右されず、未コミットの変更が他セッションに見えないこと
//! （SQL-80 のポインタ、Issue #3784。alice・bob・carol の 3 テナント）。

use crate::sql3736_txn_merge::{
    auto_ok, ddl_session, new_core, rows_dump, run, run_ok, seed, show,
};

const RECREATE: [&str; 2] = [
    "DROP TABLE t",
    "CREATE TABLE t (id BIGINT PRIMARY KEY, w TEXT DEFAULT 'd')",
];

/// bob・carol が同じキーの行を持っていても、alice の作り直し後の応答（件数・タグ・文言）は変わらない。
/// 未コミットの間は bob・carol から旧定義の行が見え、alice の新しい行は見えない。
#[test]
fn recreate_responses_do_not_depend_on_other_tenants() {
    let mut results: Vec<Vec<String>> = Vec::new();
    for with_others in [false, true] {
        let (core, _g) = new_core(&format!("sql3784-tenants-{with_others}"));
        seed(&core);
        let mut b = ddl_session();
        if with_others {
            for tenant in ["bob", "carol"] {
                auto_ok(
                    &core,
                    tenant,
                    &mut b,
                    "INSERT INTO t (id, body) VALUES (1, 'x') USING OPERATION_ID 'o-t1'",
                );
            }
        }
        let mut a = ddl_session();
        let mut seen = Vec::new();
        for q in [
            "SELECT id FROM t",
            "SELECT body FROM t",
            "INSERT INTO t (id) VALUES (1)",
            "SELECT w FROM t",
            "UPDATE t SET w = 'y'",
            "DELETE FROM t",
            "SELECT id FROM nope",
        ] {
            let mut txn = core.new_session_transaction();
            run_ok(&core, "alice", &mut a, &mut txn, "BEGIN");
            for d in RECREATE {
                run_ok(&core, "alice", &mut a, &mut txn, d);
            }
            let r = show(run(&core, "alice", &mut a, &mut txn, q));
            assert!(!r.contains("bob") && !r.contains("carol"), "{q}: {r}");
            seen.push(r);
            // 失敗した文の後の ROLLBACK も成功する（部分適用を残さない）。
            run_ok(&core, "alice", &mut a, &mut txn, "ROLLBACK");
        }
        assert!(seen[1].contains("42703"), "{seen:?}");
        assert!(seen[6].contains("42P01"), "{seen:?}");
        // 未コミットの作り直しの最中は、他テナントのセッションから旧定義の行が見える。
        let mut txn = core.new_session_transaction();
        run_ok(&core, "alice", &mut a, &mut txn, "BEGIN");
        for d in RECREATE {
            run_ok(&core, "alice", &mut a, &mut txn, d);
        }
        if with_others {
            for tenant in ["bob", "carol"] {
                let dump = rows_dump(&core, tenant, &mut b, "SELECT body FROM t");
                assert!(dump.contains("\"x\""), "{tenant}: {dump}");
            }
        }
        run_ok(&core, "alice", &mut a, &mut txn, "ROLLBACK");
        results.push(seen);
    }
    assert_eq!(results[0], results[1]);
}

/// 他テナントの SCHEMA 配下の同名のオブジェクト（表）を指す文の SQLSTATE と文言が、誰も持たない世界と一致する。
/// alice 自身の作り直した表への参照は、bob・carol の SCHEMA の同名の表へ解決も書き込みもされない。
#[test]
fn other_tenants_schema_objects_are_indistinguishable_from_absent_ones() {
    let mut results: Vec<Vec<String>> = Vec::new();
    for with_others in [false, true] {
        let (core, _g) = new_core(&format!("sql3784-tenants-b-{with_others}"));
        seed(&core);
        let mut b = ddl_session();
        if with_others {
            for tenant in ["bob", "carol"] {
                for q in [
                    "CREATE SCHEMA bs",
                    "CREATE TABLE bs.t (id BIGINT PRIMARY KEY, body TEXT)",
                    "INSERT INTO bs.t (id, body) VALUES (1, 'x') USING OPERATION_ID 'o-bs'",
                ] {
                    auto_ok(&core, tenant, &mut b, q);
                }
            }
        }
        let mut a = ddl_session();
        let mut seen = Vec::new();
        for q in [
            "SELECT id FROM bs.t",
            "INSERT INTO bs.t (id) VALUES (2)",
            "UPDATE bs.t SET body = 'y'",
            "DELETE FROM bs.t",
            "SELECT id FROM bs.nosuch",
            "SELECT id FROM t",
        ] {
            let mut txn = core.new_session_transaction();
            run_ok(&core, "alice", &mut a, &mut txn, "BEGIN");
            for d in RECREATE {
                run_ok(&core, "alice", &mut a, &mut txn, d);
            }
            let r = show(run(&core, "alice", &mut a, &mut txn, q));
            assert!(!r.contains("bob") && !r.contains("carol"), "{q}: {r}");
            seen.push(r);
            run_ok(&core, "alice", &mut a, &mut txn, "ROLLBACK");
        }
        // 他テナントの SCHEMA の表は、どちらの世界でも alice からは存在しないものとして拒否される。
        assert!(seen[0].starts_with("ERR "), "{seen:?}");
        // 他テナントの行は書き換わっていない。
        if with_others {
            for tenant in ["bob", "carol"] {
                let dump = rows_dump(&core, tenant, &mut b, "SELECT id, body FROM bs.t");
                assert!(
                    dump.contains("\"x\"") && !dump.contains("\"y\""),
                    "{tenant}: {dump}"
                );
            }
        }
        results.push(seen);
    }
    assert_eq!(results[0], results[1]);
}
