//! 暗黙トランザクション（Issue #1175・WIRE-16・SQL-31・RECOVER-12）の結合テスト。
//! ポインタ: `docs/spec/04-behavior/wire-protocol.md` WIRE-16・
//! `docs/spec/05-tasks.md` TASK-219。
//!
//! `EngineCore::begin_implicit_transaction`（`wire-server` がメッセージ先頭で呼ぶ入口）と
//! `SessionTransaction::commit_implicit`／`fail`／`abort_implicit` の状態遷移を、
//! engine API だけで検証する（wire 層のオーケストレーションは
//! `wire-server/tests/wire16_implicit_transaction.rs`）。

use engine::catalog::{ColumnDef, ColumnType, TableSchema};
use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::mode::{SearchMode, SessionState};
use engine::sql::transaction::TransactionStatus;
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::temp_db;
use temp_db::{unique_db_path, CleanupGuard};

const TABLE: &str = "documents";

fn new_core() -> (EngineCore, std::path::PathBuf) {
    let path = unique_db_path("wire16-implicit-txn");
    let storage = Storage::open(&path).expect("open storage");
    storage
        .create_table(&TableSchema::new(
            TABLE,
            vec![ColumnDef::new("embedding", ColumnType::Vector(2), false)],
        ))
        .expect("create table");
    (
        EngineCore::from_storage(storage, Box::new(CpuScalarProvider)),
        path,
    )
}

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn insert_sql(id: u64, op_id: &str) -> String {
    format!(
        "INSERT INTO {TABLE} (id, embedding) VALUES ({id}, '[1.0, 0.0]') USING OPERATION_ID '{op_id}'"
    )
}

fn count_rows(engine: &EngineCore, caller: &PolicyContext) -> usize {
    let outcome = engine
        .execute_sql_in_session(
            caller,
            &mut SessionState::default(),
            &format!("SELECT id FROM {TABLE} ORDER BY embedding <=> '[1.0, 0.0]' LIMIT 100"),
        )
        .expect("select");
    match outcome {
        SqlOutcome::Query(result) => result.rows.len(),
        other => panic!("expected Query, got {other:?}"),
    }
}

#[test]
fn implicit_insert_insert_commit_makes_both_rows_visible() {
    let (engine, path) = new_core();
    let _cleanup = CleanupGuard(path);
    let caller = ctx("tenant-a");
    let mut session = SessionState::default();
    let mut txn = engine.new_session_transaction();

    engine
        .begin_implicit_transaction(&mut txn, &session)
        .expect("begin implicit");
    assert!(txn.is_implicit_active());
    assert_eq!(txn.status(), TransactionStatus::InTransaction);

    engine
        .execute_sql_in_txn(&caller, &mut session, &mut txn, &insert_sql(1, "op-1"))
        .expect("insert 1");
    engine
        .execute_sql_in_txn(&caller, &mut session, &mut txn, &insert_sql(2, "op-2"))
        .expect("insert 2");
    txn.commit_implicit(&mut session).expect("commit implicit");

    assert_eq!(txn.status(), TransactionStatus::Idle);
    assert!(!txn.is_implicit_active());
    assert_eq!(count_rows(&engine, &caller), 2);
}

#[test]
fn error_mid_message_rolls_back_rows_and_ledger() {
    let (engine, path) = new_core();
    let _cleanup = CleanupGuard(path);
    let caller = ctx("tenant-a");
    let mut session = SessionState::default();
    let mut txn = engine.new_session_transaction();

    engine
        .begin_implicit_transaction(&mut txn, &session)
        .expect("begin implicit");
    engine
        .execute_sql_in_txn(&caller, &mut session, &mut txn, &insert_sql(1, "op-1"))
        .expect("insert 1");
    // 対応外の文（トランザクション内の `DROP TABLE`。Issue #1272 で UPDATE RETURNING は受理）で失敗する。
    // 暗黙トランザクションは Failed を経由せず Idle へ戻る。
    engine
        .execute_sql_in_txn(
            &caller,
            &mut session,
            &mut txn,
            &format!("DROP TABLE {TABLE}"),
        )
        .expect_err("DROP TABLE is not supported inside a transaction");
    assert_eq!(txn.status(), TransactionStatus::Idle);
    assert!(!txn.is_implicit_active());
    assert_eq!(count_rows(&engine, &caller), 0);

    // 台帳もロールバックされているため、同じ operation_id で再実行できる。
    engine
        .execute_sql_in_session(&caller, &mut session, &insert_sql(1, "op-1"))
        .expect("the operation_id ledger entry must have been rolled back");
    assert_eq!(count_rows(&engine, &caller), 1);
}

