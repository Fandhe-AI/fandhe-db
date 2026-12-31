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
//! `COALESCE` の第 2 引数以降）の利用者ルーチンは `0A000`。同じ位置の `nextval`／`currval` は、
//! `Run` で条件を評価して到達した枝だけ起動する。到達を判定できない位置（SQL/JSON の引数）は `0A000`。[`FoldMode::Describe`] は束縛（型検査）だけを行い、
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
    bind_const_projection_expr, eval, Expr, ExprValue, JsonAccessOp, RoutineDefinition,
    RoutineReturn, UdfRegistry, MAX_EXPR_NODES,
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

thread_local! {
    /// ルーチン本体の実行の入れ子の深さ。
    static ROUTINE_BODY: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// ルーチン本体の実行区間を現スレッドへ張る RAII。本体の変数は型付きリテラルへ置き換わり定数の
/// `NULL` と区別できないため、この区間は [`elide_constant_null_calls`] が何も除かない。
pub(crate) struct RoutineBodyScope;

impl RoutineBodyScope {
    pub(crate) fn enter() -> Self {
        crate::constraint::rebuild::mark_irreversible();
        ROUTINE_BODY.with(|c| c.set(c.get().saturating_add(1)));
        Self
    }
}

impl Drop for RoutineBodyScope {
    fn drop(&mut self) {
        ROUTINE_BODY.with(|c| c.set(c.get().saturating_sub(1)));
    }
}

/// 定数の `NULL` か（`NULL`・その `CAST`・それを片側に持つ二項演算と `||`・第 1 引数に持つ `NULLIF`）。
/// `||` は、束縛段が非 STRICT な配列の連結を事前検証で拒否する前提で STRICT と扱う。
fn is_constant_null(e: &Expr) -> bool {
    match e {
        Expr::Null => true,
        Expr::Ident(n) => n.eq_ignore_ascii_case("null"),
        Expr::Cast { expr, .. } | Expr::NullIf(expr, _) => is_constant_null(expr),
        Expr::Binary { lhs, rhs, .. }
        | Expr::JsonAccess {
            op: JsonAccessOp::Concat,
            lhs,
            rhs,
        } => is_constant_null(lhs) || is_constant_null(rhs),
        _ => false,
    }
}

/// PostgreSQL が定数畳み込みで呼ばない `nextval`／`currval` を型付き NULL に置き換えた式を返す。
/// 行の値の `NULL` は定数と区別できなくなるため、行の値を代入する前の式に適用する。名前と権限の
/// 事前検証は置き換え前の式で行うこと。
pub(crate) fn elide_constant_null_calls(
    e: &Expr,
    registry: &UdfRegistry,
) -> Result<Expr, SqlSurfaceError> {
    if ROUTINE_BODY.with(std::cell::Cell::get) > 0 {
        return Ok(e.clone());
    }
    Folder::new(registry, FoldMode::ElideConstantNull).fold(e, Position::Always)
}

/// 呼び出しが置かれた位置の評価条件。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Position {
    /// 常に評価する。
    Always,
    /// `CASE`・`COALESCE` の枝（到達を畳み込みが判定できる）。
    Branch,
    /// 到達を判定できない（SQL/JSON の引数）。
    Unknown,
}

impl Position {
    fn branch(self) -> Self {
        match self {
            Position::Unknown => Position::Unknown,
            Position::Always | Position::Branch => Position::Branch,
        }
    }
}

