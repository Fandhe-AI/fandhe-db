//! 持ち越した（`WITH HOLD`）カーソルの保持中の常駐量と、`FETCH ALL` の応答を生成するときの
//! ピークを RSS で実測し、課金値（`estimate_result_bytes` の概算）との係数を出す
//! （Issue #4411。方式・手順の詳細は `docs/design/sql-cursor-with-hold.md` の D5「実測（#4411）」）。
//!
//! `BENCH_HELD_CURSOR_CONNECTIONS`（既定 1）で、複数の接続が順に持ち越したときの全体と
//! 接続あたりの RSS 増分も出す。
//! 親プロセスが自身を再実行し、子プロセス 1 つで 1 データ点を測る。投入は別プロセスで行う。
//! `unsafe` とカウンティング allocator は使わない。`/proc` が読めない・`clear_refs` が効かない
//! 点は `unavailable` として数値を出さない（fail-closed）。
//! 情報提供専用で CI へは配線せず、`GITHUB_ACTIONS` 下では起動直後に拒否する。
//! 実行: `cargo bench -p fandhe-db-wire-server --bench held_cursor_memory_bench --features bench-internals`。

#[path = "../tests/common/mod.rs"]
mod common;

#[allow(dead_code)]
#[path = "../../engine/benches/harness/proc_stats.rs"]
mod proc_stats;

#[path = "../../engine/src/test_util/temp_db.rs"]
mod temp_db;

use std::io::Read;
use std::net::TcpStream;
use std::sync::Arc;
use std::time::Duration;

use engine::catalog::{ColumnDef, ColumnType, TableSchema};
use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::result_limits::ResultLimits;
use engine::sql::mode::SessionState;
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};
use temp_db::{unique_db_path, CleanupGuard};

const TENANT: &str = "tenant-a";
const TABLE: &str = "held_bench";
const CHILD_ENV: &str = "BENCH_HELD_CURSOR_CHILD";
const RUN_ENV: &str = "BENCH_HELD_CURSOR_RUN";
const ROUNDS_ENV: &str = "BENCH_HELD_CURSOR_ROUNDS";
const ROWS_ENV: &str = "BENCH_HELD_CURSOR_ROWS";
const SEED_ENV: &str = "BENCH_HELD_CURSOR_SEED_DB";
const WARMUP_ENV: &str = "BENCH_HELD_CURSOR_WARMUP";
const MMAP_THRESHOLD_BYTES: &str = "1048576";
const CURSORS_ENV: &str = "BENCH_HELD_CURSOR_CURSORS";
const MAX_CURSORS: usize = 16;
const CONNECTIONS_ENV: &str = "BENCH_HELD_CURSOR_CONNECTIONS";
const MAX_CONNECTIONS: usize = 16;
const PROFILES_ENV: &str = "BENCH_HELD_CURSOR_PROFILES";
const DEFAULT_ROUNDS: usize = 5;
const MAX_ROUNDS: usize = 50;
const INSERT_BATCH_ROWS: usize = 200;
const READ_BUF_BYTES: usize = 64 * 1024;
const MAX_ROWS: usize = 100_000;
const IO_TIMEOUT: Duration = Duration::from_secs(300);

fn fail_closed(msg: impl std::fmt::Display) -> ! {
    eprintln!("held_cursor_memory_bench: {msg}");
    std::process::exit(1);
}

/// 列型の組み合わせ 1 つ分の定義。
struct Profile {
    name: &'static str,
    rows: usize,
    vec_dim: u32,
    columns: Vec<(String, ColumnType)>,
    /// `INSERT` の列名並び（`id`・`embedding` に続く列）。省略した列は NULL になる。
    insert_columns: Vec<String>,
    value_fn: fn(usize) -> Vec<String>,
}

const PROFILE_NAMES: [&str; 6] = [
    "p1_fixed_numeric",
    "p2_short_text",
    "p3_long_text",
    "p4_bit4096",
    "p5_null_heavy",
    "p6_vector128",
];

fn named(prefix: &str, n: usize) -> Vec<String> {
    (0..n).map(|i| format!("{prefix}{i}")).collect()
}

