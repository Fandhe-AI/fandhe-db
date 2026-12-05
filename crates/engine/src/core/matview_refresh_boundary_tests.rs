//! `REFRESH MATERIALIZED VIEW ... WITH DATA` の同期範囲と非同期範囲の分離（TABLE-42 のポインタ。Issue #3943。設計記録:
//! `docs/design/matview-materialization-boundary.md` の 3.5・3.6・3.8 節）を、alice・bob・carol の 3 テナントで
//! 検証するクレート内テスト。実行器のスレッドは engine 単体では動かないので、commit 後に積まれたジョブは
//! `drain_materialization_jobs_for_test` で流しきる（流さなければ止まったまま。途中の見え方を固定できる）。
//!
//! 固定すること:
//! - 実行者の文脈だけが同期で入れ替わり、他文脈は旧実体を返し続け、印が新しい版へ打ち直される
//! - ジョブの完了後に他文脈が新しい実体を返し、印が消える。失敗した文脈は旧実体のまま印が「失敗」になる
//! - 現行の世代に旧実体が無い文脈の初回は固定文言の `55000`（`WITH NO DATA` の後も同じ）
//! - 他文脈の本文・量が、実行者の成否・SQLSTATE・文言に表れない
//! - 版を進めても指紋・portal の同一性・`relation_revision` が変わらない
//! - 古い版のジョブが新しい版の印を消さず、実行者自身の古い印は同じ txn で消える
//! - 破損した他文脈の印があるときは、固定文言の `XX000` で何も確定しない

use super::matview_executor::{MaterializationCycle, MaterializationJobLimits};
use super::matview_job::{JobDiscard, MaterializationJobOutcome as Outcome};
use super::matview_job_tests::{
    job, key, new_core, run, run_ok, seed, select, set_lineage, stamp_at, MV,
};
use super::EngineCore;
use crate::catalog::materialized::lineage::MatviewLineage;
use crate::catalog::materialized::materialization_marks::{read_mark_in, MarkState};
use crate::catalog::materialized::test_support::lineage_of;
use crate::catalog::privilege::{relation_definition_fingerprint_in_txn, relation_identity_in_txn};
use crate::storage::integrity::IntegrityOptions;
use crate::test_util::temp_db::CleanupGuard;
use redb::ReadableDatabase as _;
use std::time::Duration;

const NO_DATA_MV: &str = "CREATE MATERIALIZED VIEW mv AS SELECT body FROM docs WITH NO DATA";
const REFRESH: &str = "REFRESH MATERIALIZED VIEW mv";

/// 再試行 0 回・待ち 0（失敗を待たずに流しきれる）。`rows` は 1 文脈あたりのジョブの行数上限。
fn limits(rows: usize) -> MaterializationJobLimits {
    MaterializationJobLimits::new(rows, Duration::from_secs(60), 0, Duration::ZERO).expect("limits")
}

fn core_with(label: &str, rows: usize) -> (EngineCore, CleanupGuard) {
    let (core, g) = new_core(label);
    (core.with_materialization_job_limits(limits(rows)), g)
}

