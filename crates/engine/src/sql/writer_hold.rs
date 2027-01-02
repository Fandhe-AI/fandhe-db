//! 書き込みの占有を持つ間だけ、トランザクションの時間の上限を外から読めるようにする窓（Issue #4714）。
//!
//! 占有は、書き込みロックを持つ状態の全部を指す（書き込みをした明示・暗黙のトランザクション、
//! 行ロックだけを持つ区間、`ROLLBACK TO` で戻れる失敗の後）。一時表は接続ごとなので含まない。

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

/// [`super::transaction::SessionTransaction::writer_hold`] が返す、読み取り専用の窓。
///
/// 元のトランザクションを借用しないので、実行の外（応答の送信など）から今の状態を読める。
#[derive(Debug, Clone, Default)]
pub struct WriterHold(Arc<Mutex<Current>>);

#[derive(Debug, Default)]
struct Current {
    /// 最後に作った印の番号。
    mark: u64,
    until: Option<Instant>,
}

impl WriterHold {
    /// 占有を持つ間の、トランザクションの時間の上限の時刻。
    ///
    /// 占有を持っていないときと、上限が時刻で表せないほど長い（過ぎることが無い）ときは `None`。
    pub fn deadline(&self) -> Option<Instant> {
        self.current().until
    }

    fn current(&self) -> MutexGuard<'_, Current> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// 占有を取った。返す印を捨てるか次の印を作るまで、窓に `until` を見せる。
    pub(crate) fn mark(&self, until: Option<Instant>) -> WriterHoldMark {
        let mut current = self.current();
        current.mark = current.mark.wrapping_add(1);
        current.until = until;
        WriterHoldMark {
            hold: self.clone(),
            mark: current.mark,
        }
    }
}

/// 占有を持っている印。書き込みトランザクションと同じ寿命で持つ。
///
/// 捨てたときに窓を戻すのは、自分が最後の印のときだけ（後から作った印の期限を消さない）。
#[derive(Debug)]
pub(crate) struct WriterHoldMark {
    hold: WriterHold,
    mark: u64,
}

impl Drop for WriterHoldMark {
    fn drop(&mut self) {
        let mut current = self.hold.current();
        if current.mark == self.mark {
            current.until = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// 古い印を捨てても、新しい印の期限は残る。
    #[test]
    fn dropping_an_older_mark_keeps_the_newer_deadline() {
        let hold = WriterHold::default();
        let first = Instant::now();
        let second = first + Duration::from_secs(1);
        let mut slot = Some(hold.mark(Some(first)));
        assert_eq!(hold.deadline(), Some(first));
        // 置き換えでは、新しい印を作った後に古い印が捨てられる。
        slot.replace(hold.mark(Some(second)));
        assert_eq!(hold.deadline(), Some(second));
        drop(slot);
        assert_eq!(hold.deadline(), None);
    }
}
