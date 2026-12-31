//! LATERAL 派生表の本文が参照する「左側の relation の列」の束縛（SQL-62。設計記録
//! `docs/design/lateral-derived-table.md` の L3・L4）。
//!
//! `sql::derived_table::resolve_level` が LATERAL の本文トークンを CTE 本文のパーサーへ渡す**前**に
//! [`bind_lateral_body`] を 1 回呼ぶ。本モジュールは次の 3 つだけを行う。
//!
//! 1. 本文の深さ 0 にある左側 relation の列への参照（`d.lang` の修飾形と、内側に無く左側にだけある
//!    非修飾名）を予約内部名（[`crate::sql::correlation::lateral_ref_placeholder`]）の `Ident` へ置き換えて
//!    記録する。外側の値を SQL 文字列・トークン列・AST のリテラルへ連結しない（L3）。
//! 2. 外側参照を置ける位置を最上位 `WHERE` に限る（L4）。それ以外の位置・入れ子サブクエリ内の外側参照は
//!    固定文言の `0A000`。
//! 3. 外側参照を含む `WHERE` の連言を本文から取り除く（既存の本文検証は内側だけで通す）。取り除いた連言の
//!    内側の識別子は、内側の列集合に対して存在を検査する（`42703`／`42P01`）。
//!
//! 左側以外（LATERAL 自身・右側・後続の FROM 項目）の修飾子は書き換えられず、後段の修飾列正規化
//! （`qualified_column`）が `42P01` にする。束縛はカタログの構造（列集合）だけを見て行・テナントに依存しない
//! （RLS-10 (b)）。エラー文は固定文言と利用者自身が書いた名前だけを含み、予約内部名は出さない。
//! 束縛結果（[`LateralBinding`]）は `derived_table::build_statement` が実行形を選ぶために使う。

use crate::sql::allowlist::{probe_from_table_ref, SqlSurfaceError};
use crate::sql::correlation::{lateral_ref_placeholder, parse_lateral_ref_placeholder};
use crate::sql::lexer::{Keyword, Token};
use crate::sql::name_match::{find_name, NameMatch};
use crate::sql::qualified_column::{is_non_column_position, is_syntax_word};
use crate::sql::relation::TableRef;

/// 本文が参照する左側 relation の列 1 つ。
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct LateralOuterRef {
    /// 左側 relation の並び（結合連鎖の 0 始まり）の添字。
    pub(crate) rel_index: usize,
    /// 左側 relation の列名（左側の列集合にある綴り）。
    pub(crate) column: String,
}

/// 束縛結果。`outer_refs` は `(rel_index, column)` の昇順で重複を除く。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct LateralBinding {
    pub(crate) outer_refs: Vec<LateralOuterRef>,
    /// 外側参照の出現ごとの束縛先（本文中の出現順・重複を除かない）。列追加の前後で、
    /// 参照箇所ごとの束縛変化（同じ列を指す別の箇所が残って `outer_refs` が変わらない場合）を比べる
    /// ための署名に使う（Issue #3642）。
    pub(crate) sites: Vec<LateralOuterRef>,
}

impl LateralBinding {
    /// 左側の列を 1 つでも参照するか（真なら外側の行ごとの再評価が要る形）。
    pub(crate) fn is_correlated(&self) -> bool {
        !self.outer_refs.is_empty()
    }
}

/// [`bind_lateral_body`] の結果。
#[derive(Debug)]
pub(crate) struct BoundBody {
    /// 外側参照を含む連言を取り除いた本文（既存の本文検証へ渡す）。
    pub(crate) tokens: Vec<Token>,
    pub(crate) binding: LateralBinding,
    /// 取り除いた相関連言だけを `WHERE` に持つ本文（`SELECT <元の投影> FROM <内側> WHERE <相関連言>`。
    /// 外側参照は予約内部名のまま。外側参照が無ければ `None`）。`derived_table` が内側の別名を
    /// 正規化したうえで述語へ解析し、外側タプルごとに評価する相関述語にする（Issue #3322。L2）。
    pub(crate) correlated_body: Option<Vec<Token>>,
    /// 内側 relation の列名（カタログの綴り。疑似列 `id` を含みうる。列集合を返せなければ `None`）。
    pub(crate) inner_columns: Option<Vec<String>>,
    /// 非修飾で左側へ束縛した参照を `<左側の別名>.<列>` の修飾形へ置き換えた元の本文（同じ長さ）。
    /// 非修飾の参照が無い、または安全な修飾子を決められない場合は `None`。
    pub(crate) qualified: Option<Vec<Token>>,
}

/// 左側 relation `left[ridx]` を本文の修飾子として書き直せる名前（別名、無ければ素の表名）。
/// 左側で一意に当たり、内側の relation の修飾子と衝突しない場合だけ返す。
fn safe_qualifier(left: &[TableRef], ridx: usize, inner: &TableRef) -> Option<String> {
    let rel = left.get(ridx)?;
    let q = rel.exposed_name();
    if q.is_empty() || !q.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return None;
    }
    if inner.matches_qualifier(q) || left.iter().filter(|r| r.matches_qualifier(q)).count() != 1 {
        return None;
    }
    Some(q.to_string())
}

fn outer_position_unsupported() -> SqlSurfaceError {
    SqlSurfaceError::feature_not_supported(
        "outer column references are only supported in the WHERE clause of a LATERAL subquery",
    )
}

/// 左側 relation の列を解決できないときの固定文言。`CREATE VIEW` の構造検証（列を引けない）は、この文言の
/// `0A000` だけを「実カタログでの再検証へ保留」の合図に使う（`sql::allowlist::classify_view_body_opts`。
/// Issue #3324）。文言を共有して食い違いを防ぐ。
pub(crate) const UNRESOLVABLE_LEFT_COLUMNS: &str =
    "columns of the relation referenced by a LATERAL subquery cannot be resolved";

/// 左側 relation の列束縛の動作。`Resolve` は列集合を引けない参照を固定の `0A000` で拒否する（実行・作成の経路）。
/// `DependenciesOnly` は保存済み本文の依存先列挙専用で、列集合を引けない左側 relation への参照を書かれた綴りの
/// まま束縛する（どの relation へ束縛しても依存先の集合は変わらない。実行形は組まない）。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum LateralBindMode {
    Resolve,
    DependenciesOnly,
}

fn unresolvable_left_columns() -> SqlSurfaceError {
    SqlSurfaceError::feature_not_supported(UNRESOLVABLE_LEFT_COLUMNS)
}

fn is_literal_word(n: &str) -> bool {
    ["true", "false", "null", "nulls", "first", "last"]
        .iter()
        .any(|w| n.eq_ignore_ascii_case(w))
}

/// 内側の列集合に `name` の列があるか（大小を無視する）。名前が内側のものかどうかだけを決め、どの列かは本文の
/// 束縛が決める。
fn has_col(cols: &[String], name: &str) -> bool {
    cols.iter().any(|c| c.eq_ignore_ascii_case(name))
}

