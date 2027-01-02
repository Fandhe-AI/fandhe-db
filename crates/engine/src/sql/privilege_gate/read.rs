//! 読み取り系の文（SELECT・カーソルの DECLARE・EXPLAIN・検索）の SELECT 権限検査（SQL-40・RLS-12。
//! 設計は `docs/design/role-privilege-model.md` §12、経路一覧は `docs/design/privilege-check-paths.md`）。
//!
//! 文が参照する relation（表・ビュー・matview）を集め、ACL を引いて共通ゲート [`super::check`] へ渡す。
//! 判定そのもの（未束縛の素通し・運用者権限・ビット不足の `42501`）は `privilege_gate.rs` が持ち、
//! 本ファイルは「何を・どの権限で・どの文種に」だけを決める。
//! 呼び出し元: `core::EngineCore` の `execute_sql_in_session`・`execute_sql_in_txn`（構文解析の成功直後）、
//! `core/plpgsql_host`、`core/temp_route` の拡張クエリ、HTTP 表層の bound 読み取り API。
//!
//! - 現在ロール未束縛のセッションは、トークン走査も ACL の照会もしない。所有者相当（運用者権限・初期ロール）のセッションは、
//!   ACL を引かず、ビューの本文だけを判定する。
//! - 判定の順序は「名前解決 `42P01`／`3F000` → 権限 `42501`」。解析が失敗した文は `core::failed_parse_gate` が、同じ
//!   収集（[`gate_targets`]）で権限を先に判定してから元の誤り（`42601` を含む）を返す。参照先の収集は構文解析成功後に、
//!   名前解決器で修飾を解決したトークン列に対して行う（他テナントの SCHEMA 配下の表は不在と同じ応答になる）。
//! - ビュー・matview は、利用者に対してはそれ自身の SELECT だけを判定する。ビューの本文が読む表は、ビューの所有者の権限で
//!   判定する（[`super::view_body`]。matview は計算済みの行を読むだけなので、作成と `REFRESH` のときに判定する）。
//! - カタログで relation として引けない名前は検査しない。ただし構文解析が実在を確認した名前（`RelationHits`。
//!   ビュー展開前のビュー自身を含む）が ACL 照会時に見つからない場合は、解析後に DROP された参照先として拒否する
//!   （どの経路でも同じ。余分な検査は拒否側にだけ倒れる）。
//! - 参照数の上限を ACL の照会より前に検査する（untrusted 入力）。エラーは固定文言の `42501`（表名・ロール ID・テナントを含めない）。
//! - 列単位の付与（`columns.rs`）: 表単位で満たせない `SELECT` だけを列で判定する。単一 relation の
//!   `SELECT`／集約／広域取得（[`ReadRequirement::SelectPrecise`]）は名指しする列（上位近似）への付与で満たせる。
//!   JOIN・サブクエリ・CTE・集合演算・`*` 等は全列、ビューは表単位、行ロック句の `UPDATE` は「いずれかの列」を要求する。

use crate::catalog::privilege::{
    relation_grants_in_txn, relation_grants_needed_in_txn, relation_shape_in_txn, RelationShape,
    PRIV_SELECT, PRIV_UPDATE,
};
use crate::core::ParsedSql;
use crate::sql::allowlist::{SqlSurfaceError, Statement};
use crate::sql::cursor::CursorStatement;
use crate::sql::lexer::Token;
use crate::sql::mode::SessionState;
use crate::sql::relation_name::SchemaResolver;
use crate::sql::temp_catalog::ExpandedView;
use crate::storage::Storage;

use std::sync::Arc;

use super::columns::{self, ColumnSpec, Want};
use super::writer_recheck::{Evaluated, RecordedRequirement};
use super::{check, Principal, PrivilegeTarget};

/// 1 文が参照できる relation 名の上限（重複除去後。ACL の照会より前に検査する）。
pub(crate) const MAX_READ_RELATION_REFS: usize = 256;

/// 文が要求する読み取り側の権限。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReadRequirement {
    /// 本ゲートの対象外（DML・COPY・DDL・セッション制御等。DML の権限は `write.rs`、COPY は `copy.rs`〔#1969〕）。
    NotApplicable,
    /// 参照するすべての relation に SELECT（列単位の付与では全列を要求する）。
    Select,
    /// [`Self::Select`] のうち、単一 relation の `SELECT`／集約／広域取得の形。名指しした列への列単位の
    /// 付与で満たせる（`columns.rs` の上位近似。relation が複数なら全列）。
    SelectPrecise,
    /// 行ロック句つきの SELECT。SELECT に加えて UPDATE を要求する（PostgreSQL と同じく、ロック強度に
    /// よらず UPDATE 系の権限が要る。`OF` で絞られた表だけでなく参照先の全表に要求する側へ倒す）。
    SelectForUpdate,
}

impl ReadRequirement {
    /// 行ロック句の無い読み取りか。
    pub(crate) fn is_plain_read(self) -> bool {
        matches!(self, Self::Select | Self::SelectPrecise)
    }

    fn bits(self) -> Option<u16> {
        match self {
            Self::NotApplicable => None,
            Self::Select | Self::SelectPrecise => Some(PRIV_SELECT),
            Self::SelectForUpdate => Some(PRIV_SELECT | PRIV_UPDATE),
        }
    }
}

