//! 明示・暗黙トランザクション内で `ALTER SEQUENCE ... RESTART` した SEQUENCE の Tx 専用カーソル（SQL-80・TABLE-24・
//! Issue #3702。設計記録: `docs/design/explicit-transaction.md`「#3702 の実装記録」）。純データで、永続化・ロックは持たない。
//!
//! 責務境界: 採番器（`catalog::sequence::SequenceAllocator`）のメモリ上の現在値は COMMIT まで RESTART 前のまま古い。
//! そのため RESTART 済みの内部 ID の採番は共有メモリを読み書きせず、本型が write txn 単位（`storage::commit_log` の
//! frame）に持つカーソルで行う。ROLLBACK・失敗・期限切れ・接続断では frame ごと捨てられ、共有の現在値は変わらない。
//! COMMIT では呼び出し元（`sql::transaction::commit_active`）が現在の時代のカーソルを永続の状態行へ書き戻し、
//! 採番器のメモリを捨てる。
//!
//! 構造は追記専用の時代の列で、長さが `SAVEPOINT` の水位になる。`ROLLBACK TO` は水位まで切り詰めるだけで、残った
//! 時代のカーソルは戻さない（PostgreSQL の `nextval` が非トランザクション的なのと同じ。RESTART より後の採番は
//! savepoint で戻らない）。

use std::collections::HashMap;

/// Tx カーソルの総数の上限（採番器の `MAX_CURSORS` と同じ。無制限のメモリ確保を防ぐ）。
pub(crate) const MAX_TXN_CURSORS: usize = 1 << 20;

/// カーソルの値（`last_value`・`is_called`）。
pub(crate) type CursorValue = (i64, bool);

/// 1 回の RESTART が開く時代。同じ ID の末尾の時代が現在の時代。
#[derive(Debug)]
struct Epoch {
    sequence_id: u64,
    /// テナント → 現在値。RESTART は全テナントの状態行を消すため、時代の開始時は空（状態行→定義の
    /// `restart_value` の順に種を取る）。
    cursors: HashMap<String, CursorValue>,
}

/// 現在の時代の問い合わせ結果。
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum TxnCursor {
    /// この Tx で RESTART していない（共有メモリの現在値を使う）。
    NotRestarted,
    /// RESTART 済み。`Some` はこの Tx で払い出し・`setval` 済みの現在値、`None` は未払い出し。
    Restarted(Option<CursorValue>),
}

/// Tx 専用カーソルの置き場の超過（`54000` へ写像される）。
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct TooManyCursors;

/// RESTART した SEQUENCE の時代の列（write txn 単位）。
#[derive(Debug, Default)]
pub(crate) struct SequenceRestarts {
    epochs: Vec<Epoch>,
    /// 全時代のカーソル総数（上限検査用）。
    cursor_total: usize,
}

impl SequenceRestarts {
    /// `sequence_id` の新しい時代を開く（`ALTER SEQUENCE ... RESTART` の直後。以前の時代のカーソルは使わない）。
    pub(crate) fn begin_epoch(&mut self, sequence_id: u64) {
        self.epochs.push(Epoch {
            sequence_id,
            cursors: HashMap::new(),
        });
    }

    /// 現在の水位（時代の個数）。`SAVEPOINT` が控える。
    pub(crate) fn mark(&self) -> usize {
        self.epochs.len()
    }

    /// `mark` より後に開いた時代を捨てる（`ROLLBACK TO`）。残った時代のカーソルは戻さない。
    pub(crate) fn rollback_to(&mut self, mark: usize) {
        if self.epochs.len() > mark {
            self.epochs.truncate(mark);
            self.cursor_total = self.epochs.iter().map(|e| e.cursors.len()).sum();
        }
    }

    /// `(tenant, sequence_id)` の現在の時代の状態。同じ ID の末尾の時代を見る。
    pub(crate) fn lookup(&self, tenant: &str, sequence_id: u64) -> TxnCursor {
        match self
            .epochs
            .iter()
            .rev()
            .find(|e| e.sequence_id == sequence_id)
        {
            None => TxnCursor::NotRestarted,
            Some(e) => TxnCursor::Restarted(e.cursors.get(tenant).copied()),
        }
    }

    /// 現在の時代へカーソルを書く。RESTART 済みでなければ `Ok(false)`（何もしない）。総数が上限なら
    /// [`TooManyCursors`]（新しいキーを足すときだけ。既存のキーの更新は常に通る）。
    pub(crate) fn set(
        &mut self,
        tenant: &str,
        sequence_id: u64,
        value: CursorValue,
    ) -> Result<bool, TooManyCursors> {
        let total = self.cursor_total;
        let Some(e) = self
            .epochs
            .iter_mut()
            .rev()
            .find(|e| e.sequence_id == sequence_id)
        else {
            return Ok(false);
        };
        if let Some(slot) = e.cursors.get_mut(tenant) {
            *slot = value;
            return Ok(true);
        }
        if total >= MAX_TXN_CURSORS {
            return Err(TooManyCursors);
        }
        e.cursors.insert(tenant.to_string(), value);
        self.cursor_total += 1;
        Ok(true)
    }

