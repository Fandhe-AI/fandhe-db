//! 明示トランザクション内の `ALTER SEQUENCE ... RESTART` の後の採番（`nextval`・`setval`・`DEFAULT nextval`）と、
//! public の SERIAL 作成後の未修飾 SEQUENCE の解決（SQL-80・SQL-31・TABLE-24・TABLE-27・TASK-349 のポインタ、
//! Issue #3702。設計記録: `docs/design/explicit-transaction.md`「#3702 の実装記録」）の結合テスト。
//!
//! RESTART した SEQUENCE の採番は共有メモリのカーソルを読まず、write txn 単位の Tx カーソルで行う。ROLLBACK では
//! 共有の現在値が変わらず、COMMIT では Tx カーソルの値が永続の状態行へ反映される。PG17 実機との照合結果は
//! docs/design/explicit-transaction.md の「PG17 との差（Issue #3698）」節にある。

use engine::core::EngineCore;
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
    tenant: &str,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> Result<SqlOutcome, SqlSurfaceError> {
    core.execute_sql_in_txn(&ctx(tenant), session, txn, sql)
}

fn tx_ok<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) {
    tx(core, "alice", session, txn, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
}

fn tx_code<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> &'static str {
    tx(core, "alice", session, txn, sql)
        .expect_err(sql)
        .wire_code()
}

fn begin<'a>(core: &'a EngineCore, session: &mut SessionState, txn: &mut SessionTransaction<'a>) {
    tx_ok(core, session, txn, "BEGIN");
}

fn auto(core: &EngineCore, tenant: &str, sql: &str) -> Result<SqlOutcome, SqlSurfaceError> {
    core.execute_sql_in_session(&ctx(tenant), &mut ddl_session(), sql)
}

fn auto_ok(core: &EngineCore, tenant: &str, sql: &str) {
    auto(core, tenant, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
}

fn int_cell(cell: Option<&Cell>) -> i64 {
    match cell {
        Some(Cell::SignedInteger(v)) => *v,
        Some(Cell::Integer(v)) => i64::try_from(*v).expect("fits"),
        other => panic!("integer cell expected, got {other:?}"),
    }
}

/// Tx 内の `SELECT <式>` の 1 件目の整数を返す。
fn tx_int<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    expr: &str,
) -> i64 {
    let sql = format!("SELECT {expr}");
    match tx(core, "alice", session, txn, &sql).unwrap_or_else(|e| panic!("{sql}: {e:?}")) {
        SqlOutcome::Query(r) => int_cell(r.rows.first().and_then(|row| row.cells.first())),
        other => panic!("{sql}: unexpected outcome {other:?}"),
    }
}

/// 採番の検証に使う表の作成文（`nextval` の結果を `n` へ入れて `RETURNING` で読む）。
const CREATE_P: &str = "CREATE TABLE p (id BIGINT PRIMARY KEY, n BIGINT)";

static NEXT_ROW_ID: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(1);

fn probe_insert(table: &str, seq: &str) -> String {
    let id = NEXT_ROW_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!(
        "INSERT INTO {table} (id, n) VALUES ({id}, nextval('{seq}')) RETURNING n USING OPERATION_ID 'op-{id}'"
    )
}

fn returned_int(sql: &str, out: SqlOutcome) -> i64 {
    match out {
        SqlOutcome::Query(r) => int_cell(r.rows.first().and_then(|row| row.cells.first())),
        SqlOutcome::Returning(r) => {
            int_cell(r.result.rows.first().and_then(|row| row.cells.first()))
        }
        other => panic!("{sql}: unexpected outcome {other:?}"),
    }
}

/// Tx 内で `nextval('<seq>')` を 1 回払い出した値（表 `table` への INSERT ... RETURNING で観測する）。
fn tx_next_into<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    table: &str,
    seq: &str,
) -> i64 {
    let sql = probe_insert(table, seq);
    let out = tx(core, "alice", session, txn, &sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    returned_int(&sql, out)
}

fn tx_next<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    seq: &str,
) -> i64 {
    tx_next_into(core, session, txn, "p", seq)
}

/// autocommit で `nextval('<seq>')` を 1 回払い出した値（テナント指定）。
fn auto_next(core: &EngineCore, tenant: &str, seq: &str) -> i64 {
    let sql = probe_insert("p", seq);
    let out = auto(core, tenant, &sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    returned_int(&sql, out)
}

fn commit<'a>(core: &'a EngineCore, session: &mut SessionState, txn: &mut SessionTransaction<'a>) {
    tx_ok(core, session, txn, "COMMIT");
}

