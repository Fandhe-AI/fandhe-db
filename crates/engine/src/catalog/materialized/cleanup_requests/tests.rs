//! 掃除要求（Issue #3946・TABLE-42 のポインタ）の Storage 水準の単体テスト。
//!
//! 値・鍵の形式、書く部品の拒否（現行・未来の世代・世代 0）と冪等性、ROLLBACK・savepoint、列挙の再開位置、
//! 3 テナントの実体を持つ世代でも要求が 1 件で済むこと、整合検査が要求のある世代を孤児にしないことを固定する。

use super::*;
use crate::catalog::materialized::lineage::store_lineage_in_txn;
use crate::catalog::materialized::materialization_marks::stamp_pending_mark_in_txn;
use crate::catalog::materialized::test_support::{lineage_of, put_entity_raw};
use crate::catalog::materialized::{ContextKey, MaterializedViewDef, MATERIALIZED_VIEWS_TABLE};
use crate::catalog::{ColumnDef, ColumnType, Storage, TableSchema};
use crate::datetime::SessionTimeZone;
use crate::policy::PolicyContext;
use crate::row_codec::Value;
use crate::storage::{FindingKind, IntegrityOptions, Visibility};
use crate::test_util::temp_db::{unique_db_path, CleanupGuard};
use redb::ReadableDatabase;

fn open(label: &str) -> (CleanupGuard, Storage) {
    let path = unique_db_path(label);
    let guard = CleanupGuard(path.clone());
    let s = Storage::open(&path).expect("open");
    prepare(&s);
    (guard, s)
}

fn prepare(s: &Storage) {
    s.create_table(&TableSchema::new(
        "base",
        vec![ColumnDef::new("a", ColumnType::Text, true)],
    ))
    .expect("base");
    create_mv(s);
}

fn create_mv(s: &Storage) {
    s.create_materialized_view(&MaterializedViewDef {
        name: "mv".to_string(),
        base_relations: vec!["base".to_string()],
        body_sql: "SELECT a FROM base".to_string(),
        column_aliases: Vec::new(),
        columns: vec![ColumnDef::new("a", ColumnType::Text, true)],
        populated: false,
    })
    .expect("mv");
}

fn txn_commit(s: &Storage, f: impl FnOnce(&redb::WriteTransaction)) {
    let txn = s.begin_write_txn().expect("txn");
    f(&txn);
    crate::recovery::commit_boundary::commit(txn).expect("commit");
}

/// 定義を DROP 経路を通さず生で消す（実体・印を残したまま「掃除待ち」の状態を作る）。
fn remove_definition_raw(txn: &redb::WriteTransaction) {
    let mut t = txn
        .open_table_logged(MATERIALIZED_VIEWS_TABLE)
        .expect("table");
    t.remove("mv").expect("remove");
}

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("ctx")
}

fn tokyo() -> SessionTimeZone {
    SessionTimeZone::parse_setting("Asia/Tokyo").expect("tz")
}

type RawRow = (String, Vec<u8>, Vec<u8>);

fn raw(s: &Storage) -> Option<Vec<RawRow>> {
    let rt = s.db().begin_read().expect("read");
    let t = match redb::ReadTransaction::open_table(&rt, CLEANUP_REQUESTS_TABLE) {
        Ok(t) => t,
        Err(redb::TableError::TableDoesNotExist(_)) => return None,
        Err(e) => panic!("{e}"),
    };
    let rows = t
        .iter()
        .expect("iter")
        .map(|r| {
            let (k, v) = r.expect("row");
            let (n, c) = k.value();
            (n.to_string(), c.to_vec(), v.value().to_vec())
        })
        .collect();
    Some(rows)
}

fn put_raw(s: &Storage, name: &str, part: &[u8], value: &[u8]) {
    let w = s.db().begin_write().expect("write");
    {
        let mut t = w.open_table(CLEANUP_REQUESTS_TABLE).expect("table");
        t.insert((name, part), value).expect("insert");
    }
    w.commit().expect("commit");
}

fn verify(s: &Storage) -> crate::storage::IntegrityReport {
    s.verify_integrity(&IntegrityOptions::default())
        .expect("verify")
}

fn list_all(s: &Storage, limit: usize) -> Vec<ListedRequest> {
    let rt = s.db().begin_read().expect("read");
    let mut out = Vec::new();
    let mut after: Option<RequestCursor> = None;
    loop {
        let page = list_cleanup_requests_page_in(&rt, after.as_ref(), limit).expect("page");
        assert!(page.entries.len() <= limit.min(MAX_REQUEST_PAGE));
        out.extend(page.entries);
        match page.next {
            Some(n) => after = Some(n),
            None => return out,
        }
    }
}

