//! 明示・暗黙 Tx の `CREATE MATERIALIZED VIEW ... WITH DATA` が autocommit と同じ実行境界になり、他文脈のジョブが
//! COMMIT の成功後にだけ起きること（TABLE-42・SQL-80 のポインタ。Issue #3945。設計記録:
//! `docs/design/matview-materialization-boundary.md` の 3.7 節）を固定するクレート内テスト。
//!
//! 実体化対象は alice の 2 文脈（Public+Private・Public のみ。実行者が他文脈を包含する構成で、Tx 内の CREATE が
//! 受理される）。bob・carol は注入集合の外なので常に固定文言の `55000`。実行器のスレッドは engine 単体では
//! 動かないので、ジョブは `drain_materialization_jobs_for_test` で流しきる（流さなければ止まったまま）。
//! 3 テナントの構成（Tx 内の CREATE が `42501`）は結合テスト `tests/table_rls/sql80_txn_matview_ddl.rs` が固定する。

use super::matview_executor::{MaterializationCycle, MaterializationJobLimits};
use super::matview_job_tests::{ctx, run, seeded_storage, MV};
use super::EngineCore;
use crate::kernel::CpuScalarProvider;
use crate::policy::PolicyContext;
use crate::sql::allowlist::SqlSurfaceError;
use crate::sql::mode::SessionState;
use crate::sql::transaction::{SessionTransaction, TransactionLimits};
use crate::storage::integrity::IntegrityOptions;
use crate::test_util::temp_db::{unique_db_path, CleanupGuard};
use std::time::Duration;

const NO_DATA_MV: &str = "CREATE MATERIALIZED VIEW mv AS SELECT body FROM docs WITH NO DATA";

fn public_alice() -> PolicyContext {
    PolicyContext::new("alice").expect("valid tenant")
}

fn limits() -> MaterializationJobLimits {
    MaterializationJobLimits::new(usize::MAX, Duration::from_secs(60), 0, Duration::ZERO)
        .expect("limits")
}

/// 実体化対象を alice の 2 文脈（`contexts`）にした core。bob・carol の private 行も種に置く。
fn core_with(label: &str, contexts: Vec<PolicyContext>) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(label);
    let storage = seeded_storage(&path);
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider))
        .with_materialization_contexts(contexts)
        .with_materialization_job_limits(limits());
    (core, CleanupGuard(path))
}

fn new_core(label: &str) -> (EngineCore, CleanupGuard) {
    core_with(label, vec![ctx("alice"), public_alice()])
}

fn ddl_session() -> SessionState {
    let mut session = SessionState::default();
    session.allow_ddl();
    session
}

fn tx<'e>(
    core: &'e EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'e>,
    sql: &str,
) -> Result<crate::sql::SqlOutcome, SqlSurfaceError> {
    core.execute_sql_in_txn(&ctx("alice"), session, txn, sql)
}

fn tx_ok<'e>(
    core: &'e EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'e>,
    sql: &str,
) {
    tx(core, session, txn, sql).unwrap_or_else(|e| panic!("{sql}: {} {e}", e.wire_code()));
}

fn queue(core: &EngineCore) -> (usize, usize, usize) {
    core.materialization_queue_lens_for_test()
}

fn drain(core: &EngineCore) {
    assert_eq!(
        core.drain_materialization_jobs_for_test(10_000),
        MaterializationCycle::Idle
    );
}

fn read_as(core: &EngineCore, who: &PolicyContext) -> String {
    let mut session = SessionState::default();
    match core.execute_sql_in_session(who, &mut session, "SELECT body FROM mv") {
        Ok(o) => format!("ok {o:?}"),
        Err(e) => format!("err {} {e}", e.wire_code()),
    }
}

fn consistent(core: &EngineCore) -> bool {
    core.storage
        .verify_integrity(&IntegrityOptions::default())
        .expect("verify")
        .is_consistent()
}

