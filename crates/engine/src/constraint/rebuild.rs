//! 大きい一意キー索引の作り直しを、書いた文の外で進める（TABLE-16、Issue #4661。設計記録:
//! `docs/design/unique-index-split-rebuild.md`）。
//!
//! 流れ: 検査点（[`super::unique_index::ensure_tenant_index`]）が、残りの大きい作り直しを見つけて依頼を区間
//! （[`RebuildScope`]）に置き、`54000` を返す。write txn が破棄されて writer を放した後に、区間の持ち主が
//! 小さい commit で作り直す（[`rebuild_table`]）。
//! - 認可: 依頼を置けるのは検査点だけで、検査点は表の権限と行ポリシーの判定より後にある。権限の無い主体は、
//!   作り直しも writer の取得も起こせない
//! - やり直し: [`run_with_retry`] は、権限の判定を含む入口から文をやり直す。作り直しの間の `REVOKE`・DDL は
//!   新しい状態で判定される。取り消せない効果（[`mark_irreversible`]）の後は、やり直さずに `54000` を返す
//! - 暗黙 Tx: 失敗すると writer を放して終わるので、その後に作り直す（[`run_first_in_section`]・[`run_in_transaction`]）
//! - 明示 Tx: writer を持つ間は別の commit ができない。文の中で作り直しを試み、依頼を [`PendingRebuilds`] に
//!   残す。次に同じテナントの Tx が writer を取る直前に、1 commit 分だけ進める（[`advance_registered`]）

use super::unique_index::{self, StepBudget, StepResult};
use super::UniqueKeyPlan;
use crate::catalog::CatalogError;
use crate::interrupt::{InterruptReason, StatementDeadline};
use crate::sql::allowlist::SqlSurfaceError;
use crate::sql::transaction::{SessionTransaction, TransactionStatus};
use crate::storage::change_log::CaptureWriteTxn as _;
use crate::storage::{GatedWriteTxn, Storage, StorageError};
use crate::tenant::TenantWriteError;
use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap, VecDeque};
use std::marker::PhantomData;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// 1 つの文がやり直す回数の上限（1 回ごとに 1 表の作り直しが終わっている）。
const MAX_RETRIES: usize = 8;

/// 1 つの文が作り直しに使う時間の上限。文の期限（`statement_timeout`）が先なら `57014`。
const MAX_REBUILD_TIME: Duration = Duration::from_secs(300);

/// ほかの書き込みに譲りながら writer を待つ時間。過ぎたら普通の順番で待つ（譲り続けて進まないことを防ぐ）。
const YIELD_WAIT: Duration = Duration::from_secs(1);

/// 明示 Tx が、自分の writer を取る前に作り直しのために待つ時間の上限。
const REGISTERED_WAIT: Duration = Duration::from_secs(2);

/// 作り直しが残っていることを知らせる固定文言（表・索引・テナントの名前を入れない）。
const INCOMPLETE: &str =
    "unique index rebuild has not finished; completed work is kept, retry the statement to continue";

pub(crate) fn incomplete() -> SqlSurfaceError {
    SqlSurfaceError::PayloadTooLarge {
        detail: INCOMPLETE.to_string(),
    }
}

/// 検査点が、作り直しを区間の持ち主へ渡すときに返すエラー。`TriggerFailed` は `SqlSurfaceError` をそのまま運ぶ。
pub(super) fn deferred() -> TenantWriteError {
    TenantWriteError::TriggerFailed(incomplete())
}

/// 作り直しの依頼（テナントはサーバー側で導出した、その書き込みのテナント）。
#[derive(Debug, Clone, PartialEq, Eq)]
struct Request {
    tenant: Box<str>,
    table: Box<str>,
    /// 分けて作る GIN 索引の名前（Issue #4669）。`None` は一意キー索引。
    gin: Option<Box<str>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScopeKind {
    /// 持ち主が writer を放してから作り直す。検査点は `54000` を返す。
    Deferring,
    /// 明示 Tx と、DDL を積んだ暗黙 Tx の文。依頼を残すだけで、検査点は文の中で作り直す。
    InTransaction,
}

/// 区間に置かれた依頼。
#[derive(Debug, Clone, PartialEq, Eq)]
struct Found {
    request: Request,
    /// 文の外で作り直すか。偽は、文の中で作り終える小さい作り直しの控え。commit の上限に収まらなければ真になる
    /// （[`note_commit_refused`]）。
    large: bool,
}

#[derive(Debug)]
struct ScopeState {
    kind: ScopeKind,
    request: Option<Found>,
    irreversible: bool,
    /// 作り直しのために文を終えると決めた（[`must_end_statement`]）。
    must_end: bool,
}

thread_local! {
    static SCOPE: RefCell<Option<ScopeState>> = const { RefCell::new(None) };
}

/// 依頼を受け取る区間（RAII）。入れ子は最も内側が受け取り、drop で外側へ戻る。
///
/// 依頼は区間の中にしか残らないので、受け取られなかった依頼が同じスレッドの次の接続へ渡ることは無い。
pub(crate) struct RebuildScope {
    saved: Option<ScopeState>,
    /// スレッドローカルを操作するため、別スレッドへ移せないようにする。
    _not_send: PhantomData<Rc<()>>,
}

impl RebuildScope {
    fn enter(kind: ScopeKind) -> Self {
        // 前の文が使わなかった分は持ち越さない（登録は登録簿に残る）。
        if SCOPE.with(|s| s.borrow().is_none()) {
            let _ = crate::index_build::take_deferred_tenant();
        }
        let saved = SCOPE.with(|s| {
            s.borrow_mut().replace(ScopeState {
                kind,
                request: None,
                irreversible: false,
                must_end: false,
            })
        });
        Self {
            saved,
            _not_send: PhantomData,
        }
    }

    /// 外側に持ち主がいなければ、作り直しだけを引き受ける区間を張る（いれば外側に任せて `None`）。
    pub(crate) fn enter_if_absent() -> Option<Self> {
        (!Self::is_deferring()).then(|| Self::enter(ScopeKind::Deferring))
    }

    fn is_deferring() -> bool {
        SCOPE.with(|s| {
            s.borrow()
                .as_ref()
                .is_some_and(|st| st.kind == ScopeKind::Deferring)
        })
    }

