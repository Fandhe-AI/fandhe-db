//! 共有の `public` のオブジェクトの OID の払い出し方式（案 a・案 d）の手動計測
//! （Issue #4384。設計記録: `docs/design/system-catalog-tenant-boundary.md` D4）。情報提供専用で、`make ci` には含めない。
//!
//! (A) 案 a: 他テナントの `public` のオブジェクト数 P への追いつきの付与の commit 時間（書き込み件数は P に比例）。
//! (D) 案 d: 占有（生存と墓標を半数ずつ）を 0・T/2・T にした表への、k 個の候補の点引きと m 個の予約行の commit。
//! (B) 基準: `CREATE TABLE` 1 文の autocommit。判定は m = 10 の Δp50・Δp95 が基準の p50 の 5% 以下（3 回とも）。
//! `/tmp` は tmpfs のため、ディスク上のディレクトリを環境変数 `BENCH_OID_DIR` で渡す（未指定なら中止）。

#![allow(clippy::disallowed_methods)] // 比較用に素の redb を直接使う

use std::path::PathBuf;
use std::time::{Duration, Instant};

use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::mode::SessionState;
use engine::storage::{Storage, Visibility};
use redb::{Database, ReadableTable as _, TableDefinition};

const FWD: TableDefinition<&[u8], u64> = TableDefinition::new("fwd");
const REV: TableDefinition<u64, &[u8]> = TableDefinition::new("rev");
const POOL: TableDefinition<u64, &[u8]> = TableDefinition::new("pool");
const RESERVED: TableDefinition<u64, &[u8]> = TableDefinition::new("reserved");
const ITERS: usize = 300;
const K: usize = 8;
const LOW: u64 = 16384;
const HIGH: u64 = 1 << 30;

fn pct(v: &[Duration], p: f64) -> f64 {
    v[((v.len() as f64 * p) as usize).min(v.len() - 1)].as_secs_f64() * 1e6
}

fn report(label: &str, v: &mut [Duration]) -> (f64, f64) {
    v.sort();
    let (p50, p95, p99) = (pct(v, 0.50), pct(v, 0.95), pct(v, 0.99));
    println!(
        "{label:<46} n={:<4} p50={p50:>9.1}us p95={p95:>9.1}us p99={p99:>9.1}us",
        v.len()
    );
    (p50, p95)
}

/// 周期 2^30 の全単射（LCG）。重複なく 2^30 未満の値を並べる。
fn lcg(x: u64) -> u64 {
    (x.wrapping_mul(1_103_515_245).wrapping_add(12_345)) & (HIGH - 1)
}

fn xorshift(s: &mut u64) -> u64 {
    *s ^= *s << 13;
    *s ^= *s >> 7;
    *s ^= *s << 17;
    *s
}

/// 棄却法で `[LOW, HIGH)` を一様に引く。
fn draw(s: &mut u64) -> u64 {
    loop {
        let v = xorshift(s) & (HIGH - 1);
        if v >= LOW {
            return v;
        }
    }
}

/// `iter` 回目の計測。鍵は反復ごとに重ならず、毎回すべて新規の付与（上書きを含まない）になる。
fn case_a(db: &Database, p: usize, iter: usize) -> Duration {
    let start = Instant::now();
    let w = db.begin_write().expect("w");
    {
        let mut f = w.open_table(FWD).expect("f");
        let mut r = w.open_table(REV).expect("r");
        for i in iter * p..(iter + 1) * p {
            let key = format!("tenant-a\0public\0t{i}");
            let oid = 2_000_000_000 + i as u64;
            assert!(f.insert(key.as_bytes(), oid).expect("ins").is_none());
            assert!(r.insert(oid, key.as_bytes()).expect("ins").is_none());
        }
    }
    w.commit().expect("c");
    start.elapsed()
}

fn fill(db: &Database, state: &mut (u64, u64), target: u64) {
    while state.1 < target {
        let w = db.begin_write().expect("w");
        {
            let mut t = w.open_table(POOL).expect("t");
            for _ in 0..(1u64 << 20).min(target - state.1) {
                state.0 = lcg(state.0);
                while state.0 < LOW {
                    state.0 = lcg(state.0);
                }
                let tomb: &[u8] = if state.1.is_multiple_of(2) { b"x" } else { b"" };
                t.insert(state.0, tomb).expect("ins");
                state.1 += 1;
            }
        }
        w.commit().expect("c");
    }
}

