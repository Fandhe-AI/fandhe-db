//! JOIN の順位付け窓関数の本文の選択リストに併せる式の評価（SQL-64・SQL-67 のポインタ）。
//! 形の判定は `sql::allowlist::join_window`。
//!
//! 呼び出し元は `sql::view_buffered::plan_outer`（列の型と名前。Describe と実行が共有する）と、
//! `core::EngineCore` の評価後射影形ビューの実行（値）。本文（結合）の結果列の後ろへ式の列を足してから、
//! 通常の外側の処理（窓・`ORDER BY`・切り出し）へ渡す。
//!
//! 式は行内で決まり実行時に失敗しないので、窓の計算の前に評価しても後に評価しても値は変わらない。
//! 演算・型変換のように失敗しうる式を足すときは、この前提を見直すこと。
//! テナント境界: 記憶域を読まない。読むのは参照者自身の `PolicyContext` で確定した本文の行だけ。

use crate::catalog::ColumnType;
use crate::sql::allowlist::SqlSurfaceError;
use crate::sql::exec::{Cell, ColumnMeta, QueryResult};
use crate::sql::view_buffered::meta_type;

/// 式 1 項目。列は本文の結果列の位置で指す。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum WindowBodyExpr {
    /// `<bool 列> OR (<text 列> = '<定数>' AND <bool 列>)`。
    OrEqAnd {
        first: usize,
        text: usize,
        literal: String,
        second: usize,
    },
    /// `nullif(<text 列>, '<定数>')`。
    NullIf { text: usize, literal: String },
    /// `current_database()`。
    CurrentDatabase,
}

/// 式の列 1 件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WindowBodyColumn {
    pub(crate) expr: WindowBodyExpr,
    /// 出力列の公開名（別名か、PostgreSQL と同じ既定の列名）。
    pub(crate) name: String,
}

fn internal() -> SqlSurfaceError {
    SqlSurfaceError::Internal {
        detail: "internal error".to_string(),
    }
}

/// 列の型が `accepts` を満たすことを確かめる。文言に列名・内部名を載せない。
fn require(
    body: &[ColumnMeta],
    index: usize,
    accepts: fn(&ColumnType) -> bool,
) -> Result<(), SqlSurfaceError> {
    if body.get(index).and_then(meta_type).is_some_and(accepts) {
        return Ok(());
    }
    Err(SqlSurfaceError::feature_not_supported(
        "this expression in a JOIN window select list supports only boolean and text columns",
    ))
}

fn is_bool(ty: &ColumnType) -> bool {
    matches!(ty, ColumnType::Boolean)
}

// `character(n)` の比較は末尾の空白の扱いが違い、`varchar`・`character(n)` の `nullif` は結果の型が
// 違うため、`text` だけを受ける。
fn is_text(ty: &ColumnType) -> bool {
    matches!(ty, ColumnType::Text)
}

/// 本文の結果列の後ろへ式の列を足した並びを返す。型の判定は行に依存しない。
pub(crate) fn columns(
    body: &[ColumnMeta],
    exprs: &[WindowBodyColumn],
) -> Result<Vec<ColumnMeta>, SqlSurfaceError> {
    let mut out = body.to_vec();
    for column in exprs {
        let ty = match &column.expr {
            WindowBodyExpr::OrEqAnd {
                first,
                text,
                second,
                ..
            } => {
                require(body, *first, is_bool)?;
                require(body, *text, is_text)?;
                require(body, *second, is_bool)?;
                ColumnType::Boolean
            }
            WindowBodyExpr::NullIf { text, .. } => {
                require(body, *text, is_text)?;
                ColumnType::Text
            }
            WindowBodyExpr::CurrentDatabase => ColumnType::Text,
        };
        out.push(ColumnMeta::Scalar {
            name: column.name.clone(),
            ty,
        });
    }
    Ok(out)
}

fn boolean(cell: Option<&Cell>) -> Result<Option<bool>, SqlSurfaceError> {
    match cell {
        Some(Cell::Null) => Ok(None),
        Some(Cell::Bool(b)) => Ok(Some(*b)),
        _ => Err(internal()),
    }
}

