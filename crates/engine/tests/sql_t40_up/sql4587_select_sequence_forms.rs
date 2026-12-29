//! `SELECT` の採番の行に依存する式・条件つきの枝・`FROM` なしの `WHERE`・採番項目を参照する
//! `ORDER BY`・`WITH TIES`・行ロック句
//! （SQL-40・SQL-80・TABLE-24 のポインタ、Issue #4587。設計記録: `docs/design/sequence-namespace-and-ledger.md`）。
//!
//! 値・消費数は PostgreSQL 17 の実測（使い捨てコンテナ）の絶対値で固定する。

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::exec::Cell;
use engine::sql::mode::SessionState;
use engine::sql::transaction::SessionTransaction;
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::temp_db;
use temp_db::{unique_db_path, CleanupGuard};

fn new_core(label: &str) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(label);
    let storage = Storage::open(&path).expect("open storage");
    (
        EngineCore::from_storage(storage, Box::new(CpuScalarProvider))
            .with_write_lock_wait(std::time::Duration::from_millis(150)),
        CleanupGuard(path),
    )
}

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn ddl_session() -> SessionState {
    let mut session = SessionState::default();
    session.allow_ddl();
    session
}

fn auto_as(
    core: &EngineCore,
    tenant: &str,
    s: &mut SessionState,
    sql: &str,
) -> Result<SqlOutcome, SqlSurfaceError> {
    core.execute_sql_in_session(&ctx(tenant), s, sql)
}

fn auto(core: &EngineCore, s: &mut SessionState, sql: &str) -> Result<SqlOutcome, SqlSurfaceError> {
    auto_as(core, "alice", s, sql)
}

fn tx<'a>(
    core: &'a EngineCore,
    s: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> Result<SqlOutcome, SqlSurfaceError> {
    core.execute_sql_in_txn(&ctx("alice"), s, txn, sql)
}

fn code(r: Result<SqlOutcome, SqlSurfaceError>) -> &'static str {
    r.expect_err("must fail").wire_code()
}

fn query(out: Result<SqlOutcome, SqlSurfaceError>) -> engine::sql::exec::QueryResult {
    let SqlOutcome::Query(q) = out.unwrap_or_else(|e| panic!("{e:?}")) else {
        panic!("expected a query result");
    };
    q
}

/// 全セルを整数（`NULL` は `None`）として行ごとに読む。
fn grid(out: Result<SqlOutcome, SqlSurfaceError>) -> Vec<Vec<Option<i64>>> {
    query(out)
        .rows
        .iter()
        .map(|r| {
            r.cells
                .iter()
                .map(|c| match c {
                    Cell::SignedInteger(v) => Some(*v),
                    Cell::Integer(v) => Some(i64::try_from(*v).expect("fits")),
                    Cell::Null => None,
                    other => panic!("unexpected cell: {other:?}"),
                })
                .collect()
        })
        .collect()
}

fn next(core: &EngineCore, s: &mut SessionState, seq: &str) -> i64 {
    grid(auto(core, s, &format!("SELECT nextval('{seq}')")))[0][0].expect("value")
}

fn some(v: &[i64]) -> Vec<Option<i64>> {
    v.iter().map(|x| Some(*x)).collect()
}

fn setup_rows(label: &str, vals: &[i64]) -> (EngineCore, CleanupGuard, SessionState) {
    let (core, g) = new_core(label);
    let mut s = ddl_session();
    auto(&core, &mut s, "CREATE SEQUENCE sq START 1").unwrap();
    auto(&core, &mut s, "CREATE TABLE t (a INTEGER)").unwrap();
    for v in vals {
        auto(&core, &mut s, &format!("INSERT INTO t (a) VALUES ({v})")).unwrap();
    }
    (core, g, s)
}

/// 実行後の次の払い出し値（= 1 + 消費数）。
fn consumed(core: &EngineCore, s: &mut SessionState) -> i64 {
    next(core, s, "sq") - 1
}

fn rows(sql: &str, vals: &[i64]) -> (Vec<Vec<Option<i64>>>, i64) {
    let (core, _g, mut s) = setup_rows("sql4363_rows", vals);
    let g = grid(auto(&core, &mut s, sql));
    (g, consumed(&core, &mut s))
}

fn pairs(v: &[(i64, i64)]) -> Vec<Vec<Option<i64>>> {
    v.iter().map(|(a, b)| vec![Some(*a), Some(*b)]).collect()
}

/// 3,1,2 の順に挿入した表へ `sql` を流し、(結果, 消費数) を返す。
fn run(sql: &str) -> (Vec<Vec<Option<i64>>>, i64) {
    rows(sql, &[3, 1, 2])
}

fn col(v: &[i64]) -> Vec<Vec<Option<i64>>> {
    v.iter().map(|x| vec![Some(*x)]).collect()
}

#[test]
fn row_dependent_expressions() {
    for (sql, want, used) in [
        ("SELECT a + nextval('sq') FROM t", col(&[4, 3, 5]), 3),
        (
            "SELECT a + nextval('sq') FROM t ORDER BY a",
            col(&[2, 4, 6]),
            3,
        ),
        (
            "SELECT a + nextval('sq') FROM t ORDER BY a DESC LIMIT 1 OFFSET 1",
            col(&[4]),
            2,
        ),
        (
            "SELECT a + nextval('sq') FROM t WHERE a > 1",
            col(&[4, 4]),
            2,
        ),
        (
            "SELECT nextval('sq') + a, nextval('sq') FROM t",
            pairs(&[(4, 2), (4, 4), (7, 6)]),
            6,
        ),
        ("SELECT NULLIF(a, nextval('sq')) FROM t", col(&[3, 1, 2]), 3),
    ] {
        assert_eq!(run(sql), (want, used), "{sql}");
    }
}

#[test]
fn conditional_branches_consume_only_when_reached() {
    for (sql, want, used) in [
        (
            "SELECT CASE WHEN a > 1 THEN nextval('sq') ELSE 0 END, a FROM t",
            pairs(&[(1, 3), (0, 1), (2, 2)]),
            2,
        ),
        (
            "SELECT CASE WHEN a > 1 THEN nextval('sq') ELSE 0 END, a FROM t ORDER BY a",
            pairs(&[(0, 1), (1, 2), (2, 3)]),
            2,
        ),
        (
            "SELECT COALESCE(a, nextval('sq')) FROM t",
            col(&[3, 1, 2]),
            0,
        ),
        (
            "SELECT COALESCE(NULLIF(a, 1), nextval('sq')) FROM t",
            col(&[3, 1, 2]),
            1,
        ),
        (
            "SELECT CASE a WHEN 1 THEN nextval('sq') WHEN nextval('sq') THEN 100 ELSE 0 END FROM t",
            col(&[0, 2, 0]),
            3,
        ),
        (
            "SELECT CASE WHEN 1 = 1 THEN 1 ELSE nextval('sq') END",
            col(&[1]),
            0,
        ),
        (
            "SELECT CASE WHEN 1 = 0 THEN 1 ELSE nextval('sq') END",
            col(&[1]),
            1,
        ),
        ("SELECT COALESCE(1, nextval('sq'))", col(&[1]), 0),
        ("SELECT COALESCE(NULL, nextval('sq'))", col(&[1]), 1),
        (
            "SELECT CASE nextval('sq') WHEN 1 THEN 10 WHEN 2 THEN 20 END FROM t",
            vec![some(&[10]), some(&[20]), vec![None]],
            3,
        ),
        // 到達しない外側の枝の中は起動しない。
        (
            "SELECT CASE WHEN 1 = 0 THEN COALESCE(NULL, nextval('sq')) ELSE 7 END",
            col(&[7]),
            0,
        ),
        (
            "SELECT CASE WHEN a > 2 THEN COALESCE(NULL, nextval('sq')) ELSE 7 END FROM t",
            col(&[1, 7, 7]),
            1,
        ),
    ] {
        assert_eq!(run(sql), (want, used), "{sql}");
    }
}

