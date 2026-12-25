//! `RESET ALL` と `DEALLOCATE [PREPARE] ALL` の構文検証（Issue #4575。設計記録: `docs/design/discard-all.md`）。
//!
//! 役割: 字句列の構造だけで受理・拒否を決める（カタログは照会しない）。`DEALLOCATE <名前>` は固定文言の
//! `0A000`、`DEALLOCATE` 単独・余分な字句・文字列は `42601`。引用した `"all"` は字句解析で区別できず
//! `ALL` として扱う。

use super::*;

fn ident_at(tokens: &[Token], i: usize, w: &str) -> bool {
    matches!(tokens.get(i), Some(Token::Ident(n)) if n.eq_ignore_ascii_case(w))
}

/// 文が `RESET ALL`（末尾の単一 `;` 可）か。他の形は呼び出し元の許可リスト外（`42601`）へ落ちる。
pub(crate) fn is_reset_all_statement(tokens: &[Token]) -> bool {
    let tokens = crate::sql::lexer::strip_one_trailing_semicolon(tokens);
    tokens.len() == 2 && ident_at(tokens, 0, "RESET") && ident_at(tokens, 1, "ALL")
}

/// 先頭トークンが `DEALLOCATE` か。
pub(crate) fn is_deallocate_statement(tokens: &[Token]) -> bool {
    ident_at(tokens, 0, "DEALLOCATE")
}

/// `DEALLOCATE ...` を検証する。成功は `DEALLOCATE [PREPARE] ALL` だけ。名前は応答に含めない。
pub(crate) fn validate_deallocate_tokens(tokens: &[Token]) -> Result<(), SqlSurfaceError> {
    let tokens = crate::sql::lexer::strip_one_trailing_semicolon(tokens);
    let mut rest = tokens.get(1..).unwrap_or(&[]);
    // `PREPARE` は後ろに名前があるときだけ省略可能な語。単独なら名前として扱う（PG と同じ）。
    if rest.len() >= 2 && ident_at(rest, 0, "PREPARE") {
        rest = rest.get(1..).unwrap_or(&[]);
    }
    match rest {
        [Token::Ident(w)] if w.eq_ignore_ascii_case("ALL") => Ok(()),
        [Token::Ident(_)
        | Token::QuotedBoolWord(_)
        | Token::QuotedNull(_)
        | Token::QuotedDollarUser] => Err(SqlSurfaceError::feature_not_supported(
            "only DEALLOCATE ALL is supported",
        )),
        _ => Err(SqlSurfaceError::unsupported(
            "malformed DEALLOCATE statement",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(sql: &str) -> Vec<Token> {
        crate::sql::lexer::tokenize(sql).expect("tokenize")
    }

    #[test]
    fn accepts_reset_all_and_deallocate_all() {
        assert!(is_reset_all_statement(&t("RESET ALL")));
        assert!(is_reset_all_statement(&t("reset all;")));
        for sql in [
            "DEALLOCATE ALL",
            "deallocate all;",
            "DEALLOCATE PREPARE ALL",
        ] {
            assert!(validate_deallocate_tokens(&t(sql)).is_ok(), "{sql}");
        }
    }

    // intentional: docs/design/discard-all.md
    #[test]
    fn other_reset_forms_do_not_match() {
        for sql in [
            "RESET",
            "RESET ALL foo",
            "RESET ALL, x",
            "RESET search_path",
        ] {
            assert!(!is_reset_all_statement(&t(sql)), "{sql}");
        }
    }

    // intentional: docs/design/discard-all.md
    #[test]
    fn named_deallocate_is_unsupported() {
        for sql in [
            "DEALLOCATE nope",
            "DEALLOCATE PREPARE nope",
            "DEALLOCATE PREPARE",
        ] {
            let e = validate_deallocate_tokens(&t(sql)).unwrap_err();
            assert!(
                matches!(e, SqlSurfaceError::FeatureNotSupported { .. }),
                "{sql}"
            );
        }
    }

    // intentional: docs/design/discard-all.md
    #[test]
    fn malformed_deallocate_is_a_syntax_error() {
        for sql in [
            "DEALLOCATE",
            "DEALLOCATE ALL x",
            "DEALLOCATE 'x'",
            "DEALLOCATE ALL ALL",
        ] {
            let e = validate_deallocate_tokens(&t(sql)).unwrap_err();
            assert!(
                matches!(e, SqlSurfaceError::UnsupportedSyntax { .. }),
                "{sql}"
            );
        }
    }
}
