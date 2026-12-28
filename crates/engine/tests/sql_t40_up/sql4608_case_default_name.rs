//! `AS` の無い `CASE` の既定列名を `ELSE` の式から決める（SQL-26。Issue #4608。
//! 設計記録: `docs/design/case-coalesce-nullif.md`）。
//!
//! 列名・エラーコードは PostgreSQL 17 の実測の絶対値で固定する。

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::exec::{Cell, ColumnMeta};
use engine::sql::mode::SessionState;
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::temp_db;
use temp_db::{unique_db_path, CleanupGuard};

fn open(path: &std::path::Path) -> EngineCore {
    EngineCore::from_storage(
        Storage::open(path).expect("open storage"),
        Box::new(CpuScalarProvider),
    )
}

fn run_as(core: &EngineCore, tenant: &str, sql: &str) -> Result<SqlOutcome, SqlSurfaceError> {
    let ctx = PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant");
    let mut session = SessionState::default();
    session.allow_ddl();
    core.execute_sql_in_session(&ctx, &mut session, sql)
}

fn run(core: &EngineCore, sql: &str) -> Result<SqlOutcome, SqlSurfaceError> {
    run_as(core, "alice", sql)
}

fn ok(core: &EngineCore, sql: &str) -> SqlOutcome {
    run(core, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"))
}

fn code(core: &EngineCore, sql: &str) -> &'static str {
    match run(core, sql) {
        Ok(_) => panic!("must fail: {sql}"),
        Err(e) => e.wire_code(),
    }
}

/// 列名と、全セルを文字列にした行。
fn table(core: &EngineCore, sql: &str) -> (Vec<String>, Vec<Vec<String>>) {
    let q = match ok(core, sql) {
        SqlOutcome::Query(q) => q,
        SqlOutcome::Returning(r) => r.result,
        other => panic!("{sql}: unexpected outcome {other:?}"),
    };
    let names = q
        .columns
        .iter()
        .map(|c| match c {
            ColumnMeta::Id => "id".to_string(),
            ColumnMeta::AliasedId { name }
            | ColumnMeta::Scalar { name, .. }
            | ColumnMeta::Computed { name, .. }
            | ColumnMeta::Record { name, .. } => name.clone(),
        })
        .collect();
    let rows = q
        .rows
        .iter()
        .map(|r| {
            r.cells
                .iter()
                .map(|c| match c {
                    Cell::SignedInteger(v) => v.to_string(),
                    Cell::Integer(v) => v.to_string(),
                    Cell::Text(v) => v.to_string(),
                    Cell::Null => "NULL".to_string(),
                    other => format!("{other:?}"),
                })
                .collect()
        })
        .collect();
    (names, rows)
}

fn names(core: &EngineCore, sql: &str) -> Vec<String> {
    table(core, sql).0
}

fn column(core: &EngineCore, sql: &str, at: usize) -> Vec<String> {
    table(core, sql)
        .1
        .into_iter()
        .map(|mut r| r.swap_remove(at))
        .collect()
}

/// `t(id, a, u, arr)` を作る。`CASE WHEN id = 1 THEN 9 ELSE a END` の順は `a` の順と異なる。
fn setup(label: &str) -> (std::path::PathBuf, CleanupGuard) {
    let path = unique_db_path(label);
    let guard = CleanupGuard(path.clone());
    let core = open(&path);
    ok(
        &core,
        "CREATE TABLE t (id INTEGER, a INTEGER, u TEXT, arr INTEGER[])",
    );
    for (id, a, u) in [(1, 1, "x"), (2, 2, "y"), (3, 3, "z")] {
        ok(
            &core,
            &format!(
                "INSERT INTO t (id, a, u, arr) VALUES ({id}, {a}, '{u}', ARRAY[{a}]) \
                 USING OPERATION_ID 'op-{id}'"
            ),
        );
    }
    drop(core);
    (path, guard)
}

