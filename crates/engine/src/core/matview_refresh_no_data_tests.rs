//! `REFRESH MATERIALIZED VIEW ... WITH NO DATA` が世代の更新と掃除要求の書き込みだけで済むこと（TABLE-42 のポインタ。
//! Issue #3948。設計記録: `docs/design/matview-materialization-boundary.md` の 3.8 節）を、alice・bob・carol の
//! 3 テナントで検証するクレート内テスト。呼び出し元は SQL の本番経路（`execute_sql_in_session`）で、旧世代の掃除は
//! `drain_matview_cleanup_for_test`、他文脈のジョブは `drain_materialization_jobs_for_test` で流す。
//!
//! 固定すること:
//! - commit の後は全テナントが同一の固定文言 `55000` で、旧世代の実体・印・一意性の状態は物理的に残る（削除は掃除ジョブ）
//! - 実行者の txn は実体・印・一意性の状態の表へ書かず、掃除要求は旧世代の 1 件だけ
//! - 後続の `WITH DATA` は通常の初回で、旧世代の実体は（掃除の完了に関わらず）復活しない
//! - 既存の印は消さず、世代の不一致でジョブが捨てる。旧世代の一意性の「有効」は使われない
//! - 指紋・`relation_revision` は変わらない。`CONCURRENTLY` との併用は構文段の `42601` のまま
//! - 帰属待ちの旧レイアウトは旧世代へ結び付き、後の `WITH DATA` で他文脈へ復活しない

use super::matview_executor::MaterializationCycle;
use super::matview_job::{JobDiscard, MaterializationJobOutcome as Outcome};
use super::matview_job_tests::{
    ctx, job, key, mark_exists, new_core, run, run_ok, seed, select, MV, TENANTS,
};
use super::EngineCore;
use crate::catalog::materialized::cleanup_requests::{
    list_cleanup_requests_page_in, read_cleanup_request_in,
};
use crate::catalog::materialized::test_support::{lineage_of, revert_to_pre_keyed_layout};
use crate::catalog::materialized::unique_validity::{read_unique_validity, UniqueValidity};
use crate::catalog::privilege::{relation_definition_fingerprint_in_txn, relation_identity_in_txn};
use crate::row_codec::Value;
use crate::storage::integrity::{FindingKind, IntegrityOptions};
use crate::test_util::temp_db::CleanupGuard;
use redb::{ReadableDatabase as _, ReadableTable as _, TableDefinition};
use std::collections::BTreeMap;

const NO_DATA: &str = "REFRESH MATERIALIZED VIEW mv WITH NO DATA";
const REFRESH: &str = "REFRESH MATERIALIZED VIEW mv";
const INDEX: &str = "CREATE UNIQUE INDEX mv_body ON mv (body)";

type Dump = BTreeMap<(String, Vec<u8>), Vec<u8>>;

fn drain(core: &EngineCore) {
    assert_eq!(
        core.drain_materialization_jobs_for_test(10_000),
        MaterializationCycle::Idle
    );
}

/// 各テナントの本文を `<t>-old` にして、alice の作成と他文脈のジョブまで流しきった状態。
fn prepared(label: &str) -> (EngineCore, CleanupGuard) {
    let (core, g) = new_core(label);
    run_ok(
        &core,
        "alice",
        "UPDATE docs SET body = 'alice-old' WHERE id = 1",
    );
    run_ok(
        &core,
        "bob",
        "UPDATE docs SET body = 'bob-old' WHERE id = 2",
    );
    run_ok(
        &core,
        "carol",
        "UPDATE docs SET body = 'carol-old' WHERE id = 3",
    );
    run_ok(&core, "alice", MV);
    drain(&core);
    (core, g)
}

fn read_all(core: &EngineCore) -> [String; 3] {
    TENANTS.map(|t| select(core, t))
}

