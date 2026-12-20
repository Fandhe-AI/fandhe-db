//! 明示トランザクション内の VIEW・SEQUENCE・SCHEMA・ENUM 型の DDL（SQL-80・SQL-31・SQL-23・TABLE-22・
//! TABLE-24・TABLE-27・TABLE-14・TASK-349 のポインタ、Issue #3315。設計記録:
//! `docs/design/explicit-transaction.md`「明示トランザクション内の DDL の方式」）の結合テスト。
//!
//! `EngineCore::execute_sql_in_txn`（明示 Tx の production 入口）で、対象の DDL を共有 write txn へ積み、
//! COMMIT で原子的に確定し、ROLLBACK では痕跡を残さないことを固定する。SEQUENCE の採番状態は
//! 非トランザクション性を保つ（ROLLBACK しても採番済みの値は戻らない）。未対応の形は `0A000` で
//! fail-closed になる（受け皿は #3533）。`sql80_txn_table_ddl.rs` と同じ流儀。

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::row_codec::ArrayValue;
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
) -> SqlOutcome {
    tx(core, session, txn, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"))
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
    assert_eq!(tx_ok(core, session, txn, "BEGIN"), SqlOutcome::Begin);
}

fn commit<'a>(core: &'a EngineCore, session: &mut SessionState, txn: &mut SessionTransaction<'a>) {
    assert_eq!(tx_ok(core, session, txn, "COMMIT"), SqlOutcome::Commit);
}

fn rollback<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
) {
    assert_eq!(tx_ok(core, session, txn, "ROLLBACK"), SqlOutcome::Rollback);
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

/// `SELECT id, n FROM t` の `n` を id 昇順で返す。
fn column_n(core: &EngineCore) -> Vec<i64> {
    let r = core
        .execute_sql(&ctx("alice"), "SELECT id, n FROM t LIMIT 1000")
        .expect("select");
    let mut rows: Vec<(i64, i64)> = r
        .rows
        .iter()
        .map(|row| {
            let id = match row.cells[0] {
                Cell::SignedInteger(v) => v,
                Cell::Integer(v) => v as i64,
                ref o => panic!("id cell {o:?}"),
            };
            let n = match row.cells[1] {
                Cell::SignedInteger(v) => v,
                ref o => panic!("n cell {o:?}"),
            };
            (id, n)
        })
        .collect();
    rows.sort();
    rows.into_iter().map(|(_, n)| n).collect()
}

fn insert_next(id: u64, seq: &str) -> String {
    format!(
        "INSERT INTO t (id, n) VALUES ({id}, nextval('{seq}')) USING OPERATION_ID 'op-{id}-{seq}'"
    )
}

const CREATE_T: &str = "CREATE TABLE t (id BIGINT PRIMARY KEY, n BIGINT)";

// ---------------------------------------------------------------------------
// SEQUENCE
// ---------------------------------------------------------------------------

#[test]
fn sequence_create_commits_and_rollback_leaves_nothing() {
    let (core, _g) = new_core("sql3315-seq-create");
    let mut session = ddl_session();

    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "CREATE SEQUENCE s1");
    // Tx が writer を保持している間、別セッション（別テナントを含む）の DDL は writer の待機で `55P03`
    // （COMMIT 前の内容は観測できない）。
    assert_eq!(auto_code(&core, "alice", "DROP SEQUENCE s1"), "55P03");
    assert_eq!(auto_code(&core, "bob", "DROP SEQUENCE s1"), "55P03");
    rollback(&core, &mut session, &mut txn);
    assert_eq!(auto_code(&core, "alice", "DROP SEQUENCE s1"), "42P01");

    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "CREATE SEQUENCE s1");
    commit(&core, &mut session, &mut txn);
    // 確定後は全テナント共有カタログとして衝突が見える。
    assert_eq!(auto_code(&core, "bob", "CREATE SEQUENCE s1"), "42P07");
    auto_ok(&core, "alice", "DROP SEQUENCE s1");
}

#[test]
fn sequence_statement_with_trailing_semicolon_is_accepted() {
    let (core, _g) = new_core("sql3315-seq-semicolon");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "CREATE SEQUENCE s1;");
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER SEQUENCE s1 INCREMENT BY 2;",
    );
    commit(&core, &mut session, &mut txn);
    auto_ok(&core, "alice", "DROP SEQUENCE s1");
}

#[test]
fn sequence_numbers_consumed_in_a_rolled_back_txn_are_not_returned() {
    let (core, _g) = new_core("sql3315-seq-nontx");
    let mut session = ddl_session();
    auto_ok(&core, "alice", CREATE_T);
    auto_ok(&core, "alice", "CREATE SEQUENCE s");

    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    // 消費して ROLLBACK（DDL を積まない Tx。採番は非トランザクション）。
    tx_ok(&core, &mut session, &mut txn, &insert_next(1, "s"));
    rollback(&core, &mut session, &mut txn);

    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    // DDL を積んだ Tx でも、既存の SEQUENCE の採番は進み続ける。
    tx_ok(&core, &mut session, &mut txn, "CREATE SEQUENCE other");
    commit(&core, &mut session, &mut txn);
    auto_ok(&core, "alice", &insert_next(2, "s"));
    assert_eq!(column_n(&core), vec![2]);
}

#[test]
fn drop_sequence_rollback_keeps_the_sequence_and_its_position() {
    let (core, _g) = new_core("sql3315-seq-drop-rollback");
    let mut session = ddl_session();
    auto_ok(&core, "alice", CREATE_T);
    auto_ok(&core, "alice", "CREATE SEQUENCE s");
    auto_ok(&core, "alice", &insert_next(1, "s"));

    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "DROP SEQUENCE s");
    rollback(&core, &mut session, &mut txn);
    // メモリ上の現在値を捨てていない（ROLLBACK では何も変わらない）。
    auto_ok(&core, "alice", &insert_next(2, "s"));
    assert_eq!(column_n(&core), vec![1, 2]);

    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "DROP SEQUENCE s");
    commit(&core, &mut session, &mut txn);
    assert_eq!(auto_code(&core, "alice", &insert_next(3, "s")), "42P01");
    // 同名で作り直すと START から始まる。
    auto_ok(&core, "alice", "CREATE SEQUENCE s");
    auto_ok(&core, "alice", &insert_next(3, "s"));
    assert_eq!(column_n(&core), vec![1, 2, 1]);
}

#[test]
fn internal_id_reuse_after_rollback_does_not_inherit_a_stale_cursor() {
    let (core, _g) = new_core("sql3315-seq-id-reuse");
    let mut session = ddl_session();
    auto_ok(&core, "alice", CREATE_T);

    // 同じ Tx で作って採番し ROLLBACK する。内部 ID のカウンタは巻き戻るが、メモリ上のカーソルは残りうる。
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "CREATE SEQUENCE a START 100");
    // 作成直後の同 Tx の `nextval` が通るか否かに依存しないよう、結果は問わない。
    tx_ok(&core, &mut session, &mut txn, &insert_next(1, "a"));
    let _ = tx(&core, &mut session, &mut txn, "ROLLBACK");

    // 再利用された内部 ID で作る SEQUENCE は START から始まる。
    auto_ok(&core, "alice", "CREATE SEQUENCE b START 7");
    auto_ok(&core, "alice", &insert_next(1, "b"));
    assert_eq!(column_n(&core), vec![7]);
}

#[test]
fn internal_id_reuse_after_rollback_does_not_inherit_session_currval_or_lastval() {
    let (core, _g) = new_core("sql3315-seq-id-reuse-session");
    let mut session = ddl_session();
    auto_ok(&core, "alice", CREATE_T);

    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "CREATE SEQUENCE a START 100");
    tx_ok(&core, &mut session, &mut txn, &insert_next(1, "a"));
    rollback(&core, &mut session, &mut txn);

    // 同じセッションで、再利用された内部 ID の別 SEQUENCE を作る（未採番）。
    core.execute_sql_in_session(&ctx("alice"), &mut session, "CREATE SEQUENCE b START 7")
        .expect("create b");
    let currval = core
        .execute_sql_in_session(
            &ctx("alice"),
            &mut session,
            "INSERT INTO t (id, n) VALUES (2, currval('b')) USING OPERATION_ID 'op-cv'",
        )
        .expect_err("currval before nextval");
    assert_eq!(currval.wire_code(), "55000");
    let lastval = core
        .execute_sql_in_session(&ctx("alice"), &mut session, "SELECT lastval()")
        .expect_err("lastval before nextval");
    assert_eq!(lastval.wire_code(), "55000");
}

