//! 式索引（`CREATE INDEX ... ((<式>))`）の宣言側の検査（INDEX-10、Issue #1647）。
//!
//! 役割と責務境界:
//! - `sql::allowlist::validate_create_index_tokens` が列リストの式要素を解析する際に呼ぶ、
//!   カタログ非参照・権限非依存の検査を持つ。表・列の存在や列の型には依存しない
//!   （存在オラクルにならず、権限の無い主体にも同じ結果を返す）。
//! - `precheck_index_tokens`: 式の構文解析より前のトークン先読み検査。汎用の式パーサは
//!   `count(*)`・`OVER (...)`・`(SELECT ...)` を `42601` で落とすため、PostgreSQL と同じ
//!   SQLSTATE（`42803`・`42P20`・`0A000`）にはここで分類する。
//! - `check_index_expression_determinism`: 解析済みの式木に対する決定性（IMMUTABLE 相当）検査。
//!   構文だけで確実に非決定的と言えるものを `42P17` にする。引数の型に依存して決まるもの
//!   （時刻型を含む `CAST`・`date_part` 等）は通し、型を知る束縛段（[`bind_index_expression`]。
//!   Issue #1648）で再判定する。
//! - 組み込み以外の関数（セッション UDF・未知名）は `0A000`。`UdfRegistry` はセッション単位で
//!   永続化されないため、永続する索引がセッション外で消える関数に依存すると維持できず fail-open になる。
//! - `check_index_predicate_determinism`: 部分索引の述語（INDEX-11、Issue #1653）の決定性検査。
//!   先読み・式の検査は [`IndexExprSite::Predicate`] で文言だけ切り替えて共有する。
//!
//! 判定表と PostgreSQL との差は `docs/design/expression-index.md` を参照。

use crate::sql::allowlist::{
    is_aggregate_function_name, SqlSurfaceError, WherePredicate, WindowFunc,
};
use crate::sql::lexer::{Keyword, Token};
use crate::sql::udf_call::{
    is_builtin_function_name, is_current_time_function_name, ArraySubscript, Expr, ExprArith,
};

/// 部分クエリの拒否文言（PostgreSQL 17 の公開文言）。
const MSG_SUBQUERY: &str = "cannot use subquery in index expression";
/// 集計関数の拒否文言。
const MSG_AGGREGATE: &str = "aggregate functions are not allowed in index expressions";
/// ウィンドウ関数の拒否文言。
const MSG_WINDOW: &str = "window functions are not allowed in index expressions";
/// 集合返却関数の拒否文言。
const MSG_SRF: &str = "set-returning functions are not allowed in index expressions";
/// 非決定的な式の拒否文言。
const MSG_NOT_IMMUTABLE: &str = "functions in index expression must be marked IMMUTABLE";
/// 組み込み以外の関数の拒否文言。
const MSG_UDF: &str = "user-defined functions in index expressions are not supported";

/// 検査の文脈。式索引のキー式（INDEX-10）と部分索引の述語（INDEX-11、Issue #1653）で、同じ
/// 検査を共有しつつ PostgreSQL 17 の公開文言だけを切り替える（SQLSTATE は共通）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum IndexExprSite {
    /// 式索引のキー式（`((<式>))`・`f(...)`）。
    Key,
    /// 部分索引の `WHERE` 述語。
    Predicate,
    /// 生成列 `GENERATED ALWAYS AS (<式>) STORED` の式（TABLE-50・Issue #3327）。決定性検査と先読みを
    /// 共有し文言だけ切り替える。SQLSTATE は呼び出し側（`sql::generated_column`）が `42P17` へ揃える。
    Generated,
}

impl IndexExprSite {
    fn subquery(self) -> &'static str {
        match self {
            Self::Key => MSG_SUBQUERY,
            Self::Predicate => "cannot use subquery in index predicate",
            Self::Generated => "cannot use subquery in generated column expression",
        }
    }
    fn aggregate(self) -> &'static str {
        match self {
            Self::Key => MSG_AGGREGATE,
            Self::Predicate => "aggregate functions are not allowed in index predicates",
            Self::Generated => {
                "aggregate functions are not allowed in generated column expressions"
            }
        }
    }
    fn window(self) -> &'static str {
        match self {
            Self::Key => MSG_WINDOW,
            Self::Predicate => "window functions are not allowed in index predicates",
            Self::Generated => "window functions are not allowed in generated column expressions",
        }
    }
    fn srf(self) -> &'static str {
        match self {
            Self::Key => MSG_SRF,
            Self::Predicate => "set-returning functions are not allowed in index predicates",
            Self::Generated => {
                "set-returning functions are not allowed in generated column expressions"
            }
        }
    }
    fn not_immutable(self) -> &'static str {
        match self {
            Self::Key => MSG_NOT_IMMUTABLE,
            Self::Predicate => "functions in index predicate must be marked IMMUTABLE",
            Self::Generated => "generation expression is not immutable",
        }
    }
    /// 部分クエリ・集計・ウィンドウ・SRF の拒否の SQLSTATE を文脈で切り替える。生成列
    /// （TABLE-50 (1)・Issue #3327）は常に `42P17`（`InvalidObjectDefinition`）、索引の文脈は
    /// 従来の `default`（PostgreSQL と同じ分類）。
    fn rejection(self, detail: &'static str, default: SqlSurfaceError) -> SqlSurfaceError {
        match self {
            Self::Generated => SqlSurfaceError::InvalidObjectDefinition { detail },
            Self::Key | Self::Predicate => default,
        }
    }
    fn distinct_from(self) -> &'static str {
        match self {
            Self::Key | Self::Predicate => {
                "IS [NOT] DISTINCT FROM is not supported in an index expression or predicate"
            }
            Self::Generated => {
                "IS [NOT] DISTINCT FROM is not supported in a generated column expression"
            }
        }
    }
    fn regex(self) -> &'static str {
        match self {
            Self::Key | Self::Predicate => {
                "regular expression operators are not supported in an index expression or predicate"
            }
            Self::Generated => {
                "regular expression operators are not supported in a generated column expression"
            }
        }
    }
    fn udf(self) -> &'static str {
        match self {
            Self::Key => MSG_UDF,
            Self::Predicate => "user-defined functions in index predicates are not supported",
            Self::Generated => {
                "user-defined functions in generated column expressions are not supported"
            }
        }
    }
}

/// 式要素 1 個のトークン区間の終端（`start` から最初の深さ 0 の `,` または対応の無い `)` の
/// 位置。見つからなければ `tokens.len()`）を返す。深さカウンタによる線形走査で再帰しない。
pub(crate) fn element_end(tokens: &[Token], start: usize) -> usize {
    let mut depth: usize = 0;
    let mut i = start;
    while let Some(tok) = tokens.get(i) {
        match tok {
            // `ARRAY[a, b]` 内のカンマで要素を切らないよう、角括弧も丸括弧と同じ深さで数える。
            Token::Punct('(' | '[') => depth = depth.saturating_add(1),
            Token::Punct(')') => {
                if depth == 0 {
                    return i;
                }
                depth -= 1;
            }
            Token::Punct(']') => depth = depth.saturating_sub(1),
            Token::Punct(',') if depth == 0 => return i,
            _ => {}
        }
        i = i.saturating_add(1);
    }
    tokens.len()
}

/// 集合返却関数（SRF）の名前か。本エンジンが名前だけ予約している SRF と、PostgreSQL の代表的な
/// SRF（`unnest`・`generate_series` 等）。
fn is_set_returning_name(lower: &str) -> bool {
    crate::sql::udf_call::is_deferred_json_srf_name(lower)
        || matches!(
            lower,
            "unnest"
                | "generate_series"
                | "generate_subscripts"
                | "json_object_keys"
                | "json_each"
                | "json_each_text"
                | "json_array_elements"
                | "json_array_elements_text"
        )
}

