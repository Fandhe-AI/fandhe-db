//! カタログ書き込みの「単独 commit」と「呼び出し元 Tx への相乗り」を 1 つの本体で表す小さな入口
//! （SQL-80・SQL-31・Issue #3316。設計記録: `docs/design/explicit-transaction.md`）。
//!
//! 役割: ポリシー・行セキュリティ・トリガ・権限・ロール等の `Storage::*` の本体は、従来「自前の write txn を
//! 開く → 検証・書き込み・世代の bump → commit」を 1 関数で行っていた。明示 Tx 内の DDL では同じ本体を
//! Tx の共有 write txn の上で実行し、commit を COMMIT まで遅らせる必要がある。本入口は第 2 の実装を作らず、
//! 本体を `FnOnce(&WriteTransaction)` として 1 つだけ持たせる。呼び出し元は `sql/*_ddl.rs`（autocommit は
//! `None`、`core/txn_security_ddl.rs` の明示 Tx は共有 write txn の `Some`）。
//!
//! 契約: `None` のとき本体が `changed == false`（no-op）を返したら commit せず write txn を破棄する
//! （従来の autocommit の挙動と同じ）。`Some` のとき commit も abort もしない（Tx の COMMIT／ROLLBACK が行う）。
//!
//! 占有の前の判定（SQL-40・RLS-12 のポインタ。Issue #4675。設計記録: `docs/design/privilege-check-paths.md`）:
//! 所有者・付与権限のように、書き込む本体の中でしか判定しない文は、本体を [`Storage::run_catalog_stage`] に載せる。
//! 本体は読みを [`CatalogStage`] から行い、最初の書き込みの直前で [`CatalogStage::writer`] を呼ぶ。同じ本体を
//! [`Preflight`]（確定済みスナップショット）でも走らせられるので、占有の前後の判定が別々の実装に分かれない。

use super::{convert_storage_error, CatalogError};
use crate::storage::read_source::{ReadSource, WriteTxnReadTable};
use crate::storage::writer_use::WriterUse;
use crate::storage::Storage;
use redb::{Key, ReadableTable, ReadableTableMetadata, TableDefinition, TableError, Value};
use std::borrow::Borrow;
use std::cell::Cell;
use std::ops::RangeBounds;

/// カタログを書く本体の実行先。
#[derive(Clone, Copy)]
pub(crate) enum CatalogTarget<'a> {
    /// 自前の write txn を開き、変更があれば commit する（autocommit）。
    Own,
    /// 明示・暗黙 Tx の共有 write txn（commit しない）。
    Shared(&'a redb::WriteTransaction),
    /// 占有を取らない事前判定。最初の書き込みの手前で止まる。
    Preflight(&'a Preflight),
}

/// 占有を取る前の判定に使う、最新の確定済みスナップショット。
///
/// 本体が書き込みへ達したら [`Self::run`] は `Ok(None)`（この判定では拒否しない）を返す。許可の根拠には使わない:
/// 呼び出し元は占有を取ってから同じ本体をもう一度走らせる。
pub(crate) struct Preflight {
    read_txn: redb::ReadTransaction,
    reached_write: Cell<bool>,
    /// 事前判定の読みを Tx の読み取り集合（SQL-80。占有を取るときの `40001` の判定）へ入れない。Tx のスナップショットでは
    /// なく最新の状態を読むためで、本体が占有の後に同じ読みをもう一度行う。
    _read_set: crate::sql::read_set::SuspendGuard,
}

impl Preflight {
    pub(crate) fn new(read_txn: redb::ReadTransaction) -> Self {
        Self {
            read_txn,
            reached_write: Cell::new(false),
            _read_set: crate::sql::read_set::SuspendGuard::enter(),
        }
    }

    pub(crate) fn read_txn(&self) -> &redb::ReadTransaction {
        &self.read_txn
    }

    /// `body` を事前判定として走らせる。`Err` は占有の後でも同じ拒否、`Ok(Some)` は何も書かずに終わる成功、
    /// `Ok(None)` は書き込みが要る（占有を取って本番の本体へ進む）。
    pub(crate) fn run<T, E>(
        &self,
        body: impl FnOnce(CatalogTarget<'_>) -> Result<T, E>,
    ) -> Result<Option<T>, E> {
        self.reached_write.set(false);
        let result = body(CatalogTarget::Preflight(self));
        if self.reached_write.get() {
            // `result` は `CatalogStage::writer` が本体を止めたときの値で、意味を持たない。
            return Ok(None);
        }
        result.map(Some)
    }
}

/// [`Storage::run_catalog_stage`] が本体へ渡す入力源。読みは [`ReadSource`] として行い、書くときだけ
/// [`Self::writer`] で write txn を取り出す。
pub(crate) enum CatalogStage<'a> {
    Write(&'a redb::WriteTransaction),
    Preflight(&'a Preflight),
}

impl<'a> CatalogStage<'a> {
    /// 書き込み先の write txn。最初の書き込みの直前で呼ぶ。事前判定では必ず `Err` で、本体はそこで終わる
    /// （事前判定の側から書き込みへ進む経路は無い）。`Err` の中身は [`Preflight::run`] が捨てる。
    pub(crate) fn writer(&self) -> super::Result<&'a redb::WriteTransaction> {
        match self {
            Self::Write(w) => Ok(w),
            Self::Preflight(p) => {
                p.reached_write.set(true);
                Err(CatalogError::Invalid(
                    "catalog write is not available before the writer is acquired".to_string(),
                ))
            }
        }
    }

    /// 占有を取らない事前判定か。
    pub(crate) fn is_preflight(&self) -> bool {
        matches!(self, Self::Preflight(_))
    }
}

/// [`CatalogStage`] から開いた読み取り専用の表。
pub(crate) enum StageTable<'s, K: Key + 'static, V: Value + 'static> {
    Write(WriteTxnReadTable<'s, K, V>),
    Read(redb::ReadOnlyTable<K, V>),
}

impl<K: Key + 'static, V: Value + 'static> ReadableTableMetadata for StageTable<'_, K, V> {
    fn stats(&self) -> Result<redb::TableStats, redb::StorageError> {
        match self {
            Self::Write(t) => t.stats(),
            Self::Read(t) => t.stats(),
        }
    }

    fn len(&self) -> Result<u64, redb::StorageError> {
        match self {
            Self::Write(t) => t.len(),
            Self::Read(t) => t.len(),
        }
    }
}

impl<K: Key + 'static, V: Value + 'static> ReadableTable<K, V> for StageTable<'_, K, V> {
    fn get<'a>(
        &self,
        key: impl Borrow<K::SelfType<'a>>,
    ) -> Result<Option<redb::AccessGuard<'_, V>>, redb::StorageError> {
        match self {
            Self::Write(t) => ReadableTable::get(t, key),
            Self::Read(t) => ReadableTable::get(t, key),
        }
    }

    fn range<'a, KR>(
        &self,
        range: impl RangeBounds<KR> + 'a,
    ) -> Result<redb::Range<'_, K, V>, redb::StorageError>
    where
        KR: Borrow<K::SelfType<'a>> + 'a,
    {
        match self {
            Self::Write(t) => ReadableTable::range(t, range),
            Self::Read(t) => ReadableTable::range(t, range),
        }
    }

    fn first(
        &self,
    ) -> Result<Option<(redb::AccessGuard<'_, K>, redb::AccessGuard<'_, V>)>, redb::StorageError>
    {
        match self {
            Self::Write(t) => ReadableTable::first(t),
            Self::Read(t) => ReadableTable::first(t),
        }
    }

    fn last(
        &self,
    ) -> Result<Option<(redb::AccessGuard<'_, K>, redb::AccessGuard<'_, V>)>, redb::StorageError>
    {
        match self {
            Self::Write(t) => ReadableTable::last(t),
            Self::Read(t) => ReadableTable::last(t),
        }
    }
}

