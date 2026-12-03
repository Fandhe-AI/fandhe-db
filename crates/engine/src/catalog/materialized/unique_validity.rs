//! matview の UNIQUE 索引について、文脈ごとの一意性の有効性を保持する永続状態（TABLE-42。Issue #3858）。
//!
//! 役割: 索引宣言（`INDEX_CATALOG_TABLE`。全文脈で共有）と実体（文脈ごと）の間にある「この文脈の実体は、
//! この UNIQUE 索引で一意性を確かめ済みか」の印を、別表 [`MATVIEW_UNIQUE_VALIDITY_TABLE`] に持つ。
//! 親モジュール（`materialized.rs`）の実体の書き込み・全削除と、`catalog.rs` の `drop_index_body` が消去を結線し、
//! 実体の書き込み（実体化・REFRESH・全置換）が [`set_context_unique_validity_in_txn`] で、`CREATE UNIQUE INDEX` が
//! [`mark_index_valid_for_materialized_contexts_in_txn`] で「有効」を書く（#3862）。`REFRESH ... CONCURRENTLY` の
//! 適格判定（`concurrent_refresh_eligible_in_txn`。#3864）が実行者の文脈について [`read_unique_validity`] で読む。
//!
//! 保存形式: キーは (matview 名, [`ContextKey`] のバイト列)（世代つきメタとは別表。関門は現行の世代のメタの存在。Issue #3937）。値は v1 の
//! `[版 u8][件数 u32][各: 索引名 str, 列数 u32, 列名 str × 列数]`。載せるのは「有効」のエントリだけで、
//! 無効は欠落で表す。
//!
//! fail-closed（P0）: 読み取りは、表・エントリ・実体メタの欠落、decode 不能、宣言との列リスト不一致、
//! 適格でない宣言のすべてを [`UniqueValidity::Invalid`] と読む。`Err` は redb の I/O エラーだけ。
//! 書き込み・消去はすべて呼び出し元の write txn 内で行い、commit と世代の bump は呼び出し元が担う。
//!
//! テナント境界（P0）: 読み書きは渡された [`ContextKey`] への点 `get`／`insert`／`remove` だけで、
//! 他文脈のキーに触れない。全文脈を走査するのは消去（DROP INDEX・DROP・実体の全削除）だけで、値を外へ返さない。
//! エラー文言は固定の英語で、テナント・索引名・件数を含めない。

use std::collections::BTreeMap;

use redb::{ReadableTable, TableDefinition};

use super::{
    corrupt, decode_index_def, entity_location, push_count, push_str, ContextKey, Reader,
    MAX_COLUMN_COUNT, MAX_IDENTIFIER_LEN, MAX_MATVIEW_CONTEXTS, MAX_RELATION_KEY_LEN,
    MAX_UNIQUE_CONSTRAINTS,
};
use crate::catalog::{CatalogError, IndexDef, IndexKind, Result, INDEX_CATALOG_TABLE};
use crate::storage::change_log::CaptureWriteTxn as _;
use crate::storage::read_source::ReadSource;

/// 一意性の有効性の表。キーは (matview 名, [`ContextKey`] のバイト列)。値は [`encode_entries`] の blob。
/// 型の組は実体メタ表と同じなので、変更ログ・バックアップ・レプリカ・整合検査の既存の型の組の一覧が
/// そのまま通る（`storage/table_image.rs` の `SHAPES` は変えない）。
const MATVIEW_UNIQUE_VALIDITY_TABLE: TableDefinition<(&str, &[u8]), &[u8]> =
    TableDefinition::new("matview_unique_validity");

/// 値の版。
const VALIDITY_FORMAT_VERSION: u8 = 1;

/// 文脈 × UNIQUE 索引の一意性の有効性（二値）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UniqueValidity {
    /// 完全に decode でき、宣言と一致し、実体メタもある。
    Valid,
    /// それ以外のすべて（fail-closed）。
    Invalid,
}

/// 索引名 → 列リスト（有効なエントリ）。
type Entries = BTreeMap<String, Vec<String>>;

