//! 引用付きの列 `"null"`・`"true"`・`"false"` を、式の位置でもリテラルではなく列参照として読む
//! （SQL-25・SQL-26・Issue #4620）。期待値は PostgreSQL 17 の結果（照合の入力は
//! `scripts/pg17_compare/quoted_keyword_columns/`）。

use engine::core::{CopyPlan, EngineCore};
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::exec::{Cell, QueryResult};
use engine::sql::mode::SessionState;
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::temp_db;
use temp_db::{unique_db_path, CleanupGuard};

fn open(path: &std::path::Path) -> EngineCore {
    let storage = Storage::open(path).expect("open storage");
    EngineCore::from_storage(storage, Box::new(CpuScalarProvider))
}

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn session(tenant: &str) -> SessionState {
    let mut s = SessionState::default();
    s.allow_ddl();
    assert!(s.bind_resolution_tenant(tenant));
    s
}

fn run(
    core: &EngineCore,
    s: &mut SessionState,
    tenant: &str,
    sql: &str,
) -> Result<SqlOutcome, &'static str> {
    // wire の入口と同じ、解析済みの文を Tx 状態つきで実行する経路。
    let parsed = core.parse_sql(sql).map_err(|e| e.wire_code())?;
    let mut txn = core.new_session_transaction();
    core.execute_parsed_in_txn(&ctx(tenant), s, &mut txn, &parsed)
        .map_err(|e| e.wire_code())
}

fn ok(core: &EngineCore, s: &mut SessionState, sql: &str) -> SqlOutcome {
    run(core, s, "alice", sql).unwrap_or_else(|e| panic!("{sql}: {e}"))
}

fn cell(c: &Cell) -> String {
    match c {
        Cell::Null => "-".to_string(),
        Cell::Text(t) => t.clone(),
        Cell::SignedInteger(n) => n.to_string(),
        Cell::Integer(n) => n.to_string(),
        Cell::Bool(b) => b.to_string(),
        other => format!("{other:?}"),
    }
}

fn grid(q: &QueryResult) -> String {
    q.rows
        .iter()
        .map(|r| r.cells.iter().map(cell).collect::<Vec<_>>().join(","))
        .collect::<Vec<_>>()
        .join(" ")
}

fn rows(core: &EngineCore, s: &mut SessionState, sql: &str) -> String {
    match ok(core, s, sql) {
        SqlOutcome::Query(q) => grid(&q),
        other => panic!("{sql}: {other:?}"),
    }
}

/// `qk` は 3 語を列名に持ち、`qn` は持たない。値は、リテラルと読むと必ず違う結果になる。
fn setup(label: &str) -> (std::path::PathBuf, CleanupGuard, EngineCore, SessionState) {
    let path = unique_db_path(label);
    let guard = CleanupGuard(path.clone());
    let core = open(&path);
    let mut s = session("alice");
    for sql in [
        r#"CREATE TABLE qk (n int PRIMARY KEY, "null" text, "true" boolean, "false" boolean, b boolean)"#,
        "CREATE TABLE qn (n int PRIMARY KEY, b boolean)",
        "INSERT INTO qk VALUES (1, 'n1', false, true, false), (2, 'n2', true, false, true), \
         (3, NULL, false, false, false)",
        "INSERT INTO qn VALUES (1, false), (2, true), (3, false)",
        // 同じ語を text 列に持つ表。
        r#"CREATE TABLE tk (n int PRIMARY KEY, "true" text, "false" int)"#,
        "INSERT INTO tk VALUES (1, 'a', 10), (2, NULL, 11)",
    ] {
        ok(&core, &mut s, sql);
    }
    (path, guard, core, s)
}

