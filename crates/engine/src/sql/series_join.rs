//! JOIN の入力にした `generate_series` の派生表の、受理する形と必要量の上界（Issue #4532）。
//!
//! この経路は文全体の共有バイト予算の内側で動くが、後処理の実行器は確保ごとに予算を照らさない。
//! そのため、行数と 1 行の最大量が行を作る前に決まる形だけを受理する。受理する形は次のとおりで、
//! それ以外は固定文言の `0A000`。
//!
//! - 項目: 系列の列・序数列（`*` を含む）と `(<配列>)[<列または整数定数>]`
//! - 引数: 整数リテラルと `array_upper(<配列>, <整数リテラル>)`
//! - 配列: 定数の配列か `current_schemas(<リテラル>)`（量は path の静的な上界で数える）
//! - 定数の配列: `ARRAY[<文字列・整数・NULL のリテラル>, ...]`（`text[]`・`varchar[]`・整数の配列への
//!   型変換を 1 つ付けてよい）
//!
//! `sql::allowlist` が検証時に形を判定し（Describe と Execute が同じ応答になる）、`core` の
//! slot の評価が [`SeriesJoinShape::check`] で残量と照らす。単独の派生表と `LATERAL` の系列は
//! 対象外。

use std::mem::size_of;

use crate::plpgsql::host::PlScalar;
use crate::sql::allowlist::{
    BufferedOuter, Projection, SelectItem, SqlSurfaceError, Statement, ValidatedBufferedView,
};
use crate::sql::cast::CastType;
use crate::sql::exec::{Cell, ResultRow};
use crate::sql::search_path::{MAX_CURRENT_SCHEMAS_ITEMS, MAX_SEARCH_PATH_ELEMENT_BYTES};
use crate::sql::udf_call::{ArraySubscript, BoundExpr, Expr};

/// 定数の配列 1 個が同時に存在しうる写しの数。束縛済みの式・評価プログラム・評価中の値の列・
/// 組み立てた配列・型変換の結果・取り出した要素を数える。
const ARRAY_COPIES: usize = 6;

/// 受理した形から決まる量。
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct SeriesJoinShape {
    /// 文に現れる配列（項目と引数）の大きさの合計。
    array_bytes: usize,
    /// 項目が取り出す要素の、最長のバイト数。
    max_element: usize,
    /// 項目の数。`*` なら `None`（系列の列数と同じ）。
    columns: Option<usize>,
}

fn unsupported() -> SqlSurfaceError {
    SqlSurfaceError::feature_not_supported(
        "only a constant projection over generate_series is supported in a JOIN input",
    )
}

impl SeriesJoinShape {
    /// 系列の派生表の本文が受理する形なら、その量を返す。
    pub(crate) fn of(body: &Statement) -> Result<Self, SqlSurfaceError> {
        let Statement::BufferedView(view) = body else {
            return Err(unsupported());
        };
        let ValidatedBufferedView { body, outer, .. } = view;
        let (Statement::FunctionScan(scan), BufferedOuter::Rows(rows)) = (body.as_ref(), outer)
        else {
            return Err(unsupported());
        };
        if !rows.where_predicates.is_empty()
            || !rows.order_by.is_empty()
            || !rows.order_keys.is_empty()
            || !rows.window_items.is_empty()
            || !rows.limit_implicit
            || rows.offset != 0
            || rows.distinct_on.is_some()
            || rows.expand.is_some()
        {
            return Err(unsupported());
        }
        let mut shape = SeriesJoinShape::default();
        match &rows.projection {
            Projection::All => {}
            Projection::Columns(columns) => shape.columns = Some(columns.len()),
            Projection::Items(items) => {
                shape.columns = Some(items.len());
                for item in items {
                    shape.add_item(item)?;
                }
            }
        }
        for arg in &scan.args {
            shape.add_argument(arg)?;
        }
        Ok(shape)
    }