#[test]
fn value_codec_roundtrips_and_rejects_corruption() {
    let p = CleanupProgress(vec![1, 2, 3]);
    assert_eq!(decode_request(&encode_request(&p)).expect("decode"), p);
    assert_eq!(
        decode_request(&encode_request(&CleanupProgress::default())).expect("decode"),
        CleanupProgress::default()
    );
    for bad in [vec![], vec![2u8], vec![0u8, 1]] {
        assert!(matches!(
            decode_request(&bad),
            Err(CatalogError::CorruptSchema(m)) if m == "matview cleanup request is corrupt"
        ));
    }
    let mut too_long = vec![REQUEST_FORMAT_VERSION];
    too_long.extend(std::iter::repeat_n(0u8, MAX_PROGRESS_LEN + 1));
    assert!(decode_request(&too_long).is_err());
    too_long.pop();
    assert!(decode_request(&too_long).is_ok());
    assert_eq!(decode_key("mv", &1u64.to_be_bytes()), Some(1));
    assert_eq!(decode_key("mv", &0u64.to_be_bytes()), None);
    assert_eq!(decode_key("mv", &[0u8; 7]), None);
    assert_eq!(decode_key("", &1u64.to_be_bytes()), None);
    assert!(1u64.to_be_bytes() < 256u64.to_be_bytes());
}

#[test]
fn record_writes_one_request_after_definition_removal_and_rejects_live_generations() {
    let (_g, s) = open("cleanup-record");
    let g = lineage_of(&s, "mv").generation;
    // 定義が現行の世代・未来の世代・世代 0 は拒否し、表も作らない。
    for bad in [g, g + 1, 0] {
        let txn = s.begin_write_txn().expect("txn");
        assert!(record_cleanup_request_in_txn(&txn, "mv", bad).is_err());
        drop(txn);
    }
    assert!(raw(&s).is_none());
    let txn = s.begin_write_txn().expect("txn");
    assert!(record_cleanup_request_in_txn(&txn, "", g).is_err());
    assert!(record_cleanup_request_in_txn(&txn, &"x".repeat(MAX_KEY_NAME_LEN + 1), g).is_err());
    drop(txn);
    assert!(raw(&s).is_none());
    txn_commit(&s, |t| {
        remove_definition_raw(t);
        record_cleanup_request_in_txn(t, "mv", g).expect("record");
    });
    let rows = raw(&s).expect("table");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].1, g.to_be_bytes().to_vec());
}

#[test]
fn record_is_idempotent_keeps_progress_and_replaces_corrupt_value() {
    let (_g, s) = open("cleanup-idem");
    // 名前の定義が無ければ任意の世代を書ける。
    txn_commit(&s, |t| {
        record_cleanup_request_in_txn(t, "gone", 3).expect("record");
    });
    put_raw(
        &s,
        "gone",
        &3u64.to_be_bytes(),
        &[REQUEST_FORMAT_VERSION, 7, 7],
    );
    txn_commit(&s, |t| {
        record_cleanup_request_in_txn(t, "gone", 3).expect("again");
    });
    assert_eq!(raw(&s).expect("t").len(), 1);
    let rt = s.db().begin_read().expect("read");
    assert_eq!(
        read_cleanup_request_in(&rt, "gone", 3)
            .expect("read")
            .expect("some"),
        CleanupProgress(vec![7, 7])
    );
    drop(rt);
    put_raw(&s, "gone", &3u64.to_be_bytes(), &[9, 9]);
    txn_commit(&s, |t| {
        record_cleanup_request_in_txn(t, "gone", 3).expect("replace");
    });
    let rt = s.db().begin_read().expect("read");
    assert_eq!(
        read_cleanup_request_in(&rt, "gone", 3)
            .expect("read")
            .expect("some"),
        CleanupProgress::default()
    );
}

#[test]
fn long_schema_qualified_keys_are_recorded_covered_and_listed() {
    let (_g, s) = open("cleanup-long-key");
    let name = format!("#{}.{}", u64::MAX, "y".repeat(MAX_IDENTIFIER_LEN));
    assert!(name.len() > MAX_IDENTIFIER_LEN && name.len() <= MAX_KEY_NAME_LEN);
    txn_commit(&s, |t| {
        record_cleanup_request_in_txn(t, &name, 3).expect("record");
    });
    let rt = s.db().begin_read().expect("read");
    assert!(cleanup_request_covers_in(&rt, &name, 3).expect("covers"));
    assert!(read_cleanup_request_in(&rt, &name, 3)
        .expect("read")
        .is_some());
    drop(rt);
    let listed = list_all(&s, 10);
    assert!(listed
        .iter()
        .any(|e| matches!(e, ListedRequest::Valid { name: n, generation: 3, .. } if *n == name)));
}