/// 検証済みの文を読み取りの要求に分類する。ワイルドカード腕を置かない網羅 `match` で、`ParsedSql`・
/// `Statement` に variant が足されたときに分類の更新（読み取りか否か）をコンパイラが強制する。
pub(crate) fn classify(parsed: &ParsedSql) -> ReadRequirement {
    use ReadRequirement::{NotApplicable, Select, SelectForUpdate};
    match parsed {
        ParsedSql::Statement(s) => classify_statement(s),
        ParsedSql::LockingSelect(_) => SelectForUpdate,
        // Issue #2059: 包んだ `EXPLAIN` は中身と同じ検査を受ける（形式の違いで権限を緩めない）。
        ParsedSql::ExplainJson(inner) => classify(inner),
        // Issue #2054: 実行する内側の SELECT と同じく、参照する全 relation に SELECT 権限を実行前に要求する。
        ParsedSql::ExplainAnalyze(_) => Select,
        // Issue #2060: 中身と同じ検査（形式の違いで権限を緩めない）。
        ParsedSql::ExplainVerbose(inner) => classify(inner),
        ParsedSql::Cursor(c) => match c {
            CursorStatement::Declare { .. } => Select,
            // FETCH／CLOSE は DECLARE の時点で確定した結果を読むだけで、再検査しない（`sql-cursor.md` §1）。
            CursorStatement::Fetch { .. }
            | CursorStatement::Move { .. }
            | CursorStatement::Close { .. }
            | CursorStatement::CloseAll => NotApplicable,
        },
        // 永続側の文はセッション経由で包まれていても同じ検査を受ける。一時表だけを読む文はセッションの
        // 所有物なので検査しない（混在は振り分けの段で `0A000`）。
        ParsedSql::SessionRouted(r) => {
            if r.is_persistent() {
                classify(r.inner())
            } else {
                NotApplicable
            }
        }
        // DML の読み取り側（SELECT 元・FROM／USING・サブクエリ）と書き込みの権限は `write.rs`（#1968）が
        // 本モジュールの収集・照会関数を再利用して判定する。COPY は `copy.rs`〔#1969〕。
        ParsedSql::Insert(_)
        | ParsedSql::InsertSelect(_)
        | ParsedSql::DataModifyingCte(_)
        | ParsedSql::ViewInsert(_)
        | ParsedSql::ViewDelete(_)
        | ParsedSql::ViewUpdate(_)
        | ParsedSql::Truncate(_)
        | ParsedSql::Delete(_)
        | ParsedSql::Update(_)
        | ParsedSql::UpdateFrom(_)
        | ParsedSql::DeleteUsing(_)
        // SQL-79・Issue #3351: MERGE の権限は write ゲート（`write.rs`）が判定する（元の表・ビュー・部分クエリの中の表の SELECT も、対象表を差し引いた残りの参照として課す。Issue #3355 で結合テストにより検証済み）。
        | ParsedSql::Merge(_)
        | ParsedSql::Partitioned(_)
        // Issue #2051: INSERT 権限と元表の SELECT は書き込みゲート（`write.rs`）が判定する。
        | ParsedSql::ExplainInsert(_)
        // Issue #2050: 行を読まない。DELETE／UPDATE 権限は write gate が実行時と同じく要求する。
        | ParsedSql::ExplainDml(_)
        // Issue #2055: 実行する DML の権限（SELECT を含む）は write ゲートが判定する。
        | ParsedSql::ExplainAnalyzeDml(_)
        | ParsedSql::Copy(_)
        | ParsedSql::Lock(_) => NotApplicable,
        // トランザクション・セッション制御・DDL・関数呼び出し。DDL は運用者権限のゲートを通った主体だけが
        // 実行でき、CTAS・CREATE VIEW の読み取り元も所有者相当として扱う。DO の埋め込み SQL は
        // `plpgsql_host` が `parse_tokens_gated` を通るため、その文ごとに分類される。
        ParsedSql::Transaction(_)
        | ParsedSql::SetTransaction(_) | ParsedSql::SetConstraints(_)
        | ParsedSql::DropTable(_)
        | ParsedSql::CreateTable(_)
        | ParsedSql::CreateTempTable(_)
        | ParsedSql::AlterTable(_)
        | ParsedSql::CreateView(_)
        | ParsedSql::DropView(_)
        | ParsedSql::DropMaterializedView(_)
        | ParsedSql::CreateMaterializedView(_)
        | ParsedSql::CreateTableAs(_)
        | ParsedSql::RefreshMaterializedView(_)
        | ParsedSql::CreateIndex(_)
        | ParsedSql::DropIndex(_)
        | ParsedSql::CreateType(_)
        | ParsedSql::DropType(_)
        | ParsedSql::CreateSequence(_)
        | ParsedSql::DropSequence(_)
        | ParsedSql::DropFunction(_)
        | ParsedSql::CreateTrigger(_)
        | ParsedSql::DropTrigger(_)
        | ParsedSql::CreatePolicy(_)
        | ParsedSql::AlterPolicy(_)
        | ParsedSql::DropPolicy(_)
        | ParsedSql::GrantRevoke(_)
        | ParsedSql::AlterDefaultPrivileges(_)
        | ParsedSql::CreateRole(_)
        | ParsedSql::DropRole(_)
        | ParsedSql::AlterRole(_)
        | ParsedSql::SetRole(_)
        | ParsedSql::DiscardAll
        | ParsedSql::Do(_)
        | ParsedSql::CreateSchema(_)
        | ParsedSql::DropSchema(_)
        | ParsedSql::AlterSchema(_)
        | ParsedSql::AlterOwner(_)
        | ParsedSql::AlterSequence(_)
        | ParsedSql::SequenceFunction(_) => NotApplicable,
    }
}

/// [`classify`] の `Statement` の部分。matview の本文の所有者の検査（`core/matview_subject.rs`）も同じ分類を使う。
pub(crate) fn classify_statement(s: &Statement) -> ReadRequirement {
    match s {
        // 単一 relation の基本形。列の名指しは上位近似で精密化できる（relation が複数なら全列）。
        Statement::Select(_) | Statement::Aggregate(_) | Statement::Scan(_) => {
            ReadRequirement::SelectPrecise
        }
        Statement::Explain(_)
        | Statement::SetOperation(_)
        | Statement::Join(_)
        | Statement::BufferedView(_)
        | Statement::ConstSelect(_)
        | Statement::MaterializedView(_)
        | Statement::RecursiveCte(_)
        | Statement::FunctionScan(_) => ReadRequirement::Select,
        Statement::SetSearchMode { .. }
        | Statement::SetTimeZone { .. }
        | Statement::ShowTimeZone
        | Statement::SetSearchPath { .. }
        | Statement::ShowSearchPath
        | Statement::SetRowSecurity { .. }
        | Statement::ShowRowSecurity
        | Statement::ShowRestoreGeneration
        | Statement::SetStatementTimeout { .. }
        | Statement::ShowStatementTimeout
        | Statement::SetHnswEfSearch { .. }
        | Statement::ShowHnswEfSearch
        | Statement::SetHnswScanSetting { .. }
        | Statement::ShowSetting(_)
        | Statement::SetSetting { .. }
        | Statement::ShowHnswScanSetting(_)
        | Statement::ResetAll
        | Statement::DeallocateAll
        | Statement::CreateFunction { .. } => ReadRequirement::NotApplicable,
    }
}

/// ACL を引かずに判定が終わる主体か。所有者相当の主体は、参照する表・ビュー自身の判定はここで終わるが、ビューの本文の判定が
/// 残るので偽を返す。決まらない主体（ロール ID 0）はここで拒否する。
pub(super) fn settled_without_acl(
    principal: &Principal,
    required_bits: u16,
) -> Result<bool, SqlSurfaceError> {
    if principal.needs_acl_lookup() {
        return Ok(false);
    }
    check(
        principal,
        PrivilegeTarget::Relation {
            required_bits,
            granted_bits: 0,
        },
    )?;
    Ok(principal.current_role_id().is_none())
}

/// ゲートが走査する、1 文の字句列。名前の解決は最初に要るときに 1 回だけ行い、判定と、占有の後の判定の要求が共有する。
pub(crate) struct GateTokens<'r> {
    /// 構文解析へ渡した字句列（名前解決前）。解決すると空になる。
    raw: Vec<Token>,
    resolver: Option<SchemaResolver<'r>>,
    resolved: Option<Arc<Vec<Token>>>,
}

impl<'r> GateTokens<'r> {
    pub(crate) fn new(raw: Vec<Token>, resolver: Option<SchemaResolver<'r>>) -> Self {
        Self {
            raw,
            resolver,
            resolved: None,
        }
    }

    /// 修飾を内部キーへ解決した字句列。
    pub(super) fn resolved(&mut self) -> Result<Arc<Vec<Token>>, SqlSurfaceError> {
        if let Some(resolved) = &self.resolved {
            return Ok(Arc::clone(resolved));
        }
        crate::sql::relation_name::rewrite_relation_names_full(&mut self.raw, self.resolver)?;
        let resolved = Arc::new(std::mem::take(&mut self.raw));
        self.resolved = Some(Arc::clone(&resolved));
        Ok(resolved)
    }
}

