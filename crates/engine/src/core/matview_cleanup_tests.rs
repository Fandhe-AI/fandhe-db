//! 掃除ジョブが旧世代の実体・印を分割 commit で消すことを、SQL の production 経路と alice・bob・carol の
//! 3 テナントで検証するクレート内テスト（TABLE-42。Issue #3949。設計記録:
//! `docs/design/matview-materialization-boundary.md` の 5・5.2 節）。
//!
//! 固定すること:
//! - 名前・世代だけの要求から、3 テナントすべての旧世代の実体・印が回収され、現行の世代の実体は従来どおり読める
//! - 上限を小さくした分割 commit の途中でも読み取りの結果が変わらず、再起動の後も続きから収束する
//! - 故障注入（commit の直前の失敗）の後も何も確定せず、次のサイクルで収束する
//! - 現行の世代を指す要求は何も消さず、要求も残る（整合検査が報告する）
//! - 注入集合が無い構成でも動き、読み取りレプリカでは動かない。writer を譲る（`Busy`）。ログに識別子を含めない
//! - 変更ログを有効にした DB でも、掃除の commit が捕捉の型の組のまま乗る

use super::{EngineCore, MatviewCleanupCycle};
use crate::catalog::materialized::cleanup_requests::{
    insert_raw_request_for_test, list_cleanup_requests_page_in,
};
use crate::catalog::materialized::materialization_marks::{
    marks_of_generation_present_in, stamp_pending_mark_in_txn,
};
use crate::catalog::materialized::test_support::lineage_of;
use crate::catalog::materialized::ContextKey;
use crate::catalog::{ColumnDef, ColumnType, TableSchema};
use crate::datetime::SessionTimeZone;
use crate::kernel::CpuScalarProvider;
use crate::policy::PolicyContext;
use crate::recovery::required_op_id::OperationId;
use crate::row_codec::Value;
use crate::sql::mode::SessionState;
use crate::storage::{FindingKind, IntegrityOptions, Storage, Visibility};
use crate::test_util::temp_db::{unique_db_path, CleanupGuard};
use redb::{ReadableDatabase as _, TableHandle as _};

const MV: &str = "CREATE MATERIALIZED VIEW mv AS SELECT body FROM docs";
const TENANTS: [&str; 3] = ["alice", "bob", "carol"];

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn seed(storage: &Storage, tenant: &str, id: u64, body: &str) {
    crate::tenant::insert_typed_row(
        storage,
        "docs",
        &ctx(tenant),
        id,
        Visibility::Private,
        &[
            Value::Vector(vec![id as f32, 0.0]),
            Value::Text("ja".to_string()),
            Value::Text(body.to_string()),
        ],
        &OperationId::parse(&format!("seed-{id}")).expect("operation id"),
    )
    .expect("seed row");
}

fn prepare(storage: &Storage, holders: &[&str]) {
    storage
        .create_table(&TableSchema::new(
            "docs",
            vec![
                ColumnDef::new("embedding", ColumnType::Vector(2), false),
                ColumnDef::new("lang", ColumnType::Text, false),
                ColumnDef::new("body", ColumnType::Text, false),
            ],
        ))
        .expect("create table");
    for (i, t) in holders.iter().enumerate() {
        seed(storage, t, i as u64 + 1, &format!("{t}-old"));
    }
}

fn build(storage: Storage, injected: Option<&[&str]>) -> EngineCore {
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    match injected {
        Some(h) => core.with_materialization_contexts(h.iter().map(|t| ctx(t)).collect()),
        None => core,
    }
}

fn new_core(label: &str, holders: &[&str]) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(label);
    let storage = Storage::open(&path).expect("open storage");
    prepare(&storage, holders);
    (build(storage, Some(holders)), CleanupGuard(path))
}

fn run(core: &EngineCore, tenant: &str, sql: &str) -> String {
    let mut session = SessionState::default();
    session.allow_ddl();
    match core.execute_sql_in_session(&ctx(tenant), &mut session, sql) {
        Ok(o) => format!("ok {o:?}"),
        Err(e) => format!("err {} {e}", e.wire_code()),
    }
}

fn run_ok(core: &EngineCore, tenant: &str, sql: &str) {
    let out = run(core, tenant, sql);
    assert!(out.starts_with("ok"), "{sql}: {out}");
}

