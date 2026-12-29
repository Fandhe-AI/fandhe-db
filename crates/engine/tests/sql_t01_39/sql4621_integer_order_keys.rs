//! 単一表の `DISTINCT ON`・`ORDER BY` の整数の式キーを整数除算で評価する結合テスト
//! （Issue #4621。ポインタ: SQL-25・SQL-26・SQL-42・RLS-7・RLS-8）。
//!
//! 期待値は Rust の整数除算（0 方向の切り捨て）で本実装と独立に作る。

use engine::catalog::{ColumnDef, ColumnType, TableSchema};
use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::exec::{Cell, QueryResult};
use engine::sql::mode::SessionState;
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::temp_db;
use temp_db::{unique_db_path, CleanupGuard};

/// id 1..=8 の `a`。浮動小数の除算では整数除算と組・順序が変わる値を含む。
const A: [Option<i64>; 8] = [
    Some(3),
    Some(2),
    Some(-1),
    Some(0),
    Some(1),
    Some(-2),
    Some(-3),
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

fn query(core: &EngineCore, tenant: &str, sql: &str) -> QueryResult {
    match run(core, tenant, sql) {
        Ok(SqlOutcome::Query(r)) => r,
        other => panic!("expected Query for {sql:?}, got {other:?}"),
    }
}

fn int(c: &Cell) -> Option<i64> {
    match c {
        Cell::Null => None,
        Cell::SignedInteger(i) => Some(*i),
        Cell::Integer(i) => Some(i64::try_from(*i).expect("fits i64")),
        other => panic!("expected integer cell, got {other:?}"),
    }
}

/// 列 `col` の値を返却順で集める。
fn column(r: &QueryResult, col: usize) -> Vec<Option<i64>> {
    r.rows.iter().map(|row| int(&row.cells[col])).collect()
}

fn ids(core: &EngineCore, sql: &str) -> Vec<u64> {
    query(core, "t1", sql)
        .rows
        .iter()
        .map(|row| row.id)
        .collect()
}

fn lit(v: Option<i64>) -> String {
    v.map_or_else(|| "NULL".to_string(), |v| v.to_string())
}

/// 整数型 3 列（`s`・`a`・`b`。同じ値）を持つ表 `t`。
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
            ],
        ))
        .expect("create table");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    for (i, a) in A.iter().enumerate() {
        insert(&core, "t1", i + 1, [*a, *a, *a]);
    }
    (core, guard)
}

fn insert(core: &EngineCore, tenant: &str, id: usize, [s, a, b]: [Option<i64>; 3]) {
    ok(
        core,
        tenant,
        &format!(
            "INSERT INTO t (id, embedding, s, a, b) VALUES \
             ({id}, '[0.1,0.1]', {}, {}, {}) USING OPERATION_ID 'seed-{tenant}-{id}'",
            lit(s),
            lit(a),
            lit(b)
        ),
    );
}

/// `key(a)` の昇順（NULL は末尾）・`id` 昇順で並べた `id` 列。
fn expected_order(key: impl Fn(i64) -> i64) -> Vec<u64> {
    let mut rows: Vec<(bool, i64, u64)> = A
        .iter()
        .zip(1u64..)
        .map(|(a, id)| (a.is_none(), a.map_or(0, &key), id))
        .collect();
    rows.sort();
    rows.into_iter().map(|r| r.2).collect()
}

/// `key(a)` の組ごとに `id` が最小の代表。
fn expected_distinct(key: impl Fn(i64) -> i64) -> Vec<u64> {
    let mut seen: Vec<Option<i64>> = Vec::new();
    let mut out = Vec::new();
    for id in expected_order(&key) {
        let a = A[usize::try_from(id).expect("small id") - 1];
        let k = a.map(&key);
        if !seen.contains(&k) {
            seen.push(k);
            out.push(id);
        }
    }
    out
}

#[test]
fn distinct_on_integer_division_key_groups_like_integer_division() {
    let (core, _g) = setup("sql4621-distinct");
    for col in ["s", "a", "b"] {
        let sql = format!("SELECT DISTINCT ON ({col} / 2) id, {col} FROM t");
        assert_eq!(ids(&core, &sql), expected_distinct(|a| a / 2), "{sql}");
    }
}

