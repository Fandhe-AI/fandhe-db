//! SEQUENCE の採番（`nextval`／`currval`。TABLE-24・Issue #1690）が書き込み区間で使う文脈を
//! 運ぶスレッドローカルのスコープと、セッション単位の `currval` 状態。
//!
//! 責務境界: `core.rs` が INSERT 系の文を実行する間だけ [`SequenceScope`] を張る
//! （`time_fn::DefaultClockScope`・`view_write_scope::ViewWriteScope` と同じ RAII 型）。
//! スコープが運ぶのは次の 2 つで、読み手は `tenant` の INSERT 書き込み
//! （`tenant::assign_sequence_values`）だけである。
//!
//! - プロセス内アロケータ（`catalog::sequence::SequenceAllocator`）: 明示トランザクションの
//!   `WriteTarget::InTxn` は `Storage` を持たないため、スコープ経由で受け取る。
//! - セッションの `currval` 状態（[`SessionSequenceState`]）: `SessionState` が接続単位で持つ
//!   `Arc` を共有する。BEGIN 時の `SessionState` のコピーは `Arc` を共有するので、ROLLBACK で
//!   `SessionState` を巻き戻しても `currval` は消えない（PostgreSQL と同じ）。
//!
//! スコープが無い経路（ファイル形 INSERT・分割実行・NoSQL 等。COPY の確定入口は自前でスコープを張る）では `Autocommit` の
//! `Storage` のアロケータだけを使い、セッション状態は無い（`currval` は `0A000`）。

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use crate::catalog::sequence::SequenceAllocator;

/// セッションが保持する `currval` 用の状態（SEQUENCE の内部 ID → このセッションが直近に
/// `nextval` で得た値）。接続単位の値型で、他接続・他テナントへ漏れる経路は構造上存在しない。
#[derive(Debug, Default, Clone)]
pub(crate) struct SessionSequenceState {
    /// キーは `(tenant_id, sequence_id)`。同じ `SessionState` を別テナントの `PolicyContext` で
    /// 使っても、他テナントの `nextval` の結果を `currval` で読めないようにする（テナント境界）。
    /// 値は `(現在値, 記録時の世代)`。世代は `SequenceAllocator::generation`（内部 ID の再利用で進む。
    /// Issue #3315）で、読み出し時に現在の世代と食い違うエントリは別の SEQUENCE のものとして無効扱いにする。
    currval: HashMap<(String, u64), (i64, u64)>,
    /// 直近に `nextval` が成功した `(tenant_id, sequence_id)`（`lastval` の対象。TABLE-24・Issue #1691。
    /// `setval` は変えない）。
    /// 3 つ目は `nextval` 記録時の世代（`setval` が `currval` の世代を上書きしても `lastval` が
    /// 別 SEQUENCE を拾わないよう、`last` 自身に保持する。Issue #3315）。
    last: Option<(String, u64, u64)>,
}

/// セッション内に保持する SEQUENCE の件数上限（DoS 対策。超過は `54000`）。
pub(crate) const MAX_SESSION_SEQUENCES: usize = crate::catalog::sequence::MAX_SEQUENCES;

impl SessionSequenceState {
    /// `nextval` が成功した値を記録する。件数上限を超える新規 SEQUENCE は `false`（拒否）。
    pub(crate) fn record_nextval(
        &mut self,
        tenant_id: &str,
        sequence_id: u64,
        value: i64,
        generation: u64,
    ) -> bool {
        let key = (tenant_id.to_string(), sequence_id);
        if !self.currval.contains_key(&key) && self.currval.len() >= MAX_SESSION_SEQUENCES {
            return false;
        }
        self.currval.insert(key.clone(), (value, generation));
        self.last = Some((key.0, key.1, generation));
        true
    }

    /// このセッションの `currval`（`nextval` 未呼び出しは `None`）。
    /// 記録時と世代が食い違う（内部 ID が再利用された別の SEQUENCE）エントリは `None`（fail-closed）。
    pub(crate) fn currval(
        &self,
        tenant_id: &str,
        sequence_id: u64,
        generation: u64,
    ) -> Option<i64> {
        match self.currval.get(&(tenant_id.to_string(), sequence_id)) {
            Some(&(v, g)) if g == generation => Some(v),
            _ => None,
        }
    }

