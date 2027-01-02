//! `COPY` 文の権限検査（SQL-40・Issue #1969。経路一覧は `docs/design/privilege-check-paths.md`）。
//!
//! 共通ゲート（[`super::check`]）と ACL の照会点（[`super::read::require_expanded_relations`]）を再利用し、
//! COPY 専用の判定ロジックは持たない（第 2 の判定点を作らない）。呼び出し元は `core.rs` の
//! `begin_copy*`（簡易クエリ・明示 Tx。検証済みの構文木と名前解決済みトークンを渡す）と
//! `core/temp_route.rs` の拡張クエリ入口（Parse・Bind・Describe）。
//!
//! 契約:
//! - `COPY ... FROM STDIN` は対象表への INSERT、`COPY ... TO STDOUT` は読む relation への SELECT を要求する。
//! - `FROM STDIN` 形はトークン走査をしない（`STDIN` を relation と誤認しないため）。対象表は構文木から取る。
//! - `TO` 形はトークン走査の参照先に `inner.table_name()` を加える（テーブル形は `FROM` を持たないため）。
//! - 現在ロール未束縛のセッションは何もしない。所有者相当のセッションは、読むビューの本文だけを判定する。`Some(0)` は拒否する。
//! - 一時表（セッションの所有物）は呼び出し元が本ゲートの手前で分岐するので対象外。
//! - ACL は明示 Tx では `BEGIN` 時のスナップショットで照会し（`acl_src`）、検証済みの対象表が照会で
//!   見つからなければ `42P01` で拒否する（`read.rs` の `require_expanded_relations` の規則をそのまま使う）。
//! - 列単位の付与（Issue #2083。`columns.rs`）: `FROM` は列リストの列への INSERT、`TO` のテーブル形は列リスト
//!   （省略時は全列）への SELECT、問い合わせ形は単一 relation なら名指しした列への SELECT（それ以外は全列）。
//!   従来方式の表の疑似列 `id`（`FROM` の列リスト省略時は全列扱いで含む）は表単位でしか満たせない。
//! - 拒否は固定文言の `42501`。表名・ロール ID・テナントを含めない。

use crate::catalog::privilege::{PRIV_INSERT, PRIV_SELECT};
use crate::sql::allowlist::{CopyStatement, CopyToSource, Projection, SqlSurfaceError};
use crate::sql::lexer::Token;
use crate::sql::mode::SessionState;
use crate::sql::temp_catalog::ExpandedView;
use crate::storage::Storage;

use super::columns::{ColumnSpec, Want};
use super::read::{require_expanded_relations, settled_without_acl, ParsedScope};
use super::writer_recheck::{Evaluated, RecordedRequirement};
use super::Principal;

/// COPY 文が要求する権限ビット（From は INSERT、To は SELECT）。
pub(crate) fn copy_required_bits(stmt: &CopyStatement) -> u16 {
    match stmt {
        CopyStatement::From(_) => PRIV_INSERT,
        CopyStatement::To(_) => PRIV_SELECT,
    }
}

/// `COPY ... FROM` の列リストを列の仕様へ変換する。開始時の判定（[`require_copy_privileges`]）と
/// commit 時の再検査（`core.rs` の `begin_copy_validated`）が同じ集合を使うための単一の入口。
/// 列リストが空（省略）なら全列（疑似列 `id` を含む。厳しい側）。列リストに無い列は要求しない
/// （既定値で埋まる列に INSERT 権限は要らない。PostgreSQL の COPY と同じ）。
pub(crate) fn copy_from_columns(columns: &[String]) -> ColumnSpec {
    if columns.is_empty() {
        ColumnSpec::All
    } else {
        ColumnSpec::Names(columns.to_vec())
    }
}

/// COPY 文の対象 relation に必要な権限があるかを判定する（不足は `42501`）。`resolved_tokens` は
/// 名前解決済みの字句列。呼び出し元は構文検証（`42601`）と名前解決（`42P01`／`3F000`）の後に呼ぶ。
/// 判定した要求を返す（占有の後に判定し直すため。判定しない主体は `None`）。`expanded` は、検証が展開し、そのまま実行する
/// ビューの定義。
pub(crate) fn require_copy_privileges(
    storage: &Storage,
    tenant: &str,
    session: &SessionState,
    stmt: &CopyStatement,
    resolved_tokens: &[Token],
    acl_src: super::read::AclSource<'_>,
    expanded: &[ExpandedView],
) -> Result<Option<RecordedRequirement>, SqlSurfaceError> {
    evaluate_copy_privileges(
        storage,
        tenant,
        session,
        stmt,
        resolved_tokens,
        acl_src,
        expanded,
        true,
    )
}

