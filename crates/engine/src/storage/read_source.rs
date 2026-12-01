//! 読み取り経路の入力源の抽象 [`ReadSource`]（SQL-31・TASK-221、Issue #1179）。
//!
//! 明示トランザクション内の読み取りが自トランザクションの未 commit 変更を見られる
//! ようにするための最小の抽象。redb の確定済みスナップショット
//! （[`redb::ReadTransaction`]）と、明示トランザクションが保持する共有書き込み
//! トランザクション（[`redb::WriteTransaction`]。自身の未 commit 書き込みを読める）
//! の双方を、`sql::scan`・`sql::aggregate`・`sql::join`・`arena`・`rls`・`catalog` の
//! 読み取り本体が同じコードで扱えるようにする。呼び出し元は
//! `core::EngineCore::execute_in_active_txn`（dirty テーブルがあるとき書き込み
//! トランザクション、なければ従来どおり確定済みスナップショットを渡す）と、
//! 従来の autocommit 読み取り経路（常に確定済みスナップショット。挙動不変）。
//!
//! ## キャッシュの構造的ゲート（P0）
//!
//! テーブル世代をキーにしたキャッシュ（`arena_cache`・`hnsw_cache`・`sparse_cache`・
//! `visible_cache`・`scalar_index`）は、未 commit の内容から作ったエントリを
//! 共有してはならない。ROLLBACK したトランザクションのテーブル世代は、次に
//! commit される別の書き込みで再利用されるため、未 commit の行から作った
//! エントリが後で確定済みデータとして別セッション（別テナントを含む）へ返る
//! 恐れがあるためである。そこで各キャッシュ経路は具体型 `&redb::ReadTransaction`
//! のまま残し、[`ReadSource::snapshot`] が `Some`（＝確定済みスナップショット）の
//! ときだけ呼べる構造にする。`WriteTransaction` では `None` を返し、読み取り本体は
//! キャッシュなしの brute-force 経路へ落ちる。
//!
//! ## 同一テーブルの二重オープン
//!
//! 書き込みトランザクションでは、同一テーブルへ同時に 2 つ目のハンドルを開くと
//! `TableAlreadyOpen` になる（確定済みスナップショットでは起きない）。読み取り本体は
//! ハンドルを重ねない構造になっている: サブクエリは外側の走査より前に解決し終える、
//! 自己 JOIN は `relation_snapshot` がテーブル名で 1 つのスナップショットを共有する、
//! 書き込みトランザクション由来では投影の遅延（`DeferredScalars::Redb` による行
//! テーブルの再オープン）を使わない。万一重なった場合は `Internal`（fail-closed）に
//! 写像され、トランザクションは `Failed` になる。
//!
//! ## 副作用の禁止
//!
//! redb の `WriteTransaction::open_table` は存在しないテーブルを**作成**する。読み取りの
//! つもりで空の索引・台帳テーブルが作られ COMMIT で永続化されるのを避けるため、
//! `WriteTransaction` 実装は `list_tables` で存在を確認してから開き、無ければ
//! `TableError::TableDoesNotExist` を返す（`ReadTransaction` と同じ契約）。
//! [`ExistenceCachedWriteTxn`] は存在確認だけを 1 回の名前解決内で共有する派生で、書き込みを挟まない
//! 呼び出しの中でのみ使う（Issue #3673）。

use std::borrow::Borrow;
use std::ops::RangeBounds;

use redb::{
    Key, ReadableTable, ReadableTableMetadata, TableDefinition, TableError, TableHandle, Value,
};

/// 読み取り本体が行テーブル・カタログ・索引テーブルを開くための入力源。
/// 実装は [`redb::ReadTransaction`]（確定済みスナップショット）と
/// [`redb::WriteTransaction`]（自トランザクションの未 commit 書き込みを含む）。
///
/// 公開関数（`sql::scan::execute_scan` 等）の引数境界に現れるが、本モジュールが
/// クレート内限定（`pub(crate) mod`）のためクレート外からは名前を指定できず、
/// 実装を追加することもできない（実質的に封印された trait。従来どおり
/// `&redb::ReadTransaction` をそのまま渡せる）。
pub trait ReadSource {
    /// 開いたテーブルの型（読み取り専用のハンドルとして [`ReadableTable`] のみを使う）。
    type Table<'s, K: Key + 'static, V: Value + 'static>: ReadableTable<K, V>
    where
        Self: 's;

