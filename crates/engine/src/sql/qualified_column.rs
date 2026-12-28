//! 単一テーブル SELECT 系の修飾列参照（`t.col`）正規化（SQL-44）。
//!
//! `sql::allowlist::validate_select_statement`（トップレベル SELECT・`EXPLAIN`・カーソル・
//! `COPY (SELECT) TO`・サブクエリ内側の再検証）と CTE 主クエリが、構文解析の**前**に
//! [`normalize_single_table_qualifiers`] を 1 回だけ呼ぶ。FROM の公開名（別名があれば別名、無ければ
//! 表名）に一致する [`Token::QualifiedIdent`] を `Token::Ident(name)` へ 1 対 1 で置き換えるため、
//! 修飾あり・なしで AST が同一になり（`ORDER BY` の修飾付き列名の記録を除く）、トークン数も `quoted_null` の添字も保たれる。
//!
//! fail-closed の判断:
//! - 公開名に一致しない修飾子は `42P01`。カタログは照会しない（存在オラクルにしない）。
//! - 外側スコープの公開名に一致する修飾（相関参照）は、内側優先で近い順に照合して予約内部名
//!   （`sql::correlation::outer_ref_placeholder`）へ置き換え、`sql::correlation` が束縛する
//!   （SQL-61）。実行できるのは肯定形の相関 `EXISTS` で、それ以外は束縛後に `42601` で拒否する。
//!   不透明スコープを挟む外側一致と外側表の `t.*` も `42601`。
//! - スキーマ修飾 FROM・JOIN・集合演算・FROM なし・解析不能なスコープは「不透明」として書き換えず、
//!   パーサー判定（`42601` 等）に委ねる。関数名位置・`AS`／`::`／`EXTRACT(` 直後は列参照ではないため書き換えない。
//! - `t.*`（[`Token::QualifiedStar`]）は選択リスト項目の位置（直前 `SELECT`／`,`／`DISTINCT`／`ALL`、
//!   直後 `FROM`／`,`）に限り `Punct('*')` へ置き換える。それ以外の位置は `42601`、不一致の修飾子は `42P01`。
//!
//! 走査は反復処理で、入れ子は `MAX_SUBQUERY_DEPTH` で打ち切る。untrusted 入力経路のため添字アクセスは使わない。

use std::borrow::Cow;

use crate::sql::allowlist::{
    from_clause_starts_join, is_set_operator_ident, probe_from_table_ref,
    set_operator_is_followed_by_branch, SqlSurfaceError, MAX_SUBQUERY_DEPTH,
};
use crate::sql::lexer::{quoted_bool_word_in_leaf_position, Keyword, Token};
use crate::sql::relation::TableRef;

/// `( SELECT ... )` または先頭 `SELECT` 1 つ分の解析スコープ。
struct Scope {
    /// `SELECT` トークンの位置。
    start: usize,
    /// スコープ終端（対応する `)` の位置、無ければ総トークン数）。
    end: usize,
    /// 直近の外側スコープの添字。
    parent: Option<usize>,
    /// 外側スコープの個数（収集時に確定し、祖先走査による O(n^2) を避ける）。
    depth: usize,
    /// 書き換え対象の区間（投影・FROM 参照以降〜終端語の手前）と FROM 参照。
    /// `None` は不透明スコープ（書き換えない）。
    info: Option<ScopeInfo>,
}

struct ScopeInfo {
    from_ref: TableRef,
    proj: (usize, usize),
    tail: (usize, usize),
    /// 内側のスコープで、キー全体が修飾付きの列である位置。正規化せず内側の検証へ引き継ぐ。
    keys: Vec<usize>,
}

