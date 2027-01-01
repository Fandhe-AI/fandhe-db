//! 文の協調的中断（設計記録: `docs/design/statement-interrupt.md`）。
//!
//! wire-server の接続スレッドが「この文の実行を止めたい」状況（クライアント切断など）を検出する
//! `poll` を [`InterruptScope::install`] で thread-local に積み、engine の長い走査ループが
//! [`check`] を呼ぶたびに（[`CHECK_STRIDE`] 回に 1 回）評価して `57014`
//! （[`crate::error_format::ErrorClass::QueryCanceled`]）で打ち切る。
//!
//! - wire-server の `post_auth_loop` が `'Q'`／`'E'` のメッセージ処理ごとにスコープを入れる。
//! - 確認点: `sql::scan`・`window`・`group_by`・`aggregate`・`join`・`relation_snapshot` の行ループ、
//!   書き込み（INSERT／UPDATE／DELETE／UPSERT／TRUNCATE）・COPY・ベクトル検索（arena 走査・DISTANCE
//!   段）・GPU バッチ。集計の行ループと GROUP BY の索引の列挙形のスロットループは [`RowCheck`] 経由で、
//!   行ごとのコストをループ局所のカウンタだけにする（[`ROW_CHECK_INTERVAL`] 行ごとに即時評価）。
//! - 文単位のデッドライン（[`DeadlineScope`]・[`StatementDeadline`]）は同じ [`check`] に時刻比較を
//!   足して実現し、poll スタックとは別の thread-local スロットに持つ（`deadline.rs` の `//!` 参照）。
//!   書き込みロック待ちは期限内に計上する（[`effective_lock_wait`]・[`lock_wait_error`]）。分割実行
//!   DML は [`suppressed`] を維持しつつ期限だけ注入時計で明示評価する（`tenant/partitioned_dml.rs`）。
//! - 書き込みの占有を持つ Tx の時間の上限も同じ確認点で見る（`txn_deadline.rs`。`54000`）。
//!
//! 安全性: 中断は commit 前の `Err` としてしか起きない（確認点を commit 処理・台帳・成功境界より後ろに
//! 置かない）。このため autocommit は副作用ゼロ、明示トランザクションは `Failed`（`25P02`）という
//! 既存の契約がそのまま成り立つ。スコープは thread-local なので、他接続の文へ届く経路は存在しない。

mod deadline;
mod statement_timeout;
pub(crate) mod txn_deadline;

#[cfg(test)]
pub(crate) use deadline::install_fire_at_nth_check;
pub use deadline::{
    checks_seen, current_deadline, install_fire_after_checks,
    install_fire_after_checks_counting_immediate, probe_fired_site, DeadlineGuard, DeadlineScope,
    StatementDeadline,
};
pub(crate) use deadline::{effective_lock_wait, is_expired_now, lock_wait_error};
pub use statement_timeout::{
    format_statement_timeout, parse_statement_timeout_text, validate_statement_timeout_ms,
    StatementTimeoutOutOfRange, DEFAULT_STATEMENT_TIMEOUT_MS, INVALID_STATEMENT_TIMEOUT_DETAIL,
    MAX_STATEMENT_TIMEOUT_MS,
};

use std::cell::{Cell, RefCell};
use std::marker::PhantomData;
use std::rc::Rc;
use std::time::Instant;

/// 中断の理由。エラー文言は理由ごとの固定文言のみで、件数・テナント情報を含めない。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InterruptReason {
    /// クライアントが切断した（wire-server の生存確認が検出）。
    ClientGone,
    /// 利用者による取り消し（将来の CancelRequest 受理用の拡張点。現状は発生しない）。
    UserCancel,
    /// 文のデッドライン超過（#1951 の [`DeadlineScope`] が [`check`] で検出する）。
    StatementTimeout,
    /// 書き込みの占有を持つ Tx が、時間の上限を文の途中で過ぎた。文の開始時の上限超過と同じ `54000` になる。
    TransactionTimeout,
}

/// 中断判定を [`check`] 何回に 1 回行うか。判定本体（ソケット probe 等）は高価なため、
/// 通常の行ごとのコストは thread-local のカウンタ加算だけにする。
pub const CHECK_STRIDE: u32 = 1024;

