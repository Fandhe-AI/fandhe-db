//! 棚卸しの呼び出し形（`unnest`・`generate_subscripts`・`row_number() OVER`）の結合テスト
//! （SQL-62・SQL-64・SQL-67・Issue #4533、親 #3562）。ポインタ: TASK-344・RLS-10。
//! 期待値は PostgreSQL 17.11 の実機（`scripts/pg17_compare/srf_call_forms/`）と照合した固定値。

use engine::core::EngineCore;
use engine::join_limits::JoinSizeLimits;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::exec::{Cell, ColumnMeta, QueryResult};
use engine::sql::mode::SessionState;
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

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

fn names(core: &EngineCore, tenant: &str, sql: &str) -> Vec<String> {
    query(core, tenant, sql)
        .columns
        .iter()
        .map(|c| match c {
            ColumnMeta::Scalar { name, .. } => name.clone(),
            other => format!("{other:?}"),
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

const N: Cell = Cell::Null;

/// PostgreSQL 17.11 へ作った照合用の表と同じ内容を alice の行として持つ。
fn open_with(f: impl FnOnce(EngineCore) -> EngineCore) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path("sql4533-srf");
    let guard = CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    let core = f(EngineCore::from_storage(
        storage,
        Box::new(CpuScalarProvider),
    ));
    for sql in [
        "CREATE TABLE s (id int PRIMARY KEY, name text, arr int[], tags text[], m int[])",
        "CREATE TABLE g (gid int PRIMARY KEY, id int, label text)",
    ] {
        exec(&core, "alice", sql);
    }
    for sql in [
        "INSERT INTO s VALUES (1, 'a', '{10,20,30}', '{x,y}', '{{1,2},{3,4}}')",
        "INSERT INTO s VALUES (2, 'b', '{}', '{z}', NULL)",
        "INSERT INTO s VALUES (3, 'c', NULL, NULL, '{{7},{8}}')",
        "INSERT INTO s VALUES (4, 'd', '{7,NULL,9}', '{NULL,\"q r\"}', '{9}')",
        "INSERT INTO g VALUES (1, 1, 'one'), (2, 1, 'uno'), (3, 4, 'four'), (4, 2, 'two')",
    ] {
        exec(&core, "alice", sql);
    }
    (core, guard)
}

fn open() -> (EngineCore, CleanupGuard) {
    open_with(|c| c)
}

// ---- FROM の unnest -------------------------------------------------------

#[test]
fn from_unnest_without_lateral_word_expands_the_left_column() {
    let (core, _g) = open();
    let elems = vec![
        vec![i(1), i(10)],
        vec![i(1), i(20)],
        vec![i(1), i(30)],
        vec![i(4), i(7)],
        vec![i(4), i(9)],
        vec![i(4), N],
    ];
    for sql in [
        "SELECT s.id, u.v FROM s, unnest(s.arr) AS u(v) ORDER BY s.id, u.v",
        "SELECT s.id, u.v FROM s CROSS JOIN unnest(s.arr) AS u(v) ORDER BY s.id, u.v",
    ] {
        assert_eq!(rows(&core, "alice", sql), elems, "{sql}");
    }
    let sql = "SELECT s.id, unnest FROM s, unnest(arr) ORDER BY s.id, unnest";
    assert_eq!(names(&core, "alice", sql), ["id", "unnest"]);
    assert_eq!(rows(&core, "alice", sql), elems);
    // LEFT は要素の無い外側の行（id 2・3）を残す。
    let sql = "SELECT s.id, u.v FROM s LEFT JOIN unnest(s.arr) AS u(v) ON true ORDER BY s.id, u.v";
    let mut left = elems;
    left.splice(3..3, [vec![i(2), N], vec![i(3), N]]);
    assert_eq!(rows(&core, "alice", sql), left);
}

#[test]
fn multi_argument_unnest_pads_shorter_arrays_with_null() {
    let (core, _g) = open();
    let sql = "SELECT s.id, k.key, k.option, k.arridx \
               FROM s, unnest(s.arr, s.tags) WITH ORDINALITY k(key, option, arridx) \
               ORDER BY s.id, k.arridx";
    assert_eq!(
        names(&core, "alice", sql),
        ["id", "key", "option", "arridx"]
    );
    assert_eq!(
        rows(&core, "alice", sql),
        vec![
            vec![i(1), i(10), t("x"), i(1)],
            vec![i(1), i(20), t("y"), i(2)],
            vec![i(1), i(30), N, i(3)],
            vec![i(2), N, t("z"), i(1)],
            vec![i(4), i(7), N, i(1)],
            vec![i(4), N, t("q r"), i(2)],
            vec![i(4), i(9), N, i(3)],
        ]
    );
    // 列別名が足りない列は `unnest`。
    let sql = "SELECT * FROM s, unnest(s.arr, s.tags) AS k(a) ORDER BY id, a, unnest";
    assert_eq!(
        names(&core, "alice", sql),
        ["id", "name", "arr", "tags", "m", "a", "unnest"]
    );
    assert_eq!(rows(&core, "alice", sql).len(), 7);
    // LEFT は要素の無い外側の行を残す。`LATERAL` 語つきも同じ行になる。
    let got = rows(
        &core,
        "alice",
        "SELECT s.id, k.a, k.n FROM s LEFT JOIN unnest(s.arr, s.tags) \
         WITH ORDINALITY AS k(a, b, n) ON true ORDER BY s.id, k.n",
    );
    assert_eq!(got.len(), 8);
    assert!(got.contains(&vec![i(3), N, N]));
    assert_eq!(
        rows(
            &core,
            "alice",
            "SELECT s.id, k.a, k.b FROM s, LATERAL unnest(s.arr, s.tags) AS k(a, b) ORDER BY s.id"
        )
        .len(),
        7
    );
}

#[test]
fn from_unnest_errors_follow_postgres_sqlstates() {
    let (core, _g) = open();
    for (sql, expected) in [
        ("SELECT s.id FROM s, unnest(s.arr) AS u(v, w)", "42P10"),
        (
            "SELECT s.id FROM s, unnest(s.arr, s.tags) AS k(a, b, c)",
            "42P10",
        ),
        (
            "SELECT s.id FROM s RIGHT JOIN unnest(s.arr) AS u(v) ON true",
            "42P10",
        ),
        (
            "SELECT s.id FROM s, unnest(s.arr, s.name) AS k(a, b)",
            "42883",
        ),
        (
            "SELECT s.id FROM s, unnest(s.arr, s.nope) AS k(a, b)",
            "42703",
        ),
        ("SELECT s.id FROM s, unnest(x.arr) AS u(v)", "42P01"),
    ] {
        assert_eq!(code(&core, "alice", sql), expected, "{sql}");
    }
    // PostgreSQL は受理するが本実装が拒否する形。
    // tracked: #3562
    for sql in [
        "SELECT s.id FROM s, g, unnest(s.arr, g.label) AS k(a, b)",
        "SELECT * FROM s, unnest(s.arr, s.tags) WITH ORDINALITY",
    ] {
        assert_eq!(code(&core, "alice", sql), "0A000", "{sql}");
    }
    // 定数・式の引数は `LATERAL` 語が無ければ従来の構文誤り。
    // tracked: #3534
    for sql in [
        "SELECT s.id FROM s, unnest(ARRAY[1]) AS u(v)",
        "SELECT s.id FROM s, unnest() AS u(v)",
    ] {
        assert_eq!(code(&core, "alice", sql), "42601", "{sql}");
    }
}

#[test]
fn view_definitions_keep_rejecting_the_new_from_forms() {
    let (core, _g) = open();
    // 保存時の外側参照の修飾は 1 引数の `LATERAL` 形だけを扱うため、定義の文脈は開かない。
    // tracked: #3562
    for (sql, expected) in [
        (
            "CREATE VIEW v AS SELECT s.id, u.v FROM s, unnest(s.arr) AS u(v) LIMIT 10",
            "42601",
        ),
        (
            "CREATE VIEW v AS SELECT s.id, k.a FROM s, LATERAL unnest(s.arr, s.tags) AS k(a, b) LIMIT 10",
            "0A000",
        ),
    ] {
        assert_eq!(code(&core, "alice", sql), expected, "{sql}");
    }
    assert_eq!(code(&core, "alice", "SELECT * FROM v"), "42P01");
}

#[test]
fn from_unnest_row_cap_counts_the_longest_array_of_visible_rows() {
    let (core, _g) = open_with(|c| c.with_join_limits(JoinSizeLimits::new(8, 1_000, 7)));
    let sql = "SELECT k.a FROM s, unnest(s.arr, s.tags) AS k(a, b) LIMIT 1";
    // 可視行の行数は 3 + 1 + 0 + 3 = 7。
    assert_eq!(rows(&core, "alice", sql).len(), 1);
    exec(
        &core,
        "bob",
        "INSERT INTO s VALUES (100, 'bob', '{1,2,3,4,5,6,7,8,9}', NULL, NULL)",
    );
    assert_eq!(rows(&core, "alice", sql).len(), 1);
    exec(
        &core,
        "alice",
        "INSERT INTO s VALUES (5, 'e', NULL, '{w}', NULL)",
    );
    assert_eq!(code(&core, "alice", sql), "54000");
}
