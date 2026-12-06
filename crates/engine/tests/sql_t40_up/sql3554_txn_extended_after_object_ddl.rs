//! DDL 前に Parse した拡張クエリの準備済み文が、#3554 のオブジェクト DDL（`CREATE OR REPLACE VIEW`・
//! `ALTER SEQUENCE ... RESTART`・`DROP SCHEMA ... CASCADE`）の後の Bind・Execute で古いカタログのまま
//! 実行されないことの結合テスト（Issue #3554・#3551 との統合。SQL-80・SQL-31 のポインタ）。
//!
//! 呼び出し順は wire-server の拡張クエリ経路と同じ（txn 対応の Parse → `refresh_prepared_in_txn` →
//! `bind_refreshed_in_txn` → `describe_parsed_in_txn` → `execute_prepared_in_txn`）。これらの DDL は
//! `mark_ddl_started` で `TxnCatalogView` の版を進めるため、版が合わない準備済み文は再 Parse・照合され、
//! 通らなければ `0A000`（fail-closed）になる。受理される場合も新しい定義の結果だけを返す。

use std::sync::Arc;

use engine::core::{EngineCore, ParsedSql, PreparedSql};
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::allowlist::SqlSurfaceError;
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
        EngineCore::from_storage(storage, Box::new(CpuScalarProvider)),
        CleanupGuard(path),
    )
}

fn ctx() -> PolicyContext {
    PolicyContext::with_visibilities("alice", [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn session() -> SessionState {
    let mut s = SessionState::default();
    s.allow_ddl();
    assert!(s.bind_resolution_tenant("alice"));
    s
}

fn auto_ok(core: &EngineCore, sql: &str) {
    core.execute_sql_in_session(&ctx(), &mut session(), sql)
        .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
}

fn tx_ok<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) {
    core.execute_sql_in_txn(&ctx(), session, txn, sql)
        .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
}

fn parse<'a>(
    core: &'a EngineCore,
    session: &SessionState,
    txn: &SessionTransaction<'a>,
    sql: &str,
) -> Arc<PreparedSql> {
    Arc::new(
        core.parse_sql_prepared_with_declared_in_txn(session, txn, sql, &[])
            .unwrap_or_else(|e| panic!("parse {sql}: {e:?}")),
    )
}

/// Bind から Execute まで。どの段で失敗しても `wire_code` を返す。
fn bind_execute<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    prepared: &Arc<PreparedSql>,
) -> Result<SqlOutcome, &'static str> {
    let step = |e: SqlSurfaceError| e.wire_code();
    let refreshed = core
        .refresh_prepared_in_txn(session, txn, prepared)
        .map_err(step)?;
    let parsed: ParsedSql = core
        .bind_refreshed_in_txn(session, txn, &refreshed, &[])
        .map_err(step)?;
    core.describe_parsed_in_txn(session, txn, &parsed)
        .map_err(step)?;
    core.execute_prepared_in_txn(&ctx(), session, txn, &refreshed, &parsed)
        .map_err(step)
}

// tracked: #3533
#[test]
fn statement_parsed_before_create_or_replace_view_never_reads_the_old_definition() {
    let (core, _g) = new_core("sql3554-ext-replace-view");
    auto_ok(&core, "CREATE TABLE t (id BIGINT PRIMARY KEY, body TEXT)");
    for i in 1..=3 {
        auto_ok(
            &core,
            &format!("INSERT INTO t (id, body) VALUES ({i}, 'x') USING OPERATION_ID 'op-{i}'"),
        );
    }
    auto_ok(&core, "CREATE VIEW v AS SELECT id, body FROM t");
    let mut s = session();
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    let prepared = parse(&core, &s, &txn, "SELECT id FROM v");
    tx_ok(
        &core,
        &mut s,
        &mut txn,
        "CREATE OR REPLACE VIEW v AS SELECT id, body FROM t WHERE id = 1",
    );
    // 置換で `removed` が立つため、再 Parse の後も `check_post_ddl_statement` が拒否する（受け皿は #3533）。
    assert_eq!(
        bind_execute(&core, &mut s, &mut txn, &prepared).expect_err("must be rejected"),
        "0A000"
    );
}

