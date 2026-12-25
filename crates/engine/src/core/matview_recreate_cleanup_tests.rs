//! 同名の再作成と掃除の未完了の間に、古い世代を読まず削除済みの世代へ書かないことを、alice・bob・carol の
//! 3 テナントで固定するクレート内テスト（TABLE-42。Issue #3952。設計記録:
//! `docs/design/matview-materialization-boundary.md` の 3.4・5.1・5.2 節）。
//!
//! クレート内に置く理由: 再試行待ちのジョブ（失敗注入）・古い世代のジョブだけの単独実行・掃除の途中停止
//! （1 txn の上限の差し替え）は `#[cfg(test)]` の入口でしか決定的に作れない。停止は「サイクルを呼ばないこと」で
//! 表し、待ちは 0 にして時計に依存しない。
//!
//! 固定すること:
//! - 起動済み・再試行待ちの古い世代のジョブは、作り直しの後に何も書かずに捨てられ、新しい世代を上書きしない
//! - 古いジョブが掃除の前に走っても後に走っても、削除済みの世代の実体を書き戻さない
//! - 掃除を途中で止めて開き直しても、次の契機で収束する
//! - 連鎖削除（`DROP TABLE ... CASCADE`）でも同じ性質が成り立つ

use super::matview_executor::{MaterializationCycle, MaterializationJobLimits, TestInjection};
use super::matview_job::{JobDiscard, JobFailure, MaterializationJobOutcome as Outcome};
use super::matview_job_tests::{
    ctx, job, key, mark_exists, new_core, run, run_ok, select, stamp_at, MV, TENANTS,
};
use super::{EngineCore, MatviewCleanupCycle};
use crate::catalog::materialized::cleanup_requests::list_cleanup_requests_page_in;
use crate::catalog::materialized::lineage::MatviewLineage;
use crate::catalog::materialized::test_support::lineage_of;
use crate::storage::{IntegrityOptions, Storage};
use crate::test_util::temp_db::CleanupGuard;
use redb::{ReadableDatabase as _, ReadableTable as _, TableDefinition, TableHandle as _};
use std::time::Duration;

type Dump = Vec<(Vec<u8>, Vec<u8>)>;

/// 待ちなしの再試行上限（バックオフ 0）。
fn limits(max_retries: u32) -> MaterializationJobLimits {
    MaterializationJobLimits::new(
        usize::MAX,
        Duration::from_secs(60),
        max_retries,
        Duration::ZERO,
    )
    .expect("limits")
}

fn new_limited(label: &str) -> (EngineCore, CleanupGuard) {
    let (core, g) = new_core(label);
    (core.with_materialization_job_limits(limits(3)), g)
}

fn drain_jobs(core: &EngineCore) {
    assert_eq!(
        core.drain_materialization_jobs_for_test(10_000),
        MaterializationCycle::Idle
    );
}

fn request_count(core: &EngineCore) -> usize {
    let rt = core.storage.db().begin_read().expect("read");
    list_cleanup_requests_page_in(&rt, None, 256)
        .expect("list")
        .entries
        .len()
}

fn rows_table_names(core: &EngineCore) -> Vec<String> {
    let rt = core.storage.db().begin_read().expect("read");
    let mut v: Vec<String> = rt
        .list_tables()
        .expect("list")
        .map(|t| t.name().to_string())
        .filter(|n| n.starts_with("matview_rows/"))
        .collect();
    v.sort();
    v
}

/// 全テナントの実体メタと全ての行表の中身を、バイト列のまま集める。
fn physical_snapshot(core: &EngineCore) -> (Dump, Vec<(String, Dump)>) {
    let rt = core.storage.db().begin_read().expect("read");
    let meta_def: TableDefinition<(&str, &[u8]), &[u8]> =
        TableDefinition::new("matview_generation_entities");
    let mut meta = Vec::new();
    if let Ok(t) = rt.open_table(meta_def) {
        for e in t.iter().expect("iter") {
            let (k, v) = e.expect("entry");
            let (name, ctx_part) = k.value();
            let mut kb = name.as_bytes().to_vec();
            kb.extend_from_slice(ctx_part);
            meta.push((kb, v.value().to_vec()));
        }
    }
    let mut rows = Vec::new();
    for name in rows_table_names(core) {
        let def: TableDefinition<(&[u8], u64), &[u8]> = TableDefinition::new(&name);
        let mut dump = Vec::new();
        if let Ok(t) = rt.open_table(def) {
            for e in t.iter().expect("iter") {
                let (k, v) = e.expect("entry");
                let (c, i) = k.value();
                let mut kb = c.to_vec();
                kb.extend_from_slice(&i.to_be_bytes());
                dump.push((kb, v.value().to_vec()));
            }
        }
        rows.push((name, dump));
    }
    (meta, rows)
}

