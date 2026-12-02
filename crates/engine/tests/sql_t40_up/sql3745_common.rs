//! `sql3745_*` の追加テスト（Issue #3745。SQL-80 のポインタ。設計記録: `docs/design/explicit-transaction.md` の
//! 「#3745 の実装記録」）が共有する部品。DDL 済みの Tx の拡張クエリ（Parse → Bind → Describe → Execute）を、
//! wire-server の `extended_query.rs` と同じ順に engine の入口へ流し、段ごとの結果と Tx の状態を絶対値の文字列に
//! 落として比べる。基準は「同じ文を簡易クエリで流した結果」と「再 Parse・再 Bind した対照」。

use std::sync::Arc;

use engine::core::{EngineCore, PreparedSql};
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::mode::SessionState;
use engine::sql::params::DeclaredParamType;
use engine::sql::transaction::SessionTransaction;
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::sql3737_common::{brief, rows_text};
use crate::temp_db::{unique_db_path, CleanupGuard};

/// 再 Parse の照合（`refresh_incompatible`）が返す固定文言（`0A000` と一体）。名前・件数を含まない。
pub(crate) const REFRESH_INCOMPATIBLE: &str =
    "0A000: feature not supported: cached plan must not change result type or parameter types; re-prepare the statement";

/// 準備済み文が参照していた列が消えたときの固定文言（`42703` と一体。Issue #3824）。列名・表名・SCHEMA 名を含まない。
pub(crate) const VANISHED_COLUMN: &str =
    "42703: column referenced by the prepared statement no longer exists; re-prepare the statement";

pub(crate) fn new_core(label: &str) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(label);
    let storage = Storage::open(&path).expect("open storage");
    (
        EngineCore::from_storage(storage, Box::new(CpuScalarProvider)),
        CleanupGuard(path),
    )
}

pub(crate) fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

/// DDL 権限を持ち、解決テナントを束縛したセッション（wire-server の接続と同じ）。
pub(crate) fn operator(tenant: &str) -> SessionState {
    let mut session = SessionState::default();
    session.allow_ddl();
    assert!(session.bind_resolution_tenant(tenant));
    session
}

/// 簡易クエリ（Tx 対応）。
pub(crate) fn tx<'a>(
    core: &'a EngineCore,
    tenant: &str,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> Result<SqlOutcome, SqlSurfaceError> {
    core.execute_sql_in_txn(&ctx(tenant), session, txn, sql)
}

pub(crate) fn tx_ok<'a>(
    core: &'a EngineCore,
    tenant: &str,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> SqlOutcome {
    tx(core, tenant, session, txn, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"))
}

/// 自動コミットの簡易クエリ（別セッション）。
pub(crate) fn auto_ok(core: &EngineCore, tenant: &str, sql: &str) {
    let mut s = operator(tenant);
    core.execute_sql_in_session(&ctx(tenant), &mut s, sql)
        .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
}

/// 確定済みの状態の probe（別セッションの autocommit）。失敗は `probe failed: ...`。
pub(crate) fn probe_auto(core: &EngineCore, tenant: &str, sql: &str) -> String {
    let mut s = operator(tenant);
    match core.execute_sql_in_session(&ctx(tenant), &mut s, sql) {
        Ok(SqlOutcome::Query(q)) => rows_text(&q),
        other => format!("probe failed: {}", brief(&other)),
    }
}

/// Tx 内の probe。
pub(crate) fn probe_tx<'a>(
    core: &'a EngineCore,
    tenant: &str,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> String {
    match tx(core, tenant, session, txn, sql) {
        Ok(SqlOutcome::Query(q)) => rows_text(&q),
        other => format!("probe failed: {}", brief(&other)),
    }
}

pub(crate) fn text(v: &str) -> Option<Vec<u8>> {
    Some(v.as_bytes().to_vec())
}

pub(crate) fn texts(vs: &[&str]) -> Vec<Option<Vec<u8>>> {
    vs.iter().map(|v| text(v)).collect()
}

/// 宣言型つきの Parse（`declared` が空なら宣言なし）。`Err` は `wire_code: 文言`。
pub(crate) fn parse<'a>(
    core: &'a EngineCore,
    session: &SessionState,
    txn: &SessionTransaction<'a>,
    sql: &str,
    declared: &[Option<DeclaredParamType>],
) -> Result<Arc<PreparedSql>, String> {
    core.parse_sql_prepared_with_declared_in_txn(session, txn, sql, declared)
        .map(Arc::new)
        .map_err(|e| format!("{}: {e}", e.wire_code()))
}

fn err_text(e: &SqlSurfaceError) -> String {
    format!("{}: {e}", e.wire_code())
}

/// 拡張クエリ 1 文の段ごとの観測。各段は `ok` か `<SQLSTATE>: <文言>`、Execute は Bind が拒否したとき `skipped`。
#[derive(Debug, PartialEq, Eq, Clone)]
pub(crate) struct Ext {
    /// Describe(S)（`describe_prepared_in_txn`）。副作用は無い。
    pub(crate) describe_s: String,
    /// Bind（`refresh_prepared_in_txn` → `bind_refreshed_in_txn` → `describe_parsed_in_txn`）。
    pub(crate) bind: String,
    /// Execute の結果の簡約表示（`brief`）か、Bind 拒否なら `skipped`。
    pub(crate) execute: String,
    /// 全段の後の Tx の状態（engine で `Failed` にするのは Execute の失敗だけ）。
    pub(crate) status: String,
}

impl Ext {
    pub(crate) fn of(describe_s: &str, bind: &str, execute: &str, status: &str) -> Ext {
        Ext {
            describe_s: describe_s.to_string(),
            bind: bind.to_string(),
            execute: execute.to_string(),
            status: status.to_string(),
        }
    }
}

/// Parse 済みの文を Describe(S)・Bind・Execute の順に流して観測する（Describe(S) は副作用が無いので先に見る）。
pub(crate) fn observe<'a>(
    core: &'a EngineCore,
    tenant: &str,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    prepared: &Arc<PreparedSql>,
    values: &[Option<Vec<u8>>],
) -> Ext {
    let describe_s = match core.describe_prepared_in_txn(session, txn, prepared) {
        Ok(_) => "ok".to_string(),
        Err(e) => err_text(&e),
    };
    let bound = (|| {
        let refreshed = core.refresh_prepared_in_txn(session, txn, prepared)?;
        let parsed = core.bind_refreshed_in_txn(session, txn, &refreshed, values)?;
        core.describe_parsed_in_txn(session, txn, &parsed)?;
        Ok::<_, SqlSurfaceError>((refreshed, parsed))
    })();
    let (bind, execute) = match bound {
        Err(e) => (err_text(&e), "skipped".to_string()),
        Ok((refreshed, parsed)) => {
            let r = core.execute_prepared_in_txn(&ctx(tenant), session, txn, &refreshed, &parsed);
            ("ok".to_string(), brief(&r))
        }
    };
    Ext {
        describe_s,
        bind,
        execute,
        status: format!("{:?}", txn.status()),
    }
}