/// 時計の読み出し口。デッドライン判定の唯一の時計読み出し点で、テストでは読み出し回数を数えて
/// 「無効時は時計を読まない」「stride ごとに 1 回」を決定的に検証する。
pub(crate) fn clock_now() -> Instant {
    #[cfg(test)]
    {
        CLOCK_READS.with(|c| c.set(c.get() + 1));
        CLOCK_JUMP.with(|j| {
            if let Some((left, by)) = j.get() {
                if left == 0 {
                    CLOCK_SKEW.with(|k| k.set(k.get() + by));
                    j.set(None);
                } else {
                    j.set(Some((left - 1, by)));
                }
            }
        });
        Instant::now() + CLOCK_SKEW.with(Cell::get)
    }
    #[cfg(not(test))]
    Instant::now()
}

#[cfg(test)]
thread_local! {
    static CLOCK_READS: Cell<u64> = const { Cell::new(0) };
    /// テスト専用の時計の進み（[`clock_now`] に加算される）。スケジューリング遅延から切り離して期限切れを作る。
    static CLOCK_SKEW: Cell<std::time::Duration> = const { Cell::new(std::time::Duration::ZERO) };
    /// テスト専用: 残り読み出し回数と進み幅。`left` 回の読み出しの後の次の読み出しで時計を `by` 進める。
    static CLOCK_JUMP: Cell<Option<(u64, std::time::Duration)>> = const { Cell::new(None) };
}

/// このスレッドでの [`clock_now`] の累計呼び出し回数（テスト専用）。
#[cfg(test)]
pub(crate) fn clock_reads() -> u64 {
    CLOCK_READS.with(Cell::get)
}

/// [`advance_clock`]・[`schedule_clock_jump`] が返すガード。drop で時計の進みと予約を元へ戻す
/// （スレッドが再利用されても他のテストの時計を汚さない）。
#[cfg(test)]
#[must_use = "dropping the guard immediately restores the clock"]
pub(crate) struct ClockGuard {
    skew: std::time::Duration,
    jump: Option<(u64, std::time::Duration)>,
}

#[cfg(test)]
impl Drop for ClockGuard {
    fn drop(&mut self) {
        CLOCK_SKEW.with(|k| k.set(self.skew));
        CLOCK_JUMP.with(|j| j.set(self.jump));
    }
}

#[cfg(test)]
fn clock_guard() -> ClockGuard {
    ClockGuard {
        skew: CLOCK_SKEW.with(Cell::get),
        jump: CLOCK_JUMP.with(Cell::get),
    }
}

/// 時計を `by` 進める（テスト専用。以降の [`clock_now`] に反映され、ガードの drop で戻る）。
#[cfg(test)]
pub(crate) fn advance_clock(by: std::time::Duration) -> ClockGuard {
    let g = clock_guard();
    CLOCK_SKEW.with(|k| k.set(k.get() + by));
    g
}

/// `after_reads` 回の [`clock_now`] の後の次の読み出しで時計を `by` 進める（テスト専用。ガードの drop で戻る）。
/// 確認点の位置を、読み出し回数の較正で決定的に狙うために使う。
#[cfg(test)]
pub(crate) fn schedule_clock_jump(after_reads: u64, by: std::time::Duration) -> ClockGuard {
    let g = clock_guard();
    CLOCK_JUMP.with(|j| j.set(Some((after_reads, by))));
    g
}