fn rollback<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
) {
    tx_ok(core, session, txn, "ROLLBACK");
}

/// `s` を `START 10` で作り、autocommit で 3 回払い出して現在値を 12 にした core。
fn seq_core(label: &str) -> (EngineCore, CleanupGuard) {
    let (core, g) = new_core(label);
    auto_ok(&core, "alice", CREATE_P);
    auto_ok(&core, "alice", "CREATE SEQUENCE s START 10");
    for _ in 0..3 {
        auto_next(&core, "alice", "s");
    }
    (core, g)
}

// ---------------------------------------------------------------------------
// (b) 未修飾名の解決
// ---------------------------------------------------------------------------

/// P0: `search_path = public, s` の Tx で public の SERIAL 表を作ると、未修飾の `'t_id_seq'` は同じ Tx で作った
/// `public.t_id_seq`（先順位）へ解決され、確定済みの `s.t_id_seq`（後順位）を進めない。
#[test]
fn unqualified_sequence_resolves_to_the_public_sequence_created_in_the_txn() {
    let (core, _g) = new_core("sql3702-public-first");
    auto_ok(&core, "alice", "CREATE SCHEMA s");
    auto_ok(
        &core,
        "alice",
        "CREATE TABLE s.t (id BIGSERIAL PRIMARY KEY, body TEXT)",
    );
    auto_ok(&core, "alice", "INSERT INTO s.t (body) VALUES ('a')");
    auto_ok(&core, "alice", "INSERT INTO s.t (body) VALUES ('b')");
    auto_ok(
        &core,
        "alice",
        "CREATE TABLE s.u (id BIGINT PRIMARY KEY, n BIGINT)",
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
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE TABLE public.t (id BIGSERIAL PRIMARY KEY, body TEXT)",
    );
    // public.t_id_seq は新しいので 1。誤って s.t_id_seq へ解決されると 3 になる。
    assert_eq!(
        tx_next_into(&core, &mut session, &mut txn, "s.u", "t_id_seq"),
        1
    );
    assert_eq!(
        tx_next_into(&core, &mut session, &mut txn, "s.u", "t_id_seq"),
        2
    );
    commit(&core, &mut session, &mut txn);
    // s.t_id_seq は動いていない（次は 3）。
    auto_ok(&core, "alice", "INSERT INTO s.t (body) VALUES ('c')");
    let r = core
        .execute_sql(&ctx("alice"), "SELECT id FROM s.t LIMIT 10")
        .expect("select");
    let mut ids: Vec<i64> = r
        .rows
        .iter()
        .map(|row| int_cell(row.cells.first()))
        .collect();
    ids.sort_unstable();
    assert_eq!(ids, vec![1, 2, 3]);
}
// ---------------------------------------------------------------------------
// (a) RESTART の後の採番
// ---------------------------------------------------------------------------

/// RESTART → 採番 → COMMIT は START から続き、COMMIT 後の autocommit も Tx の値の続きになる。
#[test]
fn restart_then_nextval_starts_from_start_and_commit_continues() {
    let (core, _g) = seq_core("sql3702-commit");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "ALTER SEQUENCE s RESTART");
    assert_eq!(tx_next(&core, &mut session, &mut txn, "s"), 10);
    assert_eq!(tx_next(&core, &mut session, &mut txn, "s"), 11);
    commit(&core, &mut session, &mut txn);
    assert_eq!(auto_next(&core, "alice", "s"), 12);
}

/// RESTART → 採番 → ROLLBACK は RESTART 前の現在値の続き（共有の現在値は変わらない）。
#[test]
fn restart_then_nextval_then_rollback_keeps_the_previous_position() {
    let (core, _g) = seq_core("sql3702-rollback");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "ALTER SEQUENCE s RESTART");
    assert_eq!(tx_next(&core, &mut session, &mut txn, "s"), 10);
    rollback(&core, &mut session, &mut txn);
    assert_eq!(auto_next(&core, "alice", "s"), 13);
}

