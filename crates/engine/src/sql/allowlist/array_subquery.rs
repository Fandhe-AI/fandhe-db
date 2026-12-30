//! 選択リストの相関 `ARRAY(SELECT ... FROM unnest(...) WITH ORDINALITY ...)` の形の判定と組み立て
//! （SQL-62・SQL-67 のポインタ。評価は `sql::array_subquery`）。Django の制約の内省が使う形だけを受ける。
//!
//! ```text
//! ARRAY(SELECT <列> FROM unnest(<外側>.<配列列>) WITH ORDINALITY [AS] u(v, n)
//!       [[INNER] JOIN <表> [AS] t ON u.v = t.<キー> WHERE t.<列> = <外側>.<列>]
//!       ORDER BY u.n [ASC])
//! ```
//!
//! 外側は列参照と `ARRAY` の項目だけの `SELECT`（単一表か JOIN。`WHERE`・`ORDER BY` を併用できる）。
//! 呼び出し元はセッション最上位の入口だけ。形に合わなければ `Ok(None)` を返し、従来の固定の
//! `0A000`（`ARRAY(subquery) is not supported`）などの応答を保つ。
//!
//! テナント境界: 外側の本文と内側の走査は、通常の `SELECT` のトークン列を組んで同じ許可リストに通す。
//! 読み取り権限は元の文のトークン列の relation すべてに、RLS はそれぞれの走査に掛かる。

use super::select_srf::{alias_tail, body_and_outer, outer_order_by, split_select, COL_PREFIX};
use super::*;
use crate::sql::array_subquery::{ArrayLookup, ArrayOutput, ArraySubquery, ArraySubqueryPlan};

/// 1 文が持てる `ARRAY` の項目数（項目ごとに内側の走査が 1 回走るため抑える）。
const MAX_ARRAY_ITEMS: usize = 8;

/// PostgreSQL 17 が引用符なしでは列名にしない語（`RESERVED_KEYWORD` と `TYPE_FUNC_NAME_KEYWORD`）。
/// 値の式か構文エラーになる語を、同名の列として読まないために使う。
const PG_RESERVED_WORDS: &[&str] = &[
    "all",
    "analyse",
    "analyze",
    "and",
    "any",
    "array",
    "as",
    "asc",
    "asymmetric",
    "authorization",
    "binary",
    "both",
    "case",
    "cast",
    "check",
    "collate",
    "collation",
    "column",
    "concurrently",
    "constraint",
    "create",
    "cross",
    "current_catalog",
    "current_date",
    "current_role",
    "current_schema",
    "current_time",
    "current_timestamp",
    "current_user",
    "default",
    "deferrable",
    "desc",
    "distinct",
    "do",
    "else",
    "end",
    "except",
    "false",
    "fetch",
    "for",
    "foreign",
    "freeze",
    "from",
    "full",
    "grant",
    "group",
    "having",
    "ilike",
    "in",
    "initially",
    "inner",
    "intersect",
    "into",
    "is",
    "isnull",
    "join",
    "lateral",
    "leading",
    "left",
    "like",
    "limit",
    "localtime",
    "localtimestamp",
    "natural",
    "not",
    "notnull",
    "null",
    "offset",
    "on",
    "only",
    "or",
    "order",
    "outer",
    "overlaps",
    "placing",
    "primary",
    "references",
    "returning",
    "right",
    "select",
    "session_user",
    "similar",
    "some",
    "symmetric",
    "system_user",
    "table",
    "tablesample",
    "then",
    "to",
    "trailing",
    "true",
    "union",
    "unique",
    "user",
    "using",
    "variadic",
    "verbose",
    "when",
    "where",
    "window",
    "with",
];

/// 引用符なしで書かれた名前を列名にできるか。
// tracked: #4651
pub(super) fn is_column_name(name: &str) -> bool {
    !PG_RESERVED_WORDS.iter().any(|w| same(name, w))
}

