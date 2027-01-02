//! 実行の段で解析する問い合わせ（部分クエリ・カーソルの問い合わせ）の読み取り権限（SQL-40・RLS-12。
//! 設計は `docs/design/privilege-check-paths.md`「実行する構文木から集める対象」）。
//!
//! 部分クエリの本体は字句列のまま運ばれ、`sql::subquery` が実行の段で解析する。検査の対象をそろえるため 2 か所で使う。
//! - 収集（[`deferred_relation_names`]）: 入口の権限ゲートが、後で解析される本体を同じ構文解析に通し、解決した表の名前を
//!   検査の対象へ足す。列単位の要求はここで決まる（文全体の字句列から求める。`columns.rs`）。
//! - 実行時の検査（[`DeferredBodies`]）: `sql::subquery` が本体を解析できる唯一の口。解析が直接解決した表の `SELECT` を、
//!   実行と同じ読み取り源の ACL で確かめてから文を返す。足りなければ `42501`。
//!
//! 誰の権限で読むかは [`ReadRights`] を引数で渡す（スレッドや大域の状態に置かない。関数の本体など別の文は、
//! 自分の実行の入口で [`ReadRights::Caller`] から始まる）。

use std::cell::RefCell;

use super::columns::{ColumnSpec, Want};
use super::read::{
    evaluate_expanded_in_txn, evaluate_in_txn, recorded_relation_names, settled_without_acl,
    AclSource,
};
use super::writer_recheck::note_executed_views;
use super::Principal;
use crate::catalog::privilege::PRIV_SELECT;
use crate::catalog::ViewWriteSnapshot;
use crate::nesting_limits::NestingLimits;
use crate::sql::allowlist::{
    validate_sql_tokens_with_subquery_ctx_limits, SqlSurfaceError, Statement, TableLookup,
};
use crate::sql::lexer::{Keyword, Token};
use crate::sql::mode::SessionState;
use crate::sql::temp_catalog::{
    ExpandedView, RelationHits, SessionRelationLookup, SessionTempCatalog,
};
use crate::storage::read_source::ReadSource;
use crate::storage::Storage;

/// 文（または文の一部）を誰の権限で読むか。既定は無く、実行の入口が必ず選ぶ。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReadRights {
    /// 文の実行者。直接参照する表の `SELECT` を実行者のロールで判定する。
    Caller,
    /// カタログに保存された定義（ビュー・マテリアライズドビュー）の本文。本文の中の表は実行者に要求しない。ビューは参照する
    /// 時点でビュー自身の `SELECT` と、本文の表への所有者の `SELECT`（[`super::view_body`]）を、マテリアライズドビューは所有者の
    /// `SELECT` を、本文を実行する前に判定済み。
    StoredDefinition,
    /// セッションが所有する一時表だけを持つコアでの実行。永続の表はこのコアから見えない。
    SessionOwned,
}

/// 展開したビューを、占有の後の判定へ渡す処理（読み取り源の型を消す）。
type Note<'a> = Box<dyn Fn(Vec<ExpandedView>) + 'a>;

/// 実行と同じ読み取り源で権限を判定する処理（読み取り源の型を消す）。引数は表の名前・その本体の字句列・展開したビュー。
type Evaluate<'a> =
    Box<dyn Fn(&[String], &[Token], &[ExpandedView]) -> Result<(), SqlSurfaceError> + 'a>;

/// 部分クエリの本体を解析する口。表の有無だけを引ける [`TableLookup`] は実装せず、[`Self::parse`] だけを公開するので、
/// 検査を通らずに本体を解析する経路は作れない。
pub(crate) struct DeferredBodies<'a> {
    catalog: &'a Storage,
    /// 判定の要らない主体・権限では `None`（作るときに一度だけ決まる）。
    evaluate: Option<Evaluate<'a>>,
    /// 一時表でない読み取りが持つ。保存された定義の本文の中の部分クエリも、ここで展開するので控える。
    note: Option<Note<'a>>,
    /// 判定済みの本体。同じ本体を分類・検証・実行で解析し直しても、ACL は 1 回しか引かない。
    passed: RefCell<Vec<PassedBody>>,
}

/// [`DeferredBodies`] が判定した本体。`expanded` が違えば、字句列が同じでも実行する本文が違うので、判定し直す。
#[derive(PartialEq)]
struct PassedBody {
    names: Vec<String>,
    tokens: Vec<Token>,
    expanded: Vec<ExpandedView>,
}

/// [`DeferredBodies`] が覚える判定済みの本体の数の上限（超えた分は毎回判定する）。
const MAX_REMEMBERED_BODIES: usize = 64;

/// 収集で数える問い合わせの入れ子の上限。部分クエリ・`WITH` の入れ子の上限（どちらも 4）と派生表を重ねた形を含む。
const MAX_COLLECTED_NESTING: usize = 32;

