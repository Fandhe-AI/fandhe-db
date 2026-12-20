//! JOIN の WHERE 残余（結合後の行単位評価）と並べ替え（Issue #1190、SQL-28・
//! RLS-10、TASK-212）。
//!
//! 責務境界: `sql::join::plan` が「単一 relation の走査へプッシュダウンできない」と
//! 判定した WHERE 部分木（列同士の比較・relation を跨ぐ `OR`）を、`sql::join::exec`
//! が返した結合タプルに対して評価する。単一 relation で完結する部分木は束縛済みの
//! 述語（単一テーブル経路と同じ `BoundOrGroup`）を、結合行のセルから組み立てた
//! `scanned`（[`super::values::cell_scalar`]・[`super::dml::source_scalar`]）に当てて評価する——リテラルの型解析・
//! 評価規則の第 2 実装を作らない。
//!
//! 3 値論理の扱い: 受理する木は `AND`／`OR` のみ（`NOT` を受理しない）で単調なため、
//! NULL 補完された relation を参照する葉を偽（不定）として 2 値で評価しても、
//! 「真の行だけを残す」結果は 3 値論理と一致する。

use crate::sql::allowlist::SqlSurfaceError;
use crate::sql::exec::ResultRow;
use crate::sql::expr_program::StackValue;

use super::plan::{ColCompare, PlainOrder, ResNode, SingleFilter};
use super::values::{cmp_val, compare_order, compare_vals, op_holds};
use super::JoinBudget;

/// 結合タプルの `rel` 番目の relation の行（NULL 補完なら `None`）。
pub(super) fn row_at<'a>(
    sides: &'a [Vec<ResultRow>],
    tuple: &[Option<u32>],
    rel: usize,
) -> Result<Option<&'a ResultRow>, SqlSurfaceError> {
    match tuple.get(rel).copied().flatten() {
        None => Ok(None),
        Some(i) => sides
            .get(rel)
            .and_then(|rows| rows.get(i as usize))
            .map(Some)
            .ok_or_else(|| SqlSurfaceError::Internal {
                detail: "JOIN row index out of range".to_string(),
            }),
    }
}

/// 結合タプルの `(rel, pos)` のセルを返す。`fallbacks` が空でなければ（FULL JOIN USING の
/// 統合列 `COALESCE(左, 右)`）、先頭ソースが NULL 補完または NULL セルのとき、代替ソースを
/// 順に見て最初の非 NULL セルを採る。全て NULL なら先頭ソースの結果（`None` または NULL セル）を
/// そのまま返す。行を複製せず借用で返すため、呼び出し元は複製前にバイト見積もりを計上できる。
pub(super) fn cell_with_fallbacks<'a>(
    sides: &'a [Vec<ResultRow>],
    tuple: &[Option<u32>],
    rel: usize,
    pos: usize,
    fallbacks: &[(usize, usize)],
) -> Result<Option<&'a crate::sql::exec::Cell>, SqlSurfaceError> {
    let first = cell_at(sides, tuple, rel, pos)?;
    if fallbacks.is_empty() || first.is_some_and(|c| !matches!(c, crate::sql::exec::Cell::Null)) {
        return Ok(first);
    }
    for &(r, p) in fallbacks {
        if let Some(c) = cell_at(sides, tuple, r, p)? {
            if !matches!(c, crate::sql::exec::Cell::Null) {
                return Ok(Some(c));
            }
        }
    }
    Ok(first)
}

fn cell_at<'a>(
    sides: &'a [Vec<ResultRow>],
    tuple: &[Option<u32>],
    rel: usize,
    pos: usize,
) -> Result<Option<&'a crate::sql::exec::Cell>, SqlSurfaceError> {
    match row_at(sides, tuple, rel)? {
        None => Ok(None),
        Some(row) => row
            .cells
            .get(pos)
            .map(Some)
            .ok_or_else(|| SqlSurfaceError::Internal {
                detail: "JOIN column position out of range".to_string(),
            }),
    }
}

