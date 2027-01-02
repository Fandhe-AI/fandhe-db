//! GIN 相当索引（INDEX-8、Issue #2207）の永続ポスティング索引の維持。
//!
//! `CREATE INDEX ... USING gin` が宣言した jsonb 列の索引エントリを、物理テーブル `user_gin/{索引名}`
//! （[`crate::catalog::user_gin_table_def`]）へ行の書き込みと**同一 write txn** で維持する（呼び出しは
//! `constraint.rs` の窓口経由）。読み取り（`sql::gin_scan`）は [`GinIndexProbe`]・[`posting_range_bounds`]・
//! [`decode_posting_rowid`] を使い、索引・マーカーを書き換えない（マーカーが無効なテナントは呼び出し側が行範囲の
//! 走査へ縮退する）。抽出規則と上限は [`extract`]、設計判断は `docs/design/gin-jsonb-index.md` を参照。
//!
//! # 物理レイアウト（永続形式。変更時は [`FORMAT_VERSION`] を上げる）
//!
//! キーは `(tenant_id, subkey)`（第 1 要素は常にサーバー側導出テナント。RLS-9）。`subkey` 先頭 1 バイトで分ける。
//! - `0x00`（[`MARKER_SUBKEY`]）: 構築済みマーカー `[format_version: u32 BE][signature]`（列名を含むので、
//!   `RENAME COLUMN` は [`carry_markers_over_column_rename`] で付け替える）。
//!   分けて作る途中は [`split`] の「作りかけ」の値を置く。
//! - `0x01`: ポスティング `[0x01][entry_len: u16 BE][entry][rowid: u64 BE]`、値は空（長さ接頭辞でキー `"a"` の
//!   範囲走査にキー `"ab"` が混ざらない）。`0x02`: 逆引き `[0x02][rowid: u64 BE]` → `count` 個の `[len: u16 BE][entry]`。
//!
//! 不変条件（D4）: マーカーが有効なテナントでは生存行の全エントリのポスティングが**必ず**存在する（欠落不可）。
//! stale は許容され読み取り側の再検査で除かれ、後片付けは衛生措置で正しさの依存先にしない。
//! テナント境界（RLS-9・RLS-10）: 維持・後片付け・TRUNCATE・診断は自テナントの物理キー範囲 `(tenant, ..)` に閉じる。
//! `CREATE INDEX` の全テナント走査だけは DDL として全テナントが対象で、エラーは固定文言（テナント・値・件数を含めない）。

pub(crate) mod extract;
pub(crate) mod split;

use crate::catalog::{
    user_gin_table_def, user_gin_table_name, user_rows_table_def, user_rows_table_name,
    CatalogError, ColumnType, DeclaredGinIndex, GinIndexAudit, GinOpClass, TableSchema,
};
use crate::index_build::{IndexId, IndexKind};
use crate::storage::change_log::{CaptureWriteTxn as _, CapturingTable};
use crate::storage::rowid::{row_key, split_row_key, RowId};
use crate::tenant::TenantWriteError;
use redb::{ReadableTable, TableHandle};
use std::collections::{BTreeSet, HashMap, HashSet};

pub(crate) use extract::GinLimits;
use extract::{extract_entries_from_text, GinExtractError};

/// 索引エントリの永続フォーマットバージョン。エントリ形式・ハッシュ・サブキー形式を変えるときは必ず
/// 上げる（旧版のマーカーが無効になり、各テナントは次回の書き込みで 1 回だけ再構築される）。
const FORMAT_VERSION: u32 = 1;

/// マーカーのサブキー。
const MARKER_SUBKEY: [u8; 1] = [0x00];
/// ポスティングのサブキー先頭バイト。
const POSTING_TAG: u8 = 0x01;
/// 逆引きのサブキー先頭バイト。
const REVERSE_TAG: u8 = 0x02;

/// 列型タグ（シグネチャ用。GIN は jsonb 列だけに宣言できる）。
const COLUMN_TYPE_TAG_JSONB: u8 = 0x01;

/// テナント範囲掃除の 1 バッチあたりの収集件数上限（無制限に確保しない。
/// 上限に達したら一旦適用してから続きを収集する）。
const CLEAR_CHUNK_LIMIT: usize = 4096;

/// 索引テーブルの型エイリアス（可変ハンドル）。
type IndexTable<'a> = CapturingTable<'a, (&'static str, &'static [u8]), &'static [u8]>;

/// 内部矛盾（索引破損・宣言と実スキーマの不整合等）を fail-closed に拒否する固定文言のエラーへ包む。
/// 値・id・テナント名は含めない（他テナントの存在情報を漏らさない。security.md P0）。
fn internal(message: &'static str) -> TenantWriteError {
    TenantWriteError::Catalog(CatalogError::Invalid(message.to_string()))
}

fn table_error(e: redb::TableError) -> TenantWriteError {
    TenantWriteError::Catalog(CatalogError::from(e))
}

fn storage_error(e: redb::StorageError) -> TenantWriteError {
    TenantWriteError::Catalog(CatalogError::from(e))
}

fn map_extract_error(e: GinExtractError) -> TenantWriteError {
    match e {
        GinExtractError::LimitExceeded => TenantWriteError::GinIndexEntryLimitExceeded,
        GinExtractError::Invalid => internal("gin index source value is not valid jsonb"),
    }
}

/// 解決済みの索引対象（宣言と実スキーマを突き合わせた結果）。
struct Target {
    column_index: usize,
    column_name: String,
    opclass: GinOpClass,
}

/// 宣言 `decl` を `schema` の実列へ解決する。列が無い・jsonb でないのは内部矛盾（`DROP COLUMN` は
/// 宣言を同一 txn で消し、`ALTER COLUMN TYPE` は静的検査で拒否するため通常は起きない）で、fail-closed。
fn resolve_target(
    schema: &TableSchema,
    decl: &DeclaredGinIndex,
) -> Result<Target, TenantWriteError> {
    let column_index = schema
        .columns
        .iter()
        .position(|c| c.name == decl.column)
        .ok_or_else(|| internal("gin index column not found in live schema columns"))?;
    let is_jsonb = schema
        .columns
        .get(column_index)
        .is_some_and(|c| matches!(c.ty, ColumnType::Jsonb));
    if !is_jsonb {
        return Err(internal("gin index column is not jsonb"));
    }
    Ok(Target {
        column_index,
        column_name: decl.column.clone(),
        opclass: decl.opclass,
    })
}

/// マーカー値の一部となるシグネチャ（演算子クラス・列名・列型タグ）を組み立てる。
fn signature(target: &Target) -> Result<Vec<u8>, TenantWriteError> {
    signature_of(target.opclass, &target.column_name)
}

