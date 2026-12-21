//! 明示トランザクション内の `CREATE OR REPLACE VIEW`・`ALTER SEQUENCE ... RESTART`・要素つき
//! `CREATE SCHEMA`・`DROP SCHEMA ... CASCADE`（Issue #3554。SQL-80・SQL-31・TABLE-24・TABLE-27・TABLE-41・
//! TABLE-42 のポインタ。設計記録: `docs/design/explicit-transaction.md`「#3554 の実装記録」）の結合テスト。
//!
//! `EngineCore::execute_sql_in_txn`（明示 Tx の production 入口）で、4 つの形が共有 write txn 上で autocommit と同じ
//! 本体（`*_in_txn`）を通り、COMMIT で確定・ROLLBACK・`ROLLBACK TO` で痕跡なし（SEQUENCE は採番状態が非
//! transactional）になることを固定する。SCHEMA・関数・guarded・removed の DDL の後の要素つき `CREATE SCHEMA`
//! （受理は `sql3825_*`）、DDL を積んだ後の `CREATE OR REPLACE VIEW` の一部、matview を含む SCHEMA の `CASCADE`、を fail-closed のまま残す（受け皿は
//! #3533・#3555）。3 テナント（alice・bob・carol）で、他テナントのビュー・SEQUENCE・SCHEMA・行に影響せず、
//! エラーにも現れないことも固定する。

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::exec::Cell;
use engine::sql::mode::SessionState;
use engine::sql::transaction::{SessionTransaction, TransactionStatus};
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

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn ddl_session() -> SessionState {
    let mut session = SessionState::default();
    session.allow_ddl();
    session
}

fn tx<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> Result<SqlOutcome, SqlSurfaceError> {
    core.execute_sql_in_txn(&ctx("alice"), session, txn, sql)
}

fn tx_ok<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) {
    tx(core, session, txn, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
}

fn tx_code<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> &'static str {
    tx(core, session, txn, sql).expect_err(sql).wire_code()
}

fn begin<'a>(core: &'a EngineCore, session: &mut SessionState, txn: &mut SessionTransaction<'a>) {
    tx_ok(core, session, txn, "BEGIN");
}

fn commit<'a>(core: &'a EngineCore, session: &mut SessionState, txn: &mut SessionTransaction<'a>) {
    assert_eq!(
        tx(core, session, txn, "COMMIT").expect("commit"),
        SqlOutcome::Commit
    );
}

fn rollback<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
) {
    tx_ok(core, session, txn, "ROLLBACK");
}

/// autocommit の文（別セッション相当）。
fn auto(core: &EngineCore, tenant: &str, sql: &str) -> Result<SqlOutcome, SqlSurfaceError> {
    core.execute_sql_in_session(&ctx(tenant), &mut ddl_session(), sql)
}

fn auto_ok(core: &EngineCore, tenant: &str, sql: &str) {
    auto(core, tenant, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
}

fn auto_code(core: &EngineCore, tenant: &str, sql: &str) -> &'static str {
    auto(core, tenant, sql).expect_err(sql).wire_code()
}

fn cell_i64(cell: &Cell) -> i64 {
    match cell {
        Cell::SignedInteger(v) => *v,
        Cell::Integer(v) => *v as i64,
        other => panic!("integer cell expected: {other:?}"),
    }
}

/// 先頭列を整数として昇順に返す（SELECT の結果の確認用）。
fn ints(core: &EngineCore, tenant: &str, sql: &str) -> Vec<i64> {
    let r = core
        .execute_sql(&ctx(tenant), sql)
        .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    let mut v: Vec<i64> = r.rows.iter().map(|row| cell_i64(&row.cells[0])).collect();
    v.sort();
    v
}

const CREATE_T: &str = "CREATE TABLE t (id BIGINT PRIMARY KEY, n BIGINT)";

fn insert_next(id: u64, seq: &str) -> String {
    format!(
        "INSERT INTO t (id, n) VALUES ({id}, nextval('{seq}')) USING OPERATION_ID 'op-{id}-{seq}'"
    )
}

/// `n` の列（id 昇順）。
fn column_n(core: &EngineCore) -> Vec<i64> {
    let r = core
        .execute_sql(&ctx("alice"), "SELECT id, n FROM t LIMIT 1000")
        .expect("select");
    let mut rows: Vec<(i64, i64)> = r
        .rows
        .iter()
        .map(|row| (cell_i64(&row.cells[0]), cell_i64(&row.cells[1])))
        .collect();
    rows.sort();
    rows.into_iter().map(|(_, n)| n).collect()
}

