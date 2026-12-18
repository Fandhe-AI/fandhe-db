//! `catalog::oid_floor` の試験（Issue #4382）。
//!
//! 印の符号化、復元・昇格の後の一様な拒否、台帳の運搬、下限の設定、非再利用を固定する。

use super::*;
use crate::catalog::oid_alloc::{
    allocate_in_txn, ensure_oid_headroom, OidAllocError, OID_LEDGER_SCOPE_NAME,
};
use crate::catalog::oid_ledger::{
    insert_in_txn, OidObjectKind, OID_LEDGER_FORWARD_TABLE, OID_LEDGER_REVERSE_TABLE,
};
use crate::sql::allowlist::SqlSurfaceError;
use crate::storage::Storage;
use crate::test_util::temp_db::TempDir;

const A: &str = "a";
const B: &str = "b";

fn open(label: &str) -> (TempDir, Storage) {
    let dir = TempDir::new(label);
    let s = Storage::open(dir.db_path()).expect("open");
    (dir, s)
}

fn commit_txn(txn: crate::storage::GatedWriteTxn) {
    crate::recovery::commit_boundary::commit(txn).expect("commit");
}

/// `n` 個を払い出して commit し、値を返す。
fn take(s: &Storage, scope: &str, n: u32) -> Result<Vec<u32>, OidAllocError> {
    ensure_oid_headroom(s, scope, n)?;
    let txn = s.begin_write_txn().expect("txn");
    let mut block = allocate_in_txn(s, &txn, scope, n)?;
    commit_txn(txn);
    Ok(std::iter::from_fn(|| block.take()).collect())
}

fn has_table(s: &Storage, name: &str) -> bool {
    let w = s.db().begin_write().expect("begin");
    let has = w
        .list_tables()
        .expect("list")
        .any(|h| redb::TableHandle::name(&h) == name);
    w.abort().expect("abort");
    has
}

/// `source` のスナップショットを新しいパスへ取って開く。
fn restore_of(source: &Storage, label: &str) -> (TempDir, Storage) {
    let dir = TempDir::new(label);
    let dest = dir.path().join("snap.redb");
    source.export_snapshot(&dest).expect("snapshot");
    let s = Storage::open(&dest).expect("open snapshot");
    (dir, s)
}

fn put_state_raw(s: &Storage, bytes: &[u8]) {
    let w = s.db().begin_write().expect("begin");
    {
        #[allow(clippy::disallowed_methods)]
        let mut t = w.open_table(TABLE).expect("tbl");
        t.insert(KEY, bytes).expect("insert");
    }
    w.commit().expect("commit");
}

type LedgerDump = (
    Vec<(String, Vec<u8>)>,
    Vec<(String, u8, String, Vec<u8>)>,
    Vec<(String, u64, Vec<u8>)>,
);

/// 台帳 3 表の内容。
fn ledger_dump(s: &Storage) -> LedgerDump {
    let r = s.db().begin_read().expect("read");
    let scope = match r.open_table(crate::catalog::oid_alloc::OID_LEDGER_SCOPE_TABLE) {
        Ok(t) => t
            .iter()
            .expect("iter")
            .map(|e| {
                let (k, v) = e.expect("entry");
                (k.value().to_string(), v.value().to_vec())
            })
            .collect(),
        Err(_) => vec![],
    };
    let fwd = match r.open_table(OID_LEDGER_FORWARD_TABLE) {
        Ok(t) => t
            .iter()
            .expect("iter")
            .map(|e| {
                let (k, v) = e.expect("entry");
                let (a, b, c) = k.value();
                (a.to_string(), b, c.to_string(), v.value().to_vec())
            })
            .collect(),
        Err(_) => vec![],
    };
    let rev = match r.open_table(OID_LEDGER_REVERSE_TABLE) {
        Ok(t) => t
            .iter()
            .expect("iter")
            .map(|e| {
                let (k, v) = e.expect("entry");
                let (a, b) = k.value();
                (a.to_string(), b, v.value().to_vec())
            })
            .collect(),
        Err(_) => vec![],
    };
    (scope, fwd, rev)
}

#[test]
fn state_round_trips_and_rejects_every_malformed_shape() {
    for st in [
        FloorState::default(),
        FloorState {
            suspended: true,
            floor: TENANT_OID_MIN + 7,
        },
        FloorState {
            suspended: false,
            floor: RANGE_END,
        },
    ] {
        assert_eq!(decode(&encode(st)).expect("decode"), st);
    }
    let good = encode(FloorState::default());
    let mut bad_version = good;
    bad_version[0] = 2;
    let mut bad_flag = good;
    bad_flag[1] = 2;
    let mut below = good;
    below[2..].copy_from_slice(&(TENANT_OID_MIN - 1).to_le_bytes());
    let mut above = good;
    above[2..].copy_from_slice(&(RANGE_END + 1).to_le_bytes());
    for bad in [
        &bad_version[..],
        &bad_flag[..],
        &below[..],
        &above[..],
        &good[..5],
        &[][..],
    ] {
        assert!(decode(bad).is_err(), "{bad:?}");
    }
}

