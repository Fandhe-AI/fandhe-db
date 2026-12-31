//! `CREATE TABLE` の `CHECK` 制約（TABLE-16・TASK-204、Issue #906）の意味論検証・
//! 正規化レンダリング・書き込み時コンパイル/評価を担う。
//!
//! - 検証: 構文段が組み立てた [`ParsedCheck`] を `sql::parser::bind_check_predicates`
//!   （WHERE と束縛経路を共有する CHECK 専用ラッパー）へ委譲する（第 2 の評価器は
//!   作らない）。CHECK 固有の検証は参照可能な要素の絞り込み（`visible()`・セッション
//!   UDF・WASM UDF・未知関数の拒否）と正規化レンダリングの往復一致のみ。
//! - 評価: `CompiledChecks` が書き込み時の単一検査点
//!   `constraint::enforce_row_constraints_in_txn`（明示トランザクション中も同じ）から
//!   呼ばれ、述語木を Kleene 三値で評価する。違反は FALSE のときだけで UNKNOWN は合格。
//! - 式比較で参照できるのは疑似列 `id`・`VECTOR` 列（`vec_norm`/`vec_sum`/`vec_div`
//!   経由）・INTEGER/BIGINT/REAL/DOUBLE 列。TEXT/BOOLEAN/DATE/NUMERIC 等は拒否される。
//!   NULL・非有限値・精度の評価規則は `docs/design/sql-check-constraint.md` 参照。

use crate::catalog::{CheckConstraint, TableSchema};
use crate::declarative_filter::MetadataFilter;
use crate::sql::allowlist::{ParsedCheck, SqlSurfaceError, WherePredicate};
use crate::sql::expr_program::StackValue;
use crate::sql::name_match::{find_name, NameMatch};
use crate::sql::udf_call::{self, Expr, ExprArith, ValueFunctionKind};
use crate::sql::where_tree::{BoundConjunction, BoundOrGroup, Truth};
use crate::tenant::TenantWriteError;

/// `predicates` を `sql::allowlist::Parser::parse_where`／`parse_check_body` と
/// 同じ文法の正規化 SQL テキストへレンダリングする（`AND` 連結。括弧を含まない）。
/// 生成したテキストは常に
/// [`crate::sql::allowlist::parse_check_predicate_text`] で再パースできる
/// （往復一致は呼び出し元 [`validate_and_build`] が検証する）。
pub(crate) fn render_predicates(predicates: &[WherePredicate]) -> String {
    render_predicates_with(predicates, false)
}

/// [`render_predicates`] の真偽定数対応版（ポリシー式用。RLS-13・Issue #2274）。構文段が
/// `TRUE` を「述語なし」、`FALSE` を「分岐 0 個の `Or`」へ畳むため、空の述語列を `TRUE`、
/// 分岐 0 個の `Or` を `FALSE` として描画し、再解析で同じ木へ戻す。
pub(crate) fn render_predicates_with_bool_consts(predicates: &[WherePredicate]) -> String {
    render_predicates_with(predicates, true)
}

fn render_predicates_with(predicates: &[WherePredicate], consts: bool) -> String {
    if consts && predicates.is_empty() {
        return "TRUE".to_string();
    }
    predicates
        .iter()
        .map(|p| render_predicate(p, consts))
        .collect::<Vec<_>>()
        .join(" AND ")
}

/// 述語の列名の描画。日時の語と同じ綴りの列は、値として読み直されないよう引用する。
fn column_ref(column: &str) -> std::borrow::Cow<'_, str> {
    if crate::sql::lexer::is_value_function_keyword(column) {
        std::borrow::Cow::Owned(format!("\"{column}\""))
    } else {
        std::borrow::Cow::Borrowed(column)
    }
}

fn render_predicate(predicate: &WherePredicate, consts: bool) -> String {
    match predicate {
        WherePredicate::Equality { column, value } => {
            let column = column_ref(column);
            format!("{column} = '{}'", escape_literal(value))
        }
        WherePredicate::Prefix {
            lhs,
            pattern,
            case_insensitive,
        } => {
            let kw = if *case_insensitive { "ILIKE" } else { "LIKE" };
            let lhs_sql = match lhs.as_bare_column() {
                Some(column) => column_ref(column).into_owned(),
                None => render_expr(lhs),
            };
            format!("{lhs_sql} {kw} '{}'", escape_literal(pattern))
        }
        WherePredicate::PredicateCall { name } => format!("{name}()"),
        WherePredicate::BoolEquality { column, value } => {
            let column = column_ref(column);
            format!("{column} = {}", if *value { "true" } else { "false" })
        }
        WherePredicate::BoolColumn { column } => render_column_operand(column),
        WherePredicate::Compare { column, op, value } => {
            let column = column_ref(column);
            format!(
                "{column} {} '{}'",
                compare_op_str(*op),
                escape_literal(value)
            )
        }
        WherePredicate::Expression(expr) => render_expression_predicate(expr),
        // SQL-24・TABLE-16（Issue #3244）: 列を左辺にとる `IN`／`BETWEEN`／`IS [NOT] NULL`／
        // その `NOT` も CHECK で受理するため、正規化描画は再パースで同じ AST へ戻る形にする
        // （往復一致は `build_check_constraint` が検証する）。
        WherePredicate::InList { column, values } => {
            let items = values
                .iter()
                .map(|v| format!("'{}'", escape_literal(v)))
                .collect::<Vec<_>>()
                .join(", ");
            let column = column_ref(column);
            format!("{column} IN ({items})")
        }
        WherePredicate::Between { column, low, high } => {
            let column = column_ref(column);
            format!(
                "{column} BETWEEN '{}' AND '{}'",
                escape_literal(low),
                escape_literal(high)
            )
        }
        WherePredicate::IsNull { column, negated } => {
            let column = column_ref(column);
            if *negated {
                format!("{column} IS NOT NULL")
            } else {
                format!("{column} IS NULL")
            }
        }
        WherePredicate::Not(inner) => format!("NOT {}", render_predicate(inner, consts)),
        // 数値の `IN`／`BETWEEN` の展開で生じる `Or`（Issue #3244）を括弧付きで描く。利用者が
        // 書いた `OR` も受理済み（Issue #3243）で、同じ枝で描く。
        WherePredicate::Or(branches) => {
            if consts && branches.is_empty() {
                return "FALSE".to_string();
            }
            let rendered: Vec<String> = branches
                .iter()
                .map(|branch| render_predicates_with(branch, consts))
                .collect();
            format!("({})", rendered.join(" OR "))
        }
        // Issue #927・SQL-29 (a)・TASK-213: `CHECK (...)` 本体も `Parser::new`
        // の既定（`subquery_ctx == None`）で解析するため、構文段が既に `42601`
        // で拒否し到達しない（`Or` と同じ防御的経路）。
        WherePredicate::InSubquery { .. }
        | WherePredicate::Exists { .. }
        | WherePredicate::ScalarSubqueryCompare { .. }
        | WherePredicate::QuantifiedSubqueryCompare { .. }
        | WherePredicate::IdCompare { .. }
        | WherePredicate::CorrelatedExists(_) => String::new(),
        WherePredicate::RowCompare { lhs, op, rhs } => render_row_compare(lhs, *op, rhs),
    }
}

/// 単独で値になる位置の列名。裸で出すと再解析でリテラルや値関数に化ける名前は、二重引用符付きで出す。
fn render_column_operand(name: &str) -> String {
    if ValueFunctionKind::from_keyword(name).is_some()
        || ["null", "true", "false"]
            .iter()
            .any(|w| name.eq_ignore_ascii_case(w))
    {
        format!("\"{name}\"")
    } else {
        name.to_string()
    }
}

/// 行値比較 `(l1, ...) <op> (r1, ...)` の正規化描画（CHECK・VIEW 本文・部分索引が共有）。
/// 成分は [`render_expr`]、`!=` は `<>` へ正規化される（構文段は両方を同じ演算子へ畳む）。
pub(crate) fn render_row_compare(lhs: &[Expr], op: udf_call::ArrayCmpOp, rhs: &[Expr]) -> String {
    use udf_call::ArrayCmpOp;
    // 真偽値リテラルは、利用者が書いた裸の語で保存する。以前の版の列と読まれる位置では括弧で囲む。
    let item = |e: &Expr, facing: Option<&Expr>| match super::row_compare::bool_literal_word(e) {
        Some(word) if facing.is_some_and(|f| super::row_compare::literal_needs_parens(op, f)) => {
            format!("({word})")
        }
        Some(word) => word.to_string(),
        None => render_expr(e),
    };
    let side = |items: &[Expr], others: &[Expr]| {
        items
            .iter()
            .enumerate()
            .map(|(i, e)| item(e, others.get(i)))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let op_str = match op {
        ArrayCmpOp::Eq => "=",
        ArrayCmpOp::Ne => "<>",
        ArrayCmpOp::Lt => "<",
        ArrayCmpOp::Le => "<=",
        ArrayCmpOp::Gt => ">",
        ArrayCmpOp::Ge => ">=",
    };
    format!("({}) {op_str} ({})", side(lhs, rhs), side(rhs, lhs))
}

/// `WherePredicate::Expression` は常に `Expr::Binary { op: <比較演算子>, lhs, rhs }`
/// （`sql::allowlist::Parser::parse_where` が構造的に保証する）。頂点の比較は
/// 括弧で囲まず、両辺の算術部分式のみ [`render_expr`] が丸括弧を付けて
/// レンダリングする。
pub(crate) fn render_expression_predicate(expr: &Expr) -> String {
    match expr {
        Expr::Binary { op, lhs, rhs } => {
            format!(
                "{} {} {}",
                render_expr(lhs),
                binop_str(*op),
                render_expr(rhs)
            )
        }
        // 上記の構造的保証により到達しない（式述語の頂点は必ず比較演算子の
        // `Binary`）。防御的に生の式としてレンダリングする。
        other => render_expr(other),
    }
}

/// 正規表現のパターンを描画する。後置 `COLLATE` は括弧で包まない（パターン位置の構文は
/// 文字列リテラル・`NULL` の直書きだけで、括弧付きは再解析できない）。
fn render_regex_pattern(pattern: &Expr) -> String {
    match pattern {
        Expr::Collate { expr, collation } => format!(
            "{} COLLATE \"{}\"",
            render_regex_pattern(expr),
            collation.sql_name()
        ),
        other => render_expr(other),
    }
}

/// 算術部分式のレンダリング。`Expr::Binary`（`+ - * /`）は常に丸括弧で囲み、
/// 元の木構造に依存しない一意な往復（`parse(render(x)) == x`）を保証する
/// （括弧を省略すると演算子優先順位により異なる木が同一テキストへレンダリング
/// され得るため）。
pub(crate) fn render_expr(expr: &Expr) -> String {
    match expr {
        Expr::Number(s) => s.clone(),
        // Issue #919・SQL-26: 文字列リテラルは SQL の標準的な引用符エスケープ
        // （`'` → `''`）で往復可能にレンダリングする（`parse(render(x)) == x`
        // 契約。`escape_literal` は同モジュールの既存ヘルパーを共有する）。
        Expr::String(s) => format!("'{}'", escape_literal(s)),
        // 時刻の SQL 値関数予約語（`current_date` 等）と同名の列は、再解析で
        // `Expr::ValueFunction` に化けないよう二重引用符付きで出す（SQL-37・Issue #1586）。
        // 予約語以外は従来どおり引用なし（既存の保存形式との互換維持）。
        Expr::Ident(name) => render_column_operand(name),
        // 時刻の値関数は CHECK 本体で `42601` として拒否される（SQL-37・TABLE-16。
        // `udf_call::first_non_builtin_call`）ため通常は到達しないが、網羅のため往復できる形で出す。
        Expr::ValueFunction { kind, precision } => match precision {
            Some(p) => format!("{}({p})", kind.as_sql()),
            None => kind.as_sql().to_string(),
        },
        // 式の照合指定（TABLE-28・Issue #1609）。構文段が CHECK 本体での使用を `0A000` で
        // 拒否するため通常は到達しないが、全 variant 網羅のため往復できる丸括弧付きで出す
        // （照合名は許可リスト由来の固定文字列で、引用識別子の字句制約を出ない）。
        Expr::Collate { expr, collation } => {
            format!(
                "({} COLLATE \"{}\")",
                render_expr(expr),
                collation.sql_name()
            )
        }
        // SQL/JSON 問い合わせ関数（TABLE-25・Issue #2187）。CHECK 本体は構文段が `0A000` で
        // 拒否するため通常は到達しないが、全 variant 網羅のため往復できる形で出す。
        Expr::SqlJsonQuery(q) => render_sql_json_query(q),
        // `CAST`（SQL-47・Issue #1590）。構文段が CHECK 本体での使用を `0A000` で拒否するため通常は
        // 到達しないが、全 variant 網羅と往復のため、変換先は `CastType::to_sql` の固定語彙で出す。
        Expr::Cast { expr, ty } => format!("CAST({} AS {})", render_expr(expr), ty.to_sql()),
        // 配列コンストラクタ・添字（TABLE-35・Issue #1602）。構文段が CHECK 本体での使用を `0A000` で
        // 拒否するため通常は到達しないが、全 variant 網羅のため PG 構文で出す（基底は括弧付き）。
        Expr::ArrayConstructor(items) => format!(
            "ARRAY[{}]",
            items.iter().map(render_expr).collect::<Vec<_>>().join(", ")
        ),
        // 量化比較（TABLE-35・Issue #1603）。構文段が CHECK 本体での使用を `0A000` で拒否するため
        // 通常は到達しないが、全 variant 網羅のため PG 構文で出す。
        Expr::Quantified {
            op,
            quantifier,
            lhs,
            rhs,
        } => format!(
            "({} {} {}({}))",
            render_expr(lhs),
            op.as_sql(),
            match quantifier {
                udf_call::Quantifier::Any => "ANY",
                udf_call::Quantifier::All => "ALL",
            },
            render_expr(rhs)
        ),
        Expr::Subscript { base, subscript } => {
            let b = render_expr(base);
            match subscript {
                udf_call::ArraySubscript::Index(i) => format!("({b})[{}]", render_expr(i)),
                udf_call::ArraySubscript::Slice { lo, hi } => format!(
                    "({b})[{}:{}]",
                    lo.as_deref().map(render_expr).unwrap_or_default(),
                    hi.as_deref().map(render_expr).unwrap_or_default()
                ),
            }
        }
        // jsonb パス演算子（Issue #1596）。構文段が CHECK 本体での使用を `0A000` で拒否する
        // ため通常は到達しないが、`Expr` の全 variant を網羅するため、往復できる丸括弧付きで出す。
        Expr::JsonAccess { op, lhs, rhs } => format!(
            "({} {} {})",
            render_expr(lhs),
            op.as_sql(),
            render_expr(rhs)
        ),
        // 距離式（SQL-74・Issue #2035）。CHECK 本体はフラグが立たず構文段で拒否されるため通常は
        // 到達しないが、`Expr` の全 variant を網羅するため、往復できる丸括弧付きで出す。
        Expr::VectorDistance { kind, lhs, rhs } => format!(
            "({} {} {})",
            render_expr(lhs),
            kind.operator(),
            render_expr(rhs)
        ),
        // `POSITION` だけは SQL 標準の特殊構文 `POSITION(needle IN haystack)` を持つ
        // （`args` は `[haystack, needle]` の順。構文段はカンマ形を `42601` で拒否する）。
        // 汎用のカンマ形で出すと再パースできず、`validate_and_build` の往復検証が
        // fail-closed に拒否して `CREATE TABLE` が失敗する。他の組み込み関数は下の汎用腕で往復する。
        Expr::Call { name, args } if name.eq_ignore_ascii_case("position") => match args.as_slice()
        {
            [haystack, needle] => {
                // 元の綴りのまま往復させるため `name` をそのまま使う（リテラル
                // `"POSITION"` に固定すると、綴りが `"position"` 等のとき再パース結果の
                // `name` が一致せず往復が壊れる）。
                format!(
                    "{name}({} IN {})",
                    render_expr(needle),
                    render_expr(haystack)
                )
            }
            // 束縛済み `Expr::Call { name: "position", .. }` は構文段が常に
            // 2 引数（`haystack`／`needle`）で構築する不変条件を持つ（`parse_
            // function_call_expr` 参照）。崩れた場合でも `unreachable!` にはせず
            // （coding-rust.md「panic させない」）、下の汎用カンマ形へフォール
            // スルーする。生成テキストは呼び出し元の往復検証
            // （`validate_and_build`）が再パースの不一致として fail-closed に
            // 拒否するため、誤ったテキストが永続化されることはない。
            _ => {
                let rendered_args: Vec<String> = args.iter().map(render_expr).collect();
                format!("{name}({})", rendered_args.join(", "))
            }
        },
        Expr::Call { name, args } => {
            let rendered_args: Vec<String> = args.iter().map(render_expr).collect();
            format!("{name}({})", rendered_args.join(", "))
        }
        Expr::Binary { op, lhs, rhs } => {
            format!(
                "({} {} {})",
                render_expr(lhs),
                binop_str(*op),
                render_expr(rhs)
            )
        }
        // `CASE`／`COALESCE`／`NULLIF`（対象ビヘイビア: SQL-26。Issue #921）。
        // いずれも決定的な式のため CHECK 述語での使用を許可する
        // （`reject_forbidden_expr` 参照）。このテキストは永続化されて
        // 再パースされるため、`parse(render(x)) == x` の往復を単体テストで
        // 固定する。
        Expr::Null => "NULL".to_string(),
        Expr::Case {
            operand,
            whens,
            else_result,
        } => {
            let mut s = String::from("(CASE");
            // 単純形（Issue #3279）は被演算子を 1 回だけ描画し、WHEN には比較値を描画する。
            if let Some(operand) = operand {
                // 括弧付きで出す: 符号付き数値（`-1`）は単純 CASE の被演算子の開始判定
                // （構文段の先読み）を通らないため、往復を保つ（括弧は AST に残らない）。
                s.push_str(&format!(" ({})", render_expr(operand)));
            }
            for (cond, result) in whens {
                let rendered = if operand.is_some() {
                    render_expr(cond)
                } else {
                    render_condition(cond)
                };
                s.push_str(&format!(" WHEN {rendered} THEN {}", render_expr(result)));
            }
            if let Some(else_result) = else_result {
                s.push_str(&format!(" ELSE {}", render_expr(else_result)));
            }
            s.push_str(" END)");
            s
        }
        Expr::Coalesce(args) => {
            let rendered_args: Vec<String> = args.iter().map(render_expr).collect();
            format!("COALESCE({})", rendered_args.join(", "))
        }
        Expr::NullIf(lhs, rhs) => {
            format!("NULLIF({}, {})", render_expr(lhs), render_expr(rhs))
        }
        // 構文段が CHECK 本体での `IS [NOT] DISTINCT FROM` を拒否するため通常は到達しない
        // （網羅のための PG 構文描画。常に丸括弧で囲み往復の一意性を保つ。SQL-54）。
        Expr::IsDistinctFrom { negated, lhs, rhs } => format!(
            "({} IS {}DISTINCT FROM {})",
            render_expr(lhs),
            if *negated { "NOT " } else { "" },
            render_expr(rhs)
        ),
        // 構文段が CHECK 本体での `~` 系を `0A000` で拒否するため通常は到達しない
        // （網羅のための PG 構文描画。パターンの `'` は二重化。SQL-55・Issue #1787）。
        Expr::RegexMatch {
            negated,
            case_insensitive,
            lhs,
            pattern,
            raw_pattern_len: _,
        } => format!(
            "({} {} {})",
            render_expr(lhs),
            match (*negated, *case_insensitive) {
                (false, false) => "~",
                (false, true) => "~*",
                (true, false) => "!~",
                (true, true) => "!~*",
            },
            render_regex_pattern(pattern)
        ),
        // `DATE`／`TIMESTAMP` 型付きリテラル（対象ビヘイビア: SQL-26。
        // Issue #920）。解析済みの内部表現から正規化済みテキストを再構成する
        // （生文字列を保持しないため、区切り文字の表記揺れが往復で発生しない）。
        Expr::DateLiteral(days) => format!("DATE '{}'", crate::datetime::format_date(*days)),
        Expr::TimestampLiteral(micros) => {
            format!("TIMESTAMP '{}'", crate::datetime::format_timestamp(*micros))
        }
        // `INTERVAL` 型付きリテラル（Issue #1581）。三要素から正規形（`format_interval`）を
        // 再構成し、原文を連結しない（再パースで同じ三要素に戻る）。
        Expr::IntervalLiteral(v) => {
            format!("INTERVAL '{}'", crate::datetime::format_interval(v))
        }
        // `TIME` 型付きリテラル（Issue #1570）。`24:00:00` も `format_time` が往復できる形で返す。
        Expr::TimeLiteral(micros) => format!("TIME '{}'", crate::datetime::format_time(*micros)),
        // `TIMESTAMPTZ` 型付きリテラル（Issue #1576）。ゾーン無しの入力は定義時のセッション TZ で
        // UTC へ確定し、再パースで定義時と別の解釈にならないよう UTC の明示 offset（`+00`）で描く。
        Expr::TimestampTzLiteral {
            micros,
            session_local,
        } => {
            let utc = if *session_local {
                crate::datetime::with_current_session_time_zone(|tz| {
                    tz.timestamp_to_timestamptz(*micros)
                })
                .unwrap_or(*micros)
            } else {
                *micros
            };
            format!(
                "TIMESTAMPTZ '{}'",
                crate::datetime::format_timestamptz(utc, &crate::datetime::SessionTimeZone::utc())
            )
        }
    }
}

/// ゾーン無し `TIMESTAMPTZ` リテラル（`session_local = true`）を、`render_expr` と同じく
/// 定義時セッション TZ で UTC へ確定した定数（`session_local = false`）へ書き換える。
/// `build_check_constraint` の往復一致検証で、元 AST 側を再パース結果と同じ形に揃えるために使う。
fn normalize_session_local_expr(expr: &mut Expr) {
    match expr {
        Expr::TimestampTzLiteral {
            micros,
            session_local,
        } => {
            if *session_local {
                *micros = crate::datetime::with_current_session_time_zone(|tz| {
                    tz.timestamp_to_timestamptz(*micros)
                })
                .unwrap_or(*micros);
                *session_local = false;
            }
        }
        Expr::Call { args, .. } | Expr::Coalesce(args) => {
            args.iter_mut().for_each(normalize_session_local_expr);
        }
        Expr::Binary { lhs, rhs, .. }
        | Expr::JsonAccess { lhs, rhs, .. }
        | Expr::VectorDistance { lhs, rhs, .. } => {
            normalize_session_local_expr(lhs);
            normalize_session_local_expr(rhs);
        }
        Expr::NullIf(lhs, rhs)
        | Expr::IsDistinctFrom { lhs, rhs, .. }
        | Expr::RegexMatch {
            lhs, pattern: rhs, ..
        } => {
            normalize_session_local_expr(lhs);
            normalize_session_local_expr(rhs);
        }
        Expr::Case {
            operand,
            whens,
            else_result,
        } => {
            if let Some(o) = operand {
                normalize_session_local_expr(o);
            }
            for (cond, result) in whens.iter_mut() {
                normalize_session_local_expr(cond);
                normalize_session_local_expr(result);
            }
            if let Some(e) = else_result {
                normalize_session_local_expr(e);
            }
        }
        Expr::Collate { expr, .. } => normalize_session_local_expr(expr),
        _ => {}
    }
}

/// [`normalize_session_local_expr`] を述語列へ適用する（式を持たない述語は無変更）。
pub(crate) fn normalize_session_local_predicates(predicates: &mut [WherePredicate]) {
    for predicate in predicates {
        match predicate {
            WherePredicate::Expression(e) => normalize_session_local_expr(e),
            WherePredicate::RowCompare { lhs, rhs, .. } => {
                lhs.iter_mut()
                    .chain(rhs.iter_mut())
                    .for_each(normalize_session_local_expr);
            }
            WherePredicate::Not(inner) => {
                normalize_session_local_predicates(std::slice::from_mut(&mut **inner));
            }
            WherePredicate::Or(branches) => {
                for branch in branches {
                    normalize_session_local_predicates(branch);
                }
            }
            // 他の形の値は `String` リテラル等で session-local な TIMESTAMPTZ を持たない。
            // 追随漏れを検出するため列挙する（Issue #3245）。
            WherePredicate::Equality { .. }
            | WherePredicate::IsNull { .. }
            | WherePredicate::Prefix { .. }
            | WherePredicate::PredicateCall { .. }
            | WherePredicate::BoolEquality { .. }
            | WherePredicate::BoolColumn { .. }
            | WherePredicate::Compare { .. }
            | WherePredicate::InList { .. }
            | WherePredicate::Between { .. }
            | WherePredicate::InSubquery { .. }
            | WherePredicate::Exists { .. }
            | WherePredicate::ScalarSubqueryCompare { .. }
            | WherePredicate::QuantifiedSubqueryCompare { .. }
            | WherePredicate::IdCompare { .. }
            | WherePredicate::CorrelatedExists(_) => {}
        }
    }
}

/// `CASE WHEN` の条件（許可リストが常に比較の [`Expr::Binary`] に限定する）を、
/// 周囲を括弧で囲まずレンダリングする（`render_expression_predicate` の
/// トップレベル比較と同じ形。`sql::allowlist::Parser::parse_case_expr_inner` の
/// `cond` 文法〔`<value_expr> <cmp_op> <value_expr>`〕は括弧で囲まれた比較全体を
/// 受理しないため、`render_expr` の `Binary` 腕（常に括弧で囲む）をそのまま
/// 使うと往復〔`parse(render(x)) == x`〕が壊れる）。
fn render_condition(cond: &Expr) -> String {
    match cond {
        Expr::Binary { op, lhs, rhs } => {
            format!(
                "{} {} {}",
                render_expr(lhs),
                binop_str(*op),
                render_expr(rhs)
            )
        }
        other => render_expr(other),
    }
}

fn binop_str(op: udf_call::BinOp) -> &'static str {
    use udf_call::BinOp;
    match op {
        BinOp::Add => "+",
        BinOp::Sub => "-",
        BinOp::Mul => "*",
        BinOp::Div => "/",
        BinOp::Rem => "%",
        BinOp::Gt => ">",
        BinOp::Lt => "<",
        BinOp::Ge => ">=",
        BinOp::Le => "<=",
        BinOp::Eq => "=",
    }
}

