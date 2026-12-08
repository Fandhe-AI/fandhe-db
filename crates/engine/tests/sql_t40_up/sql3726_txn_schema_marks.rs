//! 明示トランザクションの SCHEMA の DDL の印（`TxnDdlState` の `schema_added`・`schema_reshaped`。
//! SQL-80 のポインタ、Issue #3726。設計記録: `docs/design/explicit-transaction.md` の「#3726 の実装記録」）の
//! 結合テスト。
//!
//! 印を 2 つに分けるリファクタで、受理・拒否の範囲が変わらないことと、`ROLLBACK TO` の後も印を戻さない
//! 安全側の扱いが両方の印で保たれることを、`EngineCore::execute_sql_in_txn` の外から観測して固定する。
//! 印は内部状態なので、「SCHEMA の DDL を積んだ後の `0A000`」が `ROLLBACK TO` の後も残ることで観測する。
//! 注意: DDL より前の savepoint へ戻すと `started` が偽に戻り、直後の文は拒否の門を通らない。
//! そのため印は「先に別の DDL を積んでから savepoint を置く」「戻した後に DDL を積み直す」形で見る。

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::mode::SessionState;
use engine::sql::transaction::{SessionTransaction, TransactionStatus};
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::temp_db;
use temp_db::{unique_db_path, CleanupGuard};

const CREATE_P: &str = "CREATE TABLE p (id BIGINT PRIMARY KEY, body TEXT)";
const INSERT_P: &str = "INSERT INTO p (id, body) VALUES (1, 'x')";

fn new_core(label: &str) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(label);
    let storage = Storage::open(&path).expect("open storage");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    // 削除・改名側の形が使う SCHEMA を自動コミットで用意する。
    auto_ok(&core, "CREATE SCHEMA s0");
    (core, CleanupGuard(path))
}

fn ctx() -> PolicyContext {
    PolicyContext::with_visibilities("alice", [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn ddl_session() -> SessionState {
    let mut session = SessionState::default();
    session.allow_ddl();
    session
}

fn auto_ok(core: &EngineCore, sql: &str) {
    core.execute_sql_in_session(&ctx(), &mut ddl_session(), sql)
        .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
}

fn auto_code(core: &EngineCore, sql: &str) -> &'static str {
    core.execute_sql_in_session(&ctx(), &mut ddl_session(), sql)
        .expect_err(sql)
        .wire_code()
}

fn tx<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> Result<SqlOutcome, SqlSurfaceError> {
    core.execute_sql_in_txn(&ctx(), session, txn, sql)
}

fn tx_ok<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) {
    tx(core, session, txn, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
}

/// 固定文言の `0A000`（SCHEMA の DDL の後の拒否）であることを確かめ、Tx が `Failed` になることも確かめる。
fn assert_schema_gate<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) {
    let err = tx(core, session, txn, sql).expect_err(sql);
    assert_eq!(err.wire_code(), "0A000", "{sql}");
    assert!(err.to_string().contains("after SCHEMA DDL"), "{sql}: {err}");
    assert_eq!(txn.status(), TransactionStatus::Failed, "{sql}");
}

/// 空の SCHEMA を足しただけの Tx は Issue #3748 で INSERT・SELECT を受理する。印が残ることは、まだ閉じている
/// 形（SCHEMA 以外の DDL。意図的な拒否）の拒否で観測する。
const STILL_CLOSED_DDL: &str = "CREATE SEQUENCE q3726";

/// 印を観測する。`added` の形は受理側（`accepted`）を確かめた後、閉じたままの DDL を拒否する。削除・改名側の形は
/// `accepted` 自体が拒否される。
fn observe<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    schema_ddl: &str,
    accepted: &str,
) {
    if ADDED_FORMS.contains(&schema_ddl) {
        tx_ok(core, session, txn, accepted);
        assert_schema_gate(core, session, txn, STILL_CLOSED_DDL);
    } else {
        assert_schema_gate(core, session, txn, accepted);
    }
}

/// 追加のみの形（要素なしの `CREATE SCHEMA`）。
const ADDED_FORMS: &[&str] = &["CREATE SCHEMA s3726"];
/// 削除・改名側の形。要素つき作成は DDL の前でしか受理されないので `RESHAPED_WITH_ELEMENTS` で別に見る。
const RESHAPED_FORMS: &[&str] = &["DROP SCHEMA s0", "ALTER SCHEMA s0 RENAME TO s1"];
const RESHAPED_WITH_ELEMENTS: &str = "CREATE SCHEMA s3726 CREATE TABLE t (id BIGINT PRIMARY KEY)";

