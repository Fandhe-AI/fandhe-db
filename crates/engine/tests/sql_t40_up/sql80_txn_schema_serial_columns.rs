//! 明示トランザクション内の SCHEMA 配下の表の `CREATE TABLE` の SERIAL 系・IDENTITY 列（SQL-80・SQL-31・
//! TABLE-24・TABLE-27・TASK-349 のポインタ、Issue #3608。設計記録: `docs/design/explicit-transaction.md`
//! 「#3608 の実装記録」）の結合テスト。
//!
//! 暗黙 SEQUENCE は表と同じ SCHEMA の内部キー（`#<id>.<name>`）で、表と同じ共有 write txn に積まれる。COMMIT で
//! 一括確定し、ROLLBACK・作成前の savepoint への `ROLLBACK TO` では表も SEQUENCE も残らない。名前解決（未修飾の
//! SEQUENCE 文字列引数が同じ Tx で作った SCHEMA 配下の SEQUENCE へ解決され、同名の `public` の SEQUENCE を変えない。P0）、
//! テナント境界、エラー文言に内部 ID を含めないことも固定する。public の表の同等の試験は
//! `sql80_txn_serial_columns.rs`（Issue #3553）で、同じ流儀・同じ matrix の軸で書く。

use engine::core::EngineCore;
use engine::interrupt::install_fire_after_checks;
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
        EngineCore::from_storage(storage, Box::new(CpuScalarProvider))
            .with_write_lock_wait(std::time::Duration::from_millis(150)),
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

fn auto(core: &EngineCore, tenant: &str, sql: &str) -> Result<SqlOutcome, SqlSurfaceError> {
    core.execute_sql_in_session(&ctx(tenant), &mut ddl_session(), sql)
}

fn auto_ok(core: &EngineCore, tenant: &str, sql: &str) {
    auto(core, tenant, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
}

fn auto_code(core: &EngineCore, tenant: &str, sql: &str) -> &'static str {
    auto(core, tenant, sql).expect_err(sql).wire_code()
}

const CREATE_ST: &str = "CREATE TABLE s.t (id BIGSERIAL PRIMARY KEY, body TEXT)";

fn ins_st(body: &str) -> String {
    format!("INSERT INTO s.t (body) VALUES ('{body}')")
}

fn int_cell(cell: Option<&Cell>) -> i64 {
    match cell {
        Some(Cell::SignedInteger(v)) => *v,
        Some(Cell::Integer(v)) => i64::try_from(*v).expect("fits"),
        other => panic!("integer cell expected, got {other:?}"),
    }
}

/// `SELECT id FROM <table>` の `id` 列を昇順で返す。
fn ids_of(core: &EngineCore, tenant: &str, table: &str) -> Vec<i64> {
    let r = core
        .execute_sql(&ctx(tenant), &format!("SELECT id FROM {table} LIMIT 1000"))
        .unwrap_or_else(|e| panic!("select {table}: {e:?}"));
    let mut v: Vec<i64> = r
        .rows
        .iter()
        .map(|row| int_cell(row.cells.first()))
        .collect();
    v.sort_unstable();
    v
}

/// `SELECT id, n FROM <table>` の `n` を id 昇順で返す。
fn column_n(core: &EngineCore, tenant: &str, table: &str) -> Vec<i64> {
    let r = core
        .execute_sql(
            &ctx(tenant),
            &format!("SELECT id, n FROM {table} LIMIT 1000"),
        )
        .unwrap_or_else(|e| panic!("select {table}: {e:?}"));
    let mut rows: Vec<(i64, i64)> = r
        .rows
        .iter()
        .map(|row| (int_cell(row.cells.first()), int_cell(row.cells.get(1))))
        .collect();
    rows.sort_unstable();
    rows.into_iter().map(|(_, n)| n).collect()
}

fn seq_present(core: &EngineCore, name: &str) -> bool {
    match auto_code(core, "alice", &format!("DROP SEQUENCE {name}")) {
        "2BP01" => true,
        "42P01" => false,
        other => panic!("{name}: unexpected code {other}"),
    }
}

fn table_present(core: &EngineCore, name: &str) -> bool {
    match auto(core, "alice", &format!("SELECT id FROM {name} LIMIT 1")) {
        Ok(_) => true,
        Err(e) => {
            assert_eq!(e.wire_code(), "42P01", "{name}");
            false
        }
    }
}

