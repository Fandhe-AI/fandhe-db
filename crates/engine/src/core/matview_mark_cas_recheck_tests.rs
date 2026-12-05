//! 印の比較つき削除と注入集合の再確認を alice・bob・carol で通しに固定するクレート内テスト
//! （TABLE-42。設計記録 `docs/design/matview-materialization-boundary.md` の 3.2・3.4・3.8・5 節）。
//!
//! 単独ジョブ・失敗の注入・キュー件数の観測は `#[cfg(test)]` の入口に限るためクレート内に置く。
//! 停止は「サイクルを呼ばないこと」で表し、待ちは 0 で時計に依存しない。外した文脈の旧実体が実行者へ
//! 現れないことは #3866 の AC1(d) が固定済みで、ここでは印・ジョブ・掃除による書き直しの無さに絞る。
//!
//! 固定すること:
//! - `REFRESH` を 2 回続けても、古い版のジョブ（展開済み・再試行待ち・単独・失敗への移行）は新しい印を消さない
//! - 新しい版のジョブは commit の直後（実行器）と開き直し（印からの再開）のどちらでも実体化される
//! - 外した文脈の実体と印は掃除の後に書き直されず、再開と掃除の順序によらず結果が同じ
//! - 1 文脈の印の操作は他文脈の実体・印・有効性・読み取りに触れない

use super::matview_executor::{MaterializationCycle, MaterializationJobLimits, TestInjection};
use super::matview_job::{JobDiscard, JobFailure, MaterializationJobOutcome as Outcome};
use super::matview_job_tests::{
    ctx, job, key, mark_exists, raw_state, run_ok, seeded_storage, select, set_lineage, stamp,
    stamp_at, RawState, MV, TENANTS,
};
use super::EngineCore;
use crate::catalog::materialized::lineage::MatviewLineage;
use crate::catalog::materialized::materialization_marks::{read_mark_in, MarkState};
use crate::catalog::materialized::test_support::lineage_of;
use crate::kernel::CpuScalarProvider;
use crate::storage::{IntegrityOptions, Storage};
use crate::test_util::temp_db::{unique_db_path, CleanupGuard};
use redb::ReadableDatabase as _;
use std::path::Path;
use std::time::Duration;

const REFRESH: &str = "REFRESH MATERIALIZED VIEW mv";

fn limits(retries: u32) -> MaterializationJobLimits {
    MaterializationJobLimits::new(usize::MAX, Duration::from_secs(60), retries, Duration::ZERO)
        .expect("limits")
}

/// 1 回目の起動（基表・各テナントの行つき）。
fn first_boot(path: &Path, injected: &[&str], retries: u32) -> EngineCore {
    EngineCore::from_storage(seeded_storage(path), Box::new(CpuScalarProvider))
        .with_materialization_contexts(injected.iter().map(|t| ctx(t)).collect())
        .with_materialization_job_limits(limits(retries))
}

/// 開き直し（注入集合を差し替えられる）。
fn reopen(path: &Path, injected: &[&str]) -> EngineCore {
    EngineCore::from_storage(
        Storage::open(path).expect("reopen"),
        Box::new(CpuScalarProvider),
    )
    .with_materialization_contexts(injected.iter().map(|t| ctx(t)).collect())
    .with_materialization_job_limits(limits(3))
}

fn drain(core: &EngineCore) {
    assert_eq!(
        core.drain_materialization_jobs_for_test(10_000),
        MaterializationCycle::Idle
    );
}

/// 起動処理と同じ順（掃除 → 再開）で要求し、流しきる。
fn settle(core: &EngineCore) {
    core.request_matview_startup_sweep();
    core.request_materialization_resume();
    drain(core);
}

fn set_bodies(core: &EngineCore, suffix: &str) {
    for (t, id) in [("alice", 1), ("bob", 2), ("carol", 3)] {
        run_ok(
            core,
            t,
            &format!("UPDATE docs SET body = '{t}-{suffix}' WHERE id = {id}"),
        );
    }
}

