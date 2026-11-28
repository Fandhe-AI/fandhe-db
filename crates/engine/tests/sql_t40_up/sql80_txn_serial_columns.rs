//! 明示トランザクション内の `CREATE TABLE` の SERIAL 系・IDENTITY 列（SQL-80・TABLE-24 のポインタ、
//! Issue #3553。設計記録: `docs/design/explicit-transaction.md`・`docs/design/sequence-namespace-and-ledger.md`）の
//! 結合テスト。
//!
//! 暗黙 SEQUENCE は表と同じ共有 write txn に積まれ、COMMIT で一括確定し、ROLLBACK では表も SEQUENCE も残らない。
//! `ROLLBACK TO` で消えるのは表の作成前の savepoint へ戻した場合だけで、作成後の savepoint へ戻した場合は
//! 表も暗黙 SEQUENCE も維持される。払い出し済みの内部 ID のメモリ上のカーソルは払い出し時に捨てられる（#3315）ため、
//! 再利用された ID が古いカーソルを引き継がない。COMMIT 前に払い出した値は ROLLBACK で戻らないが、SEQUENCE
//! 自体が消えるため作り直すと START から始まる（PostgreSQL と同じ）。`sql80_txn_table_ddl.rs` と同じ流儀。

use engine::core::EngineCore;
use engine::interrupt::{install_fire_after_checks_counting_immediate, probe_fired_site};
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

const CREATE_S: &str = "CREATE TABLE s (id BIGSERIAL PRIMARY KEY, body TEXT)";

fn ins_s(body: &str) -> String {
    format!("INSERT INTO s (body) VALUES ('{body}')")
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

#[test]
fn serial_table_created_in_tx_keeps_numbering_after_commit() {
    let (core, _g) = new_core("sql3553-commit");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, CREATE_S);
    tx_ok(&core, &mut session, &mut txn, &ins_s("a"));
    tx_ok(&core, &mut session, &mut txn, &ins_s("b"));
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(ids_of(&core, "alice", "s"), vec![1, 2]);
    // 別セッションの autocommit が続きから採番する。
    auto_ok(&core, "alice", &ins_s("c"));
    assert_eq!(ids_of(&core, "alice", "s"), vec![1, 2, 3]);
    // 暗黙 SEQUENCE は表に依存している。
    assert_eq!(auto_code(&core, "alice", "DROP SEQUENCE s_id_seq"), "2BP01");
}

#[test]
fn serial_and_identity_column_kinds_are_accepted() {
    let (core, _g) = new_core("sql3553-kinds");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    for sql in [
        "CREATE TABLE k1 (id BIGINT PRIMARY KEY, n SMALLSERIAL)",
        "CREATE TABLE k2 (id BIGINT PRIMARY KEY, n SERIAL)",
        "CREATE TABLE k3 (id BIGINT PRIMARY KEY, n INTEGER GENERATED ALWAYS AS IDENTITY)",
        "CREATE TABLE k4 (id BIGINT PRIMARY KEY, n BIGINT GENERATED BY DEFAULT AS IDENTITY (START WITH 100 INCREMENT BY 10))",
    ] {
        tx_ok(&core, &mut session, &mut txn, sql);
    }
    for (i, t) in ["k1", "k2", "k3", "k4"].iter().enumerate() {
        for id in 1..=2 {
            tx_ok(
                &core,
                &mut session,
                &mut txn,
                &format!("INSERT INTO {t} (id) VALUES ({id}) USING OPERATION_ID 'op-{i}-{id}'"),
            );
        }
    }
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(column_n(&core, "alice", "k1"), vec![1, 2]);
    assert_eq!(column_n(&core, "alice", "k2"), vec![1, 2]);
    assert_eq!(column_n(&core, "alice", "k3"), vec![1, 2]);
    assert_eq!(column_n(&core, "alice", "k4"), vec![100, 110]);
}

#[test]
fn identity_always_rejects_explicit_values_like_autocommit() {
    let (core, _g) = new_core("sql3553-always");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE TABLE g (id BIGINT PRIMARY KEY, n INTEGER GENERATED ALWAYS AS IDENTITY)",
    );
    assert_eq!(
        tx_code(
            &core,
            &mut session,
            &mut txn,
            "INSERT INTO g (id, n) VALUES (1, 5) USING OPERATION_ID 'op-g'"
        ),
        "428C9"
    );
}

