//! `sql3934_*` 共通の世界の組み立てと観測の補助（Issue #3934。SQL-52・SQL-80・WIRE-16 のポインタ。親 #3533）。
//!
//! 世界: alice・bob・carol が `src` を別内容で持つ。alice と bob は同名の SCHEMA `s` と `s.src` を別内容で持ち、
//! carol は `s` を持たない。

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::recovery::required_op_id::LedgerMode;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::exec::Cell;
use engine::sql::mode::SessionState;
use engine::sql::transaction::SessionTransaction;
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::temp_db;
use temp_db::{unique_db_path, CleanupGuard};

pub(crate) const MISSING: &str = "42P01";

pub(crate) fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

pub(crate) fn ddl_session() -> SessionState {
    let mut s = SessionState::default();
    s.allow_ddl();
    s
}

pub(crate) fn world(label: &str, mode: Option<LedgerMode>) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(label);
    let storage = Storage::open(&path).expect("open storage");
    let mut core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider))
        .with_write_lock_wait(std::time::Duration::from_millis(150));
    if let Some(m) = mode {
        core = core.with_ledger_mode(m);
    }
    auto_ok(
        &core,
        "alice",
        "CREATE TABLE src (id BIGINT PRIMARY KEY, a INTEGER, t TEXT)",
    );
    for (tenant, rows) in [
        ("alice", "(1, 10, 'a1'), (2, 20, 'a2')"),
        ("bob", "(3, 30, 'b1')"),
        ("carol", "(4, 40, 'c1'), (5, 50, 'c2'), (6, 60, 'c3')"),
    ] {
        auto_ok(
            &core,
            tenant,
            &format!("INSERT INTO src (id, a, t) VALUES {rows} USING OPERATION_ID 'seed-{tenant}'"),
        );
    }
    for (tenant, row) in [
        ("alice", "(101, 1, 'sa')"),
        ("bob", "(201, 2, 'sb'), (202, 3, 'sb2')"),
    ] {
        auto_ok(&core, tenant, "CREATE SCHEMA s");
        auto_ok(
            &core,
            tenant,
            "CREATE TABLE s.src (id BIGINT PRIMARY KEY, a INTEGER, t TEXT)",
        );
        auto_ok(
            &core,
            tenant,
            &format!(
                "INSERT INTO s.src (id, a, t) VALUES {row} USING OPERATION_ID 'seed-s-{tenant}'"
            ),
        );
    }
    (core, CleanupGuard(path))
}

pub(crate) fn auto(
    core: &EngineCore,
    tenant: &str,
    sql: &str,
) -> Result<SqlOutcome, SqlSurfaceError> {
    core.execute_sql_in_session(&ctx(tenant), &mut ddl_session(), sql)
}

pub(crate) fn auto_ok(core: &EngineCore, tenant: &str, sql: &str) -> SqlOutcome {
    auto(core, tenant, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"))
}

pub(crate) fn code<T: std::fmt::Debug>(r: Result<T, SqlSurfaceError>) -> String {
    match r {
        Ok(v) => panic!("expected error, got {v:?}"),
        Err(e) => e.wire_code().to_string(),
    }
}

pub(crate) fn tx<'a>(
    core: &'a EngineCore,
    tenant: &str,
    s: &mut SessionState,
    t: &mut SessionTransaction<'a>,
    sql: &str,
) -> Result<SqlOutcome, SqlSurfaceError> {
    core.execute_sql_in_txn(&ctx(tenant), s, t, sql)
}

pub(crate) fn tx_ok<'a>(
    core: &'a EngineCore,
    tenant: &str,
    s: &mut SessionState,
    t: &mut SessionTransaction<'a>,
    sql: &str,
) -> SqlOutcome {
    tx(core, tenant, s, t, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"))
}

pub(crate) fn ctas_rows(o: &SqlOutcome) -> Option<u64> {
    match o {
        SqlOutcome::CreateTableAs(c) => c.rows(),
        other => panic!("expected CreateTableAs, got {other:?}"),
    }
}

/// 表の全行と列名の文字列表現（オラクルとの比較用）。失敗は SQLSTATE。
pub(crate) fn dump(core: &EngineCore, tenant: &str, table: &str) -> String {
    match auto(core, tenant, &format!("SELECT * FROM {table} ORDER BY 1")) {
        Ok(SqlOutcome::Query(r)) => {
            let cells: Vec<String> = r
                .rows
                .iter()
                .map(|row| {
                    row.cells
                        .iter()
                        .map(|c| format!("{c:?}"))
                        .collect::<Vec<_>>()
                        .join(",")
                })
                .collect();
            format!("{:?}|{}", r.columns, cells.join(";"))
        }
        Ok(other) => panic!("unexpected {other:?}"),
        Err(e) => e.wire_code().to_string(),
    }
}

pub(crate) fn count(core: &EngineCore, tenant: &str, table: &str) -> Result<u64, String> {
    match auto(core, tenant, &format!("SELECT COUNT(*) FROM {table}")) {
        Ok(SqlOutcome::Query(r)) => match r.rows[0].cells[0] {
            Cell::Integer(v) => Ok(v),
            ref o => panic!("unexpected {o:?}"),
        },
        Ok(other) => panic!("expected Query, got {other:?}"),
        Err(e) => Err(e.wire_code().to_string()),
    }
}

/// 行の `id` 列を昇順で返す。失敗は SQLSTATE。
pub(crate) fn ids(core: &EngineCore, tenant: &str, table: &str) -> Result<Vec<i64>, String> {
    match auto(core, tenant, &format!("SELECT id FROM {table} ORDER BY id")) {
        Ok(SqlOutcome::Query(r)) => Ok(r
            .rows
            .iter()
            .map(|row| match row.cells[0] {
                Cell::SignedInteger(v) => v,
                ref o => panic!("unexpected {o:?}"),
            })
            .collect()),
        Ok(other) => panic!("unexpected {other:?}"),
        Err(e) => Err(e.wire_code().to_string()),
    }
}

/// 結果の簡約表示（成功は種別・件数、失敗は `<SQLSTATE>: <文言>`）に Tx の状態を付ける。
pub(crate) fn show(r: &Result<SqlOutcome, SqlSurfaceError>, t: &SessionTransaction<'_>) -> String {
    let body = match r {
        Ok(SqlOutcome::CreateTableAs(c)) => format!("ok CTAS {:?}", c.rows()),
        Ok(SqlOutcome::Query(q)) => format!("ok SELECT {}", q.rows.len()),
        Ok(other) => {
            let d = format!("{other:?}");
            let name: String = d.chars().take_while(|c| c.is_alphanumeric()).collect();
            format!("ok {name}")
        }
        Err(e) => format!("{}: {e}", e.wire_code()),
    };
    format!("{body} [{:?}]", t.status())
}

/// 同じ文を新しい Tx で流して成功する（台帳が残っていれば `23505` で失敗する）ことを確かめ、ROLLBACK で戻す。
/// 成功以外（`23505` 以外の失敗を含む）は `false` を返し、エラー内容を標準エラーへ出す。
pub(crate) fn ledger_absent(core: &EngineCore, tenant: &str, sql: &str) -> bool {
    let mut s = ddl_session();
    let mut t = core.new_session_transaction();
    tx_ok(core, tenant, &mut s, &mut t, "BEGIN");
    let r = tx(core, tenant, &mut s, &mut t, sql);
    let absent = r.is_ok();
    if let Err(e) = &r {
        eprintln!("ledger_absent: {tenant}: {sql}: {}: {e}", e.wire_code());
    }
    let _ = tx(core, tenant, &mut s, &mut t, "ROLLBACK");
    absent
}
