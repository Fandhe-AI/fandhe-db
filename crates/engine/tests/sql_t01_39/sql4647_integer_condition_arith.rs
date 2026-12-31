//! 条件・集計の引数に書いた整数どうしの算術を整数のまま計算する結合テスト
//! （Issue #4647。ポインタ: SQL-24・SQL-42・SQL-57・SQL-58・RLS-7・RLS-13）。
//!
//! 期待値は Rust の整数演算（除算は 0 方向の切り捨て）で本実装と独立に作るか、PostgreSQL 17 の実測
//! （`scripts/pg17_compare/integer_arith_conditions/`）を写す。保存される定義（`CHECK`・索引）は、
//! 以前の版で作ったものが以前の計算のまま、新しく作るものが整数の計算であることを固定する。

use engine::catalog::{ColumnDef, ColumnType, TableSchema};
use engine::core::{EngineCore, RestoreDefinitionError, RestoredArithmetic};
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::exec::{Cell, ColumnMeta, QueryResult};
use engine::sql::mode::SessionState;
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::temp_db;
use temp_db::{unique_db_path, CleanupGuard};

/// id 1..=8 の値。浮動小数の除算では一致する行が変わる値を含む。
const A: [Option<i64>; 8] = [
    Some(3),
    Some(2),
    Some(-3),
    Some(5),
    Some(0),
    Some(1),
    Some(-1),
    None,
];

fn ctx_for(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn run(core: &EngineCore, tenant: &str, sql: &str) -> Result<SqlOutcome, SqlSurfaceError> {
    let mut s = SessionState::default();
    s.allow_ddl();
    core.execute_sql_in_session(&ctx_for(tenant), &mut s, sql)
}

fn ok(core: &EngineCore, tenant: &str, sql: &str) {
    run(core, tenant, sql).unwrap_or_else(|e| panic!("{sql:?} should succeed: {e:?}"));
}

/// 計算の版の記録が無い（以前の版で作ったのと同じ）定義を作る。版を運ばないダンプの復元と同じ入口。
fn create_unrecorded(core: &EngineCore, sql: &str) -> Result<(), String> {
    let mut s = SessionState::default();
    s.allow_ddl();
    core.restore_definition(&ctx_for("t1"), &mut s, sql, RestoredArithmetic::Unrecorded)
        .map(|_| ())
        .map_err(|e| match e {
            RestoreDefinitionError::Sql(e) => e.wire_code().to_string(),
            RestoreDefinitionError::Rejected => "rejected".to_string(),
        })
}

fn code(core: &EngineCore, tenant: &str, sql: &str) -> String {
    match run(core, tenant, sql) {
        Ok(o) => panic!("{sql:?} should fail, got {o:?}"),
        Err(e) => e.wire_code().to_string(),
    }
}

fn query(core: &EngineCore, tenant: &str, sql: &str) -> QueryResult {
    match run(core, tenant, sql) {
        Ok(SqlOutcome::Query(r)) => r,
        other => panic!("expected Query for {sql:?}, got {other:?}"),
    }
}

/// セルを比較用の文字列にする（NULL は `NULL`、numeric は桁をそのまま出す）。
fn show(c: &Cell) -> String {
    match c {
        Cell::Null => "NULL".to_string(),
        Cell::SignedInteger(i) => i.to_string(),
        Cell::Integer(i) => i.to_string(),
        Cell::Float(f) => f.to_string(),
        Cell::Numeric(d) => d.to_string(),
        Cell::Text(t) => t.clone(),
        Cell::Bool(b) => b.to_string(),
        other => format!("{other:?}"),
    }
}

/// 結果を `列,列|列,列` の形にする。
fn rows_text(r: &QueryResult) -> String {
    r.rows
        .iter()
        .map(|r| r.cells.iter().map(show).collect::<Vec<_>>().join(","))
        .collect::<Vec<_>>()
        .join("|")
}

fn table(core: &EngineCore, sql: &str) -> String {
    rows_text(&query(core, "t1", sql))
}

fn ids_as(core: &EngineCore, tenant: &str, sql: &str) -> Vec<u64> {
    query(core, tenant, sql).rows.iter().map(|r| r.id).collect()
}

fn ids(core: &EngineCore, cond: &str) -> Vec<u64> {
    ids_as(
        core,
        "t1",
        &format!("SELECT id FROM t WHERE {cond} ORDER BY id"),
    )
}

/// `pred(a)` を満たす行の `id`（NULL は不一致）。
fn expected(pred: impl Fn(i64) -> bool) -> Vec<u64> {
    A.iter()
        .zip(1u64..)
        .filter(|(a, _)| a.is_some_and(&pred))
        .map(|(_, id)| id)
        .collect()
}

fn lit(v: Option<i64>) -> String {
    v.map_or_else(|| "NULL".to_string(), |v| v.to_string())
}

fn insert(core: &EngineCore, tenant: &str, id: u64, v: Option<i64>) {
    let v = lit(v);
    ok(
        core,
        tenant,
        &format!(
            "INSERT INTO t (id, embedding, s, a, b, f, d, n) VALUES \
             ({id}, '[0.1,0.1]', {v}, {v}, {v}, {v}, {v}, 0) USING OPERATION_ID 'seed-{tenant}-{id}'"
        ),
    );
}

/// 数値 5 列（smallint・integer・bigint・real・double。同じ値）と書き込み用の `n` を持つ表 `t`。
fn setup(label: &str) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(label);
    let guard = CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    storage
        .create_table(&TableSchema::new(
            "t",
            vec![
                ColumnDef::new("embedding", ColumnType::Vector(2), false),
                ColumnDef::new("s", ColumnType::SmallInt, true),
                ColumnDef::new("a", ColumnType::Integer, true),
                ColumnDef::new("b", ColumnType::BigInt, true),
                ColumnDef::new("f", ColumnType::Real, true),
                ColumnDef::new("d", ColumnType::Double, true),
                ColumnDef::new("n", ColumnType::Integer, true),
            ],
        ))
        .expect("create table");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    for (a, id) in A.iter().zip(1u64..) {
        insert(&core, "t1", id, *a);
    }
    (core, guard)
}

