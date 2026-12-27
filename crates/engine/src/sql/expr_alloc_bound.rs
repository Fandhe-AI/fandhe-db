//! 式評価の 1 ステップが新しく確保しうるバイト数の上界（Issue #4532）。
//!
//! [`super::expr_program::ExprProgram::eval_within`] が各ステップの **前** に呼び、共有予算の残量を
//! 超える確保を始めないために使う。上界は各関数が作る値の大きさ（と、`substr` のような同じ大きさの
//! 作業領域）であり、アロケータの余剰容量や JSON の構文木のような関数内部の作業領域は含まない。
//! variant を足したときに漏れないよう、`BuiltinFn` と `BoundExpr` は全列挙する。

use super::array_fn::ArrayFnKind;
use super::cast_value::{CastDst, CastFn, CastSrc};
use super::udf_call::{BoundExpr, BuiltinFn, JsonAccessRhs, JsonModifyRhs, JsonPredicateRhs};
use crate::row_codec::ScalarRef;

/// 配列の要素 1 個あたりの管理領域の上界（`ArrayValue::approx_heap_bytes` のスロット以上）。
const ARRAY_SLOT_BYTES: usize = 64;

/// 1 値の確保の上界。TEXT／JSON／BYTEA／配列本文の上限に、配列の要素スロット分を足した値。
pub(super) const MAX_VALUE_BYTES: usize = crate::row_codec::MAX_SCALAR_PAYLOAD_LEN as usize
    + crate::catalog::MAX_ARRAY_ELEMENTS as usize * ARRAY_SLOT_BYTES;

/// 固定長の型を文字列へ描画した結果の上界。
const SCALAR_TEXT_BYTES: usize = 256;

/// 引数 1 個について上界の計算に使う情報。`text`・`num` は実値が手元にあるときだけ持つ。
#[derive(Clone, Copy, Default)]
pub(super) struct AllocArg<'a> {
    pub(super) bytes: usize,
    pub(super) text: Option<&'a str>,
    pub(super) num: Option<f64>,
}

impl<'a> AllocArg<'a> {
    pub(super) fn sized(bytes: usize) -> Self {
        Self {
            bytes,
            ..Self::default()
        }
    }

    pub(super) fn of_text(s: &'a str) -> Self {
        Self {
            bytes: s.len(),
            text: Some(s),
            num: None,
        }
    }
}

/// 行の列値を所有値へ展開したときの上界。
pub(super) fn column_arg<'a>(row: &[Option<ScalarRef<'a>>], index: usize) -> AllocArg<'a> {
    let Some(Some(v)) = row.get(index) else {
        return AllocArg::default();
    };
    match *v {
        ScalarRef::Text(s) => AllocArg::of_text(s),
        ScalarRef::Json(s) | ScalarRef::Enum(s) => AllocArg::sized(s.len()),
        ScalarRef::Bytes(b) | ScalarRef::Int8Vec(b) => AllocArg::sized(b.len().saturating_mul(4)),
        ScalarRef::HalfVec(b) => AllocArg::sized(b.len().saturating_mul(2)),
        ScalarRef::Array(_) | ScalarRef::SparseVec(_) | ScalarRef::Bit(_) => {
            AllocArg::sized(MAX_VALUE_BYTES)
        }
        ScalarRef::Integer(n) => AllocArg {
            num: Some(f64::from(n)),
            ..AllocArg::default()
        },
        ScalarRef::BigInt(n) => AllocArg {
            num: Some(n as f64),
            ..AllocArg::default()
        },
        ScalarRef::Real(_)
        | ScalarRef::Double(_)
        | ScalarRef::Bool(_)
        | ScalarRef::Date(_)
        | ScalarRef::Timestamp(_)
        | ScalarRef::Time(_)
        | ScalarRef::TimestampTz(_)
        | ScalarRef::Interval(_)
        | ScalarRef::Numeric(_)
        | ScalarRef::Uuid(_) => AllocArg::default(),
    }
}

/// 大文字・小文字変換の上界。ASCII は長さが変わらず、それ以外は最大 3 倍。
fn case_mapped(a: AllocArg<'_>) -> usize {
    if a.text.is_some_and(str::is_ascii) {
        a.bytes
    } else {
        a.bytes.saturating_mul(3)
    }
}

