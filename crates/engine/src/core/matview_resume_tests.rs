//! 起動時の実体化の再開（TABLE-42 のポインタ。Issue #3942）を、alice・bob・carol の 3 テナントで検証するクレート内テスト。
//! 印を直接立て、core を drop して開き直し、`request_materialization_resume` の後に同期サイクルを流して確かめる。
//!
//! 固定すること:
//! - 開き直しで「待ち」の印から全文脈が実体化し、途中で止めて開き直しても収束する。要求は O(1) で何も書かない
//! - 無効な印（定義なし・世代違い・`populated` 偽・注入集合外）は、「待ち」「失敗」によらず比較つき・件数上限つきで消える
//! - 有効な「失敗」の印・版が定義と違う印・decode 不能な印には触れない。他テナントの実体・読み取りは不変
//! - 注入なし・読み取りレプリカでは何もしない。保存の失敗・writer の保持では印を取りこぼさず再試行する

use super::matview_executor::{MaterializationCycle, MaterializationJobLimits, LOG_RESUME_FAILED};
use super::matview_job_tests::{
    ctx, job, key, mark_exists, new_core_with, raw_state, run, run_ok, seed, seeded_storage,
    select, set_lineage, stamp, stamp_at, MV, TENANTS,
};
use super::EngineCore;
use crate::catalog::materialized::lineage::MatviewLineage;
use crate::catalog::materialized::materialization_marks::{
    list_all_marks_page_in, mark_failed_if_matches_in_txn, read_mark_in, MarkState, MAX_MARK_PAGE,
};
use crate::catalog::materialized::test_support::lineage_of;
use crate::kernel::CpuScalarProvider;
use crate::storage::Storage;
use crate::test_util::temp_db::{unique_db_path, CleanupGuard};
use redb::{ReadableDatabase as _, TableDefinition};
use std::path::Path;
use std::time::Duration;

fn limits() -> MaterializationJobLimits {
    MaterializationJobLimits::new(usize::MAX, Duration::from_secs(60), 3, Duration::ZERO)
        .expect("limits")
}

/// 1 回目の起動（基表・各テナントの行つき）。
fn first_boot(path: &Path, injected: &[&str]) -> EngineCore {
    EngineCore::from_storage(seeded_storage(path), Box::new(CpuScalarProvider))
        .with_materialization_contexts(injected.iter().map(|t| ctx(t)).collect())
        .with_materialization_job_limits(limits())
}

/// 開き直し（注入集合を差し替えられる）。
fn reopen(path: &Path, injected: &[&str]) -> EngineCore {
    EngineCore::from_storage(
        Storage::open(path).expect("reopen"),
        Box::new(CpuScalarProvider),
    )
    .with_materialization_contexts(injected.iter().map(|t| ctx(t)).collect())
    .with_materialization_job_limits(limits())
}

fn drain(core: &EngineCore) -> MaterializationCycle {
    core.drain_materialization_jobs_for_test(10_000)
}

fn mark_count(core: &EngineCore) -> usize {
    let rt = core.storage.db().begin_read().expect("read");
    list_all_marks_page_in(&rt, None, MAX_MARK_PAGE)
        .expect("list")
        .entries
        .len()
}

fn mark_state(
    core: &EngineCore,
    name: &str,
    lineage: MatviewLineage,
    tenant: &str,
) -> Option<(MarkState, u64)> {
    let rt = core.storage.db().begin_read().expect("read");
    read_mark_in(&rt, name, lineage.generation, &key(tenant))
        .expect("read mark")
        .map(|m| (m.state, m.version))
}

fn set_failed(core: &EngineCore, name: &str, lineage: MatviewLineage, tenant: &str) {
    let txn = core.storage.begin_write_txn().expect("writer");
    mark_failed_if_matches_in_txn(&txn, name, lineage, &key(tenant)).expect("fail");
    crate::recovery::commit_boundary::commit(txn).expect("commit");
}

