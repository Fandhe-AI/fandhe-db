//! 別名の無い `CASE` の項目へ `AS <名前>` をトークン列上で書き込む（SQL-26。Issue #4608。
//! 設計記録: `docs/design/case-coalesce-nullif.md`）。
//!
//! 保存済みのビュー本文は名前を持たないため、作成の入口は現行の名前を本文へ固定し、読み取り
//! （`lexer::tokenize_stored_view_body`）は名前の無い本文へ以前の名前を補う。対象は最上位の
//! `SELECT` リストだけで、項目の解析は構文解析器（`allowlist`）に任せる。解析できない項目は変えない。

use super::lexer::{Keyword, Token};

/// 書き込む名前。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PinnedName {
    /// 以前の版の既定列名（保存済み本文の読み取り）。
    Legacy,
    /// 現行の既定列名（作成の入口）。
    Current,
}

/// `tokens` の対象項目の直後へ `AS <名前>` を挿入し、挿入したら `true` を返す。
pub(crate) fn pin_case_item_names(tokens: &mut Vec<Token>, which: PinnedName) -> bool {
    if !tokens.iter().any(|t| is_word(Some(t), "case")) {
        return false;
    }
    // 補助の再解析を、呼び出し元の列参照の記録へ混ぜない。
    let _suspended = super::colref_sink::suspend();
    let mut inserts: Vec<(usize, String)> = Vec::new();
    let mut depth = 0usize;
    for (at, token) in tokens.iter().enumerate() {
        match token {
            Token::Punct('(' | '[') => depth = depth.saturating_add(1),
            Token::Punct(')' | ']') => depth = depth.saturating_sub(1),
            Token::Keyword(Keyword::Select) if depth == 0 => {
                for (start, end) in select_items(tokens, at.saturating_add(1)) {
                    let Some(item) = tokens.get(start..end) else {
                        continue;
                    };
                    if let Some((legacy, current)) =
                        super::allowlist::unaliased_case_item_names(item)
                    {
                        let name = match which {
                            PinnedName::Legacy => legacy,
                            PinnedName::Current => current,
                        };
                        inserts.push((end, name));
                    }
                }
            }
            _ => {}
        }
    }
    let changed = !inserts.is_empty();
    // 後ろから挿入して、手前の位置をずらさない。
    for (at, name) in inserts.into_iter().rev() {
        let alias = [
            Token::Ident("AS".to_string()),
            super::lexer::alias_name_token(name),
        ];
        tokens.splice(at..at, alias);
    }
    changed
}

fn is_word(token: Option<&Token>, word: &str) -> bool {
    matches!(token, Some(Token::Ident(w)) if w.eq_ignore_ascii_case(word))
}

/// `from`（`SELECT` の直後）から始まる項目の範囲 `[開始, 終了)` を返す。
fn select_items(tokens: &[Token], from: usize) -> Vec<(usize, usize)> {
    let mut start = skip_quantifier(tokens, from);
    let mut at = start;
    let mut depth = 0usize;
    let mut items = Vec::new();
    while let Some(token) = tokens.get(at) {
        match token {
            Token::Punct('(' | '[') => depth = depth.saturating_add(1),
            Token::Punct(')' | ']') => {
                let Some(next) = depth.checked_sub(1) else {
                    break;
                };
                depth = next;
            }
            Token::Punct(',') if depth == 0 => {
                items.push((start, at));
                start = at.saturating_add(1);
            }
            Token::Punct(';') if depth == 0 => break,
            Token::Keyword(Keyword::Where | Keyword::Order | Keyword::Limit) if depth == 0 => break,
            Token::Keyword(Keyword::From) if depth == 0 && !is_distinct_from(tokens, at) => break,
            _ => {}
        }
        at = at.saturating_add(1);
    }
    items.push((start, at));
    items
}

/// `SELECT` の直後の `ALL`・`DISTINCT [ON (..)]` を飛ばした位置。
fn skip_quantifier(tokens: &[Token], from: usize) -> usize {
    let next = from.saturating_add(1);
    let is_column = matches!(
        tokens.get(next),
        None | Some(Token::Punct(',') | Token::Keyword(Keyword::From))
    );
    if is_column || !(is_word(tokens.get(from), "DISTINCT") || is_word(tokens.get(from), "ALL")) {
        return from;
    }
    if !(is_word(tokens.get(next), "ON") && matches!(tokens.get(next + 1), Some(Token::Punct('('))))
    {
        return next;
    }
    let mut depth = 0usize;
    for (at, token) in tokens.iter().enumerate().skip(next + 1) {
        match token {
            Token::Punct('(') => depth = depth.saturating_add(1),
            Token::Punct(')') => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return at.saturating_add(1);
                }
            }
            _ => {}
        }
    }
    tokens.len()
}

/// `IS [NOT] DISTINCT FROM` の `FROM` か。
fn is_distinct_from(tokens: &[Token], at: usize) -> bool {
    let back = |n: usize| at.checked_sub(n).and_then(|i| tokens.get(i));
    is_word(back(1), "DISTINCT") && (is_word(back(2), "IS") || is_word(back(2), "NOT"))
}