/// 整合検査が一貫していて、matview・孤児に関する報告が 0 件か。
fn matview_findings(core: &EngineCore) -> (bool, usize) {
    let report = core
        .storage
        .verify_integrity(&IntegrityOptions::default())
        .expect("verify");
    let n = report
        .findings
        .iter()
        .filter(|f| f.kind.code().starts_with("matview") || f.kind.code().starts_with("orphan"))
        .count();
    (report.is_consistent(), n)
}

/// 全テナントが自分の行の本文を `<tenant>-new` へ変える（古い世代の行が漏れれば見分けられるようにする）。
fn change_every_tenants_row(core: &EngineCore) {
    for (t, id) in [("alice", 1), ("bob", 2), ("carol", 3)] {
        run_ok(
            core,
            t,
            &format!("UPDATE docs SET body = '{t}-new' WHERE id = {id}"),
        );
    }
}

/// 世代 1 を作る: alice が作成 → 流しきり（bob・carol の実体）→ alice が REFRESH（版 2 の待ちの印。ジョブは流さない）。
fn build_old_generation_with_pending_marks(core: &EngineCore) -> MatviewLineage {
    run_ok(core, "alice", MV);
    drain_jobs(core);
    run_ok(core, "alice", "REFRESH MATERIALIZED VIEW mv");
    let old = lineage_of(&core.storage, "mv");
    for t in ["bob", "carol"] {
        assert!(mark_exists(core, "mv", old.generation, t), "{t}");
    }
    old
}

/// DROP → 全テナントの行を変更 → 同名で作り直す（新しい世代）。掃除もジョブも回さない。
fn recreate_with_changed_rows(core: &EngineCore) -> MatviewLineage {
    run_ok(core, "alice", "DROP MATERIALIZED VIEW mv");
    change_every_tenants_row(core);
    run_ok(core, "alice", MV);
    lineage_of(&core.storage, "mv")
}

/// 各テナントが自分の新しい行だけを読む（古い行・他テナントの行は出ない）。
fn assert_new_generation_only(core: &EngineCore) {
    for t in TENANTS {
        let out = select(core, t);
        assert!(out.starts_with("ok"), "{t}: {out}");
        assert!(out.contains(&format!("{t}-new")), "{t}: {out}");
        for stale in ["a1", "b1", "c1"] {
            assert!(!out.contains(stale), "{t}: {out}");
        }
        for other in TENANTS.iter().filter(|o| **o != t) {
            assert!(!out.contains(other), "{t}: {out}");
        }
    }
}

/// 起動済み（未実行）と再試行待ちの古い世代のジョブが、DROP と作り直しの後に何も書かずに捨てられ、
/// 新しい世代の実体を上書きしない。
#[test]
fn stale_started_and_retry_waiting_jobs_are_discarded_after_recreate() {
    let (core, _g) = new_limited("recreate-stale-jobs");
    // bob の文脈だけ失敗させ、再試行待ちを作る。
    core.set_materialization_injection_for_test(|k| {
        (*k == key("bob")).then_some(TestInjection::Fail(JobFailure::Storage))
    });
    run_ok(&core, "alice", MV);
    let old = lineage_of(&core.storage, "mv");
    // 展開が済んで bob・carol のジョブが積まれ、bob が 1 回失敗するまで 1 サイクルずつ進める。
    let mut guard = 0;
    while core.materialization_queue_lens_for_test().0 > 0 {
        core.run_materialization_cycle(Duration::ZERO);
        guard += 1;
        assert!(guard < 50, "batch must be expanded");
    }
    assert_eq!(core.materialization_queue_lens_for_test(), (0, 2, 0));
    core.run_materialization_cycle(Duration::ZERO);
    assert_eq!(core.materialization_queue_lens_for_test().2, 0);
    for t in ["bob", "carol"] {
        assert!(mark_exists(&core, "mv", old.generation, t), "{t}");
    }
    let new = recreate_with_changed_rows(&core);
    assert_ne!(new.generation, old.generation);
    core.set_materialization_injection_for_test(|_| None);
    // 古い世代のジョブだけを単独で走らせる。書かずに捨てられ、新しい世代の印・実体は不変。
    let before = physical_snapshot(&core);
    for t in ["bob", "carol"] {
        assert_eq!(
            core.run_materialization_job(&job("mv", old, t)),
            Ok(Outcome::Discarded(JobDiscard::GenerationMismatch)),
            "{t}"
        );
        assert!(mark_exists(&core, "mv", new.generation, t), "{t}");
        let out = select(&core, t);
        // intentional: docs/design/matview-materialization-boundary.md
        assert!(out.starts_with("err 55000"), "{t}: {out}");
        assert!(!out.contains("-old") && !out.contains("-new"), "{t}: {out}");
    }
    assert_eq!(physical_snapshot(&core), before);
    // 積まれていた古いジョブも含めて流しきる。新しい世代だけが読める。
    drain_jobs(&core);
    assert_new_generation_only(&core);
    for t in TENANTS {
        assert!(!mark_exists(&core, "mv", new.generation, t), "{t}");
        assert!(!mark_exists(&core, "mv", old.generation, t), "{t}");
    }
}