/// 定義も実体も無い（読み取りが `42P01`）。
fn absent(core: &EngineCore) {
    let out = run(core, "alice", "SELECT body FROM mv");
    assert!(out.starts_with("err 42P01"), "{out}");
}

/// 実行者（alice の Public+Private）の実体だけが確定し、他文脈・他テナントは固定文言の `55000`。
fn only_the_executor_is_materialized(core: &EngineCore) {
    let alice = run(core, "alice", "SELECT body FROM mv");
    assert!(alice.starts_with("ok") && alice.contains("a1"), "{alice}");
    for out in [
        read_as(core, &public_alice()),
        run(core, "bob", "SELECT body FROM mv"),
        run(core, "carol", "SELECT body FROM mv"),
    ] {
        assert!(out.starts_with("err 55000"), "{out}");
    }
}

// intentional: docs/design/matview-materialization-boundary.md
// 3.6 の表（他文脈の初回待ちは固定文言の 55000）と 3.7 節（ジョブは COMMIT の成功後にだけ起きる）
#[test]
fn explicit_commit_queues_the_job_only_after_commit() {
    let (core, _g) = new_core("txcb-commit");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut session, &mut txn, "BEGIN");
    tx_ok(&core, &mut session, &mut txn, MV);
    // Tx の外の読み手からは、定義も印も見えず、ジョブも積まれていない。
    absent(&core);
    assert_eq!(queue(&core), (0, 0, 0));
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(queue(&core).0, 1);
    only_the_executor_is_materialized(&core);
    drain(&core);
    // Public のみの文脈は自分の見える行（alice の行は private なので空集合）だけ。bob・carol は注入外。
    let public = read_as(&core, &public_alice());
    assert!(
        public.starts_with("ok") && !public.contains("a1"),
        "{public}"
    );
    for t in ["bob", "carol"] {
        let out = run(&core, t, "SELECT body FROM mv");
        assert!(out.starts_with("err 55000"), "{t}: {out}");
    }
    assert!(consistent(&core));
}

#[test]
fn rollback_leaves_no_definition_mark_or_job() {
    let (core, _g) = new_core("txcb-rollback");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut session, &mut txn, "BEGIN");
    tx_ok(&core, &mut session, &mut txn, MV);
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    absent(&core);
    assert_eq!(queue(&core), (0, 0, 0));
    drain(&core);
    assert_eq!(queue(&core), (0, 0, 0));
    assert!(consistent(&core));
}

#[test]
fn rollback_to_a_savepoint_before_the_create_drops_the_job() {
    let (core, _g) = new_core("txcb-rbto");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut session, &mut txn, "BEGIN");
    tx_ok(&core, &mut session, &mut txn, "SAVEPOINT s");
    tx_ok(&core, &mut session, &mut txn, MV);
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO s");
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    absent(&core);
    assert_eq!(queue(&core), (0, 0, 0));
    assert!(consistent(&core));
}

#[test]
fn rollback_to_after_a_write_drops_the_job_of_an_imaged_savepoint() {
    let (core, _g) = new_core("txcb-rbto-imaged");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut session, &mut txn, "BEGIN");
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "INSERT INTO docs (id, embedding, body) VALUES (20, '[1.0, 0.0]', 'a9') USING OPERATION_ID 'op-txcb-20'",
    );
    tx_ok(&core, &mut session, &mut txn, "SAVEPOINT s");
    tx_ok(&core, &mut session, &mut txn, MV);
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO s");
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    absent(&core);
    assert_eq!(queue(&core), (0, 0, 0));
    drain(&core);
    assert!(consistent(&core));
}

#[test]
fn a_savepoint_after_the_create_keeps_the_job() {
    let (core, _g) = new_core("txcb-sp-after");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut session, &mut txn, "BEGIN");
    tx_ok(&core, &mut session, &mut txn, MV);
    tx_ok(&core, &mut session, &mut txn, "SAVEPOINT s");
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO s");
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(queue(&core).0, 1);
    only_the_executor_is_materialized(&core);
    drain(&core);
    assert!(consistent(&core));
}