/// 修飾列参照を非修飾へ正規化する。修飾が無ければ `Cow::Borrowed`。
pub(crate) fn normalize_single_table_qualifiers(
    tokens: &[Token],
) -> Result<Cow<'_, [Token]>, SqlSurfaceError> {
    if !tokens.iter().any(|t| {
        matches!(
            t,
            Token::QualifiedIdent { .. } | Token::QualifiedStar { .. }
        )
    }) {
        return Ok(Cow::Borrowed(tokens));
    }
    let mut scopes = collect_scopes(tokens);
    for idx in 0..scopes.len() {
        let info = scope_info(tokens, &scopes, idx);
        if let Some(s) = scopes.get_mut(idx) {
            s.info = info;
        }
    }

    // 1 パスで各 QualifiedIdent の最内スコープを求める（開始位置順に並んでいる）。
    let mut out: Option<Vec<Token>> = None;
    let mut active: Vec<usize> = Vec::new();
    let mut next_scope = 0usize;
    for (i, tok) in tokens.iter().enumerate() {
        while let Some(&top) = active.last() {
            if scopes.get(top).is_some_and(|s| s.end <= i) {
                active.pop();
            } else {
                break;
            }
        }
        if scopes.get(next_scope).is_some_and(|s| s.start == i) {
            active.push(next_scope);
            next_scope += 1;
        }
        if let Token::QualifiedStar { qualifier } = tok {
            let Some(&cur) = active.last() else { continue };
            let Some(info) = scopes.get(cur).and_then(|s| s.info.as_ref()) else {
                continue;
            };
            if !in_range(info.proj, i) && !in_range(info.tail, i) {
                continue;
            }
            if !info.from_ref.matches_qualifier(qualifier) {
                return Err(mismatched_qualifier_error(&scopes, cur, qualifier));
            }
            // 置き換え後の `*` が非修飾の文法で選択リスト項目になる位置に限る
            // （それ以外は乗算・`COUNT(*)` 等への再解釈を防ぐため明示拒否）。
            if !in_range(info.proj, i) || !is_select_item_star_position(tokens, i) {
                return Err(SqlSurfaceError::unsupported(
                    "qualified star is only supported as a select list item",
                ));
            }
            let buf = out.get_or_insert_with(|| tokens.to_vec());
            if let Some(slot) = buf.get_mut(i) {
                *slot = Token::Punct('*');
            }
            continue;
        }
        let Token::QualifiedIdent { qualifier, name } = tok else {
            continue;
        };
        let Some(&cur) = active.last() else { continue };
        let Some(info) = scopes.get(cur).and_then(|s| s.info.as_ref()) else {
            continue;
        };
        if !(in_range(info.proj, i) || in_range(info.tail, i)) || is_non_column_position(tokens, i)
        {
            continue;
        }
        // 自スコープの公開名に一致しなければ、祖先スコープへ近い順に照合する（内側優先。
        // Issue #1841・SQL-61）。一致すれば相関参照として予約内部名へ置き換える。
        let own = info.from_ref.matches_qualifier(qualifier);
        let outer_levels_up = if own {
            None
        } else {
            match resolve_outer_levels_up(&scopes, cur, qualifier) {
                Ok(levels_up) => Some(levels_up),
                // `colref_sink` の記録区間でスコープ内のレコード変数名と一致する修飾子は、表の公開名
                // として解決できない場合に限り `rec.field` の変数参照として残す（表の公開名が常に優先。
                // 記録区間が無ければ従来どおりエラー）。解釈は構文解析器の式項（`QualifiedIdent` 腕）が担う。
                // どこにも一致しない（`42P01`）ときだけ。不透明スコープ越しの外側一致などの
                // 他のエラーは従来どおり返す（外側の表の別名を変数へ化けさせない）。
                Err(e)
                    if e.wire_code() == "42P01"
                        && crate::sql::colref_sink::is_scope_var(qualifier) =>
                {
                    continue
                }
                Err(e) => return Err(e),
            }
        };
        // 内側の検証が自分で正規化し、修飾付きで書かれたことを `qualified_order_names` へ控える。
        if own && info.keys.binary_search(&i).is_ok() {
            continue;
        }
        if own || outer_levels_up.is_some() {
            let buf = out.get_or_insert_with(|| tokens.to_vec());
            if let Some(slot) = buf.get_mut(i) {
                // `x.true`／`x.false` は列参照であり真偽リテラルではない。WHERE の述語葉位置では
                // 引用付き相当の `QuotedBoolWord` にして列述語として扱う（PR #2309 指摘）。
                // それ以外の位置（比較右辺・投影・ORDER BY 等）で `Ident("true")` に落とすと
                // 後段が真偽リテラル扱い（`flag = x.true` が定数比較化）するため、fail-closed で
                // 明示拒否する（列比較は未対応）。
                let is_bool_word =
                    name.eq_ignore_ascii_case("true") || name.eq_ignore_ascii_case("false");
                let leaf = is_bool_word
                    && tokens.get(..i).is_some_and(|h| {
                        h.iter()
                            .any(|t| matches!(t, Token::Keyword(Keyword::Where)))
                    })
                    && quoted_bool_word_in_leaf_position(tokens, i);
                // `x.null` も同様に、`COALESCE`／`NULLIF`／`CASE` の引数位置で `Ident("null")` が
                // `Expr::Null` に解釈され列検証を素通りするため、fail-closed で拒否する。
                if name.eq_ignore_ascii_case("null") {
                    return Err(SqlSurfaceError::unsupported(
                        "qualified null column reference is not supported",
                    ));
                }
                // `x.distinct`／`x.not` 等は Ident へ落とすと後段が構文語（DISTINCT 修飾子・
                // NOT 述語等）として再解釈し、列の存在検証なしで受理される（PR #2309 指摘・P1）。
                // 構文語と衝突する名前の修飾列参照は fail-closed で拒否する（引用識別子は対象外）。
                if is_syntax_word(name) || is_contextual_syntax_use(tokens, i, name) {
                    return Err(SqlSurfaceError::unsupported(
                        "qualified column reference named like a SQL keyword is not supported",
                    ));
                }
                if is_bool_word && !leaf {
                    return Err(SqlSurfaceError::unsupported(
                        "qualified boolean-word column reference is only supported as a WHERE predicate",
                    ));
                }
                if let Some(levels_up) = outer_levels_up {
                    // 外側参照は真偽語の列扱い（引用付き相当）を再現できないため拒否する。
                    if is_bool_word {
                        return Err(SqlSurfaceError::unsupported(
                            "qualified boolean-word column reference is only supported as a WHERE predicate",
                        ));
                    }
                    *slot = Token::Ident(crate::sql::correlation::outer_ref_placeholder(
                        levels_up, name,
                    ));
                    continue;
                }
                *slot = if leaf {
                    Token::QuotedBoolWord(name.clone())
                } else if crate::sql::lexer::is_quote_sensitive_keyword(name) {
                    // `t.current_date` は列参照。`Ident` に落とすと式項で値関数
                    // （今日の日付）へ化けるため、引用付き相当の `QuotedNull` を保つ
                    // （SQL-37・Issue #1586。`Parser::new` が位置を記録し列参照として扱う）。
                    Token::QuotedNull(name.clone())
                } else {
                    Token::Ident(name.clone())
                };
            }
            continue;
        }
    }
    Ok(match out {
        Some(v) => Cow::Owned(v),
        None => Cow::Borrowed(tokens),
    })
}