#[test]
fn rollback_leaves_neither_table_nor_sequence_and_recreate_restarts() {
    let (core, _g) = new_core("sql3553-rollback");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, CREATE_S);
    tx_ok(&core, &mut session, &mut txn, &ins_s("a"));
    tx_ok(&core, &mut session, &mut txn, &ins_s("b"));
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    assert_eq!(
        auto_code(&core, "alice", "SELECT id FROM s"),
        "42P01",
        "table must not remain"
    );
    assert_eq!(auto_code(&core, "alice", "DROP SEQUENCE s_id_seq"), "42P01");

    // autocommit で作り直す。名前は `s_id_seq`（衝突番号付きではない）で START から始まる。
    auto_ok(&core, "alice", CREATE_S);
    auto_ok(&core, "alice", &ins_s("x"));
    assert_eq!(ids_of(&core, "alice", "s"), vec![1]);
    assert_eq!(
        auto_code(&core, "alice", "DROP SEQUENCE s_id_seq1"),
        "42P01"
    );
    auto_ok(&core, "alice", "DROP TABLE s");

    // Tx 内で作り直しても同じ。
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, CREATE_S);
    tx_ok(&core, &mut session, &mut txn, &ins_s("y"));
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(ids_of(&core, "alice", "s"), vec![1]);
    assert_eq!(
        auto_code(&core, "alice", "DROP SEQUENCE s_id_seq1"),
        "42P01"
    );
}

#[test]
fn rollback_to_savepoint_discards_the_implicit_sequence() {
    let (core, _g) = new_core("sql3553-savepoint");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "SAVEPOINT a");
    tx_ok(&core, &mut session, &mut txn, CREATE_S);
    tx_ok(&core, &mut session, &mut txn, &ins_s("a"));
    tx_ok(&core, &mut session, &mut txn, &ins_s("b"));
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO a");
    tx_ok(&core, &mut session, &mut txn, CREATE_S);
    tx_ok(&core, &mut session, &mut txn, &ins_s("c"));
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(ids_of(&core, "alice", "s"), vec![1]);
    assert_eq!(
        auto_code(&core, "alice", "DROP SEQUENCE s_id_seq1"),
        "42P01"
    );
}

#[test]
fn rollback_to_savepoint_taken_after_create_keeps_table_and_sequence() {
    let (core, _g) = new_core("sql3553-savepoint-after");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, CREATE_S);
    tx_ok(&core, &mut session, &mut txn, "SAVEPOINT a");
    tx_ok(&core, &mut session, &mut txn, &ins_s("a"));
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO a");
    // 表も暗黙 SEQUENCE も維持され、採番状態は戻らない（非トランザクショナル）。
    tx_ok(&core, &mut session, &mut txn, &ins_s("b"));
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(ids_of(&core, "alice", "s"), vec![2]);
    // 暗黙 SEQUENCE は表が所有して残っている（単独の DROP は依存で `2BP01`）。
    assert_eq!(auto_code(&core, "alice", "DROP SEQUENCE s_id_seq"), "2BP01");
}

#[test]
fn recreate_after_rollback_still_avoids_names_taken_by_other_relations() {
    let (core, _g) = new_core("sql3553-recreate-collision");
    auto_ok(&core, "alice", "CREATE SEQUENCE s_id_seq");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, CREATE_S);
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    // 巻き戻した作成は名前を占有しない。再作成では通常の命名規則が働き、先にある `s_id_seq` を避ける。
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, CREATE_S);
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(
        auto_code(&core, "alice", "DROP SEQUENCE s_id_seq1"),
        "2BP01",
        "the implicit sequence is named with a collision number and owned by the table"
    );
    auto_ok(&core, "alice", "DROP SEQUENCE s_id_seq");
}

