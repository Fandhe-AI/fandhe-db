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