#[test]
fn a_recreate_after_rollback_to_queues_exactly_one_job() {
    let (core, _g) = new_core("txcb-recreate");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut session, &mut txn, "BEGIN");
    tx_ok(&core, &mut session, &mut txn, "SAVEPOINT s");
    tx_ok(&core, &mut session, &mut txn, MV);
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO s");
    tx_ok(&core, &mut session, &mut txn, MV);
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(queue(&core).0, 1);
    drain(&core);
    let public = read_as(&core, &public_alice());
    assert!(public.starts_with("ok"), "{public}");
    assert!(consistent(&core));
}

#[test]
fn a_failed_create_then_rollback_to_leaves_no_mark_or_job() {
    // 他文脈（Public のみ）を先に評価順へ置き、実行者の評価失敗（結果行数の上限）の前に印が立つ構成。
    let (core, _g) = core_with("txcb-failed", vec![public_alice(), ctx("alice")]);
    let core = core.with_result_limits(crate::result_limits::ResultLimits::new(1));
    super::matview_job_tests::seed(&core.storage, "alice", 11, "a2");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut session, &mut txn, "BEGIN");
    tx_ok(&core, &mut session, &mut txn, "SAVEPOINT s");
    let err = tx(&core, &mut session, &mut txn, MV).expect_err("creator evaluation fails");
    assert_eq!(err.wire_code(), "54000");
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO s");
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    absent(&core);
    assert_eq!(queue(&core), (0, 0, 0));
    assert!(consistent(&core));
}

#[test]
fn a_commit_failure_by_the_duration_limit_leaves_no_definition_mark_or_job() {
    let (core, _g) = new_core("txcb-duration");
    let core = core.with_transaction_limits(TransactionLimits {
        // `CREATE` が、混雑した CI でも期限に当たらない長さにする。
        max_duration: Duration::from_secs(2),
        max_statements: 100,
    });
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut session, &mut txn, "BEGIN");
    tx_ok(&core, &mut session, &mut txn, MV);
    std::thread::sleep(Duration::from_millis(2_500));
    let err = tx(&core, &mut session, &mut txn, "COMMIT").expect_err("duration exceeded");
    assert_eq!(err.wire_code(), "54000");
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    absent(&core);
    assert_eq!(queue(&core), (0, 0, 0));
    assert!(consistent(&core));
}

#[test]
fn implicit_transaction_queues_the_job_only_after_commit_implicit() {
    let (core, _g) = new_core("txcb-implicit");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    core.begin_implicit_transaction(&mut txn, &session)
        .expect("begin implicit");
    tx_ok(&core, &mut session, &mut txn, MV);
    assert_eq!(queue(&core), (0, 0, 0));
    txn.commit_implicit(&mut session).expect("commit implicit");
    assert_eq!(queue(&core).0, 1);
    only_the_executor_is_materialized(&core);
    drain(&core);
    assert!(consistent(&core));
}

#[test]
fn implicit_abort_leaves_no_definition_mark_or_job() {
    let (core, _g) = new_core("txcb-implicit-abort");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    core.begin_implicit_transaction(&mut txn, &session)
        .expect("begin implicit");
    tx_ok(&core, &mut session, &mut txn, MV);
    txn.abort_implicit();
    absent(&core);
    assert_eq!(queue(&core), (0, 0, 0));
    assert!(consistent(&core));
}

#[test]
fn with_no_data_and_if_not_exists_noop_queue_nothing() {
    let (core, _g) = new_core("txcb-nodata");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut session, &mut txn, "BEGIN");
    tx_ok(&core, &mut session, &mut txn, NO_DATA_MV);
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(queue(&core), (0, 0, 0));
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut session, &mut txn, "BEGIN");
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE MATERIALIZED VIEW IF NOT EXISTS mv AS SELECT body FROM docs",
    );
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(queue(&core), (0, 0, 0));
    assert!(consistent(&core));
}
