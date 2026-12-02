//! `sql3746_*` の結合テスト（Issue #3746。SQL-80・TABLE-27 のポインタ。設計記録: `docs/design/explicit-transaction.md`
//! 「#3746 の実装記録」）が共有する部品。世界（1 つの DB）の組み立て、Tx・autocommit の呼び出し、結果の簡約表示を持つ。
//!
//! 基準（オラクル）は「同じ DDL を autocommit で先に確定させた世界の、DDL を積んでいない Tx」と autocommit の結果。
//! 各ケースは相対（基準との一致）と絶対（行の値・件数・SQLSTATE）の両方で固定する。

use std::sync::Arc;

use engine::core::{EngineCore, PreparedSql};
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::exec::Cell;
use engine::sql::mode::SessionState;
use engine::sql::transaction::SessionTransaction;
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::temp_db::{unique_db_path, CleanupGuard};

/// DDL を積む既定の表の定義（SCHEMA `s` の `t`）。
pub(crate) const CREATE_ST: &str = "CREATE TABLE s.t (id BIGINT PRIMARY KEY, body TEXT)";

pub(crate) fn new_core(label: &str) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(label);
    let storage = Storage::open(&path).expect("open storage");
    (
        EngineCore::from_storage(storage, Box::new(CpuScalarProvider))
            .with_write_lock_wait(std::time::Duration::from_millis(150)),
        CleanupGuard(path),
    )
}

pub(crate) fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

pub(crate) fn ddl_session() -> SessionState {
    let mut s = SessionState::default();
    s.allow_ddl();
    s
}

pub(crate) fn auto_as(
    core: &EngineCore,
    tenant: &str,
    sql: &str,
) -> Result<SqlOutcome, SqlSurfaceError> {
    core.execute_sql_in_session(&ctx(tenant), &mut ddl_session(), sql)
}

pub(crate) fn auto_ok(core: &EngineCore, sql: &str) {
    auto_ok_as(core, "alice", sql);
}

pub(crate) fn auto_ok_as(core: &EngineCore, tenant: &str, sql: &str) {
    auto_as(core, tenant, sql).unwrap_or_else(|e| panic!("{tenant}: {sql}: {e:?}"));
}

pub(crate) fn tx_as<'a>(
    core: &'a EngineCore,
    tenant: &str,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> Result<SqlOutcome, SqlSurfaceError> {
    core.execute_sql_in_txn(&ctx(tenant), session, txn, sql)
}

pub(crate) fn tx<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> Result<SqlOutcome, SqlSurfaceError> {
    tx_as(core, "alice", session, txn, sql)
}

pub(crate) fn tx_ok<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> SqlOutcome {
    tx(core, session, txn, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"))
}

pub(crate) fn tx_code<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> &'static str {
    tx(core, session, txn, sql).expect_err(sql).wire_code()
}

/// 明示 Tx を開始し、`search_path` を指定されていれば設定する。
pub(crate) fn begin_session<'a>(
    core: &'a EngineCore,
    search_path: Option<&str>,
) -> (SessionState, SessionTransaction<'a>) {
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    tx_ok(core, &mut session, &mut txn, "BEGIN");
    if let Some(p) = search_path {
        tx_ok(
            core,
            &mut session,
            &mut txn,
            &format!("SET search_path TO {p}"),
        );
    }
    (session, txn)
}

/// 結果の簡約表示。成功は `ok`（`DROP TABLE` は skip の有無つき）、失敗は `<SQLSTATE>: <文言>`。
pub(crate) fn shown(r: &Result<SqlOutcome, SqlSurfaceError>) -> String {
    match r {
        Ok(SqlOutcome::DropTable(o)) => format!("ok DROP TABLE skipped={}", o.skipped()),
        Ok(_) => "ok".to_string(),
        Err(e) => format!("{}: {e}", e.wire_code()),
    }
}

/// 表（修飾名）の `id` 列の昇順。表が無ければ SQLSTATE を `Err` で返す。
pub(crate) fn ids_of(core: &EngineCore, tenant: &str, table: &str) -> Result<Vec<i64>, String> {
    match auto_as(core, tenant, &format!("SELECT id FROM {table} LIMIT 1000")) {
        Ok(SqlOutcome::Query(q)) => {
            let mut v: Vec<i64> = q
                .rows
                .iter()
                .map(|row| match row.cells.first() {
                    Some(Cell::SignedInteger(v)) => *v,
                    Some(Cell::Integer(v)) => i64::try_from(*v).expect("fits"),
                    other => panic!("integer cell expected, got {other:?}"),
                })
                .collect();
            v.sort_unstable();
            Ok(v)
        }
        Ok(other) => panic!("query expected: {other:?}"),
        Err(e) => Err(e.wire_code().to_string()),
    }
}

/// 拡張クエリの Parse（Tx の版を刻む）。Execute までの残りは [`ext_execute`] が行う。
pub(crate) fn ext_parse<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> Result<Arc<PreparedSql>, SqlSurfaceError> {
    Ok(Arc::new(core.parse_sql_prepared_with_declared_in_txn(
        session,
        txn,
        sql,
        &[],
    )?))
}

/// 拡張クエリの 1 文（Parse → 版の再照合 → Bind → Describe → Execute）。
pub(crate) fn ext<'a>(
    core: &'a EngineCore,
    tenant: &str,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> Result<SqlOutcome, SqlSurfaceError> {
    let prepared = ext_parse(core, session, txn, sql)?;
    ext_execute(core, tenant, session, txn, &prepared)
}

/// Parse 済みの文の再照合・Bind・Describe・Execute。
pub(crate) fn ext_execute<'a>(
    core: &'a EngineCore,
    tenant: &str,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    prepared: &Arc<PreparedSql>,
) -> Result<SqlOutcome, SqlSurfaceError> {
    let refreshed: Arc<PreparedSql> = core.refresh_prepared_in_txn(session, txn, prepared)?;
    let parsed = core.bind_refreshed_in_txn(session, txn, &refreshed, &[])?;
    core.describe_parsed_in_txn(session, txn, &parsed)?;
    core.execute_prepared_in_txn(&ctx(tenant), session, txn, &refreshed, &parsed)
}