#[test]
fn order_by_function_and_cast_keys_use_integer_division() {
    let (core, _g) = setup("sql4621-order");
    let sql = "SELECT id FROM t ORDER BY abs(a) / 2, id";
    assert_eq!(ids(&core, sql), expected_order(|a| a.abs() / 2), "{sql}");
    let sql = "SELECT id FROM t ORDER BY a::int / 2, id";
    assert_eq!(ids(&core, sql), expected_order(|a| a / 2), "{sql}");
    // 投影の値で並べる序数キーは型付きの基準になる。
    let r = query(&core, "t1", "SELECT a / 2 FROM t ORDER BY 1");
    let keyed = query(&core, "t1", "SELECT a / 2 FROM t ORDER BY a::int / 2");
    assert_eq!(column(&r, 0), column(&keyed, 0));
}

#[test]
fn grouped_order_by_expression_uses_integer_division() {
    let (core, _g) = setup("sql4621-grouped");
    // `a` の組の件数は 1 が 2 行、2 が 3 行になる（他の値は 1 行）。
    for (id, a) in [(20, 1), (21, 2), (22, 2)] {
        insert(&core, "t1", id, [Some(a); 3]);
    }
    let r = query(
        &core,
        "t1",
        "SELECT a, count(*) FROM t WHERE a > 0 AND a < 3 GROUP BY a ORDER BY count(*) / 2, a DESC",
    );
    assert_eq!(column(&r, 0), vec![Some(2), Some(1)]);
}

/// 疑似列 `id` の `sum`／`min`／`max` を読む集計文の式 `ORDER BY` は、`DISTINCT ON` が無ければ
/// 浮動小数のまま受理し、`DISTINCT ON` を付けると `22000`。
#[test]
fn grouped_order_by_over_pseudo_id_aggregates_keeps_float_binding() {
    let (core, _g) = setup("sql4621-pseudo-id");
    for agg in ["sum", "max", "min"] {
        let key = format!("{agg}(id) / 2");
        let body = format!("a, count(*) FROM t GROUP BY a ORDER BY {key}, a");
        // 1 組 1 行なので `id` 順になる（整数除算なら `id` 2 と 3 が同じ値になり逆順）。
        let r = query(&core, "t1", &format!("SELECT {body}"));
        assert_eq!(column(&r, 0), A.to_vec(), "{key}");
        let sql = format!("SELECT DISTINCT ON ({key}) {body}");
        let err = run(&core, "t1", &sql).expect_err(&sql);
        assert_eq!(err.wire_code(), "22000", "{sql}");
    }
}

/// `SELECT DISTINCT ON`／`ORDER BY` の「列名 + 算術演算子」のキー。
#[test]
fn column_arithmetic_keys_are_accepted_with_direction_and_window() {
    let (core, _g) = setup("sql4621-arith");
    let sql = "SELECT DISTINCT ON (a / 2) id, a FROM t ORDER BY a / 2";
    assert_eq!(ids(&core, sql), expected_distinct(|a| a / 2), "{sql}");
    for (expr, key) in [
        ("a / 2", (|a| a / 2) as fn(i64) -> i64),
        ("a % 2", |a| a % 2),
        ("a * 2", |a| a * 2),
        ("a + 2", |a| a + 2),
        ("a - 2", |a| a - 2),
        ("t.a / 2", |a| a / 2),
    ] {
        let sql = format!("SELECT id FROM t ORDER BY {expr}, id");
        assert_eq!(ids(&core, &sql), expected_order(key), "{sql}");
    }
    // NULL は末尾（ASC の既定）で、同じ組の中は id 昇順。
    let all = expected_order(|a| a / 2);
    assert_eq!(
        ids(
            &core,
            "SELECT id FROM t ORDER BY a / 2 ASC, id LIMIT 3 OFFSET 2"
        ),
        all[2..5].to_vec()
    );
    assert_eq!(
        ids(&core, "SELECT id FROM t ORDER BY a / 2 DESC, id"),
        vec![8, 1, 2, 3, 4, 5, 6, 7]
    );
    assert_eq!(
        ids(&core, "SELECT id FROM t ORDER BY a / 2 DESC NULLS LAST, id"),
        vec![1, 2, 3, 4, 5, 6, 7, 8]
    );
}

