//! WHERE の行値比較 `(e1, ..., en) <op> (f1, ..., fn)` の評価（SQL-9。Issue #3256）。
//!
//! - 構文段（`sql::allowlist`）が生成した [`WherePredicate::RowCompare`] を、束縛段
//!   （`sql::parser::bind_where_predicates_recursive`）の入口で既存の述語木（`Expression(Expr::Binary)`
//!   の葉・`Or`・連言）へ展開する。以降は通常の比較と同じ束縛・評価経路を通り、第 2 の評価器は作らない
//!   （成分の型照合・NUMERIC の宣言的レーンへの書き換えも通常の比較と一致。`sql::where_tree` の契約を維持）。
//! - 文字列の組み立ても再解析もしない（AST の複製のみ）。
//! - 拡張クエリの成分 `$n` は Bind 後の実値（検証済みリテラル 1 トークン）で同じ展開を通る。Parse・
//!   Describe は相手列の型で有効な型付きダミー（`sql::params::row_compare_dummy_token`）で検証し、
//!   展開で生成した葉は実リテラルとして検証される（序数の機構には触れない）。
//!
//! 展開規則（Kleene 三値論理で厳密に同値。`s` は厳密側の演算子、`t` は元の演算子）:
//! - `=`: 成分ごとの `=` の連言。
//! - `<>`: 上の連言の否定（`where_negation::negate_conjunction`。成分ごとの `<>` の `OR`）。
//! - 辞書式（`<`・`<=`・`>`・`>=`）: 成分列を前半 A・後半 B に二分し `R_t(AB) = R_s(A) OR (EQ(A) AND R_t(B))`
//!   を再帰する。A に決定成分があれば、非 NULL なら `R_s(A)` がそのまま結果で、NULL なら結果は NULL。A が
//!   全部等しければ `R_t(B)` になる。均衡分割のため `Or` の入れ子は高々 ⌈log2 n⌉、比較数は
//!   n + (n/2)·log2 n で、既存の式ノード予算（`54000`）と群の深さ上限の内側に収まる。

use crate::sql::allowlist::{SqlSurfaceError, WherePredicate};
use crate::sql::lexer::Token;
use crate::sql::udf_call::{ArrayCmpOp, BinOp, Expr};

/// 述語木（`Or` 分岐・`Not` の内側を含む）に行値比較が残っているか。展開の要否判定に使う。
pub(crate) fn contains_row_compare(preds: &[WherePredicate]) -> bool {
    preds.iter().any(|p| match p {
        WherePredicate::RowCompare { .. } => true,
        WherePredicate::Or(branches) => branches.iter().any(|b| contains_row_compare(b)),
        WherePredicate::Not(inner) => contains_row_compare(std::slice::from_ref(inner.as_ref())),
        _ => false,
    })
}

/// トップレベルの連言に含まれる行値比較を展開し、`(行値比較以外の述語の複製, 展開で生成した述語)` を返す。
/// 生成した述語は元のテキスト上に等価述語の字句として現れず、Describe 用ダミーフラグ
/// （`sql::params::where_equality_literal_is_param`）の序数に数えられていないため、束縛段は
/// 生成分を別カウンタ・空フラグ（常に実リテラル扱い）で束縛して、兄弟の `$n` の序数をずらさない。
/// `Or` 分岐の中の行値比較は、分岐ごとの再帰束縛でこの関数が再び適用される。
/// `Not(RowCompare)` は構文段が演算子反転へ押し下げるため届かない想定で、届いたら `Internal`。
pub(crate) fn lower_top_level(
    preds: &[WherePredicate],
    budget: &mut usize,
) -> Result<(Vec<WherePredicate>, Vec<WherePredicate>), SqlSurfaceError> {
    let mut out = Vec::with_capacity(preds.len());
    let mut generated = Vec::new();
    for p in preds {
        match p {
            WherePredicate::RowCompare { lhs, op, rhs } => {
                generated.extend(lower_row_compare(lhs, *op, rhs, budget)?);
            }
            WherePredicate::Not(inner)
                if matches!(inner.as_ref(), WherePredicate::RowCompare { .. }) =>
            {
                return Err(internal("negated row comparison reached binding"));
            }
            other => out.push(other.clone()),
        }
    }
    Ok((out, generated))
}

