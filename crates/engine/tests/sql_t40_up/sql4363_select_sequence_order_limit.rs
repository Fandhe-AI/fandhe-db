//! `SELECT ... FROM` の採番項目と `ORDER BY`・`LIMIT`・`OFFSET`、`FROM` なしの `LIMIT`・`OFFSET`
//! （SQL-40・SQL-80・TABLE-24 のポインタ、Issue #4363。設計記録: `docs/design/sequence-namespace-and-ledger.md`）。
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

fn setup3(label: &str, rows: usize) -> (EngineCore, CleanupGuard, SessionState) {
    let (core, g) = new_core(label);
    let mut s = ddl_session();
    auto(&core, &mut s, "CREATE SEQUENCE sq START 1").unwrap();
    auto(&core, &mut s, "CREATE TABLE t (a INTEGER)").unwrap();
    for i in 1..=rows {
        auto(&core, &mut s, &format!("INSERT INTO t (a) VALUES ({i})")).unwrap();
    }
    (core, g, s)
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

#[test]
fn order_by_numbers_in_output_order() {
    // PG17: 並べ替えの後に出力順で採番する（a = 1,2,3 に 1,2,3）。
    let (g, used) = rows("SELECT nextval('sq'), a FROM t ORDER BY a", &[3, 1, 2]);
    assert_eq!(g, pairs(&[(1, 1), (2, 2), (3, 3)]));
    assert_eq!(used, 3);
    let (g, _) = rows("SELECT nextval('sq'), a FROM t ORDER BY 2", &[3, 1, 2]);
    assert_eq!(g, pairs(&[(1, 1), (2, 2), (3, 3)]));
    let (g, _) = rows("SELECT a, nextval('sq') FROM t ORDER BY 1 DESC", &[3, 1, 2]);
    assert_eq!(g, pairs(&[(3, 1), (2, 2), (1, 3)]));
}

#[test]
fn limit_consumes_only_output_rows() {
    let (g, used) = rows(
        "SELECT nextval('sq'), a FROM t ORDER BY a DESC LIMIT 2",
        &[3, 1, 2],
    );
    assert_eq!(g, pairs(&[(1, 3), (2, 2)]));
    assert_eq!(used, 2);
    let (_, used) = rows("SELECT nextval('sq') FROM t LIMIT 1", &[3, 1, 2]);
    assert_eq!(used, 1);
    let (_, used) = rows("SELECT nextval('sq') FROM t LIMIT 10", &[3, 1, 2]);
    assert_eq!(used, 3);
}

#[test]
fn offset_rows_are_consumed_too() {
    // PG17: 読み飛ばした行も消費する（LIMIT 1 OFFSET 1 は 2 消費で、返る値は 2）。
    let (g, used) = rows("SELECT nextval('sq') FROM t LIMIT 1 OFFSET 1", &[3, 1, 2]);
    assert_eq!(g, vec![some(&[2])]);
    assert_eq!(used, 2);
    let (g, used) = rows(
        "SELECT nextval('sq'), a FROM t ORDER BY a DESC LIMIT 1 OFFSET 1",
        &[3, 1, 2],
    );
    assert_eq!(g, pairs(&[(2, 2)]));
    assert_eq!(used, 2);
    let (g, used) = rows("SELECT nextval('sq') FROM t OFFSET 2", &[3, 1, 2]);
    assert_eq!(g, vec![some(&[3])]);
    assert_eq!(used, 3);
    let (g, used) = rows(
        "SELECT nextval('sq') FROM t ORDER BY a OFFSET 5",
        &[3, 1, 2],
    );
    assert!(g.is_empty());
    assert_eq!(used, 3);
}

#[test]
fn where_filtered_rows_are_not_consumed() {
    let (g, used) = rows(
        "SELECT nextval('sq'), a FROM t WHERE a > 1 ORDER BY a LIMIT 1",
        &[3, 1, 2],
    );
    assert_eq!(g, pairs(&[(1, 2)]));
    assert_eq!(used, 1);
}

#[test]
fn from_less_limit_and_offset() {
    let (core, _g, mut s) = setup3("sql4363_fromless", 0);
    assert_eq!(
        grid(auto(&core, &mut s, "SELECT nextval('sq') LIMIT 1")),
        vec![some(&[1])]
    );
    assert_eq!(consumed(&core, &mut s), 1);
    // LIMIT 0 は 0 消費（次の払い出しは 3）。
    assert!(grid(auto(&core, &mut s, "SELECT nextval('sq') LIMIT 0")).is_empty());
    assert_eq!(next(&core, &mut s, "sq"), 3);
    // OFFSET 1 は 0 行だが 1 消費。
    assert!(grid(auto(&core, &mut s, "SELECT nextval('sq') OFFSET 1")).is_empty());
    assert_eq!(next(&core, &mut s, "sq"), 5);
    assert_eq!(
        grid(auto(&core, &mut s, "SELECT nextval('sq') LIMIT 1 OFFSET 0")),
        vec![some(&[6])]
    );
}

/// 採番項目を参照するキー・`WITH TIES`・行に依存する式などは閉じたまま（採番しない）。
// tracked: #4363
#[test]
fn keys_referencing_the_item_and_ties_stay_rejected() {
    let (core, _g, mut s) = setup_rows("sql4363_rejected", &[3, 1, 2]);
    for sql in [
        "SELECT nextval('sq') AS n, a FROM t ORDER BY n DESC",
        "SELECT nextval('sq'), a FROM t ORDER BY 1",
        "SELECT nextval('sq'), a FROM t ORDER BY nextval",
        "SELECT nextval('sq'), a FROM t ORDER BY nextval('sq')",
        "SELECT nextval('sq'), a FROM t ORDER BY a FETCH FIRST 1 ROWS WITH TIES",
        "SELECT a + nextval('sq') FROM t",
        "SELECT nextval('sq') FROM t WHERE nextval('sq') > 0",
    ] {
        assert_eq!(code(auto(&core, &mut s, sql)), "0A000", "{sql}");
    }
    assert_eq!(next(&core, &mut s, "sq"), 1);
}

#[test]
fn rolled_back_transaction_keeps_consumed_values() {
    let (core, _g, mut s) = setup_rows("sql4363_tx", &[3, 1, 2]);
    let mut txn = core.new_session_transaction();
    tx(&core, &mut s, &mut txn, "BEGIN").unwrap();
    let g = grid(tx(
        &core,
        &mut s,
        &mut txn,
        "SELECT nextval('sq'), a FROM t ORDER BY a LIMIT 2",
    ));
    assert_eq!(g, pairs(&[(1, 1), (2, 2)]));
    tx(&core, &mut s, &mut txn, "ROLLBACK").unwrap();
    assert_eq!(next(&core, &mut s, "sq"), 3);
}

#[test]
fn describe_does_not_consume() {
    let (core, _g, mut s) = setup_rows("sql4363_describe", &[3, 1, 2]);
    let prepared = core
        .parse_sql_prepared("SELECT nextval('sq') AS n, a FROM t ORDER BY a LIMIT 2 OFFSET 1")
        .unwrap_or_else(|e| panic!("{e:?}"));
    let cols = core
        .describe_prepared_in_session(&s, &prepared)
        .unwrap_or_else(|e| panic!("{e:?}"))
        .expect("columns");
    assert_eq!(cols.len(), 2);
    assert_eq!(next(&core, &mut s, "sq"), 1);
}

#[test]
fn consumption_depends_only_on_the_callers_visible_rows() {
    let (core, _g) = new_core("sql4363_tenants");
    let mut def = ddl_session();
    auto_as(&core, "sys", &mut def, "CREATE SEQUENCE sq START 1").unwrap();
    auto_as(&core, "sys", &mut def, "CREATE TABLE t (a INTEGER)").unwrap();
    let tenants = [("alice", 3i64), ("bob", 5), ("carol", 0)];
    let mut sessions = Vec::new();
    for (t, n) in tenants {
        let mut s = SessionState::default();
        for i in 0..n {
            let v = 100 * (n - i);
            auto_as(&core, t, &mut s, &format!("INSERT INTO t (a) VALUES ({v})")).unwrap();
        }
        sessions.push(s);
    }
    for ((t, n), s) in tenants.iter().zip(sessions.iter_mut()) {
        let got = grid(auto_as(
            &core,
            t,
            s,
            "SELECT nextval('sq'), a FROM t ORDER BY a OFFSET 1",
        ));
        let want: Vec<(i64, i64)> = (2..=*n).map(|k| (k, 100 * k)).collect();
        assert_eq!(got, pairs(&want), "{t}");
        // 読み飛ばした行も含め、自テナントの可視行数だけ消費する。
        let sql = "SELECT nextval('sq')";
        assert_eq!(grid(auto_as(&core, t, s, sql)), vec![some(&[n + 1])], "{t}");
    }
    // 不在名は全テナントで同じ SQLSTATE・同じ文言（他テナントの存在を示さない）。
    let errs: Vec<String> = tenants
        .iter()
        .zip(sessions.iter_mut())
        .map(|((t, _), s)| {
            let e = auto_as(&core, t, s, "SELECT nextval('nope'), a FROM t LIMIT 1")
                .expect_err("absent");
            format!("{} {e:?}", e.wire_code())
        })
        .collect();
    assert!(errs.windows(2).all(|w| w[0] == w[1]), "{errs:?}");
}
