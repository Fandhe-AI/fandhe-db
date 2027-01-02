//! 文の中で作る補助索引（`key_index`・GIN）を、作ると書き込みが上限に当たるときは作らない判断（Issue #4669）。
//! どちらも無くても全行走査で同じ結果になる。設計記録: `docs/design/key-gin-index-rebuild.md`。
//!
//! - 大きさ: 変更ログが有効なときだけ、書く前に数えて 1 commit の残りに収まるかを確かめる
//! - 大きさの覚え: 上限の 4 分の 1 以上の索引を作った Tx が大きさの上限で拒否されたら、その大きさが
//!   半分以下になるまで作らない。大きい索引の無い拒否は、同じ索引で 2 回続いたら覚える
//! - 覚えの外し方: 覚えで外した Tx がなお拒否されたら外す。小さい索引は、外した Tx の確定が続いても試し直す
//! - 時間の覚え: 時間の上限で確定できなければ、作り直しだけにかかった時間を覚える。次は、残り時間が
//!   その 2 倍に足りない文だけが作らない。作れたら消す
//! - GIN: 作らなかった索引は、commit の後に分けて作る（`gin_index::split`）
//! - 固定: 一度作らないと決めた索引は、その Tx の間は作らない（`ROLLBACK TO` でも戻さない）

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::ThreadId;
use std::time::{Duration, Instant};

/// 覚えの上限。超えたら古いものから捨てる（テナントの中、次に全体）。
const REMEMBERED_PER_TENANT: usize = 64;
const REMEMBERED_MAX: usize = 4096;
/// 大きい索引の無い拒否がこの回数続いたら、小さい索引も覚える（1 回は無関係な拒否でありうる）。
const SMALL_REFUSALS: u8 = 2;
/// 小さい索引の覚えで外した Tx が、この回数確定したら 1 回だけ作ってみる（間隔は試すたびに 2 倍）。
const RETRY_AFTER_COMMITS: u32 = 16;
/// 残り時間が覚えた時間のこの倍に足りない文は作らない。
const TIME_MARGIN: u32 = 2;
/// 作り終えた後の時間切れで覚える時間は、かかった時間のこの倍まで（無関係な遅い文で伸び続けないように）。
const AFTER_BUILD_CAP: u32 = 4;