/// 左側 relation の列集合から、`name` が束縛する列名を引く（`Ok(None)` は無い）。綴りどおりの列が無く、大小だけ
/// 違う列が複数あるときは `42703`。依存先の列挙では列を選ばないので、書かれた綴りのまま返す。
fn find_left_col(
    cols: &[String],
    name: &str,
    mode: LateralBindMode,
) -> Result<Option<String>, SqlSurfaceError> {
    match find_name(cols, |c| c.as_str(), name) {
        NameMatch::Found(col) => Ok(Some(col.clone())),
        NameMatch::Missing => Ok(None),
        NameMatch::Ambiguous if mode == LateralBindMode::DependenciesOnly => {
            Ok(Some(name.to_string()))
        }
        NameMatch::Ambiguous => Err(SqlSurfaceError::undefined_column(name)),
    }
}

/// 左側 relation の列集合の遅延キャッシュ。`None` は「列集合を返せない」。
struct LeftCols<'a, F> {
    left: &'a [TableRef],
    columns: &'a mut F,
    cache: Vec<Option<Option<Vec<String>>>>,
}

impl<F> LeftCols<'_, F>
where
    F: FnMut(&TableRef) -> Result<Option<Vec<String>>, SqlSurfaceError>,
{
    fn get(&mut self, idx: usize) -> Result<Option<&[String]>, SqlSurfaceError> {
        let Some(rel) = self.left.get(idx) else {
            return Ok(None);
        };
        if self.cache.get(idx).is_some_and(Option::is_none) {
            let cols = (self.columns)(rel)?;
            if let Some(slot) = self.cache.get_mut(idx) {
                *slot = Some(cols);
            }
        }
        Ok(self
            .cache
            .get(idx)
            .and_then(|c| c.as_ref())
            .and_then(|c| c.as_deref()))
    }
}

/// 深さ 0 の最初の `FROM` の位置（`IS DISTINCT FROM` は除く）。
fn find_top_from(body: &[Token]) -> Option<usize> {
    let mut depth = 0usize;
    for (i, t) in body.iter().enumerate() {
        match t {
            Token::Punct('(') => depth = depth.saturating_add(1),
            Token::Punct(')') => depth = depth.saturating_sub(1),
            Token::Keyword(Keyword::From) if depth == 0 => {
                let after_distinct = i.checked_sub(1).and_then(|p| body.get(p)).is_some_and(
                    |t| matches!(t, Token::Ident(n) if n.eq_ignore_ascii_case("DISTINCT")),
                );
                if !after_distinct {
                    return Some(i);
                }
            }
            _ => {}
        }
    }
    None
}

/// 深さ 0 の `WHERE` 句の範囲 `[WHERE の位置, 句の終端)`。
fn find_where(tokens: &[Token]) -> Option<(usize, usize)> {
    let mut depth = 0usize;
    let mut start: Option<usize> = None;
    for (i, t) in tokens.iter().enumerate() {
        match t {
            Token::Punct('(') => depth = depth.saturating_add(1),
            Token::Punct(')') => depth = depth.saturating_sub(1),
            _ if depth != 0 => {}
            Token::Keyword(Keyword::Where) if start.is_none() => start = Some(i),
            Token::Keyword(Keyword::Order | Keyword::Limit) | Token::Punct(';')
                if start.is_some() =>
            {
                return start.map(|s| (s, i));
            }
            Token::Ident(n) if start.is_some() => {
                let next = tokens.get(i.saturating_add(1));
                let ends = ["GROUP", "HAVING", "OFFSET", "FETCH", "WINDOW"]
                    .iter()
                    .any(|w| n.eq_ignore_ascii_case(w))
                    || (n.eq_ignore_ascii_case("USING") && matches!(next, Some(Token::Ident(_))));
                if ends {
                    return start.map(|s| (s, i));
                }
            }
            _ => {}
        }
    }
    start.map(|s| (s, tokens.len()))
}

/// WHERE の中身 `[from, to)` を深さ 0 の `AND` で連言に分ける。深さ 0 に `OR`／`BETWEEN` があれば
/// 分けずに 1 つの連言として返す（優先順位・`BETWEEN .. AND ..` を壊さない）。
fn split_conjuncts(tokens: &[Token], from: usize, to: usize) -> Vec<(usize, usize)> {
    let mut depth = 0usize;
    let mut cuts: Vec<usize> = Vec::new();
    let mut unsplittable = false;
    for i in from..to {
        match tokens.get(i) {
            Some(Token::Punct('(')) => depth = depth.saturating_add(1),
            Some(Token::Punct(')')) => depth = depth.saturating_sub(1),
            Some(Token::Keyword(Keyword::And)) if depth == 0 => cuts.push(i),
            Some(Token::Ident(n))
                if depth == 0
                    && (n.eq_ignore_ascii_case("OR") || n.eq_ignore_ascii_case("BETWEEN")) =>
            {
                unsplittable = true;
            }
            _ => {}
        }
    }
    if unsplittable {
        return vec![(from, to)];
    }
    let mut out = Vec::new();
    let mut s = from;
    for c in cuts {
        out.push((s, c));
        s = c.saturating_add(1);
    }
    out.push((s, to));
    out
}