#[test]
fn a_fresh_database_is_not_suspended() {
    let (_d, s) = open("oid-floor-fresh");
    let st = s.oid_floor_status().expect("status");
    assert_eq!(
        st,
        OidFloorStatus {
            suspended: false,
            floor: TENANT_OID_MIN,
            minimum: TENANT_OID_MIN
        }
    );
    assert_eq!(take(&s, A, 2).expect("alloc")[0], TENANT_OID_MIN);
}

#[test]
fn the_state_table_is_outside_the_change_log() {
    assert!(crate::storage::change_log::is_excluded_table(
        OID_FLOOR_STATE_NAME
    ));
    // 下限の値だけは別表で運ぶ（Issue #4460）。
    assert!(!crate::storage::change_log::is_excluded_table(
        OID_FLOOR_CARRIED_NAME
    ));
    // 台帳の 3 表は変更ログで運ばれる（バックアップ・PITR・レプリカで復元元と一致する）。
    for name in [
        OID_LEDGER_SCOPE_NAME,
        crate::catalog::oid_ledger::OID_LEDGER_FORWARD_NAME,
        crate::catalog::oid_ledger::OID_LEDGER_REVERSE_NAME,
    ] {
        assert!(
            !crate::storage::change_log::is_excluded_table(name),
            "{name}"
        );
    }
}

// intentional: docs/design/system-catalog-tenant-boundary.md
// D4 の実装記録（#4382）: 復元後の払い出しは 55000 で一様に拒否する（fail-closed）。0A000 でないことも確かめる
#[test]
fn restore_suspends_allocation_uniformly_without_leaving_traces() {
    // 払い出し前のバックアップ: スコープの表が無い。
    let (_d, src) = open("oid-floor-src-empty");
    let (_d2, mut dst) = restore_of(&src, "oid-floor-dst-empty");
    dst.advance_restore_generation_with_floor(0)
        .expect("advance");
    for scope in [A, B, "", "bad scope!"] {
        assert_eq!(
            ensure_oid_headroom(&dst, scope, 1),
            Err(OidAllocError::Suspended),
            "{scope}"
        );
        let txn = dst.begin_write_txn().expect("txn");
        assert_eq!(
            allocate_in_txn(&dst, &txn, scope, 1).unwrap_err(),
            OidAllocError::Suspended,
            "{scope}"
        );
        txn.abort().expect("abort");
    }
    assert!(!has_table(&dst, OID_LEDGER_SCOPE_NAME));
    assert!(dst.oid_allocator().state_for_test(A).is_none());
    let e = SqlSurfaceError::from(OidAllocError::Suspended);
    assert_eq!(e.wire_code(), "55000");
    assert_eq!(e.to_string(), OID_ALLOC_SUSPENDED);
    let msg = e.to_string().to_lowercase();
    assert!(
        !msg.contains("0a000") && !msg.contains("unsupported") && !msg.contains("not supported")
    );
    assert!(dst.oid_floor_status().expect("status").suspended);
}

#[test]
fn above_and_physical_paths_mark_but_logical_does_not() {
    let (_d, src) = open("oid-floor-paths");
    let (_d1, mut a) = restore_of(&src, "oid-floor-paths-a");
    a.advance_restore_generation_above_with_floor(5, 0)
        .expect("above");
    assert!(a.oid_floor_status().expect("status").suspended);
    let (_d2, mut b) = restore_of(&src, "oid-floor-paths-b");
    b.advance_restore_generation_from_source(3)
        .expect("logical");
    assert!(!b.oid_floor_status().expect("status").suspended);
    take(&b, A, 1).expect("logical restore keeps allocating");
}

