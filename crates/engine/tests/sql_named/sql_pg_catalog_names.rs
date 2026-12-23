//! `pg_catalog.` で修飾した組み込みの関数名・型名（Issue #4526。ポインタ: #3562 の P1）の結合テスト。
//!
//! 期待値は PostgreSQL 17 の実測（`scripts/pg17_compare/pg_catalog_names/*.scn`）。
//! `EngineCore::execute_sql_in_session` を production 経路にする。

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::recovery::required_op_id::LedgerMode;
use engine::sql::mode::SessionState;
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::temp_db::{unique_db_path, CleanupGuard};

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn open(path: &std::path::Path) -> EngineCore {
    EngineCore::from_storage(
        Storage::open(path).expect("open storage"),
        Box::new(CpuScalarProvider),
    )
    .with_ledger_mode(LedgerMode::CompareOnlyWithoutLedger)
}

fn session() -> SessionState {
    let mut s = SessionState::default();
    s.allow_ddl();
    s
}

fn run_as(core: &EngineCore, tenant: &str, s: &mut SessionState, sql: &str) -> String {
    match core.execute_sql_in_session(&ctx(tenant), s, sql) {
        Ok(SqlOutcome::Query(q)) => format!("{:?} {:?}", q.columns, q.rows),
        Ok(o) => format!("{o:?}"),
        Err(e) => format!("{}|{e}", e.wire_code()),
    }
}

struct World {
    core: EngineCore,
    s: SessionState,
    path: std::path::PathBuf,
    _guard: CleanupGuard,
}

impl World {
    fn new(label: &str) -> Self {
        let path = unique_db_path(label);
        let guard = CleanupGuard(path.clone());
        let mut w = World {
            core: open(&path),
            s: session(),
            path,
            _guard: guard,
        };
        w.ok("CREATE TABLE t (id BIGINT PRIMARY KEY, name TEXT, n INTEGER)");
        w.ok("INSERT INTO t (id, name, n) VALUES (1, 'Ab', 2), (2, 'cD', 3) USING OPERATION_ID 'seed'");
        w
    }

    /// 同じ保存先を開き直す（保存された定義の再読込を通す）。
    fn reopen(self) -> Self {
        let World {
            core, path, _guard, ..
        } = self;
        drop(core);
        let core = open(&path);
        let mut s = session();
        core.load_session_udfs(&ctx("alice"), &mut s)
            .expect("load functions");
        World {
            core,
            s,
            path,
            _guard,
        }
    }

    fn run(&mut self, sql: &str) -> String {
        run_as(&self.core, "alice", &mut self.s, sql)
    }

    fn ok(&mut self, sql: &str) -> String {
        match self
            .core
            .execute_sql_in_session(&ctx("alice"), &mut self.s, sql)
        {
            Ok(SqlOutcome::Query(q)) => format!("{:?} {:?}", q.columns, q.rows),
            Ok(o) => format!("{o:?}"),
            Err(e) => panic!("{sql}: {} {e}", e.wire_code()),
        }
    }

    fn code(&mut self, sql: &str) -> String {
        let out = self.run(sql);
        match out.split_once('|') {
            Some((code, _)) if code.len() == 5 => code.to_string(),
            _ => panic!("{sql} must fail, got {out}"),
        }
    }

    /// 修飾形の応答（列名・行・エラー）が未修飾と一致し、成功する。
    fn same(&mut self, qualified: &str) {
        // 修飾子は大文字小文字を問わず取り除く（同じ文どうしの比較にしない）。
        const QUALIFIER: &str = "pg_catalog.";
        let mut plain = qualified.to_string();
        while let Some(at) = plain.to_ascii_lowercase().find(QUALIFIER) {
            plain.replace_range(at..at + QUALIFIER.len(), "");
        }
        assert_ne!(plain, qualified);
        let want = self.ok(&plain);
        assert_eq!(self.ok(qualified), want, "{qualified}");
    }
}

