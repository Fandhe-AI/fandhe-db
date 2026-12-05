//! 定義にも掃除要求にも属さない世代の実体の、掃除要求への登録（TABLE-42 のポインタ。Issue #3950。設計記録:
//! `docs/design/matview-materialization-boundary.md` の 5.2 節）。
//!
//! 役割: 起動時の掃除（`core/matview_startup_sweep.rs`。実行器の作業項目）が 1 ページずつ呼ぶ。実体の置き場所
//! （世代つきの行表名・世代つきメタ・旧メタ）から（名前, 世代）の候補を拾い、定義の世代より古い（または定義の無い）
//! 世代で、まだ掃除要求に覆われないものへ（名前, 世代）の要求を書く。**削除はしない**。削除は既存の掃除ジョブ
//! （[`super::cleanup_job`]。#3949）が要求を起点に行う（一括削除の第 2 の経路を作らない。分割 commit・段階・最終確認・
//! 旧レイアウトと帰属の記録の扱いは #3949 の実装をそのまま使う）。
//!
//! 触らないもの（fail-closed。整合検査が報告する）: 定義の現行の世代・それより新しい世代・世代 0（帰属待ちの v1）・
//! 10 進の正規形でない行表名・decode できない定義。旧レイアウトは、定義があるとき（帰属待ちの移行は #3938 の範囲）と、
//! 世代つきのメタと併存して帰属の記録が無いときは触らない。帰属の記録が無く定義も無い旧レイアウトだけ、DROP と同じく
//! 新しい世代を払い出して帰属の記録を書いてから要求を書く（同名で作り直した定義から古い旧実体を読ませない）。
//!
//! 印だけの孤児（定義なし・世代違い）は登録しない。実体化の再開走査（`core/matview_resume.rs`）が
//! `DefinitionMissing`・`GenerationMismatch` として（世代・版）の比較つきで消すため。
//!
//! テナント境界（P0）: 候補はテナントを持たない鍵（名前・世代）だけで決め、文脈キーを読まない。要求は表を 1 件書くだけで、
//! 他テナントの実体・印には触れない。エラー文言・戻り値は名前・世代・件数を含まない。

use std::collections::BTreeSet;
use std::ops::Bound;

use redb::{ReadableTable, TableHandle as _};

use super::cleanup_requests::{cleanup_request_covers_in, record_cleanup_request_in_txn};
use super::entity_location::{
    record_legacy_attribution_in_txn, recorded_attribution_in, split_rows_table_suffix,
    RowsTableLayout, GENERATION_ENTITY_META_TABLE, LEGACY_ENTITY_META_TABLE, ROWS_TABLE_PREFIX,
};
use super::lineage::{read_lineage_in, stamp_matview_generation_in_txn};
use crate::catalog::{CatalogError, Result};
use crate::storage::read_source::ReadSource;

/// 走査の再開位置（メモリだけに持つ。名前を含むのでログへ出さない）。
#[derive(Clone, PartialEq, Eq)]
pub(crate) enum OrphanCursor {
    /// 世代つき行表・旧行表の表名（直前に調べた表名より後ろから読む）。
    RowsTables(Option<String>),
    /// 世代つきメタ表の次に読む位置（この鍵以上）。
    GenMeta(Option<(String, Vec<u8>)>),
    /// 旧メタ表の次に読む名前（この名前以上）。
    LegacyMeta(Option<String>),
}

impl Default for OrphanCursor {
    fn default() -> Self {
        Self::RowsTables(None)
    }
}

impl std::fmt::Debug for OrphanCursor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("OrphanCursor(..)")
    }
}

/// 1 ページの結果。
#[derive(Debug)]
pub(crate) struct OrphanPage {
    /// 書いた要求の件数（0 なら何も書いていない。呼び出し元は txn を破棄できる）。
    pub(crate) written: usize,
    /// 続きがあるときだけ `Some`。
    pub(crate) next: Option<OrphanCursor>,
}