    /// `def` のテーブルを読み取り専用で開く。存在しなければ
    /// [`TableError::TableDoesNotExist`]（書き込みトランザクションでも作成しない）。
    fn open_table<'s, K: Key + 'static, V: Value + 'static>(
        &'s self,
        def: TableDefinition<'_, K, V>,
    ) -> Result<Self::Table<'s, K, V>, TableError>;

    /// 確定済みスナップショットなら `Some`。キャッシュ（テーブル世代キー）を使って
    /// よいのは `Some` のときだけ（モジュールドキュメント「キャッシュの構造的ゲート」）。
    fn snapshot(&self) -> Option<&redb::ReadTransaction>;
}

impl ReadSource for redb::ReadTransaction {
    type Table<'s, K: Key + 'static, V: Value + 'static>
        = redb::ReadOnlyTable<K, V>
    where
        Self: 's;

    fn open_table<'s, K: Key + 'static, V: Value + 'static>(
        &'s self,
        def: TableDefinition<'_, K, V>,
    ) -> Result<Self::Table<'s, K, V>, TableError> {
        redb::ReadTransaction::open_table(self, def)
    }

    fn snapshot(&self) -> Option<&redb::ReadTransaction> {
        Some(self)
    }
}

/// 書き込みトランザクション上で開いた、読み取り専用のハンドル。内側の `redb::Table` は書き込み可能な
/// 具象型だが、本型は [`ReadableTable`]・[`ReadableTableMetadata`] だけを公開し、`Deref` も実装しない。
/// そのため `ReadSource::open_table` の戻り値から変更系メソッドへ到達できず、変更ログの捕捉
/// （`storage::change_log::CapturingTable`）を経ない書き込みの裏口にならない。
pub struct WriteTxnReadTable<'s, K: Key + 'static, V: Value + 'static>(redb::Table<'s, K, V>);

impl<K: Key + 'static, V: Value + 'static> ReadableTableMetadata for WriteTxnReadTable<'_, K, V> {
    fn stats(&self) -> Result<redb::TableStats, redb::StorageError> {
        self.0.stats()
    }

    fn len(&self) -> Result<u64, redb::StorageError> {
        self.0.len()
    }
}

impl<K: Key + 'static, V: Value + 'static> ReadableTable<K, V> for WriteTxnReadTable<'_, K, V> {
    fn get<'a>(
        &self,
        key: impl Borrow<K::SelfType<'a>>,
    ) -> Result<Option<redb::AccessGuard<'_, V>>, redb::StorageError> {
        ReadableTable::get(&self.0, key)
    }

    fn range<'a, KR>(
        &self,
        range: impl RangeBounds<KR> + 'a,
    ) -> Result<redb::Range<'_, K, V>, redb::StorageError>
    where
        KR: Borrow<K::SelfType<'a>> + 'a,
    {
        ReadableTable::range(&self.0, range)
    }

    fn first(
        &self,
    ) -> Result<Option<(redb::AccessGuard<'_, K>, redb::AccessGuard<'_, V>)>, redb::StorageError>
    {
        ReadableTable::first(&self.0)
    }

    fn last(
        &self,
    ) -> Result<Option<(redb::AccessGuard<'_, K>, redb::AccessGuard<'_, V>)>, redb::StorageError>
    {
        ReadableTable::last(&self.0)
    }
}

impl ReadSource for redb::WriteTransaction {
    type Table<'s, K: Key + 'static, V: Value + 'static>
        = WriteTxnReadTable<'s, K, V>
    where
        Self: 's;

    fn open_table<'s, K: Key + 'static, V: Value + 'static>(
        &'s self,
        def: TableDefinition<'_, K, V>,
    ) -> Result<Self::Table<'s, K, V>, TableError> {
        // 存在しないテーブルを `open_table` が作成してしまう副作用を避ける
        // （モジュールドキュメント「副作用の禁止」）。
        if !write_txn_table_exists(self, def.name())? {
            return Err(TableError::TableDoesNotExist(def.name().to_string()));
        }
        // 許可（clippy::disallowed_methods）: 戻り値は変更系を公開しない [`WriteTxnReadTable`] に
        // 包むため、このハンドルから書き込みへ到達できない。上で存在確認済みなので表の作成も
        // 起きない。変更ログの捕捉対象は書き込みハンドル経由の変更だけで、読み取りのための
        // この open は対象外（RECOVER-14 の層 1 は書き込み点のみ）。
        #[allow(clippy::disallowed_methods)]
        let table = redb::WriteTransaction::open_table(self, def);
        table.map(WriteTxnReadTable)
    }

    fn snapshot(&self) -> Option<&redb::ReadTransaction> {
        None
    }
}

