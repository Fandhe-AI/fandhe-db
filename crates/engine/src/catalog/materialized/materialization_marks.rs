//! matview の「実体化待ちの印」の永続形式と、比較つきの 4 つの部品（TABLE-42 のポインタ。Issue #3939。
//! 設計記録: `docs/design/matview-materialization-boundary.md` の 3.1・3.3・3.4・3.6・3.8 節）。
//!
//! 役割: 他文脈の実体化ジョブの起点になる耐久的な記録を、別表 [`MATVIEW_MATERIALIZATION_MARKS_TABLE`] に持つ。
//! 鍵は (matview 名, `[世代 u64 BE][ContextKey のバイト列]`)、値は版・状態（待ち／失敗）・その版を評価する
//! TimeZone。部品は (世代・版) の比較つきで動き、古い版のジョブが、打ち直された新しい版の印を消したり
//! 失敗へ移したりしない（3.4）。本 Issue は部品と整合検査だけを入れ、誰も呼ばない。結線は
//! #3940（1 文脈のジョブ。点読み・比較つき削除は結線済み）・#3941（実行器）・#3942（起動時の再開。全表の列挙・
//! 比較つき削除は結線済み）・#3943（REFRESH の打ち直しと実行者自身の古い印の消し込み。結線済み）・#3944（autocommit の CREATE。結線済み）・#3945（Tx 内の CREATE。結線済み）が行う。
//!
//! 値 v1: `[形式=1][状態 u8: 1=待ち, 2=失敗][版 u64 LE][TimeZone の永続形]`。版 0・未知の形式・状態・
//! 途中切れ・末尾の余り・TimeZone の復号失敗はすべて decode 失敗（`CorruptSchema`。固定の英語）。
//! 世代は鍵だけに持つ（世代 0 は払い出されない予約値で、鍵にしない）。
//!
//! 再試行回数は印に持たず、実行器のメモリに持つ（#3941。上限超過の事実だけを「失敗」として永続化する）。
//! TimeZone は印の値に持つ: 現状の評価は CREATE・REFRESH の文を実行したセッションの TimeZone なので、
//! 打ち直しのたびに更新すれば「その版を作った文」の値のまま再起動後も再開できる。定義へ持たせると
//! REFRESH のたびに共有の定義 blob を書き換え、`WITH HOLD` の指紋が変わる。
//!
//! `populated` との関係: `populated` は定義の共有の門で、印より先に判定する（偽なら印を見ずに `55000`・破棄）。
//! 印は `populated` を書かず読まず、部品は検査しない（ジョブの再確認が書く txn の中で検査する。#3940）。
//!
//! fail-closed（P0）: 判断できないとき（decode 不能・版の不一致・定義との不一致）は書かない。すべての書き込みは
//! 呼び出し元の write txn の中で `open_table_logged` により行い、commit・ROLLBACK は呼び出し元が担う。
//! 削除・失敗への移行・列挙は、表が無いとき表を作らない。
//!
//! テナント境界（P0）: 立てる・比較つき削除・失敗への移行は、渡された 1 文脈の鍵への点 `get`／`insert`／`remove`
//! だけで、他文脈の鍵を読まず書かない。鍵の文脈キーから `PolicyContext` を作る部品は作らない（ジョブは
//! 注入された集合から完全一致で引く）。範囲を走査するのは列挙と整合検査だけで、値を利用者へ返さない。
//! エラー文言は値・テナント・世代・版を含まない固定の英語。

use std::ops::Bound;

use redb::{ReadableTable, TableDefinition};

use super::cleanup_requests::cleanup_request_covers_in;
use super::lineage::{read_lineage_in, MatviewLineage};
use super::{corrupt, ContextKey};
use crate::catalog::{CatalogError, Result};
use crate::datetime::SessionTimeZone;
use crate::storage::change_log::CaptureWriteTxn as _;
use crate::storage::read_source::ReadSource;

/// 印の表名（整合検査の報告の表の識別にも使う固定名）。
pub(crate) const MARKS_TABLE_NAME: &str = "matview_materialization_marks";

/// 印の表。型の組は実体メタ表と同じなので、変更ログ・バックアップ・レプリカ・整合検査の既存の型の組の一覧が
/// そのまま通る（`storage/table_image.rs` の `SHAPES` は変えない）。
const MATVIEW_MATERIALIZATION_MARKS_TABLE: TableDefinition<(&str, &[u8]), &[u8]> =
    TableDefinition::new(MARKS_TABLE_NAME);

