//! 評価後射影形ビュー（本文に `LIMIT`・`ORDER BY`・集計・JOIN を含む `CREATE VIEW`。
//! TABLE-18）の外側処理。
//!
//! `core.rs` の `Statement::BufferedView` アームが、ビュー本文（`Scan`／`Aggregate`／`Join`／
//! `SetOperation`）を**参照したセッション自身**の `PolicyContext` で既存経路により評価して
//! [`QueryResult`] を得た後、本モジュールが外側クエリの後処理を**評価済みセル**に対して行う
//! （第 2 の実行器は作らない）。外側の形は 2 つ（[`BufferedOuter`]）。
//!
//! - 行形: `WHERE` の絞り込み・ウィンドウ関数（`sql::window::CellWindowEvaluator`）・`ORDER BY`・
//!   列射影・`LIMIT`／`OFFSET`。ウィンドウ関数へは外側 `WHERE` を通った行だけを母集合として流す。
//! - 集計形: `COUNT`／`SUM`／`AVG`／`MIN`／`MAX`・`GROUP BY`・`HAVING`・`SELECT DISTINCT`
//!   （`sql::group_by::GroupedRowAccumulator` へ評価済み行を 1 行ずつ流す）。
//!
//! Describe は [`plan_outer`] だけを呼び本文は実行しない。Execute も同じ [`plan_outer`] を通るため、
//! 束縛エラーが両経路で一致する。外側の式・述語・集計は、本文の結果列から合成したスキーマ
//! （列の位置は結果列と一致）に既存の束縛器（`bind_scan`・`bind_aggregate`）で束縛する。
//!
//! RLS-10 (b) の不変条件: 本モジュールは行の可視性判定に関与しない（`PolicyContext` を受け取らない）。
//! 可視行の確定は本文の実行経路が参照セッションの `ctx` で行うため、作成者の可視性は引き継がれず、
//! 外側の母集合は RLS 適用後の本文結果だけで他テナント行はグループ・件数に現れない。外側が解決できる
//! のは本文の**結果列**だけで、公開されていない物理キー（`id` 等）では絞り込み・並べ替え・グループ化・
//! 集計できない（filter oracle の防止。[`check_outer_scope`]）。
//!
//! 順序: `ORDER BY` が無ければ本文の順序をそのまま保つ。外側 `ORDER BY` は安定ソート（`sort_by`）で、
//! 同値のとき本文の順序を保つ（sort-determinism 規約。`sort_unstable*` は使わない）。

use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::HashSet;

use crate::catalog::{ColumnDef, ColumnType, TableSchema};
use crate::row_codec::ScalarRef;

use super::allowlist::{
    BufferedOuter, BufferedRows, Projection, ScalarOrderKey, ScanOrderKey, SelectItem,
    SqlSurfaceError, ValidatedAggregate, ValidatedBufferedView, ValidatedScan,
};
use super::array_expand::SrfExpand;
use super::cell_sort::{reorder, sort_rows, OrderClass, OrderKeyPlan};
use super::exec::{Cell, ColumnMeta, QueryResult, ResultRow};
use super::expr_program::LiveByteLimit;
use super::expr_program::StackValue;
use super::join::values::{cell_scalar, cmp_class, CmpClass};
use super::order_value::{
    compare_order_key, expr_value_into_order_value, extract_order_value_ref,
    scalar_key_ref_to_owned, NullPlacement, OrderValue, ScalarKeyRef,
};
use super::parser::{
    BoundAggregate, BoundOrderKey, BoundOrderTarget, BoundScan, BoundWindowItem, OrderKind,
};
use super::udf_call::{ExprValue, UdfRegistry};
use super::window::{window_result_type, CellWindowEvaluator};

/// 列メタデータの名前（疑似列 `id` は `"id"`）。
pub(crate) fn column_name(meta: &ColumnMeta) -> &str {
    match meta {
        ColumnMeta::Id => "id",
        ColumnMeta::Scalar { name, .. }
        | ColumnMeta::Computed { name, .. }
        | ColumnMeta::AliasedId { name }
        | ColumnMeta::Record { name, .. } => name,
    }
}

/// 外側の射影を本文の結果列に対して解決し、選択する列インデックスと結果列
/// メタデータを返す。`*` は本文の全列（重複名があってもそのまま通す）。列名指定は
/// 本文の結果列名で解決し、存在しない名前は `22000`、本文に同名列が複数あり
/// 一意に決まらない名前は `42702`（fail-closed。どちらか一方を黙って選ばない）。
pub(crate) fn resolve_projection(
    body_columns: &[ColumnMeta],
    projection: &Projection,
) -> Result<(Vec<usize>, Vec<ColumnMeta>), SqlSurfaceError> {
    match projection {
        Projection::All => Ok(((0..body_columns.len()).collect(), body_columns.to_vec())),
        Projection::Columns(names) => {
            let mut indices = Vec::with_capacity(names.len());
            let mut metas = Vec::with_capacity(names.len());
            for name in names {
                let mut found: Option<usize> = None;
                for (i, meta) in body_columns.iter().enumerate() {
                    if column_name(meta) == name {
                        if found.is_some() {
                            return Err(SqlSurfaceError::ambiguous_column(name.clone()));
                        }
                        found = Some(i);
                    }
                }
                let idx = found.ok_or_else(|| SqlSurfaceError::undefined_column(name))?;
                let meta = body_columns.get(idx).cloned().ok_or_else(internal_error)?;
                indices.push(idx);
                metas.push(meta);
            }
            Ok((indices, metas))
        }
        // 構造検証段（`validate_select_statement`）が式項目を拒否済みのため
        // 到達しない（fail-closed）。
        Projection::Items(_) => Err(SqlSurfaceError::unsupported(
            "expression projection items are not supported on this view",
        )),
    }
}

fn internal_error() -> SqlSurfaceError {
    SqlSurfaceError::Internal {
        detail: "internal error".to_string(),
    }
}

/// 本文の結果列から合成したスキーマに束縛した外側の述語・式キー。`types` は結果列ごとの
/// 評価用の型（合成スキーマに載せられない列は `None`＝参照不能）。合成スキーマの列位置は
/// 本文の結果列位置と一致させる。
struct ScanPlan {
    schema: TableSchema,
    bound: BoundScan,
    types: Vec<Option<ColumnType>>,
    /// 外側が参照する結果列か（`types` と同じ位置。大文字小文字無視の名前一致で
    /// 判定し、取りこぼしより過剰側へ倒す）。未参照列は評価に使われないため
    /// 値域変換（`22003`）の対象にしない。
    referenced: Vec<bool>,
    /// 外側 `WHERE` があるか（無ければ行ごとの述語評価を省く）。
    has_where: bool,
}

/// 外側の並べ替え指定。
enum RowOrder {
    /// 並べ替えなし（本文の順序を保つ）。
    None,
    /// 列キーのみ（比較クラスは本文の結果列の型から決める。Issue #1360）。
    Columns(Vec<OrderKeyPlan>),
    /// 式キーを含む（`ScanPlan::bound` の `order_by`／`order_exprs` が正本。Issue #1411）。
    Keys,
}

/// 行形の外側の出力列 1 つの出所（Issue #1411。ウィンドウ項目は SELECT リスト内の位置へ
/// 差し込む）。
#[derive(Clone, Copy)]
enum OutCol {
    /// 本文の結果列（セルの添字）。
    Plain(usize),
    /// ウィンドウ項目（`ScanPlan::bound.windows()` の添字）。
    Window(usize),
    /// 式項目（`RowsPlan::exprs` の添字）。
    Expr(usize),
}

/// 行形の外側の式項目 1 つ（本文の結果列に束縛済み。評価は行ごと）。
struct ExprOut {
    program: super::expr_program::ExprProgram,
    result_ty: Option<ColumnType>,
}

/// 行形の外側の計画。
struct RowsPlan {
    out: Vec<OutCol>,
    exprs: Vec<ExprOut>,
    scan: ScanPlan,
    order: RowOrder,
    limit: usize,
    offset: usize,
    /// `DISTINCT ON` のグループ前置長（`order` は `Keys`）。
    distinct_on: Option<usize>,
}

/// 集計形の外側の計画。
struct AggregatePlan {
    schema: TableSchema,
    bound: BoundAggregate,
    types: Vec<Option<ColumnType>>,
    referenced: Vec<bool>,
}

enum OuterKind {
    Rows(Box<RowsPlan>),
    Aggregate(Box<AggregatePlan>),
}

/// 外側の後処理の計画（[`plan_outer`] が Execute・Describe で共有する）。
pub(crate) struct OuterPlan {
    columns: Vec<ColumnMeta>,
    kind: OuterKind,
}

impl OuterPlan {
    /// 外側の後処理後の結果列メタデータ（Describe の応答になる）。
    pub(crate) fn columns(&self) -> &[ColumnMeta] {
        &self.columns
    }

    /// 外側の層の形（件数・有無のみ）。`EXPLAIN`（Issue #2976）が具体化 CTE の `cte` 節の上に積む
    /// 段を決める。`view` は [`plan_outer`] に渡したものと同じ文で、値（`LIMIT` の値・述語の中身）は
    /// 返さない。ウィンドウ項目を持つ外側は描画する段を持たないので固定文の `42601` で拒否する。
    pub(crate) fn explain_layer_shape(
        &self,
        view: &ValidatedBufferedView,
    ) -> Result<super::cte_explain::OuterLayerShape, SqlSurfaceError> {
        match (&view.outer, &self.kind) {
            (BufferedOuter::Rows(rows), _) => rows_layer_shape(rows),
            (BufferedOuter::Aggregate(agg), OuterKind::Aggregate(plan)) => {
                // 外側集計の `FILTER`・`HAVING` 集計の `FILTER` が部分クエリを含む形は、描画する段を
                // 持たないので素の集約段へ畳まず固定文の `42601` で拒否する（fail-closed）。
                if super::subquery::aggregate_has_filter_subquery(agg) {
                    return Err(SqlSurfaceError::unsupported(
                        "EXPLAIN is not supported for a subquery in an aggregate FILTER over a materialized CTE",
                    ));
                }
                if agg
                    .where_predicates
                    .iter()
                    .any(super::subquery::predicate_contains_subquery)
                {
                    return Err(SqlSurfaceError::unsupported(
                        "EXPLAIN is not supported for a subquery in the outer WHERE over a materialized CTE",
                    ));
                }
                let grouped = plan.bound.group_by.as_ref();
                Ok(super::cte_explain::OuterLayerShape {
                    has_limit: grouped.is_some_and(|g| g.limit.is_some()),
                    has_offset: grouped.is_some_and(|g| g.offset != 0),
                    sort_keys: grouped.map_or(0, |g| g.order_by.len()),
                    aggregate: Some(super::set_op::aggregate_shape(&plan.bound)),
                    filter_predicates: agg.where_predicates.len(),
                })
            }
            (BufferedOuter::Aggregate(_), OuterKind::Rows(_)) => Err(internal_error()),
        }
    }
}

/// 行形の層（外側、または CTE→CTE の派生 slot の層）の形。`EXPLAIN`（Issue #2976）用。
/// ウィンドウ項目を持つ層は固定文の `42601`。
pub(crate) fn rows_layer_shape(
    rows: &BufferedRows,
) -> Result<super::cte_explain::OuterLayerShape, SqlSurfaceError> {
    if !rows.window_items.is_empty() {
        return Err(SqlSurfaceError::unsupported(
            "EXPLAIN is not supported for window functions over a materialized CTE",
        ));
    }
    if rows.expand.is_some() {
        return Err(SqlSurfaceError::unsupported(
            "EXPLAIN is not supported for set-returning functions in the select list",
        ));
    }
    // 重複排除の段は描画できないため、黙って落とさず拒否する。
    if rows.distinct_on.is_some() {
        return Err(SqlSurfaceError::feature_not_supported(
            "EXPLAIN is not supported for SELECT DISTINCT ON",
        ));
    }
    // `WHERE` が部分クエリを含む層は subquery の段を描画できないので、段を黙って落とさず拒否する。
    if rows
        .where_predicates
        .iter()
        .any(super::subquery::predicate_contains_subquery)
    {
        return Err(SqlSurfaceError::unsupported(
            "EXPLAIN is not supported for a subquery in a WHERE over a materialized CTE",
        ));
    }
    Ok(super::cte_explain::OuterLayerShape {
        has_limit: rows.limit_explicit,
        has_offset: rows.offset != 0,
        sort_keys: rows.order_by.len().saturating_add(rows.order_keys.len()),
        aggregate: None,
        filter_predicates: rows.where_predicates.len(),
    })
}

/// 外側のクエリを、本文の結果列に対して束縛・解決する（Issue #1360・Issue #1411）。
/// 行形のエラーの優先順位は射影（`22000`／`42702`）→ 公開範囲（`22000`）→ 同名列
/// （`42702`）→ `WHERE`・`ORDER BY` の束縛。本文の結果行は見ない（Describe からも呼ぶ）。
pub(crate) fn plan_outer(
    body_columns: &[ColumnMeta],
    view: &ValidatedBufferedView,
    udfs: &UdfRegistry,
) -> Result<OuterPlan, SqlSurfaceError> {
    if let BufferedOuter::Rows(rows) = &view.outer {
        check_internal_sort_keys(body_columns, view, rows, udfs)?;
    }
    let mut plan = plan_outer_parts(
        body_columns,
        &view.view_name,
        &view.column_aliases,
        &view.outer,
        udfs,
    )?;
    // 集計結果行への窓（SQL-64・Issue #1898）: 外側の束縛のために本文の結果列を内部名へ
    // 改名しているため、利用者に見せる列名（`sum`・別名など）は改名前の本文列メタへ戻す。
    // 窓列のメタ（別名または関数の既定名）はそのまま使う。Describe と Execute が同じ入口を通る。
    use crate::sql::allowlist::BufferedOrigin;
    if matches!(
        view.origin,
        BufferedOrigin::GroupedWindow | BufferedOrigin::JoinWindow
    ) {
        if let OuterKind::Rows(rows_plan) = &plan.kind {
            for (pos, col) in rows_plan.out.iter().enumerate() {
                if let OutCol::Plain(i) = col {
                    if let (Some(orig), Some(slot)) =
                        (body_columns.get(*i), plan.columns.get_mut(pos))
                    {
                        *slot = orig.clone();
                    }
                }
            }
        }
    }
    Ok(plan)
}

