//! `WITH NO DATA`（`CREATE`・`REFRESH`）の後に、待ちの失効と旧実体の非復活を alice・bob・carol の 3 テナントで
//! 固定するクレート内テスト（TABLE-42 のポインタ。Issue #3953。設計記録:
//! `docs/design/matview-materialization-boundary.md` の 3.6・3.8・5.2 節）。
//!
//! クレート内に置く理由: 再試行待ちのジョブ（失敗注入）・世代違いのジョブの単独実行・掃除の 1 件ずつの段階実行・
//! 読み取りスナップショットの直接読みは `#[cfg(test)]` の入口でしか決定的に作れない。停止は「サイクルを呼ばない
//! こと」で表し、待ちは 0 にして時計に依存しない。
//!
//! 固定すること:
//! - `WITH NO DATA` はジョブも印も積まない。commit の前後のスナップショットで全文脈が同時に旧実体から `55000` へ変わる
//! - `WITH NO DATA` より前の待ち（起動済み・再試行待ち・単独実行）は書かずに捨てられる。先に完了したジョブの実体は読まれない
//! - 後続の `WITH DATA` で旧世代の実体は復活せず、掃除が未完了でも完了後でも読み取りは同じ
//! - 実行者の文は他文脈の実体・印・行表に触れない

use super::matview_executor::{MaterializationCycle, MaterializationJobLimits, TestInjection};
use super::matview_job::{JobDiscard, JobFailure, MaterializationJobOutcome as Outcome};
use super::matview_job_tests::{
    ctx, job, key, mark_exists, new_core, run, run_ok, seed, select, MV, TENANTS,
};
use super::{EngineCore, MatviewCleanupCycle};
use crate::catalog::materialized::cleanup_requests::list_cleanup_requests_page_in;
use crate::catalog::materialized::read_materialized_view_in;
use crate::catalog::materialized::test_support::lineage_of;
use crate::storage::IntegrityOptions;
use crate::test_util::temp_db::CleanupGuard;
use redb::{ReadableDatabase as _, ReadableTable as _, TableDefinition, TableHandle as _};
use std::collections::BTreeMap;
use std::time::Duration;

const NO_DATA: &str = "REFRESH MATERIALIZED VIEW mv WITH NO DATA";
const REFRESH: &str = "REFRESH MATERIALIZED VIEW mv";
const NO_DATA_MV: &str = "CREATE MATERIALIZED VIEW mv AS SELECT body FROM docs WITH NO DATA";

type Dump = BTreeMap<Vec<u8>, Vec<u8>>;

/// 待ちなしの再試行上限（バックオフ 0）の core。
fn new_limited(label: &str) -> (EngineCore, CleanupGuard) {
    let (core, g) = new_core(label);
    let limits =
        MaterializationJobLimits::new(usize::MAX, Duration::from_secs(60), 3, Duration::ZERO)
            .expect("limits");
    (core.with_materialization_job_limits(limits), g)
}

fn drain_jobs(core: &EngineCore) {
    assert_eq!(
        core.drain_materialization_jobs_for_test(10_000),
        MaterializationCycle::Idle
    );
}

/// 各テナントの本文を `<t>-old` にして、alice の作成と他文脈のジョブまで流しきった状態。
fn prepared(label: &str) -> (EngineCore, CleanupGuard) {
    let (core, g) = new_limited(label);
    set_bodies(&core, "old");
    run_ok(&core, "alice", MV);
    drain_jobs(&core);
    (core, g)
}

/// 全テナントが自分の行（id 1・2・3）の本文を `<t>-<suffix>` へ変える。
fn set_bodies(core: &EngineCore, suffix: &str) {
    for (t, id) in [("alice", 1), ("bob", 2), ("carol", 3)] {
        run_ok(
            core,
            t,
            &format!("UPDATE docs SET body = '{t}-{suffix}' WHERE id = {id}"),
        );
    }
}

fn read_all(core: &EngineCore) -> Vec<String> {
    TENANTS.iter().map(|t| select(core, t)).collect()
}

fn assert_all_55000(outs: &[String]) {
    assert!(outs.iter().all(|o| o.starts_with("err 55000")), "{outs:?}");
    assert!(outs.iter().all(|o| o == &outs[0]), "{outs:?}");
    for secret in ["alice", "bob", "carol", "generation", "version", "-old"] {
        assert!(!outs[0].contains(secret), "{}", outs[0]);
    }
}