/// 値の形式。
const MARK_FORMAT_VERSION: u8 = 1;
/// 鍵の世代部（u64 BE）の長さ。
const GENERATION_LEN: usize = 8;
/// 値のヘッダ長（`[形式][状態][版 u64]`）。
const VALUE_HEADER_LEN: usize = 10;
/// 列挙 1 ページの件数の上限（結果のメモリを `limit` に比例させる）。
pub(crate) const MAX_MARK_PAGE: usize = 256;

/// 印の状態。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MarkState {
    /// 実体化待ち。
    Pending,
    /// 再試行の上限を超えて失敗した。
    Failed,
}

impl MarkState {
    fn to_byte(self) -> u8 {
        match self {
            MarkState::Pending => 1,
            MarkState::Failed => 2,
        }
    }

    fn from_byte(b: u8) -> Option<Self> {
        match b {
            1 => Some(MarkState::Pending),
            2 => Some(MarkState::Failed),
            _ => None,
        }
    }
}

/// decode 済みの印の値。TimeZone は利用者へ返さない。
#[derive(Debug, Clone)]
pub(crate) struct MaterializationMark {
    /// 状態。
    pub(crate) state: MarkState,
    /// 世代の中の版（0 は無い）。
    pub(crate) version: u64,
    /// その版を評価する TimeZone。
    pub(crate) time_zone: SessionTimeZone,
}

/// 比較つき操作の結果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MarkCas {
    /// 版が一致し、操作を適用した（または既に適用済み）。
    Applied,
    /// 印はあるが版が違う。何も書かない。
    VersionMismatch,
    /// 印が無い。何も書かない。
    Absent,
}

/// 列挙の再開位置（直前に返した鍵の文脈部分を包む不透明な型）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MarkCursor(Vec<u8>);

/// 全表列挙の再開位置（直前に返した鍵〔名前・文脈部〕を包む不透明な型。値は出さない）。
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct MarkTableCursor(String, Vec<u8>);

impl std::fmt::Debug for MarkTableCursor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MarkTableCursor(..)")
    }
}

/// 全表列挙の 1 項目。破損した項目は中身を持たず、呼び出し側が触らずに飛ばせる。
#[derive(Debug, Clone)]
pub(crate) enum AllListedMark {
    /// 鍵（名前・世代・文脈）・値とも decode できた項目。
    Valid {
        /// matview 名。
        name: String,
        /// 鍵の世代（0 は払い出されないので `Valid` にならない）。
        generation: u64,
        /// 文脈キー（`PolicyContext` へは変換しない）。
        context: ContextKey,
        /// 印の値。
        mark: MaterializationMark,
    },
    /// 鍵の世代部・文脈部または値を decode できない項目。
    Undecodable,
}

/// 全表列挙の 1 ページ。
#[derive(Debug, Clone)]
pub(crate) struct AllMarkPage {
    /// 項目（最大 `limit` 件）。
    pub(crate) entries: Vec<AllListedMark>,
    /// 続きがあるときだけ `Some`。
    pub(crate) next: Option<MarkTableCursor>,
}

/// 列挙の 1 項目。破損した項目は中身を持たず、呼び出し側が飛ばせる。
#[derive(Debug, Clone)]
pub(crate) enum ListedMark {
    /// 鍵の文脈・値とも decode できた項目。
    Valid {
        /// 文脈キー（`PolicyContext` へは変換しない）。
        context: ContextKey,
        /// 印の値。
        mark: MaterializationMark,
    },
    /// 鍵の文脈部分または値を decode できない項目。
    Undecodable,
}

/// 列挙の 1 ページ。
#[derive(Debug, Clone)]
pub(crate) struct MarkPage {
    /// 項目（最大 `limit` 件）。
    pub(crate) entries: Vec<ListedMark>,
    /// 続きがあるときだけ `Some`。
    pub(crate) next: Option<MarkCursor>,
}

fn invalid(msg: &str) -> CatalogError {
    CatalogError::Invalid(msg.to_string())
}

/// 世代・版が 0（払い出されない値）の入力を拒否する。
fn check_lineage(lineage: MatviewLineage) -> Result<()> {
    if lineage.generation == 0 || lineage.version == 0 {
        return Err(invalid("materialization mark lineage out of range"));
    }
    Ok(())
}

