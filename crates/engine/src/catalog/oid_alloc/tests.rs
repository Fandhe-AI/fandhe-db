//! `catalog::oid_alloc` の単体テスト（Issue #4375）。
//!
//! 範囲・ROLLBACK・異常終了をまたぐ非再利用・Tx 中の超過・枯渇のスコープ独立・R6・キャッシュ世代への非干渉を固定する。

use super::*;
use crate::test_util::temp_db::TempDir;
use redb::ReadableDatabase;

const A: &str = "a";
const B: &str = "b";

fn open(label: &str) -> (TempDir, Storage) {
    let dir = TempDir::new(label);
    let s = Storage::open(dir.db_path()).expect("open");
    (dir, s)
}

fn alloc(s: &Storage, scope: &str, n: u32) -> Result<OidBlock, OidAllocError> {
    let txn = s.begin_write_txn().expect("txn");
    let r = allocate_in_txn(s, &txn, scope, n);
    txn.abort().expect("abort");
    r
}

fn alloc_commit(s: &Storage, scope: &str, n: u32) -> Result<OidBlock, OidAllocError> {
    let txn = s.begin_write_txn().expect("txn");
    let r = allocate_in_txn(s, &txn, scope, n);
    crate::recovery::commit_boundary::commit(txn).expect("commit");
    r
}

fn seed(s: &Storage, scope: &str, next: u32, ceiling: u32) {
    let w = s.db().begin_write().expect("begin");
    {
        #[allow(clippy::disallowed_methods)]
        let mut t = w.open_table(OID_LEDGER_SCOPE_TABLE).expect("tbl");
        t.insert(scope, encode_row(next, ceiling).as_slice())
            .expect("insert");
    }
    w.commit().expect("commit");
}

fn has_scope_table(s: &Storage) -> bool {
    let w = s.db().begin_write().expect("begin");
    let has = w
        .list_tables()
        .expect("list")
        .any(|h| redb::TableHandle::name(&h) == OID_LEDGER_SCOPE_NAME);
    w.abort().expect("abort");
    has
}

fn persisted(s: &Storage, scope: &str) -> Option<(u32, u32)> {
    let r = s.db().begin_read().expect("read");
    let t = r.open_table(OID_LEDGER_SCOPE_TABLE).ok()?;
    let v = redb::ReadableTable::get(&t, scope).expect("get")?;
    Some(decode_row(v.value()).expect("decode"))
}

#[test]
fn first_allocation_starts_at_tenant_min_and_stays_in_range() {
    let (_d, s) = open("oid-alloc-range");
    ensure_oid_headroom(&s, A, 3).expect("headroom");
    let mut b1 = alloc_commit(&s, A, 3).expect("a1");
    assert_eq!(b1.start(), TENANT_OID_MIN);
    let mut b2 = alloc_commit(&s, A, 2).expect("a2");
    assert_eq!(b2.start(), TENANT_OID_MIN + 3);
    let got: Vec<u32> = std::iter::from_fn(|| b1.take())
        .chain(std::iter::from_fn(|| b2.take()))
        .collect();
    assert_eq!(got.len(), 5);
    assert!(got
        .iter()
        .all(|v| (TENANT_OID_MIN..=TENANT_OID_MAX).contains(v)));
}

#[test]
fn rollback_and_savepoint_style_abort_never_reuse_values() {
    let (_d, s) = open("oid-alloc-rollback");
    ensure_oid_headroom(&s, A, 10).expect("headroom");
    let first = alloc(&s, A, 4).expect("a").start();
    let second = alloc(&s, A, 4).expect("b").start();
    assert_eq!(second, first + 4);
    assert_eq!(persisted(&s, A).map(|p| p.0), Some(TENANT_OID_MIN));
}

#[test]
fn crash_after_prefetch_does_not_reuse_issued_values() {
    let dir = TempDir::new("oid-alloc-crash");
    let issued_max;
    let ceiling;
    {
        let s = Storage::open(dir.db_path()).expect("open");
        ensure_oid_headroom(&s, A, 5).expect("headroom");
        let mut b = alloc(&s, A, 5).expect("alloc");
        let mut last = 0;
        while let Some(v) = b.take() {
            last = v;
        }
        issued_max = last;
        ceiling = persisted(&s, A).expect("row").1;
        assert!(issued_max < ceiling);
    }
    let s = Storage::open(dir.db_path()).expect("reopen");
    ensure_oid_headroom(&s, A, 1).expect("headroom");
    let b = alloc_commit(&s, A, 1).expect("alloc");
    assert!(b.start() > issued_max);
    assert!(b.start() >= ceiling);
}