/// write txn に物理表 `name` が在るか（`list_tables` の全件走査。**中断の確認点は意図的に置かない**）。
/// [`ReadSource`] の `WriteTransaction` 実装と [`ExistenceCachedWriteTxn`] が共有する存在確認の本体で、
/// DML・COMMIT・トリガ本体・Tx 内の読み取りが共有する（Issue #3708。SQL-80 のポインタ）。
///
/// 確認点を置かない理由（設計記録: `docs/design/explicit-transaction.md` の「#3708 の判断」）:
/// - redb の `list_tables` は表名の木を全件読んで `Vec` を作ってから返すため、反復側に確認点を置いても
///   中断できるのは比較の部分だけで、主なコストは中断できない。
/// - [`ReadSource::open_table`] の `TableError` に中断を表す値が無く、`TableDoesNotExist` へ偽装すると
///   「無い」と読まれて fail-open になる。trait の型を変えると約 190 の境界へ波及する。
/// - 共有の経路に確認点を足すと、取り消せない処理（DDL 印・commit の準備）の後ろにも確認点が入り、
///   間引きカウンタ（thread-local）の位置も DML でずれる。
///
/// 中断できる入口は、この trait の外で `table_listing::redb_table_exists(.., Some(site))` と
/// [`open_existing_table_read_only`] を opt-in で使う。
fn write_txn_table_exists(
    write_txn: &redb::WriteTransaction,
    name: &str,
) -> Result<bool, TableError> {
    crate::storage::table_listing::count_write_txn_list_tables();
    Ok(write_txn
        .list_tables()
        .map_err(TableError::Storage)?
        .any(|handle| handle.name() == name))
}

/// [`ExistenceCachedWriteTxn`] が共有する、物理表名ごとの存在確認の結果（表のハンドルは持たない）。
/// 1 回の名前解決の呼び出しのローカルとして作り、Tx・セッション・文へ持ち上げない。
#[derive(Default)]
pub(crate) struct TableExistenceCache(std::cell::RefCell<Vec<(String, bool)>>);

impl TableExistenceCache {
    fn lookup(&self, name: &str) -> Option<bool> {
        self.0
            .borrow()
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| *v)
    }

    fn store(&self, name: &str, exists: bool) {
        self.0.borrow_mut().push((name.to_string(), exists));
    }

    /// 物理表 `name` の存在を、確認済みならキャッシュから、未確認なら `list_tables` の走査 1 回で答える
    /// （Issue #3706。SQL-80 のポインタ）。`site` が `Some` なら走査の反復ごとに中断の確認点を通す
    /// （共有 write txn の型解決 `Storage::get_enum_type_in_shared_txn` が `table_listing_enum` を保つため）。
    /// 確認点つきと確認点なしの呼び出しは、同じキャッシュを共有してはならない（先に確認点なしで答えを入れると、
    /// 後続の確認点つきの呼び出しで確認点が発火せず、中断の確認点の一覧が変わる）。呼び出し元は別のキャッシュを使う。
    pub(crate) fn exists_with_site(
        &self,
        txn: &redb::WriteTransaction,
        name: &str,
        site: Option<&'static str>,
    ) -> Result<bool, crate::storage::table_listing::TableListingError> {
        if let Some(v) = self.lookup(name) {
            return Ok(v);
        }
        let v = crate::storage::table_listing::redb_table_exists(txn, name, site)?;
        self.store(name, v);
        Ok(v)
    }
}

/// 共有 write txn の読み取り源で、内部表の存在確認（`list_tables` の全件走査）を
/// [`TableExistenceCache`] で共有するもの（Issue #3673。SQL-80 のポインタ）。
/// 呼び出し元は `core::EngineCore::with_search_path_lookup_src` の `Writer` の SCHEMA の ID・USAGE の解決で、
/// search_path の要素数に比例して SCHEMAS・ACL・OWNERS の存在確認が繰り返されるのを 1 表 1 回に抑える。
///
/// 共有の前提は「キャッシュの寿命の間に write txn へ書き込みが無い」こと。同じ Tx の `CREATE SCHEMA`・`GRANT`・
/// `ALTER ... OWNER`・`ROLLBACK TO` で答えが変わりうるため、1 回の名前解決を超えて持ち上げてはならない。
/// 書き込みを挟むと無い表を「在る」と誤認し、`open_existing_table_read_only` が表を作りうる。
/// [`ReadSource::snapshot`] は `None`（世代キャッシュへ未 commit の内容を載せない構造的ゲートの維持）。
pub(crate) struct ExistenceCachedWriteTxn<'w, 'c> {
    txn: &'w redb::WriteTransaction,
    cache: &'c TableExistenceCache,
}