#[test]
fn alter_sequence_options_and_rename_commit_and_rollback() {
    let (core, _g) = new_core("sql3315-seq-alter");
    let mut session = ddl_session();
    auto_ok(&core, "alice", CREATE_T);
    auto_ok(&core, "alice", "CREATE SEQUENCE s");

    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER SEQUENCE s INCREMENT BY 10",
    );
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER SEQUENCE s RENAME TO s2",
    );
    rollback(&core, &mut session, &mut txn);
    // ROLLBACK 後は旧定義・旧名のまま。
    auto_ok(&core, "alice", &insert_next(1, "s"));
    auto_ok(&core, "alice", &insert_next(2, "s"));
    assert_eq!(column_n(&core), vec![1, 2]);

    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER SEQUENCE s INCREMENT BY 10",
    );
    commit(&core, &mut session, &mut txn);
    auto_ok(&core, "alice", &insert_next(3, "s"));
    assert_eq!(column_n(&core), vec![1, 2, 12]);

    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER SEQUENCE s RENAME TO s2",
    );
    commit(&core, &mut session, &mut txn);
    assert_eq!(auto_code(&core, "alice", &insert_next(4, "s")), "42P01");
    auto_ok(&core, "alice", &insert_next(4, "s2"));
}

// ALTER SEQUENCE ... RESTART の Tx 内対応（Issue #3554・#3702。詳細は sql3554_txn_object_ddl_forms.rs・
// sql3702_txn_restart_numbering.rs）
#[test]
fn alter_sequence_restart_commits_and_rollback_keeps_the_position() {
    let (core, _g) = new_core("sql3315-seq-restart");
    let mut session = ddl_session();
    auto_ok(&core, "alice", CREATE_T);
    auto_ok(&core, "alice", "CREATE SEQUENCE s");
    auto_ok(&core, "alice", &insert_next(1, "s"));
    auto_ok(&core, "alice", &insert_next(2, "s"));

    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "ALTER SEQUENCE s RESTART");
    // RESTART の後の採番は Tx カーソルで START（1）から始まる。ROLLBACK では共有の現在値が変わらない。
    tx_ok(&core, &mut session, &mut txn, &insert_next(3, "s"));
    rollback(&core, &mut session, &mut txn);
    auto_ok(&core, "alice", &insert_next(3, "s"));

    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "ALTER SEQUENCE s RESTART");
    commit(&core, &mut session, &mut txn);
    auto_ok(&core, "alice", &insert_next(4, "s"));
    assert_eq!(column_n(&core), vec![1, 2, 3, 1]);
}

// ---------------------------------------------------------------------------
// ENUM 型
// ---------------------------------------------------------------------------

#[test]
fn enum_type_create_and_drop_commit_and_rollback() {
    let (core, _g) = new_core("sql3315-type");
    let mut session = ddl_session();

    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE TYPE mood AS ENUM ('sad', 'ok')",
    );
    assert_eq!(auto_code(&core, "alice", "DROP TYPE mood"), "55P03");
    rollback(&core, &mut session, &mut txn);
    assert_eq!(auto_code(&core, "alice", "DROP TYPE mood"), "42704");

    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE TYPE mood AS ENUM ('sad', 'ok');",
    );
    commit(&core, &mut session, &mut txn);
    assert_eq!(
        auto_code(&core, "bob", "CREATE TYPE mood AS ENUM ('x')"),
        "42710"
    );

    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "DROP TYPE mood");
    rollback(&core, &mut session, &mut txn);
    assert_eq!(
        auto_code(&core, "bob", "CREATE TYPE mood AS ENUM ('x')"),
        "42710"
    );

    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "DROP TYPE mood");
    // `IF EXISTS` で不在の no-op は成功する。
    tx_ok(&core, &mut session, &mut txn, "DROP TYPE IF EXISTS ghost");
    commit(&core, &mut session, &mut txn);
    auto_ok(&core, "bob", "CREATE TYPE mood AS ENUM ('x')");
}

#[test]
fn drop_type_with_a_dependent_column_is_rejected() {
    let (core, _g) = new_core("sql3315-type-dep");
    let mut session = ddl_session();
    auto_ok(&core, "alice", "CREATE TYPE mood AS ENUM ('sad', 'ok')");
    auto_ok(
        &core,
        "alice",
        "CREATE TABLE t (id BIGINT PRIMARY KEY, m mood)",
    );
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    assert_eq!(
        tx_code(&core, &mut session, &mut txn, "DROP TYPE mood"),
        "2BP01"
    );
    assert_eq!(txn.status(), TransactionStatus::Failed);
    rollback(&core, &mut session, &mut txn);
}

// ---------------------------------------------------------------------------
// SCHEMA
// ---------------------------------------------------------------------------

#[test]
fn schema_create_rename_drop_commit_and_rollback() {
    let (core, _g) = new_core("sql3315-schema");
    let mut session = ddl_session();

    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "CREATE SCHEMA app");
    // writer を保持している間、別セッションの DDL は `55P03`。
    assert_eq!(auto_code(&core, "alice", "DROP SCHEMA app"), "55P03");
    rollback(&core, &mut session, &mut txn);
    assert_eq!(auto_code(&core, "alice", "DROP SCHEMA app"), "3F000");

    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "CREATE SCHEMA app;");
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER SCHEMA app RENAME TO app2",
    );
    commit(&core, &mut session, &mut txn);
    // 他テナントの同名の SCHEMA には作用しない（テナント単位のカタログ）。
    assert_eq!(auto_code(&core, "bob", "DROP SCHEMA app2"), "3F000");
    assert_eq!(auto_code(&core, "alice", "DROP SCHEMA app"), "3F000");

    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "DROP SCHEMA app2");
    rollback(&core, &mut session, &mut txn);
    auto_code(&core, "alice", "CREATE SCHEMA app2");

    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "DROP SCHEMA app2");
    tx_ok(&core, &mut session, &mut txn, "DROP SCHEMA IF EXISTS ghost");
    commit(&core, &mut session, &mut txn);
    auto_ok(&core, "alice", "CREATE SCHEMA app2");
}

// intentional: docs/design/explicit-transaction.md
#[test]
fn statements_after_a_schema_change_are_rejected_fail_closed() {
    let (core, _g) = new_core("sql3315-schema-gate");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "CREATE SCHEMA app");
    // 後続文の `search_path` の解決・作成先の選択は確定済みカタログを読むため、SCHEMA の DDL 以外は拒否する
    // （`CREATE TABLE`・`CREATE TYPE` は Issue #3749 で受理に変えた。それ以外の DDL は閉じたまま）。
    assert_eq!(
        tx_code(&core, &mut session, &mut txn, "CREATE SEQUENCE sq3315"),
        "0A000"
    );
    assert_eq!(txn.status(), TransactionStatus::Failed);
    rollback(&core, &mut session, &mut txn);
    assert_eq!(auto_code(&core, "alice", "DROP SCHEMA app"), "3F000");
}