/// 鍵の文脈部（`[世代 BE]` ＋ 文脈キー）を組む。
fn mark_context_part(generation: u64, key: &ContextKey) -> Vec<u8> {
    let ctx = key.as_bytes();
    let mut out = Vec::with_capacity(GENERATION_LEN.saturating_add(ctx.len()));
    out.extend_from_slice(&generation.to_be_bytes());
    out.extend_from_slice(ctx);
    out
}

fn encode_mark(state: MarkState, version: u64, tz: &SessionTimeZone) -> Vec<u8> {
    let tz = tz.to_persisted_bytes();
    let mut out = Vec::with_capacity(VALUE_HEADER_LEN.saturating_add(tz.len()));
    out.push(MARK_FORMAT_VERSION);
    out.push(state.to_byte());
    out.extend_from_slice(&version.to_le_bytes());
    out.extend_from_slice(&tz);
    out
}

/// 値を decode する。TimeZone の長さは復号側が確保の前に検査する。
fn decode_mark(bytes: &[u8]) -> Result<MaterializationMark> {
    let bad = || corrupt("materialization mark is corrupt");
    let (&format, rest) = bytes.split_first().ok_or_else(bad)?;
    if format != MARK_FORMAT_VERSION {
        return Err(bad());
    }
    let (&state, rest) = rest.split_first().ok_or_else(bad)?;
    let state = MarkState::from_byte(state).ok_or_else(bad)?;
    let (version, tz) = rest.split_at_checked(8).ok_or_else(bad)?;
    let version = u64::from_le_bytes(version.try_into().map_err(|_| bad())?);
    if version == 0 {
        return Err(bad());
    }
    let time_zone = SessionTimeZone::from_persisted_bytes(tz).ok_or_else(bad)?;
    Ok(MaterializationMark {
        state,
        version,
        time_zone,
    })
}

/// 印の表があるかを、表を作らずに判定する。
fn table_exists<S: ReadSource>(src: &S) -> Result<bool> {
    match src.open_table(MATVIEW_MATERIALIZATION_MARKS_TABLE) {
        Ok(_) => Ok(true),
        Err(redb::TableError::TableDoesNotExist(_)) => Ok(false),
        Err(e) => Err(e.into()),
    }
}

/// 立てる: 同じ txn の定義の (世代・版) が渡された値と一致するときだけ、鍵（名前・世代・文脈）へ
/// 「待ち・版・TimeZone」を書く（打ち直しでは既存の値を待ち・失敗によらず上書きする）。
/// 定義なし・不一致・世代版 0・既存の印より古い版は `Err` で何も書かない（孤児・先行世代の印を作らない）。
/// 既存の値が decode できなければ新しい待ちで置き換える（ジョブの再確認が守る）。表を作るのはこの部品だけ。
/// 結線先: #3943（REFRESH の他文脈の打ち直し。結線済み）・#3944（autocommit の CREATE。結線済み）・#3945（Tx 内の CREATE。結線済み。#3940 のジョブは立てない）。
pub(crate) fn stamp_pending_mark_in_txn(
    write_txn: &redb::WriteTransaction,
    name: &str,
    lineage: MatviewLineage,
    key: &ContextKey,
    time_zone: &SessionTimeZone,
) -> Result<()> {
    check_lineage(lineage)?;
    if read_lineage_in(write_txn, name)? != Some(lineage) {
        return Err(invalid("materialization mark does not match definition"));
    }
    let ctx = mark_context_part(lineage.generation, key);
    let mut table = write_txn.open_table_logged(MATVIEW_MATERIALIZATION_MARKS_TABLE)?;
    let existing_newer = match table.get((name, ctx.as_slice()))? {
        Some(g) => decode_mark(g.value())
            .map(|m| m.version > lineage.version)
            .unwrap_or(false),
        None => false,
    };
    if existing_newer {
        return Err(invalid("materialization mark is newer than requested"));
    }
    let value = encode_mark(MarkState::Pending, lineage.version, time_zone);
    table.insert((name, ctx.as_slice()), value.as_slice())?;
    Ok(())
}

