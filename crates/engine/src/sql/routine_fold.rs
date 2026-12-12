//! `LANGUAGE sql|plpgsql` 関数の呼び出し位置の畳み込み（Issue #2218・SQL-67 (5)。設計は
//! `docs/design/plpgsql-subset.md` の「Issue #2218 追記」）。
//!
//! 役割: `FROM` の無い `SELECT`（`sql::const_select`）の投影項目・`WHERE` の式木から、セッションの
//! [`UdfRegistry`] に登録されたルーチンの呼び出しを探し、引数を既存の束縛器・評価器で評価して
//! [`RoutineInvoker`]（core の `core::routine_call`）へ渡し、戻り値を型付きリテラルの [`Expr`] に
//! 置き換える。置き換え後の式木にはルーチンの呼び出しが残らないため、以降の束縛・評価は既存の経路を
//! そのまま使う（`BoundExpr` に variant を足さず、第 2 の式評価器も作らない）。
//!
//! 評価順は PostgreSQL に合わせて引数を先に・左から右へ。評価が条件付きになる位置（`CASE` の分岐、
//! `COALESCE` の第 2 引数以降）に呼び出しがあれば、PostgreSQL が評価しない位置で揮発性の副作用や
//! エラーを起こさないよう `0A000` で拒否する。[`FoldMode::Describe`] は束縛（型検査）だけを行い、
//! 本体を実行せず、戻り値型の型付き NULL に置き換える（拡張クエリの Describe は本体を実行しない契約）。
//!
//! エラー文言は固定の英語で、関数名・本体・引数の値を含めない。

use std::sync::Arc;

use crate::plpgsql::host::PlScalar;
use crate::sql::allowlist::SqlSurfaceError;
use crate::sql::cast::{self, CastRule, CastType};
use crate::sql::const_select::expr_value_to_cell;
use crate::sql::exec::Cell;
use crate::sql::udf_call::{
    bind_const_projection_expr, eval, Expr, RoutineDefinition, RoutineReturn, UdfRegistry,
    MAX_EXPR_NODES,
};

/// ルーチン 1 回の起動を担う側（core が実装する。`sql` モジュールはストレージ・Tx に触れない）。
/// `args` は宣言された引数型へ変換済みで、戻り値は戻り値型へ代入変換済み。
pub(crate) trait RoutineInvoker: SequenceInvoker {
    fn invoke(
        &mut self,
        def: &RoutineDefinition,
        args: Vec<PlScalar>,
    ) -> Result<PlScalar, SqlSurfaceError>;
}

/// 式位置の `nextval`／`currval` を実行する側（core が実装する。Issue #4211）。`name` は検証済みの
/// 引数（利用者の文字列リテラルまたは解決器の内部キー）で、解決・権限・採番は実装側が担う。
pub(crate) trait SequenceInvoker {
    fn sequence_call(
        &mut self,
        func: crate::sql::allowlist::SequenceFunc,
        name: &SequenceArgName,
    ) -> Result<i64, SqlSurfaceError>;

    /// 採番・参照の前に名前の解決だけを確認する（不在 `42P01`・他種別 `42809`・組み込み／`pg_temp` 修飾 `42P01`・
    /// 非対応の修飾 `0A000`）。値を消費せず、現在値も変えない。
    fn sequence_check(
        &mut self,
        func: crate::sql::allowlist::SequenceFunc,
        name: &SequenceArgName,
    ) -> Result<(), SqlSurfaceError>;
}

/// `nextval`／`currval` の名前引数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SequenceArgName {
    /// 利用者の文字列リテラル（修飾名を含みうる）。
    Literal(String),
    /// 解決器が作った内部キー（`#` 始まり）。
    Key(String),
}

/// 関数名が `nextval`／`currval` ならその種別。
fn sequence_func_of(name: &str) -> Option<crate::sql::allowlist::SequenceFunc> {
    use crate::sql::allowlist::SequenceFunc;
    if name.eq_ignore_ascii_case("nextval") {
        Some(SequenceFunc::Nextval)
    } else if name.eq_ignore_ascii_case("currval") {
        Some(SequenceFunc::Currval)
    } else {
        None
    }
}