/// 述語木（`Or` 分岐を含む）の行値比較をすべて既存の述語へ展開した複製を返す。束縛段が分岐ごとに
/// 再帰して行う展開と同じ規則で、束縛を通さずに展開後の木を検査したい文脈（部分索引の型依存の
/// 決定性の再判定）が使う。生きた予算は消費しない（[`lower_row_compare`] と同じく試算のみ）。
/// `Not` の内側に行値比較が残っていれば `Internal`（構文段が押し下げるため届かない想定）。
pub(crate) fn lower_all(
    preds: &[WherePredicate],
    budget: &mut usize,
) -> Result<Vec<WherePredicate>, SqlSurfaceError> {
    let mut out = Vec::with_capacity(preds.len());
    for p in preds {
        match p {
            WherePredicate::RowCompare { lhs, op, rhs } => {
                out.extend(lower_row_compare(lhs, *op, rhs, budget)?);
            }
            WherePredicate::Not(inner)
                if contains_row_compare(std::slice::from_ref(inner.as_ref())) =>
            {
                return Err(internal("negated row comparison reached binding"));
            }
            WherePredicate::Or(branches) => {
                let lowered = branches
                    .iter()
                    .map(|b| lower_all(b, budget))
                    .collect::<Result<Vec<_>, _>>()?;
                out.push(WherePredicate::Or(lowered));
            }
            other => out.push(other.clone()),
        }
    }
    Ok(out)
}

fn internal(detail: &str) -> SqlSurfaceError {
    SqlSurfaceError::Internal {
        detail: detail.to_string(),
    }
}

/// 展開で複製する式ノード数を `remaining`（展開前の式ノード予算の写し）から引く（枯渇は `54000`）。
/// 辞書式展開は成分式を複数の比較葉へ複製するため、全経路（`=`・`<>`・辞書式）で葉の生成ごとに数え、
/// 非自明な成分を並べても展開後の木が予算の外へ膨らむ前に（束縛段へ渡す前に）一貫して拒否する。
/// 実際の課金は束縛段が展開後の木に対して行うため、ここでは本物の予算を消費しない（二重課金の回避）。
fn charge(budget: &mut usize, n: usize) -> Result<(), SqlSurfaceError> {
    *budget = budget.checked_sub(n).ok_or_else(|| {
        SqlSurfaceError::payload_too_large("expression exceeds the allowed node count")
    })?;
    Ok(())
}

/// 行値の成分に書いた裸の `true`／`false` の形。`Expr::Ident` にすると引用付きの列 `"true"` と区別できない。
/// 利用者が書ける式と重ならないよう、構文では作れない `WHEN` の無い `CASE` で包む（`'true'::boolean` を
/// 裸の語と取り違えない）。綴り（`TRUE` など）は、保存する式と content hash のために保つ。
pub(crate) fn bool_literal_expr(word: &str) -> Expr {
    Expr::Case {
        operand: None,
        whens: Vec::new(),
        else_result: Some(Box::new(Expr::Cast {
            expr: Box::new(Expr::String(word.to_string())),
            ty: crate::sql::cast::CastType::Bool,
        })),
    }
}

/// [`bool_literal_expr`] の綴り。
pub(crate) fn bool_literal_word(e: &Expr) -> Option<&str> {
    let Expr::Case {
        operand: None,
        whens,
        else_result: Some(value),
    } = e
    else {
        return None;
    };
    match value.as_ref() {
        Expr::Cast { expr, .. } if whens.is_empty() => match expr.as_ref() {
            Expr::String(w) if is_bool_word(w) => Some(w),
            _ => None,
        },
        _ => None,
    }
}

