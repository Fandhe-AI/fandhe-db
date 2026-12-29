//! matview 定義の世代・版（Issue #3936・TABLE-42 のポインタ）の Storage 水準の単体テスト。
//!
//! 払い出し（1 始まり・溢れ・再利用しない）、形式 v1・v2 の decode、`store_populated_in_txn` の固定位置、
//! 指紋・同一性が世代・版で変わらないこと、ROLLBACK・commit 前の破棄で定義が残らないことを固定する。

use super::*;
use crate::catalog::materialized::{
    create_materialized_view_in_txn, decode_materialized_view_def, encode_materialized_view_def,
    store_populated_in_txn, validate_encode_def_v1_layout, MaterializedViewDef,
};
use crate::catalog::privilege::{relation_definition_fingerprint_in_txn, relation_identity_in_txn};
use crate::catalog::{ColumnDef, ColumnType, DropBehavior, Storage, TableSchema};
use crate::test_util::temp_db::{unique_db_path, CleanupGuard};
use redb::{ReadableDatabase, TableHandle};

fn open(label: &str) -> (CleanupGuard, Storage) {
    let path = unique_db_path(label);
    let guard = CleanupGuard(path.clone());
    let s = Storage::open(&path).expect("open");
    s.create_table(&TableSchema::new(
        "base",
        vec![ColumnDef::new("a", ColumnType::Text, true)],
    ))
    .expect("base");
    (guard, s)
}

fn def(name: &str) -> MaterializedViewDef {
    MaterializedViewDef {
        name: name.to_string(),
        base_relations: vec!["base".to_string()],
        body_sql: "SELECT a FROM base".to_string(),
        column_aliases: Vec::new(),
        columns: vec![ColumnDef::new("a", ColumnType::Text, true)],
        populated: false,
    }
}

fn lineage_of(s: &Storage, name: &str) -> MatviewLineage {
    let rt = s.db().begin_read().expect("read");
    read_lineage_in(&rt, name)
        .expect("read lineage")
        .expect("definition")
}

fn raw(s: &Storage, name: &str) -> Vec<u8> {
    let rt = s.db().begin_read().expect("read");
    let t = redb::ReadTransaction::open_table(&rt, MATERIALIZED_VIEWS_TABLE).expect("table");
    let v = t.get(name).expect("get").expect("row");
    let bytes = v.value().to_vec();
    bytes
}

fn put_raw(s: &Storage, name: &str, bytes: &[u8]) {
    let w = s.db().begin_write().expect("write");
    {
        let mut t = w.open_table(MATERIALIZED_VIEWS_TABLE).expect("table");
        t.insert(name, bytes).expect("insert");
    }
    w.commit().expect("commit");
}

fn counter_table_exists(s: &Storage) -> bool {
    let rt = s.db().begin_read().expect("read");
    let found = rt
        .list_tables()
        .expect("list")
        .any(|t| t.name() == MATVIEW_GENERATION_COUNTER_TABLE.name());
    found
}

fn set_counter(s: &Storage, value: u64) {
    let w = s.db().begin_write().expect("write");
    {
        let mut t = w
            .open_table(MATVIEW_GENERATION_COUNTER_TABLE)
            .expect("table");
        t.insert(COUNTER_KEY, value).expect("insert");
    }
    w.commit().expect("commit");
}

/// 手で組んだ v1 の blob（世代・版を持たない旧形式）。
fn v1_bytes(d: &MaterializedViewDef) -> Vec<u8> {
    validate_encode_def_v1_layout(d).expect("v1")
}

#[test]
fn first_creates_get_generation_one_two_and_version_one() {
    let (_g, s) = open("lineage-seq");
    assert!(
        !counter_table_exists(&s),
        "lazy: no counter before a matview"
    );
    s.create_materialized_view(&def("m1")).expect("m1");
    s.create_materialized_view(&def("m2")).expect("m2");
    assert_eq!(
        lineage_of(&s, "m1"),
        MatviewLineage {
            generation: 1,
            version: 1
        }
    );
    assert_eq!(
        lineage_of(&s, "m2"),
        MatviewLineage {
            generation: 2,
            version: 1
        }
    );
    assert_eq!(raw(&s, "m1").first(), Some(&FORMAT_V2));
}

