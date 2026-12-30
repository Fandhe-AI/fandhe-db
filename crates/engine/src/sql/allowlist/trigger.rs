//! `CREATE [OR REPLACE] TRIGGER`／`DROP TRIGGER` の構文検証（TABLE-45、Issue #1722。設計記録:
//! `docs/design/trigger-catalog.md`、実行モデル: `docs/design/trigger-execution-model.md` の D8）。
//!
//! 役割: トークン列から定義の構造（名前・タイミング・イベント・対象表・粒度・実行する関数と引数）だけを
//! 取り出す。カタログは一切照会しない（`DROP TABLE` 等と同じ設計。存在・種別・列・関数の検査は
//! `sql::trigger_ddl` が権限ゲートの後で行う）。呼び出し元は `core.rs` の `parse_sql` 内の分岐だけ。
//!
//! `INSTEAD OF` は FOR EACH ROW の INSERT／UPDATE／DELETE だけ受理する（ビューへの定義。対象の種別は
//! `sql::trigger_ddl` 側で検査。Issue #3193）。受理しない形（`REFERENCING`・`CONSTRAINT TRIGGER`・
//! `DEFERRABLE`・`FROM <表>`・`TRUNCATE` の行トリガ）は黙って無視せず `0A000` で拒否する（fail-closed。D8）。
//!
//! 注記: `WHEN (<条件>)` は Issue #3190 で受理する。条件のトークン検査は [`validate_when_tokens`]。
//! `TG_ARGV` の引数は値として読み、SQL テキストへ連結しない。

use super::*;
use crate::catalog::trigger::{TriggerEvents, TriggerLevel, TriggerTiming, MAX_TRIGGER_ARGS};

/// 構造検証済みの `CREATE [OR REPLACE] TRIGGER`（TABLE-45、Issue #1722）。
///
/// 実行は `sql::trigger_ddl::execute_create_trigger`、呼び出し元は `core.rs` の
/// `ParsedSql::CreateTrigger` 腕。名前は解決済み（対象表・関数は裸の名前または SCHEMA 配下の内部キー）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedCreateTrigger {
    pub(crate) or_replace: bool,
    pub(crate) name: String,
    pub(crate) timing: TriggerTiming,
    /// [`TriggerEvents`] のビットマスク。
    pub(crate) events: u8,
    pub(crate) table: String,
    pub(crate) level: TriggerLevel,
    pub(crate) update_of: Vec<String>,
    pub(crate) function: String,
    pub(crate) tg_args: Vec<String>,
    /// `WHEN (<条件>)` の正規化テキスト（括弧の内側。Issue #3190）。`None` は WHEN なし。
    pub(crate) when_sql: Option<String>,
}

/// `WHEN` 条件の括弧の深さ上限（untrusted 入力の再帰・走査量を抑える。DoS 対策）。
const MAX_WHEN_PAREN_DEPTH: usize = 32;

/// `WHEN` 条件のトークン数上限（同上）。
const MAX_WHEN_TOKENS: usize = 2048;

/// 関数呼び出し形（直後が `(`）に見えるが構文語・演算子である語（大小無視）。これ以外の
/// 「識別子 + `(`」は関数呼び出しとして組み込み関数かを検査する。
const WHEN_SYNTAX_WORDS: &[&str] = &[
    "AND",
    "OR",
    "NOT",
    "IN",
    "ANY",
    "ALL",
    "SOME",
    "IS",
    "LIKE",
    "ILIKE",
    "BETWEEN",
    "DISTINCT",
    "CASE",
    "WHEN",
    "THEN",
    "ELSE",
    "END",
    "AS",
    "CAST",
    "COALESCE",
    "NULLIF",
    "EXTRACT",
    "SIMILAR",
    "TO",
    "ESCAPE",
    "SYMMETRIC",
    "ASYMMETRIC",
    "NULL",
    "TRUE",
    "FALSE",
    "UNKNOWN",
];

/// `DOUBLE`・`CHARACTER` のように、続き語（`PRECISION`・`VARYING`）を伴う型名の先頭語か。
fn is_type_head_word(tok: &Token) -> bool {
    matches!(tok, Token::Ident(w) if w.eq_ignore_ascii_case("DOUBLE") || w.eq_ignore_ascii_case("CHARACTER"))
}