/// 式要素のトークン区間 `tokens` を左から走査し、最初に見つかった集計・ウィンドウ・部分クエリ・
/// SRF をそれぞれ PostgreSQL と同じ SQLSTATE で拒否する（INDEX-10）。
///
/// 判定は呼び出しの開始位置の左端優先。`(` の直後が `SELECT` なら部分クエリ
/// （`EXISTS (SELECT`・`IN (SELECT`・`ARRAY(SELECT` を含む）。`<名前> ( ... )` の直後が `OVER` なら
/// 集計／ウィンドウ関数は `42P20`、それ以外の名前への `OVER` は `42601`（fail-closed）。
/// `OVER` の無い集計は `42803`、`OVER` の無い順位関数は `42601`。
pub(crate) fn precheck_index_tokens(
    tokens: &[Token],
    site: IndexExprSite,
) -> Result<(), SqlSurfaceError> {
    // `(` ごとの対応する `)` の位置を 1 回の走査で求める（呼び出しごとの再走査による
    // 二乗時間を避ける）。対応の無い `(` は `None`。
    let mut close: Vec<Option<usize>> = vec![None; tokens.len()];
    let mut stack: Vec<usize> = Vec::new();
    for (i, tok) in tokens.iter().enumerate() {
        match tok {
            Token::Punct('(') => stack.push(i),
            Token::Punct(')') => {
                if let Some(open) = stack.pop() {
                    if let Some(slot) = close.get_mut(open) {
                        *slot = Some(i);
                    }
                }
            }
            _ => {}
        }
    }
    for (i, tok) in tokens.iter().enumerate() {
        match tok {
            Token::Punct('(')
                if matches!(
                    tokens.get(i.saturating_add(1)),
                    Some(Token::Keyword(Keyword::Select))
                ) =>
            {
                return Err(site.rejection(
                    site.subquery(),
                    SqlSurfaceError::FeatureNotSupported {
                        detail: site.subquery().to_string(),
                    },
                ));
            }
            Token::Ident(name) | Token::TimeValue(name)
                if matches!(tokens.get(i.saturating_add(1)), Some(Token::Punct('('))) =>
            {
                let open = i.saturating_add(1);
                let has_over = close
                    .get(open)
                    .copied()
                    .flatten()
                    .and_then(|c| tokens.get(c.saturating_add(1)))
                    .is_some_and(
                        |t| matches!(t, Token::Ident(n) if n.eq_ignore_ascii_case("OVER")),
                    );
                let is_agg = is_aggregate_function_name(name);
                let is_window = WindowFunc::from_name(name).is_some();
                if has_over {
                    if is_agg || is_window {
                        return Err(site.rejection(
                            site.window(),
                            SqlSurfaceError::WindowingError {
                                detail: site.window(),
                            },
                        ));
                    }
                    return Err(SqlSurfaceError::unsupported(
                        "OVER is not allowed for a non-window function",
                    ));
                }
                if is_agg {
                    return Err(site.rejection(
                        site.aggregate(),
                        SqlSurfaceError::GroupingError {
                            detail: site.aggregate(),
                        },
                    ));
                }
                if is_window {
                    return Err(SqlSurfaceError::unsupported(
                        "window function requires an OVER clause",
                    ));
                }
                if is_set_returning_name(&name.to_ascii_lowercase()) {
                    return Err(site.rejection(
                        site.srf(),
                        SqlSurfaceError::FeatureNotSupported {
                            detail: site.srf().to_string(),
                        },
                    ));
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// 構文だけで確実に非決定的（または STABLE／VOLATILE）な関数名。PostgreSQL 17 の
/// `pg_proc.provolatile` が全オーバーロードで非 IMMUTABLE のものに限る。本エンジンに無い既知の
/// 非決定名（`random`・`nextval` 等）は `42883` へ落とさず `42P17` を返すためここに含める。
fn is_known_non_immutable_name(lower: &str) -> bool {
    matches!(
        lower,
        "concat"
            // `ts_headline` は検索設定に依存して STABLE（PostgreSQL の分類）。式索引・生成列に
            // 置けない（Issue #2125）。
            | "ts_headline"
            | "concat_ws"
            | "to_json"
            | "to_jsonb"
            | "json_build_object"
            | "json_build_array"
            | "jsonb_build_object"
            | "jsonb_build_array"
            | "array_to_string"
            | "random"
            | "setseed"
            | "nextval"
            | "currval"
            | "setval"
            | "lastval"
            | "gen_random_uuid"
            | "uuid_generate_v4"
            | "timeofday"
            | "txid_current"
            | "pg_backend_pid"
            | "current_user"
            | "session_user"
            | "current_setting"
            | "current_database"
            | "version"
            | "set_config"
            | "pg_is_in_recovery"
    ) || crate::sql::advisory_lock_fn::is_function_name(lower)
        || is_current_time_function_name(lower)
        || crate::sql::udf_call::ValueFunctionKind::from_keyword(lower).is_some()
}

/// 式キー文脈（[`IndexExprSite::Key`]）の非決定的な式の拒否（束縛段の再判定が使う）。
fn not_immutable() -> SqlSurfaceError {
    SqlSurfaceError::InvalidObjectDefinition {
        detail: MSG_NOT_IMMUTABLE,
    }
}

/// 文脈に応じた非決定的な式の拒否（`42P17`。文言は固定で、列名・値を載せない）。
pub(crate) fn not_immutable_at(site: IndexExprSite) -> SqlSurfaceError {
    SqlSurfaceError::InvalidObjectDefinition {
        detail: site.not_immutable(),
    }
}

/// 解析済みの式木の決定性を検査する（INDEX-10）。`Expr` の全 variant を `_ =>` 無しで網羅する
/// （variant 追加時にコンパイルエラーで検査漏れに気づく。fail-closed）。再帰の深さは構文段の
/// 式ネスト上限（`MAX_EXPR_DEPTH`）とノード予算で抑えられている。
///
/// 区分: 確定の非決定式は `42P17`、組み込み以外の関数は `0A000`、型に依存する判定
/// （時刻型の `CAST`・`date_part`・`date_trunc`・2 引数の `timezone`・`TIMESTAMPTZ` リテラル・
/// `COLLATE`・SQL/JSON 問い合わせ）は本段では通して子だけ再帰する。型依存の再判定は束縛段
/// （Issue #1648）の責務。
#[cfg(test)] // 本番経路は保留版を使う。従来の拒否（`0A000`）との同値を単体テストで固定する。
pub(crate) fn check_index_expression_determinism(
    expr: &Expr,
    site: IndexExprSite,
) -> Result<(), SqlSurfaceError> {
    check_expr_with(expr, site, &|_, _| Err(udf_unsupported(site)))
}

/// 組み込み以外の関数の呼び出しに対する従来の拒否（`0A000`。[`check_index_expression_determinism`]）。
pub(crate) fn udf_unsupported(site: IndexExprSite) -> SqlSurfaceError {
    SqlSurfaceError::FeatureNotSupported {
        detail: site.udf().to_string(),
    }
}

/// 組み込み以外の関数の呼び出しの手がかり（Issue #2217）。構文段はカタログを引けないため、最初に
/// 見つけた時点で走査を止めて持ち帰り、`core.rs` が権限検査の後にテナントの UDF カタログで揮発性を
/// 判定する（`sql::index_udf`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct IndexUserFunctionRef {
    /// 名前解決後の関数名（SCHEMA 配下は `#<id>.<name>` 形。応答には載せない）。
    pub(crate) name: String,
    /// 呼び出しの引数の数。
    pub(crate) arity: usize,
    /// キー式か述語か（拒否文言の出し分け）。
    pub(crate) site: IndexExprSite,
}

/// 保留付きの決定性検査の結果。
pub(crate) type PendingUserFunction = Option<IndexUserFunctionRef>;

/// [`check_index_expression_determinism`] の保留版。組み込み以外の関数に最初に達した時点で走査を止め、
/// その手がかりを `Ok(Some(..))` で返す（保留しない版は同じ位置で `0A000`）。それ以前の確定した拒否は
/// `Err` になる（判定順は不変）。
pub(crate) fn check_index_expression_determinism_deferring_udf(
    expr: &Expr,
    site: IndexExprSite,
) -> Result<PendingUserFunction, SqlSurfaceError> {
    defer_udf(site, |udf| check_expr_with(expr, site, udf))
}

/// [`check_index_predicate_determinism`] の保留版（部分索引の述語。INDEX-11）。
pub(crate) fn check_index_predicate_determinism_deferring_udf(
    preds: &[WherePredicate],
) -> Result<PendingUserFunction, SqlSurfaceError> {
    defer_udf(IndexExprSite::Predicate, |udf| {
        check_predicates_with(preds, udf)
    })
}

/// 保留版の共通部。`run` に渡す閉包は組み込み以外の関数に達すると手がかりを記録して走査を打ち切る
/// （打ち切りの `Err` は保留として吸収する。他のエラーはそのまま返す）。
fn defer_udf(
    site: IndexExprSite,
    run: impl FnOnce(&UdfHook<'_>) -> Result<(), SqlSurfaceError>,
) -> Result<PendingUserFunction, SqlSurfaceError> {
    let found = std::cell::RefCell::new(None);
    let hook = |name: &str, arity: usize| {
        *found.borrow_mut() = Some(IndexUserFunctionRef {
            name: name.to_string(),
            arity,
            site,
        });
        Err(SqlSurfaceError::unsupported("pending user function"))
    };
    match run(&hook) {
        Ok(()) => Ok(None),
        Err(e) => match found.into_inner() {
            Some(r) => Ok(Some(r)),
            None => Err(e),
        },
    }
}

/// 生成列の式（[`IndexExprSite::Generated`]）の構文段の決定性検査（TABLE-50・Issue #3327）。
/// [`check_expr_with`] を共有し、組み込み以外の関数（セッション UDF・WASM UDF・カタログ関数）は
/// 保留せずその場で `42P17` にする（本体の実行が未実装で、書き込みごとの再束縛で評価できず
/// fail-open になるため。IMMUTABLE な UDF も拒否する。PG との既知の差）。カタログを引かない。
pub(crate) fn check_generated_expression_determinism(expr: &Expr) -> Result<(), SqlSurfaceError> {
    let site = IndexExprSite::Generated;
    check_expr_with(expr, site, &|_, _| {
        Err(SqlSurfaceError::InvalidObjectDefinition { detail: site.udf() })
    })
}

/// 組み込み以外の関数に達したときに呼ばれるフック（`Err` で走査を打ち切る）。
type UdfHook<'a> = dyn Fn(&str, usize) -> Result<(), SqlSurfaceError> + 'a;

fn check_expr_with(
    expr: &Expr,
    site: IndexExprSite,
    udf: &UdfHook<'_>,
) -> Result<(), SqlSurfaceError> {
    match expr {
        Expr::Number(_)
        | Expr::String(_)
        | Expr::Ident(_)
        | Expr::Null
        | Expr::DateLiteral(_)
        | Expr::TimestampLiteral(_)
        | Expr::TimeLiteral(_)
        | Expr::TimestampTzLiteral { .. }
        | Expr::IntervalLiteral(_) => Ok(()),
        // `CURRENT_TIMESTAMP` 等（括弧なしの SQL 値関数）は常に非 IMMUTABLE。
        Expr::ValueFunction { .. } => Err(not_immutable_at(site)),
        Expr::Call { name, args } => {
            let lower = name.to_ascii_lowercase();
            // 1 引数の `timezone(<式>)`（`AT LOCAL`）はセッション TimeZone に依存する。
            if is_known_non_immutable_name(&lower) || (lower == "timezone" && args.len() == 1) {
                return Err(not_immutable_at(site));
            }
            if !is_builtin_function_name(name) {
                return udf(name, args.len());
            }
            args.iter().try_for_each(|e| check_expr_with(e, site, udf))
        }
        Expr::Binary { lhs, rhs, .. }
        | Expr::JsonAccess { lhs, rhs, .. }
        | Expr::VectorDistance { lhs, rhs, .. } => {
            check_expr_with(lhs, site, udf)?;
            check_expr_with(rhs, site, udf)
        }
        Expr::Case {
            operand,
            whens,
            else_result,
        } => {
            if let Some(o) = operand.as_deref() {
                check_expr_with(o, site, udf)?;
            }
            for (cond, result) in whens {
                check_expr_with(cond, site, udf)?;
                check_expr_with(result, site, udf)?;
            }
            else_result
                .as_deref()
                .map_or(Ok(()), |e| check_expr_with(e, site, udf))
        }
        Expr::Coalesce(items) | Expr::ArrayConstructor(items) => {
            items.iter().try_for_each(|e| check_expr_with(e, site, udf))
        }
        Expr::NullIf(a, b) => {
            check_expr_with(a, site, udf)?;
            check_expr_with(b, site, udf)
        }
        // `IS [NOT] DISTINCT FROM` は索引の式・述語では対象外（fail-closed。設計文書の対象外節）。
        Expr::IsDistinctFrom { .. } => Err(SqlSurfaceError::FeatureNotSupported {
            detail: site.distinct_from().to_string(),
        }),
        // 正規表現マッチも同様（SQL-55・Issue #1787。fail-closed）。
        Expr::RegexMatch { .. } => Err(SqlSurfaceError::FeatureNotSupported {
            detail: site.regex().to_string(),
        }),
        Expr::Collate { expr, .. } | Expr::Cast { expr, .. } => check_expr_with(expr, site, udf),
        Expr::SqlJsonQuery(q) => q
            .children()
            .into_iter()
            .try_for_each(|e| check_expr_with(e, site, udf)),
        Expr::Subscript { base, subscript } => {
            check_expr_with(base, site, udf)?;
            match subscript {
                ArraySubscript::Index(i) => check_expr_with(i, site, udf),
                ArraySubscript::Slice { lo, hi } => {
                    for bound in [lo, hi].into_iter().flatten() {
                        check_expr_with(bound, site, udf)?;
                    }
                    Ok(())
                }
            }
        }
        Expr::Quantified { lhs, rhs, .. } => {
            check_expr_with(lhs, site, udf)?;
            check_expr_with(rhs, site, udf)
        }
    }
}

/// 部分索引の述語（`WherePredicate` の木）の決定性を検査する（INDEX-11、Issue #1653）。
/// `WherePredicate` の全 variant を `_ =>` 無しで網羅する（variant 追加時のコンパイルエラーで
/// 検査漏れに気づく。fail-closed）。列とリテラルだけの葉は決定的。式述語は
/// [`check_index_expression_determinism`] へ委譲する。`validate_create_index_tokens` から呼ばれ、
/// カタログ・型には依存しない（型依存の再判定は束縛段〔Issue #1654〕の責務）。
pub(crate) fn check_index_predicate_determinism(
    preds: &[WherePredicate],
) -> Result<(), SqlSurfaceError> {
    check_predicates_with(preds, &|_, _| {
        Err(udf_unsupported(IndexExprSite::Predicate))
    })
}

fn check_predicates_with(
    preds: &[WherePredicate],
    udf: &UdfHook<'_>,
) -> Result<(), SqlSurfaceError> {
    preds.iter().try_for_each(|p| check_one_predicate(p, udf))
}

fn check_one_predicate(pred: &WherePredicate, udf: &UdfHook<'_>) -> Result<(), SqlSurfaceError> {
    let site = IndexExprSite::Predicate;
    match pred {
        // 式左辺の LIKE（SQL-54、Issue #1782）は部分索引の述語として扱えない。含意判定・索引再構築の
        // 経路が式左辺を評価できないため、決定性にかかわらず `0A000` で fail-closed に拒否する
        // （IS DISTINCT FROM〔Issue #1783〕と同じ方針）。
        WherePredicate::Prefix { lhs, .. } if lhs.as_bare_column().is_none() => {
            Err(SqlSurfaceError::FeatureNotSupported {
                detail:
                    "LIKE with a non-column left operand is not supported in an index predicate"
                        .to_string(),
            })
        }
        WherePredicate::Equality { .. }
        | WherePredicate::Prefix { .. }
        | WherePredicate::BoolEquality { .. }
        | WherePredicate::BoolColumn { .. }
        | WherePredicate::Compare { .. }
        | WherePredicate::InList { .. }
        | WherePredicate::Between { .. }
        | WherePredicate::IsNull { .. } => Ok(()),
        WherePredicate::Expression(expr) => check_expr_with(expr, site, udf),
        WherePredicate::Not(inner) => check_one_predicate(inner, udf),
        WherePredicate::Or(branches) => branches
            .iter()
            .try_for_each(|branch| check_predicates_with(branch, udf)),
        // RLS 述語呼び出しはセッション主体に依存する。永続する索引へ埋め込ませない（P0）。
        WherePredicate::PredicateCall { .. } => Err(SqlSurfaceError::unsupported(
            "visible() is not allowed in an index predicate",
        )),
        // 構文段（`subquery_ctx = None`）では生成されないが、fail-closed の防御として拒否する。
        WherePredicate::InSubquery { .. }
        | WherePredicate::Exists { .. }
        | WherePredicate::ScalarSubqueryCompare { .. }
        | WherePredicate::QuantifiedSubqueryCompare { .. } => {
            Err(SqlSurfaceError::FeatureNotSupported {
                detail: site.subquery().to_string(),
            })
        }
        // パーサが生成しない内部専用の葉。到達しないが、防御的に拒否する。
        WherePredicate::IdCompare { .. } | WherePredicate::CorrelatedExists(_) => Err(
            SqlSurfaceError::unsupported("unsupported predicate in an index predicate"),
        ),
        // 行値比較は成分ごとに式述語と同じ決定性・UDF・サブクエリ等の検査をかける。
        WherePredicate::RowCompare { lhs, rhs, .. } => lhs
            .iter()
            .chain(rhs)
            .try_for_each(|e| check_expr_with(e, site, udf)),
    }
}

/// 式木のどこかに `COLLATE` を含むかを再帰的に判定する（式索引は照合を永続形に持たないため、
/// 最上位だけでなく入れ子の `lower(col COLLATE "C")` も fail-closed で拒否する根拠）。
/// `Expr` の全 variant を網羅する（variant 追加時にコンパイルエラーで漏れに気づく）。
pub(crate) fn expr_contains_collate(expr: &Expr) -> bool {
    match expr {
        Expr::Collate { .. } => true,
        Expr::Number(_)
        | Expr::String(_)
        | Expr::Ident(_)
        | Expr::Null
        | Expr::DateLiteral(_)
        | Expr::TimestampLiteral(_)
        | Expr::TimeLiteral(_)
        | Expr::TimestampTzLiteral { .. }
        | Expr::IntervalLiteral(_)
        | Expr::ValueFunction { .. } => false,
        Expr::Call { args, .. } => args.iter().any(expr_contains_collate),
        Expr::Binary { lhs, rhs, .. }
        | Expr::JsonAccess { lhs, rhs, .. }
        | Expr::VectorDistance { lhs, rhs, .. }
        | Expr::Quantified { lhs, rhs, .. } => {
            expr_contains_collate(lhs) || expr_contains_collate(rhs)
        }
        Expr::Case {
            operand,
            whens,
            else_result,
        } => {
            operand.as_deref().is_some_and(expr_contains_collate)
                || whens
                    .iter()
                    .any(|(c, r)| expr_contains_collate(c) || expr_contains_collate(r))
                || else_result.as_deref().is_some_and(expr_contains_collate)
        }
        Expr::Coalesce(items) | Expr::ArrayConstructor(items) => {
            items.iter().any(expr_contains_collate)
        }
        Expr::NullIf(a, b)
        | Expr::IsDistinctFrom { lhs: a, rhs: b, .. }
        | Expr::RegexMatch {
            lhs: a, pattern: b, ..
        } => expr_contains_collate(a) || expr_contains_collate(b),
        Expr::Cast { expr, .. } => expr_contains_collate(expr),
        Expr::SqlJsonQuery(q) => q.children().into_iter().any(expr_contains_collate),
        Expr::Subscript { base, subscript } => {
            expr_contains_collate(base)
                || match subscript {
                    ArraySubscript::Index(i) => expr_contains_collate(i),
                    ArraySubscript::Slice { lo, hi } => [lo, hi]
                        .into_iter()
                        .flatten()
                        .any(|b| expr_contains_collate(b)),
                }
        }
    }
}

// ---------------------------------------------------------------------------
// 束縛段（Issue #1648）: 型を知る側（`catalog::Storage::create_index` の書き込みトランザクションと
// `sql::scalar_index` の式キー構築）が呼ぶ。
// ---------------------------------------------------------------------------

/// 索引化できない結果型の拒否文言（固定。列名・値を含めない）。
const MSG_RESULT_TYPE: &str = "index expression result type is not supported yet";
/// 正規化テキストへ往復できない式の拒否文言（fail-closed。壊れた式を永続化しない）。
const MSG_NOT_STORABLE: &str = "index expression cannot be stored in normalized form";
/// セッション TZ での畳み込み失敗の拒否文言（固定。値を含めない）。
const MSG_TZ_FOLD: &str =
    "timestamp with time zone literal is out of range or does not exist in the session time zone";
/// 式への `COLLATE` の拒否文言（式キーの辞書はバイト列順のみ。後続対応）。
pub(crate) const MSG_COLLATE: &str = "COLLATE on an index expression is not supported yet";

/// 式要素 1 個を束縛した結果（[`bind_index_expression`] の戻り値）。
///
/// 呼び出し元は 2 つ: `catalog::Storage::create_index` の書き込みトランザクション（保存用の
/// 正規化テキストと参照列を得る）と `sql::scalar_index` の式キー構築（評価プログラムを得る）。
#[derive(Debug)]
pub(crate) struct BoundIndexExpression {
    /// 束縛済み式（参照列の走査マスク計算に使う）。
    pub(crate) bound: crate::sql::udf_call::BoundExpr,
    /// 結果型（索引化可能な型だけがここまで届く）。
    pub(crate) ty: crate::sql::udf_call::ExprType,
    /// コンパイル済みの評価プログラム。
    pub(crate) program: crate::sql::expr_program::ExprProgram,
    /// 往復一致を確認済みの正規化 SQL テキスト（カタログへ保存する値）。
    pub(crate) sql: String,
    /// 参照するスキーマ列名（重複なし・スキーマ宣言順）。
    pub(crate) referenced_columns: Vec<String>,
    /// VECTOR 列（埋め込み）を参照するか。
    pub(crate) references_embedding: bool,
    /// 束縛に使った計算の版（カタログへ保存する値と、一意キー索引の署名の材料）。
    pub(crate) arith: ExprArith,
}

/// ゾーン無し `TIMESTAMPTZ` リテラル（`session_local`）を、定義時のセッション TZ で UTC の確定値へ
/// 畳んだ複製を返す。`check_constraint::render_expr` が描く `+00` 形と一致させ、描画→再解析の
/// 往復一致と、セッション TZ に依存しない永続化を両立する。`Expr` の全 variant を網羅する
/// （`_ =>` 無し）。CHECK 側の同名処理は `Cast` 等の内側を再帰しないため流用しない。
pub(crate) fn fold_session_local_literals(expr: &Expr) -> Result<Expr, SqlSurfaceError> {
    let rec = |e: &Expr| fold_session_local_literals(e);
    Ok(match expr {
        Expr::TimestampTzLiteral {
            micros,
            session_local,
        } => {
            if *session_local {
                // 変換できない（DST の欠落時刻・範囲外）場合は fail-closed で拒否する。元の
                // micros を UTC として残すと、誤った時刻が永続化される。
                let utc = crate::datetime::with_current_session_time_zone(|tz| {
                    tz.timestamp_to_timestamptz(*micros)
                })
                .ok_or_else(|| SqlSurfaceError::DatetimeFieldOverflow {
                    detail: MSG_TZ_FOLD.to_string(),
                })?;
                Expr::TimestampTzLiteral {
                    micros: utc,
                    session_local: false,
                }
            } else {
                expr.clone()
            }
        }
        Expr::Number(_)
        | Expr::String(_)
        | Expr::Ident(_)
        | Expr::Null
        | Expr::DateLiteral(_)
        | Expr::TimestampLiteral(_)
        | Expr::TimeLiteral(_)
        | Expr::IntervalLiteral(_)
        | Expr::ValueFunction { .. } => expr.clone(),
        Expr::Call { name, args } => Expr::Call {
            name: name.clone(),
            args: args.iter().map(rec).collect::<Result<_, _>>()?,
        },
        Expr::Binary { op, lhs, rhs } => Expr::Binary {
            op: *op,
            lhs: Box::new(rec(lhs)?),
            rhs: Box::new(rec(rhs)?),
        },
        Expr::Case {
            operand,
            whens,
            else_result,
        } => Expr::Case {
            operand: match operand.as_deref() {
                Some(o) => Some(Box::new(rec(o)?)),
                None => None,
            },
            whens: whens
                .iter()
                .map(|(c, r)| Ok((rec(c)?, rec(r)?)))
                .collect::<Result<_, SqlSurfaceError>>()?,
            else_result: match else_result.as_deref() {
                Some(e) => Some(Box::new(rec(e)?)),
                None => None,
            },
        },
        Expr::JsonAccess { op, lhs, rhs } => Expr::JsonAccess {
            op: *op,
            lhs: Box::new(rec(lhs)?),
            rhs: Box::new(rec(rhs)?),
        },
        Expr::VectorDistance { kind, lhs, rhs } => Expr::VectorDistance {
            kind: *kind,
            lhs: Box::new(rec(lhs)?),
            rhs: Box::new(rec(rhs)?),
        },
        Expr::ArrayConstructor(_) | Expr::Subscript { .. } | Expr::Quantified { .. } => {
            match expr.try_map_array_children(&mut |e| rec(e)) {
                Some(r) => r?,
                None => expr.clone(),
            }
        }
        Expr::Coalesce(args) => Expr::Coalesce(args.iter().map(rec).collect::<Result<_, _>>()?),
        Expr::NullIf(a, b) => Expr::NullIf(Box::new(rec(a)?), Box::new(rec(b)?)),
        Expr::IsDistinctFrom { negated, lhs, rhs } => Expr::IsDistinctFrom {
            negated: *negated,
            lhs: Box::new(rec(lhs)?),
            rhs: Box::new(rec(rhs)?),
        },
        Expr::RegexMatch {
            negated,
            case_insensitive,
            lhs,
            pattern,
            raw_pattern_len,
        } => Expr::RegexMatch {
            negated: *negated,
            case_insensitive: *case_insensitive,
            lhs: Box::new(rec(lhs)?),
            pattern: Box::new(rec(pattern)?),
            raw_pattern_len: *raw_pattern_len,
        },
        Expr::Collate { expr, collation } => Expr::Collate {
            expr: Box::new(rec(expr)?),
            collation: *collation,
        },
        Expr::SqlJsonQuery(q) => Expr::SqlJsonQuery(Box::new(q.try_map_children(&mut |e| rec(e))?)),
        Expr::Cast { expr, ty } => Expr::Cast {
            expr: Box::new(rec(expr)?),
            ty: ty.clone(),
        },
    })
}

/// 代入先の列型 `target` と式 `expr` の静的な結果型の組が、代入キャストでセッション TZ 依存の変換
/// （`TIMESTAMP`／`DATE` ⇔ `TIMESTAMPTZ`）を挿入するか。生成列は式を不変に限るため、この組は
/// 呼び出し側（`generated_column::bind_generated_column`）が `42P17` で拒否する。
pub(crate) fn assignment_cast_is_session_dependent(
    expr: &Expr,
    target: &crate::catalog::ColumnType,
    schema: &crate::catalog::TableSchema,
) -> bool {
    use crate::catalog::ColumnType;
    use crate::sql::udf_call::ExprType;
    // 日時・文字列の型だけを見る判定なので、整数の計算の仕方は結果に影響しない。
    let arith = ExprArith::Float;
    // 配列列への代入は要素ごとの変換になる（`bind_array_assignment`）。変換元・先の要素型の組が
    // [`elem_assignment_is_session_dependent`] に該当すれば TZ・書式依存として扱う（fail-closed）。
    if let ColumnType::Array(at) = target {
        let dst = at.elem();
        if let Expr::ArrayConstructor(items) = expr {
            return items.iter().any(|i| {
                static_type_of(i, schema, arith)
                    .and_then(expr_type_elem)
                    .is_some_and(|src| elem_assignment_is_session_dependent(src, dst))
            });
        }
        return array_source_elem(expr, schema, arith)
            .is_some_and(|src| elem_assignment_is_session_dependent(src, dst));
    }
    // スカラー列も配列要素と同じ判定を共有する（`TIMESTAMPTZ` → `TIME`・文字列、日時 → 文字列を含む）。
    // 文字列 → `TIMESTAMPTZ` は定数リテラルの取り込みと区別できないため、スカラーでは対象外とする。
    match (
        column_type_elem(target),
        static_type_of(expr, schema, arith),
    ) {
        (Some(dst), Some(src_ty)) => {
            src_ty != ExprType::Text
                && expr_type_elem(src_ty)
                    .is_some_and(|src| elem_assignment_is_session_dependent(src, dst))
        }
        _ => false,
    }
}

/// 代入キャストの変換元・先の要素型の組が、セッション設定（`TimeZone`・`DateStyle`・`IntervalStyle`）に
/// 依存して結果が変わる変換か。`TIMESTAMPTZ` と他の日時・文字列との間、および日時・間隔と文字列の間が該当する。
fn elem_assignment_is_session_dependent(
    src: crate::catalog::ArrayElemType,
    dst: crate::catalog::ArrayElemType,
) -> bool {
    use crate::catalog::ArrayElemType as E;
    let is_stringy = |e: E| matches!(e, E::Text | E::Varchar(_) | E::Bpchar(_));
    let is_datetime = |e: E| matches!(e, E::Date | E::Time | E::Timestamp | E::Interval);
    if src == dst {
        return false;
    }
    (dst == E::TimestampTz && (matches!(src, E::Timestamp | E::Date) || is_stringy(src)))
        || (src == E::TimestampTz
            && (matches!(dst, E::Timestamp | E::Date | E::Time) || is_stringy(dst)))
        || (is_datetime(src) && is_stringy(dst))
        || (is_stringy(src) && is_datetime(dst))
}

/// 式の静的な結果型に対応する要素型（文字列・日時・間隔のみ。他は `None`）。
fn expr_type_elem(ty: crate::sql::udf_call::ExprType) -> Option<crate::catalog::ArrayElemType> {
    use crate::catalog::ArrayElemType as E;
    use crate::sql::udf_call::ExprType;
    match ty {
        ExprType::Text => Some(E::Text),
        ExprType::Date => Some(E::Date),
        ExprType::Timestamp => Some(E::Timestamp),
        ExprType::Time => Some(E::Time),
        ExprType::TimestampTz => Some(E::TimestampTz),
        ExprType::Interval => Some(E::Interval),
        _ => None,
    }
}

/// スカラー列型に対応する要素型（文字列・日時・間隔のみ。他は `None`）。
fn column_type_elem(ty: &crate::catalog::ColumnType) -> Option<crate::catalog::ArrayElemType> {
    use crate::catalog::{ArrayElemType as E, ColumnType};
    match ty {
        ColumnType::Text => Some(E::Text),
        ColumnType::Varchar(n) => Some(E::Varchar(*n)),
        ColumnType::Bpchar(n) => Some(E::Bpchar(*n)),
        ColumnType::Date => Some(E::Date),
        ColumnType::Timestamp => Some(E::Timestamp),
        ColumnType::Time => Some(E::Time),
        ColumnType::TimestampTz => Some(E::TimestampTz),
        ColumnType::Interval => Some(E::Interval),
        _ => None,
    }
}

/// 部分式 `sub` の静的な結果型。束縛できない（文脈依存の型なし `NULL` 等）場合は `None`。
fn static_type_of(
    sub: &Expr,
    schema: &crate::catalog::TableSchema,
    arith: ExprArith,
) -> Option<crate::sql::udf_call::ExprType> {
    let udfs = crate::sql::udf_call::UdfRegistry::default();
    let mut budget = crate::sql::udf_call::MAX_EXPR_NODES;
    crate::sql::udf_call::bind_order_expr(sub, schema, &udfs, &mut budget, arith)
        .ok()
        .map(|(_, ty)| ty)
}

/// 分岐式の各枝の配列要素型を統合する。`TIMESTAMPTZ` を含む枝があればそれ、無ければ最初に判明した要素型。
fn merge_branch_elems<'a>(
    branches: impl Iterator<Item = &'a Expr>,
    schema: &crate::catalog::TableSchema,
    arith: ExprArith,
) -> Option<crate::catalog::ArrayElemType> {
    let mut found = None;
    for b in branches {
        match array_source_elem(b, schema, arith) {
            Some(crate::catalog::ArrayElemType::TimestampTz) => {
                return Some(crate::catalog::ArrayElemType::TimestampTz);
            }
            Some(e) if found.is_none() => found = Some(e),
            _ => {}
        }
    }
    found
}

/// `CAST` の被演算子が配列のとき、その要素型（列参照・配列への `CAST`・`ARRAY[..]` から解決できる範囲）。
/// 解決できなければ `None`（TZ 依存の判定は要素型が分かる経路でだけ働く）。
fn array_source_elem(
    e: &Expr,
    schema: &crate::catalog::TableSchema,
    arith: ExprArith,
) -> Option<crate::catalog::ArrayElemType> {
    use crate::catalog::{ArrayElemType, ColumnType};
    match e {
        Expr::Ident(name) => schema.columns.iter().find_map(|c| match &c.ty {
            ColumnType::Array(at) if &c.name == name => Some(at.elem()),
            _ => None,
        }),
        Expr::Cast { ty, .. } => ty.array_elem_type(),
        // 分岐式は各枝の要素型を再帰評価し、`TIMESTAMPTZ` が 1 つでもあればそれを採る（fail-closed。Issue #3233）。
        Expr::Coalesce(items) => merge_branch_elems(items.iter(), schema, arith),
        Expr::NullIf(a, b) => {
            merge_branch_elems([a.as_ref(), b.as_ref()].into_iter(), schema, arith)
        }
        // 単純 CASE の被演算子（`operand`）は値を返さないため判定対象外（分岐結果のみ）。
        Expr::Case {
            whens, else_result, ..
        } => merge_branch_elems(
            whens.iter().map(|(_, r)| r).chain(else_result.as_deref()),
            schema,
            arith,
        ),
        // 要素の静的型から要素型を決める。`TIMESTAMPTZ` を含めばそれ、無ければ最初に判明した型。
        Expr::ArrayConstructor(items) => {
            let mut found = None;
            for i in items {
                match static_type_of(i, schema, arith).and_then(expr_type_elem) {
                    Some(ArrayElemType::TimestampTz) => return Some(ArrayElemType::TimestampTz),
                    Some(t) if found.is_none() => found = Some(t),
                    _ => {}
                }
            }
            found
        }
        // スライス・配列関数（`array_cat` 等）は束縛結果が保持する要素型で判定する（Issue #3233）。
        _ => {
            use crate::sql::array_fn::ArrayFnKind;
            use crate::sql::udf_call::BoundExpr;
            let udfs = crate::sql::udf_call::UdfRegistry::default();
            let mut budget = crate::sql::udf_call::MAX_EXPR_NODES;
            let (bound, _) =
                crate::sql::udf_call::bind_order_expr(e, schema, &udfs, &mut budget, arith).ok()?;
            match bound {
                BoundExpr::ArraySlice { elem, .. } => Some(elem),
                BoundExpr::ArrayFn(f)
                    if matches!(
                        f.kind,
                        ArrayFnKind::Append
                            | ArrayFnKind::Prepend
                            | ArrayFnKind::Cat
                            | ArrayFnKind::Remove
                    ) =>
                {
                    f.elem
                }
                _ => None,
            }
        }
    }
}

/// 時刻・間隔型（文字列との相互変換が `DateStyle`／`IntervalStyle` に依存する型）か。
fn is_datetime_type(ty: crate::sql::udf_call::ExprType) -> bool {
    use crate::sql::udf_call::ExprType;
    matches!(
        ty,
        ExprType::Date
            | ExprType::Time
            | ExprType::Timestamp
            | ExprType::TimestampTz
            | ExprType::Interval
    )
}

/// `CastType` が文字列系（`text`／`varchar`／`bpchar`）か。
fn cast_is_text_family(ty: &crate::sql::cast::CastType) -> bool {
    use crate::sql::cast::CastType;
    matches!(
        ty,
        CastType::Text | CastType::Varchar(_) | CastType::Bpchar(_)
    )
}

/// `CastType` が時刻・間隔型か。
fn cast_is_datetime(ty: &crate::sql::cast::CastType) -> bool {
    use crate::sql::cast::CastType;
    matches!(
        ty,
        CastType::Date
            | CastType::Time
            | CastType::Timestamp
            | CastType::TimestampTz
            | CastType::Interval
    )
}

/// 束縛後（型が確定した後）の決定性再判定（INDEX-10）。構文段の
/// [`check_index_expression_determinism`] が通した「型に依存して決まる」区分のうち、PostgreSQL 17 で
/// IMMUTABLE でないオーバーロードに束縛されるものを `42P17` にする。判定表:
///
/// - `TIMESTAMPTZ` 型の引数を取る関数呼び出し（`date_part`・`date_trunc`・`extract` 等。
///   `timezone(<zone>, <値>)` の 2 引数形だけは IMMUTABLE のため除く）
/// - `TIMESTAMPTZ` と `TIMESTAMP`／`DATE` の演算、`TIMESTAMPTZ ± INTERVAL`
/// - `CAST`: 変換元または変換先が `TIMESTAMPTZ`（もう一方が `TIMESTAMPTZ` 以外）、
///   時刻・間隔型と文字列系の相互変換（`DateStyle`／`IntervalStyle` 依存）
///
/// 型を決められない部分式はこの判定に寄与しない（式全体は束縛に成功している）。
/// `Expr` の全 variant を網羅する（`_ =>` 無し。fail-closed）。`arith` は部分式の型を求める束縛に使う
/// 計算の仕方で、式そのものの束縛と同じものを渡す。
pub(crate) fn check_bound_index_expression_determinism(
    expr: &Expr,
    schema: &crate::catalog::TableSchema,
    arith: ExprArith,
) -> Result<(), SqlSurfaceError> {
    use crate::sql::udf_call::{BinOp, ExprType};
    let rec = |e: &Expr| check_bound_index_expression_determinism(e, schema, arith);
    let ty_of = |e: &Expr| static_type_of(e, schema, arith);
    match expr {
        Expr::Number(_)
        | Expr::String(_)
        | Expr::Ident(_)
        | Expr::Null
        | Expr::DateLiteral(_)
        | Expr::TimestampLiteral(_)
        | Expr::TimeLiteral(_)
        | Expr::TimestampTzLiteral { .. }
        | Expr::IntervalLiteral(_)
        | Expr::ValueFunction { .. } => Ok(()),
        Expr::Call { name, args } => {
            // 距離関数（SQL-72 (1)・Issue #2011）も距離演算子と同じく式索引・部分索引には置けない。
            if crate::sql::vector_distance::distance_fn_from_name(&name.to_ascii_lowercase())
                .is_some()
            {
                return Err(SqlSurfaceError::FeatureNotSupported {
                    detail: "distance expressions are not supported in an index expression"
                        .to_string(),
                });
            }
            let two_arg_timezone = name.eq_ignore_ascii_case("timezone") && args.len() == 2;
            if !two_arg_timezone && args.iter().any(|a| ty_of(a) == Some(ExprType::TimestampTz)) {
                return Err(not_immutable());
            }
            // 2 引数 `timezone(<zone>, <値>)` は、値が型なし文字列リテラル（セッション TZ で
            // `TIMESTAMPTZ` として解釈）または `DATE`（セッション TZ の 0 時へ変換）のとき、束縛が
            // セッション TZ 依存の暗黙変換を挿入し、再構築するセッションでキーが変わるため拒否する。
            if two_arg_timezone {
                if let Some(value) = args.get(1) {
                    if matches!(value, Expr::String(_)) || ty_of(value) == Some(ExprType::Date) {
                        return Err(not_immutable());
                    }
                }
            }
            // 3 引数 `date_trunc(<単位>, <値>, <ゾーン>)` は、束縛が非 TIMESTAMPTZ の値へ
            // セッション TZ 依存の暗黙変換を挿入するため、引数の型によらず拒否する。
            if name.eq_ignore_ascii_case("date_trunc") && args.len() == 3 {
                return Err(not_immutable());
            }
            args.iter().try_for_each(rec)
        }
        Expr::Binary { op, lhs, rhs } => {
            let (lt, rt) = (ty_of(lhs), ty_of(rhs));
            let tz = |t: Option<ExprType>| t == Some(ExprType::TimestampTz);
            let naive =
                |t: Option<ExprType>| matches!(t, Some(ExprType::Timestamp | ExprType::Date));
            let interval = |t: Option<ExprType>| t == Some(ExprType::Interval);
            let mixed_naive = (tz(lt) && naive(rt)) || (naive(lt) && tz(rt));
            let tz_interval_arith = matches!(op, BinOp::Add | BinOp::Sub)
                && ((tz(lt) && interval(rt)) || (interval(lt) && tz(rt)));
            if mixed_naive || tz_interval_arith || tz_vs_string_literal(lhs, rhs, lt, rt) {
                return Err(not_immutable());
            }
            rec(lhs)?;
            rec(rhs)
        }
        Expr::JsonAccess { lhs, rhs, .. } => {
            rec(lhs)?;
            rec(rhs)
        }
        // 距離式（SQL-74・Issue #2035）は式索引・部分索引の述語に置けない（fail-closed）。
        Expr::VectorDistance { .. } => Err(SqlSurfaceError::FeatureNotSupported {
            detail: "distance expressions are not supported in an index expression".to_string(),
        }),
        Expr::Case {
            operand,
            whens,
            else_result,
        } => {
            if let Some(o) = operand.as_deref() {
                rec(o)?;
            }
            for (cond, result) in whens {
                rec(cond)?;
                rec(result)?;
            }
            else_result.as_deref().map_or(Ok(()), rec)
        }
        Expr::Coalesce(items) | Expr::ArrayConstructor(items) => {
            let has_tz = items
                .iter()
                .any(|e| ty_of(e) == Some(ExprType::TimestampTz));
            if has_tz && items.iter().any(|e| matches!(e, Expr::String(_))) {
                return Err(not_immutable());
            }
            items.iter().try_for_each(rec)
        }
        Expr::NullIf(a, b) | Expr::IsDistinctFrom { lhs: a, rhs: b, .. } => {
            if tz_vs_string_literal(a, b, ty_of(a), ty_of(b)) {
                return Err(not_immutable());
            }
            rec(a)?;
            rec(b)
        }
        Expr::RegexMatch { lhs, pattern, .. } => {
            rec(lhs)?;
            rec(pattern)
        }
        Expr::Collate { expr, .. } => rec(expr),
        Expr::Cast { expr: inner, ty } => {
            let src = ty_of(inner);
            // 配列は要素型で判定する（`TIMESTAMPTZ[]` ⇔ 文字列・naive 日時配列の変換も TZ 依存。Issue #3233）。
            let src_elem = array_source_elem(inner, schema, arith);
            let dst_elem = match ty {
                crate::sql::cast::CastType::Array(e) => Some(e.as_ref()),
                _ => None,
            };
            let src_tz = src == Some(ExprType::TimestampTz)
                || src_elem == Some(crate::catalog::ArrayElemType::TimestampTz);
            let dst_tz = matches!(ty, crate::sql::cast::CastType::TimestampTz)
                || dst_elem.is_some_and(|e| matches!(e, crate::sql::cast::CastType::TimestampTz));
            // 文字列リテラル等も含め、`TIMESTAMPTZ` への変換は評価時のセッション TZ に依存する。
            let tz_conversion = (src_tz && !dst_tz) || (dst_tz && !src_tz);
            let src_elem_datetime = src_elem.is_some_and(|e| {
                use crate::catalog::ArrayElemType as E;
                matches!(e, E::Date | E::Time | E::Timestamp | E::TimestampTz)
            });
            let src_elem_text = src_elem.is_some_and(|e| {
                use crate::catalog::ArrayElemType as E;
                matches!(e, E::Text | E::Varchar(_) | E::Bpchar(_))
            });
            let dst_elem_text = dst_elem.is_some_and(cast_is_text_family);
            let dst_elem_datetime = dst_elem.is_some_and(cast_is_datetime);
            let text_datetime = (cast_is_text_family(ty) && src.is_some_and(is_datetime_type))
                || (cast_is_datetime(ty) && src == Some(ExprType::Text))
                || (cast_is_text_family(ty) && src_elem_datetime)
                || (dst_elem_datetime && (src == Some(ExprType::Text) || src_elem_text))
                || (dst_elem_text && src_elem_datetime);
            if tz_conversion || text_datetime {
                return Err(not_immutable());
            }
            rec(inner)
        }
        Expr::SqlJsonQuery(q) => q.children().into_iter().try_for_each(rec),
        Expr::Subscript { base, subscript } => {
            rec(base)?;
            match subscript {
                ArraySubscript::Index(i) => rec(i),
                ArraySubscript::Slice { lo, hi } => {
                    for bound in [lo, hi].into_iter().flatten() {
                        rec(bound)?;
                    }
                    Ok(())
                }
            }
        }
        Expr::Quantified { lhs, rhs, .. } => {
            if tz_vs_string_literal(lhs, rhs, ty_of(lhs), ty_of(rhs)) {
                return Err(not_immutable());
            }
            rec(lhs)?;
            rec(rhs)
        }
    }
}

/// 一方が `TIMESTAMPTZ` 型、他方が型なし文字列リテラルか。束縛は文字列リテラルを
/// セッション TZ で `TIMESTAMPTZ` へ暗黙変換する（`bind_unknown_literal_against`）ため、
/// 索引キーが再構築するセッションに依存する（INDEX-10 の `42P17` 対象）。
fn tz_vs_string_literal(
    lhs: &Expr,
    rhs: &Expr,
    lt: Option<crate::sql::udf_call::ExprType>,
    rt: Option<crate::sql::udf_call::ExprType>,
) -> bool {
    use crate::sql::udf_call::ExprType;
    let tz = |t: Option<ExprType>| t == Some(ExprType::TimestampTz);
    (tz(lt) && matches!(rhs, Expr::String(_))) || (tz(rt) && matches!(lhs, Expr::String(_)))
}

/// 結果型が索引キーにできるか（`Text`／`Scalar`／`Date`／`Timestamp`／`Time`／`TimestampTz`）。
/// それ以外は固定文言の `0A000`（`ExprType` の全 variant を網羅する）。
fn check_index_result_type(ty: crate::sql::udf_call::ExprType) -> Result<(), SqlSurfaceError> {
    use crate::sql::udf_call::ExprType;
    match ty {
        ExprType::Text
        | ExprType::Scalar
        | ExprType::Date
        | ExprType::Timestamp
        | ExprType::Time
        | ExprType::TimestampTz => Ok(()),
        ExprType::Vector
        | ExprType::Bool
        | ExprType::Interval
        | ExprType::Json
        | ExprType::JsonText
        | ExprType::Numeric
        | ExprType::Uuid
        | ExprType::Bytea
        | ExprType::Bit
        | ExprType::Oid
        | ExprType::Reg(_)
        | ExprType::Array => Err(SqlSurfaceError::FeatureNotSupported {
            detail: MSG_RESULT_TYPE.to_string(),
        }),
    }
}

/// 式要素 1 個を `schema` に対して束縛する（INDEX-10、Issue #1648）。判定順:
/// 1. 式木内の `COLLATE`（入れ子含む）は `0A000`
/// 2. 定義時セッション TZ でゾーン無し `TIMESTAMPTZ` リテラルを確定値へ畳む
/// 3. 束縛（未知列 `42703`・型不整合 `42883`／`42804` 等は束縛側のエラーをそのまま透過）
/// 4. 型に依存する決定性の再判定（`42P17`）
/// 5. 結果型ゲート（`0A000`）
/// 6. 正規化テキストへ描画し、再解析して元の式と一致することを確認（不一致は `0A000`）
/// 7. 参照列の抽出
///
/// 保存するのは 6 の正規化テキストだけで、呼び出し元の生入力を連結しない。UDF レジストリは
/// 空（構文段が組み込み以外の関数を拒否済みで、セッション外で消える関数に依存しない）。
///
/// `arith` は索引の計算の版（Issue #4647。新しい索引は [`ExprArith::NEW_STORED_DEFINITION`]、保存済みの
/// 索引は記録の版）で、結果の [`BoundIndexExpression::arith`] にそのまま載る。
pub(crate) fn bind_index_expression(
    expr: &Expr,
    schema: &crate::catalog::TableSchema,
    arith: ExprArith,
) -> Result<BoundIndexExpression, SqlSurfaceError> {
    if expr_contains_collate(expr) {
        return Err(SqlSurfaceError::FeatureNotSupported {
            detail: MSG_COLLATE.to_string(),
        });
    }
    let folded = fold_session_local_literals(expr)?;
    let udfs = crate::sql::udf_call::UdfRegistry::default();
    let mut budget = crate::sql::udf_call::MAX_EXPR_NODES;
    let (bound, ty) =
        crate::sql::udf_call::bind_order_expr(&folded, schema, &udfs, &mut budget, arith)?;
    check_bound_index_expression_determinism(&folded, schema, arith)?;
    check_index_result_type(ty)?;
    let sql = crate::sql::check_constraint::render_expr(&folded);
    let not_storable = || SqlSurfaceError::FeatureNotSupported {
        detail: MSG_NOT_STORABLE.to_string(),
    };
    let reparsed =
        crate::sql::allowlist::parse_index_expression_text(&sql).map_err(|_| not_storable())?;
    if reparsed != folded {
        return Err(not_storable());
    }
    let references_embedding = crate::sql::udf_call::references_embedding(&bound);
    let mut mask = vec![false; schema.columns.len()];
    crate::sql::udf_call::mark_referenced_scalar_columns(&bound, &mut mask);
    // VECTOR 列の参照は走査マスクに現れない（埋め込みは別経路で渡す）ため、参照した場合は
    // VECTOR 列を依存列に含める（`DROP COLUMN` の連鎖削除・`RENAME`／`ALTER TYPE` の拒否の判定漏れを防ぐ）。
    let referenced_columns: Vec<String> = schema
        .columns
        .iter()
        .zip(&mask)
        .filter(|(c, used)| **used || (references_embedding && c.ty.is_vector()))
        .map(|(c, _)| c.name.clone())
        .collect();
    let program = crate::sql::expr_program::ExprProgram::compile(&bound);
    Ok(BoundIndexExpression {
        bound,
        ty,
        program,
        sql,
        referenced_columns,
        references_embedding,
        arith,
    })
}

/// 保存した式索引の要素を、いまの描画の綴りにして返す。以前の版は列 `"true"`・`"false"`・`"null"` を引用なしで
/// 保存することがあり、そのままでは下流の往復一致の検査（保存テキストと描き直しの比較）が破損とみなして、
/// 表への書き込みを拒否する。呼び出し元はカタログの索引定義の復号だけ。
///
/// 直すのは、差がこの 3 語の引用だけのとき。ほかの差は元のテキストのまま返し、下流の検査が破損として拒否する。
pub(crate) fn current_expression_text(stored: String) -> String {
    current_text(stored, |s| {
        let expr = crate::sql::allowlist::parse_index_expression_text(s).ok()?;
        Some(crate::sql::check_constraint::render_expr(&expr))
    })
}

/// [`current_expression_text`] の、部分索引の述語用の版。
pub(crate) fn current_predicate_text(stored: String) -> String {
    current_text(stored, |s| {
        let preds = crate::sql::allowlist::parse_index_predicate_text(s).ok()?;
        Some(crate::sql::check_constraint::render_predicates(&preds))
    })
}

/// 引用の有無で意味が変わる語（[`current_text`] の対象）。
const LITERAL_WORDS: [&str; 3] = ["true", "false", "null"];

fn current_text(stored: String, render: impl Fn(&str) -> Option<String>) -> String {
    let lower = stored.to_ascii_lowercase();
    if !LITERAL_WORDS.iter().any(|w| lower.contains(w)) {
        return stored;
    }
    match render(&stored) {
        Some(now) if now != stored && without_word_quotes(&now) == without_word_quotes(&stored) => {
            now
        }
        _ => stored,
    }
}

/// 文字列リテラルの外にある [`LITERAL_WORDS`] の二重引用符を外した写し（比較専用）。
fn without_word_quotes(sql: &str) -> String {
    let mut out = String::with_capacity(sql.len());
    // `'` で区切ると、奇数番目がリテラルの中身になる（`''` は空の区間を挟んで元の側へ戻る）。
    for (i, part) in sql.split('\'').enumerate() {
        if i > 0 {
            out.push('\'');
        }
        if i % 2 == 1 {
            out.push_str(part);
            continue;
        }
        // 同じく `"` で区切ると、奇数番目が引用付きの名前になる。
        for (k, name) in part.split('"').enumerate() {
            if k % 2 == 1 && !LITERAL_WORDS.iter().any(|w| name.eq_ignore_ascii_case(w)) {
                out.push('"');
                out.push_str(name);
                out.push('"');
            } else {
                out.push_str(name);
            }
        }
    }
    out
}

/// 保存済みの式テキストを `schema` で再束縛する（INDEX-10、Issue #1651）。`RENAME COLUMN` の追随
/// （`rename` が `Some((旧名, 新名))`。AST 上の識別子写像で、文字列置換は使わない。1 回の走査で全識別子へ
/// 一括適用されるため列名の入れ替えでも連鎖置換が起きない）と、`ALTER COLUMN TYPE` の再束縛
/// （`rename` が `None`。新しい型で束縛・決定性・結果型ゲートを再判定する）が共有する唯一の経路。
/// 保存テキストは untrusted として再解析し、[`bind_index_expression`] が往復一致まで確認する。
/// `arith` は保存済みの索引の計算の版で、書き直した後も同じ版を保つ。
pub(crate) fn rebind_stored_index_expression(
    stored_sql: &str,
    schema: &crate::catalog::TableSchema,
    rename: Option<(&str, &str)>,
    arith: ExprArith,
) -> Result<BoundIndexExpression, SqlSurfaceError> {
    let parsed = crate::sql::allowlist::parse_index_expression_text(stored_sql)?;
    let expr = match rename {
        Some((old, new)) => crate::sql::check_constraint::map_expr_idents(&parsed, &|c| {
            if c == old {
                new.to_string()
            } else {
                c.to_string()
            }
        }),
        None => parsed,
    };
    bind_index_expression(&expr, schema, arith)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sql::lexer::tokenize;

    fn toks(sql: &str) -> Vec<Token> {
        tokenize(sql).expect("tokenize")
    }

    fn pre_code(sql: &str) -> Option<&'static str> {
        use crate::error_format::ClassifiedError;
        precheck_index_tokens(&toks(sql), IndexExprSite::Key)
            .err()
            .map(|e| e.error_class().wire_code())
    }

    #[test]
    fn precheck_classifies_aggregate_window_subquery_srf() {
        assert_eq!(pre_code("count(*)"), Some("42803"));
        assert_eq!(pre_code("sum(a)"), Some("42803"));
        assert_eq!(pre_code("sum(a) OVER ()"), Some("42P20"));
        assert_eq!(pre_code("row_number() OVER ()"), Some("42P20"));
        assert_eq!(pre_code("(SELECT 1)"), Some("0A000"));
        assert_eq!(pre_code("a IN (SELECT b FROM t)"), Some("0A000"));
        assert_eq!(pre_code("unnest(a)"), Some("0A000"));
        // OVER の無い順位関数・非窓関数への OVER は 42601（fail-closed）。
        assert_eq!(pre_code("row_number()"), Some("42601"));
        assert_eq!(pre_code("lower(a) OVER ()"), Some("42601"));
        // 通常の式は通す。
        assert_eq!(pre_code("lower(a)"), None);
        assert_eq!(pre_code("a + 1"), None);
    }

    #[test]
    fn precheck_is_leftmost_first() {
        assert_eq!(
            pre_code("coalesce(sum(a) OVER (), (SELECT 1))"),
            Some("42P20")
        );
        assert_eq!(pre_code("coalesce((SELECT 1), sum(a))"), Some("0A000"));
        assert_eq!(pre_code("coalesce(max(a), (SELECT 1))"), Some("42803"));
    }

    #[test]
    fn element_end_stops_at_top_level_delimiters() {
        let t = toks("lower(a, b), c)");
        let end = element_end(&t, 0);
        assert!(matches!(t.get(end), Some(Token::Punct(','))));
        let t = toks("a + 1)");
        let end = element_end(&t, 0);
        assert!(matches!(t.get(end), Some(Token::Punct(')'))));
        // 閉じ括弧が無ければ終端は末尾。
        let t = toks("lower(a");
        assert_eq!(element_end(&t, 0), t.len());
        // `ARRAY[...]` 内のカンマでは切らない。
        let t = toks("ARRAY[a, b], c)");
        let end = element_end(&t, 0);
        assert!(matches!(t.get(end), Some(Token::Punct(','))));
        assert_eq!(end, 6);
    }
    // --- 束縛段（Issue #1648） -------------------------------------------------------

    fn bind_schema() -> crate::catalog::TableSchema {
        use crate::catalog::{ArrayElemType, ArrayType, ColumnDef, ColumnType, TableSchema};
        TableSchema::new(
            "t",
            vec![
                ColumnDef::new("embedding", ColumnType::Vector(2), false),
                ColumnDef::new("lang", ColumnType::Text, true),
                ColumnDef::new("body", ColumnType::Text, true),
                ColumnDef::new("n", ColumnType::Integer, true),
                ColumnDef::new("at", ColumnType::Timestamp, true),
                ColumnDef::new("at_tz", ColumnType::TimestampTz, true),
                ColumnDef::new("flag", ColumnType::Boolean, true),
                ColumnDef::new(
                    "tz_arr",
                    ColumnType::Array(ArrayType::new(ArrayElemType::TimestampTz, 8).unwrap()),
                    true,
                ),
                ColumnDef::new(
                    "ts_arr",
                    ColumnType::Array(ArrayType::new(ArrayElemType::Timestamp, 8).unwrap()),
                    true,
                ),
                ColumnDef::new(
                    "txt_arr",
                    ColumnType::Array(ArrayType::new(ArrayElemType::Text, 8).unwrap()),
                    true,
                ),
            ],
        )
    }

    fn bind_sql(sql: &str) -> Result<BoundIndexExpression, SqlSurfaceError> {
        let expr = crate::sql::allowlist::parse_index_expression_text(sql)?;
        bind_index_expression(&expr, &bind_schema(), ExprArith::Float)
    }

    fn bind_code(sql: &str) -> &'static str {
        use crate::error_format::ClassifiedError;
        bind_sql(sql)
            .map(|_| "ok")
            .unwrap_or_else(|e| e.error_class().wire_code())
    }

    /// 描画した正規化テキストは再解析すると同じ木に戻り、再束縛しても同じテキストになる。
    #[test]
    fn bound_expression_text_round_trips() {
        for sql in [
            "lower(lang)",
            "COALESCE(lower(lang), upper(body), 'it''s')",
            "(n + 1) * 2",
            "CASE WHEN n > 1 THEN lower(lang) ELSE upper(lang) END",
            "NULLIF(lang, 'x')",
            "CAST(n AS text)",
            "length(lang) - 3",
            "substr(body, 1, 3)",
            "'multi\nline'",
        ] {
            let bound = bind_sql(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
            let again = bind_sql(&bound.sql).unwrap_or_else(|e| panic!("{}: {e}", bound.sql));
            assert_eq!(bound.sql, again.sql, "{sql}");
        }
        // 参照列は重複なし・スキーマ宣言順。
        let bound = bind_sql("COALESCE(lower(body), lower(lang), lower(body))").expect("bind");
        assert_eq!(bound.referenced_columns, vec!["lang", "body"]);
        assert!(!bound.references_embedding);
    }

    /// 結果型ゲート: 索引化できる型は通し、それ以外は固定文言の `0A000`。
    #[test]
    fn result_type_gate_is_closed() {
        for ok in ["lower(lang)", "n + 1", "at", "at_tz", "DATE '2020-01-01'"] {
            assert_eq!(bind_code(ok), "ok", "{ok}");
        }
        for unsupported in ["CAST(n AS numeric)", "CAST(lang AS uuid)"] {
            assert_eq!(bind_code(unsupported), "0A000", "{unsupported}");
        }
        // 束縛エラーは透過する。
        assert_eq!(bind_code("lower(nope)"), "42703");
    }

    /// 型によって決まる決定性の判定表（PostgreSQL 17 の IMMUTABLE でないオーバーロード）。
    #[test]
    fn type_dependent_determinism_table() {
        for not_immutable in [
            "date_part('hour', at_tz)",
            "CAST(at_tz AS date)",
            "CAST(at AS timestamptz)",
            "CAST(at AS text)",
            "CAST(lang AS timestamp)",
            "at_tz + INTERVAL '1 day'",
            "at_tz - at",
            "COALESCE(at_tz, TIMESTAMPTZ '2020-01-01 00:00:00+00')",
            "CASE WHEN at_tz > '2024-01-01 00:00:00' THEN 1 ELSE 0 END",
            "CASE WHEN '2024-01-01 00:00:00' < at_tz THEN 1 ELSE 0 END",
            "date_trunc('day', at, 'UTC')",
            "timezone('UTC', '2024-01-01 00:00:00')",
            "timezone('UTC', DATE '2024-01-01')",
        ] {
            // 最後の例は列そのものの型が同じで通る。除外して個別に確認する。
            if not_immutable.starts_with("COALESCE") {
                assert_eq!(bind_code(not_immutable), "ok", "{not_immutable}");
                continue;
            }
            assert_eq!(bind_code(not_immutable), "42P17", "{not_immutable}");
        }
        for immutable in [
            "date_part('hour', at)",
            "at + INTERVAL '1 day'",
            "timezone('UTC', at_tz)",
            "CAST(n AS text)",
        ] {
            assert_eq!(bind_code(immutable), "ok", "{immutable}");
        }
    }

    /// `TIMESTAMPTZ[]` と文字列・naive 日時配列の相互変換はセッション TZ に依存し、式索引では `42P17`（Issue #3233）。
    #[test]
    fn timestamptz_array_cast_is_not_immutable() {
        for sql in [
            "CAST(tz_arr AS text)",
            "CAST(tz_arr AS timestamp[])",
            "CAST(ts_arr AS timestamptz[])",
            "CAST(txt_arr AS timestamptz[])",
            "CAST(lang AS timestamptz[])",
            "CAST(tz_arr[1:2] AS text)",
            "CAST(array_cat(tz_arr, tz_arr) AS text)",
        ] {
            assert_eq!(bind_code(sql), "42P17", "{sql}");
        }
    }

    /// 分岐式（`COALESCE`／`CASE`／`NULLIF`）経由の `TIMESTAMPTZ[]` の文字列変換は immutable として受理されない
    /// （束縛段で配列列が拒否される場合も含め、`ok` にならないこと。fail-closed。Issue #3233）。
    #[test]
    fn timestamptz_array_cast_via_branch_expr_is_rejected() {
        for sql in [
            "CAST(COALESCE(tz_arr, tz_arr) AS text)",
            "CAST(CASE WHEN n > 0 THEN tz_arr ELSE tz_arr END AS text)",
            "CAST(NULLIF(tz_arr, tz_arr) AS text)",
        ] {
            assert_ne!(bind_code(sql), "ok", "{sql}");
        }
    }

    /// ゾーン無し `TIMESTAMPTZ` リテラルは、定義時のセッション TZ で UTC の確定値へ畳まれて保存される。
    /// 保存形は TZ に依存せず、再束縛しても同じテキストに戻る。
    #[test]
    fn session_local_timestamptz_literal_is_folded_at_definition() {
        let sql = "COALESCE(at_tz, TIMESTAMPTZ '2024-01-01 09:00:00')";
        let utc = bind_sql(sql).expect("utc").sql;
        let tokyo = {
            let tz = crate::datetime::SessionTimeZone::parse_setting("Asia/Tokyo").expect("tz");
            let _scope = crate::datetime::SessionTimeZoneScope::enter(tz);
            bind_sql(sql).expect("tokyo").sql
        };
        // 09:00 JST は 00:00 UTC。保存形は明示 offset の UTC 定数。
        assert_ne!(utc, tokyo);
        assert!(tokyo.contains("2024-01-01 00:00:00+00"), "{tokyo}");
        assert!(utc.contains("2024-01-01 09:00:00+00"), "{utc}");
        // 畳んだ後の保存形は、どの TZ で再束縛しても変わらない。
        let tz = crate::datetime::SessionTimeZone::parse_setting("America/New_York").expect("tz");
        let _scope = crate::datetime::SessionTimeZoneScope::enter(tz);
        assert_eq!(bind_sql(&tokyo).expect("rebind").sql, tokyo);
    }

    /// DST の欠落時刻は変換器が決定的に解決した UTC 値で保存される（元の micros を UTC として
    /// 流用しない）。
    #[test]
    fn session_local_timestamptz_literal_in_dst_gap_is_resolved_not_passed_through() {
        let tz = crate::datetime::SessionTimeZone::parse_setting("America/New_York").expect("tz");
        let _scope = crate::datetime::SessionTimeZoneScope::enter(tz);
        let sql = bind_sql("COALESCE(at_tz, TIMESTAMPTZ '2024-03-10 02:30:00')")
            .expect("bind")
            .sql;
        assert!(sql.contains("2024-03-10 07:30:00+00"), "{sql}");
    }

    /// 変換結果が範囲外になる `TIMESTAMPTZ` リテラルも拒否する。
    #[test]
    fn session_local_timestamptz_literal_out_of_range_fold_is_rejected() {
        let expr = Expr::TimestampTzLiteral {
            micros: i64::MAX,
            session_local: true,
        };
        assert!(fold_session_local_literals(&expr).is_err());
    }

    /// 式の最上位の `COLLATE` は束縛段でも `0A000`（構文段の最終ゲートの多層防御）。
    // tracked: #3534
    #[test]
    fn top_level_collate_is_rejected_at_binding() {
        let expr = crate::sql::allowlist::parse_index_expression_text("lang COLLATE \"C\"")
            .expect("parse");
        assert!(matches!(
            bind_index_expression(&expr, &bind_schema(), ExprArith::Float),
            Err(SqlSurfaceError::FeatureNotSupported { .. })
        ));
    }
}

/// 式左辺の LIKE 述語（SQL-54、Issue #1781）が部分索引述語の決定性検査で
/// 式として検査されることの単体テスト。
#[cfg(test)]
mod like_lhs_expr_tests {
    use super::*;
    use crate::sql::udf_call::Expr;

    fn like_with_lhs(lhs: Expr) -> WherePredicate {
        WherePredicate::Prefix {
            lhs,
            pattern: "a%".to_string(),
            case_insensitive: false,
        }
    }

    #[test]
    fn bare_column_lhs_is_accepted_and_expr_lhs_is_rejected() {
        let col = like_with_lhs(Expr::Ident("name".to_string()));
        assert!(check_index_predicate_determinism(&[col]).is_ok());
        let nondet = like_with_lhs(Expr::Call {
            name: "random".to_string(),
            args: vec![],
        });
        assert!(check_index_predicate_determinism(&[nondet]).is_err());
        let det = like_with_lhs(Expr::Call {
            name: "lower".to_string(),
            args: vec![Expr::Ident("name".to_string())],
        });
        assert!(matches!(
            check_index_predicate_determinism(&[det]),
            Err(SqlSurfaceError::FeatureNotSupported { .. })
        ));
    }

    /// Issue #2217: 組み込み以外の関数は、従来版では `0A000`、保留版では最初の呼び出しの手がかりを返す。
    /// 保留より前に確定した拒否（非決定的な組み込み）は保留版でも `Err` のまま（判定順は不変）。
    #[test]
    fn user_function_is_rejected_by_the_classic_check_and_deferred_by_the_deferring_one() {
        let call = Expr::Call {
            name: "f".to_string(),
            args: vec![Expr::Ident("a".to_string()), Expr::Number("1".to_string())],
        };
        assert!(matches!(
            check_index_expression_determinism(&call, IndexExprSite::Key),
            Err(SqlSurfaceError::FeatureNotSupported { .. })
        ));
        let pending = check_index_expression_determinism_deferring_udf(&call, IndexExprSite::Key)
            .expect("deferred");
        assert_eq!(
            pending,
            Some(IndexUserFunctionRef {
                name: "f".to_string(),
                arity: 2,
                site: IndexExprSite::Key,
            })
        );
        let nondet_first = Expr::Binary {
            op: crate::sql::udf_call::BinOp::Add,
            lhs: Box::new(Expr::Call {
                name: "random".to_string(),
                args: vec![],
            }),
            rhs: Box::new(call),
        };
        assert!(matches!(
            check_index_expression_determinism_deferring_udf(&nondet_first, IndexExprSite::Key),
            Err(SqlSurfaceError::InvalidObjectDefinition { .. })
        ));
    }
}
