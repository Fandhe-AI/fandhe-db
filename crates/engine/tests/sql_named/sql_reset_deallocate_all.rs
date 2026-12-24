//! `RESET ALL` と `DEALLOCATE ALL` の結合テスト（Issue #4575。WIRE-27・TASK-348 のポインタ。設計記録:
//! `docs/design/discard-all.md`）。層 A（engine）。層 B は wire-server の `wire27_reset_deallocate_all`。

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::mode::SessionState;
use engine::sql::transaction::{SessionTransaction, TransactionStatus};
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::temp_db;
use temp_db::{unique_db_path, CleanupGuard};

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

struct Conn<'e> {
    engine: &'e EngineCore,
    caller: PolicyContext,
    session: SessionState,
    txn: SessionTransaction<'e>,
}

impl<'e> Conn<'e> {
    fn operator(engine: &'e EngineCore) -> Self {
        let mut session = SessionState::default();
        session.allow_ddl();
        assert!(session.bind_resolution_tenant("alice"));
        session.apply_startup_time_zone(
            engine::datetime::SessionTimeZone::parse_setting("Asia/Tokyo").expect("tz"),
        );
        session.apply_startup_row_security(false);
        session.apply_default_statement_timeout(std::time::Duration::from_millis(7000));
        Self {
            engine,
            caller: ctx("alice"),
            session,
            txn: engine.new_session_transaction(),
        }
    }

    fn run(&mut self, sql: &str) -> Result<SqlOutcome, SqlSurfaceError> {
        self.engine
            .execute_sql_in_txn(&self.caller, &mut self.session, &mut self.txn, sql)
    }

    fn ok(&mut self, sql: &str) -> SqlOutcome {
        self.run(sql).unwrap_or_else(|e| panic!("{sql}: {e}"))
    }

    fn code(&mut self, sql: &str) -> String {
        self.run(sql).expect_err(sql).wire_code().to_string()
    }

    fn reset_all(&mut self) {
        assert!(matches!(self.ok("RESET ALL"), SqlOutcome::ResetAll));
    }

    fn deallocate_all(&mut self) {
        assert!(matches!(
            self.ok("DEALLOCATE ALL"),
            SqlOutcome::DeallocateAll
        ));
    }

    fn timeout_ms(&self) -> u128 {
        self.session.statement_timeout().as_millis()
    }
}

fn new_core() -> (EngineCore, CleanupGuard) {
    let path = unique_db_path("sql-reset-deallocate-all");
    let storage = Storage::open(&path).expect("open storage");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    (core, CleanupGuard(path))
}

#[test]
fn reset_all_returns_to_the_startup_values() {
    let (core, _g) = new_core();
    let mut c = Conn::operator(&core);
    c.ok("SET TIME ZONE 'UTC'");
    c.ok("SET search_path TO pg_temp");
    c.ok("SET row_security = on");
    c.ok("SET statement_timeout = 5000");
    c.ok("SET SESSION CHARACTERISTICS AS TRANSACTION READ ONLY");
    c.reset_all();
    assert_eq!(c.session.time_zone().display(), "Asia/Tokyo");
    assert!(!c.session.row_security());
    assert_eq!(c.timeout_ms(), 7000);
    assert_eq!(c.session.default_access_mode(), None);
    assert!(!c.session.search_path_hides_public());
    assert_eq!(c.txn.status(), TransactionStatus::Idle);
}

#[test]
fn reset_all_follows_the_transaction() {
    let (core, _g) = new_core();
    let mut c = Conn::operator(&core);
    c.ok("SET statement_timeout = 3000");
    for (end, expected) in [("ROLLBACK", 3000), ("COMMIT", 7000)] {
        c.ok("BEGIN");
        c.ok("SET statement_timeout = 4000");
        c.reset_all();
        assert_eq!(c.timeout_ms(), 7000);
        c.ok(end);
        assert_eq!(c.timeout_ms(), expected, "{end}");
        c.ok("SET statement_timeout = 3000");
    }
    c.ok("BEGIN");
    c.ok("SAVEPOINT a");
    c.reset_all();
    c.ok("ROLLBACK TO a");
    assert_eq!(c.timeout_ms(), 3000);
    c.ok("ROLLBACK");
}

