//! `version()`・`current_database()`・`current_setting()`・`set_config()`（SQL-43・Issue #4528）の
//! 結合テスト。応答の一覧は `docs/design/system-catalog-tenant-boundary.md`「P4 の実装（#4528）」。

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::exec::{Cell, ColumnMeta, QueryResult};
use engine::sql::mode::SessionState;
use engine::sql::transaction::SessionTransaction;
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::temp_db;
use temp_db::{unique_db_path, CleanupGuard};

fn new_core(label: &str) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(label);
    let storage = Storage::open(&path).expect("open storage");
    (
        EngineCore::from_storage(storage, Box::new(CpuScalarProvider)),
        CleanupGuard(path),
    )
}

fn ctx_for(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn ddl_session() -> SessionState {
    let mut s = SessionState::default();
    s.allow_ddl();
    s
}

/// 接続の入口（wire）と同じ、Tx 状態を持つ経路で 1 文を実行する。
fn exec<'e>(
    core: &'e EngineCore,
    ctx: &PolicyContext,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'e>,
    sql: &str,
) -> Result<SqlOutcome, (&'static str, String)> {
    let parsed = core
        .parse_sql(sql)
        .map_err(|e| (e.wire_code(), e.client_message()))?;
    core.execute_parsed_in_txn(ctx, session, txn, &parsed)
        .map_err(|e| (e.wire_code(), e.client_message()))
}

struct Conn<'e> {
    core: &'e EngineCore,
    ctx: PolicyContext,
    session: SessionState,
    txn: SessionTransaction<'e>,
}

impl<'e> Conn<'e> {
    fn new(core: &'e EngineCore, tenant: &str) -> Self {
        let mut session = ddl_session();
        session.bind_resolution_tenant(tenant);
        Conn {
            core,
            ctx: ctx_for(tenant),
            session,
            txn: core.new_session_transaction(),
        }
    }

    fn run(&mut self, sql: &str) -> Result<SqlOutcome, (&'static str, String)> {
        exec(self.core, &self.ctx, &mut self.session, &mut self.txn, sql)
    }

    fn ok(&mut self, sql: &str) -> SqlOutcome {
        self.run(sql)
            .unwrap_or_else(|e| panic!("{sql:?} should succeed: {e:?}"))
    }

    fn query(&mut self, sql: &str) -> QueryResult {
        match self.ok(sql) {
            SqlOutcome::Query(r) | SqlOutcome::Show(r) => r,
            other => panic!("expected rows for {sql:?}, got {other:?}"),
        }
    }

    fn text(&mut self, sql: &str) -> String {
        let r = self.query(sql);
        match r.rows.first().and_then(|row| row.cells.first()) {
            Some(Cell::Text(s)) => s.clone(),
            other => panic!("expected text for {sql:?}, got {other:?}"),
        }
    }

    fn code(&mut self, sql: &str) -> &'static str {
        match self.run(sql) {
            Ok(o) => panic!("{sql:?} should be rejected, got {o:?}"),
            Err((code, _)) => code,
        }
    }

    fn time_zone(&self) -> String {
        self.session.time_zone().display().to_string()
    }
}

fn column_names(r: &QueryResult) -> Vec<&str> {
    r.columns
        .iter()
        .map(|c| match c {
            ColumnMeta::Computed { name, .. } => name.as_str(),
            other => panic!("expected Computed column, got {other:?}"),
        })
        .collect()
}

#[test]
fn read_functions_return_fixed_and_session_values() {
    let (core, _g) = new_core("sql4528-read");
    let mut c = Conn::new(&core, "alice");
    let r = c.query(
        "SELECT version(), current_database(), current_setting('server_version_num'), \
         pg_catalog.version(), pg_catalog.current_setting('SERVER_VERSION')",
    );
    assert_eq!(
        column_names(&r),
        [
            "version",
            "current_database",
            "current_setting",
            "version",
            "current_setting"
        ]
    );
    let cells = &r.rows[0].cells;
    let expected = [
        "PostgreSQL 14.0 (fandhe-db)",
        "fandhe_db",
        "140000",
        "PostgreSQL 14.0 (fandhe-db)",
        "14.0",
    ];
    for (cell, want) in cells.iter().zip(expected) {
        assert_eq!(cell, &Cell::Text(want.to_string()));
    }
    let n = c.query("SELECT current_setting('server_version_num')::integer");
    assert_eq!(n.rows[0].cells[0], Cell::SignedInteger(140000));
    assert_eq!(
        c.query("SELECT current_setting(NULL)").rows[0].cells[0],
        Cell::Null
    );
    c.session.bind_database_name(Some("app_db"));
    assert_eq!(c.text("SELECT current_database()"), "app_db");
}

