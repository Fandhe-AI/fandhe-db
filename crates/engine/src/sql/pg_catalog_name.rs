//! `pg_catalog.` で修飾した組み込みの関数名・型名の正規化（Issue #4526。ポインタ: #3562 の P1）。
//!
//! 字句解析の出口で 1 トークンを 1 トークンへ置き換える（添字は変えない）。実装済みの組み込みは
//! 裸の名前にし、それ以外は `.` を含む印 `pg_catalog.<名前>` にする。`.` を含む `Ident` は利用者の
//! SQL から作れないため、印は UDF・ENUM・変数のどれにも一致しない。型は `42704`、関数は式の束縛器まで
//! 届く位置で `42883`（それより前に拒否する位置は、その位置の既存の拒否のまま）。写像は静的な表だけで決まり、カタログもテナントも読まない（fail-closed）。
//!
//! 対象外の位置（関係名・作成名・列型など）は `QualifiedIdent` のまま残し、後段が従来どおり拒否する。

use crate::builtin_catalog::builtin_type_by_typname;
use crate::sql::lexer::{Keyword, Token};

/// 印の接頭辞。
const MARKER_PREFIX: &str = "pg_catalog.";

/// 修飾して呼べる組み込み関数（小文字）。全名が `is_reserved_function_name` で真であること。
///
/// 裸にしても UDF へ化けない根拠は、裸の呼び出しが組み込みとして解決されること。予約名は未修飾では
/// 登録できない。SCHEMA 配下には同名の関数を登録できるが、内部キー（`#<id>.<name>`）で持つため
/// 修飾して呼んだときだけ当たり、`search_path` を設定しても裸の名前では選ばれない。
const FUNCTIONS: &[&str] = &[
    // 文字列・数値
    "lower",
    "upper",
    "md5",
    "length",
    "replace",
    "left",
    "right",
    "reverse",
    "initcap",
    "split_part",
    "substr",
    "substring",
    "concat",
    "lpad",
    "rpad",
    "abs",
    "floor",
    "ceil",
    "ceiling",
    "mod",
    "power",
    "sqrt",
    "ln",
    "exp",
    "sign",
    "round",
    "log",
    "trunc",
    // 日時
    "now",
    "transaction_timestamp",
    "statement_timestamp",
    "clock_timestamp",
    "date_part",
    "date_trunc",
    "timezone",
    "justify_hours",
    "justify_days",
    "justify_interval",
    // JSON
    "json_typeof",
    "json_array_length",
    "json_extract_path",
    "json_extract_path_text",
    "json_build_object",
    "json_build_array",
    "to_json",
    "json_object_keys",
    "json_each",
    "json_each_text",
    "json_array_elements",
    "json_array_elements_text",
    "jsonb_typeof",
    "jsonb_array_length",
    "jsonb_extract_path",
    "jsonb_extract_path_text",
    "jsonb_build_object",
    "jsonb_build_array",
    "to_jsonb",
    "jsonb_object_keys",
    "jsonb_path_query",
    "jsonb_array_elements",
    "jsonb_array_elements_text",
    "jsonb_each",
    "jsonb_each_text",
    "jsonb_path_query_array",
    "jsonb_path_query_first",
    "jsonb_path_exists",
    "jsonb_path_match",
    // 配列・全文
    "array_length",
    "array_upper",
    "cardinality",
    "array_append",
    "array_prepend",
    "array_cat",
    "array_position",
    "array_remove",
    "array_to_string",
    "ts_headline",
    // 集計
    "count",
    "sum",
    "avg",
    "min",
    "max",
    "string_agg",
    "array_agg",
    "json_agg",
    "jsonb_agg",
    "variance",
    "var_pop",
    "var_samp",
    "stddev",
    "stddev_pop",
    "stddev_samp",
    "bool_and",
    "bool_or",
    "every",
    // SCHEMA・SEQUENCE
    "current_schema",
    "current_schemas",
    "version",
    "current_database",
    "current_setting",
    "set_config",
    "pg_is_in_recovery",
    // アドバイザリロック
    "pg_advisory_lock",
    "pg_try_advisory_lock",
    "pg_advisory_unlock",
    "pg_advisory_unlock_all",
    "pg_advisory_lock_shared",
    "pg_try_advisory_lock_shared",
    "pg_advisory_unlock_shared",
    "pg_advisory_xact_lock",
    "pg_advisory_xact_lock_shared",
    "pg_try_advisory_xact_lock",
    "pg_try_advisory_xact_lock_shared",
    "nextval",
    "currval",
    "setval",
    "lastval",
];

