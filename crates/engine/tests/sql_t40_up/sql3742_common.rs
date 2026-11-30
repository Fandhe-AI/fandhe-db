//! `sql3742_*` の共通ヘルパー（SQL-80・SQL-31・TABLE-24 のポインタ、Issue #3742。
//! 設計記録: `docs/design/explicit-transaction.md`「#3742 の実装記録」）。
//!
//! 同じ Tx で `ALTER SEQUENCE ... RESTART` した SEQUENCE の採番を、トリガ本体・COPY・`DO` の入口から観測するための
//! 世界の構築（SEQUENCE `s` を `START 10` で作り 3 回払い出して現在値 12 にする）と、入口の駆動・観測を置く。
//! 採番位置は書き込みでしか観測できないため、トリガ本体は public の `audit`・`audit2` へ書き、その行の `n` を読む。
//! 世界 A は RESTART を発火と同じ Tx に積み、世界 B は RESTART を autocommit で先に確定して DDL の無い Tx で同じ文を流す。

use std::sync::Arc;

use engine::core::{CopyPlan, EngineCore, PreparedSql};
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
    let mut session = SessionState::default();
    session.allow_ddl();
    session
}

/// 解決テナントを束縛したセッション（wire-server の接続と同じ。拡張クエリの Parse が SCHEMA を解決するのに要る）。
pub(crate) fn bound_session() -> SessionState {
    let mut session = ddl_session();
    assert!(session.bind_resolution_tenant("alice"));
    session
}

pub(crate) fn auto(
    core: &EngineCore,
    tenant: &str,
    sql: &str,
) -> Result<SqlOutcome, SqlSurfaceError> {
    core.execute_sql_in_session(&ctx(tenant), &mut ddl_session(), sql)
}

pub(crate) fn auto_ok(core: &EngineCore, tenant: &str, sql: &str) {
    auto(core, tenant, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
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

pub(crate) fn tx_ok<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> SqlOutcome {
    tx_as(core, "alice", session, txn, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"))
}

pub(crate) fn tx_err<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> SqlSurfaceError {
    tx_as(core, "alice", session, txn, sql).expect_err(sql)
}

pub(crate) fn int_cell(cell: Option<&Cell>) -> i64 {
    match cell {
        Some(Cell::SignedInteger(v)) => *v,
        Some(Cell::Integer(v)) => i64::try_from(*v).expect("fits"),
        other => panic!("integer cell expected, got {other:?}"),
    }
}

pub(crate) fn returned_int(sql: &str, out: SqlOutcome) -> i64 {
    match out {
        SqlOutcome::Query(r) => int_cell(r.rows.first().and_then(|row| row.cells.first())),
        SqlOutcome::Returning(r) => {
            int_cell(r.result.rows.first().and_then(|row| row.cells.first()))
        }
        other => panic!("{sql}: unexpected outcome {other:?}"),
    }
}

static NEXT_PROBE_ID: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(900_000);

/// 採番位置の観測用の INSERT 文（`probe` 表の `n` へ `nextval` を入れて `RETURNING n` で読む）。
pub(crate) fn probe_insert(seq: &str) -> String {
    let id = NEXT_PROBE_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!(
        "INSERT INTO probe (id, n) VALUES ({id}, nextval('{seq}')) RETURNING n USING OPERATION_ID 'probe-{id}'"
    )
}

/// autocommit で `nextval('<seq>')` を 1 回払い出した値（テナント指定）。
pub(crate) fn auto_next(core: &EngineCore, tenant: &str, seq: &str) -> i64 {
    let sql = probe_insert(seq);
    let out = auto(core, tenant, &sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    returned_int(&sql, out)
}

/// Tx 内で `nextval('<seq>')` を 1 回払い出した値。
pub(crate) fn tx_next<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    seq: &str,
) -> i64 {
    let sql = probe_insert(seq);
    let out = tx_ok(core, session, txn, &sql);
    returned_int(&sql, out)
}

/// トリガ本体の形。`Explicit` は `VALUES (.., nextval('s'))`、`Default` は列の `DEFAULT nextval('s')`、
/// `Both` は 1 回の発火で両方を使う。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Body {
    Explicit,
    Default,
    Both,
}

/// トリガの発火位置。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Timing {
    BeforeRow,
    AfterRow,
    BeforeStatement,
    AfterStatement,
}

impl Timing {
    fn clause(self) -> &'static str {
        match self {
            Timing::BeforeRow => "BEFORE INSERT ON app.tt FOR EACH ROW",
            Timing::AfterRow => "AFTER INSERT ON app.tt FOR EACH ROW",
            Timing::BeforeStatement => "BEFORE INSERT ON app.tt FOR EACH STATEMENT",
            Timing::AfterStatement => "AFTER INSERT ON app.tt FOR EACH STATEMENT",
        }
    }
    fn is_row(self) -> bool {
        matches!(self, Timing::BeforeRow | Timing::AfterRow)
    }
}

