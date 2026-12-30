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
        // 修飾名の解決を通っても、式の位置の引用の印は保たれる。
        (
            r#"SELECT n, coalesce("null", 'z') FROM public.qk ORDER BY n"#,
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
        "SELECT n FROM qk WHERE n IN (SELECT n FROM qk WHERE (b, n) = ((TRUE), 2))",
        "SELECT n FROM qk WHERE EXISTS (SELECT 1 FROM qn x WHERE (x.b, x.n) = ((true), 2)) AND n = 2",
    ] {
        assert_eq!(rows(&core, &mut s, sql), "2", "{sql}");
    }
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

/// 引用付きの語を表名・対象表の別名にした DML は、二重引用符の無い名前と同じく実行できる。
#[test]
fn quoted_keyword_table_names_and_aliases_work_in_dml() {
    for word in ["true", "false", "null"] {
        let path = unique_db_path(&format!("sql4620-dml-{word}"));
        let _g = CleanupGuard(path.clone());
        let core = open(&path);
        let mut s = session("alice");
        let t = format!("\"{word}\"");
        for sql in [
            format!("CREATE TABLE {t} (id int PRIMARY KEY, v int)"),
            "CREATE TABLE u (uid int PRIMARY KEY, n int)".to_string(),
            "CREATE TABLE p (id int PRIMARY KEY, v int)".to_string(),
            format!(
                "INSERT INTO {t} (id, v) VALUES (1, 0), (2, 0), (3, 0), (4, 0), (5, 0), (6, 0) \
                 USING OPERATION_ID 'seed'"
            ),
            "INSERT INTO u (uid, n) VALUES (3, 30), (4, 40), (5, 50) USING OPERATION_ID 'seed-u'"
                .to_string(),
        ] {
            ok(&core, &mut s, &sql);
        }
        for (i, sql) in [
            format!("UPDATE {t} AS x SET v = 1 WHERE x.id = 1"),
            format!("UPDATE {t} x SET v = 2 WHERE x.id = 2"),
            format!("DELETE FROM {t} AS x WHERE x.id = 1"),
            format!("DELETE FROM {t} x WHERE x.id = 2"),
            format!("DELETE FROM {t} USING u WHERE id = uid AND n = 30"),
            format!("DELETE FROM {t} AS x USING public.u WHERE x.id = u.uid AND u.n = 40"),
            format!("MERGE INTO {t} USING public.u ON id = uid WHEN MATCHED THEN DELETE"),
            // 対象表の裸の別名に引用付きの語を置く形。
            format!("DELETE FROM p {t} USING u WHERE id = uid"),
        ]
        .into_iter()
        .enumerate()
        {
            ok(&core, &mut s, &format!("{sql} USING OPERATION_ID 'op-{i}'"));
        }
        assert_eq!(
            rows(&core, &mut s, &format!("SELECT id FROM {t} ORDER BY id")),
            "6",
            "{word}"
        );
    }
}

/// 対象表が引用付きの語でも、USING／MERGE の元の表の読み取り権限は検査する。
#[test]
fn quoted_keyword_target_keeps_the_source_privilege_check() {
    for word in ["true", "null"] {
        check_source_privilege(word);
    }
}

