//! `UPDATE ... FROM`／`DELETE ... USING` の WHERE の `NOT`・`<>`・`IS [NOT] TRUE/FALSE/UNKNOWN` の結合テスト
//! （SQL-53 (b)・SQL-24・RLS-10・Issue #4368。親 #3534）。
//!
//! 更新・削除される行集合と件数は PG 17 の実測（`scripts/pg17_compare/dml_from_not_subquery_using/
//! negation.scn` と同じデータ）と同じ期待値で固定する。NULL を含む真偽列・数値列・NULL 補完行で、
//! 否定が三値論理どおり（NULL は更新・削除の対象にならない）に評価されることを確かめる。3 テナントでは、
//! 他テナントの Private 行を持つコアと持たないコアの結果が一致すること、拒否は行を変えないことを固定する。
//! ポインタ: `docs/design/update-from-delete-using.md`。

use engine::catalog::{ColumnDef, ColumnType, TableSchema};
use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::exec::Cell;
use engine::sql::mode::SessionState;
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::temp_db;
use temp_db::{unique_db_path, CleanupGuard};

fn table(name: &str, cols: Vec<ColumnDef>) -> TableSchema {
    let mut all = vec![ColumnDef::new("embedding", ColumnType::Vector(2), false)];
    all.extend(cols);
    TableSchema::new(name, all)
}

fn new_core(label: &str) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(label);
    let storage = Storage::open(&path).expect("open storage");
    let c = |n: &str, ty: ColumnType| ColumnDef::new(n, ty, true);
    for schema in [
        table(
            "t",
            vec![
                c("k", ColumnType::Text),
                c("x", ColumnType::Integer),
                c("f", ColumnType::Boolean),
                c("d", ColumnType::Date),
            ],
        ),
        table(
            "s",
            vec![
                c("k", ColumnType::Text),
                c("v", ColumnType::Integer),
                c("g", ColumnType::Boolean),
            ],
        ),
        table(
            "u",
            vec![
                c("k", ColumnType::Text),
                c("w", ColumnType::Integer),
                c("h", ColumnType::Boolean),
            ],
        ),
    ] {
        storage.create_table(&schema).expect("create table");
    }
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    (core, CleanupGuard(path))
}

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn run(core: &EngineCore, ctx: &PolicyContext, sql: &str) -> Result<SqlOutcome, SqlSurfaceError> {
    core.execute_sql_in_session(ctx, &mut SessionState::default(), sql)
}

fn lit_s(v: Option<&str>) -> String {
    v.map_or("NULL".to_string(), |s| format!("'{s}'"))
}

fn lit_i(v: Option<i64>) -> String {
    v.map_or("NULL".to_string(), |n| n.to_string())
}

fn lit_b(v: Option<bool>) -> String {
    v.map_or("NULL".to_string(), |b| b.to_string())
}

