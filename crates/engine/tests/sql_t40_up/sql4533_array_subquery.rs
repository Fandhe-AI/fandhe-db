//! 選択リストの相関 `ARRAY(SELECT ... FROM unnest(...) WITH ORDINALITY ...)`（Django の制約の内省の形）の
//! 結合テスト（SQL-62・SQL-67・Issue #4533、親 #3562）。ポインタ: RLS-10。
//! 受理する形の期待値は PostgreSQL 17.11 の実機（`scripts/pg17_compare/srf_call_forms/array_subquery.scn`）と
//! 照合した固定値。同じ要素に複数の行が当たる fixture（`d`・`d2`）は PostgreSQL でも順が不定で照合の対象外。

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::result_limits::ResultLimits;
use engine::row_codec::ArrayValue;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::exec::{Cell, ColumnMeta, QueryResult};
use engine::sql::mode::SessionState;
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::sql3737_txn_update_delete_triggers::{auto, ddl_session};
use crate::sql3782_common::{acl_session, owner_session};
use crate::temp_db;
use temp_db::{unique_db_path, CleanupGuard};

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn run(core: &EngineCore, tenant: &str, sql: &str) -> Result<SqlOutcome, SqlSurfaceError> {
    core.execute_sql_in_session(&ctx(tenant), &mut SessionState::default(), sql)
}

fn exec(core: &EngineCore, tenant: &str, sql: &str) {
    let mut session = SessionState::default();
    session.allow_ddl();
    core.execute_sql_in_session(&ctx(tenant), &mut session, sql)
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
}

fn query(core: &EngineCore, tenant: &str, sql: &str) -> QueryResult {
    match run(core, tenant, sql).unwrap_or_else(|e| panic!("{sql}: {e}")) {
        SqlOutcome::Query(r) => r,
        other => panic!("expected Query outcome for {sql}, got {other:?}"),
    }
}

fn rows(core: &EngineCore, tenant: &str, sql: &str) -> Vec<Vec<Cell>> {
    query(core, tenant, sql)
        .rows
        .into_iter()
        .map(|r| r.cells)
        .collect()
}

fn columns(core: &EngineCore, sql: &str) -> Vec<(String, String)> {
    query(core, "alice", sql)
        .columns
        .iter()
        .map(|c| match c {
            ColumnMeta::Scalar { name, ty } => (name.clone(), format!("{ty:?}")),
            other => (format!("{other:?}"), String::new()),
        })
        .collect()
}

fn code(core: &EngineCore, tenant: &str, sql: &str) -> &'static str {
    match run(core, tenant, sql) {
        Ok(o) => panic!("{sql}: unexpectedly accepted: {o:?}"),
        Err(e) => e.wire_code(),
    }
}

fn i(n: i64) -> Cell {
    Cell::SignedInteger(n)
}

fn t(s: &str) -> Cell {
    Cell::Text(s.to_string())
}

fn texts(values: &[Option<&str>]) -> Cell {
    Cell::Array(ArrayValue::Text(
        values.iter().map(|v| v.map(str::to_string)).collect(),
    ))
}

fn smalls(values: &[i16]) -> Cell {
    Cell::Array(ArrayValue::SmallInt(
        values.iter().map(|v| Some(*v)).collect(),
    ))
}

const TABLES: [&str; 3] = [
    "CREATE TABLE att (aid int PRIMARY KEY, rel int, num smallint, name text)",
    "CREATE TABLE con (id int PRIMARY KEY, cname text, rel int, keys smallint[], tags text[], m int[])",
    "CREATE TABLE cls (rel int PRIMARY KEY, relname text)",
];

const ROWS: [&str; 3] = [
    "INSERT INTO att VALUES (1, 1, 1, 'a'), (2, 1, 2, 'b'), (3, 1, 3, NULL), (4, 2, 1, 'z'), \
     (5, 1, 4, 'd'), (6, 1, 4, 'd2')",
    "INSERT INTO con VALUES (1, 'c1', 1, '{2,1}', '{x,y}', '{{2,1},{4,3}}'), \
     (2, 'c2', 1, '{}', '{}', NULL), (3, 'c3', 1, NULL, NULL, '{}'), \
     (4, 'c4', 1, '{NULL,9,1,1}', '{NULL,q}', NULL), (5, 'c5', NULL, '{1}', NULL, NULL), \
     (6, 'c6', 1, '{3}', '{}', NULL), (7, 'c7', 1, '{4}', NULL, NULL)",
    "INSERT INTO cls VALUES (1, 'book'), (2, 'other')",
];