fn case_else(else_expr: &str) -> String {
    format!("CASE WHEN id = 1 THEN 9 ELSE {else_expr} END")
}

#[test]
fn default_name_follows_the_else_expression() {
    let (path, _g) = setup("sql4608-names");
    let core = open(&path);
    for (expr, want) in [
        (case_else("a"), "a"),
        (case_else("(a)"), "a"),
        (case_else("arr[1]"), "arr"),
        (case_else("abs(a)"), "abs"),
        (case_else("coalesce(a, 0)"), "coalesce"),
        (case_else("nullif(a, 1)"), "nullif"),
        (case_else("CAST(a AS INTEGER)"), "a"),
        (case_else("CASE WHEN id = 2 THEN 8 ELSE a END"), "a"),
        (case_else("-a"), "case"),
        (case_else("5"), "case"),
        (case_else("NULL"), "case"),
        (case_else("CAST(5 AS INTEGER)"), "case"),
        (case_else("CAST(a AS BIGINT)"), "a"),
        (case_else("a + 1"), "case"),
        ("CASE a WHEN 1 THEN 0 ELSE id END".to_string(), "id"),
        (case_else("CASE WHEN id = 2 THEN 8 ELSE 5 END"), "case"),
        ("CASE WHEN id = 1 THEN 9 END".to_string(), "case"),
        ("CASE WHEN id = 1 THEN 'p' ELSE u END".to_string(), "u"),
        ("CASE WHEN id = 1 THEN 'p' ELSE 'q' END".to_string(), "case"),
        ("CASE a WHEN 1 THEN 9 ELSE a END".to_string(), "a"),
        (
            "CASE WHEN id = 1 THEN 9 ELSE EXTRACT(year FROM TIMESTAMP '2024-01-02 00:00:00') END"
                .to_string(),
            "extract",
        ),
        (
            "CAST(CASE WHEN id = 1 THEN 'p' ELSE u END AS TEXT)".to_string(),
            "u",
        ),
        (
            "CAST(CASE WHEN id = 1 THEN 'p' ELSE 'q' END AS TEXT)".to_string(),
            "text",
        ),
    ] {
        let sql = format!("SELECT {expr} FROM t ORDER BY id LIMIT 10");
        assert_eq!(names(&core, &sql), [want], "{sql}");
        let sql = format!("SELECT {expr} AS z FROM t LIMIT 10");
        assert_eq!(names(&core, &sql), ["z"], "{sql}");
    }
    for (sql, want) in [
        ("SELECT CASE WHEN 1 = 1 THEN 1 ELSE abs(-2) END", "abs"),
        (
            "SELECT CASE WHEN count(*) > 0 THEN 1 ELSE sum(a) END FROM t",
            "sum",
        ),
        (
            "SELECT CASE WHEN count(*) > 0 THEN 1 ELSE count(*) END FROM t",
            "count",
        ),
        (
            "SELECT CASE WHEN count(*) > 0 THEN 1 ELSE sum(a) + 1 END FROM t",
            "case",
        ),
        (
            "SELECT CASE WHEN a > 0 THEN 1 ELSE a END, count(*) FROM t GROUP BY a",
            "a",
        ),
        (
            "INSERT INTO t (id, a) VALUES (10, 10) RETURNING CASE WHEN id = 1 THEN 9 ELSE a END \
             USING OPERATION_ID 'op-ret'",
            "a",
        ),
    ] {
        assert_eq!(
            names(&core, sql).first().map(String::as_str),
            Some(want),
            "{sql}"
        );
    }
    ok(&core, "CREATE SEQUENCE s");
    let sql = format!("SELECT {} FROM t LIMIT 10", case_else("nextval('s')"));
    assert_eq!(names(&core, &sql), ["nextval"], "{sql}");
}