/// `lpad`／`rpad` の上界。長さ引数が分からなければ 1 値の上限。
fn padded(s: AllocArg<'_>, len: AllocArg<'_>, fill_width: usize) -> usize {
    match len.num {
        Some(n) if n <= 0.0 => 0,
        // `as usize` は飽和変換なので、巨大な指定は 1 値の上限へ丸まる。
        Some(n) => s
            .bytes
            .saturating_add((n as usize).saturating_mul(fill_width))
            .min(MAX_VALUE_BYTES),
        None => MAX_VALUE_BYTES,
    }
}

fn replaced(s: AllocArg<'_>, from: AllocArg<'_>, to: AllocArg<'_>) -> usize {
    let (Some(text), Some(from), Some(to)) = (s.text, from.text, to.text) else {
        return MAX_VALUE_BYTES;
    };
    if from.is_empty() {
        return text.len();
    }
    let n = text.matches(from).count();
    text.len()
        .saturating_sub(n.saturating_mul(from.len()))
        .saturating_add(n.saturating_mul(to.len()))
}

fn cast_bound(c: CastFn, a: AllocArg<'_>) -> usize {
    match c.to {
        CastDst::Int2
        | CastDst::Int4
        | CastDst::Int8
        | CastDst::Float4
        | CastDst::Float8
        | CastDst::Numeric(_)
        | CastDst::Bool
        | CastDst::Date
        | CastDst::Time
        | CastDst::Timestamp
        | CastDst::TimestampTz
        | CastDst::Interval
        | CastDst::Uuid
        | CastDst::Oid
        | CastDst::Reg(_) => 0,
        CastDst::Text | CastDst::Varchar(_) | CastDst::Bpchar(_) => {
            let base = match c.from {
                CastSrc::Text | CastSrc::Json | CastSrc::Jsonb => a.bytes,
                CastSrc::Bytea => a.bytes.saturating_mul(2).saturating_add(2),
                CastSrc::Array(_) => MAX_VALUE_BYTES,
                CastSrc::Int2
                | CastSrc::Int4
                | CastSrc::Int8
                | CastSrc::Float4
                | CastSrc::Float8
                | CastSrc::Numeric
                | CastSrc::Bool
                | CastSrc::Date
                | CastSrc::Time
                | CastSrc::Timestamp
                | CastSrc::TimestampTz
                | CastSrc::Interval
                | CastSrc::Uuid
                | CastSrc::Oid
                | CastSrc::Reg(_) => SCALAR_TEXT_BYTES,
            };
            match c.to {
                // `bpchar(n)` は空白で `n` 文字まで埋める。
                CastDst::Bpchar(n) => base
                    .saturating_add(usize::try_from(n).unwrap_or(usize::MAX))
                    .min(MAX_VALUE_BYTES),
                _ => base,
            }
        }
        // 文字列表現の復号は入力より長くならない。
        CastDst::Bytea if matches!(c.from, CastSrc::Text | CastSrc::Bytea) => a.bytes,
        CastDst::Json | CastDst::Jsonb | CastDst::Bytea | CastDst::Array(_) => MAX_VALUE_BYTES,
    }
}