#[test]
fn quoted_keyword_columns_are_read_as_columns_in_queries() {
    let (_p, _g, core, mut s) = setup("sql4620-query");
    for (sql, want) in [
        (
            r#"SELECT n, coalesce("null", 'z') FROM qk ORDER BY n"#,
            "1,n1 2,n2 3,z",
        ),
        (
            r#"SELECT n, CASE WHEN n > 0 THEN "null" ELSE 'z' END FROM qk ORDER BY n"#,
            "1,n1 2,n2 3,-",
        ),
        (
            r#"WITH c AS (SELECT DISTINCT ON (coalesce("null", 'z')) n FROM qk) SELECT n FROM c ORDER BY n"#,
            "1 2 3",
        ),
        (
            r#"SELECT n, CASE "null" WHEN "null" THEN 'eq' ELSE 'ne' END FROM qk ORDER BY n"#,
            "1,eq 2,eq 3,ne",
        ),
        (
            r#"SELECT n, nullif("null", 'n1'), concat("null", 'z') FROM qk ORDER BY n"#,
            "1,-,n1z 2,n2,n2z 3,-,z",
        ),
        (r#"SELECT max("null"::text) FROM qk"#, "n2"),
        (r#"SELECT n FROM qk WHERE coalesce("null", 'z') = 'z'"#, "3"),
        (
            r#"SELECT coalesce("null", 'z'), count(*) FROM qk GROUP BY coalesce("null", 'z') ORDER BY 1"#,
            "n1,1 n2,1 z,1",
        ),
        (
            r#"SELECT coalesce("null", 'z') FROM qk WHERE n = 1 UNION ALL SELECT 'z'"#,
            "n1 z",
        ),
        (
            r#"(SELECT coalesce("null", 'z') FROM qk WHERE n = 2) UNION ALL (SELECT 'z')"#,
            "n2 z",
        ),
        (
            r#"SELECT n, (SELECT coalesce("null", 'z') FROM qk k WHERE k.n = 1) FROM qk WHERE n = 2"#,
            "2,n1",
        ),
        (
            r#"SELECT n FROM qn WHERE n = ANY (SELECT n FROM qk WHERE coalesce("null", 'z') = 'z')"#,
            "3",
        ),
        (
            r#"SELECT a.n FROM qk a JOIN qn x ON x.b = "true" ORDER BY a.n, x.n"#,
            "1 1 2 3 3",
        ),
        (
            r#"SELECT a.n FROM qk a JOIN qn x ON "false" = x.b ORDER BY a.n, x.n"#,
            "1 2 2 3 3",
        ),
        (
            r#"SELECT n, coalesce("true", 'z'), coalesce("false", 0) FROM tk ORDER BY n"#,
            "1,a,10 2,z,11",
        ),
        (r#"SELECT n FROM tk WHERE "true" = "true""#, "1"),
    ] {
        assert_eq!(rows(&core, &mut s, sql), want, "{sql}");
    }
}

/// 裸の `NULL`・`TRUE`・`FALSE` の読み方と、列が無い表の `42703`。
#[test]
fn bare_words_and_missing_columns_are_unchanged() {
    let (_p, _g, core, mut s) = setup("sql4620-bare");
    assert_eq!(
        rows(
            &core,
            &mut s,
            "SELECT n, coalesce(NULL, 'z') FROM qk ORDER BY n"
        ),
        "1,z 2,z 3,z"
    );
    assert_eq!(rows(&core, &mut s, "SELECT n FROM qk WHERE b = TRUE"), "2");
    for sql in [
        r#"SELECT coalesce("null", 'z') FROM qn"#,
        r#"SELECT n FROM qn WHERE "null" IS NULL"#,
        r#"SELECT n FROM qn WHERE n IN (SELECT n FROM qn WHERE coalesce("null", 'z') = 'z')"#,
    ] {
        assert_eq!(
            run(&core, &mut s, "alice", sql).err(),
            Some("42703"),
            "{sql}"
        );
    }
}

#[test]
fn quoted_keyword_columns_are_read_as_columns_in_writes_and_routines() {
    let (_p, _g, core, mut s) = setup("sql4620-write");
    for sql in [
        r#"CREATE TABLE d (n int PRIMARY KEY, "null" text, v text)"#,
        "INSERT INTO d VALUES (1, 'x', 'a'), (2, NULL, 'b')",
        r#"UPDATE d SET v = coalesce("null", 'z')"#,
    ] {
        ok(&core, &mut s, sql);
    }
    assert_eq!(
        rows(&core, &mut s, "SELECT n, v FROM d ORDER BY n"),
        "1,x 2,z"
    );
    for sql in [
        r#"INSERT INTO d (n, v) SELECT n + 10, coalesce("null", 'z') FROM qk USING OPERATION_ID 'op-is'"#,
        r#"CREATE TABLE ct AS SELECT n, coalesce("null", 'z') AS v FROM qk"#,
        r#"CREATE VIEW vw AS SELECT n, coalesce("null", 'z') AS v FROM qk"#,
        r#"CREATE FUNCTION f1() RETURNS text LANGUAGE sql AS $$ SELECT coalesce("null", 'z') FROM qk WHERE n = 1 $$"#,
        r#"CREATE FUNCTION f2() RETURNS text LANGUAGE plpgsql AS $$ DECLARE x text; BEGIN SELECT coalesce("null", 'z') INTO x FROM qk WHERE n = 2; RETURN x; END $$"#,
    ] {
        ok(&core, &mut s, sql);
    }
    // 同じ文の再送は内容不一致（22023）にならず、適用済みとして扱う。
    assert_eq!(
        run(
            &core,
            &mut s,
            "alice",
            r#"INSERT INTO d (n, v) SELECT n + 10, coalesce("null", 'z') FROM qk USING OPERATION_ID 'op-is'"#
        )
        .err(),
        Some("23505")
    );
    assert_eq!(
        rows(&core, &mut s, "SELECT n, v FROM d WHERE n > 10 ORDER BY n"),
        "11,n1 12,n2 13,z"
    );
    for (sql, want) in [
        ("SELECT n, v FROM ct ORDER BY n", "1,n1 2,n2 3,z"),
        ("SELECT n, v FROM vw ORDER BY n", "1,n1 2,n2 3,z"),
        ("SELECT f1()", "n1"),
        ("SELECT f2()", "n2"),
    ] {
        assert_eq!(rows(&core, &mut s, sql), want, "{sql}");
    }
    let CopyPlan::To(_, result, _) = core
        .begin_copy(
            &ctx("alice"),
            &s,
            r#"COPY (SELECT n, coalesce("null", 'z') FROM qk ORDER BY n) TO STDOUT"#,
        )
        .expect("copy")
    else {
        panic!("expected COPY TO plan");
    };
    assert_eq!(grid(&result), "1,n1 2,n2 3,z");
}

/// 保存した定義は、再起動後も列参照のまま読む。
#[test]
fn stored_definitions_keep_reading_the_columns_after_reopen() {
    let (path, _g, core, mut s) = setup("sql4620-reopen");
    for sql in [
        r#"CREATE TABLE g (n int PRIMARY KEY, "true" text, "false" int, g text GENERATED ALWAYS AS (coalesce("true", 'z')) STORED, CHECK ("false" + 0 > 0))"#,
        r#"CREATE INDEX gi ON g ((coalesce("true", 'z')))"#,
        r#"CREATE INDEX gp ON g (n) WHERE coalesce("true", 'z') = 'a'"#,
        r#"CREATE VIEW vw AS SELECT n, coalesce("null", 'z') AS v FROM qk"#,
    ] {
        ok(&core, &mut s, sql);
    }
    drop(core);
    let core = open(&path);
    let mut s = session("alice");
    ok(
        &core,
        &mut s,
        r#"INSERT INTO g (n, "true", "false") VALUES (1, 'a', 5), (2, NULL, 5)"#,
    );
    assert_eq!(
        rows(&core, &mut s, "SELECT n, g FROM g ORDER BY n"),
        "1,a 2,z"
    );
    assert_eq!(
        run(
            &core,
            &mut s,
            "alice",
            r#"INSERT INTO g (n, "true", "false") VALUES (3, 'b', -1)"#
        )
        .err(),
        Some("23514")
    );
    assert_eq!(
        rows(&core, &mut s, "SELECT n, v FROM vw ORDER BY n"),
        "1,n1 2,n2 3,z"
    );
}

/// 引用付きの語の列でも列権限は外れない。他テナントの行は現れない。
#[test]
fn column_privileges_and_tenant_boundary_still_apply() {
    let (_p, _g, core, mut op) = setup("sql4620-acl");
    ok(&core, &mut op, "CREATE ROLE ra");
    ok(&core, &mut op, "CREATE ROLE rb");
    ok(
        &core,
        &mut op,
        r#"CREATE TABLE p (n int PRIMARY KEY, "null" text)"#,
    );
    for (tenant, n) in [("alice", 1), ("bob", 2), ("carol", 3)] {
        let mut s = session(tenant);
        let sql = format!("INSERT INTO p (n, \"null\") VALUES ({n}, 'v-{tenant}')");
        run(&core, &mut s, tenant, &sql).expect("insert");
    }
    assert_eq!(
        rows(&core, &mut op, r#"SELECT coalesce("null", 'z') FROM p"#),
        "v-alice"
    );
    let mut owner = SessionState::default();
    owner.bind_role_ids(1, 1);
    owner.allow_ddl();
    ok(&core, &mut owner, "GRANT SELECT (n) ON p TO rb");
    // DDL 権限を持たない主体（列権限の検査対象）。
    let mut b = SessionState::default();
    assert!(b.bind_resolution_tenant("alice"));
    b.bind_role_ids(2, 2);
    let mut denied = |sql: &str| {
        core.execute_sql_in_session(&ctx("alice"), &mut b, sql)
            .err()
            .map(|e| e.wire_code())
    };
    for sql in [
        r#"SELECT "null" FROM p"#,
        r#"SELECT coalesce("null", 'z') FROM p"#,
        r#"WITH c AS (SELECT DISTINCT ON (coalesce("null", 'z')) n FROM p) SELECT n FROM c"#,
        r#"SELECT n FROM p WHERE n IN (SELECT n FROM p WHERE coalesce("null", 'z') = 'z')"#,
    ] {
        assert_eq!(denied(sql), Some("42501"), "{sql}");
    }
    let copy = core.begin_copy(
        &ctx("alice"),
        &b,
        r#"COPY (SELECT coalesce("null", 'z') FROM p) TO STDOUT"#,
    );
    assert_eq!(copy.err().map(|e| e.wire_code()), Some("42501"));
}
