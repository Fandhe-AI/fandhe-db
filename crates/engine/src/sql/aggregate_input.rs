//! 集計入力の行ごとの評価ステージ（Issue #1808。親 #1807・SQL-57 ポインタ）。
//!
//! 役割: [`crate::sql::aggregate::Accumulator::observe`] 系が「走査中の 1 行から値を
//! 取り出す処理」と「アキュムレータへ値を渡す処理」を分けるための前段。
//! [`eval_aggregate_input`] が [`AggregateInput`] を 1 行分の [`AggregateRowValue`] に
//! 評価し、アキュムレータ側（`observe_value`／`observe_distinct`）は評価結果だけを
//! 受け取る。列参照は「評価結果が列の値そのものになる式」の特殊ケースとして
//! 同じ中間値へ写す。式引数（#1809）は、式の評価結果をこの中間値へ変換する腕を
//! 足すだけで既存の観測経路へ合流できる。
//!
//! 呼び出し文脈: `sql::aggregate`／`group_by`／`join::aggregate`／`window` の行ループが
//! RLS 可視性判定と TABLE-12 のテナント整合検査を通過した行についてだけ
//! `Accumulator::observe` を呼び、その内部から本モジュールが呼ばれる（呼び出し位置は
//! 変えていない）。式を含まない入力（Issue #3211）は `Accumulator::observe` が中間値を
//! 作らず直接観測し、取り出し・型検査は本モジュールの `cell_*` を共有する。型不一致は従来どおり [`accumulator_bug`]（XX000）で fail-closed に
//! 拒否し、受信データ経路のため添字アクセス・`unwrap` は使わない。

use std::borrow::Cow;

use crate::datetime::Interval;
use crate::numeric::Decimal;
use crate::row_codec::ScalarRef;
use crate::sql::aggregate::{accumulator_bug, RowVector};
use crate::sql::allowlist::SqlSurfaceError;
use crate::sql::expr_program::StackValue;
use crate::sql::parser::AggregateInput;
use crate::sql::udf_call::{self, ExprType, ExprValue};

/// 非 NULL を数えるだけの列型（`COUNT` 専用）。非 distinct 経路は型を確かめず
/// 数え、`COUNT(DISTINCT)` 経路だけが期待する型を確かめてキーを作る。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CountOnlyKind {
    Bool,
    Bytea,
    Enum,
    Uuid,
}

/// 1 行分の集計入力の評価結果。アキュムレータの入口（`observe_*`）と distinct
/// キーに 1 対 1 で対応させ、情報を落とさない。
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum AggregateRowValue<'a> {
    /// NULL（その行は集計対象外）。
    Null,
    /// 中身を見ない非 NULL（`*`・VECTOR 列の存在・ARRAY／JSON 列）。
    Present,
    Id(u64),
    /// 真偽値の式（`bool_and` 等の比較式入力。SQL-57・Issue #1805）。
    Bool(bool),
    /// TEXT。列参照は借用、式（関数結果）は所有（SQL-57・Issue #1809）。
    Text(Cow<'a, str>),
    /// `INTEGER`／`SMALLINT`。distinct キー長（4 バイト）を保つため BigInt と分ける。
    Int32(i32),
    Int64(i64),
    Float(f64),
    /// numeric の値と、列の宣言 scale（distinct キーの正準形に使う）。値の scale は
    /// 評価済みの行では列と異なりうる。
    Numeric(Decimal, u8),
    Date(i32),
    Timestamp(i64),
    Time(i64),
    TimestampTz(i64),
    Interval(Interval),
    /// `VECTOR` の値（`sum(<VECTOR>)`。SQL-72 (3)・Issue #2038）。列参照は行の埋め込みの借用、
    /// 式（`vec_div` 等）は所有。
    Vector(Cow<'a, [f32]>),
    /// `COUNT` 専用列の生の値（distinct 経路でだけ型を確かめる）。
    CountOnly {
        kind: CountOnlyKind,
        value: ScalarRef<'a>,
    },
}

/// 式木が実際に embedding へ到達する場合のみ `vector.values` を要求して返す
/// （`ReferencedColumns::derive` と同じ判定関数）。未デコードは導出漏れという
/// 実装バグとして fail-closed に拒否する。
fn expr_embedding<'v>(
    source: &udf_call::BoundExpr,
    vector: &RowVector<'v>,
    kind: &'static str,
) -> Result<&'v [f32], SqlSurfaceError> {
    if !udf_call::references_embedding(source) {
        return Ok(&[]);
    }
    match vector.values {
        Some(v) => Ok(v),
        None => Err(accumulator_bug(match kind {
            "BoolExpr" => {
                "BoolExpr references the VECTOR column but the row's embedding was not decoded"
            }
            "VectorExpr" => {
                "VectorExpr references the VECTOR column but the row's embedding was not decoded"
            }
            "ScalarExpr" => {
                "ScalarExpr references the VECTOR column but the row's embedding was not decoded"
            }
            _ => "TypedExpr references the VECTOR column but the row's embedding was not decoded",
        })),
    }
}

