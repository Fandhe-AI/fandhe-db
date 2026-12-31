//! `DISCARD ALL`（セッション状態の一括初期化）の結合テスト（WIRE-27・TASK-348。設計記録:
//! `docs/design/discard-all.md`）。層 A（engine）。層 B は wire-server の `wire27_discard_all`。
//!
//! 既定の engine で受理する。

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
    fn with(engine: &'e EngineCore, tenant: &str, session: SessionState) -> Self {
        Self {
            engine,
            caller: ctx(tenant),
            session,
            txn: engine.new_session_transaction(),
        }
    }

    /// 運用者権限つき（DDL 可・ACL を引かない）の接続。
    fn operator(engine: &'e EngineCore, tenant: &str) -> Self {
        let mut session = SessionState::default();
        session.allow_ddl();
        assert!(session.bind_resolution_tenant(tenant));
        Self::with(engine, tenant, session)
    }

    /// 初期ロール相当（`adm`。全権限・DDL 可）の接続。
    fn admin(engine: &'e EngineCore, tenant: &str, id: u64) -> Self {
        let mut session = SessionState::default();
        assert!(session.bind_resolution_tenant(tenant));
        session.bind_role_ids(id, id);
        session.grant_bootstrap_all_privileges();
        session.allow_ddl();
        Self::with(engine, tenant, session)
    }

    /// ロール ID `id` に束縛した ACL の対象の接続。
    fn role(engine: &'e EngineCore, tenant: &str, id: u64) -> Self {
        let mut session = SessionState::default();
        assert!(session.bind_resolution_tenant(tenant));
        session.bind_role_ids(id, id);
        Self::with(engine, tenant, session)
    }

    fn run(&mut self, sql: &str) -> Result<SqlOutcome, SqlSurfaceError> {
        self.engine
            .execute_sql_in_txn(&self.caller, &mut self.session, &mut self.txn, sql)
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
            SqlOutcome::Query(r) => r.rows.len(),
            other => panic!("{sql}: {other:?}"),
        }
    }

    fn discard(&mut self) {
        match self.run("DISCARD ALL") {
            Ok(SqlOutcome::DiscardAll) => {}
            other => panic!("DISCARD ALL: {other:?}"),
        }
    }
}

fn new_core() -> (EngineCore, CleanupGuard) {
    let path = unique_db_path("sql-discard-all");
    let storage = Storage::open(&path).expect("open storage");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    (core, CleanupGuard(path))
}

/// 世界: ロール `adm`（ID 1）・`ra`（ID 2）・`rb`（ID 3）。`rb` だけが表 `tb`（3 行）を読め、`ra` は `rb` へ `SET ROLE` できる。
fn world(core: &EngineCore) {
    let mut op = Conn::operator(core, "alice");
    op.ok("CREATE ROLE adm");
    // `ra` は権限を継承しない（`SET ROLE rb` した間だけ `rb` の権限で読める）。
    op.ok("CREATE ROLE ra NOINHERIT");
    op.ok("CREATE ROLE rb");
    let mut adm = Conn::admin(core, "alice", 1);
    adm.ok("CREATE TABLE tb (n INTEGER)");
    for i in 1..=3 {
        adm.ok(&format!(
            "INSERT INTO tb (n) VALUES ({i}) USING OPERATION_ID 'seed-{i}'"
        ));
    }
    adm.ok("GRANT rb TO ra");
    adm.ok("GRANT SELECT ON tb TO rb");
}

#[test]
fn discard_all_is_accepted_and_returns_the_tag_outcome() {
    let (core, _g) = new_core();
    let mut c = Conn::operator(&core, "alice");
    c.discard();
    c.ok("discard all;");
    assert_eq!(c.txn.status(), TransactionStatus::Idle);
    assert!(c.txn.take_discard_all(), "wire 層への合図が立つ");
    assert!(!c.txn.take_discard_all(), "合図は一度だけ取り出せる");
}