#[test]
fn tables_and_views_do_not_touch_the_generation_counter() {
    let (_g, s) = open("lineage-no-touch");
    s.create_view("v", "base", "SELECT a FROM base")
        .expect("view");
    assert!(!counter_table_exists(&s));
}

#[test]
fn rejected_creates_do_not_create_the_counter_table() {
    let (_g, s) = open("lineage-rejected");
    // 名前の衝突・参照先の欠落は払い出しの前に失敗する。
    assert!(matches!(
        s.create_materialized_view(&def("base")),
        Err(CatalogError::TableAlreadyExists(_))
    ));
    let mut missing = def("m");
    missing.base_relations = vec!["nope".to_string()];
    assert!(matches!(
        s.create_materialized_view(&missing),
        Err(CatalogError::TableNotFound(_))
    ));
    assert!(!counter_table_exists(&s));
}

#[test]
fn matview_generation_is_independent_of_relation_revision() {
    let (_g, s) = open("lineage-vs-revision");
    s.create_materialized_view(&def("m1")).expect("m1");
    let rt = s.db().begin_read().expect("read");
    let rev = crate::catalog::relation_revision::relation_revision_in_txn(&rt, "m1").expect("rev");
    // `base` の作成で 1、m1 の作成で 2。世代のカウンタとは別の値で、別のカウンタを進める。
    assert_eq!(rev, 2);
    assert_eq!(lineage_of(&s, "m1").generation, 1);
}

#[test]
fn counter_overflow_fails_the_create_and_leaves_no_definition() {
    let (_g, s) = open("lineage-overflow");
    set_counter(&s, u64::MAX);
    assert!(matches!(
        s.create_materialized_view(&def("m")),
        Err(CatalogError::TableGenerationCounterOverflow)
    ));
    assert!(s.materialized_view_definition("m").expect("def").is_none());
}

#[test]
fn recreate_after_drop_gets_a_larger_generation() {
    let (_g, s) = open("lineage-recreate");
    s.create_materialized_view(&def("m")).expect("create");
    let g1 = lineage_of(&s, "m").generation;
    s.drop_materialized_views(&["m".to_string()], false, DropBehavior::Restrict)
        .expect("drop");
    s.create_materialized_view(&def("m")).expect("recreate");
    assert!(lineage_of(&s, "m").generation > g1);
}

#[test]
fn uncommitted_create_leaves_no_definition_and_later_generations_do_not_overlap() {
    let (_g, s) = open("lineage-rollback");
    s.create_materialized_view(&def("kept")).expect("kept");
    {
        let w = s.db().begin_write().expect("write");
        create_materialized_view_in_txn(&w, &def("lost"), None, 10).expect("create in txn");
        // commit せずに破棄する（ROLLBACK・commit 前のクラッシュに相当）。
        drop(w);
    }
    assert!(s
        .materialized_view_definition("lost")
        .expect("def")
        .is_none());
    s.create_materialized_view(&def("next")).expect("next");
    let kept = lineage_of(&s, "kept");
    let next = lineage_of(&s, "next");
    assert_ne!(kept.generation, next.generation);
}

#[test]
fn every_create_path_stores_v2_with_version_one() {
    let (_g, s) = open("lineage-paths");
    s.create_materialized_view(&def("p0")).expect("storage");
    {
        let w = s.db().begin_write().expect("write");
        let mut d = def("p1");
        d.populated = false;
        create_materialized_view_in_txn(&w, &d, Some(&[]), 10).expect("with data");
        w.commit().expect("commit");
    }
    {
        let w = s.db().begin_write().expect("write");
        crate::catalog::materialized::begin_streamed_create_in_txn(
            &w,
            &def("p2"),
            Default::default(),
        )
        .expect("streamed no data");
        let mut d = def("p3");
        d.populated = true;
        crate::catalog::materialized::begin_streamed_create_in_txn(&w, &d, Default::default())
            .expect("streamed with data");
        w.commit().expect("commit");
    }
    for name in ["p0", "p1", "p2", "p3"] {
        assert_eq!(raw(&s, name).first(), Some(&FORMAT_V2), "{name}");
        let l = lineage_of(&s, name);
        assert!(l.generation >= 1, "{name}");
        assert_eq!(l.version, 1, "{name}");
    }
}