fn compare_op_str(op: crate::sql::allowlist::CompareOp) -> &'static str {
    use crate::sql::allowlist::CompareOp;
    match op {
        CompareOp::Lt => "<",
        CompareOp::Le => "<=",
        CompareOp::Gt => ">",
        CompareOp::Ge => ">=",
    }
}

/// 文字列リテラルの `'` を `''` へエスケープする（SQL 文字列リテラルの標準的な
/// エスケープ規約。`sql::lexer` の文字列リテラル字句解析と対になる）。
fn render_sql_json_query(q: &udf_call::SqlJsonQueryExpr) -> String {
    use udf_call::SqlJsonBehavior;
    let render_behavior = |b: &SqlJsonBehavior| match b {
        SqlJsonBehavior::Error => "ERROR".to_string(),
        SqlJsonBehavior::Null => "NULL".to_string(),
        SqlJsonBehavior::True => "TRUE".to_string(),
        SqlJsonBehavior::False => "FALSE".to_string(),
        SqlJsonBehavior::Unknown => "UNKNOWN".to_string(),
        SqlJsonBehavior::EmptyArray => "EMPTY ARRAY".to_string(),
        SqlJsonBehavior::EmptyObject => "EMPTY OBJECT".to_string(),
        SqlJsonBehavior::Default(e) => format!("DEFAULT {}", render_expr(e)),
    };
    let mut out = format!(
        "{}({}, {}",
        q.kind.as_str(),
        render_expr(&q.context),
        render_expr(&q.path)
    );
    if !q.passing.is_empty() {
        let items: Vec<String> = q
            .passing
            .iter()
            .map(|(n, e)| format!("{} AS {n}", render_expr(e)))
            .collect();
        out.push_str(&format!(" PASSING {}", items.join(", ")));
    }
    if let Some(r) = &q.returning {
        out.push_str(&format!(" RETURNING {r}"));
    }
    if q.with_wrapper {
        out.push_str(" WITH WRAPPER");
    }
    match q.keep_quotes {
        Some(true) => out.push_str(" KEEP QUOTES"),
        Some(false) => out.push_str(" OMIT QUOTES"),
        None => {}
    }
    if let Some(b) = &q.on_empty {
        out.push_str(&format!(" {} ON EMPTY", render_behavior(b)));
    }
    if let Some(b) = &q.on_error {
        out.push_str(&format!(" {} ON ERROR", render_behavior(b)));
    }
    out.push(')');
    out
}

pub(crate) fn escape_literal(s: &str) -> String {
    s.replace('\'', "''")
}

/// `predicates`（[`WherePredicate::Expression`] のみ）・任意の
/// [`WherePredicate::PredicateCall`] を走査し、CHECK が禁止する要素を検出する。
/// `visible()`（`WherePredicate::PredicateCall`。RLS 文脈に依存し `id`／`VECTOR`
/// 列のみという CHECK の参照可能範囲〔テーブル列と `id` のみ〕を破る）と、
/// 組み込み関数以外の `Expr::Call`（セッション UDF・WASM UDF・未知関数。空の
/// `UdfRegistry` で束縛すると「未知の関数」〔`22000`〕へ丸まってしまい、CHECK の
/// 禁止要素として区別できないため、束縛より前にここで `42601` として検出する）
/// をいずれも `Err`（`42601`）として返す。
fn reject_forbidden_elements(predicates: &[WherePredicate]) -> Result<(), SqlSurfaceError> {
    for predicate in predicates {
        reject_forbidden_predicate(predicate)?;
    }
    Ok(())
}

/// [`reject_forbidden_elements`] の 1 述語ぶん。`OR` の各分岐・`NOT` の内側へ再帰し、
/// 禁止要素が `OR`／`NOT` の内側へ紛れて通る経路を作らない（Issue #3243。fail-closed）。
/// `match` はワイルドカードを使わず、将来の variant 追加で検査漏れが起きないようにする。
fn reject_forbidden_predicate(predicate: &WherePredicate) -> Result<(), SqlSurfaceError> {
    match predicate {
        WherePredicate::PredicateCall { name } => Err(SqlSurfaceError::unsupported(format!(
            "CHECK constraint predicate must not call {name}() (RLS-dependent predicates are not allowed)"
        ))),
        WherePredicate::Expression(expr) => reject_forbidden_expr(expr),
        // 行値比較は成分ごとに式述語と同じ検査をかける（展開形と同じ拒否）。
        WherePredicate::RowCompare { lhs, rhs, .. } => {
            lhs.iter().chain(rhs).try_for_each(reject_forbidden_expr)
        }
        // SQL-24・TABLE-16（Issue #3244）: 列を左辺にとる `IN`／`BETWEEN`／`IS [NOT] NULL` は
        // 受理する（評価は三値論理。左辺が式・TEXT の `BETWEEN` 等は束縛段が拒否する）。
        WherePredicate::InList { .. }
        | WherePredicate::Between { .. }
        | WherePredicate::IsNull { .. } => Ok(()),
        WherePredicate::Equality { .. }
        | WherePredicate::BoolEquality { .. }
        | WherePredicate::BoolColumn { .. }
        | WherePredicate::Compare { .. } => Ok(()),
        WherePredicate::Prefix { lhs, .. } if lhs.as_bare_column().is_some() => Ok(()),
        // 式左辺の LIKE（SQL-54、Issue #1781）は CHECK では未対応のため fail-closed。
        WherePredicate::Prefix { .. } => Err(SqlSurfaceError::unsupported(
            "LIKE with a non-column left operand is not supported in CHECK constraints",
        )),
        // `OR`（Issue #3243）: 各分岐を検査する。
        WherePredicate::Or(branches) => {
            for branch in branches {
                reject_forbidden_elements(branch)?;
            }
            Ok(())
        }
        // `NOT`（Issue #3243）: 構文段は否定を葉まで押し下げ、宣言的な葉だけを `Not` で
        // 包む。内側が許可形（等価・真偽比較・裸 BOOLEAN 列・範囲比較・列への LIKE）の
        // ときだけ受理し、それ以外（`NOT IN`／`NOT BETWEEN` 等）は fail-closed。
        WherePredicate::Not(inner) => match inner.as_ref() {
            WherePredicate::Equality { .. }
            | WherePredicate::BoolEquality { .. }
            | WherePredicate::BoolColumn { .. }
            | WherePredicate::Compare { .. } => Ok(()),
            WherePredicate::Prefix { lhs, .. } if lhs.as_bare_column().is_some() => Ok(()),
            WherePredicate::Prefix { .. } => Err(SqlSurfaceError::unsupported(
                "LIKE with a non-column left operand is not supported in CHECK constraints",
            )),
            // `NOT col IN (...)` 等（Issue #3244）。
            WherePredicate::InList { .. }
            | WherePredicate::Between { .. }
            | WherePredicate::IsNull { .. } => Ok(()),
            WherePredicate::PredicateCall { .. }
            | WherePredicate::Expression(_)
            | WherePredicate::Or(_)
            | WherePredicate::Not(_)
            | WherePredicate::InSubquery { .. }
            | WherePredicate::Exists { .. }
            | WherePredicate::ScalarSubqueryCompare { .. }
            | WherePredicate::QuantifiedSubqueryCompare { .. }
            | WherePredicate::IdCompare { .. }
            | WherePredicate::CorrelatedExists(_)
            | WherePredicate::RowCompare { .. } => Err(SqlSurfaceError::unsupported(
                "NOT over this predicate form is not supported in CHECK constraints",
            )),
        },
        // Issue #927・SQL-29 (a)・TASK-213: 構文段が既に `42601` で拒否するため通常は
        // 到達しない防御的経路。
        WherePredicate::InSubquery { .. }
        | WherePredicate::Exists { .. }
        | WherePredicate::ScalarSubqueryCompare { .. }
        | WherePredicate::QuantifiedSubqueryCompare { .. }
        | WherePredicate::IdCompare { .. }
        | WherePredicate::CorrelatedExists(_) => Err(SqlSurfaceError::unsupported(
            "CHECK constraint predicate must not contain a subquery",
        )),
    }
}

/// 列型に依存する CHECK の禁止形を検出する（Issue #3244）。`HALFVEC`／`INT8VEC`／`SPARSEVEC` 列
/// への `IS [NOT] NULL`（`NOT` の内側を含む）は、各列型の Issue が拒否を固定している範囲のため
/// `42601` のままにする（評価経路の保証範囲を本 Issue で広げない）。`VECTOR` 列は束縛段の既存の
/// 拒否に任せる。`Or` の分岐へ再帰する。`build_check_constraint` と `CompiledChecks::compile` が
/// [`reject_forbidden_elements`] の後に呼ぶ。
fn reject_vector_family_null_tests(
    schema: &TableSchema,
    predicates: &[WherePredicate],
) -> Result<(), SqlSurfaceError> {
    for predicate in predicates {
        match predicate {
            WherePredicate::IsNull { column, .. } => {
                let non_plain_vector = schema
                    .columns
                    .iter()
                    .any(|c| c.name == *column && c.ty.is_vector_family() && !c.ty.is_vector());
                if non_plain_vector {
                    return Err(SqlSurfaceError::unsupported(
                        "IS [NOT] NULL on this vector column type is not supported in CHECK constraints",
                    ));
                }
            }
            WherePredicate::Not(inner) => {
                reject_vector_family_null_tests(schema, std::slice::from_ref(inner.as_ref()))?;
            }
            WherePredicate::Or(branches) => {
                for branch in branches {
                    reject_vector_family_null_tests(schema, branch)?;
                }
            }
            // 列型ガードの対象は `IS [NOT] NULL` だけ。他の形は束縛段と
            // `reject_forbidden_elements` が担う。variant 追加時の追随漏れを
            // コンパイルエラーにするためワイルドカードを使わず列挙する（Issue #3245）。
            WherePredicate::Equality { .. }
            | WherePredicate::Prefix { .. }
            | WherePredicate::PredicateCall { .. }
            | WherePredicate::Expression(_)
            | WherePredicate::BoolEquality { .. }
            | WherePredicate::BoolColumn { .. }
            | WherePredicate::Compare { .. }
            | WherePredicate::InList { .. }
            | WherePredicate::Between { .. }
            | WherePredicate::InSubquery { .. }
            | WherePredicate::Exists { .. }
            | WherePredicate::ScalarSubqueryCompare { .. }
            | WherePredicate::QuantifiedSubqueryCompare { .. }
            | WherePredicate::IdCompare { .. }
            | WherePredicate::CorrelatedExists(_)
            | WherePredicate::RowCompare { .. } => {}
        }
    }
    Ok(())
}