    /// 区間を閉じて、置かれていた依頼を返す。
    fn finish(self) -> Option<Finished> {
        SCOPE.with(|s| {
            let mut s = s.borrow_mut();
            let st = s.as_mut()?;
            Some(Finished {
                found: st.request.take()?,
                retryable: !st.irreversible,
                must_end: st.must_end,
            })
        })
    }
}

/// 依頼を残して終わった区間。
#[derive(Debug)]
struct Finished {
    found: Found,
    /// 文をやり直せるか。
    retryable: bool,
    /// 作り直しのために文を終えると決めたか（[`must_end_statement`]）。
    must_end: bool,
}

/// 失敗した文の後に、作り直しをどこまで進めるか。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AfterFailure {
    /// 取り消し・切断か、作り直しと関係の無い失敗（`23505`・行ポリシー違反など）。何も進めない。
    Nothing,
    /// 文の期限（`statement_timeout`）か、文の途中の Tx の時間の上限で終わった。1 commit 分だけ進める。
    AdvanceOnce,
    /// 作り直しのために終わった。
    Rebuild,
}

impl Finished {
    /// `must_end` は、書き込み自体が 1 commit の上限を超えた文でも、小さい作り直しが混ざっていれば真になる。どちらが
    /// 超えさせたかは区別できないので、作り直しのための失敗として扱う（作り直しが済めば次は区別が付く）。
    fn after_failure(&self, error: &impl Interrupted) -> AfterFailure {
        match error.interrupted() {
            Some(InterruptReason::StatementTimeout | InterruptReason::TransactionTimeout) => {
                AfterFailure::AdvanceOnce
            }
            Some(InterruptReason::UserCancel | InterruptReason::ClientGone) => {
                AfterFailure::Nothing
            }
            None if self.must_end && self.found.large => AfterFailure::Rebuild,
            None => AfterFailure::Nothing,
        }
    }
}

/// 文のエラーが中断なら、その理由を返す。区間の持ち主が、作り直しを進めてよい終わり方かを見分けるために使う。
pub(crate) trait Interrupted {
    fn interrupted(&self) -> Option<InterruptReason>;
}

impl Interrupted for SqlSurfaceError {
    fn interrupted(&self) -> Option<InterruptReason> {
        match self {
            Self::QueryCanceled { reason } => Some(*reason),
            _ => None,
        }
    }
}

impl Interrupted for TenantWriteError {
    fn interrupted(&self) -> Option<InterruptReason> {
        match self {
            Self::TriggerFailed(e) => e.interrupted(),
            Self::Catalog(CatalogError::Interrupted(reason)) => Some(*reason),
            _ => None,
        }
    }
}

impl Drop for RebuildScope {
    fn drop(&mut self) {
        let mut saved = self.saved.take();
        SCOPE.with(|s| {
            let mut slot = s.borrow_mut();
            // 内側で起きた取り消せない効果は、外側の文にとっても取り消せない。文を終える決定も同じ。
            if let (Some(inner), Some(outer)) = (slot.as_ref(), saved.as_mut()) {
                outer.irreversible |= inner.irreversible;
                outer.must_end |= inner.must_end;
            }
            *slot = saved;
        });
    }
}

/// 今の文が、Tx の取り消しでは戻らない効果（ルーチン・トリガの実行、通知、外部の呼び出し）を起こした。
pub(crate) fn mark_irreversible() {
    SCOPE.with(|s| {
        if let Some(st) = s.borrow_mut().as_mut() {
            st.irreversible = true;
        }
    });
}

/// 変更ログの大きさの上限で commit できないと分かったときに呼ぶ。文の中の小さい作り直しが上限の一部を使って
/// いたなら、文の外で作り直す依頼に変える（同じ失敗を繰り返させない）。
pub(crate) fn note_commit_refused() {
    SCOPE.with(|s| {
        let mut st = s.borrow_mut();
        if let Some(st) = st.as_mut() {
            if let Some(found) = st.request.as_mut() {
                found.large = true;
                st.must_end = true;
            }
        }
    });
}

/// 作り直しのために文を終えると決めたか。真の間、ルーチンの `EXCEPTION` 節はどの条件でもエラーを捕まえない
/// （捕まえると、文が成功と返るのに書き込みだけが落ちる）。
pub(crate) fn must_end_statement() -> bool {
    SCOPE.with(|s| s.borrow().as_ref().is_some_and(|st| st.must_end))
}

/// 検査点が、作り直しを見つけたときに呼ぶ。真なら [`deferred`] を返して文を終える（`large` のときだけ）。
/// 区間が無いときと、一時表（commit 記録を持たない `Storage`）では、文の中で作る。
pub(super) fn request(
    write_txn: &redb::WriteTransaction,
    tenant: &str,
    table: &str,
    large: bool,
) -> bool {
    if !crate::storage::commit_log::is_recorded(write_txn) {
        return false;
    }
    SCOPE.with(|s| {
        s.borrow_mut().as_mut().is_some_and(|st| {
            if large || st.request.as_ref().is_none_or(|f| !f.large) {
                st.request = Some(Found {
                    request: Request {
                        tenant: tenant.into(),
                        table: table.into(),
                        gin: None,
                    },
                    large,
                });
            }
            let deferred = large && st.kind == ScopeKind::Deferring;
            st.must_end |= deferred;
            deferred
        })
    })
}

/// 登録の件数の上限（テナントごと・全体）。溢れたら古いものから捨てる。
const MAX_PENDING_PER_TENANT: usize = 64;
const MAX_PENDING_TOTAL: usize = 4096;

/// 明示 Tx の中で見つかった作り直しの登録（メモリだけ）。溢れても再起動で消えても、その表へ次に書いたときに
/// 登録し直す。最新の登録は必ず残るので、書き続ける限り進む。
#[derive(Debug, Default)]
pub(crate) struct PendingRebuilds {
    state: Mutex<PendingState>,
}

#[derive(Debug, Default)]
struct PendingState {
    queue: VecDeque<Pending>,
    /// ほかの Tx の開始では登録を試さないテナントと、その期限。登録ごとに休ませると、登録の数だけの Tx が続けて期限に
    /// 当たる。
    resting: HashMap<Box<str>, Instant>,
    /// どのテナントの登録も試さない期限。テナントの数が増えても、占有に使う時間の割合を [`REST_FACTOR`] で抑える。
    all_resting: Option<Instant>,
    /// 試した回数の通し番号。
    attempts: u64,
}

#[derive(Debug, Clone)]
struct Pending {
    request: Request,
    /// 最後に試したときの通し番号（未試行は 0）。
    tried: u64,
}

