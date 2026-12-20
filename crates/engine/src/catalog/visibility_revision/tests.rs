//! `catalog::visibility_revision` の単体テスト（Issue #4503）。
//!
//! 版が「状態が実際に変わったとき」「読み取りに効くポリシーの変更」でだけ進み、テナントごとに独立し、
//! DROP の掃除・RENAME の移送・巻き戻しに追随することを固定する。

use super::*;
use crate::catalog::row_security::RowSecurityAction;
use crate::catalog::{ColumnDef, ColumnType, Storage, TableSchema};
use crate::test_util::temp_db::{unique_db_path, CleanupGuard};
use redb::ReadableDatabase;

fn open(label: &str) -> (CleanupGuard, Storage) {
    let path = unique_db_path(label);
    let guard = CleanupGuard(path.clone());
    let s = Storage::open(&path).expect("open");
    s.create_table(&TableSchema::new(
        "t",
        vec![ColumnDef::new("a", ColumnType::Text, true)],
    ))
    .expect("create");
    (guard, s)
}

fn revisions(s: &Storage, key: &str, scope: &str) -> (u64, u64) {
    let rt = s.db().begin_read().expect("read");
    visibility_revisions_in_txn(&rt, key, scope).expect("revisions")
}

fn stamp(s: &Storage, key: &str, scope: &str, kind: u8) {
    let txn = s.begin_write_txn().expect("begin");
    stamp_visibility_revision_in_txn(&txn, key, scope, kind).expect("stamp");
    crate::recovery::commit_boundary::commit(txn).expect("commit");
}

#[test]
fn absent_table_reads_zero() {
    let (_g, s) = open("vr-zero");
    assert_eq!(revisions(&s, "t", "a"), (0, 0));
}

#[test]
fn state_revision_advances_only_when_state_changes() {
    let (_g, s) = open("vr-state");
    s.alter_table_row_security("a", "t", RowSecurityAction::Enable)
        .expect("enable");
    let (v1, p1) = revisions(&s, "t", "a");
    assert!(v1 > 0);
    assert_eq!(p1, 0);
    // 冪等な ENABLE は進めない。
    s.alter_table_row_security("a", "t", RowSecurityAction::Enable)
        .expect("enable again");
    assert_eq!(revisions(&s, "t", "a").0, v1);
    s.alter_table_row_security("a", "t", RowSecurityAction::Disable)
        .expect("disable");
    s.alter_table_row_security("a", "t", RowSecurityAction::Enable)
        .expect("enable");
    assert!(revisions(&s, "t", "a").0 > v1);
}

#[test]
fn tenants_are_isolated() {
    let (_g, s) = open("vr-tenant");
    s.alter_table_row_security("a", "t", RowSecurityAction::Enable)
        .expect("enable");
    assert_eq!(revisions(&s, "t", "b"), (0, 0));
    stamp(&s, "t", "b", KIND_POLICY);
    let a = revisions(&s, "t", "a");
    assert_eq!(a.1, 0);
    assert!(revisions(&s, "t", "b").1 > 0);
}

#[test]
fn drop_table_sweeps_and_recreate_starts_from_zero() {
    let (_g, s) = open("vr-drop");
    stamp(&s, "t", "a", KIND_STATE);
    stamp(&s, "t", "b", KIND_POLICY);
    let txn = s.begin_write_txn().expect("begin");
    remove_visibility_revisions_for_table(&txn, "t").expect("sweep");
    crate::recovery::commit_boundary::commit(txn).expect("commit");
    assert_eq!(revisions(&s, "t", "a"), (0, 0));
    assert_eq!(revisions(&s, "t", "b"), (0, 0));
}

#[test]
fn rename_moves_all_tenants_and_clears_orphans() {
    let (_g, s) = open("vr-rename");
    stamp(&s, "t", "a", KIND_STATE);
    stamp(&s, "t", "b", KIND_POLICY);
    stamp(&s, "t2", "c", KIND_STATE);
    let before_a = revisions(&s, "t", "a");
    let before_b = revisions(&s, "t", "b");
    let txn = s.begin_write_txn().expect("begin");
    rename_visibility_revisions_in_txn(&txn, "t", "t2").expect("rename");
    crate::recovery::commit_boundary::commit(txn).expect("commit");
    assert_eq!(revisions(&s, "t", "a"), (0, 0));
    assert_eq!(revisions(&s, "t2", "a"), before_a);
    assert_eq!(revisions(&s, "t2", "b"), before_b);
    assert_eq!(revisions(&s, "t2", "c"), (0, 0));
}

#[test]
fn rolled_back_stamp_leaves_no_trace() {
    let (_g, s) = open("vr-rollback");
    let txn = s.begin_write_txn().expect("begin");
    stamp_visibility_revision_in_txn(&txn, "t", "a", KIND_STATE).expect("stamp");
    drop(txn);
    assert_eq!(revisions(&s, "t", "a"), (0, 0));
}

#[test]
fn counter_overflow_fails_the_stamp() {
    let (_g, s) = open("vr-overflow");
    let txn = s.begin_write_txn().expect("begin");
    {
        let mut c = txn
            .open_table_logged(VISIBILITY_REVISION_COUNTER_TABLE)
            .expect("counter");
        c.insert(COUNTER_KEY, u64::MAX).expect("set");
    }
    assert!(stamp_visibility_revision_in_txn(&txn, "t", "a", KIND_STATE).is_err());
}
