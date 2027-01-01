//! 拡張クエリプロトコルの `$n` パラメータ束縛（WIRE-12・TASK-217）。
//!
//! `sql::lexer::tokenize_with_params` が生成した `Token::Param` を含むトークン列に対し、(a) 許可された
//! プレースホルダ位置だけを構造的に受理し（Parse 時点。値はまだ知らない）、(b) Bind 時点で実値を検証済みの
//! `Token::StringLiteral` へ 1 トークンとして置換する、という 2 段のトークン変換だけを提供する。置換後の
//! トークン列を `sql::allowlist::validate_sql_tokens` 等へ通すのは呼び出し元（`core.rs`）の責務で、本モジュールは
//! 許可リスト検証器・実行器を持たない。値は常に 1 個のトークンの中身としてのみ格納され、SQL テキストへも
//! 字句解析器へも戻らないため、値経由のインジェクション経路は構造的に存在しない。
//!
//! NULL パラメータ（WIRE-12・WIRE-24）: Bind 値 `None` は裸の `Token::Ident("NULL")` 1 個へ置換し、位置ごとの
//! 受理／拒否と `wire_code` は後段の許可リストパーサーがリテラル `NULL` と同一の規則で決める。
//!
//! ## 受理するプレースホルダ位置（WIRE-12 の規範形。これ以外は `42601`）
//!
//! 詳細は `docs/design/wire-extended-query-param-binding.md`。パターン番号は他モジュール・文書から参照される。
//! 1. `ORDER BY <vec列> <距離演算子> $n`（直前が [`Token::DistanceOp`]。4 種とも型推論は text）。
//! 2. `USING PLAN($n)`。
//! 3. `USING OPERATION_ID $n`（INSERT／TRUNCATE／DELETE／UPDATE 共通の文末句）。
//! 4. `WHERE <列> = $n`（トップレベル `WHERE` 節の内側の `Ident '=' $n` のみ。`LIKE`・式比較・BOOLEAN 列条件・
//!    `SET`／`ON CONFLICT ... SET` の同型文字列は対象外で、`WHERE` 節の外にこのパターンを適用しない）。
//! 5. `INSERT ... VALUES ($1, $2, ...)`（複数行可。行の括弧の直下＝深さ 1 の要素単独位置のみ）。
//! 6. `UPDATE <表> SET <列> = $n [, ...]`（先頭語が `UPDATE` の文の `SET` 節で、括弧深さ 0 の右辺全体が
//!    `$n` 単独の位置のみ。`INSERT ... ON CONFLICT ... DO UPDATE SET` は対象外）。行値代入
//!    `SET (<列>, ...) = (<要素>, ...)`／`= ROW(...)` は列リストの位置で同じ規則に従い、列と要素の数の
//!    不一致は登録せず `42601`。
//! 7. 式の内側の `$n`（パターン 5 の VALUES 要素・パターン 6 の SET 右辺のうち `$n` 単独でないもの。
//!    `n = n + $1`・`s = upper($1)`・`VALUES (1 + $1)`・`CASE WHEN m = $1 ...`）。本モジュールは式セグメント
//!    （[`ExprSegment`]）の切り出しと構造上の受理だけを担い、型は `sql::param_infer` が推論する
//!    （推論できない `$n` は Parse で `42P18`）。SET 右辺の節末は深さ 0 の `WHERE`／`RETURNING`／`USING ...`。
//! 8. `INSERT ... ON CONFLICT ... DO UPDATE SET <列> = <同じ列> + $n`（括弧深さ 0 の形のみ。型は INSERT 対象表の
//!    代入先列から推論）。左右の列が異なる形・`$n + <列>`・`+ $n + 1`・`EXCLUDED.<列> + $n` は `42601`。
//! 9. `SELECT／UPDATE／DELETE ... WHERE <列> (< | > | <= | >= | <>) $n` と `<列> [NOT] BETWEEN $a AND $b`
//!    （集合演算を持たない文の `WHERE` 節内のみ。型は比較相手の列の型で、引けなければ `text`。両辺 `$n` は
//!    宣言型が無ければ `42P18`）。逆向き・片側だけが `$n` の `BETWEEN`・相手がリテラル／式の比較は `42601`。
//!    受理の判定は `noneq_leaf_at` に集約する（10・11 も同じ）。
//! 10. `<列> IS [NOT] DISTINCT FROM $n`（パターン 9 と同じ文種・領域・境界規則。左辺が列・右辺が `$n` 単独の形だけ。
//!     型は左辺の列の型で、Describe 用ダミーは列型に依らず束縛が通るよう `NULL`）。逆向き・両辺 `$n`・式の内側は `42601`。
//! 11. `<列> (~ | ~* | !~ | !~*) $n`（同上。パターンは常に文字列なので型は `text`。等価の葉ではないため序数に
//!     数えない）。逆向き・両辺 `$n`・式の内側（`lower(s) ~ $1`）・`$1::text` は `42601`。
//! 12. `WHERE (<c1>, ..., <ck>) (= | <> | < | <= | > | >=) (<d1>, ..., <dk>)` の成分のうち、成分全体が `$n`
//!     単独の位置（同上）。相手成分が裸の列ならその列の型、相手も `$n` なら宣言型が無ければ `42P18`。相手が
//!     リテラル・式・修飾列の位置、`$n` が式の内側の形は `42601`。判定は `row_compare_param_slots` に集約し、
//!     受理・推論・Describe 用ダミー置換（`row_compare_dummy_token`）が同じ表を参照する。展開で生成される
//!     比較葉は等価述語の序数に数えない。
//! 13. `WHERE (<c1>, ..., <ck>) [NOT] IN ((<d1>, ..., <dk>) [, ...])` の要素の成分のうち、成分全体が `$n` 単独で
//!     同じ位置の左辺成分が裸の列の位置（同上）。型は左辺の列の型。左辺成分の `$n`・リテラル／式／修飾列の
//!     左辺・行でない要素・サブクエリ形・スカラー `n IN ($1)` は `42601`。判定は `row_in_param_slots` に集約する。
//!
//! 14. 派生表を含む `SELECT` の `WHERE` の最上位の `AND` の要素 `<実表の列> = $n`・`<列> LIKE $n`（`LIKE` の型は常に `text`）。
//!     位置の範囲と判定は [`derived_join_param_layout`] に集約する。
//!
//! `LIMIT $n`・`USING MODE $n`・`HINT ORDER($n, ...)`・`SET search_mode = $n`・`ON CONFLICT ... DO UPDATE SET a = $n`
//! （加算形はパターン 8）・hybrid 関数引数（`HYBRID_RRF(col, $n, ...)`）・パターン 9 以外の非等価比較は
//! スコープ外として `42601` で拒否する。
//!
//! ## 値の形式
//!
//! 置換トークンは `$n` の推論型（[`PreparedParamType`]）から導く [`ParamLiteralKind`] で決まり、字句解析器が
//! 同じ値をリテラルで書いた SQL から生成するトークン列と同一になるよう組み立てる（リテラル同値性を保証する）。
//! - `String`（既定）: 常に 1 個の [`Token::StringLiteral`]。
//! - `Integer`（`id`・`INTEGER`・`BIGINT` 列）: 値が `-?[0-9]+` に一致するとき [`Token::Number`]（負値は
//!   `Punct('-')` + `Number`）。それ以外（`+` 符号・空白・小数・指数）は `22P02`。
//! - `Float`（`REAL`・`DOUBLE` 列）: 値が字句解析器の数値トークン 1 個（符号なし）に完全一致するとき
//!   [`Token::Number`]。それ以外（`+` 符号・空白・`NaN`・`Infinity` 等）は `22P02`。`NUMERIC`・`DATE`・
//!   `TIMESTAMP`・`UUID`・`BYTEA` はリテラル形が文字列のため `String` 種別のまま列型別束縛へ委ねる。
//! - `Boolean`（`BOOLEAN` 列）: PostgreSQL の真偽値入力表記（`t`/`true`/`yes`/`on`/`1` 等。大文字小文字無視・
//!   前後空白許容）を正規形 `Ident("true"/"false")` へ。それ以外は `22P02`。
//!
//! 不正値のエラーメッセージには値本文を含めない（番号と期待型のみ）。

use std::collections::{HashMap, HashSet};

use crate::sql::allowlist::SqlSurfaceError;
use crate::sql::lexer::{self, Keyword, Token};

/// 1 文で許容するパラメータ番号の上限（実装既定値）。wire 層（Parse の宣言型
/// 件数・Bind の値件数）もこの定数を単一情報源として参照する。
pub const MAX_PARAMS: u16 = 64;

/// `WHERE` 節（パターン 4）の境界を判定するための、句の開始を示す文脈識別子
/// （字句解析段階ではキーワード化されていない語。大文字小文字を無視して照合）。
const WHERE_CLAUSE_BOUNDARY_IDENTS: [&str; 5] = ["GROUP", "HAVING", "RETURNING", "USING", "ON"];

/// `INSERT` の `VALUES` 節（パターン 5）の終端を示す文脈識別子。
const VALUES_CLAUSE_BOUNDARY_IDENTS: [&str; 2] = ["ON", "USING"];

fn ident_eq_ignore_case(token: Option<&Token>, word: &str) -> bool {
    matches!(token, Some(Token::Ident(name)) if name.eq_ignore_ascii_case(word))
}

/// `token` が比較演算子（`=`／`>`／`<`／`<=`／`>=`／`<=>`）かどうか。
///
/// `GROUP`/`HAVING`/`RETURNING`/`USING`/`ON`/`USING`（`VALUES` 節側の `ON`）は
/// `sql::lexer::keyword_from_str` が意図的にキーワード化していない語であり
/// （`catalog::validate_identifier` がこれらを正当な列名として許可しているため）、
/// `WHERE col = $n` の `col` にこれらの語がそのまま使われた場合、直後の演算子を
/// 見ずに文字列一致だけで句境界と誤判定すると `WHERE using = $1` のような
/// 正当なクエリを構造的に拒否してしまう。実際の
/// `GROUP BY`／`HAVING <cond>`／`RETURNING <cols>`／`USING OPERATION_ID|PLAN`／
/// `ON CONFLICT` はいずれも比較演算子を直後に伴わないため、直後が比較演算子の
/// ときに限り「列名としての出現」とみなして境界判定から除外する。
///
/// この判定だけでは UDF 呼び出しの関数名として使われた場合（直後が `(`）を
/// 見逃す。UDF 呼び出しの直後は比較演算子でも `(` を
/// 伴わない列参照でもないため、`is_where_clause_boundary`／`values_region_end`
/// 側で句ごとの具体的な字句形（[`is_where_clause_boundary`] 参照）を追加検査し、
/// `(` が続く出現を関数呼び出しとして境界から除外する。
fn is_comparison_operator(token: Option<&Token>) -> bool {
    matches!(
        token,
        Some(Token::Punct('=') | Token::Punct('>') | Token::Punct('<'))
            | Some(Token::Le)
            | Some(Token::Ge)
            | Some(Token::DistanceOp(_))
    )
}

/// `tokens[idx]`（[`WHERE_CLAUSE_BOUNDARY_IDENTS`] のいずれかに一致する
/// `Ident`）が、実際に `sql::allowlist::Parser` の受理する句形を開始している
/// かどうかを判定する。
///
/// `is_comparison_operator` による「直後が比較演算子でなければ境界」という
/// 判定だけでは、これらの語を関数名とする UDF 呼び出し（`sql::udf_call`・
/// `catalog::validate_identifier` がこれらを正当な UDF 名としても許可して
/// いる）を区別できない。UDF 呼び出しは直後が `(` になり比較演算子ではない
/// ため、例えば `WHERE using(body) = 'x' AND lang = $1` の `using` が
/// `WHERE` 領域を誤って終端し、本来許可される `lang = $1` まで `42601` で
/// 拒否されてしまう。
///
/// ここでは各句を実際に受理する `Parser` の構造（`parse_group_by_clause`・
/// `parse_having`・`parse_returning_clause`・`parse_operation_id_clause`・
/// `parse_on_conflict_clause` 各コメント参照）に対応する最小限の字句形のみを
/// 「本物の句」として認め、それ以外（UDF 呼び出し・比較演算子を伴う列参照）は
/// 境界とみなさない。安全側に倒す設計のため、この判定を追加しても許可されて
/// いなかった位置の `$n` が新たに通ることはない（既存の `is_where_equality`
/// 等の受理条件は無変更）。
fn is_where_clause_boundary(tokens: &[Token], idx: usize, in_where_region: bool) -> bool {
    let next1 = tokens.get(idx + 1);
    let next2 = tokens.get(idx + 2);
    let Some(Token::Ident(name)) = tokens.get(idx) else {
        return false;
    };
    match name.to_ascii_uppercase().as_str() {
        // `GROUP BY <column>`（`Parser::parse_group_by_clause`）。UDF 呼び出し
        // `group(...)` は直後が `(` になり `BY` に一致しない。`BY` は
        // `sql::lexer::keyword_from_str` がキーワード化する語であり、字句解析後は
        // `Token::Ident("BY")` ではなく `Token::Keyword(Keyword::By)` として現れる
        // （`Parser::parse_group_by_clause` も `expect_keyword(Keyword::By)` で照合
        // する）。`Ident` として照合すると本物の `GROUP BY` を句境界と認識できず、
        // `WHERE` 領域が `GROUP BY` 以降まで延びて範囲外の `<col> = $n` を
        // パターン 4 として誤受理してしまう。
        "GROUP" => matches!(next1, Some(Token::Keyword(crate::sql::lexer::Keyword::By))),
        // `HAVING <ident> <cmp> ...`（`Parser::parse_having`）。UDF 呼び出し
        // `having(...)` は直後が `(` になり `Ident` に一致しない。
        "HAVING" => {
            matches!(next1, Some(Token::Ident(_) | Token::QuotedNull(_)))
                && is_comparison_operator(next2)
        }
        // `RETURNING <投影>`（`Parser::parse_returning_clause`。`*` または
        // 列名の列挙のみを受理し関数呼び出し項目は拒否する）。UDF 呼び出し
        // `returning(...)` は直後が `(` になり、列名としての比較
        // `returning = $1` は直後が `=` になるため、いずれも一致しない。
        // 列名 `returning` の `[NOT] BETWEEN` 比較（`WHERE returning BETWEEN $1 AND $2`。
        // リテラル BETWEEN は構文段が受理する）は RETURNING 句ではなく WHERE の述語とする。
        // この除外は WHERE 領域（`in_where_region`）の境界判定に限る。
        // `SET`／`ON CONFLICT DO UPDATE SET` 領域では `SET c = $1 RETURNING between` の
        // `RETURNING` が実句であるため除外しない。
        "RETURNING" => {
            matches!(
                next1,
                Some(Token::Ident(_) | Token::QuotedNull(_) | Token::Punct('*'))
            ) && !(in_where_region
                && (ident_eq_ignore_case(next1, "BETWEEN")
                    || (ident_eq_ignore_case(next1, "NOT")
                        && ident_eq_ignore_case(next2, "BETWEEN"))))
        }
        // `USING OPERATION_ID $n` / `USING PLAN(...)`（`Parser` がこの 2 語の
        // みを文脈的キーワードとして照合する）。UDF 呼び出し `using(...)` は
        // 直後が `(` になり `OPERATION_ID`／`PLAN` に一致しない。
        "USING" => {
            ident_eq_ignore_case(next1, "OPERATION_ID") || ident_eq_ignore_case(next1, "PLAN")
        }
        // `ON CONFLICT ...`（INSERT 専用。`WHERE` を持つ文には現れないが、
        // 定数配列を [`VALUES_CLAUSE_BOUNDARY_IDENTS`] と共有する構成に
        // 合わせ安全側の判定を残す）。
        "ON" => ident_eq_ignore_case(next1, "CONFLICT"),
        _ => false,
    }
}

/// 先頭の `EXPLAIN` を 1 トークン剥がした本文（Issue #3297）。結合 DML の判定
/// （`looks_like_update_from`／`looks_like_delete_using` は先頭が UPDATE／DELETE を要求する）用。
fn strip_explain(tokens: &[Token]) -> &[Token] {
    match tokens.first() {
        Some(Token::Ident(w)) if w.eq_ignore_ascii_case("EXPLAIN") => {
            tokens.get(1..).unwrap_or(&[])
        }
        _ => tokens,
    }
}

/// `UPDATE ... FROM`／`DELETE ... USING`（`EXPLAIN` 前置を含む）か（Issue #3297）。位置規則が
/// 結合 DML にだけ修飾付き列（`s.k = $1`）を認めるための判定。
pub(crate) fn is_joined_dml(tokens: &[Token]) -> bool {
    let tokens = &*super::lexer::time_words_as_names(tokens);
    let body = strip_explain(tokens);
    crate::sql::allowlist::looks_like_update_from(body)
        || crate::sql::allowlist::looks_like_delete_using(body)
}

/// 結合 DML の Describe 用ダミーフラグの全体（Issue #3297）。`UPDATE ... FROM` は
/// 「SET の代入ごと（宣言順。`<列> = $n` で `$n` の置換種別が String なら真）」に続けて
/// 「WHERE の連言分ごと」（[`joined_where_conjunct_flags`]）を並べる。`DELETE ... USING` は WHERE 分だけ。
/// 消費側（`core::dml_from_exec`）が代入数で前後を分け、個数が合わなければ全て検証側へ倒す。
pub(crate) fn joined_dml_dummy_flags(tokens: &[Token], kinds: &[ParamLiteralKind]) -> Vec<bool> {
    let tokens = &*super::lexer::time_words_as_names(tokens);
    let body = strip_explain(tokens);
    let mut flags = Vec::new();
    if crate::sql::allowlist::looks_like_update_from(body) {
        if let Some((set_idx, end)) = set_region(body) {
            let region = body
                .get(set_idx.saturating_add(1)..end.min(body.len()))
                .unwrap_or(&[]);
            let mut depth: usize = 0;
            let mut seg_start = 0usize;
            let finish = |seg: &[Token], flags: &mut Vec<bool>| {
                // 行値代入 `(a, b) = (...)` は構文解析後に左辺の列ごとの代入へ展開される。
                // 代入数と揃えるため左辺の列数ぶんの偽フラグを積む（`$n` 由来のダミー検証省略の対象外）。
                if matches!(seg.first(), Some(Token::Punct('('))) {
                    let mut d: usize = 0;
                    let mut cols: usize = 1;
                    let mut close = None;
                    for (i, t) in seg.iter().enumerate() {
                        match t {
                            Token::Punct('(') => d = d.saturating_add(1),
                            Token::Punct(')') => {
                                d = d.saturating_sub(1);
                                if d == 0 {
                                    close = Some(i);
                                    break;
                                }
                            }
                            Token::Punct(',') if d == 1 => cols = cols.saturating_add(1),
                            _ => {}
                        }
                    }
                    // 右辺が `( <式>, ... )` で要素数が左辺の列数と一致するとき、要素ごとに
                    // 「単独の `$n`（置換種別が String）か」を積む。それ以外は全て検証側（偽）。
                    let elems: Option<Vec<bool>> = close.and_then(|c| {
                        let rest = seg.get(c.saturating_add(1)..)?;
                        // 右辺は `( ... )` か `ROW( ... )`（`set_row_value_slots` と同じく ROW は任意）。
                        let (Token::Punct('='), after_eq) = (rest.first()?, rest.get(1..)?) else {
                            return None;
                        };
                        let after_row = if ident_eq_ignore_case(after_eq.first(), "ROW") {
                            after_eq.get(1..)?
                        } else {
                            after_eq
                        };
                        let (Token::Punct('('), inner) = (after_row.first()?, after_row.get(1..)?)
                        else {
                            return None;
                        };
                        let inner = inner.strip_suffix(&[Token::Punct(')')])?;
                        let mut out = Vec::new();
                        let mut dd: usize = 0;
                        let mut st = 0usize;
                        let one = |e: &[Token]| {
                            matches!(e, [Token::Param(n)] if kind_of(kinds, *n) == ParamLiteralKind::String)
                        };
                        for (i, t) in inner.iter().enumerate() {
                            match t {
                                Token::Punct('(') | Token::Punct('[') => dd = dd.saturating_add(1),
                                Token::Punct(')') | Token::Punct(']') => dd = dd.saturating_sub(1),
                                Token::Punct(',') if dd == 0 => {
                                    out.push(one(inner.get(st..i)?));
                                    st = i.saturating_add(1);
                                }
                                _ => {}
                            }
                        }
                        out.push(one(inner.get(st..)?));
                        (out.len() == cols).then_some(out)
                    });
                    match elems {
                        Some(v) => flags.extend(v),
                        None => flags.extend(std::iter::repeat_n(false, cols)),
                    }
                    return;
                }
                // 右辺は素の `$n` に加え、括弧で包んだ `($n)`（何重でも）も単独の `$n` とみなす。
                let mut rhs = seg.get(2..).unwrap_or(&[]);
                while let Some(inner) = rhs
                    .strip_prefix(&[Token::Punct('(')])
                    .and_then(|r| r.strip_suffix(&[Token::Punct(')')]))
                {
                    rhs = inner;
                }
                flags.push(matches!(
                    (seg.get(..2), rhs),
                    (
                        Some([Token::Ident(_) | Token::QuotedNull(_), Token::Punct('=')]),
                        [Token::Param(n)],
                    ) if kind_of(kinds, *n) == ParamLiteralKind::String
                ));
            };
            for (i, t) in region.iter().enumerate() {
                match t {
                    Token::Punct('(') | Token::Punct('[') => depth = depth.saturating_add(1),
                    Token::Punct(')') | Token::Punct(']') => depth = depth.saturating_sub(1),
                    Token::Punct(',') if depth == 0 => {
                        finish(region.get(seg_start..i).unwrap_or(&[]), &mut flags);
                        seg_start = i.saturating_add(1);
                    }
                    _ => {}
                }
            }
            finish(region.get(seg_start..).unwrap_or(&[]), &mut flags);
        }
    }
    flags.extend(joined_where_conjunct_flags(tokens, kinds));
    flags
}

/// 結合 DML の WHERE の連言分（深さ 0 の `AND` 区切り）ごとの Describe 用ダミーフラグ（Issue #3297）。
/// 連言分が `<列|修飾列> = $n`（`$n` の置換種別が String）なら真。`sql::join::dml_plan` が対象側・
/// source 側の述語列へ振り分け、`$n` 由来のダミー値に限って DATE・UUID・ENUM 等の値検証を省く。
/// 位置規則（[`validate_param_positions`]）が `OR`・括弧内の `$n` を拒否するため、`$n` を含む WHERE は
/// この単純な連言だけになる。`BETWEEN … AND …` 等で連言分の数が構文解析後と食い違う場合は、
/// 呼び出し側が個数の不一致を検知してフラグを使わない（全て検証側。fail-closed）。
pub(crate) fn joined_where_conjunct_flags(
    tokens: &[Token],
    kinds: &[ParamLiteralKind],
) -> Vec<bool> {
    let tokens = &*super::lexer::time_words_as_names(tokens);
    let Some((start, end)) = where_region(tokens) else {
        return Vec::new();
    };
    let mut region = tokens.get(start.saturating_add(1)..end).unwrap_or(&[]);
    // `where_region` は末尾の `;` を領域に含めるため、最後の連言分の形判定の前に除く。
    while let Some(rest) = region.strip_suffix(&[Token::Punct(';')]) {
        region = rest;
    }
    let mut flags = Vec::new();
    push_conjunct_flags(region, kinds, &mut flags, 0);
    flags
}

/// 連言分フラグ算出で括弧を外して再帰する最大段数（WHERE の式深さ上限と同じ値）。
const MAX_PAREN_FLATTEN_DEPTH: usize = crate::sql::udf_call::MAX_EXPR_DEPTH;

/// [`joined_where_conjunct_flags`] の本体。深さ 0 の `AND` で分割し、全体が 1 組の括弧で包まれた
/// 連言分は `sql::join::plan::flatten_conjuncts` と同じく括弧内を再帰的に平坦化する（個数を AST と揃える）。
/// 括弧内に深さ 0 の `OR` がある連言分は AST でも 1 葉なので偽フラグ 1 個とする。
///
/// 本関数は構文解析（既存の WHERE 深さ上限）より前に走るため、括弧の入れ子は `nest` で
/// [`MAX_PAREN_FLATTEN_DEPTH`] までしか辿らない。超えた連言分は偽フラグ 1 個で打ち切る
/// （AST の連言分数と食い違い、`split_where` が全フラグを検証側へ倒す。fail-closed）。
/// 過剰な入れ子そのものは、この後の構文解析が `54000` で拒否する（スタック枯渇の防止）。
fn push_conjunct_flags(
    region: &[Token],
    kinds: &[ParamLiteralKind],
    flags: &mut Vec<bool>,
    nest: usize,
) {
    let mut depth: usize = 0;
    let mut seg_start = 0usize;
    let finish = |seg: &[Token], flags: &mut Vec<bool>| {
        if let Some(inner) = strip_outer_parens(seg) {
            if nest >= MAX_PAREN_FLATTEN_DEPTH || has_top_level_or(inner) {
                flags.push(false);
            } else {
                push_conjunct_flags(inner, kinds, flags, nest.saturating_add(1));
            }
            return;
        }
        flags.push(matches!(
            seg,
            [
                Token::Ident(_) | Token::QuotedNull(_) | Token::QualifiedIdent { .. },
                Token::Punct('='),
                Token::Param(n),
            ] if kind_of(kinds, *n) == ParamLiteralKind::String
        ));
    };
    for (i, t) in region.iter().enumerate() {
        match t {
            Token::Punct('(') => depth = depth.saturating_add(1),
            Token::Punct(')') => depth = depth.saturating_sub(1),
            Token::Keyword(lexer::Keyword::And) if depth == 0 => {
                finish(region.get(seg_start..i).unwrap_or(&[]), flags);
                seg_start = i.saturating_add(1);
            }
            _ => {}
        }
    }
    finish(region.get(seg_start..).unwrap_or(&[]), flags);
}

/// 先頭の `(` と末尾の `)` が互いに対応する（全体を 1 組の括弧が包む）とき、その内側を返す。
fn strip_outer_parens(seg: &[Token]) -> Option<&[Token]> {
    let inner = seg
        .strip_prefix(&[Token::Punct('(')])?
        .strip_suffix(&[Token::Punct(')')])?;
    let mut depth: usize = 0;
    for t in inner {
        match t {
            Token::Punct('(') => depth = depth.saturating_add(1),
            Token::Punct(')') => depth = depth.checked_sub(1)?,
            _ => {}
        }
    }
    (depth == 0).then_some(inner)
}

/// 括弧の外側（深さ 0）に `OR` 語があるか。
fn has_top_level_or(seg: &[Token]) -> bool {
    let mut depth: usize = 0;
    seg.iter().any(|t| match t {
        Token::Punct('(') => {
            depth = depth.saturating_add(1);
            false
        }
        Token::Punct(')') => {
            depth = depth.saturating_sub(1);
            false
        }
        Token::Ident(s) => depth == 0 && s.eq_ignore_ascii_case("or"),
        _ => false,
    })
}

/// 結合 DML の関係一覧 `(公開名, 表名)`（先頭が書き込み先、続いて FROM／USING の表。Issue #3297）。
/// `$n` の型推論が WHERE の修飾子から表を引くためのトークン走査で、`EXPLAIN` 前置は剥がす。
/// 解釈できない形（スキーマ修飾・派生表・JOIN 等）に当たったらそこまでで打ち切るか `None`
/// を返し、呼び出し側は型を決められない `Text` へ倒す（束縛段が `42703`／`42702`／`42P01` を返す。
/// 存在を観測させない）。個数は `MAX_TABLE_REFS` で頭打ち。
pub(crate) fn joined_dml_relations(tokens: &[Token]) -> Option<Vec<(String, String)>> {
    let tokens = &*super::lexer::time_words_as_names(tokens);
    use crate::sql::allowlist::is_dml_target_reserved_word as reserved;
    let body = strip_explain(tokens);
    let name_of = |t: Option<&Token>| match t {
        Some(Token::Ident(n) | Token::QuotedNull(n)) => Some(n.clone()),
        _ => None,
    };
    // `[AS] <別名>` を読み、次の添字と別名を返す。
    let alias_at = |idx: usize| -> (usize, Option<String>) {
        if ident_eq_ignore_case(body.get(idx), "AS") {
            return match name_of(body.get(idx + 1)) {
                Some(a) => (idx + 2, Some(a)),
                None => (idx + 1, None),
            };
        }
        match body.get(idx) {
            Some(Token::Ident(a)) if !reserved(a) && !a.eq_ignore_ascii_case("USING") => {
                (idx + 1, Some(a.clone()))
            }
            Some(Token::QuotedNull(a)) => (idx + 1, Some(a.clone())),
            _ => (idx, None),
        }
    };
    let (target_idx, list_start) = if crate::sql::allowlist::looks_like_update_from(body) {
        let mut depth: usize = 0;
        let from = body.iter().enumerate().find_map(|(i, t)| match t {
            Token::Punct('(') => {
                depth = depth.saturating_add(1);
                None
            }
            Token::Punct(')') => {
                depth = depth.saturating_sub(1);
                None
            }
            Token::Keyword(lexer::Keyword::From)
                if depth == 0 && !crate::sql::allowlist::is_distinct_from_at(body, i) =>
            {
                Some(i)
            }
            _ => None,
        })?;
        (1usize, from.checked_add(1)?)
    } else if crate::sql::allowlist::looks_like_delete_using(body) {
        let mut depth: usize = 0;
        let using = body.iter().enumerate().skip(3).find_map(|(i, t)| match t {
            Token::Punct('(') => {
                depth = depth.saturating_add(1);
                None
            }
            Token::Punct(')') => {
                depth = depth.saturating_sub(1);
                None
            }
            Token::Ident(w)
                if depth == 0
                    && w.eq_ignore_ascii_case("USING")
                    && !ident_eq_ignore_case(body.get(i + 1), "OPERATION_ID") =>
            {
                Some(i)
            }
            _ => None,
        })?;
        (2usize, using.checked_add(1)?)
    } else {
        return None;
    };
    let mut rels: Vec<(String, String)> = Vec::new();
    let target = name_of(body.get(target_idx))?;
    let (_, alias) = alias_at(target_idx + 1);
    rels.push((alias.unwrap_or_else(|| target.clone()), target));
    let mut i = list_start;
    while rels.len() < crate::sql::relation::MAX_TABLE_REFS {
        let Some(table) = name_of(body.get(i)) else {
            break;
        };
        let (next, alias) = alias_at(i + 1);
        rels.push((alias.unwrap_or_else(|| table.clone()), table));
        // 次の関係の開始位置（`,` または `JOIN` の直後）を探す。`INNER`／`LEFT` 等の修飾や `ON` 条件は
        // トップレベルで読み飛ばし、`WHERE` 等の句境界か末尾に達したら打ち切る（JOIN 連鎖の後続表も型推論の対象）。
        let mut depth: usize = 0;
        let mut j = next;
        let mut found = None;
        while let Some(t) = body.get(j) {
            match t {
                Token::Punct('(') => depth = depth.saturating_add(1),
                Token::Punct(')') => depth = depth.saturating_sub(1),
                Token::Punct(',') if depth == 0 => {
                    found = j.checked_add(1);
                    break;
                }
                Token::Ident(w) if depth == 0 && w.eq_ignore_ascii_case("JOIN") => {
                    found = j.checked_add(1);
                    break;
                }
                Token::Keyword(lexer::Keyword::Where) if depth == 0 => break,
                Token::Ident(w)
                    if depth == 0
                        && ["RETURNING", "ORDER", "LIMIT", "OPERATION_ID"]
                            .iter()
                            .any(|k| w.eq_ignore_ascii_case(k)) =>
                {
                    break;
                }
                _ => {}
            }
            j += 1;
        }
        match found {
            Some(n) => i = n,
            None => break,
        }
    }
    Some(rels)
}

/// `tokens` 中のトップレベル `WHERE`（パターン 4）の受理範囲 `(start, end)` を
/// 判定する単一情報源。`start` は `WHERE` キーワード自身の添字、`end` は
/// 後続句の境界（`ORDER`／`LIMIT`／[`is_where_clause_boundary`] が認める
/// 実句境界）の添字（無ければ `tokens.len()`）。`WHERE` を含まない文は
/// `None`。[`validate_param_positions`]・[`where_equality_literal_is_param`]
/// の双方がこの 1 箇所を参照することで、境界判定がずれる余地をなくす。
fn where_region(tokens: &[Token]) -> Option<(usize, usize)> {
    // `INSERT ... ON CONFLICT ... DO UPDATE SET ... WHERE <条件>`（SQL-49 (3)、Issue #1740）の
    // `WHERE` は、条件が `EXCLUDED.<列>`・修飾列を取り得て、束縛側（`sql::upsert_where`）が
    // 等値リテラルの通し番号を持たないため、パターン 4 の対象にしない（序数のずれによる
    // 黙った誤解釈を作らず、`$n` は `42601` で fail-closed に拒否される）。
    // 集計の `FILTER (WHERE ...)`（SQL-57・Issue #1806）の `WHERE` は文の `WHERE` ではない。
    // 領域開始に選ぶと等値リテラルの序数フラグがずれる（ENUM 語彙検証の省略可否を実リテラルへ
    // 誤適用する fail-open）ため、直前が `FILTER (` の `WHERE` は読み飛ばす。
    // FILTER 括弧内（部分クエリ内の `WHERE` を含む）は深さを数えて丸ごと読み飛ばす。
    let mut filter_depth: usize = 0;
    let start = tokens.iter().enumerate().position(|(i, t)| {
        if filter_depth > 0 {
            match t {
                Token::Punct('(') => filter_depth = filter_depth.saturating_add(1),
                Token::Punct(')') => filter_depth = filter_depth.saturating_sub(1),
                _ => {}
            }
            return false;
        }
        if matches!(t, Token::Punct('('))
            && i >= 1
            && matches!(tokens.get(i - 1), Some(Token::Ident(n)) if n.eq_ignore_ascii_case("FILTER"))
        {
            filter_depth = 1;
            return false;
        }
        matches!(t, Token::Keyword(crate::sql::lexer::Keyword::Where))
    })?;
    // `DO UPDATE SET` を含むだけの文では、その手前（`INSERT ... SELECT ... WHERE`）の
    // `WHERE` は従来どおりパターン 4 の対象とする。除外するのは `DO UPDATE SET` 領域より
    // 後ろにある `WHERE`（`DO UPDATE ... WHERE`）だけ。
    if upsert_set_region(tokens).is_some_and(|(set_start, _)| start >= set_start) {
        return None;
    }
    // 括弧の深さ。`RETURNING`・`ON` は SQL/JSON 問い合わせ関数（`JSON_VALUE(... RETURNING text
    // ON ERROR)` 等。Issue #2187）の句語としても括弧内に現れるため、本物の句境界（常に深さ 0）
    // だけを境界とする。他の境界語・`ORDER`／`LIMIT` の判定は従来どおり（サブクエリ内でも境界）。
    let mut depth: usize = 0;
    let end = tokens
        .iter()
        .enumerate()
        .skip(start + 1)
        .find_map(|(idx, t)| match t {
            Token::Punct('(' | '[') => {
                depth = depth.saturating_add(1);
                None
            }
            Token::Punct(')' | ']') => {
                depth = depth.saturating_sub(1);
                None
            }
            Token::Keyword(crate::sql::lexer::Keyword::Order)
            | Token::Keyword(crate::sql::lexer::Keyword::Limit) => Some(idx),
            Token::Ident(name)
                if depth > 0
                    && (name.eq_ignore_ascii_case("RETURNING")
                        || name.eq_ignore_ascii_case("ON")) =>
            {
                None
            }
            Token::Ident(name)
                if WHERE_CLAUSE_BOUNDARY_IDENTS
                    .iter()
                    .any(|b| name.eq_ignore_ascii_case(b))
                    // 列名としての出現（例: `WHERE using = $1`）・UDF 呼び出しの
                    // 関数名としての出現（例: `WHERE using(body) = 'x'`）はいずれも
                    // 境界とみなさない。実際に対応する句を開始している場合
                    // （`GROUP BY`・`HAVING <ident> <cmp>`・`RETURNING <col|*>`・
                    // `USING OPERATION_ID|PLAN`・`ON CONFLICT`）に限り境界とする
                    // （詳細は [`is_where_clause_boundary`]）。
                    && is_where_clause_boundary(tokens, idx, true) =>
            {
                Some(idx)
            }
            _ => None,
        })
        .unwrap_or(tokens.len());
    Some((start, end))
}

/// `tokens`（`$n` 置換前の元トークン列）の `WHERE` 節内に現れる等価述語（[`validate_param_positions`]
/// パターン 4。`Ident '=' (StringLiteral|Param)` の形で、`WherePredicate::Equality` へ束縛される）を
/// 出現順に走査し、右辺値が `$n`（`Token::Param`）由来かどうかを並べたベクタを返す。
///
/// [`crate::core::EngineCore::parse_sql_prepared`] が [`crate::core::PreparedSql`] へ結果を持たせ、
/// `sql::parser::bind_where_predicates` の `dummy_equality_flags` として「ダミー値へ置換された等価述語の値に
/// 限り ENUM 列の語彙照合を Describe 時点では省略してよい」ことの判定に使う。元の SQL テキストに実リテラルが
/// 書かれた位置まで省略すると、通常の Describe なら `22P02` で弾かれる語彙外 ENUM ラベルが Prepared Describe
/// だけ素通りするため、`$n` 由来の位置だけを `true` にする（[`order_by_distance_literal_is_param`] と同じ設計）。
///
/// `WherePredicate::Prefix`（`LIKE`）・`BoolEquality`・`BoolColumn` の右辺値は
/// `sql::params` が受理する `$n` 位置（パターン 4）の対象外（`Ident '=' $n`
/// の形にしかならない）であり、本関数の走査対象にもならない。
pub fn where_equality_literal_is_param(tokens: &[Token]) -> Vec<bool> {
    let tokens = &*super::lexer::time_words_as_names(tokens);
    where_equality_literal_is_param_typed(tokens, &[])
}

/// [`where_equality_literal_is_param`] の型付き版（Issue #1342）。`kinds`
/// （`$n` の置換リテラル種別。番号 1 始まりの `n` が `n - 1` 番目。範囲外は
/// `String` 扱い）が `String` 以外の `$n` は、置換後に `WherePredicate::Equality`
/// ではなく `Expression`（整数）／`BoolEquality`（真偽値）になり
/// `sql::parser::declarative_leaf_to_filter` の `equality_ordinal` に数えられない。
/// そのためフラグを積まずに読み飛ばし、序数が別の述語へずれて ENUM 語彙照合の
/// 省略が実リテラルに誤適用される事態を防ぐ。
pub(crate) fn where_equality_literal_is_param_typed(
    tokens: &[Token],
    kinds: &[ParamLiteralKind],
) -> Vec<bool> {
    let tokens = &*super::lexer::time_words_as_names(tokens);
    if !has_set_operator_branch(tokens) {
        return where_literal_flags_in_region(tokens, kinds);
    }
    // 集合演算: 枝ごとにフラグを求め、最長の枝の長さへ `false` で埋めて
    // 枝順に連結する。`set_op::describe_columns` が枝数で等分して各枝へ自分の区画だけを渡す
    // ため、枝をまたいだ序数のずれがなく、実リテラルの検証は維持されたままパラメータ由来の
    // 位置だけが省略される（埋め草の `false` は検証側＝fail-closed）。
    let mut per_branch: Vec<Vec<bool>> = Vec::new();
    let mut seg_start = 0usize;
    let in_cte_body = cte_body_mask(tokens);
    for (i, t) in tokens.iter().enumerate() {
        if matches!(t, Token::Ident(n) if super::allowlist::is_set_operator_ident(n))
            && !in_cte_body.get(i).copied().unwrap_or(false)
            && super::allowlist::set_operator_is_followed_by_branch(tokens, i)
        {
            per_branch.push(where_literal_flags_in_region(
                tokens.get(seg_start..i).unwrap_or(&[]),
                kinds,
            ));
            seg_start = i.saturating_add(1);
        }
    }
    per_branch.push(where_literal_flags_in_region(
        tokens.get(seg_start..).unwrap_or(&[]),
        kinds,
    ));
    let width = per_branch.iter().map(Vec::len).max().unwrap_or(0);
    per_branch
        .into_iter()
        .flat_map(|mut f| {
            f.resize(width, false);
            f
        })
        .collect()
}

/// `WITH` 句の CTE 本体（`name AS [MATERIALIZED] ( ... )` の括弧内）に含まれるトークンを
/// `true` にしたマスクを返す。CTE 本体内の `UNION` 等は `SetTree` の葉に
/// ならないため、ダミーフラグの枝分割から除外して `describe_columns` の葉数と区画数を揃える。
/// `WITH` で始まらない文は全要素 `false`。
fn cte_body_mask(tokens: &[Token]) -> Vec<bool> {
    let mut mask = vec![false; tokens.len()];
    if !matches!(tokens.first(), Some(Token::Ident(n)) if n.eq_ignore_ascii_case("WITH")) {
        return mask;
    }
    // 括弧ごとに「CTE 本体か」を積む。CTE 本体の内側は入れ子の括弧も含めて true。
    let mut stack: Vec<bool> = Vec::new();
    for (i, t) in tokens.iter().enumerate() {
        match t {
            Token::Punct('(') => {
                let prev_is = |k: usize, w: &str| {
                    i.checked_sub(k)
                        .and_then(|j| tokens.get(j))
                        .is_some_and(|p| matches!(p, Token::Ident(n) if n.eq_ignore_ascii_case(w)))
                };
                let opens_cte = prev_is(1, "AS")
                    || (prev_is(1, "MATERIALIZED") && (prev_is(2, "AS") || prev_is(2, "NOT")));
                let inside = stack.iter().any(|b| *b) || opens_cte;
                if let Some(m) = mask.get_mut(i) {
                    *m = inside;
                }
                stack.push(opens_cte);
            }
            Token::Punct(')') => {
                stack.pop();
                let inside = stack.iter().any(|b| *b);
                if let Some(m) = mask.get_mut(i) {
                    *m = inside;
                }
            }
            _ => {
                if let Some(m) = mask.get_mut(i) {
                    *m = stack.iter().any(|b| *b);
                }
            }
        }
    }
    mask
}

fn where_literal_flags_in_region(tokens: &[Token], kinds: &[ParamLiteralKind]) -> Vec<bool> {
    let Some((start, end)) = where_region(tokens) else {
        return Vec::new();
    };
    let mut flags = Vec::new();
    let mut i = start + 1;
    while i < end {
        if matches!(tokens.get(i), Some(Token::Ident(_) | Token::QuotedNull(_)))
            && matches!(tokens.get(i + 1), Some(Token::Punct('=')))
        {
            // Issue #1593: `col = '<lit>'::T` は構文段が構造葉（`Equality`）にせず式述語へ回す
            // ため、序数カウンタにも数えない（`allowlist::literal_followed_by_typecast`）。
            if super::allowlist::literal_followed_by_typecast(tokens, i + 2) {
                i += 3;
                continue;
            }
            match tokens.get(i + 2) {
                Some(Token::Param(n)) => {
                    if kind_of(kinds, *n) == ParamLiteralKind::String {
                        flags.push(true);
                    }
                    i += 3;
                    continue;
                }
                Some(Token::StringLiteral(_)) => {
                    flags.push(false);
                    i += 3;
                    continue;
                }
                _ => {}
            }
        }
        // `<col> <> '<lit>'`（`!=` は字句段で同形になる。Issue #1431）は構文段で
        // `Not(Equality)` になり `equality_ordinal` を進めるため、実リテラルの
        // フラグ `false` を積んで序数を揃える。`<> $n` は許可位置ではない
        // （`validate_param_positions` が拒否する）ので Param 側は数えない。
        if matches!(tokens.get(i), Some(Token::Ident(_) | Token::QuotedNull(_)))
            && matches!(tokens.get(i + 1), Some(Token::Punct('<')))
            && matches!(tokens.get(i + 2), Some(Token::Punct('>')))
            && matches!(tokens.get(i + 3), Some(Token::StringLiteral(_)))
            && !super::allowlist::literal_followed_by_typecast(tokens, i + 3)
        {
            flags.push(false);
            i += 4;
            continue;
        }
        // Issue #2430: `<col> (< > <= >= <>) (リテラル|$n)`・`<col> [NOT] BETWEEN ...` は構文段で
        // `Compare`／`Between`（`<>` は `Not(Equality)`）になり、束縛段が序数を 1 つ進める。
        // 実リテラルは `false`、String 種別の `$n` は `true`。非 String 種別の `$n` は
        // 数値・真偽値の式述語になり序数に数えない。
        if let Some(leaf) = noneq_leaf_at(tokens, i, start, end) {
            let is_dummy = |idx: usize| match tokens.get(idx) {
                Some(Token::StringLiteral(_)) => Some(false),
                Some(Token::Param(n)) if kind_of(kinds, *n) == ParamLiteralKind::String => {
                    Some(true)
                }
                _ => None,
            };
            // BETWEEN の BOOLEAN 境界は文字列リテラルへ置換される（置換側と一致させる）。
            let is_dummy_bound = |idx: usize| match tokens.get(idx) {
                Some(Token::Param(n)) if kind_of(kinds, *n) == ParamLiteralKind::Boolean => {
                    Some(true)
                }
                _ => is_dummy(idx),
            };
            match leaf.kind {
                NoneqLeafKind::Compare { rhs, .. } => {
                    if let Some(f) = is_dummy(rhs) {
                        flags.push(f);
                    }
                }
                NoneqLeafKind::Between { low, high, .. } => {
                    if let (Some(a), Some(b)) = (is_dummy_bound(low), is_dummy_bound(high)) {
                        // 片側だけが `$n` の形は `validate_param_positions` が拒否する。
                        flags.push(a && b);
                    }
                }
                // `IS [NOT] DISTINCT FROM` は等価の葉ではなく、`$n` は NULL ダミーへ置換される
                // ため序数に数えない（パターン 10）。
                // 正規表現マッチ（パターン 11）の `$n` も等価の葉ではないため数えない。
                NoneqLeafKind::ParamPair { .. }
                | NoneqLeafKind::DistinctFrom { .. }
                | NoneqLeafKind::Regex { .. } => {}
            }
            i = leaf.next;
            continue;
        }
        i += 1;
    }
    flags
}

/// パターン 9 の `$n` の分類（[`where_noneq_param_slots`] が返す）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum WhereParamShape {
    /// 比較相手の列（型の推論元）。
    Column(String),
    /// 両辺とも `$n` で型を決められない形（`$1 < $2`）。
    Indeterminate,
    /// 正規表現マッチのパターン（パターン 11）。左辺の列に依らず常に `text`。
    Text,
}

/// 非等価比較・`BETWEEN` の葉 1 件（[`noneq_leaf_at`] が返す。添字はトークン列上の位置）。
struct NoneqLeaf {
    kind: NoneqLeafKind,
    /// 葉の直後の添字（走査の再開位置。常に葉の先頭より大きい）。
    next: usize,
}

enum NoneqLeafKind {
    /// `<col> op <rhs>`（`rhs` は `$n` または文字列リテラル）。
    Compare { col: usize, rhs: usize },
    /// `<col> [NOT] BETWEEN <low> AND <high>`（各境界は `$n` または文字列リテラル）。
    Between { col: usize, low: usize, high: usize },
    /// `$lhs op $rhs`（両辺とも `$n`）。
    ParamPair { lhs: usize, rhs: usize },
    /// `<col> IS [NOT] DISTINCT FROM $n`（パターン 10。Issue #1783・SQL-54）。
    DistinctFrom { col: usize, rhs: usize },
    /// `<col> (~|~*|!~|!~*) $n`（パターン 11。Issue #1787・SQL-55）。
    Regex { col: usize, rhs: usize },
}

/// 葉の左端 `i` の直前が、単独の述語の始まりを示すトークンか
/// （`WHERE`・`AND`・`OR`・`NOT`・`(`）。`1 + col > $1` のような式の一部を葉と取り違えない。
fn is_noneq_left_boundary(tokens: &[Token], i: usize) -> bool {
    match i.checked_sub(1).and_then(|j| tokens.get(j)) {
        Some(Token::Keyword(
            crate::sql::lexer::Keyword::Where | crate::sql::lexer::Keyword::And,
        ))
        | Some(Token::Punct('(')) => true,
        Some(Token::Ident(w)) => w.eq_ignore_ascii_case("OR") || w.eq_ignore_ascii_case("NOT"),
        _ => false,
    }
}

/// 葉の直後 `idx` が、述語の終わりを示すか（`AND`・`OR`・`)`・`;`・領域の終端）。
/// `col > $1 + 1`・`col > $1::int` のような式の一部を葉と取り違えない。
fn is_noneq_right_boundary(tokens: &[Token], idx: usize, end: usize) -> bool {
    if idx >= end {
        return true;
    }
    match tokens.get(idx) {
        None
        | Some(Token::Punct(')' | ';'))
        | Some(Token::Keyword(crate::sql::lexer::Keyword::And)) => true,
        Some(Token::Ident(w)) => {
            w.eq_ignore_ascii_case("OR")
                // 集合演算の枝末（`... > 'x' UNION SELECT ...`）。`$n` の受理は集合演算文を
                // 別途拒否するため、ここは実リテラルのフラグを数えるためだけに効く。
                || (super::allowlist::is_set_operator_ident(w)
                    && super::allowlist::set_operator_is_followed_by_branch(tokens, idx))
        }
        _ => false,
    }
}

/// `idx` から続く `COLLATE <名前>` を読み飛ばした位置を返す（正規表現のパターン `$n` 専用。
/// 照合名の解決は構文段が担う）。
fn after_collate_clauses(tokens: &[Token], mut idx: usize) -> usize {
    while ident_eq_ignore_case(tokens.get(idx), "COLLATE")
        && matches!(
            tokens.get(idx + 1),
            Some(Token::Ident(_) | Token::QuotedCollationName(_))
        )
    {
        idx += 2;
    }
    idx
}

/// `tokens[i]` から始まる非等価の比較演算子（`<`・`>`・`<=`・`>=`・`<>`〔`!=` は字句段で同形〕）の
/// トークン数。`<=>`（距離演算子）は別トークンなので含まない。
fn noneq_op_len(tokens: &[Token], i: usize) -> Option<usize> {
    match tokens.get(i) {
        Some(Token::Punct('<')) if matches!(tokens.get(i + 1), Some(Token::Punct('>'))) => Some(2),
        Some(Token::Punct('<' | '>') | Token::Le | Token::Ge) => Some(1),
        _ => None,
    }
}

fn is_noneq_operand(token: Option<&Token>) -> bool {
    matches!(token, Some(Token::Param(_) | Token::StringLiteral(_)))
}

/// パターン 9 の構造判定の単一情報源（Issue #2430・SQL-78。境界判定がずれないよう、
/// 受理（[`validate_param_positions`]）・分類（[`infer_param_positions`]）・
/// Describe 用ダミーフラグ（[`where_equality_literal_is_param_typed`]）の 3 箇所がここを参照する）。
/// `tokens[i]` が `WHERE` 領域 `(start, end)` 内の葉の左端なら、その葉を返す。表・列の存在は見ない。
/// 構文段（`sql::allowlist::Parser`）が `Compare`／`Between` へ束縛する形と同じ範囲だけを葉とする
/// （右辺が文字列リテラルまたは `$n`。数値リテラルは式述語になるため対象外）。
fn noneq_leaf_at(tokens: &[Token], i: usize, start: usize, end: usize) -> Option<NoneqLeaf> {
    if i <= start || i >= end || !is_noneq_left_boundary(tokens, i) {
        return None;
    }
    match tokens.get(i)? {
        Token::Ident(_) | Token::QuotedNull(_) => {
            if let Some(op_len) = noneq_op_len(tokens, i + 1) {
                let rhs = i + 1 + op_len;
                return (is_noneq_operand(tokens.get(rhs))
                    && is_noneq_right_boundary(tokens, rhs + 1, end))
                .then_some(NoneqLeaf {
                    kind: NoneqLeafKind::Compare { col: i, rhs },
                    next: rhs + 1,
                });
            }
            // パターン 11: `<col> (~|~*|!~|!~*) $n`（右辺は `$n` 単独で直後が右境界）。
            if matches!(
                tokens.get(i + 1),
                Some(
                    Token::RegexMatch
                        | Token::RegexMatchCi
                        | Token::RegexNotMatch
                        | Token::RegexNotMatchCi
                )
            ) {
                let rhs = i + 2;
                let next = after_collate_clauses(tokens, rhs + 1);
                return (matches!(tokens.get(rhs), Some(Token::Param(_)))
                    && is_noneq_right_boundary(tokens, next, end))
                .then_some(NoneqLeaf {
                    kind: NoneqLeafKind::Regex { col: i, rhs },
                    next,
                });
            }
            // パターン 10: `<col> IS [NOT] DISTINCT FROM $n`（右辺は `$n` 単独で直後が右境界）。
            if ident_eq_ignore_case(tokens.get(i + 1), "IS") {
                let mut d = i + 2;
                if ident_eq_ignore_case(tokens.get(d), "NOT") {
                    d += 1;
                }
                if !(ident_eq_ignore_case(tokens.get(d), "DISTINCT")
                    && matches!(
                        tokens.get(d + 1),
                        Some(Token::Keyword(crate::sql::lexer::Keyword::From))
                    ))
                {
                    return None;
                }
                let rhs = d + 2;
                return (matches!(tokens.get(rhs), Some(Token::Param(_)))
                    && is_noneq_right_boundary(tokens, rhs + 1, end))
                .then_some(NoneqLeaf {
                    kind: NoneqLeafKind::DistinctFrom { col: i, rhs },
                    next: rhs + 1,
                });
            }
            let mut k = i + 1;
            if ident_eq_ignore_case(tokens.get(k), "NOT") {
                k += 1;
            }
            if !ident_eq_ignore_case(tokens.get(k), "BETWEEN") {
                return None;
            }
            let (low, high) = (k + 1, k + 3);
            (is_noneq_operand(tokens.get(low))
                && matches!(
                    tokens.get(k + 2),
                    Some(Token::Keyword(crate::sql::lexer::Keyword::And))
                )
                && is_noneq_operand(tokens.get(high))
                && is_noneq_right_boundary(tokens, high + 1, end))
            .then_some(NoneqLeaf {
                kind: NoneqLeafKind::Between { col: i, low, high },
                next: high + 1,
            })
        }
        Token::Param(_) => {
            let op_len = noneq_op_len(tokens, i + 1)?;
            let rhs = i + 1 + op_len;
            (matches!(tokens.get(rhs), Some(Token::Param(_)))
                && is_noneq_right_boundary(tokens, rhs + 1, end))
            .then_some(NoneqLeaf {
                kind: NoneqLeafKind::ParamPair { lhs: i, rhs },
                next: rhs + 1,
            })
        }
        _ => None,
    }
}

/// `[start, end)` 内の `(` ごとに対応する `)` の添字を、スタック 1 回の走査で求める
/// （戻り値は `tokens` 添字で引く表。対応が無い `(` は `None`）。左境界を満たす `(` ごとに
/// 再走査しないため、入れ子が深くても全体で線形時間になる。
fn matching_closes(tokens: &[Token], start: usize, end: usize) -> Vec<Option<usize>> {
    let end = end.min(tokens.len());
    let mut closes: Vec<Option<usize>> = vec![None; end];
    let mut stack: Vec<usize> = Vec::new();
    for j in start..end {
        match tokens.get(j) {
            Some(Token::Punct('(')) => stack.push(j),
            Some(Token::Punct(')')) => {
                if let Some(open) = stack.pop() {
                    if let Some(slot) = closes.get_mut(open) {
                        *slot = Some(j);
                    }
                }
            }
            _ => {}
        }
    }
    closes
}

/// 行の 1 辺 `( e1 , ... , en )`（`open` が `(`、`close` が対応する `)`）を、括弧深さ 1・角括弧深さ 0 の
/// `,` で区切った成分の `(開始, 終了)` 範囲（終了は排他）に分ける。成分数が
/// [`crate::sql::allowlist::MAX_ROW_COMPARE_COMPONENTS`] を超える・空の成分がある場合は `None`
/// （構文段が `54000`／`42601` で拒否する形のため、ここでは登録しない）。
fn row_components(tokens: &[Token], open: usize, close: usize) -> Option<Vec<(usize, usize)>> {
    let mut out: Vec<(usize, usize)> = Vec::new();
    let (mut depth, mut bracket) = (0usize, 0usize);
    let mut from = open + 1;
    for j in open..=close {
        match tokens.get(j)? {
            Token::Punct('(') => depth += 1,
            Token::Punct(')') => depth = depth.saturating_sub(1),
            Token::Punct('[') => bracket += 1,
            Token::Punct(']') => bracket = bracket.saturating_sub(1),
            Token::Punct(',') if depth == 1 && bracket == 0 => {
                if from >= j || out.len() >= crate::sql::allowlist::MAX_ROW_COMPARE_COMPONENTS {
                    return None;
                }
                out.push((from, j));
                from = j + 1;
            }
            _ => {}
        }
    }
    if from >= close || out.len() >= crate::sql::allowlist::MAX_ROW_COMPARE_COMPONENTS {
        return None;
    }
    out.push((from, close));
    Some(out)
}

/// パターン 12 の構造判定の単一情報源（Issue #3257・SQL-9・WIRE-12 のポインタ）。
/// `WHERE` 領域 `(start, end)` 内の行値比較 `( C1 , ... , Ck ) op ( D1 , ... , Dk )`
/// （左 `(` の直前が [`is_noneq_left_boundary`]、右 `)` の直後が [`is_noneq_right_boundary`]、
/// `op` は `= <> < <= > >=`、`2 <= k <= MAX_ROW_COMPARE_COMPONENTS`・左右同数）の成分のうち、
/// 成分全体が `$n` 単独の位置だけを返す（トークン添字 → 分類）。分類は同じ位置の相手成分で決まる。
/// - 裸の列（`true`／`false`／`null` を除く）: [`WhereParamShape::Column`]。
/// - 単独の `$m`: [`WhereParamShape::Indeterminate`]。
/// - それ以外（リテラル・式・修飾列。`$n` が式の内側の場合も含む）は登録せず、呼び出し側の
///   既存経路で `42601` になる（fail-closed）。
///
/// 展開で生成される比較葉は Describe 用ダミーフラグの序数に数えられない（束縛段が別カウンタ・空フラグで
/// 束縛する）ため、この `$n` は等価述語の序数にも数えない。
fn row_compare_param_slots(
    tokens: &[Token],
    start: usize,
    end: usize,
) -> HashMap<usize, WhereParamShape> {
    let mut out = HashMap::new();
    let closes = matching_closes(tokens, start, end);
    // パターン 13: 行値の `[NOT] IN` の要素の成分の `$n`（Issue #3300）。
    out.extend(row_in_param_slots(tokens, start, end, &closes));
    let mut i = start + 1;
    while i < end {
        if !matches!(tokens.get(i), Some(Token::Punct('('))) || !is_noneq_left_boundary(tokens, i) {
            i += 1;
            continue;
        }
        let Some(close) = closes.get(i).copied().flatten() else {
            i += 1;
            continue;
        };
        let op_at = close + 1;
        let op_len = match tokens.get(op_at) {
            Some(Token::Punct('=')) => Some(1),
            _ => noneq_op_len(tokens, op_at),
        };
        let Some(op_len) = op_len else {
            i += 1;
            continue;
        };
        let r_open = op_at + op_len;
        if !matches!(tokens.get(r_open), Some(Token::Punct('('))) {
            i += 1;
            continue;
        }
        let Some(r_close) = closes.get(r_open).copied().flatten() else {
            i += 1;
            continue;
        };
        if !is_noneq_right_boundary(tokens, r_close + 1, end) {
            i += 1;
            continue;
        }
        let (Some(left), Some(right)) = (
            row_components(tokens, i, close),
            row_components(tokens, r_open, r_close),
        ) else {
            i += 1;
            continue;
        };
        if left.len() != right.len() || left.len() < 2 {
            i += 1;
            continue;
        }
        let single = |range: (usize, usize)| -> Option<&Token> {
            (range.1 == range.0 + 1)
                .then(|| tokens.get(range.0))
                .flatten()
        };
        let classify = |other: Option<&Token>| match other {
            Some(Token::Param(_)) => Some(WhereParamShape::Indeterminate),
            Some(Token::QuotedNull(c)) => Some(WhereParamShape::Column(c.clone())),
            Some(Token::Ident(c))
                if !c.eq_ignore_ascii_case("true")
                    && !c.eq_ignore_ascii_case("false")
                    && !c.eq_ignore_ascii_case("null") =>
            {
                Some(WhereParamShape::Column(c.clone()))
            }
            _ => None,
        };
        for (l, r) in left.iter().zip(right.iter()) {
            for (mine, other) in [(*l, *r), (*r, *l)] {
                if let (Some(Token::Param(_)), Some(shape)) =
                    (single(mine), classify(single(other)))
                {
                    out.insert(mine.0, shape);
                }
            }
        }
        i = r_close + 1;
    }
    out
}

/// パターン 13 の構造判定の単一情報源（Issue #3300・SQL-9・WIRE-12 のポインタ）。
/// `WHERE` 領域 `(start, end)` 内の行値の `( C1 , ... , Ck ) [NOT] IN ( ( D1 , ... , Dk ) [, ...] )`
/// （左 `(` の直前が [`is_noneq_left_boundary`]、リスト閉じ `)` の直後が [`is_noneq_right_boundary`]、
/// `2 <= k <= MAX_ROW_COMPARE_COMPONENTS`・各要素の成分数は左辺と同数・要素数は
/// [`crate::sql::allowlist::MAX_IN_LIST_ITEMS`] 以下）の要素の成分のうち、成分全体が `$n` 単独で、
/// 同じ位置の左辺成分が裸の列のものだけを返す（トークン添字 → [`WhereParamShape::Column`]）。
/// 左辺成分の `$n`（1 個の `$n` が複数要素と対になり型を決められない）・リテラル／式／修飾列の
/// 左辺・要素が行でない形・サブクエリ形・空リストは登録せず、呼び出し側の既存経路で `42601`
/// （構文段の `0A000` を含む）になる（fail-closed）。`closes` は [`matching_closes`] の表で、
/// パターン 12 と共有して全体を線形時間に保つ。脱糖で生成される葉は序数に数えない。
fn row_in_param_slots(
    tokens: &[Token],
    start: usize,
    end: usize,
    closes: &[Option<usize>],
) -> HashMap<usize, WhereParamShape> {
    let mut out = HashMap::new();
    let mut i = start + 1;
    while i < end {
        if !matches!(tokens.get(i), Some(Token::Punct('('))) || !is_noneq_left_boundary(tokens, i) {
            i += 1;
            continue;
        }
        let Some(close) = closes.get(i).copied().flatten() else {
            i += 1;
            continue;
        };
        let mut at = close + 1;
        if ident_eq_ignore_case(tokens.get(at), "NOT") {
            at += 1;
        }
        if !ident_eq_ignore_case(tokens.get(at), "IN") {
            i += 1;
            continue;
        }
        let list_open = at + 1;
        if !matches!(tokens.get(list_open), Some(Token::Punct('('))) {
            i += 1;
            continue;
        }
        let Some(list_close) = closes.get(list_open).copied().flatten() else {
            i += 1;
            continue;
        };
        if !is_noneq_right_boundary(tokens, list_close + 1, end) {
            i += 1;
            continue;
        }
        let Some(left) = row_components(tokens, i, close) else {
            i += 1;
            continue;
        };
        if left.len() < 2 {
            i += 1;
            continue;
        }
        // リストの中身は `( 要素 ) , ( 要素 ) ...` の並びだけを受理する。
        let mut items: Vec<Vec<(usize, usize)>> = Vec::new();
        let mut pos = list_open + 1;
        let mut ok = true;
        loop {
            if items.len() >= crate::sql::allowlist::MAX_IN_LIST_ITEMS
                || !matches!(tokens.get(pos), Some(Token::Punct('(')))
            {
                ok = false;
                break;
            }
            let Some(item_close) = closes.get(pos).copied().flatten() else {
                ok = false;
                break;
            };
            if item_close >= list_close {
                ok = false;
                break;
            }
            match row_components(tokens, pos, item_close) {
                Some(comps) if comps.len() == left.len() => items.push(comps),
                _ => {
                    ok = false;
                    break;
                }
            }
            match tokens.get(item_close + 1) {
                Some(Token::Punct(',')) => pos = item_close + 2,
                _ if item_close + 1 == list_close => break,
                _ => {
                    ok = false;
                    break;
                }
            }
        }
        if !ok {
            i += 1;
            continue;
        }
        for comps in &items {
            for (l, r) in left.iter().zip(comps.iter()) {
                let is_param = r.1 == r.0 + 1 && matches!(tokens.get(r.0), Some(Token::Param(_)));
                if !is_param || l.1 != l.0 + 1 {
                    continue;
                }
                let shape = match tokens.get(l.0) {
                    Some(Token::QuotedNull(c)) => Some(WhereParamShape::Column(c.clone())),
                    Some(Token::Ident(c))
                        if !c.eq_ignore_ascii_case("true")
                            && !c.eq_ignore_ascii_case("false")
                            && !c.eq_ignore_ascii_case("null") =>
                    {
                        Some(WhereParamShape::Column(c.clone()))
                    }
                    _ => None,
                };
                if let Some(shape) = shape {
                    out.insert(r.0, shape);
                }
            }
        }
        i = list_close + 1;
    }
    out
}

/// FROM 直後の第 1 表がスキーマ修飾（`schema.table`。`QualifiedIdent`）の JOIN／カンマ結合を検出する
/// （`looks_like_join` は素の識別子の第 1 表しか見ないため、修飾の第 1 表がすり抜けて JOIN 内の `$n` が
/// 受理されるのを防ぐ fail-closed の補完。allowlist 側の判定は変えない）。
fn qualified_first_table_joins(tokens: &[Token]) -> bool {
    if !matches!(
        tokens.first(),
        Some(Token::Keyword(crate::sql::lexer::Keyword::Select))
    ) {
        return false;
    }
    let mut depth: i32 = 0;
    for (i, tok) in tokens.iter().enumerate() {
        match tok {
            Token::Punct('(') => depth += 1,
            Token::Punct(')') => depth -= 1,
            Token::Keyword(crate::sql::lexer::Keyword::From) if depth == 0 => {
                if !matches!(tokens.get(i + 1), Some(Token::QualifiedIdent { .. })) {
                    return false;
                }
                // 修飾名を素の識別子 1 個に置き換えて、既存の先読み（別名・JOIN 語の判定）を再利用する。
                let mut rest: Vec<Token> = tokens.get(i + 1..).unwrap_or(&[]).to_vec();
                if let Some(first) = rest.first_mut() {
                    *first = Token::Ident("t".to_string());
                }
                return crate::sql::allowlist::from_clause_starts_join(&rest, 0);
            }
            _ => {}
        }
    }
    false
}

/// パターン 12 の `$n` のうち、相手成分が列のもの（トークン添字 → 列名）。`core.rs` が Describe・構造検証用の
/// 型付きダミーを作るために使う（受理・推論と同じ [`row_compare_param_slots`] を参照する）。
pub(crate) fn row_compare_column_slots(tokens: &[Token]) -> HashMap<usize, String> {
    let tokens = &*super::lexer::time_words_as_names(tokens);
    let head_ok = matches!(
        tokens.first(),
        Some(Token::Keyword(crate::sql::lexer::Keyword::Select))
    ) || ident_eq_ignore_case(tokens.first(), "UPDATE")
        || ident_eq_ignore_case(tokens.first(), "DELETE");
    if !head_ok || has_set_operator_branch(tokens) {
        return HashMap::new();
    }
    let Some((start, end)) = where_region(tokens) else {
        return HashMap::new();
    };
    row_compare_param_slots(tokens, start, end)
        .into_iter()
        .filter_map(|(i, shape)| match shape {
            WhereParamShape::Column(c) => Some((i, c)),
            _ => None,
        })
        .collect()
}

/// パターン 9 の `$n` のトークン添字 → 分類。先頭語が `SELECT`／`UPDATE`／`DELETE`（Issue #2431）
/// で集合演算を持たない文に限る（集合演算は枝ごとに Describe 用フラグの序数が
/// 0 から始まり対応がずれるため対象外）。それ以外は空で、該当する `$n` は `42601` のまま。
fn where_noneq_param_slots(tokens: &[Token]) -> HashMap<usize, WhereParamShape> {
    where_noneq_param_slots_and_bounds(tokens).0
}

/// 文中に集合演算（`UNION`／`INTERSECT`／`EXCEPT` の直後に次の枝が続く形）があるか。
/// 同名の識別子（表・列・別名）は集合演算とみなさない（[`set_operator_is_followed_by_branch`]
/// と同じ判定。引用符付き識別子は字句段で `Token::Ident` と別種のため対象外）。
fn has_set_operator_branch(tokens: &[Token]) -> bool {
    tokens.iter().enumerate().any(|(i, t)| {
        matches!(t, Token::Ident(n) if super::allowlist::is_set_operator_ident(n))
            && super::allowlist::set_operator_is_followed_by_branch(tokens, i)
    })
}

/// [`where_noneq_param_slots`] と、`BETWEEN` の境界にあたる `$n` のトークン添字集合を返す。
/// 後者は BOOLEAN 種別の置換で文字列リテラルを使う位置の判定に使う（既存の `BETWEEN`
/// 構文処理は文字列／数値境界のみを受理するため）。
fn where_noneq_param_slots_and_bounds(
    tokens: &[Token],
) -> (
    HashMap<usize, WhereParamShape>,
    HashSet<usize>,
    HashSet<usize>,
) {
    let mut out = HashMap::new();
    let mut bounds = HashSet::new();
    // パターン 10（`IS [NOT] DISTINCT FROM $n`）の `$n` のトークン添字。Describe 用ダミーを
    // `NULL` へ置換する位置の判定に使う。
    let mut distinct = HashSet::new();
    // 先頭語の明示 allowlist（`SELECT`・`UPDATE`・`DELETE`）。`INSERT ... ON CONFLICT DO UPDATE
    // ... WHERE`・`WITH`・`EXPLAIN` 等は対象外のまま `42601` に倒す（fail-closed）。
    let head_ok = matches!(
        tokens.first(),
        Some(Token::Keyword(crate::sql::lexer::Keyword::Select))
    ) || ident_eq_ignore_case(tokens.first(), "UPDATE")
        || ident_eq_ignore_case(tokens.first(), "DELETE");
    if !head_ok || has_set_operator_branch(tokens) {
        return (out, bounds, distinct);
    }
    let Some((start, end)) = where_region(tokens) else {
        return (out, bounds, distinct);
    };
    let column_of = |idx: usize| match tokens.get(idx) {
        Some(Token::Ident(c) | Token::QuotedNull(c)) => Some(WhereParamShape::Column(c.clone())),
        _ => None,
    };
    // パターン 12: 行値比較の成分の `$n`（Issue #3257）。
    out.extend(row_compare_param_slots(tokens, start, end));
    let mut i = start + 1;
    while i < end {
        let Some(leaf) = noneq_leaf_at(tokens, i, start, end) else {
            i += 1;
            continue;
        };
        match leaf.kind {
            NoneqLeafKind::Compare { col, rhs } => {
                if let (Some(shape), Some(Token::Param(_))) = (column_of(col), tokens.get(rhs)) {
                    out.insert(rhs, shape);
                }
            }
            NoneqLeafKind::Between { col, low, high } => {
                // 片側だけが `$n` の形は受理しない（1 葉 1 フラグのため、実リテラル側の
                // Describe 検証が省略されてしまう）。
                if let (Some(shape), Some(Token::Param(_)), Some(Token::Param(_))) =
                    (column_of(col), tokens.get(low), tokens.get(high))
                {
                    out.insert(low, shape.clone());
                    out.insert(high, shape);
                    bounds.insert(low);
                    bounds.insert(high);
                }
            }
            NoneqLeafKind::ParamPair { lhs, rhs } => {
                out.insert(lhs, WhereParamShape::Indeterminate);
                out.insert(rhs, WhereParamShape::Indeterminate);
            }
            NoneqLeafKind::DistinctFrom { col, rhs } => {
                if let (Some(shape), Some(Token::Param(_))) = (column_of(col), tokens.get(rhs)) {
                    out.insert(rhs, shape);
                    distinct.insert(rhs);
                }
            }
            NoneqLeafKind::Regex { col, rhs } => {
                // 左辺が識別子のときだけ受理する（`column_of` と同じ条件）。型は常に `text`。
                if column_of(col).is_some() && matches!(tokens.get(rhs), Some(Token::Param(_))) {
                    out.insert(rhs, WhereParamShape::Text);
                }
            }
        }
        i = leaf.next;
    }
    (out, bounds, distinct)
}

/// 派生表を含む文の `$n` の受理位置（`$n` のトークン添字 → 比較相手）。形は [`derived_join_param_layout`]。
#[derive(Debug, Clone)]
pub(crate) struct DerivedJoinParamLayout {
    pub(crate) slots: HashMap<usize, DerivedJoinParamSlot>,
    /// `LIKE $n` を持つか、窓関数を持つ本文の文。この形では `bpchar` の宣言を受理しない（末尾の空白の扱いが
    /// PostgreSQL 17 と違い、返す行が変わる）。
    pub(crate) rejects_bpchar: bool,
}

/// [`DerivedJoinParamLayout`] の 1 件。
#[derive(Debug, Clone)]
pub(crate) enum DerivedJoinParamSlot {
    /// `<列> = $n`。`tables` は型を引く実表の候補（修飾名はその表、未修飾名は全実表）。
    Equality { tables: Vec<String>, column: String },
    /// `<列> LIKE $n`。型は列によらず `text` なので、表を引かない。
    LikePattern,
}

/// FROM の深さ 0 の並び（JOIN の語でつないだ表と派生表）の読み取り結果。
struct DerivedJoinFrom {
    /// 実表の `(公開名, 表名)`。
    tables: Vec<(String, String)>,
    derived_aliases: Vec<String>,
    /// FROM の並びの直後のトークン添字。
    end: usize,
}

/// FROM の並び・外側の WHERE を終える、識別子として字句化される語（`WHERE`・`ORDER`・`LIMIT` は
/// [`Keyword`] なので呼び出し側が別に見る）。[`derived_join_param_layout`] の 2 箇所で共有する。
const FROM_WHERE_END_WORDS: [&str; 5] = ["GROUP", "HAVING", "OFFSET", "FETCH", "USING"];

fn is_word(tokens: &[Token], i: usize, word: &str) -> bool {
    matches!(tokens.get(i), Some(Token::Ident(w)) if w.eq_ignore_ascii_case(word))
}

fn is_any_word(tokens: &[Token], i: usize, words: &[&str]) -> bool {
    words.iter().any(|w| is_word(tokens, i, w))
}

/// `open` の `(` に対応する `)` の添字。
fn matching_paren(tokens: &[Token], open: usize) -> Option<usize> {
    let mut depth: usize = 0;
    for (i, t) in tokens.iter().enumerate().skip(open) {
        match t {
            Token::Punct('(') => depth = depth.saturating_add(1),
            Token::Punct(')') => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
    }
    None
}

/// `start` からの FROM の並びを読む。カンマ区切り・読めない形は `None`。
fn parse_derived_join_from(tokens: &[Token], start: usize) -> Option<DerivedJoinFrom> {
    const JOIN_WORDS: [&str; 7] = ["JOIN", "INNER", "LEFT", "RIGHT", "FULL", "CROSS", "NATURAL"];
    let at_end = |i: usize| {
        matches!(
            tokens.get(i),
            None | Some(Token::Keyword(
                Keyword::Where | Keyword::Order | Keyword::Limit
            )) | Some(Token::Punct(';'))
        ) || is_any_word(tokens, i, &FROM_WHERE_END_WORDS)
    };
    let mut tables = Vec::new();
    let mut derived_aliases = Vec::new();
    let mut i = start;
    loop {
        // 1. 項目（派生表か表名）と別名。
        let table = match tokens.get(i)? {
            Token::Punct('(') => {
                if !matches!(
                    tokens.get(i.saturating_add(1)),
                    Some(Token::Keyword(Keyword::Select))
                ) {
                    return None;
                }
                i = matching_paren(tokens, i)?.saturating_add(1);
                None
            }
            Token::Ident(n) | Token::QuotedNull(n) => {
                i = i.saturating_add(1);
                Some(n.clone())
            }
            _ => return None,
        };
        let explicit_as = is_word(tokens, i, "AS");
        if explicit_as {
            i = i.saturating_add(1);
        }
        let alias = match tokens.get(i) {
            Some(Token::Ident(n) | Token::QuotedNull(n))
                if explicit_as
                    || !(at_end(i)
                        || is_any_word(tokens, i, &JOIN_WORDS)
                        || is_word(tokens, i, "ON")) =>
            {
                i = i.saturating_add(1);
                Some(n.clone())
            }
            _ => None,
        };
        match table {
            Some(table) => tables.push((alias.unwrap_or_else(|| table.clone()), table)),
            None => {
                derived_aliases.push(alias?);
                if matches!(tokens.get(i), Some(Token::Punct('('))) {
                    i = matching_paren(tokens, i)?.saturating_add(1);
                }
            }
        }
        // 2. 結合条件。
        if is_word(tokens, i, "USING")
            && matches!(tokens.get(i.saturating_add(1)), Some(Token::Punct('(')))
        {
            i = matching_paren(tokens, i.saturating_add(1))?.saturating_add(1);
        } else if is_word(tokens, i, "ON") {
            let mut depth: usize = 0;
            while i < tokens.len() {
                match tokens.get(i) {
                    Some(Token::Punct('(')) => depth = depth.saturating_add(1),
                    Some(Token::Punct(')')) => depth = depth.checked_sub(1)?,
                    _ if depth == 0 && (at_end(i) || is_any_word(tokens, i, &JOIN_WORDS)) => break,
                    _ => {}
                }
                i = i.saturating_add(1);
            }
        }
        // 3. 次の結合の語、または並びの終わり。
        if at_end(i) {
            return Some(DerivedJoinFrom {
                tables,
                derived_aliases,
                end: i,
            });
        }
        if !is_any_word(tokens, i, &JOIN_WORDS) {
            return None;
        }
        while is_any_word(tokens, i, &JOIN_WORDS) || is_word(tokens, i, "OUTER") {
            let joined = is_word(tokens, i, "JOIN");
            i = i.saturating_add(1);
            if joined {
                break;
            }
        }
    }
}

/// 派生表を含む文の `$n` の受理位置を返す。受理するのは次の 2 つの形だけ。
///
/// 1. 外側の FROM が派生表と実表の JOIN で、`$n` が外側の WHERE の最上位の `AND` の要素
///    `<列> = $n`・`<列> LIKE $n` にある形。
/// 2. 外側の FROM が JOIN を本文に持つ派生表 1 つだけで、`$n` がその本文の WHERE の最上位の `AND` の
///    要素 `<列> = $n`・`<列> LIKE $n` か、外側の WHERE の最上位の `AND` の要素 `<列> LIKE $n` にある形
///    （混在してよい。[`derived_body_param_layout`]）。外側の等値は派生表の列の型を引けないので受理しない。
///
/// 呼び出し元は `validate_param_positions`（受理判定）・`infer_param_positions`（型の引き当て）・
/// [`substitute_values_typed_split`]（NULL の置換）で、受理位置の単一情報源。LATERAL・集合演算・
/// カンマ区切り・WHERE の深さ 0 の `OR` を持つ形は `None`（`$n` は従来の一律拒否に任せる）。
pub(crate) fn derived_join_param_layout(tokens: &[Token]) -> Option<DerivedJoinParamLayout> {
    let tokens = &*super::lexer::time_words_as_names(tokens);
    if !matches!(tokens.first(), Some(Token::Keyword(Keyword::Select)))
        || !tokens.iter().any(|t| matches!(t, Token::Param(_)))
        || tokens
            .iter()
            .any(|t| matches!(t, Token::Ident(w) if w.eq_ignore_ascii_case("LATERAL")))
        || has_set_operator_branch(tokens)
    {
        return None;
    }
    let from_at = top_level_from(tokens)?;
    let from = parse_derived_join_from(tokens, from_at.saturating_add(1))?;
    if from.derived_aliases.is_empty() {
        return None;
    }
    if from.tables.is_empty() {
        return derived_body_param_layout(tokens, from_at, &from);
    }
    if !matches!(tokens.get(from.end), Some(Token::Keyword(Keyword::Where))) {
        return None;
    }
    let (conjuncts, _) = where_conjuncts(tokens, from.end.saturating_add(1))?;
    Some(derived_join_layout(
        conjunct_param_slots(tokens, &conjuncts, &from),
        false,
    ))
}

/// 深さ 0 の `FROM`（`IS DISTINCT FROM` を除く）の添字。
fn top_level_from(tokens: &[Token]) -> Option<usize> {
    let mut depth: usize = 0;
    for (i, t) in tokens.iter().enumerate() {
        match t {
            Token::Punct('(') => depth = depth.saturating_add(1),
            Token::Punct(')') => depth = depth.saturating_sub(1),
            Token::Keyword(Keyword::From)
                if depth == 0 && !is_word(tokens, i.wrapping_sub(1), "DISTINCT") =>
            {
                return Some(i);
            }
            _ => {}
        }
    }
    None
}

/// `token` が式の項の終わりになりうるか。`CASE` の `WHEN` と `BETWEEN` 演算子を、同じ綴りの列名（項の先頭に現れる）と
/// 見分けるのに使う。
fn ends_operand(token: Option<&Token>) -> bool {
    match token {
        Some(Token::Ident(w)) => !["OR", "NOT"].iter().any(|k| w.eq_ignore_ascii_case(k)),
        Some(
            Token::QualifiedIdent { .. }
            | Token::QuotedNull(_)
            | Token::QuotedBoolWord(_)
            | Token::StringLiteral(_)
            | Token::Number(_)
            | Token::Param(_)
            | Token::SessionValue(_)
            | Token::TimeValue(_)
            | Token::Punct(')' | ']'),
        ) => true,
        _ => false,
    }
}

/// `start`（`WHERE` の直後）からの WHERE を深さ 0 の `AND` で区切り、要素の範囲と WHERE の終端を返す。
/// 深さ 0 の `OR` を持つ形と括弧の対応が取れない形は `None`。括弧の外に `CASE` 式か `BETWEEN` を持つ形も、中の `AND` を
/// 区切りと取り違えないよう全体を `None` にする（この位置の WHERE の構文は、どちらも定数を書いた文でも受理しない）。
fn where_conjuncts(tokens: &[Token], start: usize) -> Option<(Vec<(usize, usize)>, usize)> {
    let mut conjuncts: Vec<(usize, usize)> = Vec::new();
    let mut start = start;
    let mut depth: usize = 0;
    let mut saw_case = false;
    let mut i = start;
    while i < tokens.len() {
        let previous = i.checked_sub(1).and_then(|j| tokens.get(j));
        let (after_not, after_case) = (
            is_word(tokens, i.wrapping_sub(1), "NOT"),
            is_word(tokens, i.wrapping_sub(1), "CASE")
                || is_word(tokens, i.wrapping_sub(2), "CASE"),
        );
        match tokens.get(i)? {
            Token::Punct('(') => depth = depth.saturating_add(1),
            Token::Punct(')') => depth = depth.checked_sub(1)?,
            Token::Ident(w) if depth == 0 && w.eq_ignore_ascii_case("OR") => return None,
            Token::Ident(w) if depth == 0 && w.eq_ignore_ascii_case("CASE") => saw_case = true,
            // `CASE` 式は必ず `WHEN` を持つ。列名 `case`・`when` は、この並びにならない。
            Token::Ident(w)
                if depth == 0
                    && saw_case
                    && w.eq_ignore_ascii_case("WHEN")
                    && (after_case || after_not || ends_operand(previous)) =>
            {
                return None
            }
            Token::Ident(w)
                if depth == 0
                    && w.eq_ignore_ascii_case("BETWEEN")
                    && (after_not || ends_operand(previous)) =>
            {
                return None
            }
            Token::Keyword(Keyword::And) if depth == 0 => {
                conjuncts.push((start, i));
                start = i.saturating_add(1);
            }
            Token::Keyword(Keyword::Order | Keyword::Limit) | Token::Punct(';') if depth == 0 => {
                break
            }
            _ if depth == 0 && is_any_word(tokens, i, &FROM_WHERE_END_WORDS) => break,
            _ => {}
        }
        i = i.saturating_add(1);
    }
    conjuncts.push((start, i));
    Some((conjuncts, i))
}

/// 受理位置の一覧から [`DerivedJoinParamLayout`] を作る。`window_body` は本文が窓関数を持つか。
fn derived_join_layout(
    slots: HashMap<usize, DerivedJoinParamSlot>,
    window_body: bool,
) -> DerivedJoinParamLayout {
    let rejects_bpchar = window_body
        || slots
            .values()
            .any(|s| matches!(s, DerivedJoinParamSlot::LikePattern));
    DerivedJoinParamLayout {
        slots,
        rejects_bpchar,
    }
}

/// `conjuncts[..]` の要素が `<列> LIKE $n` そのものか（`NOT`・`ILIKE`・`ESCAPE`・`::` の付く形は偽）。
fn is_like_param(conjunct: &[Token]) -> bool {
    matches!(
        conjunct,
        [
            Token::Ident(_) | Token::QuotedNull(_) | Token::QualifiedIdent { .. },
            Token::Ident(word),
            Token::Param(_)
        ] if word.eq_ignore_ascii_case("LIKE")
    )
}

/// `conjuncts` のうち `<列> = $n`・`<列> LIKE $n` の形の `$n` を返す。等値の型の引き当て先は `from` の実表。
fn conjunct_param_slots(
    tokens: &[Token],
    conjuncts: &[(usize, usize)],
    from: &DerivedJoinFrom,
) -> HashMap<usize, DerivedJoinParamSlot> {
    let mut slots = HashMap::new();
    for &(start, end) in conjuncts {
        if tokens.get(start..end).is_some_and(is_like_param) {
            slots.insert(end.saturating_sub(1), DerivedJoinParamSlot::LikePattern);
            continue;
        }
        let Some([column, Token::Punct('='), Token::Param(_)]) = tokens.get(start..end) else {
            continue;
        };
        let slot = match column {
            Token::Ident(name) | Token::QuotedNull(name) => DerivedJoinParamSlot::Equality {
                tables: from.tables.iter().map(|(_, t)| t.clone()).collect(),
                column: name.clone(),
            },
            Token::QualifiedIdent { qualifier, name } => {
                // 派生表の列は受理位置に含めない。
                if from.derived_aliases.iter().any(|a| a == qualifier) {
                    continue;
                }
                DerivedJoinParamSlot::Equality {
                    tables: from
                        .tables
                        .iter()
                        .filter(|(exposed, _)| exposed == qualifier)
                        .map(|(_, t)| t.clone())
                        .collect(),
                    column: name.clone(),
                }
            }
            _ => continue,
        };
        slots.insert(end.saturating_sub(1), slot);
    }
    slots
}

/// 選択リストが `*`・列参照・`<列参照> AS <別名>` だけか。関数・式・`DISTINCT`・`AS` の無い別名は偽。
fn is_plain_select_list(items: &[Token]) -> bool {
    let is_ref = |t: &Token| {
        matches!(
            t,
            Token::Ident(_) | Token::QuotedNull(_) | Token::QualifiedIdent { .. }
        )
    };
    items
        .split(|t| matches!(t, Token::Punct(',')))
        .all(|item| match item {
            [Token::Punct('*')] => true,
            [column] => is_ref(column),
            [column, Token::Ident(word), alias] => {
                is_ref(column) && word.eq_ignore_ascii_case("AS") && is_ref(alias)
            }
            _ => false,
        })
}

/// `) OVER` の現れる数。名前付きウィンドウ（`OVER w`）を含む、窓関数の呼び出しの数に当たる。
fn over_calls(tokens: &[Token]) -> usize {
    tokens
        .windows(2)
        .filter(|w| {
            matches!(w, [Token::Punct(')'), Token::Ident(word)]
                if word.eq_ignore_ascii_case("OVER"))
        })
        .count()
}

/// 選択リストの窓関数が順位付け（`row_number`・`rank`・`dense_rank`）だけで 1 つ以上あり、先頭が `DISTINCT` でなく、
/// 部分クエリを含まないか。pgjdbc の `getColumns` の本文の形。集計を窓関数として使う本文は受理しない。
fn has_window_call(items: &[Token]) -> bool {
    let ranking = items
        .windows(5)
        .filter(|w| {
            matches!(w, [Token::Ident(name), Token::Punct('('), Token::Punct(')'), Token::Ident(over), Token::Punct('(')]
                if over.eq_ignore_ascii_case("OVER")
                    && ["row_number", "rank", "dense_rank"]
                        .iter()
                        .any(|f| name.eq_ignore_ascii_case(f)))
        })
        .count();
    !is_word(items, 0, "DISTINCT")
        && !items
            .iter()
            .any(|t| matches!(t, Token::Keyword(Keyword::Select)))
        && ranking > 0
        && ranking == over_calls(items)
}

/// 外側の FROM が派生表 1 つだけの文で、その本文（JOIN を本文に持つ派生表）の WHERE と外側の WHERE の `$n` の
/// 位置を返す。
///
/// 外側は `SELECT <列> FROM (<本文>) [AS] <別名> [WHERE|ORDER BY|LIMIT ...]`（別名の後に括弧を置かない）、
/// 本文は `SELECT <列か窓関数を含む項目> FROM <実表の JOIN> [WHERE <AND の並び>]` だけ。本文の実表だけを等値の型の
/// 引き当て先にする（外側と同じ別名があっても混ざらない）。`from` は呼び出し元が読んだ外側の FROM。
fn derived_body_param_layout(
    tokens: &[Token],
    from_at: usize,
    from: &DerivedJoinFrom,
) -> Option<DerivedJoinParamLayout> {
    let open = from_at.checked_add(1)?;
    if !matches!(tokens.get(open), Some(Token::Punct('('))) {
        return None;
    }
    let close = matching_paren(tokens, open)?;
    let mut alias_at = close.checked_add(1)?;
    if is_word(tokens, alias_at, "AS") {
        alias_at = alias_at.checked_add(1)?;
    }
    // 派生表の直後の別名で FROM が終わる（ほかの項目との結合・列の別名リストが無い）。
    if from.end != alias_at.checked_add(1)?
        || !is_plain_select_list(tokens.get(1..from_at)?)
        || tokens
            .get(from.end..)?
            .iter()
            .any(|t| matches!(t, Token::Punct('(') | Token::Keyword(Keyword::Select)))
    {
        return None;
    }
    let body = tokens.get(..close)?;
    let select_at = open.checked_add(1)?;
    let body_from_at = body
        .iter()
        .enumerate()
        .skip(select_at)
        .find(|(_, t)| matches!(t, Token::Keyword(Keyword::From)))?
        .0;
    let items = body.get(select_at.checked_add(1)?..body_from_at)?;
    if !is_plain_select_list(items) && !has_window_call(items) {
        return None;
    }
    let body_from = parse_derived_join_from(body, body_from_at.checked_add(1)?)?;
    if body_from.tables.len() < 2 || !body_from.derived_aliases.is_empty() {
        return None;
    }
    let mut slots = HashMap::new();
    if matches!(
        body.get(body_from.end),
        Some(Token::Keyword(Keyword::Where))
    ) {
        let (conjuncts, end) = where_conjuncts(body, body_from.end.checked_add(1)?)?;
        if end != close {
            return None;
        }
        slots = conjunct_param_slots(body, &conjuncts, &body_from);
    } else if body_from.end != close {
        return None;
    }
    if matches!(tokens.get(from.end), Some(Token::Keyword(Keyword::Where))) {
        if let Some((conjuncts, _)) = where_conjuncts(tokens, from.end.checked_add(1)?) {
            for (start, end) in conjuncts {
                if tokens.get(start..end).is_some_and(is_like_param) {
                    slots.insert(end.saturating_sub(1), DerivedJoinParamSlot::LikePattern);
                }
            }
        }
    }
    Some(derived_join_layout(slots, !is_plain_select_list(items)))
}

/// LATERAL 派生表の本文の WHERE に置いた `$n` の受理位置の解析結果（Issue #3324・SQL-62 (7)）。
#[derive(Debug, Clone)]
pub(crate) struct LateralParamLayout {
    /// 内側の関係（本文の FROM の単一の表）の名前。型の引き当て先。
    pub(crate) table: String,
    /// 受理した `$n` のトークン添字 → 比較相手の内側の列名。
    pub(crate) slots: HashMap<usize, String>,
}

/// 文が「`SELECT` 先頭・LATERAL 派生表をちょうど 1 つ持つ」形のとき、LATERAL 本文の WHERE の
/// 最上位の連言に置かれた `<内側列> <比較> $n`・`<内側列> [NOT] BETWEEN $a AND $b` の `$n` の位置を返す。
///
/// 呼び出し元は `validate_param_positions`（受理判定）と `infer_param_positions`（型の引き当て）。
/// 受理位置の単一情報源で、判定は O(トークン数)・添字は `get()`。該当しない形（LATERAL が 0 または複数・
/// 本文が単一の表の `SELECT ... FROM` でない・本文の WHERE に深さ 0 の `OR` がある）は `None`。
/// `None` のとき `$n` は従来どおり派生表・JOIN の一律拒否（`42601`）に任せる（fail-closed）。
/// 外側の WHERE・投影・ON・LIMIT の `$n` と、外側参照の列（`d.k`）への `$n` 比較は受理位置に含めない。
/// Bind 後は検証済みのリテラルへ置換して再解析するため、ここは Parse／Describe の整合だけを担う。
pub(crate) fn lateral_param_layout(tokens: &[Token]) -> Option<LateralParamLayout> {
    let tokens = &*super::lexer::time_words_as_names(tokens);
    if !matches!(tokens.first(), Some(Token::Keyword(Keyword::Select))) {
        return None;
    }
    let mut laterals = tokens.iter().enumerate().filter(|(i, t)| {
        matches!(t, Token::Ident(w) if w.eq_ignore_ascii_case("LATERAL"))
            && matches!(tokens.get(i.saturating_add(1)), Some(Token::Punct('(')))
    });
    let (lat_idx, _) = laterals.next()?;
    if laterals.next().is_some() {
        return None;
    }
    let open = lat_idx.checked_add(1)?;
    // 対応する `)`（本文の終端）。
    let mut depth: usize = 0;
    let mut close = None;
    for (i, t) in tokens.iter().enumerate().skip(open) {
        match t {
            Token::Punct('(') => depth = depth.saturating_add(1),
            Token::Punct(')') => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    close = Some(i);
                    break;
                }
            }
            _ => {}
        }
    }
    let close = close?;
    let body_start = open.checked_add(1)?;
    if !matches!(
        tokens.get(body_start),
        Some(Token::Keyword(Keyword::Select))
    ) {
        return None;
    }
    let body = tokens.get(body_start..close)?;
    // 本文の深さ 0 の FROM 句: `FROM <表> [[AS] <別名>]` の単一の表だけを受理する。
    let mut d: usize = 0;
    let mut from_at = None;
    for (i, t) in body.iter().enumerate() {
        match t {
            Token::Punct('(') => d = d.saturating_add(1),
            Token::Punct(')') => d = d.saturating_sub(1),
            Token::Keyword(Keyword::From) if d == 0 => {
                from_at = Some(i);
                break;
            }
            _ => {}
        }
    }
    let from_at = from_at?;
    let table = match body.get(from_at.checked_add(1)?) {
        Some(Token::Ident(n) | Token::QuotedNull(n)) => n.clone(),
        _ => return None,
    };
    let mut alias_at = from_at.saturating_add(2);
    if ident_eq_ignore_case(body.get(alias_at), "AS") {
        alias_at = alias_at.saturating_add(1);
    }
    let alias = match body.get(alias_at) {
        Some(Token::Ident(a) | Token::QuotedNull(a)) => Some(a.clone()),
        _ => None,
    };
    // 修飾子つきの列は、内側の別名（無ければ表名）で修飾されたものだけを内側の列として扱う。
    // それ以外（外側の別名）は列に正規化せず、`$n` の比較相手として受理しない。
    let inner_name = alias.as_deref().unwrap_or(table.as_str());
    let norm: Vec<Token> = body
        .iter()
        .map(|t| match t {
            Token::QualifiedIdent { qualifier, name }
                if qualifier.eq_ignore_ascii_case(inner_name) =>
            {
                Token::Ident(name.clone())
            }
            other => other.clone(),
        })
        .collect();
    let (start, end) = where_region(&norm)?;
    // 深さ 0 の `OR` がある WHERE は連言として分解できない。
    let mut depth_at: Vec<usize> = Vec::with_capacity(norm.len());
    let mut dd: usize = 0;
    for t in &norm {
        match t {
            Token::Punct('(') => dd = dd.saturating_add(1),
            Token::Punct(')') => dd = dd.saturating_sub(1),
            _ => {}
        }
        depth_at.push(dd);
    }
    let region_has_top_or = norm.iter().enumerate().take(end).skip(start).any(|(i, t)| {
        matches!(t, Token::Ident(w) if w.eq_ignore_ascii_case("OR"))
            && depth_at.get(i).copied() == Some(0)
    });
    if region_has_top_or {
        return None;
    }
    let mut slots: HashMap<usize, String> = HashMap::new();
    let mut accept = |rel: usize, col: &str| {
        if depth_at.get(rel).copied() == Some(0) {
            slots.insert(body_start.saturating_add(rel), col.to_string());
        }
    };
    // 等価（パターン 4 と同じ形）: `<列> = $n`（左は連言の先頭、右は連言の終端）。
    for i in start.saturating_add(1)..end {
        let Some(Token::Param(_)) = norm.get(i) else {
            continue;
        };
        let (Some(Token::Punct('=')), Some(col_tok)) = (
            i.checked_sub(1).and_then(|j| norm.get(j)),
            i.checked_sub(2).and_then(|j| norm.get(j)),
        ) else {
            continue;
        };
        let (Token::Ident(col) | Token::QuotedNull(col)) = col_tok else {
            continue;
        };
        if is_noneq_left_boundary(&norm, i.saturating_sub(2))
            && is_noneq_right_boundary(&norm, i.saturating_add(1), end)
        {
            accept(i, col);
        }
    }
    // 非等価比較・BETWEEN（パターン 9 と同じ判定）。`$n op $m` などの型を決められない形は受理しない。
    let (noneq, _, _) = where_noneq_param_slots_and_bounds(&norm);
    for (rel, shape) in noneq {
        if let WhereParamShape::Column(col) = shape {
            accept(rel, &col);
        }
    }
    Some(LateralParamLayout { table, slots })
}

/// 番号 `n`（1 始まり）の置換リテラル種別。範囲外・0 は `String`（fail-closed）。
fn kind_of(kinds: &[ParamLiteralKind], n: u16) -> ParamLiteralKind {
    usize::from(n)
        .checked_sub(1)
        .and_then(|i| kinds.get(i))
        .copied()
        .unwrap_or(ParamLiteralKind::String)
}

/// パターン 5（`INSERT ... VALUES`）の受理範囲 `(VALUES の位置, 節末の位置)` を
/// 返す。INSERT 文でない・`VALUES` が無い場合は `None`。`VALUES` キーワード
/// （文脈識別子。大文字小文字を無視して最初の出現のみを見る——本許可形状は
/// `VALUES` 節を 1 つしか持たない）の直後から、`ON`／`USING` のいずれかが現れる
/// 直前まで。[`validate_param_positions`]（許可位置判定）と
/// [`infer_param_positions`]（型推論）の双方が本関数を参照し、境界判定が
/// ずれる余地をなくす。
fn values_region_bounds(tokens: &[Token]) -> Option<(usize, usize)> {
    if !ident_eq_ignore_case(tokens.first(), "INSERT") {
        return None;
    }
    // 句キーワードとしての VALUES は「括弧深さ 0・直後が `(`・直前が `INTO`／`AS`／`.`
    // でない」ものに限る。`values` という名前の表（`INTO values (...)`・`s.values`）や
    // 列（列リスト内は深さ 1）を識別子として読み飛ばす。
    let mut depth: usize = 0;
    let start = tokens.iter().enumerate().find_map(|(idx, t)| match t {
        Token::Punct('(') | Token::Punct('[') => {
            depth = depth.saturating_add(1);
            None
        }
        Token::Punct(')') | Token::Punct(']') => {
            depth = depth.saturating_sub(1);
            None
        }
        Token::Ident(name)
            if depth == 0
                && name.eq_ignore_ascii_case("VALUES")
                && matches!(tokens.get(idx + 1), Some(Token::Punct('(')))
                && !matches!(
                    idx.checked_sub(1).and_then(|j| tokens.get(j)),
                    Some(Token::Punct('.'))
                )
                && !ident_eq_ignore_case(
                    idx.checked_sub(1).and_then(|j| tokens.get(j)),
                    "INTO",
                )
                && !ident_eq_ignore_case(idx.checked_sub(1).and_then(|j| tokens.get(j)), "AS") =>
        {
            Some(idx)
        }
        _ => None,
    })?;
    let end = tokens
        .iter()
        .enumerate()
        .skip(start + 1)
        .find_map(|(idx, t)| match t {
            Token::Ident(name)
                if VALUES_CLAUSE_BOUNDARY_IDENTS
                    .iter()
                    .any(|b| name.eq_ignore_ascii_case(b))
                    // 列名としての出現（直後が比較演算子）は境界とみなさない。
                    && !is_comparison_operator(tokens.get(idx + 1)) =>
            {
                Some(idx)
            }
            _ => None,
        })
        .unwrap_or(tokens.len());
    Some((start, end))
}

/// 式セグメントの帰属先（代入先の列、または VALUES 行内の列序数）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ExprTarget {
    /// `UPDATE ... SET <列> = <式>` の代入先列名。
    Set(String),
    /// `INSERT ... VALUES` の行内序数（0 始まり。列リストの添字に対応）。
    Insert(usize),
}

/// 式内 `$n`（パターン 7。Issue #1546・SQL-45 期待欄 (6) のポインタ）を含む
/// SET 右辺／VALUES 要素のトークン範囲 `[start, end)`。右辺・要素が `$n` 単独のもの
/// （パターン 5・6）は含まない。`sql::param_infer` が範囲ごとに 1 度だけ式を解析して
/// `$n` の型を推論する。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ExprSegment {
    pub(crate) target: ExprTarget,
    pub(crate) start: usize,
    pub(crate) end: usize,
}

/// `VALUES` 節の行グループを 1 パスで前向きに走査し、(a) 「行の括弧の直下（深さ
/// ちょうど 1）にある要素単独の `$n`」のトークン添字から行内の列序数への表（パターン 5。
/// Issue #1543・SQL-45 のポインタ）と、(b) 要素が `$n` 単独ではないが `$n` を含むもの
/// （`upper($1)`・`1 + $1`・`(($1))`。パターン 7、Issue #1546）の式セグメントを返す。
/// 位置判定と型推論の双方が本結果を 1 度だけ構築して共有する（`$n` ごとの再走査による
/// 二次時間の CPU 増幅を避ける）。要素の境界は深さ 1 の `,`／行の閉じ括弧で決まる。
/// 行の並びが途中で崩れた場合は、それまでに閉じた行の分だけを返す（fail-closed）。
fn values_param_slots(
    tokens: &[Token],
    start: usize,
    end: usize,
) -> (HashMap<usize, usize>, Vec<ExprSegment>) {
    let mut table: HashMap<usize, usize> = HashMap::new();
    let mut segments: Vec<ExprSegment> = Vec::new();
    let end = end.min(tokens.len());
    let Some(mut pos) = start.checked_add(1) else {
        return (table, segments);
    };
    loop {
        if pos >= end || !matches!(tokens.get(pos), Some(Token::Punct('('))) {
            return (table, segments);
        }
        let mut depth: usize = 0;
        let mut commas: usize = 0;
        let mut elem_start = pos.saturating_add(1);
        let mut k = pos;
        let mut row_slots: Vec<(usize, usize)> = Vec::new();
        let mut row_segments: Vec<ExprSegment> = Vec::new();
        // 要素 `[elem_start, elem_end)` を確定させる（`$n` 単独ならパターン 5、
        // `$n` を含む式ならパターン 7 のセグメント）。
        let mut close_element = |elem_start: usize, elem_end: usize, ordinal: usize| {
            let Some(slice) = tokens.get(elem_start..elem_end) else {
                return;
            };
            if matches!(slice, [Token::Param(_)]) {
                row_slots.push((elem_start, ordinal));
            } else if slice.iter().any(|t| matches!(t, Token::Param(_))) {
                row_segments.push(ExprSegment {
                    target: ExprTarget::Insert(ordinal),
                    start: elem_start,
                    end: elem_end,
                });
            }
        };
        let row_close = loop {
            if k >= end {
                return (table, segments);
            }
            let Some(tok) = tokens.get(k) else {
                return (table, segments);
            };
            match tok {
                Token::Punct('(') | Token::Punct('[') => depth += 1,
                Token::Punct(')') | Token::Punct(']') => {
                    let Some(d) = depth.checked_sub(1) else {
                        return (table, segments);
                    };
                    depth = d;
                    if depth == 0 {
                        close_element(elem_start, k, commas);
                        break k;
                    }
                }
                Token::Punct(',') if depth == 1 => {
                    close_element(elem_start, k, commas);
                    commas += 1;
                    elem_start = k.saturating_add(1);
                }
                _ => {}
            }
            k += 1;
        };
        table.extend(row_slots);
        segments.extend(row_segments);
        // 次の行（`, (`）へ進む。それ以外で行の並びは終わり。
        if matches!(tokens.get(row_close + 1), Some(Token::Punct(',')))
            && matches!(tokens.get(row_close + 2), Some(Token::Punct('(')))
        {
            pos = row_close + 2;
        } else {
            return (table, segments);
        }
    }
}

/// パターン 6・7（`UPDATE ... SET`）の受理範囲 `(SET の位置, 節末の位置)` を返す。
/// 先頭語が `UPDATE`・3 番目のトークンが `SET` の文に限る（表名の直後の固定位置。
/// 表名が `set` でも誤認しない）。節末は、括弧深さ 0 で最初に現れる `WHERE` キーワードまたは
/// 後続の実句境界（`RETURNING`／`USING OPERATION_ID|PLAN`。[`is_where_clause_boundary`] が
/// 判定する。列名・関数名としての出現は境界にしない）。無ければ文末。
/// `INSERT ... ON CONFLICT ... DO UPDATE SET` は先頭語が `INSERT` のため `None`。
fn set_region(tokens: &[Token]) -> Option<(usize, usize)> {
    if !ident_eq_ignore_case(tokens.first(), "UPDATE") {
        return None;
    }
    // Issue #3297: `UPDATE ... FROM` 形に限り、対象表の別名（`UPDATE t [AS] x SET`）の位置の SET も
    // 受理する。単一表 UPDATE の受理範囲（`tokens[2] == SET`）は変えない。
    let is_from_form = crate::sql::allowlist::looks_like_update_from(tokens);
    let set_idx: usize = if ident_eq_ignore_case(tokens.get(2), "SET") {
        2
    } else if is_from_form && ident_eq_ignore_case(tokens.get(3), "SET") {
        3
    } else if is_from_form
        && ident_eq_ignore_case(tokens.get(2), "AS")
        && ident_eq_ignore_case(tokens.get(4), "SET")
    {
        4
    } else {
        return None;
    };
    // Issue #3297: `UPDATE ... FROM` 形では深さ 0 の `FROM`（`IS [NOT] DISTINCT FROM` を除く）が
    // SET 節の終端。ここで止めないと右辺が FROM 句まで伸びて式セグメントに化ける。
    let mut depth: usize = 0;
    let end = tokens
        .iter()
        .enumerate()
        .skip(set_idx.saturating_add(1))
        .find_map(|(idx, t)| match t {
            Token::Punct('(') | Token::Punct('[') => {
                depth = depth.saturating_add(1);
                None
            }
            Token::Punct(')') | Token::Punct(']') => {
                depth = depth.saturating_sub(1);
                None
            }
            Token::Keyword(crate::sql::lexer::Keyword::Where) if depth == 0 => Some(idx),
            Token::Keyword(crate::sql::lexer::Keyword::From)
                if depth == 0
                    && is_from_form
                    && !crate::sql::allowlist::is_distinct_from_at(tokens, idx) =>
            {
                Some(idx)
            }
            Token::Ident(name)
                if depth == 0
                    && (name.eq_ignore_ascii_case("RETURNING")
                        || name.eq_ignore_ascii_case("USING"))
                    && is_where_clause_boundary(tokens, idx, false) =>
            {
                Some(idx)
            }
            _ => None,
        })
        .unwrap_or(tokens.len());
    Some((set_idx, end))
}

/// `SET` 節を 1 パスで前向きに走査し、括弧深さ 0 の `(SET|,) <列> = <右辺>` ごとに
/// 右辺（次の深さ 0 の `,` または節末まで）を切り出す。右辺全体が `$n` 単独の位置は
/// `$n` のトークン添字から対象列名への表（パターン 6。Issue #1544・SQL-45 のポインタ）、
/// `$n` を含むそれ以外の右辺（`a + $1`・`upper($1)`・`CASE ... END`）は式セグメント
/// （パターン 7。Issue #1546）として返す。代入先の列は `(SET|,) <列> =` の境界でだけ
/// 確定するため、右辺の中の `=`（`CASE WHEN m = $1 ...`）で列を取り違えない。
/// 位置判定と型推論の双方が本結果を共有する（`$n` ごとの再走査による二次時間を避ける）。
fn set_param_slots(
    tokens: &[Token],
    start: usize,
    end: usize,
) -> (HashMap<usize, String>, Vec<ExprSegment>) {
    let mut table: HashMap<usize, String> = HashMap::new();
    let mut segments: Vec<ExprSegment> = Vec::new();
    let end = end.min(tokens.len());
    let mut depth: usize = 0;
    // 現在の代入の (列名, 右辺開始位置)。
    let mut current: Option<(String, usize)> = None;
    let mut k = start;
    while k < end {
        let is_separator = match tokens.get(k) {
            Some(Token::Punct('(') | Token::Punct('[')) => {
                depth = depth.saturating_add(1);
                false
            }
            Some(Token::Punct(')') | Token::Punct(']')) => {
                depth = depth.saturating_sub(1);
                false
            }
            Some(Token::Ident(_)) if depth == 0 && k == start => true,
            Some(Token::Punct(',')) if depth == 0 => true,
            _ => false,
        };
        if is_separator {
            close_set_assignment(tokens, current.take(), k, &mut table, &mut segments);
            // 行値の代入 `(<列>, ...) = (<要素>, ...)`／`= ROW(...)`（Issue #1748）。
            if matches!(tokens.get(k + 1), Some(Token::Punct('('))) {
                if let Some(close) =
                    set_row_value_slots(tokens, k + 1, end, &mut table, &mut segments)
                {
                    k = close.saturating_add(1);
                    continue;
                }
            }
            if let (Some(Token::Ident(col) | Token::QuotedNull(col)), Some(Token::Punct('='))) =
                (tokens.get(k + 1), tokens.get(k + 2))
            {
                current = Some((col.clone(), k + 3));
            }
        }
        k += 1;
    }
    close_set_assignment(tokens, current.take(), end, &mut table, &mut segments);
    (table, segments)
}

/// [`set_param_slots`] の行値の代入 `( <列>, ... ) = ( <要素>, ... )`／`= ROW( ... )` の登録
/// （Issue #1748。SQL-50 (3)(4)・SQL-45 (6)・WIRE-12 のポインタ）。`open` は列リストの `(`。
/// 列と要素の数が一致したときだけ、要素ごとに列の位置規則（単独 `$n` はパターン 6、`$n` を含む式は
/// パターン 7）で登録する。形が崩れている・数が違う場合は何も登録せず（位置検査で `42601`。
/// fail-closed）、値リストの閉じ括弧の添字を返す。値リストの閉じ括弧が見つからなければ `None`。
fn set_row_value_slots(
    tokens: &[Token],
    open: usize,
    end: usize,
    table: &mut HashMap<usize, String>,
    segments: &mut Vec<ExprSegment>,
) -> Option<usize> {
    let mut cols: Vec<String> = Vec::new();
    let mut j = open.checked_add(1)?;
    loop {
        match tokens.get(j) {
            Some(Token::Ident(c) | Token::QuotedNull(c)) if j < end => cols.push(c.clone()),
            _ => return None,
        }
        match tokens.get(j + 1) {
            Some(Token::Punct(',')) => j += 2,
            Some(Token::Punct(')')) => {
                j += 2;
                break;
            }
            _ => return None,
        }
    }
    if !matches!(tokens.get(j), Some(Token::Punct('='))) {
        return None;
    }
    j += 1;
    if ident_eq_ignore_case(tokens.get(j), "ROW") {
        j += 1;
    }
    if !matches!(tokens.get(j), Some(Token::Punct('('))) {
        return None;
    }
    // 括弧深さ 1 の `,` と対応する閉じ括弧で要素を区切る（前向き 1 パス）。
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    let mut depth: usize = 1;
    let mut elem_start = j + 1;
    let mut k = j + 1;
    while k < end.min(tokens.len()) {
        match tokens.get(k) {
            Some(Token::Punct('(') | Token::Punct('[')) => depth = depth.saturating_add(1),
            Some(Token::Punct(')') | Token::Punct(']')) => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    ranges.push((elem_start, k));
                    if ranges.len() == cols.len() {
                        for (col, (s, e)) in cols.into_iter().zip(ranges) {
                            close_set_assignment(tokens, Some((col, s)), e, table, segments);
                        }
                    }
                    return Some(k);
                }
            }
            Some(Token::Punct(',')) if depth == 1 => {
                ranges.push((elem_start, k));
                elem_start = k + 1;
            }
            _ => {}
        }
        k += 1;
    }
    None
}

/// [`set_param_slots`] の 1 代入の確定（右辺 `[rhs_start, rhs_end)`）。
fn close_set_assignment(
    tokens: &[Token],
    current: Option<(String, usize)>,
    rhs_end: usize,
    table: &mut HashMap<usize, String>,
    segments: &mut Vec<ExprSegment>,
) {
    let Some((col, rhs_start)) = current else {
        return;
    };
    let Some(slice) = tokens.get(rhs_start..rhs_end) else {
        return;
    };
    if matches!(slice, [Token::Param(_)]) {
        table.insert(rhs_start, col);
    } else if slice.iter().any(|t| matches!(t, Token::Param(_))) {
        segments.push(ExprSegment {
            target: ExprTarget::Set(col),
            start: rhs_start,
            end: rhs_end,
        });
    }
}

/// パターン 8（`INSERT ... ON CONFLICT ... DO UPDATE SET` の加算式）の受理範囲
/// `(SET の次の位置, 節末の位置)` を返す（Issue #2427・SQL-49・WIRE-12 のポインタ）。
/// 先頭語が `INSERT` の文に限り、括弧深さ 0 の `ON CONFLICT` より後で最初に現れる
/// `DO UPDATE SET` の `SET` の次を開始とする（衝突対象が列リスト・`ON CONSTRAINT <名>`・
/// 省略のいずれでも通す。`ON CONSTRAINT` の `ON` は `CONFLICT` が続かないため取り違えない）。
/// 節末は、括弧深さ 0 の `WHERE`、または実句境界（`RETURNING`／`USING OPERATION_ID|PLAN`。
/// [`is_where_clause_boundary`] が判定し、列名・関数名としての出現は境界にしない）。無ければ文末。
fn upsert_set_region(tokens: &[Token]) -> Option<(usize, usize)> {
    if !ident_eq_ignore_case(tokens.first(), "INSERT") {
        return None;
    }
    let mut depth: usize = 0;
    let mut seen_conflict = false;
    let mut start: Option<usize> = None;
    for (idx, t) in tokens.iter().enumerate() {
        match t {
            Token::Punct('(') | Token::Punct('[') => depth = depth.saturating_add(1),
            Token::Punct(')') | Token::Punct(']') => depth = depth.saturating_sub(1),
            _ if depth != 0 => {}
            Token::Keyword(crate::sql::lexer::Keyword::Where) if start.is_some() => {
                return start.map(|s| (s, idx));
            }
            Token::Ident(name)
                if start.is_some()
                    && (name.eq_ignore_ascii_case("RETURNING")
                        || name.eq_ignore_ascii_case("USING"))
                    && is_where_clause_boundary(tokens, idx, false) =>
            {
                return start.map(|s| (s, idx));
            }
            Token::Ident(name) if start.is_none() => {
                if !seen_conflict {
                    if name.eq_ignore_ascii_case("ON")
                        && ident_eq_ignore_case(tokens.get(idx.saturating_add(1)), "CONFLICT")
                    {
                        seen_conflict = true;
                    }
                } else if name.eq_ignore_ascii_case("DO")
                    && ident_eq_ignore_case(tokens.get(idx.saturating_add(1)), "UPDATE")
                    && ident_eq_ignore_case(tokens.get(idx.saturating_add(2)), "SET")
                {
                    start = Some(idx.saturating_add(3));
                }
            }
            _ => {}
        }
    }
    // 末尾の文終端 `;` は節の一部ではないため領域から除く（`... n + $1;` を受理する）。
    let mut end = tokens.len();
    while end > 0 && matches!(tokens.get(end.saturating_sub(1)), Some(Token::Punct(';'))) {
        end = end.saturating_sub(1);
    }
    start.map(|s| (s, end.max(s)))
}

/// パターン 8 の走査。[`upsert_set_region`] の領域を前向きに 1 パスで走り、括弧深さ 0 の
/// `(SET|,) <列> = <同じ列> + $n (,|節末)` の `$n` のトークン添字から代入先列名への表を返す。
/// 左右の列が異なる形・`$n + <列>`・`+` の後ろに続きがある形・`-$n`・`::` 付きは登録しない
/// （位置検査で `42601`）。`$n` 単独の右辺（`SET a = $n`）も登録しない（スコープ外）。
/// 左右の列名は後段の許可リストパーサーと同じく文字列の完全一致で比べる。
fn upsert_add_param_slots(tokens: &[Token], start: usize, end: usize) -> HashMap<usize, String> {
    let mut table: HashMap<usize, String> = HashMap::new();
    let end = end.min(tokens.len());
    let mut depth: usize = 0;
    let mut k = start;
    while k < end {
        match tokens.get(k) {
            Some(Token::Punct('(') | Token::Punct('[')) => depth = depth.saturating_add(1),
            Some(Token::Punct(')') | Token::Punct(']')) => depth = depth.saturating_sub(1),
            _ => {}
        }
        let is_separator =
            depth == 0 && (k == start || matches!(tokens.get(k), Some(Token::Punct(','))));
        if is_separator {
            // 代入の先頭位置（`SET` 直後はその位置自体、2 件目以降は `,` の次）。
            let head = if k == start { k } else { k.saturating_add(1) };
            if let (
                Some(Token::Ident(col) | Token::QuotedNull(col)),
                Some(Token::Punct('=')),
                Some(Token::Ident(lhs) | Token::QuotedNull(lhs)),
                Some(Token::Punct('+')),
                Some(Token::Param(_)),
            ) = (
                tokens.get(head),
                tokens.get(head.saturating_add(1)),
                tokens.get(head.saturating_add(2)),
                tokens.get(head.saturating_add(3)),
                tokens.get(head.saturating_add(4)),
            ) {
                let param_idx = head.saturating_add(4);
                let after = param_idx.saturating_add(1);
                let closes = after >= end || matches!(tokens.get(after), Some(Token::Punct(',')));
                if col == lhs && closes {
                    table.insert(param_idx, col.clone());
                }
            }
        }
        k = k.saturating_add(1);
    }
    table
}

/// `$n` の位置判定表（パターン 5〜8）。[`validate_param_positions`] と
/// [`infer_param_positions`] が共有する（境界判定がずれる余地をなくす）。
struct ParamLayout {
    /// パターン 5: `$n` のトークン添字 → VALUES 行内の列序数。
    values_slots: HashMap<usize, usize>,
    /// パターン 6: `$n` のトークン添字 → 代入先列名。
    set_slots: HashMap<usize, String>,
    /// パターン 7: `$n` を含む式セグメント（トークン添字の昇順・互いに重ならない）。
    segments: Vec<ExprSegment>,
    /// パターン 8: `$n` のトークン添字 → `ON CONFLICT DO UPDATE SET` 加算式の代入先列名
    /// （Issue #2427）。
    upsert_add_slots: HashMap<usize, String>,
    /// パターン 9: `$n` のトークン添字 → `SELECT` の `WHERE` 非等価・`BETWEEN` の分類（Issue #2430）。
    where_noneq_slots: HashMap<usize, WhereParamShape>,
}

impl ParamLayout {
    fn build(tokens: &[Token]) -> Self {
        let (values_slots, mut segments) = match values_region_bounds(tokens) {
            Some((start, end)) => values_param_slots(tokens, start, end),
            None => (HashMap::new(), Vec::new()),
        };
        let (set_slots, set_segments) = match set_region(tokens) {
            Some((start, end)) => set_param_slots(tokens, start, end),
            None => (HashMap::new(), Vec::new()),
        };
        // INSERT と UPDATE の領域は排他（先頭語が異なる）。
        segments.extend(set_segments);
        // パターン 8 は INSERT の ON CONFLICT 側。VALUES 領域は `ON` で終わるため重ならない。
        let upsert_add_slots = match upsert_set_region(tokens) {
            Some((start, end)) => upsert_add_param_slots(tokens, start, end),
            None => HashMap::new(),
        };
        Self {
            values_slots,
            set_slots,
            segments,
            upsert_add_slots,
            where_noneq_slots: where_noneq_param_slots(tokens),
        }
    }

    /// トークン添字 `i` を含む式セグメントの添字（無ければ `None`）。
    /// セグメントは昇順・非重複のため二分探索で引く。
    fn segment_index_at(&self, i: usize) -> Option<usize> {
        let idx = self.segments.partition_point(|seg| seg.end <= i);
        self.segments
            .get(idx)
            .filter(|seg| seg.start <= i && i < seg.end)
            .map(|_| idx)
    }
}

/// パターン 7 の式セグメント（`sql::param_infer` が型推論に使う）を返す。
/// [`infer_param_positions`] の `ParamPosition::InExpr(i)` の `i` は本戻り値の添字。
pub(crate) fn expr_param_segments(tokens: &[Token]) -> Vec<ExprSegment> {
    let tokens = &*super::lexer::time_words_as_names(tokens);
    // `MERGE` は式の内側の `$n` を受理しない（Issue #3352。`sql::params_merge`）。
    if crate::sql::allowlist::looks_like_merge(tokens) {
        return Vec::new();
    }
    ParamLayout::build(tokens).segments
}

/// 最上位（括弧の外）の `HAVING` 句の添字。[`window_having_param`] の拒否専用の判定で、
/// 直前が被演算子を要求するトークンでない限り句とみなす（式終端の列挙漏れで fail-open にしない）。
fn window_having_clause(tokens: &[Token]) -> Option<usize> {
    let mut depth = 0usize;
    tokens.iter().enumerate().find_map(|(i, token)| {
        match token {
            Token::Punct('(') => depth = depth.saturating_add(1),
            Token::Punct(')') => depth = depth.saturating_sub(1),
            Token::Ident(name) if depth == 0 && name.eq_ignore_ascii_case("HAVING") => {
                let prev = i.checked_sub(1).and_then(|p| tokens.get(p))?;
                if !awaits_operand(prev) && tokens.get(i + 1).is_some_and(starts_expr) {
                    return Some(i);
                }
            }
            _ => {}
        }
        None
    })
}

/// 直後に被演算子（名前）が要るトークンか。`_` を置かず、追加した variant の扱いを必ず決めさせる。
fn awaits_operand(token: &Token) -> bool {
    match token {
        Token::Keyword(_) => true,
        // 文脈語のうち、直後に被演算子が要るもの（字句解析では `Ident`）。
        Token::Ident(name) => [
            "AS", "OR", "NOT", "CASE", "WHEN", "THEN", "ELSE", "LIKE", "ILIKE", "BETWEEN", "TO",
            "ESCAPE",
        ]
        .iter()
        .any(|w| name.eq_ignore_ascii_case(w)),
        Token::Punct(c) => !matches!(c, ')' | ']'),
        Token::QuotedBoolWord(_)
        | Token::QuotedCollationName(_)
        | Token::QuotedDollarUser
        | Token::QuotedNull(_)
        | Token::StringLiteral(_)
        | Token::Number(_)
        | Token::QualifiedIdent { .. }
        | Token::QualifiedStar { .. }
        | Token::Param(_)
        | Token::SessionValue(_)
        | Token::TimeValue(_) => false,
        Token::NamedArgArrow
        | Token::Arrow
        | Token::ArrowText
        | Token::HashArrow
        | Token::HashArrowText
        | Token::HashMinus
        | Token::JsonContains
        | Token::JsonPathExists
        | Token::JsonPathMatch
        | Token::JsonContainedBy
        | Token::JsonExists
        | Token::JsonExistsAny
        | Token::JsonExistsAll
        | Token::ArrayOverlap
        | Token::RegexMatch
        | Token::RegexMatchCi
        | Token::RegexNotMatch
        | Token::RegexNotMatchCi
        | Token::TypeCast
        | Token::Concat
        | Token::DistanceOp(_)
        | Token::BitDistanceOp(_)
        | Token::Le
        | Token::Ge => true,
    }
}

/// `HAVING` の条件式の先頭になれるトークンか。
fn starts_expr(token: &Token) -> bool {
    match token {
        Token::Ident(name) => !["GROUP", "OFFSET", "FETCH", "AS"]
            .iter()
            .any(|w| name.eq_ignore_ascii_case(w)),
        Token::Number(_)
        | Token::StringLiteral(_)
        | Token::QuotedBoolWord(_)
        | Token::QuotedNull(_)
        | Token::QualifiedIdent { .. }
        | Token::SessionValue(_)
        | Token::Param(_)
        | Token::Punct('(' | '-' | '+') => true,
        _ => false,
    }
}

/// ウィンドウ項目を持ち最上位の `GROUP BY` が無い `SELECT` で、`HAVING` より後ろにある `$n` の番号。
/// ウィンドウ項目の判定は名前付きウィンドウ（`OVER w`）の展開後に行う。`$n` の走査は元の列に対して行う
/// （展開は `WINDOW` 句の本体を移すため）。展開の失敗は「ウィンドウなし」にせず返す。
fn window_having_param(tokens: &[Token]) -> Result<Option<u16>, SqlSurfaceError> {
    use crate::sql::allowlist as al;
    if !matches!(tokens.first(), Some(Token::Keyword(Keyword::Select)))
        || al::has_top_level_group_by(tokens)
    {
        return Ok(None);
    }
    let Some(param) = window_having_clause(tokens)
        .and_then(|having| tokens.get(having..))
        .and_then(|tail| {
            tail.iter().find_map(|t| match t {
                Token::Param(n) => Some(*n),
                _ => None,
            })
        })
    else {
        return Ok(None);
    };
    let expanded = crate::sql::window_clause::expand_named_windows(tokens)?;
    Ok(al::tokens_contain_window_over(&expanded).then_some(param))
}

/// `tokens` 中の `Token::Param` がすべて許可位置に収まっていることを検証し、
/// 文が要求するパラメータ数（最大の `$n` 番号。1 始まり。`$n` が 1 つも
/// 無ければ 0）を返す。
///
/// - 許可位置以外に現れた `$n` は [`SqlSurfaceError::unsupported`]（`42601`）。
/// - `$n` の番号が [`MAX_PARAMS`] を超える場合は
///   [`SqlSurfaceError::payload_too_large`]（`54000`）。
pub fn validate_param_positions(tokens: &[Token]) -> Result<u16, SqlSurfaceError> {
    let tokens = &*super::lexer::time_words_as_names(tokens);
    // SQL-79・Issue #3352: `MERGE` は `WHEN` 句ごとに SET／VALUES を持つため、専用の走査に閉じる
    // （汎用の位置規則は広げない。他の文の判定は変えない）。
    if crate::sql::allowlist::looks_like_merge(tokens) {
        return crate::sql::params_merge::validate(tokens);
    }
    // WIRE-15・TASK-218: カーソル（`DECLARE`/`FETCH`/`CLOSE`）は `$n` 束縛を
    // 本バージョンのスコープ外として一律拒否する（fail-closed。範囲を縮小）。
    // 特に `DECLARE ... FOR SELECT ... WHERE col = $1` は、後段のパターン 4
    // （`WHERE` 等価述語）判定が文の先頭語を見ずに `WHERE` キーワードの位置
    // だけで判定するため、ここで先頭語を見て弾かないと DECLARE の内側 SELECT
    // 経由で誤って受理されてしまう。
    if matches!(
        tokens.first(),
        Some(Token::Ident(name))
            if name.eq_ignore_ascii_case("DECLARE")
                || name.eq_ignore_ascii_case("FETCH")
                || name.eq_ignore_ascii_case("MOVE")
                || name.eq_ignore_ascii_case("CLOSE")
    ) && tokens.iter().any(|t| matches!(t, Token::Param(_)))
    {
        return Err(SqlSurfaceError::unsupported(
            "parameter placeholders are not supported in cursor statements",
        ));
    }

    // TASK-213・SQL-29 (b)（Issue #928）: `WITH`（非再帰 CTE）を先頭語に持つ文は
    // `$n` を含む場合、一律拒否する（カーソルと同じ fail-closed 方針）。
    // 理由: 本モジュールのパターン判定（特にパターン 4「WHERE 等価」）は
    // 文の先頭語を見ずトークン列上の位置だけで許可位置を判定するが、CTE を
    // 含む文では `sql::cte::resolve_relation` が CTE の `WHERE` 述語を主クエリの
    // 述語の前へ挿入する（`build_scan_from_resolved`）ため、束縛時に `$n` の
    // 対応先が組み立て後の述語列とトークン列上の位置とでずれる恐れがある。
    if matches!(
        tokens.first(),
        Some(Token::Ident(name)) if name.eq_ignore_ascii_case("WITH")
    ) && tokens.iter().any(|t| matches!(t, Token::Param(_)))
    {
        return Err(SqlSurfaceError::unsupported(
            "parameter placeholders are not supported in WITH statements",
        ));
    }

    // Issue #3324（SQL-62 (7)）: LATERAL 派生表の本文の WHERE の最上位の連言に置いた
    // `<内側列> <比較> $n`・`BETWEEN $a AND $b` だけを受理する。この形の文では、全 `$n` が受理位置に
    // あることを要求し（外側の WHERE・投影・ON・LIMIT 等の `$n` は `42601`）、後続の位置判定
    // （`where_region` は最初の WHERE を指すため、外側の無修飾列の等価を誤受理しうる）には進まない。
    if tokens.iter().any(|t| matches!(t, Token::Param(_))) {
        if let Some(layout) = lateral_param_layout(tokens) {
            let mut max_index: u16 = 0;
            for (i, t) in tokens.iter().enumerate() {
                let Token::Param(n) = t else { continue };
                if !layout.slots.contains_key(&i) {
                    return Err(SqlSurfaceError::unsupported(format!(
                        "parameter placeholder ${n} is not supported at this position"
                    )));
                }
                if matches!(tokens.get(i.saturating_add(1)), Some(Token::TypeCast)) {
                    return Err(SqlSurfaceError::unsupported(format!(
                        "parameter placeholder ${n} followed by '::' is not supported at this position"
                    )));
                }
                max_index = max_index.max(*n);
            }
            if max_index > MAX_PARAMS {
                return Err(SqlSurfaceError::payload_too_large(format!(
                    "parameter number ${max_index} exceeds the allowed maximum (${MAX_PARAMS})"
                )));
            }
            return Ok(max_index);
        }
    }

    // Issue #4532: 派生表を含む文は、全 `$n` が受理位置（`derived_join_param_layout`）にあるときだけ通す。
    // それ以外は下の一律拒否（`42601`）に任せる。
    if let Some(layout) = derived_join_param_layout(tokens) {
        let mut max_index: u16 = 0;
        let all_accepted = tokens.iter().enumerate().all(|(i, t)| match t {
            Token::Param(n) => {
                max_index = max_index.max(*n);
                layout.slots.contains_key(&i)
            }
            _ => true,
        });
        if all_accepted {
            if max_index > MAX_PARAMS {
                return Err(SqlSurfaceError::payload_too_large(format!(
                    "parameter number ${max_index} exceeds the allowed maximum (${MAX_PARAMS})"
                )));
            }
            return Ok(max_index);
        }
    }

    // SQL-62・Issue #1866: FROM の派生表を含む文も `$n` を一律拒否する（fail-closed）。内側の述語が
    // 外側の述語の前へ合成され、パターン 4 のトークン位置と束縛先がずれうるため（`WITH` と同じ理由）。
    if matches!(tokens.first(), Some(Token::Keyword(Keyword::Select)))
        && tokens.iter().any(|t| matches!(t, Token::Param(_)))
        && crate::sql::derived_table::contains_derived_table(tokens)
    {
        return Err(SqlSurfaceError::unsupported(
            "parameter placeholders are not supported in statements with derived tables",
        ));
    }

    // Issue #2058（SQL-76 (1)）: `EXPLAIN ( <オプション> ) <文>` は先頭の次が `(` になり、下の
    // `EXPLAIN` 前置の JOIN・集合演算・CTE・部分クエリのガードが偽になって素通りする（その後 parse 段が
    // オプションを剥いで受理してしまう）。`$n` との併用は受理を後続に譲り、fail-closed に拒否する。
    // Issue #2054: 前置形 `EXPLAIN ANALYZE|VERBOSE <文>` も同じ理由で拒否する。
    if crate::sql::explain_options::has_explain_modifiers(tokens)
        && tokens.iter().any(|t| matches!(t, Token::Param(_)))
    {
        return Err(SqlSurfaceError::unsupported(
            "parameter placeholders are not supported in EXPLAIN with options",
        ));
    }

    // Issue #925（SQL-28・RLS-10、TASK-212）: JOIN 文も一律拒否する
    // （fail-closed。カーソル・`WITH` と同じ方針）。理由: `where_equality_
    // literal_is_param`（パターン 4）は `Ident '='` の形しか数えず、JOIN の
    // WHERE 述語が束縛時に左右いずれかの `ValidatedScan::where_predicates` へ
    // 分かれてプッシュダウンされるため、トークン列上のフラグ位置と束縛後の
    // 述語列の対応付けが保証できない（Issue #925 §2.7・対象外事項）。
    // Issue #2046: `EXPLAIN` 前置の JOIN も同じ理由で拒否する（`looks_like_join` は先頭 `SELECT` を
    // 要求するため、先頭の `EXPLAIN` を 1 トークン剥がして判定する。fail-closed）。
    let join_tokens = match tokens.first() {
        Some(Token::Ident(w)) if w.eq_ignore_ascii_case("EXPLAIN") => {
            tokens.get(1..).unwrap_or(&[])
        }
        _ => tokens,
    };
    if (crate::sql::allowlist::looks_like_join(join_tokens)
        || qualified_first_table_joins(join_tokens))
        && tokens.iter().any(|t| matches!(t, Token::Param(_)))
    {
        return Err(SqlSurfaceError::unsupported(
            "parameter placeholders are not supported in JOIN statements",
        ));
    }

    // Issue #2047: `EXPLAIN` 前置の集合演算も `$n` を拒否する（fail-closed）。EXPLAIN 経路では
    // 枝ごとの WHERE 等価フラグ・型推論・置換の対応を検証できていないため、受理は後続に譲る
    // （非 EXPLAIN の集合演算は従来どおり枝ごとのフラグで受理する）。
    if matches!(tokens.first(), Some(Token::Ident(w)) if w.eq_ignore_ascii_case("EXPLAIN"))
        && tokens.iter().any(|t| matches!(t, Token::Param(_)))
        && has_set_operator_branch(join_tokens)
    {
        return Err(SqlSurfaceError::unsupported(
            "parameter placeholders are not supported in EXPLAIN of set operations",
        ));
    }

    // Issue #2048: `EXPLAIN` 前置の `WITH`・FROM の派生表・部分クエリ（`( SELECT`／`( WITH`）に `$n` を
    // 含む文も拒否する（fail-closed）。上の `WITH`・派生表の拒否は先頭語が `EXPLAIN` だと効かず、
    // EXPLAIN 経路では畳み込み・内側の述語と `$n` の対応を検証できていないため、受理は後続に譲る
    // （非 EXPLAIN の同じ文の挙動は変えない）。
    if matches!(tokens.first(), Some(Token::Ident(w)) if w.eq_ignore_ascii_case("EXPLAIN"))
        && tokens.iter().any(|t| matches!(t, Token::Param(_)))
    {
        let with_head =
            matches!(join_tokens.first(), Some(Token::Ident(w)) if w.eq_ignore_ascii_case("WITH"));
        let has_subquery_paren = join_tokens.windows(2).any(|w| {
            matches!(w[0], Token::Punct('('))
                && (matches!(w[1], Token::Keyword(Keyword::Select))
                    || matches!(&w[1], Token::Ident(n) if n.eq_ignore_ascii_case("WITH")))
        });
        if with_head
            || has_subquery_paren
            || crate::sql::derived_table::contains_derived_table(join_tokens)
        {
            return Err(SqlSurfaceError::unsupported(
                "parameter placeholders are not supported in EXPLAIN of statements with CTEs or subqueries",
            ));
        }
    }

    // Issue #2051: `EXPLAIN INSERT` に `$n` を含む文は拒否する（fail-closed）。EXPLAIN 経路は値の束縛を
    // 行わず、`$n` の位置と束縛後の行の対応を検証できていないため、受理は後続に譲る
    // （非 EXPLAIN の `INSERT` の `$n` は従来どおり）。
    if matches!(tokens.first(), Some(Token::Ident(w)) if w.eq_ignore_ascii_case("EXPLAIN"))
        && ident_eq_ignore_case(tokens.get(1), "INSERT")
        && tokens.iter().any(|t| matches!(t, Token::Param(_)))
    {
        return Err(SqlSurfaceError::unsupported(
            "parameter placeholders are not supported in EXPLAIN of INSERT statements",
        ));
    }

    // Issue #4622: `GROUP BY` の無いウィンドウ併用文は `WHERE` 領域が `HAVING` の中まで延び、
    // `HAVING` 内の `$n` は Describe のダミー値で失敗する。`GROUP BY` がある文と同じく拒否する。
    if let Some(n) = window_having_param(tokens)? {
        return Err(SqlSurfaceError::unsupported(format!(
            "parameter placeholder ${n} is not supported at this position"
        )));
    }

    // パターン 4（WHERE 等価）の受理範囲は [`where_region`] が単一情報源として
    // 判定する（[`where_equality_literal_is_param`] も同じ境界判定を再利用し、
    // 両関数間で境界判定がずれる余地をなくす）。`SET`（statement 全体）である
    // 場合は `WHERE` を含まないため自然に対象外になる。
    let (where_idx, where_region_end) = match where_region(tokens) {
        Some((start, end)) => (Some(start), Some(end)),
        None => (None, None),
    };

    // パターン 5〜7（INSERT VALUES・UPDATE SET）は 1 パスの表で判定する
    // （`$n` ごとの再走査をしない。二次時間防止）。
    let layout = ParamLayout::build(tokens);

    let joined_dml = is_joined_dml(tokens);
    // Issue #3297: 結合 DML の WHERE の `$n` は、`OR`・括弧を含まない連言（深さ 0 の `AND` 区切り）の
    // 等価葉に限る。Describe 用ダミーフラグを連言分ごとに振り分ける前提で、対応を保証できる形だけを
    // 受理し、それ以外は `42601`（fail-closed）。
    let joined_where_has_or = joined_dml
        && where_idx.zip(where_region_end).is_some_and(|(start, end)| {
            tokens
                .get(start..end)
                .unwrap_or(&[])
                .iter()
                .any(|t| matches!(t, Token::Ident(w) if w.eq_ignore_ascii_case("OR")))
        });
    let joined_paren_depth: Vec<usize> = if joined_dml {
        let mut d: usize = 0;
        tokens
            .iter()
            .map(|t| {
                match t {
                    Token::Punct('(') => d = d.saturating_add(1),
                    Token::Punct(')') => d = d.saturating_sub(1),
                    _ => {}
                }
                d
            })
            .collect()
    } else {
        Vec::new()
    };
    let mut max_index: u16 = 0;
    for (i, token) in tokens.iter().enumerate() {
        let Token::Param(n) = token else { continue };
        let n = *n;
        max_index = max_index.max(n);

        let prev1 = tokens.get(i.wrapping_sub(1));
        let prev2 = i.checked_sub(2).and_then(|j| tokens.get(j));
        let prev3 = i.checked_sub(3).and_then(|j| tokens.get(j));
        let next1 = tokens.get(i + 1);

        // パターン 1: `<col> <=> $n`。
        let is_distance = matches!(prev1, Some(Token::DistanceOp(_)));

        // パターン 2: `USING PLAN($n)`。
        let is_using_plan = ident_eq_ignore_case(prev3, "USING")
            && ident_eq_ignore_case(prev2, "PLAN")
            && matches!(prev1, Some(Token::Punct('(')))
            && matches!(next1, Some(Token::Punct(')')));

        // パターン 3: `USING OPERATION_ID $n`。
        let is_operation_id =
            ident_eq_ignore_case(prev2, "USING") && ident_eq_ignore_case(prev1, "OPERATION_ID");

        // パターン 4: `WHERE` 節内の `<ident> = $n`。
        let is_where_equality = where_idx.is_some_and(|start| {
            let end = where_region_end.unwrap_or(tokens.len());
            i > start
                && i < end
                && matches!(prev1, Some(Token::Punct('=')))
                && (matches!(prev2, Some(Token::Ident(_) | Token::QuotedNull(_)))
                    // Issue #3297: 結合 DML の WHERE の `<公開名>.<列> = $n`。
                    || (joined_dml && matches!(prev2, Some(Token::QualifiedIdent { .. }))))
                && (!joined_dml
                    || (!joined_where_has_or && joined_paren_depth.get(i).copied() == Some(0)))
        });

        // パターン 9: `SELECT` の `WHERE` 内の非等価比較・`BETWEEN`（Issue #2430）。
        let is_where_noneq = !joined_dml && layout.where_noneq_slots.contains_key(&i);

        // パターン 5: `INSERT ... VALUES (...)` の行内リテラル位置。
        let is_insert_value = layout.values_slots.contains_key(&i);

        // パターン 6: `UPDATE ... SET <col> = $n`（右辺全体が `$n` 単独の位置のみ）。
        let is_update_set_value = layout.set_slots.contains_key(&i);

        // パターン 7: SET 右辺／VALUES 要素の式の内側（Issue #1546）。型を決められない
        // 場合の `42P18` は Parse の型推論段が返す（ここは構造上の受理だけを判定する）。
        let is_in_expr = layout.segment_index_at(i).is_some();

        // パターン 8: `ON CONFLICT ... DO UPDATE SET <col> = <col> + $n`（Issue #2427）。
        let is_upsert_add = layout.upsert_add_slots.contains_key(&i);

        // `SELECT` 内の `nextval($n)`・`currval($n)` の唯一の引数（Issue #4211）。Bind が文字列
        // リテラルへ置換して再解析するため、名前の解決は簡易クエリと同じ実行段が行う。
        let is_sequence_arg = is_sequence_arg_at(tokens, i);

        // Issue #1593: パターン 1〜4 の `$n` に `::` が続く形（`WHERE id = $1::int`・
        // `<=> $1::vector` 等）は許可しない。構文段で構造葉でなくなる述語と序数カウンタを
        // ずらさないための fail-closed（型推論は式の内側のパターン 7 だけが担う）。
        if matches!(next1, Some(Token::TypeCast))
            && (is_distance || is_using_plan || is_operation_id || is_where_equality)
        {
            return Err(SqlSurfaceError::unsupported(format!(
                "parameter placeholder ${n} followed by '::' is not supported at this position"
            )));
        }

        if !(is_distance
            || is_using_plan
            || is_operation_id
            || is_where_equality
            || is_where_noneq
            || is_insert_value
            || is_update_set_value
            || is_in_expr
            || is_upsert_add
            || is_sequence_arg
            || is_set_config_value_at(tokens, i))
        {
            return Err(SqlSurfaceError::unsupported(format!(
                "parameter placeholder ${n} is not supported at this position"
            )));
        }
    }

    if max_index > MAX_PARAMS {
        return Err(SqlSurfaceError::payload_too_large(format!(
            "parameter number ${max_index} exceeds the allowed maximum (${MAX_PARAMS})"
        )));
    }

    Ok(max_index)
}

/// `tokens[i]` の `$n` が、`SELECT` 内の `nextval($n)`・`currval($n)` の唯一の引数か（Issue #4211）。
fn is_sequence_arg_at(tokens: &[Token], i: usize) -> bool {
    let at = |d: usize| i.checked_sub(d).and_then(|j| tokens.get(j));
    matches!(tokens.first(), Some(Token::Keyword(Keyword::Select)))
        && matches!(at(2), Some(Token::Ident(f))
            if f.eq_ignore_ascii_case("nextval") || f.eq_ignore_ascii_case("currval"))
        && matches!(at(1), Some(Token::Punct('(')))
        && matches!(tokens.get(i.saturating_add(1)), Some(Token::Punct(')')))
}

/// `tokens[i]` の `$n` が、`SELECT` 内の `set_config('<キー>', $n, ...)` の値の引数か（Issue #4528）。
/// キーが `$n` の形は対象外で、位置の拒否（`42601`）になる。
fn is_set_config_value_at(tokens: &[Token], i: usize) -> bool {
    let at = |d: usize| i.checked_sub(d).and_then(|j| tokens.get(j));
    matches!(tokens.first(), Some(Token::Keyword(Keyword::Select)))
        && matches!(at(4), Some(Token::Ident(f)) if f.eq_ignore_ascii_case("set_config"))
        && matches!(at(3), Some(Token::Punct('(')))
        && matches!(at(2), Some(Token::StringLiteral(_)))
        && matches!(at(1), Some(Token::Punct(',')))
        && matches!(tokens.get(i.saturating_add(1)), Some(Token::Punct(',')))
}

/// `$n` の出現位置の種別（型推論の入力。[`infer_param_positions`] が返す）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ParamPosition {
    /// `ORDER BY <vec列> <=> $n`（ベクトルリテラル位置）。
    Vector,
    /// `USING PLAN($n)`・`USING OPERATION_ID $n`（列に紐づかない文字列位置）。
    Text,
    /// `WHERE <列> = $n` の列名。
    WhereColumn(String),
    /// 結合 DML（`UPDATE ... FROM`／`DELETE ... USING`。Issue #3297）の `WHERE <公開名>.<列> = $n`。
    /// 型は修飾子の公開名が指す表の列から引く。
    WhereQualifiedColumn { qualifier: String, column: String },
    /// LATERAL 派生表の本文の WHERE の `<内側列> <比較> $n`（Issue #3324）。型は本文の FROM の表
    /// （`table`）の列から引く（引けなければ `Text`）。
    LateralColumn { table: String, column: String },
    /// 派生表と実表を JOIN する文の外側の WHERE の `<列> = $n`。型は候補の実表のうち列を持つものの型が
    /// すべて同じとき引く（`USING`／`NATURAL` の統合列を含む。型が食い違う・列を引けない場合と、複数の
    /// 表が持つ非対応の型は `Text`）。
    DerivedJoinColumn { tables: Vec<String>, column: String },
    /// 派生表を含む文の `<列> LIKE $n` のパターン。型は列によらず `text` で、宣言型は演算子の型として突き合わせる。
    LikePattern,
    /// `SELECT` の `WHERE` で `$n op $m`（両辺とも `$n`）の出現。型を決められない
    /// （Issue #2430。同じ番号の別の出現で決まればそれを使い、無ければ宣言型、
    /// それも無ければ `42P18`）。
    WhereIndeterminate,
    /// `INSERT ... VALUES` の行内 ordinal（0 始まり。列リストの添字に対応）。
    InsertValue(usize),
    /// `UPDATE ... SET <列> = $n` の対象列名（Issue #1544）。
    SetColumn(String),
    /// `UPDATE ... SET` 右辺／`INSERT ... VALUES` 要素の式の内側（Issue #1546）。
    /// 値は [`expr_param_segments`] が返すセグメントの添字。
    InExpr(usize),
    /// `INSERT ... ON CONFLICT ... DO UPDATE SET <列> = <列> + $n` の代入先列名
    /// （Issue #2427・SQL-49）。型は INSERT 対象表の当該列から決める。
    UpsertAddColumn(String),
    /// `MERGE ... WHEN ... THEN UPDATE SET <列> = $n` の対象の列名（Issue #3352。`sql::params_merge`）。
    MergeSetColumn(String),
    /// `MERGE ... WHEN ... THEN INSERT [(<列>, ...)] VALUES (...)` の値（Issue #3352）。`columns` は句の
    /// 列リスト（省略は `None`＝対象表の `*` 展開）、`index` は値の序数（0 始まり）。
    MergeInsertValue {
        columns: Option<Vec<String>>,
        index: usize,
    },
}

/// `$n` の型公告（`ParameterDescription` の OID 決定と、バイナリ受理可否の
/// 判定に使う。置換経路は不変——値は常に型付きリテラルトークンの置換を通る。
/// Parse の宣言型による値の検証は [`DeclaredParamType`]・[`validate_declared_value`]）。
/// [`crate::core::PreparedSql::param_types`] が返す（WIRE-12）。
#[derive(Debug, Clone, PartialEq)]
pub enum PreparedParamType {
    /// text（OID 25）として公告し、バイナリ形式も可（UTF-8 バイト恒等）。
    Text,
    /// text（OID 25）として公告するが、値の実体がベクトルのため
    /// バイナリ形式は不可（WIRE-14）。[`Self::Text`] とは統合しない。
    VectorText,
    /// スカラー列（`id` 含む）の型。wire 側が列の公告 OID・バイナリ可否を
    /// 既存の結果列と同じ規則で導出する。
    Column(crate::sql::exec::ColumnMeta),
    /// Parse で宣言された型 OID（[`DeclaredParamType`]）をそのままスロット型とする
    /// （Issue #2436・WIRE-24 ポインタ）。推論できない位置（式内 `$1 + $2` の全出現が
    /// 推論不能）と未参照番号にだけ使い、推論型がある位置では使わない。
    Declared(DeclaredParamType),
}

/// Parse の型 OID 宣言が指す「本 DB が持つ型」（Issue #2436・WIRE-24 ポインタ）。
/// wire-server が `WireType`（持つ型の単一情報源）から写像して
/// [`crate::core::EngineCore::parse_sql_prepared_with_declared`] へ渡す。長さ・精度などの
/// 制約は持たない（宣言 OID は型の種類しか表さないため）。「持つ型」の判定には使わず、
/// 第 2 の型表にはしない。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeclaredParamType {
    Int2,
    Int4,
    Int8,
    Float4,
    Float8,
    Bool,
    Text,
    Varchar,
    Bpchar,
    Numeric,
    Date,
    Timestamp,
    TimestampTz,
    Interval,
    Time,
    Bytea,
    Uuid,
    Json,
    Jsonb,
}

impl DeclaredParamType {
    /// 置換リテラル種別。整数系は `Integer`、浮動小数系は `Float`、`Bool` は `Boolean`、
    /// それ以外は文字列リテラル（束縛後の既存経路が型ごとに検証する）。
    #[deny(clippy::wildcard_enum_match_arm)]
    pub(crate) fn literal_kind(self) -> ParamLiteralKind {
        match self {
            DeclaredParamType::Int2 | DeclaredParamType::Int4 | DeclaredParamType::Int8 => {
                ParamLiteralKind::Integer
            }
            DeclaredParamType::Float4 | DeclaredParamType::Float8 => ParamLiteralKind::Float,
            DeclaredParamType::Bool => ParamLiteralKind::Boolean,
            DeclaredParamType::Text
            | DeclaredParamType::Varchar
            | DeclaredParamType::Bpchar
            | DeclaredParamType::Numeric
            | DeclaredParamType::Date
            | DeclaredParamType::Timestamp
            | DeclaredParamType::TimestampTz
            | DeclaredParamType::Interval
            | DeclaredParamType::Time
            | DeclaredParamType::Bytea
            | DeclaredParamType::Uuid
            | DeclaredParamType::Json
            | DeclaredParamType::Jsonb => ParamLiteralKind::String,
        }
    }

    /// エラー文言用の型名（値は含めない）。
    #[deny(clippy::wildcard_enum_match_arm)]
    fn name(self) -> &'static str {
        match self {
            DeclaredParamType::Int2 => "int2",
            DeclaredParamType::Int4 => "int4",
            DeclaredParamType::Int8 => "int8",
            DeclaredParamType::Float4 => "float4",
            DeclaredParamType::Float8 => "float8",
            DeclaredParamType::Bool => "bool",
            DeclaredParamType::Text => "text",
            DeclaredParamType::Varchar => "varchar",
            DeclaredParamType::Bpchar => "bpchar",
            DeclaredParamType::Numeric => "numeric",
            DeclaredParamType::Date => "date",
            DeclaredParamType::Timestamp => "timestamp",
            DeclaredParamType::TimestampTz => "timestamptz",
            DeclaredParamType::Interval => "interval",
            DeclaredParamType::Time => "time",
            DeclaredParamType::Bytea => "bytea",
            DeclaredParamType::Uuid => "uuid",
            DeclaredParamType::Json => "json",
            DeclaredParamType::Jsonb => "jsonb",
        }
    }

    /// 式の中の `$n` に割り当てられる型か（`sql::param_infer` の `is_supported_in_expr` と
    /// 同じ範囲: 整数・浮動小数・text・varchar）。範囲外は呼び出し側が `0A000` にする。
    pub(crate) fn is_supported_in_expr(self) -> bool {
        matches!(
            self,
            DeclaredParamType::Int2
                | DeclaredParamType::Int4
                | DeclaredParamType::Int8
                | DeclaredParamType::Float4
                | DeclaredParamType::Float8
                | DeclaredParamType::Text
                | DeclaredParamType::Varchar
        )
    }
}

/// Bind 値（text 形式の正規テキスト）を宣言型として検証する（Issue #2436・WIRE-24
/// ポインタ）。整数系は既存の整数文法＋型の値域（不正 `22P02`／範囲外 `22003`）、
/// 浮動小数系は既存の浮動小数文法（宣言幅での有限性も確認）、`bool` は
/// [`parse_pg_bool`] で判定する。text 系と、`numeric`・日時・`bytea`・`uuid`・`json(b)`
/// は追加検証をしない（単独で呼べる検証器を第 2 の文法として持たない方針。値は束縛後の
/// 既存リテラル経路が列型に応じて検証する）。浮動小数系は宣言幅へ丸めた正規テキストを
/// `Some` で返す（呼び出し側が置換値に使う）。エラー文言は `$n` 番号と型名だけで値を含めない。
pub(crate) fn validate_declared_value(
    n: u16,
    ty: DeclaredParamType,
    value: &str,
) -> Result<Option<String>, SqlSurfaceError> {
    let name = ty.name();
    match ty {
        DeclaredParamType::Int2 | DeclaredParamType::Int4 | DeclaredParamType::Int8 => {
            let (negative, digits) = split_integer(n, value)?;
            let out_of_range = || {
                SqlSurfaceError::numeric_out_of_range(format!(
                    "value for parameter ${n} is out of range for type {name}"
                ))
            };
            // 符号付き最大値の絶対値（負側は +1 まで許す）。u128 で比較して桁あふれを避ける。
            let limit: u128 = match ty {
                DeclaredParamType::Int2 => 1 << 15,
                DeclaredParamType::Int4 => 1 << 31,
                _ => 1 << 63,
            };
            let trimmed = digits.trim_start_matches('0');
            if trimmed.len() > 39 {
                return Err(out_of_range());
            }
            let magnitude: u128 = if trimmed.is_empty() {
                0
            } else {
                trimmed.parse().map_err(|_| out_of_range())?
            };
            let max = if negative { limit } else { limit - 1 };
            if magnitude > max {
                return Err(out_of_range());
            }
            Ok(None)
        }
        DeclaredParamType::Float4 | DeclaredParamType::Float8 => {
            let body = split_float(n, value)?;
            // 字句解析器の数値文法を通った本文が宣言幅（float4 は f32、float8 は f64）で有限に
            // ならなければ範囲外。NaN／Infinity は数値文法を通らず上の `split_float` が
            // `22P02` にする（float4 と同じ既存契約）。
            let parsed = if ty == DeclaredParamType::Float4 {
                body.parse::<f32>().ok().map(f64::from)
            } else {
                body.parse::<f64>().ok()
            }
            .filter(|f| f.is_finite());
            let Some(widened) = parsed else {
                return Err(SqlSurfaceError::numeric_out_of_range(format!(
                    "value for parameter ${n} is out of range for type {name}"
                )));
            };
            let sign = if value.starts_with('-') { "-" } else { "" };
            // 宣言幅へ丸めた値を f64 の Debug 表記（最短往復表記）にして返し、置換へ渡す。
            // text 形式とバイナリ形式（復号済み）で同じ値になり、f32 は丸め済みの値を DOUBLE
            // 列でも保持する。整数値でも小数点（`1.0`）、極小・極大値は指数（`1e-40`）を残すので、
            // 再解析で整数リテラルへ型が変わらない（`$1 / $2` が整数除算にならない）。
            Ok(Some(format!("{sign}{widened:?}")))
        }
        DeclaredParamType::Bool => {
            if parse_pg_bool(value).is_none() {
                return Err(SqlSurfaceError::invalid_text_representation(format!(
                    "invalid input syntax for parameter ${n} (expected {name})"
                )));
            }
            Ok(None)
        }
        DeclaredParamType::Text
        | DeclaredParamType::Varchar
        | DeclaredParamType::Bpchar
        | DeclaredParamType::Numeric
        | DeclaredParamType::Date
        | DeclaredParamType::Timestamp
        | DeclaredParamType::TimestampTz
        | DeclaredParamType::Interval
        | DeclaredParamType::Time
        | DeclaredParamType::Bytea
        | DeclaredParamType::Uuid
        | DeclaredParamType::Json
        | DeclaredParamType::Jsonb => Ok(None),
    }
}

impl PreparedParamType {
    /// このスロットが「text 形式の値を UTF-8 恒等で受理してよい」かどうか。
    /// 数値・真偽値スロット（[`ParamLiteralKind`] が `String` 以外）は text 形式
    /// のみを UTF-8 恒等で受理する。数値・真偽値等のバイナリ形式は wire 層が
    /// 受信形式を正規テキストへ復号してから渡す（Issue #1345・WIRE-14。バイナリ値を
    /// UTF-8 として誤解釈して受理する経路は無い）。
    pub fn binds_as_text_literal(&self) -> bool {
        matches!(self.literal_kind(), ParamLiteralKind::String)
    }

    /// 置換リテラル種別（[`ParamLiteralKind`]）を導出する。`Id`・`SMALLINT`・`INTEGER`・
    /// `BIGINT` は `Integer`、`REAL`・`DOUBLE` は `Float`、`BOOLEAN` は `Boolean`、それ以外は `String`。
    pub(crate) fn literal_kind(&self) -> ParamLiteralKind {
        use crate::catalog::ColumnType;
        use crate::sql::exec::ColumnMeta;
        match self {
            PreparedParamType::Column(ColumnMeta::Id) => ParamLiteralKind::Integer,
            PreparedParamType::Column(ColumnMeta::Scalar { ty, .. }) => match ty {
                ColumnType::SmallInt | ColumnType::Integer | ColumnType::BigInt => {
                    ParamLiteralKind::Integer
                }
                ColumnType::Real | ColumnType::Double => ParamLiteralKind::Float,
                ColumnType::Boolean => ParamLiteralKind::Boolean,
                _ => ParamLiteralKind::String,
            },
            PreparedParamType::Declared(d) => d.literal_kind(),
            _ => ParamLiteralKind::String,
        }
    }
}

/// `$n` を置換するリテラルトークンの種別（Issue #1342）。
/// [`PreparedParamType::literal_kind`] が導出し、`core.rs` の Parse／Bind が
/// 型付き置換（[`substitute_dummy_typed`]・[`substitute_values_typed`]）へ渡す。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ParamLiteralKind {
    /// クォート付き文字列リテラル（既定）。
    String,
    /// 整数リテラル（`id`・`INTEGER`・`BIGINT`）。
    Integer,
    /// 浮動小数リテラル（`REAL`・`DOUBLE`。Issue #1406）。
    Float,
    /// 真偽値リテラル（`BOOLEAN`）。
    Boolean,
}

/// 型付き値（[`crate::sql::udf_call::TYPED_VALUE_PREFIX`]）で `$n` を置換するときの数値型
/// （Issue #2797・WIRE-12・SQL-24 のポインタ）。`INSERT ... VALUES` の式内 `$n` は裸の数値だと
/// 定数式の畳み込みが値の大きさで型を決めてしまい、Parse で宣言・推定した型が失われるため、
/// `core.rs` の Parse が決めた実効型をここへ写して Bind の置換に渡す。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TypedNumeric {
    Int2,
    Int4,
    Int8,
    Float4,
    Float8,
}

impl TypedNumeric {
    /// 合成識別子の末尾に付ける型名（`udf_call` の型付き値が解釈する 5 種）。
    #[deny(clippy::wildcard_enum_match_arm)]
    fn type_name(self) -> &'static str {
        match self {
            TypedNumeric::Int2 => "int2",
            TypedNumeric::Int4 => "int4",
            TypedNumeric::Int8 => "int8",
            TypedNumeric::Float4 => "float4",
            TypedNumeric::Float8 => "float8",
        }
    }

    /// 整数系か（値の文法検証を整数にするか浮動小数にするか）。
    #[deny(clippy::wildcard_enum_match_arm)]
    fn is_integer(self) -> bool {
        match self {
            TypedNumeric::Int2 | TypedNumeric::Int4 | TypedNumeric::Int8 => true,
            TypedNumeric::Float4 | TypedNumeric::Float8 => false,
        }
    }

    /// 合成識別子（`$typed:<型>`）。
    fn ident(self) -> String {
        format!(
            "{}{}",
            crate::sql::udf_call::TYPED_VALUE_PREFIX,
            self.type_name()
        )
    }

    /// 置換で 1 出現あたりに増える識別子のバイト数（`$n` 自体の値長に上乗せして上限判定する）。
    fn ident_len(self) -> usize {
        crate::sql::udf_call::TYPED_VALUE_PREFIX.len() + self.type_name().len()
    }

    /// float4 か（Bind の値を丸めた正規値へ差し替える対象）。
    fn is_float4(self) -> bool {
        self == TypedNumeric::Float4
    }

    #[deny(clippy::wildcard_enum_match_arm)]
    fn from_declared(d: DeclaredParamType) -> Option<Self> {
        match d {
            DeclaredParamType::Int2 => Some(TypedNumeric::Int2),
            DeclaredParamType::Int4 => Some(TypedNumeric::Int4),
            DeclaredParamType::Int8 => Some(TypedNumeric::Int8),
            DeclaredParamType::Float4 => Some(TypedNumeric::Float4),
            DeclaredParamType::Float8 => Some(TypedNumeric::Float8),
            DeclaredParamType::Bool
            | DeclaredParamType::Text
            | DeclaredParamType::Varchar
            | DeclaredParamType::Bpchar
            | DeclaredParamType::Numeric
            | DeclaredParamType::Date
            | DeclaredParamType::Timestamp
            | DeclaredParamType::TimestampTz
            | DeclaredParamType::Interval
            | DeclaredParamType::Time
            | DeclaredParamType::Bytea
            | DeclaredParamType::Uuid
            | DeclaredParamType::Json
            | DeclaredParamType::Jsonb => None,
        }
    }

    fn from_inferred(t: &PreparedParamType) -> Option<Self> {
        use crate::catalog::ColumnType;
        use crate::sql::exec::ColumnMeta;
        match t {
            PreparedParamType::Column(ColumnMeta::Scalar { ty, .. }) => match ty {
                ColumnType::SmallInt => Some(TypedNumeric::Int2),
                ColumnType::Integer => Some(TypedNumeric::Int4),
                ColumnType::BigInt => Some(TypedNumeric::Int8),
                ColumnType::Real => Some(TypedNumeric::Float4),
                ColumnType::Double => Some(TypedNumeric::Float8),
                _ => None,
            },
            PreparedParamType::Declared(d) => Self::from_declared(*d),
            _ => None,
        }
    }

    /// `$n` の実効型。宣言型があれば宣言型を優先し（PostgreSQL で宣言した型がパラメータの型に
    /// なるのと同じ）、無ければ推論型。数値型でなければ `None`（従来の裸の置換のまま）。
    pub(crate) fn effective(
        declared: Option<DeclaredParamType>,
        inferred: Option<&PreparedParamType>,
    ) -> Option<Self> {
        match declared {
            Some(d) => Self::from_declared(d),
            None => inferred.and_then(Self::from_inferred),
        }
    }
}

/// `INSERT ... VALUES` の式内（パターン 7）にある `$n` のトークン添字から、型付き値で置換する
/// 数値型への表（Issue #2797）。Parse が 1 度だけ構築して [`crate::core::PreparedSql`] に持たせ、
/// Bind の置換・正規化・上限計上が共有する。`$n` 単独の要素（パターン 5）、`SET` 右辺・UPSERT・
/// `WHERE` の `$n`、直後が `::` の `$n` は含めず、従来の置換のままにする。
#[derive(Debug, Clone, Default)]
pub(crate) struct TypedPositions {
    /// 対象位置が無い文（大多数）で `PreparedSql` を大きくしないよう、表は間接保持する
    /// （wire-server の `large_enum_variant` を避ける）。
    at: Option<std::sync::Arc<HashMap<usize, TypedNumeric>>>,
}

impl TypedPositions {
    /// `typed`（`$n` の実効型を番号順に並べたもの）から、型付き置換の対象位置を求める。
    pub(crate) fn build(tokens: &[Token], typed: &[Option<TypedNumeric>]) -> Self {
        if typed.iter().all(Option::is_none) {
            return Self::default();
        }
        let layout = ParamLayout::build(tokens);
        let mut at = HashMap::new();
        for (i, token) in tokens.iter().enumerate() {
            let Token::Param(n) = token else { continue };
            let Some(ty) = usize::from(*n)
                .checked_sub(1)
                .and_then(|k| typed.get(k))
                .copied()
                .flatten()
            else {
                continue;
            };
            let in_insert_expr = layout
                .segment_index_at(i)
                .and_then(|idx| layout.segments.get(idx))
                .is_some_and(|seg| matches!(seg.target, ExprTarget::Insert(_)));
            let cast_follows = matches!(tokens.get(i + 1), Some(Token::TypeCast));
            if in_insert_expr && !cast_follows {
                at.insert(i, ty);
            }
        }
        Self {
            at: (!at.is_empty()).then(|| std::sync::Arc::new(at)),
        }
    }

    fn get(&self, i: usize) -> Option<TypedNumeric> {
        self.at.as_ref()?.get(&i).copied()
    }

    /// 型付き置換の対象位置が 1 つも無いか。
    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.at.is_none()
    }

    /// 番号 `n`（1 始まり）の `$n` が、型付き置換される位置で float4 になるか。
    pub(crate) fn slot_is_float4(&self, tokens: &[Token], n: u16) -> bool {
        self.at.iter().flat_map(|m| m.iter()).any(|(i, ty)| {
            ty.is_float4() && matches!(tokens.get(*i), Some(Token::Param(m)) if *m == n)
        })
    }
}

/// 整数文法（`-?[0-9]+`）の判定。符号の有無と数字列を返す。置換
/// （[`integer_literal_tokens`]）と宣言型検証（[`validate_declared_value`]）で共有する。
fn split_integer(n: u16, value: &str) -> Result<(bool, &str), SqlSurfaceError> {
    let (negative, digits) = match value.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, value),
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err(SqlSurfaceError::invalid_text_representation(format!(
            "invalid input syntax for parameter ${n} (expected integer)"
        )));
    }
    Ok((negative, digits))
}

/// 浮動小数文法の判定（先頭の `-` を 1 個剥がした本文を返す）。
/// [`float_literal_tokens`] と [`validate_declared_value`] で共有する。
fn split_float(n: u16, value: &str) -> Result<&str, SqlSurfaceError> {
    let body = value.strip_prefix('-').unwrap_or(value);
    if !lexer::is_single_number_literal(body) {
        return Err(SqlSurfaceError::invalid_text_representation(format!(
            "invalid input syntax for parameter ${n} (expected floating-point number)"
        )));
    }
    Ok(body)
}

/// `value` を整数リテラルのトークン列へ変換する（`-?[0-9]+` のみ受理）。
/// 負値は字句解析器と同じく `Punct('-')` + `Number`。
fn integer_literal_tokens(n: u16, value: &str) -> Result<Vec<Token>, SqlSurfaceError> {
    let (negative, digits) = split_integer(n, value)?;
    let mut out = Vec::with_capacity(2);
    if negative {
        out.push(Token::Punct('-'));
    }
    out.push(Token::Number(digits.to_string()));
    Ok(out)
}

/// `value` を浮動小数リテラルのトークン列へ変換する（Issue #1406）。先頭の `-` を
/// 1 個だけ剥がして `Punct('-')` とし、残りが字句解析器の数値トークン 1 個に完全一致
/// する場合のみ `Number` を出す（[`lexer::is_single_number_literal`]）。不正値の
/// エラーに値本文は含めない。値域外（REAL への `1e40` 等）は束縛後の既存経路が
/// リテラル形と同じコードで拒否する。
fn float_literal_tokens(n: u16, value: &str) -> Result<Vec<Token>, SqlSurfaceError> {
    let body = split_float(n, value)?;
    let negative = value.starts_with('-');
    let mut out = Vec::with_capacity(2);
    if negative {
        out.push(Token::Punct('-'));
    }
    out.push(Token::Number(body.to_string()));
    Ok(out)
}

/// PostgreSQL の `boolin` 互換の真偽値表記（前後の ASCII 空白除去・大文字小文字無視・
/// `true`／`yes` の接頭辞・`on`・`1`、`false`／`no` の接頭辞・`off`・`of`・`0`。`o` 単独は
/// 曖昧なので拒否）を解釈する。Prepared の BOOLEAN 位置の `$n`（[`boolean_literal_tokens`]）と、
/// 比較述語の BOOLEAN 列 × 文字列リテラル（`sql::parser` の `declarative_leaf_to_filter`。
/// Issue #1408・SQL-24）が同じ文法を共有するための単一実装。解釈できなければ `None`。
pub(crate) fn parse_pg_bool(value: &str) -> Option<bool> {
    let lowered = value
        .trim_matches(|c: char| c.is_ascii_whitespace())
        .to_ascii_lowercase();
    let is_prefix_of = |full: &str| !lowered.is_empty() && full.starts_with(lowered.as_str());
    if lowered == "1" || is_prefix_of("true") || is_prefix_of("yes") || lowered == "on" {
        Some(true)
    } else if lowered == "0"
        || is_prefix_of("false")
        || is_prefix_of("no")
        || lowered == "off"
        || lowered == "of"
    {
        Some(false)
    } else {
        None
    }
}

/// `value` を [`parse_pg_bool`] で解釈し、正規形の識別子トークンへ変換する。
fn boolean_literal_tokens(n: u16, value: &str) -> Result<Vec<Token>, SqlSurfaceError> {
    match parse_pg_bool(value) {
        Some(b) => Ok(vec![Token::Ident(
            if b { "true" } else { "false" }.to_string(),
        )]),
        None => Err(SqlSurfaceError::invalid_text_representation(format!(
            "invalid input syntax for parameter ${n} (expected boolean)"
        ))),
    }
}

/// `$n` ごとの出現位置種別を、トークン列上の位置から求める（番号 1 始まりの
/// `n` に対し戻り値の `n - 1` 番目。未参照の番号は空 `Vec`）。
/// 許可位置判定は [`validate_param_positions`] が先に済ませている前提で、
/// 本関数は種別の分類だけを行う（判定境界は [`where_region`]・
/// [`values_region_bounds`] を共有）。
pub(crate) fn infer_param_positions(tokens: &[Token], param_count: u16) -> Vec<Vec<ParamPosition>> {
    let tokens = &*super::lexer::time_words_as_names(tokens);
    let mut out: Vec<Vec<ParamPosition>> = vec![Vec::new(); usize::from(param_count)];
    // `MERGE`（Issue #3352）: 許可位置の分類は専用の走査が返す。それ以外（`USING OPERATION_ID $n`）は `Text`。
    if crate::sql::allowlist::looks_like_merge(tokens) {
        let positions = crate::sql::params_merge::param_positions(tokens);
        for (i, token) in tokens.iter().enumerate() {
            let Token::Param(n) = token else { continue };
            let Some(slot) = usize::from(*n).checked_sub(1).and_then(|k| out.get_mut(k)) else {
                continue;
            };
            slot.push(positions.get(&i).cloned().unwrap_or(ParamPosition::Text));
        }
        return out;
    }
    let where_bounds = where_region(tokens);
    let joined_dml = is_joined_dml(tokens);
    let layout = ParamLayout::build(tokens);
    let lateral = lateral_param_layout(tokens);
    let derived_join = derived_join_param_layout(tokens);
    for (i, token) in tokens.iter().enumerate() {
        let Token::Param(n) = token else { continue };
        let Some(slot) = usize::from(*n).checked_sub(1).and_then(|k| out.get_mut(k)) else {
            continue;
        };
        if let Some((l, col)) = lateral.as_ref().and_then(|l| Some((l, l.slots.get(&i)?))) {
            slot.push(ParamPosition::LateralColumn {
                table: l.table.clone(),
                column: col.clone(),
            });
            continue;
        }
        if let Some(s) = derived_join.as_ref().and_then(|l| l.slots.get(&i)) {
            slot.push(match s {
                DerivedJoinParamSlot::Equality { tables, column } => {
                    ParamPosition::DerivedJoinColumn {
                        tables: tables.clone(),
                        column: column.clone(),
                    }
                }
                DerivedJoinParamSlot::LikePattern => ParamPosition::LikePattern,
            });
            continue;
        }
        let prev1 = i.checked_sub(1).and_then(|j| tokens.get(j));
        let prev2 = i.checked_sub(2).and_then(|j| tokens.get(j));
        if matches!(prev1, Some(Token::DistanceOp(_))) {
            slot.push(ParamPosition::Vector);
            continue;
        }
        if let Some(commas) = layout.values_slots.get(&i) {
            slot.push(ParamPosition::InsertValue(*commas));
            continue;
        }
        if let Some(col) = layout.set_slots.get(&i) {
            slot.push(ParamPosition::SetColumn(col.clone()));
            continue;
        }
        if let Some(seg) = layout.segment_index_at(i) {
            slot.push(ParamPosition::InExpr(seg));
            continue;
        }
        if let Some(col) = layout.upsert_add_slots.get(&i) {
            slot.push(ParamPosition::UpsertAddColumn(col.clone()));
            continue;
        }
        match layout.where_noneq_slots.get(&i) {
            Some(WhereParamShape::Column(col)) => {
                slot.push(ParamPosition::WhereColumn(col.clone()));
                continue;
            }
            Some(WhereParamShape::Indeterminate) => {
                slot.push(ParamPosition::WhereIndeterminate);
                continue;
            }
            Some(WhereParamShape::Text) => {
                slot.push(ParamPosition::Text);
                continue;
            }
            None => {}
        }
        if let Some((start, end)) = where_bounds {
            if i > start && i < end && matches!(prev1, Some(Token::Punct('='))) {
                if let Some(Token::Ident(col) | Token::QuotedNull(col)) = prev2 {
                    slot.push(ParamPosition::WhereColumn(col.clone()));
                    continue;
                }
                // Issue #3297: 結合 DML の `<公開名>.<列> = $n` は修飾子つきで型を引く。
                if let (Some(Token::QualifiedIdent { qualifier, name }), true) = (prev2, joined_dml)
                {
                    slot.push(ParamPosition::WhereQualifiedColumn {
                        qualifier: qualifier.clone(),
                        column: name.clone(),
                    });
                    continue;
                }
            }
        }
        // `USING PLAN($n)`・`USING OPERATION_ID $n`（および解釈不能な位置）。
        slot.push(ParamPosition::Text);
    }
    out
}

/// `tokens`（`$n` 置換前の元トークン列）に `ORDER BY <vec列> <=> $n`
/// （[`validate_param_positions`] パターン 1）の `$n` が含まれるかどうかを
/// 判定する。[`crate::core::EngineCore::parse_sql_prepared`] が
/// [`crate::core::PreparedSql`] へ結果を持たせ、`describe_prepared_in_session`
/// が「ダミー値へ置換された distance 位置に限りベクトルリテラルの実パースを
/// 省略してよい」ことの判定に使う。`$n` を含まない文では `substitute_dummy` が当該位置を変更せず
/// 実リテラルが残るため、そこまで検証を省略すると、通常の Describe なら `22000` で弾かれる
/// 不正なベクトルリテラルが Prepared Describe だけ素通りし、エラーが Execute まで遅延してしまう。
///
/// パターン 1 は `HYBRID_RRF(...)` 等の 4 引数 `ORDER BY` 関数呼び出し形
/// （[`crate::sql::allowlist::OrderByForm::FunctionCall`]）のベクトルリテラルを
/// 対象にしない（`sql::params` モジュールドキュメント: hybrid 関数引数への
/// `$n` はスコープ外として `42601` で拒否するため、この形のベクトルリテラルは
/// 常に元の SQL テキストの実リテラルのまま——本関数の対象外で構わない）。
pub fn order_by_distance_literal_is_param(tokens: &[Token]) -> bool {
    let tokens = &*super::lexer::time_words_as_names(tokens);
    // Issue #2036（#2035 からの申し送り）: WHERE 内の距離式 `embedding <=> $1 < r` も同じ字句形
    // （`<=>` の直後の `$n`）になるため、最初の `ORDER` キーワード以降だけを見る。WHERE 側の
    // `$n` を ORDER BY の位置と取り違えると、Prepared Describe が ORDER BY 側の実リテラルの
    // 検証を省いてしまう。
    // 文レベルの `ORDER` は括弧深度 0 のものだけを採る（`OVER (... ORDER BY ...)` や集約内の
    // `ORDER BY` は深度 1 以上で、これらを文の ORDER BY と取り違えると後続 WHERE の `<=> $n` を
    // ranking リテラルと誤認して Prepared Describe の検査を省いてしまう）。
    let mut depth: usize = 0;
    let mut start = tokens.len();
    for (i, t) in tokens.iter().enumerate() {
        match t {
            Token::Punct('(') => depth = depth.saturating_add(1),
            Token::Punct(')') => depth = depth.saturating_sub(1),
            Token::Keyword(lexer::Keyword::Order) if depth == 0 => {
                start = i;
                break;
            }
            _ => {}
        }
    }
    let tail = tokens.get(start..).unwrap_or(&[]);
    tail.iter().enumerate().any(|(i, token)| {
        matches!(token, Token::Param(_))
            && matches!(tail.get(i.wrapping_sub(1)), Some(Token::DistanceOp(_)))
    })
}

/// `tokens`（`$n` 置換前の元トークン列）の `WHERE` 区間（括弧深度 0 の `FROM` から同深度の `ORDER`
/// まで）にある距離演算子ごとに、被演算子が `$n` か（`v <-> $1`・`$1 <-> v`）をトークン出現順の
/// フラグ列で返す（Issue #2953）。INT8VEC の Prepared Describe が、`$n` 由来のダミー値の距離式
/// だけを有効なゼロベクトルへ置き換える対象判定に使う（値の一致では判定しない。実リテラルの
/// `'0'` を誤って置換しないため）。ORDER BY・投影側の `$n` は別の印で扱うため含めない。
pub fn where_distance_param_mask(tokens: &[Token]) -> Vec<bool> {
    let tokens = &*super::lexer::time_words_as_names(tokens);
    let mut depth: usize = 0;
    let mut start: Option<usize> = None;
    let mut end = tokens.len();
    for (i, t) in tokens.iter().enumerate() {
        match t {
            Token::Punct('(') => depth = depth.saturating_add(1),
            Token::Punct(')') => depth = depth.saturating_sub(1),
            Token::Keyword(lexer::Keyword::From) if depth == 0 && start.is_none() => {
                start = Some(i);
            }
            Token::Keyword(lexer::Keyword::Order) if depth == 0 && start.is_some() => {
                end = i;
                break;
            }
            _ => {}
        }
    }
    let Some(start) = start else {
        return Vec::new();
    };
    let region = tokens.get(start..end).unwrap_or(&[]);
    region
        .iter()
        .enumerate()
        .filter(|(_, token)| matches!(token, Token::DistanceOp(_)))
        .map(|(i, _)| {
            matches!(region.get(i.saturating_add(1)), Some(Token::Param(_)))
                || (i > 0 && matches!(region.get(i - 1), Some(Token::Param(_))))
        })
        .collect()
}

/// [`where_distance_param_mask`] と同じ区間・同じ出現順（トークン順）の距離演算子について、構文段の
/// 脱糖後の AST 上の距離式の出現順を、トークン順の添字で返す（Issue #2953・PR #2956 指摘）。
/// `<距離式> [NOT] BETWEEN a AND b` は `x >= a AND x <= b`、`<距離式> [NOT] IN (e1, ..., en)` は
/// `x = e1 OR ... OR x = en` へ脱糖され、左辺 `x` が複製される。AST 順は `x, (a の距離式), x, (b の距離式)`
/// （IN は `x, (e1 の距離式), x, ...`）で、境界・要素に距離式があるとトークン順と食い違う。
/// 返り値の k 番目は「AST の k 番目の距離式に対応する、トークン順の距離演算子の添字」。
/// 構造一致からの推定はせずトークンだけで決める。順序を確定できない形（副問い合わせ・空リスト・
/// 右被演算子が単一トークンでない・入れ子の複製）は空（呼び出し側は置換を断念する。fail-closed）。
pub fn where_distance_ast_order(tokens: &[Token]) -> Vec<usize> {
    let tokens = &*super::lexer::time_words_as_names(tokens);
    let mut depth: usize = 0;
    let mut start: Option<usize> = None;
    let mut end = tokens.len();
    for (i, t) in tokens.iter().enumerate() {
        match t {
            Token::Punct('(') => depth = depth.saturating_add(1),
            Token::Punct(')') => depth = depth.saturating_sub(1),
            Token::Keyword(lexer::Keyword::From) if depth == 0 && start.is_none() => {
                start = Some(i);
            }
            Token::Keyword(lexer::Keyword::Order) if depth == 0 && start.is_some() => {
                end = i;
                break;
            }
            _ => {}
        }
    }
    let Some(start) = start else {
        return Vec::new();
    };
    let region = tokens.get(start..end).unwrap_or(&[]);
    let ops: Vec<usize> = region
        .iter()
        .enumerate()
        .filter(|(_, token)| matches!(token, Token::DistanceOp(_)))
        .map(|(i, _)| i)
        .collect();
    let mut consumed = vec![false; ops.len()];
    let mut order: Vec<usize> = Vec::new();
    for (ord, &pos) in ops.iter().enumerate() {
        if consumed.get(ord).copied().unwrap_or(false) {
            continue;
        }
        let Some((parts, lhs_end)) = distance_parts(region, pos) else {
            return Vec::new();
        };
        // 左辺式に含まれる距離式（`(v <-> $1) + (v <-> '[0,0]')` のように複数ありうる）。複製の
        // たびに全件がトークン順のまま AST に現れる。
        let lhs_ops: Vec<usize> = ops
            .iter()
            .enumerate()
            .filter(|(_, p)| **p >= pos && **p < lhs_end)
            .map(|(o, _)| o)
            .collect();
        for &o in &lhs_ops {
            // 左辺内の距離式は右被演算子が単一トークンであること（位置を追える形）。
            let Some(&p) = ops.get(o) else {
                return Vec::new();
            };
            if !operand_is_single(region, p) {
                return Vec::new();
            }
            if let Some(slot) = consumed.get_mut(o) {
                *slot = true;
            }
        }
        for (lo, hi) in parts {
            order.extend(lhs_ops.iter().copied());
            for (inner_ord, &inner_pos) in ops.iter().enumerate() {
                if inner_pos < lo || inner_pos >= hi {
                    continue;
                }
                // 境界・要素内の距離式自身が更に複製される形は追えない。
                if distance_parts(region, inner_pos).is_none_or(|(p, _)| p.len() != 1) {
                    return Vec::new();
                }
                if let Some(slot) = consumed.get_mut(inner_ord) {
                    *slot = true;
                }
                order.push(inner_ord);
            }
        }
    }
    order
}

/// `region[i]`（距離演算子）の距離式の脱糖後の「部分」を返す。部分は、左辺 `x` の複製 1 個ごとの
/// 直後に続く境界／要素のトークン範囲 `[lo, hi)`（範囲内の距離式は AST 上で当該複製の直後に現れる）。
/// 複製されない形は空範囲 1 個。右被演算子（`i + 1` の 1 トークン）の直後から前方へ走査し、算術演算子で
/// つながる左辺式と、それを包む閉じ括弧（`(v <-> $1) BETWEEN ...`）を読み飛ばして後置語
/// （`[NOT] BETWEEN` は 2・`[NOT] IN (...)` は要素数）を探す。比較演算子・キーワード・被演算子の連続など
/// 左辺の終端に当たれば 1 個。確定できない形（副問い合わせ・空リスト・右被演算子が単一トークンでない）は `None`。
fn distance_parts(region: &[Token], i: usize) -> Option<(Vec<(usize, usize)>, usize)> {
    let is_word = |t: Option<&Token>, k: &str| matches!(t, Some(Token::Ident(w)) if w.eq_ignore_ascii_case(k));
    // 右被演算子が単一トークンでない形は位置を追えない。
    if !operand_is_single(region, i) {
        return None;
    }
    let mut k = i.saturating_add(2);
    // 距離式を含む左辺式の末尾を探す。`d` は走査中に開いた括弧の深さ（0 の `)` は外側の括弧を閉じる）。
    let mut d: usize = 0;
    let mut expect_operand = false;
    while let Some(t) = region.get(k) {
        if d > 0 {
            match t {
                Token::Punct('(') => d = d.saturating_add(1),
                Token::Punct(')') => d = d.saturating_sub(1),
                // 括弧内の別の距離式も左辺式の一部（呼び出し側が左辺内の全距離式を追う）。
                _ => {}
            }
            if d == 0 {
                expect_operand = false;
            }
            k = k.saturating_add(1);
            continue;
        }
        match t {
            Token::Punct(')') if !expect_operand => {}
            Token::Punct('(') if expect_operand => d = 1,
            Token::Punct('+' | '-' | '*' | '/' | '%') => expect_operand = true,
            Token::DistanceOp(_) => return None,
            Token::Ident(_) if !expect_operand => {
                // 後置語。`NOT` の後は `BETWEEN`／`IN` のときだけ複製が起きる。
                let mut w = k;
                if is_word(Some(t), "NOT") {
                    w = w.saturating_add(1);
                }
                let word = region.get(w);
                if is_word(word, "BETWEEN") {
                    return between_parts(region, w.saturating_add(1)).map(|p| (p, k));
                }
                if is_word(word, "IN") {
                    return in_list_parts(region, w.saturating_add(1)).map(|p| (p, k));
                }
                return Some((vec![(0, 0)], k));
            }
            Token::Number(_) | Token::Param(_) | Token::StringLiteral(_) | Token::Ident(_)
                if expect_operand =>
            {
                expect_operand = false;
            }
            _ => return Some((vec![(0, 0)], k)),
        }
        k = k.saturating_add(1);
    }
    Some((vec![(0, 0)], k))
}

/// `region[i]`（距離演算子）の右被演算子が単一トークン（`$n`・識別子・文字列）か。
fn operand_is_single(region: &[Token], i: usize) -> bool {
    matches!(
        i.checked_add(1).and_then(|n| region.get(n)),
        Some(Token::Param(_) | Token::Ident(_) | Token::StringLiteral(_))
    )
}

/// `BETWEEN` の直後（`from`）から `<下限> AND <上限>` を読み、部分 2 個を返す。第 1 部分は下限の範囲
/// （下限内の距離式は AST で 1 個目の複製の直後）。第 2 部分は空範囲（上限の距離式は AST でも
/// 最後に現れトークン順と一致する）。`AND` が無い形は `None`。
fn between_parts(region: &[Token], from: usize) -> Option<Vec<(usize, usize)>> {
    let mut d: usize = 0;
    for (off, t) in region.get(from..).unwrap_or(&[]).iter().enumerate() {
        match t {
            Token::Punct('(') => d = d.saturating_add(1),
            Token::Punct(')') => {
                if d == 0 {
                    return None;
                }
                d -= 1;
            }
            Token::Keyword(lexer::Keyword::And) if d == 0 => {
                let and_at = from.saturating_add(off);
                return Some(vec![(from, and_at), (and_at, and_at)]);
            }
            Token::Punct(',') if d == 0 => return None,
            Token::Keyword(_) if d == 0 => return None,
            _ => {}
        }
    }
    None
}

/// `IN` の直後（`from`）の `( e1, ..., en )` を読み、要素ごとの部分（n 個）を返す。第 k 部分は
/// 要素 k の範囲（最後の要素は空範囲。その距離式は AST でも最後に現れる）。副問い合わせ・空リスト・
/// 閉じ括弧が無い形は `None`。
fn in_list_parts(region: &[Token], from: usize) -> Option<Vec<(usize, usize)>> {
    if !matches!(region.get(from), Some(Token::Punct('('))) {
        return None;
    }
    let first = from.saturating_add(1);
    if matches!(
        region.get(first),
        Some(Token::Punct(')') | Token::Keyword(lexer::Keyword::Select))
    ) {
        return None;
    }
    let mut d: usize = 0;
    let mut elem_start = first;
    let mut parts: Vec<(usize, usize)> = Vec::new();
    for (off, t) in region.get(first..).unwrap_or(&[]).iter().enumerate() {
        let at = first.saturating_add(off);
        match t {
            Token::Punct('(') => d = d.saturating_add(1),
            Token::Punct(')') => {
                if d == 0 {
                    parts.push((at, at));
                    return Some(parts);
                }
                d -= 1;
            }
            Token::Punct(',') if d == 0 => {
                parts.push((elem_start, at));
                elem_start = at.saturating_add(1);
            }
            _ => {}
        }
    }
    None
}
/// `tokens`（`$n` 置換前の元トークン列）の SELECT リスト（括弧深度 0 の `SELECT` から同深度の
/// `FROM` まで）で、投影項目（カンマ区切り）ごとに、投影位置の距離列 `<列> <距離演算子> $n`
/// （SQL-33 (7)・Issue #2007）の `$n` を持つ項目の添字を可変長フラグ列（添字 i が真なら項目 i が印付き）で返す。
/// [`order_by_distance_literal_is_param`] と同じ用途（Prepared Describe がダミー値のベクトル
/// リテラル実パースを省いてよい位置の判定）で、ORDER BY 側とは別の印として項目ごとに持つ
/// （片側・片項目に `$n` があるだけで他の実リテラルの検証を省かない）。括弧内（関数引数・
/// ウィンドウ・副問い合わせ）・角括弧内は対象外。
pub fn select_list_distance_param_mask(tokens: &[Token]) -> Vec<bool> {
    let tokens = &*super::lexer::time_words_as_names(tokens);
    let mut depth: usize = 0;
    let mut prev_is_distance_op = false;
    let mut item: usize = 0;
    let mut mask: Vec<bool> = Vec::new();
    for t in tokens {
        match t {
            // 配列リテラル `ARRAY[1,2]` 内のカンマを項目区切りに数えないよう角括弧も深度に含める。
            Token::Punct('(') | Token::Punct('[') => depth = depth.saturating_add(1),
            Token::Punct(')') | Token::Punct(']') => depth = depth.saturating_sub(1),
            // CTE 本文の後ろの外側 SELECT から数え直す。
            Token::Keyword(lexer::Keyword::Select) if depth == 0 => {
                item = 0;
                mask.clear();
            }
            Token::Keyword(lexer::Keyword::From) if depth == 0 => return mask,
            Token::Punct(',') if depth == 0 => item = item.saturating_add(1),
            Token::Param(_) if depth == 0 && prev_is_distance_op => {
                // 項目数に上限は無いため可変長で持つ（添字 64 以降も印を失わない）。
                if mask.len() <= item {
                    mask.resize(item.saturating_add(1), false);
                }
                if let Some(slot) = mask.get_mut(item) {
                    *slot = true;
                }
            }
            _ => {}
        }
        prev_is_distance_op = matches!(t, Token::DistanceOp(_));
    }
    Vec::new()
}

/// 括弧深度 0 の識別子 `returning` の位置（句のキーワードと、別名・列名としての出現の両方）。
pub(crate) fn depth_zero_returning_idents(tokens: &[Token]) -> Vec<usize> {
    let tokens = &*super::lexer::time_words_as_names(tokens);
    let mut depth: usize = 0;
    let mut positions = Vec::new();
    for (i, t) in tokens.iter().enumerate() {
        match t {
            Token::Punct('(') | Token::Punct('[') => depth = depth.saturating_add(1),
            Token::Punct(')') | Token::Punct(']') => depth = depth.saturating_sub(1),
            Token::Ident(w) if depth == 0 && w.eq_ignore_ascii_case("RETURNING") => {
                positions.push(i);
            }
            _ => {}
        }
    }
    positions
}

/// 結合 DML の `RETURNING` 版の [`select_list_distance_param_mask`]（項目ごとに、距離演算子の
/// 右辺が `$n` かの印）。`idents_after`（構文段が数えた、句のキーワードより後ろの `returning` の数）で
/// 句の開始を特定する。特定できなければ印を付けない（Describe がすべて検証する）。
pub(crate) fn returning_distance_param_mask(tokens: &[Token], idents_after: usize) -> Vec<bool> {
    let tokens = &*super::lexer::time_words_as_names(tokens);
    let positions = depth_zero_returning_idents(tokens);
    let Some(&start) = positions.iter().rev().nth(idents_after) else {
        return Vec::new();
    };
    let mut depth: usize = 0;
    let mut prev_is_distance_op = false;
    let mut item: usize = 0;
    let mut mask: Vec<bool> = Vec::new();
    for t in tokens.iter().skip(start.saturating_add(1)) {
        match t {
            Token::Punct('(') | Token::Punct('[') => depth = depth.saturating_add(1),
            Token::Punct(')') | Token::Punct(']') => depth = depth.saturating_sub(1),
            Token::Punct(',') if depth == 0 => item = item.saturating_add(1),
            Token::Param(_) if depth == 0 && prev_is_distance_op => {
                if mask.len() <= item {
                    mask.resize(item.saturating_add(1), false);
                }
                if let Some(slot) = mask.get_mut(item) {
                    *slot = true;
                }
            }
            _ => {}
        }
        prev_is_distance_op = matches!(t, Token::DistanceOp(_));
    }
    mask
}

/// 型付き値の負値（`-` + `$typed:<型>` + 数値）か。
fn is_typed_negative(produced: &[Token]) -> bool {
    matches!(
        produced,
        [Token::Punct('-'), Token::Ident(w), Token::Number(_)]
            if w.starts_with(crate::sql::udf_call::TYPED_VALUE_PREFIX)
    )
}

/// [`Token::Param`] をすべて `value_for` が返すトークン列へ置換したトークン列を
/// 返す（1 個の `$n` から複数トークン〔負の整数の `-` + 数値〕を出せる）。
/// `value_for` は 1 始まりのパラメータ番号を受け取る。
fn substitute_with<E>(
    tokens: &[Token],
    mut value_for: impl FnMut(u16, usize) -> Result<Vec<Token>, E>,
) -> Result<Vec<Token>, E> {
    let mut out = Vec::with_capacity(tokens.len());
    for (i, token) in tokens.iter().enumerate() {
        match token {
            Token::Param(n) => {
                let mut produced = value_for(*n, i)?;
                // `nextval($n)`・`currval($n)` の文字列値は括弧で包み、式の経路（実行セッションの名前解決）へ回す。
                if is_sequence_arg_at(tokens, i)
                    && matches!(produced.as_slice(), [Token::StringLiteral(_)])
                {
                    produced.insert(0, Token::Punct('('));
                    produced.push(Token::Punct(')'));
                }
                // Issue #2797: 型付きの負値（`-` + `$typed:<型>` + 数値の 3 トークン）。直前が単項の `-`
                // なら二重否定を畳み、二項の `-` の直後なら括弧で包む（`plpgsql::subst` と同じ規則。
                // 定数式の解析は `-(..)` を受理しないため、単項の場合は括弧では包めない）。
                if is_typed_negative(&produced) {
                    let minus = i.checked_sub(1);
                    let prev_minus =
                        minus.is_some_and(|m| matches!(tokens.get(m), Some(Token::Punct('-'))));
                    if prev_minus {
                        let before = minus
                            .and_then(|m| m.checked_sub(1))
                            .and_then(|p| tokens.get(p));
                        let unary = !crate::plpgsql::subst::ends_operand(before);
                        if unary && matches!(out.last(), Some(Token::Punct('-'))) {
                            out.pop();
                            produced.remove(0);
                        } else {
                            produced.insert(0, Token::Punct('('));
                            produced.push(Token::Punct(')'));
                        }
                    }
                    // 直前が単項の `+`（`+$n`）なら `+` を落とし、負値をそのまま評価させる（符号なしと等価。
                    // 残すと `+ - $typed:..` となり定数式の解析が `42601` にする）。
                    let plus = i.checked_sub(1);
                    if plus.is_some_and(|m| matches!(tokens.get(m), Some(Token::Punct('+'))))
                        && matches!(out.last(), Some(Token::Punct('+')))
                    {
                        let before = plus
                            .and_then(|m| m.checked_sub(1))
                            .and_then(|p| tokens.get(p));
                        if !crate::plpgsql::subst::ends_operand(before) {
                            out.pop();
                        }
                    }
                    out.extend(produced);
                    continue;
                }
                // Issue #1593: `$n::T` の `$n` が負値（`-` + 数値の 2 トークン）になる場合は括弧で
                // 包む。`::` は単項マイナスより強いため、包まないと `-5::int` が `-(5::int)` と
                // 読まれ、リテラル `(-5)::int` と値の意味が食い違う。`Punct` の長さは
                // バイト計上で 0 のため上限計算は変わらない。
                if produced.len() >= 2 && matches!(tokens.get(i + 1), Some(Token::TypeCast)) {
                    out.push(Token::Punct('('));
                    out.extend(produced);
                    out.push(Token::Punct(')'));
                } else {
                    out.extend(produced);
                }
            }
            other => out.push(other.clone()),
        }
    }
    Ok(out)
}

/// 行値比較の成分の `$n`（パターン 12）に使う、相手列の型で有効な Describe・構造検証用ダミー（Issue #3257）。
/// `Ok(None)` は既定のダミー（`'0'`・数値・真偽値）のままでよい型。未対応の型は `0A000`
/// （固定文言・値を含めない。リテラル同士の行値比較が束縛段で拒否する型と同じ側へ倒す fail-closed）。
/// 利用者入力は含まず、固定の定数かカタログの ENUM ラベルだけから作る。
pub(crate) fn row_compare_dummy_token(
    ty: &crate::catalog::ColumnType,
) -> Result<Option<Token>, SqlSurfaceError> {
    use crate::catalog::ColumnType as T;
    let lit = |s: &str| Ok(Some(Token::StringLiteral(s.to_string())));
    match ty {
        T::Text
        | T::Varchar(_)
        | T::Bpchar(_)
        | T::Numeric { .. }
        | T::SmallInt
        | T::Integer
        | T::BigInt
        | T::Real
        | T::Double
        | T::Boolean => Ok(None),
        T::Date => lit("2000-01-01"),
        T::Timestamp => lit("2000-01-01 00:00:00"),
        // 明示オフセット付き: セッション TimeZone の読み取り（`session_tz_dependent`）を起こさない。
        T::TimestampTz => lit("2000-01-01 00:00:00+00"),
        T::Time => lit("00:00:00"),
        T::Interval => lit("0 seconds"),
        T::Uuid => lit("00000000-0000-0000-0000-000000000000"),
        T::Bytea => lit("\\x00"),
        T::Enum(def) => match def.labels().first() {
            Some(label) => lit(label),
            None => Err(row_compare_param_type_unsupported()),
        },
        T::Vector(_)
        | T::HalfVec(_)
        | T::Int8Vec(_)
        | T::SparseVec(_)
        | T::Bit(_)
        | T::Oid
        | T::Reg(_)
        | T::Array(_)
        | T::Json
        | T::Jsonb => Err(row_compare_param_type_unsupported()),
    }
}

fn row_compare_param_type_unsupported() -> SqlSurfaceError {
    SqlSurfaceError::FeatureNotSupported {
        detail: "parameter placeholders in a row value comparison are not supported for this column type"
            .to_string(),
    }
}

/// Parse 時点の構造検証専用: すべての `$n` を、位置に依存しない固定ダミー値へ
/// 置換する。ダミーは非空・非制御文字（[`crate::sql::using_operation_id::
/// OperationId::parse`]・[`crate::sql::allowlist::validate_using_plan_question`]
/// のいずれも満たす）であり、それ以外の位置（ベクトルリテラル・WHERE 等価・
/// INSERT VALUES）では値の意味論的妥当性が Bind まで遅延されるため内容を問わない。
/// 得られたトークン列を実行・Describe に使ってはならない（値未確定のダミーの
/// ため、呼び出し元は構造検証の結果だけを見て破棄する）。
pub fn substitute_dummy(tokens: &[Token]) -> Vec<Token> {
    substitute_dummy_typed(tokens, &[])
}

/// [`substitute_dummy`] の型付き版（Issue #1342）。`Integer` 種別の `$n` は
/// `Number("0")`、`Boolean` 種別は `Ident("false")` のダミーへ置換し、数値・真偽値
/// 列の位置でも Describe 用の構造検証が通るようにする。
pub(crate) fn substitute_dummy_typed(tokens: &[Token], kinds: &[ParamLiteralKind]) -> Vec<Token> {
    substitute_dummy_typed_with(tokens, kinds, &HashMap::new())
}

/// [`substitute_dummy_typed`] の上書き付き版（Issue #3257）。`overrides`（トークン添字 → ダミー）に
/// ある位置のうち `String` 種別の `$n` は、上書きのトークンへ置換する。行値比較の成分の `$n`
/// （パターン 12）が、相手列の型（DATE・UUID・ENUM 等）で有効な値になるよう `core.rs` が作る。
/// 展開で生成される比較葉は Describe 用ダミーフラグで検証を省けないため、ダミー自体を型に合わせる。
/// 上書きは Parse の構造検証・Describe 専用で、Bind は常に実値で置換し直す。
pub(crate) fn substitute_dummy_typed_with(
    tokens: &[Token],
    kinds: &[ParamLiteralKind],
    overrides: &HashMap<usize, Token>,
) -> Vec<Token> {
    let (_, between_bounds, distinct_slots) = where_noneq_param_slots_and_bounds(tokens);
    substitute_with(tokens, |n, i| {
        // パターン 10: `IS [NOT] DISTINCT FROM $n` は列型に依らず束縛が通る `NULL` ダミーにする
        // （`'0'` だと DATE／UUID 等の列で Describe 用の束縛が `22007`／`22P02` になるため）。
        if distinct_slots.contains(&i) {
            return Ok::<_, std::convert::Infallible>(vec![Token::Ident("NULL".to_string())]);
        }
        // `nextval($n)`・`currval($n)` の引数は識別子規則を満たすダミーにする（`'0'` は名前として無効）。
        if is_sequence_arg_at(tokens, i) {
            return Ok::<_, std::convert::Infallible>(vec![Token::StringLiteral("s".to_string())]);
        }
        Ok::<_, std::convert::Infallible>(vec![match kind_of(kinds, n) {
            ParamLiteralKind::String => overrides
                .get(&i)
                .cloned()
                .unwrap_or_else(|| Token::StringLiteral("0".to_string())),
            ParamLiteralKind::Integer | ParamLiteralKind::Float => Token::Number("0".to_string()),
            // BETWEEN の境界は既存構文処理が文字列リテラルのみ受理するため文字列で置換する。
            ParamLiteralKind::Boolean if between_bounds.contains(&i) => {
                Token::StringLiteral("false".to_string())
            }
            ParamLiteralKind::Boolean => Token::Ident("false".to_string()),
        }])
    })
    .unwrap_or_default()
}

/// Bind 時点: `values`（`$1` から順に 1 始まりで対応する実値）で全 `$n` を
/// 文字列リテラルとして置換する。呼び出し元は事前に `values.len()` が
/// [`validate_param_positions`] の返す `param_count` と一致することを確認して
/// いること（本関数は添字アクセスに `checked_sub`／`get` を使うが、この事前条件
/// 自体は検査しない）。
pub fn substitute_values(
    tokens: &[Token],
    values: &[String],
) -> Result<Vec<Token>, SqlSurfaceError> {
    let wrapped: Vec<Option<String>> = values.iter().cloned().map(Some).collect();
    substitute_values_typed(tokens, &wrapped, &[])
}

/// [`substitute_values`] の型付き版（Issue #1342）。種別に応じて整数・真偽値の
/// 形式を検証し（不正は `22P02`）、字句解析器がリテラルから生成するのと同一の
/// トークン列へ置換する。[`crate::core::EngineCore::bind_prepared`] が呼ぶ。
///
/// `values` の `None`（NULL パラメータ。WIRE-24）は種別に関わらず、字句解析器が
/// SQL テキストの裸の `NULL` から生成するのと同一の `Token::Ident("NULL")` 1 個へ
/// 置換する。受理／拒否と `wire_code` は位置ごとに後段の許可リストパーサーが
/// リテラル `NULL` と同じ規則で決める（本関数に位置別の分岐は置かない）。
pub(crate) fn substitute_values_typed(
    tokens: &[Token],
    values: &[Option<String>],
    kinds: &[ParamLiteralKind],
) -> Result<Vec<Token>, SqlSurfaceError> {
    substitute_values_typed_with(tokens, values, kinds, &TypedPositions::default())
}

/// 符号なし整数の数字列が畳み込みの精度境界（|v| >= 2^53）以上か。u64 に収まらない桁は
/// 境界以上として扱う。
fn integer_digits_beyond_fold_range(digits: &str) -> bool {
    match digits.parse::<u64>() {
        Ok(m) => crate::sql::const_expr::int_magnitude_beyond_fold_range(m),
        Err(_) => true,
    }
}

/// 型付き位置（[`TypedPositions`]）の `$n` を、`ty` の型付き値のトークン列にする（Issue #2797）。
/// 値の文法検証は実効型で行う（`22P02`）。畳み込みの精度境界（|v| >= 2^53）以上の値は、従来経路と
/// 同じ結果になるよう裸の数値のままにする（整数は整数モードが裸のままでも丸めず畳み込む。
/// 浮動小数は Issue #2881 で範囲に依らず型付き値にする）。
fn typed_numeric_tokens(
    n: u16,
    value: &str,
    ty: TypedNumeric,
) -> Result<Vec<Token>, SqlSurfaceError> {
    let bare = if ty.is_integer() {
        integer_literal_tokens(n, value)?
    } else {
        float_literal_tokens(n, value)?
    };
    let beyond = match bare.last() {
        Some(Token::Number(raw)) if ty.is_integer() => integer_digits_beyond_fold_range(raw),
        // Issue #2881: 浮動小数は 2^53 以上でも型付き値で置換する（畳み込みの整数モードは
        // `$typed:float8`／`float4` の値を f64 のまま有限性だけ検査して束縛する）。
        Some(Token::Number(_)) => false,
        _ => true,
    };
    if beyond {
        return Ok(bare);
    }
    let mut out = Vec::with_capacity(bare.len() + 1);
    for t in bare {
        match t {
            Token::Number(raw) => {
                out.push(Token::Ident(ty.ident()));
                out.push(Token::Number(raw));
            }
            other => out.push(other),
        }
    }
    Ok(out)
}

/// [`substitute_values_typed`] の型付き位置対応版（Issue #2797）。`typed` の位置の非 NULL 値は
/// 実効型の型付き値へ、それ以外は従来どおりに置換する。
pub(crate) fn substitute_values_typed_with(
    tokens: &[Token],
    values: &[Option<String>],
    kinds: &[ParamLiteralKind],
    typed: &TypedPositions,
) -> Result<Vec<Token>, SqlSurfaceError> {
    substitute_values_typed_split(tokens, values, values, kinds, typed)
}

/// JOIN の WHERE の `<列> = $n` へ NULL を束縛した位置の内部専用の印。字句解析器は `$` で始まる識別子を
/// 利用者の入力から作らない（引用識別子も英数字と `_` だけ）ため偽装できない。`sql::allowlist` の
/// JOIN の WHERE 構文が、この印との等値をどの行にも成立しない条件として読む。置換後の総バイト数の計上
/// （[`decode_bind_values_nullable_typed`]）が NULL を数える `NULL` と同じ 4 バイトにする。
pub(crate) const NULL_EQUALITY_MARKER: &str = "$nil";

/// `<列> LIKE $n` の `$n`（`tokens[at]`）へ NULL を束縛したときの置換。受理位置はどれも最上位の `AND` の要素で、
/// 本文にも外側にも行数を作る集計が無い（集計を持つ本文は受理しない）ので、文のどこか 1 か所が空になれば結果は空になる。`first` の位置だけを、どの値も両方には一致しない
/// `<列> LIKE 'a' AND <列> LIKE 'b'` にし、ほかの位置は `<列> LIKE 'a'` にする（述語の数の上限に対して増えるのは
/// 文あたり 1 つ）。列の解決・型の検査・権限・RLS は、値を束縛した文と同じ `LIKE` の葉に掛かる。
fn never_matching_like(
    tokens: &[Token],
    at: usize,
    first: bool,
) -> Result<Vec<Token>, SqlSurfaceError> {
    if !first {
        return Ok(vec![Token::StringLiteral("a".to_string())]);
    }
    let operand = at
        .checked_sub(2)
        .and_then(|start| tokens.get(start..at))
        .ok_or_else(|| {
            SqlSurfaceError::unsupported("malformed LIKE parameter position".to_string())
        })?;
    let mut out = vec![
        Token::StringLiteral("a".to_string()),
        Token::Keyword(Keyword::And),
    ];
    out.extend(operand.iter().cloned());
    out.push(Token::StringLiteral("b".to_string()));
    Ok(out)
}

/// [`substitute_values_typed_with`] の値分離版（Issue #2797）。型付き置換の位置には
/// `typed_values`（float4 を丸めた正規値を含む）を、それ以外の位置には `values` を使う。
/// 型付き位置でない同番号の `$n`（単独 `$n` 等）へ丸め値が漏れて 22P02 になる後退を防ぐ。
pub(crate) fn substitute_values_typed_split(
    tokens: &[Token],
    values: &[Option<String>],
    typed_values: &[Option<String>],
    kinds: &[ParamLiteralKind],
    typed: &TypedPositions,
) -> Result<Vec<Token>, SqlSurfaceError> {
    let (_, between_bounds, _) = where_noneq_param_slots_and_bounds(tokens);
    // Issue #4532: 派生表を含む文の受理位置は JOIN の WHERE で、裸の `NULL` を書けないため印を置く。
    let null_marked = values
        .iter()
        .any(Option::is_none)
        .then(|| derived_join_param_layout(tokens))
        .flatten();
    // NULL を束縛した `LIKE $n` のうち、文の中で最初の位置。
    let first_null_like = null_marked.as_ref().and_then(|l| {
        l.slots
            .iter()
            .filter(|(at, slot)| {
                matches!(slot, DerivedJoinParamSlot::LikePattern)
                    && matches!(tokens.get(**at), Some(Token::Param(n))
                        if usize::from(*n)
                            .checked_sub(1)
                            .and_then(|i| values.get(i))
                            .is_some_and(Option::is_none))
            })
            .map(|(at, _)| *at)
            .min()
    });
    substitute_with(tokens, |n, ti| {
        let idx = usize::from(n).checked_sub(1).ok_or_else(|| {
            SqlSurfaceError::unsupported("parameter placeholder $0 is not valid".to_string())
        })?;
        let value = values.get(idx).ok_or_else(|| {
            SqlSurfaceError::invalid_input(format!("missing bind value for parameter ${n}"))
        })?;
        let Some(value) = value else {
            let word = match null_marked.as_ref().and_then(|l| l.slots.get(&ti)) {
                Some(DerivedJoinParamSlot::LikePattern) => {
                    return never_matching_like(tokens, ti, first_null_like == Some(ti))
                }
                Some(DerivedJoinParamSlot::Equality { .. }) => NULL_EQUALITY_MARKER,
                None => "NULL",
            };
            return Ok(vec![Token::Ident(word.to_string())]);
        };
        if let Some(ty) = typed.get(ti) {
            let typed_value = typed_values
                .get(idx)
                .and_then(Option::as_ref)
                .unwrap_or(value);
            return typed_numeric_tokens(n, typed_value, ty);
        }
        match kind_of(kinds, n) {
            ParamLiteralKind::String => Ok(vec![Token::StringLiteral(value.clone())]),
            ParamLiteralKind::Integer => integer_literal_tokens(n, value),
            ParamLiteralKind::Float => float_literal_tokens(n, value),
            ParamLiteralKind::Boolean if between_bounds.contains(&ti) => {
                // BETWEEN の境界は文字列リテラルへ置換する（正規形 `true`／`false`）。
                let canonical = boolean_literal_tokens(n, value)?;
                Ok(canonical
                    .into_iter()
                    .map(|t| match t {
                        Token::Ident(w) => Token::StringLiteral(w),
                        other => other,
                    })
                    .collect())
            }
            ParamLiteralKind::Boolean => boolean_literal_tokens(n, value),
        }
    })
}

/// Bind 値の UTF-8 検証・NUL 拒否・置換後総バイト長の上限判定
/// （[`crate::sql::lexer::MAX_INPUT_LEN`]）を行い、`Token::StringLiteral` へ
/// 格納できる文字列へ変換する。`tokens` は `$n` の出現回数を数えるために使う
/// （同一 `$n` を大量に参照させて 1 回の値から巨大な置換結果を作らせる
/// メモリ増幅を、値の複製（[`String::to_string`]）より前に防ぐ）。
///
/// P0: `values` は [`validate_param_positions`] が返す `param_count`（文中で参照される最大の `$n` 番号）と
/// 同数だけ渡ってくる契約のため、文が参照していない `$n`（例: `$64` だけを使う文に対する `$1`〜`$63`）に
/// 巨大な値が含まれ得る。まず UTF-8／NUL 検証を借用 `&str` のまま行い、置換後総バイト数（参照回数込み）を
/// checked 演算で確定させてから、参照されている位置の値だけを複製する。未参照の値は検証を受けるが複製されず、
/// メモリ増幅攻撃の入力にならない。
///
/// - `NULL`（`values` の要素が `None`）は [`decode_bind_values_nullable`] が
///   `None` のまま保持する（WIRE-24）。本関数（テキスト値専用の公開ラッパー）は
///   従来契約どおり `None` を含む入力を [`SqlSurfaceError::invalid_input`]
///   （`22000`）で拒否する。NULL を含む束縛は
///   [`crate::core::EngineCore::bind_prepared`] が nullable 版経由で扱う。
/// - 非 UTF-8・NUL 文字混入は [`SqlSurfaceError::invalid_text_representation`]
///   （`22P02`。WIRE-12。値の形式不正）。
/// - 置換後総バイト数超過は [`SqlSurfaceError::payload_too_large`]（`54000`）。
pub fn decode_bind_values(
    tokens: &[Token],
    values: &[Option<Vec<u8>>],
) -> Result<Vec<String>, SqlSurfaceError> {
    if values.iter().any(Option::is_none) {
        return Err(SqlSurfaceError::invalid_input(
            "NULL parameter values are not supported".to_string(),
        ));
    }
    let decoded = decode_bind_values_nullable(tokens, values)?;
    Ok(decoded.into_iter().map(Option::unwrap_or_default).collect())
}

/// [`decode_bind_values`] の NULL 対応版（Issue #2439・WIRE-12・WIRE-24）。
/// 検証・上限判定の規則は同一で、`None`（NULL）は `None` のまま返す。置換後総
/// バイト数には、参照される NULL を `NULL` トークン（4 バイト）として計上する。
/// [`crate::core::EngineCore::bind_prepared`] から呼ばれる。
pub(crate) fn decode_bind_values_nullable(
    tokens: &[Token],
    values: &[Option<Vec<u8>>],
) -> Result<Vec<Option<String>>, SqlSurfaceError> {
    decode_bind_values_nullable_typed(tokens, values, &TypedPositions::default())
}

/// [`decode_bind_values_nullable`] の型付き位置対応版（Issue #2797）。型付き置換で 1 出現あたりに
/// 増える合成識別子（`$typed:<型>`）の分も、置換後総バイト数の上限判定へ計上する。
pub(crate) fn decode_bind_values_nullable_typed(
    tokens: &[Token],
    values: &[Option<Vec<u8>>],
    typed: &TypedPositions,
) -> Result<Vec<Option<String>>, SqlSurfaceError> {
    // 借用のまま UTF-8 検証・NUL 拒否を行う（値の複製より前）。
    let mut borrowed: Vec<Option<&str>> = Vec::with_capacity(values.len());
    for raw in values {
        let Some(bytes) = raw.as_ref() else {
            borrowed.push(None);
            continue;
        };
        let text = std::str::from_utf8(bytes).map_err(|_| {
            SqlSurfaceError::invalid_text_representation("parameter value is not valid UTF-8")
        })?;
        if text.contains('\0') {
            return Err(SqlSurfaceError::invalid_text_representation(
                "parameter value must not contain a NUL byte",
            ));
        }
        borrowed.push(Some(text));
    }

    // 総置換バイト数（$n の出現回数 × 対応する値の長さ、の総和）を、値の
    // 複製より前に借用済みスライスの長さだけを見て checked 演算で確定
    // させる。未参照の $n（`tokens` に一切現れない番号）の値はここでも
    // 一切参照されないため、集計・複製いずれのコストにも計上されない。
    //
    // `$n` 以外のトークン（識別子・既存のリテラル等）が置換後に残す分のバイト長もここで加算する。
    // 含めないと `total`（束縛値の長さのみ）が `MAX_INPUT_LEN` 以内でも、置換後のトークン列全体が
    // 上限を超えうる（`tokenize_with_params` が検証する元の SQL テキストの長さとは別物）。
    let mut total: usize = 0;
    for (ti, token) in tokens.iter().enumerate() {
        let len = match token {
            Token::Param(n) => {
                let idx = usize::from(*n).checked_sub(1);
                // NULL は置換後に `NULL` 1 トークン（4 バイト）になる。
                let base = idx
                    .and_then(|i| borrowed.get(i))
                    .map(|s| s.map_or(4, str::len))
                    .unwrap_or(0);
                // 型付き位置は合成識別子の分が増える（NULL・精度境界超えの裸置換でも上界として計上）。
                base.checked_add(typed.get(ti).map_or(0, TypedNumeric::ident_len))
                    .ok_or_else(|| {
                        SqlSurfaceError::payload_too_large(
                            "substituted parameter payload size overflowed",
                        )
                    })?
            }
            Token::Ident(s)
            | Token::QuotedNull(s)
            | Token::QuotedBoolWord(s)
            | Token::QuotedCollationName(s)
            | Token::StringLiteral(s)
            | Token::Number(s) => s.len(),
            // `"$user"`（TABLE-27・Issue #1715）は固定 7 バイト。
            Token::QuotedDollarUser => 7,
            Token::SessionValue(word) => word.as_str().len(),
            Token::TimeValue(word) => word.len(),
            Token::QualifiedIdent { qualifier, name } => {
                qualifier.len().checked_add(name.len()).ok_or_else(|| {
                    SqlSurfaceError::payload_too_large(
                        "substituted parameter payload size overflowed",
                    )
                })?
            }
            Token::QualifiedStar { qualifier } => {
                qualifier.len().checked_add(2).ok_or_else(|| {
                    SqlSurfaceError::payload_too_large(
                        "substituted parameter payload size overflowed",
                    )
                })?
            }
            Token::Keyword(_)
            | Token::Punct(_)
            | Token::DistanceOp(_)
            | Token::BitDistanceOp(_)
            | Token::Le
            | Token::Ge
            | Token::Arrow
            | Token::ArrowText
            | Token::HashArrow
            | Token::HashArrowText
            | Token::HashMinus
            | Token::JsonContains
            | Token::JsonPathExists
            | Token::JsonPathMatch
            | Token::JsonContainedBy
            | Token::JsonExists
            | Token::JsonExistsAny
            | Token::JsonExistsAll
            | Token::ArrayOverlap
            | Token::RegexMatch
            | Token::RegexMatchCi
            | Token::RegexNotMatch
            | Token::RegexNotMatchCi
            | Token::TypeCast
            | Token::Concat
            | Token::NamedArgArrow => 0,
        };
        total = total.checked_add(len).ok_or_else(|| {
            SqlSurfaceError::payload_too_large("substituted parameter payload size overflowed")
        })?;
    }
    if total > lexer::MAX_INPUT_LEN {
        return Err(SqlSurfaceError::payload_too_large(format!(
            "substituted parameter payload ({total} bytes) exceeds the allowed limit ({} bytes)",
            lexer::MAX_INPUT_LEN
        )));
    }

    // サイズ検証を通過した後、実際に参照されている位置の値だけを複製する。
    // 未参照の位置は空文字列のまま残す（`substitute_values` は `tokens` の
    // `Token::Param` からしか添字アクセスしないため参照されず、複製コストも
    // メモリ上の保持コストも発生しない）。
    let mut decoded: Vec<Option<String>> =
        borrowed.iter().map(|b| b.map(|_| String::new())).collect();
    for token in tokens {
        let Token::Param(n) = token else { continue };
        let Some(idx) = usize::from(*n).checked_sub(1) else {
            continue;
        };
        if let Some(Some(slot)) = decoded.get_mut(idx) {
            if slot.is_empty() {
                if let Some(Some(text)) = borrowed.get(idx) {
                    *slot = (*text).to_string();
                }
            }
        }
    }

    Ok(decoded)
}

#[cfg(test)]
mod tests {
    #[test]
    fn not_equal_string_literal_counts_as_real_literal_flag() {
        // Issue #1431: `a <> 'x'`（`!=` 含む）は `Not(Equality)` として序数を進めるため、
        // 後続の `b = $1` のフラグは 2 番目になる。
        for op in ["<>", "!="] {
            let sql = format!("SELECT id FROM t WHERE a {op} 'x' AND b = $1");
            let tokens = crate::sql::lexer::tokenize_with_params(&sql).expect("tokenize");
            assert_eq!(
                where_equality_literal_is_param_typed(&tokens, &[]),
                vec![false, true],
                "{op}"
            );
        }
    }

    /// Issue #1593: `col = '<lit>'::T` は構文段が構造葉（`Equality`）にしないため、序数カウンタも
    /// 数えない（数えると後続の `b = $1` の序数がずれ、ENUM 語彙照合の省略が誤適用される）。
    #[test]
    fn typecast_string_literal_is_not_counted_as_equality_literal() {
        for op in ["=", "<>"] {
            let sql = format!("SELECT id FROM t WHERE a {op} 'x'::text AND b = $1");
            let tokens = crate::sql::lexer::tokenize_with_params(&sql).expect("tokenize");
            assert_eq!(
                where_equality_literal_is_param_typed(&tokens, &[]),
                vec![true],
                "{op}"
            );
        }
    }

    /// Issue #2046: `EXPLAIN` 前置の JOIN に `$n` を含む文は、非 EXPLAIN の JOIN と同じく `42601`
    /// （WHERE 等価の許可位置にすり抜けさせない）。
    #[test]
    fn explain_join_with_param_is_rejected() {
        for sql in [
            "EXPLAIN SELECT a.id FROM a JOIN b ON a.k = b.k WHERE a.k = $1",
            "EXPLAIN SELECT a.id FROM a, b WHERE a.k = $1",
        ] {
            let tokens = crate::sql::lexer::tokenize_with_params(sql).expect("tokenize");
            assert_eq!(
                validate_param_positions(&tokens).unwrap_err().wire_code(),
                "42601",
                "{sql}"
            );
        }
    }

    /// Issue #2047: `EXPLAIN` 前置の集合演算に `$n` を含む文は `42601`。非 EXPLAIN の同じ文は受理する。
    #[test]
    fn explain_set_operation_with_param_is_rejected() {
        for sql in [
            "EXPLAIN SELECT k FROM a WHERE k = $1 UNION SELECT k FROM b",
            "EXPLAIN (SELECT k FROM a) INTERSECT SELECT k FROM b WHERE k = $1",
        ] {
            let tokens = crate::sql::lexer::tokenize_with_params(sql).expect("tokenize");
            assert_eq!(
                validate_param_positions(&tokens).unwrap_err().wire_code(),
                "42601",
                "{sql}"
            );
        }
        let tokens = crate::sql::lexer::tokenize_with_params(
            "SELECT k FROM a WHERE k = $1 UNION SELECT k FROM b",
        )
        .expect("tokenize");
        assert!(validate_param_positions(&tokens).is_ok());
    }

    /// Issue #2048: `EXPLAIN` 前置の `WITH`・派生表・部分クエリに `$n` を含む文は `42601`。
    /// 部分クエリも CTE も無い `EXPLAIN` の `$n` は従来どおり受理する。
    #[test]
    fn explain_cte_and_subquery_with_param_is_rejected() {
        for sql in [
            "EXPLAIN WITH c AS (SELECT id FROM t) SELECT id FROM c WHERE id = $1",
            "EXPLAIN SELECT id FROM (SELECT id FROM t) x WHERE id = $1",
            "EXPLAIN SELECT id FROM t WHERE k IN (SELECT k FROM u) AND id = $1",
            "EXPLAIN SELECT id FROM t WHERE EXISTS (SELECT 1 FROM u) AND id = $1",
        ] {
            let tokens = crate::sql::lexer::tokenize_with_params(sql).expect("tokenize");
            assert_eq!(
                validate_param_positions(&tokens).unwrap_err().wire_code(),
                "42601",
                "{sql}"
            );
        }
        let tokens =
            crate::sql::lexer::tokenize_with_params("EXPLAIN SELECT id FROM t WHERE id = $1")
                .expect("tokenize");
        assert!(validate_param_positions(&tokens).is_ok());
    }

    /// Issue #2051: `EXPLAIN INSERT` に `$n` を含む文は `42601`。非 EXPLAIN の `INSERT` は従来どおり。
    #[test]
    fn explain_insert_with_param_is_rejected() {
        let tokens = crate::sql::lexer::tokenize_with_params(
            "EXPLAIN INSERT INTO t (id, a) VALUES (1, $1) USING OPERATION_ID 'op'",
        )
        .expect("tokenize");
        let err = validate_param_positions(&tokens).unwrap_err();
        assert_eq!(err.wire_code(), "42601");
        let tokens = crate::sql::lexer::tokenize_with_params(
            "INSERT INTO t (id, a) VALUES (1, $1) USING OPERATION_ID 'op'",
        )
        .expect("tokenize");
        assert!(validate_param_positions(&tokens).is_ok());
    }

    /// Issue #1593: 許可位置 1〜4 の `$n` に `::` が続く形は 42601。負値の置換は括弧で包む。
    #[test]
    fn typecast_after_param_is_rejected_and_negative_values_are_parenthesized() {
        let tokens = crate::sql::lexer::tokenize_with_params("SELECT id FROM t WHERE a = $1::int")
            .expect("tokenize");
        assert_eq!(
            validate_param_positions(&tokens).unwrap_err().wire_code(),
            "42601"
        );
        let tokens = crate::sql::lexer::tokenize_with_params(
            "UPDATE t SET a = $1::integer WHERE id = 1 USING OPERATION_ID $2",
        )
        .expect("tokenize");
        let kinds = [ParamLiteralKind::Integer, ParamLiteralKind::String];
        let out = substitute_values_typed(
            &tokens,
            &[Some("-5".to_string()), Some("k".to_string())],
            &kinds,
        )
        .expect("substitute");
        let rendered = crate::sql::lexer::render_tokens(&out).unwrap_or_default();
        assert!(rendered.contains("( - 5 ) :: integer"), "{rendered}");
    }

    use super::*;
    use crate::sql::lexer::tokenize_with_params;

    fn positions(sql: &str) -> Result<u16, SqlSurfaceError> {
        let tokens = tokenize_with_params(sql).expect("tokenize_with_params should succeed");
        validate_param_positions(&tokens)
    }

    /// `HAVING` の直前がどの式終端でも、後ろの `$n` は拒否する。
    #[test]
    fn window_having_param_is_rejected_after_any_expression_end() {
        for before in [
            "a = ARRAY[1]",
            "a = \"true\"",
            "a = \"null\"",
            "a = b COLLATE \"und-x-icu\"",
            "a = current_user",
            "a = t.b",
            "a IS NOT NULL",
            "NOT a",
            "a = 1 OR b = 2",
            "a NOT LIKE 'x' ESCAPE '!'",
            "CASE WHEN a = 1 THEN 1 ELSE 2 END = 1",
        ] {
            let sql = format!(
                "SELECT count(*), row_number() OVER () FROM t WHERE {before} HAVING (b = $1)"
            );
            assert!(positions(&sql).is_err(), "{sql}");
        }
    }

    /// 識別子としての `having` は句とみなさず、`WHERE` の `$n` を受理する。
    #[test]
    fn having_used_as_an_identifier_keeps_where_params() {
        const HEAD: &str = "SELECT count(*), row_number() OVER () FROM t";
        for sql in [
            "SELECT \"having\", row_number() OVER () FROM t WHERE a = $1".to_string(),
            "SELECT a AS \"having\", row_number() OVER () FROM t WHERE a = $1".to_string(),
            "SELECT a \"having\", row_number() OVER () FROM t WHERE a = $1".to_string(),
            format!("{HEAD} WHERE \"having\" = $1"),
            format!("{HEAD} WHERE x = \"having\" AND a = $1"),
            format!("{HEAD} WHERE x = 1 AND \"having\" = $1"),
            format!("{HEAD} WHERE x = 1 OR \"having\" IS NOT NULL AND a = $1"),
            format!("{HEAD} WHERE NOT \"having\" IS NULL AND a = $1"),
            format!("{HEAD} WHERE x LIKE \"having\" ESCAPE '!' AND a = $1"),
            format!("{HEAD} WHERE CASE WHEN \"having\" IS NULL THEN 1 ELSE 2 END = 1 AND a = $1"),
        ] {
            assert_eq!(positions(&sql).ok(), Some(1), "{sql}");
        }
    }

    fn positions_of(sql: &str) -> Vec<Vec<ParamPosition>> {
        let tokens = tokenize_with_params(sql).expect("tokenize should succeed");
        let n = validate_param_positions(&tokens).expect("positions should validate");
        infer_param_positions(&tokens, n)
    }

    #[test]
    fn values_named_identifiers_are_not_clause_keyword() {
        // 列名・表名が `values` でも、句キーワードの VALUES を正しく選ぶ。
        for sql in [
            "INSERT INTO t (id, values) VALUES (1, $1) USING OPERATION_ID 'o'",
            "INSERT INTO values (id, a) VALUES (1, $1) USING OPERATION_ID 'o'",
            "INSERT INTO s.values (id, a) VALUES (1, $1) USING OPERATION_ID 'o'",
        ] {
            assert_eq!(positions(sql).expect(sql), 1, "{sql}");
        }
    }

    #[test]
    fn infer_positions_classifies_each_supported_form() {
        assert_eq!(
            positions_of("SELECT * FROM t ORDER BY embedding <=> $1 LIMIT 3"),
            vec![vec![ParamPosition::Vector]]
        );
        assert_eq!(
            positions_of("SELECT * FROM t WHERE lang = $1"),
            vec![vec![ParamPosition::WhereColumn("lang".to_string())]]
        );
        assert_eq!(
            positions_of("SELECT * FROM t LIMIT 1 USING PLAN($1)"),
            vec![vec![ParamPosition::Text]]
        );
        assert_eq!(
            positions_of("INSERT INTO t (id, body, lang) VALUES (1, $1, $2) USING OPERATION_ID $3"),
            vec![
                vec![ParamPosition::InsertValue(1)],
                vec![ParamPosition::InsertValue(2)],
                vec![ParamPosition::Text],
            ]
        );
    }

    #[test]
    fn infer_positions_handles_multi_row_insert_and_unreferenced_numbers() {
        assert_eq!(
            positions_of("INSERT INTO t (a, b) VALUES ($1, 'x'), ('y', $2) USING OPERATION_ID 'o'"),
            vec![
                vec![ParamPosition::InsertValue(0)],
                vec![ParamPosition::InsertValue(1)],
            ]
        );
        assert_eq!(
            positions_of("SELECT * FROM t WHERE a = $2 AND b = $2"),
            vec![
                vec![],
                vec![
                    ParamPosition::WhereColumn("a".to_string()),
                    ParamPosition::WhereColumn("b".to_string())
                ]
            ]
        );
    }

    #[test]
    fn accepts_vector_distance_position() {
        assert_eq!(
            positions("SELECT * FROM documents ORDER BY embedding <=> $1 LIMIT 5").unwrap(),
            1
        );
    }

    /// Issue #1977・SQL-33 (4)・WIRE-12: 距離演算子 4 種で `$n` のベクトル位置判定が同じになる。
    #[test]
    fn all_distance_operators_share_vector_param_position() {
        for op in ["<=>", "<->", "<#>", "<+>"] {
            let sql = format!("SELECT * FROM documents ORDER BY embedding {op} $1 LIMIT 5");
            assert_eq!(positions(&sql).expect(&sql), 1, "{op}");
            assert_eq!(
                positions_of(&sql),
                vec![vec![ParamPosition::Vector]],
                "{op}"
            );
            let tokens = tokenize_with_params(&sql).expect("tokenize");
            assert!(order_by_distance_literal_is_param(&tokens), "{op}");
            // WHERE 側だけの `$n` は ORDER BY のベクトル位置ではない。
            let where_only = format!(
                "SELECT * FROM documents WHERE embedding {op} $1 < 0.5 \
                 ORDER BY embedding <=> '[0.1]' LIMIT 5"
            );
            let tokens = tokenize_with_params(&where_only).expect("tokenize");
            assert!(!order_by_distance_literal_is_param(&tokens), "{op}");
        }
    }

    #[test]
    fn order_by_distance_literal_is_param_detects_dollar_param() {
        let tokens =
            tokenize_with_params("SELECT * FROM documents ORDER BY embedding <=> $1 LIMIT 5")
                .expect("tokenize_with_params should succeed");
        assert!(order_by_distance_literal_is_param(&tokens));
    }

    #[test]
    fn order_by_distance_literal_is_param_ignores_where_distance_param() {
        // WHERE 内の距離式の `$1` は ORDER BY の位置ではない（Issue #2036）。
        let tokens = tokenize_with_params(
            "SELECT * FROM documents WHERE embedding <=> $1 < 0.5 \
             ORDER BY embedding <=> '[0.1,0.2,0.3]' LIMIT 5",
        )
        .expect("tokenize_with_params should succeed");
        assert!(!order_by_distance_literal_is_param(&tokens));
        let tokens = tokenize_with_params(
            "SELECT * FROM documents WHERE embedding <=> $1 < 0.5 \
             ORDER BY embedding <=> $2 LIMIT 5",
        )
        .expect("tokenize_with_params should succeed");
        assert!(order_by_distance_literal_is_param(&tokens));
    }

    #[test]
    fn order_by_distance_literal_is_param_ignores_window_order_by() {
        // ウィンドウ関数内の ORDER BY は文の ORDER BY ではない。
        let tokens = tokenize_with_params(
            "SELECT row_number() OVER (ORDER BY id) FROM documents \
             WHERE embedding <=> $1 < 0.5 ORDER BY embedding <=> '[0.1,0.2,0.3]' LIMIT 5",
        )
        .expect("tokenize_with_params should succeed");
        assert!(!order_by_distance_literal_is_param(&tokens));
        let tokens = tokenize_with_params(
            "SELECT row_number() OVER (ORDER BY id) FROM documents \
             WHERE embedding <=> $1 < 0.5 ORDER BY embedding <=> $2 LIMIT 5",
        )
        .expect("tokenize_with_params should succeed");
        assert!(order_by_distance_literal_is_param(&tokens));
    }

    #[test]
    fn select_list_distance_literal_is_param_detects_projection_param_only() {
        // 投影位置の `$n`（SQL-33 (7)・Issue #2007）だけを検出し、WHERE・ORDER BY の `$n` と
        // 括弧内（関数引数）は対象外。
        let t = |sql: &str| tokenize_with_params(sql).expect("tokenize");
        assert_eq!(
            select_list_distance_param_mask(&t(
                "SELECT id, embedding <=> $1 AS d FROM documents ORDER BY embedding <=> $1 LIMIT 3"
            )),
            vec![false, true]
        );
        assert_eq!(
            select_list_distance_param_mask(&t(
                "SELECT id FROM documents ORDER BY embedding <=> $1 LIMIT 3"
            )),
            Vec::<bool>::new()
        );
        assert_eq!(
            select_list_distance_param_mask(&t(
                "SELECT id, embedding <=> '[1,0,0]' AS d FROM documents WHERE embedding <=> $1 < 1 ORDER BY embedding <=> '[1,0,0]' LIMIT 3"
            )),
            Vec::<bool>::new()
        );
        // 配列リテラル内のカンマは項目区切りではない（距離項目は添字 1）。
        assert_eq!(
            select_list_distance_param_mask(&t(
                "SELECT ARRAY[1,2] AS a, embedding <=> $1 AS d FROM documents ORDER BY embedding <=> $1 LIMIT 3"
            )),
            vec![false, true]
        );
        // 65 項目以上でも添字 64 以降の印を失わない。
        let many = format!(
            "SELECT {}, embedding <=> $1 AS d FROM documents ORDER BY embedding <=> $1 LIMIT 3",
            vec!["id"; 64].join(", ")
        );
        let mask = select_list_distance_param_mask(&t(&many));
        assert_eq!(mask.len(), 65);
        assert_eq!(mask.iter().filter(|b| **b).count(), 1);
        assert_eq!(mask.get(64), Some(&true));
        // 項目ごとの印: 実リテラルの項目と `$n` の項目が混在しても `$n` の項目だけが立つ。
        assert_eq!(
            select_list_distance_param_mask(&t(
                "SELECT embedding <=> 'x' AS a, embedding <=> $1 AS b FROM documents ORDER BY embedding <=> $1"
            )),
            vec![false, true]
        );
    }

    #[test]
    fn order_by_distance_literal_is_param_false_for_real_literal() {
        let tokens = tokenize_with_params(
            "SELECT * FROM documents ORDER BY embedding <=> '[0.1,0.2,0.3]' LIMIT 5",
        )
        .expect("tokenize_with_params should succeed");
        assert!(!order_by_distance_literal_is_param(&tokens));
    }

    #[test]
    fn order_by_distance_literal_is_param_false_when_dollar_param_is_unrelated() {
        let tokens = tokenize_with_params(
            "SELECT * FROM documents WHERE lang = $1 ORDER BY embedding <=> '[0.1,0.2,0.3]' LIMIT 5",
        )
        .expect("tokenize_with_params should succeed");
        assert!(!order_by_distance_literal_is_param(&tokens));
    }

    #[test]
    fn order_by_distance_literal_is_param_false_for_hybrid_function_argument() {
        // hybrid 関数引数への `$n` はそもそも `validate_param_positions` が
        // `42601` で拒否するスコープ外だが、`order_by_distance_literal_is_param`
        // 単体はトークン列の形だけを見るため、このパターン（`DistanceOp` を
        // 伴わない）を誤って `true` としないことも確認する。
        let tokens = tokenize_with_params(
            "SELECT * FROM documents ORDER BY HYBRID_RRF(embedding, '[0.1,0.2,0.3]', body, 'q') LIMIT 5",
        )
        .expect("tokenize_with_params should succeed");
        assert!(!order_by_distance_literal_is_param(&tokens));
    }

    // `where_equality_literal_is_param` は `WHERE` 等価述語（パターン 4）の値が `$n` 由来か
    // 実リテラルかを出現順で正しく判定しなければならない。
    // 引用付き `"null"`／`"NULL"` の列名は `Ident` と同じ識別子として
    // 等価述語の走査・句境界判定に数える（`Token::QuotedNull` を読み飛ばさない）。
    #[test]
    fn quoted_null_column_is_counted_in_where_equality_flags() {
        let tokens = tokenize_with_params(
            "SELECT * FROM documents WHERE \"null\" <> 'x' AND \"NULL\" = $1 AND \"null\" = 'y' LIMIT 5",
        )
        .expect("tokenize_with_params should succeed");
        assert!(tokens.iter().any(|t| matches!(t, Token::QuotedNull(_))));
        assert_eq!(
            where_equality_literal_is_param_typed(&tokens, &[]),
            vec![false, true, false]
        );
    }

    #[test]
    fn quoted_null_after_returning_or_having_is_a_clause_boundary() {
        for tail in ["RETURNING \"NULL\"", "HAVING \"null\" = 'x'"] {
            let sql = format!("UPDATE t SET a = 'x' WHERE b = $1 {tail}");
            let tokens = tokenize_with_params(&sql).expect("tokenize");
            let (start, end) = where_region(&tokens).expect("where region");
            assert!(end > start && end < tokens.len(), "{sql}: end={end}");
            assert!(
                matches!(&tokens[end], Token::Ident(n) if n.eq_ignore_ascii_case(tail.split(' ').next().unwrap())),
                "{sql}"
            );
        }
    }

    #[test]
    fn where_equality_literal_is_param_detects_dollar_param() {
        let tokens = tokenize_with_params("SELECT * FROM documents WHERE mood = $1 LIMIT 5")
            .expect("tokenize_with_params should succeed");
        assert_eq!(where_equality_literal_is_param(&tokens), vec![true]);
    }

    #[test]
    fn where_equality_literal_is_param_false_for_real_literal() {
        let tokens = tokenize_with_params("SELECT * FROM documents WHERE mood = 'happy' LIMIT 5")
            .expect("tokenize_with_params should succeed");
        assert_eq!(where_equality_literal_is_param(&tokens), vec![false]);
    }

    #[test]
    fn where_equality_literal_is_param_preserves_occurrence_order_for_multiple_predicates() {
        let tokens = tokenize_with_params(
            "SELECT * FROM documents WHERE lang = $1 AND mood = 'happy' LIMIT 5",
        )
        .expect("tokenize_with_params should succeed");
        assert_eq!(where_equality_literal_is_param(&tokens), vec![true, false]);
    }

    #[test]
    fn where_equality_literal_is_param_empty_when_no_where_clause() {
        let tokens = tokenize_with_params("SELECT * FROM documents ORDER BY embedding <=> $1")
            .expect("tokenize_with_params should succeed");
        assert!(where_equality_literal_is_param(&tokens).is_empty());
    }

    #[test]
    fn accepts_using_plan_position() {
        assert_eq!(
            positions("SELECT * FROM documents USING PLAN($1) LIMIT 5").unwrap(),
            1
        );
    }

    #[test]
    fn accepts_using_operation_id_position() {
        assert_eq!(
            positions("INSERT INTO documents (id, body) VALUES (1, 'x') USING OPERATION_ID $1")
                .unwrap(),
            1
        );
    }

    #[test]
    fn accepts_where_equality_position() {
        assert_eq!(
            positions("SELECT * FROM documents WHERE lang = $1 LIMIT 5").unwrap(),
            1
        );
    }

    #[test]
    fn accepts_param_inside_insert_values_expression() {
        // Issue #1546: 式の内側の `$n` も構造上は受理する（型は推論段が決める）。
        for sql in [
            "INSERT INTO t (id, a) VALUES (1, upper($1)) USING OPERATION_ID 'op-1'",
            "INSERT INTO t (id, a) VALUES (1, round(1, $1)) USING OPERATION_ID 'op-1'",
            "INSERT INTO t (id, a) VALUES (1, ($1)) USING OPERATION_ID 'op-1'",
            "INSERT INTO t (id, a) VALUES (1, 1 + $1) USING OPERATION_ID 'op-1'",
            "INSERT INTO t (id, a) VALUES (1, 1), (2, ($1)) USING OPERATION_ID 'op-1'",
        ] {
            assert_eq!(positions(sql).unwrap(), 1, "{sql}");
        }
    }

    #[test]
    fn insert_values_expression_segments_carry_the_ordinal() {
        let tokens = lexer::tokenize_with_params(
            "INSERT INTO t (id, a, b) VALUES ($1, 1 + $2, upper($3)), (2, $4, ($5)) USING OPERATION_ID 'op-1'",
        )
        .unwrap();
        let segs = expr_param_segments(&tokens);
        let targets: Vec<ExprTarget> = segs.iter().map(|s| s.target.clone()).collect();
        assert_eq!(
            targets,
            vec![
                ExprTarget::Insert(1),
                ExprTarget::Insert(2),
                ExprTarget::Insert(2)
            ]
        );
        // `$1`・`$4` は要素単独（パターン 5）で式セグメントに載らない。
        let pos = positions_of(
            "INSERT INTO t (id, a, b) VALUES ($1, 1 + $2, upper($3)), (2, $4, ($5)) USING OPERATION_ID 'op-1'",
        );
        assert_eq!(pos[0], vec![ParamPosition::InsertValue(0)]);
        assert_eq!(pos[1], vec![ParamPosition::InExpr(0)]);
        assert_eq!(pos[3], vec![ParamPosition::InsertValue(1)]);
        assert_eq!(pos[4], vec![ParamPosition::InExpr(2)]);
    }

    #[test]
    fn insert_values_ordinals_with_expression_siblings() {
        assert_eq!(
            positions(
                "INSERT INTO t (id, a, b) VALUES ($1, 1+1, upper('a')), (2, $2, 'x') USING OPERATION_ID 'op-1'"
            )
            .unwrap(),
            2
        );
    }

    #[test]
    fn accepts_insert_values_position() {
        assert_eq!(
            positions("INSERT INTO documents (id, body) VALUES ($1, $2) USING OPERATION_ID 'op-1'")
                .unwrap(),
            2
        );
    }

    #[test]
    fn accepts_multi_row_insert_values_positions() {
        assert_eq!(
            positions(
                "INSERT INTO documents (id, body) VALUES ($1, $2), ($3, $4) USING OPERATION_ID 'op-1'"
            )
            .unwrap(),
            4
        );
    }

    #[test]
    fn rejects_limit_position() {
        assert!(
            positions("SELECT * FROM documents ORDER BY embedding <=> '[0]' LIMIT $1").is_err()
        );
    }

    #[test]
    fn rejects_offset_position() {
        // Issue #916・SQL-25 (b)・TASK-209: `OFFSET` は `$n` プレースホルダの許可
        // 位置（本モジュールドキュメントの表）に含まれない。広域取得の `OFFSET` へ
        // `$n` を渡す形は本モジュールの変更なしに構造上拒否される（許可リストに
        // 無い位置は一律 `42601`）。
        assert!(positions("SELECT * FROM documents LIMIT 5 OFFSET $1").is_err());
    }

    #[test]
    fn rejects_using_mode_position() {
        let err =
            positions("SELECT * FROM documents ORDER BY embedding <=> '[0]' LIMIT 5 USING MODE $1")
                .unwrap_err();
        assert_eq!(err.wire_code(), "42601");
    }

    #[test]
    fn rejects_param_in_with_statement() {
        // TASK-213・SQL-29 (b)（Issue #928）。
        let err =
            positions("WITH x AS (SELECT id FROM documents) SELECT * FROM x WHERE id = $1 LIMIT 5")
                .unwrap_err();
        assert_eq!(err.wire_code(), "42601");
    }

    #[test]
    fn rejects_hint_order_position() {
        assert!(positions(
            "SELECT * FROM documents ORDER BY embedding <=> '[0]' LIMIT 5 HINT ORDER($1)"
        )
        .is_err());
    }

    #[test]
    fn rejects_set_search_mode_position() {
        assert!(positions("SET search_mode = $1").is_err());
    }

    #[test]
    fn accepts_update_set_position() {
        // Issue #1544: 右辺全体が `$n` 単独の位置は受理する。
        assert_eq!(
            positions("UPDATE documents SET lang = $1 WHERE id = 1").unwrap(),
            1
        );
        assert_eq!(
            positions("UPDATE documents SET lang = $1, body = $2 WHERE id = $3").unwrap(),
            3
        );
    }

    #[test]
    fn accepts_update_set_position_inside_expression() {
        // Issue #1546: 式の内側の `$n` も構造上は受理する（型は推論段が決める）。
        for sql in [
            "UPDATE documents SET n = n + $1 WHERE id = 1",
            "UPDATE documents SET n = $1 + 1 WHERE id = 1",
            "UPDATE documents SET n = ($1) WHERE id = 1",
            "UPDATE documents SET lang = upper($1) WHERE id = 1",
            "UPDATE documents SET n = CASE WHEN m = $1 THEN 1 ELSE n END WHERE id = 1",
            // WHERE の無い UPDATE の RETURNING／USING 句も節末として切り出す。
            "UPDATE documents SET n = n + $1 RETURNING n",
            "UPDATE documents SET n = n + $1 USING OPERATION_ID $2",
        ] {
            assert!(positions(sql).is_ok(), "{sql}");
        }
        assert_eq!(
            positions("UPDATE documents SET n = n + $1 USING OPERATION_ID $2").unwrap(),
            2
        );
    }

    #[test]
    fn set_expression_segments_split_on_assignment_boundaries() {
        // 右辺内の `=` では代入先の列が切り替わらず、深さ 0 の `,` で右辺が区切られる。
        let tokens = lexer::tokenize_with_params(
            "UPDATE documents SET n = CASE WHEN m = $1 THEN 1 ELSE 0 END, lang = upper($2), body = $3 RETURNING n",
        )
        .unwrap();
        let segs = expr_param_segments(&tokens);
        let targets: Vec<ExprTarget> = segs.iter().map(|s| s.target.clone()).collect();
        assert_eq!(
            targets,
            vec![
                ExprTarget::Set("n".to_string()),
                ExprTarget::Set("lang".to_string())
            ]
        );
        // `body = $3`（パターン 6）は式セグメントにならず、RETURNING 以降は範囲外。
        let pos = positions_of(
            "UPDATE documents SET n = CASE WHEN m = $1 THEN 1 ELSE 0 END, lang = upper($2), body = $3 RETURNING n",
        );
        assert_eq!(pos[2], vec![ParamPosition::SetColumn("body".to_string())]);
    }

    #[test]
    fn still_rejects_expression_params_outside_set_and_values_regions() {
        // ON CONFLICT ... DO UPDATE SET の加算式はパターン 8（受理）。それ以外の式は `42601`。
        assert!(positions(
            "INSERT INTO t (id, n) VALUES (1, 1) ON CONFLICT (id) DO UPDATE SET n = upper($1) USING OPERATION_ID 'a'"
        )
        .is_err());
        // RETURNING 以降の `$n` は SET 節の範囲外。
        assert!(positions("UPDATE documents SET n = 1 RETURNING n + $1").is_err());
    }

    /// Issue #1748: 行値の代入の `$n` は列リストの位置で列に対応づく（SQL-50 (3)(4)・SQL-45 (6)）。
    #[test]
    fn accepts_update_set_row_value_positions() {
        for sql in [
            "UPDATE documents SET (a, b) = ($1, $2) WHERE id = 1",
            "UPDATE documents SET (a, b) = ROW($1, $2) WHERE id = 1",
            "UPDATE documents SET (a) = ROW($1)",
            "UPDATE documents SET (a, b) = ($1, upper($2)), c = $3 WHERE id = $4",
            "UPDATE documents SET (a, b) = (DEFAULT, $1)",
        ] {
            assert!(positions(sql).is_ok(), "{sql}");
        }
    }

    /// Issue #1748: 列と要素の数の不一致・形の崩れは何も登録せず `42601`（fail-closed）。
    #[test]
    fn rejects_malformed_update_set_row_value() {
        for sql in [
            "UPDATE documents SET (a, b) = ($1) WHERE id = 1",
            "UPDATE documents SET (a, b) = ($1, $2, $3)",
            "UPDATE documents SET (a, b) = $1",
            "UPDATE documents SET (a, b = ($1, $2)",
            "INSERT INTO t (id, a, b) VALUES (1, 1, 1) ON CONFLICT (id) DO UPDATE SET (a, b) = ($1, $2)",
        ] {
            assert_eq!(
                positions(sql).map_err(|e| e.wire_code().to_string()),
                Err("42601".to_string()),
                "{sql}"
            );
        }
    }

    /// Issue #1748: 要素ごとにパターン 6（単独）／パターン 7（式）へ振り分け、WHERE は従来どおり。
    #[test]
    fn row_value_elements_infer_set_columns_and_expression_segments() {
        let pos =
            positions_of("UPDATE documents SET (a, b) = ($1, upper($2)), c = $3 WHERE id = $4");
        assert_eq!(pos[0], vec![ParamPosition::SetColumn("a".to_string())]);
        assert_eq!(pos[1], vec![ParamPosition::InExpr(0)]);
        assert_eq!(pos[2], vec![ParamPosition::SetColumn("c".to_string())]);
        assert_eq!(pos[3], vec![ParamPosition::WhereColumn("id".to_string())]);
        let pos = positions_of("UPDATE documents SET (a, b) = ROW($1, $2) WHERE id = 1");
        assert_eq!(pos[0], vec![ParamPosition::SetColumn("a".to_string())]);
        assert_eq!(pos[1], vec![ParamPosition::SetColumn("b".to_string())]);
    }

    /// 回帰: 括弧つきの単一右辺（行値ではない）の扱いは変えない。
    #[test]
    fn parenthesized_scalar_set_rhs_is_unchanged() {
        let pos = positions_of("UPDATE documents SET n = ($1) WHERE id = 1");
        assert_eq!(pos[0], vec![ParamPosition::InExpr(0)]);
    }

    #[test]
    fn set_position_infers_target_column() {
        let pos = positions_of("UPDATE documents SET lang = $1, body = $2 WHERE id = $3");
        assert_eq!(pos[0], vec![ParamPosition::SetColumn("lang".to_string())]);
        assert_eq!(pos[1], vec![ParamPosition::SetColumn("body".to_string())]);
        assert_eq!(pos[2], vec![ParamPosition::WhereColumn("id".to_string())]);
    }

    #[test]
    fn accepts_where_equality_for_update_predicate_form() {
        // `UPDATE ... SET ... WHERE <col> = $n` は SET 側を拒否しつつ WHERE 側の
        // 等価条件は受理する（両者が同じ `Ident '=' $n` の字面を持つため、
        // WHERE 節の範囲判定でのみ区別する）。
        assert_eq!(
            positions("UPDATE documents SET lang = 'ja' WHERE id_tag = $1").unwrap(),
            1
        );
    }

    #[test]
    fn accepts_upsert_add_param_for_each_conflict_target_form() {
        for sql in [
            "INSERT INTO t (id, n) VALUES (1, 1) ON CONFLICT (id) DO UPDATE SET n = n + $1 USING OPERATION_ID 'a'",
            "INSERT INTO t (id, n) VALUES (1, 1) ON CONFLICT ON CONSTRAINT t_pkey DO UPDATE SET n = n + $1",
            "INSERT INTO t VALUES (1, 1) ON CONFLICT (id) DO UPDATE SET n = n + $1 RETURNING n",
        ] {
            assert_eq!(positions(sql).unwrap(), 1, "{sql}");
            assert_eq!(
                positions_of(sql),
                vec![vec![ParamPosition::UpsertAddColumn("n".to_string())]],
                "{sql}"
            );
        }
    }

    #[test]
    fn accepts_upsert_add_param_with_trailing_semicolon() {
        let sql = "INSERT INTO t (id, n) VALUES (1, 0) ON CONFLICT (id) DO UPDATE SET n = n + $1;";
        assert_eq!(positions(sql).unwrap(), 1, "{sql}");
        assert_eq!(
            positions_of(sql),
            vec![vec![ParamPosition::UpsertAddColumn("n".to_string())]],
        );
    }

    #[test]
    fn accepts_upsert_add_param_with_default_values() {
        let sql = "INSERT INTO t DEFAULT VALUES ON CONFLICT (id) DO UPDATE SET n = n + $1";
        assert_eq!(positions(sql).unwrap(), 1, "{sql}");
        assert_eq!(
            positions_of(sql),
            vec![vec![ParamPosition::UpsertAddColumn("n".to_string())]],
        );
    }

    #[test]
    fn upsert_add_param_handles_multiple_assignments_and_values_params() {
        let pos = positions_of(
            "INSERT INTO t (id, a, b) VALUES ($1, $2, 3) ON CONFLICT (id) DO UPDATE SET a = a + $3, b = EXCLUDED.b, c = c + $4",
        );
        assert_eq!(pos[0], vec![ParamPosition::InsertValue(0)]);
        assert_eq!(pos[1], vec![ParamPosition::InsertValue(1)]);
        assert_eq!(
            pos[2],
            vec![ParamPosition::UpsertAddColumn("a".to_string())]
        );
        assert_eq!(
            pos[3],
            vec![ParamPosition::UpsertAddColumn("c".to_string())]
        );
    }

    #[test]
    fn rejects_unsupported_upsert_add_param_shapes() {
        for sql in [
            "INSERT INTO t (id, n, m) VALUES (1, 1, 1) ON CONFLICT (id) DO UPDATE SET n = m + $1",
            "INSERT INTO t (id, n) VALUES (1, 1) ON CONFLICT (id) DO UPDATE SET n = $1 + n",
            "INSERT INTO t (id, n) VALUES (1, 1) ON CONFLICT (id) DO UPDATE SET n = n + $1 + 1",
            "INSERT INTO t (id, n) VALUES (1, 1) ON CONFLICT (id) DO UPDATE SET n = n + -$1",
            "INSERT INTO t (id, n) VALUES (1, 1) ON CONFLICT (id) DO UPDATE SET n = n + $1::int",
            "INSERT INTO t (id, n) VALUES (1, 1) ON CONFLICT (id) DO UPDATE SET n = EXCLUDED.n + $1",
            "INSERT INTO t (id, n) VALUES (1, 1) ON CONFLICT (id) DO UPDATE SET n = n + 1 RETURNING n + $1",
        ] {
            assert!(positions(sql).is_err(), "{sql}");
        }
    }

    /// `DO UPDATE SET ... WHERE <条件>` 内の `$n`（SQL-49 (3)、Issue #1740）は、等値でも
    /// 式の内側でも受理しない（束縛側が序数を持たず、黙った誤解釈になるため）。
    /// SET 側の加算 `$n`（パターン 8）は WHERE が続いても受理を保つ。
    #[test]
    fn rejects_param_inside_do_update_where_region() {
        for sql in [
            "INSERT INTO t (id, n) VALUES (1, 1) ON CONFLICT (id) DO UPDATE SET n = EXCLUDED.n WHERE n = $1",
            "INSERT INTO t (id, n) VALUES (1, 1) ON CONFLICT (id) DO UPDATE SET n = EXCLUDED.n WHERE n < $1",
            "INSERT INTO t (id, n) VALUES (1, 1) ON CONFLICT (id) DO UPDATE SET n = EXCLUDED.n WHERE n + $1 > 2",
            "INSERT INTO t (id, n) VALUES (1, 1) ON CONFLICT (id) DO UPDATE SET n = EXCLUDED.n WHERE t.n = $1",
            "INSERT INTO t (id, n) VALUES (1, 1) ON CONFLICT (id) DO UPDATE SET n = n + $1 WHERE n = $2 USING OPERATION_ID 'a'",
        ] {
            assert!(positions(sql).is_err(), "{sql}");
        }
        let ok = "INSERT INTO t (id, n) VALUES (1, 1) ON CONFLICT (id) DO UPDATE SET n = n + $1 WHERE n = 1";
        assert!(positions(ok).is_ok(), "{ok}");
    }

    /// `DO UPDATE SET` を含むだけの文では、手前の `INSERT ... SELECT ... WHERE col = $n`
    /// （パターン 4）は従来どおり束縛可能（`DO UPDATE ... WHERE` の除外に巻き込まない）。
    #[test]
    fn accepts_select_where_param_before_do_update_set() {
        let sql = "INSERT INTO t (id, n) SELECT id, n FROM s WHERE id = $1 ON CONFLICT (id) DO UPDATE SET n = EXCLUDED.n";
        assert!(positions(sql).is_ok(), "{sql}");
    }

    #[test]
    fn rejects_on_conflict_do_update_set_position() {
        assert!(positions(
            "INSERT INTO documents (id, body) VALUES (1, 'x') ON CONFLICT (id) DO UPDATE SET body = $1 USING OPERATION_ID 'op-1'"
        )
        .is_err());
    }

    #[test]
    fn rejects_hybrid_function_argument_position() {
        assert!(positions(
            "SELECT * FROM documents ORDER BY HYBRID_RRF(embedding, $1, body, 'q') LIMIT 5"
        )
        .is_err());
    }

    // Issue #2430・SQL-78: SELECT の WHERE の非等価比較・BETWEEN は受理する（パターン 9）。
    #[test]
    fn accepts_select_where_non_equality_and_between_positions() {
        for sql in [
            "SELECT * FROM documents WHERE id > $1 LIMIT 5",
            "SELECT * FROM documents WHERE n < $1 LIMIT 5",
            "SELECT * FROM documents WHERE n <= $1 LIMIT 5",
            "SELECT * FROM documents WHERE n >= $1 LIMIT 5",
            "SELECT * FROM documents WHERE n <> $1 LIMIT 5",
            "SELECT * FROM documents WHERE n != $1 LIMIT 5",
            "SELECT * FROM documents WHERE n BETWEEN $1 AND $2 LIMIT 5",
            "SELECT * FROM documents WHERE n NOT BETWEEN $1 AND $2 AND m > $3 LIMIT 5",
            "SELECT * FROM documents WHERE (a > $1 OR b = $2) AND c < $3 LIMIT 5",
            "SELECT * FROM documents WHERE NOT a > $1 LIMIT 5",
            "SELECT * FROM documents WHERE $1 < $2 LIMIT 5",
        ] {
            assert!(positions(sql).is_ok(), "{sql}");
        }
    }

    // Issue #2431・SQL-78: 述語形 UPDATE／DELETE の WHERE でも同じ位置を受理する。
    #[test]
    fn accepts_predicate_dml_where_non_equality_and_between_positions() {
        for sql in [
            "UPDATE documents SET s = 'x' WHERE n > $1",
            "UPDATE documents SET s = 'x' WHERE n <= $1 RETURNING id",
            "UPDATE documents SET s = $1 WHERE n >= $2 USING OPERATION_ID 'x'",
            "UPDATE documents SET s = 'x' WHERE n <> $1 AND m != $2",
            "UPDATE documents SET s = 'x' WHERE n NOT BETWEEN $1 AND $2",
            "DELETE FROM documents WHERE n < $1",
            "DELETE FROM documents WHERE n BETWEEN $1 AND $2 RETURNING n",
            "DELETE FROM documents WHERE n > $1 USING OPERATION_ID 'x'",
            "DELETE FROM documents WHERE $1 < $2",
        ] {
            assert!(positions(sql).is_ok(), "{sql}");
        }
    }

    // Issue #1783・SQL-54: `<列> IS [NOT] DISTINCT FROM $n`（パターン 10）の受理・分類・ダミー置換。
    #[test]
    fn accepts_is_distinct_from_position_and_infers_column() {
        for sql in [
            "SELECT * FROM documents WHERE n IS DISTINCT FROM $1 LIMIT 5",
            "SELECT * FROM documents WHERE n IS NOT DISTINCT FROM $1 AND m > $2 LIMIT 5",
            "SELECT * FROM documents WHERE NOT (a = 1 OR n IS DISTINCT FROM $1) LIMIT 5",
            "UPDATE documents SET s = 'x' WHERE n IS NOT DISTINCT FROM $1 USING OPERATION_ID 'x'",
            "DELETE FROM documents WHERE n IS DISTINCT FROM $1 RETURNING n",
        ] {
            assert!(positions(sql).is_ok(), "{sql}");
        }
        let got = positions_of("SELECT * FROM documents WHERE s IS NOT DISTINCT FROM $1 LIMIT 5");
        assert_eq!(got, vec![vec![ParamPosition::WhereColumn("s".to_string())]]);
    }

    #[test]
    fn rejects_is_distinct_from_positions_outside_pattern_10() {
        for sql in [
            // 逆向き・両辺 `$n`・式の内側・型変換・右辺の続き
            "SELECT * FROM documents WHERE $1 IS DISTINCT FROM n LIMIT 5",
            "SELECT * FROM documents WHERE $1 IS DISTINCT FROM $2 LIMIT 5",
            "SELECT * FROM documents WHERE n + 1 IS DISTINCT FROM $1 LIMIT 5",
            "SELECT * FROM documents WHERE n IS DISTINCT FROM $1 + 1 LIMIT 5",
            "SELECT * FROM documents WHERE n IS DISTINCT FROM $1::int LIMIT 5",
            // 集合演算・INSERT ... ON CONFLICT DO UPDATE ... WHERE は対象外
            "SELECT n FROM a WHERE n IS DISTINCT FROM $1 UNION SELECT n FROM b",
        ] {
            assert!(positions(sql).is_err(), "{sql}");
        }
    }

    /// Describe 用ダミーは列型に依らず `NULL` に置換される（序数フラグは増えない）。
    #[test]
    fn is_distinct_from_dummy_is_null_and_not_counted_as_equality_literal() {
        let sql = "SELECT * FROM t WHERE a = $1 AND d IS NOT DISTINCT FROM $2";
        let tokens = crate::sql::lexer::tokenize_with_params(sql).expect("tokenize");
        let dummy = substitute_dummy_typed(&tokens, &[]);
        assert!(
            dummy.contains(&Token::Ident("NULL".to_string())),
            "{dummy:?}"
        );
        assert!(dummy.contains(&Token::StringLiteral("0".to_string())));
        assert_eq!(
            where_equality_literal_is_param_typed(&tokens, &[]),
            vec![true]
        );
    }

    // Issue #1787・SQL-55: `<列> (~|~*|!~|!~*) $n`（パターン 11）の受理・分類・拒否位置・ダミー置換。
    #[test]
    fn accepts_regex_match_position_and_classifies_as_text() {
        for sql in [
            "SELECT * FROM documents WHERE s ~ $1 LIMIT 5",
            "SELECT * FROM documents WHERE s ~* $1 AND m > $2 LIMIT 5",
            "SELECT * FROM documents WHERE NOT (a = 1 OR s !~ $1) LIMIT 5",
            "UPDATE documents SET s = 'x' WHERE s !~* $1 USING OPERATION_ID 'x'",
            "DELETE FROM documents WHERE s ~ $1 RETURNING n",
        ] {
            assert!(positions(sql).is_ok(), "{sql}");
        }
        // 左辺が数値列でも型は常に text。
        let got = positions_of("SELECT * FROM documents WHERE n ~ $1 LIMIT 5");
        assert_eq!(got, vec![vec![ParamPosition::Text]]);
    }

    #[test]
    fn rejects_regex_match_positions_outside_pattern_11() {
        for sql in [
            // 逆向き・両辺 `$n`・式の内側・型変換・右辺の続き
            "SELECT * FROM documents WHERE $1 ~ s LIMIT 5",
            "SELECT * FROM documents WHERE $1 ~ $2 LIMIT 5",
            "SELECT * FROM documents WHERE lower(s) ~ $1 LIMIT 5",
            "SELECT * FROM documents WHERE s ~ $1::text LIMIT 5",
            "SELECT * FROM documents WHERE s ~ $1 || 'x' LIMIT 5",
            // 集合演算は対象外
            "SELECT s FROM a WHERE s ~ $1 UNION SELECT s FROM b",
        ] {
            assert!(positions(sql).is_err(), "{sql}");
        }
    }

    /// 正規表現マッチの `$n` は等価の序数に数えず、Describe 用ダミーは正しい正規表現 `'0'`。
    #[test]
    fn regex_match_dummy_is_valid_pattern_and_not_counted_as_equality_literal() {
        let sql = "SELECT * FROM t WHERE a = $1 AND s ~* $2";
        let tokens = crate::sql::lexer::tokenize_with_params(sql).expect("tokenize");
        let dummy = substitute_dummy_typed(&tokens, &[]);
        assert!(dummy.contains(&Token::RegexMatchCi));
        assert!(dummy.contains(&Token::StringLiteral("0".to_string())));
        assert_eq!(
            where_equality_literal_is_param_typed(&tokens, &[]),
            vec![true]
        );
    }

    #[test]
    fn rejects_non_equality_positions_outside_pattern_9() {
        for sql in [
            // 逆向き・左辺が `$n` の BETWEEN・片側だけの BETWEEN
            "SELECT * FROM documents WHERE $1 < n LIMIT 5",
            "SELECT * FROM documents WHERE $1 BETWEEN 1 AND 2 LIMIT 5",
            "SELECT * FROM documents WHERE n BETWEEN 1 AND $1 LIMIT 5",
            "SELECT * FROM documents WHERE n BETWEEN $1 AND 2 LIMIT 5",
            // 式の一部・型変換
            "SELECT * FROM documents WHERE 1 + n > $1 LIMIT 5",
            "SELECT * FROM documents WHERE n > $1 + 1 LIMIT 5",
            "SELECT * FROM documents WHERE n > $1::int LIMIT 5",
            // GROUP BY／HAVING の後ろ
            "SELECT n FROM documents GROUP BY n HAVING n > $1",
            // 述語形 UPDATE／DELETE でも範囲外の形は拒否（Issue #2431）
            "UPDATE documents SET n = 1 WHERE $1 < n",
            "DELETE FROM documents WHERE $1 < n",
            "DELETE FROM documents WHERE n BETWEEN $1 AND 2",
            "DELETE FROM documents WHERE n > $1 + 1",
            "UPDATE documents SET n = 1 WHERE n > $1::int",
            "UPDATE documents SET n = 1 WHERE 1 + n > $1",
            // INSERT ... ON CONFLICT DO UPDATE ... WHERE は対象外
            "INSERT INTO documents (id, n) VALUES (1, 2) ON CONFLICT (id) DO UPDATE SET n = 3 WHERE documents.n > $1",
            // 集合演算
            "SELECT id FROM t WHERE n > $1 UNION SELECT id FROM t WHERE n < 3",
        ] {
            assert!(positions(sql).is_err(), "{sql}");
        }
    }

    #[test]
    fn set_op_real_literal_compare_is_not_skipped_by_dummy_flags() {
        // 回帰: 枝末の実リテラル Compare も数え、同じ文の `$n` 等価の
        // `true` が実リテラルの検証省略へずれ込まないこと。
        let tokens = crate::sql::lexer::tokenize_with_params(
            "SELECT day FROM t WHERE day > 'not-a-date' UNION SELECT day FROM t WHERE day = $1 LIMIT 5",
        )
        .expect("lex");
        let flags = where_equality_literal_is_param_typed(&tokens, &[]);
        // 枝ごとの区画（長さ 1）を枝順に連結する。
        assert_eq!(flags, vec![false, true]);
    }

    // 回帰: 枝ごとにフラグを持ち、第 1 枝の `$n` 由来のフラグが
    // 第 2 枝の実リテラルへ漏れず、実リテラルの検証も維持される。
    #[test]
    fn set_op_flags_are_per_branch_padded() {
        let tokens = crate::sql::lexer::tokenize_with_params(
            "SELECT day FROM t WHERE day = $1 UNION SELECT day FROM t WHERE day = '2024-01-01' LIMIT 5",
        )
        .expect("lex");
        assert_eq!(
            where_equality_literal_is_param_typed(&tokens, &[]),
            vec![true, false]
        );
        let tokens = crate::sql::lexer::tokenize_with_params(
            "SELECT day FROM t WHERE a = $1 AND b = $2 UNION SELECT day FROM t WHERE day = '2024-01-01'",
        )
        .expect("lex");
        assert_eq!(
            where_equality_literal_is_param_typed(&tokens, &[]),
            vec![true, true, false, false]
        );
    }

    // 回帰: 列名 `between` の RETURNING は SET 領域の終端になる。
    #[test]
    fn update_set_region_ends_at_returning_before_between_column() {
        for sql in [
            "UPDATE t SET c = $1 RETURNING between",
            "UPDATE t SET c = $1 RETURNING between WHERE x = 1",
        ] {
            let tokens = crate::sql::lexer::tokenize_with_params(sql).expect("lex");
            let (_, end) = set_region(&tokens).expect("region");
            assert!(
                matches!(tokens.get(end), Some(Token::Ident(n)) if n.eq_ignore_ascii_case("RETURNING")),
                "{sql}"
            );
        }
    }

    #[test]
    fn infer_positions_classifies_select_where_non_equality_forms() {
        let got = positions_of(
            "SELECT * FROM t WHERE a > $1 AND b NOT BETWEEN $2 AND $3 AND $4 < $5 LIMIT 5",
        );
        assert_eq!(got[0], vec![ParamPosition::WhereColumn("a".into())]);
        assert_eq!(got[1], vec![ParamPosition::WhereColumn("b".into())]);
        assert_eq!(got[2], vec![ParamPosition::WhereColumn("b".into())]);
        assert_eq!(got[3], vec![ParamPosition::WhereIndeterminate]);
        assert_eq!(got[4], vec![ParamPosition::WhereIndeterminate]);
    }

    // Describe 用ダミーフラグの序数: 実リテラル・`$n` を問わず、`Compare`／`Between`／`<>` を
    // トークン出現順に 1 葉 1 要素で数える（束縛側の消費と一致させる不変条件）。
    #[test]
    fn dummy_flags_count_compare_between_and_not_equal_in_token_order() {
        let tokens = tokenize_with_params(
            "SELECT * FROM t WHERE d > '2024-01-01' AND e = $1 AND f <> $2 AND g BETWEEN $3 AND $4 \
             AND h <= $5 AND i NOT BETWEEN 'a' AND 'b' LIMIT 5",
        )
        .expect("tokenize");
        assert_eq!(
            where_equality_literal_is_param(&tokens),
            vec![false, true, true, true, true, false]
        );
        // 数値種別の `$n`（式述語になる）は数えない。
        let kinds = [
            ParamLiteralKind::String,
            ParamLiteralKind::Integer,
            ParamLiteralKind::Integer,
            ParamLiteralKind::Integer,
            ParamLiteralKind::String,
        ];
        assert_eq!(
            where_equality_literal_is_param_typed(&tokens, &kinds),
            vec![false, true, true, false]
        );
    }

    #[test]
    fn dummy_flags_ignore_non_leaf_comparisons() {
        let tokens = tokenize_with_params(
            "SELECT * FROM t WHERE 1 + a > 'x' AND b > 'y'::text AND c > $1 + 1 LIMIT 5",
        );
        // `$1 + 1` は式。ここでは構文検査を通さずフラグ計算だけを確認する。
        let tokens = tokens.expect("tokenize");
        assert_eq!(where_equality_literal_is_param(&tokens), Vec::<bool>::new());
    }

    // `GROUP`/`HAVING`/`RETURNING`/`USING`/`ON` は
    // キーワード化されておらず正当な列名としても使えるため、`WHERE <col> = $n`
    // の `col` がこれらの語と一致する場合でも句境界と誤認せず等価条件として
    // 受理しなければならない。
    #[test]
    fn accepts_where_equality_when_column_name_matches_boundary_word() {
        for word in ["using", "group", "having", "returning", "on"] {
            let sql = format!("SELECT * FROM documents WHERE {word} = $1 LIMIT 5");
            assert_eq!(
                positions(&sql).unwrap_or_else(|e| panic!("{word} should be accepted: {e:?}")),
                1,
                "column named `{word}` should not be treated as a clause boundary"
            );
        }
    }

    #[test]
    fn accepts_where_equality_when_column_name_matches_boundary_word_with_trailing_clause() {
        // 境界語が列名として使われたあとに、本物の句境界（`ORDER BY`）が
        // 続く場合でも WHERE 領域が正しく閉じられ、当該 `ORDER BY` の
        // ベクトル距離パラメータは通常どおり受理されることを確認する。
        assert_eq!(
            positions("SELECT * FROM documents WHERE using = $1 ORDER BY embedding <=> $2 LIMIT 5")
                .unwrap(),
            2
        );
    }

    // PR #1012 codex 指摘の回帰: `GROUP`/`HAVING`/`RETURNING`/`USING`/`ON` を
    // 関数名とする UDF 呼び出し（直後が `(`）は、比較演算子を直後に伴わない
    // ため旧実装では無条件に句境界と誤認され、その後に続く本来許可される
    // `$n`（`lang = $n`）まで `42601` で拒否されていた。UDF 呼び出しの直後に
    // `WHERE` 等価条件の `$n` が続く場合、正しく受理されなければならない
    // （安全側の判定は崩さない——境界語が UDF 呼び出し以外の形で現れる場合の
    // 挙動は他のテストが固定するとおり無変更）。
    #[test]
    fn accepts_where_equality_after_udf_call_named_like_boundary_word() {
        for word in ["using", "group", "having", "returning", "on"] {
            let sql =
                format!("SELECT * FROM documents WHERE {word}(body) = 'x' AND lang = $1 LIMIT 5");
            assert_eq!(
                positions(&sql).unwrap_or_else(|e| panic!(
                    "UDF call named `{word}` should not close the WHERE region: {e:?}"
                )),
                1,
                "UDF call named `{word}` must not be treated as a clause boundary"
            );
        }
    }

    // 同上の裏返し: 本物の句境界（`GROUP BY`・`USING OPERATION_ID`）はこの変更
    // 後も引き続き `WHERE` 領域を正しく終端し、句境界より後ろに現れる
    // `$n`（許可形状外の位置）は従来どおり `42601` のまま拒否されなければ
    // ならない（fail-closed の維持）。
    #[test]
    fn rejects_dollar_param_placed_after_real_group_by_boundary() {
        let sql = "SELECT COUNT(*) FROM documents WHERE lang = 'ja' GROUP BY lang HAVING $1 = 1";
        let err = positions(sql).unwrap_err();
        assert_eq!(err.wire_code(), "42601");
    }

    // PR #1012 のレビュー指摘の回帰: `BY` は字句解析で `Keyword::By` になる
    // ため、`GROUP` の直後を `Ident("BY")` で照合していた旧実装では本物の
    // `GROUP BY` が句境界と認識されず、`WHERE` 領域が `GROUP BY` 以降まで延びて
    // `GROUP BY <col> = $n` の `$n` をパターン 4（WHERE 等価）として誤受理して
    // いた。`HAVING` 等の他の境界に頼らず `GROUP BY` だけで領域が閉じることを
    // 固定する（既存の範囲外パラメータと同じ `42601`）。
    #[test]
    fn rejects_dollar_param_in_equality_form_after_group_by_boundary() {
        for sql in [
            "SELECT lang, COUNT(*) AS n FROM documents WHERE lang = 'ja' GROUP BY lang = $1",
            "SELECT lang, COUNT(*) AS n FROM documents WHERE lang = 'ja' group by lang = $1",
            "SELECT lang, COUNT(*) AS n FROM documents WHERE lang = $1 GROUP BY lang = $2",
        ] {
            let err = positions(sql).unwrap_err();
            assert_eq!(err.wire_code(), "42601", "sql = {sql}");
        }
    }

    /// SQL/JSON 問い合わせ関数の句語（`RETURNING`・`ON`）が括弧内にあっても WHERE 領域を閉じず、
    /// 括弧の外の本物の `RETURNING` では閉じる（Issue #2187）。
    #[test]
    fn where_region_ignores_returning_and_on_inside_parentheses() {
        let tokens = tokenize_with_params(
            "SELECT id FROM t WHERE JSON_VALUE(d, '$.a' RETURNING text NULL ON ERROR) = $1 \
             AND lang = $2",
        )
        .expect("tokenize_with_params should succeed");
        let (_, end) = where_region(&tokens).expect("WHERE region should exist");
        assert_eq!(end, tokens.len());
        let tokens = tokenize_with_params(
            "DELETE FROM t WHERE JSON_EXISTS(d, '$.a' FALSE ON ERROR) AND lang = $1 RETURNING id",
        )
        .expect("tokenize_with_params should succeed");
        let (_, end) = where_region(&tokens).expect("WHERE region should exist");
        assert!(matches!(tokens.get(end), Some(Token::Ident(n)) if n == "RETURNING"));
    }

    /// 列名 `returning` の `[NOT] BETWEEN $a AND $b` は RETURNING 句境界とみなさず受理する。
    #[test]
    fn where_region_keeps_returning_column_before_between() {
        for sql in [
            "SELECT id FROM t WHERE returning BETWEEN $1 AND $2 LIMIT 5",
            "SELECT id FROM t WHERE returning NOT BETWEEN $1 AND $2 LIMIT 5",
        ] {
            let tokens = tokenize_with_params(sql).expect("tokenize_with_params should succeed");
            let (_, end) = where_region(&tokens).expect("WHERE region should exist");
            assert!(
                matches!(
                    tokens.get(end),
                    Some(Token::Keyword(crate::sql::lexer::Keyword::Limit))
                ),
                "sql = {sql}"
            );
        }
    }

    /// WITH 本体内の `UNION` はダミーフラグの枝分割に数えない（`SetTree` の葉でない）。
    /// 本体外の集合演算は従来どおり枝ごとに分割される。
    #[test]
    fn cte_body_set_operator_does_not_split_dummy_flags() {
        let flags = |sql: &str| {
            let tokens = tokenize_with_params(sql).expect("tokenize_with_params should succeed");
            where_equality_literal_is_param_typed(&tokens, &[])
        };
        assert_eq!(
            flags(
                "WITH c AS (SELECT a FROM t UNION SELECT a FROM t) \
                 SELECT a FROM c WHERE a = $1"
            ),
            vec![true]
        );
        assert_eq!(
            flags(
                "WITH c AS MATERIALIZED (SELECT a FROM t UNION ALL SELECT a FROM t) \
                 SELECT a FROM c WHERE a = 'x'"
            ),
            vec![false]
        );
        assert_eq!(
            flags("SELECT a FROM t WHERE a = $1 UNION SELECT a FROM t WHERE a = 'x'"),
            vec![true, false]
        );
    }

    /// SQL-62・Issue #1866: FROM の派生表を含む文の `$n` は一律 `42601`（内側の述語の合成で位置と
    /// 束縛先がずれうるため）。派生表を含まない文は従来どおり受理される。
    #[test]
    fn params_are_rejected_in_statements_with_derived_tables() {
        for sql in [
            "SELECT a FROM (SELECT a FROM t WHERE a = $1) x",
            "SELECT a FROM (SELECT a FROM t) x WHERE a = $1",
        ] {
            let tokens = tokenize_with_params(sql).expect("tokenize_with_params should succeed");
            let e = validate_param_positions(&tokens).expect_err("must be rejected");
            assert_eq!(e.wire_code(), "42601", "{sql}");
        }
        let tokens = tokenize_with_params("SELECT a FROM t WHERE a = $1").expect("tokenize");
        assert_eq!(validate_param_positions(&tokens).expect("accepted"), 1);
    }

    /// 集計の `FILTER (WHERE ...)` の `WHERE` は文の `WHERE` 領域の開始に選ばない（SQL-57・
    /// Issue #1806）。FILTER 内の `$n` は `42601`。
    #[test]
    fn where_region_skips_aggregate_filter_where() {
        let flags = |sql: &str| {
            let tokens = tokenize_with_params(sql).expect("tokenize_with_params should succeed");
            where_equality_literal_is_param(&tokens)
        };
        assert_eq!(
            flags("SELECT count(*) FILTER (WHERE a = 'x') FROM t WHERE b = $1"),
            vec![true]
        );
        assert!(flags("SELECT count(*) FILTER (WHERE a = 'x') FROM t").is_empty());
        let err = positions("SELECT count(*) FILTER (WHERE a = $1) FROM t").unwrap_err();
        assert_eq!(err.wire_code(), "42601");

        // FILTER 内の部分クエリが持つ `WHERE` も文の `WHERE` 領域に選ばない。
        let sub = "SELECT count(*) FILTER (WHERE a IN (SELECT x FROM u WHERE y = 'z')) FROM t WHERE b = $1";
        assert_eq!(flags(sub), vec![true]);
        assert!(positions(sub).is_ok());
        assert_eq!(
            flags("SELECT count(*) FILTER (WHERE a IN (SELECT x FROM u WHERE y = 'z')) FROM t WHERE b = 'q' AND c = $1"),
            vec![false, true]
        );
    }

    #[test]
    fn where_region_closes_at_real_group_by_boundary() {
        let tokens = tokenize_with_params(
            "SELECT lang, COUNT(*) AS n FROM documents WHERE lang = $1 GROUP BY lang = 'x'",
        )
        .expect("tokenize_with_params should succeed");
        let (start, end) = where_region(&tokens).expect("WHERE region should exist");
        assert!(matches!(
            tokens.get(start),
            Some(Token::Keyword(crate::sql::lexer::Keyword::Where))
        ));
        assert!(matches!(tokens.get(end), Some(Token::Ident(name)) if name == "GROUP"));
        // `GROUP BY` より後ろの等価形は WHERE 等価述語として数えない。
        assert_eq!(where_equality_literal_is_param(&tokens), vec![true]);
    }

    #[test]
    fn accepts_real_using_operation_id_boundary_after_where_predicate() {
        // 本物の `USING OPERATION_ID` 句（直後が `OPERATION_ID`）は、UDF 呼び出し
        // （直後が `(`）と区別され、引き続き `WHERE` 領域を正しく終端したうえで
        // パターン 3 として許可されることを固定する。
        let sql = "UPDATE documents SET lang = 'en' WHERE id_tag = 'x' USING OPERATION_ID $1";
        assert_eq!(positions(sql).unwrap(), 1);
    }

    #[test]
    fn rejects_parameter_number_over_max() {
        let sql = format!(
            "SELECT * FROM documents WHERE lang = ${}",
            (MAX_PARAMS as u32) + 1
        );
        let err = positions(&sql).unwrap_err();
        assert_eq!(err.wire_code(), "54000");
    }

    #[test]
    fn accepts_parameter_number_at_max() {
        let sql = format!("SELECT * FROM documents WHERE lang = ${MAX_PARAMS}");
        assert!(positions(&sql).is_ok());
    }

    #[test]
    fn no_params_yields_zero_count() {
        assert_eq!(positions("SELECT * FROM documents LIMIT 5").unwrap(), 0);
    }

    #[test]
    fn substitute_dummy_replaces_every_param_with_string_literal() {
        let tokens = tokenize_with_params("embedding <=> $1").expect("tokenize should succeed");
        let dummy = substitute_dummy(&tokens);
        assert_eq!(
            dummy,
            vec![
                Token::Ident("embedding".to_string()),
                Token::DistanceOp(lexer::DistanceKind::Cosine),
                Token::StringLiteral("0".to_string()),
            ]
        );
    }

    #[test]
    fn substitute_values_maps_each_param_to_its_value() {
        let tokens =
            tokenize_with_params("WHERE lang = $1 AND lang = $2").expect("tokenize should succeed");
        let substituted =
            substitute_values(&tokens, &["ja".to_string(), "en".to_string()]).unwrap();
        assert_eq!(
            substituted,
            vec![
                Token::Keyword(crate::sql::lexer::Keyword::Where),
                Token::Ident("lang".to_string()),
                Token::Punct('='),
                Token::StringLiteral("ja".to_string()),
                Token::Keyword(crate::sql::lexer::Keyword::And),
                Token::Ident("lang".to_string()),
                Token::Punct('='),
                Token::StringLiteral("en".to_string()),
            ]
        );
    }

    #[test]
    fn substitute_values_repeated_param_reuses_same_value() {
        let tokens =
            tokenize_with_params("WHERE lang = $1 AND lang = $1").expect("tokenize should succeed");
        let substituted = substitute_values(&tokens, &["ja".to_string()]).unwrap();
        assert_eq!(
            substituted,
            vec![
                Token::Keyword(crate::sql::lexer::Keyword::Where),
                Token::Ident("lang".to_string()),
                Token::Punct('='),
                Token::StringLiteral("ja".to_string()),
                Token::Keyword(crate::sql::lexer::Keyword::And),
                Token::Ident("lang".to_string()),
                Token::Punct('='),
                Token::StringLiteral("ja".to_string()),
            ]
        );
    }

    #[test]
    fn decode_bind_values_public_wrapper_still_rejects_null() {
        let tokens = tokenize_with_params("WHERE lang = $1").expect("tokenize should succeed");
        let err = decode_bind_values(&tokens, &[None]).unwrap_err();
        assert_eq!(err.wire_code(), "22000");
    }

    #[test]
    fn decode_bind_values_nullable_keeps_null_and_substitutes_null_token() {
        // WIRE-24: NULL は `None` のまま保持され、置換後は裸の `NULL` 1 トークンになる。
        let tokens =
            tokenize_with_params("WHERE lang = $1 AND body = $2").expect("tokenize should succeed");
        let decoded = decode_bind_values_nullable(&tokens, &[None, Some(b"x".to_vec())]).unwrap();
        assert_eq!(decoded, vec![None, Some("x".to_string())]);
        let substituted = substitute_values_typed(&tokens, &decoded, &[]).unwrap();
        assert!(substituted.contains(&Token::Ident("NULL".to_string())));
        assert!(!substituted.contains(&Token::QuotedNull("NULL".to_string())));
    }

    #[test]
    fn decode_bind_values_nullable_accepts_repeated_null_reference() {
        // 参照される NULL は 4 バイト（`NULL` トークン）として計上されるが、
        // トークン数上限内の反復では総バイト数上限に達しない。
        let mut sql = "WHERE lang = $1".to_string();
        for _ in 0..4_000 {
            sql.push_str(" AND lang = $1");
        }
        let tokens = tokenize_with_params(&sql).expect("tokenize should succeed");
        let decoded = decode_bind_values_nullable(&tokens, &[None]).unwrap();
        assert_eq!(decoded, vec![None]);
    }

    #[test]
    fn decode_bind_values_rejects_non_utf8() {
        let tokens = tokenize_with_params("WHERE lang = $1").expect("tokenize should succeed");
        let err = decode_bind_values(&tokens, &[Some(vec![0xff, 0xfe])]).unwrap_err();
        assert_eq!(err.wire_code(), "22P02");
    }

    #[test]
    fn decode_bind_values_rejects_embedded_nul() {
        let tokens = tokenize_with_params("WHERE lang = $1").expect("tokenize should succeed");
        let err = decode_bind_values(&tokens, &[Some(b"a\0b".to_vec())]).unwrap_err();
        assert_eq!(err.wire_code(), "22P02");
    }

    #[test]
    fn decode_bind_values_accepts_valid_utf8() {
        let tokens = tokenize_with_params("WHERE lang = $1").expect("tokenize should succeed");
        let decoded = decode_bind_values(&tokens, &[Some("日本語".as_bytes().to_vec())]).unwrap();
        assert_eq!(decoded, vec!["日本語".to_string()]);
    }

    #[test]
    fn decode_bind_values_rejects_amplified_total_payload_before_cloning_values() {
        // 同一 `$1` を大量に参照させて、1 回の値から巨大な置換結果を作らせる
        // メモリ増幅を、値の複製より前に検出する。`tokenize_with_params` の
        // `MAX_TOKEN_COUNT`（20,000）に収まる範囲（1 参照 = 4 トークン）で、
        // 出現回数 × 値の長さが `lexer::MAX_INPUT_LEN` を超えるようにする。
        let mut sql = "WHERE lang = $1".to_string();
        for _ in 0..4_999 {
            sql.push_str(" AND lang = $1");
        }
        let tokens = tokenize_with_params(&sql).expect("tokenize should succeed");
        let big_value = "x".repeat(300);
        let err = decode_bind_values(&tokens, &[Some(big_value.into_bytes())]).unwrap_err();
        assert_eq!(err.wire_code(), "54000");
    }

    #[test]
    fn decode_bind_values_ignores_unreferenced_values_in_size_and_content() {
        // P0: 文が `$2` しか参照しない場合、`$1` に渡された巨大な値はサイズ集計にも複製にも
        // 一切影響しない（複製前の借用スライスの長さだけで検証するため。
        // 未参照値を複製するとメモリ増幅攻撃の入力になり得る）。
        let tokens = tokenize_with_params("WHERE lang = $2").expect("tokenize should succeed");
        let huge_unreferenced = "x".repeat(lexer::MAX_INPUT_LEN * 4);
        let decoded = decode_bind_values(
            &tokens,
            &[Some(huge_unreferenced.into_bytes()), Some(b"ja".to_vec())],
        )
        .expect("unreferenced oversized value must not affect size validation");

        // 参照されている `$2` の値は正しく複製される。
        assert_eq!(decoded[1], "ja");
        // 参照されていない `$1` の値は複製されない（プレースホルダのまま）。
        assert_eq!(decoded[0], "");
    }

    #[test]
    fn decode_bind_values_still_rejects_null_at_unreferenced_position() {
        // 未参照の位置であっても NULL・非 UTF-8・NUL 混入の検証は全値に対して
        // 行う（fail-closed。参照有無で入力検証の強度を変えない）。
        let tokens = tokenize_with_params("WHERE lang = $2").expect("tokenize should succeed");
        let err = decode_bind_values(&tokens, &[None, Some(b"ja".to_vec())]).unwrap_err();
        assert_eq!(err.wire_code(), "22000");
    }

    #[test]
    fn decode_bind_values_counts_non_param_token_bytes_toward_the_limit() {
        // codex-review P2（Issue #935 PR #1012 指摘）の回帰: 置換後総バイト長の
        // 判定が束縛値（`$n`）の長さのみを合計し、元トークン列に残る非
        // `Param` 部分（ここでは巨大な既存文字列リテラル）を含めないままだと、
        // この文字列リテラルだけで `lexer::MAX_INPUT_LEN` 近くまで達していても
        // 小さな束縛値を足すだけの拒否漏れが起きる（`total` が値の長さのみを
        // 数えていた旧実装ではこのテストは失敗していた）。
        let big_literal_len = lexer::MAX_INPUT_LEN - 64;
        let sql = format!("'{}' AND lang = $1", "x".repeat(big_literal_len));
        assert!(
            sql.len() <= lexer::MAX_INPUT_LEN,
            "test setup must keep the original SQL text within tokenize_with_params's own limit"
        );
        let tokens = tokenize_with_params(&sql).expect("tokenize should succeed");
        // 束縛値自体は小さいが、既存の巨大な文字列リテラルと合算すると
        // `MAX_INPUT_LEN` を超える。
        let small_value = "y".repeat(128);
        let err = decode_bind_values(&tokens, &[Some(small_value.into_bytes())]).unwrap_err();
        assert_eq!(err.wire_code(), "54000");
    }
}
/// 型付き置換（Issue #1342）の単体テスト。
#[cfg(test)]
mod typed_tests {
    use super::*;
    use crate::sql::lexer::tokenize_with_params;

    #[test]
    fn integer_literal_follows_lexer_token_shape() {
        assert_eq!(
            integer_literal_tokens(1, "5").unwrap(),
            vec![Token::Number("5".into())]
        );
        assert_eq!(
            integer_literal_tokens(1, "007").unwrap(),
            vec![Token::Number("007".into())]
        );
        assert_eq!(
            integer_literal_tokens(1, "-5").unwrap(),
            vec![Token::Punct('-'), Token::Number("5".into())]
        );
        for bad in ["", "-", "+5", " 5", "5.0", "1e3", "abc", "1 OR 1=1", "--5"] {
            let err = integer_literal_tokens(2, bad).unwrap_err();
            assert_eq!(err.wire_code(), "22P02", "{bad:?}");
            if !bad.is_empty() {
                assert!(!err.to_string().contains(bad), "must not echo {bad:?}");
            }
        }
    }

    #[test]
    fn float_literal_follows_lexer_token_shape() {
        assert_eq!(
            float_literal_tokens(1, "1.5").unwrap(),
            vec![Token::Number("1.5".into())]
        );
        assert_eq!(
            float_literal_tokens(1, "-1.5e3").unwrap(),
            vec![Token::Punct('-'), Token::Number("1.5e3".into())]
        );
        for bad in [
            "",
            "-",
            "+1.5",
            " 1.5",
            "1.5 ",
            "NaN",
            "Infinity",
            "abc",
            "1e",
            "1.5.3",
            "--1",
            "1.5 OR 1=1",
        ] {
            let err = float_literal_tokens(2, bad).unwrap_err();
            assert_eq!(err.wire_code(), "22P02", "{bad:?}");
            if bad.chars().any(|c| c.is_ascii_alphanumeric()) {
                assert!(!err.to_string().contains(bad), "must not echo {bad:?}");
            }
        }
    }

    #[test]
    fn boolean_literal_accepts_pg_spellings_only() {
        for t in ["t", "TRUE", " yes ", "on", "1", "tr", "Y"] {
            assert_eq!(
                boolean_literal_tokens(1, t).unwrap(),
                vec![Token::Ident("true".into())],
                "{t:?}"
            );
        }
        for f in ["f", "False", "no", "OFF", "of", "0", "n"] {
            assert_eq!(
                boolean_literal_tokens(1, f).unwrap(),
                vec![Token::Ident("false".into())],
                "{f:?}"
            );
        }
        for bad in ["o", "maybe", "true OR", "", "2", "tru e"] {
            assert_eq!(
                boolean_literal_tokens(1, bad).unwrap_err().wire_code(),
                "22P02",
                "{bad:?}"
            );
        }
    }

    #[test]
    fn typed_substitution_and_dummy_flags() {
        let tokens = tokenize_with_params(
            "SELECT id FROM t WHERE lang = $1 AND n = $2 AND flag = $3 AND body = $4",
        )
        .unwrap();
        let kinds = [
            ParamLiteralKind::String,
            ParamLiteralKind::Integer,
            ParamLiteralKind::Boolean,
            ParamLiteralKind::String,
        ];
        assert_eq!(
            where_equality_literal_is_param_typed(&tokens, &kinds),
            vec![true, true]
        );
        assert_eq!(where_equality_literal_is_param(&tokens), vec![true; 4]);
        let dummy = substitute_dummy_typed(&tokens, &kinds);
        assert!(dummy.contains(&Token::Number("0".into())));
        assert!(dummy.contains(&Token::Ident("false".into())));
        let values: Vec<String> = ["ja", "-3", "t", "x"].map(String::from).to_vec();
        let values: Vec<Option<String>> = values.into_iter().map(Some).collect();
        let bound = substitute_values_typed(&tokens, &values, &kinds).unwrap();
        assert!(bound.contains(&Token::Punct('-')));
        assert!(bound.contains(&Token::Ident("true".into())));
        assert!(!bound.iter().any(|t| matches!(t, Token::Param(_))));
    }
}
/// `INSERT ... VALUES` の式内 `$n` の型付き置換（Issue #2797・WIRE-12・SQL-24 のポインタ）の
/// 単体テスト。
#[cfg(test)]
mod typed_value_tests {
    use super::*;
    use crate::sql::lexer::tokenize_with_params;

    const INSERT_EXPR: &str = "INSERT INTO t (id, n) VALUES (1, $1 + 1)";

    fn bind(sql: &str, ty: TypedNumeric, value: &str) -> Vec<Token> {
        let tokens = tokenize_with_params(sql).expect("tokenize");
        let typed = TypedPositions::build(&tokens, &[Some(ty)]);
        substitute_values_typed_with(&tokens, &[Some(value.to_string())], &[], &typed)
            .expect("substitute")
    }

    fn typed_ident(ty: &str) -> Token {
        Token::Ident(format!("$typed:{ty}"))
    }

    #[test]
    fn expression_param_is_replaced_with_typed_value() {
        let out = bind(INSERT_EXPR, TypedNumeric::Int8, "5");
        let at = out.iter().position(|t| *t == typed_ident("int8")).unwrap();
        assert_eq!(out.get(at + 1), Some(&Token::Number("5".into())));
    }

    #[test]
    fn lone_element_set_and_cast_params_stay_bare() {
        for sql in [
            "INSERT INTO t (id, n) VALUES (1, $1)",
            "UPDATE t SET n = n + $1 WHERE id = 1",
            "INSERT INTO t (id, n) VALUES (1, $1::bigint + 1)",
        ] {
            let tokens = tokenize_with_params(sql).expect("tokenize");
            let typed = TypedPositions::build(&tokens, &[Some(TypedNumeric::Int8)]);
            assert!(typed.is_empty(), "{sql}");
        }
    }

    #[test]
    fn effective_type_prefers_declared_over_inferred() {
        use crate::catalog::ColumnType;
        use crate::sql::exec::ColumnMeta;
        let inferred = PreparedParamType::Column(ColumnMeta::Scalar {
            ty: ColumnType::Integer,
            name: "n".to_string(),
        });
        assert_eq!(
            TypedNumeric::effective(Some(DeclaredParamType::Int8), Some(&inferred)),
            Some(TypedNumeric::Int8)
        );
        assert_eq!(
            TypedNumeric::effective(None, Some(&inferred)),
            Some(TypedNumeric::Int4)
        );
        assert_eq!(
            TypedNumeric::effective(Some(DeclaredParamType::Numeric), Some(&inferred)),
            None
        );
        assert_eq!(
            TypedNumeric::effective(None, Some(&PreparedParamType::Text)),
            None
        );
    }

    #[test]
    fn beyond_fold_range_stays_bare() {
        let out = bind(INSERT_EXPR, TypedNumeric::Int8, "9007199254740993");
        assert!(!out
            .iter()
            .any(|t| matches!(t, Token::Ident(w) if w.starts_with("$typed:"))));
    }

    #[test]
    fn beyond_fold_range_float_is_typed() {
        let out = bind(INSERT_EXPR, TypedNumeric::Float8, "1e300");
        assert!(out.contains(&typed_ident("float8")));
    }

    #[test]
    fn float_value_is_validated_as_float() {
        let out = bind(INSERT_EXPR, TypedNumeric::Float8, "1.5");
        assert!(out.contains(&typed_ident("float8")));
        let tokens = tokenize_with_params(INSERT_EXPR).unwrap();
        let typed = TypedPositions::build(&tokens, &[Some(TypedNumeric::Int8)]);
        let err =
            substitute_values_typed_with(&tokens, &[Some("1.5".into())], &[], &typed).unwrap_err();
        assert_eq!(err.wire_code(), "22P02");
    }

    #[test]
    fn negative_value_folds_unary_minus_and_parenthesizes_binary_minus() {
        let unary = bind(
            "INSERT INTO t (id, n) VALUES (1, -$1)",
            TypedNumeric::Int8,
            "-5",
        );
        assert!(!unary.contains(&Token::Punct('-')));
        let binary = bind(
            "INSERT INTO t (id, n) VALUES (1, 1 - $1)",
            TypedNumeric::Int8,
            "-5",
        );
        let at = binary
            .iter()
            .position(|t| *t == typed_ident("int8"))
            .unwrap();
        assert_eq!(binary.get(at - 2), Some(&Token::Punct('(')));
        assert_eq!(binary.get(at + 2), Some(&Token::Punct(')')));
    }

    #[test]
    fn typed_identifier_bytes_count_toward_size_limit() {
        let tokens = tokenize_with_params(INSERT_EXPR).unwrap();
        let typed = TypedPositions::build(&tokens, &[Some(TypedNumeric::Float4)]);
        let small = decode_bind_values_nullable_typed(&tokens, &[Some(b"1".to_vec())], &typed);
        assert!(small.is_ok());
        // 型付きでない場合に上限ちょうどで通る長さを探し、同じ長さが型付きでは `54000` になる
        // （合成識別子 13 バイトの上乗せ分が上限判定に入る）ことを確かめる。
        let max_plain = (0..=lexer::MAX_INPUT_LEN)
            .rev()
            .find(|len| decode_bind_values_nullable(&tokens, &[Some(vec![b'1'; *len])]).is_ok())
            .expect("some length fits");
        let big = vec![b'1'; max_plain];
        let err = decode_bind_values_nullable_typed(&tokens, &[Some(big)], &typed).unwrap_err();
        assert_eq!(err.wire_code(), "54000");
    }

    // --- パターン 12: WHERE の行値比較の成分の `$n`（Issue #3257） ---------------------------

    fn positions(sql: &str) -> Result<u16, SqlSurfaceError> {
        let tokens = lexer::tokenize_with_params(sql).expect("tokenize_with_params");
        validate_param_positions(&tokens)
    }

    fn positions_of(sql: &str) -> Vec<Vec<ParamPosition>> {
        let tokens = lexer::tokenize_with_params(sql).expect("tokenize");
        let n = validate_param_positions(&tokens).expect("positions should validate");
        infer_param_positions(&tokens, n)
    }

    fn flags(sql: &str) -> Vec<bool> {
        let tokens = lexer::tokenize_with_params(sql).expect("tokenize");
        where_equality_literal_is_param(&tokens)
    }

    #[test]
    fn accepts_row_compare_component_params_and_classifies_them() {
        for sql in [
            "SELECT id FROM t WHERE (a, b) < ($1, $2)",
            "SELECT id FROM t WHERE ($1, $2) >= (a, b)",
            "SELECT id FROM t WHERE (a, b) <> ($1, $2) LIMIT 5;",
            "SELECT id FROM t WHERE x = 1 AND ((a, b) = ($1, $2))",
            "UPDATE t SET s = 'z' WHERE (a, b) > ($1, $2) USING OPERATION_ID $3",
            "DELETE FROM t WHERE (a, b) <= ($1, $2) USING OPERATION_ID $3",
        ] {
            assert!(positions(sql).is_ok(), "{sql}");
        }
        let got = positions_of("SELECT id FROM t WHERE (a, b) < ($1, $2)");
        assert_eq!(got[0], vec![ParamPosition::WhereColumn("a".to_string())]);
        assert_eq!(got[1], vec![ParamPosition::WhereColumn("b".to_string())]);
        let got = positions_of("SELECT id FROM t WHERE ($1, $2) < (a, b)");
        assert_eq!(got[0], vec![ParamPosition::WhereColumn("a".to_string())]);
        // 片側が `$n`・片側がリテラルでも、`$n` の相手が列なら受理する。
        assert!(positions("SELECT id FROM t WHERE (a, b) < ($1, 5)").is_ok());
    }

    #[test]
    fn row_compare_pair_of_params_is_indeterminate() {
        let got = positions_of("SELECT id FROM t WHERE ($1, a) < ($2, b)");
        assert_eq!(got[0], vec![ParamPosition::WhereIndeterminate]);
        assert_eq!(got[1], vec![ParamPosition::WhereIndeterminate]);
    }

    #[test]
    fn rejects_row_compare_params_outside_pattern_12() {
        for sql in [
            // 相手がリテラル・式・修飾列
            "SELECT id FROM t WHERE (a, 7) < ($1, $2)",
            "SELECT id FROM t WHERE (a, a + 1) < ($1, $2)",
            "SELECT id FROM t WHERE (a, t.b) < ($1, $2)",
            "SELECT id FROM t WHERE (a, true) < ($1, $2)",
            // `$n` が式の内側・型キャスト付き
            "SELECT id FROM t WHERE (a, b) < ($1 + 1, $2)",
            "SELECT id FROM t WHERE (a, b) < ($1::int, $2)",
            "SELECT id FROM t WHERE (a, b) < (lower($1), $2)",
            // 成分数の不一致・成分 1 個
            "SELECT id FROM t WHERE (a, b) < ($1, $2, $3)",
            "SELECT id FROM t WHERE (a) < ($1)",
            // 先頭語・文種・領域の外
            "EXPLAIN SELECT id FROM t WHERE (a, b) < ($1, $2)",
            "WITH c AS (SELECT 1) SELECT id FROM t WHERE (a, b) < ($1, $2)",
            "INSERT INTO t (id, embedding) VALUES (1, '[0,0]') ON CONFLICT (id) DO UPDATE SET a = 1 WHERE (a, b) < ($1, $2)",
            "SELECT id FROM t WHERE (a, b) < ($1, $2) UNION SELECT id FROM t WHERE a = 1",
            "SELECT a FROM t GROUP BY a HAVING (a, b) < ($1, $2)",
        ] {
            let r = positions(sql);
            assert!(
                matches!(&r, Err(e) if e.wire_code() == "42601"),
                "{sql}: {r:?}"
            );
        }
    }

    #[test]
    fn row_compare_params_do_not_shift_dummy_flag_ordinals() {
        // 行値の `$n` は序数に数えない。兄弟の等価・範囲の葉の序数は従来どおり。
        assert_eq!(
            flags("SELECT id FROM t WHERE (a, b) = ($1, $2) AND lang = 'en'"),
            vec![false]
        );
        assert_eq!(
            flags("SELECT id FROM t WHERE ($1, x) < (a, b) AND lang = $3"),
            vec![true]
        );
        assert_eq!(
            flags("SELECT id FROM t WHERE s = 'p' OR (a, b) < ($1, $2)"),
            vec![false]
        );
        assert_eq!(
            flags("SELECT id FROM t WHERE (a, b) < ($1, $2) OR m = $3 AND lang = 'x'"),
            vec![true, false]
        );
        assert_eq!(
            flags("SELECT id FROM t WHERE NOT (a, b) < ($1, $2) AND m = $3"),
            vec![true]
        );
    }

    #[test]
    fn accepts_row_in_component_params_and_classifies_them() {
        for sql in [
            "SELECT id FROM t WHERE (a, b) IN (($1, $2))",
            "SELECT id FROM t WHERE (a, b) IN (($1, $2), ($3, $4))",
            "SELECT id FROM t WHERE (a, b) NOT IN (($1, $2)) LIMIT 5;",
            "SELECT id FROM t WHERE NOT (a, b) IN (($1, $2))",
            "SELECT id FROM t WHERE NOT ((a, b) IN (($1, $2)))",
            "SELECT id FROM t WHERE (a, b) IN (($1, 5), (3, $2))",
            "SELECT id FROM t WHERE x = 1 AND (a, b) IN (($1, $2))",
            "UPDATE t SET s = 'z' WHERE (a, b) IN (($1, $2)) USING OPERATION_ID $3",
            "DELETE FROM t WHERE (a, b) NOT IN (($1, $2)) USING OPERATION_ID $3",
        ] {
            assert!(positions(sql).is_ok(), "{sql}");
        }
        let got = positions_of("SELECT id FROM t WHERE (a, b) IN (($1, $2), ($3, $4))");
        assert_eq!(got[0], vec![ParamPosition::WhereColumn("a".to_string())]);
        assert_eq!(got[1], vec![ParamPosition::WhereColumn("b".to_string())]);
        assert_eq!(got[2], vec![ParamPosition::WhereColumn("a".to_string())]);
        assert_eq!(got[3], vec![ParamPosition::WhereColumn("b".to_string())]);
    }

    #[test]
    fn rejects_row_in_params_outside_pattern_13() {
        for sql in [
            // 左辺成分の `$n`
            "SELECT id FROM t WHERE ($1, $2) IN ((a, b))",
            "SELECT id FROM t WHERE ($1, b) IN (($2, $3))",
            // 相手がリテラル・式・修飾列
            "SELECT id FROM t WHERE (a, 7) IN (($1, $2))",
            "SELECT id FROM t WHERE (a, a + 1) IN (($1, $2))",
            "SELECT id FROM t WHERE (a, t.b) IN (($1, $2))",
            // `$n` が式の内側・型キャスト付き
            "SELECT id FROM t WHERE (a, b) IN (($1 + 1, $2))",
            "SELECT id FROM t WHERE (a, b) IN (($1::int, $2))",
            // 要素が行でない・成分数の不一致
            "SELECT id FROM t WHERE (a, b) IN ($1, $2)",
            "SELECT id FROM t WHERE (a, b) IN (($1, $2, $3))",
            "SELECT id FROM t WHERE (a, b) IN (($1, $2) $3)",
            // スカラー IN は従来どおり拒否
            "SELECT id FROM t WHERE n IN ($1)",
            "SELECT id FROM t WHERE n IN ($1, $2)",
            // 先頭語・文種・領域の外
            "EXPLAIN SELECT id FROM t WHERE (a, b) IN (($1, $2))",
            "WITH c AS (SELECT 1) SELECT id FROM t WHERE (a, b) IN (($1, $2))",
            "SELECT id FROM t WHERE (a, b) IN (($1, $2)) UNION SELECT id FROM t WHERE a = 1",
            "SELECT a FROM t GROUP BY a HAVING (a, b) IN (($1, $2))",
            "INSERT INTO t (id, embedding) VALUES (1, '[0,0]') ON CONFLICT (id) DO UPDATE SET a = 1 WHERE (a, b) IN (($1, $2))",
        ] {
            let r = positions(sql);
            assert!(
                matches!(&r, Err(e) if e.wire_code() == "42601"),
                "{sql}: {r:?}"
            );
        }
    }

    #[test]
    fn row_in_params_do_not_shift_dummy_flag_ordinals() {
        assert_eq!(
            flags("SELECT id FROM t WHERE (a, b) IN (($1, $2)) AND lang = $3"),
            vec![true]
        );
        assert_eq!(
            flags("SELECT id FROM t WHERE m = $1 AND (a, b) NOT IN (($2, $3), ($4, $5))"),
            vec![true]
        );
    }

    #[test]
    fn row_compare_slots_are_found_in_linear_time_for_nested_parens() {
        // 入れ子の括弧を大量に並べても、左境界ごとの再走査で二次時間にならない（有界時間で完了する）。
        let depth = 3000;
        let sql = format!(
            "SELECT id FROM t WHERE {}a{} < 1",
            "(".repeat(depth),
            ")".repeat(depth)
        );
        let tokens = lexer::tokenize_with_params(&sql).expect("tokenize");
        let started = std::time::Instant::now();
        let _ = where_noneq_param_slots(&tokens);
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
    }

    #[test]
    fn row_compare_dummy_tokens_match_column_types() {
        use crate::catalog::ColumnType;
        assert_eq!(row_compare_dummy_token(&ColumnType::Text).unwrap(), None);
        assert_eq!(row_compare_dummy_token(&ColumnType::Integer).unwrap(), None);
        assert!(matches!(
            row_compare_dummy_token(&ColumnType::Date).unwrap(),
            Some(Token::StringLiteral(s)) if s == "2000-01-01"
        ));
        assert!(matches!(
            row_compare_dummy_token(&ColumnType::TimestampTz).unwrap(),
            Some(Token::StringLiteral(s)) if s.ends_with("+00")
        ));
        for ty in [ColumnType::Json, ColumnType::Jsonb, ColumnType::Bit(3)] {
            let err = row_compare_dummy_token(&ty).unwrap_err();
            assert_eq!(err.wire_code(), "0A000");
        }
    }

    /// Issue #3297: `UPDATE ... FROM` の SET 節は深さ 0 の `FROM` で終わる。`IS DISTINCT FROM` と
    /// 単一表 UPDATE の領域は変わらず、別名形は結合 DML のときだけ受理する。
    #[test]
    fn set_region_ends_at_from_only_for_update_from() {
        let t = |sql: &str| tokenize_with_params(sql).expect("tokenize");
        let tk = t("UPDATE a SET x = $1 FROM b WHERE a.id = b.id");
        let (set, end) = set_region(&tk).expect("region");
        assert_eq!(
            (
                set,
                matches!(tk.get(end), Some(Token::Keyword(lexer::Keyword::From)))
            ),
            (2, true)
        );
        let tk =
            t("UPDATE a SET x = CASE WHEN y IS DISTINCT FROM $1 THEN 1 ELSE 2 END WHERE id = 1");
        let (_, end) = set_region(&tk).expect("region");
        assert!(matches!(
            tk.get(end),
            Some(Token::Keyword(lexer::Keyword::Where))
        ));
        // 別名形は結合 DML のときだけ。
        assert_eq!(
            set_region(&t("UPDATE a AS z SET x = $1 FROM b")).map(|r| r.0),
            Some(4)
        );
        assert_eq!(
            set_region(&t("UPDATE a z SET x = $1 FROM b")).map(|r| r.0),
            Some(3)
        );
        assert!(set_region(&t("UPDATE a z SET x = $1 WHERE id = 1")).is_none());
    }

    /// Issue #3297: 結合 DML の関係一覧（公開名, 表名）。`EXPLAIN` 前置を剥がし、別名を公開名にする。
    #[test]
    fn joined_dml_relations_resolve_exposed_names() {
        let t = |sql: &str| tokenize_with_params(sql).expect("tokenize");
        let rels = |sql: &str| joined_dml_relations(&t(sql));
        let pair = |a: &str, b: &str| (a.to_string(), b.to_string());
        assert_eq!(
            rels("UPDATE docs AS d SET x = 1 FROM langs l, other WHERE d.id = l.id"),
            Some(vec![
                pair("d", "docs"),
                pair("l", "langs"),
                pair("other", "other")
            ])
        );
        assert_eq!(
            rels("EXPLAIN DELETE FROM docs d USING langs WHERE d.id = langs.id"),
            Some(vec![pair("d", "docs"), pair("langs", "langs")])
        );
        assert_eq!(rels("UPDATE docs SET x = 1 WHERE id = 1"), None);
        // JOIN 連鎖の後続表も関係一覧に入る。
        assert_eq!(
            rels("DELETE FROM a USING b JOIN c ON b.k = c.k LEFT JOIN d x ON x.k = c.k WHERE a.k = b.k"),
            Some(vec![pair("a", "a"), pair("b", "b"), pair("c", "c"), pair("x", "d")])
        );
    }

    /// Issue #3297: 結合 DML の WHERE の `$n` は修飾列を受理し、`OR`・括弧内・非等価は拒否する。
    #[test]
    fn joined_dml_where_params_are_limited_to_conjunctive_equalities() {
        let ok =
            |sql: &str| validate_param_positions(&tokenize_with_params(sql).expect("tokenize"));
        assert!(ok("UPDATE a SET x = 'k' FROM b WHERE a.id = b.id AND b.w = $1").is_ok());
        assert!(ok("DELETE FROM a USING b WHERE a.id = b.id AND b.w = $1").is_ok());
        for sql in [
            "DELETE FROM a USING b WHERE a.id = b.id AND (b.w = $1 OR b.w = 'z')",
            "DELETE FROM a USING b WHERE a.id = b.id AND b.w = $1 OR b.w = 'z'",
            "DELETE FROM a USING b WHERE a.id = b.id AND b.w >= $1",
            "DELETE FROM a USING b WHERE a.id = b.id AND b.w BETWEEN $1 AND $2",
        ] {
            assert!(ok(sql).is_err(), "{sql}");
        }
        // 単一表の `SELECT` の修飾列は従来どおり受理しない。
        assert!(ok("SELECT id FROM a WHERE a.w = $1").is_err());
        let tk = tokenize_with_params(
            "DELETE FROM a USING b WHERE a.id = b.id AND b.w = $1 AND b.v = 'k'",
        )
        .expect("tokenize");
        assert_eq!(
            joined_where_conjunct_flags(&tk, &[]),
            vec![false, true, false]
        );
        // 括弧内の連言も AST と同じ単位（葉ごと）で数える。`OR` を含む括弧は 1 葉。
        let tk = tokenize_with_params(
            "DELETE FROM a USING b WHERE a.id = b.id AND (b.l = 'J' AND b.f = true) AND b.d = $1",
        )
        .expect("tokenize");
        assert_eq!(
            joined_where_conjunct_flags(&tk, &[ParamLiteralKind::String]),
            vec![false, false, false, true]
        );
        // 括弧を過剰に重ねた入力でも再帰が打ち切られる（構文解析前の経路でスタックを枯渇させない）。
        let depth = 5000;
        let sql = format!(
            "DELETE FROM a USING b WHERE {}a.k = b.k{}",
            "(".repeat(depth),
            ")".repeat(depth)
        );
        let tk = tokenize_with_params(&sql).expect("tokenize");
        let flags = joined_where_conjunct_flags(&tk, &[]);
        assert!(
            flags.len() <= MAX_PAREN_FLATTEN_DEPTH + 2,
            "{}",
            flags.len()
        );
        let tk = tokenize_with_params(
            "DELETE FROM a USING b WHERE (b.l = 'J' OR b.f = 'x') AND b.d = $1",
        )
        .expect("tokenize");
        assert_eq!(
            joined_where_conjunct_flags(&tk, &[ParamLiteralKind::String]),
            vec![false, true]
        );
    }
}

#[cfg(test)]
mod derived_join_layout_tests {
    use super::*;
    use crate::sql::lexer::tokenize_with_params;

    fn slots(sql: &str) -> Option<usize> {
        let tokens = tokenize_with_params(sql).expect("tokenize");
        derived_join_param_layout(&tokens).map(|l| l.slots.len())
    }

    /// `CASE` 式か `BETWEEN` を持つ WHERE は受理位置にしない。同じ綴りの列名は、受理位置を落とさない。
    #[test]
    fn where_with_case_or_between_has_no_parameter_positions() {
        let sql = |p: &str| {
            format!("SELECT d.id FROM (SELECT c.id AS id FROM ct AS c JOIN ns AS n ON c.id = n.id WHERE {p}) AS d")
        };
        for predicate in [
            "CASE WHEN true THEN true AND c.name LIKE $1 AND true END",
            "c.k = $1 AND CASE WHEN true THEN true AND c.name LIKE $2 AND true END IS NULL",
            "CASE WHEN true THEN CASE WHEN true THEN true END AND c.name = $1 AND true END",
            "CASE \"like\" WHEN 1 THEN true AND c.name LIKE $1 AND true END",
            "CASE \"then\" WHEN 1 THEN true AND c.name LIKE $1 AND true END",
            "CASE WHEN x LIKE \"end\" THEN true AND c.name LIKE $1 AND true END",
            "CASE WHEN \"end\" = 1 THEN true AND c.name LIKE $1 AND true END",
            "c.k BETWEEN 1 AND c.name LIKE $1",
            "c.k NOT BETWEEN 1 AND 2 AND c.name LIKE $1",
            "\"then\" BETWEEN 1 AND 5 AND c.name LIKE $1",
            "\"else\" BETWEEN 1 AND 5 AND c.name LIKE $1",
            "\"when\" BETWEEN 1 AND 5 AND c.name LIKE $1",
            "\"case\" BETWEEN 1 AND 5 AND c.name LIKE $1",
            "\"not\" BETWEEN 1 AND 5 AND c.name LIKE $1",
            "c.k + \"then\" BETWEEN 1 AND c.name LIKE $1",
            "CASE c.k + \"then\" WHEN 1 THEN true AND c.name LIKE $1 AND true END",
            "CASE c.k + \"else\" WHEN 1 THEN true AND c.name LIKE $1 AND true END",
            "CASE c.k + \"when\" WHEN 1 THEN true AND c.name LIKE $1 AND true END",
            "CASE c.k + \"not\" WHEN 1 THEN true AND c.name LIKE $1 AND true END",
        ] {
            assert_eq!(slots(&sql(predicate)), None, "{predicate}");
        }
        for (predicate, expected) in [
            ("\"case\" = $1 AND \"end\" = $2 AND \"between\" LIKE $3", 3),
            ("c.name LIKE $1 AND \"case\" = $2", 2),
            ("\"when\" = $1 AND c.name LIKE $2", 2),
            ("case - 1 = 2 AND c.name = $1", 1),
            ("case + 1 = 2 AND c.name = $1", 1),
            ("case similar to 'a' AND c.name = $1", 1),
            ("case collate \"C\" = 'a' AND c.name = $1", 1),
            ("case as x AND c.name = $1", 1),
            ("c.k = $1 AND (c.k BETWEEN 1 AND 5)", 1),
            ("c.k = $1 AND (CASE WHEN true THEN true END)", 1),
        ] {
            assert_eq!(slots(&sql(predicate)), Some(expected), "{predicate}");
        }
    }

    /// 本文の窓関数が順位付け以外を含むときは受理位置にしない。
    #[test]
    fn only_ranking_window_calls_make_parameter_positions() {
        let sql = |items: &str| {
            format!("SELECT d.m FROM (SELECT {items} FROM ct AS c JOIN ns AS n ON c.id = n.id WHERE c.name LIKE $1) AS d")
        };
        for items in [
            "row_number() OVER () AS m",
            "rank() OVER () AS m",
            "dense_rank() OVER () AS m",
        ] {
            assert_eq!(slots(&sql(items)), Some(1), "{items}");
        }
        for items in [
            "max(c.name) OVER () AS m",
            "c.name AS m, count(*) OVER () AS total",
            "row_number() OVER () AS m, count(*) OVER () AS total",
            "row_number() OVER () AS m, count(*) OVER w AS total",
        ] {
            assert_eq!(slots(&sql(items)), None, "{items}");
        }
    }
}