/// 走査済み行から `index` 番目の列を取り出す（範囲外・NULL は `None`）。
/// 受信データ経路のため添字アクセスは使わない。
#[inline(always)]
pub(crate) fn cell_at<'a>(
    scanned: &'a [Option<ScalarRef<'a>>],
    index: usize,
) -> Option<ScalarRef<'a>> {
    scanned.get(index).copied().flatten()
}

/// 列の型検査つき取り出しを 1 か所に集約する（Issue #3211）。
/// 従来の 2 段経路（[`eval_aggregate_input`]）と、式を含まない入力を中間値なしで
/// 観測する 1 段経路（`Accumulator::observe`）の両方から使い、型不一致の拒否
/// （[`accumulator_bug`]・XX000）の文言と条件が 2 経路でずれないようにする。
macro_rules! typed_cell {
    ($name:ident, $ret:ty, $as:ident, $msg:expr) => {
        #[inline(always)]
        pub(crate) fn $name<'a>(
            scanned: &'a [Option<ScalarRef<'a>>],
            index: usize,
        ) -> Result<Option<$ret>, SqlSurfaceError> {
            match cell_at(scanned, index) {
                Some(v) => v.$as().map(Some).ok_or_else(|| accumulator_bug($msg)),
                None => Ok(None),
            }
        }
    };
}

typed_cell!(
    cell_date,
    i32,
    as_date,
    "DateColumn observed a ScalarRef that is not Date"
);
typed_cell!(
    cell_timestamp,
    i64,
    as_timestamp,
    "TimestampColumn observed a ScalarRef that is not Timestamp"
);
typed_cell!(
    cell_time,
    i64,
    as_time,
    "TimeColumn observed a ScalarRef that is not Time"
);
typed_cell!(
    cell_interval,
    Interval,
    as_interval,
    "IntervalColumn observed a ScalarRef that is not Interval"
);
typed_cell!(
    cell_timestamptz,
    i64,
    as_timestamptz,
    "TimestampTzColumn observed a ScalarRef that is not TimestampTz"
);

/// `INTEGER`／`SMALLINT` 列の値。
#[inline(always)]
pub(crate) fn cell_i32<'a>(
    scanned: &'a [Option<ScalarRef<'a>>],
    index: usize,
) -> Result<Option<i32>, SqlSurfaceError> {
    match cell_at(scanned, index) {
        Some(ScalarRef::Integer(v)) => Ok(Some(v)),
        Some(_) => Err(accumulator_bug(
            "IntegerColumn observed a ScalarRef that is not Integer",
        )),
        None => Ok(None),
    }
}

/// `BIGINT` 列の値。
#[inline(always)]
pub(crate) fn cell_i64<'a>(
    scanned: &'a [Option<ScalarRef<'a>>],
    index: usize,
) -> Result<Option<i64>, SqlSurfaceError> {
    match cell_at(scanned, index) {
        Some(ScalarRef::BigInt(v)) => Ok(Some(v)),
        Some(_) => Err(accumulator_bug(
            "BigIntColumn observed a ScalarRef that is not BigInt",
        )),
        None => Ok(None),
    }
}