// ---------------------------------------------------------------------------
// CREATE OR REPLACE VIEW
// ---------------------------------------------------------------------------

#[test]
fn replace_view_appending_a_column_commits_and_rollback_keeps_the_old_definition() {
    let (core, _g) = new_core("sql3554-view-append");
    let mut session = ddl_session();
    auto_ok(&core, "alice", CREATE_T);
    auto_ok(&core, "alice", "CREATE VIEW v AS SELECT id FROM t");

    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE OR REPLACE VIEW v AS SELECT id, n FROM t",
    );
    // COMMIT 前の新定義は別セッションから見えない。
    assert!(auto(&core, "bob", "SELECT n FROM v").is_err());
    rollback(&core, &mut session, &mut txn);
    assert!(auto(&core, "alice", "SELECT n FROM v").is_err());
    auto_ok(&core, "alice", "SELECT id FROM v");

    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE OR REPLACE VIEW v AS SELECT id, n FROM t;",
    );
    commit(&core, &mut session, &mut txn);
    auto_ok(&core, "alice", "SELECT n FROM v");
}

#[test]
fn replace_view_after_savepoint_rollback_keeps_the_old_definition() {
    let (core, _g) = new_core("sql3554-view-savepoint");
    let mut session = ddl_session();
    auto_ok(&core, "alice", CREATE_T);
    auto_ok(&core, "alice", "CREATE VIEW v AS SELECT id FROM t");

    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "SAVEPOINT p");
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE OR REPLACE VIEW v AS SELECT id, n FROM t",
    );
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO p");
    commit(&core, &mut session, &mut txn);
    assert!(auto(&core, "alice", "SELECT n FROM v").is_err());
}

#[test]
fn replace_view_incompatible_changes_are_42p16_and_leave_the_old_definition() {
    let (core, _g) = new_core("sql3554-view-incompatible");
    let mut session = ddl_session();
    auto_ok(&core, "alice", CREATE_T);
    auto_ok(&core, "alice", "CREATE VIEW v AS SELECT id, n FROM t");
    for sql in [
        // 列の削除・改名・順序の入れ替え。
        "CREATE OR REPLACE VIEW v AS SELECT id FROM t",
        "CREATE OR REPLACE VIEW v (id, m) AS SELECT id, n FROM t",
        "CREATE OR REPLACE VIEW v AS SELECT n, id FROM t",
    ] {
        let mut txn = core.new_session_transaction();
        begin(&core, &mut session, &mut txn);
        assert_eq!(
            tx_code(&core, &mut session, &mut txn, sql),
            "42P16",
            "{sql}"
        );
        assert_eq!(txn.status(), TransactionStatus::Failed);
        assert_eq!(
            tx_code(&core, &mut session, &mut txn, "SELECT 1"),
            "25P02",
            "{sql}"
        );
        rollback(&core, &mut session, &mut txn);
        auto_ok(&core, "alice", "SELECT n FROM v");
    }
}

#[test]
fn replace_view_self_reference_is_42p17() {
    let (core, _g) = new_core("sql3554-view-cycle");
    let mut session = ddl_session();
    auto_ok(&core, "alice", CREATE_T);
    auto_ok(&core, "alice", "CREATE VIEW v AS SELECT id, n FROM t");
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    assert_eq!(
        tx_code(
            &core,
            &mut session,
            &mut txn,
            "CREATE OR REPLACE VIEW v AS SELECT id, n FROM v"
        ),
        "42P17"
    );
    rollback(&core, &mut session, &mut txn);
}

#[test]
fn replace_view_without_an_old_definition_creates_it() {
    let (core, _g) = new_core("sql3554-view-create");
    let mut session = ddl_session();
    auto_ok(&core, "alice", CREATE_T);
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE OR REPLACE VIEW w AS SELECT id, n FROM t",
    );
    rollback(&core, &mut session, &mut txn);
    assert_eq!(auto_code(&core, "alice", "SELECT id FROM w"), "42P01");

    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE OR REPLACE VIEW w AS SELECT id, n FROM t",
    );
    commit(&core, &mut session, &mut txn);
    auto_ok(&core, "alice", "SELECT id FROM w");
}

