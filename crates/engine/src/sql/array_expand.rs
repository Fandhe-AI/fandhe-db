//! 配列値を行へ展開する共通部品（`unnest`・`generate_subscripts`。SQL-62・SQL-67 のポインタ）。
//! FROM の `unnest`（`sql::join::lateral_unnest`）と選択リストの集合返却関数（`sql::select_srf`）が同じ実装を使う。
//! 記憶域は読まず、呼び出し側が可視行から得た配列値だけを扱う。

use crate::catalog::{ArrayElemType, ArrayType, ColumnType};
use crate::row_codec::ArrayValue;
use crate::sql::allowlist::SqlSurfaceError;
use crate::sql::exec::{Cell, ResultRow};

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