impl PendingState {
    /// 条件に合う登録を 1 つ選び、試した印を付ける。まだ試していないもの（新しい順）、最後に試したのが古いものの順に
    /// 回すので、失敗し続ける登録があっても残りは進む。
    fn pick(&mut self, matches: impl Fn(&Request) -> bool) -> Option<Request> {
        let attempt = self.attempts.saturating_add(1);
        let (_, found) = self
            .queue
            .iter_mut()
            .enumerate()
            .filter(|(_, p)| matches(&p.request))
            .min_by_key(|(i, p)| (p.tried, std::cmp::Reverse(*i)))?;
        found.tried = attempt;
        self.attempts = attempt;
        Some(found.request.clone())
    }
}

impl PendingRebuilds {
    fn lock(&self) -> std::sync::MutexGuard<'_, PendingState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn register(&self, request: Request) {
        let queue = &mut self.lock().queue;
        let known = queue.iter().position(|p| p.request == request);
        let tried = known.and_then(|i| queue.remove(i)).map_or(0, |p| p.tried);
        // 上限は種類ごとに数える（GIN の登録が一意キーの登録を追い出さない）。
        let same_kind = |p: &Pending| p.request.gin.is_some() == request.gin.is_some();
        let is_own = |p: &Pending| same_kind(p) && p.request.tenant == request.tenant;
        if queue.iter().filter(|p| is_own(p)).count() >= MAX_PENDING_PER_TENANT {
            if let Some(i) = queue.iter().position(is_own) {
                queue.remove(i);
            }
        } else if queue.iter().filter(|p| same_kind(p)).count() >= MAX_PENDING_TOTAL {
            if let Some(i) = queue.iter().position(same_kind) {
                queue.remove(i);
            }
        }
        queue.push_back(Pending { request, tried });
    }

    /// `tenant` の登録を 1 つ引き受ける。登録が無いか、テナントか全体が休みの間は `None`。
    /// - 引き受けると先に全体も休みへ入れる（試すのは同時に 1 つだけ）。[`Self::settle`] で結果を返す
    #[cfg(test)]
    fn claim(&self, tenant: &str, now: Instant) -> Option<Request> {
        self.claim_kind(tenant, now, false)
    }

    /// [`Self::claim`]。`gin_only` なら GIN の登録だけを選ぶ。
    fn claim_kind(&self, tenant: &str, now: Instant, gin_only: bool) -> Option<Request> {
        let mut state = self.lock();
        let own = state.resting.get(tenant);
        if own.into_iter().chain(&state.all_resting).any(|u| now < *u) {
            return None;
        }
        let request = state.pick(|r| &*r.tenant == tenant && (!gin_only || r.gin.is_some()))?;
        state.resting.retain(|_, until| now < *until);
        state.all_resting = now.checked_add(RETRY_DELAY);
        if let Some(until) = state.all_resting {
            state.resting.insert(tenant.into(), until);
        }
        Some(request)
    }

    /// [`Self::claim`] の結果。今からテナントを `rest`、全体を `held`（占有した時間）の [`REST_FACTOR`] 倍だけ休ませる。
    fn settle(&self, tenant: &str, rest: Duration, held: Duration) {
        let now = Instant::now();
        let mut state = self.lock();
        if let Some(until) = now.checked_add(rest) {
            state.resting.insert(tenant.into(), until);
        }
        state.all_resting = now.checked_add(held.saturating_mul(REST_FACTOR));
    }

    /// 試行を載せた Tx が無事に終わらなかったので、テナントを今から [`RETRY_DELAY`] の間休ませる。
    fn rest_after_failure(&self, tenant: &str) {
        if let Some(until) = Instant::now().checked_add(RETRY_DELAY) {
            self.lock().resting.insert(tenant.into(), until);
        }
    }

    fn remove(&self, request: &Request) {
        self.lock().queue.retain(|p| p.request != *request);
    }

    /// 休みを今終わらせる。
    #[cfg(test)]
    pub(crate) fn end_rests_for_test(&self) {
        let mut state = self.lock();
        state.resting.clear();
        state.all_resting = None;
    }

    /// 全体を長く休ませる（成功した文の後の 1 回分を止める）。
    #[cfg(test)]
    pub(crate) fn rest_all_for_test(&self) {
        self.lock().all_resting = Instant::now().checked_add(Duration::from_secs(3600));
    }

    /// 全体の休みだけを今終わらせる。
    #[cfg(test)]
    pub(crate) fn end_shared_rest_for_test(&self) {
        self.lock().all_resting = None;
    }

    /// `tenant` の休みの期限。
    #[cfg(test)]
    pub(crate) fn rest_until_for_test(&self, tenant: &str) -> Option<Instant> {
        self.lock().resting.get(tenant).copied()
    }

    #[cfg(test)]
    pub(crate) fn tables_for_test(&self, tenant: &str) -> Vec<String> {
        self.lock()
            .queue
            .iter()
            .filter(|p| &*p.request.tenant == tenant)
            .map(|p| p.request.table.to_string())
            .collect()
    }
}

/// 今の文が、作り直しの残る表へ書いたか。真なら、時間の上限で終わった後に区間の持ち主が 1 回進める。
pub(crate) fn has_request() -> bool {
    SCOPE
        .try_with(|s| {
            s.try_borrow()
                .is_ok_and(|s| s.as_ref().is_some_and(|st| st.request.is_some()))
        })
        .unwrap_or(false)
}

/// 今の区間に、文の外で作り直す依頼があるか。やり直しの入口が、作り直しの前の状態を記録するために使う。
pub(crate) fn is_requested() -> bool {
    SCOPE.with(|s| {
        let st = s.borrow();
        st.as_ref()
            .and_then(|st| st.request.as_ref())
            .is_some_and(|found| found.large)
    })
}

/// 作り直しの 1 回の待ち・読み取りに使ってよい、残り時間に対する割合の逆数。残りは、その後の文と commit に使う。
const TIME_SHARE: u32 = 4;

/// Tx が writer を取る前に作り直しを進めてよい残り時間の下限。これより短ければ、1 行と commit だけでも期限を
/// 使い切りうるので譲る。
const MIN_REMAINING: Duration = Duration::from_millis(50);

/// 登録された作り直しが失敗した・時間を使いすぎた後と、試行を載せた Tx が無事に終わらなかった後に、そのテナントの
/// 登録を、ほかの Tx の開始で次に試すまでの間隔。
const RETRY_DELAY: Duration = Duration::from_secs(5);

/// うまくいった試行の後に休ませる時間の、使った時間に対する倍率。登録された作り直しが占有に使う割合は 11 分の 1 以下になる。
const REST_FACTOR: u32 = 10;