#[test]
fn where_clause_without_from() {
    for (sql, want, used) in [
        ("SELECT 1 WHERE nextval('sq') > 0", col(&[1]), 1),
        ("SELECT nextval('sq') WHERE nextval('sq') > 0", col(&[2]), 2),
        (
            "SELECT nextval('sq') WHERE nextval('sq') > 100",
            col(&[]),
            1,
        ),
        ("SELECT 1 WHERE nextval('sq') > 0 LIMIT 0", col(&[]), 0),
        ("SELECT 1 WHERE nextval('sq') > 0 OFFSET 1", col(&[]), 1),
        (
            "SELECT nextval('sq') WHERE nextval('sq') > 0 LIMIT 0",
            col(&[]),
            0,
        ),
    ] {
        assert_eq!(run(sql), (want, used), "{sql}");
    }
}

#[test]
fn result_names_follow_the_original_expression() {
    let (core, _g, mut s) = setup_rows("sql4587_names", &[3]);
    let q = query(auto(
        &core,
        &mut s,
        "SELECT a + nextval('sq'), NULLIF(a, nextval('sq')), COALESCE(a, nextval('sq')), \
         CASE WHEN a > 0 THEN nextval('sq') END, nextval('sq')::text, a AS v FROM t",
    ));
    let names: Vec<String> = q
        .columns
        .iter()
        .map(|c| match c {
            engine::sql::exec::ColumnMeta::Computed { name, .. }
            | engine::sql::exec::ColumnMeta::Scalar { name, .. } => name.clone(),
            other => panic!("unexpected column: {other:?}"),
        })
        .collect();
    assert_eq!(
        names,
        ["?column?", "nullif", "coalesce", "case", "nextval", "v"]
    );
}

#[test]
fn rollback_does_not_rewind() {
    let (core, _g, mut s) = setup_rows("sql4587_rollback", &[3, 1, 2]);
    let mut txn = core.new_session_transaction();
    tx(&core, &mut s, &mut txn, "BEGIN").unwrap();
    let got = grid(tx(
        &core,
        &mut s,
        &mut txn,
        "SELECT a + nextval('sq') FROM t",
    ));
    assert_eq!(got, col(&[4, 3, 5]));
    tx(&core, &mut s, &mut txn, "ROLLBACK").unwrap();
    assert_eq!(consumed(&core, &mut s), 3);
}

// tracked: #3534
#[test]
fn failures_and_rejected_forms() {
    let (core, _g, mut s) = setup_rows("sql4587_reject", &[3, 1, 2]);
    // 採番の前に失敗する形（消費 0）。
    for (sql, want) in [
        ("SELECT nosuch + nextval('sq') FROM t", "42703"),
        ("SELECT id + nextval('sq') FROM t", "42703"),
        ("SELECT nextval('sq'::text) + a FROM t", "0A000"),
    ] {
        assert_eq!(code(auto(&core, &mut s, sql)), want, "{sql}");
    }
    assert_eq!(consumed(&core, &mut s), 0);
}

#[test]
fn order_by_referencing_the_item_numbers_in_scan_order() {
    let desc = pairs(&[(3, 2), (2, 1), (1, 3)]);
    for (sql, want, used) in [
        (
            "SELECT nextval('sq') AS n, a FROM t ORDER BY n DESC",
            desc.clone(),
            3,
        ),
        (
            "SELECT nextval('sq') AS n, a FROM t ORDER BY n DESC LIMIT 1",
            pairs(&[(3, 2)]),
            3,
        ),
        (
            "SELECT nextval('sq'), a FROM t ORDER BY 1 DESC LIMIT 1",
            pairs(&[(3, 2)]),
            3,
        ),
        (
            "SELECT nextval('sq'), a FROM t ORDER BY nextval DESC",
            desc.clone(),
            3,
        ),
        (
            "SELECT nextval('sq'), a FROM t ORDER BY nextval('sq') DESC",
            desc.clone(),
            3,
        ),
        (
            "SELECT nextval('sq') AS n, a FROM t ORDER BY a, n",
            pairs(&[(2, 1), (3, 2), (1, 3)]),
            3,
        ),
    ] {
        assert_eq!(run(sql), (want, used), "{sql}");
    }
    let four = [1, 2, 3, 4];
    for (sql, want, used) in [
        (
            "SELECT a * 0 + nextval('sq') AS n, a FROM t ORDER BY n DESC LIMIT 1 OFFSET 1",
            pairs(&[(3, 3)]),
            4,
        ),
        (
            "SELECT nextval('sq') % 2 AS n, a FROM t ORDER BY n, a DESC LIMIT 3",
            pairs(&[(0, 4), (0, 2), (1, 3)]),
            4,
        ),
        (
            "SELECT nextval('sq') AS n, a FROM t ORDER BY n FETCH FIRST 1 ROWS WITH TIES",
            pairs(&[(1, 1)]),
            4,
        ),
    ] {
        assert_eq!(rows(sql, &four), (want, used), "{sql}");
    }
}

#[test]
fn with_ties_consumes_the_following_row() {
    assert_eq!(
        run("SELECT nextval('sq'), a FROM t ORDER BY a FETCH FIRST 1 ROWS WITH TIES"),
        (pairs(&[(1, 1)]), 2)
    );
    let d = [1, 1, 2];
    for (clause, want, used) in [
        ("FETCH FIRST 1 ROWS WITH TIES", pairs(&[(1, 1), (2, 1)]), 3),
        ("FETCH FIRST 2 ROWS WITH TIES", pairs(&[(1, 1), (2, 1)]), 3),
        (
            "FETCH FIRST 3 ROWS WITH TIES",
            pairs(&[(1, 1), (2, 1), (3, 2)]),
            3,
        ),
        ("OFFSET 1 FETCH FIRST 1 ROWS WITH TIES", pairs(&[(2, 1)]), 3),
        ("OFFSET 9 FETCH FIRST 1 ROWS WITH TIES", pairs(&[]), 3),
    ] {
        let sql = format!("SELECT nextval('sq'), a FROM t ORDER BY a {clause}");
        assert_eq!(rows(&sql, &d), (want, used), "{sql}");
    }
}

#[test]
fn row_locking_clauses() {
    for clause in ["FOR UPDATE", "FOR SHARE"] {
        let sql = format!("SELECT nextval('sq') FROM t {clause}");
        assert_eq!(run(&sql), (col(&[1, 2, 3]), 3), "{sql}");
    }
    assert_eq!(
        run("SELECT nextval('sq'), a FROM t ORDER BY a LIMIT 1 FOR UPDATE"),
        (pairs(&[(1, 1)]), 1)
    );
}