#[test]
fn qualified_builtin_functions_match_unqualified() {
    let mut w = World::new("pgc-fn");
    for sql in [
        "SELECT pg_catalog.lower('A')",
        "SELECT PG_CATALOG.UPPER('a') AS u",
        "SELECT pg_catalog.substring('abc', 2)",
        "SELECT id FROM t WHERE pg_catalog.now() > '2000-01-01 00:00:00'::timestamptz LIMIT 10",
        "SELECT pg_catalog.current_schema()",
        "SELECT pg_catalog.current_schemas(true)",
        "SELECT pg_catalog.array_length(ARRAY[1,2], 1)",
        "SELECT pg_catalog.to_jsonb(1)",
        "SELECT pg_catalog.lower(name), pg_catalog.abs(n) FROM t ORDER BY id LIMIT 10",
        "SELECT id FROM t WHERE pg_catalog.lower(name) = 'ab' LIMIT 10",
        "SELECT id FROM t ORDER BY pg_catalog.lower(name) DESC LIMIT 10",
        "SELECT pg_catalog.lower(name), pg_catalog.count(*) FROM t GROUP BY pg_catalog.lower(name) LIMIT 10",
        "SELECT pg_catalog.count(DISTINCT n), pg_catalog.sum(n) FILTER (WHERE id > 1) FROM t",
        "SELECT pg_catalog.row_number() OVER (ORDER BY id) FROM t LIMIT 10",
        "SELECT pg_catalog.lower(name) AS materialized FROM t ORDER BY id LIMIT 1",
        "SELECT pg_catalog.count(*) AS materialized FROM t",
    ] {
        w.same(sql);
    }
    assert_eq!(
        w.ok("INSERT INTO t (id, name, n) VALUES (3, pg_catalog.lower('X'), 1) USING OPERATION_ID 'i3'"),
        w.ok("INSERT INTO t (id, name, n) VALUES (4, lower('X'), 1) USING OPERATION_ID 'i4'"),
    );
    w.ok("UPDATE t SET name = pg_catalog.upper(name) WHERE id = 3 USING OPERATION_ID 'u3'");
    let got = w.ok("SELECT name FROM t WHERE id = 3 LIMIT 1");
    assert!(got.contains("\"X\""), "{got}");
}

/// `for`・`similar` という列名は、`substring` の専用構文と取り違えない。
#[test]
fn substring_columns_named_for_and_similar_match_unqualified() {
    let mut w = World::new("pgc-substring-cols");
    w.ok("CREATE TABLE k (id BIGINT PRIMARY KEY, name TEXT, for INTEGER, similar INTEGER)");
    w.ok("INSERT INTO k (id, name, for, similar) VALUES (1, 'abc', 2, 2) USING OPERATION_ID 'k'");
    for sql in [
        "SELECT pg_catalog.substring(name, \"for\") FROM k LIMIT 1",
        "SELECT pg_catalog.substring(name, for) FROM k LIMIT 1",
        "SELECT pg_catalog.substring(name, similar) FROM k LIMIT 1",
        "SELECT pg_catalog.substring(name, 0 + for, similar) FROM k LIMIT 1",
        "SELECT pg_catalog.substring(name, for + similar - 2) FROM k LIMIT 1",
    ] {
        w.same(sql);
    }
}

#[test]
fn qualified_builtin_casts_match_unqualified() {
    let mut w = World::new("pgc-cast");
    for sql in [
        "SELECT '1'::pg_catalog.int4",
        "SELECT CAST('1' AS pg_catalog.int8)",
        "SELECT 'abc'::pg_catalog.varchar(2)",
        "SELECT '1.25'::pg_catalog.numeric(10, 1)",
        "SELECT '{1,2}'::pg_catalog.int4[]",
        "SELECT '1'::pg_catalog.oid",
        "SELECT '2020-01-01 00:00:00'::pg_catalog.timestamp",
        "SELECT 'int4'::pg_catalog.regtype",
        "SELECT 'public'::pg_catalog.regnamespace",
        "SELECT 'int4in'::pg_catalog.regproc",
        "SELECT n::pg_catalog.text FROM t ORDER BY id LIMIT 10",
    ] {
        w.same(sql);
    }
    // 長さ付きの `bit` はキャスト自体が未対応で、応答が未修飾と一致する。
    // intentional: docs/design/column-type-extension.md
    assert_eq!(
        w.run("SELECT '101'::pg_catalog.bit(2)"),
        w.run("SELECT '101'::bit(2)")
    );
}

