//! テナントで名前空間を分けたアドバイザリロックの表（設計記録: `docs/design/advisory-lock.md`）。
//!
//! - ロックの鍵は「認証済みテナント × キー」。表・`Condvar`・上限はテナントごとに分け、他テナントの
//!   状態は成否・待ち時間・エラーのどれにも現れない。
//! - 所有者はセッション（[`SessionLocks`]）。`SessionState` の写しは同じハンドルを共有し、最後の写しが
//!   drop されると保持分を全部解放する。
//! - 排他・再入可能・FIFO。解放時は先頭の待機者へ直接引き渡す。
//! - SQL の構文は知らない（`sql::advisory_lock_fn` が扱う）。

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};

use crate::interrupt::InterruptReason;

/// 1 セッションが同時に保持できるキー数。
pub(crate) const MAX_KEYS_PER_SESSION: usize = 16;
/// 1 テナントが同時に保持できるキー数。
pub(crate) const MAX_KEYS_PER_TENANT: usize = 256;
/// 1 回の取得で待てる上限（wire の読み取りタイムアウトの既定と同じ長さ）。
pub(crate) const MAX_LOCK_WAIT: Duration = Duration::from_secs(30);
/// 待機中に中断（切断・期限・取り消し）を確かめる間隔。
const WAIT_SLICE: Duration = Duration::from_millis(100);

/// ロックのキー。`bigint` 1 個と `integer` 2 個は別の空間。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum AdvisoryKey {
    Big(i64),
    Pair(i32, i32),
}

/// 取得の失敗。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LockError {
    /// 待つと循環になる。
    Deadlock,
    /// 待てない文脈、または待ち上限を超えた。
    NotAvailable,
    /// セッション・テナントの保持数、または再取得の回数の上限。
    LimitExceeded,
    Interrupted(InterruptReason),
    /// 別テナントでの再利用など、起こらないはずの状態。
    Internal,
}

/// 競合時の振る舞い。
#[derive(Debug, Clone, Copy)]
pub(crate) enum Contention {
    /// 待たずに `Ok(false)`（`pg_try_advisory_lock`）。
    Skip,
    /// 待たずに [`LockError::NotAvailable`]（単一 writer を保持している Tx）。
    Fail,
    /// この長さまで待つ。
    Wait(Duration),
}

type OwnerId = u64;

struct LockEntry {
    holder: OwnerId,
    count: u64,
    queue: VecDeque<OwnerId>,
}

#[derive(Default)]
struct TenantState {
    /// 保持者がいるキーだけを持つ。
    locks: HashMap<AdvisoryKey, LockEntry>,
    /// 待機中の所有者と待っているキー（デッドロック検出に使う）。
    waiting: HashMap<OwnerId, AdvisoryKey>,
    /// 所有者ごとの保持キー数（0 は持たない）。
    held: HashMap<OwnerId, usize>,
}

impl TenantState {
    fn add_held(&mut self, owner: OwnerId) {
        let n = self.held.entry(owner).or_insert(0);
        *n = n.saturating_add(1);
    }

    fn remove_held(&mut self, owner: OwnerId) {
        if let Some(n) = self.held.get_mut(&owner) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                self.held.remove(&owner);
            }
        }
    }

    /// `key` の保持を手放し、待機者がいれば先頭へ引き渡す。
    fn release_key(&mut self, key: AdvisoryKey) {
        let Some(entry) = self.locks.get_mut(&key) else {
            return;
        };
        let previous = entry.holder;
        match entry.queue.pop_front() {
            Some(next) => {
                entry.holder = next;
                entry.count = 1;
                self.waiting.remove(&next);
                self.add_held(next);
            }
            None => {
                self.locks.remove(&key);
            }
        }
        self.remove_held(previous);
    }

    /// `owner` が `key` を待つと循環になるか。
    fn would_deadlock(&self, owner: OwnerId, key: AdvisoryKey) -> bool {
        let mut next = self.locks.get(&key).map(|e| e.holder);
        // 各段は別の待機者を通るので、待機者数 + 1 段で打ち切れる。
        for _ in 0..=self.waiting.len() {
            let Some(holder) = next else {
                return false;
            };
            if holder == owner {
                return true;
            }
            next = self
                .waiting
                .get(&holder)
                .and_then(|k| self.locks.get(k))
                .map(|e| e.holder);
        }
        false
    }
}

#[derive(Default)]
struct TenantLocks {
    state: Mutex<TenantState>,
    changed: Condvar,
}

impl TenantLocks {
    fn state(&self) -> MutexGuard<'_, TenantState> {
        // 毒化しても解放は必ず行う（表の更新は panic しない操作だけで構成する）。
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }
}