// intentional: docs/design/explicit-transaction.md
#[test]
fn security_and_table_ddl_after_a_schema_change_are_rejected_fail_closed() {
    // 権限 DDL・ロール DDL・表 DDL が、SCHEMA の DDL を積んだ後（保護対象 DDL を挟んでも）拒否される。
    for pre in [None, Some("CREATE ROLE r3315b")] {
        for sql in [
            CREATE_T,
            "CREATE ROLE r3315c",
            "GRANT SELECT ON t TO r3315b",
        ] {
            // `CREATE TABLE` は保護対象 DDL を積んでいない Tx では Issue #3749 で受理に変えた。
            if sql == CREATE_T && pre.is_none() {
                continue;
            }
            let (core, _g) = new_core("sql3315-schema-gate-sec");
            let mut session = ddl_session();
            let mut txn = core.new_session_transaction();
            begin(&core, &mut session, &mut txn);
            if let Some(p) = pre {
                tx_ok(&core, &mut session, &mut txn, p);
            }
            tx_ok(&core, &mut session, &mut txn, "CREATE SCHEMA app");
            // 空の SCHEMA の追加とロールの作成の混在では、`CREATE TABLE` は受理する（Issue #4345。結果は autocommit と同じ）。
            if sql == CREATE_T {
                tx_ok(&core, &mut session, &mut txn, sql);
                rollback(&core, &mut session, &mut txn);
                continue;
            }
            assert_eq!(
                tx_code(&core, &mut session, &mut txn, sql),
                "0A000",
                "{pre:?} {sql}"
            );
            rollback(&core, &mut session, &mut txn);
        }
    }
}

#[test]
fn schema_authorization_sees_a_role_created_in_the_same_txn() {
    let (core, _g) = new_core("sql3315-schema-auth");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "CREATE ROLE r3315a");
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE SCHEMA app AUTHORIZATION r3315a",
    );
    commit(&core, &mut session, &mut txn);
}

// 要素つき CREATE SCHEMA・DROP SCHEMA ... CASCADE の Tx 内対応（Issue #3554。詳細は sql3554_txn_object_ddl_forms.rs）。
// SCHEMA の DDL の後の要素つき作成は拒否する（意図的な拒否）。表の DDL の後は受理する（`sql3825_*` も参照）。
// intentional: docs/design/explicit-transaction.md
#[test]
fn schema_with_elements_and_cascade_commit_and_roll_back() {
    let (core, _g) = new_core("sql3315-schema-forms");
    let mut session = ddl_session();
    auto_ok(&core, "alice", "CREATE SCHEMA keep");
    for sql in [
        "CREATE SCHEMA s9 CREATE TABLE t (id BIGINT PRIMARY KEY)",
        "DROP SCHEMA keep CASCADE",
    ] {
        let mut txn = core.new_session_transaction();
        begin(&core, &mut session, &mut txn);
        tx_ok(&core, &mut session, &mut txn, sql);
        rollback(&core, &mut session, &mut txn);
    }
    assert_eq!(auto_code(&core, "alice", "CREATE SCHEMA keep"), "42P06");
    assert_eq!(auto_code(&core, "alice", "DROP SCHEMA s9"), "3F000");

    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "CREATE SCHEMA first");
    assert_eq!(
        tx_code(
            &core,
            &mut session,
            &mut txn,
            "CREATE SCHEMA s8 CREATE TABLE t (id BIGINT PRIMARY KEY)"
        ),
        "0A000"
    );
    rollback(&core, &mut session, &mut txn);

    // 表の DDL の後は受理され、COMMIT で SCHEMA と配下の表が見える。
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE TABLE pre (id BIGINT PRIMARY KEY)",
    );
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE SCHEMA s7 CREATE TABLE t (id BIGINT PRIMARY KEY)",
    );
    commit(&core, &mut session, &mut txn);
    assert_eq!(auto_code(&core, "alice", "CREATE SCHEMA s7"), "42P06");
    auto_ok(&core, "alice", "SELECT id FROM s7.t");

    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "DROP SCHEMA keep CASCADE");
    commit(&core, &mut session, &mut txn);
    auto_ok(&core, "alice", "CREATE SCHEMA keep");
}

// ---------------------------------------------------------------------------
// VIEW
// ---------------------------------------------------------------------------

#[test]
fn view_create_and_drop_commit_and_rollback() {
    let (core, _g) = new_core("sql3315-view");
    let mut session = ddl_session();
    auto_ok(&core, "alice", CREATE_T);

    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE VIEW v AS SELECT id, n FROM t",
    );
    // COMMIT 前の VIEW は別セッションの読み取りから見えない（一度も作られていない名前と同じ結果）。
    assert_eq!(auto_code(&core, "alice", "SELECT id FROM v"), "42P01");
    assert_eq!(auto_code(&core, "bob", "SELECT id FROM v"), "42P01");
    rollback(&core, &mut session, &mut txn);
    assert_eq!(auto_code(&core, "alice", "DROP VIEW v"), "42P01");

    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE VIEW v AS SELECT id, n FROM t;",
    );
    commit(&core, &mut session, &mut txn);
    auto_ok(&core, "alice", "SELECT id FROM v");

    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "DROP VIEW v");
    rollback(&core, &mut session, &mut txn);
    auto_ok(&core, "alice", "SELECT id FROM v");

    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "DROP VIEW v");
    tx_ok(&core, &mut session, &mut txn, "DROP VIEW IF EXISTS ghost");
    commit(&core, &mut session, &mut txn);
    assert_eq!(auto_code(&core, "alice", "SELECT id FROM v"), "42P01");
}

#[test]
fn view_over_a_table_created_in_the_same_txn_commits_atomically() {
    let (core, _g) = new_core("sql3315-view-table");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, CREATE_T);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE VIEW v AS SELECT id, n FROM t",
    );
    commit(&core, &mut session, &mut txn);
    auto_ok(&core, "alice", "SELECT id FROM v");

    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE TABLE u (id BIGINT PRIMARY KEY)",
    );
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE VIEW w AS SELECT id FROM u",
    );
    rollback(&core, &mut session, &mut txn);
    assert_eq!(auto_code(&core, "alice", "SELECT id FROM w"), "42P01");
    assert_eq!(auto_code(&core, "alice", "SELECT id FROM u"), "42P01");
}

// CREATE OR REPLACE VIEW は DDL を積む前（Issue #3554）も積んだ後（Issue #3819）も受理する。
#[test]
fn view_forms_after_ddl_are_accepted() {
    let (core, _g) = new_core("sql3315-view-replace-after-ddl");
    let mut session = ddl_session();
    auto_ok(&core, "alice", CREATE_T);
    auto_ok(&core, "alice", "CREATE VIEW v AS SELECT id, n FROM t");
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE OR REPLACE VIEW v AS SELECT id, n FROM t",
    );
    rollback(&core, &mut session, &mut txn);

    let sql = "CREATE OR REPLACE VIEW v AS SELECT id, n FROM t";
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "CREATE SEQUENCE zz");
    tx_ok(&core, &mut session, &mut txn, sql);
    rollback(&core, &mut session, &mut txn);
    assert_eq!(auto_code(&core, "alice", "DROP SEQUENCE zz"), "42P01");
}

// DDL を積んだ後の列別名つき CREATE VIEW は共有 write txn の上で事前検査して受理する（Issue #3750）。
#[test]
fn view_with_column_aliases_after_ddl_is_accepted() {
    let (core, _g) = new_core("sql3750-view-aliases-after-ddl");
    let mut session = ddl_session();
    auto_ok(&core, "alice", CREATE_T);
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "CREATE SEQUENCE zz");
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE VIEW v2 (a, b) AS SELECT id, n FROM t",
    );
    rollback(&core, &mut session, &mut txn);
    assert_eq!(auto_code(&core, "alice", "SELECT a FROM v2"), "42P01");

    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "CREATE SEQUENCE zz");
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE VIEW v2 (a, b) AS SELECT id, n FROM t",
    );
    commit(&core, &mut session, &mut txn);
    auto_ok(&core, "alice", "SELECT a, b FROM v2");
}

#[test]
fn view_with_column_aliases_is_accepted_before_any_ddl() {
    let (core, _g) = new_core("sql3315-view-aliases");
    let mut session = ddl_session();
    auto_ok(&core, "alice", CREATE_T);
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE VIEW v (a, b) AS SELECT id, n FROM t",
    );
    commit(&core, &mut session, &mut txn);
    auto_ok(&core, "alice", "SELECT a FROM v");
}

// ---------------------------------------------------------------------------
// 共通
// ---------------------------------------------------------------------------