/// `CHECK` 述語の式に組み込み関数以外の呼び出しが無いことを検査する。走査は
/// [`udf_call::first_non_builtin_call`]（連鎖ビュー本文の検査と共有）に一本化している。
fn reject_forbidden_expr(expr: &Expr) -> Result<(), SqlSurfaceError> {
    match udf_call::first_non_builtin_call(expr) {
        Some(name) => Err(SqlSurfaceError::unsupported(format!(
            "CHECK constraint predicate must not call non-builtin function {name}()"
        ))),
        None => Ok(()),
    }
}

/// `CHECK` 述語が依存するテーブル列名（`ALTER TABLE` の依存検査に使う。疑似列
/// `id` は含めない）を宣言順・重複なしで返す。3 つの情報源の和集合を取る
/// （漏れは制約を黙って壊す経路になるため、過剰側に倒す。fail-closed）:
///
/// 1. 束縛済み宣言的フィルタ（[`MetadataFilter`]）の参照列
/// 2. 束縛済み式フィルタのうち `VECTOR` 列を参照するもの（`vec_norm(embedding)`
///    等。組み込み関数の引数・算術式の内側を含む。[`udf_call::references_embedding`]
///    が再帰的に判定する）→ スキーマの `VECTOR` 列
/// 3. 未束縛の式述語（[`WherePredicate::Expression`]）に現れる識別子
///    （関数引数・算術式を再帰的に走査）のうち、スキーマの生存列名と一致するもの
///    （式内で参照できる列が将来拡張されても、束縛側の表現に依存せず依存列を
///    取りこぼさないための保険。1・2 で綴りどおりの列が入っていない識別子だけを
///    [`find_name`] で照合し、大小だけ違う列が複数あって決まらなければ `42703`）
fn referenced_column_names(
    schema: &TableSchema,
    predicates: &[WherePredicate],
    filters: &[MetadataFilter],
    expr_filters: &[udf_call::BoundExpr],
    or_filters: &[BoundOrGroup],
) -> Result<Vec<String>, SqlSurfaceError> {
    let mut out: Vec<String> = Vec::new();
    let mut push = |name: &str| {
        if !out.iter().any(|n| n == name) {
            out.push(name.to_string());
        }
    };
    for filter in filters {
        if let Some(column) = schema.columns.get(filter.column_index()) {
            push(&column.name);
        }
    }
    if expr_filters.iter().any(udf_call::references_embedding)
        || or_filters
            .iter()
            .any(crate::sql::where_tree::BoundOrGroup::references_embedding)
    {
        if let Some(column) = schema.columns.iter().find(|c| c.ty.is_vector()) {
            push(&column.name);
        }
    }
    // Issue #919・SQL-26、Issue #1075・TABLE-16 ポインタ: 束縛済み式フィルタが
    // 参照する TEXT/DATE/TIMESTAMP/数値（INTEGER/BIGINT/REAL/DOUBLE）列も同様に
    // 依存列へ含める（`lower(label)`・`qty > 0` 等。取りこぼすと `ALTER TABLE
    // DROP COLUMN` の依存検査をすり抜け、CHECK が参照する列を削除できてしまう）。
    let mut scalar_column_mask = vec![false; schema.columns.len()];
    for expr in expr_filters {
        udf_call::mark_referenced_scalar_columns(expr, &mut scalar_column_mask);
    }
    // 数値の `IN`／`BETWEEN` の展開で生じる OR 群（#3244）の内側の参照列も依存列へ含める
    // （取りこぼすと `ALTER TABLE DROP COLUMN` の依存検査をすり抜ける fail-open になる）。
    // 列マスクの規則は評価側（`CompiledChecks::compile`）と同じ `mark_scalar_column_mask`。
    for group in or_filters {
        group.mark_scalar_column_mask(&mut scalar_column_mask);
    }
    for (index, wanted) in scalar_column_mask.iter().enumerate() {
        if *wanted {
            if let Some(column) = schema.columns.get(index) {
                push(&column.name);
            }
        }
    }
    // Issue #3243: `OR` 群（`NOT (n = 0)` 等の脱糖結果を含む）の内側だけで参照される列も
    // 依存列へ含める（取りこぼすと DROP COLUMN の依存検査を素通りし CHECK を黙って壊す）。
    for group in or_filters {
        let mut indices: Vec<usize> = Vec::new();
        group.visit_column_indices(&mut |i| indices.push(i));
        for index in indices {
            if let Some(column) = schema.columns.get(index) {
                push(&column.name);
            }
        }
        if group.references_embedding() {
            if let Some(column) = schema.columns.iter().find(|c| c.ty.is_vector()) {
                push(&column.name);
            }
        }
    }
    fn collect_idents<'a>(expr: &'a Expr, acc: &mut Vec<&'a str>) {
        match expr {
            Expr::Number(_) | Expr::String(_) => {}
            Expr::Ident(name) => acc.push(name.as_str()),
            Expr::Call { args, .. } => {
                for arg in args {
                    collect_idents(arg, acc);
                }
            }
            Expr::Binary { lhs, rhs, .. }
            | Expr::JsonAccess { lhs, rhs, .. }
            | Expr::VectorDistance { lhs, rhs, .. } => {
                collect_idents(lhs, acc);
                collect_idents(rhs, acc);
            }
            Expr::Null | Expr::ValueFunction { .. } => {}
            Expr::Collate { expr, .. } | Expr::Cast { expr, .. } => collect_idents(expr, acc),
            Expr::ArrayConstructor(_) | Expr::Subscript { .. } | Expr::Quantified { .. } => {
                for child in expr.array_expr_children().into_iter().flatten() {
                    collect_idents(child, acc);
                }
            }
            Expr::SqlJsonQuery(q) => {
                collect_idents(&q.context, acc);
                collect_idents(&q.path, acc);
                for (_, e) in &q.passing {
                    collect_idents(e, acc);
                }
                for b in [&q.on_empty, &q.on_error].into_iter().flatten() {
                    if let udf_call::SqlJsonBehavior::Default(e) = b {
                        collect_idents(e, acc);
                    }
                }
            }
            Expr::Case {
                operand,
                whens,
                else_result,
            } => {
                if let Some(o) = operand {
                    collect_idents(o, acc);
                }
                for (cond, result) in whens {
                    collect_idents(cond, acc);
                    collect_idents(result, acc);
                }
                if let Some(else_result) = else_result {
                    collect_idents(else_result, acc);
                }
            }
            Expr::Coalesce(args) => {
                for a in args {
                    collect_idents(a, acc);
                }
            }
            Expr::NullIf(lhs, rhs)
            | Expr::IsDistinctFrom { lhs, rhs, .. }
            | Expr::RegexMatch {
                lhs, pattern: rhs, ..
            } => {
                collect_idents(lhs, acc);
                collect_idents(rhs, acc);
            }
            Expr::DateLiteral(_)
            | Expr::TimestampLiteral(_)
            | Expr::IntervalLiteral(_)
            | Expr::TimeLiteral(_)
            | Expr::TimestampTzLiteral { .. } => {}
        }
    }
    fn collect_predicate_idents<'a>(predicate: &'a WherePredicate, acc: &mut Vec<&'a str>) {
        match predicate {
            WherePredicate::Expression(expr) => collect_idents(expr, acc),
            // 行値の比較の展開は束縛の段の内側で行われ、ここで受ける述語は展開前のまま。成分の列は
            // 束縛済みの情報源にも入るが、ほかの式と同じく保険として集める。
            WherePredicate::RowCompare { lhs, rhs, .. } => {
                for e in lhs.iter().chain(rhs) {
                    collect_idents(e, acc);
                }
            }
            WherePredicate::Or(branches) => {
                for branch in branches {
                    for p in branch {
                        collect_predicate_idents(p, acc);
                    }
                }
            }
            WherePredicate::Not(inner) => collect_predicate_idents(inner, acc),
            // 宣言的な葉は束縛済みフィルタ（情報源 1）と OR 群（`visit_column_indices`）が
            // 依存列を収集するため、ここで重ねて push しない（記録列の網羅検査と順序を
            // 変えないため）。`PredicateCall`・サブクエリ系は `reject_forbidden_elements`
            // が拒否済みでここへは到達しない。ワイルドカードを避け追随漏れを検出する（Issue #3245）。
            WherePredicate::Equality { .. }
            | WherePredicate::IsNull { .. }
            | WherePredicate::Prefix { .. }
            | WherePredicate::PredicateCall { .. }
            | WherePredicate::BoolEquality { .. }
            | WherePredicate::BoolColumn { .. }
            | WherePredicate::Compare { .. }
            | WherePredicate::InList { .. }
            | WherePredicate::Between { .. }
            | WherePredicate::InSubquery { .. }
            | WherePredicate::Exists { .. }
            | WherePredicate::ScalarSubqueryCompare { .. }
            | WherePredicate::QuantifiedSubqueryCompare { .. }
            | WherePredicate::IdCompare { .. }
            | WherePredicate::CorrelatedExists(_) => {}
        }
    }
    let mut idents: Vec<&str> = Vec::new();
    for predicate in predicates {
        collect_predicate_idents(predicate, &mut idents);
    }
    for ident in idents {
        // 綴りどおりの列が情報源 1・2 で入っていれば、識別子の指す列は記録済み。
        if out.iter().any(|n| n == ident) {
            continue;
        }
        match find_name(&schema.columns, |c| c.name.as_str(), ident) {
            NameMatch::Found(column) => {
                if !out.contains(&column.name) {
                    out.push(column.name.clone());
                }
            }
            NameMatch::Missing => {}
            // 綴りどおりの列が無い `true`・`false` は真偽の定数で、列を指さない。
            NameMatch::Ambiguous if crate::sql::row_compare::is_bool_word(ident) => {}
            NameMatch::Ambiguous => return Err(SqlSurfaceError::undefined_column(ident)),
        }
    }
    Ok(out)
}

/// 永続化済み `CHECK` の述語テキストを再パース・再束縛し、依存列を再計算する
/// （[`referenced_column_names`] と同じ規則）。`catalog::Storage` の
/// `ALTER TABLE` 依存検査が、カタログに記録された `CheckConstraint::columns` と
/// 併用する（記録が欠けていても依存列を取りこぼさないための多層防御）。
/// 再計算自体の失敗は呼び出し元が「依存あり」として扱う（fail-closed）。束縛は制約の計算の版で行う。
pub(crate) fn recompute_referenced_columns(
    schema: &TableSchema,
    check: &CheckConstraint,
) -> Result<Vec<String>, SqlSurfaceError> {
    let predicates = crate::sql::allowlist::parse_check_predicate_text(&check.predicate_sql)?;
    reject_forbidden_elements(&predicates)?;
    let mut node_budget = crate::sql::udf_call::MAX_EXPR_NODES;
    let (metadata_filters, expr_filters, _rls_predicate_present, or_filters) =
        crate::sql::parser::bind_check_predicates(
            &predicates,
            schema,
            &mut node_budget,
            check.arith,
        )?;
    referenced_column_names(
        schema,
        &predicates,
        &metadata_filters,
        &expr_filters,
        &or_filters,
    )
}

/// `table` と列 `column`（`Some` のとき列制約・`None` のとき表制約）から
/// PostgreSQL 風の既定制約名を導出する（`<table>_<col>_check`／`<table>_check`）。
fn default_check_name(table: &str, column: Option<&str>) -> String {
    // SCHEMA 配下の表（内部キー `#<id>.<name>`。Issue #1717）は名前部から導出する（制約名は識別子規則に
    // 従い、内部 ID を含めない）。
    let table = crate::catalog::namespace::relation_name_part(table);
    match column {
        Some(col) => format!("{table}_{col}_check"),
        None => format!("{table}_check"),
    }
}

/// `candidate` が識別子として妥当かつ `used` に未登録なら採用し、そうでなければ
/// `_2`・`_3`... の接尾辞、それでも決まらなければ `check<N>` へフォールバックする
/// （PostgreSQL の暗黙制約名衝突解決に倣う。設計 D1 参照）。実装は
/// `catalog::resolve_constraint_name`（UNIQUE の既定名導出と共有する唯一の
/// 実装。Issue #1067）へ委譲し、フォールバック接頭辞のみ `"check"` を渡す
/// （挙動は本置き換え前と完全に同一）。
fn resolve_unique_name(candidate: &str, used: &[String]) -> String {
    crate::catalog::resolve_constraint_name(candidate, used, "check")
}

/// `CREATE TABLE` の構文段が組み立てた [`ParsedCheck`] 一覧を意味論検証し、
/// カタログへ永続化する [`CheckConstraint`] 一覧へ変換する（TABLE-16・
/// TASK-204、Issue #906。`sql::ddl::execute_create_table` から呼ばれる唯一の
/// 呼び出し元）。
///
/// 手順（宣言順に処理）: (1) 禁止要素の検出（`42601`） (2) `bind_where_predicates`
/// による意味論検証（列の存在・型・非有限値等。既存の `WHERE` と同一の
/// `wire_code`） (3) 参照列名の抽出 (4) 制約名の確定（明示 `CONSTRAINT` 名は
/// 一意性を検証、省略時は自動生成し衝突を接尾辞で解決） (5) 正規化レンダリング
/// と往復一致検証（`42601`）。
///
/// `schema` は列定義のみを持つ（`checks` が空の）[`TableSchema`] を渡すこと
/// （呼び出し元は `CHECK` 検証**前**の列定義だけで束縛する。TABLE-16 は他の
/// `CHECK` を参照する `CHECK` を許可しない）。
///
/// `arith` は作る制約の計算の版（Issue #4647。呼び出し元は [`ExprArith::NEW_STORED_DEFINITION`] を渡す）。
/// 論理ダンプの復元が制約に版を付けていれば（[`ParsedCheck`] の `restored_arith`）、そちらを使う。
pub(crate) fn validate_and_build(
    schema: &TableSchema,
    parsed: &[ParsedCheck],
    arith: ExprArith,
) -> Result<Vec<CheckConstraint>, SqlSurfaceError> {
    if parsed.len() > crate::catalog::MAX_CHECK_CONSTRAINTS_PER_TABLE {
        return Err(SqlSurfaceError::payload_too_large(
            "too many CHECK constraints in CREATE TABLE",
        ));
    }

    // 明示 `CONSTRAINT` 名は宣言位置に関わらず先に全件を確定する（自動生成名の
    // 接尾辞解決より前）。明示名同士の重複は常にユーザー入力の誤りとして `42601`
    // で拒否し、自動生成名は明示名を**すべて**避けて決める——宣言順（自動命名の
    // 制約と明示名の制約のどちらが先に現れるか）によらず、同じ入力集合からは
    // 常に同じ結果（受理なら同じ名前集合、重複なら同じエラー）になる。
    let mut explicit_names: Vec<&str> = Vec::new();
    for check in parsed {
        if let Some(name) = &check.name {
            crate::catalog::validate_identifier(name).map_err(|e| {
                SqlSurfaceError::unsupported(format!("invalid constraint name: {e}"))
            })?;
            if explicit_names.contains(&name.as_str()) {
                return Err(SqlSurfaceError::unsupported(format!(
                    "duplicate CHECK constraint name: {name}"
                )));
            }
            explicit_names.push(name.as_str());
        }
    }

    let mut used_names: Vec<String> = Vec::with_capacity(parsed.len());
    used_names.extend(explicit_names.iter().map(|n| n.to_string()));
    let mut built = Vec::with_capacity(parsed.len());
    for check in parsed {
        let name = match &check.name {
            // 明示名は `used_names` へ登録済み（上の事前確定）。
            Some(explicit) => explicit.clone(),
            None => {
                let candidate = default_check_name(&schema.name, check.column.as_deref());
                let resolved = resolve_unique_name(&candidate, &used_names);
                used_names.push(resolved.clone());
                resolved
            }
        };
        let arith = check.restored_arith.unwrap_or(arith);
        built.push(build_check_constraint(schema, check, name, arith)?);
    }
    Ok(built)
}

/// [`ParsedCheck`] 1 件分の意味論検証（禁止要素の検出 → `bind_check_predicates`
/// による束縛・列の存在・型検査 → 参照列名の抽出・上限判定 → 正規化
/// レンダリング・長さ上限・往復一致検証）を行い、永続化用の [`CheckConstraint`]
/// を組み立てる（TABLE-16・TASK-204、Issue #906。制約名の確定〔明示 or
/// 自動生成・衝突解決〕は呼び出し元の責務——[`validate_and_build`]（`CREATE
/// TABLE`。宣言全体を通した明示名の重複検査つき）と、`catalog::Storage::
/// alter_table_add_check_constraint`（`ALTER TABLE ADD CHECK`。Issue #1068。
/// 単一 CHECK を対象に、確定済みスキーマの下で検証する）の 2 呼び出し元で
/// 手順を共有する唯一の実装）。
///
/// `schema` は検証対象の CHECK 自身を含まない状態で渡すこと（TABLE-16 は他の
/// `CHECK` を参照する `CHECK` を許可しない。[`validate_and_build`] のドキュメント
/// 参照）。
///
/// `arith` は制約の計算の版で、結果の [`CheckConstraint`] にそのまま載る。新しい制約は
/// [`ExprArith::NEW_STORED_DEFINITION`]、保存済みの制約の書き直し（[`rename_column_in_check`]）は
/// 元の制約の版を渡す。
pub(crate) fn build_check_constraint(
    schema: &TableSchema,
    check: &ParsedCheck,
    name: String,
    arith: ExprArith,
) -> Result<CheckConstraint, SqlSurfaceError> {
    reject_forbidden_elements(&check.predicates)?;
    reject_vector_family_null_tests(schema, &check.predicates)?;

    let mut node_budget = crate::sql::udf_call::MAX_EXPR_NODES;
    let (metadata_filters, expr_filters, _rls_predicate_present, or_filters) =
        crate::sql::parser::bind_check_predicates(
            &check.predicates,
            schema,
            &mut node_budget,
            arith,
        )?;

    let columns = referenced_column_names(
        schema,
        &check.predicates,
        &metadata_filters,
        &expr_filters,
        &or_filters,
    )?;
    if columns.len() > crate::catalog::MAX_CHECK_REFERENCED_COLUMNS {
        return Err(SqlSurfaceError::payload_too_large(
            "CHECK constraint references too many columns",
        ));
    }

    let predicate_sql = render_predicates(&check.predicates);
    if predicate_sql.len() > crate::catalog::MAX_CHECK_PREDICATE_SQL_LEN {
        return Err(SqlSurfaceError::payload_too_large(
            "CHECK constraint predicate exceeds the size limit",
        ));
    }
    // 往復一致検証（設計 D2）: レンダリングしたテキストを再パースした結果が
    // 元の述語列とビット一致することを確認する。キーワードと衝突する識別子等、
    // 往復できない入力を永続化しない安全弁（通常は到達しない——`render_expr`/
    // `render_predicate` は `sql::allowlist::Parser` が受理する文法のみを
    // 生成するよう構築済み）。
    let reparsed = crate::sql::allowlist::parse_check_predicate_text(&predicate_sql)?;
    // `render_expr` はゾーン無し `TIMESTAMPTZ` リテラルを定義時セッション TZ で UTC へ確定した
    // 明示 offset 形で描くため、再パース結果の `session_local` は常に false になる。比較対象の
    // 元 AST も同じ UTC 定数へ正規化してから突き合わせる（正規化で往復不一致にしない）。
    let mut expected = check.predicates.clone();
    normalize_session_local_predicates(&mut expected);
    if reparsed != expected {
        return Err(SqlSurfaceError::unsupported(
            "CHECK constraint predicate does not round-trip through normalization",
        ));
    }

    Ok(CheckConstraint {
        name,
        columns,
        predicate_sql,
        arith,
    })
}

