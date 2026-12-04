//! autocommit の `CREATE MATERIALIZED VIEW ... WITH DATA` の同期範囲と非同期範囲の分離（TABLE-42 のポインタ。
//! Issue #3944。設計記録: `docs/design/matview-materialization-boundary.md` の 3.1・3.3・3.6・3.8 節）を、
//! alice・bob・carol の 3 テナントで検証するクレート内テスト。実行器のスレッドは engine 単体では動かないので、
//! commit 後に積まれたジョブは `drain_materialization_jobs_for_test` で流しきる（流さなければ止まったまま）。
//!
//! 固定すること:
//! - 実行者の文脈だけが同期で実体化され、他文脈は印だけが立ち、流すまで固定文言の `55000`
//! - 他文脈のジョブの失敗・停止が、実行者の成否・SQLSTATE・文言・行数に表れない
//! - 実行者の文脈の評価失敗は実行者へ返り、定義も印もキューも残らない
//! - `WITH NO DATA` と注入集合の無い構成は印もジョブも作らない
//! - 古い版のジョブが、後の `REFRESH` の結果を上書きしない

use super::matview_executor::{MaterializationCycle, MaterializationJobLimits, TestInjection};
use super::matview_job::{JobDiscard, JobFailure, MaterializationJobOutcome as Outcome};
use super::matview_job_tests::{
    ctx, job, key, new_core, new_core_with, run, run_ok, seed, select, MV, TENANTS,
};
use super::EngineCore;
use crate::catalog::materialized::lineage::MatviewLineage;
use crate::catalog::materialized::materialization_marks::{read_mark_in, MarkState};
use crate::catalog::materialized::test_support::lineage_of;
use crate::result_limits::ResultLimits;
use crate::storage::integrity::IntegrityOptions;
use crate::test_util::temp_db::CleanupGuard;
use redb::ReadableDatabase as _;
use std::time::Duration;

const NO_DATA_MV: &str = "CREATE MATERIALIZED VIEW mv AS SELECT body FROM docs WITH NO DATA";

/// 再試行 0 回・待ち 0（失敗を待たずに流しきれる）。
fn limits() -> MaterializationJobLimits {
    MaterializationJobLimits::new(usize::MAX, Duration::from_secs(60), 0, Duration::ZERO)
        .expect("limits")
}

fn core_with(label: &str) -> (EngineCore, CleanupGuard) {
    let (core, g) = new_core(label);
    (core.with_materialization_job_limits(limits()), g)
}

fn drain(core: &EngineCore) -> MaterializationCycle {
    core.drain_materialization_jobs_for_test(10_000)
}

fn mark(core: &EngineCore, lineage: MatviewLineage, tenant: &str) -> Option<(MarkState, u64)> {
    let rt = core.storage.db().begin_read().expect("read");
    read_mark_in(&rt, "mv", lineage.generation, &key(tenant))
        .expect("read mark")
        .map(|m| (m.state, m.version))
}

fn consistent(core: &EngineCore) -> bool {
    core.storage
        .verify_integrity(&IntegrityOptions::default())
        .expect("verify")
        .is_consistent()
}

/// 本文の行（`a1` 等）が出力に現れるか。他テナントの行が混ざらないことの確認に使う。
fn rows_of(out: &str, present: &[&str], absent: &[&str]) {
    for p in present {
        assert!(out.contains(p), "{p} must be present: {out}");
    }
    for a in absent {
        assert!(!out.contains(a), "{a} must be absent: {out}");
    }
}

// intentional: docs/design/matview-materialization-boundary.md
// 3.6 の表（初回待ちは固定文言の 55000。WITH NO DATA の未実体化と同じ文言）
#[test]
fn only_the_creators_context_is_materialized_in_the_statement() {
    let (core, _g) = core_with("cb-sync");
    let out = run(&core, "alice", MV);
    assert!(out.starts_with("ok"), "{out}");
    let lin = lineage_of(&core.storage, "mv");
    rows_of(&select(&core, "alice"), &["a1"], &["b1", "c1"]);
    let no_data = {
        let (nd, _g2) = core_with("cb-sync-nodata");
        run_ok(&nd, "alice", NO_DATA_MV);
        select(&nd, "bob")
    };
    for t in ["bob", "carol"] {
        let r = select(&core, t);
        assert!(r.starts_with("err 55000"), "{t}: {r}");
        assert_eq!(r, no_data, "same text as the unpopulated state");
        assert_eq!(mark(&core, lin, t), Some((MarkState::Pending, lin.version)));
    }
    assert_eq!(mark(&core, lin, "alice"), None);
    assert_eq!(core.materialization_queue_lens_for_test().0, 1);
    drain(&core);
    rows_of(&select(&core, "bob"), &["b1"], &["a1", "c1"]);
    rows_of(&select(&core, "carol"), &["c1"], &["a1", "b1"]);
    for t in TENANTS {
        assert_eq!(mark(&core, lin, t), None, "{t}");
    }
    assert!(consistent(&core));
}