fn signature_of(opclass: GinOpClass, column_name: &str) -> Result<Vec<u8>, TenantWriteError> {
    let opclass_byte: u8 = match opclass {
        GinOpClass::JsonbOps => 1,
        GinOpClass::JsonbPathOps => 2,
    };
    let name_len = u8::try_from(column_name.len())
        .map_err(|_| internal("gin index column name is too long"))?;
    let mut out = Vec::with_capacity(3 + column_name.len());
    out.push(opclass_byte);
    out.push(name_len);
    out.extend_from_slice(column_name.as_bytes());
    out.push(COLUMN_TYPE_TAG_JSONB);
    Ok(out)
}

/// マーカーの値が現在のフォーマットバージョンと宣言シグネチャに一致するか。
fn marker_matches(value: &[u8], signature: &[u8]) -> bool {
    value.len() == 4 + signature.len()
        && value.get(0..4) == Some(FORMAT_VERSION.to_be_bytes().as_slice())
        && value.get(4..) == Some(signature)
}

fn marker_value(signature: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(4 + signature.len());
    v.extend_from_slice(&FORMAT_VERSION.to_be_bytes());
    v.extend_from_slice(signature);
    v
}

/// ポスティングのサブキー `[0x01][entry_len: u16 BE][entry][rowid: u64 BE]`。
fn posting_subkey(entry: &[u8], id: RowId) -> Result<Vec<u8>, TenantWriteError> {
    let len = u16::try_from(entry.len()).map_err(|_| internal("gin index entry is too large"))?;
    let mut out = Vec::with_capacity(1 + 2 + entry.len() + 8);
    out.push(POSTING_TAG);
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(entry);
    out.extend_from_slice(&id.to_index_raw().to_be_bytes());
    Ok(out)
}

/// 逆引きのサブキー `[0x02][rowid: u64 BE]`。
fn reverse_subkey(id: RowId) -> Vec<u8> {
    let mut out = Vec::with_capacity(9);
    out.push(REVERSE_TAG);
    out.extend_from_slice(&id.to_index_raw().to_be_bytes());
    out
}

/// 逆引きの値 `[count: u32 BE]` + `count` 個の `[len: u16 BE][entry]` を組み立てる。
fn encode_reverse(entries: &BTreeSet<Vec<u8>>) -> Result<Vec<u8>, TenantWriteError> {
    let count =
        u32::try_from(entries.len()).map_err(|_| internal("gin index row has too many entries"))?;
    let mut out = Vec::new();
    out.extend_from_slice(&count.to_be_bytes());
    for entry in entries {
        let len =
            u16::try_from(entry.len()).map_err(|_| internal("gin index entry is too large"))?;
        out.extend_from_slice(&len.to_be_bytes());
        out.extend_from_slice(entry);
    }
    Ok(out)
}

/// [`encode_reverse`] の逆変換。件数・長さはすべて読み取り前に境界検査する（`get()`・`try_into`・
/// checked 演算のみ。破損は固定文言の内部エラー）。
fn decode_reverse(buf: &[u8]) -> Result<BTreeSet<Vec<u8>>, TenantWriteError> {
    let truncated = || internal("gin index reverse entry is truncated");
    let count_bytes: [u8; 4] = buf
        .get(0..4)
        .and_then(|s| s.try_into().ok())
        .ok_or_else(truncated)?;
    let count = u32::from_be_bytes(count_bytes);
    let mut out = BTreeSet::new();
    let mut offset = 4usize;
    for _ in 0..count {
        let len_end = offset.checked_add(2).ok_or_else(truncated)?;
        let len_bytes: [u8; 2] = buf
            .get(offset..len_end)
            .and_then(|s| s.try_into().ok())
            .ok_or_else(truncated)?;
        let len = usize::from(u16::from_be_bytes(len_bytes));
        let end = len_end.checked_add(len).ok_or_else(truncated)?;
        let entry = buf.get(len_end..end).ok_or_else(truncated)?;
        out.insert(entry.to_vec());
        offset = end;
    }
    if offset != buf.len() {
        return Err(internal("gin index reverse entry has trailing bytes"));
    }
    Ok(out)
}

/// 索引テーブル `index_table_name` が write txn 内で既に存在するかを、**作成を伴わずに**確認する
/// （`open_table` は存在しない表を暗黙に作るため、削除系・TRUNCATE は先にこれで確かめる）。
fn index_table_exists(
    write_txn: &redb::WriteTransaction,
    index_table_name: &str,
) -> Result<bool, TenantWriteError> {
    let mut tables = write_txn.list_tables().map_err(storage_error)?;
    Ok(tables.any(|handle| handle.name() == index_table_name))
}

/// 行の生バイト列から GIN 列の jsonb テキストを読み、索引エントリ集合を抽出する。列が NULL なら空集合。
fn row_entries(
    schema: &TableSchema,
    target: &Target,
    buf: &[u8],
    limits: &GinLimits,
) -> Result<BTreeSet<Vec<u8>>, TenantWriteError> {
    let (_dim, metadata) = crate::storage::decode_row_dim_and_metadata_borrowed(buf)?;
    let mut mask = vec![false; schema.columns.len()];
    match mask.get_mut(target.column_index) {
        Some(slot) => *slot = true,
        None => return Err(internal("gin index column index out of range")),
    }
    let values = crate::row_codec::scan_scalar_columns_masked(schema, metadata, Some(&mask))?;
    match values.get(target.column_index) {
        Some(Some(crate::row_codec::ScalarRef::Json(text))) => {
            extract_entries_from_text(target.opclass, text, limits).map_err(map_extract_error)
        }
        Some(None) => Ok(BTreeSet::new()),
        _ => Err(internal("gin index column value is not jsonb")),
    }
}

/// テナント範囲 `(tenant_id, ..)` の索引エントリを最大 [`CLEAR_CHUNK_LIMIT`] 件だけ収集して削除し、
/// まだ残っている可能性があれば `true` を返す（呼び出し元は `false` になるまでループする）。
fn clear_tenant_chunk(
    index_table: &mut IndexTable<'_>,
    tenant_id: &str,
) -> Result<bool, TenantWriteError> {
    let mut victims: Vec<Vec<u8>> = Vec::new();
    {
        let start = std::ops::Bound::Included((tenant_id, [].as_slice()));
        let end = std::ops::Bound::Excluded((tenant_id, [0xffu8].as_slice()));
        let mut iter = index_table
            .range::<(&str, &[u8])>((start, end))
            .map_err(storage_error)?;
        for entry in &mut iter {
            let (k, _v) = entry.map_err(storage_error)?;
            let (key_tenant, subkey) = k.value();
            if key_tenant != tenant_id {
                // 範囲の構築上到達しないはずだが defense-in-depth で維持する。
                break;
            }
            victims.push(subkey.to_vec());
            if victims.len() >= CLEAR_CHUNK_LIMIT {
                break;
            }
        }
    }
    let more = victims.len() >= CLEAR_CHUNK_LIMIT;
    for subkey in &victims {
        index_table
            .remove((tenant_id, subkey.as_slice()))
            .map_err(storage_error)?;
    }
    Ok(more)
}