/// LATERAL の本文 `body`（`SELECT ...`。括弧なし）が参照する左側 relation `left` の列を束縛する。
/// `columns` は relation の列集合（実表・利用者の CTE・先行の派生表）を返す。`Ok(None)` は列集合を
/// 返せない relation で、その relation への修飾参照は `0A000`、非修飾名の推定からは外す（fail-closed）。
/// `reject_left_ref` は RIGHT／FULL JOIN の LATERAL（Issue #3323）で、左側 relation を参照した時点
/// （列が存在するかを問わない。PostgreSQL と同じ）で `42P10` を返す。内側の未知列（`42703`）・未知の
/// 修飾子（`42P01`）は本文のテキスト順で先に現れた方が先に返る。
pub(crate) fn bind_lateral_body<F>(
    body: &[Token],
    left: &[TableRef],
    columns: &mut F,
    reject_left_ref: bool,
    mode: LateralBindMode,
) -> Result<BoundBody, SqlSurfaceError>
where
    F: FnMut(&TableRef) -> Result<Option<Vec<String>>, SqlSurfaceError>,
{
    let unchanged = || BoundBody {
        tokens: body.to_vec(),
        binding: LateralBinding::default(),
        correlated_body: None,
        inner_columns: None,
        qualified: None,
    };
    let Some(from_idx) = find_top_from(body) else {
        return Ok(unchanged());
    };
    let probe_end = body.len().min(from_idx.saturating_add(5));
    let Some((inner_ref, consumed)) = body
        .get(from_idx.saturating_add(1)..probe_end)
        .and_then(probe_from_table_ref)
    else {
        return Ok(unchanged());
    };
    let from_item = (
        from_idx.saturating_add(1),
        from_idx.saturating_add(1).saturating_add(consumed),
    );
    let inner_cols = columns(&inner_ref)?;
    let mut lc = LeftCols {
        left,
        columns,
        cache: vec![None; left.len()],
    };

    let mut out: Vec<Token> = body.to_vec();
    let mut reserved: Vec<usize> = Vec::new();
    // 非修飾で束縛した出現の（位置, 左側の添字, 列）。修飾形への書き換えに使う。
    let mut bare: Vec<(usize, usize, String)> = Vec::new();
    let mut refs: Vec<LateralOuterRef> = Vec::new();
    // 入れ子として数えるのはサブクエリの括弧（`( SELECT`）だけ。式の括弧は深さに数えない
    // （`WHERE a AND (x = d.k OR ...)` の外側参照は最上位 WHERE の中）。
    let mut parens: Vec<bool> = Vec::new();
    let mut depth = 0usize;
    // SELECT リスト直下（括弧の外）の項目別名 `AS b` だけを集める（`CAST(x AS t)` やテーブル別名は
    // 括弧内・FROM 以降なので含めない）。適用は `ORDER BY b` の単独の別名参照だけ（PostgreSQL と同じく
    // 出力別名は ORDER BY の裸の名前でのみ列より優先して解決される）。
    let output_aliases: Vec<&str> = {
        let mut d = 0usize;
        let mut v = Vec::new();
        for (j, t) in body.iter().enumerate().take(from_idx) {
            match t {
                Token::Punct('(') => d = d.saturating_add(1),
                Token::Punct(')') => d = d.saturating_sub(1),
                Token::Ident(a) if d == 0 && a.eq_ignore_ascii_case("AS") => {
                    if let Some(Token::Ident(n)) = body.get(j.saturating_add(1)) {
                        v.push(n.as_str());
                    }
                }
                _ => {}
            }
        }
        v
    };
    let order_start: Option<usize> = {
        let mut d = 0usize;
        let mut found = None;
        for (j, t) in body.iter().enumerate() {
            match t {
                Token::Punct('(') => d = d.saturating_add(1),
                Token::Punct(')') => d = d.saturating_sub(1),
                Token::Keyword(Keyword::Order) if d == 0 && j > from_idx => {
                    found = Some(j);
                    break;
                }
                _ => {}
            }
        }
        found
    };
    for (i, tok) in body.iter().enumerate() {
        match tok {
            Token::Punct('(') => {
                let sub = matches!(
                    body.get(i.saturating_add(1)),
                    Some(Token::Keyword(Keyword::Select))
                );
                parens.push(sub);
                if sub {
                    depth = depth.saturating_add(1);
                }
                continue;
            }
            Token::Punct(')') => {
                if parens.pop() == Some(true) {
                    depth = depth.saturating_sub(1);
                }
                continue;
            }
            _ => {}
        }
        if i >= from_item.0 && i < from_item.1 {
            continue;
        }
        match tok {
            Token::QualifiedIdent { qualifier, name } => {
                if inner_ref.matches_qualifier(qualifier) {
                    // RIGHT／FULL では内側の未知列を、後続の左側参照（`42P10`）より先に出た順で `42703` にする。
                    if reject_left_ref
                        && !name.eq_ignore_ascii_case("id")
                        && !is_non_column_position(body, i)
                        && inner_cols.as_deref().is_some_and(|ic| !has_col(ic, name))
                    {
                        return Err(SqlSurfaceError::undefined_column(name.clone()));
                    }
                    continue;
                }
                let Some(ridx) = left.iter().position(|r| r.matches_qualifier(qualifier)) else {
                    continue;
                };
                if depth > 0 {
                    // 入れ子サブクエリ内の外側参照（`levels_up >= 2`）は対象外（L4）。
                    return Err(outer_position_unsupported());
                }
                if is_non_column_position(body, i) {
                    continue;
                }
                if is_syntax_word(name) || is_literal_word(name) {
                    return Err(SqlSurfaceError::unsupported(
                        "qualified column reference named like a SQL keyword is not supported",
                    ));
                }
                if reject_left_ref {
                    return Err(SqlSurfaceError::LateralReferenceInvalidJoinType);
                }
                let col = match lc.get(ridx)? {
                    Some(cols) => match find_left_col(cols, name, mode)? {
                        Some(col) => col,
                        None => return Err(SqlSurfaceError::undefined_column(name.clone())),
                    },
                    None if mode == LateralBindMode::DependenciesOnly => name.clone(),
                    None => return Err(unresolvable_left_columns()),
                };
                if let Some(slot) = out.get_mut(i) {
                    *slot = Token::Ident(lateral_ref_placeholder(ridx, &col));
                }
                reserved.push(i);
                refs.push(LateralOuterRef {
                    rel_index: ridx,
                    column: col,
                });
            }
            Token::Ident(n) if depth == 0 => {
                if is_syntax_word(n) || is_literal_word(n) || is_non_column_position(body, i) {
                    continue;
                }
                // ORDER BY の裸の出力別名は左側・内側の列探索へ進まず確定する。
                if order_start.is_some_and(|o| i > o)
                    && parens.is_empty()
                    && output_aliases.iter().any(|a| a.eq_ignore_ascii_case(n))
                    && matches!(
                        i.checked_sub(1).and_then(|p| body.get(p)),
                        Some(Token::Punct(',')) | Some(Token::Keyword(Keyword::By))
                    )
                    && match body.get(i.saturating_add(1)) {
                        None
                        | Some(Token::Punct(',' | ';'))
                        | Some(Token::Keyword(Keyword::Limit)) => true,
                        Some(Token::Ident(w)) => ["ASC", "DESC", "NULLS", "OFFSET", "FETCH"]
                            .iter()
                            .any(|k| w.eq_ignore_ascii_case(k)),
                        _ => false,
                    }
                {
                    continue;
                }
                let Some(ic) = inner_cols.as_deref() else {
                    continue;
                };
                if has_col(ic, n) {
                    continue;
                }
                let mut hit: Option<(usize, String)> = None;
                let mut all_known = true;
                for ridx in 0..left.len() {
                    let cols = lc.get(ridx)?;
                    all_known &= cols.is_some();
                    let col = match cols {
                        Some(cols) => find_left_col(cols, n, mode)?,
                        None => None,
                    };
                    if let Some(col) = col {
                        if hit.is_some() {
                            return Err(SqlSurfaceError::AmbiguousColumn { name: n.clone() });
                        }
                        hit = Some((ridx, col));
                    }
                }
                // RIGHT／FULL: どちらの側にも解決できない非修飾名は、後続の左側参照（`42P10`）より
                // 先に `42703` で確定する（修飾名と同じテキスト順規則）。左側の列が不明なら従来どおり通す。
                if hit.is_none() && reject_left_ref && all_known && !n.eq_ignore_ascii_case("id") {
                    return Err(SqlSurfaceError::undefined_column(n.clone()));
                }
                if let Some((ridx, col)) = hit {
                    if reject_left_ref {
                        return Err(SqlSurfaceError::LateralReferenceInvalidJoinType);
                    }
                    if let Some(slot) = out.get_mut(i) {
                        *slot = Token::Ident(lateral_ref_placeholder(ridx, &col));
                    }
                    reserved.push(i);
                    bare.push((i, ridx, col.clone()));
                    refs.push(LateralOuterRef {
                        rel_index: ridx,
                        column: col,
                    });
                }
            }
            _ => {}
        }
    }
    if reserved.is_empty() {
        return Ok(BoundBody {
            tokens: out,
            binding: LateralBinding::default(),
            correlated_body: None,
            inner_columns: None,
            qualified: None,
        });
    }
    let qualified = qualify_bare(body, &bare, left, &inner_ref);
    let sites = refs.clone();
    refs.sort();
    refs.dedup();

    // L4: 外側参照は最上位 WHERE の中だけ。
    let Some((where_at, where_end)) = find_where(&out) else {
        return Err(outer_position_unsupported());
    };
    if reserved.iter().any(|&i| i <= where_at || i >= where_end) {
        return Err(outer_position_unsupported());
    }

    let conjuncts = split_conjuncts(&out, where_at.saturating_add(1), where_end);
    let is_correlated = |s: usize, e: usize| {
        out.get(s..e)
            .unwrap_or(&[])
            .iter()
            .any(|t| matches!(t, Token::Ident(n) if parse_lateral_ref_placeholder(n).is_some()))
    };
    let mut kept: Vec<(usize, usize)> = Vec::new();
    let mut dropped: Vec<(usize, usize)> = Vec::new();
    for &(s, e) in &conjuncts {
        if is_correlated(s, e) {
            check_dropped_conjunct(&out, s, e, &inner_ref, inner_cols.as_deref())?;
            dropped.push((s, e));
        } else {
            kept.push((s, e));
        }
    }
    let mut tokens: Vec<Token> = out.get(..where_at).unwrap_or(&[]).to_vec();
    for (n, &(s, e)) in kept.iter().enumerate() {
        tokens.push(if n == 0 {
            Token::Keyword(Keyword::Where)
        } else {
            Token::Keyword(Keyword::And)
        });
        tokens.extend_from_slice(out.get(s..e).unwrap_or(&[]));
    }
    tokens.extend_from_slice(out.get(where_end..).unwrap_or(&[]));
    // 取り除いた連言を `AND` で連結した本文（元の投影・FROM を保つ。別名の正規化は呼び出し側）。
    // 投影は `*` に置き換える（取り除いた連言の解析にだけ使うため、元の投影の形に依存させない）。
    let mut correlated_body: Vec<Token> = vec![Token::Keyword(Keyword::Select), Token::Punct('*')];
    correlated_body.extend_from_slice(out.get(from_idx..where_at).unwrap_or(&[]));
    for (n, &(s, e)) in dropped.iter().enumerate() {
        correlated_body.push(if n == 0 {
            Token::Keyword(Keyword::Where)
        } else {
            Token::Keyword(Keyword::And)
        });
        correlated_body.extend_from_slice(out.get(s..e).unwrap_or(&[]));
    }
    Ok(BoundBody {
        tokens,
        binding: LateralBinding {
            outer_refs: refs,
            sites,
        },
        correlated_body: Some(correlated_body),
        inner_columns: inner_cols,
        qualified,
    })
}