fn open_with(f: impl FnOnce(EngineCore) -> EngineCore) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path("sql4533-array");
    let guard = CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    let core = f(EngineCore::from_storage(
        storage,
        Box::new(CpuScalarProvider),
    ));
    for sql in TABLES.iter().chain(&ROWS) {
        exec(&core, "alice", sql);
    }
    (core, guard)
}

fn open() -> (EngineCore, CleanupGuard) {
    open_with(|c| c)
}

/// Django `get_constraints` の内側の形。
const INNER: &str = "array( SELECT name FROM unnest(c.keys) WITH ORDINALITY cols(colid, arridx) \
                     JOIN att AS ca ON cols.colid = ca.num WHERE ca.rel = c.rel ORDER BY cols.arridx )";

fn django() -> String {
    format!("SELECT c.id, {INNER} FROM con AS c ORDER BY c.id")
}

fn django_rows() -> Vec<Vec<Cell>> {
    vec![
        vec![i(1), texts(&[Some("b"), Some("a")])],
        vec![i(2), texts(&[])],
        vec![i(3), texts(&[])],
        vec![i(4), texts(&[Some("a"), Some("a")])],
        vec![i(5), texts(&[])],
        vec![i(6), texts(&[None])],
        vec![i(7), texts(&[Some("d"), Some("d2")])],
    ]
}

#[test]
fn django_constraint_shape_collects_names_in_array_order() {
    let (core, _g) = open();
    assert_eq!(rows(&core, "alice", &django()), django_rows());
    let meta = columns(&core, &django());
    assert_eq!(meta[1].0, "array");
    assert!(meta[1].1.contains("Text"), "{meta:?}");
    // 原文と同じ JOIN の外側・`WHERE`・別の列との併用。
    let sql = format!(
        "SELECT c.cname, {INNER}, cl.relname AS t FROM con AS c JOIN cls AS cl ON c.rel = cl.rel \
         WHERE cl.relname = 'book' ORDER BY c.cname"
    );
    let got = rows(&core, "alice", &sql);
    assert_eq!(got.len(), 6);
    assert_eq!(
        got[0],
        vec![t("c1"), texts(&[Some("b"), Some("a")]), t("book")]
    );
    assert_eq!(
        columns(&core, &sql)
            .iter()
            .map(|c| c.0.as_str())
            .collect::<Vec<_>>(),
        ["cname", "array", "t"]
    );
    // 一致する行が無ければ 0 行。
    let sql = format!("SELECT {INNER} FROM con AS c WHERE c.id = 99");
    assert!(rows(&core, "alice", &sql).is_empty());
}

#[test]
fn elements_only_form_keeps_nulls_and_flattens_dimensions() {
    let (core, _g) = open();
    let sql = "SELECT id, array(SELECT v FROM unnest(con.tags) WITH ORDINALITY u(v, o) ORDER BY u.o) \
               AS tags, ARRAY(SELECT u.v FROM unnest(con.m) WITH ORDINALITY AS u(v, o) ORDER BY o ASC) \
               FROM con WHERE id < 5 ORDER BY id";
    let ints = |v: &[i32]| Cell::Array(ArrayValue::Integer(v.iter().map(|v| Some(*v)).collect()));
    assert_eq!(
        rows(&core, "alice", sql),
        vec![
            vec![i(1), texts(&[Some("x"), Some("y")]), ints(&[2, 1, 4, 3])],
            vec![i(2), texts(&[]), ints(&[])],
            vec![i(3), texts(&[]), ints(&[])],
            vec![i(4), texts(&[None, Some("q")]), ints(&[])],
        ]
    );
    assert_eq!(
        columns(&core, sql)
            .iter()
            .map(|c| c.0.as_str())
            .collect::<Vec<_>>(),
        ["id", "tags", "array"]
    );
    let sql = "SELECT array(SELECT v FROM unnest(con.keys) WITH ORDINALITY u(v, o) ORDER BY o) \
               FROM con WHERE id = 1";
    assert_eq!(rows(&core, "alice", sql), vec![vec![smalls(&[2, 1])]]);
}

#[test]
fn name_resolution_prefers_the_inner_scope_and_outer_references_are_qualified() {
    let (core, _g) = open();
    // 内側の表と外側の表が同じ列名（`rel`）を持つ。射影の非修飾名は内側の表の列。
    let sql = "SELECT array(SELECT rel FROM unnest(c.keys) WITH ORDINALITY k(colid, arridx) \
               JOIN att ca ON k.colid = ca.num WHERE ca.rel = c.rel ORDER BY k.arridx) \
               FROM con c WHERE c.id = 1";
    assert_eq!(
        rows(&core, "alice", sql),
        vec![vec![Cell::Array(ArrayValue::Integer(vec![
            Some(1),
            Some(1)
        ]))]]
    );
    // 外側の行の `id` と相関する形。
    let sql = "SELECT c.id, array(SELECT name FROM unnest(c.keys) WITH ORDINALITY k(a, b) \
               JOIN att ca ON k.a = ca.num WHERE ca.rel = c.id ORDER BY k.b) \
               FROM con c WHERE c.id < 3 ORDER BY c.id";
    assert_eq!(
        rows(&core, "alice", sql),
        vec![
            vec![i(1), texts(&[Some("b"), Some("a")])],
            vec![i(2), texts(&[])],
        ]
    );
}