/// [`require_copy_privileges`] の、`acl_src` の 1 時点だけで判定する版。時点ごとの順序（SCHEMA の `USAGE` → 表の権限）と
/// 定義の版の照合を呼び出し元が持つ、準備済み文の判定（`core::temp_route`）が使う。
pub(crate) fn require_copy_privileges_at_point(
    storage: &Storage,
    tenant: &str,
    session: &SessionState,
    stmt: &CopyStatement,
    resolved_tokens: &[Token],
    acl_src: super::read::AclSource<'_>,
    expanded: &[ExpandedView],
) -> Result<Option<RecordedRequirement>, SqlSurfaceError> {
    evaluate_copy_privileges(
        storage,
        tenant,
        session,
        stmt,
        resolved_tokens,
        acl_src,
        expanded,
        false,
    )
}

/// COPY の権限判定の本体。`at_statement_start` は、`BEGIN` の時点の `COPY TO` に文の開始時点の判定を重ねるか。
#[allow(clippy::too_many_arguments)]
fn evaluate_copy_privileges(
    storage: &Storage,
    tenant: &str,
    session: &SessionState,
    stmt: &CopyStatement,
    resolved_tokens: &[Token],
    acl_src: super::read::AclSource<'_>,
    expanded: &[ExpandedView],
    at_statement_start: bool,
) -> Result<Option<RecordedRequirement>, SqlSurfaceError> {
    let required_bits = copy_required_bits(stmt);
    let principal = Principal::from_session(session);
    if settled_without_acl(&principal, required_bits)? {
        return Ok(None);
    }
    // 構文検証（`validate_copy_tokens`）がカタログで実在を確認した対象表と、問い合わせ形の中の部分クエリが直接参照する表。
    // ACL の照会で見つからなければ、検証後に DROP された参照先として拒否する（fail-closed。SELECT・DML ゲートと同じ規則）。
    let (names, verified) = match stmt {
        CopyStatement::From(v) => (vec![v.table_name.clone()], vec![v.table_name.clone()]),
        CopyStatement::To(v) => {
            let verified = super::read::with_deferred(
                storage,
                session,
                resolved_tokens,
                ParsedScope {
                    acl_src,
                    parsed_relations: &[v.inner.table_name().to_string()],
                    expanded,
                },
            )?;
            (
                super::read::gate_relation_names(resolved_tokens, &verified),
                verified,
            )
        }
    };
    let mut wants: Vec<Want> = Vec::new();
    match stmt {
        CopyStatement::From(v) => wants.extend(Want::split(
            &v.table_name,
            required_bits,
            copy_from_columns(&v.columns),
        )),
        CopyStatement::To(v) => {
            let target = v.inner.table_name();
            // 括弧形（広域取得・集計とも）は通常の SELECT と同じトークン走査規則（`Scan`）。
            // 集計のテーブル形は構文段で作られない組で、到達したら厳しい側（全列）へ倒す。
            let target_spec = match (&v.inner, v.is_table_form()) {
                (CopyToSource::Scan(s), true) => match &s.projection {
                    Projection::Columns(cols) => ColumnSpec::Names(cols.clone()),
                    _ => ColumnSpec::All,
                },
                (_, true) => ColumnSpec::All,
                (_, false) => ColumnSpec::Scan,
            };
            for n in names {
                if n == target {
                    wants.extend(Want::split(&n, required_bits, target_spec.clone()));
                } else {
                    wants.extend(Want::all(&n, required_bits));
                }
            }
        }
    }
    let judge = |acl_src: super::read::AclSource<'_>| {
        require_expanded_relations(
            storage,
            tenant,
            &principal,
            &wants,
            resolved_tokens,
            ParsedScope {
                acl_src,
                parsed_relations: &verified,
                expanded,
            },
        )
    };
    judge(acl_src)?;
    // `COPY TO` は読み取り。明示 Tx の `BEGIN` の時点で通しても、文の開始時点の状態でも通るときだけ受理する。
    if let (true, CopyStatement::To(_), super::read::AclSource::Begin(begin)) =
        (at_statement_start, stmt, acl_src)
    {
        let referenced = super::read::recorded_relation_names(&wants)?;
        let caller = super::read::StatementCaller {
            tenant: Some(tenant),
            session,
            tokens: resolved_tokens,
        };
        super::read::require_at_statement_start(
            storage,
            begin,
            &referenced,
            Some(caller),
            |latest| judge(super::read::AclSource::Snapshot(latest)),
        )?;
    }
    Ok(RecordedRequirement::new(
        principal,
        tenant,
        Evaluated {
            wants,
            tokens: std::sync::Arc::new(resolved_tokens.to_vec()),
            parsed_relations: verified,
            expanded: expanded.to_vec(),
        },
    ))
}