#[test]
fn failed_ddl_marks_the_txn_failed_and_commit_rolls_back() {
    let (core, _g) = new_core("sql3315-failed");
    let mut session = ddl_session();
    auto_ok(&core, "alice", "CREATE SEQUENCE s");
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "CREATE SEQUENCE s2");
    // 既存名の作成は `42P07`。Tx は Failed になり、COMMIT は ROLLBACK 扱いで何も残さない。
    assert_eq!(
        tx_code(&core, &mut session, &mut txn, "CREATE SEQUENCE s"),
        "42P07"
    );
    assert_eq!(txn.status(), TransactionStatus::Failed);
    let _ = tx(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(auto_code(&core, "alice", "DROP SEQUENCE s2"), "42P01");
}

#[test]
fn read_only_txn_rejects_object_ddl_with_25006() {
    let (core, _g) = new_core("sql3315-read-only");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut session, &mut txn, "BEGIN READ ONLY");
    for sql in [
        "CREATE SEQUENCE s",
        "CREATE TYPE mood AS ENUM ('a')",
        "CREATE SCHEMA app",
    ] {
        let mut t = core.new_session_transaction();
        tx_ok(&core, &mut session, &mut t, "BEGIN READ ONLY");
        assert_eq!(tx_code(&core, &mut session, &mut t, sql), "25006", "{sql}");
        rollback(&core, &mut session, &mut t);
    }
    rollback(&core, &mut session, &mut txn);
}

#[test]
fn ddl_without_permission_is_rejected_with_42501() {
    let (core, _g) = new_core("sql3315-perm");
    let mut session = SessionState::default();
    for sql in [
        "CREATE SEQUENCE s",
        "CREATE TYPE mood AS ENUM ('a')",
        "CREATE SCHEMA app",
        "DROP VIEW v",
    ] {
        let mut txn = core.new_session_transaction();
        begin(&core, &mut session, &mut txn);
        assert_eq!(
            tx_code(&core, &mut session, &mut txn, sql),
            "42501",
            "{sql}"
        );
        rollback(&core, &mut session, &mut txn);
    }
}

#[test]
fn savepoint_rollback_undoes_object_ddl() {
    let (core, _g) = new_core("sql3315-savepoint");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "CREATE SEQUENCE keep");
    tx_ok(&core, &mut session, &mut txn, "SAVEPOINT sp");
    tx_ok(&core, &mut session, &mut txn, "CREATE SEQUENCE dropme");
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE TYPE mood AS ENUM ('a')",
    );
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO sp");
    commit(&core, &mut session, &mut txn);
    auto_ok(&core, "alice", "DROP SEQUENCE keep");
    assert_eq!(auto_code(&core, "alice", "DROP SEQUENCE dropme"), "42P01");
    assert_eq!(auto_code(&core, "alice", "DROP TYPE mood"), "42704");
}

/// Issue #3315: 保護対象 DDL（ロール等）を積んだ後も、VIEW・SEQUENCE・ENUM 型・SCHEMA の DDL を受理する
/// （simple-query 経路の許可リストが拡張 Execute 経路と同じ結果になる）。
#[test]
fn object_ddl_is_accepted_after_guarded_ddl() {
    let (core, _g) = new_core("sql3315-guarded");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "CREATE ROLE r3315");
    tx_ok(&core, &mut session, &mut txn, "CREATE SEQUENCE gs");
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE TYPE gmood AS ENUM ('a', 'b')",
    );
    tx_ok(&core, &mut session, &mut txn, "DROP SEQUENCE gs");
    tx_ok(&core, &mut session, &mut txn, "CREATE SCHEMA gsch");
    assert_eq!(txn.status(), TransactionStatus::InTransaction);
    rollback(&core, &mut session, &mut txn);
}

/// Issue #3315: Tx 内 `CREATE TYPE` の予約名の違反は writer 取得前に拒否される。Tx は Failed になるが
/// writer を保持せず、別の autocommit の DDL が ROLLBACK を待たずに通る。
#[test]
fn create_type_validation_failure_does_not_hold_the_writer() {
    let (core, _g) = new_core("sql3315-type-precheck");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    let _ = tx_code(
        &core,
        &mut session,
        &mut txn,
        "CREATE TYPE int4 AS ENUM ('a')",
    );
    assert_eq!(txn.status(), TransactionStatus::Failed);
    auto_ok(&core, "alice", "CREATE SEQUENCE after_bad");
    rollback(&core, &mut session, &mut txn);
}
// ---------------------------------------------------------------------------
// 同じ Tx で作った ENUM 型を CREATE TABLE の列型に使う（Issue #3547・SQL-80）
// ---------------------------------------------------------------------------

const MOOD_TABLE: &str = "CREATE TABLE tm (id BIGINT PRIMARY KEY, m mood DEFAULT 'ok', ms mood[4])";

/// `tm` の `id` 行の (m, ms) セルを返す（ENUM・ENUM 配列の読み戻し確認用）。
fn tm_row(core: &EngineCore, id: u64) -> (Cell, Cell) {
    let r = core
        .execute_sql(
            &ctx("alice"),
            &format!("SELECT m, ms FROM tm WHERE id = {id} LIMIT 10"),
        )
        .expect("select tm");
    assert_eq!(r.rows.len(), 1, "id={id} は 1 行: {:?}", r.rows);
    (r.rows[0].cells[0].clone(), r.rows[0].cells[1].clone())
}

fn enum_array(labels: &[&str]) -> Cell {
    Cell::Array(ArrayValue::Enum(
        labels.iter().map(|l| Some((*l).to_string())).collect(),
    ))
}

#[test]
fn enum_type_created_in_the_same_txn_is_usable_in_create_table() {
    let (core, _g) = new_core("sql3547-use");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE TYPE mood AS ENUM ('happy', 'sad', 'ok')",
    );
    tx_ok(&core, &mut session, &mut txn, MOOD_TABLE);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "INSERT INTO tm (id, m, ms) VALUES (1, 'happy', '{sad,ok}') USING OPERATION_ID 'op-3547-1'",
    );
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "INSERT INTO tm (id) VALUES (2) USING OPERATION_ID 'op-3547-2'",
    );
    commit(&core, &mut session, &mut txn);

    // 行 1: スカラー値・配列の全要素と順序。行 2: 列省略時の DEFAULT と NULL 配列。
    assert_eq!(
        tm_row(&core, 1),
        (Cell::Text("happy".to_string()), enum_array(&["sad", "ok"]))
    );
    assert_eq!(tm_row(&core, 2), (Cell::Text("ok".to_string()), Cell::Null));
    // 列型が確定済みの ENUM 型であること（語彙外ラベルは 22P02）。
    assert_eq!(
        auto_code(
            &core,
            "alice",
            "INSERT INTO tm (id, m) VALUES (3, 'nope') USING OPERATION_ID 'op-3547-3'"
        ),
        "22P02"
    );
    assert_eq!(
        auto_code(
            &core,
            "alice",
            "INSERT INTO tm (id, ms) VALUES (4, '{nope}') USING OPERATION_ID 'op-3547-4'"
        ),
        "22P02"
    );
    // 依存列が確定したので DROP TYPE は拒否される。
    assert_eq!(auto_code(&core, "alice", "DROP TYPE mood"), "2BP01");
}

#[test]
fn enum_array_without_length_in_the_same_txn_is_usable() {
    let (core, _g) = new_core("sql3547-array");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE TYPE mood AS ENUM ('happy', 'sad')",
    );
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE TABLE tm (id BIGINT PRIMARY KEY, ms mood[])",
    );
    commit(&core, &mut session, &mut txn);
    auto_ok(
        &core,
        "alice",
        "INSERT INTO tm (id, ms) VALUES (1, '{happy}') USING OPERATION_ID 'op-3547-a1'",
    );
}

