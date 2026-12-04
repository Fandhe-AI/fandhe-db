//! matview 実体化ジョブの実行器の常駐スレッド（TABLE-42 のポインタ。Issue #3941・親 #3632。設計は
//! `docs/design/matview-materialization-boundary.md` の 3.2・3.3 節）。
//!
//! 責務境界: `main.rs::run_server` が、`EngineCore` を `Arc` にした直後に 1 本だけ起動する。スレッドは
//! `EngineCore::run_materialization_cycle` を繰り返し呼ぶだけで、キュー・展開・上限・再試行・失敗への移行・
//! writer の譲りはすべて engine が担う。利用者のセッションのスレッドとは独立で、利用者の文へ所要時間を乗せない。
//!
//! 起動しない構成: 注入集合が無い（実体化の対象文脈が作成セッションだけの構成）・読み取りレプリカ
//! （実体は変更ログで届く）。判定は `EngineCore::materialization_executor_enabled`（engine 側の入口・サイクルも
//! 同じ判定で何もしない）。起動時に stderr へ何も出さない（既存の起動ログをビット同一に保つ）。
//!
//! 起動時の再開（Issue #3942）: 印の表の走査の要求は `main.rs` がスレッドの起動前に 1 回積む（O(1)）。走査自体はこのスレッドが
//! サイクルとして進める。
//!
//! panic はサイクル単位で捕捉して次のサイクルへ進む（engine はジョブ 1 件ごとにも捕捉する）。ただし本番の
//! `main` は RECOVER-8 の fail-fast フックを入れているので、フックが先にプロセスを終える（このフックは弱めない）。
//! プロセス終了時に停止を待たない（途中の txn は commit されずに巻き戻り、印が残って起動時の再開が拾う）。

use std::sync::Arc;
use std::time::Duration;

use engine::core::EngineCore;

/// サイクルが何もないときに条件変数で待つ最大時間（入口の通知で即座に起きる）。
const IDLE_WAIT: Duration = Duration::from_millis(500);

/// 実行器が動く構成なら常駐スレッドを起動して `Ok(true)`、動かない構成なら何もせず `Ok(false)`。
/// スレッドを作れなかったときは `Err`（呼び出し側は起動を拒否する。fail-closed）。
pub fn start_if_enabled(core: &Arc<EngineCore>) -> std::io::Result<bool> {
    if !core.materialization_executor_enabled() {
        return Ok(false);
    }
    let core = Arc::clone(core);
    std::thread::Builder::new()
        .name("matview-materialization".into())
        .spawn(move || loop {
            let cycle = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                core.run_materialization_cycle(IDLE_WAIT)
            }));
            if cycle.is_err() {
                engine::log_stderr!(
                    "wire-server: materialization cycle panicked; it will be retried"
                );
                std::thread::sleep(IDLE_WAIT);
            }
        })
        .map(|_| true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use engine::policy::PolicyContext;
    use engine::storage::{Storage, Visibility};

    fn core_at(label: &str, inject: bool) -> (Arc<EngineCore>, std::path::PathBuf) {
        let path = std::env::temp_dir().join(format!(
            "fandhe-wire-matview-exec-{label}-{}.redb",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let storage = Storage::open(&path).expect("open");
        let mut core = EngineCore::from_storage(storage, engine::search_engine::default_engine());
        if inject {
            let ctx = PolicyContext::with_visibilities("alice", [Visibility::Public])
                .expect("valid tenant");
            core = core.with_materialization_contexts(vec![ctx]);
        }
        (Arc::new(core), path)
    }

    /// 注入集合が無い構成ではスレッドを起動しない。
    #[test]
    fn does_not_start_without_injected_contexts() {
        let (core, path) = core_at("noinject", false);
        assert!(!core.materialization_executor_enabled());
        assert!(!start_if_enabled(&core).expect("no error"));
        drop(core);
        let _ = std::fs::remove_file(path);
    }

    /// 注入集合がある構成ではスレッドを起動する。
    #[test]
    fn starts_with_injected_contexts() {
        let (core, path) = core_at("inject", true);
        assert!(core.materialization_executor_enabled());
        assert!(start_if_enabled(&core).expect("spawned"));
        let _ = std::fs::remove_file(path);
    }
}