/// 非修飾の列名。引用付きの `"true"`・`"false"`・`"null"` は字句解析が [`Token::QuotedNull`] で
/// 印を残すので列名のまま受け、同じ綴りの裸の語とほかの予約語は受けない。予約語のうちこの 3 語以外は
/// 引用の有無を区別できないため、引用付きでも受けない。
fn bare_column(token: &Token) -> Option<&str> {
    match token {
        Token::Ident(n) if is_column_name(n) => Some(n),
        Token::QuotedNull(n) if ["true", "false", "null"].iter().any(|w| same(n, w)) => Some(n),
        _ => None,
    }
}

/// 修飾つきの列参照。
#[derive(Clone, Copy)]
struct Qualified<'a> {
    token: &'a Token,
    qualifier: &'a str,
    name: &'a str,
}

fn qualified(token: &Token) -> Option<Qualified<'_>> {
    match token {
        Token::QualifiedIdent { qualifier, name } if is_column_name(name) => Some(Qualified {
            token,
            qualifier,
            name,
        }),
        _ => None,
    }
}

fn same(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

/// 内側の `SELECT` を先頭から読むカーソル。
struct Cursor<'a> {
    tokens: &'a [Token],
    at: usize,
}

impl<'a> Cursor<'a> {
    fn next(&mut self) -> Option<&'a Token> {
        let token = self.tokens.get(self.at)?;
        self.at = self.at.saturating_add(1);
        Some(token)
    }

    fn eat(&mut self, expected: &Token) -> Option<()> {
        (self.next()? == expected).then_some(())
    }

    fn punct(&mut self, c: char) -> Option<()> {
        self.eat(&Token::Punct(c))
    }

    fn ident(&mut self) -> Option<&'a str> {
        match self.next()? {
            Token::Ident(n) => Some(n),
            _ => None,
        }
    }

    fn eat_word(&mut self, word: &str) -> bool {
        let hit = matches!(self.tokens.get(self.at), Some(Token::Ident(n)) if n.eq_ignore_ascii_case(word));
        if hit {
            self.at = self.at.saturating_add(1);
        }
        hit
    }

    fn word(&mut self, word: &str) -> Option<()> {
        self.eat_word(word).then_some(())
    }

    fn column(&mut self) -> Option<&'a Token> {
        self.next()
            .filter(|t| matches!(t, Token::QualifiedIdent { .. }) || bare_column(t).is_some())
    }
}

/// 内側の結合。
struct Lookup<'a> {
    table: &'a Token,
    key: &'a str,
    filter: &'a str,
    selected: &'a str,
    outer: Qualified<'a>,
}

/// 内側の `SELECT` の解析結果。
struct Inner<'a> {
    array: Qualified<'a>,
    lookup: Option<Lookup<'a>>,
}