// tracked: #3534
#[test]
fn unsupported_order_and_describe() {
    let (core, _g, mut s) = setup_rows("sql4587_order_rej", &[3, 1, 2]);
    for sql in [
        "SELECT nextval('sq') AS n, nextval('sq') AS m FROM t ORDER BY n",
        "SELECT nextval('sq') AS n, a FROM t ORDER BY n, abs(a)",
        "SELECT nextval('sq') FROM t ORDER BY abs(nextval('sq'))",
    ] {
        assert_eq!(code(auto(&core, &mut s, sql)), "0A000", "{sql}");
    }
    let prepared = core
        .parse_sql_prepared("SELECT nextval('sq') AS n, a FROM t ORDER BY n, a LIMIT 1")
        .unwrap_or_else(|e| panic!("{e:?}"));
    let cols = core
        .describe_prepared_in_session(&s, &prepared)
        .unwrap_or_else(|e| panic!("{e:?}"))
        .expect("columns");
    assert_eq!(cols.len(), 2);
    assert_eq!(consumed(&core, &mut s), 0);
}

// tracked: #3534
/// 修飾付きのキー（入力列を指す）が採番項目や別の式の出力名と重なる形は、採番の前に拒否する。
#[test]
fn qualified_order_key_colliding_with_output_name_is_rejected() {
    let (core, _g, mut s) = setup_rows("sql4587_qualified_key", &[3, 1, 2]);
    auto(&core, &mut s, "CREATE VIEW tv AS SELECT a FROM t").unwrap();
    for sql in [
        "SELECT nextval('sq') AS a FROM t ORDER BY t.a",
        "SELECT nextval('sq') AS a FROM t ORDER BY t.a DESC",
        "SELECT a AS z, nextval('sq') AS a FROM t ORDER BY t.a",
        "SELECT nextval('sq') AS a FROM t AS q ORDER BY q.a",
        "SELECT nextval('sq') FROM t ORDER BY t.nextval",
        "SELECT nextval('sq') AS a FROM t ORDER BY t.a, 1",
        "SELECT nextval('sq') AS a FROM tv ORDER BY tv.a",
        "SELECT nextval('sq') AS n, a * -1 AS a FROM t ORDER BY n, t.a",
        "SELECT nextval('sq') AS a FROM t ORDER BY t.a FOR UPDATE",
        "WITH c AS (SELECT a FROM t) SELECT nextval('sq') AS a FROM c ORDER BY c.a",
        "WITH c AS (SELECT a FROM t LIMIT 10) SELECT nextval('sq') AS a FROM t ORDER BY t.a",
        "SELECT nextval('sq') AS a FROM (SELECT a FROM t) AS d ORDER BY d.a",
    ] {
        assert_eq!(code(auto(&core, &mut s, sql)), "0A000", "{sql}");
    }
    let prepared = core
        .parse_sql_prepared("SELECT nextval('sq') AS a FROM t ORDER BY t.a")
        .unwrap_or_else(|e| panic!("{e:?}"));
    let described = core
        .describe_prepared_in_session(&s, &prepared)
        .map(|_| ())
        .map_err(|e| e.wire_code());
    assert_eq!(described, Err("0A000"));
    assert_eq!(consumed(&core, &mut s), 0);
}

/// 重ならない修飾付きのキーと、修飾なしの出力名のキーは引き続き受理する。
#[test]
fn qualified_order_key_without_collision_is_accepted() {
    assert_eq!(
        run("SELECT nextval('sq') AS n, a FROM t ORDER BY t.a"),
        (pairs(&[(1, 1), (2, 2), (3, 3)]), 3)
    );
    assert_eq!(
        run("SELECT nextval('sq') AS a FROM t ORDER BY a DESC"),
        (col(&[3, 2, 1]), 3)
    );
}

#[test]
fn tenants_consume_only_their_visible_rows() {
    let (core, _g) = new_core("sql4587_tenants");
    let mut s = ddl_session();
    auto(&core, &mut s, "CREATE SEQUENCE sq START 1").unwrap();
    auto(&core, &mut s, "CREATE TABLE t (a INTEGER)").unwrap();
    let tenants = [("alice", 3_i64), ("bob", 1), ("carol", 0)];
    for (tenant, n) in tenants {
        for i in 1..=n {
            let sql = format!("INSERT INTO t (a) VALUES ({i})");
            auto_as(&core, tenant, &mut s, &sql).unwrap();
        }
    }
    for (tenant, n) in tenants {
        let got = grid(auto_as(
            &core,
            tenant,
            &mut s,
            "SELECT a, a + nextval('sq') - nextval('sq') FROM t",
        ));
        let want: Vec<_> = (1..=n).map(|i| vec![Some(i), Some(i - 1)]).collect();
        assert_eq!(got, want, "{tenant}");
        let after = grid(auto_as(&core, tenant, &mut s, "SELECT nextval('sq')"));
        assert_eq!(after, col(&[2 * n + 1]), "{tenant}");
    }
}

#[test]
fn autocommit_row_locking_numbers_survive_reopen() {
    let path = unique_db_path("sql4587_reopen");
    let _g = CleanupGuard(path.clone());
    let open = || {
        let storage = Storage::open(&path).expect("open storage");
        EngineCore::from_storage(storage, Box::new(CpuScalarProvider))
    };
    let mut s = ddl_session();
    {
        let core = open();
        auto(&core, &mut s, "CREATE SEQUENCE sq START 1").unwrap();
        auto(&core, &mut s, "CREATE TABLE t (a INTEGER)").unwrap();
        for i in 1..=3 {
            auto(&core, &mut s, &format!("INSERT INTO t (a) VALUES ({i})")).unwrap();
        }
        auto(&core, &mut s, "SELECT nextval('sq') FROM t FOR UPDATE").unwrap();
    }
    let core = open();
    assert_eq!(next(&core, &mut ddl_session(), "sq"), 4);
}

#[test]
fn row_limit_is_checked_before_numbering() {
    let (core, _g, mut s) = setup_rows("sql4587_limit", &[3, 1, 2]);
    let core = core.with_result_limits(engine::result_limits::ResultLimits::new(2));
    for sql in [
        "SELECT nextval('sq') AS n FROM t ORDER BY n LIMIT 1",
        "SELECT nextval('sq'), a FROM t ORDER BY a FETCH FIRST 2 ROWS WITH TIES",
    ] {
        assert_eq!(code(auto(&core, &mut s, sql)), "54000", "{sql}");
    }
    assert_eq!(consumed(&core, &mut s), 0);
}

#[test]
fn read_only_rejects_only_reached_branches() {
    let (core, _g, mut s) = setup_rows("sql4587_ro", &[3, 1, 2]);
    let mut txn = core.new_session_transaction();
    tx(&core, &mut s, &mut txn, "BEGIN READ ONLY").unwrap();
    let sql = "SELECT CASE WHEN a > 9 THEN nextval('sq') ELSE 0 END FROM t";
    assert_eq!(grid(tx(&core, &mut s, &mut txn, sql)), col(&[0, 0, 0]));
    let sql = "SELECT CASE WHEN a > 1 THEN nextval('sq') ELSE 0 END FROM t";
    assert_eq!(code(tx(&core, &mut s, &mut txn, sql)), "25006");
    tx(&core, &mut s, &mut txn, "ROLLBACK").unwrap();
    assert_eq!(consumed(&core, &mut s), 0);
}