#[test]
fn rollback_leaves_neither_the_enum_type_nor_the_table() {
    let (core, _g) = new_core("sql3547-rollback");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE TYPE mood AS ENUM ('happy', 'sad', 'ok')",
    );
    tx_ok(&core, &mut session, &mut txn, MOOD_TABLE);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "INSERT INTO tm (id) VALUES (1) USING OPERATION_ID 'op-3547-r1'",
    );
    rollback(&core, &mut session, &mut txn);
    assert_eq!(
        auto_code(&core, "alice", "SELECT id FROM tm LIMIT 1"),
        "42P01"
    );
    assert_eq!(auto_code(&core, "alice", "DROP TYPE mood"), "42704");
    // 残骸が無いので同名の型を作り直せる。
    auto_ok(&core, "alice", "CREATE TYPE mood AS ENUM ('x')");
}

#[test]
fn enum_type_dropped_in_the_same_txn_cannot_be_used_by_create_table() {
    let (core, _g) = new_core("sql3547-dropped");
    // 型は事前に確定させる（確定済みカタログへ戻る退行を検出するため）。
    auto_ok(&core, "alice", "CREATE TYPE m3 AS ENUM ('a')");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "DROP TYPE m3");
    tx_ok(&core, &mut session, &mut txn, "SAVEPOINT after_drop");
    assert_eq!(
        tx_code(
            &core,
            &mut session,
            &mut txn,
            "CREATE TABLE t3 (id BIGINT PRIMARY KEY, m m3)"
        ),
        "42704"
    );
    // 失敗後も削除後のセーブポイントへ戻って処理を再開できる。
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO after_drop");
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE TABLE t4 (id BIGINT PRIMARY KEY)",
    );
    rollback(&core, &mut session, &mut txn);
    // ROLLBACK で DROP も取り消され、確定済みの型が残る。
    auto_ok(&core, "alice", "DROP TYPE m3");
}

#[test]
fn drop_type_after_a_dependent_create_table_in_the_same_txn_is_rejected() {
    let (core, _g) = new_core("sql3547-dep");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE TYPE mood AS ENUM ('happy', 'sad', 'ok')",
    );
    tx_ok(&core, &mut session, &mut txn, MOOD_TABLE);
    assert_eq!(
        tx_code(&core, &mut session, &mut txn, "DROP TYPE mood"),
        "2BP01"
    );
    rollback(&core, &mut session, &mut txn);
}

#[test]
fn uncommitted_enum_type_is_invisible_to_other_sessions_create_table() {
    let (core, _g) = new_core("sql3547-other");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE TYPE mood AS ENUM ('happy', 'sad', 'ok')",
    );
    // 別セッション（別テナント）は確定済みカタログで解決するため、確定前の型は見えない。
    assert_eq!(
        auto_code(
            &core,
            "bob",
            "CREATE TABLE tb (id BIGINT PRIMARY KEY, m mood)"
        ),
        "42704"
    );
    rollback(&core, &mut session, &mut txn);
    assert_eq!(
        auto_code(
            &core,
            "bob",
            "CREATE TABLE tb (id BIGINT PRIMARY KEY, m mood)"
        ),
        "42704"
    );
}

#[test]
fn savepoint_rollback_then_enum_array_table_in_the_same_txn() {
    let (core, _g) = new_core("sql3547-savepoint");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE TYPE mood AS ENUM ('a', 'b')",
    );
    tx_ok(&core, &mut session, &mut txn, "SAVEPOINT sp");
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE TABLE gone (id BIGINT PRIMARY KEY, m mood)",
    );
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO sp");
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE TABLE tm (id BIGINT PRIMARY KEY, ms mood[4])",
    );
    commit(&core, &mut session, &mut txn);
    auto_ok(
        &core,
        "alice",
        "INSERT INTO tm (id, ms) VALUES (1, '{a}') USING OPERATION_ID 'op-3547-s1'",
    );
    assert_eq!(
        auto_code(&core, "alice", "SELECT id FROM gone LIMIT 1"),
        "42P01"
    );
}

/// public の表の列に SCHEMA 配下の型を使う形は、Tx 内でも autocommit と同じ `42501`（スキーマ境界をまたぐ依存。
/// D7）のまま。SCHEMA 配下の表の ENUM 列は Issue #3609 で受理した（`sql80_txn_schema_enum.rs`）。
#[test]
fn public_table_with_schema_scoped_enum_stays_denied_in_a_txn() {
    let (core, _g) = new_core("sql3547-schema");
    auto_ok(&core, "alice", "CREATE SCHEMA s");
    auto_ok(&core, "alice", "CREATE TYPE s.mood AS ENUM ('a')");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    assert_eq!(
        tx_code(
            &core,
            &mut session,
            &mut txn,
            "CREATE TABLE tp (id BIGINT PRIMARY KEY, m s.mood)"
        ),
        "42501"
    );
    rollback(&core, &mut session, &mut txn);
}

/// `search_path = public, s` で `s.mood` が確定済みでも、同じ Tx で作った
/// `public.mood` を列型に使える。型の存在確認を確定済みカタログで引くと未確定の `public.mood` を見落とし、
/// `s.mood` へ書き換わってスキーマ境界をまたぐ依存（`42501`）になる。
#[test]
fn unqualified_type_resolves_to_the_enum_created_in_the_same_txn_before_a_later_schema() {
    let (core, _g) = new_core("sql3547-path");
    let mut session = ddl_session();
    for sql in [
        "CREATE SCHEMA s",
        "CREATE TYPE s.mood AS ENUM ('a')",
        "SET search_path TO public, s",
    ] {
        core.execute_sql_in_session(&ctx("alice"), &mut session, sql)
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    }
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE TYPE public.mood AS ENUM ('b')",
    );
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE TABLE public.t3547 (id BIGINT PRIMARY KEY, m mood)",
    );
    commit(&core, &mut session, &mut txn);
    // 列型は public.mood（語彙 'b'）。s.mood（語彙 'a'）ではない。
    auto_ok(
        &core,
        "alice",
        "INSERT INTO t3547 (id, m) VALUES (1, 'b') USING OPERATION_ID 'op-3547-p1'",
    );
    assert_eq!(
        auto_code(
            &core,
            "alice",
            "INSERT INTO t3547 (id, m) VALUES (2, 'a') USING OPERATION_ID 'op-3547-p2'"
        ),
        "22P02"
    );
}

