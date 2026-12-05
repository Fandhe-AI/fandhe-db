//! matview の「掃除要求」の永続形式と、書く・読む・列挙する・整合検査の部品（TABLE-42 のポインタ。Issue #3946。
//! 設計記録: `docs/design/matview-materialization-boundary.md` の 5.2・10 節）。
//!
//! 役割: DROP や `REFRESH ... WITH NO DATA` が無効にした実体の（名前, 世代）を、実体を同じ txn で消さずに
//! 「掃除要求」として別表 [`CLEANUP_REQUESTS_TABLE_NAME`] へ残すための部品を持つ。整合検査
//! （`storage::integrity`。[`super::audit_matview_rows`]・[`super::materialization_marks::audit_materialization_marks`]）は
//! 要求のある世代の実体・印を孤児として報告しない。本番の書き込みは、DROP 系 3 経路（DROP MATERIALIZED VIEW・連鎖削除・DROP SCHEMA CASCADE。
//! `drop_materialized_view_with`）へ #3947 で結線済み。`REFRESH ... WITH NO DATA` へは #3948 で結線済み（`retire_generation_for_no_data_in_txn`）。掃除ジョブは #3949 で結線済み。#3950（起動時の孤児の世代の登録。`orphan_generations`）も結線済み。
//!
//! 鍵は (matview 名, `[世代 u64 BE]` のちょうど 8 バイト)。世代 0 は払い出されない予約値で鍵にしない。
//! 文脈キー・テナントは持たない（1 つの世代に何文脈の実体があっても要求は 1 件）。
//! 値 v1: `[形式=1][再開位置のバイト列]`。再開位置が空なら未着手。意味（段階・カーソル）は #3949 が決める不透明な
//! バイト列で、長さは [`MAX_PROGRESS_LEN`] を上限とする。未知の形式・空の値・上限超過は decode 失敗
//! （`CorruptSchema`。固定の英語）。
//!
//! 要求の累積には上限を置かない（DROP を拒否しない）。滞留は整合検査の Warning（`MatviewCleanupPending`。固定の表名と
//! 件数だけ）で運用者に見せる。
//!
//! fail-closed（P0）: 現行または未来の世代の要求は書かない（生きた実体を掃除させない）。decode できない要求は
//! 孤児の報告を抑えない。書き込みは呼び出し元の write txn の中で `open_table_logged` により行い、commit・ROLLBACK は
//! 呼び出し元が担う。点読み・列挙は表が無いとき表を作らない。
//!
//! テナント境界（P0）: 書く・点読みは渡された 1 つの鍵だけに触れる。範囲を走査するのは列挙と整合検査だけで、
//! 値を利用者へ返さない。エラー文言は名前・世代・件数を含まない固定の英語。

use std::ops::Bound;

use redb::{ReadableTable, TableDefinition};

use super::corrupt;
use super::lineage::{read_lineage_in, MatviewLineage};
use crate::catalog::{CatalogError, Result, MAX_IDENTIFIER_LEN};
use crate::storage::change_log::CaptureWriteTxn as _;
use crate::storage::read_source::ReadSource;

/// 掃除要求の表名（整合検査の報告の表の識別にも使う固定名）。
pub(crate) const CLEANUP_REQUESTS_TABLE_NAME: &str = "matview_cleanup_requests";

/// 掃除要求の表。型の組は印・実体メタと同じなので、変更ログ・バックアップ・レプリカ・整合検査の既存の
/// 型の組の一覧がそのまま通る（`storage/table_image.rs` の `SHAPES` は変えない）。
const CLEANUP_REQUESTS_TABLE: TableDefinition<(&str, &[u8]), &[u8]> =
    TableDefinition::new(CLEANUP_REQUESTS_TABLE_NAME);

/// 値の形式。
const REQUEST_FORMAT_VERSION: u8 = 1;
/// 再開位置の長さの上限（段階 1 バイト＋世代 8 バイト＋文脈キーの最大長の目安）。
pub(crate) const MAX_PROGRESS_LEN: usize = 2 + 8 + crate::storage::MAX_TENANT_ID_LEN as usize;
/// 鍵の名前部の長さの上限。schema 修飾の matview は関係キー `#<schema_id>.<name>`（`schema_id` は u64 で最大 20 桁）で
/// 保存されるため、素の識別子の上限ではなく `'#'` ＋ 20 桁 ＋ `'.'` ＋ [`MAX_IDENTIFIER_LEN`] を上限にする。
/// 書く側（`check_key`）と読む側（`decode_key`）で同じ値を使う。
pub(crate) const MAX_KEY_NAME_LEN: usize = 1 + 20 + 1 + MAX_IDENTIFIER_LEN;
/// 列挙 1 ページの件数の上限（結果のメモリを `limit` に比例させる）。
pub(crate) const MAX_REQUEST_PAGE: usize = 256;