#[test]
fn restart_after_commit_does_not_reuse() {
    let dir = TempDir::new("oid-alloc-restart");
    let before;
    {
        let s = Storage::open(dir.db_path()).expect("open");
        ensure_oid_headroom(&s, A, 2).expect("headroom");
        before = alloc_commit(&s, A, 2).expect("alloc").start() + 1;
    }
    let s = Storage::open(dir.db_path()).expect("reopen");
    ensure_oid_headroom(&s, A, 1).expect("headroom");
    assert!(alloc_commit(&s, A, 1).expect("alloc").start() > before);
}

#[test]
fn txn_overrun_is_rejected_then_next_prefetch_covers_demand() {
    let (_d, s) = open("oid-alloc-overrun");
    ensure_oid_headroom(&s, A, 1).expect("headroom");
    let big = OID_PREFETCH_WIDTH + 10;
    assert_eq!(
        alloc(&s, A, big).err(),
        Some(OidAllocError::TxnHeadroomExceeded)
    );
    let st = s.oid_allocator().state_for_test(A).expect("state");
    assert_eq!(st.0, TENANT_OID_MIN, "nothing consumed");
    assert_eq!(st.2, big);
    ensure_oid_headroom(&s, A, 1).expect("topup covers pending demand");
    assert_eq!(alloc(&s, A, big).expect("retry").start(), TENANT_OID_MIN);
}

#[test]
fn alloc_without_prefetch_is_rejected() {
    let (_d, s) = open("oid-alloc-nopre");
    assert_eq!(
        alloc(&s, A, 1).err(),
        Some(OidAllocError::TxnHeadroomExceeded)
    );
}

#[test]
fn exhaustion_is_per_scope_and_fixed_text() {
    let run = |b_activity: u32| {
        let (_d, s) = open("oid-alloc-exhaust");
        seed(&s, A, TENANT_OID_MAX - 1, TENANT_OID_MAX - 1);
        for _ in 0..b_activity {
            ensure_oid_headroom(&s, B, 1).expect("b headroom");
            alloc_commit(&s, B, 1).expect("b alloc");
        }
        ensure_oid_headroom(&s, A, 2).expect("a headroom");
        let ok = alloc_commit(&s, A, 2).expect("a alloc").start();
        let over = ensure_oid_headroom(&s, A, 1);
        (ok, over)
    };
    let quiet = run(0);
    let busy = run(5);
    assert_eq!(quiet, busy);
    assert_eq!(quiet.0, TENANT_OID_MAX - 1);
    assert_eq!(quiet.1, Err(OidAllocError::Exhausted));
    let e: SqlSurfaceError = OidAllocError::Exhausted.into();
    assert_eq!(e.wire_code(), "54000");
    let text = format!("{e:?}");
    assert!(!text.contains(&TENANT_OID_MAX.to_string()));
    let e2: SqlSurfaceError = OidAllocError::TxnHeadroomExceeded.into();
    assert_eq!(e2.wire_code(), "54000");
}

#[test]
fn exhausted_request_consumes_nothing_and_other_scope_unaffected() {
    let (_d, s) = open("oid-alloc-exhaust2");
    seed(&s, A, TENANT_OID_MAX - 1, TENANT_OID_MAX - 1);
    assert_eq!(ensure_oid_headroom(&s, A, 3), Err(OidAllocError::Exhausted));
    ensure_oid_headroom(&s, A, 2).expect("fits");
    assert_eq!(alloc(&s, A, 3).err(), Some(OidAllocError::Exhausted));
    assert_eq!(alloc(&s, A, 2).expect("fits").start(), TENANT_OID_MAX - 1);
    ensure_oid_headroom(&s, B, 1).expect("b");
    assert_eq!(alloc(&s, B, 1).expect("b").start(), TENANT_OID_MIN);
}

#[test]
fn adjacent_scope_names_are_independent() {
    let (_d, s) = open("oid-alloc-adjacent");
    ensure_oid_headroom(&s, "t", 1).expect("t");
    ensure_oid_headroom(&s, "t1", 1).expect("t1");
    alloc_commit(&s, "t", 100).expect("t");
    assert_eq!(alloc(&s, "t1", 1).expect("t1").start(), TENANT_OID_MIN);
}

#[test]
fn read_replica_and_temp_scoped_are_refused_without_creating_the_table() {
    let (_d, mut s) = open("oid-alloc-replica");
    s.mark_read_replica();
    assert_eq!(ensure_oid_headroom(&s, A, 1), Err(OidAllocError::ReadOnly));
    let w = s.db().begin_write().expect("begin");
    assert_eq!(
        allocate_in_txn(&s, &w, A, 1).err(),
        Some(OidAllocError::ReadOnly)
    );
    w.abort().expect("abort");
    assert!(!has_scope_table(&s));
    let e: SqlSurfaceError = OidAllocError::ReadOnly.into();
    assert_eq!(e.wire_code(), "25006");
}

