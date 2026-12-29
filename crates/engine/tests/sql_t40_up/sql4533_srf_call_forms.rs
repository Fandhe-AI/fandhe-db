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
    // tracked: #4533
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

// tracked: #4533
#[test]
fn view_definitions_keep_rejecting_the_new_from_forms() {
    let (core, _g) = open();
    // 保存時の外側参照の修飾は 1 引数の `LATERAL` 形だけを扱うため、定義の文脈は開かない。
    // tracked: #4533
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

// tracked: #4533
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
    // tracked: #4533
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

// tracked: #4533
#[test]
fn select_list_aliases_without_as_stay_rejected() {
    let (core, _g) = open();
    // PostgreSQL は別名か後置の述語として受理するが、本実装は通常の走査と同じく `AS` を要る。
    // tracked: #4533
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
    // tracked: #4533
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

// tracked: #4533
#[test]
fn window_over_a_join_keeps_unsupported_forms_rejected() {
    let (core, _g) = open();
    // PostgreSQL は受理するが本実装が拒否する形。
    // tracked: #4533
    for sql in [
        "SELECT s.id, row_number() OVER (ORDER BY g.gid) AS n FROM s JOIN g ON s.id = g.id ORDER BY n",
        "SELECT s.id, count(*) OVER () FROM s JOIN g ON s.id = g.id",
    ] {
        assert_eq!(code(&core, "alice", sql), "42601", "{sql}");
    }
}

// tracked: #4533
/// PostgreSQL は受理するが、選択リストの集合返却関数・JOIN の窓と組み合わせられない形。
#[test]
fn srf_and_join_window_combinations_stay_rejected() {
    let (core, _g) = open();
    exec(
        &core,
        "alice",
        "CREATE VIEW lv AS SELECT id, arr FROM s ORDER BY id LIMIT 2",
    );
    for (sql, expected) in [
        (
            "SELECT unnest(s.arr), u.v FROM s, unnest(s.tags) AS u(v)",
            "42601",
        ),
        ("SELECT unnest(arr) FROM lv", "42601"),
        (
            "SELECT unnest(arr) FROM s WHERE id IN (SELECT id FROM g)",
            "42883",
        ),
        (
            "SELECT *, row_number() OVER (ORDER BY g.gid) FROM s JOIN g ON s.id = g.id",
            "42601",
        ),
    ] {
        assert_eq!(code(&core, "alice", sql), expected, "{sql}");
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
            format!("SELECT * FROM (SELECT id, unnest(arr) FROM {t}) d"),
            format!(
                "SELECT d.id FROM u JOIN (SELECT id, unnest(arr) AS v FROM {t}) d ON u.id = d.id"
            ),
            format!("SELECT array_agg(d.v) FROM (SELECT unnest(arr) AS v FROM {t}) d"),
            format!("SELECT * FROM (SELECT x.id, k.v FROM {t} x, unnest(x.arr) AS k(v)) d"),
            format!("SELECT * FROM (SELECT * FROM {t}, unnest({t}.arr) AS k(v)) d"),
        ]
    };
    for sql in forms("u") {
        assert_eq!(run_as_rb(&sql), Ok(()), "{sql}");
    }
    // 列単位の付与だけでは通さない（PostgreSQL より厳しい）。
    // tracked: #4533
    for sql in forms("s") {
        assert_eq!(run_as_rb(&sql), Err("42501"), "{sql}");
    }
}

// tracked: #4533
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
    // tracked: #4533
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
// tracked: #4533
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
    // 単独の派生表は、外側が順序・比較に依存しなければ読める。
    assert_eq!(
        rows(
            &core,
            "alice",
            "SELECT * FROM (SELECT id, unnest(arr) AS v FROM c) t"
        ),
        vec![vec![i(1), i(1)]]
    );
    let outer = "this collation is not supported in this expression";
    let join_input = "a CTE reading a collated column cannot be a JOIN input";
    for (sql, message) in [
        (
            "SELECT * FROM (SELECT id, unnest(arr) AS v FROM c) t ORDER BY v",
            outer,
        ),
        (
            "SELECT * FROM (SELECT id, unnest(arr) AS v FROM c) t WHERE t.v > 0",
            outer,
        ),
        (
            "SELECT g.gid FROM g JOIN (SELECT id, unnest(arr) AS v FROM c) t ON g.id = t.id",
            join_input,
        ),
        (
            "SELECT g.gid FROM g JOIN (SELECT c.id, unnest(c.arr) AS v FROM g h JOIN c \
             ON h.id = c.id) t ON g.id = t.id",
            join_input,
        ),
    ] {
        let err = run(&core, "alice", sql).expect_err(sql);
        assert_eq!(err.wire_code(), "0A000", "{sql}");
        assert!(err.to_string().ends_with(message), "{sql}: {err}");
    }
}

// ---- 拡張クエリの `Describe(Statement)` と `$n` ---------------------------

/// `$n` の型推論・ダミー値の型検査を通る列型を 1 表に集める（全て同じ 1 行）。
pub(crate) fn open_typed() -> (EngineCore, CleanupGuard) {
    let (core, guard) = open();
    exec(&core, "alice", "CREATE TYPE mood AS ENUM ('happy', 'sad')");
    exec(
        &core,
        "alice",
        "CREATE TABLE p (id int PRIMARY KEY, ta int[], e mood, u uuid, d date, ts timestamp, \
         tm time, tz timestamptz, n numeric(10,2), b bytea, bo boolean, t text, vc varchar(5), \
         bp char(3), iv interval, bg bigint, rl real, dp double precision, j json, jb jsonb, \
         bt bit(3), mt mood[], ua uuid[], v vector(2), jba jsonb[], ba bytea[])",
    );
    exec(
        &core,
        "alice",
        "INSERT INTO p VALUES (1, '{5,6}', 'happy', '550e8400-e29b-41d4-a716-446655440000', \
         '2026-01-02', '2026-01-02 03:04:05', '03:04:05', '2026-01-02 03:04:05+00', 1.50, \
         '\\x01', true, 'x', 'x', 'x', '1 day', 7, 1.5, 2.5, '{\"a\":1}', '{\"a\":1}', \
         '101', '{happy}', '{550e8400-e29b-41d4-a716-446655440000}', '[1,0]', NULL, NULL)",
    );
    (core, guard)
}

/// `(列, 一致する値)`。
pub(crate) const TYPED_COLUMNS: &[(&str, &str)] = &[
    ("id", "1"),
    ("e", "happy"),
    ("u", "550e8400-e29b-41d4-a716-446655440000"),
    ("d", "2026-01-02"),
    ("ts", "2026-01-02 03:04:05"),
    ("tm", "03:04:05"),
    ("tz", "2026-01-02 03:04:05+00"),
    ("n", "1.50"),
    ("b", "\\x01"),
    ("bo", "t"),
    ("t", "x"),
    ("vc", "x"),
    ("bp", "x"),
    ("iv", "1 day"),
    ("bg", "7"),
    ("rl", "1.5"),
    ("dp", "2.5"),
    ("j", "{\"a\":1}"),
    ("jb", "{\"a\": 1}"),
    ("bt", "101"),
    ("ta", "{5,6}"),
    ("mt", "{happy}"),
    ("ua", "{550e8400-e29b-41d4-a716-446655440000}"),
];

/// `Parse`→`Describe(Statement)`。成功なら `(パラメータ型)`、失敗なら `(段階, SQLSTATE)`。
pub(crate) fn describe_statement(
    core: &EngineCore,
    sql: &str,
) -> Result<String, (&'static str, &'static str)> {
    let prepared = core
        .parse_sql_prepared(sql)
        .map_err(|e| ("parse", e.wire_code()))?;
    core.describe_prepared_in_session(&SessionState::default(), &prepared)
        .map_err(|e| ("describe", e.wire_code()))?;
    Ok(format!("{:?}", prepared.param_types()))
}

/// `Parse`→`Bind`→`Execute` の行数。
pub(crate) fn execute_prepared(
    core: &EngineCore,
    sql: &str,
    values: &[&str],
) -> Result<usize, String> {
    let prepared = core.parse_sql_prepared(sql).map_err(|e| e.to_string())?;
    let mut session = SessionState::default();
    let values: Vec<Option<Vec<u8>>> = values.iter().map(|v| Some(v.as_bytes().to_vec())).collect();
    let parsed = core
        .bind_prepared_in_session(&session, &prepared, &values)
        .map_err(|e| e.to_string())?;
    match core
        .execute_parsed_in_session(&ctx("alice"), &mut session, &parsed)
        .map_err(|e| e.to_string())?
    {
        SqlOutcome::Query(r) => Ok(r.rows.len()),
        other => Err(format!("{other:?}")),
    }
}