fn profile(name: &str) -> Option<Profile> {
    let p = match name {
        "p1_fixed_numeric" => {
            let mut columns = Vec::new();
            for (prefix, ty) in [
                ("a", ColumnType::BigInt),
                ("b", ColumnType::Integer),
                ("c", ColumnType::Double),
                ("d", ColumnType::Timestamp),
            ] {
                for col in named(prefix, 4) {
                    columns.push((col, ty.clone()));
                }
            }
            let insert_columns = columns.iter().map(|(n, _)| n.clone()).collect();
            Profile {
                name: PROFILE_NAMES[0],
                rows: 6_500,
                vec_dim: 2,
                columns,
                insert_columns,
                value_fn: |i| {
                    let mut v = Vec::new();
                    v.extend((0..4).map(|k| format!("{}", i + k)));
                    v.extend((0..4).map(|k| format!("{}", (i + k) % 100_000)));
                    v.extend((0..4).map(|k| format!("{}.5", i + k)));
                    v.extend((0..4).map(|_| "'2024-01-01 00:00:00'".to_string()));
                    v
                },
            }
        }
        "p2_short_text" => {
            let cols = named("t", 8);
            Profile {
                name: PROFILE_NAMES[1],
                rows: 10_000,
                vec_dim: 2,
                columns: cols.iter().map(|c| (c.clone(), ColumnType::Text)).collect(),
                insert_columns: cols,
                value_fn: |i| (0..8).map(|k| format!("'row{i:07}-c{k}'")).collect(),
            }
        }
        "p3_long_text" => Profile {
            name: PROFILE_NAMES[2],
            rows: 6_000,
            vec_dim: 2,
            columns: vec![("body".into(), ColumnType::Text)],
            insert_columns: vec!["body".into()],
            value_fn: |i| vec![format!("'{}{i:024}'", "x".repeat(1000))],
        },
        "p4_bit4096" => Profile {
            name: PROFILE_NAMES[3],
            rows: 1_750,
            vec_dim: 2,
            columns: vec![("bits".into(), ColumnType::Bit(4096))],
            insert_columns: vec!["bits".into()],
            value_fn: |i| {
                let s: String = (0..4096)
                    .map(|k| if (i + k) % 3 == 0 { '1' } else { '0' })
                    .collect();
                vec![format!("'{s}'")]
            },
        },
        "p5_null_heavy" => {
            let cols = named("n", 200);
            Profile {
                name: PROFILE_NAMES[4],
                rows: 600,
                vec_dim: 2,
                columns: cols
                    .iter()
                    .map(|c| (c.clone(), ColumnType::BigInt))
                    .collect(),
                // 先頭 1 列だけ値を持ち、残り 199 列は INSERT で省略して NULL にする。
                insert_columns: vec!["n0".into()],
                value_fn: |i| vec![format!("{i}")],
            }
        }
        "p6_vector128" => Profile {
            name: PROFILE_NAMES[5],
            rows: 11_000,
            vec_dim: 128,
            columns: vec![],
            insert_columns: vec![],
            value_fn: |_| vec![],
        },
        _ => return None,
    };
    Some(p)
}

impl Profile {
    fn select_list(&self) -> String {
        let mut cols = vec!["id".to_string()];
        cols.extend(self.columns.iter().map(|(n, _)| n.clone()));
        if self.vec_dim > 2 {
            cols.push("embedding".to_string());
        }
        cols.join(", ")
    }

    fn vector_literal(&self, i: usize) -> String {
        let vals: Vec<String> = (0..self.vec_dim as usize)
            .map(|k| format!("{}.25", (i + k) % 7))
            .collect();
        format!("'[{}]'", vals.join(","))
    }
}

/// `/proc/self/clear_refs` へ `5` を書き、`VmHWM` を現在の RSS へ戻す（Linux 4.0 以降）。
/// 戻ったと確認できた `VmHWM`（kB）を返す。書けない・戻らないときは `None`。
fn reset_hwm(rss_kb: u64) -> Option<u64> {
    std::fs::write("/proc/self/clear_refs", "5").ok()?;
    let hwm = proc_stats::read_vm_hwm_kb()?;
    // ページ粒度と他スレッドの揺らぎを見込み、現在の RSS の 1 MiB 以内を「戻った」とみなす。
    (hwm <= rss_kb.saturating_add(1024)).then_some(hwm)
}

