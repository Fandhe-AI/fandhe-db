//! OID 払い出し停止の印を、PITR の再生とレプリカ適用の経路で固定する結合テスト（Issue #4461。
//! 設計記録: `docs/design/system-catalog-tenant-boundary.md` D4）。公開 API と実際の DDL だけを使う。
//!
//! - PITR: 再生そのものは印を付けず、完了点（`advance_restore_generation`）で付く。印がある間、
//!   OID を要る DDL は 2 テナントで同一の `55000` になり、下限を与えると再開して値を再利用しない
//! - レプリカ: 印・状態行は運ばれず、下限の値（運搬表）だけが運ばれ、昇格で印が付く
//!
//! 復元の世代進行・昇格・下限の設定は変更ログを有効にしない `Storage` にだけ使えるので、
//! 開き方を切り替える（`change_log_oracle.sh` の強制有効化では成立しないため除外している）。

// 許可（clippy::disallowed_methods）: 外部クレートとして redb を直接開き、台帳の逆引き表を読む。
#![allow(clippy::disallowed_methods)]

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use engine::catalog::oid_floor::{OidFloorError, OidFloorStatus};
use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::mode::SessionState;
use engine::storage::{
    chain_point_of, restore_to_point, ArchiveOptions, PitrTarget, Storage, Visibility,
};
use redb::{ReadableDatabase, ReadableTable, TableDefinition};

use crate::temp_db::TempDir;

const MIN: u32 = 1 << 30;
const A: &str = "tenant-a";
const B: &str = "tenant-b";
const REVERSE: TableDefinition<(&str, u64), &[u8]> = TableDefinition::new("oid_ledger_reverse");

/// 他者が書けない（0755）出力先。
fn private_dir(label: &str) -> TempDir {
    use std::os::unix::fs::PermissionsExt;
    let d = TempDir::new(label);
    std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o755)).expect("chmod");
    d
}

/// 変更ログを有効にして開く（通常の書き込み・DDL 用）。
fn open_logged(path: &Path) -> EngineCore {
    let mut s = Storage::open(path).expect("open");
    s.enable_change_log().expect("enable change log");
    EngineCore::from_storage(s, Box::new(CpuScalarProvider))
}

/// 変更ログを有効にせず開く（世代進行・昇格・下限の設定用）。
fn open_plain(path: &Path) -> Storage {
    Storage::open(path).expect("open")
}

fn status(path: &Path) -> OidFloorStatus {
    open_plain(path).oid_floor_status().expect("status")
}

fn exec(core: &EngineCore, tenant: &str, sql: &str) -> Result<(), (String, String)> {
    let ctx = PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("tenant");
    let mut session = SessionState::default();
    session.allow_ddl();
    core.execute_sql_in_session(&ctx, &mut session, sql)
        .map(|_| ())
        .map_err(|e| (e.wire_code().to_string(), e.to_string()))
}

fn run(core: &EngineCore, tenant: &str, sql: &str) {
    exec(core, tenant, sql).unwrap_or_else(|(c, m)| panic!("{sql}: {c} {m}"));
}

/// 払い出しの停止による拒否（`55000`）の文言を返す。他の失敗・成功は panic。
fn rejected(core: &EngineCore, tenant: &str, sql: &str) -> String {
    let (code, msg) = exec(core, tenant, sql).expect_err("must be rejected");
    assert_eq!(code, "55000", "{sql}: {msg}");
    msg
}

/// 拒否の応答が 2 テナントで同一で、他者の存在情報・別の拒否の語彙を含まないこと。
fn assert_uniform_rejection(core: &EngineCore, a_sql: &str, b_sql: &str) {
    let ma = rejected(core, A, a_sql);
    let mb = rejected(core, B, b_sql);
    assert_eq!(ma, mb, "the rejection must not depend on the tenant");
    let low = ma.to_lowercase();
    for needle in [
        A,
        B,
        "0a000",
        "not supported",
        "unsupported",
        "s.t9",
        "s.u9",
    ] {
        assert!(!low.contains(needle), "leaked {needle:?}: {ma}");
    }
}

/// 最新の LSN（ずらしを決め打ちしない）。
fn last_lsn(core: &EngineCore) -> u64 {
    core.read_change_log_from(1, 0, usize::MAX)
        .expect("read")
        .current_lsn
}

fn read_from(core: &EngineCore, from: u64) -> Vec<(u64, Vec<u8>)> {
    core.read_change_log_from(from, 100_000, usize::MAX)
        .expect("read")
        .records
}

/// 台帳の逆引き表にある OID の集合（DB を閉じてから呼ぶ）。表が無ければ空。
fn reverse_oids(path: &Path) -> BTreeSet<u64> {
    let db = redb::Database::open(path).expect("open redb");
    let r = db.begin_read().expect("read");
    let Ok(t) = r.open_table(REVERSE) else {
        return BTreeSet::new();
    };
    t.iter()
        .expect("iter")
        .map(|e| e.expect("entry").0.value().1)
        .collect()
}

