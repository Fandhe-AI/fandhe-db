//! `FROM` なし定数式 `SELECT`（SQL-43・Issue #1531）の束縛と実行。
//!
//! `sql::allowlist` が構文検証した [`ValidatedConstSelect`] を、列参照・集計の禁止検査
//! → 項目ごとの型付けの順で束縛し、1 行を返す。式の評価は `sql::udf_call` の束縛器・
//! 評価器を使う（第 2 の式評価器を作らない）。呼び出し元は `core.rs` の実行入口と Describe。
//!
//! - 入力: ダミー 1 行。`WHERE`／`LIMIT`／`OFFSET` はその絞り込みで、結果は 0 行か 1 行。
//!   `WHERE` は定数条件のみ（偽・`NULL` は 0 行、非真偽型は `42804`）、`LIMIT`／`OFFSET` の
//!   負値は実行時に `22000`。投影は絞り込みに関わらず全項目を評価する。
//! - 信頼境界: テーブル・ストレージ・RLS 述語に触れず、他テナントのデータや存在情報に依存しない。
//!   列参照は常に固定文言の `42703` で、識別子名・テーブル名をエラーに含めない（fail-closed）。
//!   結果は最大 1 行のため `--max-search-k` 上限は適用しない。
//! - 集計: `GROUP BY` なしの 1 グループとして畳み込み、集計を含む文は常に 1 行を出す
//!   （`LIMIT`／`OFFSET` は出力行に適用）。結果型は PostgreSQL 準拠（型表は
//!   [`const_aggregate_result_type`]）。集計を含む式・`WHERE` 内の集計・入れ子集計は `42601`。
//! - `HAVING`: 条件中の集計は構文段で内部名の識別子へ置換済み。条件が偽・`NULL` なら 0 行、
//!   真偽型でなければ `42804`。結果型が `numeric` の集計は `HAVING` では未対応（`42601`）。

use crate::catalog::{ColumnDef, ColumnType, TableSchema};
use crate::sql::aggregate::numeric_avg_result_scale;
use crate::sql::allowlist::{
    aggregate_placeholder, aggregate_placeholder_index, is_aggregate_function_name, AggregateArg,
    AggregateFunc, AggregateItem, ConstSelectCondition, ConstSelectHaving, ConstSelectItem,
    ConstSelectKey, SqlSurfaceError, ValidatedConstSelect,
};
use crate::sql::exec::{scalar_cell_for, Cell, ColumnMeta, QueryResult, ResultRow};
use crate::sql::routine_fold::{
    elide_constant_null_calls, FoldMode, Folder, Position, RoutineInvoker, SequenceInvoker,
};
use crate::sql::udf_call::{
    bind_const_expr, bind_const_projection_expr, bind_projection_expr, classify_integer_literal,
    eval, eval_with_scalars, into_owned_vector, BoundExpr, Expr, ExprType, ExprValue, NumericKind,
    UdfRegistry, MAX_EXPR_NODES,
};

/// 束縛済みの 1 項目。
#[derive(Debug, Clone)]
enum BoundConstItem {
    /// リテラル定数（束縛時に型とセルが確定する）。
    Literal { meta: ColumnMeta, cell: Cell },
    /// 式（実行時に評価する。型は束縛時に `meta` へ確定済み）。
    Expr {
        meta: ColumnMeta,
        expr: BoundExpr,
        result_ty: Option<ColumnType>,
    },
    /// トップレベルの集計項目（Issue #2330）。型は束縛時に `meta` へ確定済み。
    Aggregate {
        meta: ColumnMeta,
        func: AggregateFunc,
        arg: BoundAggArg,
    },
}

/// 束縛済みの集計引数。
#[derive(Debug, Clone)]
enum BoundAggArg {
    /// `count(*)`。
    Star,
    /// 数値リテラル引数（束縛時に型とセルが確定する）。
    Literal { cell: Cell, ty: ColumnType },
    /// 式引数（`WHERE` の結果に関わらず常に評価する）。
    Expr {
        expr: BoundExpr,
        ty: Option<ColumnType>,
    },
}

impl BoundConstItem {
    fn meta(&self) -> &ColumnMeta {
        match self {
            BoundConstItem::Literal { meta, .. }
            | BoundConstItem::Expr { meta, .. }
            | BoundConstItem::Aggregate { meta, .. } => meta,
        }
    }
}

/// 束縛済みの定数式 SELECT。列メタデータは評価を伴わず導出できる（Describe は
/// 本体を実行しない契約）。
#[derive(Debug, Clone)]
pub struct BoundConstSelect {
    items: Vec<BoundConstItem>,
    where_clause: Option<BoundCondition>,
    having: Option<BoundHaving>,
    /// 出力しない式キー（評価してエラーだけを伝える）。
    hidden: Vec<BoundKey>,
    limit: Option<i64>,
    offset: Option<i64>,
    /// 集計問い合わせか（集計項目を 1 つでも含む、または `HAVING` がある）。`GROUP BY` なしの集計文は入力 0 行でも 1 行を出す。
    has_aggregate: bool,
}

/// 束縛済みの出力しない式キー。`expr` 中の列参照 `index` は `aggregates` の添字。
#[derive(Debug, Clone)]
struct BoundKey {
    expr: BoundExpr,
    aggregates: Vec<(AggregateFunc, BoundAggArg, Option<ColumnType>)>,
}

/// 束縛済みの `WHERE` 条件。リテラルは束縛時に確定し、式は実行時に評価する。
#[derive(Debug, Clone)]
enum BoundCondition {
    /// `Some(b)` は真偽リテラル、`None` は `NULL`。
    Const(Option<bool>),
    Expr(BoundExpr),
}

/// 束縛済みの `HAVING`（Issue #2331）。`cond` 中の列参照 `index` は `aggregates` の添字。
#[derive(Debug, Clone)]
struct BoundHaving {
    cond: BoundCondition,
    aggregates: Vec<(AggregateFunc, BoundAggArg, Option<ColumnType>)>,
}

impl BoundConstSelect {
    /// 結果列のメタデータ（出現順）。
    pub fn columns(&self) -> Vec<ColumnMeta> {
        self.items.iter().map(|i| i.meta().clone()).collect()
    }
}

/// 列参照・集計関数を含む式を拒否する（`Expr` の全 variant を網羅し、将来 variant が
/// 増えたらコンパイルエラーで検査漏れに気付けるようにする）。
pub(crate) fn reject_non_constant(expr: &Expr) -> Result<(), SqlSurfaceError> {
    reject_non_constant_with(expr, false)
}

/// 式キーと、その集計引数の列参照を `42703` にする（評価前の静的検査）。
pub(crate) fn check_key_columns(key: &ConstSelectKey) -> Result<(), SqlSurfaceError> {
    reject_non_constant_with(&key.expr, true)?;
    key.aggregates.iter().try_for_each(|agg| match &agg.arg {
        AggregateArg::Star => Ok(()),
        AggregateArg::Expr(e) => reject_non_constant(e),
    })
}