/// `ALTER TABLE ... ADD CHECK`（Issue #1068）が名前省略時の既定名を確定する
/// ためのヘルパー。`CREATE TABLE` の表制約と同じ既定名アルゴリズム
/// （[`default_check_name`]。列制約形は `ADD CHECK` に無いため常に表制約の
/// 既定名 `<table>_check`）を使い、衝突解決（[`resolve_unique_name`]）に渡す
/// `used` は呼び出し元が **UNIQUE 実名 ∪ 既存 CHECK 実名**の和集合を渡す契約
/// とする（`CREATE TABLE` の `validate_and_build` は CHECK 名同士の衝突しか
/// 見ないが、`ALTER TABLE ADD CHECK` は同じ名前空間を共有する既存 UNIQUE 名も
/// 避ける必要がある。設計 D2）。
pub(crate) fn default_alter_table_check_name(table: &str, used: &[String]) -> String {
    let candidate = default_check_name(table, None);
    resolve_unique_name(&candidate, used)
}

/// 列改名（`catalog::Storage::alter_table_rename_column`。TABLE-38 のポインタ、
/// Issue #1620）で、永続化済み `CHECK` 1 件の列参照を `old` から `new` へ追随させた
/// 制約を返す。制約名と計算の版は変えない（制約名は PostgreSQL と同じ）。
///
/// `new_schema` は**改名済み**の列定義を持ち `checks` が空の [`TableSchema`] を渡すこと
/// （再束縛を新しい列名で行うため）。手順は文字列置換を使わず、再パース → AST 上の
/// 識別子置換 → [`build_check_constraint`]（束縛・参照列再計算・正規化レンダリング・
/// 長さ上限・往復一致の既存の唯一の実装）の順で行い、最後に「旧参照列を写像した集合と
/// 新参照列の集合が一致する」ことを検証する。どの段で失敗しても `Err`
/// （呼び出し元は `0A000` に写像し txn を破棄する。fail-closed）。
pub(crate) fn rename_column_in_check(
    new_schema: &TableSchema,
    check: &CheckConstraint,
    old: &str,
    new: &str,
) -> Result<CheckConstraint, SqlSurfaceError> {
    let mut predicates = crate::sql::allowlist::parse_check_predicate_text(&check.predicate_sql)?;
    for predicate in &mut predicates {
        *predicate = rename_predicate_column(predicate, old, new)?;
    }
    let parsed = ParsedCheck {
        name: Some(check.name.clone()),
        column: None,
        predicates,
        restored_arith: None,
    };
    let rebuilt = build_check_constraint(new_schema, &parsed, check.name.clone(), check.arith)?;
    let mut expected: Vec<&str> = check
        .columns
        .iter()
        .map(|c| if c == old { new } else { c.as_str() })
        .collect();
    let mut actual: Vec<&str> = rebuilt.columns.iter().map(String::as_str).collect();
    expected.sort_unstable();
    actual.sort_unstable();
    if expected != actual {
        return Err(SqlSurfaceError::unsupported(
            "renamed CHECK constraint references a different column set",
        ));
    }
    Ok(rebuilt)
}

/// 宣言的述語 1 件の列名参照を `old` → `new` に置換した複製を返す（`match` は網羅。
/// 将来 variant を追加するとここがコンパイルエラーになり、置換漏れ＝旧名を残す
/// fail-open を防ぐ）。CHECK 本体に現れないサブクエリ系は拒否する。
fn rename_predicate_column(
    predicate: &WherePredicate,
    old: &str,
    new: &str,
) -> Result<WherePredicate, SqlSurfaceError> {
    map_predicate_columns(
        predicate,
        &|c| {
            if c == old {
                new.to_string()
            } else {
                c.to_string()
            }
        },
        &|| {
            SqlSurfaceError::unsupported("subquery predicates are not allowed in CHECK constraints")
        },
    )
}

/// 宣言的述語 1 件の列名参照を写像 `f` で置換した複製を返す（CHECK の列改名と、ビューの
/// 列別名の物理名への書き換え〔`sql::view_alias`。TABLE-41・Issue #1659〕が共有する唯一の
/// 走査器。第 2 の走査器を作らない）。`f` は 1 回の走査で全列に一括適用されるため、
/// 列名の入れ替え（a→b かつ b→a）でも連鎖置換が起きない。`match` は網羅（`_` を使わない）。
/// サブクエリ系の述語は列の写像が内側へ及ばないため `on_subquery` のエラーで拒否する。
pub(crate) fn map_predicate_columns(
    predicate: &WherePredicate,
    f: &dyn Fn(&str) -> String,
    on_subquery: &dyn Fn() -> SqlSurfaceError,
) -> Result<WherePredicate, SqlSurfaceError> {
    let col = |c: &String| f(c);
    Ok(match predicate {
        WherePredicate::Equality { column, value } => WherePredicate::Equality {
            column: col(column),
            value: value.clone(),
        },
        WherePredicate::Prefix {
            lhs,
            pattern,
            case_insensitive,
        } => WherePredicate::Prefix {
            lhs: match lhs.as_bare_column() {
                Some(column) => Expr::Ident(f(column)),
                None => map_expr_idents(lhs, f),
            },
            pattern: pattern.clone(),
            case_insensitive: *case_insensitive,
        },
        WherePredicate::PredicateCall { name } => {
            WherePredicate::PredicateCall { name: name.clone() }
        }
        WherePredicate::Expression(expr) => WherePredicate::Expression(map_expr_idents(expr, f)),
        WherePredicate::BoolEquality { column, value } => WherePredicate::BoolEquality {
            column: col(column),
            value: *value,
        },
        WherePredicate::BoolColumn { column } => WherePredicate::BoolColumn {
            column: col(column),
        },
        WherePredicate::Compare { column, op, value } => WherePredicate::Compare {
            column: col(column),
            op: *op,
            value: value.clone(),
        },
        WherePredicate::InList { column, values } => WherePredicate::InList {
            column: col(column),
            values: values.clone(),
        },
        WherePredicate::Between { column, low, high } => WherePredicate::Between {
            column: col(column),
            low: low.clone(),
            high: high.clone(),
        },
        WherePredicate::IsNull { column, negated } => WherePredicate::IsNull {
            column: col(column),
            negated: *negated,
        },
        WherePredicate::Not(inner) => {
            WherePredicate::Not(Box::new(map_predicate_columns(inner, f, on_subquery)?))
        }
        WherePredicate::Or(branches) => WherePredicate::Or(
            branches
                .iter()
                .map(|branch| {
                    branch
                        .iter()
                        .map(|p| map_predicate_columns(p, f, on_subquery))
                        .collect::<Result<Vec<_>, _>>()
                })
                .collect::<Result<Vec<_>, _>>()?,
        ),
        WherePredicate::IdCompare { op, value } => WherePredicate::IdCompare {
            op: *op,
            value: *value,
        },
        // 行値比較（#3255）: 各成分の式中の列参照を写像する（成分の列を取りこぼさない）。
        WherePredicate::RowCompare { lhs, op, rhs } => WherePredicate::RowCompare {
            lhs: lhs.iter().map(|e| map_expr_idents(e, f)).collect(),
            op: *op,
            rhs: rhs.iter().map(|e| map_expr_idents(e, f)).collect(),
        },
        WherePredicate::InSubquery { .. }
        | WherePredicate::Exists { .. }
        | WherePredicate::ScalarSubqueryCompare { .. }
        | WherePredicate::QuantifiedSubqueryCompare { .. }
        | WherePredicate::CorrelatedExists(_) => return Err(on_subquery()),
    })
}

/// 式中の `Expr::Ident(name)` を写像 `f` で置換した複製を返す（[`map_predicate_columns`]
/// と同じ共有走査器。`match` は網羅）。
pub(crate) fn map_expr_idents(expr: &Expr, f: &dyn Fn(&str) -> String) -> Expr {
    let rec = |e: &Expr| map_expr_idents(e, f);
    match expr {
        Expr::Ident(name) => Expr::Ident(f(name)),
        Expr::Number(_)
        | Expr::String(_)
        | Expr::Null
        | Expr::DateLiteral(_)
        | Expr::TimestampLiteral(_)
        | Expr::IntervalLiteral(_)
        | Expr::TimeLiteral(_)
        | Expr::TimestampTzLiteral { .. }
        | Expr::ValueFunction { .. } => expr.clone(),
        Expr::Call { name, args } => Expr::Call {
            name: name.clone(),
            args: args.iter().map(rec).collect(),
        },
        Expr::Binary { op, lhs, rhs } => Expr::Binary {
            op: *op,
            lhs: Box::new(rec(lhs)),
            rhs: Box::new(rec(rhs)),
        },
        Expr::Case {
            operand,
            whens,
            else_result,
        } => Expr::Case {
            operand: operand.as_deref().map(|o| Box::new(rec(o))),
            whens: whens.iter().map(|(c, r)| (rec(c), rec(r))).collect(),
            else_result: else_result.as_deref().map(|e| Box::new(rec(e))),
        },
        Expr::JsonAccess { op, lhs, rhs } => Expr::JsonAccess {
            op: *op,
            lhs: Box::new(rec(lhs)),
            rhs: Box::new(rec(rhs)),
        },
        Expr::VectorDistance { kind, lhs, rhs } => Expr::VectorDistance {
            kind: *kind,
            lhs: Box::new(rec(lhs)),
            rhs: Box::new(rec(rhs)),
        },
        Expr::ArrayConstructor(_) | Expr::Subscript { .. } | Expr::Quantified { .. } => {
            let mapped =
                expr.try_map_array_children(&mut |e| Ok::<Expr, std::convert::Infallible>(rec(e)));
            match mapped {
                Some(Ok(e)) => e,
                // 配列系 3 variant では常に `Some`。到達しない保険として複製を返すと
                // 旧名が残るため、その場合は束縛が失敗して拒否される側に倒れる。
                Some(Err(never)) => match never {},
                None => expr.clone(),
            }
        }
        Expr::Coalesce(args) => Expr::Coalesce(args.iter().map(rec).collect()),
        Expr::NullIf(a, b) => Expr::NullIf(Box::new(rec(a)), Box::new(rec(b))),
        Expr::IsDistinctFrom { negated, lhs, rhs } => Expr::IsDistinctFrom {
            negated: *negated,
            lhs: Box::new(rec(lhs)),
            rhs: Box::new(rec(rhs)),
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
            lhs: Box::new(rec(lhs)),
            pattern: Box::new(rec(pattern)),
            raw_pattern_len: *raw_pattern_len,
        },
        Expr::Collate { expr, collation } => Expr::Collate {
            expr: Box::new(rec(expr)),
            collation: *collation,
        },
        Expr::SqlJsonQuery(q) => {
            let mapped = q.try_map_children(&mut |e| Ok::<Expr, std::convert::Infallible>(rec(e)));
            match mapped {
                Ok(q) => Expr::SqlJsonQuery(Box::new(q)),
                Err(never) => match never {},
            }
        }
        Expr::Cast { expr, ty } => Expr::Cast {
            expr: Box::new(rec(expr)),
            ty: ty.clone(),
        },
    }
}

/// 書き込み文ごとに 1 回コンパイルする `CHECK` 制約群
/// （`constraint::enforce_row_constraints_in_txn` が同一 write トランザクション内で
/// 呼ぶ）。`schema.checks()` が空なら [`CompiledChecks::compile`] は `None` を
/// 返し（CHECK の無いテーブルはオーバーヘッドゼロ）、呼び出し元は `enforce` を
/// 呼ばずに書き込みを続けてよい。
pub(crate) struct CompiledChecks {
    checks: Vec<CompiledCheck>,
    /// 全 `CHECK` の宣言的フィルタが参照する列インデックスの和集合
    /// （`row_codec::scan_scalar_columns_masked` への `mask` として使う。
    /// Issue #350 の必要列限定デコードと同じ考え方で、CHECK が参照しない列は
    /// デコードしない）。
    column_mask: Vec<bool>,
}

struct CompiledCheck {
    name: String,
    /// 述語木（AND の連言＋入れ子の OR 群）。WHERE と同じ束縛結果を保持し、
    /// [`BoundConjunction::eval_three_valued`] で三値評価する（OR 群を捨てると
    /// 評価器が OR を解禁されたとき無検査で通る fail-open になるため保持する）。
    predicate: BoundConjunction,
}

impl CompiledChecks {
    /// `schema.checks()` をすべて再束縛・コンパイルする。永続化済みの `CHECK`
    /// の再束縛が失敗した場合（カタログの手書き改変・実装不整合による漂流）は
    /// `TenantWriteError::Catalog(CorruptSchema)`（`XX000`）で書き込みを拒否する
    /// （スキップしない。fail-closed。`.claude/rules/security.md`）。
    pub(crate) fn compile(
        schema: &TableSchema,
    ) -> Result<Option<CompiledChecks>, TenantWriteError> {
        let raw_checks = schema.checks();
        if raw_checks.is_empty() {
            return Ok(None);
        }
        let mut column_mask = vec![false; schema.columns.len()];
        let mut compiled = Vec::with_capacity(raw_checks.len());
        for check in raw_checks {
            let predicates =
                crate::sql::allowlist::parse_check_predicate_text(&check.predicate_sql)
                    .map_err(corrupt_check)?;
            reject_forbidden_elements(&predicates).map_err(corrupt_check)?;
            reject_vector_family_null_tests(schema, &predicates).map_err(corrupt_check)?;
            let mut node_budget = crate::sql::udf_call::MAX_EXPR_NODES;
            let (metadata_filters, expr_filters, _rls_predicate_present, or_filters) =
                crate::sql::parser::bind_check_predicates(
                    &predicates,
                    schema,
                    &mut node_budget,
                    check.arith,
                )
                .map_err(corrupt_check)?;

            // 依存列の記録（`CheckConstraint::columns`）が再計算結果を覆っていること
            // を検査する。欠けていれば `ALTER TABLE` の依存検査が素通りし得た
            // 破損・漂流であり、書き込みを fail-closed に拒否する。
            let recomputed = referenced_column_names(
                schema,
                &predicates,
                &metadata_filters,
                &expr_filters,
                &or_filters,
            )
            .map_err(corrupt_check)?;
            if let Some(missing) = recomputed.iter().find(|c| !check.columns.contains(c)) {
                return Err(corrupt_check(SqlSurfaceError::unsupported(format!(
                    "CHECK constraint {:?} does not record dependent column {missing:?}",
                    check.name
                ))));
            }

            // 列マスクは OR 群の内側を含めて算出する（マスク漏れは NULL 扱いで合格する
            // fail-open になるため。`BoundConjunction::mark_scalar_column_mask` 参照）。
            let predicate = BoundConjunction::new(metadata_filters, expr_filters, or_filters);
            predicate.mark_scalar_column_mask(&mut column_mask);

            compiled.push(CompiledCheck {
                name: check.name.clone(),
                predicate,
            });
        }
        Ok(Some(CompiledChecks {
            checks: compiled,
            column_mask,
        }))
    }

    /// `id`・`embedding`・`metadata`（`row_codec::encode_scalar_columns` が
    /// 書いた正規レイアウト）を持つ 1 行を全 `CHECK` に対して検査する。
    /// 述語木を Kleene の三値論理で評価する（`where_tree::BoundConjunction::
    /// eval_three_valued`。葉の評価器は WHERE と共有）。FALSE のときだけ違反
    /// （23514）とし、UNKNOWN（NULL を含む比較等）は合格とする（PG 互換。
    /// TABLE-16・SQL-26 ポインタ）。
    ///
    /// 呼び出し元（`constraint::enforce_row_constraints_in_txn`）は台帳照合
    /// （`ledger::record_in_txn`）・行の書き込みの**後**、テーブル世代 bump・commit
    /// の**前**に、書き込んだ行を読み戻して呼ぶ契約（違反時は `write_txn` を
    /// commit しないため、行・台帳とも痕跡を残さない）。
    pub(crate) fn enforce(
        &self,
        schema: &TableSchema,
        id: u64,
        embedding: &[f32],
        metadata: &[u8],
    ) -> Result<(), TenantWriteError> {
        // 参照列を 1 回だけ borrowed デコードする（Issue #350 と同じ必要列限定
        // デコード。`scan_scalar_columns_masked` は presence タグ・宣言長上限・
        // UTF-8 妥当性の構造検証をマスク外の列でも一切弱めない契約を維持する）。
        let scanned =
            crate::row_codec::scan_scalar_columns_masked(schema, metadata, Some(&self.column_mask))
                .map_err(|e| {
                    TenantWriteError::Catalog(crate::catalog::CatalogError::Invalid(e.to_string()))
                })?;
        let mut expr_scratch: Vec<StackValue> = Vec::new();
        for check in &self.checks {
            match check
                .predicate
                .eval_three_valued(&scanned, id, embedding, &mut expr_scratch)
            {
                // FALSE のときだけ違反（最初に違反した制約名で打ち切る）。
                Ok(Truth::False) => {
                    return Err(TenantWriteError::CheckViolation {
                        constraint: check.name.clone(),
                    });
                }
                // UNKNOWN は PG 互換で合格（TABLE-16・SQL-26 ポインタ）。
                Ok(Truth::True | Truth::Unknown) => {}
                // 0 除算・`BIGINT` 精度超過等の式評価エラーは 23514 へ丸めず元の
                // `wire_code` のまま透過する。
                // 評価器の不変条件違反は `Internal`（XX000）で fail-closed。
                Err(e) => return Err(TenantWriteError::CheckEvaluationFailed(e)),
            }
        }
        Ok(())
    }
}