/// 拡張クエリでも同じ。Parse は確定済みカタログで `mood` を `s.mood` に解決するが、
/// 同じ Tx で `public.mood` を作ったあとの Bind 前の再解決（`refresh_prepared_in_txn`）が共有 write txn を
/// 参照し、列型を `public.mood` にする（簡易クエリと同じ結果）。
#[test]
fn extended_query_resolves_the_enum_created_in_the_same_txn_before_a_later_schema() {
    let (core, _g) = new_core("sql3547-ext-path");
    let mut session = ddl_session();
    for sql in [
        "CREATE SCHEMA s",
        "CREATE TYPE s.mood AS ENUM ('a')",
        "SET search_path TO public, s",
    ] {
        core.execute_sql_in_session(&ctx("alice"), &mut session, sql)
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    }
    assert!(session.bind_resolution_tenant("alice"));
    let prepared = std::sync::Arc::new(
        core.parse_sql_prepared_with_declared_in_session(
            &session,
            "CREATE TABLE public.t3547x (id BIGINT PRIMARY KEY, m mood)",
            &[],
        )
        .unwrap_or_else(|e| panic!("parse {} {e}", e.wire_code())),
    );
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE TYPE public.mood AS ENUM ('b')",
    );
    let refreshed = core
        .refresh_prepared_in_txn(&session, &txn, &prepared)
        .unwrap_or_else(|e| panic!("refresh {} {e}", e.wire_code()));
    let parsed = core
        .bind_refreshed_in_txn(&session, &txn, &refreshed, &[])
        .unwrap_or_else(|e| panic!("bind {} {e}", e.wire_code()));
    core.execute_parsed_in_txn(&ctx("alice"), &mut session, &mut txn, &parsed)
        .unwrap_or_else(|e| panic!("execute {} {e}", e.wire_code()));
    commit(&core, &mut session, &mut txn);
    auto_ok(
        &core,
        "alice",
        "INSERT INTO t3547x (id, m) VALUES (1, 'b') USING OPERATION_ID 'op-3547-x1'",
    );
    assert_eq!(
        auto_code(
            &core,
            "alice",
            "INSERT INTO t3547x (id, m) VALUES (2, 'a') USING OPERATION_ID 'op-3547-x2'"
        ),
        "22P02"
    );
}
/// 公開 `bind_prepared_in_txn`（再解決を内部で行う入口）も、同じ Tx で作った
/// `public.mood` を列型に解決する（`refresh_prepared_in_txn` と同じ読み取り源の選択）。
#[test]
fn bind_prepared_in_txn_resolves_the_enum_created_in_the_same_txn() {
    let (core, _g) = new_core("sql3547-bind-path");
    let mut session = ddl_session();
    for sql in [
        "CREATE SCHEMA s",
        "CREATE TYPE s.mood AS ENUM ('a')",
        "SET search_path TO public, s",
    ] {
        core.execute_sql_in_session(&ctx("alice"), &mut session, sql)
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    }
    assert!(session.bind_resolution_tenant("alice"));
    let prepared = core
        .parse_sql_prepared_with_declared_in_session(
            &session,
            "CREATE TABLE public.t3547b (id BIGINT PRIMARY KEY, m mood)",
            &[],
        )
        .unwrap_or_else(|e| panic!("parse {} {e}", e.wire_code()));
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE TYPE public.mood AS ENUM ('b')",
    );
    let parsed = core
        .bind_prepared_in_txn(&session, &txn, &prepared, &[])
        .unwrap_or_else(|e| panic!("bind {} {e}", e.wire_code()));
    core.execute_parsed_in_txn(&ctx("alice"), &mut session, &mut txn, &parsed)
        .unwrap_or_else(|e| panic!("execute {} {e}", e.wire_code()));
    commit(&core, &mut session, &mut txn);
    auto_ok(
        &core,
        "alice",
        "INSERT INTO t3547b (id, m) VALUES (1, 'b') USING OPERATION_ID 'op-3547-b1'",
    );
}

/// Issue #3547（codex P2）: `CREATE TABLE AS` の Bind は共有 write txn を名前解決に使わず、確定済み
/// カタログで解決する。確定済みの `s.src` と `search_path = s` があり、Tx 内で `s` を改名した後でも、
/// Parse・Bind ともに成功し、実行は SCHEMA DDL 後の実行ゲート（`0A000`）に到達する（共有 write txn で
/// 解決すると path 上の `s` が見つからず `42P01` になる）。
// intentional: docs/design/explicit-transaction.md
#[test]
fn bind_prepared_in_txn_keeps_ctas_on_the_committed_catalog() {
    let (core, _g) = new_core("sql3547-ctas-bind");
    let mut session = ddl_session();
    assert!(session.bind_resolution_tenant("alice"));
    for sql in [
        "CREATE SCHEMA s",
        "CREATE TABLE s.src (id BIGINT PRIMARY KEY)",
        "SET search_path TO s",
    ] {
        core.execute_sql_in_session(&ctx("alice"), &mut session, sql)
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    }
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "ALTER SCHEMA s RENAME TO s2");
    let prepared = core
        .parse_sql_prepared_with_declared_in_session(
            &session,
            "CREATE TABLE public.dst3547 AS SELECT id FROM src",
            &[],
        )
        .unwrap_or_else(|e| panic!("parse {}: {e}", e.wire_code()));
    let parsed = core
        .bind_prepared_in_txn(&session, &txn, &prepared, &[])
        .unwrap_or_else(|e| panic!("bind {}: {e}", e.wire_code()));
    let err = core
        .execute_parsed_in_txn(&ctx("alice"), &mut session, &mut txn, &parsed)
        .expect_err("execute after schema DDL");
    assert_eq!(err.wire_code(), "0A000");
}

/// Issue #3547（codex P1）: 簡易クエリの `CREATE TABLE AS` も共有 write txn を名前解決に使わず、確定済み
/// カタログで解決する。確定済みの `s.src` と `search_path = s` があり、Tx 内で `s` を改名した後でも、
/// 内側の SELECT の `src` は確定済みカタログで解決され、SCHEMA DDL 後の実行ゲート（`0A000`）に到達する
/// （共有 write txn で解決すると path 上の `s` が見つからず `42P01` になる）。
// intentional: docs/design/explicit-transaction.md
#[test]
fn simple_query_ctas_after_schema_rename_resolves_on_the_committed_catalog() {
    let (core, _g) = new_core("sql3547-ctas-simple");
    let mut session = ddl_session();
    for sql in [
        "CREATE SCHEMA s",
        "CREATE TABLE s.src (id BIGINT PRIMARY KEY)",
        "SET search_path TO s",
    ] {
        core.execute_sql_in_session(&ctx("alice"), &mut session, sql)
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    }
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "ALTER SCHEMA s RENAME TO s2");
    assert_eq!(
        tx_code(
            &core,
            &mut session,
            &mut txn,
            "CREATE TABLE public.dst3547 AS SELECT id FROM src",
        ),
        "0A000"
    );
    rollback(&core, &mut session, &mut txn);
}

/// Issue #3547（codex P1）: 確定済みの `s.mood` と `search_path = s` があり、Tx 内で `s` を改名した後の
/// `CREATE TABLE`（未修飾の ENUM 型）は、共有 write txn ではなく確定済みカタログで型を解決する。
/// 解決は成功し、実行は SCHEMA DDL 後の実行ゲート（`0A000`）に到達する（`42704` に回帰しない）。
// intentional: docs/design/explicit-transaction.md
#[test]
fn create_table_enum_after_schema_rename_reaches_the_schema_ddl_gate() {
    let (core, _g) = new_core("sql3547-enum-rename");
    let mut session = ddl_session();
    for sql in [
        "CREATE SCHEMA s",
        "CREATE TYPE s.mood AS ENUM ('a', 'b')",
        "SET search_path TO s",
    ] {
        core.execute_sql_in_session(&ctx("alice"), &mut session, sql)
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    }
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "ALTER SCHEMA s RENAME TO s2");
    assert_eq!(
        tx_code(
            &core,
            &mut session,
            &mut txn,
            "CREATE TABLE public.t3547r (id BIGINT PRIMARY KEY, m mood)",
        ),
        "0A000"
    );
    rollback(&core, &mut session, &mut txn);
}

/// Describe（`describe_prepared_in_txn`）に、Bind 前の再解決を経ていない元の準備済み文を渡しても、
/// 同じ Tx で作った `public.mood` を共有 write txn から解決して成功し（結果列なし）、続く Bind・Execute も通る。
/// CREATE TABLE は結果列を持たないため、`s.mood` と `public.mood` のどちらを選んでも Describe の戻り値は同じ。
/// 選択そのものは Bind 側のテスト（`bind_prepared_in_txn_resolves_the_enum_created_in_the_same_txn`）と、
/// 権限の再検査結果で固定する単体テスト（`core::schema_acl_tests::explicit_txn_describe_resolves_enum_type_on_the_same_source_as_bind`）が固定する。
#[test]
fn describe_prepared_in_txn_accepts_the_original_prepared_statement_after_same_txn_type() {
    let (core, _g) = new_core("sql3547-describe-path");
    let mut session = ddl_session();
    for sql in [
        "CREATE SCHEMA s",
        "CREATE TYPE s.mood AS ENUM ('a')",
        "SET search_path TO public, s",
    ] {
        core.execute_sql_in_session(&ctx("alice"), &mut session, sql)
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    }
    assert!(session.bind_resolution_tenant("alice"));
    let prepared = core
        .parse_sql_prepared_with_declared_in_session(
            &session,
            "CREATE TABLE public.t3547d (id BIGINT PRIMARY KEY, m mood)",
            &[],
        )
        .unwrap_or_else(|e| panic!("parse {} {e}", e.wire_code()));
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE TYPE public.mood AS ENUM ('b')",
    );
    let columns = core
        .describe_prepared_in_txn(&session, &txn, &prepared)
        .unwrap_or_else(|e| panic!("describe {} {e}", e.wire_code()));
    assert!(columns.is_none_or(|c| c.is_empty()));
    let parsed = core
        .bind_prepared_in_txn(&session, &txn, &prepared, &[])
        .unwrap_or_else(|e| panic!("bind {} {e}", e.wire_code()));
    core.execute_parsed_in_txn(&ctx("alice"), &mut session, &mut txn, &parsed)
        .unwrap_or_else(|e| panic!("execute {} {e}", e.wire_code()));
    commit(&core, &mut session, &mut txn);
    auto_ok(
        &core,
        "alice",
        "INSERT INTO t3547d (id, m) VALUES (1, 'b') USING OPERATION_ID 'op-3547-d1'",
    );
}