#[test]
fn current_setting_matches_show_for_every_key_that_has_show() {
    let (core, _g) = new_core("sql4528-show");
    let mut c = Conn::new(&core, "alice");
    let keys = [
        "TimeZone",
        "search_path",
        "statement_timeout",
        "row_security",
        "hnsw.ef_search",
        "hnsw.iterative_scan",
        "hnsw.max_scan_tuples",
    ];
    let check = |c: &mut Conn<'_>| {
        for key in keys {
            let shown = c.text(&format!("SHOW {key}"));
            let got = c.text(&format!("SELECT current_setting('{key}')"));
            assert_eq!(got, shown, "{key}");
        }
    };
    check(&mut c);
    for sql in [
        "SET TIME ZONE 'Asia/Tokyo'",
        "SET search_path = public",
        "SET statement_timeout = 5000",
        "SET row_security = off",
        "SET hnsw.ef_search = 77",
        "SET hnsw.iterative_scan = off",
        "SET hnsw.max_scan_tuples = 123",
    ] {
        c.ok(sql);
    }
    check(&mut c);
    assert_eq!(c.text("SELECT current_setting('timezone')"), "Asia/Tokyo");
    assert_eq!(c.text("SELECT current_setting('client_encoding')"), "UTF8");
}

/// tracked: #3562
/// intentional: docs/design/system-catalog-tenant-boundary.md
#[test]
fn unlisted_keys_and_other_forms_are_rejected_without_echoing_input() {
    let (core, _g) = new_core("sql4528-reject-read");
    let mut c = Conn::new(&core, "alice");
    let forbidden = c.run("SELECT current_setting('fandhe_db.tenant')");
    let unknown = c.run("SELECT current_setting('no_such_key_xyz')");
    assert_eq!(forbidden.as_ref().err(), unknown.as_ref().err());
    let (code, message) = unknown.expect_err("unknown key");
    assert_eq!(code, "42704");
    assert!(!message.contains("no_such_key_xyz"), "{message}");

    for (sql, code) in [
        ("SELECT current_setting('role')", "42704"),
        ("SELECT current_setting('session_authorization')", "42704"),
        ("SELECT current_setting('restore_generation')", "42704"),
        ("SELECT version(1)", "42883"),
        ("SELECT current_database('x')", "42883"),
        ("SELECT current_setting()", "42883"),
        ("SELECT current_setting('a', 'b', 'c')", "42883"),
    ] {
        assert_eq!(c.code(sql), code, "{sql}");
    }
    for sql in [
        "SELECT current_setting('server_version', true)",
        "SELECT current_setting(upper('server_version'))",
    ] {
        assert_eq!(c.code(sql), "0A000", "{sql}");
    }
    for sql in [
        "SELECT * FROM pg_catalog.pg_settings",
        "SELECT * FROM information_schema.tables",
    ] {
        assert_eq!(c.code(sql), "0A000", "{sql}");
    }
}

