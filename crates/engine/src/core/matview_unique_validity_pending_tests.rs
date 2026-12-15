//! 更新待ち・更新失敗の matview の文脈の一意性の有効性と適格（TABLE-42 のポインタ。Issue #4316。設計記録:
//! `docs/design/matview-materialization-boundary.md` の 8 節）を、alice・bob・carol の 3 テナントで
//! SQL の本番経路から検証するクレート内テスト。
//!
//! 固定すること:
//! - 旧実体がある文脈は、待ち・失敗の間も旧実体の時点の有効性を保ち、`CONCURRENTLY` の適格に使う（印は読まない）
//! - 待ち → 成功・失敗 → 再試行の成功で、実体と有効性が同じ txn で入れ替わる（新しい実体と旧い有効性の組は現れない）
//! - 判定できない状態は fail-closed（`55000`・メタなしは `0A000`）
//! - 他テナントの待ち・失敗・初回待ちは、実行者の成否・文言に表れない

use super::matview_executor::{MaterializationCycle, MaterializationJobLimits, TestInjection};
use super::matview_job::JobFailure;
use super::matview_job_tests::{ctx, key, new_core, run, run_ok, seed, select, MV};
use super::EngineCore;
use crate::catalog::materialized::context_entity_version_in;
use crate::catalog::materialized::materialization_marks::{read_mark_in, MarkState};
use crate::catalog::materialized::test_support::{lineage_of, remove_context_meta_raw};
use crate::catalog::materialized::unique_validity::{
    put_raw_state_for_test, raw_state_for_test, read_unique_validity,
    remove_context_unique_validity_in_txn, v1_state_for_test, UniqueValidity,
};
use crate::catalog::IndexDef;
use crate::test_util::temp_db::CleanupGuard;
use redb::ReadableDatabase as _;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;
use UniqueValidity::{Invalid, Valid};

const INDEX: &str = "CREATE UNIQUE INDEX mv_body ON mv (body)";
const REFRESH: &str = "REFRESH MATERIALIZED VIEW mv";
const CONCURRENTLY: &str = "REFRESH MATERIALIZED VIEW CONCURRENTLY mv";
const NO_DATA: &str = "REFRESH MATERIALIZED VIEW mv WITH NO DATA";
const ON_CONFLICT: &str = "INSERT INTO mv (body) VALUES ('x') ON CONFLICT (body) DO NOTHING";

fn limits(retries: u32) -> MaterializationJobLimits {
    limits_with_backoff(retries, Duration::ZERO)
}

fn limits_with_backoff(retries: u32, backoff: Duration) -> MaterializationJobLimits {
    MaterializationJobLimits::new(usize::MAX, Duration::from_secs(60), retries, backoff)
        .expect("limits")
}

fn drain(core: &EngineCore) {
    assert_eq!(
        core.drain_materialization_jobs_for_test(10_000),
        MaterializationCycle::Idle
    );
}

fn fail_for(core: &EngineCore, tenants: &'static [&'static str]) {
    core.set_materialization_injection_for_test(move |k| {
        tenants
            .iter()
            .any(|t| *k == key(t))
            .then_some(TestInjection::Fail(JobFailure::EvaluationFailed))
    });
}

fn clear_injection(core: &EngineCore) {
    core.set_materialization_injection_for_test(|_| None);
}

/// 3 テナントとも実体化済み。索引は `creator` が作る（作った文脈だけが有効、他は無効）。
fn prepared(label: &str, creator: &str, retries: u32) -> (EngineCore, CleanupGuard) {
    let (core, g) = new_core(label);
    let core = core.with_materialization_job_limits(limits(retries));
    run_ok(&core, "alice", MV);
    drain(&core);
    run_ok(&core, creator, INDEX);
    (core, g)
}

fn index_def(core: &EngineCore) -> IndexDef {
    core.storage
        .list_indexes()
        .expect("list")
        .into_iter()
        .find(|d| d.name == "mv_body")
        .expect("index")
}

