//! USAGE の DDL だけの Tx でも閉じたままの形（他の DDL との混在・未対応の形）の固定
//! （Issue #4039。SQL-80・SQL-40 のポインタ）。

use engine::sql::transaction::TransactionStatus;

use crate::sql4039_common::{member, owner, step, step_ok, world};

const USAGE: &str = "GRANT USAGE ON SCHEMA s TO rb";

/// 他の DDL・他種別の権限 DDL と混ざった Tx も受理する（結果はオラクルと一致: `sql4345_guarded_mixtures`）。
#[test]
fn mixed_or_wider_ddl_is_accepted() {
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
        assert!(r.starts_with("rows"), "{ddl}: {r}");
        assert_eq!(txn.status(), TransactionStatus::InTransaction);
    }
}

/// CTAS は USAGE の DDL の後、所有者相当の主体なら受理し、ACL で判定される主体は DDL 権限の検査（`42501`）で拒否される。
#[test]
fn ctas_follows_the_principal_after_usage() {
    {
        let sql = "CREATE TABLE s.t2 AS SELECT a FROM s.t";
        let (core, _g) = world("sql4039-unsup", false);
        let mut a = owner(0);
        let mut m = member(0);
        let mut txn = core.new_session_transaction();
        step_ok(&core, "alice", &mut a, &mut txn, "BEGIN");
        step_ok(&core, "alice", &mut a, &mut txn, USAGE);
        let r = step(&core, "alice", &mut m, &mut txn, sql);
        assert!(r.starts_with("42501"), "{sql}: {r}");
        assert_eq!(txn.status(), TransactionStatus::Failed);
        let _ = step(&core, "alice", &mut a, &mut txn, "ROLLBACK");
        let mut txn = core.new_session_transaction();
        step_ok(&core, "alice", &mut a, &mut txn, "BEGIN");
        step_ok(&core, "alice", &mut a, &mut txn, USAGE);
        let r = step(&core, "alice", &mut a, &mut txn, sql);
        assert!(r.starts_with("CreateTableAs"), "{sql}: {r}");
    }
}
