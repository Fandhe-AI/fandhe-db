//! 配列値を行へ展開する共通部品（`unnest`・`generate_subscripts`。SQL-62・SQL-67 のポインタ）。
//! FROM の `unnest`（`sql::join::lateral_unnest`）と選択リストの集合返却関数（`sql::allowlist::select_srf`）が同じ実装を使う。
//! 記憶域は読まず、呼び出し側が可視行から得た配列値だけを扱う。

use crate::catalog::{ArrayElemType, ArrayType, ColumnType};
use crate::row_codec::ArrayValue;
use crate::sql::allowlist::SqlSurfaceError;
use crate::sql::exec::{Cell, QueryResult, ResultRow};

/// 配列の要素型を結合のスキーマへ載せる列型へ写す。ENUM 要素は語彙を持つ配列型から引く。
pub(crate) fn element_column_type(at: &ArrayType) -> Result<ColumnType, SqlSurfaceError> {
    Ok(match at.elem() {
        ArrayElemType::Text => ColumnType::Text,
        ArrayElemType::Bool => ColumnType::Boolean,
        ArrayElemType::Integer => ColumnType::Integer,
        ArrayElemType::SmallInt => ColumnType::SmallInt,
        ArrayElemType::BigInt => ColumnType::BigInt,
        ArrayElemType::Real => ColumnType::Real,
        ArrayElemType::Double => ColumnType::Double,
        ArrayElemType::Date => ColumnType::Date,
        ArrayElemType::Timestamp => ColumnType::Timestamp,
        ArrayElemType::Time => ColumnType::Time,
        ArrayElemType::TimestampTz => ColumnType::TimestampTz,
        ArrayElemType::Interval => ColumnType::Interval,
        ArrayElemType::Uuid => ColumnType::Uuid,
        ArrayElemType::Numeric { precision, scale } => ColumnType::Numeric { precision, scale },
        ArrayElemType::Bytea => ColumnType::Bytea,
        ArrayElemType::Json => ColumnType::Json,
        ArrayElemType::Jsonb => ColumnType::Jsonb,
        ArrayElemType::Varchar(n) => ColumnType::Varchar(n),
        ArrayElemType::Bpchar(n) => ColumnType::Bpchar(n),
        ArrayElemType::Bit(n) => ColumnType::Bit(n),
        ArrayElemType::Enum => match at.enum_def() {
            Some(def) => ColumnType::Enum(def.clone()),
            None => {
                return Err(SqlSurfaceError::feature_not_supported(
                    "unnest of this array element type is not supported",
                ))
            }
        },
    })
}

/// 配列値の要素を、行優先で平坦化したセル列へ展開する（NULL 要素は `Cell::Null`。新しい型変換は作らず、
/// 行 codec の値表現と結果セルの対応〔`matview::value_to_cell` と同じ〕をそのまま使う）。
pub(crate) fn element_cells(a: &ArrayValue) -> Result<Vec<Cell>, SqlSurfaceError> {
    fn map<T>(items: &[Option<T>], f: impl Fn(&T) -> Cell) -> Vec<Cell> {
        items
            .iter()
            .map(|e| e.as_ref().map_or(Cell::Null, &f))
            .collect()
    }
    Ok(match a.flat() {
        ArrayValue::Text(v) | ArrayValue::Enum(v) => map(v, |s| Cell::Text(s.clone())),
        ArrayValue::Bool(v) => map(v, |b| Cell::Bool(*b)),
        ArrayValue::Integer(v) => map(v, |i| Cell::SignedInteger(i64::from(*i))),
        ArrayValue::SmallInt(v) => map(v, |i| Cell::SignedInteger(i64::from(*i))),
        ArrayValue::BigInt(v) => map(v, |i| Cell::SignedInteger(*i)),
        ArrayValue::Real(v) => map(v, |x| Cell::Float(f64::from(*x))),
        ArrayValue::Double(v) => map(v, |x| Cell::Float(*x)),
        ArrayValue::Date(v) => map(v, |d| Cell::Date(*d)),
        ArrayValue::Timestamp(v) => map(v, |t| Cell::Timestamp(*t)),
        ArrayValue::Time(v) => map(v, |t| Cell::Time(*t)),
        ArrayValue::TimestampTz(v) => map(v, |t| Cell::TimestampTz(*t)),
        ArrayValue::Interval(v) => map(v, |i| Cell::Interval(*i)),
        ArrayValue::Uuid(v) => map(v, |u| Cell::Uuid(*u)),
        ArrayValue::Numeric(v) => map(v, |d| Cell::Numeric(*d)),
        ArrayValue::Bytea(v) => map(v, |b| Cell::Bytes(b.clone())),
        ArrayValue::Json(v) | ArrayValue::Jsonb(v) => map(v, |j| Cell::Json(j.clone())),
        ArrayValue::Bit(v) => map(v, |b| Cell::Bit(b.clone())),
        // `flat()` は `Multi` を返さない（不変条件）。
        ArrayValue::Multi(_) => {
            return Err(SqlSurfaceError::Internal {
                detail: "flattened array is still multi-dimensional".to_string(),
            })
        }
    })
}

