//! `FROM` つき `SELECT` の投影位置にある `nextval`・`currval` の分割と合流（Issue #4280）。
//!
//! 役割: 最上位の単一表走査（[`ValidatedScan`]）の投影から採番項目を抜き取り、残りの走査と、行ごとに
//! 評価する定数式（[`ValidatedConstSelect`]）へ分ける。結果は元の SELECT リスト上の位置へ合流する。
//! 採番項目が参照する列は隠し列として残りの走査の投影の末尾へ足し、行ごとに型付きリテラルへ置き換える。
//! `ORDER BY` が採番項目を参照する文は、全行を走査順に採番した後でここが並べ替える（[`PostSort`]）。
//! 共有の束縛器は変えず、非対応の併用は採番前に固定文言の `0A000` で拒否する（fail-closed）。
//! 評価順は行優先・項目の左から右。エラー文言に名前・値を含めない。

use crate::catalog::{ColumnType, TableSchema};
use crate::plpgsql::host::PlScalar;
use crate::sql::allowlist::{
    ConstSelectItem, Projection, ScanOrderKey, SelectItem, SqlSurfaceError, ValidatedConstSelect,
    ValidatedScan,
};
use crate::sql::cast::{self, CastType};
use crate::sql::cell_sort::{order_val, sort_rows, OrderClass, OrderKeyPlan};
use crate::sql::const_select::expr_any;
use crate::sql::exec::{Cell, ColumnMeta, QueryResult, ResultRow};
use crate::sql::join::values::{cmp_class, compare_order, CmpClass};
use crate::sql::order_value::NullPlacement;
use crate::sql::routine_fold::{elide_constant_null_calls, literal_of, FoldMode, Folder, Position};
use crate::sql::udf_call::{
    is_non_constant_schema_fn_call, schema_fn_unsupported, Expr, UdfRegistry,
};

/// 分割の結果。
pub(crate) struct SequenceScanPlan {
    /// 採番項目を除いた走査。
    pub(crate) remaining: ValidatedScan,
    /// 採番項目だけの定数式（事前検証と列メタの導出用）。
    pub(crate) items: ValidatedConstSelect,
    /// 行ごとに評価する定数式。`items` から、定数の NULL により呼ばれない採番を除いたもの。
    pub(crate) row_items: ValidatedConstSelect,
    /// 採番項目の元の SELECT リスト上の位置（昇順）。
    pub(crate) positions: Vec<usize>,
    /// 採番したうえで結果の先頭から捨てる行数（`OFFSET`。PG は読み飛ばした行も消費する）。
    pub(crate) skip: usize,
    /// `LIMIT + OFFSET` が結果行数上限を超え、内部の取得件数を上限へ丸めたか。
    /// 真のとき実行段は、走査結果が上限に達していたら採番前に `54000` で拒否する。
    pub(crate) fetch_clamped: bool,
    /// 採番項目が参照する列。`remaining` の投影の末尾にこの順で足してある。
    pub(crate) hidden: Vec<String>,
    /// 並べ替えだけに使う列の数。`remaining` の投影で [`Self::hidden`] の後ろに続く。
    pub(crate) sort_hidden: usize,
    /// `ORDER BY` が採番項目を参照する文の、採番後の並べ替え。
    pub(crate) post_sort: Option<PostSort>,
    /// `WITH TIES`（並べ替えが走査側の文）。実行段は `remaining` で返る行数 R を得てから、
    /// R + 1 行を読み直して採番する（PostgreSQL は次の行も評価する）。R が結果行数上限に達したときは
    /// 次の行の有無だけを確かめ、無ければ R 行を採番し、あれば採番前に `54000`。
    pub(crate) ties: bool,
}

/// 採番した後の並べ替え 1 キー（結果列の位置・降順・NULL 位置）。
type SortColumn = (usize, bool, NullPlacement);

/// 採番した後に適用する `ORDER BY`・`OFFSET`・`LIMIT`・`WITH TIES`。
pub(crate) struct PostSort {
    keys: Vec<SortColumn>,
    /// `keys` と同じ順の、各キーの式が参照する列名（照合の検査用）。
    key_columns: Vec<Vec<String>>,
    offset: usize,
    limit: Option<usize>,
    with_ties: bool,
}