    /// 新しい SEQUENCE をこの状態へ記録できるか（件数上限の事前検査。`setval` が commit の前に
    /// 呼び、commit 後の記録が上限で失敗して「永続化済みなのにエラー」にならないようにする）。
    pub(crate) fn can_record(&self, tenant_id: &str, sequence_id: u64) -> bool {
        self.currval.len() < MAX_SESSION_SEQUENCES
            || self
                .currval
                .contains_key(&(tenant_id.to_string(), sequence_id))
    }

    /// `setval(..., true)` の値を `currval` へ記録する（TABLE-24・Issue #1691）。PostgreSQL の
    /// `setval` と同じく `lastval` の対象（`last`）は変えない。件数上限を超える新規 SEQUENCE は
    /// `false`（拒否）。`is_called = false` の `setval` は呼び出し元が本関数を呼ばない。
    pub(crate) fn record_setval(
        &mut self,
        tenant_id: &str,
        sequence_id: u64,
        value: i64,
        generation: u64,
    ) -> bool {
        let key = (tenant_id.to_string(), sequence_id);
        if !self.currval.contains_key(&key) && self.currval.len() >= MAX_SESSION_SEQUENCES {
            return false;
        }
        self.currval.insert(key, (value, generation));
        true
    }

    /// `lastval` の対象 `(sequence_id, 値)`。呼び出し元テナントのものだけを返し、`nextval` 未呼び出し・
    /// 他テナントが最後に使った場合は `None`（`55000`。テナント境界）。
    /// `generation_of` は内部 ID の現在の世代（再利用で世代が変わったエントリは `None`）。
    pub(crate) fn lastval(
        &self,
        tenant_id: &str,
        generation_of: impl Fn(u64) -> u64,
    ) -> Option<(u64, i64)> {
        let (t, id, last_gen) = self.last.as_ref()?;
        if t != tenant_id {
            return None;
        }
        if *last_gen != generation_of(*id) {
            return None;
        }
        let &(value, g) = self.currval.get(&(t.clone(), *id))?;
        if g != *last_gen {
            return None;
        }
        Some((*id, value))
    }

    /// `lastval` の対象が世代の食い違い（DROP で世代が戻った・内部 ID の再利用）で無効になっていれば、
    /// 呼び出し元テナントの `last` と、その `nextval` 記録時の世代の `currval` エントリを捨てる。
    /// 破棄済み内部 ID のスロットが接続終了まで残り `MAX_SESSION_SEQUENCES` を使い切るのを防ぐ（Issue #3315）。
    /// 別の世代（再利用先 SEQUENCE の `setval`）が書いた `currval` は残す。
    pub(crate) fn reclaim_stale_last(
        &mut self,
        tenant_id: &str,
        generation_of: impl Fn(u64) -> u64,
    ) {
        let Some((t, id, last_gen)) = self.last.clone() else {
            return;
        };
        if t != tenant_id || last_gen == generation_of(id) {
            return;
        }
        if self
            .currval
            .get(&(t.clone(), id))
            .is_some_and(|&(_, g)| g == last_gen)
        {
            self.currval.remove(&(t, id));
        }
        self.last = None;
    }

    /// 消えた SEQUENCE（DROP 済み）のエントリを捨てる（`lastval` が存在確認に失敗したとき。設計記録 D6）。
    pub(crate) fn forget(&mut self, tenant_id: &str, sequence_id: u64) {
        let key = (tenant_id.to_string(), sequence_id);
        self.currval.remove(&key);
        if self
            .last
            .as_ref()
            .is_some_and(|(t, i, _)| (t, i) == (&key.0, &key.1))
        {
            self.last = None;
        }
    }
}

/// セッション単位で共有する `currval` 状態の共有ハンドル。
pub(crate) type SharedSessionSequences = Arc<Mutex<SessionSequenceState>>;

/// スコープが運ぶ文脈（アロケータとセッション状態）。
#[derive(Clone)]
pub(crate) struct SequenceContext {
    pub(crate) allocator: Arc<SequenceAllocator>,
    pub(crate) session: Option<SharedSessionSequences>,
    /// ACL で判定すべき主体（束縛ロール ID。Issue #2235）。`None` は検査しない主体（未束縛・所有者相当・
    /// セッションを持たない経路）。`tenant::assign_sequence_values` が採番の前に SEQUENCE の権限を検査する。
    pub(crate) acl_role: Option<u64>,
}