fn validity(core: &EngineCore, tenant: &str) -> UniqueValidity {
    let def = index_def(core);
    let rt = core.storage.db().begin_read().expect("read");
    read_unique_validity(&rt, &def, &key(tenant)).expect("validity")
}

fn version(core: &EngineCore, tenant: &str) -> Option<u64> {
    let rt = core.storage.db().begin_read().expect("read");
    context_entity_version_in(&rt, "mv", &key(tenant)).expect("version")
}

fn mark(core: &EngineCore, tenant: &str) -> Option<MarkState> {
    let generation = lineage_of(&core.storage, "mv").generation;
    let rt = core.storage.db().begin_read().expect("read");
    read_mark_in(&rt, "mv", generation, &key(tenant))
        .expect("mark")
        .map(|m| m.state)
}

/// 実体（行・版）と有効性の組。1 つの観測で、新しい実体と旧い有効性（またはその逆）が混ざらないことを確かめる。
fn observe(core: &EngineCore, tenant: &str) -> (String, Option<u64>, UniqueValidity) {
    (
        select(core, tenant),
        version(core, tenant),
        validity(core, tenant),
    )
}

fn assert_fixed(out: &str, code: &str) {
    assert!(out.starts_with(&format!("err {code}")), "{out}");
    for secret in ["alice", "bob", "carol", "generation", "mv_body"] {
        assert!(!out.contains(secret), "{out}");
    }
}

// intentional: docs/design/matview-materialization-boundary.md
// 8 節（#4316）: 更新待ちの旧実体は旧い有効性のまま。成功すると実体・版・有効性が一緒に入れ替わる（旧実体は無効→新実体は有効）
#[test]
fn pending_then_success_swaps_entity_and_validity_together() {
    let (core, _g) = prepared("uvp-swap", "alice", 0);
    let old = observe(&core, "bob");
    assert!(old.0.contains("b1") && old.2 == Invalid);
    seed(&core.storage, "bob", 20, "b2");
    run_ok(&core, "alice", REFRESH);
    assert_eq!(mark(&core, "bob"), Some(MarkState::Pending));
    assert_eq!(observe(&core, "bob"), old, "待ちの間は旧実体と旧い有効性");
    assert_fixed(&run(&core, "bob", CONCURRENTLY), "55000");
    drain(&core);
    let new = observe(&core, "bob");
    assert!(new.0.contains("b2"), "{}", new.0);
    assert_ne!(new.1, old.1);
    assert_eq!(new.2, Valid);
    assert_eq!(mark(&core, "bob"), None);
    assert!(run(&core, "bob", CONCURRENTLY).starts_with("ok"));
}

// 旧実体が有効なら、更新待ちの間も適格で、実行者自身の古い印は同じ txn で消える
#[test]
fn pending_keeps_old_validity_and_concurrently_is_eligible() {
    let (core, _g) = prepared("uvp-eligible", "bob", 0);
    run_ok(&core, "bob", REFRESH);
    drain(&core);
    assert_eq!(validity(&core, "bob"), Valid);
    seed(&core.storage, "bob", 20, "b2");
    run_ok(&core, "alice", REFRESH);
    assert_eq!(mark(&core, "bob"), Some(MarkState::Pending));
    assert_eq!(validity(&core, "bob"), Valid);
    let out = run(&core, "bob", CONCURRENTLY);
    assert!(out.starts_with("ok"), "{out}");
    assert_eq!(mark(&core, "bob"), None);
    assert!(select(&core, "bob").contains("b2"));
    assert_eq!(validity(&core, "bob"), Valid);
    drain(&core);
    assert_eq!(validity(&core, "bob"), Valid);
}

