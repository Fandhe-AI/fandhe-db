//! 評価済みの行を集計・述語へ渡す経路の型対応の結合テスト（SQL-62 (3)・RLS-10、Issue #4598）。
//!
//! 期待値を直接書く。派生表・JOIN・`LIMIT` 付き本文は `MATERIALIZED` の有無で経路が同じため、
//! 有無の比較だけでは誤りを検出できない。

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::exec::{Cell, QueryResult};
use engine::sql::mode::SessionState;
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::temp_db::{unique_db_path, CleanupGuard};

fn new_core() -> (EngineCore, CleanupGuard) {
    let path = unique_db_path("sql4598");
    let storage = Storage::open(&path).expect("open storage");
    (
        EngineCore::from_storage(storage, Box::new(CpuScalarProvider)),
        CleanupGuard(path),
    )
}

fn run(core: &EngineCore, tenant: &str, sql: &str) -> Result<SqlOutcome, SqlSurfaceError> {
    let ctx = PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant");
    let mut session = SessionState::default();
    session.allow_ddl();
    core.execute_sql_in_session(&ctx, &mut session, sql)
}

fn ok(core: &EngineCore, tenant: &str, sql: &str) {
    run(core, tenant, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
}

fn query(core: &EngineCore, tenant: &str, sql: &str) -> Result<QueryResult, SqlSurfaceError> {
    match run(core, tenant, sql)? {
        SqlOutcome::Query(result) => Ok(result),
        other => panic!("expected Query outcome for {sql}, got {other:?}"),
    }
}

fn cells(core: &EngineCore, tenant: &str, sql: &str) -> Vec<Vec<Cell>> {
    query(core, tenant, sql)
        .unwrap_or_else(|e| panic!("{sql}: {e:?}"))
        .rows
        .into_iter()
        .map(|r| r.cells)
        .collect()
}

/// 原因 A: 変換の腕の無い型（`INTERVAL`）を `MATERIALIZED` の CTE の上で集計する。
#[test]
fn interval_aggregate_over_materialized_cte() {
    let (core, _g) = new_core();
    ok(&core, "alice", "CREATE TABLE t (k TEXT, v INTERVAL)");
    ok(
        &core,
        "alice",
        "INSERT INTO t (k, v) VALUES ('k', INTERVAL '1 day')",
    );
    let rows = cells(
        &core,
        "alice",
        "WITH x AS MATERIALIZED (SELECT k, v FROM t) SELECT k, max(v) FROM x GROUP BY k",
    );
    assert_eq!(rows.len(), 1, "{rows:?}");
}

/// 原因 B: JOIN の集計が符号なし整数のセル（`row_number()`）を扱う。
#[test]
fn join_aggregate_over_window_rank_column() {
    let (core, _g) = new_core();
    ok(&core, "alice", "CREATE TABLE t (k TEXT)");
    ok(&core, "alice", "CREATE TABLE u (k TEXT)");
    ok(&core, "alice", "INSERT INTO t (k) VALUES ('k')");
    ok(&core, "alice", "INSERT INTO u (k) VALUES ('k')");
    let rows = cells(
        &core,
        "alice",
        "WITH x AS MATERIALIZED (SELECT k, row_number() OVER (ORDER BY k) AS n FROM t) \
         SELECT max(x.n) FROM x JOIN u ON x.k = u.k",
    );
    assert_eq!(rows, vec![vec![Cell::SignedInteger(1)]]);
}

/// 原因 C: セルの scale が値ごとに違う numeric（`avg(int)`）を再び集計する。
#[test]
fn numeric_reaggregation_accepts_mixed_scales() {
    let (core, _g) = new_core();
    ok(&core, "alice", "CREATE TABLE t (k TEXT, v INTEGER)");
    ok(
        &core,
        "alice",
        "INSERT INTO t (k, v) VALUES ('a', 1), ('b', 100000), ('b', 100001)",
    );
    let rows = cells(
        &core,
        "alice",
        "WITH x AS MATERIALIZED (SELECT k, avg(v) AS a FROM t GROUP BY k) SELECT max(a) FROM x",
    );
    assert_eq!(rows.len(), 1, "{rows:?}");
}
