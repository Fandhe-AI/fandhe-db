//! 書き込みの占有を持つ Tx の時間の上限（Issue #4661。設計記録: `docs/design/explicit-transaction.md`）。
//!
//! `SessionTransaction::with_duration_limit` が文の実行の前後に張り、[`crate::interrupt::check`] 系の確認点が見る。
//! 文の期限（[`super::DeadlineScope`]）とは別に持ち、両方を過ぎていれば Tx の上限を優先する。
//!
//! - 効くのは占有を持つ間だけ。占有を持たない Tx の文は、上限を過ぎても最後まで動く
//! - 占有を文の途中で取ったら、取得の成功の 1 か所（`SessionTransaction::acquire_writer`）が [`arm`] を呼ぶ

use super::{clock_now, CHECK_STRIDE};
use std::cell::Cell;
use std::marker::PhantomData;
use std::rc::Rc;
use std::time::Instant;

#[derive(Clone, Copy)]
struct Slot {
    at: Option<Instant>,
    /// 次に時計を読むまでの残り確認回数。
    countdown: u32,
    /// 一度過ぎたら、以降の確認も失敗させる。
    fired: bool,
}

const EMPTY: Slot = Slot {
    at: None,
    countdown: 0,
    fired: false,
};

thread_local! {
    static SLOT: Cell<Slot> = const { Cell::new(EMPTY) };
    /// 占有を持つか。行ごとの確認は、偽ならこれだけを読む。
    static ARMED: Cell<bool> = const { Cell::new(false) };
}

/// [`install`] が返すガード。drop で上限を外す。
#[must_use = "dropping the guard immediately removes the transaction deadline"]
pub(crate) struct TxnDeadlineGuard {
    owner: bool,
    /// スレッドローカルを操作するため、別スレッドへ移せないようにする。
    _not_send: PhantomData<Rc<()>>,
}

impl Drop for TxnDeadlineGuard {
    fn drop(&mut self) {
        if self.owner {
            // panic 中の drop でも二重 panic を起こさないよう `try_with` を使う。
            let _ = SLOT.try_with(|c| c.set(EMPTY));
            let _ = ARMED.try_with(|c| c.set(false));
        }
    }
}

/// Tx の上限の時刻を張る。`holds_writer` が偽なら、[`arm`] までは効かない。
/// 同じ Tx の外側の文が張っていれば何もしない（文の途中で取った占有を、入れ子の終わりで忘れない）。
pub(crate) fn install(at: Instant, holds_writer: bool) -> TxnDeadlineGuard {
    let owner = SLOT.with(Cell::get).at.is_none();
    if owner {
        SLOT.with(|c| {
            c.set(Slot {
                at: Some(at),
                ..EMPTY
            })
        });
        ARMED.with(|c| c.set(holds_writer));
    }
    TxnDeadlineGuard {
        owner,
        _not_send: PhantomData,
    }
}

/// 占有を取ったので、張ってある上限をここから効かせる。張っていなければ何もしない。`at` は取得の後の上限の時刻で、
/// 占有を待った分を起点に足した Tx は、張ったときより後ろになる（Issue #4675）。
pub(crate) fn arm(at: Option<Instant>) {
    let mut slot = SLOT.with(Cell::get);
    if slot.at.is_some() {
        if at.is_some() {
            slot.at = at;
            SLOT.with(|c| c.set(slot));
        }
        ARMED.with(|c| c.set(true));
    }
}

/// Tx の外の commit（一意キー索引の作り直し）を、上限を外して実行する。占有を放した後の区間の中から呼ばれうる。
pub(crate) fn exempt<R>(f: impl FnOnce() -> R) -> R {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            let _ = ARMED.try_with(|c| c.set(self.0));
        }
    }
    let _restore = Restore(ARMED.with(|c| c.replace(false)));
    f()
}

/// 占有を持つ Tx の上限まであと使える時間。効いていなければ `None`。
pub(crate) fn remaining_at(now: Instant) -> Option<std::time::Duration> {
    if !ARMED.with(Cell::get) {
        return None;
    }
    SLOT.with(Cell::get)
        .at
        .map(|at| at.saturating_duration_since(now))
}

