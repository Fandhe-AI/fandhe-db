//! 起動時の掃除（TABLE-42 のポインタ。Issue #3950。設計記録: `docs/design/matview-materialization-boundary.md` の 5 節）を、
//! alice・bob・carol の 3 テナントで検証するクレート内テスト。core を drop して注入集合を変えて開き直し、
//! `request_matview_startup_sweep` の後に同期サイクルを流して確かめる。
//!
//! 固定すること:
//! - 認証構成から外した文脈（carol）の実体・印・一意性の有効性が回収され、残る文脈（alice・bob）の実体・読み取りは不変
//! - 外した文脈を戻しても旧実体は復活せず `55000`（初回）になり、次の `REFRESH ... WITH DATA` で最初の印が立つ
//! - 分割 commit の途中・保存の失敗・再起動をまたいでも収束し、途中でも外れた文脈は `55000`
//! - 再開走査より先に動く（順序を入れ替えても外れた文脈へは書かない）。注入なし・空の注入・読み取りレプリカでは動かない
//! - 定義にも要求にも属さない世代（定義なし・古い世代・定義なしの旧レイアウト）は掃除要求として登録され、掃除ジョブが消す
//! - 他テナントの明示 Tx を `40001` にせず、キャッシュの世代（`cache_generation`）も進めず、ログは固定文言だけ
//! - 孤児の登録は read txn で候補を選び、writer を握る間の物理表の一覧の走査回数が計画の件数に比例する範囲に収まり、
//!   行表の一覧は 1 回の実行で 1 度だけ引く（上限超過時はページごとの引き直しへ退避して同じ候補を拾う）

use super::matview_executor::{
    MaterializationCycle, MaterializationJobLimits, LOG_SWEEP_FAILED, LOG_SWEEP_GAVE_UP,
};
use super::matview_job_tests::{
    ctx, job, key, mark_exists, new_core_with, raw_state, run, run_ok, seed, seeded_storage,
    select, stamp, MV, TENANTS,
};
use super::matview_startup_sweep::SweepPhase;
use super::matview_startup_sweep::SweepStep;
use super::EngineCore;
use crate::catalog::materialized::cleanup_requests::list_cleanup_requests_page_in;
use crate::catalog::materialized::orphan_generations::{
    plan_orphan_page, rows_listings_for_test, OrphanCursor,
};
use crate::catalog::materialized::test_support::{
    lineage_of, put_entity_raw, revert_to_pre_keyed_layout,
};
use crate::catalog::materialized::{next_matview_name_after, MATERIALIZED_VIEWS_TABLE};
use crate::kernel::CpuScalarProvider;
use crate::sql::mode::SessionState;
use crate::storage::integrity::IntegrityOptions;
use crate::storage::Storage;
use crate::test_util::temp_db::{unique_db_path, CleanupGuard};
use redb::{ReadableDatabase as _, TableHandle as _};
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

/// 起動処理と同じ順で要求し、流しきる（掃除 → 再開）。
fn settle(core: &EngineCore) {
    core.request_matview_startup_sweep();
    core.request_materialization_resume();
    assert_eq!(drain(core), MaterializationCycle::Idle);
}

/// 1 テナントの（メタ・行・印・有効性）の件数。
fn counts(core: &EngineCore, tenant: &str) -> (usize, usize, usize, usize) {
    let s = raw_state(core, "mv", tenant);
    (s.0.len(), s.1.len(), s.2.len(), s.3.len())
}

fn is_55000(out: &str) -> bool {
    out.starts_with("err 55000")
}

fn request_count(core: &EngineCore) -> usize {
    let rt = core.storage.db().begin_read().expect("read");
    list_cleanup_requests_page_in(&rt, None, 256)
        .expect("list")
        .entries
        .len()
}

/// 整合検査の matview 系の報告（矛盾が無いか・件数）。
fn findings(core: &EngineCore) -> (bool, usize) {
    let report = core
        .storage
        .verify_integrity(&IntegrityOptions::default())
        .expect("verify");
    let n = report
        .findings
        .iter()
        .filter(|f| f.kind.code().starts_with("matview"))
        .count();
    (report.is_consistent(), n)
}

