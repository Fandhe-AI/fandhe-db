//! 選択リストの相関 `ARRAY(SELECT ... FROM unnest(<外側の配列列>) WITH ORDINALITY ... ORDER BY <序数>)` の
//! 評価（SQL-62・SQL-67 のポインタ）。形の判定は `sql::allowlist::array_subquery`。
//!
//! 呼び出し元は `core::EngineCore` の評価後射影形ビュー（`BufferedOrigin::ArraySubquery`）の実行と
//! Describe。本文（外側の走査・結合）の結果列の後ろへ、項目ごとの配列列を足してから、通常の外側の処理へ
//! 渡す。
//!
//! テナント境界: 本モジュールは記憶域を読まない。外側の行も内側の行も、呼び出し側が参照者自身の
//! `PolicyContext` と同じスナップショットで通常の走査により確定した結果だけを受け取る。
//! 上限: 配列 1 件の要素数・可変長本文は `array_agg` と同じ上限、文全体で作る配列の量も同じ上限を
//! 確保の前に検査し、超過は `54000`。

use std::collections::HashMap;

use crate::catalog::{ArrayElemType, ArrayType, ColumnType};
use crate::row_codec::ArrayValue;
use crate::sql::allowlist::{SqlSurfaceError, Statement};
use crate::sql::array_agg::{
    MAX_ARRAY_AGG_ELEMENTS, MAX_ARRAY_AGG_PAYLOAD_BYTES, MAX_ARRAY_AGG_STATEMENT_BYTES,
};
use crate::sql::exec::{Cell, ColumnMeta, QueryResult};
use crate::sql::view_buffered::{meta_named, meta_type, rename_body_columns};

/// 配列 1 件ぶんの固定領域の見積もり（空配列も文全体の量に数える）。
const ARRAY_FIXED_BYTES: usize = 64;

/// 相関 `ARRAY` を持つ文の評価指定。
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ArraySubqueryPlan {
    /// 本文の結果列を外側が受ける内部名（本文の列順）。
    pub(crate) input_names: Vec<String>,
    /// `ARRAY` の項目（出力順）。結果は本文の列の後ろへこの順で足す。
    pub(crate) items: Vec<ArraySubquery>,
    /// 外側の出力列（出力順）。公開名の復元に使う。
    pub(crate) outputs: Vec<ArrayOutput>,
    /// 外側 `ORDER BY` が指す本文の列の位置と、利用者が書いた名前（型の検査に使う）。
    pub(crate) order_sources: Vec<(usize, String)>,
}

/// 外側の出力列 1 件の公開名の決め方。
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ArrayOutput {
    /// 列参照。別名が無ければ本文の `index` 番目の列の名前。
    Column { index: usize, alias: Option<String> },
    /// `ARRAY` の項目（別名か `array`）。
    Array(String),
}

/// `ARRAY(SELECT ...)` 1 項目。
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ArraySubquery {
    /// `unnest` の引数（本文の配列列の位置）。
    pub(crate) array_col: usize,
    /// 内側の表との結合。無ければ要素そのものを並べる。
    pub(crate) lookup: Option<ArrayLookup>,
}

/// `JOIN <表> ON <要素> = <キー列> WHERE <絞り込み列> = <外側の列>`。
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ArrayLookup {
    /// 内側の表の走査。結果列は（射影する列, キー列, 絞り込み列）の順。
    pub(crate) body: Box<Statement>,
    /// 相関する外側の列（本文の列の位置）。
    pub(crate) outer_col: usize,
}

fn unsupported_type() -> SqlSurfaceError {
    SqlSurfaceError::feature_not_supported(
        "ARRAY(subquery) does not support this column type combination",
    )
}

fn internal() -> SqlSurfaceError {
    SqlSurfaceError::Internal {
        detail: "internal error".to_string(),
    }
}

fn too_large() -> SqlSurfaceError {
    SqlSurfaceError::payload_too_large("ARRAY(subquery) result exceeds the allowed size")
}

fn is_integer_key(meta: Option<&ColumnMeta>) -> bool {
    match meta {
        Some(ColumnMeta::Id | ColumnMeta::AliasedId { .. }) => true,
        Some(meta) => matches!(
            meta_type(meta),
            Some(ColumnType::SmallInt | ColumnType::Integer | ColumnType::BigInt | ColumnType::Oid)
        ),
        None => false,
    }
}

/// 結果配列の要素型にできる列型。
fn element_type(ty: &ColumnType) -> Option<ArrayElemType> {
    match ty {
        ColumnType::Text => Some(ArrayElemType::Text),
        ColumnType::Varchar(n) => Some(ArrayElemType::Varchar(*n)),
        ColumnType::SmallInt => Some(ArrayElemType::SmallInt),
        ColumnType::Integer => Some(ArrayElemType::Integer),
        ColumnType::BigInt => Some(ArrayElemType::BigInt),
        _ => None,
    }
}