/// 確認点の本体。`force` が偽なら [`CHECK_STRIDE`] 回に 1 回だけ時計を読む。
pub(super) fn is_expired(force: bool) -> bool {
    if !ARMED.with(Cell::get) {
        return false;
    }
    SLOT.with(|c| {
        let mut s = c.get();
        let Some(at) = s.at else {
            return false;
        };
        if s.fired {
            return true;
        }
        if !force && s.countdown > 0 {
            s.countdown -= 1;
            c.set(s);
            return false;
        }
        s.countdown = CHECK_STRIDE - 1;
        s.fired = clock_now() >= at;
        c.set(s);
        s.fired
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::interrupt::{
        advance_clock, check, check_now, check_now_at, check_now_reason, check_reason, clock_reads,
        schedule_clock_jump, DeadlineScope, InterruptReason, StatementDeadline,
    };
    use std::time::Duration;

    const LIMIT: Duration = Duration::from_secs(60);

    fn soon() -> Instant {
        Instant::now() + LIMIT
    }

    #[test]
    fn it_only_applies_while_the_writer_is_held() {
        let guard = install(soon(), false);
        let _late = advance_clock(LIMIT * 2);
        let reads = clock_reads();
        assert!(check_now().is_ok());
        assert_eq!(clock_reads(), reads, "no clock read without the writer");
        arm(None);
        assert_eq!(check_now_reason(), Err(InterruptReason::TransactionTimeout));
        assert!(exempt(check_now).is_ok());
        assert!(check().is_err(), "the expiry is latched");
        drop(guard);
        assert!(check_now().is_ok());
        arm(None);
        assert!(check_now().is_ok(), "nothing to arm");
    }

    /// 入れ子の文が取った占有は、その文が終わった後も外側の文に効く。
    #[test]
    fn a_writer_taken_in_a_nested_statement_counts_for_the_outer_one() {
        let _outer = install(soon(), false);
        {
            let _inner = install(soon(), false);
            arm(None);
        }
        let _late = advance_clock(LIMIT * 2);
        assert!(check_now().is_err());
    }

    /// 両方の期限を過ぎていれば、確認の間引きの位置によらず Tx の上限を返す。
    #[test]
    fn the_transaction_limit_wins_over_the_statement_deadline() {
        let _txn = install(soon(), true);
        assert!(check().is_ok());
        let _statement = DeadlineScope::install(StatementDeadline::at(soon()));
        let _late = advance_clock(LIMIT * 2);
        let error = check().expect_err("both are over");
        assert_eq!(error.wire_code(), "54000");
        assert_eq!(
            error.to_string(),
            crate::sql::transaction::transaction_limit_exceeded_error().to_string()
        );
        assert_eq!(check_now_reason(), Err(InterruptReason::TransactionTimeout));
    }

    /// 2 つの期限を読む間に両方が過ぎても、どの確認点も同じ理由を返す。
    #[test]
    fn every_check_point_agrees_when_both_expire_between_the_two_reads() {
        type Point = fn() -> Result<(), InterruptReason>;
        let points: [(&str, Point); 3] = [
            ("check", check_reason),
            ("check_now", || check_now_at("both")),
            ("check_now_reason", check_now_reason),
        ];
        for (name, point) in points {
            // 時計を読む前・2 つの読み取りの間・読み終えた後に進める。
            let answers = [0, 1, 2].map(|reads| {
                let _txn = install(soon(), true);
                let _statement = DeadlineScope::install(StatementDeadline::at(soon()));
                let _jump = schedule_clock_jump(reads, LIMIT * 2);
                point()
            });
            let over = Err(InterruptReason::TransactionTimeout);
            assert_eq!(answers, [over, over, Ok(())], "{name}");
            // 文の期限だけが過ぎたときは、見直しても文の期限のまま。
            let _txn = install(soon() + LIMIT * 9, true);
            let _statement = DeadlineScope::install(StatementDeadline::at(soon()));
            let _jump = schedule_clock_jump(1, LIMIT * 2);
            assert_eq!(point(), Err(InterruptReason::StatementTimeout), "{name}");
        }
    }
}