/// 畳み込みの動作。
pub(crate) enum FoldMode<'a> {
    /// ルーチンの呼び出しがあるかを調べるだけ（式木は変えない）。
    Detect,
    /// 束縛だけを行い、呼び出しを戻り値型の型付き NULL にする（本体は実行しない）。
    Describe,
    /// `Describe` に加えて、`nextval`／`currval` の名前の解決（存在・種別・修飾 SCHEMA）だけを確認する。
    /// `Run` の前の事前検証用で、値は消費しない。
    Preflight(&'a mut dyn SequenceInvoker),
    /// 引数を評価して起動し、結果を型付きリテラルにする。
    Run(&'a mut dyn RoutineInvoker),
}

/// 畳み込み 1 回分の状態。
pub(crate) struct Folder<'a, 'b> {
    registry: &'a UdfRegistry,
    mode: FoldMode<'b>,
    /// 偽の間は `Run` でも起動せず型付き NULL にする（`WHERE` が偽で出力行が無い投影項目）。
    active: bool,
    /// `Detect` でルーチンの呼び出しを見つけたか。
    found: bool,
    /// `Detect` で `nextval`／`currval` の呼び出しを見つけたか（Issue #4211）。
    found_sequence: bool,
    /// `Detect` で `nextval` の呼び出し（採番する側）を見つけたか。`currval` だけでは立たない。
    found_nextval: bool,
}

fn unsupported(detail: &'static str) -> SqlSurfaceError {
    SqlSurfaceError::feature_not_supported(detail)
}

fn typed_null(ret: &CastType) -> Expr {
    Expr::Cast {
        expr: Box::new(Expr::Null),
        ty: ret.clone(),
    }
}

impl<'a, 'b> Folder<'a, 'b> {
    pub(crate) fn new(registry: &'a UdfRegistry, mode: FoldMode<'b>) -> Self {
        Self {
            registry,
            mode,
            active: true,
            found: false,
            found_sequence: false,
            found_nextval: false,
        }
    }

    /// 以降の `Run` の起動を許すか（`WHERE` が偽なら偽にする）。
    pub(crate) fn set_active(&mut self, active: bool) {
        self.active = active;
    }

    /// 起動する動作（`Run`）か。
    pub(crate) fn runs(&self) -> bool {
        matches!(self.mode, FoldMode::Run(_))
    }

    /// `Detect` でルーチンの呼び出しを見つけたか。
    pub(crate) fn found(&self) -> bool {
        self.found
    }

    /// `Detect` で `nextval`／`currval` の呼び出しを見つけたか。
    pub(crate) fn found_sequence(&self) -> bool {
        self.found_sequence
    }

    /// `Detect` で `nextval` の呼び出しを見つけたか（`currval` は数えない）。
    pub(crate) fn found_nextval(&self) -> bool {
        self.found_nextval
    }

    /// 式木 `e` を畳み込んだ式を返す。`conditional` は評価が条件付きになる位置か。
    pub(crate) fn fold(&mut self, e: &Expr, conditional: bool) -> Result<Expr, SqlSurfaceError> {
        match e {
            Expr::Number(_)
            | Expr::String(_)
            | Expr::Ident(_)
            | Expr::Null
            | Expr::DateLiteral(_)
            | Expr::TimestampLiteral(_)
            | Expr::TimeLiteral(_)
            | Expr::TimestampTzLiteral { .. }
            | Expr::IntervalLiteral(_)
            | Expr::ValueFunction { .. } => Ok(e.clone()),
            Expr::Call { name, args } => {
                let folded = args
                    .iter()
                    .map(|a| self.fold(a, conditional))
                    .collect::<Result<Vec<_>, _>>()?;
                if let Some(func) = sequence_func_of(name) {
                    return self.sequence_call(func, &folded, conditional, e);
                }
                match self.registry.get_routine(name).cloned() {
                    Some(def) => self.call(&def, folded, conditional, e),
                    None => Ok(Expr::Call {
                        name: name.clone(),
                        args: folded,
                    }),
                }
            }
            Expr::Binary { op, lhs, rhs } => Ok(Expr::Binary {
                op: *op,
                lhs: Box::new(self.fold(lhs, conditional)?),
                rhs: Box::new(self.fold(rhs, conditional)?),
            }),
            Expr::VectorDistance { kind, lhs, rhs } => Ok(Expr::VectorDistance {
                kind: *kind,
                lhs: Box::new(self.fold(lhs, conditional)?),
                rhs: Box::new(self.fold(rhs, conditional)?),
            }),
            Expr::Case {
                operand,
                whens,
                else_result,
            } => {
                // 単純形（Issue #3279）の被演算子は最初に 1 回だけ評価される（PostgreSQL と同じ）。
                // ここで呼び出しを 1 回だけ起動して値のリテラルに置き換えるため、束縛段が分岐ごとに
                // 被演算子を複製しても副作用は 1 回に保たれる。
                let operand = operand
                    .as_deref()
                    .map(|o| self.fold(o, conditional).map(Box::new))
                    .transpose()?;
                let mut out = Vec::with_capacity(whens.len());
                for (i, (c, r)) in whens.iter().enumerate() {
                    // 最初の条件（単純形では比較値）だけは必ず評価される。それ以降の条件・結果・ELSE は条件付き。
                    let c = self.fold(c, conditional || i > 0)?;
                    let r = self.fold(r, true)?;
                    out.push((c, r));
                }
                let else_result = else_result
                    .as_deref()
                    .map(|x| self.fold(x, true).map(Box::new))
                    .transpose()?;
                Ok(Expr::Case {
                    operand,
                    whens: out,
                    else_result,
                })
            }
            Expr::Coalesce(args) => Ok(Expr::Coalesce(
                args.iter()
                    .enumerate()
                    .map(|(i, a)| self.fold(a, conditional || i > 0))
                    .collect::<Result<Vec<_>, _>>()?,
            )),
            Expr::NullIf(l, r) => Ok(Expr::NullIf(
                Box::new(self.fold(l, conditional)?),
                Box::new(self.fold(r, conditional)?),
            )),
            Expr::IsDistinctFrom { negated, lhs, rhs } => Ok(Expr::IsDistinctFrom {
                negated: *negated,
                lhs: Box::new(self.fold(lhs, conditional)?),
                rhs: Box::new(self.fold(rhs, conditional)?),
            }),
            Expr::RegexMatch {
                negated,
                case_insensitive,
                lhs,
                pattern,
                raw_pattern_len,
            } => Ok(Expr::RegexMatch {
                negated: *negated,
                case_insensitive: *case_insensitive,
                lhs: Box::new(self.fold(lhs, conditional)?),
                pattern: Box::new(self.fold(pattern, conditional)?),
                raw_pattern_len: *raw_pattern_len,
            }),
            Expr::JsonAccess { op, lhs, rhs } => Ok(Expr::JsonAccess {
                op: *op,
                lhs: Box::new(self.fold(lhs, conditional)?),
                rhs: Box::new(self.fold(rhs, conditional)?),
            }),
            Expr::Collate { expr, collation } => Ok(Expr::Collate {
                expr: Box::new(self.fold(expr, conditional)?),
                collation: *collation,
            }),
            Expr::Cast { expr, ty } => Ok(Expr::Cast {
                expr: Box::new(self.fold(expr, conditional)?),
                ty: ty.clone(),
            }),
            Expr::ArrayConstructor(_) | Expr::Subscript { .. } | Expr::Quantified { .. } => e
                .try_map_array_children(&mut |c| self.fold(c, conditional))
                .unwrap_or_else(|| Ok(e.clone())),
            Expr::SqlJsonQuery(q) => Ok(Expr::SqlJsonQuery(Box::new(
                q.try_map_children(&mut |c| self.fold(c, true))?,
            ))),
        }
    }

    /// 畳み込み済みの引数 `args` で `nextval`／`currval` を 1 回呼ぶ（Issue #4211）。引数は文字列リテラル・
    /// 内部キー・`NULL` だけ（それ以外は `0A000`）。`NULL` は値を消費せず `NULL`（STRICT）。結果は
    /// `bigint` の型付きリテラルにする。`Describe` と `WHERE` が偽の間は採番せず型付き NULL。
    fn sequence_call(
        &mut self,
        func: crate::sql::allowlist::SequenceFunc,
        args: &[Expr],
        conditional: bool,
        original: &Expr,
    ) -> Result<Expr, SqlSurfaceError> {
        if matches!(self.mode, FoldMode::Detect) {
            self.found_sequence = true;
            self.found_nextval |= func == crate::sql::allowlist::SequenceFunc::Nextval;
            return Ok(original.clone());
        }
        let [arg] = args else {
            return Err(SqlSurfaceError::undefined_function(
                "function does not exist or its argument count does not match",
            ));
        };
        let name = match arg {
            Expr::Null => None,
            Expr::Ident(n) if n.eq_ignore_ascii_case("null") => None,
            Expr::String(s) => Some(SequenceArgName::Literal(s.clone())),
            Expr::Ident(k) if k.starts_with('#') => Some(SequenceArgName::Key(k.clone())),
            _ => {
                return Err(unsupported(
                    "nextval and currval require a string literal sequence name",
                ))
            }
        };
        if conditional {
            return Err(unsupported(
                "calling nextval or currval in a conditionally evaluated expression is not supported",
            ));
        }
        // 名前の形の不正（引用付き・識別子規則違反）は採番の前に、`Describe` を含む全段で拒否する。
        if let Some(SequenceArgName::Literal(raw)) = &name {
            crate::sql::sequence_fn::check_sequence_name_shape(raw)?;
        }
        if let (FoldMode::Preflight(invoker), Some(name)) = (&mut self.mode, &name) {
            invoker.sequence_check(func, name)?;
        }
        let run = self.active && matches!(self.mode, FoldMode::Run(_));
        let Some(name) = name.filter(|_| run) else {
            return Ok(typed_null(&CastType::Int8));
        };
        let FoldMode::Run(invoker) = &mut self.mode else {
            return Err(SqlSurfaceError::Internal {
                detail: "routine fold mode mismatch".to_string(),
            });
        };
        let value = invoker.sequence_call(func, &name)?;
        // int4 の範囲を超える値は、整数リテラルとして書いたときに bigint になる（式評価器の整数モード。
        // `CAST` は 2^53 超を評価できず拒否する）。範囲内の値は `CAST` で bigint に固定する。
        let literal = Expr::Number(value.to_string());
        Ok(if i32::try_from(value).is_ok() {
            Expr::Cast {
                expr: Box::new(literal),
                ty: CastType::Int8,
            }
        } else {
            literal
        })
    }

    /// 畳み込み済みの引数 `args` でルーチンを 1 回呼ぶ。`original` は `Detect` が式を変えずに返す用。
    fn call(
        &mut self,
        def: &Arc<RoutineDefinition>,
        args: Vec<Expr>,
        conditional: bool,
        original: &Expr,
    ) -> Result<Expr, SqlSurfaceError> {
        if matches!(self.mode, FoldMode::Detect) {
            self.found = true;
            return Ok(original.clone());
        }
        if args.len() != def.param_types.len() {
            return Err(SqlSurfaceError::undefined_function(
                "function does not exist or its argument count does not match",
            ));
        }
        // EXECUTE 権限（Issue #2235）。引数個数による解決（不一致は `42883`）の直後・型検査と起動の前に
        // 検査する（`Detect` は呼び出しの有無を探るだけなので、拒否で検出を妨げない）。
        if let Expr::Call { name, .. } = original {
            if self.registry.is_catalog_origin(name) {
                crate::sql::object_privilege::check_execute(name)?;
            }
        }
        let ret = match &def.ret {
            RoutineReturn::Scalar(t) => t.clone(),
            RoutineReturn::Trigger => {
                return Err(unsupported(
                    "trigger functions cannot be called as ordinary functions",
                ))
            }
            // 集合返却関数をスカラー位置で呼ぶ形（PostgreSQL の target-list SRF）は未対応。最初の 1 行を
            // スカラーとして返す誤動作を作らないよう、引数の評価・起動の前に拒否する（Issue #2220）。
            RoutineReturn::Set(_) => {
                return Err(unsupported(
                    "set-returning functions are supported only in the FROM clause",
                ))
            }
        };
        if conditional {
            return Err(unsupported(
                "calling a LANGUAGE sql or plpgsql function in a conditionally evaluated expression is not supported",
            ));
        }
        if matches!(ret, CastType::Array(_)) {
            return Err(unsupported("unsupported return type of a function call"));
        }
        // 引数の型検査と評価。`Describe`・起動しない場合も型検査は行い、どの経路でも同じエラーにする。
        let mut values: Vec<PlScalar> = Vec::with_capacity(args.len());
        let run = self.active && matches!(self.mode, FoldMode::Run(_));
        for (arg, declared) in args.iter().zip(def.param_types.iter()) {
            check_arg(self.registry, arg, declared)?;
            if run {
                values.push(eval_arg(self.registry, arg, declared)?);
            }
        }
        if !run {
            return Ok(typed_null(&ret));
        }
        // STRICT は引数のいずれかが NULL なら本体を実行せず NULL を返す。
        if def.attrs.strict && values.iter().any(PlScalar::is_null) {
            return Ok(typed_null(&ret));
        }
        let FoldMode::Run(invoker) = &mut self.mode else {
            return Err(SqlSurfaceError::Internal {
                detail: "routine fold mode mismatch".to_string(),
            });
        };
        let out = invoker.invoke(def, values)?;
        scalar_to_expr(out, &ret)
    }
}

/// 実引数 1 個の型検査（宣言的 UDF の型付き引数 `bind_typed_udf_arg` と同じ規則。型の決まった実引数は
/// 暗黙変換だけで受理し、型なしリテラル〔文字列・NULL〕は宣言型の入力関数で解釈する）。
pub(crate) fn check_arg(
    registry: &UdfRegistry,
    arg: &Expr,
    declared: &CastType,
) -> Result<(), SqlSurfaceError> {
    let mismatch = || {
        SqlSurfaceError::undefined_function("function argument type cannot be implicitly converted")
    };
    let implicit_ok = |rule: CastRule| matches!(rule, CastRule::Identity | CastRule::Implicit);
    match arg {
        Expr::String(_) | Expr::Null => Ok(()),
        Expr::Number(raw) => {
            let from = cast::number_literal_kind(raw);
            if implicit_ok(cast::cast_rule(from, declared.kind())) {
                Ok(())
            } else {
                Err(mismatch())
            }
        }
        _ => {
            let mut budget = MAX_EXPR_NODES;
            // 畳み込み済みの関数呼び出しは `CAST` の形になるため、投影と同じ束縛（`CAST` の値を許す）を使う。
            let (_bound, _ty, result_ty) = bind_const_projection_expr(arg, registry, &mut budget)?;
            let from = result_ty
                .as_ref()
                .and_then(cast::cast_type_of_column)
                .ok_or_else(|| unsupported("unsupported argument type of a function call"))?;
            let ok = match (&from, declared) {
                (CastType::Array(a), CastType::Array(b)) => {
                    implicit_ok(cast::cast_rule_types(a, b))
                }
                _ => implicit_ok(cast::cast_rule_types(&from, declared)),
            };
            if ok {
                Ok(())
            } else {
                Err(mismatch())
            }
        }
    }
}

/// 型検査済みの実引数を宣言型へ変換して評価する。
pub(crate) fn eval_arg(
    registry: &UdfRegistry,
    arg: &Expr,
    declared: &CastType,
) -> Result<PlScalar, SqlSurfaceError> {
    let wrapped = Expr::Cast {
        expr: Box::new(arg.clone()),
        ty: declared.clone(),
    };
    let mut budget = MAX_EXPR_NODES;
    let (bound, _ty, result_ty) = bind_const_projection_expr(&wrapped, registry, &mut budget)?;
    let ty = result_ty
        .clone()
        .ok_or_else(|| unsupported("unsupported argument type of a function call"))?;
    let cell = expr_value_to_cell(eval(&bound, 0, &[])?, Some(&ty))?;
    Ok(PlScalar::new(cell, ty))
}

/// 起動結果を、戻り値型 `ret` の型付きリテラル式へ。日時・間隔は専用のリテラル、それ以外は文字列表現を
/// `ret` へ `CAST` する（入力関数が値を厳密に復元する）。配列・ベクトル等は `0A000`。
fn scalar_to_expr(v: PlScalar, ret: &CastType) -> Result<Expr, SqlSurfaceError> {
    let text = match &v.cell {
        Cell::Null => return Ok(typed_null(ret)),
        Cell::Date(d) => return Ok(Expr::DateLiteral(*d)),
        Cell::Timestamp(t) => return Ok(Expr::TimestampLiteral(*t)),
        Cell::Time(t) => return Ok(Expr::TimeLiteral(*t)),
        Cell::TimestampTz(t) => {
            return Ok(Expr::TimestampTzLiteral {
                micros: *t,
                session_local: false,
            })
        }
        Cell::Interval(i) => return Ok(Expr::IntervalLiteral(*i)),
        Cell::SignedInteger(i) => i.to_string(),
        Cell::Integer(u) => u.to_string(),
        Cell::Float(f) => {
            if f.is_nan() {
                "NaN".to_string()
            } else if f.is_infinite() {
                if *f > 0.0 { "Infinity" } else { "-Infinity" }.to_string()
            } else {
                format!("{f:?}")
            }
        }
        Cell::Bool(b) => b.to_string(),
        Cell::Text(s) | Cell::Json(s) => s.clone(),
        Cell::Numeric(d) => d.to_string(),
        Cell::Uuid(u) => u.to_string(),
        Cell::Bytes(b) => {
            let mut s = String::with_capacity(b.len().saturating_mul(2).saturating_add(2));
            s.push_str("\\x");
            for byte in b {
                s.push_str(&format!("{byte:02x}"));
            }
            s
        }
        _ => return Err(unsupported("unsupported return type of a function call")),
    };
    Ok(Expr::Cast {
        expr: Box::new(Expr::String(text)),
        ty: ret.clone(),
    })
}
