//! 持続時間の上限を越えた Tx の後の `ROLLBACK` で、その Tx の `WITH HOLD` を解放し、持ち越し済みの個体の位置と
//! 越える前の `CLOSE` を保つこと（D2・Issue #3341。設計記録: `docs/design/sql-cursor-with-hold.md`）。
//!
//! 実時間（sleep）に依存するため束ね先に入れず単独のバイナリに置く（`.claude/rules/coding-rust.md`）。

use std::time::Duration;

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::mode::SessionState;
use engine::sql::transaction::{SessionTransaction, TransactionLimits};
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

#[path = "../src/test_util/temp_db.rs"]
mod temp_db;
use temp_db::{unique_db_path, CleanupGuard};

fn ctx() -> PolicyContext {
    PolicyContext::with_visibilities("alice", [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn go<'a>(
    core: &'a EngineCore,
    s: &mut SessionState,
    t: &mut SessionTransaction<'a>,
    sql: &str,
) -> Result<SqlOutcome, engine::sql::allowlist::SqlSurfaceError> {
    core.execute_sql_in_txn(&ctx(), s, t, sql)
}

fn setup(name: &str) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(name);
    let guard = CleanupGuard(path.clone());
    let core = EngineCore::from_storage(
        Storage::open(&path).expect("open"),
        Box::new(CpuScalarProvider),
    )
    .with_transaction_limits(TransactionLimits {
        max_duration: Duration::from_secs(3),
        max_statements: 1_000,
    });
    let mut s = SessionState::default();
    s.allow_ddl();
    assert!(s.bind_resolution_tenant("alice"));
    let mut t = core.new_session_transaction();
    go(&core, &mut s, &mut t, "CREATE TABLE tb (n INTEGER)").expect("create");
    for i in 1..=3 {
        let sql = format!("INSERT INTO tb (n) VALUES ({i}) USING OPERATION_ID 'seed-{i}'");
        go(&core, &mut s, &mut t, &sql).expect("seed");
    }
    (core, guard)
}

const DECL: &str = "SCROLL CURSOR WITH HOLD FOR SELECT n FROM tb ORDER BY n LIMIT 100";

fn session() -> SessionState {
    let mut s = SessionState::default();
    s.allow_ddl();
    assert!(s.bind_resolution_tenant("alice"));
    s
}

fn first_n(r: Result<SqlOutcome, engine::sql::allowlist::SqlSurfaceError>) -> i64 {
    match r.expect("fetch") {
        SqlOutcome::Fetch(r) => match r.rows.first().and_then(|row| row.cells.first()) {
            Some(engine::sql::exec::Cell::SignedInteger(n)) => *n,
            other => panic!("{other:?}"),
        },
        other => panic!("{other:?}"),
    }
}

#[test]
fn expired_commit_is_54000_and_discards_txn_holds_keeping_old_position() {
    let (core, _g) = setup("sql3341-expiry-commit");
    let mut s = session();
    let mut t = core.new_session_transaction();
    go(&core, &mut s, &mut t, &format!("DECLARE old {DECL}")).expect("declare old");
    assert_eq!(first_n(go(&core, &mut s, &mut t, "FETCH 1 FROM old")), 1);
    go(&core, &mut s, &mut t, "BEGIN").expect("begin");
    go(&core, &mut s, &mut t, &format!("DECLARE n {DECL}")).expect("declare n");
    std::thread::sleep(Duration::from_secs(5));
    let e = go(&core, &mut s, &mut t, "COMMIT").expect_err("expired");
    assert_eq!(e.wire_code(), "54000");
    go(&core, &mut s, &mut t, "ROLLBACK").expect("rollback");
    let e = go(&core, &mut s, &mut t, "FETCH 1 FROM n").expect_err("closed");
    assert_eq!(e.wire_code(), "34000");
    assert_eq!(first_n(go(&core, &mut s, &mut t, "FETCH 1 FROM old")), 2);
}

#[test]
fn expiry_then_rollback_keeps_close_done_before_expiry() {
    let (core, _g) = setup("sql3341-expiry-close");
    let mut s = session();
    let mut t = core.new_session_transaction();
    go(&core, &mut s, &mut t, &format!("DECLARE old2 {DECL}")).expect("declare");
    go(&core, &mut s, &mut t, "BEGIN").expect("begin");
    go(&core, &mut s, &mut t, "CLOSE old2").expect("close");
    std::thread::sleep(Duration::from_secs(5));
    let e = go(&core, &mut s, &mut t, "SELECT n FROM tb LIMIT 1").expect_err("expired");
    assert_eq!(e.wire_code(), "54000");
    go(&core, &mut s, &mut t, "ROLLBACK").expect("rollback");
    let e = go(&core, &mut s, &mut t, "FETCH 1 FROM old2").expect_err("closed");
    assert_eq!(e.wire_code(), "34000");
}
