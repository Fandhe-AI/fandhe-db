//! 下限の運搬の試験（Issue #4460）。
//!
//! 変更ログで運ぶ下限が、レプリカ昇格・復元の後に引き継がれること、再開後に重複しないこと、
//! 確かめられない場合は停止のままであることを固定する。

use super::*;

const C: &str = "c";

fn put_carried_raw(s: &Storage, bytes: &[u8]) {
    let w = s.db().begin_write().expect("begin");
    {
        #[allow(clippy::disallowed_methods)]
        let mut t = w.open_table(CARRIED_TABLE).expect("tbl");
        t.insert(CARRIED_KEY, bytes).expect("insert");
    }
    w.commit().expect("commit");
}

fn carried(s: &Storage) -> u32 {
    read_carried_in_read(&s.db().begin_read().expect("read")).expect("carried")
}

fn log_len(s: &Storage) -> usize {
    s.read_change_log_from(1, 100_000, usize::MAX)
        .expect("read")
        .records
        .len()
}

/// プライマリ・ベース・レプリカの一式。ベースはプライマリの払い出しの後、下限の前に取る。
struct Rig {
    out: TempDir,
    base_lsn: u64,
    replica: Storage,
    floor: u32,
}

impl Rig {
    /// 変更ログ有効で開き、ベースを取り、停止中に下限を与えて、変更ログ有効で開き直したプライマリを返す。
    fn new(label: &str) -> (Self, Storage) {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new(label);
        let out = TempDir::new(&format!("{label}-out"));
        std::fs::set_permissions(out.path(), std::fs::Permissions::from_mode(0o755))
            .expect("chmod");
        let mut p = Storage::open(dir.db_path()).expect("open");
        p.enable_change_log().expect("enable");
        take(&p, A, 5).expect("a");
        let base = out.path().join("base.redb");
        p.export_snapshot(&base).expect("snapshot");
        let replica = Storage::open(&base).expect("replica");
        let base_lsn = replica.replica_applied_lsn().expect("lsn");
        drop(p);
        let mut p = Storage::open(dir.db_path()).expect("reopen");
        let floor = p.oid_floor_status().expect("status").minimum + 5000;
        p.set_oid_floor(floor).expect("floor");
        drop(p);
        let mut p = Storage::open(dir.db_path()).expect("reopen");
        let before = log_len_opt(&p);
        assert_eq!(before, None);
        p.enable_change_log().expect("enable");
        (
            Self {
                out,
                base_lsn,
                replica,
                floor,
            },
            p,
        )
    }

    fn records(&self, p: &Storage) -> Vec<(u64, Vec<u8>)> {
        p.read_change_log_from(self.base_lsn + 1, 100_000, usize::MAX)
            .expect("read")
            .records
    }
}

fn log_len_opt(s: &Storage) -> Option<usize> {
    s.change_log_unarchived_status().expect("status").map(|_| 0)
}

#[test]
fn promotion_inherits_the_floor_the_base_never_saw() {
    let (rig, p) = Rig::new("carry-promote");
    let recs = rig.records(&p);
    assert_eq!(recs.len(), 1, "the publication is one record");
    assert_eq!(carried(&p), rig.floor);
    let mut r = rig.replica;
    r.apply_replicated_records(&recs).expect("apply");
    r.promote_replica_with_floor(0).expect("promote");
    let st = r.oid_floor_status().expect("status");
    assert!(st.suspended);
    assert!(st.floor >= rig.floor && st.minimum >= rig.floor);
    assert!(matches!(
        r.set_oid_floor(rig.floor - 1),
        Err(OidFloorError::BelowMinimum)
    ));
    assert!(r.oid_floor_status().expect("status").suspended);
    let _keep = rig.out;
}

#[test]
fn no_value_is_issued_twice_after_resuming_the_promoted_replica() {
    let (rig, p) = Rig::new("carry-nodup");
    let mut issued = take(&p, A, 20).expect("a");
    issued.extend(take(&p, B, 20).expect("b"));
    assert!(issued.iter().all(|v| *v >= rig.floor));
    let recs = rig.records(&p);
    let mut r = rig.replica;
    r.apply_replicated_records(&recs).expect("apply");
    r.promote_replica_with_floor(0).expect("promote");
    let minimum = r.oid_floor_status().expect("status").minimum;
    r.set_oid_floor(minimum).expect("resume");
    r.enable_change_log().expect("enable on the new primary");
    for scope in [A, B, C] {
        let got = take(&r, scope, 20).expect("alloc");
        assert!(got.iter().all(|v| *v >= rig.floor), "{scope}");
        assert!(got.iter().all(|v| !issued.contains(v)), "{scope}");
    }
    let _keep = rig.out;
}

#[test]
fn an_unapplied_tail_keeps_allocation_suspended() {
    let (rig, _p) = Rig::new("carry-tail");
    let mut r = rig.replica;
    r.promote_replica_with_floor(0).expect("promote");
    let st = r.oid_floor_status().expect("status");
    assert!(st.suspended);
    assert!(st.minimum < rig.floor);
    assert_eq!(ensure_oid_headroom(&r, A, 1), Err(OidAllocError::Suspended));
    let _keep = rig.out;
}