fn read_all(core: &EngineCore) -> [String; 3] {
    TENANTS.map(|t| run(core, t, "SELECT body FROM mv"))
}

fn request_count(core: &EngineCore) -> usize {
    let rt = core.storage.db().begin_read().expect("read");
    list_cleanup_requests_page_in(&rt, None, 256)
        .expect("list")
        .entries
        .len()
}

fn rows_tables(core: &EngineCore) -> Vec<String> {
    let rt = core.storage.db().begin_read().expect("read");
    rt.list_tables()
        .expect("list")
        .map(|t| t.name().to_string())
        .filter(|n| n.starts_with("matview_rows/"))
        .collect()
}

/// 掃除に関わる整合検査の報告（矛盾・掃除待ち・孤児）の件数。0 なら実体・印・要求が残っていない。
fn matview_findings(core: &EngineCore) -> (bool, usize) {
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

/// 3 文脈の旧世代を作る: alice が作成 → bob・carol の印を立てる → alice が DROP → 同名を作り直す（新しい世代）。
/// 戻り値は旧世代。
fn retire_old_generation(core: &EngineCore) -> u64 {
    run_ok(core, "alice", MV);
    // 他文脈の実体は commit 後のジョブが書く（Issue #3944）ので、流しきってから旧世代の印を立てる。
    core.drain_materialization_jobs_for_test(10_000);
    let old = lineage_of(&core.storage, "mv");
    let tz = SessionTimeZone::parse_setting("Asia/Tokyo").expect("tz");
    for t in ["bob", "carol"] {
        let txn = core.storage.begin_write_txn().expect("txn");
        stamp_pending_mark_in_txn(&txn, "mv", old, &ContextKey::from_context(&ctx(t)), &tz)
            .expect("mark");
        crate::recovery::commit_boundary::commit(txn).expect("commit");
    }
    run_ok(core, "alice", "DROP MATERIALIZED VIEW mv");
    run_ok(
        core,
        "alice",
        "UPDATE docs SET body = 'alice-new' WHERE id = 1",
    );
    run_ok(core, "alice", MV);
    core.drain_materialization_jobs_for_test(10_000);
    assert_ne!(lineage_of(&core.storage, "mv").generation, old.generation);
    old.generation
}

fn marks_present(core: &EngineCore, generation: u64) -> bool {
    let rt = core.storage.db().begin_read().expect("read");
    marks_of_generation_present_in(&rt, "mv", generation).expect("present")
}

fn assert_new_generation_readable(core: &EngineCore) {
    let [a, b, c] = read_all(core);
    assert!(a.contains("alice-new") && !a.contains("alice-old"), "{a}");
    assert!(b.contains("bob-old") && !b.contains("alice"), "{b}");
    assert!(c.contains("carol-old") && !c.contains("alice"), "{c}");
}

#[test]
fn nothing_is_removed_until_the_cycle_is_driven() {
    let (core, _g) = new_core("cleanup-idle", &TENANTS);
    let old = retire_old_generation(&core);
    assert_eq!(request_count(&core), 1);
    assert_eq!(rows_tables(&core).len(), 2);
    assert!(marks_present(&core, old));
}

#[test]
fn old_generation_entities_and_marks_of_all_three_tenants_are_reclaimed() {
    let (core, _g) = new_core("cleanup-three", &TENANTS);
    let old = retire_old_generation(&core);
    let before = read_all(&core);
    assert!(matview_findings(&core).0);
    let storage_gen_before = core.storage.current_generation().expect("generation");
    core.drain_matview_cleanup_for_test(100);
    // 掃除の commit はストレージ世代を進めない（全テナントのキャッシュを無効化しない非観測の契約）。
    assert_eq!(
        core.storage.current_generation().expect("generation"),
        storage_gen_before
    );
    assert_eq!(request_count(&core), 0);
    assert!(!marks_present(&core, old));
    let new_gen = lineage_of(&core.storage, "mv").generation;
    assert_eq!(
        rows_tables(&core),
        vec![format!("matview_rows/mv/{new_gen}")]
    );
    assert_eq!(matview_findings(&core), (true, 0));
    assert_eq!(read_all(&core), before);
    assert_new_generation_readable(&core);
    // 1 巡が終わると以後は何もしない。
    assert_eq!(core.run_matview_cleanup_cycle(), MatviewCleanupCycle::Idle);
}

#[test]
fn small_budget_splits_commits_without_changing_reads_and_resumes_after_restart() {
    let (core, g) = new_core("cleanup-resume", &TENANTS);
    let old = retire_old_generation(&core);
    let before = read_all(&core);
    core.set_matview_cleanup_limit_for_test(1);
    for _ in 0..3 {
        assert_eq!(
            core.run_matview_cleanup_cycle(),
            MatviewCleanupCycle::Worked
        );
        // 途中でも要求は残り、整合検査は保たれ、読み取りの結果は変わらない。
        assert_eq!(request_count(&core), 1);
        assert!(matview_findings(&core).0);
        assert_eq!(read_all(&core), before);
    }
    // 再起動の模擬: Storage を閉じて開き直し、続きから収束する。
    drop(core);
    let storage = Storage::open(&g.0).expect("reopen");
    let core = build(storage, Some(&TENANTS));
    core.set_matview_cleanup_limit_for_test(2);
    assert_eq!(request_count(&core), 1);
    core.drain_matview_cleanup_for_test(100);
    assert_eq!(request_count(&core), 0);
    assert!(!marks_present(&core, old));
    assert_eq!(rows_tables(&core).len(), 1);
    assert_eq!(matview_findings(&core), (true, 0));
    assert_new_generation_readable(&core);
}

#[test]
fn a_failure_before_commit_confirms_nothing_and_the_next_cycle_converges() {
    let (core, _g) = new_core("cleanup-fault", &TENANTS);
    let old = retire_old_generation(&core);
    core.inject_matview_cleanup_faults_for_test(2);
    for _ in 0..2 {
        assert_ne!(
            core.run_matview_cleanup_cycle(),
            MatviewCleanupCycle::Worked
        );
        assert_eq!(request_count(&core), 1);
        assert_eq!(rows_tables(&core).len(), 2);
        assert!(marks_present(&core, old));
    }
    core.drain_matview_cleanup_for_test(100);
    assert_eq!(request_count(&core), 0);
    assert_eq!(matview_findings(&core), (true, 0));
    assert_new_generation_readable(&core);
}

/// 要求の書き込み部品は現行の世代を拒否するので、`insert_raw_request_for_test` でその拒否を迂回して、
/// 掃除ジョブ側の fail-closed を確かめる。
#[test]
fn a_request_for_the_live_generation_is_kept_and_nothing_is_removed() {
    let (core, _g) = new_core("cleanup-live", &TENANTS);
    run_ok(&core, "alice", MV);
    let live = lineage_of(&core.storage, "mv").generation;
    let txn = core.storage.begin_write_txn().expect("txn");
    insert_raw_request_for_test(&txn, "mv", live).expect("raw request");
    crate::recovery::commit_boundary::commit(txn).expect("commit");
    let before = read_all(&core);
    core.drain_matview_cleanup_for_test(100);
    assert_eq!(request_count(&core), 1);
    assert_eq!(rows_tables(&core).len(), 1);
    assert_eq!(read_all(&core), before);
    let report = core
        .storage
        .verify_integrity(&IntegrityOptions::default())
        .expect("verify");
    assert_eq!(
        report.total(FindingKind::MatviewCleanupRequestTargetsCurrentGeneration),
        1
    );
    let log = core.matview_cleanup_log_for_test();
    assert_eq!(
        log,
        vec!["matview cleanup skipped a request that targets a live generation"]
    );
}

#[test]
fn it_works_without_an_injected_context_set() {
    let path = unique_db_path("cleanup-no-injection");
    let storage = Storage::open(&path).expect("open storage");
    let _guard = CleanupGuard(path);
    prepare(&storage, &["alice"]);
    let core = build(storage, None);
    assert!(core.matview_cleanup_enabled());
    run_ok(&core, "alice", MV);
    run_ok(&core, "alice", "DROP MATERIALIZED VIEW mv");
    assert_eq!(request_count(&core), 1);
    core.drain_matview_cleanup_for_test(100);
    assert_eq!(request_count(&core), 0);
    assert!(rows_tables(&core).is_empty());
    assert_eq!(matview_findings(&core), (true, 0));
}

#[test]
fn a_read_replica_never_runs_the_cleanup() {
    let (core, g) = new_core("cleanup-replica", &TENANTS);
    retire_old_generation(&core);
    drop(core);
    let mut storage = Storage::open(&g.0).expect("reopen");
    storage.mark_read_replica();
    let core = build(storage, Some(&TENANTS));
    assert!(!core.matview_cleanup_enabled());
    assert_eq!(core.run_matview_cleanup_cycle(), MatviewCleanupCycle::Idle);
    assert_eq!(core.drain_matview_cleanup_for_test(10), 1);
    assert_eq!(request_count(&core), 1);
    assert_eq!(rows_tables(&core).len(), 2);
}

#[test]
fn a_held_writer_makes_the_cycle_busy_without_logging_a_failure() {
    let (core, _g) = new_core("cleanup-busy", &TENANTS);
    retire_old_generation(&core);
    let core = core.with_write_lock_wait(std::time::Duration::from_millis(50));
    let (held_tx, held_rx) = std::sync::mpsc::channel::<()>();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    std::thread::scope(|scope| {
        let core_ref = &core;
        scope.spawn(move || {
            let txn = core_ref.storage.begin_write_txn().expect("writer");
            held_tx.send(()).expect("signal");
            release_rx.recv().expect("release");
            drop(txn);
        });
        held_rx.recv().expect("held");
        assert_eq!(core.run_matview_cleanup_cycle(), MatviewCleanupCycle::Busy);
        release_tx.send(()).expect("release");
    });
    assert!(core.matview_cleanup_log_for_test().is_empty());
    assert_eq!(request_count(&core), 1);
    core.drain_matview_cleanup_for_test(100);
    assert_eq!(request_count(&core), 0);
}

#[test]
fn logs_never_contain_identifiers_or_counts() {
    let (core, _g) = new_core("cleanup-log", &TENANTS);
    run_ok(&core, "alice", MV);
    let live = lineage_of(&core.storage, "mv").generation;
    let txn = core.storage.begin_write_txn().expect("txn");
    insert_raw_request_for_test(&txn, "mv", live).expect("raw request");
    crate::recovery::commit_boundary::commit(txn).expect("commit");
    core.drain_matview_cleanup_for_test(10);
    core.inject_matview_cleanup_faults_for_test(0);
    for line in core.matview_cleanup_log_for_test() {
        assert!(line.is_ascii());
        assert!(!line.chars().any(|c| c.is_ascii_digit()), "{line}");
        for word in ["alice", "bob", "carol", "mv", "docs"] {
            assert!(!line.contains(word), "{line}");
        }
    }
}

/// 変更ログを有効にした DB でも、掃除の書き込み（`open_table_logged`・`delete_table_logged`）が捕捉の型の組のまま
/// commit でき、要求・実体・印が収束する。
#[test]
fn it_converges_on_a_database_with_the_change_log_enabled() {
    let path = unique_db_path("cleanup-change-log");
    let _guard = CleanupGuard(path.clone());
    let mut storage = Storage::open(&path).expect("open storage");
    storage.enable_change_log().expect("enable change log");
    prepare(&storage, &TENANTS);
    let core = build(storage, Some(&TENANTS));
    let old = retire_old_generation(&core);
    let lsn_before = core.storage.current_generation().expect("generation");
    let cache_before = core.storage.cache_generation().expect("cache generation");
    core.set_matview_cleanup_limit_for_test(2);
    core.drain_matview_cleanup_for_test(100);
    assert_eq!(request_count(&core), 0);
    assert!(!marks_present(&core, old));
    assert_eq!(matview_findings(&core), (true, 0));
    assert_new_generation_readable(&core);
    // 削除は変更ログの LSN（= ストレージ世代）を採番して記録されるが、キャッシュの有効性を判断する世代は
    // 進めない（無関係なテナントの prefilter 等を失効させない非観測の契約）。
    assert!(core.storage.current_generation().expect("generation") > lsn_before);
    assert_eq!(
        core.storage.cache_generation().expect("cache generation"),
        cache_before
    );
    // 以後の通常の書き込みはキャッシュの世代を進める（掃除の世代と重なって失効が漏れない）。
    run_ok(&core, "alice", "CREATE TABLE after_cleanup (id INT)");
    assert!(core.storage.cache_generation().expect("cache generation") > cache_before);
}
