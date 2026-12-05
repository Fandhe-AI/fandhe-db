//! 認証構成から外れた文脈の実体の回収の本体（TABLE-42 のポインタ。Issue #3950。設計記録:
//! `docs/design/matview-materialization-boundary.md` の 5 節）。
//!
//! 役割: 起動時の掃除（`core/matview_startup_sweep.rs`。実行器の作業項目）が名前ごとに呼ぶ。定義の現行の世代 `G` の実体
//! （世代つきのメタ・行表・実体化待ちの印・一意性の有効性。`G` へ帰属済みの旧レイアウトを含む）のうち、文脈が
//! 「認証構成に残る文脈キー」（`expected`）に無いものを、1 つの write txn あたり `budget` 件を上限に消す。
//! commit・破棄は呼び出し元が決める（戻り値が 0 なら何も書いていない）。0 を返すまで同じ名前で繰り返せば収束する。
//!
//! 順序（クラッシュ後の収束と読み取りの安全）: 一意性の有効性 → 世代つきのメタ → 印 → 旧メタの順に消し、予算が残った
//! ときだけ行表を消す。メタが先に無くなれば、その文脈の読み取りは「初回」の `55000` になり、行だけが残る状態は
//! 読まれない（整合検査も「メタの無い行」は報告しない）。途中で止まって「メタの無い行だけ」が残っても、次の走査が
//! 行表の文脈キーを見て拾う。外れた文脈が認証構成へ戻ってもメタが無いので旧実体は復活せず、次の
//! `REFRESH ... WITH DATA` の入れ替え（文脈の範囲を消してから書く）が残りの行を消す。
//!
//! テナント境界（P0）: 消す対象は `expected` との文脈キーのバイト列の完全一致だけで決める（鍵の文脈キーから
//! `PolicyContext` を作らない）。`expected` に含まれる文脈の実体・印・有効性には触れない（行表は文脈キーごとの範囲で
//! 読み飛ばす）。文脈キーとして decode できない鍵は消さない。定義が無い・世代 0・帰属待ちの旧レイアウトは何もしない
//! （#3938 の移行の範囲。孤児の世代は [`super::orphan_generations`] が要求へ登録する）。エラー文言・戻り値は
//! 名前・世代・件数・テナントを含まない。

use std::collections::HashSet;
use std::ops::Bound;

use redb::{ReadableTable, TableDefinition};

use super::entity_location::{
    collect_stale_keys_limited, meta_present_in, recorded_attribution_in,
    remove_legacy_attribution_in_txn, EntityLocation, GENERATION_ENTITY_META_TABLE,
    LEGACY_ENTITY_META_TABLE, ROWS_TABLE_PREFIX,
};
use super::lineage::read_lineage_in;
use super::materialization_marks::remove_stale_marks_of_generation_in_txn;
use super::unique_validity::remove_stale_unique_validity_in_txn;
use super::{ContextKey, MatviewRowsDef};
use crate::catalog::Result;
use crate::storage::change_log::CaptureWriteTxn as _;
use crate::storage::read_source::ReadSource;

/// 認証構成に残る文脈キーのバイト列の集合（鍵の文脈部との完全一致の判定用）。
pub(crate) fn expected_set(keys: &[ContextKey]) -> HashSet<Vec<u8>> {
    keys.iter().map(|k| k.as_bytes().to_vec()).collect()
}

/// メタ表 `def` の（名前[, 世代]）の範囲のうち、文脈が `expected` に無いものを最大 `limit` 件消す。
fn remove_stale_meta(
    write_txn: &redb::WriteTransaction,
    def: TableDefinition<(&str, &[u8]), &[u8]>,
    name: &str,
    generation: Option<u64>,
    expected: &HashSet<Vec<u8>>,
    limit: usize,
) -> Result<usize> {
    let keys = {
        let table = match ReadSource::open_table(write_txn, def) {
            Ok(t) => t,
            Err(redb::TableError::TableDoesNotExist(_)) => return Ok(0),
            Err(e) => return Err(e.into()),
        };
        collect_stale_keys_limited(&table, name, generation, expected, limit)?
    };
    if keys.is_empty() {
        return Ok(0);
    }
    let mut table = write_txn.open_table_logged(def)?;
    for raw in &keys {
        table.remove((name, raw.as_slice()))?;
    }
    Ok(keys.len())
}