/// 最上位の `ORDER BY`・`DISTINCT ON (...)` のキーに、修飾付きの列だけを書いた名前。
/// 正規化前のトークン列を渡す。
pub(crate) fn qualified_order_names(tokens: &[Token]) -> Vec<String> {
    qualified_key_positions(tokens)
        .into_iter()
        .filter_map(|i| match tokens.get(i) {
            Some(Token::QualifiedIdent { name, .. }) => Some(name.clone()),
            _ => None,
        })
        .collect()
}

/// `SELECT` から始まる `tokens` で、並べ替え・重複排除のキー全体が修飾付きの列 1 つである位置
/// （昇順）。式の中の列（`abs(t.a)`・`t.a + 1`・`t.a COLLATE "C"`）は含めない（裸の同名キーは
/// 出力名を指したまま）。
fn qualified_key_positions(tokens: &[Token]) -> Vec<usize> {
    let distinct_on = crate::sql::distinct::is_distinct_on_head(tokens, 1);
    let mut depth = 0usize;
    let mut in_on = false;
    let mut in_order_by = false;
    // キーの先頭にいる間だけ `Some`（値はキーが開いた括弧の数）。
    let mut key_parens: Option<usize> = None;
    let mut positions = Vec::new();
    for (i, tok) in tokens.iter().enumerate() {
        let parens = key_parens.take();
        match tok {
            Token::Punct('(') => {
                depth = depth.saturating_add(1);
                // `SELECT DISTINCT ON (` の `(`。
                if distinct_on && i == 3 {
                    in_on = true;
                    key_parens = Some(0);
                } else {
                    key_parens = parens.map(|n| n.saturating_add(1));
                }
            }
            Token::Punct(')') => {
                depth = depth.saturating_sub(1);
                in_on &= depth > 0;
            }
            Token::Punct(',') if (in_on && depth == 1) || (in_order_by && depth == 0) => {
                key_parens = Some(0);
            }
            Token::Keyword(Keyword::By)
                if depth == 0
                    && i.checked_sub(1).and_then(|p| tokens.get(p))
                        == Some(&Token::Keyword(Keyword::Order)) =>
            {
                in_order_by = true;
                key_parens = Some(0);
            }
            Token::QualifiedIdent { .. }
                if parens.is_some_and(|n| ends_key(tokens, i.saturating_add(1), n)) =>
            {
                positions.push(i);
            }
            _ => {}
        }
    }
    positions
}

/// `at` から、キーが開いた `parens` 個の括弧を閉じた直後にキーが終わるか。続けてよい語は限定し、
/// それ以外（演算子・`::`・`[`・`COLLATE` 等）は式の一部とみなす。
fn ends_key(tokens: &[Token], at: usize, parens: usize) -> bool {
    let close_end = at.saturating_add(parens);
    let closed = tokens
        .get(at..close_end)
        .is_some_and(|t| t.iter().all(|t| *t == Token::Punct(')')));
    closed
        && match tokens.get(close_end) {
            None | Some(Token::Punct(',' | ';' | ')') | Token::Keyword(Keyword::Limit)) => true,
            Some(Token::Ident(w)) => ["asc", "desc", "nulls", "offset", "fetch", "using", "hint"]
                .iter()
                .any(|k| w.eq_ignore_ascii_case(k)),
            _ => false,
        }
}

/// 最上位の `ORDER BY` 以降で、キー全体ではなく式の中に修飾付きで書かれた列名（`sql::sequence_scan`
/// が採番項目の出力名との重なりを拒否するために使う）。
pub(crate) fn qualified_order_expr_names(tokens: &[Token]) -> Vec<String> {
    let keys = qualified_key_positions(tokens);
    let mut depth = 0usize;
    let mut in_order_by = false;
    let mut names = Vec::new();
    for (i, tok) in tokens.iter().enumerate() {
        match tok {
            Token::Punct('(') => depth = depth.saturating_add(1),
            Token::Punct(')') => depth = depth.saturating_sub(1),
            Token::Keyword(Keyword::Order) if depth == 0 => {
                in_order_by |= matches!(
                    tokens.get(i.wrapping_add(1)),
                    Some(Token::Keyword(Keyword::By))
                );
            }
            Token::QualifiedIdent { name, .. }
                if in_order_by && keys.binary_search(&i).is_err() =>
            {
                names.push(name.clone());
            }
            _ => {}
        }
    }
    names
}