#[test]
fn reset_all_discards_set_local_restore_values() {
    let (core, _g) = new_core();
    let mut c = Conn::operator(&core);
    for (end, expected) in [("ROLLBACK", Some(500)), ("COMMIT", None)] {
        c.ok("SET hnsw.max_scan_tuples = 500");
        c.ok("BEGIN");
        c.ok("SET LOCAL hnsw.max_scan_tuples = 700");
        c.reset_all();
        c.ok(end);
        assert_eq!(c.session.hnsw_max_scan_tuples(), expected, "{end}");
    }
}

#[test]
fn reset_all_keeps_the_read_only_transaction_read_only() {
    let (core, _g) = new_core();
    let mut c = Conn::operator(&core);
    c.ok("BEGIN READ ONLY");
    c.reset_all();
    assert_eq!(c.code("CREATE TABLE t (n INTEGER)"), "25006");
    c.ok("ROLLBACK");
}

#[test]
fn reset_all_does_not_reset_the_role() {
    let (core, _g) = new_core();
    let mut c = Conn::operator(&core);
    c.ok("CREATE ROLE adm");
    c.ok("CREATE ROLE ra NOINHERIT");
    c.ok("CREATE ROLE rb");
    let mut session = SessionState::default();
    assert!(session.bind_resolution_tenant("alice"));
    session.bind_role_ids(1, 1);
    session.grant_bootstrap_all_privileges();
    session.allow_ddl();
    c.session = session;
    c.ok("GRANT rb TO ra");
    let mut session = SessionState::default();
    assert!(session.bind_resolution_tenant("alice"));
    session.bind_role_ids(2, 2);
    c.session = session;
    c.ok("SET ROLE rb");
    c.reset_all();
    assert_eq!(c.session.current_role_id(), Some(3));
    assert_eq!(c.session.session_role_id(), Some(2));
}

#[test]
fn a_failed_transaction_rejects_both_and_keeps_state() {
    let (core, _g) = new_core();
    let mut c = Conn::operator(&core);
    c.ok("SET statement_timeout = 3000");
    c.ok("BEGIN");
    assert_eq!(c.code("SELECT n FROM missing"), "42P01");
    assert_eq!(c.code("RESET ALL"), "25P02");
    assert_eq!(c.code("DEALLOCATE ALL"), "25P02");
    assert!(!c.txn.take_deallocate_all(), "拒否は合図を立てない");
    c.ok("ROLLBACK");
    assert_eq!(c.timeout_ms(), 3000);
}

#[test]
fn deallocate_all_signal_is_not_undone_by_the_transaction() {
    let (core, _g) = new_core();
    let mut c = Conn::operator(&core);
    c.deallocate_all();
    assert!(c.txn.take_deallocate_all());
    assert!(!c.txn.take_deallocate_all(), "合図は一度だけ取り出せる");
    for begin in ["BEGIN", "BEGIN READ ONLY"] {
        c.ok(begin);
        c.deallocate_all();
        c.ok("ROLLBACK");
        assert!(c.txn.take_deallocate_all(), "{begin}");
    }
    c.ok("BEGIN");
    c.ok("SAVEPOINT a");
    c.deallocate_all();
    c.ok("ROLLBACK TO a");
    assert_eq!(c.code("SELECT n FROM missing"), "42P01");
    c.ok("ROLLBACK");
    assert!(c.txn.take_deallocate_all());
}

#[test]
fn both_work_with_temp_tables_a_changed_search_path_and_pending_ddl() {
    let (core, _g) = new_core();
    let mut c = Conn::operator(&core);
    c.ok("CREATE TEMP TABLE \"all\" (n INTEGER)");
    c.ok("SET search_path TO pg_temp");
    c.deallocate_all();
    c.reset_all();
    assert!(c.session.has_temp_tables(), "一時表は残る");
    c.ok("BEGIN");
    c.ok("CREATE TABLE t (n INTEGER)");
    c.reset_all();
    c.deallocate_all();
    c.ok("COMMIT");
    assert!(c.txn.take_deallocate_all());
}

