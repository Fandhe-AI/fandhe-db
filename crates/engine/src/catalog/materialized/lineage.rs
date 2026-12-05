//! matview 定義の「世代」と「版」（TABLE-42 のポインタ。Issue #3936。設計記録:
//! `docs/design/matview-materialization-boundary.md` の 3.8・5.1・10 節）。
//!
//! 役割: 定義 blob（形式 v2）の固定位置に持つ 2 つの値を、払い出し・読み書き・旧形式の写像まで 1 モジュールに
//! 閉じる。世代は実体の系列の識別子（専用の単調カウンタから払い出す）、版は世代の中の
//! `REFRESH ... WITH DATA` の番号。#3936 は値を持たせて払い出すだけだった。実体のキーへの組み込みと読み取りの限定（#3937）は
//! [`super::entity_location`] が [`read_lineage_in`] で世代・版を引いて結線した。
//! 旧形式の移行（#3938）は [`attribute_v1_bytes`] で結線した。REFRESH での版の更新（#3943）は [`bump_version_in_txn`] で結線した。
//! 世代の更新（#3948。`REFRESH ... WITH NO DATA`）は [`advance_generation_in_txn`] で結線した。
//!
//! 名前の注意: ここでいう世代は、表単位の `table_generation`（`bump_table_generation_in_txn`）や
//! `relation_revision` の版とは別物（別のカウンタ・別の値）。区別のため型名は [`MatviewLineage`] とする。
//!
//! 格納位置: v2 は `[2][populated u8][generation u64 LE][version u64 LE]` の後ろに v1 と同じ本体が続く。
//! `populated` は v1・v2 とも添字 1 に置く（`store_populated_in_txn` の固定位置の前提）。世代・版を固定位置に
//! 置くので、後続は再符号化せず該当バイトの差し替えだけで進められる（再符号化は旧形式の列フラグを書き換え、
//! `WITH HOLD` カーソルの指紋を変えてしまう）。
//!
//! 旧形式（v1）の読み: 世代・版とも 0（未帰属の旧形式）。カウンタは 1 始まりなので 0 は払い出されない予約値で、
//! #3938 の移行（`super::migration`）が 0 の定義へ新しい世代を払い出して v2 へ上げる。v2 で世代または版が 0 の値は範囲外（`CorruptSchema`）。
//!
//! 指紋・同一性: `WITH HOLD` カーソルの指紋と portal の同一性は、世代・版の変化で変えない。
//! [`to_v1_layout_within_budget`] が世代・版を除いた v1 レイアウトへ写し、`privilege.rs` の同一性の生成点
//! （1 か所）だけが使う。
//!
//! テナント境界（P0）: 世代・版は利用者へ一切返さない（エラー文言・`EXPLAIN`・カタログ照会・ログに出さない）。
//! カウンタは全テナント共通で他テナントの CREATE でも進むが、値が外へ出ないため活動量は推せない。
//! エラー文言は値を含まない固定文。

use redb::{ReadableTable, TableDefinition};

use super::{corrupt, MATERIALIZED_VIEWS_TABLE};
use crate::catalog::{CatalogError, Result};
use crate::storage::change_log::CaptureWriteTxn as _;
use crate::storage::read_source::ReadSource;

/// 世代の払い出しカウンタ表（1 行だけ。再利用しない）。型は `relation_revision_counter` と同じなので、変更ログ・
/// スナップショット・整合検査の既存の型の組の一覧にそのまま乗る。最初の CREATE まで作らない（遅延作成）。
pub(crate) const MATVIEW_GENERATION_COUNTER_TABLE: TableDefinition<&str, u64> =
    TableDefinition::new("matview_generation_counter");

/// [`MATVIEW_GENERATION_COUNTER_TABLE`] の唯一のキー。
const COUNTER_KEY: &str = "next_generation";