/// 同じ未修飾の型名は `CREATE TABLE` の列型と `DROP TYPE` で同じ型に解決される。
/// 確定済みの `s.mood` と `search_path = public, s` があり、同じ Tx で作った `public.mood` を列型に使った後の
/// `DROP TYPE mood` は、`s.mood` ではなく `public.mood` に解決され、
/// 依存列があるため `2BP01` になる。
#[test]
fn drop_type_resolves_the_same_type_as_create_table_in_the_same_txn() {
    let (core, _g) = new_core("sql3547-drop-type-path");
    let mut session = ddl_session();
    for sql in [
        "CREATE SCHEMA s",
        "CREATE TYPE s.mood AS ENUM ('a')",
        "SET search_path TO public, s",
    ] {
        core.execute_sql_in_session(&ctx("alice"), &mut session, sql)
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    }
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE TYPE public.mood AS ENUM ('b')",
    );
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE TABLE public.t3547g (id BIGINT PRIMARY KEY, m mood)",
    );
    assert_eq!(
        tx_code(&core, &mut session, &mut txn, "DROP TYPE mood"),
        "2BP01"
    );
    rollback(&core, &mut session, &mut txn);
}
// ---------------------------------------------------------------------------
// 同じ Tx で作った ENUM 型を ALTER TABLE ... ADD COLUMN の列型に使う（Issue #3621・SQL-80）
// ---------------------------------------------------------------------------

/// `ADD COLUMN` の対象になる確定済みの表（`CREATE TYPE` と同じ Tx で列を足す形の前提）。
const CREATE_TA: &str = "CREATE TABLE ta (id BIGINT PRIMARY KEY)";

/// `ta` の `id` 行の (m, ms) セルを返す。
fn ta_row(core: &EngineCore, id: u64) -> (Cell, Cell) {
    let r = core
        .execute_sql(
            &ctx("alice"),
            &format!("SELECT m, ms FROM ta WHERE id = {id} LIMIT 10"),
        )
        .expect("select ta");
    assert_eq!(r.rows.len(), 1, "id={id} は 1 行: {:?}", r.rows);
    (r.rows[0].cells[0].clone(), r.rows[0].cells[1].clone())
}

#[test]
fn enum_type_created_in_the_same_txn_is_usable_in_add_column() {
    let (core, _g) = new_core("sql3621-use");
    auto_ok(&core, "alice", CREATE_TA);
    auto_ok(
        &core,
        "alice",
        "INSERT INTO ta (id) VALUES (1) USING OPERATION_ID 'op-3621-0'",
    );
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE TYPE mood AS ENUM ('happy', 'sad', 'ok')",
    );
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER TABLE ta ADD COLUMN m mood DEFAULT 'ok'",
    );
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER TABLE ta ADD COLUMN ms mood[4]",
    );
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "INSERT INTO ta (id, m, ms) VALUES (2, 'happy', '{sad,ok}') USING OPERATION_ID 'op-3621-1'",
    );
    commit(&core, &mut session, &mut txn);

    // 既存行は DEFAULT で補完され、配列は NULL。新しい行は指定した値と配列の全要素・順序を持つ。
    assert_eq!(ta_row(&core, 1), (Cell::Text("ok".to_string()), Cell::Null));
    assert_eq!(
        ta_row(&core, 2),
        (Cell::Text("happy".to_string()), enum_array(&["sad", "ok"]))
    );
    assert_eq!(
        auto_code(
            &core,
            "alice",
            "INSERT INTO ta (id, m) VALUES (3, 'nope') USING OPERATION_ID 'op-3621-2'"
        ),
        "22P02"
    );
    assert_eq!(auto_code(&core, "alice", "DROP TYPE mood"), "2BP01");
}

#[test]
fn enum_array_without_length_and_multiple_actions_in_the_same_txn_are_usable() {
    let (core, _g) = new_core("sql3621-multi");
    auto_ok(&core, "alice", CREATE_TA);
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE TYPE mood AS ENUM ('happy', 'sad')",
    );
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER TABLE ta ADD COLUMN m mood, ADD COLUMN ms mood[]",
    );
    commit(&core, &mut session, &mut txn);
    auto_ok(
        &core,
        "alice",
        "INSERT INTO ta (id, m, ms) VALUES (1, 'sad', '{happy}') USING OPERATION_ID 'op-3621-m1'",
    );
}

#[test]
fn out_of_vocabulary_default_for_a_same_txn_enum_is_rejected_like_autocommit() {
    let (core, _g) = new_core("sql3621-default");
    auto_ok(&core, "alice", CREATE_TA);
    auto_ok(&core, "alice", "CREATE TYPE cm AS ENUM ('a')");
    let expected = auto_code(
        &core,
        "alice",
        "ALTER TABLE ta ADD COLUMN m cm DEFAULT 'zz'",
    );
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE TYPE mood AS ENUM ('a')",
    );
    assert_eq!(
        tx_code(
            &core,
            &mut session,
            &mut txn,
            "ALTER TABLE ta ADD COLUMN m mood DEFAULT 'zz'"
        ),
        expected
    );
    rollback(&core, &mut session, &mut txn);
}

#[test]
fn rollback_leaves_neither_the_enum_type_nor_the_added_column() {
    let (core, _g) = new_core("sql3621-rollback");
    auto_ok(&core, "alice", CREATE_TA);
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE TYPE mood AS ENUM ('happy', 'sad')",
    );
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER TABLE ta ADD COLUMN m mood DEFAULT 'sad', ADD COLUMN ms mood[]",
    );
    rollback(&core, &mut session, &mut txn);
    assert_eq!(
        auto_code(&core, "alice", "SELECT m FROM ta LIMIT 1"),
        "42703"
    );
    assert_eq!(auto_code(&core, "alice", "DROP TYPE mood"), "42704");
    auto_ok(&core, "alice", "CREATE TYPE mood AS ENUM ('x')");
}

#[test]
fn savepoint_rollback_undoes_the_added_column_and_optionally_the_type() {
    let (core, _g) = new_core("sql3621-savepoint");
    auto_ok(&core, "alice", CREATE_TA);
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "SAVEPOINT before_type");
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE TYPE mood AS ENUM ('a', 'b')",
    );
    tx_ok(&core, &mut session, &mut txn, "SAVEPOINT after_type");
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER TABLE ta ADD COLUMN m mood",
    );
    // 型の作成後・列の追加前へ戻ると列だけが消え、同じ名前・同じ型で列を足し直せる。
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO after_type");
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER TABLE ta ADD COLUMN m mood",
    );
    // 型の作成前へ戻ると型も列も残らない。
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO before_type");
    assert_eq!(
        tx_code(
            &core,
            &mut session,
            &mut txn,
            "ALTER TABLE ta ADD COLUMN m3 mood"
        ),
        "42704"
    );
    rollback(&core, &mut session, &mut txn);
    assert_eq!(auto_code(&core, "alice", "DROP TYPE mood"), "42704");
}