/// 他文脈のジョブを失敗・停止させる構成（または他文脈が空の構成）で、実行者の応答を返す。
fn creator_outcome(label: &str, others_empty: bool, inject: Option<TestInjection>) -> String {
    let (core, _g) = core_with(label);
    if others_empty {
        run_ok(&core, "bob", "DELETE FROM docs");
        run_ok(&core, "carol", "DELETE FROM docs");
    }
    if let Some(inj) = inject {
        core.set_materialization_injection_for_test(move |k| (k != &key("alice")).then_some(inj));
    }
    run(&core, "alice", MV)
}

// intentional: docs/design/matview-materialization-boundary.md
// 3.6 の表（初回失敗は初回待ちと同じ固定文言の 55000）と 3.8 節（実行者の応答は他文脈に依存しない）
#[test]
fn another_contexts_failure_or_stall_is_not_observable_by_the_creator() {
    let empty = creator_outcome("cb-obs-empty", true, None);
    let failing = creator_outcome(
        "cb-obs-fail",
        false,
        Some(TestInjection::Fail(JobFailure::EvaluationFailed)),
    );
    let slow = creator_outcome(
        "cb-obs-slow",
        false,
        Some(TestInjection::Fail(JobFailure::DurationExceeded)),
    );
    let panicking = creator_outcome("cb-obs-panic", false, Some(TestInjection::Panic));
    assert!(empty.starts_with("ok"), "{empty}");
    assert_eq!(empty, failing);
    assert_eq!(empty, slow);
    assert_eq!(empty, panicking);

    // 失敗は流した後の bob にだけ表れ、固定文言の 55000（初回待ちと同じ）。carol・alice は影響を受けない。
    let (core, _g) = core_with("cb-obs-after");
    core.set_materialization_injection_for_test(|k| {
        (k == &key("bob")).then_some(TestInjection::Fail(JobFailure::EvaluationFailed))
    });
    run_ok(&core, "alice", MV);
    let lin = lineage_of(&core.storage, "mv");
    let alice_before = select(&core, "alice");
    let waiting = select(&core, "bob");
    drain(&core);
    let failed = select(&core, "bob");
    assert!(failed.starts_with("err 55000"), "{failed}");
    assert_eq!(failed, waiting);
    assert_eq!(
        mark(&core, lin, "bob"),
        Some((MarkState::Failed, lin.version))
    );
    rows_of(&select(&core, "carol"), &["c1"], &["a1", "b1"]);
    assert_eq!(select(&core, "alice"), alice_before);
    assert!(consistent(&core));
}

#[test]
fn a_creator_evaluation_failure_leaves_no_definition_mark_or_job() {
    let (core, _g) = new_core("cb-own-fail");
    // alice の可視行が結果行数の上限（1）を超える。
    let core = core.with_result_limits(ResultLimits::new(1));
    seed(&core.storage, "alice", 11, "a2");
    let out = run(&core, "alice", MV);
    assert!(out.starts_with("err 54000"), "{out}");
    assert!(run(&core, "alice", "SELECT body FROM mv").starts_with("err 42P01"));
    assert_eq!(core.materialization_queue_lens_for_test(), (0, 0, 0));
    let rt = core.storage.db().begin_read().expect("read");
    assert!(
        crate::catalog::materialized::lineage::read_lineage_in(&rt, "mv")
            .expect("lineage")
            .is_none()
    );
    drop(rt);
    assert!(consistent(&core));
}

#[test]
fn restart_before_the_jobs_run_is_recovered_by_the_resume() {
    let (core, g) = core_with("cb-restart");
    run_ok(&core, "alice", MV);
    let path = g.0.clone();
    drop(core);
    let core = EngineCore::from_storage(
        crate::storage::Storage::open(&path).expect("reopen"),
        Box::new(crate::kernel::CpuScalarProvider),
    )
    .with_materialization_contexts(TENANTS.iter().map(|t| ctx(t)).collect())
    .with_materialization_job_limits(limits());
    assert!(select(&core, "bob").starts_with("err 55000"));
    core.request_materialization_resume();
    drain(&core);
    rows_of(&select(&core, "bob"), &["b1"], &["a1"]);
    rows_of(&select(&core, "carol"), &["c1"], &["a1"]);
}

