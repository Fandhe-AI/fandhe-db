//! `WITH HOLD` カーソルの解放の契機（`ROLLBACK`・`Failed` の後の `ROLLBACK`・復帰できる／できない文のエラー・
//! 上限超過・`CLOSE` の非巻き戻し）の結合テスト（WIRE-27・TASK-347・TASK-348・Issue #3341。
//! 設計記録: `docs/design/sql-cursor-with-hold.md` の D2・D5）。

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::mode::SessionState;
use engine::sql::transaction::{SessionTransaction, TransactionLimits, TransactionStatus};
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::temp_db;
use temp_db::{unique_db_path, CleanupGuard};

const SELECT_ALL: &str = "SELECT id FROM documents LIMIT 100";

fn new_core() -> (EngineCore, std::path::PathBuf) {
    use engine::catalog::{ColumnDef, ColumnType, TableSchema};
    let path = unique_db_path("sql-cursor-with-hold-release");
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

fn ddl_deferred_fk(engine: &EngineCore) {
    let mut ddl = SessionState::default();
    ddl.allow_ddl();
    for q in [
        "CREATE TABLE p (id BIGINT PRIMARY KEY)",
        "CREATE TABLE dc (id BIGINT PRIMARY KEY, pid BIGINT REFERENCES p DEFERRABLE INITIALLY DEFERRED)",
    ] {
        engine
            .execute_sql_in_session(&ctx("tenant-a"), &mut ddl, q)
            .unwrap_or_else(|e| panic!("{q}: {e}"));
    }
}

#[test]
fn failed_then_rollback_discards_new_and_keeps_old_position() {
    let (engine, path) = new_core();
    let _cleanup = CleanupGuard(path);
    seed(&engine, &ctx("tenant-a"), 1..=4);
    let mut c = Conn::new(&engine, "tenant-a");
    c.ok(&format!("DECLARE old CURSOR WITH HOLD FOR {SELECT_ALL}"));
    assert_eq!(c.fetch("FETCH 1 FROM old"), vec![1]);
    c.ok("BEGIN");
    c.ok(&format!("DECLARE n CURSOR WITH HOLD FOR {SELECT_ALL}"));
    assert_eq!(c.code("SELECT id FROM no_such_table LIMIT 1"), "42P01");
    assert_eq!(c.txn.status(), TransactionStatus::Failed);
    assert_eq!(c.code("COMMIT"), "25P02");
    assert_eq!(c.txn.status(), TransactionStatus::Failed);
    c.ok("ROLLBACK");
    assert_eq!(c.txn.status(), TransactionStatus::Idle);
    assert_eq!(c.code("FETCH 1 FROM n"), "34000");
    assert_eq!(c.fetch("FETCH 1 FROM old"), vec![2]);
}

#[test]
fn unrecoverable_error_discards_txn_holds_immediately() {
    let (engine, path) = new_core();
    let _cleanup = CleanupGuard(path);
    seed(&engine, &ctx("tenant-a"), 1..=3);
    let engine = engine.with_transaction_limits(TransactionLimits {
        max_statements: 2,
        ..TransactionLimits::default()
    });
    let mut c = Conn::new(&engine, "tenant-a");
    c.ok(&format!("DECLARE old CURSOR WITH HOLD FOR {SELECT_ALL}"));
    assert_eq!(c.fetch("FETCH 1 FROM old"), vec![1]);
    c.ok("BEGIN");
    c.ok(&format!("DECLARE n CURSOR WITH HOLD FOR {SELECT_ALL}"));
    c.ok("FETCH 1 FROM n");
    assert_eq!(c.code("FETCH 1 FROM n"), "54000");
    assert_eq!(c.txn.status(), TransactionStatus::Failed);
    assert_eq!(c.code("ROLLBACK TO s"), "25P02");
    c.ok("ROLLBACK");
    assert_eq!(c.code("FETCH 1 FROM n"), "34000");
    assert_eq!(c.fetch("FETCH 1 FROM old"), vec![2]);
}

#[test]
fn recoverable_error_keeps_holds_until_rollback_to() {
    let (engine, path) = new_core();
    let _cleanup = CleanupGuard(path);
    seed(&engine, &ctx("tenant-a"), 1..=3);
    let mut c = Conn::new(&engine, "tenant-a");
    c.ok("BEGIN");
    c.ok(&format!("DECLARE a CURSOR WITH HOLD FOR {SELECT_ALL}"));
    c.ok("SAVEPOINT s");
    c.ok(&format!("DECLARE b CURSOR WITH HOLD FOR {SELECT_ALL}"));
    assert_eq!(c.code("SELECT id FROM no_such_table LIMIT 1"), "42P01");
    assert_eq!(c.txn.status(), TransactionStatus::Failed);
    c.ok("ROLLBACK TO s");
    assert_eq!(c.txn.status(), TransactionStatus::InTransaction);
    c.ok("COMMIT");
    assert_eq!(c.fetch("FETCH 1 FROM a"), vec![1]);
    assert_eq!(c.code("FETCH 1 FROM b"), "34000");
}

#[test]
fn close_inside_later_txn_is_not_undone_by_failed_rollback() {
    let (engine, path) = new_core();
    let _cleanup = CleanupGuard(path);
    seed(&engine, &ctx("tenant-a"), 1..=3);
    let mut c = Conn::new(&engine, "tenant-a");
    c.ok(&format!("DECLARE h CURSOR WITH HOLD FOR {SELECT_ALL}"));
    c.ok(&format!("DECLARE g CURSOR WITH HOLD FOR {SELECT_ALL}"));
    c.ok("BEGIN");
    c.ok("CLOSE h");
    assert_eq!(c.code("SELECT id FROM no_such_table LIMIT 1"), "42P01");
    c.ok("ROLLBACK");
    assert_eq!(c.code("FETCH 1 FROM h"), "34000");
    assert_eq!(c.fetch("FETCH 1 FROM g"), vec![1]);
}

#[test]
fn limit_overflow_is_not_a_release_trigger() {
    let (engine, path) = new_core();
    let _cleanup = CleanupGuard(path);
    seed(&engine, &ctx("tenant-a"), 1..=3);
    let mut c = Conn::new(&engine, "tenant-a");
    for i in 0..16 {
        c.ok(&format!("DECLARE o{i} CURSOR WITH HOLD FOR {SELECT_ALL}"));
    }
    for i in 0..16 {
        assert_eq!(c.fetch(&format!("FETCH 1 FROM o{i}")), vec![1]);
    }
    assert_eq!(
        c.code(&format!("DECLARE extra CURSOR WITH HOLD FOR {SELECT_ALL}")),
        "54000"
    );
    for i in 0..16 {
        assert_eq!(c.fetch(&format!("FETCH 1 FROM o{i}")), vec![2], "o{i}");
    }
}

#[test]
fn implicit_final_commit_failure_closes_only_the_moved_cursor() {
    let (engine, path) = new_core();
    let _cleanup = CleanupGuard(path);
    seed(&engine, &ctx("tenant-a"), 1..=3);
    ddl_deferred_fk(&engine);
    let mut c = Conn::new(&engine, "tenant-a");
    c.ok(&format!("DECLARE h CURSOR WITH HOLD FOR {SELECT_ALL}"));
    c.ok(&format!("DECLARE g CURSOR WITH HOLD FOR {SELECT_ALL}"));
    c.engine
        .begin_implicit_transaction_for(&mut c.txn, &c.session, &["FETCH 1 FROM h"])
        .expect("begin implicit");
    c.ok("INSERT INTO dc (id, pid) VALUES (1, 99) USING OPERATION_ID 'dc1'");
    assert_eq!(c.fetch("FETCH 1 FROM h"), vec![1]);
    let moved = c.txn.take_cursor_motion().expect("moved id");
    assert_eq!(
        c.txn
            .commit_implicit(&mut c.session)
            .expect_err("deferred fk")
            .wire_code(),
        "23503"
    );
    assert!(c.txn.close_abandoned_cursor(moved));
    assert_eq!(c.code("FETCH 1 FROM h"), "34000");
    assert_eq!(c.fetch("FETCH 1 FROM g"), vec![1]);
}

#[test]
fn may_be_committed_close_request_closes_the_held_cursor() {
    let (engine, path) = new_core();
    let _cleanup = CleanupGuard(path);
    seed(&engine, &ctx("tenant-a"), 1..=3);
    let mut c = Conn::new(&engine, "tenant-a");
    c.ok(&format!("DECLARE h CURSOR WITH HOLD FOR {SELECT_ALL}"));
    c.ok(&format!("DECLARE g CURSOR WITH HOLD FOR {SELECT_ALL}"));
    c.engine
        .begin_implicit_transaction_for(&mut c.txn, &c.session, &["FETCH 1 FROM h"])
        .expect("begin implicit");
    assert_eq!(c.fetch("FETCH 1 FROM h"), vec![1]);
    let moved = c.txn.take_cursor_motion().expect("moved id");
    c.txn.commit_implicit(&mut c.session).expect("commit");
    assert!(c.txn.close_abandoned_cursor(moved));
    assert_eq!(c.code("FETCH 1 FROM h"), "34000");
    assert_eq!(c.fetch("FETCH 1 FROM g"), vec![1]);
}