/// 確認点の通過記録（テスト専用）: `(確認点の名前, 通過前の時計読み出し回数, 通過後の回数, 中断したか)`。
#[cfg(test)]
pub(crate) type SiteRecord = (&'static str, u64, u64, bool);

#[cfg(test)]
thread_local! {
    static SITE_LOG: RefCell<Vec<SiteRecord>> = const { RefCell::new(Vec::new()) };
}

/// 確認点の通過記録を取り出して空にする（テスト専用）。
#[cfg(test)]
pub(crate) fn take_site_log() -> Vec<SiteRecord> {
    SITE_LOG.with(|l| std::mem::take(&mut *l.borrow_mut()))
}

#[cfg(test)]
fn record_site(site: &'static str, before: u64, fired: bool) {
    SITE_LOG.with(|l| l.borrow_mut().push((site, before, clock_reads(), fired)));
}

/// [`check_now_reason`] に確認点の名前を付けた版。本番では同一の挙動で、テストでは通過・発火を記録して
/// 「どの確認点で中断したか」を識別できる（確認点を消すと対応するテストが落ちるようにするため）。
pub(crate) fn check_now_reason_at(site: &'static str) -> Result<(), InterruptReason> {
    #[cfg(test)]
    let before = clock_reads();
    let r = check_now_reason_site(Some(site));
    #[cfg(test)]
    record_site(site, before, r.is_err());
    #[cfg(not(test))]
    let _ = site;
    r
}

/// [`check_reason`] に確認点の名前を付けた版（[`check_now_reason_at`] と同じ用途）。
pub(crate) fn check_reason_at(site: &'static str) -> Result<(), InterruptReason> {
    #[cfg(test)]
    let before = clock_reads();
    let r = check_reason_inner(false, Some(site));
    #[cfg(test)]
    record_site(site, before, r.is_err());
    #[cfg(not(test))]
    let _ = site;
    r
}

/// 走査の 1 行ごとの確認。`interruptible` が偽の経路（DML・`COMMIT` の `FOREIGN KEY` の検査）は、文の期限・切断では
/// 止めず、書き込みの占有を持つ Tx の時間の上限だけを見る。
pub(crate) fn check_scan_at(
    interruptible: bool,
    site: &'static str,
) -> Result<(), InterruptReason> {
    if interruptible {
        return check_reason_at(site);
    }
    if SUPPRESSED.with(Cell::get) == 0 && txn_deadline::is_expired(false) {
        crate::index_build::note_timeout();
        return Err(InterruptReason::TransactionTimeout);
    }
    Ok(())
}

type PollFn = Box<dyn FnMut() -> Option<InterruptReason>>;

struct Scope {
    poll: PollFn,
    /// 次に `poll` を呼ぶまでの残り回数。0 のとき（初回を含む）に必ず `poll` を呼ぶ。
    countdown: u32,
    /// 一度中断が確定したら以降の [`check`] も同じ理由で失敗させる（ラッチ）。
    fired: Option<InterruptReason>,
}

thread_local! {
    static STACK: RefCell<Vec<Scope>> = const { RefCell::new(Vec::new()) };
    static SUPPRESSED: Cell<u32> = const { Cell::new(0) };
    /// 実体化ジョブ専用の期限（Issue #3941）。[`suppressed`] の中でも効く。実行者の期限・取り消しとは独立。
    static JOB_DEADLINE: Cell<Option<Instant>> = const { Cell::new(None) };
    /// [`JOB_DEADLINE`] の時計読み出しを間引くカウンタ。
    static JOB_DEADLINE_COUNTDOWN: Cell<u32> = const { Cell::new(0) };
}

/// 実体化ジョブ専用の期限（`deadline` は [`clock_now`] の時計）を `f` の間だけ有効にする。[`suppressed`] 中でも
/// [`check`] 系が [`InterruptReason::StatementTimeout`] を返す（実行者の期限・取り消しは抑止したまま、ジョブが
/// 単一 writer を長く保持し続けないための上限）。入れ子では早い方の期限を残す。
pub(crate) fn with_job_deadline<R>(deadline: Instant, f: impl FnOnce() -> R) -> R {
    struct Restore(Option<Instant>);
    impl Drop for Restore {
        fn drop(&mut self) {
            let _ = JOB_DEADLINE.try_with(|c| c.set(self.0));
        }
    }
    let prev = JOB_DEADLINE.with(Cell::get);
    let eff = prev.map_or(deadline, |p| p.min(deadline));
    JOB_DEADLINE.with(|c| c.set(Some(eff)));
    JOB_DEADLINE_COUNTDOWN.with(|c| c.set(0));
    let _restore = Restore(prev);
    f()
}

/// ジョブ専用の期限を確認する。`force` が偽なら [`CHECK_STRIDE`] 回に 1 回だけ時計を読む。期限が無ければ何もしない。
fn job_deadline_expired(force: bool) -> bool {
    let Some(deadline) = JOB_DEADLINE.with(Cell::get) else {
        return false;
    };
    if !force {
        let left = JOB_DEADLINE_COUNTDOWN.with(Cell::get);
        if left > 0 {
            JOB_DEADLINE_COUNTDOWN.with(|c| c.set(left - 1));
            return false;
        }
        JOB_DEADLINE_COUNTDOWN.with(|c| c.set(CHECK_STRIDE - 1));
    }
    clock_now() >= deadline
}

/// [`InterruptScope::install`] が返す RAII ガード。drop でスコープを外す（入れ子対応）。
#[must_use = "dropping the guard immediately uninstalls the interrupt scope"]
///
/// drop は「drop したスレッド」の thread-local スタックを切り詰めるため、別スレッドへ移すと
/// 作成元のスコープが残り後続の文までキャンセルされる。`PhantomData<Rc<()>>` で `!Send`・`!Sync`
/// にして、スレッド間の移動をコンパイル時に禁止する（下記 `compile_fail` doc test が保証）。
///
/// ```compile_fail
/// fn assert_send<T: Send>() {}
/// assert_send::<engine::interrupt::InterruptGuard>();
/// ```
///
/// ```compile_fail
/// fn assert_sync<T: Sync>() {}
/// assert_sync::<engine::interrupt::InterruptGuard>();
/// ```
pub struct InterruptGuard {
    depth: usize,
    _not_send: PhantomData<Rc<()>>,
}

impl Drop for InterruptGuard {
    fn drop(&mut self) {
        // panic 中の drop でも二重 panic を起こさないよう `try_with`／`try_borrow_mut` を使う。
        let depth = self.depth;
        let _ = STACK.try_with(|s| {
            if let Ok(mut s) = s.try_borrow_mut() {
                s.truncate(depth);
            }
        });
    }
}

/// 中断スコープの導入口。
pub struct InterruptScope;

impl InterruptScope {
    /// 現在のスレッドに `poll` を積み、drop で外すガードを返す。
    ///
    /// `poll` は [`check`] から [`CHECK_STRIDE`] 回に 1 回（導入後の最初の呼び出しでは必ず）
    /// 呼ばれ、`Some(reason)` を返すと文は `57014` で打ち切られる。`poll` の内側から
    /// [`check`] を呼んではならない（再入は無視され何もしない）。
    pub fn install(poll: Box<dyn FnMut() -> Option<InterruptReason>>) -> InterruptGuard {
        let depth = STACK.with(|s| {
            let mut s = s.borrow_mut();
            let depth = s.len();
            s.push(Scope {
                poll,
                countdown: 0,
                fired: None,
            });
            depth
        });
        InterruptGuard {
            depth,
            _not_send: PhantomData,
        }
    }
}

/// 走査ループの確認点。スコープが無ければ何もしない。中断が確定していれば
/// [`crate::sql::allowlist::SqlSurfaceError::QueryCanceled`] を返す。
///
/// 呼び出し元は #1797 の早期中断と同じ行ループ（commit 前の読み取り経路）に限る。
pub(crate) fn check() -> Result<(), crate::sql::allowlist::SqlSurfaceError> {
    check_reason()
        .map_err(|reason| crate::sql::allowlist::SqlSurfaceError::QueryCanceled { reason })
}

/// [`check`] の理由だけを返す版。`SqlSurfaceError` を持たない層（`ArenaError`・
/// `BatchSearchError` など。#1953）が自分のエラー型へ写すための確認点で、判定は [`check`] と
/// 同一（ビット同一の挙動）。
pub(crate) fn check_reason() -> Result<(), InterruptReason> {
    check_reason_inner(false, None)
}

/// [`check_reason`] の本体。`force` が真なら内部の [`CHECK_STRIDE`] 間引きを飛ばして、
/// 抑止 → 期限 → poll スタックの順に即時評価する（Issue #3208。[`RowCheck`] 専用）。
///
/// `site` は確認点の名前（無名なら `None`）。結合テスト用プローブの発火位置の記録にだけ使い、判定には影響しない。
fn check_reason_inner(force: bool, site: Option<&'static str>) -> Result<(), InterruptReason> {
    if SUPPRESSED.with(Cell::get) > 0 {
        return if job_deadline_expired(force) {
            Err(InterruptReason::StatementTimeout)
        } else {
            Ok(())
        };
    }
    // デッドラインは poll スタックと独立に評価する（無効時は時計を読まない）。
    check_deadlines(force, || deadline::poll(force, site).is_some())?;
    let fired = STACK.with(|s| {
        // 再入（`poll` 内からの `check`）は借用失敗として無視する。
        let Ok(mut s) = s.try_borrow_mut() else {
            return None;
        };
        let scope = s.last_mut()?;
        if let Some(r) = scope.fired {
            return Some(r);
        }
        if !force && scope.countdown > 0 {
            scope.countdown -= 1;
            return None;
        }
        scope.countdown = CHECK_STRIDE - 1;
        let reason = (scope.poll)();
        scope.fired = reason;
        reason
    });
    match fired {
        Some(reason) => Err(reason),
        None => Ok(()),
    }
}

/// Tx の上限と文の期限の判定。両方を過ぎていれば Tx の上限を返す。[`check`]・[`check_now`]・[`check_now_reason`] と
/// その派生が使う。中断を抑える区間と、写した期限を自分で見る経路（`COPY` の受信・分割 DML・作り直しの持ち主など）は通らない。
///
/// 2 つの期限は時計を別々に読み、間引きの位置も違う。先に見た Tx の上限がその後に過ぎうるので、文の期限を
/// 過ぎていたら見直す。
#[inline]
fn check_deadlines(
    force: bool,
    statement_expired: impl FnOnce() -> bool,
) -> Result<(), InterruptReason> {
    if txn_deadline::is_expired(force) {
        crate::index_build::note_timeout();
        return Err(InterruptReason::TransactionTimeout);
    }
    if !statement_expired() {
        return Ok(());
    }
    crate::index_build::note_timeout();
    Err(if txn_deadline::is_expired(true) {
        InterruptReason::TransactionTimeout
    } else {
        InterruptReason::StatementTimeout
    })
}

/// 行ループ局所の間引き間隔（Issue #3208）。[`CHECK_STRIDE`] と同じ値にして、中断が効くまでの
/// 最大遅延（最も重い 1 反復 × この行数）を従来の契約から変えない。根拠は
/// `docs/design/aggregate-loop-regression.md`。
pub(crate) const ROW_CHECK_INTERVAL: u32 = CHECK_STRIDE;

/// 行ループ局所の中断確認ティッカー（Issue #3208。#2888 の是正）。
///
/// 役割: 集計の行ループが行ごとに [`check`] を呼ぶと thread-local を毎行触るため、間引きカウンタを
/// ループ側の局所値に持ち、[`ROW_CHECK_INTERVAL`] 行に 1 回だけ即時評価（[`check_due`]）する。
/// 最初の `tick` は必ず評価する（先頭行での確認に依存する既存契約を維持）。抑止・ラッチ・
/// 再入無視の意味は [`check`] と同一で、エラー型・文言も同じ。
pub(crate) struct RowCheck {
    left: u32,
}

impl RowCheck {
    /// 最初の `tick` で必ず評価する状態で作る。
    pub(crate) fn new() -> Self {
        Self { left: 0 }
    }

    /// 1 行分の確認。通常は局所カウンタの減算と分岐だけで thread-local に触らない。
    #[inline(always)]
    pub(crate) fn tick(&mut self) -> Result<(), crate::sql::allowlist::SqlSurfaceError> {
        if self.left > 0 {
            self.left -= 1;
            return Ok(());
        }
        self.left = ROW_CHECK_INTERVAL - 1;
        check_due()
    }

    /// スライス畳み込み用のチャンク境界確認（Issue #3214）。間引きカウンタを介さず即時に評価する。
    /// 呼び出し側が [`ROW_CHECK_INTERVAL`] 件ごとのチャンクの先頭で 1 回呼ぶことで、行ごとの
    /// `tick` と同じ確認間隔（最大遅延）を保ち、非空スライスでは先頭で必ず評価される。
    #[inline]
    pub(crate) fn check_chunk(&mut self) -> Result<(), crate::sql::allowlist::SqlSurfaceError> {
        check_due()
    }
}

/// 成功を返す直前の最終確認（Issue #3555）。間引きを通さず、期限と poll スタック（切断・キャンセル）を
/// 即時に評価する。`CHECK_STRIDE` 間引きの [`check`] は直前の書き込み中に生じた期限切れ・切断を見逃しうるため、
/// 明示・暗黙 Tx 内の `CREATE MATERIALIZED VIEW`（`core/txn_matview_ddl.rs` と、認可済みの文脈で呼ばれる
/// `core/matview_exec.rs` の共有の本体）が、最後のカタログ変更の後・`IF NOT EXISTS` の no-op の成功の直前に
/// 呼ぶ。autocommit の matview 本体は呼ばない（分離した実行境界。#3632 で決定）。抑止区間・再入の扱いは [`check`] と同一。
pub(crate) fn check_now() -> Result<(), crate::sql::allowlist::SqlSurfaceError> {
    check_due()
}

/// [`check_now`] の理由だけを返す版に確認点の名前を付けたもの（Issue #3552。`SqlSurfaceError` を持たない
/// カタログ層の DDL 本体が、`note_ddl`・世代 bump より前の最終確認に使う）。判定は [`check_now`] と同一
/// （期限と切断の両方を間引きなしで評価）。テストでは [`check_reason_at`] と同じく通過・発火を記録する。
pub(crate) fn check_now_at(site: &'static str) -> Result<(), InterruptReason> {
    #[cfg(test)]
    let before = clock_reads();
    let r = match check_due_at(Some(site)) {
        Err(crate::sql::allowlist::SqlSurfaceError::QueryCanceled { reason }) => Err(reason),
        _ => Ok(()),
    };
    #[cfg(test)]
    record_site(site, before, r.is_err());
    #[cfg(not(test))]
    let _ = site;
    r
}

/// [`RowCheck::tick`] の評価点。間引きを通さず即時に判定する。
#[cold]
#[inline(never)]
fn check_due() -> Result<(), crate::sql::allowlist::SqlSurfaceError> {
    check_due_at(None)
}

/// [`check_due`] に確認点の名前を渡す版（判定は同一）。
#[cold]
#[inline(never)]
fn check_due_at(site: Option<&'static str>) -> Result<(), crate::sql::allowlist::SqlSurfaceError> {
    check_reason_inner(true, site)
        .map_err(|reason| crate::sql::allowlist::SqlSurfaceError::QueryCanceled { reason })
}

/// 粗い境界（点更新の入口・GPU の group／tile／chunk 境界など、通過回数が [`CHECK_STRIDE`] に
/// 届かない確認点）用の即時確認（#1953。SQL-71 のポインタ）。stride 間引きをせず毎回時計を
/// 読む。`suppressed` 区間では no-op、デッドライン無効時は時計を読まない。
pub(crate) fn check_now_reason() -> Result<(), InterruptReason> {
    check_now_reason_site(None)
}

/// [`check_now_reason`] の本体。`site` は確認点の名前（無名なら `None`）。結合テスト用プローブ
/// （[`install_fire_after_checks_counting_immediate`]）が有効なときだけ、時計を読まずに通過回数で判定する
/// （`poll` の `fire_after` 腕と同じ。Issue #3611）。それ以外は従来どおり時計で即時判定する。
fn check_now_reason_site(site: Option<&'static str>) -> Result<(), InterruptReason> {
    if SUPPRESSED.with(Cell::get) > 0 {
        return if job_deadline_expired(true) {
            Err(InterruptReason::StatementTimeout)
        } else {
            Ok(())
        };
    }
    check_deadlines(true, || {
        if deadline::probe_counts_immediate() {
            deadline::poll(true, site).is_some()
        } else {
            current_deadline().check().is_err()
        }
    })
}

/// 中断しない区間で `f` を実行する。分割実行 DML（PARTITIONED）のように、チャンク commit 後に
/// `57014` を返すと SQL-32／SQL-71 (4) の契約（commit 済みなら `VD001`）とずれる経路を包む。
pub(crate) fn suppressed<R>(f: impl FnOnce() -> R) -> R {
    struct Restore;
    impl Drop for Restore {
        fn drop(&mut self) {
            let _ = SUPPRESSED.try_with(|c| c.set(c.get().saturating_sub(1)));
        }
    }
    SUPPRESSED.with(|c| c.set(c.get().saturating_add(1)));
    let _restore = Restore;
    f()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::rc::Rc;

    fn counting_poll(
        calls: Rc<Cell<u32>>,
        fire_on: u32,
    ) -> Box<dyn FnMut() -> Option<InterruptReason>> {
        Box::new(move || {
            calls.set(calls.get() + 1);
            (calls.get() >= fire_on).then_some(InterruptReason::ClientGone)
        })
    }

    /// #1953: stride 間引きの `check_reason` は少数回の通過では期限後も気付かないが、
    /// `check_now_reason` は毎回時計を読んで即座に失敗する（GPU の tile／chunk 境界・点更新の入口用）。
    #[test]
    fn check_now_reason_detects_expiry_without_stride() {
        let _g = DeadlineScope::install(StatementDeadline::after(
            Instant::now(),
            std::time::Duration::from_millis(30),
        ));
        assert!(check_reason().is_ok());
        std::thread::sleep(std::time::Duration::from_millis(60));
        // stride 内の 2 回目は時計を読まないため通ってしまう（これが GPU 境界で不十分だった理由）。
        assert!(check_reason().is_ok());
        assert_eq!(check_now_reason(), Err(InterruptReason::StatementTimeout));
        // suppressed 区間では no-op。
        assert!(suppressed(check_now_reason).is_ok());
    }

    /// #3208: `RowCheck` は最初の tick で poll を 1 回呼び、以後は `ROW_CHECK_INTERVAL` 行ごとに 1 回。
    #[test]
    fn row_check_polls_first_then_once_per_interval() {
        let calls = Rc::new(Cell::new(0));
        let _g = InterruptScope::install(counting_poll(Rc::clone(&calls), u32::MAX));
        let mut rc = RowCheck::new();
        assert!(rc.tick().is_ok());
        assert_eq!(calls.get(), 1);
        for _ in 0..(ROW_CHECK_INTERVAL - 1) {
            assert!(rc.tick().is_ok());
        }
        assert_eq!(calls.get(), 1);
        assert!(rc.tick().is_ok());
        assert_eq!(calls.get(), 2);
        for k in 3..=4u32 {
            for _ in 0..ROW_CHECK_INTERVAL {
                assert!(rc.tick().is_ok());
            }
            assert_eq!(calls.get(), k);
        }
    }

    /// #3208: 発火後はラッチされ、`tick` も `check` も同じ理由で失敗し続ける。
    #[test]
    fn row_check_latches_and_shares_state_with_check() {
        let calls = Rc::new(Cell::new(0));
        let _g = InterruptScope::install(counting_poll(Rc::clone(&calls), 1));
        let mut rc = RowCheck::new();
        assert!(rc.tick().is_err());
        assert!(check().is_err());
        assert_eq!(calls.get(), 1);
    }

    /// #3208: `suppressed` 区間では発火済みでも期限切れでも `tick` は通る。スコープ無しは no-op。
    #[test]
    fn row_check_respects_suppressed_and_no_scope() {
        let mut rc = RowCheck::new();
        for _ in 0..(ROW_CHECK_INTERVAL * 2) {
            assert!(rc.tick().is_ok());
        }
        let calls = Rc::new(Cell::new(0));
        let _g = InterruptScope::install(counting_poll(Rc::clone(&calls), 1));
        let mut rc = RowCheck::new();
        assert!(suppressed(|| rc.tick()).is_ok());
        assert_eq!(calls.get(), 0);
    }

    /// #3611: 結合テスト用プローブは即時確認点（`check_now_reason`・`check_now_reason_at`）も通過回数に数え、
    /// `n` 回の通過の後の `n + 1` 回目で発火する。時計は読まず、発火後はラッチされる。
    #[test]
    fn counting_immediate_probe_counts_immediate_sites_without_reading_the_clock() {
        let reads = clock_reads();
        let _g = install_fire_after_checks_counting_immediate(2);
        assert_eq!(probe_fired_site(), None);
        assert!(check_now_reason_at("a").is_ok());
        assert!(check_now_reason().is_ok());
        assert_eq!(checks_seen(), 2);
        assert_eq!(
            check_now_reason_at("c"),
            Err(InterruptReason::StatementTimeout)
        );
        assert_eq!(probe_fired_site(), Some("c"));
        // ラッチ後の名前付き確認点は記録を上書きしない。
        assert_eq!(
            check_now_reason_at("d"),
            Err(InterruptReason::StatementTimeout)
        );
        assert_eq!(check_reason_at("e"), Err(InterruptReason::StatementTimeout));
        assert_eq!(probe_fired_site(), Some("c"));
        assert_eq!(clock_reads(), reads, "the probe never reads the clock");
    }

    /// #3611: 名前の無い確認点で発火に遷移したら固定の印を返す。間引き付き・間引きなしの名前付き確認点も数える。
    #[test]
    fn counting_immediate_probe_marks_unnamed_and_counts_throttled_sites() {
        {
            let _g = install_fire_after_checks_counting_immediate(1);
            assert!(check_reason_at("name_candidates").is_ok());
            assert!(matches!(check(), Err(e) if e.wire_code() == "57014"));
            assert_eq!(probe_fired_site(), Some("(unnamed)"));
        }
        assert_eq!(
            probe_fired_site(),
            None,
            "drop restores the previous record"
        );
        let _g = install_fire_after_checks_counting_immediate(1);
        assert!(check_now_at("x").is_ok());
        assert!(check_reason_at("y").is_err());
        assert_eq!(probe_fired_site(), Some("y"));
    }

    /// #3611: 入れ子の `DeadlineScope::install` と drop を通っても、プローブの設定・計数・発火位置は保たれる
    /// （Tx 内 DDL が内側に期限を張る経路の再現）。
    #[test]
    fn counting_immediate_probe_survives_nested_scopes() {
        let _g = install_fire_after_checks_counting_immediate(1);
        {
            let _inner = DeadlineScope::install(StatementDeadline::after(
                Instant::now(),
                std::time::Duration::from_secs(3600),
            ));
            assert!(check_now_reason_at("a").is_ok());
            assert_eq!(
                check_now_reason_at("b"),
                Err(InterruptReason::StatementTimeout)
            );
        }
        assert_eq!(probe_fired_site(), Some("b"));
    }

    /// #3611: `suppressed` 区間では計数も発火もしない（`check_reason` と同じ）。
    #[test]
    fn counting_immediate_probe_is_silent_while_suppressed() {
        let _g = install_fire_after_checks_counting_immediate(0);
        assert!(suppressed(|| check_now_reason_at("a").is_ok()));
        assert!(suppressed(|| check_reason_at("b").is_ok()));
        assert_eq!(checks_seen(), 0);
        assert_eq!(probe_fired_site(), None);
        assert!(check_now_reason_at("c").is_err());
        assert_eq!(probe_fired_site(), Some("c"));
    }

    /// #3611 の回帰ピン: 既存の `install_fire_after_checks` は即時確認点を数えず（従来どおり時計で判定する）、
    /// 発火位置も記録しない。プローブが無効なら時計の読み出しも従来どおり。
    #[test]
    fn plain_probe_and_no_probe_keep_the_previous_immediate_behavior() {
        {
            let reads = clock_reads();
            assert!(check_now_reason_at("a").is_ok());
            assert_eq!(clock_reads(), reads, "no deadline: the clock is not read");
            assert_eq!(probe_fired_site(), None);
        }
        let _g = install_fire_after_checks(5);
        let reads = clock_reads();
        // 期限は「今」に置かれるため、即時確認点は通過回数に関係なく時計で発火する。
        assert!(check_now_reason_at("a").is_err());
        assert_eq!(clock_reads(), reads + 1);
        assert_eq!(checks_seen(), 0, "immediate sites are not counted");
        assert_eq!(probe_fired_site(), None);
    }

    #[test]
    fn no_scope_is_noop() {
        for _ in 0..(CHECK_STRIDE * 3) {
            assert!(check().is_ok());
        }
    }

    #[test]
    fn first_check_polls_immediately() {
        let calls = Rc::new(Cell::new(0));
        let _g = InterruptScope::install(counting_poll(Rc::clone(&calls), 1));
        assert!(check().is_err());
        assert_eq!(calls.get(), 1);
    }

    #[test]
    fn polls_once_per_stride_and_latches() {
        let calls = Rc::new(Cell::new(0));
        let _g = InterruptScope::install(counting_poll(Rc::clone(&calls), 3));
        for _ in 0..(CHECK_STRIDE * 2) {
            assert!(check().is_ok());
        }
        assert_eq!(calls.get(), 2);
        assert!(check().is_err());
        assert_eq!(calls.get(), 3);
        // ラッチ: 以降は poll を呼ばずに失敗し続ける。
        assert!(check().is_err());
        assert_eq!(calls.get(), 3);
    }

    #[test]
    fn guard_drop_uninstalls_and_nesting_restores_outer() {
        let outer = Rc::new(Cell::new(0));
        let inner = Rc::new(Cell::new(0));
        let g1 = InterruptScope::install(counting_poll(Rc::clone(&outer), u32::MAX));
        {
            let _g2 = InterruptScope::install(counting_poll(Rc::clone(&inner), 1));
            assert!(check().is_err());
        }
        // 内側が外れたら外側のスコープが有効（外側の初回 poll は未消費）。
        assert!(check().is_ok());
        assert_eq!(outer.get(), 1);
        drop(g1);
        assert!(check().is_ok());
        assert_eq!(outer.get(), 1);
    }

    #[test]
    fn suppressed_skips_checks_and_restores() {
        let calls = Rc::new(Cell::new(0));
        let _g = InterruptScope::install(counting_poll(Rc::clone(&calls), 1));
        let r = suppressed(|| check().is_ok());
        assert!(r);
        assert_eq!(calls.get(), 0);
        assert!(check().is_err());
    }

    #[test]
    fn query_canceled_maps_to_57014() {
        let _g = InterruptScope::install(Box::new(|| Some(InterruptReason::ClientGone)));
        let err = check().unwrap_err();
        assert_eq!(err.wire_code(), "57014");
    }
}