/// 非修飾の外側参照 `bare` を修飾形へ置き換えた本文。1 つでも安全な修飾子が決まらなければ `None`。
fn qualify_bare(
    body: &[Token],
    bare: &[(usize, usize, String)],
    left: &[TableRef],
    inner: &TableRef,
) -> Option<Vec<Token>> {
    if bare.is_empty() {
        return None;
    }
    let mut out = body.to_vec();
    for (i, ridx, col) in bare {
        let qualifier = safe_qualifier(left, *ridx, inner)?;
        *out.get_mut(*i)? = Token::QualifiedIdent {
            qualifier,
            name: col.clone(),
        };
    }
    Some(out)
}

/// `tokens` が裸または修飾つきの列参照 1 個か。
pub(crate) fn is_column_ref(tokens: &[Token]) -> bool {
    match tokens {
        [Token::QualifiedIdent { .. }] => true,
        [Token::Ident(n)] => !is_syntax_word(n) && !is_literal_word(n),
        _ => false,
    }
}

/// 非修飾の `unnest` 引数 `arg`（裸の列 1 個）の修飾形。修飾済み・決められない場合は `None`。
pub(crate) fn qualify_unnest_arg(
    arg: &[Token],
    bound: &LateralOuterRef,
    left: &[TableRef],
) -> Option<Vec<Token>> {
    let [Token::Ident(_)] = arg else {
        return None;
    };
    let rel = left.get(bound.rel_index)?;
    let q = rel.exposed_name();
    if q.is_empty()
        || !q.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        || left.iter().filter(|r| r.matches_qualifier(q)).count() != 1
    {
        return None;
    }
    Some(vec![Token::QualifiedIdent {
        qualifier: q.to_string(),
        name: bound.column.clone(),
    }])
}

/// `unnest` の引数 1 つ分のトークン列 `arg` を左側 relation の列 1 つへ束縛する（Issue #3360。設計記録
/// L19。複数引数は呼び出し側が引数ごとに呼ぶ）。受理するのは左側 relation の列の裸の参照 1 個（修飾あり、
/// または左側にだけある非修飾名）だけで、式・定数は固定文言の `0A000`、引数なしは `42883`
/// （PostgreSQL 17.12 と照合済み）。
/// 修飾子が左側に無いのは `42P01`、列が無いのは `42703`、複数の左側 relation に同名があるのは `42702`
/// （本文の束縛 [`bind_lateral_body`] と同じ規則）。`reject_left_ref` は RIGHT／FULL で、左側 relation を
/// 参照した時点で `42P10`。外側の値は SQL 文字列・トークン列へ連結せず、列の位置（[`LateralOuterRef`]）だけを返す。
pub(crate) fn bind_lateral_unnest_arg<F>(
    arg: &[Token],
    left: &[TableRef],
    columns: &mut F,
    reject_left_ref: bool,
    mode: LateralBindMode,
) -> Result<LateralOuterRef, SqlSurfaceError>
where
    F: FnMut(&TableRef) -> Result<Option<Vec<String>>, SqlSurfaceError>,
{
    let mut lc = LeftCols {
        left,
        columns,
        cache: vec![None; left.len()],
    };
    match arg {
        [] => Err(SqlSurfaceError::undefined_function(
            "function unnest() does not exist",
        )),
        [Token::QualifiedIdent { qualifier, name }] => {
            let ridx = left
                .iter()
                .position(|r| r.matches_qualifier(qualifier))
                .ok_or_else(|| SqlSurfaceError::undefined_table(qualifier))?;
            if reject_left_ref {
                return Err(SqlSurfaceError::LateralReferenceInvalidJoinType);
            }
            let col = match lc.get(ridx)? {
                Some(cols) => match find_left_col(cols, name, mode)? {
                    Some(col) => col,
                    None => return Err(SqlSurfaceError::undefined_column(name.clone())),
                },
                None if mode == LateralBindMode::DependenciesOnly => name.clone(),
                None => return Err(unresolvable_left_columns()),
            };
            Ok(LateralOuterRef {
                rel_index: ridx,
                column: col,
            })
        }
        [Token::Ident(n)] if !is_syntax_word(n) && !is_literal_word(n) => {
            let mut hit: Option<LateralOuterRef> = None;
            let mut all_known = true;
            let mut first_unknown: Option<usize> = None;
            for ridx in 0..left.len() {
                let cols = lc.get(ridx)?;
                all_known &= cols.is_some();
                if cols.is_none() && first_unknown.is_none() {
                    first_unknown = Some(ridx);
                }
                let col = match cols {
                    Some(cols) => find_left_col(cols, n, mode)?,
                    None => None,
                };
                if let Some(column) = col {
                    if hit.is_some() {
                        return Err(SqlSurfaceError::AmbiguousColumn { name: n.clone() });
                    }
                    hit = Some(LateralOuterRef {
                        rel_index: ridx,
                        column,
                    });
                }
            }
            match hit {
                Some(_) if reject_left_ref => Err(SqlSurfaceError::LateralReferenceInvalidJoinType),
                Some(r) => Ok(r),
                None if !all_known => match (mode, first_unknown) {
                    (LateralBindMode::DependenciesOnly, Some(_)) if reject_left_ref => {
                        Err(SqlSurfaceError::LateralReferenceInvalidJoinType)
                    }
                    (LateralBindMode::DependenciesOnly, Some(rel_index)) => Ok(LateralOuterRef {
                        rel_index,
                        column: n.clone(),
                    }),
                    _ => Err(unresolvable_left_columns()),
                },
                None => Err(SqlSurfaceError::undefined_column(n.clone())),
            }
        }
        _ => Err(SqlSurfaceError::feature_not_supported(
            "unnest in FROM supports only columns of a preceding relation as its arguments",
        )),
    }
}