/// 文が参照する relation に `requirement` の権限があるかを判定する（権限不足は `42501`）。
///
/// `tokens` は構文解析へ渡した字句列（名前解決前）。呼び出し元は構文解析の成功後に呼ぶ。現在ロール未束縛のセッションは何もしない。
/// 判定した要求を返す（占有の後に判定し直すため。判定しない主体・文は `None`）。
pub(crate) fn require_read_privileges(
    storage: &Storage,
    tenant: &str,
    session: &SessionState,
    tokens: &mut GateTokens<'_>,
    requirement: ReadRequirement,
    snapshot: ParsedScope<'_>,
) -> Result<Option<RecordedRequirement>, SqlSurfaceError> {
    let Some(required_bits) = requirement.bits() else {
        return Ok(None);
    };
    let principal = Principal::from_session(session);
    if settled_without_acl(&principal, required_bits)? {
        return Ok(None);
    }
    let resolved = tokens.resolved()?;
    let GateTargets {
        names,
        parsed_relations,
    } = gate_targets(storage, session, &resolved, snapshot)?;
    let wants = read_wants(requirement, &names);
    let judge = |acl_src: AclSource<'_>| {
        require_expanded_relations(
            storage,
            tenant,
            &principal,
            &wants,
            &resolved,
            ParsedScope {
                acl_src,
                parsed_relations: &parsed_relations,
                ..snapshot
            },
        )
    };
    judge(snapshot.acl_src)?;
    if let AclSource::Begin(begin) = snapshot.acl_src {
        let caller = StatementCaller {
            tenant: Some(tenant),
            session,
            tokens: &resolved,
        };
        require_at_statement_start(storage, begin, &names, Some(caller), |latest| {
            judge(AclSource::Snapshot(latest))
        })?;
    }
    Ok(RecordedRequirement::new(
        principal,
        tenant,
        Evaluated {
            wants,
            tokens: resolved,
            parsed_relations,
            expanded: snapshot.expanded.to_vec(),
        },
    ))
}

/// [`require_read_privileges`] の、名前解決済みのトークン列を受け取る版（拡張クエリの Parse・Bind・
/// Describe。`PreparedSql` は Parse 時に修飾を解決したトークン列を保持している）。
pub(crate) fn require_read_privileges_resolved(
    storage: &Storage,
    tenant: &str,
    session: &SessionState,
    resolved_tokens: &[Token],
    requirement: ReadRequirement,
    scope: ParsedScope<'_>,
) -> Result<(), SqlSurfaceError> {
    let Some(required_bits) = requirement.bits() else {
        return Ok(());
    };
    let principal = Principal::from_session(session);
    if settled_without_acl(&principal, required_bits)? {
        return Ok(());
    }
    let GateTargets {
        names,
        parsed_relations,
    } = gate_targets(storage, session, resolved_tokens, scope)?;
    require_expanded_relations(
        storage,
        tenant,
        &principal,
        &read_wants(requirement, &names),
        resolved_tokens,
        ParsedScope {
            parsed_relations: &parsed_relations,
            ..scope
        },
    )
}

/// 定義の版を照合する文と、その実行者。
#[derive(Clone, Copy)]
pub(crate) struct StatementCaller<'a> {
    /// `EXECUTE` の照会にだけ使う。`None` は未束縛（ACL を引く主体なら照会せず拒否する）。
    pub(crate) tenant: Option<&'a str>,
    pub(crate) session: &'a SessionState,
    pub(crate) tokens: &'a [Token],
}

/// 明示 Tx の `BEGIN` の時点で判定を通した読み取りを、文の開始時点の確定済みの状態でも判定する（SQL-40・Issue #4726）。
/// - 前提: 呼び出し元が `begin` の時点の判定を通してある。`names` は文が参照する relation 名
/// - `caller`: relation を参照しない判定（`names` が空）だけ `None`
/// - 順序: `judge` に最新のスナップショットを 1 つだけ渡して権限を判定し、通ったときだけ定義の版を同じ時点で照合する
/// - ACL を引かない主体（運用者・初期ロール）: 定義の版は照合しない。最新の判定は、`BEGIN` の時点に在ったビューが残る文だけ
///   行う（ビューの所有者の権限は、参照する側が誰でも要る）。ほかの文は `BEGIN` の時点の判定だけで決まる
/// - エラー: `judge` の誤りはそのまま。定義が変わっていれば `40001`。最新を開けなければ拒否する（fail-closed）
pub(crate) fn require_at_statement_start(
    storage: &Storage,
    begin: &redb::ReadTransaction,
    names: &[String],
    caller: Option<StatementCaller<'_>>,
    judge: impl FnOnce(&redb::ReadTransaction) -> Result<(), SqlSurfaceError>,
) -> Result<(), SqlSurfaceError> {
    use redb::ReadableDatabase;
    let latest = storage
        .db()
        .begin_read()
        .map_err(|e| crate::catalog::table_lookup_error(e.into()))?;
    match caller {
        Some(caller) if !Principal::from_session(caller.session).needs_acl_lookup() => {
            if references_surviving_view(begin, &latest, names)? {
                judge(&latest)?;
            }
            Ok(())
        }
        Some(caller) => {
            judge(&latest)?;
            require_unchanged_definitions(begin, &latest, names, caller)
        }
        None => judge(&latest),
    }
}

