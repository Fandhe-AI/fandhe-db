//! 選択リストの `unnest(<配列列>)`・`generate_subscripts(<配列列>, <次元>)`（SQL-62・SQL-67 のポインタ）。
//!
//! 評価順は「WHERE → 展開 → ORDER BY → OFFSET／LIMIT」。評価後射影形ビュー（[`Statement::BufferedView`]）を
//! 再利用し、本文は引数の列を含む素の `SELECT`、外側は展開指定（[`SrfExpand`]）を持つ行形にする。
//! 呼び出し元はセッション最上位の入口（文そのもの、または派生表の本文）だけ。受理しない形は `Ok(None)` で、
//! 従来の応答を保つ。
//! 文の分割と `ORDER BY` の解決は `join_window` と共有する。
//! テナント境界: 行は本文が参照者の `PolicyContext` で確定し、展開はそのセルだけを読む。
//! トークン列は既存トークンの複写と `Token` の直接構築だけで組み立てる。

use super::grouped_window::{find_top_level_from, split_items};
use super::*;
use crate::sql::array_expand::{SrfExpand, SrfKind};

/// 本文の結果列を外側で受ける内部名の接頭辞（制御文字入りで利用者の識別子と衝突しない）。
pub(super) const COL_PREFIX: &str = "\u{1}srfc";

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