#[test]
fn backup_carries_the_ledger_and_the_mark_blocks_until_a_floor_is_set() {
    let (_d, src) = open("oid-floor-carry");
    let first = take(&src, A, 5).expect("a");
    {
        let txn = src.begin_write_txn().expect("txn");
        insert_in_txn(&txn, A, OidObjectKind::Table, "t1", first[0]).expect("ledger");
        commit_txn(txn);
    }
    let (_d2, mut dst) = restore_of(&src, "oid-floor-carry-dst");
    assert_eq!(ledger_dump(&src), ledger_dump(&dst));
    assert!(!ledger_dump(&dst).1.is_empty());
    dst.advance_restore_generation_with_floor(0)
        .expect("advance");
    assert_eq!(ledger_dump(&src), ledger_dump(&dst));
    // 印は復元を重ねても残り、停止中の DB のバックアップも印を運ぶ。
    let (_d3, mut again) = restore_of(&dst, "oid-floor-carry-again");
    assert!(again.oid_floor_status().expect("status").suspended);
    again
        .advance_restore_generation_with_floor(0)
        .expect("advance");
    assert!(again.oid_floor_status().expect("status").suspended);
}

#[test]
fn values_after_the_floor_never_reuse_what_the_source_issued_after_the_backup() {
    let (_d, src) = open("oid-floor-reuse");
    take(&src, A, 5).expect("a before");
    let (_d2, mut dst) = restore_of(&src, "oid-floor-reuse-dst");
    // バックアップの後に、既存のスコープ A（上限をまたぐ）と行の無いスコープ B で払い出す。
    let mut after = take(&src, A, 4000).expect("a1");
    after.extend(take(&src, A, 4000).expect("a2"));
    after.extend(take(&src, B, 10).expect("b"));
    let minimum = src.oid_floor_status().expect("status").minimum;
    assert!(after.iter().all(|v| *v < minimum));

    dst.advance_restore_generation_with_floor(0)
        .expect("advance");
    // 復元先の台帳より小さい下限は拒否され、停止したまま。復元元の最終の上限は復元先からは分からない。
    let dst_min = dst.oid_floor_status().expect("status").minimum;
    assert!(dst_min < minimum);
    assert!(matches!(
        dst.set_oid_floor(dst_min - 1),
        Err(OidFloorError::BelowMinimum)
    ));
    assert!(dst.oid_floor_status().expect("status").suspended);
    let done = dst.set_oid_floor(minimum).expect("set floor");
    assert_eq!(
        done,
        OidFloorStatus {
            suspended: false,
            floor: minimum,
            minimum
        }
    );
    for scope in [A, B] {
        let got = take(&dst, scope, 20).expect("alloc");
        assert!(got.iter().all(|v| *v >= minimum), "{scope}");
        assert!(got.iter().all(|v| !after.contains(v)), "{scope}");
    }
    // 開き直した後も停止しておらず、開始位置は下限以上。
    let path = _d2.path().join("snap.redb");
    drop(dst);
    let re = Storage::open(&path).expect("reopen");
    assert!(!re.oid_floor_status().expect("status").suspended);
    assert!(take(&re, B, 1).expect("alloc")[0] >= minimum);
}

#[test]
fn set_oid_floor_validates_and_is_idempotent() {
    let (_d, mut s) = open("oid-floor-set");
    take(&s, A, 3).expect("a");
    let minimum = s.oid_floor_status().expect("status").minimum;
    assert!(minimum > TENANT_OID_MIN);
    assert!(matches!(
        s.set_oid_floor(minimum - 1),
        Err(OidFloorError::BelowMinimum)
    ));
    for bad in [0, TENANT_OID_MIN - 1, RANGE_END + 1, u32::MAX] {
        assert!(
            matches!(s.set_oid_floor(bad), Err(OidFloorError::OutOfRange)),
            "{bad}"
        );
    }
    assert_eq!(s.oid_floor_status().expect("status").floor, TENANT_OID_MIN);
    // 停止中でなくても受理する。同じ値の再実行は成功し、下げることはできない。
    let up = s.set_oid_floor(minimum + 100).expect("raise");
    assert!(!up.suspended);
    assert_eq!(s.set_oid_floor(minimum + 100).expect("again"), up);
    assert!(matches!(
        s.set_oid_floor(minimum),
        Err(OidFloorError::BelowMinimum)
    ));
    assert_eq!(take(&s, A, 1).expect("alloc")[0], minimum + 100);
}

#[test]
fn corrupt_state_rejects_allocation_and_administration() {
    let (_d, mut s) = open("oid-floor-corrupt");
    put_state_raw(&s, &[1, 9, 0, 0, 0, 0]);
    assert_eq!(ensure_oid_headroom(&s, A, 1), Err(OidAllocError::Corrupt));
    assert!(s.oid_floor_status().is_err());
    assert!(matches!(
        s.set_oid_floor(TENANT_OID_MIN),
        Err(OidFloorError::Storage(_))
    ));
}