/// 展開・窓の形の `Describe(Statement)` は、同じ `WHERE` の素の文と同じ成否・パラメータ型になる。
#[test]
fn describe_statement_with_where_params_matches_the_plain_statement() {
    let (core, _g) = open_typed();
    // ビューの述語（`t = 'x'`・`e <> 'sad'`）が先に合成されても、利用者の `$n` の序数がずれないことも見る。
    exec(
        &core,
        "alice",
        "CREATE VIEW pv AS SELECT * FROM p WHERE t = 'x' AND e <> 'sad'",
    );
    const JOINED: &str = "FROM p a JOIN p c ON a.id = c.id";
    let mut failures = Vec::new();
    let mut executed = 0usize;
    for (col, value) in TYPED_COLUMNS {
        for (pred, params) in [
            (format!("{col} = $1"), 1usize),
            (format!("{col} < $1"), 1),
            (format!("{col} BETWEEN $1 AND $2"), 2),
            (format!("{col} = $1 AND id = $2"), 2),
            (format!("{col} > $1"), 1),
            (format!("{col} LIKE $1"), 1),
            (format!("{col} IS DISTINCT FROM $1"), 1),
            (format!("id = $1 AND {col} = $2"), 2),
        ] {
            let values: Vec<&str> = if pred.contains("id = $2") {
                vec![value, "1"]
            } else if pred.starts_with("id = $1") {
                vec!["1", value]
            } else {
                vec![value; params]
            };
            let pairs = [
                (
                    format!("SELECT id FROM p WHERE {pred}"),
                    format!("SELECT unnest(ta) FROM p WHERE {pred}"),
                    2usize,
                ),
                (
                    format!("SELECT a.id {JOINED} WHERE {pred}"),
                    format!("SELECT a.id, row_number() OVER (ORDER BY a.id) {JOINED} WHERE {pred}"),
                    1,
                ),
                (
                    format!("SELECT p.id, v FROM p, LATERAL unnest(p.ta) AS x(v) WHERE {pred}"),
                    format!("SELECT p.id, v FROM p, unnest(p.ta) AS x(v) WHERE {pred}"),
                    2,
                ),
                (
                    format!("SELECT id FROM pv WHERE {pred}"),
                    format!("SELECT unnest(ta) FROM pv WHERE {pred}"),
                    2,
                ),
                (
                    format!("SELECT a.id {JOINED} WHERE a.{pred}"),
                    format!("SELECT unnest(a.ta) {JOINED} WHERE a.{pred}"),
                    2,
                ),
            ];
            for (control, sql, per_row) in pairs {
                let expected = describe_statement(&core, &control);
                let got = describe_statement(&core, &sql);
                if expected != got {
                    failures.push(format!("{sql}: {got:?} != {expected:?}"));
                    continue;
                }
                if got.is_ok() {
                    if let Ok(n) = execute_prepared(&core, &control, &values) {
                        executed += 1;
                        let got = execute_prepared(&core, &sql, &values);
                        if got != Ok(n * per_row) {
                            failures.push(format!("{sql} {values:?}: {got:?}, rows {n}"));
                        }
                    }
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    assert!(executed > 0);
}

/// 明示 Tx（DDL の前後）の `Describe(Statement)` も `$n` を受け、同じ Tx で作った表を解決する。
#[test]
fn describe_statement_with_params_inside_explicit_and_ddl_transactions() {
    let (core, _g) = open_typed();
    for ddl in [
        None,
        Some("CREATE TABLE q (id int PRIMARY KEY, ta int[], e mood)"),
    ] {
        let mut session = ddl_session();
        let mut txn = core.new_session_transaction();
        let table = if ddl.is_some() { "q" } else { "p" };
        for sql in ["BEGIN"].into_iter().chain(ddl) {
            core.execute_sql_in_txn(&ctx("alice"), &mut session, &mut txn, sql)
                .unwrap_or_else(|e| panic!("{sql}: {e}"));
        }
        let sql = format!("SELECT unnest(ta) FROM {table} WHERE e = $1");
        let prepared = core
            .parse_sql_prepared_with_declared_in_txn(&session, &txn, &sql, &[])
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
        let columns = core
            .describe_prepared_in_txn(&session, &txn, &prepared)
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
        assert_eq!(columns.map(|c| c.len()), Some(1), "{sql}");
    }
}

// intentional: docs/design/system-catalog-tenant-boundary.md
/// ダミー値の語彙照合の省略は `$n` の位置だけで、同じ文の不正な実リテラルは `Describe` でも拒否する。
#[test]
fn describe_statement_still_checks_real_literals_next_to_params() {
    let (core, _g) = open_typed();
    for sql in [
        "SELECT unnest(ta) FROM p WHERE e = 'bogus' AND id = $1",
        "SELECT unnest(ta) FROM p WHERE e = $1 AND e = 'bogus'",
        "SELECT unnest(ta) FROM p WHERE e = 'bogus' AND e = $1",
    ] {
        assert_eq!(
            describe_statement(&core, sql),
            Err(("describe", "22P02")),
            "{sql}"
        );
    }
}

// intentional: docs/design/wire-extended-query-param-binding.md
/// `WHERE` 以外の `$n` は、素の文と同じ段階・SQLSTATE で拒否するか、同じように受理する。
#[test]
fn params_outside_where_behave_like_the_plain_statement() {
    let (core, _g) = open_typed();
    for (sql, control) in [
        (
            "SELECT unnest(ta) FROM p LIMIT $1",
            "SELECT id FROM p LIMIT $1",
        ),
        (
            "SELECT unnest(ta) FROM p ORDER BY id OFFSET $1",
            "SELECT id FROM p ORDER BY id OFFSET $1",
        ),
        (
            "SELECT unnest(ta) FROM p WHERE e = $1 ORDER BY id LIMIT $2",
            "SELECT id FROM p WHERE e = $1 ORDER BY id LIMIT $2",
        ),
        (
            "SELECT generate_subscripts(ta, $1) FROM p",
            "SELECT id, $1 FROM p",
        ),
        ("SELECT $1, unnest(ta) FROM p", "SELECT $1, id FROM p"),
        (
            "SELECT unnest(ta) FROM p ORDER BY $1",
            "SELECT id FROM p ORDER BY $1",
        ),
        (
            "SELECT a.id, row_number() OVER (ORDER BY a.id) FROM p a JOIN p c ON a.id = c.id \
             LIMIT $1",
            "SELECT a.id FROM p a JOIN p c ON a.id = c.id LIMIT $1",
        ),
    ] {
        let expected = describe_statement(&core, control);
        assert!(expected.is_err(), "{control}: {expected:?}");
        assert_eq!(describe_statement(&core, sql), expected, "{sql}");
    }
}

// ---- 内部の列名の非露出 -----------------------------------------------------

/// 実行の成否。失敗は `(SQLSTATE, 文言)`。
fn outcome(core: &EngineCore, sql: &str) -> Result<(), (&'static str, String)> {
    match run(core, "alice", sql) {
        Ok(_) => Ok(()),
        Err(e) => Err((e.wire_code(), e.to_string())),
    }
}

/// 展開・窓の本文の列を受ける内部名（制御文字と接頭辞）が応答の文字列に無いことを確かめる。
fn assert_no_internal_name(sql: &str, text: &str) {
    assert!(
        !text.contains('\u{1}') && !text.contains("srfc") && !text.contains("srfv"),
        "{sql}: internal column name leaked: {text:?}"
    );
}

// intentional: docs/design/system-catalog-tenant-boundary.md
// tracked: #4533
/// 並べ替え・窓のキーに使えない型は、素の走査と同じ SQLSTATE と文言（利用者の列名）で拒否する。
#[test]
fn unusable_sort_and_window_keys_report_the_users_column_like_a_plain_scan() {
    let (core, _g) = open_typed();
    const JOINED: &str = "FROM p a JOIN p c ON a.id = c.id";
    let mut failures = Vec::new();
    let mut rejected = 0usize;
    let columns = TYPED_COLUMNS.iter().map(|(c, _)| *c);
    for col in columns.chain(["v", "jba", "ba"]) {
        let single = format!("SELECT id FROM p ORDER BY {col}");
        let selected = format!("SELECT {col} FROM p ORDER BY {col}");
        let by_window = format!("SELECT id, row_number() OVER (ORDER BY {col}) FROM p");
        let by_partition = format!("SELECT id, row_number() OVER (PARTITION BY {col}) FROM p");
        let after_window =
            format!("SELECT id, row_number() OVER (ORDER BY id) FROM p ORDER BY {col}");
        for (control, sql) in [
            (
                &single,
                format!("SELECT id, unnest(ta) FROM p ORDER BY {col}"),
            ),
            (
                &single,
                format!("SELECT unnest(ta) FROM p ORDER BY p.{col} DESC"),
            ),
            (
                &selected,
                format!("SELECT {col}, unnest(ta) FROM p ORDER BY {col}"),
            ),
            (
                &selected,
                format!("SELECT {col}, unnest(ta) FROM p ORDER BY 1"),
            ),
            (
                &after_window,
                format!("SELECT a.id, row_number() OVER (ORDER BY a.id) {JOINED} ORDER BY a.{col}"),
            ),
            (
                &by_window,
                format!("SELECT a.id, row_number() OVER (ORDER BY a.{col}) {JOINED}"),
            ),
            (
                &by_partition,
                format!("SELECT a.id, row_number() OVER (PARTITION BY a.{col}) {JOINED}"),
            ),
        ] {
            let expected = outcome(&core, control);
            let got = outcome(&core, &sql);
            if let Err((_, message)) = &got {
                assert_no_internal_name(&sql, message);
                rejected += 1;
            }
            if expected != got {
                failures.push(format!("{sql}: {got:?} != {expected:?}"));
            }
            // `Describe(Statement)` も同じ SQLSTATE を返す。
            let described = describe_statement(&core, &sql).map(|_| ()).map_err(|e| e.1);
            let expected = expected.map_err(|e| e.0);
            if described != expected {
                failures.push(format!("describe {sql}: {described:?} != {expected:?}"));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    assert!(rejected > 0);
}

// tracked: #4533
/// 展開した列（`unnest`）を並べ替えキーにできない型も、利用者に見える出力名で拒否する。
#[test]
fn unusable_expanded_element_keys_report_the_output_name() {
    let (core, _g) = open_typed();
    for (sql, name) in [
        ("SELECT unnest(ba) FROM p ORDER BY 1", "unnest"),
        ("SELECT unnest(ba) FROM p ORDER BY unnest", "unnest"),
        ("SELECT unnest(ba) AS z FROM p ORDER BY z", "z"),
    ] {
        let (code, message) = outcome(&core, sql).expect_err(sql);
        assert_no_internal_name(sql, &message);
        assert_eq!(code, "22000", "{sql}: {message}");
        assert!(
            message.ends_with(&format!("unsupported ORDER BY column type: {name}")),
            "{sql}: {message}"
        );
    }
}

// intentional: docs/design/system-catalog-tenant-boundary.md
// tracked: #4533
/// 内部の列名は、拒否のどの経路（重複排除・集約・名前付き窓・`EXPLAIN`）の応答にも現れない。
#[test]
fn internal_column_names_never_reach_any_response() {
    let (core, _g) = open_typed();
    const JOINED: &str = "FROM p a JOIN p c ON a.id = c.id";
    for sql in [
        "SELECT DISTINCT unnest(ta) FROM p".to_string(),
        "SELECT DISTINCT ON (id) id, unnest(ta) FROM p".to_string(),
        "SELECT unnest(ta) FROM p GROUP BY id".to_string(),
        "SELECT unnest(ta) FROM p ORDER BY nope".to_string(),
        "SELECT unnest(ta) FROM p ORDER BY 9".to_string(),
        "SELECT v, unnest(ta) FROM p".to_string(),
        "EXPLAIN SELECT unnest(ta) FROM p ORDER BY ta".to_string(),
        format!("SELECT DISTINCT a.id, row_number() OVER (ORDER BY a.ta) {JOINED}"),
        format!("SELECT a.id, row_number() OVER (ORDER BY a.nope) {JOINED}"),
        format!("EXPLAIN SELECT a.id, row_number() OVER (ORDER BY a.ta) {JOINED}"),
        format!("EXPLAIN SELECT a.id, row_number() OVER (ORDER BY a.id) {JOINED}"),
        format!("EXPLAIN (VERBOSE) SELECT a.id, row_number() OVER (ORDER BY a.d) {JOINED}"),
        format!("SELECT a.id, row_number() OVER (ORDER BY a.id) AS n {JOINED} ORDER BY nope"),
        "SELECT * FROM (SELECT unnest(ta) FROM p) t".to_string(),
        "SELECT * FROM (SELECT unnest(ta) FROM p) t ORDER BY nope".to_string(),
        "SELECT a.id FROM p a JOIN (SELECT id, unnest(ta) FROM p) t ON a.id = t.id".to_string(),
        "SELECT * FROM p a JOIN (SELECT id, unnest(ta), unnest(ta) FROM p) t ON a.id = t.id"
            .to_string(),
        "SELECT t.nope FROM p a JOIN (SELECT id, unnest(ta) FROM p) t ON a.id = t.id".to_string(),
    ] {
        match run(&core, "alice", &sql) {
            Ok(SqlOutcome::Query(r)) => assert_no_internal_name(&sql, &format!("{r:?}")),
            Ok(other) => assert_no_internal_name(&sql, &format!("{other:?}")),
            Err(e) => {
                eprintln!("{sql}: {} {e}", e.wire_code());
                assert_no_internal_name(&sql, &e.to_string());
            }
        }
    }
}

/// 素の走査が並べ替えられる型は、展開・窓の形でも同じ順で並べ替える。
#[test]
fn sortable_types_order_like_a_plain_scan() {
    let (core, _g) = open_typed();
    // 2 行目は 1 行目と逆順になる値にする（`p` の行 id 2）。
    exec(
        &core,
        "alice",
        "INSERT INTO p VALUES (2, '{9}', 'sad', '00000000-0000-0000-0000-000000000000', \
         '2025-01-01', '2025-01-01 00:00:00', '01:00:00', '2025-01-01 00:00:00+00', 0.50, \
         '\\x00', false, 'a', 'a', 'a', '1 hour', 1, 0.5, 0.5, '{\"a\":0}', '{\"a\":0}', \
         '000', '{sad}', '{00000000-0000-0000-0000-000000000000}', '[0,1]', NULL, NULL)",
    );
    const JOINED: &str = "FROM p a JOIN p c ON a.id = c.id";
    for col in [
        "e", "u", "d", "ts", "tm", "tz", "n", "bo", "t", "vc", "bp", "iv", "bg", "rl", "dp", "jb",
    ] {
        for direction in ["", " DESC", " DESC NULLS LAST"] {
            let ids = |sql: String| -> Vec<Cell> {
                rows(&core, "alice", &sql)
                    .into_iter()
                    .filter_map(|r| r.into_iter().next())
                    .collect()
            };
            let mut plain = ids(format!("SELECT id FROM p ORDER BY {col}{direction}"));
            assert_eq!(plain.len(), 2);
            // `jsonb` は窓つきの文では素の走査でも並べ替えられない（上の拒否の試験が固定する）。
            if col != "jb" {
                let joined = ids(format!(
                    "SELECT a.id, row_number() OVER (ORDER BY a.id) {JOINED} \
                     ORDER BY a.{col}{direction}"
                ));
                assert_eq!(joined, plain, "{col}{direction}");
            }
            // 1 行目は要素 2 個、2 行目は 1 個。
            let expanded = ids(format!(
                "SELECT id, unnest(ta) FROM p ORDER BY {col}{direction}"
            ));
            plain = plain
                .into_iter()
                .flat_map(|c| {
                    let n = if c == i(1) { 2 } else { 1 };
                    std::iter::repeat_n(c, n)
                })
                .collect();
            assert_eq!(expanded, plain, "{col}{direction}");
        }
    }
}

#[test]
fn expanded_jsonb_elements_order_by_value() {
    let (core, _g) = open();
    exec(
        &core,
        "alice",
        "CREATE TABLE ja (id int PRIMARY KEY, v jsonb[])",
    );
    exec(
        &core,
        "alice",
        r#"INSERT INTO ja VALUES (1, '{"{\"a\":3}","{\"a\":1}","{\"a\":2}"}')"#,
    );
    let got = rows(&core, "alice", "SELECT unnest(v) FROM ja ORDER BY 1 DESC");
    let got: Vec<String> = got.iter().map(|r| format!("{r:?}")).collect();
    assert_eq!(got.len(), 3, "{got:?}");
    for (row, digit) in got.iter().zip(['3', '2', '1']) {
        assert!(row.contains(digit), "{got:?}");
    }
}

// ---- 列参照の無い順位付け・向き指定の検証 -----------------------------------

#[test]
fn ranking_over_a_join_without_any_column_reference_counts_visible_rows() {
    let (core, _g) = open();
    // 暗黙の `id` を持たない表（隠し列は宣言した列から選ぶ）。
    exec(&core, "alice", "CREATE TABLE nk (a int, b text)");
    exec(&core, "alice", "INSERT INTO nk VALUES (1, 'x')");
    let cases = [
        (
            "SELECT row_number() OVER () FROM s JOIN g ON s.id = g.id",
            vec![vec![n(1)], vec![n(2)], vec![n(3)], vec![n(4)]],
        ),
        (
            "SELECT rank() OVER (), dense_rank() OVER () AS d FROM s JOIN g ON s.id = g.id LIMIT 2",
            vec![vec![n(1), n(1)], vec![n(1), n(1)]],
        ),
        (
            "SELECT row_number() OVER () FROM g AS x CROSS JOIN g AS y LIMIT 3 OFFSET 14",
            vec![vec![n(15)], vec![n(16)]],
        ),
        (
            "SELECT row_number() OVER () FROM nk, g WHERE nk.a = g.gid",
            vec![vec![n(1)]],
        ),
        (
            "SELECT row_number() OVER () FROM nk AS t LEFT JOIN g ON t.a = g.gid",
            vec![vec![n(1)]],
        ),
    ];
    for (sql, expected) in &cases {
        assert_eq!(&rows(&core, "alice", sql), expected, "{sql}");
    }
    assert_eq!(
        names(&core, "alice", cases[1].0),
        ["rank", "d"],
        "隠し列は結果に出ない"
    );
    add_other_tenants(&core);
    for (sql, expected) in &cases {
        assert_eq!(&rows(&core, "alice", sql), expected, "{sql}");
    }
}

/// 隠し列は権限の判定を変えない（表の `SELECT` があれば通り、無ければ `42501`）。
#[test]
fn ranking_without_column_references_keeps_the_table_privilege_rule() {
    let path = unique_db_path("sql4533-rank-acl");
    let _g = CleanupGuard(path.clone());
    let core = EngineCore::from_storage(
        Storage::open(&path).expect("open storage"),
        Box::new(CpuScalarProvider),
    );
    let mut ddl = ddl_session();
    for q in [
        "CREATE ROLE ra",
        "CREATE ROLE rb",
        "CREATE TABLE s (id int PRIMARY KEY, v int)",
        "CREATE TABLE u (id int PRIMARY KEY, v int)",
        "INSERT INTO s VALUES (1, 1)",
        "INSERT INTO u VALUES (1, 1)",
    ] {
        auto(&core, "alice", &mut ddl, q);
    }
    for q in ["GRANT SELECT ON s TO rb", "GRANT SELECT (v) ON u TO rb"] {
        auto(&core, "alice", &mut owner_session(), q);
    }
    let run_as_rb = |sql: &str| {
        core.execute_sql_in_session(&ctx("alice"), &mut acl_session(), sql)
            .map(|_| ())
            .map_err(|e| e.wire_code())
    };
    let granted = "SELECT row_number() OVER () FROM s AS a JOIN s AS b ON a.v = b.v";
    assert_eq!(run_as_rb(granted), Ok(()));
    // 列単位の付与だけでは通さない（PostgreSQL より厳しい）。
    // tracked: #4533
    let column_only = "SELECT row_number() OVER () FROM u AS a JOIN u AS b ON a.v = b.v";
    assert_eq!(run_as_rb(column_only), Err("42501"));
}

// tracked: #4533
/// 窓の定義に向き指定以外が続く形は、JOIN の上の窓を受理する前と同じ拒否のままにする。
#[test]
fn join_window_specs_beyond_direction_stay_rejected() {
    let (core, _g) = open();
    let mut failures = Vec::new();
    for spec in [
        "ORDER BY g.gid ROWS UNBOUNDED PRECEDING",
        "ORDER BY g.gid RANGE BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW",
        "ORDER BY g.gid DESC ROWS BETWEEN 1 PRECEDING AND CURRENT ROW",
        "ORDER BY g.gid + 1",
        "ORDER BY g.gid ASC DESC",
        "ORDER BY g.gid NULLS",
        "ORDER BY g.label COLLATE \"C\"",
        "ORDER BY g.gid foo",
        "ORDER BY g.gid, s.id foo",
        "PARTITION BY s.id ROWS UNBOUNDED PRECEDING",
        "PARTITION BY s.id + 1 ORDER BY g.gid",
        "PARTITION BY s.id foo",
        "ROWS UNBOUNDED PRECEDING",
    ] {
        let sql = format!("SELECT s.id, row_number() OVER ({spec}) FROM s JOIN g ON s.id = g.id");
        match outcome(&core, &sql) {
            Ok(()) => failures.push(format!("{spec}: accepted")),
            Err((code, message)) => {
                assert_no_internal_name(&sql, &message);
                if code != "42601" {
                    failures.push(format!("{spec}: {code} {message}"));
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

// ---- 派生表の本文に置いた呼び出し形 ------------------------------------------

/// 単独の派生表と、JOIN の入力にする派生表の代表形（いずれも棚卸しの原文を利用者の表へ置き換えたもの）。
const DERIVED_FORMS: [&str; 6] = [
    "SELECT * FROM (SELECT id, unnest(arr) AS v, generate_subscripts(arr, 1) AS o FROM s) t \
     ORDER BY id, o",
    "SELECT g.label, t.v, t.o FROM g LEFT JOIN (SELECT id, unnest(arr) AS v, \
     generate_subscripts(arr, 1) AS o FROM s) t ON g.id = t.id ORDER BY g.gid, t.o",
    "SELECT s.name, con.label, con.v FROM s JOIN (SELECT s.id, g.label, unnest(s.arr) AS v, \
     generate_subscripts(s.arr, 1) AS o FROM s JOIN g ON s.id = g.id) con ON s.id = con.id \
     ORDER BY s.id, con.label, con.o",
    "SELECT * FROM (SELECT s.id, g.label, row_number() OVER (PARTITION BY s.name ORDER BY g.gid) \
     AS attnum FROM s JOIN g ON s.id = g.id) c WHERE c.attnum = 1 ORDER BY id",
    "SELECT attr.gid, attr.label, array_agg(CAST(attr.v AS TEXT) ORDER BY attr.o) AS cols, \
     min(attr.v) AS low FROM (SELECT g.gid, g.label, con.v, con.o FROM g JOIN (SELECT id, \
     unnest(arr) AS v, generate_subscripts(arr, 1) AS o FROM s) con ON g.id = con.id) AS attr \
     GROUP BY attr.gid, attr.label ORDER BY attr.gid, attr.label",
    "SELECT g.label, x.key, x.option, x.arridx FROM g LEFT JOIN (SELECT * FROM s, \
     unnest(s.arr, s.tags) WITH ORDINALITY k(key, option, arridx)) x ON g.id = x.id \
     ORDER BY g.gid, x.arridx",
];

#[test]
fn derived_table_with_select_list_srfs_is_read_like_a_table() {
    let (core, _g) = open();
    let sql = DERIVED_FORMS[0];
    assert_eq!(names(&core, "alice", sql), ["id", "v", "o"]);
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
    assert_eq!(
        rows(
            &core,
            "alice",
            "SELECT t.id, t.v FROM (SELECT id, unnest(arr) AS v FROM s WHERE id > 1) t \
             WHERE t.v > 7 ORDER BY t.id, t.v"
        ),
        vec![vec![i(4), i(9)]]
    );
    assert_eq!(
        rows(
            &core,
            "alice",
            "SELECT count(*) FROM (SELECT unnest(arr) FROM s) t"
        ),
        vec![vec![n(6)]]
    );
    let sql = "SELECT * FROM (SELECT unnest(arr), id FROM s) t(x, y) ORDER BY y, x LIMIT 2";
    assert_eq!(names(&core, "alice", sql), ["x", "y"]);
    assert_eq!(
        rows(&core, "alice", sql),
        vec![vec![i(10), i(1)], vec![i(20), i(1)]]
    );
    // 同じ関数名の 2 列は名前で引けない。
    // intentional: docs/design/system-catalog-tenant-boundary.md
    assert_eq!(
        code(
            &core,
            "alice",
            "SELECT unnest FROM (SELECT unnest(arr), unnest(tags) FROM s) t"
        ),
        "42702"
    );
    // 本文が結合でも同じ。
    assert_eq!(
        rows(
            &core,
            "alice",
            "SELECT * FROM (SELECT g.label, unnest(s.arr) AS v FROM s JOIN g ON s.id = g.id) t \
             WHERE t.label = 'uno' ORDER BY v"
        ),
        vec![
            vec![t("uno"), i(10)],
            vec![t("uno"), i(20)],
            vec![t("uno"), i(30)]
        ]
    );
}

#[test]
fn derived_table_with_select_list_srfs_is_a_join_input() {
    let (core, _g) = open();
    let got = rows(&core, "alice", DERIVED_FORMS[1]);
    // `two` の相手は空配列だけなので NULL 補完になる。
    assert_eq!(got.len(), 10);
    assert_eq!(got.first(), Some(&vec![t("one"), i(10), i(1)]));
    assert_eq!(got.last(), Some(&vec![t("two"), N, N]));

    let got = rows(&core, "alice", DERIVED_FORMS[2]);
    assert_eq!(got.len(), 9);
    assert_eq!(got.first(), Some(&vec![t("a"), t("one"), i(10)]));

    // 同じ文で 2 個の派生表。
    let got = rows(
        &core,
        "alice",
        "SELECT a.id, a.v, b.tag FROM (SELECT id, unnest(arr) AS v, generate_subscripts(arr, 1) AS o \
         FROM s) a JOIN (SELECT id, unnest(tags) AS tag, generate_subscripts(tags, 1) AS o FROM s) b \
         ON a.id = b.id AND a.o = b.o ORDER BY a.id, a.o",
    );
    assert_eq!(
        got,
        vec![
            vec![i(1), i(10), t("x")],
            vec![i(1), i(20), t("y")],
            vec![i(4), i(7), N],
            vec![i(4), N, t("q r")],
        ]
    );
}

#[test]
fn derived_table_with_a_join_window_can_be_filtered_and_sorted() {
    let (core, _g) = open();
    let sql = DERIVED_FORMS[3];
    assert_eq!(names(&core, "alice", sql), ["id", "label", "attnum"]);
    assert_eq!(
        rows(&core, "alice", sql),
        vec![
            vec![i(1), t("one"), n(1)],
            vec![i(2), t("two"), n(1)],
            vec![i(4), t("four"), n(1)],
        ]
    );
}

// PostgreSQL は CTE を読んで受理するが、本実装は実表へ解決し直さず拒否する。
// tracked: #4533
#[test]
fn derived_call_forms_never_read_a_table_hidden_by_a_cte() {
    let (core, _g) = open();
    for sql in [
        "WITH s AS (SELECT id, arr FROM s) SELECT * FROM (SELECT unnest(arr) FROM s) t",
        "WITH S AS (SELECT gid, id FROM g) SELECT * FROM (SELECT unnest(arr) FROM s) t",
        "WITH g AS (SELECT gid, id FROM g) SELECT * FROM \
         (SELECT s.id, row_number() OVER (ORDER BY g.gid) FROM s JOIN g ON s.id = g.id) c",
    ] {
        assert_eq!(code(&core, "alice", sql), "0A000", "{sql}");
    }
}

// 受理しない形は内部エラーにならず、書き込みも起きない（PostgreSQL は受理する）。
// tracked: #4533
#[test]
fn derived_call_forms_stay_rejected_in_unsupported_positions() {
    let (core, _g) = open();
    let srf = "(SELECT id, unnest(arr) AS v FROM s) t";
    let window = "(SELECT s.id, row_number() OVER (ORDER BY g.gid) AS n \
                  FROM s JOIN g ON s.id = g.id) t";
    let mut statements = vec![
        format!("SELECT g.gid FROM g JOIN {window} ON g.id = t.id"),
        format!("EXPLAIN SELECT * FROM {srf}"),
        format!("EXPLAIN SELECT g.gid FROM g JOIN {srf} ON g.id = t.id"),
        format!("CREATE VIEW v AS SELECT * FROM {srf}"),
        format!("CREATE TABLE copy_s AS SELECT * FROM {srf}"),
        format!("SELECT id FROM g WHERE id IN (SELECT id FROM {srf})"),
        format!("INSERT INTO g (gid, id) SELECT v, id FROM {srf}"),
        "WITH w AS (SELECT id, unnest(arr) FROM s) SELECT * FROM w".to_string(),
        "SELECT * FROM (SELECT * FROM (SELECT unnest(arr) FROM s) a) b".to_string(),
        "SELECT g.gid FROM g JOIN (SELECT id, unnest(arr) AS v FROM s ORDER BY v) t \
         ON g.id = t.id"
            .to_string(),
        "SELECT g.gid FROM g JOIN (SELECT id, unnest(arr) AS v FROM s LIMIT 2) t ON g.id = t.id"
            .to_string(),
        format!("CREATE TABLE copy_s AS SELECT g.gid FROM g JOIN {srf} ON g.id = t.id"),
        format!("INSERT INTO g (gid, id) SELECT t.v, g.id FROM g JOIN {srf} ON g.id = t.id"),
    ];
    for sql in statements.drain(..) {
        let mut session = SessionState::default();
        session.allow_ddl();
        let err = core
            .execute_sql_in_session(&ctx("alice"), &mut session, &sql)
            .expect_err(&sql);
        assert_ne!(err.wire_code(), "XX000", "{sql}: {err}");
        assert!(!err.to_string().contains('\u{1}'), "{sql}: {err}");
    }
    assert_eq!(code(&core, "alice", "SELECT * FROM copy_s"), "42P01");
    assert_eq!(code(&core, "alice", "SELECT * FROM v"), "42P01");
    assert_eq!(rows(&core, "alice", "SELECT gid FROM g").len(), 4);
}

// 派生表の呼び出し形を置けない位置の SQLSTATE（PostgreSQL は受理する）。
// tracked: #4533
#[test]
fn derived_call_forms_report_fixed_codes_in_unsupported_positions() {
    let (core, _g) = open();
    let srf = "(SELECT id, unnest(arr) AS v, tags FROM s) t";
    let window = "(SELECT s.id, s.tags, row_number() OVER (ORDER BY g.gid) AS n \
                  FROM s JOIN g ON s.id = g.id) t";
    let mut cases = vec![
        (
            "SELECT * FROM (SELECT unnest(arr) FROM (SELECT arr FROM s) a) b".to_string(),
            "42601",
        ),
        (
            "SELECT * FROM (SELECT a.id, row_number() OVER (ORDER BY g.gid) \
             FROM (SELECT id FROM s) a JOIN g ON a.id = g.id) b"
                .to_string(),
            "42601",
        ),
        (
            "SELECT g.gid FROM g, LATERAL (SELECT unnest(arr) AS v FROM s \
             WHERE s.id = g.id) t"
                .to_string(),
            "42601",
        ),
        (
            "SELECT g.gid FROM g, LATERAL (SELECT s.id, row_number() OVER (ORDER BY g2.gid) \
             FROM s JOIN g g2 ON s.id = g2.id) t"
                .to_string(),
            "42601",
        ),
    ];
    for derived in [srf, window] {
        cases.extend([
            (
                format!("SELECT id FROM {derived} UNION SELECT id FROM g"),
                "42601",
            ),
            (
                format!("SELECT gid FROM g WHERE EXISTS (SELECT id FROM {derived})"),
                "42601",
            ),
            (
                format!("SELECT k.a FROM {derived}, unnest(t.tags) AS k(a)"),
                "0A000",
            ),
            (
                format!("SELECT * FROM (SELECT * FROM {derived}) b"),
                "0A000",
            ),
        ]);
    }
    for (sql, expected) in cases {
        assert_eq!(code(&core, "alice", &sql), expected, "{sql}");
    }
}

#[test]
fn derived_join_input_counts_one_slot_evaluation_for_scan_and_join_bodies() {
    let (core, _g) = open();
    // 派生表の JOIN 入力（走査の本文と結合の本文）。
    for sql in [DERIVED_FORMS[1], DERIVED_FORMS[2]] {
        let before = core.materialized_cte_eval_stats().evaluations;
        rows(&core, "alice", sql);
        let after = core.materialized_cte_eval_stats().evaluations;
        assert_eq!(after - before, 1, "{sql}");
    }
}

#[test]
fn derived_call_forms_ignore_invisible_rows_and_enforce_the_row_cap() {
    let (core, _g) = open();
    let before: Vec<_> = DERIVED_FORMS
        .iter()
        .map(|q| rows(&core, "alice", q))
        .collect();
    add_other_tenants(&core);
    for (sql, expected) in DERIVED_FORMS.iter().zip(before) {
        assert_eq!(rows(&core, "alice", sql), expected, "{sql}");
    }

    let (core, _g) = open_with(|c| c.with_result_limits(ResultLimits::new(5)));
    // alice の展開後の行数は 6。外側の `LIMIT` に依らない。
    for sql in [
        "SELECT * FROM (SELECT unnest(arr) FROM s) t LIMIT 1",
        "SELECT g.gid FROM g JOIN (SELECT id, unnest(arr) AS v FROM s) t ON g.id = t.id LIMIT 1",
    ] {
        assert_eq!(code(&core, "alice", sql), "54000", "{sql}");
    }
}

// DDL を積んだ Tx で受理しない形を併せて固定する（PostgreSQL は受理する）。
// tracked: #4533
#[test]
fn derived_call_forms_work_in_explicit_and_ddl_transactions() {
    let (core, _g) = open();
    for ddl in [false, true] {
        let mut session = SessionState::default();
        session.allow_ddl();
        let mut txn = core.new_session_transaction();
        let mut step = |sql: &str| {
            core.execute_sql_in_txn(&ctx("alice"), &mut session, &mut txn, sql)
                .unwrap_or_else(|e| panic!("{sql}: {e}"))
        };
        step("BEGIN");
        if ddl {
            step("CREATE TABLE fresh (id int PRIMARY KEY, arr int[])");
            step("INSERT INTO fresh VALUES (1, '{5,6}')");
            step("ALTER TABLE g ADD COLUMN extra int[]");
            for sql in [
                "SELECT * FROM (SELECT id, unnest(arr) AS v FROM fresh) t ORDER BY v",
                "SELECT g.gid FROM g JOIN (SELECT id, unnest(arr) AS v FROM fresh) t ON g.id = t.id",
                "SELECT * FROM (SELECT gid, unnest(extra) AS v FROM g) t",
            ] {
                step(sql);
            }
        }
        for sql in DERIVED_FORMS[..4].iter().chain(&DERIVED_FORMS[5..]) {
            step(sql);
        }
        step("SELECT array_agg(v ORDER BY v) FROM (SELECT unnest(arr) AS v FROM s) t");
        // 本文が結合の派生表を外側が読む文は、DDL を積んだ Tx では受理しない。
        // tracked: #4533
        if ddl {
            for sql in [
                DERIVED_FORMS[4],
                "SELECT * FROM (SELECT g.gid FROM g JOIN s ON s.id = g.id) x",
            ] {
                let err = core
                    .execute_sql_in_txn(&ctx("alice"), &mut session, &mut txn, sql)
                    .expect_err(sql);
                assert_eq!(err.wire_code(), "0A000", "{sql}");
                core.execute_sql_in_txn(&ctx("alice"), &mut session, &mut txn, "ROLLBACK")
                    .expect("rollback");
                core.execute_sql_in_txn(&ctx("alice"), &mut session, &mut txn, "BEGIN")
                    .expect("begin");
                core.execute_sql_in_txn(
                    &ctx("alice"),
                    &mut session,
                    &mut txn,
                    "ALTER TABLE g ADD COLUMN extra int[]",
                )
                .expect("ddl");
            }
        } else {
            step(DERIVED_FORMS[4]);
        }
        core.execute_sql_in_txn(&ctx("alice"), &mut session, &mut txn, "ROLLBACK")
            .expect("rollback");
    }
}

// intentional: docs/design/system-catalog-tenant-boundary.md
#[test]
fn derived_call_forms_reject_a_same_name_user_function() {
    let (core, _g) = open();
    let mut session = SessionState::default();
    session.allow_ddl();
    core.execute_sql_in_session(
        &ctx("alice"),
        &mut session,
        "CREATE FUNCTION unnest(x) AS x",
    )
    .expect("function");
    // intentional: docs/design/system-catalog-tenant-boundary.md
    for sql in [DERIVED_FORMS[0], DERIVED_FORMS[1]] {
        let err = core
            .execute_sql_in_session(&ctx("alice"), &mut session, sql)
            .expect_err(sql);
        assert_eq!(err.wire_code(), "0A000", "{sql}");
    }
}

#[test]
fn derived_call_forms_can_be_described_inside_ddl_transactions() {
    let (core, _g) = open();
    for ddl in [
        None,
        Some("CREATE TABLE fresh (id int PRIMARY KEY, arr int[])"),
    ] {
        let mut session = ddl_session();
        let mut txn = core.new_session_transaction();
        let table = if ddl.is_some() { "fresh" } else { "s" };
        for sql in ["BEGIN"].into_iter().chain(ddl) {
            core.execute_sql_in_txn(&ctx("alice"), &mut session, &mut txn, sql)
                .unwrap_or_else(|e| panic!("{sql}: {e}"));
        }
        for sql in [
            format!("SELECT * FROM (SELECT id, unnest(arr) AS v FROM {table}) t"),
            format!(
                "SELECT g.gid, t.v FROM g JOIN (SELECT id, unnest(arr) AS v FROM {table}) t \
                 ON g.id = t.id"
            ),
        ] {
            let prepared = core
                .parse_sql_prepared_with_declared_in_txn(&session, &txn, &sql, &[])
                .unwrap_or_else(|e| panic!("{sql}: {e}"));
            let columns = core
                .describe_prepared_in_txn(&session, &txn, &prepared)
                .unwrap_or_else(|e| panic!("{sql}: {e}"));
            assert_eq!(columns.map(|c| c.len()), Some(2), "{sql}");
        }
    }
}

// 受理しない位置・形（PostgreSQL は受理する）。
// tracked: #4533
#[test]
fn derived_call_forms_stay_rejected_in_cursors_and_over_catalogs() {
    let (core, _g) = open();
    for (sql, expected) in [
        (
            "SELECT * FROM (SELECT unnest(indkey) FROM pg_catalog.pg_index) t",
            "0A000",
        ),
        (
            "SELECT g.gid FROM g JOIN (SELECT indexrelid AS id, unnest(indkey) AS k \
             FROM pg_catalog.pg_index) t ON g.id = t.id",
            "42601",
        ),
        // 同じ名前の 2 列を持つ派生表は JOIN の入力にできない。
        (
            "SELECT g.gid FROM g JOIN (SELECT id, unnest(arr), unnest(tags) FROM s) t \
             ON g.id = t.id",
            "0A000",
        ),
        // 棚卸しの原文が併せ持つ形で、派生表を含む文ではまだ受理しないもの。
        (
            "SELECT * FROM (SELECT id, unnest(arr) AS v FROM s WHERE id = $1) t",
            "42601",
        ),
        (
            "SELECT t.id, array_agg(t.v ORDER BY t.v) FROM g JOIN \
             (SELECT id, unnest(arr) AS v FROM s) t ON g.id = t.id GROUP BY t.id",
            "0A000",
        ),
    ] {
        assert_eq!(code(&core, "alice", sql), expected, "{sql}");
    }
    // 集合返却関数の派生表を入力にする JOIN は、列参照と `WHERE` だけの形なら派生表に包める（Issue #4532）。
    let wrapped = "SELECT * FROM (SELECT g.gid, t.v FROM g \
                   JOIN (SELECT id, unnest(arr) AS v FROM s) t ON g.id = t.id) x";
    let expected: Vec<Vec<Cell>> = [
        (1, Some(10)),
        (1, Some(20)),
        (1, Some(30)),
        (2, Some(10)),
        (2, Some(20)),
        (2, Some(30)),
        (3, Some(7)),
        (3, None),
        (3, Some(9)),
    ]
    .iter()
    .map(|(g, v)| vec![i(*g), v.map_or(N, i)])
    .collect();
    assert_eq!(rows(&core, "alice", wrapped), expected);
    for sql in [
        "SELECT * FROM (SELECT id, unnest(arr) AS v FROM s) t",
        "SELECT g.gid FROM g JOIN (SELECT id, unnest(arr) AS v FROM s) t ON g.id = t.id",
    ] {
        let mut session = SessionState::default();
        let mut txn = core.new_session_transaction();
        core.execute_sql_in_txn(&ctx("alice"), &mut session, &mut txn, "BEGIN")
            .expect("begin");
        let declare = format!("DECLARE c CURSOR FOR {sql}");
        let err = core
            .execute_sql_in_txn(&ctx("alice"), &mut session, &mut txn, &declare)
            .expect_err(&declare);
        assert_ne!(err.wire_code(), "XX000", "{declare}: {err}");
        assert!(!err.to_string().contains('\u{1}'), "{declare}: {err}");
    }
}

/// JOIN の入力の内側の走査は、展開で行が減っても結果行数の上限を超えたら `54000`（黙って切り詰めない）。
#[test]
fn derived_join_input_never_truncates_the_inner_scan() {
    let (core, _g) = open_with(|c| c.with_result_limits(ResultLimits::new(3)));
    // 内側は 4 行、展開できるのは 2 行だけ。
    let sql =
        "SELECT g.gid FROM g JOIN (SELECT id, unnest(m) AS v FROM s WHERE id = 4 OR id < 4) t \
               ON g.id = t.id LIMIT 1";
    assert_eq!(code(&core, "alice", sql), "54000");
}

// ---- 派生表の外側の集計 ----------------------------------------------------

fn int_array(values: &[Option<i32>]) -> Cell {
    Cell::Array(engine::row_codec::ArrayValue::Integer(values.to_vec()))
}

fn text_array(values: &[Option<&str>]) -> Cell {
    Cell::Array(engine::row_codec::ArrayValue::Text(
        values.iter().map(|v| v.map(str::to_string)).collect(),
    ))
}

#[test]
fn derived_outer_aggregates_the_catalog_constraint_shape() {
    let (core, _g) = open();
    let sql = DERIVED_FORMS[4];
    assert_eq!(names(&core, "alice", sql), ["gid", "label", "cols", "low"]);
    assert_eq!(
        rows(&core, "alice", sql),
        vec![
            vec![
                i(1),
                t("one"),
                text_array(&[Some("10"), Some("20"), Some("30")]),
                i(10)
            ],
            vec![
                i(2),
                t("uno"),
                text_array(&[Some("10"), Some("20"), Some("30")]),
                i(10)
            ],
            vec![
                i(3),
                t("four"),
                text_array(&[Some("7"), None, Some("9")]),
                i(7)
            ],
        ]
    );
}

#[test]
fn derived_outer_array_agg_orders_and_keeps_nulls() {
    let (core, _g) = open();
    // 索引の形（`array_agg` を複数・`min`）。
    let body = "(SELECT id, unnest(arr) AS v, generate_subscripts(arr, 1) AS o FROM s) t";
    assert_eq!(
        rows(
            &core,
            "alice",
            &format!(
                "SELECT t.id, min(t.o), array_agg(t.v ORDER BY t.o), \
                 array_agg(t.o ORDER BY t.o DESC) FROM {body} GROUP BY t.id ORDER BY t.id"
            )
        ),
        vec![
            vec![
                i(1),
                i(1),
                int_array(&[Some(10), Some(20), Some(30)]),
                int_array(&[Some(3), Some(2), Some(1)])
            ],
            vec![
                i(4),
                i(1),
                int_array(&[Some(7), None, Some(9)]),
                int_array(&[Some(3), Some(2), Some(1)])
            ],
        ]
    );
    // `GROUP BY` なし・`NULLS` 指定・`::text`。同順位は入力順を保つ。
    assert_eq!(
        rows(
            &core,
            "alice",
            &format!(
                "SELECT array_agg(t.v ORDER BY t.v DESC NULLS LAST), \
                 array_agg(t.v::text ORDER BY t.o) FROM {body}"
            )
        ),
        vec![vec![
            int_array(&[Some(30), Some(20), Some(10), Some(9), Some(7), None]),
            text_array(&[
                Some("10"),
                Some("7"),
                Some("20"),
                None,
                Some("30"),
                Some("9")
            ]),
        ]]
    );
    // 0 行は NULL。単一表の `LIMIT` 本文。
    assert_eq!(
        rows(
            &core,
            "alice",
            "SELECT array_agg(v) FROM (SELECT unnest(arr) AS v FROM s WHERE id > 100) t"
        ),
        vec![vec![N]]
    );
    assert_eq!(
        rows(
            &core,
            "alice",
            "SELECT array_agg(name ORDER BY id) FROM (SELECT id, name FROM s ORDER BY id LIMIT 2) t"
        ),
        vec![vec![text_array(&[Some("a"), Some("b")])]]
    );
}

#[test]
fn derived_outer_accepts_boolean_aggregates() {
    let (core, _g) = open();
    exec(
        &core,
        "alice",
        "CREATE TABLE b (id int PRIMARY KEY, ok bool)",
    );
    exec(
        &core,
        "alice",
        "INSERT INTO b VALUES (1, true), (2, false), (4, NULL)",
    );
    assert_eq!(
        rows(
            &core,
            "alice",
            "SELECT bool_and(t.ok), bool_or(t.ok), every(t.ok) FROM \
             (SELECT b.ok, s.name FROM b JOIN s ON b.id = s.id) t"
        ),
        vec![vec![Cell::Bool(false), Cell::Bool(true), Cell::Bool(false)]]
    );
}

// `DISTINCT`・`FILTER`・式・ほかの集計と、派生表でない外側は受理しない（PostgreSQL は受理する）。
// tracked: #4533
#[test]
fn derived_outer_keeps_other_aggregate_forms_rejected() {
    let (core, _g) = open();
    let body = "(SELECT id, unnest(arr) AS v, generate_subscripts(arr, 1) AS o FROM s) t";
    for item in [
        "array_agg(DISTINCT v)",
        "array_agg(v) FILTER (WHERE v > 1)",
        "array_agg(v + 1)",
        "array_agg(CAST(v AS bigint))",
        "array_agg(CAST(v + 1 AS text))",
        "array_agg(v ORDER BY v + 1)",
        "bool_and(v > 1)",
        "string_agg(CAST(v AS text), ',')",
        "json_agg(v)",
        "jsonb_agg(v)",
        "variance(v)",
    ] {
        let sql = format!("SELECT {item} FROM {body}");
        let (code, message) = outcome(&core, &sql).expect_err(&sql);
        assert_eq!(code, "42601", "{sql}: {message}");
        assert!(
            !message.contains('\u{1}') && !message.contains("?derived"),
            "{sql}: {message}"
        );
    }
    exec(
        &core,
        "alice",
        "CREATE TABLE vt (id int PRIMARY KEY, emb vector(2))",
    );
    for (sql, expected) in [
        (format!("SELECT array_agg(nope) FROM {body}"), "42703"),
        (
            format!("SELECT array_agg(v ORDER BY nope) FROM {body}"),
            "42703",
        ),
        (format!("SELECT bool_and(v) FROM {body}"), "42883"),
        // 本文の配列列は外側の集計の引数にできない。
        (
            "SELECT array_agg(a) FROM (SELECT arr AS a, unnest(arr) FROM s) t".to_string(),
            "42703",
        ),
        // 内側の `ORDER BY` のキーと `VECTOR` 列も同じ。
        (
            "SELECT array_agg(id ORDER BY arr) FROM (SELECT id, arr FROM s ORDER BY id) t"
                .to_string(),
            "42703",
        ),
        (
            "SELECT array_agg(emb) FROM (SELECT emb FROM vt ORDER BY id) t".to_string(),
            "42703",
        ),
        // 素の `SELECT` の本文はインライン展開するため、ビュー越しの規則で拒否する。
        (
            "SELECT array_agg(arr) FROM (SELECT arr FROM s) t".to_string(),
            "0A000",
        ),
        // 利用者の `WITH` の外側は派生表ではない。
        (
            "WITH w AS (SELECT id FROM s ORDER BY id LIMIT 3) SELECT array_agg(id) FROM w"
                .to_string(),
            "42601",
        ),
    ] {
        let (code, message) = outcome(&core, &sql).expect_err(&sql);
        assert_eq!(code, expected, "{sql}: {message}");
        assert!(
            !message.contains('\u{1}') && !message.contains("?derived"),
            "{sql}: {message}"
        );
    }
    exec(
        &core,
        "alice",
        "CREATE TABLE c (id int PRIMARY KEY, name text, col text COLLATE \"ja-x-icu\")",
    );
    assert_eq!(
        code(
            &core,
            "alice",
            "SELECT array_agg(name ORDER BY col) FROM (SELECT name, col FROM c ORDER BY name) t"
        ),
        "0A000"
    );
}

#[test]
fn derived_outer_array_agg_state_is_capped_like_a_table_scan() {
    let (core, _g) = open();
    exec(&core, "alice", "CREATE TABLE big (grp int, body text)");
    let body = "x".repeat(1_000_000);
    for n in 0..20 {
        exec(
            &core,
            "alice",
            &format!("INSERT INTO big (grp, body) VALUES ({}, '{body}')", n % 2),
        );
    }
    for sql in [
        "SELECT array_agg(body) FROM big",
        "SELECT array_agg(body) FROM (SELECT grp, body FROM big ORDER BY grp) t",
        // 1 グループは上限内で、合計が超える。
        "SELECT grp, array_agg(body) FROM (SELECT grp, body FROM big ORDER BY grp) t GROUP BY grp",
    ] {
        assert_eq!(code(&core, "alice", sql), "54000", "{sql}");
    }
}

// ---- 派生表の本文の `FROM t, unnest(...)` ----------------------------------

#[test]
fn derived_join_body_reads_from_unnest_like_a_top_level_query() {
    let (core, _g) = open();
    let listed = "SELECT * FROM (SELECT s.id, k.key, k.option, k.arridx FROM s, \
                  unnest(s.arr, s.tags) WITH ORDINALITY k(key, option, arridx)) x \
                  ORDER BY id, arridx";
    let top = "SELECT s.id, k.key, k.option, k.arridx FROM s, unnest(s.arr, s.tags) \
               WITH ORDINALITY k(key, option, arridx) ORDER BY s.id, k.arridx";
    let expected = rows(&core, "alice", top);
    assert_eq!(expected.len(), 7);
    assert_eq!(
        names(&core, "alice", listed),
        ["id", "key", "option", "arridx"]
    );
    assert_eq!(rows(&core, "alice", listed), expected);

    // `*` は表の列に `unnest` の公開名を続ける。
    let star = "SELECT * FROM (SELECT * FROM s, unnest(arr, tags) WITH ORDINALITY \
                k(key, option, arridx)) x ORDER BY id, arridx";
    assert_eq!(
        names(&core, "alice", star),
        ["id", "name", "arr", "tags", "m", "key", "option", "arridx"]
    );
    assert_eq!(rows(&core, "alice", star).len(), 7);

    // `LEFT JOIN` は要素の無い行を残し、多次元配列は平らに展開する。
    assert_eq!(
        rows(
            &core,
            "alice",
            "SELECT * FROM (SELECT s.id, k.v FROM s LEFT JOIN unnest(s.m) AS k(v) ON true \
             WHERE s.name = 'b') x"
        ),
        vec![vec![i(2), N]]
    );
    assert_eq!(
        rows(
            &core,
            "alice",
            "SELECT count(*) FROM (SELECT s.id, k.v FROM s, unnest(s.m) AS k(v)) x"
        ),
        vec![vec![n(7)]]
    );
    assert_eq!(
        rows(
            &core,
            "alice",
            "SELECT * FROM (SELECT s.id, unnest FROM s, unnest(s.arr) WHERE s.id = 4) x \
             ORDER BY unnest"
        ),
        vec![vec![i(4), i(7)], vec![i(4), i(9)], vec![i(4), N]]
    );
    // 本文が入れ子の派生表と結合を併せ持つ。
    assert_eq!(
        rows(
            &core,
            "alice",
            "SELECT count(*) FROM (SELECT g.label, k.v FROM (SELECT id, arr FROM s) a \
             JOIN g ON a.id = g.id, unnest(a.arr) k(v)) x"
        ),
        vec![vec![n(9)]]
    );
}

#[test]
fn derived_join_body_feeds_the_catalog_index_shape() {
    let (core, _g) = open();
    let sql = "SELECT y.id, min(y.arridx), array_agg(y.key ORDER BY y.arridx), \
               array_agg(y.option ORDER BY y.arridx) FROM (SELECT x.id, x.key, x.option, \
               x.arridx FROM (SELECT * FROM s, unnest(s.arr, s.tags) WITH ORDINALITY \
               k(key, option, arridx)) x LEFT JOIN g ON x.id = g.id WHERE g.label = 'four') y \
               GROUP BY y.id";
    assert_eq!(
        rows(&core, "alice", sql),
        vec![vec![
            i(4),
            i(1),
            int_array(&[Some(7), None, Some(9)]),
            text_array(&[None, Some("q r"), None]),
        ]]
    );
}

// `LATERAL` 語つき・系列・列名が重複する `*`・保存する文は受理しない（PostgreSQL は受理する）。
// tracked: #4533
#[test]
fn derived_join_body_keeps_other_forms_rejected() {
    let (core, _g) = open();
    exec(
        &core,
        "alice",
        "CREATE TABLE c (id int PRIMARY KEY, name text COLLATE \"ja-x-icu\", arr int[])",
    );
    exec(&core, "alice", "CREATE VIEW sv AS SELECT id, arr FROM s");
    // 本文の `unnest` は入れ子 1 段に数えるため、外側を 4 段重ねると段数の上限を超える。
    let too_deep = (1..=4).fold(
        "SELECT s.id, k.v FROM s, unnest(s.arr) k(v)".to_string(),
        |body, n| format!("SELECT * FROM ({body}) d{n}"),
    );
    // 本文の `unnest` も派生表 1 件に数えるため、派生表 5 件の結合は件数の上限を超える。
    let unnest_body = "(SELECT s.id, k.v FROM s, unnest(s.arr) k(v))";
    let too_many = (1..5).fold(format!("SELECT d0.id FROM {unnest_body} d0"), |sql, n| {
        format!("{sql} JOIN {unnest_body} d{n} ON d0.id = d{n}.id")
    });
    for (sql, expected) in [
        (too_deep.as_str(), "54000"),
        (too_many.as_str(), "54000"),
        (
            "SELECT * FROM (SELECT * FROM sv, unnest(sv.arr) k(v)) x",
            "0A000",
        ),
        (
            "SELECT * FROM (SELECT * FROM s, LATERAL unnest(s.arr) k(v)) x",
            "0A000",
        ),
        (
            "SELECT * FROM (SELECT s.id, v FROM s, LATERAL generate_series(1, 2) v) x",
            "0A000",
        ),
        (
            "SELECT * FROM (SELECT * FROM s, unnest(s.arr) k(name)) x",
            "0A000",
        ),
        (
            "SELECT * FROM (SELECT * FROM s, unnest(s.arr), unnest(s.tags)) x",
            "0A000",
        ),
        ("SELECT * FROM (SELECT * FROM s, g) x", "0A000"),
        (
            "SELECT * FROM (SELECT c.id, k.v FROM c, unnest(c.arr) k(v)) x",
            "0A000",
        ),
        (
            "SELECT * FROM (SELECT * FROM s, unnest(s.nope) k(v)) x",
            "42703",
        ),
        (
            "SELECT * FROM (SELECT * FROM nope, unnest(nope.arr) k(v)) x",
            "42P01",
        ),
        (
            "EXPLAIN SELECT * FROM (SELECT s.id, k.v FROM s, unnest(s.arr) k(v)) x",
            "42601",
        ),
        (
            "CREATE VIEW v AS SELECT * FROM (SELECT s.id, k.v FROM s, unnest(s.arr) k(v)) x",
            "42601",
        ),
        (
            "CREATE TABLE copy_s AS SELECT * FROM (SELECT s.id, k.v FROM s, unnest(s.arr) k(v)) x",
            "42601",
        ),
        (
            "INSERT INTO g (gid, id) SELECT v, id FROM \
             (SELECT s.id, k.v FROM s, unnest(s.arr) k(v)) x",
            "42601",
        ),
    ] {
        let mut session = SessionState::default();
        session.allow_ddl();
        let err = core
            .execute_sql_in_session(&ctx("alice"), &mut session, sql)
            .expect_err(sql);
        assert_eq!(err.wire_code(), expected, "{sql}: {err}");
        let message = err.to_string();
        assert!(
            !message.contains('\u{1}') && !message.contains("?derived"),
            "{sql}: {message}"
        );
    }
    let sql = "SELECT * FROM (SELECT s.id, k.v FROM s, unnest(s.arr) k(v)) x";
    let mut session = SessionState::default();
    let mut txn = core.new_session_transaction();
    core.execute_sql_in_txn(&ctx("alice"), &mut session, &mut txn, "BEGIN")
        .expect("begin");
    let err = core
        .execute_sql_in_txn(
            &ctx("alice"),
            &mut session,
            &mut txn,
            &format!("DECLARE c CURSOR FOR {sql}"),
        )
        .expect_err("cursor");
    assert_ne!(err.wire_code(), "XX000", "{err}");
}

#[test]
fn derived_join_body_unnest_enforces_the_row_cap_on_visible_rows() {
    let (core, _g) = open_with(|c| c.with_result_limits(ResultLimits::new(6)));
    add_other_tenants(&core);
    let sql = "SELECT * FROM (SELECT s.id, k.v FROM s, unnest(s.arr) k(v)) x LIMIT 1";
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
fn derived_outer_array_agg_is_explained_like_other_aggregates() {
    let (core, _g) = open();
    let body = "(SELECT id, name FROM s ORDER BY id LIMIT 2) t";
    for prefix in ["EXPLAIN", "EXPLAIN ANALYZE", "EXPLAIN (VERBOSE)"] {
        for item in ["min(name)", "array_agg(name ORDER BY id)"] {
            let sql = format!("{prefix} SELECT {item} FROM {body}");
            assert!(
                matches!(run(&core, "alice", &sql), Ok(SqlOutcome::Explain(_))),
                "{sql}"
            );
        }
    }
}

/// `FROM` の `unnest` は組み込みを指す。同名のユーザー定義関数があっても、最上位と派生表の本文で同じ。
#[test]
fn from_unnest_ignores_a_same_name_user_function_at_both_levels() {
    let (core, _g) = open();
    exec(&core, "alice", "CREATE FUNCTION unnest(x) AS x");
    for sql in [
        "SELECT s.id, k.v FROM s, unnest(s.arr) k(v)",
        "SELECT * FROM (SELECT s.id, k.v FROM s, unnest(s.arr) k(v)) x",
    ] {
        assert_eq!(rows(&core, "alice", sql).len(), 6, "{sql}");
    }
}

#[test]
fn derived_star_over_unnest_qualifies_schema_tables_by_public_name() {
    let (core, _g) = open();
    exec(&core, "alice", "CREATE SCHEMA sc");
    exec(
        &core,
        "alice",
        "CREATE TABLE sc.p (id int PRIMARY KEY, arr int[])",
    );
    exec(&core, "alice", "INSERT INTO sc.p VALUES (1, '{10,20}')");
    let mut session = SessionState::default();
    core.execute_sql_in_session(&ctx("alice"), &mut session, "SET search_path TO sc, public")
        .expect("search_path");
    // スキーマ修飾と `search_path` 経由の、別名の無い表。
    for from in ["sc.p", "p"] {
        let sql =
            format!("SELECT * FROM (SELECT * FROM {from}, unnest(p.arr) AS k(v)) x ORDER BY x.v");
        let result = match core
            .execute_sql_in_session(&ctx("alice"), &mut session, &sql)
            .unwrap_or_else(|e| panic!("{sql}: {e}"))
        {
            SqlOutcome::Query(r) => r,
            other => panic!("expected Query outcome for {sql}, got {other:?}"),
        };
        let columns: Vec<&str> = result
            .columns
            .iter()
            .map(|c| match c {
                ColumnMeta::Scalar { name, .. } | ColumnMeta::Computed { name, .. } => {
                    name.as_str()
                }
                other => panic!("unexpected column for {sql}: {other:?}"),
            })
            .collect();
        assert_eq!(columns, ["id", "arr", "v"], "{sql}");
        let cells: Vec<Vec<Cell>> = result.rows.into_iter().map(|r| r.cells).collect();
        let arr = int_array(&[Some(10), Some(20)]);
        assert_eq!(
            cells,
            vec![vec![i(1), arr.clone(), i(10)], vec![i(1), arr, i(20)]],
            "{sql}"
        );
    }
}

// 派生表向けに足した外側の集計は、ビューとデータ変更 CTE の外側へは広げない（PostgreSQL は受理する）。
// tracked: #4533
#[test]
fn views_and_dml_ctes_keep_rejecting_outer_array_agg() {
    let (core, _g) = open();
    exec(
        &core,
        "alice",
        "CREATE VIEW lv AS SELECT id FROM s ORDER BY id LIMIT 2",
    );
    for sql in [
        "SELECT array_agg(id) FROM lv",
        "WITH w AS (INSERT INTO g VALUES (9, 1, 'z') RETURNING gid) SELECT array_agg(gid) FROM w",
    ] {
        assert_eq!(code(&core, "alice", sql), "42601", "{sql}");
    }
}