/// `names` のうち、`begin` と `latest` の両方でビューであるものが在るか。
fn references_surviving_view(
    begin: &redb::ReadTransaction,
    latest: &redb::ReadTransaction,
    names: &[String],
) -> Result<bool, SqlSurfaceError> {
    use crate::catalog::privilege::{relation_identity_in_txn as identity, RelationIdentity};
    for name in names {
        if matches!(
            identity(begin, name).map_err(identity_lookup_error)?,
            RelationIdentity::View(_)
        ) && matches!(
            identity(latest, name).map_err(identity_lookup_error)?,
            RelationIdentity::View(_)
        ) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// `begin` で在った relation（表・ビュー・matview。ビューの参照先を含む）が `latest` で別の種別・別の定義の版に
/// なっていれば `40001`（やり直せば通る）。権限の判定を通した後に呼ぶ（権限の無い主体に変化を知らせない）。
/// - `latest` で不在の relation は権限の判定（`42P01`）に任せる
/// - 版の読み取りの失敗・件数の超過は `Err`（「変化なし」に倒さない）
/// - 文が名前を書いた関数の `EXECUTE` が無ければ、`40001` の代わりに `42501`（判定の順は権限が先）
pub(crate) fn require_unchanged_definitions(
    begin: &redb::ReadTransaction,
    latest: &redb::ReadTransaction,
    names: &[String],
    caller: StatementCaller<'_>,
) -> Result<(), SqlSurfaceError> {
    use crate::catalog::privilege::{
        relation_identity_closure_with_revisions_in_txn as closure, RelationIdentity,
    };
    let (begin_ids, begin_revs) = closure(begin, names).map_err(identity_lookup_error)?;
    let (latest_ids, latest_revs) = closure(latest, names).map_err(identity_lookup_error)?;
    for ((name, b), (_, b_rev)) in begin_ids.iter().zip(&begin_revs) {
        if matches!(b, RelationIdentity::Missing) {
            continue;
        }
        let Some(pos) = latest_ids.iter().position(|(n, _)| n == name) else {
            continue;
        };
        let (Some((_, l)), Some((_, l_rev))) = (latest_ids.get(pos), latest_revs.get(pos)) else {
            return Err(definitions_changed(latest, caller));
        };
        if matches!(l, RelationIdentity::Missing) {
            continue;
        }
        if std::mem::discriminant(b) != std::mem::discriminant(l) || b_rev != l_rev {
            return Err(definitions_changed(latest, caller));
        }
    }
    Ok(())
}

/// 定義が変わった文の応答。呼び出す関数の `EXECUTE` を最新で持たなければ `42501`、ほかは `40001`（読めなければ拒否する）。
fn definitions_changed(
    latest: &redb::ReadTransaction,
    caller: StatementCaller<'_>,
) -> SqlSurfaceError {
    let Some(role) = crate::sql::schema_privilege::acl_checked_principal(caller.session) else {
        return SqlSurfaceError::SerializationFailure;
    };
    let Some(tenant) = caller.tenant else {
        return SqlSurfaceError::InsufficientPrivilege;
    };
    let denied = match crate::catalog::privilege::denied_function_keys_in_txn(latest, tenant, role)
    {
        Ok(denied) => denied,
        Err(e) => return crate::catalog::table_lookup_error(e),
    };
    let calls_denied = caller.tokens.windows(2).any(|pair| {
        matches!(pair, [Token::Ident(name), Token::Punct('(')]
            if denied.contains(&name.to_ascii_lowercase()))
    });
    if calls_denied {
        SqlSurfaceError::InsufficientPrivilege
    } else {
        SqlSurfaceError::SerializationFailure
    }
}

/// relation の同一性・版の読み取りの失敗を利用者向けの誤りへ写す。
pub(crate) fn identity_lookup_error(e: crate::catalog::CatalogError) -> SqlSurfaceError {
    match e {
        crate::catalog::CatalogError::ViewLimitExceeded(_) => {
            SqlSurfaceError::payload_too_large("referenced relation definitions exceed the limit")
        }
        other => crate::catalog::table_lookup_error(other),
    }
}

/// 権限ゲートが宣言時に行った検査の記録（持ち越したカーソルの宣言時に `sql::cursor_recheck` へ渡す専用の型。ADR D4 の「宣言時に
/// 権限ゲートへ渡した要求を記録して再評価する」の入力）。記録の源は、ゲートの評価点（[`require_read_privileges_declared_in_txn`]）が
/// 評価した値ただ 1 つで、`capture_premise_in_txn` と再検査は名前から何も導き直さない。入れる検査項目:
/// - `wants`: relation の `SELECT` の要求（評価した名前それぞれ）
/// - `names`: ゲートが評価した全参照先（解決済みトークン列から収集した名前 ∪ 解析が実在を確認した名前）
/// - `schema_ids`: `USAGE` の再検査の対象 SCHEMA。解決器が `USAGE` を確かめた SCHEMA（全位置。`ResolvedTokens`）と、上の名前が属する
///   SCHEMA（`#<id>.` キー）の和（多めに要求する側）
/// - `tokens`・`parsed_relations`: 再検査が同じ判定（`evaluate_in_txn`）を行うための入力
///
/// 記録は、ゲートが評価した読み取り源への参照 `src` を持つ（型 `GateRecord<'s, R>`）。`capture_premise_in_txn` は記録の `src` から
/// 読むので、ゲートと capture が別の読み取り源を使う形は書けない（行の生成が同じ `src` を使うことは #3340 の結線の責務）。
pub(crate) struct GateRecord<'s, R: crate::storage::read_source::ReadSource> {
    src: &'s R,
    wants: Vec<Want>,
    tokens: Vec<Token>,
    parsed_relations: Vec<String>,
    names: Vec<String>,
    schema_ids: Vec<u64>,
}

impl<R: crate::storage::read_source::ReadSource> std::fmt::Debug for GateRecord<'_, R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GateRecord")
            .field("wants", &self.wants)
            .field("tokens", &self.tokens)
            .field("parsed_relations", &self.parsed_relations)
            .field("names", &self.names)
            .field("schema_ids", &self.schema_ids)
            .finish()
    }
}

/// 名前（内部キー）が属する SCHEMA の ID（`#<id>.` キーのもの。裸の名前は SCHEMA を持たない）。重複は除く。
fn schema_ids_of_names(names: &[String]) -> Vec<u64> {
    let mut out: Vec<u64> = Vec::new();
    for name in names {
        if let Ok(crate::catalog::namespace::RelationKey::InSchema { schema_id, .. }) =
            crate::catalog::namespace::RelationKey::parse(name.as_str())
        {
            if !out.contains(&schema_id) {
                out.push(schema_id);
            }
        }
    }
    out
}

/// 解決済みトークン列の `Ident` が持つ内部キー（`#<id>.<名>`）の SCHEMA ID（重複なし。出現順）。
fn schema_ids_of_tokens(tokens: &[Token]) -> Vec<u64> {
    let mut out: Vec<u64> = Vec::new();
    for t in tokens {
        let Token::Ident(name) = t else { continue };
        if let Ok(crate::catalog::namespace::RelationKey::InSchema { schema_id, .. }) =
            crate::catalog::namespace::RelationKey::parse(name.as_str())
        {
            if !out.contains(&schema_id) {
                out.push(schema_id);
            }
        }
    }
    out
}

// `DECLARE ... WITH HOLD` が記録つき入口を呼んで記録を受け取る（#4401）。
impl<'s, R: crate::storage::read_source::ReadSource> GateRecord<'s, R> {
    /// 3 点から記録を作る（単体テスト専用。名前と SCHEMA は、ゲートと同じ関数（`gate_relation_names`）で導く。本番の入口は
    /// ゲートの評価点 [`require_read_privileges_declared_in_txn`] が返す記録だけで、評価した値をそのまま入れる）。
    #[cfg(test)]
    pub(crate) fn from_parts(
        src: &'s R,
        wants: Vec<Want>,
        tokens: Vec<Token>,
        parsed_relations: Vec<String>,
    ) -> Self {
        let names = gate_relation_names(&tokens, &parsed_relations);
        let schema_ids = schema_ids_of_names(&names);
        Self {
            src,
            wants,
            tokens,
            parsed_relations,
            names,
            schema_ids,
        }
    }

    /// 名前 `name` に `SELECT` 権限の要求が記録されているか（`bits` に `PRIV_SELECT` を含む要求があるか）。
    pub(crate) fn has_select_requirement(&self, name: &str) -> bool {
        self.wants
            .iter()
            .any(|w| w.relation == name && w.bits & PRIV_SELECT != 0)
    }

    /// 記録された要求が名指しする relation 名（重複あり）。
    #[cfg(test)]
    pub(crate) fn wanted_relations(&self) -> impl Iterator<Item = &str> {
        self.wants.iter().map(|w| w.relation.as_str())
    }

    /// ゲートが評価した全参照先の名前。
    pub(crate) fn names(&self) -> &[String] {
        &self.names
    }

    /// 記録を作った読み取り源（宣言時のゲートが評価した `src`。capture はここから読む）。
    pub(crate) fn src(&self) -> &'s R {
        self.src
    }

    /// `USAGE` の再検査の対象 SCHEMA の ID。解決器が `USAGE` を確かめた SCHEMA と、評価した名前から導いた SCHEMA の和
    /// （宣言時にその全部の `USAGE` を `src` で検査済み）。
    pub(crate) fn schema_ids(&self) -> &[u64] {
        &self.schema_ids
    }

    /// 解析が実在を確認した relation 名。
    pub(crate) fn parsed_relations(&self) -> &[String] {
        &self.parsed_relations
    }

    /// 記録を 3 点へ分解する。
    pub(crate) fn into_parts(self) -> (Vec<Want>, Vec<Token>, Vec<String>) {
        (self.wants, self.tokens, self.parsed_relations)
    }
}