/// 待ち行列に入っている間のガード。取得を確定せずに抜けると、行列から外し、引き渡し済みなら次へ渡す。
struct Waiting<'a> {
    table: &'a TenantLocks,
    owner: OwnerId,
    key: AdvisoryKey,
    granted: bool,
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        if self.granted {
            return;
        }
        let mut state = self.table.state();
        state.waiting.remove(&self.owner);
        match state.locks.get_mut(&self.key) {
            Some(e) if e.holder == self.owner => state.release_key(self.key),
            Some(e) => e.queue.retain(|o| *o != self.owner),
            None => {}
        }
        drop(state);
        self.table.changed.notify_all();
    }
}

/// プロセス内のロック表の入口（エンジンごとに 1 個）。
#[derive(Default)]
pub(crate) struct AdvisoryLockManager {
    tenants: Mutex<HashMap<Box<str>, Weak<TenantLocks>>>,
    next_owner: AtomicU64,
}

impl AdvisoryLockManager {
    fn table(&self, tenant: &str) -> Arc<TenantLocks> {
        let mut tenants = self.tenants.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(table) = tenants.get(tenant).and_then(Weak::upgrade) {
            return table;
        }
        tenants.retain(|_, t| t.strong_count() > 0);
        let table = Arc::new(TenantLocks::default());
        tenants.insert(tenant.into(), Arc::downgrade(&table));
        table
    }

    /// `tenant` の待機中の所有者数（テストの同期用）。
    pub(crate) fn waiter_count(&self, tenant: &str) -> usize {
        let table = {
            let tenants = self.tenants.lock().unwrap_or_else(|p| p.into_inner());
            tenants.get(tenant).and_then(Weak::upgrade)
        };
        table.map_or(0, |t| t.state().waiting.len())
    }
}

#[derive(Clone)]
struct Bound {
    tenant: Box<str>,
    table: Arc<TenantLocks>,
    owner: OwnerId,
}

/// 1 セッション分の所有者ハンドル。最初の操作でテナントに結び付き、drop で全解放する。
#[derive(Default)]
pub(crate) struct SessionLocks {
    bound: Mutex<Option<Bound>>,
}

impl std::fmt::Debug for SessionLocks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SessionLocks")
    }
}

impl Drop for SessionLocks {
    fn drop(&mut self) {
        self.release_all();
    }
}

impl SessionLocks {
    fn bound(&self) -> MutexGuard<'_, Option<Bound>> {
        self.bound.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn bind(&self, manager: &AdvisoryLockManager, tenant: &str) -> Result<Bound, LockError> {
        let mut bound = self.bound();
        let b = bound.get_or_insert_with(|| Bound {
            tenant: tenant.into(),
            table: manager.table(tenant),
            owner: manager.next_owner.fetch_add(1, Ordering::Relaxed),
        });
        if &*b.tenant != tenant {
            return Err(LockError::Internal);
        }
        Ok(b.clone())
    }