type TRow = (
    u64,
    Option<&'static str>,
    Option<i64>,
    Option<bool>,
    Option<&'static str>,
);
type SRow = (u64, Option<&'static str>, Option<i64>, Option<bool>);

const T_ROWS: [TRow; 6] = [
    (1, Some("a"), Some(10), Some(true), Some("2024-01-01")),
    (2, Some("b"), Some(20), Some(false), Some("2024-02-01")),
    (3, Some("c"), Some(30), None, Some("2024-03-01")),
    (4, None, Some(40), Some(true), None),
    (5, Some("a"), None, Some(false), Some("2024-01-01")),
    (6, Some("z"), Some(60), None, Some("2024-06-01")),
];
const S_ROWS: [SRow; 5] = [
    (1, Some("a"), Some(100), Some(true)),
    (2, Some("b"), Some(200), Some(false)),
    (3, Some("c"), Some(300), None),
    (4, Some("a"), Some(400), Some(true)),
    (5, None, Some(500), Some(false)),
];
const U_ROWS: [SRow; 4] = [
    (1, Some("a"), Some(7), Some(true)),
    (2, Some("b"), Some(8), None),
    (3, Some("z"), Some(9), Some(false)),
    (4, Some("a"), Some(45), None),
];

/// `id_base` を足した id で 3 表へ seed を入れる。
fn seed(core: &EngineCore, ctx: &PolicyContext, id_base: u64) {
    for (id, k, x, f, d) in T_ROWS {
        let d = d.map_or("NULL".to_string(), |s| format!("'{s}'"));
        run(
            core,
            ctx,
            &format!(
                "INSERT INTO t (id, embedding, k, x, f, d) VALUES ({}, '[0.1,0.2]', {}, {}, {}, {d})",
                id + id_base,
                lit_s(k),
                lit_i(x),
                lit_b(f)
            ),
        )
        .expect("insert t");
    }
    for (id, k, v, g) in S_ROWS {
        run(
            core,
            ctx,
            &format!(
                "INSERT INTO s (id, embedding, k, v, g) VALUES ({}, '[0.1,0.2]', {}, {}, {})",
                id + id_base,
                lit_s(k),
                lit_i(v),
                lit_b(g)
            ),
        )
        .expect("insert s");
    }
    for (id, k, w, h) in U_ROWS {
        run(
            core,
            ctx,
            &format!(
                "INSERT INTO u (id, embedding, k, w, h) VALUES ({}, '[0.1,0.2]', {}, {}, {})",
                id + id_base,
                lit_s(k),
                lit_i(w),
                lit_b(h)
            ),
        )
        .expect("insert u");
    }
}

fn rows_in<'a>(
    core: &'a EngineCore,
    ctx: &PolicyContext,
    session: &mut SessionState,
    txn: &mut engine::sql::transaction::SessionTransaction<'a>,
) -> Vec<(u64, Option<i64>)> {
    match core
        .execute_sql_in_txn(
            ctx,
            session,
            txn,
            "SELECT id, x FROM t ORDER BY id LIMIT 100",
        )
        .expect("scan t")
    {
        SqlOutcome::Query(r) => r
            .rows
            .iter()
            .map(|row| {
                let id = match row.cells.first() {
                    Some(Cell::Integer(n)) => *n,
                    other => panic!("unexpected id cell {other:?}"),
                };
                let x = match row.cells.get(1) {
                    Some(Cell::SignedInteger(n)) => Some(*n),
                    Some(Cell::Null) => None,
                    other => panic!("unexpected x cell {other:?}"),
                };
                (id, x)
            })
            .collect(),
        other => panic!("expected a query result, got {other:?}"),
    }
}

type Probed = (Result<u64, String>, Vec<(u64, Option<i64>)>);

/// 明示 Tx の中で 1 文を実行し、影響件数（エラーなら SQLSTATE）と実行後の t を返して ROLLBACK する。
fn probe(core: &EngineCore, ctx: &PolicyContext, sql: &str) -> Probed {
    let mut session = SessionState::default();
    let mut txn = core.new_session_transaction();
    core.execute_sql_in_txn(ctx, &mut session, &mut txn, "BEGIN")
        .expect("begin");
    let out = core
        .execute_sql_in_txn(ctx, &mut session, &mut txn, sql)
        .map(|o| match o {
            SqlOutcome::Update(u) => u.rows_affected,
            SqlOutcome::Delete(d) => d.rows_affected,
            other => panic!("{sql}: unexpected outcome {other:?}"),
        })
        .map_err(|e| e.wire_code().to_string());
    // 失敗した Tx は読めないため、失敗時は ROLLBACK 後に別 Tx で読み直す。
    let rows = if out.is_ok() {
        rows_in(core, ctx, &mut session, &mut txn)
    } else {
        Vec::new()
    };
    core.execute_sql_in_txn(ctx, &mut session, &mut txn, "ROLLBACK")
        .expect("rollback");
    let rows = if out.is_ok() {
        rows
    } else {
        let mut s2 = SessionState::default();
        let mut t2 = core.new_session_transaction();
        core.execute_sql_in_txn(ctx, &mut s2, &mut t2, "BEGIN")
            .expect("begin");
        let r = rows_in(core, ctx, &mut s2, &mut t2);
        core.execute_sql_in_txn(ctx, &mut s2, &mut t2, "ROLLBACK")
            .expect("rollback");
        r
    };
    (out, rows)
}

