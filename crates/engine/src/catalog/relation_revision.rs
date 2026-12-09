//! relation（表・ビュー・matview）ごとの「定義の版」（Issue #3581。設計記録:
//! `docs/design/sql-cursor-with-hold.md` の D4。ビヘイビアは WIRE-27 のポインタ）。
//!
//! 役割: 持ち越しカーソルの定義の再検査（#3340）が、宣言時と照合時の間に「定義を置き換えて元へ戻した」
//! 場合（定義のバイト列が宣言時と一致する ABA）も検知できるよう、定義を書き換える DDL のたびに進む
//! 単調な版を relation のキー（裸の名前、または `#<schema_id>.<name>`）ごとに保持する。
//! 書き込みは `catalog.rs`・`catalog/materialized.rs` の DDL 経路が同じ write txn の中で呼ぶ
//! （`ROLLBACK`・savepoint で一緒に巻き戻る）。読み取りは `sql::cursor_recheck`（Issue #3573）の再検査が指紋経由で呼ぶ（held 登録簿への結線は #3340）。
//!
//! 不変条件: 行の書き込み（`INSERT`・`UPDATE`・`DELETE`・`TRUNCATE`・`MERGE`・採番）と matview の
//! `REFRESH` では進めない（行の内容の変化であり定義の変化ではないため）。払い出しは全体で 1 つの
//! 単調カウンタ（1 始まり・`checked_add`・再利用しない）から行うので、`DROP` の後に同じキー・同じ定義で
//! 作り直しても値が必ず変わる（作成ごとの識別子の要件も満たす）。
//!
//! テナント境界: 値は利用者へ一切返さない（エラー文言・`EXPLAIN`・カタログ照会に出さない）。カウンタは
//! 他テナントの DDL でも進むが、照合は自分が解決したキーの値だけを比べるため、他テナントの活動の有無は
//! 推せない。
//!
//! 既存データの不変: 2 表は最初の DDL まで作らない（遅延作成）。表・行が無ければ 0 と読む。読み取りの
//! 失敗は `Err` で返し、呼び出し側は「変化なし」に倒さず前提の崩れとして閉じる（fail-closed）。

use redb::{ReadableTable, TableDefinition, TableHandle};

use crate::storage::change_log::CaptureWriteTxn as _;
use crate::storage::read_source::ReadSource;

use super::privilege::MAX_IDENTITY_RELATIONS;
use super::{CatalogError, Result};

/// relation キーごとの版の表。
pub(crate) const RELATION_REVISION_TABLE: TableDefinition<&str, u64> =
    TableDefinition::new("relation_revision");

/// 版の払い出しカウンタ表（1 行だけ。再利用しない）。
pub(crate) const RELATION_REVISION_COUNTER_TABLE: TableDefinition<&str, u64> =
    TableDefinition::new("relation_revision_counter");

/// [`RELATION_REVISION_COUNTER_TABLE`] の唯一のキー。
const COUNTER_KEY: &str = "next_revision";

/// 版 1 つあたりの保持バイト数（指紋へ含めるときの課金に足す固定値）。
pub(crate) const RELATION_REVISION_RETAINED_BYTES: usize = 8;

/// `key` の版を新しく払い出して保存する（定義を書き換える DDL が同じ write txn の中で呼ぶ）。
/// カウンタの溢れは DDL を失敗させる。
pub(crate) fn stamp_relation_revision_in_txn(
    write_txn: &redb::WriteTransaction,
    key: &str,
) -> Result<u64> {
    let revision = {
        let mut counter = write_txn.open_table_logged(RELATION_REVISION_COUNTER_TABLE)?;
        let current = counter.get(COUNTER_KEY)?.map(|v| v.value()).unwrap_or(1);
        let next = current
            .checked_add(1)
            .ok_or(CatalogError::TableGenerationCounterOverflow)?;
        counter.insert(COUNTER_KEY, next)?;
        current
    };
    let mut table = write_txn.open_table_logged(RELATION_REVISION_TABLE)?;
    table.insert(key, revision)?;
    Ok(revision)
}

/// `key` の版の行を消す（`DROP`・改名の旧キー。表が無ければ作らず何もしない）。
pub(crate) fn remove_relation_revision_in_txn(
    write_txn: &redb::WriteTransaction,
    key: &str,
) -> Result<()> {
    remove_relation_revisions_with(write_txn, [key], None)
}

/// [`remove_relation_revision_in_txn`] の、物理表の列挙中に文の期限・切断検出を確認する版（Issue #3552。
/// 表改名の旧キーの掃除用。`DROP` など他の呼び出し元は従来どおり中断しない版を使う）。
pub(crate) fn remove_relation_revision_interruptible_in_txn(
    write_txn: &redb::WriteTransaction,
    key: &str,
) -> Result<()> {
    remove_relation_revisions_with(write_txn, [key], Some("table_listing_revision"))
}

/// `keys` の版の行をまとめて消す（複数表の `DROP TABLE` 用）。版の表の存在確認は 1 回だけ行い、
/// 存在すれば同じハンドルで全キーを消す。表が無ければ（導入前の DB）作らず何もしない。
pub(crate) fn remove_relation_revisions_in_txn<'a>(
    write_txn: &redb::WriteTransaction,
    keys: impl IntoIterator<Item = &'a str>,
) -> Result<()> {
    remove_relation_revisions_with(write_txn, keys, None)
}

