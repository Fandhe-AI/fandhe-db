//! 実体化ジョブの実行器（TABLE-42 のポインタ。Issue #3941）を、alice・bob・carol の 3 テナントで検証するクレート内テスト。
//! 本番の呼び出し元（#3943〜#3945）は結線済みだが、ここでは印を直接立ててから入口 `enqueue_materialization` を呼び、同期サイクル
//! （`run_materialization_cycle`）を回して流しきる。サイクルを呼ばなければジョブは走らない（止めておける）。
//!
//! 固定すること:
//! - 入口 → 流しきりで全文脈が実体化し、印が消える。注入なし・読み取りレプリカでは何も起きない
//! - writer の待機上限の超過（`Busy`）は失敗に数えない。上限を超えた失敗だけが、比較つきで印を「失敗」へ移す
//! - 新しい版の印には必ずジョブが起動し、古い版の失敗への移行は新しい印に触れない
//! - 合流とキューの上限、panic の閉じ込め、固定文言のログ
//! - bob の失敗・停止が alice の結果・応答を変えず、読み手に待ちと失敗の区別を見せない

use super::matview_executor::{
    MaterializationCycle, MaterializationJobLimits, TestInjection, LOG_CONTEXT_LIMIT,
    LOG_FAIL_MARK_FAILED, LOG_PANICKED, LOG_QUEUE_FULL, LOG_RETRIES_EXHAUSTED, LOG_SCAN_FAILED,
    MAX_PENDING_BATCHES, MAX_PENDING_JOBS,
};
use super::matview_job::JobFailure;
use super::matview_job_tests::{
    key, mark_exists, new_core, new_core_with, raw_state, run, run_ok, seed, select, set_lineage,
    stamp, stamp_at, MV, TENANTS,
};
use super::EngineCore;
use crate::catalog::materialized::lineage::MatviewLineage;
use crate::catalog::materialized::materialization_marks::{read_mark_in, MarkState};
use crate::catalog::materialized::test_support::lineage_of;
use crate::test_util::temp_db::CleanupGuard;
use redb::ReadableDatabase as _;
use std::time::Duration;

/// 待ちなし・指定回数の再試行の上限（バックオフは 0）。
fn limits(max_retries: u32) -> MaterializationJobLimits {
    MaterializationJobLimits::new(
        usize::MAX,
        Duration::from_secs(60),
        max_retries,
        Duration::ZERO,
    )
    .expect("limits")
}

/// 3 テナントを注入した core に mv を作り、alice の追加行（a2）を置いて全文脈の印を立てる。
fn setup(
    label: &str,
    limits: MaterializationJobLimits,
) -> (EngineCore, CleanupGuard, MatviewLineage) {
    let (core, g) = new_core(label);
    run_ok(&core, "alice", MV);
    // CREATE が commit 後に積んだ bob・carol のジョブを流しきり、以降は手で積むジョブだけにする（Issue #3944）。
    core.drain_materialization_jobs_for_test(10_000);
    seed(&core.storage, "alice", 10, "a2");
    let lineage = lineage_of(&core.storage, "mv");
    for t in TENANTS {
        stamp(&core, "mv", t);
    }
    (core.with_materialization_job_limits(limits), g, lineage)
}

fn mark_state(
    core: &EngineCore,
    lineage: MatviewLineage,
    tenant: &str,
) -> Option<(MarkState, u64)> {
    let rt = core.storage.db().begin_read().expect("read");
    read_mark_in(&rt, "mv", lineage.generation, &key(tenant))
        .expect("read mark")
        .map(|m| (m.state, m.version))
}

fn drain(core: &EngineCore) -> MaterializationCycle {
    core.drain_materialization_jobs_for_test(10_000)
}