/// 与えられる最小の下限（`minimum`）を `extra` だけ超えた値。
fn floor_above(path: &Path, extra: u32) -> u32 {
    status(path).minimum + extra
}

struct Primary {
    _dir: TempDir,
    db: PathBuf,
    base: PathBuf,
    base_end: u64,
}

/// プライマリ（変更ログ有効）を作り、`CREATE SCHEMA s` と `s.t1` の後にベースを取って閉じる。
fn primary(label: &str) -> Primary {
    let dir = private_dir(label);
    let db = dir.path().join("primary.redb");
    let base = dir.path().join("base.redb");
    let core = open_logged(&db);
    run(&core, A, "CREATE SCHEMA s");
    run(&core, A, "CREATE TABLE s.t1 (a TEXT)");
    run(&core, B, "CREATE SCHEMA s");
    core.export_snapshot(&base).expect("snapshot");
    let base_end = chain_point_of(&base).expect("chain point").end_lsn;
    drop(core);
    Primary {
        _dir: dir,
        db,
        base,
        base_end,
    }
}

fn archive_all(core: &EngineCore, dir: &Path) {
    let report = core
        .archive_change_log(&ArchiveOptions::new(dir))
        .expect("archive");
    assert!(!report.skipped);
}

/// ベースの複製へ `target` まで再生する（`wire-server restore` の前半）。
fn replay(p: &Primary, arc: &Path, name: &str, target: u64) -> (TempDir, PathBuf) {
    let work = private_dir(name);
    let dest = work.path().join("restored.redb");
    std::fs::copy(&p.base, &dest).expect("copy base");
    let sum = restore_to_point(&dest, &[], Some(arc), PitrTarget::Lsn(target)).expect("restore");
    assert_eq!(sum.last_lsn, target);
    (work, dest)
}

// intentional: docs/design/system-catalog-tenant-boundary.md
// 復元の完了点で払い出しを止め、2 テナントに同一の 55000 を返す（fail-closed。0A000 でないことも確かめる）。
#[test]
fn pitr_completion_marks_and_ddl_is_rejected_until_a_floor_is_set() {
    let p = primary("oid-replay-pitr");
    let arc = private_dir("oid-replay-pitr-arc");
    let core = open_logged(&p.db);
    run(&core, A, "CREATE TABLE s.t2 (a TEXT)");
    let stop = last_lsn(&core);
    run(&core, A, "CREATE TABLE s.t3 (a TEXT)");
    run(&core, B, "CREATE TABLE s.u1 (a TEXT)");
    archive_all(&core, arc.path());
    drop(core);
    let src_oids = reverse_oids(&p.db);
    let src_min = status(&p.db).minimum;

    let (_work, restored) = replay(&p, arc.path(), "oid-replay-pitr-dst", stop);
    // 再生そのものは印を付けない。停止点より後の払い出しは再生されない。
    assert!(!status(&restored).suspended);
    let at_stop = reverse_oids(&restored);
    assert!(at_stop.is_subset(&src_oids));
    let post_stop: BTreeSet<u64> = src_oids.difference(&at_stop).copied().collect();
    assert!(!post_stop.is_empty());

    // 完了点（`wire-server restore` の後半）で印が付く。
    open_plain(&restored)
        .advance_restore_generation()
        .expect("advance");
    let st = status(&restored);
    assert!(st.suspended);
    assert!(st.minimum <= src_min);

    // 印がある間、OID を要る DDL は拒否され、台帳に行を残さない。共有の public は書ける。
    let core = open_logged(&restored);
    assert_uniform_rejection(
        &core,
        "CREATE TABLE s.t9 (a TEXT)",
        "CREATE TABLE s.u9 (a TEXT)",
    );
    run(&core, A, "CREATE TABLE p (a TEXT)");
    drop(core);
    assert_eq!(reverse_oids(&restored), at_stop);

    // 下限の検証: 最小値未満は拒否され、印も残る。
    let mut s = open_plain(&restored);
    let min = s.oid_floor_status().expect("status").minimum;
    assert!(matches!(
        s.set_oid_floor(min - 1),
        Err(OidFloorError::BelowMinimum)
    ));
    assert!(s.oid_floor_status().expect("status").suspended);
    let resumed = s.set_oid_floor(src_min.max(min)).expect("set floor");
    assert!(!resumed.suspended);
    drop(s);

    // 再開: 復元元が停止点の後に払い出した値を再利用しない。
    let core = open_logged(&restored);
    run(&core, A, "CREATE TABLE s.t9 (a TEXT)");
    run(&core, B, "CREATE TABLE s.u9 (a TEXT)");
    drop(core);
    let fresh: BTreeSet<u64> = reverse_oids(&restored)
        .difference(&at_stop)
        .copied()
        .collect();
    assert!(!fresh.is_empty());
    assert!(fresh.iter().all(|o| *o >= u64::from(src_min.max(min))));
    assert!(fresh.is_disjoint(&post_stop));
}