#[test]
fn serial_table_in_schema_created_in_tx_keeps_numbering_after_commit() {
    let (core, _g) = new_core("sql3608-commit");
    auto_ok(&core, "alice", "CREATE SCHEMA s");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, CREATE_ST);
    tx_ok(&core, &mut session, &mut txn, &ins_st("a"));
    tx_ok(&core, &mut session, &mut txn, &ins_st("b"));
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(ids_of(&core, "alice", "s.t"), vec![1, 2]);
    auto_ok(&core, "alice", &ins_st("c"));
    assert_eq!(ids_of(&core, "alice", "s.t"), vec![1, 2, 3]);
    // 暗黙 SEQUENCE は表に依存している（単独の DROP は依存で `2BP01`）。
    assert_eq!(
        auto_code(&core, "alice", "DROP SEQUENCE s.t_id_seq"),
        "2BP01"
    );
    // public に同名の SEQUENCE は作られていない。
    assert_eq!(
        auto_code(&core, "alice", "DROP SEQUENCE public.t_id_seq"),
        "42P01"
    );
}

#[test]
fn serial_and_identity_column_kinds_are_accepted_in_a_schema() {
    let (core, _g) = new_core("sql3608-kinds");
    auto_ok(&core, "alice", "CREATE SCHEMA s");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    for sql in [
        "CREATE TABLE s.k1 (id BIGINT PRIMARY KEY, n SMALLSERIAL)",
        "CREATE TABLE s.k2 (id BIGINT PRIMARY KEY, n SERIAL)",
        "CREATE TABLE s.k3 (id BIGINT PRIMARY KEY, n INTEGER GENERATED ALWAYS AS IDENTITY)",
        "CREATE TABLE s.k4 (id BIGINT PRIMARY KEY, n BIGINT GENERATED BY DEFAULT AS IDENTITY (START WITH 100 INCREMENT BY 10))",
    ] {
        tx_ok(&core, &mut session, &mut txn, sql);
    }
    for (i, t) in ["k1", "k2", "k3", "k4"].iter().enumerate() {
        for id in 1..=2 {
            tx_ok(
                &core,
                &mut session,
                &mut txn,
                &format!("INSERT INTO s.{t} (id) VALUES ({id}) USING OPERATION_ID 'op-{i}-{id}'"),
            );
        }
    }
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(column_n(&core, "alice", "s.k1"), vec![1, 2]);
    assert_eq!(column_n(&core, "alice", "s.k2"), vec![1, 2]);
    assert_eq!(column_n(&core, "alice", "s.k3"), vec![1, 2]);
    assert_eq!(column_n(&core, "alice", "s.k4"), vec![100, 110]);
}

#[test]
fn identity_always_rejects_explicit_values_in_a_schema_table() {
    let (core, _g) = new_core("sql3608-always");
    auto_ok(&core, "alice", "CREATE SCHEMA s");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE TABLE s.g (id BIGINT PRIMARY KEY, n INTEGER GENERATED ALWAYS AS IDENTITY)",
    );
    assert_eq!(
        tx_code(
            &core,
            &mut session,
            &mut txn,
            "INSERT INTO s.g (id, n) VALUES (1, 5) USING OPERATION_ID 'op-g'"
        ),
        "428C9"
    );
}

#[test]
fn unqualified_create_via_search_path_and_parent_child_serial_tables() {
    let (core, _g) = new_core("sql3608-search-path");
    auto_ok(&core, "alice", "CREATE SCHEMA s");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "SET search_path TO s, public",
    );
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE TABLE par (id BIGSERIAL PRIMARY KEY, body TEXT)",
    );
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE TABLE kid (id BIGSERIAL PRIMARY KEY, pid BIGINT REFERENCES s.par)",
    );
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "INSERT INTO par (body) VALUES ('p')",
    );
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "INSERT INTO kid (pid) VALUES (1)",
    );
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(ids_of(&core, "alice", "s.par"), vec![1]);
    assert_eq!(ids_of(&core, "alice", "s.kid"), vec![1]);
    assert!(seq_present(&core, "s.par_id_seq"));
    assert!(seq_present(&core, "s.kid_id_seq"));
}