/// 式キーのルーチン呼び出し・採番は、何も起動する前に固定の `0A000` で拒否する。
fn reject_calls_in_keys(
    validated: &ValidatedConstSelect,
    registry: &UdfRegistry,
) -> Result<(), SqlSurfaceError> {
    // `set_config` は専用形でだけ適用する。式キーを持つ文は専用形から外れるので、ここで固定拒否する。
    let calls_set_config = validated.items().iter().any(
        |i| matches!(i.expr(), Expr::Call { name, .. } if name.eq_ignore_ascii_case("set_config")),
    );
    if calls_set_config && !validated.hidden_keys.is_empty() {
        return Err(SqlSurfaceError::feature_not_supported(
            "set_config is not supported with DISTINCT ON or ORDER BY expression keys",
        ));
    }
    let mut f = Folder::new(registry, FoldMode::Detect);
    for key in &validated.hidden_keys {
        // `Detect` は式木を変えず、拒否もしない。
        let _ = f.fold(&key.expr, Position::Always);
        for agg in &key.aggregates {
            if let AggregateArg::Expr(e) = &agg.arg {
                let _ = f.fold(e, Position::Always);
            }
        }
    }
    if f.found() || f.found_sequence() {
        return Err(SqlSurfaceError::feature_not_supported(
            "function calls with side effects are not supported in DISTINCT ON or ORDER BY keys",
        ));
    }
    Ok(())
}

/// 集計を持つか（投影・`HAVING`・式キー）。
fn has_aggregates(validated: &ValidatedConstSelect) -> bool {
    validated.having().is_some()
        || validated.items().iter().any(|i| i.aggregate().is_some())
        || validated
            .hidden_keys
            .iter()
            .any(|k| !k.aggregates.is_empty())
}

/// [`reject_non_constant`] の本体。`allow_placeholders` は `HAVING` 条件用で、構文段が生成した
/// 集計の内部名（利用者は書けない）の識別子だけを通す。それ以外の識別子は常に `42703`。
fn reject_non_constant_with(expr: &Expr, allow_placeholders: bool) -> Result<(), SqlSurfaceError> {
    match expr {
        Expr::Number(_)
        | Expr::String(_)
        | Expr::Null
        | Expr::DateLiteral(_)
        | Expr::TimestampLiteral(_)
        | Expr::IntervalLiteral(_)
        | Expr::TimeLiteral(_)
        | Expr::TimestampTzLiteral { .. }
        | Expr::ValueFunction { .. } => Ok(()),
        Expr::Collate { expr, .. } | Expr::Cast { expr, .. } => {
            reject_non_constant_with(expr, allow_placeholders)
        }
        // 配列コンストラクタ・添字（TABLE-35・Issue #1602）は子ごとに検査する。
        Expr::ArrayConstructor(_) | Expr::Subscript { .. } | Expr::Quantified { .. } => expr
            .array_expr_children()
            .into_iter()
            .flatten()
            .try_for_each(|c| reject_non_constant_with(c, allow_placeholders)),
        Expr::SqlJsonQuery(q) => {
            reject_non_constant_with(&q.context, allow_placeholders)?;
            reject_non_constant_with(&q.path, allow_placeholders)?;
            for (_, e) in &q.passing {
                reject_non_constant_with(e, allow_placeholders)?;
            }
            for b in [&q.on_empty, &q.on_error].into_iter().flatten() {
                if let crate::sql::udf_call::SqlJsonBehavior::Default(e) = b {
                    reject_non_constant_with(e, allow_placeholders)?;
                }
            }
            Ok(())
        }
        Expr::Ident(n) if allow_placeholders && aggregate_placeholder_index(n).is_some() => Ok(()),
        // 裸の `current_schema`（TABLE-27 (7)・Issue #1718）は列参照ではなく値関数。
        Expr::Ident(n) if n.eq_ignore_ascii_case("current_schema") => Ok(()),
        Expr::Ident(_) => Err(SqlSurfaceError::ColumnReferenceWithoutFrom),
        Expr::Call { name, args } => {
            // 集計項目はトップレベルのみ構文段が受理し、束縛段は引数だけをこの検査へ
            // 渡すため、ここへ届く集計名は防御線（到達しない想定）。
            if is_aggregate_function_name(name) {
                return Err(SqlSurfaceError::unsupported(
                    "aggregate functions require a FROM clause",
                ));
            }
            // アドバイザリロックは専用形だけ。ここへ届く呼び出しは引数の検査より先に拒否する。
            if crate::sql::advisory_lock_fn::is_function_name(name) {
                return Err(crate::sql::advisory_lock_fn::unsupported_context());
            }
            // テナント変数の上書き（RLS-6）に使われうる `set_config` は引数の検査より先に
            // 構文拒否（`42601`）で固定する。引数中の `false` 等が列参照扱いで `42703` に
            // なると RLS-6 の拒否契約（`42601`）が崩れるため。
            if name.eq_ignore_ascii_case("set_config") {
                return Err(SqlSurfaceError::unsupported("set_config is not supported"));
            }
            // `nextval`／`currval` の名前引数は、解決器が置いた内部キー（`#` 始まりの識別子）を通す（Issue #4211）。
            // `#` 始まりの識別子は保存済み本文の再読込以外で字句解析器が生成しないため、利用者入力は到達しない。
            let is_sequence_fn =
                name.eq_ignore_ascii_case("nextval") || name.eq_ignore_ascii_case("currval");
            // `current_setting` の `NULL`・`missing_ok` の真偽も列参照ではない（Issue #4528）。
            let takes_keyword_args = name.eq_ignore_ascii_case("current_setting");
            args.iter().try_for_each(|a| match a {
                Expr::Ident(n)
                    if is_sequence_fn && (n.starts_with('#') || n.eq_ignore_ascii_case("null")) =>
                {
                    Ok(())
                }
                Expr::Ident(n)
                    if takes_keyword_args
                        && (n.eq_ignore_ascii_case("true")
                            || n.eq_ignore_ascii_case("false")
                            || n.eq_ignore_ascii_case("null")) =>
                {
                    Ok(())
                }
                _ => reject_non_constant_with(a, allow_placeholders),
            })
        }
        Expr::Binary { lhs, rhs, .. }
        | Expr::JsonAccess { lhs, rhs, .. }
        | Expr::VectorDistance { lhs, rhs, .. } => {
            reject_non_constant_with(lhs, allow_placeholders)?;
            reject_non_constant_with(rhs, allow_placeholders)
        }
        Expr::Case {
            operand,
            whens,
            else_result,
        } => {
            if let Some(o) = operand {
                reject_non_constant_with(o, allow_placeholders)?;
            }
            for (cond, result) in whens {
                reject_non_constant_with(cond, allow_placeholders)?;
                reject_non_constant_with(result, allow_placeholders)?;
            }
            match else_result {
                Some(e) => reject_non_constant_with(e, allow_placeholders),
                None => Ok(()),
            }
        }
        Expr::Coalesce(args) => args
            .iter()
            .try_for_each(|a| reject_non_constant_with(a, allow_placeholders)),
        Expr::NullIf(lhs, rhs)
        | Expr::IsDistinctFrom { lhs, rhs, .. }
        | Expr::RegexMatch {
            lhs, pattern: rhs, ..
        } => {
            reject_non_constant_with(lhs, allow_placeholders)?;
            reject_non_constant_with(rhs, allow_placeholders)
        }
    }
}

