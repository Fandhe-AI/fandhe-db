//! `catalog::oid_ledger` の単体テスト（Issue #4374）。
//!
//! 往復・入力検証・復号の fail-closed・スコープの閉じ込め・遅延作成と、既存の経路（savepoint・変更ログ・
//! レプリケーション・整合検査）が 2 表を未知の形として拒否しないことを固定する。

use super::*;
use crate::catalog::Storage;
use crate::storage::integrity::{FindingKind, IntegrityOptions};
use crate::test_util::temp_db::TempDir;
use redb::ReadableDatabase;

const A: &str = "a";
const OID1: u32 = TENANT_OID_MIN;
const OID2: u32 = TENANT_OID_MIN + 1;

fn open(label: &str) -> (TempDir, Storage) {
    let dir = TempDir::new(label);
    let s = Storage::open(dir.db_path()).expect("open");
    (dir, s)
}

fn put(s: &Storage, scope: &str, kind: OidObjectKind, key: &str, oid: u32) -> Result<()> {
    let w = s.db().begin_write().expect("begin");
    insert_in_txn(&w, scope, kind, key, oid)?;
    w.commit().expect("commit");
    Ok(())
}

/// 生の行を書く（復号できない行・他スコープの行を置くため。変更ログの経路は通さない）。
type FwdRow<'a> = ((&'a str, u8, &'a str), &'a [u8]);
type RevRow<'a> = ((&'a str, u64), &'a [u8]);

fn raw_rows(s: &Storage, forward: &[FwdRow<'_>], reverse: &[RevRow<'_>]) {
    let w = s.db().begin_write().expect("begin");
    {
        #[allow(clippy::disallowed_methods)]
        let mut f = w.open_table(OID_LEDGER_FORWARD_TABLE).expect("fwd");
        for (k, v) in forward {
            f.insert(*k, *v).expect("insert");
        }
        #[allow(clippy::disallowed_methods)]
        let mut r = w.open_table(OID_LEDGER_REVERSE_TABLE).expect("rev");
        for (k, v) in reverse {
            r.insert(*k, *v).expect("insert");
        }
    }
    w.commit().expect("commit");
}

fn table_names(s: &Storage) -> Vec<String> {
    let w = s.db().begin_write().expect("begin");
    let names = w
        .list_tables()
        .expect("list")
        .map(|h| redb::TableHandle::name(&h).to_string())
        .collect();
    w.abort().expect("abort");
    names
}

fn has_ledger_tables(s: &Storage) -> bool {
    table_names(s).iter().any(|n| n.starts_with("oid_ledger_"))
}

fn is_corrupt<T: std::fmt::Debug>(r: Result<T>) -> bool {
    matches!(&r, Err(CatalogError::CorruptSchema(m)) if m == "invalid oid ledger record")
}

#[test]
fn round_trip_and_idempotent_reinsert() {
    let (_d, s) = open("oid-ledger-rt");
    put(&s, A, OidObjectKind::Table, "t", OID1).expect("insert");
    put(&s, A, OidObjectKind::Table, "t", OID1).expect("idempotent");
    let rt = s.db().begin_read().expect("read");
    assert_eq!(
        lookup_oid_in_txn(&rt, A, OidObjectKind::Table, "t").expect("fwd"),
        Some(OID1)
    );
    assert_eq!(
        lookup_object_in_txn(&rt, A, OID1).expect("rev"),
        Some((OidObjectKind::Table, "t".to_string()))
    );
    assert_eq!(
        lookup_oid_in_txn(&rt, A, OidObjectKind::View, "t").expect("fwd"),
        None
    );
}

#[test]
fn conflicting_insert_is_rejected_without_writing() {
    let (_d, s) = open("oid-ledger-conflict");
    put(&s, A, OidObjectKind::Table, "t", OID1).expect("insert");
    // 正引きが別の OID を指す。
    assert!(put(&s, A, OidObjectKind::Table, "t", OID2).is_err());
    // 逆引きが別の対象を指す。
    assert!(put(&s, A, OidObjectKind::Table, "u", OID1).is_err());
    let rt = s.db().begin_read().expect("read");
    assert_eq!(
        lookup_object_in_txn(&rt, A, OID1).expect("rev"),
        Some((OidObjectKind::Table, "t".to_string()))
    );
    assert_eq!(lookup_object_in_txn(&rt, A, OID2).expect("rev"), None);
    assert_eq!(
        lookup_oid_in_txn(&rt, A, OidObjectKind::Table, "u").expect("fwd"),
        None
    );
}

