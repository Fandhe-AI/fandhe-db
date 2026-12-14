//! `CLOSE ALL`（Tx 登録簿と held 登録簿の全閉鎖）の結合テスト（WIRE-27。設計記録:
//! `docs/design/sql-cursor-with-hold.md` の「実装記録（#4406）」）。
//!
//! 受理は `accept_with_hold_cursors_for_tests` で開けた engine だけで通る（本番では閉じている）。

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

fn ctx() -> PolicyContext {
    PolicyContext::with_visibilities("alice", [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

struct Conn<'e> {
    engine: &'e EngineCore,
    session: SessionState,
    txn: SessionTransaction<'e>,
}

impl<'e> Conn<'e> {
    fn with(engine: &'e EngineCore, session: SessionState) -> Self {
        Self {
            engine,
            session,
            txn: engine.new_session_transaction(),
        }
    }

    /// 運用者権限つき（DDL 可・ACL を引かない）の接続。
    fn operator(engine: &'e EngineCore) -> Self {
        let mut session = SessionState::default();
        session.allow_ddl();
        assert!(session.bind_resolution_tenant("alice"));
        Self::with(engine, session)
    }

    /// 初期ロール相当（ID 1 の `adm`）の接続。
    fn admin(engine: &'e EngineCore) -> Self {
        let mut session = SessionState::default();
        assert!(session.bind_resolution_tenant("alice"));
        session.bind_role_ids(1, 1);
        session.grant_bootstrap_all_privileges();
        session.allow_ddl();
        Self::with(engine, session)
    }

    /// ロール ID `id` に束縛した接続。
    fn role(engine: &'e EngineCore, id: u64) -> Self {
        let mut session = SessionState::default();
        assert!(session.bind_resolution_tenant("alice"));
        session.bind_role_ids(id, id);
        Self::with(engine, session)
    }

    fn run(&mut self, sql: &str) -> Result<SqlOutcome, SqlSurfaceError> {
        self.engine
            .execute_sql_in_txn(&ctx(), &mut self.session, &mut self.txn, sql)
    }

    fn ok(&mut self, sql: &str) {
        self.run(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }

    fn code(&mut self, sql: &str) -> String {
        self.run(sql).expect_err(sql).wire_code().to_string()
    }

    fn rows(&mut self, sql: &str) -> usize {
        match self.run(sql).unwrap_or_else(|e| panic!("{sql}: {e}")) {
            SqlOutcome::Fetch(r) => r.rows.len(),
            other => panic!("{sql}: {other:?}"),
        }
    }

    fn close_all(&mut self) {
        match self.run("CLOSE ALL;") {
            Ok(SqlOutcome::CloseCursor) => {}
            other => panic!("CLOSE ALL;: {other:?}"),
        }
    }
}

fn new_core(open: bool) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path("sql-cursor-close-all");
    let storage = Storage::open(&path).expect("open storage");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    let core = if open {
        core.accept_with_hold_cursors_for_tests()
    } else {
        core
    };
    let mut op = Conn::operator(&core);
    op.ok("CREATE TABLE tb (n INTEGER)");
    for i in 1..=3 {
        op.ok(&format!(
            "INSERT INTO tb (n) VALUES ({i}) USING OPERATION_ID 'seed-{i}'"
        ));
    }
    (core, CleanupGuard(path))
}

fn decl(name: &str, hold: bool) -> String {
    let h = if hold { " WITH HOLD" } else { "" };
    format!("DECLARE {name} SCROLL CURSOR{h} FOR SELECT n FROM tb LIMIT 100")
}

// tracked: #4408
#[test]
fn close_all_is_42601_on_the_default_engine() {
    let (core, _g) = new_core(false);
    let mut c = Conn::operator(&core);
    assert_eq!(c.code("CLOSE ALL;"), "42601");
    assert_eq!(c.txn.status(), TransactionStatus::Idle);
    c.ok("BEGIN");
    c.ok(&decl("t", false));
    assert_eq!(c.code("CLOSE ALL"), "42601");
    assert_eq!(c.txn.status(), TransactionStatus::Failed);
}

#[test]
fn close_all_closes_both_registries() {
    let (core, _g) = new_core(true);
    let mut c = Conn::operator(&core);
    c.ok(&decl("h1", true));
    c.ok("BEGIN");
    c.ok(&decl("h2", true));
    c.ok("COMMIT");
    c.ok("BEGIN");
    c.ok(&decl("t", false));
    assert_eq!(c.rows("FETCH 1 FROM h1"), 1);
    c.close_all();
    for n in ["h1", "h2", "t"] {
        assert_eq!(c.code(&format!("FETCH 1 FROM {n}")), "34000", "{n}");
        // 失敗した文で Tx は Failed になるため作り直す。
        c.ok("ROLLBACK");
        c.ok("BEGIN");
    }
}

#[test]
fn close_all_on_idle_closes_held_and_succeeds_when_empty() {
    let (core, _g) = new_core(true);
    let mut c = Conn::operator(&core);
    c.close_all();
    c.ok(&decl("h", true));
    c.close_all();
    assert_eq!(c.code("FETCH 1 FROM h"), "34000");
    assert_eq!(c.txn.status(), TransactionStatus::Idle);
}

#[test]
fn close_all_releases_the_charge_for_new_declares() {
    let (core, _g) = new_core(true);
    let mut c = Conn::operator(&core);
    c.ok("BEGIN");
    for i in 0..8 {
        c.ok(&decl(&format!("t{i}"), false));
    }
    c.ok("COMMIT");
    c.ok("BEGIN");
    for i in 0..8 {
        c.ok(&decl(&format!("h{i}"), true));
    }
    c.ok("COMMIT");
    c.close_all();
    for i in 0..16 {
        c.ok(&decl(&format!("n{i}"), true));
    }
}

#[test]
fn close_all_is_not_undone_by_rollback() {
    let (core, _g) = new_core(true);
    let mut c = Conn::operator(&core);
    c.ok(&decl("h", true));
    c.ok("BEGIN");
    c.close_all();
    c.ok("ROLLBACK");
    assert_eq!(c.code("FETCH 1 FROM h"), "34000");

    c.ok("BEGIN");
    c.ok(&decl("t", false));
    c.ok("SAVEPOINT s");
    c.close_all();
    c.ok("ROLLBACK TO s");
    assert_eq!(c.code("FETCH 1 FROM t"), "34000");
}

#[test]
fn close_all_ignores_role_of_the_held_cursor() {
    let (core, _g) = new_core(true);
    let mut op = Conn::operator(&core);
    for r in ["adm", "ra", "rb"] {
        op.ok(&format!("CREATE ROLE {r}"));
    }
    let mut adm = Conn::admin(&core);
    adm.ok("GRANT rb TO ra");
    adm.ok("GRANT SELECT ON tb TO ra");
    adm.ok("GRANT SELECT ON tb TO rb");
    let mut r = Conn::role(&core, 2);
    r.ok(&decl("h", true));
    r.ok("SET ROLE rb");
    assert_eq!(r.code("FETCH 1 FROM h"), "34000");
    r.close_all();
    r.ok("RESET ROLE");
    assert_eq!(r.code("FETCH 1 FROM h"), "34000");
}

#[test]
fn close_all_in_failed_txn_is_25p02_and_keeps_held() {
    let (core, _g) = new_core(true);
    let mut c = Conn::operator(&core);
    c.ok(&decl("h", true));
    assert_eq!(c.rows("FETCH 1 FROM h"), 1);
    c.ok("BEGIN");
    assert_eq!(c.code("SELECT * FROM no_such_table_zz"), "42P01");
    assert_eq!(c.code("CLOSE ALL;"), "25P02");
    c.ok("ROLLBACK");
    assert_eq!(c.rows("FETCH 1 FROM h"), 1);

    c.ok("BEGIN");
    c.ok("SAVEPOINT s");
    assert_eq!(c.code("SELECT * FROM no_such_table_zz"), "42P01");
    assert_eq!(c.code("CLOSE ALL;"), "25P02");
    c.ok("ROLLBACK TO s");
    c.ok("COMMIT");
    assert_eq!(c.rows("FETCH 1 FROM h"), 1);
}

#[test]
fn close_all_passes_search_path_gate_with_temp_table() {
    let (core, _g) = new_core(true);
    let mut c = Conn::operator(&core);
    c.ok("CREATE TEMP TABLE tt (a INTEGER)");
    c.ok(&decl("h", true));
    c.ok("SET search_path TO pg_temp");
    c.close_all();
    c.ok("SET search_path TO public");
    assert_eq!(c.code("FETCH 1 FROM h"), "34000");
}

#[test]
fn quoted_all_reads_as_close_all() {
    let (core, _g) = new_core(true);
    let mut c = Conn::operator(&core);
    c.ok(&decl("h", true));
    c.ok("CLOSE \"ALL\"");
    assert_eq!(c.code("FETCH 1 FROM h"), "34000");
}

#[test]
fn all_is_still_rejected_as_a_cursor_name() {
    let (core, _g) = new_core(true);
    let mut c = Conn::operator(&core);
    assert_eq!(
        c.code("DECLARE ALL CURSOR FOR SELECT n FROM tb LIMIT 1"),
        "42601"
    );
    c.ok("BEGIN");
    assert_eq!(
        c.code("DECLARE ALL CURSOR FOR SELECT n FROM tb LIMIT 1"),
        "42601"
    );
}