/// `ELSE` の名前と同じ別名を利用者が書いた場合は明示の別名のままで、修飾したキーの扱いも変えない。
#[test]
fn written_alias_matching_the_else_name_stays_explicit() {
    let (path, _g) = setup("sql4608-written");
    let core = open(&path);
    let c = case_else("a");
    let mut n = 0;
    // intentional: docs/design/case-coalesce-nullif.md
    for tail in ["ORDER BY t.a", "ORDER BY a, t.a", "ORDER BY a"] {
        let select = format!("SELECT {c} AS a FROM t {tail} LIMIT 10");
        assert_eq!(column(&core, &select, 0), ["2", "3", "9"], "{select}");
        n += 1;
        ok(&core, &format!("CREATE VIEW x{n} AS {select}"));
        let read = format!("SELECT * FROM x{n}");
        assert_eq!(column(&core, &read, 0), ["2", "3", "9"], "{select}");
        assert_eq!(names(&core, &read), ["a"], "{select}");
    }
    let sql = format!("SELECT id FROM t WHERE a = (SELECT {c} AS a FROM t ORDER BY t.a LIMIT 1)");
    assert_eq!(column(&core, &sql, 0), ["2"], "{sql}");
    let sql = format!(
        "WITH q AS (SELECT id, a FROM t) SELECT DISTINCT ON (q.a) {c} AS a FROM q LIMIT 10"
    );
    assert_eq!(column(&core, &sql, 0), ["2", "3", "9"], "{sql}");
    // ビューの列は、表名で修飾して指してもビューの出力列（`CASE` の値）。
    ok(
        &core,
        &format!("CREATE VIEW vs AS SELECT {c} FROM t LIMIT 10"),
    );
    let sql = "SELECT * FROM vs ORDER BY vs.a LIMIT 10";
    assert_eq!(column(&core, sql, 0), ["2", "3", "9"], "{sql}");
    drop(core);
    // 作り直した接続でも、保存したビューは同じ順で読める。
    let core = open(&path);
    assert_eq!(column(&core, "SELECT * FROM x2", 0), ["2", "3", "9"]);
}

#[test]
fn order_by_output_name_sorts_by_the_case_value() {
    let (path, _g) = setup("sql4608-order");
    let core = open(&path);
    let c = case_else("a");
    // 出力名が `a` の CASE の値（9, 2, 3）で並ぶ。
    let sql = format!("SELECT id, {c} FROM t ORDER BY a LIMIT 10");
    assert_eq!(column(&core, &sql, 0), ["2", "3", "1"]);
    // 修飾した形は入力列を指す。
    let sql = format!("SELECT id, {c} FROM t ORDER BY t.a LIMIT 10");
    assert_eq!(column(&core, &sql, 0), ["1", "2", "3"]);
    let sql = format!("SELECT DISTINCT ON (a) id, {c} FROM t ORDER BY a LIMIT 10");
    assert_eq!(column(&core, &sql, 0), ["2", "3", "1"]);
    for sql in [
        format!("SELECT DISTINCT ON (t.a) id, {c} FROM t ORDER BY t.a LIMIT 10"),
        format!("SELECT id, {c} FROM t WHERE id > 0 ORDER BY t.a LIMIT 10"),
    ] {
        assert_eq!(column(&core, &sql, 0), ["1", "2", "3"], "{sql}");
    }
    // intentional: docs/design/case-coalesce-nullif.md
    let sql = format!("SELECT {c} FROM t ORDER BY a, t.a LIMIT 10");
    assert_eq!(code(&core, &sql), "42601");
    // 保存したビュー本文の修飾したキーも入力列を指す。
    ok(
        &core,
        &format!("CREATE VIEW vq AS SELECT {c} FROM t ORDER BY t.a LIMIT 10"),
    );
    ok(
        &core,
        &format!("CREATE VIEW vu AS SELECT {c} FROM t ORDER BY a LIMIT 10"),
    );
    assert_eq!(column(&core, "SELECT * FROM vq", 0), ["9", "2", "3"]);
    assert_eq!(column(&core, "SELECT * FROM vu", 0), ["2", "3", "9"]);
    // 同じ名前の別の出力があれば曖昧。
    let sql = format!("SELECT a, {c} FROM t ORDER BY a LIMIT 10");
    assert_eq!(code(&core, &sql), "42702");
    let sql = format!("SELECT {c} FROM t ORDER BY \"case\" LIMIT 10");
    assert_eq!(code(&core, &sql), "42703");
}

