//! 棚卸しの呼び出し形（`unnest`・`generate_subscripts`・`row_number() OVER`）の結合テスト
//! （SQL-62・SQL-64・SQL-67・Issue #4533、親 #3562）。ポインタ: TASK-344・RLS-10。
//! 期待値は PostgreSQL 17.11 の実機（`scripts/pg17_compare/srf_call_forms/`）と照合した固定値。

use engine::core::EngineCore;
use engine::join_limits::JoinSizeLimits;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::result_limits::ResultLimits;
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

fn names(core: &EngineCore, tenant: &str, sql: &str) -> Vec<String> {
    query(core, tenant, sql)
        .columns
        .iter()
        .map(|c| match c {
            ColumnMeta::Scalar { name, .. } | ColumnMeta::Computed { name, .. } => name.clone(),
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

/// 順位付け窓関数の値。
fn n(v: u64) -> Cell {
    Cell::Integer(v)
}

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

// intentional: docs/design/lateral-derived-table.md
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
    // tracked: #3160
    for sql in [
        "SELECT s.id FROM s, unnest(ARRAY[1]) AS u(v)",
        "SELECT s.id FROM s, unnest() AS u(v)",
    ] {
        assert_eq!(code(&core, "alice", sql), "42601", "{sql}");
    }
}

// tracked: #3562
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

// ---- 選択リストの unnest・generate_subscripts ------------------------------

#[test]
fn select_list_srfs_advance_together_and_pad_with_null() {
    let (core, _g) = open();
    let sql = "SELECT id, unnest(arr), generate_subscripts(arr, 1) FROM s ORDER BY id";
    assert_eq!(
        names(&core, "alice", sql),
        ["id", "unnest", "generate_subscripts"]
    );
    assert_eq!(
        rows(&core, "alice", sql),
        vec![
            vec![i(1), i(10), i(1)],
            vec![i(1), i(20), i(2)],
            vec![i(1), i(30), i(3)],
            vec![i(4), i(7), i(1)],
            vec![i(4), N, i(2)],
            vec![i(4), i(9), i(3)],
        ]
    );
    let sql = "SELECT id, unnest(arr) AS a, unnest(tags) AS t, generate_subscripts(arr, 1) AS o \
               FROM s ORDER BY id, o";
    assert_eq!(
        rows(&core, "alice", sql),
        vec![
            vec![i(1), i(10), t("x"), i(1)],
            vec![i(1), i(20), t("y"), i(2)],
            vec![i(1), i(30), N, i(3)],
            vec![i(2), N, t("z"), N],
            vec![i(4), i(7), N, i(1)],
            vec![i(4), N, t("q r"), i(2)],
            vec![i(4), i(9), N, i(3)],
        ]
    );
    let sql = "SELECT unnest(arr), unnest(tags) FROM s ORDER BY id";
    assert_eq!(names(&core, "alice", sql), ["unnest", "unnest"]);
    assert_eq!(rows(&core, "alice", sql).len(), 7);
}

#[test]
fn select_list_srfs_follow_array_dimensions() {
    let (core, _g) = open();
    assert_eq!(
        rows(
            &core,
            "alice",
            "SELECT id, unnest(m) AS v, generate_subscripts(m, 1) AS o FROM s ORDER BY id, v"
        ),
        vec![
            vec![i(1), i(1), i(1)],
            vec![i(1), i(2), i(2)],
            vec![i(1), i(3), N],
            vec![i(1), i(4), N],
            vec![i(3), i(7), i(1)],
            vec![i(3), i(8), i(2)],
            vec![i(4), i(9), i(1)],
        ]
    );
    assert_eq!(
        rows(
            &core,
            "alice",
            "SELECT id, generate_subscripts(m, 2) FROM s ORDER BY id"
        ),
        vec![vec![i(1), i(1)], vec![i(1), i(2)], vec![i(3), i(1)]]
    );
    for dim in ["3", "0", "-1", "NULL"] {
        let sql = format!("SELECT id, generate_subscripts(m, {dim}) FROM s ORDER BY id");
        assert!(rows(&core, "alice", &sql).is_empty(), "{sql}");
    }
}

#[test]
fn select_list_srfs_order_and_slice_after_expansion() {
    let (core, _g) = open();
    for (sql, expected) in [
        (
            "SELECT id, unnest(arr) AS v FROM s WHERE id > 1 ORDER BY v DESC, id",
            vec![vec![i(4), N], vec![i(4), i(9)], vec![i(4), i(7)]],
        ),
        (
            "SELECT id, unnest(arr) FROM s ORDER BY 2, 1",
            vec![
                vec![i(4), i(7)],
                vec![i(4), i(9)],
                vec![i(1), i(10)],
                vec![i(1), i(20)],
                vec![i(1), i(30)],
                vec![i(4), N],
            ],
        ),
        (
            "SELECT id, unnest(arr) AS v FROM s ORDER BY name DESC, v",
            vec![
                vec![i(4), i(7)],
                vec![i(4), i(9)],
                vec![i(4), N],
                vec![i(1), i(10)],
                vec![i(1), i(20)],
                vec![i(1), i(30)],
            ],
        ),
        (
            "SELECT id, unnest(arr) FROM s ORDER BY id LIMIT 2 OFFSET 1",
            vec![vec![i(1), i(20)], vec![i(1), i(30)]],
        ),
    ] {
        assert_eq!(rows(&core, "alice", sql), expected, "{sql}");
    }
    assert_eq!(
        rows(&core, "alice", "SELECT unnest(tags) AS v FROM s"),
        vec![
            vec![t("x")],
            vec![t("y")],
            vec![t("z")],
            vec![N],
            vec![t("q r")]
        ]
    );
    // JOIN の選択リストでも同じ。
    assert_eq!(
        rows(
            &core,
            "alice",
            "SELECT s.id, unnest(s.arr) AS v, g.label FROM s JOIN g ON s.id = g.id \
             ORDER BY g.gid, v"
        ),
        vec![
            vec![i(1), i(10), t("one")],
            vec![i(1), i(20), t("one")],
            vec![i(1), i(30), t("one")],
            vec![i(1), i(10), t("uno")],
            vec![i(1), i(20), t("uno")],
            vec![i(1), i(30), t("uno")],
            vec![i(4), i(7), t("four")],
            vec![i(4), i(9), t("four")],
            vec![i(4), N, t("four")],
        ]
    );
}

// tracked: #3562
#[test]
fn select_list_srf_unsupported_forms_stay_rejected() {
    let (core, _g) = open();
    // PostgreSQL も拒否する形。
    // intentional: docs/design/system-catalog-tenant-boundary.md
    for (sql, expected) in [
        ("SELECT unnest(name) FROM s", "42883"),
        ("SELECT unnest() FROM s", "42883"),
        ("SELECT unnest(arr, tags) FROM s", "42883"),
        ("SELECT generate_subscripts(arr) FROM s", "42883"),
        ("SELECT generate_subscripts(name, 1) FROM s", "42883"),
        ("SELECT unnest(nope) FROM s", "42703"),
        (
            "SELECT unnest(arr), unnest(tags) FROM s ORDER BY unnest",
            "42702",
        ),
        ("SELECT id, unnest(arr) FROM s ORDER BY 3", "42P10"),
    ] {
        assert_eq!(code(&core, "alice", sql), expected, "{sql}");
    }
    // PostgreSQL は受理するが本実装が拒否する形。
    // tracked: #3562
    for (sql, expected) in [
        ("SELECT unnest(arr) + 1 FROM s", "42883"),
        ("SELECT *, unnest(arr) FROM s", "42601"),
        ("SELECT unnest(ARRAY[1, 2]) FROM s", "42883"),
        ("SELECT DISTINCT unnest(arr) FROM s", "42601"),
        ("SELECT count(*), unnest(arr) FROM s GROUP BY arr", "22000"),
        ("SELECT pg_catalog.unnest(arr) FROM s", "42883"),
        (
            "SELECT unnest(arr) FROM s WHERE id IN (SELECT id FROM g)",
            "42883",
        ),
        (
            "CREATE VIEW v AS SELECT unnest(arr) FROM s LIMIT 10",
            "42601",
        ),
        ("EXPLAIN SELECT unnest(arr) FROM s", "42883"),
        (
            "SELECT unnest(arr) FROM s UNION SELECT unnest(arr) FROM s",
            "42883",
        ),
        (
            "INSERT INTO s (id, arr) SELECT unnest(arr), arr FROM s",
            "42883",
        ),
        ("CREATE TABLE copy_s AS SELECT unnest(arr) FROM s", "42883"),
    ] {
        let mut session = SessionState::default();
        session.allow_ddl();
        let got = core.execute_sql_in_session(&ctx("alice"), &mut session, sql);
        assert_eq!(
            got.map(|_| ()).map_err(|e| e.wire_code()),
            Err(expected),
            "{sql}"
        );
    }
    // カーソルはトランザクション内でしか宣言できないため、`BEGIN` の中で確かめる。
    let mut session = SessionState::default();
    let mut txn = core.new_session_transaction();
    core.execute_sql_in_txn(&ctx("alice"), &mut session, &mut txn, "BEGIN")
        .expect("begin");
    let sql = "DECLARE c CURSOR FOR SELECT unnest(arr) FROM s";
    let err = core
        .execute_sql_in_txn(&ctx("alice"), &mut session, &mut txn, sql)
        .expect_err(sql);
    assert_eq!(err.wire_code(), "42883", "{sql}");
    assert_eq!(code(&core, "alice", "SELECT * FROM copy_s"), "42P01");
    assert_eq!(
        rows(&core, "alice", "SELECT id FROM s ORDER BY id").len(),
        4
    );
}

// tracked: #3562
#[test]
fn select_list_aliases_without_as_stay_rejected() {
    let (core, _g) = open();
    // PostgreSQL は別名か後置の述語として受理するが、本実装は通常の走査と同じく `AS` を要る。
    // tracked: #3562
    for sql in [
        "SELECT id, name n, unnest(arr) FROM s",
        "SELECT id, name isnull, unnest(arr) FROM s",
        "SELECT id, name notnull, unnest(arr) FROM s",
        "SELECT unnest(arr) isnull FROM s",
        "SELECT s.name isnull, unnest(s.arr) FROM s JOIN g ON s.id = g.id",
        "SELECT s.id, row_number() OVER (ORDER BY g.gid) isnull FROM s JOIN g ON s.id = g.id",
        "SELECT s.name isnull, row_number() OVER (ORDER BY g.gid) FROM s JOIN g ON s.id = g.id",
    ] {
        assert_eq!(code(&core, "alice", sql), "42601", "{sql}");
    }
}

#[test]
fn order_by_a_column_selected_twice_is_not_ambiguous() {
    let (core, _g) = open();
    let got = rows(
        &core,
        "alice",
        "SELECT id, id, unnest(arr) FROM s ORDER BY id DESC",
    );
    assert_eq!(got.len(), 6);
    assert_eq!(got.first().map(|r| r[..2].to_vec()), Some(vec![i(4), i(4)]));
    assert_eq!(got.last().map(|r| r[..2].to_vec()), Some(vec![i(1), i(1)]));
    let got = rows(
        &core,
        "alice",
        "SELECT s.id, s.id, row_number() OVER (ORDER BY g.gid) AS n \
         FROM s JOIN g ON s.id = g.id ORDER BY id",
    );
    assert_eq!(got.len(), 4);
    // 別の列・別の式が同じ名前を持つ場合は曖昧のまま。
    // intentional: docs/design/system-catalog-tenant-boundary.md
    for sql in [
        "SELECT id AS x, name AS x, unnest(arr) FROM s ORDER BY x",
        "SELECT arr AS unnest, unnest(arr) FROM s ORDER BY unnest",
    ] {
        assert_eq!(code(&core, "alice", sql), "42702", "{sql}");
    }
    // PostgreSQL は同じ式とみなすが、本実装は書き方が違う列参照と関数の項目を同じと判定しない。
    // tracked: #3562
    for sql in [
        "SELECT id, s.id, unnest(arr) FROM s ORDER BY id",
        "SELECT unnest(arr) AS v, unnest(arr) AS v FROM s ORDER BY v",
    ] {
        assert_eq!(code(&core, "alice", sql), "42702", "{sql}");
    }
}

// intentional: docs/design/system-catalog-tenant-boundary.md
#[test]
fn a_user_function_with_the_same_name_blocks_only_that_tenants_select_list_srf() {
    let (core, _g) = open();
    let sql = "SELECT unnest(arr) FROM s ORDER BY id";
    let before = rows(&core, "alice", sql);
    // 関数はセッションの登録簿を引く。他テナントのセッションの同名の関数は alice の応答に現れない。
    let mut bob = SessionState::default();
    bob.allow_ddl();
    let mut alice = SessionState::default();
    alice.allow_ddl();
    for f in ["unnest(x) AS x", "generate_subscripts(x, y) AS x"] {
        core.execute_sql_in_session(&ctx("bob"), &mut bob, &format!("CREATE FUNCTION {f}"))
            .expect("bob function");
    }
    assert_eq!(rows(&core, "alice", sql), before);
    core.execute_sql_in_session(&ctx("alice"), &mut alice, "CREATE FUNCTION unnest(x) AS x")
        .expect("alice function");
    let err = core
        .execute_sql_in_session(&ctx("alice"), &mut alice, sql)
        .expect_err("same name");
    assert_eq!(err.wire_code(), "0A000");
}

// ---- JOIN と順位付け窓関数 ---------------------------------------------------

#[test]
fn row_number_over_a_join_numbers_rows_per_partition() {
    let (core, _g) = open();
    let sql =
        "SELECT s.id, g.label, row_number() OVER (PARTITION BY s.id ORDER BY g.gid) AS attnum \
               FROM s JOIN g ON s.id = g.id ORDER BY s.id, g.gid";
    assert_eq!(names(&core, "alice", sql), ["id", "label", "attnum"]);
    assert_eq!(
        rows(&core, "alice", sql),
        vec![
            vec![i(1), t("one"), n(1)],
            vec![i(1), t("uno"), n(2)],
            vec![i(2), t("two"), n(1)],
            vec![i(4), t("four"), n(1)],
        ]
    );
    let sql = "SELECT s.name, row_number() OVER (PARTITION BY s.name ORDER BY g.label) \
               FROM s JOIN g ON s.id = g.id ORDER BY s.name, g.label";
    assert_eq!(names(&core, "alice", sql), ["name", "row_number"]);
    assert_eq!(
        rows(&core, "alice", sql),
        vec![
            vec![t("a"), n(1)],
            vec![t("a"), n(2)],
            vec![t("b"), n(1)],
            vec![t("d"), n(1)],
        ]
    );
    // 窓は全行で番号を振り、並べ替えと切り出しはその後。
    assert_eq!(
        rows(
            &core,
            "alice",
            "SELECT s.id, g.gid, row_number() OVER (ORDER BY g.gid DESC) AS n \
             FROM s JOIN g ON s.id = g.id ORDER BY g.gid LIMIT 2 OFFSET 1"
        ),
        vec![vec![i(1), i(2), n(3)], vec![i(4), i(3), n(2)]]
    );
}

// tracked: #3562
#[test]
fn window_over_a_join_keeps_unsupported_forms_rejected() {
    let (core, _g) = open();
    // PostgreSQL は受理するが本実装が拒否する形。
    // tracked: #3562
    for sql in [
        "SELECT s.id, row_number() OVER (ORDER BY g.gid) AS n FROM s JOIN g ON s.id = g.id ORDER BY n",
        "SELECT s.id, count(*) OVER () FROM s JOIN g ON s.id = g.id",
        "SELECT * FROM (SELECT s.id, row_number() OVER (ORDER BY g.gid) AS n \
         FROM s JOIN g ON s.id = g.id) c",
    ] {
        assert_eq!(code(&core, "alice", sql), "42601", "{sql}");
    }
}

// ---- 横断（上限・可視性・権限・トランザクション） -----------------------------

/// 3 テナント分の行を足す。bob・carol の行は alice から見えない。
fn add_other_tenants(core: &EngineCore) {
    for (tenant, id) in [("bob", 100), ("carol", 200)] {
        exec(
            core,
            tenant,
            &format!("INSERT INTO s VALUES ({id}, 'a', '{{1,2,3,4,5,6,7,8,9}}', '{{q}}', '{{5}}')"),
        );
        exec(
            core,
            tenant,
            &format!("INSERT INTO g VALUES ({id}, 1, 'hidden')"),
        );
    }
}

const FORMS: [&str; 4] = [
    "SELECT s.id, k.a, k.n FROM s, unnest(s.arr, s.tags) WITH ORDINALITY AS k(a, b, n)",
    "SELECT id, unnest(arr), generate_subscripts(arr, 1) FROM s",
    "SELECT s.id, unnest(s.arr), g.label FROM s JOIN g ON s.id = g.id",
    "SELECT s.id, g.label, row_number() OVER (PARTITION BY s.name ORDER BY g.gid) \
     FROM s JOIN g ON s.id = g.id",
];

#[test]
fn invisible_rows_never_change_rows_counts_or_numbers() {
    let (core, _g) = open();
    let before: Vec<_> = FORMS.iter().map(|q| rows(&core, "alice", q)).collect();
    add_other_tenants(&core);
    for (sql, expected) in FORMS.iter().zip(before) {
        assert_eq!(rows(&core, "alice", sql), expected, "{sql}");
    }
}

#[test]
fn select_list_row_cap_ignores_limit_and_invisible_rows() {
    let (core, _g) = open_with(|c| c.with_result_limits(ResultLimits::new(6)));
    add_other_tenants(&core);
    let sql = "SELECT unnest(arr) FROM s LIMIT 1";
    // alice の展開後の行数は 6。
    assert_eq!(rows(&core, "alice", sql).len(), 1);
    exec(
        &core,
        "alice",
        "INSERT INTO s VALUES (5, 'e', '{1}', NULL, NULL)",
    );
    assert_eq!(code(&core, "alice", sql), "54000");
}

#[test]
fn new_forms_require_select_on_the_whole_table() {
    let path = unique_db_path("sql4533-acl");
    let _g = CleanupGuard(path.clone());
    let core = EngineCore::from_storage(
        Storage::open(&path).expect("open storage"),
        Box::new(CpuScalarProvider),
    );
    let mut ddl = ddl_session();
    for q in [
        "CREATE ROLE ra",
        "CREATE ROLE rb",
        "CREATE TABLE s (id int PRIMARY KEY, arr int[], tags text[])",
        "CREATE TABLE u (id int PRIMARY KEY, arr int[], tags text[])",
        "INSERT INTO s VALUES (1, '{1}', '{x}')",
        "INSERT INTO u VALUES (1, '{1}', '{x}')",
    ] {
        auto(&core, "alice", &mut ddl, q);
    }
    for q in [
        "GRANT SELECT (id, arr) ON s TO rb",
        "GRANT SELECT ON u TO rb",
    ] {
        auto(&core, "alice", &mut owner_session(), q);
    }
    let run_as_rb = |sql: &str| {
        core.execute_sql_in_session(&ctx("alice"), &mut acl_session(), sql)
            .map(|_| ())
            .map_err(|e| e.wire_code())
    };
    let forms = |t: &str| {
        [
            format!("SELECT id, unnest(arr) FROM {t}"),
            format!("SELECT id, generate_subscripts(tags, 1) FROM {t}"),
            format!("SELECT x.id FROM {t} x, unnest(x.arr, x.tags) AS k(a, b)"),
        ]
    };
    for sql in forms("u") {
        assert_eq!(run_as_rb(&sql), Ok(()), "{sql}");
    }
    // 列単位の付与だけでは通さない（PostgreSQL より厳しい）。
    // tracked: #3562
    for sql in forms("s") {
        assert_eq!(run_as_rb(&sql), Err("42501"), "{sql}");
    }
}

// tracked: #3562
#[test]
fn catalog_relations_stay_unsupported() {
    let (core, _g) = open();
    // intentional: docs/design/system-catalog-tenant-boundary.md
    for sql in [
        "SELECT k FROM pg_catalog.pg_index, unnest(indkey) AS u(k)",
        "SELECT unnest(indkey) FROM pg_catalog.pg_index",
    ] {
        assert_eq!(code(&core, "alice", sql), "0A000", "{sql}");
    }
}

#[test]
fn explicit_and_ddl_transactions_accept_the_same_forms() {
    let (core, _g) = open();
    for ddl in [None, Some("CREATE TABLE extra (id int PRIMARY KEY)")] {
        let mut session = SessionState::default();
        session.allow_ddl();
        let mut txn = core.new_session_transaction();
        let mut step = |sql: &str| {
            core.execute_sql_in_txn(&ctx("alice"), &mut session, &mut txn, sql)
                .unwrap_or_else(|e| panic!("{sql}: {e}"))
        };
        step("BEGIN");
        if let Some(q) = ddl {
            step(q);
        }
        for sql in FORMS {
            step(sql);
        }
        step("ROLLBACK");
    }
}

#[test]
fn a_named_window_over_a_join_matches_the_inline_form() {
    let (core, _g) = open();
    let inline = rows(
        &core,
        "alice",
        "SELECT s.id, row_number() OVER (PARTITION BY s.id ORDER BY g.gid) AS n \
         FROM s JOIN g ON s.id = g.id ORDER BY s.id, g.gid",
    );
    let named = rows(
        &core,
        "alice",
        "SELECT s.id, row_number() OVER w AS n FROM s JOIN g ON s.id = g.id \
         WINDOW w AS (PARTITION BY s.id ORDER BY g.gid) ORDER BY s.id, g.gid",
    );
    assert!(!inline.is_empty());
    assert_eq!(named, inline);
}

// ---- JOIN の上の順位付け窓関数 --------------------------------------------

#[test]
fn join_rank_and_dense_rank_treat_ties_like_postgres() {
    let (core, _g) = open();
    // 窓の `ORDER BY` キー `g.id` は 1 が 2 行あるため、同順位が出る。
    let expected = vec![
        vec![i(1), i(1), n(1), n(1)],
        vec![i(1), i(2), n(1), n(1)],
        vec![i(4), i(3), n(4), n(3)],
        vec![i(2), i(4), n(3), n(2)],
    ];
    for sql in [
        "SELECT s.id, g.gid, rank() OVER (ORDER BY g.id), dense_rank() OVER (ORDER BY g.id) \
         FROM s JOIN g ON s.id = g.id ORDER BY g.gid",
        "SELECT s.id, g.gid, rank() OVER w, dense_rank() OVER w FROM s JOIN g ON s.id = g.id \
         WINDOW w AS (ORDER BY g.id) ORDER BY g.gid",
    ] {
        assert_eq!(
            names(&core, "alice", sql),
            ["id", "gid", "rank", "dense_rank"]
        );
        assert_eq!(rows(&core, "alice", sql), expected, "{sql}");
    }
    let sql = "SELECT g.gid, rank() OVER (PARTITION BY s.name ORDER BY g.id DESC), \
               dense_rank() OVER (PARTITION BY s.id ORDER BY s.name) \
               FROM s JOIN g ON s.id = g.id ORDER BY g.gid";
    assert_eq!(
        rows(&core, "alice", sql),
        vec![
            vec![i(1), n(1), n(1)],
            vec![i(2), n(1), n(1)],
            vec![i(3), n(1), n(1)],
            vec![i(4), n(1), n(1)],
        ]
    );
    // 参照されない定義の修飾子は解決する側が無いので、受理しない（PostgreSQL は列があれば受理する）。
    // tracked: #3562
    for window in ["ORDER BY nosuch.zzz", "ORDER BY g.gid"] {
        let sql = format!("SELECT s.id FROM s JOIN g ON s.id = g.id WINDOW w AS ({window})");
        assert_eq!(code(&core, "alice", &sql), "42601", "{sql}");
    }
}

#[test]
fn explain_accepts_multi_argument_lateral_unnest() {
    let (core, _g) = open();
    let sql = "EXPLAIN SELECT s.id, k.a FROM s, LATERAL unnest(s.arr, s.tags) AS k(a, b)";
    match run(&core, "alice", sql) {
        Ok(SqlOutcome::Explain(plan)) => {
            let lines: Vec<String> = plan
                .rows
                .into_iter()
                .flat_map(|r| r.cells)
                .filter_map(|c| match c {
                    Cell::Text(line) => Some(line.trim().to_string()),
                    _ => None,
                })
                .collect();
            assert_eq!(
                lines,
                [
                    "join",
                    "join_method: lateral",
                    "join_type: inner",
                    "join_keys: 0",
                    "join_filter: none",
                    "reevaluation: per_outer_row",
                    "-> scan",
                    "relation: 1",
                    "scalar_plan: plain_scan",
                    "access_path: full_scan",
                    "-> function_scan",
                    "relation: 2",
                    "function: unnest",
                    "ordinality: none",
                ]
            );
        }
        other => panic!("expected Explain for {sql}, got {other:?}"),
    }
}

// 非バイト列順の照合の列を持つ表では、次の形を拒否する（PostgreSQL は受理する）。
// tracked: #3562
#[test]
fn collated_tables_reject_sorting_and_window_forms() {
    let (core, _g) = open();
    exec(
        &core,
        "alice",
        "CREATE TABLE c (id int PRIMARY KEY, name text COLLATE \"ja-x-icu\", arr int[], tags text[])",
    );
    exec(
        &core,
        "alice",
        "INSERT INTO c VALUES (1, 'b', '{1}', '{b}')",
    );
    assert_eq!(
        rows(&core, "alice", "SELECT unnest(arr) FROM c"),
        vec![vec![i(1)]]
    );
    for sql in [
        "SELECT id, unnest(arr) FROM c ORDER BY id",
        "SELECT c.id, row_number() OVER (ORDER BY g.gid) FROM c JOIN g ON c.id = g.id",
        "SELECT k.a FROM c, unnest(c.tags) AS k(a)",
    ] {
        assert_eq!(code(&core, "alice", sql), "0A000", "{sql}");
    }
}