/// 比較つき操作の共通部。印があり版が一致するときだけ進める。`already_applied` が真なら書かずに `Applied`、
/// そうでなければ `apply` が返した新しい値を書く（`None` は削除）。不一致・無しは書かない。
/// decode 不能は `Err`（判断できないときは触らない）。
fn cas_in_txn(
    write_txn: &redb::WriteTransaction,
    name: &str,
    lineage: MatviewLineage,
    key: &ContextKey,
    apply: impl FnOnce(&MaterializationMark) -> Option<Vec<u8>>,
    already_applied: impl FnOnce(&MaterializationMark) -> bool,
) -> Result<MarkCas> {
    check_lineage(lineage)?;
    if !table_exists(write_txn)? {
        return Ok(MarkCas::Absent);
    }
    let ctx = mark_context_part(lineage.generation, key);
    let mut table = write_txn.open_table_logged(MATVIEW_MATERIALIZATION_MARKS_TABLE)?;
    let new_value = {
        let Some(guard) = table.get((name, ctx.as_slice()))? else {
            return Ok(MarkCas::Absent);
        };
        let mark = decode_mark(guard.value())?;
        if mark.version != lineage.version {
            return Ok(MarkCas::VersionMismatch);
        }
        if already_applied(&mark) {
            return Ok(MarkCas::Applied);
        }
        apply(&mark)
    };
    match new_value {
        Some(v) => {
            table.insert((name, ctx.as_slice()), v.as_slice())?;
        }
        None => {
            table.remove((name, ctx.as_slice()))?;
        }
    }
    Ok(MarkCas::Applied)
}

/// 比較つき削除: 印があり版が一致するときだけ消す。不一致は `VersionMismatch`、無しは `Absent`
/// （どちらも書かない）。表が無ければ表を作らず `Absent`。値が decode できなければ書かずに `Err`。
/// 結線先: #3940（ジョブの成功・捨てる経路。結線済み）・#3942（起動時の無効な印の消去。結線済み）。
pub(crate) fn remove_mark_if_matches_in_txn(
    write_txn: &redb::WriteTransaction,
    name: &str,
    lineage: MatviewLineage,
    key: &ContextKey,
) -> Result<MarkCas> {
    cas_in_txn(write_txn, name, lineage, key, |_| None, |_| false)
}

/// 実行者自身の古い印の消し込み（#3943）: 鍵（名前・世代・文脈）の印が decode でき、かつ版が `lineage.version`
/// より小さいときだけ消す。実行者の文脈は REFRESH の同じ txn で実体を入れ替えるので、以前の REFRESH が残した古い版の
/// 印は役目を終えている（3.4 の「実体の書き込みと印の消し込みは同じ txn」）。点 `get` 1 回と `remove` 1 回だけで、
/// 表が無ければ作らない。decode できない印・版が同じか新しい印は書かずに残す（整合検査の報告に任せる。`Err` にしない）。
/// 消したかを返す。
pub(crate) fn remove_superseded_mark_in_txn(
    write_txn: &redb::WriteTransaction,
    name: &str,
    lineage: MatviewLineage,
    key: &ContextKey,
) -> Result<bool> {
    check_lineage(lineage)?;
    if !table_exists(write_txn)? {
        return Ok(false);
    }
    let ctx = mark_context_part(lineage.generation, key);
    let mut table = write_txn.open_table_logged(MATVIEW_MATERIALIZATION_MARKS_TABLE)?;
    let superseded = match table.get((name, ctx.as_slice()))? {
        Some(g) => decode_mark(g.value())
            .map(|m| m.version < lineage.version)
            .unwrap_or(false),
        None => false,
    };
    if superseded {
        table.remove((name, ctx.as_slice()))?;
    }
    Ok(superseded)
}

/// 世代 `generation` の印（全文脈ぶん）を、鍵の接頭辞（名前・世代）の一致だけで最大 `limit` 件消し、消した件数を返す
/// （掃除ジョブ〔Issue #3949〕が使う。値は decode せず、壊れた値も消す。他の世代・他の名前の印には触れない）。
/// 表が無ければ表を作らず 0。`generation` 0 は `Err`。
pub(crate) fn remove_marks_of_generation_in_txn(
    write_txn: &redb::WriteTransaction,
    name: &str,
    generation: u64,
    limit: usize,
) -> Result<usize> {
    if generation == 0 {
        return Err(invalid("materialization mark lineage out of range"));
    }
    let keys = {
        let table = match ReadSource::open_table(write_txn, MATVIEW_MATERIALIZATION_MARKS_TABLE) {
            Ok(t) => t,
            Err(redb::TableError::TableDoesNotExist(_)) => return Ok(0),
            Err(e) => return Err(e.into()),
        };
        super::entity_location::collect_meta_keys_limited(&table, name, Some(generation), limit)?
    };
    if keys.is_empty() {
        return Ok(0);
    }
    let mut table = write_txn.open_table_logged(MATVIEW_MATERIALIZATION_MARKS_TABLE)?;
    for ctx in &keys {
        table.remove((name, ctx.as_slice()))?;
    }
    Ok(keys.len())
}