#[test]
fn unknown_qualified_names_are_undefined_even_with_same_named_objects() {
    let mut w = World::new("pgc-unknown");
    w.ok("CREATE FUNCTION nosuch(x) AS x");
    w.ok("CREATE FUNCTION row_number() AS 7");
    w.ok("CREATE FUNCTION generate_series(x) AS x");
    w.ok("CREATE FUNCTION unnest(x) AS x");
    w.ok("CREATE TYPE mood AS ENUM ('a')");
    w.ok("CREATE SCHEMA s");
    w.ok("CREATE TYPE s.color AS ENUM ('a')");
    w.ok("SET search_path TO s, public");
    // intentional: docs/design/system-catalog-tenant-boundary.md
    for sql in [
        "SELECT pg_catalog.nosuch(1)",
        "SELECT pg_catalog.nosuch(1) FROM t LIMIT 1",
        "SELECT id FROM t WHERE pg_catalog.nosuch(n) = 1 LIMIT 1",
        "SELECT pg_catalog.row_number()",
        "SELECT pg_catalog.generate_series(1)",
        "SELECT pg_catalog.unnest(1)",
        "SELECT pg_catalog.coalesce(1)",
        "SELECT pg_catalog.greatest(1, 2)",
        "SELECT pg_catalog.visible()",
    ] {
        assert_eq!(w.code(sql), "42883", "{sql}");
    }
    // intentional: docs/design/system-catalog-tenant-boundary.md
    for sql in [
        "SELECT 'a'::pg_catalog.mood",
        "SELECT CAST('a' AS pg_catalog.color)",
        "SELECT 1::pg_catalog.integer",
        "SELECT 1::pg_catalog.bigint",
        "SELECT 1::pg_catalog.boolean",
        "SELECT 1::pg_catalog.float",
        "SELECT 1::pg_catalog.serial",
        "SELECT 1::pg_catalog.vector",
        "SELECT 1::pg_catalog.nosuch",
    ] {
        assert_eq!(w.code(sql), "42704", "{sql}");
    }
}

/// SCHEMA 配下の同名の関数と、ウィンドウ関数と同名の UDF は、修飾形から呼ばれない。
// intentional: docs/design/udf-catalog.md
#[test]
fn same_named_functions_do_not_capture_qualified_builtins() {
    let mut w = World::new("pgc-hijack");
    w.ok("CREATE SCHEMA s");
    w.ok("CREATE FUNCTION s.lower(x) AS 'hijacked'");
    w.ok("CREATE FUNCTION row_number() AS 7");
    w.ok("SET search_path TO s, public");
    // 作成先が SCHEMA でも、未修飾の組み込みと同名の関数は登録できない。
    assert_eq!(w.code("CREATE FUNCTION upper(x) AS 'hijacked'"), "42723");
    for (sql, want) in [
        ("SELECT pg_catalog.lower('A')", "Text(\"a\")"),
        ("SELECT pg_catalog.upper('a')", "Text(\"A\")"),
    ] {
        let got = w.ok(sql);
        assert!(got.contains(want), "{sql}: {got}");
    }
    let got = w.ok("SELECT pg_catalog.row_number() OVER (ORDER BY id) FROM t LIMIT 10");
    assert!(
        got.contains("(1)") && got.contains("(2)") && !got.contains("(7)"),
        "{got}"
    );
}

#[test]
fn listed_builtins_cannot_be_redefined() {
    let mut w = World::new("pgc-redefine");
    // intentional: docs/design/udf-catalog.md
    for name in ["lower", "count", "now", "substring", "to_jsonb", "setval"] {
        let sql = format!("CREATE FUNCTION {name}(x) AS x");
        assert_eq!(w.code(&sql), "42723", "{sql}");
    }
}

// intentional: docs/design/schema-tenant-namespace.md, docs/design/system-catalog-tenant-boundary.md
// tracked: #4532, #4533
#[test]
fn other_qualified_positions_stay_rejected() {
    let mut w = World::new("pgc-rejected");
    for sql in [
        "SELECT * FROM pg_catalog.t LIMIT 1",
        "CREATE TYPE pg_catalog.x AS ENUM ('a')",
        "CREATE TABLE u (id BIGINT PRIMARY KEY, m pg_catalog.int4)",
        "CREATE TABLE u (id BIGINT PRIMARY KEY, m pg_catalog.varchar(2))",
        "SELECT 'a'::pg_temp.int4",
        "SELECT 'a'::information_schema.int4",
        "SELECT '101'::pg_catalog.bit",
        "SELECT 'a'::pg_catalog.bpchar",
    ] {
        assert_eq!(w.code(sql), "0A000", "{sql}");
    }
    for sql in [
        "SELECT pg_temp.lower('A')",
        "SELECT information_schema.lower('A')",
        "SELECT pg_catalog.substring('abc' FROM 2)",
        "SELECT pg_catalog.int4(1)",
        "CREATE FUNCTION pg_catalog.f(x) AS x",
        "SELECT * FROM (SELECT id FROM t) pg_catalog.lower(x) LIMIT 1",
        "SELECT * FROM t pg_catalog.lower(x, y, z) LIMIT 1",
        "SELECT * FROM generate_series(1, 2) WITH ORDINALITY pg_catalog.lower(a, n) LIMIT 1",
    ] {
        assert_eq!(w.code(sql), "42601", "{sql}");
    }
    assert_eq!(
        w.code("SELECT * FROM pg_catalog.generate_series(1, 3) LIMIT 3"),
        "0A000"
    );
}

