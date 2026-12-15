//! OID の先取りの上限の媒体（主 DB の表・別 redb ファイル・追記ファイル）の commit 時間を比べる手動ベンチ
//! （Issue #4375。設計記録: `docs/design/system-catalog-tenant-boundary.md` D4）。情報提供専用で、`make ci` には含めない。
//!
//! 測る項目: (a) `CREATE TABLE` 1 文の autocommit、(b) 主 DB の 1 行更新の commit（既存データ量 2 条件）、
//! (c) 別 redb ファイルの 1 行更新の commit、(d) 8 バイト追記と fdatasync。p50・p95・p99 を出す。
//! `/tmp` は tmpfs で同期の計測にならないため、ディスク上のディレクトリを環境変数 `BENCH_OID_DIR` で渡す
//! （未指定なら中止）。作ったファイルは終了時に消す。

#![allow(clippy::disallowed_methods)] // 比較用に素の redb を直接使う

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::mode::SessionState;
use engine::storage::{Storage, Visibility};
use redb::{Database, TableDefinition};

const T: TableDefinition<&str, &[u8]> = TableDefinition::new("oid_ledger_scope");
const BULK: TableDefinition<u64, &[u8]> = TableDefinition::new("bulk");
const ITERS: usize = 300;

fn report(label: &str, mut v: Vec<Duration>) {
    v.sort();
    let q = |p: f64| v[((v.len() as f64 * p) as usize).min(v.len() - 1)];
    println!(
        "{label:<44} n={:<4} p50={:>9.1}us p95={:>9.1}us p99={:>9.1}us",
        v.len(),
        q(0.50).as_secs_f64() * 1e6,
        q(0.95).as_secs_f64() * 1e6,
        q(0.99).as_secs_f64() * 1e6
    );
}

fn redb_update(path: &Path, bulk_rows: u64) -> Vec<Duration> {
    let db = Database::create(path).expect("create");
    if bulk_rows > 0 {
        let w = db.begin_write().expect("w");
        {
            let mut t = w.open_table(BULK).expect("t");
            for i in 0..bulk_rows {
                t.insert(i, [7u8; 128].as_slice()).expect("ins");
            }
        }
        w.commit().expect("c");
    }
    (0..ITERS)
        .map(|i| {
            let start = Instant::now();
            let w = db.begin_write().expect("w");
            {
                let mut t = w.open_table(T).expect("t");
                t.insert("tenant", (i as u64).to_le_bytes().as_slice())
                    .expect("ins");
            }
            w.commit().expect("c");
            start.elapsed()
        })
        .collect()
}

fn main() {
    let Some(dir) = std::env::var_os("BENCH_OID_DIR").map(PathBuf::from) else {
        eprintln!("BENCH_OID_DIR (a directory on a real disk, not tmpfs) is required");
        std::process::exit(2);
    };
    let work = dir.join(format!("oid-prefetch-bench-{}", std::process::id()));
    std::fs::create_dir_all(&work).expect("mkdir");
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&work, std::fs::Permissions::from_mode(0o700)).expect("chmod");
    }
    println!("dir={} (must be a real disk)", work.display());

    let storage = Storage::open(work.join("a.redb")).expect("open");
    let core = engine::core::EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    let ctx =
        PolicyContext::with_visibilities("tenant-a", [Visibility::Public, Visibility::Private])
            .expect("ctx");
    let mut s = SessionState::default();
    s.allow_ddl();
    let a: Vec<Duration> = (0..ITERS)
        .map(|i| {
            let start = Instant::now();
            core.execute_sql_in_session(&ctx, &mut s, &format!("CREATE TABLE t{i} (a INTEGER)"))
                .expect("create");
            start.elapsed()
        })
        .collect();
    report("(a) CREATE TABLE autocommit", a);
    drop(core);

    report(
        "(b) main-db row update, empty db",
        redb_update(&work.join("b0.redb"), 0),
    );
    report(
        "(b) main-db row update, 200k rows",
        redb_update(&work.join("b1.redb"), 200_000),
    );
    report(
        "(c) separate redb file row update",
        redb_update(&work.join("c.redb"), 0),
    );

    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(work.join("d.log"))
        .expect("open");
    let d: Vec<Duration> = (0..ITERS)
        .map(|i| {
            let start = Instant::now();
            f.write_all(&(i as u64).to_le_bytes()).expect("write");
            f.sync_data().expect("sync");
            start.elapsed()
        })
        .collect();
    report("(d) append 8 bytes + fdatasync", d);

    std::fs::remove_dir_all(&work).expect("cleanup");
}
