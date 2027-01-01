//! PL/pgSQL の埋め込み SQL の定義時の構造解析を core 側で提供する（Issue #2224・SQL-68。ADR D2・D3）。
//!
//! `plpgsql::embedded::validate_embedded` が、変数を置換しない埋め込み SQL のトークン列（記録区間の下の
//! 位置の記録つき）を [`EmbeddedSqlChecker`] 経由で渡す。実体は `sql::embedded_unit::parse_unit`
//! （許可リスト解析をカタログ無しの構造専用で呼ぶ）で、カタログの状態に依存しない。未知の表・列・型
//! エラー（`42P01`・`42703` 等）は PostgreSQL と同じ late binding として先送りし、呼び出し時（#2226）の
//! 実値での完全な検証へ回す（その検証は必ず行われるため fail-open にならない）。
//!
//! 例外はデータ変更 CTE（`WITH d AS (DELETE ...) SELECT ...`）を含む最上位の `WITH` 文で、構造専用の
//! 解析では書き込みの実行形（副文の `RETURNING` 公開列・主クエリの形）を判定できない。この形だけは
//! カタログ付きの `EngineCore::parse_tokens` で解析し、解析木（`ParsedSql::DataModifyingCte`）から書き込みを
//! 確定する（表が未作成などで判定できなければ、書き込みの有無を決められないので呼び出し側が `0A000`
//! にする）。呼び出し元は `core::function_define`（`CREATE FUNCTION ... LANGUAGE plpgsql` の定義時検証。#2217）。
//!
//! 本体を実行する入口（`DO`・関数の呼び出し・トリガの発火）は [`BodyChecker`] を使い、カタログ付きの解析より前に、実行する
//! 主体が参照先の権限を持つかを確かめる（SQL-40 ポインタ）。検証は未修飾名を `public` の表として引くので、判定も同じ表で行う。
//! 権限が無い文は分類を実行の時点へ延ばし、実行が使う表（`search_path` で解決した名前。[`BodyNames::AtRun`]）とそのときの権限で
//! 判定と分類をやり直す（まだ無ければ `42501`。実行されない文は誤りにならず、`EXCEPTION` 節は他の権限の誤りと同じく捕まえられる）。

use super::{EngineCore, ParsedSql};
use crate::plpgsql::embedded::{EmbeddedSqlChecker, StructuralChecker};
use crate::sql::allowlist::SqlSurfaceError;
use crate::sql::colref_sink;
use crate::sql::embedded_unit::{UnitKind, UnitSummary};
use crate::sql::lexer::Token;
use crate::sql::mode::SessionState;
use crate::sql::privilege_gate::read::AclSource;

/// `( INSERT|UPDATE|DELETE` を含む `WITH` 始まりか。構造専用の解析で拒否されたときに、カタログ付きの
/// 解析へ回すかの**経路選択の目印**にだけ使う（書き込みの有無は解析木で決め、この目印では決めない。
/// 目印が外れても拒否側にしか倒れない）。
pub(super) fn looks_like_data_modifying_with(tokens: &[Token]) -> bool {
    matches!(tokens.first(), Some(Token::Ident(w)) if w.eq_ignore_ascii_case("WITH"))
        && tokens.windows(2).any(|w| {
            matches!(w.first(), Some(Token::Punct('(')))
                && matches!(
                    w.get(1),
                    Some(Token::Ident(k))
                        if ["INSERT", "UPDATE", "DELETE"].iter().any(|x| k.eq_ignore_ascii_case(x))
                )
        })
}

impl EngineCore {
    /// データ変更 CTE を含む `WITH` 文を、カタログ付きの解析で解析木から分類する。`named` は `tokens` の複製（実行の時点の
    /// 分類では、表の名前を同じ位置で解決済みの名前へ替えたもの）で、位置の記録のため 1 対 1 の別名として登録する（解析中に
    /// 作り直されれば記録は範囲外になり、呼び出し側が `0A000` にする）。
    fn check_data_modifying_with(
        &self,
        tokens: &[Token],
        named: Vec<Token>,
    ) -> Result<UnitSummary, SqlSurfaceError> {
        let copy = named;
        let _alias = colref_sink::register_alias(&copy, tokens);
        match self.parse_tokens(copy)? {
            ParsedSql::DataModifyingCte(_) => Ok(UnitSummary {
                kind: UnitKind::Select,
                has_write_cte: true,
            }),
            ParsedSql::Statement(_) => Ok(UnitSummary {
                kind: UnitKind::Select,
                has_write_cte: false,
            }),
            _ => Err(SqlSurfaceError::feature_not_supported(
                "unsupported WITH statement in a PL/pgSQL body",
            )),
        }
    }