/// ウィンドウ専用関数。予約名ではないので、直後に `OVER` が続く形だけを裸にする。
const WINDOW_FUNCTIONS: &[&str] = &[
    "row_number",
    "rank",
    "dense_rank",
    "percent_rank",
    "cume_dist",
    "ntile",
    "lag",
    "lead",
    "first_value",
    "last_value",
    "nth_value",
];

/// `name` がこのモジュールの作った「組み込みに無い名前」の印か。
pub(crate) fn is_unknown_builtin_marker(name: &str) -> bool {
    name.starts_with(MARKER_PREFIX)
}

/// 括弧 1 組分の走査結果。
#[derive(Clone, Copy, Default)]
struct Paren {
    /// `(` の添字側: 対応する `)` の添字。
    close: Option<usize>,
    /// `)` の添字側: 対応する `(` の添字。
    open: Option<usize>,
    /// 直下の段に `FROM` がある。
    has_from: bool,
    /// 直下の段の、式の直後に `FOR`・`SIMILAR` がある。
    has_for_or_similar: bool,
    /// 直下の段にカンマがある。
    has_comma: bool,
}

impl Paren {
    /// `substring` の専用構文か。カンマ形の `for`・`similar` は列名。
    fn substring_syntax(self) -> bool {
        self.has_from || (self.has_for_or_similar && !self.has_comma)
    }
}

/// 括弧の添字ごとの対応表を 1 回の走査で作る（名前ごとに探索し直さない）。
/// `[` も段に数え、配列のカンマを呼び出しの区切りと取り違えない。
fn scan_parens(tokens: &[Token]) -> Vec<Paren> {
    let mut out = vec![Paren::default(); tokens.len()];
    let mut stack: Vec<usize> = Vec::new();
    for (i, t) in tokens.iter().enumerate() {
        match t {
            Token::Punct('(' | '[') => stack.push(i),
            Token::Punct(')' | ']') => {
                if let Some(o) = stack.pop() {
                    if let Some(p) = out.get_mut(o) {
                        p.close = Some(i);
                    }
                    if let Some(p) = out.get_mut(i) {
                        p.open = Some(o);
                    }
                }
            }
            Token::Punct(',') => mark(&stack, &mut out, |p| p.has_comma = true),
            Token::Keyword(Keyword::From) => mark(&stack, &mut out, |p| p.has_from = true),
            Token::Ident(w)
                if (w.eq_ignore_ascii_case("FOR") || w.eq_ignore_ascii_case("SIMILAR"))
                    && ends_expression(i.checked_sub(1).and_then(|p| tokens.get(p))) =>
            {
                mark(&stack, &mut out, |p| p.has_for_or_similar = true)
            }
            _ => {}
        }
    }
    out
}

/// 式の末尾になり得るトークンか（演算子・`(`・`,` の直後の語は列名）。
fn ends_expression(tok: Option<&Token>) -> bool {
    matches!(
        tok,
        Some(
            Token::Ident(_)
                | Token::QualifiedIdent { .. }
                | Token::QuotedBoolWord(_)
                | Token::QuotedCollationName(_)
                | Token::QuotedNull(_)
                | Token::SessionValue(_)
                | Token::TimeValue(_)
                | Token::StringLiteral(_)
                | Token::Number(_)
                | Token::Param(_)
                | Token::Punct(')' | ']')
        )
    )
}

fn mark(stack: &[usize], out: &mut [Paren], set: impl FnOnce(&mut Paren)) {
    if let Some(p) = stack.last().and_then(|&o| out.get_mut(o)) {
        set(p);
    }
}

