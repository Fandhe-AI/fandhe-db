//! JOIN 結果に対する集計形（`COUNT`／`SUM`／`AVG`／`MIN`／`MAX`・`GROUP BY`・
//! `HAVING`・`ORDER BY`・`LIMIT`／`OFFSET`。Issue #1190、SQL-28・RLS-10、TASK-212）。
//!
//! 責務境界: `sql::join::exec` が返した（RLS 適用済みの可視行だけから作った）結合
//! タプルをグループ化して集計する。第 2 の集計エンジンは作らず、集計値の型・
//! `22003`（桁あふれ）・`finish` は既存の [`Accumulator`]（`sql::aggregate`）を、
//! `HAVING` の判定・集計値の並べ替えは `sql::group_by` の既存比較器を再利用する
//! （`sql::window` が窓集計で採る方式と同じ）。結合行は embedding を持たないため
//! VECTOR 列を引数とする集計は束縛段で拒否済み。
//!
//! NULL の扱い: NULL 補完された relation を引数とする集計項目は NULL 入力として
//! 観測しない（`COUNT(*)` だけは常に数える）。`GROUP BY` の NULL キーは 1 つの
//! グループにまとめる（PostgreSQL と同じ）。`GROUP BY` なしの集計は、結合結果が
//! 0 行でも 1 行を返す（`COUNT` は 0、他は NULL）。`GROUP BY` ありで 0 行なら
//! 0 行を返す。`ORDER BY` が無いときのグループ順は、キー昇順（NULL 末尾）の
//! 決定的な順序にする。

use std::cmp::Ordering;
use std::collections::HashMap;

use crate::catalog::ColumnType;
use crate::sql::aggregate::{Accumulator, RowVector};
use crate::sql::allowlist::SqlSurfaceError;
use crate::sql::exec::{Cell, ColumnMeta, QueryResult, ResultRow};
use crate::sql::expr_program::StackValue;
use crate::sql::parser::AggregateInput;

use super::exec::Tuples;
use super::plan::{AggOrder, AggOrderTarget, AggOut, AggPlan};
use super::residual::{key_scalar, row_at};
use super::values::{cell_scalar, cmp_val, compare_order, encode_key_component};
use super::{cell_payload_bytes, JoinBudget};
use crate::sql::order_value::{
    compare_order_key, expr_value_to_order_value, NullPlacement, OrderValue,
};
use crate::sql::udf_call::ExprValue;

struct Group {
    key_cells: Vec<Cell>,
    accs: Vec<Accumulator>,
}

/// `index + 1` の長さで `index` にのみ値を持つ `scanned` を組み立てる
/// （[`Accumulator::observe`] が `scanned.get(index)` でしか参照しないため）。
fn build_scanned<'a>(
    index: usize,
    value: Option<crate::row_codec::ScalarRef<'a>>,
) -> Vec<Option<crate::row_codec::ScalarRef<'a>>> {
    let mut out = vec![None; index + 1];
    if let Some(slot) = out.get_mut(index) {
        *slot = value;
    }
    out
}

/// 値の中身を見ず非 NULL の有無だけを数える入力型（`Accumulator::observe` が
/// 任意の `Some` で代用できる。`sql::window` の該当分岐と同じ）。
fn is_presence_only(input: &AggregateInput) -> bool {
    matches!(
        input,
        AggregateInput::BooleanColumn(_)
            | AggregateInput::ArrayColumn(_)
            | AggregateInput::ByteaColumn(_)
            | AggregateInput::JsonColumn(_)
            | AggregateInput::EnumColumn(_)
            | AggregateInput::UuidColumn(_)
    )
}

fn new_group(agg: &AggPlan, key_cells: Vec<Cell>) -> Result<Group, SqlSurfaceError> {
    let mut accs = Vec::with_capacity(agg.items.len());
    for it in &agg.items {
        accs.push(Accumulator::new(it.item.func, &it.item.input)?);
    }
    Ok(Group { key_cells, accs })
}

/// 確定したグループ。`expr_values` は [`AggPlan::order_exprs`] と同じ並び。
struct Finished {
    key_cells: Vec<Cell>,
    item_cells: Vec<Cell>,
    expr_values: Vec<Option<OrderValue>>,
}