#[test]
fn enqueue_then_drain_materializes_each_context() {
    let (core, _g, lineage) = setup("exec-basic", limits(3));
    // 入口を呼ぶ前は止まったまま（サイクルを回しても何も起きない）。
    assert_eq!(drain(&core), MaterializationCycle::Idle);
    for t in TENANTS {
        assert!(mark_exists(&core, "mv", lineage.generation, t));
    }
    assert!(!select(&core, "alice").contains("a2"));
    // 入口は積むだけ。流す前は印が残り実体は変わらない。
    core.enqueue_materialization("mv", lineage);
    assert!(mark_exists(&core, "mv", lineage.generation, "alice"));
    assert!(!select(&core, "alice").contains("a2"));
    assert_eq!(drain(&core), MaterializationCycle::Idle);
    for t in TENANTS {
        assert!(!mark_exists(&core, "mv", lineage.generation, t), "{t}");
    }
    let a = select(&core, "alice");
    assert!(
        a.contains("a1") && a.contains("a2") && !a.contains("b1"),
        "{a}"
    );
    assert!(select(&core, "bob").contains("b1"));
}

#[test]
fn enqueue_is_noop_without_injected_contexts() {
    let (core, _g) = new_core_with("exec-noinject", None);
    run_ok(&core, "alice", MV);
    let lineage = lineage_of(&core.storage, "mv");
    stamp(&core, "mv", "alice");
    assert!(!core.materialization_executor_enabled());
    core.enqueue_materialization("mv", lineage);
    assert_eq!(core.materialization_queue_lens_for_test(), (0, 0, 0));
    assert_eq!(
        core.run_materialization_cycle(Duration::ZERO),
        MaterializationCycle::Idle
    );
    assert!(mark_exists(&core, "mv", lineage.generation, "alice"));
}

#[test]
fn enqueue_is_noop_on_read_replica() {
    let (core, _g, lineage) = setup("exec-replica", limits(3));
    assert!(core.materialization_executor_enabled());
    let mut core = core;
    core.storage.mark_read_replica();
    assert!(!core.materialization_executor_enabled());
    core.enqueue_materialization("mv", lineage);
    assert_eq!(core.materialization_queue_lens_for_test(), (0, 0, 0));
    assert_eq!(
        core.run_materialization_cycle(Duration::ZERO),
        MaterializationCycle::Idle
    );
    assert!(mark_exists(&core, "mv", lineage.generation, "bob"));
}

