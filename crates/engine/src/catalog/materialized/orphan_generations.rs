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

use redb::TableHandle as _;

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
    /// 世代つき行表・旧行表の走査。
    RowsTables(RowsScan),
    /// 世代つきメタ表の次に読む位置（この鍵以上）。
    GenMeta(Option<(String, Vec<u8>)>),
    /// 旧メタ表の次に読む名前（この名前以上）。
    LegacyMeta(Option<String>),
}

/// 行表名の走査の持ち方。1 回の掃除の実行で物理表の一覧を 1 度だけ引き、ページ間で使い回す（総列挙量を O(N) にする）。
#[derive(Clone, PartialEq, Eq)]
pub(crate) enum RowsScan {
    /// まだ一覧を引いていない（最初のページが引く）。
    Unloaded,
    /// 一覧を引いた時点の行表名（昇順。名前だけで、メモリは `snapshot_cap` 件が上限）。`pos` は次に調べる位置。
    /// 引いた後に作られた表は、この実行では調べない（起動後に生じる孤児は、その契機が要求を書く）。
    Snapshot {
        names: std::sync::Arc<Vec<String>>,
        pos: usize,
    },
    /// 行表の数が `snapshot_cap` を超えたときの退避。メモリを `limit` に比例させるため、ページごとに一覧を引き直し、
    /// 直前に調べた表名より後ろの先頭 `limit + 1` 件だけを持つ（総列挙量は O(N²/limit) に戻るが、上限を超える規模の
    /// ときだけ。メモリの上限を守ることを優先する）。
    Paged(Option<String>),
}

// 行表の一覧を引いた回数（`#[cfg(test)]` 限定。総列挙量が O(N) に収まることを回数で固定するための計数器）。
#[cfg(test)]
thread_local! {
    static ROWS_LISTINGS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// 行表の一覧を引いた回数（テスト専用）。
#[cfg(test)]
pub(crate) fn rows_listings_for_test() -> usize {
    ROWS_LISTINGS.with(|c| c.get())
}

/// read txn で物理表の一覧を引いて、行表名の昇順の一覧（上限 `cap` 件）を作る。超えたら `None`。
fn load_rows_snapshot(read: &redb::ReadTransaction, cap: usize) -> Result<Option<Vec<String>>> {
    #[cfg(test)]
    ROWS_LISTINGS.with(|c| c.set(c.get() + 1));
    let mut names: Vec<String> = Vec::new();
    for handle in read.list_tables()? {
        let table_name = handle.name();
        if table_name.starts_with(ROWS_TABLE_PREFIX) {
            if names.len() >= cap {
                return Ok(None);
            }
            names.push(table_name.to_string());
        }
    }
    names.sort_unstable();
    Ok(Some(names))
}

impl Default for OrphanCursor {
    fn default() -> Self {
        Self::RowsTables(RowsScan::Unloaded)
    }
}

impl std::fmt::Debug for OrphanCursor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("OrphanCursor(..)")
    }
}

/// 定義の読み取りが `CorruptSchema` のときは触らない（`None`）。それ以外の読み取りエラーは伝える。
fn lineage_or_skip<R: ReadSource>(
    src: &R,
    name: &str,
) -> Result<Option<Option<super::lineage::MatviewLineage>>> {
    match read_lineage_in(src, name) {
        Ok(l) => Ok(Some(l)),
        Err(CatalogError::CorruptSchema(_)) => Ok(None),
        Err(e) => Err(e),
    }
}

/// （名前, 世代）が、定義の世代より古い（または定義が無い）かつ要求に覆われないか（読むだけ）。
/// 計画（read txn）と登録（write txn の再確認）が同じ述語を使う。
fn generation_needs_request<R: ReadSource>(src: &R, name: &str, generation: u64) -> Result<bool> {
    if generation == 0 {
        return Ok(false);
    }
    let Some(lineage) = lineage_or_skip(src, name)? else {
        return Ok(false);
    };
    if lineage.is_some_and(|l| generation >= l.generation) {
        return Ok(false);
    }
    Ok(!cleanup_request_covers_in(src, name, generation)?)
}

/// 旧レイアウトの名前 `name` が登録（または帰属の記録）を要するか（読むだけ）。判断は module doc のとおり。
fn legacy_needs_enroll<R: ReadSource>(src: &R, name: &str) -> Result<bool> {
    let Some(lineage) = lineage_or_skip(src, name)? else {
        return Ok(false);
    };
    match recorded_attribution_in(src, name)? {
        Some(g) if lineage.is_none_or(|l| g < l.generation) => {
            generation_needs_request(src, name, g)
        }
        Some(_) => Ok(false),
        None => Ok(lineage.is_none()),
    }
}