/// 式キーをグループキーの値で評価して各グループへ持たせる。保持分は確保前に予算へ計上する。
fn eval_order_exprs(
    agg: &AggPlan,
    finished: &mut [Finished],
    budget: &mut JoinBudget,
) -> Result<(), SqlSurfaceError> {
    if agg.order_exprs.is_empty() {
        return Ok(());
    }
    budget.charge(
        finished
            .len()
            .saturating_mul(agg.order_exprs.len())
            .saturating_mul(std::mem::size_of::<Option<OrderValue>>()),
    )?;
    let mut scratch: Vec<StackValue> = Vec::new();
    for f in finished {
        crate::interrupt::check()?;
        let mut row = Vec::with_capacity(agg.keys.len());
        for (k, (cell, kp)) in f.key_cells.iter().zip(agg.keys.iter()).enumerate() {
            // 式が読まないキーは写さない（型・値の制約で文を失敗させない）。
            if !agg.order_expr_inputs.contains(&k) {
                row.push(None);
                continue;
            }
            // CTE の行 `id`（型なし）は `BIGINT` として読む。
            let ty = match &kp.meta {
                ColumnMeta::Scalar { ty, .. } => ty,
                _ => &ColumnType::BigInt,
            };
            row.push(key_scalar(Some(cell), ty)?);
        }
        let mut values = Vec::with_capacity(agg.order_exprs.len());
        for e in &agg.order_exprs {
            let value = e.program.eval(0, &[], &row, &mut scratch)?;
            // 所有値化（文字列の複製）の前に可変長の実バイト数を計上する。
            budget.charge(match &value {
                ExprValue::Text(t) | ExprValue::Json(t) => t.len(),
                _ => 0,
            })?;
            values.push(expr_value_to_order_value(&value, e.kind, e.collation)?);
        }
        f.expr_values = values;
    }
    Ok(())
}