#[test]
fn rollback_leaves_neither_table_nor_sequence_and_recreate_restarts() {
    let (core, _g) = new_core("sql3608-rollback");
    auto_ok(&core, "alice", "CREATE SCHEMA s");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, CREATE_ST);
    tx_ok(&core, &mut session, &mut txn, &ins_st("a"));
    tx_ok(&core, &mut session, &mut txn, &ins_st("b"));
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    assert!(!table_present(&core, "s.t"));
    assert!(!seq_present(&core, "s.t_id_seq"));
    // 孤児の SEQUENCE が SCHEMA に残らないため、SCHEMA を RESTRICT で消せる。
    auto_ok(&core, "alice", "DROP SCHEMA s");

    auto_ok(&core, "alice", "CREATE SCHEMA s");
    auto_ok(&core, "alice", CREATE_ST);
    auto_ok(&core, "alice", &ins_st("x"));
    assert_eq!(ids_of(&core, "alice", "s.t"), vec![1]);
    assert!(!seq_present(&core, "s.t_id_seq1"));
    auto_ok(&core, "alice", "DROP TABLE s.t");

    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, CREATE_ST);
    tx_ok(&core, &mut session, &mut txn, &ins_st("y"));
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(ids_of(&core, "alice", "s.t"), vec![1]);
    assert!(!seq_present(&core, "s.t_id_seq1"));
}

#[test]
fn rollback_to_savepoint_before_create_discards_the_implicit_sequence() {
    let (core, _g) = new_core("sql3608-savepoint");
    auto_ok(&core, "alice", "CREATE SCHEMA s");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "SAVEPOINT a");
    tx_ok(&core, &mut session, &mut txn, CREATE_ST);
    tx_ok(&core, &mut session, &mut txn, &ins_st("a"));
    tx_ok(&core, &mut session, &mut txn, &ins_st("b"));
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO a");
    tx_ok(&core, &mut session, &mut txn, CREATE_ST);
    tx_ok(&core, &mut session, &mut txn, &ins_st("c"));
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(ids_of(&core, "alice", "s.t"), vec![1]);
    assert!(!seq_present(&core, "s.t_id_seq1"));
}

#[test]
fn rollback_to_savepoint_taken_after_create_keeps_table_and_sequence() {
    let (core, _g) = new_core("sql3608-savepoint-after");
    auto_ok(&core, "alice", "CREATE SCHEMA s");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, CREATE_ST);
    tx_ok(&core, &mut session, &mut txn, "SAVEPOINT a");
    tx_ok(&core, &mut session, &mut txn, &ins_st("a"));
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO a");
    tx_ok(&core, &mut session, &mut txn, &ins_st("b"));
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    // 採番状態は戻らない（非トランザクショナル）。
    assert_eq!(ids_of(&core, "alice", "s.t"), vec![2]);
    assert!(seq_present(&core, "s.t_id_seq"));
}

#[test]
fn recreate_avoids_a_sequence_name_already_taken_in_the_schema() {
    let (core, _g) = new_core("sql3608-collision");
    auto_ok(&core, "alice", "CREATE SCHEMA s");
    auto_ok(&core, "alice", "CREATE SEQUENCE s.t_id_seq");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, CREATE_ST);
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, CREATE_ST);
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(
        auto_code(&core, "alice", "DROP SEQUENCE s.t_id_seq1"),
        "2BP01",
        "the implicit sequence is named with a collision number and owned by the table"
    );
    auto_ok(&core, "alice", "DROP SEQUENCE s.t_id_seq");
}

#[test]
fn failure_after_implicit_sequence_is_written_leaves_nothing() {
    let (core, _g) = new_core("sql3608-midway-failure");
    auto_ok(&core, "alice", "CREATE SCHEMA s");
    let mut session = ddl_session();
    let bad = |t: &str| {
        format!(
            "CREATE TABLE s.{t} (id BIGSERIAL PRIMARY KEY, pid BIGINT REFERENCES s.no_such_parent)"
        )
    };
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "SAVEPOINT sp");
    assert_eq!(tx_code(&core, &mut session, &mut txn, &bad("t")), "42P01");
    assert_eq!(txn.status(), TransactionStatus::Failed);
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO sp");
    assert_eq!(txn.status(), TransactionStatus::InTransaction);
    tx_ok(&core, &mut session, &mut txn, CREATE_ST);
    tx_ok(&core, &mut session, &mut txn, &ins_st("a"));
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(ids_of(&core, "alice", "s.t"), vec![1]);
    assert!(!seq_present(&core, "s.t_id_seq1"));

    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    assert_eq!(tx_code(&core, &mut session, &mut txn, &bad("u")), "42P01");
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    assert!(!table_present(&core, "s.u"));
    assert!(!seq_present(&core, "s.u_id_seq"));
}

