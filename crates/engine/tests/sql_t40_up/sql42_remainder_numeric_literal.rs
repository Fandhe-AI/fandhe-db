//! 小数リテラルを被演算子にした `%` を numeric の剰余として評価する結合テスト
//! （SQL-42 のポインタのみ。Issue #3559・#4359。未対応形の受け皿 #3534）。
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

/// 剰余の結果を算術・`CASE`・関数引数へ渡す形は、PG17 と同じ値・型（numeric）で受理する。
#[test]
fn remainder_result_composes_with_arithmetic_and_conditionals() {
    let (core, _p, _g) = setup("sql42-remnum-compose");
    for (sql, want) in [
        ("SELECT (7.5 % 2) % 2", "1.5"),
        ("SELECT 7.5 % 2 + 1", "2.5"),
        ("SELECT 7.5 % 2 * 2", "3.0"),
        ("SELECT 7.5 % 2 - 0.25", "1.25"),
        ("SELECT 7.5 % 2 / 2", "0.75000000000000000000"),
        ("SELECT 1 + 7.5 % 2", "2.5"),
        ("SELECT COALESCE(7.5 % 2, 0)", "1.5"),
        ("SELECT COALESCE(NULL, 7.5 % 2)", "1.5"),
        ("SELECT CASE WHEN 1 = 1 THEN 7.5 % 2 ELSE 0 END", "1.5"),
        ("SELECT CASE WHEN 1 = 2 THEN 7.5 % 2 ELSE 0.5 END", "0.5"),
        ("SELECT abs(-7.5 % 2)", "1.5"),
        ("SELECT round(7.25 % 2, 1)", "1.3"),
        ("SELECT round(7.5 % 2)", "2"),
        ("SELECT trunc(7.25 % 2)", "1"),
        ("SELECT trunc(7.25 % 2, 1)", "1.2"),
        ("SELECT floor(7.5 % 2)", "1"),
        ("SELECT ceil(7.5 % 2)", "2"),
        ("SELECT ceiling(7.5 % 2)", "2"),
        ("SELECT mod(7.5 % 2, 1)", "0.5"),
        ("SELECT 7.5 % CAST(2 AS numeric)", "1.5"),
        ("SELECT CAST(7.5 AS numeric) % 2", "1.5"),
        ("SELECT 7.5 % CAST(2 AS numeric(5,2))", "1.50"),
    ] {
        assert_eq!(scalar_text(&core, sql), want, "{sql}");
    }
    let r = query(
        &core,
        "t1",
        "SELECT CASE WHEN 7.5 % 2 > 1 THEN 'a' ELSE 'b' END",
    );
    assert!(matches!(&r.rows[0].cells[0], Cell::Text(t) if t == "a"));
    let r = query(&core, "t1", "SELECT 7.5 % 2 || 'x'");
    assert!(matches!(&r.rows[0].cells[0], Cell::Text(t) if t == "1.5x"));
    let r = query(&core, "t1", "SELECT CAST(7.5 % 2 AS integer)");
    assert!(
        matches!(r.rows[0].cells[0], Cell::SignedInteger(2)),
        "{:?}",
        r.rows[0].cells[0]
    );
}

#[test]
fn remainder_result_over_rows_and_where() {
    let (core, _p, _g) = setup("sql42-remnum-rows");
    let r = query(
        &core,
        "t1",
        "SELECT n % 1.5 + n FROM t ORDER BY id LIMIT 10",
    );
    let got: Vec<String> = r.rows.iter().map(|row| num(&row.cells[0])).collect();
    assert_eq!(got, ["2.0", "8.0", "-8.0", "5.0", "6.0"]);
    let r = query(
        &core,
        "t1",
        "SELECT (n % 1.5) % 2 FROM t ORDER BY id LIMIT 10",
    );
    let got: Vec<String> = r.rows.iter().map(|row| num(&row.cells[0])).collect();
    assert_eq!(got, ["1.0", "1.0", "-1.0", "1.0", "0.0"]);
    let r = query(
        &core,
        "t1",
        "SELECT id FROM t WHERE 7.5 % 2 + 1 = 2.5 LIMIT 10",
    );
    assert_eq!(ids_sorted(&r), vec![1, 2, 3, 4, 5]);
    let r = query(
        &core,
        "t1",
        "SELECT id FROM t WHERE n % 1.5 + 1 > 1.5 LIMIT 10",
    );
    assert_eq!(ids_sorted(&r), vec![1, 2, 4]);
    let r = query(
        &core,
        "t1",
        "SELECT id FROM t WHERE CASE WHEN COALESCE(n % 1.5, 0) = 1.0 THEN 1 ELSE 0 END = 1 LIMIT 10",
    );
    assert_eq!(ids_sorted(&r), vec![1, 2, 4]);
}