fn encode_entries(entries: &Entries) -> Result<Vec<u8>> {
    let mut out = vec![VALIDITY_FORMAT_VERSION];
    push_count(&mut out, entries.len())?;
    for (index, columns) in entries {
        push_str(&mut out, index)?;
        push_count(&mut out, columns.len())?;
        for column in columns {
            push_str(&mut out, column)?;
        }
    }
    Ok(out)
}

/// 値を decode する。件数・長さは確保の前に上限検査し、版違い・途中切れ・末尾の余り・不正な UTF-8 は `Err`。
fn decode_entries(bytes: &[u8]) -> Result<Entries> {
    let mut reader = Reader { bytes, offset: 0 };
    if reader.u8()? != VALIDITY_FORMAT_VERSION {
        return Err(corrupt("unknown unique validity version"));
    }
    let count = reader.count(MAX_UNIQUE_CONSTRAINTS)?;
    let mut out = Entries::new();
    for _ in 0..count {
        let index = reader.string(MAX_RELATION_KEY_LEN)?;
        let n = reader.count(MAX_COLUMN_COUNT)?;
        let mut columns = Vec::with_capacity(n);
        for _ in 0..n {
            columns.push(reader.string(MAX_IDENTIFIER_LEN)?);
        }
        if out.insert(index, columns).is_some() {
            return Err(corrupt("duplicate unique validity entry"));
        }
    }
    if reader.offset != bytes.len() {
        return Err(corrupt("trailing bytes in unique validity"));
    }
    Ok(out)
}

/// 状態の表があるかを、表を作らずに判定する。
fn table_exists<S: ReadSource>(src: &S) -> Result<bool> {
    match src.open_table(MATVIEW_UNIQUE_VALIDITY_TABLE) {
        Ok(_) => Ok(true),
        Err(redb::TableError::TableDoesNotExist(_)) => Ok(false),
        Err(e) => Err(e.into()),
    }
}

/// 同じ文脈の、現行の世代の実体メタがあるか（点 `get` で存在だけを見る。decode はしない）。
/// 世代が進んだ後に新しい世代のメタが無い文脈・世代 0（未帰属）は無い扱い＝ Invalid（fail-closed。Issue #3937）。
fn entity_meta_exists<S: ReadSource>(src: &S, name: &str, key: &ContextKey) -> Result<bool> {
    // 定義の破損（`CorruptSchema`）は「確かめ済みでない」と読む（この関数の `Err` は I/O エラーだけ）。
    let loc = match entity_location::resolve_in(src, name) {
        Ok(entity_location::Resolved::At(loc, _)) => loc,
        Ok(_) | Err(CatalogError::CorruptSchema(_)) => return Ok(false),
        Err(e) => return Err(e),
    };
    match src.open_table(entity_location::GENERATION_ENTITY_META_TABLE) {
        Ok(t) => Ok(t.get((name, loc.meta_key(key).as_slice()))?.is_some()),
        Err(redb::TableError::TableDoesNotExist(_)) => Ok(false),
        Err(e) => Err(e.into()),
    }
}

/// 宣言が「UNIQUE・スカラー・述語なし・式なし」か。
fn is_eligible_declaration(def: &IndexDef) -> bool {
    def.unique
        && !def.has_predicate()
        && !def.has_expressions()
        && matches!(def.kind, IndexKind::Scalar)
}

/// `def`（matview `def.table` の索引宣言）が、`key` の文脈で一意性を確かめ済みかを返す。
/// `Valid` は 3 条件がすべて成り立つときだけ: 宣言が適格、その文脈の実体メタがある、状態が完全に
/// decode でき同名のエントリの列リストが宣言と完全一致する。それ以外は `Ok(Invalid)`。
/// `Err` は redb の I/O エラーだけ。
pub(crate) fn read_unique_validity<S: ReadSource>(
    src: &S,
    def: &IndexDef,
    key: &ContextKey,
) -> Result<UniqueValidity> {
    if !is_eligible_declaration(def) || !entity_meta_exists(src, &def.table, key)? {
        return Ok(UniqueValidity::Invalid);
    }
    let table = match src.open_table(MATVIEW_UNIQUE_VALIDITY_TABLE) {
        Ok(t) => t,
        Err(redb::TableError::TableDoesNotExist(_)) => return Ok(UniqueValidity::Invalid),
        Err(e) => return Err(e.into()),
    };
    let Some(guard) = table.get((def.table.as_str(), key.as_bytes()))? else {
        return Ok(UniqueValidity::Invalid);
    };
    let Ok(entries) = decode_entries(guard.value()) else {
        return Ok(UniqueValidity::Invalid);
    };
    Ok(match entries.get(&def.name) {
        Some(columns) if *columns == def.columns => UniqueValidity::Valid,
        _ => UniqueValidity::Invalid,
    })
}