/// tracked: #3562
#[test]
fn set_config_changes_time_zone_and_follows_transaction_rollback() {
    let (core, _g) = new_core("sql4528-set");
    let mut c = Conn::new(&core, "alice");
    let initial = c.time_zone();
    let r = c.query("SELECT set_config('TimeZone', 'Asia/Tokyo', false)");
    assert_eq!(column_names(&r), ["set_config"]);
    assert_eq!(r.rows[0].cells[0], Cell::Text("Asia/Tokyo".to_string()));
    assert_eq!(c.time_zone(), "Asia/Tokyo");
    // NULL は既定へ戻す。`is_local` の NULL・文字列は偽。
    assert_eq!(c.text("SELECT set_config('timezone', NULL, NULL)"), initial);
    assert_eq!(
        c.text("SELECT pg_catalog.set_config('TimeZone', 'Asia/Tokyo', 'off') AS z"),
        "Asia/Tokyo"
    );

    c.ok("SET TIME ZONE 'UTC'");
    c.ok("BEGIN");
    c.text("SELECT set_config('TimeZone', 'Asia/Tokyo', false)");
    c.ok("ROLLBACK");
    assert_eq!(c.time_zone(), "UTC");

    c.ok("BEGIN");
    c.ok("SAVEPOINT s");
    c.text("SELECT set_config('TimeZone', 'Asia/Tokyo', false)");
    c.ok("ROLLBACK TO s");
    assert_eq!(c.time_zone(), "UTC");
    c.ok("COMMIT");

    c.ok("BEGIN READ ONLY");
    c.text("SELECT set_config('TimeZone', 'Asia/Tokyo', false)");
    c.ok("COMMIT");
    assert_eq!(c.time_zone(), "Asia/Tokyo");

    // DDL を積んだ Tx でも `SET TimeZone` と同じく受理する。
    c.ok("BEGIN");
    c.ok("CREATE TABLE ddl_t (id INTEGER PRIMARY KEY)");
    c.text("SELECT set_config('TimeZone', 'UTC', false)");
    c.ok("COMMIT");
    assert_eq!(c.time_zone(), "UTC");

    for ddl in ["DROP TABLE ddl_t", "CREATE SCHEMA ddl_s"] {
        c.ok("BEGIN");
        c.ok(ddl);
        c.text("SELECT set_config('TimeZone', 'UTC', false)");
        c.ok("ROLLBACK");
    }

    c.ok("BEGIN");
    assert_eq!(c.code("SELECT 1 / 0"), "22012");
    assert_eq!(
        c.code("SELECT set_config('TimeZone', 'Asia/Tokyo', false)"),
        "25P02"
    );
    c.ok("ROLLBACK");
    assert_eq!(c.time_zone(), "UTC");

    assert_eq!(
        c.code("SELECT set_config('TimeZone', 'Bad/Zone', false)"),
        "22023"
    );
    for sql in [
        "SELECT set_config('TimeZone', 'Asia/Tokyo', true)",
        "SELECT set_config('TimeZone', 'Asia/Tokyo', 'on')",
    ] {
        assert_eq!(c.code(sql), "0A000", "{sql}");
    }
    assert_eq!(c.time_zone(), "UTC");
}

/// Issue #4586: 出力項目に無い式キーを持つ `set_config` は専用形にせず、固定の `0A000` で拒否する。
// 式キーの評価に失敗しうる間は適用しない。PostgreSQL は一部を受理する。
// tracked: #4586
#[test]
fn set_config_with_distinct_on_expression_keys_is_rejected_without_applying() {
    let (core, _g) = new_core("sql4528-set-hidden-keys");
    let mut c = Conn::new(&core, "alice");
    c.ok("SET application_name = 'before'");
    let call = "set_config('application_name', 'after', false)";
    let statements = [
        format!("SELECT DISTINCT ON (1 / 0) {call}"),
        format!("SELECT DISTINCT ON (1 + 1) {call}"),
        format!("SELECT DISTINCT ON (nosuchfn()) {call}"),
        format!("SELECT DISTINCT ON (nextval('s')) {call}"),
        format!("SELECT DISTINCT ON (count(*) + 1) {call} ORDER BY count(*) + 1"),
        format!("SELECT DISTINCT ON (1) {call} ORDER BY 1, nextval('s')"),
    ];
    for sql in &statements {
        assert_eq!(c.code(sql), "0A000", "{sql}");
        assert_eq!(c.text("SHOW application_name"), "before", "{sql}");
        c.ok("BEGIN");
        assert_eq!(c.code(sql), "0A000", "{sql}");
        c.ok("ROLLBACK");
        assert_eq!(c.text("SHOW application_name"), "before", "{sql}");
    }
    // 式キーが無ければ専用形のまま適用する。
    c.ok(&format!("SELECT DISTINCT ON (1) {call} ORDER BY 1"));
    assert_eq!(c.text("SHOW application_name"), "after");
}