/// alice が mv・UNIQUE 索引を作って 3 文脈とも実体化し、carol の印を立てて止める（`extra_carol_rows` は carol の追加行）。
fn prepare(path: &Path, extra_carol_rows: u64) {
    let core = first_boot(path, &TENANTS);
    for i in 0..extra_carol_rows {
        seed(&core.storage, "carol", 100 + i, &format!("c-extra-{i}"));
    }
    run_ok(&core, "alice", MV);
    run_ok(&core, "alice", "CREATE UNIQUE INDEX mv_body ON mv (body)");
    run_ok(&core, "alice", "REFRESH MATERIALIZED VIEW mv");
    drain(&core);
    stamp(&core, "mv", "carol");
}

/// carol を外すと、carol の実体・印・有効性だけが回収される。alice・bob はバイト一致で、要求は O(1)。戻すと `55000`、
/// REFRESH の後は新しい内容を読む。
#[test]
fn removed_context_is_reclaimed_and_others_stay_byte_identical() {
    let path = unique_db_path("sweep-basic");
    let _g = CleanupGuard(path.clone());
    prepare(&path, 0);
    let core = reopen(&path, &["alice", "bob"]);
    let lineage = lineage_of(&core.storage, "mv");
    let (a, b) = (
        raw_state(&core, "mv", "alice"),
        raw_state(&core, "mv", "bob"),
    );
    let sel = (select(&core, "alice"), select(&core, "bob"));
    let c = counts(&core, "carol");
    assert!(c.0 > 0 && c.1 > 0 && c.2 > 0 && c.3 > 0, "{c:?}");
    core.request_matview_startup_sweep();
    // 要求は O(1) で、サイクルを回すまで何も書かない。
    assert!(core.matview_startup_sweep_pending_for_test());
    assert_eq!(counts(&core, "carol"), c);
    settle(&core);
    assert!(!core.matview_startup_sweep_pending_for_test());
    assert_eq!(counts(&core, "carol"), (0, 0, 0, 0));
    assert!(!mark_exists(&core, "mv", lineage.generation, "carol"));
    assert_eq!(a, raw_state(&core, "mv", "alice"));
    assert_eq!(b, raw_state(&core, "mv", "bob"));
    assert_eq!(sel, (select(&core, "alice"), select(&core, "bob")));
    assert!(is_55000(&select(&core, "carol")));
    assert_eq!(findings(&core), (true, 0));
    // 戻しても旧実体は復活しない。
    drop(core);
    let core = reopen(&path, &TENANTS);
    settle(&core);
    assert!(is_55000(&select(&core, "carol")), "no resurrection");
    assert_eq!(counts(&core, "carol"), (0, 0, 0, 0));
    // 次の REFRESH WITH DATA で最初の印が立ち、ジョブが carol の実体を作る。
    run_ok(&core, "alice", "REFRESH MATERIALIZED VIEW mv");
    drain(&core);
    assert!(select(&core, "carol").contains("c1"));
    assert_eq!(findings(&core), (true, 0));
}

/// 注入なし・空の注入・読み取りレプリカでは要求しても動かず、何も消えない（空を「全部外れた」と読まない）。
#[test]
fn noop_without_injection_with_empty_injection_and_on_read_replica() {
    let (core, _g) = new_core_with("sweep-noinject", None);
    run_ok(&core, "alice", MV);
    core.request_matview_startup_sweep();
    assert!(!core.matview_startup_sweep_pending_for_test());
    assert_eq!(
        core.run_materialization_cycle(Duration::ZERO),
        MaterializationCycle::Idle
    );

    let path = unique_db_path("sweep-empty");
    let _g2 = CleanupGuard(path.clone());
    prepare(&path, 0);
    let before = {
        let core = reopen(&path, &[]);
        let before = counts(&core, "carol");
        core.request_matview_startup_sweep();
        assert!(!core.matview_startup_sweep_pending_for_test());
        assert_eq!(drain(&core), MaterializationCycle::Idle);
        assert_eq!(counts(&core, "carol"), before);
        before
    };
    let mut core = reopen(&path, &["alice", "bob"]);
    core.storage.mark_read_replica();
    core.request_matview_startup_sweep();
    assert!(!core.matview_startup_sweep_pending_for_test());
    assert_eq!(counts(&core, "carol"), before);
}