/// 式木のいずれかの節点が `hit` を満たすか（`current_schema` 系の有無の判定などに使う。
/// TABLE-27 (7)・Issue #1718）。`Expr` の全 variant を網羅し `_ =>` を置かない。
/// 呼び出し元は `core.rs` の FROM なし SELECT の実行腕（含まない文では SCHEMA の照会
/// （probe）を一切行わないための判定）と、`sql::sequence_scan::split`（定数でない引数の検出）。
pub(crate) fn expr_any(expr: &Expr, hit: &dyn Fn(&Expr) -> bool) -> bool {
    if hit(expr) {
        return true;
    }
    match expr {
        Expr::Number(_)
        | Expr::String(_)
        | Expr::Null
        | Expr::DateLiteral(_)
        | Expr::TimestampLiteral(_)
        | Expr::IntervalLiteral(_)
        | Expr::TimeLiteral(_)
        | Expr::TimestampTzLiteral { .. }
        | Expr::ValueFunction { .. } => false,
        Expr::Collate { expr, .. } | Expr::Cast { expr, .. } => expr_any(expr, hit),
        Expr::ArrayConstructor(_) | Expr::Subscript { .. } | Expr::Quantified { .. } => expr
            .array_expr_children()
            .into_iter()
            .flatten()
            .any(|e| expr_any(e, hit)),
        Expr::SqlJsonQuery(q) => {
            expr_any(&q.context, hit)
                || expr_any(&q.path, hit)
                || q.passing.iter().any(|(_, e)| expr_any(e, hit))
                || [&q.on_empty, &q.on_error].into_iter().flatten().any(|b| {
                    matches!(
                        b,
                        crate::sql::udf_call::SqlJsonBehavior::Default(e) if expr_any(e, hit)
                    )
                })
        }
        Expr::Ident(_) => false,
        Expr::Call { args, .. } => args.iter().any(|e| expr_any(e, hit)),
        Expr::Binary { lhs, rhs, .. }
        | Expr::JsonAccess { lhs, rhs, .. }
        | Expr::VectorDistance { lhs, rhs, .. } => expr_any(lhs, hit) || expr_any(rhs, hit),
        Expr::Case {
            operand,
            whens,
            else_result,
        } => {
            operand.as_deref().is_some_and(|e| expr_any(e, hit))
                || whens
                    .iter()
                    .any(|(c, r)| expr_any(c, hit) || expr_any(r, hit))
                || else_result.as_deref().is_some_and(|e| expr_any(e, hit))
        }
        Expr::Coalesce(args) => args.iter().any(|e| expr_any(e, hit)),
        Expr::NullIf(lhs, rhs)
        | Expr::IsDistinctFrom { lhs, rhs, .. }
        | Expr::RegexMatch {
            lhs, pattern: rhs, ..
        } => expr_any(lhs, hit) || expr_any(rhs, hit),
    }
}

/// `current_schema` 系の葉か。
fn is_schema_fn_leaf(expr: &Expr) -> bool {
    match expr {
        Expr::Ident(n) => n.eq_ignore_ascii_case("current_schema"),
        Expr::Call { name, .. } => {
            crate::sql::udf_call::is_schema_fn_name(&name.to_ascii_lowercase())
        }
        _ => false,
    }
}

/// OID 別名型への `CAST` の葉か。
fn is_reg_cast_leaf(expr: &Expr) -> bool {
    matches!(
        expr,
        Expr::Cast {
            ty: crate::sql::cast::CastType::Reg(_),
            ..
        }
    )
}

/// 検証済みの FROM なし SELECT が `current_schema` 系を含むか（投影・集計引数・`WHERE`・`HAVING`）。
fn uses_leaf(validated: &ValidatedConstSelect, hit: &dyn Fn(&Expr) -> bool) -> bool {
    let item_uses = validated.items().iter().any(|i| match i.aggregate() {
        Some(agg) => match &agg.arg {
            AggregateArg::Star => false,
            AggregateArg::Expr(e) => expr_any(e, hit),
        },
        None => expr_any(i.expr(), hit),
    });
    let cond_uses = |c: &ConstSelectCondition| match c {
        ConstSelectCondition::Expr(e) => expr_any(e, hit),
        ConstSelectCondition::Bool(_) | ConstSelectCondition::Null => false,
    };
    let key_uses = validated.hidden_keys.iter().any(|k| {
        expr_any(&k.expr, hit)
            || k.aggregates.iter().any(|a| match &a.arg {
                AggregateArg::Star => false,
                AggregateArg::Expr(e) => expr_any(e, hit),
            })
    });
    item_uses
        || key_uses
        || validated.where_clause().is_some_and(cond_uses)
        || validated.having().is_some_and(|h| {
            cond_uses(h.condition())
                || h.aggregates().iter().any(|a| match &a.arg {
                    AggregateArg::Star => false,
                    AggregateArg::Expr(e) => expr_any(e, hit),
                })
        })
}

/// 検証済みの FROM なし SELECT が `current_schema` 系を含むか。
pub(crate) fn uses_schema_fn(validated: &ValidatedConstSelect) -> bool {
    uses_leaf(validated, &is_schema_fn_leaf)
}

/// 検証済みの FROM なし SELECT が、セッションから解決するどの値を要するか。
pub(crate) fn session_calls(
    validated: &ValidatedConstSelect,
) -> crate::sql::search_path::SessionCalls {
    crate::sql::search_path::SessionCalls {
        schema: uses_schema_fn(validated),
        identity: uses_leaf(
            validated,
            &|e| matches!(e, Expr::ValueFunction { kind, .. } if kind.is_session_identity()),
        ),
    }
}

/// 検証済みの FROM なし SELECT が接続情報の関数（`version` 等）を含むか。
pub(crate) fn uses_session_info_fn(validated: &ValidatedConstSelect) -> bool {
    uses_leaf(validated, &|e| {
        matches!(e, Expr::Call { name, .. }
            if crate::sql::session_settings::is_session_info_fn_name(&name.to_ascii_lowercase()))
    })
}

/// 検証済みの FROM なし SELECT が OID 別名型への `CAST` を含むか（含まない文では可視集合を読まない）。
pub(crate) fn uses_reg_types(validated: &ValidatedConstSelect) -> bool {
    uses_leaf(validated, &is_reg_cast_leaf)
}

/// 数値リテラルを PostgreSQL 同様の型（`integer` → `bigint` → `numeric`）で定数化する。
/// 整数形（先頭 `-` 任意＋数字のみ）は i32／i64 に収まる最小の整数型、それ以外
/// （小数・指数・i64 超）は厳密な `numeric` にする。
fn literal_number(raw: &str, name: &str) -> Result<(ColumnMeta, Cell), SqlSurfaceError> {
    if let Some((v, kind)) = classify_integer_literal(raw) {
        let ty = if kind == NumericKind::Int4 {
            ColumnType::Integer
        } else {
            ColumnType::BigInt
        };
        return Ok((
            ColumnMeta::Computed {
                name: name.to_string(),
                ty: Some(ty),
            },
            Cell::SignedInteger(v),
        ));
    }
    match crate::numeric::parse_literal_exact(raw) {
        Ok(d) => Ok((
            ColumnMeta::Computed {
                name: name.to_string(),
                ty: Some(ColumnType::Numeric {
                    precision: crate::numeric::MAX_PRECISION,
                    scale: d.scale(),
                }),
            },
            Cell::Numeric(d),
        )),
        Err(crate::numeric::NumericError::Malformed(detail)) => {
            Err(SqlSurfaceError::invalid_text_representation(detail))
        }
        Err(crate::numeric::NumericError::OutOfRange) => Err(
            SqlSurfaceError::numeric_out_of_range("numeric literal is out of range"),
        ),
    }
}

