//! 掃除ジョブの 1 txn の削除（Issue #3949・TABLE-42 のポインタ）の Storage 水準の単体テスト。
//!
//! 固定すること: 上限つきの分割 commit の途中でも整合検査が保たれる順序、最終 txn でだけ要求と帰属の記録が消えること、
//! 現行の世代を指す要求は何も書かないこと、旧レイアウトは帰属の記録が要求の世代と一致するときだけ消すこと、
//! 壊れた再開位置からも収束すること、他の世代・他の名前の実体と印に触れないこと。

use super::*;
use crate::catalog::materialized::cleanup_requests::{
    encode_stage, read_cleanup_request_in, record_cleanup_request_in_txn,
    update_cleanup_progress_in_txn, CleanupProgress,
};
use crate::catalog::materialized::entity_location::{
    meta_present_in, record_legacy_attribution_in_txn, recorded_attribution_in,
};
use crate::catalog::materialized::materialization_marks::{
    marks_of_generation_present_in, stamp_pending_mark_in_txn,
};
use crate::catalog::materialized::test_support::{
    lineage_of, put_entity_raw, revert_to_legacy_layout,
};
use crate::catalog::materialized::{ContextKey, MaterializedViewDef, MATERIALIZED_VIEWS_TABLE};
use crate::catalog::{ColumnDef, ColumnType, Storage, TableSchema};
use crate::datetime::SessionTimeZone;
use crate::policy::PolicyContext;
use crate::row_codec::Value;
use crate::storage::{IntegrityOptions, Visibility};
use crate::test_util::temp_db::{unique_db_path, CleanupGuard};
use redb::{ReadableDatabase, TableHandle as _};

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("ctx")
}

fn rows() -> Vec<Vec<Value>> {
    vec![
        vec![Value::Text("a".to_string())],
        vec![Value::Text("b".to_string())],
    ]
}

fn create_mv(s: &Storage, name: &str) {
    s.create_materialized_view(&MaterializedViewDef {
        name: name.to_string(),
        base_relations: vec!["base".to_string()],
        body_sql: "SELECT a FROM base".to_string(),
        column_aliases: Vec::new(),
        columns: vec![ColumnDef::new("a", ColumnType::Text, true)],
        populated: false,
    })
    .expect("mv");
}

/// `mv` に alice・bob・carol の実体（各 2 行）と印を置いた DB と、その世代。
fn setup(label: &str) -> (CleanupGuard, Storage, u64) {
    let path = unique_db_path(label);
    let guard = CleanupGuard(path.clone());
    let s = Storage::open(&path).expect("open");
    s.create_table(&TableSchema::new(
        "base",
        vec![ColumnDef::new("a", ColumnType::Text, true)],
    ))
    .expect("base");
    create_mv(&s, "mv");
    let generation = lineage_of(&s, "mv").generation;
    let tz = SessionTimeZone::parse_setting("Asia/Tokyo").expect("tz");
    for t in ["alice", "bob", "carol"] {
        put_entity_raw(&s, "mv", generation, 1, &ctx(t), &rows());
        let txn = s.begin_write_txn().expect("txn");
        stamp_pending_mark_in_txn(
            &txn,
            "mv",
            lineage_of(&s, "mv"),
            &ContextKey::from_context(&ctx(t)),
            &tz,
        )
        .expect("mark");
        crate::recovery::commit_boundary::commit(txn).expect("commit");
    }
    (guard, s, generation)
}

fn commit_with(s: &Storage, f: impl FnOnce(&redb::WriteTransaction)) {
    let txn = s.begin_write_txn().expect("txn");
    f(&txn);
    crate::recovery::commit_boundary::commit(txn).expect("commit");
}

/// 定義を生で消し、（名前・世代）の掃除要求を書く（DROP の結果を再現する）。
fn retire(s: &Storage, name: &str, generation: u64) {
    commit_with(s, |t| {
        t.open_table_logged(MATERIALIZED_VIEWS_TABLE)
            .expect("defs")
            .remove(name)
            .expect("remove");
        record_cleanup_request_in_txn(t, name, generation).expect("record");
    });
}

fn step(s: &Storage, name: &str, generation: u64, budget: usize) -> CleanupStep {
    let txn = s.begin_write_txn().expect("txn");
    let out = cleanup_step_in_txn(&txn, name, generation, budget).expect("step");
    match out {
        CleanupStep::Progressed | CleanupStep::Completed => {
            crate::recovery::commit_boundary::commit(txn).expect("commit");
        }
        CleanupStep::SkippedLive | CleanupStep::Gone => drop(txn),
    }
    out
}

fn consistent(s: &Storage) -> bool {
    s.verify_integrity(&IntegrityOptions::default())
        .expect("verify")
        .is_consistent()
}

fn rows_tables(s: &Storage) -> Vec<String> {
    let rt = s.db().begin_read().expect("read");
    rt.list_tables()
        .expect("list")
        .map(|t| t.name().to_string())
        .filter(|n| n.starts_with("matview_rows/"))
        .collect()
}

fn gen_meta(s: &Storage, name: &str, generation: u64) -> bool {
    let rt = s.db().begin_read().expect("read");
    meta_present_in(&rt, GENERATION_ENTITY_META_TABLE, name, Some(generation)).expect("present")
}

fn marks(s: &Storage, name: &str, generation: u64) -> bool {
    let rt = s.db().begin_read().expect("read");
    marks_of_generation_present_in(&rt, name, generation).expect("present")
}