/// 持ち越したカーソルの宣言用の権限ゲートの入口（唯一）。**宣言時に検査するもの・記録するもの・再検査するものを同じ集合にする**:
/// - 名前解決（SCHEMA の解決と `USAGE`）、記録する全 SCHEMA の `USAGE`、relation の `SELECT` を、すべて呼び出し元の読み取り源 `src`
///   （行の生成・`capture_premise_in_txn` と同じ Tx・スナップショット。未 commit の `GRANT`／`REVOKE` を含む）で行う。
///   `src` とは別にカタログを読む解決器は渡せない（[`ResolvedTokens::resolve_in_txn`] が `src` から読む）
/// - 記録する `schema_ids` は、解決器が `USAGE` を確かめた SCHEMA と、評価した名前から導いた SCHEMA の和で、その全部の `USAGE` を
///   記録を返す前に `src` で検査する（通ったときだけ記録を返す。検査していない SCHEMA を記録しない）
/// - 記録する要求は、評価した要求そのもの。再検査は同じ要求・SCHEMA を `evaluate_in_txn`・`check_schema_usage` で見直す
///
/// 判定は既存のゲートと同じ（`evaluate_in_txn`・`check`）。記録を使わない既存の入口（`require_read_privileges*`）は変えず、この入口だけが
/// 保持用のデータ（トークン列の複製など）を所有する。
pub(crate) fn require_read_privileges_declared_in_txn<
    's,
    R: crate::storage::read_source::ReadSource,
>(
    src: &'s R,
    tenant: &str,
    session: &SessionState,
    tokens: &[Token],
    requirement: ReadRequirement,
    parsed_relations: &[String],
) -> Result<GateRecord<'s, R>, SqlSurfaceError> {
    let resolved =
        crate::sql::relation_name::ResolvedTokens::resolve_in_txn(src, tenant, session, tokens)?;
    let resolved_tokens = resolved.tokens();
    let principal = Principal::from_session(session);
    let names = gate_relation_names(resolved_tokens, parsed_relations);
    let wants = read_wants(requirement, &names);
    // 件数の上限（`54000`）は、`USAGE`・`SELECT` の検査より前に確かめる（untrusted 入力。要求の名前の数・列数・記録する SCHEMA の数）。
    let eval_names = checked_recorded_names(&wants)?;
    // 記録する SCHEMA: 解決器が確かめた SCHEMA（全位置）と、評価した名前から導いた SCHEMA の和（多めに要求する側）。
    let mut schema_ids = resolved.verified_schemas().to_vec();
    // `DECLARE` の `tokens` は構文解析段で解決済み（修飾名は内部キー `#<id>.<名>` の `Ident`）のため、解決器は呼ばれず
    // `verified_schemas` が空になりうる。関数・型・シーケンスなど表の位置ではない参照の SCHEMA も落とさないよう、
    // 解決済みトークンの内部キーからも SCHEMA を導く。
    for id in schema_ids_of_tokens(resolved_tokens) {
        if !schema_ids.contains(&id) {
            schema_ids.push(id);
        }
    }
    for id in schema_ids_of_names(&names) {
        if !schema_ids.contains(&id) {
            schema_ids.push(id);
        }
    }
    if schema_ids.len() > crate::catalog::privilege::MAX_IDENTITY_RELATIONS {
        return Err(SqlSurfaceError::payload_too_large(
            "too many schema references",
        ));
    }
    // 記録する全 SCHEMA の `USAGE` を `src` で検査する（解決器が既に確かめた SCHEMA も、同じ `src` なので同じ結果）。
    for id in &schema_ids {
        crate::sql::schema_privilege::check_schema_usage(session, &|role| {
            crate::catalog::privilege::schema_privileges_in_txn(src, tenant, *id, &[role])
                .map_err(crate::catalog::table_lookup_error)
        })?;
    }
    if let Some(required_bits) = requirement.bits() {
        if !settled_without_acl(&principal, required_bits)? && !eval_names.is_empty() {
            evaluate_in_txn(
                &principal,
                src,
                tenant,
                &eval_names,
                &wants,
                resolved_tokens,
                parsed_relations,
            )?;
        }
    }
    Ok(GateRecord {
        src,
        wants,
        tokens: resolved_tokens.to_vec(),
        parsed_relations: parsed_relations.to_vec(),
        names,
        schema_ids,
    })
}

/// 要求 `wants` が名指しする relation 名を、件数・列数の上限を検査して返す（ACL の照会より前に行う。untrusted 入力。
/// [`require_relations_bits`] と宣言用の記録つき入口が共有する）。要求が空なら空の一覧で、列数の検査も省く。
fn checked_recorded_names(wants: &[Want]) -> Result<Vec<String>, SqlSurfaceError> {
    let names = recorded_relation_names(wants)?;
    if !names.is_empty() {
        columns::check_explicit_count(wants)?;
    }
    Ok(names)
}

/// 読み取りの要求を relation ごとの [`Want`] へ展開する。
pub(super) fn read_wants(requirement: ReadRequirement, names: &[String]) -> Vec<Want> {
    let mut out = Vec::new();
    for n in names {
        match requirement {
            ReadRequirement::NotApplicable => {}
            ReadRequirement::Select => out.extend(Want::all(n, PRIV_SELECT)),
            ReadRequirement::SelectPrecise => {
                out.extend(Want::split(n, PRIV_SELECT, ColumnSpec::Scan))
            }
            ReadRequirement::SelectForUpdate => {
                out.extend(Want::all(n, PRIV_SELECT));
                // 行ロックは書き込み系の権限。列の指定を持たないので「いずれかの列」への UPDATE で足りる側に
                // する（PostgreSQL と同じ。SELECT 側が全列を要求するので読める範囲は広げない）。
                out.extend(Want::split(n, PRIV_UPDATE, ColumnSpec::Any));
            }
        }
    }
    out
}

/// ACL ゲートの読み取り元。どの腕も同じ判定（[`evaluate_in_txn`]）へ渡す。
/// - `Writer` は照会の失敗・不在で `Latest` へ落ちない（同じ Tx の REVOKE・DROP を古い ACL で通さない）。
/// - `Writer` で判定する呼び出し元は、SCHEMA の解決器も同じ write txn を読むものにそろえる。
/// - 本番で `Writer` を渡すのは、結線済みの `RENAME TO` を積んだ Tx だけ（`core::txn_ddl::renamed_acl_writer`。Issue #3782）。
///   他の DDL 済みの Tx は、ゲートが後続文の `0A000` 拒否より前に走るため渡さない。
#[derive(Clone, Copy)]
pub(crate) enum AclSource<'a> {
    /// 最新の確定済みカタログ（照会の時点で read txn を 1 つ開く）。
    Latest,
    /// 呼び出し側が開いた最新の確定済みスナップショット。
    Snapshot(&'a redb::ReadTransaction),
    /// 占有を取る前の明示 Tx の `BEGIN` 時点。読み取りのゲートは文の開始時点の状態でも重ねて判定する
    /// （[`require_at_statement_start`]）。`BEGIN` のスナップショットはこの変種で渡す。`From` の変換は置かず、呼び出し元が変種を名で書く。
    Begin(&'a redb::ReadTransaction),
    /// 共有 write txn（同じ Tx の未 commit の GRANT・REVOKE・作成を含む）。
    Writer(&'a redb::WriteTransaction),
    /// `Writer` で判定し、加えて「確定済みカタログに無い名前（同じ Tx で作った関係）を文が直接参照していれば `42P01`」を課す。
    /// 確定済みカタログは存在の照合にだけ使い、受理には使わない（拒否を足す側にしか働かない。Issue #4343）。
    WriterGuarded(&'a redb::WriteTransaction),
}

impl<'a> AclSource<'a> {
    /// 共有 write txn を読む変種ならその write txn（USAGE の再検査など、writer だけが要る呼び出し元が使う）。
    pub(crate) fn write_txn(self) -> Option<&'a redb::WriteTransaction> {
        match self {
            Self::Writer(w) | Self::WriterGuarded(w) => Some(w),
            Self::Latest | Self::Snapshot(_) | Self::Begin(_) => None,
        }
    }
}

/// [`AclSource::WriterGuarded`] の存在照合。`names` のうち確定済みカタログに無く、解析が実在を確認した名前
/// （`parsed_relations`）があれば、同じ Tx で作った関係として `42P01`（名前部だけ）で拒否する。
fn reject_names_created_in_txn(
    storage: &Storage,
    tenant: &str,
    role_id: u64,
    names: &[String],
    parsed_relations: &[String],
) -> Result<(), SqlSurfaceError> {
    use redb::ReadableDatabase;
    let rt = storage
        .db()
        .begin_read()
        .map_err(|e| crate::catalog::table_lookup_error(e.into()))?;
    let grants = relation_grants_in_txn(&rt, tenant, names, role_id)
        .map_err(crate::catalog::table_lookup_error)?;
    for (name, granted) in names.iter().zip(&grants) {
        if granted.is_none() && parsed_relations.iter().any(|p| p == name) {
            return Err(SqlSurfaceError::undefined_table(
                crate::catalog::namespace::relation_name_part(name),
            ));
        }
    }
    Ok(())
}

impl std::fmt::Debug for AclSource<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Latest => "Latest",
            Self::Snapshot(_) => "Snapshot",
            Self::Begin(_) => "Begin",
            Self::Writer(_) => "Writer",
            Self::WriterGuarded(_) => "WriterGuarded",
        })
    }
}