    /// 1 単位の分類。カタログ付きの解析へ回す文だけ、`named` で表の名前を決める。
    fn check_unit_named(
        &self,
        tokens: &[Token],
        depth: usize,
        is_root: bool,
        named: impl FnOnce() -> Result<Vec<Token>, SqlSurfaceError>,
    ) -> Result<UnitSummary, SqlSurfaceError> {
        let structural = StructuralChecker.check_unit(tokens, depth, is_root);
        if structural.is_err() && is_root && looks_like_data_modifying_with(tokens) {
            let named = named()?;
            let _defer = crate::sql::const_expr::defer_all_non_syntax_errors();
            return self.check_data_modifying_with(tokens, named);
        }
        structural
    }
}

impl EmbeddedSqlChecker for EngineCore {
    fn check_unit(
        &self,
        tokens: &[Token],
        depth: usize,
        is_root: bool,
    ) -> Result<UnitSummary, SqlSurfaceError> {
        self.check_unit_named(tokens, depth, is_root, || Ok(tokens.to_vec()))
    }
}

/// [`BodyChecker`] が未修飾名をどの表として見るか。
#[derive(Clone, Copy)]
pub(super) enum BodyNames<'a> {
    /// 検証の時点。一時表・`search_path` を見ず、`public` の表として見る（主体を持たない検証と同じ）。
    Public,
    /// 延ばした文を実行する時点。本体の文の実行（`parse_tokens_gated`）と同じ読み取り元で `search_path` を解決する。
    AtRun {
        path_src: Option<crate::core::PathSnap<'a>>,
        probe: Option<&'a dyn crate::sql::txn_overlay::NonTableProbe>,
    },
}

/// 本体を実行する主体つきの検証口。`acl_src` は、本体の文の権限ゲートと同じ読み取り元。
pub(super) struct BodyChecker<'a> {
    pub(super) core: &'a EngineCore,
    pub(super) session: &'a SessionState,
    pub(super) tenant: &'a str,
    pub(super) acl_src: AclSource<'a>,
    pub(super) names: BodyNames<'a>,
}

impl BodyChecker<'_> {
    /// `tokens` の表の名前を [`BodyNames`] に従って解決する（同じ長さ・同じ並び）。`search_path` から見えない名前は、実行と同じ
    /// 誤り（`42P01`）を返す。
    fn named(&self, tokens: &[Token]) -> Result<Vec<Token>, SqlSurfaceError> {
        let mut named = tokens.to_vec();
        if let BodyNames::AtRun { path_src, probe } = self.names {
            let gate = self.core.resolve_search_path_for_statement(
                &mut named,
                self.session,
                self.tenant,
                path_src,
                probe,
            )?;
            if let Some(e) = gate.deferred {
                return Err(e);
            }
            crate::sql::search_path::check_unqualified_refs(self.session, &named, &[])?;
        }
        Ok(named)
    }
}

impl EmbeddedSqlChecker for BodyChecker<'_> {
    fn check_unit(
        &self,
        tokens: &[Token],
        depth: usize,
        is_root: bool,
    ) -> Result<UnitSummary, SqlSurfaceError> {
        self.core
            .check_unit_named(tokens, depth, is_root, || self.named(tokens))
    }

    fn refuses(&self, tokens: &[Token]) -> Result<bool, SqlSurfaceError> {
        if !looks_like_data_modifying_with(tokens) {
            return Ok(false);
        }
        let named = self.named(tokens)?;
        let lacks = |acl_src| {
            self.core
                .lacks_any_privilege(self.session, self.tenant, &named, acl_src, self.names)
        };
        // 分類は最新のカタログを引くので、`BEGIN` 時点の権限で通っても、最新の権限が無ければ延ばす。
        Ok(lacks(self.acl_src)?
            || (matches!(self.acl_src, AclSource::Snapshot(_)) && lacks(AclSource::Latest)?))
    }
}