/// 別スレッドが writer を保持している間の `Busy` は失敗に数えない（再試行の上限を超えても印は「待ち」のまま）。
/// 解放後に実体化する。
#[test]
fn busy_writer_is_not_counted_as_failure() {
    let (mut core, _g, lineage) = setup("exec-busy", limits(1));
    core.storage.set_write_lock_wait(Duration::from_millis(10));
    core.enqueue_materialization("mv", lineage);
    std::thread::scope(|s| {
        let (held_tx, held_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let c = &core;
        let holder = s.spawn(move || {
            let txn = c.storage.begin_write_txn().expect("holder");
            held_tx.send(()).expect("signal");
            release_rx.recv().expect("release");
            txn.abort().expect("abort");
        });
        held_rx.recv().expect("held");
        // 再試行の上限（1）を十分に超える回数の `Busy` を繰り返す。
        for _ in 0..16 {
            core.run_materialization_cycle(Duration::ZERO);
        }
        for t in TENANTS {
            assert_eq!(
                mark_state(&core, lineage, t),
                Some((MarkState::Pending, lineage.version)),
                "{t}"
            );
        }
        assert_eq!(core.materialization_queue_lens_for_test().2, 0);
        release_tx.send(()).expect("release");
        holder.join().expect("join");
    });
    assert_eq!(drain(&core), MaterializationCycle::Idle);
    for t in TENANTS {
        assert!(!mark_exists(&core, "mv", lineage.generation, t), "{t}");
    }
}

/// bob だけ行数上限を超える。規定回数の失敗の後に、比較つきで bob の印だけが「失敗」へ移る。
#[test]
fn retries_exhausted_moves_mark_to_failed_with_cas() {
    let lim = MaterializationJobLimits::new(2, Duration::from_secs(60), 2, Duration::ZERO)
        .expect("limits");
    let (core, _g, lineage) = setup("exec-exhaust", lim);
    seed(&core.storage, "bob", 20, "b2");
    seed(&core.storage, "bob", 21, "b3");
    core.enqueue_materialization("mv", lineage);
    assert_eq!(drain(&core), MaterializationCycle::Idle);
    assert_eq!(
        mark_state(&core, lineage, "bob"),
        Some((MarkState::Failed, lineage.version))
    );
    assert!(!mark_exists(&core, "mv", lineage.generation, "alice"));
    assert!(!mark_exists(&core, "mv", lineage.generation, "carol"));
    assert!(select(&core, "alice").contains("a2"));
    assert!(core
        .materialization_log_for_test()
        .contains(&LOG_RETRIES_EXHAUSTED));
}

/// 失敗への移行の前に版を打ち直すと、古い版の移行は新しい印を「失敗」にしない。新しい版は実体化する。
#[test]
fn failed_transition_does_not_touch_restamped_mark() {
    let (core, _g, lineage) = setup("exec-restamp", limits(1));
    core.set_materialization_injection_for_test(|k| {
        (*k == key("bob")).then_some(TestInjection::Fail(JobFailure::EvaluationFailed))
    });
    core.enqueue_materialization("mv", lineage);
    let mut guard = 0;
    while core.materialization_queue_lens_for_test().2 == 0 {
        core.run_materialization_cycle(Duration::ZERO);
        guard += 1;
        assert!(guard < 100, "transition must be queued");
    }
    // 打ち直し（版を進め、全文脈の印を新しい版で立てる）。
    let v2 = MatviewLineage {
        generation: lineage.generation,
        version: lineage.version + 1,
    };
    set_lineage(&core, "mv", v2);
    for t in TENANTS {
        stamp_at(&core, "mv", v2, t);
    }
    // 古い版の失敗への移行が走る。
    assert_eq!(
        core.run_materialization_cycle(Duration::ZERO),
        MaterializationCycle::Worked
    );
    assert_eq!(
        mark_state(&core, lineage, "bob"),
        Some((MarkState::Pending, v2.version))
    );
    core.set_materialization_injection_for_test(|_| None);
    core.enqueue_materialization("mv", v2);
    assert_eq!(drain(&core), MaterializationCycle::Idle);
    for t in TENANTS {
        assert!(!mark_exists(&core, "mv", lineage.generation, t), "{t}");
    }
    assert!(select(&core, "bob").contains("b1"));
}

/// 所要時間の上限の超過は書かずに破棄する。時計の進みで決定的に超過を作る。
#[test]
fn duration_limit_counts_as_failure() {
    let lim = MaterializationJobLimits::new(usize::MAX, Duration::from_secs(10), 0, Duration::ZERO)
        .expect("limits");
    let (core, _g, lineage) = setup("exec-duration", lim);
    let job = super::matview_job_tests::job("mv", lineage, "alice");
    let before = raw_state(&core, "mv", "alice");
    let gen_before = core.storage.table_generation("mv").expect("generation");
    let jump = crate::interrupt::schedule_clock_jump(1, Duration::from_secs(3600));
    assert_eq!(
        core.run_materialization_job(&job),
        Err(JobFailure::DurationExceeded)
    );
    drop(jump);
    assert_eq!(before, raw_state(&core, "mv", "alice"));
    assert_eq!(
        gen_before,
        core.storage.table_generation("mv").expect("generation")
    );
    assert!(mark_exists(&core, "mv", lineage.generation, "alice"));
    // 超過しなければ実体化する。
    assert_eq!(
        core.run_materialization_job(&job),
        Ok(super::matview_job::MaterializationJobOutcome::Materialized)
    );
    // 実行器経由では、超過は失敗に数えられ、上限（0 回）で「失敗」へ移る。
    let _jump = crate::interrupt::schedule_clock_jump(1, Duration::from_secs(3600));
    core.enqueue_materialization("mv", lineage);
    drain(&core);
    assert_eq!(
        mark_state(&core, lineage, "bob"),
        Some((MarkState::Failed, lineage.version))
    );
}

/// 極端に大きい所要時間の上限でも Instant の加算が溢れて panic せず、期限なし扱いで実体化できる。
#[test]
fn huge_duration_limit_does_not_panic() {
    let lim = MaterializationJobLimits::new(usize::MAX, Duration::MAX, 0, Duration::ZERO)
        .expect("limits");
    let (core, _g, lineage) = setup("exec-huge-duration", lim);
    let job = super::matview_job_tests::job("mv", lineage, "alice");
    assert_eq!(
        core.run_materialization_job(&job),
        Ok(super::matview_job::MaterializationJobOutcome::Materialized)
    );
}

/// `ContextLimit` は印に触らず諦める。旧レイアウト待ちは上限を超えても「失敗」へ移さず待ちのまま残す。
#[test]
fn context_limit_and_legacy_pending_do_not_mark_failed() {
    let (core, _g, lineage) = setup("exec-nofail", limits(1));
    core.set_materialization_injection_for_test(|k| {
        if *k == key("bob") {
            Some(TestInjection::Fail(JobFailure::ContextLimit))
        } else if *k == key("carol") {
            Some(TestInjection::Fail(JobFailure::LegacyLayoutPending))
        } else {
            None
        }
    });
    core.enqueue_materialization("mv", lineage);
    assert_eq!(drain(&core), MaterializationCycle::Idle);
    for t in ["bob", "carol"] {
        assert_eq!(
            mark_state(&core, lineage, t),
            Some((MarkState::Pending, lineage.version)),
            "{t}"
        );
    }
    assert!(!mark_exists(&core, "mv", lineage.generation, "alice"));
    let log = core.materialization_log_for_test();
    assert!(log.contains(&LOG_CONTEXT_LIMIT) && log.contains(&LOG_RETRIES_EXHAUSTED));
}

/// 展開の後・流す前に版が打ち直されても、新しい版のジョブが起動して実体化する。
#[test]
fn newer_version_job_always_runs() {
    let (core, _g, lineage) = setup("exec-newer", limits(1));
    core.enqueue_materialization("mv", lineage);
    // 展開だけ進める（v1 のジョブが積まれる）。
    assert_eq!(
        core.run_materialization_cycle(Duration::ZERO),
        MaterializationCycle::Worked
    );
    assert!(core.materialization_queue_lens_for_test().1 > 0);
    let v2 = MatviewLineage {
        generation: lineage.generation,
        version: lineage.version + 1,
    };
    set_lineage(&core, "mv", v2);
    for t in TENANTS {
        stamp_at(&core, "mv", v2, t);
    }
    core.enqueue_materialization("mv", v2);
    assert_eq!(drain(&core), MaterializationCycle::Idle);
    for t in TENANTS {
        assert!(!mark_exists(&core, "mv", lineage.generation, t), "{t}");
    }
    assert!(select(&core, "alice").contains("a2"));
}

/// 展開の途中で積み直されても、新しい版の印を取りこぼさない（結果の反映が新しい項目を消さない）。
#[test]
fn restamp_during_stepwise_drain_is_not_lost() {
    let (core, _g, lineage) = setup("exec-step", limits(1));
    core.set_materialization_injection_for_test(|k| {
        (*k == key("bob")).then_some(TestInjection::Fail(JobFailure::EvaluationFailed))
    });
    core.enqueue_materialization("mv", lineage);
    // 展開 + bob の最初の失敗まで 1 サイクルずつ進める。
    for _ in 0..6 {
        core.run_materialization_cycle(Duration::ZERO);
    }
    let v2 = MatviewLineage {
        generation: lineage.generation,
        version: lineage.version + 1,
    };
    set_lineage(&core, "mv", v2);
    for t in TENANTS {
        stamp_at(&core, "mv", v2, t);
    }
    core.set_materialization_injection_for_test(|_| None);
    core.enqueue_materialization("mv", v2);
    assert_eq!(drain(&core), MaterializationCycle::Idle);
    for t in TENANTS {
        assert!(!mark_exists(&core, "mv", lineage.generation, t), "{t}");
    }
}

#[test]
fn coalescing_and_queue_bound() {
    let (core, _g, lineage) = setup("exec-bound", limits(1));
    for _ in 0..100 {
        core.enqueue_materialization("mv", lineage);
    }
    assert_eq!(core.materialization_queue_lens_for_test().0, 1);
    for i in 0..(MAX_PENDING_BATCHES + 10) {
        core.enqueue_materialization(&format!("n{i}"), lineage);
    }
    assert_eq!(
        core.materialization_queue_lens_for_test().0,
        MAX_PENDING_BATCHES
    );
    assert!(core
        .materialization_log_for_test()
        .contains(&LOG_QUEUE_FULL));
    // 溢れても印は耐久的に残り、落とした項目の回収のため再開走査の要求が残る（容量回復後に実行中も拾い直す）。
    assert!(mark_exists(&core, "mv", lineage.generation, "alice"));
    assert!(core.materialization_resume_pending_for_test());
}

/// ジョブが容量の上限付近のとき、未展開の項目は読まれず後ろへ回り、ジョブが先に流れて容量が空き、その後に展開される。
#[test]
fn batch_waits_for_job_capacity_without_stalling() {
    let (core, _g, lineage) = setup("exec-cap", limits(1));
    let ctx = key("alice");
    core.fill_materialization_jobs_for_test(MAX_PENDING_JOBS, lineage, &ctx, true);
    core.enqueue_materialization("mv", lineage);
    // 容量が無い間も、ジョブは取り出されて進む（未展開が毎回先に選ばれて止まらない）。
    assert_eq!(
        core.run_materialization_cycle(Duration::ZERO),
        MaterializationCycle::Worked
    );
    let (batches, jobs, _) = core.materialization_queue_lens_for_test();
    assert_eq!((batches, jobs), (1, MAX_PENDING_JOBS - 1));
    // 流しきると未展開も展開され、実体の印が消える。
    drain(&core);
    assert_eq!(core.materialization_queue_lens_for_test().0, 0);
    assert!(!mark_exists(&core, "mv", lineage.generation, "alice"));
}

/// 容量が無く、ジョブが再試行待ちで取り出せないときは、`Worked` を返さず `Deferred` で戻る（空回りしない）。
#[test]
fn batch_blocked_by_full_waiting_jobs_is_deferred() {
    let (core, _g, lineage) = setup("exec-cap-wait", limits(1));
    let ctx = key("alice");
    core.fill_materialization_jobs_for_test(MAX_PENDING_JOBS, lineage, &ctx, false);
    core.enqueue_materialization("mv", lineage);
    for _ in 0..3 {
        assert_eq!(
            core.run_materialization_cycle(Duration::ZERO),
            MaterializationCycle::Deferred
        );
    }
    assert_eq!(core.materialization_queue_lens_for_test().0, 1);
    assert!(mark_exists(&core, "mv", lineage.generation, "alice"));
}

/// 失敗への移行が容量いっぱいに残っている間は、展開でジョブを受け入れない（受け入れても、
/// 再試行上限に達したときの移行要求を置く枠が無く、印が待ちのまま残るため）。
#[test]
fn batch_waits_when_transitions_fill_capacity() {
    let (core, _g, lineage) = setup("exec-cap-trans", limits(1));
    let ctx = key("alice");
    core.fill_materialization_transitions_for_test(MAX_PENDING_JOBS, lineage, &ctx);
    core.enqueue_materialization("mv", lineage);
    for _ in 0..3 {
        assert_eq!(
            core.run_materialization_cycle(Duration::ZERO),
            MaterializationCycle::Deferred
        );
    }
    let (batches, jobs, transitions) = core.materialization_queue_lens_for_test();
    assert_eq!((batches, jobs, transitions), (1, 0, MAX_PENDING_JOBS));
    assert!(mark_exists(&core, "mv", lineage.generation, "alice"));
}

#[test]
fn panic_in_one_job_is_contained() {
    let (core, _g, lineage) = setup("exec-panic", limits(1));
    core.set_materialization_injection_for_test(|k| {
        (*k == key("bob")).then_some(TestInjection::Panic)
    });
    core.enqueue_materialization("mv", lineage);
    assert_eq!(drain(&core), MaterializationCycle::Idle);
    assert!(!mark_exists(&core, "mv", lineage.generation, "alice"));
    assert!(!mark_exists(&core, "mv", lineage.generation, "carol"));
    assert_eq!(
        mark_state(&core, lineage, "bob"),
        Some((MarkState::Failed, lineage.version))
    );
    assert!(core.materialization_log_for_test().contains(&LOG_PANICKED));
    // 状態の lock が poison で止まらず、入口もサイクルも使える。
    core.enqueue_materialization("mv", lineage);
    assert_eq!(drain(&core), MaterializationCycle::Idle);
}

/// alice の観測（セッションの文の成否・SQLSTATE・行と、alice の実体・印の生の状態）。
fn alice_observation(core: &EngineCore) -> (super::matview_job_tests::RawState, Vec<String>) {
    let outs = vec![
        select(core, "alice"),
        run(
            core,
            "alice",
            "INSERT INTO docs (id, embedding, body) VALUES (90, '[0.5,0.5]', 'a-new')",
        ),
        run(core, "alice", "SELECT body FROM docs"),
        select(core, "alice"),
    ];
    (raw_state(core, "mv", "alice"), outs)
}

/// bob の成功・失敗・停止（`Busy` が続く）のどれでも、alice の結果・応答が一致する。
#[test]
fn bob_failure_or_stall_does_not_change_alice() {
    let mut observed = Vec::new();
    for (i, mode) in ["ok", "fail", "stall"].into_iter().enumerate() {
        let lim = if mode == "stall" {
            // 停止の世界では再試行の待ちを長くして、bob のジョブを期限待ちにしたままにする。
            MaterializationJobLimits::new(
                usize::MAX,
                Duration::from_secs(60),
                3,
                Duration::from_secs(60),
            )
            .expect("limits")
        } else {
            limits(1)
        };
        let (core, _g, lineage) = setup(&format!("exec-iso-{i}"), lim);
        match mode {
            "fail" => core.set_materialization_injection_for_test(|k| {
                (*k == key("bob")).then_some(TestInjection::Fail(JobFailure::EvaluationFailed))
            }),
            "stall" => core.set_materialization_injection_for_test(|k| {
                (*k == key("bob")).then_some(TestInjection::Fail(JobFailure::Busy))
            }),
            _ => {}
        }
        core.enqueue_materialization("mv", lineage);
        let last = drain(&core);
        match mode {
            "stall" => assert_eq!(last, MaterializationCycle::Deferred),
            _ => assert_eq!(last, MaterializationCycle::Idle),
        }
        let obs = alice_observation(&core);
        assert!(obs.1[1].starts_with("ok"), "{}", obs.1[1]);
        observed.push(obs);
    }
    assert_eq!(observed[0], observed[1]);
    assert_eq!(observed[0], observed[2]);
}

/// 読み手は、自分の印が待ちか失敗かで応答（SQLSTATE・文言）が変わらず、他テナントの状態でも変わらない。
#[test]
fn reader_cannot_distinguish_pending_from_failed() {
    let (core, _g, lineage) = setup("exec-reader", limits(0));
    let pending = select(&core, "bob");
    let alice_pending = select(&core, "alice");
    core.set_materialization_injection_for_test(|k| {
        (*k == key("bob")).then_some(TestInjection::Fail(JobFailure::EvaluationFailed))
    });
    core.enqueue_materialization("mv", lineage);
    drain(&core);
    assert_eq!(
        mark_state(&core, lineage, "bob"),
        Some((MarkState::Failed, lineage.version))
    );
    assert_eq!(pending, select(&core, "bob"));
    assert!(!select(&core, "alice").is_empty() && alice_pending != select(&core, "alice"));
}

/// ログは固定文言の定数だけで、テナント名・数字を含まず、同文は続けて出さない。
#[test]
fn log_messages_are_fixed() {
    for m in [
        LOG_RETRIES_EXHAUSTED,
        LOG_PANICKED,
        LOG_QUEUE_FULL,
        LOG_CONTEXT_LIMIT,
        LOG_SCAN_FAILED,
        LOG_FAIL_MARK_FAILED,
    ] {
        assert!(
            m.is_ascii() && !m.chars().any(|c| c.is_ascii_digit()),
            "{m}"
        );
        for t in TENANTS {
            assert!(!m.contains(t), "{m}");
        }
    }
    let (core, _g, _lineage) = setup("exec-log", limits(0));
    let mut st = core.materialization_executor.lock();
    st.log(LOG_PANICKED);
    st.log(LOG_PANICKED);
    st.log(LOG_QUEUE_FULL);
    st.log(LOG_PANICKED);
    assert_eq!(st.emitted, vec![LOG_PANICKED, LOG_QUEUE_FULL, LOG_PANICKED]);
}

/// 上限の検証: 行数・所要時間が 0、再試行回数が範囲外は拒否する。
#[test]
fn limits_are_validated() {
    let d = Duration::from_secs(1);
    assert!(MaterializationJobLimits::new(0, d, 1, d).is_err());
    assert!(MaterializationJobLimits::new(1, Duration::ZERO, 1, d).is_err());
    assert!(MaterializationJobLimits::new(1, d, 101, d).is_err());
    assert!(MaterializationJobLimits::new(1, d, 100, d).is_ok());
    assert!(MaterializationJobLimits::new(1, d, 1, Duration::MAX).is_err());
}

/// 走査が一時的に失敗しても未展開の項目は保持され、障害が解けたら印が実体化される。
#[test]
fn scan_failure_keeps_batch_and_retries() {
    let (core, _g, lineage) = setup("exec-scan-retry", limits(3));
    core.enqueue_materialization("mv", lineage);
    core.inject_materialization_storage_faults_for_test(2);
    assert_eq!(drain(&core), MaterializationCycle::Idle);
    assert!(core
        .materialization_log_for_test()
        .contains(&LOG_SCAN_FAILED));
    assert!(!mark_exists(&core, "mv", lineage.generation, "alice"));
    assert!(select(&core, "alice").contains("a2"));
}

/// 失敗への移行が保存の失敗で落ちても要求は保持され、再試行で印が「失敗」へ移る。
#[test]
fn transition_storage_error_is_retried() {
    let lim = MaterializationJobLimits::new(2, Duration::from_secs(60), 1, Duration::ZERO)
        .expect("limits");
    let (core, _g, lineage) = setup("exec-trans-retry", lim);
    seed(&core.storage, "bob", 20, "b2");
    seed(&core.storage, "bob", 21, "b3");
    core.enqueue_materialization("mv", lineage);
    // 走査は成功し、移行の最初の 1 回だけ保存の失敗にするため、ジョブが尽きた後に注入する。
    while core.materialization_queue_lens_for_test().2 == 0 {
        core.run_materialization_cycle(Duration::ZERO);
    }
    core.inject_materialization_storage_faults_for_test(1);
    assert_eq!(drain(&core), MaterializationCycle::Idle);
    assert_eq!(
        mark_state(&core, lineage, "bob"),
        Some((MarkState::Failed, lineage.version))
    );
    assert!(core
        .materialization_log_for_test()
        .contains(&LOG_FAIL_MARK_FAILED));
}

/// 比較つき書き換え（txn を開いた後）の保存の失敗は破損へ変えず、要求を保持して再試行し、印が「失敗」へ移る（Issue #3941）。
#[test]
fn transition_cas_storage_error_is_retried() {
    let lim = MaterializationJobLimits::new(2, Duration::from_secs(60), 1, Duration::ZERO)
        .expect("limits");
    let (core, _g, lineage) = setup("exec-cas-retry", lim);
    seed(&core.storage, "bob", 20, "b2");
    seed(&core.storage, "bob", 21, "b3");
    core.enqueue_materialization("mv", lineage);
    while core.materialization_queue_lens_for_test().2 == 0 {
        core.run_materialization_cycle(Duration::ZERO);
    }
    core.inject_materialization_cas_faults_for_test(2);
    assert_eq!(drain(&core), MaterializationCycle::Idle);
    assert_eq!(
        mark_state(&core, lineage, "bob"),
        Some((MarkState::Failed, lineage.version))
    );
    assert!(core
        .materialization_log_for_test()
        .contains(&LOG_FAIL_MARK_FAILED));
}