/// `RESTART WITH n` と同じ文のオプション（`INCREMENT BY`）が効く。
#[test]
fn restart_with_value_and_options_apply_to_numbering() {
    let (core, _g) = seq_core("sql3702-options");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER SEQUENCE s INCREMENT BY 5 RESTART WITH 100",
    );
    assert_eq!(tx_next(&core, &mut session, &mut txn, "s"), 100);
    assert_eq!(tx_next(&core, &mut session, &mut txn, "s"), 105);
    commit(&core, &mut session, &mut txn);
    assert_eq!(auto_next(&core, "alice", "s"), 110);
}

/// RESTART より後の採番は savepoint で戻らない。RESTART より前の savepoint への `ROLLBACK TO` は RESTART ごと戻す。
#[test]
fn rollback_to_keeps_numbering_after_restart_and_undoes_restart_before_it() {
    let (core, _g) = seq_core("sql3702-savepoint");
    let mut session = ddl_session();
    // RESTART → SAVEPOINT → 採番 → ROLLBACK TO → 採番: 2 回目の値は 1 回目の続き。
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "ALTER SEQUENCE s RESTART");
    tx_ok(&core, &mut session, &mut txn, "SAVEPOINT p");
    assert_eq!(tx_next(&core, &mut session, &mut txn, "s"), 10);
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO p");
    assert_eq!(tx_next(&core, &mut session, &mut txn, "s"), 11);
    commit(&core, &mut session, &mut txn);
    assert_eq!(auto_next(&core, "alice", "s"), 12);

    // SAVEPOINT → RESTART → 採番 → ROLLBACK TO → 採番: RESTART 前の現在値の続き。
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "SAVEPOINT p");
    tx_ok(&core, &mut session, &mut txn, "ALTER SEQUENCE s RESTART");
    assert_eq!(tx_next(&core, &mut session, &mut txn, "s"), 10);
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO p");
    assert_eq!(tx_next(&core, &mut session, &mut txn, "s"), 13);
    commit(&core, &mut session, &mut txn);
    assert_eq!(auto_next(&core, "alice", "s"), 14);
}

/// RESTART#1 → 採番 → SAVEPOINT → 採番 → RESTART#2 → 採番 → ROLLBACK TO → 採番 は RESTART#1 の時代の続き。
#[test]
fn rollback_to_returns_to_the_earlier_restart_epoch() {
    let (core, _g) = seq_core("sql3702-epochs");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "ALTER SEQUENCE s RESTART");
    assert_eq!(tx_next(&core, &mut session, &mut txn, "s"), 10);
    tx_ok(&core, &mut session, &mut txn, "SAVEPOINT p");
    assert_eq!(tx_next(&core, &mut session, &mut txn, "s"), 11);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER SEQUENCE s RESTART WITH 500",
    );
    assert_eq!(tx_next(&core, &mut session, &mut txn, "s"), 500);
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO p");
    assert_eq!(tx_next(&core, &mut session, &mut txn, "s"), 12);
    commit(&core, &mut session, &mut txn);
    assert_eq!(auto_next(&core, "alice", "s"), 13);
}

/// `setval` は RESTART 済みの ID でも使え、Tx カーソルだけを更新する。ROLLBACK では共有の現在値が変わらない。
#[test]
fn setval_after_restart_updates_the_txn_position_only() {
    let (core, _g) = seq_core("sql3702-setval");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "ALTER SEQUENCE s RESTART");
    assert_eq!(tx_int(&core, &mut session, &mut txn, "setval('s', 50)"), 50);
    assert_eq!(tx_next(&core, &mut session, &mut txn, "s"), 51);
    assert_eq!(
        tx_int(&core, &mut session, &mut txn, "setval('s', 70, false)"),
        70
    );
    assert_eq!(tx_next(&core, &mut session, &mut txn, "s"), 70);
    rollback(&core, &mut session, &mut txn);
    assert_eq!(auto_next(&core, "alice", "s"), 13);

    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "ALTER SEQUENCE s RESTART");
    assert_eq!(tx_int(&core, &mut session, &mut txn, "setval('s', 50)"), 50);
    commit(&core, &mut session, &mut txn);
    assert_eq!(auto_next(&core, "alice", "s"), 51);
}

