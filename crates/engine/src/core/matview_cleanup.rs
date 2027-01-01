//! matview の掃除ジョブの 1 サイクル（TABLE-42 のポインタ。Issue #3949。設計記録:
//! `docs/design/matview-materialization-boundary.md` の 5・5.2・10 節）。
//!
//! 役割: DROP 系が書いた掃除要求（`matview_cleanup_requests`）を 1 件ずつ選び、1 つの write txn で
//! [`crate::catalog::materialized::cleanup_job::cleanup_step_in_txn`] を呼んで旧世代の実体・印を上限つきで消し、commit する。
//! 呼び出し元は wire-server の常駐スレッド（`matview_cleanup.rs`。起動直後と固定の周期で
//! [`EngineCore::run_matview_cleanup_cycle`] を `Idle`・`Busy` になるまで回す）。テストは `#[cfg(test)]` の入口だけが
//! サイクルを回す（呼ばなければ掃除は止まったまま）。
//!
//! writer: 分割実行 DML と同じ「譲る」入口（[`crate::storage::Storage::begin_partitioned_chunk_txn`]）で取り、通常の書き込みが
//! 待っている間は取得しない。txn の合間に必ず手放すので、実行者の文を優先する。待機上限の超過は `Busy`（失敗に数えず、
//! 次の周期へ回す）。
//!
//! 非観測（P0）: commit は表世代の bump も足跡（`note_ddl`・`note_context_entity`）も付けず、変更ログ無効時はストレージ世代も進めず、有効時の LSN 採番のための世代はキャッシュ有効性の世代に数えない（キャッシュを無効化しない）。消すのは読み手が到達しない
//! 旧世代だけ（読み取りは世代の照合で到達しない）なので、他テナントの `40001` やキャッシュの再検証の契機を作らない。
//! 実行者の文の所要時間・成否に削除量を乗せない。ログは固定の英語だけで、テナント・名前・世代・件数を含めず、同じ文言を
//! 続けて出さない。読み取りレプリカでは動かさない。
//!
//! fail-closed: 世代が定義の現行以上の要求・失敗した要求・decode できない項目は、何も確定させずに次へ進み（カーソルを進める）、
//! 次の巡回で再試行する。止まった要求が後続を塞がない。

use std::sync::Mutex;

use super::EngineCore;
use crate::catalog::materialized::cleanup_job::{cleanup_step_in_txn, CleanupStep};
use crate::catalog::materialized::cleanup_requests::{
    list_cleanup_requests_page_in, ListedRequest, RequestCursor,
};
use crate::storage::StorageError;
use redb::ReadableDatabase as _;

/// 1 txn の削除件数の既定の上限。
const DEFAULT_DELETES_PER_TXN: usize = 1024;

/// 1 サイクルの結果。テナント・名前・世代・件数を持たない。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MatviewCleanupCycle {
    /// 削除を commit した。続けて回してよい。
    Worked,
    /// 止まった要求などを飛ばした（何も確定していない）。後続の要求があるので続けて回してよい。
    Skipped,
    /// 1 巡が終わった（要求が無い・最後の要求を処理した・掃除が無効）。次の周期まで待つ。
    Idle,
    /// writer を譲った（待機上限の超過）。失敗には数えず、次の周期まで待つ。
    Busy,
}

/// 掃除ジョブの状態（カーソル・ログの重複抑止・上限・テスト用の入口）。`EngineCore` が 1 つ持つ。
#[derive(Debug)]
pub(super) struct MatviewCleanupState {
    inner: Mutex<Inner>,
}

#[derive(Debug)]
struct Inner {
    /// 次に読む要求の位置（直前に飛ばした要求の鍵）。`None` は先頭から。
    cursor: Option<RequestCursor>,
    /// 直前に出したログの文言（同じ文言を続けて出さない）。
    last_log: Option<&'static str>,
    /// 1 txn の削除件数の上限。
    limit: usize,
    /// テストが読む出力履歴。
    #[cfg(test)]
    log: Vec<&'static str>,
    /// テストの故障注入の残り回数（commit の直前で失敗にして txn を破棄する）。
    #[cfg(test)]
    faults: u32,
}