/// bob・carol の印だけを残して再起動すると、要求の後の流しきりで両方が実体化する。要求の直後は何も書かれない。
#[test]
fn restart_resumes_pending_marks_and_materializes() {
    let path = unique_db_path("resume-basic");
    let _g = CleanupGuard(path.clone());
    let lineage = {
        let core = first_boot(&path, &TENANTS);
        run_ok(&core, "alice", MV);
        seed(&core.storage, "bob", 20, "b2");
        let lineage = lineage_of(&core.storage, "mv");
        stamp(&core, "mv", "bob");
        stamp(&core, "mv", "carol");
        lineage
    };
    let core = reopen(&path, &TENANTS);
    assert!(!select(&core, "bob").contains("b2"));
    core.request_materialization_resume();
    // 要求は O(1) で、サイクルを回すまで印も実体も変わらない。
    assert!(core.materialization_resume_pending_for_test());
    assert!(mark_exists(&core, "mv", lineage.generation, "bob"));
    assert!(!select(&core, "bob").contains("b2"));
    assert_eq!(drain(&core), MaterializationCycle::Idle);
    assert!(!core.materialization_resume_pending_for_test());
    assert_eq!(mark_count(&core), 0);
    let b = select(&core, "bob");
    assert!(
        b.contains("b1") && b.contains("b2") && !b.contains("c1"),
        "{b}"
    );
    let c = select(&core, "carol");
    assert!(c.contains("c1") && !c.contains("b1"), "{c}");
}

/// ページ件数 1 で、走査の途中・ジョブの途中のどちらで止めて開き直しても、最終的に全文脈が実体化する。
#[test]
fn stopping_midway_and_reopening_converges() {
    let path = unique_db_path("resume-converge");
    let _g = CleanupGuard(path.clone());
    {
        let core = first_boot(&path, &TENANTS);
        run_ok(&core, "alice", MV);
        for t in TENANTS {
            stamp(&core, "mv", t);
        }
    }
    for cycles in [1usize, 3, 5] {
        let core = reopen(&path, &TENANTS);
        core.set_resume_page_limit_for_test(1);
        core.request_materialization_resume();
        for _ in 0..cycles {
            core.run_materialization_cycle(Duration::ZERO);
        }
        // ここで drop（プロセス停止の代わり）。
    }
    let core = reopen(&path, &TENANTS);
    core.set_resume_page_limit_for_test(1);
    core.request_materialization_resume();
    assert_eq!(drain(&core), MaterializationCycle::Idle);
    assert_eq!(mark_count(&core), 0);
    for (t, body) in [("alice", "a1"), ("bob", "b1"), ("carol", "c1")] {
        assert!(select(&core, t).contains(body), "{t}");
    }
}

/// bob の印だけを残して開き直しても、alice・carol の実体・印・有効性と読み取りは変わらない。
#[test]
fn other_tenants_are_byte_identical_after_resume() {
    let path = unique_db_path("resume-3t");
    let _g = CleanupGuard(path.clone());
    {
        let core = first_boot(&path, &TENANTS);
        run_ok(&core, "alice", MV);
        stamp(&core, "mv", "carol");
        core.enqueue_materialization("mv", lineage_of(&core.storage, "mv"));
        assert_eq!(drain(&core), MaterializationCycle::Idle);
        stamp(&core, "mv", "bob");
    }
    let core = reopen(&path, &TENANTS);
    let before_a = raw_state(&core, "mv", "alice");
    let before_c = raw_state(&core, "mv", "carol");
    let sel = (select(&core, "alice"), select(&core, "carol"));
    assert!(!before_a.0.is_empty() && !before_c.0.is_empty());
    let before_b = raw_state(&core, "mv", "bob");
    core.request_materialization_resume();
    assert_eq!(drain(&core), MaterializationCycle::Idle);
    assert_eq!(before_a, raw_state(&core, "mv", "alice"));
    assert_eq!(before_c, raw_state(&core, "mv", "carol"));
    assert_eq!(sel, (select(&core, "alice"), select(&core, "carol")));
    assert_ne!(before_b, raw_state(&core, "mv", "bob"));
    assert!(select(&core, "bob").contains("b1"));
}