/// numeric 列・`numeric(p,s)` 列との組は PG17 と同じ値・scale。
/// 剰余を含まない numeric 列の算術の拒否は TABLE-13 の範囲（既存）。
///
/// tracked: #3534
#[test]
fn remainder_with_numeric_columns() {
    let (core, _p, _g) = setup("sql42-remnum-cols");
    ok(
        &core,
        "t1",
        "CREATE TABLE m (n INTEGER, d NUMERIC(10,1), dn NUMERIC(10,2))",
    );
    for (i, (n, d, dn)) in [(1, "1.5", "1.25"), (7, "7.5", "7.25")]
        .into_iter()
        .enumerate()
    {
        ok(
            &core,
            "t1",
            &format!("INSERT INTO m (n, d, dn) VALUES ({n}, {d}, {dn}) USING OPERATION_ID 'm{i}'"),
        );
    }
    for (sql, want) in [
        ("SELECT d % 2 FROM m ORDER BY n", ["1.5", "1.5"]),
        ("SELECT 7.5 % d FROM m ORDER BY n", ["0.0", "0.0"]),
        ("SELECT d % 1.5 FROM m ORDER BY n", ["0.0", "0.0"]),
        ("SELECT dn % 0.5 FROM m ORDER BY n", ["0.25", "0.25"]),
        ("SELECT n % 1.5 + n FROM m ORDER BY n", ["2.0", "8.0"]),
    ] {
        let r = query(&core, "t1", sql);
        let got: Vec<String> = r.rows.iter().map(|row| num(&row.cells[0])).collect();
        assert_eq!(got, want, "{sql}");
    }
    // 剰余を含まない numeric 列の算術は従来どおり拒否（TABLE-13 の範囲）。
    for (sql, want) in [
        ("SELECT d + 1 FROM m", "22000"),
        ("SELECT CAST(2 AS numeric) + 1", "0A000"),
    ] {
        assert_eq!(code(&core, "t1", sql), want, "{sql}");
    }
}

/// 残す形（fail-closed）。numeric を f64 へ落とさず、未対応の関数・演算・桁は 0A000。
///
/// tracked: #3534
#[test]
fn unsupported_forms_are_rejected_fail_closed() {
    let (core, _p, _g) = setup("sql42-remnum-unsupported");
    for sql in [
        "SELECT 1e-50 % 1",
        "SELECT (7.5 % 2) + 1.5::float8",
        "SELECT sqrt(7.5 % 2)",
        "SELECT power(7.5 % 2, 2)",
    ] {
        assert_eq!(code(&core, "t1", sql), "0A000", "{sql}");
    }
    // NULLIF の numeric 引数は未対応（型の不一致 42804。PG17 は NULL を返す）。
    assert_eq!(code(&core, "t1", "SELECT NULLIF(7.5 % 2, 1.5)"), "42804");
}