impl PostSort {
    /// 結果列 `columns`（隠し列を含む）に対する比較計画。比較できない型のキーと、バイト順でない照合の
    /// 列を参照しうる文字列キーは `0A000`。式に明示した非バイト順の `COLLATE` は束縛器が先に拒否する。
    pub(crate) fn order_plan(
        &self,
        columns: &[ColumnMeta],
        schema: &TableSchema,
    ) -> Result<Vec<OrderKeyPlan>, SqlSurfaceError> {
        let non_byte =
            |c: &crate::catalog::ColumnDef| c.collation.is_some_and(|coll| !coll.is_byte_order());
        let table_collated = schema.columns.iter().any(non_byte);
        // 表に無い名前は対応する列を確定できないため、照合の列を持つ表では閉じる（疑似列 `id` を除く）。
        let collated = |name: &String| match schema.columns.iter().find(|c| &c.name == name) {
            Some(column) => non_byte(column),
            None => table_collated && name != "id",
        };
        self.keys
            .iter()
            .zip(&self.key_columns)
            .map(|(&(index, descending, nulls), names)| {
                let ty = match columns.get(index).ok_or_else(mismatch)? {
                    ColumnMeta::Id | ColumnMeta::AliasedId { .. } => None,
                    ColumnMeta::Scalar { ty, .. } => Some(ty),
                    ColumnMeta::Computed { ty: Some(ty), .. } => Some(ty),
                    ColumnMeta::Computed { ty: None, .. } | ColumnMeta::Record { .. } => {
                        return Err(unsupported())
                    }
                };
                let class = cmp_class(ty).ok_or_else(unsupported)?;
                if matches!(class, CmpClass::Text) && names.iter().any(collated) {
                    return Err(unsupported());
                }
                Ok(OrderKeyPlan {
                    index,
                    class: OrderClass::Scalar(class),
                    descending,
                    nulls,
                })
            })
            .collect()
    }