/// 相関 LATERAL の実行形（Issue #3322。設計記録 L2）。内側を「外側参照を含まない基底」と
/// 「外側タプルごとに適用する後処理」の 2 つの本文へ分ける。
pub(crate) struct ExecutionBodies {
    /// `SELECT <参照される内側の列> FROM <内側> [WHERE <外側参照を含まない連言>]`。tail は持たない。
    pub(crate) base: Vec<Token>,
    /// 元の投影・`ORDER BY`・`LIMIT`・`OFFSET` を基底の名前の relation へ適用する本文。
    pub(crate) post: Vec<Token>,
}

fn star_unsupported() -> SqlSurfaceError {
    SqlSurfaceError::feature_not_supported(
        "SELECT * in a LATERAL subquery referencing outer columns is not supported yet",
    )
}

/// 相関 LATERAL の本文（`body`。内側の別名除去済みで、外側参照を含む連言は取り除かれている）を
/// 基底本文と後処理本文へ分ける。`base_name` は基底の合成 CTE 名、`inner_cols` は内側 relation の
/// 列名（正規の綴り。疑似列 `id` を含みうる）、`correlated_body` は取り除いた連言の本文
/// （[`BoundBody::correlated_body`] を正規化したもの）。基底の投影は、本文のどこかで参照される内側の
/// 列だけにする（参照されない VECTOR 列などを実体化しない）。走査は反復処理・添字は `get()`。
pub(crate) fn split_for_execution(
    body: &[Token],
    base_name: &str,
    inner_cols: &[String],
    correlated_body: &[Token],
) -> Result<ExecutionBodies, SqlSurfaceError> {
    let Some(from_idx) = find_top_from(body) else {
        return Err(star_unsupported());
    };
    let projection = body.get(1..from_idx).unwrap_or(&[]);
    if projection
        .iter()
        .any(|t| matches!(t, Token::Punct('*') | Token::QualifiedStar { .. }))
    {
        return Err(star_unsupported());
    }
    let probe_end = body.len().min(from_idx.saturating_add(5));
    let Some((_inner_ref, consumed)) = body
        .get(from_idx.saturating_add(1)..probe_end)
        .and_then(probe_from_table_ref)
    else {
        return Err(unresolvable_left_columns());
    };
    let item_end = from_idx.saturating_add(1).saturating_add(consumed);
    let from_item = body
        .get(from_idx.saturating_add(1)..item_end)
        .unwrap_or(&[]);
    let (base_where, tail): (&[Token], &[Token]) = match find_where(body) {
        Some((ws, we)) => (
            body.get(ws..we).unwrap_or(&[]),
            body.get(we..).unwrap_or(&[]),
        ),
        None => (&[], body.get(item_end..).unwrap_or(&[])),
    };
    // 参照される内側の列: 投影・tail・取り除いた連言（WHERE より後）の識別子。
    let corr_conj: &[Token] = match find_where(correlated_body) {
        Some((ws, we)) => correlated_body.get(ws..we).unwrap_or(&[]),
        None => &[],
    };
    let referenced = |col: &String| {
        projection
            .iter()
            .chain(tail.iter())
            .chain(corr_conj.iter())
            // 引用の印を持つ列名（`DISTINCT ON` のキー位置の `"true"` 等）も参照に数える。
            .any(|t| {
                matches!(t, Token::Ident(n) | Token::QuotedNull(n) | Token::QuotedBoolWord(n)
                if n.eq_ignore_ascii_case(col))
            })
    };
    let mut cols: Vec<&String> = inner_cols.iter().filter(|c| referenced(c)).collect();
    if cols.is_empty() {
        if let Some(first) = inner_cols.first() {
            cols.push(first);
        } else {
            return Err(unresolvable_left_columns());
        }
    }
    let mut base: Vec<Token> = vec![Token::Keyword(Keyword::Select)];
    for (n, c) in cols.iter().enumerate() {
        if n > 0 {
            base.push(Token::Punct(','));
        }
        base.push(Token::Ident((*c).clone()));
    }
    base.push(Token::Keyword(Keyword::From));
    base.extend_from_slice(from_item);
    base.extend_from_slice(base_where);
    let mut post: Vec<Token> = body.get(..from_idx).unwrap_or(&[]).to_vec();
    post.push(Token::Keyword(Keyword::From));
    post.push(Token::Ident(base_name.to_string()));
    post.extend_from_slice(tail);
    Ok(ExecutionBodies { base, post })
}

/// LATERAL の本文の `FROM` の別名（`FROM docs x`・`FROM docs AS x`）を落とす。内側の別名による修飾は
/// 束縛・正規化（[`bind_lateral_body`]・`qualified_column`）で解決済みで、CTE 本文のパーサーは本文の
/// `FROM` に別名を受け付けないため、解決のあとで取り除く。別名が無ければ入力をそのまま返す。
pub(crate) fn strip_inner_alias(body: Vec<Token>) -> Vec<Token> {
    let Some(from_idx) = find_top_from(&body) else {
        return body;
    };
    let probe_end = body.len().min(from_idx.saturating_add(5));
    let Some((inner_ref, consumed)) = body
        .get(from_idx.saturating_add(1)..probe_end)
        .and_then(probe_from_table_ref)
    else {
        return body;
    };
    if inner_ref.alias().is_none() {
        return body;
    }
    let item_end = from_idx.saturating_add(1).saturating_add(consumed);
    let alias_at = item_end.saturating_sub(1);
    let has_as = alias_at
        .checked_sub(1)
        .and_then(|p| body.get(p))
        .is_some_and(|t| matches!(t, Token::Ident(n) if n.eq_ignore_ascii_case("AS")));
    let cut_from = if has_as {
        alias_at.saturating_sub(1)
    } else {
        alias_at
    };
    let mut out: Vec<Token> = body.get(..cut_from).unwrap_or(&[]).to_vec();
    out.extend_from_slice(body.get(item_end..).unwrap_or(&[]));
    out
}