/// 起動時の文脈の掃除（Issue #3950）用: 世代 `generation` の印のうち、文脈が `expected`（認証構成に残る文脈キーの
/// バイト列）に無いものを、（世代・版）によらず無条件に最大 `limit` 件消し、消した件数を返す。比較つきの削除
/// （[`remove_mark_if_matches_in_txn`]）は版を要するが、外れた文脈の印はどの版でも役目が無い（ジョブは注入集合の
/// 再確認で捨てる）ため版を見ない。他の世代・他の名前・期待する文脈の印には触れず、decode できない鍵は消さない。
/// 表が無ければ表を作らず 0。`generation` 0 は `Err`。
pub(crate) fn remove_stale_marks_of_generation_in_txn(
    write_txn: &redb::WriteTransaction,
    name: &str,
    generation: u64,
    expected: &std::collections::HashSet<Vec<u8>>,
    limit: usize,
) -> Result<usize> {
    if generation == 0 {
        return Err(invalid("materialization mark lineage out of range"));
    }
    let keys = {
        let table = match ReadSource::open_table(write_txn, MATVIEW_MATERIALIZATION_MARKS_TABLE) {
            Ok(t) => t,
            Err(redb::TableError::TableDoesNotExist(_)) => return Ok(0),
            Err(e) => return Err(e.into()),
        };
        super::entity_location::collect_stale_keys_limited(
            &table,
            name,
            Some(generation),
            expected,
            limit,
        )?
    };
    if keys.is_empty() {
        return Ok(0);
    }
    let mut table = write_txn.open_table_logged(MATVIEW_MATERIALIZATION_MARKS_TABLE)?;
    for ctx in &keys {
        table.remove((name, ctx.as_slice()))?;
    }
    Ok(keys.len())
}

/// 世代 `generation` の印が 1 件でもあるか（先頭 1 件の点検査。表が無ければ偽）。掃除ジョブの最終確認が使う。
pub(crate) fn marks_of_generation_present_in<S: ReadSource>(
    src: &S,
    name: &str,
    generation: u64,
) -> Result<bool> {
    super::entity_location::meta_present_in(
        src,
        MATVIEW_MATERIALIZATION_MARKS_TABLE,
        name,
        Some(generation),
    )
}