/// 選択リストの `a / 2` の値の並びと、キーで決まる行順・組が一致する（経路ごと）。
#[test]
fn every_single_table_path_agrees_with_projection() {
    let (core, _g) = setup("sql4621-paths");
    ok(&core, "t1", "CREATE VIEW v AS SELECT id, a FROM t");
    let expected: Vec<Option<i64>> = expected_distinct(|a| a / 2)
        .into_iter()
        .map(|id| A[usize::try_from(id).expect("small id") - 1].map(|a| a / 2))
        .collect();
    for sql in [
        "SELECT DISTINCT ON (a / 2) a / 2 FROM t ORDER BY a / 2",
        "SELECT DISTINCT ON (a / 2) a / 2 FROM v ORDER BY a / 2",
        "SELECT a FROM (SELECT DISTINCT ON (a / 2) a FROM t) d",
        "WITH c AS (SELECT DISTINCT ON (a / 2) a FROM t) SELECT a FROM c",
        "WITH c AS (SELECT a FROM t) SELECT DISTINCT ON (a / 2) a / 2 FROM c ORDER BY a / 2",
        "WITH c AS (SELECT a FROM t LIMIT 100) SELECT DISTINCT ON (a / 2) a FROM c ORDER BY a / 2",
        "SELECT DISTINCT ON (a / 2) a / 2, count(*) FROM t GROUP BY a / 2, a ORDER BY a / 2",
    ] {
        let got = column(&query(&core, "t1", sql), 0);
        // `a` を返す形は、値の側で組に直して比べる。
        let got: Vec<Option<i64>> = if sql.contains("DISTINCT ON (a / 2) a / 2") {
            got
        } else {
            got.into_iter().map(|a| a.map(|a| a / 2)).collect()
        };
        assert_eq!(got, expected, "{sql}");
    }
    // 再帰 CTE の主クエリと LATERAL の内側。
    let sql = "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r WHERE n < 5) \
               SELECT DISTINCT ON (n / 2) n FROM r ORDER BY n / 2, n";
    assert_eq!(
        column(&query(&core, "t1", sql), 0),
        vec![Some(1), Some(2), Some(4)],
        "{sql}"
    );
    let sql = "SELECT d.id, x.id FROM t d, LATERAL (SELECT DISTINCT ON (a / 2) id FROM t \
               WHERE t.id <= d.id ORDER BY a / 2, id) x WHERE d.id = 5 ORDER BY x.id";
    assert_eq!(
        column(&query(&core, "t1", sql), 1),
        vec![Some(1), Some(3)],
        "{sql}"
    );
    let r = query(&core, "t1", "SELECT DISTINCT ON (7 / 2) 7 / 2");
    assert_eq!(column(&r, 0), vec![Some(3)]);
}

/// 括弧始まり・数値始まり・`||`・順位付けとの混在などは拒否のまま。
/// tracked: #3534
#[test]
fn unsupported_key_shapes_stay_rejected() {
    let (core, _g) = setup("sql4621-reject");
    let code = |sql: &str| match run(&core, "t1", sql) {
        Ok(o) => panic!("{sql:?} should be rejected, got {o:?}"),
        Err(e) => e.wire_code().to_string(),
    };
    for (sql, expected) in [
        ("SELECT id FROM t ORDER BY (a / 2)", "42601"),
        ("SELECT id FROM t ORDER BY 2 * a", "42601"),
        ("SELECT id FROM t ORDER BY 1 + 0", "42601"),
        ("SELECT id FROM t ORDER BY a || 'x'", "42601"),
        ("SELECT id FROM t ORDER BY a / 2 <=> '[0.1,0.1]'", "42601"),
        (
            "SELECT x.id FROM t x JOIN t y ON x.id = y.id ORDER BY x.a + 1",
            "42601",
        ),
        (
            "SELECT a FROM t UNION ALL SELECT a FROM t ORDER BY a / 2",
            "0A000",
        ),
    ] {
        assert_eq!(code(sql), expected, "{sql}");
    }
}

/// 型の範囲外・ゼロ除算は fail-closed。疑似列 `id` を読まない整数列は ±2^53 まで正確。
#[test]
fn integer_key_errors_and_bounds_follow_the_projection() {
    let (core, _g) = setup("sql4621-bounds");
    let code = |sql: &str| match run(&core, "t1", sql) {
        Ok(o) => panic!("{sql:?} should be rejected, got {o:?}"),
        Err(e) => e.wire_code().to_string(),
    };
    for sql in [
        "SELECT id FROM t ORDER BY a / 0",
        "SELECT id FROM t ORDER BY a % 0",
        "SELECT DISTINCT ON (a / 0) id FROM t",
    ] {
        assert_eq!(code(sql), "22012", "{sql}");
    }
    insert(
        &core,
        "t1",
        30,
        [Some(32767), Some(2147483647), Some(1 << 53)],
    );
    for sql in [
        "SELECT id FROM t ORDER BY s + s",
        "SELECT id FROM t ORDER BY a + 1",
        "SELECT id FROM t ORDER BY a * 2",
    ] {
        assert_eq!(code(sql), "22003", "{sql}");
    }
    let sql = "SELECT id FROM t ORDER BY b - 1 DESC NULLS LAST LIMIT 1";
    assert_eq!(ids(&core, sql), vec![30], "{sql}");
    insert(
        &core,
        "t1",
        31,
        [None, Some(-2147483648), Some((1 << 53) + 1)],
    );
    for sql in [
        "SELECT id FROM t WHERE id = 31 ORDER BY abs(a) / 2",
        "SELECT id FROM t WHERE id = 31 ORDER BY b / 2",
    ] {
        assert_eq!(code(sql), "22003", "{sql}");
    }
    insert(&core, "t1", 32, [None, None, Some(i64::MAX)]);
    insert(&core, "t1", 33, [None, None, Some(i64::MIN)]);
    for sql in [
        "SELECT id FROM t WHERE id = 32 ORDER BY b / 2",
        "SELECT id FROM t WHERE id = 33 ORDER BY b % 2",
    ] {
        assert_eq!(code(sql), "22003", "{sql}");
    }
}