/// 掃除の再開位置（不透明なバイト列。空は未着手。意味は #3949 が決める）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct CleanupProgress(pub(crate) Vec<u8>);

/// 列挙の再開位置（直前に返した鍵の生バイトを包む不透明な型。壊れた鍵の次からも再開できる）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RequestCursor {
    name: String,
    generation_part: Vec<u8>,
}

/// 列挙の 1 項目。破損した項目は中身を持たず、呼び出し側が飛ばせる。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ListedRequest {
    /// 鍵・値とも decode できた項目。
    Valid {
        /// matview 名。
        name: String,
        /// 掃除対象の世代。
        generation: u64,
        /// 再開位置。
        progress: CleanupProgress,
    },
    /// 鍵（名前長・世代部・世代 0）または値を decode できない項目。
    Undecodable,
}

/// 列挙の 1 ページ。
#[derive(Debug, Clone)]
pub(crate) struct RequestPage {
    /// 項目（最大 `limit` 件）。
    pub(crate) entries: Vec<ListedRequest>,
    /// 続きがあるときだけ `Some`。
    pub(crate) next: Option<RequestCursor>,
}

fn invalid(msg: &str) -> CatalogError {
    CatalogError::Invalid(msg.to_string())
}

fn check_key(name: &str, generation: u64) -> Result<()> {
    if generation == 0 || name.is_empty() || name.len() > MAX_KEY_NAME_LEN {
        return Err(invalid("matview cleanup request key out of range"));
    }
    Ok(())
}

fn encode_request(progress: &CleanupProgress) -> Vec<u8> {
    let mut out = Vec::with_capacity(progress.0.len().saturating_add(1));
    out.push(REQUEST_FORMAT_VERSION);
    out.extend_from_slice(&progress.0);
    out
}

/// 値を decode する。再開位置の長さは複製の前に検査する。
fn decode_request(bytes: &[u8]) -> Result<CleanupProgress> {
    let bad = || corrupt("matview cleanup request is corrupt");
    let (&format, rest) = bytes.split_first().ok_or_else(bad)?;
    if format != REQUEST_FORMAT_VERSION || rest.len() > MAX_PROGRESS_LEN {
        return Err(bad());
    }
    Ok(CleanupProgress(rest.to_vec()))
}

/// 鍵（名前・世代部）を decode する。世代 0・8 バイトでない世代部・上限を超える名前は `None`。
fn decode_key(name: &str, generation_part: &[u8]) -> Option<u64> {
    if name.is_empty() || name.len() > MAX_KEY_NAME_LEN {
        return None;
    }
    let generation = u64::from_be_bytes(generation_part.try_into().ok()?);
    (generation != 0).then_some(generation)
}

/// 書く: 同じ txn の定義が無い、または定義の世代が要求の世代より新しいときだけ、鍵（名前・世代）へ「未着手」の要求を書く。
/// 呼び出し順は「定義を消した後、または世代を進めた後に、同じ txn で呼ぶ」。定義の現行または未来の世代・世代 0・
/// 不正な名前は `Err` で何も書かない（生きた実体を掃除させない）。既に要求があれば再開位置を保ってそのままにする
/// （冪等）。既存の値が decode できなければ未着手で置き換える（掃除をやり直すだけで安全）。表を作るのはこの部品だけ。
/// 結線先: DROP 系 3 経路（#3947）・`REFRESH ... WITH NO DATA`（#3948）。いずれも結線済み。
pub(crate) fn record_cleanup_request_in_txn(
    write_txn: &redb::WriteTransaction,
    name: &str,
    generation: u64,
) -> Result<()> {
    check_key(name, generation)?;
    let lineage: Option<MatviewLineage> = read_lineage_in(write_txn, name)?;
    if lineage.is_some_and(|l| generation >= l.generation) {
        return Err(invalid("matview cleanup request targets a live generation"));
    }
    let part = generation.to_be_bytes();
    let mut table = write_txn.open_table_logged(CLEANUP_REQUESTS_TABLE)?;
    let keep = match table.get((name, part.as_slice()))? {
        Some(g) => decode_request(g.value()).is_ok(),
        None => false,
    };
    if keep {
        return Ok(());
    }
    let value = encode_request(&CleanupProgress::default());
    table.insert((name, part.as_slice()), value.as_slice())?;
    Ok(())
}

