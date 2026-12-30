//! JOIN の選択リストの順位付け窓関数（`row_number`・`rank`・`dense_rank`。SQL-64 のポインタ）。
//!
//! 評価順は「WHERE → 窓 → ORDER BY → OFFSET／LIMIT」。本文は選択リストの列と窓が参照する列を射影する
//! JOIN、外側は窓項目を持つ行形の評価後射影形ビューにする（実行器は増やさない）。受理するのは列参照、
//! 引数なしの順位付け関数、pgjdbc の `getColumns` が併せる 3 つの形の式（[`expr_item`]。値の評価は
//! `sql::join_window_expr`）だけで、それ以外は `Ok(None)`（従来の応答を保つ）。
//! テナント境界: 行は本文が参照者の `PolicyContext` で確定し、番号は可視行だけに付く。

use super::array_subquery::is_column_name;
use super::select_srf::{
    alias_tail, body_and_outer, outer_order_by, parse_order_key, split_select, BodyCheck,
    BuiltSelect, COL_PREFIX,
};
use super::*;
use crate::sql::join_window_expr::{WindowBodyColumn, WindowBodyExpr};

/// 式の列を外側で受ける内部名の接頭辞（制御文字入りで利用者の識別子と衝突しない）。
const EXPR_PREFIX: &str = "\u{1}winx";

/// 式が読む列。裸の予約語（`user` など）は列として読まない。
// tracked: #4651
fn is_operand(token: &Token) -> bool {
    is_column(token) && !matches!(token, Token::Ident(n) if !is_column_name(n))
}

/// 式の項目なら本文へ読む列を足して式を返す。pgjdbc `getColumns` が窓と併せる次の形だけを、字面の
/// とおりに受ける（どれも行内で決まり、実行時に失敗しない）。
/// - `<列> OR (<列> = '<文字列>' AND <列>) [AS 別名]`
/// - `nullif(<列>, '<文字列>') [AS 別名]`
/// - `current_database() [AS 別名]`
fn expr_item(item: &[Token], body: &mut Vec<Vec<Token>>) -> Option<WindowBodyColumn> {
    // `push_column` の内部名は本文の末尾の位置なので、足す前の長さが列の位置になる。
    let mut read = |column: &Token| {
        let index = body.len();
        push_column(body, std::slice::from_ref(column));
        index
    };
    let (expr, default_name, tail) = match item {
        [first, or, Token::Punct('('), text, Token::Punct('='), Token::StringLiteral(literal), Token::Keyword(Keyword::And), second, Token::Punct(')'), tail @ ..]
            if is_word(Some(or), "OR") && [first, text, second].into_iter().all(is_operand) =>
        {
            let expr = WindowBodyExpr::OrEqAnd {
                first: read(first),
                text: read(text),
                literal: literal.clone(),
                second: read(second),
            };
            (expr, "?column?", tail)
        }
        [name, Token::Punct('('), text, Token::Punct(','), Token::StringLiteral(literal), Token::Punct(')'), tail @ ..]
            if is_word(Some(name), "nullif") && is_operand(text) =>
        {
            let expr = WindowBodyExpr::NullIf {
                text: read(text),
                literal: literal.clone(),
            };
            (expr, "nullif", tail)
        }
        [name, Token::Punct('('), Token::Punct(')'), tail @ ..]
            if is_word(Some(name), "current_database") =>
        {
            (WindowBodyExpr::CurrentDatabase, "current_database", tail)
        }
        _ => return None,
    };
    let name = alias_tail(tail)?.unwrap_or(default_name).to_string();
    Some(WindowBodyColumn { expr, name })
}

fn is_column(token: &Token) -> bool {
    crate::sql::lateral_bind::is_column_ref(std::slice::from_ref(token))
}

fn is_word(token: Option<&Token>, word: &str) -> bool {
    matches!(token, Some(Token::Ident(n)) if n.eq_ignore_ascii_case(word))
}

/// 本文へ列を足し、外側で受ける内部名を返す。
fn push_column(body: &mut Vec<Vec<Token>>, tokens: &[Token]) -> Token {
    let name = format!("{COL_PREFIX}{}", body.len());
    body.push(tokens.to_vec());
    Token::Ident(name)
}