/// `true`・`false`（大小無視）か。
pub(crate) fn is_bool_word(w: &str) -> bool {
    w.eq_ignore_ascii_case("true") || w.eq_ignore_ascii_case("false")
}

/// [`bool_literal_expr`] の値。
fn bool_literal(e: &Expr) -> Option<bool> {
    bool_literal_word(e).map(|w| w.eq_ignore_ascii_case("true"))
}

/// `<col> <op> '<lit>'`（または逆向き）を宣言的な `Equality`／`Compare` へ写す。
/// 列は裸の識別子に限る。該当しなければ `None`（式レーンへ回す）。
fn declarative_leaf(op: BinOp, l: &Expr, r: &Expr) -> Option<WherePredicate> {
    use crate::sql::allowlist::CompareOp;
    let (column, value, op) = match (l, r) {
        (Expr::Ident(c), Expr::String(v)) => (c, v, op),
        (Expr::String(v), Expr::Ident(c)) => {
            let flipped = match op {
                BinOp::Lt => BinOp::Gt,
                BinOp::Le => BinOp::Ge,
                BinOp::Gt => BinOp::Lt,
                BinOp::Ge => BinOp::Le,
                other => other,
            };
            (c, v, flipped)
        }
        _ => return None,
    };
    let cmp = match op {
        BinOp::Eq => {
            return Some(WherePredicate::Equality {
                column: column.clone(),
                value: value.clone(),
            })
        }
        BinOp::Lt => CompareOp::Lt,
        BinOp::Le => CompareOp::Le,
        BinOp::Gt => CompareOp::Gt,
        BinOp::Ge => CompareOp::Ge,
        _ => return None,
    };
    Some(WherePredicate::Compare {
        column: column.clone(),
        op: cmp,
        value: value.clone(),
    })
}

/// 括弧で書いた行値 `(e1, e2, ...)` の閉じ括弧と、成分ごとのトークン範囲。
struct RowSide {
    close: usize,
    items: Vec<std::ops::Range<usize>>,
}

/// トークン列に現れる行値（成分 2 個以上の括弧）を、開き括弧の位置で引ける形で集める（1 回の走査）。
fn row_sides(tokens: &[Token]) -> std::collections::BTreeMap<usize, RowSide> {
    let mut out = std::collections::BTreeMap::new();
    let mut stack: Vec<(usize, usize, Vec<std::ops::Range<usize>>)> = Vec::new();
    for (i, token) in tokens.iter().enumerate() {
        match token {
            Token::Punct('(' | '[') => stack.push((i, i.saturating_add(1), Vec::new())),
            Token::Punct(',') => {
                if let Some((_, start, items)) = stack.last_mut() {
                    items.push(*start..i);
                    *start = i.saturating_add(1);
                }
            }
            Token::Punct(')' | ']') => {
                if let Some((open, start, mut items)) = stack.pop() {
                    if *token == Token::Punct(')') && !items.is_empty() {
                        items.push(start..i);
                        out.insert(open, RowSide { close: i, items });
                    }
                }
            }
            _ => {}
        }
    }
    out
}