#[test]
fn failure_after_implicit_sequence_is_written_leaves_nothing() {
    let (core, _g) = new_core("sql3553-midway-failure");
    let mut session = ddl_session();
    // 暗黙 SEQUENCE を積んだ後、表の作成（外部キーの参照先の解決）で失敗する文。
    let bad = |t: &str| {
        format!("CREATE TABLE {t} (id BIGSERIAL PRIMARY KEY, pid BIGINT REFERENCES no_such_parent)")
    };

    // 事前の savepoint へ `ROLLBACK TO` すると、途中まで積んだ暗黙 SEQUENCE ごと戻り、Tx を続けられる。
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "SAVEPOINT sp");
    assert_eq!(tx_code(&core, &mut session, &mut txn, &bad("s")), "42P01");
    assert_eq!(txn.status(), TransactionStatus::Failed);
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO sp");
    assert_eq!(txn.status(), TransactionStatus::InTransaction);
    // 孤児 SEQUENCE が名前を占有していないため、同じ名前で作り直せる（衝突番号が付かない）。
    tx_ok(&core, &mut session, &mut txn, CREATE_S);
    tx_ok(&core, &mut session, &mut txn, &ins_s("a"));
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(ids_of(&core, "alice", "s"), vec![1]);
    assert_eq!(
        auto_code(&core, "alice", "DROP SEQUENCE s_id_seq1"),
        "42P01"
    );

    // 全体 `ROLLBACK` では表も暗黙 SEQUENCE も残らない。
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    assert_eq!(tx_code(&core, &mut session, &mut txn, &bad("u")), "42P01");
    assert_eq!(txn.status(), TransactionStatus::Failed);
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    assert_eq!(auto_code(&core, "alice", "SELECT id FROM u"), "42P01");
    assert_eq!(auto_code(&core, "alice", "DROP SEQUENCE u_id_seq"), "42P01");
}

#[test]
fn reused_internal_id_does_not_inherit_cursor_or_session_state() {
    let (core, _g) = new_core("sql3553-id-reuse");
    let mut session = ddl_session();
    auto_ok(
        &core,
        "alice",
        "CREATE TABLE t (id BIGINT PRIMARY KEY, n BIGINT)",
    );
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE TABLE a (id BIGINT PRIMARY KEY, n BIGINT GENERATED BY DEFAULT AS IDENTITY (START WITH 100))",
    );
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "INSERT INTO a (id) VALUES (1) USING OPERATION_ID 'op-a1'",
    );
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");

    // 再利用された内部 ID の SEQUENCE は START から始まる。
    auto_ok(&core, "alice", "CREATE SEQUENCE b START 7");
    auto_ok(
        &core,
        "alice",
        "INSERT INTO t (id, n) VALUES (1, nextval('b')) USING OPERATION_ID 'op-b1'",
    );
    assert_eq!(column_n(&core, "alice", "t"), vec![7]);

    // 別セッション: 暗黙 SEQUENCE を作って ROLLBACK した後、再利用 ID の `currval`/`lastval` は未採番。
    let mut s2 = ddl_session();
    let mut t2 = core.new_session_transaction();
    begin(&core, &mut s2, &mut t2);
    tx_ok(&core, &mut s2, &mut t2, CREATE_S);
    tx_ok(&core, &mut s2, &mut t2, &ins_s("a"));
    tx_ok(&core, &mut s2, &mut t2, "ROLLBACK");
    core.execute_sql_in_session(&ctx("alice"), &mut s2, "CREATE SEQUENCE c START 9")
        .expect("create c");
    let currval = core
        .execute_sql_in_session(
            &ctx("alice"),
            &mut s2,
            "INSERT INTO t (id, n) VALUES (2, currval('c')) USING OPERATION_ID 'op-cv'",
        )
        .expect_err("currval before nextval");
    assert_eq!(currval.wire_code(), "55000");
    let lastval = core
        .execute_sql_in_session(&ctx("alice"), &mut s2, "SELECT lastval()")
        .expect_err("lastval before nextval");
    assert_eq!(lastval.wire_code(), "55000");
}

#[test]
fn if_not_exists_on_existing_table_is_a_noop() {
    let (core, _g) = new_core("sql3553-if-not-exists");
    let mut session = ddl_session();
    auto_ok(&core, "alice", CREATE_S);
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE TABLE IF NOT EXISTS s (id BIGSERIAL PRIMARY KEY, body TEXT)",
    );
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(
        auto_code(&core, "alice", "DROP SEQUENCE s_id_seq1"),
        "42P01"
    );
}