/// 項目の列名: `AS` 別名 → 集計の既定名（`count` 等）→ 既存の既定名（関数呼び出し・
/// `CASE` 等）→ `?column?`。
pub(crate) fn item_name(item: &ConstSelectItem) -> String {
    if let Some(alias) = item.alias() {
        return alias.to_string();
    }
    if let Some(agg) = item.aggregate() {
        return agg.func.default_alias().to_string();
    }
    // 裸の `current_schema` の列名は PostgreSQL と同じ `current_schema`（Issue #1718）。
    if matches!(item.expr(), Expr::Ident(n) if n.eq_ignore_ascii_case("current_schema")) {
        return "current_schema".to_string();
    }
    crate::sql::parser::default_expr_alias(item.expr())
}

/// 集計の結果型表（Issue #2330。PostgreSQL 17 準拠。`FROM` あり側の
/// `aggregate_result_type` は `sum(int8)`→`numeric` へ是正済み（Issue #2271）だが、
/// `avg(int)` も numeric へ是正済み〔Issue #2270・TASK-330〕で両経路は一致する）。
/// `arg_ty` は引数の型（`count(*)`・型不明は `None`）。非対応の組は暗黙変換せず `42883`。
/// `avg(整数)` の numeric は列メタ上は名目 scale で公告し、値の scale は PG と同じく
/// 値ごとに決まる（[`crate::numeric::avg_integer`]）。
fn const_aggregate_result_type(
    func: AggregateFunc,
    arg_ty: Option<&ColumnType>,
) -> Result<ColumnType, SqlSurfaceError> {
    use crate::numeric::MAX_PRECISION;
    let unsupported = || {
        SqlSurfaceError::undefined_function(format!(
            "function {}(argument type) does not exist",
            func.default_alias()
        ))
    };
    if func == AggregateFunc::Count {
        return Ok(ColumnType::BigInt);
    }
    let ty = arg_ty.ok_or_else(unsupported)?;
    match (func, ty) {
        (AggregateFunc::Sum, ColumnType::Integer) => Ok(ColumnType::BigInt),
        (AggregateFunc::Sum, ColumnType::BigInt) => Ok(ColumnType::Numeric {
            precision: MAX_PRECISION,
            scale: 0,
        }),
        (AggregateFunc::Sum, ColumnType::Numeric { scale, .. }) => Ok(ColumnType::Numeric {
            precision: MAX_PRECISION,
            scale: *scale,
        }),
        (AggregateFunc::Sum, ColumnType::Real) => Ok(ColumnType::Real),
        (AggregateFunc::Sum, ColumnType::Double) => Ok(ColumnType::Double),
        (AggregateFunc::Avg, ColumnType::Integer | ColumnType::BigInt) => {
            Ok(crate::sql::aggregate::AVG_INTEGER_RESULT_TYPE)
        }
        (AggregateFunc::Avg, ColumnType::Numeric { precision, scale }) => Ok(ColumnType::Numeric {
            precision: MAX_PRECISION,
            scale: numeric_avg_result_scale(*precision, *scale),
        }),
        (AggregateFunc::Avg, ColumnType::Real | ColumnType::Double) => Ok(ColumnType::Double),
        (
            AggregateFunc::Min | AggregateFunc::Max,
            ColumnType::Integer
            | ColumnType::BigInt
            | ColumnType::Numeric { .. }
            | ColumnType::Real
            | ColumnType::Double
            | ColumnType::Text
            | ColumnType::Date
            | ColumnType::Timestamp,
        ) => Ok(ty.clone()),
        _ => Err(unsupported()),
    }
}

/// 集計呼び出しの引数を束縛し、結果型を確定する（投影項目と `HAVING` で共有）。
/// 戻り値は（束縛済み引数、引数の型、結果型）。
fn bind_aggregate_call(
    agg: &AggregateItem,
    registry: &UdfRegistry,
    budget: &mut usize,
) -> Result<(BoundAggArg, ColumnType), SqlSurfaceError> {
    // `string_agg` の FROM なし集計は SQL-57 の対象外（2 引数・内側 ORDER BY の束縛・実行を
    // この経路へ持ち込まない。fail-closed で明示的に拒否する）。
    if agg.func == AggregateFunc::StringAgg {
        return Err(SqlSurfaceError::FeatureNotSupported {
            detail: "string_agg without FROM is not supported".to_string(),
        });
    }
    // `array_agg` も同じ理由で FROM なしは対象外（SQL-57・Issue #1801）。
    if agg.func.uses_array_agg_state() {
        return Err(SqlSurfaceError::FeatureNotSupported {
            detail: format!("{} without FROM is not supported", agg.func.default_alias()),
        });
    }
    // `FILTER (WHERE ...)` の FROM なし集計は対象外（SQL-57・Issue #1806。fail-closed）。
    if !agg.filter.is_empty() {
        return Err(SqlSurfaceError::FeatureNotSupported {
            detail: "FILTER without FROM is not supported".to_string(),
        });
    }
    // 分散系（SQL-57・Issue #1803）も FROM なしは対象外。型の取りこぼしで誤解を招く `42883` に
    // ならないよう、ここで明示的に `0A000` で拒否する。
    if agg.func.is_variance_family() {
        return Err(SqlSurfaceError::FeatureNotSupported {
            detail: format!("{} without FROM is not supported", agg.func.default_alias()),
        });
    }
    // `GROUPING()` は `GROUP BY` のキーだけを引数に取れる。FROM なしの SELECT には `GROUP BY` が
    // 無いため常に `42803`（SQL-59・Issue #1823。固定文言のみ）。
    if agg.func.is_grouping() {
        return Err(SqlSurfaceError::GroupingError {
            detail:
                "arguments to GROUPING must be grouping expressions of the associated query level",
        });
    }
    // `bool_and` / `bool_or` / `every` も FROM なしは対象外（SQL-57・Issue #1805）。
    if agg.func.is_bool_agg() {
        return Err(SqlSurfaceError::FeatureNotSupported {
            detail: format!("{} without FROM is not supported", agg.func.default_alias()),
        });
    }
    let (arg, arg_ty) = match &agg.arg {
        AggregateArg::Star => (BoundAggArg::Star, None),
        AggregateArg::Expr(Expr::Number(raw)) => {
            let (meta, cell) = literal_number(raw, "")?;
            let ColumnMeta::Computed { ty: Some(ty), .. } = meta else {
                return Err(SqlSurfaceError::Internal {
                    detail: "numeric literal has no type".to_string(),
                });
            };
            (
                BoundAggArg::Literal {
                    cell,
                    ty: ty.clone(),
                },
                Some(ty),
            )
        }
        AggregateArg::Expr(e) => {
            let (bound, _ty, result_ty) = bind_const_expr(e, registry, budget)?;
            (
                BoundAggArg::Expr {
                    expr: bound,
                    ty: result_ty.clone(),
                },
                result_ty,
            )
        }
    };
    let result = const_aggregate_result_type(agg.func, arg_ty.as_ref())?;
    Ok((arg, result))
}