/// 永続化済み `CHECK` の再束縛失敗（カタログ改変・実装不整合による漂流）を
/// `TenantWriteError`（`XX000`）へ写像する（fail-closed。詳細はクライアントへ
/// 渡さない）。
fn corrupt_check(e: SqlSurfaceError) -> TenantWriteError {
    TenantWriteError::Catalog(crate::catalog::CatalogError::CorruptSchema(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::{ColumnDef, ColumnType};
    use crate::row_codec::Value;

    /// 行値の比較（`!=`・`IN` の脱糖を含む）は、描画 → 再解析で同じ述語木へ戻る。
    #[test]
    fn row_compare_render_roundtrips() {
        for sql in [
            "(a, b) < (3, 5)",
            "(a, b) != (3, 5)",
            "(a + 1, s) >= (-2, 'it''s')",
            "(a, b) IN ((1, 1), (2, 2))",
            "(a, b) NOT IN ((1, 1))",
            "x = 1 OR (a, b) <= (3, 5)",
        ] {
            let parsed = crate::sql::allowlist::parse_check_predicate_text(sql)
                .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
            let rendered = render_predicates(&parsed);
            let reparsed = crate::sql::allowlist::parse_check_predicate_text(&rendered)
                .unwrap_or_else(|e| panic!("{rendered}: {e:?}"));
            assert_eq!(parsed, reparsed, "{sql} -> {rendered}");
        }
    }

    /// 行値の比較の成分だけで参照される列も依存列に含める。
    #[test]
    fn row_compare_components_are_dependent_columns() {
        let schema = TableSchema::new(
            "t",
            vec![
                ColumnDef::new("a", ColumnType::Integer, true),
                ColumnDef::new("b", ColumnType::Integer, true),
                ColumnDef::new("c", ColumnType::Integer, true),
            ],
        );
        let parsed = crate::sql::allowlist::parse_check_predicate_text("(a, b + 1) < (3, 5)")
            .expect("parse");
        let cols = referenced_column_names(&schema, &parsed, &[], &[], &[]).expect("dependencies");
        assert!(cols.iter().any(|c| c == "a") && cols.iter().any(|c| c == "b"));
        assert!(!cols.iter().any(|c| c == "c"));
    }

    /// 束縛済みの情報源に入らない識別子は、綴りどおりの列だけを依存列に数え、大小だけ違う列が複数あって
    /// 決まらなければ拒否する。真偽の定数は列を指さない。
    #[test]
    fn unbound_identifiers_do_not_pick_a_case_variant_by_order() {
        let schema = |names: &[&str]| {
            let col = |n: &&str| ColumnDef::new(*n, ColumnType::Integer, true);
            TableSchema::new("t", names.iter().map(col).collect())
        };
        let deps = |names: &[&str], text: &str| {
            let parsed = crate::sql::allowlist::parse_check_predicate_text(text).expect("parse");
            referenced_column_names(&schema(names), &parsed, &[], &[], &[])
                .map_err(|e| e.wire_code().to_string())
        };
        let cols = |names: &[&str]| Ok(names.iter().map(|n| n.to_string()).collect::<Vec<_>>());
        assert_eq!(
            deps(&["Val", "val", "n"], "val + n > 0"),
            cols(&["val", "n"])
        );
        assert_eq!(deps(&["Val", "n"], "val + n > 0"), cols(&["Val", "n"]));
        assert_eq!(
            deps(&["Val", "VAL", "n"], "val + n > 0"),
            Err("42703".into())
        );
        let words = ["True", "TRUE", "b"];
        assert_eq!(deps(&words, "(b, true) = (b, true)"), cols(&["b"]));
    }

    /// `CREATE TABLE` 文字列から `ValidatedCreateTable`（`checks` を含む）を得る
    /// テスト用ヘルパー。構文段（`sql::allowlist`）の受理を前提にする。
    fn parse_create_table(sql: &str) -> crate::sql::allowlist::ValidatedCreateTable {
        let tokens = crate::sql::lexer::tokenize(sql).expect("tokenize");
        crate::sql::allowlist::validate_create_table_tokens(&tokens)
            .unwrap_or_else(|e| panic!("expected ok, got {e:?}"))
    }

    fn schema_of(validated: &crate::sql::allowlist::ValidatedCreateTable) -> TableSchema {
        TableSchema::new(validated.table_name.clone(), validated.columns.clone())
    }

    /// 列改名（Issue #1620）の CHECK 追随を、`old` を `new` へ改名したスキーマで検証する
    /// ヘルパー。`create_sql` の最初の CHECK を改名し、改名後の制約を返す。
    fn rename_in_first_check(
        create_sql: &str,
        old: &str,
        new: &str,
    ) -> Result<CheckConstraint, SqlSurfaceError> {
        let v = parse_create_table(create_sql);
        let schema = schema_of(&v);
        let check = validate_and_build(&schema, &v.checks, ExprArith::Float)
            .expect("must validate")
            .remove(0);
        let mut columns = v.columns.clone();
        for c in &mut columns {
            if c.name == old {
                c.name = new.to_string();
            }
        }
        let renamed = TableSchema::new(v.table_name.clone(), columns);
        rename_column_in_check(&renamed, &check, old, new)
    }

    #[test]
    fn rename_column_in_check_rewrites_identifiers_only() {
        let c = rename_in_first_check(
            "CREATE TABLE t (qty INTEGER, qty2 INTEGER, label TEXT, \
             CONSTRAINT keep CHECK ((qty + 1) * 2 > qty2 AND label = 'qty'))",
            "qty",
            "amount",
        )
        .expect("rename");
        assert_eq!(c.name, "keep");
        // 部分一致（qty2）・文字列リテラル（'qty'）は置換しない。
        assert_eq!(
            c.predicate_sql,
            "((amount + 1) * 2) > qty2 AND label = 'qty'"
        );
        let mut cols = c.columns.clone();
        cols.sort();
        assert_eq!(
            cols,
            vec![
                "amount".to_string(),
                "label".to_string(),
                "qty2".to_string()
            ]
        );
    }

    #[test]
    fn rename_column_in_check_rewrites_nested_expressions() {
        let c = rename_in_first_check(
            "CREATE TABLE t (qty INTEGER, other INTEGER, \
             CHECK (COALESCE(qty, 0) + abs(qty) > CASE WHEN qty > other THEN 1 ELSE 2 END))",
            "qty",
            "amount",
        )
        .expect("rename");
        assert!(!c.predicate_sql.contains("qty"), "{}", c.predicate_sql);
        assert!(c.predicate_sql.contains("COALESCE(amount, 0)"));
    }

    #[test]
    fn rename_column_in_check_fails_closed_when_result_exceeds_limit() {
        let long = "q_".repeat(30);
        let preds = vec!["qty > 0"; 200].join(" AND ");
        let r = rename_in_first_check(
            &format!("CREATE TABLE t (qty INTEGER, CHECK ({preds}))"),
            "qty",
            &long,
        );
        assert!(r.is_err());
    }

    #[test]
    fn validate_and_build_generates_default_name_for_column_level_check() {
        let v = parse_create_table("CREATE TABLE docs (kind TEXT CHECK (kind = 'a'))");
        let schema = schema_of(&v);
        let checks =
            validate_and_build(&schema, &v.checks, ExprArith::Float).expect("must validate");
        assert_eq!(checks.len(), 1);
        assert_eq!(checks[0].name, "docs_kind_check");
        assert_eq!(checks[0].columns, vec!["kind".to_string()]);
        assert_eq!(checks[0].predicate_sql, "kind = 'a'");
    }

    /// Issue #1576。ゾーン無し `TIMESTAMPTZ` リテラルを含む CHECK が、UTC の明示 offset へ
    /// 正規化した往復でも `42601` にならず、UTC 定数として永続化されることを固定する。
    #[test]
    fn check_constraint_with_zoneless_timestamptz_literal_round_trips() {
        let v = parse_create_table(
            "CREATE TABLE c (at TIMESTAMPTZ, CHECK (at > TIMESTAMPTZ '2026-01-01 00:00:00'))",
        );
        let schema = schema_of(&v);
        let checks =
            validate_and_build(&schema, &v.checks, ExprArith::Float).expect("must validate");
        assert_eq!(checks.len(), 1);
        assert!(checks[0]
            .predicate_sql
            .contains("TIMESTAMPTZ '2026-01-01 00:00:00+00'"));
    }

    /// 対象ビヘイビア: SQL-26（Issue #920）。`DATE`／`TIMESTAMP` 型付きリテラルを
    /// 含む CHECK 述語が `render_expr` → 永続化 → 再パースの往復
    /// （`parse(render(x)) == x`）で同じ判定を保つことを固定する（§2-8）。
    /// `CREATE TABLE` の SQL DDL は `DATE`／`TIMESTAMP` 列型を受理しない
    /// （TABLE-13・TASK-197 の列宣言は Rust API 経由に限る。別 Issue の対象）
    /// ため、ここでは列参照を持たない定数のみの述語で往復を検証する。
    #[test]
    fn check_constraint_with_datetime_literals_round_trips() {
        let v = parse_create_table(
            "CREATE TABLE docs (kind TEXT CHECK (DATE '2020-01-01' <= DATE '2024-01-01'))",
        );
        let schema = schema_of(&v);
        let checks =
            validate_and_build(&schema, &v.checks, ExprArith::Float).expect("must validate");
        assert_eq!(
            checks[0].predicate_sql,
            "DATE '2020-01-01' <= DATE '2024-01-01'"
        );

        let v2 = parse_create_table(&format!(
            "CREATE TABLE docs (kind TEXT CHECK ({}))",
            checks[0].predicate_sql
        ));
        let schema2 = schema_of(&v2);
        let checks2 =
            validate_and_build(&schema2, &v2.checks, ExprArith::Float).expect("must re-validate");
        assert_eq!(checks[0].predicate_sql, checks2[0].predicate_sql);

        let v3 = parse_create_table(
            "CREATE TABLE docs (kind TEXT CHECK (TIMESTAMP '2020-01-01 12:00:00.5' > TIMESTAMP '2019-01-01 00:00:00'))",
        );
        let schema3 = schema_of(&v3);
        let checks3 =
            validate_and_build(&schema3, &v3.checks, ExprArith::Float).expect("must validate");
        assert_eq!(
            checks3[0].predicate_sql,
            "TIMESTAMP '2020-01-01 12:00:00.5' > TIMESTAMP '2019-01-01 00:00:00'"
        );
    }

    #[test]
    fn validate_and_build_generates_default_name_for_table_level_check() {
        let v = parse_create_table("CREATE TABLE docs (kind TEXT, CHECK (kind = 'a'))");
        let schema = schema_of(&v);
        let checks =
            validate_and_build(&schema, &v.checks, ExprArith::Float).expect("must validate");
        assert_eq!(checks[0].name, "docs_check");
    }

    #[test]
    fn validate_and_build_uses_explicit_constraint_name() {
        let v = parse_create_table(
            "CREATE TABLE docs (kind TEXT CONSTRAINT kind_ck CHECK (kind = 'a'))",
        );
        let schema = schema_of(&v);
        let checks =
            validate_and_build(&schema, &v.checks, ExprArith::Float).expect("must validate");
        assert_eq!(checks[0].name, "kind_ck");
    }

    /// SQL-24・TABLE-16（Issue #3244）: 列を左辺にとる `IN`／`NOT IN`／`BETWEEN`／`IS [NOT] NULL`
    /// を受理し、描画テキストが再パースで同じ AST へ戻る（`build_check_constraint` の往復検証）。
    /// 数値の `IN`／`BETWEEN` は WHERE と同じ展開で永続化される。
    #[test]
    fn validate_and_build_accepts_in_between_is_null_forms() {
        for (ddl, expected_sql, expected_cols) in [
            (
                "kind TEXT CHECK (kind IN ('a', 'b'))",
                "kind IN ('a', 'b')",
                vec!["kind"],
            ),
            (
                "kind TEXT CHECK (kind NOT IN ('a', 'b'))",
                "NOT kind IN ('a', 'b')",
                vec!["kind"],
            ),
            (
                "kind TEXT CHECK (kind IS NULL)",
                "kind IS NULL",
                vec!["kind"],
            ),
            (
                "kind TEXT CHECK (kind IS NOT NULL)",
                "kind IS NOT NULL",
                vec!["kind"],
            ),
            (
                "n INTEGER CHECK (n BETWEEN 1 AND 3)",
                "n >= 1 AND n <= 3",
                vec!["n"],
            ),
            ("n INTEGER CHECK (n IN (1))", "n = 1", vec!["n"]),
            (
                "n INTEGER CHECK (n IN (1, -2))",
                "(n = 1 OR n = -2)",
                vec!["n"],
            ),
            (
                "n INTEGER CHECK (n NOT BETWEEN 1 AND 3)",
                "(n < 1 OR n > 3)",
                vec!["n"],
            ),
            (
                "n INTEGER CHECK (n NOT IN (1, 2))",
                "(n < 1 OR n > 1) AND (n < 2 OR n > 2)",
                vec!["n"],
            ),
            (
                "n INTEGER CHECK (NOT n IN (1, 2))",
                "(n < 1 OR n > 1) AND (n < 2 OR n > 2)",
                vec!["n"],
            ),
        ] {
            let v = parse_create_table(&format!("CREATE TABLE docs ({ddl})"));
            let schema = schema_of(&v);
            let checks = validate_and_build(&schema, &v.checks, ExprArith::Float)
                .unwrap_or_else(|e| panic!("{ddl:?} must be accepted: {e:?}"));
            assert_eq!(checks[0].predicate_sql, expected_sql, "{ddl}");
            let cols: Vec<&str> = checks[0].columns.iter().map(String::as_str).collect();
            assert_eq!(cols, expected_cols, "{ddl}");
        }
    }

    /// 未対応の形は fail-closed のまま（TEXT の `BETWEEN`・数値列に文字列要素を渡す `IN` は束縛段、
    /// 式を左辺とする `IS NULL` は構文段、vector 系列の `IS NULL` は各列型の Issue が固定した拒否）。
    /// intentional: docs/design/sql-check-constraint.md
    /// 根拠の節: 対象外（申し送り）の #3244 の項目（全ケースの根拠を列挙）
    #[test]
    fn validate_and_build_rejects_unsupported_in_between_null_forms() {
        for (sql, code) in [
            (
                "CREATE TABLE docs (n INTEGER CHECK (n + 1 IS NULL))",
                "42601",
            ),
            (
                "CREATE TABLE docs (n INTEGER CHECK (n IN ('1', '2')))",
                "22000",
            ),
            (
                "CREATE TABLE docs (kind TEXT CHECK (kind BETWEEN 'a' AND 'z'))",
                "22000",
            ),
            (
                "CREATE TABLE docs (v HALFVEC(2) CHECK (v IS NOT NULL))",
                "42601",
            ),
            (
                "CREATE TABLE docs (v HALFVEC(2) CHECK (NOT v IS NULL))",
                "42601",
            ),
        ] {
            let tokens = crate::sql::lexer::tokenize(sql).expect("tokenize");
            let rejected = match crate::sql::allowlist::validate_create_table_tokens(&tokens) {
                Err(e) => Some(e),
                Ok(v) => validate_and_build(&schema_of(&v), &v.checks, ExprArith::Float).err(),
            };
            let err = rejected.unwrap_or_else(|| panic!("{sql:?} must be rejected"));
            assert_eq!(err.wire_code(), code, "{sql}");
        }
    }

    /// 三値論理（PG と同じ）: `IS NOT NULL` だけが NULL を違反にし、`IN`／`NOT IN`／`BETWEEN`／
    /// `NOT BETWEEN` は NULL で UNKNOWN＝合格。`IS NULL` は非 NULL を違反にする。
    #[test]
    fn in_between_is_null_follow_three_valued_logic() {
        let cases: [(&str, [(Value, &str); 4]); 6] = [
            (
                "n IN (1, 2)",
                [
                    (Value::Integer(1), "ok"),
                    (Value::Integer(3), "viol:docs_check"),
                    (Value::Null, "ok"),
                    (Value::Integer(2), "ok"),
                ],
            ),
            (
                "n NOT IN (1, 2)",
                [
                    (Value::Integer(1), "viol:docs_check"),
                    (Value::Integer(3), "ok"),
                    (Value::Null, "ok"),
                    (Value::Integer(2), "viol:docs_check"),
                ],
            ),
            (
                "n BETWEEN 1 AND 3",
                [
                    (Value::Integer(1), "ok"),
                    (Value::Integer(4), "viol:docs_check"),
                    (Value::Null, "ok"),
                    (Value::Integer(3), "ok"),
                ],
            ),
            (
                "n NOT BETWEEN 1 AND 3",
                [
                    (Value::Integer(0), "ok"),
                    (Value::Integer(2), "viol:docs_check"),
                    (Value::Null, "ok"),
                    (Value::Integer(3), "viol:docs_check"),
                ],
            ),
            (
                "n IS NOT NULL",
                [
                    (Value::Integer(1), "ok"),
                    (Value::Integer(0), "ok"),
                    (Value::Null, "viol:docs_check"),
                    (Value::Integer(5), "ok"),
                ],
            ),
            (
                "n IS NULL",
                [
                    (Value::Integer(1), "viol:docs_check"),
                    (Value::Integer(0), "viol:docs_check"),
                    (Value::Null, "ok"),
                    (Value::Integer(5), "viol:docs_check"),
                ],
            ),
        ];
        for (pred, rows) in cases {
            let (schema, compiled) = compile_docs(&format!("n INTEGER, CHECK ({pred})"));
            for (value, expected) in rows {
                assert_row_new_only(&schema, &compiled, std::slice::from_ref(&value), expected);
            }
        }
    }

    /// 文字列の `IN`／`NOT IN`／`IS NULL` も NULL の扱いが同じ（TEXT 列）。
    #[test]
    fn text_in_not_in_is_null_follow_three_valued_logic() {
        let (schema, compiled) = compile_docs("k TEXT, CHECK (k IN ('a', 'b'))");
        assert_row_new_only(&schema, &compiled, &[t("a")], "ok");
        assert_row_new_only(&schema, &compiled, &[t("c")], "viol:docs_check");
        assert_row_new_only(&schema, &compiled, &[Value::Null], "ok");
        let (schema, compiled) = compile_docs("k TEXT, CHECK (k NOT IN ('a', 'b'))");
        assert_row_new_only(&schema, &compiled, &[t("a")], "viol:docs_check");
        assert_row_new_only(&schema, &compiled, &[t("c")], "ok");
        assert_row_new_only(&schema, &compiled, &[Value::Null], "ok");
        let (schema, compiled) = compile_docs("k TEXT, CHECK (k IS NOT NULL)");
        assert_row_new_only(&schema, &compiled, &[t("a")], "ok");
        assert_row_new_only(&schema, &compiled, &[Value::Null], "viol:docs_check");
    }

    /// OR 展開の内側にだけ現れる列も依存列・列マスクへ入る（漏れると `DROP COLUMN` の依存検査を
    /// すり抜け、マスク外の列が NULL 扱いで合格する fail-open になる）。
    #[test]
    fn or_expansion_columns_are_recorded_as_dependencies_and_mask() {
        let v = parse_create_table(
            "CREATE TABLE docs (a INTEGER, b INTEGER, CHECK (a IN (1, 2)), CHECK (b NOT BETWEEN 1 AND 3))",
        );
        let schema = schema_of(&v);
        let checks =
            validate_and_build(&schema, &v.checks, ExprArith::Float).expect("must validate");
        assert_eq!(checks[0].columns, vec!["a".to_string()]);
        assert_eq!(checks[1].columns, vec!["b".to_string()]);
        let recomputed = recompute_referenced_columns(&schema, &checks[0]).expect("recompute");
        assert_eq!(recomputed, vec!["a".to_string()]);
        let (_, compiled) =
            compile_docs("a INTEGER, b INTEGER, CHECK (a IN (1, 2)), CHECK (b IS NULL)");
        assert_eq!(compiled.column_mask, vec![true, true]);
    }

    #[test]
    fn validate_and_build_resolves_generated_name_collision_with_suffix() {
        // 2 つの列制約がいずれも自動生成名 `docs_check`（表制約の既定名）と
        // 衝突しないケース: 列制約の既定名は列名を含むため衝突しないが、
        // 複数の表制約（列指定なし）は同じ既定名候補になり、接尾辞で解決される。
        let v = parse_create_table(
            "CREATE TABLE docs (kind TEXT, status TEXT, CHECK (kind = 'a'), CHECK (status = 'b'))",
        );
        let schema = schema_of(&v);
        let checks =
            validate_and_build(&schema, &v.checks, ExprArith::Float).expect("must validate");
        assert_eq!(checks.len(), 2);
        assert_eq!(checks[0].name, "docs_check");
        assert_eq!(checks[1].name, "docs_check_2");
    }

    #[test]
    fn validate_and_build_rejects_duplicate_explicit_names() {
        let v = parse_create_table(
            "CREATE TABLE docs (kind TEXT CONSTRAINT ck CHECK (kind = 'a'), status TEXT CONSTRAINT ck CHECK (status = 'b'))",
        );
        let schema = schema_of(&v);
        let err =
            validate_and_build(&schema, &v.checks, ExprArith::Float).expect_err("must reject");
        assert_eq!(err.wire_code(), "42601");
    }

    /// 自動命名の制約と、その自動生成名と同名の
    /// 明示 `CONSTRAINT` の宣言順を入れ替えても、結果（明示名はそのまま・
    /// 自動生成名は明示名を避けて接尾辞付き）が一致する。
    #[test]
    fn validate_and_build_naming_is_independent_of_declaration_order() {
        let auto_first = parse_create_table(
            "CREATE TABLE docs (kind TEXT, CHECK (kind = 'a'), CONSTRAINT docs_check CHECK (kind LIKE 'a%'))",
        );
        let explicit_first = parse_create_table(
            "CREATE TABLE docs (kind TEXT, CONSTRAINT docs_check CHECK (kind LIKE 'a%'), CHECK (kind = 'a'))",
        );
        let a = validate_and_build(
            &schema_of(&auto_first),
            &auto_first.checks,
            ExprArith::Float,
        )
        .expect("auto-first must validate");
        let b = validate_and_build(
            &schema_of(&explicit_first),
            &explicit_first.checks,
            ExprArith::Float,
        )
        .expect("explicit-first must validate");
        let names = |checks: &[CheckConstraint]| {
            let mut pairs: Vec<(String, String)> = checks
                .iter()
                .map(|c| (c.predicate_sql.clone(), c.name.clone()))
                .collect();
            pairs.sort();
            pairs
        };
        assert_eq!(names(&a), names(&b));
        assert_eq!(
            names(&a),
            vec![
                ("kind = 'a'".to_string(), "docs_check_2".to_string()),
                ("kind LIKE 'a%'".to_string(), "docs_check".to_string()),
            ]
        );
        // 永続化まで通す（`catalog::validate_schema` の名前一意性検査も通過する）。
        let schema = schema_of(&auto_first).with_checks(a);
        assert!(CompiledChecks::compile(&schema).expect("compile").is_some());
    }

    /// 明示名同士の重複は、自動命名の制約がどこに挟まっていても常に同じ
    /// `42601` になる（宣言順に依存しない）。
    #[test]
    fn validate_and_build_rejects_duplicate_explicit_names_regardless_of_position() {
        for sql in [
            "CREATE TABLE docs (kind TEXT, CONSTRAINT ck CHECK (kind = 'a'), CHECK (kind = 'b'), CONSTRAINT ck CHECK (kind = 'c'))",
            "CREATE TABLE docs (kind TEXT, CHECK (kind = 'b'), CONSTRAINT ck CHECK (kind = 'a'), CONSTRAINT ck CHECK (kind = 'c'))",
            "CREATE TABLE docs (kind TEXT, CONSTRAINT docs_check CHECK (kind = 'a'), CHECK (kind = 'b'), CONSTRAINT docs_check CHECK (kind = 'c'))",
            "CREATE TABLE docs (kind TEXT, CHECK (kind = 'b'), CONSTRAINT docs_check CHECK (kind = 'a'), CONSTRAINT docs_check CHECK (kind = 'c'))",
        ] {
            let v = parse_create_table(sql);
            let err = validate_and_build(&schema_of(&v), &v.checks, ExprArith::Float).expect_err(sql);
            assert_eq!(err.wire_code(), "42601", "{sql}");
            assert!(err.to_string().contains("duplicate CHECK constraint name"), "{sql}");
        }
    }

    #[test]
    fn validate_and_build_rejects_visible_predicate() {
        let v = parse_create_table("CREATE TABLE docs (body TEXT, CHECK (visible()))");
        let schema = schema_of(&v);
        let err =
            validate_and_build(&schema, &v.checks, ExprArith::Float).expect_err("must reject");
        assert_eq!(err.wire_code(), "42601");
    }

    #[test]
    fn validate_and_build_rejects_unknown_column() {
        let v = parse_create_table("CREATE TABLE docs (body TEXT, CHECK (missing = 'a'))");
        let schema = schema_of(&v);
        let err =
            validate_and_build(&schema, &v.checks, ExprArith::Float).expect_err("must reject");
        // 未知列は既存の WHERE 束縛エラー（`22000`）のまま。
        assert_eq!(err.wire_code(), "42703");
    }

    #[test]
    fn validate_and_build_accepts_vector_builtin_expression() {
        let v = parse_create_table(
            "CREATE TABLE docs (embedding VECTOR(3), CHECK (vec_norm(embedding) < 100))",
        );
        let schema = schema_of(&v);
        let checks =
            validate_and_build(&schema, &v.checks, ExprArith::Float).expect("must validate");
        // 式述語が参照する `VECTOR` 列も依存列として記録する。
        assert_eq!(checks[0].columns, vec!["embedding".to_string()]);
        assert_eq!(checks[0].predicate_sql, "vec_norm(embedding) < 100");
    }

    /// 式の内側（組み込み関数の引数・算術式）に現れる列参照も依存列として
    /// 収集し、宣言的フィルタの列と重複なく併合する。`id` は疑似列のため含めない。
    #[test]
    fn validate_and_build_collects_columns_referenced_inside_expressions() {
        let v = parse_create_table(
            "CREATE TABLE docs (embedding VECTOR(3), kind TEXT, \
             CHECK (kind = 'a' AND (vec_sum(embedding) + id) * 2 < 100 AND vec_norm(embedding) > 0))",
        );
        let schema = schema_of(&v);
        let checks =
            validate_and_build(&schema, &v.checks, ExprArith::Float).expect("must validate");
        assert_eq!(
            checks[0].columns,
            vec!["kind".to_string(), "embedding".to_string()]
        );
        // 再計算（`ALTER TABLE` の依存検査が併用する）も同じ結果になる。
        assert_eq!(
            recompute_referenced_columns(&schema, &checks[0]).expect("recompute"),
            checks[0].columns
        );
    }

    /// 記録された依存列が再計算結果を覆っていない（破損・漂流した）`CHECK` は、
    /// 書き込み時のコンパイルで fail-closed に拒否する。
    #[test]
    fn compiled_checks_reject_check_missing_recorded_dependency() {
        let schema = TableSchema::new(
            "docs",
            vec![
                ColumnDef::new("embedding", ColumnType::Vector(3), false),
                ColumnDef::new("kind", ColumnType::Text, true),
            ],
        );
        for (columns, predicate) in [
            (vec![], "vec_norm(embedding) < 100"),
            (vec![], "kind = 'a'"),
            (
                vec!["kind".to_string()],
                "kind = 'a' AND vec_norm(embedding) < 100",
            ),
        ] {
            let schema = schema.clone().with_checks(vec![CheckConstraint {
                name: "c".to_string(),
                columns,
                predicate_sql: predicate.to_string(),
                arith: ExprArith::Float,
            }]);
            assert!(
                matches!(
                    CompiledChecks::compile(&schema),
                    Err(TenantWriteError::Catalog(
                        crate::catalog::CatalogError::CorruptSchema(_)
                    ))
                ),
                "{predicate}"
            );
        }
    }

    #[test]
    fn compiled_checks_compile_returns_none_when_no_checks_declared() {
        let schema = TableSchema::new("docs", vec![ColumnDef::new("body", ColumnType::Text, true)]);
        assert!(CompiledChecks::compile(&schema)
            .expect("compile must succeed")
            .is_none());
    }

    #[test]
    fn compiled_checks_enforce_passes_and_violates_correctly() {
        let v = parse_create_table("CREATE TABLE docs (kind TEXT CHECK (kind = 'a'))");
        let checks =
            validate_and_build(&schema_of(&v), &v.checks, ExprArith::Float).expect("must validate");
        let schema = schema_of(&v).with_checks(checks);
        let compiled = CompiledChecks::compile(&schema)
            .expect("compile must succeed")
            .expect("checks must be present");

        let metadata_ok =
            crate::row_codec::encode_scalar_columns(&schema, &[Value::Text("a".to_string())])
                .expect("encode");
        assert!(compiled.enforce(&schema, 1, &[], &metadata_ok).is_ok());

        let metadata_violation =
            crate::row_codec::encode_scalar_columns(&schema, &[Value::Text("b".to_string())])
                .expect("encode");
        let err = compiled
            .enforce(&schema, 1, &[], &metadata_violation)
            .expect_err("must violate");
        assert!(matches!(
            err,
            TenantWriteError::CheckViolation { constraint } if constraint == "docs_kind_check"
        ));
    }

    #[test]
    fn compiled_checks_enforce_treats_null_column_as_unknown_not_violation() {
        // 三値論理: 参照列が NULL のときは違反にしない（設計 D1）。
        let v = parse_create_table("CREATE TABLE docs (kind TEXT CHECK (kind = 'a'))");
        let checks =
            validate_and_build(&schema_of(&v), &v.checks, ExprArith::Float).expect("must validate");
        let schema = schema_of(&v).with_checks(checks);
        let compiled = CompiledChecks::compile(&schema)
            .expect("compile must succeed")
            .expect("checks must be present");

        let metadata_null =
            crate::row_codec::encode_scalar_columns(&schema, &[Value::Null]).expect("encode");
        assert!(compiled.enforce(&schema, 1, &[], &metadata_null).is_ok());
    }

    #[test]
    fn compiled_checks_enforce_vector_builtin_check() {
        let v = parse_create_table(
            "CREATE TABLE docs (embedding VECTOR(3), CHECK (vec_norm(embedding) < 10))",
        );
        let checks =
            validate_and_build(&schema_of(&v), &v.checks, ExprArith::Float).expect("must validate");
        let schema = schema_of(&v).with_checks(checks);
        let compiled = CompiledChecks::compile(&schema)
            .expect("compile must succeed")
            .expect("checks must be present");

        let metadata =
            crate::row_codec::encode_scalar_columns(&schema, &[Value::Vector(vec![0.0, 0.0, 0.0])])
                .expect("encode");
        assert!(compiled
            .enforce(&schema, 1, &[1.0, 0.0, 0.0], &metadata)
            .is_ok());
        let err = compiled
            .enforce(&schema, 1, &[100.0, 0.0, 0.0], &metadata)
            .expect_err("norm 100 must violate");
        assert!(matches!(err, TenantWriteError::CheckViolation { .. }));
    }

    /// 回帰ガード（設計 D-3）: 式述語が参照する `INTEGER` 列を `column_mask` へ
    /// OR し忘れると、`scan_scalar_columns_masked` はマスク外＝NULL として扱い
    /// `enforce` の NULL スキップ（UNKNOWN＝合格）で違反が黙って通過する
    /// fail-open になる。違反値で確実に `CheckViolation` になることを固定する。
    #[test]
    fn compiled_checks_enforce_integer_column_compare() {
        let v = parse_create_table("CREATE TABLE docs (qty INTEGER CHECK (qty > 0))");
        let checks =
            validate_and_build(&schema_of(&v), &v.checks, ExprArith::Float).expect("must validate");
        assert_eq!(checks[0].columns, vec!["qty".to_string()]);
        let schema = schema_of(&v).with_checks(checks);
        let compiled = CompiledChecks::compile(&schema)
            .expect("compile must succeed")
            .expect("checks must be present");

        let violating = crate::row_codec::encode_scalar_columns(&schema, &[Value::Integer(-1)])
            .expect("encode");
        let err = compiled
            .enforce(&schema, 1, &[], &violating)
            .expect_err("qty=-1 must violate");
        assert!(matches!(
            err,
            TenantWriteError::CheckViolation { constraint } if constraint == "docs_qty_check"
        ));

        let ok =
            crate::row_codec::encode_scalar_columns(&schema, &[Value::Integer(1)]).expect("encode");
        assert!(compiled.enforce(&schema, 1, &[], &ok).is_ok());
    }

    /// 複数の数値列（INTEGER・BIGINT）を跨ぐ算術・比較式の往復一致
    /// （`parse(render(x)) == x`）と依存列記録（両列とも含む）を固定する。
    #[test]
    fn validate_and_build_round_trips_multi_column_numeric_arithmetic_predicate() {
        let v = parse_create_table(
            "CREATE TABLE docs (qty INTEGER, lim BIGINT, CHECK ((qty * 2) >= (lim + 1)))",
        );
        let schema = schema_of(&v);
        let checks =
            validate_and_build(&schema, &v.checks, ExprArith::Float).expect("must validate");
        assert_eq!(checks[0].predicate_sql, "(qty * 2) >= (lim + 1)");
        assert_eq!(
            checks[0].columns,
            vec!["qty".to_string(), "lim".to_string()]
        );

        let v2 = parse_create_table(&format!(
            "CREATE TABLE docs (qty INTEGER, lim BIGINT, CHECK ({}))",
            checks[0].predicate_sql
        ));
        let checks2 = validate_and_build(&schema_of(&v2), &v2.checks, ExprArith::Float)
            .expect("must re-validate");
        assert_eq!(checks[0].predicate_sql, checks2[0].predicate_sql);
    }

    /// `BIGINT` 列の値が `2^53` を超える場合、`f64` へ黙って丸めず
    /// `CheckEvaluationFailed` で fail-closed に拒否する（設計 D-2・D-4）。
    /// `wire_code` は `XX000` 固定ではなく通常の式評価
    /// （`sql::udf_call::numeric_scalar_from_ref`）と同じ `22003`
    /// （`SqlSurfaceError::NumericOutOfRange`）になる。
    #[test]
    fn compiled_checks_enforce_bigint_value_exceeding_exact_range_fails_closed() {
        let v = parse_create_table("CREATE TABLE docs (n BIGINT CHECK (n > 0))");
        let checks =
            validate_and_build(&schema_of(&v), &v.checks, ExprArith::Float).expect("must validate");
        let schema = schema_of(&v).with_checks(checks);
        let compiled = CompiledChecks::compile(&schema)
            .expect("compile must succeed")
            .expect("checks must be present");

        let too_big = (1i64 << 53) + 1;
        let metadata = crate::row_codec::encode_scalar_columns(&schema, &[Value::BigInt(too_big)])
            .expect("encode");
        let err = compiled
            .enforce(&schema, 1, &[], &metadata)
            .expect_err("BIGINT exceeding 2^53 must fail closed");
        assert!(matches!(
            err,
            TenantWriteError::CheckEvaluationFailed(SqlSurfaceError::NumericOutOfRange { .. })
        ));
        assert_eq!(err.wire_code(), "22003");
    }

    /// 0 除算は違反（`23514`）にも通過にも丸めず `CheckEvaluationFailed` で
    /// fail-closed に拒否する（設計 D-4）。`wire_code` は `XX000` 固定ではなく、
    /// 通常の式評価（`sql::udf_call::apply_scalar_op`）と同じ `22000`
    /// （`SqlSurfaceError::InvalidInput`）になる（PostgreSQL と同様、CHECK
    /// 評価中のエラーは制約違反ではなく式評価エラーとして返す）。
    #[test]
    fn compiled_checks_enforce_division_by_zero_fails_closed() {
        let v = parse_create_table("CREATE TABLE docs (qty INTEGER CHECK (100 / qty > 1))");
        let checks =
            validate_and_build(&schema_of(&v), &v.checks, ExprArith::Float).expect("must validate");
        let schema = schema_of(&v).with_checks(checks);
        let compiled = CompiledChecks::compile(&schema)
            .expect("compile must succeed")
            .expect("checks must be present");

        let metadata =
            crate::row_codec::encode_scalar_columns(&schema, &[Value::Integer(0)]).expect("encode");
        let err = compiled
            .enforce(&schema, 1, &[], &metadata)
            .expect_err("division by zero must fail closed");
        assert!(matches!(
            err,
            TenantWriteError::CheckEvaluationFailed(SqlSurfaceError::DivisionByZero { .. })
        ));
        assert_eq!(err.wire_code(), "22012");
    }

    /// `REAL`／`DOUBLE` 列比較（対象外事項: `CREATE TABLE` の SQL DDL からは
    /// 宣言できないため、`TableSchema`／`CheckConstraint` を直接構築して
    /// `CompiledChecks::compile` の再束縛経路を固定する）。
    #[test]
    fn compiled_checks_enforce_real_and_double_column_compare() {
        for (ty, ok_value, bad_value) in [
            (ColumnType::Real, Value::Real(1.0), Value::Real(-1.0)),
            (ColumnType::Double, Value::Double(1.0), Value::Double(-1.0)),
        ] {
            let schema = TableSchema::new("docs", vec![ColumnDef::new("qty", ty, true)])
                .with_checks(vec![CheckConstraint {
                    name: "c".to_string(),
                    columns: vec!["qty".to_string()],
                    predicate_sql: "qty > 0".to_string(),
                    arith: ExprArith::Float,
                }]);
            let compiled = CompiledChecks::compile(&schema)
                .expect("compile must succeed")
                .expect("checks must be present");

            let ok = crate::row_codec::encode_scalar_columns(&schema, &[ok_value]).expect("encode");
            assert!(compiled.enforce(&schema, 1, &[], &ok).is_ok());

            let bad =
                crate::row_codec::encode_scalar_columns(&schema, &[bad_value]).expect("encode");
            assert!(matches!(
                compiled.enforce(&schema, 1, &[], &bad),
                Err(TenantWriteError::CheckViolation { .. })
            ));
        }
    }

    /// 数値列（INTEGER/BIGINT/REAL/DOUBLE）以外の式内参照は、`CHECK` 専用
    /// ポリシーが追加された後も引き続き拒否される（TEXT/BOOLEAN/DATE/NUMERIC
    /// 等はポリシーに関わらず対象外のまま。設計 D-1・D-2）。
    #[test]
    fn validate_and_build_rejects_non_numeric_column_types_in_expressions() {
        // `bind_check_predicates` でも
        // 数値列（INTEGER/BIGINT/REAL/DOUBLE）以外の式内参照は引き続き拒否
        // されることを固定する（設計 D-1・D-2。BOOLEAN 列を式の一方の被演算子
        // に置く比較は `Expr::Ident` 経由で `bind_expr_in` に到達する）。
        let schema = TableSchema::new(
            "docs",
            vec![ColumnDef::new("flag", ColumnType::Boolean, false)],
        );
        let predicates =
            crate::sql::allowlist::parse_check_predicate_text("flag = id").expect("parse");
        let mut node_budget = crate::sql::udf_call::MAX_EXPR_NODES;
        let err = crate::sql::parser::bind_check_predicates(
            &predicates,
            &schema,
            &mut node_budget,
            ExprArith::Float,
        )
        .expect_err("BOOLEAN column must still be rejected under the CHECK policy");
        assert_eq!(err.wire_code(), "22000");
    }

    /// SQL-37・Issue #1586（PR #2382 指摘）: 旧版が引用なしで保存した時刻キーワード名の
    /// 列参照（`abs(current_date) > 0`）は、再解析で値関数にならず列参照として復元される
    /// （書き込み不能化〔CorruptSchema〕の回帰防止）。
    #[test]
    fn legacy_unquoted_value_function_named_column_is_restored_as_column() {
        let predicates = crate::sql::allowlist::parse_check_predicate_text("abs(current_date) > 0")
            .expect("parse legacy body");
        assert!(reject_forbidden_elements(&predicates).is_ok());
    }

    #[test]
    fn render_predicates_round_trips_equality_and_prefix_predicates() {
        // CREATE TABLE で宣言できる列は TEXT／VECTOR のみ（BOOLEAN 列は未対応）
        // のため、TEXT 列に対する等価・前方一致の 2 連言で往復を固定する。
        let v = parse_create_table(
            "CREATE TABLE docs (kind TEXT, body TEXT, CHECK (kind = 'a' AND body LIKE 'ab%'))",
        );
        let schema = schema_of(&v);
        let checks =
            validate_and_build(&schema, &v.checks, ExprArith::Float).expect("must validate");
        assert_eq!(checks[0].predicate_sql, "kind = 'a' AND body LIKE 'ab%'");
    }

    /// `render_expr`（`CASE`／`COALESCE`／`NULLIF`。対象ビヘイビア: SQL-26。
    /// Issue #921）が生成するテキストが再パースで同じ木へ戻ることを固定する
    /// （このテキストは永続化されて再パースされるため）。CHECK 述語の頂点は
    /// 常に比較の `Expr::Binary` という既存の構造的保証（`render_expression_predicate`
    /// docs 参照）に合わせ、`CASE`/`COALESCE`/`NULLIF` は比較の片辺として置く。
    /// `SqlJsonQuery`（Issue #2187）は全句を構文どおりに出力する（`escape_literal` を通す）。
    #[test]
    fn render_expr_emits_sql_json_query_clauses() {
        use crate::sql::udf_call::{Expr, SqlJsonBehavior, SqlJsonQueryExpr, SqlJsonQueryKind};
        let q = Expr::SqlJsonQuery(Box::new(SqlJsonQueryExpr {
            kind: SqlJsonQueryKind::Query,
            context: Expr::Ident("d".to_string()),
            path: Expr::String("$.a ? (@ == $v)".to_string()),
            passing: vec![("v".to_string(), Expr::String("it's".to_string()))],
            returning: Some("text".to_string()),
            with_wrapper: false,
            keep_quotes: Some(false),
            on_empty: Some(SqlJsonBehavior::EmptyArray),
            on_error: Some(SqlJsonBehavior::Default(Box::new(Expr::String(
                "{}".to_string(),
            )))),
        }));
        assert_eq!(
            render_expr(&q),
            "json_query(d, '$.a ? (@ == $v)' PASSING 'it''s' AS v RETURNING text OMIT QUOTES \
             EMPTY ARRAY ON EMPTY DEFAULT '{}' ON ERROR)"
        );
    }

    #[test]
    fn render_expr_round_trips_case_coalesce_nullif_through_reparse() {
        use crate::sql::allowlist::{parse_check_predicate_text, WherePredicate};
        use crate::sql::udf_call::{BinOp, Expr};

        let cases: Vec<Expr> = vec![
            Expr::Case {
                operand: None,
                whens: vec![(
                    Expr::Binary {
                        op: BinOp::Gt,
                        lhs: Box::new(Expr::Call {
                            name: "vec_norm".to_string(),
                            args: vec![Expr::Ident("embedding".to_string())],
                        }),
                        rhs: Box::new(Expr::Number("0".to_string())),
                    },
                    Expr::Number("1".to_string()),
                )],
                else_result: Some(Box::new(Expr::Number("0".to_string()))),
            },
            Expr::Case {
                operand: None,
                whens: vec![(
                    Expr::Binary {
                        op: BinOp::Gt,
                        lhs: Box::new(Expr::Ident("id".to_string())),
                        rhs: Box::new(Expr::Number("1".to_string())),
                    },
                    Expr::Number("1".to_string()),
                )],
                else_result: None,
            },
            Expr::Coalesce(vec![
                Expr::Null,
                Expr::Number("1".to_string()),
                Expr::Number("2".to_string()),
            ]),
            Expr::NullIf(
                Box::new(Expr::Ident("id".to_string())),
                Box::new(Expr::Number("2".to_string())),
            ),
        ];

        for expr in cases {
            let top = Expr::Binary {
                op: BinOp::Eq,
                lhs: Box::new(expr.clone()),
                rhs: Box::new(Expr::Number("1".to_string())),
            };
            let rendered = render_expression_predicate(&top);
            let reparsed = parse_check_predicate_text(&rendered)
                .unwrap_or_else(|e| panic!("reparse of {rendered:?} failed: {e:?}"));
            assert_eq!(
                reparsed,
                vec![WherePredicate::Expression(top)],
                "round trip mismatch for rendered text {rendered:?}"
            );
        }
    }

    /// 単純 CASE（Issue #3279）の描画は `(CASE <operand> WHEN <v> THEN <r> ... END)` で、
    /// 保存テキストの再パースが元の AST（被演算子を 1 回だけ保持）へ往復する。
    #[test]
    fn render_expr_round_trips_simple_case_through_reparse() {
        use crate::sql::allowlist::{parse_check_predicate_text, WherePredicate};
        use crate::sql::udf_call::{BinOp, Expr};

        let cases: Vec<Expr> = vec![
            Expr::Case {
                operand: Some(Box::new(Expr::Ident("id".to_string()))),
                whens: vec![
                    (
                        Expr::Number("1".to_string()),
                        Expr::Number("10".to_string()),
                    ),
                    (
                        Expr::Number("2".to_string()),
                        Expr::Number("20".to_string()),
                    ),
                ],
                else_result: Some(Box::new(Expr::Number("0".to_string()))),
            },
            Expr::Case {
                operand: Some(Box::new(Expr::Binary {
                    op: BinOp::Add,
                    lhs: Box::new(Expr::Ident("id".to_string())),
                    rhs: Box::new(Expr::Number("1".to_string())),
                })),
                whens: vec![(Expr::Number("2".to_string()), Expr::Number("1".to_string()))],
                else_result: None,
            },
            Expr::Case {
                operand: Some(Box::new(Expr::Null)),
                whens: vec![(Expr::Null, Expr::Number("1".to_string()))],
                else_result: Some(Box::new(Expr::Number("2".to_string()))),
            },
            Expr::Case {
                operand: Some(Box::new(Expr::Number("-1".to_string()))),
                whens: vec![(
                    Expr::Number("-1".to_string()),
                    Expr::Number("1".to_string()),
                )],
                else_result: Some(Box::new(Expr::Number("0".to_string()))),
            },
            Expr::Case {
                operand: Some(Box::new(Expr::Ident("null".to_string()))),
                whens: vec![(
                    Expr::Ident("NULL".to_string()),
                    Expr::Number("1".to_string()),
                )],
                else_result: Some(Box::new(Expr::Number("0".to_string()))),
            },
        ];
        for expr in cases {
            let top = Expr::Binary {
                op: BinOp::Eq,
                lhs: Box::new(expr.clone()),
                rhs: Box::new(Expr::Number("1".to_string())),
            };
            let rendered = render_expression_predicate(&top);
            assert!(rendered.contains("(CASE "), "{rendered}");
            let reparsed = parse_check_predicate_text(&rendered)
                .unwrap_or_else(|e| panic!("reparse of {rendered:?} failed: {e:?}"));
            assert_eq!(
                reparsed,
                vec![WherePredicate::Expression(top)],
                "round trip mismatch for rendered text {rendered:?}"
            );
        }
    }

    /// 式の `COLLATE`（TABLE-28・Issue #1609）は CHECK 句の構文段が `0A000` で拒否する
    /// （結合テスト `sql_collate_ddl`）。`render_expr` の腕は網羅のためのもので、
    /// 往復できる丸括弧付きの形で出すことだけを固定する。
    #[test]
    fn collate_is_rendered_in_parenthesized_form() {
        use crate::collation::Collation;
        use crate::sql::allowlist::parse_check_predicate_text;
        use crate::sql::udf_call::Expr;

        let expr = Expr::Collate {
            expr: Box::new(Expr::Ident("name".to_string())),
            collation: Collation::Posix,
        };
        assert_eq!(render_expr(&expr), "(name COLLATE \"POSIX\")");
        // 保存済みテキストの再解析（`in_check_body` なし）は式の往復が成立する。
        let reparsed = parse_check_predicate_text("name COLLATE \"C\" = 'x'").expect("reparse");
        assert_eq!(reparsed.len(), 1);
    }

    /// 文字列スカラー関数群（SQL-26）8 種すべてについて `render_expr` が生成する
    /// テキストが再パースで同じ木へ戻ることを固定する。`POSITION` だけは特殊構文
    /// `POSITION(needle IN haystack)` を持つ（カンマ形は `42601` で拒否される）ため、
    /// `render_expr` の専用腕で往復させる。他の 7 関数は汎用のカンマ形で往復する。
    #[test]
    fn render_expr_round_trips_all_string_scalar_functions_through_reparse() {
        use crate::sql::allowlist::{parse_check_predicate_text, WherePredicate};
        use crate::sql::udf_call::{BinOp, Expr};

        fn call(name: &str, args: Vec<Expr>) -> Expr {
            Expr::Call {
                name: name.to_string(),
                args,
            }
        }

        let cases: Vec<Expr> = vec![
            call("lower", vec![Expr::Ident("label".to_string())]),
            call("upper", vec![Expr::Ident("label".to_string())]),
            call("md5", vec![Expr::Ident("label".to_string())]),
            call("length", vec![Expr::Ident("label".to_string())]),
            call(
                "substr",
                vec![
                    Expr::Ident("label".to_string()),
                    Expr::Number("1".to_string()),
                ],
            ),
            call(
                "substr",
                vec![
                    Expr::Ident("label".to_string()),
                    Expr::Number("1".to_string()),
                    Expr::Number("2".to_string()),
                ],
            ),
            call(
                "concat",
                vec![
                    Expr::Ident("label".to_string()),
                    Expr::String("suffix".to_string()),
                ],
            ),
            call(
                "lpad",
                vec![
                    Expr::Ident("label".to_string()),
                    Expr::Number("5".to_string()),
                ],
            ),
            call(
                "lpad",
                vec![
                    Expr::Ident("label".to_string()),
                    Expr::Number("5".to_string()),
                    Expr::String("x".to_string()),
                ],
            ),
            call(
                "rpad",
                vec![
                    Expr::Ident("label".to_string()),
                    Expr::Number("5".to_string()),
                ],
            ),
            call(
                "rpad",
                vec![
                    Expr::Ident("label".to_string()),
                    Expr::Number("5".to_string()),
                    Expr::String("x".to_string()),
                ],
            ),
            call(
                "split_part",
                vec![
                    Expr::Ident("label".to_string()),
                    Expr::String(",".to_string()),
                    Expr::Number("2".to_string()),
                ],
            ),
            // Issue #2125・SEARCH-14: ts_headline の 2・3 引数形。
            call(
                "ts_headline",
                vec![
                    Expr::Ident("label".to_string()),
                    Expr::String("a".to_string()),
                ],
            ),
            call(
                "ts_headline",
                vec![
                    Expr::Ident("label".to_string()),
                    Expr::String("a".to_string()),
                    Expr::String("MaxWords=9, MinWords=3".to_string()),
                ],
            ),
            call("trim", vec![Expr::Ident("label".to_string())]),
            call(
                "replace",
                vec![
                    Expr::Ident("label".to_string()),
                    Expr::String("a".to_string()),
                    Expr::String("b".to_string()),
                ],
            ),
            // `args` は評価順どおり `[haystack, needle]`（`sql::allowlist::
            // Parser::parse_function_call_expr` の `POSITION` 専用構文が
            // 組み立てる順序と同じ）。
            call(
                "position",
                vec![
                    Expr::Ident("label".to_string()),
                    Expr::String("a".to_string()),
                ],
            ),
            // 大文字綴り（`POSITION`）でも綴りがそのまま往復することを固定する
            // （`render_expr` が `name` フィールドをそのまま使い、リテラル
            // `"POSITION"` に固定していない回帰の確認）。
            call(
                "POSITION",
                vec![
                    Expr::Ident("label".to_string()),
                    Expr::String("a".to_string()),
                ],
            ),
            // Issue #1902・SQL-65: left／right／reverse／initcap。
            call(
                "left",
                vec![
                    Expr::Ident("label".to_string()),
                    Expr::Number("2".to_string()),
                ],
            ),
            call(
                "LEFT",
                vec![
                    Expr::Ident("label".to_string()),
                    Expr::Number("2".to_string()),
                ],
            ),
            call(
                "right",
                vec![
                    Expr::Ident("label".to_string()),
                    Expr::Number("1".to_string()),
                ],
            ),
            call("reverse", vec![Expr::Ident("label".to_string())]),
            call("initcap", vec![Expr::Ident("label".to_string())]),
        ];

        for expr in cases {
            let top = Expr::Binary {
                op: BinOp::Gt,
                lhs: Box::new(expr.clone()),
                rhs: Box::new(Expr::Number("0".to_string())),
            };
            let rendered = render_expression_predicate(&top);
            let reparsed = parse_check_predicate_text(&rendered)
                .unwrap_or_else(|e| panic!("reparse of {rendered:?} failed: {e:?}"));
            assert_eq!(
                reparsed,
                vec![WherePredicate::Expression(top)],
                "round trip mismatch for rendered text {rendered:?}"
            );
        }
    }

    #[test]
    fn render_predicates_escapes_single_quote_in_literal() {
        let v = parse_create_table("CREATE TABLE docs (kind TEXT CHECK (kind = 'a''b'))");
        let schema = schema_of(&v);
        let checks =
            validate_and_build(&schema, &v.checks, ExprArith::Float).expect("must validate");
        assert_eq!(checks[0].predicate_sql, "kind = 'a''b'");
        // 再パースでも同じ値へ戻ることを確認（往復一致検証が既に固定しているが
        // ここでも明示する）。
        let reparsed = crate::sql::allowlist::parse_check_predicate_text(&checks[0].predicate_sql)
            .expect("reparse");
        assert_eq!(
            reparsed,
            vec![WherePredicate::Equality {
                column: "kind".to_string(),
                value: "a'b".to_string(),
            }]
        );
    }

    // ---- Issue #3242: 三値論理評価への置き換えの差分テスト・NULL 意味論 ----

    /// 置き換え前の `enforce`（連言ごとの NULL 短絡）の参照実装。置換後の述語木
    /// （`metadata_filters`／`expr_filters`。式は再コンパイル）から再構成し、
    /// 新しい `enforce` と許可形で結果が一致することを差分テストで固定する。
    fn enforce_legacy_reference(
        compiled: &CompiledChecks,
        schema: &TableSchema,
        id: u64,
        embedding: &[f32],
        metadata: &[u8],
    ) -> Result<(), TenantWriteError> {
        let scanned = crate::row_codec::scan_scalar_columns_masked(
            schema,
            metadata,
            Some(&compiled.column_mask),
        )
        .expect("scan");
        let mut scratch: Vec<StackValue> = Vec::new();
        for check in &compiled.checks {
            let mut satisfied_or_unknown = true;
            for filter in &check.predicate.metadata_filters {
                let ok = match scanned.get(filter.column_index()).copied().flatten() {
                    None => true,
                    Some(value) => filter.matches(Some(value)),
                };
                if !ok {
                    satisfied_or_unknown = false;
                    break;
                }
            }
            if satisfied_or_unknown {
                for expr in &check.predicate.expr_filters {
                    let program = crate::sql::expr_program::ExprProgram::compile(expr);
                    match program.eval(id, embedding, &scanned, &mut scratch) {
                        Ok(udf_call::ExprValue::Bool(false)) => {
                            satisfied_or_unknown = false;
                            break;
                        }
                        Ok(udf_call::ExprValue::Bool(true) | udf_call::ExprValue::Null) => {}
                        Ok(_) => panic!("non-bool"),
                        Err(e) => return Err(TenantWriteError::CheckEvaluationFailed(e)),
                    }
                }
            }
            if !satisfied_or_unknown {
                return Err(TenantWriteError::CheckViolation {
                    constraint: check.name.clone(),
                });
            }
        }
        Ok(())
    }

    fn outcome(r: Result<(), TenantWriteError>) -> String {
        match r {
            Ok(()) => "ok".to_string(),
            Err(TenantWriteError::CheckViolation { constraint }) => format!("viol:{constraint}"),
            Err(TenantWriteError::CheckEvaluationFailed(e)) => format!("err:{}", e.wire_code()),
            Err(other) => format!("other:{other:?}"),
        }
    }

    fn compile_docs(ddl_body: &str) -> (TableSchema, CompiledChecks) {
        let v = parse_create_table(&format!("CREATE TABLE docs ({ddl_body})"));
        let checks =
            validate_and_build(&schema_of(&v), &v.checks, ExprArith::Float).expect("must validate");
        let schema = schema_of(&v).with_checks(checks);
        let compiled = CompiledChecks::compile(&schema)
            .expect("compile")
            .expect("checks present");
        (schema, compiled)
    }

    /// 1 行を新旧の評価器で検査し、結果が期待値と一致し、かつ新旧が一致することを確かめる。
    fn assert_row(
        schema: &TableSchema,
        compiled: &CompiledChecks,
        row: &[Value],
        embedding: &[f32],
        expected: &str,
    ) {
        let metadata = crate::row_codec::encode_scalar_columns(schema, row).expect("encode");
        let new = outcome(compiled.enforce(schema, 1, embedding, &metadata));
        let old = outcome(enforce_legacy_reference(
            compiled, schema, 1, embedding, &metadata,
        ));
        assert_eq!(new, old, "new/legacy diverged for {row:?}");
        assert_eq!(new, expected, "unexpected outcome for {row:?}");
    }

    fn t(s: &str) -> Value {
        Value::Text(s.to_string())
    }

    fn int(v: i32) -> Value {
        Value::Integer(v)
    }

    /// 許可形の判定結果が置換前後で一致する（差分テスト。NULL・充足・違反・境界値）。
    #[test]
    fn three_valued_enforce_matches_legacy_on_permitted_forms() {
        let n = Value::Null;
        let kind_v = "viol:docs_kind_check";
        type Case<'a> = (&'a str, Vec<(Vec<Value>, &'a str)>);
        let cases: Vec<Case<'_>> = vec![
            (
                "kind TEXT CHECK (kind = 'a')",
                vec![
                    (vec![t("a")], "ok"),
                    (vec![t("b")], kind_v),
                    (vec![n.clone()], "ok"),
                ],
            ),
            (
                "kind TEXT CHECK (kind LIKE 'a%')",
                vec![
                    (vec![t("ab")], "ok"),
                    (vec![t("b")], kind_v),
                    (vec![n.clone()], "ok"),
                ],
            ),
            (
                "kind TEXT CHECK (kind LIKE '%a_c%')",
                vec![
                    (vec![t("xabcx")], "ok"),
                    (vec![t("xx")], kind_v),
                    (vec![n.clone()], "ok"),
                ],
            ),
            (
                "flag BOOLEAN CHECK (flag = true)",
                vec![
                    (vec![Value::Bool(true)], "ok"),
                    (vec![Value::Bool(false)], "viol:docs_flag_check"),
                    (vec![n.clone()], "ok"),
                ],
            ),
            (
                "flag BOOLEAN CHECK (flag)",
                vec![
                    (vec![Value::Bool(true)], "ok"),
                    (vec![Value::Bool(false)], "viol:docs_flag_check"),
                    (vec![n.clone()], "ok"),
                ],
            ),
            (
                "d DATE CHECK (d >= '2020-01-01')",
                vec![
                    (vec![Value::Date(18262)], "ok"),
                    (vec![Value::Date(18261)], "viol:docs_d_check"),
                    (vec![n.clone()], "ok"),
                ],
            ),
            (
                "qty INTEGER CHECK (qty > 0)",
                vec![
                    (vec![int(1)], "ok"),
                    (vec![int(0)], "viol:docs_qty_check"),
                    (vec![int(i32::MIN)], "viol:docs_qty_check"),
                    (vec![n.clone()], "ok"),
                ],
            ),
            (
                "n BIGINT CHECK (n >= 5)",
                vec![
                    (vec![Value::BigInt(5)], "ok"),
                    (vec![Value::BigInt(4)], "viol:docs_n_check"),
                    (vec![n.clone()], "ok"),
                ],
            ),
            (
                "r REAL CHECK (r < 1.5)",
                vec![
                    (vec![Value::Real(1.0)], "ok"),
                    (vec![Value::Real(2.0)], "viol:docs_r_check"),
                    (vec![n.clone()], "ok"),
                ],
            ),
            (
                "x DOUBLE PRECISION CHECK (x < 1.5)",
                vec![
                    (vec![Value::Double(1.0)], "ok"),
                    (vec![Value::Double(2.0)], "viol:docs_x_check"),
                    (vec![n.clone()], "ok"),
                ],
            ),
            (
                "a INTEGER, b INTEGER, CHECK (a < b)",
                vec![
                    (vec![int(1), int(2)], "ok"),
                    (vec![int(2), int(1)], "viol:docs_check"),
                    (vec![n.clone(), int(1)], "ok"),
                    (vec![int(1), n.clone()], "ok"),
                    (vec![n.clone(), n.clone()], "ok"),
                ],
            ),
            (
                "a INTEGER, b INTEGER, CHECK (a + b > 10)",
                vec![
                    (vec![int(6), int(6)], "ok"),
                    (vec![int(1), int(1)], "viol:docs_check"),
                    (vec![n.clone(), int(1)], "ok"),
                ],
            ),
            (
                "qty INTEGER, CHECK (100 / qty > 1)",
                vec![
                    (vec![int(5)], "ok"),
                    (vec![int(200)], "viol:docs_check"),
                    (vec![int(0)], "err:22012"),
                    (vec![n.clone()], "ok"),
                ],
            ),
            (
                "qty INTEGER, CHECK (NULLIF(qty, 0) > 0)",
                vec![
                    (vec![int(3)], "ok"),
                    (vec![int(0)], "ok"),
                    (vec![int(-3)], "viol:docs_check"),
                    (vec![n.clone()], "ok"),
                ],
            ),
            (
                "kind TEXT, CHECK (length(kind) > 2)",
                vec![
                    (vec![t("abc")], "ok"),
                    (vec![t("a")], "viol:docs_check"),
                    (vec![n.clone()], "ok"),
                ],
            ),
            (
                "kind TEXT, qty INTEGER, CHECK (kind = 'a' AND qty > 0)",
                vec![
                    (vec![t("a"), int(5)], "ok"),
                    (vec![t("a"), int(-1)], "viol:docs_check"),
                    (vec![n.clone(), int(5)], "ok"),
                    (vec![n.clone(), int(-1)], "viol:docs_check"),
                    (vec![t("b"), int(5)], "viol:docs_check"),
                    (vec![t("a"), n.clone()], "ok"),
                    (vec![n.clone(), n.clone()], "ok"),
                ],
            ),
            (
                "qty INTEGER, CHECK (qty > 0), CHECK (qty < 10)",
                vec![
                    (vec![int(5)], "ok"),
                    (vec![int(-1)], "viol:docs_check"),
                    (vec![int(11)], "viol:docs_check_2"),
                    (vec![n.clone()], "ok"),
                ],
            ),
            // UNKNOWN の連言の後に評価エラーが出る組み合わせ（エラー順序の不変）。
            (
                "kind TEXT, qty INTEGER, CHECK (kind = 'a' AND 100 / qty > 1)",
                vec![
                    (vec![n.clone(), int(0)], "err:22012"),
                    (vec![t("b"), int(0)], "viol:docs_check"),
                    (vec![t("a"), int(5)], "ok"),
                ],
            ),
        ];
        for (ddl, rows) in &cases {
            let (schema, compiled) = compile_docs(ddl);
            for (row, expected) in rows {
                assert_row(&schema, &compiled, row, &[], expected);
            }
        }
    }

    #[test]
    fn three_valued_enforce_matches_legacy_on_vector_builtin() {
        let (schema, compiled) =
            compile_docs("embedding VECTOR(3), CHECK (vec_norm(embedding) < 10)");
        let row = [Value::Vector(vec![0.0, 0.0, 0.0])];
        assert_row(&schema, &compiled, &row, &[1.0, 0.0, 0.0], "ok");
        assert_row(
            &schema,
            &compiled,
            &row,
            &[100.0, 0.0, 0.0],
            "viol:docs_check",
        );
        // VECTOR 列が NULL（dim == 0）なら UNKNOWN で合格。
        assert_row(&schema, &compiled, &[Value::Null], &[], "ok");
    }

    /// OR 群を持つ述語木を直接組む（SQL 経由の OR は別テストが確かめる。#3243 の回帰ガード）。
    fn compiled_with_or_group() -> (TableSchema, CompiledChecks) {
        use crate::declarative_filter::FilterOp;
        use crate::sql::where_tree::BoundOrGroup;
        let (schema, _) = compile_docs("a TEXT, b TEXT, CHECK (a = 'x')");
        let branch = |col: usize, v: &str| {
            BoundConjunction::new(
                vec![MetadataFilter::for_test(
                    col,
                    FilterOp::Equals(v.to_string()),
                )],
                vec![],
                vec![],
            )
        };
        let predicate = BoundConjunction::new(
            vec![],
            vec![],
            vec![BoundOrGroup::new(vec![branch(0, "x"), branch(1, "y")])],
        );
        let mut column_mask = vec![false; schema.columns.len()];
        predicate.mark_scalar_column_mask(&mut column_mask);
        (
            schema,
            CompiledChecks {
                checks: vec![CompiledCheck {
                    name: "or_check".to_string(),
                    predicate,
                }],
                column_mask,
            },
        )
    }

    /// OR 群の内側の列が `column_mask` に入る（漏れるとマスク外＝NULL 扱いで合格する fail-open）。
    #[test]
    fn or_group_columns_are_included_in_column_mask() {
        let (_, compiled) = compiled_with_or_group();
        assert_eq!(compiled.column_mask, vec![true, true]);
    }

    #[test]
    fn or_group_is_evaluated_with_three_valued_logic() {
        let (schema, compiled) = compiled_with_or_group();
        // TRUE OR FALSE / FALSE OR TRUE は合格。
        assert_row(&schema, &compiled, &[t("x"), t("z")], &[], "ok");
        assert_row(&schema, &compiled, &[t("z"), t("y")], &[], "ok");
        // FALSE OR UNKNOWN は UNKNOWN で合格。
        assert_row_new_only(&schema, &compiled, &[t("z"), Value::Null], "ok");
        // FALSE OR FALSE は違反。
        assert_row_new_only(&schema, &compiled, &[t("z"), t("z")], "viol:or_check");
    }

    /// Issue #3243: `OR`・`NOT` を SQL 経由で受理し、三値論理（FALSE のときだけ違反）で評価する。
    #[test]
    fn or_and_not_sql_forms_follow_three_valued_truth_table() {
        let n = Value::Null;
        type Case<'a> = (&'a str, Vec<(Vec<Value>, &'a str)>);
        let cases: Vec<Case<'_>> = vec![
            (
                "a INTEGER, b INTEGER, CHECK (a > 0 OR b > 0)",
                vec![
                    (vec![int(1), n.clone()], "ok"),
                    (vec![int(-1), n.clone()], "ok"),
                    (vec![n.clone(), n.clone()], "ok"),
                    (vec![int(-1), int(-1)], "viol:docs_check"),
                    (vec![int(-1), int(1)], "ok"),
                ],
            ),
            (
                "a INTEGER, CHECK (NOT (a = 0))",
                vec![
                    (vec![int(0)], "viol:docs_check"),
                    (vec![n.clone()], "ok"),
                    (vec![int(1)], "ok"),
                ],
            ),
            (
                "kind TEXT, CHECK (NOT (kind = 'a'))",
                vec![
                    (vec![t("a")], "viol:docs_check"),
                    (vec![n.clone()], "ok"),
                    (vec![t("b")], "ok"),
                ],
            ),
            (
                "a INTEGER, b INTEGER, CHECK (NOT (a = 0 OR b = 0))",
                vec![
                    (vec![int(0), n.clone()], "viol:docs_check"),
                    (vec![int(1), n.clone()], "ok"),
                    (vec![int(1), int(1)], "ok"),
                ],
            ),
            (
                "n INTEGER, CHECK (NOT n > 1)",
                vec![
                    (vec![int(2)], "viol:docs_check"),
                    (vec![int(1)], "ok"),
                    (vec![n.clone()], "ok"),
                ],
            ),
        ];
        for (ddl, rows) in &cases {
            let (schema, compiled) = compile_docs(ddl);
            for (row, expected) in rows {
                assert_row_new_only(&schema, &compiled, row, expected);
            }
        }
    }

    /// Issue #3243: OR の内側だけで参照される列も依存列に入り、描画 → 再パースで往復一致する。
    #[test]
    fn or_and_not_forms_record_columns_and_round_trip() {
        for (ddl, cols) in [
            (
                "a TEXT, b TEXT, c TEXT, CHECK (a = 'x' OR b = 'y')",
                vec!["a", "b"],
            ),
            ("n INTEGER, m INTEGER, CHECK (NOT (n = 0))", vec!["n"]),
            ("n INTEGER, CHECK (n <> 0)", vec!["n"]),
            ("kind TEXT, CHECK (kind <> 'x')", vec!["kind"]),
            (
                "a TEXT, b TEXT, c TEXT, CHECK (a = 'x' OR (b = 'y' OR c = 'z'))",
                vec!["a", "b", "c"],
            ),
            ("s TEXT, CHECK (NOT s LIKE 'a%')", vec!["s"]),
            (
                "a INTEGER, b INTEGER, CHECK (a + 1 > 5 OR b * 2 < 3)",
                vec!["a", "b"],
            ),
        ] {
            let v = parse_create_table(&format!("CREATE TABLE docs ({ddl})"));
            let schema = schema_of(&v);
            let checks = validate_and_build(&schema, &v.checks, ExprArith::Float)
                .unwrap_or_else(|e| panic!("{ddl} must validate: {e:?}"));
            let want: Vec<String> = cols.iter().map(|c| c.to_string()).collect();
            assert_eq!(checks[0].columns, want, "{ddl}");
            // 永続形（正規化テキスト）を再パース・再検証しても同じ依存列に戻る。
            let schema = schema.with_checks(checks.clone());
            let recomputed = recompute_referenced_columns(&schema, &checks[0]).expect("recompute");
            assert_eq!(recomputed, want, "{ddl}");
            let v2 = parse_create_table(&format!(
                "CREATE TABLE docs ({ddl_cols}, CHECK ({sql}))",
                ddl_cols = ddl.split(", CHECK").next().unwrap_or(""),
                sql = checks[0].predicate_sql
            ));
            let checks2 = validate_and_build(&schema_of(&v2), &v2.checks, ExprArith::Float)
                .expect("re-validate");
            assert_eq!(checks[0].predicate_sql, checks2[0].predicate_sql, "{ddl}");
        }
    }

    /// Issue #3243: `OR`／`NOT` の内側に紛れた禁止要素は 42601（fail-closed）。
    #[test]
    fn forbidden_elements_inside_or_and_not_are_rejected() {
        for sql in [
            "CREATE TABLE docs (a INTEGER, CHECK (a > 0 OR my_udf(a) > 0))",
            "CREATE TABLE docs (a INTEGER, CHECK (a > 0 OR (a < -5 OR my_udf(a) > 0)))",
        ] {
            let v = parse_create_table(sql);
            let schema = schema_of(&v);
            let err = validate_and_build(&schema, &v.checks, ExprArith::Float)
                .expect_err(&format!("{sql:?} must be rejected"));
            assert_eq!(err.wire_code(), "42601", "{sql}");
        }
    }

    /// 参照実装が OR 群を持たないため、OR 群の試験は新評価器の結果だけを確かめる。
    fn assert_row_new_only(
        schema: &TableSchema,
        compiled: &CompiledChecks,
        row: &[Value],
        expected: &str,
    ) {
        let metadata = crate::row_codec::encode_scalar_columns(schema, row).expect("encode");
        assert_eq!(
            outcome(compiled.enforce(schema, 1, &[], &metadata)),
            expected,
            "unexpected outcome for {row:?}"
        );
    }

    /// 非 NULL の値に対して葉が UNKNOWN になる（型不一致）場合は合格にせず `XX000`。
    #[test]
    fn non_null_unknown_leaf_fails_closed_as_internal() {
        use crate::declarative_filter::FilterOp;
        let (schema, mut compiled) = compile_docs("a TEXT, CHECK (a = 'x')");
        // TEXT 列に BOOLEAN 用の述語を当てた不整合な木を作る。
        compiled.checks[0].predicate = BoundConjunction::new(
            vec![MetadataFilter::for_test(0, FilterOp::BoolEquals(true))],
            vec![],
            vec![],
        );
        assert_row_new_only(&schema, &compiled, &[t("x")], "err:XX000");
        // NULL の値なら同じ葉でも UNKNOWN＝合格。
        assert_row_new_only(&schema, &compiled, &[Value::Null], "ok");
    }

    /// 宣言的フィルタの列が復号範囲外なら NULL 扱いで合格にせず `XX000`。
    #[test]
    fn out_of_range_column_index_fails_closed_as_internal() {
        use crate::declarative_filter::FilterOp;
        let (schema, mut compiled) = compile_docs("a TEXT, CHECK (a = 'x')");
        compiled.checks[0].predicate = BoundConjunction::new(
            vec![MetadataFilter::for_test(7, FilterOp::IsNull)],
            vec![],
            vec![],
        );
        assert_row_new_only(&schema, &compiled, &[t("x")], "err:XX000");
    }
}