/// `REAL` 列の値（f64 へ拡張）。
#[inline(always)]
pub(crate) fn cell_real<'a>(
    scanned: &'a [Option<ScalarRef<'a>>],
    index: usize,
) -> Result<Option<f64>, SqlSurfaceError> {
    match cell_at(scanned, index) {
        Some(ScalarRef::Real(v)) => Ok(Some(f64::from(v))),
        Some(_) => Err(accumulator_bug(
            "RealColumn observed a ScalarRef that is not Real",
        )),
        None => Ok(None),
    }
}

/// `DOUBLE PRECISION` 列の値。
#[inline(always)]
pub(crate) fn cell_double<'a>(
    scanned: &'a [Option<ScalarRef<'a>>],
    index: usize,
) -> Result<Option<f64>, SqlSurfaceError> {
    match cell_at(scanned, index) {
        Some(ScalarRef::Double(v)) => Ok(Some(v)),
        Some(_) => Err(accumulator_bug(
            "DoubleColumn observed a ScalarRef that is not Double",
        )),
        None => Ok(None),
    }
}

/// `NUMERIC` 列の値。保存列の scale は列の scale と一致するが、評価済みの行（`avg` の結果など）
/// は値ごとに異なるため、scale の桁合わせは累積器が行う。
#[inline(always)]
pub(crate) fn cell_numeric<'a>(
    scanned: &'a [Option<ScalarRef<'a>>],
    index: usize,
) -> Result<Option<Decimal>, SqlSurfaceError> {
    match cell_at(scanned, index) {
        Some(ScalarRef::Numeric(d)) => Ok(Some(d)),
        Some(_) => Err(accumulator_bug(
            "NumericColumn observed a ScalarRef that is not Numeric",
        )),
        None => Ok(None),
    }
}