/// `name() OVER ([PARTITION BY 列,..] [ORDER BY 列 [向き],..]) [AS 別名]` を、列参照を内部名へ
/// 置き換えた外側の項目と公開名にする。形が違えば `None`。
fn window_item(item: &[Token], body: &mut Vec<Vec<Token>>) -> Option<(Vec<Token>, String)> {
    let [Token::Ident(name), Token::Punct('('), Token::Punct(')'), over, Token::Punct('('), rest @ ..] =
        item
    else {
        return None;
    };
    let function = ["row_number", "rank", "dense_rank"]
        .into_iter()
        .find(|f| name.eq_ignore_ascii_case(f))?;
    if !is_word(Some(over), "OVER") {
        return None;
    }
    let close = rest.iter().position(|t| matches!(t, Token::Punct(')')))?;
    let spec = rest.get(..close)?;
    let tail = rest.get(close.saturating_add(1)..)?;
    let public = alias_tail(tail)?.unwrap_or(function).to_string();
    let mut out: Vec<Token> = item.get(..5)?.to_vec();
    let order_at = spec
        .iter()
        .position(|t| matches!(t, Token::Keyword(Keyword::Order)));
    let (partition, order) = spec.split_at(order_at.unwrap_or(spec.len()));
    if !partition.is_empty() {
        if !is_word(partition.first(), "PARTITION")
            || !matches!(partition.get(1), Some(Token::Keyword(Keyword::By)))
        {
            return None;
        }
        out.extend(partition.get(..2)?.iter().cloned());
        for (i, key) in partition
            .get(2..)?
            .split(|t| matches!(t, Token::Punct(',')))
            .enumerate()
        {
            let [column] = key else { return None };
            if !is_column(column) {
                return None;
            }
            if i > 0 {
                out.push(Token::Punct(','));
            }
            out.push(push_column(body, key));
        }
    }
    if !order.is_empty() {
        if !matches!(order.get(1), Some(Token::Keyword(Keyword::By))) {
            return None;
        }
        out.extend(order.get(..2)?.iter().cloned());
        for (i, key) in order
            .get(2..)?
            .split(|t| matches!(t, Token::Punct(',')))
            .enumerate()
        {
            // 向き指定以外が続く形（フレーム句・式・照合）は対象外にし、外側へ写さない。
            let (column, direction) = parse_order_key(key)?;
            if !is_column(column) {
                return None;
            }
            if i > 0 {
                out.push(Token::Punct(','));
            }
            out.push(push_column(body, std::slice::from_ref(column)));
            out.extend(direction.iter().cloned());
        }
    }
    out.push(Token::Punct(')'));
    out.push(Token::Ident("AS".to_string()));
    out.push(Token::Ident(public.clone()));
    Some((out, public))
}

/// JOIN の本文の射影を、先頭の relation の 1 列へ差し替える。権限の判定は表の単位（どの列を選んでも
/// 同じ）で、行は参照者に見える結合結果のまま変わらない。列を引けない relation は `false`。
pub(super) fn project_one_column(
    body: &mut Statement,
    lookup: &impl TableLookup,
) -> Result<bool, SqlSurfaceError> {
    let Statement::Join(join) = body else {
        return Ok(false);
    };
    let Some(relation) = join.relations.first() else {
        return Ok(false);
    };
    // `id` は固定長の小さい値なので、あれば優先する（結果のバイト予算を使わない）。
    let columns = lookup
        .table_star_columns(relation.table())?
        .unwrap_or_default();
    let Some(column) = columns
        .iter()
        .find(|c| *c == "id")
        .or_else(|| columns.first())
    else {
        return Ok(false);
    };
    join.projection = JoinProjection::Columns(vec![crate::sql::relation::ColumnRef::qualified(
        relation.exposed_name(),
        column.as_str(),
    )]);
    Ok(true)
}