type Case = (
    &'static str,
    Result<(u64, Vec<(u64, Option<i64>)>), &'static str>,
    &'static str,
);

/// (文, PG 17 の結果〔影響件数と実行後の t の `(id, x)`、またはエラーの SQLSTATE〕, 種別)。
/// `Err("22000")` の 3 件は PG 17 が別の結果を返す形: 非 BOOLEAN 列への `IS TRUE`（PG は `42804`）と、
/// BOOLEAN 列同士の `<>`（PG は受理。本実装は順序比較を持たず拒否のまま。fail-closed）。
fn cases() -> Vec<Case> {
    vec![
        (
            "DELETE FROM t USING s WHERE t.k = s.k AND NOT (t.x = 10)",
            Ok((2, vec![(1, Some(10)), (4, Some(40)), (5, None), (6, Some(60))])),
            "DEL",
        ),
        (
            "DELETE FROM t USING s WHERE t.k = s.k AND NOT t.f",
            Ok((2, vec![(1, Some(10)), (3, Some(30)), (4, Some(40)), (6, Some(60))])),
            "DEL",
        ),
        (
            "DELETE FROM t USING s WHERE t.k = s.k AND NOT (t.f = true)",
            Ok((2, vec![(1, Some(10)), (3, Some(30)), (4, Some(40)), (6, Some(60))])),
            "DEL",
        ),
        (
            "DELETE FROM t USING s WHERE t.k = s.k AND t.x <> 10",
            Ok((2, vec![(1, Some(10)), (4, Some(40)), (5, None), (6, Some(60))])),
            "DEL",
        ),
        (
            "DELETE FROM t USING s WHERE t.k = s.k AND t.x != 20",
            Ok((2, vec![(2, Some(20)), (4, Some(40)), (5, None), (6, Some(60))])),
            "DEL",
        ),
        (
            "DELETE FROM t USING s WHERE t.k = s.k AND t.k <> 'a'",
            Ok((2, vec![(1, Some(10)), (4, Some(40)), (5, None), (6, Some(60))])),
            "DEL",
        ),
        (
            "DELETE FROM t USING s WHERE t.k = s.k AND t.f <> true",
            Ok((2, vec![(1, Some(10)), (3, Some(30)), (4, Some(40)), (6, Some(60))])),
            "DEL",
        ),
        (
            "DELETE FROM t USING s WHERE t.k = s.k AND t.d <> '2024-01-01'",
            Ok((2, vec![(1, Some(10)), (4, Some(40)), (5, None), (6, Some(60))])),
            "DEL",
        ),
        (
            "DELETE FROM t USING s WHERE t.k = s.k AND t.k NOT LIKE 'a%'",
            Ok((2, vec![(1, Some(10)), (4, Some(40)), (5, None), (6, Some(60))])),
            "DEL",
        ),
        (
            "DELETE FROM t USING s WHERE t.k = s.k AND t.k NOT IN ('a', 'z')",
            Ok((2, vec![(1, Some(10)), (4, Some(40)), (5, None), (6, Some(60))])),
            "DEL",
        ),
        (
            "DELETE FROM t USING s WHERE t.k = s.k AND t.x NOT IN (10, 20)",
            Ok((1, vec![(1, Some(10)), (2, Some(20)), (4, Some(40)), (5, None), (6, Some(60))])),
            "DEL",
        ),
        (
            "DELETE FROM t USING s WHERE t.k = s.k AND NOT (t.x = 10 OR t.x = 20)",
            Ok((1, vec![(1, Some(10)), (2, Some(20)), (4, Some(40)), (5, None), (6, Some(60))])),
            "DEL",
        ),
        (
            "DELETE FROM t USING s WHERE t.k = s.k AND NOT (t.x = 10 AND t.f)",
            Ok((3, vec![(1, Some(10)), (4, Some(40)), (6, Some(60))])),
            "DEL",
        ),
        (
            "DELETE FROM t USING s WHERE t.k = s.k AND NOT NOT (t.x = 10)",
            Ok((1, vec![(2, Some(20)), (3, Some(30)), (4, Some(40)), (5, None), (6, Some(60))])),
            "DEL",
        ),
        (
            "DELETE FROM t USING s WHERE t.k = s.k AND t.x <> s.v",
            Ok((3, vec![(4, Some(40)), (5, None), (6, Some(60))])),
            "DEL",
        ),
        (
            "DELETE FROM t USING s WHERE t.k = s.k AND t.k <> s.k",
            Ok((0, vec![(1, Some(10)), (2, Some(20)), (3, Some(30)), (4, Some(40)), (5, None), (6, Some(60))])),
            "DEL",
        ),
        (
            "DELETE FROM t USING s WHERE t.k = s.k AND t.f <> s.g",
            Err("22000"),
            "DEL",
        ),
        (
            "DELETE FROM t USING s WHERE t.k = s.k AND NOT (t.x < s.v)",
            Ok((0, vec![(1, Some(10)), (2, Some(20)), (3, Some(30)), (4, Some(40)), (5, None), (6, Some(60))])),
            "DEL",
        ),
        (
            "DELETE FROM t USING s WHERE t.k = s.k AND (NOT (t.x = 10) OR s.v = 400)",
            Ok((4, vec![(4, Some(40)), (6, Some(60))])),
            "DEL",
        ),
        (
            "DELETE FROM t USING s WHERE t.k = s.k AND NOT (t.x = 10 OR s.v = 400)",
            Ok((2, vec![(1, Some(10)), (4, Some(40)), (5, None), (6, Some(60))])),
            "DEL",
        ),
        (
            "DELETE FROM t USING s WHERE t.k = s.k AND NOT (s.v = 100)",
            Ok((4, vec![(4, Some(40)), (6, Some(60))])),
            "DEL",
        ),
        (
            "DELETE FROM t USING s WHERE t.k = s.k AND NOT s.g",
            Ok((1, vec![(1, Some(10)), (3, Some(30)), (4, Some(40)), (5, None), (6, Some(60))])),
            "DEL",
        ),
        (
            "DELETE FROM t USING s WHERE t.k = s.k AND s.v <> 100",
            Ok((4, vec![(4, Some(40)), (6, Some(60))])),
            "DEL",
        ),
        (
            "DELETE FROM t USING s WHERE t.k = s.k AND t.f IS TRUE",
            Ok((1, vec![(2, Some(20)), (3, Some(30)), (4, Some(40)), (5, None), (6, Some(60))])),
            "DEL",
        ),
        (
            "DELETE FROM t USING s WHERE t.k = s.k AND t.f IS NOT TRUE",
            Ok((3, vec![(1, Some(10)), (4, Some(40)), (6, Some(60))])),
            "DEL",
        ),
        (
            "DELETE FROM t USING s WHERE t.k = s.k AND t.f IS FALSE",
            Ok((2, vec![(1, Some(10)), (3, Some(30)), (4, Some(40)), (6, Some(60))])),
            "DEL",
        ),
        (
            "DELETE FROM t USING s WHERE t.k = s.k AND t.f IS NOT FALSE",
            Ok((2, vec![(2, Some(20)), (4, Some(40)), (5, None), (6, Some(60))])),
            "DEL",
        ),
        (
            "DELETE FROM t USING s WHERE t.k = s.k AND t.f IS UNKNOWN",
            Ok((1, vec![(1, Some(10)), (2, Some(20)), (4, Some(40)), (5, None), (6, Some(60))])),
            "DEL",
        ),
        (
            "DELETE FROM t USING s WHERE t.k = s.k AND t.f IS NOT UNKNOWN",
            Ok((3, vec![(3, Some(30)), (4, Some(40)), (6, Some(60))])),
            "DEL",
        ),
        (
            "DELETE FROM t USING s WHERE t.k = s.k AND NOT (t.f IS TRUE)",
            Ok((3, vec![(1, Some(10)), (4, Some(40)), (6, Some(60))])),
            "DEL",
        ),
        (
            "DELETE FROM t USING s WHERE t.k = s.k AND NOT (t.f IS NOT TRUE)",
            Ok((1, vec![(2, Some(20)), (3, Some(30)), (4, Some(40)), (5, None), (6, Some(60))])),
            "DEL",
        ),
        (
            "DELETE FROM t USING s WHERE t.k = s.k AND NOT (t.f IS FALSE)",
            Ok((2, vec![(2, Some(20)), (4, Some(40)), (5, None), (6, Some(60))])),
            "DEL",
        ),
        (
            "DELETE FROM t USING s WHERE t.k = s.k AND NOT (t.f IS UNKNOWN)",
            Ok((3, vec![(3, Some(30)), (4, Some(40)), (6, Some(60))])),
            "DEL",
        ),
        (
            "DELETE FROM t USING s WHERE t.k = s.k AND s.g IS TRUE",
            Ok((2, vec![(2, Some(20)), (3, Some(30)), (4, Some(40)), (6, Some(60))])),
            "DEL",
        ),
        (
            "DELETE FROM t USING s WHERE t.k = s.k AND (t.f IS NOT TRUE OR s.g IS TRUE)",
            Ok((4, vec![(4, Some(40)), (6, Some(60))])),
            "DEL",
        ),
        (
            "DELETE FROM t USING s WHERE t.k = s.k AND t.x IS TRUE",
            Err("22000"),
            "DEL",
        ),
        (
            "DELETE FROM t USING s WHERE t.k = s.k AND t.k IS TRUE",
            Err("22000"),
            "DEL",
        ),
        (
            "DELETE FROM t USING s WHERE t.k = s.k AND NOT (t.k IS NULL)",
            Ok((4, vec![(4, Some(40)), (6, Some(60))])),
            "DEL",
        ),
        (
            "DELETE FROM t USING s WHERE t.k = s.k AND NOT (t.x IS NULL)",
            Ok((3, vec![(4, Some(40)), (5, None), (6, Some(60))])),
            "DEL",
        ),
        (
            "DELETE FROM t USING s WHERE t.k = s.k AND NOT (t.f = s.g)",
            Err("22000"),
            "DEL",
        ),
        (
            "DELETE FROM t USING s WHERE NOT (t.k = s.k)",
            Ok((5, vec![(4, Some(40))])),
            "DEL",
        ),
        (
            "DELETE FROM t USING s WHERE NOT (t.k = s.k) AND t.x = 10",
            Ok((1, vec![(2, Some(20)), (3, Some(30)), (4, Some(40)), (5, None), (6, Some(60))])),
            "DEL",
        ),
        (
            "DELETE FROM t USING s WHERE t.k <> s.k",
            Ok((5, vec![(4, Some(40))])),
            "DEL",
        ),
        (
            "UPDATE t SET x = 0 FROM s WHERE t.k = s.k AND NOT (t.x = 10)",
            Ok((2, vec![(1, Some(10)), (2, Some(0)), (3, Some(0)), (4, Some(40)), (5, None), (6, Some(60))])),
            "UPD",
        ),
        (
            "UPDATE t SET x = 0 FROM s WHERE t.k = s.k AND t.f IS NOT TRUE",
            Ok((3, vec![(1, Some(10)), (2, Some(0)), (3, Some(0)), (4, Some(40)), (5, Some(0)), (6, Some(60))])),
            "UPD",
        ),
        (
            "UPDATE t SET x = 0 FROM s WHERE t.x <> 10 AND t.k = s.k",
            Ok((2, vec![(1, Some(10)), (2, Some(0)), (3, Some(0)), (4, Some(40)), (5, None), (6, Some(60))])),
            "UPD",
        ),
        (
            "UPDATE t SET x = 0 FROM s WHERE t.k = s.k AND NOT t.f",
            Ok((2, vec![(1, Some(10)), (2, Some(0)), (3, Some(30)), (4, Some(40)), (5, Some(0)), (6, Some(60))])),
            "UPD",
        ),
        (
            "DELETE FROM t USING s LEFT JOIN u ON s.k = u.k WHERE t.k = s.k AND NOT (u.w = 7)",
            Ok((3, vec![(3, Some(30)), (4, Some(40)), (6, Some(60))])),
            "DEL",
        ),
        (
            "DELETE FROM t USING s LEFT JOIN u ON s.k = u.k WHERE t.k = s.k AND u.w <> 7",
            Ok((3, vec![(3, Some(30)), (4, Some(40)), (6, Some(60))])),
            "DEL",
        ),
        (
            "DELETE FROM t USING s LEFT JOIN u ON s.k = u.k WHERE t.k = s.k AND u.h IS NOT TRUE",
            Ok((4, vec![(4, Some(40)), (6, Some(60))])),
            "DEL",
        ),
        (
            "DELETE FROM t USING s LEFT JOIN u ON s.k = u.k WHERE t.k = s.k AND NOT u.h",
            Ok((0, vec![(1, Some(10)), (2, Some(20)), (3, Some(30)), (4, Some(40)), (5, None), (6, Some(60))])),
            "DEL",
        ),
        (
            "DELETE FROM t USING s LEFT JOIN u ON s.k = u.k WHERE t.k = s.k AND u.w NOT IN (7, 8)",
            Ok((2, vec![(2, Some(20)), (3, Some(30)), (4, Some(40)), (6, Some(60))])),
            "DEL",
        ),
        (
            "DELETE FROM t USING s LEFT JOIN u ON s.k = u.k WHERE t.k = s.k AND (NOT (u.w = 7) OR t.x = 10)",
            Ok((3, vec![(3, Some(30)), (4, Some(40)), (6, Some(60))])),
            "DEL",
        ),
        (
            "DELETE FROM t USING s JOIN u ON s.k = u.k WHERE t.k = s.k AND t.x <> u.w",
            Ok((2, vec![(3, Some(30)), (4, Some(40)), (5, None), (6, Some(60))])),
            "DEL",
        ),
        (
            "DELETE FROM t USING s, u WHERE t.k = s.k AND s.k = u.k AND NOT (u.w = 45)",
            Ok((3, vec![(3, Some(30)), (4, Some(40)), (6, Some(60))])),
            "DEL",
        ),
        (
            "DELETE FROM t USING s, u WHERE t.k = s.k AND s.k = u.k AND (NOT (u.h) OR t.x <> 10)",
            Ok((1, vec![(1, Some(10)), (3, Some(30)), (4, Some(40)), (5, None), (6, Some(60))])),
            "DEL",
        ),
        (
            "DELETE FROM t USING s, u WHERE t.k = s.k AND s.k = u.k AND u.h IS NOT TRUE",
            Ok((3, vec![(3, Some(30)), (4, Some(40)), (6, Some(60))])),
            "DEL",
        ),
        (
            "DELETE FROM t USING s LEFT JOIN u ON s.k = u.k WHERE t.k = s.k AND u.h IS UNKNOWN",
            Ok((4, vec![(4, Some(40)), (6, Some(60))])),
            "DEL",
        ),
        (
            "UPDATE t SET x = 0 FROM s LEFT JOIN u ON s.k = u.k WHERE t.k = s.k AND NOT (u.w = 7)",
            Ok((3, vec![(1, Some(0)), (2, Some(0)), (3, Some(30)), (4, Some(40)), (5, Some(0)), (6, Some(60))])),
            "UPD",
        ),

    ]
}