#[test]
fn grouped_order_by_output_name_sorts_by_the_case_value() {
    let (path, _g) = setup("sql4608-group");
    let core = open(&path);
    let c = "CASE WHEN a = 1 THEN 9 ELSE a END";
    let sql = format!("SELECT {c}, count(*) FROM t GROUP BY a ORDER BY a");
    assert_eq!(column(&core, &sql, 0), ["2", "3", "9"]);
    let sql = format!("SELECT {c}, count(*) FROM t GROUP BY a ORDER BY a DESC");
    assert_eq!(column(&core, &sql, 0), ["9", "3", "2"]);
    let sql = format!("SELECT {c}, count(*) FROM t GROUP BY a ORDER BY t.a");
    assert_eq!(column(&core, &sql, 0), ["9", "2", "3"]);
    let sql = format!("SELECT a, {c}, count(*) FROM t GROUP BY a ORDER BY a");
    assert_eq!(code(&core, &sql), "42702");
    // `HAVING` は入力列を指し続ける（キー列は数値比較の対象外）。
    let sql = format!("SELECT {c}, count(*) FROM t GROUP BY a HAVING a > 1");
    assert_eq!(code(&core, &sql), "22000");
}

#[test]
fn ctas_and_views_use_the_same_names_and_reject_duplicates() {
    let (path, _g) = setup("sql4608-ctas");
    let core = open(&path);
    let c = case_else("a");
    ok(&core, &format!("CREATE TABLE c AS SELECT {c} FROM t"));
    assert_eq!(names(&core, "SELECT * FROM c LIMIT 1"), ["a"]);
    let sql = format!("CREATE TABLE d AS SELECT a, {c} FROM t");
    assert_eq!(code(&core, &sql), "42701");

    ok(
        &core,
        &format!("CREATE VIEW v AS SELECT {c} FROM t LIMIT 10"),
    );
    ok(
        &core,
        "CREATE VIEW v2 AS SELECT CAST(CASE WHEN id = 1 THEN 'p' ELSE u END AS TEXT), id \
         FROM t ORDER BY u DESC LIMIT 2",
    );
    ok(
        &core,
        &format!("CREATE VIEW v3(x) AS SELECT a, {c} FROM t LIMIT 10"),
    );
    let sql = format!("CREATE VIEW d AS SELECT a, {c} FROM t LIMIT 10");
    assert_eq!(code(&core, &sql), "42701");
    let sql = format!("CREATE VIEW d AS SELECT {c}, {c} FROM t");
    assert_eq!(code(&core, &sql), "42701");
    for from in ["t", "t AS x"] {
        let q = from.rsplit(' ').next().expect("name");
        let sql = format!(
            "CREATE VIEW d AS SELECT a, CASE WHEN {q}.id = 1 THEN 9 ELSE {q}.a END \
             FROM {from} LIMIT 10"
        );
        assert_eq!(code(&core, &sql), "42701", "{sql}");
    }
    let sql =
        "CREATE OR REPLACE VIEW v AS SELECT CASE WHEN id = 1 THEN 9 ELSE 5 END FROM t LIMIT 10";
    assert_eq!(code(&core, sql), "42P16");
    drop(core);

    let core = open(&path);
    assert_eq!(names(&core, "SELECT * FROM v"), ["a"]);
    assert_eq!(names(&core, "SELECT a FROM v"), ["a"]);
    assert_eq!(names(&core, "SELECT * FROM v2"), ["u", "id"]);
    assert_eq!(column(&core, "SELECT * FROM v2", 1), ["3", "2"]);
    assert_eq!(names(&core, "SELECT * FROM v3"), ["x", "a"]);
    ok(&core, "ALTER TABLE t ADD COLUMN extra INTEGER");
    assert_eq!(names(&core, "SELECT * FROM v"), ["a"]);
}