#[test]
fn input_validation() {
    let (_d, s) = open("oid-ledger-validate");
    for bad in [
        0,
        16_383,
        16_384,
        TENANT_OID_MIN - 1,
        TENANT_OID_MAX + 1,
        1 << 31,
        u32::MAX,
    ] {
        assert!(
            matches!(
                put(&s, A, OidObjectKind::Table, "t", bad),
                Err(CatalogError::Invalid(_))
            ),
            "{bad}"
        );
    }
    put(&s, A, OidObjectKind::Table, "lo", TENANT_OID_MIN).expect("min");
    put(&s, A, OidObjectKind::Table, "hi", TENANT_OID_MAX).expect("max");
    assert!(put(&s, A, OidObjectKind::Table, "", OID1).is_err());
    let long = "k".repeat(MAX_OBJECT_KEY_LEN + 1);
    assert!(put(&s, A, OidObjectKind::Table, &long, OID1).is_err());
    let max_key = "k".repeat(MAX_OBJECT_KEY_LEN);
    put(&s, A, OidObjectKind::Table, &max_key, OID1 + 9).expect("max key");
    assert!(put(&s, "", OidObjectKind::Table, "t", OID2).is_err());
    let rt = s.db().begin_read().expect("read");
    assert!(lookup_object_in_txn(&rt, "", OID1).is_err());
    assert!(scan_reverse_in_txn(&rt, A, 0, u32::MAX, MAX_REVERSE_SCAN + 1).is_err());
}

#[test]
fn corrupt_rows_fail_closed_without_leaking() {
    let (_d, s) = open("oid-ledger-corrupt");
    let ok_fwd = [1u8, 0, 0, 0, 0x40];
    raw_rows(
        &s,
        &[
            (("a", 2, "badver"), &[9u8, 0, 0, 0, 0x40]),
            (("a", 2, "badlen"), &[1u8, 0, 0, 0x40]),
            (("a", 2, "trail"), &[1u8, 0, 0, 0, 0x40, 0]),
            (("a", 2, "range"), &[1u8, 5, 0, 0, 0]),
            (("a", 2, "ok"), &ok_fwd),
        ],
        &[
            (("a", u64::from(OID1)), &[1u8, 99, b'x']),
            (("a", u64::from(OID2)), &[2u8, 2, b'x']),
            (("a", u64::from(OID2) + 1), &[1u8, 2, 0xff]),
            (("a", 5), &[1u8, 2, b'x']),
            (("a", u64::from(u32::MAX) + 1), &[1u8, 2, b'x']),
        ],
    );
    let rt = s.db().begin_read().expect("read");
    for key in ["badver", "badlen", "trail", "range"] {
        assert!(is_corrupt(lookup_oid_in_txn(
            &rt,
            A,
            OidObjectKind::Table,
            key
        )));
    }
    assert_eq!(
        lookup_oid_in_txn(&rt, A, OidObjectKind::Table, "ok").expect("ok"),
        Some(OID1)
    );
    assert!(is_corrupt(lookup_object_in_txn(&rt, A, OID1)));
    assert!(is_corrupt(lookup_object_in_txn(&rt, A, OID2)));
    assert!(is_corrupt(lookup_object_in_txn(&rt, A, OID2 + 1)));
    assert!(is_corrupt(lookup_object_in_txn(&rt, A, 5)));
    assert!(is_corrupt(scan_reverse_in_txn(&rt, A, 0, 10, 10)));
    assert!(is_corrupt(scan_reverse_in_txn(&rt, A, 0, u32::MAX, 10)));
}