/// 集計項目を束縛する（引数の型付けと結果列メタの確定）。
fn bind_aggregate_item(
    agg: &AggregateItem,
    name: String,
    registry: &UdfRegistry,
    budget: &mut usize,
) -> Result<BoundConstItem, SqlSurfaceError> {
    let (arg, result) = bind_aggregate_call(agg, registry, budget)?;
    Ok(BoundConstItem::Aggregate {
        meta: ColumnMeta::Computed {
            name,
            ty: Some(result),
        },
        func: agg.func,
        arg,
    })
}

type BoundAggregates = Vec<(AggregateFunc, BoundAggArg, Option<ColumnType>)>;

/// 内部名で参照する集計を束縛し、その合成列を返す。`numeric` 結果は束縛器が名前入りの `22000` で
/// 拒否する前に、固定文言の `42601` で拒否する（内部名をエラーに出さない・fail-closed）。
fn bind_placeholder_aggregates(
    calls: &[AggregateItem],
    registry: &UdfRegistry,
    budget: &mut usize,
) -> Result<(BoundAggregates, Vec<ColumnDef>), SqlSurfaceError> {
    let mut aggregates = Vec::with_capacity(calls.len());
    let mut columns = Vec::with_capacity(calls.len());
    for (j, agg) in calls.iter().enumerate() {
        let (arg, result) = bind_aggregate_call(agg, registry, budget)?;
        if matches!(result, ColumnType::Numeric { .. }) {
            return Err(SqlSurfaceError::unsupported(
                "numeric aggregate results are not supported in a SELECT without FROM",
            ));
        }
        columns.push(ColumnDef::new(
            aggregate_placeholder(j),
            result.clone(),
            true,
        ));
        aggregates.push((agg.func, arg, Some(result)));
    }
    Ok((aggregates, columns))
}

fn bind_key(
    key: &ConstSelectKey,
    registry: &UdfRegistry,
    budget: &mut usize,
) -> Result<BoundKey, SqlSurfaceError> {
    check_key_columns(key)?;
    if key.aggregates.is_empty() {
        let (expr, _, _) = bind_const_projection_expr(&key.expr, registry, budget)?;
        return Ok(BoundKey {
            expr,
            aggregates: Vec::new(),
        });
    }
    let (aggregates, columns) = bind_placeholder_aggregates(&key.aggregates, registry, budget)?;
    let schema = TableSchema::new("__const_key", columns);
    let (expr, _, _) = bind_projection_expr(&key.expr, &schema, registry, budget)?;
    Ok(BoundKey { expr, aggregates })
}

/// `HAVING` を束縛する（Issue #2331）。禁止検査 → 集計の束縛 → 合成スキーマでの条件の
/// 型付けの順。`numeric` 結果の集計は束縛器が名前入りの `22000` で拒否する前に、固定文言の
/// `42601` で拒否する（内部名をエラーに出さない・fail-closed）。
fn bind_having(
    having: &ConstSelectHaving,
    registry: &UdfRegistry,
    budget: &mut usize,
) -> Result<BoundHaving, SqlSurfaceError> {
    if let ConstSelectCondition::Expr(e) = having.condition() {
        reject_non_constant_with(e, true)?;
    }
    having
        .aggregates()
        .iter()
        .try_for_each(|agg| match &agg.arg {
            AggregateArg::Star => Ok(()),
            AggregateArg::Expr(e) => reject_non_constant(e),
        })?;
    let (aggregates, columns) = bind_placeholder_aggregates(having.aggregates(), registry, budget)?;
    let cond = match having.condition() {
        ConstSelectCondition::Bool(b) => BoundCondition::Const(Some(*b)),
        ConstSelectCondition::Null => BoundCondition::Const(None),
        ConstSelectCondition::Expr(e) => {
            let schema = TableSchema::new("__const_having", columns);
            let (bound, ty, _) = bind_projection_expr(e, &schema, registry, budget)?;
            if ty != ExprType::Bool {
                return Err(SqlSurfaceError::datatype_mismatch(
                    "argument of HAVING must be type boolean",
                ));
            }
            BoundCondition::Expr(bound)
        }
    };
    Ok(BoundHaving { cond, aggregates })
}

/// 評価結果 [`ExprValue`] を応答セルへ変換する（式項目・集計引数で共有）。
pub(crate) fn expr_value_to_cell(
    v: ExprValue<'_>,
    ty: Option<&ColumnType>,
) -> Result<Cell, SqlSurfaceError> {
    Ok(match v {
        ExprValue::Scalar(f) => scalar_cell_for(f, ty)?,
        ExprValue::Bool(b) => Cell::Bool(b),
        ExprValue::Text(t) => Cell::Text(t.into_owned()),
        ExprValue::Date(d) => Cell::Date(d),
        ExprValue::Timestamp(t) => Cell::Timestamp(t),
        ExprValue::Time(t) => Cell::Time(t),
        ExprValue::TimestampTz(t) => Cell::TimestampTz(t),
        ExprValue::Interval(v) => Cell::Interval(v),
        ExprValue::Null => Cell::Null,
        ExprValue::Vector(v) => Cell::Vector(into_owned_vector(v)?),
        ExprValue::Json(j) | ExprValue::JsonText(j) => Cell::Json(j.into_owned()),
        ExprValue::Numeric(d) => Cell::Numeric(d),
        ExprValue::Uuid(u) => Cell::Uuid(u),
        ExprValue::Bytes(b) => Cell::Bytes(b.into_owned()),
        ExprValue::Array(a) => Cell::Array(a),
        ExprValue::Bit(b) => Cell::Bit(b),
        ExprValue::Oid(v) => Cell::Oid(v),
        ExprValue::Reg(k, v) => crate::sql::reg_resolve::reg_cell(k, v)?,
    })
}

fn numeric_cell(unscaled: i128, scale: u8) -> Result<Cell, SqlSurfaceError> {
    crate::numeric::Decimal::from_parts(unscaled, scale)
        .map(Cell::Numeric)
        .map_err(|_| SqlSurfaceError::numeric_out_of_range("numeric value is out of range"))
}

/// 入力が 1 行（引数値 `cell` が非 NULL）のときの集計値。入力 0 行・引数 NULL は呼び出し元が
/// `NULL` にする。`arg_ty` は引数の型（結果型の表 [`const_aggregate_result_type`] と対）。
fn single_row_aggregate(
    func: AggregateFunc,
    arg_ty: Option<&ColumnType>,
    cell: Cell,
) -> Result<Cell, SqlSurfaceError> {
    match (func, arg_ty, cell) {
        // `sum(bigint)` は numeric（scale 0）。
        (AggregateFunc::Sum, Some(ColumnType::BigInt), Cell::SignedInteger(v)) => {
            numeric_cell(i128::from(v), 0)
        }
        (AggregateFunc::Avg, _, Cell::SignedInteger(v)) => {
            let d = crate::numeric::avg_integer(i128::from(v), 1).map_err(|_| {
                SqlSurfaceError::numeric_out_of_range("numeric value is out of range")
            })?;
            Ok(Cell::Numeric(d))
        }
        // numeric の avg は入力 1 行なら値そのもの（結果 scale は入力 scale 以上で、
        // リテラル引数では一致する）。
        (_, _, c) => Ok(c),
    }
}

