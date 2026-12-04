//! 掃除要求 1 件ぶんの「1 txn の削除」の本体（TABLE-42 のポインタ。Issue #3949。設計記録:
//! `docs/design/matview-materialization-boundary.md` の 5・5.2 節）。
//!
//! 役割: DROP 系が書いた（名前, 世代）の掃除要求（[`super::cleanup_requests`]）を起点に、その世代へ帰属した物理的な
//! 実体（世代つきのメタ・行表・実体化待ちの印、要求の世代へ帰属した旧レイアウトと帰属の記録）を、1 txn あたり
//! `budget` 件を上限に消す。呼び出し元は core 層の掃除ジョブ（`core/matview_cleanup.rs`。writer の取得・commit・
//! カーソル・ログ・起動の契機を担う）で、この関数は write txn の中の削除と再開位置の更新だけを行い、commit・破棄は
//! 呼び出し元が決める（`Progressed`・`Completed` のときだけ commit し、それ以外は何も書いていない）。
//!
//! 段階（再開位置の 1 バイト。削除は範囲の先頭から消費するのでキーのカーソルは持たない）:
//! 1 世代つきメタ → 2 世代つき行表 → 3 印 → 4 旧メタ → 5 旧行表 → 6 最終（点検査し直して帰属の記録と要求を消す）。
//! どの段でも「メタを先に、行表を後に」消す。整合検査の `matview_rows_table_missing`（メタがあるのに行表が無い）を
//! 途中の commit で起こさないため。帰属の記録は最後の txn でだけ消す。旧レイアウトが残るうちに記録を消すと、同名で
//! 作り直した定義からその旧レイアウトが「帰属待ち」に見え、古い実体が読めてしまうため（P0）。
//!
//! テナント境界（P0）: 対象は（名前, `[世代 BE]`）の鍵の接頭辞の完全一致だけで決め、注入集合や利用者の入力からは決めない。
//! 要求の世代が書く txn の中で読み直した定義の現行の世代以上なら何も書かない（fail-closed。要求を残し整合検査に任せる）。
//! 旧レイアウトは帰属の記録の世代が要求の世代と一致するときだけ消す。一意性の有効性の状態（`unique_validity`）は
//! 世代を持たない鍵（名前・文脈）なので触れない（同名で作り直した現行の状態を消さないため）。エラー文言・戻り値は
//! 名前・世代・件数を含まない。

use redb::{ReadableTable, TableDefinition};

use super::cleanup_requests::{
    decode_stage, encode_stage, read_cleanup_request_in, remove_cleanup_request_in_txn,
    update_cleanup_progress_in_txn,
};
use super::entity_location::{
    collect_meta_keys_limited, meta_present_in, recorded_attribution_in,
    remove_legacy_attribution_in_txn, GENERATION_ENTITY_META_TABLE, LEGACY_ENTITY_META_TABLE,
    ROWS_TABLE_PREFIX,
};
use super::lineage::read_lineage_in;
use super::materialization_marks::{
    marks_of_generation_present_in, remove_marks_of_generation_in_txn,
};
use crate::catalog::Result;
use crate::storage::change_log::CaptureWriteTxn as _;
use crate::storage::read_source::ReadSource;

const STAGE_GEN_META: u8 = 1;
const STAGE_GEN_ROWS: u8 = 2;
const STAGE_MARKS: u8 = 3;
const STAGE_LEGACY_META: u8 = 4;
const STAGE_LEGACY_ROWS: u8 = 5;
const STAGE_FINAL: u8 = 6;

/// 1 txn の処理結果。テナント・名前・世代・件数を持たない。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CleanupStep {
    /// 削除して再開位置を保存した（残りがある）。呼び出し元は commit する。
    Progressed,
    /// 実体・印・要求をすべて消した。呼び出し元は commit する。
    Completed,
    /// 要求の世代が定義の現行の世代以上（生きた実体を指す）。何も書いていない。要求は残す。
    SkippedLive,
    /// 要求が既に無い。何も書いていない。
    Gone,
}