#[test]
fn truncate_and_insert_are_atomic_inside_an_implicit_transaction() {
    let (engine, path) = new_core();
    let _cleanup = CleanupGuard(path);
    let caller = ctx("tenant-a");
    let mut session = SessionState::default();
    engine
        .execute_sql_in_session(&caller, &mut session, &insert_sql(1, "op-seed"))
        .expect("seed");

    // TRUNCATE + INSERT を commit する。
    let mut txn = engine.new_session_transaction();
    engine
        .begin_implicit_transaction(&mut txn, &session)
        .expect("begin implicit");
    engine
        .execute_sql_in_txn(
            &caller,
            &mut session,
            &mut txn,
            &format!("TRUNCATE TABLE {TABLE} USING OPERATION_ID 'op-t'"),
        )
        .expect("truncate");
    engine
        .execute_sql_in_txn(&caller, &mut session, &mut txn, &insert_sql(2, "op-2"))
        .expect("insert");
    txn.commit_implicit(&mut session).expect("commit");
    assert_eq!(count_rows(&engine, &caller), 1);

    // TRUNCATE の後で失敗すれば TRUNCATE も残らない。
    engine
        .begin_implicit_transaction(&mut txn, &session)
        .expect("begin implicit");
    engine
        .execute_sql_in_txn(
            &caller,
            &mut session,
            &mut txn,
            &format!("TRUNCATE TABLE {TABLE} USING OPERATION_ID 'op-t2'"),
        )
        .expect("truncate");
    engine
        .execute_sql_in_txn(&caller, &mut session, &mut txn, "SELECT nonsense FROM")
        .expect_err("syntax error");
    assert_eq!(txn.status(), TransactionStatus::Idle);
    assert_eq!(count_rows(&engine, &caller), 1);
}

#[test]
fn reusing_operation_id_inside_an_implicit_transaction_is_25000_and_returns_to_idle() {
    let (engine, path) = new_core();
    let _cleanup = CleanupGuard(path);
    let caller = ctx("tenant-a");
    let mut session = SessionState::default();
    let mut txn = engine.new_session_transaction();

    engine
        .begin_implicit_transaction(&mut txn, &session)
        .expect("begin implicit");
    engine
        .execute_sql_in_txn(&caller, &mut session, &mut txn, &insert_sql(1, "op-dup"))
        .expect("insert 1");
    let err = engine
        .execute_sql_in_txn(&caller, &mut session, &mut txn, &insert_sql(2, "op-dup"))
        .expect_err("reused operation_id");
    assert_eq!(err.wire_code(), "25000");
    assert_eq!(txn.status(), TransactionStatus::Idle);
    assert_eq!(count_rows(&engine, &caller), 0);
}

#[test]
fn begin_implicit_is_rejected_unless_idle_and_does_not_disturb_the_existing_state() {
    let (engine, path) = new_core();
    let _cleanup = CleanupGuard(path);
    let caller = ctx("tenant-a");
    let mut session = SessionState::default();
    let mut txn = engine.new_session_transaction();

    // 明示トランザクション中は拒否（XX000）され、明示トランザクションは壊れない。
    engine
        .execute_sql_in_txn(&caller, &mut session, &mut txn, "BEGIN")
        .expect("begin");
    let err = engine
        .begin_implicit_transaction(&mut txn, &session)
        .expect_err("begin_implicit from Active");
    assert_eq!(err.wire_code(), "XX000");
    assert_eq!(txn.status(), TransactionStatus::InTransaction);
    assert!(!txn.is_implicit_active());
    // 暗黙用の後始末は明示トランザクションに触れない。
    txn.abort_implicit();
    assert_eq!(txn.status(), TransactionStatus::InTransaction);
    engine
        .execute_sql_in_txn(&caller, &mut session, &mut txn, "ROLLBACK")
        .expect("rollback");

    // Failed からも拒否される。
    engine
        .execute_sql_in_txn(&caller, &mut session, &mut txn, "BEGIN")
        .expect("begin");
    engine
        .execute_sql_in_txn(&caller, &mut session, &mut txn, "SELECT nonsense FROM")
        .expect_err("syntax error fails the explicit txn");
    assert_eq!(txn.status(), TransactionStatus::Failed);
    let err = engine
        .begin_implicit_transaction(&mut txn, &session)
        .expect_err("begin_implicit from Failed");
    assert_eq!(err.wire_code(), "XX000");
    assert_eq!(txn.status(), TransactionStatus::Failed);
}