/// `i` が `AS` を省いた別名の位置（`)`・関係名・`WITH ORDINALITY` の直後）か。
/// `DISTINCT ON (..)` の直後は式。
fn follows_from_item(tokens: &[Token], i: usize, parens: &[Paren], relation: &[bool]) -> bool {
    let Some(p) = i.checked_sub(1) else {
        return false;
    };
    if matches!(tokens.get(p), Some(Token::Punct(')'))) {
        let open = parens.get(p).and_then(|x| x.open);
        let before = |n: usize| {
            open.and_then(|o| o.checked_sub(n))
                .and_then(|j| tokens.get(j))
        };
        return !(word_in(before(1), &["ON"]) && word_in(before(2), &["DISTINCT"]));
    }
    if word_in(tokens.get(p), &["ORDINALITY"])
        && word_in(p.checked_sub(1).and_then(|j| tokens.get(j)), &["WITH"])
    {
        return true;
    }
    // `LATERAL`・`ONLY` は関係名の位置に現れる構文語で、直後は関数・表の名前。
    relation.get(p).copied().unwrap_or(false) && !word_in(tokens.get(p), &["LATERAL", "ONLY"])
}

fn word_in(tok: Option<&Token>, words: &[&str]) -> bool {
    matches!(tok, Some(Token::Ident(w)) if words.iter().any(|k| w.eq_ignore_ascii_case(k)))
}

/// キャストの型名の置き換え先。`None` は触らない（`0A000` のまま）。
fn resolve_type(name: &str, next: Option<&Token>) -> Option<String> {
    let lower = name.to_ascii_lowercase();
    if builtin_type_by_typname(&lower).is_none() {
        return Some(format!("{MARKER_PREFIX}{name}"));
    }
    // 組み込みだが綴りを持たない型（`bpchar`・`_int4` など）。
    if !crate::sql::ddl_column_type::is_type_name_head(&lower) {
        return None;
    }
    let unsupported_tail = match lower.as_str() {
        "timestamp" | "time" => word_in(next, &["WITH", "WITHOUT"]),
        // 長さなしの `bit` は、キーワード形の `bit(1)` と違い長さを持たない。
        "bit" => !matches!(next, Some(Token::Punct('('))),
        "interval" => word_in(next, &["YEAR", "MONTH", "DAY", "HOUR", "MINUTE", "SECOND"]),
        _ => false,
    };
    (!unsupported_tail).then(|| name.to_string())
}

fn is_create_function(tokens: &[Token]) -> bool {
    word_in(tokens.first(), &["CREATE"])
        && (word_in(tokens.get(1), &["FUNCTION"])
            || (word_in(tokens.get(2), &["REPLACE"]) && word_in(tokens.get(3), &["FUNCTION"])))
}

/// 関数名の置き換え先（直後が `(` の位置）。`None` は触らない。
fn resolve_function(tokens: &[Token], i: usize, name: &str, parens: &[Paren]) -> Option<String> {
    let lower = name.to_ascii_lowercase();
    let paren = parens.get(i + 1).copied().unwrap_or_default();
    let after = |n: usize| paren.close.and_then(|c| tokens.get(c.saturating_add(n)));
    let prev = i.checked_sub(1).and_then(|p| tokens.get(p));
    // 定義・参照する関数の名前、戻り値の型名。
    if word_in(
        prev,
        &["FUNCTION", "PROCEDURE", "ROUTINE", "AGGREGATE", "RETURNS"],
    ) {
        return None;
    }
    // CTE 名・別名の列名リスト。`CREATE FUNCTION .. AS <式>` の本体は呼び出し。
    // CTE は `AS [[NOT] MATERIALIZED] (` まで見る（`materialized` という別名と区別する）。
    let opens = |n: usize| matches!(after(n), Some(Token::Punct('(')));
    let cte_head = word_in(after(1), &["AS"])
        && (opens(2)
            || (word_in(after(2), &["MATERIALIZED"]) && opens(3))
            || (word_in(after(2), &["NOT"]) && word_in(after(3), &["MATERIALIZED"]) && opens(4)));
    if cte_head || (word_in(prev, &["AS"]) && !is_create_function(tokens)) {
        return None;
    }
    if FUNCTIONS.contains(&lower.as_str()) {
        // 専用構文は PostgreSQL でも修飾形を受け付けない。
        if lower == "substring" && paren.substring_syntax() {
            return None;
        }
        return Some(name.to_string());
    }
    if WINDOW_FUNCTIONS.contains(&lower.as_str()) && word_in(after(1), &["OVER"]) {
        return Some(name.to_string());
    }
    // `pg_catalog.int4(x)` などの型名の関数形は PostgreSQL ではキャストなので、不在扱いにしない。
    if builtin_type_by_typname(&lower).is_some() {
        return None;
    }
    Some(format!("{MARKER_PREFIX}{name}"))
}