// DDL を積んだ後の OR REPLACE は write txn 上の事前検査で受理する（Issue #3819）。
#[test]
fn replace_view_after_ddl_is_accepted() {
    let (core, _g) = new_core("sql3554-view-after-ddl");
    let mut session = ddl_session();
    auto_ok(&core, "alice", CREATE_T);
    auto_ok(&core, "alice", "CREATE VIEW v AS SELECT id FROM t");
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "CREATE SEQUENCE zz");
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE OR REPLACE VIEW v AS SELECT id, n FROM t",
    );
    rollback(&core, &mut session, &mut txn);
    assert_eq!(auto_code(&core, "alice", "DROP SEQUENCE zz"), "42P01");
    assert!(auto(&core, "alice", "SELECT n FROM v").is_err());

    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "CREATE SEQUENCE zz");
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE OR REPLACE VIEW v AS SELECT id, n FROM t",
    );
    commit(&core, &mut session, &mut txn);
    auto_ok(&core, "alice", "SELECT n FROM v");
}

#[test]
fn replace_view_with_a_dependent_view_revalidates_in_the_same_txn() {
    let (core, _g) = new_core("sql3554-view-dependent");
    let mut session = ddl_session();
    auto_ok(&core, "alice", CREATE_T);
    auto_ok(&core, "alice", "CREATE VIEW v AS SELECT id FROM t");
    auto_ok(&core, "alice", "CREATE VIEW v2 AS SELECT id FROM v");
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    // 依存ビュー（`SELECT id FROM v`）は列の追加の影響を受けない。
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE OR REPLACE VIEW v AS SELECT id, n FROM t",
    );
    commit(&core, &mut session, &mut txn);
    auto_ok(&core, "alice", "SELECT id FROM v2");
    auto_ok(&core, "alice", "SELECT n FROM v");
}

// ---------------------------------------------------------------------------
// ALTER SEQUENCE ... RESTART
// ---------------------------------------------------------------------------

fn seq_core(label: &str) -> (EngineCore, CleanupGuard) {
    let (core, g) = new_core(label);
    auto_ok(&core, "alice", CREATE_T);
    auto_ok(&core, "alice", "CREATE SEQUENCE s");
    for i in 1..=3 {
        auto_ok(&core, "alice", &insert_next(i, "s"));
    }
    (core, g)
}

#[test]
fn restart_commits_and_the_next_value_starts_over() {
    let (core, _g) = seq_core("sql3554-seq-restart-commit");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "ALTER SEQUENCE s RESTART");
    commit(&core, &mut session, &mut txn);
    auto_ok(&core, "alice", &insert_next(4, "s"));
    assert_eq!(column_n(&core), vec![1, 2, 3, 1]);

    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER SEQUENCE s RESTART WITH 50;",
    );
    commit(&core, &mut session, &mut txn);
    auto_ok(&core, "alice", &insert_next(5, "s"));
    assert_eq!(column_n(&core), vec![1, 2, 3, 1, 50]);
}

#[test]
fn restart_rollback_keeps_the_position() {
    let (core, _g) = seq_core("sql3554-seq-restart-rollback");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "ALTER SEQUENCE s RESTART");
    rollback(&core, &mut session, &mut txn);
    auto_ok(&core, "alice", &insert_next(4, "s"));
    assert_eq!(column_n(&core), vec![1, 2, 3, 4]);
}

#[test]
fn restart_after_a_savepoint_rollback_keeps_the_position() {
    let (core, _g) = seq_core("sql3554-seq-restart-savepoint");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "SAVEPOINT p");
    tx_ok(&core, &mut session, &mut txn, "ALTER SEQUENCE s RESTART");
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO p");
    // 取り消した RESTART のメモリ破棄を COMMIT が実行しない（採番の続きが出る）。
    commit(&core, &mut session, &mut txn);
    auto_ok(&core, "alice", &insert_next(4, "s"));
    assert_eq!(column_n(&core), vec![1, 2, 3, 4]);
}