    /// RESTART した内部 ID の一覧（重複なし・初出順）。COMMIT 成功後に採番器のメモリを捨てる対象。
    pub(crate) fn restarted_ids(&self) -> Vec<u64> {
        let mut ids: Vec<u64> = Vec::new();
        for e in &self.epochs {
            if !ids.contains(&e.sequence_id) {
                ids.push(e.sequence_id);
            }
        }
        ids
    }

    /// 現在の時代ごとの `(tenant, sequence_id, 現在値)`。COMMIT 前に永続の状態行へ書き戻す対象
    /// （`ROLLBACK TO` で状態行だけが戻ったものを含む）。
    pub(crate) fn current_cursors(&self) -> Vec<(String, u64, CursorValue)> {
        let mut out = Vec::new();
        for (i, e) in self.epochs.iter().enumerate() {
            let superseded = self.epochs[i + 1..]
                .iter()
                .any(|later| later.sequence_id == e.sequence_id);
            if superseded {
                continue;
            }
            for (tenant, v) in &e.cursors {
                out.push((tenant.clone(), e.sequence_id, *v));
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn newest_epoch_of_the_same_id_wins() {
        let mut r = SequenceRestarts::default();
        assert_eq!(r.lookup("a", 1), TxnCursor::NotRestarted);
        r.begin_epoch(1);
        assert_eq!(r.lookup("a", 1), TxnCursor::Restarted(None));
        assert_eq!(r.set("a", 1, (5, true)), Ok(true));
        assert_eq!(r.lookup("a", 1), TxnCursor::Restarted(Some((5, true))));
        r.begin_epoch(1);
        assert_eq!(r.lookup("a", 1), TxnCursor::Restarted(None));
        assert_eq!(r.restarted_ids(), vec![1]);
    }

    #[test]
    fn set_on_an_unrestarted_id_is_a_noop() {
        let mut r = SequenceRestarts::default();
        assert_eq!(r.set("a", 9, (1, true)), Ok(false));
        assert_eq!(r.lookup("a", 9), TxnCursor::NotRestarted);
    }

    #[test]
    fn rollback_truncates_epochs_but_keeps_surviving_cursors() {
        let mut r = SequenceRestarts::default();
        r.begin_epoch(1);
        assert_eq!(r.set("a", 1, (1, true)), Ok(true));
        let mark = r.mark();
        assert_eq!(r.set("a", 1, (2, true)), Ok(true));
        r.begin_epoch(1);
        assert_eq!(r.set("a", 1, (1, true)), Ok(true));
        r.rollback_to(mark);
        // 残った時代のカーソルは戻さない（RESTART 後の採番は savepoint で戻らない）。
        assert_eq!(r.lookup("a", 1), TxnCursor::Restarted(Some((2, true))));
        r.rollback_to(0);
        assert_eq!(r.lookup("a", 1), TxnCursor::NotRestarted);
        assert!(r.restarted_ids().is_empty());
    }

    #[test]
    fn cursors_are_per_tenant() {
        let mut r = SequenceRestarts::default();
        r.begin_epoch(1);
        assert_eq!(r.set("alice", 1, (3, true)), Ok(true));
        assert_eq!(r.lookup("bob", 1), TxnCursor::Restarted(None));
        assert_eq!(r.lookup("alice", 1), TxnCursor::Restarted(Some((3, true))));
    }

    #[test]
    fn current_cursors_skip_superseded_epochs() {
        let mut r = SequenceRestarts::default();
        r.begin_epoch(1);
        assert_eq!(r.set("a", 1, (7, true)), Ok(true));
        r.begin_epoch(2);
        assert_eq!(r.set("a", 2, (4, false)), Ok(true));
        r.begin_epoch(1);
        let cur = r.current_cursors();
        assert_eq!(cur, vec![("a".to_string(), 2, (4, false))]);
        assert_eq!(r.restarted_ids(), vec![1, 2]);
    }

    #[test]
    fn total_is_capped_for_new_keys_only() {
        let mut r = SequenceRestarts::default();
        r.begin_epoch(1);
        assert_eq!(r.set("a", 1, (1, true)), Ok(true));
        r.cursor_total = MAX_TXN_CURSORS;
        assert_eq!(r.set("b", 1, (1, true)), Err(TooManyCursors));
        assert_eq!(r.set("a", 1, (2, true)), Ok(true));
    }
}