impl<'a> DeferredBodies<'a> {
    /// `rights` の権限で `src` を読む文のための口を作る。`session` の現在ロールが [`ReadRights::Caller`] の主体になる。
    pub(crate) fn new<R: ReadSource>(
        catalog: &'a Storage,
        src: &'a R,
        tenant: &'a str,
        session: &SessionState,
        rights: ReadRights,
    ) -> Result<Self, SqlSurfaceError> {
        let evaluate: Option<Evaluate<'a>> = match rights {
            ReadRights::StoredDefinition | ReadRights::SessionOwned => None,
            ReadRights::Caller => {
                let principal = Principal::from_session(session);
                if settled_without_acl(&principal, PRIV_SELECT)? {
                    None
                } else {
                    Some(Box::new(move |names, tokens, expanded| {
                        require_select_in_txn(&principal, src, tenant, names, tokens, expanded)
                    }))
                }
            }
        };
        // 定義の照合はロールに束縛しないセッションにも要るので、主体によらず控える。
        let note: Option<Note<'a>> = (rights != ReadRights::SessionOwned)
            .then(|| Box::new(move |views| note_executed_views(src, views)) as Note<'a>);
        Ok(Self {
            catalog,
            evaluate,
            note,
            passed: RefCell::new(Vec::new()),
        })
    }

    /// 単体テスト用の、権限を判定しない口。
    #[cfg(test)]
    pub(crate) fn unchecked_for_tests(catalog: &'a Storage) -> Self {
        Self {
            catalog,
            evaluate: None,
            note: None,
            passed: RefCell::new(Vec::new()),
        }
    }

    /// 本体 `tokens` を解析し、直接参照する表を読めることを確かめてから文を返す。
    pub(crate) fn parse(
        &self,
        tokens: &[Token],
        depth: usize,
        limits: NestingLimits,
    ) -> Result<Statement, SqlSurfaceError> {
        if self.evaluate.is_none() && self.note.is_none() {
            return validate_sql_tokens_with_subquery_ctx_limits(
                tokens,
                self.catalog,
                depth,
                limits,
            );
        }
        let hits = RelationHits::default();
        let no_temp = SessionTempCatalog::default();
        let lookup = SessionRelationLookup::new(self.catalog, &no_temp, hits.temp_cell())
            .with_recorded_names(&hits);
        let stmt = validate_sql_tokens_with_subquery_ctx_limits(tokens, &lookup, depth, limits)?;
        let body = PassedBody {
            names: hits.recorded_names(),
            tokens: tokens.to_vec(),
            expanded: hits.expanded_views(),
        };
        if self.passed.borrow().contains(&body) {
            return Ok(stmt);
        }
        if let Some(evaluate) = &self.evaluate {
            evaluate(&body.names, tokens, &body.expanded)?;
        }
        if let Some(note) = self.note.as_ref().filter(|_| !body.expanded.is_empty()) {
            note(body.expanded.clone());
        }
        let mut passed = self.passed.borrow_mut();
        if passed.len() < MAX_REMEMBERED_BODIES {
            passed.push(body);
        }
        Ok(stmt)
    }
}

/// 解析が直接解決した表 `names` の `SELECT` を `src` の ACL で判定する。列単位の付与は、本体が参照する表が 1 つなら本体に
/// 現れる名前の列、2 つ以上なら全列を要求する（入口のゲートと同じ `Scan` の規則。本体は文の一部なので、入口より多くは
/// 要求しない）。
fn require_select_in_txn<R: ReadSource>(
    principal: &Principal,
    src: &R,
    tenant: &str,
    names: &[String],
    tokens: &[Token],
    expanded: &[ExpandedView],
) -> Result<(), SqlSurfaceError> {
    let wants: Vec<Want> = names
        .iter()
        .flat_map(|n| Want::split(n, PRIV_SELECT, ColumnSpec::Scan))
        .collect();
    let names = recorded_relation_names(&wants)?;
    if names.is_empty() {
        return Ok(());
    }
    evaluate_expanded_in_txn(
        principal, src, tenant, &names, &wants, tokens, &names, expanded,
    )
}

/// カーソルの問い合わせが直接参照する表の `SELECT`（全列。入口のゲートの `DECLARE` と同じ要求）を、行を作る読み取り源
/// `src` の ACL で判定する。`names` は、同じ `src` での検証が直接解決した名前。
pub(crate) fn require_cursor_select_in_txn<R: ReadSource>(
    src: &R,
    tenant: &str,
    session: &SessionState,
    names: &[String],
) -> Result<(), SqlSurfaceError> {
    let principal = Principal::from_session(session);
    if settled_without_acl(&principal, PRIV_SELECT)? {
        return Ok(());
    }
    let wants: Vec<Want> = names
        .iter()
        .flat_map(|n| Want::all(n, PRIV_SELECT))
        .collect();
    let names = recorded_relation_names(&wants)?;
    if names.is_empty() {
        return Ok(());
    }
    evaluate_in_txn(&principal, src, tenant, &names, &wants, &[], &names)
}