/// `tokens[i]` が `DOUBLE PRECISION`・`CHARACTER VARYING` の続き語（直前が先頭語）か。
fn is_type_continuation(tokens: &[Token], i: usize) -> bool {
    let is_tail = matches!(tokens.get(i), Some(Token::Ident(w))
        if w.eq_ignore_ascii_case("PRECISION") || w.eq_ignore_ascii_case("VARYING"));
    is_tail
        && i.checked_sub(1)
            .and_then(|j| tokens.get(j))
            .is_some_and(is_type_head_word)
}

/// 型名追跡の状態遷移。`::`・`AS` の直後から型名で、型名は 1 語
/// （`DOUBLE`・`CHARACTER` の直後だけ続き語のため継続する）。
fn next_in_type(tok: &Token, in_type: bool) -> bool {
    match tok {
        Token::TypeCast | Token::Punct(':') => true,
        Token::Ident(w) if w.eq_ignore_ascii_case("AS") => true,
        Token::Ident(_) => in_type && is_type_head_word(tok),
        _ => false,
    }
}

/// `WHEN` 条件のトークン列（括弧の内側）を検査する純粋関数（TABLE-45・SQL-68、Issue #3190。
/// 実行モデルの D7）。カタログ・セッションには触れない。構文段（本ファイル）が定義時に、
/// 発火側（`core::plpgsql_trigger_host`）が保存値の再検査として呼ぶ。
///
/// 拒否: `;`・`$n`（`42601`）、サブクエリ（`SELECT`・`WITH`・`VALUES`・`TABLE`）、組み込み以外の
/// 関数・現在時刻関数（揮発性）・`NEW`/`OLD` 以外の修飾名（いずれも `0A000`）。値・列名は文言に含めない。
pub(crate) fn validate_when_tokens(tokens: &[Token]) -> Result<(), SqlSurfaceError> {
    if tokens.is_empty() {
        return Err(SqlSurfaceError::unsupported("empty trigger WHEN condition"));
    }
    if tokens.len() > MAX_WHEN_TOKENS {
        return Err(SqlSurfaceError::payload_too_large(
            "trigger WHEN condition is too long",
        ));
    }
    let mut depth: usize = 0;
    // `::` または `AS` の直後の識別子は型名（`::int`・`AS double precision`）。
    let mut in_type = false;
    for (i, tok) in tokens.iter().enumerate() {
        // この語が型名の一部か（直前までの状態、または `DOUBLE PRECISION`・`CHARACTER VARYING` の続き語）。
        let is_type_word = in_type || is_type_continuation(tokens, i);
        in_type = next_in_type(tok, in_type);
        match tok {
            Token::Punct('(') => {
                depth += 1;
                if depth > MAX_WHEN_PAREN_DEPTH {
                    return Err(SqlSurfaceError::payload_too_large(
                        "trigger WHEN condition is nested too deeply",
                    ));
                }
            }
            Token::Punct(')') => {
                depth = depth.checked_sub(1).ok_or_else(|| {
                    SqlSurfaceError::unsupported("unbalanced parentheses in trigger WHEN")
                })?;
            }
            Token::Punct(';') | Token::Param(_) => {
                return Err(SqlSurfaceError::unsupported(
                    "invalid token in trigger WHEN condition",
                ));
            }
            Token::Keyword(Keyword::Select) => {
                return Err(SqlSurfaceError::feature_not_supported(
                    "subqueries in trigger WHEN conditions are not supported",
                ));
            }
            Token::QualifiedIdent { qualifier, .. } => {
                if !(qualifier.eq_ignore_ascii_case("NEW") || qualifier.eq_ignore_ascii_case("OLD"))
                {
                    return Err(SqlSurfaceError::feature_not_supported(
                        "trigger WHEN conditions may only reference NEW and OLD",
                    ));
                }
            }
            // 引用付きの `"null"`・`"true"`・`"case"` などは名前で、予約語としては読まない。
            Token::QuotedNull(_) | Token::QuotedBoolWord(_) => {
                return Err(SqlSurfaceError::feature_not_supported(
                    "trigger WHEN conditions must reference columns as NEW.<column> or OLD.<column>",
                ));
            }
            // 値の位置の裸の語は、型名の位置の判定に関係なく拒否する。文言は裸の語・呼び出しの形で分ける。
            Token::TimeValue(_) => {
                let detail = if matches!(tokens.get(i + 1), Some(Token::Punct('('))) {
                    "trigger WHEN conditions may only call built-in functions"
                } else {
                    "trigger WHEN conditions must reference columns as NEW.<column> or OLD.<column>"
                };
                return Err(SqlSurfaceError::feature_not_supported(detail));
            }
            Token::SessionValue(_) => return Err(super::session_value_not_here()),
            Token::Ident(name) => {
                let is_call = matches!(tokens.get(i + 1), Some(Token::Punct('(')));
                if ["WITH", "VALUES", "TABLE"]
                    .iter()
                    .any(|w| name.eq_ignore_ascii_case(w))
                {
                    return Err(SqlSurfaceError::feature_not_supported(
                        "subqueries in trigger WHEN conditions are not supported",
                    ));
                }
                // 裸の列名は PostgreSQL と同じく拒否する（列は `NEW.<列>`／`OLD.<列>` で参照する）。
                if !is_call
                    && !is_type_word
                    && !WHEN_SYNTAX_WORDS
                        .iter()
                        .any(|w| name.eq_ignore_ascii_case(w))
                {
                    return Err(SqlSurfaceError::feature_not_supported(
                        "trigger WHEN conditions must reference columns as NEW.<column> or OLD.<column>",
                    ));
                }
                if is_call
                    && !WHEN_SYNTAX_WORDS
                        .iter()
                        .any(|w| name.eq_ignore_ascii_case(w))
                    && (!crate::sql::udf_call::is_builtin_function_name(name)
                        || crate::sql::udf_call::is_current_time_function_name(name))
                {
                    return Err(SqlSurfaceError::feature_not_supported(
                        "trigger WHEN conditions may only call built-in functions",
                    ));
                }
            }
            _ => {}
        }
    }
    if depth != 0 {
        return Err(SqlSurfaceError::unsupported(
            "unbalanced parentheses in trigger WHEN",
        ));
    }
    Ok(())
}