/// [`plan_outer`] の本体。外側の形（`view_name`・`column_aliases`・`outer`）だけを受け取る。
/// データ変更 CTE（SQL-63・Issue #1876）の主クエリは、本文が `Statement` ではなく副文の
/// `RETURNING` 行であるため、ダミーの本文を作らずここへ直接渡す（Describe と Execute が
/// 同じ入口を通る契約は変わらない）。
pub(crate) fn plan_outer_parts(
    body_columns: &[ColumnMeta],
    view_name: &str,
    column_aliases: &[String],
    outer: &BufferedOuter,
    udfs: &UdfRegistry,
) -> Result<OuterPlan, SqlSurfaceError> {
    // 列別名付きビュー（TABLE-41 (1)・Issue #1659）の層は、外側の束縛より前に本文の結果列を
    // 先頭から改名する。Describe と Execute はどちらもこの入口を通るため列名が一致する。
    let renamed;
    let body_columns = if column_aliases.is_empty() {
        body_columns
    } else {
        renamed = rename_body_columns(body_columns, column_aliases)?;
        renamed.as_slice()
    };
    match outer {
        BufferedOuter::Rows(rows) => plan_rows(body_columns, view_name, rows, udfs),
        BufferedOuter::Aggregate(agg) => plan_aggregate(body_columns, agg, udfs),
    }
}

/// 本文の結果列を先頭から `aliases` で改名した列メタデータを返す（型・値は変えない）。
/// 別名が結果列より多ければ `42601`（作成時の突合と参照時の列数変化の双方を塞ぐ。fail-closed）。
pub(crate) fn rename_body_columns(
    body_columns: &[ColumnMeta],
    aliases: &[String],
) -> Result<Vec<ColumnMeta>, SqlSurfaceError> {
    if aliases.len() > body_columns.len() {
        return Err(SqlSurfaceError::unsupported(
            "view column alias list is longer than the view's output columns",
        ));
    }
    let renamed: Vec<ColumnMeta> = body_columns
        .iter()
        .enumerate()
        .map(|(i, meta)| match (aliases.get(i), meta) {
            (None, _) => meta.clone(),
            (Some(alias), ColumnMeta::Id | ColumnMeta::AliasedId { .. }) => {
                super::exec::aliased_id_column_meta(alias)
            }
            (Some(alias), ColumnMeta::Scalar { ty, .. }) => ColumnMeta::Scalar {
                name: alias.clone(),
                ty: ty.clone(),
            },
            (Some(alias), ColumnMeta::Computed { ty, .. }) => ColumnMeta::Computed {
                name: alias.clone(),
                ty: ty.clone(),
            },
            (Some(alias), ColumnMeta::Record { fields, array, .. }) => ColumnMeta::Record {
                name: alias.clone(),
                fields: fields.clone(),
                array: *array,
            },
        })
        .collect();
    // 改名後の全列名の重複は曖昧なまま通さず拒否する（`42702`。単純形経路と同じ fail-closed。
    // 作成後に基底表へ列が追加されて重複が生じる場合も塞ぐ）。
    let mut seen: HashSet<&str> = HashSet::with_capacity(renamed.len());
    for meta in &renamed {
        let name = column_name(meta);
        if !seen.insert(name) {
            return Err(SqlSurfaceError::ambiguous_column(name));
        }
    }
    Ok(renamed)
}

/// 式項目つき射影の計画（[`plan_rows`] が使う）。
struct ItemsPlan {
    out: Vec<OutCol>,
    columns: Vec<ColumnMeta>,
    exprs: Vec<ExprOut>,
    /// 式項目が評価する本文の結果列名（列を運ぶだけの項目は含まない）。
    expr_idents: HashSet<String>,
}

/// 本文の結果列の名前だけを `name` へ替えたメタデータ。
fn meta_named(meta: &ColumnMeta, name: &str) -> ColumnMeta {
    match meta {
        ColumnMeta::Id | ColumnMeta::AliasedId { .. } => super::exec::aliased_id_column_meta(name),
        ColumnMeta::Scalar { ty, .. } => ColumnMeta::Scalar {
            name: name.to_string(),
            ty: ty.clone(),
        },
        ColumnMeta::Computed { ty, .. } => ColumnMeta::Computed {
            name: name.to_string(),
            ty: ty.clone(),
        },
        ColumnMeta::Record { fields, array, .. } => ColumnMeta::Record {
            name: name.to_string(),
            fields: fields.clone(),
            array: *array,
        },
    }
}

/// 外側の式項目を本文の結果列（合成スキーマ）へ束縛する。
/// - 受理: 組み込み関数だけの式と列参照（`*` との併用は不可）
/// - 拒否: 本文が公開しない列（疑似列 `id` を含む）は `22000`、UDF 呼び出しは `42601`
fn plan_items(
    body_columns: &[ColumnMeta],
    view_name: &str,
    items: &[SelectItem],
    udfs: &UdfRegistry,
) -> Result<ItemsPlan, SqlSurfaceError> {
    let mut idents = HashSet::new();
    let mut expr_idents = HashSet::new();
    for item in items {
        match item {
            SelectItem::Column(n) if n == "*" => {
                return Err(SqlSurfaceError::unsupported(
                    "expression projection items cannot be combined with * over this view",
                ))
            }
            SelectItem::Column(n) => {
                idents.insert(n.clone());
            }
            SelectItem::Expr { expr, .. } => {
                if super::udf_call::first_non_builtin_call(expr).is_some() {
                    return Err(SqlSurfaceError::unsupported(
                        "only built-in functions are supported in expression projection items over this view",
                    ));
                }
                super::parser::collect_expr_idents(expr, &mut expr_idents);
            }
        }
    }
    idents.extend(expr_idents.iter().cloned());
    let names = body_column_names(body_columns);
    for ident in &idents {
        if !names.iter().any(|n| n == ident) {
            return Err(SqlSurfaceError::undefined_column(ident));
        }
    }
    check_unambiguous(body_columns, &idents)?;
    let (schema, _types) = synth_schema(view_name, body_columns);
    let mut budget = super::udf_call::MAX_EXPR_NODES;
    let bound = super::parser::bind_projection(
        &Projection::Items(items.to_vec()),
        &schema,
        udfs,
        &mut budget,
    )?;
    let mut out = Vec::with_capacity(bound.len());
    let mut columns = Vec::with_capacity(bound.len());
    let mut exprs = Vec::new();
    for col in bound {
        match col {
            super::parser::ProjectedColumn::Column { index, name } => {
                let meta = body_columns.get(index).ok_or_else(internal_error)?;
                columns.push(meta_named(meta, &name));
                out.push(OutCol::Plain(index));
            }
            super::parser::ProjectedColumn::Computed {
                name,
                expr,
                result_ty,
                ..
            } => {
                columns.push(super::exec::computed_column_meta(&name, &result_ty));
                out.push(OutCol::Expr(exprs.len()));
                exprs.push(ExprOut {
                    program: super::expr_program::ExprProgram::compile(&expr),
                    result_ty,
                });
            }
            // 疑似列 `id`・ハイブリッド詳細は本文の結果列ではない（fail-closed）。
            super::parser::ProjectedColumn::Id
            | super::parser::ProjectedColumn::AliasedId { .. }
            | super::parser::ProjectedColumn::HybridDetail { .. } => {
                return Err(SqlSurfaceError::undefined_column("id"));
            }
        }
    }
    Ok(ItemsPlan {
        out,
        columns,
        exprs,
        expr_idents,
    })
}

fn plan_rows(
    body_columns: &[ColumnMeta],
    view_name: &str,
    rows: &BufferedRows,
    udfs: &UdfRegistry,
) -> Result<OuterPlan, SqlSurfaceError> {
    // 選択リストの集合返却関数: 本文の列を内部名で受け、展開で足す列を後ろへ並べて計画する。
    let srf_columns = match &rows.expand {
        Some(spec) => Some(srf_input_columns(body_columns, spec, udfs)?),
        None => None,
    };
    let source_columns = body_columns;
    let body_columns = srf_columns.as_deref().unwrap_or(body_columns);
    let items_plan = match &rows.projection {
        Projection::Items(items) if rows.window_items.is_empty() => {
            Some(plan_items(body_columns, view_name, items, udfs)?)
        }
        _ => None,
    };
    let (indices, metas) = match &items_plan {
        Some(_) => (Vec::new(), Vec::new()),
        None => resolve_projection(body_columns, &rows.projection)?,
    };
    let names = body_column_names(body_columns);
    // `WHERE`・`ORDER BY` がウィンドウ別名を参照する形は、ストレージ走査経路と同じく束縛段が
    // `42601` で拒否する（`22000` の「未知列」にしない）。そのため公開範囲の検査には別名も加える。
    // 別名と同名の列（`id` 等）を外側が参照できるようになるわけではない: 別名と同名の識別子は
    // 束縛段が拒否するか、実際の並べ替え・絞り込みが本文の結果列だけで解決する。
    let mut names_with_aliases = names.clone();
    for item in &rows.window_items {
        names_with_aliases.push(
            item.alias
                .clone()
                .unwrap_or_else(|| item.func.default_alias().to_string()),
        );
    }
    super::view::check_columns_within_view(
        Some(&names_with_aliases),
        &Projection::All,
        &rows.where_predicates,
        &rows.order_by,
    )?;
    super::view::check_order_exprs_within_view(Some(&names), &rows.order_keys)?;
    super::view::check_window_columns_within_view(Some(&names), &rows.window_items)?;
    let mut idents = HashSet::new();
    if let Some(ip) = &items_plan {
        idents.extend(ip.expr_idents.iter().cloned());
    }
    for item in &rows.window_items {
        item.collect_referenced_idents(&mut idents);
    }
    super::parser::collect_where_predicate_idents(&rows.where_predicates, &mut idents);
    for key in &rows.order_by {
        idents.insert(key.column.clone());
    }
    for key in &rows.order_keys {
        match key {
            ScanOrderKey::Column { key: k, .. } => {
                idents.insert(k.column.clone());
            }
            ScanOrderKey::Expr { expr, .. } => {
                super::parser::collect_expr_idents(expr, &mut idents)
            }
            // SQL-56 (2): 評価後射影形ビューの外側は本文の結果列で並べ替えるため、序数を外側の
            // 出力列へ解決する経路を持たない。黙って本文の列へ解決せず拒否する（fail-closed）。
            ScanOrderKey::Ordinal { .. } => {
                return Err(SqlSurfaceError::unsupported(
                    "ORDER BY position is not supported over a view with an aggregate/LIMIT body",
                ));
            }
        }
    }
    check_unambiguous(body_columns, &idents)?;
    let scan = bind_scan_plan(body_columns, view_name, rows, &idents, udfs)?;
    let (out, columns, exprs) = match items_plan {
        Some(ip) => (ip.out, ip.columns, ip.exprs),
        None => {
            let (out, columns) = assemble_output(&indices, metas, scan.bound.windows())?;
            (out, columns, Vec::new())
        }
    };
    let order = if !rows.order_keys.is_empty() {
        RowOrder::Keys
    } else if !rows.order_by.is_empty() {
        RowOrder::Columns(plan_order(body_columns, &rows.order_by)?)
    } else {
        RowOrder::None
    };
    reject_unmappable_columns(&scan.types, &scan.referenced)?;
    let mut columns = columns;
    if let Some(spec) = &rows.expand {
        restore_srf_column_names(&mut columns, &out, source_columns, body_columns, spec);
    }
    Ok(OuterPlan {
        columns,
        kind: OuterKind::Rows(Box::new(RowsPlan {
            out,
            exprs,
            scan,
            order,
            limit: usize::try_from(rows.limit).map_err(|_| internal_error())?,
            offset: usize::try_from(rows.offset).map_err(|_| internal_error())?,
            distinct_on: rows.distinct_on,
        })),
    })
}

/// 本文の列を内部名で受ける層（`SelectSrf`・`JoinWindow`）の並べ替え・窓のキーを、束縛の前に型で
/// 確かめる。束縛器へ任せると内部名がエラー文に出て、`VECTOR`・配列は「列が無い」になるため、
/// 利用者の列名で素の走査と同じエラーを返す。判定は型だけで、行には依存しない（Issue #4533）。
fn check_internal_sort_keys(
    body_columns: &[ColumnMeta],
    view: &ValidatedBufferedView,
    rows: &BufferedRows,
    udfs: &UdfRegistry,
) -> Result<(), SqlSurfaceError> {
    use super::allowlist::BufferedOrigin;
    let (input_names, planned) = match &rows.expand {
        Some(spec) => (
            &spec.input_names,
            Some((spec, srf_input_columns(body_columns, spec, udfs)?)),
        ),
        None if view.origin == BufferedOrigin::JoinWindow => (&view.column_aliases, None),
        None => return Ok(()),
    };
    // 内部名から、利用者に見える名前と型を引く（該当しない名前は束縛段の判定に任せる）。
    let resolve = |internal: &str| -> Option<(&str, &ColumnType)> {
        if let Some(i) = input_names.iter().position(|n| n == internal) {
            let meta = body_columns.get(i)?;
            return Some((column_name(meta), meta_type(meta)?));
        }
        let (spec, columns) = planned.as_ref()?;
        let k = (0..spec.items.len()).find(|&k| SrfExpand::value_name(k) == internal)?;
        let meta = columns.get(body_columns.len().checked_add(k)?)?;
        Some((spec.item_names.get(k)?.as_str(), meta_type(meta)?))
    };
    for item in &rows.window_items {
        let keys = item.partition_by.iter();
        for key in keys.chain(item.order_by.iter().map(|k| &k.column)) {
            if let Some((name, ty)) = resolve(key) {
                super::parser::check_window_key_type(name, ty)?;
            }
        }
    }
    let order_keys = rows.order_keys.iter().filter_map(|k| match k {
        ScanOrderKey::Column { key, .. } => Some(&key.column),
        ScanOrderKey::Expr { .. } | ScanOrderKey::Ordinal { .. } => None,
    });
    for key in order_keys.chain(rows.order_by.iter().map(|k| &k.column)) {
        if let Some((name, ty)) = resolve(key) {
            super::parser::check_order_key_type(name, ty)?;
        }
    }
    Ok(())
}