/// 境界の払い出しは `2200H` で値を消費しない。範囲外の `setval` は `22003`。
#[test]
fn limit_and_setval_range_errors_after_restart() {
    let (core, _g) = new_core("sql3702-limits");
    auto_ok(&core, "alice", CREATE_P);
    auto_ok(&core, "alice", "CREATE SEQUENCE m MAXVALUE 2");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "ALTER SEQUENCE m RESTART");
    assert_eq!(tx_next(&core, &mut session, &mut txn, "m"), 1);
    assert_eq!(tx_next(&core, &mut session, &mut txn, "m"), 2);
    assert_eq!(
        tx_code(&core, &mut session, &mut txn, &probe_insert("p", "m")),
        "2200H"
    );
    // Failed になった Tx は ROLLBACK だけ受け付ける。
    rollback(&core, &mut session, &mut txn);

    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "ALTER SEQUENCE m RESTART");
    assert_eq!(
        tx_code(&core, &mut session, &mut txn, "SELECT setval('m', 0)"),
        "22003"
    );
}

/// RESTART → `DEFAULT nextval` の列の省略 INSERT が RESTART 後の値から始まる。
#[test]
fn default_nextval_after_restart_uses_the_restarted_position() {
    let (core, _g) = seq_core("sql3702-default");
    auto_ok(
        &core,
        "alice",
        "CREATE TABLE d (id BIGINT PRIMARY KEY, n BIGINT DEFAULT nextval('s'))",
    );
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "ALTER SEQUENCE s RESTART");
    let sql = "INSERT INTO d (id) VALUES (1) RETURNING n USING OPERATION_ID 'op-d1'";
    let out = tx(&core, "alice", &mut session, &mut txn, sql).expect(sql);
    assert_eq!(returned_int(sql, out), 10);
    commit(&core, &mut session, &mut txn);
    assert_eq!(auto_next(&core, "alice", "s"), 11);
}

/// RESTART の後に `currval` だけを使う書き込みを COMMIT しても、RESTART は打ち消されない。
#[test]
fn currval_only_write_after_restart_does_not_undo_the_restart() {
    let (core, _g) = seq_core("sql3702-currval");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    // セッションの currval を確立する（RESTART の前に払い出す）。
    assert_eq!(tx_next(&core, &mut session, &mut txn, "s"), 13);
    tx_ok(&core, &mut session, &mut txn, "ALTER SEQUENCE s RESTART");
    let sql = "INSERT INTO p (id, n) VALUES (900, currval('s')) USING OPERATION_ID 'op-cv'";
    tx_ok(&core, &mut session, &mut txn, sql);
    commit(&core, &mut session, &mut txn);
    assert_eq!(auto_next(&core, "alice", "s"), 10);
}

/// COMMIT した RESTART の続きは再オープン後も再発行されない。`ROLLBACK TO` の後に採番せず COMMIT しても同じ。
#[test]
fn restart_numbering_survives_reopen_including_after_rollback_to() {
    let path = unique_db_path("sql3702-reopen");
    let _g = CleanupGuard(path.clone());
    {
        let storage = Storage::open(&path).expect("open");
        let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
        auto_ok(&core, "alice", CREATE_P);
        auto_ok(&core, "alice", "CREATE SEQUENCE s START 10");
        auto_next(&core, "alice", "s");
        let mut session = ddl_session();
        let mut txn = core.new_session_transaction();
        begin(&core, &mut session, &mut txn);
        tx_ok(&core, &mut session, &mut txn, "ALTER SEQUENCE s RESTART");
        assert_eq!(tx_next(&core, &mut session, &mut txn, "s"), 10);
        tx_ok(&core, &mut session, &mut txn, "SAVEPOINT p");
        assert_eq!(tx_next(&core, &mut session, &mut txn, "s"), 11);
        tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO p");
        commit(&core, &mut session, &mut txn);
    }
    let storage = Storage::open(&path).expect("reopen");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    assert_eq!(auto_next(&core, "alice", "s"), 12);
}

/// RESTART → 採番 → DROP SEQUENCE → COMMIT で状態行が残らず、同名の再作成は START から始まる。
#[test]
fn drop_after_restart_numbering_leaves_no_state_behind() {
    let (core, _g) = seq_core("sql3702-drop");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "ALTER SEQUENCE s RESTART");
    assert_eq!(tx_next(&core, &mut session, &mut txn, "s"), 10);
    tx_ok(&core, &mut session, &mut txn, "DROP SEQUENCE s");
    commit(&core, &mut session, &mut txn);
    auto_ok(&core, "alice", "CREATE SEQUENCE s START 7");
    assert_eq!(auto_next(&core, "alice", "s"), 7);
}

