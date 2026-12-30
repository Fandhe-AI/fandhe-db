//! JOIN の選択リストの `current_schema()`・`current_schemas(<定数>)`・裸の `current_user` 等
//! （TABLE-27・SQL-39 のポインタ）。
//!
//! これらの項目は行に依存しないため、項目を抜いた JOIN を本文、元の位置へ戻す射影を外側にした
//! [`Statement::BufferedView`]（`origin = JoinWindow`）へ書き換える。`GROUP BY`・`ORDER BY`・`LIMIT`・
//! `OFFSET` は本文に残す。受理しない形は `Ok(None)` で、従来の応答を保つ。
//! テナント境界: 行は本文が参照者の `PolicyContext` で確定し、外側は定数を足すだけ。

use super::grouped_window::{find_top_level_from, split_items};
use super::join_window::project_one_column;
use super::select_srf::{alias_tail, COL_PREFIX};
use super::*;

/// 選択リストの 1 項目。
enum Item<'a> {
    /// 本文に残す列参照か集計呼び出し。
    Body(&'a [Token]),
    /// 外側へ移す 2 関数・裸の語の項目。`name` は別名か既定の列名で、`ORDER BY` がこれを指す文は受理しない。
    SchemaFn { tokens: &'a [Token], name: &'a str },
}

/// 2 関数の呼び出し・添字の形か裸の語 1 個なら、項目の末尾が `AS 別名` だけのときに公開名を返す。
fn schema_fn_name(item: &[Token]) -> Option<&str> {
    if let [Token::SessionValue(word), rest @ ..] = item {
        let default = crate::sql::udf_call::ValueFunctionKind::from(*word).as_sql();
        return Some(alias_tail(rest)?.unwrap_or(default));
    }
    let is_call = matches!(item.first(), Some(Token::Ident(n))
        if crate::sql::udf_call::is_schema_fn_name(&n.to_ascii_lowercase()))
        && matches!(item.get(1), Some(Token::Punct('(')));
    let mut p = Parser::new(item);
    if !is_call && !starts_schema_fn_subscript(&p, 0) {
        return None;
    }
    let expr = p.parse_value_expr(1).ok()?;
    let default = match &expr {
        Expr::Call { name, args } if name.eq_ignore_ascii_case("current_schema") => {
            if !args.is_empty() {
                return None;
            }
            "current_schema"
        }
        _ => "current_schemas",
    };
    check_join_schema_fn_shape(&expr, false)
        .or_else(|_| check_join_schema_fn_shape(&expr, true))
        .ok()?;
    Some(alias_tail(item.get(p.pos..)?)?.unwrap_or(default))
}

fn parse_item(item: &[Token]) -> Option<Item<'_>> {
    if let Some(name) = schema_fn_name(item) {
        return Some(Item::SchemaFn { tokens: item, name });
    }
    let (head, rest) = item.split_first()?;
    let aggregate = matches!(head, Token::Ident(n) if is_aggregate_function_name(n))
        && matches!(rest.first(), Some(Token::Punct('(')));
    let column = crate::sql::lateral_bind::is_column_ref(std::slice::from_ref(head))
        && alias_tail(rest).is_some();
    (aggregate || column).then_some(Item::Body(item))
}

/// キー先頭の数値の直後が、式を続けるトークン（語と区切り以外）か。
fn continues_as_expr(next: Option<&Token>) -> bool {
    !matches!(
        next,
        None | Some(Token::Keyword(_) | Token::Ident(_) | Token::Punct(',' | ';' | ')'))
    )
}

/// `tail`（`FROM` 以降）の `GROUP BY`・`ORDER BY` の序数を、項目を抜いた後の位置へ詰めて書き換える。
/// `moved` は選択リストの項目順で、外側へ移した項目が公開名、本文に残す項目が `None`。
/// 移した項目を指すキー（序数・出力名）や範囲外の序数があれば `None`。
pub(super) fn rewrite_keys(tail: &[Token], moved: &[Option<&str>]) -> Option<Vec<Token>> {
    let mut out = tail.to_vec();
    let mut depth = 0usize;
    let mut in_keys = false;
    let mut key_start = false;
    for (i, token) in tail.iter().enumerate() {
        let starts_key = std::mem::take(&mut key_start);
        match token {
            Token::Punct('(' | '[') => depth = depth.saturating_add(1),
            Token::Punct(')' | ']') => depth = depth.saturating_sub(1),
            _ if depth > 0 => {}
            Token::Keyword(Keyword::By) => {
                let head = i.checked_sub(1).and_then(|h| tail.get(h));
                in_keys = matches!(head, Some(Token::Keyword(Keyword::Order)))
                    || matches!(head, Some(Token::Ident(n)) if n.eq_ignore_ascii_case("GROUP"));
                key_start = in_keys;
            }
            Token::Punct(',') => key_start = in_keys,
            // `OFFSET`・`HAVING` は同名の列があるため区切りに使わない（両句の直下に `,` は現れない）。
            Token::Keyword(Keyword::Limit) => in_keys = false,
            // 後ろに演算子が続く数値は序数ではないため、書き換えずに本文の解析へ渡す。
            Token::Number(n) if starts_key && !continues_as_expr(tail.get(i.saturating_add(1))) => {
                let index = n.parse::<usize>().ok()?.checked_sub(1)?;
                if !matches!(moved.get(index), Some(None)) {
                    return None;
                }
                let kept = moved.get(..=index)?.iter().filter(|m| m.is_none()).count();
                *out.get_mut(i)? = Token::Number(kept.to_string());
            }
            Token::Ident(n)
                if starts_key && moved.iter().flatten().any(|m| m.eq_ignore_ascii_case(n)) =>
            {
                return None;
            }
            _ => {}
        }
    }
    Some(out)
}