/// intentional: docs/design/system-catalog-tenant-boundary.md
#[test]
fn set_config_rejections_keep_42601_and_leave_settings_unchanged() {
    let (core, _g) = new_core("sql4528-reject-set");
    let mut c = Conn::new(&core, "alice");
    c.ok("CREATE TABLE t (a TEXT)");
    c.ok("SET TIME ZONE 'UTC'");
    let before = |c: &mut Conn<'_>| {
        [
            c.text("SHOW TimeZone"),
            c.text("SHOW search_path"),
            c.text("SHOW row_security"),
        ]
    };
    let state = before(&mut c);
    // 変更できないキーは、値・`is_local` が不正でもキーの拒否（`42601`）が先に出る。
    for sql in [
        "SELECT set_config('fandhe_db.tenant', 'tenant-b', false)",
        "SELECT set_config('role', 'bob', false)",
        "SELECT set_config('session_authorization', 'bob', false)",
        "SELECT set_config('row_security', 'off', false)",
        "SELECT set_config('search_path', 'tenant_b', false)",
        "SELECT set_config('server_version', '1', false)",
        "SELECT set_config('no_such_key', 'x', false)",
        "SELECT set_config('Fandhe_DB.Tenant', 'tenant-b', false)",
        "SELECT pg_catalog.set_config('role', 'bob', false)",
        "SELECT set_config('role', 'bob', true)",
        "SELECT set_config(NULL, 'x', false)",
        "SELECT set_config('Time' || 'Zone', 'UTC', false)",
        "SELECT set_config('TimeZone', 1, false)",
        "SELECT set_config('TimeZone', 'Asia/Tokyo', 'maybe')",
        "SELECT set_config('TimeZone', 'Asia/Tokyo')",
        "SELECT set_config('TimeZone', 'Asia/Tokyo', false), 1",
        "SELECT set_config('TimeZone', 'Asia/Tokyo', false) WHERE true",
        "SELECT set_config('TimeZone', 'Asia/Tokyo', false) LIMIT 1",
        "SELECT upper(set_config('TimeZone', 'Asia/Tokyo', false))",
        "SELECT 1 HAVING set_config('TimeZone', 'Asia/Tokyo', false) = 'x'",
    ] {
        assert_eq!(c.code(sql), "42601", "{sql}");
    }
    // 専用形の外の位置は位置ごとの既存の SQLSTATE で拒否し、設定は変わらない。
    let call = "set_config('TimeZone', 'Asia/Tokyo', false)";
    for (sql, code) in [
        (format!("INSERT INTO t (a) SELECT {call}"), "42601"),
        (format!("CREATE TABLE c AS SELECT {call}"), "42601"),
        (format!("SELECT {call} UNION ALL SELECT 'x'"), "0A000"),
        (format!("SELECT * FROM (SELECT {call}) AS d"), "42601"),
        (
            format!("WITH w AS (SELECT {call}) SELECT * FROM w"),
            "42601",
        ),
        (
            format!("DECLARE cur CURSOR WITH HOLD FOR SELECT {call}"),
            "42601",
        ),
        (format!("EXPLAIN ANALYZE SELECT {call}"), "42601"),
        (format!("SELECT a, {call} FROM t"), "42883"),
        (format!("DO $$ BEGIN PERFORM {call}; END $$"), "42601"),
    ] {
        assert_eq!(c.code(&sql), code, "{sql}");
    }
    assert_eq!(before(&mut c), state);
}

/// intentional: docs/design/system-catalog-tenant-boundary.md
#[test]
fn routine_bodies_cannot_apply_set_config_or_see_outer_values() {
    let (core, _g) = new_core("sql4528-routine");
    let mut c = Conn::new(&core, "alice");
    c.ok("SET TIME ZONE 'UTC'");
    c.ok(
        "CREATE FUNCTION f_set() RETURNS text LANGUAGE plpgsql AS $$ \
         BEGIN PERFORM set_config('TimeZone', 'Asia/Tokyo', false); RETURN 'x'; END $$",
    );
    assert_eq!(c.code("SELECT f_set()"), "42601");
    assert_eq!(c.time_zone(), "UTC");
}