/// 旧形式（世代・版を持たない）の形式番号。
pub(super) const FORMAT_V1: u8 = 1;
/// 現行形式（世代・版を固定位置に持つ）の形式番号。
pub(super) const FORMAT_V2: u8 = 2;
/// v1 のヘッダ長（`[形式][populated]`）。
pub(super) const V1_HEADER_LEN: usize = 2;
/// v2 のヘッダ長（`[形式][populated][generation u64][version u64]`）。
const V2_HEADER_LEN: usize = 18;
/// 払い出す最初の版（`WITH DATA`・`WITH NO DATA` のどちらの CREATE でも同じ）。
pub(super) const INITIAL_VERSION: u64 = 1;

/// 定義が持つ世代と版。0 は未帰属の旧形式を表す予約値（払い出されない）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MatviewLineage {
    /// 実体の系列の識別子。
    pub(crate) generation: u64,
    /// 世代の中の `REFRESH ... WITH DATA` の番号。
    pub(crate) version: u64,
}

/// 新しい世代を払い出す（定義を書く write txn の中で呼ぶ。ROLLBACK・commit 前のクラッシュでは定義と一緒に
/// 巻き戻る）。1 始まり・`checked_add`。溢れは DDL を失敗させる。
pub(super) fn stamp_matview_generation_in_txn(write_txn: &redb::WriteTransaction) -> Result<u64> {
    let mut counter = write_txn.open_table_logged(MATVIEW_GENERATION_COUNTER_TABLE)?;
    let current = counter.get(COUNTER_KEY)?.map(|v| v.value()).unwrap_or(1);
    let next = current
        .checked_add(1)
        .ok_or(CatalogError::TableGenerationCounterOverflow)?;
    counter.insert(COUNTER_KEY, next)?;
    Ok(current)
}

/// v2 のヘッダ 18 バイトを組む。世代・版が 0 は払い出しの不変条件違反として拒否する（fail-closed）。
pub(super) fn encode_v2_header(populated: bool, lineage: MatviewLineage) -> Result<Vec<u8>> {
    if lineage.generation == 0 || lineage.version == 0 {
        return Err(CatalogError::Invalid(
            "materialized view lineage out of range".to_string(),
        ));
    }
    let mut out = Vec::with_capacity(V2_HEADER_LEN);
    out.push(FORMAT_V2);
    out.push(u8::from(populated));
    out.extend_from_slice(&lineage.generation.to_le_bytes());
    out.extend_from_slice(&lineage.version.to_le_bytes());
    Ok(out)
}

/// 世代・版の 16 バイト（v2 の添字 2..18）を読む。0 は範囲外で `CorruptSchema`。
pub(super) fn decode_v2_fields(raw: &[u8]) -> Result<MatviewLineage> {
    let truncated = || corrupt("materialized view definition truncated");
    let (g, v) = raw.split_at_checked(8).ok_or_else(truncated)?;
    let generation = u64::from_le_bytes(g.try_into().map_err(|_| truncated())?);
    let version = u64::from_le_bytes(v.try_into().map_err(|_| truncated())?);
    if generation == 0 || version == 0 {
        return Err(corrupt("materialized view lineage out of range"));
    }
    Ok(MatviewLineage {
        generation,
        version,
    })
}

/// 格納 blob から世代・版を読む。v1 は 0・0（未帰属）。未知の形式・短い値・範囲外は `CorruptSchema`。
pub(crate) fn lineage_of_bytes(bytes: &[u8]) -> Result<MatviewLineage> {
    match bytes.first().copied() {
        Some(FORMAT_V1) => Ok(MatviewLineage {
            generation: 0,
            version: 0,
        }),
        Some(FORMAT_V2) => {
            let raw = bytes
                .get(V1_HEADER_LEN..V2_HEADER_LEN)
                .ok_or_else(|| corrupt("materialized view definition truncated"))?;
            decode_v2_fields(raw)
        }
        _ => Err(corrupt("unknown materialized view definition version")),
    }
}