fn text(cell: Option<&Cell>) -> Result<Option<&str>, SqlSurfaceError> {
    match cell {
        Some(Cell::Null) => Ok(None),
        Some(Cell::Text(s)) => Ok(Some(s)),
        _ => Err(internal()),
    }
}

/// SQL の 3 値論理の `first OR (equal AND second)`。
fn or_and(first: Option<bool>, equal: Option<bool>, second: Option<bool>) -> Option<bool> {
    let and = match (equal, second) {
        (Some(false), _) | (_, Some(false)) => Some(false),
        (Some(true), Some(true)) => Some(true),
        _ => None,
    };
    match (first, and) {
        (Some(true), _) | (_, Some(true)) => Some(true),
        (Some(false), Some(false)) => Some(false),
        _ => None,
    }
}

/// 1 行ぶんの式の値。文字列は写しを作る前に量を確かめるため、借用で持つ。
enum Value<'a> {
    Bool(Option<bool>),
    Text(Option<&'a str>),
}

fn evaluate<'a>(
    expr: &'a WindowBodyExpr,
    cells: &'a [Cell],
    database: &'a str,
) -> Result<Value<'a>, SqlSurfaceError> {
    Ok(match expr {
        WindowBodyExpr::OrEqAnd {
            first,
            text: column,
            literal,
            second,
        } => Value::Bool(or_and(
            boolean(cells.get(*first))?,
            text(cells.get(*column))?.map(|v| v == literal),
            boolean(cells.get(*second))?,
        )),
        WindowBodyExpr::NullIf {
            text: column,
            literal,
        } => Value::Text(text(cells.get(*column))?.filter(|v| v != literal)),
        WindowBodyExpr::CurrentDatabase => Value::Text(Some(database)),
    })
}

/// 本文の各行へ式の値を足す。`byte_cap` は足す値の合計の上限で、超過は `54000`。
pub(crate) fn append(
    mut result: QueryResult,
    exprs: &[WindowBodyColumn],
    database: &str,
    byte_cap: usize,
) -> Result<QueryResult, SqlSurfaceError> {
    let columns = columns(&result.columns, exprs)?;
    let mut bytes = 0usize;
    for row in &mut result.rows {
        crate::interrupt::check()?;
        let mut values = Vec::with_capacity(exprs.len());
        for column in exprs {
            let value = evaluate(&column.expr, &row.cells, database)?;
            let payload = match value {
                Value::Text(Some(s)) => s.len(),
                _ => 0,
            };
            bytes = bytes
                .saturating_add(std::mem::size_of::<Cell>())
                .saturating_add(payload);
            if bytes > byte_cap {
                return Err(SqlSurfaceError::payload_too_large(
                    "JOIN window select list result exceeds the allowed size",
                ));
            }
            values.push(match value {
                Value::Bool(v) => v.map_or(Cell::Null, Cell::Bool),
                Value::Text(v) => v.map_or(Cell::Null, |v| Cell::Text(v.to_string())),
            });
        }
        row.cells.extend(values);
    }
    result.columns = columns;
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// SQL の 3 値論理の全 27 通り。偽 < 不明 < 真 の順で、AND は小さい方、OR は大きい方になる。
    #[test]
    fn or_and_follows_three_valued_logic() {
        let values = [Some(false), None, Some(true)];
        let rank = |v: Option<bool>| values.iter().position(|x| *x == v);
        for x in values {
            for y in values {
                for z in values {
                    let expected = rank(x).max(rank(y).min(rank(z)));
                    assert_eq!(rank(or_and(x, y, z)), expected, "{x:?} {y:?} {z:?}");
                }
            }
        }
    }

    /// 足す値の合計が上限を超えたら `54000`。
    #[test]
    fn appended_values_are_capped() {
        let exprs = [WindowBodyColumn {
            expr: WindowBodyExpr::CurrentDatabase,
            name: "current_database".to_string(),
        }];
        let result = QueryResult {
            columns: Vec::new(),
            rows: vec![crate::sql::exec::ResultRow {
                id: 0,
                score: 0.0,
                cells: Vec::new(),
            }],
        };
        let cap = std::mem::size_of::<Cell>() + "db".len();
        assert!(append(result.clone(), &exprs, "db", cap).is_ok());
        let err = append(result, &exprs, "db", cap - 1).expect_err("over the cap");
        assert_eq!(err.wire_code(), "54000");
    }
}
