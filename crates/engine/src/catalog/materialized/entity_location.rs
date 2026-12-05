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
//!   残す。書かない。#3938 の移行（[`super::migration`]）が、旧形式の定義へ現行の世代を払い出すと同時に
//!   帰属の記録（[`LEGACY_ATTRIBUTION_TABLE`]。名前 → 世代）を 1 件書く。読み取り側は、世代つきのメタが無く、
//!   かつ記録の世代が定義の現行の世代と一致するときだけ、旧レイアウトのメタ・行表を読む（[`read_meta_in`]・
//!   [`meta_exists_in`]）。行・メタは書き直さない。書き込みは常に世代つきのレイアウトへ行う。記録は
//!   旧レイアウトのメタを消す点（`delete_all_meta_with`）で一緒に消える。DROP は旧レイアウトを消さず、記録を残し
//!   （無ければ書き）その世代の掃除要求で覆う（Issue #3947）。記録は掃除ジョブ（#3949）が実体と一緒に消すまで残る。
//!
//! 型の組: メタ・行表とも既存の型の組（`(&str, &[u8]) -> &[u8]`・`(&[u8], u64) -> &[u8]`）なので、変更ログ・
//! バックアップ・レプリケーション・整合検査の型の組の一覧（`storage/table_image.rs` の `SHAPES`）は変わらない。
//!
//! テナント境界（P0）: 読み取りは (名前, 現行の世代, 自分の文脈キー) の完全一致だけ。世代・版・件数を
//! エラー文言へ出さない（固定の英語）。範囲走査は消去と一意性の走査・有効化だけが使い、値を外へ返さない。

use crate::storage::change_log::CaptureWriteTxn as _;
use redb::{ReadableTable, TableDefinition};

use super::lineage::{read_lineage_in, MatviewLineage};
use super::{corrupt, ContextKey, MAX_MATVIEW_CONTEXTS};
use crate::catalog::{CatalogError, Result};
use crate::result_limits::MAX_RESULT_ROWS_HARD_CAP;
use crate::storage::read_source::ReadSource;

/// 世代つきの実体のメタ表。キーは (名前, `[世代 u64 BE][ContextKey のバイト列]`)。
pub(super) const GENERATION_ENTITY_META_TABLE: TableDefinition<(&str, &[u8]), &[u8]> =
    TableDefinition::new("matview_generation_entities");

/// 世代の導入前のメタ表（旧レイアウト。v1 値 `[1][row_count u64 LE]`）。書かない。帰属の記録が定義の世代と
/// 一致するときだけ読む。
pub(super) const LEGACY_ENTITY_META_TABLE: TableDefinition<(&str, &[u8]), &[u8]> =
    TableDefinition::new("matview_entities");

/// 旧レイアウトの帰属の記録（名前 → 帰属させた世代。値は定義の世代と一致するときだけ有効）。型は
/// `matview_generation_counter` と同じ既存の型の組なので、型の組の一覧は変わらない。#3938 の移行だけが書く。
pub(super) const LEGACY_ATTRIBUTION_TABLE: TableDefinition<&str, u64> =
    TableDefinition::new("matview_legacy_attributions");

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
    /// 世代 0（旧形式 v1 の定義。open 時の移行〔#3938〕が帰属させるまで実体を読まず・書かない。移行は
    /// 定義が壊れていて decode できない場合に見送るので、そのときだけ残る）。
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

/// 書き込み用の解決。世代 0・定義なしは固定文言の `CorruptSchema`（帰属していない実体を書かない）。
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

/// 旧レイアウトの帰属の記録を `name` ぶん消す（無ければ・表が無ければ何もしない。表は作らない）。
pub(super) fn remove_legacy_attribution_in_txn(
    write_txn: &redb::WriteTransaction,
    name: &str,
) -> Result<()> {
    let present = match ReadSource::open_table(write_txn, LEGACY_ATTRIBUTION_TABLE) {
        Ok(t) => t.get(name)?.is_some(),
        Err(redb::TableError::TableDoesNotExist(_)) => false,
        Err(e) => return Err(e.into()),
    };
    if present {
        let mut table = write_txn.open_table_logged(LEGACY_ATTRIBUTION_TABLE)?;
        table.remove(name)?;
    }
    Ok(())
}

/// 旧レイアウトを世代 `generation` へ帰属させる記録を書く（#3938 の移行が定義の v2 への書き換えと同じ write txn で、
/// DROP 系（Issue #3947）が旧レイアウトを要求の世代へ結び付けるために同じ txn で呼ぶ）。
pub(super) fn record_legacy_attribution_in_txn(
    write_txn: &redb::WriteTransaction,
    name: &str,
    generation: u64,
) -> Result<()> {
    let mut table = write_txn.open_table_logged(LEGACY_ATTRIBUTION_TABLE)?;
    table.insert(name, generation)?;
    Ok(())
}

