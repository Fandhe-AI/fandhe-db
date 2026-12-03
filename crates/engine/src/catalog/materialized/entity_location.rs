//! matview の実体（メタ・行表）の置き場所を (名前, 世代, 文脈キー) で決める唯一のモジュール
//! （TABLE-42 のポインタ。Issue #3937。設計記録: `docs/design/matview-materialization-boundary.md` の 3.6・5.1 節）。
//!
//! 役割: 実体に触れる全経路（`materialized.rs` の読み書き・削除・一意性の走査、`unique_validity.rs`、
//! `storage/integrity.rs`、`catalog/ddl_export.rs`）が、メタ表のキー・行表の名前・メタ値の符号化をここ経由で
//! 組み立てる。世代は定義 blob（[`super::lineage`]）から引き、`MaterializedViewDef` や SQL 層には通さない。
//!
//! 置き場所:
//! - メタ: [`GENERATION_ENTITY_META_TABLE`]。キーは (名前, `[世代 u64 BE][ContextKey のバイト列]`)、
//!   値は v2 の `[2][版 u64 LE][row_count u64 LE]`。
//! - 行表: `matview_rows/{名前}/{世代の 10 進の正規形}`。表内のキーは (ContextKey, 順序) のまま。
//! - 旧レイアウト（世代の導入前）: [`LEGACY_ENTITY_META_TABLE`]（v1 値）と `matview_rows/{名前}`。物理的にはそのまま
//!   残し、読まない・書かない。消す経路と整合検査・一意性の走査だけが触れる。#3938 の移行は定義ごとの帰属の
//!   記録を足し、[`resolve_in`] の 1 か所で旧レイアウトを指せばよい（行・メタを書き直さない）。
//!
//! 型の組: メタ・行表とも既存の型の組（`(&str, &[u8]) -> &[u8]`・`(&[u8], u64) -> &[u8]`）なので、変更ログ・
//! バックアップ・レプリケーション・整合検査の型の組の一覧（`storage/table_image.rs` の `SHAPES`）は変わらない。
//!
//! テナント境界（P0）: 読み取りは (名前, 現行の世代, 自分の文脈キー) の完全一致だけ。世代・版・件数を
//! エラー文言へ出さない（固定の英語）。範囲走査は消去と一意性の走査・有効化だけが使い、値を外へ返さない。

use redb::{ReadableTable, TableDefinition};

use super::lineage::{read_lineage_in, MatviewLineage};
use super::{corrupt, ContextKey, MAX_MATVIEW_CONTEXTS};
use crate::catalog::{CatalogError, Result};
use crate::result_limits::MAX_RESULT_ROWS_HARD_CAP;
use crate::storage::read_source::ReadSource;

/// 世代つきの実体のメタ表。キーは (名前, `[世代 u64 BE][ContextKey のバイト列]`)。
pub(super) const GENERATION_ENTITY_META_TABLE: TableDefinition<(&str, &[u8]), &[u8]> =
    TableDefinition::new("matview_generation_entities");

/// 世代の導入前のメタ表（旧レイアウト。v1 値 `[1][row_count u64 LE]`）。読まない・書かない。
pub(super) const LEGACY_ENTITY_META_TABLE: TableDefinition<(&str, &[u8]), &[u8]> =
    TableDefinition::new("matview_entities");

/// 行表名の接頭辞（旧レイアウトも世代つきも共通）。
pub(crate) const ROWS_TABLE_PREFIX: &str = "matview_rows/";

/// メタ値 v2 の形式番号。
const META_FORMAT_V2: u8 = 2;
/// メタ値 v2 の長さ（`[形式 u8][版 u64][row_count u64]`）。
const META_V2_LEN: usize = 17;
/// メタキーの世代の長さ（u64 BE）。
const GENERATION_PREFIX_LEN: usize = 8;

/// 実体の置き場所（名前と世代）。世代は 1 以上（0 は未帰属で置き場所を持たない）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct EntityLocation<'a> {
    name: &'a str,
    generation: u64,
}