/// 通常 SQL の構文解析の結果として権限ゲートへ渡す、参照先の確認の文脈。
#[derive(Debug, Clone, Copy)]
pub(crate) struct ParsedScope<'a> {
    /// ACL と relation の存在確認の読み取り元。
    pub(crate) acl_src: AclSource<'a>,
    /// 構文解析がカタログで実在を確認した relation 名（ビュー展開前のビュー自身を含む）。
    pub(crate) parsed_relations: &'a [String],
    /// 構文解析が展開したビューの定義（[`super::view_body`] が、カタログの今の定義と違えば両方を判定するために使う）。
    pub(crate) expanded: &'a [ExpandedView],
}

/// 最上位の解析が解決した名前（`scope`）に、実行の段で解析される問い合わせが直接参照する表の名前を足す
/// （[`super::deferred`]。どちらも解析が実在を確認した名前）。
pub(super) fn with_deferred(
    storage: &Storage,
    session: &SessionState,
    resolved_tokens: &[Token],
    scope: ParsedScope<'_>,
) -> Result<Vec<String>, SqlSurfaceError> {
    let mut names = scope.parsed_relations.to_vec();
    let deferred = super::deferred::deferred_relation_names(
        storage,
        session.temp_tables(),
        resolved_tokens,
        scope.acl_src,
    )?;
    for name in deferred {
        if !names.contains(&name) {
            names.push(name);
        }
    }
    Ok(names)
}

/// 権限検査の対象（[`gate_targets`] の結果）。
#[derive(Debug)]
pub(crate) struct GateTargets {
    /// 判定する relation 名。
    pub(crate) names: Vec<String>,
    /// `names` のうち、解析が実在を確認した名前。ACL の照会の時点で見つからなければ拒否する。
    pub(crate) parsed_relations: Vec<String>,
}

/// 文が参照する relation を集める唯一の関数。成功した解析のゲートと、失敗した解析の判定（`core::failed_parse_gate`）が
/// 共有し、対象の表が食い違わないようにする。
pub(crate) fn gate_targets(
    storage: &Storage,
    session: &SessionState,
    resolved_tokens: &[Token],
    scope: ParsedScope<'_>,
) -> Result<GateTargets, SqlSurfaceError> {
    let parsed_relations = with_deferred(storage, session, resolved_tokens, scope)?;
    Ok(gate_targets_of(resolved_tokens, parsed_relations))
}

/// [`gate_targets`] の、後で解析される本体の表まで集め終えた名前（`parsed_relations`）を受け取る版。
pub(crate) fn gate_targets_of(
    resolved_tokens: &[Token],
    parsed_relations: Vec<String>,
) -> GateTargets {
    GateTargets {
        names: gate_relation_names(resolved_tokens, &parsed_relations),
        parsed_relations,
    }
}

/// 権限検査の対象にする relation 名の合成（トークン収集器の候補 ∪ 解析が外側の文で直接解決した名前）。
/// 収集器は字句の推測で構文語・別名を除くため取りこぼし（偽陰性。実表 `"if"`・`"only"` を構文語と誤認する
/// 等）がありうる。解析（`RelationHits`）が深さ 0 で relation として解決した名前は、収集器が除外したかに
/// かかわらず必ず加える。ビューの展開中に引かれた基底表は記録の段で除かれており（ビュー所有者の権限で読む
/// 扱い。ADR §12）、基底表と同名の別名・列名があっても検査対象に戻らない。
pub(super) fn gate_relation_names(
    resolved_tokens: &[Token],
    direct_relations: &[String],
) -> Vec<String> {
    let mut names = crate::sql::search_path::resolved_relation_ref_names(resolved_tokens);
    for rel in direct_relations {
        if !names.contains(rel) {
            names.push(rel.clone());
        }
    }
    names
}

/// 解決済みの relation 名の並びに対する判定（全列を要求する版。HTTP 表層の入口とテストが共有する）。
/// 全名に同じ `required_bits` を課す。
pub(super) fn require_relations(
    storage: &Storage,
    tenant: &str,
    principal: &Principal,
    required_bits: u16,
    candidates: &[String],
    acl_src: AclSource<'_>,
    parsed_relations: &[String],
) -> Result<(), SqlSurfaceError> {
    let wants: Vec<Want> = candidates
        .iter()
        .flat_map(|n| Want::all(n, required_bits))
        .collect();
    require_relations_bits(
        storage,
        tenant,
        principal,
        &wants,
        &[],
        acl_src,
        parsed_relations,
    )
}

/// relation ごと・権限ビットごとに列の仕様が異なる版の判定（#1968 の書き込み系・COPY ゲートと共有する
/// 唯一の ACL 照会点）。relation 名の種類数の上限と列名の数の上限を ACL の照会より前に検査する（untrusted 入力）。
/// `tokens` は `Scan` の列集合に使う名前解決済みの字句列（持たない入口は空）。
pub(super) fn require_relations_bits(
    storage: &Storage,
    tenant: &str,
    principal: &Principal,
    wants: &[Want],
    tokens: &[Token],
    acl_src: AclSource<'_>,
    parsed_relations: &[String],
) -> Result<(), SqlSurfaceError> {
    let scope = ParsedScope {
        acl_src,
        parsed_relations,
        expanded: &[],
    };
    require_expanded_relations(storage, tenant, principal, wants, tokens, scope)
}