/// 以前の版が行値の比較に裸で保存した列 `"true"`・`"false"` を、引用付きの列へ戻す。利用者の文には使わない
/// （裸の語は真偽値リテラル）。呼び出し元は、保存した CHECK・索引とポリシーの述語・ビュー・標準形の関数本体を
/// 読み直す字句段（`sql::lexer`）。
///
/// 戻すのは、`=`・`<>`・`IN` で裸の列と向き合うもの（以前の版でも真偽値）を除く裸の語。いまの版が保存する
/// リテラルは、ビューと関数の本体では印（`sql::lexer::STORED_BODY_ROW_LITERAL_MARKER`）で、描画した述語では括弧
/// （[`literal_needs_parens`]）で区別する。`rendered` は後者の述語かどうかで、真なら括弧の中の語を戻さない。
pub(crate) fn restore_legacy_bool_columns(tokens: &mut [Token], rendered: bool) {
    let is_bare = |t: &Token| matches!(t, Token::Ident(w) if is_bool_word(w));
    if !tokens.iter().any(is_bare) {
        return;
    }
    let view: &[Token] = tokens;
    // 成分を包む括弧を外した残り。
    let inner = |r: &std::ops::Range<usize>| {
        let mut item = view.get(r.clone()).unwrap_or(&[]);
        while let [Token::Punct('('), rest @ .., Token::Punct(')')] = item {
            item = rest;
        }
        item
    };
    let bare_word = |r: &std::ops::Range<usize>| match view.get(r.clone()) {
        Some(item) if rendered => matches!(item, [t] if is_bare(t)),
        _ => matches!(inner(r), [t] if is_bare(t)),
    };
    let is_column = |r: &std::ops::Range<usize>| match inner(r) {
        [Token::Ident(w)] => !is_bool_word(w) && !w.eq_ignore_ascii_case("null"),
        [Token::QuotedNull(_) | Token::QuotedBoolWord(_) | Token::QualifiedIdent { .. }] => true,
        _ => false,
    };
    let word = |i: usize, k: &str| matches!(view.get(i), Some(Token::Ident(w)) if w.eq_ignore_ascii_case(k));
    let sides = row_sides(view);
    let mut columns: Vec<std::ops::Range<usize>> = Vec::new();
    for lhs in sides.values() {
        let at = lhs.close.saturating_add(1);
        let next = at.saturating_add(1);
        let mut rows: Vec<&RowSide> = Vec::new();
        let mut ordering = false;
        let in_at = if word(at, "NOT") { next } else { at };
        if word(in_at, "IN") {
            let mut open = in_at.saturating_add(2);
            while let Some(row) = sides.get(&open) {
                rows.push(row);
                if view.get(row.close.saturating_add(1)) != Some(&Token::Punct(',')) {
                    break;
                }
                open = row.close.saturating_add(2);
            }
        } else {
            let not_equal = view.get(next) == Some(&Token::Punct('>'));
            let open = match view.get(at) {
                Some(Token::Punct('<')) if not_equal => next.saturating_add(1),
                Some(Token::Punct('=')) => next,
                Some(Token::Punct('<' | '>') | Token::Le | Token::Ge) => {
                    ordering = true;
                    next
                }
                _ => continue,
            };
            rows.extend(sides.get(&open));
        }
        if rows.is_empty() || rows.iter().any(|r| r.items.len() != lhs.items.len()) {
            continue;
        }
        for (k, l) in lhs.items.iter().enumerate() {
            let facing = || rows.iter().filter_map(|r| r.items.get(k));
            if bare_word(l) && (ordering || !facing().any(is_column)) {
                columns.push(l.clone());
            }
            columns.extend(
                facing()
                    .filter(|r| bare_word(r) && (ordering || !is_column(l)))
                    .cloned(),
            );
        }
    }
    // 範囲は成分 1 個分で、語は（あれば括弧の内側に）1 つだけある。
    for i in columns.into_iter().flatten() {
        if let Some(slot) = tokens.get_mut(i) {
            if let Token::Ident(w) = slot {
                *slot = Token::QuotedNull(std::mem::take(w));
            }
        }
    }
}

/// 保存する述語で、成分 `item` の真偽値リテラルを括弧で囲むか。以前の版の描画は語を括弧で囲まないので、
/// [`restore_legacy_bool_columns`] が列へ戻す位置（`facing` が裸の列でないか、大小比較）でも読み分けられる。
pub(crate) fn literal_needs_parens(op: ArrayCmpOp, facing: &Expr) -> bool {
    !matches!(op, ArrayCmpOp::Eq | ArrayCmpOp::Ne) || !matches!(facing, Expr::Ident(_))
}