fn mark(core: &EngineCore, lineage: MatviewLineage, tenant: &str) -> Option<(MarkState, u64)> {
    let rt = core.storage.db().begin_read().expect("read");
    read_mark_in(&rt, "mv", lineage.generation, &key(tenant))
        .expect("read mark")
        .map(|m| (m.state, m.version))
}

fn all_raw(core: &EngineCore) -> Vec<RawState> {
    TENANTS.iter().map(|t| raw_state(core, "mv", t)).collect()
}

fn all_select(core: &EngineCore) -> Vec<String> {
    TENANTS.iter().map(|t| select(core, t)).collect()
}

fn consistent(core: &EngineCore) -> bool {
    core.storage
        .verify_integrity(&IntegrityOptions::default())
        .expect("verify")
        .is_consistent()
}

/// `t` が自分の本文 `<t>-<suffix>` だけを読み、他テナントの本文を含まない。
fn reads_only(out: &str, t: &str, suffix: &str) {
    assert!(out.contains(&format!("{t}-{suffix}")), "{t}: {out}");
    for other in TENANTS.iter().filter(|o| **o != t) {
        assert!(!out.contains(other), "{t}: {out}");
    }
}

/// alice が CREATE して流しきり、本文 `-v2` で alice が REFRESH（版 v2）した状態。ジョブは流さない。
fn after_first_refresh(label: &str, retries: u32) -> (EngineCore, CleanupGuard, MatviewLineage) {
    let path = unique_db_path(label);
    let guard = CleanupGuard(path.clone());
    let core = first_boot(&path, &TENANTS, retries);
    set_bodies(&core, "v1");
    run_ok(&core, "alice", MV);
    drain(&core);
    set_bodies(&core, "v2");
    run_ok(&core, "alice", REFRESH);
    let v2 = lineage_of(&core.storage, "mv");
    (core, guard, v2)
}

/// 本文を `-v3` にして `executor` が 2 回目の REFRESH（版 v3）をする。
fn second_refresh(core: &EngineCore, executor: &str) -> MatviewLineage {
    set_bodies(core, "v3");
    run_ok(core, executor, REFRESH);
    lineage_of(&core.storage, "mv")
}

fn assert_final_v3(core: &EngineCore, v3: MatviewLineage) {
    for t in ["bob", "carol"] {
        let out = select(core, t);
        reads_only(&out, t, "v3");
        assert!(!out.contains("-v2"), "{t}: {out}");
    }
    for t in TENANTS {
        assert!(!mark_exists(core, "mv", v3.generation, t), "{t}");
    }
    assert!(consistent(core));
}