#[test]
fn reused_internal_id_does_not_inherit_cursor_or_session_state() {
    let (core, _g) = new_core("sql3608-id-reuse");
    auto_ok(&core, "alice", "CREATE SCHEMA s");
    auto_ok(
        &core,
        "alice",
        "CREATE TABLE s.t (id BIGINT PRIMARY KEY, n BIGINT)",
    );
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE TABLE s.a (id BIGINT PRIMARY KEY, n BIGINT GENERATED BY DEFAULT AS IDENTITY (START WITH 100))",
    );
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "INSERT INTO s.a (id) VALUES (1) USING OPERATION_ID 'op-a1'",
    );
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");

    // 再利用された内部 ID の SEQUENCE は START から始まる。
    auto_ok(&core, "alice", "CREATE SEQUENCE s.b START 7");
    auto_ok(
        &core,
        "alice",
        "INSERT INTO s.t (id, n) VALUES (1, nextval('s.b')) USING OPERATION_ID 'op-b1'",
    );
    assert_eq!(column_n(&core, "alice", "s.t"), vec![7]);

    // 別セッション: ROLLBACK した暗黙 SEQUENCE の ID を再利用した `currval`/`lastval` は未採番。
    let mut s2 = ddl_session();
    let mut t2 = core.new_session_transaction();
    begin(&core, &mut s2, &mut t2);
    tx_ok(
        &core,
        &mut s2,
        &mut t2,
        "CREATE TABLE s.t2 (id BIGSERIAL PRIMARY KEY, body TEXT)",
    );
    tx_ok(
        &core,
        &mut s2,
        &mut t2,
        "INSERT INTO s.t2 (body) VALUES ('a')",
    );
    tx_ok(&core, &mut s2, &mut t2, "ROLLBACK");
    core.execute_sql_in_session(&ctx("alice"), &mut s2, "CREATE SEQUENCE s.c START 9")
        .expect("create c");
    let currval = core
        .execute_sql_in_session(
            &ctx("alice"),
            &mut s2,
            "INSERT INTO s.t (id, n) VALUES (2, currval('s.c')) USING OPERATION_ID 'op-cv'",
        )
        .expect_err("currval before nextval");
    assert_eq!(currval.wire_code(), "55000");
    let lastval = core
        .execute_sql_in_session(&ctx("alice"), &mut s2, "SELECT lastval()")
        .expect_err("lastval before nextval");
    assert_eq!(lastval.wire_code(), "55000");
}

#[test]
fn if_not_exists_on_existing_schema_table_is_a_noop() {
    let (core, _g) = new_core("sql3608-if-not-exists");
    auto_ok(&core, "alice", "CREATE SCHEMA s");
    auto_ok(&core, "alice", CREATE_ST);
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE TABLE IF NOT EXISTS s.t (id BIGSERIAL PRIMARY KEY, body TEXT)",
    );
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert!(!seq_present(&core, "s.t_id_seq1"));
}

#[test]
fn precheck_failure_allows_rollback_to_savepoint() {
    let (core, _g) = new_core("sql3608-precheck");
    auto_ok(&core, "alice", "CREATE SCHEMA s");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "SAVEPOINT sp");
    assert_eq!(
        tx_code(
            &core,
            &mut session,
            &mut txn,
            "CREATE TABLE s.bad (id BIGINT PRIMARY KEY, n INTEGER GENERATED ALWAYS AS IDENTITY (INCREMENT BY 0))"
        ),
        "22023"
    );
    assert_eq!(txn.status(), TransactionStatus::Failed);
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO sp");
    assert_eq!(txn.status(), TransactionStatus::InTransaction);
    tx_ok(&core, &mut session, &mut txn, CREATE_ST);
    tx_ok(&core, &mut session, &mut txn, &ins_st("a"));
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(ids_of(&core, "alice", "s.t"), vec![1]);
}