/// 予約表を空にして作り直す。各計測を同じ初期状態（予約 0 行）から始めるため。
fn reset_reserved(db: &Database) {
    let w = db.begin_write().expect("w");
    w.delete_table(RESERVED).expect("delete");
    w.open_table(RESERVED).expect("create");
    w.commit().expect("c");
}

fn case_d(db: &Database, m: usize) -> Vec<Duration> {
    reset_reserved(db);
    let mut seed = 0x9E37_79B9_7F4A_7C15u64 ^ m as u64;
    (0..ITERS)
        .map(|_| {
            let start = Instant::now();
            let w = db.begin_write().expect("w");
            {
                let pool = w.open_table(POOL).expect("pool");
                let mut res = w.open_table(RESERVED).expect("res");
                let mut got = 0;
                let mut attempts = 0usize;
                while got < m {
                    attempts += 1;
                    assert!(attempts <= m * 1000, "case_d: pool too dense to draw");
                    let mut chosen = None;
                    for _ in 0..K {
                        let c = draw(&mut seed);
                        // 占有（POOL）にも既存の予約にも無い値だけを採る（上書きで新規付与に見せない）。
                        if pool.get(c).expect("get").is_none() && res.get(c).expect("get").is_none()
                        {
                            chosen = Some(c);
                            break;
                        }
                    }
                    if let Some(c) = chosen {
                        assert!(res.insert(c, b"r".as_slice()).expect("ins").is_none());
                        got += 1;
                    }
                }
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
    let work = dir.join(format!("shared-public-oid-bench-{}", std::process::id()));
    std::fs::create_dir_all(&work).expect("mkdir");
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&work, std::fs::Permissions::from_mode(0o700)).expect("chmod");
    }
    println!("dir={} (must be a real disk)", work.display());

    // (B) 基準
    let storage = Storage::open(work.join("b.redb")).expect("open");
    let core = engine::core::EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    let ctx =
        PolicyContext::with_visibilities("tenant-a", [Visibility::Public, Visibility::Private])
            .expect("ctx");
    let mut s = SessionState::default();
    s.allow_ddl();
    let mut base: Vec<Duration> = (0..ITERS)
        .map(|i| {
            let start = Instant::now();
            core.execute_sql_in_session(&ctx, &mut s, &format!("CREATE TABLE t{i} (a INTEGER)"))
                .expect("create");
            start.elapsed()
        })
        .collect();
    let (base_p50, _) = report("(B) CREATE TABLE autocommit", &mut base);
    drop(core);

    // (A) 案 a
    for p in [0usize, 64, 1024] {
        let db = Database::create(work.join(format!("a{p}.redb"))).expect("create");
        let mut v: Vec<Duration> = (0..10).map(|i| case_a(&db, p, i)).collect();
        report(
            &format!("(A) catch-up grant commit P={p} (writes={})", p * 2),
            &mut v,
        );
    }

    // (D) 案 d
    for total in [1u64 << 20, 1 << 24] {
        let db = Database::create(work.join(format!("d{total}.redb"))).expect("create");
        let mut state = (1u64, 0u64);
        let mut zero = (0.0, 0.0);
        for occ in [0, total / 2, total] {
            fill(&db, &mut state, occ);
            for m in [1usize, 10, 356] {
                let mut v = case_d(&db, m);
                let (p50, p95) = report(
                    &format!("(D) T=2^{} occ={occ} m={m}", total.trailing_zeros()),
                    &mut v,
                );
                if m == 10 {
                    if occ == 0 {
                        zero = (p50, p95);
                    } else {
                        let lim = 0.05 * base_p50;
                        let (d50, d95) = (p50 - zero.0, p95 - zero.1);
                        println!(
                            "    delta_p50={d50:.1}us delta_p95={d95:.1}us limit={lim:.1}us -> {}",
                            if d50 <= lim && d95 <= lim {
                                "PASS"
                            } else {
                                "FAIL"
                            }
                        );
                    }
                }
            }
        }
    }

    std::fs::remove_dir_all(&work).expect("cleanup");
}