/// DDL を積んだ Tx の行ロック句つきの採番は閉じたまま。
// tracked: #3534
#[test]
fn row_locking_after_ddl_stays_rejected() {
    let (core, _g, mut s) = setup_rows("sql4587_ddl", &[1]);
    let mut txn = core.new_session_transaction();
    tx(&core, &mut s, &mut txn, "BEGIN").unwrap();
    tx(&core, &mut s, &mut txn, "CREATE TABLE u (a INTEGER)").unwrap();
    let sql = "SELECT nextval('sq') FROM t FOR UPDATE";
    assert_eq!(code(tx(&core, &mut s, &mut txn, sql)), "0A000");
    tx(&core, &mut s, &mut txn, "ROLLBACK").unwrap();
    assert_eq!(consumed(&core, &mut s), 0);
}

/// 定数の `NULL` との演算・単純形 `CASE`・`NULLIF` は、採番を呼ばない（PostgreSQL 17.11 の実測。
/// `scripts/pg17_compare/select_sequence/constant_null.scn`）。
#[test]
fn constant_null_operand_does_not_consume() {
    let nulls = || vec![vec![None]; 3];
    for sql in [
        "SELECT NULL::integer + nextval('sq') FROM t",
        "SELECT nextval('sq') - NULL::integer FROM t",
        "SELECT (NULL::integer + 1) * nextval('sq') FROM t",
        "SELECT CAST(NULL AS bigint) / (nextval('sq') + 1) FROM t",
        "SELECT nextval('sq') % (NULL::integer + nextval('sq')) FROM t",
        "SELECT NULL::integer + currval('sq') FROM t",
        "SELECT a + NULL::integer + nextval('sq') FROM t",
        "SELECT NULLIF(NULL::integer, nextval('sq')) FROM t",
    ] {
        assert_eq!(run(sql), (nulls(), 0), "{sql}");
    }
    for sql in [
        "SELECT CASE NULL::integer WHEN nextval('sq') THEN 1 ELSE 0 END FROM t",
        "SELECT CASE NULL::integer WHEN nextval('sq') THEN 1 WHEN 2 THEN nextval('sq') ELSE 0 END FROM t",
    ] {
        assert_eq!(run(sql), (col(&[0, 0, 0]), 0), "{sql}");
    }
    // 条件が定数の `NULL` でも、`ELSE` は呼ぶ。
    assert_eq!(
        run("SELECT CASE (NULL::integer + 1) WHEN nextval('sq') THEN 1 ELSE nextval('sq') END FROM t"),
        (col(&[1, 2, 3]), 3)
    );
    for (sql, want) in [
        ("SELECT NULL::integer + nextval('sq')", vec![vec![None]]),
        (
            "SELECT CASE NULL::integer WHEN nextval('sq') THEN 1 ELSE 0 END",
            col(&[0]),
        ),
        ("SELECT 1 WHERE NULL::integer = nextval('sq')", vec![]),
    ] {
        assert_eq!(run(sql), (want, 0), "{sql}");
    }
}

/// 単純形 `CASE` の比較値がすべて型付きの定数 `NULL` なら、被演算子の採番も呼ばない
/// （PostgreSQL 17.11 の実測。2026-12-26。`constant_null.scn`）。
#[test]
fn simple_case_with_constant_null_whens_does_not_consume_operand() {
    for sql in [
        "SELECT CASE nextval('sq') WHEN NULL::integer THEN 1 ELSE 0 END FROM t",
        "SELECT CASE currval('sq') WHEN NULL::integer THEN 1 ELSE 0 END FROM t",
        "SELECT CASE nextval('sq') WHEN NULL::integer THEN 1 WHEN NULL::bigint + 1 THEN 2 ELSE 0 END FROM t",
        "SELECT CASE nextval('sq') WHEN NULL::integer THEN 1 WHEN NULL THEN 2 ELSE 0 END FROM t",
        "SELECT CASE nextval('sq') + a WHEN NULLIF(NULL::integer, 1) THEN 1 ELSE 0 END FROM t",
        "SELECT CASE nextval('sq') WHEN NULL::integer THEN nextval('sq') ELSE 0 END FROM t",
        "SELECT CASE WHEN a > 0 THEN CASE nextval('sq') WHEN NULL::integer THEN 1 ELSE 0 END ELSE 7 END FROM t",
    ] {
        assert_eq!(run(sql), (col(&[0, 0, 0]), 0), "{sql}");
    }
    for sql in [
        "SELECT CASE nextval('sq') WHEN NULL::integer THEN 1 ELSE 0 END",
        "SELECT CASE currval('sq') WHEN NULL::integer THEN 1 ELSE 0 END",
    ] {
        assert_eq!(run(sql), (col(&[0]), 0), "{sql}");
    }
    // `ELSE` は呼ぶ。
    assert_eq!(
        run("SELECT CASE nextval('sq') WHEN NULL::integer THEN 1 ELSE nextval('sq') END FROM t"),
        (col(&[1, 2, 3]), 3)
    );
    // 名前は省く形でも実行前に解決する。
    let (core, _g, mut s) = setup_rows("sql4587_null_when_names", &[1]);
    for from in ["", " FROM t"] {
        let sql = format!("SELECT CASE nextval('nope') WHEN NULL::integer THEN 1 END{from}");
        assert_eq!(code(auto(&core, &mut s, &sql)), "42P01", "{sql}");
    }
}

/// 定数でない比較値が 1 つでもあれば、被演算子の採番は省かない（PostgreSQL 17.11 と同じ消費数）。
#[test]
fn simple_case_with_non_constant_when_consumes_operand() {
    assert_eq!(
        run(
            "SELECT CASE nextval('sq') WHEN NULL::integer THEN 1 WHEN 100 THEN 2 ELSE 0 END FROM t"
        ),
        (col(&[0, 0, 0]), 3)
    );
    let (core, _g, mut s) = setup_rows("sql4587_null_when_column", &[1]);
    auto(&core, &mut s, "CREATE TABLE n (z INTEGER)").unwrap();
    auto(&core, &mut s, "INSERT INTO n (z) VALUES (NULL)").unwrap();
    assert_eq!(
        grid(auto(
            &core,
            &mut s,
            "SELECT CASE nextval('sq') WHEN z THEN 1 ELSE 0 END FROM n"
        )),
        col(&[0])
    );
    assert_eq!(consumed(&core, &mut s), 1);
}