/// `tokens` は `SELECT` の直後から閉じ括弧の直前まで。
fn parse_inner(tokens: &[Token]) -> Option<Inner<'_>> {
    let mut c = Cursor { tokens, at: 0 };
    let selected = c.column()?;
    c.eat(&Token::Keyword(Keyword::From))?;
    c.word("unnest")?;
    c.punct('(')?;
    let array = qualified(c.next()?)?;
    c.punct(')')?;
    c.word("WITH")?;
    c.word("ORDINALITY")?;
    c.eat_word("AS");
    let unnest = c.ident()?;
    c.punct('(')?;
    let value = c.ident()?;
    c.punct(',')?;
    let ordinal = c.ident()?;
    c.punct(')')?;
    if same(value, ordinal) || same(array.qualifier, unnest) {
        return None;
    }

    let inner_join = c.eat_word("INNER");
    let lookup = if c.eat_word("JOIN") {
        let table = c
            .next()
            .filter(|t| matches!(t, Token::Ident(_) | Token::QualifiedIdent { .. }))?;
        let table_name = match table {
            Token::Ident(n) => n,
            Token::QualifiedIdent { name, .. } => name,
            _ => return None,
        };
        c.eat_word("AS");
        let alias = c.ident()?;
        c.word("ON")?;
        let left = qualified(c.next()?)?;
        c.punct('=')?;
        let key = qualified(c.next()?)?;
        c.eat(&Token::Keyword(Keyword::Where))?;
        let filter = qualified(c.next()?)?;
        c.punct('=')?;
        let outer = qualified(c.next()?)?;
        // 外側の参照の修飾が内側の名前と重なると、内側が優先して解決される。そうした形は受けない。
        let shadowed = [outer.qualifier, array.qualifier]
            .iter()
            .any(|q| same(q, alias) || same(q, table_name) || same(q, unnest));
        if shadowed
            || same(alias, unnest)
            || !same(left.qualifier, unnest)
            || !same(left.name, value)
            || !same(key.qualifier, alias)
            || !same(filter.qualifier, alias)
        {
            return None;
        }
        let selected = match selected {
            Token::QualifiedIdent { qualifier, name }
                if same(qualifier, alias) && is_column_name(name) =>
            {
                name
            }
            token => bare_column(token).filter(|n| !same(n, value) && !same(n, ordinal))?,
        };
        Some(Lookup {
            table,
            key: key.name,
            filter: filter.name,
            selected,
            outer,
        })
    } else {
        let selects_value = match selected {
            Token::QualifiedIdent { qualifier, name } => {
                same(qualifier, unnest) && same(name, value) && is_column_name(name)
            }
            token => bare_column(token).is_some_and(|n| same(n, value)),
        };
        if inner_join || !selects_value {
            return None;
        }
        None
    };

    c.eat(&Token::Keyword(Keyword::Order))?;
    c.eat(&Token::Keyword(Keyword::By))?;
    let ordered_by_ordinal = match c.next()? {
        Token::QualifiedIdent { qualifier, name } => {
            same(qualifier, unnest) && same(name, ordinal) && is_column_name(name)
        }
        // 非修飾の名前は内側の表の列と曖昧になりうるため、結合の無い形だけで受ける。
        token => lookup.is_none() && bare_column(token).is_some_and(|n| same(n, ordinal)),
    };
    c.eat_word("ASC");
    (ordered_by_ordinal && c.at == tokens.len()).then_some(Inner { array, lookup })
}

/// 選択リストの 1 項目。
enum Item<'a> {
    Column {
        column: &'a Token,
        alias: Option<&'a str>,
    },
    Array {
        inner: Inner<'a>,
        alias: Option<&'a str>,
    },
}

fn parse_item(item: &[Token]) -> Option<Item<'_>> {
    let (head, rest) = item.split_first()?;
    if matches!(head, Token::Ident(n) if n.eq_ignore_ascii_case("ARRAY"))
        && matches!(rest.first(), Some(Token::Punct('(')))
    {
        if !matches!(rest.get(1), Some(Token::Keyword(Keyword::Select))) {
            return None;
        }
        // `(` に対応する `)`。
        let mut depth = 0usize;
        let close = rest.iter().position(|t| match t {
            Token::Punct('(') => {
                depth = depth.saturating_add(1);
                false
            }
            Token::Punct(')') => {
                depth = depth.saturating_sub(1);
                depth == 0
            }
            _ => false,
        })?;
        return Some(Item::Array {
            inner: parse_inner(rest.get(2..close)?)?,
            alias: alias_tail(rest.get(close.saturating_add(1)..)?)?,
        });
    }
    crate::sql::lateral_bind::is_column_ref(std::slice::from_ref(head)).then_some(Item::Column {
        column: head,
        alias: alias_tail(rest)?,
    })
}

fn column_name(token: &Token) -> &str {
    match token {
        Token::Ident(n) => n,
        Token::QualifiedIdent { name, .. } => name,
        _ => "",
    }
}