impl<'a> EntityLocation<'a> {
    /// 世代が 1 以上のときだけ置き場所を作る（消す経路が、定義から引いた世代で行表名を組むために使う）。
    pub(super) fn at(name: &'a str, generation: u64) -> Option<Self> {
        (generation != 0).then_some(Self { name, generation })
    }

    pub(super) fn generation(&self) -> u64 {
        self.generation
    }

    /// メタ表の 2 つ目の成分（`[世代 BE][文脈キー]`）。
    pub(super) fn meta_key(&self, key: &ContextKey) -> Vec<u8> {
        let mut out =
            Vec::with_capacity(GENERATION_PREFIX_LEN.saturating_add(key.as_bytes().len()));
        out.extend_from_slice(&self.generation.to_be_bytes());
        out.extend_from_slice(key.as_bytes());
        out
    }

    /// 現行の世代の行表名。明示トランザクションの読み取り集合へ記録する（SQL-38・Issue #2404）。
    pub(super) fn rows_table_name(&self) -> String {
        crate::sql::read_set::record(self.name);
        format!("{ROWS_TABLE_PREFIX}{}/{}", self.name, self.generation)
    }
}

/// 旧レイアウトの行表名（世代の導入前。消去・検査・一意性の走査だけが使う）。
pub(super) fn legacy_rows_table_name(name: &str) -> String {
    crate::sql::read_set::record(name);
    format!("{ROWS_TABLE_PREFIX}{name}")
}

/// 定義から引いた実体の置き場所の解決結果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Resolved<'a> {
    /// 定義が無い。
    NoDefinition,
    /// 世代 0（旧形式 v1 の定義。#3938 が帰属させるまで実体を読まず・書かない）。
    Unattributed,
    /// 現行の世代の置き場所と、定義の版。
    At(EntityLocation<'a>, u64),
}

/// `src` のスナップショットで `name` の置き場所を解決する（定義の点 `get` 1 回）。
pub(super) fn resolve_in<'a, S: ReadSource>(src: &S, name: &'a str) -> Result<Resolved<'a>> {
    Ok(match read_lineage_in(src, name)? {
        None => Resolved::NoDefinition,
        Some(l) => resolved_of(name, l),
    })
}

/// 定義の世代・版から解決結果を作る（定義 blob を既に読んだ経路が使う）。
pub(super) fn resolved_of(name: &str, lineage: MatviewLineage) -> Resolved<'_> {
    if lineage.generation == 0 {
        Resolved::Unattributed
    } else {
        Resolved::At(
            EntityLocation {
                name,
                generation: lineage.generation,
            },
            lineage.version,
        )
    }
}

/// 書き込み用の解決。世代 0・定義なしは固定文言の `CorruptSchema`（#3938 が帰属させられない実体を書かない）。
pub(super) fn resolve_for_write<'a, S: ReadSource>(
    src: &S,
    name: &'a str,
) -> Result<(EntityLocation<'a>, u64)> {
    match resolve_in(src, name)? {
        Resolved::At(loc, version) => Ok((loc, version)),
        _ => Err(unattributed()),
    }
}

/// 世代 0 の書き込みを拒否する固定文言（世代・名前・件数を含めない）。
pub(super) fn unattributed() -> CatalogError {
    corrupt("materialized view entities are not attributed to a generation")
}

/// 現行の世代（未帰属・定義なしは 0）。消す経路が使う。
pub(super) fn current_generation_in<S: ReadSource>(src: &S, name: &str) -> Result<u64> {
    Ok(match resolve_in(src, name)? {
        Resolved::At(loc, _) => loc.generation(),
        _ => 0,
    })
}

/// メタ値 v2 を組む。
pub(super) fn encode_meta_v2(version: u64, row_count: u64) -> Vec<u8> {
    let mut out = Vec::with_capacity(META_V2_LEN);
    out.push(META_FORMAT_V2);
    out.extend_from_slice(&version.to_le_bytes());
    out.extend_from_slice(&row_count.to_le_bytes());
    out
}

