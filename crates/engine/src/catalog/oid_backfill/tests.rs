//! `catalog::oid_backfill` と `oid_ddl::backfill_object_in_txn` の単体テスト（Issue #4380）。

use super::*;
use crate::catalog::oid_alloc::ensure_oid_headroom;
use crate::catalog::oid_ledger::{lookup_oid_in_txn, TENANT_OID_MIN};
use crate::test_util::temp_db::TempDir;

const A: &str = "a";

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
fn backfill_object_assigns_once_and_keeps_existing_values() {
    let (_d, s) = open("backfill-obj");
    ensure_oid_headroom(&s, A, 16).expect("headroom");
    let w = s.begin_write_txn().expect("txn");
    let n = oid_ddl::backfill_object_in_txn(&w, s.oid_allocator(), A, OidObjectKind::View, "#1.v")
        .expect("first");
    assert_eq!(n, 3);
    let again =
        oid_ddl::backfill_object_in_txn(&w, s.oid_allocator(), A, OidObjectKind::View, "#1.v")
            .expect("again");
    assert_eq!(again, 0);
    crate::recovery::commit_boundary::commit(w).expect("commit");
    let parent = lookup(&s, OidObjectKind::View, "#1.v").expect("parent");
    assert_eq!(parent, TENANT_OID_MIN);
}

#[test]
fn backfill_object_without_headroom_or_with_bad_scope_fails_closed() {
    let (_d, s) = open("backfill-obj-fail");
    let w = s.begin_write_txn().expect("txn");
    let r = oid_ddl::backfill_object_in_txn(&w, s.oid_allocator(), A, OidObjectKind::Role, "r");
    assert!(matches!(
        r,
        Err(OidWriteError::Alloc(OidAllocError::TxnHeadroomExceeded))
    ));
    let r = oid_ddl::backfill_object_in_txn(&w, s.oid_allocator(), "", OidObjectKind::Role, "r");
    assert!(matches!(r, Err(OidWriteError::Catalog(_))));
    w.abort().expect("abort");
    assert_eq!(lookup(&s, OidObjectKind::Role, "r"), None);
}

#[test]
fn place_uses_the_tenants_schema_names_only() {
    let names: BTreeMap<u64, String> = [(9, "b".to_string()), (10, "a".to_string())].into();
    assert_eq!(place("#10.t", &names), Some(("a".into(), "t".into())));
    assert_eq!(place("t", &names), Some((String::new(), "t".into())));
    assert_eq!(place("#11.t", &names), None);
    assert_eq!(place("#x.t", &names), None);
    assert_eq!(place("#10", &names), None);
}

#[test]
fn worst_case_cost_covers_a_table_with_every_dependent() {
    // 親 1 + 行型 1 + 配列型 1 + PK 1 + UNIQUE・CHECK・FK 各 32 + 既定値 256。
    assert!(max_oids(OidObjectKind::Table) >= 3 + 1 + 96 + 256);
    assert!(max_oids(OidObjectKind::Table) <= OID_TXN_RESERVE);
}

#[test]
fn nothing_to_assign_on_an_empty_database() {
    let (_d, s) = open("backfill-empty");
    let creations = s.write_txn_creations();
    let sum = assign_missing_oids(&s).expect("assign");
    assert_eq!(sum, OidBackfillSummary::default());
    assert_eq!(s.write_txn_creations(), creations);
}

#[test]
fn schema_batch_skips_foreign_and_vanished_ids() {
    let (_d, s) = open("backfill-schema-alive");
    for (tenant, name) in [(A, "mine"), ("b", "theirs")] {
        s.create_schema(tenant, name, false).expect("schema");
    }
    let mine = s.schema_id(A, "mine").expect("id").expect("some");
    let theirs = s.schema_id("b", "theirs").expect("id").expect("some");
    let batch: Vec<Candidate> = [mine, theirs, theirs + 100]
        .into_iter()
        .map(|id| Candidate {
            order: (String::new(), 0, String::new()),
            kind: OidObjectKind::Schema,
            key: oid_ddl::schema_ledger_key(id).expect("key"),
        })
        .collect();
    let n = run_batch(&s, A, &batch, 3, &mut |_, _| false, 0).expect("batch");
    assert_eq!(n, Some(1));
    for (id, present) in [(mine, true), (theirs, false), (theirs + 100, false)] {
        let key = oid_ddl::schema_ledger_key(id).expect("key");
        assert_eq!(
            lookup(&s, OidObjectKind::Schema, &key).is_some(),
            present,
            "{id}"
        );
    }
}
