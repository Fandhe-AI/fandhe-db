//! 待受のループの失敗の扱い（Issue #4657）。SQL wire（[`crate::server`]）と HTTP
//! （[`crate::http::listener`]）の accept ループが、accept のエラーと接続ごとのスレッドの
//! 生成失敗に共通で使う。
//!
//! 連続する失敗は最初の 1 件だけを記録し、次の成功で件数を 1 行にまとめる（同じ行を出し続け
//! ない）。失敗の後には [`crate::limits::ACCEPT_FAILURE_BACKOFF`] の待ちを呼び出し側が置く。
//! 記録は固定文言と OS のエラーだけで、接続元・利用者・テナントの情報を含めない。

/// 1 種類の失敗の連続回数。
pub(crate) struct FailureStreak {
    what: &'static str,
    count: u64,
}

impl FailureStreak {
    pub(crate) const fn new(what: &'static str) -> Self {
        Self { what, count: 0 }
    }

    /// 失敗を数える。記録する行がある場合（連続の 1 件目）だけ返す。
    #[must_use]
    pub(crate) fn failed(&mut self, error: &std::io::Error) -> Option<String> {
        self.count = self.count.saturating_add(1);
        (self.count == 1).then(|| format!("wire-server: {}: {error}", self.what))
    }

    /// 成功を記録する。記録を省いた失敗があった場合だけ、まとめの行を返す。
    #[must_use]
    pub(crate) fn succeeded(&mut self) -> Option<String> {
        let count = std::mem::take(&mut self.count);
        (count > 1).then(|| {
            format!(
                "wire-server: {}: recovered after {count} failures",
                self.what
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 連続する失敗の記録は 1 件目と復帰時のまとめだけになる。
    #[test]
    fn logs_only_the_first_failure_and_a_recovery_summary() {
        let mut streak = FailureStreak::new("accept error");
        let error = std::io::Error::other("injected");
        assert_eq!(streak.succeeded(), None);
        assert_eq!(
            streak.failed(&error).as_deref(),
            Some("wire-server: accept error: injected")
        );
        assert_eq!(streak.failed(&error), None);
        assert_eq!(streak.failed(&error), None);
        assert_eq!(
            streak.succeeded().as_deref(),
            Some("wire-server: accept error: recovered after 3 failures")
        );
        // 1 件だけの失敗はまとめを出さず、次の失敗はまた記録する。
        assert!(streak.failed(&error).is_some());
        assert_eq!(streak.succeeded(), None);
    }
}