/// 応答を `ReadyForQuery`（'Z'）まで固定長バッファで読み捨て、`DataRow`（'D'）の数を返す。
/// `ErrorResponse`（'E'）は失敗として返す（fail-closed）。長さフィールドで確保しない。
fn drain_until_ready(stream: &mut TcpStream, buf: &mut [u8]) -> Result<usize, String> {
    let mut data_rows = 0usize;
    let mut error_text: Option<String> = None;
    loop {
        let mut header = [0u8; 5];
        stream
            .read_exact(&mut header)
            .map_err(|e| format!("read header: {e}"))?;
        let [kind, l0, l1, l2, l3] = header;
        let len = u32::from_be_bytes([l0, l1, l2, l3]);
        let mut remaining = usize::try_from(len.checked_sub(4).ok_or("bad message length")?)
            .map_err(|_| "bad message length".to_string())?;
        if kind == b'D' {
            data_rows = data_rows.checked_add(1).ok_or("row count overflow")?;
        }
        let mut first_chunk = true;
        while remaining > 0 {
            let want = remaining.min(buf.len());
            let chunk = buf.get_mut(..want).ok_or("buffer slice")?;
            stream
                .read_exact(chunk)
                .map_err(|e| format!("read body: {e}"))?;
            if kind == b'E' && first_chunk {
                // 診断用に先頭 256 バイトだけ文字列化する（ErrorResponse は計測の失敗として扱う）。
                let head = chunk.get(..chunk.len().min(256)).unwrap_or(&[]);
                error_text = Some(String::from_utf8_lossy(head).replace('\0', " "));
            }
            first_chunk = false;
            remaining = remaining.checked_sub(want).ok_or("length underflow")?;
        }
        if kind == b'Z' {
            return match error_text {
                Some(t) => Err(format!("ErrorResponse: {t}")),
                None => Ok(data_rows),
            };
        }
    }
}

fn run_query(stream: &mut TcpStream, buf: &mut [u8], sql: &str) -> Result<usize, String> {
    common::send_simple_query(stream, sql);
    drain_until_ready(stream, buf).map_err(|e| format!("{sql}: {e}"))
}

/// 1 回の測定で持ち越す同一カーソルの本数（2〜`MAX_CURSORS`。既定 2）。
fn cursors_per_run() -> usize {
    match std::env::var(CURSORS_ENV) {
        Ok(v) => match v.trim().parse::<usize>() {
            Ok(n) if (2..=MAX_CURSORS).contains(&n) => n,
            _ => fail_closed(format!("{CURSORS_ENV} must be 2..={MAX_CURSORS}")),
        },
        Err(_) => 2,
    }
}

/// 持ち越しを行う接続の数（1〜`MAX_CONNECTIONS`。既定 1）。範囲外は失敗にする。
fn connections_per_run() -> usize {
    match std::env::var(CONNECTIONS_ENV) {
        Ok(v) => match v.trim().parse::<usize>() {
            Ok(n) if (1..=MAX_CONNECTIONS).contains(&n) => n,
            _ => fail_closed(format!("{CONNECTIONS_ENV} must be 1..={MAX_CONNECTIONS}")),
        },
        Err(_) => 1,
    }
}

fn kb(v: Option<u64>, what: &str) -> u64 {
    v.unwrap_or_else(|| fail_closed(format!("unavailable: {what}")))
}

/// 行数の上書き（課金値を 16 MiB の手前へ寄せる調整用。上限は結果行数のハード上限）を反映した定義。
fn load_profile(profile_name: &str) -> Profile {
    let mut p = profile(profile_name).unwrap_or_else(|| fail_closed("unknown profile"));
    if let Ok(v) = std::env::var(ROWS_ENV) {
        match v.trim().parse::<usize>() {
            Ok(n) if (1..=MAX_ROWS).contains(&n) => p.rows = n,
            _ => fail_closed(format!("{ROWS_ENV} must be 1..={MAX_ROWS}")),
        }
    }
    p
}