/// 無効な印 4 種を「待ち」「失敗」の両方で置く。すべて消え、ジョブは作られず、実体は書かれない。
/// 有効な印（mv の alice）だけが再開される。
#[test]
fn invalid_marks_are_removed_whether_pending_or_failed() {
    let path = unique_db_path("resume-invalid");
    let _g = CleanupGuard(path.clone());
    {
        let core = first_boot(&path, &TENANTS);
        for n in ["mv", "mvd", "mvg", "mvu"] {
            run_ok(
                &core,
                "alice",
                &format!("CREATE MATERIALIZED VIEW {n} AS SELECT body FROM docs"),
            );
        }
        // CREATE が積んだ他文脈のジョブと印は流しきって消す（Issue #3944）。以降の印は各テストが手で立てる。
        core.drain_materialization_jobs_for_test(10_000);
        // 世代違い: 印を立ててから定義の世代を進める。
        let lg = lineage_of(&core.storage, "mvg");
        stamp(&core, "mvg", "bob");
        stamp(&core, "mvg", "alice");
        set_failed(&core, "mvg", lg, "alice");
        set_lineage(
            &core,
            "mvg",
            MatviewLineage {
                generation: lg.generation + 7,
                version: lg.version,
            },
        );
        // 定義なし: 印を立ててから DROP する。
        let ld = lineage_of(&core.storage, "mvd");
        stamp(&core, "mvd", "bob");
        stamp(&core, "mvd", "alice");
        set_failed(&core, "mvd", ld, "alice");
        run_ok(&core, "alice", "DROP MATERIALIZED VIEW mvd");
        // populated 偽。
        run_ok(&core, "alice", "REFRESH MATERIALIZED VIEW mvu WITH NO DATA");
        let lu = lineage_of(&core.storage, "mvu");
        stamp(&core, "mvu", "bob");
        stamp(&core, "mvu", "alice");
        set_failed(&core, "mvu", lu, "alice");
        // 注入集合外（carol）は、有効な mv に立てる。
        stamp(&core, "mv", "carol");
        stamp(&core, "mv", "bob");
    }
    // carol を注入集合から外して開き直す。
    let core = reopen(&path, &["alice", "bob"]);
    assert_eq!(mark_count(&core), 8);
    // 印以外（実体のメタ・行・有効性）の生の状態。印は消えるので比べない。
    let carol_data = |core: &EngineCore| {
        let r = raw_state(core, "mv", "carol");
        (r.0, r.1, r.3)
    };
    let before_c = carol_data(&core);
    let invalid_entities = |core: &EngineCore| {
        let mut v = Vec::new();
        for t in ["alice", "bob"] {
            v.extend(
                super::matview_job_tests::dump_pairs(core, "matview_generation_entities", t)
                    .into_iter()
                    .filter(|(k, _)| {
                        ["mvd", "mvg", "mvu"]
                            .iter()
                            .any(|n| k.starts_with(n.as_bytes()))
                    }),
            );
        }
        v
    };
    let before_entities = invalid_entities(&core);
    core.request_materialization_resume();
    // 再開走査だけを 1 サイクルずつ進め、展開前に確かめる（無効な印が消え、有効な印だけが残る）。
    while core.materialization_resume_pending_for_test() {
        core.run_materialization_cycle(Duration::ZERO);
    }
    assert_eq!(mark_count(&core), 1, "only the valid pending mark is left");
    let (batches, jobs, _) = core.materialization_queue_lens_for_test();
    assert_eq!((batches, jobs), (1, 0), "only (mv, generation) is queued");
    assert_eq!(drain(&core), MaterializationCycle::Idle);
    assert_eq!(mark_count(&core), 0);
    // 無効な印の実体は書かれず（再開前後で不変）、外れた文脈（carol）の実体も書き直されない。
    assert_eq!(before_entities, invalid_entities(&core));
    assert!(select(&core, "bob").contains("b1"));
    assert_eq!(before_c, carol_data(&core));
}