/// 定数式 SELECT を束縛する。禁止検査（列参照・集計）を全項目に先に適用してから
/// 型付けする。式ノード予算は文全体で共有する。
pub fn bind(
    validated: &ValidatedConstSelect,
    registry: &UdfRegistry,
) -> Result<BoundConstSelect, SqlSurfaceError> {
    bind_inner(validated, registry, None)
}

/// ルーチン呼び出しの畳み込み後の式（Issue #2218）。`items` は投影項目と添字が揃い、`None` は元の式を
/// そのまま使う。列名は元の式から決める（畳み込み後の式の名前にしない）。
struct Replaced {
    items: Vec<Option<Expr>>,
    where_expr: Option<Expr>,
    /// `Run` で評価済みの `WHERE` の真偽（`Some(None)` は NULL）。あれば `where_expr` を再評価せず
    /// この定数を使う（`clock_timestamp()` 等の非決定式で投影の起動可否と最終結果が食い違わないため）。
    where_decided: Option<Option<bool>>,
}

fn bind_inner(
    validated: &ValidatedConstSelect,
    registry: &UdfRegistry,
    replaced: Option<&Replaced>,
) -> Result<BoundConstSelect, SqlSurfaceError> {
    reject_calls_in_keys(validated, registry)?;
    validated
        .items()
        .iter()
        .try_for_each(|i| match i.aggregate() {
            // 集計項目は内部名の `expr` ではなく引数だけを検査する（`count(x)` は `42703`）。
            Some(agg) => match &agg.arg {
                AggregateArg::Star => Ok(()),
                AggregateArg::Expr(e) => reject_non_constant(e),
            },
            None => reject_non_constant(i.expr()),
        })?;
    if let Some(ConstSelectCondition::Expr(e)) = validated.where_clause() {
        reject_non_constant(e)?;
    }
    let mut budget = MAX_EXPR_NODES;
    let mut items = Vec::with_capacity(validated.items().len());
    for (idx, item) in validated.items().iter().enumerate() {
        let name = item_name(item);
        let item_expr = replaced
            .and_then(|r| r.items.get(idx))
            .and_then(Option::as_ref)
            .unwrap_or_else(|| item.expr());
        let bound = match item_expr {
            _ if item.aggregate().is_some() => {
                let Some(agg) = item.aggregate() else {
                    return Err(SqlSurfaceError::Internal {
                        detail: "aggregate item vanished".to_string(),
                    });
                };
                bind_aggregate_item(agg, name, registry, &mut budget)?
            }
            Expr::Number(raw) => {
                let (meta, cell) = literal_number(raw, &name)?;
                BoundConstItem::Literal { meta, cell }
            }
            expr => {
                let (bound, _ty, result_ty) =
                    bind_const_projection_expr(expr, registry, &mut budget)?;
                BoundConstItem::Expr {
                    meta: ColumnMeta::Computed {
                        name,
                        ty: result_ty.clone(),
                    },
                    expr: bound,
                    result_ty,
                }
            }
        };
        items.push(bound);
    }
    let where_clause = match validated.where_clause() {
        None => None,
        Some(ConstSelectCondition::Bool(b)) => Some(BoundCondition::Const(Some(*b))),
        Some(ConstSelectCondition::Null) => Some(BoundCondition::Const(None)),
        Some(ConstSelectCondition::Expr(e)) => {
            if let Some(decided) = replaced.and_then(|r| r.where_decided) {
                Some(BoundCondition::Const(decided))
            } else {
                let e = replaced.and_then(|r| r.where_expr.as_ref()).unwrap_or(e);
                let (bound, ty, _) = bind_const_expr(e, registry, &mut budget)?;
                if ty != ExprType::Bool {
                    return Err(SqlSurfaceError::datatype_mismatch(
                        "argument of WHERE must be type boolean",
                    ));
                }
                Some(BoundCondition::Expr(bound))
            }
        }
    };
    let having = match validated.having() {
        None => None,
        Some(h) => Some(bind_having(h, registry, &mut budget)?),
    };
    let hidden = validated
        .hidden_keys
        .iter()
        .map(|k| bind_key(k, registry, &mut budget))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(BoundConstSelect {
        items,
        where_clause,
        having,
        hidden,
        limit: validated.limit(),
        offset: validated.offset(),
        has_aggregate: has_aggregates(validated),
    })
}

/// 集計 1 つの値を求める（投影項目と `HAVING` で共有）。入力行数はダミー 1 行が `WHERE` を
/// 通れば 1、そうでなければ 0。引数は `WHERE` の結果に関わらず評価する（エラー有無を
/// フィルタに左右させない）。
fn eval_const_aggregate(
    func: AggregateFunc,
    arg: &BoundAggArg,
    passes: bool,
) -> Result<Cell, SqlSurfaceError> {
    let n: i64 = i64::from(passes);
    let (value, arg_ty) = match arg {
        BoundAggArg::Star => (None, None),
        BoundAggArg::Literal { cell, ty } => (Some(cell.clone()), Some(ty)),
        BoundAggArg::Expr { expr, ty, .. } => (
            Some(expr_value_to_cell(eval(expr, 0, &[])?, ty.as_ref())?),
            ty.as_ref(),
        ),
    };
    let non_null = value.as_ref().map_or(n, |c| i64::from(*c != Cell::Null)) * n;
    if func == AggregateFunc::Count {
        return Ok(Cell::SignedInteger(non_null));
    }
    if non_null == 0 {
        return Ok(Cell::Null);
    }
    let v = value.ok_or_else(|| SqlSurfaceError::Internal {
        detail: "aggregate argument is missing".to_string(),
    })?;
    single_row_aggregate(func, arg_ty, v)
}

fn eval_aggregates(
    aggregates: &[(AggregateFunc, BoundAggArg, Option<ColumnType>)],
    passes: bool,
) -> Result<Vec<Cell>, SqlSurfaceError> {
    aggregates
        .iter()
        .map(|(func, arg, _)| eval_const_aggregate(*func, arg, passes))
        .collect()
}

/// `HAVING` を評価する（Issue #2331）。集計は `WHERE` の結果に関わらず評価し（エラー有無を
/// フィルタに左右させない）、条件が偽・`NULL` なら不通過。真偽型以外は束縛段で除外済みの
/// ため到達不能だが、panic せず fail-closed に倒す。
fn having_passes(h: &BoundHaving, passes: bool) -> Result<bool, SqlSurfaceError> {
    let cells = eval_aggregates(&h.aggregates, passes)?;
    match &h.cond {
        BoundCondition::Const(v) => Ok(v.unwrap_or(false)),
        BoundCondition::Expr(expr) => {
            let scalars = cells
                .iter()
                .map(crate::sql::group_by::cell_to_scalar_ref)
                .collect::<Result<Vec<_>, _>>()?;
            match eval_with_scalars(expr, 0, &[], &scalars)? {
                ExprValue::Bool(b) => Ok(b),
                ExprValue::Null => Ok(false),
                _ => Err(SqlSurfaceError::Internal {
                    detail: "HAVING did not evaluate to boolean".to_string(),
                }),
            }
        }
    }
}

