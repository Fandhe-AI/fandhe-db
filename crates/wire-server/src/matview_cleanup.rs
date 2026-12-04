//! matview の掃除ジョブの常駐スレッド（TABLE-42 のポインタ。Issue #3949。設計記録:
//! `docs/design/matview-materialization-boundary.md` の 5.2・10 節）。
//!
//! 責務境界: `main.rs::run_server` が、`Arc<EngineCore>` を作った後に 1 本だけ起動する。起動直後に 1 巡（起動時の契機）、
//! 以降は固定の周期ごとに 1 巡、`EngineCore::run_matview_cleanup_cycle` を回すだけで、要求の選択・削除・
//! 分割 commit・writer の譲りは engine が担う（1 サイクル 1 txn。txn の合間に writer を手放すので、利用者の書き込みを
//! 優先する）。1 巡は `Worked`・`Skipped` が続く間回し、`Idle`（1 巡の終わり）・`Busy`（writer を譲った）で止めて
//! 次の周期まで待つ（busy loop にしない）。
//!
//! 起動しない構成: 読み取りレプリカ（engine の `matview_cleanup_enabled` が偽）。レプリカは適用スレッドだけが書く。
//!
//! ログはしない（掃除の失敗・飛ばした要求の固定文言は engine が出す）。起動できなければ起動拒否（fail-closed）。
//! プロセス終了時に停止を待たない（途中の txn は巻き戻り、要求と再開位置が残って次回の起動が続きから収束させる）。

use std::sync::Arc;
use std::time::Duration;

use engine::core::{EngineCore, MatviewCleanupCycle};

/// 掃除の周期。CLI フラグにはしない（固定で足りる。必要になれば別途起票する）。
pub const INTERVAL: Duration = Duration::from_secs(60);

/// 1 巡で回すサイクル数の上限（書き込みが続く環境でも、1 巡が無限に続かないための安全網。残りは次の周期）。
pub const MAX_CYCLES_PER_ROUND: usize = 65_536;

/// 1 巡を回し、回したサイクル数を返す。`Worked`・`Skipped` が続く間だけ回す。
pub fn run_round(core: &EngineCore) -> usize {
    let mut n = 0;
    while n < MAX_CYCLES_PER_ROUND {
        n += 1;
        match core.run_matview_cleanup_cycle() {
            MatviewCleanupCycle::Worked | MatviewCleanupCycle::Skipped => {}
            MatviewCleanupCycle::Idle | MatviewCleanupCycle::Busy => break,
        }
    }
    n
}

/// 掃除の常駐スレッドを起動する。読み取りレプリカでは起動せず `Ok(false)`。スレッドを作れなければ `Err`（起動拒否）。
pub fn start_if_enabled(core: &Arc<EngineCore>) -> std::io::Result<bool> {
    if !core.matview_cleanup_enabled() {
        return Ok(false);
    }
    let core = Arc::clone(core);
    std::thread::Builder::new()
        .name("matview-cleanup".into())
        .spawn(move || loop {
            // panic しても掃除だけが止まり、サーバーは続ける（掃除は読み取りの正しさに関与しない。世代の照合で担保済み）。
            let round = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run_round(&core)));
            if round.is_err() {
                engine::log_stderr!(
                    "wire-server: matview cleanup round panicked; it will be retried"
                );
            }
            std::thread::sleep(INTERVAL);
        })
        .map(|_| true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn core(label: &str) -> (Arc<EngineCore>, std::path::PathBuf) {
        let path = crate::test_util::unique_temp_path(label, ".redb");
        let core = EngineCore::open(&path).expect("open");
        (Arc::new(core), path)
    }

    #[test]
    fn it_starts_without_an_injected_context_set() {
        let (core, path) = core("matview-cleanup-start");
        assert!(core.matview_cleanup_enabled());
        assert!(start_if_enabled(&core).expect("spawn"));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn a_round_with_no_requests_runs_one_cycle_and_stops() {
        let (core, path) = core("matview-cleanup-round");
        assert_eq!(run_round(&core), 1);
        let _ = std::fs::remove_file(path);
    }
}