/// 登録された作り直しを 1 回進めた Tx が持つ印。[`Self::finish`] せずに終わると（上限・期限・ほかの失敗）、その
/// テナントの登録を [`RETRY_DELAY`] の間休ませる。作り直しの残る表へ書いた文の失敗では休ませない（その表への
/// 再試行のたびに進める必要がある）。
pub(crate) struct CarriedRebuild {
    /// 参照で持つと、`Drop` のために `SessionTransaction` の借用が使い終わった後まで延びる。
    pending: Arc<PendingRebuilds>,
    tenant: Option<Box<str>>,
    advanced: bool,
}

impl CarriedRebuild {
    /// 一意キー索引を進めたか。真なら、その Tx の終わりに重ねて進めない（1 つの明示 Tx につき 1 commit 分）。
    /// GIN の分割の 1 回分は数えない（終わりの一意キーの 1 回分を奪わない）。
    pub(crate) fn advanced(&self) -> bool {
        self.advanced
    }

    /// Tx が無事に終わった。試行の後の休み（使った時間の [`REST_FACTOR`] 倍）だけを残す。
    pub(crate) fn finish(mut self) {
        self.tenant = None;
    }
}

impl Drop for CarriedRebuild {
    fn drop(&mut self) {
        if let Some(tenant) = self.tenant.take().filter(|_| !has_request()) {
            self.pending.rest_after_failure(&tenant);
        }
    }
}

/// `until`（Tx の上限の時刻）と文の期限のうち、早いほうまでの残り時間。どちらも無ければ `None`。
fn remaining(until: Option<Instant>) -> Option<Duration> {
    let now = crate::interrupt::clock_now();
    let statement = crate::interrupt::current_deadline().remaining_at(now);
    let txn = until.map(|at| at.saturating_duration_since(now));
    [statement, txn].into_iter().flatten().min()
}

/// `limit` を、[`remaining`] の一部に縮める。
fn share(limit: Duration, until: Option<Instant>) -> Duration {
    remaining(until).map_or(limit, |left| limit.min(left / TIME_SHARE))
}

/// GIN の 1 回分が行を読む時間と、成功した文の後に writer を待つ時間。
const GIN_STEP_TIME: Duration = Duration::from_millis(100);

/// writer の待ち方。
#[derive(Debug, Clone, Copy)]
enum Wait {
    /// ほかの書き込みに譲る（[`YIELD_WAIT`] まで）。
    Yielding,
    /// 普通の順番で、この時間まで待つ。
    AtMost(Duration),
    /// ほかの書き込みに譲り、この時間で取れなければ諦める。
    Briefly(Duration),
}

fn begin(storage: &Storage, wait: Wait) -> Result<GatedWriteTxn, StorageError> {
    match wait {
        Wait::Yielding => match storage.begin_rebuild_txn(true, YIELD_WAIT) {
            Err(StorageError::WriteLockTimeout) => {
                storage.begin_rebuild_txn(false, storage.write_lock_wait())
            }
            other => other,
        },
        Wait::AtMost(limit) => storage.begin_rebuild_txn(false, limit),
        Wait::Briefly(limit) => storage.begin_rebuild_txn(true, limit),
    }
}

/// 1 commit 分を進め、作り直すものがもう無ければ真を返す。
///
/// スキーマと索引の宣言は、この write txn で読み直す。表が消えた・一意キーが無くなった・完成済みなら何も
/// 書かない。commit は表の世代もキャッシュの世代も進めない（行もスキーマも変えない）。
/// `until` は、続けて動く Tx の上限の時刻（待ちと読み取りを、その残り時間の一部に縮める）。
fn step(
    storage: &Storage,
    request: &Request,
    wait: Wait,
    until: Option<Instant>,
) -> Result<bool, TenantWriteError> {
    // Tx の外の commit なので、呼び出し元の Tx の時間の上限では止めない（`until` で量だけを縮める）。
    crate::interrupt::txn_deadline::exempt(|| {
        step_outside(storage, request, wait, until, &mut None)
    })
}

fn step_outside(
    storage: &Storage,
    request: &Request,
    wait: Wait,
    until: Option<Instant>,
    acquired: &mut Option<Instant>,
) -> Result<bool, TenantWriteError> {
    let wait = match wait {
        Wait::AtMost(limit) => Wait::AtMost(share(limit, until)),
        Wait::Yielding => wait,
        Wait::Briefly(limit) => Wait::Briefly(share(limit, until)),
    };
    let write_txn = begin(storage, wait).map_err(crate::tenant::convert_write_txn_err)?;
    *acquired = Some(Instant::now());
    let result = step_in_txn(&write_txn, request, until)?;
    let StepResult::Advanced { complete } = result else {
        return Ok(true);
    };
    crate::tenant::check_interrupt_now()?;
    crate::recovery::commit_boundary::commit_cleanup(storage, write_txn)
        .map_err(TenantWriteError::from)?;
    #[cfg(feature = "test-sync-points")]
    storage.sync_point(crate::test_sync::SyncPoint::UniqueIndexRebuildStepCommitted);
    Ok(complete)
}

fn step_in_txn(
    write_txn: &redb::WriteTransaction,
    request: &Request,
    until: Option<Instant>,
) -> Result<StepResult, TenantWriteError> {
    let table = &*request.table;
    if let Some(index) = &request.gin {
        use crate::gin_index::split::{advance, GinStep};
        let time = share(GIN_STEP_TIME, until);
        return Ok(
            match advance(write_txn, &request.tenant, table, index, time)? {
                GinStep::Done => StepResult::AlreadyComplete,
                GinStep::Advanced { complete } => StepResult::Advanced { complete },
            },
        );
    }
    let schema = match crate::catalog::require_table_schema_write_any_identity(write_txn, table) {
        Ok(schema) => schema,
        Err(CatalogError::TableNotFound(_)) => return Ok(StepResult::AlreadyComplete),
        Err(e) => return Err(e.into()),
    };
    let decls = crate::catalog::table_expression_decls_in_txn(write_txn, table)?;
    let compiled =
        crate::sql::expression_key_index::CompiledIndexExpressions::compile(&schema, &decls.keys)?;
    let plan = UniqueKeyPlan::build(&schema, &decls)?;
    if plan.is_empty() {
        return Ok(StepResult::AlreadyComplete);
    }
    let rows_name = crate::catalog::user_rows_table_name(table);
    let row_table = write_txn
        .open_table_logged(crate::catalog::user_rows_table_def(&rows_name))
        .map_err(crate::catalog::map_row_table_error)?;
    let index_name = crate::catalog::user_uniq_table_name(table);
    let mut index_table = write_txn
        .open_table_logged(crate::catalog::user_uniq_table_def(&index_name))
        .map_err(CatalogError::from)?;
    let budget = StepBudget::for_table(&index_table, share(unique_index::STEP_TIME, until));
    unique_index::advance(
        &row_table,
        &mut index_table,
        &schema,
        &plan,
        compiled.as_ref(),
        &request.tenant,
        budget,
    )
}