/// 結果列の型（型を持たない列は `None`）。
fn meta_type(meta: &ColumnMeta) -> Option<&ColumnType> {
    match meta {
        ColumnMeta::Id | ColumnMeta::AliasedId { .. } => Some(&crate::sql::exec::ALIASED_ID_TYPE),
        ColumnMeta::Scalar { ty, .. } => Some(ty),
        ColumnMeta::Computed { ty, .. } => ty.as_ref(),
        ColumnMeta::Record { .. } => None,
    }
}

/// 展開指定を持つ外側が束縛する列（本文の列の内部名＋展開で足す列）。セッションに同名の関数がある場合は
/// どちらを呼ぶか決められないため固定の `0A000`。
fn srf_input_columns(
    body_columns: &[ColumnMeta],
    spec: &SrfExpand,
    udfs: &UdfRegistry,
) -> Result<Vec<ColumnMeta>, SqlSurfaceError> {
    if spec
        .items
        .iter()
        .any(|(kind, _)| udfs.is_name_taken(kind.function_name()))
    {
        return Err(SqlSurfaceError::feature_not_supported(
            "a user-defined function with the same name as a set-returning function is not supported in the select list",
        ));
    }
    // 配列列は述語の評価型を持たないため、列メタの型をそのまま渡す。
    let types: Vec<Option<&ColumnType>> = body_columns
        .iter()
        .map(|meta| match meta {
            ColumnMeta::Scalar { ty, .. } => Some(ty),
            _ => None,
        })
        .collect();
    let values = spec.value_types(&types)?;
    let mut columns = rename_body_columns(body_columns, &spec.input_names)?;
    columns.extend(
        values
            .into_iter()
            .enumerate()
            .map(|(k, ty)| ColumnMeta::Scalar {
                name: SrfExpand::value_name(k),
                ty,
            }),
    );
    Ok(columns)
}

/// 内部名で計画した出力列へ公開名を戻す（本文の列は本文のメタ、展開列は関数名か別名）。
fn restore_srf_column_names(
    columns: &mut [ColumnMeta],
    out: &[OutCol],
    source: &[ColumnMeta],
    planned: &[ColumnMeta],
    spec: &SrfExpand,
) {
    for ((slot, col), name) in columns.iter_mut().zip(out).zip(&spec.output_names) {
        let &OutCol::Plain(i) = col else { continue };
        let Some(meta) = source.get(i).or_else(|| planned.get(i)) else {
            continue;
        };
        *slot = match name {
            Some(name) => meta_named(meta, name),
            None => meta.clone(),
        };
    }
}

/// 行形の層（射影・`WHERE`）を、評価済みの本文の結果列に対して計画する（Issue #1861。
/// `JOIN` が CTE を入力にするときの側スキャンと、CTE→CTE の導出が使う）。束縛・公開範囲・
/// 同名列の規則は評価後射影形ビューの外側（[`plan_outer`]）と同じ [`plan_rows`] を共有する。
///
/// 行 `id` の結果列（`ColumnMeta::Id`）は、述語・射影の評価では `BIGINT`（符号付き）ではなく
/// 疑似列 `id` と同じ numeric（`AliasedId` 相当）として束縛する。`BIGINT` だと `normalize_cell` が
/// `u64` を `i64` へ変換して `i64::MAX` 超の有効な行 id を `22003` にするため。セル（`Cell::Integer(u64)`）
/// は変えず、この関数の戻りの結果列では `id` は `AliasedId { name: "id" }` で公告される。
pub(crate) fn plan_rows_layer(
    body_columns: &[ColumnMeta],
    view_name: &str,
    rows: &BufferedRows,
    udfs: &UdfRegistry,
) -> Result<OuterPlan, SqlSurfaceError> {
    let unsigned_ids: Vec<ColumnMeta> = body_columns
        .iter()
        .map(|m| match m {
            ColumnMeta::Id => super::exec::aliased_id_column_meta("id"),
            other => other.clone(),
        })
        .collect();
    plan_rows(&unsigned_ids, view_name, rows, udfs)
}

impl OuterPlan {
    /// 行形の層 [`apply_rows_layer`] が `parent` から作る出力行の推定バイト量（上界）。
    ///
    /// 出力は射影した列のセルの複製なので、同じ列を複数回選ぶ射影（`SELECT body, body, body`）は
    /// 親より大きくなりうる。出現回数ぶんの複製を数え、絞り込み・`LIMIT` は無視する（上界）。
    /// 層を適用して新しい行を作る経路（CTE→CTE の導出・JOIN の側スキャン）は、適用の **前** に
    /// この値を共有予算へ計上する（`join::JoinBudget::charge_layer_output`。見積もりの唯一の実装）。
    /// 集計形の計画は層として受け付けないため `None`。
    pub(crate) fn rows_output_bytes(&self, parent: &QueryResult) -> Option<usize> {
        let OuterKind::Rows(plan) = &self.kind else {
            return None;
        };
        let per_row = plan
            .out
            .len()
            .saturating_mul(std::mem::size_of::<Cell>())
            .saturating_add(std::mem::size_of::<ResultRow>());
        let mut total = per_row.saturating_mul(parent.rows.len());
        for row in &parent.rows {
            for col in &plan.out {
                if let OutCol::Plain(i) = col {
                    if let Some(cell) = row.cells.get(*i) {
                        total = total.saturating_add(super::join::cell_payload_bytes(cell));
                    }
                }
            }
        }
        Some(total)
    }
}

/// [`plan_rows_layer`] の計画を評価済みの行へ適用する。集計形の計画は受け付けない（`Internal`）。
pub(crate) fn apply_rows_layer(
    result: QueryResult,
    plan: &OuterPlan,
) -> Result<QueryResult, SqlSurfaceError> {
    match &plan.kind {
        OuterKind::Rows(rows) => apply_rows(result, rows, &plan.columns, None),
        OuterKind::Aggregate(_) => Err(internal_error()),
    }
}

/// 評価済みの CTE の結果列を列名リスト（`WITH c(a, b)`）で先頭から改名する（Issue #1861）。
/// 規則は評価後射影形ビューの列別名（[`rename_body_columns`]）と同じ。
pub(crate) fn rename_cte_columns(
    columns: &[ColumnMeta],
    aliases: &[String],
) -> Result<Vec<ColumnMeta>, SqlSurfaceError> {
    rename_body_columns(columns, aliases)
}

/// 外側 `ORDER BY` が参照する識別子と、並べ替えキーの有無（集合演算外の `Rows` 外側のみ。
/// 集計外側は `ORDER BY` を持たない）。並べ替えは `plan_order` が `cmp_class` で型を検査する
/// ため、具体化可否の判定（`allowlist::materialized_cte_statement`）が同じ関数の対応範囲に
/// 揃えて使う。Issue #1860。
pub(crate) fn outer_order_idents(outer: &BufferedOuter) -> HashSet<String> {
    let mut idents = HashSet::new();
    if let BufferedOuter::Rows(rows) = outer {
        for key in &rows.order_by {
            idents.insert(key.column.clone());
        }
        for key in &rows.order_keys {
            match key {
                ScanOrderKey::Column { key: k, .. } => {
                    idents.insert(k.column.clone());
                }
                ScanOrderKey::Expr { expr, .. } => {
                    super::parser::collect_expr_idents(expr, &mut idents)
                }
                ScanOrderKey::Ordinal { .. } => {}
            }
        }
    }
    idents
}

/// 外側が射影以外（`WHERE`・`ORDER BY`・ウィンドウ・集計・`GROUP BY`・`HAVING`）で参照する識別子
/// （`plan_rows`／`plan_aggregate` が本文の結果列の評価に使う集合と同じ。具体化可否の判定用。
/// Issue #1860）。射影で運ぶだけの列は含まない。
pub(crate) fn outer_non_projection_idents(outer: &BufferedOuter) -> HashSet<String> {
    let mut idents = HashSet::new();
    match outer {
        BufferedOuter::Rows(rows) => {
            for item in &rows.window_items {
                item.collect_referenced_idents(&mut idents);
            }
            super::parser::collect_where_predicate_idents(&rows.where_predicates, &mut idents);
            for key in &rows.order_by {
                idents.insert(key.column.clone());
            }
            for key in &rows.order_keys {
                match key {
                    ScanOrderKey::Column { key: k, .. } => {
                        idents.insert(k.column.clone());
                    }
                    ScanOrderKey::Expr { expr, .. } => {
                        super::parser::collect_expr_idents(expr, &mut idents)
                    }
                    ScanOrderKey::Ordinal { .. } => {}
                }
            }
        }
        BufferedOuter::Aggregate(agg) => {
            super::parser::collect_where_predicate_idents(&agg.where_predicates, &mut idents);
            for item in &agg.items {
                item.collect_referenced_idents(&mut idents);
            }
            if let Some(gb) = &agg.group_by {
                for c in &gb.columns {
                    idents.insert(c.clone());
                }
                gb.collect_having_aggregate_idents(&mut idents);
            }
        }
    }
    idents
}

fn plan_aggregate(
    body_columns: &[ColumnMeta],
    agg: &ValidatedAggregate,
    udfs: &UdfRegistry,
) -> Result<OuterPlan, SqlSurfaceError> {
    let names = body_column_names(body_columns);
    super::view::check_aggregate_columns_within_view(
        Some(&names),
        &agg.items,
        agg.group_by.as_ref(),
        &agg.where_predicates,
    )?;
    // 外側が参照する本文の結果列（`WHERE`・集計引数・`GROUP BY` 列）。`HAVING`・`ORDER BY` の
    // 項目名はグループ出力の名前で、本文の結果列は参照しない（式内の識別子は
    // `check_aggregate_columns_within_view` が公開列に限定済み）。
    let mut idents = HashSet::new();
    super::parser::collect_where_predicate_idents(&agg.where_predicates, &mut idents);
    for item in &agg.items {
        item.collect_referenced_idents(&mut idents);
    }
    if let Some(gb) = &agg.group_by {
        for c in &gb.columns {
            idents.insert(c.clone());
        }
        gb.collect_having_aggregate_idents(&mut idents);
    }
    check_unambiguous(body_columns, &idents)?;
    let (schema, types) = synth_schema(&agg.table_name, body_columns);
    let referenced = referenced_mask(body_columns, &idents);
    let bound = super::parser::bind_aggregate(agg, &schema, udfs)?;
    let columns = super::aggregate::aggregate_projection_columns(&bound, &schema)?;
    reject_unmappable_columns(&types, &referenced)?;
    Ok(OuterPlan {
        columns,
        kind: OuterKind::Aggregate(Box::new(AggregatePlan {
            schema,
            bound,
            types,
            referenced,
        })),
    })
}

/// 評価する本文の結果列に、セルから行スカラーへ写せない型があれば固定文言の `0A000`。
/// 束縛の成功後に呼ぶ（束縛エラーの分類を変えない）。型だけで判定し、データに依存しない。
fn reject_unmappable_columns(
    types: &[Option<ColumnType>],
    referenced: &[bool],
) -> Result<(), SqlSurfaceError> {
    let unmappable = types.iter().zip(referenced).any(|(ty, used)| {
        *used
            && matches!(
                ty,
                // ベクトル系のセルは展開済みで借用形へ戻せない。
                Some(
                    ColumnType::HalfVec(_)
                        | ColumnType::Int8Vec(_)
                        | ColumnType::SparseVec(_)
                        | ColumnType::Oid
                        | ColumnType::Reg(_)
                )
            )
    });
    if unmappable {
        return Err(SqlSurfaceError::feature_not_supported(
            "this column type cannot be evaluated over a view with an aggregate/LIMIT body",
        ));
    }
    Ok(())
}

/// 本文の結果列名の一覧（疑似列 `id` を公開している本文は `"id"` を含む）。外側が
/// 参照してよい列の許可集合として `sql::view` の列スコープ検査へ渡す。ビューが公開して
/// いない物理キー `id` は含まれず、外側の `id` 参照は `22000` で拒否される。
fn body_column_names(body_columns: &[ColumnMeta]) -> Vec<String> {
    body_columns
        .iter()
        .map(|m| column_name(m).to_string())
        .collect()
}

/// 外側が参照する識別子のうち、本文の結果列に同名が複数あるものは `42702`
/// （どちらか一方を黙って選ばない）。
fn check_unambiguous(
    body_columns: &[ColumnMeta],
    idents: &HashSet<String>,
) -> Result<(), SqlSurfaceError> {
    for ident in idents {
        let count = body_columns
            .iter()
            .filter(|m| column_name(m) == ident.as_str())
            .count();
        if count > 1 {
            return Err(SqlSurfaceError::ambiguous_column(ident.clone()));
        }
    }
    Ok(())
}

/// 本文の結果列のうち、述語が評価できる型（`VECTOR`・`ARRAY` 以外）を返す。
fn evaluable_type(meta: &ColumnMeta) -> Option<&ColumnType> {
    // 公開されている `id` 結果列は NULL を取りうる（LEFT JOIN の右辺・集合演算）ため、
    // 疑似列ではなく NULL 可能な numeric(20,0)（疑似列 `id` と同じ型）の実列として合成スキーマへ載せる
    // （束縛器は同名の実列を疑似列 `id` より優先する。NULL を 0 として評価しない）。
    // BIGINT にすると `normalize_cell` が i64 変換で `i64::MAX` 超の行 id を `22003` にするため
    // numeric で運ぶ（Issue #2744。JOIN 側 `plan_rows_layer`・再帰 CTE `work_column` と同じ写像）。
    // 結果列の公告（`ColumnMeta::Id`）とセル（`Cell::Integer(u64)`）は変えない。
    let ty = match meta {
        ColumnMeta::Id => &crate::sql::exec::ALIASED_ID_TYPE,
        ColumnMeta::AliasedId { .. } => &crate::sql::exec::ALIASED_ID_TYPE,
        ColumnMeta::Scalar { ty, .. } => ty,
        ColumnMeta::Computed { ty: Some(ty), .. } => ty,
        // 述語・式へは渡さない列（SEARCH 順序列は `ORDER BY` と射影だけで使う。SQL-35・Issue #2213）。
        ColumnMeta::Computed { ty: None, .. } | ColumnMeta::Record { .. } => return None,
    };
    match ty {
        ColumnType::Vector(_) | ColumnType::Array(_) => None,
        _ => Some(ty),
    }
}