#[test]
fn set_oid_floor_is_refused_on_temp_and_change_log_storage() {
    let backend = redb::backends::InMemoryBackend::new();
    let mut temp = Storage::open_with_backend(backend, 1 << 20).expect("temp");
    assert!(matches!(
        temp.set_oid_floor(TENANT_OID_MIN),
        Err(OidFloorError::NotAllowed)
    ));
    let (_d, mut s) = open("oid-floor-changelog");
    s.enable_change_log().expect("enable");
    assert!(matches!(
        s.set_oid_floor(TENANT_OID_MIN),
        Err(OidFloorError::NotAllowed)
    ));
}

#[test]
fn promotion_marks_and_replica_state_survives() {
    let dir = TempDir::new("oid-floor-promote");
    let path = dir.db_path();
    {
        let mut s = Storage::open(&path).expect("open");
        s.enable_change_log().expect("enable");
        take(&s, A, 2).expect("a");
    }
    let mut s = Storage::open(&path).expect("reopen as replica base");
    assert!(!s.oid_floor_status().expect("status").suspended);
    s.promote_replica_with_floor(0).expect("promote");
    assert!(s.oid_floor_status().expect("status").suspended);
    assert_eq!(ensure_oid_headroom(&s, A, 1), Err(OidAllocError::Suspended));
    drop(s);
    let s = Storage::open(&path).expect("reopen");
    assert!(s.oid_floor_status().expect("status").suspended);
}

// tracked: #3345, #3346
#[test]
fn catalog_reads_stay_rejected_while_suspended() {
    use crate::kernel::CpuScalarProvider;
    use crate::policy::PolicyContext;
    use crate::sql::mode::SessionState;
    use crate::storage::Visibility;
    let (_d, mut s) = open("oid-floor-catalog");
    s.advance_restore_generation_with_floor(0).expect("advance");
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

#[test]
fn a_floor_at_the_range_end_resumes_and_exhausts_every_scope() {
    // スコープ A の上限が範囲の終端まで先取りされた DB を作る（下限を終端の直前に置いて払い出す）。
    let (_d, mut src) = open("oid-floor-range-end-src");
    src.set_oid_floor(RANGE_END - 10).expect("near end");
    take(&src, A, 5).expect("a");
    let (_d2, mut dst) = restore_of(&src, "oid-floor-range-end-dst");
    dst.advance_restore_generation_with_floor(0)
        .expect("advance");
    let st = dst.oid_floor_status().expect("status");
    assert!(st.suspended);
    assert_eq!(st.minimum, RANGE_END);
    assert!(matches!(
        dst.set_oid_floor(RANGE_END - 1),
        Err(OidFloorError::BelowMinimum)
    ));
    assert!(dst.oid_floor_status().expect("status").suspended);
    // minimum が RANGE_END でも停止を解ける。その後はどのスコープも枯渇し、値を再利用しない。
    let up = dst.set_oid_floor(RANGE_END).expect("range end");
    assert!(!up.suspended);
    assert_eq!(up.floor, RANGE_END);
    assert_eq!(dst.set_oid_floor(RANGE_END).expect("again"), up);
    for scope in [A, B] {
        assert_eq!(
            take(&dst, scope, 1),
            Err(OidAllocError::Exhausted),
            "{scope}"
        );
    }
}

fn core_of(s: Storage) -> crate::core::EngineCore {
    crate::core::EngineCore::from_storage(s, Box::new(crate::kernel::CpuScalarProvider))
}

#[test]
fn allocation_suspended_reflects_the_mark_and_the_floor() {
    let (_d, s) = open("oid-floor-susp-fresh");
    assert!(!core_of(s).oid_allocation_suspended().expect("fresh"));

    let (_d2, src) = open("oid-floor-susp-src");
    let (_d3, mut dst) = restore_of(&src, "oid-floor-susp-dst");
    dst.advance_restore_generation_with_floor(0)
        .expect("advance");
    let minimum = dst.oid_floor_status().expect("status").minimum;
    let core = core_of(dst);
    assert!(core.oid_allocation_suspended().expect("marked"));
    // 読むだけで状態は変わない。
    assert!(core.oid_allocation_suspended().expect("again"));

    let (_d4, mut other) = restore_of(&src, "oid-floor-susp-resumed");
    other
        .advance_restore_generation_with_floor(0)
        .expect("advance");
    other.set_oid_floor(minimum).expect("floor");
    assert!(!core_of(other).oid_allocation_suspended().expect("resumed"));
}

#[test]
fn allocation_suspended_reports_a_corrupt_state_as_an_error() {
    let (_d, s) = open("oid-floor-susp-corrupt");
    put_state_raw(&s, b"x");
    assert!(matches!(
        core_of(s).oid_allocation_suspended(),
        Err(OidFloorError::Storage(_))
    ));
}

mod carry;