/// RESTART の後の採番は Tx カーソルで START から始まる（Issue #3702。詳細は sql3702_txn_restart_numbering.rs）。
/// ROLLBACK では共有の現在値が変わらず、COMMIT では Tx の値の続きになる。
#[test]
fn restart_then_numbering_statements_in_the_same_txn_start_from_the_restart_value() {
    let (core, _g) = seq_core("sql3554-seq-restart-numbering");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "ALTER SEQUENCE s RESTART");
    tx_ok(&core, &mut session, &mut txn, &insert_next(4, "s"));
    rollback(&core, &mut session, &mut txn);
    auto_ok(&core, "alice", &insert_next(4, "s"));
    assert_eq!(column_n(&core), vec![1, 2, 3, 4]);

    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "ALTER SEQUENCE s RESTART");
    tx_ok(&core, &mut session, &mut txn, &insert_next(5, "s"));
    commit(&core, &mut session, &mut txn);
    auto_ok(&core, "alice", &insert_next(6, "s"));
    assert_eq!(column_n(&core), vec![1, 2, 3, 4, 1, 2]);
}

#[test]
fn option_change_after_restart_checks_the_range_against_the_txn_state() {
    let (core, _g) = seq_core("sql3554-seq-restart-then-alter");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "ALTER SEQUENCE s RESTART");
    // メモリ上の現在値（3）は古い。write txn の状態（RESTART 済み）で範囲を検査するため通る。
    tx_ok(&core, &mut session, &mut txn, "ALTER SEQUENCE s MAXVALUE 2");
    commit(&core, &mut session, &mut txn);
    auto_ok(&core, "alice", &insert_next(4, "s"));
    assert_eq!(column_n(&core), vec![1, 2, 3, 1]);
}

#[test]
fn restart_survives_reopen() {
    let path = unique_db_path("sql3554-seq-restart-reopen");
    let _g = CleanupGuard(path.clone());
    {
        let storage = Storage::open(&path).expect("open");
        let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
        auto_ok(&core, "alice", CREATE_T);
        auto_ok(&core, "alice", "CREATE SEQUENCE s START 10");
        auto_ok(&core, "alice", &insert_next(1, "s"));
        auto_ok(&core, "alice", &insert_next(2, "s"));
        let mut session = ddl_session();
        let mut txn = core.new_session_transaction();
        begin(&core, &mut session, &mut txn);
        tx_ok(&core, &mut session, &mut txn, "ALTER SEQUENCE s RESTART");
        commit(&core, &mut session, &mut txn);
    }
    let storage = Storage::open(&path).expect("reopen");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    auto_ok(&core, "alice", &insert_next(3, "s"));
    assert_eq!(column_n(&core), vec![10, 11, 10]);
}

// ---------------------------------------------------------------------------
// 要素つき CREATE SCHEMA
// ---------------------------------------------------------------------------

const SCHEMA_WITH_ELEMENTS: &str = "CREATE SCHEMA app \
     CREATE SEQUENCE q \
     CREATE TABLE t1 (id BIGINT PRIMARY KEY, n BIGINT DEFAULT nextval('q')) \
     CREATE VIEW v1 AS SELECT id FROM t1";

#[test]
fn schema_elements_commit_and_rollback_leave_all_or_nothing() {
    let (core, _g) = new_core("sql3554-schema-elements");
    let mut session = ddl_session();

    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, SCHEMA_WITH_ELEMENTS);
    rollback(&core, &mut session, &mut txn);
    assert_eq!(auto_code(&core, "alice", "SELECT id FROM app.t1"), "3F000");
    assert_eq!(auto_code(&core, "alice", "DROP SCHEMA app"), "3F000");

    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, SCHEMA_WITH_ELEMENTS);
    commit(&core, &mut session, &mut txn);
    auto_ok(&core, "alice", "SELECT id FROM app.t1");
    auto_ok(&core, "alice", "SELECT id FROM app.v1");
    auto_ok(
        &core,
        "alice",
        "INSERT INTO app.t1 (id) VALUES (1) USING OPERATION_ID 'op-1'",
    );
    assert_eq!(ints(&core, "alice", "SELECT n FROM app.t1"), vec![1]);
}

#[test]
fn schema_elements_after_a_savepoint_rollback_leave_nothing() {
    let (core, _g) = new_core("sql3554-schema-elements-savepoint");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "SAVEPOINT p");
    tx_ok(&core, &mut session, &mut txn, SCHEMA_WITH_ELEMENTS);
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO p");
    commit(&core, &mut session, &mut txn);
    assert_eq!(auto_code(&core, "alice", "DROP SCHEMA app"), "3F000");
    auto_ok(&core, "alice", SCHEMA_WITH_ELEMENTS);
}