/// 配列 1 件の展開が確保する作業領域（要素の `Cell` 複製・ペイロード・`ResultRow`・各行の `cells`）の
/// 上界。`element_cells` と行生成の前に共有バイト予算へ計上するために使う（飽和加算。L12）。
pub(crate) fn expansion_bytes(a: &ArrayValue, width: usize) -> usize {
    let per_row = std::mem::size_of::<ResultRow>()
        .saturating_add(width.saturating_mul(std::mem::size_of::<Cell>()));
    // 要素の Cell 複製（1 要素 1 Cell）も行ごとの cells とは別に確保される。
    let per_elem = per_row.saturating_add(std::mem::size_of::<Cell>());
    a.approx_heap_bytes()
        .saturating_add(a.flat().len().saturating_mul(per_elem))
}

/// 展開する関数の種類。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SrfKind {
    /// `unnest(<配列列>)`。
    Elements,
    /// `generate_subscripts(<配列列>, <次元>)`。次元が `NULL` なら `None`。
    Subscripts(Option<i64>),
}

impl SrfKind {
    /// 関数名（列別名が無いときの出力列名）。
    pub(crate) fn function_name(self) -> &'static str {
        match self {
            SrfKind::Elements => "unnest",
            SrfKind::Subscripts(_) => "generate_subscripts",
        }
    }
}

/// 選択リストの集合返却関数の展開指定（`sql::allowlist::select_srf` が組み、`sql::view_buffered` が
/// 列の導出に、[`expand_rows_counted`] が行の展開に使う）。
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct SrfExpand {
    /// 本文の結果列を外側が受ける内部名（本文の列順）。
    pub(crate) input_names: Vec<String>,
    /// `(関数, 引数の本文列の位置)`。出力は本文の列の後ろへこの順で足す。
    pub(crate) items: Vec<(SrfKind, usize)>,
    /// `items` と同じ順の出力列の公開名（別名か関数名。エラー文はこの名前を使う）。
    pub(crate) item_names: Vec<String>,
    /// 外側の出力列ごとの公開名の上書き（`None` は本文の列名のまま）。
    pub(crate) output_names: Vec<Option<String>>,
}

impl SrfExpand {
    /// `items[k]` の出力列を外側が受ける内部名。
    pub(crate) fn value_name(k: usize) -> String {
        format!("\u{1}srfv{k}")
    }

    /// 本文の結果列の型から、展開で足す列の型を導く。配列でない引数は PostgreSQL と同じ `42883`。
    pub(crate) fn value_types(
        &self,
        body: &[Option<&ColumnType>],
    ) -> Result<Vec<ColumnType>, SqlSurfaceError> {
        self.items
            .iter()
            .map(|(kind, arg)| {
                let Some(Some(ColumnType::Array(at))) = body.get(*arg) else {
                    return Err(SqlSurfaceError::undefined_function(match kind {
                        SrfKind::Elements => "function unnest does not exist for the argument type",
                        SrfKind::Subscripts(_) => {
                            "function generate_subscripts does not exist for the argument type"
                        }
                    }));
                };
                match kind {
                    SrfKind::Elements => element_column_type(at),
                    SrfKind::Subscripts(_) => Ok(ColumnType::Integer),
                }
            })
            .collect()
    }
}

fn too_many_rows() -> SqlSurfaceError {
    SqlSurfaceError::payload_too_large("set-returning function result exceeds the row limit")
}

fn array_arg(row: &ResultRow, arg: usize) -> Result<Option<&ArrayValue>, SqlSurfaceError> {
    match row.cells.get(arg) {
        Some(Cell::Array(a)) => Ok(Some(a)),
        Some(Cell::Null) => Ok(None),
        _ => Err(SqlSurfaceError::Internal {
            detail: "set-returning function argument is not an array".to_string(),
        }),
    }
}

/// 1 入力行が生む行数（各関数の最大。全て 0 件なら行は消える）。
fn output_count(spec: &SrfExpand, row: &ResultRow) -> Result<usize, SqlSurfaceError> {
    let mut n = 0usize;
    for (kind, arg) in &spec.items {
        let Some(a) = array_arg(row, *arg)? else {
            continue;
        };
        n = n.max(match kind {
            SrfKind::Elements => a.flat().len(),
            SrfKind::Subscripts(dim) => subscript_count(a, *dim),
        });
    }
    Ok(n)
}

/// `generate_subscripts(a, dim)` の行数（次元 `dim` の長さ）。`dim` が NULL・範囲外は 0。
fn subscript_count(a: &ArrayValue, dim: Option<i64>) -> usize {
    dim.and_then(|d| usize::try_from(d).ok())
        .and_then(|d| d.checked_sub(1))
        .and_then(|i| a.dims().get(i).copied())
        .map_or(0, |n| n as usize)
}