/// PostgreSQL が列名として読まない語は、内側の列の位置では列として読まない（列の値を黙って返さない）。
/// 引用付きの `"true"`・`"false"`・`"null"` は列名のまま受ける。
// tracked: #4651
#[test]
fn bare_reserved_words_are_not_inner_column_names() {
    let (core, _g) = open();
    exec(
        &core,
        "alice",
        "CREATE TABLE w (aid int PRIMARY KEY, rel int, num smallint, \"true\" int, \"false\" int, \
         \"null\" int, current_schema int, system_user int)",
    );
    exec(
        &core,
        "alice",
        "INSERT INTO w VALUES (1, 1, 1, 8, 9, 10, 11, 12)",
    );
    let u = "unnest(c.keys) WITH ORDINALITY k(a,b)";
    let join = "JOIN w ca ON k.a = ca.num WHERE ca.rel = c.rel";
    let sql = |q: String| format!("SELECT array({q}) FROM con AS c WHERE c.id = 1");
    for word in ["true", "false", "null", "current_schema", "system_user"] {
        for q in [
            format!("SELECT {word} FROM {u} {join} ORDER BY k.b"),
            format!("SELECT ca.{word} FROM {u} {join} ORDER BY k.b"),
            format!("SELECT num FROM {u} JOIN w ca ON k.a = ca.{word} WHERE ca.rel = c.rel ORDER BY k.b"),
            format!("SELECT num FROM {u} JOIN w ca ON k.a = ca.num WHERE ca.{word} = c.rel ORDER BY k.b"),
            format!("SELECT {word} FROM unnest(c.keys) WITH ORDINALITY k({word},b) ORDER BY k.b"),
            format!("SELECT a FROM unnest(c.keys) WITH ORDINALITY k(a,{word}) ORDER BY {word}"),
        ] {
            assert_eq!(code(&core, "alice", &sql(q.clone())), "0A000", "{q}");
        }
    }
    for word in [
        "current_user",
        "session_user",
        "user",
        "current_date",
        "localtime",
    ] {
        let q = format!("SELECT {word} FROM {u} {join} ORDER BY k.b");
        assert_eq!(code(&core, "alice", &sql(q.clone())), "0A000", "{q}");
    }
    for (word, value) in [("true", 8), ("false", 9), ("null", 10)] {
        let q = sql(format!("SELECT \"{word}\" FROM {u} {join} ORDER BY k.b"));
        assert_eq!(
            rows(&core, "alice", &q),
            vec![vec![Cell::Array(ArrayValue::Integer(vec![Some(value)]))]],
            "{q}"
        );
    }
}