thread_local! {
    static CURRENT: RefCell<Option<SequenceContext>> = const { RefCell::new(None) };
    /// 直近の書き込みが払い出した値（`RETURNING` が投影し直すための受け渡し。
    /// `(行番号, 列位置, 値)`）。`take_assigned` が読んで空にする。
    static ASSIGNED: RefCell<Vec<(usize, usize, i64)>> = const { RefCell::new(Vec::new()) };
}

/// INSERT 系の文の実行区間を表す RAII ガード。drop で直前の状態へ戻す（入れ子・panic でも
/// 他の文脈へ漏れない）。
pub(crate) struct SequenceScope {
    prev: Option<SequenceContext>,
}

impl SequenceScope {
    /// 現スレッドへ文脈を張る。
    pub(crate) fn enter(
        allocator: Arc<SequenceAllocator>,
        session: SharedSessionSequences,
        acl_role: Option<u64>,
    ) -> Self {
        let ctx = SequenceContext {
            allocator,
            session: Some(session),
            acl_role,
        };
        let prev = CURRENT.with(|c| c.replace(Some(ctx)));
        // 前の文の受け渡し値を持ち越さない。
        ASSIGNED.with(|a| a.borrow_mut().clear());
        SequenceScope { prev }
    }

    /// 現スレッドの文脈を一時的に外す（一時表の文を一時コアで実行する区間用。一時 DB は永続 DB の
    /// SEQUENCE カタログを持たないため、外側の INSERT が張った採番文脈を一時表の書き込みへ
    /// 持ち込ませない。スコープ無しの採番は `tenant::assign_sequence_values` が `0A000` で拒否する）。
    pub(crate) fn suspend() -> Self {
        let prev = CURRENT.with(|c| c.replace(None));
        SequenceScope { prev }
    }

    /// セッション状態を持たない文脈を張る（公開入口 `execute_insert_returning` を直接呼ぶ経路用。
    /// 払い出し値の受け渡し（`RETURNING` 用）だけを有効にし、`currval` は `0A000` になる）。
    pub(crate) fn enter_sessionless(allocator: Arc<SequenceAllocator>) -> Self {
        Self::enter_sessionless_with_acl(allocator, None)
    }

    /// [`Self::enter_sessionless`] に ACL 主体を持たせる版（セッションなしの COPY 確定入口用。
    /// `begin_copy` 時の束縛ロールで SEQUENCE の権限を検査し、`None` へ落として素通しにしない）。
    pub(crate) fn enter_sessionless_with_acl(
        allocator: Arc<SequenceAllocator>,
        acl_role: Option<u64>,
    ) -> Self {
        let ctx = SequenceContext {
            allocator,
            session: None,
            acl_role,
        };
        let prev = CURRENT.with(|c| c.replace(Some(ctx)));
        ASSIGNED.with(|a| a.borrow_mut().clear());
        SequenceScope { prev }
    }
}

impl Drop for SequenceScope {
    fn drop(&mut self) {
        let prev = self.prev.take();
        CURRENT.with(|c| *c.borrow_mut() = prev);
        ASSIGNED.with(|a| a.borrow_mut().clear());
    }
}

/// 現スレッドの文脈（スコープ外は `None`）。
pub(crate) fn current() -> Option<SequenceContext> {
    CURRENT.with(|c| c.borrow().clone())
}

/// 疑似列 `id`（移行済み表の `id` 省略 INSERT が払い出した値。Issue #1699）を表す列位置の番兵。
/// 実在する列の位置と衝突しないよう `usize::MAX` を使い、`RETURNING` の投影が `id` だけを
/// この記録で差し替える。
pub(crate) const PSEUDO_ID_COLUMN: usize = usize::MAX;

/// 書き込みが払い出した値を記録する（`RETURNING` 用）。
/// スコープ外（NoSQL 等）では記録しない（読み手が居らず、スレッドローカルが際限なく増えるため）。
pub(crate) fn record_assigned(row: usize, col: usize, value: i64) {
    if CURRENT.with(|c| c.borrow().is_none()) {
        return;
    }
    ASSIGNED.with(|a| a.borrow_mut().push((row, col, value)));
}