/// 展開済み・再試行待ち・単独の古い版のジョブは、打ち直された新しい版の印を消さない。
/// 2 回目の実行者が alice の場合と bob（自身の古い印は同じ txn で消える）の場合の両方。
// intentional: docs/design/matview-materialization-boundary.md
#[test]
fn stale_version_jobs_never_remove_the_restamped_mark() {
    for second in ["alice", "bob"] {
        // 経路 a: 展開済み（キュー上）の古い版のジョブ。
        let (core, _g, v2) = after_first_refresh(&format!("cas-a-{second}"), 3);
        core.run_materialization_cycle(Duration::ZERO);
        assert_eq!(core.materialization_queue_lens_for_test(), (0, 2, 0));
        let v3 = second_refresh(&core, second);
        assert_eq!(v3.version, v2.version + 1);
        drain(&core);
        assert_final_v3(&core, v3);

        // 経路 b: 再試行待ちの古い版のジョブ。
        let (core, _g, _v2) = after_first_refresh(&format!("cas-b-{second}"), 3);
        core.set_materialization_injection_for_test(|k| {
            (*k == key("bob")).then_some(TestInjection::Fail(JobFailure::EvaluationFailed))
        });
        core.run_materialization_cycle(Duration::ZERO);
        core.run_materialization_cycle(Duration::ZERO);
        assert_eq!(core.materialization_queue_lens_for_test(), (0, 2, 0));
        let v3 = second_refresh(&core, second);
        core.set_materialization_injection_for_test(|_| None);
        drain(&core);
        assert_final_v3(&core, v3);

        // 経路 c: 単独の古い版のジョブは何も書かず、新しい印はバイト一致のまま残る。
        let (core, _g, v2) = after_first_refresh(&format!("cas-c-{second}"), 3);
        let v3 = second_refresh(&core, second);
        for t in ["bob", "carol"] {
            let raw = all_raw(&core);
            let m = mark(&core, v3, t);
            assert_eq!(
                core.run_materialization_job(&job("mv", v2, t)),
                Ok(Outcome::Discarded(JobDiscard::VersionMismatch))
            );
            assert_eq!(all_raw(&core), raw, "{second}/{t}");
            assert_eq!(mark(&core, v3, t), m);
            if second == "alice" {
                assert_eq!(m, Some((MarkState::Pending, v3.version)), "{t}");
            }
        }
        drain(&core);
        assert_final_v3(&core, v3);
    }
}

/// 失敗への移行の項目が古い版のまま残っていても、打ち直された新しい印を「失敗」にしない。
// intentional: docs/design/matview-materialization-boundary.md
#[test]
fn stale_version_failure_transition_does_not_fail_the_new_mark() {
    let (core, _g, v2) = after_first_refresh("cas-transition", 0);
    core.set_materialization_injection_for_test(|k| {
        (*k == key("bob")).then_some(TestInjection::Fail(JobFailure::EvaluationFailed))
    });
    let mut guard = 0;
    while core.materialization_queue_lens_for_test().2 == 0 {
        core.run_materialization_cycle(Duration::ZERO);
        guard += 1;
        assert!(guard < 100, "transition must be queued");
    }
    let v3 = second_refresh(&core, "alice");
    assert_eq!(v3.version, v2.version + 1);
    // 展開（新しい版を先に作る）の後、古い版の移行が走る。ジョブはまだ走っていない。
    core.run_materialization_cycle(Duration::ZERO);
    let alice = raw_state(&core, "mv", "alice");
    let carol = raw_state(&core, "mv", "carol");
    let sel = (select(&core, "alice"), select(&core, "carol"));
    assert_eq!(core.materialization_queue_lens_for_test().2, 1);
    core.run_materialization_cycle(Duration::ZERO);
    assert_eq!(core.materialization_queue_lens_for_test().2, 0);
    assert_eq!(
        mark(&core, v3, "bob"),
        Some((MarkState::Pending, v3.version))
    );
    assert_eq!(raw_state(&core, "mv", "alice"), alice);
    assert_eq!(raw_state(&core, "mv", "carol"), carol);
    assert_eq!((select(&core, "alice"), select(&core, "carol")), sel);
    core.set_materialization_injection_for_test(|_| None);
    drain(&core);
    assert_final_v3(&core, v3);
    reads_only(&select(&core, "alice"), "alice", "v3");
}