#[test]
fn precheck_failure_allows_rollback_to_savepoint() {
    let (core, _g) = new_core("sql3553-precheck");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "SAVEPOINT sp");
    assert_eq!(
        tx_code(
            &core,
            &mut session,
            &mut txn,
            "CREATE TABLE bad (id BIGINT PRIMARY KEY, n INTEGER GENERATED ALWAYS AS IDENTITY (INCREMENT BY 0))"
        ),
        "22023"
    );
    // 何も書かない拒否のため、DDL を積む前の savepoint へ戻れる（失敗状態から復帰できる）。
    assert_eq!(txn.status(), TransactionStatus::Failed);
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO sp");
    assert_eq!(txn.status(), TransactionStatus::InTransaction);
    tx_ok(&core, &mut session, &mut txn, CREATE_S);
    tx_ok(&core, &mut session, &mut txn, &ins_s("a"));
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(ids_of(&core, "alice", "s"), vec![1]);
}

#[test]
fn three_tenants_do_not_affect_each_other() {
    let (core, _g) = new_core("sql3553-tenants");
    // carol は事前に autocommit で SERIAL 表を作り 2 件採番しておく。
    auto_ok(
        &core,
        "carol",
        "CREATE TABLE cs (id BIGSERIAL PRIMARY KEY, body TEXT)",
    );
    for b in ["c1", "c2"] {
        auto_ok(
            &core,
            "carol",
            &format!("INSERT INTO cs (body) VALUES ('{b}')"),
        );
    }

    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, CREATE_S);
    tx_ok(&core, &mut session, &mut txn, &ins_s("a1"));
    // alice の未確定の表は他テナントから見えず、書き込みは writer 待機（55P03）。
    assert_eq!(auto_code(&core, "bob", "SELECT id FROM s"), "42P01");
    assert_eq!(auto_code(&core, "carol", "SELECT id FROM s"), "42P01");
    assert_eq!(
        auto_code(&core, "bob", "CREATE SEQUENCE b START 7"),
        "55P03"
    );
    assert_eq!(
        auto_code(&core, "carol", "INSERT INTO cs (body) VALUES ('c3')"),
        "55P03"
    );
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");

    // ROLLBACK 後、bob の新規 SEQUENCE（再利用 ID）は START から始まり、carol の採番は続く。
    auto_ok(
        &core,
        "bob",
        "CREATE TABLE t (id BIGINT PRIMARY KEY, n BIGINT)",
    );
    auto_ok(&core, "bob", "CREATE SEQUENCE b START 7");
    auto_ok(
        &core,
        "bob",
        "INSERT INTO t (id, n) VALUES (1, nextval('b')) USING OPERATION_ID 'op-b'",
    );
    assert_eq!(column_n(&core, "bob", "t"), vec![7]);
    auto_ok(&core, "carol", "INSERT INTO cs (body) VALUES ('c3')");
    assert_eq!(ids_of(&core, "carol", "cs"), vec![1, 2, 3]);
    assert_eq!(auto_code(&core, "alice", "SELECT id FROM s"), "42P01");

    // COMMIT 版: alice が作って COMMIT した表へ bob・carol も INSERT する。採番はテナント別で、
    // 互いの進みに影響されない。
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, CREATE_S);
    for b in ["a1", "a2", "a3"] {
        tx_ok(&core, &mut session, &mut txn, &ins_s(b));
    }
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    auto_ok(&core, "bob", &ins_s("b1"));
    auto_ok(&core, "carol", &ins_s("c4"));
    assert_eq!(ids_of(&core, "alice", "s"), vec![1, 2, 3]);
    assert_eq!(ids_of(&core, "bob", "s"), vec![1]);
    assert_eq!(ids_of(&core, "carol", "s"), vec![1]);
}

#[test]
fn numbering_continues_after_reopen() {
    let path = unique_db_path("sql3553-reopen");
    let _guard = CleanupGuard(path.clone());
    {
        let storage = Storage::open(&path).expect("open");
        let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
        let mut session = ddl_session();
        let mut txn = core.new_session_transaction();
        begin(&core, &mut session, &mut txn);
        tx_ok(&core, &mut session, &mut txn, CREATE_S);
        tx_ok(&core, &mut session, &mut txn, &ins_s("a"));
        tx_ok(&core, &mut session, &mut txn, &ins_s("b"));
        tx_ok(&core, &mut session, &mut txn, "COMMIT");
    }
    let storage = Storage::open(&path).expect("reopen");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    auto_ok(&core, "alice", &ins_s("c"));
    assert_eq!(ids_of(&core, "alice", "s"), vec![1, 2, 3]);
}