/// PostgreSQL は受理するが、本 DB は内側の形を原文の形に限る。
// tracked: #4533
#[test]
fn other_shapes_stay_rejected() {
    let (core, _g) = open();
    let u = "unnest(c.keys) WITH ORDINALITY u(v, o)";
    let join = "JOIN att ca ON u.v = ca.num WHERE ca.rel = c.rel";
    let inner: Vec<String> = [
        // 序数の無い形・順序の無い形・向き・別のキー。
        "SELECT v FROM unnest(c.keys) AS u(v) ORDER BY v".to_string(),
        format!("SELECT v FROM {u}"),
        format!("SELECT v FROM {u} ORDER BY u.v"),
        format!("SELECT v FROM {u} ORDER BY u.o DESC"),
        format!("SELECT o FROM {u} ORDER BY u.o"),
        format!("SELECT v FROM {u} ORDER BY u.o LIMIT 1"),
        format!("SELECT v FROM {u} WHERE u.v = 1 ORDER BY u.o"),
        format!("SELECT v, o FROM {u} ORDER BY u.o"),
        "SELECT v FROM unnest(keys) WITH ORDINALITY u(v, o) ORDER BY u.o".to_string(),
        "SELECT v FROM unnest(c.keys, c.tags) WITH ORDINALITY u(v, o) ORDER BY u.o".to_string(),
        // 結合の形の変種。
        format!("SELECT name FROM {u} JOIN att ca ON ca.num = u.v WHERE ca.rel = c.rel ORDER BY u.o"),
        format!("SELECT name FROM {u} JOIN att ca ON u.v = ca.num WHERE c.rel = ca.rel ORDER BY u.o"),
        format!("SELECT name FROM {u} JOIN att ca ON u.v = ca.num ORDER BY u.o"),
        format!("SELECT name FROM {u} LEFT JOIN att ca ON u.v = ca.num WHERE ca.rel = c.rel ORDER BY u.o"),
        format!("SELECT name FROM {u} {join} AND ca.num = 1 ORDER BY u.o"),
        format!("SELECT name FROM {u} {join} ORDER BY o"),
        format!("SELECT count(name) FROM {u} {join} ORDER BY u.o"),
        format!("SELECT u.v FROM {u} {join} ORDER BY u.o"),
        format!("SELECT v FROM {u} {join} ORDER BY u.o"),
        // 引用付きの語を含んでも、対象外の形の応答は変わらない。
        format!("SELECT \"true\" FROM {u} ORDER BY u.o"),
        format!("SELECT \"null\" FROM {u} ORDER BY u.o"),
        format!("SELECT v FROM {u} WHERE \"true\" ORDER BY u.o"),
        // 内側の名前が外側の修飾を隠す形。
        format!("SELECT name FROM {u} JOIN att c ON u.v = c.num WHERE c.rel = c.rel ORDER BY u.o"),
        "SELECT v FROM unnest(c.keys) WITH ORDINALITY c(v, o) ORDER BY c.o".to_string(),
    ]
    .into();
    for q in &inner {
        let sql = format!("SELECT array({q}) FROM con AS c");
        assert_eq!(code(&core, "alice", &sql), "0A000", "{sql}");
    }
    let ok = format!("array(SELECT v FROM {u} ORDER BY u.o)");
    let mut got = Vec::new();
    for (sql, expected) in [
        (format!("SELECT {ok} FROM con AS c LIMIT 1"), "0A000"),
        (
            format!("SELECT {ok} AS a FROM con AS c ORDER BY a"),
            "0A000",
        ),
        (format!("SELECT {ok} FROM con AS c ORDER BY 1"), "0A000"),
        (format!("SELECT *, {ok} FROM con AS c"), "42601"),
        (format!("SELECT DISTINCT {ok} FROM con AS c"), "42601"),
        (format!("SELECT count(*), {ok} FROM con AS c"), "0A000"),
        (
            format!("SELECT {ok} FROM con AS c WHERE c.id = $1"),
            "42601",
        ),
        (
            format!("SELECT * FROM (SELECT {ok} FROM con AS c) d"),
            "0A000",
        ),
        (
            format!("WITH w AS (SELECT {ok} FROM con AS c) SELECT * FROM w"),
            "0A000",
        ),
        (
            format!("SELECT {ok} FROM con AS c UNION SELECT {ok} FROM con AS c"),
            "0A000",
        ),
        (
            format!("CREATE VIEW vw AS SELECT {ok} FROM con AS c"),
            "0A000",
        ),
        (
            format!("CREATE TABLE ct AS SELECT {ok} FROM con AS c"),
            "0A000",
        ),
        (
            format!("CREATE MATERIALIZED VIEW mv AS SELECT {ok} FROM con AS c"),
            "0A000",
        ),
        (format!("EXPLAIN SELECT {ok} FROM con AS c"), "0A000"),
        (
            format!("INSERT INTO cls SELECT c.id, {ok} FROM con AS c"),
            "0A000",
        ),
        (
            format!("COPY (SELECT {ok} FROM con AS c) TO STDOUT"),
            "42601",
        ),
        (
            format!("SELECT c.id FROM con AS c WHERE {ok} = c.keys"),
            "0A000",
        ),
    ] {
        let mut session = SessionState::default();
        session.allow_ddl();
        let err = core
            .execute_sql_in_session(&ctx("alice"), &mut session, &sql)
            .expect_err(&sql);
        assert!(!err.to_string().contains('\u{1}'), "{sql}: {err}");
        got.push((sql, err.wire_code(), expected));
    }
    let wrong: Vec<_> = got.iter().filter(|(_, g, e)| g != e).collect();
    assert!(wrong.is_empty(), "{wrong:#?}");
}