#[test]
fn reads_never_create_the_table() {
    let (_d, s) = open("oid-alloc-lazy");
    assert!(!has_scope_table(&s));
    assert!(s.oid_allocator().state_for_test(A).is_none());
}

#[test]
fn prefetch_while_holding_the_writer_is_refused() {
    let (_d, s) = open("oid-alloc-held");
    let txn = s.begin_write_txn().expect("txn");
    assert_eq!(
        ensure_oid_headroom(&s, A, 1),
        Err(OidAllocError::Unavailable)
    );
    txn.abort().expect("abort");
}

#[test]
fn prefetch_commit_does_not_move_cache_generation() {
    for change_log in [false, true] {
        let dir = TempDir::new("oid-alloc-gen");
        let mut s = Storage::open(dir.db_path()).expect("open");
        if change_log {
            s.enable_change_log().expect("enable");
        }
        let before = s.cache_generation().expect("gen");
        ensure_oid_headroom(&s, A, 1).expect("headroom");
        assert_eq!(s.cache_generation().expect("gen"), before, "{change_log}");
    }
}

#[test]
fn corrupt_rows_fail_closed() {
    for bad in [
        vec![],
        vec![2u8; ROW_LEN],
        encode_row(TENANT_OID_MIN, TENANT_OID_MIN)[..8].to_vec(),
    ] {
        let (_d, s) = open("oid-alloc-corrupt");
        let w = s.db().begin_write().expect("begin");
        {
            #[allow(clippy::disallowed_methods)]
            let mut t = w.open_table(OID_LEDGER_SCOPE_TABLE).expect("tbl");
            t.insert(A, bad.as_slice()).expect("insert");
        }
        w.commit().expect("commit");
        assert_eq!(ensure_oid_headroom(&s, A, 1), Err(OidAllocError::Corrupt));
    }
    assert!(decode_row(&encode_row(TENANT_OID_MIN + 5, TENANT_OID_MIN)).is_err());
    assert!(decode_row(&encode_row(TENANT_OID_MIN - 1, TENANT_OID_MIN)).is_err());
    assert!(decode_row(&encode_row(TENANT_OID_MIN, RANGE_END + 1)).is_err());
    assert!(decode_row(&encode_row(TENANT_OID_MIN, RANGE_END)).is_ok());
}

#[test]
fn change_log_carries_the_prefetch_row_to_the_replica() {
    use crate::storage::change_log::oracle;
    let dir = TempDir::new("oid-alloc-replica-log");
    let out = TempDir::new("oid-alloc-replica-log-out");
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(out.path(), std::fs::Permissions::from_mode(0o755))
            .expect("chmod");
    }
    let mut primary = Storage::open(dir.db_path()).expect("open");
    primary.enable_change_log().expect("enable");
    ensure_oid_headroom(&primary, A, 1).expect("headroom");
    let replica_path = out.path().join("r.redb");
    primary.export_snapshot(&replica_path).expect("snapshot");
    let replica = Storage::open(&replica_path).expect("open replica");
    let base = replica.replica_applied_lsn().expect("base");
    ensure_oid_headroom(&primary, B, 1).expect("headroom b");
    alloc_commit(&primary, B, 3).expect("alloc");
    let recs = primary
        .read_change_log_from(base + 1, 1000, usize::MAX)
        .expect("read")
        .records;
    replica.apply_replicated_records(&recs).expect("apply");
    let dump = |s: &Storage| {
        let w = s.db().begin_write().expect("begin");
        let m = oracle::dump_writer(&w).expect("dump");
        w.abort().expect("abort");
        m
    };
    assert_eq!(dump(&primary), dump(&replica));
    assert_eq!(persisted(&replica, B), persisted(&primary, B));
}

// tracked: #3345, #3346
#[test]
fn catalog_reads_stay_rejected_after_allocation() {
    use crate::kernel::CpuScalarProvider;
    use crate::policy::PolicyContext;
    use crate::sql::mode::SessionState;
    use crate::storage::Visibility;
    let (_d, s) = open("oid-alloc-catalog");
    ensure_oid_headroom(&s, A, 1).expect("headroom");
    alloc_commit(&s, A, 1).expect("alloc");
    let core = crate::core::EngineCore::from_storage(s, Box::new(CpuScalarProvider));
    let ctx = PolicyContext::with_visibilities(A, [Visibility::Public]).expect("ctx");
    let mut st = SessionState::default();
    for sql in [
        "SELECT * FROM pg_catalog.pg_class",
        "SELECT * FROM information_schema.tables",
    ] {
        let e = core.execute_sql_in_session(&ctx, &mut st, sql).unwrap_err();
        assert_eq!(e.wire_code(), "0A000", "{sql}");
    }
}