#[test]
fn schema_elements_failure_leaves_no_schema() {
    let (core, _g) = new_core("sql3554-schema-elements-fail");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    // 2 つ目の要素が同名で失敗する。Tx は Failed になり、ROLLBACK で SCHEMA も残らない。
    assert_eq!(
        tx_code(
            &core,
            &mut session,
            &mut txn,
            "CREATE SCHEMA app CREATE TABLE t1 (id BIGINT PRIMARY KEY) CREATE TABLE t1 (id BIGINT PRIMARY KEY)"
        ),
        "42P07"
    );
    assert_eq!(txn.status(), TransactionStatus::Failed);
    rollback(&core, &mut session, &mut txn);
    assert_eq!(auto_code(&core, "alice", "DROP SCHEMA app"), "3F000");
}

// 要素つき作成は所有者が現在ロールでなければ拒否する既存の規則（昇格経路の遮断。設計記録 D2）。
// intentional: docs/design/schema-tenant-namespace.md
#[test]
fn schema_elements_with_another_owner_are_rejected_even_for_a_role_created_in_the_same_txn() {
    let (core, _g) = new_core("sql3554-schema-elements-owner");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "CREATE ROLE r3554");
    // 要素つきでは所有者が現在ロールでなければ拒否（既存の規則）。ロールは同じ Tx の write txn 上で解決される。
    assert_eq!(
        tx_code(
            &core,
            &mut session,
            &mut txn,
            "CREATE SCHEMA app AUTHORIZATION r3554 CREATE TABLE t1 (id BIGINT PRIMARY KEY)"
        ),
        "0A000"
    );
    rollback(&core, &mut session, &mut txn);
}

// intentional: docs/design/explicit-transaction.md
#[test]
fn schema_elements_after_ddl_are_rejected_fail_closed() {
    let (core, _g) = new_core("sql3554-schema-elements-after-ddl");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "CREATE SCHEMA first");
    assert_eq!(
        tx_code(
            &core,
            &mut session,
            &mut txn,
            "CREATE SCHEMA second CREATE TABLE t1 (id BIGINT PRIMARY KEY)"
        ),
        "0A000"
    );
    rollback(&core, &mut session, &mut txn);
    assert_eq!(auto_code(&core, "alice", "DROP SCHEMA first"), "3F000");
}

// intentional: docs/design/explicit-transaction.md
#[test]
fn statements_after_schema_elements_other_than_schema_ddl_are_rejected() {
    let (core, _g) = new_core("sql3554-schema-elements-gate");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, SCHEMA_WITH_ELEMENTS);
    assert_eq!(tx_code(&core, &mut session, &mut txn, CREATE_T), "0A000");
    rollback(&core, &mut session, &mut txn);
}

// ---------------------------------------------------------------------------
// DROP SCHEMA ... CASCADE
// ---------------------------------------------------------------------------

fn populated_schema(core: &EngineCore) {
    auto_ok(core, "alice", SCHEMA_WITH_ELEMENTS);
    auto_ok(
        core,
        "alice",
        "INSERT INTO app.t1 (id) VALUES (1) USING OPERATION_ID 'op-a1'",
    );
}

#[test]
fn drop_schema_cascade_commits_and_rollback_keeps_everything() {
    let (core, _g) = new_core("sql3554-drop-cascade");
    let mut session = ddl_session();
    populated_schema(&core);

    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "DROP SCHEMA app CASCADE");
    rollback(&core, &mut session, &mut txn);
    assert_eq!(ints(&core, "alice", "SELECT id FROM app.t1"), vec![1]);
    auto_ok(&core, "alice", "SELECT id FROM app.v1");

    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "SAVEPOINT p");
    tx_ok(&core, &mut session, &mut txn, "DROP SCHEMA app CASCADE;");
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO p");
    commit(&core, &mut session, &mut txn);
    assert_eq!(ints(&core, "alice", "SELECT id FROM app.t1"), vec![1]);

    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "DROP SCHEMA app CASCADE");
    commit(&core, &mut session, &mut txn);
    assert_eq!(auto_code(&core, "alice", "SELECT id FROM app.t1"), "3F000");
    // 同名で作り直すと、配下の SEQUENCE は 1 から払い出す。
    auto_ok(&core, "alice", SCHEMA_WITH_ELEMENTS);
    auto_ok(
        &core,
        "alice",
        "INSERT INTO app.t1 (id) VALUES (9) USING OPERATION_ID 'op-a9'",
    );
    assert_eq!(ints(&core, "alice", "SELECT n FROM app.t1"), vec![1]);
}