impl<'w, 'c> ExistenceCachedWriteTxn<'w, 'c> {
    /// `txn` と、この呼び出しのローカルな `cache` から作る。
    pub(crate) fn new(txn: &'w redb::WriteTransaction, cache: &'c TableExistenceCache) -> Self {
        Self { txn, cache }
    }

    fn exists(&self, name: &str) -> Result<bool, TableError> {
        if let Some(v) = self.cache.lookup(name) {
            return Ok(v);
        }
        let v = write_txn_table_exists(self.txn, name)?;
        self.cache.store(name, v);
        Ok(v)
    }
}

impl ReadSource for ExistenceCachedWriteTxn<'_, '_> {
    type Table<'s, K: Key + 'static, V: Value + 'static>
        = WriteTxnReadTable<'s, K, V>
    where
        Self: 's;

    fn open_table<'s, K: Key + 'static, V: Value + 'static>(
        &'s self,
        def: TableDefinition<'_, K, V>,
    ) -> Result<Self::Table<'s, K, V>, TableError> {
        if !self.exists(def.name())? {
            return Err(TableError::TableDoesNotExist(def.name().to_string()));
        }
        open_existing_table_read_only(self.txn, def)
    }

    fn snapshot(&self) -> Option<&redb::ReadTransaction> {
        None
    }
}

/// 存在確認済みの内部表を、共有 write txn から読み取り専用ハンドルで開く（Issue #3547）。
/// [`ReadSource::open_table`] の `list_tables` 走査を呼び出し側が文内で 1 回に抑えたいときの入口で、
/// 戻り値は [`WriteTxnReadTable`] のため変更系メソッドへ到達できない。表が無いときに作成してしまう
/// 副作用があるため、**呼び出し側が存在を確認済みであること**を前提とする。
pub(crate) fn open_existing_table_read_only<'s, K: Key + 'static, V: Value + 'static>(
    write_txn: &'s redb::WriteTransaction,
    def: TableDefinition<'_, K, V>,
) -> Result<WriteTxnReadTable<'s, K, V>, TableError> {
    // 許可（clippy::disallowed_methods）: 存在確認済みのため表は作られず、戻り値は変更系を公開しない
    // [`WriteTxnReadTable`] に包む（`ReadSource::open_table` と同じ理由）。
    #[allow(clippy::disallowed_methods)]
    let table = redb::WriteTransaction::open_table(write_txn, def);
    table.map(WriteTxnReadTable)
}