/// 外れた文脈のジョブを走査の後で直接積んでも、その文脈の実体は書かれない（順序によらず再確認が守る）。
#[test]
fn job_for_removed_context_never_writes() {
    let path = unique_db_path("resume-outside");
    let _g = CleanupGuard(path.clone());
    let lineage = {
        let core = first_boot(&path, &TENANTS);
        run_ok(&core, "alice", MV);
        stamp(&core, "mv", "carol");
        lineage_of(&core.storage, "mv")
    };
    let core = reopen(&path, &["alice", "bob"]);
    core.request_materialization_resume();
    assert_eq!(drain(&core), MaterializationCycle::Idle);
    assert!(!mark_exists(&core, "mv", lineage.generation, "carol"));
    let before = raw_state(&core, "mv", "carol");
    assert_eq!(
        core.run_materialization_job(&job("mv", lineage, "carol")),
        Ok(super::matview_job::MaterializationJobOutcome::Discarded(
            super::matview_job::JobDiscard::ContextNotInjected
        ))
    );
    assert_eq!(before, raw_state(&core, "mv", "carol"));
}

/// 有効な「失敗」の印は起動時に再試行されず、「失敗」のまま残る。打ち直す（`stamp_at`）と次の入口でジョブが走る。
#[test]
fn valid_failed_mark_is_not_retried_until_restamped() {
    let path = unique_db_path("resume-failed");
    let _g = CleanupGuard(path.clone());
    let lineage = {
        let core = first_boot(&path, &TENANTS);
        run_ok(&core, "alice", MV);
        seed(&core.storage, "bob", 20, "b2");
        let l = lineage_of(&core.storage, "mv");
        stamp(&core, "mv", "bob");
        set_failed(&core, "mv", l, "bob");
        l
    };
    let core = reopen(&path, &TENANTS);
    core.request_materialization_resume();
    assert_eq!(drain(&core), MaterializationCycle::Idle);
    assert_eq!(
        mark_state(&core, "mv", lineage, "bob"),
        Some((MarkState::Failed, lineage.version))
    );
    assert!(!select(&core, "bob").contains("b2"));
    stamp_at(&core, "mv", lineage, "bob");
    core.enqueue_materialization("mv", lineage);
    assert_eq!(drain(&core), MaterializationCycle::Idle);
    assert!(select(&core, "bob").contains("b2"));
}

/// 1 txn の削除はページ件数まで。保存の失敗・writer の保持では印を取りこぼさず、同じ位置から再試行する。
/// ログは固定文言だけでテナント名を含まない。
#[test]
fn deletion_is_bounded_per_txn_and_retries_without_losing_marks() {
    let path = unique_db_path("resume-bounded");
    let _g = CleanupGuard(path.clone());
    {
        let core = first_boot(&path, &TENANTS);
        for n in ["mv", "mw"] {
            run_ok(
                &core,
                "alice",
                &format!("CREATE MATERIALIZED VIEW {n} AS SELECT body FROM docs"),
            );
        }
        for n in ["mv", "mw"] {
            for t in TENANTS {
                stamp(&core, n, t);
            }
        }
        // 5 件を無効にする（世代違い）。1 件（mw の carol）は有効のまま残す。
        for n in ["mv", "mw"] {
            let l = lineage_of(&core.storage, n);
            set_lineage(
                &core,
                n,
                MatviewLineage {
                    generation: l.generation + 7,
                    version: l.version,
                },
            );
        }
        let l = lineage_of(&core.storage, "mw");
        stamp(&core, "mw", "carol");
        assert_eq!(
            mark_state(&core, "mw", l, "carol").map(|s| s.0),
            Some(MarkState::Pending)
        );
    }
    let core = reopen(&path, &TENANTS);
    core.set_resume_page_limit_for_test(2);
    assert_eq!(mark_count(&core), 7);
    core.request_materialization_resume();
    // 1 サイクル = 1 ページ（2 件）まで。
    assert_eq!(
        core.run_materialization_cycle(Duration::ZERO),
        MaterializationCycle::Worked
    );
    assert_eq!(mark_count(&core), 5);
    // 保存の失敗: 走査は残り、印は減らない。
    core.inject_materialization_storage_faults_for_test(1);
    core.run_materialization_cycle(Duration::ZERO);
    assert!(core.materialization_resume_pending_for_test());
    assert_eq!(mark_count(&core), 5);
    // writer を保持している間は数えずに再試行する。
    {
        let _held = core.storage.begin_write_txn().expect("writer");
        core.run_materialization_cycle(Duration::ZERO);
        assert!(core.materialization_resume_pending_for_test());
    }
    assert_eq!(drain(&core), MaterializationCycle::Idle);
    assert_eq!(mark_count(&core), 0);
    let log = core.materialization_log_for_test();
    assert_eq!(log, vec![LOG_RESUME_FAILED]);
    assert!(log
        .iter()
        .all(|m| !m.contains("alice") && !m.contains("bob")));
}