/// 名前で判定する既存の検査は、修飾形にも未修飾と同じように掛かる。
#[test]
fn name_based_gates_see_the_bare_name() {
    let mut w = World::new("pgc-gates");
    w.ok("CREATE SCHEMA s");
    w.ok("CREATE SEQUENCE s.q");
    let first = w.ok("SELECT pg_catalog.nextval('s.q')");
    assert!(first.contains("(1)"), "{first}");
    w.ok("SELECT pg_catalog.setval('s.q', 10)");
    assert_eq!(
        w.ok("SELECT currval('s.q')"),
        w.ok("SELECT pg_catalog.currval('s.q')")
    );
    for (qualified, plain) in [
        (
            "CREATE VIEW v1 AS SELECT 'int4'::pg_catalog.regtype AS r FROM t",
            "CREATE VIEW v2 AS SELECT 'int4'::regtype AS r FROM t",
        ),
        (
            "CREATE TABLE c1 (id BIGINT PRIMARY KEY, at TIMESTAMP CHECK (at < pg_catalog.now()))",
            "CREATE TABLE c2 (id BIGINT PRIMARY KEY, at TIMESTAMP CHECK (at < now()))",
        ),
        (
            "CREATE INDEX i1 ON t (pg_catalog.now())",
            "CREATE INDEX i2 ON t (now())",
        ),
    ] {
        let want = w.run(plain);
        let got = w.run(qualified);
        assert_eq!(got, want, "{qualified}");
    }
    // Tx の READ ONLY でも、修飾形の書き込み関数は未修飾と同じ扱い。
    let mut txn = w.core.new_session_transaction();
    let mut tx = |sql: &str| match w
        .core
        .execute_sql_in_txn(&ctx("alice"), &mut w.s, &mut txn, sql)
    {
        Ok(_) => "ok".to_string(),
        Err(e) => e.wire_code().to_string(),
    };
    tx("BEGIN READ ONLY");
    let plain = tx("SELECT nextval('s.q')");
    tx("ROLLBACK");
    tx("BEGIN READ ONLY");
    // intentional: docs/design/explicit-transaction.md
    assert_eq!(tx("SELECT pg_catalog.nextval('s.q')"), plain);
    assert_ne!(plain, "ok");
    tx("ROLLBACK");
}