/// 行 `id` のエントリ集合 `new` を索引へ反映する（逆引きとの差分だけを書く）。`new` が空なら逆引きも
/// 消す。
fn apply_row(
    index_table: &mut IndexTable<'_>,
    tenant_id: &str,
    id: RowId,
    new: &BTreeSet<Vec<u8>>,
) -> Result<(), TenantWriteError> {
    let rev_sub = reverse_subkey(id);
    let old = match index_table
        .get((tenant_id, rev_sub.as_slice()))
        .map_err(storage_error)?
    {
        Some(guard) => Some(decode_reverse(guard.value())?),
        None => None,
    };
    if old.as_ref() == Some(new) || (old.is_none() && new.is_empty()) {
        return Ok(());
    }
    let empty = BTreeSet::new();
    let old_set = old.as_ref().unwrap_or(&empty);
    for entry in old_set.difference(new) {
        let sub = posting_subkey(entry, id)?;
        index_table
            .remove((tenant_id, sub.as_slice()))
            .map_err(storage_error)?;
    }
    for entry in new.difference(old_set) {
        let sub = posting_subkey(entry, id)?;
        index_table
            .insert((tenant_id, sub.as_slice()), [].as_slice())
            .map_err(storage_error)?;
    }
    if new.is_empty() {
        index_table
            .remove((tenant_id, rev_sub.as_slice()))
            .map_err(storage_error)?;
    } else {
        let rev_value = encode_reverse(new)?;
        index_table
            .insert((tenant_id, rev_sub.as_slice()), rev_value.as_slice())
            .map_err(storage_error)?;
    }
    Ok(())
}

/// 行 `id` が所有していたポスティングと逆引きを後片付けする。
fn forget_row(
    index_table: &mut IndexTable<'_>,
    tenant_id: &str,
    id: RowId,
) -> Result<(), TenantWriteError> {
    let rev_sub = reverse_subkey(id);
    let old = match index_table
        .get((tenant_id, rev_sub.as_slice()))
        .map_err(storage_error)?
    {
        Some(guard) => decode_reverse(guard.value())?,
        None => return Ok(()),
    };
    for entry in &old {
        let sub = posting_subkey(entry, id)?;
        index_table
            .remove((tenant_id, sub.as_slice()))
            .map_err(storage_error)?;
    }
    index_table
        .remove((tenant_id, rev_sub.as_slice()))
        .map_err(storage_error)?;
    Ok(())
}

/// 自テナントの行を逐次走査して索引へ新規に書く（索引が空であることが前提。重複判定は不要）。
fn write_fresh(
    index_table: &mut IndexTable<'_>,
    tenant_id: &str,
    id: RowId,
    entries: &BTreeSet<Vec<u8>>,
) -> Result<(), TenantWriteError> {
    if entries.is_empty() {
        return Ok(());
    }
    for entry in entries {
        let sub = posting_subkey(entry, id)?;
        index_table
            .insert((tenant_id, sub.as_slice()), [].as_slice())
            .map_err(storage_error)?;
    }
    let rev_value = encode_reverse(entries)?;
    index_table
        .insert(
            (tenant_id, reverse_subkey(id).as_slice()),
            rev_value.as_slice(),
        )
        .map_err(storage_error)?;
    Ok(())
}

/// [`ensure_tenant_index`] の結果。
enum Ensured {
    /// 構築済み。書いた行だけを反映する。
    Current,
    /// 作り直した（書いた行も反映済み）。
    Rebuilt,
    /// 文の中で作ると上限に当たる。マーカーは無く、commit の後に分けて作る。読み取りは行の走査に戻る。
    Skipped,
    /// 分けて作っている途中。この rowid より前の行だけを保つ。
    Partial(RowId),
}