/// 本文の結果列から合成スキーマ（列位置は本文の結果列位置と一致）と、結果列ごとの評価用の
/// 型を作る。合成スキーマに載らない列（`id` メタ・型なし列・`VECTOR`／`ARRAY`）は到達できない
/// プレースホルダ名にして、参照を束縛段の `22000` で拒否する（ビューが公開していない物理
/// キーでの絞り込みや、型の取り違えを作らない）。
pub(crate) fn synth_schema(
    view_name: &str,
    body_columns: &[ColumnMeta],
) -> (TableSchema, Vec<Option<ColumnType>>) {
    let mut defs = Vec::with_capacity(body_columns.len());
    let mut types = Vec::with_capacity(body_columns.len());
    for (i, meta) in body_columns.iter().enumerate() {
        match evaluable_type(meta) {
            Some(ty) => {
                defs.push(ColumnDef::new(column_name(meta), ty.clone(), true));
                types.push(Some(ty.clone()));
            }
            None => {
                // NUL 文字を含む名前は SQL の識別子として書けないため参照できない。
                defs.push(ColumnDef::new(
                    format!("\u{0}unreachable#{i}"),
                    ColumnType::Text,
                    true,
                ));
                types.push(None);
            }
        }
    }
    (TableSchema::new(view_name.to_string(), defs), types)
}

/// 外側が参照する結果列のマスク（`synth_schema` の `types` と同じ位置。大文字小文字無視の
/// 名前一致で判定し、取りこぼしより過剰側へ倒す）。
fn referenced_mask(body_columns: &[ColumnMeta], idents: &HashSet<String>) -> Vec<bool> {
    body_columns
        .iter()
        .map(|m| {
            idents
                .iter()
                .any(|ident| column_name(m).eq_ignore_ascii_case(ident))
        })
        .collect()
}

/// 外側 `WHERE`・式キー付き `ORDER BY` の束縛（合成スキーマに対する [`super::parser::bind_scan`]）。
/// 参照名の公開範囲・同名列は呼び出し元が検査済み。
fn bind_scan_plan(
    body_columns: &[ColumnMeta],
    view_name: &str,
    rows: &BufferedRows,
    idents: &HashSet<String>,
    udfs: &UdfRegistry,
) -> Result<ScanPlan, SqlSurfaceError> {
    let (schema, types) = synth_schema(view_name, body_columns);
    // 外側の列 `ORDER BY`（`rows.order_by`）はウィンドウ別名の参照を拒否する束縛規則
    // （`sql::parser::bind_scan`）にだけ渡す（比較自体は [`plan_order`] が行う）。
    let scan = ValidatedScan {
        table_name: view_name.to_string(),
        projection: Projection::All,
        where_predicates: rows.where_predicates.clone(),
        limit: 1,
        limit_implicit: false,
        // 再帰 CTE の `SEARCH` 順序列（`record`／`record[]`）は合成スキーマ上で到達不能名のため、束縛へ
        // 渡すと未知列になる。比較は [`plan_order`] がレコード専用に行うので、ここからは除く
        // （SQL-35・Issue #2213）。
        order_by: rows
            .order_by
            .iter()
            .filter(|k| {
                !body_columns.iter().any(|m| {
                    matches!(m, ColumnMeta::Record { .. }) && column_name(m) == k.column.as_str()
                })
            })
            .cloned()
            .collect(),
        offset: 0,
        window_items: rows.window_items.clone(),
        scalar_subquery_items: Vec::new(),
        order_keys: rows.order_keys.clone(),
        physical_order_keys: Vec::new(),
        qualified_order_names: Vec::new(),
        embedded_scalar_subqueries: Vec::new(),
        with_ties: false,
        // 束縛段の `DISTINCT ON` の検査（`INTERVAL` キー等）を層でも通す。
        distinct_on: rows.distinct_on,
    };
    let bound = super::parser::bind_scan(&scan, &schema, udfs)?;
    Ok(ScanPlan {
        schema,
        bound,
        types,
        referenced: referenced_mask(body_columns, idents),
        has_where: !rows.where_predicates.is_empty(),
    })
}

/// 通常の射影列（本文の結果列 `indices`・メタデータ `metas`）とウィンドウ項目を、ウィンドウ項目の
/// SELECT リスト内位置（`BoundWindowItem::position`）に従って 1 本の出力列へ合成する
/// （ストレージ走査経路の `sql::window::build_result`・`sql::describe::scan_columns` と同じ
/// 割り当て規則）。位置が範囲外・重複なら束縛の不変条件違反として `Internal`。
fn assemble_output(
    indices: &[usize],
    metas: Vec<ColumnMeta>,
    windows: &[BoundWindowItem],
) -> Result<(Vec<OutCol>, Vec<ColumnMeta>), SqlSurfaceError> {
    if windows.is_empty() {
        return Ok((indices.iter().map(|&i| OutCol::Plain(i)).collect(), metas));
    }
    let total = indices
        .len()
        .checked_add(windows.len())
        .ok_or_else(internal_error)?;
    let mut slots: Vec<Option<(OutCol, Option<ColumnMeta>)>> = vec![None; total];
    for (k, item) in windows.iter().enumerate() {
        let slot = slots.get_mut(item.position).ok_or_else(internal_error)?;
        if slot.is_some() {
            return Err(internal_error());
        }
        *slot = Some((
            OutCol::Window(k),
            Some(ColumnMeta::Computed {
                name: item.name.clone(),
                ty: window_result_type(item),
            }),
        ));
    }
    let mut plain = indices.iter().copied().zip(metas);
    let mut out = Vec::with_capacity(total);
    let mut columns = Vec::with_capacity(total);
    for slot in slots {
        match slot {
            Some((col, Some(meta))) => {
                out.push(col);
                columns.push(meta);
            }
            Some((_, None)) => return Err(internal_error()),
            None => {
                let (index, meta) = plain.next().ok_or_else(internal_error)?;
                out.push(OutCol::Plain(index));
                columns.push(meta);
            }
        }
    }
    if plain.next().is_some() {
        return Err(internal_error());
    }
    Ok((out, columns))
}

/// 外側 `ORDER BY`（列キーのみ）のキーを本文の結果列名で解決する。未知列は `22000`、同名の
/// 結果列が複数ある名前は `42702`、並べ替えできない型（`VECTOR`・`ARRAY`・`JSON`・型なし）は
/// `22000`。疑似列 `id` は本文が `id` 結果列（`ColumnMeta::Id`）を公開している
/// ときだけ解決できる。
fn plan_order(
    body_columns: &[ColumnMeta],
    keys: &[ScalarOrderKey],
) -> Result<Vec<OrderKeyPlan>, SqlSurfaceError> {
    let mut out = Vec::with_capacity(keys.len());
    for key in keys {
        let mut found: Option<usize> = None;
        for (i, meta) in body_columns.iter().enumerate() {
            if column_name(meta) == key.column {
                if found.is_some() {
                    return Err(SqlSurfaceError::ambiguous_column(key.column.clone()));
                }
                found = Some(i);
            }
        }
        let index = found.ok_or_else(|| SqlSurfaceError::undefined_column(&key.column))?;
        let unsupported = || {
            SqlSurfaceError::invalid_input(format!(
                "unsupported ORDER BY column type: {}",
                key.column
            ))
        };
        if let ColumnMeta::Record { fields, array, .. } =
            body_columns.get(index).ok_or_else(internal_error)?
        {
            // `id` 型のフィールド（`None`）は整数クラス。他は `cmp_class` が決める（並べ替え不能型は
            // 計画時に拒否済みだが、ここでも fail-closed で検査する）。
            let classes = fields
                .iter()
                .map(|f| cmp_class(f.as_ref()))
                .collect::<Option<Vec<CmpClass>>>()
                .ok_or_else(unsupported)?;
            out.push(OrderKeyPlan {
                index,
                class: OrderClass::Record {
                    fields: classes,
                    array: *array,
                },
                descending: key.descending,
                nulls: NullPlacement::pg_default(key.descending),
            });
            continue;
        }
        let class = match body_columns.get(index).ok_or_else(internal_error)? {
            ColumnMeta::Id => cmp_class(None),
            ColumnMeta::AliasedId { .. } => cmp_class(Some(&crate::sql::exec::ALIASED_ID_TYPE)),
            ColumnMeta::Scalar { ty, .. } | ColumnMeta::Computed { ty: Some(ty), .. } => {
                cmp_class(Some(ty))
            }
            ColumnMeta::Computed { ty: None, .. } | ColumnMeta::Record { .. } => None,
        }
        .ok_or_else(unsupported)?;
        out.push(OrderKeyPlan {
            index,
            class: OrderClass::Scalar(class),
            descending: key.descending,
            nulls: NullPlacement::pg_default(key.descending),
        });
    }
    Ok(out)
}

/// 述語評価用に本文のセルを列の宣言型へ合わせる。集計本文は `COUNT` を
/// `Cell::Integer(u64)`＋`BIGINT`、`SUM(id)` 等を `Cell::Integer`＋`NUMERIC` で返すが、
/// 述語アダプタ（`cell_scalar`）は `BIGINT` に符号付き整数、`NUMERIC` に十進数しか
/// 受け付けない。変換できない値は `22003`（黙って NULL にしない）。それ以外のセルは
/// そのまま通す（不整合は `cell_scalar` が `Internal` で拒否する）。
pub(crate) fn normalize_cell<'a>(
    cell: &'a Cell,
    ty: &ColumnType,
) -> Result<Cow<'a, Cell>, SqlSurfaceError> {
    let Cell::Integer(u) = cell else {
        return Ok(Cow::Borrowed(cell));
    };
    let out_of_range = || SqlSurfaceError::numeric_out_of_range("integer value out of range");
    Ok(match ty {
        ColumnType::Integer | ColumnType::BigInt => Cow::Owned(Cell::SignedInteger(
            i64::try_from(*u).map_err(|_| out_of_range())?,
        )),
        ColumnType::Numeric { .. } => Cow::Owned(Cell::Numeric(
            crate::numeric::Decimal::from_parts(i128::from(*u), 0).map_err(|_| out_of_range())?,
        )),
        ColumnType::Real | ColumnType::Double => Cow::Owned(Cell::Float(*u as f64)),
        _ => Cow::Borrowed(cell),
    })
}