fn request_count(core: &EngineCore) -> usize {
    let rt = core.storage.db().begin_read().expect("read");
    list_cleanup_requests_page_in(&rt, None, 256)
        .expect("list")
        .entries
        .len()
}

fn table_dump(core: &EngineCore, table: &str) -> Dump {
    let rt = core.storage.db().begin_read().expect("read");
    let def: TableDefinition<(&str, &[u8]), &[u8]> = TableDefinition::new(table);
    let mut out = Dump::new();
    if let Ok(t) = rt.open_table(def) {
        for e in t.iter().expect("iter") {
            let (k, v) = e.expect("entry");
            let (n, c) = k.value();
            let mut kb = n.as_bytes().to_vec();
            kb.extend_from_slice(c);
            out.insert(kb, v.value().to_vec());
        }
    }
    out
}

/// 全行表の (表名, 中身)。
fn rows_dump(core: &EngineCore) -> Vec<(String, Dump)> {
    let rt = core.storage.db().begin_read().expect("read");
    let mut names: Vec<String> = rt
        .list_tables()
        .expect("list")
        .map(|t| t.name().to_string())
        .filter(|n| n.starts_with("matview_rows/"))
        .collect();
    names.sort();
    names
        .into_iter()
        .map(|name| {
            let def: TableDefinition<(&[u8], u64), &[u8]> = TableDefinition::new(&name);
            let mut dump = Dump::new();
            if let Ok(t) = rt.open_table(def) {
                for e in t.iter().expect("iter") {
                    let (k, v) = e.expect("entry");
                    let (c, i) = k.value();
                    let mut kb = c.to_vec();
                    kb.extend_from_slice(&i.to_be_bytes());
                    dump.insert(kb, v.value().to_vec());
                }
            }
            (name, dump)
        })
        .collect()
}

type EntityState = (Dump, Dump, Vec<(String, Dump)>);

/// 実体メタ・一意性の状態・全行表（印を除く）。
fn entity_state(core: &EngineCore) -> EntityState {
    (
        table_dump(core, "matview_generation_entities"),
        table_dump(core, "matview_unique_validity"),
        rows_dump(core),
    )
}

fn marks(core: &EngineCore) -> Dump {
    table_dump(core, "matview_materialization_marks")
}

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

fn no_marks_at_current_generation(core: &EngineCore) {
    let g = lineage_of(&core.storage, "mv").generation;
    for t in TENANTS {
        assert!(!mark_exists(core, "mv", g, t), "{t}");
    }
}

/// `CREATE`・`REFRESH` の `WITH NO DATA` は、ジョブも印も積まず、実行器も動かない。
// intentional: docs/design/matview-materialization-boundary.md
#[test]
fn create_and_refresh_with_no_data_enqueue_nothing() {
    let (core, _g) = new_limited("nd-exp-enqueue");
    run_ok(&core, "alice", NO_DATA_MV);
    assert_eq!(core.materialization_queue_lens_for_test(), (0, 0, 0));
    no_marks_at_current_generation(&core);
    assert_eq!(
        core.run_materialization_cycle(Duration::ZERO),
        MaterializationCycle::Idle
    );
    assert_all_55000(&read_all(&core));
    let (core, _g2) = prepared("nd-exp-enqueue-refresh");
    set_bodies(&core, "new");
    run_ok(&core, "alice", NO_DATA);
    assert_eq!(core.materialization_queue_lens_for_test(), (0, 0, 0));
    no_marks_at_current_generation(&core);
    assert_eq!(
        core.run_materialization_cycle(Duration::ZERO),
        MaterializationCycle::Idle
    );
    assert_all_55000(&read_all(&core));
}

/// `REFRESH ... WITH NO DATA` の commit の前後のスナップショットで、全文脈が同時に旧実体から `55000` へ変わる。
/// 実体・印・一意性の状態・行表は文の前後でバイト一致する。
// intentional: docs/design/matview-materialization-boundary.md
#[test]
fn with_no_data_switches_every_context_in_one_snapshot() {
    let (core, _g) = prepared("nd-exp-snapshot");
    let state = entity_state(&core);
    let marks_before = marks(&core);
    let s0 = core.storage.db().begin_read().expect("read");
    run_ok(&core, "alice", NO_DATA);
    let s1 = core.storage.db().begin_read().expect("read");
    for t in TENANTS {
        let before = read_materialized_view_in(&s0, "mv", &ctx(t)).expect("s0");
        let after = read_materialized_view_in(&s1, "mv", &ctx(t)).expect("s1");
        assert!(before.is_some(), "{t}: old entity must be visible in s0");
        assert!(after.is_none(), "{t}: nothing visible in s1");
    }
    assert_all_55000(&read_all(&core));
    assert_eq!(entity_state(&core), state);
    assert_eq!(marks(&core), marks_before);
}

