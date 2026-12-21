//! 中断 portal を手放すときの個体の閉鎖・未送信行の印・動いた個体の記録の結合テスト
//! （WIRE-27・TASK-347・TASK-348。設計記録: `docs/design/sql-cursor-with-hold.md`）。
//!
//! 既定の engine で受理する。

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::mode::SessionState;
use engine::sql::transaction::{SessionTransaction, TransactionStatus};
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::temp_db;
use temp_db::{unique_db_path, CleanupGuard};

const SELECT_ALL: &str = "SELECT id FROM documents LIMIT 100";

fn new_core() -> (EngineCore, std::path::PathBuf) {
    use engine::catalog::{ColumnDef, ColumnType, TableSchema};
    let path = unique_db_path("sql-cursor-with-hold-abandon");
    let storage = Storage::open(&path).expect("open storage");
    storage
        .create_table(&TableSchema::new(
            "documents",
            vec![
                ColumnDef::new("embedding", ColumnType::Vector(2), false),
                ColumnDef::new("lang", ColumnType::Text, false),
            ],
        ))
        .expect("create table");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    (core, path)
}

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn insert_sql(id: u64, op: &str) -> String {
    format!(
        "INSERT INTO documents (id, embedding, lang) VALUES ({id}, '[1.0, 0.0]', 'ja') \
         USING OPERATION_ID '{op}'"
    )
}

fn seed(engine: &EngineCore, caller: &PolicyContext, ids: std::ops::RangeInclusive<u64>) {
    let mut session = SessionState::default();
    for id in ids {
        engine
            .execute_sql_in_session(caller, &mut session, &insert_sql(id, &format!("seed-{id}")))
            .expect("seed");
    }
}

struct Conn<'e> {
    engine: &'e EngineCore,
    caller: PolicyContext,
    session: SessionState,
    txn: SessionTransaction<'e>,
}

impl<'e> Conn<'e> {
    fn new(engine: &'e EngineCore, tenant: &str) -> Self {
        Self {
            engine,
            caller: ctx(tenant),
            session: SessionState::default(),
            txn: engine.new_session_transaction(),
        }
    }

    fn run(&mut self, sql: &str) -> Result<SqlOutcome, engine::sql::allowlist::SqlSurfaceError> {
        self.engine
            .execute_sql_in_txn(&self.caller, &mut self.session, &mut self.txn, sql)
    }

    fn ok(&mut self, sql: &str) {
        self.run(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }

    fn code(&mut self, sql: &str) -> String {
        self.run(sql).expect_err(sql).wire_code().to_string()
    }

    fn fetch(&mut self, sql: &str) -> Vec<u64> {
        match self.run(sql).unwrap_or_else(|e| panic!("{sql}: {e}")) {
            SqlOutcome::Fetch(r) => r.rows.iter().map(|r| r.id).collect(),
            other => panic!("{sql}: {other:?}"),
        }
    }
}

fn held_conn<'e>(engine: &'e EngineCore) -> Conn<'e> {
    seed(engine, &ctx("tenant-a"), 1..=5);
    Conn::new(engine, "tenant-a")
}

#[test]
fn close_before_commit_is_not_carried_over() {
    let (engine, path) = new_core();
    let _cleanup = CleanupGuard(path);
    let mut c = held_conn(&engine);
    c.ok("BEGIN");
    c.ok(&format!("DECLARE h CURSOR WITH HOLD FOR {SELECT_ALL}"));
    let id = c.txn.cursor_id("h").unwrap();
    assert!(c.txn.close_abandoned_cursor(id));
    c.ok("COMMIT");
    assert_eq!(c.code("FETCH 1 FROM h"), "34000");
}

#[test]
fn close_after_commit_closes_held_instance_only() {
    let (engine, path) = new_core();
    let _cleanup = CleanupGuard(path);
    let mut c = held_conn(&engine);
    c.ok("BEGIN");
    c.ok(&format!("DECLARE h CURSOR WITH HOLD FOR {SELECT_ALL}"));
    let id = c.txn.cursor_id("h").unwrap();
    c.ok("COMMIT");
    c.ok("CLOSE h");
    c.ok(&format!("DECLARE h CURSOR WITH HOLD FOR {SELECT_ALL}"));
    assert!(!c.txn.close_abandoned_cursor(id), "same-name new instance");
    assert_eq!(c.fetch("FETCH 1 FROM h"), vec![1]);
}