/// テナントの索引が現在の宣言で構築済みであることを確認し、未構築（マーカー不在・不一致）なら
/// 自テナントの既存行だけを対象に再構築する。作り直すと書き込みが上限に当たるときは、マーカーを消して
/// 作らない（Issue #4669）。
/// 再構築中に上限を超える行があれば [`TenantWriteError::GinIndexEntryLimitExceeded`]。
#[allow(clippy::too_many_arguments)]
fn ensure_tenant_index<R>(
    write_txn: &redb::WriteTransaction,
    row_table: &R,
    index_table: &mut IndexTable<'_>,
    schema: &TableSchema,
    tenant_id: &str,
    table_name: &str,
    index_name: &str,
    target: &Target,
    signature: &[u8],
    limits: &GinLimits,
) -> Result<Ensured, TenantWriteError>
where
    R: ReadableTable<(&'static str, u64), &'static [u8]>,
{
    if let Some(guard) = index_table
        .get((tenant_id, MARKER_SUBKEY.as_slice()))
        .map_err(storage_error)?
    {
        if marker_matches(guard.value(), signature) {
            return Ok(Ensured::Current);
        }
        if let Some(next) = split::parse_partial(guard.value(), signature) {
            return Ok(Ensured::Partial(next));
        }
    }
    let id = IndexId {
        kind: IndexKind::Gin,
        table: table_name.to_string(),
        name: index_name.to_string(),
        tenant: tenant_id.to_string(),
    };
    let mut skip = crate::index_build::is_skipped(write_txn, &id);
    // 数える段も作る時間に含める。関数を出るまで。
    let mut building = (!skip).then(|| crate::index_build::building(write_txn, id.clone()));
    if let Some(building) = building.as_mut() {
        let (mut keys, mut large, mut values) = (0, false, 0);
        if let Some(room) = crate::index_build::headroom(write_txn, &id) {
            let counted = rebuild_keys(
                row_table,
                index_table,
                schema,
                tenant_id,
                target,
                signature,
                limits,
                room,
            )?;
            match counted {
                Some(n) if !crate::index_build::was_refused_at(write_txn, &id, n.keys) => {
                    (keys, large, values) = (n.keys, room.is_large(&n), n.values);
                }
                _ => skip = true,
            }
        }
        if !skip {
            building.write(keys, large, values);
        }
    }
    if skip {
        crate::index_build::skip(write_txn, id);
        // 以前の版へ戻したときなどに署名が一致して、作りかけや古い中身を使わないように消す。
        let marker = (tenant_id, MARKER_SUBKEY.as_slice());
        if index_table.get(marker).map_err(storage_error)?.is_some() {
            index_table.remove(marker).map_err(storage_error)?;
        }
        return Ok(Ensured::Skipped);
    }
    while clear_tenant_chunk(index_table, tenant_id)? {
        check_build()?;
    }

    let start = std::ops::Bound::Included(row_key(tenant_id, RowId::from_index_raw(0)));
    let end = std::ops::Bound::Included(row_key(tenant_id, RowId::from_index_raw(u64::MAX)));
    {
        let iter = row_table
            .range::<(&str, u64)>((start, end))
            .map_err(storage_error)?;
        for entry in iter {
            check_build()?;
            let (k, v) = entry.map_err(storage_error)?;
            let (key_tenant, id) = split_row_key(k.value());
            if key_tenant != tenant_id {
                break;
            }
            let entries = row_entries(schema, target, v.value(), limits)?;
            write_fresh(index_table, tenant_id, id, &entries)?;
        }
    }
    index_table
        .insert(
            (tenant_id, MARKER_SUBKEY.as_slice()),
            marker_value(signature).as_slice(),
        )
        .map_err(storage_error)?;
    if let Some(building) = building.as_mut() {
        building.finish();
    }
    Ok(Ensured::Rebuilt)
}

/// 作り直しの途中の確認点。文の期限・取り消しでも止める。
fn check_build() -> Result<(), TenantWriteError> {
    crate::interrupt::check_reason_at("gin_index_build")
        .map_err(|r| TenantWriteError::Catalog(crate::catalog::CatalogError::Interrupted(r)))
}

/// 作り直しが消す・書くキーと値が `room` に収まれば、そのキーの数を返す。何も書かない。消して書き直すキーは
/// 1 回だけ数える。
#[allow(clippy::too_many_arguments)]
fn rebuild_keys<R>(
    row_table: &R,
    index_table: &IndexTable<'_>,
    schema: &TableSchema,
    tenant_id: &str,
    target: &Target,
    signature: &[u8],
    limits: &GinLimits,
    room: crate::storage::change_log::Headroom,
) -> Result<Option<crate::storage::change_log::Size>, TenantWriteError>
where
    R: ReadableTable<(&'static str, u64), &'static [u8]>,
{
    let size = |sub: &[u8]| <(&str, &[u8]) as redb::Value>::as_bytes(&(tenant_id, sub)).len();
    let mut total = crate::storage::change_log::Size::default();
    let mut scanned = 0;
    let mut step = || {
        let done = scanned;
        scanned += 1;
        crate::index_build::check_between_chunks(done, "gin_index_count")
            .map_err(|r| TenantWriteError::Catalog(crate::catalog::CatalogError::Interrupted(r)))
    };
    let start = (tenant_id, [].as_slice());
    let end = (tenant_id, [0xffu8].as_slice());
    for entry in index_table
        .range::<(&str, &[u8])>(start..end)
        .map_err(storage_error)?
    {
        step()?;
        let (k, _) = entry.map_err(storage_error)?;
        // 消す分として数え、下で書き直すと分かったら書く分へ移す。
        total.keys = total.keys.saturating_add(1);
        total.removes = total.removes.saturating_add(1);
        total.key_bytes = total.key_bytes.saturating_add(size(k.value().1));
        if !room.fits(&total) {
            return Ok(None);
        }
    }
    let first = row_key(tenant_id, RowId::from_index_raw(0));
    let last = row_key(tenant_id, RowId::from_index_raw(u64::MAX));
    for entry in row_table
        .range::<(&str, u64)>(first..=last)
        .map_err(storage_error)?
    {
        step()?;
        let (k, v) = entry.map_err(storage_error)?;
        let (key_tenant, id) = split_row_key(k.value());
        if key_tenant != tenant_id {
            break;
        }
        let entries = row_entries(schema, target, v.value(), limits)?;
        if entries.is_empty() {
            continue;
        }
        let mut subs = Vec::with_capacity(entries.len().saturating_add(1));
        for e in &entries {
            subs.push(posting_subkey(e, id)?);
        }
        subs.push(reverse_subkey(id));
        total.values = total.values.saturating_add(encode_reverse(&entries)?.len());
        for sub in subs {
            let existing = index_table
                .get((tenant_id, sub.as_slice()))
                .map_err(storage_error)?
                .is_some();
            if existing {
                total.removes = total.removes.saturating_sub(1);
            } else {
                total.keys = total.keys.saturating_add(1);
                total.key_bytes = total.key_bytes.saturating_add(size(&sub));
            }
        }
        if !room.fits(&total) {
            return Ok(None);
        }
    }
    // マーカーの 1 キー。
    total.keys = total.keys.saturating_add(1);
    total.key_bytes = total.key_bytes.saturating_add(size(&MARKER_SUBKEY));
    total.values = total.values.saturating_add(marker_value(signature).len());
    Ok(room.fits(&total).then_some(total))
}

/// 読み取り側（`sql::gin_scan`）の窓口。宣言と実スキーマから書き込み側と**同じ**シグネチャを組み立て、
/// テナントのマーカーを読み取り専用で照合する（形式版とシグネチャの完全一致。D9）。書き込み側の
/// [`signature`]・[`marker_matches`] を共有するため、読み取り側が独自のマーカー規則を持たない。
pub(crate) struct GinIndexProbe {
    signature: Vec<u8>,
}

impl GinIndexProbe {
    /// 宣言 `decl` を `schema` の実列へ解決してシグネチャを作る。列が無い・jsonb でない場合は内部矛盾
    /// （通常は起きない）で、呼び出し側は固定文言の内部エラーとして fail-closed に拒否する。
    pub(crate) fn for_read(
        schema: &TableSchema,
        decl: &DeclaredGinIndex,
    ) -> Result<Self, TenantWriteError> {
        let target = resolve_target(schema, decl)?;
        Ok(Self {
            signature: signature(&target)?,
        })
    }

    /// テナント `tenant` の索引が現在の宣言で構築済みか。マーカー不在・不一致は `false`
    /// （遅延再構築前の状態。呼び出し側は行範囲の走査へ縮退する）。
    pub(crate) fn marker_valid<I>(
        &self,
        index: &I,
        tenant: &str,
    ) -> Result<bool, redb::StorageError>
    where
        I: ReadableTable<(&'static str, &'static [u8]), &'static [u8]>,
    {
        Ok(match index.get((tenant, MARKER_SUBKEY.as_slice()))? {
            Some(guard) => marker_matches(guard.value(), &self.signature),
            None => false,
        })
    }
}

/// エントリ `entry` のポスティング範囲 `[0x01][len: u16 BE][entry][rowid 0..=MAX]` の下端・上端
/// （閉区間のサブキー）。エントリ長が `u16` に収まらなければ `None`（索引不可。抽出側の上限で
/// 通常は起きない）。長さ接頭辞により、`a` の範囲に `ab` のポスティングは入らない。
pub(crate) fn posting_range_bounds(entry: &[u8]) -> Option<(Vec<u8>, Vec<u8>)> {
    let len = u16::try_from(entry.len()).ok()?;
    let mut prefix = Vec::with_capacity(3 + entry.len() + 8);
    prefix.push(POSTING_TAG);
    prefix.extend_from_slice(&len.to_be_bytes());
    prefix.extend_from_slice(entry);
    let mut lo = prefix.clone();
    lo.extend_from_slice(&0u64.to_be_bytes());
    let mut hi = prefix;
    hi.extend_from_slice(&u64::MAX.to_be_bytes());
    Some((lo, hi))
}

/// ポスティングのサブキーから rowid を復号する。サブキーが `entry` の範囲の形（長さ・接頭辞）に
/// 完全一致しない場合は `None`（破損。呼び出し側は固定文言の内部エラーで fail-closed にする）。
pub(crate) fn decode_posting_rowid(subkey: &[u8], entry: &[u8]) -> Option<RowId> {
    let len = u16::try_from(entry.len()).ok()?;
    let prefix_len = 3usize.checked_add(entry.len())?;
    if subkey.len() != prefix_len.checked_add(8)?
        || subkey.first() != Some(&POSTING_TAG)
        || subkey.get(1..3) != Some(len.to_be_bytes().as_slice())
        || subkey.get(3..prefix_len) != Some(entry)
    {
        return None;
    }
    let raw: [u8; 8] = subkey.get(prefix_len..)?.try_into().ok()?;
    Some(RowId::from_index_raw(u64::from_be_bytes(raw)))
}

/// 書き込んだ行 `written_ids`（同一テナント）のエントリを、宣言済みの全 GIN 索引へ反映する
/// （`constraint::enforce_row_constraints_in_txn` から呼ばれる維持の唯一の入口）。マーカーが無効な
/// テナントは先に自テナントの既存行から再構築する。読み戻せない id は削除扱いで後片付けする。
/// 上限超過は [`TenantWriteError::GinIndexEntryLimitExceeded`]（呼び出し元は commit しない）。
pub(crate) fn maintain_rows_in_txn(
    write_txn: &redb::WriteTransaction,
    table_name: &str,
    schema: &TableSchema,
    tenant_id: &str,
    written_ids: &[RowId],
    decls: &[DeclaredGinIndex],
    limits: &GinLimits,
) -> Result<(), TenantWriteError> {
    if written_ids.is_empty() || decls.is_empty() {
        return Ok(());
    }
    let row_table_name = user_rows_table_name(table_name);
    let row_table = write_txn
        .open_table_logged(user_rows_table_def(&row_table_name))
        .map_err(crate::catalog::map_row_table_error)?;
    for decl in decls {
        let target = resolve_target(schema, decl)?;
        let sig = signature(&target)?;
        let gin_table_name = user_gin_table_name(&decl.index_name);
        let mut index_table = write_txn
            .open_table_logged(user_gin_table_def(&gin_table_name))
            .map_err(table_error)?;
        let ensured = ensure_tenant_index(
            write_txn,
            &row_table,
            &mut index_table,
            schema,
            tenant_id,
            table_name,
            &decl.index_name,
            &target,
            &sig,
            limits,
        )?;
        // 保つ行の上限（この rowid より前）。`None` は全部。
        let mut before: Option<u64> = None;
        match ensured {
            Ensured::Current => {}
            Ensured::Rebuilt => continue,
            Ensured::Skipped => before = Some(0),
            Ensured::Partial(next) => {
                let id = IndexId {
                    kind: IndexKind::GinPartial,
                    table: table_name.to_string(),
                    name: decl.index_name.clone(),
                    tenant: tenant_id.to_string(),
                };
                let keep = split::can_maintain(
                    write_txn,
                    &row_table,
                    &index_table,
                    schema,
                    &target,
                    &id,
                    written_ids,
                    next,
                    limits,
                )?;
                before = Some(if keep { next.to_index_raw() } else { 0 });
                if !keep {
                    index_table
                        .remove((tenant_id, MARKER_SUBKEY.as_slice()))
                        .map_err(storage_error)?;
                    crate::index_build::restarted_gin(
                        write_txn,
                        tenant_id,
                        table_name,
                        &decl.index_name,
                    );
                }
            }
        }
        if before.is_some() {
            crate::index_build::defer_gin(write_txn, tenant_id, table_name, &decl.index_name);
        }
        for &id in written_ids {
            let entries = {
                match row_table
                    .get(row_key(tenant_id, id))
                    .map_err(crate::catalog::CatalogError::from)?
                {
                    Some(guard) => Some(row_entries(schema, &target, guard.value(), limits)?),
                    None => None,
                }
            };
            // 保たない行でも、値の上限は上の抽出で確かめている。
            if before.is_some_and(|before| id.to_index_raw() >= before) {
                continue;
            }
            match entries {
                Some(entries) => apply_row(&mut index_table, tenant_id, id, &entries)?,
                None => forget_row(&mut index_table, tenant_id, id)?,
            }
        }
    }
    Ok(())
}

/// 削除された行 `ids`（同一テナント）が所有していたポスティングを後片付けする（衛生措置。呼び出し漏れは
/// 正しさに影響しない）。索引テーブルのみを開き行ストアには触れないため、行ストアの可変ハンドルを
/// 保持したまま呼べる。物理テーブルが未作成なら何もしない（作成しない）。
pub(crate) fn forget_rows_in_txn(
    write_txn: &redb::WriteTransaction,
    tenant_id: &str,
    ids: &[RowId],
    decls: &[DeclaredGinIndex],
) -> Result<(), TenantWriteError> {
    if ids.is_empty() || decls.is_empty() {
        return Ok(());
    }
    for decl in decls {
        let gin_table_name = user_gin_table_name(&decl.index_name);
        if !index_table_exists(write_txn, &gin_table_name)? {
            continue;
        }
        let mut index_table = write_txn
            .open_table_logged(user_gin_table_def(&gin_table_name))
            .map_err(table_error)?;
        for &id in ids {
            forget_row(&mut index_table, tenant_id, id)?;
        }
    }
    Ok(())
}

/// TRUNCATE で行を全削除したテナントの索引を空にし、現在のシグネチャでマーカーを書き直す（空の索引として
/// 完全な状態にする）。他テナントの範囲には触れない。物理テーブルが未作成なら何もしない（作成しない）。
pub(crate) fn clear_tenant_in_txn(
    write_txn: &redb::WriteTransaction,
    schema: &TableSchema,
    tenant_id: &str,
    decls: &[DeclaredGinIndex],
) -> Result<(), TenantWriteError> {
    for decl in decls {
        let gin_table_name = user_gin_table_name(&decl.index_name);
        if !index_table_exists(write_txn, &gin_table_name)? {
            continue;
        }
        let target = resolve_target(schema, decl)?;
        let sig = signature(&target)?;
        let mut index_table = write_txn
            .open_table_logged(user_gin_table_def(&gin_table_name))
            .map_err(table_error)?;
        while clear_tenant_chunk(&mut index_table, tenant_id)? {}
        index_table
            .insert(
                (tenant_id, MARKER_SUBKEY.as_slice()),
                marker_value(&sig).as_slice(),
            )
            .map_err(storage_error)?;
    }
    Ok(())
}

/// 列の改名で、GIN 索引を作り直さずに使い続けられるようにする（全テナント分。Issue #4669）。
/// ポスティングは列名を含まないので、マーカーだけを付け替える。`catalog.rs` の `RENAME COLUMN` が、宣言を
/// 書き換えた後の `decls` で呼ぶ。
///
/// 改名前の署名と一致するマーカーだけを付け替え、一致しないものは消す。残すと、後の改名で署名が偶然一致し、
/// 欠けた索引を有効と誤認しうる（fail-closed）。書くのはテナントごとに 1 キー。
pub(crate) fn carry_markers_over_column_rename(
    write_txn: &redb::WriteTransaction,
    decls: &[DeclaredGinIndex],
    old_name: &str,
    new_name: &str,
) -> Result<(), CatalogError> {
    let invalid = |_| CatalogError::Invalid("gin index column name is too long".to_string());
    for decl in decls.iter().filter(|d| d.column == new_name) {
        let old = signature_of(decl.opclass, old_name).map_err(invalid)?;
        let new = signature_of(decl.opclass, new_name).map_err(invalid)?;
        let name = user_gin_table_name(&decl.index_name);
        // `open_table` は無い表を作るので、先に確かめる。
        let exists = crate::storage::table_listing::redb_table_exists(
            write_txn,
            &name,
            Some("rename_column_gin_index"),
        )
        .map_err(crate::storage::table_listing::TableListingError::into_catalog)?;
        if !exists {
            continue;
        }
        let mut index_table = write_txn.open_table_logged(user_gin_table_def(&name))?;
        let mut after = String::new();
        loop {
            crate::interrupt::check_reason_at("rename_column_gin_markers")
                .map_err(CatalogError::Interrupted)?;
            // ポスティングは読み飛ばし、テナント名だけを範囲検索で 1 つずつ引く。
            let start = std::ops::Bound::Included((after.as_str(), [].as_slice()));
            let tenant = match index_table
                .range::<(&str, &[u8])>((start, std::ops::Bound::Unbounded))?
                .next()
            {
                Some(entry) => entry?.0.value().0.to_string(),
                None => break,
            };
            let key = (tenant.as_str(), MARKER_SUBKEY.as_slice());
            let carried = index_table.get(key)?.map(|guard| {
                if marker_matches(guard.value(), &old) {
                    return Some(marker_value(&new));
                }
                split::parse_partial(guard.value(), &old)
                    .map(|next| split::partial_marker(next, &new))
            });
            match carried {
                Some(Some(value)) => {
                    index_table.insert(key, value.as_slice())?;
                }
                Some(None) => {
                    index_table.remove(key)?;
                }
                None => {}
            }
            after = tenant;
            after.push('\0');
        }
    }
    Ok(())
}

/// `CREATE INDEX ... USING gin` の初回構築。同じ write txn の中で全テナント・全可視性の行を 1 回だけ
/// ストリーミング走査し、行ごとの抽出・上限検証・ポスティング書き込みを行い、テナントごとに走査を終えた
/// 時点でマーカーを書く。行テーブルが未作成なら 0 行として扱う。構築の前に同名の残骸（削除済み索引の
/// 物理テーブル）を捨てる。上限超過は [`TenantWriteError::GinIndexEntryLimitExceeded`]（呼び出し元は
/// commit しない。副作用ゼロ）。
pub(crate) fn build_all_tenants_in_txn(
    write_txn: &redb::WriteTransaction,
    table_name: &str,
    schema: &TableSchema,
    decl: &DeclaredGinIndex,
    limits: &GinLimits,
) -> Result<(), TenantWriteError> {
    let gin_table_name = user_gin_table_name(&decl.index_name);
    write_txn
        .delete_table_logged(user_gin_table_def(&gin_table_name))
        .map_err(table_error)?;
    let target = resolve_target(schema, decl)?;
    let sig = signature(&target)?;
    let row_table_name = user_rows_table_name(table_name);
    let row_table = match write_txn.open_table_logged(user_rows_table_def(&row_table_name)) {
        Ok(t) => t,
        // 行テーブル未作成は行 0 件として扱う（マーカーは各テナントの初回書き込みで遅延構築される）。
        Err(redb::TableError::TableDoesNotExist(_)) => return Ok(()),
        Err(e) => {
            return Err(TenantWriteError::Catalog(
                crate::catalog::map_row_table_error(e),
            ))
        }
    };
    let mut index_table = write_txn
        .open_table_logged(user_gin_table_def(&gin_table_name))
        .map_err(table_error)?;
    let marker = marker_value(&sig);
    let mut current_tenant: Option<String> = None;
    for entry in row_table.iter().map_err(storage_error)? {
        // Issue #3314: 既存行の走査中も文の期限・切断検出を確認する（commit 前の `Err`。副作用ゼロ）。
        crate::interrupt::check_reason()
            .map_err(|r| TenantWriteError::Catalog(crate::catalog::CatalogError::Interrupted(r)))?;
        let (k, v) = entry.map_err(storage_error)?;
        let (tenant, id) = split_row_key(k.value());
        if current_tenant.as_deref() != Some(tenant) {
            if let Some(prev) = current_tenant.take() {
                index_table
                    .insert((prev.as_str(), MARKER_SUBKEY.as_slice()), marker.as_slice())
                    .map_err(storage_error)?;
            }
            current_tenant = Some(tenant.to_string());
        }
        let entries = row_entries(schema, &target, v.value(), limits)?;
        write_fresh(&mut index_table, tenant, id, &entries)?;
    }
    if let Some(last) = current_tenant {
        index_table
            .insert((last.as_str(), MARKER_SUBKEY.as_slice()), marker.as_slice())
            .map_err(storage_error)?;
    }
    Ok(())
}

/// 診断 API（`EngineCore::verify_gin_index_read_only`）の本体。自テナントの索引を**読み取り専用**で検証し、
/// マーカーの一致・欠落ポスティング数・stale 数を返す。再構築も書き込みもしない。`index_table` が `None`
/// （物理テーブル未作成）はマーカー無効・全エントリ欠落として扱う。
pub(crate) fn audit_tenant_read_only<R, I>(
    row_table: &R,
    index_table: Option<&I>,
    schema: &TableSchema,
    tenant_id: &str,
    decl: &DeclaredGinIndex,
    limits: &GinLimits,
) -> Result<GinIndexAudit, TenantWriteError>
where
    R: ReadableTable<(&'static str, u64), &'static [u8]>,
    I: ReadableTable<(&'static str, &'static [u8]), &'static [u8]>,
{
    let target = resolve_target(schema, decl)?;
    let sig = signature(&target)?;

    // 生存行から「あるべき」ポスティングと逆引きを導出する。
    let mut expected_postings: HashSet<Vec<u8>> = HashSet::new();
    let mut expected_reverse: HashMap<RowId, Vec<u8>> = HashMap::new();
    let start = std::ops::Bound::Included(row_key(tenant_id, RowId::from_index_raw(0)));
    let end = std::ops::Bound::Included(row_key(tenant_id, RowId::from_index_raw(u64::MAX)));
    for entry in row_table
        .range::<(&str, u64)>((start, end))
        .map_err(storage_error)?
    {
        let (k, v) = entry.map_err(storage_error)?;
        let (key_tenant, id) = split_row_key(k.value());
        if key_tenant != tenant_id {
            break;
        }
        let entries = row_entries(schema, &target, v.value(), limits)?;
        if entries.is_empty() {
            continue;
        }
        for e in &entries {
            expected_postings.insert(posting_subkey(e, id)?);
        }
        expected_reverse.insert(id, encode_reverse(&entries)?);
    }

    let mut marker_valid = false;
    let mut stale = 0usize;
    if let Some(index_table) = index_table {
        marker_valid = match index_table
            .get((tenant_id, MARKER_SUBKEY.as_slice()))
            .map_err(storage_error)?
        {
            Some(guard) => marker_matches(guard.value(), &sig),
            None => false,
        };
        let lo = std::ops::Bound::Included((tenant_id, [POSTING_TAG].as_slice()));
        let hi = std::ops::Bound::Excluded((tenant_id, [REVERSE_TAG + 1].as_slice()));
        for entry in index_table
            .range::<(&str, &[u8])>((lo, hi))
            .map_err(storage_error)?
        {
            let (k, v) = entry.map_err(storage_error)?;
            let (key_tenant, subkey) = k.value();
            if key_tenant != tenant_id {
                break;
            }
            match subkey.first() {
                Some(&POSTING_TAG) => {
                    if !expected_postings.remove(subkey) {
                        stale += 1;
                    }
                }
                Some(&REVERSE_TAG) => {
                    let raw: [u8; 8] = subkey
                        .get(1..)
                        .and_then(|s| s.try_into().ok())
                        .ok_or_else(|| internal("gin index reverse key has unexpected length"))?;
                    let id = RowId::from_index_raw(u64::from_be_bytes(raw));
                    match expected_reverse.remove(&id) {
                        Some(expected) if expected.as_slice() == v.value() => {}
                        _ => stale += 1,
                    }
                }
                _ => {}
            }
        }
    }
    Ok(GinIndexAudit {
        marker_valid,
        missing: expected_postings.len(),
        stale,
    })
}

/// 整合検査（`storage::integrity`。RECOVER-13 のポインタ）向けの、テナント 1 つ分の GIN 相当索引の
/// 読み取り専用監査。[`audit_tenant_read_only`] と同じ意味の件数を返すが、期待ポスティングの集合を
/// メモリに溜めず、行→索引（点照会）と索引→行（行の読み戻し）で確かめるため、メモリはテナントの行数に
/// 比例しない。マーカーが無効なときは遅延再構築の待ちとして件数 0 を返す（索引は読まれない設計）。
/// 逆引きは衛生用で正しさに関与しないため対象外。`unevaluable` は抽出できず突き合わせられなかった件数。
pub(crate) fn audit_tenant_streaming<R, I>(
    row_table: &R,
    index_table: Option<&I>,
    schema: &TableSchema,
    tenant_id: &str,
    decl: &DeclaredGinIndex,
    limits: &GinLimits,
) -> Result<(GinIndexAudit, u64), TenantWriteError>
where
    R: ReadableTable<(&'static str, u64), &'static [u8]>,
    I: ReadableTable<(&'static str, &'static [u8]), &'static [u8]>,
{
    let target = resolve_target(schema, decl)?;
    let sig = signature(&target)?;
    let mut audit = GinIndexAudit {
        marker_valid: false,
        missing: 0,
        stale: 0,
    };
    let mut unevaluable = 0u64;
    let Some(index_table) = index_table else {
        return Ok((audit, unevaluable));
    };
    audit.marker_valid = match index_table
        .get((tenant_id, MARKER_SUBKEY.as_slice()))
        .map_err(storage_error)?
    {
        Some(guard) => marker_matches(guard.value(), &sig),
        None => false,
    };
    if !audit.marker_valid {
        return Ok((audit, unevaluable));
    }

    let start = std::ops::Bound::Included(row_key(tenant_id, RowId::from_index_raw(0)));
    let end = std::ops::Bound::Included(row_key(tenant_id, RowId::from_index_raw(u64::MAX)));
    for entry in row_table
        .range::<(&str, u64)>((start, end))
        .map_err(storage_error)?
    {
        let (k, v) = entry.map_err(storage_error)?;
        let (key_tenant, id) = split_row_key(k.value());
        if key_tenant != tenant_id {
            break;
        }
        let Ok(entries) = row_entries(schema, &target, v.value(), limits) else {
            unevaluable = unevaluable.saturating_add(1);
            continue;
        };
        for e in &entries {
            let Ok(sub) = posting_subkey(e, id) else {
                unevaluable = unevaluable.saturating_add(1);
                continue;
            };
            if index_table
                .get((tenant_id, sub.as_slice()))
                .map_err(storage_error)?
                .is_none()
            {
                audit.missing = audit.missing.saturating_add(1);
            }
        }
    }

    let lo = std::ops::Bound::Included((tenant_id, [POSTING_TAG].as_slice()));
    let hi = std::ops::Bound::Excluded((tenant_id, [REVERSE_TAG].as_slice()));
    for entry in index_table
        .range::<(&str, &[u8])>((lo, hi))
        .map_err(storage_error)?
    {
        let (k, _) = entry.map_err(storage_error)?;
        let (key_tenant, subkey) = k.value();
        if key_tenant != tenant_id {
            break;
        }
        // `[0x01][entry_len: u16 BE][entry][rowid: u64 BE]` を分解する。
        let parsed = subkey.len().checked_sub(8).and_then(|split| {
            let rowid = <[u8; 8]>::try_from(subkey.get(split..)?).ok()?;
            let entry = subkey.get(3..split)?;
            // 宣言された長さと実際の entry 長が一致しないキーは壊れている。
            let declared = u16::from_be_bytes(<[u8; 2]>::try_from(subkey.get(1..3)?).ok()?);
            (usize::from(declared) == entry.len())
                .then_some((entry, RowId::from_index_raw(u64::from_be_bytes(rowid))))
        });
        let Some((posting_entry, owner)) = parsed else {
            unevaluable = unevaluable.saturating_add(1);
            continue;
        };
        match row_table
            .get(row_key(tenant_id, owner))
            .map_err(storage_error)?
        {
            None => audit.stale = audit.stale.saturating_add(1),
            Some(guard) => match row_entries(schema, &target, guard.value(), limits) {
                Ok(entries) => {
                    if !entries.contains(posting_entry) {
                        audit.stale = audit.stale.saturating_add(1);
                    }
                }
                Err(_) => unevaluable = unevaluable.saturating_add(1),
            },
        }
    }
    Ok((audit, unevaluable))
}

/// テナントのマーカーを消して、索引を未完成の状態にする（読み取りの縮退を試験する）。
#[cfg(test)]
pub(crate) fn remove_marker_for_test(db: &redb::Database, index_name: &str, tenant: &str) {
    let name = user_gin_table_name(index_name);
    let txn = db.begin_write().expect("write");
    txn.open_table(user_gin_table_def(&name))
        .expect("index table")
        .remove((tenant, MARKER_SUBKEY.as_slice()))
        .expect("remove");
    txn.commit().expect("commit");
}

#[cfg(test)]
mod rename_tests;
#[cfg(test)]
mod split_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reverse_value_round_trips() {
        let mut set = BTreeSet::new();
        set.insert(vec![0x01, b'a']);
        set.insert(vec![0x02, 3, b'1']);
        let enc = encode_reverse(&set).unwrap();
        assert_eq!(decode_reverse(&enc).unwrap(), set);
        assert_eq!(
            decode_reverse(&encode_reverse(&BTreeSet::new()).unwrap()).unwrap(),
            BTreeSet::new()
        );
    }

    #[test]
    fn reverse_value_rejects_corruption() {
        let mut set = BTreeSet::new();
        set.insert(vec![0x01, b'a']);
        let enc = encode_reverse(&set).unwrap();
        // 切り詰め・余剰・件数の過大申告・長さの過大申告はすべて拒否する。
        assert!(decode_reverse(&enc[..enc.len() - 1]).is_err());
        let mut extra = enc.clone();
        extra.push(0);
        assert!(decode_reverse(&extra).is_err());
        assert!(decode_reverse(&[0, 0, 0xff, 0xff]).is_err());
        assert!(decode_reverse(&[0, 0, 0, 1, 0xff, 0xff]).is_err());
        assert!(decode_reverse(&[]).is_err());
    }

    #[test]
    fn posting_subkey_is_prefix_free_between_keys() {
        let id = RowId::from_index_raw(7);
        let a = posting_subkey(&[0x01, b'a'], id).unwrap();
        let ab = posting_subkey(&[0x01, b'a', b'b'], id).unwrap();
        // 長さ接頭辞により、`a` の範囲（接頭辞 `[0x01][len(a)][a]`）に `ab` は入らない。
        let a_prefix = &a[..a.len() - 8];
        assert!(!ab.starts_with(a_prefix));
        assert_eq!(&a[a.len() - 8..], &7u64.to_be_bytes());
    }

    #[test]
    fn marker_requires_exact_version_and_signature() {
        let sig = vec![1, 1, b'c', COLUMN_TYPE_TAG_JSONB];
        let value = marker_value(&sig);
        assert!(marker_matches(&value, &sig));
        assert!(!marker_matches(
            &value,
            &[2, 1, b'c', COLUMN_TYPE_TAG_JSONB]
        ));
        assert!(!marker_matches(&value[..value.len() - 1], &sig));
        let mut other_version = value.clone();
        other_version[3] ^= 1;
        assert!(!marker_matches(&other_version, &sig));
    }

    #[test]
    fn posting_range_is_prefix_free_and_rowid_round_trips() {
        let a = vec![0x01, b'a'];
        let ab = vec![0x01, b'a', b'b'];
        let (lo, hi) = posting_range_bounds(&a).unwrap();
        let in_range = |sub: &[u8]| lo.as_slice() <= sub && sub <= hi.as_slice();
        let id = RowId::from_index_raw(7);
        assert!(in_range(&posting_subkey(&a, id).unwrap()));
        assert!(!in_range(&posting_subkey(&ab, id).unwrap()));
        assert!(in_range(
            &posting_subkey(&a, RowId::from_index_raw(u64::MAX)).unwrap()
        ));
        assert_eq!(
            decode_posting_rowid(&posting_subkey(&a, id).unwrap(), &a),
            Some(id)
        );
        // 別エントリの形・切り詰め・余剰・別タグは拒否する。
        assert_eq!(
            decode_posting_rowid(&posting_subkey(&ab, id).unwrap(), &a),
            None
        );
        let good = posting_subkey(&a, id).unwrap();
        assert_eq!(decode_posting_rowid(&good[..good.len() - 1], &a), None);
        let mut extra = good.clone();
        extra.push(0);
        assert_eq!(decode_posting_rowid(&extra, &a), None);
        let mut other_tag = good.clone();
        other_tag[0] = REVERSE_TAG;
        assert_eq!(decode_posting_rowid(&other_tag, &a), None);
        assert_eq!(decode_posting_rowid(&[], &a), None);
    }
}
