//! JOIN の選択リストの `<列参照> = <定数>`（SQL-67 のポインタ）。
//!
//! 式の項目を抜いた JOIN（派生表を含んでよい）を本文、元の位置へ戻す射影を外側にした
//! [`Statement::BufferedView`]（`origin = JoinWindow`）へ書き換える。式が読む列は本文の末尾の隠し列にする。
//! 受理しない形は `Ok(None)` で、後続の経路が応答する。
//! テナント境界: 行は本文が参照者の `PolicyContext` で確定し、外側は見えている行に真偽値を足すだけ。
//! 受理する形と狭める理由は `docs/design/system-catalog-tenant-boundary.md`。

use super::grouped_window::{find_top_level_from, split_items};
use super::join_schema_fn::{has_grouping_clause, rewrite_keys};
use super::select_srf::{alias_tail, COL_PREFIX};
use super::*;
use crate::sql::cast::CastType;

/// 別名の無い式の項目の列名（PostgreSQL と同じ）。
const DEFAULT_NAME: &str = "?column?";

/// 選択リストの 1 項目。
enum Item<'a> {
    /// 本文に残す列参照。
    Column(&'a [Token]),
    /// `<列参照> = <定数> [AS 別名]`。
    Eq {
        column: &'a Token,
        value: Expr,
        name: &'a str,
    },
}

fn is_column(head: &Token) -> bool {
    crate::sql::lateral_bind::is_column_ref(std::slice::from_ref(head))
}

/// 先頭の定数（文字列か符号付き整数）と、消費したトークン数。
fn parse_literal(tokens: &[Token]) -> Option<(Expr, usize)> {
    let integer = |sign: &str, digits: &str| {
        let text = format!("{sign}{digits}");
        text.parse::<i64>().ok().map(|_| Expr::Number(text))
    };
    match tokens {
        [Token::StringLiteral(s), ..] => Some((Expr::String(s.clone()), 1)),
        [Token::Number(n), ..] => Some((integer("", n)?, 1)),
        [Token::Punct('-'), Token::Number(n), ..] => Some((integer("-", n)?, 2)),
        _ => None,
    }
}

/// 定数（型変換は 1 つまで）と、残りのトークン。
fn parse_constant(tokens: &[Token]) -> Option<(Expr, &[Token])> {
    let (value, used) = parse_literal(tokens)?;
    let rest = tokens.get(used..)?;
    let Some((Token::TypeCast, after)) = rest.split_first() else {
        return Some((value, rest));
    };
    // PostgreSQL の `::` は単項の `-` より先に結合するため、符号付きの定数の型変換は受理しない。
    if used != 1 {
        return None;
    }
    let mut pos = 0;
    let ty = crate::sql::cast::parse_cast_type(after, &mut pos).ok()?;
    if !matches!(
        ty,
        CastType::Text | CastType::Varchar(_) | CastType::Int2 | CastType::Int4 | CastType::Int8
    ) {
        return None;
    }
    let cast = Expr::Cast {
        expr: Box::new(value),
        ty,
    };
    Some((cast, after.get(pos..)?))
}

fn parse_item(item: &[Token]) -> Option<Item<'_>> {
    let (head, rest) = item.split_first()?;
    if !is_column(head) {
        return None;
    }
    let Some((Token::Punct('='), rhs)) = rest.split_first() else {
        return alias_tail(rest).map(|_| Item::Column(item));
    };
    let (value, tail) = parse_constant(rhs)?;
    Some(Item::Eq {
        column: head,
        value,
        name: alias_tail(tail)?.unwrap_or(DEFAULT_NAME),
    })
}