/// 定義の読み取りが `CorruptSchema` のときは触らない（`false`）。それ以外の読み取りエラーは伝える。
fn lineage_or_skip(
    write_txn: &redb::WriteTransaction,
    name: &str,
) -> Result<Option<Option<super::lineage::MatviewLineage>>> {
    match read_lineage_in(write_txn, name) {
        Ok(l) => Ok(Some(l)),
        Err(CatalogError::CorruptSchema(_)) => Ok(None),
        Err(e) => Err(e),
    }
}

/// （名前, 世代）を、定義の世代より古い（または定義が無い）かつ要求に覆われないときだけ登録する。書いたら `true`。
fn enroll_generation(
    write_txn: &redb::WriteTransaction,
    name: &str,
    generation: u64,
) -> Result<bool> {
    if generation == 0 {
        return Ok(false);
    }
    let Some(lineage) = lineage_or_skip(write_txn, name)? else {
        return Ok(false);
    };
    if lineage.is_some_and(|l| generation >= l.generation) {
        return Ok(false);
    }
    if cleanup_request_covers_in(write_txn, name, generation)? {
        return Ok(false);
    }
    match record_cleanup_request_in_txn(write_txn, name, generation) {
        Ok(()) => Ok(true),
        // 鍵が範囲外（名前の長さ等）。触らない。
        Err(CatalogError::Invalid(_)) => Ok(false),
        Err(e) => Err(e),
    }
}

/// 旧レイアウトの名前 `name` を扱う。判断は module doc のとおり。書いたら `true`。
fn enroll_legacy(write_txn: &redb::WriteTransaction, name: &str) -> Result<bool> {
    let Some(lineage) = lineage_or_skip(write_txn, name)? else {
        return Ok(false);
    };
    match recorded_attribution_in(write_txn, name)? {
        Some(g) if lineage.is_none_or(|l| g < l.generation) => {
            enroll_generation(write_txn, name, g)
        }
        Some(_) => Ok(false),
        // 定義があるときは帰属待ち・併存のどちらも #3938 の範囲か整合検査の報告に任せる。
        None if lineage.is_some() => Ok(false),
        None => {
            let generation = stamp_matview_generation_in_txn(write_txn)?;
            match record_cleanup_request_in_txn(write_txn, name, generation) {
                Ok(()) => {}
                Err(CatalogError::Invalid(_)) => return Ok(false),
                Err(e) => return Err(e),
            }
            record_legacy_attribution_in_txn(write_txn, name, generation)?;
            Ok(true)
        }
    }
}

