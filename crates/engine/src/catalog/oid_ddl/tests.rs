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
        Some(TENANT_OID_MIN + 3)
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

#[test]
fn tenant_object_hooks_are_noops_without_a_guard() {
    let (_d, s) = open("oid-ddl-to-noguard");
    let w = s.begin_write_txn().expect("txn");
    register_tenant_object_in_txn(&w, A, OidObjectKind::Role, "r").expect("noop");
    move_tenant_object_in_txn(&w, A, OidObjectKind::Role, "r", "q").expect("noop");
    forget_tenant_object_in_txn(&w, A, OidObjectKind::Role, "q").expect("noop");
    w.abort().expect("abort");
}

#[test]
fn tenant_object_registration_rejects_a_foreign_scope() {
    let (_d, s) = open("oid-ddl-to-scope");
    prefetch_oid_headroom(&s, A, 4).expect("prefetch");
    let _g = arm_oid_ddl_scope(&s, A);
    let w = s.begin_write_txn().expect("txn");
    let err = register_tenant_object_in_txn(&w, "b", OidObjectKind::Role, "r").expect_err("scope");
    assert!(matches!(err, CatalogError::CorruptSchema(m) if m == SCOPE_MISMATCH));
    // 公開形の鍵でも払い出し、移動・削除は行の scope の点操作で動く。
    register_tenant_object_in_txn(&w, A, OidObjectKind::Role, "r").expect("create");
    move_tenant_object_in_txn(&w, A, OidObjectKind::Role, "r", "q").expect("move");
    crate::recovery::commit_boundary::commit(w).expect("commit");
    assert_eq!(lookup(&s, OidObjectKind::Role, "r"), None);
    assert_eq!(lookup(&s, OidObjectKind::Role, "q"), Some(TENANT_OID_MIN));
    let w = s.begin_write_txn().expect("txn");
    forget_tenant_object_in_txn(&w, A, OidObjectKind::Role, "q").expect("forget");
    crate::recovery::commit_boundary::commit(w).expect("commit");
    assert_eq!(lookup(&s, OidObjectKind::Role, "q"), None);
}

#[test]
fn ledger_keys_are_injective_bounded_and_in_schema_range() {
    assert_eq!(function_ledger_key("#5.f").expect("key"), "#5.f");
    assert_eq!(role_ledger_key("r").expect("key"), "r");
    let k = relation_child_ledger_key("#5.t", "a").expect("key");
    assert_eq!(k, "#5.t/a");
    assert!(k.as_str() >= "#5." && k.as_str() < "#5/");
    assert_ne!(
        relation_child_ledger_key("t", "ab").expect("key"),
        relation_child_ledger_key("ta", "b").expect("key")
    );
    let long = "x".repeat(oid_ledger::MAX_OBJECT_KEY_LEN + 1);
    assert!(role_ledger_key(&long).is_err());
    assert!(function_ledger_key("").is_err());
}

#[test]
fn schema_range_sweep_covers_functions_triggers_and_policies() {
    let (_d, s) = open("oid-ddl-to-range");
    prefetch_oid_headroom(&s, A, 8).expect("prefetch");
    let _g = arm_oid_ddl_scope(&s, A);
    let w = s.begin_write_txn().expect("txn");
    for (k, key) in [
        (OidObjectKind::Function, "#1.f"),
        (OidObjectKind::Trigger, "#1.t/tg"),
        (OidObjectKind::Policy, "#1.t/p"),
        (OidObjectKind::Policy, "#2.t/p"),
    ] {
        register_tenant_object_in_txn(&w, A, k, key).expect("create");
    }
    forget_schema_objects_in_txn(&w, 1, false).expect("forget");
    crate::recovery::commit_boundary::commit(w).expect("commit");
    assert_eq!(lookup(&s, OidObjectKind::Function, "#1.f"), None);
    assert_eq!(lookup(&s, OidObjectKind::Trigger, "#1.t/tg"), None);
    assert_eq!(lookup(&s, OidObjectKind::Policy, "#1.t/p"), None);
    assert!(lookup(&s, OidObjectKind::Policy, "#2.t/p").is_some());
}

#[test]
fn dependent_keys_are_fixed_width_and_injective() {
    assert_eq!(oid_key(TENANT_OID_MIN).len(), 10);
    assert_eq!(oid_key(oid_ledger::TENANT_OID_MAX).len(), 10);
    assert_eq!(
        dependent_range(TENANT_OID_MIN),
        ("1073741824/".to_string(), "10737418240".to_string())
    );
    // 親の OID・種別の文字のどれかが違えば、名前が同じ（`/` を含む）でも鍵は別になる。
    let key = |oid: u32, tag: char, name: &str| format!("{}/{tag}/{name}", oid_key(oid));
    let (a, b) = (TENANT_OID_MIN, TENANT_OID_MIN + 1);
    assert_ne!(key(a, 'u', "x/y"), key(b, 'u', "x/y"));
    assert_ne!(key(a, 'u', "x/y"), key(a, 'c', "x/y"));
    assert_ne!(key(a, 'u', "x/y"), key(a, 'u', "x/z"));
    let long = "n".repeat(oid_ledger::MAX_OBJECT_KEY_LEN);
    assert!(checked_key(key(a, 'c', &long)).is_err());
}