/// [`require_relations_bits`] の、解析が展開したビューの定義（`scope.expanded`）を使う版。
pub(super) fn require_expanded_relations(
    storage: &Storage,
    tenant: &str,
    principal: &Principal,
    wants: &[Want],
    tokens: &[Token],
    scope: ParsedScope<'_>,
) -> Result<(), SqlSurfaceError> {
    let ParsedScope {
        acl_src,
        parsed_relations,
        expanded,
    } = scope;
    let names = acl_names(principal, wants)?;
    if wants.is_empty() {
        return Ok(());
    }
    // 明示 Tx（BEGIN 時のスナップショットで解析・実行する経路）では、ACL と relation の存在確認も同じ
    // スナップショットで引く（BEGIN 後に別セッションが DROP した表を旧スナップショットで読ませない）。
    match acl_src {
        AclSource::Snapshot(snap) | AclSource::Begin(snap) => evaluate_expanded_in_txn(
            principal,
            snap,
            tenant,
            &names,
            wants,
            tokens,
            parsed_relations,
            expanded,
        ),
        AclSource::WriterGuarded(w) => {
            if let Some(role) = principal
                .current_role_id()
                .filter(|_| principal.needs_acl_lookup())
            {
                reject_names_created_in_txn(storage, tenant, role, &names, parsed_relations)?;
            }
            evaluate_expanded_in_txn(
                principal,
                w,
                tenant,
                &names,
                wants,
                tokens,
                parsed_relations,
                expanded,
            )
        }
        // 失敗・不在でも `Latest` へ落とさない（fail-closed）。
        AclSource::Writer(w) => evaluate_expanded_in_txn(
            principal,
            w,
            tenant,
            &names,
            wants,
            tokens,
            parsed_relations,
            expanded,
        ),
        AclSource::Latest => {
            use redb::ReadableDatabase;
            let rt = storage
                .db()
                .begin_read()
                .map_err(|e| crate::catalog::table_lookup_error(e.into()))?;
            evaluate_expanded_in_txn(
                principal,
                &rt,
                tenant,
                &names,
                wants,
                tokens,
                parsed_relations,
                expanded,
            )
        }
    }
}

/// ACL を照会する relation 名（件数・列数の上限を検査する）。ACL を引かない主体は空で、参照の数も制限しない（1 件ごとの照会は
/// ビューの有無だけ）。
fn acl_names(principal: &Principal, wants: &[Want]) -> Result<Vec<String>, SqlSurfaceError> {
    if !principal.needs_acl_lookup() {
        return Ok(Vec::new());
    }
    let names = recorded_relation_names(wants)?;
    columns::check_explicit_count(wants)?;
    Ok(names)
}

/// 同一スナップショット `src` での ACL の取得と、`wants` の判定（読み取り・書き込み・COPY・分割実行の
/// チャンク再判定が共有する）。参照する表・ビュー自身を実行者の権限で判定し、続けてビューの本文を所有者の権限で判定する
/// （[`super::view_body`]）。未束縛の主体は判定しない。所有者相当の主体は本文だけを判定する。
pub(super) fn evaluate_in_txn<R: crate::storage::read_source::ReadSource>(
    principal: &Principal,
    src: &R,
    tenant: &str,
    names: &[String],
    wants: &[Want],
    tokens: &[Token],
    parsed_relations: &[String],
) -> Result<(), SqlSurfaceError> {
    evaluate_expanded_in_txn(
        principal,
        src,
        tenant,
        names,
        wants,
        tokens,
        parsed_relations,
        &[],
    )
}

/// [`evaluate_in_txn`] の、解析が展開したビューの定義 `expanded` を使う版。
#[allow(clippy::too_many_arguments)]
pub(super) fn evaluate_expanded_in_txn<R: crate::storage::read_source::ReadSource>(
    principal: &Principal,
    src: &R,
    tenant: &str,
    names: &[String],
    wants: &[Want],
    tokens: &[Token],
    parsed_relations: &[String],
    expanded: &[ExpandedView],
) -> Result<(), SqlSurfaceError> {
    if principal.needs_acl_lookup() {
        judge_in_txn(
            principal,
            src,
            tenant,
            names,
            wants,
            tokens,
            parsed_relations,
        )?;
    }
    super::view_body::require_view_bodies(principal, src, tenant, wants, expanded)
}

/// 参照する表・ビュー自身の判定。表単位のビットで満たせる要求は列を見ない（高速経路）。満たせない列で
/// 満たせるビットだけ、relation の形を引いて列の仕様を解決し、列単位の付与で判定する。
pub(super) fn judge_in_txn<R: crate::storage::read_source::ReadSource>(
    principal: &Principal,
    src: &R,
    tenant: &str,
    names: &[String],
    wants: &[Want],
    tokens: &[Token],
    parsed_relations: &[String],
) -> Result<(), SqlSurfaceError> {
    let role_id = principal.current_role_id().unwrap_or(0);
    let needed = |name: &str| {
        wants
            .iter()
            .filter(|w| w.relation == name)
            .fold(0u16, |acc, w| acc | w.bits)
    };
    let grants = relation_grants_needed_in_txn(src, tenant, names, role_id, needed)
        .map_err(crate::catalog::table_lookup_error)?;
    for (name, granted) in names.iter().zip(&grants) {
        if granted.is_none() {
            // 準備済み文（Parse 済みで名前解決済みのトークン列）の参照先が消えている場合は、別セッションの
            // DROP 後に展開済みの文だけが残った状態であり、検査を省略すると SET ROLE 後のロールが
            // 権限なしで基底表を読める認可バイパスになる。fail-closed で拒否する（fail-open にしない）。
            // 通常 SQL でも、構文解析がカタログで実在を確認した名前（`parsed_relations`。ビュー展開前の
            // ビュー自身を含む）が ACL 照会の時点で見つからないなら、解析後に別セッションが DROP した
            // 参照先であり、検査を省略すると展開済みの基底表を権限なしで読めてしまう。拒否する。
            // 解析で実在を確認できなかった名前（構文語・別名などの誤分類）だけを読み飛ばす。
            if parsed_relations.iter().any(|p| p == name) {
                // 残っている参照先のどれかに権限を 1 つも持たなければ、そちらを先に返す（失敗した解析の判定
                // `core::failed_parse_gate` と同じ順番）。
                if grants.iter().flatten().any(|g| g.holds_nothing()) {
                    return Err(SqlSurfaceError::RelationPermissionDenied);
                }
                // 内部キー（`#<schema_id>.<name>`）は利用者へ出さない（ADR D2）。公開名の名前部だけを返す。
                return Err(SqlSurfaceError::undefined_table(
                    crate::catalog::namespace::relation_name_part(name),
                ));
            }
        }
    }
    let existing = grants.iter().filter(|g| g.is_some()).count();
    let mut shapes: Vec<Option<RelationShape>> = vec![None; names.len()];
    for want in wants {
        let Some(idx) = names.iter().position(|n| *n == want.relation) else {
            continue;
        };
        let Some(Some(g)) = grants.get(idx) else {
            continue;
        };
        // 表単位で満たせない要求のうち、列単位の付与で満たせうるものだけ列を評価する。
        let needs_columns = want.bits & columns::COLUMN_PRIVILEGES & !g.table_bits != 0
            && !g.column_bits.is_empty();
        let mut cover = 0u16;
        if needs_columns {
            if shapes.get(idx).is_some_and(|s| s.is_none()) {
                let shape = relation_shape_in_txn(src, &want.relation)
                    .map_err(crate::catalog::table_lookup_error)?;
                if let Some(slot) = shapes.get_mut(idx) {
                    *slot = Some(shape);
                }
            }
            if let Some(Some(shape)) = shapes.get(idx) {
                let demand = columns::resolve(&want.cols, shape, tokens, existing <= 1)?;
                cover =
                    columns::cover_bits(want.bits, g.table_bits, &g.column_bits, &demand, shape);
            }
        }
        check(
            principal,
            PrivilegeTarget::RelationColumns {
                required_bits: want.bits,
                granted_bits: g.table_bits,
                column_cover_bits: cover,
            },
        )?;
    }
    Ok(())
}

