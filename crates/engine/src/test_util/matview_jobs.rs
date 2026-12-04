//! 結合テスト専用の matview 実体化ジョブの流しきりヘルパー（TABLE-42 のポインタ。Issue #3943）。
//!
//! `REFRESH MATERIALIZED VIEW ... WITH DATA` は他文脈の実体化を commit 後の実行器へ積む。wire-server の常駐スレッドは
//! engine 単体の結合テストでは動かないので、テストが公開 API の同期サイクル（`run_materialization_cycle`）を
//! `Idle` まで回して、積まれたジョブを流しきる。サイクルを回さなければジョブは止まったままで、更新待ちの間の
//! 見え方（他文脈は旧実体を返す）を固定できる。
//!
//! 呼び出し文脈: 結合テスト（`tests/*.rs`・束ね先）から `#[path = "../../src/test_util/matview_jobs.rs"] mod matview_jobs;`
//! で取り込む（`seed_rows.rs` と同じ。`crate::` を参照せず公開 API だけに依存する）。
#![allow(dead_code)]

use std::time::Duration;

use engine::core::{EngineCore, MaterializationCycle};

/// 回数の上限（超えたら panic。無限ループで CI を止めない）。
const MAX_CYCLES: usize = 10_000;

/// 積まれた実体化ジョブを `Idle` まで流しきる。`Deferred`（再試行の待ち）は短く待って再試行する。
/// 失敗を待たずに流したいテストは、core を `with_materialization_job_limits`（再試行 0 回・待ち 0）で作る。
pub fn drain_materialization_jobs(core: &EngineCore) {
    for _ in 0..MAX_CYCLES {
        match core.run_materialization_cycle(Duration::ZERO) {
            MaterializationCycle::Idle => return,
            MaterializationCycle::Worked => {}
            MaterializationCycle::Deferred => std::thread::sleep(Duration::from_millis(5)),
        }
    }
    panic!("materialization jobs did not drain within the cycle limit");
}
