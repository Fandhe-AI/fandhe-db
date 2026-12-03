//! 計測系結合テスト（時間・CPU 負荷に依存する回帰テスト）専用の直列化ヘルパー。
//!
//! 計測系テストファイルはすべて `#[path = "../src/test_util/timing_lock.rs"] mod timing_lock;` で
//! 同一ソースを取り込み、同一の直列化資源（ロックファイルパス）を共有する（`temp_db.rs` と同じ取り込み方式。
//! 本ファイルは `crate::` を参照せず `std` のみに依存する。dependency-policy 準拠）。
//!
//! 直列化の範囲: プロセス内 `Mutex`（`TIMING_LOCK`）は取り込んだテストバイナリごとに別の静的変数に
//! なるため、同一バイナリ内のテストだけを直列化する。[`acquire_timing_lock`] が追加で取得する OS
//! ファイルロック（[`timing_lock_path`] の固定パスへの `File::lock`）はプロセス境界を越えて効き、
//! 本モジュールを取り込む全 integration-test バイナリ・全 `cargo test` プロセスを直列化する。
//!
//! 限界: 本ロックを取得しない他のテスト（取り込まない通常のユニットテスト・結合テスト）は
//! 計測中も並列に走り得る。それらを含む完全な隔離（`--test-threads=1` の強制等）は対象外。
#![allow(dead_code)]

use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

/// 本モジュールを取り込んだテストバイナリ内のテストを直列化するプロセス内ロック。
/// `#[path]` 取り込みのため、取り込んだバイナリごとに別インスタンスとなる
/// （バイナリ内直列化のみを担い、バイナリ間の直列化は [`acquire_timing_lock`] の
/// ファイルロックが担う）。
static TIMING_LOCK: Mutex<()> = Mutex::new(());

/// [`acquire_timing_lock`] が返すガード。Drop 順でファイルロック解放 → プロセス内
/// Mutex 解放となる（`File` の Drop で OS ロックが解放されるため明示 unlock は不要）。
pub struct TimingLockGuard {
    _process_guard: MutexGuard<'static, ()>,
    _lock_file: File,
}

/// クロスプロセス直列化用ロックファイルのパス。`CARGO_MANIFEST_DIR/target` 配下に
/// 固定し、`cargo clean` で自然に掃除される（一時ファイル配置は
/// `temp_db::unique_db_path` と同じ流儀）。ファイル自体の内容は使わず、OS のファイル
/// ロック機構（`File::lock`。Unix は `flock` 相当）の対象としてのみ使う。
///
/// 本モジュールを取り込む全ファイル・全プロセスが同一パスを指すことで、計測系
/// テスト全体で共有できる直列化資源とする。
pub fn timing_lock_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("target")
        .join("incremental-recall-timing.lock")
}

/// 計測系テスト専用の直列化ガードを取得する（時間計測の開始前に必ず呼ぶ）。
/// プロセス内 Mutex（同一バイナリ内テストの直列化・poison 復帰）に加え、
/// [`timing_lock_path`] に対する OS ファイルロック（他 integration-test バイナリ・
/// 他 `cargo test` プロセスとの直列化）を取得する。
pub fn acquire_timing_lock() -> TimingLockGuard {
    let process_guard = TIMING_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let path = timing_lock_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("create timing lock directory");
    }
    let lock_file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(&path)
        .expect("open cross-process timing lock file");
    lock_file.lock().expect("acquire cross-process timing lock");
    TimingLockGuard {
        _process_guard: process_guard,
        _lock_file: lock_file,
    }
}