// intentional: docs/design/matview-materialization-boundary.md
// 8 節（#4316）: 更新失敗の旧実体は旧実体・旧い有効性のまま適格を通り、新しい行の重複は 23505 で拒否して何も変えない
#[test]
fn failed_keeps_old_entity_and_validity_and_duplicates_are_rejected() {
    let (core, _g) = prepared("uvp-failed", "bob", 0);
    run_ok(&core, "bob", REFRESH);
    drain(&core);
    seed(&core.storage, "bob", 21, "b1");
    run_ok(&core, "alice", REFRESH);
    drain(&core);
    assert_eq!(mark(&core, "bob"), Some(MarkState::Failed));
    let old = observe(&core, "bob");
    assert!(old.0.contains("b1") && old.2 == Valid);
    let out = run(&core, "bob", CONCURRENTLY);
    assert_fixed(&out, "23505");
    assert_eq!(observe(&core, "bob"), old);
    assert_eq!(mark(&core, "bob"), Some(MarkState::Failed));
    assert_fixed(&run(&core, "bob", ON_CONFLICT), "42809");
}

// intentional: docs/design/matview-materialization-boundary.md
// 8 節（#4316）: 更新失敗の旧実体は旧い有効性のまま。alice の再 REFRESH による打ち直しの成功で、実体と有効性が一緒に入れ替わる
#[test]
fn failed_then_retry_success_via_restamp() {
    let (core, _g) = prepared("uvp-restamp", "alice", 0);
    seed(&core.storage, "bob", 20, "b2");
    fail_for(&core, &["bob"]);
    run_ok(&core, "alice", REFRESH);
    drain(&core);
    assert_eq!(mark(&core, "bob"), Some(MarkState::Failed));
    let old = observe(&core, "bob");
    assert!(!old.0.contains("b2") && old.2 == Invalid);
    assert_fixed(&run(&core, "bob", CONCURRENTLY), "55000");
    clear_injection(&core);
    run_ok(&core, "alice", REFRESH);
    assert_eq!(mark(&core, "bob"), Some(MarkState::Pending));
    assert_eq!(observe(&core, "bob"), old);
    drain(&core);
    let new = observe(&core, "bob");
    assert!(new.0.contains("b2") && new.2 == Valid);
    assert_eq!(mark(&core, "bob"), None);
}

// 失敗した文脈が自分の plain の REFRESH で復旧すると、実体・有効性・古い印が同じ txn で入れ替わる
#[test]
fn failed_then_retry_success_via_own_plain_refresh() {
    let (core, _g) = prepared("uvp-own", "alice", 0);
    seed(&core.storage, "bob", 20, "b2");
    fail_for(&core, &["bob"]);
    run_ok(&core, "alice", REFRESH);
    drain(&core);
    assert_eq!(mark(&core, "bob"), Some(MarkState::Failed));
    assert_eq!(validity(&core, "bob"), Invalid);
    run_ok(&core, "bob", REFRESH);
    let new = observe(&core, "bob");
    assert!(new.0.contains("b2") && new.2 == Valid);
    assert_eq!(mark(&core, "bob"), None);
}

// 一時的な失敗の後の再試行の成功でも、旧実体の間は旧い有効性で、成功で一緒に入れ替わる
#[test]
fn transient_failure_then_job_retry_success() {
    let (core, _g) = prepared("uvp-retry", "alice", 1);
    seed(&core.storage, "bob", 20, "b2");
    let calls = std::sync::Arc::new(AtomicU32::new(0));
    let c = calls.clone();
    core.set_materialization_injection_for_test(move |k| {
        (*k == key("bob") && c.fetch_add(1, Ordering::SeqCst) == 0)
            .then_some(TestInjection::Fail(JobFailure::EvaluationFailed))
    });
    run_ok(&core, "alice", REFRESH);
    let old = observe(&core, "bob");
    assert!(!old.0.contains("b2") && old.2 == Invalid);
    drain(&core);
    assert!(calls.load(Ordering::SeqCst) >= 2, "再試行された");
    let new = observe(&core, "bob");
    assert!(new.0.contains("b2") && new.2 == Valid);
    assert_eq!(mark(&core, "bob"), None);
}

fn remove_state(core: &EngineCore, tenant: &str) {
    let txn = core.storage.begin_write_txn().expect("txn");
    remove_context_unique_validity_in_txn(&txn, "mv", &key(tenant)).expect("remove");
    crate::recovery::commit_boundary::commit(txn).expect("commit");
}