/// 自文脈の `index_name` を「有効」にする（upsert）。列リストは同じ txn の索引カタログから取る。
/// 前提（索引宣言がある・適格・`table == name`・同じ文脈の実体メタがある）を満たさなければ
/// `Err` で何も書かない。既存の値が壊れていれば空として扱い、新しいエントリだけを書く
/// （他の索引は無効に倒れる）。commit・世代の bump は呼び出し元（#3862）が担う。
#[cfg_attr(not(test), allow(dead_code))] // 本番の呼び出し元は #3865 が結線する。それまではテストだけが呼ぶ
pub(crate) fn mark_unique_valid_in_txn(
    write_txn: &redb::WriteTransaction,
    name: &str,
    key: &ContextKey,
    index_name: &str,
) -> Result<()> {
    let def = {
        let catalog = match ReadSource::open_table(write_txn, INDEX_CATALOG_TABLE) {
            Ok(t) => t,
            Err(redb::TableError::TableDoesNotExist(_)) => {
                return Err(CatalogError::IndexNotFound(index_name.to_string()))
            }
            Err(e) => return Err(e.into()),
        };
        let guard = catalog
            .get(index_name)?
            .ok_or_else(|| CatalogError::IndexNotFound(index_name.to_string()))?;
        decode_index_def(index_name, guard.value())?
    };
    if def.table != name || !is_eligible_declaration(&def) {
        return Err(CatalogError::Invalid(
            "index is not eligible for unique validity".to_string(),
        ));
    }
    if !entity_meta_exists(write_txn, name, key)? {
        return Err(CatalogError::Invalid(
            "materialized view entity does not exist".to_string(),
        ));
    }
    let mut table = write_txn.open_table_logged(MATVIEW_UNIQUE_VALIDITY_TABLE)?;
    let mut entries = match table.get((name, key.as_bytes()))? {
        Some(g) => decode_entries(g.value()).unwrap_or_default(),
        None => Entries::new(),
    };
    if !entries.contains_key(&def.name) && entries.len() >= MAX_UNIQUE_CONSTRAINTS {
        return Err(CatalogError::ViewLimitExceeded(
            "too many unique validity entries".to_string(),
        ));
    }
    entries.insert(def.name, def.columns);
    table.insert((name, key.as_bytes()), encode_entries(&entries)?.as_slice())?;
    Ok(())
}

/// 自文脈の `index_name` を「無効」にする（エントリを外し、空になればキーごと消す）。表が無ければ何もしない。
/// 既存の値が壊れていればキーごと消す（どちらにせよ無効）。
#[cfg_attr(not(test), allow(dead_code))] // 本番の呼び出し元は #3865 が結線する。それまではテストだけが呼ぶ
pub(crate) fn mark_unique_invalid_in_txn(
    write_txn: &redb::WriteTransaction,
    name: &str,
    key: &ContextKey,
    index_name: &str,
) -> Result<()> {
    if !table_exists(write_txn)? {
        return Ok(());
    }
    let mut table = write_txn.open_table_logged(MATVIEW_UNIQUE_VALIDITY_TABLE)?;
    let existing = table
        .get((name, key.as_bytes()))?
        .map(|g| decode_entries(g.value()));
    match existing {
        None => {}
        Some(Ok(mut entries)) => {
            entries.remove(index_name);
            if entries.is_empty() {
                table.remove((name, key.as_bytes()))?;
            } else {
                table.insert((name, key.as_bytes()), encode_entries(&entries)?.as_slice())?;
            }
        }
        Some(Err(_)) => {
            table.remove((name, key.as_bytes()))?;
        }
    }
    Ok(())
}