#[test]
fn set_role_returns_to_the_session_role() {
    let (core, _g) = new_core();
    world(&core);
    let mut r = Conn::role(&core, "alice", 2);
    assert_eq!(r.code("SELECT n FROM tb"), "42501");
    r.ok("SET ROLE rb");
    assert_eq!(r.session.current_role_id(), Some(3));
    assert_eq!(r.rows("SELECT n FROM tb"), 3);
    r.discard();
    assert_eq!(r.session.current_role_id(), Some(2));
    assert_eq!(r.session.session_role_id(), Some(2));
    assert_eq!(r.code("SELECT n FROM tb"), "42501");
}

#[test]
fn every_session_setting_returns_to_its_startup_value() {
    let (core, _g) = new_core();
    let mut c = Conn::operator(&core, "alice");
    // 起動時の値（reset 値）を持つ項目は、`default()` ではなくその値へ戻る。
    c.session.apply_startup_time_zone(
        engine::datetime::SessionTimeZone::parse_setting("Asia/Tokyo").expect("tz"),
    );
    c.session.apply_startup_row_security(false);
    c.session
        .apply_default_statement_timeout(std::time::Duration::from_millis(7000));
    let tz_before = c.session.time_zone().display().to_string();
    c.ok("SET TIME ZONE 'UTC'");
    c.ok("SET search_mode = 'precision'");
    c.ok("SET search_path TO public");
    c.ok("SET row_security = on");
    c.ok("SET statement_timeout = 5000");
    c.ok("SET hnsw.ef_search = 200");
    c.ok("SET hnsw.iterative_scan = relaxed_order");
    c.ok("SET hnsw.max_scan_tuples = 500");
    c.ok("SET SESSION CHARACTERISTICS AS TRANSACTION READ ONLY");
    let epoch_before = c.session.search_path().clone();
    assert!(c.session.search_mode().is_some());
    assert_ne!(c.session.time_zone().display(), tz_before);
    assert!(c.session.row_security());
    assert_eq!(c.session.statement_timeout().as_millis(), 5000);
    assert!(c.session.default_access_mode().is_some());
    c.discard();
    assert_eq!(c.session.search_mode(), None);
    assert_eq!(c.session.time_zone().display(), tz_before);
    assert!(!c.session.row_security(), "起動時の row_security へ戻る");
    assert_eq!(c.session.statement_timeout().as_millis(), 7000);
    assert_eq!(c.session.hnsw_ef_search(), None);
    assert_eq!(c.session.hnsw_iterative_scan(), None);
    assert_eq!(c.session.hnsw_max_scan_tuples(), None);
    assert_eq!(c.session.default_access_mode(), None);
    assert_eq!(c.session.default_isolation_level(), None);
    assert_ne!(c.session.search_path(), &epoch_before);
}

#[test]
fn authentication_bound_values_are_kept() {
    let (core, _g) = new_core();
    world(&core);
    let mut a = Conn::admin(&core, "alice", 1);
    a.session.set_session_user("alice");
    a.discard();
    assert!(a.session.operator_privilege_active());
    assert!(a.session.owner_equivalent());
    assert_eq!(a.session.resolution_tenant(), Some("alice"));
    assert_eq!(a.session.current_role_id(), Some(1));
    assert_eq!(a.session.session_role_id(), Some(1));
    // DDL 権限を持たない接続が、DISCARD で権限を得ることはない。
    let mut r = Conn::role(&core, "alice", 2);
    r.discard();
    assert!(!r.session.operator_privilege_active());
    assert!(!r.session.owner_equivalent());
    assert_eq!(r.code("CREATE TABLE zz (n INTEGER)"), "42501");
}

#[test]
fn held_cursors_are_closed() {
    let (core, _g) = new_core();
    world(&core);
    let mut c = Conn::admin(&core, "alice", 1);
    c.ok("BEGIN");
    c.ok("DECLARE h SCROLL CURSOR WITH HOLD FOR SELECT n FROM tb LIMIT 100");
    c.ok("COMMIT");
    assert_eq!(c.rows("FETCH 1 FROM h"), 1);
    c.discard();
    assert_eq!(c.code("FETCH 1 FROM h"), "34000");
    assert_eq!(c.code("CLOSE h"), "34000");
}