fn assert_cases(core: &EngineCore, ctx: &PolicyContext, label: &str) {
    let initial = {
        let mut session = SessionState::default();
        let mut txn = core.new_session_transaction();
        core.execute_sql_in_txn(ctx, &mut session, &mut txn, "BEGIN")
            .expect("begin");
        let r = rows_in(core, ctx, &mut session, &mut txn);
        core.execute_sql_in_txn(ctx, &mut session, &mut txn, "ROLLBACK")
            .expect("rollback");
        r
    };
    for (sql, want, _kind) in cases() {
        let (got, rows) = probe(core, ctx, sql);
        match want {
            Ok((n, expect_rows)) => {
                assert_eq!(got, Ok(n), "{label}: {sql}");
                assert_eq!(rows, expect_rows, "{label}: {sql}");
            }
            Err(code) => {
                assert_eq!(got, Err(code.to_string()), "{label}: {sql}");
                assert_eq!(
                    rows, initial,
                    "{label}: rejected statement changed rows: {sql}"
                );
            }
        }
    }
}

/// 否定・`<>`・`IS` 系は PG 17 と同じ行集合を更新・削除する（NULL・NULL 補完行を含む）。
#[test]
fn negation_forms_match_pg17() {
    let alice = ctx("alice");
    let (core, _g) = new_core("sql53-neg-pg17");
    seed(&core, &alice, 0);
    assert_cases(&core, &alice, "alice only");
}