/// 強制対象の宣言 `defs`（同じ 1 回の走査結果）から、適格な索引だけの「有効」エントリを符号化する。
/// 適格な索引が無い、またはエントリ数が上限を超えるときは `None`（有効にしない。fail-closed）。
/// 符号化できなければ `Err`（書き込み前に呼ぶこと）。
pub(crate) fn encode_eligible_entries(defs: &[IndexDef]) -> Result<Option<Vec<u8>>> {
    let entries: Entries = defs
        .iter()
        .filter(|d| is_eligible_declaration(d))
        .map(|d| (d.name.clone(), d.columns.clone()))
        .collect();
    if entries.is_empty() || entries.len() > MAX_UNIQUE_CONSTRAINTS {
        return Ok(None);
    }
    encode_entries(&entries).map(Some)
}

/// 1 文脈の状態を `encoded`（[`encode_eligible_entries`] の値）で置き換える。`None` なら状態を消す
/// （表が無ければ何もせず、表も作らない）。実体の書き込みの直後に、同じ write txn 内で呼ぶ。
pub(crate) fn set_context_unique_validity_in_txn(
    write_txn: &redb::WriteTransaction,
    name: &str,
    key: &ContextKey,
    encoded: Option<&[u8]>,
) -> Result<()> {
    match encoded {
        Some(bytes) => {
            let mut table = write_txn.open_table_logged(MATVIEW_UNIQUE_VALIDITY_TABLE)?;
            table.insert((name, key.as_bytes()), bytes)?;
            Ok(())
        }
        None => remove_context_unique_validity_in_txn(write_txn, name, key),
    }
}