#[test]
fn three_tenants_do_not_affect_each_other() {
    let (core, _g) = new_core("sql3608-tenants");
    for tenant in ["alice", "bob", "carol"] {
        auto_ok(&core, tenant, "CREATE SCHEMA s");
    }
    auto_ok(
        &core,
        "carol",
        "CREATE TABLE s.cs (id BIGSERIAL PRIMARY KEY, body TEXT)",
    );
    for b in ["c1", "c2"] {
        auto_ok(
            &core,
            "carol",
            &format!("INSERT INTO s.cs (body) VALUES ('{b}')"),
        );
    }
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, CREATE_ST);
    tx_ok(&core, &mut session, &mut txn, &ins_st("a1"));
    // 未確定の表は他テナントから見えず、書き込みは writer 待機（55P03）。
    assert_eq!(auto_code(&core, "bob", "SELECT id FROM s.t"), "42P01");
    assert_eq!(auto_code(&core, "carol", "SELECT id FROM s.t"), "42P01");
    assert_eq!(
        auto_code(&core, "bob", "CREATE SEQUENCE s.b START 7"),
        "55P03"
    );
    assert_eq!(
        auto_code(&core, "carol", "INSERT INTO s.cs (body) VALUES ('c3')"),
        "55P03"
    );
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");

    // bob は自分の SCHEMA に同名の表を作って採番する。alice の ROLLBACK の影響を受けず、carol の採番も続く。
    let mut s2 = ddl_session();
    let mut t2 = core.new_session_transaction();
    begin(&core, &mut s2, &mut t2);
    core.execute_sql_in_txn(&ctx("bob"), &mut s2, &mut t2, CREATE_ST)
        .expect("bob create");
    core.execute_sql_in_txn(&ctx("bob"), &mut s2, &mut t2, &ins_st("b1"))
        .expect("bob insert");
    core.execute_sql_in_txn(&ctx("bob"), &mut s2, &mut t2, "COMMIT")
        .expect("bob commit");
    auto_ok(&core, "carol", "INSERT INTO s.cs (body) VALUES ('c3')");
    assert_eq!(ids_of(&core, "carol", "s.cs"), vec![1, 2, 3]);
    assert_eq!(ids_of(&core, "bob", "s.t"), vec![1]);
    assert_eq!(auto_code(&core, "alice", "SELECT id FROM s.t"), "42P01");

    // COMMIT 版: alice の確定後も bob の採番は独立している。
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, CREATE_ST);
    for b in ["a1", "a2", "a3"] {
        tx_ok(&core, &mut session, &mut txn, &ins_st(b));
    }
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    auto_ok(&core, "bob", &ins_st("b2"));
    assert_eq!(ids_of(&core, "alice", "s.t"), vec![1, 2, 3]);
    assert_eq!(ids_of(&core, "bob", "s.t"), vec![1, 2]);
}

#[test]
fn numbering_continues_after_reopen() {
    let path = unique_db_path("sql3608-reopen");
    let _guard = CleanupGuard(path.clone());
    {
        let storage = Storage::open(&path).expect("open");
        let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
        auto_ok(&core, "alice", "CREATE SCHEMA s");
        let mut session = ddl_session();
        let mut txn = core.new_session_transaction();
        begin(&core, &mut session, &mut txn);
        tx_ok(&core, &mut session, &mut txn, CREATE_ST);
        tx_ok(&core, &mut session, &mut txn, &ins_st("a"));
        tx_ok(&core, &mut session, &mut txn, &ins_st("b"));
        tx_ok(&core, &mut session, &mut txn, "COMMIT");
    }
    let storage = Storage::open(&path).expect("reopen");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    auto_ok(&core, "alice", &ins_st("c"));
    assert_eq!(ids_of(&core, "alice", "s.t"), vec![1, 2, 3]);
}

/// エラー文言に内部 ID（`#<id>.`）を含めない。重複（`42P07`）と期限切れ（`57014`）で確かめる。
#[test]
fn error_messages_never_carry_the_internal_key() {
    let (core, _g) = new_core("sql3608-messages");
    auto_ok(&core, "alice", "CREATE SCHEMA s");
    auto_ok(&core, "alice", CREATE_ST);
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    let dup = tx(&core, &mut session, &mut txn, CREATE_ST).expect_err("duplicate");
    assert_eq!(dup.wire_code(), "42P07");
    assert!(!dup.to_string().contains('#'), "{dup}");
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");

    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    let timed = {
        let _p = install_fire_after_checks(0);
        tx(
            &core,
            &mut session,
            &mut txn,
            "CREATE TABLE s.u (id BIGSERIAL PRIMARY KEY)",
        )
    }
    .expect_err("deadline");
    assert_eq!(timed.wire_code(), "57014");
    assert!(!timed.to_string().contains('#'), "{timed}");
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
}