/// `input` を 1 行分評価する。`scanned`／`vector`／`scratch` の意味は
/// [`crate::sql::aggregate::Accumulator::observe`] と同じ。
pub(crate) fn eval_aggregate_input<'a>(
    input: &AggregateInput,
    id: u64,
    vector: &RowVector<'a>,
    scanned: &'a [Option<ScalarRef<'a>>],
    scratch: &mut Vec<StackValue>,
) -> Result<AggregateRowValue<'a>, SqlSurfaceError> {
    use AggregateRowValue as V;
    let cell = |index: &usize| cell_at(scanned, *index);
    let count_only = |index: &usize, kind: CountOnlyKind| match cell(index) {
        Some(value) => V::CountOnly { kind, value },
        None => V::Null,
    };
    Ok(match input {
        AggregateInput::StringAgg(_) => {
            return Err(accumulator_bug(
                "string_agg input observed by a non-string_agg accumulator",
            ))
        }
        AggregateInput::ArrayAgg(_) => {
            return Err(accumulator_bug(
                "array_agg input observed by a non-array_agg accumulator",
            ))
        }
        // `GROUPING()`（Issue #1823）は行を観測しない擬似集計。値は `finish_groups` が計算し、
        // 累積器は何も保持しないため「行あり」だけを渡す（`Accumulator::Grouping` は無視する）。
        AggregateInput::AllVisible | AggregateInput::GroupingKeys(_) => V::Present,
        // `row.embedding` が空 = 未設定（NULL）という既存契約。`dim` だけで判定する。
        AggregateInput::VectorColumnPresence => {
            if vector.dim == 0 {
                V::Null
            } else {
                V::Present
            }
        }
        // SQL-72 (3)・Issue #2038: `dim == 0` は NULL。未デコード（導出漏れ）は fail-closed。
        AggregateInput::VectorColumn { .. } => {
            if vector.dim == 0 {
                V::Null
            } else {
                match vector.values {
                    Some(v) => V::Vector(Cow::Borrowed(v)),
                    None => {
                        return Err(accumulator_bug(
                            "VectorColumn observed a row whose embedding was not decoded",
                        ))
                    }
                }
            }
        }
        AggregateInput::VectorExpr {
            source, program, ..
        } => {
            let embedding = expr_embedding(source, vector, "VectorExpr")?;
            match program.eval(id, embedding, scanned, scratch)? {
                ExprValue::Vector(c) => V::Vector(c),
                ExprValue::Null => V::Null,
                _ => {
                    return Err(accumulator_bug(
                        "vector-typed BoundExpr evaluated to a non-vector value",
                    ))
                }
            }
        }
        AggregateInput::IdU64 => V::Id(id),
        // TEXT 以外は NULL 扱い（従来どおりの寛容さ）。
        AggregateInput::TextColumn(index) | AggregateInput::CollatedTextColumn { index, .. } => {
            match cell(index).and_then(|v| v.as_text()) {
                Some(s) => V::Text(Cow::Borrowed(s)),
                None => V::Null,
            }
        }
        AggregateInput::BooleanColumn(index) => count_only(index, CountOnlyKind::Bool),
        AggregateInput::ByteaColumn(index) => count_only(index, CountOnlyKind::Bytea),
        AggregateInput::EnumColumn(index) => count_only(index, CountOnlyKind::Enum),
        AggregateInput::UuidColumn(index) => count_only(index, CountOnlyKind::Uuid),
        AggregateInput::ArrayColumn(index) | AggregateInput::JsonColumn(index) => {
            if cell(index).is_some() {
                V::Present
            } else {
                V::Null
            }
        }
        AggregateInput::DateColumn(index) => cell_date(scanned, *index)?.map_or(V::Null, V::Date),
        AggregateInput::TimestampColumn(index) => {
            cell_timestamp(scanned, *index)?.map_or(V::Null, V::Timestamp)
        }
        AggregateInput::TimeColumn(index) => cell_time(scanned, *index)?.map_or(V::Null, V::Time),
        AggregateInput::IntervalColumn(index) => {
            cell_interval(scanned, *index)?.map_or(V::Null, V::Interval)
        }
        AggregateInput::TimestampTzColumn(index) => {
            cell_timestamptz(scanned, *index)?.map_or(V::Null, V::TimestampTz)
        }
        AggregateInput::IntegerColumn(index) | AggregateInput::SmallIntColumn(index) => {
            cell_i32(scanned, *index)?.map_or(V::Null, V::Int32)
        }
        AggregateInput::BigIntColumn(index) => cell_i64(scanned, *index)?.map_or(V::Null, V::Int64),
        AggregateInput::RealColumn(index) => cell_real(scanned, *index)?.map_or(V::Null, V::Float),
        AggregateInput::DoubleColumn(index) => {
            cell_double(scanned, *index)?.map_or(V::Null, V::Float)
        }
        AggregateInput::NumericColumn { index, scale, .. } => {
            cell_numeric(scanned, *index)?.map_or(V::Null, |d| V::Numeric(d, *scale))
        }
        AggregateInput::BoolExpr { source, program } => {
            let embedding = expr_embedding(source, vector, "BoolExpr")?;
            match program.eval(id, embedding, scanned, scratch)? {
                ExprValue::Bool(b) => V::Bool(b),
                // 比較の片側が NULL の行は集計対象外（3 値論理の UNKNOWN を無視する）。
                ExprValue::Null => V::Null,
                _ => {
                    return Err(accumulator_bug(
                        "boolean-typed BoundExpr evaluated to a non-boolean value",
                    ))
                }
            }
        }
        AggregateInput::ScalarExpr { source, program } => {
            let embedding = expr_embedding(source, vector, "ScalarExpr")?;
            match program.eval(id, embedding, scanned, scratch)? {
                ExprValue::Scalar(v) => V::Float(v),
                // NULL は集計対象から除外する（SQL-26 の共有契約）。
                ExprValue::Null => V::Null,
                // 束縛段が `ExprType::Scalar` のみを束縛するため到達しない。
                _ => {
                    return Err(accumulator_bug(
                        "scalar-typed BoundExpr evaluated to a non-scalar value",
                    ))
                }
            }
        }
        // SQL-57・Issue #1809: Scalar 以外の式。評価結果が束縛時の型 `ty` と一致しなければ
        // 黙って縮退せず fail-closed に拒否する。NULL は集計対象外。
        AggregateInput::TypedExpr {
            source,
            program,
            ty,
        } => {
            let embedding = expr_embedding(source, vector, "TypedExpr")?;
            match (ty, program.eval(id, embedding, scanned, scratch)?) {
                (_, ExprValue::Null) => V::Null,
                (ExprType::Text, ExprValue::Text(s)) => V::Text(s),
                (ExprType::Bool, ExprValue::Bool(b)) => V::Bool(b),
                (ExprType::Date, ExprValue::Date(v)) => V::Date(v),
                (ExprType::Timestamp, ExprValue::Timestamp(v)) => V::Timestamp(v),
                (ExprType::Time, ExprValue::Time(v)) => V::Time(v),
                (ExprType::TimestampTz, ExprValue::TimestampTz(v)) => V::TimestampTz(v),
                _ => {
                    return Err(accumulator_bug(
                        "typed BoundExpr evaluated to a value that does not match its bound type",
                    ))
                }
            }
        }
    })
}