/// [`rebuild_table`] の結果。どの場合も、進んだ分は残る。
enum Rebuilt {
    Complete,
    /// 時間の上限か、取り消し以外の失敗で止まった。
    Unfinished,
    /// 取り消し・文の期限（`57014`）。
    Canceled(SqlSurfaceError),
}

/// 時間切れで終わった文・Tx の後に、作り直しを 1 commit 分（少なくとも 1 行か 1 件のキー）進める。期限を見ないので、
/// 短い期限でも、writer が空いている再試行のたびに進む。ほかの書き手が writer を持ち続け、待ちの上限を過ぎた回は進まない。
/// 失敗しても呼び出し元の結果は変えない。writer を持たないスレッドから呼ぶ。
///
/// 期限を過ぎていれば残り時間は 0 なので、writer を待たず 1 行だけ読む。取り消しも、この 1 commit の間は見ない。
fn advance_ended(storage: &Storage, request: &Request) {
    let wait = Wait::AtMost(REGISTERED_WAIT);
    if let Ok(true) = crate::interrupt::suppressed(|| step(storage, request, wait, None)) {
        storage.pending_rebuilds().remove(request);
    }
}

/// 依頼された表の索引を、完成するか `until` を過ぎるまで作り直す。writer を持たないスレッドから呼ぶ。
/// `deadline` は、[`crate::interrupt::suppressed`] の中で動く持ち主が自分で見る文の期限。
fn rebuild_table(
    storage: &Storage,
    request: &Request,
    until: Instant,
    deadline: StatementDeadline,
) -> Rebuilt {
    let mut advanced = false;
    let canceled = |e: SqlSurfaceError, advanced: bool| {
        if !advanced && e.interrupted() == Some(InterruptReason::StatementTimeout) {
            advance_ended(storage, request);
        }
        Rebuilt::Canceled(e)
    };
    loop {
        if deadline.is_expired_at(crate::interrupt::clock_now()) {
            let reason = InterruptReason::StatementTimeout;
            return canceled(SqlSurfaceError::QueryCanceled { reason }, advanced);
        }
        if let Err(e) = crate::interrupt::check_now() {
            return canceled(e, advanced);
        }
        match step(storage, request, Wait::Yielding, None) {
            Ok(true) => return Rebuilt::Complete,
            Ok(false) if Instant::now() < until => advanced = true,
            Err(TenantWriteError::TriggerFailed(e @ SqlSurfaceError::QueryCanceled { .. })) => {
                return canceled(e, advanced)
            }
            Ok(false) | Err(_) => return Rebuilt::Unfinished,
        }
    }
}

/// 自動コミットの文が成功したときに残る依頼は、文と一緒に確定した小さい作り直しだけなので、何もしない。
fn nothing_after_success(_: &Storage, _: &Found) {}

/// 自動コミットの文を、大きい作り直しを挟んでやり直しながら実行する。
/// - 前提: 呼び出し元のスレッドは writer を持たない。`run` は、表の権限の判定を含む入口（引数はやり直した回数）
/// - 既に外側の持ち主がいれば、そのまま 1 回だけ実行する
/// - 回数・時間の上限に達した、または取り消せない効果の後なら、作り直しを進めた上で `54000` を返す
pub(crate) fn run_with_retry<T>(
    storage: &Storage,
    mut run: impl FnMut(usize) -> Result<T, SqlSurfaceError>,
) -> Result<T, SqlSurfaceError> {
    match RebuildScope::enter_if_absent() {
        Some(scope) => {
            let deadline = StatementDeadline::disabled();
            retry_loop(storage, scope, deadline, |e| e, nothing_after_success, run)
        }
        None => run(0),
    }
}

/// 分割実行の DML（`tenant::partitioned_dml`）用の [`run_with_retry`]。外側の持ち主がいても自分で受け取り、文の
/// 全体ではなく、残りのチャンクだけをやり直す。`canceled` は取り消し・期限を呼び出し元のエラーへ写す。
pub(crate) fn run_chunks_with_retry<T, E: Interrupted>(
    storage: &Storage,
    canceled: impl Fn(SqlSurfaceError) -> E,
    run: impl FnMut(usize) -> Result<T, E>,
) -> Result<T, E> {
    let scope = RebuildScope::enter(ScopeKind::Deferring);
    // 持ち主は `suppressed` の中で動くので、文の期限を自分で見る。
    let deadline = crate::interrupt::current_deadline();
    retry_loop(
        storage,
        scope,
        deadline,
        canceled,
        nothing_after_success,
        run,
    )
}

/// Sync 区間の暗黙 Tx の最初の文を、大きい作り直しを挟んでやり直しながら実行する。失敗した暗黙 Tx は writer を放して
/// 終わるので、その後に作り直せる。
/// - `run`: 2 回目以降は、権限を判定し直して Tx を開き直してから実行する（引数はやり直した回数）
pub(crate) fn run_first_in_section<T>(
    storage: &Storage,
    run: impl FnMut(usize) -> Result<T, SqlSurfaceError>,
) -> Result<T, SqlSurfaceError> {
    let scope = RebuildScope::enter(ScopeKind::Deferring);
    let deadline = StatementDeadline::disabled();
    retry_loop(storage, scope, deadline, |e| e, register, run)
}

/// 依頼を登録する。暗黙 Tx の成功した文にも使う（writer を持ち続け、確定が失敗すれば作り直しも取り消されるため）。
fn register(storage: &Storage, found: &Found) {
    storage.pending_rebuilds().register(found.request.clone());
}

fn retry_loop<T, E: Interrupted>(
    storage: &Storage,
    mut scope: RebuildScope,
    deadline: StatementDeadline,
    canceled: impl Fn(SqlSurfaceError) -> E,
    after_success: impl Fn(&Storage, &Found),
    mut run: impl FnMut(usize) -> Result<T, E>,
) -> Result<T, E> {
    let mut until = None;
    let mut rebuilt: Vec<Request> = Vec::new();
    loop {
        let result = run(rebuilt.len());
        let Some(finished) = scope.finish() else {
            if result.is_ok() {
                advance_deferred_gin(storage);
            }
            return result;
        };
        let error = match result {
            Ok(value) => {
                after_success(storage, &finished.found);
                advance_deferred_gin(storage);
                return Ok(value);
            }
            Err(e) => e,
        };
        let after = finished.after_failure(&error);
        let request = finished.found.request;
        match after {
            AfterFailure::Nothing => return Err(error),
            AfterFailure::AdvanceOnce => {
                advance_ended(storage, &request);
                return Err(error);
            }
            AfterFailure::Rebuild => {}
        }
        let until = *until.get_or_insert_with(|| Instant::now() + MAX_REBUILD_TIME);
        match rebuild_table(storage, &request, until, deadline) {
            Rebuilt::Complete => {}
            Rebuilt::Unfinished => return Err(error),
            Rebuilt::Canceled(e) => return Err(canceled(e)),
        }
        // 同じ表がもう一度無効になるのは、作り直しと並んで DDL が続くときだけ。追いかけ続けない。
        if !finished.retryable || rebuilt.len() >= MAX_RETRIES || rebuilt.contains(&request) {
            return Err(error);
        }
        rebuilt.push(request);
        scope = RebuildScope::enter(ScopeKind::Deferring);
    }
}