/// 式索引の有無で行順と `WHERE` の結果が変わらない。
#[test]
fn expression_index_does_not_change_key_order() {
    let (core, _g) = setup("sql4621-index");
    let order = "SELECT id FROM t ORDER BY a / 2, id";
    let filter = "SELECT id FROM t WHERE a / 2 = 1 ORDER BY id";
    let (before_order, before_filter) = (ids(&core, order), ids(&core, filter));
    ok(&core, "t1", "CREATE INDEX ix ON t ((a / 2))");
    assert_eq!(ids(&core, order), before_order);
    assert_eq!(ids(&core, order), expected_order(|a| a / 2));
    assert_eq!(ids(&core, filter), before_filter);
}

/// 他テナントの不可視行だけがゼロ除算・範囲外になっても、結果もエラーも変わらない。
#[test]
fn invisible_rows_of_other_tenants_do_not_affect_keys() {
    let (core, _g) = setup("sql4621-tenant");
    // `id = 4`（`a = 0`）は除くが、他テナントの行はこの条件を通り、可視性だけが除外する。
    let sqls = [
        "SELECT DISTINCT ON (a / 2) id FROM t",
        "SELECT id FROM t WHERE id <> 4 ORDER BY abs(100 % a), id",
        "SELECT id FROM t ORDER BY a * 100000000, id",
        "SELECT id FROM t ORDER BY abs(a) / 2, id",
    ];
    let before: Vec<Vec<u64>> = sqls.iter().map(|s| ids(&core, s)).collect();
    for (tenant, id, a) in [
        ("t2", 40, Some(0)),
        ("t2", 41, Some(2147483647)),
        ("t3", 42, Some(-2147483648)),
    ] {
        insert(&core, tenant, id, [None, a, None]);
    }
    let after: Vec<Vec<u64>> = sqls.iter().map(|s| ids(&core, s)).collect();
    assert_eq!(before, after);
    // 対照: 行を持つテナントでは同じ形がエラーになる。
    for (tenant, sql, code) in [
        ("t2", "SELECT id FROM t ORDER BY abs(100 % a)", "22012"),
        ("t2", "SELECT id FROM t ORDER BY a * 100000000", "22003"),
    ] {
        let err = run(&core, tenant, sql).expect_err(sql);
        assert_eq!(err.wire_code(), code, "{sql}");
    }
}