impl MatviewCleanupState {
    pub(super) fn new() -> Self {
        Self {
            inner: Mutex::new(Inner {
                cursor: None,
                last_log: None,
                limit: DEFAULT_DELETES_PER_TXN,
                #[cfg(test)]
                log: Vec::new(),
                #[cfg(test)]
                faults: 0,
            }),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// 固定文言を出す（同じ文言は続けて出さない）。
    fn log(&self, msg: &'static str) {
        let mut g = self.lock();
        if g.last_log == Some(msg) {
            return;
        }
        g.last_log = Some(msg);
        #[cfg(test)]
        g.log.push(msg);
        drop(g);
        crate::log_stderr!("{msg}");
    }
}

impl EngineCore {
    /// 掃除ジョブを動かしてよい構成か。読み取りレプリカでは動かさない。実体化の実行器と違い、注入集合の有無は条件にしない
    /// （DROP は注入集合が無い構成でも要求を書くため）。
    pub fn matview_cleanup_enabled(&self) -> bool {
        !self.storage.is_read_replica()
    }

    /// 掃除を 1 サイクル（最大 1 つの write txn）進める。wire-server の常駐スレッドが呼ぶ。無効な構成では即 `Idle`。
    pub fn run_matview_cleanup_cycle(&self) -> MatviewCleanupCycle {
        if !self.matview_cleanup_enabled() {
            return MatviewCleanupCycle::Idle;
        }
        self.matview_cleanup_cycle_inner()
    }

    fn matview_cleanup_cycle_inner(&self) -> MatviewCleanupCycle {
        let state = &self.matview_cleanup;
        let (cursor, limit) = {
            let g = state.lock();
            (g.cursor.clone(), g.limit)
        };
        // 次の要求を読み取り txn で 1 件選ぶ。対象が無ければ書き込み txn を開かない。
        let page = match self
            .storage
            .db()
            .begin_read()
            .map_err(|_| ())
            .and_then(|rt| list_cleanup_requests_page_in(&rt, cursor.as_ref(), 1).map_err(|_| ()))
        {
            Ok(p) => p,
            Err(()) => {
                state.log("matview cleanup could not list requests; it will be retried");
                return MatviewCleanupCycle::Idle;
            }
        };
        let Some(entry) = page.entries.into_iter().next() else {
            state.lock().cursor = None;
            return MatviewCleanupCycle::Idle;
        };
        let skip = |state: &MatviewCleanupState, next: Option<RequestCursor>| {
            let last = next.is_none();
            state.lock().cursor = next;
            if last {
                MatviewCleanupCycle::Idle
            } else {
                MatviewCleanupCycle::Skipped
            }
        };
        let ListedRequest::Valid {
            name, generation, ..
        } = entry
        else {
            // decode できない項目には触れず、整合検査に任せる。
            state.log("matview cleanup skipped a request that cannot be decoded");
            return skip(state, page.next);
        };
        let write_txn = match self.storage.begin_partitioned_chunk_txn(
            crate::sql::privilege_gate::writer_recheck::ChunkRole::Internal,
        ) {
            Ok(t) => t,
            Err(StorageError::WriteLockTimeout) => return MatviewCleanupCycle::Busy,
            Err(_) => {
                state.log("matview cleanup step failed; it will be retried");
                return skip(state, page.next);
            }
        };
        match cleanup_step_in_txn(&write_txn, &name, generation, limit) {
            Ok(CleanupStep::Progressed | CleanupStep::Completed) => {}
            Ok(CleanupStep::SkippedLive) => {
                drop(write_txn);
                state.log("matview cleanup skipped a request that targets a live generation");
                return skip(state, page.next);
            }
            Ok(CleanupStep::Gone) => {
                drop(write_txn);
                return skip(state, page.next);
            }
            Err(_) => {
                drop(write_txn);
                state.log("matview cleanup step failed; it will be retried");
                return skip(state, page.next);
            }
        }
        #[cfg(test)]
        {
            let mut g = state.lock();
            if g.faults > 0 {
                g.faults -= 1;
                drop(g);
                drop(write_txn);
                state.log("matview cleanup step failed; it will be retried");
                return skip(state, page.next);
            }
        }
        // 表世代の bump も足跡も付けず、変更ログ無効時はストレージ世代も進めずに確定する（非観測の契約。
        // 通常の commit は全テナントの prefilter 等のキャッシュを無効化する）。変更ログ有効時は LSN 採番のため世代が進むが、キャッシュの世代（`cache_generation`）には数えない。
        match crate::recovery::commit_boundary::commit_cleanup(&self.storage, write_txn) {
            Ok(_) => MatviewCleanupCycle::Worked,
            Err(_) => {
                state.log("matview cleanup step failed; it will be retried");
                skip(state, page.next)
            }
        }
    }

    /// 掃除を `Worked`・`Skipped` が続く間、最大 `max_cycles` サイクル回し、回したサイクル数を返す（テスト専用）。
    #[cfg(test)]
    pub(crate) fn drain_matview_cleanup_for_test(&self, max_cycles: usize) -> usize {
        let mut n = 0;
        while n < max_cycles {
            n += 1;
            match self.run_matview_cleanup_cycle() {
                MatviewCleanupCycle::Worked | MatviewCleanupCycle::Skipped => {}
                MatviewCleanupCycle::Idle | MatviewCleanupCycle::Busy => break,
            }
        }
        n
    }

    /// 1 txn の削除件数の上限を差し替える（テスト専用）。
    #[cfg(test)]
    pub(crate) fn set_matview_cleanup_limit_for_test(&self, limit: usize) {
        self.matview_cleanup.lock().limit = limit;
    }

    /// 次の `n` 回の commit の直前で失敗にして txn を破棄する（クラッシュの模擬。テスト専用）。
    #[cfg(test)]
    pub(crate) fn inject_matview_cleanup_faults_for_test(&self, n: u32) {
        self.matview_cleanup.lock().faults = n;
    }

    /// これまでに出したログの履歴（テスト専用）。
    #[cfg(test)]
    pub(crate) fn matview_cleanup_log_for_test(&self) -> Vec<&'static str> {
        self.matview_cleanup.lock().log.clone()
    }
}