/// 自動コミットの文を、やり直さずに実行する。大きい作り直しが見つかれば、進めてから `54000` を返す。
/// 外側の持ち主がいれば、そちらに任せる。
pub(crate) fn run_without_retry<T>(
    storage: &Storage,
    run: impl FnOnce() -> Result<T, SqlSurfaceError>,
) -> Result<T, SqlSurfaceError> {
    let scope = RebuildScope::enter_if_absent();
    let result = run();
    finish_without_retry(storage, scope, |e| e, result)
}

/// [`RebuildScope::enter_if_absent`] で張った区間を閉じ、依頼があれば作り直しを進めてから結果を返す（文は
/// やり直さない）。`COPY`・HTTP・公開 API など、やり直しの入口を持たない書き込みが使う。
/// - 前提: 書き込みの write txn は破棄または commit 済み
pub(crate) fn finish_without_retry<T, E: Interrupted>(
    storage: &Storage,
    scope: Option<RebuildScope>,
    canceled: impl Fn(SqlSurfaceError) -> E,
    result: Result<T, E>,
) -> Result<T, E> {
    finish_once(storage, scope, canceled, nothing_after_success, result)
}

fn finish_once<T, E: Interrupted>(
    storage: &Storage,
    scope: Option<RebuildScope>,
    canceled: impl Fn(SqlSurfaceError) -> E,
    after_success: impl Fn(&Storage, &Found),
    result: Result<T, E>,
) -> Result<T, E> {
    let Some(scope) = scope else {
        return result;
    };
    let Some(finished) = scope.finish() else {
        if result.is_ok() {
            advance_deferred_gin(storage);
        }
        return result;
    };
    let error = match result {
        Ok(value) => {
            after_success(storage, &finished.found);
            advance_deferred_gin(storage);
            return Ok(value);
        }
        Err(e) => e,
    };
    let request = &finished.found.request;
    match finished.after_failure(&error) {
        AfterFailure::Nothing => {}
        AfterFailure::AdvanceOnce => advance_ended(storage, request),
        AfterFailure::Rebuild => {
            let until = Instant::now() + MAX_REBUILD_TIME;
            let deadline = StatementDeadline::disabled();
            if let Rebuilt::Canceled(e) = rebuild_table(storage, request, until, deadline) {
                return Err(canceled(e));
            }
        }
    }
    Err(error)
}

/// 開いている Tx の中の文を実行する（全部の文と `COPY` の共通の入口）。Tx が開いていない文と、外側に区間の持ち主が
/// いる文は、そのまま実行する。`run` は、失敗を Tx へ反映してから戻る。
/// - DDL を積んでいない暗黙 Tx: 失敗すると writer を放して終わる。その後に作り直しを終え、`54000` を返す
/// - 明示 Tx と DDL を積んだ暗黙 Tx（定義が外から見えない）: 文の中で作り直し、残りを登録する。暗黙 Tx は次の開始で
///   進める機会が無いので、終わっていればここで 1 commit 分だけ進める
pub(crate) fn run_in_transaction<'e, T>(
    storage: &Storage,
    txn: &mut SessionTransaction<'e>,
    run: impl FnOnce(&mut SessionTransaction<'e>) -> Result<T, SqlSurfaceError>,
) -> Result<T, SqlSurfaceError> {
    if txn.status() != TransactionStatus::InTransaction || RebuildScope::is_deferring() {
        return run(txn);
    }
    if txn.is_implicit_without_ddl() {
        let scope = RebuildScope::enter(ScopeKind::Deferring);
        let result = run(txn);
        return finish_once(storage, Some(scope), |e| e, register, result);
    }
    let scope = RebuildScope::enter(ScopeKind::InTransaction);
    let result = run(txn);
    if let Some(finished) = scope.finish() {
        register(storage, &finished.found);
        // 失敗した文では、印は Tx と一緒にもう外れている。
        txn.finish_carried_rebuild();
        let unfinished = result
            .as_ref()
            .is_err_and(|e| finished.after_failure(e) != AfterFailure::Nothing);
        if unfinished {
            // writer を `ROLLBACK TO` のために持ち続けるなら、Tx が終わるときに進める。
            let request = finished.found.request;
            let Request { tenant, table, .. } = request.clone();
            if !txn.note_unfinished_rebuild(tenant.into(), table.into()) && !txn.advanced_rebuild()
            {
                advance_ended(storage, &request);
            }
        }
    }
    result
}

/// Tx が writer を取る直前に、同じテナントの登録済みの作り直しを 1 commit 分だけ進める。
/// - 前提: 呼び出し元は writer を持たない。ほとんどの文は権限の判定の後に来るが、占有の後で拒否される文では、
///   権限の無い主体でも来る。触るのは自分のテナントの登録だけで、行は見せない
/// - 失敗・待ちの上限・中断は無視する（その Tx とは関係の無い作業なので、Tx を失敗させない）
/// - `until`: その Tx の時間の上限の時刻。これと文の期限までの残り時間の一部しか使わず、Tx の文と commit の分を
///   残す。残りが [`MIN_REMAINING`] より短ければ何もしない
/// - 試した後は、使った時間の [`REST_FACTOR`] 倍（失敗したか残り時間の半分を超えて使ったら [`RETRY_DELAY`]）だけ、
///   テナントの全部の登録を休ませる。表へ書いた自動コミットの文による作り直しは、休みに関わらず進む
/// - 戻り値: 試したときの印。呼び出し元の Tx が持ち、無事に終わったら [`CarriedRebuild::finish`] を呼ぶ
#[must_use = "the transaction must carry the mark until it ends"]
pub(crate) fn advance_registered(
    storage: &Storage,
    tenant: &str,
    until: Option<Instant>,
) -> Option<CarriedRebuild> {
    register_deferred_gin(storage);
    let wait = Wait::AtMost(REGISTERED_WAIT);
    advance_claimed(storage, tenant, until, wait, false)
}