// intentional: docs/design/system-catalog-tenant-boundary.md
#[test]
fn name_errors_follow_postgres() {
    let (core, _g) = open();
    let form = |array: &str, select: &str, key: &str, filter: &str, outer: &str| {
        format!(
            "SELECT array(SELECT {select} FROM unnest(c.{array}) WITH ORDINALITY u(v, o) \
             JOIN att ca ON u.v = ca.{key} WHERE ca.{filter} = c.{outer} ORDER BY u.o) FROM con c"
        )
    };
    for (sql, expected) in [
        (form("rel", "name", "num", "rel", "rel"), "42883"),
        (form("keys", "nosuch", "num", "rel", "rel"), "42703"),
        (form("keys", "name", "nosuch", "rel", "rel"), "42703"),
        (form("nosuch", "name", "num", "rel", "rel"), "42703"),
        (form("keys", "name", "num", "rel", "nosuch"), "42703"),
        (
            "SELECT array(SELECT v FROM unnest(x.keys) WITH ORDINALITY u(v, o) ORDER BY u.o) \
             FROM con c"
                .to_string(),
            "42P01",
        ),
        (
            "SELECT array(SELECT name FROM unnest(c.keys) WITH ORDINALITY u(v, o) \
             JOIN nosuch ca ON u.v = ca.num WHERE ca.rel = c.rel ORDER BY u.o) FROM con c"
                .to_string(),
            "42P01",
        ),
    ] {
        assert_eq!(code(&core, "alice", &sql), expected, "{sql}");
    }
}

/// 整数系でないキー。PostgreSQL は比較できる組を受理し、できない組は `42883`。本 DB は一律 `0A000`。
// tracked: #4533
#[test]
fn non_integer_keys_stay_rejected() {
    let (core, _g) = open();
    for (array, key, filter, outer) in [
        ("tags", "num", "rel", "rel"),
        ("keys", "name", "rel", "rel"),
        ("keys", "num", "name", "rel"),
        ("keys", "num", "rel", "cname"),
    ] {
        let sql = format!(
            "SELECT array(SELECT name FROM unnest(c.{array}) WITH ORDINALITY u(v, o) \
             JOIN att ca ON u.v = ca.{key} WHERE ca.{filter} = c.{outer} ORDER BY u.o) FROM con c"
        );
        assert_eq!(code(&core, "alice", &sql), "0A000", "{sql}");
    }
}

/// 一時表を外側・内側に置く形。正しい行か固定の `0A000` で、隠した実表の行は返さない。
// tracked: #4533
#[test]
fn temp_tables_never_fall_back_to_the_hidden_table() {
    let (core, _g) = open();
    let mut session = SessionState::default();
    session.allow_ddl();
    let mut step = |sql: &str| core.execute_sql_in_session(&ctx("alice"), &mut session, sql);
    let form = |outer: &str, inner: &str| {
        format!(
            "SELECT array(SELECT name FROM unnest(c.keys) WITH ORDINALITY u(v, o) \
             JOIN {inner} a ON u.v = a.num WHERE a.rel = c.rel ORDER BY u.o) FROM {outer} c"
        )
    };
    for q in [
        "CREATE TEMP TABLE tcon (id int PRIMARY KEY, rel int, keys int[])",
        "INSERT INTO tcon VALUES (1, 1, '{1}')",
        "CREATE TEMP TABLE att (aid int PRIMARY KEY, rel int, num int, name text)",
        "INSERT INTO att VALUES (1, 1, 1, 'temp')",
    ] {
        step(q).unwrap_or_else(|e| panic!("{q}: {e}"));
    }
    for q in [
        "CREATE TABLE att2 (aid int PRIMARY KEY, rel int, num int, name text)",
        "INSERT INTO att2 VALUES (1, 1, 1, 'base')",
    ] {
        step(q).unwrap_or_else(|e| panic!("{q}: {e}"));
    }
    // 一時表が絡む形はすべて拒否する。`att` は同名の実表を隠すが、実表の行は返らない。
    for (o, inner) in [("tcon", "att"), ("con", "att"), ("tcon", "att2")] {
        let sql = format!("{} WHERE c.id = 1", form(o, inner));
        let err = step(&sql).expect_err(&sql);
        assert_eq!(err.wire_code(), "0A000", "{sql}: {err}");
    }
    // 一時表を読まない文は、一時表を持つセッションでも通る。
    let sql = format!("{} WHERE c.id = 1", form("con", "att2"));
    let SqlOutcome::Query(got) = step(&sql).expect("base tables") else {
        panic!("expected rows");
    };
    assert_eq!(got.rows.len(), 1);
    assert_eq!(got.rows[0].cells, vec![texts(&[Some("base")])]);
}

