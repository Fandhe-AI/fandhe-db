//! USAGE の DDL だけの Tx でも閉じたままの形（拡張クエリ・他の DDL との混在・未対応の形）の固定
//! （Issue #4039。SQL-80・SQL-40 のポインタ）。

use engine::sql::transaction::TransactionStatus;

use crate::sql3748_common::wire_ext;
use crate::sql4039_common::{ctx, member, owner, step, step_ok, world};

const FIXED: &str = "this statement is not supported after privilege, policy, role or trigger DDL inside a transaction block yet";
const USAGE: &str = "GRANT USAGE ON SCHEMA s TO rb";

/// 拡張クエリは USAGE の DDL の後も受理しない（Execute まで通らない）。
// tracked: #4040
#[test]
fn extended_query_stays_closed_after_usage_ddl() {
    for sql in [
        "SELECT a FROM s.t",
        "INSERT INTO s.t (a) VALUES ('x')",
        "EXPLAIN SELECT a FROM s.t",
    ] {
        let (core, _g) = world("sql4039-ext", false);
        let mut a = owner(0);
        let mut m = member(0);
        assert!(m.bind_resolution_tenant("alice"));
        let mut txn = core.new_session_transaction();
        step_ok(&core, "alice", &mut a, &mut txn, "BEGIN");
        step_ok(&core, "alice", &mut a, &mut txn, USAGE);
        let r = wire_ext(&core, "alice", &mut m, &mut txn, sql);
        assert!(r.is_err(), "{sql}: extended query must not be accepted");
        let _ = core.execute_sql_in_txn(&ctx("alice"), &mut a, &mut txn, "ROLLBACK");
    }
}

/// 他の DDL・他種別の権限 DDL と混ざった Tx は従来どおり固定文言で閉じる。
// tracked: #3713
#[test]
fn mixed_or_wider_ddl_keeps_the_fixed_rejection() {
    for ddl in [
        "GRANT SELECT ON s.t TO rc",
        "GRANT CREATE ON SCHEMA s TO rc",
        "GRANT ALL ON SCHEMA s TO rc",
        "GRANT USAGE ON SCHEMA s TO rc WITH GRANT OPTION",
        "GRANT SELECT ON ALL TABLES IN SCHEMA s TO rc",
        "CREATE ROLE rz",
    ] {
        let (core, _g) = world("sql4039-mix", false);
        let mut a = owner(0);
        let mut txn = core.new_session_transaction();
        step_ok(&core, "alice", &mut a, &mut txn, "BEGIN");
        step_ok(&core, "alice", &mut a, &mut txn, USAGE);
        step_ok(&core, "alice", &mut a, &mut txn, ddl);
        // 主体は所有者相当（ACL で判定しない）にして、許可リストの拒否だけを観測する。
        let r = step(&core, "alice", &mut a, &mut txn, "SELECT a FROM s.t");
        assert!(r.starts_with("0A000") && r.contains(FIXED), "{ddl}: {r}");
        assert_eq!(txn.status(), TransactionStatus::Failed);
    }
}

/// 閉じたままの形（結合 DML・データ変更 CTE・CTAS）は USAGE の DDL の後も拒否される。
// tracked: #3713
#[test]
fn unsupported_forms_stay_closed() {
    for sql in [
        "UPDATE s.t SET a = x.a FROM s.t AS x",
        "DELETE FROM s.t USING s.t AS x WHERE s.t.a = x.a",
        "WITH d AS (DELETE FROM s.t RETURNING a) SELECT a FROM d",
        "CREATE TABLE s.t2 AS SELECT a FROM s.t",
    ] {
        let (core, _g) = world("sql4039-unsup", false);
        let mut a = owner(0);
        let mut m = member(0);
        let mut txn = core.new_session_transaction();
        step_ok(&core, "alice", &mut a, &mut txn, "BEGIN");
        step_ok(&core, "alice", &mut a, &mut txn, USAGE);
        let r = step(&core, "alice", &mut m, &mut txn, sql);
        assert!(r.contains('|') && !r.starts_with("rows"), "{sql}: {r}");
    }
}