/// 発火の入口。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Entry {
    /// 簡易クエリの `INSERT`。
    Insert,
    /// 拡張クエリ（Parse → Bind → Execute）の Execute。
    Ext,
    /// 簡易クエリの `COPY FROM STDIN`。
    Copy,
}

pub(crate) const ENTRIES: [Entry; 3] = [Entry::Insert, Entry::Ext, Entry::Copy];

fn trigger_function(timing: Timing, body: Body) -> String {
    // 文トリガでは NEW が無いので、行 id は固定の 1000 番台を使う。
    let id = if timing.is_row() { "NEW.id" } else { "1000" };
    let ret = match timing {
        Timing::BeforeRow => "RETURN NEW;",
        _ => "RETURN NULL;",
    };
    let inner = match body {
        Body::Explicit => format!("INSERT INTO audit (id, n) VALUES ({id}, nextval('s'));"),
        Body::Default => format!("INSERT INTO audit2 (id) VALUES ({id});"),
        Body::Both => format!(
            "INSERT INTO audit (id, n) VALUES ({id}, nextval('s')); INSERT INTO audit2 (id) VALUES ({id});"
        ),
    };
    format!(
        "CREATE FUNCTION trg() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN {inner} {ret} END $$"
    )
}

/// SEQUENCE `s`（`START 10`、3 回払い出して現在値 12）・観測用の `probe`・トリガ先の `audit`・`audit2`・SCHEMA `app` の
/// `app.tt`（`audit` へ書くトリガ付き）を備えた core。
pub(crate) fn world(label: &str, timing: Timing, body: Body) -> (EngineCore, CleanupGuard) {
    let (core, g) = new_core(label);
    auto_ok(
        &core,
        "alice",
        "CREATE TABLE probe (id BIGINT PRIMARY KEY, n BIGINT)",
    );
    auto_ok(&core, "alice", "CREATE SEQUENCE s START 10");
    for _ in 0..3 {
        auto_next(&core, "alice", "s");
    }
    auto_ok(
        &core,
        "alice",
        "CREATE TABLE audit (id BIGINT PRIMARY KEY, n BIGINT)",
    );
    auto_ok(
        &core,
        "alice",
        "CREATE TABLE audit2 (id BIGINT PRIMARY KEY, n BIGINT DEFAULT nextval('s'))",
    );
    auto_ok(&core, "alice", "CREATE SCHEMA app");
    auto_ok(
        &core,
        "alice",
        "CREATE TABLE app.tt (id BIGINT PRIMARY KEY, body TEXT)",
    );
    auto_ok(&core, "alice", &trigger_function(timing, body));
    auto_ok(
        &core,
        "alice",
        &format!(
            "CREATE TRIGGER trg {} EXECUTE FUNCTION trg()",
            timing.clause()
        ),
    );
    (core, g)
}

fn text(v: &str) -> Option<Vec<u8>> {
    Some(v.as_bytes().to_vec())
}

/// 拡張クエリで 1 文を Parse → Bind → Execute する。
pub(crate) fn ext_as<'a>(
    core: &'a EngineCore,
    tenant: &str,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
    values: &[Option<Vec<u8>>],
) -> Result<SqlOutcome, SqlSurfaceError> {
    let prepared =
        Arc::new(core.parse_sql_prepared_with_declared_in_txn(session, txn, sql, &[])?);
    let refreshed: Arc<PreparedSql> = core.refresh_prepared_in_txn(session, txn, &prepared)?;
    let parsed = core.bind_refreshed_in_txn(session, txn, &refreshed, values)?;
    core.describe_parsed_in_txn(session, txn, &parsed)?;
    core.execute_prepared_in_txn(&ctx(tenant), session, txn, &refreshed, &parsed)
}