/// `WITH NO DATA` が先: 起動済み（未実行）・再試行待ちのジョブは、書かずに世代の不一致で捨てられる。
// intentional: docs/design/matview-materialization-boundary.md
#[test]
fn retry_waiting_and_queued_jobs_are_discarded_when_no_data_commits_first() {
    let (core, _g) = prepared("nd-exp-before");
    set_bodies(&core, "new");
    core.set_materialization_injection_for_test(|k| {
        (*k == key("bob")).then_some(TestInjection::Fail(JobFailure::Storage))
    });
    run_ok(&core, "alice", REFRESH);
    let marked = lineage_of(&core.storage, "mv");
    let mut guard = 0;
    while core.materialization_queue_lens_for_test().0 > 0 {
        core.run_materialization_cycle(Duration::ZERO);
        guard += 1;
        assert!(guard < 50, "batch must be expanded");
    }
    assert_eq!(core.materialization_queue_lens_for_test(), (0, 2, 0));
    // bob が 1 回失敗して再試行待ちになり、carol はキュー上に残る。
    core.run_materialization_cycle(Duration::ZERO);
    for t in ["bob", "carol"] {
        assert!(mark_exists(&core, "mv", marked.generation, t), "{t}");
    }
    run_ok(&core, "alice", NO_DATA);
    core.set_materialization_injection_for_test(|_| None);
    let state = entity_state(&core);
    // 単独実行でも書かずに捨てる。
    assert_eq!(
        core.run_materialization_job(&job("mv", marked, "carol")),
        Ok(Outcome::Discarded(JobDiscard::GenerationMismatch))
    );
    drain_jobs(&core);
    assert_eq!(core.materialization_queue_lens_for_test(), (0, 0, 0));
    assert_eq!(entity_state(&core), state);
    for t in ["bob", "carol"] {
        assert!(!mark_exists(&core, "mv", marked.generation, t), "{t}");
    }
    assert_all_55000(&read_all(&core));
}

/// ジョブが先: 旧世代へ書かれた実体は読まれず、後続の `WITH DATA` でも復活しない。
// intentional: docs/design/matview-materialization-boundary.md
#[test]
fn job_that_committed_before_no_data_is_never_read() {
    let (core, _g) = prepared("nd-exp-after");
    set_bodies(&core, "new");
    run_ok(&core, "alice", REFRESH);
    let marked = lineage_of(&core.storage, "mv");
    assert_eq!(
        core.run_materialization_job(&job("mv", marked, "bob")),
        Ok(Outcome::Materialized)
    );
    assert!(select(&core, "bob").contains("bob-new"));
    run_ok(&core, "alice", NO_DATA);
    assert_all_55000(&read_all(&core));
    // 旧世代の行表には bob-new が物理的に残る（読まれない）。
    let state = entity_state(&core);
    assert!(
        state
            .2
            .iter()
            .any(|(_, d)| d.values().any(|v| v.windows(7).any(|w| w == b"bob-new"))),
        "old generation keeps the job's rows"
    );
    assert_eq!(
        core.run_materialization_job(&job("mv", marked, "carol")),
        Ok(Outcome::Discarded(JobDiscard::GenerationMismatch))
    );
    assert_eq!(entity_state(&core), state);
    set_bodies(&core, "fresh");
    run_ok(&core, "alice", REFRESH);
    let [a, b, c] = [
        select(&core, "alice"),
        select(&core, "bob"),
        select(&core, "carol"),
    ];
    assert!(a.contains("alice-fresh"), "{a}");
    assert!(
        b.starts_with("err 55000") && c.starts_with("err 55000"),
        "{b} {c}"
    );
    drain_jobs(&core);
    let finished = read_all(&core);
    for (t, out) in TENANTS.iter().zip(&finished) {
        assert!(out.contains(&format!("{t}-fresh")), "{t}: {out}");
        assert!(!out.contains("-new") && !out.contains("-old"), "{t}: {out}");
    }
    core.drain_matview_cleanup_for_test(10_000);
    assert_eq!(read_all(&core), finished);
    assert_eq!(request_count(&core), 0);
}