/// 畳み込みの動作。
pub(crate) enum FoldMode<'a> {
    /// 識別子を置き換えるだけ（`None` はそのまま）。呼び出しは起動も拒否もしない。
    Substitute(&'a mut dyn FnMut(&str) -> Option<Expr>),
    /// ルーチンの呼び出しがあるかを調べるだけ（式木は変えない）。
    Detect,
    /// PostgreSQL が定数畳み込みで呼ばない `nextval`／`currval` を型付き NULL にする
    /// （[`elide_constant_null_calls`]）。
    ElideConstantNull,
    /// 部分木の `nextval`／`currval` をすべて型付き NULL にする。
    DropSequenceCalls,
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

    /// 式木 `e` を畳み込んだ式を返す。`pos` は `e` が置かれた位置。
    pub(crate) fn fold(&mut self, e: &Expr, pos: Position) -> Result<Expr, SqlSurfaceError> {
        match e {
            Expr::Ident(name) => Ok(match &mut self.mode {
                FoldMode::Substitute(f) => f(name).unwrap_or_else(|| e.clone()),
                _ => e.clone(),
            }),
            Expr::Number(_)
            | Expr::String(_)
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
                    .map(|a| self.fold(a, pos))
                    .collect::<Result<Vec<_>, _>>()?;
                if matches!(self.mode, FoldMode::DropSequenceCalls)
                    && sequence_func_of(name).is_some()
                {
                    return Ok(typed_null(&CastType::Int8));
                }
                if matches!(
                    self.mode,
                    FoldMode::Substitute(_)
                        | FoldMode::ElideConstantNull
                        | FoldMode::DropSequenceCalls
                ) {
                    return Ok(Expr::Call {
                        name: name.clone(),
                        args: folded,
                    });
                }
                if let Some(func) = sequence_func_of(name) {
                    return self.sequence_call(func, &folded, pos, e);
                }
                match self.registry.get_routine(name).cloned() {
                    Some(def) => self.call(&def, folded, pos, e),
                    None => Ok(Expr::Call {
                        name: name.clone(),
                        args: folded,
                    }),
                }
            }
            Expr::Binary { op, lhs, rhs } => {
                let folded = Expr::Binary {
                    op: *op,
                    lhs: Box::new(self.fold(lhs, pos)?),
                    rhs: Box::new(self.fold(rhs, pos)?),
                };
                // 比較・算術はいずれも STRICT で、片側が定数の NULL なら両辺とも評価されない。
                if self.elides() && is_constant_null(&folded) {
                    return self.drop_sequence_calls(folded);
                }
                Ok(folded)
            }
            Expr::VectorDistance { kind, lhs, rhs } => Ok(Expr::VectorDistance {
                kind: *kind,
                lhs: Box::new(self.fold(lhs, pos)?),
                rhs: Box::new(self.fold(rhs, pos)?),
            }),
            Expr::Case {
                operand,
                whens,
                else_result,
            } if self.gates_branches(e) => {
                self.fold_gated_case(operand.as_deref(), whens, else_result.as_deref(), pos)
            }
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
                    .map(|o| self.fold_case_operand(o, whens, pos).map(Box::new))
                    .transpose()?;
                // 被演算子が定数の NULL なら、どの比較値も評価されない。
                let drop_values = self.elides() && operand.as_deref().is_some_and(is_constant_null);
                let mut out = Vec::with_capacity(whens.len());
                for (i, (c, r)) in whens.iter().enumerate() {
                    // 最初の条件（単純形では比較値）だけは必ず評価される。それ以降の条件・結果・ELSE は条件付き。
                    let c = self.fold(c, if i > 0 { pos.branch() } else { pos })?;
                    let r = self.fold(r, pos.branch())?;
                    let c = if drop_values {
                        self.drop_sequence_calls(c)?
                    } else {
                        c
                    };
                    out.push((c, r));
                }
                let else_result = else_result
                    .as_deref()
                    .map(|x| self.fold(x, pos.branch()).map(Box::new))
                    .transpose()?;
                // 比較値がすべて定数の NULL なら、被演算子も評価されない。`fold_case_operand` ではなく
                // ここで除くのは、`Run` では行の値や本体の変数の NULL と区別できないため。
                let operand = match operand {
                    Some(o) if self.elides() && out.iter().all(|(c, _)| is_constant_null(c)) => {
                        Some(Box::new(self.drop_sequence_calls(*o)?))
                    }
                    o => o,
                };
                Ok(Expr::Case {
                    operand,
                    whens: out,
                    else_result,
                })
            }
            Expr::Coalesce(args) if self.gates_branches(e) => self.fold_gated_coalesce(args, pos),
            Expr::Coalesce(args) => Ok(Expr::Coalesce(
                args.iter()
                    .enumerate()
                    .map(|(i, a)| self.fold(a, if i > 0 { pos.branch() } else { pos }))
                    .collect::<Result<Vec<_>, _>>()?,
            )),
            Expr::NullIf(l, r) => {
                let l = self.fold(l, pos)?;
                let mut r = self.fold(r, pos)?;
                // 第 1 引数が定数の NULL なら、第 2 引数は評価されない。
                if self.elides() && is_constant_null(&l) {
                    r = self.drop_sequence_calls(r)?;
                }
                Ok(Expr::NullIf(Box::new(l), Box::new(r)))
            }
            Expr::IsDistinctFrom { negated, lhs, rhs } => Ok(Expr::IsDistinctFrom {
                negated: *negated,
                lhs: Box::new(self.fold(lhs, pos)?),
                rhs: Box::new(self.fold(rhs, pos)?),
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
                lhs: Box::new(self.fold(lhs, pos)?),
                pattern: Box::new(self.fold(pattern, pos)?),
                raw_pattern_len: *raw_pattern_len,
            }),
            Expr::JsonAccess { op, lhs, rhs } => {
                let folded = Expr::JsonAccess {
                    op: *op,
                    lhs: Box::new(self.fold(lhs, pos)?),
                    rhs: Box::new(self.fold(rhs, pos)?),
                };
                // `||` 以外の演算子は省かない（設計記録の「既知の差」）。
                if self.elides() && is_constant_null(&folded) {
                    return self.drop_sequence_calls(folded);
                }
                Ok(folded)
            }
            Expr::Collate { expr, collation } => Ok(Expr::Collate {
                expr: Box::new(self.fold(expr, pos)?),
                collation: *collation,
            }),
            Expr::Cast { expr, ty } => Ok(Expr::Cast {
                expr: Box::new(self.fold(expr, pos)?),
                ty: ty.clone(),
            }),
            Expr::ArrayConstructor(_) | Expr::Subscript { .. } | Expr::Quantified { .. } => e
                .try_map_array_children(&mut |c| self.fold(c, pos))
                .unwrap_or_else(|| Ok(e.clone())),
            Expr::SqlJsonQuery(q) => Ok(Expr::SqlJsonQuery(Box::new(
                q.try_map_children(&mut |c| self.fold(c, Position::Unknown))?,
            ))),
        }
    }

    fn elides(&self) -> bool {
        matches!(self.mode, FoldMode::ElideConstantNull)
    }

    /// `e` の `nextval`／`currval` を型付き NULL にする。利用者ルーチンを含む部分木は変えない。
    fn drop_sequence_calls(&self, e: Expr) -> Result<Expr, SqlSurfaceError> {
        let mut detect = Folder::new(self.registry, FoldMode::Detect);
        detect.fold(&e, Position::Always)?;
        if detect.found() {
            return Ok(e);
        }
        Folder::new(self.registry, FoldMode::DropSequenceCalls).fold(&e, Position::Always)
    }

    /// `Run` で到達判定が要る式か（起動中で、条件付きの枝に `nextval`／`currval` を含む）。
    fn gates_branches(&self, e: &Expr) -> bool {
        if !self.active || !matches!(self.mode, FoldMode::Run(_)) {
            return false;
        }
        let has = |x: &Expr| {
            let mut f = Folder::new(self.registry, FoldMode::Detect);
            // `Detect` は式木を変えず、拒否もしない。
            let _ = f.fold(x, Position::Always);
            f.found_sequence()
        };
        match e {
            Expr::Case {
                whens, else_result, ..
            } => {
                whens
                    .iter()
                    .enumerate()
                    .any(|(i, (c, r))| (i > 0 && has(c)) || has(r))
                    || else_result.as_deref().is_some_and(has)
            }
            Expr::Coalesce(args) => args.iter().skip(1).any(has),
            _ => false,
        }
    }

    /// 単純形 `CASE` の被演算子を畳み込む。比較値がすべて素の `NULL` の文は、PostgreSQL が分岐を
    /// 定数畳み込みで落として被演算子を評価しないため、起動せず型検査だけにする（値を消費しない）。
    fn fold_case_operand(
        &mut self,
        operand: &Expr,
        whens: &[(Expr, Expr)],
        pos: Position,
    ) -> Result<Expr, SqlSurfaceError> {
        let outer = self.active;
        self.active = outer && !whens.iter().all(|(v, _)| matches!(v, Expr::Null));
        let folded = self.fold(operand, pos);
        self.active = outer;
        folded
    }

    /// 条件を左から順に評価し、到達した枝だけを起動して畳む。評価済みの条件は真偽リテラルにする
    /// （非決定的な条件を二度評価して別の枝へ進まないため）。単純形は検索形へ直す。
    fn fold_gated_case(
        &mut self,
        operand: Option<&Expr>,
        whens: &[(Expr, Expr)],
        else_result: Option<&Expr>,
        pos: Position,
    ) -> Result<Expr, SqlSurfaceError> {
        let operand = match operand {
            Some(o) => {
                let o = self.fold_case_operand(o, whens, pos)?;
                Some(self.freeze(o)?.0)
            }
            None => None,
        };
        let outer = self.active;
        let mut matched = false;
        let mut out = Vec::with_capacity(whens.len());
        for (i, (c, r)) in whens.iter().enumerate() {
            self.active = outer && !matched;
            let c = self.fold(c, if i > 0 { pos.branch() } else { pos })?;
            let taken = if self.active {
                eval_condition(self.registry, operand.as_ref(), c)?
            } else {
                false
            };
            self.active = outer && taken;
            let r = self.fold(r, pos.branch())?;
            matched |= taken;
            let literal = Expr::Cast {
                expr: Box::new(Expr::String(taken.to_string())),
                ty: CastType::Bool,
            };
            out.push((literal, r));
        }
        self.active = outer && !matched;
        let else_result = else_result
            .map(|x| self.fold(x, pos.branch()).map(Box::new))
            .transpose()?;
        self.active = outer;
        Ok(Expr::Case {
            operand: None,
            whens: out,
            else_result,
        })
    }

    /// 最初の非 NULL の引数までを起動して畳む。
    fn fold_gated_coalesce(
        &mut self,
        args: &[Expr],
        pos: Position,
    ) -> Result<Expr, SqlSurfaceError> {
        let outer = self.active;
        let mut found = false;
        let mut out = Vec::with_capacity(args.len());
        for (i, a) in args.iter().enumerate() {
            self.active = outer && !found;
            let a = self.fold(a, if i > 0 { pos.branch() } else { pos })?;
            out.push(if self.active {
                let (a, non_null) = self.freeze(a)?;
                found |= non_null;
                a
            } else {
                a
            });
        }
        self.active = outer;
        Ok(Expr::Coalesce(out))
    }

    /// 畳み込み済みの式を 1 回だけ評価して型付きリテラルにする。戻り値は (式, 非 NULL か)。
    /// リテラルと、リテラルへ戻せない型の式はそのまま返す。
    fn freeze(&self, e: Expr) -> Result<(Expr, bool), SqlSurfaceError> {
        match &e {
            Expr::Number(_) | Expr::String(_) => return Ok((e, true)),
            Expr::Null => return Ok((e, false)),
            _ => {}
        }
        let mut budget = MAX_EXPR_NODES;
        let (bound, _ty, result_ty) = bind_const_projection_expr(&e, self.registry, &mut budget)?;
        let cell = expr_value_to_cell(eval(&bound, 0, &[])?, result_ty.as_ref())?;
        let non_null = cell != Cell::Null;
        let frozen = match result_ty {
            Some(ty) => match cast::cast_type_of_column(&ty) {
                Some(to) if !matches!(to, CastType::Array(_)) => {
                    literal_of(PlScalar::new(cell, ty), &to)?
                }
                _ => e,
            },
            None => e,
        };
        Ok((frozen, non_null))
    }

    /// 畳み込み済みの引数 `args` で `nextval`／`currval` を 1 回呼ぶ（Issue #4211）。引数は文字列リテラル・
    /// 内部キー・`NULL` だけ（それ以外は `0A000`）。`NULL` は値を消費せず `NULL`（STRICT）。結果は
    /// `bigint` の型付きリテラルにする。`Describe` と `WHERE` が偽の間は採番せず型付き NULL。
    fn sequence_call(
        &mut self,
        func: crate::sql::allowlist::SequenceFunc,
        args: &[Expr],
        pos: Position,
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
        if pos == Position::Unknown {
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
        pos: Position,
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
        if pos != Position::Always {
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

/// 到達判定で `CASE` の分岐 1 つの条件を評価する（`NULL` は偽）。`operand` があれば単純形で、`when` は
/// 比較値。分岐 1 つだけの `CASE` を組んで本体と同じ束縛器へ通し、`NULL` を含む比較・型不明の
/// 文字列の被演算子などの扱いを事前検証（`Preflight`）とそろえる。ここだけで条件を組み直すと、
/// 事前検証を通った文が採番の後に拒否されうる。
fn eval_condition(
    registry: &UdfRegistry,
    operand: Option<&Expr>,
    when: Expr,
) -> Result<bool, SqlSurfaceError> {
    let literal = |v: bool| Expr::Cast {
        expr: Box::new(Expr::String(v.to_string())),
        ty: CastType::Bool,
    };
    let probe = Expr::Case {
        operand: operand.cloned().map(Box::new),
        whens: vec![(when, literal(true))],
        else_result: Some(Box::new(literal(false))),
    };
    let mut budget = MAX_EXPR_NODES;
    let (bound, _, _) = bind_const_projection_expr(&probe, registry, &mut budget)?;
    Ok(matches!(eval(&bound, 0, &[])?, ExprValue::Bool(true)))
}

/// 値を型付きリテラル式へ。int4 を超える `bigint` は、`CAST` が 2^53 超を評価できないため
/// 数値リテラル（整数モードで `bigint`）にする。
pub(crate) fn literal_of(v: PlScalar, ty: &CastType) -> Result<Expr, SqlSurfaceError> {
    match v.cell {
        Cell::SignedInteger(i) if *ty == CastType::Int8 && i32::try_from(i).is_err() => {
            Ok(Expr::Number(i.to_string()))
        }
        _ => scalar_to_expr(v, ty),
    }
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
