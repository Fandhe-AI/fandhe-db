//! matview 実体化ジョブの実行器（TABLE-42 のポインタ。Issue #3941。親 #3632。設計記録:
//! `docs/design/matview-materialization-boundary.md` の 3.2・3.3・4 節）。
//!
//! 役割: commit の後に「(matview 名・世代)」を積む入口（[`EngineCore::enqueue_materialization`]）と、積まれたものを
//! 印の列挙で文脈ごとのジョブへ展開し、1 件ずつ [`EngineCore::run_materialization_job`]（#3940）で実行する
//! 同期サイクル（[`EngineCore::run_materialization_cycle`]）を持つ。サイクルを回すスレッドは wire-server の常駐スレッド
//! （`matview_executor::spawn`）で、engine は回さない。実行者のスレッドでは走らせない（他文脈の評価時間が実行者の文に
//! 乗らず、実行者の期限がジョブへ効かないようにするため）。入口は積んで通知するだけで、O(1)・失敗しない。
//!
//! 契機の契約: 新しい版の印が立ったら、その版のジョブが必ず起動される。入口は印を打ち直した commit の後に呼ばれ、
//! 展開は印の現在の版を読む。展開の途中の項目へ入口が重なったときは再開位置を捨てて先頭から読み直し、展開中（取り出し済み）の
//! 項目があるときは新しい項目を積む。古い版のジョブは版の照合（ジョブ本体の `VersionMismatch`）で捨てられ、
//! 結果の反映は同じ鍵の新しい版のジョブを消さない。
//!
//! 起動時の再開（Issue #3942）: [`EngineCore::request_materialization_resume`] が、印の表全体を上限つき・再開位置つきで
//! 1 ページずつ走査する作業項目（再開走査）を積む。有効な「待ち」の印の (名前, 世代) は未展開の項目へ積み直し、
//! 無効な印は `matview_resume` が比較つき・分割 commit で消す。入口は O(1) で、走査は実行器のスレッドで進む
//! （起動処理はジョブの完了を待たない）。「失敗」の印は起動時に再試行しない。
//!
//! 起動時の掃除（Issue #3950）: [`EngineCore::request_matview_startup_sweep`] が、認証構成から外れた文脈の実体と、定義・要求に
//! 属さない世代を回収する作業項目（起動時の掃除）を積む。再開走査より先に取り出し、掃除が残る間は再開走査を取らない
//! （外れた文脈へ書かないことは各ジョブの再確認が守るので、順序は安全性ではなく無駄なジョブを減らすためのもの）。
//! 保存の失敗が上限（再試行回数）を超えたら今回の起動の掃除は諦め、再開走査を塞がない。
//!
//! 上限: 未展開の項目・文脈ジョブの件数、文脈ごとの行数・1 試行の所要時間・再試行回数（[`MaterializationJobLimits`]）。
//! `Busy`（writer の待機上限の超過）は失敗に数えない。上限を超えた失敗は、印を（世代・版）の比較つきで「失敗」へ移す。
//! 溢れて落とした項目の印は耐久的に残り、起動時の再開（#3942）が回収する。再開走査の項目は溢れても捨てず、
//! 容量に 1 ページぶんの余地ができるまで待つ。再試行の状態はメモリだけに持つ。
//!
//! 秘匿（P0）: 失敗は利用者へ返さない。ログは固定文言（`&'static str`）だけで、テナント名・件数・名前・世代・版・
//! 文脈キーを出さず、直前と同じ文言は続けて出さない。panic はジョブ 1 件に閉じ、キューを壊さない（プロセスの fail-fast
//! フック〔RECOVER-8〕が入った構成ではフックが先にプロセスを終える。それを弱めない）。

use super::matview_job::{JobFailure, MaterializationJob, MaterializationJobOutcome};
use super::matview_startup_sweep::{SweepPhase, SweepStep};
use super::EngineCore;
use crate::catalog::materialized::lineage::MatviewLineage;
use crate::catalog::materialized::materialization_marks::{
    list_marks_page_in, mark_failed_if_matches_in_txn, ListedMark, MarkCas, MarkCursor, MarkState,
    MarkTableCursor, MAX_MARK_PAGE,
};
use crate::catalog::materialized::ContextKey;
use redb::ReadableDatabase as _;
use std::collections::VecDeque;
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// 未展開の (名前, 世代) の項目の件数上限。
pub(super) const MAX_PENDING_BATCHES: usize = 4096;
/// 文脈ジョブ（再試行待ちを含む）の件数上限。展開 1 ページ（[`MAX_MARK_PAGE`]）が収まるときだけ展開する。
pub(super) const MAX_PENDING_JOBS: usize = 8192;
/// 再試行回数のハード上限（構成値の検証用）。
const MAX_RETRIES_HARD: u32 = 100;
/// バックオフの上限。
const MAX_BACKOFF: Duration = Duration::from_secs(60);

pub(super) const LOG_RETRIES_EXHAUSTED: &str =
    "materialization job retries exhausted; waiting for the next trigger";
pub(super) const LOG_PANICKED: &str = "materialization job panicked; it will be retried";
pub(super) const LOG_QUEUE_FULL: &str =
    "materialization queue is full; pending marks will be rescanned when capacity frees";
pub(super) const LOG_CONTEXT_LIMIT: &str =
    "materialization contexts exceed the limit; jobs are skipped";
pub(super) const LOG_SCAN_FAILED: &str =
    "materialization mark scan failed; pending marks will be resumed at startup";
pub(super) const LOG_RESUME_FAILED: &str = "materialization resume scan failed; it will be retried";
pub(super) const LOG_SWEEP_FAILED: &str =
    "materialization startup sweep failed; it will be retried";