/// 取り除く連言の内側の識別子を、内側の列集合に対して検査する（`42703`／`42P01`）。連言に
/// サブクエリがあれば `0A000`（内側の識別子の所属を静的に決められないため）。
fn check_dropped_conjunct(
    toks: &[Token],
    s: usize,
    e: usize,
    inner_ref: &TableRef,
    inner_cols: Option<&[String]>,
) -> Result<(), SqlSurfaceError> {
    let seg = toks.get(s..e).unwrap_or(&[]);
    if seg
        .iter()
        .any(|t| matches!(t, Token::Keyword(Keyword::Select)))
    {
        return Err(SqlSurfaceError::feature_not_supported(
            "a subquery in a LATERAL correlated predicate is not supported",
        ));
    }
    for (off, t) in seg.iter().enumerate() {
        let i = s.saturating_add(off);
        match t {
            Token::QualifiedIdent { qualifier, name } => {
                if is_non_column_position(toks, i) {
                    continue;
                }
                if !inner_ref.matches_qualifier(qualifier) {
                    return Err(SqlSurfaceError::undefined_table(qualifier.clone()));
                }
                if inner_cols.is_some_and(|ic| !has_col(ic, name)) {
                    return Err(SqlSurfaceError::undefined_column(name.clone()));
                }
            }
            Token::Ident(n) => {
                if parse_lateral_ref_placeholder(n).is_some()
                    || is_syntax_word(n)
                    || is_literal_word(n)
                    || is_non_column_position(toks, i)
                {
                    continue;
                }
                if inner_cols.is_some_and(|ic| !has_col(ic, n)) {
                    return Err(SqlSurfaceError::undefined_column(n.clone()));
                }
            }
            _ => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sql::lexer::tokenize;

    fn cols_of(t: &TableRef) -> Result<Option<Vec<String>>, SqlSurfaceError> {
        Ok(match t.table() {
            "docs" => Some(vec!["id".into(), "lang".into(), "title".into()]),
            "other" => Some(vec!["id".into(), "k".into(), "lang".into()]),
            "people" => Some(vec!["id".into(), "user".into(), "current_user".into()]),
            "opaque" => None,
            _ => None,
        })
    }

    fn bind(sql: &str, left: &[TableRef]) -> Result<BoundBody, SqlSurfaceError> {
        let toks = tokenize(sql).expect("tokenize");
        bind_lateral_body(&toks, left, &mut cols_of, false, LateralBindMode::Resolve)
    }

    fn d() -> TableRef {
        TableRef::with_alias("docs", "d")
    }

    #[test]
    fn bare_outer_refs_are_qualified_with_the_left_alias() {
        let b = bind(
            "SELECT lang FROM other x WHERE x.k = title ORDER BY lang",
            &[d()],
        )
        .expect("bind");
        let q = b.qualified.expect("qualified");
        assert!(q.contains(&Token::QualifiedIdent {
            qualifier: "d".into(),
            name: "title".into()
        }));
        // 内側の別名と衝突する修飾子では書き換えない。
        let x = TableRef::with_alias("docs", "x");
        let b = bind("SELECT lang FROM other x WHERE x.k = title", &[x]).expect("bind");
        assert!(b.qualified.is_none());
        // 非修飾の外側参照が無ければ書き換えない。
        let b = bind("SELECT lang FROM other x WHERE x.k = d.id", &[d()]).expect("bind");
        assert!(b.qualified.is_none());
    }

    #[test]
    fn unnest_bare_arg_is_qualified() {
        let toks = tokenize("title").expect("tokenize");
        let r = bind_arg("title", &[d()], false).expect("bind");
        let q = qualify_unnest_arg(&toks, &r, &[d()]).expect("qualified");
        assert_eq!(
            q,
            vec![Token::QualifiedIdent {
                qualifier: "d".into(),
                name: "title".into()
            }]
        );
        let toks = tokenize("d.title").expect("tokenize");
        assert!(qualify_unnest_arg(&toks, &r, &[d()]).is_none());
    }

    fn bind_arg(
        sql: &str,
        left: &[TableRef],
        reject: bool,
    ) -> Result<LateralOuterRef, SqlSurfaceError> {
        let toks = tokenize(sql).expect("tokenize");
        bind_lateral_unnest_arg(&toks, left, &mut cols_of, reject, LateralBindMode::Resolve)
    }

    /// 依存先列挙（`DependenciesOnly`）でも、列集合を引けない左側への非修飾参照は RIGHT／FULL で `42P10`。
    #[test]
    fn unnest_dependencies_only_unqualified_unknown_rejects_left_ref() {
        let left = [TableRef::with_alias("opaque", "o")];
        let toks = tokenize("x").expect("tokenize");
        let run = |reject| {
            bind_lateral_unnest_arg(
                &toks,
                &left,
                &mut cols_of,
                reject,
                LateralBindMode::DependenciesOnly,
            )
        };
        assert_eq!(run(true).expect_err("reject").wire_code(), "42P10");
        let r = run(false).expect("deps");
        assert_eq!((r.rel_index, r.column.as_str()), (0, "x"));
    }

    /// Issue #3360: `unnest` の引数は左側の列の裸の参照 1 個だけ。SQLSTATE は本文の束縛と同じ規則。
    #[test]
    fn unnest_argument_binds_a_single_left_column() {
        let left = [d()];
        let r = bind_arg("d.lang", &left, false).expect("qualified");
        assert_eq!((r.rel_index, r.column.as_str()), (0, "lang"));
        let r = bind_arg("title", &left, false).expect("unqualified");
        assert_eq!((r.rel_index, r.column.as_str()), (0, "title"));
        assert_eq!(
            bind_arg("zz.lang", &left, false)
                .expect_err("q")
                .wire_code(),
            "42P01"
        );
        assert_eq!(
            bind_arg("d.nope", &left, false).expect_err("c").wire_code(),
            "42703"
        );
        assert_eq!(
            bind_arg("nope", &left, false).expect_err("c").wire_code(),
            "42703"
        );
        assert_eq!(
            bind_arg("", &left, false).expect_err("none").wire_code(),
            "42883"
        );
        for sql in [
            "d.lang, d.title",
            "d.lang || d.title",
            "1",
            "'x'",
            "d.lang + 1",
        ] {
            assert_eq!(
                bind_arg(sql, &left, false).expect_err(sql).wire_code(),
                "0A000",
                "{sql}"
            );
        }
        // RIGHT／FULL は左側の参照の時点で `42P10`。
        assert_eq!(
            bind_arg("d.lang", &left, true).expect_err("r").wire_code(),
            "42P10"
        );
        assert_eq!(
            bind_arg("lang", &left, true).expect_err("r").wire_code(),
            "42P10"
        );
        // 複数の左側 relation に同名があれば `42702`。列集合を返せない relation は `0A000`。
        let two = [d(), TableRef::with_alias("other", "o")];
        assert_eq!(
            bind_arg("lang", &two, false).expect_err("a").wire_code(),
            "42702"
        );
        assert_eq!(bind_arg("k", &two, false).expect("k").rel_index, 1);
        let opaque = [TableRef::with_alias("opaque", "q")];
        assert_eq!(
            bind_arg("q.x", &opaque, false).expect_err("o").wire_code(),
            "0A000"
        );
        assert_eq!(
            bind_arg("x", &opaque, false).expect_err("o").wire_code(),
            "0A000"
        );
    }

    #[test]
    fn value_function_keywords_are_not_unknown_columns() {
        let left = [d()];
        for sql in [
            "SELECT CURRENT_DATE AS today FROM docs x LIMIT 1",
            "SELECT current_timestamp AS t FROM docs x LIMIT 1",
            "SELECT CURRENT_TIMESTAMP(3) AS t, LOCALTIME AS l FROM docs x LIMIT 1",
        ] {
            let toks = tokenize(sql).expect("tokenize");
            for reject in [false, true] {
                bind_lateral_body(&toks, &left, &mut cols_of, reject, LateralBindMode::Resolve)
                    .expect(sql);
            }
        }
    }

    #[test]
    fn right_full_order_by_output_alias_is_not_an_unknown_column() {
        let toks = tokenize("SELECT title AS b FROM docs x ORDER BY b LIMIT 1").expect("tokenize");
        let left = [TableRef::with_alias("other", "o")];
        // 出力別名 `b` は物理列ではないが、RIGHT／FULL（reject_left_ref）でも 42703 にしない。
        bind_lateral_body(&toks, &left, &mut cols_of, true, LateralBindMode::Resolve)
            .expect("alias resolves");
        let toks = tokenize("SELECT title FROM docs x ORDER BY b LIMIT 1").expect("tokenize");
        let err = bind_lateral_body(&toks, &left, &mut cols_of, true, LateralBindMode::Resolve)
            .expect_err("42703");
        assert_eq!(err.wire_code(), "42703");
    }

    #[test]
    fn right_full_order_by_alias_wins_over_same_named_left_column() {
        // 左側 `other` に列 `k` があっても、ORDER BY の別名 `k` は出力別名として解決する。
        let toks = tokenize("SELECT title AS k FROM docs x ORDER BY k LIMIT 1").expect("tokenize");
        let left = [TableRef::with_alias("other", "o")];
        bind_lateral_body(&toks, &left, &mut cols_of, true, LateralBindMode::Resolve)
            .expect("alias wins");
    }

    #[test]
    fn right_full_alias_does_not_hide_unknown_column_in_where() {
        let left = [TableRef::with_alias("other", "o")];
        // CAST の AS やテーブル別名は出力別名ではなく、WHERE の別名は列ではない。
        let toks = tokenize(
            "SELECT CAST(title AS t) FROM docs x WHERE t = 'a' AND lang = o.k ORDER BY id",
        )
        .expect("tokenize");
        let err = bind_lateral_body(&toks, &left, &mut cols_of, true, LateralBindMode::Resolve)
            .expect_err("42703");
        assert_eq!(err.wire_code(), "42703");
        let toks = tokenize("SELECT title AS t FROM docs x WHERE t = 'a' AND lang = o.k")
            .expect("tokenize");
        let err = bind_lateral_body(&toks, &left, &mut cols_of, true, LateralBindMode::Resolve)
            .expect_err("42703");
        assert_eq!(err.wire_code(), "42703");
    }

    #[test]
    fn no_outer_reference_leaves_body_unchanged() {
        let b = bind("SELECT lang FROM docs WHERE title = 'x'", &[d()]).expect("bind");
        assert!(!b.binding.is_correlated());
        assert_eq!(
            b.tokens,
            tokenize("SELECT lang FROM docs WHERE title = 'x'").expect("t")
        );
    }

    #[test]
    fn qualified_outer_reference_is_bound_and_conjunct_dropped() {
        let b = bind(
            "SELECT lang FROM other o WHERE o.k = d.lang AND o.k = 'x'",
            &[d()],
        )
        .expect("bind");
        assert_eq!(
            b.binding.outer_refs,
            vec![LateralOuterRef {
                rel_index: 0,
                column: "lang".into()
            }]
        );
        assert_eq!(
            b.tokens,
            tokenize("SELECT lang FROM other o WHERE o.k = 'x'").expect("t")
        );
    }

    #[test]
    fn left_columns_named_like_session_functions_are_bound_as_outer_refs() {
        // 引用付きの `"user"` 等は通常の識別子。裸の語はセッションの値で、左の列を読まない。
        let p = TableRef::with_alias("people", "p");
        for col in ["user", "current_user"] {
            let sql = format!("SELECT lang FROM other WHERE k = \"{col}\"");
            let b = bind(&sql, std::slice::from_ref(&p)).expect("bind");
            assert!(b.binding.is_correlated(), "{col} must bind as outer ref");
            let sql = format!("SELECT lang FROM other WHERE k = {col}");
            let b = bind(&sql, std::slice::from_ref(&p)).expect("bind");
            assert!(!b.binding.is_correlated(), "bare {col} is not a column");
        }
    }

    #[test]
    fn unqualified_name_only_in_left_is_outer_and_inner_wins_on_tie() {
        let b = bind("SELECT k FROM other WHERE k = title", &[d()]).expect("bind");
        assert!(b.binding.is_correlated());
        let b = bind("SELECT k FROM other WHERE k = lang", &[d()]).expect("bind");
        assert!(!b.binding.is_correlated(), "inner column shadows outer");
    }

    #[test]
    fn unqualified_name_in_two_left_relations_is_42702() {
        let left = [d(), TableRef::with_alias("other", "e")];
        // `title` は docs だけ、`k` は other だけ。`id` は両方にあり、内側の `third` には無い。
        let toks = tokenize("SELECT a FROM third t WHERE a = id").expect("t");
        let mut cols = |t: &TableRef| -> Result<Option<Vec<String>>, SqlSurfaceError> {
            Ok(match t.table() {
                "third" => Some(vec!["a".into()]),
                _ => cols_of(t)?,
            })
        };
        let err = bind_lateral_body(&toks, &left, &mut cols, false, LateralBindMode::Resolve)
            .expect_err("ambiguous");
        assert_eq!(err.wire_code(), "42702");
    }

    #[test]
    fn unknown_inner_columns_skip_unqualified_inference() {
        // 内側の列集合が不明なら非修飾名を外側参照と推定しない（後段の検証に任せる）。
        let b = bind("SELECT x FROM opaque WHERE x = title", &[d()]).expect("bind");
        assert!(!b.binding.is_correlated());
    }

    #[test]
    fn missing_outer_column_is_42703() {
        let err = bind("SELECT lang FROM other o WHERE o.k = d.nope", &[d()])
            .expect_err("missing column");
        assert_eq!(err.wire_code(), "42703");
    }

    #[test]
    fn unknown_left_relation_columns_fail_closed() {
        let err = bind(
            "SELECT lang FROM other o WHERE o.k = z.x",
            &[TableRef::with_alias("opaque", "z")],
        )
        .expect_err("opaque");
        assert_eq!(err.wire_code(), "0A000");
    }

    #[test]
    fn outer_reference_outside_where_is_0a000() {
        for sql in [
            "SELECT d.lang FROM other o",
            "SELECT k FROM other o ORDER BY d.lang",
            "SELECT k FROM other o WHERE o.k = 'x' ORDER BY title",
            "SELECT k FROM other o WHERE o.k IN (SELECT 1 FROM other p WHERE p.k = d.lang)",
        ] {
            let err = bind(sql, &[d()]).expect_err(sql);
            assert_eq!(err.wire_code(), "0A000", "{sql}");
        }
    }

    #[test]
    fn inner_identifier_in_dropped_conjunct_is_checked() {
        let err = bind("SELECT k FROM other o WHERE nope = d.lang", &[d()]).expect_err("42703");
        assert_eq!(err.wire_code(), "42703");
        let err = bind("SELECT k FROM other o WHERE zz.k = d.lang", &[d()]).expect_err("42P01");
        assert_eq!(err.wire_code(), "42P01");
    }

    #[test]
    fn or_keeps_whole_where_as_one_conjunct() {
        let b = bind(
            "SELECT k FROM other o WHERE o.k = 'a' OR o.k = d.lang",
            &[d()],
        )
        .expect("bind");
        assert!(b.binding.is_correlated());
        assert_eq!(b.tokens, tokenize("SELECT k FROM other o").expect("t"));
    }

    #[test]
    fn inner_alias_is_stripped_after_resolution() {
        for (sql, want) in [
            (
                "SELECT k FROM other o WHERE k = 1",
                "SELECT k FROM other WHERE k = 1",
            ),
            ("SELECT k FROM other AS o", "SELECT k FROM other"),
            ("SELECT k FROM other", "SELECT k FROM other"),
        ] {
            let got = strip_inner_alias(tokenize(sql).expect("t"));
            assert_eq!(got, tokenize(want).expect("t"), "{sql}");
        }
    }

    #[test]
    fn reserved_name_never_appears_in_remaining_body() {
        let b = bind("SELECT k FROM other o WHERE d.title = o.k", &[d()]).expect("bind");
        assert!(!b
            .tokens
            .iter()
            .any(|t| matches!(t, Token::Ident(n) if parse_lateral_ref_placeholder(n).is_some())));
    }
    fn split(sql: &str) -> (Vec<Token>, Vec<Token>) {
        let b = bind(sql, &[d()]).expect("bind");
        let inner_cols: Vec<String> = vec!["id".into(), "k".into(), "lang".into()];
        let norm = |t: Vec<Token>| {
            strip_inner_alias(
                crate::sql::qualified_column::normalize_single_table_qualifiers(&t)
                    .expect("normalize")
                    .into_owned(),
            )
        };
        let tokens = norm(b.tokens);
        let corr = norm(b.correlated_body.expect("correlated"));
        let bodies =
            split_for_execution(&tokens, "?derived0_base", &inner_cols, &corr).expect("split");
        (bodies.base, bodies.post)
    }

    #[test]
    fn correlated_conjuncts_are_kept_with_reserved_names_for_execution() {
        let b = bind(
            "SELECT lang FROM other o WHERE o.k = d.lang AND o.k = 'x' AND o.lang = d.title",
            &[d()],
        )
        .expect("bind");
        let corr = b.correlated_body.expect("correlated body");
        let idents: Vec<&str> = corr
            .iter()
            .filter_map(|t| match t {
                Token::Ident(n) => Some(n.as_str()),
                _ => None,
            })
            .collect();
        assert!(idents.contains(&lateral_ref_placeholder(0, "lang").as_str()));
        assert!(idents.contains(&lateral_ref_placeholder(0, "title").as_str()));
        // 取り除かれた連言だけが残り、非相関の `o.k = 'x'` は含まれない。
        assert!(!corr
            .iter()
            .any(|t| matches!(t, Token::StringLiteral(s) if s == "x")));
        // 外側参照が無い本文には相関本文が無い。
        assert!(bind("SELECT lang FROM other WHERE k = 'x'", &[d()])
            .expect("bind")
            .correlated_body
            .is_none());
    }

    #[test]
    fn or_and_between_stay_one_correlated_conjunct() {
        let b = bind(
            "SELECT lang FROM other o WHERE o.k = 'x' OR o.lang = d.lang",
            &[d()],
        )
        .expect("bind");
        // 深さ 0 の OR があると全体が 1 連言で、非相関の部分も本文から取り除かれる。
        assert_eq!(b.tokens, tokenize("SELECT lang FROM other o").expect("t"));
        let corr = b.correlated_body.expect("correlated");
        assert!(corr
            .iter()
            .any(|t| matches!(t, Token::StringLiteral(s) if s == "x")));
    }

    #[test]
    fn split_for_execution_separates_base_and_post() {
        let (base, post) = split(
            "SELECT lang FROM other o WHERE o.k = d.lang AND o.k = 'x' ORDER BY o.lang LIMIT 1",
        );
        // 基底は参照される列（`k`・`lang`）だけを投影し、非相関の WHERE を残して tail を持たない。
        assert_eq!(
            base,
            tokenize("SELECT k, lang FROM other WHERE k = 'x'").expect("t")
        );
        // 後処理は元の投影・tail を基底の名前の relation へ適用する。
        let mut expected = tokenize("SELECT lang FROM").expect("t");
        expected.push(Token::Ident("?derived0_base".into()));
        expected.extend(tokenize("ORDER BY lang LIMIT 1").expect("t"));
        assert_eq!(post, expected);
    }

    #[test]
    fn split_without_remaining_where_has_no_base_where() {
        let (base, _post) = split("SELECT lang FROM other o WHERE o.k = d.lang");
        assert_eq!(base, tokenize("SELECT k, lang FROM other").expect("t"));
    }

    #[test]
    fn select_star_is_rejected_for_execution() {
        let b = bind("SELECT * FROM other o WHERE o.k = d.lang", &[d()]).expect("bind");
        let inner_cols: Vec<String> = vec!["id".into(), "k".into(), "lang".into()];
        let tokens = strip_inner_alias(b.tokens);
        let corr = strip_inner_alias(b.correlated_body.expect("correlated"));
        let err = split_for_execution(&tokens, "?d_base", &inner_cols, &corr)
            .err()
            .expect("star");
        assert_eq!(err.wire_code(), "0A000");
    }
}
