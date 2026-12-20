//! `DISCARD ALL` の構文検証（Issue #3545。設計記録: `docs/design/discard-all.md`）。
//!
//! 役割: 字句列の構造だけで受理・拒否を決める（カタログは照会しない）。受理するのは `DISCARD ALL`
//! （末尾の単一 `;` 可）だけで、個別形（`PLANS`・`SEQUENCES`・`TEMP`・`TEMPORARY`）は固定文言の `0A000`、
//! それ以外（`DISCARD` 単独・未知語・`ALL` の後の余分な字句）は `42601`。

use super::*;

fn ident_at(tokens: &[Token], i: usize, w: &str) -> bool {
    matches!(tokens.get(i), Some(Token::Ident(n)) if n.eq_ignore_ascii_case(w))
}

/// 先頭トークンが `DISCARD` か（`parse_tokens` の振り分け用）。
pub(crate) fn is_discard_statement(tokens: &[Token]) -> bool {
    ident_at(tokens, 0, "DISCARD")
}

/// `DISCARD ...` を検証する。成功は `DISCARD ALL` だけ。
pub(crate) fn validate_discard_tokens(tokens: &[Token]) -> Result<(), SqlSurfaceError> {
    let tokens = crate::sql::lexer::strip_one_trailing_semicolon(tokens);
    let rest = tokens.get(1..).unwrap_or(&[]);
    match rest {
        [Token::Ident(w)] if w.eq_ignore_ascii_case("ALL") => Ok(()),
        [Token::Ident(w)]
            if ["PLANS", "SEQUENCES", "TEMP", "TEMPORARY"]
                .iter()
                .any(|k| w.eq_ignore_ascii_case(k)) =>
        {
            Err(SqlSurfaceError::feature_not_supported(
                "only DISCARD ALL is supported",
            ))
        }
        _ => Err(SqlSurfaceError::unsupported("malformed DISCARD statement")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(sql: &str) -> Vec<Token> {
        crate::sql::lexer::tokenize(sql).expect("tokenize")
    }

    #[test]
    fn accepts_only_discard_all() {
        assert!(validate_discard_tokens(&t("DISCARD ALL")).is_ok());
        assert!(validate_discard_tokens(&t("discard all;")).is_ok());
    }

    // intentional: docs/design/discard-all.md
    #[test]
    fn individual_forms_are_unsupported() {
        for sql in [
            "DISCARD PLANS",
            "DISCARD SEQUENCES",
            "DISCARD TEMP",
            "DISCARD TEMPORARY;",
        ] {
            let e = validate_discard_tokens(&t(sql)).unwrap_err();
            assert!(
                matches!(e, SqlSurfaceError::FeatureNotSupported { .. }),
                "{sql}"
            );
        }
    }

    // intentional: docs/design/discard-all.md
    #[test]
    fn malformed_forms_are_syntax_errors() {
        for sql in ["DISCARD", "DISCARD FOO", "DISCARD ALL x", "DISCARD ALL ALL"] {
            let e = validate_discard_tokens(&t(sql)).unwrap_err();
            assert!(
                matches!(e, SqlSurfaceError::UnsupportedSyntax { .. }),
                "{sql}"
            );
        }
    }

    #[test]
    fn detects_discard_head() {
        assert!(is_discard_statement(&t("Discard all")));
        assert!(!is_discard_statement(&t("SELECT 1")));
    }
}
