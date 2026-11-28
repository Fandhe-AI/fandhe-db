//! write txn 上の redb 物理表の一覧（`list_tables`）を引く共通の入口（Issue #3552）。
//!
//! 物理表の数は、表・索引・派生データ（キー索引・GIN など）の総数に比例して増える。`list_tables().any(..)` や
//! `.collect()` の連鎖は 1 回の呼び出しの中で全件を読むため、`for` ループと同じく文の期限・切断検出を確認する
//! 必要がある。改名・移動・型変更など、中断できる DDL の入口から到達する存在確認は本モジュールを通し、
//! `site` が `Some` のときに列挙の反復ごとに間引き付きで確認する（`None` は従来どおり中断しない。DML・COMMIT・
//! DROP・復旧の経路は `None` で呼ぶ）。catalog・key_index・recovery・rowid の各モジュールが呼ぶ。

use std::collections::HashSet;

use redb::TableHandle;

use crate::interrupt::InterruptReason;

/// 一覧の取得・反復で起きる失敗。呼び出し元が自分のエラー型へ写す。
#[derive(Debug)]
pub(crate) enum TableListingError {
    /// redb の保存層のエラー。
    Storage(redb::StorageError),
    /// 文の期限切れ・切断で中断した（`site` の確認点）。
    Interrupted(InterruptReason),
}

impl TableListingError {
    /// catalog 層の [`crate::catalog::CatalogError`] へ写す（保存層は `Backend`、中断は `Interrupted`）。
    pub(crate) fn into_catalog(self) -> crate::catalog::CatalogError {
        match self {
            TableListingError::Storage(e) => crate::catalog::CatalogError::from(e),
            TableListingError::Interrupted(r) => crate::catalog::CatalogError::Interrupted(r),
        }
    }
}

// write txn の `list_tables()` 呼び出し回数（`#[cfg(test)]` 限定。Issue #3620）。文内の存在確認の共有化が
// 候補数に比例した全件走査へ退行しないことを、時間でなく回数で示すための計数器。
#[cfg(test)]
thread_local! {
    static WRITE_TXN_LIST_TABLES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// `list_tables()` を呼ぶ直前に計数器を増やす（`#[cfg(test)]` 限定。`storage::read_source` の入口も使う）。
#[cfg(test)]
pub(crate) fn count_write_txn_list_tables() {
    WRITE_TXN_LIST_TABLES.with(|c| c.set(c.get() + 1));
}

#[cfg(not(test))]
#[inline(always)]
pub(crate) fn count_write_txn_list_tables() {}

/// 計数器の現在値（テスト専用）。
#[cfg(test)]
pub(crate) fn write_txn_list_tables_count() -> usize {
    WRITE_TXN_LIST_TABLES.with(|c| c.get())
}

fn pass(site: Option<&'static str>) -> Result<(), TableListingError> {
    match site {
        Some(site) => {
            crate::interrupt::check_reason_at(site).map_err(TableListingError::Interrupted)
        }
        None => Ok(()),
    }
}

/// 物理表 `name` が存在するか。`site` が `Some` なら列挙の反復ごとに確認する。
pub(crate) fn redb_table_exists(
    write_txn: &redb::WriteTransaction,
    name: &str,
    site: Option<&'static str>,
) -> Result<bool, TableListingError> {
    count_write_txn_list_tables();
    for handle in write_txn
        .list_tables()
        .map_err(TableListingError::Storage)?
    {
        pass(site)?;
        if handle.name() == name {
            return Ok(true);
        }
    }
    Ok(false)
}

/// 物理表の名前の集合。`site` が `Some` なら列挙の反復ごとに確認する。
pub(crate) fn redb_table_names(
    write_txn: &redb::WriteTransaction,
    site: Option<&'static str>,
) -> Result<HashSet<String>, TableListingError> {
    let mut names = HashSet::new();
    count_write_txn_list_tables();
    for handle in write_txn
        .list_tables()
        .map_err(TableListingError::Storage)?
    {
        pass(site)?;
        names.insert(handle.name().to_string());
    }
    Ok(names)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::interrupt::{install_fire_at_nth_check, take_site_log};
    use crate::test_util::temp_db::{unique_db_path, CleanupGuard};
    use redb::TableDefinition;

    const T1: TableDefinition<&str, &str> = TableDefinition::new("tl_one");
    const T2: TableDefinition<&str, &str> = TableDefinition::new("tl_two");

    fn fixture(label: &str) -> (redb::Database, CleanupGuard) {
        let path = unique_db_path(label);
        let guard = CleanupGuard(path.clone());
        let db = redb::Database::create(&path).expect("create db");
        let wt = db.begin_write().expect("w");
        wt.open_table(T1).expect("t1");
        wt.open_table(T2).expect("t2");
        wt.commit().expect("commit");
        (db, guard)
    }

    /// 存在確認と名前集合は、中断確認なし（`None`）では従来どおりに引ける。
    #[test]
    fn exists_and_names_without_a_site_do_not_check() {
        let (db, _g) = fixture("tl-plain");
        let wt = db.begin_write().expect("w");
        let _ = take_site_log();
        let g = install_fire_at_nth_check(0);
        assert!(redb_table_exists(&wt, "tl_two", None).expect("exists"));
        assert!(!redb_table_exists(&wt, "tl_none", None).expect("absent"));
        assert!(redb_table_names(&wt, None)
            .expect("names")
            .contains("tl_one"));
        drop(g);
        assert!(
            take_site_log().is_empty(),
            "no site is passed without a site name"
        );
    }

    /// `site` を渡すと、列挙の反復ごとに名前付きの確認点を通り、中断なら `Interrupted` を返す
    /// （`.any()`・`.collect()` の連鎖に確認点が無かった退行を防ぐ）。
    #[test]
    fn exists_and_names_with_a_site_fire_inside_the_enumeration() {
        let (db, _g) = fixture("tl-site");
        let wt = db.begin_write().expect("w");
        for run in [
            (|wt: &redb::WriteTransaction| {
                redb_table_exists(wt, "tl_none", Some("table_listing_test")).map(|_| ())
            }) as fn(&redb::WriteTransaction) -> Result<(), TableListingError>,
            |wt| redb_table_names(wt, Some("table_listing_test")).map(|_| ()),
        ] {
            let _ = take_site_log();
            let g = install_fire_at_nth_check(0);
            let r = run(&wt);
            drop(g);
            assert!(matches!(r, Err(TableListingError::Interrupted(_))), "{r:?}");
            let fired: Vec<&str> = take_site_log()
                .iter()
                .filter(|rec| rec.3)
                .map(|rec| rec.0)
                .collect();
            assert_eq!(fired.first().copied(), Some("table_listing_test"));
        }
    }
}
