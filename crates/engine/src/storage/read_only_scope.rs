//! 読み取り専用の文の区間（SQL-38・Issue #4627）。
//!
//! 文の種類で決まる拒否は `core.rs` の `read_only_permits` が行う。本モジュールはその下の安全網で、区間に
//! 入ったのと同じスレッドが `Storage` の 3 つの入口（`begin_write_txn`・`begin_explicit_write_txn_nowait`・
//! `begin_partitioned_chunk_txn`）を通るときだけ writer を拒否する。別スレッドの処理・複製の適用・一時表専用の
//! DB・redb を直接開く経路は対象外。値は `SHOW transaction_read_only` も参照する。

use std::cell::Cell;
use std::fmt;
use std::marker::PhantomData;

use super::StorageError;
use crate::sql::allowlist::SqlSurfaceError;

/// 安全網が writer を拒否した印。公開の `StorageError` に variant を足さず、`Backend` の `io::Error` の中身と
/// して運ぶ。SQL 表層へは [`StatementModeScope::finish`] が `25006` として返し、この型は外へ出ない。
#[derive(Debug)]
struct WriterRefused;

impl fmt::Display for WriterRefused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "write transaction refused in a read-only statement")
    }
}

impl std::error::Error for WriterRefused {}

#[derive(Clone, Copy)]
struct Frame {
    read_only: bool,
    /// 区間の中で writer の取得を拒否したか。
    refused: bool,
}

thread_local! {
    static CURRENT: Cell<Option<Frame>> = const { Cell::new(None) };
}

/// 1 文の区間。drop で外側の区間へ戻す。
#[must_use]
pub(crate) struct StatementModeScope {
    prev: Option<Frame>,
    /// スレッドを跨いで drop させない。
    _not_send: PhantomData<*const ()>,
}

impl StatementModeScope {
    pub(crate) fn enter(read_only: bool) -> Self {
        let frame = Frame {
            read_only,
            refused: false,
        };
        Self {
            prev: CURRENT.replace(Some(frame)),
            _not_send: PhantomData,
        }
    }

    /// 文の結果を確定する。区間の中で writer を拒否していたら、文の成否によらず `25006` にする
    /// （書けなかった文を成功に見せない）。
    pub(crate) fn finish<T>(
        self,
        result: Result<T, SqlSurfaceError>,
    ) -> Result<T, SqlSurfaceError> {
        if CURRENT.get().is_some_and(|f| f.refused) {
            return Err(SqlSurfaceError::ReadOnlySqlTransaction);
        }
        result
    }
}

impl Drop for StatementModeScope {
    fn drop(&mut self) {
        CURRENT.set(self.prev);
    }
}

/// 実行中の文が読み取り専用か（区間の外は `None`）。
pub(crate) fn current() -> Option<bool> {
    CURRENT.get().map(|f| f.read_only)
}

/// 読み取り専用の区間の中なら、拒否を記録してエラーを返す。writer の生成点がゲートを待つ前に呼ぶ。
pub(super) fn check_writer() -> Result<(), StorageError> {
    match CURRENT.get() {
        Some(f) if f.read_only => {
            CURRENT.set(Some(Frame { refused: true, ..f }));
            let marker = std::io::Error::new(std::io::ErrorKind::PermissionDenied, WriterRefused);
            Err(StorageError::Backend(redb::Error::Io(marker)))
        }
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn is_refusal<T>(result: Result<T, StorageError>) -> bool {
        matches!(result, Err(StorageError::Backend(redb::Error::Io(e)))
            if e.get_ref().is_some_and(|inner| inner.is::<WriterRefused>()))
    }

    #[test]
    fn a_refused_writer_turns_the_statement_into_25006() {
        assert!(check_writer().is_ok());
        let outer = StatementModeScope::enter(false);
        assert!(check_writer().is_ok());
        {
            let inner = StatementModeScope::enter(true);
            assert_eq!(current(), Some(true));
            assert!(is_refusal(check_writer()));
            let code = inner.finish(Ok(())).map_err(|e| e.wire_code().to_string());
            assert_eq!(code, Err("25006".to_string()));
        }
        assert_eq!(current(), Some(false));
        assert!(outer.finish(Ok(())).is_ok());
        assert_eq!(current(), None);
    }

    #[test]
    fn the_persistent_writer_is_refused_and_the_temporary_one_is_not() {
        let path = crate::test_util::temp_db::unique_db_path("read-only-scope");
        let _guard = crate::test_util::temp_db::CleanupGuard(path.clone());
        let storage = crate::storage::Storage::open(&path).expect("open");
        let temp = crate::storage::Storage::open_with_backend(
            redb::backends::InMemoryBackend::new(),
            1 << 20,
        )
        .expect("open temp");
        let scope = StatementModeScope::enter(true);
        assert!(temp.begin_write_txn().is_ok());
        assert!(is_refusal(storage.begin_write_txn()));
        assert!(is_refusal(storage.begin_explicit_write_txn_nowait()));
        assert!(is_refusal(storage.begin_partitioned_chunk_txn(
            crate::sql::privilege_gate::writer_recheck::ChunkRole::Internal
        )));
        drop(scope);
        assert_eq!(storage.write_txn_creations(), 0);
        assert!(storage.begin_write_txn().is_ok());
    }
}