#[test]
fn without_hold_is_not_closed_by_id() {
    let (engine, path) = new_core();
    let _cleanup = CleanupGuard(path);
    let mut c = held_conn(&engine);
    c.ok("BEGIN");
    c.ok(&format!("DECLARE w CURSOR WITHOUT HOLD FOR {SELECT_ALL}"));
    let id = c.txn.cursor_id("w").unwrap();
    assert!(!c.txn.close_abandoned_cursor(id));
    assert_eq!(c.fetch("FETCH 1 FROM w"), vec![1]);
}

#[test]
fn close_cursor_by_id_closes_without_hold_and_survives_rollback_to() {
    let (engine, path) = new_core();
    let _cleanup = CleanupGuard(path);
    let mut c = held_conn(&engine);
    c.ok("BEGIN");
    c.ok(&format!("DECLARE w CURSOR WITHOUT HOLD FOR {SELECT_ALL}"));
    c.ok("SAVEPOINT s");
    let id = c.txn.cursor_id("w").unwrap();
    c.txn.fail();
    assert_eq!(c.txn.status(), TransactionStatus::Failed);
    assert!(c.txn.close_cursor_by_id(id));
    c.ok("ROLLBACK TO s");
    assert_eq!(c.code("FETCH 1 FROM w"), "34000");
    assert!(!c.txn.close_cursor_by_id(id));
    c.ok("ROLLBACK");
}

#[test]
fn close_in_failed_txn_reaches_held_registry_and_survives_rollback() {
    let (engine, path) = new_core();
    let _cleanup = CleanupGuard(path);
    let mut c = held_conn(&engine);
    c.ok("BEGIN");
    c.ok(&format!("DECLARE h CURSOR WITH HOLD FOR {SELECT_ALL}"));
    let id = c.txn.cursor_id("h").unwrap();
    c.ok("COMMIT");
    c.ok("BEGIN");
    c.txn.fail();
    assert_eq!(c.txn.status(), TransactionStatus::Failed);
    assert!(c.txn.close_abandoned_cursor(id));
    c.ok("ROLLBACK");
    assert_eq!(c.code("FETCH 1 FROM h"), "34000");
}

#[test]
fn pending_mark_rejects_fetch_and_move_with_55000_without_moving() {
    let (engine, path) = new_core();
    let _cleanup = CleanupGuard(path);
    let mut c = held_conn(&engine);
    c.ok("BEGIN");
    c.ok(&format!("DECLARE h CURSOR WITH HOLD FOR {SELECT_ALL}"));
    let id = c.txn.cursor_id("h").unwrap();
    c.ok("COMMIT");
    // 持ち越し後は Tx 登録簿から引けないため、held の id は宣言時に控えた値を使う。
    c.txn.set_cursor_rows_pending(id, true);
    assert_eq!(c.code("FETCH 1 FROM h"), "55000");
    assert_eq!(c.code("MOVE FORWARD 1 FROM h"), "55000");
    c.txn.set_cursor_rows_pending(id, false);
    assert_eq!(c.fetch("FETCH 1 FROM h"), vec![1]);
    c.txn.set_cursor_rows_pending(id, true);
    c.ok("CLOSE h");
    assert_eq!(c.code("FETCH 1 FROM h"), "34000");
}

#[test]
fn cursor_motion_is_recorded_only_on_success() {
    let (engine, path) = new_core();
    let _cleanup = CleanupGuard(path);
    let mut c = held_conn(&engine);
    c.ok("BEGIN");
    c.ok(&format!("DECLARE h CURSOR WITH HOLD FOR {SELECT_ALL}"));
    let id = c.txn.cursor_id("h").unwrap();
    assert_eq!(c.txn.take_cursor_motion(), None);
    c.ok("FETCH 1 FROM h");
    assert_eq!(c.txn.take_cursor_motion(), Some(id));
    assert_eq!(c.txn.take_cursor_motion(), None);
    c.ok("MOVE FORWARD 1 FROM h");
    assert_eq!(c.txn.take_cursor_motion(), Some(id));
    let _ = c.run("FETCH 1 FROM nope");
    assert_eq!(c.txn.take_cursor_motion(), None);
}