/// `src` のスナップショットで matview `name` の世代・版を読む。定義が無ければ `None`。
pub(crate) fn read_lineage_in<R: ReadSource>(
    src: &R,
    name: &str,
) -> Result<Option<MatviewLineage>> {
    let table = match src.open_table(MATERIALIZED_VIEWS_TABLE) {
        Ok(t) => t,
        Err(redb::TableError::TableDoesNotExist(_)) => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let guard = table.get(name)?;
    guard.map(|g| lineage_of_bytes(g.value())).transpose()
}

/// 格納済みの v2 定義の世代・版だけを固定位置で差し替える（再符号化しない）。v1・定義なし・範囲外の値は
/// `Err`（v1 を黙って v2 へ上げない。移行は #3938）。
pub(crate) fn store_lineage_in_txn(
    write_txn: &redb::WriteTransaction,
    name: &str,
    lineage: MatviewLineage,
) -> Result<()> {
    let mut table = write_txn.open_table_logged(MATERIALIZED_VIEWS_TABLE)?;
    let mut bytes = match table.get(name)? {
        Some(g) => g.value().to_vec(),
        None => return Err(CatalogError::ViewNotFound(name.to_string())),
    };
    if bytes.first() != Some(&FORMAT_V2) {
        return Err(corrupt("unknown materialized view definition version"));
    }
    let header = encode_v2_header(false, lineage)?;
    let new_fields = header
        .get(V1_HEADER_LEN..V2_HEADER_LEN)
        .ok_or_else(|| corrupt("materialized view definition truncated"))?;
    let fields = bytes
        .get_mut(V1_HEADER_LEN..V2_HEADER_LEN)
        .ok_or_else(|| corrupt("materialized view definition truncated"))?;
    fields.copy_from_slice(new_fields);
    table.insert(name, bytes.as_slice())?;
    Ok(())
}

/// 定義の版を 1 進めて、新しい (世代・版) を返す（`REFRESH ... WITH DATA` の版の更新。#3943）。世代は変えない。
/// 再符号化せず [`store_lineage_in_txn`] の固定位置の差し替えだけで進めるので、指紋・同一性は変わらない。
/// 世代 0（未帰属の v1）・定義なし・版の溢れは、値を含まない固定文言のエラーで何も書かない（fail-closed）。
pub(crate) fn bump_version_in_txn(
    write_txn: &redb::WriteTransaction,
    name: &str,
) -> Result<MatviewLineage> {
    let current = read_lineage_in(write_txn, name)?
        .ok_or_else(|| CatalogError::ViewNotFound(name.to_string()))?;
    if current.generation == 0 {
        return Err(corrupt("materialized view entities are not attributed"));
    }
    let version = current
        .version
        .checked_add(1)
        .ok_or_else(|| corrupt("materialized view lineage out of range"))?;
    let next = MatviewLineage {
        generation: current.generation,
        version,
    };
    store_lineage_in_txn(write_txn, name, next)?;
    Ok(next)
}

/// 定義の世代を新しい世代へ進め、（旧 (世代・版), 新 (世代・版)）を返す（`REFRESH ... WITH NO DATA`。#3948）。
/// 新しい世代は CREATE と同じ専用カウンタから払い出し、版は初期値へ戻す。再符号化せず [`store_lineage_in_txn`] の
/// 固定位置の差し替えだけで進めるので、`populated` のバイト・指紋・同一性・`relation_revision` は変わらない。
/// 世代 0（未帰属の v1）・定義なし・カウンタの溢れは、値を含まない固定文言のエラーで何も書かない（fail-closed）。
/// 旧世代の掃除要求は呼び出し元が世代を進めた後に同じ txn で書く（要求は現行以上の世代を拒否するため）。
pub(crate) fn advance_generation_in_txn(
    write_txn: &redb::WriteTransaction,
    name: &str,
) -> Result<(MatviewLineage, MatviewLineage)> {
    let retired = read_lineage_in(write_txn, name)?
        .ok_or_else(|| CatalogError::ViewNotFound(name.to_string()))?;
    if retired.generation == 0 {
        return Err(corrupt("materialized view entities are not attributed"));
    }
    let next = MatviewLineage {
        generation: stamp_matview_generation_in_txn(write_txn)?,
        version: INITIAL_VERSION,
    };
    store_lineage_in_txn(write_txn, name, next)?;
    Ok((retired, next))
}

/// 旧形式（v1）の定義 blob を、世代 `generation`・初期の版の v2 へ上げた blob を返す（#3938 の移行用）。
/// 本体の bytes は 1 バイトも変えない（再符号化しない。指紋・同一性は [`to_v1_layout_within_budget`] が
/// v1 へ写すので変わらない）。`populated` の値も保つ。v1 でない・短い・世代 0 は `CorruptSchema`/`Invalid`。
pub(super) fn attribute_v1_bytes(bytes: &[u8], generation: u64) -> Result<Vec<u8>> {
    if bytes.first() != Some(&FORMAT_V1) {
        return Err(corrupt("unknown materialized view definition version"));
    }
    let populated = *bytes
        .get(1)
        .ok_or_else(|| corrupt("materialized view definition truncated"))?;
    let body = bytes
        .get(V1_HEADER_LEN..)
        .ok_or_else(|| corrupt("materialized view definition truncated"))?;
    let mut header = encode_v2_header(
        populated != 0,
        MatviewLineage {
            generation,
            version: INITIAL_VERSION,
        },
    )?;
    if let Some(p) = header.get_mut(1) {
        *p = populated;
    }
    header.extend_from_slice(body);
    Ok(header)
}

fn over_budget() -> CatalogError {
    CatalogError::ViewLimitExceeded("referenced relation definitions are too large".to_string())
}

/// 予算内のときだけ複製する（確保の前に長さで判定する）。
fn copy_within_budget(bytes: &[u8], budget: usize) -> Result<Vec<u8>> {
    if bytes.len() > budget {
        return Err(over_budget());
    }
    Ok(bytes.to_vec())
}

/// 格納 blob を、世代・版を除いた v1 レイアウトへ写して複製する（指紋・portal の同一性用）。
/// v2 は `[1, populated] ++ 本体`、v1 はそのまま。複製の前に写した後の長さを `budget` と比べ、超過は
/// 確保の前に `ViewLimitExceeded`。既知の形式で短い値は `CorruptSchema`（同一性を「変化なし」に倒さない）。
/// 未知の形式は写さずそのまま複製する（portal は復号せず保持するだけの既存の挙動を保つ。閉包は復号で拒否する）。
pub(crate) fn to_v1_layout_within_budget(bytes: &[u8], budget: usize) -> Result<Vec<u8>> {
    let body_start = match bytes.first().copied() {
        Some(FORMAT_V1) => V1_HEADER_LEN,
        Some(FORMAT_V2) => V2_HEADER_LEN,
        // 未知の形式は写さず、そのままの複製を同一性として保持する（portal は定義を復号せず保持するだけで、
        // 破損の拒否は復号する閉包側が担う。バイト列の比較で変化は検知できる）。
        _ => return copy_within_budget(bytes, budget),
    };
    let populated = *bytes
        .get(1)
        .ok_or_else(|| corrupt("materialized view definition truncated"))?;
    // v2 は除く世代・版の範囲を先に検証する（0 などの破損を v1 へ写して見逃さない）。
    if body_start == V2_HEADER_LEN {
        let raw = bytes
            .get(V1_HEADER_LEN..V2_HEADER_LEN)
            .ok_or_else(|| corrupt("materialized view definition truncated"))?;
        decode_v2_fields(raw)?;
    }
    let body = bytes
        .get(body_start..)
        .ok_or_else(|| corrupt("materialized view definition truncated"))?;
    let mapped_len = V1_HEADER_LEN
        .checked_add(body.len())
        .ok_or_else(|| corrupt("materialized view definition truncated"))?;
    if mapped_len > budget {
        return Err(over_budget());
    }
    let mut out = Vec::new();
    out.try_reserve_exact(mapped_len)
        .map_err(|_| corrupt("materialized view allocation failed"))?;
    out.extend_from_slice(&[FORMAT_V1, populated]);
    out.extend_from_slice(body);
    Ok(out)
}

#[cfg(test)]
mod tests;