/// 束縛済みの定数式 SELECT を評価し、1 行の結果を返す。評価エラー（0 除算等）は
/// そのまま伝播する（fail-closed）。
pub fn execute(bound: &BoundConstSelect) -> Result<QueryResult, SqlSurfaceError> {
    // 負値は実行時に拒否する（PostgreSQL と同じく Describe は成功し Execute で失敗）。
    if bound.limit.is_some_and(|l| l < 0) {
        return Err(SqlSurfaceError::negative_row_count("LIMIT"));
    }
    if bound.offset.is_some_and(|o| o < 0) {
        return Err(SqlSurfaceError::negative_row_count("OFFSET"));
    }
    let passes = match &bound.where_clause {
        None => true,
        Some(BoundCondition::Const(v)) => v.unwrap_or(false),
        Some(BoundCondition::Expr(expr)) => match eval(expr, 0, &[])? {
            ExprValue::Bool(b) => b,
            ExprValue::Null => false,
            // 束縛段で Bool 型を保証済み。到達不能だが panic せず fail-closed に倒す。
            _ => {
                return Err(SqlSurfaceError::Internal {
                    detail: "WHERE did not evaluate to boolean".to_string(),
                })
            }
        },
    };
    let mut cells = Vec::with_capacity(bound.items.len());
    for item in &bound.items {
        match item {
            BoundConstItem::Literal { cell, .. } => cells.push(cell.clone()),
            BoundConstItem::Expr {
                expr, result_ty, ..
            } => cells.push(expr_value_to_cell(eval(expr, 0, &[])?, result_ty.as_ref())?),
            BoundConstItem::Aggregate { func, arg, .. } => {
                cells.push(eval_const_aggregate(*func, arg, passes)?);
            }
        }
    }
    for key in &bound.hidden {
        let cells = eval_aggregates(&key.aggregates, passes)?;
        let scalars = cells
            .iter()
            .map(crate::sql::group_by::cell_to_scalar_ref)
            .collect::<Result<Vec<_>, _>>()?;
        eval_with_scalars(&key.expr, 0, &[], &scalars)?;
    }
    let having_passes = match &bound.having {
        None => true,
        Some(h) => having_passes(h, passes)?,
    };
    // 集計を含む文は入力 0 行でも 1 行を出す（`GROUP BY` なし）。含まない文は `WHERE` 通過が必要。
    let produces_row = bound.has_aggregate || passes;
    let selected = produces_row
        && having_passes
        && bound.offset.unwrap_or(0) == 0
        && bound.limit.is_none_or(|l| l > 0);
    let rows = if selected {
        vec![ResultRow {
            id: 0,
            score: 0.0,
            cells,
        }]
    } else {
        Vec::new()
    };
    Ok(QueryResult {
        columns: bound.columns(),
        rows,
    })
}

/// 束縛と実行をまとめた入口（`core.rs::execute_validated_in_session` が呼ぶ）。
pub fn run(
    validated: &ValidatedConstSelect,
    registry: &UdfRegistry,
) -> Result<QueryResult, SqlSurfaceError> {
    let bound = bind(validated, registry)?;
    execute(&bound)
}

/// 検証済みの文がセッションのルーチン（`LANGUAGE sql|plpgsql`）を呼ぶか（Issue #2218）。core の実行経路
/// （暗黙 Tx への振り分け・Tx 上の実行）が使う判定で、ルーチンが 1 件も無ければ式木を走査しない。
pub(crate) fn calls_routine(validated: &ValidatedConstSelect, registry: &UdfRegistry) -> bool {
    let (routine, sequence, _) = detect_calls(validated, registry);
    routine || sequence
}

/// 検証済みの文がセッションのルーチンを呼ぶか。[`calls_routine`] と違い `nextval`／`currval` は数えない。
pub(crate) fn calls_user_routine(validated: &ValidatedConstSelect, registry: &UdfRegistry) -> bool {
    detect_calls(validated, registry).0
}

/// 呼び出しが `nextval`／`currval` だけ（ルーチンを含まない）か（Issue #4211。DDL を積んだ Tx の受理判定用）。
pub(crate) fn calls_sequence_only(
    validated: &ValidatedConstSelect,
    registry: &UdfRegistry,
) -> bool {
    let (routine, sequence, _) = detect_calls(validated, registry);
    sequence && !routine
}

/// 呼び出しに `nextval`（採番する側）を含むか。`currval` だけの文は偽（Issue #4211）。PL/pgSQL 本体が
/// 式位置の採番を書き込みとして台帳必須のゲートへ通す判定に使う（`core::plpgsql_host`）。
pub(crate) fn calls_nextval(validated: &ValidatedConstSelect, registry: &UdfRegistry) -> bool {
    detect_calls(validated, registry).2
}

/// 式木を走査して（ルーチンの呼び出しがあるか, `nextval`／`currval` の呼び出しがあるか, `nextval` の呼び出しがあるか）を返す。
fn detect_calls(validated: &ValidatedConstSelect, registry: &UdfRegistry) -> (bool, bool, bool) {
    let mut f = Folder::new(registry, FoldMode::Detect);
    let mut scan = |e: &Expr| {
        // `Detect` は式木を変えず、拒否もしない。
        let _ = f.fold(e, Position::Always);
    };
    for item in validated.items() {
        match item.aggregate() {
            Some(agg) => {
                if let AggregateArg::Expr(e) = &agg.arg {
                    scan(e);
                }
            }
            None => scan(item.expr()),
        }
    }
    if let Some(ConstSelectCondition::Expr(e)) = validated.where_clause() {
        scan(e);
    }
    if let Some(h) = validated.having() {
        if let ConstSelectCondition::Expr(e) = h.condition() {
            scan(e);
        }
        for agg in h.aggregates() {
            if let AggregateArg::Expr(e) = &agg.arg {
                scan(e);
            }
        }
    }
    (f.found(), f.found_sequence(), f.found_nextval())
}

/// 集計・`HAVING` を伴う文の中の呼び出しと、`LIMIT`／`OFFSET` を伴う文の中のルーチン呼び出しを拒否する
/// （PostgreSQL が評価しない位置で副作用を起こさないための保守的な制限。`0A000`）。
/// `nextval`／`currval` だけなら `LIMIT`／`OFFSET` は通す（評価位置は PG と同じ 1 行・`LIMIT 0` は 0 消費）。
fn reject_unsupported_routine_context(
    validated: &ValidatedConstSelect,
    registry: &UdfRegistry,
) -> Result<(), SqlSurfaceError> {
    let has_aggregate = has_aggregates(validated);
    let has_limit = validated.limit().is_some() || validated.offset().is_some();
    let (routine, sequence, _) = detect_calls(validated, registry);
    if (has_aggregate && (routine || sequence)) || (has_limit && routine) {
        return Err(SqlSurfaceError::feature_not_supported(
            "calling a LANGUAGE sql or plpgsql function together with aggregates, HAVING, LIMIT or OFFSET is not supported",
        ));
    }
    Ok(())
}