/// 作成後に置いた savepoint へ戻すと、永続の採番状態行は savepoint 時点（払い出し前）へ戻るが、メモリ上の
/// カーソルは戻らない。同じ接続中は進んだカーソルから続き、再オープン後は永続の状態行から始まる。
#[test]
fn rollback_to_savepoint_after_create_reverts_the_persisted_state_row_but_not_the_cursor() {
    let path = unique_db_path("sql3553-state-row");
    let _guard = CleanupGuard(path.clone());
    {
        let storage = Storage::open(&path).expect("open");
        let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
        let mut session = ddl_session();
        let mut txn = core.new_session_transaction();
        begin(&core, &mut session, &mut txn);
        tx_ok(&core, &mut session, &mut txn, CREATE_S);
        tx_ok(&core, &mut session, &mut txn, "SAVEPOINT a");
        tx_ok(&core, &mut session, &mut txn, &ins_s("a"));
        tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO a");
        tx_ok(&core, &mut session, &mut txn, "COMMIT");
        assert!(ids_of(&core, "alice", "s").is_empty());
    }
    // 再オープン後（メモリ上のカーソルなし）は、永続の状態行が戻っているため払い出し済みの 1 から始まる。
    let storage = Storage::open(&path).expect("reopen");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    auto_ok(&core, "alice", &ins_s("c"));
    assert_eq!(ids_of(&core, "alice", "s"), vec![1]);
}