/// 予算を小さくすると commit が分割され、途中の各時点で carol は `55000`、alice・bob は不変。
#[test]
fn small_budget_splits_commits_and_other_tenants_never_change() {
    let path = unique_db_path("sweep-split");
    let _g = CleanupGuard(path.clone());
    prepare(&path, 30);
    let core = reopen(&path, &["alice", "bob"]);
    core.set_matview_sweep_budget_for_test(4);
    let (a, b) = (
        raw_state(&core, "mv", "alice"),
        raw_state(&core, "mv", "bob"),
    );
    core.request_matview_startup_sweep();
    let mut steps = 0;
    while core.run_materialization_cycle(Duration::ZERO) == MaterializationCycle::Worked {
        steps += 1;
        if steps == 1 {
            // 最初の commit でメタが消え、残りの行が読まれることは無い。
            assert!(is_55000(&select(&core, "carol")));
        }
        assert_eq!(a, raw_state(&core, "mv", "alice"));
        assert_eq!(b, raw_state(&core, "mv", "bob"));
        assert!(steps < 1000);
    }
    assert!(steps >= 5, "commits must be split: {steps}");
    assert_eq!(counts(&core, "carol"), (0, 0, 0, 0));
    assert_eq!(findings(&core), (true, 0));
}

/// 途中（メタは消え行が残る）で止まって開き直すと、(1) 外したままなら残りを拾って収束し、(2) 戻した場合は `55000` のまま
/// 残りの行は読まれず、次の REFRESH とジョブで消えて新しい内容になる。
#[test]
fn stopping_midway_converges_and_returned_context_stays_55000_until_refresh() {
    for returned in [false, true] {
        let path = unique_db_path("sweep-crash");
        let _g = CleanupGuard(path.clone());
        prepare(&path, 30);
        {
            let core = reopen(&path, &["alice", "bob"]);
            core.set_matview_sweep_budget_for_test(4);
            core.request_matview_startup_sweep();
            for _ in 0..3 {
                core.run_materialization_cycle(Duration::ZERO);
            }
            let c = counts(&core, "carol");
            assert_eq!((c.0, c.2, c.3), (0, 0, 0));
            assert!(c.1 > 0, "rows must remain midway");
        }
        if !returned {
            let core = reopen(&path, &["alice", "bob"]);
            settle(&core);
            assert_eq!(counts(&core, "carol"), (0, 0, 0, 0));
            assert_eq!(findings(&core), (true, 0));
            continue;
        }
        let core = reopen(&path, &TENANTS);
        settle(&core);
        assert!(is_55000(&select(&core, "carol")));
        assert!(
            counts(&core, "carol").1 > 0,
            "leftover rows are not touched"
        );
        run_ok(&core, "alice", "REFRESH MATERIALIZED VIEW mv");
        drain(&core);
        let out = select(&core, "carol");
        assert!(out.contains("c1") && out.contains("c-extra-29"), "{out}");
        // 入れ替えが文脈の範囲を消してから書くので、残りの行は 31 件だけになる。
        assert_eq!(counts(&core, "carol").1, 31);
    }
}

/// 保存の失敗は同じ位置から再試行して収束し、上限を超えると今回の起動の掃除は諦めて再開走査へ進む（固定文言だけ）。
#[test]
fn storage_failures_retry_then_give_up_without_blocking_resume() {
    let path = unique_db_path("sweep-fault");
    let _g = CleanupGuard(path.clone());
    prepare(&path, 0);
    let core = reopen(&path, &["alice", "bob"]);
    core.inject_materialization_storage_faults_for_test(2);
    settle(&core);
    assert_eq!(counts(&core, "carol"), (0, 0, 0, 0));
    assert!(core
        .materialization_log_for_test()
        .contains(&LOG_SWEEP_FAILED));

    drop(core);
    let path2 = unique_db_path("sweep-giveup");
    let _g2 = CleanupGuard(path2.clone());
    prepare(&path2, 0);
    let core = reopen(&path2, &["alice", "bob"]);
    // bob の古い印を立てておく（再開走査が進んだ証拠にする）。
    stamp(&core, "mv", "bob");
    // 掃除は 4 回目の失敗（再試行 3 回の超過）で諦め、再開走査は失敗なしで進む。
    core.inject_materialization_storage_faults_for_test(4);
    settle(&core);
    let log = core.materialization_log_for_test();
    assert!(log.contains(&LOG_SWEEP_GAVE_UP), "{log:?}");
    assert!(!core.materialization_resume_pending_for_test());
    assert!(!core.matview_startup_sweep_pending_for_test());
    // 掃除は諦めたので carol の実体は残り（次の起動で回収される）、ログにテナント名・件数は無い。
    assert!(counts(&core, "carol").0 > 0);
    assert!(log
        .iter()
        .all(|m| !m.contains("carol") && !m.contains("alice") && !m.contains("bob")));
}