/// キャッシュ経路のように確定済みスナップショットを必須とする箇所向けの取得口。
/// 書き込みトランザクション由来（[`ReadSource::snapshot`] が `None`）では、呼び出し元が
/// キャッシュ群をすべて `None` に落とすため本関数は呼ばれない。万一呼ばれた場合は
/// 未 commit 変更由来のデータをキャッシュへ載せないよう fail-closed に `Internal` を
/// 返す（モジュールドキュメント「キャッシュの構造的ゲート」）。
pub(crate) fn require_snapshot<R: ReadSource + ?Sized>(
    source: &R,
) -> Result<&redb::ReadTransaction, crate::sql::allowlist::SqlSurfaceError> {
    source
        .snapshot()
        .ok_or_else(|| crate::sql::allowlist::SqlSurfaceError::Internal {
            detail: "internal error".to_string(),
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::temp_db::{unique_db_path, CleanupGuard};
    use redb::ReadableDatabase;

    const PROBE: TableDefinition<&str, u64> = TableDefinition::new("read_source_probe");
    const OTHER: TableDefinition<&str, u64> = TableDefinition::new("read_source_other");

    fn open_db(label: &str) -> (redb::Database, CleanupGuard) {
        let path = unique_db_path(label);
        let guard = CleanupGuard(path.clone());
        (redb::Database::create(&path).expect("create db"), guard)
    }

    fn read_value<R: ReadSource>(source: &R, key: &str) -> Option<u64> {
        let table = source.open_table(PROBE).expect("open probe");
        let value = table.get(key).expect("get").map(|g| g.value());
        value
    }

    /// 書き込みトランザクションは自身の未 commit 書き込みを読め、確定済み
    /// スナップショットには見えない。
    #[test]
    fn write_txn_source_sees_uncommitted_rows_and_snapshot_does_not() {
        let (db, _guard) = open_db("read-source-visibility");
        {
            let txn = db.begin_write().expect("begin");
            {
                let mut t = txn.open_table(PROBE).expect("open");
                t.insert("a", 1).expect("insert");
            }
            txn.commit().expect("commit");
        }
        let write_txn = db.begin_write().expect("begin write");
        {
            let mut t = write_txn.open_table(PROBE).expect("open");
            t.insert("b", 2).expect("insert");
        }
        assert_eq!(read_value(&write_txn, "a"), Some(1));
        assert_eq!(read_value(&write_txn, "b"), Some(2));
        assert!(ReadSource::snapshot(&write_txn).is_none());

        let read_txn = db.begin_read().expect("begin read");
        assert_eq!(read_value(&read_txn, "a"), Some(1));
        assert_eq!(read_value(&read_txn, "b"), None);
        assert!(ReadSource::snapshot(&read_txn).is_some());
    }

    /// 書き込みトランザクション経由の読み取りは、存在しないテーブルを作成しない
    /// （`TableDoesNotExist`）。COMMIT 後もテーブルは存在しない。
    #[test]
    fn write_txn_source_does_not_create_missing_tables() {
        let (db, _guard) = open_db("read-source-no-create");
        let write_txn = db.begin_write().expect("begin write");
        match ReadSource::open_table(&write_txn, OTHER) {
            Err(TableError::TableDoesNotExist(name)) => assert_eq!(name, "read_source_other"),
            Err(other) => panic!("unexpected error: {other:?}"),
            Ok(_) => panic!("a missing table must not be opened"),
        }
        write_txn.commit().expect("commit");

        let read_txn = db.begin_read().expect("begin read");
        assert!(matches!(
            read_txn.open_table(OTHER),
            Err(TableError::TableDoesNotExist(_))
        ));
    }

    /// 共有の存在確認は中断の確認点を通らない（Issue #3708。DML・COMMIT・トリガが共有する経路の挙動不変の固定）。
    /// 期限切れのプローブ・切断のスコープが入っていても `open_table` は成功し、確認点の通過記録も poll も無い。
    /// 1 回の呼び出しの `list_tables` の走査は 1 回で、無い表を作らず、txn を破棄すると何も残らない。
    #[test]
    fn write_txn_open_table_has_no_interrupt_checkpoint() {
        use crate::interrupt::{self, InterruptReason, InterruptScope};
        use std::cell::Cell;
        use std::rc::Rc;

        let (db, _guard) = open_db("read-source-no-checkpoint");
        {
            let txn = db.begin_write().expect("begin");
            {
                let mut t = txn.open_table(PROBE).expect("open");
                t.insert("a", 1).expect("insert");
            }
            txn.commit().expect("commit");
        }

        let write_txn = db.begin_write().expect("begin write");
        let _ = interrupt::take_site_log();

        // 期限切れのプローブ（0 回通過で発火）が入った状態。
        {
            let _probe = interrupt::install_fire_at_nth_check(0);
            let before = crate::storage::table_listing::write_txn_list_tables_count();
            assert_eq!(read_value(&write_txn, "a"), Some(1));
            assert_eq!(
                crate::storage::table_listing::write_txn_list_tables_count() - before,
                1
            );
            assert!(matches!(
                ReadSource::open_table(&write_txn, OTHER),
                Err(TableError::TableDoesNotExist(_))
            ));
        }
        // 切断を返す poll が入った状態（poll が呼ばれないこと）。
        let polls = Rc::new(Cell::new(0u32));
        {
            let polls2 = Rc::clone(&polls);
            let _scope = InterruptScope::install(Box::new(move || {
                polls2.set(polls2.get() + 1);
                Some(InterruptReason::ClientGone)
            }));
            assert_eq!(read_value(&write_txn, "a"), Some(1));
            let cache = TableExistenceCache::default();
            let cached = ExistenceCachedWriteTxn::new(&write_txn, &cache);
            assert_eq!(read_value(&cached, "a"), Some(1));
            assert!(matches!(
                ReadSource::open_table(&cached, OTHER),
                Err(TableError::TableDoesNotExist(_))
            ));
        }
        assert_eq!(polls.get(), 0, "ReadSource::open_table must not poll");
        assert!(interrupt::take_site_log().is_empty());

        // txn を破棄すると、無い表は作られていない。
        drop(write_txn);
        let read_txn = db.begin_read().expect("begin read");
        assert!(matches!(
            read_txn.open_table(OTHER),
            Err(TableError::TableDoesNotExist(_))
        ));
    }
}