#[test]
fn sync_is_a_noop_without_a_guard_or_without_a_table_oid() {
    let (_d, s) = open("oid-ddl-dep-noop");
    let w = s.begin_write_txn().expect("txn");
    sync_table_dependents_in_txn(&w, SCHEMA_KEY).expect("no guard");
    w.abort().expect("abort");
    prefetch_oid_headroom(&s, A, 4).expect("prefetch");
    let _g = arm_oid_ddl_scope(&s, A);
    let w = s.begin_write_txn().expect("txn");
    sync_table_dependents_in_txn(&w, SCHEMA_KEY).expect("no oid");
    sync_table_dependents_in_txn(&w, "public_table").expect("public");
    w.abort().expect("abort");
}

#[test]
fn row_and_array_types_follow_their_parent() {
    let (_d, s) = open("oid-ddl-dep-types");
    prefetch_oid_headroom(&s, A, 16).expect("prefetch");
    let _g = arm_oid_ddl_scope(&s, A);
    let w = s.begin_write_txn().expect("txn");
    register_created_in_txn(&w, OidObjectKind::Table, SCHEMA_KEY).expect("create");
    register_created_in_txn(&w, OidObjectKind::EnumType, "#1.e").expect("enum");
    register_created_in_txn(&w, OidObjectKind::Sequence, "#1.q").expect("seq");
    crate::recovery::commit_boundary::commit(w).expect("commit");
    let t = TENANT_OID_MIN;
    assert_eq!(lookup(&s, OidObjectKind::RowType, &oid_key(t)), Some(t + 1));
    assert_eq!(
        lookup(&s, OidObjectKind::ArrayType, &oid_key(t + 1)),
        Some(t + 2)
    );
    assert_eq!(lookup(&s, OidObjectKind::EnumType, "#1.e"), Some(t + 3));
    assert_eq!(
        lookup(&s, OidObjectKind::ArrayType, &oid_key(t + 3)),
        Some(t + 4)
    );
    assert_eq!(lookup(&s, OidObjectKind::Sequence, "#1.q"), Some(t + 5));
    let w = s.begin_write_txn().expect("txn");
    forget_dropped_in_txn(&w, OidObjectKind::Table, SCHEMA_KEY).expect("drop");
    forget_schema_objects_in_txn(&w, 1, false).expect("schema");
    crate::recovery::commit_boundary::commit(w).expect("commit");
    assert_eq!(lookup(&s, OidObjectKind::RowType, &oid_key(t)), None);
    assert_eq!(lookup(&s, OidObjectKind::ArrayType, &oid_key(t + 1)), None);
    assert_eq!(lookup(&s, OidObjectKind::ArrayType, &oid_key(t + 3)), None);
}

#[test]
fn schema_ledger_key_round_trips_and_rejects_other_shapes() {
    for id in [0, 1, 10, u64::MAX] {
        let key = schema_ledger_key(id).expect("key");
        assert_eq!(schema_id_from_ledger_key(&key), Some(id));
    }
    for key in ["1", "#", "#01", "#+1", "#1.t", "#1/", "#x"] {
        assert_eq!(schema_id_from_ledger_key(key), None, "{key}");
    }
}

#[test]
fn schema_rows_are_removed_only_by_their_exact_key() {
    let (_d, s) = open("oid-ddl-schema-key");
    prefetch_oid_headroom(&s, A, 8).expect("prefetch");
    let _g = arm_oid_ddl_scope(&s, A);
    let w = s.begin_write_txn().expect("txn");
    for id in [1, 10] {
        let key = schema_ledger_key(id).expect("key");
        register_tenant_object_in_txn(&w, A, OidObjectKind::Schema, &key).expect("create");
    }
    let present = |key: &str| {
        oid_ledger::lookup_oid_in_txn(&*w, A, OidObjectKind::Schema, key)
            .expect("lookup")
            .is_some()
    };
    // 配下の範囲削除は SCHEMA 自体の行を消さない。
    forget_schema_objects_in_txn(&w, 1, false).expect("sweep");
    assert!(present("#1") && present("#10"));
    let key = schema_ledger_key(1).expect("key");
    forget_tenant_object_in_txn(&w, A, OidObjectKind::Schema, &key).expect("drop");
    assert!(!present("#1") && present("#10"));
    w.abort().expect("abort");
}