/// 順序を入れ替えても（再開走査が先・外れた文脈のジョブを直接積む）、外れた文脈へは書かず、最終状態は同じ。
#[test]
fn order_does_not_matter_and_jobs_never_write_for_removed_contexts() {
    let path = unique_db_path("sweep-order");
    let _g = CleanupGuard(path.clone());
    prepare(&path, 0);
    let core = reopen(&path, &["alice", "bob"]);
    let lineage = lineage_of(&core.storage, "mv");
    // (a) 再開を先に流しきってから掃除する。
    core.request_materialization_resume();
    assert_eq!(drain(&core), MaterializationCycle::Idle);
    core.request_matview_startup_sweep();
    assert_eq!(drain(&core), MaterializationCycle::Idle);
    assert_eq!(counts(&core, "carol"), (0, 0, 0, 0));
    // (c) 外れた文脈のジョブを直接走らせても書かない（掃除の前後どちらでも）。
    let out = core.run_materialization_job(&job("mv", lineage, "carol"));
    assert!(out.is_ok(), "{out:?}");
    assert_eq!(counts(&core, "carol"), (0, 0, 0, 0));
    assert!(!mark_exists(&core, "mv", lineage.generation, "carol"));
}

/// 掃除は再開走査より先に取り出され、掃除がバックオフで待つ間も再開走査は取られない。
#[test]
fn sweep_runs_before_resume_and_holds_it_back_while_backing_off() {
    let path = unique_db_path("sweep-priority");
    let _g = CleanupGuard(path.clone());
    prepare(&path, 0);
    let core = reopen(&path, &["alice", "bob"]).with_materialization_job_limits(
        MaterializationJobLimits::new(
            usize::MAX,
            Duration::from_secs(60),
            3,
            Duration::from_secs(1),
        )
        .expect("limits"),
    );
    core.request_matview_startup_sweep();
    core.request_materialization_resume();
    // 掃除の最初の 1 ステップが保存の失敗になり、バックオフで待つ。
    core.inject_materialization_storage_faults_for_test(1);
    assert_eq!(
        core.run_materialization_cycle(Duration::ZERO),
        MaterializationCycle::Worked
    );
    assert!(core.matview_startup_sweep_pending_for_test());
    // 待ちの間は再開走査が取られない。
    assert_eq!(
        core.run_materialization_cycle(Duration::ZERO),
        MaterializationCycle::Deferred
    );
    assert!(core.materialization_resume_pending_for_test());
    // 掃除が終わって初めて再開走査が動く。
    std::thread::sleep(Duration::from_millis(1100));
    assert_eq!(drain(&core), MaterializationCycle::Idle);
    assert!(!core.materialization_resume_pending_for_test());
    assert_eq!(counts(&core, "carol"), (0, 0, 0, 0));
}

/// 掃除の commit は、mv を読んだ他テナント（alice）の明示 Tx を `40001` にしない（足跡も表世代の bump も付けない）。
#[test]
fn sweep_does_not_abort_other_tenants_explicit_transactions() {
    let path = unique_db_path("sweep-observe");
    let _g = CleanupGuard(path.clone());
    prepare(&path, 0);
    let core = reopen(&path, &["alice", "bob"]);
    let mut session = SessionState::default();
    let mut txn = core.new_session_transaction();
    let step = |session: &mut SessionState, txn: &mut _, sql: &str| {
        core.execute_sql_in_txn(&ctx("alice"), session, txn, sql)
            .map(|_| ())
            .map_err(|e| format!("{} {e}", e.wire_code()))
    };
    step(&mut session, &mut txn, "BEGIN").expect("begin");
    step(&mut session, &mut txn, "SELECT body FROM mv").expect("select");
    settle(&core);
    assert_eq!(counts(&core, "carol"), (0, 0, 0, 0));
    step(
        &mut session,
        &mut txn,
        "INSERT INTO other (id, embedding, n) VALUES (1, '[1.0, 0.0]', 1) USING OPERATION_ID 'sweep-observe-1'",
    )
    .expect("insert after sweep");
    step(&mut session, &mut txn, "COMMIT").expect("commit must not be 40001");
}