/// 文が対象の形なら [`Statement::BufferedView`]（`origin = JoinWindow`）と出力列の公開名を組む。
/// 対象外は `Ok(None)`。`check` は形の判定を通った本文にだけ呼ぶ。
pub(super) fn try_build(
    tokens: &[Token],
    lookup: &impl TableLookup,
    limits: crate::nesting_limits::NestingLimits,
    check: BodyCheck<'_>,
) -> Result<Option<BuiltSelect>, SqlSurfaceError> {
    if !looks_like_join(tokens) || !tokens_contain_window_over(tokens) {
        return Ok(None);
    }
    let Some(parts) = split_select(tokens) else {
        return Ok(None);
    };
    let Some(view_name) = parts.view_name() else {
        return Ok(None);
    };
    let mut body_columns: Vec<Vec<Token>> = Vec::new();
    let mut aliases: Vec<String> = Vec::new();
    let mut outer_items: Vec<Vec<Token>> = Vec::with_capacity(parts.items.len());
    let mut exprs: Vec<WindowBodyColumn> = Vec::new();
    let mut has_window = false;
    // 出力順の外側の内部名と公開名（窓と式の列は内部名を空にして、`ORDER BY` から参照できなくする）。
    let mut outer_names: Vec<String> = Vec::with_capacity(parts.items.len());
    let mut public_names: Vec<String> = Vec::with_capacity(parts.items.len());
    // `ORDER BY` の同一列の判定に使う本文の列参照（窓と式の項目は `None`）。
    let mut sources: Vec<Option<&Token>> = Vec::with_capacity(parts.items.len());
    for item in &parts.items {
        let column = item.split_first().and_then(|(c, rest)| {
            let alias = alias_tail(rest)?;
            is_column(c).then_some((c, alias))
        });
        match column {
            Some((column, alias)) => {
                let internal = push_column(&mut body_columns, item);
                let Token::Ident(internal_name) = &internal else {
                    return Ok(None);
                };
                outer_names.push(internal_name.clone());
                outer_items.push(vec![internal]);
                sources.push(Some(column));
                public_names.push(match (alias, column) {
                    (Some(a), _) => a.to_string(),
                    (None, Token::Ident(n)) => n.clone(),
                    (None, Token::QualifiedIdent { name, .. }) => name.clone(),
                    _ => return Ok(None),
                });
            }
            None => {
                if let Some((outer, public)) = window_item(item, &mut body_columns) {
                    has_window = true;
                    outer_items.push(outer);
                    public_names.push(public);
                } else if let Some(expr) = expr_item(item, &mut body_columns) {
                    outer_items.push(vec![Token::Ident(format!("{EXPR_PREFIX}{}", exprs.len()))]);
                    public_names.push(expr.name.clone());
                    exprs.push(expr);
                } else {
                    return Ok(None);
                }
                outer_names.push(String::new());
                sources.push(None);
            }
        }
    }
    // 式は窓関数を持つ本文にだけ併せられる。`current_database()` は本文の列を足さないので、項目数の
    // 上限はここでも照らす。
    if !exprs.is_empty() {
        if !has_window {
            return Ok(None);
        }
        if parts.items.len() > MAX_JOIN_SELECT_ITEMS {
            return Err(SqlSurfaceError::payload_too_large(
                "too many JOIN SELECT items",
            ));
        }
    }
    // 窓と式の列を指す `ORDER BY`（別名・序数）は外側が並べ替えられないため対象外。
    let targets_window = parts.order_keys.iter().any(|(key, _)| {
        outer_names
            .iter()
            .zip(&public_names)
            .enumerate()
            .filter(|(_, (internal, _))| internal.is_empty())
            .any(|(i, (_, public))| match key {
                Token::Ident(n) => public.eq_ignore_ascii_case(n),
                Token::Number(n) => n.parse::<usize>().ok() == i.checked_add(1),
                _ => false,
            })
    });
    if targets_window {
        return Ok(None);
    }
    let publics: Vec<&str> = public_names.iter().map(String::as_str).collect();
    let order_tokens = outer_order_by(
        &parts.order_keys,
        &outer_names,
        &publics,
        &sources,
        &mut body_columns,
    )?;
    // 列参照が 1 つも無い形（`row_number() OVER ()` だけ）は本文の射影が空になる。一旦 `*` で束縛し、
    // 束縛後に隠し列 1 つへ差し替える（行数を保つためだけの列で、外側は参照しない）。
    let needs_row_column = body_columns.is_empty();
    if needs_row_column {
        body_columns.push(vec![Token::Punct('*')]);
    }
    aliases.extend((0..body_columns.len()).map(|i| format!("{COL_PREFIX}{i}")));
    let Some((mut body, outer)) = body_and_outer(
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
    if needs_row_column && !project_one_column(&mut body, lookup)? {
        return Ok(None);
    }
    // 式の列は本文の列の後ろへ足されるので、改名の並びも同じ順にする。
    aliases.extend((0..exprs.len()).map(|i| format!("{EXPR_PREFIX}{i}")));
    let statement = Statement::BufferedView(ValidatedBufferedView {
        view_name,
        body: Box::new(body),
        outer,
        column_aliases: aliases,
        array_subqueries: None,
        window_exprs: exprs,
        origin: BufferedOrigin::JoinWindow,
    });
    Ok(Some((statement, public_names)))
}