impl AggregateRowValue<'_> {
    /// `COUNT(DISTINCT)` の正準化キー（SQL-25 (c)・TASK-209）。バイト表現は
    /// `DistinctBudget` の計上量を決めるため変えてはならない。`Null` は `None`。
    pub(crate) fn distinct_key(&self) -> Result<Option<Vec<u8>>, SqlSurfaceError> {
        use crate::sql::distinct::canon_f64;
        Ok(match self {
            AggregateRowValue::Null => None,
            AggregateRowValue::Present => {
                return Err(accumulator_bug(
                    "COUNT(DISTINCT) accumulator observed an input type that bind-time resolution should have rejected",
                ))
            }
            // `sum(DISTINCT <vector>)` は束縛段が `22000` で拒否済みで到達しない（Issue #2038・#3263）。
            AggregateRowValue::Vector(_) => {
                return Err(accumulator_bug(
                    "COUNT(DISTINCT) accumulator observed a VECTOR value",
                ))
            }
            AggregateRowValue::Id(id) => Some(id.to_be_bytes().to_vec()),
            AggregateRowValue::Bool(b) => Some(vec![u8::from(*b)]),
            AggregateRowValue::Text(s) => {
                crate::sql::expr_program::reserve_row_alloc(s.len())?;
                crate::sql::expr_program::note_value_copy(s.len());
                Some(s.as_bytes().to_vec())
            }
            AggregateRowValue::Int32(v) => Some(v.to_be_bytes().to_vec()),
            AggregateRowValue::Int64(v) => Some(v.to_be_bytes().to_vec()),
            AggregateRowValue::Float(v) => Some(canon_f64(*v).to_vec()),
            // 列の scale へ損失なく直せる値は 16 バイト。直せない値は末尾の 0 を除いた
            // unscaled 値と scale の 17 バイト（長さが違うので衝突しない）。
            AggregateRowValue::Numeric(d, column_scale) if d.scale() == *column_scale => {
                Some(d.unscaled().to_be_bytes().to_vec())
            }
            AggregateRowValue::Numeric(d, column_scale) => {
                Some(match crate::numeric::unscaled_at_scale(d, *column_scale) {
                    Some(v) => v.to_be_bytes().to_vec(),
                    None => {
                        let (mut unscaled, mut scale) = (d.unscaled(), d.scale());
                        while scale > 0 && unscaled % 10 == 0 {
                            unscaled /= 10;
                            scale -= 1;
                        }
                        let mut key = unscaled.to_be_bytes().to_vec();
                        key.push(scale);
                        key
                    }
                })
            }
            AggregateRowValue::Date(v) => Some(v.to_be_bytes().to_vec()),
            AggregateRowValue::Timestamp(v)
            | AggregateRowValue::Time(v)
            | AggregateRowValue::TimestampTz(v) => Some(v.to_be_bytes().to_vec()),
            // 正規化キー（16 バイト）。`1 mon` と `30 days` は同じキー（Issue #1580）。
            AggregateRowValue::Interval(v) => {
                Some(crate::datetime::interval_cmp_key(v).to_be_bytes().to_vec())
            }
            AggregateRowValue::CountOnly { kind, value } => Some(match (kind, value) {
                (CountOnlyKind::Bool, ScalarRef::Bool(b)) => vec![u8::from(*b)],
                (CountOnlyKind::Bytea, ScalarRef::Bytes(b)) => {
                    crate::sql::expr_program::reserve_row_alloc(b.len())?;
                    crate::sql::expr_program::note_value_copy(b.len());
                    b.to_vec()
                }
                (CountOnlyKind::Enum, ScalarRef::Enum(s)) => {
                    crate::sql::expr_program::reserve_row_alloc(s.len())?;
                    crate::sql::expr_program::note_value_copy(s.len());
                    s.as_bytes().to_vec()
                }
                (CountOnlyKind::Uuid, ScalarRef::Uuid(u)) => u.as_bytes().to_vec(),
                (kind, _) => {
                    return Err(accumulator_bug(match kind {
                        CountOnlyKind::Bool => {
                            "BooleanColumn observed a ScalarRef that is not Bool (distinct)"
                        }
                        CountOnlyKind::Bytea => {
                            "ByteaColumn observed a ScalarRef that is not Bytes (distinct)"
                        }
                        CountOnlyKind::Enum => {
                            "EnumColumn observed a ScalarRef that is not Enum (distinct)"
                        }
                        CountOnlyKind::Uuid => {
                            "UuidColumn observed a ScalarRef that is not Uuid (distinct)"
                        }
                    }))
                }
            }),
        })
    }
}