/// 古い世代のジョブが、新しい世代の実体化の後・掃除の前に走っても、何も上書きしない。
#[test]
fn stale_job_after_new_generation_materialized_does_not_overwrite() {
    let (core, _g) = new_limited("recreate-stale-before-cleanup");
    let old = build_old_generation_with_pending_marks(&core);
    recreate_with_changed_rows(&core);
    drain_jobs(&core);
    assert_new_generation_only(&core);
    assert_eq!(request_count(&core), 1);
    let before = physical_snapshot(&core);
    for t in ["bob", "carol"] {
        assert_eq!(
            core.run_materialization_job(&job("mv", old, t)),
            Ok(Outcome::Discarded(JobDiscard::GenerationMismatch)),
            "{t}"
        );
    }
    core.enqueue_materialization("mv", old);
    drain_jobs(&core);
    assert_eq!(physical_snapshot(&core), before);
    assert_new_generation_only(&core);
    core.drain_matview_cleanup_for_test(100);
    assert_eq!(request_count(&core), 0);
    assert_eq!(matview_findings(&core), (true, 0));
    assert_new_generation_only(&core);
}

/// 古い世代のジョブが掃除の完了の後に走っても、削除済みの世代の実体・行表を書き戻さない。
#[test]
fn stale_job_after_cleanup_completed_writes_nothing() {
    let (core, _g) = new_limited("recreate-stale-after-cleanup");
    let old = build_old_generation_with_pending_marks(&core);
    let new = recreate_with_changed_rows(&core);
    drain_jobs(&core);
    core.drain_matview_cleanup_for_test(100);
    assert_eq!(request_count(&core), 0);
    let live_table = format!("matview_rows/mv/{}", new.generation);
    assert_eq!(rows_table_names(&core), vec![live_table.clone()]);
    let before = physical_snapshot(&core);
    for t in ["bob", "carol"] {
        assert_eq!(
            core.run_materialization_job(&job("mv", old, t)),
            Ok(Outcome::Discarded(JobDiscard::GenerationMismatch)),
            "{t}"
        );
    }
    core.enqueue_materialization("mv", old);
    drain_jobs(&core);
    assert_eq!(physical_snapshot(&core), before);
    assert_eq!(rows_table_names(&core), vec![live_table]);
    assert_eq!(matview_findings(&core), (true, 0));
    assert_new_generation_only(&core);
}

/// 掃除を途中で止めて開き直しても、起動時の再開と掃除で収束する。読み取りは途中でも変わらない。
#[test]
fn cleanup_stopped_midway_converges_after_reopen() {
    let (core, g) = new_limited("recreate-cleanup-reopen");
    run_ok(&core, "alice", MV);
    drain_jobs(&core);
    let old = lineage_of(&core.storage, "mv");
    // 旧世代に待ちの印を残す（開き直しでメモリのキューは失われる）。
    for t in ["bob", "carol"] {
        stamp_at(&core, "mv", old, t);
    }
    let new = recreate_with_changed_rows(&core);
    drain_jobs(&core);
    let reads: Vec<String> = TENANTS.iter().map(|t| select(&core, t)).collect();
    core.set_matview_cleanup_limit_for_test(1);
    for _ in 0..2 {
        assert_eq!(
            core.run_matview_cleanup_cycle(),
            MatviewCleanupCycle::Worked
        );
        assert_eq!(request_count(&core), 1);
        assert!(matview_findings(&core).0);
        let now: Vec<String> = TENANTS.iter().map(|t| select(&core, t)).collect();
        assert_eq!(now, reads);
    }
    drop(core);
    let storage = Storage::open(&g.0).expect("reopen");
    let core = EngineCore::from_storage(storage, Box::new(crate::kernel::CpuScalarProvider))
        .with_materialization_contexts(TENANTS.iter().map(|t| ctx(t)).collect())
        .with_materialization_job_limits(limits(3));
    core.set_matview_cleanup_limit_for_test(2);
    core.request_matview_startup_sweep();
    core.request_materialization_resume();
    drain_jobs(&core);
    core.drain_matview_cleanup_for_test(100);
    assert_eq!(request_count(&core), 0);
    for t in TENANTS {
        assert!(!mark_exists(&core, "mv", old.generation, t), "{t}");
    }
    assert_eq!(
        rows_table_names(&core),
        vec![format!("matview_rows/mv/{}", new.generation)]
    );
    assert_eq!(matview_findings(&core), (true, 0));
    assert_new_generation_only(&core);
}