/// 自スコープの公開名に一致しない修飾子を祖先スコープへ近い順に照合し、一致した祖先までの
/// 段数（直近の外側 = 1）を返す。`sql::correlation` の束縛段が同じ段数で外側スコープ連鎖を
/// 引く。一致した祖先の手前に不透明スコープ（JOIN 等）がある場合は連鎖の段数が揃う保証が
/// 無いため従来どおり `42601`、どの祖先にも一致しなければ `42P01`（カタログは照会しない）。
fn resolve_outer_levels_up(
    scopes: &[Scope],
    cur: usize,
    qualifier: &str,
) -> Result<usize, SqlSurfaceError> {
    let mut anc = scopes.get(cur).and_then(|s| s.parent);
    let mut levels_up = 0usize;
    let mut crossed_opaque = false;
    while let Some(a) = anc {
        levels_up = levels_up.saturating_add(1);
        let s = scopes.get(a);
        match s.and_then(|s| s.info.as_ref()) {
            Some(ai) => {
                if ai.from_ref.matches_qualifier(qualifier) {
                    if crossed_opaque {
                        return Err(SqlSurfaceError::unsupported(
                            "correlated column reference to an outer query is not supported",
                        ));
                    }
                    return Ok(levels_up);
                }
            }
            None => crossed_opaque = true,
        }
        anc = s.and_then(|s| s.parent);
    }
    Err(SqlSurfaceError::undefined_table(qualifier.to_string()))
}

/// FROM の公開名に一致しない修飾子のエラー。外側スコープの公開名に一致すれば相関参照
/// （未対応・`42601`）、それ以外は `42P01`（カタログは照会しない）。
fn mismatched_qualifier_error(scopes: &[Scope], cur: usize, qualifier: &str) -> SqlSurfaceError {
    let mut anc = scopes.get(cur).and_then(|s| s.parent);
    while let Some(a) = anc {
        let s = scopes.get(a);
        if let Some(ai) = s.and_then(|s| s.info.as_ref()) {
            if ai.from_ref.matches_qualifier(qualifier) {
                return SqlSurfaceError::unsupported(
                    "correlated column reference to an outer query is not supported",
                );
            }
        }
        anc = s.and_then(|s| s.parent);
    }
    SqlSurfaceError::undefined_table(qualifier.to_string())
}

/// `*` が選択リスト項目の位置か（直前が `SELECT`／`,`／`DISTINCT`／`ALL`、直後が
/// `FROM`／`,`）。`t.*` を `Punct('*')` へ置き換えてよい位置の判定（Issue #1536）。
fn is_select_item_star_position(tokens: &[Token], i: usize) -> bool {
    let prev_ok = match i.checked_sub(1).and_then(|p| tokens.get(p)) {
        Some(Token::Keyword(Keyword::Select)) | Some(Token::Punct(',')) => true,
        Some(Token::Ident(w)) => {
            w.eq_ignore_ascii_case("DISTINCT") || w.eq_ignore_ascii_case("ALL")
        }
        _ => false,
    };
    let next_ok = matches!(
        tokens.get(i.wrapping_add(1)),
        Some(Token::Keyword(Keyword::From)) | Some(Token::Punct(','))
    );
    prev_ok && next_ok
}

/// 直後のトークンにより `DATE '...'`／`TIMESTAMP '...'` の型付きリテラル、または
/// window 句の `PARTITION BY` として再解釈される位置か（PR #2309 指摘・P1）。
/// `x.date` を通常の列参照として使う場合（直後が文字列リテラルでない）は拒否しない。
pub(crate) fn is_contextual_syntax_use(tokens: &[Token], i: usize, name: &str) -> bool {
    let next = tokens.get(i.wrapping_add(1));
    if name.eq_ignore_ascii_case("date") || name.eq_ignore_ascii_case("timestamp") {
        return matches!(next, Some(Token::StringLiteral(_)));
    }
    if name.eq_ignore_ascii_case("partition") {
        return matches!(next, Some(Token::Keyword(Keyword::By)));
    }
    // `ORDER BY ... NULLS FIRST|LAST`（SQL-56・Issue #1791）。`x.nulls FIRST`／`NULLS x.first` を
    // 修飾が外れた後に NULL 位置指定と誤読し、列の検証なしで受理されるのを防ぐ。
    if name.eq_ignore_ascii_case("nulls") {
        // 隣接語は素の `Ident` だけでなく修飾付き（`docs.first`）も対象にする
        // （両語が修飾された `docs.nulls docs.first` が正規化後に NULLS FIRST と誤読されるため）。
        return next
            .and_then(token_word)
            .is_some_and(|w| w.eq_ignore_ascii_case("first") || w.eq_ignore_ascii_case("last"));
    }
    if name.eq_ignore_ascii_case("first") || name.eq_ignore_ascii_case("last") {
        let prev = i.checked_sub(1).and_then(|p| tokens.get(p));
        return prev
            .and_then(token_word)
            .is_some_and(|w| w.eq_ignore_ascii_case("nulls"));
    }
    false
}