fn check_source_privilege(word: &str) {
    let named = |sql: &str| sql.replace("true", word);
    let (_p, _g, core, mut op) = setup(&format!("sql4620-using-acl-{word}"));
    for sql in [
        "CREATE ROLE ra",
        "CREATE ROLE rb",
        r#"CREATE TABLE "true" (id int PRIMARY KEY, v int)"#,
        "CREATE TABLE u (uid int PRIMARY KEY)",
    ] {
        ok(&core, &mut op, &named(sql));
    }
    let mut owner = SessionState::default();
    owner.bind_role_ids(1, 1);
    owner.allow_ddl();
    ok(
        &core,
        &mut owner,
        &named(r#"GRANT SELECT, UPDATE, DELETE ON "true" TO rb"#),
    );
    let mut b = SessionState::default();
    assert!(b.bind_resolution_tenant("alice"));
    b.bind_role_ids(2, 2);
    let statements = [
        r#"DELETE FROM "true" USING u WHERE id = uid USING OPERATION_ID 'a1'"#,
        r#"DELETE FROM "true" x USING public.u WHERE x.id = u.uid USING OPERATION_ID 'a2'"#,
        r#"MERGE INTO "true" USING public.u ON id = uid WHEN MATCHED THEN DELETE USING OPERATION_ID 'a3'"#,
    ]
    .map(named);
    let mut execute = |sql: &str| {
        core.execute_sql_in_session(&ctx("alice"), &mut b, sql)
            .err()
            .map(|e| e.wire_code())
    };
    for sql in &statements {
        assert_eq!(execute(sql), Some("42501"), "{sql}");
    }
    // 元の表の権限を与えれば通る（拒否の理由が元の表の権限であることの確認）。
    ok(&core, &mut owner, "GRANT SELECT ON u TO rb");
    for sql in &statements {
        assert_eq!(execute(sql), None, "{sql}");
    }
}

/// 引用付きの語の表と同名の CTE があるとき、`public.` 修飾は CTE の行を返さず拒否する（簡易・拡張の両方）。
/// 普通の名前と同じ応答で、PostgreSQL 17 は表の行を返す。
// tracked: #3534
#[test]
fn quoted_keyword_cte_keeps_the_public_qualifier_guard() {
    use crate::sql3746_common::{auto_as, auto_ok, begin_session, ext, new_core};
    for word in ["true", "false", "null", "array", "default", "current_date"] {
        let (core, _g) = new_core(&format!("sql4620-cte-guard-{word}"));
        auto_ok(&core, &format!("CREATE TABLE \"{word}\" (v int)"));
        auto_ok(&core, "CREATE TABLE src (v int)");
        auto_ok(&core, "INSERT INTO src VALUES (1)");
        for sql in [
            format!("WITH \"{word}\" AS (SELECT v FROM src) SELECT v FROM public.{word}"),
            format!(
                "WITH b AS (SELECT 1), \"{word}\" AS (SELECT v FROM src) SELECT v FROM public.{word}"
            ),
        ] {
            let simple = auto_as(&core, "alice", &sql).map(|_| ());
            assert_eq!(simple.map_err(|e| e.wire_code()), Err("0A000"), "{sql}");
            let (mut s, mut txn) = begin_session(&core, None);
            let prepared = ext(&core, "alice", &mut s, &mut txn, &sql).map(|_| ());
            assert_eq!(prepared.map_err(|e| e.wire_code()), Err("0A000"), "{sql}");
        }
    }
}

/// `search_path` の先頭がテナントの SCHEMA のとき、引用付きの語を名前にした作成は、他の名前と同じくその SCHEMA に作る。
#[test]
fn quoted_keyword_names_are_created_in_the_search_path_schema() {
    use crate::sql3746_common::{auto_ok, begin_session, new_core, tx_ok};
    for word in ["true", "false"] {
        let (core, _g) = new_core(&format!("sql4620-path-{word}"));
        auto_ok(&core, "CREATE SCHEMA s1");
        auto_ok(&core, "CREATE TABLE s1.src (v int)");
        let (mut s, mut txn) = begin_session(&core, Some("s1, public"));
        let mut run = |sql: String| tx_ok(&core, &mut s, &mut txn, &sql);
        let w = format!("\"{word}\"");
        run(format!(
            "CREATE TABLE {w} (id int PRIMARY KEY, p int REFERENCES {w} (id))"
        ));
        run(format!("INSERT INTO {w} VALUES (1, 1)"));
        run("COMMIT".to_string());
        run(format!("SELECT id FROM s1.{word}"));
        run(format!("DROP TABLE {w}"));
        run(format!("CREATE VIEW {w} AS SELECT v FROM src"));
        run(format!("SELECT v FROM s1.{word}"));
        run(format!("DROP VIEW {w}"));
        run(format!("CREATE SEQUENCE {w}"));
        run(format!("SELECT nextval('s1.{word}')"));
        run(format!("DROP SEQUENCE {w}"));
        run(format!("CREATE TYPE {w} AS ENUM ('a')"));
        run(format!("CREATE TABLE t_{word} (c {w})"));
        run(format!("INSERT INTO t_{word} VALUES ('a')"));
    }
}

/// SQL の値関数と同じ名前の引用付きの列は、サブクエリと CTAS の中でも列の値を返す。
#[test]
fn quoted_value_function_columns_are_read_as_columns_in_subqueries_and_ctas() {
    let path = unique_db_path("sql4620-value-fn");
    let _g = CleanupGuard(path.clone());
    let core = open(&path);
    let mut s = session("alice");
    ok(
        &core,
        &mut s,
        r#"CREATE TABLE t (id int PRIMARY KEY, "current_date" text)"#,
    );
    ok(&core, &mut s, "INSERT INTO t VALUES (1, 'col')");
    assert_eq!(
        rows(
            &core,
            &mut s,
            r#"SELECT (SELECT max("current_date") FROM t) FROM t"#
        ),
        "col"
    );
    ok(
        &core,
        &mut s,
        r#"CREATE TABLE c AS SELECT id, "current_date" FROM t"#,
    );
    assert_eq!(
        rows(&core, &mut s, r#"SELECT "current_date" FROM c"#),
        "col"
    );
}