impl ArraySubqueryPlan {
    /// `items[k]` の結果列を外側が受ける内部名（制御文字入りで利用者の識別子と衝突しない）。
    pub(crate) fn value_name(k: usize) -> String {
        format!("\u{1}arrv{k}")
    }

    /// 項目の結果列の型を、本文と内側の走査の結果列から決める。判定は型だけで行に依存しない。
    pub(crate) fn item_element_type(
        &self,
        item: &ArraySubquery,
        body: &[ColumnMeta],
        inner: Option<&[ColumnMeta]>,
    ) -> Result<ArrayElemType, SqlSurfaceError> {
        let Some(ColumnType::Array(array)) = body.get(item.array_col).and_then(meta_type) else {
            return Err(SqlSurfaceError::undefined_function(
                "function unnest does not exist for the argument type",
            ));
        };
        let source = crate::sql::array_expand::element_column_type(array)?;
        match &item.lookup {
            None => element_type(&source).ok_or_else(unsupported_type),
            Some(lookup) => {
                let inner = inner.ok_or_else(internal)?;
                let keys_are_integers = matches!(
                    source,
                    ColumnType::SmallInt | ColumnType::Integer | ColumnType::BigInt
                ) && is_integer_key(body.get(lookup.outer_col))
                    && is_integer_key(inner.get(1))
                    && is_integer_key(inner.get(2));
                if !keys_are_integers {
                    return Err(unsupported_type());
                }
                inner
                    .first()
                    .and_then(meta_type)
                    .and_then(element_type)
                    .ok_or_else(unsupported_type)
            }
        }
    }

    /// 本文の結果列を内部名へ改名し、配列列を足した列の並びを返す（Describe と実行が共有する）。
    pub(crate) fn columns(
        &self,
        body: &[ColumnMeta],
        elements: &[ArrayElemType],
    ) -> Result<Vec<ColumnMeta>, SqlSurfaceError> {
        for (index, name) in &self.order_sources {
            if let Some(ty) = body.get(*index).and_then(meta_type) {
                crate::sql::parser::check_order_key_type(name, ty)?;
            }
        }
        let mut columns = rename_body_columns(body, &self.input_names)?;
        for (k, element) in elements.iter().enumerate() {
            let array = ArrayType::new(element.clone(), crate::catalog::MAX_ARRAY_ELEMENTS)
                .map_err(|_| internal())?;
            columns.push(ColumnMeta::Scalar {
                name: Self::value_name(k),
                ty: ColumnType::Array(array),
            });
        }
        Ok(columns)
    }

    /// 出力列の公開名。`body` は改名する前の本文の結果列。
    pub(crate) fn output_names(&self, body: &[ColumnMeta]) -> Vec<String> {
        self.outputs
            .iter()
            .map(|output| match output {
                ArrayOutput::Column { index, alias } => alias.clone().unwrap_or_else(|| {
                    body.get(*index)
                        .map_or("", crate::sql::view_buffered::column_name)
                        .to_string()
                }),
                ArrayOutput::Array(name) => name.clone(),
            })
            .collect()
    }
}

/// 外側の処理の後の結果列へ公開名を戻す。
pub(crate) fn restore_names(columns: &mut [ColumnMeta], names: &[String]) {
    for (slot, name) in columns.iter_mut().zip(names) {
        *slot = meta_named(slot, name);
    }
}

/// 組み立て中の配列。
enum Builder {
    Text(Vec<Option<String>>),
    SmallInt(Vec<Option<i16>>),
    Integer(Vec<Option<i32>>),
    BigInt(Vec<Option<i64>>),
}

impl Builder {
    fn new(element: &ArrayElemType) -> Result<Self, SqlSurfaceError> {
        Ok(match element {
            ArrayElemType::Text | ArrayElemType::Varchar(_) => Builder::Text(Vec::new()),
            ArrayElemType::SmallInt => Builder::SmallInt(Vec::new()),
            ArrayElemType::Integer => Builder::Integer(Vec::new()),
            ArrayElemType::BigInt => Builder::BigInt(Vec::new()),
            _ => return Err(internal()),
        })
    }

    fn len(&self) -> usize {
        match self {
            Builder::Text(v) => v.len(),
            Builder::SmallInt(v) => v.len(),
            Builder::Integer(v) => v.len(),
            Builder::BigInt(v) => v.len(),
        }
    }