// 公開済みの下限は、PITR の完了点が印を付けるときに取り込まれる（停止点が公開の前なら取り込まれない）。
#[test]
fn pitr_past_the_published_floor_takes_it_into_the_mark() {
    let p = primary("oid-replay-pub");
    let arc = private_dir("oid-replay-pub-arc");
    let core = open_logged(&p.db);
    run(&core, A, "CREATE TABLE s.t2 (a TEXT)");
    let l_ddl = last_lsn(&core);
    drop(core);
    let floor = floor_above(&p.db, 5000);
    open_plain(&p.db).set_oid_floor(floor).expect("set floor");
    let core = open_logged(&p.db);
    let l_pub = last_lsn(&core);
    assert!(l_pub > l_ddl, "the floor must be published as a record");
    run(&core, A, "CREATE TABLE s.t3 (a TEXT)");
    archive_all(&core, arc.path());
    drop(core);

    let (_w1, before) = replay(&p, arc.path(), "oid-replay-pub-dst1", l_ddl);
    open_plain(&before)
        .advance_restore_generation()
        .expect("advance");
    let st = status(&before);
    assert!(
        st.suspended && st.floor < floor && st.minimum < floor,
        "{st:?}"
    );

    let (_w2, after) = replay(&p, arc.path(), "oid-replay-pub-dst2", l_pub);
    open_plain(&after)
        .advance_restore_generation()
        .expect("advance");
    let st = status(&after);
    assert!(st.suspended && st.floor >= floor, "{st:?}");
    assert!(matches!(
        open_plain(&after).set_oid_floor(floor - 1),
        Err(OidFloorError::BelowMinimum)
    ));
}

// intentional: docs/design/system-catalog-tenant-boundary.md
// 昇格で払い出しを止め、2 テナントに同一の 55000 を返す（fail-closed。0A000 でないことも確かめる）。
#[test]
fn replica_apply_carries_the_floor_value_but_not_the_mark() {
    let p = primary("oid-replay-replica");
    let floor = floor_above(&p.db, 5000);
    let mut primary_storage = open_plain(&p.db);
    primary_storage.set_oid_floor(floor).expect("set floor");
    let st = primary_storage.oid_floor_status().expect("status");
    assert!(!st.suspended && st.floor == floor);
    drop(primary_storage);

    // 有効化の直後に、下限の公開だけがレコードとして残る。
    let core = open_logged(&p.db);
    let pub_batch = read_from(&core, p.base_end + 1);
    assert!(!pub_batch.is_empty(), "the floor must be published");
    let pub_end = pub_batch.last().expect("record").0;
    run(&core, A, "CREATE TABLE s.t2 (a TEXT)");
    run(&core, B, "CREATE TABLE s.u1 (a TEXT)");
    let rest = read_from(&core, pub_end + 1);
    assert!(!rest.is_empty());
    drop(core);
    let src_oids = reverse_oids(&p.db);

    // 公開分だけを適用: 状態行（印・局所の下限）は運ばれず、下限の値だけが運ばれる。
    let replica = &p.base;
    let r = open_plain(replica);
    r.apply_replicated_records(&pub_batch).expect("apply");
    drop(r);
    let st = status(replica);
    assert!(!st.suspended && st.floor == MIN, "{st:?}");
    assert!(st.minimum >= floor, "{st:?}");

    open_plain(replica)
        .apply_replicated_records(&rest)
        .expect("apply rest");
    let st = status(replica);
    assert!(!st.suspended && st.floor == MIN, "{st:?}");
    assert_eq!(reverse_oids(replica), src_oids, "the ledger is carried");

    // 昇格で印が付き、下限の値は引き継がれる。
    open_plain(replica).promote_replica().expect("promote");
    let st = status(replica);
    assert!(st.suspended && st.floor >= floor, "{st:?}");

    let core = open_logged(replica);
    assert_uniform_rejection(
        &core,
        "CREATE TABLE s.t9 (a TEXT)",
        "CREATE TABLE s.u9 (a TEXT)",
    );
    drop(core);
    assert_eq!(reverse_oids(replica), src_oids);

    let mut s = open_plain(replica);
    let min = s.oid_floor_status().expect("status").minimum;
    assert!(matches!(
        s.set_oid_floor(min - 1),
        Err(OidFloorError::BelowMinimum)
    ));
    assert!(!s.set_oid_floor(min).expect("resume").suspended);
    drop(s);

    let core = open_logged(replica);
    run(&core, A, "CREATE TABLE s.t9 (a TEXT)");
    run(&core, B, "CREATE TABLE s.u9 (a TEXT)");
    drop(core);
    let fresh: BTreeSet<u64> = reverse_oids(replica)
        .difference(&src_oids)
        .copied()
        .collect();
    assert!(!fresh.is_empty());
    assert!(fresh.iter().all(|o| *o >= u64::from(min)));
}