#[test]
fn drop_schema_cascade_if_exists_and_missing() {
    let (core, _g) = new_core("sql3554-drop-cascade-missing");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "DROP SCHEMA IF EXISTS ghost CASCADE",
    );
    // 不在の no-op は印を巻き戻す（DDL 後の制限が掛からない）。
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE TABLE u (id BIGINT PRIMARY KEY)",
    );
    assert_eq!(
        tx_code(&core, &mut session, &mut txn, "DROP SCHEMA ghost CASCADE"),
        "3F000"
    );
    rollback(&core, &mut session, &mut txn);
}

#[test]
fn create_then_drop_schema_cascade_in_one_txn_leaves_nothing() {
    let (core, _g) = new_core("sql3554-create-drop");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, SCHEMA_WITH_ELEMENTS);
    tx_ok(&core, &mut session, &mut txn, "DROP SCHEMA app CASCADE");
    commit(&core, &mut session, &mut txn);
    assert_eq!(auto_code(&core, "alice", "DROP SCHEMA app"), "3F000");
}

/// matview を含む SCHEMA の `DROP SCHEMA ... CASCADE`（Issue #3703）。COMMIT で SCHEMA・matview が消え、ROLLBACK では
/// 元のまま。他テナントの同名 SCHEMA・matview には影響しない。
#[test]
fn drop_schema_cascade_with_a_materialized_view_commits_and_rolls_back() {
    for finish_commit in [false, true] {
        let (core, _g) = new_core("sql3554-drop-cascade-matview");
        let mut session = ddl_session();
        for t in ["alice", "bob"] {
            auto_ok(
                &core,
                t,
                "CREATE SCHEMA app CREATE TABLE t1 (id BIGINT PRIMARY KEY)",
            );
            auto_ok(
                &core,
                t,
                &format!("INSERT INTO app.t1 (id) VALUES (1) USING OPERATION_ID 'op-mv-{t}'"),
            );
            auto_ok(
                &core,
                t,
                "CREATE MATERIALIZED VIEW app.mv AS SELECT id FROM app.t1",
            );
        }
        let mut txn = core.new_session_transaction();
        begin(&core, &mut session, &mut txn);
        tx_ok(&core, &mut session, &mut txn, "DROP SCHEMA app CASCADE");
        if finish_commit {
            commit(&core, &mut session, &mut txn);
            assert_eq!(auto_code(&core, "alice", "SELECT id FROM app.mv"), "3F000");
            assert_eq!(auto_code(&core, "alice", "DROP SCHEMA app"), "3F000");
        } else {
            rollback(&core, &mut session, &mut txn);
            auto_ok(&core, "alice", "SELECT id FROM app.t1");
            auto_ok(&core, "alice", "SELECT id FROM app.mv");
        }
        // 他テナントの SCHEMA・matview は常に元のまま。
        auto_ok(&core, "bob", "SELECT id FROM app.t1");
        auto_ok(&core, "bob", "SELECT id FROM app.mv");
        // 後始末（掃除要求を含めて autocommit で消せる）。
        auto_ok(&core, "bob", "DROP SCHEMA app CASCADE");
    }
}

// ---------------------------------------------------------------------------
// 3 テナント（越境）
// ---------------------------------------------------------------------------

fn tenant_world(core: &EngineCore) {
    for t in ["alice", "bob", "carol"] {
        auto_ok(core, t, "CREATE SCHEMA s CREATE SEQUENCE q CREATE TABLE tt (id BIGINT PRIMARY KEY, n BIGINT) CREATE VIEW vv AS SELECT id FROM tt");
        auto_ok(
            core,
            t,
            &format!(
                "INSERT INTO s.tt (id, n) VALUES (1, nextval('s.q')) USING OPERATION_ID 'op-{t}-1'"
            ),
        );
    }
}

fn world_snapshot(core: &EngineCore, tenant: &str) -> (Vec<i64>, Vec<i64>) {
    (
        ints(core, tenant, "SELECT id FROM s.tt"),
        ints(core, tenant, "SELECT n FROM s.tt"),
    )
}