/// 定義の文脈では 4 関数を受理しない（値が接続ごとに変わるため）。
/// intentional: docs/design/system-catalog-tenant-boundary.md
#[test]
fn definition_contexts_reject_the_functions() {
    let (core, _g) = new_core("sql4528-definitions");
    let mut c = Conn::new(&core, "alice");
    c.ok("CREATE TABLE t (id INTEGER PRIMARY KEY, a TEXT)");
    let calls = [
        "version()",
        "current_database()",
        "current_setting('TimeZone')",
        "set_config('TimeZone', 'UTC', false)",
    ];
    for call in calls {
        let is_set = call.starts_with("set_config");
        for (sql, code) in [
            (format!("CREATE INDEX i ON t (({call}))"), "42P17"),
            (format!("CREATE INDEX i ON t (a) WHERE a = {call}"), "42P17"),
            (
                format!("CREATE TABLE g (a TEXT GENERATED ALWAYS AS ({call}) STORED)"),
                "42P17",
            ),
            (
                format!("CREATE TABLE k (a TEXT CHECK (a <> {call}))"),
                "42601",
            ),
            (
                format!("CREATE TABLE d (a TEXT DEFAULT {call})"),
                if is_set { "0A000" } else { "42601" },
            ),
            (format!("CREATE VIEW v AS SELECT {call}"), "42601"),
            (
                format!("CREATE MATERIALIZED VIEW m AS SELECT {call}"),
                "42601",
            ),
            (
                format!("CREATE POLICY p ON t USING (a = {call})"),
                if is_set { "42883" } else { "0A000" },
            ),
            (format!("CREATE FUNCTION u() AS {call}"), "42883"),
        ] {
            assert_eq!(c.code(&sql), code, "{sql}");
        }
    }
}

#[test]
fn reserved_names_cannot_be_redefined() {
    let (core, _g) = new_core("sql4528-reserved");
    let mut c = Conn::new(&core, "alice");
    for name in [
        "version",
        "current_database",
        "current_setting",
        "set_config",
    ] {
        let sql = format!("CREATE FUNCTION {name}() RETURNS int LANGUAGE sql AS 'select 1'");
        assert_eq!(c.code(&sql), "42723", "{sql}");
    }
}

/// 他テナント（bob・carol）のオブジェクトと設定変更の有無で、alice の応答が変わらない。
#[test]
fn responses_do_not_depend_on_other_tenants() {
    let probes = [
        "SELECT version()",
        "SELECT current_database()",
        "SELECT current_setting('search_path')",
        "SELECT current_setting('TimeZone')",
        "SELECT current_setting('role')",
        "SELECT set_config('role', 'bob', false)",
        "SELECT set_config('TimeZone', 'UTC', false)",
    ];
    let observe = |with_others: bool| {
        let (core, _g) = new_core("sql4528-tenants");
        if with_others {
            for tenant in ["bob", "carol"] {
                let mut other = Conn::new(&core, tenant);
                let ctx = ctx_for(tenant);
                for sql in ["CREATE SCHEMA s_other", "CREATE TABLE s_other.t (a TEXT)"] {
                    core.execute_sql_in_session(&ctx, &mut other.session, sql)
                        .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
                }
                other.ok("CREATE ROLE other_role");
                other.ok("SELECT set_config('TimeZone', 'Asia/Tokyo', false)");
            }
        }
        let mut alice = Conn::new(&core, "alice");
        probes
            .iter()
            .map(|sql| format!("{:?}", alice.run(sql)))
            .collect::<Vec<_>>()
    };
    assert_eq!(observe(false), observe(true));
}

/// FROM の無い最上位の SELECT 以外の位置では、値を保存・参照する文を拒否する。
/// intentional: docs/design/system-catalog-tenant-boundary.md
#[test]
fn read_functions_are_rejected_outside_a_from_less_select() {
    let (core, _g) = new_core("sql4528-positions");
    let mut c = Conn::new(&core, "alice");
    c.ok("CREATE TABLE t (id INTEGER PRIMARY KEY, a TEXT)");
    for (i, call) in [
        "version()",
        "current_database()",
        "current_setting('TimeZone')",
    ]
    .into_iter()
    .enumerate()
    {
        c.ok("BEGIN");
        assert_eq!(
            c.code(&format!("DECLARE cur CURSOR FOR SELECT {call}")),
            "42601"
        );
        c.ok("ROLLBACK");
        for (sql, code) in [
            (
                format!("INSERT INTO t (id, a) SELECT 2, {call} USING OPERATION_ID 'p{i}'"),
                "0A000",
            ),
            (format!("CREATE TABLE c AS SELECT {call}"), "0A000"),
            (
                format!(
                    "MERGE INTO t USING (SELECT {call} AS a) AS s ON t.a = s.a \
                     WHEN MATCHED THEN DO NOTHING USING OPERATION_ID 'm{i}'"
                ),
                "0A000",
            ),
            (format!("SELECT {call} FROM t"), "0A000"),
            (format!("SELECT {call} UNION ALL SELECT 'x'"), "0A000"),
            (format!("SELECT * FROM (SELECT {call}) AS d"), "42601"),
            (
                format!("WITH w AS (SELECT {call}) SELECT * FROM w"),
                "42601",
            ),
            (format!("EXPLAIN SELECT {call}"), "42601"),
            (
                format!(
                    "WITH RECURSIVE r(a) AS (SELECT {call} UNION ALL \
                     SELECT a FROM r WHERE a = 'x') SELECT a FROM r"
                ),
                "0A000",
            ),
        ] {
            assert_eq!(c.code(&sql), code, "{sql}");
        }
    }
}