/// 点読み: 鍵（名前・世代・文脈）の印を `get` 1 回で読む。表が無い・印が無ければ `None`（表を作らない）。
/// decode できない値は `CorruptSchema`（固定文言。ジョブは書かずに失敗にする）。他文脈の鍵は読まない。
/// 結線先: #3940（ジョブが評価の TimeZone と版の一致を、書く txn の中で印から読む）。
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn read_mark_in<S: ReadSource>(
    src: &S,
    name: &str,
    generation: u64,
    key: &ContextKey,
) -> Result<Option<MaterializationMark>> {
    if generation == 0 {
        return Err(invalid("materialization mark lineage out of range"));
    }
    let table = match src.open_table(MATVIEW_MATERIALIZATION_MARKS_TABLE) {
        Ok(t) => t,
        Err(redb::TableError::TableDoesNotExist(_)) => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let ctx = mark_context_part(generation, key);
    let found = table.get((name, ctx.as_slice()))?;
    found.map(|g| decode_mark(g.value())).transpose()
}

/// 失敗への移行: 比較は削除と同じ。版が一致し「待ち」なら状態だけを「失敗」へ書き換える（版・TimeZone は保持）。
/// 既に「失敗」なら書かずに `Applied`（冪等）。結線先: #3941（再試行の上限超過）。
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn mark_failed_if_matches_in_txn(
    write_txn: &redb::WriteTransaction,
    name: &str,
    lineage: MatviewLineage,
    key: &ContextKey,
) -> Result<MarkCas> {
    cas_in_txn(
        write_txn,
        name,
        lineage,
        key,
        |m| Some(encode_mark(MarkState::Failed, m.version, &m.time_zone)),
        |m| m.state == MarkState::Failed,
    )
}

/// 列挙: (名前・世代) の範囲だけを `after` の次から最大 `limit` 件（1〜[`MAX_MARK_PAGE`] に丸める。0 は `Err`）
/// 返す。結果のメモリは `limit` に比例する。続きがあるときだけ `next` を返す。破損した項目は
/// [`ListedMark::Undecodable`] として返し、列挙を止めない。表が無ければ空。結線先: #3942。
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn list_marks_page_in<R: ReadSource>(
    src: &R,
    name: &str,
    generation: u64,
    after: Option<&MarkCursor>,
    limit: usize,
) -> Result<MarkPage> {
    if generation == 0 {
        return Err(invalid("materialization mark lineage out of range"));
    }
    if limit == 0 {
        return Err(invalid("materialization mark page limit out of range"));
    }
    let limit = limit.min(MAX_MARK_PAGE);
    let table = match src.open_table(MATVIEW_MATERIALIZATION_MARKS_TABLE) {
        Ok(t) => t,
        Err(redb::TableError::TableDoesNotExist(_)) => {
            return Ok(MarkPage {
                entries: Vec::new(),
                next: None,
            })
        }
        Err(e) => return Err(e.into()),
    };
    let gen_bytes = generation.to_be_bytes();
    let mut start = gen_bytes.to_vec();
    let lower = match after {
        Some(c) => {
            start.extend_from_slice(&c.0);
            Bound::Excluded((name, start.as_slice()))
        }
        None => Bound::Included((name, start.as_slice())),
    };
    let mut entries = Vec::new();
    let mut last: Option<Vec<u8>> = None;
    for item in table.range::<(&str, &[u8])>((lower, Bound::Unbounded))? {
        let (k, v) = item?;
        let (key_name, ctx) = k.value();
        if key_name != name {
            break;
        }
        let Some(rest) = ctx.strip_prefix(gen_bytes.as_slice()) else {
            break;
        };
        if entries.len() == limit {
            return Ok(MarkPage {
                entries,
                next: last.map(MarkCursor),
            });
        }
        last = Some(rest.to_vec());
        entries.push(
            match (ContextKey::from_stored_bytes(rest), decode_mark(v.value())) {
                (Some(context), Ok(mark)) => ListedMark::Valid { context, mark },
                _ => ListedMark::Undecodable,
            },
        );
    }
    Ok(MarkPage {
        entries,
        next: None,
    })
}

/// 全表列挙: 印の表全体を鍵順に、`after` の次から最大 `limit` 件（1〜[`MAX_MARK_PAGE`] に丸める。0 は `Err`）返す。
/// 起動時の再開走査（Issue #3942）が使う。結果のメモリは `limit` に比例し、鍵の文脈キーから `PolicyContext` は作らない。
/// 再開位置の鍵が消されていても次から読める（`Excluded` の下限）。破損した項目は [`AllListedMark::Undecodable`] として
/// 返し、列挙を止めない。表が無ければ表を作らず空。
pub(crate) fn list_all_marks_page_in<R: ReadSource>(
    src: &R,
    after: Option<&MarkTableCursor>,
    limit: usize,
) -> Result<AllMarkPage> {
    if limit == 0 {
        return Err(invalid("materialization mark page limit out of range"));
    }
    let limit = limit.min(MAX_MARK_PAGE);
    let table = match src.open_table(MATVIEW_MATERIALIZATION_MARKS_TABLE) {
        Ok(t) => t,
        Err(redb::TableError::TableDoesNotExist(_)) => {
            return Ok(AllMarkPage {
                entries: Vec::new(),
                next: None,
            })
        }
        Err(e) => return Err(e.into()),
    };
    let lower: Bound<(&str, &[u8])> = match after {
        Some(c) => Bound::Excluded((c.0.as_str(), c.1.as_slice())),
        None => Bound::Unbounded,
    };
    let mut entries = Vec::new();
    let mut last: Option<MarkTableCursor> = None;
    for item in table.range::<(&str, &[u8])>((lower, Bound::Unbounded))? {
        let (k, v) = item?;
        let (name, ctx) = k.value();
        if entries.len() == limit {
            return Ok(AllMarkPage {
                entries,
                next: last,
            });
        }
        last = Some(MarkTableCursor(name.to_string(), ctx.to_vec()));
        let parsed = ctx.split_at_checked(GENERATION_LEN).and_then(|(g, rest)| {
            let generation = u64::from_be_bytes(g.try_into().ok()?);
            (generation != 0).then_some(())?;
            Some((generation, ContextKey::from_stored_bytes(rest)?))
        });
        entries.push(match (parsed, decode_mark(v.value())) {
            (Some((generation, context)), Ok(mark)) => AllListedMark::Valid {
                name: name.to_string(),
                generation,
                context,
                mark,
            },
            _ => AllListedMark::Undecodable,
        });
    }
    Ok(AllMarkPage {
        entries,
        next: None,
    })
}

/// 整合検査の件数（種類ごと。キー・テナント・matview 名は含めない）。
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct MarkAudit {
    /// 定義が無く、掃除要求にも覆われない印。
    pub(crate) orphan: u64,
    /// 鍵の文脈・世代、または値を decode できない印。
    pub(crate) undecodable: u64,
    /// 定義の現行より新しい世代（同じ世代の新しい版を含む）の印。
    pub(crate) ahead: u64,
    /// 定義の世代・版を読めず検査できなかった matview 名の数。
    pub(crate) unavailable: u64,
}

/// 名前ごとの定義の状態（直前の名前だけをキャッシュする）。
enum DefinitionState {
    Missing,
    Known(MatviewLineage),
    Unavailable,
}

/// 印の表の全件を 1 回走査して種類ごとに数える。メモリは件数・名前数に依存しない。
/// 現行より古い世代の印は報告しない（無効な印。起動時の再開・掃除が消す）。表が無ければ何もしない。
/// `populated` が偽でも現行の世代の印は報告しない（3.8 の破棄に任せる）。
pub(crate) fn audit_materialization_marks(read_txn: &redb::ReadTransaction) -> Result<MarkAudit> {
    let table = match read_txn.open_table(MATVIEW_MATERIALIZATION_MARKS_TABLE) {
        Ok(t) => t,
        Err(redb::TableError::TableDoesNotExist(_)) => return Ok(MarkAudit::default()),
        Err(e) => return Err(e.into()),
    };
    let mut audit = MarkAudit::default();
    let mut cached: Option<(String, DefinitionState)> = None;
    // 直前の（名前・世代）の掃除要求の有無（`None` は読み取り失敗）。メモリは件数に依存しない。
    let mut covered_cache: Option<(String, u64, Option<bool>)> = None;
    for item in table.iter()? {
        let (k, v) = item?;
        let (name, ctx) = k.value();
        let parsed = ctx
            .split_at_checked(GENERATION_LEN)
            .and_then(|(g, rest)| {
                let generation = u64::from_be_bytes(g.try_into().ok()?);
                (generation != 0).then_some(())?;
                ContextKey::from_stored_bytes(rest)?;
                Some(generation)
            })
            .zip(decode_mark(v.value()).ok());
        let Some((generation, mark)) = parsed else {
            audit.undecodable = audit.undecodable.saturating_add(1);
            continue;
        };
        if cached.as_ref().map(|(n, _)| n.as_str()) != Some(name) {
            let state = match read_lineage_in(read_txn, name) {
                Ok(Some(l)) => DefinitionState::Known(l),
                Ok(None) => DefinitionState::Missing,
                Err(_) => {
                    audit.unavailable = audit.unavailable.saturating_add(1);
                    DefinitionState::Unavailable
                }
            };
            cached = Some((name.to_string(), state));
        }
        match cached.as_ref().map(|(_, s)| s) {
            // 定義が無くても、同じ（名前・世代）に掃除要求があれば孤児にしない（Issue #3946）。読めなければ
            // 覆われたとみなさず `unavailable` に数える（fail-closed）。
            Some(DefinitionState::Missing) => {
                let covered = match &covered_cache {
                    Some((n, g, c)) if n == name && *g == generation => *c,
                    _ => {
                        let c = cleanup_request_covers_in(read_txn, name, generation).ok();
                        if c.is_none() {
                            audit.unavailable = audit.unavailable.saturating_add(1);
                        }
                        covered_cache = Some((name.to_string(), generation, c));
                        c
                    }
                };
                if covered == Some(false) {
                    audit.orphan = audit.orphan.saturating_add(1);
                }
            }
            Some(DefinitionState::Known(l))
                if generation > l.generation
                    || (generation == l.generation && mark.version > l.version) =>
            {
                audit.ahead = audit.ahead.saturating_add(1);
            }
            Some(DefinitionState::Unavailable) | Some(DefinitionState::Known(_)) | None => {}
        }
    }
    Ok(audit)
}

#[cfg(test)]
mod tests;
