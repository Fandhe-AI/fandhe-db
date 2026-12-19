//! PL/pgSQL の埋め込み SQL を、カタログを引かずに構造だけ解析する入口（Issue #2224・SQL-68。ADR D3）。
//!
//! `plpgsql::embedded` の定義時分類が使う。文全体（ルート）と、`colref_sink` が取り込んだサブクエリ
//! 本体の範囲（ルート上のスライス）を、文頭の語で既存の許可リスト解析（`sql::allowlist`）へ振り分ける。
//! 表は常に存在するものとして扱う（`StructuralOnlyLookup`）ので、結果は呼び出し時点のカタログに
//! 依存しない（PostgreSQL の late binding と同じく、名前の解決は呼び出し時の完全な検証が担う）。
//! 位置の記録（`colref_sink`）はアドレス基準のため、呼び出し側は**スライスをコピーせず**渡す。
//! 要約（文種・データ変更 CTE の有無）はここで解析木から取り出す。

use crate::recovery::required_op_id::LedgerMode;
use crate::sql::allowlist::{
    self, ParsedInsertTokens, SessionWith, SqlSurfaceError, StructuralOnlyLookup, TableLookup,
};
use crate::sql::lexer::Token;

/// 解析した 1 単位の要約。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct UnitSummary {
    pub(crate) kind: UnitKind,
    /// データ変更 CTE を含む最上位の `WITH` 文か（書き込みを伴う）。
    pub(crate) has_write_cte: bool,
}

/// 解析した文の種別。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UnitKind {
    Select,
    Insert,
    Update,
    Delete,
}

fn head_word(tokens: &[Token]) -> String {
    match tokens.first() {
        Some(Token::Ident(w)) => w.to_ascii_uppercase(),
        _ => String::new(),
    }
}

/// `tokens`（文全体、または文の中のサブクエリ範囲）を構造解析する。`depth` は 0 が文全体で、
/// 取り込み範囲ごとに 1 ずつ深くなる（サブクエリの入れ子上限の判定に使われる）。
/// `is_root` が偽のとき `WITH` 先頭は通常の問い合わせとして扱う（範囲はデータ変更 CTE の本文を
/// 単独では持たない）。エラーは下位の解析器のものをそのまま返す（文言の丸めは呼び出し側）。
pub(crate) fn parse_unit(
    tokens: &[Token],
    depth: usize,
    is_root: bool,
) -> Result<UnitSummary, SqlSurfaceError> {
    parse_unit_with_lookup(tokens, depth, is_root, &StructuralOnlyLookup)
}

/// [`parse_unit`] の本体。表の存在照会に使う `lookup` を呼び出し側が選べる（Issue #2219）。
/// `parse_unit` は構造専用の `StructuralOnlyLookup`（表は常に存在する）で呼ぶ薄い入口で、既存の挙動は
/// 変わらない。SQL 標準形の関数本体（`RETURN`・`BEGIN ATOMIC`）の定義時検証だけが、実カタログを引く
/// lookup を渡して名前を解決し、参照した表・ビューを記録する（`core::standard_body_binding`）。
pub(crate) fn parse_unit_with_lookup<L: TableLookup>(
    tokens: &[Token],
    depth: usize,
    is_root: bool,
    lookup: &L,
) -> Result<UnitSummary, SqlSurfaceError> {
    parse_unit_with_target(tokens, depth, is_root, lookup).map(|(summary, _)| summary)
}