#[test]
fn reads_do_not_create_the_table_and_missing_is_none() {
    let (_g, s) = open("cleanup-read");
    let rt = s.db().begin_read().expect("read");
    assert!(read_cleanup_request_in(&rt, "mv", 1)
        .expect("read")
        .is_none());
    assert!(!cleanup_request_covers_in(&rt, "mv", 1).expect("covers"));
    assert!(read_cleanup_request_in(&rt, "mv", 0).is_err());
    assert!(list_cleanup_requests_page_in(&rt, None, 10)
        .expect("list")
        .entries
        .is_empty());
    assert!(list_cleanup_requests_page_in(&rt, None, 0).is_err());
    drop(rt);
    assert!(raw(&s).is_none());
    put_raw(&s, "mv", &5u64.to_be_bytes(), &[9]);
    let rt = s.db().begin_read().expect("read");
    assert!(matches!(
        read_cleanup_request_in(&rt, "mv", 5),
        Err(CatalogError::CorruptSchema(_))
    ));
    // 壊れた要求は覆いにならない。
    assert!(!cleanup_request_covers_in(&rt, "mv", 5).expect("covers"));
}

#[test]
fn rollback_and_savepoint_restore_leave_nothing() {
    let (_g, s) = open("cleanup-rollback");
    let txn = s.begin_write_txn().expect("txn");
    record_cleanup_request_in_txn(&txn, "gone", 4).expect("record");
    drop(txn);
    assert!(raw(&s).is_none());
    let mut w = s.db().begin_write().expect("w");
    let sp = w.ephemeral_savepoint().expect("savepoint");
    record_cleanup_request_in_txn(&w, "gone", 4).expect("record");
    w.restore_savepoint(&sp).expect("restore");
    w.commit().expect("commit");
    assert!(raw(&s).is_none());
}

#[test]
fn listing_pages_without_gaps_and_continues_past_undecodable_entries() {
    let (_g, s) = open("cleanup-list");
    let mut expected = 0usize;
    txn_commit(&s, |t| {
        for name in ["a", "b", "c"] {
            for g in 1..=3u64 {
                record_cleanup_request_in_txn(t, name, g).expect("record");
                expected += 1;
            }
        }
    });
    put_raw(&s, "b", &[1, 2, 3], &[REQUEST_FORMAT_VERSION]);
    put_raw(&s, "b", &0u64.to_be_bytes(), &[REQUEST_FORMAT_VERSION]);
    put_raw(&s, "d", &9u64.to_be_bytes(), &[0]);
    expected += 3;
    for limit in [1, 2, 4, 1000] {
        let all = list_all(&s, limit);
        assert_eq!(all.len(), expected, "limit {limit}");
        let valid: Vec<(String, u64)> = all
            .iter()
            .filter_map(|e| match e {
                ListedRequest::Valid {
                    name, generation, ..
                } => Some((name.clone(), *generation)),
                ListedRequest::Undecodable => None,
            })
            .collect();
        assert_eq!(valid.len(), 9);
        let mut sorted = valid.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(sorted, valid, "ordered and unique");
        assert_eq!(
            all.iter()
                .filter(|e| matches!(e, ListedRequest::Undecodable))
                .count(),
            3
        );
    }
}

#[test]
fn listing_pages_past_the_page_cap() {
    let (_g, s) = open("cleanup-cap");
    txn_commit(&s, |t| {
        for g in 1..=(MAX_REQUEST_PAGE as u64 + 20) {
            record_cleanup_request_in_txn(t, "gone", g).expect("record");
        }
    });
    let rt = s.db().begin_read().expect("read");
    let first = list_cleanup_requests_page_in(&rt, None, usize::MAX).expect("page");
    assert_eq!(first.entries.len(), MAX_REQUEST_PAGE);
    let next = first.next.expect("more");
    let rest = list_cleanup_requests_page_in(&rt, Some(&next), usize::MAX).expect("page");
    assert_eq!(rest.entries.len(), 20);
    assert!(rest.next.is_none());
}