fn drain(core: &EngineCore) {
    assert_eq!(
        core.drain_materialization_jobs_for_test(10_000),
        MaterializationCycle::Idle
    );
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

#[test]
fn other_contexts_keep_their_old_entity_until_the_job_completes() {
    let (core, _g) = core_with("rb-pending", usize::MAX);
    run_ok(&core, "alice", MV);
    drain(&core);
    let before = lineage_of(&core.storage, "mv");
    seed(&core.storage, "alice", 10, "a2");
    seed(&core.storage, "bob", 20, "b2");
    seed(&core.storage, "carol", 30, "c2");
    run_ok(&core, "alice", REFRESH);
    let lin = lineage_of(&core.storage, "mv");
    assert_eq!(lin.generation, before.generation);
    assert_eq!(lin.version, before.version + 1);
    rows_of(&select(&core, "alice"), &["a1", "a2"], &["b1", "c1"]);
    // 他文脈は新しい行も他テナントの行も含まない旧実体を返す。
    rows_of(&select(&core, "bob"), &["b1"], &["b2", "a1", "a2", "c1"]);
    rows_of(&select(&core, "carol"), &["c1"], &["c2", "a1", "a2", "b1"]);
    assert_eq!(mark(&core, lin, "alice"), None);
    assert_eq!(
        mark(&core, lin, "bob"),
        Some((MarkState::Pending, lin.version))
    );
    assert_eq!(
        mark(&core, lin, "carol"),
        Some((MarkState::Pending, lin.version))
    );
    drain(&core);
    rows_of(
        &select(&core, "bob"),
        &["b1", "b2"],
        &["a1", "a2", "c1", "c2"],
    );
    rows_of(
        &select(&core, "carol"),
        &["c1", "c2"],
        &["a1", "a2", "b1", "b2"],
    );
    for t in ["alice", "bob", "carol"] {
        assert_eq!(mark(&core, lin, t), None);
    }
    assert!(consistent(&core));
}

#[test]
fn a_failing_context_keeps_its_old_entity_and_is_marked_failed() {
    // ジョブの行数上限を超えるのは bob だけ（実行者の評価は結果行数の上限で、ジョブの上限とは別）。
    let (core, _g) = core_with("rb-failed", 2);
    run_ok(&core, "alice", MV);
    drain(&core);
    seed(&core.storage, "bob", 21, "b2");
    seed(&core.storage, "bob", 22, "b3");
    seed(&core.storage, "carol", 30, "c2");
    // 実行者の応答は、他文脈の失敗に左右されない。
    run_ok(&core, "alice", REFRESH);
    let lin = lineage_of(&core.storage, "mv");
    drain(&core);
    assert_eq!(
        mark(&core, lin, "bob"),
        Some((MarkState::Failed, lin.version))
    );
    rows_of(&select(&core, "bob"), &["b1"], &["b2", "b3"]);
    rows_of(&select(&core, "carol"), &["c1", "c2"], &["b1"]);
    assert_eq!(mark(&core, lin, "carol"), None);
}

// intentional: docs/design/matview-materialization-boundary.md
// 3.6 の表（現行の世代に旧実体が無い文脈の初回は、更新待ちでも固定文言の 55000）
#[test]
fn a_context_without_an_old_entity_reads_55000_until_its_first_job_completes() {
    let (core, _g) = core_with("rb-first", usize::MAX);
    run_ok(&core, "alice", NO_DATA_MV);
    run_ok(&core, "alice", REFRESH);
    assert!(select(&core, "alice").contains("a1"));
    for t in ["bob", "carol"] {
        assert!(select(&core, t).starts_with("err 55000"), "{t}");
    }
    drain(&core);
    rows_of(&select(&core, "bob"), &["b1"], &["a1", "c1"]);
    rows_of(&select(&core, "carol"), &["c1"], &["a1", "b1"]);
}

// intentional: docs/design/matview-materialization-boundary.md
// 3.6 の表と 10 節の決定（WITH NO DATA の後は全文脈が 55000。旧実体は更新待ちとして復活させない。物理削除は掃除ジョブ）
#[test]
fn with_no_data_hides_every_context_and_old_entities_do_not_come_back() {
    let (core, _g) = core_with("rb-nodata", usize::MAX);
    run_ok(&core, "alice", MV);
    drain(&core);
    run_ok(&core, "alice", &format!("{REFRESH} WITH NO DATA"));
    for t in ["alice", "bob", "carol"] {
        assert!(select(&core, t).starts_with("err 55000"), "{t}");
    }
    run_ok(&core, "alice", REFRESH);
    for t in ["bob", "carol"] {
        assert!(select(&core, t).starts_with("err 55000"), "{t}");
    }
    drain(&core);
    rows_of(&select(&core, "bob"), &["b1"], &["a1", "c1"]);
    rows_of(&select(&core, "carol"), &["c1"], &["a1", "b1"]);
}

/// 他文脈の本文・量が異なる 2 つの世界で、実行者の応答（成否・SQLSTATE・文言）を集める。
fn executor_outcomes(label: &str, heavy_others: bool) -> Vec<String> {
    let (core, _g) = core_with(label, 2);
    run_ok(&core, "alice", MV);
    drain(&core);
    if heavy_others {
        // bob はジョブの上限超過・重複・多数行、carol は行を追加。
        for (id, body) in [(21, "b1"), (22, "b3"), (23, "b4")] {
            seed(&core.storage, "bob", id, body);
        }
        seed(&core.storage, "carol", 30, "c2");
    }
    let mut out = vec![
        run(&core, "alice", REFRESH),
        run(&core, "alice", &format!("{REFRESH} WITH DATA")),
        // 一意索引が無いので CONCURRENTLY は 55000。
        run(&core, "alice", "REFRESH MATERIALIZED VIEW CONCURRENTLY mv"),
        run(&core, "alice", &format!("{REFRESH} WITH NO DATA")),
        // 未実体化の CONCURRENTLY は 0A000。
        run(&core, "alice", "REFRESH MATERIALIZED VIEW CONCURRENTLY mv"),
        run(&core, "alice", REFRESH),
    ];
    drain(&core);
    out.push(run(&core, "alice", REFRESH));
    out
}

// intentional: docs/design/create-view.md
// CONCURRENTLY の前提検査（未実体化 0A000・適格な一意索引なし 55000）は PostgreSQL と同順の仕様。
#[test]
fn executor_outcome_does_not_depend_on_other_contexts_bodies_or_volume() {
    let light = executor_outcomes("rb-obs-light", false);
    let heavy = executor_outcomes("rb-obs-heavy", true);
    assert_eq!(light, heavy);
    assert!(light[0].starts_with("ok"));
    assert!(light[2].starts_with("err 55000"), "{}", light[2]);
    assert!(light[4].starts_with("err 0A000"), "{}", light[4]);
}

#[test]
fn a_stale_version_job_does_not_remove_a_newer_mark_and_the_executors_old_mark_is_removed() {
    let (core, _g) = core_with("rb-race", usize::MAX);
    run_ok(&core, "alice", MV);
    drain(&core);
    run_ok(&core, "alice", REFRESH);
    let v1 = lineage_of(&core.storage, "mv");
    // carol の印は v1 のまま、carol 自身が REFRESH する（実行者自身の古い印は同じ txn で消える）。
    assert_eq!(
        mark(&core, v1, "carol"),
        Some((MarkState::Pending, v1.version))
    );
    seed(&core.storage, "bob", 20, "b2");
    run_ok(&core, "carol", REFRESH);
    let v2 = lineage_of(&core.storage, "mv");
    assert_eq!(v2.version, v1.version + 1);
    assert_eq!(mark(&core, v2, "carol"), None);
    assert_eq!(
        mark(&core, v2, "bob"),
        Some((MarkState::Pending, v2.version))
    );
    // v1 のジョブは v2 の印を消さない。
    assert_eq!(
        core.run_materialization_job(&job("mv", v1, "bob")),
        Ok(Outcome::Discarded(JobDiscard::VersionMismatch))
    );
    assert_eq!(
        mark(&core, v2, "bob"),
        Some((MarkState::Pending, v2.version))
    );
    drain(&core);
    rows_of(&select(&core, "bob"), &["b1", "b2"], &["a1", "c1"]);
    for t in ["alice", "bob", "carol"] {
        assert_eq!(mark(&core, v2, t), None);
    }
}

#[test]
fn bumping_the_version_keeps_fingerprint_identity_and_revision() {
    let (core, _g) = core_with("rb-identity", usize::MAX);
    run_ok(&core, "alice", MV);
    drain(&core);
    let snap = |c: &EngineCore| {
        let rt = c.storage.db().begin_read().expect("read");
        (
            relation_definition_fingerprint_in_txn(&rt, &["mv".to_string()]).expect("fp"),
            relation_identity_in_txn(&rt, "mv").expect("identity"),
            crate::catalog::relation_revision::relation_revision_in_txn(&rt, "mv").expect("rev"),
        )
    };
    let before = snap(&core);
    let lin = lineage_of(&core.storage, "mv");
    run_ok(&core, "alice", REFRESH);
    assert_eq!(lineage_of(&core.storage, "mv").version, lin.version + 1);
    assert_eq!(snap(&core), before);
    drain(&core);
    assert_eq!(snap(&core), before);
}

#[test]
fn a_corrupt_newer_mark_of_another_context_aborts_with_a_fixed_internal_error() {
    let (core, _g) = core_with("rb-corrupt", usize::MAX);
    run_ok(&core, "alice", MV);
    drain(&core);
    let lin = lineage_of(&core.storage, "mv");
    seed(&core.storage, "alice", 10, "a2");
    // bob の印だけを、定義より新しい版で置く（破損の再現）。
    let newer = MatviewLineage {
        generation: lin.generation,
        version: lin.version + 5,
    };
    set_lineage(&core, "mv", newer);
    stamp_at(&core, "mv", newer, "bob");
    set_lineage(&core, "mv", lin);
    let out = run(&core, "alice", REFRESH);
    assert!(out.starts_with("err XX000"), "{out}");
    for forbidden in ["bob", "alice", "carol", "version", "generation"] {
        assert!(!out.contains(forbidden), "{out}");
    }
    // 何も確定していない（版・実行者の旧実体・bob の印）。
    assert_eq!(lineage_of(&core.storage, "mv"), lin);
    assert!(!select(&core, "alice").contains("a2"));
    assert_eq!(
        mark(&core, newer, "bob"),
        Some((MarkState::Pending, newer.version))
    );
}