/// 1 行を合成スキーマ長の `scanned`（評価できない列〔型なし・`VECTOR`・`ARRAY`・`id` メタ〕と
/// 外側が参照しない列は `None`）へ変換して `f` に渡す。参照しない列は変換しない
/// （`i64::MAX` 超の `COUNT` 等が未参照列にあっても、その列を使わない外側を `22003` で
/// 失敗させない）。疑似列 `id` は合成スキーマの実列（本文が公開する `id` 結果列）としてだけ
/// 参照でき、本文の行 id は述語・式に渡さない。
pub(crate) fn with_scanned<T>(
    types: &[Option<ColumnType>],
    referenced: &[bool],
    row: &ResultRow,
    f: impl FnOnce(&[Option<ScalarRef<'_>>]) -> Result<T, SqlSurfaceError>,
) -> Result<T, SqlSurfaceError> {
    let mut normalized: Vec<Option<Cow<'_, Cell>>> = Vec::with_capacity(types.len());
    for ((cell, ty), referenced) in row.cells.iter().zip(types.iter()).zip(referenced.iter()) {
        normalized.push(match ty {
            Some(ty) if *referenced => Some(normalize_cell(cell, ty)?),
            _ => None,
        });
    }
    let mut scanned: Vec<Option<ScalarRef<'_>>> = vec![None; types.len()];
    for ((slot, cell), ty) in scanned.iter_mut().zip(normalized.iter()).zip(types.iter()) {
        if let (Some(cell), Some(ty)) = (cell, ty) {
            *slot = cell_scalar(cell.as_ref(), ty)?;
        }
    }
    f(&scanned)
}

/// `scanned` が外側 `WHERE`（宣言的フィルタ・`OR` 群・式述語）を満たすか。NULL（UNKNOWN）は
/// 非該当（`sql::scan` と同じ扱い）。`VECTOR` 列は合成スキーマに載せないため embedding は空。
fn where_matches(
    metadata_filters: &[crate::declarative_filter::MetadataFilter],
    or_filters: &[super::where_tree::BoundOrGroup],
    expr_programs: &[super::expr_program::ExprProgram],
    scanned: &[Option<ScalarRef<'_>>],
    scratch: &mut Vec<StackValue>,
) -> Result<bool, SqlSurfaceError> {
    where_matches_for_row(
        metadata_filters,
        or_filters,
        expr_programs,
        scanned,
        0,
        scratch,
    )
}

/// [`where_matches`] の行 `id` 指定版。`ON CONFLICT DO UPDATE ... WHERE`
/// （`sql::upsert_where`、SQL-49 (3)、Issue #1740）が衝突した既存行の `id` を渡して、
/// 外側 `WHERE` と同じ評価規則（NULL は非該当・非 Bool は内部エラー）を共有する
/// （第 2 の評価器を作らない）。
pub(crate) fn where_matches_for_row(
    metadata_filters: &[crate::declarative_filter::MetadataFilter],
    or_filters: &[super::where_tree::BoundOrGroup],
    expr_programs: &[super::expr_program::ExprProgram],
    scanned: &[Option<ScalarRef<'_>>],
    id: u64,
    scratch: &mut Vec<StackValue>,
) -> Result<bool, SqlSurfaceError> {
    if !crate::declarative_filter::matches_all(metadata_filters, scanned) {
        return Ok(false);
    }
    for group in or_filters {
        if !group.matches(scanned, id, &[], 0, scratch)? {
            return Ok(false);
        }
    }
    for program in expr_programs {
        match program.eval(id, &[], scanned, scratch)? {
            ExprValue::Bool(true) => {}
            ExprValue::Bool(false) | ExprValue::Null => return Ok(false),
            _ => {
                return Err(SqlSurfaceError::invalid_input(
                    "WHERE expression did not evaluate to a boolean",
                ))
            }
        }
    }
    Ok(true)
}

/// 本文の実行結果に外側の後処理を適用する。行形の適用順は WHERE → ORDER BY →
/// OFFSET／LIMIT → 射影（PostgreSQL と同じ）。`ORDER BY` は安定ソートで、同値の行は本文の
/// 順序を保つ。列インデックスが行のセル数を超える場合は内部エラー（fail-closed）。
/// 集計形は WHERE → 集計（`HAVING`・`ORDER BY`・`OFFSET`／`LIMIT` を含む）。
pub(crate) fn apply_outer(
    result: QueryResult,
    plan: &OuterPlan,
    group_limits: crate::group_by_limits::GroupByLimits,
) -> Result<QueryResult, SqlSurfaceError> {
    match &plan.kind {
        OuterKind::Rows(rows) => apply_rows(result, rows, &plan.columns, None),
        OuterKind::Aggregate(agg) => apply_aggregate(
            result,
            agg,
            group_limits,
            super::aggregate::MAX_AGGREGATE_RESULT_BYTES,
            false,
        ),
    }
}

/// [`apply_outer`] と同じ後処理を、出力を `max_bytes`（文全体の共有予算の残量）以内に抑えて適用する。
/// 行形は出力行を積むたびに検査して超過分を作らずに `54000`、集計形は集計器の結果上限を縮める。
pub(crate) fn apply_outer_within(
    result: QueryResult,
    plan: &OuterPlan,
    group_limits: crate::group_by_limits::GroupByLimits,
    max_bytes: usize,
) -> Result<QueryResult, SqlSurfaceError> {
    // この後処理で評価する式（`WHERE`・`OR` 群・ウィンドウ・集計）は、途中の所有値も残量で抑える。
    let _limit = LiveByteLimit::enter(Some(max_bytes));
    match &plan.kind {
        OuterKind::Rows(rows) => apply_rows(result, rows, &plan.columns, Some(max_bytes)),
        OuterKind::Aggregate(agg) => apply_aggregate(
            result,
            agg,
            group_limits,
            max_bytes.min(super::aggregate::MAX_AGGREGATE_RESULT_BYTES),
            true,
        ),
    }
}

fn apply_rows(
    result: QueryResult,
    plan: &RowsPlan,
    columns: &[ColumnMeta],
    max_bytes: Option<usize>,
) -> Result<QueryResult, SqlSurfaceError> {
    let mut rows = result.rows;
    // `max_bytes` がある経路の計上量。各領域は確保する前に加える。
    let mut out_bytes = 0usize;
    if plan.scan.has_where {
        let mut scratch: Vec<StackValue> = Vec::new();
        // 絞り込み後の行の置き場（元の行列と同時に持つ）を確保の前に検査する。
        let kept_bytes = rows.len().saturating_mul(std::mem::size_of::<ResultRow>());
        check_within(out_bytes, kept_bytes, max_bytes)?;
        let mut kept = Vec::with_capacity(rows.len());
        // 行配列の分を引いた残量を、述語の式の評価にも適用する。
        let _limit = max_bytes.map(|_| LiveByteLimit::enter(room(max_bytes, kept_bytes)));
        for row in rows {
            // Issue #1952: 協調的中断の確認点（外側 WHERE の行ごと。commit 前の読み取り経路）。
            crate::interrupt::check()?;
            let keep = with_scanned(&plan.scan.types, &plan.scan.referenced, &row, |scanned| {
                where_matches(
                    &plan.scan.bound.metadata_filters,
                    &plan.scan.bound.or_filters,
                    &plan.scan.bound.expr_filter_programs,
                    scanned,
                    &mut scratch,
                )
            })?;
            if keep {
                kept.push(row);
            }
        }
        rows = kept;
    }
    // ウィンドウ値は外側 `WHERE` を通った行を母集合に計算し、行ごとに本文のセルの後ろへ
    // 付ける（並べ替え・切り出しはその後。文全体の `ORDER BY` はウィンドウ計算の後）。
    let windows = plan.scan.bound.windows();
    let body_len = plan.scan.types.len();
    if !windows.is_empty() {
        let window_bytes = rows
            .len()
            .saturating_mul(windows.len())
            .saturating_mul(std::mem::size_of::<Cell>());
        charge_within(&mut out_bytes, window_bytes, max_bytes)?;
        // 状態予算に数えない固定長の作業領域（行番号の並べ替え・パーティションキーの対応表）。
        let partition_columns: usize = windows.iter().map(|w| w.partition_by.len()).sum();
        let work_bytes = rows.len().saturating_mul(
            partition_columns
                .saturating_mul(PARTITION_KEY_SLOT_BYTES)
                .saturating_add(windows.len().saturating_mul(std::mem::size_of::<usize>())),
        );
        charge_within(&mut out_bytes, work_bytes, max_bytes)?;
        let mut evaluator = CellWindowEvaluator::new(windows, &plan.scan.types)?;
        // ウィンドウ状態は残量の内側に収める。
        if let Some(left) = room(max_bytes, out_bytes) {
            evaluator.limit_state(left);
        }
        for row in &rows {
            // Issue #1952: 協調的中断の確認点（ウィンドウ母集合への取り込みの行ごと）。
            crate::interrupt::check()?;
            // 式引数の評価は、保持中の状態を引いた残量で抑える。
            let held = out_bytes.saturating_add(evaluator.state_bytes());
            let _limit = max_bytes.map(|_| LiveByteLimit::enter(room(max_bytes, held)));
            with_scanned(&plan.scan.types, &plan.scan.referenced, row, |scanned| {
                evaluator.push_row(scanned)
            })?;
        }
        let mut values: Vec<_> = evaluator
            .finish()?
            .into_iter()
            .map(Vec::into_iter)
            .collect();
        for row in rows.iter_mut() {
            // Issue #1952: 協調的中断の確認点（ウィンドウ値の付与の行ごと）。
            crate::interrupt::check()?;
            // 値は複製せず移し、行が保持する本文ぶんを計上する。
            row.cells.reserve_exact(values.len());
            for item_values in &mut values {
                let cell = item_values.next().ok_or_else(internal_error)?;
                if max_bytes.is_some() {
                    let payload = super::join::cell_payload_bytes(&cell);
                    charge_within(&mut out_bytes, payload, max_bytes)?;
                }
                row.cells.push(cell);
            }
        }
    }
    match &plan.order {
        // ソートキーは並べ替えの間だけ保持するため、残量の検査だけに使い累計へは残さない。
        RowOrder::Keys => {
            rows = sort_rows_by_keys(rows, &plan.scan, plan.distinct_on, out_bytes, max_bytes)?
        }
        // `DISTINCT ON` の実効キーは必ず `Keys` へ入る。崩れていれば重複排除を落とさず失敗する。
        _ if plan.distinct_on.is_some() => return Err(internal_error()),
        RowOrder::None => {}
        RowOrder::Columns(order) => {
            // 作業領域に加え、並べ替え後の行配列を元の行配列と同時に持つ。
            let work = super::cell_sort::sort_alloc_bytes(rows.len(), order.len())
                .unwrap_or(usize::MAX)
                .saturating_add(rows.len().saturating_mul(std::mem::size_of::<ResultRow>()));
            check_within(out_bytes, work, max_bytes)?;
            rows = sort_rows(rows, order)?
        }
    }
    let out_len = rows.len().saturating_sub(plan.offset).min(plan.limit);
    check_within(
        out_bytes,
        out_len.saturating_mul(std::mem::size_of::<ResultRow>()),
        max_bytes,
    )?;
    let mut out_rows = Vec::with_capacity(out_len);
    let mut expr_bytes = 0usize;
    let mut expr_scratch: Vec<StackValue> = Vec::new();
    for row in rows.into_iter().skip(plan.offset).take(plan.limit) {
        // Issue #1952: 協調的中断の確認点（外側射影の行ごと）。
        crate::interrupt::check()?;
        if max_bytes.is_some() {
            let fixed = plan
                .out
                .len()
                .saturating_mul(std::mem::size_of::<Cell>())
                .saturating_add(std::mem::size_of::<ResultRow>());
            charge_within(&mut out_bytes, fixed, max_bytes)?;
        }
        check_within(
            out_bytes,
            plan.exprs
                .len()
                .saturating_mul(std::mem::size_of::<Option<Cell>>()),
            max_bytes,
        )?;
        let mut expr_cells: Vec<Option<Cell>> = Vec::with_capacity(plan.exprs.len());
        if !plan.exprs.is_empty() {
            with_scanned(&plan.scan.types, &plan.scan.referenced, &row, |scanned| {
                for e in &plan.exprs {
                    let left = room(max_bytes, out_bytes);
                    let value = e
                        .program
                        .eval_within(0, &[], scanned, &mut expr_scratch, left)?;
                    // セル化の上限は、式結果の累計上限と共有予算の残量の小さい方。
                    let arena_left = crate::arena::MAX_ARENA_TOTAL_BYTES.saturating_sub(expr_bytes);
                    let cap = left.map_or(arena_left, |left| arena_left.min(left));
                    // `reg*` の名前はセル化の中で作ってから数えるので、先に余裕を照らす。
                    if matches!(value, super::udf_call::ExprValue::Reg(..)) {
                        check_within(out_bytes, super::window::SMALL_STRING_ROOM, max_bytes)?;
                    }
                    let mut used = 0usize;
                    let cell = crate::sql::scan::computed_value_to_cell(
                        value,
                        e.result_ty.as_ref(),
                        &mut used,
                        cap,
                    )?;
                    expr_bytes = expr_bytes.saturating_add(used);
                    if max_bytes.is_some() {
                        let payload = super::join::cell_payload_bytes(&cell);
                        charge_within(&mut out_bytes, payload, max_bytes)?;
                    }
                    expr_cells.push(Some(cell));
                }
                Ok(())
            })?;
        }
        let mut cells = Vec::with_capacity(plan.out.len());
        for col in &plan.out {
            let index = match col {
                OutCol::Plain(i) => *i,
                OutCol::Window(k) => body_len.checked_add(*k).ok_or_else(internal_error)?,
                // 式の結果は出力列ごとに 1 つなので、複製せず移す。
                OutCol::Expr(k) => {
                    let cell = expr_cells.get_mut(*k).and_then(Option::take);
                    cells.push(cell.ok_or_else(internal_error)?);
                    continue;
                }
            };
            let cell = row.cells.get(index).ok_or_else(internal_error)?;
            if max_bytes.is_some() {
                let payload = super::join::cell_payload_bytes(cell);
                charge_within(&mut out_bytes, payload, max_bytes)?;
            }
            cells.push(cell.clone());
        }
        out_rows.push(ResultRow {
            id: row.id,
            score: row.score,
            cells,
        });
    }
    Ok(QueryResult {
        columns: columns.to_vec(),
        rows: out_rows,
    })
}

/// パーティションキー 1 列あたりの固定長の見積り（正準バイト列と対応表の 1 件分）。
const PARTITION_KEY_SLOT_BYTES: usize = 64;

/// 保持中の量 `held` を引いた残量（`max` が無ければ無制限）。式の評価・ウィンドウ状態へ渡す
/// 上限はすべてここから作り、確保前の検査は [`charge_within`]／[`check_within`] を通す。
fn room(max: Option<usize>, held: usize) -> Option<usize> {
    max.map(|max| max.saturating_sub(held))
}

/// `used` に `add` を加え、`max` を超えるなら `54000`（`max` が無ければ検査しない）。
fn charge_within(used: &mut usize, add: usize, max: Option<usize>) -> Result<(), SqlSurfaceError> {
    *used = used.saturating_add(add);
    if max.is_some_and(|max| *used > max) {
        return Err(SqlSurfaceError::payload_too_large(
            "JOIN exceeds the shared result byte budget",
        ));
    }
    Ok(())
}

/// 一時領域 `add` が `used` と合わせて `max` に収まるかだけを調べる（累計には残さない）。
fn check_within(used: usize, add: usize, max: Option<usize>) -> Result<(), SqlSurfaceError> {
    let mut peak = used;
    charge_within(&mut peak, add, max)
}

/// 集計形の実行。`WHERE` を通過した行を [`super::group_by::GroupedRowAccumulator`] へ流す。
fn apply_aggregate(
    result: QueryResult,
    plan: &AggregatePlan,
    group_limits: crate::group_by_limits::GroupByLimits,
    max_result_bytes: usize,
    shared: bool,
) -> Result<QueryResult, SqlSurfaceError> {
    let mut acc = super::group_by::GroupedRowAccumulator::new(
        &plan.bound,
        &plan.schema,
        max_result_bytes,
        group_limits,
    )?;
    if shared {
        acc.limit_to_shared_budget();
    }
    let mut scratch: Vec<StackValue> = Vec::new();
    for row in &result.rows {
        // Issue #1952: 協調的中断の確認点（集計形の外側取り込みの行ごと）。
        crate::interrupt::check()?;
        // 式の評価は、集計状態を引いた残量で抑える。
        let _limit = shared.then(|| LiveByteLimit::enter(Some(acc.room())));
        with_scanned(&plan.types, &plan.referenced, row, |scanned| {
            if !where_matches(
                &plan.bound.metadata_filters,
                &plan.bound.or_filters,
                &plan.bound.expr_filter_programs,
                scanned,
                &mut scratch,
            )? {
                return Ok(());
            }
            acc.observe(scanned)
        })?;
    }
    acc.finish()
}

/// 行を式キーを含む外側 `ORDER BY`（`ScanPlan::bound.order_by`）で安定ソートする
/// （Issue #1411）。キーの比較値（式キーは行ごとに評価。評価エラー `22012`／`22003` 等は本文の
/// 可視行の値だけから生じ、そのまま fail-closed で返す）は先に所有値へ展開し、比較規約
/// （NULL 位置・降順）は広域取得の式 `ORDER BY` と同じ [`compare_order_key`] を使う。
fn sort_rows_by_keys(
    rows: Vec<ResultRow>,
    scan: &ScanPlan,
    distinct_prefix: Option<usize>,
    mut held_bytes: usize,
    max_bytes: Option<usize>,
) -> Result<Vec<ResultRow>, SqlSurfaceError> {
    let spec: &[BoundOrderKey] = &scan.bound.order_by;
    // 行ごとのキー列・整列用の添字（作業領域込み）・並べ替え用の 2 つの行配列の固定分。
    let fixed = spec
        .len()
        .saturating_mul(std::mem::size_of::<Option<OrderValue>>())
        .saturating_add(std::mem::size_of::<Vec<Option<OrderValue>>>())
        .saturating_add(std::mem::size_of::<usize>().saturating_mul(2))
        .saturating_add(std::mem::size_of::<Option<ResultRow>>())
        .saturating_add(std::mem::size_of::<ResultRow>());
    charge_within(&mut held_bytes, fixed.saturating_mul(rows.len()), max_bytes)?;
    let mut scratch: Vec<StackValue> = Vec::new();
    let mut keys: Vec<Vec<Option<OrderValue>>> = Vec::with_capacity(rows.len());
    for row in &rows {
        // Issue #1952: 協調的中断の確認点（式キー評価の行ごと）。
        crate::interrupt::check()?;
        let k = with_scanned(&scan.types, &scan.referenced, row, |scanned| {
            let mut out: Vec<Option<OrderValue>> = Vec::with_capacity(spec.len());
            for key in spec {
                match key.target {
                    BoundOrderTarget::Expr(i) => {
                        let (_, program) =
                            scan.bound.order_exprs.get(i).ok_or_else(internal_error)?;
                        let left = room(max_bytes, held_bytes);
                        let value = program.eval_within(0, &[], scanned, &mut scratch, left)?;
                        // 文字列キーは所有値なら移し、借用なら複製する前に計上する。jsonb の
                        // キーは原本を持ったまま作るため、原本＋上界を作る前に検査する。
                        match &value {
                            ExprValue::Text(t) => {
                                charge_within(&mut held_bytes, t.len(), max_bytes)?;
                            }
                            ExprValue::Json(t) if key.kind == OrderKind::Jsonb => {
                                let source = match t {
                                    Cow::Owned(s) => s.len(),
                                    Cow::Borrowed(_) => 0,
                                };
                                check_within(
                                    held_bytes,
                                    source
                                        .saturating_add(crate::json::jsonb_sort_key_alloc_bound(t)),
                                    max_bytes,
                                )?;
                            }
                            _ => {}
                        }
                        let order_value =
                            expr_value_into_order_value(value, key.kind, key.collation)?;
                        if let Some(OrderValue::JsonbKey(k)) = &order_value {
                            charge_within(&mut held_bytes, k.capacity(), max_bytes)?;
                        }
                        out.push(order_value);
                    }
                    BoundOrderTarget::Column(_) => {
                        out.push(
                            match extract_order_value_ref(&scan.schema, key, 0, scanned)? {
                                Some(r) => {
                                    // 列の文字列キーは複製になるため、複製の前に計上する。
                                    if let ScalarKeyRef::Bytes(b)
                                    | ScalarKeyRef::Collated { text: b, .. } = &r
                                    {
                                        charge_within(&mut held_bytes, b.len(), max_bytes)?;
                                    }
                                    Some(scalar_key_ref_to_owned(r)?)
                                }
                                None => None,
                            },
                        );
                    }
                    // 本文が公開していない物理キーは束縛前に拒否済み。公開している `id` は
                    // 同名の実列が優先されるため疑似列には解決されない（到達は配線不備のみ）。
                    BoundOrderTarget::Id => return Err(internal_error()),
                }
            }
            Ok(out)
        })?;
        keys.push(k);
    }
    let mut idx: Vec<usize> = (0..rows.len()).collect();
    idx.sort_by(|&a, &b| {
        let (Some(ka), Some(kb)) = (keys.get(a), keys.get(b)) else {
            return Ordering::Equal;
        };
        for (n, key) in spec.iter().enumerate() {
            let va = ka.get(n).and_then(Option::as_ref);
            let vb = kb.get(n).and_then(Option::as_ref);
            let ord = compare_order_key(va, vb, key.descending, key.nulls);
            if ord != Ordering::Equal {
                return ord;
            }
        }
        Ordering::Equal
    });
    // Issue #1952: ソート本体の直後に 1 回確認する（比較関数内では中断しない）。
    crate::interrupt::check()?;
    if let Some(prefix) = distinct_prefix {
        return dedup_by_key_prefix(rows, &idx, &keys, spec, prefix);
    }
    reorder(rows, &idx)
}

/// 整列順 `idx` で先頭 `prefix` キーが等しい連続行の先頭だけを残す（NULL 同士は同じグループ）。
fn dedup_by_key_prefix(
    rows: Vec<ResultRow>,
    idx: &[usize],
    keys: &[Vec<Option<OrderValue>>],
    spec: &[BoundOrderKey],
    prefix: usize,
) -> Result<Vec<ResultRow>, SqlSurfaceError> {
    let spec = spec.get(..prefix).ok_or_else(internal_error)?;
    let mut slots: Vec<Option<ResultRow>> = rows.into_iter().map(Some).collect();
    let mut out: Vec<ResultRow> = Vec::with_capacity(slots.len());
    let mut previous: Option<usize> = None;
    for &i in idx {
        crate::interrupt::check()?;
        let same = match previous {
            Some(p) => {
                let (a, b) = (
                    keys.get(p).ok_or_else(internal_error)?,
                    keys.get(i).ok_or_else(internal_error)?,
                );
                spec.iter().enumerate().all(|(n, key)| {
                    let va = a.get(n).and_then(Option::as_ref);
                    let vb = b.get(n).and_then(Option::as_ref);
                    compare_order_key(va, vb, key.descending, key.nulls) == Ordering::Equal
                })
            }
            None => false,
        };
        if !same {
            previous = Some(i);
            out.push(
                slots
                    .get_mut(i)
                    .and_then(Option::take)
                    .ok_or_else(internal_error)?,
            );
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sql::allowlist::{
        AggregateArg, AggregateFunc, AggregateItem, AggregateSelectItem, Statement, WherePredicate,
    };
    use crate::sql::cell_sort::compare_record_cells;
    use crate::sql::udf_call::{BinOp, Expr};

    // intentional: docs/design/cte.md
    /// 写せない型は、評価する列だけを `0A000` にする。
    #[test]
    fn unmappable_types_are_rejected_only_when_evaluated() {
        for ty in [
            ColumnType::HalfVec(2),
            ColumnType::Int8Vec(2),
            ColumnType::SparseVec(3),
            ColumnType::Oid,
            ColumnType::Reg(crate::oid_value::RegKind::Type),
        ] {
            let types = [Some(ty)];
            let err = reject_unmappable_columns(&types, &[true]).unwrap_err();
            assert_eq!(err.wire_code(), "0A000", "{types:?}");
            assert!(
                reject_unmappable_columns(&types, &[false]).is_ok(),
                "{types:?}"
            );
        }
        assert!(reject_unmappable_columns(&[Some(ColumnType::Text), None], &[true, true]).is_ok());
    }

    fn text_col(name: &str) -> ColumnMeta {
        ColumnMeta::Scalar {
            name: name.to_string(),
            ty: ColumnType::Text,
        }
    }

    fn count_col(name: &str) -> ColumnMeta {
        ColumnMeta::Computed {
            name: name.to_string(),
            ty: Some(ColumnType::BigInt),
        }
    }

    /// `a`（TEXT）・`count`（BIGINT。`COUNT` と同じ `Cell::Integer` で持つ）の 5 行
    /// （`count` は 0..5、`a` は `r0..r4`）。
    fn result() -> QueryResult {
        QueryResult {
            columns: vec![text_col("a"), count_col("count")],
            rows: (0..5)
                .map(|i| ResultRow {
                    id: i,
                    score: 0.0,
                    cells: vec![Cell::Text(format!("r{i}")), Cell::Integer(i)],
                })
                .collect(),
        }
    }

    fn view(
        projection: Projection,
        where_predicates: Vec<WherePredicate>,
        order_by: Vec<ScalarOrderKey>,
        limit: u32,
        offset: u32,
    ) -> ValidatedBufferedView {
        ValidatedBufferedView {
            view_name: "v".to_string(),
            // 後処理の単体テストでは本文を実行しないため、任意の文でよい。
            body: Box::new(Statement::SetSearchMode {
                value: "recall".to_string(),
            }),
            outer: BufferedOuter::Rows(Box::new(BufferedRows {
                projection,
                where_predicates,
                order_by,
                order_keys: Vec::new(),
                window_items: Vec::new(),
                limit,
                limit_explicit: true,
                limit_implicit: false,
                offset,
                distinct_on: None,
                expand: None,
            })),
            column_aliases: Vec::new(),
            origin: crate::sql::allowlist::BufferedOrigin::View,
        }
    }

    fn run(r: QueryResult, v: &ValidatedBufferedView) -> Result<QueryResult, SqlSurfaceError> {
        let plan = plan_outer(&r.columns, v, &UdfRegistry::default())?;
        apply_outer(r, &plan, crate::group_by_limits::GroupByLimits::default())
    }

    /// `count >= n`（整数の比較はパーサーが式述語として生成する）。
    fn count_ge(n: u32) -> WherePredicate {
        WherePredicate::Expression(Expr::Binary {
            op: BinOp::Ge,
            lhs: Box::new(Expr::Ident("count".to_string())),
            rhs: Box::new(Expr::Number(n.to_string())),
        })
    }

    fn key(column: &str, descending: bool) -> ScalarOrderKey {
        ScalarOrderKey {
            column: column.to_string(),
            descending,
        }
    }

    #[test]
    fn dedup_by_key_prefix_merges_signed_zero_and_nan() {
        use crate::sql::order_value::{NullPlacement, OrderValue};
        use crate::sql::parser::{BoundOrderKey, BoundOrderTarget};
        let spec = [BoundOrderKey {
            target: BoundOrderTarget::Id,
            kind: OrderKind::Float,
            descending: false,
            nulls: NullPlacement::Last,
            collation: crate::collation::Collation::DEFAULT,
        }];
        let values = [
            Some(-0.0),
            Some(0.0),
            Some(f64::NAN),
            Some(-f64::NAN),
            None,
            None,
        ];
        let rows: Vec<ResultRow> = (0..values.len() as u64)
            .map(|id| ResultRow {
                id,
                score: 0.0,
                cells: Vec::new(),
            })
            .collect();
        let keys: Vec<Vec<Option<OrderValue>>> = values
            .iter()
            .map(|v| vec![v.map(OrderValue::Float)])
            .collect();
        let idx: Vec<usize> = (0..values.len()).collect();
        let out = dedup_by_key_prefix(rows, &idx, &keys, &spec, 1).expect("dedup");
        assert_eq!(out.iter().map(|r| r.id).collect::<Vec<_>>(), [0, 2, 4]);
    }

    #[test]
    fn slices_offset_and_limit_in_place() {
        let out = run(result(), &view(Projection::All, vec![], vec![], 2, 1)).unwrap();
        assert_eq!(out.rows.len(), 2);
        assert_eq!(out.rows[0].id, 1);
        assert_eq!(out.rows[1].id, 2);
    }

    #[test]
    fn offset_beyond_rows_yields_empty() {
        let out = run(result(), &view(Projection::All, vec![], vec![], 10, 99)).unwrap();
        assert!(out.rows.is_empty());
        assert_eq!(out.columns.len(), 2);
    }

    #[test]
    fn projects_named_columns_in_requested_order() {
        let p = Projection::Columns(vec!["count".to_string(), "a".to_string()]);
        let out = run(result(), &view(p, vec![], vec![], 1, 0)).unwrap();
        assert_eq!(out.rows[0].cells[0], Cell::Integer(0));
        assert_eq!(out.rows[0].cells[1], Cell::Text("r0".to_string()));
    }

    #[test]
    fn unknown_column_is_22000() {
        let p = Projection::Columns(vec!["nope".to_string()]);
        let err = run(result(), &view(p, vec![], vec![], 1, 0)).err().unwrap();
        assert_eq!(err.wire_code(), "42703");
    }

    #[test]
    fn duplicate_body_column_name_is_42702() {
        let mut r = result();
        r.columns.push(text_col("a"));
        for row in &mut r.rows {
            row.cells.push(Cell::Null);
        }
        let p = Projection::Columns(vec!["a".to_string()]);
        let err = run(r, &view(p, vec![], vec![], 1, 0)).err().unwrap();
        assert_eq!(err.wire_code(), "42702");
    }

    /// 外側 WHERE は本文の `LIMIT` の後の行（評価済みセル）を絞り込む。`COUNT` 型の
    /// `Cell::Integer`（`u64`）は `BIGINT` として比較できる（正規化）。
    #[test]
    fn where_filters_evaluated_cells_including_count_integers() {
        let preds = vec![count_ge(3)];
        let out = run(result(), &view(Projection::All, preds, vec![], 10, 0)).unwrap();
        let ids: Vec<u64> = out.rows.iter().map(|r| r.id).collect();
        assert_eq!(ids, vec![3, 4]);
        let preds = vec![WherePredicate::Equality {
            column: "a".to_string(),
            value: "r2".to_string(),
        }];
        let out = run(result(), &view(Projection::All, preds, vec![], 10, 0)).unwrap();
        assert_eq!(out.rows.len(), 1);
        assert_eq!(out.rows[0].id, 2);
    }

    #[test]
    fn where_on_unexposed_or_missing_column_is_22000() {
        // 本文の結果列に無い名前（物理キー `id` を含む）は解決できない。
        for col in ["id", "nope"] {
            let preds = vec![WherePredicate::Equality {
                column: col.to_string(),
                value: "1".to_string(),
            }];
            let err = run(result(), &view(Projection::All, preds, vec![], 10, 0))
                .err()
                .unwrap();
            assert_eq!(err.wire_code(), "42703", "column={col}");
        }
    }

    #[test]
    fn where_on_duplicate_body_column_is_42702() {
        let mut r = result();
        r.columns.push(text_col("a"));
        for row in &mut r.rows {
            row.cells.push(Cell::Null);
        }
        let preds = vec![WherePredicate::Equality {
            column: "a".to_string(),
            value: "r1".to_string(),
        }];
        let err = run(r, &view(Projection::All, preds, vec![], 10, 0))
            .err()
            .unwrap();
        assert_eq!(err.wire_code(), "42702");
    }

    #[test]
    fn where_on_vector_column_is_rejected_not_internal() {
        let mut r = result();
        r.columns.push(ColumnMeta::Scalar {
            name: "emb".to_string(),
            ty: ColumnType::Vector(2),
        });
        for row in &mut r.rows {
            row.cells.push(Cell::Null);
        }
        let preds = vec![WherePredicate::IsNull {
            column: "emb".to_string(),
            negated: false,
        }];
        let err = run(r, &view(Projection::All, preds, vec![], 10, 0))
            .err()
            .unwrap();
        assert_eq!(err.wire_code(), "42703");
    }

    #[test]
    fn integer_overflow_during_normalization_is_22003() {
        let mut r = result();
        if let Some(row) = r.rows.get_mut(0) {
            row.cells[1] = Cell::Integer(u64::MAX);
        }
        let preds = vec![count_ge(0)];
        let err = run(r, &view(Projection::All, preds, vec![], 10, 0))
            .err()
            .unwrap();
        assert_eq!(err.wire_code(), "22003");
    }

    #[test]
    fn unreferenced_overflowing_column_does_not_fail_where() {
        let mut r = result();
        if let Some(row) = r.rows.get_mut(0) {
            row.cells[1] = Cell::Integer(u64::MAX);
        }
        let preds = vec![WherePredicate::Equality {
            column: "a".to_string(),
            value: "r0".to_string(),
        }];
        let out = run(r, &view(Projection::All, preds, vec![], 10, 0)).unwrap();
        assert_eq!(out.rows.len(), 1);
        assert_eq!(out.rows[0].cells[1], Cell::Integer(u64::MAX));
    }

    #[test]
    fn order_by_sorts_stably_and_places_nulls_by_direction() {
        let mut r = result();
        // `count` を 1,1,NULL,0,0 にする（同値の行は本文の順序を保つ）。
        let counts = [Some(1u64), Some(1), None, Some(0), Some(0)];
        for (row, c) in r.rows.iter_mut().zip(counts) {
            row.cells[1] = c.map_or(Cell::Null, Cell::Integer);
        }
        let asc = run(
            r.clone(),
            &view(Projection::All, vec![], vec![key("count", false)], 10, 0),
        )
        .unwrap();
        let ids: Vec<u64> = asc.rows.iter().map(|r| r.id).collect();
        assert_eq!(
            ids,
            vec![3, 4, 0, 1, 2],
            "ASC: NULL last, ties keep body order"
        );
        let desc = run(
            r,
            &view(Projection::All, vec![], vec![key("count", true)], 10, 0),
        )
        .unwrap();
        let ids: Vec<u64> = desc.rows.iter().map(|r| r.id).collect();
        assert_eq!(
            ids,
            vec![2, 0, 1, 3, 4],
            "DESC: NULL first, ties keep body order"
        );
    }

    #[test]
    fn order_by_unknown_or_unexposed_id_is_22000_and_applies_before_limit() {
        for col in ["id", "nope"] {
            let err = run(
                result(),
                &view(Projection::All, vec![], vec![key(col, false)], 10, 0),
            )
            .err()
            .unwrap();
            assert_eq!(err.wire_code(), "42703", "column={col}");
        }
        // ORDER BY は LIMIT の前に適用される。
        let out = run(
            result(),
            &view(Projection::All, vec![], vec![key("a", true)], 2, 0),
        )
        .unwrap();
        let ids: Vec<u64> = out.rows.iter().map(|r| r.id).collect();
        assert_eq!(ids, vec![4, 3]);
    }

    #[test]
    fn order_by_resolves_an_exposed_id_column() {
        let mut r = result();
        r.columns.push(ColumnMeta::Id);
        for (i, row) in r.rows.iter_mut().enumerate() {
            row.cells.push(Cell::Integer(10 - i as u64));
        }
        let out = run(
            r,
            &view(Projection::All, vec![], vec![key("id", false)], 10, 0),
        )
        .unwrap();
        let ids: Vec<u64> = out.rows.iter().map(|r| r.id).collect();
        assert_eq!(ids, vec![4, 3, 2, 1, 0]);
    }

    /// 公開された `id` 結果列の NULL は 0 として評価されない（`id = 0` に一致しない）。
    #[test]
    fn where_on_exposed_id_column_treats_null_as_unknown() {
        let mut r = result();
        r.columns.push(ColumnMeta::Id);
        for (i, row) in r.rows.iter_mut().enumerate() {
            row.cells.push(if i % 2 == 0 {
                Cell::Null
            } else {
                Cell::Integer(i as u64)
            });
        }
        let eq = |n: u32| {
            WherePredicate::Expression(Expr::Binary {
                op: BinOp::Eq,
                lhs: Box::new(Expr::Ident("id".to_string())),
                rhs: Box::new(Expr::Number(n.to_string())),
            })
        };
        let out = run(
            r.clone(),
            &view(Projection::All, vec![eq(0)], vec![], 10, 0),
        )
        .unwrap();
        assert!(out.rows.is_empty());
        let out = run(r, &view(Projection::All, vec![eq(3)], vec![], 10, 0)).unwrap();
        assert_eq!(out.rows.len(), 1);
    }

    /// `i64::MAX` を超える行 id を公開した `id` 結果列でも、外側の `WHERE` は `22003` にならない
    /// （numeric で評価する。Issue #2744）。
    #[test]
    fn where_on_exposed_id_column_accepts_ids_above_i64_max() {
        let huge = i64::MAX as u64 + 7;
        let mut r = result();
        r.columns.push(ColumnMeta::Id);
        for (i, row) in r.rows.iter_mut().enumerate() {
            row.cells.push(if i == 0 {
                Cell::Integer(huge)
            } else {
                Cell::Integer(1)
            });
        }
        let total = r.rows.len();
        let gt = |n: &str| {
            WherePredicate::Expression(Expr::Binary {
                op: BinOp::Gt,
                lhs: Box::new(Expr::Ident("id".to_string())),
                rhs: Box::new(Expr::Number(n.to_string())),
            })
        };
        let out = run(
            r.clone(),
            &view(Projection::All, vec![gt("0")], vec![], 10, 0),
        )
        .unwrap();
        assert_eq!(out.rows.len(), total);
        let out = run(
            r,
            &view(
                Projection::All,
                vec![gt("9223372036854775807")],
                vec![],
                10,
                0,
            ),
        )
        .unwrap();
        assert_eq!(out.rows.len(), 1);
    }

    fn agg_view(
        items: Vec<AggregateSelectItem>,
        where_predicates: Vec<WherePredicate>,
    ) -> ValidatedBufferedView {
        ValidatedBufferedView {
            view_name: "v".to_string(),
            body: Box::new(Statement::SetSearchMode {
                value: "recall".to_string(),
            }),
            outer: BufferedOuter::Aggregate(Box::new(ValidatedAggregate {
                table_name: "v".to_string(),
                items,
                where_predicates,
                group_by: None,
            })),
            column_aliases: Vec::new(),
            origin: crate::sql::allowlist::BufferedOrigin::View,
        }
    }

    fn agg_item(func: AggregateFunc, column: Option<&str>) -> AggregateSelectItem {
        AggregateSelectItem::Aggregate(AggregateItem {
            func,
            arg: match column {
                Some(c) => AggregateArg::Expr(Expr::Ident(c.to_string())),
                None => AggregateArg::Star,
            },
            alias: None,
            distinct: false,
            extra_args: Vec::new(),
            order_by: Vec::new(),
            filter: Vec::new(),
        })
    }

    /// `a` が 10 万バイトの互いに異なる文字列、`count` が 0..2 の 2 行。
    fn wide_result() -> QueryResult {
        let mut r = result();
        r.rows.truncate(2);
        for (row, head) in r.rows.iter_mut().zip(["a", "b"]) {
            row.cells[0] = Cell::Text(head.repeat(100_000));
        }
        r
    }

    fn run_within(v: &ValidatedBufferedView, max: usize) -> Result<QueryResult, SqlSurfaceError> {
        let r = wide_result();
        let plan = plan_outer(&r.columns, v, &UdfRegistry::default())?;
        apply_outer_within(
            r,
            &plan,
            crate::group_by_limits::GroupByLimits::default(),
            max,
        )
    }

    fn assert_boundary(v: &ValidatedBufferedView, rejected: usize, fits: usize) {
        let err = run_within(v, rejected).expect_err("held plus new exceeds the budget");
        assert_eq!(err.wire_code(), "54000");
        run_within(v, fits).expect("fits the budget");
    }

    /// `cap` では `54000`（拒否までの値の複製は `max_copied` 以内）、`fits` では成功する。
    fn assert_copy_boundary(v: &ValidatedBufferedView, cap: usize, max_copied: usize, fits: usize) {
        let _ = crate::sql::expr_program::take_value_copy_probe();
        let err = run_within(v, cap).expect_err("exceeds the budget");
        assert_eq!(err.wire_code(), "54000");
        let copied = crate::sql::expr_program::take_value_copy_probe();
        assert!(
            copied <= max_copied,
            "copied {copied} bytes before rejecting"
        );
        run_within(v, fits).expect("fits the budget");
    }

    /// `func(a)`（`distinct` は `DISTINCT` 指定）。
    fn item_on_a(func: AggregateFunc, distinct: bool) -> AggregateSelectItem {
        let mut item = agg_item(func, Some("a"));
        if let AggregateSelectItem::Aggregate(a) = &mut item {
            a.distinct = distinct;
            if func == AggregateFunc::StringAgg {
                a.extra_args = vec![Expr::String(",".to_string())];
            }
        }
        item
    }

    /// `GROUP BY a` を付けた外側集計。
    fn grouped_by_a(items: Vec<AggregateSelectItem>) -> ValidatedBufferedView {
        let mut all = vec![AggregateSelectItem::GroupKey {
            column: "a".to_string(),
            alias: None,
        }];
        all.extend(items);
        let mut v = agg_view(all, vec![]);
        if let BufferedOuter::Aggregate(agg) = &mut v.outer {
            agg.group_by = Some(crate::sql::allowlist::GroupByClause {
                columns: vec!["a".to_string()],
                key_exprs: Vec::new(),
                grouping_sets: None,
                having: Vec::new(),
                having_exprs: Vec::new(),
                having_aggregates: Vec::new(),
                order_by: Vec::new(),
                limit: None,
                offset: 0,
                with_ties: false,
                distinct_on_keys: 0,
            });
        }
        v
    }

    /// `func(a) OVER (PARTITION BY <partition_by> <frame>)`。
    fn window_on_a(
        func: crate::sql::allowlist::WindowFunc,
        partition_by: Vec<String>,
        frame: Option<crate::sql::allowlist::WindowFrame>,
    ) -> ValidatedBufferedView {
        let mut v = view(
            Projection::Columns(vec!["count".to_string()]),
            vec![],
            vec![],
            10,
            0,
        );
        if let BufferedOuter::Rows(rows) = &mut v.outer {
            rows.window_items = vec![crate::sql::allowlist::WindowSelectItem {
                position: 1,
                func,
                arg: Some(AggregateArg::Expr(Expr::Ident("a".to_string()))),
                offset_args: None,
                partition_by,
                order_by: Vec::new(),
                frame,
                filter: Vec::new(),
                alias: None,
            }];
        }
        v
    }

    /// `ROWS BETWEEN <start> AND CURRENT ROW`。
    fn rows_frame(
        start: crate::sql::allowlist::WindowFrameBound,
    ) -> Option<crate::sql::allowlist::WindowFrame> {
        Some(crate::sql::allowlist::WindowFrame {
            mode: crate::sql::allowlist::WindowFrameMode::Rows,
            start,
            end: crate::sql::allowlist::WindowFrameBound::CurrentRow,
            exclusion: crate::sql::allowlist::WindowFrameExclusion::NoOthers,
        })
    }

    /// `lag(a) OVER ()`。
    fn lag_on_a() -> ValidatedBufferedView {
        let mut v = window_on_a(crate::sql::allowlist::WindowFunc::Lag, vec![], None);
        if let BufferedOuter::Rows(rows) = &mut v.outer {
            for item in &mut rows.window_items {
                item.arg = None;
                item.offset_args = Some(crate::sql::allowlist::WindowOffsetArgs {
                    value: Expr::Ident("a".to_string()),
                    offset: None,
                    default: None,
                });
            }
        }
        v
    }

    /// 収まる最小の上限が `min` の近く（下へ 2 万・上へ 1 万以内）にある。計上が欠けても、
    /// 数えすぎても失敗する。
    fn assert_min_fit(v: &ValidatedBufferedView, min: usize) {
        let err = run_within(v, min - 20_000).expect_err("below the minimum");
        assert_eq!(err.wire_code(), "54000");
        run_within(v, min + 10_000).expect("fits the budget");
    }

    // 母集合への取り込みで各行の `a`（計 20 万バイト）を複製したあと、走査中の極値が複製する。
    #[test]
    fn shared_budget_rejects_window_extremum_copies_before_making_them() {
        use crate::sql::allowlist::{WindowFrameBound, WindowFunc};
        for func in [WindowFunc::Min, WindowFunc::Max] {
            // 最初の値の複製。
            assert_copy_boundary(&window_on_a(func, vec![], None), 250_000, 200_000, 620_000);
        }
        // 置き換えは旧値を持ったまま新値を複製する（2 行目の `max`）。
        let v = window_on_a(WindowFunc::Max, vec![], None);
        assert_copy_boundary(&v, 350_000, 300_000, 620_000);
        // 走査中の値・グループの値・計上済みのセルを持ったまま、行の値を複製する。
        assert_min_fit(&v, 600_000);
        // 累積フレームと、移動するフレーム（行ごとに走査し直す）。
        for start in [
            WindowFrameBound::UnboundedPreceding,
            WindowFrameBound::Preceding(Expr::Number("1".to_string())),
        ] {
            let v = window_on_a(WindowFunc::Max, vec![], rows_frame(start));
            assert_copy_boundary(&v, 250_000, 200_000, 520_000);
            assert_min_fit(&v, 500_000);
        }
        // 置き換えが無くても、走査中の値を持ったまま結果の値を複製する。
        let cumulative = rows_frame(WindowFrameBound::UnboundedPreceding);
        let v = window_on_a(WindowFunc::Min, vec![], cumulative);
        assert_min_fit(&v, 500_000);
    }

    #[test]
    fn shared_budget_rejects_window_partition_keys_before_copying() {
        let v = window_on_a(
            crate::sql::allowlist::WindowFunc::Count,
            vec!["a".to_string()],
            None,
        );
        // 行が持つ区画キーは収まり、件数表へ入れる 2 本目が超える。
        assert_copy_boundary(&v, 150_000, 100_000, 820_000);
        // 確定段で作る区画キーも、作る前に照らす。
        assert_copy_boundary(&v, 750_000, 700_000, 820_000);
        // 件数表に残るキーは計上し続ける。
        assert_min_fit(&v, 800_000);
    }

    #[test]
    fn shared_budget_rejects_window_offset_values_before_copying() {
        let v = lag_on_a();
        assert_copy_boundary(&v, 150_000, 100_000, 320_000);
        // 取り込んだ値を持ったまま、結果の複製を照らす。
        assert_copy_boundary(&v, 250_000, 200_000, 320_000);
        assert_min_fit(&v, 300_000);
    }

    // 遅延しうる式（値の式）を評価する前に、短い固定の文字列の余裕を残量に求める。
    #[test]
    fn shared_budget_keeps_room_for_deferred_strings() {
        let min_fit = |value: Expr| {
            let mut v = lag_on_a();
            if let BufferedOuter::Rows(rows) = &mut v.outer {
                for item in &mut rows.window_items {
                    if let Some(args) = &mut item.offset_args {
                        args.value = value.clone();
                    }
                }
            }
            let (mut low, mut high) = (0usize, 4_000_000usize);
            while high - low > 1 {
                let mid = (low + high) / 2;
                match run_within(&v, mid) {
                    Ok(_) => high = mid,
                    Err(_) => low = mid,
                }
            }
            high
        };
        let column = min_fit(Expr::Ident("count".to_string()));
        let expr = min_fit(Expr::Binary {
            op: crate::sql::udf_call::BinOp::Add,
            lhs: Box::new(Expr::Ident("count".to_string())),
            rhs: Box::new(Expr::Number("0".to_string())),
        });
        // 列の値の形は余裕を求めないので、式の値の形だけ収まる最小の上限が上がる。
        assert!(expr > column + 100, "column {column}, expr {expr}");
    }

    #[test]
    fn shared_budget_rejects_count_distinct_keys_before_copying() {
        let v = agg_view(vec![item_on_a(AggregateFunc::Count, true)], vec![]);
        assert_copy_boundary(&v, 50_000, 0, 250_000);
    }

    #[test]
    fn shared_budget_rejects_group_keys_before_copying() {
        let v = grouped_by_a(vec![agg_item(AggregateFunc::Count, None)]);
        assert_copy_boundary(&v, 50_000, 0, 450_000);
        // キーは収まり、同じ行の `DISTINCT` のキーの複製で超える。
        let v = grouped_by_a(vec![item_on_a(AggregateFunc::Count, true)]);
        assert_copy_boundary(&v, 150_000, 100_000, 650_000);
    }

    #[test]
    fn shared_budget_rejects_min_max_values_before_copying() {
        for func in [AggregateFunc::Min, AggregateFunc::Max] {
            let v = agg_view(vec![item_on_a(func, false)], vec![]);
            assert_copy_boundary(&v, 50_000, 0, 250_000);
        }
        // 置き換えは旧値を持ったまま新値を複製する（2 行目の `max`）。
        let v = agg_view(vec![item_on_a(AggregateFunc::Max, false)], vec![]);
        assert_copy_boundary(&v, 150_000, 100_000, 250_000);
    }

    #[test]
    fn shared_budget_adds_up_copies_made_by_each_item() {
        let items = vec![
            item_on_a(AggregateFunc::Min, false),
            item_on_a(AggregateFunc::Max, false),
        ];
        // 1 項目ぶんは収まるが、同じ行の 2 項目ぶんは超える。
        assert_copy_boundary(&agg_view(items, vec![]), 150_000, 100_000, 450_000);
    }

    // `array_agg`・`string_agg` は SQL からこの外側では束縛段が拒否する。ここでは束縛済みの形を
    // 直接組んで、アキュムレータの検査を固定する。
    #[test]
    fn shared_budget_rejects_array_agg_elements_before_copying() {
        let v = agg_view(vec![item_on_a(AggregateFunc::ArrayAgg, false)], vec![]);
        assert_copy_boundary(&v, 50_000, 0, 450_000);
    }

    #[test]
    fn shared_budget_rejects_string_agg_values_before_copying() {
        let v = agg_view(vec![item_on_a(AggregateFunc::StringAgg, false)], vec![]);
        assert_copy_boundary(&v, 50_000, 0, 650_000);
    }

    #[test]
    fn shared_budget_counts_column_sort_key_copies() {
        let projection = Projection::Columns(vec!["count".to_string()]);
        let mut v = view(projection, vec![], vec![], 10, 0);
        // 列キーと式キーの混在は、キーを所有値へ展開する経路を通る。
        if let BufferedOuter::Rows(rows) = &mut v.outer {
            rows.order_keys = vec![
                crate::sql::allowlist::ScanOrderKey::Column {
                    key: key("a", false),
                    nulls: None,
                },
                crate::sql::allowlist::ScanOrderKey::Expr {
                    expr: Expr::Ident("count".to_string()),
                    descending: false,
                    nulls: None,
                },
            ];
        }
        // 出力は小さいが、ソートキーが 2 行ぶんの文字列を複製する。
        assert_boundary(&v, 150_000, 300_000);
    }

    #[test]
    fn shared_budget_counts_column_projection_copies() {
        let v = view(Projection::All, vec![], vec![], 10, 0);
        assert_boundary(&v, 150_000, 300_000);
    }

    #[test]
    fn shared_budget_bounds_window_state_by_the_remaining_bytes() {
        let projection = Projection::Columns(vec!["count".to_string()]);
        let mut v = view(projection, vec![], vec![], 10, 0);
        // `count(a) OVER ()` は出力が整数でも、状態は各行の `a` を持つ。
        if let BufferedOuter::Rows(rows) = &mut v.outer {
            rows.window_items = vec![crate::sql::allowlist::WindowSelectItem {
                position: 1,
                func: crate::sql::allowlist::WindowFunc::Count,
                arg: Some(AggregateArg::Expr(Expr::Ident("a".to_string()))),
                offset_args: None,
                partition_by: Vec::new(),
                order_by: Vec::new(),
                frame: None,
                filter: Vec::new(),
                alias: None,
            }];
        }
        assert_boundary(&v, 150_000, 400_000);
    }

    #[test]
    fn shared_budget_counts_aggregate_state_with_its_output_copy() {
        let v = agg_view(vec![agg_item(AggregateFunc::Max, Some("a"))], vec![]);
        // 状態の 1 本（10 万）だけなら収まる上限でも、出力への複製を足すと超える。
        assert_boundary(&v, 150_000, 300_000);
    }

    #[test]
    fn shared_budget_checks_distinct_sets_row_by_row() {
        let mut item = agg_item(AggregateFunc::Count, Some("a"));
        if let AggregateSelectItem::Aggregate(a) = &mut item {
            a.distinct = true;
        }
        // 2 行目の `WHERE` は `22012` になる。1 行目の集合の超過を先に返せば `54000`。
        let failing = WherePredicate::Expression(Expr::Binary {
            op: BinOp::Gt,
            lhs: Box::new(Expr::Binary {
                op: BinOp::Div,
                lhs: Box::new(Expr::Number("10".to_string())),
                rhs: Box::new(Expr::Binary {
                    op: BinOp::Sub,
                    lhs: Box::new(Expr::Number("1".to_string())),
                    rhs: Box::new(Expr::Ident("count".to_string())),
                }),
            }),
            rhs: Box::new(Expr::Number("0".to_string())),
        });
        let v = agg_view(vec![item], vec![failing]);
        let err = run_within(&v, 1_000_000).expect_err("second row");
        assert_eq!(err.wire_code(), "22012");
        let err = run_within(&v, 50_000).expect_err("first row");
        assert_eq!(err.wire_code(), "54000");
    }

    #[test]
    fn shared_budget_counts_distinct_sets() {
        let mut item = agg_item(AggregateFunc::Count, Some("a"));
        if let AggregateSelectItem::Aggregate(a) = &mut item {
            a.distinct = true;
        }
        let v = agg_view(vec![item], vec![]);
        assert_boundary(&v, 150_000, 300_000);
    }

    #[test]
    fn aggregate_without_group_by_counts_and_sums_evaluated_cells() {
        let r = result();
        let v = agg_view(
            vec![
                agg_item(AggregateFunc::Count, None),
                agg_item(AggregateFunc::Sum, Some("count")),
            ],
            vec![],
        );
        let out = run(r, &v).unwrap();
        // `count` 列は 0..5（合計 10）。`COUNT` 列の `Cell::Integer(u64)` は BIGINT へ正規化される。
        assert_eq!(
            out.rows[0].cells,
            vec![
                Cell::Integer(5),
                // Issue #2271: `SUM(BIGINT)` は scale 0 の numeric。
                Cell::Numeric(crate::numeric::Decimal::from_parts(10, 0).unwrap())
            ]
        );
        assert_eq!(out.columns.len(), 2);
    }

    #[test]
    fn aggregate_over_zero_rows_yields_one_row() {
        let mut r = result();
        r.rows.clear();
        let v = agg_view(
            vec![
                agg_item(AggregateFunc::Count, None),
                agg_item(AggregateFunc::Max, Some("a")),
            ],
            vec![],
        );
        let out = run(r, &v).unwrap();
        assert_eq!(out.rows.len(), 1);
        assert_eq!(out.rows[0].cells, vec![Cell::Integer(0), Cell::Null]);
    }

    #[test]
    fn aggregate_over_duplicate_body_column_is_42702() {
        let mut r = result();
        r.columns.push(text_col("a"));
        for row in &mut r.rows {
            row.cells.push(Cell::Null);
        }
        let v = agg_view(vec![agg_item(AggregateFunc::Max, Some("a"))], vec![]);
        let err = run(r, &v).err().unwrap();
        assert_eq!(err.wire_code(), "42702");
    }

    #[test]
    fn aggregate_over_unexposed_id_or_unknown_column_is_22000() {
        for col in ["id", "nope"] {
            let v = agg_view(vec![agg_item(AggregateFunc::Count, Some(col))], vec![]);
            let err = run(result(), &v).err().unwrap();
            assert_eq!(err.wire_code(), "42703", "column={col}");
        }
    }

    #[test]
    fn aggregate_sum_overflow_of_count_cells_is_22003() {
        let mut r = result();
        if let Some(row) = r.rows.get_mut(0) {
            row.cells[1] = Cell::Integer(u64::MAX);
        }
        let v = agg_view(vec![agg_item(AggregateFunc::Sum, Some("count"))], vec![]);
        let err = run(r, &v).err().unwrap();
        assert_eq!(err.wire_code(), "22003");
    }

    #[test]
    fn expression_order_key_sorts_stably_and_rejects_unexposed_id() {
        let expr_key = |column: &str, descending: bool| ScanOrderKey::Expr {
            expr: Expr::Call {
                name: "lower".to_string(),
                args: vec![Expr::Ident(column.to_string())],
            },
            descending,
            nulls: None,
        };
        let mk = |keys: Vec<ScanOrderKey>| ValidatedBufferedView {
            view_name: "v".to_string(),
            body: Box::new(Statement::SetSearchMode {
                value: "recall".to_string(),
            }),
            outer: BufferedOuter::Rows(Box::new(BufferedRows {
                projection: Projection::All,
                where_predicates: vec![],
                order_by: vec![],
                order_keys: keys,
                window_items: vec![],
                limit: 10,
                limit_explicit: true,
                limit_implicit: false,
                offset: 0,
                distinct_on: None,
                expand: None,
            })),
            column_aliases: Vec::new(),
            origin: crate::sql::allowlist::BufferedOrigin::View,
        };
        let out = run(result(), &mk(vec![expr_key("a", true)])).unwrap();
        let ids: Vec<u64> = out.rows.iter().map(|r| r.id).collect();
        assert_eq!(ids, vec![4, 3, 2, 1, 0]);
        let err = run(result(), &mk(vec![expr_key("id", false)]))
            .err()
            .unwrap();
        assert_eq!(err.wire_code(), "42703");
    }
    /// `SEARCH` 順序列（SQL-35・Issue #2213）の比較: レコードは先頭フィールドから順に比べ NULL は
    /// 非 NULL より後、配列は要素ごとに比べて共通部分が等しければ短い方が先。
    #[test]
    fn record_cells_compare_like_pg_record_and_array_cmp() {
        let int = vec![CmpClass::Integer];
        let rec = |v: Option<i64>| {
            Cell::Record(vec![match v {
                Some(n) => Cell::SignedInteger(n),
                None => Cell::Null,
            }])
        };
        assert_eq!(
            compare_record_cells(&rec(Some(1)), &rec(Some(2)), &int, false).unwrap(),
            Ordering::Less
        );
        assert_eq!(
            compare_record_cells(&rec(Some(9)), &rec(None), &int, false).unwrap(),
            Ordering::Less
        );
        assert_eq!(
            compare_record_cells(&rec(None), &rec(None), &int, false).unwrap(),
            Ordering::Equal
        );
        let two = vec![CmpClass::Integer, CmpClass::Text];
        let r2 = |n: i64, t: &str| Cell::Record(vec![Cell::SignedInteger(n), Cell::Text(t.into())]);
        assert_eq!(
            compare_record_cells(&r2(1, "b"), &r2(1, "a"), &two, false).unwrap(),
            Ordering::Greater
        );
        let arr = |items: &[i64]| {
            Cell::RecordArray(
                items
                    .iter()
                    .map(|n| vec![Cell::SignedInteger(*n)])
                    .collect(),
            )
        };
        assert_eq!(
            compare_record_cells(&arr(&[1, 2]), &arr(&[1, 2, 0]), &int, true).unwrap(),
            Ordering::Less
        );
        assert_eq!(
            compare_record_cells(&arr(&[1, 3]), &arr(&[1, 2, 9]), &int, true).unwrap(),
            Ordering::Greater
        );
        // 形が計画と食い違えば fail-closed。
        assert!(compare_record_cells(&rec(Some(1)), &arr(&[1]), &int, false).is_err());
        assert!(compare_record_cells(&r2(1, "a"), &r2(1, "a"), &int, false).is_err());
    }

    /// Issue #1952（SQL-71 のポインタ）: 走査を経由せず後段の並べ替え適用だけを呼んでも、
    /// 期限切れなら確認点で `57014` になり、期限が先なら並べ替え結果は変わらない。
    #[test]
    fn reorder_checks_the_statement_deadline_per_row() {
        use crate::interrupt::{DeadlineScope, StatementDeadline};
        use std::time::{Duration, Instant};
        let rows = || -> Vec<ResultRow> {
            (0..3u64)
                .map(|id| ResultRow {
                    id,
                    score: 0.0,
                    cells: Vec::new(),
                })
                .collect()
        };
        {
            let _scope = DeadlineScope::install(StatementDeadline::at(Instant::now()));
            let err = reorder(rows(), &[2, 1, 0]).expect_err("expired deadline");
            assert_eq!(err.wire_code(), "57014");
        }
        let _scope = DeadlineScope::install(StatementDeadline::after(
            Instant::now(),
            Duration::from_secs(3600),
        ));
        let sorted = reorder(rows(), &[2, 1, 0]).expect("far deadline");
        assert_eq!(
            sorted.iter().map(|r| r.id).collect::<Vec<_>>(),
            vec![2, 1, 0]
        );
    }
}