pub(super) const LOG_SWEEP_GAVE_UP: &str =
    "materialization startup sweep gave up; it will be retried at the next startup";
pub(super) const LOG_FAIL_MARK_FAILED: &str =
    "materialization failure transition failed; the mark stays pending";

/// `now` に `after` を足した期限。加算が溢れるときは上限（[`MAX_BACKOFF`]）だけ先にする（panic しない）。
fn due_after(now: Instant, after: Duration) -> Instant {
    now.checked_add(after)
        .or_else(|| now.checked_add(MAX_BACKOFF))
        .unwrap_or(now)
}

/// 実体化ジョブ独自の上限（Issue #3941。設計記録 3.3 節。既定値は暫定）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MaterializationJobLimits {
    max_rows_per_context: usize,
    max_job_duration: Duration,
    max_retries: u32,
    retry_backoff: Duration,
}

impl Default for MaterializationJobLimits {
    /// 行数は評価の既定の上限に従い（実効値は `min`）、所要時間 60 秒・再試行 3 回・バックオフ 1 秒始まり。
    fn default() -> Self {
        Self {
            max_rows_per_context: usize::MAX,
            max_job_duration: Duration::from_secs(60),
            max_retries: 3,
            retry_backoff: Duration::from_secs(1),
        }
    }
}

impl MaterializationJobLimits {
    /// 検証つきの構築。行数・所要時間が 0、再試行回数がハード上限超なら拒否する（起動時の構成エラー）。
    pub fn new(
        max_rows_per_context: usize,
        max_job_duration: Duration,
        max_retries: u32,
        retry_backoff: Duration,
    ) -> Result<Self, &'static str> {
        if max_rows_per_context == 0 {
            return Err("materialization job row limit must be positive");
        }
        if max_job_duration.is_zero() {
            return Err("materialization job duration limit must be positive");
        }
        if max_retries > MAX_RETRIES_HARD {
            return Err("materialization job retry limit is out of range");
        }
        if retry_backoff > MAX_BACKOFF {
            return Err("materialization job retry backoff is out of range");
        }
        Ok(Self {
            max_rows_per_context,
            max_job_duration,
            max_retries,
            retry_backoff,
        })
    }

    /// 文脈ごとの行数の上限。
    pub(crate) fn max_rows_per_context(&self) -> usize {
        self.max_rows_per_context
    }

    /// 1 試行の所要時間の上限。
    pub(crate) fn max_job_duration(&self) -> Duration {
        self.max_job_duration
    }

    /// `failures` 回目の失敗の後の待ち（倍々で増やし、上限を超えない）。
    fn backoff_after(&self, failures: u32) -> Duration {
        let shift = failures.saturating_sub(1).min(16);
        self.retry_backoff
            .saturating_mul(1u32 << shift)
            .min(MAX_BACKOFF)
    }
}

/// [`EngineCore::run_materialization_cycle`] の結果（件数を持たない）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MaterializationCycle {
    /// 何も積まれていない（実行器が無効な構成を含む）。
    Idle,
    /// 作業を 1 件処理した。
    Worked,
    /// 積まれているが、期限（再試行の待ち）が来ていない。
    Deferred,
}

/// 未展開の項目: 展開すると、その (名前, 世代) の「待ち」の印の文脈ぶんのジョブになる。
struct Batch {
    name: String,
    generation: u64,
    cursor: Option<MarkCursor>,
    /// 走査の失敗の回数（再試行の上限の判定用。メモリだけ）。
    attempts: u32,
    not_before: Instant,
}

/// 文脈ごとのジョブの項目（再試行の回数はメモリだけ）。
struct JobItem {
    name: String,
    lineage: MatviewLineage,
    context: ContextKey,
    attempts: u32,
    not_before: Instant,
}

impl JobItem {
    fn same_key(&self, other: &JobItem) -> bool {
        self.name == other.name
            && self.lineage.generation == other.lineage.generation
            && self.context == other.context
    }
}

/// 失敗への移行の項目。
struct TransitionItem {
    name: String,
    lineage: MatviewLineage,
    context: ContextKey,
    /// 保存の失敗の回数（再試行の上限の判定用。メモリだけ）。
    attempts: u32,
    not_before: Instant,
}

/// 起動時の再開走査の項目（印の表全体の 1 ページぶんを進める。再開位置・失敗の回数はメモリだけ）。
pub(super) struct ResumeScan {
    pub(super) cursor: Option<MarkTableCursor>,
    /// 保存の失敗の回数（バックオフ用。上限は設けず、成功するまで保持する）。
    attempts: u32,
    not_before: Instant,
}

/// 起動時の掃除の項目（段階と再開位置・失敗の回数はメモリだけ）。
pub(super) struct StartupSweep {
    pub(super) phase: SweepPhase,
    /// 保存の失敗の回数（諦める上限の判定用）。
    attempts: u32,
    not_before: Instant,
}

#[derive(Default)]
pub(super) struct ExecutorState {
    /// 起動時の掃除（高々 1 つ）。
    pub(super) sweep: Option<StartupSweep>,
    /// テスト専用: 掃除の 1 txn の削除件数の差し替え。
    #[cfg(test)]
    pub(super) sweep_budget: Option<usize>,
    batches: VecDeque<Batch>,
    /// 再開走査（高々 1 つ）。
    pub(super) resume: Option<ResumeScan>,
    /// 前方の再開位置つきの走査の進行中に満杯で落とした要求があるとき立てる。走査が終わった後に先頭から再走査する
    /// （通り過ぎた位置の印は進行中の走査では読み直されないため）。
    rescan_after_resume: bool,
    /// テスト専用: 再開走査のページ件数の差し替え。
    #[cfg(test)]
    pub(super) resume_page_limit: Option<usize>,
    jobs: VecDeque<JobItem>,
    transitions: VecDeque<TransitionItem>,
    last_log: Option<&'static str>,
    #[cfg(test)]
    pub(super) emitted: Vec<&'static str>,
}

