//! 選択リストの `unnest(<配列列>)`・`generate_subscripts(<配列列>, <次元>)`（SQL-62・SQL-67 のポインタ）。
//!
//! 評価順は「WHERE → 展開 → ORDER BY → OFFSET／LIMIT」。評価後射影形ビュー（[`Statement::BufferedView`]）を
//! 再利用し、本文は引数の列を含む素の `SELECT`、外側は展開指定（[`SrfExpand`]）を持つ行形にする。
//! 呼び出し元はセッション最上位の入口だけ。受理しない形は `Ok(None)` で、従来の応答を保つ。
//! テナント境界: 行は本文が参照者の `PolicyContext` で確定し、展開はそのセルだけを読む。
//! トークン列は既存トークンの複写と `Token` の直接構築だけで組み立てる。

use super::grouped_window::{find_top_level_from, split_items};
use super::*;
use crate::sql::array_expand::{SrfExpand, SrfKind};

/// 本文の結果列を外側で受ける内部名の接頭辞（制御文字入りで利用者の識別子と衝突しない）。
const COL_PREFIX: &str = "\u{1}srfc";

/// 選択リストの 1 項目。
enum Item<'a> {
    /// 列参照（`別名` は利用者が書いた場合だけ）。
    Column {
        column: &'a Token,
        alias: Option<&'a str>,
    },
    /// 集合返却関数。
    Srf {
        kind: SrfKind,
        column: &'a Token,
        alias: Option<&'a str>,
    },
}

fn column_name(token: &Token) -> Option<&str> {
    match token {
        Token::Ident(n) => Some(n),
        Token::QualifiedIdent { name, .. } => Some(name),
        _ => None,
    }
}

fn is_column(token: &Token) -> bool {
    crate::sql::lateral_bind::is_column_ref(std::slice::from_ref(token))
}

/// 末尾の `[AS] 別名` を読む。何も無ければ `Some(None)`、形が違えば `None`。
fn alias_tail(rest: &[Token]) -> Option<Option<&str>> {
    match rest {
        [] => Some(None),
        [Token::Ident(a)] if !a.eq_ignore_ascii_case("AS") => Some(Some(a)),
        [Token::Ident(kw), Token::Ident(a)] if kw.eq_ignore_ascii_case("AS") => Some(Some(a)),
        _ => None,
    }
}

/// `generate_subscripts` の次元（整数定数か `NULL`）。
fn dimension(tokens: &[Token]) -> Option<Option<i64>> {
    match tokens {
        [Token::Ident(n)] if n.eq_ignore_ascii_case("null") => Some(None),
        [Token::Number(n)] => n.parse::<i64>().ok().map(Some),
        [Token::Punct('-'), Token::Number(n)] => {
            n.parse::<i64>().ok().and_then(i64::checked_neg).map(Some)
        }
        _ => None,
    }
}

fn parse_item(item: &[Token]) -> Option<Item<'_>> {
    let (head, rest) = item.split_first()?;
    let call = match head {
        Token::Ident(n) if matches!(rest.first(), Some(Token::Punct('('))) => Some(n),
        _ => None,
    };
    let Some(name) = call else {
        return is_column(head).then_some(Item::Column {
            column: head,
            alias: alias_tail(rest)?,
        });
    };
    let close = rest.iter().position(|t| matches!(t, Token::Punct(')')))?;
    let args = rest.get(1..close)?;
    let tail = rest.get(close.saturating_add(1)..)?;
    let (column, kind) = if name.eq_ignore_ascii_case("unnest") {
        match args {
            [column] => (column, SrfKind::Elements),
            _ => return None,
        }
    } else if name.eq_ignore_ascii_case("generate_subscripts") {
        match args {
            [column, Token::Punct(','), dim @ ..] => (column, SrfKind::Subscripts(dimension(dim)?)),
            _ => return None,
        }
    } else {
        return None;
    };
    is_column(column).then_some(Item::Srf {
        kind,
        column,
        alias: alias_tail(tail)?,
    })
}

