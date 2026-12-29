//! 条件・集計の引数に書いた整数どうしの算術を整数のまま計算する結合テスト
//! （Issue #4647。ポインタ: SQL-24・SQL-42・SQL-57・SQL-58・RLS-7・RLS-13）。
//!
//! 期待値は Rust の整数演算（除算は 0 方向の切り捨て）で本実装と独立に作るか、PostgreSQL 17 の実測
//! （`scripts/pg17_compare/integer_arith_conditions/`）を写す。保存される定義（`CHECK`・索引・ポリシー）の
//! 計算が変わっていないことも固定する。

use engine::catalog::{ColumnDef, ColumnType, TableSchema};
use engine::core::EngineCore;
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

/// 成功なら結果、失敗ならエラーコード（複数の文の差をまとめて示す試験で使う）。
fn outcome_text(core: &EngineCore, sql: &str) -> String {
    match run(core, "t1", sql) {
        Ok(SqlOutcome::Query(r)) => rows_text(&r),
        Ok(other) => format!("{other:?}"),
        Err(e) => e.wire_code().to_string(),
    }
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

/// 集計の値と、公告する型（PostgreSQL 17 の実測）。Describe と実行の列も一致する。
#[test]
fn aggregate_arguments_have_postgres_types_and_values() {
    let (core, _g) = setup("sql4647-agg");
    let numeric = |c: &ColumnType| matches!(c, ColumnType::Numeric { .. });
    let bigint = |c: &ColumnType| *c == ColumnType::BigInt;
    let int = |c: &ColumnType| *c == ColumnType::Integer;
    let small = |c: &ColumnType| *c == ColumnType::SmallInt;
    let real = |c: &ColumnType| *c == ColumnType::Real;
    let double = |c: &ColumnType| *c == ColumnType::Double;
    type TypeCheck<'a> = &'a dyn Fn(&ColumnType) -> bool;
    let cases: [(&str, &str, TypeCheck<'_>); 28] = [
        ("sum(a / 2)", "3", &bigint),
        ("sum(b / 2)", "3", &numeric),
        ("sum(s + s)", "14", &bigint),
        ("sum(f + f)", "14", &real),
        ("sum(d / 2)", "3.5", &double),
        ("avg(a / 2)", "0.42857142857142857143", &numeric),
        ("avg(b / 2)", "0.42857142857142857143", &numeric),
        ("avg(f + f)", "2", &double),
        ("min(a / 2)", "-1", &int),
        ("max(a / 2)", "2", &int),
        ("min(b / 2)", "-1", &bigint),
        ("max(s + s)", "10", &small),
        ("max(f + f)", "10", &real),
        ("max(d / 2)", "2.5", &double),
        ("count(a / 2)", "7", &bigint),
        ("count(DISTINCT a / 2)", "4", &bigint),
        ("sum(DISTINCT a / 2)", "2", &bigint),
        ("avg(DISTINCT a / 2)", "0.50000000000000000000", &numeric),
        ("sum(DISTINCT b / 2)", "2", &numeric),
        ("variance(a / 2)", "0.95238095238095238095", &numeric),
        ("var_pop(b / 2)", "0.81632653061224489796", &numeric),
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
    for (expr, elem) in [
        ("s + s", "SmallInt"),
        ("a / 2", "Integer"),
        ("b / 2", "BigInt"),
    ] {
        let r = query(&core, "t1", &format!("SELECT array_agg({expr}) FROM t"));
        let ty = format!("{:?}", r.columns);
        assert!(ty.contains(elem), "{expr}: {ty}");
    }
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
    // 投影だけで使う形は PostgreSQL と同じ numeric。
    let r = query(&core, "t1", "SELECT sum(b * 2) / 4 FROM t");
    assert_eq!(show(&r.rows[0].cells[0]), "3.5000000000000000");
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

/// 他テナントの行だけがゼロ除算・範囲外になっても、結果も成否も変わらない。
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
    ok(&core, "t1", "CREATE INDEX ix ON t ((a + 2147483600))");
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

/// 他テナント `t2` の行（値は桁あふれ・ゼロ除算の種）を置く。
fn insert_foreign(core: &EngineCore, id: u64, a: i64) {
    ok(
        core,
        "t2",
        &format!("INSERT INTO t (id, embedding, a, n) VALUES ({id}, '[0.1,0.1]', {a}, 0)"),
    );
}

/// ポリシーが隠す行を条件が評価してエラーにならず、ポリシー自身の計算は変わらない。
#[test]
fn policies_run_before_conditions_and_keep_their_own_arithmetic() {
    let (core, _g) = setup("sql4647-policy");
    insert(&core, "t1", 20, Some(1000));
    ok(&core, "t1", "ALTER TABLE t ENABLE ROW LEVEL SECURITY");
    ok(&core, "t1", "ALTER TABLE t FORCE ROW LEVEL SECURITY");
    // 浮動小数の計算では `a = 2` だけ、整数除算なら `a = 3` も通る。
    ok(
        &core,
        "t1",
        "CREATE POLICY p ON t FOR ALL USING (a / 2 = 1)",
    );
    assert_eq!(ids(&core, "id > 0"), vec![2]);
    assert_eq!(ids(&core, "a / 2 = 1"), vec![2]);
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

/// `CHECK`・一意の式索引・部分索引・UDF の本体は、これまでの計算のまま。
/// tracked: #4647
#[test]
fn stored_definitions_keep_their_arithmetic() {
    let (core, _g) = setup("sql4647-stored");
    for sql in [
        "CREATE TABLE c (id int PRIMARY KEY, a int, CHECK (a / 2 = 1))",
        "INSERT INTO c VALUES (1, 2)",
        "CREATE TABLE u (id int PRIMARY KEY, a int, k int)",
        "CREATE UNIQUE INDEX ui ON u ((a / 2))",
        "INSERT INTO u VALUES (1, 2, 7)",
        "INSERT INTO u VALUES (2, 3, 7)",
        "CREATE TABLE p (id int PRIMARY KEY, a int, k int)",
        "CREATE UNIQUE INDEX pi ON p (k) WHERE a / 2 = 1",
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

/// UDF 呼び出しの結果の型は展開後の本体だけから決める。実引数の並びから決めると、本体の最上位が
/// `abs`・`greatest`・`least` のとき、別の引数の型で除算して浮動小数の値を切り捨てる。
#[test]
fn udf_results_take_their_type_from_the_expanded_body() {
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

/// 2^53 と 2^53 + 1 になる 2 つのグループ。倍精度では同じ値になる。
fn setup_wide_sums(label: &str) -> (EngineCore, CleanupGuard) {
    let (core, g) = setup(label);
    for sql in [
        "CREATE TABLE k (id int PRIMARY KEY, g int, b bigint, d double precision)",
        "INSERT INTO k VALUES (1, 1, 9007199254740991, 1.5), (2, 1, 2, 1.5), \
         (3, 2, 9007199254740991, 2.5), (4, 2, 1, 2.5)",
    ] {
        ok(&core, "t1", sql);
    }
    (core, g)
}

/// numeric を返す集計の式は、並べ替えも比較も倍精度へ丸めずに行う。
#[test]
fn numeric_group_expressions_compare_without_rounding() {
    let (core, _g) = setup_wide_sums("sql4647-wide-sums");
    let mut wrong = Vec::new();
    let mut check = |sql: &str, got: String, expected: &str| {
        if got != expected {
            wrong.push(format!("{sql}: got {got}, want {expected}"));
        }
    };
    for key in ["2", "sum(b + 0) + 0", "sum(b + 0) * 1 - 5"] {
        for (dir, expected) in [("", "2|1"), (" DESC", "1|2")] {
            let sql =
                format!("SELECT g, sum(b + 0) + 0 AS s FROM k GROUP BY g ORDER BY {key}{dir}");
            let got = table(&core, &sql);
            let groups: Vec<&str> = got.split('|').map(|r| &r[..1]).collect();
            check(&sql, groups.join("|"), expected);
        }
    }
    for (having, expected) in [
        ("sum(b + 0) > 9007199254740992", "1"),
        ("sum(b + 0) + 0 > 9007199254740992", "1"),
        ("sum(b + 0) + 0 = 9007199254740993", "1"),
        ("9007199254740993 = sum(b + 0) + 0", "1"),
        ("sum(b + 0) = '9007199254740993'", "1"),
        ("sum(b + 0) - 9007199254740992 > 0", "1"),
        ("sum(b + 0) > max(b) + 1", "1"),
        ("sum(b + 0) / 2 > 4503599627370496", "1"),
        ("abs(sum(b + 0)) > 9007199254740992", "1"),
        ("greatest(sum(b + 0), 0) > 9007199254740992", "1"),
        ("nullif(sum(b + 0), 9007199254740992) > 0", "1"),
        ("coalesce(sum(b + 0), 0) > 9007199254740992", "1"),
        (
            "CASE WHEN sum(b + 0) > 9007199254740992 THEN 1.5 ELSE max(d) END = 1.5",
            "1",
        ),
        (
            "least(sum(b + 0), 9007199254740993) > 9007199254740992",
            "1",
        ),
        ("round(sum(b + 0), 0) > 9007199254740992", "1"),
        // 倍精度と比べるときは PostgreSQL と同じく倍精度で比べる。
        ("sum(b + 0) > max(d)", "1|2"),
    ] {
        let sql = format!("SELECT g FROM k GROUP BY g HAVING {having} ORDER BY g");
        check(&sql, outcome_text(&core, &sql), expected);
    }
    for (item, expected) in [
        (
            "CASE WHEN sum(b + 0) > 9007199254740992 THEN 'y' ELSE 'n' END",
            "y|n",
        ),
        (
            "CASE WHEN sum(b + 0) > 9007199254740992 THEN max(d) ELSE 0 END",
            "1.5|0",
        ),
        (
            "nullif(sum(b + 0), 9007199254740992)",
            "9007199254740993|NULL",
        ),
    ] {
        let sql = format!("SELECT {item} FROM k GROUP BY g ORDER BY g");
        check(&sql, outcome_text(&core, &sql), expected);
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}