fn eval_single(
    f: &SingleFilter,
    sides: &[Vec<ResultRow>],
    tuple: &[Option<u32>],
    scratch: &mut Vec<StackValue>,
) -> Result<bool, SqlSurfaceError> {
    let Some(row) = row_at(sides, tuple, f.rel)? else {
        // NULL 補完された relation を参照する部分木は偽（不定）。ただし非 strict な葉（`IS NULL`）を
        // 含む部分木は全列 NULL の行として評価する（行 `id` の参照は束縛時に拒否済み）。
        if !f.eval_padded {
            return Ok(false);
        }
        let scanned: Vec<Option<crate::row_codec::ScalarRef<'_>>> = vec![None; f.schema_len];
        return f.group.matches(&scanned, 0, &[], 0, scratch);
    };
    let mut scanned: Vec<Option<crate::row_codec::ScalarRef<'_>>> = vec![None; f.schema_len];
    for (schema_idx, pos, ty) in &f.cols {
        let cell = row
            .cells
            .get(*pos)
            .ok_or_else(|| SqlSurfaceError::Internal {
                detail: "JOIN residual column position out of range".to_string(),
            })?;
        // CTE が公開した行 `id`（`Cell::Integer(u64)`）は numeric の列として評価する（`i64` を経由せず、
        // `i64::MAX` 超でも損失しない）。
        let scalar = match (cell, ty) {
            (crate::sql::exec::Cell::Integer(u), crate::catalog::ColumnType::Numeric { .. }) => {
                Some(crate::row_codec::ScalarRef::Numeric(
                    crate::numeric::Decimal::from_parts(i128::from(*u), 0).map_err(|_| {
                        SqlSurfaceError::numeric_out_of_range("integer value out of range")
                    })?,
                ))
            }
            // TIME・TIMESTAMPTZ・INTERVAL・JSONB は `source_scalar` で写す（束縛段階で受理済みの型）。
            _ => super::dml::source_scalar(cell, ty, None)?,
        };
        if let Some(slot) = scanned.get_mut(*schema_idx) {
            *slot = scalar;
        }
    }
    f.group.matches(&scanned, row.id, &[], 0, scratch)
}

fn eval_compare(
    c: &ColCompare,
    sides: &[Vec<ResultRow>],
    tuple: &[Option<u32>],
) -> Result<bool, SqlSurfaceError> {
    let (l, r) = match (
        row_at(sides, tuple, c.lhs.0)?,
        row_at(sides, tuple, c.rhs.0)?,
    ) {
        (Some(l), Some(r)) => (l, r),
        _ => return Ok(false),
    };
    let lc = l
        .cells
        .get(c.lhs.1)
        .ok_or_else(|| SqlSurfaceError::Internal {
            detail: "JOIN comparison column position out of range".to_string(),
        })?;
    let rc = r
        .cells
        .get(c.rhs.1)
        .ok_or_else(|| SqlSurfaceError::Internal {
            detail: "JOIN comparison column position out of range".to_string(),
        })?;
    match (cmp_val(lc, &c.class)?, cmp_val(rc, &c.class)?) {
        (Some(a), Some(b)) => Ok(op_holds(c.op, compare_vals(&a, &b))),
        _ => Ok(false),
    }
}

fn eval(
    node: &ResNode,
    sides: &[Vec<ResultRow>],
    tuple: &[Option<u32>],
    scratch: &mut Vec<StackValue>,
) -> Result<bool, SqlSurfaceError> {
    match node {
        ResNode::And(ch) => {
            for c in ch {
                if !eval(c, sides, tuple, scratch)? {
                    return Ok(false);
                }
            }
            Ok(true)
        }
        ResNode::Or(ch) => {
            for c in ch {
                if eval(c, sides, tuple, scratch)? {
                    return Ok(true);
                }
            }
            Ok(false)
        }
        ResNode::Single(f) => eval_single(f, sides, tuple, scratch),
        ResNode::Compare(c) => eval_compare(c, sides, tuple),
    }
}