#[test]
fn v2_round_trips_and_v1_reads_as_unattributed() {
    let d = def("m");
    let lin = MatviewLineage {
        generation: 9,
        version: 4,
    };
    let v2 = encode_materialized_view_def(&d, lin).expect("encode");
    assert_eq!(decode_materialized_view_def("m", &v2).expect("decode"), d);
    assert_eq!(lineage_of_bytes(&v2).expect("lineage"), lin);

    let v1 = v1_bytes(&d);
    assert_eq!(decode_materialized_view_def("m", &v1).expect("decode"), d);
    assert_eq!(
        lineage_of_bytes(&v1).expect("lineage"),
        MatviewLineage {
            generation: 0,
            version: 0
        }
    );
}

#[test]
fn invalid_headers_are_corrupt_without_echoing_values() {
    let d = def("m");
    let lin = MatviewLineage {
        generation: 123_456_789,
        version: 987_654_321,
    };
    let v2 = encode_materialized_view_def(&d, lin).expect("encode");
    let mut zero_gen = v2.clone();
    zero_gen[2..10].copy_from_slice(&0u64.to_le_bytes());
    let mut zero_ver = v2.clone();
    zero_ver[10..18].copy_from_slice(&0u64.to_le_bytes());
    let mut unknown = v2.clone();
    unknown[0] = 3;
    for bad in [
        zero_gen,
        zero_ver,
        unknown,
        v2[..10].to_vec(),
        v2[..17].to_vec(),
    ] {
        match decode_materialized_view_def("m", &bad) {
            Err(CatalogError::CorruptSchema(msg)) => {
                assert!(!msg.contains("123456789") && !msg.contains("987654321"));
            }
            other => panic!("expected CorruptSchema, got {other:?}"),
        }
    }
    // 払い出しの不変条件（0 は予約値）は符号化側でも拒否する。
    assert!(encode_materialized_view_def(
        &d,
        MatviewLineage {
            generation: 0,
            version: 1
        }
    )
    .is_err());
}

#[test]
fn store_populated_flips_only_index_one_and_keeps_the_format() {
    let (_g, s) = open("lineage-store-populated");
    // v2。
    s.create_materialized_view(&def("m2")).expect("m2");
    let before = raw(&s, "m2");
    let w = s.db().begin_write().expect("write");
    store_populated_in_txn(&w, "m2", true).expect("store");
    w.commit().expect("commit");
    let after = raw(&s, "m2");
    assert_eq!(after[1], 1);
    assert_eq!(before[0], after[0]);
    assert_eq!(before[2..], after[2..], "lineage and body are kept");
    // v1（旧形式のまま残る。v2 へ勝手に上げない）。
    put_raw(&s, "m2", &v1_bytes(&def("m2")));
    let v1_before = raw(&s, "m2");
    let w = s.db().begin_write().expect("write");
    store_populated_in_txn(&w, "m2", true).expect("store v1");
    w.commit().expect("commit");
    let v1_after = raw(&s, "m2");
    assert_eq!(v1_after[0], FORMAT_V1);
    assert_eq!(v1_after[1], 1);
    assert_eq!(v1_before[2..], v1_after[2..]);
    // 未知の形式は拒否される。
    let mut unknown = v1_before.clone();
    unknown[0] = 9;
    put_raw(&s, "m2", &unknown);
    let w = s.db().begin_write().expect("write");
    assert!(matches!(
        store_populated_in_txn(&w, "m2", true),
        Err(CatalogError::CorruptSchema(_))
    ));
}

#[test]
fn v1_layout_mapping_matches_the_v1_encoding_and_is_bounded() {
    let d = def("m");
    let v1 = v1_bytes(&d);
    let v2 = encode_materialized_view_def(
        &d,
        MatviewLineage {
            generation: 5,
            version: 3,
        },
    )
    .expect("encode");
    assert_eq!(
        to_v1_layout_within_budget(&v2, usize::MAX).expect("map"),
        v1
    );
    assert_eq!(
        to_v1_layout_within_budget(&v1, usize::MAX).expect("map"),
        v1
    );
    assert!(matches!(
        to_v1_layout_within_budget(&v2[..10], usize::MAX),
        Err(CatalogError::CorruptSchema(_))
    ));
    // 未知の形式はそのまま複製する（復号する閉包側が拒否する）。
    assert_eq!(
        to_v1_layout_within_budget(&[9, 1, 2], usize::MAX).expect("as is"),
        vec![9, 1, 2]
    );
    assert!(matches!(
        to_v1_layout_within_budget(&v2, v1.len() - 1),
        Err(CatalogError::ViewLimitExceeded(_))
    ));
    assert!(to_v1_layout_within_budget(&v2, v1.len()).is_ok());
}

