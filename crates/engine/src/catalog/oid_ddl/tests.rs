//! `catalog::oid_ddl` の単体テスト（Issue #4376）。guard の入れ子・無効化・失敗の写像・削除 API を固定する。

use super::*;
use crate::catalog::oid_ledger::{lookup_oid_in_txn, TENANT_OID_MIN};
use crate::test_util::temp_db::TempDir;
use redb::ReadableDatabase;

const A: &str = "a";
const SCHEMA_KEY: &str = "#1.t";

fn open(label: &str) -> (TempDir, Storage) {
    let dir = TempDir::new(label);
    let s = Storage::open(dir.db_path()).expect("open");
    (dir, s)
}

fn lookup(s: &Storage, kind: OidObjectKind, key: &str) -> Option<u32> {
    let r = s.db().begin_read().expect("read");
    lookup_oid_in_txn(&r, A, kind, key).expect("lookup")
}

#[test]
fn without_a_guard_hooks_do_nothing() {
    let (_d, s) = open("oid-ddl-noguard");
    let w = s.begin_write_txn().expect("txn");
    register_created_in_txn(&w, OidObjectKind::Table, SCHEMA_KEY).expect("noop");
    forget_dropped_in_txn(&w, OidObjectKind::Table, SCHEMA_KEY).expect("noop");
    forget_schema_objects_in_txn(&w, 1, false).expect("noop");
    w.abort().expect("abort");
}

#[test]
fn public_keys_and_suspended_scope_are_skipped() {
    let (_d, s) = open("oid-ddl-skip");
    prefetch_oid_headroom(&s, A, 4).expect("prefetch");
    let _g = arm_oid_ddl_scope(&s, A);
    let w = s.begin_write_txn().expect("txn");
    register_created_in_txn(&w, OidObjectKind::Table, "plain").expect("public");
    {
        let _off = suspend_oid_ddl_scope();
        register_created_in_txn(&w, OidObjectKind::Table, SCHEMA_KEY).expect("suspended");
    }
    crate::recovery::commit_boundary::commit(w).expect("commit");
    assert_eq!(lookup(&s, OidObjectKind::Table, "plain"), None);
    assert_eq!(lookup(&s, OidObjectKind::Table, SCHEMA_KEY), None);
}

#[test]
fn register_forget_and_stale_row_replacement() {
    let (_d, s) = open("oid-ddl-roundtrip");
    prefetch_oid_headroom(&s, A, 4).expect("prefetch");
    let _g = arm_oid_ddl_scope(&s, A);
    let w = s.begin_write_txn().expect("txn");
    register_created_in_txn(&w, OidObjectKind::Table, SCHEMA_KEY).expect("create");
    // 取り残しの行があっても、新しい OID で置き換える（値は再利用しない）。
    register_created_in_txn(&w, OidObjectKind::Table, SCHEMA_KEY).expect("stale");
    crate::recovery::commit_boundary::commit(w).expect("commit");
    assert_eq!(
        lookup(&s, OidObjectKind::Table, SCHEMA_KEY),
        Some(TENANT_OID_MIN + 1)
    );
    let w = s.begin_write_txn().expect("txn");
    forget_dropped_in_txn(&w, OidObjectKind::Table, SCHEMA_KEY).expect("drop");
    crate::recovery::commit_boundary::commit(w).expect("commit");
    assert_eq!(lookup(&s, OidObjectKind::Table, SCHEMA_KEY), None);
}

#[test]
fn forget_schema_objects_removes_only_that_schema() {
    let (_d, s) = open("oid-ddl-range");
    prefetch_oid_headroom(&s, A, 8).expect("prefetch");
    let _g = arm_oid_ddl_scope(&s, A);
    let w = s.begin_write_txn().expect("txn");
    for (k, key) in [
        (OidObjectKind::Table, "#1.t"),
        (OidObjectKind::View, "#1.v"),
        (OidObjectKind::Table, "#10.t"),
        (OidObjectKind::Table, "#2.t"),
    ] {
        register_created_in_txn(&w, k, key).expect("create");
    }
    forget_schema_objects_in_txn(&w, 1, false).expect("forget");
    crate::recovery::commit_boundary::commit(w).expect("commit");
    assert_eq!(lookup(&s, OidObjectKind::Table, "#1.t"), None);
    assert_eq!(lookup(&s, OidObjectKind::View, "#1.v"), None);
    assert!(lookup(&s, OidObjectKind::Table, "#10.t").is_some());
    assert!(lookup(&s, OidObjectKind::Table, "#2.t").is_some());
}

#[test]
fn allocation_failure_maps_to_its_own_sqlstate() {
    let (_d, s) = open("oid-ddl-failure");
    let guard = arm_oid_ddl_scope(&s, A);
    let w = s.begin_write_txn().expect("txn");
    // 先取りなし: 固定文言の内部エラーを返し、文の入口が 54000 へ置き換える。
    let err =
        register_created_in_txn(&w, OidObjectKind::Table, SCHEMA_KEY).expect_err("no headroom");
    assert!(matches!(err, CatalogError::CorruptSchema(m) if m == ALLOC_FAILED));
    w.abort().expect("abort");
    let mapped = guard
        .map_result::<()>(Err(SqlSurfaceError::Internal {
            detail: "x".to_string(),
        }))
        .expect_err("err");
    assert_eq!(mapped.wire_code(), "54000");
    // 記録は 1 回で消費され、2 回目は元のエラーのまま。
    let again = guard
        .map_result::<()>(Err(SqlSurfaceError::Internal {
            detail: "x".to_string(),
        }))
        .expect_err("err");
    assert_eq!(again.wire_code(), "XX000");
}

#[test]
fn replica_and_invalid_tenant_scopes_are_disabled() {
    let (_d, s) = open("oid-ddl-invalid");
    let _g = arm_oid_ddl_scope(&s, "");
    assert!(current().is_none());
}