/// 前方の再開位置つきの走査の進行中にキューが満杯で要求を落としたら、走査の終端で先頭から再走査する予約を残す
/// （通り過ぎた位置の印を取りこぼさない）。予約は再走査の積み直しで消える。
#[test]
fn full_queue_during_forward_scan_reserves_rescan_from_start() {
    use super::matview_executor::MAX_PENDING_BATCHES;
    let path = unique_db_path("resume-rescan");
    let _g = CleanupGuard(path.clone());
    {
        let core = first_boot(&path, &TENANTS);
        run_ok(
            &core,
            "alice",
            "CREATE MATERIALIZED VIEW mv AS SELECT body FROM docs",
        );
        for t in TENANTS {
            stamp(&core, "mv", t);
        }
    }
    let core = reopen(&path, &TENANTS);
    core.set_resume_page_limit_for_test(1);
    core.request_materialization_resume();
    core.run_materialization_cycle(Duration::ZERO);
    // 前方の位置つきの走査が残っている。
    assert!(core.materialization_resume_pending_for_test());
    let lineage = lineage_of(&core.storage, "mv");
    for i in 0..(MAX_PENDING_BATCHES + 5) {
        core.enqueue_materialization(&format!("n{i}"), lineage);
    }
    assert!(core.materialization_rescan_after_resume_for_test());
    assert_eq!(drain(&core), MaterializationCycle::Idle);
    assert!(!core.materialization_rescan_after_resume_for_test());
    assert!(!core.materialization_resume_pending_for_test());
}

/// 注入なし・読み取りレプリカでは要求しても走査が作られず、印は消えず、ジョブも走らない。
#[test]
fn noop_without_injection_and_on_read_replica() {
    let (core, _g) = new_core_with("resume-noinject", None);
    run_ok(&core, "alice", MV);
    let lineage = lineage_of(&core.storage, "mv");
    stamp(&core, "mv", "bob");
    core.request_materialization_resume();
    assert!(!core.materialization_resume_pending_for_test());
    assert_eq!(
        core.run_materialization_cycle(Duration::ZERO),
        MaterializationCycle::Idle
    );
    assert!(mark_exists(&core, "mv", lineage.generation, "bob"));

    let (mut core, _g2) = new_core_with("resume-replica", Some(&TENANTS));
    run_ok(&core, "alice", MV);
    stamp(&core, "mv", "bob");
    core.storage.mark_read_replica();
    core.request_materialization_resume();
    assert!(!core.materialization_resume_pending_for_test());
    assert_eq!(
        core.run_materialization_cycle(Duration::ZERO),
        MaterializationCycle::Idle
    );
    assert!(mark_exists(&core, "mv", lineage.generation, "bob"));
}

/// 走査が「待ち」と判定した印でも、ジョブは書く txn の中で再確認し直す（走査の判定を持ち越さない）。
#[test]
fn job_rechecks_even_after_the_scan_accepted_the_mark() {
    let (core, _g) = new_core_with("resume-recheck", Some(&TENANTS));
    run_ok(&core, "alice", MV);
    let lineage = lineage_of(&core.storage, "mv");
    stamp(&core, "mv", "bob");
    core.request_materialization_resume();
    while core.materialization_resume_pending_for_test() {
        core.run_materialization_cycle(Duration::ZERO);
    }
    assert_eq!(core.materialization_queue_lens_for_test().0, 1);
    set_lineage(
        &core,
        "mv",
        MatviewLineage {
            generation: lineage.generation + 7,
            version: lineage.version,
        },
    );
    assert_eq!(drain(&core), MaterializationCycle::Idle);
    assert!(!mark_exists(&core, "mv", lineage.generation, "bob"));
    assert!(!select(&core, "bob").contains("b1"));
}