    /// 2 行のキーがすべて等しいか。
    fn tied(order: &[OrderKeyPlan], a: &ResultRow, b: &ResultRow) -> Result<bool, SqlSurfaceError> {
        for key in order {
            let OrderClass::Scalar(class) = &key.class else {
                return Err(mismatch());
            };
            let x = order_val(a.cells.get(key.index).ok_or_else(mismatch)?, class)?;
            let y = order_val(b.cells.get(key.index).ok_or_else(mismatch)?, class)?;
            if compare_order(x.as_ref(), y.as_ref(), key.descending, key.nulls)
                != std::cmp::Ordering::Equal
            {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// 走査 `total` 行に `OFFSET`・`LIMIT` を適用したときに返る行数の上界（`WITH TIES` は全行）。
    pub(crate) fn returned_upper_bound(&self, total: usize) -> usize {
        let rest = total.saturating_sub(self.offset);
        match self.limit {
            Some(limit) if !self.with_ties => limit.min(rest),
            _ => rest,
        }
    }

    pub(crate) fn apply(
        &self,
        mut result: QueryResult,
        order: &[OrderKeyPlan],
    ) -> Result<QueryResult, SqlSurfaceError> {
        let mut rows = sort_rows(std::mem::take(&mut result.rows), order)?;
        rows.drain(..self.offset.min(rows.len()));
        if let Some(limit) = self.limit {
            let mut keep = limit.min(rows.len());
            if self.with_ties {
                if let Some(last) = keep.checked_sub(1).and_then(|i| rows.get(i)) {
                    for row in rows.iter().skip(keep) {
                        if !Self::tied(order, last, row)? {
                            break;
                        }
                        keep = keep.saturating_add(1);
                    }
                }
            }
            rows.truncate(keep);
        }
        result.rows = rows;
        Ok(result)
    }
}

/// `ORDER BY` キーの指すもの。
enum KeyRef {
    /// SELECT リストの項目（元の位置）。
    Item(usize),
    /// 出力に無い列。
    Column(String),
    /// 上記以外（採番を含まない式キー等）。
    Other,
}

/// 出力列名と、同じ対象かの比較に使う式。
fn output_of(item: &SelectItem) -> (String, Expr) {
    match item {
        SelectItem::Column(name) => (name.clone(), Expr::Ident(name.clone())),
        SelectItem::Expr { expr, alias } => (
            alias
                .clone()
                .unwrap_or_else(|| crate::sql::parser::default_expr_alias(expr)),
            expr.clone(),
        ),
    }
}

/// `ORDER BY` の各キーを (指すもの, 降順, NULL 位置) へ解決する。
fn resolve_keys(v: &ValidatedScan) -> Vec<(KeyRef, bool, NullPlacement)> {
    let outputs: Vec<(String, Expr)> = items_of(v).iter().map(output_of).collect();
    let by_name = |name: &str| {
        let mut found = outputs.iter().enumerate().filter(|(_, (n, _))| n == name);
        match found.next() {
            Some((i, (_, expr))) if found.all(|(_, (_, e))| e == expr) => KeyRef::Item(i),
            Some(_) => KeyRef::Other,
            None => KeyRef::Column(name.to_string()),
        }
    };
    let placed = |nulls: Option<NullPlacement>, descending: bool| {
        nulls.unwrap_or(NullPlacement::pg_default(descending))
    };
    if v.order_keys.is_empty() {
        return v
            .order_by
            .iter()
            .map(|k| (by_name(&k.column), k.descending, placed(None, k.descending)))
            .collect();
    }
    v.order_keys
        .iter()
        .map(|key| match key {
            ScanOrderKey::Column { key, nulls } => (
                by_name(&key.column),
                key.descending,
                placed(*nulls, key.descending),
            ),
            ScanOrderKey::Ordinal {
                position,
                descending,
                nulls,
            } => {
                let item = usize::try_from(*position)
                    .ok()
                    .and_then(|p| p.checked_sub(1))
                    .filter(|&p| p < outputs.len())
                    .map_or(KeyRef::Other, KeyRef::Item);
                (item, *descending, placed(*nulls, *descending))
            }
            ScanOrderKey::Expr {
                expr,
                descending,
                nulls,
            } => {
                let item = outputs
                    .iter()
                    .position(|(_, e)| e == expr)
                    .map_or(KeyRef::Other, KeyRef::Item);
                (item, *descending, placed(*nulls, *descending))
            }
        })
        .collect()
}

/// 隠し列 1 つの型。
pub(crate) struct HiddenColumn {
    name: String,
    ty: ColumnType,
    cast: CastType,
}

/// 識別子が列参照か（採番名の内部キー・キーワード形の値を除く）。
fn is_column_name(name: &str) -> bool {
    !name.starts_with('#')
        && !["null", "true", "false", "current_schema"]
            .iter()
            .any(|k| name.eq_ignore_ascii_case(k))
}

/// `expr` の列参照を `lookup` の式へ置き換える。
fn substitute(
    expr: &Expr,
    registry: &UdfRegistry,
    lookup: &mut dyn FnMut(&str) -> Option<Expr>,
) -> Result<Expr, SqlSurfaceError> {
    let mut only_columns = |n: &str| if is_column_name(n) { lookup(n) } else { None };
    Folder::new(registry, FoldMode::Substitute(&mut only_columns)).fold(expr, Position::Always)
}

/// `expr` が参照する列名。
fn referenced_columns(expr: &Expr, registry: &UdfRegistry) -> Result<Vec<String>, SqlSurfaceError> {
    let mut names = Vec::new();
    substitute(expr, registry, &mut |n| {
        names.push(n.to_string());
        None
    })?;
    Ok(names)
}

impl SequenceScanPlan {
    /// 隠し列の型。表に無い名前（疑似列 `id` を含む）があれば `None`。
    /// 型付きリテラルへ戻せない型と、バイト順でない照合の列（リテラルは照合を持たない）は `0A000`。
    pub(crate) fn hidden_columns(
        &self,
        schema: &TableSchema,
    ) -> Result<Option<Vec<HiddenColumn>>, SqlSurfaceError> {
        let mut out = Vec::with_capacity(self.hidden.len());
        for name in &self.hidden {
            let Some(column) = schema.columns.iter().find(|c| &c.name == name) else {
                return Ok(None);
            };
            if column.collation.is_some_and(|c| !c.is_byte_order()) {
                return Err(unsupported());
            }
            let cast = match cast::cast_type_of_column(&column.ty) {
                Some(c) if !matches!(c, CastType::Array(_)) => c,
                _ => return Err(unsupported()),
            };
            out.push(HiddenColumn {
                name: name.clone(),
                ty: column.ty.clone(),
                cast,
            });
        }
        Ok(Some(out))
    }

    /// `base`（`items` か `row_items`）の列参照を行の値（`cells` は `columns` と同じ順。`None` は
    /// 型付き NULL）へ置き換えた採番項目。
    pub(crate) fn items_for_row(
        &self,
        base: &ValidatedConstSelect,
        registry: &UdfRegistry,
        columns: &[HiddenColumn],
        cells: Option<&[Cell]>,
    ) -> Result<ValidatedConstSelect, SqlSurfaceError> {
        let mut literals = Vec::with_capacity(columns.len());
        for (i, column) in columns.iter().enumerate() {
            let cell = match cells {
                Some(cells) => cells.get(i).cloned().ok_or_else(mismatch)?,
                None => Cell::Null,
            };
            literals.push(literal_of(
                PlScalar::new(cell, column.ty.clone()),
                &column.cast,
            )?);
        }
        let mut items = base.clone();
        for item in &mut items.items {
            item.expr = substitute(&item.expr, registry, &mut |n| {
                columns
                    .iter()
                    .position(|c| c.name == n)
                    .and_then(|i| literals.get(i).cloned())
            })?;
        }
        Ok(items)
    }
}

fn mismatch() -> SqlSurfaceError {
    SqlSurfaceError::Internal {
        detail: "sequence select merge mismatch".to_string(),
    }
}

/// 式が (`nextval`／`currval` を含むか, ルーチンを含むか, `nextval` を含むか)。
fn detect(expr: &Expr, registry: &UdfRegistry) -> (bool, bool, bool) {
    let mut f = Folder::new(registry, FoldMode::Detect);
    // `Detect` は式木を変えず、拒否もしない。
    let _ = f.fold(expr, Position::Always);
    (f.found_sequence(), f.found(), f.found_nextval())
}

fn items_of(v: &ValidatedScan) -> &[SelectItem] {
    match v.projection() {
        Projection::Items(items) => items,
        _ => &[],
    }
}

/// 投影に `nextval`／`currval` を含む走査か。
pub(crate) fn scan_calls_sequence(v: &ValidatedScan, registry: &UdfRegistry) -> bool {
    items_of(v).iter().any(|i| match i {
        SelectItem::Expr { expr, .. } => detect(expr, registry).0,
        SelectItem::Column(_) => false,
    })
}

/// 投影に `nextval`（採番する側）を含むか。`currval` だけなら偽（PL/pgSQL 本体の書き込みゲート用）。
pub(crate) fn scan_calls_nextval(v: &ValidatedScan, registry: &UdfRegistry) -> bool {
    items_of(v).iter().any(|i| match i {
        SelectItem::Expr { expr, .. } => detect(expr, registry).2,
        SelectItem::Column(_) => false,
    })
}

pub(crate) fn unsupported() -> SqlSurfaceError {
    SqlSurfaceError::feature_not_supported(
        "this form of nextval or currval in a FROM query is not supported; they are limited to select-list items of a single-table query",
    )
}

/// 採番項目を抜き取って走査と定数式に分ける。
/// - 前提: [`scan_calls_sequence`] が真
/// - エラー: 非対応の併用・集計などの定数化できない項目・ルーチンを含む項目・`current_schemas` の
///   引数が定数でない項目は `0A000`（採番前）
pub(crate) fn split(
    v: &ValidatedScan,
    registry: &UdfRegistry,
    limits: &crate::result_limits::ResultLimits,
) -> Result<SequenceScanPlan, SqlSurfaceError> {
    if !v.window_items.is_empty() || v.distinct_on.is_some() || v.has_value_subqueries() {
        return Err(unsupported());
    }
    let mut seq_items = Vec::new();
    let mut positions = Vec::new();
    let mut rest: Vec<SelectItem> = Vec::new();
    let mut hidden: Vec<String> = Vec::new();
    for (idx, item) in items_of(v).iter().enumerate() {
        match item {
            SelectItem::Expr { expr, alias } if detect(expr, registry).0 => {
                if detect(expr, registry).1 {
                    return Err(unsupported());
                }
                // 列参照は行ごとに定数へ置き換わるため、束縛器の定数限定は置き換え前に確かめる。
                if expr_any(expr, &is_non_constant_schema_fn_call) {
                    return Err(schema_fn_unsupported());
                }
                let constant = substitute(expr, registry, &mut |n| {
                    if !hidden.iter().any(|h| h == n) {
                        hidden.push(n.to_string());
                    }
                    Some(Expr::Null)
                })?;
                if crate::sql::const_select::reject_non_constant(&constant).is_err() {
                    return Err(unsupported());
                }
                seq_items.push(ConstSelectItem {
                    expr: expr.clone(),
                    // 列名は置き換え前の式から決める。
                    alias: Some(
                        alias
                            .clone()
                            .unwrap_or_else(|| crate::sql::parser::default_expr_alias(expr)),
                    ),
                    aggregate: None,
                });
                positions.push(idx);
            }
            other => rest.push(other.clone()),
        }
    }
    if seq_items.is_empty() {
        return Err(unsupported());
    }
    let resolved = resolve_keys(v);
    // 修飾付きのキーは入力列を指すが、解決は修飾なしの名前で行う。採番項目の出力名と重なる形は拒否する。
    let mut qualified = v
        .qualified_order_names
        .iter()
        .chain(&v.qualified_order_expr_names);
    if qualified.any(|q| {
        seq_items
            .iter()
            .any(|i| i.alias.as_deref() == Some(q.as_str()))
    }) {
        return Err(unsupported());
    }
    let presort = resolved
        .iter()
        .any(|(k, _, _)| matches!(k, KeyRef::Item(i) if positions.contains(i)));
    let mut sort_columns: Vec<String> = Vec::new();
    let mut sort_keys: Vec<SortColumn> = Vec::new();
    let mut key_columns: Vec<Vec<String>> = Vec::new();
    let new_keys = if presort {
        // 採番項目が複数ある文と、ビューの列別名を書き換えたキーは対応しない。
        if seq_items.len() != 1 || !v.physical_order_keys.is_empty() {
            return Err(unsupported());
        }
        // 並べ替えをここで行う文では、修飾付きのキーが別の式の出力名と重なる形も拒否する。
        if items_of(v).iter().map(output_of).any(|(name, expr)| {
            (v.qualified_order_names.contains(&name)
                || v.qualified_order_expr_names.contains(&name))
                && expr != Expr::Ident(name)
        }) {
            return Err(unsupported());
        }
        let outputs = items_of(v).len().saturating_add(hidden.len());
        for (key, descending, nulls) in resolved {
            let column = match key {
                KeyRef::Item(i) => {
                    let (_, expr) = items_of(v).get(i).map(output_of).ok_or_else(mismatch)?;
                    key_columns.push(referenced_columns(&expr, registry)?);
                    i
                }
                KeyRef::Column(name) if name != "nextval" && name != "currval" => {
                    key_columns.push(vec![name.clone()]);
                    sort_columns.push(name);
                    outputs.saturating_add(sort_columns.len() - 1)
                }
                KeyRef::Column(_) | KeyRef::Other => return Err(unsupported()),
            };
            sort_keys.push((column, descending, nulls));
        }
        None
    } else {
        remap_order_keys(v, registry, &seq_items, &positions)?
    };
    rest.extend(hidden.iter().enumerate().map(|(i, name)| SelectItem::Expr {
        expr: Expr::Ident(name.clone()),
        alias: Some(format!("#h{i}")),
    }));
    rest.extend(
        sort_columns
            .iter()
            .enumerate()
            .map(|(i, name)| SelectItem::Expr {
                expr: Expr::Ident(name.clone()),
                alias: Some(format!("#s{i}")),
            }),
    );
    let projection = if rest.iter().all(|i| matches!(i, SelectItem::Column(_))) {
        Projection::Columns(
            rest.into_iter()
                .filter_map(|i| match i {
                    SelectItem::Column(n) => Some(n),
                    SelectItem::Expr { .. } => None,
                })
                .collect(),
        )
    } else {
        Projection::Items(rest)
    };
    let mut remaining = v.clone();
    remaining.projection = projection;
    // 採番項目を抜いた分だけ、後ろの項目の位置を詰める。
    remaining.unaliased_case_items = v
        .unaliased_case_items
        .iter()
        .filter(|p| !positions.contains(p))
        .map(|p| p - positions.iter().filter(|q| *q < p).count())
        .collect();
    if let Some(keys) = new_keys {
        remaining.order_keys = keys;
    }
    let mut skip = 0usize;
    let mut fetch_clamped = false;
    // 組み替え前の LIMIT・OFFSET を通常の走査と同じ範囲検証へ通し、不正入力は採番前に拒否する。
    let limit = if v.limit_implicit {
        None
    } else {
        Some(crate::sql::parser::validate_search_limit_with(
            v.limit, limits,
        )?)
    };
    let offset = crate::sql::parser::validate_search_offset(v.offset)?;
    let mut post_sort = None;
    let mut ties = false;
    if presort {
        // 全行を走査順に読み、採番した後で並べ替える。超過は採番前に `54000`。
        remaining.order_by = Vec::new();
        remaining.order_keys = Vec::new();
        remaining.with_ties = false;
        remaining.offset = 0;
        remaining.limit = u32::MAX;
        remaining.limit_implicit = true;
        post_sort = Some(PostSort {
            keys: sort_keys,
            key_columns,
            offset,
            limit,
            with_ties: v.with_ties,
        });
    } else if v.with_ties {
        ties = true;
        skip = offset;
        remaining.offset = 0;
        let cap = limits.max_result_rows();
        let limit = limit.ok_or_else(unsupported)?;
        let fetch = limit.checked_add(offset).ok_or_else(unsupported)?;
        fetch_clamped = fetch > cap;
        remaining.limit = u32::try_from(fetch.min(cap)).map_err(|_| unsupported())?;
    } else if offset != 0 {
        skip = offset;
        remaining.offset = 0;
        if let Some(limit) = limit {
            // 読み飛ばしを含む内部の取得件数は利用者向けの LIMIT 範囲と分け、上限へ丸める。
            let cap = limits.max_result_rows();
            let fetch = limit.checked_add(offset).ok_or_else(unsupported)?;
            fetch_clamped = fetch > cap;
            remaining.limit = u32::try_from(fetch.min(cap)).map_err(|_| unsupported())?;
        }
    }
    let items = ValidatedConstSelect {
        items: seq_items,
        where_clause: None,
        having: None,
        limit: None,
        offset: None,
        hidden_keys: Vec::new(),
    };
    let mut row_items = items.clone();
    for item in &mut row_items.items {
        item.expr = elide_constant_null_calls(&item.expr, registry)?;
    }
    Ok(SequenceScanPlan {
        remaining,
        items,
        row_items,
        positions,
        skip,
        fetch_clamped,
        hidden,
        sort_hidden: sort_columns.len(),
        post_sort,
        ties,
    })
}

/// 採番項目を参照する `ORDER BY` キーを拒否し、序数キーを採番項目除去後の位置へ付け替える。
/// 序数キーを含むときだけ `Some(新しい order_keys)` を返す。
fn remap_order_keys(
    v: &ValidatedScan,
    registry: &UdfRegistry,
    seq_items: &[ConstSelectItem],
    positions: &[usize],
) -> Result<Option<Vec<ScanOrderKey>>, SqlSurfaceError> {
    let refs_seq_name = |name: &str| {
        name == "nextval"
            || name == "currval"
            || seq_items.iter().any(|i| i.alias.as_deref() == Some(name))
    };
    for k in &v.order_by {
        if refs_seq_name(&k.column) {
            return Err(unsupported());
        }
    }
    let mut out = Vec::with_capacity(v.order_keys.len());
    let mut changed = false;
    for key in &v.order_keys {
        match key {
            ScanOrderKey::Column { key: k, .. } if refs_seq_name(&k.column) => {
                return Err(unsupported());
            }
            ScanOrderKey::Expr { expr, .. } if detect(expr, registry).0 => {
                return Err(unsupported());
            }
            ScanOrderKey::Ordinal {
                position,
                descending,
                nulls,
            } => {
                let idx = usize::try_from(*position)
                    .ok()
                    .and_then(|p| p.checked_sub(1))
                    .ok_or_else(unsupported)?;
                if positions.contains(&idx) || idx >= items_of(v).len() {
                    return Err(unsupported());
                }
                let before = positions.iter().filter(|&&p| p < idx).count();
                let new_pos = i64::try_from(idx - before + 1).map_err(|_| unsupported())?;
                changed = true;
                out.push(ScanOrderKey::Ordinal {
                    position: new_pos,
                    descending: *descending,
                    nulls: *nulls,
                });
            }
            other => out.push(other.clone()),
        }
    }
    Ok(changed.then_some(out))
}

fn too_large() -> SqlSurfaceError {
    SqlSurfaceError::Internal {
        detail: "sequence select result is too large".to_string(),
    }
}

/// 採番項目 1 行分のセル `cells` を累計 `total` へ加え、既存の結果バイト上限（`MAX_ARENA_TOTAL_BYTES`）を
/// 超えるなら確保前に拒否する。呼び出し元は `execute_scan_with_sequences` の行ループ（保持前に 1 行ごと）と
/// [`merge`]（最終確認）。上限超過・加算の桁あふれは fail-closed で `Internal`。
pub(crate) fn charge_row(total: usize, cells: &[Cell]) -> Result<usize, SqlSurfaceError> {
    let mut total = total;
    for c in cells {
        let b = std::mem::size_of::<Cell>()
            .checked_add(crate::sql::cursor::estimate_cell_value_bytes(c))
            .ok_or_else(too_large)?;
        total = total.checked_add(b).ok_or_else(too_large)?;
    }
    if total > crate::arena::MAX_ARENA_TOTAL_BYTES {
        return Err(too_large());
    }
    Ok(total)
}

/// 採番項目が参照する整数値が、式評価器の正確に扱える範囲（|v| < 2^53）にあることを確かめる。
/// 隠し列は末尾の `hidden_total` 個で、先頭の `referenced` 個が参照列。超えれば `22003`。
pub(crate) fn check_hidden_values(
    result: &QueryResult,
    hidden_total: usize,
    referenced: usize,
) -> Result<(), SqlSurfaceError> {
    for row in &result.rows {
        let start = row.cells.len().saturating_sub(hidden_total);
        let too_large = row.cells.iter().skip(start).take(referenced).any(|c| {
            matches!(c, Cell::SignedInteger(v)
                if crate::sql::const_expr::int_magnitude_beyond_fold_range(v.unsigned_abs()))
        });
        if too_large {
            return Err(SqlSurfaceError::numeric_out_of_range(
                "integer value exceeds the range this engine can evaluate exactly",
            ));
        }
    }
    Ok(())
}

/// 走査結果の末尾の隠し列 `n` 個を取り除く。
pub(crate) fn strip_hidden(result: &mut QueryResult, n: usize) {
    let keep = result.columns.len().saturating_sub(n);
    result.columns.truncate(keep);
    for row in &mut result.rows {
        row.cells.truncate(keep);
    }
}

/// 採番項目の列メタと行ごとのセルを、`positions` の位置へ挿入して合流する。
/// - 前提: `per_row` は `result.rows` と同じ行数で、各行は `metas` と同じ件数
/// - エラー: 件数・位置の不整合は `Internal`、バイト上限超過は確保前に拒否
pub(crate) fn merge(
    mut result: QueryResult,
    metas: Vec<ColumnMeta>,
    per_row: Vec<Vec<Cell>>,
    positions: &[usize],
) -> Result<QueryResult, SqlSurfaceError> {
    if per_row.len() != result.rows.len()
        || metas.len() != positions.len()
        || per_row.iter().any(|r| r.len() != positions.len())
    {
        return Err(mismatch());
    }
    let mut total = crate::sql::cursor::estimate_result_value_bytes(&result);
    for cells in &per_row {
        total = charge_row(total, cells)?;
    }
    for (meta, &pos) in metas.into_iter().zip(positions) {
        if pos > result.columns.len() {
            return Err(mismatch());
        }
        result.columns.insert(pos, meta);
    }
    for (row, cells) in result.rows.iter_mut().zip(per_row) {
        row.cells
            .try_reserve(cells.len())
            .map_err(|_| too_large())?;
        for (cell, &pos) in cells.into_iter().zip(positions) {
            if pos > row.cells.len() {
                return Err(mismatch());
            }
            row.cells.insert(pos, cell);
        }
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sql::exec::ResultRow;

    fn meta(name: &str) -> ColumnMeta {
        ColumnMeta::Computed {
            name: name.to_string(),
            ty: None,
        }
    }

    fn result(cols: &[&str], rows: &[&[i64]]) -> QueryResult {
        QueryResult {
            columns: cols.iter().map(|c| meta(c)).collect(),
            rows: rows
                .iter()
                .map(|r| ResultRow {
                    id: 0,
                    score: 0.0,
                    cells: r.iter().map(|v| Cell::SignedInteger(*v)).collect(),
                })
                .collect(),
        }
    }

    /// 採番結果の上限の数え方は、カーソルの課金式とは別の値の長さ基準。
    #[test]
    fn charge_row_counts_cell_struct_and_value_length() {
        let cells = [Cell::Null, Cell::SignedInteger(1), Cell::Text("abc".into())];
        let expected = 5 + 3 * std::mem::size_of::<Cell>() + 1 + 8 + 11;
        assert_eq!(charge_row(5, &cells).expect("within limit"), expected);
    }

    #[test]
    fn merge_inserts_at_positions() {
        let r = result(&["a", "b"], &[&[1, 2], &[3, 4]]);
        let per_row = vec![
            vec![Cell::SignedInteger(10), Cell::SignedInteger(11)],
            vec![Cell::SignedInteger(20), Cell::SignedInteger(21)],
        ];
        let out = merge(r, vec![meta("x"), meta("y")], per_row, &[0, 2]).unwrap();
        assert_eq!(out.columns.len(), 4);
        let cells: Vec<_> = out.rows[1].cells.clone();
        assert_eq!(
            cells,
            vec![
                Cell::SignedInteger(20),
                Cell::SignedInteger(3),
                Cell::SignedInteger(21),
                Cell::SignedInteger(4)
            ]
        );
    }

    #[test]
    fn charge_row_stops_at_the_byte_limit_before_retention() {
        let big = Cell::Text("x".repeat(1024));
        let near = crate::arena::MAX_ARENA_TOTAL_BYTES - 16;
        assert!(charge_row(near, std::slice::from_ref(&big)).is_err());
        assert!(charge_row(usize::MAX - 8, std::slice::from_ref(&big)).is_err());
        assert!(charge_row(0, &[big]).is_ok());
    }

    #[test]
    fn merge_rejects_mismatches() {
        let r = result(&["a"], &[&[1]]);
        assert!(merge(r.clone(), vec![meta("x")], Vec::new(), &[0]).is_err());
        let per_row = vec![vec![Cell::Null]];
        assert!(merge(r, vec![meta("x")], per_row, &[5]).is_err());
    }
}