/// 連鎖削除（autocommit の `DROP TABLE ... CASCADE`）で消えた matview も、作り直しの後に古い世代の
/// ジョブが新しい世代を上書きせず、掃除の後に整合する。
#[test]
fn cascade_drop_table_then_stale_job_does_not_overwrite() {
    let (core, _g) = new_limited("recreate-cascade-table");
    let old = build_old_generation_with_pending_marks(&core);
    run_ok(&core, "alice", "DROP TABLE docs CASCADE");
    assert!(run(&core, "bob", "SELECT body FROM mv").starts_with("err 42P01"));
    core.storage
        .create_table(&crate::catalog::TableSchema::new(
            "docs",
            vec![
                crate::catalog::ColumnDef::new(
                    "embedding",
                    crate::catalog::ColumnType::Vector(2),
                    false,
                ),
                crate::catalog::ColumnDef::new("body", crate::catalog::ColumnType::Text, false),
            ],
        ))
        .expect("recreate table");
    for (t, id) in [("alice", 1u64), ("bob", 2), ("carol", 3)] {
        crate::tenant::insert_typed_row(
            &core.storage,
            "docs",
            &ctx(t),
            id,
            crate::storage::Visibility::Private,
            &[
                crate::row_codec::Value::Vector(vec![id as f32, 0.0]),
                crate::row_codec::Value::Text(format!("{t}-new")),
            ],
            &crate::recovery::required_op_id::OperationId::parse(&format!("re-{id}"))
                .expect("operation id"),
        )
        .expect("insert");
    }
    run_ok(&core, "alice", MV);
    let new = lineage_of(&core.storage, "mv");
    assert_ne!(new.generation, old.generation);
    for t in ["bob", "carol"] {
        assert_eq!(
            core.run_materialization_job(&job("mv", old, t)),
            Ok(Outcome::Discarded(JobDiscard::GenerationMismatch)),
            "{t}"
        );
    }
    drain_jobs(&core);
    assert_new_generation_only(&core);
    core.drain_matview_cleanup_for_test(100);
    assert_eq!(request_count(&core), 0);
    assert_eq!(matview_findings(&core), (true, 0));
    assert_new_generation_only(&core);
}

/// 同じ Tx で DROP した matview の名前を表が取り直しても、DROP が積んだ掃除要求は新しい表の行を消さない
/// （SQL-80、Issue #4335）。
#[test]
fn cleanup_after_in_txn_retake_keeps_the_new_table_rows() {
    // Tx の DROP MATERIALIZED VIEW は全対象文脈の包含を求めるため、注入なし（実行者の文脈だけ）にする。
    let (core, _g) = super::matview_job_tests::new_core_with("retake-in-txn", None);
    run_ok(&core, "alice", MV);
    drain_jobs(&core);
    let mut session = crate::sql::mode::SessionState::default();
    assert!(session.bind_resolution_tenant("alice"));
    session.allow_ddl();
    let mut txn = core.new_session_transaction();
    for sql in [
        "BEGIN",
        "DROP MATERIALIZED VIEW mv",
        "CREATE TABLE mv (id INTEGER PRIMARY KEY, body TEXT)",
        "INSERT INTO mv (id, body) VALUES (1, 'kept')",
        "COMMIT",
    ] {
        core.execute_sql_in_txn(&ctx("alice"), &mut session, &mut txn, sql)
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    let before = run(&core, "alice", "SELECT body FROM mv");
    assert!(before.contains("kept"), "{before}");
    assert_eq!(request_count(&core), 1);
    drain_jobs(&core);
    core.drain_matview_cleanup_for_test(100);
    assert_eq!(request_count(&core), 0);
    assert!(rows_table_names(&core).is_empty());
    assert_eq!(run(&core, "alice", "SELECT body FROM mv"), before);
    assert_eq!(matview_findings(&core), (true, 0));
}