/// `WHEN` の `(` 直後から対応する `)` までを読み、検査済みの正規化テキストを返す。
fn parse_when_clause(p: &mut Parser<'_>) -> Result<String, SqlSurfaceError> {
    p.expect_punct('(')?;
    let mut inner: Vec<Token> = Vec::new();
    let mut depth: usize = 1;
    loop {
        // `Parser` は引用の印を位置の表へ移している。印を戻さないと `IS NOT "null"`・`("true")` が裸の語と同じになる。
        let tok = p
            .requoted_token_at(p.pos)
            .ok_or_else(|| SqlSurfaceError::unsupported("unterminated trigger WHEN condition"))?;
        p.advance();
        match tok {
            Token::Punct('(') => depth += 1,
            Token::Punct(')') => {
                depth -= 1;
                if depth == 0 {
                    break;
                }
            }
            _ => {}
        }
        if inner.len() >= MAX_WHEN_TOKENS {
            return Err(SqlSurfaceError::payload_too_large(
                "trigger WHEN condition is too long",
            ));
        }
        inner.push(tok);
    }
    validate_when_tokens(&inner)?;
    let text = crate::sql::lexer::render_tokens(&inner)
        .ok_or_else(|| SqlSurfaceError::unsupported("invalid token in trigger WHEN condition"))?;
    if text.len() > crate::catalog::trigger::MAX_TRIGGER_WHEN_BYTES {
        return Err(SqlSurfaceError::payload_too_large(
            "trigger WHEN condition is too long",
        ));
    }
    Ok(text)
}

/// 構造検証済みの `DROP TRIGGER [IF EXISTS] <名前> ON <表> [CASCADE|RESTRICT]`（TABLE-45、Issue #1722）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedDropTrigger {
    pub(crate) name: String,
    pub(crate) table: String,
    pub(crate) if_exists: bool,
}

/// 先頭が `CREATE [OR REPLACE] [CONSTRAINT] TRIGGER` か（`CREATE FUNCTION`／`CREATE TABLE` の分岐より前に
/// 振り分けるために使う。`CONSTRAINT TRIGGER` もここで捕まえ、検証本体で `0A000` にする）。
pub(crate) fn is_create_trigger_statement(tokens: &[Token]) -> bool {
    let ident_at = |i: usize, w: &str| matches!(tokens.get(i), Some(Token::Ident(n)) if n.eq_ignore_ascii_case(w));
    ident_at(0, "CREATE")
        && (ident_at(1, "TRIGGER")
            || (ident_at(1, "CONSTRAINT") && ident_at(2, "TRIGGER"))
            || (ident_at(1, "OR")
                && ident_at(2, "REPLACE")
                && (ident_at(3, "TRIGGER")
                    || (ident_at(3, "CONSTRAINT") && ident_at(4, "TRIGGER")))))
}