/// 行表の型（`materialized.rs` の行表と同じ型の組）。
type RowsDef<'a> = TableDefinition<'a, (&'static [u8], u64), &'static [u8]>;

/// 行表 `table_name` の行を先頭から最大 `budget` 件消し、消した件数を返す。`budget` 未満で尽きたときは行表そのものも
/// 消す（空の表を残さない）。表が無ければ 0。
fn drain_rows_table(
    write_txn: &redb::WriteTransaction,
    table_name: &str,
    budget: usize,
) -> Result<usize> {
    let def: RowsDef = TableDefinition::new(table_name);
    let keys: Vec<(Vec<u8>, u64)> = {
        let table = match ReadSource::open_table(write_txn, def) {
            Ok(t) => t,
            Err(redb::TableError::TableDoesNotExist(_)) => return Ok(0),
            Err(e) => return Err(e.into()),
        };
        let mut out = Vec::new();
        for item in table.iter()? {
            if out.len() >= budget {
                break;
            }
            let (k, _) = item?;
            let (ctx, seq) = k.value();
            out.push((ctx.to_vec(), seq));
        }
        out
    };
    {
        let mut table = write_txn.open_table_logged(def)?;
        for (ctx, seq) in &keys {
            table.remove((ctx.as_slice(), *seq))?;
        }
    }
    if keys.len() < budget {
        write_txn.delete_table_logged(def)?;
    }
    Ok(keys.len())
}

/// メタ表 `def` の（名前[, 世代]）の範囲を最大 `budget` 件消し、消した件数を返す（表が無ければ作らず 0）。
fn drain_meta(
    write_txn: &redb::WriteTransaction,
    def: TableDefinition<(&str, &[u8]), &[u8]>,
    name: &str,
    generation: Option<u64>,
    budget: usize,
) -> Result<usize> {
    let keys = {
        let table = match ReadSource::open_table(write_txn, def) {
            Ok(t) => t,
            Err(redb::TableError::TableDoesNotExist(_)) => return Ok(0),
            Err(e) => return Err(e.into()),
        };
        collect_meta_keys_limited(&table, name, generation, budget)?
    };
    if keys.is_empty() {
        return Ok(0);
    }
    let mut table = write_txn.open_table_logged(def)?;
    for ctx in &keys {
        table.remove((name, ctx.as_slice()))?;
    }
    Ok(keys.len())
}

/// 行表が（型が違う場合も含め）存在するか。最終確認の点検査。
fn rows_table_present(write_txn: &redb::WriteTransaction, table_name: &str) -> Result<bool> {
    let def: RowsDef = TableDefinition::new(table_name);
    match ReadSource::open_table(write_txn, def) {
        Ok(_) => Ok(true),
        Err(redb::TableError::TableDoesNotExist(_)) => Ok(false),
        Err(redb::TableError::TableTypeMismatch { .. }) => Ok(true),
        Err(e) => Err(e.into()),
    }
}

/// 要求（`name`・`generation`）の掃除を 1 txn ぶん進める。`budget` は 1 txn の削除件数の上限（段階をまたいで共有。
/// 0 は 1 に丸める）。書き込みは `write_txn` の中だけで、commit・破棄は呼び出し元が行う。
pub(crate) fn cleanup_step_in_txn(
    write_txn: &redb::WriteTransaction,
    name: &str,
    generation: u64,
    budget: usize,
) -> Result<CleanupStep> {
    let Some(progress) = read_cleanup_request_in(write_txn, name, generation)? else {
        return Ok(CleanupStep::Gone);
    };
    if let Some(lineage) = read_lineage_in(write_txn, name)? {
        if generation >= lineage.generation {
            return Ok(CleanupStep::SkippedLive);
        }
    }
    let gen_rows = format!("{ROWS_TABLE_PREFIX}{name}/{generation}");
    let legacy_rows = format!("{ROWS_TABLE_PREFIX}{name}");
    let legacy_owned = recorded_attribution_in(write_txn, name)? == Some(generation);
    let mut stage = decode_stage(&progress)
        .filter(|s| *s <= STAGE_FINAL)
        .unwrap_or(STAGE_GEN_META);
    let mut budget = budget.max(1);
    loop {
        if stage != STAGE_FINAL && budget == 0 {
            update_cleanup_progress_in_txn(write_txn, name, generation, &encode_stage(stage))?;
            return Ok(CleanupStep::Progressed);
        }
        match stage {
            STAGE_GEN_META => {
                let n = drain_meta(
                    write_txn,
                    GENERATION_ENTITY_META_TABLE,
                    name,
                    Some(generation),
                    budget,
                )?;
                budget = budget.saturating_sub(n);
            }
            STAGE_GEN_ROWS => {
                budget = budget.saturating_sub(drain_rows_table(write_txn, &gen_rows, budget)?);
            }
            STAGE_MARKS => {
                let n = remove_marks_of_generation_in_txn(write_txn, name, generation, budget)?;
                budget = budget.saturating_sub(n);
            }
            STAGE_LEGACY_META => {
                if legacy_owned {
                    let n = drain_meta(write_txn, LEGACY_ENTITY_META_TABLE, name, None, budget)?;
                    budget = budget.saturating_sub(n);
                }
            }
            STAGE_LEGACY_ROWS => {
                if legacy_owned {
                    budget =
                        budget.saturating_sub(drain_rows_table(write_txn, &legacy_rows, budget)?);
                }
            }
            _ => {
                // 最終: すべての範囲が空であることを同じ txn で点検査し直す。残りがあれば要求を残して段階 1 へ戻す。
                let remains = meta_present_in(
                    write_txn,
                    GENERATION_ENTITY_META_TABLE,
                    name,
                    Some(generation),
                )? || rows_table_present(write_txn, &gen_rows)?
                    || marks_of_generation_present_in(write_txn, name, generation)?
                    || (legacy_owned
                        && (meta_present_in(write_txn, LEGACY_ENTITY_META_TABLE, name, None)?
                            || rows_table_present(write_txn, &legacy_rows)?));
                if remains {
                    update_cleanup_progress_in_txn(
                        write_txn,
                        name,
                        generation,
                        &encode_stage(STAGE_GEN_META),
                    )?;
                    return Ok(CleanupStep::Progressed);
                }
                if legacy_owned {
                    remove_legacy_attribution_in_txn(write_txn, name)?;
                }
                remove_cleanup_request_in_txn(write_txn, name, generation)?;
                return Ok(CleanupStep::Completed);
            }
        }
        // 予算が残っていればその段は尽きた（削除が上限ちょうどなら尽きたかは分からないので、段を進めず、
        // ループ先頭で再開位置を保存して次の txn で確かめる）。
        if budget > 0 {
            stage = stage.saturating_add(1);
        }
    }
}

#[cfg(test)]
mod tests;