fn undecidable_cases(core: &EngineCore) {
    let good = raw_state_for_test(&core.storage, "mv", &key("bob")).expect("state");
    put_raw_state_for_test(&core.storage, "mv", &key("bob"), &[0xFF, 0x01]);
    assert_fixed(&run(core, "bob", CONCURRENTLY), "55000");
    remove_state(core, "bob");
    assert_fixed(&run(core, "bob", CONCURRENTLY), "55000");
    let v1 = v1_state_for_test(&[index_def(core)]);
    put_raw_state_for_test(&core.storage, "mv", &key("bob"), &v1);
    assert_fixed(&run(core, "bob", CONCURRENTLY), "55000");
    put_raw_state_for_test(&core.storage, "mv", &key("bob"), &good);
    assert!(validity(core, "bob") == Valid);
    remove_context_meta_raw(&core.storage, "mv", &ctx("bob"));
    assert_fixed(&run(core, "bob", CONCURRENTLY), "0A000");
}

// intentional: docs/design/matview-materialization-boundary.md
// 8 節（#4316）と 3.6: 待ち・失敗のどちらでも、判定できない状態（破損・欠落・v1・実体メタなし）は fail-closed
#[test]
fn undecidable_state_is_rejected_while_pending_and_while_failed() {
    let (core, _g) = prepared("uvp-undecidable-pending", "bob", 0);
    run_ok(&core, "bob", REFRESH);
    drain(&core);
    run_ok(&core, "alice", REFRESH);
    assert_eq!(mark(&core, "bob"), Some(MarkState::Pending));
    undecidable_cases(&core);

    let (core, _g) = prepared("uvp-undecidable-failed", "bob", 0);
    run_ok(&core, "bob", REFRESH);
    drain(&core);
    fail_for(&core, &["bob"]);
    run_ok(&core, "alice", REFRESH);
    drain(&core);
    assert_eq!(mark(&core, "bob"), Some(MarkState::Failed));
    undecidable_cases(&core);
}

// 更新待ちの文脈の CREATE UNIQUE INDEX は旧実体を走査して有効を記録し、ジョブの成功・失敗のどちらでも実体と一致する
#[test]
fn create_unique_index_while_pending_records_the_old_entity() {
    for (label, fail) in [("uvp-idx-ok", false), ("uvp-idx-fail", true)] {
        let (core, _g) = new_core(label);
        let core = core.with_materialization_job_limits(limits(0));
        run_ok(&core, "alice", MV);
        drain(&core);
        seed(&core.storage, "bob", 20, "b2");
        run_ok(&core, "alice", REFRESH);
        assert_eq!(mark(&core, "bob"), Some(MarkState::Pending));
        run_ok(&core, "bob", INDEX);
        assert_eq!(validity(&core, "bob"), Valid);
        assert!(!select(&core, "bob").contains("b2"));
        if fail {
            fail_for(&core, &["bob"]);
        }
        drain(&core);
        assert_eq!(validity(&core, "bob"), Valid);
        assert_eq!(select(&core, "bob").contains("b2"), !fail);
        assert_eq!(mark(&core, "bob"), fail.then_some(MarkState::Failed));
    }
}

#[derive(Clone, Copy, Debug)]
enum World {
    Idle,
    Pending,
    Failed,
    FirstPending,
    FirstFailed,
}

const WORLDS: [World; 5] = [
    World::Idle,
    World::Pending,
    World::Failed,
    World::FirstPending,
    World::FirstFailed,
];