/// [`parse_unit_with_lookup`] の本体。DML 文（`INSERT`・`UPDATE`・`DELETE`）では、解析器が確定した
/// 対象表名（存在確認前の名前）を併せて返す。`ONLY`・引用識別子の `"SET"` 等の綴りの扱いを自前で
/// 推定せず解析木から取るための入口（Issue #2219。`core::standard_body_binding` が依存辺と存在確認に使う）。
/// DML 以外の文は `None`。
pub(crate) fn parse_unit_with_target<L: TableLookup>(
    tokens: &[Token],
    depth: usize,
    is_root: bool,
    lookup: &L,
) -> Result<(UnitSummary, Option<String>), SqlSurfaceError> {
    let limits = crate::nesting_limits::NestingLimits::default();
    let ledger = LedgerMode::default();
    let summary = |kind| UnitSummary {
        kind,
        has_write_cte: false,
    };
    match head_word(tokens).as_str() {
        "INSERT" => {
            // 値の形・`INSERT ... SELECT` のどちらも構文は受理する（内側 SELECT は取り込み範囲として
            // 呼び出し側が再帰的に解析する）。
            let shape: ParsedInsertTokens =
                allowlist::parse_insert_any_shape_tokens_with_limit(tokens, ledger, None)?;
            let target = match shape {
                ParsedInsertTokens::Values(v) => v.table_name,
                ParsedInsertTokens::Select(v) => v.table_name,
            };
            Ok((summary(UnitKind::Insert), Some(target)))
        }
        "UPDATE" if allowlist::looks_like_update_from(tokens) => {
            let v = allowlist::validate_update_from_tokens_with_limits(
                tokens, ledger, false, limits, lookup,
            )?;
            Ok((
                summary(UnitKind::Update),
                Some(v.target.table().to_string()),
            ))
        }
        "UPDATE" => {
            let target = match allowlist::parse_update_form_shape_tokens_with_limits(
                tokens, ledger, limits,
            )? {
                allowlist::ValidatedUpdateForm::Single(v) => v.table_name,
                allowlist::ValidatedUpdateForm::Predicate(v) => v.table_name,
            };
            Ok((summary(UnitKind::Update), Some(target)))
        }
        "DELETE" if allowlist::looks_like_delete_using(tokens) => {
            let v = allowlist::validate_delete_using_tokens_with_limits(
                tokens, ledger, false, limits, lookup,
            )?;
            Ok((
                summary(UnitKind::Delete),
                Some(v.target.table().to_string()),
            ))
        }
        "DELETE" => {
            let target = match allowlist::parse_delete_statement_shape_tokens_with_limits(
                tokens, ledger, limits,
            )? {
                allowlist::DeleteStatement::SingleRow(v) => v.table_name,
                allowlist::DeleteStatement::Predicate(v) => v.table_name,
            };
            Ok((summary(UnitKind::Delete), Some(target)))
        }
        "WITH" if is_root => {
            match allowlist::validate_session_with_tokens(tokens, lookup, depth, limits, ledger)? {
                SessionWith::Statement(_) => Ok((summary(UnitKind::Select), None)),
                SessionWith::DataModifying(_) => Ok((
                    UnitSummary {
                        kind: UnitKind::Select,
                        has_write_cte: true,
                    },
                    None,
                )),
            }
        }
        // 単独形の `setval` は専用の検証器が変数の位置（値は整数だけ）を記録する。拒否される形は
        // 一般の経路へ回し、実行時に従来どおり拒否する。
        _ if is_root
            && allowlist::is_sequence_function_select(tokens)
            && matches!(tokens.get(1), Some(Token::Ident(n)) if n.eq_ignore_ascii_case("setval"))
            && allowlist::validate_sequence_function_tokens(tokens).is_ok() =>
        {
            Ok((summary(UnitKind::Select), None))
        }
        _ => {
            allowlist::validate_sql_tokens_with_subquery_ctx_limits(tokens, lookup, depth, limits)?;
            Ok((summary(UnitKind::Select), None))
        }
    }
}

/// 行数制限句（`FETCH FIRST`・`OFFSET ... ROWS`）と名前付き `WINDOW` を、解析器が内部で行うのと同じ
/// 正規形へ書き換える（どちらも冪等。トークン数が変わるため、位置の記録は正規化後の列に対して行う）。
/// `colref_sink` の記録区間の外で呼ぶ（`FETCH FIRST <変数> ROWS` の変数名だけは区間が必要なので、
/// 呼び出し側が `enter` した区間の下で呼ぶ）。
pub(crate) fn normalize_statement(tokens: Vec<Token>) -> Result<Vec<Token>, SqlSurfaceError> {
    let tokens = crate::sql::fetch_clause::normalize_statement_tokens(tokens)?;
    Ok(crate::sql::window_clause::expand_named_windows(&tokens)?.into_owned())
}