/// 本文の結果行を展開する。複数の関数は横並びで進み、短い側は NULL。引数の配列列は出力に使わないため
/// NULL へ落とす（行ごとの複製を避ける）。行数（`max_rows`）と推定バイト量（`max_bytes`）は確保の前に
/// 検査し、超過は `LIMIT` に依らず `54000`。
#[cfg(test)]
pub(crate) fn expand_rows(
    result: QueryResult,
    spec: &SrfExpand,
    max_rows: usize,
    max_bytes: usize,
) -> Result<QueryResult, SqlSurfaceError> {
    expand_rows_counted(result, spec, max_rows, max_bytes).map(|(expanded, _)| expanded)
}

/// [`expand_rows`] の本体。展開に見込んだバイト量も返す（共有バイト予算の経路が、展開後の行を
/// 持ったまま使える残りを求める）。
pub(crate) fn expand_rows_counted(
    result: QueryResult,
    spec: &SrfExpand,
    max_rows: usize,
    max_bytes: usize,
) -> Result<(QueryResult, usize), SqlSurfaceError> {
    let mut total = 0usize;
    let mut bytes = 0usize;
    for row in &result.rows {
        crate::interrupt::check()?;
        let n = output_count(spec, row)?;
        total = total.checked_add(n).ok_or_else(too_many_rows)?;
        if total > max_rows {
            return Err(too_many_rows());
        }
        let mut per_row = std::mem::size_of::<ResultRow>().saturating_add(
            row.cells
                .len()
                .saturating_add(spec.items.len())
                .saturating_mul(std::mem::size_of::<Cell>()),
        );
        for (i, cell) in row.cells.iter().enumerate() {
            if !spec.items.iter().any(|(_, arg)| *arg == i) {
                per_row = per_row.saturating_add(crate::sql::join::cell_payload_bytes(cell));
            }
        }
        bytes = bytes.saturating_add(per_row.saturating_mul(n));
        for (kind, arg) in &spec.items {
            if let (SrfKind::Elements, Some(a)) = (kind, array_arg(row, *arg)?) {
                bytes = bytes.saturating_add(expansion_bytes(a, 1));
            }
        }
        if bytes > max_bytes {
            return Err(SqlSurfaceError::payload_too_large(
                "set-returning function result exceeds the byte limit",
            ));
        }
    }
    let mut rows: Vec<ResultRow> = Vec::with_capacity(total);
    for row in result.rows {
        crate::interrupt::check()?;
        let n = output_count(spec, &row)?;
        if n == 0 {
            continue;
        }
        let mut values: Vec<std::vec::IntoIter<Cell>> = Vec::with_capacity(spec.items.len());
        for (kind, arg) in &spec.items {
            let cells = match (kind, array_arg(&row, *arg)?) {
                (_, None) => Vec::new(),
                (SrfKind::Elements, Some(a)) => element_cells(a)?,
                (SrfKind::Subscripts(dim), Some(a)) => (1..=subscript_count(a, *dim))
                    .map(|k| Cell::SignedInteger(k as i64))
                    .collect(),
            };
            values.push(cells.into_iter());
        }
        let mut base = row.cells;
        for (_, arg) in &spec.items {
            if let Some(cell) = base.get_mut(*arg) {
                *cell = Cell::Null;
            }
        }
        for _ in 0..n {
            crate::interrupt::check()?;
            let mut cells = Vec::with_capacity(base.len().saturating_add(values.len()));
            cells.extend(base.iter().cloned());
            cells.extend(values.iter_mut().map(|v| v.next().unwrap_or(Cell::Null)));
            rows.push(ResultRow {
                id: row.id,
                score: row.score,
                cells,
            });
        }
    }
    Ok((
        QueryResult {
            columns: result.columns,
            rows,
        },
        bytes,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 行数とバイト量の上限は展開の前に効き、他の列の複製分も数える。
    #[test]
    fn expansion_is_rejected_before_allocation_when_it_exceeds_the_caps() {
        let spec = SrfExpand {
            input_names: vec!["a".to_string(), "b".to_string()],
            items: vec![(SrfKind::Elements, 1)],
            item_names: vec!["unnest".to_string()],
            output_names: vec![None, None],
        };
        let input = || QueryResult {
            columns: Vec::new(),
            rows: vec![ResultRow {
                id: 0,
                score: 0.0,
                cells: vec![
                    Cell::Text("x".repeat(1_000)),
                    Cell::Array(ArrayValue::Integer(vec![Some(1); 100])),
                ],
            }],
        };
        let e = expand_rows(input(), &spec, 99, usize::MAX).expect_err("row cap");
        assert_eq!(e.wire_code(), "54000");
        let e = expand_rows(input(), &spec, 100, 50_000).expect_err("byte cap");
        assert_eq!(e.wire_code(), "54000");
        let out = expand_rows(input(), &spec, 100, usize::MAX).expect("fits");
        assert_eq!(out.rows.len(), 100);
        // 引数の配列は行ごとに複製しない。
        assert!(out.rows.iter().all(|r| r.cells.get(1) == Some(&Cell::Null)));
    }
}
