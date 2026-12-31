//! JOIN の `WHERE` の定数の語（`true`・`<列> = null`）を読んでよいかを、文ごとに 1 回だけ決める（SQL-67 ポインタ）。
//!
//! - 文が 3 語（`true`・`false`・`null`）の名前の列を 1 つでも持ちうるなら読まない（定数の形は `42703`）。
//!   語の位置は区別しない。列の情報が取れない場合も読まない。
//! - 文全体の字句を知る入口だけが [`enter`] で決める。入口の外（保存した本文の再検証など）は読まない。
//! - 規則: `docs/design/system-catalog-tenant-boundary.md`「P9 の実装（#4532）」。

use std::cell::Cell;
use std::collections::HashSet;

use crate::sql::allowlist::TableLookup;
use crate::sql::lexer::Token;
use crate::sql::relation_name::unqualified_ident_name;

thread_local! {
    static DECISION: Cell<Option<bool>> = const { Cell::new(None) };
}

/// [`enter`] の区間。最も外側の区間だけが片づける。
pub(crate) struct Scope {
    outermost: bool,
}

impl Drop for Scope {
    fn drop(&mut self) {
        if self.outermost {
            DECISION.with(|d| d.set(None));
        }
    }
}

fn is_word(text: &str) -> bool {
    ["true", "false", "null"]
        .iter()
        .any(|w| text.eq_ignore_ascii_case(w))
}

/// 名前が 3 語のいずれかの列を含むか。
pub(crate) fn any_word<'a>(mut names: impl Iterator<Item = &'a str>) -> bool {
    names.any(is_word)
}

/// 文の字句（名前解決後）から判定して区間の間だけ覚える。区間の入れ子では外側の文が優先する。
/// `relation_has_word` は名前の relation が 3 語の列を持つか（判定できなければ `true`）。
pub(crate) fn enter(tokens: &[Token], relation_has_word: impl Fn(&str) -> bool) -> Scope {
    // 定数の形は 3 語の字句を必ず含むので、無い文は判定しない。
    let has_word = tokens
        .iter()
        .any(|t| unqualified_ident_name(t).is_some_and(is_word));
    let outermost = has_word && DECISION.with(Cell::get).is_none();
    if outermost {
        let allowed = !names_word_column(tokens, &relation_has_word);
        DECISION.with(|d| d.set(Some(allowed)));
    }
    Scope { outermost }
}

/// 今の文が定数の語を読んでよいか。区間の外は `false`（fail-closed）。
pub(crate) fn allowed() -> bool {
    DECISION.with(Cell::get).unwrap_or(false)
}

/// relation `name` が 3 語の列を持つか。`lookup` は文の解析と同じ解決（一時表を含む）の源。
pub(crate) fn relation_has_word_column(name: &str, lookup: &impl TableLookup) -> bool {
    match lookup.table_columns(name) {
        Ok(Some(columns)) => return any_word(columns.iter().map(String::as_str)),
        Ok(None) => {}
        Err(_) => return true,
    }
    // 表でない名前は、ビューなら公開する列を見る。CTE の名前・構文語・存在しない名前は列を持たない。
    match lookup.view_definition(name) {
        Ok(Some(_)) => {}
        Ok(None) => return false,
        Err(_) => return true,
    }
    match crate::sql::view::resolve_from(lookup, name) {
        Ok(crate::sql::view::Resolved::Table) => false,
        Ok(crate::sql::view::Resolved::View {
            base_table,
            view_columns,
            ..
        }) => match view_columns {
            Some(columns) => any_word(columns.iter().map(String::as_str)),
            None => !matches!(
                lookup.table_columns(&base_table),
                Ok(Some(columns)) if !any_word(columns.iter().map(String::as_str))
            ),
        },
        Ok(crate::sql::view::Resolved::Buffered { .. }) | Err(_) => true,
    }
}

/// 字句が 3 語の名前の列を作りうるか、参照する relation がその列を持つか。
fn names_word_column(tokens: &[Token], relation_has_word: &impl Fn(&str) -> bool) -> bool {
    // 引用付きの語は、位置（列参照・別名）を区別しない。
    let quoted = tokens
        .iter()
        .any(|t| matches!(t, Token::QuotedNull(w) | Token::QuotedBoolWord(w) if is_word(w)));
    // `AS null` のような別名。
    let alias = tokens.windows(2).any(|w| {
        matches!(w, [Token::Ident(a), Token::Ident(b)] if a.eq_ignore_ascii_case("AS") && is_word(b))
    });
    if quoted || alias || names_word_in_column_list(tokens) {
        return true;
    }
    let mut seen: HashSet<&str> = HashSet::new();
    crate::sql::relation_name::relation_positions(tokens)
        .positions
        .iter()
        .filter_map(|p| tokens.get(p.index).and_then(unqualified_ident_name))
        .filter(|name| seen.insert(name))
        .any(relation_has_word)
}

/// 列の別名の並び（`AS q(..)`・`(..) q(..)`・`WITH c(..) AS (`）に 3 語があるか。字句段は名前の位置の
/// 引用の印を落とすため、引用の有無は区別しない。
fn names_word_in_column_list(tokens: &[Token]) -> bool {
    let keyword = |i: usize, w: &str| matches!(tokens.get(i), Some(Token::Ident(t)) if t.eq_ignore_ascii_case(w));
    let punct = |i: usize, c: char| matches!(tokens.get(i), Some(Token::Punct(p)) if *p == c);
    (2..tokens.len()).any(|open| {
        if !punct(open, '(') {
            return false;
        }
        let mut end = open.saturating_add(1);
        let mut has_word = false;
        while let Some(name) = tokens.get(end).and_then(unqualified_ident_name) {
            has_word |= is_word(name);
            end = end.saturating_add(1);
            if !punct(end, ',') {
                break;
            }
            end = end.saturating_add(1);
        }
        let name_before = open.saturating_sub(2);
        has_word
            && punct(end, ')')
            && (keyword(name_before, "AS")
                || punct(name_before, ')')
                || (keyword(end.saturating_add(1), "AS") && punct(end.saturating_add(2), '(')))
    })
}