/// cursor・`EXPLAIN ANALYZE`・PL/pgSQL の中は受理しない（PostgreSQL は受理する）。
// tracked: #4533
#[test]
fn other_entry_points_stay_rejected() {
    let (core, _g) = open();
    let q = django();
    let mut txn = core.new_session_transaction();
    let mut session = SessionState::default();
    session.allow_ddl();
    let mut step = |sql: &str| core.execute_sql_in_txn(&ctx("alice"), &mut session, &mut txn, sql);
    step("BEGIN").expect("begin");
    let err = step(&format!("DECLARE cur CURSOR FOR {q}")).expect_err("cursor");
    assert_eq!(err.wire_code(), "0A000", "{err}");
    assert!(!err.to_string().contains('\u{1}'), "{err}");
    step("ROLLBACK").expect("rollback");
    let one = format!("{INNER} INTO v FROM con AS c WHERE c.id = 1");
    for sql in [
        format!("EXPLAIN ANALYZE {q}"),
        format!("DO $$ BEGIN PERFORM {INNER} FROM con AS c; END $$"),
        format!("DO $$ DECLARE v text[]; BEGIN SELECT {one}; END $$"),
    ] {
        let mut session = SessionState::default();
        session.allow_ddl();
        let err = core
            .execute_sql_in_session(&ctx("alice"), &mut session, &sql)
            .expect_err(&sql);
        assert_eq!(err.wire_code(), "0A000", "{sql}: {err}");
        assert!(!err.to_string().contains('\u{1}'), "{sql}: {err}");
    }
    // 引用付きの語に置き換えても、どの入口の応答も変わらない。
    for word in ["\"true\"", "\"null\""] {
        let inner = INNER.replacen("SELECT name", &format!("SELECT {word}"), 1);
        assert_ne!(inner, INNER);
        for sql in [
            format!("EXPLAIN ANALYZE SELECT {inner} FROM con AS c"),
            format!("DO $$ BEGIN PERFORM {inner} FROM con AS c; END $$"),
        ] {
            let mut session = SessionState::default();
            session.allow_ddl();
            let err = core
                .execute_sql_in_session(&ctx("alice"), &mut session, &sql)
                .expect_err(&sql);
            assert_eq!(err.wire_code(), "0A000", "{sql}: {err}");
        }
        let mut txn = core.new_session_transaction();
        let mut session = SessionState::default();
        session.allow_ddl();
        let mut step =
            |sql: &str| core.execute_sql_in_txn(&ctx("alice"), &mut session, &mut txn, sql);
        step("BEGIN").expect("begin");
        let err = step(&format!(
            "DECLARE cur CURSOR FOR SELECT {inner} FROM con AS c"
        ))
        .expect_err("cursor");
        assert_eq!(err.wire_code(), "0A000", "{word}: {err}");
        step("ROLLBACK").expect("rollback");
    }
}

#[test]
fn other_tenants_rows_never_change_the_result() {
    let (core, _g) = open();
    let sql = django();
    let joined = format!(
        "SELECT c.cname, {INNER} FROM con AS c JOIN cls AS cl ON c.rel = cl.rel \
         WHERE cl.relname = 'book' ORDER BY c.cname"
    );
    let before = (rows(&core, "alice", &sql), rows(&core, "alice", &joined));
    for tenant in ["bob", "carol"] {
        // alice と同じ相関キーを持つ行を、内側・外側の両方の表へ足す。
        for q in [
            format!(
                "INSERT INTO att VALUES ({}, 1, 1, 'hidden-{tenant}')",
                tenant.len() + 100
            ),
            format!(
                "INSERT INTO con VALUES ({}, 'hidden', 1, '{{1,2}}', '{{z}}', NULL)",
                tenant.len() + 100
            ),
            format!("INSERT INTO cls VALUES ({}, 'book')", tenant.len() + 100),
        ] {
            exec(&core, tenant, &q);
        }
    }
    assert_eq!(
        (rows(&core, "alice", &sql), rows(&core, "alice", &joined)),
        before
    );
    // 他テナントの側からは自分の行だけが見える。
    assert_eq!(
        rows(
            &core,
            "bob",
            "SELECT c.id, array(SELECT name FROM unnest(c.keys) \
             WITH ORDINALITY u(v, o) JOIN att ca ON u.v = ca.num WHERE ca.rel = c.rel \
             ORDER BY u.o) FROM con c"
        ),
        vec![vec![i(103), texts(&[Some("hidden-bob")])]]
    );
}