    fn add_item(&mut self, item: &SelectItem) -> Result<(), SqlSurfaceError> {
        let expr = match item {
            SelectItem::Column(_) => return Ok(()),
            SelectItem::Expr { expr, .. } => expr,
        };
        match expr {
            Expr::Ident(_) => Ok(()),
            Expr::Subscript {
                base,
                subscript: ArraySubscript::Index(index),
            } => {
                match index.as_ref() {
                    Expr::Ident(_) => {}
                    index if is_integer(index) => {}
                    _ => return Err(unsupported()),
                }
                let longest = self.add_array(base)?;
                self.max_element = self.max_element.max(longest);
                Ok(())
            }
            _ => Err(unsupported()),
        }
    }

    fn add_argument(&mut self, arg: &Expr) -> Result<(), SqlSurfaceError> {
        match arg {
            arg if is_integer(arg) => Ok(()),
            Expr::Call { name, args } if name.eq_ignore_ascii_case("array_upper") => {
                match args.as_slice() {
                    [array, dim] if is_integer(dim) => self.add_array(array).map(|_| ()),
                    _ => Err(unsupported()),
                }
            }
            _ => Err(unsupported()),
        }
    }

    /// 定数の配列を足し、最長の要素のバイト数を返す。要素の型変換後の長さは字面を超えない
    /// （受理する型変換は長さを伸ばさないものに限る）。
    fn add_array(&mut self, expr: &Expr) -> Result<usize, SqlSurfaceError> {
        // 値は Execute まで決まらないため、path の中身によらない上界で数える（Describe と同じ判定に
        // なる）。個数と型の誤りは束縛が拒否する。
        if let Expr::Call { name, args } = expr {
            if name.eq_ignore_ascii_case("current_schemas") && args.iter().all(is_literal) {
                self.add_elements(
                    MAX_CURRENT_SCHEMAS_ITEMS,
                    MAX_CURRENT_SCHEMAS_ITEMS.saturating_mul(MAX_SEARCH_PATH_ELEMENT_BYTES),
                );
                return Ok(MAX_SEARCH_PATH_ELEMENT_BYTES);
            }
        }
        let items = match expr {
            Expr::ArrayConstructor(items) => items,
            Expr::Cast {
                expr,
                ty: CastType::Array(elem),
            } if matches!(
                elem.as_ref(),
                CastType::Text
                    | CastType::Varchar(None)
                    | CastType::Int2
                    | CastType::Int4
                    | CastType::Int8
            ) =>
            {
                match expr.as_ref() {
                    Expr::ArrayConstructor(items) => items,
                    _ => return Err(unsupported()),
                }
            }
            _ => return Err(unsupported()),
        };
        let mut longest = 0usize;
        let mut total = 0usize;
        for item in items {
            let len = match item {
                Expr::String(s) => s.len(),
                Expr::Null => 0,
                Expr::Number(n) if n.parse::<i64>().is_ok() => n.len(),
                _ => return Err(unsupported()),
            };
            longest = longest.max(len);
            total = total.saturating_add(len);
        }
        self.add_elements(items.len(), total);
        Ok(longest)
    }

    /// 要素 `count` 個・合計 `bytes` バイトの配列を足す。
    fn add_elements(&mut self, count: usize, bytes: usize) {
        let slot = size_of::<Expr>().max(size_of::<BoundExpr>());
        self.array_bytes = self
            .array_bytes
            .saturating_add(count.saturating_mul(slot))
            .saturating_add(bytes);
    }