/// `preds` の行値の比較に、`word` と同じ綴り（大文字と小文字は区別しない）の裸の真偽値リテラルがあるか。
fn has_bool_literal(preds: &[WherePredicate], word: &str) -> bool {
    preds.iter().any(|p| match p {
        WherePredicate::RowCompare { lhs, rhs, .. } => lhs
            .iter()
            .chain(rhs)
            .any(|e| bool_literal_word(e).is_some_and(|w| w.eq_ignore_ascii_case(word))),
        WherePredicate::Or(branches) => branches.iter().any(|b| has_bool_literal(b, word)),
        WherePredicate::Not(inner) => has_bool_literal(std::slice::from_ref(inner.as_ref()), word),
        _ => false,
    })
}

/// カタログに記録された参照列 `columns` から、以前の版が裸の `true`・`false` を同名の列と数えた分を外す。
/// 外すのは、保存した述語 `texts` にその綴りの裸のリテラルがあり、列としてはどこからも参照していないと
/// 確かめられた名前だけ。読めない述語があれば何も外さない（余分な依存は拒否側に働く）。
/// 呼び出し元は、`CHECK`・部分索引・行ポリシーの記録を復号する `catalog`。
pub(crate) fn drop_bare_bool_words(
    columns: &mut Vec<String>,
    texts: &[&str],
    parse: impl Fn(&str) -> Result<Vec<WherePredicate>, SqlSurfaceError>,
) {
    if !columns.iter().any(|c| is_bool_word(c)) {
        return;
    }
    let mut preds = Vec::new();
    for text in texts {
        match parse(text) {
            Ok(p) => preds.extend(p),
            Err(_) => return,
        }
    }
    let Ok(referenced) = crate::sql::index_predicate::collect_column_names(&preds) else {
        return;
    };
    columns.retain(|c| {
        !is_bool_word(c)
            || referenced.iter().any(|r| r.eq_ignore_ascii_case(c))
            || !has_bool_literal(&preds, c)
    });
}

/// 式として束縛する成分。[`bool_literal_expr`] は包みを外し、真偽値リテラルそのものにする。
fn evaluable(e: &Expr) -> &Expr {
    match e {
        Expr::Case {
            else_result: Some(value),
            ..
        } if bool_literal_word(e).is_some() => value,
        _ => e,
    }
}

/// 比較葉 1 件を作る（真になる定数は空の連言）。`<col> = TRUE|FALSE`（どちらの向きでも）は通常の比較と同じく
/// 宣言的な `BoolEquality` にする（BOOLEAN 列は式内で束縛できないため）。両辺とも裸の真偽値なら、その場で
/// 比べて `WHERE TRUE`・`WHERE FALSE` と同じ定数にする（真偽値どうしの比較は式レーンに無い）。
/// それ以外の BOOLEAN 成分・INTERVAL 成分は通常の比較と同じ束縛エラー（fail-closed）になる。
fn leaf(
    op: BinOp,
    l: &Expr,
    r: &Expr,
    budget: &mut usize,
) -> Result<Vec<WherePredicate>, SqlSurfaceError> {
    if let (Some(a), Some(b)) = (bool_literal(l), bool_literal(r)) {
        charge(budget, 1)?;
        let holds = match op {
            BinOp::Eq => a == b,
            BinOp::Lt => !a && b,
            BinOp::Le => !a || b,
            BinOp::Gt => a && !b,
            BinOp::Ge => a || !b,
            _ => return Err(internal("unexpected row comparison operator")),
        };
        return Ok(if holds {
            Vec::new()
        } else {
            vec![WherePredicate::Or(Vec::new())]
        });
    }
    if op == BinOp::Eq {
        let col_and_value = match (l, r) {
            (Expr::Ident(c), v) => bool_literal(v).map(|b| (c, b)),
            (v, Expr::Ident(c)) => bool_literal(v).map(|b| (c, b)),
            _ => None,
        };
        if let Some((column, value)) = col_and_value {
            charge(budget, 1)?;
            return Ok(vec![WherePredicate::BoolEquality {
                column: column.clone(),
                value,
            }]);
        }
    }
    // 列 × 文字列リテラルは、スカラの WHERE（`allowlist` の列比較葉）と同じ宣言的な型経路
    // （`Equality`／`Compare`）にする。DATE・TIMESTAMP・INTERVAL・ENUM・UUID・BYTEA の
    // 文字列リテラル比較は式レーンでは束縛できないため。逆向き（`'lit' < col`）は演算子を
    // 反転して同じ葉へ写す（意味は同値）。
    if let Some(pred) = declarative_leaf(op, l, r) {
        charge(budget, 1)?;
        return Ok(vec![pred]);
    }
    let (l, r) = (evaluable(l), evaluable(r));
    charge(
        budget,
        crate::sql::where_negation::expr_node_count(l)
            .saturating_add(crate::sql::where_negation::expr_node_count(r))
            .saturating_add(1),
    )?;
    Ok(vec![WherePredicate::Expression(Expr::Binary {
        op,
        lhs: Box::new(l.clone()),
        rhs: Box::new(r.clone()),
    })])
}