/// SCHEMA 配下は所有テナントの文脈だけが残る。所有者でない文脈の実体は消え、所有者の実体は残る。
#[test]
fn schema_scoped_matview_keeps_only_the_owner_tenants_context() {
    let path = unique_db_path("sweep-schema");
    let _g = CleanupGuard(path.clone());
    {
        let core = first_boot(&path, &TENANTS);
        run_ok(&core, "alice", "CREATE SCHEMA s1");
        run_ok(
            &core,
            "alice",
            "CREATE TABLE s1.sdocs (embedding VECTOR(2), body TEXT)",
        );
        run_ok(
            &core,
            "alice",
            "INSERT INTO s1.sdocs (embedding, body) VALUES ('[1.0, 0.0]', 's1') USING OPERATION_ID 'sweep-schema-1'",
        );
        run_ok(
            &core,
            "alice",
            "CREATE MATERIALIZED VIEW s1.smv AS SELECT body FROM s1.sdocs",
        );
        drain(&core);
    }
    let core = reopen(&path, &TENANTS);
    let name = {
        let rt = core.storage.db().begin_read().expect("read");
        let mut after: Option<String> = None;
        let mut found = None;
        while let Some(n) = next_matview_name_after(&rt, after.as_deref()).expect("next") {
            if n.starts_with('#') {
                found = Some(n.clone());
            }
            after = Some(n);
        }
        found.expect("schema matview")
    };
    // bob の文脈の実体を fixture で作る（本来は作られない）。
    let g = lineage_of(&core.storage, &name).generation;
    put_entity_raw(&core.storage, &name, g, 1, &ctx("bob"), &[]);
    let count = |core: &EngineCore, t: &str| {
        let s = super::matview_job_tests::dump_pairs(core, "matview_generation_entities", t);
        s.len()
    };
    assert_eq!((count(&core, "alice"), count(&core, "bob")), (1, 1));
    settle(&core);
    assert_eq!((count(&core, "alice"), count(&core, "bob")), (1, 0));
    // 所有テナント（alice）の文脈を外すと、その実体が消える。
    drop(core);
    let core = reopen(&path, &["bob", "carol"]);
    settle(&core);
    assert_eq!(count(&core, "alice"), 0);
}

fn remove_def_raw(core: &EngineCore, name: &str) {
    let txn = core.storage.begin_write_txn().expect("w");
    {
        let mut t = txn.open_table(MATERIALIZED_VIEWS_TABLE).expect("defs");
        t.remove(name).expect("remove");
    }
    crate::recovery::commit_boundary::commit(txn).expect("commit");
}

fn cleanup_all(core: &EngineCore) {
    core.drain_matview_cleanup_for_test(1000);
}

/// 定義の無い名前・古い世代の実体は要求として登録され、掃除ジョブが消す。未来の世代・既に覆われた世代には書かない。
#[test]
fn orphan_generations_are_enrolled_and_reclaimed_by_the_cleanup_job() {
    let path = unique_db_path("sweep-orphan");
    let _g = CleanupGuard(path.clone());
    let core = first_boot(&path, &TENANTS);
    // mv2 を先に作る（mv2 の世代 g2 は mv の世代 g より古い）。
    run_ok(
        &core,
        "alice",
        "CREATE MATERIALIZED VIEW mv2 AS SELECT body FROM docs",
    );
    run_ok(&core, "alice", MV);
    drain(&core);
    let g = lineage_of(&core.storage, "mv").generation;
    let g2 = lineage_of(&core.storage, "mv2").generation;
    assert!(g2 < g);
    // 要求の無い古い世代（mv の世代 g2）と未来の世代（g + 5）の実体。
    put_entity_raw(&core.storage, "mv", g2, 1, &ctx("bob"), &[]);
    put_entity_raw(&core.storage, "mv", g + 5, 1, &ctx("bob"), &[]);
    // 定義の無い名前: mv2 の定義だけ消す（要求なし）。
    remove_def_raw(&core, "mv2");
    assert_eq!(request_count(&core), 0);
    assert!(!findings(&core).0 || findings(&core).1 > 0);

    core.request_matview_startup_sweep();
    assert_eq!(drain(&core), MaterializationCycle::Idle);
    // 古い世代と定義なしの世代だけが登録される（未来の世代・現行の世代には書かない）。
    assert_eq!(request_count(&core), 2);
    // 2 回要求しても重複して書かない（冪等）。
    core.request_matview_startup_sweep();
    assert_eq!(drain(&core), MaterializationCycle::Idle);
    assert_eq!(request_count(&core), 2);
    cleanup_all(&core);
    assert_eq!(request_count(&core), 0);
    let tables: Vec<String> = {
        let rt = core.storage.db().begin_read().expect("read");
        rt.list_tables()
            .expect("list")
            .map(|t| t.name().to_string())
            .filter(|n| n.starts_with("matview_rows/"))
            .collect()
    };
    for gone in [
        format!("matview_rows/mv2/{g2}"),
        format!("matview_rows/mv/{g2}"),
    ] {
        assert!(!tables.contains(&gone), "{tables:?}");
    }
    assert!(
        tables.contains(&format!("matview_rows/mv/{g}")),
        "{tables:?}"
    );
    assert!(tables.contains(&format!("matview_rows/mv/{}", g + 5)));
    // 現行の世代の実体は読める。
    assert!(select(&core, "alice").contains("a1"));
}