/// P0: 未修飾の SEQUENCE 文字列引数は、同じ Tx で作った SCHEMA 配下の SEQUENCE（`search_path` の先順位）へ
/// 解決され、後順位の `public` の同名 SEQUENCE を進めない。`DEFAULT nextval('...')` の束縛も同じ。
#[test]
fn unqualified_sequence_argument_resolves_to_the_schema_sequence_not_public() {
    let (core, _g) = new_core("sql3608-resolve");
    auto_ok(&core, "alice", "CREATE SCHEMA s");
    auto_ok(
        &core,
        "alice",
        "CREATE TABLE public.t (id BIGSERIAL PRIMARY KEY, body TEXT)",
    );
    auto_ok(&core, "alice", "INSERT INTO public.t (body) VALUES ('p')");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "SET search_path TO s, public",
    );
    tx_ok(&core, &mut session, &mut txn, CREATE_ST);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "INSERT INTO t (id, body) VALUES (nextval('t_id_seq'), 'x')",
    );
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE TABLE s.u (id BIGINT PRIMARY KEY, n BIGINT DEFAULT nextval('t_id_seq'))",
    );
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "INSERT INTO s.u (id) VALUES (1) USING OPERATION_ID 'op-u1'",
    );
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    // s.t_id_seq が進んだ（1 件目の nextval = 1、s.u の DEFAULT = 2）。public.t_id_seq は進んでいない。
    assert_eq!(ids_of(&core, "alice", "s.t"), vec![1]);
    assert_eq!(column_n(&core, "alice", "s.u"), vec![2]);
    auto_ok(&core, "alice", "INSERT INTO public.t (body) VALUES ('q')");
    assert_eq!(ids_of(&core, "alice", "public.t"), vec![1, 2]);
    // DEFAULT は s.t_id_seq に束縛されている（`public.t_id_seq` への依存は付かない）。
    assert_eq!(
        auto_code(&core, "alice", "DROP SEQUENCE s.t_id_seq"),
        "2BP01"
    );
}

/// P0（レビュー指摘）: 関係名の位置が無い文（完全修飾の `INSERT ... VALUES (nextval(..))`）でも、未修飾の
/// SEQUENCE 文字列引数は同じ Tx で作った SCHEMA 配下の SEQUENCE へ解決され、`public` の同名 SEQUENCE を進めない。
#[test]
fn nameless_statements_resolve_unqualified_sequence_to_the_schema_sequence() {
    let (core, _g) = new_core("sql3608-nameless");
    auto_ok(&core, "alice", "CREATE SCHEMA s");
    auto_ok(
        &core,
        "alice",
        "CREATE TABLE public.t (id BIGSERIAL PRIMARY KEY, body TEXT)",
    );
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "SET search_path TO s, public",
    );
    tx_ok(&core, &mut session, &mut txn, CREATE_ST);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "INSERT INTO s.t (id, body) VALUES (nextval('t_id_seq'), 'x')",
    );
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    // s.t_id_seq が進み（1）、public.t_id_seq は進んでいない。
    assert_eq!(ids_of(&core, "alice", "s.t"), vec![1]);
    auto_ok(&core, "alice", "INSERT INTO public.t (body) VALUES ('q')");
    assert_eq!(ids_of(&core, "alice", "public.t"), vec![1]);
}

/// SEQUENCE の未修飾名解決は SEQUENCE だけを見る（レビュー指摘）。先順位の SCHEMA の同名のビュー・Tx 内の表は、
/// 後順位の `public` の本物の SEQUENCE を隠さない（autocommit と同じ解決。DDL の有無で名前解決が変わらない）。
#[test]
fn same_named_view_or_table_in_front_schema_does_not_hide_a_public_sequence() {
    let (core, _g) = new_core("sql3608-seq-kind");
    auto_ok(&core, "alice", "CREATE SCHEMA s");
    auto_ok(
        &core,
        "alice",
        "CREATE TABLE public.t (id BIGINT, body TEXT)",
    );
    auto_ok(
        &core,
        "alice",
        "CREATE TABLE s.base (id BIGINT PRIMARY KEY)",
    );
    auto_ok(&core, "alice", "CREATE SEQUENCE public.r");
    auto_ok(&core, "alice", "CREATE VIEW s.q AS SELECT id FROM s.base");
    auto_ok(&core, "alice", "CREATE SEQUENCE public.q");
    // autocommit の基準: public.q（1 件目）が解決される。
    let mut auto_session = ddl_session();
    for sql in [
        "SET search_path TO s, public",
        "INSERT INTO public.t (id, body) VALUES (nextval('q'), 'auto')",
    ] {
        core.execute_sql_in_session(&ctx("alice"), &mut auto_session, sql)
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    }
    // 0: 確定済みの同名ビュー `s.q`。1: 同じ Tx で作った同名の表 `s.r`。
    for (variant, extra_ddl, seq) in [
        (0, "CREATE TABLE s.u (id BIGINT PRIMARY KEY)", "q"),
        (1, "CREATE TABLE s.r (id BIGINT PRIMARY KEY)", "r"),
    ] {
        let mut session = ddl_session();
        let mut txn = core.new_session_transaction();
        begin(&core, &mut session, &mut txn);
        tx_ok(
            &core,
            &mut session,
            &mut txn,
            "SET search_path TO s, public",
        );
        tx_ok(&core, &mut session, &mut txn, extra_ddl);
        tx_ok(
            &core,
            &mut session,
            &mut txn,
            &format!("INSERT INTO public.t (id, body) VALUES (nextval('{seq}'), 'v{variant}')"),
        );
        tx_ok(&core, &mut session, &mut txn, "COMMIT");
    }
    // public.q は autocommit と Tx（variant 0）で 1・2、public.r は Tx（variant 1）で 1 と、いずれも public が進む。
    assert_eq!(ids_of(&core, "alice", "public.t"), vec![1, 1, 2]);
}