#[test]
fn txn_forms_of_one_tenant_do_not_touch_other_tenants_schemas() {
    for finish_commit in [false, true] {
        let (core, _g) = new_core("sql3554-tenants");
        tenant_world(&core);
        let bob_before = world_snapshot(&core, "bob");
        let carol_before = world_snapshot(&core, "carol");

        let mut session = ddl_session();
        let mut txn = core.new_session_transaction();
        begin(&core, &mut session, &mut txn);
        tx_ok(&core, &mut session, &mut txn, "DROP SCHEMA s CASCADE");
        if finish_commit {
            commit(&core, &mut session, &mut txn);
        } else {
            rollback(&core, &mut session, &mut txn);
        }
        assert_eq!(world_snapshot(&core, "bob"), bob_before);
        assert_eq!(world_snapshot(&core, "carol"), carol_before);
        auto_ok(&core, "bob", "SELECT id FROM s.vv");
        // alice 自身の SCHEMA だけが、commit のときだけ消える。
        let alice = auto(&core, "alice", "SELECT id FROM s.tt");
        assert_eq!(alice.is_err(), finish_commit);
        if finish_commit {
            assert_eq!(alice.expect_err("dropped").wire_code(), "3F000");
        }
    }
}

#[test]
fn txn_forms_against_a_name_only_another_tenant_has_look_like_a_missing_name() {
    let (core, _g) = new_core("sql3554-tenants-missing");
    auto_ok(&core, "bob", "CREATE SCHEMA only_bob CREATE SEQUENCE q");
    let mut session = ddl_session();
    for sql in [
        "DROP SCHEMA only_bob CASCADE",
        "DROP SCHEMA only_bob",
        "ALTER SEQUENCE only_bob.q RESTART",
    ] {
        let mut txn = core.new_session_transaction();
        begin(&core, &mut session, &mut txn);
        let theirs = tx(&core, &mut session, &mut txn, sql).expect_err(sql);
        rollback(&core, &mut session, &mut txn);

        let mut txn = core.new_session_transaction();
        begin(&core, &mut session, &mut txn);
        let missing = sql.replace("only_bob", "nobody");
        let none = tx(&core, &mut session, &mut txn, &missing).expect_err(&missing);
        rollback(&core, &mut session, &mut txn);
        assert_eq!(theirs.wire_code(), none.wire_code(), "{sql}");
        assert_eq!(
            theirs.to_string().replace("only_bob", "nobody"),
            none.to_string(),
            "{sql}"
        );
    }
    // bob の SCHEMA は無傷。
    auto_ok(&core, "bob", "DROP SCHEMA only_bob CASCADE");
}

#[test]
fn schema_elements_of_one_tenant_do_not_collide_with_another_tenants_schema() {
    let (core, _g) = new_core("sql3554-tenants-elements");
    auto_ok(
        &core,
        "bob",
        "CREATE SCHEMA s CREATE TABLE tt (id BIGINT PRIMARY KEY, n BIGINT)",
    );
    auto_ok(
        &core,
        "bob",
        "INSERT INTO s.tt (id, n) VALUES (1, 7) USING OPERATION_ID 'op-bob-1'",
    );
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE SCHEMA s CREATE TABLE tt (id BIGINT PRIMARY KEY, n BIGINT)",
    );
    commit(&core, &mut session, &mut txn);
    assert_eq!(world_snapshot(&core, "bob"), (vec![1], vec![7]));
    assert!(ints(&core, "alice", "SELECT id FROM s.tt").is_empty());
}

#[test]
fn public_sequence_restart_in_a_txn_matches_autocommit_and_rollback_changes_no_tenant() {
    let (core, _g) = new_core("sql3554-tenants-restart");
    auto_ok(&core, "alice", CREATE_T);
    auto_ok(&core, "alice", "CREATE SEQUENCE pub");
    auto_ok(&core, "alice", &insert_next(1, "pub"));
    auto_ok(&core, "alice", &insert_next(2, "pub"));

    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "ALTER SEQUENCE pub RESTART");
    rollback(&core, &mut session, &mut txn);
    auto_ok(&core, "alice", &insert_next(3, "pub"));
    assert_eq!(column_n(&core), vec![1, 2, 3]);

    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "ALTER SEQUENCE pub RESTART");
    commit(&core, &mut session, &mut txn);
    auto_ok(&core, "alice", &insert_next(4, "pub"));
    assert_eq!(column_n(&core), vec![1, 2, 3, 1]);
}