/// 定義の無い名前の旧レイアウトは、新しい世代を払い出して帰属を記録してから要求を書き、掃除ジョブが消す。
/// 同名で作り直した定義はその旧実体を読まない。
#[test]
fn definitionless_legacy_layout_is_attributed_enrolled_and_reclaimed() {
    let path = unique_db_path("sweep-legacy");
    let _g = CleanupGuard(path.clone());
    let core = first_boot(&path, &TENANTS);
    run_ok(&core, "alice", MV);
    drain(&core);
    let rows: Vec<Vec<crate::row_codec::Value>> =
        vec![vec![crate::row_codec::Value::Text("legacy-secret".into())]];
    revert_to_pre_keyed_layout(&core.storage, "mv", &[(&ctx("bob"), rows.as_slice())]);
    remove_def_raw(&core, "mv");
    assert_eq!(request_count(&core), 0);
    core.request_matview_startup_sweep();
    assert_eq!(drain(&core), MaterializationCycle::Idle);
    assert_eq!(request_count(&core), 1);
    // 作り直しても旧実体は読まれない。
    run_ok(&core, "alice", MV);
    assert!(!select(&core, "bob").contains("legacy-secret"));
    cleanup_all(&core);
    assert_eq!(request_count(&core), 0);
    drain(&core);
    assert!(!select(&core, "bob").contains("legacy-secret"));
    assert_eq!(findings(&core), (true, 0));
    let _ = key("bob");
    let _ = run;
}

/// 掃除の commit（外れた文脈の削除・孤児の要求の登録の両方）は、キャッシュの世代を進めない。進めると、無関係なテナントの
/// prefilter 等のキャッシュまで無効になる（非観測の契約）。
#[test]
fn sweep_commits_do_not_advance_the_cache_generation() {
    let path = unique_db_path("sweep-cache-gen");
    let _g = CleanupGuard(path.clone());
    let core = first_boot(&path, &TENANTS);
    run_ok(
        &core,
        "alice",
        "CREATE MATERIALIZED VIEW mv2 AS SELECT body FROM docs",
    );
    run_ok(&core, "alice", MV);
    drain(&core);
    let g2 = lineage_of(&core.storage, "mv2").generation;
    // 外れる文脈（carol）の実体は mv に在る。古い世代の孤児は登録の対象。
    put_entity_raw(&core.storage, "mv", g2, 1, &ctx("bob"), &[]);
    drop(core);
    let core = reopen(&path, &["alice", "bob"]);
    let before = core.storage.cache_generation().expect("cache generation");
    let storage_before = core.storage.current_generation().expect("generation");
    let c = counts(&core, "carol");
    assert!(c.0 > 0 && c.1 > 0, "{c:?}");
    settle(&core);
    assert_eq!(counts(&core, "carol"), (0, 0, 0, 0));
    assert_eq!(request_count(&core), 1, "the orphan is enrolled");
    assert_eq!(
        core.storage.cache_generation().expect("cache generation"),
        before
    );
    // 変更ログが無効ならストレージ世代も進めない（有効なら LSN 採番で進むが、キャッシュの世代には数えない）。
    assert_eq!(
        core.storage.current_generation().expect("generation"),
        storage_before
    );
}

