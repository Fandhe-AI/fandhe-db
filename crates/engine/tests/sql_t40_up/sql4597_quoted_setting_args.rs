//! `set_config()`・`current_setting()` の引数の引用付きの `"null"`・`"true"`・`"false"` を列参照として
//! 拒否する（SQL-43・Issue #4597）。応答の一覧は `docs/design/system-catalog-tenant-boundary.md`
//! 「P4 の実装（#4528）」。

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::exec::{Cell, QueryResult};
use engine::sql::mode::SessionState;
use engine::sql::transaction::SessionTransaction;
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::temp_db;
use temp_db::{unique_db_path, CleanupGuard};

const WORDS: [&str; 6] = [
    "\"null\"",
    "\"NULL\"",
    "\"true\"",
    "\"True\"",
    "\"false\"",
    "\"FALSE\"",
];

fn new_core(label: &str) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(label);
    let storage = Storage::open(&path).expect("open storage");
    (
        EngineCore::from_storage(storage, Box::new(CpuScalarProvider)),
        CleanupGuard(path),
    )
}

/// 接続の入口（wire）と同じ、Tx 状態を持つ経路で実行する 1 接続。
struct Conn<'e> {
    core: &'e EngineCore,
    ctx: PolicyContext,
    session: SessionState,
    txn: SessionTransaction<'e>,
}

impl<'e> Conn<'e> {
    fn new(core: &'e EngineCore, tenant: &str) -> Self {
        let mut session = SessionState::default();
        session.allow_ddl();
        session.bind_resolution_tenant(tenant);
        Conn {
            core,
            ctx: PolicyContext::with_visibilities(
                tenant,
                [Visibility::Public, Visibility::Private],
            )
            .expect("valid tenant"),
            session,
            txn: core.new_session_transaction(),
        }
    }

    fn run(&mut self, sql: &str) -> Result<SqlOutcome, (&'static str, String)> {
        let parsed = self
            .core
            .parse_sql(sql)
            .map_err(|e| (e.wire_code(), e.client_message()))?;
        self.core
            .execute_parsed_in_txn(&self.ctx, &mut self.session, &mut self.txn, &parsed)
            .map_err(|e| (e.wire_code(), e.client_message()))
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

    fn cell(&mut self, sql: &str) -> Cell {
        self.query(sql)
            .rows
            .first()
            .and_then(|row| row.cells.first())
            .cloned()
            .unwrap_or_else(|| panic!("expected a cell for {sql:?}"))
    }

    fn error(&mut self, sql: &str) -> (&'static str, String) {
        match self.run(sql) {
            Ok(o) => panic!("{sql:?} should be rejected, got {o:?}"),
            Err(e) => e,
        }
    }

    fn code(&mut self, sql: &str) -> &'static str {
        self.error(sql).0
    }

    fn time_zone(&mut self) -> Cell {
        self.cell("SHOW TimeZone")
    }

    /// 拒否され、`TimeZone` が自動コミットでも明示 Tx の中でも変わらないことを確かめる。
    fn rejects_without_applying(&mut self, sql: &str, code: &str) {
        let before = self.time_zone();
        assert_eq!(self.code(sql), code, "{sql}");
        assert_eq!(self.time_zone(), before, "{sql}");
        self.ok("BEGIN");
        assert_eq!(self.code(sql), code, "{sql}");
        self.ok("ROLLBACK");
        assert_eq!(self.time_zone(), before, "{sql}");
    }
}

/// 3 引数のどの位置の引用付きの語も `42601` で、設定は変わらない。
/// intentional: docs/design/system-catalog-tenant-boundary.md
#[test]
fn set_config_rejects_quoted_words_in_every_position() {
    let (core, _g) = new_core("sql4597-set");
    let mut c = Conn::new(&core, "alice");
    c.ok("SET TIME ZONE 'Europe/Paris'");
    for w in WORDS {
        for sql in [
            format!("SELECT set_config({w}, 'UTC', false)"),
            format!("SELECT set_config('TimeZone', {w}, false)"),
            format!("SELECT set_config('TimeZone', 'Asia/Tokyo', {w})"),
        ] {
            c.rejects_without_applying(&sql, "42601");
        }
    }
    for sql in [
        "SELECT set_config('TimeZone', ((\"null\")), false)",
        "SELECT pg_catalog.set_config('TimeZone', \"null\", false) AS z",
        "SELECT \"set_config\"('TimeZone', 'Asia/Tokyo', \"false\")",
        "SELECT set_config('TimeZone', \"null\"::text, false)",
    ] {
        c.rejects_without_applying(sql, "42601");
    }
}