/// 版が定義と違う印（古い・新しい）には触れず、再開もしない。decode 不能な印にも触れず、他の印の再開を止めない。
#[test]
fn version_mismatched_and_undecodable_marks_are_left_alone() {
    let path = unique_db_path("resume-leave");
    let _g = CleanupGuard(path.clone());
    let (lm, lw) = {
        let core = first_boot(&path, &TENANTS);
        for n in ["mv", "mw"] {
            run_ok(
                &core,
                "alice",
                &format!("CREATE MATERIALIZED VIEW {n} AS SELECT body FROM docs"),
            );
        }
        // CREATE が積んだ他文脈のジョブと印は流しきって消す（Issue #3944）。以降の印は各テストが手で立てる。
        core.drain_materialization_jobs_for_test(10_000);
        seed(&core.storage, "bob", 20, "b2");
        let bump = |n: &str, by: u64| {
            let l = lineage_of(&core.storage, n);
            let next = MatviewLineage {
                generation: l.generation,
                version: l.version + by,
            };
            set_lineage(&core, n, next);
            (l, next)
        };
        // mv: carol は古い版（定義の版を進める前に立てる）、bob は現行の版。
        let l0 = lineage_of(&core.storage, "mv");
        stamp(&core, "mv", "carol");
        let (_, cur) = bump("mv", 5);
        stamp_at(&core, "mv", cur, "bob");
        // mw: alice は定義より新しい版（先行。立てた後で定義の版を戻す）。
        let (w0, w1) = bump("mw", 5);
        stamp_at(&core, "mw", w1, "alice");
        set_lineage(&core, "mw", w0);
        (l0, w1)
    };
    {
        let core = reopen(&path, &TENANTS);
        // decode 不能な印（名前が mv の前後に並ぶ 2 件）。
        let w = core.storage.db().begin_write().expect("write");
        {
            let def: TableDefinition<(&str, &[u8]), &[u8]> =
                TableDefinition::new("matview_materialization_marks");
            let mut t = w.open_table(def).expect("table");
            t.insert(("aaa", [1u8, 2, 3].as_slice()), b"x".as_slice())
                .expect("insert");
            t.insert(("zzz", [9u8].as_slice()), b"y".as_slice())
                .expect("insert");
        }
        w.commit().expect("commit");
    }
    let core = reopen(&path, &TENANTS);
    assert_eq!(mark_count(&core), 5);
    core.request_materialization_resume();
    assert_eq!(drain(&core), MaterializationCycle::Idle);
    // bob（現行の版）だけが実体化して消え、版違いの carol（古い）・alice（先行）と decode 不能 2 件は残る。
    let cur = lineage_of(&core.storage, "mv");
    assert!(!mark_exists(&core, "mv", cur.generation, "bob"));
    assert!(select(&core, "bob").contains("b2"));
    assert_eq!(mark_count(&core), 4);
    assert_eq!(
        mark_state(&core, "mv", lm, "carol").map(|s| s.1),
        Some(lm.version)
    );
    assert_eq!(
        mark_state(&core, "mw", lw, "alice").map(|s| s.1),
        Some(lw.version)
    );
}

/// 注入集合と SCHEMA 配下の印: ログ・要求は固定で、要求の再実行は冪等。
#[test]
fn repeated_requests_are_idempotent() {
    let (core, _g) = new_core_with("resume-idem", Some(&TENANTS));
    run_ok(&core, "alice", MV);
    stamp(&core, "mv", "bob");
    core.request_materialization_resume();
    core.request_materialization_resume();
    assert_eq!(drain(&core), MaterializationCycle::Idle);
    assert_eq!(mark_count(&core), 0);
    core.request_materialization_resume();
    assert_eq!(drain(&core), MaterializationCycle::Idle);
    assert!(run(&core, "bob", "SELECT body FROM mv").contains("b1"));
}