/// 孤児の登録は 1 ページずつ進み、多数の行表があっても全部を 1 度ずつ登録する。writer を握る間の物理表の一覧の走査は
/// 登録する件数に比例する範囲（1 件あたり定数回）で、登録が不要なページ（2 周目）では 0 回（writer すら取らない）。
#[test]
fn orphan_pages_progress_and_writer_listing_work_is_bounded_by_the_page() {
    const N: u64 = 40;
    const PAGE: usize = 7;
    let path = unique_db_path("sweep-orphan-pages");
    let _g = CleanupGuard(path.clone());
    let core = first_boot(&path, &TENANTS);
    run_ok(&core, "alice", MV);
    drain(&core);
    // 定義の無い名前の実体を N 件（名前ごとに 1 件の世代つき行表）。定義を作って実体を書いてから定義だけ消す。
    for i in 0..N {
        let name = format!("orph{i:03}");
        run_ok(
            &core,
            "alice",
            &format!("CREATE MATERIALIZED VIEW {name} AS SELECT body FROM docs"),
        );
        put_entity_raw(&core.storage, &name, 1000 + i, 1, &ctx("bob"), &[]);
        remove_def_raw(&core, &name);
    }
    let run_pass = |core: &EngineCore| -> (usize, Vec<usize>) {
        let mut phase = SweepPhase::Orphans(Default::default());
        let mut steps = Vec::new();
        loop {
            let before = crate::storage::table_listing::write_txn_list_tables_count();
            let step = core
                .startup_sweep_step(&phase, 1024, PAGE)
                .unwrap_or_else(|_| panic!("step failed"));
            steps.push(crate::storage::table_listing::write_txn_list_tables_count() - before);
            match step {
                SweepStep::Next(next) => phase = next,
                SweepStep::Done => break,
            }
        }
        (request_count(core), steps)
    };
    // 行表の数が上限（snapshot_cap）を超えると、ページごとの引き直しへ退避しても同じ候補を拾う（メモリの上限を守る側）。
    let rows_candidates = |cap: usize| -> (usize, usize) {
        let read = core.storage.db().begin_read().expect("read");
        let listings_before = rows_listings_for_test();
        let mut cursor = OrphanCursor::default();
        let mut total = 0;
        loop {
            let plan = plan_orphan_page(&read, &cursor, PAGE, cap).expect("plan");
            total += plan.len();
            match plan.next {
                Some(next @ OrphanCursor::RowsTables(_)) => cursor = next,
                _ => break,
            }
        }
        (total, rows_listings_for_test() - listings_before)
    };
    let (paged_total, paged_listings) = rows_candidates(10);
    let (snap_total, snap_listings) = rows_candidates(usize::MAX);
    assert_eq!(paged_total as u64, 2 * N);
    assert_eq!(snap_total, paged_total);
    assert_eq!(snap_listings, 1);
    assert!(paged_listings > 1, "{paged_listings}");
    let listings_before = rows_listings_for_test();
    let (enrolled, steps) = run_pass(&core);
    // 1 回の実行（全ページ）で、行表の一覧を引くのは 1 度だけ（総列挙量は O(N)）。
    assert_eq!(rows_listings_for_test() - listings_before, 1);
    // 名前ごとに 2 件（CREATE が作った世代の実体と、書き足した世代の実体）。
    assert_eq!(enrolled as u64, 2 * N);
    // 1 件あたりの write txn の物理表の一覧は定数回（4 回以下）で、ページの全件走査は足されない。1 ページの上限は PAGE 件。
    assert!(steps.iter().all(|&n| n <= 4 * PAGE), "{steps:?}");
    assert!(steps.len() as u64 >= 2 * N / PAGE as u64, "{steps:?}");
    // 2 周目は登録するものが無く、writer を取らない（write txn の物理表の一覧は 0 回）。
    let (again, steps) = run_pass(&core);
    assert_eq!(again as u64, 2 * N, "idempotent");
    assert!(steps.iter().all(|&n| n == 0), "{steps:?}");
    // 現行の定義の実体は残り、孤児は掃除ジョブが全部消す。
    cleanup_all(&core);
    assert_eq!(request_count(&core), 0);
    assert!(select(&core, "alice").contains("a1"));
}