/// int8 超のリテラルは、関数引数・分岐・減算・非リテラルとの剰余でも f64 を経由せず正確に扱う。
/// 結果が numeric でない式は通常の関数束縛のまま。
#[test]
fn large_literal_composes_exactly() {
    let (core, _p, _g) = setup("sql42-remnum-large-compose");
    ok(&core, "t1", "CREATE TABLE lc (n INTEGER)");
    ok(
        &core,
        "t1",
        "INSERT INTO lc (n) VALUES (3) USING OPERATION_ID 'lc1'",
    );
    for (sql, want) in [
        ("SELECT mod(10000000000000000000, 7.5 % 2) FROM lc", "1.0"),
        (
            "SELECT COALESCE(7.5 % 2, 10000000000000000000) FROM lc",
            "1.5",
        ),
        (
            "SELECT 10000000000000000000 - 7.5 % 2 FROM lc",
            "9999999999999999998.5",
        ),
        ("SELECT 10000000000000000000 % n FROM lc", "1"),
    ] {
        let r = query(&core, "t1", sql);
        assert_eq!(num(&r.rows[0].cells[0]), want, "{sql}");
    }
    // 結果が numeric でない式は numeric 関数へ束縛せず整数の結果のまま。
    for (sql, want) in [
        (
            "SELECT abs(CAST(7.5 % 2 AS integer)) FROM lc",
            "SignedInteger(2)",
        ),
        (
            "SELECT abs(CASE WHEN 7.5 % 2 > 1 THEN -1 ELSE 1 END) FROM lc",
            "SignedInteger(1)",
        ),
    ] {
        let r = query(&core, "t1", sql);
        assert_eq!(format!("{:?}", r.rows[0].cells[0]), want, "{sql}");
    }
}

/// 中間値が 38 桁を超えても、結果が 38 桁に収まれば 256 bit の中間値で正確に計算する。
#[test]
fn wide_intermediate_is_computed_exactly() {
    let (core, _p, _g) = setup("sql42-remnum-range");
    assert_eq!(
        scalar_text(&core, "SELECT 99999999999999999999999999999999999999 % 0.5"),
        "0.0"
    );
}