    /// 要素を足す。要素数・本文・文全体の量の上限は複製の前に検査する。
    fn push(&mut self, cell: &Cell, budget: &mut Budget) -> Result<(), SqlSurfaceError> {
        if self.len() >= MAX_ARRAY_AGG_ELEMENTS {
            return Err(too_large());
        }
        let payload = match cell {
            Cell::Text(s) => s.len(),
            _ => 0,
        };
        budget.payload = budget.payload.saturating_add(payload);
        if budget.payload > MAX_ARRAY_AGG_PAYLOAD_BYTES {
            return Err(too_large());
        }
        budget.charge(std::mem::size_of::<Option<String>>().saturating_add(payload))?;
        // 型は束縛で確かめ済み。食い違う値は NULL に落とさず内部エラーにする。
        let int = || integer(cell);
        match self {
            Builder::Text(v) => v.push(match cell {
                Cell::Null => None,
                Cell::Text(s) => Some(s.clone()),
                _ => return Err(internal()),
            }),
            Builder::SmallInt(v) => v.push(
                int()?
                    .map(|i| i16::try_from(i).map_err(|_| internal()))
                    .transpose()?,
            ),
            Builder::Integer(v) => v.push(
                int()?
                    .map(|i| i32::try_from(i).map_err(|_| internal()))
                    .transpose()?,
            ),
            Builder::BigInt(v) => v.push(
                int()?
                    .map(|i| i64::try_from(i).map_err(|_| internal()))
                    .transpose()?,
            ),
        }
        Ok(())
    }

    fn finish(self) -> ArrayValue {
        match self {
            Builder::Text(v) => ArrayValue::Text(v),
            Builder::SmallInt(v) => ArrayValue::SmallInt(v),
            Builder::Integer(v) => ArrayValue::Integer(v),
            Builder::BigInt(v) => ArrayValue::BigInt(v),
        }
    }
}

/// 文全体で作る配列の量（`statement`）と、作成中の 1 件の可変長本文（`payload`）。
#[derive(Default)]
pub(crate) struct Budget {
    statement: usize,
    payload: usize,
}

impl Budget {
    fn charge(&mut self, bytes: usize) -> Result<(), SqlSurfaceError> {
        self.statement = self.statement.saturating_add(bytes);
        if self.statement > MAX_ARRAY_AGG_STATEMENT_BYTES {
            return Err(too_large());
        }
        Ok(())
    }
}

/// 整数系のキーの値。NULL は `None`、ほかの variant は型検査の不変条件違反として内部エラー。
fn integer(cell: &Cell) -> Result<Option<i128>, SqlSurfaceError> {
    match cell {
        Cell::Null => Ok(None),
        Cell::Integer(v) => Ok(Some(i128::from(*v))),
        Cell::SignedInteger(v) => Ok(Some(i128::from(*v))),
        Cell::Oid(v) => Ok(Some(i128::from(*v))),
        _ => Err(internal()),
    }
}

/// 1 項目の配列を本文の全行ぶん作る。結合がある形は、内側の行を（絞り込み値, キー値）で索引してから
/// 要素の順に引く。同じ要素に複数の行が当たるときは内側の走査の順に並べる。NULL はどこにも当たらない。
pub(crate) fn evaluate_item(
    item: &ArraySubquery,
    element: &ArrayElemType,
    body: &QueryResult,
    inner: Option<&QueryResult>,
    budget: &mut Budget,
) -> Result<Vec<ArrayValue>, SqlSurfaceError> {
    let mut index: HashMap<(i128, i128), Vec<&Cell>> = HashMap::new();
    if item.lookup.is_some() {
        for row in &inner.ok_or_else(internal)?.rows {
            crate::interrupt::check()?;
            let [value, key, filter] = row.cells.as_slice() else {
                return Err(internal());
            };
            if let (Some(filter), Some(key)) = (integer(filter)?, integer(key)?) {
                index.entry((filter, key)).or_default().push(value);
            }
        }
    }
    let mut out = Vec::with_capacity(body.rows.len());
    for row in &body.rows {
        crate::interrupt::check()?;
        budget.payload = 0;
        budget.charge(ARRAY_FIXED_BYTES)?;
        let mut builder = Builder::new(element)?;
        let elements = match row.cells.get(item.array_col) {
            Some(Cell::Array(a)) => crate::sql::array_expand::element_cells(a)?,
            Some(Cell::Null) => Vec::new(),
            _ => return Err(internal()),
        };
        match &item.lookup {
            None => {
                for cell in &elements {
                    crate::interrupt::check()?;
                    builder.push(cell, budget)?;
                }
            }
            Some(lookup) => {
                let outer = row.cells.get(lookup.outer_col).ok_or_else(internal)?;
                if let Some(filter) = integer(outer)? {
                    for element in &elements {
                        crate::interrupt::check()?;
                        let Some(key) = integer(element)? else {
                            continue;
                        };
                        for value in index.get(&(filter, key)).into_iter().flatten() {
                            builder.push(value, budget)?;
                        }
                    }
                }
            }
        }
        out.push(builder.finish());
    }
    Ok(out)
}