/// 他テナントの Private 行（結合・否定が真になる値）を持つコアでも alice の結果は変わらず、
/// 他テナントの行は書き換えられない。
#[test]
fn negation_forms_ignore_other_tenants_rows() {
    let (alice, bob, carol) = (ctx("alice"), ctx("bob"), ctx("carol"));
    let (core, _g) = new_core("sql53-neg-tenants");
    seed(&core, &alice, 0);
    seed(&core, &bob, 1000);
    seed(&core, &carol, 2000);
    assert_cases(&core, &alice, "with other tenants");
    // 他テナントの行は、alice の文の前後で変わらない。
    for who in [&bob, &carol] {
        let (_, rows) = probe(
            &core,
            who,
            "DELETE FROM t USING s WHERE t.k = s.k AND NOT (t.x = 10)",
        );
        assert_eq!(rows.len(), 4, "own rows are deleted only for the caller");
    }
    let (_, rows) = probe(
        &core,
        &alice,
        "DELETE FROM t USING s WHERE t.k = s.k AND NOT (t.x = 10)",
    );
    assert!(
        rows.iter().all(|(id, _)| *id < 1000),
        "foreign rows leaked: {rows:?}"
    );
}

/// 自動コミットでも PG 17 と同じ行が変わる（`NOT` と `IS NOT TRUE` は NULL の扱いが違う）。
#[test]
fn autocommit_negation_changes_expected_rows() {
    let alice = ctx("alice");
    let (core, _g) = new_core("sql53-neg-auto");
    seed(&core, &alice, 0);
    let out = run(
        &core,
        &alice,
        "DELETE FROM t USING s WHERE t.k = s.k AND t.f IS NOT TRUE",
    )
    .expect("delete");
    assert!(matches!(out, SqlOutcome::Delete(d) if d.rows_affected == 3));
    let out = run(
        &core,
        &alice,
        "DELETE FROM t USING s WHERE t.k = s.k AND t.f IS TRUE",
    )
    .expect("delete");
    assert!(
        matches!(out, SqlOutcome::Delete(d) if d.rows_affected == 1),
        "{out:?}"
    );
}