/// エラー応答は他テナントの行の有無に依存しない。
#[test]
fn name_errors_are_the_same_for_any_tenant() {
    let (path, _g) = setup("sql4608-tenant");
    let core = open(&path);
    let c = case_else("a");
    for sql in [
        format!("SELECT a, {c} FROM t ORDER BY a LIMIT 10"),
        format!("SELECT {c} FROM t ORDER BY \"case\" LIMIT 10"),
        format!("CREATE TABLE d AS SELECT a, {c} FROM t"),
    ] {
        let err = |tenant| format!("{:?}", run_as(&core, tenant, &sql).expect_err("must fail"));
        assert_eq!(err("alice"), err("bob"), "{sql}");
    }
}

/// `ELSE` が内部名を持つ式に束縛される形でも、列名へ内部名を出さない。
#[test]
fn internal_names_never_become_column_names() {
    let (path, _g) = setup("sql4608-internal");
    let core = open(&path);
    ok(&core, "CREATE TABLE s (id INTEGER, b INTEGER)");
    ok(
        &core,
        "INSERT INTO s (id, b) VALUES (1, 7) USING OPERATION_ID 'op-s'",
    );
    for sql in [
        "SELECT CASE WHEN count(*) > 0 THEN 1 ELSE a + 1 END FROM t GROUP BY a + 1",
        "SELECT CASE WHEN count(*) > 0 THEN 1 ELSE (a + 1) END FROM t GROUP BY a + 1",
        "SELECT CASE WHEN id = 1 THEN 1 ELSE (SELECT max(a) FROM t) END FROM t LIMIT 10",
        "SELECT CASE WHEN id = 1 THEN 1 ELSE a = ANY(arr) END FROM t LIMIT 10",
    ] {
        match run(&core, sql) {
            Ok(SqlOutcome::Query(_)) => assert_eq!(names(&core, sql), ["case"], "{sql}"),
            Ok(other) => panic!("{sql}: {other:?}"),
            // intentional: docs/design/case-coalesce-nullif.md
            Err(e) => assert_eq!(e.wire_code(), "42601", "{sql}"),
        }
    }
    // `FROM`／`USING` 句を持つ `RETURNING` は式が内部名を持つ。
    for sql in [
        "UPDATE t SET a = 2 FROM s WHERE t.id = s.id \
         RETURNING CASE WHEN t.id = 1 THEN 9 ELSE s.b END",
        "MERGE INTO t USING s ON t.id = s.id WHEN MATCHED THEN UPDATE SET a = s.b \
         RETURNING CASE WHEN t.id = 1 THEN 9 ELSE s.b END",
        "DELETE FROM t USING s WHERE t.id = s.id \
         RETURNING CASE WHEN s.id = 1 THEN 9 ELSE s.b END",
    ] {
        assert_eq!(names(&core, sql), ["b"], "{sql}");
    }
}

/// 系列の派生表の本文とデータ変更 CTE も同じ名前にする。
#[test]
fn derived_table_and_data_modifying_cte_use_the_same_names() {
    let (path, _g) = setup("sql4608-derived");
    let core = open(&path);
    let sql = "SELECT * FROM (SELECT CASE WHEN g > 1 THEN g ELSE g END \
               FROM generate_series(1,3) AS g) AS s";
    assert_eq!(names(&core, sql), ["g"]);
    let sql = "WITH c AS (INSERT INTO t (id, a) VALUES (5, 5) \
               RETURNING a, CASE WHEN id = 1 THEN 9 ELSE a END) SELECT * FROM c";
    assert_eq!(code(&core, sql), "42702");
}