/// 隣接するテナントの復号できない行を、スコープ `a` の走査・点引きが 1 件も読まないこと。
/// 読めば `CorruptSchema` になるので、成功は「読んでいない」ことの検証になる。
#[test]
fn scans_never_read_other_scopes() {
    let (_d, s) = open("oid-ledger-scope");
    put(&s, A, OidObjectKind::Table, "t1", OID1).expect("a1");
    put(&s, A, OidObjectKind::View, "v1", OID1 + 5).expect("a2");
    let junk: &[u8] = &[0xff, 0xff];
    let neighbours = ["", "`", "a\0", "ab", "b"];
    let mut fwd = Vec::new();
    let mut rev = Vec::new();
    for n in neighbours {
        if n.is_empty() {
            continue;
        }
        // 範囲の前・同じ OID・範囲の後ろに置く。
        for oid in [OID1 - 1, OID1, OID1 + 5, OID1 + 6, u32::MAX] {
            rev.push(((n, u64::from(oid)), junk));
        }
        fwd.push(((n, 2u8, "t1"), junk));
    }
    raw_rows(&s, &fwd, &rev);
    let rt = s.db().begin_read().expect("read");
    let all = scan_reverse_in_txn(&rt, A, 0, u32::MAX, 10).expect("scan");
    assert_eq!(
        all,
        vec![
            (OID1, OidObjectKind::Table, "t1".to_string()),
            (OID1 + 5, OidObjectKind::View, "v1".to_string()),
        ]
    );
    let part = scan_reverse_in_txn(&rt, A, OID1 + 1, OID1 + 5, 10).expect("scan");
    assert_eq!(part.len(), 1);
    assert_eq!(
        lookup_oid_in_txn(&rt, A, OidObjectKind::Table, "t1").expect("fwd"),
        Some(OID1)
    );
    assert!(scan_reverse_in_txn(&rt, A, OID1 + 5, OID1, 10)
        .expect("lo>hi")
        .is_empty());
    // 件数の上限は切り詰めず拒否する。
    assert!(scan_reverse_in_txn(&rt, A, 0, u32::MAX, 1).is_err());
    assert_eq!(
        scan_reverse_in_txn(&rt, A, 0, u32::MAX, 2)
            .expect("exact")
            .len(),
        2
    );
}

#[test]
fn lazy_creation_and_reads_never_create_tables() {
    let (_d, s) = open("oid-ledger-lazy");
    assert!(!has_ledger_tables(&s));
    let rt = s.db().begin_read().expect("read");
    assert_eq!(
        lookup_oid_in_txn(&rt, A, OidObjectKind::Table, "t").expect("fwd"),
        None
    );
    assert_eq!(lookup_object_in_txn(&rt, A, OID1).expect("rev"), None);
    assert!(scan_reverse_in_txn(&rt, A, 0, u32::MAX, 10)
        .expect("scan")
        .is_empty());
    drop(rt);
    let w = s.db().begin_write().expect("begin");
    let before = w.list_tables().expect("list").count();
    assert_eq!(
        lookup_oid_in_txn(&w, A, OidObjectKind::Table, "t").expect("fwd"),
        None
    );
    assert_eq!(lookup_object_in_txn(&w, A, OID1).expect("rev"), None);
    assert!(scan_reverse_in_txn(&w, A, 0, u32::MAX, 10)
        .expect("scan")
        .is_empty());
    assert_eq!(w.list_tables().expect("list").count(), before);
    w.abort().expect("abort");
    assert!(!has_ledger_tables(&s));
    put(&s, A, OidObjectKind::Table, "t", OID1).expect("insert");
    let names = table_names(&s);
    assert!(names.contains(&OID_LEDGER_FORWARD_NAME.to_string()));
    assert!(names.contains(&OID_LEDGER_REVERSE_NAME.to_string()));
}

#[test]
fn savepoint_image_covers_the_ledger_tables() {
    use crate::storage::table_image::{apply, capture, Capture, Meter};
    let (_d, s) = open("oid-ledger-savepoint");
    put(&s, A, OidObjectKind::Table, "t", OID1).expect("seed");
    let committed = s.db().begin_read().expect("read");
    let w = s.db().begin_write().expect("begin");
    insert_in_txn(&w, A, OidObjectKind::View, "v", OID2).expect("insert");
    let mut meter = Meter::new(1 << 20, None);
    let Capture::Image(image) = capture(&w, &committed, &mut meter).expect("capture") else {
        panic!("ledger tables must be capturable (no unknown shape)");
    };
    w.abort().expect("abort");
    // 基底の writer へ差分を再適用すると、書いた行が復元される。
    let w = s.db().begin_write().expect("begin");
    assert!(lookup_object_in_txn(&w, A, OID2).expect("rev").is_none());
    apply(&w, &image).expect("apply");
    assert!(lookup_object_in_txn(&w, A, OID2).expect("rev").is_some());
    assert!(lookup_object_in_txn(&w, A, OID1).expect("rev").is_some());
    w.abort().expect("abort");
}