/// 暗黙 SEQUENCE の作成途中の失敗の網羅（Issue #3553・#3611）。失敗の種類（期限切れ・制約違反・存在しない参照）×
/// savepoint（なし・作成前・作成後）× 終わり方（COMMIT・ROLLBACK・`ROLLBACK TO`）の全組み合わせで、次を固定する。
///
/// - 失敗した文の後の Tx は `Failed`。`COMMIT` は `25P02` で何も確定しない（`ROLLBACK` だけが受理される）
/// - 有効な savepoint（作成前・作成後とも）があれば `ROLLBACK TO` で復帰でき、途中まで積んだ暗黙 SEQUENCE は
///   表と一緒に戻る。復帰後の `COMMIT` で残るのは savepoint より前の書き込み（作成後の場合の先行表）だけ
/// - savepoint が無ければ `ROLLBACK TO` は拒否され、Tx は `ROLLBACK` で終える（何も残らない）
/// - どの組み合わせでも、表と暗黙 SEQUENCE（`id` 列・`a` 列の 2 本とも）は一緒に存在するか一緒に無く、孤児 SEQUENCE は残らない
///
/// 期限切れは `install_fire_after_checks_counting_immediate`（間引き付きの確認点に加えて、暗黙 SEQUENCE の作成本体の
/// 即時確認点 `column`・`owner`・`acl`・`final` も通過回数に数える）で、確認点の通過回数 `n` を 0 から「期限切れに
/// ならず成功する最初の `n`」まで掃引する。発火した確認点の名前は `probe_fired_site` で読み、`Sp` ごとに
/// 名前付きの 5 つの確認点（`column`・`name_candidates`・`owner`・`acl`・`final`）が設計どおりの順に網羅されることを
/// 固定する（確認点を消す・付け替えるとこの列が変わって落ちる）。期限切れの軸だけ現在ロールを束縛する
/// （`acl` の確認点は表の作成者の予約があるときだけ通るため）。部分書き込みの後（2 本目の `column` 以降）と最後の
/// 確認点（`final`）での中断でも、`ROLLBACK TO`・`COMMIT` の挙動と、復帰後の同じ文の再実行（名前の残骸なし）を確かめる。
///
/// 固定していない経路: ストレージエラー等の `XX000`（`SessionTransaction::fail_for` が共有 write txn を破棄して
/// 復帰不可にする）は fault-injection の経路が無く、この表には含めていない（設計記録に明記）。
#[derive(Clone, Copy, Debug, PartialEq)]
enum Failure {
    /// 確認回数 `n` で期限切れを発火させる（`57014`）。`n` が確認点の総数以上なら発火せず成功する。
    Deadline(u32),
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

/// 掃引する CREATE 文（暗黙 SEQUENCE を持つ列が 2 本）。
const CREATE_V_TWO_SERIALS: &str = "CREATE TABLE v (id BIGSERIAL PRIMARY KEY, a SERIAL)";

/// 現在ロール `r`（`CREATE ROLE r` の作成順 1）を束縛した運用者セッション。
fn role_session() -> SessionState {
    let mut session = SessionState::default();
    session.bind_role_ids(1, 1);
    session.allow_ddl();
    session
}

/// 1 ケースを実行し、期限切れの軸では発火した確認点の名前（発火せず成功なら `None`）を返す。
/// `recreate` が真なら（`ROLLBACK TO` の終わり方だけ）復帰後に同じ文を作り直して `COMMIT` し、名前の残骸が無いことも確かめる。
fn run_midway_case(failure: Failure, sp: Sp, end: End, recreate: bool) -> Option<&'static str> {
    let label = format!("sql3553-matrix-{failure:?}-{sp:?}-{end:?}-{recreate}");
    let (core, _g) = new_core(&label.replace(['(', ')'], ""));
    auto_ok(&core, "alice", "CREATE TABLE p (id TEXT PRIMARY KEY)");
    let mut session = match failure {
        Failure::Deadline(_) => {
            auto_ok(&core, "alice", "CREATE ROLE r");
            role_session()
        }
        _ => ddl_session(),
    };
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    if sp == Sp::After {
        tx_ok(
            &core,
            &mut session,
            &mut txn,
            "CREATE TABLE w (id BIGSERIAL PRIMARY KEY)",
        );
    }
    if sp != Sp::None {
        tx_ok(&core, &mut session, &mut txn, "SAVEPOINT sp");
    }
    let create_v = match failure {
        Failure::Deadline(_) => CREATE_V_TWO_SERIALS,
        Failure::Constraint => "CREATE TABLE v (id BIGSERIAL PRIMARY KEY, pid BIGINT REFERENCES p)",
        Failure::MissingRef => {
            "CREATE TABLE v (id BIGSERIAL PRIMARY KEY, pid BIGINT REFERENCES no_such_parent)"
        }
    };
    let (first, site) = {
        let _p = match failure {
            Failure::Deadline(n) => Some(install_fire_after_checks_counting_immediate(n)),
            _ => None,
        };
        let r = tx(&core, &mut session, &mut txn, create_v);
        // ガードを drop する前に読む（drop で導入前の記録へ戻る）。
        (r, probe_fired_site())
    };
    let label = format!("{label} site={site:?}");
    let failed = first.is_err();
    match (&failure, &first) {
        // 発火した確認点があれば必ず 57014、無ければ（掃引の終端）必ず成功する。
        (Failure::Deadline(_), Err(e)) => {
            assert!(site.is_some(), "{label}: a failure needs a fired site");
            assert_eq!(e.wire_code(), "57014", "{label}")
        }
        (Failure::Deadline(_), Ok(_)) => assert_eq!(site, None, "{label}"),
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

    // 終わり方。`committed_v`: v が確定する、`keeps_w`: 先行表 w が確定する。
    let (committed_v, keeps_w) = match end {
        End::Commit if failed => {
            assert_eq!(
                tx_code(&core, &mut session, &mut txn, "COMMIT"),
                "25P02",
                "{label}"
            );
            assert_eq!(txn.status(), TransactionStatus::Failed, "{label}");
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
            // savepoint が無い。拒否され、Tx は失敗のまま `ROLLBACK` で終える。
            assert!(
                tx(&core, &mut session, &mut txn, "ROLLBACK TO sp").is_err(),
                "{label}"
            );
            assert_eq!(txn.status(), TransactionStatus::Failed, "{label}");
            tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
            (false, false)
        }
        End::RollbackTo => {
            tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO sp");
            assert_eq!(txn.status(), TransactionStatus::InTransaction, "{label}");
            if recreate {
                // 復帰後に同じ文を作り直せる（途中まで積んだ暗黙 SEQUENCE の名前が残っていれば `seq1` が付く）。
                tx_ok(&core, &mut session, &mut txn, CREATE_V_TWO_SERIALS);
                tx_ok(&core, &mut session, &mut txn, "COMMIT");
                for name in ["v_id_seq1", "v_a_seq1"] {
                    assert!(!seq_present(&core, name), "{label}: leftover {name}");
                }
                (true, sp == Sp::After)
            } else {
                tx_ok(&core, &mut session, &mut txn, "COMMIT");
                (false, sp == Sp::After)
            }
        }
    };
    assert_eq!(txn.status(), TransactionStatus::Idle, "{label}");
    assert_eq!(table_present(&core, "v"), committed_v, "{label}: v");
    assert_eq!(
        seq_present(&core, "v_id_seq"),
        committed_v,
        "{label}: v seq"
    );
    // 2 本目の暗黙 SEQUENCE も同じ判定（部分書き込みの後の孤児を検出する）。
    if matches!(failure, Failure::Deadline(_)) {
        assert_eq!(
            seq_present(&core, "v_a_seq"),
            committed_v,
            "{label}: v a seq"
        );
    }
    assert_eq!(table_present(&core, "w"), keeps_w, "{label}: w");
    assert_eq!(seq_present(&core, "w_id_seq"), keeps_w, "{label}: w seq");
    site
}

/// 掃引の上限（確認点の総数は十数個。届かなければ確認点が際限なく増えた不具合として落とす）。
const MAX_SWEEP: u32 = 1024;

/// `n` を 0 から増やし、発火した確認点の名前を順に集める。発火せず成功した最初の `n`（確認点の総数）で終わる。
fn sweep_deadline(sp: Sp, end: End) -> Vec<&'static str> {
    let mut sites = Vec::new();
    for n in 0..MAX_SWEEP {
        match run_midway_case(Failure::Deadline(n), sp, end, false) {
            Some(site) => sites.push(site),
            None => return sites,
        }
    }
    panic!("{sp:?}/{end:?}: the sweep did not terminate within {MAX_SWEEP} checks");
}