/// 記録済みの払い出し値を取り出して空にする。
pub(crate) fn take_assigned() -> Vec<(usize, usize, i64)> {
    ASSIGNED.with(|a| std::mem::take(&mut *a.borrow_mut()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scope_is_restored_on_drop_and_nests() {
        assert!(current().is_none());
        let alloc = Arc::new(SequenceAllocator::default());
        let outer = SequenceScope::enter(Arc::clone(&alloc), Arc::default(), None);
        assert!(current().is_some());
        {
            let _inner = SequenceScope::enter(Arc::clone(&alloc), Arc::default(), None);
            assert!(current().is_some());
        }
        assert!(current().is_some());
        drop(outer);
        assert!(current().is_none());
    }

    #[test]
    fn session_state_records_and_bounds() {
        let mut s = SessionSequenceState::default();
        assert_eq!(s.currval("t", 1, 0), None);
        assert!(s.record_nextval("t", 1, 5, 0));
        assert_eq!(s.currval("t", 1, 0), Some(5));
        assert!(s.record_nextval("t", 1, 6, 0));
        assert_eq!(s.currval("t", 1, 0), Some(6));
        assert_eq!(s.last, Some(("t".to_string(), 1, 0)));
    }

    #[test]
    fn currval_is_isolated_per_tenant() {
        let mut s = SessionSequenceState::default();
        assert!(s.record_nextval("alice", 1, 5, 0));
        assert_eq!(s.currval("bob", 1, 0), None);
        assert_eq!(s.currval("alice", 1, 0), Some(5));
    }

    #[test]
    fn setval_updates_currval_but_not_last() {
        let mut s = SessionSequenceState::default();
        assert!(s.record_setval("t", 1, 50, 0));
        assert_eq!(s.currval("t", 1, 0), Some(50));
        assert_eq!(s.lastval("t", |_| 0), None);
        assert!(s.record_nextval("t", 2, 7, 0));
        assert!(s.record_setval("t", 2, 50, 0));
        assert_eq!(s.lastval("t", |_| 0), Some((2, 50)));
        assert!(s.record_setval("t", 1, 60, 0));
        assert_eq!(s.lastval("t", |_| 0), Some((2, 50)));
    }

    #[test]
    fn lastval_is_isolated_per_tenant_and_forget_clears_it() {
        let mut s = SessionSequenceState::default();
        assert!(s.record_nextval("alice", 1, 5, 0));
        assert_eq!(s.lastval("bob", |_| 0), None);
        assert_eq!(s.lastval("alice", |_| 0), Some((1, 5)));
        s.forget("alice", 1);
        assert_eq!(s.lastval("alice", |_| 0), None);
        assert_eq!(s.currval("alice", 1, 0), None);
    }

    #[test]
    fn lastval_ignores_setval_on_reused_id_with_new_generation() {
        let mut s = SessionSequenceState::default();
        assert!(s.record_nextval("t", 1, 5, 1));
        // 同一内部 ID が別の SEQUENCE（世代 2）へ再利用され、setval だけが呼ばれた。
        assert!(s.record_setval("t", 1, 50, 2));
        assert_eq!(s.lastval("t", |_| 2), None);
    }

    #[test]
    fn reclaim_stale_last_frees_slot_after_generation_reset() {
        let mut s = SessionSequenceState::default();
        assert!(s.record_nextval("t", 1, 5, 3));
        // DROP 後は世代が 0 へ戻る。
        s.reclaim_stale_last("t", |_| 0);
        assert_eq!(s.lastval("t", |_| 0), None);
        assert!(s.currval.is_empty());
    }

    #[test]
    fn reclaim_stale_last_keeps_currval_written_by_other_generation() {
        let mut s = SessionSequenceState::default();
        assert!(s.record_nextval("t", 1, 5, 1));
        assert!(s.record_setval("t", 1, 50, 2));
        s.reclaim_stale_last("t", |_| 2);
        assert_eq!(s.currval("t", 1, 2), Some(50));
        assert_eq!(s.last, None);
    }

    #[test]
    fn can_record_allows_existing_key_at_the_cap() {
        let mut s = SessionSequenceState::default();
        assert!(s.can_record("t", 1));
        for id in 0..MAX_SESSION_SEQUENCES as u64 {
            assert!(s.record_setval("t", id, 1, 0));
        }
        assert!(!s.can_record("t", u64::MAX));
        assert!(!s.record_setval("t", u64::MAX, 1, 0));
        assert!(s.can_record("t", 0));
    }

    #[test]
    fn assigned_values_are_taken_once() {
        let _scope =
            SequenceScope::enter(Arc::new(SequenceAllocator::default()), Arc::default(), None);
        let _ = take_assigned();
        record_assigned(0, 1, 7);
        assert_eq!(take_assigned(), vec![(0, 1, 7)]);
        assert!(take_assigned().is_empty());
    }
}