/// 文が対象の形なら [`Statement::BufferedView`]（`origin = ArraySubquery`）を組む。
pub(super) fn try_build(
    tokens: &[Token],
    lookup: &impl TableLookup,
    limits: crate::nesting_limits::NestingLimits,
) -> Result<Option<Statement>, SqlSurfaceError> {
    let Some(parts) = split_select(tokens) else {
        return Ok(None);
    };
    if !parts.slice.is_empty() {
        return Ok(None);
    }
    let Some(items) = parts
        .items
        .iter()
        .map(|i| parse_item(i))
        .collect::<Option<Vec<_>>>()
    else {
        return Ok(None);
    };
    let arrays = items
        .iter()
        .filter(|i| matches!(i, Item::Array { .. }))
        .count();
    if arrays == 0 || arrays > MAX_ARRAY_ITEMS {
        return Ok(None);
    }
    let Some(view_name) = parts.view_name() else {
        return Ok(None);
    };

    let mut body_columns: Vec<Vec<Token>> = Vec::new();
    let mut plan_items = Vec::with_capacity(arrays);
    let mut outer_names = Vec::with_capacity(items.len());
    let mut outputs = Vec::with_capacity(items.len());
    let mut public_names: Vec<&str> = Vec::with_capacity(items.len());
    let mut sources: Vec<Option<&Token>> = Vec::with_capacity(items.len());
    for item in &items {
        match item {
            Item::Column { column, alias } => {
                outer_names.push(format!("{COL_PREFIX}{}", body_columns.len()));
                outputs.push(ArrayOutput::Column {
                    index: body_columns.len(),
                    alias: alias.map(str::to_string),
                });
                body_columns.push(vec![(*column).clone()]);
                public_names.push(alias.unwrap_or_else(|| column_name(column)));
                sources.push(Some(column));
            }
            Item::Array { inner, alias } => {
                let array_col = body_columns.len();
                body_columns.push(vec![inner.array.token.clone()]);
                let array_lookup = match &inner.lookup {
                    None => None,
                    Some(l) => {
                        let body = [
                            Token::Keyword(Keyword::Select),
                            Token::Ident(l.selected.to_string()),
                            Token::Punct(','),
                            Token::Ident(l.key.to_string()),
                            Token::Punct(','),
                            Token::Ident(l.filter.to_string()),
                            Token::Keyword(Keyword::From),
                            l.table.clone(),
                        ];
                        let body = validate_sql_tokens_impl(
                            &body,
                            lookup,
                            Some(0),
                            limits,
                            CteEvaluation::InlineOnly,
                        )?;
                        if !matches!(body, Statement::Scan(_)) {
                            return Ok(None);
                        }
                        let outer_col = body_columns.len();
                        body_columns.push(vec![l.outer.token.clone()]);
                        Some(ArrayLookup {
                            body: Box::new(body),
                            outer_col,
                        })
                    }
                };
                outer_names.push(ArraySubqueryPlan::value_name(plan_items.len()));
                plan_items.push(ArraySubquery {
                    array_col,
                    lookup: array_lookup,
                });
                let name = alias.unwrap_or("array");
                outputs.push(ArrayOutput::Array(name.to_string()));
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
    // `ORDER BY` の行き先が配列の項目なら受けない。本文の列を指すものは型を後で検査する。
    let mut order_sources = Vec::new();
    for token in &order_tokens {
        let Token::Ident(target) = token else {
            continue;
        };
        if (0..plan_items.len()).any(|k| ArraySubqueryPlan::value_name(k) == *target) {
            return Ok(None);
        }
        let index = target
            .strip_prefix(COL_PREFIX)
            .and_then(|i| i.parse::<usize>().ok());
        if let Some(index) = index {
            let name = body_columns
                .get(index)
                .and_then(|c| c.first())
                .map_or("", column_name);
            order_sources.push((index, name.to_string()));
        }
    }
    let input_names: Vec<String> = (0..body_columns.len())
        .map(|i| format!("{COL_PREFIX}{i}"))
        .collect();
    let outer_items = outer_names
        .into_iter()
        .map(|n| vec![Token::Ident(n)])
        .collect();
    let Some((body, outer)) = body_and_outer(
        &body_columns,
        parts.from,
        lookup,
        limits,
        outer_items,
        &view_name,
        order_tokens,
        &[],
        &|_| Ok(()),
    )?
    else {
        return Ok(None);
    };
    if matches!(&body, Statement::Join(join) if join.cte_inputs.is_some()) {
        return Ok(None);
    }
    Ok(Some(Statement::BufferedView(ValidatedBufferedView {
        view_name,
        body: Box::new(body),
        outer,
        column_aliases: Vec::new(),
        origin: BufferedOrigin::ArraySubquery,
        array_subqueries: Some(Box::new(ArraySubqueryPlan {
            input_names,
            items: plan_items,
            outputs,
            order_sources,
        })),
        window_exprs: Vec::new(),
    })))
}