#[test]
fn v1_layout_mapping_rejects_out_of_range_v2_lineage() {
    let v2 = encode_materialized_view_def(
        &def("m"),
        MatviewLineage {
            generation: 5,
            version: 3,
        },
    )
    .expect("encode");
    // 世代・版のどちらが 0 でも v1 へ写さず拒否する（指紋の一致で破損を見逃さない）。
    for start in [V1_HEADER_LEN, V1_HEADER_LEN + 8] {
        let mut broken = v2.clone();
        for b in &mut broken[start..start + 8] {
            *b = 0;
        }
        assert!(matches!(
            to_v1_layout_within_budget(&broken, usize::MAX),
            Err(CatalogError::CorruptSchema(_))
        ));
    }
}

#[test]
fn lineage_changes_and_refresh_keep_fingerprint_identity_and_revision() {
    let (_g, s) = open("lineage-fingerprint");
    s.create_materialized_view(&def("m")).expect("m");
    let snap = |s: &Storage| {
        let rt = s.db().begin_read().expect("read");
        (
            relation_definition_fingerprint_in_txn(&rt, &["m".to_string()]).expect("fp"),
            relation_identity_in_txn(&rt, "m").expect("identity"),
            crate::catalog::relation_revision::relation_revision_in_txn(&rt, "m").expect("rev"),
        )
    };
    let before = snap(&s);
    let lin = lineage_of(&s, "m");
    // 記憶層の全置換は世代・版を進めない（SQL の REFRESH WITH DATA の版の更新〔#3943〕は
    // `core::matview_refresh_boundary_tests` が固定する。WITH NO DATA の世代の更新は #3948）。
    s.replace_materialized_view_entities("m", &[], 10)
        .expect("refresh");
    assert_eq!(lineage_of(&s, "m"), lin);
    let refreshed = snap(&s);
    assert_eq!(before.0, refreshed.0);
    assert_eq!(before.2, refreshed.2);
    s.clear_materialized_view_entities("m").expect("clear");
    assert_eq!(snap(&s), before);
    // 世代・版を固定位置で進めても、指紋・同一性・版は変わらない。
    let w = s.db().begin_write().expect("write");
    store_lineage_in_txn(
        &w,
        "m",
        MatviewLineage {
            generation: lin.generation + 10,
            version: lin.version + 5,
        },
    )
    .expect("advance");
    w.commit().expect("commit");
    assert_ne!(lineage_of(&s, "m"), lin);
    assert_eq!(snap(&s), before);
    // v2 から v1 への書き換え（#3938 の移行の逆）でも同じ。
    put_raw(&s, "m", &v1_bytes(&def("m")));
    assert_eq!(snap(&s), before);
}

#[test]
fn store_lineage_rejects_v1_missing_and_out_of_range() {
    let (_g, s) = open("lineage-store-reject");
    s.create_materialized_view(&def("m")).expect("m");
    let w = s.db().begin_write().expect("write");
    assert!(matches!(
        store_lineage_in_txn(
            &w,
            "nope",
            MatviewLineage {
                generation: 1,
                version: 1
            }
        ),
        Err(CatalogError::ViewNotFound(_))
    ));
    assert!(store_lineage_in_txn(
        &w,
        "m",
        MatviewLineage {
            generation: 0,
            version: 1
        }
    )
    .is_err());
    drop(w);
    put_raw(&s, "m", &v1_bytes(&def("m")));
    let w = s.db().begin_write().expect("write");
    assert!(store_lineage_in_txn(
        &w,
        "m",
        MatviewLineage {
            generation: 1,
            version: 1
        }
    )
    .is_err());
}

#[test]
fn logical_dump_and_integrity_accept_the_counter_table() {
    let (_g, s) = open("lineage-dump-integrity");
    s.create_materialized_view(&def("m")).expect("m");
    assert!(counter_table_exists(&s));
    let report = s
        .verify_integrity(&crate::storage::integrity::IntegrityOptions::default())
        .expect("integrity");
    assert!(report.is_consistent());
}