/// 先頭 2 トークンが `DROP TRIGGER` か（汎用 `DROP`〔`DROP TABLE` 扱い〕より前に分岐するために使う）。
pub(crate) fn is_drop_trigger_statement(tokens: &[Token]) -> bool {
    matches!(tokens.first(), Some(Token::Ident(name)) if name.eq_ignore_ascii_case("DROP"))
        && matches!(tokens.get(1), Some(Token::Ident(name)) if name.eq_ignore_ascii_case("TRIGGER"))
}

/// 関係名位置の識別子を 1 つ読む。解決されずに残った修飾名（`s.t`）は `0A000`（fail-closed）。
fn expect_relation_ident(p: &mut Parser<'_>, what: &str) -> Result<String, SqlSurfaceError> {
    if matches!(p.peek(), Some(Token::QualifiedIdent { .. })) {
        return Err(SqlSurfaceError::feature_not_supported(format!(
            "unresolved schema-qualified {what} names are not supported"
        )));
    }
    let name = p.expect_ident()?;
    crate::catalog::validate_relation_key(&name)
        .map_err(|_| SqlSurfaceError::unsupported(format!("invalid {what} name in trigger DDL")))?;
    Ok(name)
}

/// `EXECUTE FUNCTION f(<引数>, ...)` の括弧内を `TG_ARGV` の文字列として読む。文字列・数値リテラルと
/// 単純な識別子だけを受理し、それ以外（式・NULL・`$n` 等）は `42601`。個数は上限検証する。
fn parse_tg_args(p: &mut Parser<'_>) -> Result<Vec<String>, SqlSurfaceError> {
    p.expect_punct('(')?;
    let mut args: Vec<String> = Vec::new();
    if matches!(p.peek(), Some(Token::Punct(')'))) {
        p.advance();
        return Ok(args);
    }
    loop {
        if args.len() >= MAX_TRIGGER_ARGS {
            return Err(SqlSurfaceError::payload_too_large(
                "too many trigger arguments",
            ));
        }
        let mut negative = false;
        if matches!(p.peek(), Some(Token::Punct('-'))) {
            p.advance();
            negative = true;
        }
        let value = match p.advance() {
            Some(Token::StringLiteral(s)) if !negative => s.clone(),
            Some(Token::Number(n)) => {
                if negative {
                    format!("-{n}")
                } else {
                    n.clone()
                }
            }
            // 引用符なしの NULL は識別子ではなく NULL リテラル（`TG_ARGV` に載せられない）ため拒否する。
            // 引用符付き `"NULL"` は通常の識別子として許容する（トークナイザが引用符を外すので
            // ここでは区別できず、大文字小文字を問わず拒否する側に倒す）。
            Some(Token::Ident(w)) if !negative && !w.eq_ignore_ascii_case("NULL") => w.clone(),
            _ => {
                return Err(SqlSurfaceError::unsupported(
                    "trigger arguments must be literals or simple names",
                ))
            }
        };
        if value.len() > crate::catalog::trigger::MAX_TRIGGER_ARG_BYTES {
            return Err(SqlSurfaceError::payload_too_large(
                "trigger argument is too long",
            ));
        }
        args.push(value);
        if matches!(p.peek(), Some(Token::Punct(','))) {
            p.advance();
        } else {
            break;
        }
    }
    p.expect_punct(')')?;
    Ok(args)
}