/// 残余 conjunct 列（`AND` 結合）がタプルに対してすべて真か（空なら真）。WHERE 残余
/// （[`filter_tuples`]）と ON 残余（`exec::join_step` の一致条件。Issue #1830）が共有する
/// 唯一の評価入口で、評価規則の第 2 実装を作らない。
pub(super) fn eval_all(
    nodes: &[ResNode],
    sides: &[Vec<ResultRow>],
    tuple: &[Option<u32>],
    scratch: &mut Vec<StackValue>,
) -> Result<bool, SqlSurfaceError> {
    for node in nodes {
        if !eval(node, sides, tuple, scratch)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// 残余 conjunct（`AND` 結合）をすべて満たすタプルだけを、順序を保って残す。
pub(super) fn filter_tuples(
    order: Vec<u32>,
    tuples: &super::exec::Tuples,
    residual: &[ResNode],
    sides: &[Vec<ResultRow>],
    budget: &mut JoinBudget,
) -> Result<Vec<u32>, SqlSurfaceError> {
    if residual.is_empty() {
        return Ok(order);
    }
    budget.charge(order.len().saturating_mul(std::mem::size_of::<u32>()))?;
    let mut scratch: Vec<StackValue> = Vec::new();
    let mut kept: Vec<u32> = Vec::with_capacity(order.len());
    for &ti in &order {
        // Issue #1952: 協調的中断の確認点（残余 WHERE のタプルごと。commit 前の読み取り経路）。
        crate::interrupt::check()?;
        let tuple = tuples
            .get(ti as usize)
            .ok_or_else(|| SqlSurfaceError::Internal {
                detail: "JOIN tuple index out of range".to_string(),
            })?;
        if eval_all(residual, sides, tuple, &mut scratch)? {
            kept.push(ti);
        }
    }
    Ok(kept)
}

/// 非集計形のスカラー `ORDER BY`（安定ソート。同値のときは結合直後の決定的順序を
/// 保つ。NULL 位置は PostgreSQL 既定〔ASC 末尾・DESC 先頭〕）。キー値は比較前に
/// 一度だけ取り出す（型クラスの不整合を `Internal` として伝播させるため）。
pub(super) fn sort_by_keys(
    order: Vec<u32>,
    tuples: &super::exec::Tuples,
    keys: &[PlainOrder],
    sides: &[Vec<ResultRow>],
    budget: &mut JoinBudget,
) -> Result<Vec<u32>, SqlSurfaceError> {
    if keys.is_empty() || order.len() < 2 {
        return Ok(order);
    }
    let nkeys = keys.len();
    budget.charge(
        order
            .len()
            .saturating_mul(nkeys)
            .saturating_mul(std::mem::size_of::<Option<super::values::CmpVal<'_>>>())
            .saturating_add(order.len().saturating_mul(std::mem::size_of::<usize>() * 2)),
    )?;
    let mut flat: Vec<Option<super::values::CmpVal<'_>>> =
        Vec::with_capacity(order.len().saturating_mul(nkeys));
    for &ti in &order {
        // Issue #1952: 協調的中断の確認点（ソートキー抽出のタプルごと。commit 前の読み取り経路）。
        crate::interrupt::check()?;
        let tuple = tuples
            .get(ti as usize)
            .ok_or_else(|| SqlSurfaceError::Internal {
                detail: "JOIN tuple index out of range".to_string(),
            })?;
        for k in keys {
            let v = match cell_with_fallbacks(sides, tuple, k.rel, k.pos, &k.fallbacks)? {
                None => None,
                Some(cell) => cmp_val(cell, &k.class)?,
            };
            flat.push(v);
        }
    }
    let mut perm: Vec<usize> = (0..order.len()).collect();
    perm.sort_by(|&a, &b| {
        for (j, k) in keys.iter().enumerate() {
            let x = flat.get(a * nkeys + j).and_then(|v| v.as_ref());
            let y = flat.get(b * nkeys + j).and_then(|v| v.as_ref());
            let ord = compare_order(x, y, k.descending, k.nulls);
            if ord != std::cmp::Ordering::Equal {
                return ord;
            }
        }
        std::cmp::Ordering::Equal
    });
    // Issue #1952: 比較関数内では中断せず（全順序が崩れると標準ソートが panic しうる）、直後に 1 回確認する。
    crate::interrupt::check()?;
    // `perm` は `0..order.len()` の並べ替えなので範囲外は起きない。行を黙って
    // 落とさず、万一の不整合は `Internal` にする。
    perm.into_iter()
        .map(|p| {
            order
                .get(p)
                .copied()
                .ok_or_else(|| SqlSurfaceError::Internal {
                    detail: "JOIN sort permutation out of range".to_string(),
                })
        })
        .collect()
}

/// `DISTINCT ON`（Issue #3558）の重複排除。`order` は [`sort_by_keys`] で整列済みのタプル列で、
/// `keys` は ON 集合（実効キー列の先頭 `k` 個）。先頭 `k` キーがすべて等しい連続区間（グループ）の
/// 先頭タプルだけを残す。等値は並べ替えと同じ比較器（NULL 同士・NaN 同士・`-0.0` と `0.0` は同一）。
/// 区間の先頭は安定ソートにより結合直後の決定的順序で最初のタプル。保持は `order` 以下の 1 本の列で、
/// 確保前に予算へ計上する。
pub(super) fn dedup_sorted_prefix(
    order: Vec<u32>,
    tuples: &super::exec::Tuples,
    keys: &[PlainOrder],
    sides: &[Vec<ResultRow>],
    budget: &mut JoinBudget,
) -> Result<Vec<u32>, SqlSurfaceError> {
    if keys.is_empty() || order.is_empty() {
        return Ok(order);
    }
    budget.charge(
        order
            .len()
            .saturating_mul(std::mem::size_of::<u32>())
            .saturating_add(
                keys.len()
                    .saturating_mul(2)
                    .saturating_mul(std::mem::size_of::<Option<super::values::CmpVal<'_>>>()),
            ),
    )?;
    let mut kept: Vec<u32> = Vec::with_capacity(order.len());
    let mut prev: Vec<Option<super::values::CmpVal<'_>>> = Vec::with_capacity(keys.len());
    let mut cur: Vec<Option<super::values::CmpVal<'_>>> = Vec::with_capacity(keys.len());
    for &ti in &order {
        // Issue #1952: 協調的中断の確認点（重複排除のタプルごと。commit 前の読み取り経路）。
        crate::interrupt::check()?;
        let tuple = tuples
            .get(ti as usize)
            .ok_or_else(|| SqlSurfaceError::Internal {
                detail: "JOIN tuple index out of range".to_string(),
            })?;
        cur.clear();
        for k in keys {
            cur.push(
                match cell_with_fallbacks(sides, tuple, k.rel, k.pos, &k.fallbacks)? {
                    None => None,
                    Some(cell) => cmp_val(cell, &k.class)?,
                },
            );
        }
        let same_group = !kept.is_empty()
            && keys.iter().enumerate().all(|(j, k)| {
                compare_order(
                    prev.get(j).and_then(|v| v.as_ref()),
                    cur.get(j).and_then(|v| v.as_ref()),
                    k.descending,
                    k.nulls,
                ) == std::cmp::Ordering::Equal
            });
        if !same_group {
            kept.push(ti);
            std::mem::swap(&mut prev, &mut cur);
        }
    }
    Ok(kept)
}

#[cfg(test)]
mod dedup_tests {
    use super::*;
    use crate::sql::exec::Cell;
    use crate::sql::join::exec::Tuples;
    use crate::sql::join::values::CmpClass;
    use crate::sql::order_value::NullPlacement;

    fn key(class: CmpClass) -> PlainOrder {
        PlainOrder {
            rel: 0,
            pos: 0,
            fallbacks: Vec::new(),
            class,
            descending: false,
            nulls: NullPlacement::pg_default(false),
        }
    }

    fn side(cells: Vec<Cell>) -> Vec<ResultRow> {
        cells
            .into_iter()
            .enumerate()
            .map(|(i, c)| ResultRow {
                id: i as u64,
                score: 0.0,
                cells: vec![c],
            })
            .collect()
    }

    fn dedup(class: CmpClass, cells: Vec<Cell>) -> Vec<u32> {
        let n = cells.len();
        let sides = vec![side(cells)];
        let tuples = Tuples::from_flat(1, (0..n as u32).map(Some).collect()).expect("tuples");
        let order: Vec<u32> = (0..n as u32).collect();
        let mut budget = JoinBudget::new(1 << 20);
        dedup_sorted_prefix(order, &tuples, &[key(class)], &sides, &mut budget).expect("dedup")
    }

    /// NULL 同士・NaN 同士・`-0.0` と `0.0` は同一グループ（並べ替えと同じ比較器）。
    #[test]
    fn nulls_nans_and_signed_zeros_form_one_group_each() {
        assert_eq!(
            dedup(CmpClass::Integer, vec![Cell::Null, Cell::Null]),
            vec![0]
        );
        assert_eq!(
            dedup(
                CmpClass::Float,
                vec![Cell::Float(f64::NAN), Cell::Float(-f64::NAN)]
            ),
            vec![0]
        );
        assert_eq!(
            dedup(CmpClass::Float, vec![Cell::Float(0.0), Cell::Float(-0.0)]),
            vec![0]
        );
        assert_eq!(
            dedup(
                CmpClass::Float,
                vec![
                    Cell::Float(1.0),
                    Cell::Float(2.0),
                    Cell::Float(2.0),
                    Cell::Null
                ]
            ),
            vec![0, 1, 3]
        );
    }

    /// 予算超過は確保前に `54000`（部分結果を返さない）。
    #[test]
    fn budget_exhaustion_is_54000() {
        let sides = vec![side(vec![Cell::Integer(1), Cell::Integer(2)])];
        let tuples = Tuples::from_flat(1, vec![Some(0), Some(1)]).expect("tuples");
        let mut budget = JoinBudget::new(1);
        let err = dedup_sorted_prefix(
            vec![0, 1],
            &tuples,
            &[key(CmpClass::Integer)],
            &sides,
            &mut budget,
        )
        .expect_err("over budget");
        assert_eq!(err.wire_code(), "54000");
    }
}