#[test]
fn select_privilege_is_required_on_every_referenced_table() {
    let path = unique_db_path("sql4533-array-acl");
    let _g = CleanupGuard(path.clone());
    let core = EngineCore::from_storage(
        Storage::open(&path).expect("open storage"),
        Box::new(CpuScalarProvider),
    );
    let mut ddl = ddl_session();
    for q in ["CREATE ROLE ra", "CREATE ROLE rb"]
        .iter()
        .chain(&TABLES)
        .chain(&ROWS)
    {
        auto(&core, "alice", &mut ddl, q);
    }
    let grant = |q: &str| {
        auto(&core, "alice", &mut owner_session(), q);
    };
    let run_as_rb = |sql: &str| {
        core.execute_sql_in_session(&ctx("alice"), &mut acl_session(), sql)
            .map(|_| ())
            .map_err(|e| e.wire_code())
    };
    let sql = django();
    assert_eq!(run_as_rb(&sql), Err("42501"));
    // 内側の表だけ・外側の表だけでは通らない。
    grant("GRANT SELECT ON att TO rb");
    assert_eq!(run_as_rb(&sql), Err("42501"));
    grant("REVOKE SELECT ON att FROM rb");
    grant("GRANT SELECT ON con TO rb");
    assert_eq!(run_as_rb(&sql), Err("42501"));
    // 列単位の付与は、相関する列と内側の列を網羅しても通さない（PostgreSQL より厳しい）。
    // tracked: #4533
    grant("GRANT SELECT (num, rel, name) ON att TO rb");
    assert_eq!(run_as_rb(&sql), Err("42501"));
    grant("GRANT SELECT ON att TO rb");
    assert_eq!(run_as_rb(&sql), Ok(()));
    grant("REVOKE SELECT ON con FROM rb");
    grant("GRANT SELECT (id, keys, rel) ON con TO rb");
    assert_eq!(run_as_rb(&sql), Err("42501"));
}

/// 行ポリシー（`CREATE POLICY`）で隠れる行は、内側の表でも外側の表でも結果に現れない。
#[test]
fn row_policies_hide_rows_of_both_tables() {
    let path = unique_db_path("sql4533-array-policy");
    let _g = CleanupGuard(path.clone());
    let core = EngineCore::from_storage(
        Storage::open(&path).expect("open storage"),
        Box::new(CpuScalarProvider),
    );
    let mut ddl = ddl_session();
    for q in ["CREATE ROLE ra", "CREATE ROLE rb"]
        .iter()
        .chain(&TABLES)
        .chain(&ROWS)
    {
        auto(&core, "alice", &mut ddl, q);
    }
    for q in [
        "GRANT SELECT ON att TO rb",
        "GRANT SELECT ON con TO rb",
        "ALTER TABLE att ENABLE ROW LEVEL SECURITY",
        "ALTER TABLE con ENABLE ROW LEVEL SECURITY",
        "CREATE POLICY pa ON att FOR SELECT USING (name = 'a')",
        "CREATE POLICY pc ON con FOR SELECT USING (id < 3)",
    ] {
        auto(&core, "alice", &mut owner_session(), q);
    }
    let SqlOutcome::Query(got) = core
        .execute_sql_in_session(&ctx("alice"), &mut acl_session(), &django())
        .expect("read")
    else {
        panic!("expected rows");
    };
    let got: Vec<Vec<Cell>> = got.rows.into_iter().map(|r| r.cells).collect();
    assert_eq!(
        got,
        vec![vec![i(1), texts(&[Some("a")])], vec![i(2), texts(&[])]]
    );
}

#[test]
fn element_and_statement_sizes_are_capped() {
    let (core, _g) = open();
    exec(
        &core,
        "alice",
        "CREATE TABLE wide (id int PRIMARY KEY, grp int, k int, name text)",
    );
    let many: Vec<String> = (0..600).map(|n| format!("({n}, 1, 7, 'x')")).collect();
    exec(
        &core,
        "alice",
        &format!("INSERT INTO wide VALUES {}", many.join(", ")),
    );
    exec(
        &core,
        "alice",
        "CREATE TABLE o (id int PRIMARY KEY, grp int, keys int[])",
    );
    exec(&core, "alice", "INSERT INTO o VALUES (1, 1, '{7}')");
    // 他テナントの同じ相関キーの行は、要素数にも量にも数えない。
    for tenant in ["bob", "carol"] {
        exec(
            &core,
            tenant,
            &format!("INSERT INTO wide VALUES {}", many.join(", ")),
        );
        exec(&core, tenant, "INSERT INTO o VALUES (3, 1, '{7,7}')");
    }
    let sql = "SELECT array(SELECT name FROM unnest(o.keys) WITH ORDINALITY u(v, n) \
               JOIN wide w ON u.v = w.k WHERE w.grp = o.grp ORDER BY u.n) FROM o";
    let got = rows(&core, "alice", sql);
    assert_eq!(got, vec![vec![texts(&vec![Some("x"); 600])]]);
    // 1 要素に多数の行が当たり、同じ要素が 2 回現れると要素数の上限を超える。
    exec(&core, "alice", "INSERT INTO o VALUES (2, 1, '{7,7}')");
    assert_eq!(code(&core, "alice", sql), "54000");
    assert_eq!(
        code(&core, "alice", &format!("{sql} WHERE o.id = 2")),
        "54000"
    );
    exec(&core, "alice", "DELETE FROM o WHERE id = 2");

    // 1 件ずつは上限内でも、外側の行 × 要素の総量が文全体の上限を超える。
    exec(&core, "alice", "DELETE FROM wide WHERE id >= 10");
    let big = "y".repeat(100_000);
    exec(
        &core,
        "alice",
        &format!("UPDATE wide SET name = '{big}' WHERE grp = 1"),
    );
    assert_eq!(rows(&core, "alice", sql).len(), 1);
    for id in 2..20 {
        exec(
            &core,
            "alice",
            &format!("INSERT INTO o VALUES ({id}, 1, '{{7}}')"),
        );
    }
    assert_eq!(code(&core, "alice", sql), "54000");
}