/// `CASE` の前に投影外の項目や採番項目があっても、修飾したキーは入力列を指す。
#[test]
fn qualified_keys_stay_input_columns_after_other_item_kinds() {
    let (path, _g) = setup("sql4608-positions");
    let core = open(&path);
    ok(&core, "CREATE SEQUENCE s");
    let c = case_else("a");
    for first in [
        "(SELECT max(a) FROM t)",
        "nextval('s')",
        "count(*) OVER ()",
        "id",
    ] {
        let sql = format!("SELECT {first}, {c} FROM t ORDER BY t.a LIMIT 10");
        assert_eq!(column(&core, &sql, 1), ["9", "2", "3"], "{sql}");
    }
}

/// サブクエリの内側・`WITH` の主クエリでも、修飾したキーは入力列を指す。
#[test]
fn qualified_keys_stay_input_columns_in_nested_and_cte_queries() {
    let (path, _g) = setup("sql4608-nested");
    let core = open(&path);
    let c = case_else("a");
    let d = "CASE WHEN id = 1 THEN 2 ELSE a END";
    let empty: [&str; 0] = [];
    let sql =
        format!("SELECT id FROM t WHERE a IN (SELECT {c} FROM t ORDER BY t.a LIMIT 1) LIMIT 10");
    assert_eq!(column(&core, &sql, 0), empty, "{sql}");
    for from in ["t ORDER BY t.a", "t AS x ORDER BY x.a"] {
        let sql = format!(
            "SELECT id FROM t WHERE a = (SELECT {c} FROM {from} LIMIT 1 OFFSET 1) LIMIT 10"
        );
        assert_eq!(column(&core, &sql, 0), ["2"], "{sql}");
    }
    let sql = format!(
        "SELECT id FROM t WHERE a IN (SELECT a FROM t WHERE a IN \
         (SELECT {c} FROM t ORDER BY t.a LIMIT 1) ORDER BY t.a) LIMIT 10"
    );
    assert_eq!(column(&core, &sql, 0), empty, "{sql}");
    // 修飾しないキーは内側でも出力名を指す。
    let sql =
        format!("SELECT id FROM t WHERE a IN (SELECT {c} FROM t ORDER BY a LIMIT 1) LIMIT 10");
    assert_eq!(column(&core, &sql, 0), ["2"], "{sql}");

    let cte = "WITH q AS (SELECT id, a FROM t)";
    for sql in [
        format!("SELECT DISTINCT ON (abs(t.id - t.id), t.a) id, {d} FROM t LIMIT 10"),
        format!("{cte} SELECT DISTINCT ON (q.a) id, {d} FROM q ORDER BY q.a LIMIT 10"),
        format!("SELECT DISTINCT ON (s.a) id, {d} FROM (SELECT id, a FROM t) AS s ORDER BY s.a LIMIT 10"),
        format!("SELECT DISTINCT ON (t.a) id, {d} FROM t ORDER BY t.a, id LIMIT 10"),
        // ON の直後の項目が修飾付き・括弧付きのキー。
        format!("SELECT DISTINCT ON (t.a) t.id, {d} FROM t LIMIT 10"),
        format!("SELECT DISTINCT ON (t.a) t.id, {d} FROM t ORDER BY t.a LIMIT 10"),
        format!("SELECT DISTINCT ON ((t.a)) t.id, {d} FROM t LIMIT 10"),
    ] {
        assert_eq!(column(&core, &sql, 0), ["1", "2", "3"], "{sql}");
    }
    // 式の中の修飾した列は、同じ名前の裸のキーを入力列へ変えない。
    let sql = format!("SELECT id, {c} FROM t ORDER BY a, abs(t.a) LIMIT 10");
    assert_eq!(column(&core, &sql, 0), ["2", "3", "1"]);
    // `COLLATE` を付けたキーは式で、裸のキーは出力名を指したまま。
    let sql = "SELECT id, CASE WHEN id = 1 THEN 'zz' ELSE u END FROM t \
               ORDER BY u, t.u COLLATE \"C\" LIMIT 10";
    assert_eq!(column(&core, sql, 0), ["2", "3", "1"]);
    let sql = format!("SELECT id, {c} FROM t ORDER BY t.a, t.a LIMIT 10");
    assert_eq!(column(&core, &sql, 0), ["1", "2", "3"]);
    // intentional: docs/design/case-coalesce-nullif.md
    for sql in [
        format!("SELECT DISTINCT ON (a) id, {d} FROM t ORDER BY t.a LIMIT 10"),
        format!("SELECT DISTINCT ON (t.a) id, {d} FROM t ORDER BY a LIMIT 10"),
        format!("{cte} SELECT DISTINCT ON (a) id, {d} FROM q ORDER BY q.a LIMIT 10"),
    ] {
        assert_eq!(code(&core, &sql), "42601", "{sql}");
    }
    let sql = "SELECT DISTINCT ON (t.a) CASE WHEN a = 1 THEN 2 ELSE a END, count(*) FROM t \
               GROUP BY a ORDER BY t.a";
    assert_eq!(column(&core, sql, 0), ["2", "2", "3"]);
}

