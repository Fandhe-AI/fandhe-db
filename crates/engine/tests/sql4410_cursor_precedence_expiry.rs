//! 持続時間の上限を越えた Tx 内の `FETCH`・`MOVE`・`CLOSE <name>` が `54000`、続く文が `25P02` で、位置を動かさず held 登録簿を閉じないこと
//! （D2 の行 1 > 行 2・Issue #4410。設計記録: `docs/design/sql-cursor-with-hold.md`）。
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

#[test]
fn expiry_is_54000_once_then_25p02_for_fetch_move_close_and_keeps_position() {
    let path = unique_db_path("sql4410-precedence-expiry");
    let _guard = CleanupGuard(path.clone());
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
    go(
        &core,
        &mut s,
        &mut t,
        "DECLARE h SCROLL CURSOR WITH HOLD FOR SELECT n FROM tb ORDER BY n LIMIT 100",
    )
    .expect("declare");
    go(&core, &mut s, &mut t, "FETCH 1 FROM h").expect("first");
    go(&core, &mut s, &mut t, "BEGIN").expect("begin");
    std::thread::sleep(Duration::from_secs(5));
    let e = go(&core, &mut s, &mut t, "FETCH 1 FROM h").expect_err("expired");
    assert_eq!(e.wire_code(), "54000");
    for sql in ["FETCH 1 FROM h", "MOVE 1 FROM h", "CLOSE h"] {
        let e = go(&core, &mut s, &mut t, sql).expect_err(sql);
        assert_eq!(e.wire_code(), "25P02", "{sql}");
    }
    go(&core, &mut s, &mut t, "ROLLBACK").expect("rollback");
    match go(&core, &mut s, &mut t, "FETCH 1 FROM h").expect("second") {
        SqlOutcome::Fetch(r) => match r.rows.first().and_then(|row| row.cells.first()) {
            Some(engine::sql::exec::Cell::SignedInteger(n)) => assert_eq!(*n, 2),
            other => panic!("{other:?}"),
        },
        other => panic!("{other:?}"),
    }
}