/// [`ValidatedCreateTrigger`] の構造検証本体（TABLE-45、Issue #1722）。判定は決定的で、構文の誤りは `42601`、
/// 未対応の形は `0A000`、引数の個数・長さ超過は `54000`。
pub(crate) fn validate_create_trigger_tokens(
    tokens: &[Token],
) -> Result<ValidatedCreateTrigger, SqlSurfaceError> {
    let mut p = Parser::new(tokens);
    p.expect_ident_matching("CREATE")?;
    let or_replace = if p.peek_ident_matches("OR") {
        p.advance();
        p.expect_ident_matching("REPLACE")?;
        true
    } else {
        false
    };
    if p.peek_ident_matches("CONSTRAINT") {
        return Err(SqlSurfaceError::feature_not_supported(
            "CREATE CONSTRAINT TRIGGER is not supported",
        ));
    }
    p.expect_ident_matching("TRIGGER")?;
    if matches!(p.peek(), Some(Token::QualifiedIdent { .. })) {
        // トリガ名は SCHEMA 修飾できない（PostgreSQL と同じ構文エラー）。
        return Err(SqlSurfaceError::unsupported(
            "trigger names cannot be schema-qualified",
        ));
    }
    let name = p.expect_ident()?;
    crate::catalog::validate_identifier(&name)
        .map_err(|_| SqlSurfaceError::unsupported("invalid trigger name"))?;

    let timing = if p.eat_word("BEFORE") {
        TriggerTiming::Before
    } else if p.eat_word("AFTER") {
        TriggerTiming::After
    } else if p.peek_ident_matches("INSTEAD") {
        // `INSTEAD OF`（ビューへの行トリガ。Issue #3193）。形の制約（FOR EACH ROW 必須・TRUNCATE と
        // `UPDATE OF` は不可）は下の検査で固定文言の `0A000` にする。
        p.advance();
        p.expect_ident_matching("OF")?;
        TriggerTiming::InsteadOf
    } else {
        return Err(SqlSurfaceError::unsupported(
            "expected BEFORE or AFTER in CREATE TRIGGER",
        ));
    };

    let mut events: u8 = 0;
    let mut update_of: Vec<String> = Vec::new();
    loop {
        let bit = if p.eat_word("INSERT") {
            TriggerEvents::INSERT
        } else if p.eat_word("DELETE") {
            TriggerEvents::DELETE
        } else if p.eat_word("TRUNCATE") {
            TriggerEvents::TRUNCATE
        } else if p.eat_word("UPDATE") {
            if p.eat_word("OF") {
                loop {
                    let col = p.expect_ident()?;
                    crate::catalog::validate_identifier(&col)
                        .map_err(|_| SqlSurfaceError::unsupported("invalid column name"))?;
                    if update_of.contains(&col) {
                        return Err(SqlSurfaceError::unsupported(
                            "duplicate column in UPDATE OF",
                        ));
                    }
                    update_of.push(col);
                    if matches!(p.peek(), Some(Token::Punct(','))) {
                        p.advance();
                    } else {
                        break;
                    }
                }
            }
            TriggerEvents::UPDATE
        } else {
            return Err(SqlSurfaceError::unsupported(
                "expected INSERT, UPDATE, DELETE or TRUNCATE in CREATE TRIGGER",
            ));
        };
        if events & bit != 0 {
            return Err(SqlSurfaceError::unsupported(
                "duplicate trigger events specified",
            ));
        }
        events |= bit;
        if p.eat_word("OR") {
            continue;
        }
        break;
    }
    p.expect_ident_matching("ON")?;
    let table = expect_relation_ident(&mut p, "table")?;

    let mut level: Option<TriggerLevel> = None;
    let mut when_sql: Option<String> = None;
    loop {
        if p.peek_ident_matches("REFERENCING") {
            return Err(SqlSurfaceError::feature_not_supported(
                "trigger REFERENCING (transition tables) is not supported",
            ));
        }
        if matches!(p.peek(), Some(Token::Keyword(Keyword::From)))
            || p.peek_ident_matches("DEFERRABLE")
            || p.peek_ident_matches("INITIALLY")
            || (p.peek_ident_matches("NOT") && p.peek_ident_matches_at(1, "DEFERRABLE"))
        {
            return Err(SqlSurfaceError::feature_not_supported(
                "deferrable or FROM-referencing triggers are not supported",
            ));
        }
        if p.eat_word("FOR") {
            if level.is_some() {
                return Err(SqlSurfaceError::unsupported(
                    "FOR EACH clause specified more than once",
                ));
            }
            let _ = p.eat_word("EACH");
            level = Some(if p.eat_word("ROW") {
                TriggerLevel::Row
            } else if p.eat_word("STATEMENT") {
                TriggerLevel::Statement
            } else {
                return Err(SqlSurfaceError::unsupported(
                    "expected ROW or STATEMENT after FOR EACH",
                ));
            });
            continue;
        }
        if p.eat_word("WHEN") {
            if when_sql.is_some() {
                return Err(SqlSurfaceError::unsupported(
                    "WHEN clause specified more than once",
                ));
            }
            when_sql = Some(parse_when_clause(&mut p)?);
            continue;
        }
        break;
    }
    let level = level.unwrap_or(TriggerLevel::Statement);
    if timing == TriggerTiming::InsteadOf {
        // PostgreSQL と同じく INSTEAD OF は FOR EACH ROW 必須（省略は既定の STATEMENT になるため拒否）。
        if level != TriggerLevel::Row {
            return Err(SqlSurfaceError::feature_not_supported(
                "INSTEAD OF triggers must be FOR EACH ROW",
            ));
        }
        if events & TriggerEvents::TRUNCATE != 0 {
            return Err(SqlSurfaceError::feature_not_supported(
                "INSTEAD OF triggers do not support TRUNCATE",
            ));
        }
        if !update_of.is_empty() {
            return Err(SqlSurfaceError::feature_not_supported(
                "INSTEAD OF triggers do not support UPDATE OF",
            ));
        }
        // WHEN は BEFORE／AFTER の行・文トリガだけ（INSTEAD OF の発火経路には評価器を結線しない。fail-closed）。
        if when_sql.is_some() {
            return Err(SqlSurfaceError::feature_not_supported(
                "INSTEAD OF triggers do not support WHEN",
            ));
        }
    }
    if level == TriggerLevel::Row && events & TriggerEvents::TRUNCATE != 0 {
        return Err(SqlSurfaceError::feature_not_supported(
            "TRUNCATE FOR EACH ROW triggers are not supported",
        ));
    }
    if !update_of.is_empty() && events & TriggerEvents::UPDATE == 0 {
        return Err(SqlSurfaceError::unsupported("UPDATE OF requires UPDATE"));
    }

    p.expect_ident_matching("EXECUTE")?;
    if !(p.eat_word("FUNCTION") || p.eat_word("PROCEDURE")) {
        return Err(SqlSurfaceError::unsupported(
            "expected FUNCTION after EXECUTE",
        ));
    }
    let function = expect_relation_ident(&mut p, "function")?;
    let tg_args = parse_tg_args(&mut p)?;
    p.expect_end_of_statement()?;
    Ok(ValidatedCreateTrigger {
        or_replace,
        name,
        timing,
        events,
        table,
        level,
        update_of,
        function,
        tg_args,
        when_sql,
    })
}