impl ReadSource for CatalogStage<'_> {
    type Table<'s, K: Key + 'static, V: Value + 'static>
        = StageTable<'s, K, V>
    where
        Self: 's;

    fn open_table<'s, K: Key + 'static, V: Value + 'static>(
        &'s self,
        def: TableDefinition<'_, K, V>,
    ) -> Result<Self::Table<'s, K, V>, TableError> {
        match self {
            Self::Write(w) => ReadSource::open_table(*w, def).map(StageTable::Write),
            Self::Preflight(p) => p.read_txn.open_table(def).map(StageTable::Read),
        }
    }

    /// 世代キャッシュは使わせない（本体が占有の前後で同じ経路を通るようにする）。
    fn snapshot(&self) -> Option<&redb::ReadTransaction> {
        None
    }
}

impl Storage {
    /// `body` を `target` の共有 write txn の上で、または `target` が `None` なら自前の write txn で実行する。
    /// `body` は成功時に結果と「カタログを変えたか」を返す。
    pub(crate) fn run_catalog_write<T, E>(
        &self,
        target: Option<&redb::WriteTransaction>,
        body: impl FnOnce(&redb::WriteTransaction) -> Result<(T, bool), E>,
    ) -> Result<T, E>
    where
        E: From<CatalogError>,
    {
        if let Some(write_txn) = target {
            return body(write_txn).map(|(v, _)| v);
        }
        let write_txn = self
            .begin_write_txn_for(WriterUse::Statement)
            .map_err(|e| E::from(convert_storage_error(e)))?;
        let (value, changed) = body(&write_txn)?;
        if changed {
            crate::recovery::commit_boundary::commit(write_txn)
                .map_err(|e| E::from(convert_storage_error(e)))?;
        }
        Ok(value)
    }

    /// 占有を取らない事前判定のための、最新の確定済みスナップショットを開く。
    pub(crate) fn begin_preflight(&self) -> super::Result<Preflight> {
        use redb::ReadableDatabase;
        let read_txn = self
            .db()
            .begin_read()
            .map_err(crate::storage::StorageError::from)
            .map_err(convert_storage_error)?;
        Ok(Preflight::new(read_txn))
    }

    /// [`Self::run_catalog_write`] の、占有を取らない事前判定にも同じ本体を使える版（Issue #4675）。
    /// `body` は読みを `&CatalogStage` から行い、最初の書き込みの直前で [`CatalogStage::writer`] を呼ぶ。
    pub(crate) fn run_catalog_stage<T, E>(
        &self,
        target: CatalogTarget<'_>,
        body: impl FnOnce(&CatalogStage<'_>) -> Result<(T, bool), E>,
    ) -> Result<T, E>
    where
        E: From<CatalogError>,
    {
        match target {
            CatalogTarget::Own => {
                self.run_catalog_write(None, |write_txn| body(&CatalogStage::Write(write_txn)))
            }
            CatalogTarget::Shared(write_txn) => {
                body(&CatalogStage::Write(write_txn)).map(|(v, _)| v)
            }
            CatalogTarget::Preflight(preflight) => {
                body(&CatalogStage::Preflight(preflight)).map(|(v, _)| v)
            }
        }
    }
}