/// 文 `tokens`（名前解決済み）に含まれる問い合わせのうち、最上位の解析が中を見ないものが直接参照する表の名前。
///
/// 括弧の中の問い合わせと、別の文の中に書かれた問い合わせ（`DECLARE ... FOR`・`INSERT INTO ...` など）を、実行の段と同じ
/// 構文解析に通して集める。利用者が書いた字句列だけを読むので、ビューの本文の表は含まない（展開中に引いた名前は
/// [`RelationHits::recorded_names`] が除く）。単独では解析できない本体は、解決できたところまでの名前を返し、文は拒否しない
/// （実行の段で [`DeferredBodies`] が判定する）。`WITH` の名前は、その位置から見えるものだけを除く。
pub(crate) fn deferred_relation_names(
    storage: &Storage,
    temp: &SessionTempCatalog,
    tokens: &[Token],
    acl_src: AclSource<'_>,
) -> Result<Vec<String>, SqlSurfaceError> {
    let spans = query_spans(tokens);
    if spans.is_empty() {
        return Ok(Vec::new());
    }
    match acl_src {
        AclSource::Latest => crate::sql::txn_overlay::with_unmarked_view_reads(storage, || {
            collect(storage, temp, tokens, &spans)
        }),
        AclSource::Snapshot(src) | AclSource::Begin(src) => {
            collect(&ViewWriteSnapshot::over(src), temp, tokens, &spans)
        }
        AclSource::Writer(src) | AclSource::WriterGuarded(src) => {
            collect(&ViewWriteSnapshot::over(src), temp, tokens, &spans)
        }
    }
}

fn collect(
    catalog: &impl TableLookup,
    temp: &SessionTempCatalog,
    tokens: &[Token],
    spans: &[(usize, usize)],
) -> Result<Vec<String>, SqlSurfaceError> {
    let ctes = crate::sql::relation_name::collect_cte_scopes(tokens);
    let mut out: Vec<String> = Vec::new();
    for &(start, end) in spans {
        let Some(body) = tokens.get(start..end) else {
            continue;
        };
        let hits = RelationHits::default();
        let lookup =
            SessionRelationLookup::new(catalog, temp, hits.temp_cell()).with_recorded_names(&hits);
        let parsed = validate_sql_tokens_with_subquery_ctx_limits(
            body,
            &lookup,
            0,
            NestingLimits::default(),
        );
        // 読み取りの失敗と中断は握りつぶさない。構文・名前の誤りは、同じ本体を解析する後の段が返す。
        if let Err(e @ (SqlSurfaceError::Internal { .. } | SqlSurfaceError::QueryCanceled { .. })) =
            parsed
        {
            return Err(e);
        }
        for name in hits.recorded_names() {
            let is_cte = ctes
                .iter()
                .any(|c| c.covers(start) && c.name.eq_ignore_ascii_case(&name));
            if !is_cte && !out.contains(&name) {
                out.push(name);
            }
        }
    }
    Ok(out)
}

/// 問い合わせの始まりになりうる語（`SELECT`・`WITH`）か。
fn starts_query(t: Option<&Token>) -> bool {
    match t {
        Some(Token::Keyword(Keyword::Select)) => true,
        Some(Token::Ident(w)) => w.eq_ignore_ascii_case("WITH"),
        _ => false,
    }
}

/// 括弧で囲まれた問い合わせと、`SELECT`・`WITH` 以外で始まる文の最上位にある問い合わせの範囲（開始, 終了の次）。
///
/// 範囲ごとに解析し直すので、手間は入れ子の深さに比例する。[`MAX_COLLECTED_NESTING`] より深い問い合わせは返さない
/// （構文解析の入れ子の上限を超えるため実行できず、実行の段が拒否する）。
fn query_spans(tokens: &[Token]) -> Vec<(usize, usize)> {
    let nested_in_statement = !starts_query(tokens.first());
    // 開いている括弧ごとの（中身の開始, 問い合わせか）。
    let mut open: Vec<(usize, bool)> = Vec::new();
    let mut nesting = 0usize;
    let mut out: Vec<(usize, usize)> = Vec::new();
    for (i, t) in tokens.iter().enumerate() {
        match t {
            Token::Punct('(') => {
                let start = i.saturating_add(1);
                let query = starts_query(tokens.get(start));
                nesting = nesting.saturating_add(usize::from(query));
                open.push((start, query));
            }
            Token::Punct(')') => {
                if let Some((start, true)) = open.pop() {
                    if nesting <= MAX_COLLECTED_NESTING {
                        out.push((start, i));
                    }
                    nesting = nesting.saturating_sub(1);
                }
            }
            _ if open.is_empty() && nested_in_statement && starts_query(Some(t)) => {
                out.push((i, tokens.len()));
            }
            _ => {}
        }
    }
    out
}

#[cfg(test)]
mod tests;