fn assert_all_55000(outs: &[String; 3]) {
    assert!(outs.iter().all(|o| o.starts_with("err 55000")), "{outs:?}");
    assert!(outs.iter().all(|o| o == &outs[0]), "{outs:?}");
    for secret in ["alice", "bob", "carol", "generation", "version"] {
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

fn has_request(core: &EngineCore, generation: u64) -> bool {
    let rt = core.storage.db().begin_read().expect("read");
    read_cleanup_request_in(&rt, "mv", generation)
        .expect("read request")
        .is_some()
}

/// 表の全 (鍵, 値) を集める。表が無ければ空。
fn table_dump(core: &EngineCore, table: &str) -> Dump {
    let rt = core.storage.db().begin_read().expect("read");
    let def: TableDefinition<(&str, &[u8]), &[u8]> = TableDefinition::new(table);
    let mut out = BTreeMap::new();
    let Ok(t) = rt.open_table(def) else {
        return out;
    };
    for e in t.iter().expect("iter") {
        let (k, v) = e.expect("entry");
        let (n, c) = k.value();
        out.insert((n.to_string(), c.to_vec()), v.value().to_vec());
    }
    out
}

const ENTITY_TABLES: [&str; 3] = [
    "matview_generation_entities",
    "matview_materialization_marks",
    "matview_unique_validity",
];

fn entity_state(core: &EngineCore) -> Vec<Dump> {
    ENTITY_TABLES.iter().map(|t| table_dump(core, t)).collect()
}

fn rows_tables(core: &EngineCore) -> Vec<String> {
    use redb::TableHandle as _;
    let rt = core.storage.db().begin_read().expect("read");
    rt.list_tables()
        .expect("list")
        .map(|t| t.name().to_string())
        .filter(|n| n.starts_with("matview_rows/"))
        .collect()
}

fn pending_findings(core: &EngineCore) -> usize {
    let report = core
        .storage
        .verify_integrity(&IntegrityOptions::default())
        .expect("verify");
    assert!(report.is_consistent(), "{report:?}");
    report
        .findings
        .iter()
        .filter(|f| f.kind == FindingKind::MatviewCleanupPending)
        .count()
}

// intentional: docs/design/matview-materialization-boundary.md
// 3.6 の表と 3.8（WITH NO DATA の後は全文脈が固定文言の 55000。旧実体は掃除ジョブまで物理的に残るが読まれない）
#[test]
fn with_no_data_hides_every_context_and_keeps_old_generation_until_cleanup() {
    let (core, _g) = prepared("nd-hide");
    let before = lineage_of(&core.storage, "mv");
    let rows_before = rows_tables(&core);
    run_ok(&core, "alice", NO_DATA);
    assert_all_55000(&read_all(&core));
    let after = lineage_of(&core.storage, "mv");
    assert!(after.generation > before.generation);
    assert_eq!(after.version, 1);
    // 旧世代の実体は物理的に残り、掃除要求は旧世代の 1 件だけ。
    assert_eq!(rows_tables(&core), rows_before);
    assert_eq!(request_count(&core), 1);
    assert!(has_request(&core, before.generation));
    // 新しい世代の印は無く、ジョブ待ち行列は空。
    for t in TENANTS {
        assert!(!mark_exists(&core, "mv", after.generation, t), "{t}");
    }
    assert_eq!(
        core.drain_materialization_jobs_for_test(10_000),
        MaterializationCycle::Idle
    );
    assert_all_55000(&read_all(&core));
}

// intentional: docs/design/matview-materialization-boundary.md
// 3.8（WITH NO DATA の後の WITH DATA は通常の初回。実行者だけ同期、他文脈はジョブの完了まで 55000）
#[test]
fn with_data_after_no_data_is_the_first_materialization_and_old_rows_never_return() {
    let (core, _g) = prepared("nd-first");
    run_ok(&core, "alice", NO_DATA);
    for (t, id) in [("alice", 11), ("bob", 12), ("carol", 13)] {
        seed(&core.storage, t, id, &format!("{t}-new"));
    }
    run_ok(&core, "alice", REFRESH);
    let [a, b, c] = read_all(&core);
    assert!(a.contains("alice-new"), "{a}");
    assert!(
        b.starts_with("err 55000") && c.starts_with("err 55000"),
        "{b} {c}"
    );
    assert_eq!(b, c);
    let finished = |core: &EngineCore| {
        let [a, b, c] = read_all(core);
        assert!(a.contains("alice-new"), "{a}");
        assert!(b.contains("bob-new"), "{b}");
        assert!(c.contains("carol-new"), "{c}");
    };
    drain(&core);
    finished(&core);
    // 掃除の前後で結果が変わらない（掃除の完了に依存しない）。
    assert!(core.drain_matview_cleanup_for_test(10_000) > 0);
    finished(&core);
}

#[test]
fn existing_marks_are_left_and_stale_jobs_discard_on_generation_mismatch() {
    let (core, _g) = prepared("nd-marks");
    // ジョブを流さずに他文脈へ印を立てる（WITH DATA）。
    seed(&core.storage, "alice", 10, "alice-new");
    run_ok(&core, "alice", REFRESH);
    let marked = lineage_of(&core.storage, "mv");
    for t in ["bob", "carol"] {
        assert!(mark_exists(&core, "mv", marked.generation, t), "{t}");
    }
    run_ok(&core, "alice", NO_DATA);
    assert!(marked.generation < lineage_of(&core.storage, "mv").generation);
    // WITH NO DATA の txn では印を消さない。
    for t in ["bob", "carol"] {
        assert!(mark_exists(&core, "mv", marked.generation, t), "{t}");
    }
    let entities_before = table_dump(&core, "matview_generation_entities");
    let out = core.run_materialization_job(&job("mv", marked, "bob"));
    assert_eq!(out, Ok(Outcome::Discarded(JobDiscard::GenerationMismatch)));
    assert!(!mark_exists(&core, "mv", marked.generation, "bob"));
    // 新しい世代にも旧世代にも実体を書かず、読み取りは 55000 のまま。
    assert_eq!(
        table_dump(&core, "matview_generation_entities"),
        entities_before
    );
    assert_all_55000(&read_all(&core));
}

#[test]
fn with_no_data_keeps_fingerprint_and_revision_and_identity_returns_with_data() {
    let (core, _g) = prepared("nd-identity");
    let snap = |c: &EngineCore| {
        let rt = c.storage.db().begin_read().expect("read");
        (
            relation_definition_fingerprint_in_txn(&rt, &["mv".to_string()]).expect("fp"),
            relation_identity_in_txn(&rt, "mv").expect("identity"),
            crate::catalog::relation_revision::relation_revision_in_txn(&rt, "mv").expect("rev"),
        )
    };
    let before = snap(&core);
    run_ok(&core, "alice", NO_DATA);
    let nodata = snap(&core);
    assert_eq!(nodata.0, before.0);
    assert_eq!(nodata.2, before.2);
    // 同一性の変化は populated のバイトだけ（世代・版は比較に入らない）。WITH DATA で元の値へ戻る。
    run_ok(&core, "alice", REFRESH);
    assert_eq!(snap(&core), before);
}

#[test]
fn executor_writes_do_not_touch_entities_marks_or_unique_validity() {
    for (label, heavy) in [("nd-light", false), ("nd-heavy", true)] {
        let (core, _g) = prepared(label);
        if heavy {
            for i in 0..20 {
                seed(&core.storage, "bob", 100 + i, &format!("bob-{i}"));
            }
            seed(&core.storage, "alice", 50, "alice-new");
            run_ok(&core, "alice", REFRESH);
        }
        let before = entity_state(&core);
        let outcome = run(&core, "alice", NO_DATA);
        assert!(outcome.starts_with("ok"), "{outcome}");
        // 実体・印・一意性の状態の表は 1 バイトも変わらない（書くのは定義・要求・世代の表だけ）。
        assert_eq!(entity_state(&core), before, "{label}");
        assert_eq!(request_count(&core), 1, "{label}");
    }
}

// intentional: docs/design/create-view.md
// 未実体化の CONCURRENTLY は適格判定より先に 0A000（PostgreSQL と同順の仕様）
#[test]
fn unique_validity_of_the_old_generation_is_not_used() {
    let (core, _g) = prepared("nd-unique");
    run_ok(&core, "alice", INDEX);
    run_ok(&core, "alice", REFRESH);
    drain(&core);
    let def = core
        .storage
        .list_indexes()
        .expect("list")
        .into_iter()
        .find(|d| d.name == "mv_body")
        .expect("index");
    let validities = |core: &EngineCore| {
        let rt = core.storage.db().begin_read().expect("read");
        TENANTS.map(|t| read_unique_validity(&rt, &def, &key(t)).expect("validity"))
    };
    use UniqueValidity::{Invalid, Valid};
    assert_eq!(validities(&core), [Valid, Valid, Valid]);
    run_ok(&core, "alice", NO_DATA);
    // 状態の行は物理的に残るが、現行の世代のメタが無いので全文脈が無効。
    assert!(!table_dump(&core, "matview_unique_validity").is_empty());
    assert_eq!(validities(&core), [Invalid, Invalid, Invalid]);
    // 未実体化の CONCURRENTLY は 0A000（旧世代の「有効」で適格にならない）。
    let out = run(&core, "bob", "REFRESH MATERIALIZED VIEW CONCURRENTLY mv");
    assert!(out.starts_with("err 0A000"), "{out}");
    run_ok(&core, "alice", REFRESH);
    assert_eq!(validities(&core), [Valid, Invalid, Invalid]);
    drain(&core);
    assert_eq!(validities(&core), [Valid, Valid, Valid]);
}

// intentional: docs/design/create-view.md
// CONCURRENTLY と WITH NO DATA の併用は PostgreSQL と同じく構文段で拒否する
#[test]
fn concurrently_with_no_data_stays_a_syntax_error_and_changes_nothing() {
    let (core, _g) = prepared("nd-concurrently");
    let lineage = lineage_of(&core.storage, "mv");
    let state = entity_state(&core);
    let out = run(
        &core,
        "alice",
        "REFRESH MATERIALIZED VIEW CONCURRENTLY mv WITH NO DATA",
    );
    assert!(out.starts_with("err 42601"), "{out}");
    assert_eq!(lineage_of(&core.storage, "mv"), lineage);
    assert_eq!(request_count(&core), 0);
    assert_eq!(entity_state(&core), state);
    assert!(read_all(&core).iter().all(|o| o.starts_with("ok")));
}

#[test]
fn cleanup_job_reclaims_the_retired_generation_without_changing_reads() {
    let (core, _g) = prepared("nd-cleanup");
    let retired = lineage_of(&core.storage, "mv");
    run_ok(&core, "alice", NO_DATA);
    assert_eq!(pending_findings(&core), 1);
    let reads = read_all(&core);
    assert!(core.drain_matview_cleanup_for_test(10_000) > 0);
    assert_eq!(request_count(&core), 0);
    assert!(!has_request(&core, retired.generation));
    assert!(rows_tables(&core).is_empty());
    assert!(table_dump(&core, "matview_generation_entities").is_empty());
    assert_eq!(pending_findings(&core), 0);
    assert_eq!(read_all(&core), reads);
}

#[test]
fn pending_legacy_layout_is_attributed_to_the_retired_generation() {
    let (core, _g) = new_core("nd-legacy");
    run_ok(&core, "alice", MV);
    drain(&core);
    // 世代つきの実体を消し、bob の旧レイアウトだけを残す（帰属の記録なし＝帰属待ち）。
    let bob = ctx("bob");
    let bob_rows = vec![vec![Value::Text("bob-legacy".to_string())]];
    revert_to_pre_keyed_layout(&core.storage, "mv", &[(&bob, bob_rows.as_slice())]);
    assert!(select(&core, "bob").contains("bob-legacy"));
    let retired = lineage_of(&core.storage, "mv");
    run_ok(&core, "alice", NO_DATA);
    assert!(has_request(&core, retired.generation));
    assert_all_55000(&read_all(&core));
    run_ok(&core, "alice", REFRESH);
    let [_, b, c] = read_all(&core);
    assert!(
        b.starts_with("err 55000") && c.starts_with("err 55000"),
        "{b} {c}"
    );
    drain(&core);
    let b = select(&core, "bob");
    assert!(b.contains("b1") && !b.contains("bob-legacy"), "{b}");
    assert!(core.drain_matview_cleanup_for_test(10_000) > 0);
    assert!(table_dump(&core, "matview_entities").is_empty());
    assert!(!select(&core, "bob").contains("bob-legacy"));
}