fn seed_ctx() -> PolicyContext {
    PolicyContext::with_visibilities(TENANT, [Visibility::Public, Visibility::Private])
        .unwrap_or_else(|e| fail_closed(format!("ctx: {e:?}")))
}

/// 投入専用のプロセス。投入で使った確保が計測プロセスの allocator へ残らないよう、
/// 表の作成とデータの投入は別プロセスで行って終了する。
fn seed(profile_name: &str, path: &std::path::Path) {
    let p = load_profile(profile_name);
    let storage = Storage::open(path).unwrap_or_else(|e| fail_closed(format!("open: {e:?}")));
    let mut defs = vec![ColumnDef::new(
        "embedding",
        ColumnType::Vector(p.vec_dim),
        false,
    )];
    defs.extend(
        p.columns
            .iter()
            .map(|(n, t)| ColumnDef::new(n.as_str(), t.clone(), true)),
    );
    storage
        .create_table(&TableSchema::new(TABLE, defs))
        .unwrap_or_else(|e| fail_closed(format!("create_table: {e:?}")));
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    let ctx = seed_ctx();
    let mut session = SessionState::default();
    let mut col_list = vec!["id".to_string(), "embedding".to_string()];
    col_list.extend(p.insert_columns.iter().cloned());
    let col_list = col_list.join(", ");
    let mut start = 0usize;
    while start < p.rows {
        let end = (start + INSERT_BATCH_ROWS).min(p.rows);
        let tuples: Vec<String> = (start..end)
            .map(|i| {
                let mut vals = vec![format!("{}", i + 1), p.vector_literal(i)];
                vals.extend((p.value_fn)(i));
                format!("({})", vals.join(", "))
            })
            .collect();
        let sql = format!(
            "INSERT INTO {TABLE} ({col_list}) VALUES {} USING OPERATION_ID 'seed-{start}'",
            tuples.join(", ")
        );
        core.execute_sql_in_session(&ctx, &mut session, &sql)
            .unwrap_or_else(|e| fail_closed(format!("seed: {e}")));
        start = end;
    }
}