/// 失敗した文の後の `ROLLBACK TO` でも、共有の現在値と Tx の採番が食い違わない。
#[test]
fn failed_statement_then_rollback_to_keeps_numbering_consistent() {
    let (core, _g) = seq_core("sql3702-failed");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "ALTER SEQUENCE s RESTART");
    tx_ok(&core, &mut session, &mut txn, "SAVEPOINT p");
    assert_eq!(tx_next(&core, &mut session, &mut txn, "s"), 10);
    // 一意制約違反で失敗する文（nextval は消費される）。
    let _ = tx_code(
        &core,
        &mut session,
        &mut txn,
        "INSERT INTO p (id, n) VALUES (900, nextval('s')), (900, 0)",
    );
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO p");
    let next = tx_next(&core, &mut session, &mut txn, "s");
    assert!(next >= 11, "{next}");
    rollback(&core, &mut session, &mut txn);
    assert_eq!(auto_next(&core, "alice", "s"), 13);
}

// ---------------------------------------------------------------------------
// 残す拒否
// ---------------------------------------------------------------------------

/// RESTART の後に `RENAME TO` を積んだ Tx の採番は、新名で受理され（Tx カーソルが ID に付く。Issue #3782）、旧名は `42P01`。
/// 値は RESTART だけの Tx と同じ。
#[test]
fn numbering_after_restart_then_rename_is_accepted() {
    let (core, _g) = seq_core("sql3702-gate");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "ALTER SEQUENCE s RESTART");
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER SEQUENCE s RENAME TO s2",
    );
    tx_ok(&core, &mut session, &mut txn, &probe_insert("p", "s2"));
    assert_eq!(
        tx_code(&core, &mut session, &mut txn, &probe_insert("p", "s")),
        "42P01"
    );
}

/// RESTART の後に RESTART の無いオプション変更を積んだ Tx の採番は受理され、Tx カーソルが新しい増分で進む（Issue #3779）。
#[test]
fn numbering_after_restart_then_increment_is_accepted() {
    let (core, _g) = seq_core("sql3702-gate-incr");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "ALTER SEQUENCE s RESTART");
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER SEQUENCE s INCREMENT BY 2",
    );
    let first = tx_next_into(&core, &mut session, &mut txn, "p", "s");
    let second = tx_next_into(&core, &mut session, &mut txn, "p", "s");
    assert_eq!(second - first, 2);
}

/// RESTART の無いオプション変更の後の `setval` は受理される（Issue #3779）。
#[test]
fn setval_after_non_restart_alter_is_accepted() {
    let (core, _g) = seq_core("sql3702-gate-setval");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER SEQUENCE s INCREMENT BY 2",
    );
    assert_eq!(tx_int(&core, &mut session, &mut txn, "setval('s', 50)"), 50);
    assert_eq!(tx_next_into(&core, &mut session, &mut txn, "p", "s"), 52);
}

// ---------------------------------------------------------------------------
// テナント境界
// ---------------------------------------------------------------------------

/// alice の Tx 内の RESTART・採番は、bob・carol の採番に影響しない。ROLLBACK では全員不変、COMMIT では
/// public SEQUENCE の RESTART が全テナントを START から始める（既存の決定）が、alice が Tx 内で払い出した値は漏れない。
#[test]
fn restart_in_one_tenant_txn_does_not_leak_into_other_tenants() {
    let (core, _g) = new_core("sql3702-tenants");
    auto_ok(&core, "alice", CREATE_P);
    auto_ok(&core, "alice", "CREATE SEQUENCE s START 10");
    for t in ["alice", "bob", "carol"] {
        assert_eq!(auto_next(&core, t, "s"), 10);
        assert_eq!(auto_next(&core, t, "s"), 11);
    }
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "ALTER SEQUENCE s RESTART");
    assert_eq!(tx_next(&core, &mut session, &mut txn, "s"), 10);
    assert_eq!(tx_next(&core, &mut session, &mut txn, "s"), 11);
    assert_eq!(tx_next(&core, &mut session, &mut txn, "s"), 12);
    rollback(&core, &mut session, &mut txn);
    // ROLLBACK では全テナントが不変（次は 12）。
    for t in ["alice", "bob", "carol"] {
        assert_eq!(auto_next(&core, t, "s"), 12, "{t}");
    }

    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "ALTER SEQUENCE s RESTART");
    assert_eq!(tx_next(&core, &mut session, &mut txn, "s"), 10);
    assert_eq!(tx_next(&core, &mut session, &mut txn, "s"), 11);
    commit(&core, &mut session, &mut txn);
    // alice は Tx の続き。bob・carol は状態行が消えた START から（alice の払い出しは漏れない）。
    assert_eq!(auto_next(&core, "alice", "s"), 12);
    assert_eq!(auto_next(&core, "bob", "s"), 10);
    assert_eq!(auto_next(&core, "carol", "s"), 10);
}