    /// 取得する。`Ok(false)` は [`Contention::Skip`] で競合した場合だけ。
    ///
    /// 待機中は `interrupted` を間引きなしで呼び、`Err` なら行列から抜けて返す。
    pub(crate) fn acquire(
        &self,
        manager: &AdvisoryLockManager,
        tenant: &str,
        key: AdvisoryKey,
        contention: Contention,
        interrupted: impl Fn() -> Result<(), InterruptReason>,
    ) -> Result<bool, LockError> {
        let Bound { table, owner, .. } = self.bind(manager, tenant)?;
        let limit = {
            let mut state = table.state();
            if let Some(e) = state.locks.get_mut(&key) {
                if e.holder == owner {
                    e.count = e.count.checked_add(1).ok_or(LockError::LimitExceeded)?;
                    return Ok(true);
                }
            }
            if state.held.get(&owner).copied().unwrap_or(0) >= MAX_KEYS_PER_SESSION {
                return Err(LockError::LimitExceeded);
            }
            if !state.locks.contains_key(&key) {
                if state.locks.len() >= MAX_KEYS_PER_TENANT {
                    return Err(LockError::LimitExceeded);
                }
                state.locks.insert(
                    key,
                    LockEntry {
                        holder: owner,
                        count: 1,
                        queue: VecDeque::new(),
                    },
                );
                state.add_held(owner);
                return Ok(true);
            }
            let limit = match contention {
                Contention::Skip => return Ok(false),
                Contention::Fail => return Err(LockError::NotAvailable),
                Contention::Wait(limit) => limit,
            };
            // 同じ所有者の並行した待ちは表せないので拒否する。
            if state.waiting.contains_key(&owner) {
                return Err(LockError::Internal);
            }
            if state.would_deadlock(owner, key) {
                return Err(LockError::Deadlock);
            }
            if let Some(e) = state.locks.get_mut(&key) {
                e.queue.push_back(owner);
            }
            state.waiting.insert(owner, key);
            limit
        };
        let mut waiting = Waiting {
            table: &table,
            owner,
            key,
            granted: false,
        };
        let started = Instant::now();
        loop {
            // 中断の確認はソケットを覗くことがあるので、表のロックの外で行う。
            interrupted().map_err(LockError::Interrupted)?;
            let state = table.state();
            if state.locks.get(&key).is_some_and(|e| e.holder == owner) {
                waiting.granted = true;
                return Ok(true);
            }
            let remaining = limit.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                drop(state);
                return Err(LockError::NotAvailable);
            }
            let _ = table
                .changed
                .wait_timeout(state, remaining.min(WAIT_SLICE))
                .unwrap_or_else(|p| p.into_inner());
        }
    }

    /// 1 回分を解放する。保持していなければ `Ok(false)`。
    pub(crate) fn release(&self, tenant: &str, key: AdvisoryKey) -> Result<bool, LockError> {
        let Some(Bound {
            tenant: bound_tenant,
            table,
            owner,
        }) = self.bound().clone()
        else {
            return Ok(false);
        };
        if &*bound_tenant != tenant {
            return Err(LockError::Internal);
        }
        let mut state = table.state();
        let Some(e) = state.locks.get_mut(&key).filter(|e| e.holder == owner) else {
            return Ok(false);
        };
        e.count = e.count.saturating_sub(1);
        if e.count == 0 {
            state.release_key(key);
            drop(state);
            table.changed.notify_all();
        }
        Ok(true)
    }

    /// 回数に関わらず全部解放する。
    pub(crate) fn release_all(&self) {
        let Some(Bound { table, owner, .. }) = self.bound().clone() else {
            return;
        };
        let mut state = table.state();
        let keys: Vec<AdvisoryKey> = state
            .locks
            .iter()
            .filter(|(_, e)| e.holder == owner)
            .map(|(k, _)| *k)
            .collect();
        for key in keys {
            state.release_key(key);
        }
        drop(state);
        table.changed.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    const WAIT: Contention = Contention::Wait(Duration::from_secs(20));

    fn go() -> Result<(), InterruptReason> {
        Ok(())
    }

    fn lock(
        s: &SessionLocks,
        m: &AdvisoryLockManager,
        tenant: &str,
        k: i64,
        c: Contention,
    ) -> Result<bool, LockError> {
        s.acquire(m, tenant, AdvisoryKey::Big(k), c, go)
    }

    fn until(mut f: impl FnMut() -> bool) {
        let started = Instant::now();
        while !f() {
            assert!(started.elapsed() < Duration::from_secs(20), "timed out");
            std::thread::yield_now();
        }
    }

    #[test]
    fn reentrant_count_and_tenant_separation() {
        let m = AdvisoryLockManager::default();
        let (a, a2, b) = (
            SessionLocks::default(),
            SessionLocks::default(),
            SessionLocks::default(),
        );
        assert_eq!(lock(&a, &m, "a", 1, WAIT), Ok(true));
        assert_eq!(lock(&a, &m, "a", 1, Contention::Skip), Ok(true));
        assert_eq!(lock(&a2, &m, "a", 1, Contention::Skip), Ok(false));
        assert_eq!(
            lock(&a2, &m, "a", 1, Contention::Fail),
            Err(LockError::NotAvailable)
        );
        assert_eq!(lock(&b, &m, "b", 1, Contention::Skip), Ok(true));
        // 2 引数の空間は別。
        assert_eq!(
            a2.acquire(&m, "a", AdvisoryKey::Pair(0, 1), Contention::Skip, go),
            Ok(true)
        );
        assert_eq!(a.release("a", AdvisoryKey::Big(1)), Ok(true));
        assert_eq!(lock(&a2, &m, "a", 1, Contention::Skip), Ok(false));
        assert_eq!(a.release("a", AdvisoryKey::Big(1)), Ok(true));
        assert_eq!(a.release("a", AdvisoryKey::Big(1)), Ok(false));
        assert_eq!(lock(&a2, &m, "a", 1, Contention::Skip), Ok(true));
    }

    #[test]
    fn a_session_cannot_switch_tenants() {
        let m = AdvisoryLockManager::default();
        let s = SessionLocks::default();
        assert_eq!(lock(&s, &m, "a", 1, WAIT), Ok(true));
        assert_eq!(lock(&s, &m, "b", 2, WAIT), Err(LockError::Internal));
        assert_eq!(
            s.release("b", AdvisoryKey::Big(1)),
            Err(LockError::Internal)
        );
    }

    #[test]
    fn waiters_are_served_in_order_and_drop_releases_everything() {
        let m = AdvisoryLockManager::default();
        let holder = SessionLocks::default();
        assert_eq!(lock(&holder, &m, "a", 1, WAIT), Ok(true));
        assert_eq!(lock(&holder, &m, "a", 1, WAIT), Ok(true));
        let order = Mutex::new(Vec::new());
        std::thread::scope(|scope| {
            for i in 0..3 {
                let (m, order) = (&m, &order);
                scope.spawn(move || {
                    let s = SessionLocks::default();
                    assert_eq!(lock(&s, m, "a", 1, WAIT), Ok(true));
                    order.lock().unwrap().push(i);
                });
                until(|| m.waiter_count("a") == i + 1);
            }
            drop(holder);
        });
        assert_eq!(*order.lock().unwrap(), vec![0, 1, 2]);
        let s = SessionLocks::default();
        assert_eq!(lock(&s, &m, "a", 1, Contention::Skip), Ok(true));
    }

    #[test]
    fn session_and_tenant_limits() {
        let m = AdvisoryLockManager::default();
        let sessions: Vec<SessionLocks> = (0..=MAX_KEYS_PER_TENANT / MAX_KEYS_PER_SESSION)
            .map(|_| SessionLocks::default())
            .collect();
        let mut key = 0i64;
        for s in &sessions[..sessions.len() - 1] {
            for _ in 0..MAX_KEYS_PER_SESSION {
                key += 1;
                assert_eq!(lock(s, &m, "a", key, WAIT), Ok(true));
            }
            assert_eq!(
                lock(s, &m, "a", -1, Contention::Skip),
                Err(LockError::LimitExceeded)
            );
            // 上限でも保持中のキーの再取得はできる。
            assert_eq!(lock(s, &m, "a", key, WAIT), Ok(true));
        }
        let last = &sessions[sessions.len() - 1];
        assert_eq!(
            lock(last, &m, "a", -1, Contention::Skip),
            Err(LockError::LimitExceeded)
        );
        // 別テナントの枠には影響しない。
        let other = SessionLocks::default();
        assert_eq!(lock(&other, &m, "b", -1, Contention::Skip), Ok(true));
    }

    #[test]
    fn cycle_of_three_is_refused_without_waiting() {
        let m = AdvisoryLockManager::default();
        let s: Vec<SessionLocks> = (0..3).map(|_| SessionLocks::default()).collect();
        for (i, s) in s.iter().enumerate() {
            assert_eq!(lock(s, &m, "a", i as i64, WAIT), Ok(true));
        }
        std::thread::scope(|scope| {
            let (s0, s1, m) = (&s[0], &s[1], &m);
            scope.spawn(move || assert_eq!(lock(s0, m, "a", 1, WAIT), Ok(true)));
            until(|| m.waiter_count("a") == 1);
            let second = scope.spawn(move || assert_eq!(lock(s1, m, "a", 2, WAIT), Ok(true)));
            until(|| m.waiter_count("a") == 2);
            assert_eq!(lock(&s[2], m, "a", 0, WAIT), Err(LockError::Deadlock));
            // 閉じた側が手放すと、残りは順に取得できる。
            s[2].release_all();
            second.join().unwrap();
            s1.release_all();
        });
    }

    #[test]
    fn interrupted_and_timed_out_waits_leave_nothing_behind() {
        let m = AdvisoryLockManager::default();
        let (holder, s) = (SessionLocks::default(), SessionLocks::default());
        assert_eq!(lock(&holder, &m, "a", 1, WAIT), Ok(true));
        let cancelled = || Err(InterruptReason::UserCancel);
        assert_eq!(
            s.acquire(&m, "a", AdvisoryKey::Big(1), WAIT, cancelled),
            Err(LockError::Interrupted(InterruptReason::UserCancel))
        );
        assert_eq!(
            lock(&s, &m, "a", 1, Contention::Wait(Duration::from_millis(10))),
            Err(LockError::NotAvailable)
        );
        assert_eq!(m.waiter_count("a"), 0);
        holder.release_all();
        assert_eq!(lock(&s, &m, "a", 1, Contention::Skip), Ok(true));
    }

    #[test]
    fn a_grant_that_races_with_an_interrupt_is_passed_on() {
        let m = AdvisoryLockManager::default();
        let (holder, s) = (SessionLocks::default(), SessionLocks::default());
        assert_eq!(lock(&holder, &m, "a", 1, WAIT), Ok(true));
        let released = AtomicBool::new(false);
        // 中断の確認の中で解放し、「引き渡し済みで中断」の順を作る。
        let interrupted = || {
            if !released.swap(true, Ordering::Relaxed) {
                holder.release_all();
            }
            Err(InterruptReason::ClientGone)
        };
        assert_eq!(
            s.acquire(&m, "a", AdvisoryKey::Big(1), WAIT, interrupted),
            Err(LockError::Interrupted(InterruptReason::ClientGone))
        );
        assert_eq!(lock(&holder, &m, "a", 1, Contention::Skip), Ok(true));
    }
}