fn child(profile_name: &str, run: usize) {
    let p = load_profile(profile_name);
    let path = unique_db_path("issue4411-held-cursor-memory");
    let _guard = CleanupGuard(path.clone());
    let exe = std::env::current_exe().unwrap_or_else(|e| fail_closed(format!("exe: {e}")));
    let status = std::process::Command::new(exe)
        .env(CHILD_ENV, profile_name)
        .env(SEED_ENV, &path)
        .status()
        .unwrap_or_else(|e| fail_closed(format!("spawn seeder: {e}")));
    if !status.success() {
        fail_closed("seeder failed");
    }
    let storage = Storage::open(&path).unwrap_or_else(|e| fail_closed(format!("open: {e:?}")));
    let core = Arc::new(
        EngineCore::from_storage(storage, Box::new(CpuScalarProvider))
            .with_result_limits(ResultLimits::new(MAX_ROWS)),
    );

    let users_path = common::write_user_store_file(&[("bench", TENANT, "bench")]);
    let conns = connections_per_run();
    let (addr, _limiter) = common::spawn_server_with_engine_and_limits(
        &users_path,
        Arc::clone(&core),
        conns.max(4),
        IO_TIMEOUT,
        wire_server::limits::SessionLimits::default(),
    );
    let connect = || {
        let stream = common::authenticate_to_ready_for_query(addr, "bench", "bench");
        stream
            .set_read_timeout(Some(IO_TIMEOUT))
            .unwrap_or_else(|e| fail_closed(format!("timeout: {e}")));
        stream
    };
    let mut stream = connect();
    // 追加の接続も R0 より前に確立し、接続そのものの確保を増分へ混ぜない。
    let mut others: Vec<TcpStream> = (1..conns).map(|_| connect()).collect();
    let mut buf = vec![0u8; READ_BUF_BYTES];
    let select = format!("SELECT {} FROM {TABLE}", p.select_list());

    // 接続・セッション状態の確保を R0 に含めるため小さな読み取りを流す。`none`（既定）は
    // 1 行だけ読む。`count` は表全体を走査する集計を流す（走査で作った一時領域が allocator に
    // 残って後続の確保に再利用され、常駐量が過小に出るため感度確認用）。
    let warmup = match std::env::var(WARMUP_ENV).as_deref() {
        Ok("none") | Err(_) => format!("SELECT id FROM {TABLE} LIMIT 1"),
        Ok("count") => format!("SELECT COUNT(*) AS n FROM {TABLE}"),
        Ok(_) => fail_closed(format!("{WARMUP_ENV} must be count or none")),
    };
    run_query(&mut stream, &mut buf, &warmup).unwrap_or_else(|e| fail_closed(e));
    let r0 = kb(proc_stats::read_vm_rss_kb(), "VmRSS (R0)");

    // 同じ宣言を n 本持ち越す（既定 2）。1 本目は allocator が成長する分（一時領域の残りを含む）を
    // 含み、2 本目以降の 1 本あたりの増分が定常の常駐量に近い。
    let n = cursors_per_run();
    let mut rss_after = Vec::with_capacity(n.saturating_mul(conns));
    for conn in std::iter::once(&mut stream).chain(others.iter_mut()) {
        for i in 1..=n {
            for sql in [
                "BEGIN".to_string(),
                format!("DECLARE c{i} CURSOR WITH HOLD FOR {select}"),
                "COMMIT".to_string(),
            ] {
                run_query(conn, &mut buf, &sql).unwrap_or_else(|e| fail_closed(e));
            }
            rss_after.push(kb(proc_stats::read_vm_rss_kb(), "VmRSS (after DECLARE)"));
        }
    }
    let (Some(&r1a), Some(&r1b)) = (rss_after.first(), rss_after.last()) else {
        fail_closed("no cursor declared");
    };

    let Some(hwm0) = reset_hwm(r1b) else {
        println!("RESULT profile={} run={run} unavailable=hwm_reset", p.name);
        return;
    };
    let fetched =
        run_query(&mut stream, &mut buf, "FETCH ALL FROM c1").unwrap_or_else(|e| fail_closed(e));
    let peak = kb(proc_stats::read_vm_hwm_kb(), "VmHWM (peak)");
    if fetched != p.rows {
        fail_closed(format!("fetched rows {fetched} != seeded rows {}", p.rows));
    }

    // 測定の後に、同じ宣言を in-process の txn 経路で行い課金値を読む。
    // wire の認証が導出する ctx（自テナントの Public と Private）と同じ可視性で読む。
    let read_ctx =
        PolicyContext::with_visibilities(TENANT, [Visibility::Public, Visibility::Private])
            .unwrap_or_else(|e| fail_closed(format!("ctx: {e:?}")));
    let mut session = SessionState::default();
    let mut txn = core.new_session_transaction();
    for i in 1..=n {
        let name = format!("c{i}");
        for sql in [
            "BEGIN".to_string(),
            format!("DECLARE {name} CURSOR WITH HOLD FOR {select}"),
            "COMMIT".to_string(),
        ] {
            match core.execute_sql_in_txn(&read_ctx, &mut session, &mut txn, &sql) {
                Ok(SqlOutcome::Query(_)) | Ok(_) => {}
                Err(e) => fail_closed(format!("charge probe `{sql}`: {e}")),
            }
        }
    }
    let (tx_charge, held_total) = txn.cursor_charged_bytes();
    // n 本は同一の宣言なので課金値は等しい。1 本あたりへ割る。
    let held_charge = held_total / n;
    // 課金値が行数以下なら 1 行あたり 1 バイト未満で、計測の前提が崩れた異常として扱う。
    if tx_charge != 0 || held_total % n != 0 || held_charge <= p.rows {
        fail_closed(format!(
            "unexpected charge (tx={tx_charge}, held_total={held_total})"
        ));
    }

    let cell_size = std::mem::size_of::<engine::sql::exec::Cell>();
    let row_size = std::mem::size_of::<engine::sql::exec::ResultRow>();
    let cols = p.columns.len() + 1 + usize::from(p.vec_dim > 2);
    let struct_bytes = p
        .rows
        .saturating_mul(row_size.saturating_add(cols.saturating_mul(cell_size)));
    let connections = if conns > 1 {
        format!(" connections={conns}")
    } else {
        String::new()
    };
    println!(
        "RESULT profile={} run={run} rows={} cols={cols} charge={held_charge} \
         cursors={n} r0_kb={r0} r1a_kb={r1a} r1b_kb={r1b} hwm_reset_kb={hwm0} peak_kb={peak} \
         cell_size={cell_size} row_size={row_size} struct_bytes={struct_bytes}{connections}",
        p.name, p.rows
    );
}