fn request(s: &Storage, name: &str, generation: u64) -> Option<CleanupProgress> {
    let rt = s.db().begin_read().expect("read");
    read_cleanup_request_in(&rt, name, generation).expect("read")
}

#[test]
fn split_commits_stay_consistent_and_only_the_last_one_removes_the_request() {
    for budget in [1usize, 2, 3, 100] {
        let (_g, s, g) = setup("cleanup-job-split");
        retire(&s, "mv", g);
        assert!(consistent(&s));
        let mut commits = 0;
        loop {
            match step(&s, "mv", g, budget) {
                CleanupStep::Progressed => {
                    commits += 1;
                    assert!(request(&s, "mv", g).is_some(), "budget {budget}");
                    assert!(consistent(&s), "budget {budget}");
                }
                CleanupStep::Completed => break,
                other => panic!("{other:?}"),
            }
            assert!(commits < 50, "no convergence at budget {budget}");
        }
        if budget == 1 {
            assert!(commits >= 6, "{commits}");
        }
        assert!(request(&s, "mv", g).is_none());
        assert!(!gen_meta(&s, "mv", g));
        assert!(!marks(&s, "mv", g));
        assert!(rows_tables(&s).is_empty());
        assert!(consistent(&s));
        assert_eq!(step(&s, "mv", g, budget), CleanupStep::Gone);
    }
}

#[test]
fn a_request_for_a_live_generation_writes_nothing() {
    let (_g, s, g) = setup("cleanup-job-live");
    // 掃除要求の書き込み部品は現行の世代を拒否するので、生で書いて fail-closed を確かめる。
    commit_with(&s, |t| {
        crate::catalog::materialized::cleanup_requests::insert_raw_request_for_test(t, "mv", g)
            .expect("insert");
    });
    assert_eq!(step(&s, "mv", g, 100), CleanupStep::SkippedLive);
    assert!(gen_meta(&s, "mv", g));
    assert!(marks(&s, "mv", g));
    assert_eq!(rows_tables(&s).len(), 1);
    assert!(request(&s, "mv", g).is_some());
}

#[test]
fn other_generations_names_and_marks_are_untouched() {
    let (_g, s, g) = setup("cleanup-job-others");
    create_mv(&s, "other");
    let other_gen = lineage_of(&s, "other").generation;
    put_entity_raw(&s, "other", other_gen, 1, &ctx("alice"), &rows());
    // 同じ名前の別の世代（未来）の実体は、要求の世代の掃除で消えない。
    put_entity_raw(&s, "mv", g + 100, 1, &ctx("bob"), &rows());
    retire(&s, "mv", g);
    while step(&s, "mv", g, 2) == CleanupStep::Progressed {}
    assert!(gen_meta(&s, "mv", g + 100));
    assert!(gen_meta(&s, "other", other_gen));
    assert_eq!(rows_tables(&s).len(), 2);
    assert!(request(&s, "mv", g).is_none());
}

#[test]
fn legacy_layout_is_removed_only_when_the_attribution_matches_the_request() {
    for matching in [true, false] {
        let (_g, s, g) = setup("cleanup-job-legacy");
        let alice = ctx("alice");
        revert_to_legacy_layout(&s, "mv", &[(&alice, rows().as_slice())]);
        let recorded = if matching { g } else { g + 7 };
        commit_with(&s, |t| {
            t.open_table_logged(MATERIALIZED_VIEWS_TABLE)
                .expect("defs")
                .remove("mv")
                .expect("remove");
            record_legacy_attribution_in_txn(t, "mv", recorded).expect("attribution");
            record_cleanup_request_in_txn(t, "mv", g).expect("record");
        });
        while step(&s, "mv", g, 1) == CleanupStep::Progressed {}
        let rt = s.db().begin_read().expect("read");
        let attribution = recorded_attribution_in(&rt, "mv").expect("attribution");
        let legacy = meta_present_in(
            &rt,
            crate::catalog::materialized::LEGACY_ENTITY_META_TABLE,
            "mv",
            None,
        )
        .expect("present");
        drop(rt);
        assert_eq!(
            rows_tables(&s).contains(&"matview_rows/mv".to_string()),
            !matching
        );
        assert_eq!(legacy, !matching);
        assert_eq!(attribution, if matching { None } else { Some(recorded) });
        // 世代つきの実体は、帰属の記録によらず消える。
        assert!(!gen_meta(&s, "mv", g));
        assert!(request(&s, "mv", g).is_none());
    }
}

#[test]
fn a_corrupt_stage_restarts_from_the_first_stage_and_converges() {
    let (_g, s, g) = setup("cleanup-job-stage");
    retire(&s, "mv", g);
    for bad in [vec![0u8], vec![250u8], vec![]] {
        commit_with(&s, |t| {
            update_cleanup_progress_in_txn(t, "mv", g, &CleanupProgress(bad.clone()))
                .expect("progress");
        });
        assert_eq!(step(&s, "mv", g, 1), CleanupStep::Progressed);
    }
    // 保存された段階は進んでいく（段階 1 の削除を 1 件消費した後の再開位置）。
    assert_eq!(request(&s, "mv", g), Some(encode_stage(STAGE_GEN_META)));
    while step(&s, "mv", g, 2) == CleanupStep::Progressed {}
    assert!(request(&s, "mv", g).is_none());
    assert!(rows_tables(&s).is_empty());
}