/// 新しい版のジョブは、実行器（commit の直後）と開き直し（印からの再開）のどちらでも起動される。
/// 古い版が「失敗」だった場合も、打ち直し後の開き直しで再開される。
// intentional: docs/design/matview-materialization-boundary.md
#[test]
fn newest_version_job_starts_from_commit_and_from_reopen() {
    // 実行器の経路。
    let (core, _g, _v2) = after_first_refresh("cas-start-commit", 3);
    let v3 = second_refresh(&core, "alice");
    assert!(core.materialization_queue_lens_for_test().0 >= 1);
    drain(&core);
    assert_final_v3(&core, v3);

    // 開き直しの経路（流さずに drop し、印だけから再開する）。
    let path = unique_db_path("cas-start-reopen");
    let _g2 = CleanupGuard(path.clone());
    let v3 = {
        let core = first_boot(&path, &TENANTS, 3);
        set_bodies(&core, "v1");
        run_ok(&core, "alice", MV);
        drain(&core);
        set_bodies(&core, "v2");
        run_ok(&core, "alice", REFRESH);
        second_refresh(&core, "alice")
    };
    let core = reopen(&path, &TENANTS);
    let alice = raw_state(&core, "mv", "alice");
    settle(&core);
    assert_eq!(raw_state(&core, "mv", "alice"), alice);
    assert_final_v3(&core, v3);

    // 古い版が「失敗」: 再試行 0 で bob を失敗にし、打ち直してから開き直す。
    let path = unique_db_path("cas-start-failed");
    let _g3 = CleanupGuard(path.clone());
    let v3 = {
        let core = first_boot(&path, &TENANTS, 0);
        set_bodies(&core, "v1");
        run_ok(&core, "alice", MV);
        drain(&core);
        set_bodies(&core, "v2");
        core.set_materialization_injection_for_test(|k| {
            (*k == key("bob")).then_some(TestInjection::Fail(JobFailure::EvaluationFailed))
        });
        run_ok(&core, "alice", REFRESH);
        drain(&core);
        let v2 = lineage_of(&core.storage, "mv");
        assert_eq!(
            mark(&core, v2, "bob"),
            Some((MarkState::Failed, v2.version))
        );
        second_refresh(&core, "alice")
    };
    let core = reopen(&path, &TENANTS);
    settle(&core);
    assert_final_v3(&core, v3);
}

/// carol を外して開き直し、掃除の前に alice が REFRESH（v4）した状態を作る。carol の印は版の古い（v3）まま残る。
fn removed_carol(label: &str) -> (EngineCore, CleanupGuard, [MatviewLineage; 3]) {
    let path = unique_db_path(label);
    let guard = CleanupGuard(path.clone());
    let (v2, v3) = {
        let core = first_boot(&path, &TENANTS, 3);
        set_bodies(&core, "v1");
        run_ok(&core, "alice", MV);
        drain(&core);
        set_bodies(&core, "v2");
        run_ok(&core, "alice", REFRESH);
        let v2 = lineage_of(&core.storage, "mv");
        (v2, second_refresh(&core, "alice"))
    };
    let core = reopen(&path, &["alice", "bob"]);
    set_bodies(&core, "v4");
    run_ok(&core, "alice", REFRESH);
    let v4 = lineage_of(&core.storage, "mv");
    assert_eq!(v4.version, v3.version + 1);
    assert_eq!(
        mark(&core, v4, "carol"),
        Some((MarkState::Pending, v3.version))
    );
    (core, guard, [v2, v3, v4])
}

/// 外した文脈（carol）の実体と印は、掃除の後にジョブで書き直されない。
// intentional: docs/design/matview-materialization-boundary.md
#[test]
fn removed_context_is_never_rewritten_after_the_sweep() {
    let (core, _g, lineages) = removed_carol("cas-removed");
    let v4 = lineages[2];
    settle(&core);
    assert_eq!(raw_state(&core, "mv", "carol"), RawState::default());
    assert!(!mark_exists(&core, "mv", v4.generation, "carol"));
    reads_only(&select(&core, "bob"), "bob", "v4");
    reads_only(&select(&core, "alice"), "alice", "v4");
    let alice = raw_state(&core, "mv", "alice");
    let bob = raw_state(&core, "mv", "bob");
    // 掃除の後に古い版・現行の版のジョブを直接流しても、carol へは書かない。
    for l in lineages {
        let out = core.run_materialization_job(&job("mv", l, "carol"));
        assert!(matches!(out, Ok(Outcome::Discarded(_))), "{out:?}");
        assert_eq!(raw_state(&core, "mv", "carol"), RawState::default());
    }
    assert_eq!(raw_state(&core, "mv", "alice"), alice);
    assert_eq!(raw_state(&core, "mv", "bob"), bob);
    // 続く REFRESH とジョブの流しきりでも carol の鍵には書かれない。
    set_bodies(&core, "v5");
    run_ok(&core, "alice", REFRESH);
    drain(&core);
    assert_eq!(raw_state(&core, "mv", "carol"), RawState::default());
    reads_only(&select(&core, "bob"), "bob", "v5");
    assert!(consistent(&core));
}