/// 点読み: 鍵（名前・世代）の要求を `get` 1 回で読む。表が無い・要求が無ければ `None`（表を作らない）。
/// decode できない値は `CorruptSchema`（固定文言）。結線先: #3949（掃除ジョブ。結線済み）。
pub(crate) fn read_cleanup_request_in<S: ReadSource>(
    src: &S,
    name: &str,
    generation: u64,
) -> Result<Option<CleanupProgress>> {
    check_key(name, generation)?;
    let table = match src.open_table(CLEANUP_REQUESTS_TABLE) {
        Ok(t) => t,
        Err(redb::TableError::TableDoesNotExist(_)) => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let part = generation.to_be_bytes();
    let found = table.get((name, part.as_slice()))?;
    found.map(|g| decode_request(g.value())).transpose()
}

/// 掃除の段階の復号（再開位置の 1 バイト目）。空・0・壊れた再開位置は `None`（呼び出し側が段階 1 からやり直す）。
/// 段階の意味は `cleanup_job` が決める。
pub(crate) fn decode_stage(progress: &CleanupProgress) -> Option<u8> {
    match progress.0.first() {
        Some(&b) if b >= 1 => Some(b),
        _ => None,
    }
}

/// 段階を再開位置（1 バイト）へ符号化する。
pub(crate) fn encode_stage(stage: u8) -> CleanupProgress {
    CleanupProgress(vec![stage])
}

/// 既存の要求の再開位置だけを書き換える（掃除ジョブの進捗の保存。Issue #3949）。要求・表が無ければ何もしない
/// （表を作らない）。鍵が範囲外は `Err`。書き込みは呼び出し元の write txn の中で `open_table_logged` により行う。
pub(crate) fn update_cleanup_progress_in_txn(
    write_txn: &redb::WriteTransaction,
    name: &str,
    generation: u64,
    progress: &CleanupProgress,
) -> Result<()> {
    check_key(name, generation)?;
    if progress.0.len() > MAX_PROGRESS_LEN {
        return Err(invalid("matview cleanup progress out of range"));
    }
    let part = generation.to_be_bytes();
    let present = match ReadSource::open_table(write_txn, CLEANUP_REQUESTS_TABLE) {
        Ok(t) => t.get((name, part.as_slice()))?.is_some(),
        Err(redb::TableError::TableDoesNotExist(_)) => false,
        Err(e) => return Err(e.into()),
    };
    if !present {
        return Ok(());
    }
    let mut table = write_txn.open_table_logged(CLEANUP_REQUESTS_TABLE)?;
    let value = encode_request(progress);
    table.insert((name, part.as_slice()), value.as_slice())?;
    Ok(())
}

/// 要求を消す（掃除ジョブが、実体と印が無くなった txn で同時に消す。Issue #3949）。無ければ・表が無ければ何もしない
/// （表を作らない）。
pub(crate) fn remove_cleanup_request_in_txn(
    write_txn: &redb::WriteTransaction,
    name: &str,
    generation: u64,
) -> Result<()> {
    check_key(name, generation)?;
    let part = generation.to_be_bytes();
    let present = match ReadSource::open_table(write_txn, CLEANUP_REQUESTS_TABLE) {
        Ok(t) => t.get((name, part.as_slice()))?.is_some(),
        Err(redb::TableError::TableDoesNotExist(_)) => false,
        Err(e) => return Err(e.into()),
    };
    if present {
        let mut table = write_txn.open_table_logged(CLEANUP_REQUESTS_TABLE)?;
        table.remove((name, part.as_slice()))?;
    }
    Ok(())
}

/// 現行の世代を指す要求など、[`record_cleanup_request_in_txn`] が拒否する要求を生で書く（掃除ジョブの fail-closed の
/// テスト専用。拒否を迂回する旨をテストが明記する）。
#[cfg(test)]
pub(crate) fn insert_raw_request_for_test(
    write_txn: &redb::WriteTransaction,
    name: &str,
    generation: u64,
) -> Result<()> {
    let part = generation.to_be_bytes();
    let mut table = write_txn.open_table_logged(CLEANUP_REQUESTS_TABLE)?;
    let value = encode_request(&CleanupProgress::default());
    table.insert((name, part.as_slice()), value.as_slice())?;
    Ok(())
}

/// 整合検査用: decode できる要求があるときだけ `true`。表・要求が無い、鍵が範囲外、値が decode できない場合は
/// `false`（壊れた行で孤児の報告を抑えない）。I/O エラーだけを `Err` にする。
pub(crate) fn cleanup_request_covers_in<S: ReadSource>(
    src: &S,
    name: &str,
    generation: u64,
) -> Result<bool> {
    if check_key(name, generation).is_err() {
        return Ok(false);
    }
    let table = match src.open_table(CLEANUP_REQUESTS_TABLE) {
        Ok(t) => t,
        Err(redb::TableError::TableDoesNotExist(_)) => return Ok(false),
        Err(e) => return Err(e.into()),
    };
    let part = generation.to_be_bytes();
    let found = table.get((name, part.as_slice()))?;
    Ok(found.is_some_and(|g| decode_request(g.value()).is_ok()))
}

/// 列挙: 表全体を (名前・世代) 順に `after` の次から最大 `limit` 件（1〜[`MAX_REQUEST_PAGE`] に丸める。0 は `Err`）
/// 返す。結果のメモリは `limit` に比例する。続きがあるときだけ `next` を返す。破損した項目は
/// [`ListedRequest::Undecodable`] として返し、列挙を止めない。表が無ければ空（表を作らない）。結線先: #3949（掃除ジョブ。結線済み）。
pub(crate) fn list_cleanup_requests_page_in<S: ReadSource>(
    src: &S,
    after: Option<&RequestCursor>,
    limit: usize,
) -> Result<RequestPage> {
    if limit == 0 {
        return Err(invalid("matview cleanup request page limit out of range"));
    }
    let limit = limit.min(MAX_REQUEST_PAGE);
    let table = match src.open_table(CLEANUP_REQUESTS_TABLE) {
        Ok(t) => t,
        Err(redb::TableError::TableDoesNotExist(_)) => {
            return Ok(RequestPage {
                entries: Vec::new(),
                next: None,
            })
        }
        Err(e) => return Err(e.into()),
    };
    let lower = match after {
        Some(c) => Bound::Excluded((c.name.as_str(), c.generation_part.as_slice())),
        None => Bound::Unbounded,
    };
    let mut entries = Vec::new();
    let mut last: Option<RequestCursor> = None;
    for item in table.range::<(&str, &[u8])>((lower, Bound::Unbounded))? {
        let (k, v) = item?;
        if entries.len() == limit {
            return Ok(RequestPage {
                entries,
                next: last,
            });
        }
        let (name, part) = k.value();
        last = Some(RequestCursor {
            name: name.to_string(),
            generation_part: part.to_vec(),
        });
        entries.push(match (decode_key(name, part), decode_request(v.value())) {
            (Some(generation), Ok(progress)) => ListedRequest::Valid {
                name: name.to_string(),
                generation,
                progress,
            },
            _ => ListedRequest::Undecodable,
        });
    }
    Ok(RequestPage {
        entries,
        next: None,
    })
}

/// 整合検査の件数（種類ごと。キー・テナント・matview 名は含めない）。
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct CleanupRequestAudit {
    /// 掃除待ちの要求（鍵・値とも decode できるもの）の件数。
    pub(crate) pending: u64,
    /// 鍵（名前長・世代部・世代 0）または値を decode できない要求。
    pub(crate) undecodable: u64,
    /// 定義があり、要求の世代が定義の現行の世代以上の要求（生きた実体を指す）。
    pub(crate) targets_current: u64,
    /// 定義を読めず判定できなかった matview 名の数。
    pub(crate) unavailable: u64,
}

/// 名前ごとの定義の状態（直前の名前だけをキャッシュする）。
enum DefinitionState {
    Missing,
    Known(MatviewLineage),
    Unavailable,
}

/// 要求の表の全件を 1 回走査して種類ごとに数える。メモリは件数・名前数に依存しない。表が無ければ何もしない。
pub(crate) fn audit_cleanup_requests(
    read_txn: &redb::ReadTransaction,
) -> Result<CleanupRequestAudit> {
    let mut audit = CleanupRequestAudit::default();
    let table = match read_txn.open_table(CLEANUP_REQUESTS_TABLE) {
        Ok(t) => t,
        Err(redb::TableError::TableDoesNotExist(_)) => return Ok(audit),
        Err(e) => return Err(e.into()),
    };
    let mut cached: Option<(String, DefinitionState)> = None;
    for item in table.iter()? {
        let (k, v) = item?;
        let (name, part) = k.value();
        let Some((generation, _)) = decode_key(name, part).zip(decode_request(v.value()).ok())
        else {
            audit.undecodable = audit.undecodable.saturating_add(1);
            continue;
        };
        audit.pending = audit.pending.saturating_add(1);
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
            Some(DefinitionState::Known(l)) if generation >= l.generation => {
                audit.targets_current = audit.targets_current.saturating_add(1);
            }
            Some(DefinitionState::Missing)
            | Some(DefinitionState::Unavailable)
            | Some(DefinitionState::Known(_))
            | None => {}
        }
    }
    Ok(audit)
}

#[cfg(test)]
mod tests;