/// [`ValidatedDropTrigger`] の構造検証本体（TABLE-45、Issue #1722）。`CASCADE`／`RESTRICT` は受理する
/// （トリガに依存するオブジェクトは無いため結果は同じ）。`ON <表>` の省略は `42601`。
pub(crate) fn validate_drop_trigger_tokens(
    tokens: &[Token],
) -> Result<ValidatedDropTrigger, SqlSurfaceError> {
    let mut p = Parser::new(tokens);
    p.expect_ident_matching("DROP")?;
    p.expect_ident_matching("TRIGGER")?;
    let if_exists = p.consume_if_exists();
    if matches!(p.peek(), Some(Token::QualifiedIdent { .. })) {
        return Err(SqlSurfaceError::unsupported(
            "trigger names cannot be schema-qualified",
        ));
    }
    let name = p.expect_ident()?;
    crate::catalog::validate_identifier(&name)
        .map_err(|_| SqlSurfaceError::unsupported("invalid trigger name"))?;
    p.expect_ident_matching("ON")?;
    let table = expect_relation_ident(&mut p, "table")?;
    let _ = p.parse_optional_drop_behavior();
    p.expect_end_of_statement()?;
    Ok(ValidatedDropTrigger {
        name,
        table,
        if_exists,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sql::lexer::tokenize;

    fn create(sql: &str) -> Result<ValidatedCreateTrigger, SqlSurfaceError> {
        validate_create_trigger_tokens(&tokenize(sql).expect("lex"))
    }

    fn code(sql: &str) -> &'static str {
        create(sql).expect_err("must be rejected").wire_code()
    }

    #[test]
    fn full_form_is_parsed() {
        let v = create(
            "CREATE OR REPLACE TRIGGER trg BEFORE INSERT OR UPDATE OF a, b OR DELETE ON t \
             FOR EACH ROW EXECUTE FUNCTION f('x', 1, -2, word)",
        )
        .expect("parse");
        assert!(v.or_replace);
        assert_eq!(v.name, "trg");
        assert_eq!(v.timing, TriggerTiming::Before);
        assert_eq!(
            v.events,
            TriggerEvents::INSERT | TriggerEvents::UPDATE | TriggerEvents::DELETE
        );
        assert_eq!(v.update_of, vec!["a", "b"]);
        assert_eq!(v.level, TriggerLevel::Row);
        assert_eq!(v.function, "f");
        assert_eq!(v.tg_args, vec!["x", "1", "-2", "word"]);
    }

    /// 引用符なしの NULL は `TG_ARGV` の値にできず `42601`（後段のカタログエラーへ流さない）。
    #[test]
    fn bare_null_argument_is_42601() {
        for sql in [
            "CREATE TRIGGER g AFTER INSERT ON t EXECUTE FUNCTION f(NULL)",
            "CREATE TRIGGER g AFTER INSERT ON t EXECUTE FUNCTION f('a', null)",
        ] {
            assert_eq!(code(sql), "42601", "{sql}");
        }
        // 文字列リテラルの 'NULL' は通常の値。
        let v =
            create("CREATE TRIGGER g AFTER INSERT ON t EXECUTE FUNCTION f('NULL')").expect("parse");
        assert_eq!(v.tg_args, vec!["NULL"]);
    }

    #[test]
    fn default_level_is_statement_and_procedure_is_accepted() {
        let v =
            create("CREATE TRIGGER trg AFTER TRUNCATE ON t EXECUTE PROCEDURE f()").expect("parse");
        assert_eq!(v.level, TriggerLevel::Statement);
        assert!(v.tg_args.is_empty());
        assert!(!v.or_replace);
    }

    #[test]
    fn instead_of_row_triggers_are_accepted() {
        let v = create(
            "CREATE TRIGGER g INSTEAD OF INSERT OR UPDATE OR DELETE ON v FOR EACH ROW EXECUTE FUNCTION f()",
        )
        .expect("parse");
        assert_eq!(v.timing, TriggerTiming::InsteadOf);
        assert_eq!(v.level, TriggerLevel::Row);
        assert_eq!(
            v.events,
            TriggerEvents::INSERT | TriggerEvents::UPDATE | TriggerEvents::DELETE
        );
        // `INSTEAD` の後に `OF` が無い形は構文エラー。
        assert_eq!(
            code("CREATE TRIGGER g INSTEAD INSERT ON v FOR EACH ROW EXECUTE FUNCTION f()"),
            "42601"
        );
    }

    #[test]
    fn unsupported_forms_are_0a000() {
        for sql in [
            // INSTEAD OF は FOR EACH ROW 必須・TRUNCATE と UPDATE OF は不可（Issue #3193）。
            "CREATE TRIGGER g INSTEAD OF INSERT ON t EXECUTE FUNCTION f()",
            "CREATE TRIGGER g INSTEAD OF INSERT ON t FOR EACH STATEMENT EXECUTE FUNCTION f()",
            "CREATE TRIGGER g INSTEAD OF TRUNCATE ON t FOR EACH STATEMENT EXECUTE FUNCTION f()",
            "CREATE TRIGGER g INSTEAD OF UPDATE OF a ON t FOR EACH ROW EXECUTE FUNCTION f()",
            "CREATE TRIGGER g INSTEAD OF INSERT ON t FOR EACH ROW WHEN (a > 1) EXECUTE FUNCTION f()",
            "CREATE CONSTRAINT TRIGGER g AFTER INSERT ON t EXECUTE FUNCTION f()",
            "CREATE TRIGGER g AFTER INSERT ON t REFERENCING NEW TABLE AS n EXECUTE FUNCTION f()",
            "CREATE TRIGGER g AFTER INSERT ON t DEFERRABLE EXECUTE FUNCTION f()",
            "CREATE TRIGGER g AFTER INSERT ON t FROM u EXECUTE FUNCTION f()",
            "CREATE TRIGGER g AFTER INSERT ON t FOR EACH ROW WHEN (a > 1) EXECUTE FUNCTION f()",
            "CREATE TRIGGER g AFTER INSERT ON t FOR EACH ROW WHEN (NEW.a > (SELECT 1)) EXECUTE FUNCTION f()",
            "CREATE TRIGGER g AFTER INSERT ON t FOR EACH ROW WHEN (myudf(NEW.a)) EXECUTE FUNCTION f()",
            "CREATE TRIGGER g AFTER INSERT ON t FOR EACH ROW WHEN (now() > NEW.a) EXECUTE FUNCTION f()",
            "CREATE TRIGGER g AFTER INSERT ON t FOR EACH ROW WHEN (x.a > 1) EXECUTE FUNCTION f()",
            "CREATE TRIGGER g AFTER TRUNCATE ON t FOR EACH ROW EXECUTE FUNCTION f()",
        ] {
            assert_eq!(code(sql), "0A000", "{sql}");
        }
    }

    #[test]
    fn when_condition_is_parsed_and_normalized() {
        let v = create(
            "CREATE TRIGGER g AFTER UPDATE ON t FOR EACH ROW \
             WHEN (NEW.a <> OLD.a AND (new.b IS NOT NULL OR NEW.c::int BETWEEN 1 AND 3)) \
             EXECUTE FUNCTION f()",
        )
        .expect("parse");
        let when = v.when_sql.expect("when");
        assert!(when.contains("NEW.a") && when.contains("OLD.a"), "{when}");
        assert!(!when.starts_with('('));
        assert!(
            create("CREATE TRIGGER g AFTER INSERT ON t EXECUTE FUNCTION f()")
                .expect("parse")
                .when_sql
                .is_none()
        );
        // 組み込み関数と CASE は構文段で受理する。
        create(
            "CREATE TRIGGER g AFTER INSERT ON t FOR EACH ROW \
             WHEN (length(NEW.a) > 1 AND CASE WHEN NEW.b > 1 THEN true ELSE false END) \
             EXECUTE FUNCTION f()",
        )
        .expect("parse");
    }

    #[test]
    fn when_malformed_forms_are_42601() {
        for sql in [
            "CREATE TRIGGER g AFTER INSERT ON t FOR EACH ROW WHEN () EXECUTE FUNCTION f()",
            "CREATE TRIGGER g AFTER INSERT ON t FOR EACH ROW WHEN (NEW.a > 1 EXECUTE FUNCTION f()",
            "CREATE TRIGGER g AFTER INSERT ON t FOR EACH ROW WHEN (NEW.a > 1; ) EXECUTE FUNCTION f()",
            "CREATE TRIGGER g AFTER INSERT ON t FOR EACH ROW WHEN NEW.a > 1 EXECUTE FUNCTION f()",
            "CREATE TRIGGER g AFTER INSERT ON t FOR EACH ROW WHEN (true) WHEN (true) EXECUTE FUNCTION f()",
        ] {
            assert_eq!(code(sql), "42601", "{sql}");
        }
    }

    #[test]
    fn when_depth_is_bounded() {
        let deep = format!("{}true{}", "(".repeat(40), ")".repeat(40));
        let sql = format!(
            "CREATE TRIGGER g AFTER INSERT ON t FOR EACH ROW WHEN ({deep}) EXECUTE FUNCTION f()"
        );
        assert_eq!(code(&sql), "54000");
    }

    #[test]
    fn malformed_forms_are_42601() {
        for sql in [
            "CREATE TRIGGER g INSERT ON t EXECUTE FUNCTION f()",
            "CREATE TRIGGER g AFTER INSERT OR INSERT ON t EXECUTE FUNCTION f()",
            "CREATE TRIGGER g AFTER INSERT ON t EXECUTE FUNCTION f(a + 1)",
            "CREATE TRIGGER g AFTER INSERT ON t EXECUTE FUNCTION f(NULL, (1))",
            "CREATE TRIGGER g AFTER INSERT ON t",
            "CREATE TRIGGER g AFTER INSERT ON t EXECUTE FUNCTION f() x",
            "CREATE TRIGGER g AFTER INSERT ON t FOR EACH ROW FOR EACH ROW EXECUTE FUNCTION f()",
            "CREATE TRIGGER g AFTER INSERT OF a ON t EXECUTE FUNCTION f()",
        ] {
            assert_eq!(code(sql), "42601", "{sql}");
        }
    }

    #[test]
    fn too_many_args_is_54000() {
        let args = vec!["1"; MAX_TRIGGER_ARGS + 1].join(", ");
        let sql = format!("CREATE TRIGGER g AFTER INSERT ON t EXECUTE FUNCTION f({args})");
        assert_eq!(code(&sql), "54000");
    }

    #[test]
    fn drop_trigger_forms() {
        let ok = |sql: &str| validate_drop_trigger_tokens(&tokenize(sql).expect("lex"));
        let v = ok("DROP TRIGGER IF EXISTS g ON t CASCADE").expect("parse");
        assert!(v.if_exists);
        assert_eq!((v.name.as_str(), v.table.as_str()), ("g", "t"));
        assert!(!ok("DROP TRIGGER g ON t RESTRICT").expect("parse").if_exists);
        assert_eq!(
            ok("DROP TRIGGER g").expect_err("no ON").wire_code(),
            "42601"
        );
        assert_eq!(
            ok("DROP TRIGGER g ON t x")
                .expect_err("trailing")
                .wire_code(),
            "42601"
        );
    }

    #[test]
    fn statement_classifiers() {
        let t = |s: &str| tokenize(s).expect("lex");
        assert!(is_create_trigger_statement(&t(
            "CREATE TRIGGER g AFTER INSERT ON t"
        )));
        assert!(is_create_trigger_statement(&t(
            "create or replace trigger g"
        )));
        assert!(is_create_trigger_statement(&t(
            "CREATE CONSTRAINT TRIGGER g"
        )));
        assert!(!is_create_trigger_statement(&t(
            "CREATE TABLE trigger (a int)"
        )));
        assert!(is_drop_trigger_statement(&t("DROP TRIGGER g ON t")));
        assert!(!is_drop_trigger_statement(&t("DROP TABLE trigger")));
    }
}