thread_local! {
    static TIMEOUTS: Cell<u64> = const { Cell::new(0) };
    static SIZE_REFUSALS: Cell<u64> = const { Cell::new(0) };
    static DEFERRED_TENANT: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// 時間の上限（文の期限・Tx の上限）で打ち切ったことを、確認点が知らせる。
pub(crate) fn note_timeout() {
    let _ = TIMEOUTS.try_with(|c| c.set(c.get().wrapping_add(1)));
}

fn timeouts() -> u64 {
    TIMEOUTS.try_with(Cell::get).unwrap_or(0)
}

/// commit が大きさの上限で拒否されたことを、変更ログが知らせる。
pub(crate) fn note_size_refusal() {
    let _ = SIZE_REFUSALS.try_with(|c| c.set(c.get().wrapping_add(1)));
}

/// これまでの大きさの拒否の回数。prepare の前後で比べる。
pub(crate) fn size_refusals() -> u64 {
    SIZE_REFUSALS.try_with(Cell::get).unwrap_or(0)
}

/// このスレッドの commit が GIN の分割を登録したテナントを取り出す。
pub(crate) fn take_deferred_tenant() -> Option<String> {
    DEFERRED_TENANT
        .try_with(|c| c.borrow_mut().take())
        .ok()
        .flatten()
}

/// この文が時間の上限まであと使える時間。上限が無ければ `None`。
fn time_left() -> Option<Duration> {
    let now = crate::interrupt::clock_now();
    let statement = crate::interrupt::current_deadline().remaining_at(now);
    let txn = crate::interrupt::txn_deadline::remaining_at(now);
    match (statement, txn) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

#[cfg(test)]
thread_local! {
    static BUILD_COST: Cell<Duration> = const { Cell::new(Duration::ZERO) };
}

/// 作り直しの始まりで、このスレッドの時計を `cost` 進める。呼び出し側は
/// `crate::interrupt::advance_clock` のガードを持っておき、終わりに時計を戻す。
#[cfg(test)]
pub(crate) fn set_build_cost_for_test(cost: Duration) {
    BUILD_COST.with(|c| c.set(cost));
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum IndexKind {
    Key,
    Gin,
    /// 作りかけの GIN を保つ書き込み（大きさの覚えだけを使う）。
    GinPartial,
}

/// 索引 1 本の 1 テナント分。
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct IndexId {
    pub(crate) kind: IndexKind,
    pub(crate) table: String,
    pub(crate) name: String,
    pub(crate) tenant: String,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[derive(Debug, Clone, Copy, Default)]
struct Memory {
    /// 時間切れになった作り直しにかかった時間（少なくともこれだけかかる）。
    cost: Option<Duration>,
    /// 大きさで拒否されたときに数えたキーの数。
    keys: Option<usize>,
    /// 大きい索引の無い Tx が続けて大きさで拒否された回数。
    small_refusals: u8,
    /// `keys` が大きい索引のものか。
    large: bool,
    /// 覚えで外した Tx が続けて大きさで拒否された回数（`skip_refusals`）と、覚えを外した回数（`dropped`。次は
    /// 2 の `dropped` 乗回の拒否で外す）。
    skip_refusals: u32,
    dropped: u32,
    /// 覚えで外した Tx が、小さい索引の余裕を残して続けて確定した回数と、試し直した回数。
    skip_commits: u32,
    retried: u32,
    /// 分割の 1 回分が失敗した後に、登録を見送る残りの回数と、直前の長さ。
    blocked: u32,
    block_len: u32,
    /// 書き手が作りかけを無効へ戻した回数。完成するまで残す（進んでも解かない）。
    restarts: u32,
    order: u64,
}

#[derive(Default)]
struct Entries {
    map: BTreeMap<IndexId, Memory>,
    next_order: u64,
}

impl Entries {
    fn evict_oldest(&mut self, tenant: Option<&str>) {
        let oldest = self
            .map
            .iter()
            .filter(|(id, _)| tenant.is_none_or(|t| id.tenant == t))
            .min_by_key(|(_, m)| m.order)
            .map(|(id, _)| id.clone());
        if let Some(id) = oldest {
            self.map.remove(&id);
        }
    }

    fn entry(&mut self, id: &IndexId) -> &mut Memory {
        if !self.map.contains_key(id) {
            let of_tenant = self.map.keys().filter(|e| e.tenant == id.tenant).count();
            if of_tenant >= REMEMBERED_PER_TENANT {
                self.evict_oldest(Some(&id.tenant));
            } else if self.map.len() >= REMEMBERED_MAX {
                self.evict_oldest(None);
            }
        }
        self.next_order = self.next_order.saturating_add(1);
        let memory = self.map.entry(id.clone()).or_default();
        memory.order = self.next_order;
        memory
    }
}

impl Memory {
    /// 大きさの覚えを外して次は作る。小さい索引は、次の 1 回の拒否でまた覚える。
    fn deactivate(&mut self) {
        self.keys = None;
        self.small_refusals = if self.large { 0 } else { SMALL_REFUSALS - 1 };
        self.skip_refusals = 0;
        self.skip_commits = 0;
    }
}

/// 分けて作る GIN の登録の受け渡しの上限。
const MAX_DEFERRED: usize = 4096;
/// 1 回分が失敗した後と、作りかけを無効へ戻した後に見送る登録の回数（起きるたびに 2 倍）。
const BLOCKED_WRITES: u32 = 8;
/// 無効へ戻した後の見送りを 2 倍にする回数の上限（見送りは最大 1024 回）。
const MAX_RESTART_DOUBLINGS: u32 = 7;

/// 分けて作る GIN 索引の 1 テナント分。
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct DeferredGin {
    pub(crate) tenant: String,
    pub(crate) table: String,
    pub(crate) index: String,
}

impl DeferredGin {
    pub(crate) fn id(&self) -> IndexId {
        IndexId {
            kind: IndexKind::Gin,
            table: self.table.clone(),
            name: self.index.clone(),
            tenant: self.tenant.clone(),
        }
    }
}

/// `Storage` ごとの覚え（プロセスの中だけ）と、commit した分割の登録の受け渡し。
#[derive(Default)]
pub(crate) struct Remembered(Mutex<Entries>, Mutex<BTreeSet<DeferredGin>>);

impl Remembered {
    fn get(&self, id: &IndexId) -> Memory {
        lock(&self.0).map.get(id).copied().unwrap_or_default()
    }

    /// 作る途中の時間切れを覚える。続けて起きるたびに 2 倍にして、やり直しが有限回で止まるようにする。
    fn note_timed_out(&self, id: &IndexId, spent: Duration) {
        let mut entries = lock(&self.0);
        let memory = entries.entry(id);
        let doubled = memory.cost.map(|c| c.saturating_mul(TIME_MARGIN));
        memory.cost = Some(doubled.map_or(spent, |d| d.max(spent)));
    }

    /// 作り終えた後の時間切れを覚える。索引が原因とは限らないので、[`AFTER_BUILD_CAP`] 倍で頭打ちにする。
    fn note_timed_out_after(&self, id: &IndexId, spent: Duration) {
        let mut entries = lock(&self.0);
        let memory = entries.entry(id);
        let old = memory.cost.unwrap_or_default();
        let grown = old
            .saturating_mul(TIME_MARGIN)
            .min(spent.saturating_mul(AFTER_BUILD_CAP));
        memory.cost = Some(old.max(grown).max(spent));
    }

    fn note_refused(&self, id: &IndexId, keys: usize) {
        let mut entries = lock(&self.0);
        let memory = entries.entry(id);
        memory.keys = Some(keys);
        memory.large = true;
        memory.skip_refusals = 0;
    }

    fn note_small_refused(&self, id: &IndexId, keys: usize) {
        let mut entries = lock(&self.0);
        let memory = entries.entry(id);
        memory.small_refusals = memory.small_refusals.saturating_add(1);
        memory.skip_refusals = 0;
        if memory.small_refusals >= SMALL_REFUSALS {
            memory.keys = Some(keys);
            memory.large = false;
        }
    }

    /// 覚えで外した Tx もなお大きさで拒否された: 索引は原因でないので覚えを外す。外すまでの回数は、外すたびに
    /// 2 倍にする（作り直しと拒否を行き来し続けない）。
    fn note_skip_refused(&self, id: &IndexId) {
        let mut entries = lock(&self.0);
        let Some(memory) = entries.map.get_mut(id) else {
            return;
        };
        if memory.keys.is_none() {
            return;
        }
        memory.skip_refusals = memory.skip_refusals.saturating_add(1);
        if memory.skip_refusals >= 1u32.checked_shl(memory.dropped).unwrap_or(u32::MAX) {
            memory.dropped = memory.dropped.saturating_add(1);
            memory.deactivate();
        }
    }

    /// 覚えで外した Tx が確定した。小さい索引は、[`RETRY_AFTER_COMMITS`] 回ごと（間隔は 2 倍ずつ）に試し直す。
    /// 大きい索引は試し直さない（表が育つ間は収まらず、利用者の書き込みを失敗させるだけになる）。
    /// - `crowded`: この Tx が小さい索引 1 本分の余裕を残さなかった。試し直すとこの大きさの書き込みを失敗させる
    ///   ので、数え直す
    fn note_skip_committed(&self, id: &IndexId, crowded: bool) {
        let mut entries = lock(&self.0);
        let Some(memory) = entries.map.get_mut(id) else {
            return;
        };
        memory.skip_refusals = 0;
        if memory.large || memory.keys.is_none() {
            return;
        }
        if crowded {
            memory.skip_commits = 0;
            return;
        }
        memory.skip_commits = memory.skip_commits.saturating_add(1);
        let interval = RETRY_AFTER_COMMITS
            .saturating_mul(1u32.checked_shl(memory.retried).unwrap_or(u32::MAX));
        if memory.skip_commits >= interval {
            memory.retried = memory.retried.saturating_add(1);
            memory.deactivate();
        }
    }

    pub(crate) fn forget(&self, id: &IndexId) {
        lock(&self.0).map.remove(id);
    }

    /// 分割の 1 回分が失敗した。しばらく登録しない（空回りしない）。
    pub(crate) fn block(&self, id: &IndexId) {
        let mut entries = lock(&self.0);
        let memory = entries.entry(id);
        memory.block_len = memory.block_len.saturating_mul(2).max(BLOCKED_WRITES);
        memory.blocked = memory.block_len;
    }

    /// 1 回分が進んだので、見送りを解く。
    pub(crate) fn unblock(&self, id: &IndexId) {
        if let Some(memory) = lock(&self.0).map.get_mut(id) {
            memory.blocked = 0;
            memory.block_len = 0;
        }
    }

    /// 書き手が作りかけを無効へ戻した。作っては戻すを書き込みのたびに繰り返さないよう、しばらく登録しない。
    fn note_restarted(&self, id: &IndexId) {
        let mut entries = lock(&self.0);
        let memory = entries.entry(id);
        let doublings = memory.restarts.min(MAX_RESTART_DOUBLINGS);
        memory.restarts = memory.restarts.saturating_add(1);
        memory.blocked = BLOCKED_WRITES << doublings;
    }

    /// 分割の登録を見送っている間か。
    pub(crate) fn is_blocked(&self, id: &IndexId) -> bool {
        self.get(id).blocked > 0
    }

    fn consume_block(&self, id: &IndexId) -> bool {
        match lock(&self.0).map.get_mut(id) {
            Some(memory) if memory.blocked > 0 => {
                memory.blocked -= 1;
                true
            }
            _ => false,
        }
    }

    pub(crate) fn take_deferred(&self) -> BTreeSet<DeferredGin> {
        std::mem::take(&mut *lock(&self.1))
    }

    fn forget_table(&self, table: &str) {
        lock(&self.0).map.retain(|id, _| id.table != table);
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct Built {
    keys: usize,
    /// 拒否の主な原因になりうる大きさか。
    large: bool,
    /// 書いた値のバイト数。
    values: usize,
    spent: Duration,
}

#[derive(Default)]
struct State {
    remembered: Arc<Remembered>,
    skipped: BTreeSet<IndexId>,
    /// commit の後に分けて作る GIN 索引。
    deferred: BTreeSet<DeferredGin>,
    /// この Tx の書き込みが作りかけを無効へ戻した索引（戻した順。`ROLLBACK TO` は後の分を捨てる）。
    restarted: Vec<DeferredGin>,
    /// commit の直前に、小さい索引 1 本分の余裕が残っていなかった。
    crowded: bool,
    /// そのうち、大きさの覚えのせいで作らなかった索引。
    skipped_by_memory: BTreeSet<IndexId>,
    /// この Tx が最後まで作った索引。
    built: BTreeMap<IndexId, Built>,
    /// 最初に作ったスレッドと、その時点の時間切れの回数。
    timeouts_at_first_build: Option<(ThreadId, u64)>,
    /// Tx の時間の上限を、確認点を通らずに（文の境目で）超えた。
    expired: bool,
    committed: bool,
}

/// 1 つの書き込みトランザクションの分。`commit_log` の frame が持つ。
#[derive(Default)]
pub(crate) struct TxnBuilds(Mutex<State>);

impl TxnBuilds {
    pub(crate) fn attach(&self, remembered: Arc<Remembered>) {
        lock(&self.0).remembered = remembered;
    }

    /// `SAVEPOINT` が控える水位と、`ROLLBACK TO` の巻き戻し（取り消した書き込みは作りかけを戻していない）。
    pub(crate) fn restart_mark(&self) -> usize {
        lock(&self.0).restarted.len()
    }

    pub(crate) fn rollback_restarts_to(&self, mark: usize) {
        lock(&self.0).restarted.truncate(mark);
    }

    /// commit の直前（記録を作る前）に、残りの量を控える。
    pub(crate) fn note_room(&self, roomy: bool) {
        lock(&self.0).crowded = !roomy;
    }

    pub(crate) fn committed(&self) {
        let mut st = lock(&self.0);
        st.committed = true;
        for id in st.built.keys() {
            st.remembered.forget(id);
        }
        for id in &st.skipped_by_memory {
            st.remembered.note_skip_committed(id, st.crowded);
        }
        for restarted in st.restarted.iter().collect::<BTreeSet<_>>() {
            st.remembered.note_restarted(&restarted.id());
        }
        for deferred in &st.deferred {
            if st.remembered.consume_block(&deferred.id()) {
                continue;
            }
            let mut queue = lock(&st.remembered.1);
            if queue.len() < MAX_DEFERRED {
                queue.insert(deferred.clone());
            }
            let _ = DEFERRED_TENANT.try_with(|c| *c.borrow_mut() = Some(deferred.tenant.clone()));
        }
    }

    /// commit が大きさの上限で拒否された: 覚えで外した索引は覚えを外す方へ数える。この Tx で作った大きい索引を覚える。大きい索引が無ければ、
    /// 作った索引ごとに回数を数える（確定できた索引は [`Self::committed`] が回数ごと消す）。
    pub(crate) fn remember_built(&self) {
        let st = lock(&self.0);
        for id in &st.skipped_by_memory {
            st.remembered.note_skip_refused(id);
        }
        let any_large = st.built.values().any(|b| b.large);
        for (id, built) in &st.built {
            if built.large {
                st.remembered.note_refused(id, built.keys);
            } else if !any_large {
                st.remembered.note_small_refused(id, built.keys);
            }
        }
    }
}

/// 作り終えた後の時間切れ。別のスレッドで破棄された場合は、回数を比べられないので覚えない。
impl Drop for TxnBuilds {
    fn drop(&mut self) {
        let st = self
            .0
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let timed_out = st.expired
            || st.timeouts_at_first_build.is_some_and(|(thread, count)| {
                thread == std::thread::current().id() && count != timeouts()
            });
        if timed_out && !st.committed {
            for (id, built) in &st.built {
                st.remembered.note_timed_out_after(id, built.spent);
            }
        }
    }
}

fn with<T>(write_txn: &redb::WriteTransaction, f: impl FnOnce(&mut State) -> T) -> Option<T> {
    crate::storage::commit_log::with_index_builds(write_txn, |b| f(&mut lock(&b.0)))
}

/// この文で作らないと決まっているか（固定か、残り時間が覚えた時間に足りない）。決めたら固定する。
/// 記録の対象外（一時表）は偽。
pub(crate) fn is_skipped(write_txn: &redb::WriteTransaction, id: &IndexId) -> bool {
    with(write_txn, |st| {
        if st.skipped.contains(id) {
            return true;
        }
        let Some(cost) = st.remembered.get(id).cost else {
            return false;
        };
        let short = time_left().is_some_and(|left| left < cost.saturating_mul(TIME_MARGIN));
        if short {
            st.skipped.insert(id.clone());
        }
        short
    })
    .unwrap_or(false)
}

pub(crate) fn skip(write_txn: &redb::WriteTransaction, id: IndexId) {
    with(write_txn, |st| {
        st.skipped.insert(id);
    });
}

/// `id` を作る前の、1 commit の残り（変更ログが無効なら `None`）。この Tx が先に作った索引の値の分も引く
/// （`ROLLBACK TO` で取り消した分も引いたままにする）。
pub(crate) fn headroom(
    write_txn: &redb::WriteTransaction,
    id: &IndexId,
) -> Option<crate::storage::change_log::Headroom> {
    let room = crate::storage::change_log::capture_headroom(write_txn)?;
    let values = with(write_txn, |st| {
        st.built
            .iter()
            .filter(|(other, _)| *other != id)
            .fold(0usize, |sum, (_, b)| sum.saturating_add(b.values))
    });
    Some(room.without_payload(values.unwrap_or(0)))
}

/// GIN 索引を、この write txn の commit の後に分けて作る。取り消した Tx の分は捨てる。
pub(crate) fn defer_gin(
    write_txn: &redb::WriteTransaction,
    tenant: &str,
    table: &str,
    index: &str,
) {
    with(write_txn, |st| {
        st.deferred.insert(DeferredGin {
            tenant: tenant.to_string(),
            table: table.to_string(),
            index: index.to_string(),
        })
    });
}

/// 作りかけの GIN を無効へ戻したことを控える（commit したら、しばらく分割を進めない）。
pub(crate) fn restarted_gin(
    write_txn: &redb::WriteTransaction,
    tenant: &str,
    table: &str,
    index: &str,
) {
    with(write_txn, |st| {
        st.restarted.push(DeferredGin {
            tenant: tenant.to_string(),
            table: table.to_string(),
            index: index.to_string(),
        })
    });
}

/// 作りかけの GIN を保つ大きい書き込みを控える（拒否されたら、次は保たずに無効へ戻す）。
pub(crate) fn maintained(
    write_txn: &redb::WriteTransaction,
    id: IndexId,
    keys: usize,
    values: usize,
) {
    with(write_txn, |st| {
        let built = Built {
            keys,
            large: true,
            values,
            spent: Duration::ZERO,
        };
        st.built.insert(id, built);
    });
}

/// 数えた `keys` キーの索引が、以前に拒否された大きさから十分に減っていないか。
pub(crate) fn was_refused_at(
    write_txn: &redb::WriteTransaction,
    id: &IndexId,
    keys: usize,
) -> bool {
    with(write_txn, |st| {
        let refused = st
            .remembered
            .get(id)
            .keys
            .is_some_and(|refused| keys.saturating_mul(2) > refused);
        if refused {
            st.skipped_by_memory.insert(id.clone());
        }
        refused
    })
    .unwrap_or(false)
}

/// Tx の時間の上限を文の境目で超えた。writer を破棄する前に呼ぶ（Tx の終わりに覚える）。
pub(crate) fn note_txn_expired(write_txn: &redb::WriteTransaction) {
    with(write_txn, |st| st.expired = true);
}

/// 表を作り直したときに覚えを引き継がないよう、`table` の分を消す。
pub(crate) fn forget_table(write_txn: &redb::WriteTransaction, table: &str) {
    with(write_txn, |st| st.remembered.forget_table(table));
}

/// 数える段・消す段の中断を確かめる間隔。
const CHUNK: usize = 1024;

/// `done` 件を読み終えて次へ進むとき、かたまりの境目なら文の期限・取り消しを確かめる。小さい表では確認点を
/// 増やさない（変更ログの有無で確認点の数が変わらないようにする）。
pub(crate) fn check_between_chunks(
    done: usize,
    site: &'static str,
) -> Result<(), crate::interrupt::InterruptReason> {
    if done > 0 && done.is_multiple_of(CHUNK) {
        crate::interrupt::check_now_at(site)
    } else {
        Ok(())
    }
}

/// 索引を作り始める（数える段を含む）。返すガードが落ちるまでを、作る時間に数える。
#[must_use]
pub(crate) fn building(write_txn: &redb::WriteTransaction, id: IndexId) -> Building<'_> {
    let timeouts_at_start = timeouts();
    let started = crate::interrupt::clock_now();
    #[cfg(test)]
    {
        let cost = BUILD_COST.with(Cell::get);
        if !cost.is_zero() {
            std::mem::forget(crate::interrupt::advance_clock(cost));
        }
    }
    Building {
        write_txn,
        id,
        timeouts_at_start,
        started,
        keys: None,
        finished: false,
    }
}

pub(crate) struct Building<'a> {
    write_txn: &'a redb::WriteTransaction,
    id: IndexId,
    timeouts_at_start: u64,
    started: Instant,
    /// 書き始めたら、数えたキーの数（数えていなければ 0）と、大きいかどうか。
    keys: Option<(usize, bool, usize)>,
    finished: bool,
}

impl Building<'_> {
    /// 数え終えて、書き始める。
    pub(crate) fn write(&mut self, keys: usize, large: bool, values: usize) {
        self.keys = Some((keys, large, values));
    }

    /// 最後まで作れた。呼ばずに落ちた分（途中の失敗）は、作った扱いにしない。
    pub(crate) fn finish(&mut self) {
        self.finished = true;
    }
}

/// 作っている途中（数える段を含む）で時間の上限に当たったら、その場で覚える。
impl Drop for Building<'_> {
    fn drop(&mut self) {
        let spent = crate::interrupt::clock_now().saturating_duration_since(self.started);
        let interrupted = self.timeouts_at_start != timeouts();
        with(self.write_txn, |st| {
            if interrupted {
                st.remembered.note_timed_out(&self.id, spent);
            } else if let (true, Some((keys, large, values))) = (self.finished, self.keys) {
                st.timeouts_at_first_build
                    .get_or_insert((std::thread::current().id(), self.timeouts_at_start));
                let built = Built {
                    keys,
                    large,
                    values,
                    spent,
                };
                st.built.insert(self.id.clone(), built);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: fn(u64) -> Duration = Duration::from_millis;

    fn id(tenant: &str, name: &str) -> IndexId {
        IndexId {
            kind: IndexKind::Key,
            table: "t".to_string(),
            name: name.to_string(),
            tenant: tenant.to_string(),
        }
    }

    /// 作り直しが残り時間の 4 分の 1 を超える文は、時間切れ 2 回までで作らなくなる。
    #[test]
    fn repeated_timeouts_stop_the_build_within_two_failures() {
        let memory = Remembered::default();
        let (index, left, build) = (id("a", "i"), MS(1000), MS(300));
        let skips = |m: &Remembered| m.get(&index).cost.is_some_and(|c| left < c * TIME_MARGIN);
        let mut failures = 0;
        while !skips(&memory) {
            memory.note_timed_out(&index, build);
            failures += 1;
        }
        assert_eq!(failures, 2);
    }

    /// 作り終えた後の時間切れだけが繰り返す場合。作り直しが残り時間の 8 分の 1 を超えれば 3 回までに
    /// 作らなくなり、それより小さければ、覚える時間は 4 倍で止まる。
    #[test]
    fn timeouts_after_the_build_are_capped() {
        let left = MS(1000);
        for (build, failures, cost) in [(300, 2, 600), (150, 3, 600), (100, 20, 400)] {
            let memory = Remembered::default();
            let index = id("a", "i");
            let skips = || {
                memory
                    .get(&index)
                    .cost
                    .is_some_and(|c| left < c * TIME_MARGIN)
            };
            let mut seen = 0;
            while !skips() && seen < 20 {
                memory.note_timed_out_after(&index, MS(build));
                seen += 1;
            }
            assert_eq!(
                (seen, memory.get(&index).cost),
                (failures, Some(MS(cost))),
                "{build}"
            );
        }
    }

    /// Tx の終わりに覚える。作り終えた後の時間切れが続いても、かかった時間の 4 倍で止まる。
    #[test]
    fn a_timeout_after_the_build_is_recorded_when_the_transaction_ends() {
        let memory = Arc::new(Remembered::default());
        let index = id("a", "i");
        let end = |commit: bool| {
            let builds = TxnBuilds::default();
            builds.attach(Arc::clone(&memory));
            {
                let mut st = lock(&builds.0);
                st.timeouts_at_first_build = Some((std::thread::current().id(), timeouts()));
                let built = Built {
                    keys: 3,
                    large: true,
                    values: 0,
                    spent: MS(7),
                };
                st.built.insert(index.clone(), built);
            }
            note_timeout();
            if commit {
                builds.committed();
            }
            drop(builds);
            memory.get(&index).cost
        };
        assert_eq!(end(true), None);
        let costs: Vec<_> = (0..4).map(|_| end(false)).collect();
        assert_eq!(costs, [7, 14, 28, 28].map(|ms| Some(MS(ms))));
    }

    /// 別のスレッドで破棄した Tx は、時間切れの回数を比べない。
    #[test]
    fn a_transaction_dropped_on_another_thread_records_nothing() {
        let memory = Arc::new(Remembered::default());
        let index = id("a", "i");
        let builds = TxnBuilds::default();
        builds.attach(Arc::clone(&memory));
        // 控える回数を、新しいスレッドの回数（0）と違う値にする。
        note_timeout();
        {
            let mut st = lock(&builds.0);
            st.timeouts_at_first_build = Some((std::thread::current().id(), timeouts()));
            st.built.insert(index.clone(), Built::default());
        }
        note_timeout();
        std::thread::spawn(move || drop(builds))
            .join()
            .expect("drop");
        assert_eq!(memory.get(&index).cost, None);
    }

    /// 途中で失敗した作り直し（[`Building::finish`] を呼ばずに落ちる）は、作った扱いにしない。
    #[test]
    fn only_a_finished_build_counts_as_built() {
        let path = crate::test_util::temp_db::unique_db_path("index-build-finished");
        let _g = crate::test_util::temp_db::CleanupGuard(path.clone());
        let storage = crate::storage::Storage::open(&path).expect("open");
        let txn = storage.begin_write_txn().expect("begin");
        for (name, finish) in [("failed", false), ("done", true)] {
            let mut guard = building(&txn, id("a", name));
            guard.write(1, true, 0);
            if finish {
                guard.finish();
            }
        }
        let built = with(&txn, |st| st.built.keys().cloned().collect::<Vec<_>>());
        assert_eq!(built, Some(vec![id("a", "done")]));
        txn.abort().expect("abort");
    }

    /// 大きい索引の無い拒否は、同じ索引で 2 回続いたときだけ覚える。間に確定できたら数え直す。
    #[test]
    fn small_indexes_are_remembered_after_two_refusals_in_a_row() {
        let memory = Arc::new(Remembered::default());
        let index = id("a", "i");
        let end = |commit: bool| {
            let builds = TxnBuilds::default();
            builds.attach(Arc::clone(&memory));
            let built = Built {
                keys: 3,
                ..Built::default()
            };
            lock(&builds.0).built.insert(index.clone(), built);
            if commit {
                builds.committed();
            } else {
                builds.remember_built();
            }
            memory.get(&index).keys
        };
        assert_eq!([end(false), end(true), end(false)], [None; 3]);
        assert_eq!(end(false), Some(3));
    }

    /// 1 回の Tx を覚えの規則に通す。`oversized` は索引が無くても上限を超える書き込みで、そうでなければ索引を
    /// 作ったときだけ超える。戻り値は確定したか。
    fn attempt(memory: &Arc<Remembered>, oversized: bool, large: bool) -> bool {
        let index = id("a", "i");
        let builds = TxnBuilds::default();
        builds.attach(Arc::clone(memory));
        let skip = memory.get(&index).keys.is_some();
        {
            let mut st = lock(&builds.0);
            if skip {
                st.skipped_by_memory.insert(index.clone());
            } else {
                let built = Built {
                    keys: 3,
                    large,
                    ..Built::default()
                };
                st.built.insert(index, built);
            }
        }
        let refused = oversized || !skip;
        if refused {
            builds.remember_built();
        } else {
            builds.committed();
        }
        !refused
    }

    /// 索引を作ると超える書き込みの失敗は、超えすぎる書き込みが交互に来ても有限で、その後は確定し続ける。
    #[test]
    fn refusals_caused_by_other_writes_do_not_make_the_memory_oscillate() {
        for large in [true, false] {
            let alone = Arc::new(Remembered::default());
            let failed = (0..10).filter(|_| !attempt(&alone, false, large)).count();
            assert_eq!(failed, if large { 1 } else { 2 }, "alone, large={large}");

            let mixed = Arc::new(Remembered::default());
            let mut failed = Vec::new();
            for round in 0..10 {
                assert!(!attempt(&mixed, true, large));
                if !attempt(&mixed, false, large) {
                    failed.push(round);
                }
            }
            assert!(
                failed.len() <= 2 && failed.iter().all(|r| *r < 2),
                "large={large}: {failed:?}"
            );
        }
    }

    /// 超えすぎる書き込みで覚えた索引は、覚えで外した Tx の拒否で外れる。
    #[test]
    fn a_refusal_of_a_write_that_skipped_by_memory_forgets_the_index() {
        for large in [true, false] {
            let memory = Arc::new(Remembered::default());
            let index = id("a", "i");
            while memory.get(&index).keys.is_none() {
                attempt(&memory, true, large);
            }
            assert!(!attempt(&memory, true, large));
            assert_eq!(memory.get(&index).keys, None, "large={large}");
        }
    }

    /// 小さい索引は 16 回、次は 32 回の確定で試し直す。大きい索引は確定の回数では試し直さない。
    #[test]
    fn only_a_small_index_is_retried_after_committed_skips() {
        for large in [true, false] {
            let memory = Arc::new(Remembered::default());
            let index = id("a", "i");
            let skip = || {
                let builds = TxnBuilds::default();
                builds.attach(Arc::clone(&memory));
                lock(&builds.0).skipped_by_memory.insert(index.clone());
                builds.committed();
            };
            // 余裕を残さない確定は数え直す。
            if !large {
                (0..2).for_each(|_| memory.note_small_refused(&index, 3));
                for _ in 0..40 {
                    (0..15).for_each(|_| skip());
                    memory.note_skip_committed(&index, true);
                }
                assert_eq!(memory.get(&index).keys, Some(3), "crowded");
            }
            for interval in [16, 32] {
                if large {
                    memory.note_refused(&index, 3);
                } else {
                    (0..2).for_each(|_| memory.note_small_refused(&index, 3));
                }
                let mut commits = 0;
                while memory.get(&index).keys.is_some() && commits < 100 {
                    skip();
                    commits += 1;
                }
                assert_eq!(commits, if large { 100 } else { interval }, "large={large}");
                if large {
                    break;
                }
            }
        }
    }

    #[test]
    fn a_full_tenant_or_table_evicts_the_oldest_entry() {
        let memory = Remembered::default();
        for i in 0..=REMEMBERED_PER_TENANT {
            memory.note_refused(&id("a", &i.to_string()), 1);
        }
        assert_eq!(memory.get(&id("a", "0")).keys, None);
        assert_eq!(memory.get(&id("a", "1")).keys, Some(1));
        for t in 0..REMEMBERED_MAX {
            memory.note_refused(&id(&format!("b{t}"), "i"), 1);
        }
        memory.note_refused(&id("c", "i"), 1);
        assert_eq!(memory.get(&id("c", "i")).keys, Some(1));
        memory.forget_table("t");
        assert_eq!(memory.get(&id("c", "i")).keys, None);
    }
}
