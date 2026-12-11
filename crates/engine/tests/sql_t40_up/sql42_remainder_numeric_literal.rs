//! 小数リテラルを被演算子にした `%` を numeric の剰余として評価する結合テスト
//! （SQL-42 のポインタのみ。Issue #3559、未対応形の受け皿 #3534）。
//! 値・型・scale は PostgreSQL 17 で実測した結果にそろえる。f64 の fmod は経由しない。

use engine::catalog::{ColumnDef, ColumnType, TableSchema};
use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::exec::{Cell, QueryResult};
use engine::sql::mode::SessionState;
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::temp_db;
use temp_db::{unique_db_path, CleanupGuard};

fn ctx_for(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn run_opt(
    core: &EngineCore,
    tenant: &str,
    sql: &str,
) -> Result<SqlOutcome, engine::sql::allowlist::SqlSurfaceError> {
    let mut s = SessionState::default();
    s.allow_ddl();
    core.execute_sql_in_session(&ctx_for(tenant), &mut s, sql)
}

fn ok(core: &EngineCore, tenant: &str, sql: &str) -> SqlOutcome {
    run_opt(core, tenant, sql).unwrap_or_else(|e| panic!("{sql:?} should succeed: {e:?}"))
}

fn query(core: &EngineCore, tenant: &str, sql: &str) -> QueryResult {
    match ok(core, tenant, sql) {
        SqlOutcome::Query(r) => r,
        other => panic!("expected Query for {sql:?}, got {other:?}"),
    }
}

fn code(core: &EngineCore, tenant: &str, sql: &str) -> String {
    match run_opt(core, tenant, sql) {
        Ok(o) => panic!("{sql:?} should be rejected, got {o:?}"),
        Err(e) => e.wire_code().to_string(),
    }
}

fn open_core(path: &std::path::Path) -> EngineCore {
    let storage = Storage::open(path).expect("open storage");
    EngineCore::from_storage(storage, Box::new(CpuScalarProvider))
}

/// t1: id 1..=5 の n = 1, 7, -7, 4, 6（b・w も同値）。t2: id 9 の n = 0（`%` の結果や
/// 0 除算の有無に現れてはならない他テナントの行）。
fn setup(label: &str) -> (EngineCore, std::path::PathBuf, CleanupGuard) {
    let path = unique_db_path(label);
    let storage = Storage::open(&path).expect("open storage");
    storage
        .create_table(&TableSchema::new(
            "t",
            vec![
                ColumnDef::new("embedding", ColumnType::Vector(2), false),
                ColumnDef::new("n", ColumnType::Integer, false),
                ColumnDef::new("b", ColumnType::BigInt, false),
                ColumnDef::new("w", ColumnType::SmallInt, false),
                ColumnDef::new("r", ColumnType::Real, false),
            ],
        ))
        .expect("create table");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    for (id, n) in [(1u64, 1i64), (2, 7), (3, -7), (4, 4), (5, 6)] {
        ok(
            &core,
            "t1",
            &format!(
                "INSERT INTO t (id, embedding, n, b, w, r) VALUES \
                 ({id}, '[0.{id},0.1]', {n}, {n}, {n}, 1.5) USING OPERATION_ID 'seed-{id}'"
            ),
        );
    }
    ok(
        &core,
        "t2",
        "INSERT INTO t (id, embedding, n, b, w, r) VALUES \
         (9, '[0.9,0.1]', 0, 0, 0, 1.5) USING OPERATION_ID 'seed-other'",
    );
    (core, path.clone(), CleanupGuard(path))
}

fn num(c: &Cell) -> String {
    match c {
        Cell::Numeric(d) => d.to_string(),
        other => panic!("expected Numeric cell, got {other:?}"),
    }
}

fn scalar_text(core: &EngineCore, sql: &str) -> String {
    let r = query(core, "t1", sql);
    assert!(
        matches!(
            &r.columns[0],
            engine::sql::exec::ColumnMeta::Computed {
                ty: Some(ColumnType::Numeric { .. }),
                ..
            }
        ),
        "{sql}: result column must be numeric"
    );
    num(&r.rows[0].cells[0])
}

fn ids_sorted(r: &QueryResult) -> Vec<u64> {
    let mut v: Vec<u64> = r.rows.iter().map(|row| row.id).collect();
    v.sort_unstable();
    v
}

#[test]
fn constant_remainder_matches_pg17_numeric() {
    let (core, _p, _g) = setup("sql42-remnum-const");
    for (sql, want) in [
        ("SELECT 7.5 % 2", "1.5"),
        ("SELECT 0.3 % 0.1", "0.0"),
        ("SELECT -7.5 % 2", "-1.5"),
        ("SELECT 7.5 % -2", "1.5"),
        ("SELECT 10 % 3.00", "1.00"),
        ("SELECT 7.25 % 0.5", "0.25"),
        ("SELECT 5.5 % 2.25", "1.00"),
        ("SELECT 1e3 % 7", "6"),
    ] {
        assert_eq!(scalar_text(&core, sql), want, "{sql}");
    }
}

#[test]
fn division_by_zero_is_22012() {
    let (core, _p, _g) = setup("sql42-remnum-zero");
    for sql in ["SELECT 7.5 % 0", "SELECT 7.5 % 0.0", "SELECT 0.0 % 0"] {
        assert_eq!(code(&core, "t1", sql), "22012", "{sql}");
    }
}

#[test]
fn projection_over_columns() {
    let (core, _p, _g) = setup("sql42-remnum-proj");
    let r = query(&core, "t1", "SELECT n % 1.5 FROM t ORDER BY id LIMIT 10");
    let got: Vec<String> = r.rows.iter().map(|row| num(&row.cells[0])).collect();
    assert_eq!(got, ["1.0", "1.0", "-1.0", "1.0", "0.0"]);
    let r = query(
        &core,
        "t1",
        "SELECT 7.5 % n FROM t WHERE n > 0 ORDER BY id LIMIT 10",
    );
    let got: Vec<String> = r.rows.iter().map(|row| num(&row.cells[0])).collect();
    assert_eq!(got, ["0.5", "0.5", "3.5", "1.5"]);
}

#[test]
fn where_filters_own_tenant_only() {
    let (core, _p, _g) = setup("sql42-remnum-where");
    let r = query(&core, "t1", "SELECT id FROM t WHERE 0.3 % 0.1 = 0 LIMIT 10");
    assert_eq!(ids_sorted(&r), vec![1, 2, 3, 4, 5]);
    let r = query(&core, "t1", "SELECT id FROM t WHERE n % 2.5 = 2.0 LIMIT 10");
    assert_eq!(ids_sorted(&r), vec![2]);
    let r = query(
        &core,
        "t1",
        "SELECT id FROM t WHERE 1.5 % n = 1.5 AND n > 1 LIMIT 10",
    );
    assert_eq!(ids_sorted(&r), vec![2, 4, 5]);
    // 他テナントの n = 0 の行は 22012 の原因にも結果にもならない。
    let r = query(
        &core,
        "t1",
        "SELECT id FROM t WHERE 1.5 % n >= 0 AND n > 0 LIMIT 10",
    );
    assert_eq!(ids_sorted(&r), vec![1, 2, 4, 5]);
    assert_eq!(
        code(
            &core,
            "t1",
            "SELECT id FROM t WHERE 1.5 % (n - n) = 0 LIMIT 10"
        ),
        "22012"
    );
}

#[test]
fn check_constraint_with_decimal_remainder() {
    let path = unique_db_path("sql42-remnum-check");
    let _g = CleanupGuard(path.clone());
    {
        let core = open_core(&path);
        ok(
            &core,
            "t1",
            "CREATE TABLE c (n INTEGER, CHECK (n % 1.5 = 0))",
        );
        ok(
            &core,
            "t1",
            "INSERT INTO c (n) VALUES (3) USING OPERATION_ID 'c1'",
        );
        assert_eq!(
            code(
                &core,
                "t1",
                "INSERT INTO c (n) VALUES (4) USING OPERATION_ID 'c2'"
            ),
            "23514"
        );
    }
    // 保存された制約文字列の再解析後も同じ制約が効く。
    let core = open_core(&path);
    assert_eq!(
        code(
            &core,
            "t1",
            "INSERT INTO c (n) VALUES (7) USING OPERATION_ID 'c3'"
        ),
        "23514"
    );
    ok(
        &core,
        "t1",
        "INSERT INTO c (n) VALUES (6) USING OPERATION_ID 'c4'",
    );
}

/// float 型との組は PG17 にも `numeric % float8` が無く 42883。
///
/// intentional: docs/design/modulo-operator.md
#[test]
fn float_operand_with_decimal_literal_is_42883() {
    let (core, _p, _g) = setup("sql42-remnum-float");
    for sql in [
        "SELECT r % 1.5 FROM t LIMIT 10",
        "SELECT 1.5 % r FROM t LIMIT 10",
        "SELECT 0.3::float8 % 1.5",
    ] {
        assert_eq!(code(&core, "t1", sql), "42883", "{sql}");
    }
}

/// 結果をさらに算術・関数へ渡す形、numeric 型との組、範囲外のリテラルは未対応（fail-closed）。
///
/// tracked: #3534
#[test]
fn unsupported_forms_are_rejected_fail_closed() {
    let (core, _p, _g) = setup("sql42-remnum-unsupported");
    for sql in [
        "SELECT (7.5 % 2) % 2",
        "SELECT 7.5 % 2 + 1",
        "SELECT COALESCE(7.5 % 2, 0)",
        "SELECT 7.5 % CAST(2 AS numeric)",
        "SELECT 1e-50 % 1",
    ] {
        assert_eq!(code(&core, "t1", sql), "0A000", "{sql}");
    }
}

/// 38 桁を超える中間値は近似せず 22003 で拒否する（PG は値を返す）。
///
/// tracked: #3534
#[test]
fn out_of_range_is_22003_not_approximated() {
    let (core, _p, _g) = setup("sql42-remnum-range");
    assert_eq!(
        code(
            &core,
            "t1",
            "SELECT 99999999999999999999999999999999999999 % 0.5"
        ),
        "22003"
    );
}

/// int8 超の整数・2^53 超の指数表記のリテラルは f64 を経由せず正確な numeric で剰余を取る。
/// 表現できない非有限相当（`1e309`）は近似せず 0A000（numeric の 38 桁超は未対応）。
///
/// tracked: #3534
#[test]
fn large_literals_bypass_f64_literal_guard() {
    let (core, _p, _g) = setup("sql42-remnum-large");
    for (sql, want) in [
        ("SELECT 10000000000000000000 % 7", "3"),
        ("SELECT 7 % 10000000000000000000", "7"),
        ("SELECT 1e16 % 7", "4"),
    ] {
        assert_eq!(scalar_text(&core, sql), want, "{sql}");
    }
    assert_eq!(code(&core, "t1", "SELECT 1e309 % 1"), "0A000");
    // 正の 2^63 は int8 超なので numeric レーンに入る。
    assert_eq!(scalar_text(&core, "SELECT 9223372036854775808 % 7"), "1");
    // `%` と比較する大きなリテラルも f64 検証を通さず正確に比較する（左右どちらでも）。
    for cond in [
        "0.3 % 0.1 < 10000000000000000000",
        "10000000000000000000 > 0.3 % 0.1",
        "1e16 % 1e17 = 1e16",
        "1e16 = 1e16 % 1e17",
    ] {
        let r = query(
            &core,
            "t1",
            &format!("SELECT id FROM t WHERE {cond} LIMIT 10"),
        );
        assert_eq!(ids_sorted(&r), vec![1, 2, 3, 4, 5], "{cond}");
    }
    for cond in ["7.5 % 2 = 1e309", "1e309 = 7.5 % 2"] {
        let sql = format!("SELECT id FROM t WHERE {cond} LIMIT 10");
        assert_eq!(code(&core, "t1", &sql), "0A000", "{sql}");
    }
}