/// 列権限は式キーが読む列にも効き、付与の無い列を並べ替え・重複排除の手掛かりにできない。
#[test]
fn column_privilege_applies_to_key_columns() {
    let path = unique_db_path("sql4621-acl");
    let _guard = CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    let ctx = ctx_for("t1");
    let exec = |s: &mut SessionState, sql: &str| core.execute_sql_in_session(&ctx, s, sql);
    let session = |role: u64| {
        let mut s = SessionState::default();
        s.bind_role_ids(role, role);
        assert!(s.bind_resolution_tenant("t1"));
        s
    };
    let mut operator = SessionState::default();
    operator.allow_ddl();
    assert!(operator.bind_resolution_tenant("t1"));
    for sql in ["CREATE ROLE own", "CREATE ROLE r"] {
        exec(&mut operator, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    }
    let mut owner = session(1);
    owner.allow_ddl();
    for sql in [
        "CREATE TABLE p (n INTEGER, m INTEGER)",
        "INSERT INTO p (n, m) VALUES (1, 1) USING OPERATION_ID 'p1'",
        "GRANT SELECT (n) ON p TO r",
    ] {
        exec(&mut owner, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    }
    let mut r = session(2);
    exec(&mut r, "SELECT n FROM p ORDER BY n / 2").expect("granted column");
    for sql in [
        "SELECT n FROM p ORDER BY m / 2",
        "SELECT DISTINCT ON (m / 2) n FROM p",
    ] {
        let err = exec(&mut r, sql).expect_err(sql);
        assert_eq!(err.wire_code(), "42501", "{sql}");
    }
}

/// 列名 + 算術のキーは、どの入口でも関数始まりのキー（`abs(a) / 2`）と同じ応答になる。
/// 受理しない入口の拒否は既存のまま。
/// tracked: #3534
#[test]
fn every_entrance_treats_column_arithmetic_like_function_leading_keys() {
    let (core, _g) = setup("sql4621-entrances");
    ok(&core, "t1", "CREATE VIEW v AS SELECT id, a FROM t");
    ok(&core, "t1", "CREATE VIEW narrow AS SELECT id FROM t");
    let outcome = |sql: &str| match run(&core, "t1", sql) {
        Ok(_) => "ok".to_string(),
        Err(e) => e.wire_code().to_string(),
    };
    for template in [
        "CREATE VIEW {name} AS SELECT id FROM t ORDER BY {key}",
        "DECLARE c CURSOR WITH HOLD FOR SELECT id FROM t ORDER BY {key}",
        "EXPLAIN SELECT id FROM t ORDER BY {key}",
        "CREATE TABLE {name} AS SELECT id FROM t ORDER BY {key}",
        "INSERT INTO t (a) SELECT a FROM t ORDER BY {key} USING OPERATION_ID '{name}'",
        "COPY (SELECT id FROM t ORDER BY {key}) TO STDOUT",
        "WITH c AS (SELECT a FROM t ORDER BY {key}) SELECT a FROM c",
        "SELECT a FROM (SELECT a FROM t ORDER BY {key}) d",
        "(SELECT a FROM t ORDER BY {key}) UNION ALL SELECT a FROM t",
        "SELECT a FROM t UNION ALL SELECT a FROM t ORDER BY {key}",
        "SELECT a, row_number() OVER (ORDER BY id) FROM t ORDER BY {key}",
        "SELECT string_agg('x', ',' ORDER BY {key}) FROM t",
        "SELECT array_agg(a ORDER BY {key}) FROM t",
        "SELECT id FROM v ORDER BY {key}",
        "SELECT id FROM narrow ORDER BY {key}",
    ] {
        let of = |key: &str, name: &str| {
            outcome(&template.replace("{key}", key).replace("{name}", name))
        };
        assert_eq!(of("a / 2", "e1"), of("abs(a) / 2", "e2"), "{template}");
    }
}

/// `REAL` どうしの演算の式キーは単精度で丸め、単精度の範囲超えは `22003`。
#[test]
fn real_arithmetic_keys_use_single_precision() {
    let path = unique_db_path("sql4621-real");
    let _guard = CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    ok(&core, "t1", "CREATE TABLE f (n INTEGER, r REAL, q REAL)");
    // 2^24 + 1 は単精度で 2^24 へ丸まる（倍精度なら 2 行は別の値で、順序も逆になる）。
    for (n, q) in [(1, 1), (2, 0)] {
        ok(
            &core,
            "t1",
            &format!(
                "INSERT INTO f (n, r, q) VALUES ({n}, 16777216, {q}) USING OPERATION_ID 'f{n}'"
            ),
        );
    }
    let keys = |sql: &str| column(&query(&core, "t1", sql), 0);
    let sql = "SELECT n FROM f ORDER BY r + q, n";
    assert_eq!(keys(sql), vec![Some(1), Some(2)], "{sql}");
    let sql = "SELECT DISTINCT ON (r + q) n FROM f";
    assert_eq!(keys(sql), vec![Some(1)], "{sql}");
    // 倍精度では有限でも単精度の範囲を超える。
    ok(
        &core,
        "t1",
        "INSERT INTO f (n, r, q) VALUES (3, 3e38, 0) USING OPERATION_ID 'f3'",
    );
    for sql in [
        "SELECT n FROM f ORDER BY r + r",
        "SELECT n FROM f ORDER BY r * r",
        "SELECT DISTINCT ON (r + r) n FROM f",
        "SELECT DISTINCT ON (r * r) n FROM f",
    ] {
        let err = run(&core, "t1", sql).expect_err(sql);
        assert_eq!(err.wire_code(), "22003", "{sql}");
    }
}