/// DDL 前に Parse した文は、RESTART の後の Bind・Execute で RESTART 後の値（Tx カーソル）で採番する
/// （Issue #3702。共有メモリの古い現在値を読まない）。
#[test]
fn statement_parsed_before_alter_sequence_restart_numbers_from_the_restarted_position() {
    let (core, _g) = new_core("sql3554-ext-restart");
    auto_ok(&core, "CREATE TABLE t (id BIGINT PRIMARY KEY, n BIGINT)");
    auto_ok(&core, "CREATE SEQUENCE q");
    let mut s = session();
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    let prepared = parse(
        &core,
        &s,
        &txn,
        "INSERT INTO t (id, n) VALUES (1, nextval('q')) USING OPERATION_ID 'op-ext-q'",
    );
    tx_ok(&core, &mut s, &mut txn, "ALTER SEQUENCE q RESTART WITH 100");
    bind_execute(&core, &mut s, &mut txn, &prepared).expect("must be accepted");
    tx_ok(&core, &mut s, &mut txn, "COMMIT");
    let r = core
        .execute_sql(&ctx(), "SELECT n FROM t LIMIT 10")
        .expect("select");
    let cells: Vec<String> = r
        .rows
        .iter()
        .map(|row| format!("{:?}", row.cells))
        .collect();
    assert_eq!(cells.len(), 1, "{cells:?}");
    assert!(cells[0].contains("100"), "{cells:?}");
}

// intentional: docs/design/explicit-transaction.md
#[test]
fn statement_parsed_before_drop_schema_cascade_is_rejected() {
    let (core, _g) = new_core("sql3554-ext-drop-schema");
    auto_ok(
        &core,
        "CREATE SCHEMA app CREATE TABLE t1 (id BIGINT PRIMARY KEY)",
    );
    let mut s = session();
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    let prepared = parse(&core, &s, &txn, "SELECT id FROM app.t1");
    tx_ok(&core, &mut s, &mut txn, "DROP SCHEMA app CASCADE");
    // 再 Parse が消えた `app.t1` を解決できず `42P01`（PG17 も同じ SQLSTATE）。
    assert_eq!(
        bind_execute(&core, &mut s, &mut txn, &prepared).expect_err("must be rejected"),
        "42P01"
    );
}

// intentional: docs/design/explicit-transaction.md
#[test]
fn statement_on_a_surviving_table_after_drop_schema_cascade_is_rejected() {
    let (core, _g) = new_core("sql3554-ext-drop-schema-other");
    auto_ok(&core, "CREATE TABLE keep (id BIGINT PRIMARY KEY)");
    auto_ok(
        &core,
        "CREATE SCHEMA app CREATE TABLE t1 (id BIGINT PRIMARY KEY)",
    );
    let mut s = session();
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    let before = parse(&core, &s, &txn, "SELECT id FROM keep");
    tx_ok(&core, &mut s, &mut txn, "DROP SCHEMA app CASCADE");
    // `schema_changed` の門が、無関係な表を読む文も拒否する（`search_path` の解決が確定済みカタログを読むため。意図的な拒否）。
    assert_eq!(
        bind_execute(&core, &mut s, &mut txn, &before).expect_err("must be rejected"),
        "0A000"
    );
}

// intentional: docs/design/explicit-transaction.md
#[test]
fn statement_parsed_after_drop_schema_cascade_is_rejected() {
    let (core, _g) = new_core("sql3554-ext-drop-schema-after");
    auto_ok(&core, "CREATE TABLE keep (id BIGINT PRIMARY KEY)");
    auto_ok(
        &core,
        "CREATE SCHEMA app CREATE TABLE t1 (id BIGINT PRIMARY KEY)",
    );
    let mut s = session();
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    tx_ok(&core, &mut s, &mut txn, "DROP SCHEMA app CASCADE");
    let code =
        match core.parse_sql_prepared_with_declared_in_txn(&s, &txn, "SELECT id FROM keep", &[]) {
            Err(e) => e.wire_code(),
            Ok(p) => bind_execute(&core, &mut s, &mut txn, &Arc::new(p)).expect_err("rejected"),
        };
    assert_eq!(code, "0A000");
}