/// 組み込み関数 1 呼び出しが作る値の上界。
pub(super) fn builtin_bound(f: BuiltinFn, args: &[AllocArg<'_>]) -> usize {
    use BuiltinFn as B;
    let arg = |i: usize| args.get(i).copied().unwrap_or_default();
    match f {
        B::VecDiv | B::L2Normalize | B::Subvector => arg(0).bytes,
        B::BinaryQuantize => arg(0).bytes.div_ceil(32),
        B::Lower | B::Upper | B::Initcap => case_mapped(arg(0)),
        B::Md5 => 32,
        B::Trim | B::Reverse | B::Left | B::Right | B::SplitPart | B::BpcharToText => arg(0).bytes,
        // `substr` は文字の配列（1 文字 4 バイト）を作ってから切り出す。
        B::Substr2 | B::Substr3 => arg(0).bytes.saturating_mul(5),
        B::Lpad2 | B::Rpad2 => padded(arg(0), arg(1), 1),
        B::Lpad3 | B::Rpad3 => {
            let width = if arg(2).text.is_some_and(str::is_ascii) {
                1
            } else {
                4
            };
            padded(arg(0), arg(1), width)
        }
        B::TsHeadline2(limits) | B::TsHeadline3(limits) => limits.max_output_bytes(),
        B::Concat2 | B::TextConcat => arg(0).bytes.saturating_add(arg(1).bytes),
        B::Replace => replaced(arg(0), arg(1), arg(2)),
        B::Cast(c) => cast_bound(c, arg(0)),
        B::L2Distance
        | B::CosineDistance
        | B::InnerProduct
        | B::L1Distance
        | B::VecNorm
        | B::VecSum
        | B::VectorDims
        | B::HammingDistance
        | B::JaccardDistance
        | B::Length
        | B::Position
        | B::Abs
        | B::Round1
        | B::Round2
        | B::Trunc1
        | B::Trunc2
        | B::Floor
        | B::Ceil
        | B::Mod
        | B::Power
        | B::Sqrt
        | B::Ln
        | B::Log1
        | B::Log2
        | B::Exp
        | B::Sign
        | B::DatePart(_)
        | B::TimePart(_)
        | B::IntervalPart(_)
        | B::IntervalTrunc(_)
        | B::JustifyHours
        | B::JustifyDays
        | B::JustifyInterval
        | B::DateTrunc(_)
        | B::DatePartTz(_)
        | B::DateTruncTz(_)
        | B::DateTruncTzZone(_)
        | B::TimestampToTstz
        | B::TstzToTimestamp
        | B::DateToTstz
        | B::TstzToDate
        | B::AtZoneToTstz
        | B::AtZoneToTimestamp
        | B::AtLocalToTstz
        | B::DateToTimestamp
        | B::TypedArith(..)
        | B::ExactIntArith(..)
        | B::ExactIntCompare(_)
        | B::NumericArith(_)
        | B::NumericCompare(_)
        | B::OidCompare(_)
        | B::NumericFn(_)
        | B::ClockTimestamp
        | B::TextCompare(..) => 0,
    }
}

/// 木評価に委ねる部分木の上界。戻り値は `(結果の値の大きさ, 評価中に同時に持ちうる合計)`。
/// 後者は各節の値がすべて同時に残るものとして足し合わせる。
pub(super) fn subtree_bound(expr: &BoundExpr, row: &[Option<ScalarRef<'_>>]) -> (usize, usize) {
    use BoundExpr as E;
    // 子の (結果の最大, 結果の和, 保持の和)。
    let fold = |children: &[&BoundExpr]| {
        children
            .iter()
            .fold((0usize, 0usize, 0usize), |(max, sum, held), c| {
                let (out, peak) = subtree_bound(c, row);
                (
                    max.max(out),
                    sum.saturating_add(out),
                    held.saturating_add(peak),
                )
            })
    };
    let node = |out: usize, held: usize| (out, held.saturating_add(out));
    let fixed = |children: &[&BoundExpr]| node(0, fold(children).2);
    let widest = |children: &[&BoundExpr]| {
        let (max, _, held) = fold(children);
        node(max, held)
    };
    let capped = |children: &[&BoundExpr]| node(MAX_VALUE_BYTES, fold(children).2);
    match expr {
        E::Number(_)
        | E::IdRef
        | E::IdCompare { .. }
        | E::CorrelatedExists(_)
        | E::VectorRef
        | E::VectorDistance { .. }
        | E::Int8VecDistance { .. }
        | E::HalfVecDistance { .. }
        | E::Null
        | E::Date(_)
        | E::Timestamp(_)
        | E::Time(_)
        | E::TimestampTz(_)
        | E::Interval(_)
        | E::IntervalColumnRef { .. }
        | E::DateColumnRef { .. }
        | E::TimestampColumnRef { .. }
        | E::TimeColumnRef { .. }
        | E::TimestampTzColumnRef { .. }
        | E::ColumnRef { .. }
        | E::Numeric(_)
        | E::DecimalColumnRef { .. }
        | E::BoolColumnRef { .. }
        | E::UuidColumnRef { .. } => (0, 0),
        E::Text(s) | E::JsonbLiteral(s) => node(s.len(), 0),
        E::VectorLiteral(v) => node(v.len().saturating_mul(4), 0),
        E::BitLiteral(b) => node(
            usize::try_from(b.bit_len().div_ceil(8)).unwrap_or(usize::MAX),
            0,
        ),
        E::TextColumnRef { index }
        | E::HalfVecColumnRef { index }
        | E::BitColumnRef { index }
        | E::JsonbColumnRef { index }
        | E::JsonColumnRef { index }
        | E::ByteaColumnRef { index }
        | E::ArrayColumnRef { index } => node(column_arg(row, *index).bytes, 0),
        E::CorrelatedScalar(_) => node(MAX_VALUE_BYTES, 0),
        E::Builtin { f, args } => {
            let mut held = 0usize;
            let infos: Vec<AllocArg<'_>> = args
                .iter()
                .map(|a| {
                    let (out, peak) = subtree_bound(a, row);
                    held = held.saturating_add(peak);
                    // リテラル引数は実値を使って上界を絞る。
                    match a {
                        E::Text(s) => AllocArg::of_text(s),
                        E::Number(n) => AllocArg {
                            num: Some(*n),
                            ..AllocArg::default()
                        },
                        _ => AllocArg::sized(out),
                    }
                })
                .collect();
            node(builtin_bound(*f, &infos), held)
        }
        E::Binary { lhs, rhs, .. } => widest(&[lhs, rhs]),
        E::WasmCall { args, .. } => fixed(&args.iter().collect::<Vec<_>>()),
        E::Case { whens, else_result } => {
            let mut children: Vec<&BoundExpr> = whens.iter().flat_map(|(c, r)| [c, r]).collect();
            children.push(else_result);
            widest(&children)
        }
        E::Coalesce(args) | E::MinMax { args, .. } => widest(&args.iter().collect::<Vec<_>>()),
        E::NullIf { lhs, rhs } => widest(&[lhs, rhs]),
        E::IsDistinctFrom { lhs, rhs, .. }
        | E::ArrayCompare { lhs, rhs, .. }
        | E::ArrayContainment { lhs, rhs, .. } => fixed(&[lhs, rhs]),
        E::ArrayQuantified { lhs, array, .. } => fixed(&[lhs, array]),
        E::RegexMatch { lhs, .. } | E::Like { lhs, .. } => fixed(&[lhs]),
        E::ArrayConstructor { items, .. } => {
            let (_, sum, held) = fold(&items.iter().collect::<Vec<_>>());
            let slots = items.len().saturating_mul(ARRAY_SLOT_BYTES);
            node(sum.saturating_add(slots).min(MAX_VALUE_BYTES), held)
        }
        E::ArrayIndex { base, index, .. } => {
            let (out, peak) = subtree_bound(base, row);
            node(out, peak.saturating_add(subtree_bound(index, row).1))
        }
        E::ArraySlice { base, lo, hi, .. } => {
            let (out, peak) = subtree_bound(base, row);
            let bounds: Vec<&BoundExpr> = [lo, hi].into_iter().flatten().map(|b| &**b).collect();
            node(out, peak.saturating_add(fold(&bounds).2))
        }
        E::JsonTextFn(f) => capped(&f.args.iter().collect::<Vec<_>>()),
        E::ArrayFn(f) => {
            let children: Vec<&BoundExpr> = f.args.iter().collect();
            match f.kind {
                ArrayFnKind::Length | ArrayFnKind::Cardinality | ArrayFnKind::Position => {
                    fixed(&children)
                }
                ArrayFnKind::Append
                | ArrayFnKind::Prepend
                | ArrayFnKind::Cat
                | ArrayFnKind::Remove
                | ArrayFnKind::ToString => capped(&children),
            }
        }
        E::JsonPathFn(f) => {
            let mut children = vec![&f.target];
            children.extend(f.vars.as_ref());
            capped(&children)
        }
        E::JsonAccess { lhs, rhs, .. } => {
            // 取り出す部分値は元の値より大きくならない。
            let (out, peak) = subtree_bound(lhs, row);
            let key = match rhs {
                JsonAccessRhs::Key(e) | JsonAccessRhs::Index(e) => subtree_bound(e, row).1,
                JsonAccessRhs::Path(_) => 0,
            };
            node(out, peak.saturating_add(key))
        }
        E::JsonPredicate { lhs, rhs, .. } => match rhs {
            JsonPredicateRhs::Jsonb(e) | JsonPredicateRhs::Key(e) => fixed(&[lhs, e]),
            JsonPredicateRhs::Keys(_) => fixed(&[lhs]),
        },
        E::JsonModify { lhs, rhs, .. } => match rhs {
            JsonModifyRhs::Jsonb(e) | JsonModifyRhs::Key(e) | JsonModifyRhs::Index(e) => {
                capped(&[lhs, e])
            }
            JsonModifyRhs::Path(_) => capped(&[lhs]),
        },
        E::JsonFn { args, .. } => capped(&args.iter().collect::<Vec<_>>()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sql::udf_call::{apply_builtin, ExprValue};
    use std::borrow::Cow;

    #[test]
    fn case_mapping_never_exceeds_three_times_the_input() {
        for c in (0..=u32::from(char::MAX)).filter_map(char::from_u32) {
            let upper: usize = c.to_uppercase().map(char::len_utf8).sum();
            let lower: usize = c.to_lowercase().map(char::len_utf8).sum();
            assert!(upper.max(lower) <= c.len_utf8() * 3, "{c:?}");
            if c.is_ascii() {
                assert_eq!((upper, lower), (1, 1), "{c:?}");
            }
        }
    }

    /// 可変長を返す関数は、実際の結果が上界以下になる。
    #[test]
    fn builtin_results_fit_their_bounds() {
        fn text(s: &str) -> ExprValue<'_> {
            ExprValue::Text(Cow::Borrowed(s))
        }
        let num = ExprValue::Scalar;
        let inputs = ["", "abc", "ΐΐΐ", "İstanbul ﬁ", "日本語 テキスト  "];
        for s in inputs {
            let mut calls: Vec<(BuiltinFn, Vec<ExprValue<'_>>)> = Vec::new();
            for f in [
                BuiltinFn::Lower,
                BuiltinFn::Upper,
                BuiltinFn::Initcap,
                BuiltinFn::Trim,
                BuiltinFn::Reverse,
                BuiltinFn::Md5,
                BuiltinFn::BpcharToText,
            ] {
                calls.push((f, vec![text(s)]));
            }
            for n in [-2.0, 0.0, 2.0, 40.0] {
                for f in [BuiltinFn::Left, BuiltinFn::Right, BuiltinFn::Substr2] {
                    calls.push((f, vec![text(s), num(n)]));
                }
                for f in [BuiltinFn::Lpad2, BuiltinFn::Rpad2] {
                    calls.push((f, vec![text(s), num(n)]));
                }
                for f in [BuiltinFn::Lpad3, BuiltinFn::Rpad3] {
                    for fill in ["", "x", "日𠮷"] {
                        calls.push((f, vec![text(s), num(n), text(fill)]));
                    }
                }
            }
            calls.push((BuiltinFn::Substr3, vec![text(s), num(1.0), num(2.0)]));
            calls.push((BuiltinFn::SplitPart, vec![text(s), text(" "), num(1.0)]));
            calls.push((BuiltinFn::Concat2, vec![text(s), text(s)]));
            calls.push((BuiltinFn::TextConcat, vec![text(s), text(s)]));
            calls.push((
                BuiltinFn::Replace,
                vec![text(s), text("a"), text("長い置換")],
            ));
            calls.push((BuiltinFn::Replace, vec![text(s), text(""), text("z")]));
            for (f, values) in calls {
                let infos: Vec<AllocArg<'_>> = values
                    .iter()
                    .map(|v| match v {
                        ExprValue::Text(t) => AllocArg::of_text(t),
                        ExprValue::Scalar(n) => AllocArg {
                            num: Some(*n),
                            ..AllocArg::default()
                        },
                        _ => AllocArg::default(),
                    })
                    .collect();
                let bound = builtin_bound(f, &infos);
                let mut args: Vec<Option<ExprValue<'_>>> =
                    values.iter().cloned().map(Some).collect();
                let actual = match apply_builtin(f, &mut args).expect("evaluate") {
                    ExprValue::Text(t) => t.len(),
                    _ => 0,
                };
                assert!(actual <= bound, "{f:?} {s:?}: {actual} > {bound}");
            }
        }
    }

    /// 木評価に委ねる部分木でも、結果は上界以下になる。
    #[test]
    fn subtree_results_fit_their_bounds() {
        use crate::catalog::ArrayElemType;
        let wide = "é".repeat(100);
        let text = || BoundExpr::Text(wide.clone());
        let upper = || BoundExpr::Builtin {
            f: BuiltinFn::Upper,
            args: vec![text()],
        };
        let array = BoundExpr::ArrayConstructor {
            elem: ArrayElemType::Text,
            items: vec![text(), upper()],
        };
        let element = BoundExpr::ArrayIndex {
            elem: ArrayElemType::Text,
            base: Box::new(array.clone()),
            index: Box::new(BoundExpr::Number(1.0)),
        };
        let member = BoundExpr::JsonAccess {
            lhs: Box::new(BoundExpr::JsonbLiteral(format!("{{\"a\": \"{wide}\"}}"))),
            rhs: JsonAccessRhs::Key(Box::new(BoundExpr::Text("a".to_string()))),
            as_text: true,
        };
        for expr in [array, element, member] {
            let actual = match crate::sql::udf_call::eval_with_scalars(&expr, 1, &[], &[])
                .expect("evaluate")
            {
                ExprValue::Text(t) | ExprValue::Json(t) | ExprValue::JsonText(t) => t.len(),
                ExprValue::Array(a) => a.approx_heap_bytes(),
                other => panic!("unexpected value: {other:?}"),
            };
            let (out, peak) = subtree_bound(&expr, &[]);
            assert!(actual <= out && out <= peak, "{expr:?}: {actual} > {out}");
        }
    }
}