/// 識別子語として読めるトークンの語（素の `Ident` と修飾付き `QualifiedIdent` の名前部）。
fn token_word(tok: &Token) -> Option<&str> {
    match tok {
        Token::Ident(w) => Some(w.as_str()),
        Token::QualifiedIdent { name, .. } => Some(name.as_str()),
        _ => None,
    }
}

/// 後段パーサが `Ident` を構文語として消費しうる語か（修飾列名の再解釈防止用）。
pub(crate) fn is_syntax_word(name: &str) -> bool {
    const WORDS: &[&str] = &[
        "distinct",
        "all",
        "not",
        "and",
        "or",
        "is",
        "in",
        "between",
        "like",
        "ilike",
        "as",
        "asc",
        "desc",
        "case",
        "when",
        "then",
        "else",
        "end",
        "group",
        "having",
        "over",
        "using",
        "offset",
        "with",
        "union",
        "intersect",
        "except",
        "join",
        "inner",
        "left",
        "right",
        "full",
        "natural",
        "fetch",
        "for",
        "on",
    ];
    WORDS.iter().any(|w| name.eq_ignore_ascii_case(w))
}

fn in_range(r: (usize, usize), i: usize) -> bool {
    r.0 <= i && i < r.1
}

/// 列参照ではない位置（関数名・型名・別名・`EXTRACT` のフィールド名）。
pub(crate) fn is_non_column_position(tokens: &[Token], i: usize) -> bool {
    if matches!(tokens.get(i.wrapping_add(1)), Some(Token::Punct('('))) {
        return true;
    }
    let prev = i.checked_sub(1).and_then(|p| tokens.get(p));
    match prev {
        Some(Token::Ident(w)) if w.eq_ignore_ascii_case("AS") => true,
        Some(Token::TypeCast) => true,
        Some(Token::Punct('(')) => {
            matches!(
                i.checked_sub(2).and_then(|p| tokens.get(p)),
                Some(Token::Ident(w)) if w.eq_ignore_ascii_case("EXTRACT")
            )
        }
        _ => false,
    }
}

/// スコープ（先頭 `SELECT` と `( SELECT`）を開始位置順に集める。
fn collect_scopes(tokens: &[Token]) -> Vec<Scope> {
    let mut scopes: Vec<Scope> = Vec::new();
    // 括弧フレーム: Some(scope index) はサブクエリ括弧。
    let mut parens: Vec<Option<usize>> = Vec::new();
    let mut scope_stack: Vec<usize> = Vec::new();
    if matches!(tokens.first(), Some(Token::Keyword(Keyword::Select))) {
        scopes.push(Scope {
            start: 0,
            end: tokens.len(),
            parent: None,
            depth: 0,
            info: None,
        });
        scope_stack.push(0);
    }
    for (i, tok) in tokens.iter().enumerate() {
        match tok {
            Token::Punct('(') => {
                if matches!(
                    tokens.get(i.wrapping_add(1)),
                    Some(Token::Keyword(Keyword::Select))
                ) {
                    let idx = scopes.len();
                    scopes.push(Scope {
                        start: i + 1,
                        end: tokens.len(),
                        parent: scope_stack.last().copied(),
                        depth: scope_stack.len(),
                        info: None,
                    });
                    scope_stack.push(idx);
                    parens.push(Some(idx));
                } else {
                    parens.push(None);
                }
            }
            Token::Punct(')') => {
                if let Some(Some(idx)) = parens.pop() {
                    if let Some(s) = scopes.get_mut(idx) {
                        s.end = i;
                    }
                    scope_stack.pop();
                }
            }
            _ => {}
        }
    }
    scopes
}