fn pg_catalog_name(tok: Option<&Token>) -> Option<&str> {
    match tok {
        Some(Token::QualifiedIdent { qualifier, name })
            if qualifier.eq_ignore_ascii_case("pg_catalog") =>
        {
            Some(name.as_str())
        }
        _ => None,
    }
}

/// `pg_catalog.` 修飾の関数名・キャストの型名を置き換える（エラーは返さない）。
pub(crate) fn resolve_builtin_names(tokens: &mut [Token]) {
    let mut replacements: Vec<(usize, String)> = Vec::new();
    let mut skip = vec![false; tokens.len()];
    // 型名の位置。列型は置き換えず、キャストの型だけを解決する。
    for p in crate::sql::type_name_position::type_name_positions(tokens) {
        if let Some(s) = skip.get_mut(p.index) {
            *s = true;
        }
        if p.column_type {
            continue;
        }
        if let Some(name) = pg_catalog_name(tokens.get(p.index)) {
            if let Some(new) = resolve_type(name, tokens.get(p.index + 1)) {
                replacements.push((p.index, new));
            }
        }
    }
    // 関係名の位置。
    let mut relation = vec![false; tokens.len()];
    for p in crate::sql::relation_name::relation_positions(tokens).positions {
        if let Some(r) = relation.get_mut(p.index) {
            *r = true;
        }
        if let Some(s) = skip.get_mut(p.index) {
            *s = true;
        }
    }
    let definition_statement = word_in(tokens.first(), &["DROP", "GRANT", "REVOKE", "COMMENT"])
        || (word_in(tokens.first(), &["ALTER"]) && word_in(tokens.get(1), &["FUNCTION"]));
    if !definition_statement {
        let parens = scan_parens(tokens);
        for i in 0..tokens.len() {
            if skip.get(i).copied().unwrap_or(true)
                || !matches!(tokens.get(i + 1), Some(Token::Punct('(')))
                || follows_from_item(tokens, i, &parens, &relation)
            {
                continue;
            }
            if let Some(name) = pg_catalog_name(tokens.get(i)) {
                if let Some(new) = resolve_function(tokens, i, name, &parens) {
                    replacements.push((i, new));
                }
            }
        }
    }
    for (i, new) in replacements {
        if let Some(t) = tokens.get_mut(i) {
            *t = Token::Ident(new);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sql::lexer::{render_tokens, tokenize};

    fn rendered(sql: &str) -> String {
        render_tokens(&tokenize(sql).expect("lex")).expect("render")
    }

    /// 置き換えの結果が、期待する SQL の字句解析と同じトークン列になる。
    fn same(sql: &str, expected: &str) {
        assert_eq!(rendered(sql), rendered(expected), "{sql}");
    }

    /// 修飾名が残る（後段が従来どおり拒否する）。
    fn untouched(sql: &str) {
        let tokens = tokenize(sql).expect("lex");
        assert!(
            tokens.iter().any(|t| pg_catalog_name(Some(t)).is_some()),
            "{sql}: {tokens:?}"
        );
    }

    #[test]
    fn builtin_functions_become_bare() {
        same("SELECT pg_catalog.lower('A')", "SELECT lower('A')");
        same("SELECT PG_CATALOG.Lower('A')", "SELECT Lower('A')");
        same(
            "SELECT pg_catalog.count(*) FROM t",
            "SELECT count(*) FROM t",
        );
        same(
            "SELECT pg_catalog.row_number() OVER (ORDER BY id) FROM t",
            "SELECT row_number() OVER (ORDER BY id) FROM t",
        );
        same(
            "SELECT pg_catalog.substring('abc', 2)",
            "SELECT substring('abc', 2)",
        );
        same(
            "CREATE FUNCTION f(x) AS pg_catalog.lower(x)",
            "CREATE FUNCTION f(x) AS lower(x)",
        );
        same(
            "CREATE OR REPLACE FUNCTION f(x) AS pg_catalog.lower(x)",
            "CREATE OR REPLACE FUNCTION f(x) AS lower(x)",
        );
        same(
            "SELECT DISTINCT ON (a) pg_catalog.lower(b) FROM t",
            "SELECT DISTINCT ON (a) lower(b) FROM t",
        );
        same(
            "SELECT EXTRACT(epoch FROM pg_catalog.now())",
            "SELECT EXTRACT(epoch FROM now())",
        );
    }

    #[test]
    fn calls_aliased_materialized_or_not_become_bare() {
        for tail in [
            "materialized FROM t",
            "not FROM t",
            "materialized, 1 FROM t",
        ] {
            same(
                &format!("SELECT pg_catalog.lower(a) AS {tail}"),
                &format!("SELECT lower(a) AS {tail}"),
            );
        }
        same(
            "SELECT id, pg_catalog.count(*) AS materialized FROM t",
            "SELECT id, count(*) AS materialized FROM t",
        );
    }

    #[test]
    fn substring_column_named_for_or_similar_is_not_special_syntax() {
        for args in [
            r#"name, "for""#,
            "name, similar",
            "name, n + for",
            "name, -similar",
            "-similar",
            "0 + for",
            "name || for",
            "name || for, 1",
            "for, 1",
            r#""for""#,
        ] {
            same(
                &format!("SELECT pg_catalog.substring({args}) FROM t"),
                &format!("SELECT substring({args}) FROM t"),
            );
        }
    }

    #[test]
    fn unknown_names_become_markers_that_round_trip() {
        for sql in [
            "SELECT pg_catalog.nosuch(1)",
            "SELECT pg_catalog.row_number()",
            "SELECT pg_catalog.generate_series(1, 2)",
            "SELECT pg_catalog.coalesce(1)",
            "SELECT 1::pg_catalog.integer",
            "SELECT CAST(1 AS pg_catalog.mood)",
        ] {
            let tokens = tokenize(sql).expect("lex");
            assert!(
                tokens
                    .iter()
                    .any(|t| matches!(t, Token::Ident(n) if is_unknown_builtin_marker(n))),
                "{sql}"
            );
            let again = tokenize(&render_tokens(&tokens).expect("render")).expect("lex");
            assert_eq!(again, tokens, "{sql}");
        }
    }

    #[test]
    fn cast_types_become_bare() {
        same("SELECT '1'::pg_catalog.int4", "SELECT '1'::int4");
        same(
            "SELECT CAST('1' AS pg_catalog.oid)",
            "SELECT CAST('1' AS oid)",
        );
        same(
            "SELECT '1.5'::pg_catalog.numeric(10, 1)",
            "SELECT '1.5'::numeric(10, 1)",
        );
        same("SELECT '{1}'::pg_catalog.int4[]", "SELECT '{1}'::int4[]");
        same("SELECT '1'::pg_catalog.bit(1)", "SELECT '1'::bit(1)");
    }

    #[test]
    fn excluded_positions_stay_qualified() {
        for sql in [
            "SELECT * FROM pg_catalog.pg_class",
            "SELECT * FROM pg_catalog.generate_series(1, 3)",
            "INSERT INTO pg_catalog.t (a) VALUES (1)",
            "CREATE TABLE pg_catalog.t (a INT)",
            "CREATE TABLE t (a pg_catalog.int4)",
            "CREATE TABLE t (a pg_catalog.varchar(2))",
            "CREATE FUNCTION pg_catalog.f(x) AS x",
            "DROP FUNCTION pg_catalog.lower(text)",
            "ALTER FUNCTION pg_catalog.lower(text) OWNER TO a",
            "GRANT EXECUTE ON FUNCTION pg_catalog.lower(text) TO a",
            "WITH pg_catalog.lower(a) AS (SELECT 1) SELECT 1",
            "WITH pg_catalog.lower(a) AS MATERIALIZED (SELECT 1) SELECT 1",
            "WITH pg_catalog.lower(a) AS NOT MATERIALIZED (SELECT 1) SELECT 1",
            "WITH c AS (SELECT 1), pg_catalog.lower(a) AS MATERIALIZED (SELECT 1) SELECT 1",
            "SELECT * FROM (SELECT 1) AS pg_catalog.lower(a)",
            "CREATE VIEW v AS SELECT * FROM (SELECT 1 AS a) AS pg_catalog.lower(a)",
            "SELECT pg_catalog.substring('abc' FROM 2)",
            "SELECT pg_catalog.substring('abc' FOR 2)",
            "SELECT pg_catalog.substring(for FOR 2)",
            "SELECT pg_catalog.substring(t.name FOR 2) FROM t",
            "SELECT * FROM generate_series(1, 2) WITH ORDINALITY pg_catalog.lower(a, n)",
            "SELECT pg_catalog.substring(ARRAY[1, 2] FOR 1)",
            "SELECT pg_catalog.substring(name SIMILAR 'a' ESCAPE '#') FROM t",
            "SELECT * FROM (SELECT 1) pg_catalog.lower(a)",
            "SELECT * FROM pg_catalog.generate_series(1, 2) pg_catalog.lower(a)",
            "SELECT * FROM t pg_catalog.lower(a)",
            "SELECT * FROM public.t pg_catalog.lower(a)",
            "SELECT * FROM t, u pg_catalog.lower(a)",
            "SELECT * FROM t JOIN u pg_catalog.lower(a) ON 1 = 1",
            "SELECT pg_catalog.int4(1.5)",
            "SELECT 'a'::pg_catalog.bpchar",
            "SELECT '1'::pg_catalog._int4",
            "SELECT '101'::pg_catalog.bit",
            "SELECT '1'::pg_catalog.timestamp with time zone",
            "SELECT '1'::pg_catalog.bit varying",
            "SELECT pg_catalog.current_schema",
            "SELECT public.lower('A')",
        ] {
            if sql.contains("public.") {
                assert!(tokenize(sql)
                    .expect("lex")
                    .iter()
                    .any(|t| matches!(t, Token::QualifiedIdent { .. })));
            } else {
                untouched(sql);
            }
        }
    }

    #[test]
    fn calls_after_distinct_on_or_lateral_become_bare() {
        same(
            "SELECT DISTINCT ON (lower(a)) pg_catalog.lower(b) FROM t",
            "SELECT DISTINCT ON (lower(a)) lower(b) FROM t",
        );
        same(
            "SELECT * FROM t, LATERAL pg_catalog.lower(a)",
            "SELECT * FROM t, LATERAL lower(a)",
        );
    }

    #[test]
    fn marker_cannot_be_written_by_users() {
        assert!(tokenize("SELECT \"pg_catalog.lower\"('A')").is_err());
    }

    #[test]
    fn every_listed_function_is_reserved() {
        for name in FUNCTIONS {
            assert!(
                crate::sql::udf_call::is_reserved_function_name(name),
                "{name}"
            );
        }
    }

    #[test]
    fn every_advisory_lock_function_is_listed() {
        for name in crate::sql::advisory_lock_fn::FUNCTION_NAMES {
            assert!(FUNCTIONS.contains(&name), "{name}");
        }
    }

    #[test]
    fn deeply_nested_qualified_calls_are_resolved() {
        let n = 1000;
        let sql = format!(
            "SELECT {}'a'{}",
            "pg_catalog.substring(".repeat(n),
            ", 1)".repeat(n)
        );
        let tokens = tokenize(&sql).expect("lex");
        assert!(tokens.iter().all(|t| pg_catalog_name(Some(t)).is_none()));
    }
}