#[test]
fn commit_implicit_outside_an_implicit_transaction_is_an_internal_error() {
    let (engine, path) = new_core();
    let _cleanup = CleanupGuard(path);
    let caller = ctx("tenant-a");
    let mut session = SessionState::default();
    let mut txn = engine.new_session_transaction();

    assert_eq!(
        txn.commit_implicit(&mut session)
            .expect_err("idle")
            .wire_code(),
        "XX000"
    );
    engine
        .execute_sql_in_txn(&caller, &mut session, &mut txn, "BEGIN")
        .expect("begin");
    engine
        .execute_sql_in_txn(&caller, &mut session, &mut txn, &insert_sql(1, "op-1"))
        .expect("insert");
    assert_eq!(
        txn.commit_implicit(&mut session)
            .expect_err("explicit")
            .wire_code(),
        "XX000"
    );
    // 明示トランザクションは維持されたまま、通常の COMMIT で確定できる。
    assert_eq!(txn.status(), TransactionStatus::InTransaction);
    engine
        .execute_sql_in_txn(&caller, &mut session, &mut txn, "COMMIT")
        .expect("commit");
    assert_eq!(count_rows(&engine, &caller), 1);
}

#[test]
fn explicit_begin_on_an_implicit_transaction_aborts_it_defensively() {
    let (engine, path) = new_core();
    let _cleanup = CleanupGuard(path);
    let caller = ctx("tenant-a");
    let mut session = SessionState::default();
    let mut txn = engine.new_session_transaction();

    engine
        .begin_implicit_transaction(&mut txn, &session)
        .expect("begin implicit");
    engine
        .execute_sql_in_txn(&caller, &mut session, &mut txn, &insert_sql(1, "op-1"))
        .expect("insert");
    let err = engine
        .execute_sql_in_txn(&caller, &mut session, &mut txn, "COMMIT")
        .expect_err("explicit COMMIT inside an implicit transaction");
    assert_eq!(err.wire_code(), "XX000");
    assert_eq!(txn.status(), TransactionStatus::Idle);
    assert_eq!(count_rows(&engine, &caller), 0);
}

#[test]
fn abort_implicit_returns_to_idle_and_releases_the_writer() {
    let (engine, path) = new_core();
    let _cleanup = CleanupGuard(path);
    let caller = ctx("tenant-a");
    let mut session = SessionState::default();
    let mut txn = engine.new_session_transaction();

    engine
        .begin_implicit_transaction(&mut txn, &session)
        .expect("begin implicit");
    engine
        .execute_sql_in_txn(&caller, &mut session, &mut txn, &insert_sql(1, "op-1"))
        .expect("insert");
    txn.abort_implicit();
    assert_eq!(txn.status(), TransactionStatus::Idle);
    // 冪等。
    txn.abort_implicit();
    // ライタが解放されているため、続けて autocommit の書き込みができる。
    engine
        .execute_sql_in_session(&caller, &mut session, &insert_sql(1, "op-1"))
        .expect("writer released and ledger rolled back");
    assert_eq!(count_rows(&engine, &caller), 1);
}

#[test]
fn commit_implicit_after_a_session_change_keeps_the_new_session_state() {
    let (engine, path) = new_core();
    let _cleanup = CleanupGuard(path);
    let caller = ctx("tenant-a");
    let mut session = SessionState::default();
    let mut txn = engine.new_session_transaction();

    engine
        .begin_implicit_transaction(&mut txn, &session)
        .expect("begin implicit");
    engine
        .execute_sql_in_txn(
            &caller,
            &mut session,
            &mut txn,
            "SET search_mode = 'recall'",
        )
        .expect("set");
    engine
        .execute_sql_in_txn(&caller, &mut session, &mut txn, &insert_sql(1, "op-1"))
        .expect("insert");
    txn.commit_implicit(&mut session).expect("commit");
    assert_eq!(session.search_mode(), Some(SearchMode::Recall));
}

/// 暗黙 Tx は開始では writer を取らず、最初の書き込みから保持する（Issue #4675。SQL-31・WIRE-16）。
/// 同一スレッドの再入検出により、保持中の別セッションの autocommit 書き込みは待たず即座に `55P03` になる。
#[test]
fn implicit_txn_takes_the_writer_at_the_first_write() {
    let (engine, path) = new_core();
    let _cleanup = CleanupGuard(path);
    let caller = ctx("tenant-a");
    let other = ctx("tenant-b");
    let mut session = SessionState::default();
    let mut txn = engine.new_session_transaction();
    engine
        .begin_implicit_transaction(&mut txn, &session)
        .expect("begin implicit");
    engine
        .execute_sql_in_session(&other, &mut SessionState::default(), &insert_sql(1, "o-1"))
        .expect("no writer before the first write");
    engine
        .execute_sql_in_txn(&caller, &mut session, &mut txn, &insert_sql(1, "imp-1"))
        .expect("first write");
    let err = engine
        .execute_sql_in_session(&other, &mut SessionState::default(), &insert_sql(2, "o-2"))
        .expect_err("writer is held");
    assert_eq!(err.wire_code(), "55P03");

    txn.abort_implicit();
    engine
        .execute_sql_in_session(&other, &mut SessionState::default(), &insert_sql(2, "o-2"))
        .expect("writer released after abort");
    assert_eq!(count_rows(&engine, &other), 2);
}