/// メタ表 `def` の (名前[, 世代]) の範囲に 1 件でもあるか（先頭 1 件の点検査。件数に依存しない）。表が無ければ偽。
pub(super) fn meta_present_in<S: ReadSource>(
    src: &S,
    def: TableDefinition<(&str, &[u8]), &[u8]>,
    name: &str,
    generation: Option<u64>,
) -> Result<bool> {
    let table = match src.open_table(def) {
        Ok(t) => t,
        Err(redb::TableError::TableDoesNotExist(_)) => return Ok(false),
        Err(e) => return Err(e.into()),
    };
    let prefix = generation.map(u64::to_be_bytes);
    let lower: &[u8] = match &prefix {
        Some(p) => p.as_slice(),
        None => &[],
    };
    let mut iter = table.range::<(&str, &[u8])>((name, lower)..)?;
    let found = match iter.next() {
        Some(entry) => {
            let (key, _) = entry?;
            let (n, ctx) = key.value();
            n == name && ctx.starts_with(lower)
        }
        None => false,
    };
    Ok(found)
}

/// 旧レイアウトの実体が、記録の有無によらず「帰属待ちの状態」か。記録が無く、旧レイアウトのメタがあり、現行の
/// 世代 `generation` の世代つきのメタが無いときに真。`generation` は 1 以上（0 は偽）。
fn legacy_pending_by_state<S: ReadSource>(src: &S, name: &str, generation: u64) -> Result<bool> {
    if generation == 0 {
        return Ok(false);
    }
    Ok(meta_present_in(src, LEGACY_ENTITY_META_TABLE, name, None)?
        && !meta_present_in(src, GENERATION_ENTITY_META_TABLE, name, Some(generation))?)
}

/// 定義の現行の世代 `generation` へ、旧レイアウトの実体を帰属させる必要があるか（#3938 の移行の判定）。
/// 帰属の記録が無く、旧レイアウトのメタがあり、現行の世代の世代つきのメタが無いときだけ真。別世代への記録が
/// ある定義は、記録を上書きしないよう偽（世代が合わない実体は読まない契約。整合検査が孤児として報告する）。
/// 定義の版（v1・v2）にはよらない（世代の導入後・世代つきの実体の導入前の版は、v2 の定義へ旧レイアウトへ
/// 実体を書いていた）。
pub(super) fn legacy_pending_in<S: ReadSource>(
    src: &S,
    name: &str,
    generation: u64,
) -> Result<bool> {
    if generation == 0 || recorded_attribution_in(src, name)?.is_some() {
        return Ok(false);
    }
    legacy_pending_by_state(src, name, generation)
}

/// 旧レイアウトを今の世代の実体として読んでよいか。記録が現行の世代と一致するとき真、別世代への記録が
/// あるとき偽（世代が合わない実体は読まない）。記録が無いときだけ、帰属待ちの状態
/// （[`legacy_pending_by_state`]）で決める。変更ログを有効にした既存 DB は `open` では移行を書かず
/// （LSN を欠落させないため。`enable_change_log` が書く）、読み取りの `open` でも既存の実体を読めるようにする。
/// 書き込みを伴わない点検だけで、世代つきの実体と旧レイアウトが併存する定義・定義の無い名前（孤児）は読まない。
pub(super) fn legacy_readable_in<S: ReadSource>(
    src: &S,
    name: &str,
    generation: u64,
) -> Result<bool> {
    if generation == 0 {
        return Ok(false);
    }
    match recorded_attribution_in(src, name)? {
        Some(recorded) => Ok(recorded == generation),
        None => legacy_pending_by_state(src, name, generation),
    }
}