/// メタ値 v2 を検証して件数を返す。長さ・形式番号・版（0、または定義の版より大きい）・件数の上限の
/// どれかに当たれば `CorruptSchema`（行を返さない）。
pub(super) fn decode_meta_v2(bytes: &[u8], definition_version: u64) -> Result<u64> {
    let bad = || corrupt("invalid materialized view entity metadata");
    if bytes.len() != META_V2_LEN || bytes.first() != Some(&META_FORMAT_V2) {
        return Err(bad());
    }
    let version = u64::from_le_bytes(
        bytes
            .get(1..9)
            .and_then(|s| s.try_into().ok())
            .ok_or_else(bad)?,
    );
    let row_count = u64::from_le_bytes(
        bytes
            .get(9..17)
            .and_then(|s| s.try_into().ok())
            .ok_or_else(bad)?,
    );
    if version == 0 || version > definition_version {
        return Err(bad());
    }
    if row_count > MAX_RESULT_ROWS_HARD_CAP as u64 {
        return Err(corrupt("materialized view entity row count out of range"));
    }
    Ok(row_count)
}

/// 旧レイアウトのメタ値 v1（`[1][row_count u64 LE]`）。旧 DB を再現するテストだけが使う。
#[cfg(test)]
pub(super) fn encode_legacy_meta(row_count: u64) -> Vec<u8> {
    let mut out = vec![1u8];
    out.extend_from_slice(&row_count.to_le_bytes());
    out
}

/// メタ表で `name` の実体の文脈の 2 つ目の成分を集める（上限付き。超過は `CorruptSchema`）。
/// `generation` が `Some` ならその世代の接頭辞に閉じる（`G + 1` を作らず、接頭辞の不一致で打ち切るので
/// `u64::MAX` でも溢れない）。`None` は旧レイアウト（名前の範囲すべて）。`each` は 1 件ごとに呼ぶ確認点。
pub(super) fn collect_meta_keys<T>(
    table: &T,
    name: &str,
    generation: Option<u64>,
    mut each: impl FnMut() -> Result<()>,
) -> Result<Vec<Vec<u8>>>
where
    T: ReadableTable<(&'static str, &'static [u8]), &'static [u8]>,
{
    let prefix = generation.map(u64::to_be_bytes);
    let lower: &[u8] = match &prefix {
        Some(p) => p.as_slice(),
        None => &[],
    };
    let mut out: Vec<Vec<u8>> = Vec::new();
    for entry in table.range::<(&str, &[u8])>((name, lower)..)? {
        each()?;
        let (key, _) = entry?;
        let (n, ctx) = key.value();
        if n != name || !ctx.starts_with(lower) {
            break;
        }
        if out.len() >= MAX_MATVIEW_CONTEXTS {
            return Err(corrupt("too many materialized view entities"));
        }
        out.push(ctx.to_vec());
    }
    Ok(out)
}

/// 世代つきメタの 2 つ目の成分から文脈キーのバイト列を取り出す。
pub(super) fn context_of_generation_key(raw: &[u8]) -> Option<&[u8]> {
    raw.get(GENERATION_PREFIX_LEN..)
}

/// 行表名の接尾辞（`matview_rows/` の後ろ）の読み。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RowsTableLayout {
    /// 旧レイアウト（`matview_rows/{名前}`）。
    Legacy,
    /// 世代つき（`matview_rows/{名前}/{世代}`）。
    Generation(u64),
    /// 世代が 10 進の正規形でない（孤児として扱う）。
    InvalidGeneration,
}

/// `matview_rows/` の後ろを (名前, 置き場所の種類) に分ける。世代は 10 進の正規形（先頭 0・符号・空・0・
/// u64 の溢れを拒否）だけを受ける。名前は `/` を含まないので、最後の `/` が世代の区切りになる。
pub(crate) fn split_rows_table_suffix(suffix: &str) -> (&str, RowsTableLayout) {
    let Some((name, generation)) = suffix.rsplit_once('/') else {
        return (suffix, RowsTableLayout::Legacy);
    };
    let canonical = !generation.is_empty()
        && generation.bytes().all(|b| b.is_ascii_digit())
        && !generation.starts_with('0');
    match generation.parse::<u64>() {
        Ok(g) if canonical => (name, RowsTableLayout::Generation(g)),
        _ => (name, RowsTableLayout::InvalidGeneration),
    }
}

#[cfg(test)]
mod tests;