/// （名前, 世代）を、定義の世代より古い（または定義が無い）かつ要求に覆われないときだけ登録する。書いたら `true`。
fn enroll_generation(
    write_txn: &redb::WriteTransaction,
    name: &str,
    generation: u64,
) -> Result<bool> {
    if !generation_needs_request(write_txn, name, generation)? {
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

/// 計画が拾った 1 件の対象。
enum Target {
    Generation { name: String, generation: u64 },
    Legacy { name: String },
}

/// 計画の 1 件。
struct Candidate {
    target: Target,
}

/// 1 ページぶんの計画（read txn で作る。名前を含むのでログへ出さない）。
pub(crate) struct OrphanPlan {
    candidates: Vec<Candidate>,
    /// 続きがあるときだけ `Some`。
    pub(crate) next: Option<OrphanCursor>,
}

impl OrphanPlan {
    /// 登録の対象が無い（write txn を取らなくてよい）とき `true`。
    pub(crate) fn is_empty(&self) -> bool {
        self.candidates.is_empty()
    }

    /// 計画の件数（テスト専用）。
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.candidates.len()
    }
}

/// 1 ページぶんの候補を **read txn だけで** 選ぶ（最大 `limit` 件の候補を調べ、登録を要するものだけを計画へ入れる）。
/// 物理表の一覧・メタの走査・定義と要求の読み取りは全部ここで済ませ、writer を握る側
/// （[`apply_orphan_plan_in_txn`]）の作業量を計画の件数（`limit` 以下）に比例させる。`cursor` の位置から読む。
/// 行表の一覧は 1 回の掃除の実行で 1 度だけ引き、`snapshot_cap` 件までは名前だけをカーソルに持ってページ間で使い回す
/// （[`RowsScan`]。超える規模ではページごとの引き直しへ退避する）。
pub(crate) fn plan_orphan_page(
    read: &redb::ReadTransaction,
    cursor: &OrphanCursor,
    limit: usize,
    snapshot_cap: usize,
) -> Result<OrphanPlan> {
    let limit = limit.max(1);
    let mut candidates: Vec<Candidate> = Vec::new();
    match cursor {
        OrphanCursor::RowsTables(scan) => {
            let scan = match scan {
                RowsScan::Unloaded => match load_rows_snapshot(read, snapshot_cap)? {
                    Some(names) => RowsScan::Snapshot {
                        names: std::sync::Arc::new(names),
                        pos: 0,
                    },
                    None => RowsScan::Paged(None),
                },
                other => other.clone(),
            };
            // このページの行表名と、続きの走査（`None` なら行表は終わり）。
            let (page_names, next_scan): (Vec<String>, Option<RowsScan>) = match scan {
                RowsScan::Snapshot { names, pos } => {
                    let end = pos.saturating_add(limit).min(names.len());
                    let page = names.get(pos..end).unwrap_or_default().to_vec();
                    let next =
                        (end < names.len()).then_some(RowsScan::Snapshot { names, pos: end });
                    (page, next)
                }
                RowsScan::Paged(after) => {
                    #[cfg(test)]
                    ROWS_LISTINGS.with(|c| c.set(c.get() + 1));
                    // 行表名の昇順の先頭 `limit + 1` 件（`list_tables` の順序には依存しない）。メモリは `limit` に比例する。
                    let mut names: BTreeSet<String> = BTreeSet::new();
                    for handle in read.list_tables()? {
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
                    let page: Vec<String> = names.into_iter().take(limit).collect();
                    let next = more.then(|| RowsScan::Paged(page.last().cloned()));
                    (page, next)
                }
                RowsScan::Unloaded => (Vec::new(), None),
            };
            for table_name in page_names {
                if let Some(suffix) = table_name.strip_prefix(ROWS_TABLE_PREFIX) {
                    let (name, layout) = split_rows_table_suffix(suffix);
                    let target = match layout {
                        RowsTableLayout::Generation(g) => generation_needs_request(read, name, g)?
                            .then(|| Target::Generation {
                                name: name.to_string(),
                                generation: g,
                            }),
                        RowsTableLayout::Legacy => {
                            legacy_needs_enroll(read, name)?.then(|| Target::Legacy {
                                name: name.to_string(),
                            })
                        }
                        RowsTableLayout::InvalidGeneration => None,
                    };
                    if let Some(target) = target {
                        candidates.push(Candidate { target });
                    }
                }
            }
            let next = match next_scan {
                Some(scan) => OrphanCursor::RowsTables(scan),
                None => OrphanCursor::GenMeta(None),
            };
            Ok(OrphanPlan {
                candidates,
                next: Some(next),
            })
        }
        OrphanCursor::GenMeta(from) => {
            let mut lower = from.clone();
            let mut exhausted = false;
            let table = match ReadSource::open_table(read, GENERATION_ENTITY_META_TABLE) {
                Ok(t) => Some(t),
                Err(redb::TableError::TableDoesNotExist(_)) => None,
                Err(e) => return Err(e.into()),
            };
            match table {
                None => exhausted = true,
                Some(table) => {
                    for _ in 0..limit {
                        let bound = match &lower {
                            Some((n, c)) => Bound::Included((n.as_str(), c.as_slice())),
                            None => Bound::Unbounded,
                        };
                        let first = table
                            .range::<(&str, &[u8])>((bound, Bound::Unbounded))?
                            .next();
                        let Some(item) = first else {
                            exhausted = true;
                            break;
                        };
                        let (name, raw) = {
                            let (k, _) = item?;
                            let (n, raw) = k.value();
                            (n.to_string(), raw.to_vec())
                        };
                        let generation = raw
                            .get(..8)
                            .and_then(|b| <[u8; 8]>::try_from(b).ok())
                            .map(u64::from_be_bytes);
                        match generation {
                            Some(g) => {
                                if generation_needs_request(read, &name, g)? {
                                    candidates.push(Candidate {
                                        target: Target::Generation {
                                            name: name.clone(),
                                            generation: g,
                                        },
                                    });
                                }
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
                }
            }
            let next = if exhausted {
                OrphanCursor::LegacyMeta(None)
            } else {
                OrphanCursor::GenMeta(lower)
            };
            Ok(OrphanPlan {
                candidates,
                next: Some(next),
            })
        }
        OrphanCursor::LegacyMeta(from) => {
            let mut lower = from.clone();
            let mut exhausted = false;
            let table = match ReadSource::open_table(read, LEGACY_ENTITY_META_TABLE) {
                Ok(t) => Some(t),
                Err(redb::TableError::TableDoesNotExist(_)) => None,
                Err(e) => return Err(e.into()),
            };
            match table {
                None => exhausted = true,
                Some(table) => {
                    for _ in 0..limit {
                        let bound = match &lower {
                            Some(n) => Bound::Included((n.as_str(), &[][..])),
                            None => Bound::Unbounded,
                        };
                        let first = table
                            .range::<(&str, &[u8])>((bound, Bound::Unbounded))?
                            .next();
                        let Some(item) = first else {
                            exhausted = true;
                            break;
                        };
                        let name = item?.0.value().0.to_string();
                        if legacy_needs_enroll(read, &name)? {
                            candidates.push(Candidate {
                                target: Target::Legacy { name: name.clone() },
                            });
                        }
                        lower = Some(format!("{name}\0"));
                    }
                }
            }
            Ok(OrphanPlan {
                candidates,
                next: if exhausted {
                    None
                } else {
                    Some(OrphanCursor::LegacyMeta(lower))
                },
            })
        }
    }
}

/// 計画の対象を write txn で再確認しながら登録し、書いた要求の件数を返す。書き込みは `write_txn` の中だけで、commit・破棄は
/// 呼び出し元が行う。read txn と write txn の間に変わった状態（定義の作成・世代の更新・要求の登録）は、登録の直前に
/// `enroll_*` が定義と要求を読み直す同じ述語で確かめ、該当しなくなった対象には書かない（現行・未来の世代を誤って要求へ
/// しない）。間に実体そのものが消えた場合は、消えた実体への要求が 1 件残りうるが、掃除ジョブが「実体なし」として畳む
/// 無害な冪等の要求なので、write txn 側の物理表の一覧の全件走査（点確認の代用）は行わない。
/// writer を握る間に走るのは計画の件数ぶんだけ。
pub(crate) fn apply_orphan_plan_in_txn(
    write_txn: &redb::WriteTransaction,
    plan: &OrphanPlan,
) -> Result<usize> {
    let mut written = 0usize;
    for c in &plan.candidates {
        let wrote = match &c.target {
            Target::Generation { name, generation } => {
                enroll_generation(write_txn, name, *generation)?
            }
            Target::Legacy { name } => enroll_legacy(write_txn, name)?,
        };
        written = written.saturating_add(usize::from(wrote));
    }
    Ok(written)
}