/// 旧世代の印と同じ版番号が新しい世代にあっても、旧世代のジョブは新しい世代へ何も書かない。
#[test]
fn old_generation_job_with_the_same_version_number_does_not_touch_the_new_generation() {
    let (core, _g) = prepared("nd-exp-same-version");
    set_bodies(&core, "new");
    run_ok(&core, "alice", REFRESH);
    let old = lineage_of(&core.storage, "mv");
    run_ok(&core, "alice", NO_DATA);
    set_bodies(&core, "fresh");
    run_ok(&core, "alice", REFRESH);
    let new = lineage_of(&core.storage, "mv");
    assert_ne!(new.generation, old.generation);
    for t in ["bob", "carol"] {
        assert!(mark_exists(&core, "mv", new.generation, t), "{t}");
    }
    let state = entity_state(&core);
    for t in ["bob", "carol"] {
        assert_eq!(
            core.run_materialization_job(&job("mv", old, t)),
            Ok(Outcome::Discarded(JobDiscard::GenerationMismatch)),
            "{t}"
        );
        assert!(mark_exists(&core, "mv", new.generation, t), "{t}");
    }
    assert_eq!(entity_state(&core), state);
    drain_jobs(&core);
    for (t, out) in TENANTS.iter().zip(read_all(&core)) {
        assert!(out.contains(&format!("{t}-fresh")), "{t}: {out}");
        assert!(!out.contains("-new") && !out.contains("-old"), "{t}: {out}");
    }
}

/// 掃除を 1 件ずつ進めた各段階で、読み取りの結果は変わらない（途中で `WITH DATA` を挟んでも）。
// intentional: docs/design/matview-materialization-boundary.md
#[test]
fn reads_are_identical_at_every_cleanup_step() {
    let (core, _g) = prepared("nd-exp-steps");
    run_ok(&core, "alice", NO_DATA);
    let reads = read_all(&core);
    assert_all_55000(&reads);
    core.set_matview_cleanup_limit_for_test(1);
    assert_eq!(
        core.run_matview_cleanup_cycle(),
        MatviewCleanupCycle::Worked
    );
    assert_eq!(read_all(&core), reads);
    // 掃除の途中で WITH DATA と流しきりを挟む。以後は各段階で同じ結果になる。
    set_bodies(&core, "fresh");
    run_ok(&core, "alice", REFRESH);
    drain_jobs(&core);
    let finished = read_all(&core);
    for (t, out) in TENANTS.iter().zip(&finished) {
        assert!(out.contains(&format!("{t}-fresh")), "{t}: {out}");
    }
    let mut guard = 0;
    while let MatviewCleanupCycle::Worked | MatviewCleanupCycle::Skipped =
        core.run_matview_cleanup_cycle()
    {
        assert_eq!(read_all(&core), finished);
        assert!(matview_findings(&core).0);
        guard += 1;
        assert!(guard < 1_000, "cleanup must converge");
    }
    assert_eq!(request_count(&core), 0);
    assert_eq!(matview_findings(&core), (true, 0));
    assert_eq!(read_all(&core), finished);
}

/// 実行者の `WITH NO DATA` は、他文脈の実体・印・行表を（量・滞留によらず）変えず、掃除要求を 1 件だけ増やす。
#[test]
fn no_data_does_not_delete_other_contexts_entities_inside_the_statement() {
    let (core, _g) = prepared("nd-exp-no-delete");
    for i in 0..30u64 {
        seed(&core.storage, "bob", 100 + i, "bob-old");
        seed(&core.storage, "carol", 1000 + i, "carol-old");
    }
    run_ok(&core, "alice", REFRESH);
    drain_jobs(&core);
    // 未処理の印（ジョブは流さない）と、別の matview の掃除の滞留を持つ。
    run_ok(
        &core,
        "alice",
        "CREATE MATERIALIZED VIEW mv2 AS SELECT body FROM docs",
    );
    drain_jobs(&core);
    run_ok(&core, "alice", "DROP MATERIALIZED VIEW mv2");
    run_ok(&core, "alice", REFRESH);
    let state = entity_state(&core);
    let marks_before = marks(&core);
    let requests = request_count(&core);
    assert!(!marks_before.is_empty(), "marks {}", marks_before.len());
    assert!(requests >= 1, "requests {requests}");
    run_ok(&core, "alice", NO_DATA);
    assert_eq!(entity_state(&core), state);
    assert_eq!(marks(&core), marks_before);
    assert_eq!(request_count(&core), requests + 1);
    assert_all_55000(&read_all(&core));
    assert!(run(&core, "alice", "SELECT body FROM mv2").starts_with("err 42P01"));
}
