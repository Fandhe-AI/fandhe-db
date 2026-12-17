//! USAGE の DDL だけの Tx で、拡張クエリでも閉じたままの形（CTAS）の固定
//! （Issue #4040。SQL-80・SQL-40 のポインタ）。

use std::sync::Arc;

use crate::sql4040_common::{ctx, ext_stages, member, owner, step_ok, world};

const USAGE: &str = "GRANT USAGE ON SCHEMA s TO rb";

/// 拡張クエリの CTAS は、所有者相当の主体なら受理し、ACL で判定される主体は DDL 権限の検査（`42501`）で拒否される。
// tracked: #3533
#[test]
fn ctas_in_extended_queries_follows_the_principal() {
    for sql in ["CREATE TABLE s.t2 AS SELECT a FROM s.t"] {
        for owner_like in [false, true] {
            let (core, _g) = world("sql4040-closed", false);
            let mut a = owner(0);
            let mut m = if owner_like { owner(0) } else { member(0) };
            assert!(m.bind_resolution_tenant("alice"));
            let mut txn = core.new_session_transaction();
            step_ok(&core, "alice", &mut a, &mut txn, "BEGIN");
            step_ok(&core, "alice", &mut a, &mut txn, USAGE);
            let prepared = core
                .parse_sql_prepared_with_declared_in_txn(&m, &txn, sql, &[])
                .map(Arc::new);
            let (_, v) = ext_stages(&core, "alice", &mut m, &mut txn, prepared, sql);
            if owner_like {
                assert_eq!(v, "CreateTableAs", "{sql}");
            } else {
                assert!(v.starts_with("42501"), "{sql}: {v}");
            }
            let _ = core.execute_sql_in_txn(&ctx("alice"), &mut a, &mut txn, "ROLLBACK");
        }
    }
}

/// 他種別の権限 DDL と混ざった Tx は、拡張クエリでも受理する。
#[test]
fn mixed_ddl_is_accepted_in_extended_queries() {
    for ddl in [
        "GRANT SELECT ON s.t TO rc",
        "GRANT CREATE ON SCHEMA s TO rc",
    ] {
        let (core, _g) = world("sql4040-mixed", false);
        let mut a = owner(0);
        let mut m = member(0);
        assert!(m.bind_resolution_tenant("alice"));
        let mut txn = core.new_session_transaction();
        step_ok(&core, "alice", &mut a, &mut txn, "BEGIN");
        step_ok(&core, "alice", &mut a, &mut txn, USAGE);
        step_ok(&core, "alice", &mut a, &mut txn, ddl);
        let sql = "SELECT a FROM s.t";
        let prepared = core
            .parse_sql_prepared_with_declared_in_txn(&m, &txn, sql, &[])
            .map(Arc::new);
        let (_, v) = ext_stages(&core, "alice", &mut m, &mut txn, prepared, sql);
        assert!(v.starts_with("rows"), "{ddl}: {v}");
    }
}
