//! USAGE の DDL だけの Tx で、拡張クエリでも閉じたままの形（結合 DML・データ変更 CTE・CTAS・他の DDL との混在）の固定
//! （Issue #4040。SQL-80・SQL-40 のポインタ）。

use std::sync::Arc;

use crate::sql4040_common::{ctx, ext_stages, member, owner, step_ok, world};

const USAGE: &str = "GRANT USAGE ON SCHEMA s TO rb";

/// 閉じたままの形は、ACL で判定される主体も所有者相当の主体も、いずれかの段で拒否される。
// intentional: docs/design/explicit-transaction.md
// 根拠の節: 「#4155 の整理記録」
#[test]
fn unsupported_forms_stay_closed_in_extended_queries() {
    for sql in [
        "UPDATE s.t SET a = x.a FROM s.t AS x",
        "DELETE FROM s.t USING s.t AS x WHERE s.t.a = x.a",
        "WITH d AS (DELETE FROM s.t RETURNING a) SELECT a FROM d",
        "CREATE TABLE s.t2 AS SELECT a FROM s.t",
    ] {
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
            assert!(
                v.contains('|') && !v.starts_with("rows"),
                "{sql} (owner_like={owner_like}): {v}"
            );
            let _ = core.execute_sql_in_txn(&ctx("alice"), &mut a, &mut txn, "ROLLBACK");
        }
    }
}

/// 他種別の権限 DDL と混ざった Tx は、拡張クエリでも許可リストの外として拒否される。
// intentional: docs/design/explicit-transaction.md
// 根拠の節: 「#4155 の整理記録」
#[test]
fn mixed_ddl_stays_closed_in_extended_queries() {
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
        assert!(v.starts_with("0A000|"), "{ddl}: {v}");
    }
}
