//! `SELECT` リストの別名の無い `CASE` の項目をトークン列上で扱う（SQL-26。Issue #4608。
//! 設計記録: `docs/design/case-coalesce-nullif.md`）。
//!
//! 保存済みのビュー本文は名前を持たないため、現行の作成の入口は本文へ印を付け
//! （`lexer::STORED_BODY_CASE_NAME_MARKER`）、読み取りは印の無い本文にだけ以前の名前を補う。
//! 対象は最上位の `SELECT` リストだけで、項目の解析は構文解析器（`allowlist`）に任せる。
//! 解析できない項目は変えない。

use super::lexer::{Keyword, Token};

/// 名前が以前の版と変わった項目の直後へ `AS <以前の名前>` を挿入し、挿入したら `true` を返す。
pub(crate) fn pin_legacy_case_item_names(tokens: &mut Vec<Token>) -> bool {
    let inserts = renamed_case_items(tokens);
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

/// 名前が以前の版と変わる項目があるか（作成の入口が本文へ印を付けるかの判定）。
pub(crate) fn has_renamed_case_item(tokens: &[Token]) -> bool {
    !renamed_case_items(tokens).is_empty()
}

/// 最上位の `SELECT` リストのうち、`CASE` を含み `AS` の別名を書いていない項目の位置。
/// 暗黙の出力名を、利用者が同じ名前で書いた別名と区別するために使う。位置は `Projection::Items` の
/// 添字で、投影に含まれないウィンドウ項目とスカラーサブクエリ項目は数えない。
pub(crate) fn unaliased_case_item_positions(tokens: &[Token]) -> Vec<usize> {
    let mut depth = 0usize;
    for (at, token) in tokens.iter().enumerate() {
        match token {
            Token::Punct('(' | '[') => depth = depth.saturating_add(1),
            Token::Punct(')' | ']') => depth = depth.saturating_sub(1),
            Token::Keyword(Keyword::Select) if depth == 0 => {
                return select_items(tokens, at.saturating_add(1))
                    .into_iter()
                    .filter_map(|(start, end)| tokens.get(start..end))
                    .filter(|item| !super::allowlist::is_out_of_projection_item(item))
                    .enumerate()
                    .filter(|(_, item)| {
                        item.iter().any(|t| is_word(Some(t), "case")) && !has_alias(item)
                    })
                    .map(|(position, _)| position)
                    .collect();
            }
            _ => {}
        }
    }
    Vec::new()
}

/// 項目の末尾が `AS <名前>` か。
pub(crate) fn has_alias(item: &[Token]) -> bool {
    item.len()
        .checked_sub(2)
        .and_then(|i| item.get(i))
        .is_some_and(|t| is_word(Some(t), "AS"))
}

/// 名前が以前の版と変わる項目の終端位置と、以前の名前。
fn renamed_case_items(tokens: &[Token]) -> Vec<(usize, String)> {
    if !tokens.iter().any(|t| is_word(Some(t), "case")) {
        return Vec::new();
    }
    // 補助の再解析を、呼び出し元の列参照の記録へ混ぜない。
    let _suspended = super::colref_sink::suspend();
    let mut found = Vec::new();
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
                    if let Some(legacy) = super::allowlist::renamed_case_item_legacy_name(item) {
                        found.push((end, legacy));
                    }
                }
            }
            _ => {}
        }
    }
    found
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
