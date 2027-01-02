//! SQL の接続の受信に掛ける絶対時刻の期限。
//!
//! 期限はスレッドローカルに置く（1 接続 1 スレッド）。受信経路の一番下の
//! [`crate::liveness::SideBufTcp`] がソケットを読むたびに確かめるので、平文でも TLS でも、
//! 1 回の `read` は期限を越えて待たない。

use std::cell::Cell;
use std::marker::PhantomData;
use std::time::{Duration, Instant};

thread_local! {
    /// いまの 1 回の読み取り（または次の 1 通の待ち・切る前の読み捨て）の期限。
    static FRAME: Cell<Option<Instant>> = const { Cell::new(None) };
    /// 認証の完了までの期限。1 通ごとの期限とは別に持つ。
    static AUTH: Cell<Option<Instant>> = const { Cell::new(None) };
}

/// [`FRAME`] の期限を張るガード。外側の期限が残っていれば早いほうにし、drop で直前の値へ戻す。
#[must_use]
pub(crate) struct FrameDeadlineGuard {
    previous: Option<Instant>,
    /// 張ったスレッドでだけ drop させる（`!Send`）。
    _not_send: PhantomData<*const ()>,
}

impl FrameDeadlineGuard {
    pub(crate) fn set(deadline: Instant) -> Self {
        Self {
            previous: FRAME.with(|d| {
                let outer = d.get();
                d.replace(earlier(outer, Some(deadline)))
            }),
            _not_send: PhantomData,
        }
    }
}

impl Drop for FrameDeadlineGuard {
    fn drop(&mut self) {
        FRAME.with(|d| d.set(self.previous));
    }
}

/// [`AUTH`] の期限を張るガード。接続の受付で張り、最初の `ReadyForQuery` を送ったら drop する。
#[must_use]
pub(crate) struct AuthDeadlineGuard {
    deadline: Instant,
    previous: Option<Instant>,
    /// 張ったスレッドでだけ drop させる（`!Send`）。
    _not_send: PhantomData<*const ()>,
}

impl AuthDeadlineGuard {
    pub(crate) fn set(deadline: Instant) -> Self {
        Self {
            deadline,
            previous: AUTH.with(|d| d.replace(Some(deadline))),
            _not_send: PhantomData,
        }
    }

    /// 期限までの残り。過ぎていれば 0。
    pub(crate) fn remaining(&self) -> Duration {
        self.deadline.saturating_duration_since(Instant::now())
    }
}

impl Drop for AuthDeadlineGuard {
    fn drop(&mut self) {
        AUTH.with(|d| d.set(self.previous));
    }
}

/// ソケットの読み取りが守る期限（1 通の期限と認証の期限の早いほう）。
pub(crate) fn effective() -> Option<Instant> {
    earlier(FRAME.with(Cell::get), AUTH.with(Cell::get))
}

/// 2 つの期限の早いほう。片方だけならその値。
fn earlier(a: Option<Instant>, b: Option<Instant>) -> Option<Instant> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.min(y)),
        (x, y) => x.or(y),
    }
}

/// `read` が [`effective`] の期限を越えて待たないストリームの印。
///
/// SQL の接続の処理の入口は、この印を持つ型だけを受け取る（生の `TcpStream` は渡せない）。
/// 包む型は、内側も印を持つときだけ実装する。
pub(crate) trait DeadlineBound {}

impl DeadlineBound for crate::liveness::SideBufTcp {}
impl<S: DeadlineBound> DeadlineBound for crate::tls::stream::TlsStream<S> {}

#[cfg(test)]
mod tests {
    use super::*;
    /// ガードは直前の値へ戻し、外側の期限を延ばさない。
    #[test]
    fn frame_guard_restores_the_outer_deadline() {
        let first = Instant::now() + Duration::from_secs(10);
        let second = first + Duration::from_secs(10);
        assert_eq!(effective(), None);
        let outer = FrameDeadlineGuard::set(second);
        {
            let _inner = FrameDeadlineGuard::set(first);
            assert_eq!(effective(), Some(first));
        }
        assert_eq!(effective(), Some(second));
        {
            // 外側より遅い期限は、外側の期限を延ばさない。
            let _later = FrameDeadlineGuard::set(second + Duration::from_secs(10));
            assert_eq!(effective(), Some(second));
        }
        drop(outer);
        assert_eq!(effective(), None);
    }

    /// 認証の期限は 1 通の期限と早いほうが効き、1 通の期限が外れても残る。
    #[test]
    fn auth_deadline_combines_with_the_frame_deadline() {
        let early = Instant::now() + Duration::from_secs(10);
        let late = early + Duration::from_secs(10);
        let auth = AuthDeadlineGuard::set(early);
        {
            let _frame = FrameDeadlineGuard::set(late);
            assert_eq!(effective(), Some(early));
        }
        assert_eq!(effective(), Some(early));
        drop(auth);
        assert_eq!(effective(), None);
    }
}