impl ExecutorState {
    /// 固定文言を、直前と違うときだけ出す。
    pub(super) fn log(&mut self, msg: &'static str) {
        if self.last_log == Some(msg) {
            return;
        }
        self.last_log = Some(msg);
        #[cfg(test)]
        self.emitted.push(msg);
        crate::log_stderr!("engine: {msg}");
    }

    /// 容量判定に使う保持件数（ジョブ + 失敗への移行）。移行は取り出したジョブの枠を引き継ぐので、
    /// 展開をこの合計で絞れば、再試行上限に達したジョブの移行要求を上限で捨てずに済む。
    fn load(&self) -> usize {
        self.jobs.len() + self.transitions.len()
    }

    fn is_empty(&self) -> bool {
        self.batches.is_empty()
            && self.resume.is_none()
            && self.sweep.is_none()
            && self.jobs.is_empty()
            && self.transitions.is_empty()
    }

    /// 再開走査の 1 ページの件数。
    fn resume_limit(&self) -> usize {
        #[cfg(test)]
        if let Some(n) = self.resume_page_limit {
            return n;
        }
        MAX_MARK_PAGE
    }

    /// 再開走査が 1 ページぶんの候補を未展開の項目へ積める余地があるか（溢れても捨てないので、無ければ待つ）。
    fn can_take_resume(&self) -> bool {
        self.batches.len().saturating_add(self.resume_limit()) <= MAX_PENDING_BATCHES
    }

    /// 期限が来ていない項目のうち最も早い期限。
    /// 容量に余地が無く展開できない未展開項目の期限は数えない（数えると待機が 0 になり空回りする）。
    fn next_due(&self) -> Option<Instant> {
        let expandable = self.load() + MAX_MARK_PAGE <= MAX_PENDING_JOBS;
        self.jobs
            .iter()
            .map(|j| j.not_before)
            .chain(
                self.batches
                    .iter()
                    .filter(move |_| expandable)
                    .map(|b| b.not_before),
            )
            .chain(self.transitions.iter().map(|t| t.not_before))
            .chain(
                self.resume
                    .iter()
                    // 掃除が残る間は再開走査を取らないので、その期限は数えない（数えると待機が 0 になり空回りする）。
                    .filter(|_| self.can_take_resume() && self.sweep.is_none())
                    .map(|r| r.not_before),
            )
            .chain(self.sweep.iter().map(|w| w.not_before))
            .min()
    }

    /// 同じ鍵の項目が既にあるか。
    fn has_job_key(&self, item: &JobItem) -> bool {
        self.jobs.iter().any(|j| j.same_key(item))
    }

    /// 結果の反映での積み直し。同じ鍵の項目（新しい版・打ち直しで再展開された項目）が既にあれば積まない。
    fn requeue_job(&mut self, item: JobItem) {
        if self.has_job_key(&item) {
            return;
        }
        if self.jobs.len() >= MAX_PENDING_JOBS {
            self.log(LOG_QUEUE_FULL);
            return;
        }
        self.jobs.push_back(item);
    }

    /// 展開で見つけた印のジョブを積む。同じ鍵では新しい版を残し、版が進んだら回数を戻す。
    fn push_expanded(&mut self, item: JobItem) {
        if let Some(existing) = self.jobs.iter_mut().find(|j| j.same_key(&item)) {
            if existing.lineage.version < item.lineage.version {
                existing.lineage = item.lineage;
                existing.attempts = 0;
                existing.not_before = item.not_before;
            }
            return;
        }
        self.jobs.push_back(item);
    }
}

/// 実行器の状態（`EngineCore` が 1 つ持つ）。
pub(crate) struct MaterializationExecutor {
    state: Mutex<ExecutorState>,
    wake: Condvar,
    #[cfg(test)]
    injection: Mutex<Option<InjectionFn>>,
    /// テスト専用: 残りの回数だけ、走査・失敗への移行を保存の失敗にする。
    #[cfg(test)]
    storage_faults: std::sync::atomic::AtomicU32,
    /// テスト専用: 残りの回数だけ、失敗への移行の比較つき書き換え（txn を開いた後）を保存の失敗にする。
    #[cfg(test)]
    cas_faults: std::sync::atomic::AtomicU32,
}

/// テスト専用: 文脈キーごとの注入関数。
#[cfg(test)]
type InjectionFn = std::sync::Arc<dyn Fn(&ContextKey) -> Option<TestInjection> + Send + Sync>;

/// テスト専用: ジョブの実行前に文脈キーごとへ注入する結果。
#[cfg(test)]
#[derive(Debug, Clone, Copy)]
pub(crate) enum TestInjection {
    Fail(JobFailure),
    Panic,
}

impl MaterializationExecutor {
    pub(crate) fn new() -> Self {
        Self {
            state: Mutex::new(ExecutorState::default()),
            wake: Condvar::new(),
            #[cfg(test)]
            injection: Mutex::new(None),
            #[cfg(test)]
            storage_faults: std::sync::atomic::AtomicU32::new(0),
            #[cfg(test)]
            cas_faults: std::sync::atomic::AtomicU32::new(0),
        }
    }

    pub(super) fn lock(&self) -> MutexGuard<'_, ExecutorState> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }
}

/// 取り出した作業。
enum Work {
    Batch(Batch),
    Sweep(StartupSweep),
    Resume(ResumeScan),
    Job(JobItem),
    Transition(TransitionItem),
}