/// 行表 `table_name` から、文脈が `expected` に無い行を最大 `limit` 件消す。期待する文脈の範囲は丸ごと読み飛ばす
/// （行を 1 件も読まない）。行表そのものは消さない（期待する文脈の行が残りうる）。表が無い・型が違う表は何もしない。
fn drain_stale_rows(
    write_txn: &redb::WriteTransaction,
    table_name: &str,
    expected: &HashSet<Vec<u8>>,
    limit: usize,
) -> Result<usize> {
    let def: MatviewRowsDef = TableDefinition::new(table_name);
    let keys: Vec<(Vec<u8>, u64)> = {
        let table = match ReadSource::open_table(write_txn, def) {
            Ok(t) => t,
            Err(redb::TableError::TableDoesNotExist(_))
            | Err(redb::TableError::TableTypeMismatch { .. }) => return Ok(0),
            Err(e) => return Err(e.into()),
        };
        let mut out: Vec<(Vec<u8>, u64)> = Vec::new();
        let mut after: Option<Vec<u8>> = None;
        while out.len() < limit {
            let first = match &after {
                None => table.iter()?.next(),
                Some(c) => table
                    .range::<(&[u8], u64)>((
                        Bound::Excluded((c.as_slice(), u64::MAX)),
                        Bound::Unbounded,
                    ))?
                    .next(),
            };
            let Some(first) = first else { break };
            let ctx: Vec<u8> = first?.0.value().0.to_vec();
            let stale = !expected.contains(&ctx) && ContextKey::from_stored_bytes(&ctx).is_some();
            if stale {
                for item in table.range((ctx.as_slice(), 0u64)..=(ctx.as_slice(), u64::MAX))? {
                    if out.len() >= limit {
                        break;
                    }
                    let (k, _) = item?;
                    let (c, seq) = k.value();
                    out.push((c.to_vec(), seq));
                }
            }
            after = Some(ctx);
        }
        out
    };
    if keys.is_empty() {
        return Ok(0);
    }
    let mut table = write_txn.open_table_logged(def)?;
    for (ctx, seq) in &keys {
        table.remove((ctx.as_slice(), *seq))?;
    }
    Ok(keys.len())
}

/// 行表が「無い」か「空」か（旧行表の後始末の判定用。型が違う表は「ある」扱いで触らない）。
fn rows_table_empty_or_absent(
    write_txn: &redb::WriteTransaction,
    table_name: &str,
) -> Result<bool> {
    let def: MatviewRowsDef = TableDefinition::new(table_name);
    match ReadSource::open_table(write_txn, def) {
        Ok(t) => Ok(t.iter()?.next().is_none()),
        Err(redb::TableError::TableDoesNotExist(_)) => Ok(true),
        Err(redb::TableError::TableTypeMismatch { .. }) => Ok(false),
        Err(e) => Err(e.into()),
    }
}

/// `name` の現行の世代の実体のうち、文脈が `expected` に無いものを、この txn で最大 `budget` 件（0 は 1 に丸める）消す。
/// 消した件数（旧レイアウトの後始末を含む）を返す。0 は「何も書いていない」で、呼び出し元は txn を破棄する。
/// 定義が無い・世代 0・帰属待ちの旧レイアウトは何もしない（0）。
pub(crate) fn sweep_removed_contexts_in_txn(
    write_txn: &redb::WriteTransaction,
    name: &str,
    expected: &[ContextKey],
    budget: usize,
) -> Result<usize> {
    let budget = budget.max(1);
    let Some(lineage) = read_lineage_in(write_txn, name)? else {
        return Ok(0);
    };
    let Some(loc) = EntityLocation::at(name, lineage.generation) else {
        return Ok(0);
    };
    let generation = loc.generation();
    if super::entity_location::legacy_pending_in(write_txn, name, generation)? {
        return Ok(0);
    }
    let set = expected_set(expected);
    let legacy_owned = recorded_attribution_in(write_txn, name)? == Some(generation);
    let mut left = budget;
    // 1) 一意性の有効性 → 世代つきのメタ → 印 → 旧メタ（読み取りを「初回」へ戻す部分を先に）。
    left = left.saturating_sub(remove_stale_unique_validity_in_txn(
        write_txn, name, &set, left,
    )?);
    if left > 0 {
        left = left.saturating_sub(remove_stale_meta(
            write_txn,
            GENERATION_ENTITY_META_TABLE,
            name,
            Some(generation),
            &set,
            left,
        )?);
    }
    if left > 0 {
        left = left.saturating_sub(remove_stale_marks_of_generation_in_txn(
            write_txn, name, generation, &set, left,
        )?);
    }
    if left > 0 && legacy_owned {
        left = left.saturating_sub(remove_stale_meta(
            write_txn,
            LEGACY_ENTITY_META_TABLE,
            name,
            None,
            &set,
            left,
        )?);
    }
    if left == 0 {
        return Ok(budget);
    }
    // 2) 予算が残った（メタ系が尽きた）ときだけ行表。メタの無い行だけが残る状態を作らない順序を保つ。
    let gen_rows = format!("{ROWS_TABLE_PREFIX}{name}/{generation}");
    left = left.saturating_sub(drain_stale_rows(write_txn, &gen_rows, &set, left)?);
    let legacy_rows = format!("{ROWS_TABLE_PREFIX}{name}");
    if left > 0 && legacy_owned {
        left = left.saturating_sub(drain_stale_rows(write_txn, &legacy_rows, &set, left)?);
    }
    if left == 0 {
        return Ok(budget);
    }
    let mut deleted = budget - left;
    // 3) 旧メタが 1 件も無く旧行表が空（または無い）なら、旧行表と帰属の記録を後始末する（REFRESH の入れ替えと同じ後始末）。
    //    行が残るうちは記録を消さない（旧実体が同名の再作成の定義から読めてしまうのを防ぐ）。
    if legacy_owned
        && !meta_present_in(write_txn, LEGACY_ENTITY_META_TABLE, name, None)?
        && rows_table_empty_or_absent(write_txn, &legacy_rows)?
    {
        let legacy: MatviewRowsDef = TableDefinition::new(&legacy_rows);
        write_txn.delete_table_logged(legacy)?;
        remove_legacy_attribution_in_txn(write_txn, name)?;
        deleted = deleted.saturating_add(1);
    }
    Ok(deleted)
}