/// 拒否の応答はキーで変わらず、値・キーを載せない（RLS-6）。
/// intentional: docs/design/system-catalog-tenant-boundary.md
#[test]
fn set_config_rejection_does_not_depend_on_the_key() {
    let (core, _g) = new_core("sql4597-key");
    let mut c = Conn::new(&core, "alice");
    let expected = c.error("SELECT set_config('TimeZone', \"null\", false)");
    assert_eq!(expected.0, "42601");
    for key in ["fandhe_db.tenant", "no_such_key_xyz", "role"] {
        let got = c.error(&format!("SELECT set_config('{key}', \"null\", false)"));
        assert_eq!(got, expected, "{key}");
    }
}

/// FROM の無い SELECT の `current_setting` は、同じ位置の列名と同じ `42703`。
/// intentional: docs/design/system-catalog-tenant-boundary.md
#[test]
fn current_setting_rejects_quoted_words_as_missing_columns() {
    let (core, _g) = new_core("sql4597-read");
    let mut c = Conn::new(&core, "alice");
    let column = c.error("SELECT current_setting(foo)");
    for w in WORDS {
        for sql in [
            format!("SELECT current_setting({w})"),
            format!("SELECT current_setting('TimeZone', {w})"),
        ] {
            assert_eq!(c.error(&sql), column, "{sql}");
        }
    }
    for sql in [
        "SELECT current_setting(((\"null\")))",
        "SELECT pg_catalog.current_setting(\"null\") AS z",
        "SELECT \"current_setting\"(\"null\")",
        "SELECT upper(current_setting(\"null\"))",
        "SELECT EXTRACT(YEAR FROM current_setting(\"null\")::timestamp)",
        "SELECT SUBSTRING('abc' FROM current_setting(\"true\")::integer)",
    ] {
        assert_eq!(c.error(sql), column, "{sql}");
    }
}

/// FROM のある文・集合演算・CTE でも定数として読まない。
/// intentional: docs/design/system-catalog-tenant-boundary.md
#[test]
fn current_setting_with_quoted_words_stays_rejected_in_other_statements() {
    let (core, _g) = new_core("sql4597-other");
    let mut c = Conn::new(&core, "alice");
    c.ok("CREATE TABLE kw (id INTEGER PRIMARY KEY, \"null\" TEXT, \"true\" TEXT, \"false\" TEXT)");
    for w in ["\"null\"", "\"true\"", "\"false\""] {
        for (sql, code) in [
            (format!("SELECT current_setting({w}) FROM kw"), "0A000"),
            (
                format!("SELECT current_setting({w}) UNION ALL SELECT 'x'"),
                "42703",
            ),
            (
                format!("SELECT 'x' UNION ALL SELECT current_setting({w})"),
                "42703",
            ),
            (
                format!("WITH q AS (SELECT current_setting({w})) SELECT * FROM q"),
                "42601",
            ),
        ] {
            assert_eq!(c.code(&sql), code, "{sql}");
        }
    }
}

/// 裸の `NULL`・`true`・`false` の扱いは引用付きの語の拒否に影響されない。
/// intentional: docs/design/system-catalog-tenant-boundary.md
#[test]
fn bare_keywords_keep_their_meaning() {
    let (core, _g) = new_core("sql4597-bare");
    let mut c = Conn::new(&core, "alice");
    let initial = c.time_zone();
    for (null, no) in [("NULL", "false"), ("null", "FALSE"), ("Null", "False")] {
        c.ok(&format!(
            "SELECT set_config('TimeZone', 'Asia/Tokyo', {no})"
        ));
        assert_eq!(c.time_zone(), Cell::Text("Asia/Tokyo".to_string()));
        c.ok(&format!("SELECT set_config('TimeZone', {null}, {null})"));
        assert_eq!(c.time_zone(), initial);
        assert_eq!(
            c.cell(&format!("SELECT current_setting({null})")),
            Cell::Null
        );
    }
    for sql in [
        "SELECT set_config('TimeZone', 'Asia/Tokyo', true)",
        "SELECT set_config('TimeZone', 'Asia/Tokyo', TRUE)",
        "SELECT current_setting('TimeZone', true)",
        "SELECT current_setting('TimeZone', FALSE)",
    ] {
        assert_eq!(c.code(sql), "0A000", "{sql}");
    }
}