/// `tail` の深さ 0 に句としての `GROUP BY`・`HAVING` があるか。`group`・`having` は列名にも使うため、
/// 後ろの並び（`BY`、JOIN の文法の `HAVING <項目名> <比較>`）で判定する。ここで拾わない形の `HAVING` は
/// 呼び出し元が組む本文に残り、本文は列参照か `*` だけで集計を持たないため、本文の解析が `42601` にする。
pub(super) fn has_grouping_clause(tail: &[Token]) -> bool {
    let mut depth = 0usize;
    for (i, token) in tail.iter().enumerate() {
        let next = tail.get(i.saturating_add(1));
        match token {
            Token::Punct('(' | '[') => depth = depth.saturating_add(1),
            Token::Punct(')' | ']') => depth = depth.saturating_sub(1),
            Token::Ident(n) if depth == 0 => {
                let group_by = n.eq_ignore_ascii_case("GROUP")
                    && matches!(next, Some(Token::Keyword(Keyword::By)));
                let having = n.eq_ignore_ascii_case("HAVING")
                    && matches!(next, Some(Token::Ident(_) | Token::QuotedNull(_)))
                    && matches!(
                        tail.get(i.saturating_add(2)),
                        Some(Token::Punct('<' | '>' | '=') | Token::Ge | Token::Le)
                    );
                if group_by || having {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

/// 文が対象の形なら [`Statement::BufferedView`] を組む。対象外は `Ok(None)`。
pub(super) fn try_build(
    tokens: &[Token],
    lookup: &impl TableLookup,
    limits: crate::nesting_limits::NestingLimits,
) -> Result<Option<Statement>, SqlSurfaceError> {
    if !looks_like_join(tokens) || !body_calls_schema_fn(tokens).any() {
        return Ok(None);
    }
    let tokens = strip_trailing_semicolons(tokens);
    if looks_like_set_operation(tokens) {
        return Ok(None);
    }
    let Some(from) = find_top_level_from(tokens) else {
        return Ok(None);
    };
    let Some(ranges) = split_items(tokens, 1, from) else {
        return Ok(None);
    };
    // 項目数の上限は本文と同じ値で、確保より前に検査する（超過は `54000`）。
    if ranges.len() > MAX_JOIN_SELECT_ITEMS {
        return Err(SqlSurfaceError::payload_too_large(
            "too many JOIN SELECT items",
        ));
    }
    let Some(items) = ranges
        .into_iter()
        .map(|(s, e)| tokens.get(s..e).and_then(parse_item))
        .collect::<Option<Vec<_>>>()
    else {
        return Ok(None);
    };
    if !items.iter().any(|i| matches!(i, Item::SchemaFn { .. })) {
        return Ok(None);
    }
    let Some(tail) = tokens.get(from..) else {
        return Ok(None);
    };
    let view_name = match tail.get(1) {
        Some(Token::Ident(name)) => name.clone(),
        _ => return Ok(None),
    };
    let moved: Vec<Option<&str>> = items
        .iter()
        .map(|i| match i {
            Item::Body(_) => None,
            Item::SchemaFn { name, .. } => Some(*name),
        })
        .collect();
    let Some(tail) = rewrite_keys(tail, &moved) else {
        return Ok(None);
    };
    let mut body_columns: Vec<&[Token]> = Vec::new();
    let mut outer_items: Vec<Vec<Token>> = Vec::with_capacity(items.len());
    for item in &items {
        match item {
            Item::Body(column) => {
                outer_items.push(vec![Token::Ident(format!(
                    "{COL_PREFIX}{}",
                    body_columns.len()
                ))]);
                body_columns.push(column);
            }
            Item::SchemaFn { tokens, .. } => outer_items.push(tokens.to_vec()),
        }
    }
    // 列の項目が無い形は本文の射影が空になるため、`*` で束縛してから隠し列 1 つへ差し替える。
    let needs_row_column = body_columns.is_empty();
    if needs_row_column && has_grouping_clause(&tail) {
        return Ok(None);
    }
    let mut body = vec![Token::Keyword(Keyword::Select)];
    if needs_row_column {
        body.push(Token::Punct('*'));
    } else {
        body.extend(body_columns.join(&Token::Punct(',')));
    }
    body.extend(tail);
    let mut body =
        validate_sql_tokens_impl(&body, lookup, Some(0), limits, CteEvaluation::InlineOnly)?;
    if !matches!(body, Statement::Join(_)) {
        return Ok(None);
    }
    if needs_row_column && !project_one_column(&mut body, lookup)? {
        return Ok(None);
    }
    let mut outer = vec![Token::Keyword(Keyword::Select)];
    outer.extend(outer_items.join(&Token::Punct(',')));
    outer.push(Token::Keyword(Keyword::From));
    outer.push(Token::Ident(view_name.clone()));
    let ParsedSelect::Scan(shape) = parse_select_shape(&outer, None, false, limits)? else {
        return Ok(None);
    };
    let outer = buffered_scan_outer_with(shape, true, true)?;
    let column_aliases = (0..body_columns.len().max(1))
        .map(|i| format!("{COL_PREFIX}{i}"))
        .collect();
    Ok(Some(Statement::BufferedView(ValidatedBufferedView {
        view_name,
        body: Box::new(body),
        outer,
        column_aliases,
        array_subqueries: None,
        window_exprs: Vec::new(),
        origin: BufferedOrigin::JoinWindow,
    })))
}
