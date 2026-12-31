//! JOIN の `WHERE` の定数の語（`true`・`<列> = null`）を読んでよいかの判定（SQL-67 ポインタ）。
//!
//! - 読むのは、クライアントが送った単一の `SELECT` の結果が 1 つの JOIN の計画になる文だけ。
//!   クライアントの文を受ける入口が解析の結果へ [`ClientStatement::allow`] を呼んで印を付ける。
//!   呼ばない経路（保存した本体・他の文の内側）は読まずに `42703` にする（fail-closed）。
//! - 字句の規則は「文のどこかに現れたら読まない」の形だけを持つ。`WITH` と集合演算の語もこの形で外す。
//! - 3 語の名前の列・別名の有無は、行を読むのと同じ源の定義で `sql::join::plan` が判定する。
//! - 規則: `docs/design/system-catalog-tenant-boundary.md`「P9 の実装（#4532）」。

use crate::core::ParsedSql;
use crate::sql::allowlist::Statement;
use crate::sql::lexer::{Keyword, Token};

/// 名前が `true`・`false`・`null` のいずれかか。
pub(crate) fn is_word(text: &str) -> bool {
    ["true", "false", "null"]
        .iter()
        .any(|w| text.eq_ignore_ascii_case(w))
}

/// クライアントが送った文の字句の判定。解析が字句を消費する前に作る。
#[derive(Debug, Clone, Copy)]
pub(crate) struct ClientStatement {
    lexical_ok: bool,
}

impl ClientStatement {
    /// `SELECT` の語がちょうど 1 つで、`WITH`・集合演算の語・引用付きの 3 語・`AS <3 語>` がどこにも無いか。
    pub(crate) fn of(tokens: &[Token]) -> Self {
        let selects = tokens
            .iter()
            .filter(|t| match t {
                Token::Keyword(Keyword::Select) => true,
                Token::Ident(w) => w.eq_ignore_ascii_case("SELECT"),
                _ => false,
            })
            .count();
        let other_query = tokens.iter().any(|t| {
            matches!(t, Token::Ident(w) if ["WITH", "UNION", "INTERSECT", "EXCEPT"]
                .iter()
                .any(|k| w.eq_ignore_ascii_case(k)))
        });
        let quoted = tokens
            .iter()
            .any(|t| matches!(t, Token::QuotedNull(w) | Token::QuotedBoolWord(w) if is_word(w)));
        let alias = tokens.windows(2).any(|w| {
            matches!(w, [Token::Ident(a), Token::Ident(b)] if a.eq_ignore_ascii_case("AS") && is_word(b))
        });
        Self {
            lexical_ok: selects == 1 && !other_query && !quoted && !alias,
        }
    }

    /// 結果が包みの無い単一の JOIN の文で、字句の規則も満たすときだけ定数の形を読めるようにする。
    pub(crate) fn allow(self, parsed: &mut ParsedSql) {
        if !self.lexical_ok {
            return;
        }
        if let ParsedSql::Statement(Statement::Join(join)) = parsed {
            if join.cte_inputs.is_none() && join.where_constants.is_some() {
                join.where_constants = Some(true);
            }
        }
    }
}