fn field(line: &str, key: &str) -> Option<u64> {
    line.split_whitespace()
        .find_map(|t| t.strip_prefix(key)?.strip_prefix('='))
        .and_then(|v| v.parse().ok())
}

fn median(v: &mut [f64]) -> f64 {
    v.sort_by(|a, b| a.total_cmp(b));
    let n = v.len();
    if n == 0 {
        return f64::NAN;
    }
    if n % 2 == 1 {
        v.get(n / 2).copied().unwrap_or(f64::NAN)
    } else {
        let lo = v.get(n / 2 - 1).copied().unwrap_or(f64::NAN);
        let hi = v.get(n / 2).copied().unwrap_or(f64::NAN);
        (lo + hi) / 2.0
    }
}

fn parent() {
    if std::env::var_os("GITHUB_ACTIONS").is_some() {
        fail_closed("refusing to run under GITHUB_ACTIONS (informational bench)");
    }
    if !cfg!(target_os = "linux") {
        println!("held_cursor_memory_bench: unsupported (needs Linux /proc)");
        return;
    }
    let rounds = match std::env::var(ROUNDS_ENV) {
        Ok(v) => match v.trim().parse::<usize>() {
            Ok(n) if (1..=MAX_ROUNDS).contains(&n) => n,
            _ => fail_closed(format!("{ROUNDS_ENV} must be 1..={MAX_ROUNDS}")),
        },
        Err(_) => DEFAULT_ROUNDS,
    };
    let names: Vec<&str> = match std::env::var(PROFILES_ENV) {
        Ok(v) => {
            let mut out = Vec::new();
            for tok in v.split(',') {
                match PROFILE_NAMES.iter().find(|n| **n == tok.trim()) {
                    Some(n) => out.push(*n),
                    None => fail_closed(format!("unknown profile in {PROFILES_ENV}")),
                }
            }
            out
        }
        Err(_) => PROFILE_NAMES.to_vec(),
    };
    let exe = std::env::current_exe().unwrap_or_else(|e| fail_closed(format!("exe: {e}")));
    println!(
        "held_cursor_memory_bench: rounds={rounds} (median over runs; each run is a fresh process)"
    );
    for name in names {
        let mut resident = Vec::new();
        let mut peak_delta = Vec::new();
        let mut first = Vec::new();
        let mut charges = Vec::new();
        let mut total = Vec::new();
        let mut last = String::new();
        for run in 1..=rounds {
            let out = std::process::Command::new(&exe)
                .env(CHILD_ENV, name)
                .env(RUN_ENV, run.to_string())
                // 動的な mmap 閾値の引き上げを止める（認証の Argon2id の大きな確保が解放後に
                // heap へ残り、カーソルの確保に再利用されて常駐量を過小に見せるのを防ぐ）。
                .env("MALLOC_MMAP_THRESHOLD_", MMAP_THRESHOLD_BYTES)
                .output()
                .unwrap_or_else(|e| fail_closed(format!("spawn child: {e}")));
            let stdout = String::from_utf8_lossy(&out.stdout);
            if !out.status.success() {
                fail_closed(format!(
                    "child failed for {name} run {run}: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                ));
            }
            let Some(line) = stdout.lines().find(|l| l.starts_with("RESULT ")) else {
                fail_closed(format!("no RESULT line for {name} run {run}"));
            };
            println!("{line}");
            if line.contains("unavailable=") {
                continue;
            }
            let (Some(charge), Some(r0), Some(r1a), Some(r1b), Some(peak)) = (
                field(line, "charge"),
                field(line, "r0_kb"),
                field(line, "r1a_kb"),
                field(line, "r1b_kb"),
                field(line, "peak_kb"),
            ) else {
                fail_closed(format!("malformed RESULT line for {name}"));
            };
            first.push(r1a.saturating_sub(r0) as f64 * 1024.0);
            let declared = field(line, "cursors")
                .unwrap_or(2)
                .saturating_mul(field(line, "connections").unwrap_or(1));
            let gaps = declared.saturating_sub(1).max(1);
            total.push(r1b.saturating_sub(r0) as f64 * 1024.0);
            resident.push(r1b.saturating_sub(r1a) as f64 * 1024.0 / gaps as f64);
            peak_delta.push(peak.saturating_sub(r1b) as f64 * 1024.0);
            charges.push(charge as f64);
            last = line.to_string();
        }
        if charges.is_empty() {
            println!("SUMMARY profile={name} unavailable");
            continue;
        }
        let charge = median(&mut charges);
        let min_max = |v: &[f64]| {
            let lo = v.iter().copied().fold(f64::INFINITY, f64::min);
            let hi = v.iter().copied().fold(f64::NEG_INFINITY, f64::max);
            (lo, hi)
        };
        let (first_lo, first_hi) = min_max(&first);
        let (res_lo, res_hi) = min_max(&resident);
        let (pk_lo, pk_hi) = min_max(&peak_delta);
        let res_med = median(&mut resident);
        let pk_med = median(&mut peak_delta);
        let first_med = median(&mut first);
        // `marginal_*` は 2 本目以降の平均。`connections` が 2 以上では各接続の 1 本目の
        // allocator 成長が混ざるので、1 接続の定常の 1 本あたりとは比べられない。
        println!(
            "SUMMARY profile={name} connections={} runs={} rows={} cols={} charge_bytes={charge:.0} \
             struct_bytes={} first_median_bytes={first_med:.0} first_min={first_lo:.0} \
             first_max={first_hi:.0} first_factor={:.2} marginal_median_bytes={res_med:.0} \
             marginal_min={res_lo:.0} marginal_max={res_hi:.0} marginal_factor={:.2} \
             peak_delta_median_bytes={pk_med:.0} peak_delta_min={pk_lo:.0} peak_delta_max={pk_hi:.0} \
             peak_factor={:.2} cell_size={} row_size={}",
            field(&last, "connections").unwrap_or(1),
            resident.len(),
            field(&last, "rows").unwrap_or(0),
            field(&last, "cols").unwrap_or(0),
            field(&last, "struct_bytes").unwrap_or(0),
            first_med / charge,
            res_med / charge,
            pk_med / charge,
            field(&last, "cell_size").unwrap_or(0),
            field(&last, "row_size").unwrap_or(0),
        );
        if let Some(conns) = field(&last, "connections") {
            let (total_lo, total_hi) = min_max(&total);
            let total_med = median(&mut total);
            let per_conn = total_med / conns as f64;
            let charge_per_conn = charge * field(&last, "cursors").unwrap_or(0) as f64;
            println!(
                "SUMMARY_CONNECTIONS profile={name} connections={conns} \
                 total_median_bytes={total_med:.0} total_min={total_lo:.0} \
                 total_max={total_hi:.0} per_connection_median_bytes={per_conn:.0} \
                 charge_per_connection_bytes={charge_per_conn:.0} per_connection_factor={:.2}",
                per_conn / charge_per_conn
            );
        }
    }
}

fn main() {
    if let (Ok(name), Some(path)) = (std::env::var(CHILD_ENV), std::env::var_os(SEED_ENV)) {
        seed(&name, std::path::Path::new(&path));
    } else if let Ok(name) = std::env::var(CHILD_ENV) {
        let run = std::env::var(RUN_ENV)
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(0);
        child(&name, run);
    } else {
        parent();
    }
}