/// パターン A: 先に DDL を積んでから savepoint を置き、SCHEMA の DDL を積んで `ROLLBACK TO` した後。
fn pattern_a(schema_ddl: &str) {
    let (core, _g) = new_core("sql3726-a");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut session, &mut txn, "BEGIN");
    tx_ok(&core, &mut session, &mut txn, CREATE_P);
    tx_ok(&core, &mut session, &mut txn, "SAVEPOINT a");
    tx_ok(&core, &mut session, &mut txn, schema_ddl);
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO a");
    observe(&core, &mut session, &mut txn, schema_ddl, INSERT_P);
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    // 取り消した SCHEMA の DDL は確定しない。
    assert_eq!(auto_code(&core, "DROP SCHEMA s3726"), "3F000");
}

/// パターン B: DDL より前の savepoint へ戻した後、DDL を積み直す。
fn pattern_b(schema_ddl: &str) {
    let (core, _g) = new_core("sql3726-b");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut session, &mut txn, "BEGIN");
    tx_ok(&core, &mut session, &mut txn, "SAVEPOINT a");
    tx_ok(&core, &mut session, &mut txn, schema_ddl);
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO a");
    tx_ok(&core, &mut session, &mut txn, CREATE_P);
    observe(&core, &mut session, &mut txn, schema_ddl, INSERT_P);
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
}

/// パターン C: SCHEMA の DDL の後に savepoint を置いて戻る。
fn pattern_c(schema_ddl: &str) {
    let (core, _g) = new_core("sql3726-c");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut session, &mut txn, "BEGIN");
    tx_ok(&core, &mut session, &mut txn, schema_ddl);
    tx_ok(&core, &mut session, &mut txn, "SAVEPOINT b");
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO b");
    observe(&core, &mut session, &mut txn, schema_ddl, "SELECT 1");
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
}

// intentional: docs/design/explicit-transaction.md
#[test]
fn added_only_mark_survives_rollback_to() {
    for sql in ADDED_FORMS {
        pattern_a(sql);
        pattern_b(sql);
        pattern_c(sql);
    }
}

// intentional: docs/design/explicit-transaction.md
// 空の DROP が tracked、RENAME が intentional。
#[test]
fn reshaped_mark_survives_rollback_to() {
    for sql in RESHAPED_FORMS {
        pattern_a(sql);
        pattern_b(sql);
        pattern_c(sql);
    }
}

// intentional: docs/design/explicit-transaction.md
#[test]
fn schema_with_elements_mark_survives_rollback_to() {
    pattern_b(RESHAPED_WITH_ELEMENTS);
    pattern_c(RESHAPED_WITH_ELEMENTS);
}

/// 対照: SCHEMA の DDL を挟まない同じ手順では `INSERT` が受理される（上の拒否が印によると切り分ける）。
#[test]
fn without_a_schema_ddl_the_same_steps_are_accepted() {
    let (core, _g) = new_core("sql3726-control");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut session, &mut txn, "BEGIN");
    tx_ok(&core, &mut session, &mut txn, CREATE_P);
    tx_ok(&core, &mut session, &mut txn, "SAVEPOINT a");
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO a");
    tx_ok(&core, &mut session, &mut txn, INSERT_P);
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
}

/// 印は Tx をまたがない（ROLLBACK の後の新しい Tx では拒否されない）。
#[test]
fn marks_do_not_cross_transactions() {
    let (core, _g) = new_core("sql3726-fresh");
    let mut session = ddl_session();
    for sql in ADDED_FORMS.iter().chain(RESHAPED_FORMS) {
        let mut txn = core.new_session_transaction();
        tx_ok(&core, &mut session, &mut txn, "BEGIN");
        tx_ok(&core, &mut session, &mut txn, sql);
        tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
        let mut txn = core.new_session_transaction();
        tx_ok(&core, &mut session, &mut txn, "BEGIN");
        tx_ok(&core, &mut session, &mut txn, CREATE_P);
        tx_ok(&core, &mut session, &mut txn, INSERT_P);
        tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    }
}