/// 再開と掃除の順序（掃除→再開・再開→掃除・再開の走査だけ済んだところで掃除）によらず、最終状態が同じ。
// intentional: docs/design/matview-materialization-boundary.md
#[test]
fn sweep_and_resume_order_does_not_change_the_outcome() {
    let outcome = |label: &str, order: char| {
        let (core, _g, _l) = removed_carol(label);
        match order {
            'A' => {
                core.request_matview_startup_sweep();
                drain(&core);
                core.request_materialization_resume();
                drain(&core);
            }
            'B' => {
                core.request_materialization_resume();
                drain(&core);
                core.request_matview_startup_sweep();
                drain(&core);
            }
            _ => {
                core.request_materialization_resume();
                let mut guard = 0;
                while core.materialization_resume_pending_for_test() {
                    core.run_materialization_cycle(Duration::ZERO);
                    guard += 1;
                    assert!(guard < 100, "resume must be taken");
                }
                core.request_matview_startup_sweep();
                drain(&core);
            }
        }
        assert_eq!(
            raw_state(&core, "mv", "carol"),
            RawState::default(),
            "{order}"
        );
        (all_raw(&core), all_select(&core))
    };
    let a = outcome("cas-order-a", 'A');
    assert_eq!(outcome("cas-order-b", 'B'), a);
    assert_eq!(outcome("cas-order-c", 'C'), a);
    reads_only(&a.1[1], "bob", "v4");
}

/// 1 文脈への印の操作（比較つき削除を伴う実体化・版の不一致での破棄・打ち直し）は、他の 2 文脈の実体・印・
/// 有効性・読み取りに触れない。対象をテナントごとに回す。
// intentional: docs/design/matview-materialization-boundary.md
#[test]
fn mark_operations_on_one_context_leave_the_others_untouched() {
    for target in TENANTS {
        let others: Vec<&str> = TENANTS.into_iter().filter(|t| *t != target).collect();
        let snap = |core: &EngineCore| -> Vec<(RawState, String)> {
            others
                .iter()
                .map(|o| (raw_state(core, "mv", o), select(core, o)))
                .collect()
        };
        let (core, _g, v1) = after_first_refresh(&format!("cas-ops-{target}"), 3);
        drain(&core);
        for t in TENANTS {
            stamp(&core, "mv", t);
        }
        // 1: 一致する印を比較つきで消す（成功の実体化）。
        let before = snap(&core);
        assert_eq!(
            core.run_materialization_job(&job("mv", v1, target)),
            Ok(Outcome::Materialized)
        );
        assert!(mark(&core, v1, target).is_none());
        assert_eq!(snap(&core), before, "{target}");
        // 2: 版を進めた後の古い版のジョブは何も触れない。
        let v2 = MatviewLineage {
            generation: v1.generation,
            version: v1.version + 1,
        };
        set_lineage(&core, "mv", v2);
        let before = snap(&core);
        assert_eq!(
            core.run_materialization_job(&job("mv", v1, target)),
            Ok(Outcome::Discarded(JobDiscard::VersionMismatch))
        );
        assert_eq!(snap(&core), before, "{target}");
        // 3: 対象の印の打ち直し。
        stamp_at(&core, "mv", v2, target);
        assert_eq!(
            mark(&core, v2, target),
            Some((MarkState::Pending, v2.version))
        );
        assert_eq!(snap(&core), before, "{target}");
    }
}