/// 引用付きの同じ語を列名に持つ表の DDL・DML・SELECT は通る。
#[test]
fn quoted_keyword_columns_keep_working() {
    let (core, _g) = new_core("sql4597-columns");
    let mut c = Conn::new(&core, "alice");
    for sql in [
        "CREATE TABLE kw (id INTEGER PRIMARY KEY, \"null\" TEXT, \"true\" TEXT, \"false\" TEXT)",
        "INSERT INTO kw (id, \"null\", \"true\", \"false\") VALUES (1, 'a', 'b', 'c')",
        "UPDATE kw SET \"null\" = 'd', \"false\" = 'e' WHERE id = 1",
        "CREATE INDEX kw_i ON kw (\"null\", \"true\", \"false\")",
    ] {
        c.ok(sql);
    }
    let r = c.query("SELECT \"null\", \"true\", \"false\" FROM kw");
    let cells: Vec<Cell> = r.rows.iter().flat_map(|row| row.cells.clone()).collect();
    assert_eq!(cells, ["d", "b", "e"].map(|s| Cell::Text(s.to_string())));
    c.ok("DROP TABLE kw");
}

/// 2 関数と同じ名前の表・別名に続く列の並びは、引数として扱わない。
#[test]
fn column_lists_after_the_function_names_keep_working() {
    for name in ["set_config", "current_setting"] {
        let (core, _g) = new_core(&format!("sql4597-lists-{name}"));
        let mut c = Conn::new(&core, "alice");
        for sql in [
            format!("CREATE TABLE {name} (id INTEGER PRIMARY KEY, \"null\" TEXT, \"true\" TEXT, \"false\" TEXT)"),
            format!("INSERT INTO {name} (id, \"null\", \"false\") VALUES (1, 'a', 'b')"),
            format!("INSERT INTO {name} (id, \"true\") VALUES (2, 'c') RETURNING \"true\""),
            format!("CREATE INDEX {name}_i ON {name} (id, \"true\", \"false\")"),
            format!("SELECT \"null\", \"true\" FROM {name}"),
        ] {
            c.ok(&sql);
        }
        for sql in [
            "CREATE SCHEMA s".to_string(),
            format!("CREATE TABLE s.{name} (id INTEGER PRIMARY KEY, \"false\" TEXT)"),
            format!("INSERT INTO s.{name} (id, \"false\") VALUES (1, 'x')"),
        ] {
            core.execute_sql_in_session(&c.ctx, &mut c.session, &sql)
                .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        }
    }
    // 引用付きの語 1 列だけの並び。
    for name in ["set_config", "current_setting"] {
        let (core, _g) = new_core(&format!("sql4597-single-{name}"));
        let mut c = Conn::new(&core, "alice");
        c.ok(&format!(
            "CREATE TABLE {name} (\"true\" INTEGER PRIMARY KEY)"
        ));
        c.ok(&format!("INSERT INTO {name} (\"true\") VALUES (1)"));
    }
    let (core, _g) = new_core("sql4597-aliases");
    let mut c = Conn::new(&core, "alice");
    c.ok("CREATE TABLE t (id INTEGER PRIMARY KEY, a TEXT)");
    c.ok("INSERT INTO t (id, a) VALUES (1, 'x')");
    for sql in [
        "CREATE VIEW current_setting (a, \"true\") AS SELECT id, a FROM t",
        "WITH current_setting (a, \"null\") AS (SELECT id, a FROM t) SELECT \"null\" FROM current_setting",
        "WITH q AS (SELECT id FROM t), set_config (a, \"false\") AS (SELECT id, a FROM t) SELECT \"false\" FROM set_config",
        "SELECT \"true\" FROM (SELECT id, a FROM t) AS current_setting (b, \"true\")",
        "SELECT \"null\" FROM (SELECT id, a FROM t) set_config (b, \"null\")",
    ] {
        c.ok(sql);
    }
}