#[test]
fn stored_definitions_keep_the_builtin_after_reopen() {
    let mut w = World::new("pgc-stored");
    w.ok("CREATE VIEW v AS SELECT id, pg_catalog.lower(name) AS l, n::pg_catalog.int8 AS m FROM t");
    w.ok("CREATE TABLE d (id BIGINT PRIMARY KEY, \
          name TEXT CHECK (pg_catalog.length(name) > 1), \
          def TEXT DEFAULT pg_catalog.upper('x'), \
          gen TEXT GENERATED ALWAYS AS (pg_catalog.lower(name)) STORED)");
    // 索引式は一意にして、再読込後の式の値を重複の有無で観測する。
    w.ok("CREATE UNIQUE INDEX di ON d ((pg_catalog.left(name, 1)))");
    // 非一意の式索引は値が応答に現れず解決先を固定できないので、作成と再読込後の書き込みだけを通す。
    w.ok("CREATE INDEX dn ON d (pg_catalog.upper(name))");
    w.ok(
        "CREATE FUNCTION up_case(x TEXT) RETURNS TEXT LANGUAGE sql AS $$ SELECT pg_catalog.upper(x) $$",
    );
    w.ok("CREATE FUNCTION low(x) AS pg_catalog.lower(x)");
    // ポリシーは一部の行だけが通る条件にする（無視されれば 3 行、別の関数なら 0 行になる）。
    w.ok("CREATE TABLE r (id BIGINT PRIMARY KEY, name TEXT)");
    w.ok("INSERT INTO r (id, name) VALUES (1, 'Ab'), (2, 'cD'), (3, 'AB') USING OPERATION_ID 'r'");
    w.ok("CREATE POLICY p ON r FOR SELECT USING (pg_catalog.initcap(name) = 'Ab')");
    w.ok("ALTER TABLE r ENABLE ROW LEVEL SECURITY");
    // 保存された式が、検索経路上の同名の関数へ移らないことも見る。
    w.ok("CREATE SCHEMA s");
    w.ok("CREATE FUNCTION s.initcap(x) AS 'Ab'");

    let mut w = w.reopen();
    w.ok("SET search_path TO s, public");
    let visible = w.ok("SELECT id FROM r ORDER BY id LIMIT 10");
    assert!(
        visible.contains("(1)") && !visible.contains("(2)") && visible.contains("(3)"),
        "{visible}"
    );
    w.ok("INSERT INTO d (id, name) VALUES (1, 'Ab') USING OPERATION_ID 'd1'");
    let row = w.ok("SELECT def, gen FROM d LIMIT 10");
    assert!(row.contains("\"X\"") && row.contains("\"ab\""), "{row}");
    // intentional: docs/design/system-catalog-tenant-boundary.md
    assert_eq!(
        w.code("INSERT INTO d (id, name) VALUES (2, 'a') USING OPERATION_ID 'd2'"),
        "23514"
    );
    // 先頭 1 文字が同じ値は重複し、大小の違いと末尾の一致は重複しない。
    assert_eq!(
        w.code("INSERT INTO d (id, name) VALUES (3, 'Ac') USING OPERATION_ID 'd3'"),
        "23505"
    );
    w.ok("INSERT INTO d (id, name) VALUES (4, 'ab') USING OPERATION_ID 'd4'");
    w.ok("INSERT INTO d (id, name) VALUES (5, 'cb') USING OPERATION_ID 'd5'");
    let view = w.ok("SELECT l, m FROM v ORDER BY id LIMIT 10");
    assert!(view.contains("\"ab\"") && view.contains("\"cd\""), "{view}");
    let routine = w.ok("SELECT up_case('ab')");
    assert!(routine.contains("\"AB\""), "{routine}");
    let udf = w.ok("SELECT low(name) FROM t ORDER BY id LIMIT 10");
    assert!(udf.contains("\"ab\"") && udf.contains("\"cd\""), "{udf}");
    // SCHEMA を含む検索経路では、未修飾の形でも public のビューの置換は 42501 になるので戻す。
    w.ok("SET search_path TO public");
    w.ok("CREATE OR REPLACE VIEW v AS SELECT id, pg_catalog.lower(name) AS l, n::pg_catalog.int8 AS m FROM t");
    w.ok("SELECT l FROM v LIMIT 10");
}

/// 他テナントの同名の UDF・ENUM・SCHEMA は、alice の応答を変えない。
#[test]
fn other_tenants_objects_do_not_change_responses() {
    let probes = [
        "SELECT pg_catalog.lower('A')",
        "SELECT pg_catalog.nosuch(1)",
        "SELECT pg_catalog.row_number()",
        "SELECT 'a'::pg_catalog.mood",
        "SELECT 'a'::pg_catalog.s",
        "SELECT pg_catalog.current_schema()",
        "SELECT '01:00'::pg_catalog.time",
        "SELECT '1'::pg_catalog.int4",
    ];
    let mut alone = World::new("pgc-tenant-alone");
    let want: Vec<String> = probes.iter().map(|p| alone.run(p)).collect();
    let mut shared = World::new("pgc-tenant-shared");
    for tenant in ["bob", "carol"] {
        let mut s = session();
        for sql in [
            "CREATE FUNCTION nosuch(x) AS x",
            "CREATE FUNCTION row_number() AS 7",
            "CREATE SCHEMA s",
        ] {
            let out = run_as(&shared.core, tenant, &mut s, sql);
            assert!(!out.contains("|"), "{tenant} {sql}: {out}");
        }
    }
    // public の型名は DB 全体で 1 つ。
    let out = run_as(
        &shared.core,
        "bob",
        &mut session(),
        "CREATE TYPE mood AS ENUM ('a')",
    );
    assert!(!out.contains("|"), "bob CREATE TYPE: {out}");
    let got: Vec<String> = probes.iter().map(|p| shared.run(p)).collect();
    assert_eq!(got, want);
}