/// [`remove_relation_revisions_in_txn`] の本体。`site` が `Some` なら物理表の列挙中に確認する。
pub(crate) fn remove_relation_revisions_with<'a>(
    write_txn: &redb::WriteTransaction,
    keys: impl IntoIterator<Item = &'a str>,
    site: Option<&'static str>,
) -> Result<()> {
    let mut keys = keys.into_iter().peekable();
    if keys.peek().is_none() {
        return Ok(());
    }
    // 表が無い（導入前の DB の最初の DROP 等）ときに `open_table_logged` が空の表を作って永続化しないよう、
    // 存在を確認してから記録付きハンドルを開く。物理表の一覧走査を対象数だけ繰り返さないよう 1 回に束ねる。
    let exists = crate::storage::table_listing::redb_table_exists(
        write_txn,
        RELATION_REVISION_TABLE.name(),
        site,
    )
    .map_err(crate::storage::table_listing::TableListingError::into_catalog)?;
    if !exists {
        return Ok(());
    }
    let mut table = write_txn.open_table_logged(RELATION_REVISION_TABLE)?;
    for key in keys {
        table.remove(key)?;
    }
    Ok(())
}

/// 版の表を読み取りで開く。表が無ければ `None`（導入前の DB。作らない）。複数 key を引く呼び出し側が
/// 1 回だけ開いて [`revision_from_table`] で使い回す（`WriteTransaction` では開くたびに物理表の一覧探索が走る）。
pub(crate) fn open_revision_table<R: ReadSource>(
    src: &R,
) -> Result<Option<R::Table<'_, &'static str, u64>>> {
    match src.open_table(RELATION_REVISION_TABLE) {
        Ok(t) => Ok(Some(t)),
        Err(redb::TableError::TableDoesNotExist(_)) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// [`open_revision_table`] で開いたハンドルから `key` の版を引く。表・行が無ければ 0。
pub(crate) fn revision_from_table<T: ReadableTable<&'static str, u64>>(
    table: Option<&T>,
    key: &str,
) -> Result<u64> {
    let Some(table) = table else {
        return Ok(0);
    };
    let value = table.get(key)?.map(|v| v.value()).unwrap_or(0);
    Ok(value)
}

/// `key` の版を読む。表・行が無ければ 0（導入前の relation）。読み取りの失敗は `Err`。
pub(crate) fn relation_revision_in_txn<R: ReadSource>(src: &R, key: &str) -> Result<u64> {
    let table = open_revision_table(src)?;
    revision_from_table(table.as_ref(), key)
}

/// `keys` の版を同じスナップショットでまとめて読む（版の表は 1 回だけ開く）。件数は
/// [`MAX_IDENTITY_RELATIONS`] を上限とし、超過は `Err`（untrusted 入力で無制限に広げない）。
pub(crate) fn relation_revisions_in_txn<R: ReadSource>(
    src: &R,
    keys: &[String],
) -> Result<Vec<(String, u64)>> {
    if keys.len() > MAX_IDENTITY_RELATIONS {
        return Err(CatalogError::ViewLimitExceeded(
            "too many relations referenced".to_string(),
        ));
    }
    let table = open_revision_table(src)?;
    keys.iter()
        .map(|k| Ok((k.clone(), revision_from_table(table.as_ref(), k)?)))
        .collect()
}

/// 共有 write txn で版が確定済みスナップショットと異なる（作成・定義の置き換え）relation のキーを返す。
/// 押印の無い削除（`DROP` は行を消すだけでカウンタを進めない）は含めない。件数が `limit` を超えるときは
/// `Ok(None)`（呼び出し元は読み取りを開かない側へ倒す）。カウンタが両側で等しければ押印が無かったので走査しない。
/// 読み取りは表を作らない。走査は relation 数に比例するだけで、中断確認点は置かない（既存の確認点の回数を変えない）。
pub(crate) fn changed_relation_revisions_in_write_txn(
    write_txn: &redb::WriteTransaction,
    committed: &redb::ReadTransaction,
    limit: usize,
) -> Result<Option<Vec<String>>> {
    let (has_table, has_counter) = {
        let (mut t, mut c) = (false, false);
        for handle in write_txn.list_tables()? {
            let name = handle.name();
            t |= name == RELATION_REVISION_TABLE.name();
            c |= name == RELATION_REVISION_COUNTER_TABLE.name();
        }
        (t, c)
    };
    if !has_table {
        return Ok(Some(Vec::new()));
    }
    if has_counter {
        let write_counter = crate::storage::read_source::open_existing_table_read_only(
            write_txn,
            RELATION_REVISION_COUNTER_TABLE,
        )?
        .get(COUNTER_KEY)?
        .map(|v| v.value());
        let committed_counter = match committed.open_table(RELATION_REVISION_COUNTER_TABLE) {
            Ok(t) => t.get(COUNTER_KEY)?.map(|v| v.value()),
            Err(redb::TableError::TableDoesNotExist(_)) => None,
            Err(e) => return Err(e.into()),
        };
        if write_counter == committed_counter {
            return Ok(Some(Vec::new()));
        }
    }
    let write_table = crate::storage::read_source::open_existing_table_read_only(
        write_txn,
        RELATION_REVISION_TABLE,
    )?;
    let committed_table = match committed.open_table(RELATION_REVISION_TABLE) {
        Ok(t) => Some(t),
        Err(redb::TableError::TableDoesNotExist(_)) => None,
        Err(e) => return Err(e.into()),
    };
    let mut changed = Vec::new();
    for entry in write_table.iter()? {
        let (key, revision) = entry?;
        let key = key.value();
        let base = match &committed_table {
            Some(t) => t.get(key)?.map(|v| v.value()),
            None => None,
        };
        if base != Some(revision.value()) {
            if changed.len() >= limit {
                return Ok(None);
            }
            changed.push(key.to_string());
        }
    }
    Ok(Some(changed))
}

#[cfg(test)]
mod tests;