#[test]
fn inner_scan_is_capped_by_the_result_row_limit() {
    let (core, _g) = open_with(|c| c.with_result_limits(ResultLimits::new(7)));
    let sql = "SELECT array(SELECT name FROM unnest(c.keys) WITH ORDINALITY u(v, n) \
               JOIN att ca ON u.v = ca.num WHERE ca.rel = c.rel ORDER BY u.n) FROM con c";
    assert_eq!(rows(&core, "alice", sql).len(), 7);
    for tenant in ["bob", "carol"] {
        exec(
            &core,
            tenant,
            "INSERT INTO att VALUES (20, 1, 1, 'x'), (21, 1, 1, 'y')",
        );
    }
    assert_eq!(rows(&core, "alice", sql).len(), 7);
    exec(
        &core,
        "alice",
        "INSERT INTO att VALUES (7, 9, 9, 'x'), (8, 9, 9, 'y')",
    );
    assert_eq!(code(&core, "alice", sql), "54000");
}

/// 内側の表を SCHEMA 修飾名と `search_path` の未修飾名で指せる。他テナントの SCHEMA は不在と同じ応答。
// intentional: docs/design/system-catalog-tenant-boundary.md
#[test]
fn inner_table_can_live_in_a_tenant_schema() {
    let (core, _g) = open();
    for q in [
        "CREATE SCHEMA sch",
        "CREATE TABLE sch.lk (id int PRIMARY KEY, k int, name text)",
        "INSERT INTO sch.lk VALUES (1, 2, 'two')",
    ] {
        exec(&core, "alice", q);
    }
    let sql = "SELECT array(SELECT name FROM unnest(c.keys) WITH ORDINALITY u(v, o) \
               JOIN sch.lk AS l ON u.v = l.k WHERE l.id = c.id ORDER BY u.o) FROM con c WHERE c.id = 1";
    assert_eq!(rows(&core, "alice", sql), vec![vec![texts(&[Some("two")])]]);
    let mut session = SessionState::default();
    session.allow_ddl();
    assert!(session.bind_resolution_tenant("alice"));
    let unqualified = sql.replace("sch.lk", "lk");
    core.execute_sql_in_session(
        &ctx("alice"),
        &mut session,
        "SET search_path TO sch, public",
    )
    .expect("set search_path");
    let SqlOutcome::Query(got) = core
        .execute_sql_in_session(&ctx("alice"), &mut session, &unqualified)
        .expect("unqualified")
    else {
        panic!("expected rows");
    };
    assert_eq!(got.rows[0].cells, vec![texts(&[Some("two")])]);
    // 他テナントから見た応答は、存在しない SCHEMA を指す文と同じ。
    assert_eq!(
        code(&core, "bob", sql),
        code(&core, "bob", &sql.replace("sch.lk", "nosuch.lk"))
    );
}

// DDL を積んだ Tx は受理しない（PostgreSQL は受理する）。
// tracked: #4533
#[test]
fn explicit_transactions_read_their_own_writes() {
    let (core, _g) = open();
    let mut session = SessionState::default();
    session.allow_ddl();
    let mut txn = core.new_session_transaction();
    let mut step = |sql: &str| core.execute_sql_in_txn(&ctx("alice"), &mut session, &mut txn, sql);
    step("BEGIN").expect("begin");
    step("INSERT INTO att VALUES (9, 1, 9, 'own')").expect("insert");
    let sql = format!("SELECT {INNER} FROM con AS c WHERE c.id = 4");
    let SqlOutcome::Query(got) = step(&sql).expect("read") else {
        panic!("expected rows");
    };
    assert_eq!(
        got.rows[0].cells,
        vec![texts(&[Some("own"), Some("a"), Some("a")])]
    );
    step("ROLLBACK").expect("rollback");
    step("BEGIN").expect("begin");
    step("CREATE TABLE extra (id int PRIMARY KEY)").expect("ddl");
    let err = step(&sql).expect_err("ddl transaction");
    assert_eq!(err.wire_code(), "0A000", "{err}");
    step("ROLLBACK").expect("rollback");
}