#[test]
fn where_matches_integer_semantics_for_every_integer_type() {
    let (core, _g) = setup("sql4647-where");
    type Case = (&'static str, fn(i64) -> bool);
    let cases: [Case; 14] = [
        ("{} / 2 = 1", |a| a / 2 == 1),
        ("{} / 2 <> 1", |a| a / 2 != 1),
        ("{} / 2 > 1", |a| a / 2 > 1),
        ("NOT ({} / 2 = 1)", |a| a / 2 != 1),
        ("{} / 2 = 1 OR {} = 5", |a| a / 2 == 1 || a == 5),
        ("{} / 2 IN (1, -1)", |a| [1, -1].contains(&(a / 2))),
        ("{} / 2 NOT IN (1, -1)", |a| ![1, -1].contains(&(a / 2))),
        ("{} / 2 BETWEEN 1 AND 1", |a| a / 2 == 1),
        ("{} % 2 = -1", |a| a % 2 == -1),
        ("({} / 2) * 2 = {}", |a| a / 2 * 2 == a),
        ("(({} + 1) / 2) * 3 - 1 = 5", |a| (a + 1) / 2 * 3 - 1 == 5),
        ("abs({}) / 2 = 1", |a| a.abs() / 2 == 1),
        ("{} = 3 / 2 + 1", |a| a == 2),
        ("{} / 2 = 5 / 3", |a| a / 2 == 1),
    ];
    for col in ["s", "a", "b"] {
        for (shape, pred) in cases {
            let cond = shape.replace("{}", col);
            assert_eq!(ids(&core, &cond), expected(pred), "{cond}");
        }
    }
    // 型の違う整数列どうしと、NULL を既定値に置き換える式。
    assert_eq!(ids(&core, "(a + b) / (s + 2) = 1"), vec![1, 2, 4]);
    let mut with_null = expected(|a| a / 2 == 3);
    with_null.push(8);
    assert_eq!(ids(&core, "COALESCE(a, 7) / 2 = 3"), with_null);
    assert_eq!(
        ids(&core, "a / 2 IS DISTINCT FROM 1").len(),
        A.len() - expected(|a| a / 2 == 1).len()
    );
}

/// 浮動小数の列・小数リテラルを含む式は変わらない。
#[test]
fn floating_point_arithmetic_is_unchanged() {
    let (core, _g) = setup("sql4647-float");
    for cond in [
        "f / 2 = 1.5",
        "d / 2 = 1.5",
        "a / 2.0 = 1.5",
        "a * d = 9 AND a > 0",
        "f + f = 6",
        "abs(d) / 2 = 1.5 AND d > 0",
    ] {
        assert_eq!(ids(&core, cond), vec![1], "{cond}");
    }
    assert_eq!(ids(&core, "f / 2 = 1"), vec![2]);
    assert_eq!(table(&core, "SELECT sum(d / 2) FROM t"), "3.5");
    assert_eq!(
        table(&core, "SELECT sum(d) FROM t HAVING sum(d) / 2 = 3.5"),
        "7"
    );
}

/// 同じ条件が、読み取りのどの入口でも同じ行を選ぶ。
#[test]
fn every_read_path_selects_the_same_rows() {
    let (core, _g) = setup("sql4647-paths");
    ok(
        &core,
        "t1",
        "CREATE VIEW v AS SELECT id, a FROM t WHERE a / 2 = 1",
    );
    ok(&core, "t1", "CREATE VIEW w AS SELECT id, a FROM t");
    for sql in [
        "SELECT a FROM t WHERE a / 2 = 1 ORDER BY a",
        "SELECT a FROM v ORDER BY a",
        "SELECT a FROM w WHERE a / 2 = 1 ORDER BY a",
        "WITH c AS (SELECT a FROM t) SELECT a FROM c WHERE a / 2 = 1 ORDER BY a",
        "WITH c AS MATERIALIZED (SELECT a FROM t) SELECT a FROM c WHERE a / 2 = 1 ORDER BY a",
        "SELECT a FROM (SELECT a FROM t) x WHERE a / 2 = 1 ORDER BY a",
        "SELECT a FROM (SELECT a FROM t ORDER BY id LIMIT 100) x WHERE a / 2 = 1 ORDER BY a",
        "SELECT a FROM t WHERE a IN (SELECT a FROM t WHERE a / 2 = 1) ORDER BY a",
        "SELECT DISTINCT a FROM t WHERE a / 2 = 1 ORDER BY a",
    ] {
        assert_eq!(table(&core, sql), "2|3", "{sql}");
    }
    let sql = "SELECT id FROM t WHERE a / 2 = 1 ORDER BY embedding <=> '[0.1,0.1]' LIMIT 10";
    let mut got = ids_as(&core, "t1", sql);
    got.sort_unstable();
    assert_eq!(got, vec![1, 2], "{sql}");
}

#[test]
fn dml_conditions_change_the_same_rows_as_select() {
    let (core, _g) = setup("sql4647-dml");
    ok(&core, "t1", "UPDATE t SET n = 1 WHERE a / 2 = 1");
    assert_eq!(ids(&core, "n = 1"), vec![1, 2]);
    // 競合した既存行の条件と、書き込もうとした行の条件。
    for (id, cond, n) in [(1, "t.a / 2 = 1", 5), (3, "excluded.a / 2 = 1", 6)] {
        ok(
            &core,
            "t1",
            &format!(
                "INSERT INTO t (id, embedding, a, n) VALUES ({id}, '[0.1,0.1]', 3, {n}) \
                 ON CONFLICT (id) DO UPDATE SET n = excluded.n WHERE {cond}"
            ),
        );
        assert_eq!(ids(&core, &format!("n = {n}")), vec![id], "{cond}");
    }
    ok(&core, "t1", "DELETE FROM t WHERE a / 2 = 1");
    assert_eq!(ids(&core, "id > 0"), vec![3, 4, 5, 6, 7, 8]);
}

#[test]
fn having_uses_integer_division() {
    let (core, _g) = setup("sql4647-having");
    // `n` を組にして、組ごとの合計を 3・5・0 にする。
    for (n, cond) in [(1, "id = 1"), (2, "id = 2 OR id = 9"), (3, "id = 3")] {
        ok(&core, "t1", &format!("UPDATE t SET n = {n} WHERE {cond}"));
    }
    let having = |cond: &str| {
        table(
            &core,
            &format!("SELECT n FROM t WHERE n > 0 GROUP BY n HAVING {cond} ORDER BY n"),
        )
    };
    for cond in [
        "sum(a) / 2 = 1",
        "sum(s) / 2 = 1",
        "max(a) / 2 = 1",
        "max(b) / 2 = 1",
        "max(s) / 2 = 1",
        "sum(a / 2) = 1",
        "(sum(a) + 1) / 2 - max(a) / 2 = sum(a) - max(a) + (max(a) + 1) / 2 - 1 AND max(a) > 0",
    ] {
        assert_eq!(having(cond), "1|2", "{cond}");
    }
    assert_eq!(having("count(*) / 2 = 0"), "1|2|3");
    assert_eq!(having("abs(sum(a)) / 2 = 1"), "1|2|3");
    // 合計は 7（浮動小数なら 3.5）。
    assert_eq!(
        table(&core, "SELECT count(*) FROM t HAVING sum(a) / 2 = 3"),
        "8"
    );
    assert_eq!(
        table(&core, "SELECT count(*) FROM t HAVING sum(a) / 2 = 3.5"),
        ""
    );
    assert_eq!(
        code(
            &core,
            "t1",
            "SELECT n FROM t GROUP BY n HAVING max(a) / 0 = 1"
        ),
        "22012"
    );
    assert_eq!(
        code(
            &core,
            "t1",
            "SELECT n FROM t GROUP BY n HAVING max(a) + 2147483647 > 0"
        ),
        "22003"
    );
}

/// 疑似列 `id` の集計を読む `HAVING` は、投影の `id` と同じく浮動小数のまま。
/// tracked: #3534
#[test]
fn having_over_pseudo_id_aggregates_keeps_float_binding() {
    let (core, _g) = setup("sql4647-pseudo-id");
    let sql = |v: &str| format!("SELECT a FROM t WHERE id = 3 GROUP BY a HAVING max(id) / 2 = {v}");
    assert_eq!(table(&core, &sql("1.5")), "-3");
    assert_eq!(table(&core, &sql("1")), "");
}

/// 集計の値と、公告する型。`smallint`・`integer` の式は PostgreSQL 17 の実測どおり、`bigint` と浮動小数の
/// 式は倍精度のまま。Describe と実行の列も一致する。
#[test]
fn aggregate_arguments_have_postgres_types_and_values() {
    let (core, _g) = setup("sql4647-agg");
    let numeric = |c: &ColumnType| matches!(c, ColumnType::Numeric { .. });
    let bigint = |c: &ColumnType| *c == ColumnType::BigInt;
    let int = |c: &ColumnType| *c == ColumnType::Integer;
    let small = |c: &ColumnType| *c == ColumnType::SmallInt;
    let double = |c: &ColumnType| *c == ColumnType::Double;
    type TypeCheck<'a> = &'a dyn Fn(&ColumnType) -> bool;
    let cases: [(&str, &str, TypeCheck<'_>); 28] = [
        ("sum(a / 2)", "3", &bigint),
        ("sum(b / 2)", "3", &double),
        ("sum(s + s)", "14", &bigint),
        ("sum(f + f)", "14", &double),
        ("sum(d / 2)", "3.5", &double),
        ("avg(a / 2)", "0.42857142857142857143", &numeric),
        ("avg(b / 2)", "0.42857142857142855", &double),
        ("avg(f + f)", "2", &double),
        ("min(a / 2)", "-1", &int),
        ("max(a / 2)", "2", &int),
        ("min(b / 2)", "-1", &double),
        ("max(s + s)", "10", &small),
        ("max(f + f)", "10", &double),
        ("max(d / 2)", "2.5", &double),
        ("count(a / 2)", "7", &bigint),
        ("count(DISTINCT a / 2)", "4", &bigint),
        ("sum(DISTINCT a / 2)", "2", &bigint),
        ("avg(DISTINCT a / 2)", "0.50000000000000000000", &numeric),
        ("sum(DISTINCT b / 2)", "2", &double),
        ("variance(a / 2)", "0.95238095238095238095", &numeric),
        ("var_pop(b / 2)", "0.8163265306122449", &double),
        ("sum(1)", "8", &bigint),
        ("sum(abs(a))", "15", &bigint),
        ("sum(COALESCE(a, 7))", "14", &bigint),
        ("sum(CASE WHEN a / 2 = 1 THEN 1 ELSE 0 END)", "2", &bigint),
        ("sum(a / 2) / 2", "1", &bigint),
        ("sum(a) FILTER (WHERE a / 2 = 1)", "5", &bigint),
        ("count(*) FILTER (WHERE a / 2 = 1)", "2", &bigint),
    ];
    for (expr, value, ty) in cases {
        let sql = format!("SELECT {expr} FROM t");
        let r = query(&core, "t1", &sql);
        assert_eq!(show(&r.rows[0].cells[0]), value, "{sql}");
        match r.columns.first() {
            Some(ColumnMeta::Computed { ty: Some(t), .. }) => {
                assert!(ty(t), "{sql}: unexpected type {t:?}")
            }
            other => panic!("{sql}: unexpected column {other:?}"),
        }
        let parsed = core.parse_sql(&sql).expect("parse");
        let described = core
            .describe_parsed_in_session(&SessionState::default(), &parsed)
            .expect("describe");
        assert_eq!(described, Some(r.columns), "{sql}");
    }
    // 該当行の無い集計は NULL のまま。
    assert_eq!(
        table(&core, "SELECT sum(a / 2), avg(b / 2) FROM t WHERE id > 100"),
        "NULL,NULL"
    );
}

// tracked: #4647
#[test]
fn collecting_aggregates_and_inner_order_by_use_integer_division() {
    let (core, _g) = setup("sql4647-collect");
    let key = |a: i64| a / 2;
    // 内側の `ORDER BY` は `a / 2` の昇順、同じ組の中は `a` の降順（NULL は連結しない）。
    let mut order: Vec<i64> = A.iter().flatten().copied().collect();
    order.sort_unstable_by_key(|a| (key(*a), std::cmp::Reverse(*a)));
    let expected: Vec<String> = order.iter().map(i64::to_string).collect();
    assert_eq!(
        table(
            &core,
            "SELECT string_agg(CAST(a AS text), ',' ORDER BY a / 2, a DESC) FROM t"
        ),
        expected.join(",")
    );
    assert_eq!(
        table(
            &core,
            "SELECT string_agg(CAST(a / 2 AS text), ',' ORDER BY id) FROM t"
        ),
        "1,1,-1,2,0,0,0"
    );
    for (sql, value) in [
        (
            "SELECT json_agg(a / 2 ORDER BY id) FROM t",
            "[1, 1, -1, 2, 0, 0, 0, null]",
        ),
        ("SELECT bool_or(a / 2 = 2) FROM t", "true"),
        ("SELECT bool_or(a / 2 = 2.5) FROM t", "false"),
    ] {
        let r = query(&core, "t1", sql);
        let got = match &r.rows[0].cells[0] {
            Cell::Json(j) => j.to_string(),
            other => show(other),
        };
        assert_eq!(got, value, "{sql}");
    }
    for (expr, elem) in [("s + s", "SmallInt"), ("a / 2", "Integer")] {
        let r = query(&core, "t1", &format!("SELECT array_agg({expr}) FROM t"));
        let ty = format!("{:?}", r.columns);
        assert!(ty.contains(elem), "{expr}: {ty}");
    }
    // `bigint` の演算は 2^53 を超えると近似になるため、正確な値を要る配列の要素には使えない。
    let sql = "SELECT array_agg(b / 2) FROM t";
    assert_eq!(code(&core, "t1", sql), "0A000", "{sql}");
}

#[test]
fn window_aggregates_use_integer_division() {
    let (core, _g) = setup("sql4647-window");
    for (expr, expected) in [
        ("sum(a / 2)", "1|2|1|3|3|3|3|3"),
        ("sum(b / 2)", "1|2|1|3|3|3|3|3"),
        ("max(s + s)", "6|6|6|10|10|10|10|10"),
        ("count(*) FILTER (WHERE a / 2 = 1)", "1|2|2|2|2|2|2|2"),
    ] {
        let sql = format!("SELECT {expr} OVER (ORDER BY id) FROM t ORDER BY id");
        assert_eq!(table(&core, &sql), expected, "{sql}");
    }
    let r = query(
        &core,
        "t1",
        "SELECT sum(a / 2) OVER (ORDER BY id), avg(a / 2) OVER (ORDER BY id) FROM t",
    );
    let ty = format!("{:?}", r.columns);
    assert!(ty.contains("BigInt") && ty.contains("Numeric"), "{ty}");
}

/// numeric になった式引数の集計を、式の中で読む形は受理し続ける。
#[test]
fn expressions_over_numeric_aggregates_stay_accepted() {
    let (core, _g) = setup("sql4647-numeric-agg");
    for (sql, expected) in [
        ("SELECT count(*) FROM t HAVING sum(b * 2) / 4 > 3", "8"),
        ("SELECT count(*) FROM t HAVING avg(a * 2) / 2 > 1.5", ""),
        ("SELECT count(*) FROM t HAVING sum(b * 2) = 14", "8"),
        ("SELECT count(*) FROM t HAVING sum(b * 2) > avg(d)", "8"),
        (
            "SELECT CASE WHEN avg(a + 1) > 1 THEN 'y' ELSE 'n' END FROM t",
            "y",
        ),
        ("SELECT sum(b * 2) * avg(d) FROM t", "14"),
        ("SELECT sqrt(sum(b * 2) + 2) FROM t", "4"),
        // 疑似列 `id` の集計と組み合わせた式。
        (
            "SELECT count(*) FROM t HAVING sum(id) - 1 > sum(b * 2)",
            "8",
        ),
        (
            "SELECT n FROM t GROUP BY n ORDER BY sum(id) + sum(b * 2)",
            "0",
        ),
        (
            "SELECT n FROM t GROUP BY n ORDER BY sum(b * 2) * avg(d)",
            "0",
        ),
    ] {
        assert_eq!(table(&core, sql), expected, "{sql}");
    }
    assert_eq!(table(&core, "SELECT sum(b * 2) / 4 FROM t"), "3.5");
}

/// ゼロ除算は `22012`、型の範囲外は `22003`。応答に行の値を含めない。
#[test]
fn arithmetic_errors_have_fixed_messages() {
    let (core, _g) = setup("sql4647-errors");
    insert(&core, "t1", 20, Some(30123));
    for (sql, expected) in [
        ("SELECT id FROM t WHERE a / 0 = 1", "22012"),
        ("SELECT id FROM t WHERE 1 / (a - 30123) = 1", "22012"),
        ("SELECT id FROM t WHERE a % 0 = 1", "22012"),
        ("SELECT id FROM t WHERE a + 2147483647 > 0", "22003"),
        ("SELECT id FROM t WHERE s + s > 0", "22003"),
        ("UPDATE t SET n = 9 WHERE a + 2147483647 > 0", "22003"),
        ("DELETE FROM t WHERE a / 0 = 1", "22012"),
        ("SELECT sum(a * 2147483647) FROM t", "22003"),
        ("SELECT count(1 / (a - 30123)) FROM t", "22012"),
        (
            "SELECT sum(a * 2147483647) OVER (ORDER BY id) FROM t",
            "22003",
        ),
        (
            "SELECT count(*) FILTER (WHERE a + 2147483647 > 0) FROM t",
            "22003",
        ),
        (
            "SELECT array_agg(a ORDER BY a * 2147483647) FROM t",
            "22003",
        ),
    ] {
        let err = run(&core, "t1", sql).expect_err(sql);
        assert_eq!(err.wire_code(), expected, "{sql}");
        assert!(!err.client_message().contains("30123"), "{sql}");
    }
    // 失敗した書き込みは何も変えない。
    assert!(ids(&core, "n = 9").is_empty());
    assert_eq!(ids(&core, "id > 0").len(), A.len() + 1);
}

/// 他テナントの行だけがゼロ除算・範囲外になっても、読み取りと DML の結果も成否も変わらない（索引の作成は対象外。
/// [`index_creation_evaluates_rows_of_every_tenant`]）。
#[test]
fn rows_of_other_tenants_never_raise_arithmetic_errors() {
    let (core, _g) = setup("sql4647-tenant");
    ok(&core, "t1", "DELETE FROM t WHERE a = 0");
    let sqls = [
        "SELECT id FROM t WHERE 100 / a > 0 ORDER BY id",
        "SELECT id FROM t WHERE a + 2147483600 > 0 ORDER BY id",
        "SELECT sum(a + 2147483600) FROM t",
        "SELECT count(*) FILTER (WHERE a + 2147483600 > 0) FROM t",
        "SELECT n FROM t GROUP BY n HAVING max(a) + 2147483600 > 0",
        "SELECT sum(a + 2147483600) OVER (ORDER BY id) FROM t ORDER BY id",
    ];
    let snapshot = || -> Vec<String> { sqls.iter().map(|s| table(&core, s)).collect() };
    let before = snapshot();
    insert_foreign(&core, 40, 0);
    insert_foreign(&core, 41, 1000);
    // 以前の計算の索引（範囲外にならない）があっても、読み取りは自テナントの行だけで決まる。
    create_unrecorded(&core, "CREATE INDEX ix ON t ((a + 2147483600))").expect("float index");
    assert_eq!(snapshot(), before);
    ok(&core, "t1", "UPDATE t SET n = 1 WHERE a + 2147483600 > 0");
    ok(
        &core,
        "t1",
        "DELETE FROM t WHERE a + 2147483600 > 0 AND id = 1",
    );
    // 対照: 行を持つテナントでは同じ条件がエラーになる。
    let sql = "SELECT id FROM t WHERE a + 2147483600 > 0";
    assert_eq!(code(&core, "t2", sql), "22003", "{sql}");
}

/// 索引の作成は、別テナントの行の値が原因で失敗しうる（全テナントの既存行を評価するため。以前からの設計。
/// `docs/design/expression-index.md` D3）。計算の版には依らない。応答は固定の文言で、行の値もテナントも含まない。
#[test]
fn index_creation_evaluates_rows_of_every_tenant() {
    let (core, _g) = setup("sql4647-tenant-index");
    ok(&core, "t1", "DELETE FROM t WHERE a = 0");
    let division = "CREATE INDEX iz ON t ((100 / a))";
    let addition = "CREATE INDEX ix ON t ((a + 2147483600))";
    // 対照: 別テナントの行が入るまでは、同じ文が成功する。
    for (sql, name) in [(division, "iz"), (addition, "ix")] {
        ok(&core, "t1", sql);
        ok(&core, "t1", &format!("DROP INDEX {name}"));
    }
    insert_foreign(&core, 40, 0);
    insert_foreign(&core, 41, 1000);
    assert_eq!(
        create_unrecorded(&core, division),
        Err("22012".to_string()),
        "the previous arithmetic"
    );
    for (sql, expected) in [(division, "22012"), (addition, "22003")] {
        let e = run(&core, "t1", sql).expect_err(sql);
        assert_eq!(e.wire_code(), expected, "{sql}");
        let msg = e.client_message();
        assert!(
            !msg.contains("1000") && !msg.contains("214748") && !msg.contains("t2"),
            "{sql}: {msg}"
        );
    }
}

/// 他テナント `t2` の行（値は桁あふれ・ゼロ除算の種）を置く。
fn insert_foreign(core: &EngineCore, id: u64, a: i64) {
    ok(
        core,
        "t2",
        &format!("INSERT INTO t (id, embedding, a, n) VALUES ({id}, '[0.1,0.1]', {a}, 0)"),
    );
}

/// ポリシーが隠す行を条件が評価してエラーにならず、ポリシー自身は作ったときの計算で判定する。
#[test]
fn policies_run_before_conditions_and_keep_their_own_arithmetic() {
    let (core, _g) = setup("sql4647-policy");
    insert(&core, "t1", 20, Some(1000));
    ok(&core, "t1", "ALTER TABLE t ENABLE ROW LEVEL SECURITY");
    ok(&core, "t1", "ALTER TABLE t FORCE ROW LEVEL SECURITY");
    // 以前の版で作ったポリシーは浮動小数の計算のままで `a = 2` だけ、新しく作るポリシーは整数除算で `a = 3` も通す。
    let policy = "CREATE POLICY p ON t FOR ALL USING (a / 2 = 1)";
    create_unrecorded(&core, policy).expect("float policy");
    assert_eq!(ids(&core, "id > 0"), vec![2]);
    assert_eq!(ids(&core, "a / 2 = 1"), vec![2]);
    ok(&core, "t1", "DROP POLICY p ON t");
    ok(&core, "t1", policy);
    assert_eq!(ids(&core, "id > 0"), vec![1, 2]);
    assert_eq!(ids(&core, "a / 2 = 1"), vec![1, 2]);
    ok(&core, "t1", "DROP POLICY p ON t");
    ok(
        &core,
        "t1",
        "CREATE POLICY p ON t FOR ALL USING (a = 3 OR a = 2)",
    );
    // 見えない行（`a = 0`・`a = 1000`）はゼロ除算・範囲外の種だが、条件に届かない。
    for (cond, expected) in [
        ("100 / a > 0", vec![1, 2]),
        ("a + 2147483600 > 0", vec![1, 2]),
    ] {
        assert_eq!(ids(&core, cond), expected, "{cond}");
        for sql in [
            format!("SELECT count(*) FROM t WHERE {cond}"),
            format!("SELECT count(*) FILTER (WHERE {cond}) FROM t"),
        ] {
            assert_eq!(table(&core, &sql), "2", "{sql}");
        }
        ok(&core, "t1", &format!("UPDATE t SET n = n + 1 WHERE {cond}"));
    }
    assert_eq!(table(&core, "SELECT sum(100 / a) FROM t"), "83");
    assert_eq!(
        table(
            &core,
            "SELECT count(*) FROM t HAVING max(a) + 2147483600 > 0"
        ),
        "2"
    );
    ok(&core, "t1", "DELETE FROM t WHERE 100 / a = 33");
    ok(&core, "t1", "ALTER TABLE t DISABLE ROW LEVEL SECURITY");
    assert_eq!(ids(&core, "n = 2"), vec![2]);
    assert_eq!(ids(&core, "id > 0").len(), A.len());
}

/// 以前の版で作った `CHECK`・一意の式索引・部分索引（計算の版の記録が無い定義）は、作り直すまで以前の計算のまま。
#[test]
fn stored_definitions_keep_their_arithmetic() {
    let (core, _g) = setup("sql4647-stored");
    let recorded_as_float = |sql: &str| create_unrecorded(&core, sql).expect(sql);
    recorded_as_float("CREATE TABLE c (id int PRIMARY KEY, a int, CHECK (a / 2 = 1))");
    ok(&core, "t1", "INSERT INTO c VALUES (1, 2)");
    ok(
        &core,
        "t1",
        "CREATE TABLE u (id int PRIMARY KEY, a int, k int)",
    );
    recorded_as_float("CREATE UNIQUE INDEX ui ON u ((a / 2))");
    ok(
        &core,
        "t1",
        "CREATE TABLE p (id int PRIMARY KEY, a int, k int)",
    );
    recorded_as_float("CREATE UNIQUE INDEX pi ON p (k) WHERE a / 2 = 1");
    for sql in [
        "INSERT INTO u VALUES (1, 2, 7)",
        "INSERT INTO u VALUES (2, 3, 7)",
        "INSERT INTO p VALUES (1, 2, 7)",
        "INSERT INTO p VALUES (2, 3, 7)",
    ] {
        ok(&core, "t1", sql);
    }
    assert_eq!(code(&core, "t1", "INSERT INTO c VALUES (2, 3)"), "23514");
    assert_eq!(code(&core, "t1", "INSERT INTO u VALUES (3, 2, 7)"), "23505");
    assert_eq!(code(&core, "t1", "INSERT INTO p VALUES (3, 2, 7)"), "23505");
    // 索引と条件の計算が食い違っても、条件は全行を整数除算で評価する。
    for sql in [
        "SELECT id FROM u WHERE a / 2 = 1 ORDER BY id",
        "SELECT id FROM p WHERE a / 2 = 1 AND k = 7 ORDER BY id",
    ] {
        assert_eq!(table(&core, sql), "1|2", "{sql}");
    }
    // 競合の判定は索引の計算（`a = 3` は `a = 2` と競合しない）に従う。
    ok(
        &core,
        "t1",
        "INSERT INTO p VALUES (1, 9, 9) ON CONFLICT (id) DO NOTHING",
    );
    assert_eq!(table(&core, "SELECT a FROM p WHERE id = 1"), "2");
}

/// 新しく作る `CHECK`・一意の式索引・部分索引は、文の条件と同じ整数の計算（PostgreSQL 17 と同じ）で判定する。
#[test]
fn new_stored_definitions_use_integer_arithmetic() {
    let (core, _g) = setup("sql4647-stored-new");
    for sql in [
        "CREATE TABLE c (id int PRIMARY KEY, a int, CHECK (a / 2 = 1))",
        "INSERT INTO c VALUES (1, 2)",
        "INSERT INTO c VALUES (2, 3)",
        "CREATE TABLE u (id int PRIMARY KEY, a int, k int)",
        "CREATE UNIQUE INDEX ui ON u ((a / 2))",
        "INSERT INTO u VALUES (1, 2, 7)",
        "INSERT INTO u VALUES (3, 4, 7)",
        "CREATE TABLE p (id int PRIMARY KEY, a int, k int)",
        "CREATE UNIQUE INDEX pi ON p (k) WHERE a / 2 = 1",
        "INSERT INTO p VALUES (1, 2, 7)",
        "INSERT INTO p VALUES (3, 4, 7)",
    ] {
        ok(&core, "t1", sql);
    }
    for (sql, expected) in [
        ("INSERT INTO c VALUES (3, 4)", "23514"),
        ("UPDATE c SET a = 5 WHERE id = 1", "23514"),
        ("INSERT INTO u VALUES (2, 3, 7)", "23505"),
        ("INSERT INTO p VALUES (2, 3, 7)", "23505"),
    ] {
        assert_eq!(code(&core, "t1", sql), expected, "{sql}");
    }
    for sql in [
        "SELECT id FROM u WHERE a / 2 = 1 ORDER BY id",
        "SELECT id FROM p WHERE a / 2 = 1 AND k = 7 ORDER BY id",
    ] {
        assert_eq!(table(&core, sql), "1", "{sql}");
    }
    assert_eq!(table(&core, "SELECT id FROM c ORDER BY id"), "1|2");
}

/// 自動更新可能なビューの検査は、読み取りと同じ計算で行の可否を決める。
#[test]
fn view_check_option_agrees_with_reads_through_the_view() {
    let (core, _g) = setup("sql4647-check-option");
    ok(
        &core,
        "t1",
        "CREATE VIEW v AS SELECT id, embedding, a, n FROM t WHERE a / 2 = 1 WITH CHECK OPTION",
    );
    ok(&core, "t1", "UPDATE v SET a = 2 WHERE id = 1");
    ok(&core, "t1", "UPDATE v SET a = 3 WHERE id = 2");
    assert_eq!(
        code(&core, "t1", "UPDATE v SET a = 4 WHERE id = 1"),
        "44000"
    );
    assert_eq!(table(&core, "SELECT id, a FROM v ORDER BY id"), "1,2|2,3");
}

/// 同じ `OPERATION_ID` の再送は二重に適用せず、別の条件は別の内容として拒否する。
#[test]
fn replayed_operations_are_not_applied_twice() {
    let (core, _g) = setup("sql4647-replay");
    let sql = "UPDATE t SET n = n + 1 WHERE a / 2 = 1 USING OPERATION_ID 'op-4647'";
    ok(&core, "t1", sql);
    assert_eq!(code(&core, "t1", sql), "23505");
    for cond in ["a / 2.0 = 1", "a / 2e0 = 1", "a / 2 = 2"] {
        let other = sql.replace("a / 2 = 1", cond);
        assert_eq!(code(&core, "t1", &other), "22023", "{cond}");
    }
    assert_eq!(ids(&core, "n = 1"), vec![1, 2]);
}

/// 本体の最上位が `abs`・`greatest`・`least` の UDF の結果を、実引数の並びから整数とみなさない
/// （別の引数の型で除算すると、浮動小数の値を切り捨てる）。
#[test]
fn udf_bodies_do_not_borrow_the_type_of_another_argument() {
    let (core, _g) = setup("sql4647-udf-kind");
    // `CREATE FUNCTION` の定義はセッションに閉じるため、1 つのセッションで続けて実行する。
    let mut s = SessionState::default();
    s.allow_ddl();
    let mut exec = |sql: &str| {
        core.execute_sql_in_session(&ctx_for("t1"), &mut s, sql)
            .map_err(|e| e.wire_code().to_string())
    };
    for sql in [
        "CREATE TABLE w (id int PRIMARY KEY, a int, d double precision)",
        "INSERT INTO w VALUES (1, 3, 4.0), (2, 5, 3.0), (3, 7, 1.5), (4, 9, NULL)",
        "CREATE FUNCTION dist(x, y) AS abs(y - x)",
        "CREATE FUNCTION hi(x, y) AS greatest(y * 0.5, x * 0.5)",
        "CREATE FUNCTION lo(x, y) AS least(y * 0.5, x * 0.5)",
        "CREATE FUNCTION mag(x) AS abs(x)",
        "CREATE FUNCTION rdist(x int, y double precision) RETURNS double precision AS abs(y - x)",
        "CREATE FUNCTION rmag(x int) RETURNS int AS abs(x)",
        "CREATE FUNCTION outer_dist(x, y) AS dist(x, y)",
    ] {
        exec(sql).unwrap_or_else(|e| panic!("{sql:?} should succeed: {e}"));
    }
    let mut wrong = Vec::new();
    for (sql, expected) in [
        (
            "SELECT dist(1, d) / 2 FROM w ORDER BY id",
            "1.5|1|0.25|NULL",
        ),
        ("SELECT dist(1, d) FROM w ORDER BY id", "3|2|0.5|NULL"),
        (
            "SELECT hi(CAST(a AS int), 1) / 2 FROM w ORDER BY id",
            "0.75|1.25|1.75|2.25",
        ),
        (
            "SELECT lo(CAST(a AS int), 9) / 2 FROM w ORDER BY id",
            "0.75|1.25|1.75|2.25",
        ),
        (
            "SELECT rdist(1, d) / 2 FROM w ORDER BY id",
            "1.5|1|0.25|NULL",
        ),
        // 呼び出しを包む式と、UDF から呼ぶ UDF。
        (
            "SELECT coalesce(dist(1, d), 0) / 2 FROM w ORDER BY id",
            "1.5|1|0.25|0",
        ),
        (
            "SELECT greatest(dist(1, d), 0) / 2 FROM w ORDER BY id",
            "1.5|1|0.25|0",
        ),
        ("SELECT abs(dist(1, d)) / 2 FROM w WHERE id = 1", "1.5"),
        ("SELECT outer_dist(1, d) / 2 FROM w WHERE id = 1", "1.5"),
        // `%` の被演算子は整数と証明できるものだけ。
        ("SELECT mag(a) % 2 FROM w ORDER BY id", "1|1|1|1"),
        ("SELECT dist(1, d) % 2 FROM w ORDER BY id", "42883"),
        (
            "SELECT hi(CAST(a AS int), 1) % 2 FROM w ORDER BY id",
            "42883",
        ),
        // 本体が整数の列そのものの絶対値なら整数のまま。
        ("SELECT mag(a) / 2 FROM w ORDER BY id", "1|2|3|4"),
        ("SELECT rmag(a) / 2 FROM w ORDER BY id", "1|2|3|4"),
        ("SELECT id FROM w WHERE dist(1, d) / 2 = 1 ORDER BY id", "2"),
        (
            "SELECT id FROM w WHERE dist(1, d) / 2 = 1.5 ORDER BY id",
            "1",
        ),
        (
            "SELECT id FROM w WHERE hi(CAST(a AS int), 1) / 2 = 0.75 ORDER BY id",
            "1",
        ),
        (
            "SELECT id FROM w WHERE lo(CAST(a AS int), 9) / 2 > 1.5 ORDER BY id",
            "3|4",
        ),
        (
            "SELECT id FROM w WHERE rdist(1, d) / 2 = 1.5 ORDER BY id",
            "1",
        ),
        ("SELECT id FROM w WHERE rmag(a) / 2 = 1 ORDER BY id", "1"),
        ("SELECT sum(dist(1, d)) FROM w", "5.5"),
        ("SELECT avg(dist(1, d) / 2) * 3 FROM w", "2.75"),
        ("SELECT sum(hi(CAST(a AS int), 1)) FROM w", "12"),
        (
            "SELECT count(*) FROM w HAVING sum(dist(1, d)) / 2 > 2.7",
            "4",
        ),
        (
            "SELECT count(*) FROM w HAVING dist(1, sum(d)) / 2 > 3.7",
            "4",
        ),
        ("SELECT count(*) FROM w HAVING lo(9, max(a)) / 2 > 2.2", "4"),
    ] {
        let got = match exec(sql) {
            Ok(SqlOutcome::Query(r)) => rows_text(&r),
            Ok(other) => format!("{other:?}"),
            Err(code) => code,
        };
        if got != expected {
            wrong.push(format!("{sql}: got {got}, want {expected}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    exec("DELETE FROM w WHERE dist(1, d) / 2 = 1").expect("delete");
    assert_eq!(table(&core, "SELECT id FROM w ORDER BY id"), "1|3|4");
    exec("UPDATE w SET a = 0 WHERE hi(CAST(a AS int), 1) / 2 = 0.75").expect("update");
    assert_eq!(
        table(&core, "SELECT id, a FROM w ORDER BY id"),
        "1,0|3,7|4,9"
    );
}

/// 1 つのセッションで `setup` を実行し、`cases` の結果（失敗はエラーコード）を照合する。
fn check_in_session(core: &EngineCore, setup: &[&str], cases: &[(&str, &str)]) {
    let mut s = SessionState::default();
    s.allow_ddl();
    let mut exec = |sql: &str| {
        core.execute_sql_in_session(&ctx_for("t1"), &mut s, sql)
            .map_err(|e| e.wire_code().to_string())
    };
    for sql in setup {
        exec(sql).unwrap_or_else(|e| panic!("{sql:?} should succeed: {e}"));
    }
    let mut wrong = Vec::new();
    for (sql, expected) in cases {
        let got = match exec(sql) {
            Ok(SqlOutcome::Query(r)) => rows_text(&r),
            Ok(_) => "ok".to_string(),
            Err(code) => code,
        };
        if got != *expected {
            wrong.push(format!("{sql}: got {got}, want {expected}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// 条件・集計の引数での UDF の結果は `RETURNS` の宣言型、宣言が無ければ倍精度。引数・戻り値の値を
/// 変えない型変換は展開後の式に残らないため、列の型から整数とみなさない（`a = 3` の `f(a) / 2` は 1.5）。
#[test]
fn udf_results_use_the_declared_type_or_double() {
    let (core, _g) = setup("sql4647-udf-declared");
    let setup = [
        "CREATE TABLE w (id int PRIMARY KEY, a int, r real)",
        "INSERT INTO w VALUES (1, 3, 3), (2, 2, 2), (3, 9, 9)",
        "CREATE FUNCTION mag(x) AS abs(x)",
        "CREATE FUNCTION f(x double precision) AS x",
        "CREATE FUNCTION fr(x real) AS x",
        "CREATE FUNCTION i(x int) AS x",
        "CREATE FUNCTION r(x int) RETURNS double precision AS x",
        "CREATE FUNCTION rr(x int) RETURNS real AS x",
        "CREATE FUNCTION ri(x int) RETURNS int AS x",
        "CREATE FUNCTION rb(x int) RETURNS bigint AS abs(x)",
        "CREATE FUNCTION nested(x int) RETURNS double precision AS ri(x)",
        "CREATE FUNCTION gap(x, y) AS abs(1 - x)",
    ];
    let mut cases = Vec::new();
    // 倍精度・単精度として割る呼び出しと、整数として割る呼び出し。
    for (call, integer) in [
        ("mag(CAST(a AS double precision))", false),
        ("mag(CAST(a AS real))", false),
        ("mag(a)", false),
        ("mag(r)", false),
        ("f(a)", false),
        ("f(r)", false),
        ("fr(a)", false),
        ("i(a)", false),
        ("r(a)", false),
        ("rr(a)", false),
        ("nested(a)", false),
        ("f(ri(a))", false),
        ("f(f(a))", false),
        ("i(i(a))", false),
        ("coalesce(r(a), 0)", false),
        ("abs(f(a))", false),
        ("ri(a)", true),
        ("rb(a)", true),
        ("ri(ri(a))", true),
        ("ri(i(a))", true),
        ("greatest(ri(a), 0)", true),
    ] {
        let (rows, sum, big) = if integer {
            ("1|2", "6", "3")
        } else {
            ("2", "7", "3")
        };
        let filtered = if integer { "2" } else { "1" };
        cases.extend([
            (
                format!("SELECT id FROM w WHERE {call} / 2 = 1 ORDER BY id"),
                rows,
            ),
            (format!("SELECT sum({call} / 2) FROM w"), sum),
            (
                format!("SELECT count(*) FILTER (WHERE {call} / 2 = 1) FROM w"),
                filtered,
            ),
            (
                format!("SELECT count(*) FROM w HAVING sum({call} / 2) = {sum}"),
                big,
            ),
        ]);
    }
    for (sql, expected) in [
        (
            "SELECT id FROM w GROUP BY id HAVING f(max(a)) / 2 = 1.5",
            "1",
        ),
        (
            "SELECT id FROM w GROUP BY id HAVING r(max(a)) / 2 = 1.5",
            "1",
        ),
        (
            "SELECT id FROM w GROUP BY id HAVING ri(max(a)) / 2 = 1 ORDER BY id",
            "1|2",
        ),
        // 算術の計算を決めない位置（変換）では、展開後の種別で受理する。
        (
            "SELECT id FROM w WHERE CAST(f(a) AS text) = '3' OR CAST(i(a) AS int) = 2 ORDER BY id",
            "1|2",
        ),
        (
            "SELECT string_agg(CAST(f(a) AS text), ',' ORDER BY id) FROM w",
            "3,2,9",
        ),
        (
            "SELECT id FROM w WHERE CAST(f(a) AS int) / 2 = 1 ORDER BY id",
            "1|2",
        ),
        ("SELECT sum(CAST(r(a) AS bigint)) FROM w", "14"),
        ("SELECT id FROM w WHERE f(a) % 2 = 1 ORDER BY id", "1|3"),
        ("SELECT id FROM w WHERE (f(a) / 2) % 2 = 1", "42883"),
        // 投影の計算はこれまでどおり。
        (
            "SELECT mag(CAST(a AS double precision)) / 2 FROM w ORDER BY id",
            "1.5|1|4.5",
        ),
        ("SELECT mag(a) / 2 FROM w ORDER BY id", "1|1|4"),
        (
            "SELECT gap(CAST(r AS int), 1) / 2 FROM w ORDER BY id",
            "1|0|4",
        ),
        (
            "SELECT gap(CAST(r AS int), 1) % 2 FROM w ORDER BY id",
            "0|1|0",
        ),
        // 整数でない行を整数の除算で選ばない。
        ("DELETE FROM w WHERE f(a) / 2 = 1", "ok"),
        ("SELECT id FROM w ORDER BY id", "1|3"),
        ("UPDATE w SET r = 0 WHERE r(a) / 2 = 1.5", "ok"),
        (
            "DELETE FROM w WHERE mag(CAST(a AS double precision)) / 2 = 4",
            "ok",
        ),
        ("SELECT id, r FROM w ORDER BY id", "1,0|3,9"),
    ] {
        cases.push((sql.to_string(), expected));
    }
    let cases: Vec<(&str, &str)> = cases.iter().map(|(q, e)| (q.as_str(), *e)).collect();
    check_in_session(&core, &setup, &cases);
}

/// 式引数の集計を読む式は、普通の大きさの値で桁あふれにならず、比較・条件式・関数に使える。整数の
/// 計算にするのは `sum`・`min`・`max` を読む式だけ。
#[test]
fn expressions_over_expression_aggregates_do_not_overflow_or_reject() {
    let (core, _g) = setup("sql4647-agg-exprs");
    let setup = [
        "CREATE TABLE q (id int PRIMARY KEY, g int, a int, b bigint)",
        "INSERT INTO q VALUES (1, 1, 5000, 5000), (2, 1, 5000, 5000), (3, 1, 5000, 5000), \
         (4, 2, 3, 3), (5, 2, 4, 4)",
    ];
    let mut cases = Vec::new();
    for (expr, value) in [
        ("avg(a + 0) * avg(a + 0)", "25000000"),
        ("avg(a + 0) * avg(a + 0) * avg(a + 0)", "125000000000"),
        ("avg(a + 0) / avg(a + 0) / avg(a + 0)", "0.0002"),
        ("sum(b + 0) * sum(b + 0) * sum(b + 0)", "3375000000000"),
        ("variance(a + 0) * avg(a + 0)", "0"),
        ("nullif(sum(b + 0), NULL)", "15000"),
        ("nullif(avg(a + 0), NULL)", "5000"),
        ("nullif(NULL, avg(a + 0))", "NULL"),
        ("coalesce(sum(b + 0), 0)", "15000"),
        ("coalesce(avg(a + 0), 0.5)", "5000"),
        ("greatest(avg(a + 0), sum(b + 0))", "15000"),
        ("least(avg(a + 0), 1.5)", "1.5"),
        ("CASE WHEN sum(b + 0) < 1e300 THEN 1 ELSE 0 END", "1"),
        (
            "CASE WHEN avg(a + 0) > 10 THEN avg(a + 0) ELSE 0 END",
            "5000",
        ),
        // 整数の式の `sum`・`min`・`max` は整数、`avg` は浮動小数と同じ除算。
        ("sum(a / 3) / 4", "1249"),
        ("max(a / 3) / 5", "333"),
        ("avg(a / 3) / 5", "333.2"),
        ("sum(a / 3) * 0.5", "2499"),
    ] {
        for sql in [
            format!("SELECT {expr} FROM q WHERE g = 1"),
            format!("SELECT {expr} FROM q WHERE g = 1 GROUP BY g HAVING count(*) = 3"),
            format!("SELECT {expr} FROM q WHERE g = 1 GROUP BY g ORDER BY {expr}, 1"),
        ] {
            cases.push((sql, value));
        }
    }
    for (cond, groups) in [
        ("avg(a + 0) * avg(a + 0) > 10", "1|2"),
        ("avg(a + 0) * avg(a + 0) * avg(a + 0) > 1000", "1"),
        ("sum(b + 0) = 7", "2"),
        ("sum(a / 2) = 3", "2"),
        ("sum(a / 2) / 2 = 1", "2"),
        ("avg(a / 2) = 1.5", "2"),
    ] {
        cases.push((
            format!("SELECT g FROM q GROUP BY g HAVING {cond} ORDER BY g"),
            groups,
        ));
    }
    // 返す列と式で同じ集計を使っても、返す列の型は変わらない。
    cases.push((
        "SELECT avg(a + 0), avg(a + 0) * 2, sum(a / 3), sum(a / 3) / 4 FROM q WHERE g = 1"
            .to_string(),
        "5000.0000000000000000,10000,4998,1249",
    ));
    let cases: Vec<(&str, &str)> = cases.iter().map(|(q, e)| (q.as_str(), *e)).collect();
    check_in_session(&core, &setup, &cases);
}

/// 結果の列へそのまま出ない集計（集合演算の枝・再帰 CTE・ほかの文の元）は、以前と同じ値と型のまま受理される。
#[test]
fn expression_aggregates_stay_double_where_other_columns_depend_on_them() {
    let (core, _g) = setup("sql4647-agg-double");
    let setup = [
        "CREATE TABLE q (id int PRIMARY KEY, g int, a int, d double precision)",
        "INSERT INTO q VALUES (1, 1, 3, 0.25), (2, 1, 5, 1.5)",
        "CREATE TABLE sink (id int PRIMARY KEY, v double precision, n bigint)",
        "INSERT INTO sink VALUES (1, 0, 0)",
    ];
    check_in_session(
        &core,
        &setup,
        &[
            (
                "SELECT sum(a / 2) FROM q UNION ALL SELECT d FROM q WHERE id = 1",
                "4|0.25",
            ),
            (
                "SELECT d FROM q WHERE id = 1 UNION SELECT avg(a + 0) FROM q ORDER BY 1",
                "0.25|4",
            ),
            (
                "WITH RECURSIVE r(s) AS (SELECT avg(a + 0) FROM q UNION ALL \
                 SELECT s + 0.5 FROM r WHERE s < 5) SELECT s FROM r ORDER BY s",
                "4|4.5|5",
            ),
            (
                "CREATE TABLE made AS SELECT g, avg(a + 0) AS v, sum(a + 0) AS s FROM q GROUP BY g",
                "ok",
            ),
            ("INSERT INTO made VALUES (2, 1.5, 1.5)", "ok"),
            (
                "SELECT v / 8, s / 16, v * v FROM made ORDER BY g",
                "0.5,0.5,16|0.1875,0.09375,2.25",
            ),
            ("UPDATE made SET v = v / 8 WHERE v > 1.75", "ok"),
            (
                "INSERT INTO sink SELECT g + 1, avg(a / 2), avg(a / 2) FROM q GROUP BY g",
                "ok",
            ),
            (
                "MERGE INTO sink USING (SELECT g, avg(a / 2) AS x FROM q GROUP BY g) s \
                 ON sink.id = s.g WHEN MATCHED THEN UPDATE SET v = s.x",
                "ok",
            ),
            // `a / 2` も以前と同じ倍精度の除算（1.5 と 2.5 の平均は 2）。
            ("SELECT id, v, n FROM sink ORDER BY id", "1,2,0|2,2,2"),
        ],
    );
}

/// `bigint` の演算は 2^53 を超えても続けられ、その値を割っても商がずれない。範囲外だけが `22003`。
#[test]
fn bigint_arithmetic_beyond_the_exact_double_range() {
    let (core, _g) = setup("sql4647-bigint");
    let setup = [
        "CREATE TABLE q (id int PRIMARY KEY, b bigint)",
        "INSERT INTO q VALUES (1, 3000000000), (2, 2000000001), (3, 7)",
    ];
    let mut cases = vec![
        (
            "SELECT id FROM q WHERE b * b > 50 ORDER BY id".to_string(),
            "1|2",
        ),
        (
            "SELECT sum(b * b) FROM q WHERE id = 1".to_string(),
            "9000000000000000000",
        ),
        ("SELECT id FROM q WHERE b * b * 2 > 0".to_string(), "22003"),
        (
            "SELECT id FROM q WHERE id = 3 AND b * b / 2 = 24".to_string(),
            "3",
        ),
    ];
    for expr in [
        "b * b / b",
        "b * b / b * b / b",
        "abs(b * b) / b",
        "coalesce(b * b, 0) / b",
        "greatest(b * b, 1) / b",
        "CASE WHEN id < 3 THEN b * b ELSE b END / b",
        "(b * b - 1 + 1) / b",
    ] {
        cases.push((
            format!("SELECT id FROM q WHERE id < 3 AND {expr} = b ORDER BY id"),
            "1|2",
        ));
        cases.push((
            format!("SELECT max({expr}) FROM q WHERE id = 2"),
            "2000000001",
        ));
    }
    let cases: Vec<(&str, &str)> = cases.iter().map(|(q, e)| (q.as_str(), *e)).collect();
    check_in_session(&core, &setup, &cases);
}

/// 派生表・CTE・部分クエリの中の集計は、外側の式が列の型を前提にするので以前と同じ値と型のまま使える。
/// 最上位の文の結果の列だけが PostgreSQL と同じ型になる。
#[test]
fn aggregates_inside_nested_queries_stay_usable_in_outer_expressions() {
    let (core, _g) = setup("sql4647-nested");
    let setup = [
        "CREATE TABLE q (id int PRIMARY KEY, g int, a int, d double precision)",
        "INSERT INTO q VALUES (1, 1, 3, 1.5), (2, 1, 2, 2), (3, 2, -3, 1), (4, 2, 8, 5), (5, 3, 7, 7)",
        "CREATE TABLE oa (id int PRIMARY KEY, k int, v int)",
        "CREATE TABLE ob (id int PRIMARY KEY, aid int, v int)",
        "INSERT INTO oa VALUES (1, 1, 2), (2, 2, 1)",
        "INSERT INTO ob VALUES (1, 1, 2), (2, 1, 3), (3, 2, 1)",
        "CREATE FUNCTION mean() RETURNS double precision LANGUAGE sql \
         AS $f$ SELECT avg(a + 0) FROM q $f$",
    ];
    let mut cases: Vec<(String, &str)> = Vec::new();
    for (agg, half, above) in [
        ("avg(a + 0)", "1|2|3", "1"),
        ("variance(a + 0)", "2", "2"),
        ("sum(a + 0)", "1|2|3", "1"),
    ] {
        let body = format!("SELECT g, {agg} AS m, max(d) AS x FROM q GROUP BY g");
        for (cond, groups) in [("m / 2 > 1", half), ("m > x", above)] {
            cases.push((
                format!("SELECT g FROM ({body}) s WHERE {cond} ORDER BY g"),
                groups,
            ));
            cases.push((
                format!("WITH c AS ({body}) SELECT g FROM c WHERE {cond} ORDER BY g"),
                groups,
            ));
        }
    }
    let correlated = "(SELECT avg(b.v + 0) FROM ob b WHERE b.aid = a.k)";
    for (sql, expected) in [
        (
            "WITH c AS (SELECT id, d, avg(a + 0) OVER () AS m FROM q) \
             SELECT id FROM c WHERE m > d ORDER BY id"
                .to_string(),
            "1|2|3",
        ),
        (
            format!("SELECT id, v + {correlated} FROM oa a ORDER BY id"),
            "1,4.5|2,2",
        ),
        (
            format!("SELECT id FROM oa a WHERE v + 1 > {correlated} ORDER BY id"),
            "1|2",
        ),
        ("SELECT mean()".to_string(), "3.4"),
    ] {
        cases.push((sql, expected));
    }
    let cases: Vec<(&str, &str)> = cases.iter().map(|(q, e)| (q.as_str(), *e)).collect();
    check_in_session(&core, &setup, &cases);
}

/// 一時表へ振り分けた文の結果の列も、永続の表と同じ計算にする。
#[test]
fn temporary_tables_use_the_same_arithmetic() {
    let (core, _g) = setup("sql4647-temp");
    let setup = [
        "CREATE TEMP TABLE tt (id int PRIMARY KEY, a int)",
        "INSERT INTO tt VALUES (1, 3), (2, 5)",
    ];
    check_in_session(
        &core,
        &setup,
        &[
            ("SELECT sum(a / 2) FROM tt", "3"),
            (
                "SELECT id, sum(a / 2) OVER (ORDER BY id) FROM tt ORDER BY id",
                "1,1|2,3",
            ),
        ],
    );
}

/// `HAVING` の比較は辺ごとに計算を決めるので、投影に書いた同じ式と同じ値で判定する。
#[test]
fn having_sides_are_evaluated_like_the_same_projection() {
    let (core, _g) = setup("sql4647-having-sides");
    let setup = [
        "CREATE TABLE h (id int PRIMARY KEY, a int)",
        "INSERT INTO h VALUES (1, 1), (2, 2)",
    ];
    check_in_session(
        &core,
        &setup,
        &[
            ("SELECT sum(a + 0) / 2 FROM h", "1"),
            (
                "SELECT sum(a + 0) / 2 FROM h HAVING sum(a + 0) / 2 > 1 * 1",
                "",
            ),
            (
                "SELECT sum(a + 0) / 2 FROM h HAVING 1 * 1 < sum(a + 0) / 2",
                "",
            ),
            (
                "SELECT sum(a + 0) / 2 FROM h HAVING sum(a + 0) / 2 = 1 * 1",
                "1",
            ),
            (
                "SELECT count(*) FROM h HAVING sum(a + 0) / 2 < avg(a + 0)",
                "2",
            ),
        ],
    );
}

/// `CREATE TABLE AS` の集計の内側の `ORDER BY` は、値と同じく以前の計算のまま並べる。
#[test]
fn inner_order_by_keeps_its_order_in_create_table_as() {
    let (core, _g) = setup("sql4647-ctas-order");
    let setup = [
        "CREATE TABLE y (id int PRIMARY KEY, a int, n text)",
        "INSERT INTO y VALUES (1, 2, 'two'), (2, 3, 'three'), (3, 1, 'one'), (4, 0, 'zero')",
        "CREATE TABLE made AS SELECT string_agg(n, ',' ORDER BY a / 2, a DESC) AS s FROM y",
    ];
    check_in_session(
        &core,
        &setup,
        &[
            ("SELECT s FROM made", "zero,one,two,three"),
            (
                "SELECT string_agg(n, ',' ORDER BY a / 2, a DESC) FROM y",
                "one,zero,three,two",
            ),
        ],
    );
}

/// 整数と宣言されていない UDF の結果を、整数だけを受ける演算や関数へ新しく渡せるようにしない。
// tracked: #4647
#[test]
fn undeclared_or_floating_udf_results_are_not_newly_accepted() {
    let (core, _g) = setup("sql4647-udf-rejections");
    let setup = [
        "CREATE TABLE w (id int PRIMARY KEY, a int)",
        "INSERT INTO w VALUES (1, 1), (2, 2)",
        "CREATE FUNCTION r(x int) RETURNS double precision AS x",
        "CREATE FUNCTION c(x) AS CAST(x AS double precision)",
        "CREATE FUNCTION f(x double precision) AS x",
    ];
    check_in_session(
        &core,
        &setup,
        &[
            ("SELECT max(a) FROM w HAVING r(max(a)) % 2 = 0", "42883"),
            ("SELECT max(a) FROM w HAVING mod(r(max(a)), 2) = 0", "42883"),
            (
                "SELECT max(a) FROM w HAVING round(r(max(a)), 0) = 2",
                "42883",
            ),
            // 除算は PostgreSQL も受理する。
            ("SELECT max(a) FROM w HAVING r(max(a)) / 2 = 1", "2"),
            ("SELECT id FROM w WHERE r(a + 0) % 2 = 1", "0A000"),
            ("SELECT id FROM w WHERE mod(r(a + 0), 2) = 1", "0A000"),
            ("SELECT array_agg(r(a) % 2) FROM w", "0A000"),
            ("SELECT id FROM w WHERE c(a / 2) / 2 = 1", "0A000"),
            ("SELECT id FROM w WHERE f(a + 0) / 2 = 1", "0A000"),
        ],
    );
}