/// 3 テナントの実体・印を持つ世代でも、要求は 1 件で済み、整合検査は孤児を報告しない。
#[test]
fn three_tenants_need_one_request_and_integrity_reports_no_orphans() {
    let (_g, s) = open("cleanup-tenants");
    let lin = lineage_of(&s, "mv");
    let tz = tokyo();
    for t in ["alice", "bob", "carol"] {
        let c = ctx(t);
        put_entity_raw(
            &s,
            "mv",
            lin.generation,
            lin.version,
            &c,
            &[vec![Value::Text(t.into())]],
        );
        txn_commit(&s, |w| {
            stamp_pending_mark_in_txn(w, "mv", lin, &ContextKey::from_context(&c), &tz)
                .expect("stamp");
        });
    }
    // 要求が無ければ、定義の削除後の実体・印は孤児。
    txn_commit(&s, remove_definition_raw);
    let before = verify(&s);
    assert_eq!(before.total(FindingKind::OrphanRowStore), 1);
    assert_eq!(before.total(FindingKind::MaterializationMarkOrphan), 3);
    txn_commit(&s, |w| {
        record_cleanup_request_in_txn(w, "mv", lin.generation).expect("record");
    });
    assert_eq!(list_all(&s, 10).len(), 1);
    let report = verify(&s);
    assert_eq!(report.total(FindingKind::OrphanRowStore), 0);
    assert_eq!(report.total(FindingKind::MaterializationMarkOrphan), 0);
    assert_eq!(report.total(FindingKind::MatviewCleanupPending), 1);
    assert!(report.is_consistent());
    let text = format!("{:?}", report.findings);
    for t in ["alice", "bob", "carol"] {
        assert!(!text.contains(t));
    }
    assert!(text.contains(CLEANUP_REQUESTS_TABLE_NAME));
}

/// 同名で再作成（新しい世代）した後も、旧世代の行表は要求があれば孤児にならず、無ければ孤児になる。
#[test]
fn recreated_definition_keeps_old_generation_covered_only_with_a_request() {
    let (_g, s) = open("cleanup-recreate");
    let old = lineage_of(&s, "mv");
    put_entity_raw(&s, "mv", old.generation, old.version, &ctx("alice"), &[]);
    txn_commit(&s, remove_definition_raw);
    create_mv(&s);
    let new = lineage_of(&s, "mv");
    assert!(new.generation > old.generation);
    assert_eq!(verify(&s).total(FindingKind::OrphanRowStore), 1);
    txn_commit(&s, |w| {
        record_cleanup_request_in_txn(w, "mv", old.generation).expect("record");
    });
    let report = verify(&s);
    assert_eq!(report.total(FindingKind::OrphanRowStore), 0);
    assert!(report.is_consistent());
    // 現行の世代の要求は書けない。
    let txn = s.begin_write_txn().expect("txn");
    assert!(record_cleanup_request_in_txn(&txn, "mv", new.generation).is_err());
}

/// `WITH NO DATA` 相当（世代を進め、同じ txn で旧世代を要求にする）で、旧世代の行表・印は報告されない。
#[test]
fn advancing_the_generation_with_a_request_covers_old_rows_and_marks() {
    let (_g, s) = open("cleanup-advance");
    let old = lineage_of(&s, "mv");
    put_entity_raw(&s, "mv", old.generation, old.version, &ctx("alice"), &[]);
    txn_commit(&s, |w| {
        stamp_pending_mark_in_txn(
            w,
            "mv",
            old,
            &ContextKey::from_context(&ctx("alice")),
            &tokyo(),
        )
        .expect("stamp");
    });
    txn_commit(&s, |w| {
        let g = crate::catalog::materialized::lineage::stamp_matview_generation_in_txn(w)
            .expect("stamp gen");
        store_lineage_in_txn(
            w,
            "mv",
            crate::catalog::materialized::lineage::MatviewLineage {
                generation: g,
                version: 1,
            },
        )
        .expect("store");
        record_cleanup_request_in_txn(w, "mv", old.generation).expect("record");
    });
    let report = verify(&s);
    assert_eq!(report.total(FindingKind::OrphanRowStore), 0);
    assert_eq!(report.total(FindingKind::MaterializationMarkOrphan), 0);
    assert_eq!(report.total(FindingKind::MatviewCleanupPending), 1);
    assert!(report.is_consistent());
}

#[test]
fn change_log_enabled_db_accepts_the_requests_table() {
    let path = unique_db_path("cleanup-change-log");
    let _g = CleanupGuard(path.clone());
    let mut s = Storage::open(&path).expect("open");
    s.enable_change_log().expect("enable");
    prepare(&s);
    txn_commit(&s, |w| {
        record_cleanup_request_in_txn(w, "gone", 2).expect("record");
    });
    assert_eq!(raw(&s).expect("table").len(), 1);
    assert!(verify(&s).is_consistent());
}