/// commit が控えた分割の登録を、登録簿へ移す。
fn register_deferred_gin(storage: &Storage) {
    let Some(log) = storage.commit_log() else {
        return;
    };
    for deferred in log.index_builds().take_deferred() {
        storage.pending_rebuilds().register(Request {
            tenant: deferred.tenant.into(),
            table: deferred.table.into(),
            gin: Some(deferred.index.into()),
        });
    }
}

/// この文の commit が分割を登録していれば、1 回分だけ進める。区間の持ち主と暗黙 Tx の確定が、成功を返す直前に呼ぶ。
/// - 前提: writer は放してある
/// - 失敗・取り消し・期限は無視し、文の結果を変えない
pub(crate) fn advance_deferred_gin(storage: &Storage) {
    let Some(tenant) = crate::index_build::take_deferred_tenant() else {
        return;
    };
    register_deferred_gin(storage);
    let wait = Wait::Briefly(GIN_STEP_TIME);
    let mark = crate::interrupt::suppressed(|| advance_claimed(storage, &tenant, None, wait, true));
    if let Some(mark) = mark {
        mark.finish();
    }
}

/// GIN の登録の、覚え（`index_build`）の鍵。
fn gin_id(request: &Request, index: &str) -> crate::index_build::IndexId {
    crate::index_build::DeferredGin {
        tenant: request.tenant.to_string(),
        table: request.table.to_string(),
        index: index.to_string(),
    }
    .id()
}

/// 引き受けた登録の writer の待ち方。GIN の分割は急がないので、明示 Tx の開始からでも短くしか待たない
/// （他が writer を長く持つ間、開始が遅れたり `lock_timeout` の `55P03` が遅れたりしない）。
fn step_wait(request: &Request, wait: Wait) -> Wait {
    if request.gin.is_some() {
        Wait::Briefly(GIN_STEP_TIME)
    } else {
        wait
    }
}

/// 休みを守って、`tenant` の登録を 1 つ 1 commit 分進める。
fn advance_claimed(
    storage: &Storage,
    tenant: &str,
    until: Option<Instant>,
    wait: Wait,
    gin_only: bool,
) -> Option<CarriedRebuild> {
    let left = remaining(until);
    if left.is_some_and(|left| left < MIN_REMAINING) {
        return None;
    }
    let started = Instant::now();
    let pending = storage.pending_rebuilds();
    let request = pending.claim_kind(tenant, started, gin_only)?;
    // 無効へ戻す前からの登録は、見送りの間は進めずに外す（書き込みが登録し直す）。
    if let (Some(index), Some(log)) = (&request.gin, storage.commit_log()) {
        if log.index_builds().is_blocked(&gin_id(&request, index)) {
            pending.remove(&request);
            pending.settle(tenant, Duration::ZERO, Duration::ZERO);
            return None;
        }
    }
    let wait = step_wait(&request, wait);
    let mut acquired = None;
    let advanced = crate::interrupt::txn_deadline::exempt(|| {
        step_outside(storage, &request, wait, until, &mut acquired)
    });
    if let Ok(true) = advanced {
        pending.remove(&request);
    }
    if let (Some(index), Some(log)) = (&request.gin, storage.commit_log()) {
        let id = gin_id(&request, index);
        match advanced {
            Ok(true) => log.index_builds().forget(&id),
            Ok(false) => log.index_builds().unblock(&id),
            // writer を取った後の失敗（1 行が 1 commit に入らないなど）は、次の書き込みで繰り返さない。
            // 取り消し・期限は索引が原因でないので、見送らずに登録を残す。
            Err(ref e) if acquired.is_some() && e.interrupted().is_none() => {
                log.index_builds().block(&id);
                pending.remove(&request);
            }
            Err(_) => {}
        }
    }
    // GIN の分割が writer を取れなかった回は、テナントを休ませない（一意キー索引の作り直しを止めない）。
    if request.gin.is_some() && acquired.is_none() {
        pending.settle(tenant, Duration::ZERO, Duration::ZERO);
        return None;
    }
    let used = started.elapsed();
    let overused = left.is_some_and(|left| used > left / 2);
    let rest = if advanced.is_err() || overused {
        RETRY_DELAY
    } else {
        used.saturating_mul(REST_FACTOR).min(RETRY_DELAY)
    };
    let held = acquired.map_or(Duration::ZERO, |at| at.elapsed());
    pending.settle(tenant, rest, held);
    Some(CarriedRebuild {
        pending: Arc::clone(pending),
        tenant: Some(tenant.into()),
        advanced: request.gin.is_none() && advanced.is_ok(),
    })
}

/// 終わった Tx の作り直しの残る表（`(テナント, 表)`）の登録を、1 つだけ 1 commit 分進める。捨てた作り直しを、同じ
/// 再試行が繰り返すのを防ぐ。
/// - 前提: writer は放してある。渡すのは、時間の上限か 1 commit の上限で終わった Tx が書いた表と、期限か作り直しの
///   ために失敗した文の表だけ（取り消し・切断・ほかの失敗では渡さない）。どちらも権限の判定は済んでいる
/// - 索引が既に完成している登録は、writer を待たずに外す
/// - 戻り値: 進めようとしたか（待ちの上限などで進まなかった場合を含む）
pub(crate) fn advance_written(storage: &Storage, written: &BTreeSet<(String, String)>) -> bool {
    if written.is_empty() {
        return false;
    }
    let pending = storage.pending_rebuilds();
    let next = || {
        pending.lock().pick(|r| {
            r.gin.is_none()
                && written
                    .iter()
                    .any(|(tenant, table)| **tenant == *r.tenant && **table == *r.table)
        })
    };
    while let Some(request) = next() {
        if !is_committed_complete(storage, &request) {
            advance_ended(storage, &request);
            return true;
        }
        pending.remove(&request);
    }
    false
}