/// 最初の書き込みより前の読み取りは writer を持たず、取った後は読み取りを跨いで commit まで保持する。明示 Tx も
/// 読み取りの間は writer を持たない（Issue #4675）。
#[test]
fn implicit_txn_keeps_the_writer_after_the_first_write_across_reads() {
    let (engine, path) = new_core();
    let _cleanup = CleanupGuard(path);
    let caller = ctx("tenant-a");
    let other = ctx("tenant-b");
    let mut session = SessionState::default();
    let select = format!("SELECT id FROM {TABLE} ORDER BY embedding <=> '[1.0, 0.0]' LIMIT 10");

    let mut txn = engine.new_session_transaction();
    engine
        .begin_implicit_transaction(&mut txn, &session)
        .expect("begin implicit");
    engine
        .execute_sql_in_txn(&caller, &mut session, &mut txn, &select)
        .expect("leading read");
    engine
        .execute_sql_in_session(&other, &mut SessionState::default(), &insert_sql(9, "o-1"))
        .expect("no writer during the leading read");
    engine
        .execute_sql_in_txn(&caller, &mut session, &mut txn, &insert_sql(1, "imp-1"))
        .expect("insert");
    engine
        .execute_sql_in_txn(&caller, &mut session, &mut txn, &select)
        .expect("later read");
    let err = engine
        .execute_sql_in_session(&other, &mut SessionState::default(), &insert_sql(10, "o-2"))
        .expect_err("writer still held after the read");
    assert_eq!(err.wire_code(), "55P03");
    txn.commit_implicit(&mut session).expect("commit implicit");
    engine
        .execute_sql_in_session(&other, &mut SessionState::default(), &insert_sql(10, "o-2"))
        .expect("writer released after commit");

    // 対照: 明示 Tx は読み取りの間 writer を持たない。
    let mut explicit = engine.new_session_transaction();
    engine
        .execute_sql_in_txn(&caller, &mut session, &mut explicit, "BEGIN")
        .expect("begin");
    engine
        .execute_sql_in_txn(&caller, &mut session, &mut explicit, &select)
        .expect("read");
    engine
        .execute_sql_in_session(&other, &mut SessionState::default(), &insert_sql(11, "o-3"))
        .expect("explicit txn does not hold the writer during reads");
    engine
        .execute_sql_in_txn(&caller, &mut session, &mut explicit, "ROLLBACK")
        .expect("rollback");
}

/// 別セッションが writer を握っている間は、暗黙 Tx の最初の書き込みが `55P03` で失敗し、`Idle` へ戻って何も
/// 残さない。明示の `BEGIN` は writer を待たず成功する（Issue #4675）。
#[test]
fn the_first_write_of_an_implicit_txn_is_55p03_while_another_session_holds_the_writer() {
    let (engine, path) = new_core();
    let _cleanup = CleanupGuard(path);
    let caller = ctx("tenant-a");
    let mut holder_session = SessionState::default();
    let mut holder = engine.new_session_transaction();
    engine
        .execute_sql_in_txn(&caller, &mut holder_session, &mut holder, "BEGIN")
        .expect("holder begin");
    engine
        .execute_sql_in_txn(
            &caller,
            &mut holder_session,
            &mut holder,
            &insert_sql(1, "holder-1"),
        )
        .expect("holder first write takes the writer");

    let session = SessionState::default();
    let mut waiter = engine.new_session_transaction();
    let mut waiter_session = SessionState::default();
    engine
        .begin_implicit_transaction(&mut waiter, &session)
        .expect("begin does not wait");
    let err = engine
        .execute_sql_in_txn(
            &caller,
            &mut waiter_session,
            &mut waiter,
            &insert_sql(2, "waiter-1"),
        )
        .expect_err("writer is held by another session");
    assert_eq!(err.wire_code(), "55P03");
    assert_eq!(waiter.status(), TransactionStatus::Idle);
    assert!(!waiter.is_implicit_active());

    // 対照: 明示の BEGIN は writer を待たない。
    let mut explicit_session = SessionState::default();
    engine
        .execute_sql_in_txn(&caller, &mut explicit_session, &mut waiter, "BEGIN")
        .expect("explicit BEGIN does not wait");
    engine
        .execute_sql_in_txn(&caller, &mut explicit_session, &mut waiter, "ROLLBACK")
        .expect("rollback");

    engine
        .execute_sql_in_txn(&caller, &mut holder_session, &mut holder, "ROLLBACK")
        .expect("holder rollback");
    engine
        .begin_implicit_transaction(&mut waiter, &session)
        .expect("begin implicit after release");
    let mut session = session;
    waiter.commit_implicit(&mut session).expect("commit");
}