#[test]
fn with_no_data_writes_neither_marks_nor_jobs() {
    let (core, _g) = core_with("cb-nodata");
    run_ok(&core, "alice", NO_DATA_MV);
    let lin = lineage_of(&core.storage, "mv");
    assert_eq!(lin.version, 1);
    for t in TENANTS {
        assert_eq!(mark(&core, lin, t), None, "{t}");
        assert!(select(&core, t).starts_with("err 55000"), "{t}");
    }
    assert_eq!(core.materialization_queue_lens_for_test(), (0, 0, 0));
}

#[test]
fn a_creator_outside_the_injected_set_gets_the_same_response_as_before() {
    let (core, _g) = new_core_with("cb-outside", Some(&["bob", "carol"]));
    let core = core.with_materialization_job_limits(limits());
    run_ok(&core, "alice", MV);
    let lin = lineage_of(&core.storage, "mv");
    for t in ["bob", "carol"] {
        assert_eq!(mark(&core, lin, t), Some((MarkState::Pending, lin.version)));
    }
    assert!(select(&core, "alice").starts_with("err 55000"));
    drain(&core);
    rows_of(&select(&core, "bob"), &["b1"], &["a1"]);
    rows_of(&select(&core, "carol"), &["c1"], &["a1"]);
}

#[test]
fn without_an_injected_set_no_mark_or_job_is_written() {
    let (core, _g) = new_core_with("cb-noinject", None);
    run_ok(&core, "alice", MV);
    let lin = lineage_of(&core.storage, "mv");
    assert_eq!(mark(&core, lin, "alice"), None);
    assert_eq!(core.materialization_queue_lens_for_test(), (0, 0, 0));
    rows_of(&select(&core, "alice"), &["a1"], &["b1"]);
    assert!(select(&core, "bob").starts_with("err 55000"));
}

#[test]
fn too_many_contexts_is_rejected_before_anything_is_written() {
    let (core, _g) = new_core_with("cb-many", None);
    let many: Vec<_> = (0..=crate::catalog::materialized::MAX_MATVIEW_CONTEXTS)
        .map(|i| ctx(&format!("t{i}")))
        .collect();
    let core = core.with_materialization_contexts(many);
    let out = run(&core, "alice", MV);
    assert!(out.starts_with("err 54000"), "{out}");
    assert!(run(&core, "alice", "SELECT body FROM mv").starts_with("err 42P01"));
    assert_eq!(core.materialization_queue_lens_for_test(), (0, 0, 0));
}

#[test]
fn a_stale_version_job_does_not_overwrite_a_later_refresh() {
    let (core, _g) = core_with("cb-stale");
    run_ok(&core, "alice", MV);
    let v1 = lineage_of(&core.storage, "mv");
    // 版 1 のジョブは流さず、bob の行を足してから実行者が REFRESH する（版 2 の印へ打ち直し）。
    seed(&core.storage, "bob", 20, "b2");
    run_ok(&core, "alice", "REFRESH MATERIALIZED VIEW mv");
    let v2 = lineage_of(&core.storage, "mv");
    assert_eq!(v2.version, v1.version + 1);
    assert_eq!(
        core.run_materialization_job(&job("mv", v1, "bob")),
        Ok(Outcome::Discarded(JobDiscard::VersionMismatch))
    );
    assert_eq!(
        mark(&core, v2, "bob"),
        Some((MarkState::Pending, v2.version))
    );
    drain(&core);
    rows_of(&select(&core, "bob"), &["b1", "b2"], &["a1"]);

    // 逆順: 新しい版が先に完了した後に古い版のジョブが来ても、実体は新しいまま。
    let (core, _g) = core_with("cb-stale-rev");
    run_ok(&core, "alice", MV);
    let v1 = lineage_of(&core.storage, "mv");
    seed(&core.storage, "bob", 20, "b2");
    run_ok(&core, "alice", "REFRESH MATERIALIZED VIEW mv");
    let v2 = lineage_of(&core.storage, "mv");
    drain(&core);
    let done = select(&core, "bob");
    let out = core.run_materialization_job(&job("mv", v1, "bob"));
    assert!(matches!(out, Ok(Outcome::Discarded(_))), "{out:?}");
    assert_eq!(select(&core, "bob"), done);
    rows_of(&done, &["b1", "b2"], &["a1"]);
    assert_eq!(mark(&core, v2, "bob"), None);
}