#[test]
fn enum_type_dropped_in_the_same_txn_cannot_be_used_by_add_column() {
    let (core, _g) = new_core("sql3621-dropped");
    auto_ok(&core, "alice", CREATE_TA);
    // 型は事前に確定させる（確定済みカタログで解決する退行を検出するため）。
    auto_ok(&core, "alice", "CREATE TYPE m3 AS ENUM ('a')");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "DROP TYPE m3");
    tx_ok(&core, &mut session, &mut txn, "SAVEPOINT after_drop");
    assert_eq!(
        tx_code(
            &core,
            &mut session,
            &mut txn,
            "ALTER TABLE ta ADD COLUMN m m3"
        ),
        "42704"
    );
    // 失敗後も削除後のセーブポイントへ戻って処理を再開できる。
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO after_drop");
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER TABLE ta ADD COLUMN n BIGINT",
    );
    rollback(&core, &mut session, &mut txn);
    auto_ok(&core, "alice", "DROP TYPE m3");
}

#[test]
fn drop_type_after_a_dependent_add_column_in_the_same_txn_is_rejected() {
    let (core, _g) = new_core("sql3621-dep");
    auto_ok(&core, "alice", CREATE_TA);
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE TYPE mood AS ENUM ('a')",
    );
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER TABLE ta ADD COLUMN m mood",
    );
    assert_eq!(
        tx_code(&core, &mut session, &mut txn, "DROP TYPE mood"),
        "2BP01"
    );
    rollback(&core, &mut session, &mut txn);
}

#[test]
fn uncommitted_enum_type_is_invisible_to_other_sessions_add_column() {
    let (core, _g) = new_core("sql3621-other");
    auto_ok(&core, "bob", CREATE_TA);
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE TYPE mood AS ENUM ('a')",
    );
    assert_eq!(
        auto_code(&core, "bob", "ALTER TABLE ta ADD COLUMN m mood"),
        "42704"
    );
    rollback(&core, &mut session, &mut txn);
}

/// `search_path = public, s` で `s.mood` が確定済みでも、同じ Tx で作った `public.mood` を ADD COLUMN の
/// 列型に使える（`CREATE TABLE` と同じ読み取り源。確定済みカタログで引くと `s.mood` へ書き換わる）。
#[test]
fn add_column_resolves_the_enum_created_in_the_same_txn_before_a_later_schema() {
    let (core, _g) = new_core("sql3621-path");
    let mut session = ddl_session();
    for sql in [
        "CREATE SCHEMA s",
        "CREATE TYPE s.mood AS ENUM ('a')",
        CREATE_TA,
        "SET search_path TO public, s",
    ] {
        core.execute_sql_in_session(&ctx("alice"), &mut session, sql)
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    }
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE TYPE public.mood AS ENUM ('b')",
    );
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER TABLE ta ADD COLUMN m mood",
    );
    commit(&core, &mut session, &mut txn);
    auto_ok(
        &core,
        "alice",
        "INSERT INTO ta (id, m) VALUES (1, 'b') USING OPERATION_ID 'op-3621-p1'",
    );
    assert_eq!(
        auto_code(
            &core,
            "alice",
            "INSERT INTO ta (id, m) VALUES (2, 'a') USING OPERATION_ID 'op-3621-p2'"
        ),
        "22P02"
    );
}

/// 組み込み型名の `ALTER COLUMN TYPE` と混在する文も受理され、`ADD COLUMN` の `mood` は同じ Tx で作った
/// `public.mood` へ解決される（確定済みの `s.mood` へ書き換わらない。解決源を文単位でなく型名の位置ごとに選ぶ。
/// Issue #3621・#4370）。
#[test]
fn add_column_mixed_with_builtin_alter_type_is_not_rewritten_to_a_later_schema_type() {
    let (core, _g) = new_core("sql3621-mixed");
    let mut session = ddl_session();
    for sql in [
        "CREATE SCHEMA s",
        "CREATE TYPE s.mood AS ENUM ('a')",
        "CREATE TABLE ta (id BIGINT PRIMARY KEY, v INT)",
        "SET search_path TO public, s",
    ] {
        core.execute_sql_in_session(&ctx("alice"), &mut session, sql)
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    }
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE TYPE public.mood AS ENUM ('b')",
    );
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER TABLE ta ADD COLUMN m mood, ALTER COLUMN v TYPE BIGINT",
    );
    commit(&core, &mut session, &mut txn);
    auto_ok(
        &core,
        "alice",
        "INSERT INTO ta (id, m, v) VALUES (1, 'b', 5000000000) USING OPERATION_ID 'op-4370-p1'",
    );
    assert_eq!(
        auto_code(
            &core,
            "alice",
            "INSERT INTO ta (id, m) VALUES (2, 'a') USING OPERATION_ID 'op-4370-p2'"
        ),
        "22P02"
    );
}

/// 複数アクションの `ALTER COLUMN c TYPE <ENUM>` も、同じ Tx で作った型で解決される（単独形と同じ
/// `42804`）。同じ Tx で `DROP` した型は `42704`（Issue #4370）。
#[test]
fn multi_action_alter_type_resolves_enum_from_the_same_txn() {
    let (core, _g) = new_core("sql4370-enum");
    let mut session = ddl_session();
    core.execute_sql_in_session(
        &ctx("alice"),
        &mut session,
        "CREATE TABLE ta (id BIGINT PRIMARY KEY, c TEXT)",
    )
    .expect("create");
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE TYPE public.mood AS ENUM ('b')",
    );
    let e = tx(
        &core,
        &mut session,
        &mut txn,
        "ALTER TABLE ta ADD COLUMN x INT, ALTER COLUMN c TYPE mood",
    )
    .expect_err("text to enum");
    assert_eq!(e.wire_code(), "42804", "{e}");
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE TYPE public.mood2 AS ENUM ('b')",
    );
    tx_ok(&core, &mut session, &mut txn, "DROP TYPE public.mood2");
    let e = tx(
        &core,
        &mut session,
        &mut txn,
        "ALTER TABLE ta ADD COLUMN x INT, ALTER COLUMN c TYPE mood2",
    )
    .expect_err("dropped type");
    assert_eq!(e.wire_code(), "42704", "{e}");
}

/// 拡張クエリ（Describe と Bind 前の再解決）でも ADD COLUMN は同じ Tx で作った `public.mood` を使う。
#[test]
fn extended_query_add_column_resolves_the_enum_created_in_the_same_txn() {
    let (core, _g) = new_core("sql3621-ext-path");
    let mut session = ddl_session();
    for sql in [
        "CREATE SCHEMA s",
        "CREATE TYPE s.mood AS ENUM ('a')",
        CREATE_TA,
        "SET search_path TO public, s",
    ] {
        core.execute_sql_in_session(&ctx("alice"), &mut session, sql)
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    }
    assert!(session.bind_resolution_tenant("alice"));
    let prepared = std::sync::Arc::new(
        core.parse_sql_prepared_with_declared_in_session(
            &session,
            "ALTER TABLE ta ADD COLUMN m mood",
            &[],
        )
        .unwrap_or_else(|e| panic!("parse {} {e}", e.wire_code())),
    );
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE TYPE public.mood AS ENUM ('b')",
    );
    let columns = core
        .describe_prepared_in_txn(&session, &txn, &prepared)
        .unwrap_or_else(|e| panic!("describe {} {e}", e.wire_code()));
    assert!(columns.is_none_or(|c| c.is_empty()));
    let refreshed = core
        .refresh_prepared_in_txn(&session, &txn, &prepared)
        .unwrap_or_else(|e| panic!("refresh {} {e}", e.wire_code()));
    let parsed = core
        .bind_refreshed_in_txn(&session, &txn, &refreshed, &[])
        .unwrap_or_else(|e| panic!("bind {} {e}", e.wire_code()));
    core.execute_parsed_in_txn(&ctx("alice"), &mut session, &mut txn, &parsed)
        .unwrap_or_else(|e| panic!("execute {} {e}", e.wire_code()));
    commit(&core, &mut session, &mut txn);
    auto_ok(
        &core,
        "alice",
        "INSERT INTO ta (id, m) VALUES (1, 'b') USING OPERATION_ID 'op-3621-x1'",
    );
    assert_eq!(
        auto_code(
            &core,
            "alice",
            "INSERT INTO ta (id, m) VALUES (2, 'a') USING OPERATION_ID 'op-3621-x2'"
        ),
        "22P02"
    );
}