/// 拒否する形（SQLSTATE は PG 17 と同じ類）は行を変えない。`$n` は従来の位置規則のまま。
#[test]
fn rejected_forms_keep_rows_unchanged() {
    let alice = ctx("alice");
    let (core, _g) = new_core("sql53-neg-reject");
    seed(&core, &alice, 0);
    for (sql, want) in [
        (
            "DELETE FROM t USING s WHERE t.k = s.k AND t.x IS DISTINCT FROM 10",
            "42601",
        ),
        (
            "DELETE FROM t USING s WHERE t.k = s.k AND t.x IS TRUE",
            "22000",
        ),
        ("DELETE FROM t USING s WHERE t.k = s.k AND NOT t.x", "22000"),
    ] {
        let (got, rows) = probe(&core, &alice, sql);
        assert_eq!(got, Err(want.to_string()), "{sql}");
        assert_eq!(rows.len(), 6, "{sql}");
    }
}

/// BOOLEAN 列名が `"not"`・`"true"`・`"false"` の裸参照は、否定演算子・予約語と誤読されず受理する。
#[test]
fn quoted_boolean_word_columns_are_accepted() {
    let path = unique_db_path("dml_from_quoted_bool_words");
    let _guard = CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    let c = |n: &str, ty: ColumnType| ColumnDef::new(n, ty, true);
    storage
        .create_table(&table(
            "q",
            vec![
                c("k", ColumnType::Text),
                c("not", ColumnType::Boolean),
                c("true", ColumnType::Boolean),
                c("false", ColumnType::Boolean),
            ],
        ))
        .expect("create q");
    storage
        .create_table(&table("r", vec![c("k", ColumnType::Text)]))
        .expect("create r");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    let cx = ctx("tenant_a");
    run(
        &core,
        &cx,
        "INSERT INTO q (id, embedding, k, \"not\", \"true\", \"false\") VALUES (1, '[0,0]', 'a', true, true, false)",
    )
    .expect("insert q");
    run(
        &core,
        &cx,
        "INSERT INTO r (id, embedding, k) VALUES (1, '[0,0]', 'a')",
    )
    .expect("insert r");
    for wh in [
        "\"not\"",
        "(\"not\")",
        "\"not\" AND q.k = r.k",
        "q.k = r.k AND \"not\"",
        "\"true\" IS TRUE",
        "\"false\" <> true",
    ] {
        let sql = format!("UPDATE q SET k = 'b' FROM r WHERE {wh}");
        run(&core, &cx, &sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    }
}

/// 列名 `"not"` の裸参照が各終端（AND・OR・閉じ括弧・句末・USING）の直前でも列名として受理される。
#[test]
fn quoted_not_column_before_each_terminator() {
    let path = unique_db_path("dml_from_quoted_not_terminators");
    let _guard = CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    let c = |n: &str, ty: ColumnType| ColumnDef::new(n, ty, true);
    storage
        .create_table(&table(
            "q",
            vec![c("k", ColumnType::Text), c("not", ColumnType::Boolean)],
        ))
        .expect("create q");
    storage
        .create_table(&table("r", vec![c("k", ColumnType::Text)]))
        .expect("create r");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    let cx = ctx("tenant_a");
    run(
        &core,
        &cx,
        "INSERT INTO q (id, embedding, k, \"not\") VALUES (1, '[0,0]', 'a', true)",
    )
    .expect("insert q");
    run(
        &core,
        &cx,
        "INSERT INTO r (id, embedding, k) VALUES (1, '[0,0]', 'a')",
    )
    .expect("insert r");
    for sql in [
        "UPDATE q SET k = 'b' FROM r WHERE \"not\" AND q.k = r.k",
        "UPDATE q SET k = 'b' FROM r WHERE q.k = r.k AND \"not\"",
        "UPDATE q SET k = 'b' FROM r WHERE \"not\" OR q.k = r.k",
        "UPDATE q SET k = 'b' FROM r WHERE (\"not\")",
        "UPDATE q SET k = 'b' FROM r WHERE \"not\"",
        "UPDATE q SET k = 'b' FROM r WHERE \"not\" USING OPERATION_ID 'op1'",
        "DELETE FROM q USING r WHERE \"not\" USING OPERATION_ID 'op2'",
        "DELETE FROM q USING r WHERE q.k = r.k AND \"not\"",
    ] {
        run(&core, &cx, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    }
}