/// 文が対象の形なら [`Statement::BufferedView`] を組む。対象外は `Ok(None)`。
pub(super) fn try_build(
    tokens: &[Token],
    lookup: &impl TableLookup,
    limits: crate::nesting_limits::NestingLimits,
) -> Result<Option<Statement>, SqlSurfaceError> {
    if !matches!(tokens.first(), Some(Token::Keyword(Keyword::Select))) {
        return Ok(None);
    }
    let tokens = strip_trailing_semicolons(tokens);
    let Some(from) = find_top_level_from(tokens) else {
        return Ok(None);
    };
    // 式の項目が無い文は、ここで何も確保せず抜ける。
    let has_eq = tokens
        .get(1..from)
        .is_some_and(|list| list.contains(&Token::Punct('=')));
    if !has_eq
        || !(looks_like_join(tokens) || crate::sql::derived_table::contains_derived_table(tokens))
        || looks_like_set_operation(tokens)
        || crate::sql::derived_table::contains_lateral(tokens)
    {
        return Ok(None);
    }
    let Some(ranges) = split_items(tokens, 1, from) else {
        return Ok(None);
    };
    let Some(items) = ranges
        .into_iter()
        .map(|(s, e)| tokens.get(s..e).and_then(parse_item))
        .collect::<Option<Vec<_>>>()
    else {
        return Ok(None);
    };
    if !items.iter().any(|i| matches!(i, Item::Eq { .. })) {
        return Ok(None);
    }
    // 項目数の上限は本文と同じ値（超過は `54000`）。
    if items.len() > MAX_JOIN_SELECT_ITEMS {
        return Err(SqlSurfaceError::payload_too_large(
            "too many JOIN SELECT items",
        ));
    }
    let Some(tail) = tokens.get(from..) else {
        return Ok(None);
    };
    if has_grouping_clause(tail) {
        return Ok(None);
    }
    let moved: Vec<Option<&str>> = items
        .iter()
        .map(|i| match i {
            Item::Column(_) => None,
            Item::Eq { name, .. } => Some(*name),
        })
        .collect();
    let Some(tail) = rewrite_keys(tail, &moved) else {
        return Ok(None);
    };
    let view_name = match tail.get(1) {
        Some(Token::Ident(name)) => name.clone(),
        _ => "join".to_string(),
    };

    let mut body_columns: Vec<Vec<Token>> = items
        .iter()
        .filter_map(|i| match i {
            Item::Column(column) => Some(column.to_vec()),
            Item::Eq { .. } => None,
        })
        .collect();
    let mut carried = 0..body_columns.len();
    let mut outer_items = Vec::with_capacity(items.len());
    for item in &items {
        match item {
            Item::Column(_) => {
                let Some(i) = carried.next() else {
                    return Ok(None);
                };
                outer_items.push(SelectItem::Column(format!("{COL_PREFIX}{i}")));
            }
            Item::Eq {
                column,
                value,
                name,
            } => {
                let internal = format!("{COL_PREFIX}{}", body_columns.len());
                // 隠し列は内部名を別名にして、本文の `ORDER BY <列名>` の解決を変えない。
                body_columns.push(vec![
                    (*column).clone(),
                    Token::Ident("AS".to_string()),
                    Token::Ident(internal.clone()),
                ]);
                outer_items.push(SelectItem::Expr {
                    expr: Expr::Binary {
                        op: crate::sql::udf_call::BinOp::Eq,
                        lhs: Box::new(Expr::Ident(internal)),
                        rhs: Box::new(value.clone()),
                    },
                    alias: Some((*name).to_string()),
                });
            }
        }
    }
    let column_aliases = (0..body_columns.len())
        .map(|i| format!("{COL_PREFIX}{i}"))
        .collect();
    let mut body = vec![Token::Keyword(Keyword::Select)];
    body.extend(body_columns.join(&Token::Punct(',')));
    body.extend(tail);
    let body = match crate::sql::derived_table::gate(&body, lookup, limits, false, true)? {
        Some(stmt) => stmt,
        None => {
            validate_sql_tokens_impl(&body, lookup, Some(0), limits, CteEvaluation::InlineOnly)?
        }
    };
    if !matches!(body, Statement::Join(_)) {
        return Ok(None);
    }
    let outer = BufferedOuter::Rows(Box::new(BufferedRows {
        projection: Projection::Items(outer_items),
        where_predicates: Vec::new(),
        order_by: Vec::new(),
        order_keys: Vec::new(),
        window_items: Vec::new(),
        limit: u32::MAX,
        limit_explicit: false,
        limit_implicit: true,
        offset: 0,
        distinct_on: None,
        expand: None,
    }));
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