// 拒否の消失（未知の形として拒否されないこと）を確かめるテスト。
// intentional: docs/design/rejection-pin-annotation.md
#[test]
fn integrity_check_accepts_the_ledger_tables() {
    let (_d, s) = open("oid-ledger-integrity");
    put(&s, A, OidObjectKind::Table, "t", OID1).expect("insert");
    let report = s
        .verify_integrity(&IntegrityOptions::default())
        .expect("verify");
    assert_eq!(report.total(FindingKind::UnsupportedTableType), 0);
    assert_eq!(report.total(FindingKind::TableUnreadable), 0);
    assert!(report.is_consistent());
}

#[test]
fn change_log_and_replica_carry_the_ledger() {
    use crate::storage::change_log::oracle;
    let dir = TempDir::new("oid-ledger-replica");
    let out = TempDir::new("oid-ledger-replica-out");
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(out.path(), std::fs::Permissions::from_mode(0o755))
            .expect("chmod");
    }
    let mut primary = Storage::open(dir.db_path()).expect("open");
    primary.enable_change_log().expect("enable");
    let write = |kind, key: &str, oid| {
        let txn = primary.begin_write_txn().expect("txn");
        insert_in_txn(&txn, A, kind, key, oid).expect("insert");
        crate::recovery::commit_boundary::commit(txn).expect("commit must be recordable");
    };
    write(OidObjectKind::Table, "t", OID1);
    let replica_path = out.path().join("r.redb");
    primary.export_snapshot(&replica_path).expect("snapshot");
    let replica = Storage::open(&replica_path).expect("open replica");
    let base = replica.replica_applied_lsn().expect("base");
    write(OidObjectKind::View, "v", OID2);
    let recs = primary
        .read_change_log_from(base + 1, 1000, usize::MAX)
        .expect("read")
        .records;
    assert!(!recs.is_empty());
    replica.apply_replicated_records(&recs).expect("apply");
    let dump = |s: &Storage| {
        let w = s.db().begin_write().expect("begin");
        let m = oracle::dump_writer(&w).expect("dump");
        w.abort().expect("abort");
        m
    };
    assert_eq!(dump(&primary), dump(&replica));
    let rt = replica.db().begin_read().expect("read");
    assert_eq!(
        lookup_object_in_txn(&rt, A, OID2).expect("rev"),
        Some((OidObjectKind::View, "v".to_string()))
    );
}

#[test]
fn half_missing_ledger_row_is_corrupt_not_backfilled() {
    let (_d, s) = open("oid-ledger-half");
    raw_rows(
        &s,
        &[(("a", 2, "t"), &[1u8, 0, 0, 0, 0x40])],
        &[(("a", u64::from(OID2)), &[1u8, 2, b'v'])],
    );
    // 正引きだけ・逆引きだけの行は、どちらの側から挿入しても補完せず拒否する。
    assert!(is_corrupt(put(&s, A, OidObjectKind::Table, "t", OID1)));
    assert!(is_corrupt(put(&s, A, OidObjectKind::Table, "v", OID2)));
    let rt = s.db().begin_read().expect("read");
    assert!(lookup_object_in_txn(&rt, A, OID1).expect("rev").is_none());
    assert!(lookup_oid_in_txn(&rt, A, OidObjectKind::Table, "v")
        .expect("fwd")
        .is_none());
}

fn remove(s: &Storage, scope: &str, kind: OidObjectKind, key: &str) -> Result<Option<u32>> {
    let w = s.db().begin_write().expect("begin");
    let r = remove_in_txn(&w, scope, kind, key);
    w.commit().expect("commit");
    r
}

#[test]
fn remove_deletes_both_sides_and_does_not_create_tables() {
    let (_d, s) = open("oid-ledger-remove");
    // 表が無いときは何も作らない。
    assert_eq!(
        remove(&s, A, OidObjectKind::Table, "#1.t").expect("none"),
        None
    );
    assert!(table_names(&s).is_empty());
    put(&s, A, OidObjectKind::Table, "#1.t", OID1).expect("put");
    assert_eq!(
        remove(&s, A, OidObjectKind::Table, "#1.t").expect("remove"),
        Some(OID1)
    );
    let r = s.db().begin_read().expect("read");
    assert_eq!(
        lookup_oid_in_txn(&r, A, OidObjectKind::Table, "#1.t").expect("fwd"),
        None
    );
    assert_eq!(lookup_object_in_txn(&r, A, OID1).expect("rev"), None);
}