/// 要求の登録を 1 ページ進める（最大 `limit` 件の候補を調べ、書く要求も `limit` 件以下）。書き込みは `write_txn` の中だけで、
/// commit・破棄は呼び出し元が行う。`cursor` の位置から読み、続きがあれば `next` を返す。
pub(crate) fn enroll_orphan_generations_page_in_txn(
    write_txn: &redb::WriteTransaction,
    cursor: &OrphanCursor,
    limit: usize,
) -> Result<OrphanPage> {
    let limit = limit.max(1);
    let mut written = 0usize;
    match cursor {
        OrphanCursor::RowsTables(after) => {
            // 行表名の昇順の先頭 `limit + 1` 件（`list_tables` の順序には依存しない）。メモリは `limit` に比例する。
            let mut names: BTreeSet<String> = BTreeSet::new();
            for handle in write_txn.list_tables()? {
                let table_name = handle.name();
                if !table_name.starts_with(ROWS_TABLE_PREFIX)
                    || after.as_deref().is_some_and(|a| table_name <= a)
                {
                    continue;
                }
                names.insert(table_name.to_string());
                if names.len() > limit.saturating_add(1) {
                    names.pop_last();
                }
            }
            let more = names.len() > limit;
            let mut last: Option<String> = None;
            for table_name in names.into_iter().take(limit) {
                if let Some(suffix) = table_name.strip_prefix(ROWS_TABLE_PREFIX) {
                    let (name, layout) = split_rows_table_suffix(suffix);
                    let wrote = match layout {
                        RowsTableLayout::Generation(g) => enroll_generation(write_txn, name, g)?,
                        RowsTableLayout::Legacy => enroll_legacy(write_txn, name)?,
                        RowsTableLayout::InvalidGeneration => false,
                    };
                    written = written.saturating_add(usize::from(wrote));
                }
                last = Some(table_name);
            }
            let next = if more {
                OrphanCursor::RowsTables(last)
            } else {
                OrphanCursor::GenMeta(None)
            };
            Ok(OrphanPage {
                written,
                next: Some(next),
            })
        }
        OrphanCursor::GenMeta(from) => {
            let mut lower = from.clone();
            let mut exhausted = false;
            for _ in 0..limit {
                let entry = {
                    let table =
                        match ReadSource::open_table(write_txn, GENERATION_ENTITY_META_TABLE) {
                            Ok(t) => Some(t),
                            Err(redb::TableError::TableDoesNotExist(_)) => None,
                            Err(e) => return Err(e.into()),
                        };
                    let Some(table) = table else {
                        exhausted = true;
                        break;
                    };
                    let bound = match &lower {
                        Some((n, c)) => Bound::Included((n.as_str(), c.as_slice())),
                        None => Bound::Unbounded,
                    };
                    let first = table
                        .range::<(&str, &[u8])>((bound, Bound::Unbounded))?
                        .next();
                    match first {
                        Some(item) => {
                            let (k, _) = item?;
                            let (n, raw) = k.value();
                            Some((n.to_string(), raw.to_vec()))
                        }
                        None => None,
                    }
                };
                let Some((name, raw)) = entry else {
                    exhausted = true;
                    break;
                };
                let generation = raw
                    .get(..8)
                    .and_then(|b| <[u8; 8]>::try_from(b).ok())
                    .map(u64::from_be_bytes);
                match generation {
                    Some(g) => {
                        let wrote = enroll_generation(write_txn, &name, g)?;
                        written = written.saturating_add(usize::from(wrote));
                        // 同じ世代の残りの文脈キーは読み飛ばす（世代の次の接頭辞へ）。溢れるときは次の名前へ。
                        lower = Some(match g.checked_add(1) {
                            Some(next) => (name, next.to_be_bytes().to_vec()),
                            None => (format!("{name}\0"), Vec::new()),
                        });
                    }
                    None => {
                        let mut succ = raw;
                        succ.push(0);
                        lower = Some((name, succ));
                    }
                }
            }
            let next = if exhausted {
                OrphanCursor::LegacyMeta(None)
            } else {
                OrphanCursor::GenMeta(lower)
            };
            Ok(OrphanPage {
                written,
                next: Some(next),
            })
        }
        OrphanCursor::LegacyMeta(from) => {
            let mut lower = from.clone();
            let mut exhausted = false;
            for _ in 0..limit {
                let name = {
                    let table = match ReadSource::open_table(write_txn, LEGACY_ENTITY_META_TABLE) {
                        Ok(t) => Some(t),
                        Err(redb::TableError::TableDoesNotExist(_)) => None,
                        Err(e) => return Err(e.into()),
                    };
                    let Some(table) = table else {
                        exhausted = true;
                        break;
                    };
                    let bound = match &lower {
                        Some(n) => Bound::Included((n.as_str(), &[][..])),
                        None => Bound::Unbounded,
                    };
                    let first = table
                        .range::<(&str, &[u8])>((bound, Bound::Unbounded))?
                        .next();
                    match first {
                        Some(item) => Some(item?.0.value().0.to_string()),
                        None => None,
                    }
                };
                let Some(name) = name else {
                    exhausted = true;
                    break;
                };
                let wrote = enroll_legacy(write_txn, &name)?;
                written = written.saturating_add(usize::from(wrote));
                lower = Some(format!("{name}\0"));
            }
            Ok(OrphanPage {
                written,
                next: if exhausted {
                    None
                } else {
                    Some(OrphanCursor::LegacyMeta(lower))
                },
            })
        }
    }
}