#[test]
fn publication_is_idempotent_and_monotonic() {
    let dir = TempDir::new("carry-idem");
    let path = dir.db_path();
    let mut s = Storage::open(&path).expect("open");
    s.enable_change_log().expect("enable");
    let len0 = log_len(&s);
    assert_eq!(carried(&s), TENANT_OID_MIN);
    assert!(!has_table(&s, OID_FLOOR_CARRIED_NAME));
    for (floor, expect_len) in [
        (TENANT_OID_MIN + 100, 1),
        (TENANT_OID_MIN + 100, 1),
        (TENANT_OID_MIN + 900, 2),
    ] {
        drop(s);
        let mut m = Storage::open(&path).expect("open");
        if floor > m.oid_floor_status().expect("status").floor {
            m.set_oid_floor(floor).expect("floor");
        }
        drop(m);
        s = Storage::open(&path).expect("open");
        s.enable_change_log().expect("enable");
        assert_eq!(log_len(&s), len0 + expect_len);
        assert_eq!(carried(&s), floor);
    }
    // 再度有効化しても増えず、下がらない。
    drop(s);
    let mut s = Storage::open(&path).expect("open");
    s.enable_change_log().expect("enable");
    assert_eq!(log_len(&s), len0 + 2);
    assert_eq!(carried(&s), TENANT_OID_MIN + 900);
}

#[test]
fn a_corrupt_carried_row_fails_closed_everywhere() {
    let (_d, mut s) = open("carry-corrupt");
    put_carried_raw(&s, &[1, 9]);
    assert!(s.oid_floor_status().is_err());
    assert!(matches!(
        s.set_oid_floor(TENANT_OID_MIN),
        Err(OidFloorError::Storage(_))
    ));
    assert!(s.enable_change_log().is_err());
    assert!(s.change_log_unarchived_status().expect("status").is_none());
    assert!(!read_state(s.db()).expect("state").suspended);

    let (_d2, mut r) = open("carry-corrupt-restore");
    put_carried_raw(&r, &encode_carried(TENANT_OID_MIN)[..4]);
    assert!(r.advance_restore_generation_with_floor(0).is_err());
    assert!(!read_state(r.db()).expect("state").suspended);

    let dir = TempDir::new("carry-corrupt-promote");
    {
        let mut s = Storage::open(dir.db_path()).expect("open");
        s.enable_change_log().expect("enable");
    }
    let mut p = Storage::open(dir.db_path()).expect("reopen");
    put_carried_raw(&p, &[1, 0, 0, 0, 0]);
    assert!(p.promote_replica_with_floor(0).is_err());
    assert!(!read_state(p.db()).expect("state").suspended);
}

#[test]
fn restore_takes_in_the_carried_floor() {
    let (_d, src) = open("carry-restore-src");
    let (_d2, mut dst) = restore_of(&src, "carry-restore-dst");
    let f = TENANT_OID_MIN + 4242;
    put_carried_raw(&dst, &encode_carried(f));
    assert_eq!(dst.oid_floor_status().expect("status").minimum, f);
    dst.advance_restore_generation_with_floor(0)
        .expect("advance");
    let st = dst.oid_floor_status().expect("status");
    assert!(st.suspended);
    assert_eq!(st.floor, f);
}

#[test]
fn only_the_value_table_is_inside_the_change_log() {
    assert!(crate::storage::change_log::is_excluded_table(
        OID_FLOOR_STATE_NAME
    ));
    assert!(!crate::storage::change_log::is_excluded_table(
        OID_FLOOR_CARRIED_NAME
    ));
}

#[test]
fn opening_without_the_change_log_writes_nothing() {
    let dir = TempDir::new("carry-r6");
    {
        let mut s = Storage::open(dir.db_path()).expect("open");
        s.enable_change_log().expect("enable");
    }
    let mut m = Storage::open(dir.db_path()).expect("open");
    m.set_oid_floor(TENANT_OID_MIN + 10).expect("floor");
    drop(m);
    let s = Storage::open(dir.db_path()).expect("open without log");
    assert!(!has_table(&s, OID_FLOOR_CARRIED_NAME));
}

#[test]
fn carried_codec_round_trips_and_rejects_malformed_rows() {
    for f in [TENANT_OID_MIN, TENANT_OID_MIN + 9, RANGE_END] {
        assert_eq!(decode_carried(&encode_carried(f)).expect("decode"), f);
    }
    let good = encode_carried(TENANT_OID_MIN);
    let mut bad_version = good;
    bad_version[0] = 2;
    let mut below = good;
    below[1..].copy_from_slice(&(TENANT_OID_MIN - 1).to_le_bytes());
    let mut above = good;
    above[1..].copy_from_slice(&(RANGE_END + 1).to_le_bytes());
    for bad in [
        &bad_version[..],
        &below[..],
        &above[..],
        &good[..4],
        &[][..],
    ] {
        assert!(decode_carried(bad).is_err(), "{bad:?}");
    }
}