    /// `rows` 行を作って射影するまでに同時に持つ量の上界。`width` は系列の列数（序数列を含む）。
    ///
    /// - 定数の配列: `ARRAY_COPIES` × 配列の大きさの合計
    /// - 中間行（行ごと）: 値の列・型付きスカラーの行・入力の結果行
    /// - 出力行（行ごと）: 結果行（伸長中の新旧を含めて 3 個ぶん）と、各項目のセル＋最長の要素
    /// - 射影中の 1 行ぶんの写し
    pub(crate) fn peak_bytes(&self, rows: usize, width: usize) -> usize {
        let columns = self.columns.unwrap_or(width);
        let cells = columns.saturating_mul(size_of::<Cell>().saturating_add(self.max_element));
        let input = size_of::<i64>()
            .saturating_add(size_of::<Vec<PlScalar>>())
            .saturating_add(size_of::<ResultRow>())
            .saturating_add(width.saturating_mul(2 * size_of::<PlScalar>()));
        let output = size_of::<ResultRow>()
            .saturating_mul(3)
            .saturating_add(cells);
        self.array_bytes
            .saturating_mul(ARRAY_COPIES)
            .saturating_add(cells)
            .saturating_add(rows.saturating_mul(input.saturating_add(output)))
    }

    /// 上界が `remaining`（共有予算の残量）を超えれば `54000`。
    pub(crate) fn check(
        &self,
        rows: usize,
        width: usize,
        remaining: usize,
    ) -> Result<(), SqlSurfaceError> {
        if self.peak_bytes(rows, width) > remaining {
            return Err(SqlSurfaceError::payload_too_large(
                "generate_series derived table exceeds the shared result byte budget",
            ));
        }
        Ok(())
    }
}

/// 定数のリテラル（真偽語は構文段が `boolean` への型変換にする）。
fn is_literal(expr: &Expr) -> bool {
    match expr {
        Expr::Number(_) | Expr::String(_) | Expr::Null => true,
        Expr::Cast {
            expr,
            ty: CastType::Bool,
        } => matches!(expr.as_ref(), Expr::String(_) | Expr::Null),
        _ => false,
    }
}

/// 整数リテラル（符号つきを含む。構文段が `-` を数値へ畳む）。
fn is_integer(expr: &Expr) -> bool {
    matches!(expr, Expr::Number(n) if n.parse::<i64>().is_ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shape(max_element: usize) -> SeriesJoinShape {
        SeriesJoinShape {
            array_bytes: max_element,
            max_element,
            columns: Some(2),
        }
    }

    /// 上界ちょうどは通り、1 バイト足りなければ `54000`。
    #[test]
    fn check_rejects_one_byte_below_the_bound() {
        let shape = shape(100);
        let bound = shape.peak_bytes(10, 1);
        shape.check(10, 1, bound).expect("fits");
        let err = shape.check(10, 1, bound - 1).expect_err("one byte short");
        assert_eq!(err.wire_code(), "54000");
    }

    /// `current_schemas` は項目と引数の両方を path の静的な上界で数える。
    #[test]
    fn current_schemas_counts_the_static_bound() {
        let call = Expr::Call {
            name: "current_schemas".to_string(),
            args: vec![Expr::Null],
        };
        let mut shape = SeriesJoinShape::default();
        let longest = shape.add_array(&call).expect("accepted");
        assert_eq!(longest, MAX_SEARCH_PATH_ELEMENT_BYTES);
        let slot = size_of::<Expr>().max(size_of::<BoundExpr>());
        let one = MAX_CURRENT_SCHEMAS_ITEMS * (slot + MAX_SEARCH_PATH_ELEMENT_BYTES);
        assert_eq!(shape.array_bytes, one);
        shape
            .add_argument(&Expr::Call {
                name: "array_upper".to_string(),
                args: vec![call, Expr::Number("1".to_string())],
            })
            .expect("accepted");
        assert_eq!(shape.array_bytes, one * 2);
    }

    /// 長い要素は行数ぶん数え、桁あふれは飽和する。
    #[test]
    fn bound_scales_with_rows_and_longest_element() {
        let shape = shape(1000);
        assert!(shape.peak_bytes(100, 1) >= 100 * 2 * 1000);
        assert_eq!(shape.peak_bytes(usize::MAX, 1), usize::MAX);
    }
}