/// 逆の順序 `search_path = public, s` では、確定済みの `public` の SEQUENCE が先順位で解決される。
#[test]
fn public_first_search_path_keeps_resolving_to_the_public_sequence() {
    let (core, _g) = new_core("sql3608-public-first");
    auto_ok(&core, "alice", "CREATE SCHEMA s");
    auto_ok(
        &core,
        "alice",
        "CREATE TABLE public.t (id BIGSERIAL PRIMARY KEY, body TEXT)",
    );
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "SET search_path TO public, s",
    );
    tx_ok(&core, &mut session, &mut txn, CREATE_ST);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "INSERT INTO public.t (id, body) VALUES (nextval('t_id_seq'), 'x')",
    );
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    // public.t_id_seq が進み、続きの autocommit の採番は 2 になる。
    auto_ok(&core, "alice", "INSERT INTO public.t (body) VALUES ('y')");
    assert_eq!(ids_of(&core, "alice", "public.t"), vec![1, 2]);
    auto_ok(&core, "alice", &ins_st("z"));
    assert_eq!(ids_of(&core, "alice", "s.t"), vec![1]);
}

/// 暗黙 SEQUENCE の作成途中の失敗の網羅（Issue #3608）。失敗の種類（期限切れ・制約違反・存在しない参照）×
/// savepoint（なし・作成前・作成後）× 終わり方（COMMIT・ROLLBACK・`ROLLBACK TO`）の全組み合わせで、
/// `sql80_txn_serial_columns.rs` と同じ不変条件を SCHEMA 配下の表で固定する。
///
/// - 失敗した文の後の Tx は `Failed`。`COMMIT` は `25P02` で何も確定しない
/// - 有効な savepoint があれば `ROLLBACK TO` で復帰でき、途中まで積んだ暗黙 SEQUENCE は表と一緒に戻る
/// - 表と暗黙 SEQUENCE は一緒に存在するか一緒に無い。何も残らない組み合わせでは `DROP SCHEMA`（RESTRICT）が
///   通る（孤児 SEQUENCE が SCHEMA に残らない）
///
/// 期限切れは確認点の通過回数 `n` を動かして発火位置を掃引する（`install_fire_after_checks`。プローブ有効中は
/// 必ず `57014` になるため、成功する側は期限なしで固定する）。
#[derive(Clone, Copy, Debug, PartialEq)]
enum Failure {
    /// `Some(n)` は確認回数 `n` で期限切れを発火させる（`57014`）。`None` は期限なしで成功する。
    Deadline(Option<u32>),
    Constraint,
    MissingRef,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Sp {
    None,
    Before,
    After,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum End {
    Commit,
    Rollback,
    RollbackTo,
}

/// 1 組を実行し、失敗させる文が成功した（期限切れが発火しなかった）かを返す。
fn run_midway_case(failure: Failure, sp: Sp, end: End) -> bool {
    let label = format!("sql3608-matrix-{failure:?}-{sp:?}-{end:?}");
    let (core, _g) = new_core(&label.replace(['(', ')'], ""));
    auto_ok(&core, "alice", "CREATE SCHEMA s");
    auto_ok(&core, "alice", "CREATE TABLE s.p (id TEXT PRIMARY KEY)");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    if sp == Sp::After {
        tx_ok(
            &core,
            &mut session,
            &mut txn,
            "CREATE TABLE s.w (id BIGSERIAL PRIMARY KEY)",
        );
    }
    if sp != Sp::None {
        tx_ok(&core, &mut session, &mut txn, "SAVEPOINT sp");
    }
    let (create_v, probe) = match failure {
        Failure::Deadline(n) => (
            "CREATE TABLE s.v (id BIGSERIAL PRIMARY KEY, a SERIAL)",
            Some(n),
        ),
        Failure::Constraint => (
            "CREATE TABLE s.v (id BIGSERIAL PRIMARY KEY, pid BIGINT REFERENCES s.p)",
            None,
        ),
        Failure::MissingRef => (
            "CREATE TABLE s.v (id BIGSERIAL PRIMARY KEY, pid BIGINT REFERENCES s.no_such_parent)",
            None,
        ),
    };
    let first = {
        let _p = probe.flatten().map(install_fire_after_checks);
        tx(&core, &mut session, &mut txn, create_v)
    };
    let failed = first.is_err();
    match (&failure, &first) {
        (Failure::Deadline(Some(_)), Err(e)) => {
            assert_eq!(e.wire_code(), "57014", "{label}");
            assert!(!e.to_string().contains('#'), "{label}: {e}");
        }
        (Failure::Deadline(None), Ok(_)) => {}
        (Failure::Deadline(Some(_)), Ok(_)) => panic!("{label}: the deadline must fire"),
        (Failure::Deadline(None), Err(e)) => panic!("{label}: {e:?}"),
        (Failure::Constraint, Err(e)) => assert_eq!(e.wire_code(), "42830", "{label}"),
        (Failure::MissingRef, Err(e)) => assert_eq!(e.wire_code(), "42P01", "{label}"),
        (_, Ok(_)) => panic!("{label}: the statement must fail"),
    }
    assert_eq!(
        txn.status(),
        if failed {
            TransactionStatus::Failed
        } else {
            TransactionStatus::InTransaction
        },
        "{label}"
    );

    // `committed_v`: v が確定する、`keeps_w`: 先行表 w が確定する。
    let (committed_v, keeps_w) = match end {
        End::Commit if failed => {
            assert_eq!(
                tx_code(&core, &mut session, &mut txn, "COMMIT"),
                "25P02",
                "{label}"
            );
            tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
            (false, false)
        }
        End::Commit => {
            tx_ok(&core, &mut session, &mut txn, "COMMIT");
            (true, sp == Sp::After)
        }
        End::Rollback => {
            tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
            (false, false)
        }
        End::RollbackTo if sp == Sp::None => {
            assert!(
                tx(&core, &mut session, &mut txn, "ROLLBACK TO sp").is_err(),
                "{label}"
            );
            if failed {
                assert_eq!(txn.status(), TransactionStatus::Failed, "{label}");
            }
            tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
            (false, false)
        }
        End::RollbackTo => {
            tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO sp");
            assert_eq!(txn.status(), TransactionStatus::InTransaction, "{label}");
            tx_ok(&core, &mut session, &mut txn, "COMMIT");
            (false, sp == Sp::After)
        }
    };
    assert_eq!(txn.status(), TransactionStatus::Idle, "{label}");
    assert_eq!(table_present(&core, "s.v"), committed_v, "{label}: v");
    assert_eq!(
        seq_present(&core, "s.v_id_seq"),
        committed_v,
        "{label}: v seq"
    );
    if matches!(failure, Failure::Deadline(_)) {
        assert_eq!(
            seq_present(&core, "s.v_a_seq"),
            committed_v,
            "{label}: v a seq"
        );
    }
    assert_eq!(table_present(&core, "s.w"), keeps_w, "{label}: w");
    assert_eq!(seq_present(&core, "s.w_id_seq"), keeps_w, "{label}: w seq");
    if !committed_v && !keeps_w {
        // 何も残らない: 孤児 SEQUENCE が SCHEMA に残っていなければ、SCHEMA を RESTRICT で消せる。
        auto_ok(&core, "alice", "DROP TABLE s.p");
        auto_ok(&core, "alice", "DROP SCHEMA s");
    }
    !failed
}

#[test]
fn midway_create_failure_matrix_is_consistent_for_every_combination() {
    for sp in [Sp::None, Sp::Before, Sp::After] {
        for end in [End::Commit, End::Rollback, End::RollbackTo] {
            run_midway_case(Failure::Constraint, sp, end);
            run_midway_case(Failure::MissingRef, sp, end);
            // 期限切れは確認点の通過回数 0..=12 で発火位置を動かし（必ず `57014`）、期限なしでは成功する。
            for n in 0..=12 {
                assert!(!run_midway_case(Failure::Deadline(Some(n)), sp, end));
            }
            assert!(run_midway_case(Failure::Deadline(None), sp, end));
        }
    }
}