/// 任意の `COPY ... FROM STDIN` 文を `tenant` の権限で開始→投入→確定する（wire-server の CopyIn 完了処理と同じ呼び出し順）。
pub(crate) fn copy_stmt_as<'e>(
    core: &'e EngineCore,
    tenant: &str,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'e>,
    stmt: &str,
    data: &[u8],
) -> Result<u64, SqlSurfaceError> {
    let policy = ctx(tenant);
    let plan = core.begin_copy_in_txn(&policy, session, txn, stmt)?;
    let CopyPlan::From(mut cs) = plan else {
        panic!("expected COPY FROM STDIN plan");
    };
    cs.feed(data)?;
    let batch = cs.finish()?;
    core.commit_copy_in_txn_in_session(&policy, session, txn, batch)
        .map(|o| o.rows_affected)
}

/// `app.tt` へ `ids` の行を 1 文で入れる。成功は受理行数、失敗は SQLSTATE と文言。
pub(crate) fn fire<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    entry: Entry,
    ids: &[i64],
) -> Result<u64, (&'static str, String)> {
    let r: Result<u64, SqlSurfaceError> = match entry {
        Entry::Insert => {
            let values: Vec<String> = ids.iter().map(|i| format!("({i}, 'x')")).collect();
            let sql = format!("INSERT INTO app.tt (id, body) VALUES {}", values.join(", "));
            tx_as(core, "alice", session, txn, &sql).map(|o| match o {
                SqlOutcome::Insert(o) => o.rows_affected,
                other => panic!("{sql}: unexpected outcome {other:?}"),
            })
        }
        Entry::Ext => {
            let marks: Vec<String> = (0..ids.len())
                .map(|k| format!("(${}, ${})", 2 * k + 1, 2 * k + 2))
                .collect();
            let sql = format!("INSERT INTO app.tt (id, body) VALUES {}", marks.join(", "));
            let values: Vec<Option<Vec<u8>>> = ids
                .iter()
                .flat_map(|i| [text(&i.to_string()), text("x")])
                .collect();
            ext_as(core, "alice", session, txn, &sql, &values).map(|o| match o {
                SqlOutcome::Insert(o) => o.rows_affected,
                other => panic!("{sql}: unexpected outcome {other:?}"),
            })
        }
        Entry::Copy => {
            let data: String = ids.iter().map(|i| format!("{i}\tx\n")).collect();
            copy_stmt_as(
                core,
                "alice",
                session,
                txn,
                "COPY app.tt (id, body) FROM STDIN",
                data.as_bytes(),
            )
        }
    };
    r.map_err(|e| (e.wire_code(), e.to_string()))
}

/// `audit` と `audit2` の `n` を昇順で返す（本体が払い出した値の観測）。
pub(crate) fn audit_ns(core: &EngineCore, session: &mut SessionState) -> Vec<i64> {
    let mut v = Vec::new();
    for table in ["audit", "audit2"] {
        let sql = format!("SELECT n FROM {table} LIMIT 1000");
        let out = core
            .execute_sql_in_session(&ctx("alice"), session, &sql)
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        if let SqlOutcome::Query(r) = out {
            v.extend(r.rows.iter().map(|row| int_cell(row.cells.first())));
        }
    }
    v.sort_unstable();
    v
}

/// Tx 内の `audit`・`audit2` の `n`（同じ Tx の未コミットの行を読む）。
pub(crate) fn tx_audit_ns<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
) -> Vec<i64> {
    let mut v = Vec::new();
    for table in ["audit", "audit2"] {
        let sql = format!("SELECT n FROM {table} LIMIT 1000");
        if let SqlOutcome::Query(r) = tx_ok(core, session, txn, &sql) {
            v.extend(r.rows.iter().map(|row| int_cell(row.cells.first())));
        }
    }
    v.sort_unstable();
    v
}