#[test]
fn temp_tables_are_dropped_and_can_be_recreated() {
    let (core, _g) = new_core();
    let mut c = Conn::operator(&core, "alice");
    c.ok("CREATE TEMP TABLE tt (a INTEGER)");
    c.ok("INSERT INTO tt (a) VALUES (1)");
    assert_eq!(c.rows("SELECT a FROM tt"), 1);
    assert!(c.session.has_temp_tables());
    c.discard();
    assert!(!c.session.has_temp_tables());
    assert_eq!(c.code("SELECT a FROM tt"), "42P01");
    // 同名で作り直せ、前の行は見えない。
    c.ok("CREATE TEMP TABLE tt (a INTEGER)");
    assert_eq!(c.rows("SELECT a FROM tt"), 0);
}

#[test]
fn sequence_session_state_is_cleared() {
    let (core, _g) = new_core();
    let mut c = Conn::operator(&core, "alice");
    c.ok("CREATE SEQUENCE sq");
    c.ok("SELECT nextval('sq')");
    c.ok("SELECT currval('sq')");
    c.ok("SELECT lastval()");
    c.discard();
    assert_eq!(c.code("SELECT currval('sq')"), "55000");
    assert_eq!(c.code("SELECT lastval()"), "55000");
    // 採番自体（永続）は戻らない。
    c.ok("SELECT nextval('sq')");
}

#[test]
fn explicit_transaction_is_rejected_with_25001_and_state_is_kept() {
    let (core, _g) = new_core();
    world(&core);
    let mut r = Conn::role(&core, "alice", 2);
    r.ok("SET ROLE rb");
    r.ok("BEGIN");
    assert_eq!(r.code("DISCARD ALL"), "25001");
    assert_eq!(r.txn.status(), TransactionStatus::Failed);
    assert_eq!(r.code("SELECT 1"), "25P02");
    assert_eq!(r.code("DISCARD ALL"), "25P02");
    r.ok("ROLLBACK");
    assert_eq!(r.session.current_role_id(), Some(3), "拒否は状態を変えない");
    assert!(!r.txn.take_discard_all());
    // READ ONLY の Tx でも 25001（25006 ではない）。
    r.ok("BEGIN READ ONLY");
    assert_eq!(r.code("DISCARD ALL"), "25001");
    r.ok("ROLLBACK");
}

// intentional: docs/design/discard-all.md
#[test]
fn unsupported_forms_are_0a000_and_malformed_are_42601() {
    let (core, _g) = new_core();
    world(&core);
    let mut r = Conn::role(&core, "alice", 2);
    r.ok("SET ROLE rb");
    for sql in [
        "DISCARD PLANS",
        "DISCARD SEQUENCES",
        "DISCARD TEMP",
        "DISCARD TEMPORARY",
    ] {
        assert_eq!(r.code(sql), "0A000", "{sql}");
    }
    for sql in ["DISCARD", "DISCARD FOO", "DISCARD ALL x", "DISCARD ALL; x"] {
        assert_eq!(r.code(sql), "42601", "{sql}");
    }
    assert_eq!(r.session.current_role_id(), Some(3), "拒否は状態を変えない");
    assert!(!r.txn.take_discard_all());
}

// intentional: docs/design/discard-all.md
#[test]
fn entry_without_a_connection_context_is_rejected_without_changes() {
    let (core, _g) = new_core();
    world(&core);
    let mut r = Conn::role(&core, "alice", 2);
    r.ok("SET ROLE rb");
    let e = core
        .execute_sql_in_session(&r.caller, &mut r.session, "DISCARD ALL")
        .expect_err("DISCARD ALL");
    assert_eq!(e.wire_code(), "0A000");
    assert_eq!(r.session.current_role_id(), Some(3));
}