/// 正確に計算しても 38 桁を超える結果・演算の範囲外は近似せず 22003。
///
/// tracked: #3534
#[test]
fn result_beyond_38_digits_is_22003() {
    let (core, _p, _g) = setup("sql42-remnum-range-result");
    for sql in [
        "SELECT 99999999999999999999999999999999999999 + 7.5 % 2 * 10",
        "SELECT round(7.5 % 2, 39)",
    ] {
        assert_eq!(code(&core, "t1", sql), "22003", "{sql}");
    }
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
        "round(7.5 % 2) < 10000000000000000000",
        "10000000000000000000 > round(7.5 % 2)",
        "COALESCE(7.5 % 2, 0) < 10000000000000000000",
        "10000000000000000000 > COALESCE(7.5 % 2, 0)",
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

/// 0 除算は 22012。他テナントの n = 0 の行は新しい numeric 経路でも原因にも結果にもならない。
#[test]
fn composed_forms_keep_tenant_boundary_and_zero_division() {
    let (core, _p, _g) = setup("sql42-remnum-tenant");
    assert_eq!(code(&core, "t1", "SELECT (7.5 % 2) % 0"), "22012");
    for sql in [
        "SELECT id FROM t WHERE 7.5 % 2 + 1.5 % n > 0 LIMIT 10",
        "SELECT id FROM t WHERE COALESCE(1.5 % n, 0) >= 0 LIMIT 10",
        "SELECT id FROM t WHERE abs(1.5 % n) >= 0 LIMIT 10",
    ] {
        let r = query(&core, "t1", sql);
        assert_eq!(ids_sorted(&r), vec![1, 2, 3, 4, 5], "{sql}");
    }
}

/// 拒否される形は行・台帳・採番を残さない（同じ OPERATION_ID が新規として成功する）。
#[test]
fn rejected_forms_leave_no_side_effects() {
    let (core, _p, _g) = setup("sql42-remnum-sideeffect");
    let count = |c: &EngineCore| query(c, "t1", "SELECT id FROM t LIMIT 100").rows.len();
    let before = count(&core);
    for (i, sql) in [
        "INSERT INTO t (id, embedding, n, b, w, r) VALUES (50, '[0.5,0.1]', (7.5 % 2) % 0, 1, 1, 1.5) USING OPERATION_ID 'rej'",
        "INSERT INTO t (id, embedding, n, b, w, r) VALUES (51, '[0.5,0.1]', sqrt(7.5 % 2), 1, 1, 1.5) USING OPERATION_ID 'rej'",
    ]
    .into_iter()
    .enumerate()
    {
        assert!(run_opt(&core, "t1", sql).is_err(), "{i}: {sql}");
    }
    assert!(run_opt(
        &core,
        "t1",
        "UPDATE t SET n = sqrt(7.5 % 2) WHERE id = 1 USING OPERATION_ID 'rej2'"
    )
    .is_err());
    assert_eq!(count(&core), before);
    let r = query(&core, "t1", "SELECT n FROM t WHERE id = 1 LIMIT 1");
    assert!(
        matches!(&r.rows[0].cells[0], Cell::SignedInteger(1)),
        "{:?}",
        r.rows[0].cells[0]
    );
    // 同じ OPERATION_ID が台帳に残っていなければ新規として成功する。
    ok(
        &core,
        "t1",
        "INSERT INTO t (id, embedding, n, b, w, r) VALUES (50, '[0.5,0.1]', 1, 1, 1, 1.5) USING OPERATION_ID 'rej'",
    );
    assert_eq!(count(&core), before + 1);
}

/// 新しい形も CHECK に使え、再オープン後の再解析でも同じに効く。
#[test]
fn check_constraint_with_composed_remainder_survives_reopen() {
    let path = unique_db_path("sql42-remnum-check2");
    let _g = CleanupGuard(path.clone());
    {
        let core = open_core(&path);
        ok(
            &core,
            "t1",
            "CREATE TABLE c (n INTEGER, CHECK ((n % 1.5) + 1 > 1))",
        );
        ok(
            &core,
            "t1",
            "INSERT INTO c (n) VALUES (1) USING OPERATION_ID 'c1'",
        );
        assert_eq!(
            code(
                &core,
                "t1",
                "INSERT INTO c (n) VALUES (3) USING OPERATION_ID 'c2'"
            ),
            "23514"
        );
    }
    let core = open_core(&path);
    assert_eq!(
        code(
            &core,
            "t1",
            "INSERT INTO c (n) VALUES (6) USING OPERATION_ID 'c3'"
        ),
        "23514"
    );
    ok(
        &core,
        "t1",
        "INSERT INTO c (n) VALUES (4) USING OPERATION_ID 'c4'",
    );
}

/// INSERT の VALUES・DEFAULT の定数畳み込みは numeric の剰余を受理しない（`0A000`・行を残さない）。
///
/// tracked: #3534
#[test]
fn insert_values_folding_stays_rejected_without_side_effects() {
    let (core, _p, _g) = setup("sql42-remnum-insert");
    ok(&core, "t1", "CREATE TABLE q (n INTEGER, x NUMERIC(10,2))");
    for sql in [
        "INSERT INTO q (n, x) VALUES (1, 7.5 % 2 + 1) USING OPERATION_ID 'p1'",
        "INSERT INTO q (n) VALUES (CAST(7.5 % 2 + 1 AS integer)) USING OPERATION_ID 'p1'",
    ] {
        assert_eq!(code(&core, "t1", sql), "0A000", "{sql}");
    }
    assert!(query(&core, "t1", "SELECT n FROM q LIMIT 10")
        .rows
        .is_empty());
}

/// 非 numeric 結果の関数を深く入れ子にしても束縛量は `node_budget` で頭打ちになり、
/// 短い SQL が指数的な束縛を起こさず `54000` で拒否される。
#[test]
fn nested_non_numeric_function_binding_is_bounded() {
    let (core, _p, _g) = setup("sql42-remnum-nested-bound");
    let mut sql = "7.5 % 2".to_string();
    for _ in 0..40 {
        sql = format!("abs(CAST({sql} AS integer))");
    }
    let start = std::time::Instant::now();
    assert_eq!(code(&core, "t1", &format!("SELECT {sql}")), "54000");
    assert!(start.elapsed().as_secs() < 10);
}