/// 実行者が alice のとき、bob・carol を `world` の組にして alice の 2 文を実行した結果の行全体。
fn alice_outcomes(label: &str, alice_valid: bool, bob: World, carol: World) -> [String; 3] {
    let creator = if alice_valid { "alice" } else { "dave" };
    let (core, _g) = new_core_with_dave(label);
    run_ok(&core, "alice", MV);
    drain(&core);
    run_ok(&core, creator, INDEX);
    let first = matches!(bob, World::FirstPending | World::FirstFailed)
        || matches!(carol, World::FirstPending | World::FirstFailed);
    if first {
        run_ok(&core, "dave", NO_DATA);
    }
    // 注入: 待ちの文脈は Busy（失敗に数えず未来へ積み直す）で止め、失敗の文脈は失敗させる。
    // 実行者が alice 以外のときは、ジョブで alice が有効に変わらないよう alice も失敗させる。
    let mut plan: Vec<(&'static str, TestInjection)> = Vec::new();
    for (w, t) in [(bob, "bob"), (carol, "carol")] {
        match w {
            World::Pending | World::FirstPending => {
                plan.push((t, TestInjection::Fail(JobFailure::Busy)))
            }
            World::Failed | World::FirstFailed => {
                plan.push((t, TestInjection::Fail(JobFailure::EvaluationFailed)))
            }
            World::Idle => {}
        }
    }
    if !alice_valid {
        plan.push(("alice", TestInjection::Fail(JobFailure::EvaluationFailed)));
    }
    core.set_materialization_injection_for_test(move |k| {
        plan.iter().find(|(t, _)| *k == key(t)).map(|(_, i)| *i)
    });
    run_ok(&core, creator, REFRESH);
    // 待ちの文脈の積み直しが残るので Deferred で止まる。
    let last = core.drain_materialization_jobs_for_test(10_000);
    assert!(
        matches!(
            last,
            MaterializationCycle::Idle | MaterializationCycle::Deferred
        ),
        "{last:?}"
    );
    // 各世界が意図した印の状態であることを確かめる。
    for (w, t) in [(bob, "bob"), (carol, "carol")] {
        let want = match w {
            World::Idle => None,
            World::Pending | World::FirstPending => Some(MarkState::Pending),
            World::Failed | World::FirstFailed => Some(MarkState::Failed),
        };
        assert_eq!(mark(&core, t), want, "{label}: {t} {w:?}");
    }
    [
        run(&core, "alice", CONCURRENTLY),
        run(&core, "alice", ON_CONFLICT),
        format!("{:?}", validity(&core, "alice")),
    ]
}

fn new_core_with_dave(label: &str) -> (EngineCore, CleanupGuard) {
    let (core, g) =
        super::matview_job_tests::new_core_with(label, Some(&["alice", "bob", "carol", "dave"]));
    (
        core.with_materialization_job_limits(limits_with_backoff(0, Duration::from_secs(60))),
        g,
    )
}

// intentional: docs/design/matview-materialization-boundary.md
// 4 節と 8 節（#4316）: 適格の判定は実行者の文脈の有効性だけで決まり、他テナントの待ち・失敗・初回待ちに依存しない
#[test]
fn executor_eligibility_does_not_observe_other_tenants_pending_or_failed() {
    for (alice_valid, concurrently, validity) in
        [(true, "ok", "Valid"), (false, "err 55000", "Invalid")]
    {
        let mut seen: Vec<[String; 3]> = Vec::new();
        for bob in WORLDS {
            for carol in WORLDS {
                // 実行者が alice 以外のとき alice 自身が初回待ちになる（0A000。別の契約）ので除く。
                let is_first = |w: World| matches!(w, World::FirstPending | World::FirstFailed);
                if !alice_valid && (is_first(bob) || is_first(carol)) {
                    continue;
                }
                let label = format!("uvp-t3-{alice_valid}-{bob:?}-{carol:?}");
                seen.push(alice_outcomes(&label, alice_valid, bob, carol));
            }
        }
        for s in &seen {
            assert!(s[0].starts_with(concurrently), "{s:?}");
            assert!(s[0] == seen[0][0], "文言まで一致: {s:?} vs {:?}", seen[0]);
            assert_eq!(s[1], seen[0][1]);
            assert!(s[1].starts_with("err 42809"), "{s:?}");
            assert_eq!(s[2], validity);
        }
    }
}