/// 確定済みの索引が完成しているか。読めない・宣言を束縛できないときは偽（[`step`] が writer の下で判定し直す）。
fn is_committed_complete(storage: &Storage, request: &Request) -> bool {
    use redb::ReadableDatabase;
    let table = &*request.table;
    let read = || -> Result<bool, TenantWriteError> {
        let txn = storage.db().begin_read().map_err(StorageError::from)?;
        let schema = crate::catalog::live_table_schema_in_src(&txn, table)?;
        let name = crate::catalog::user_uniq_table_name(table);
        let index = txn
            .open_table(crate::catalog::user_uniq_table_def(&name))
            .map_err(CatalogError::from)?;
        super::PkIndexProbe::for_read(&txn, table, &schema)?.marker_valid(&index, &request.tenant)
    };
    read().unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(tenant: &str, table: &str) -> Request {
        Request {
            tenant: tenant.into(),
            table: table.into(),
            gin: None,
        }
    }

    #[test]
    fn a_gin_step_only_waits_briefly_for_the_writer() {
        let key = request("t", "a");
        let gin = Request {
            gin: Some("i".into()),
            ..request("t", "a")
        };
        for wait in [Wait::AtMost(REGISTERED_WAIT), Wait::Briefly(GIN_STEP_TIME)] {
            let chosen = step_wait(&gin, wait);
            assert!(matches!(chosen, Wait::Briefly(d) if d == GIN_STEP_TIME));
        }
        let chosen = step_wait(&key, Wait::AtMost(REGISTERED_WAIT));
        assert!(matches!(chosen, Wait::AtMost(d) if d == REGISTERED_WAIT));
    }

    #[test]
    fn a_full_tenant_only_evicts_its_own_oldest_entry() {
        let pending = PendingRebuilds::default();
        pending.register(request("other", "t"));
        for i in 0..=MAX_PENDING_PER_TENANT {
            pending.register(request("own", &format!("t{i}")));
        }
        assert_eq!(pending.tables_for_test("other"), ["t"]);
        let own = pending.tables_for_test("own");
        assert_eq!(own.len(), MAX_PENDING_PER_TENANT);
        assert_eq!(own.first().map(String::as_str), Some("t1"));
        assert_eq!(
            pending.claim("own", Instant::now()),
            Some(request("own", &format!("t{MAX_PENDING_PER_TENANT}")))
        );
        pending.end_rests_for_test();
        assert_eq!(pending.claim("missing", Instant::now()), None);
    }

    #[test]
    fn the_total_is_bounded_and_the_newest_entry_is_always_kept() {
        let pending = PendingRebuilds::default();
        for i in 0..MAX_PENDING_TOTAL + 10 {
            pending.register(request(&format!("tenant{i}"), "t"));
            assert!(pending
                .claim(&format!("tenant{i}"), Instant::now())
                .is_some());
            pending.end_rests_for_test();
        }
        assert_eq!(pending.lock().queue.len(), MAX_PENDING_TOTAL);
    }

    #[test]
    fn a_rest_covers_every_entry_of_its_tenant_only() {
        let pending = PendingRebuilds::default();
        for (tenant, table) in [("a", "old"), ("a", "new"), ("b", "t")] {
            pending.register(request(tenant, table));
        }
        let now = Instant::now();
        assert_eq!(pending.claim("a", now), Some(request("a", "new")));
        assert_eq!(pending.claim("a", now), None, "claimed by another Tx");
        pending.settle("a", RETRY_DELAY, Duration::ZERO);
        pending.register(request("a", "new"));
        pending.register(request("a", "third"));
        assert_eq!(pending.claim("a", now), None, "resting");
        assert_eq!(pending.claim("b", Instant::now()), Some(request("b", "t")));
        pending.settle("b", RETRY_DELAY, Duration::ZERO);

        let later = Instant::now() + RETRY_DELAY;
        assert_eq!(pending.claim("a", later), Some(request("a", "third")));
        pending.settle("a", Duration::ZERO, Duration::ZERO);
        assert_eq!(
            pending.claim("a", Instant::now()),
            Some(request("a", "old"))
        );
    }

    /// 占有した時間の [`REST_FACTOR`] 倍の間は、別のテナントの登録も試さない（テナントの数で割合が増えない）。
    #[test]
    fn the_share_of_the_writer_is_bounded_across_tenants() {
        let pending = PendingRebuilds::default();
        pending.register(request("a", "t"));
        pending.register(request("b", "t"));
        let held = Duration::from_secs(1);
        let now = Instant::now();
        assert!(pending.claim("a", now).is_some());
        assert_eq!(pending.claim("b", now), None, "one attempt at a time");
        pending.settle("a", Duration::ZERO, held);
        assert_eq!(pending.claim("b", now + held * (REST_FACTOR - 1)), None);
        pending.rest_after_failure("a");
        assert_eq!(
            pending.claim("b", now),
            None,
            "it does not cut the shared rest"
        );
        let later = Instant::now() + held * REST_FACTOR;
        assert_eq!(pending.claim("b", later), Some(request("b", "t")));
    }

    /// 失敗し続けて登録し直される表があっても、ほかの登録に順番が回る。
    #[test]
    fn entries_take_turns_even_if_one_is_registered_after_every_failure() {
        let pending = PendingRebuilds::default();
        for table in ["x", "y", "hot"] {
            pending.register(request("a", table));
        }
        let mut turns = Vec::new();
        for _ in 0..6 {
            let claimed = pending.claim("a", Instant::now()).expect("an entry");
            turns.push(claimed.table.to_string());
            pending.settle("a", RETRY_DELAY, Duration::ZERO);
            pending.end_rests_for_test();
            pending.register(request("a", "hot"));
        }
        assert_eq!(turns, ["hot", "y", "x", "hot", "y", "x"]);
    }

    #[test]
    fn scopes_nest_and_do_not_leak_requests() {
        let found = Found {
            request: request("a", "t"),
            large: true,
        };
        let set = || {
            SCOPE.with(|s| {
                if let Some(st) = s.borrow_mut().as_mut() {
                    st.request = Some(found.clone());
                }
            });
        };
        let outer = RebuildScope::enter(ScopeKind::Deferring);
        assert!(RebuildScope::enter_if_absent().is_none());
        {
            let _inner = RebuildScope::enter(ScopeKind::InTransaction);
            set();
            mark_irreversible();
        }
        assert!(
            outer.finish().is_none(),
            "the inner request is not inherited"
        );
        assert!(SCOPE.with(|s| s.borrow().is_none()));

        let outer = RebuildScope::enter(ScopeKind::Deferring);
        drop({
            let inner = RebuildScope::enter(ScopeKind::Deferring);
            mark_irreversible();
            inner
        });
        set();
        let finished = outer.finish().expect("a request");
        assert_eq!((finished.found, finished.retryable), (found.clone(), false));
        assert!(!must_end_statement());

        let outer = RebuildScope::enter(ScopeKind::InTransaction);
        {
            let _inner = RebuildScope::enter(ScopeKind::InTransaction);
            note_commit_refused();
            assert!(!must_end_statement(), "no rebuild took part");
            set();
            note_commit_refused();
        }
        assert!(must_end_statement(), "the outer block must not catch it");
        drop(outer);
        assert!(!must_end_statement());
    }
}