/// ルーチン本体では、比較値が型付きの定数 `NULL` でも被演算子の採番を省かない（本体の変数と区別
/// できないため。PostgreSQL 17.11 はリテラルの形では呼ばない。設計記録の「既知の差」）。
#[test]
fn simple_case_null_when_in_routine_bodies_still_consumes() {
    let (core, _g, mut s) = setup_rows("sql4587_null_when_body", &[1]);
    for sql in [
        "CREATE FUNCTION fs() RETURNS integer LANGUAGE sql AS $$ SELECT CASE nextval('sq') WHEN NULL::integer THEN 1 ELSE 0 END $$",
        "CREATE FUNCTION fp() RETURNS integer LANGUAGE plpgsql AS $$ BEGIN RETURN CASE nextval('sq') WHEN NULL::integer THEN 1 ELSE 0 END; END $$",
        "CREATE FUNCTION fv() RETURNS integer LANGUAGE plpgsql AS $$ DECLARE v integer; r integer; BEGIN r := CASE nextval('sq') WHEN v THEN 1 ELSE 0 END; RETURN r; END $$",
    ] {
        auto(&core, &mut s, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    }
    for name in ["fs", "fp", "fv"] {
        let before = next(&core, &mut s, "sq");
        assert_eq!(
            grid(auto(&core, &mut s, &format!("SELECT {name}()"))),
            col(&[0]),
            "{name}"
        );
        assert_eq!(next(&core, &mut s, "sq"), before + 2, "{name}");
    }
}

/// 行の値の `NULL`・定数でない式・第 1 引数の `NULLIF`・`COALESCE` は、呼び出しを省かない。
#[test]
fn non_constant_null_still_consumes() {
    let (core, _g, mut s) = setup_rows("sql4587_null_column", &[1, 2, 3]);
    auto(&core, &mut s, "CREATE TABLE n (z INTEGER)").unwrap();
    auto(&core, &mut s, "INSERT INTO n (z) VALUES (NULL)").unwrap();
    assert_eq!(
        grid(auto(&core, &mut s, "SELECT z + nextval('sq') FROM n")),
        vec![vec![None]]
    );
    assert_eq!(consumed(&core, &mut s), 1);
    for sql in [
        "SELECT NULLIF(nextval('sq'), NULL::integer) FROM t",
        "SELECT COALESCE(NULL::integer, nextval('sq')) FROM t",
    ] {
        assert_eq!(run(sql), (col(&[1, 2, 3]), 3), "{sql}");
    }
}

/// ルーチン本体の変数の `NULL` は定数ではなく、呼び出しを省かない（PostgreSQL 17.11 は代入式
/// `y := v + nextval(..)` で毎回消費する）。
#[test]
fn null_variables_in_routine_bodies_still_consume() {
    let (core, _g, mut s) = setup_rows("sql4587_null_variable", &[1]);
    for (name, stmt) in [
        ("f1", "SELECT v + nextval('sq') INTO y"),
        ("f2", "y := v + nextval('sq')"),
        ("f3", "SELECT v + nextval('sq') INTO y FROM t"),
    ] {
        let sql = format!(
            "CREATE FUNCTION {name}() RETURNS bigint LANGUAGE plpgsql AS $$ DECLARE v integer; y bigint; BEGIN {stmt}; RETURN y; END $$"
        );
        auto(&core, &mut s, &sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    }
    for (i, name) in ["f1", "f2", "f3"].into_iter().enumerate() {
        let before = next(&core, &mut s, "sq");
        assert_eq!(
            grid(auto(&core, &mut s, &format!("SELECT {name}()"))),
            vec![vec![None]]
        );
        assert_eq!(next(&core, &mut s, "sq"), before + 2, "{i}: {name}");
    }
}

/// 呼び出しを省く形でも、名前は実行前に解決する。
#[test]
fn constant_null_operand_still_resolves_names() {
    let (core, _g, mut s) = setup_rows("sql4587_null_names", &[1]);
    for sql in [
        "SELECT NULL::integer + nextval('nope') FROM t",
        "SELECT NULL::integer + nextval('nope')",
    ] {
        assert_eq!(code(auto(&core, &mut s, sql)), "42P01", "{sql}");
    }
    assert_eq!(consumed(&core, &mut s), 0);
}

/// 単純形 `CASE` の `WHEN NULL` は一致しない分岐で、採番のある文でも結果と消費数が PostgreSQL 17 と
/// 同じになる（PostgreSQL 17.11 の実測。2026-12-25）。
#[test]
fn simple_case_when_null_never_matches() {
    let null = |n: usize| vec![vec![None]; n];
    for (sql, want, used) in [
        (
            "SELECT CASE a WHEN 1 THEN nextval('sq') WHEN NULL THEN 5 ELSE 0 END FROM t",
            col(&[1, 0, 0]),
            1,
        ),
        (
            "SELECT CASE a WHEN NULL THEN 5 WHEN 2 THEN nextval('sq') ELSE 0 END FROM t",
            col(&[0, 1, 0]),
            1,
        ),
        (
            "SELECT CASE nextval('sq') WHEN NULL THEN 1 WHEN 2 THEN nextval('sq') ELSE 0 END FROM t",
            col(&[0, 3, 0]),
            4,
        ),
        (
            "SELECT CASE nextval('sq') WHEN NULL THEN 1 WHEN 2 THEN nextval('sq') ELSE 0 END",
            col(&[0]),
            1,
        ),
        (
            "SELECT CASE a WHEN NULL THEN nextval('sq') ELSE 0 END FROM t",
            col(&[0, 0, 0]),
            0,
        ),
        (
            "SELECT CASE a WHEN NULL THEN nextval('sq') WHEN 2 THEN nextval('sq') END FROM t",
            vec![vec![None], vec![Some(1)], vec![None]],
            1,
        ),
        // 比較値がすべて素の `NULL` なら、被演算子も評価しない。
        (
            "SELECT CASE nextval('sq') WHEN NULL THEN 1 ELSE 0 END FROM t",
            col(&[0, 0, 0]),
            0,
        ),
        (
            "SELECT CASE nextval('sq') WHEN NULL THEN nextval('sq') END FROM t",
            null(3),
            0,
        ),
        (
            "SELECT CASE WHEN a = 1 THEN CASE a WHEN NULL THEN nextval('sq') ELSE 7 END ELSE 0 END FROM t",
            col(&[7, 0, 0]),
            0,
        ),
    ] {
        let got = rows(sql, &[1, 2, 3]);
        assert_eq!(got, (want, used), "{sql}");
    }
}

/// 条件つきの枝の条件は、事前検証と同じ束縛器を通る（後続項目の条件が採番の後に拒否されない）。
#[test]
fn gated_conditions_do_not_fail_after_numbering() {
    let (core, _g, mut s) = setup_rows("sql4587_gated", &[1]);
    for sql in [
        "SELECT nextval('sq'), CASE a WHEN NULL THEN nextval('sq') ELSE 0 END FROM t",
        "SELECT nextval('sq'), CASE NULL WHEN 1 THEN nextval('sq') ELSE 0 END FROM t",
        "SELECT nextval('sq'), CASE NULL WHEN 1 THEN nextval('sq') ELSE 0 END",
        "SELECT nextval('sq'), CASE WHEN CAST('{}' AS jsonb) = CAST('{}' AS jsonb) THEN nextval('sq') ELSE 0 END FROM t",
    ] {
        query(auto(&core, &mut s, sql));
    }
}

/// `WITH TIES` は、返る行数が結果行数上限と等しくても次の行が無ければ通る（次の行があれば採番前に
/// `54000`）。
#[test]
fn with_ties_at_the_result_row_limit() {
    let limited = |label: &str, vals: &[i64]| {
        let (core, g, s) = setup_rows(label, vals);
        (
            core.with_result_limits(engine::result_limits::ResultLimits::new(3)),
            g,
            s,
        )
    };
    for tail in [
        "FETCH FIRST 3 ROWS WITH TIES",
        "OFFSET 1 ROWS FETCH FIRST 3 ROWS WITH TIES",
    ] {
        let (core, _g, mut s) = limited("sql4587_ties_cap", &[3, 1, 2]);
        let sql = format!("SELECT nextval('sq'), a FROM t ORDER BY a {tail}");
        let got = grid(auto(&core, &mut s, &sql));
        let want = if tail.starts_with("OFFSET") {
            pairs(&[(2, 2), (3, 3)])
        } else {
            pairs(&[(1, 1), (2, 2), (3, 3)])
        };
        assert_eq!(got, want, "{sql}");
        assert_eq!(consumed(&core, &mut s), 3, "{sql}");
    }
    // PostgreSQL は結果行数上限を持たず受理する。
    // tracked: #3534
    for tail in [
        "FETCH FIRST 3 ROWS WITH TIES",
        "OFFSET 1 ROWS FETCH FIRST 3 ROWS WITH TIES",
    ] {
        let (core, _g, mut s) = limited("sql4587_ties_over", &[3, 1, 2, 4]);
        let sql = format!("SELECT nextval('sq'), a FROM t ORDER BY a {tail}");
        assert_eq!(code(auto(&core, &mut s, &sql)), "54000", "{sql}");
        assert_eq!(consumed(&core, &mut s), 0, "{sql}");
    }
}

#[test]
fn describe_new_forms_does_not_consume() {
    let (core, _g, mut s) = setup_rows("sql4587_describe", &[3, 1, 2]);
    for (sql, want) in [
        ("SELECT a + nextval('sq') FROM t", 1),
        ("SELECT CASE WHEN a > 1 THEN nextval('sq') END, a FROM t", 2),
        ("SELECT 1 WHERE nextval('sq') > 0", 1),
        (
            "SELECT nextval('sq'), a FROM t ORDER BY a FETCH FIRST 1 ROWS WITH TIES",
            2,
        ),
        ("SELECT nextval('sq') FROM t FOR UPDATE", 1),
    ] {
        let prepared = core
            .parse_sql_prepared(sql)
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        let cols = core
            .describe_prepared_in_session(&s, &prepared)
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"))
            .expect("columns");
        assert_eq!(cols.len(), want, "{sql}");
    }
    assert_eq!(consumed(&core, &mut s), 0);
}

#[test]
fn tenants_order_and_setval_stay_inside_the_tenant() {
    let (core, _g) = new_core("sql4587_tenants_bd");
    let mut s = ddl_session();
    auto(&core, &mut s, "CREATE SEQUENCE sq START 1").unwrap();
    auto(&core, &mut s, "CREATE TABLE t (a INTEGER)").unwrap();
    for (tenant, n) in [("alice", 3_i64), ("bob", 1), ("carol", 0)] {
        for i in 1..=n {
            let sql = format!("INSERT INTO t (a) VALUES ({i})");
            auto_as(&core, tenant, &mut s, &sql).unwrap();
        }
    }
    auto_as(&core, "alice", &mut s, "SELECT setval('sq', 100 + 1)").unwrap();
    let sql = "SELECT nextval('sq') AS n, a FROM t ORDER BY n DESC";
    assert_eq!(grid(auto_as(&core, "bob", &mut s, sql)), pairs(&[(1, 1)]));
    assert_eq!(grid(auto_as(&core, "carol", &mut s, sql)), pairs(&[]));
    assert_eq!(
        grid(auto_as(&core, "alice", &mut s, sql)),
        pairs(&[(104, 3), (103, 2), (102, 1)])
    );
    for tenant in ["alice", "bob", "carol"] {
        let sql = "SELECT setval('nope', NULL)";
        assert_eq!(
            code(auto_as(&core, tenant, &mut s, sql)),
            "42P01",
            "{tenant}"
        );
    }
}

/// 採番後の並べ替えはバイト順だけを扱うため、ほかの照合の列を持つ表の文字列キーは閉じる。
// tracked: #3534
#[test]
fn collated_text_sort_key_stays_rejected() {
    let (core, _g, mut s) = setup_rows("sql4587_collation", &[1]);
    let create = "CREATE TABLE ct (s TEXT COLLATE \"und-x-icu\")";
    auto(&core, &mut s, create).unwrap();
    auto(&core, &mut s, "INSERT INTO ct (s) VALUES ('a')").unwrap();
    let sql = "SELECT nextval('sq') AS n, s FROM ct ORDER BY n, s";
    assert_eq!(code(auto(&core, &mut s, sql)), "0A000");
    assert_eq!(consumed(&core, &mut s), 0);
}

/// 照合の検査は並べ替えキーが参照する列だけを見る。キーに関係ない照合の列があっても受理し、
/// 照合の列を指すキー（別名・序数・列名・列の別名を持つビューの経由）は採番の前に拒否する。
// tracked: #3534
#[test]
fn collation_check_looks_only_at_the_sort_key_columns() {
    let (core, _g, mut s) = setup_rows("sql4587_collation_key", &[1]);
    for sql in [
        "CREATE TABLE m (k INTEGER, p TEXT COLLATE \"und-x-icu\", q TEXT)",
        "INSERT INTO m (k, p, q) VALUES (1, 'x', 'b')",
        "INSERT INTO m (k, p, q) VALUES (2, 'y', 'a')",
        "CREATE VIEW swapped (k, q, p) AS SELECT k, p, q FROM m",
    ] {
        auto(&core, &mut s, sql).unwrap();
    }
    for sql in [
        "SELECT nextval('sq') AS n, p FROM m ORDER BY n, p",
        "SELECT nextval('sq') AS n, p AS x FROM m ORDER BY n, x",
        "SELECT nextval('sq') AS n, p FROM m ORDER BY n, 2",
        "SELECT nextval('sq') AS n FROM m ORDER BY n, p",
        "SELECT nextval('sq') AS n, q FROM swapped ORDER BY 1, 2",
    ] {
        assert_eq!(code(auto(&core, &mut s, sql)), "0A000", "{sql}");
    }
    assert_eq!(consumed(&core, &mut s), 0);
    for (sql, want) in [
        (
            "SELECT nextval('sq') AS n, q FROM m ORDER BY q, n",
            ["a", "b"],
        ),
        (
            "SELECT nextval('sq') AS n, q AS x FROM m ORDER BY x, n",
            ["a", "b"],
        ),
        (
            "SELECT nextval('sq') AS n, q FROM m ORDER BY 2, n",
            ["a", "b"],
        ),
    ] {
        let q = query(auto(&core, &mut s, sql));
        let got: Vec<_> = q.rows.iter().map(|r| r.cells[1].clone()).collect();
        let want: Vec<_> = want.iter().map(|v| Cell::Text(v.to_string())).collect();
        assert_eq!(got, want, "{sql}");
    }
}

/// バイト順でない照合を式に明示した形（`CASE`・`COALESCE`・関数の引数・`CAST` の内側、`ORDER BY` 側）は、
/// 束縛器が採番の前に拒否する（採番後のバイト順の並べ替えには届かない）。
// tracked: #3534
#[test]
fn explicit_collation_in_sort_key_is_rejected_before_numbering() {
    let (core, _g, mut s) = setup_rows("sql4587_explicit_collation", &[1]);
    auto(&core, &mut s, "CREATE TABLE c (s TEXT)").unwrap();
    auto(&core, &mut s, "INSERT INTO c (s) VALUES ('a')").unwrap();
    for item in [
        "s COLLATE \"und-x-icu\"",
        "CASE WHEN s > 'A' THEN s COLLATE \"und-x-icu\" ELSE s END",
        "coalesce(NULL, s COLLATE \"und-x-icu\")",
        "lower(s COLLATE \"und-x-icu\")",
        "CAST(s COLLATE \"und-x-icu\" AS text)",
        "(s COLLATE \"und-x-icu\") COLLATE \"C\"",
    ] {
        for sql in [
            format!("SELECT nextval('sq') AS n, {item} AS x FROM c ORDER BY n, x"),
            format!("SELECT nextval('sq') AS n, {item} AS x FROM c ORDER BY 2, n"),
        ] {
            assert_eq!(code(auto(&core, &mut s, &sql)), "0A000", "{sql}");
        }
    }
    let sql = "SELECT nextval('sq') AS n, s FROM c ORDER BY n, s COLLATE \"und-x-icu\"";
    assert_eq!(code(auto(&core, &mut s, sql)), "0A000", "{sql}");
    assert_eq!(consumed(&core, &mut s), 0);
}

/// 行の値をリテラルへ置き換えると列の照合が落ちるため、バイト順でない照合の列を採番項目の式で参照する形は閉じる。
// tracked: #3534
#[test]
fn collated_column_in_sequence_item_stays_rejected() {
    let (core, _g, mut s) = setup_rows("sql4587_collation_item", &[1]);
    let create = "CREATE TABLE ct (s TEXT COLLATE \"und-x-icu\", p TEXT)";
    auto(&core, &mut s, create).unwrap();
    auto(&core, &mut s, "INSERT INTO ct (s, p) VALUES ('a', 'a')").unwrap();
    for sql in [
        "SELECT CASE WHEN s < 'B' THEN nextval('sq') ELSE 0 END FROM ct",
        "SELECT CASE WHEN nextval('sq') > 0 THEN s END FROM ct",
        "SELECT CASE WHEN nextval('sq') > 0 THEN s END FROM ct FOR UPDATE",
    ] {
        assert_eq!(code(auto(&core, &mut s, sql)), "0A000", "{sql}");
    }
    // 単純形ビュー越しでも照合の検査は外れない。
    auto(&core, &mut s, "CREATE VIEW cv AS SELECT s FROM ct").unwrap();
    let sql = "SELECT CASE WHEN s < 'B' THEN nextval('sq') ELSE 0 END FROM cv";
    assert_eq!(code(auto(&core, &mut s, sql)), "0A000");
    assert_eq!(consumed(&core, &mut s), 0);
    // 同じ表のバイト順の列は参照できる。
    let sql = "SELECT CASE WHEN p > 'B' THEN nextval('sq') ELSE 0 END FROM ct";
    assert_eq!(grid(auto(&core, &mut s, sql)), vec![vec![Some(2)]]);
}

fn typed_table(label: &str) -> (EngineCore, CleanupGuard, SessionState) {
    let (core, g, mut s) = setup_rows(label, &[1]);
    auto(
        &core,
        &mut s,
        "CREATE TABLE ty (k INTEGER, b TEXT, n NUMERIC(10,2), d DOUBLE PRECISION, ts TIMESTAMP, big BIGINT)",
    )
    .unwrap();
    auto(
        &core,
        &mut s,
        "INSERT INTO ty (k, b, n, d, ts, big) VALUES (1, 'x''y', 1.50, 2.5, '2026-01-02 03:04:05', 9007199254740993)",
    )
    .unwrap();
    auto(&core, &mut s, "INSERT INTO ty (k) VALUES (2)").unwrap();
    (core, g, s)
}

/// `TEXT`・`DOUBLE PRECISION`・`TIMESTAMP` の行の値は（`NULL` を含めて）型付きリテラルへ置き換えられる。
#[test]
fn row_values_of_various_types_round_trip() {
    let (core, _g, mut s) = typed_table("sql4587_types");
    for column in ["b", "d", "ts"] {
        let plain = query(auto(&core, &mut s, &format!("SELECT {column} FROM ty")));
        let sql = format!("SELECT CASE WHEN nextval('sq') > 0 THEN {column} END FROM ty");
        let q = query(auto(&core, &mut s, &sql));
        let got: Vec<_> = q.rows.iter().map(|r| r.cells[0].clone()).collect();
        let want: Vec<_> = plain.rows.iter().map(|r| r.cells[0].clone()).collect();
        assert_eq!(got, want, "{sql}");
    }
    let sql = "SELECT b || nextval('sq')::text FROM ty WHERE k = 1";
    let q = query(auto(&core, &mut s, sql));
    let next_value = next(&core, &mut s, "sq") - 1;
    assert_eq!(q.rows[0].cells[0], Cell::Text(format!("x'y{next_value}")));
}

/// 型付きリテラルへ戻して評価できない値（`NUMERIC` 列・2^53 超の整数）は、採番の前に拒否する。
// tracked: #3534
#[test]
fn unevaluable_column_values_are_rejected_before_numbering() {
    let (core, _g, mut s) = typed_table("sql4587_unevaluable");
    for (sql, want) in [
        ("SELECT n + nextval('sq') FROM ty", "0A000"),
        (
            "SELECT CASE WHEN nextval('sq') > 0 THEN big END FROM ty",
            "22003",
        ),
        ("SELECT big + nextval('sq') FROM ty", "22003"),
    ] {
        assert_eq!(code(auto(&core, &mut s, sql)), want, "{sql}");
    }
    assert_eq!(consumed(&core, &mut s), 0);
}

/// `UUID`・`BYTEA`・`JSONB` の列を採番項目の式で参照する形は、採番の前に拒否する。
// tracked: #3534
#[test]
fn uuid_bytea_jsonb_column_references_are_rejected_before_numbering() {
    let (core, _g, mut s) = setup_rows("sql4587_binary_types", &[1]);
    auto(&core, &mut s, "CREATE TABLE bt (u UUID, b BYTEA, j JSONB)").unwrap();
    auto(&core, &mut s, "INSERT INTO bt (u) VALUES (NULL)").unwrap();
    for column in ["u", "b", "j"] {
        let sql = format!("SELECT CASE WHEN nextval('sq') > 0 THEN {column} END FROM bt");
        assert_eq!(code(auto(&core, &mut s, &sql)), "0A000", "{sql}");
    }
    assert_eq!(consumed(&core, &mut s), 0);
}

/// 単純形 `CASE` の文字列の被演算子と、途中の失敗。
#[test]
fn simple_case_over_text_and_mid_statement_failure() {
    let (core, _g, mut s) = typed_table("sql4587_case_text");
    let sql = "SELECT CASE b WHEN 'x''y' THEN nextval('sq') ELSE 0 END FROM ty";
    assert_eq!(grid(auto(&core, &mut s, sql)), col(&[1, 0]));
    let sql = "SELECT nextval('sq') + k / (k - 2) FROM ty";
    assert_eq!(code(auto(&core, &mut s, sql)), "22012");
}

/// 採番の新しい位置は、ほかの実行経路では閉じたまま。
// tracked: #3534
#[test]
fn new_positions_stay_rejected_through_other_entry_points() {
    let (core, _g, mut s) = setup_rows("sql4587_entries", &[3, 1, 2]);
    for body in [
        "SELECT a + nextval('sq') FROM t",
        "SELECT 1 WHERE nextval('sq') > 0",
        "SELECT CASE WHEN 1 = 1 THEN nextval('sq') END",
    ] {
        // 単一表走査の本文の `EXPLAIN` 系は受理する（`sql4587_explain_copy_sequence`）。
        if !body.ends_with("FROM t") {
            for sql in [format!("EXPLAIN {body}"), format!("EXPLAIN ANALYZE {body}")] {
                assert!(auto(&core, &mut s, &sql).is_err(), "{sql}");
            }
        }
        for sql in [
            format!("DECLARE c CURSOR WITH HOLD FOR {body}"),
            format!("CREATE VIEW v AS {body}"),
            format!("SELECT ({body}) FROM t"),
        ] {
            assert!(auto(&core, &mut s, &sql).is_err(), "{sql}");
        }
        // `CASE` は列名が決まるため CTAS では受理する（`sql4587_ctas_sequence`）。
        if !body.starts_with("SELECT CASE") {
            let sql = format!("CREATE TABLE c AS {body}");
            assert!(auto(&core, &mut s, &sql).is_err(), "{sql}");
        }
    }
    assert_eq!(consumed(&core, &mut s), 0);
}

/// 読めない列・ビューが公開しない列は、採番項目の式と並べ替えキーでも読めない。
#[test]
fn hidden_columns_keep_column_access_control() {
    let (core, _g, mut s) = setup_rows("sql4587_acl", &[1]);
    for sql in [
        "CREATE TABLE p (a INTEGER, secret INTEGER)",
        "INSERT INTO p (a, secret) VALUES (1, 2)",
        "CREATE VIEW pv AS SELECT a FROM p",
    ] {
        auto(&core, &mut s, sql).unwrap();
    }
    for sql in [
        "SELECT secret + nextval('sq') FROM pv",
        "SELECT nextval('sq') AS n FROM pv ORDER BY n, secret",
    ] {
        assert_eq!(code(auto(&core, &mut s, sql)), "42703", "{sql}");
    }
    assert_eq!(consumed(&core, &mut s), 0);
}

/// 列単位の権限が無い列は、採番項目の式と並べ替えキーで参照しても `42501`（採番しない）。
#[test]
fn hidden_columns_require_column_privilege() {
    let (core, _g, mut op) = setup_rows("sql4587_colacl", &[1]);
    // 所有者はロール 1（`ra`）、検査対象はロール 2（`rb`）。
    auto(&core, &mut op, "CREATE ROLE ra").unwrap();
    auto(&core, &mut op, "CREATE ROLE rb").unwrap();
    auto(&core, &mut op, "CREATE TABLE p (a INTEGER, secret INTEGER)").unwrap();
    auto(&core, &mut op, "INSERT INTO p (a, secret) VALUES (1, 2)").unwrap();
    let mut owner = SessionState::default();
    owner.bind_role_ids(1, 1);
    owner.allow_ddl();
    auto(&core, &mut owner, "GRANT USAGE ON SEQUENCE sq TO rb").unwrap();
    auto(&core, &mut owner, "GRANT SELECT (a) ON p TO rb").unwrap();
    let mut b = SessionState::default();
    assert!(b.bind_resolution_tenant("alice"));
    b.bind_role_ids(2, 2);
    for sql in [
        "SELECT secret + nextval('sq') FROM p",
        "SELECT nextval('sq') AS n, a FROM p ORDER BY n, secret",
    ] {
        assert_eq!(code(auto(&core, &mut b, sql)), "42501", "{sql}");
    }
    let sql = "SELECT a + nextval('sq') FROM p";
    assert_eq!(grid(auto(&core, &mut b, sql)), col(&[2]));
    assert_eq!(consumed(&core, &mut op), 1);
}

/// `NULLIF` の結果型は、`FROM` の有無によらず引数を統合した型になる（PostgreSQL は第 1 引数の型。既知の差）。
#[test]
fn nullif_result_type_is_the_unified_type() {
    let (core, _g, mut s) = setup_rows("sql4587_nullif", &[1]);
    for sql in [
        "SELECT NULLIF(1, nextval('sq'))",
        "SELECT NULLIF(a, nextval('sq')) FROM t",
    ] {
        let q = query(auto(&core, &mut s, sql));
        let engine::sql::exec::ColumnMeta::Computed { ty, .. } = &q.columns[0] else {
            panic!("unexpected column: {sql}");
        };
        assert_eq!(*ty, Some(engine::catalog::ColumnType::BigInt), "{sql}");
    }
}

/// 2^53 を超える払い出し値は、`CASE`・`COALESCE` の枝でも評価時に `22003` になり、消費は戻らない
/// （PostgreSQL は受理する。式評価器の整数の範囲の制限）。
// tracked: #3534
#[test]
fn values_beyond_the_exact_range_fail_at_evaluation() {
    let (core, _g, mut s) = setup_rows("sql4587_beyond", &[1]);
    auto(&core, &mut s, "CREATE SEQUENCE big START 9007199254740993").unwrap();
    let sql = "SELECT coalesce(NULL, nextval('big')) FROM t";
    assert_eq!(code(auto(&core, &mut s, sql)), "22003", "{sql}");
    assert_eq!(next(&core, &mut s, "big"), 9_007_199_254_740_994);
}

/// 比較値がすべて素の `NULL` の単純形 `CASE` は、被演算子の利用者関数も起動しない
/// （PostgreSQL 17.11 の実測。2026-12-25）。ほかの比較値があれば 1 回だけ起動する。
#[test]
fn all_null_when_values_skip_a_volatile_function_operand() {
    let (core, _g, mut s) = setup_rows("sql4587_null_operand_fn", &[1]);
    auto(
        &core,
        &mut s,
        "CREATE FUNCTION f() RETURNS bigint LANGUAGE plpgsql VOLATILE AS $$ BEGIN RETURN nextval('sq'); END $$",
    )
    .unwrap();
    let sql = "SELECT CASE f() WHEN NULL THEN 1 ELSE 0 END";
    assert_eq!(grid(auto(&core, &mut s, sql)), col(&[0]));
    assert_eq!(consumed(&core, &mut s), 0);
    let sql = "SELECT CASE f() WHEN NULL THEN 1 WHEN 9 THEN 2 ELSE 0 END";
    assert_eq!(grid(auto(&core, &mut s, sql)), col(&[0]));
    // 直前の `consumed` が 1 つ払い出しているため、関数の 1 回分を足して次は 3。
    assert_eq!(next(&core, &mut s, "sq"), 3);
}

/// `DISTINCT ON` と採番の併用は、最上位・`WITH` 主クエリ・`GROUP BY` 併用・LATERAL の内側のどれでも
/// 採番の前に拒否し、値を消費しない（SQL-25・SQL-80）。
// tracked: #3534
#[test]
fn distinct_on_with_numbering_is_rejected_before_numbering() {
    let (core, _g, mut s) = setup_rows("sql4587_distinct_on", &[1, 2]);
    auto(&core, &mut s, "CREATE TABLE d (g TEXT)").unwrap();
    auto(&core, &mut s, "INSERT INTO d (g) VALUES ('a')").unwrap();
    for sql in [
        "SELECT DISTINCT ON (g) g, nextval('sq') AS n FROM d ORDER BY g",
        "WITH c AS (SELECT g FROM d) SELECT DISTINCT ON (g) g, nextval('sq') AS n FROM c ORDER BY g",
        "SELECT DISTINCT ON (g) g, nextval('sq') AS n FROM (SELECT g FROM d) c ORDER BY g",
        "SELECT DISTINCT ON (g) g, nextval('sq') AS n FROM d GROUP BY g ORDER BY g",
        "SELECT d.g, x.n FROM d, LATERAL (SELECT DISTINCT ON (g) g, nextval('sq') AS n FROM d) x",
    ] {
        let got = auto(&core, &mut s, sql);
        assert!(got.is_err(), "{sql}");
    }
    assert_eq!(consumed(&core, &mut s), 0);
}