/// 末尾の `AS 別名` を読む。何も無ければ `Some(None)`、形が違えば `None`。
///
/// `AS` の無い別名は通常の走査と同じく受けない（`isnull` 等の後置の述語を別名と読まないため）。
pub(super) fn alias_tail(rest: &[Token]) -> Option<Option<&str>> {
    match rest {
        [] => Some(None),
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

/// `ORDER BY` の 1 キーを `(キー, 向きの指定)` に分ける。列参照と序数だけを受け付け、後ろは
/// `ASC`／`DESC` と `NULLS FIRST`／`NULLS LAST` に限る。文全体の `ORDER BY` と `join_window` の窓が共有する。
pub(super) fn parse_order_key(key: &[Token]) -> Option<(&Token, &[Token])> {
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

/// 対象になりうる文の分割結果。
pub(super) struct SelectParts<'a> {
    /// 選択リストの項目。
    pub(super) items: Vec<&'a [Token]>,
    /// `FROM` から `ORDER BY`／`LIMIT`／`OFFSET` の手前まで。
    pub(super) from: &'a [Token],
    /// `ORDER BY` の各キー（`(キー, 向きの指定)`）。
    pub(super) order_keys: Vec<(&'a Token, &'a [Token])>,
    /// `LIMIT`／`OFFSET`。
    pub(super) slice: &'a [Token],
}

impl SelectParts<'_> {
    /// 外側の束縛が表示に使う名前（`FROM` の先頭の relation 名。表の解決は本文が行う）。
    pub(super) fn view_name(&self) -> Option<String> {
        self.from.get(1).and_then(column_name).map(str::to_string)
    }
}

/// 単一の `SELECT` を分割する。サブクエリ・集計句・集合演算・`$n` を含む文、列参照と序数以外の
/// `ORDER BY` を持つ文は対象外（`None`）。
pub(super) fn split_select(tokens: &[Token]) -> Option<SelectParts<'_>> {
    let tokens = strip_trailing_semicolons(tokens);
    if !matches!(tokens.first(), Some(Token::Keyword(Keyword::Select))) {
        return None;
    }
    let from = find_top_level_from(tokens)?;
    let items = split_items(tokens, 1, from)?
        .into_iter()
        .map(|(s, e)| tokens.get(s..e))
        .collect::<Option<Vec<_>>>()?;
    let tail = tokens.get(from..)?;
    let unsupported = tail.iter().any(|t| match t {
        Token::Keyword(Keyword::Select) | Token::Param(_) | Token::Punct(';') => true,
        Token::Ident(n) => ["GROUP", "HAVING", "WINDOW", "OVER", "FOR", "FETCH"]
            .iter()
            .any(|w| n.eq_ignore_ascii_case(w)),
        _ => false,
    });
    if unsupported || looks_like_set_operation(tokens) {
        return None;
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
    let from_tokens = tail.get(..order_at.unwrap_or(slice_start))?;
    let slice = tail.get(slice_start..)?;
    let mut order_keys = Vec::new();
    if let Some(o) = order_at {
        if !matches!(
            tail.get(o.saturating_add(1)),
            Some(Token::Keyword(Keyword::By))
        ) {
            return None;
        }
        for (s, e) in split_items(tail, o.saturating_add(2), slice_start)? {
            order_keys.push(tail.get(s..e).and_then(parse_order_key)?);
        }
    }
    Some(SelectParts {
        items,
        from: from_tokens,
        order_keys,
        slice,
    })
}

/// 文全体の `ORDER BY` を外側のトークン列へ写す。序数・出力名を先に解決し、無ければ本文の入力列を
/// `body_columns` の末尾へ隠し列として足す。`outer_names` は出力順の外側の内部名、`public_names` は
/// 同じ順の公開名。`sources` は同じ順の本文の列参照（関数の項目は `None`）で、同じ名前に一致した項目が
/// すべて同じ列参照なら曖昧にしない。
pub(super) fn outer_order_by<'a>(
    order_keys: &[(&'a Token, &'a [Token])],
    outer_names: &[String],
    public_names: &[&str],
    sources: &[Option<&Token>],
    body_columns: &mut Vec<Vec<Token>>,
) -> Result<Vec<Token>, SqlSurfaceError> {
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
                let mut hits = public_names
                    .iter()
                    .zip(outer_names)
                    .zip(sources)
                    .filter(
                        |((p, _), _)| matches!(key, Token::Ident(n) if p.eq_ignore_ascii_case(n)),
                    )
                    .map(|((_, internal), source)| (internal, *source));
                let first = hits.next();
                if let Some((_, source)) = first {
                    if hits.any(|(_, other)| source.is_none() || other != source) {
                        let name = column_name(key).unwrap_or_default();
                        return Err(SqlSurfaceError::ambiguous_column(name));
                    }
                }
                match first {
                    Some((internal, _)) => internal.clone(),
                    None => {
                        let index = body_columns.len();
                        body_columns.push(vec![(*key).clone()]);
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

    Ok(order_tokens)
}

/// 本文のトークン列をカタログへ束縛する直前の検査。`Err` は文全体を拒否する。
pub(super) type BodyCheck<'a> = &'a dyn Fn(&[Token]) -> Result<(), SqlSurfaceError>;

/// 組み立てた文と、その出力列の公開名（出力順）。
pub(super) type BuiltSelect = (Statement, Vec<String>);

/// 本文のトークン列（列の並び＋`FROM` 以降）と外側のトークン列から、評価後射影形ビューの部品を組む。
/// 本文が Scan／Join でなければ `None`。
#[allow(clippy::too_many_arguments)]
pub(super) fn body_and_outer(
    body_columns: &[Vec<Token>],
    from: &[Token],
    lookup: &impl TableLookup,
    limits: crate::nesting_limits::NestingLimits,
    outer_items: Vec<Vec<Token>>,
    view_name: &str,
    order_tokens: Vec<Token>,
    slice: &[Token],
    check: BodyCheck<'_>,
) -> Result<Option<(Statement, BufferedOuter)>, SqlSurfaceError> {
    let mut body = vec![Token::Keyword(Keyword::Select)];
    body.extend(body_columns.join(&Token::Punct(',')));
    body.extend(from.iter().cloned());
    check(&body)?;
    let body = validate_sql_tokens_impl(&body, lookup, Some(0), limits, CteEvaluation::InlineOnly)?;
    if !matches!(body, Statement::Scan(_) | Statement::Join(_)) {
        return Ok(None);
    }
    let mut outer = vec![Token::Keyword(Keyword::Select)];
    outer.extend(outer_items.join(&Token::Punct(',')));
    outer.push(Token::Keyword(Keyword::From));
    outer.push(Token::Ident(view_name.to_string()));
    outer.extend(order_tokens);
    outer.extend(slice.iter().cloned());
    let ParsedSelect::Scan(shape) = parse_select_shape(&outer, None, false, limits)? else {
        return Ok(None);
    };
    let mut outer = buffered_scan_outer(shape)?;
    // 列キーだけの並べ替え（`order_by`）は、層の比較器が `time`・`timestamptz`・`interval`・
    // `character(n)` を持たない。束縛済みキーの経路へ寄せて、素の走査と同じ型を並べ替える。
    if let BufferedOuter::Rows(rows) = &mut outer {
        let columns = std::mem::take(&mut rows.order_by);
        rows.order_keys.extend(
            columns
                .into_iter()
                .map(|key| ScanOrderKey::Column { key, nulls: None }),
        );
    }
    Ok(Some((body, outer)))
}

/// 文が対象の形なら [`Statement::BufferedView`]（`origin = SelectSrf`）と出力列の公開名を組む。
/// 対象外は `Ok(None)`。`check` は形の判定を通った本文にだけ呼ぶ。
pub(super) fn try_build(
    tokens: &[Token],
    lookup: &impl TableLookup,
    limits: crate::nesting_limits::NestingLimits,
    check: BodyCheck<'_>,
) -> Result<Option<BuiltSelect>, SqlSurfaceError> {
    let Some(parts) = split_select(tokens) else {
        return Ok(None);
    };
    let Some(items) = parts
        .items
        .iter()
        .map(|i| parse_item(i))
        .collect::<Option<Vec<_>>>()
    else {
        return Ok(None);
    };
    if !items.iter().any(|i| matches!(i, Item::Srf { .. })) {
        return Ok(None);
    }
    let Some(view_name) = parts.view_name() else {
        return Ok(None);
    };
    // 本文の列（項目ごとの列参照）と、展開指定・外側の射影。
    let mut body_columns: Vec<Vec<Token>> = Vec::with_capacity(items.len());
    let mut srfs = Vec::new();
    let mut item_names = Vec::new();
    let mut outer_names = Vec::with_capacity(items.len());
    let mut output_names = Vec::with_capacity(items.len());
    let mut public_names: Vec<&str> = Vec::with_capacity(items.len());
    let mut sources: Vec<Option<&Token>> = Vec::with_capacity(items.len());
    for item in &items {
        let index = body_columns.len();
        match item {
            Item::Column { column, alias } => {
                body_columns.push(vec![(*column).clone()]);
                outer_names.push(format!("{COL_PREFIX}{index}"));
                output_names.push(alias.map(str::to_string));
                public_names.push(alias.or_else(|| column_name(column)).unwrap_or_default());
                sources.push(Some(column));
            }
            Item::Srf {
                kind,
                column,
                alias,
            } => {
                body_columns.push(vec![(*column).clone()]);
                outer_names.push(SrfExpand::value_name(srfs.len()));
                srfs.push((*kind, index));
                let name = alias.unwrap_or(kind.function_name());
                item_names.push(name.to_string());
                output_names.push(Some(name.to_string()));
                public_names.push(name);
                sources.push(None);
            }
        }
    }
    let order_tokens = outer_order_by(
        &parts.order_keys,
        &outer_names,
        &public_names,
        &sources,
        &mut body_columns,
    )?;
    let outer_items = outer_names
        .into_iter()
        .map(|n| vec![Token::Ident(n)])
        .collect();
    let Some((body, mut outer)) = body_and_outer(
        &body_columns,
        parts.from,
        lookup,
        limits,
        outer_items,
        &view_name,
        order_tokens,
        parts.slice,
        check,
    )?
    else {
        return Ok(None);
    };
    let public_names = public_names.into_iter().map(str::to_string).collect();
    if let BufferedOuter::Rows(rows) = &mut outer {
        rows.expand = Some(Box::new(SrfExpand {
            input_names: (0..body_columns.len())
                .map(|i| format!("{COL_PREFIX}{i}"))
                .collect(),
            items: srfs,
            item_names,
            output_names,
        }));
    }
    let statement = Statement::BufferedView(ValidatedBufferedView {
        view_name,
        body: Box::new(body),
        outer,
        column_aliases: Vec::new(),
        array_subqueries: None,
        window_exprs: Vec::new(),
        origin: BufferedOrigin::SelectSrf,
    });
    Ok(Some((statement, public_names)))
}