/// 集計形を実行して結果行を返す。`limit`／`offset` は検証済みの値。
pub(super) fn run_aggregate(
    agg: &AggPlan,
    sides: &[Vec<ResultRow>],
    tuples: &Tuples,
    order: &[u32],
    (limit, offset): (Option<usize>, usize),
    max_groups: usize,
    budget: &mut JoinBudget,
) -> Result<QueryResult, SqlSurfaceError> {
    let mut index: HashMap<Vec<u8>, usize> = HashMap::new();
    let mut groups: Vec<Group> = Vec::new();
    let mut scratch: Vec<StackValue> = Vec::new();
    let no_vector = RowVector {
        dim: 0,
        values: None,
    };
    let per_group_bytes = agg
        .items
        .len()
        .saturating_mul(std::mem::size_of::<Accumulator>())
        .saturating_add(
            agg.keys
                .len()
                .saturating_mul(std::mem::size_of::<Cell>() + 1),
        )
        .saturating_add(std::mem::size_of::<Group>());

    // `GROUP BY` なしの集計は、結合結果が 0 行でも 1 行を返す。
    if agg.keys.is_empty() {
        budget.charge(per_group_bytes)?;
        groups.push(new_group(agg, Vec::new())?);
        index.insert(Vec::new(), 0);
    }

    for &ti in order {
        // Issue #1952: 協調的中断の確認点（集約入力タプルごと。commit 前の読み取り経路）。
        crate::interrupt::check()?;
        let tuple = tuples
            .get(ti as usize)
            .ok_or_else(|| SqlSurfaceError::Internal {
                detail: "JOIN tuple index out of range".to_string(),
            })?;
        // グループキー（NULL は先頭 1 バイトのタグで区別し、NULL 同士を同一視する）。
        let mut key: Vec<u8> = Vec::new();
        let mut key_cells: Vec<Cell> = Vec::with_capacity(agg.keys.len());
        for k in &agg.keys {
            match row_at(sides, tuple, k.rel)? {
                None => {
                    key.push(0);
                    key_cells.push(Cell::Null);
                }
                Some(row) => {
                    let cell = row
                        .cells
                        .get(k.pos)
                        .ok_or_else(|| SqlSurfaceError::Internal {
                            detail: "JOIN group key position out of range".to_string(),
                        })?;
                    if matches!(cell, Cell::Null) {
                        key.push(0);
                        key_cells.push(Cell::Null);
                    } else {
                        key.push(1);
                        encode_key_component(cell, &k.key_class, &mut key)?;
                        key_cells.push(cell.clone());
                    }
                }
            }
        }
        let gi = match index.get(&key) {
            Some(&g) => g,
            None => {
                // 新しいグループの確保前に上限（件数・バイト予算）を判定する。
                if groups.len() >= max_groups {
                    return Err(SqlSurfaceError::payload_too_large(
                        "JOIN GROUP BY exceeds the group limit",
                    ));
                }
                let payload: usize = key_cells.iter().map(cell_payload_bytes).sum();
                budget.charge(
                    per_group_bytes
                        .saturating_add(key.len().saturating_mul(2))
                        .saturating_add(payload),
                )?;
                let g = groups.len();
                groups.push(new_group(agg, key_cells)?);
                index.insert(key, g);
                g
            }
        };
        let group = groups
            .get_mut(gi)
            .ok_or_else(|| SqlSurfaceError::Internal {
                detail: "JOIN group index out of range".to_string(),
            })?;
        for (i, it) in agg.items.iter().enumerate() {
            let acc = group
                .accs
                .get_mut(i)
                .ok_or_else(|| SqlSurfaceError::Internal {
                    detail: "JOIN accumulator index out of range".to_string(),
                })?;
            let rel = match it.rel {
                // `COUNT(*)` は結合行を常に数える。
                None => {
                    acc.observe(&it.item.input, 0, &no_vector, &[], &mut scratch)?;
                    continue;
                }
                Some(r) => r,
            };
            // NULL 補完された relation は NULL 入力（観測しない）。
            let row = match row_at(sides, tuple, rel)? {
                Some(r) => r,
                None => continue,
            };
            match (&it.item.input, &it.column) {
                (AggregateInput::AllVisible | AggregateInput::IdU64, _) => {
                    acc.observe(&it.item.input, row.id, &no_vector, &[], &mut scratch)?;
                }
                (input, Some((schema_idx, pos, ty))) => {
                    let cell = row
                        .cells
                        .get(*pos)
                        .ok_or_else(|| SqlSurfaceError::Internal {
                            detail: "JOIN aggregate column position out of range".to_string(),
                        })?;
                    let normalized;
                    let value = if is_presence_only(input) {
                        if matches!(cell, Cell::Null) {
                            None
                        } else {
                            Some(crate::row_codec::ScalarRef::Bool(true))
                        }
                    } else {
                        // ランキング窓・`COUNT` の列は `BIGINT` でもセルが符号なし整数。
                        normalized = crate::sql::view_buffered::normalize_cell(cell, ty)?;
                        cell_scalar(normalized.as_ref(), ty)?
                    };
                    let scanned = build_scanned(*schema_idx, value);
                    acc.observe(input, row.id, &no_vector, &scanned, &mut scratch)?;
                }
                _ => {
                    return Err(SqlSurfaceError::Internal {
                        detail: "JOIN aggregate input has no bound column".to_string(),
                    })
                }
            }
        }
    }

    // 確定: 各グループの集計値を確定し、HAVING で絞る。
    let mut finished: Vec<Finished> = Vec::with_capacity(groups.len());
    for g in groups {
        // Issue #1952: 協調的中断の確認点（グループ確定・HAVING 評価のグループごと）。
        crate::interrupt::check()?;
        let mut item_cells = Vec::with_capacity(g.accs.len());
        for acc in g.accs {
            item_cells.push(acc.finish()?);
        }
        let mut keep = true;
        for (idx, op, literal) in &agg.having {
            match item_cells.get(*idx) {
                Some(c) => {
                    if !crate::sql::group_by::having_matches(c, *op, *literal) {
                        keep = false;
                        break;
                    }
                }
                None => {
                    return Err(SqlSurfaceError::Internal {
                        detail: "JOIN HAVING item index out of range".to_string(),
                    })
                }
            }
        }
        if keep {
            finished.push(Finished {
                key_cells: g.key_cells,
                item_cells,
                expr_values: Vec::new(),
            });
        }
    }
    // 式キーは `HAVING` を通ったグループだけを、並べ替えの前に 1 回ずつ評価する（`LIMIT` に
    // よらず評価エラーを返す）。
    eval_order_exprs(agg, &mut finished, budget)?;

    // 決定的な既定順序（キー昇順・NULL 末尾）→ 明示 ORDER BY（安定ソート）。
    // ソート前に全グループのキー値を比較値へ変換して検証する。宣言にないラベルの
    // ENUM 値・型クラスとセルの不整合は `Internal`（fail-closed）で伝播させ、
    // 比較器の中で NULL／Equal へ握りつぶして誤った順序を返さない。
    for f in &finished {
        // Issue #1952: 協調的中断の確認点（ソートキー検証のグループごと）。
        crate::interrupt::check()?;
        if f.key_cells.len() != agg.keys.len() {
            return Err(SqlSurfaceError::Internal {
                detail: "JOIN aggregate key cell count mismatch".to_string(),
            });
        }
        for (cell, kp) in f.key_cells.iter().zip(agg.keys.iter()) {
            cmp_val(cell, &kp.cmp_class)?;
        }
        for o in &agg.order {
            let in_range = match o.target {
                AggOrderTarget::Key(k) => k < f.key_cells.len(),
                AggOrderTarget::Item(i) => i < f.item_cells.len(),
                AggOrderTarget::Expr(i) => i < f.expr_values.len(),
            };
            if !in_range {
                return Err(SqlSurfaceError::Internal {
                    detail: "JOIN ORDER BY key index out of range".to_string(),
                });
            }
        }
    }
    // 検証済みのため、比較器内の `get`／`cmp_val` の失敗は起こらない（起きても
    // Equal で順序を変えないだけで値は返さない）。
    let key_cmp = |a: &Finished, b: &Finished, k: usize, descending: bool, nulls: NullPlacement| {
        let (Some(ca), Some(cb), Some(kp)) =
            (a.key_cells.get(k), b.key_cells.get(k), agg.keys.get(k))
        else {
            return None;
        };
        match (cmp_val(ca, &kp.cmp_class), cmp_val(cb, &kp.cmp_class)) {
            (Ok(va), Ok(vb)) => Some(compare_order(va.as_ref(), vb.as_ref(), descending, nulls)),
            _ => None,
        }
    };
    // 整列と `DISTINCT ON` の同値判定が共有する 1 キー分の比較（`None` は比較不能）。
    let order_cmp = |a: &Finished, b: &Finished, o: &AggOrder| match o.target {
        AggOrderTarget::Key(k) => key_cmp(a, b, k, o.descending, o.nulls),
        AggOrderTarget::Item(i) => match (a.item_cells.get(i), b.item_cells.get(i)) {
            // `DISTINCT ON` は同値の判定と整列を同じ比較器にする（`-0.0` と `0.0` 等）。
            (Some(x), Some(y)) if agg.distinct_prefix.is_some() => Some(
                crate::sql::group_by::cmp_distinct_on_cells(x, y, o.descending, o.nulls),
            ),
            (Some(x), Some(y)) => Some(crate::sql::group_by::cmp_cells_pg_nulls(
                x,
                y,
                o.descending,
                o.nulls,
            )),
            _ => None,
        },
        AggOrderTarget::Expr(i) => match (a.expr_values.get(i), b.expr_values.get(i)) {
            (Some(x), Some(y)) => Some(compare_order_key(
                x.as_ref(),
                y.as_ref(),
                o.descending,
                o.nulls,
            )),
            _ => None,
        },
    };
    finished.sort_by(|a, b| {
        for k in 0..agg.keys.len() {
            let ord = key_cmp(a, b, k, false, NullPlacement::Last).unwrap_or(Ordering::Equal);
            if ord != Ordering::Equal {
                return ord;
            }
        }
        Ordering::Equal
    });
    if !agg.order.is_empty() {
        finished.sort_by(|a, b| {
            for o in &agg.order {
                let ord = order_cmp(a, b, o).unwrap_or(Ordering::Equal);
                if ord != Ordering::Equal {
                    return ord;
                }
            }
            Ordering::Equal
        });
    }
    // Issue #1952: ソート本体の比較関数内では中断しない（panic 回避）。直後に 1 回確認する。
    crate::interrupt::check()?;

    // `DISTINCT ON`: 整列済みの列から、ON キーが等しい区間の先頭グループだけを残す（`OFFSET`／
    // `LIMIT` より前）。
    if let Some(prefix) = agg.distinct_prefix {
        let on = agg
            .order
            .get(..prefix)
            .ok_or_else(|| SqlSurfaceError::Internal {
                detail: "JOIN DISTINCT ON prefix out of range".to_string(),
            })?;
        finished.dedup_by(|later, kept| {
            on.iter()
                .all(|o| order_cmp(kept, later, o) == Some(Ordering::Equal))
        });
    }

    let start = offset.min(finished.len());
    let end = match limit {
        Some(l) => start.saturating_add(l).min(finished.len()),
        None => finished.len(),
    };
    let per_row_struct = agg
        .out
        .len()
        .saturating_mul(std::mem::size_of::<Cell>())
        .saturating_add(std::mem::size_of::<ResultRow>());
    let mut rows = Vec::with_capacity(end.saturating_sub(start));
    let window = finished
        .get(start..end)
        .ok_or_else(|| SqlSurfaceError::Internal {
            detail: "JOIN aggregate output window out of range".to_string(),
        })?;
    for f in window {
        // Issue #1952: 協調的中断の確認点（出力行の射影ごと）。
        crate::interrupt::check()?;
        let mut cells = Vec::with_capacity(agg.out.len());
        for o in &agg.out {
            let cell = match o {
                AggOut::Key(k) => f.key_cells.get(*k),
                AggOut::Item(i) => f.item_cells.get(*i),
            }
            .ok_or_else(|| SqlSurfaceError::Internal {
                detail: "JOIN aggregate output index out of range".to_string(),
            })?;
            cells.push(cell);
        }
        let payload: usize = cells.iter().map(|c| cell_payload_bytes(c)).sum();
        budget.charge(per_row_struct.saturating_add(payload))?;
        rows.push(ResultRow {
            id: 0,
            score: 0.0,
            cells: cells.into_iter().cloned().collect(),
        });
    }
    Ok(QueryResult {
        columns: agg.metas.clone(),
        rows,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sql::join::plan::KeyPlan;
    use crate::sql::join::values::{CmpClass, JoinKeyClass};

    /// 宣言にないラベルの ENUM キー値は、ソート前の検証で `Internal` になり、
    /// NULL 扱いで誤った順序の結果を返さない（fail-closed）。
    #[test]
    fn enum_key_outside_declared_labels_fails_closed_instead_of_sorting() {
        let labels = vec!["a".to_string(), "b".to_string()];
        let agg = AggPlan {
            keys: vec![KeyPlan {
                rel: 0,
                pos: 0,
                key_class: JoinKeyClass::Enum("mood".to_string()),
                cmp_class: CmpClass::Enum {
                    name: "mood".to_string(),
                    labels,
                },
                meta: ColumnMeta::Id,
            }],
            items: Vec::new(),
            out: vec![AggOut::Key(0)],
            metas: vec![ColumnMeta::Id],
            having: Vec::new(),
            order: Vec::new(),
            distinct_prefix: None,
            order_exprs: Vec::new(),
            order_expr_inputs: Vec::new(),
        };
        let row = |id: u64, v: &str| ResultRow {
            id,
            score: 0.0,
            cells: vec![Cell::Text(v.to_string())],
        };
        let sides = vec![vec![row(1, "a"), row(2, "zzz")]];
        let tuples = Tuples::single_relation_for_test(2);
        let mut budget = JoinBudget::new(1 << 20);
        let err = run_aggregate(&agg, &sides, &tuples, &[0, 1], (None, 0), 100, &mut budget)
            .expect_err("undeclared ENUM label must not produce a result");
        assert_eq!(err.wire_code(), "XX000");
    }
}