/// Tx の COMMIT 成功後の積み先（Issue #3945）。sql 層の `SessionTransaction` が保留した matview を、
/// [`EngineCore::enqueue_materialization`] へ委ねる。
impl crate::sql::transaction::PostCommitMaterialization for EngineCore {
    fn enqueue_after_commit(&self, name: &str, lineage: MatviewLineage) {
        self.enqueue_materialization(name, lineage);
    }
}

impl EngineCore {
    /// 実行器が動く構成か。注入集合があり、読み取りレプリカでないとき真（レプリカでは実体が変更ログで届き、
    /// 書き込みも拒否される）。wire-server はこれが偽ならスレッドを起動しない。
    pub fn materialization_executor_enabled(&self) -> bool {
        self.materialization_contexts.is_some() && !self.storage.is_read_replica()
    }

    /// 実体化ジョブ独自の上限を差し替えたビルダーを返す（起動時 1 回。未呼び出しなら既定値）。
    pub fn with_materialization_job_limits(mut self, limits: MaterializationJobLimits) -> Self {
        self.materialization_job_limits = limits;
        self
    }

    /// commit 済みの (matview 名・世代) の実体化を積む入口。呼び出し元（#3943 の REFRESH・#3944 の autocommit の CREATE・#3945 の Tx 内の CREATE は結線済み）は印を立てた commit の
    /// 成功後にだけ呼ぶ。印の読み取りも展開もせず、積んで通知するだけ（O(1)・失敗を返さない）。
    /// 実行器が動かない構成では何もしない。
    pub(crate) fn enqueue_materialization(&self, name: &str, lineage: MatviewLineage) {
        if !self.materialization_executor_enabled() {
            return;
        }
        let exec = &self.materialization_executor;
        let mut st = exec.lock();
        if let Some(existing) = st
            .batches
            .iter_mut()
            .find(|b| b.name == name && b.generation == lineage.generation)
        {
            // 展開の途中なら、通り過ぎた文脈の印が打ち直されている可能性があるので先頭から読み直す。
            existing.cursor = None;
            existing.attempts = 0;
            existing.not_before = Instant::now();
        } else if st.batches.len() >= MAX_PENDING_BATCHES {
            st.log(LOG_QUEUE_FULL);
            // 落とした要求は永続化済みの印に残っている。容量が空いた後に拾い直せるよう、
            // 再開走査の要求を残す（走査側が満杯なら自身でバックオフ再試行する）。走査の進行中は先頭から読み直させない。
            match &st.resume {
                None => {
                    st.resume = Some(ResumeScan {
                        cursor: None,
                        attempts: 0,
                        not_before: Instant::now(),
                    });
                }
                // 先頭からの走査が待っているなら、それが落とした印も読む。
                Some(r) if r.cursor.is_none() => {}
                // 前方の位置から進む走査は通り過ぎた印を読み直さない。終わった後の再走査を予約する。
                Some(_) => st.rescan_after_resume = true,
            }
            drop(st);
            exec.wake.notify_one();
            return;
        } else {
            st.batches.push_back(Batch {
                name: name.to_string(),
                generation: lineage.generation,
                cursor: None,
                attempts: 0,
                not_before: Instant::now(),
            });
        }
        drop(st);
        exec.wake.notify_one();
    }

    /// 起動時の再開を要求する入口。印の表全体の走査を先頭から積んで通知するだけ（O(1)・失敗を返さない）。
    /// 走査・無効な印の消去・ジョブは実行器のスレッドで進み、呼び出し元（wire-server の起動処理）は完了を待たない。
    /// 注入集合が無い構成・読み取りレプリカでは何もしない（注入なしを空の集合として全部消さない）。
    /// 呼び出し位置は注入（`with_materialization_contexts`）の後・実行器スレッドの起動の前。
    pub fn request_materialization_resume(&self) {
        if !self.materialization_executor_enabled() {
            return;
        }
        let exec = &self.materialization_executor;
        let mut st = exec.lock();
        st.rescan_after_resume = false;
        st.resume = Some(ResumeScan {
            cursor: None,
            attempts: 0,
            not_before: Instant::now(),
        });
        drop(st);
        exec.wake.notify_one();
    }

    /// 起動時の掃除を要求する入口（Issue #3950）。認証構成から外れた文脈の実体と、定義・要求に属さない世代の回収を先頭から
    /// 積んで通知するだけ（O(1)・失敗を返さない）。実体の走査・削除は実行器のスレッドで進み、呼び出し元（wire-server の
    /// 起動処理）は完了を待たない。注入集合が無い・空の構成・読み取りレプリカでは何もしない（空の集合を「全部外れた」と
    /// 読んで全消去しない）。呼び出し位置は注入（`with_materialization_contexts`）の後・[`Self::request_materialization_resume`]
    /// の前（再開走査は掃除が残る間は取り出されない）。
    pub fn request_matview_startup_sweep(&self) {
        if !self.materialization_executor_enabled()
            || self
                .materialization_contexts
                .as_ref()
                .is_none_or(|l| l.is_empty())
        {
            return;
        }
        let exec = &self.materialization_executor;
        let mut st = exec.lock();
        st.sweep = Some(StartupSweep {
            phase: SweepPhase::first(),
            attempts: 0,
            not_before: Instant::now(),
        });
        drop(st);
        exec.wake.notify_one();
    }