/// `CREATE UNIQUE INDEX` の全文脈の走査が成功した後に、実体メタを持つ全文脈で `def` を有効にする。
/// `current` はその時点の強制対象の宣言（`def` を含む）。既存の値は decode できなければ空とみなし、
/// `current` に無い名前・列リストが一致しないエントリは捨てる（件数は上限内に収まる）。
/// 適格でない宣言では何もしない。文脈数は [`MAX_MATVIEW_CONTEXTS`] で頭打ち（超過は `CorruptSchema`）で、
/// 値は外へ返さない。#3865 が対象の文脈を実行者の文脈へ縮める。
pub(crate) fn mark_index_valid_for_materialized_contexts_in_txn(
    write_txn: &redb::WriteTransaction,
    def: &IndexDef,
    current: &[IndexDef],
) -> Result<()> {
    if !is_eligible_declaration(def) {
        return Ok(());
    }
    let name = def.table.as_str();
    // 現行の世代のメタを持つ文脈だけを対象にする（範囲は (名前, 世代) の接頭辞で閉じる。世代 0 は何もしない）。
    let entity_location::Resolved::At(loc, _) = entity_location::resolve_in(write_txn, name)?
    else {
        return Ok(());
    };
    let contexts = {
        let table = match ReadSource::open_table(
            write_txn,
            entity_location::GENERATION_ENTITY_META_TABLE,
        ) {
            Ok(t) => t,
            Err(redb::TableError::TableDoesNotExist(_)) => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        let raw = entity_location::collect_meta_keys(&table, name, Some(loc.generation()), || {
            crate::interrupt::check_reason().map_err(CatalogError::Interrupted)
        })?;
        let mut out: Vec<Vec<u8>> = Vec::with_capacity(raw.len());
        for r in &raw {
            let ctx = entity_location::context_of_generation_key(r)
                .ok_or_else(|| corrupt("invalid materialized view entity metadata"))?;
            out.push(ctx.to_vec());
        }
        out
    };
    if contexts.is_empty() {
        return Ok(());
    }
    let live: Entries = current
        .iter()
        .filter(|d| is_eligible_declaration(d))
        .map(|d| (d.name.clone(), d.columns.clone()))
        .collect();
    let mut table = write_txn.open_table_logged(MATVIEW_UNIQUE_VALIDITY_TABLE)?;
    for ctx in &contexts {
        crate::interrupt::check_reason().map_err(CatalogError::Interrupted)?;
        let mut entries = match table.get((name, ctx.as_slice()))? {
            Some(g) => decode_entries(g.value()).unwrap_or_default(),
            None => Entries::new(),
        };
        entries.retain(|n, cols| live.get(n) == Some(&*cols));
        entries.insert(def.name.clone(), def.columns.clone());
        if entries.len() > MAX_UNIQUE_CONSTRAINTS {
            return Err(corrupt("too many unique validity entries"));
        }
        table.insert((name, ctx.as_slice()), encode_entries(&entries)?.as_slice())?;
    }
    Ok(())
}

/// 1 文脈の状態を消す（実体の書き換え・文脈の削除用）。表が無ければ何もしない（表を作らない）。
pub(crate) fn remove_context_unique_validity_in_txn(
    write_txn: &redb::WriteTransaction,
    name: &str,
    key: &ContextKey,
) -> Result<()> {
    if !table_exists(write_txn)? {
        return Ok(());
    }
    let mut table = write_txn.open_table_logged(MATVIEW_UNIQUE_VALIDITY_TABLE)?;
    table.remove((name, key.as_bytes()))?;
    Ok(())
}

/// `name` の状態を全文脈ぶん集める（上限付き。超過は `CorruptSchema`）。値は呼び出し側が使うので複製する。
fn collect_name_entries(
    write_txn: &redb::WriteTransaction,
    name: &str,
    interruptible: bool,
) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
    let table = match ReadSource::open_table(write_txn, MATVIEW_UNIQUE_VALIDITY_TABLE) {
        Ok(t) => t,
        Err(redb::TableError::TableDoesNotExist(_)) => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    let mut out = Vec::new();
    for entry in table.range::<(&str, &[u8])>((name, &[][..])..)? {
        if interruptible {
            crate::interrupt::check_reason_at("matview_meta_validity_scan")
                .map_err(CatalogError::Interrupted)?;
        }
        let (key, value) = entry?;
        let (n, ctx) = key.value();
        if n != name {
            break;
        }
        if out.len() >= MAX_MATVIEW_CONTEXTS {
            return Err(corrupt("too many unique validity entries"));
        }
        out.push((ctx.to_vec(), value.value().to_vec()));
    }
    Ok(out)
}

/// DROP INDEX 用。matview `name` の全文脈の状態から `index_name` を外す。壊れた値はキーごと消す
/// （無効のまま）。確認点は持たない（既存の DROP INDEX と同じ。走査は [`MAX_MATVIEW_CONTEXTS`] で頭打ち）。
pub(crate) fn remove_index_unique_validity_in_txn(
    write_txn: &redb::WriteTransaction,
    name: &str,
    index_name: &str,
) -> Result<()> {
    let found = collect_name_entries(write_txn, name, false)?;
    if found.is_empty() {
        return Ok(());
    }
    let mut table = write_txn.open_table_logged(MATVIEW_UNIQUE_VALIDITY_TABLE)?;
    for (ctx, value) in &found {
        match decode_entries(value) {
            Ok(mut entries) => {
                if entries.remove(index_name).is_none() {
                    continue;
                }
                if entries.is_empty() {
                    table.remove((name, ctx.as_slice()))?;
                } else {
                    table.insert((name, ctx.as_slice()), encode_entries(&entries)?.as_slice())?;
                }
            }
            Err(_) => {
                table.remove((name, ctx.as_slice()))?;
            }
        }
    }
    Ok(())
}

/// DROP・実体の全削除用。`name` の範囲の状態をすべて消す（孤児も消える）。`interruptible` が真なら
/// エントリごとの確認点（`matview_meta_validity_scan`・`matview_meta_validity_remove`）が期限・切断を確認する。
pub(crate) fn remove_all_unique_validity_with(
    write_txn: &redb::WriteTransaction,
    name: &str,
    interruptible: bool,
) -> Result<()> {
    let found = collect_name_entries(write_txn, name, interruptible)?;
    if found.is_empty() {
        return Ok(());
    }
    let mut table = write_txn.open_table_logged(MATVIEW_UNIQUE_VALIDITY_TABLE)?;
    for (ctx, _) in &found {
        if interruptible {
            crate::interrupt::check_reason_at("matview_meta_validity_remove")
                .map_err(CatalogError::Interrupted)?;
        }
        table.remove((name, ctx.as_slice()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