/// `ORDER BY` の 1 キーを `(キー, 向きの指定)` に分ける。列参照と序数だけを受け付ける。
fn parse_order_key(key: &[Token]) -> Option<(&Token, &[Token])> {
    let (head, rest) = key.split_first()?;
    if !(is_column(head) || matches!(head, Token::Number(_))) {
        return None;
    }
    let is_word = |t: &Token, w: &str| matches!(t, Token::Ident(n) if n.eq_ignore_ascii_case(w));
    let after_direction = match rest.first() {
        Some(t) if is_word(t, "ASC") || is_word(t, "DESC") => rest.get(1..)?,
        _ => rest,
    };
    match after_direction {
        [] => Some((head, rest)),
        [a, b] if is_word(a, "NULLS") && (is_word(b, "FIRST") || is_word(b, "LAST")) => {
            Some((head, rest))
        }
        _ => None,
    }
}

/// 文が対象の形なら [`Statement::BufferedView`]（`origin = SelectSrf`）を組む。対象外は `Ok(None)`。
pub(super) fn try_build(
    tokens: &[Token],
    lookup: &impl TableLookup,
    limits: crate::nesting_limits::NestingLimits,
) -> Result<Option<Statement>, SqlSurfaceError> {
    let tokens = strip_trailing_semicolons(tokens);
    if !matches!(tokens.first(), Some(Token::Keyword(Keyword::Select))) {
        return Ok(None);
    }
    let Some(from) = find_top_level_from(tokens) else {
        return Ok(None);
    };
    let Some(ranges) = split_items(tokens, 1, from) else {
        return Ok(None);
    };
    let mut items = Vec::with_capacity(ranges.len());
    for (s, e) in ranges {
        let Some(item) = tokens.get(s..e).and_then(parse_item) else {
            return Ok(None);
        };
        items.push(item);
    }
    if !items.iter().any(|i| matches!(i, Item::Srf { .. })) {
        return Ok(None);
    }
    // FROM 以降: サブクエリ・集計・窓・`$n` を含む文は対象外。
    let tail = tokens.get(from..).unwrap_or(&[]);
    let unsupported = tail.iter().any(|t| match t {
        Token::Keyword(Keyword::Select) | Token::Param(_) | Token::Punct(';') => true,
        Token::Ident(n) => ["GROUP", "HAVING", "WINDOW", "OVER", "FOR", "FETCH"]
            .iter()
            .any(|w| n.eq_ignore_ascii_case(w)),
        _ => false,
    });
    if unsupported || looks_like_set_operation(tokens) {
        return Ok(None);
    }
    // 深さ 0 の `ORDER BY`・`LIMIT`・`OFFSET` を切り分ける。
    let mut depth = 0usize;
    let mut order_at = None;
    let mut slice_at = None;
    for (i, t) in tail.iter().enumerate() {
        match t {
            Token::Punct('(' | '[') => depth = depth.saturating_add(1),
            Token::Punct(')' | ']') => depth = depth.saturating_sub(1),
            Token::Keyword(Keyword::Order) if depth == 0 => order_at = order_at.or(Some(i)),
            Token::Keyword(Keyword::Limit) if depth == 0 => slice_at = slice_at.or(Some(i)),
            Token::Ident(n) if depth == 0 && n.eq_ignore_ascii_case("OFFSET") => {
                slice_at = slice_at.or(Some(i))
            }
            _ => {}
        }
    }
    let slice_start = slice_at.unwrap_or(tail.len());
    let from_end = order_at.unwrap_or(slice_start);
    let (Some(from_tokens), Some(slice_tokens)) = (tail.get(..from_end), tail.get(slice_start..))
    else {
        return Ok(None);
    };
    let mut order_keys = Vec::new();
    if let Some(o) = order_at {
        if !matches!(
            tail.get(o.saturating_add(1)),
            Some(Token::Keyword(Keyword::By))
        ) {
            return Ok(None);
        }
        let start = o.saturating_add(2);
        let Some(key_ranges) = split_items(tail, start, slice_start) else {
            return Ok(None);
        };
        for (s, e) in key_ranges {
            let Some(key) = tail.get(s..e).and_then(parse_order_key) else {
                return Ok(None);
            };
            order_keys.push(key);
        }
    }

    // 本文の列（項目ごとの列参照）と、展開指定・外側の射影。
    let mut body_columns: Vec<&Token> = Vec::with_capacity(items.len());
    let mut srfs = Vec::new();
    let mut outer_names = Vec::with_capacity(items.len());
    let mut output_names = Vec::with_capacity(items.len());
    let mut public_names: Vec<&str> = Vec::with_capacity(items.len());
    for item in &items {
        let index = body_columns.len();
        match item {
            Item::Column { column, alias } => {
                body_columns.push(column);
                outer_names.push(format!("{COL_PREFIX}{index}"));
                output_names.push(alias.map(str::to_string));
                public_names.push(alias.or_else(|| column_name(column)).unwrap_or_default());
            }
            Item::Srf {
                kind,
                column,
                alias,
            } => {
                body_columns.push(column);
                outer_names.push(SrfExpand::value_name(srfs.len()));
                srfs.push((*kind, index));
                let name = alias.unwrap_or(kind.function_name());
                output_names.push(Some(name.to_string()));
                public_names.push(name);
            }
        }
    }
    // `ORDER BY` は序数・出力名を先に、無ければ本文の入力列として解決する。
    let mut order_tokens: Vec<Token> = Vec::new();
    for (k, (key, direction)) in order_keys.iter().enumerate() {
        let target = match key {
            Token::Number(n) => {
                let position = n.parse::<i64>().ok().unwrap_or(0);
                usize::try_from(position)
                    .ok()
                    .and_then(|p| p.checked_sub(1))
                    .and_then(|p| outer_names.get(p))
                    .ok_or(SqlSurfaceError::OrderByPositionNotInSelectList { position })?
                    .clone()
            }
            _ => {
                let mut hits = match key {
                    Token::Ident(n) => public_names
                        .iter()
                        .zip(&outer_names)
                        .filter(|(p, _)| p.eq_ignore_ascii_case(n))
                        .map(|(_, internal)| internal.clone())
                        .collect(),
                    _ => Vec::new(),
                };
                if hits.len() > 1 {
                    let name = column_name(key).unwrap_or_default();
                    return Err(SqlSurfaceError::ambiguous_column(name));
                }
                match hits.pop() {
                    Some(internal) => internal,
                    None => {
                        let index = body_columns.len();
                        body_columns.push(key);
                        format!("{COL_PREFIX}{index}")
                    }
                }
            }
        };
        order_tokens.push(if k == 0 {
            Token::Keyword(Keyword::Order)
        } else {
            Token::Punct(',')
        });
        if k == 0 {
            order_tokens.push(Token::Keyword(Keyword::By));
        }
        order_tokens.push(Token::Ident(target));
        order_tokens.extend(direction.iter().cloned());
    }

    let mut body: Vec<Token> = vec![Token::Keyword(Keyword::Select)];
    for (i, column) in body_columns.iter().enumerate() {
        if i > 0 {
            body.push(Token::Punct(','));
        }
        body.push((*column).clone());
    }
    body.extend(from_tokens.iter().cloned());
    let body = validate_sql_tokens_impl(&body, lookup, Some(0), limits, CteEvaluation::InlineOnly)?;
    if !matches!(body, Statement::Scan(_) | Statement::Join(_)) {
        return Ok(None);
    }
    // 外側の束縛はこの名前を表示にしか使わない（表の解決は本文が行う）。
    let Some(view_name) = from_tokens.get(1).and_then(column_name) else {
        return Ok(None);
    };
    let view_name = view_name.to_string();

    let mut outer_tokens: Vec<Token> = vec![Token::Keyword(Keyword::Select)];
    for (i, name) in outer_names.iter().enumerate() {
        if i > 0 {
            outer_tokens.push(Token::Punct(','));
        }
        outer_tokens.push(Token::Ident(name.clone()));
    }
    outer_tokens.push(Token::Keyword(Keyword::From));
    outer_tokens.push(Token::Ident(view_name.clone()));
    outer_tokens.extend(order_tokens);
    outer_tokens.extend(slice_tokens.iter().cloned());
    let ParsedSelect::Scan(shape) = parse_select_shape(&outer_tokens, None, false, limits)? else {
        return Ok(None);
    };
    let mut outer = buffered_scan_outer(shape)?;
    if let BufferedOuter::Rows(rows) = &mut outer {
        rows.expand = Some(Box::new(SrfExpand {
            input_names: (0..body_columns.len())
                .map(|i| format!("{COL_PREFIX}{i}"))
                .collect(),
            items: srfs,
            output_names,
        }));
    }
    Ok(Some(Statement::BufferedView(ValidatedBufferedView {
        view_name,
        body: Box::new(body),
        outer,
        column_aliases: Vec::new(),
        origin: BufferedOrigin::SelectSrf,
    })))
}