fn positions(sites: &[&str], name: &str) -> Vec<usize> {
    sites
        .iter()
        .enumerate()
        .filter(|(_, s)| **s == name)
        .map(|(i, _)| i)
        .collect()
}

#[test]
fn midway_create_failure_matrix_is_consistent_for_every_combination() {
    for failure in [Failure::Constraint, Failure::MissingRef] {
        for sp in [Sp::None, Sp::Before, Sp::After] {
            for end in [End::Commit, End::Rollback, End::RollbackTo] {
                assert_eq!(run_midway_case(failure, sp, end, false), None);
            }
        }
    }
    // 期限なし相当（確認点の総数より十分大きい `n`）は必ず成功し、発火位置は無い。
    for sp in [Sp::None, Sp::Before, Sp::After] {
        for end in [End::Commit, End::Rollback, End::RollbackTo] {
            assert_eq!(
                run_midway_case(Failure::Deadline(u32::MAX), sp, end, false),
                None
            );
        }
    }
    for sp in [Sp::None, Sp::Before, Sp::After] {
        let sites = sweep_deadline(sp, End::Commit);
        // 発火位置は終わり方に依存しない（決定性）。
        for end in [End::Rollback, End::RollbackTo] {
            assert_eq!(sweep_deadline(sp, end), sites, "{sp:?}/{end:?}");
        }
        // 名前付きの確認点は設計どおりの順・回数で届く。確認点を消す・付け替えるとここが変わる。
        // 2 列（`id`・`a`）なので、列ごとに `column` と `name_candidates`、続いて列ごとの `owner`・`acl`、最後に `final`。
        let named: Vec<&str> = sites
            .iter()
            .copied()
            .filter(|s| ["column", "name_candidates", "owner", "acl", "final"].contains(s))
            .collect();
        assert_eq!(
            named,
            [
                "column",
                "name_candidates",
                "column",
                "name_candidates",
                "owner",
                "owner",
                "acl",
                "acl",
                "final"
            ],
            "{sp:?}: all sites {sites:?}"
        );
        // 部分書き込みの後（2 本目の `column`・`owner`・`acl`）と最後の確認点（`final`）の中断を、復帰後の
        // 同じ文の再実行まで含めて確かめる（`Sp::None` は `ROLLBACK TO` が拒否されるため対象外）。
        if sp != Sp::None {
            let targets = [
                positions(&sites, "column")[1],
                positions(&sites, "owner")[0],
                positions(&sites, "acl")[0],
                positions(&sites, "final")[0],
            ];
            for n in targets {
                let site = run_midway_case(
                    Failure::Deadline(u32::try_from(n).expect("small")),
                    sp,
                    End::RollbackTo,
                    true,
                );
                assert_eq!(site, sites.get(n).copied(), "{sp:?}: n={n}");
            }
        }
    }
}