/// ルーチン本体と `DO` の `current_setting` は、作成は通り、実行が拒否になる。
/// intentional: docs/design/system-catalog-tenant-boundary.md
#[test]
fn current_setting_in_routine_bodies_is_rejected_when_executed() {
    let (core, _g) = new_core("sql4597-routine");
    let mut c = Conn::new(&core, "alice");
    for sql in [
        "DO $$ BEGIN PERFORM current_setting(\"null\"); END $$",
        "DO $$ DECLARE v text; BEGIN v := current_setting(\"null\"); END $$",
        "DO $$ DECLARE v text; BEGIN EXECUTE 'SELECT current_setting(\"null\")' INTO v; END $$",
    ] {
        assert_eq!(c.code(sql), "42703", "{sql}");
    }
    for sql in [
        "CREATE FUNCTION f_pl() RETURNS text LANGUAGE plpgsql AS $$ \
         BEGIN RETURN current_setting(\"null\"); END $$",
        "CREATE FUNCTION f_sql() RETURNS text LANGUAGE sql AS 'SELECT current_setting(\"null\")'",
        "CREATE FUNCTION f_std() RETURNS text LANGUAGE sql RETURN current_setting(\"null\")",
    ] {
        c.ok(sql);
    }
    for sql in ["SELECT f_pl()", "SELECT f_sql()", "SELECT f_std()"] {
        assert_eq!(c.code(sql), "42703", "{sql}");
    }
}

/// ルーチン本体の `set_config` は定義の時点で `42601`。`DO` も同じで、どれも設定は変わらない。
/// intentional: docs/design/system-catalog-tenant-boundary.md
#[test]
fn set_config_in_routine_bodies_is_rejected_when_defined() {
    let (core, _g) = new_core("sql4597-routine-set");
    let mut c = Conn::new(&core, "alice");
    c.ok("SET TIME ZONE 'Europe/Paris'");
    for sql in [
        "CREATE FUNCTION f_pl() RETURNS text LANGUAGE plpgsql AS $$ \
         BEGIN RETURN set_config('TimeZone', \"null\", false); END $$",
        "CREATE FUNCTION f_sql() RETURNS text LANGUAGE sql AS \
         'SELECT set_config(''TimeZone'', \"null\", false)'",
        "CREATE FUNCTION f_std() RETURNS text LANGUAGE sql \
         RETURN set_config('TimeZone', \"null\", false)",
        "DO $$ BEGIN PERFORM set_config('TimeZone', \"null\", false); END $$",
        "DO $$ DECLARE v text; BEGIN v := set_config('TimeZone', \"null\", false); END $$",
        "DO $$ BEGIN EXECUTE 'SELECT set_config(''TimeZone'', \"null\", false)'; END $$",
    ] {
        c.rejects_without_applying(sql, "42601");
    }
    for name in ["f_pl", "f_sql", "f_std"] {
        assert_eq!(c.code(&format!("SELECT {name}()")), "42883", "{name}");
    }
}

/// 定義・書き込みの文脈でも引用付きの語は定数にならない。
/// intentional: docs/design/system-catalog-tenant-boundary.md
#[test]
fn definition_and_write_contexts_reject_quoted_words() {
    let (core, _g) = new_core("sql4597-definitions");
    let mut c = Conn::new(&core, "alice");
    c.ok("SET TIME ZONE 'Europe/Paris'");
    c.ok("CREATE TABLE t (id INTEGER PRIMARY KEY, a TEXT)");
    c.ok("INSERT INTO t (id, a) VALUES (1, 'x')");
    for (call, code) in [
        ("set_config('TimeZone', \"null\", false)", "42601"),
        ("current_setting(\"null\")", "0A000"),
    ] {
        for sql in [
            format!("CREATE TABLE d (id INTEGER PRIMARY KEY, a TEXT DEFAULT {call})"),
            format!("CREATE TABLE k (id INTEGER PRIMARY KEY, a TEXT CHECK (a = {call}))"),
            format!("CREATE INDEX i ON t ({call})"),
            format!("CREATE INDEX i ON t (({call}))"),
            format!("INSERT INTO t (id, a) VALUES (2, {call})"),
            format!("UPDATE t SET a = {call} WHERE id = 1"),
        ] {
            c.rejects_without_applying(&sql, code);
        }
    }
    let r = c.query("SELECT a FROM t");
    let cells: Vec<Cell> = r.rows.iter().flat_map(|row| row.cells.clone()).collect();
    assert_eq!(cells, [Cell::Text("x".to_string())]);
}