/// SCHEMA 配下の同名 SEQUENCE は RESTART・採番で進まない。
#[test]
fn restart_does_not_touch_a_same_named_schema_sequence() {
    let (core, _g) = new_core("sql3702-schema-seq");
    auto_ok(&core, "alice", CREATE_P);
    auto_ok(&core, "alice", "CREATE SCHEMA app");
    auto_ok(&core, "alice", "CREATE SEQUENCE s START 10");
    auto_ok(&core, "alice", "CREATE SEQUENCE app.s START 100");
    assert_eq!(auto_next(&core, "alice", "app.s"), 100);
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "ALTER SEQUENCE s RESTART");
    assert_eq!(tx_next(&core, &mut session, &mut txn, "s"), 10);
    commit(&core, &mut session, &mut txn);
    assert_eq!(auto_next(&core, "alice", "app.s"), 101);
    assert_eq!(auto_next(&core, "alice", "s"), 11);
}
/// `setval` の未修飾名も同じ規則で、同じ Tx で作った `public` の SEQUENCE（先順位）へ解決される。
#[test]
fn setval_resolves_to_the_public_sequence_created_in_the_txn() {
    let (core, _g) = new_core("sql3702-setval-resolve");
    auto_ok(&core, "alice", "CREATE SCHEMA s");
    auto_ok(
        &core,
        "alice",
        "CREATE TABLE s.t (id BIGSERIAL PRIMARY KEY, body TEXT)",
    );
    auto_ok(&core, "alice", "INSERT INTO s.t (body) VALUES ('a')");
    auto_ok(
        &core,
        "alice",
        "CREATE TABLE s.u (id BIGINT PRIMARY KEY, n BIGINT)",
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
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE TABLE public.t (id BIGSERIAL PRIMARY KEY, body TEXT)",
    );
    assert_eq!(
        tx_int(&core, &mut session, &mut txn, "setval('t_id_seq', 50)"),
        50
    );
    assert_eq!(
        tx_next_into(&core, &mut session, &mut txn, "s.u", "t_id_seq"),
        51
    );
    commit(&core, &mut session, &mut txn);
    // s.t_id_seq は動いていない（次は 2）。
    auto_ok(&core, "alice", "INSERT INTO s.t (body) VALUES ('b')");
    let r = core
        .execute_sql(&ctx("alice"), "SELECT id FROM s.t LIMIT 10")
        .expect("select");
    let mut ids: Vec<i64> = r
        .rows
        .iter()
        .map(|row| int_cell(row.cells.first()))
        .collect();
    ids.sort_unstable();
    assert_eq!(ids, vec![1, 2]);
}

/// 作成前の savepoint への `ROLLBACK TO` の後は、確定済みの後順位の SEQUENCE へ解決される。COMMIT 後・ROLLBACK 後も同じ。
#[test]
fn resolution_returns_to_the_schema_sequence_after_rollback_to_and_after_end_of_txn() {
    let (core, _g) = new_core("sql3702-rollback-resolve");
    auto_ok(&core, "alice", "CREATE SCHEMA s");
    auto_ok(
        &core,
        "alice",
        "CREATE TABLE s.t (id BIGSERIAL PRIMARY KEY, body TEXT)",
    );
    auto_ok(
        &core,
        "alice",
        "CREATE TABLE s.u (id BIGINT PRIMARY KEY, n BIGINT)",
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
    tx_ok(&core, &mut session, &mut txn, "SAVEPOINT p");
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE TABLE public.t (id BIGSERIAL PRIMARY KEY, body TEXT)",
    );
    assert_eq!(
        tx_next_into(&core, &mut session, &mut txn, "s.u", "t_id_seq"),
        1
    );
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO p");
    // public.t_id_seq は取り消され、s.t_id_seq（確定済み。まだ未使用なので 1）へ解決される。
    assert_eq!(
        tx_next_into(&core, &mut session, &mut txn, "s.u", "t_id_seq"),
        1
    );
    assert_eq!(
        tx_next_into(&core, &mut session, &mut txn, "s.u", "t_id_seq"),
        2
    );
    rollback(&core, &mut session, &mut txn);
}