/// 畳み込み（`mode`）を適用した式で定数式 SELECT を束縛する。`WHERE` を先に、`WHERE` が通るときだけ
/// 投影項目の呼び出しを起動する（出力行が無いなら投影の副作用を起こさない）。
fn fold_and_bind(
    validated: &ValidatedConstSelect,
    registry: &UdfRegistry,
    mode: FoldMode<'_>,
) -> Result<BoundConstSelect, SqlSurfaceError> {
    fold_and_bind_with(validated, registry, mode, false)
}

/// [`fold_and_bind`] の本体。`preflighted` が真なら `Run` の事前検証を省く（呼び出し側が
/// [`preflight_sequences`] を済ませている行ごとの実行用）。
fn fold_and_bind_with(
    validated: &ValidatedConstSelect,
    registry: &UdfRegistry,
    mut mode: FoldMode<'_>,
    preflighted: bool,
) -> Result<BoundConstSelect, SqlSurfaceError> {
    reject_calls_in_keys(validated, registry)?;
    reject_unsupported_routine_context(validated, registry)?;
    // 列参照・集計の禁止検査は畳み込み（評価）より前に済ませる（引数の列参照を評価前に `42703` にする）。
    validated
        .items()
        .iter()
        .try_for_each(|i| match i.aggregate() {
            Some(agg) => match &agg.arg {
                AggregateArg::Star => Ok(()),
                AggregateArg::Expr(e) => reject_non_constant(e),
            },
            None => reject_non_constant(i.expr()),
        })?;
    if let Some(ConstSelectCondition::Expr(e)) = validated.where_clause() {
        reject_non_constant(e)?;
    }
    // 実行（`Run`）の前に式全体の受理可否を畳み込みだけで検証し、拒否する形が 1 つでもあれば
    // 何も採番・起動せずに拒否する（非トランザクションの採番を拒否された文で進めない）。
    if let (FoldMode::Run(invoker), false) = (&mut mode, preflighted) {
        // 呼び出しを型付き NULL に置換した式全体を束縛まで済ませ、未定義関数・型不一致も採番前に拒否する。
        // SEQUENCE の名前の解決（不在・種別・修飾 SCHEMA）も同じ段で確認し、後続項目の拒否で先行項目の
        // 採番だけが進まないようにする。
        fold_and_bind(validated, registry, FoldMode::Preflight(&mut **invoker))?;
    }
    // 定数の NULL で呼ばれない採番は実行から除く。`preflighted` の行ごとの実行は、行の値の代入前に
    // 除去済み（代入後の NULL は定数と区別できない）。
    let elide = !preflighted && matches!(mode, FoldMode::Run(_));
    let prepared = |e: &Expr| -> Result<Expr, SqlSurfaceError> {
        if elide {
            elide_constant_null_calls(e, registry)
        } else {
            Ok(e.clone())
        }
    };
    let mut folder = Folder::new(registry, mode);
    // `LIMIT 0` は出力行を引かないため `WHERE` も投影も起動しない。負の `LIMIT`・`OFFSET` は
    // 実行段が `22000` で拒否するので、同じく採番を起動しない。
    let pulls_rows =
        !validated.limit().is_some_and(|l| l <= 0) && !validated.offset().is_some_and(|o| o < 0);
    folder.set_active(pulls_rows);
    let where_expr = match validated.where_clause() {
        Some(ConstSelectCondition::Expr(e)) => Some(folder.fold(&prepared(e)?, Position::Always)?),
        _ => None,
    };
    // `WHERE` の真偽（`Run` のときだけ評価する）。通らなければ投影の呼び出しは起動しない。
    let mut where_decided = None;
    if let Some(e) = &where_expr {
        let mut budget = MAX_EXPR_NODES;
        let (bound, ty, _) = bind_const_expr(e, registry, &mut budget)?;
        if ty != ExprType::Bool {
            return Err(SqlSurfaceError::datatype_mismatch(
                "argument of WHERE must be type boolean",
            ));
        }
        if folder.runs() {
            let passes = match eval(&bound, 0, &[])? {
                ExprValue::Bool(b) => {
                    where_decided = Some(Some(b));
                    b
                }
                ExprValue::Null => {
                    where_decided = Some(None);
                    false
                }
                _ => {
                    return Err(SqlSurfaceError::Internal {
                        detail: "WHERE did not evaluate to boolean".to_string(),
                    })
                }
            };
            folder.set_active(passes && pulls_rows);
        }
    } else if let Some(ConstSelectCondition::Bool(false) | ConstSelectCondition::Null) =
        validated.where_clause()
    {
        folder.set_active(false);
    }
    let mut items = Vec::with_capacity(validated.items().len());
    for item in validated.items() {
        items.push(if item.aggregate().is_some() {
            None
        } else {
            Some(folder.fold(&prepared(item.expr())?, Position::Always)?)
        });
    }
    let replaced = Replaced {
        items,
        where_expr,
        where_decided,
    };
    bind_inner(validated, registry, Some(&replaced))
}

/// Describe 用: ルーチン呼び出しを型検査だけして束縛する（本体は実行しない）。
pub(crate) fn bind_describe(
    validated: &ValidatedConstSelect,
    registry: &UdfRegistry,
) -> Result<BoundConstSelect, SqlSurfaceError> {
    if !calls_routine(validated, registry) {
        return bind(validated, registry);
    }
    fold_and_bind(validated, registry, FoldMode::Describe)
}

/// ルーチン呼び出しを `invoker` で起動して畳み込み、束縛と実行をまとめて行う（core が Tx の上で
/// 呼ぶ入口。ルーチンを呼ばない文は [`run`] と同じ）。
pub(crate) fn run_with_routines(
    validated: &ValidatedConstSelect,
    registry: &UdfRegistry,
    invoker: &mut dyn RoutineInvoker,
) -> Result<QueryResult, SqlSurfaceError> {
    if !calls_routine(validated, registry) {
        return run(validated, registry);
    }
    let bound = fold_and_bind(validated, registry, FoldMode::Run(invoker))?;
    execute(&bound)
}

/// `FROM` つき `SELECT` から抜き出した採番項目の事前検証（`sql::sequence_scan`）。名前の形・解決・権限を
/// 全項目で 1 回だけ確認し、値は消費しない。戻り値の列メタは採番項目の結果列。
pub(crate) fn preflight_sequences(
    validated: &ValidatedConstSelect,
    registry: &UdfRegistry,
    invoker: &mut dyn SequenceInvoker,
) -> Result<BoundConstSelect, SqlSurfaceError> {
    fold_and_bind(validated, registry, FoldMode::Preflight(invoker))
}

/// 採番項目 1 行分を起動して評価し、セルを返す。
/// - 前提: 同じ `validated` で [`preflight_sequences`] が成功済み（解決・権限の再検証を省く）
/// - エラー: 採番の失敗（`2200H` 等）。払い出し済みの値は戻らない
pub(crate) fn run_sequence_row(
    validated: &ValidatedConstSelect,
    registry: &UdfRegistry,
    invoker: &mut dyn RoutineInvoker,
) -> Result<Vec<Cell>, SqlSurfaceError> {
    let bound = fold_and_bind_with(validated, registry, FoldMode::Run(invoker), true)?;
    let mut result = execute(&bound)?;
    result
        .rows
        .pop()
        .map(|r| r.cells)
        .ok_or_else(|| SqlSurfaceError::Internal {
            detail: "sequence row produced no result".to_string(),
        })
}
