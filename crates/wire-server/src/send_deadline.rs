//! SQL の接続の送信に掛ける期限。書き込みの占有を持つ間だけ、トランザクションの時間の上限になる。
//!
//! 接続のスレッドに engine の窓（[`WriterHold`]）を置き、送信経路の一番下の
//! [`crate::liveness::SideBufTcp`] がソケットへ書くたびに読む。占有を取る・放すたびに窓が変わるので、
//! 応答を書く側は期限を意識しない。

use std::cell::RefCell;
use std::marker::PhantomData;
use std::time::Instant;

use engine::sql::writer_hold::WriterHold;

thread_local! {
    static HOLD: RefCell<Option<WriterHold>> = const { RefCell::new(None) };
}

/// 接続のトランザクションの窓を置くガード。drop で外す。
#[must_use]
pub(crate) struct SendDeadlineGuard {
    previous: Option<WriterHold>,
    /// 置いたスレッドでだけ drop させる（`!Send`）。
    _not_send: PhantomData<*const ()>,
}

impl SendDeadlineGuard {
    pub(crate) fn install(hold: WriterHold) -> Self {
        Self {
            previous: HOLD.with(|h| h.borrow_mut().replace(hold)),
            _not_send: PhantomData,
        }
    }
}

impl Drop for SendDeadlineGuard {
    fn drop(&mut self) {
        let previous = self.previous.take();
        HOLD.with(|h| *h.borrow_mut() = previous);
    }
}

/// いまの送信の期限。占有を持っていなければ `None`。
pub(crate) fn deadline() -> Option<Instant> {
    #[cfg(test)]
    if let Some(until) = FIXED.with(std::cell::Cell::get) {
        return Some(until);
    }
    HOLD.with(|h| h.borrow().as_ref().and_then(WriterHold::deadline))
}

#[cfg(test)]
thread_local! {
    static FIXED: std::cell::Cell<Option<Instant>> = const { std::cell::Cell::new(None) };
}

/// 試験が、トランザクションなしで期限を `until` にする。返り値を捨てると戻る。
#[cfg(test)]
pub(crate) fn fix_for_test(until: Instant) -> impl Drop {
    struct Unfix;
    impl Drop for Unfix {
        fn drop(&mut self) {
            FIXED.with(|f| f.set(None));
        }
    }
    FIXED.with(|f| f.set(Some(until)));
    Unfix
}