#[cfg(test)]
mod tests {
    //! 評価ステージの回帰テスト（Issue #1808。SQL-57 ポインタ）。型検査の厳しさと
    //! distinct キーのバイト長が従来どおりであることを固定する。
    use super::*;

    const VEC: RowVector<'static> = RowVector {
        dim: 0,
        values: None,
    };

    fn eval<'a>(
        input: &AggregateInput,
        scanned: &'a [Option<ScalarRef<'a>>],
    ) -> Result<AggregateRowValue<'a>, SqlSurfaceError> {
        eval_aggregate_input(input, 7, &VEC, scanned, &mut Vec::new())
    }

    #[test]
    fn typed_columns_map_to_values_and_null() {
        let row = [
            Some(ScalarRef::Integer(5)),
            None,
            Some(ScalarRef::BigInt(9)),
        ];
        assert_eq!(
            eval(&AggregateInput::IntegerColumn(0), &row).unwrap(),
            AggregateRowValue::Int32(5)
        );
        assert_eq!(
            eval(&AggregateInput::IntegerColumn(1), &row).unwrap(),
            AggregateRowValue::Null
        );
        assert_eq!(
            eval(&AggregateInput::BigIntColumn(2), &row).unwrap(),
            AggregateRowValue::Int64(9)
        );
        assert_eq!(
            eval(&AggregateInput::IdU64, &row).unwrap(),
            AggregateRowValue::Id(7)
        );
    }

    #[test]
    fn type_mismatch_is_fail_closed_but_text_is_lenient() {
        let row = [Some(ScalarRef::Text("a")), Some(ScalarRef::Integer(1))];
        assert!(eval(&AggregateInput::IntegerColumn(0), &row).is_err());
        assert!(eval(&AggregateInput::BigIntColumn(1), &row).is_err());
        assert_eq!(
            eval(&AggregateInput::TextColumn(1), &row).unwrap(),
            AggregateRowValue::Null
        );
        assert_eq!(
            eval(&AggregateInput::TextColumn(0), &row).unwrap(),
            AggregateRowValue::Text(Cow::Borrowed("a"))
        );
    }

    #[test]
    fn count_only_defers_type_check_to_distinct() {
        let row = [Some(ScalarRef::Integer(1))];
        let v = eval(&AggregateInput::BooleanColumn(0), &row).unwrap();
        assert!(matches!(v, AggregateRowValue::CountOnly { .. }));
        assert!(v.distinct_key().is_err());
        let ok = AggregateRowValue::CountOnly {
            kind: CountOnlyKind::Bool,
            value: ScalarRef::Bool(true),
        };
        assert_eq!(ok.distinct_key().unwrap(), Some(vec![1]));
    }

    #[test]
    fn distinct_key_lengths_are_unchanged() {
        let len = |v: AggregateRowValue<'_>| v.distinct_key().unwrap().map(|k| k.len());
        assert_eq!(len(AggregateRowValue::Int32(1)), Some(4));
        assert_eq!(len(AggregateRowValue::Int64(1)), Some(8));
        assert_eq!(len(AggregateRowValue::Id(1)), Some(8));
        let numeric = |unscaled, scale| {
            AggregateRowValue::Numeric(Decimal::from_parts(unscaled, scale).unwrap(), 2)
        };
        assert_eq!(len(numeric(1, 2)), Some(16));
        assert_eq!(len(numeric(1, 3)), Some(17));
        assert_eq!(
            numeric(10, 1).distinct_key().unwrap(),
            numeric(100, 2).distinct_key().unwrap()
        );
        assert_eq!(
            numeric(1230, 4).distinct_key().unwrap(),
            numeric(123, 3).distinct_key().unwrap()
        );
        assert_eq!(len(AggregateRowValue::Date(1)), Some(4));
        assert_eq!(len(AggregateRowValue::Time(1)), Some(8));
        assert_eq!(len(AggregateRowValue::Null), None);
        assert!(AggregateRowValue::Present.distinct_key().is_err());
    }

    #[test]
    fn vector_presence_follows_dim() {
        let present = RowVector {
            dim: 3,
            values: None,
        };
        let mut s = Vec::new();
        assert_eq!(
            eval_aggregate_input(
                &AggregateInput::VectorColumnPresence,
                1,
                &present,
                &[],
                &mut s
            )
            .unwrap(),
            AggregateRowValue::Present
        );
        assert_eq!(
            eval(&AggregateInput::VectorColumnPresence, &[]).unwrap(),
            AggregateRowValue::Null
        );
    }

    #[test]
    fn owned_and_borrowed_text_share_the_distinct_key() {
        let borrowed = AggregateRowValue::Text(Cow::Borrowed("ab"));
        let owned = AggregateRowValue::Text(Cow::Owned("ab".to_string()));
        assert_eq!(borrowed, owned);
        assert_eq!(
            borrowed.distinct_key().unwrap(),
            owned.distinct_key().unwrap()
        );
        assert_eq!(owned.distinct_key().unwrap(), Some(b"ab".to_vec()));
    }

    /// Issue #2038・SQL-72 (3): `sum(<VECTOR 列>)` の入力評価。`dim == 0` は NULL（埋め込み未設定）、
    /// 未デコードの非 NULL 行は導出漏れとして fail-closed、`distinct_key` は到達しない。
    #[test]
    fn vector_column_maps_null_borrowed_and_undecoded() {
        let input = AggregateInput::VectorColumn { dim: 2 };
        fn eval_with<'a>(
            input: &AggregateInput,
            vector: &RowVector<'a>,
        ) -> Result<AggregateRowValue<'a>, SqlSurfaceError> {
            eval_aggregate_input(input, 7, vector, &[], &mut Vec::new())
        }
        let null = RowVector {
            dim: 0,
            values: None,
        };
        assert_eq!(eval_with(&input, &null).unwrap(), AggregateRowValue::Null);
        let values = [1.0f32, 2.0];
        let decoded = RowVector {
            dim: 2,
            values: Some(&values),
        };
        assert_eq!(
            eval_with(&input, &decoded).unwrap(),
            AggregateRowValue::Vector(Cow::Borrowed(&values[..]))
        );
        let undecoded = RowVector {
            dim: 2,
            values: None,
        };
        assert!(eval_with(&input, &undecoded).is_err());
        assert!(AggregateRowValue::Vector(Cow::Borrowed(&values[..]))
            .distinct_key()
            .is_err());
    }
}