/// スコープの FROM 参照と書き換え区間を求める。不透明なら `None`。
fn scope_info(tokens: &[Token], scopes: &[Scope], idx: usize) -> Option<ScopeInfo> {
    let scope = scopes.get(idx)?;
    if scope.depth > MAX_SUBQUERY_DEPTH {
        return None;
    }
    let (start, end) = (scope.start, scope.end);
    let body = tokens.get(..end)?;
    // 括弧深さ 0 の最初の FROM と、集合演算子の有無。
    let mut depth = 0usize;
    let mut from_idx = None;
    for i in start..end {
        match body.get(i)? {
            Token::Punct('(') => depth += 1,
            Token::Punct(')') => depth = depth.checked_sub(1)?,
            Token::Keyword(Keyword::From) if depth == 0 && from_idx.is_none() => {
                from_idx = Some(i);
            }
            Token::Ident(w)
                if depth == 0
                    && is_set_operator_ident(w)
                    && set_operator_is_followed_by_branch(body, i) =>
            {
                return None;
            }
            _ => {}
        }
    }
    let from_idx = from_idx?;
    if from_clause_starts_join(body, from_idx + 1) {
        return None;
    }
    let probe_end = end.min(from_idx + 5);
    let (from_ref, consumed) = probe_from_table_ref(tokens.get(from_idx + 1..probe_end)?)?;
    let tail_start = from_idx + 1 + consumed;
    // FROM 参照の直後が単一テーブル SELECT の後続句（または終端）でなければ不透明
    // （カンマ結合・`OUTER JOIN` 等の未知の結合形で、別名と誤読した名前により
    // 従来の `42601` が `42P01` に化けるのを防ぐ。fail-closed）。
    let follows_ok = match body.get(tail_start) {
        None => true,
        Some(Token::Punct(';')) | Some(Token::Punct(')')) => true,
        Some(Token::Keyword(Keyword::Where | Keyword::Order | Keyword::Limit)) => true,
        Some(Token::Ident(w)) => ["GROUP", "HAVING", "OFFSET", "USING", "HINT"]
            .iter()
            .any(|k| w.eq_ignore_ascii_case(k)),
        _ => false,
    };
    if !follows_ok {
        return None;
    }
    // 終端語（LIMIT・`;`・USING PLAN/MODE・HINT ORDER）の手前まで。
    let mut depth = 0usize;
    let mut tail_end = end;
    for i in tail_start..end {
        match body.get(i)? {
            Token::Punct('(') => depth += 1,
            Token::Punct(')') => match depth.checked_sub(1) {
                Some(d) => depth = d,
                None => {
                    tail_end = i;
                    break;
                }
            },
            Token::Keyword(Keyword::Limit) | Token::Punct(';') if depth == 0 => {
                tail_end = i;
                break;
            }
            Token::Ident(w) if depth == 0 => {
                let next = body.get(i + 1);
                let stop = (w.eq_ignore_ascii_case("USING")
                    && matches!(next, Some(Token::Ident(n))
                        if n.eq_ignore_ascii_case("PLAN") || n.eq_ignore_ascii_case("MODE")))
                    || (w.eq_ignore_ascii_case("HINT")
                        && matches!(next, Some(Token::Keyword(Keyword::Order))));
                if stop {
                    tail_end = i;
                    break;
                }
            }
            _ => {}
        }
    }
    Some(ScopeInfo {
        from_ref,
        proj: (start + 1, from_idx),
        tail: (tail_start, tail_end),
        // 最上位のスコープは呼び出し側が正規化前のトークン列から控えるため、引き継がない。
        keys: match scope.parent {
            Some(_) => qualified_key_positions(body.get(start..)?)
                .into_iter()
                .map(|i| i.saturating_add(start))
                .collect(),
            None => Vec::new(),
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sql::lexer::tokenize;

    fn norm(sql: &str) -> Result<Vec<Token>, SqlSurfaceError> {
        let toks = tokenize(sql).expect("lex");
        normalize_single_table_qualifiers(&toks).map(|c| c.into_owned())
    }

    fn code(sql: &str) -> &'static str {
        match norm(sql) {
            Ok(_) => "ok",
            Err(SqlSurfaceError::UndefinedTable { .. }) => "42P01",
            Err(SqlSurfaceError::UnsupportedSyntax { .. }) => "42601",
            Err(_) => "other",
        }
    }

    fn has_qualified(sql: &str) -> bool {
        norm(sql).expect("normalize").iter().any(|t| {
            matches!(
                t,
                Token::QualifiedIdent { .. } | Token::QualifiedStar { .. }
            )
        })
    }

    #[test]
    fn borrowed_when_no_qualifier() {
        let toks = tokenize("SELECT id FROM docs LIMIT 1").expect("lex");
        assert!(matches!(
            normalize_single_table_qualifiers(&toks),
            Ok(Cow::Borrowed(_))
        ));
    }

    #[test]
    fn rewrites_matching_qualifier_one_to_one() {
        let q = tokenize("SELECT x.id FROM docs AS x WHERE x.lang = 'en' ORDER BY x.id LIMIT 3")
            .expect("lex");
        let n = normalize_single_table_qualifiers(&q).expect("ok");
        let p = tokenize("SELECT id FROM docs AS x WHERE lang = 'en' ORDER BY id LIMIT 3")
            .expect("lex");
        assert_eq!(n.as_ref(), p.as_slice());
    }

    #[test]
    fn mismatch_is_undefined_table_and_original_name_hidden_by_alias() {
        assert_eq!(code("SELECT docs.id FROM docs AS x LIMIT 1"), "42P01");
        assert_eq!(code("SELECT id FROM docs ORDER BY zzz.id LIMIT 1"), "42P01");
    }

    #[test]
    fn outer_qualifier_inside_subquery_becomes_placeholder_inner_wins() {
        // 外側表での修飾は予約内部名へ置き換わる（束縛は sql::correlation）。
        assert_eq!(
            code("SELECT id FROM docs WHERE lang IN (SELECT lang FROM langs WHERE docs.id = 1) LIMIT 1"),
            "ok"
        );
        assert_eq!(
            code("SELECT id FROM docs WHERE lang IN (SELECT lang FROM langs WHERE zzz.id = 1) LIMIT 1"),
            "42P01"
        );
        assert_eq!(
            code("SELECT id FROM docs WHERE lang IN (SELECT lang FROM langs WHERE langs.id = 1) LIMIT 1"),
            "ok"
        );
        // 内側と外側が同名なら内側を優先する。
        assert_eq!(
            code("SELECT id FROM docs WHERE lang IN (SELECT lang FROM docs WHERE docs.id = 1) LIMIT 1"),
            "ok"
        );
    }

    fn placeholders(sql: &str) -> Vec<String> {
        norm(sql)
            .expect("normalize")
            .iter()
            .filter_map(|t| match t {
                Token::Ident(s)
                    if crate::sql::correlation::parse_outer_ref_placeholder(s).is_some() =>
                {
                    Some(s.clone())
                }
                _ => None,
            })
            .collect()
    }

    #[test]
    fn outer_levels_up_counts_ancestors_nearest_first() {
        use crate::sql::correlation::outer_ref_placeholder as ph;
        assert_eq!(
            placeholders(
                "SELECT id FROM docs a WHERE EXISTS (SELECT id FROM langs b WHERE b.id = a.id) LIMIT 1"
            ),
            vec![ph(1, "id")]
        );
        assert_eq!(
            placeholders(
                "SELECT id FROM docs a WHERE EXISTS (SELECT id FROM langs b WHERE EXISTS \
                 (SELECT id FROM t c WHERE c.id = a.lang AND c.id = b.id) LIMIT 1) LIMIT 1"
            ),
            vec![ph(2, "lang"), ph(1, "id")]
        );
    }

    #[test]
    fn outer_qualified_star_and_opaque_ancestor_stay_unsupported() {
        assert_eq!(
            code("SELECT id FROM docs a WHERE EXISTS (SELECT a.* FROM langs b LIMIT 1) LIMIT 1"),
            "42601"
        );
        assert_eq!(
            code(
                "SELECT id FROM docs a WHERE EXISTS (SELECT b.id FROM langs b JOIN t j ON b.id = j.id \
                 WHERE EXISTS (SELECT id FROM t c WHERE c.id = a.id) LIMIT 1) LIMIT 1"
            ),
            "42601"
        );
    }

    #[test]
    fn non_column_positions_are_left_alone() {
        assert!(has_qualified("SELECT x.lower(lang) FROM docs x LIMIT 1"));
        assert!(has_qualified("SELECT id AS x.y FROM docs x LIMIT 1"));
        assert!(has_qualified(
            "SELECT id FROM docs x WHERE a::x.y = 1 LIMIT 1"
        ));
    }

    #[test]
    fn opaque_scopes_are_not_rewritten() {
        // スキーマ修飾 FROM・JOIN は従来のパーサー判定に委ねる。
        assert!(has_qualified("SELECT x.id FROM s.docs LIMIT 1"));
        assert!(has_qualified(
            "SELECT x.id FROM docs x JOIN langs y ON x.id = y.id LIMIT 1"
        ));
        assert!(has_qualified("SELECT x.id FROM docs x, langs y LIMIT 1"));
        assert!(has_qualified(
            "SELECT * FROM docs OUTER JOIN langs ON docs.id = langs.id LIMIT 1"
        ));
    }

    #[test]
    fn bool_word_columns_stay_columns_in_where_leaf() {
        for w in ["true", "false"] {
            let toks =
                tokenize(&format!("SELECT id FROM docs x WHERE x.{w} LIMIT 1")).expect("lex");
            let n = normalize_single_table_qualifiers(&toks).expect("ok");
            assert!(
                n.iter()
                    .any(|t| matches!(t, Token::QuotedBoolWord(s) if s == w)),
                "{w}"
            );
        }
        // 葉以外（比較右辺・投影・ORDER BY）は誤解釈を避けるため拒否する。
        for sql in [
            "SELECT id FROM docs x WHERE flag = x.true LIMIT 10",
            "SELECT id FROM docs x WHERE flag = x.false LIMIT 10",
            "SELECT x.true FROM docs x LIMIT 1",
            "SELECT id FROM docs x ORDER BY x.false LIMIT 1",
        ] {
            let toks = tokenize(sql).expect("lex");
            assert!(normalize_single_table_qualifiers(&toks).is_err(), "{sql}");
        }
    }

    #[test]
    fn qualified_syntax_word_columns_are_rejected() {
        for sql in [
            "SELECT x.distinct id FROM docs x LIMIT 10",
            "SELECT id FROM docs x WHERE x.not TRUE LIMIT 10",
            "SELECT id FROM docs x WHERE x.not = 1 LIMIT 10",
            "SELECT x.all FROM docs x LIMIT 10",
        ] {
            let toks = tokenize(sql).expect("lex");
            assert!(normalize_single_table_qualifiers(&toks).is_err(), "{sql}");
        }
    }

    #[test]
    fn qualified_contextual_syntax_columns_are_rejected_only_in_syntax_position() {
        for sql in [
            "SELECT COALESCE(x.date '2026-01-01', DATE '2026-01-02') FROM docs x LIMIT 10",
            "SELECT COALESCE(x.timestamp '2026-01-01', 1) FROM docs x LIMIT 10",
            "SELECT ROW_NUMBER() OVER (x.partition BY x.lang) FROM docs x LIMIT 10",
        ] {
            let toks = tokenize(sql).expect("lex");
            assert!(normalize_single_table_qualifiers(&toks).is_err(), "{sql}");
        }
        // 通常の列参照としての x.date／x.partition は受理する。
        for sql in [
            "SELECT x.date FROM docs x WHERE x.date = 1 LIMIT 10",
            "SELECT x.partition FROM docs x ORDER BY x.partition LIMIT 10",
        ] {
            let toks = tokenize(sql).expect("lex");
            assert!(normalize_single_table_qualifiers(&toks).is_ok(), "{sql}");
        }
    }

    #[test]
    fn qualified_null_column_is_rejected() {
        for sql in [
            "SELECT COALESCE(x.null, 1) FROM docs x LIMIT 10",
            "SELECT id FROM docs x WHERE x.null = 1 LIMIT 10",
        ] {
            let toks = tokenize(sql).expect("lex");
            assert!(normalize_single_table_qualifiers(&toks).is_err(), "{sql}");
        }
    }

    #[test]
    fn deep_nesting_does_not_walk_ancestors() {
        let n = MAX_SUBQUERY_DEPTH + 50;
        let sql = format!(
            "{}SELECT x.id FROM docs x{} LIMIT 1",
            "SELECT id FROM docs WHERE id IN (".repeat(n),
            ")".repeat(n)
        );
        let toks = tokenize(&sql).expect("lex");
        let _ = normalize_single_table_qualifiers(&toks);
    }

    #[test]
    fn set_operator_words_as_names_do_not_make_scope_opaque() {
        for w in ["union", "intersect", "except"] {
            assert_eq!(code(&format!("SELECT x.id FROM {w} x LIMIT 10")), "ok");
            assert_eq!(
                code(&format!("SELECT x.id FROM docs x WHERE {w} = 1 LIMIT 10")),
                "ok"
            );
            assert!(!has_qualified(&format!(
                "SELECT x.id FROM docs x WHERE {w} = 1 LIMIT 10"
            )));
        }
        assert!(has_qualified(
            "SELECT x.id FROM docs x UNION SELECT id FROM docs LIMIT 1"
        ));
    }

    #[test]
    fn tokens_after_limit_are_not_rewritten() {
        assert!(has_qualified("SELECT id FROM docs x LIMIT 1 OFFSET x.y"));
    }

    #[test]
    fn qualified_star_rewrites_to_plain_star() {
        for (q, p) in [
            (
                "SELECT x.* FROM docs x LIMIT 1",
                "SELECT * FROM docs x LIMIT 1",
            ),
            (
                "SELECT docs.* FROM docs LIMIT 1",
                "SELECT * FROM docs LIMIT 1",
            ),
            (
                "SELECT DISTINCT x.* FROM docs x",
                "SELECT DISTINCT * FROM docs x",
            ),
        ] {
            assert_eq!(norm(q).expect("ok"), tokenize(p).expect("lex"), "{q}");
        }
    }

    #[test]
    fn qualified_star_mismatch_and_bad_positions() {
        assert_eq!(code("SELECT zzz.* FROM docs LIMIT 1"), "42P01");
        assert_eq!(code("SELECT docs.* FROM docs x LIMIT 1"), "42P01");
        assert_eq!(code("SELECT x.* FROM docs x WHERE x.* = 1"), "42601");
        assert_eq!(code("SELECT x.id FROM docs x ORDER BY x.*"), "42601");
        assert_eq!(code("SELECT COUNT(x.*) FROM docs x"), "42601");
        assert_eq!(code("SELECT x.* + 1 FROM docs x"), "42601");
        assert_eq!(
            code("SELECT id FROM docs x WHERE id IN (SELECT x.* FROM docs y)"),
            "42601"
        );
    }

    #[test]
    fn qualified_star_left_in_opaque_scopes() {
        assert!(has_qualified(
            "SELECT x.* FROM docs x JOIN langs y ON x.id = y.id LIMIT 1"
        ));
        assert!(has_qualified(
            "SELECT x.* FROM docs x UNION SELECT * FROM docs"
        ));
        assert!(has_qualified("SELECT x.* FROM docs x, langs y"));
        assert!(has_qualified("SELECT id FROM docs x LIMIT 1 OFFSET x.*"));
    }
}