/// RESTART した SEQUENCE への ADD COLUMN DEFAULT nextval は Tx カーソルから既存行を埋める（Issue #3731）。
/// COMMIT なら続きから、ROLLBACK なら RESTART 前の位置の続きに戻る。
#[test]
fn add_column_nextval_default_after_restart_backfills_from_the_tx_cursor() {
    let (core, _g) = new_core("sql3554-restart-add-column-default");
    auto_ok(&core, "alice", CREATE_T);
    auto_ok(&core, "alice", "CREATE SEQUENCE q");
    auto_ok(&core, "alice", &insert_next(1, "q"));
    auto_ok(&core, "alice", &insert_next(2, "q"));
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "ALTER SEQUENCE q RESTART");
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER TABLE t ADD COLUMN c BIGINT DEFAULT nextval('q')",
    );
    commit(&core, &mut session, &mut txn);
    assert_eq!(
        ints(&core, "alice", "SELECT c FROM t LIMIT 100"),
        vec![1, 2]
    );
    auto_ok(
        &core,
        "alice",
        "INSERT INTO t (id) VALUES (3) USING OPERATION_ID 'op-3-c'",
    );
    assert_eq!(
        ints(&core, "alice", "SELECT c FROM t LIMIT 100"),
        vec![1, 2, 3]
    );

    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "ALTER SEQUENCE q RESTART");
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER TABLE t ADD COLUMN d BIGINT DEFAULT nextval('q')",
    );
    rollback(&core, &mut session, &mut txn);
    assert_eq!(auto_code(&core, "alice", "SELECT d FROM t"), "42703");
    auto_ok(
        &core,
        "alice",
        "INSERT INTO t (id) VALUES (4) USING OPERATION_ID 'op-4-c'",
    );
    assert_eq!(
        ints(&core, "alice", "SELECT c FROM t LIMIT 100"),
        vec![1, 2, 3, 4]
    );
}

/// DEFAULT の宣言だけを積む DDL は評価しない。RESTART の後の INSERT は Tx カーソルの値で DEFAULT を評価する
/// （Issue #3702）。
#[test]
fn set_default_nextval_after_restart_draws_from_the_restarted_position() {
    let (core, _g) = new_core("sql3554-restart-default");
    auto_ok(&core, "alice", CREATE_T);
    auto_ok(&core, "alice", "CREATE SEQUENCE q");
    auto_ok(&core, "alice", &insert_next(1, "q"));
    auto_ok(&core, "alice", &insert_next(2, "q"));
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "ALTER SEQUENCE q RESTART");
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER TABLE t ALTER COLUMN n SET DEFAULT nextval('q')",
    );
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "INSERT INTO t (id) VALUES (9) USING OPERATION_ID 'op-restart-default'",
    );
    commit(&core, &mut session, &mut txn);
    assert_eq!(column_n(&core), vec![1, 2, 1]);
}

/// `CREATE FUNCTION` の後の `CREATE OR REPLACE VIEW`・要素つき `CREATE SCHEMA` は受理し、COMMIT で確定する（Issue #4350）。
#[test]
fn view_replace_and_schema_with_elements_are_accepted_after_create_function_in_the_txn() {
    let (core, _g) = new_core("sql3554-after-function");
    auto_ok(&core, "alice", CREATE_T);
    auto_ok(&core, "alice", "CREATE VIEW v AS SELECT id FROM t");
    for sql in [
        "CREATE OR REPLACE VIEW v AS SELECT id, n FROM t",
        "CREATE SCHEMA app CREATE TABLE t1 (id BIGINT PRIMARY KEY)",
    ] {
        let mut session = ddl_session();
        let mut txn = core.new_session_transaction();
        begin(&core, &mut session, &mut txn);
        tx_ok(
            &core,
            &mut session,
            &mut txn,
            "CREATE FUNCTION f1() RETURNS integer LANGUAGE sql AS $$ SELECT 1 $$",
        );
        tx_ok(&core, &mut session, &mut txn, sql);
        rollback(&core, &mut session, &mut txn);
    }
}