/// ルーチン本体の中の FROM の無い SELECT と式は自分のセッションの値を読め、本体の書き込み文・トリガ本体
/// へは外側の文の値が漏れない。`set_config` はどの本体からも適用できない。
/// intentional: docs/design/system-catalog-tenant-boundary.md
#[test]
fn routine_and_trigger_bodies_keep_the_boundary() {
    let (core, _g) = new_core("sql4528-bodies");
    let mut c = Conn::new(&core, "alice");
    let ctx = ctx_for("alice");
    for sql in [
        "CREATE TABLE t (id INTEGER PRIMARY KEY, a TEXT)",
        "SET TIME ZONE 'UTC'",
        "CREATE SCHEMA s",
        "CREATE TABLE s.u (id INTEGER PRIMARY KEY)",
        "CREATE TABLE s.w (id INTEGER PRIMARY KEY)",
        "CREATE FUNCTION f_read() RETURNS text LANGUAGE plpgsql AS $$ \
         DECLARE v text; BEGIN v := version(); RETURN v; END $$",
        "CREATE FUNCTION f_ins() RETURNS integer LANGUAGE plpgsql AS $$ \
         BEGIN INSERT INTO t (id, a) SELECT 9, version(); RETURN 1; END $$",
        "CREATE FUNCTION f_sql() RETURNS text LANGUAGE sql AS \
         'SELECT set_config(''TimeZone'', ''Asia/Tokyo'', false)'",
        "CREATE FUNCTION f_trg_set() RETURNS trigger LANGUAGE plpgsql AS $$ \
         BEGIN PERFORM set_config('TimeZone', 'Asia/Tokyo', false); RETURN NEW; END $$",
        "CREATE FUNCTION f_trg_read() RETURNS trigger LANGUAGE plpgsql AS $$ \
         DECLARE v text; BEGIN v := version(); RETURN NEW; END $$",
        "CREATE TRIGGER tg_set BEFORE INSERT ON s.u FOR EACH ROW EXECUTE FUNCTION f_trg_set()",
        "CREATE TRIGGER tg_read BEFORE INSERT ON s.w FOR EACH ROW EXECUTE FUNCTION f_trg_read()",
    ] {
        core.execute_sql_in_session(&ctx, &mut c.session, sql)
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    }
    assert_eq!(c.text("SELECT f_read()"), "PostgreSQL 14.0 (fandhe-db)");
    for (sql, code) in [
        ("SELECT f_ins(), version()", "0A000"),
        ("SELECT f_sql()", "42601"),
        (
            "INSERT INTO s.u (id) VALUES (1) USING OPERATION_ID 'u1'",
            "42601",
        ),
        (
            "INSERT INTO s.w (id) VALUES (1) USING OPERATION_ID 'w1'",
            "0A000",
        ),
        (
            "MERGE INTO t USING (SELECT set_config('TimeZone', 'Asia/Tokyo', false) AS a) AS s \
             ON t.a = s.a WHEN MATCHED THEN DO NOTHING USING OPERATION_ID 'm'",
            "42601",
        ),
    ] {
        let got = core
            .execute_sql_in_session(&ctx, &mut c.session, sql)
            .map(|_| "ok")
            .map_err(|e| e.wire_code());
        assert_eq!(got, Err(code), "{sql}");
    }
    assert_eq!(c.time_zone(), "UTC");
}
