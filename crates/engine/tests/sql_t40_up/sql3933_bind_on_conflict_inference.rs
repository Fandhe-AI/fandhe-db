//! 拡張クエリの Bind の段の `ON CONFLICT (列)` 索引推論（SQL-49・WIRE-16 のポインタ、Issue #3933。設計記録:
//! `docs/design/sql-upsert.md`）の結合テスト。`check_conflict_inference_at_bind` を、読み取り源の 4 状態
//! （autocommit・writer を取る前の Tx・writer を持つ Tx・DDL 済みの Tx）と対象外の形で直接呼ぶ。

use engine::core::{EngineCore, ParsedSql};
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::mode::SessionState;
use engine::sql::transaction::SessionTransaction;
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

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn ddl_session() -> SessionState {
    let mut session = SessionState::default();
    session.allow_ddl();
    session
}

fn auto_ok(core: &EngineCore, tenant: &str, sql: &str) {
    let mut s = ddl_session();
    core.execute_sql_in_session(&ctx(tenant), &mut s, sql)
        .unwrap_or_else(|e| panic!("{sql}: {}", e.wire_code()));
}

fn tx_ok<'a>(
    core: &'a EngineCore,
    s: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) {
    core.execute_sql_in_txn(&ctx("alice"), s, txn, sql)
        .unwrap_or_else(|e| panic!("{sql}: {}", e.wire_code()));
}

fn seeded(label: &str) -> (EngineCore, CleanupGuard) {
    let (core, g) = new_core(label);
    auto_ok(
        &core,
        "alice",
        "CREATE TABLE t (id BIGINT PRIMARY KEY, body TEXT, grp BIGINT)",
    );
    auto_ok(&core, "alice", "CREATE UNIQUE INDEX t_body_u ON t (body)");
    (core, g)
}

const UPS: &str = "INSERT INTO t (id, body, grp) VALUES (2, 'x', 9) ON CONFLICT (body) DO NOTHING";

fn check(
    core: &EngineCore,
    s: &SessionState,
    txn: &SessionTransaction<'_>,
    sql: &str,
) -> Result<(), &'static str> {
    let parsed: ParsedSql = core.parse_sql(sql).expect("parse");
    core.check_conflict_inference_at_bind(s, txn, &parsed)
        .map_err(|e| e.wire_code())
}

#[test]
fn autocommit_reads_the_latest_committed_catalog() {
    let (core, _g) = seeded("sql3933-auto");
    let (s, txn) = (ddl_session(), core.new_session_transaction());
    assert_eq!(check(&core, &s, &txn, UPS), Ok(()));
    auto_ok(&core, "alice", "DROP INDEX t_body_u");
    assert_eq!(check(&core, &s, &txn, UPS), Err("42P10"));
}

/// writer を取る前の Tx は BEGIN の後に別セッションが作った索引も推論に使う（PG17 は計画で最新を読む）。
#[test]
fn tx_without_writer_sees_an_index_created_after_begin() {
    let (core, _g) = new_core("sql3933-nowriter");
    auto_ok(
        &core,
        "alice",
        "CREATE TABLE t (id BIGINT PRIMARY KEY, body TEXT, grp BIGINT)",
    );
    let (mut s, mut txn) = (ddl_session(), core.new_session_transaction());
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    assert_eq!(check(&core, &s, &txn, UPS), Err("42P10"));
    auto_ok(&core, "alice", "CREATE UNIQUE INDEX t_body_u ON t (body)");
    assert_eq!(check(&core, &s, &txn, UPS), Ok(()));
}

#[test]
fn tx_with_writer_and_ddl_read_the_write_txn() {
    let (core, _g) = seeded("sql3933-writer");
    let (mut s, mut txn) = (ddl_session(), core.new_session_transaction());
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    tx_ok(
        &core,
        &mut s,
        &mut txn,
        "INSERT INTO t (id, body, grp) VALUES (1, 'a', 1)",
    );
    assert_eq!(check(&core, &s, &txn, UPS), Ok(()));
    tx_ok(&core, &mut s, &mut txn, "DROP INDEX t_body_u");
    assert_eq!(check(&core, &s, &txn, UPS), Err("42P10"));
    tx_ok(
        &core,
        &mut s,
        &mut txn,
        "CREATE UNIQUE INDEX t_body_v ON t (body)",
    );
    assert_eq!(check(&core, &s, &txn, UPS), Ok(()));
}

#[test]
fn out_of_scope_forms_return_ok() {
    let (core, _g) = seeded("sql3933-forms");
    auto_ok(&core, "alice", "DROP INDEX t_body_u");
    let (s, txn) = (ddl_session(), core.new_session_transaction());
    for sql in [
        "INSERT INTO t (id, body, grp) VALUES (2, 'x', 9) ON CONFLICT DO NOTHING",
        "INSERT INTO t (id, body, grp) VALUES (2, 'x', 9) ON CONFLICT ON CONSTRAINT t_pkey DO NOTHING",
        "INSERT INTO t (id, body, grp) VALUES (2, 'x', 9)",
        "SELECT id FROM t",
    ] {
        assert_eq!(check(&core, &s, &txn, sql), Ok(()), "{sql}");
    }
}

/// 文言に表名・列名・索引名を含まない（固定文言）。
#[test]
fn error_text_does_not_leak_names() {
    let (core, _g) = seeded("sql3933-text");
    auto_ok(&core, "alice", "DROP INDEX t_body_u");
    let (s, txn) = (ddl_session(), core.new_session_transaction());
    let parsed = core.parse_sql(UPS).expect("parse");
    let e = core
        .check_conflict_inference_at_bind(&s, &txn, &parsed)
        .expect_err("42P10");
    let text = format!("{e}");
    assert!(
        !text.contains("body") && !text.contains("t_body_u"),
        "{text}"
    );
}