/// 持ち越したカーソルの再検査（`sql::cursor_recheck`。ADR `docs/design/sql-cursor-with-hold.md` D4・Issue #3573）用の
/// 入口。宣言時に権限ゲートへ渡した要求（`wants`・名前解決済みトークン・解析が確認した relation 名）を、呼び出し元が
/// 開いた読み取り源 `src` 1 つで判定し直す。名前の導出・件数の上限・列数の上限は [`require_relations_bits`] と同じ検査を
/// 通し、判定は [`evaluate_in_txn`] へそのまま渡す（第 2 の判定系を作らない）。`src` 以外のカタログは読まない。
/// 現在ロール未束縛の主体は、宣言時と同じく判定しない。所有者相当の主体は、ビューの本文だけを判定する。
pub(crate) fn recheck_recorded_in_txn<R: crate::storage::read_source::ReadSource>(
    principal: &Principal,
    src: &R,
    tenant: &str,
    wants: &[Want],
    tokens: &[Token],
    parsed_relations: &[String],
) -> Result<(), SqlSurfaceError> {
    recheck_expanded_in_txn(principal, src, tenant, wants, tokens, parsed_relations, &[])
}

/// [`recheck_recorded_in_txn`] の、解析が展開したビューの定義 `expanded` を使う版（占有の後の再判定
/// [`super::writer_recheck`]）。
pub(super) fn recheck_expanded_in_txn<R: crate::storage::read_source::ReadSource>(
    principal: &Principal,
    src: &R,
    tenant: &str,
    wants: &[Want],
    tokens: &[Token],
    parsed_relations: &[String],
    expanded: &[ExpandedView],
) -> Result<(), SqlSurfaceError> {
    if principal.current_role_id().is_none() || wants.is_empty() {
        return Ok(());
    }
    evaluate_expanded_in_txn(
        principal,
        src,
        tenant,
        &acl_names(principal, wants)?,
        wants,
        tokens,
        parsed_relations,
        expanded,
    )
}

/// 要求の並びから relation 名の種類を集める（重複除去。[`MAX_READ_RELATION_REFS`] 超過は `54000`）。
/// [`require_relations_bits`] の名前の導出と、持ち越したカーソルの記録・再検査が共有する。
pub(crate) fn recorded_relation_names(wants: &[Want]) -> Result<Vec<String>, SqlSurfaceError> {
    let mut names: Vec<String> = Vec::new();
    for w in wants {
        if !names.contains(&w.relation) {
            names.push(w.relation.clone());
        }
        if names.len() > MAX_READ_RELATION_REFS {
            return Err(SqlSurfaceError::payload_too_large(
                "too many relation references",
            ));
        }
    }
    Ok(names)
}

/// 表名を直接受け取る入口（HTTP 表層の bound 読み取り API）用。`table` は解決済みの relation キー。
/// 現在ロール未束縛のセッションは何もしない。束縛前なので列は特定できず、全列への SELECT
/// （表単位、または全列への列単位の付与）を要求する。
pub(crate) fn require_table_select(
    storage: &Storage,
    tenant: &str,
    session: &SessionState,
    table: &str,
) -> Result<(), SqlSurfaceError> {
    let principal = Principal::from_session(session);
    if settled_without_acl(&principal, PRIV_SELECT)? {
        return Ok(());
    }
    require_relations(
        storage,
        tenant,
        &principal,
        PRIV_SELECT,
        &[table.to_string()],
        AclSource::Latest,
        &[],
    )
}

/// 呼び出し主体が `relation` に付与を 1 つも持たないか（表単位・列単位とも。INHERIT 閉包・PUBLIC を含み、
/// 所有者は付与ありと数える）。
/// - 戻り値: `Some(true)` は付与ゼロ、`Some(false)` は付与あり、`None` は ACL 源に `relation` が無い。
/// - 現在ロール未束縛・運用者権限は `Some(false)`（呼び出し側は従来どおり判定する）。
/// - エラー: 読み取りの失敗・中断は伝播する（fail-closed）。
pub(crate) fn relation_grant_absence(
    storage: &Storage,
    tenant: &str,
    session: &SessionState,
    relation: &str,
    acl_src: AclSource<'_>,
) -> Result<Option<bool>, SqlSurfaceError> {
    let keys = [relation.to_string()];
    let absences = relation_grant_absences(storage, tenant, session, &keys, acl_src)?;
    Ok(absences.into_iter().next().flatten())
}

/// 解析が失敗した文が直接参照する `relations` のうち、ビューの本文の判定（[`super::view_body::require_any_on_bodies`]）を、
/// 利用者自身の権限（[`relation_grant_absences`]）と同じ読み取り元で行う。
pub(crate) fn require_any_on_view_bodies(
    storage: &Storage,
    tenant: &str,
    session: &SessionState,
    relations: &[String],
    expanded: &[ExpandedView],
    acl_src: AclSource<'_>,
) -> Result<(), SqlSurfaceError> {
    use super::view_body::require_any_on_bodies as require;
    let principal = Principal::from_session(session);
    match acl_src {
        AclSource::Snapshot(src) | AclSource::Begin(src) => {
            require(&principal, src, tenant, relations, expanded)
        }
        AclSource::Writer(src) | AclSource::WriterGuarded(src) => {
            require(&principal, src, tenant, relations, expanded)
        }
        AclSource::Latest => {
            use redb::ReadableDatabase;
            let rt = storage
                .db()
                .begin_read()
                .map_err(|e| crate::catalog::table_lookup_error(e.into()))?;
            require(&principal, &rt, tenant, relations, expanded)
        }
    }
}

/// [`relation_grant_absence`] を `relations` の全部についてまとめて求める版（ロールの閉包と読み取り Tx は 1 回だけ引く）。
/// 戻り値は `relations` と同じ順・同じ件数。
pub(crate) fn relation_grant_absences(
    storage: &Storage,
    tenant: &str,
    session: &SessionState,
    relations: &[String],
    acl_src: AclSource<'_>,
) -> Result<Vec<Option<bool>>, SqlSurfaceError> {
    let principal = Principal::from_session(session);
    if !principal.needs_acl_lookup() {
        return Ok(vec![Some(false); relations.len()]);
    }
    let role_id = principal.current_role_id().unwrap_or(0);
    // 確定済みのカタログに実在するか（[`AclSource::WriterGuarded`] だけが絞り込む）。
    let mut committed: Option<Vec<bool>> = None;
    let grants = match acl_src {
        AclSource::Snapshot(src) | AclSource::Begin(src) => {
            relation_grants_in_txn(src, tenant, relations, role_id)
        }
        AclSource::Writer(src) => relation_grants_in_txn(src, tenant, relations, role_id),
        AclSource::WriterGuarded(src) => {
            // 同じ Tx で作った関係（確定済みに無い）は、`Latest` と同じく ACL 源に無いものとして扱う。
            use redb::ReadableDatabase;
            let rt = storage
                .db()
                .begin_read()
                .map_err(|e| crate::catalog::table_lookup_error(e.into()))?;
            let found = relation_grants_in_txn(&rt, tenant, relations, role_id)
                .map_err(crate::catalog::table_lookup_error)?;
            committed = Some(found.iter().map(Option::is_some).collect());
            relation_grants_in_txn(src, tenant, relations, role_id)
        }
        AclSource::Latest => {
            use redb::ReadableDatabase;
            let rt = storage
                .db()
                .begin_read()
                .map_err(|e| crate::catalog::table_lookup_error(e.into()))?;
            relation_grants_in_txn(&rt, tenant, relations, role_id)
        }
    }
    .map_err(crate::catalog::table_lookup_error)?;
    Ok(grants
        .into_iter()
        .enumerate()
        .map(|(i, g)| {
            let known = committed
                .as_ref()
                .is_none_or(|c| c.get(i).copied().unwrap_or(false));
            g.filter(|_| known).map(|g| g.holds_nothing())
        })
        .collect())
}

#[cfg(test)]
mod tests;