/// 引用した列名 `as` を `ELSE` に置く項目は、別名を書いていない。
#[test]
fn quoted_as_column_in_else_is_not_a_written_alias() {
    let (path, _g) = setup("sql4608-quoted-as");
    let core = open(&path);
    ok(&core, "CREATE TABLE q (id INTEGER, \"as\" INTEGER)");
    for (id, v) in [(1, 1), (2, 2), (3, 3)] {
        ok(
            &core,
            &format!("INSERT INTO q (id, \"as\") VALUES ({id}, {v}) USING OPERATION_ID 'q-{id}'"),
        );
    }
    let c = case_else("\"as\"");
    let sql = format!("CREATE VIEW d AS SELECT \"as\", {c} FROM q LIMIT 10");
    assert_eq!(code(&core, &sql), "42701");
    // `END` を別名に書いた項目は、明示の別名のまま。
    let sql = format!("SELECT {c} AS end FROM q ORDER BY id LIMIT 10");
    assert_eq!(names(&core, &sql), ["end"], "{sql}");
}

/// `CASE` の出力名でない名前は、修飾の有無を混ぜても拒否しない。
#[test]
fn mixed_qualification_of_other_names_is_accepted() {
    let (path, _g) = setup("sql4608-mixed-other");
    let core = open(&path);
    let c = case_else("a");
    for sql in [
        format!("SELECT {c}, u AS w FROM t ORDER BY t.a, u, t.u LIMIT 10"),
        format!("SELECT DISTINCT ON (t.a, u) {c}, u AS w FROM t ORDER BY t.a, t.u LIMIT 10"),
    ] {
        assert_eq!(column(&core, &sql, 0), ["9", "2", "3"], "{sql}");
    }
    let d = "CASE WHEN a = 1 THEN 9 ELSE a END";
    let sql = format!("SELECT {d}, u, count(*) FROM t GROUP BY a, u ORDER BY t.a, u, t.u");
    assert_eq!(column(&core, &sql, 0), ["9", "2", "3"], "{sql}");
}

/// `ELSE extract(...)` の項目も、修飾したキーは入力列を指す。
#[test]
fn qualified_key_stays_input_column_for_extract_else() {
    let (path, _g) = setup("sql4608-extract");
    let core = open(&path);
    ok(&core, "CREATE TABLE e (id INTEGER, extract INTEGER)");
    for (id, v) in [(1, 3), (2, 2), (3, 1)] {
        ok(
            &core,
            &format!("INSERT INTO e (id, extract) VALUES ({id}, {v}) USING OPERATION_ID 'e-{id}'"),
        );
    }
    let c = "CASE WHEN id = 0 THEN 9 ELSE EXTRACT(year FROM TIMESTAMP '2024-01-02 00:00:00') END";
    {
        let expr = c;
        let sql = format!("SELECT id, {expr} FROM e ORDER BY e.extract LIMIT 10");
        assert_eq!(column(&core, &sql, 0), ["3", "2", "1"], "{sql}");
    }
}