type Pair<'a> = (&'a Expr, &'a Expr);

fn eq_conjunction(
    pairs: &[Pair<'_>],
    budget: &mut usize,
) -> Result<Vec<WherePredicate>, SqlSurfaceError> {
    let mut out = Vec::with_capacity(pairs.len());
    for (l, r) in pairs {
        out.extend(leaf(BinOp::Eq, l, r, budget)?);
    }
    Ok(out)
}

/// 辞書式比較の展開。`pairs` は 1 個以上（空は `Internal`）。
fn lex(
    pairs: &[Pair<'_>],
    strict: BinOp,
    last: BinOp,
    budget: &mut usize,
) -> Result<Vec<WherePredicate>, SqlSurfaceError> {
    match pairs {
        [] => Err(internal("empty row comparison")),
        [(l, r)] => leaf(last, l, r, budget),
        _ => {
            let (a, b) = pairs.split_at(pairs.len() / 2);
            let mut branches: Vec<Vec<WherePredicate>> = Vec::new();
            let mut strict_a = lex(a, strict, strict, budget)?;
            // A 側が単一の `Or` なら分岐を親へ平坦化する（入れ子の深さを増やさない）。
            if matches!(strict_a.as_slice(), [WherePredicate::Or(_)]) {
                if let Some(WherePredicate::Or(inner)) = strict_a.pop() {
                    branches.extend(inner);
                }
            } else {
                branches.push(strict_a);
            }
            let mut tail = eq_conjunction(a, budget)?;
            tail.extend(lex(b, strict, last, budget)?);
            branches.push(tail);
            Ok(vec![WherePredicate::Or(branches)])
        }
    }
}

/// 行値比較 1 件を、既存の述語だけで構成した連言へ展開する。
pub(crate) fn lower_row_compare(
    lhs: &[Expr],
    op: ArrayCmpOp,
    rhs: &[Expr],
    budget: &mut usize,
) -> Result<Vec<WherePredicate>, SqlSurfaceError> {
    if lhs.len() != rhs.len()
        || lhs.len() < 2
        || lhs.len() > crate::sql::allowlist::MAX_ROW_COMPARE_COMPONENTS
    {
        return Err(internal(
            "row comparison component count invariant violated",
        ));
    }
    let pairs: Vec<Pair<'_>> = lhs.iter().zip(rhs.iter()).collect();
    let mut remaining = *budget;
    match op {
        ArrayCmpOp::Eq => eq_conjunction(&pairs, &mut remaining),
        ArrayCmpOp::Ne => {
            let eqs = eq_conjunction(&pairs, &mut remaining)?;
            // 否定の課金も写しで試算する（生きた予算へ課金すると束縛段の走査と二重課金になる）。
            let mut negation_budget = *budget;
            crate::sql::where_negation::negate_conjunction(eqs, &mut negation_budget)
        }
        ArrayCmpOp::Lt => lex(&pairs, BinOp::Lt, BinOp::Lt, &mut remaining),
        ArrayCmpOp::Le => lex(&pairs, BinOp::Lt, BinOp::Le, &mut remaining),
        ArrayCmpOp::Gt => lex(&pairs, BinOp::Gt, BinOp::Gt, &mut remaining),
        ArrayCmpOp::Ge => lex(&pairs, BinOp::Gt, BinOp::Ge, &mut remaining),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn exprs(n: usize) -> Vec<Expr> {
        (0..n).map(|i| Expr::Ident(format!("c{i}"))).collect()
    }

    fn depth(preds: &[WherePredicate]) -> usize {
        preds
            .iter()
            .map(|p| match p {
                WherePredicate::Or(bs) => 1 + bs.iter().map(|b| depth(b)).max().unwrap_or(0),
                _ => 0,
            })
            .max()
            .unwrap_or(0)
    }

    #[test]
    fn lexicographic_expansion_is_shallow_for_max_components() {
        let n = crate::sql::allowlist::MAX_ROW_COMPARE_COMPONENTS;
        let mut budget = usize::MAX;
        let out = lower_row_compare(&exprs(n), ArrayCmpOp::Lt, &exprs(n), &mut budget).unwrap();
        assert!(depth(&out) <= 7, "depth {}", depth(&out));
    }

    #[test]
    fn two_components_expand_to_two_branches() {
        let mut budget = usize::MAX;
        let out = lower_row_compare(&exprs(2), ArrayCmpOp::Le, &exprs(2), &mut budget).unwrap();
        let [WherePredicate::Or(branches)] = out.as_slice() else {
            panic!("expected a single Or");
        };
        assert_eq!(branches.len(), 2);
        assert_eq!(branches[0].len(), 1);
        assert_eq!(branches[1].len(), 2);
    }

    #[test]
    fn component_count_invariant_is_checked() {
        let mut budget = usize::MAX;
        assert!(lower_row_compare(&exprs(1), ArrayCmpOp::Eq, &exprs(1), &mut budget).is_err());
        assert!(lower_row_compare(&exprs(2), ArrayCmpOp::Eq, &exprs(3), &mut budget).is_err());
    }

    #[test]
    fn lower_all_expands_inside_or_branches() {
        let mut budget = 1000usize;
        let inner = WherePredicate::RowCompare {
            lhs: exprs(2),
            op: ArrayCmpOp::Eq,
            rhs: exprs(2),
        };
        let preds = vec![WherePredicate::Or(vec![vec![inner.clone()], vec![inner]])];
        let out = lower_all(&preds, &mut budget).unwrap();
        assert!(!contains_row_compare(&out));
        let [WherePredicate::Or(branches)] = out.as_slice() else {
            panic!("expected a single Or");
        };
        assert_eq!(branches.len(), 2);
        assert!(branches.iter().all(|b| b.len() == 2));
        assert_eq!(budget, 1000);
    }

    #[test]
    fn lower_all_charges_the_node_budget() {
        let mut budget = 3usize;
        let preds = vec![WherePredicate::RowCompare {
            lhs: exprs(8),
            op: ArrayCmpOp::Lt,
            rhs: exprs(8),
        }];
        assert!(lower_all(&preds, &mut budget).is_err());
    }

    #[test]
    fn expansion_does_not_consume_live_budget() {
        // 展開は予算の写しで試算するのみで、生きた予算は束縛段の課金のために手付かずで残す。
        for op in [
            ArrayCmpOp::Eq,
            ArrayCmpOp::Ne,
            ArrayCmpOp::Lt,
            ArrayCmpOp::Le,
            ArrayCmpOp::Gt,
            ArrayCmpOp::Ge,
        ] {
            let mut budget = 1000usize;
            lower_row_compare(&exprs(3), op, &exprs(3), &mut budget).unwrap();
            assert_eq!(budget, 1000, "live budget consumed for {op:?}");
        }
    }

    /// 以前の版が裸で保存した列だけを戻し、列と向き合うリテラルは変えない。
    #[test]
    fn legacy_bool_columns_are_restored_only_where_a_literal_is_rejected() {
        for (stored, want) in [
            ("(a, true) = (1, 2)", vec![3]),
            ("(1, 2) <> (a, FALSE)", vec![10]),
            ("(a, (true)) = (1, 2)", vec![4]),
            ("(a, true) = (a, true)", vec![3, 9]),
            ("(a, true) = (1, NULL)", vec![3]),
            ("(a, true) < (1, k)", vec![3]),
            ("(a, true) >= (b, true)", vec![3, 9]),
            ("(a, true) IN ((1, 2), (3, 4))", vec![3]),
            ("(1, 2) NOT IN ((a, true))", vec![11]),
            ("f((a, true) = (1, 2), true)", vec![5]),
            ("(b, a) = (true, 1)", vec![]),
            ("(true, a) <> ((b), 1)", vec![]),
            ("(t.b, a) IN ((true, 1), (false, 2))", vec![]),
            ("(\"true\", a) = (true, 1)", vec![]),
            ("(true, a) IN ((b, 1), (2, 1))", vec![]),
            ("(a, true) = (1, 2, 3)", vec![]),
            ("f(a, true) = 1 AND b = true", vec![]),
            ("a IN (1, true)", vec![]),
        ] {
            let before = crate::sql::lexer::tokenize_marked(stored).expect("tokenize");
            let mut after = before.clone();
            restore_legacy_bool_columns(&mut after, false);
            let changed: Vec<usize> = (0..before.len())
                .filter(|&i| before.get(i) != after.get(i))
                .collect();
            assert_eq!(changed, want, "{stored}");
            for i in changed {
                assert!(
                    matches!(after.get(i), Some(Token::QuotedNull(_))),
                    "{stored}"
                );
            }
            // 描画した述語では、括弧の中の語はいまの版のリテラル。
            if stored.contains("(true)") {
                let mut after = before.clone();
                restore_legacy_bool_columns(&mut after, true);
                assert_eq!(after, before, "{stored}");
            }
        }
    }

    /// 両辺とも裸の真偽値の組は、比べた結果の定数になる。
    #[test]
    fn literal_pairs_fold_to_constants() {
        let row = |w: &str| vec![bool_literal_expr(w), bool_literal_expr(w)];
        for (l, op, r, holds) in [
            ("true", ArrayCmpOp::Eq, "TRUE", true),
            ("true", ArrayCmpOp::Eq, "false", false),
            ("true", ArrayCmpOp::Ne, "false", true),
            ("false", ArrayCmpOp::Ne, "false", false),
            ("false", ArrayCmpOp::Lt, "true", true),
            ("true", ArrayCmpOp::Lt, "true", false),
            ("true", ArrayCmpOp::Le, "true", true),
            ("true", ArrayCmpOp::Le, "false", false),
            ("true", ArrayCmpOp::Gt, "false", true),
            ("false", ArrayCmpOp::Gt, "false", false),
            ("false", ArrayCmpOp::Ge, "false", true),
            ("false", ArrayCmpOp::Ge, "true", false),
        ] {
            let mut budget = 1000usize;
            let out = lower_row_compare(&row(l), op, &row(r), &mut budget).expect("lower");
            fn holds_all(preds: &[WherePredicate]) -> bool {
                preds.iter().all(|p| match p {
                    WherePredicate::Or(bs) => bs.iter().any(|b| holds_all(b)),
                    other => panic!("not a constant: {other:?}"),
                })
            }
            assert_eq!(holds_all(&out), holds, "{l} {op:?} {r}");
        }
    }
}