// intentional: docs/design/discard-all.md
#[test]
fn discard_inside_a_do_body_stays_rejected() {
    let (core, _g) = new_core();
    let mut c = Conn::operator(&core, "alice");
    let code = c.code("DO $$ BEGIN DISCARD ALL; END $$");
    assert!(code == "0A000" || code == "42601", "{code}");
    assert!(!c.txn.take_discard_all());
}

#[test]
fn tenant_visibility_does_not_widen() {
    let (core, _g) = new_core();
    world(&core);
    let mut a = Conn::admin(&core, "alice", 1);
    a.ok("INSERT INTO tb (n) VALUES (10) USING OPERATION_ID 'a-1'");
    let mut b = Conn::operator(&core, "bob");
    b.ok("INSERT INTO tb (n) VALUES (20) USING OPERATION_ID 'b-1'");
    let (a_before, b_before) = (a.rows("SELECT n FROM tb"), b.rows("SELECT n FROM tb"));
    a.discard();
    b.discard();
    assert_eq!(a.rows("SELECT n FROM tb"), a_before);
    assert_eq!(b.rows("SELECT n FROM tb"), b_before);
    assert_eq!(a.session.resolution_tenant(), Some("alice"));
    assert_eq!(b.session.resolution_tenant(), Some("bob"));
}

#[test]
fn session_only_udfs_are_dropped_and_catalog_udfs_are_kept() {
    use engine::sql::udf_call::{define_function, Expr};
    let (core, _g) = new_core();
    let mut c = Conn::operator(&core, "alice");
    c.ok("CREATE FUNCTION persisted(x) AS x + 1");
    define_function(
        c.session.udfs_mut(),
        "session_only",
        &[],
        &Expr::Number("42".to_string()),
    )
    .expect("define_function");
    assert!(c.session.udfs().get("session_only").is_some());
    c.discard();
    assert!(c.session.udfs().get("session_only").is_none());
    assert!(c.session.udfs().get("persisted").is_some());
}

/// 入れ子の実行（`EXECUTE`・関数の本体）では `DISCARD ALL` を実行しない。定義時か呼び出し時のどちらかで拒否され、
/// セッションは変わらず、wire 層への合図も立たない。
#[test]
fn nested_execution_never_runs_discard_all() {
    let (core, _g) = new_core();
    world(&core);
    let mut a = Conn::admin(&core, "alice", 1);
    a.ok("SET search_mode = 'precision'");
    let bodies = [
        (
            "DO $$ BEGIN EXECUTE 'DISCARD ALL'; END $$".to_string(),
            None,
        ),
        (
            "CREATE FUNCTION f_pl() RETURNS INTEGER LANGUAGE plpgsql AS $$ BEGIN DISCARD ALL; RETURN 1; END $$"
                .to_string(),
            Some("SELECT f_pl()"),
        ),
        (
            "CREATE FUNCTION f_ex() RETURNS INTEGER LANGUAGE plpgsql AS $$ BEGIN EXECUTE 'DISCARD ALL'; RETURN 1; END $$"
                .to_string(),
            Some("SELECT f_ex()"),
        ),
        (
            "CREATE FUNCTION f_sql() RETURNS INTEGER LANGUAGE sql AS $$ DISCARD ALL $$".to_string(),
            Some("SELECT f_sql()"),
        ),
    ];
    for (def, call) in bodies {
        let defined = a.run(&def);
        if let (Ok(_), Some(call)) = (&defined, call) {
            assert!(a.run(call).is_err(), "{call} must not run DISCARD ALL");
        } else if call.is_none() {
            assert!(defined.is_err(), "{def}");
        }
        assert!(a.session.search_mode().is_some(), "{def}");
        assert!(!a.txn.take_discard_all(), "{def}");
        assert_eq!(a.txn.status(), TransactionStatus::Idle, "{def}");
    }
}