// intentional: docs/design/discard-all.md
#[test]
fn named_and_malformed_forms_are_rejected() {
    let (core, _g) = new_core();
    let mut c = Conn::operator(&core);
    for sql in ["DEALLOCATE nope", "DEALLOCATE PREPARE nope"] {
        assert_eq!(c.code(sql), "0A000", "{sql}");
    }
    for sql in [
        "DEALLOCATE",
        "DEALLOCATE ALL x",
        "DEALLOCATE 'x'",
        "RESET",
        "RESET ALL foo",
        "RESET ALL, x",
        "SET ALL TO DEFAULT",
    ] {
        assert_eq!(c.code(sql), "42601", "{sql}");
    }
    assert!(!c.txn.take_deallocate_all());
}

// intentional: docs/design/discard-all.md
#[test]
fn entries_without_a_connection_context_do_not_pretend_success() {
    let (core, _g) = new_core();
    let mut c = Conn::operator(&core);
    let e = core
        .execute_sql_in_session(&c.caller, &mut c.session, "DEALLOCATE ALL")
        .expect_err("DEALLOCATE ALL");
    assert_eq!(e.wire_code(), "0A000");
    c.ok("SET statement_timeout = 3000");
    let out = core
        .execute_sql_in_session(&c.caller, &mut c.session, "RESET ALL")
        .expect("RESET ALL は渡したセッションを変える");
    assert!(matches!(out, SqlOutcome::ResetAll));
    assert_eq!(c.timeout_ms(), 7000);
    for sql in ["RESET ALL", "DEALLOCATE ALL"] {
        let e = core.execute_sql(&ctx("alice"), sql).expect_err(sql);
        assert_eq!(e.wire_code(), "42601", "{sql}");
    }
}

// intentional: docs/design/discard-all.md
#[test]
fn procedural_bodies_never_run_either() {
    let (core, _g) = new_core();
    let mut c = Conn::operator(&core);
    c.ok("SET statement_timeout = 3000");
    for sql in [
        "DO $$ BEGIN RESET ALL; END $$",
        "DO $$ BEGIN EXECUTE 'RESET ALL'; END $$",
        "DO $$ BEGIN EXECUTE 'DEALLOCATE ALL'; END $$",
    ] {
        let code = c.code(sql);
        assert!(code == "0A000" || code == "42601", "{sql}: {code}");
    }
    assert_eq!(c.timeout_ms(), 3000);
    assert!(!c.txn.take_deallocate_all());
}

/// 入れ子の実行（`EXECUTE`・関数の本体）でも 2 文は実行されない。定義時か呼び出し時のどちらかで拒否され、
/// 設定は変わらず、wire 層への合図も立たない。
// intentional: docs/design/discard-all.md
#[test]
fn function_bodies_never_run_either() {
    let (core, _g) = new_core();
    let mut c = Conn::operator(&core);
    c.ok("SET statement_timeout = 3000");
    for (i, stmt) in ["RESET ALL", "DEALLOCATE ALL"].iter().enumerate() {
        let bodies = [
            format!("RETURNS INTEGER LANGUAGE plpgsql AS $$ BEGIN {stmt}; RETURN 1; END $$"),
            format!(
                "RETURNS INTEGER LANGUAGE plpgsql AS $$ BEGIN EXECUTE '{stmt}'; RETURN 1; END $$"
            ),
            format!("RETURNS INTEGER LANGUAGE sql AS $$ {stmt} $$"),
        ];
        for (j, body) in bodies.iter().enumerate() {
            let def = format!("CREATE FUNCTION f_{i}_{j}() {body}");
            if c.run(&def).is_ok() {
                let call = format!("SELECT f_{i}_{j}()");
                assert!(c.run(&call).is_err(), "{def}");
            }
            assert_eq!(c.timeout_ms(), 3000, "{def}");
            assert!(!c.txn.take_deallocate_all(), "{def}");
            assert_eq!(c.txn.status(), TransactionStatus::Idle, "{def}");
        }
    }
}