    /// 起動時の掃除 1 ステップ。`Busy` は数えずに少し置いて同じ位置から再試行する。保存の失敗・panic は同じ位置から
    /// バックオフで再試行し、連続の失敗が再試行回数の上限を超えたら今回の起動の掃除を諦める（再開走査を塞がない）。
    fn run_sweep(&self, sweep: StartupSweep) {
        #[cfg(test)]
        let budget = self
            .materialization_executor
            .lock()
            .sweep_budget
            .unwrap_or(super::matview_startup_sweep::DEFAULT_SWEEP_BUDGET);
        #[cfg(not(test))]
        let budget = super::matview_startup_sweep::DEFAULT_SWEEP_BUDGET;
        let page = super::matview_startup_sweep::DEFAULT_ORPHAN_PAGE;
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            #[cfg(test)]
            if self.take_test_storage_fault() {
                return Err(JobFailure::Storage);
            }
            self.startup_sweep_step(&sweep.phase, budget, page)
        }));
        let limits = self.materialization_job_limits;
        let mut st = self.materialization_executor.lock();
        let now = Instant::now();
        let next = match outcome {
            Ok(Ok(SweepStep::Next(phase))) => StartupSweep {
                phase,
                attempts: 0,
                not_before: now,
            },
            Ok(Ok(SweepStep::Done)) => return,
            Ok(Err(JobFailure::Busy)) => StartupSweep {
                not_before: due_after(now, limits.backoff_after(1)),
                ..sweep
            },
            Ok(Err(JobFailure::ContextLimit)) => {
                st.log(LOG_CONTEXT_LIMIT);
                // 何も書かずに文脈の掃除を終え、孤児の登録へ進む。
                match sweep.phase {
                    SweepPhase::Contexts { .. } => StartupSweep {
                        phase: SweepPhase::Orphans(Default::default()),
                        attempts: 0,
                        not_before: now,
                    },
                    SweepPhase::Orphans(_) => return,
                }
            }
            Ok(Err(JobFailure::Storage)) | Err(_) => {
                let attempts = sweep.attempts.saturating_add(1);
                if attempts > limits.max_retries {
                    st.log(LOG_SWEEP_GAVE_UP);
                    return;
                }
                st.log(LOG_SWEEP_FAILED);
                StartupSweep {
                    attempts,
                    not_before: due_after(now, limits.backoff_after(attempts)),
                    ..sweep
                }
            }
            Ok(Err(_)) => {
                // 再試行しても変わらない失敗。今回の起動の掃除を諦める（何も確定させていない）。
                st.log(LOG_SWEEP_GAVE_UP);
                return;
            }
        };
        // 進行中に新しい要求が来ていれば（`sweep` が `Some`）、そちらが先頭から読むので続きは捨てる。
        if st.sweep.is_none() {
            st.sweep = Some(next);
        }
    }

    /// 再開走査 1 ページ: 譲る入口で 1 ページを分類し（`matview_resume`）、有効な「待ち」の (名前, 世代) を未展開の項目へ
    /// 積み直す。保存の失敗・panic は成功するまでバックオフ（上限 60 秒）で同じ位置から再試行する（評価ジョブの再試行上限の対象外）。
    fn run_resume(&self, scan: ResumeScan) {
        let limit = self.materialization_executor.lock().resume_limit();
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            #[cfg(test)]
            if self.take_test_storage_fault() {
                return Err(JobFailure::Storage);
            }
            self.resume_scan_page(scan.cursor.as_ref(), limit)
        }));
        let limits = self.materialization_job_limits;
        let mut st = self.materialization_executor.lock();
        let now = Instant::now();
        let retry_at = |attempts: u32| due_after(now, limits.backoff_after(attempts));
        let (attempts, retry_after) = match outcome {
            Ok(Ok(page)) => {
                let mut overflow = false;
                for (name, generation) in page.candidates {
                    let dup = st
                        .batches
                        .iter()
                        .any(|b| b.name == name && b.generation == generation);
                    if dup {
                        continue;
                    }
                    if st.batches.len() >= MAX_PENDING_BATCHES {
                        overflow = true;
                        break;
                    }
                    st.batches.push_back(Batch {
                        name,
                        generation,
                        cursor: None,
                        attempts: 0,
                        not_before: now,
                    });
                }
                if overflow {
                    // 並行する入口で余地が埋まった。落とさず、同じ位置から再試行する（積み済みは重複で飛ばす）。
                    (0, Some(retry_at(1)))
                } else {
                    // 走査の進行中に新しい要求が来ていれば（`resume` が `Some`）、そちらが先頭から読むので続きは捨てる。
                    match (page.next, &st.resume) {
                        (Some(next), None) => {
                            st.resume = Some(ResumeScan {
                                cursor: Some(next),
                                attempts: 0,
                                not_before: now,
                            });
                        }
                        // 走査の終端: 進行中に落とした要求があれば先頭から再走査する。
                        (None, None) if st.rescan_after_resume => {
                            st.rescan_after_resume = false;
                            st.resume = Some(ResumeScan {
                                cursor: None,
                                attempts: 0,
                                not_before: now,
                            });
                        }
                        // 先頭からの新しい走査が待っているなら、予約はそちらが満たす。
                        (_, Some(r)) if r.cursor.is_none() => st.rescan_after_resume = false,
                        _ => {}
                    }
                    return;
                }
            }
            Ok(Err(JobFailure::Busy)) => (0, Some(retry_at(1))),
            Ok(Err(JobFailure::ContextLimit)) => {
                st.log(LOG_CONTEXT_LIMIT);
                return;
            }
            Ok(Err(JobFailure::Storage)) | Err(_) => {
                st.log(LOG_RESUME_FAILED);
                let attempts = scan.attempts.saturating_add(1);
                (attempts, Some(retry_at(attempts)))
            }
            Ok(Err(_)) => {
                // 再試行しても変わらない失敗。走査を終える（印には触れていない）。
                st.log(LOG_RESUME_FAILED);
                return;
            }
        };
        if st.resume.is_none() {
            st.resume = Some(ResumeScan {
                cursor: scan.cursor,
                attempts,
                not_before: retry_after.unwrap_or(now),
            });
        }
    }

    /// 同期サイクル: 期限の来た作業を 1 件処理して返す。無ければ最大 `wait` だけ待つ（`wait` が 0 なら待たない）。
    /// 常駐スレッドが繰り返し呼ぶ入口で、テストは呼ばなければ止まったまま・`Idle`/`Deferred` まで回して流しきる。
    pub fn run_materialization_cycle(&self, wait: Duration) -> MaterializationCycle {
        if !self.materialization_executor_enabled() {
            return MaterializationCycle::Idle;
        }
        let exec = &self.materialization_executor;
        let mut st = exec.lock();
        let mut waited = false;
        loop {
            let now = Instant::now();
            if let Some(work) = Self::take_due(&mut st, now) {
                drop(st);
                self.process_work(work);
                return MaterializationCycle::Worked;
            }
            if waited || wait.is_zero() {
                return if st.is_empty() {
                    MaterializationCycle::Idle
                } else {
                    MaterializationCycle::Deferred
                };
            }
            let timeout = match st.next_due() {
                Some(t) => wait.min(t.saturating_duration_since(now)),
                None => wait,
            };
            st = exec
                .wake
                .wait_timeout(st, timeout)
                .unwrap_or_else(|p| p.into_inner())
                .0;
            waited = true;
        }
    }

    /// 期限の来た作業を 1 件取り出す。展開 → 再開走査 → 失敗への移行 → ジョブの順（新しい版のジョブを先に作る）。
    fn take_due(st: &mut ExecutorState, now: Instant) -> Option<Work> {
        // ジョブの容量に 1 ページぶんの余地が無い間は展開を選ばない（選んでも読めず戻すだけで、
        // ジョブ・移行が取り出されず容量が空かないまま回り続けるため）。
        if st.load() + MAX_MARK_PAGE <= MAX_PENDING_JOBS {
            if let Some(i) = st.batches.iter().position(|b| b.not_before <= now) {
                return st.batches.remove(i).map(Work::Batch);
            }
        }
        // 起動時の掃除は再開走査より先に取り出し、残る間（バックオフの待ちを含む）は再開走査を取らない。
        if st.sweep.is_some() {
            if st.sweep.as_ref().is_some_and(|w| w.not_before <= now) {
                return st.sweep.take().map(Work::Sweep);
            }
        } else if st.can_take_resume() && st.resume.as_ref().is_some_and(|r| r.not_before <= now) {
            return st.resume.take().map(Work::Resume);
        }
        if let Some(i) = st.transitions.iter().position(|t| t.not_before <= now) {
            return st.transitions.remove(i).map(Work::Transition);
        }
        if let Some(i) = st.jobs.iter().position(|j| j.not_before <= now) {
            return st.jobs.remove(i).map(Work::Job);
        }
        None
    }

    fn process_work(&self, work: Work) {
        match work {
            Work::Batch(b) => self.expand_batch(b),
            Work::Sweep(w) => self.run_sweep(w),
            Work::Resume(r) => self.run_resume(r),
            Work::Job(j) => self.run_queued_job(j),
            Work::Transition(t) => self.run_transition(t),
        }
    }

    /// 展開 1 ページ: 「待ち」の印だけを、印の現在の版でジョブにする。「失敗」・decode 不能は飛ばす。
    fn expand_batch(&self, batch: Batch) {
        let exec = &self.materialization_executor;
        // ジョブの容量に 1 ページぶんの余地が無いときは、読まずに後ろへ回す（印は読まない・落とさない）。
        {
            let mut st = exec.lock();
            if st.load() + MAX_MARK_PAGE > MAX_PENDING_JOBS {
                st.batches.push_back(batch);
                return;
            }
        }
        #[cfg(test)]
        let injected = self.take_test_storage_fault();
        #[cfg(not(test))]
        let injected = false;
        let page = self
            .storage
            .db()
            .begin_read()
            .map_err(|_| true)
            .and_then(|rt| if injected { Err(true) } else { Ok(rt) })
            .and_then(|rt| {
                list_marks_page_in(
                    &rt,
                    &batch.name,
                    batch.generation,
                    batch.cursor.as_ref(),
                    MAX_MARK_PAGE,
                )
                // 一時的な失敗（真）だけを再試行する。入力の範囲外など永続的な失敗は保持しても直らない。
                .map_err(|e| super::matview_job::read_failure(&e) == JobFailure::Storage)
            });
        let mut st = exec.lock();
        let page = match page {
            Ok(p) => p,
            Err(retryable) => {
                st.log(LOG_SCAN_FAILED);
                if !retryable {
                    return;
                }
                // 一時障害で印を取りこぼさないよう、成功するまでバックオフ（上限で固定）付きで保持する。
                // 走査は評価ジョブの再試行上限の対象にしない（回復後に Pending の印を処理できるようにする）。
                let attempts = batch.attempts.saturating_add(1);
                let mut again = batch;
                again.attempts = attempts;
                again.not_before = due_after(
                    Instant::now(),
                    self.materialization_job_limits.backoff_after(attempts),
                );
                let dup = st
                    .batches
                    .iter()
                    .any(|b| b.name == again.name && b.generation == again.generation);
                if !dup {
                    st.batches.push_back(again);
                }
                return;
            }
        };
        let now = Instant::now();
        for entry in page.entries {
            if let ListedMark::Valid { context, mark } = entry {
                if mark.state == MarkState::Pending && mark.version != 0 {
                    st.push_expanded(JobItem {
                        name: batch.name.clone(),
                        lineage: MatviewLineage {
                            generation: batch.generation,
                            version: mark.version,
                        },
                        context,
                        attempts: 0,
                        not_before: now,
                    });
                }
            }
        }
        if let Some(next) = page.next {
            // 展開中に同じ (名前, 世代) が積み直されていたら、そちらが先頭から全件を読むので残りは捨てる。
            let fresh = st
                .batches
                .iter()
                .any(|b| b.name == batch.name && b.generation == batch.generation);
            if !fresh {
                st.batches.push_back(Batch {
                    name: batch.name,
                    generation: batch.generation,
                    cursor: Some(next),
                    attempts: 0,
                    not_before: now,
                });
            }
        }
    }

    /// 文脈ジョブを 1 件実行し、結果を反映する。panic はこのジョブに閉じる。
    fn run_queued_job(&self, item: JobItem) {
        let job = MaterializationJob {
            name: item.name.clone(),
            lineage: item.lineage,
            context: item.context.clone(),
        };
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            #[cfg(test)]
            if let Some(inj) = self.test_injection(&job.context) {
                match inj {
                    TestInjection::Fail(f) => return Err(f),
                    TestInjection::Panic => panic!("injected materialization job panic"),
                }
            }
            self.run_materialization_job(&job)
        }));
        let limits = self.materialization_job_limits;
        let exec = &self.materialization_executor;
        let mut st = exec.lock();
        let now = Instant::now();
        let failure = match result {
            Ok(Ok(
                MaterializationJobOutcome::Materialized | MaterializationJobOutcome::Discarded(_),
            )) => {
                return;
            }
            Ok(Err(JobFailure::Busy)) => {
                // 待機上限の超過は失敗ではない。少し置いて末尾へ積み直す（数えない）。
                let mut again = item;
                again.not_before = due_after(now, limits.backoff_after(1));
                st.requeue_job(again);
                return;
            }
            Ok(Err(JobFailure::ContextLimit)) => {
                st.log(LOG_CONTEXT_LIMIT);
                return;
            }
            Ok(Err(f)) => f,
            Err(_) => {
                st.log(LOG_PANICKED);
                JobFailure::Storage
            }
        };
        let attempts = item.attempts.saturating_add(1);
        if attempts <= limits.max_retries {
            let mut again = item;
            again.attempts = attempts;
            again.not_before = due_after(now, limits.backoff_after(attempts));
            st.requeue_job(again);
            return;
        }
        st.log(LOG_RETRIES_EXHAUSTED);
        // 旧レイアウトが帰属待ちの間は「失敗」へ移さず、印は待ちのまま残す（移行の後の再開が拾う）。
        if failure != JobFailure::LegacyLayoutPending {
            // 取り出したジョブの枠を引き継ぐので上限では捨てない（展開が jobs + transitions で絞られる）。
            st.transitions.push_back(TransitionItem {
                name: item.name,
                lineage: item.lineage,
                context: item.context,
                attempts: 0,
                not_before: now,
            });
        }
    }

    /// 印を「失敗」へ移す。ジョブの（世代・版）との比較つきで、打ち直された新しい印には触れない。
    fn run_transition(&self, item: TransitionItem) {
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            crate::interrupt::suppressed(|| self.mark_failed_in_new_txn(&item))
        }));
        let exec = &self.materialization_executor;
        let mut st = exec.lock();
        match outcome {
            Ok(Ok(())) => {}
            Ok(Err(JobFailure::Busy)) => {
                let mut again = item;
                // 取り出し済みの 1 件ぶんの枠は自分のものなので、上限を理由に捨てない（捨てると印が待ちのまま残る）。
                again.not_before = due_after(
                    Instant::now(),
                    self.materialization_job_limits.backoff_after(1),
                );
                st.transitions.push_back(again);
            }
            Ok(Err(JobFailure::Storage)) => {
                st.log(LOG_FAIL_MARK_FAILED);
                // 保存要求には評価ジョブの再試行上限を適用せず、成功するまでバックオフ付きで保持する
                // （元ジョブは除去済みで、捨てると印が待ちのまま残るため。取り出し済みの枠を引き継ぐ）。
                let attempts = item.attempts.saturating_add(1);
                let limits = self.materialization_job_limits;
                let mut again = item;
                again.attempts = attempts;
                again.not_before = due_after(Instant::now(), limits.backoff_after(attempts));
                st.transitions.push_back(again);
            }
            Ok(Err(_)) | Err(_) => st.log(LOG_FAIL_MARK_FAILED),
        }
    }

    fn mark_failed_in_new_txn(&self, item: &TransitionItem) -> Result<(), JobFailure> {
        #[cfg(test)]
        if self.take_test_storage_fault() {
            return Err(JobFailure::Storage);
        }
        let txn = match self.storage.begin_background_job_txn() {
            Ok(Some(t)) => t,
            Ok(None) | Err(crate::storage::StorageError::WriteTxnHeldByCurrentSession) => {
                return Err(JobFailure::Busy)
            }
            Err(_) => return Err(JobFailure::Storage),
        };
        #[cfg(test)]
        let cas = if self.take_test_cas_fault() {
            Err(crate::catalog::CatalogError::Backend(redb::Error::from(
                redb::StorageError::Io(std::io::Error::other("injected")),
            )))
        } else {
            mark_failed_if_matches_in_txn(&txn, &item.name, item.lineage, &item.context)
        };
        #[cfg(not(test))]
        let cas = mark_failed_if_matches_in_txn(&txn, &item.name, item.lineage, &item.context);
        match cas {
            Ok(MarkCas::Applied) => {
                crate::recovery::commit_boundary::commit(txn).map_err(|_| JobFailure::Storage)
            }
            Ok(MarkCas::Absent | MarkCas::VersionMismatch) => {
                drop(txn);
                Ok(())
            }
            // 破損（decode 不能）だけを `Corrupt` にし、ストレージの失敗は `Storage` のまま返して
            // `run_transition` の再試行（要求を保持してバックオフ）へ回す（捨てると印が待ちのまま残る）。
            Err(e) => Err(super::matview_job::read_failure(&e)),
        }
    }

    /// テスト専用: 残りの注入回数があれば 1 つ消費して真。
    #[cfg(test)]
    fn take_test_storage_fault(&self) -> bool {
        use std::sync::atomic::Ordering::SeqCst;
        self.materialization_executor
            .storage_faults
            .try_update(SeqCst, SeqCst, |n| n.checked_sub(1))
            .is_ok()
    }

    /// テスト専用: 残りの注入回数があれば 1 つ消費して真（比較つき書き換えの保存の失敗）。
    #[cfg(test)]
    fn take_test_cas_fault(&self) -> bool {
        use std::sync::atomic::Ordering::SeqCst;
        self.materialization_executor
            .cas_faults
            .try_update(SeqCst, SeqCst, |n| n.checked_sub(1))
            .is_ok()
    }

    /// テスト専用: 次の `n` 回の失敗への移行の比較つき書き換えを保存の失敗にする。
    #[cfg(test)]
    pub(crate) fn inject_materialization_cas_faults_for_test(&self, n: u32) {
        self.materialization_executor
            .cas_faults
            .store(n, std::sync::atomic::Ordering::SeqCst);
    }

    /// テスト専用: 再開走査のページ件数を差し替える。
    #[cfg(test)]
    pub(crate) fn set_resume_page_limit_for_test(&self, n: usize) {
        self.materialization_executor.lock().resume_page_limit = Some(n);
    }

    /// テスト専用: 起動時の掃除の 1 txn の削除件数を差し替える（実効値は下限 4 に丸められる）。
    #[cfg(test)]
    pub(crate) fn set_matview_sweep_budget_for_test(&self, n: usize) {
        self.materialization_executor.lock().sweep_budget = Some(n);
    }

    /// テスト専用: 起動時の掃除が残っているか。
    #[cfg(test)]
    pub(crate) fn matview_startup_sweep_pending_for_test(&self) -> bool {
        self.materialization_executor.lock().sweep.is_some()
    }

    /// テスト専用: 再開走査が残っているか。
    #[cfg(test)]
    pub(crate) fn materialization_rescan_after_resume_for_test(&self) -> bool {
        self.materialization_executor.lock().rescan_after_resume
    }

    /// テスト専用: 再開走査が残っているか。
    #[cfg(test)]
    pub(crate) fn materialization_resume_pending_for_test(&self) -> bool {
        self.materialization_executor.lock().resume.is_some()
    }

    /// テスト専用: 次の `n` 回の走査・失敗への移行を保存の失敗にする。
    #[cfg(test)]
    pub(crate) fn inject_materialization_storage_faults_for_test(&self, n: u32) {
        self.materialization_executor
            .storage_faults
            .store(n, std::sync::atomic::Ordering::SeqCst);
    }

    #[cfg(test)]
    fn test_injection(&self, key: &ContextKey) -> Option<TestInjection> {
        let f = self
            .materialization_executor
            .injection
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()?;
        f(key)
    }

    /// テスト専用: ジョブの実行前に文脈キーごとの結果（失敗・panic）を注入する。
    #[cfg(test)]
    pub(crate) fn set_materialization_injection_for_test(
        &self,
        f: impl Fn(&ContextKey) -> Option<TestInjection> + Send + Sync + 'static,
    ) {
        *self
            .materialization_executor
            .injection
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(std::sync::Arc::new(f));
    }

    /// テスト専用: `Worked` が続く間（最大 `max_cycles` 回）サイクルを回し、最後の結果を返す。
    #[cfg(test)]
    pub(crate) fn drain_materialization_jobs_for_test(
        &self,
        max_cycles: usize,
    ) -> MaterializationCycle {
        let mut last = MaterializationCycle::Idle;
        for _ in 0..max_cycles {
            last = self.run_materialization_cycle(Duration::ZERO);
            if last != MaterializationCycle::Worked {
                break;
            }
        }
        last
    }

    /// テスト専用: 出した固定文言の履歴。
    #[cfg(test)]
    pub(crate) fn materialization_log_for_test(&self) -> Vec<&'static str> {
        self.materialization_executor.lock().emitted.clone()
    }

    /// テスト専用: 存在しない matview 名の文脈ジョブ（`not_before` は `due` の真偽で過去・遠い未来）を `n` 件直接積む。
    #[cfg(test)]
    pub(crate) fn fill_materialization_jobs_for_test(
        &self,
        n: usize,
        lineage: MatviewLineage,
        context: &ContextKey,
        due: bool,
    ) {
        let now = Instant::now();
        let not_before = if due {
            now
        } else {
            now + Duration::from_secs(3600)
        };
        let mut st = self.materialization_executor.lock();
        for i in 0..n {
            st.jobs.push_back(JobItem {
                name: format!("fill{i}"),
                lineage,
                context: context.clone(),
                attempts: 0,
                not_before,
            });
        }
    }

    /// テスト専用: 取り出せない（遠い未来の）失敗への移行を `n` 件直接積む。
    #[cfg(test)]
    pub(crate) fn fill_materialization_transitions_for_test(
        &self,
        n: usize,
        lineage: MatviewLineage,
        context: &ContextKey,
    ) {
        let not_before = Instant::now() + Duration::from_secs(3600);
        let mut st = self.materialization_executor.lock();
        for i in 0..n {
            st.transitions.push_back(TransitionItem {
                name: format!("fill{i}"),
                lineage,
                context: context.clone(),
                attempts: 0,
                not_before,
            });
        }
    }

    /// テスト専用: (未展開, 文脈ジョブ, 失敗への移行) の件数。
    #[cfg(test)]
    pub(crate) fn materialization_queue_lens_for_test(&self) -> (usize, usize, usize) {
        let st = self.materialization_executor.lock();
        (st.batches.len(), st.jobs.len(), st.transitions.len())
    }
}