#[test]
fn remove_rejects_a_mismatched_reverse_row_without_deleting() {
    let (_d, s) = open("oid-ledger-remove-corrupt");
    raw_rows(
        &s,
        &[(
            (A, OidObjectKind::Table.to_code(), "#1.t"),
            &encode_forward(OID1),
        )],
        &[(
            (A, u64::from(OID1)),
            &encode_reverse(OidObjectKind::View, "#1.t"),
        )],
    );
    assert!(matches!(
        remove(&s, A, OidObjectKind::Table, "#1.t"),
        Err(CatalogError::CorruptSchema(_))
    ));
}

#[test]
fn remove_range_is_closed_and_bounded() {
    let (_d, s) = open("oid-ledger-range");
    for (i, key) in ["#1.a", "#1.b", "#1.c", "#10.a", "#2.a"]
        .into_iter()
        .enumerate()
    {
        put(&s, A, OidObjectKind::Table, key, OID1 + i as u32).expect("put");
    }
    put(&s, A, OidObjectKind::View, "#1.v", OID1 + 10).expect("view");
    put(&s, "b", OidObjectKind::Table, "#1.a", OID1).expect("other scope");
    let w = s.db().begin_write().expect("begin");
    let n = remove_range_in_txn(&w, A, OidObjectKind::Table, "#1.", "#1/", 2).expect("first");
    assert_eq!(n, 2);
    let n = remove_range_in_txn(&w, A, OidObjectKind::Table, "#1.", "#1/", 2).expect("second");
    assert_eq!(n, 1);
    w.commit().expect("commit");
    let r = s.db().begin_read().expect("read");
    let get = |scope: &str, kind, key: &str| lookup_oid_in_txn(&r, scope, kind, key).expect("get");
    assert_eq!(get(A, OidObjectKind::Table, "#1.a"), None);
    assert!(get(A, OidObjectKind::Table, "#10.a").is_some());
    assert!(get(A, OidObjectKind::Table, "#2.a").is_some());
    assert!(get(A, OidObjectKind::View, "#1.v").is_some());
    assert!(get("b", OidObjectKind::Table, "#1.a").is_some());
}

#[test]
fn forward_range_scan_is_half_open_scoped_and_bounded() {
    let (_d, s) = open("oid-ledger-fwd-range");
    for (scope, kind, key, oid) in [
        (A, OidObjectKind::Constraint, "1/p", OID1),
        (A, OidObjectKind::Constraint, "1/u/x", OID1 + 1),
        (A, OidObjectKind::Constraint, "10", OID1 + 2),
        (A, OidObjectKind::ColumnDefault, "1/0", OID1 + 3),
        ("b", OidObjectKind::Constraint, "1/q", OID1 + 4),
    ] {
        put(&s, scope, kind, key, oid).expect("put");
    }
    let r = s.db().begin_read().expect("read");
    let got =
        scan_forward_range_in_txn(&r, A, OidObjectKind::Constraint, "1/", "10", 8).expect("scan");
    assert_eq!(
        got,
        vec![("1/p".to_string(), OID1), ("1/u/x".to_string(), OID1 + 1)]
    );
    assert!(scan_forward_range_in_txn(&r, A, OidObjectKind::Constraint, "1/", "10", 1).is_err());
    assert!(
        scan_forward_range_in_txn(&r, A, OidObjectKind::Constraint, "1/", "1/", 2)
            .expect("empty")
            .is_empty()
    );
    assert!(
        scan_forward_range_in_txn(&r, A, OidObjectKind::Constraint, "z", "a", 2)
            .expect("empty")
            .is_empty()
    );
    assert!(scan_forward_range_in_txn(
        &r,
        A,
        OidObjectKind::Constraint,
        "1/",
        "10",
        MAX_REVERSE_SCAN + 1
    )
    .is_err());
}

#[test]
fn forward_range_scan_on_a_missing_table_is_empty() {
    let (_d, s) = open("oid-ledger-fwd-missing");
    let r = s.db().begin_read().expect("read");
    assert!(
        scan_forward_range_in_txn(&r, A, OidObjectKind::Constraint, "1/", "10", 8)
            .expect("scan")
            .is_empty()
    );
}