/// 帰属の記録（名前 → 記録された世代）を点 `get` で読む。表が無い・記録が無ければ `None`。
pub(super) fn recorded_attribution_in<S: ReadSource>(src: &S, name: &str) -> Result<Option<u64>> {
    let table = match src.open_table(LEGACY_ATTRIBUTION_TABLE) {
        Ok(t) => t,
        Err(redb::TableError::TableDoesNotExist(_)) => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let recorded = table.get(name)?.map(|g| g.value());
    Ok(recorded)
}

/// 旧レイアウトのメタ値 v1（`[1][row_count u64 LE]`）の長さ。
const LEGACY_META_LEN: usize = 9;

/// 旧レイアウトのメタ値 v1 を検証して件数を返す。長さ・形式番号・件数の上限の違反は `CorruptSchema`（固定文言）。
pub(super) fn decode_legacy_meta(bytes: &[u8]) -> Result<u64> {
    let bad = || corrupt("invalid materialized view entity metadata");
    if bytes.len() != LEGACY_META_LEN || bytes.first() != Some(&1) {
        return Err(bad());
    }
    let row_count = u64::from_le_bytes(
        bytes
            .get(1..LEGACY_META_LEN)
            .and_then(|s| s.try_into().ok())
            .ok_or_else(bad)?,
    );
    if row_count > MAX_RESULT_ROWS_HARD_CAP as u64 {
        return Err(corrupt("materialized view entity row count out of range"));
    }
    Ok(row_count)
}

/// 世代 0（旧形式 v1 の定義。移行前）の文脈 `key` の実体を、旧レイアウトから読み取り専用で引く（件数, 行表名）。
/// v1 の定義は世代つきのレイアウトを持たず記録も無いので、旧レイアウトのメタ（`(名前, 文脈キー)` の点 `get`）
/// だけを見る。変更ログ有効の DB を `enable_change_log` なしで開いた間も既存の実体を読めるようにする。書き込みは
/// 移行後に限り、従来どおり拒否する。
pub(super) fn read_unattributed_meta_in<S: ReadSource>(
    src: &S,
    name: &str,
    key: &ContextKey,
) -> Result<Option<(u64, String)>> {
    let meta = match src.open_table(LEGACY_ENTITY_META_TABLE) {
        Ok(t) => t,
        Err(redb::TableError::TableDoesNotExist(_)) => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let found = meta.get((name, key.as_bytes()))?;
    match found {
        Some(g) => Ok(Some((
            decode_legacy_meta(g.value())?,
            legacy_rows_table_name(name),
        ))),
        None => Ok(None),
    }
}

/// [`read_unattributed_meta_in`] の存在だけ版（点 `get`。decode はしない）。
pub(super) fn unattributed_meta_exists_in<S: ReadSource>(
    src: &S,
    name: &str,
    key: &ContextKey,
) -> Result<bool> {
    match src.open_table(LEGACY_ENTITY_META_TABLE) {
        Ok(t) => Ok(t.get((name, key.as_bytes()))?.is_some()),
        Err(redb::TableError::TableDoesNotExist(_)) => Ok(false),
        Err(e) => Err(e.into()),
    }
}

/// 文脈 `key` の実体のメタを引き、(件数, 行表名) を返す。世代つきのメタを先に見て、無いときだけ、帰属済みの
/// 旧レイアウトのメタ（`(名前, 文脈キー)` の点 `get`）を見る。どちらも無ければ `None`。メタ値の検証違反は
/// `CorruptSchema`。他文脈のキーには触れない。
pub(super) fn read_meta_in<S: ReadSource>(
    src: &S,
    name: &str,
    loc: EntityLocation<'_>,
    definition_version: u64,
    key: &ContextKey,
) -> Result<Option<(u64, String)>> {
    match src.open_table(GENERATION_ENTITY_META_TABLE) {
        Ok(t) => {
            if let Some(g) = t.get((name, loc.meta_key(key).as_slice()))? {
                let count = decode_meta_v2(g.value(), definition_version)?;
                return Ok(Some((count, loc.rows_table_name())));
            }
        }
        Err(redb::TableError::TableDoesNotExist(_)) => {}
        Err(e) => return Err(e.into()),
    }
    if !legacy_readable_in(src, name, loc.generation())? {
        return Ok(None);
    }
    let meta = match src.open_table(LEGACY_ENTITY_META_TABLE) {
        Ok(t) => t,
        Err(redb::TableError::TableDoesNotExist(_)) => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let found = meta.get((name, key.as_bytes()))?;
    match found {
        Some(g) => Ok(Some((
            decode_legacy_meta(g.value())?,
            legacy_rows_table_name(name),
        ))),
        None => Ok(None),
    }
}

/// 文脈 `key` の実体のメタがあるか（点 `get` で存在だけを見る。decode はしない）。[`read_meta_in`] と同じ順序。
pub(super) fn meta_exists_in<S: ReadSource>(
    src: &S,
    name: &str,
    loc: EntityLocation<'_>,
    key: &ContextKey,
) -> Result<bool> {
    match src.open_table(GENERATION_ENTITY_META_TABLE) {
        Ok(t) => {
            if t.get((name, loc.meta_key(key).as_slice()))?.is_some() {
                return Ok(true);
            }
        }
        Err(redb::TableError::TableDoesNotExist(_)) => {}
        Err(e) => return Err(e.into()),
    }
    if !legacy_readable_in(src, name, loc.generation())? {
        return Ok(false);
    }
    match src.open_table(LEGACY_ENTITY_META_TABLE) {
        Ok(t) => Ok(t.get((name, key.as_bytes()))?.is_some()),
        Err(redb::TableError::TableDoesNotExist(_)) => Ok(false),
        Err(e) => Err(e.into()),
    }
}

/// メタ値 v2 を組む。
pub(super) fn encode_meta_v2(version: u64, row_count: u64) -> Vec<u8> {
    let mut out = Vec::with_capacity(META_V2_LEN);
    out.push(META_FORMAT_V2);
    out.extend_from_slice(&version.to_le_bytes());
    out.extend_from_slice(&row_count.to_le_bytes());
    out
}

/// メタ値 v2 の形式・長さ・版（0 を拒否）・件数の上限を検証して (版, 件数) を返す。定義の版との大小は
/// 見ない（読み取りは [`decode_meta_v2`] が上乗せし、1 文脈のジョブ〔#3940〕の版の比較は呼び出し元が行う）。
fn parse_meta_v2(bytes: &[u8]) -> Result<(u64, u64)> {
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
    if version == 0 {
        return Err(bad());
    }
    if row_count > MAX_RESULT_ROWS_HARD_CAP as u64 {
        return Err(corrupt("materialized view entity row count out of range"));
    }
    Ok((version, row_count))
}

/// メタ値 v2 を検証して件数を返す。長さ・形式番号・版（0、または定義の版より大きい）・件数の上限の
/// どれかに当たれば `CorruptSchema`（行を返さない）。
pub(super) fn decode_meta_v2(bytes: &[u8], definition_version: u64) -> Result<u64> {
    let (version, row_count) = parse_meta_v2(bytes)?;
    if version > definition_version {
        return Err(corrupt("invalid materialized view entity metadata"));
    }
    Ok(row_count)
}

/// 現行の世代の、文脈 `key` の世代つきメタの版を点 `get` で読む（1 文脈のジョブが「実体の版が自分の版より
/// 新しいか」を判定する。#3940）。無ければ `None`（旧レイアウトは見ない）。形式の違反は `CorruptSchema`。
/// 定義の版より大きい値も返す（呼び出し元が「新しい実体を上書きしない」と扱う）。他文脈のキーには触れない。
pub(super) fn read_generation_meta_version_in<S: ReadSource>(
    src: &S,
    name: &str,
    loc: EntityLocation<'_>,
    key: &ContextKey,
) -> Result<Option<u64>> {
    let table = match src.open_table(GENERATION_ENTITY_META_TABLE) {
        Ok(t) => t,
        Err(redb::TableError::TableDoesNotExist(_)) => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let found = table.get((name, loc.meta_key(key).as_slice()))?;
    match found {
        Some(g) => Ok(Some(parse_meta_v2(g.value())?.0)),
        None => Ok(None),
    }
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

/// [`collect_meta_keys`] の件数打ち切り版。掃除ジョブ（Issue #3949）が 1 txn の削除件数を `limit` で有界にするために
/// 使う。`limit` 件で打ち切り、超過してもエラーにしない（残りは次の txn で消す）。接頭辞の扱いは
/// [`collect_meta_keys`] と同じで、`generation` が `Some` ならその世代の接頭辞の外へ出ない。
pub(super) fn collect_meta_keys_limited<T>(
    table: &T,
    name: &str,
    generation: Option<u64>,
    limit: usize,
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
        if out.len() >= limit {
            break;
        }
        let (key, _) = entry?;
        let (n, ctx) = key.value();
        if n != name || !ctx.starts_with(lower) {
            break;
        }
        out.push(ctx.to_vec());
    }
    Ok(out)
}

/// 起動時の文脈の掃除（Issue #3950）用: [`collect_meta_keys_limited`] の「期待する文脈を飛ばす」版。鍵の 2 つ目の成分の
/// 文脈部（`generation` が `Some` なら先頭 8 バイトの世代を除いた残り）が `expected`（認証構成に残る文脈キーのバイト列）に
/// 無く、かつ文脈キーとして decode できるものだけを最大 `limit` 件集める（`limit` 件目で打ち切る）。decode できない鍵は
/// 返さない（触らない。fail-closed）。範囲の外へは出ない（`generation` が `Some` ならその世代の接頭辞に閉じる）。
pub(super) fn collect_stale_keys_limited<T>(
    table: &T,
    name: &str,
    generation: Option<u64>,
    expected: &std::collections::HashSet<Vec<u8>>,
    limit: usize,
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
    if limit == 0 {
        return Ok(out);
    }
    for entry in table.range::<(&str, &[u8])>((name, lower)..)? {
        let (key, _) = entry?;
        let (n, raw) = key.value();
        if n != name || !raw.starts_with(lower) {
            break;
        }
        let Some(ctx) = raw.get(lower.len()..) else {
            continue;
        };
        if expected.contains(ctx) || ContextKey::from_stored_bytes(ctx).is_none() {
            continue;
        }
        out.push(raw.to_vec());
        if out.len() >= limit {
            break;
        }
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
