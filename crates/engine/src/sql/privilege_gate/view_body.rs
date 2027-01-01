//! ビューの本文が読む表・ビューの権限（SQL-40・RLS-12・SQL-38 のポインタ。Issue #4693・#4675。設計記録:
//! `docs/design/privilege-check-paths.md` の「ビューの本文の権限」節）。
//!
//! 利用者に求めるのはビュー自身の権限だけで、本文の表・ビューは、参照の時点のビューの所有者の権限で判定する。呼び出し元は
//! ACL の判定点（[`super::read::evaluate_in_txn`]）・`LOCK TABLE`（[`super::lock`]）・権限ゲートの対象外の文のうち行を読む
//! もの（`CREATE TABLE AS`・`CREATE MATERIALIZED VIEW`・`REFRESH MATERIALIZED VIEW`）・解析が失敗した文の判定
//! （`core::failed_parse_gate`）。
//!
//! 判定は `postgres:17.11` の実測に合わせる:
//! - 入れ子のビューは、それを直接読むビューの所有者で 1 段ずつ判定する。
//! - 利用者が全権限を持っていても、所有者の不足は拒否する。所有者の全権限（初期ロール）はカタログから引く。
//! - 書き込みは、文がビューに求めるのと同じ権限を本文の表にも求める。文が `INSTEAD OF` のトリガーで動くとき（振り分けは
//!   [`crate::sql::view_write_dispatch`]）だけは、`INSERT` は何も求めず、`UPDATE`・`DELETE` は `SELECT` だけを求める。
//!
//! PostgreSQL と違うもの:
//! - 所有者の記録が無いビュー（ロールに束縛しない主体・ほかのテナントが作った共有のビュー）は、本文が直接読む物を判定
//!   しない。その内側に所有者のあるビューがあれば、そこからは判定する。
//! - 所有者の列単位の付与は、本文が読む物が 1 つのときだけ本文の列で判定し、2 つ以上なら全列を求める。書き込みも全列を求める。
//!
//! 現在ロールが未束縛の主体は、ほかの文と同じくオブジェクト権限を判定しない。拒否は固定文言の `42501` で、名前・ロールを
//! 含めない（本文が読む物の不在・読めない本文も同じ応答にする）。

use std::collections::{BTreeMap, BTreeSet};

use crate::catalog::namespace::relation_name_part;
use crate::catalog::privilege::owner::owner_of_in_txn;
use crate::catalog::privilege::{
    relation_grants_in_txn, PrivilegeObject, PRIV_DELETE, PRIV_INSERT, PRIV_SELECT, PRIV_UPDATE,
};
use crate::catalog::role::bootstrap::bootstrap_privileges_in_txn;
use crate::catalog::trigger::{list_triggers_in_source, TriggerDef};
use crate::catalog::{table_lookup_error, ViewDef, ViewWriteSnapshot};
use crate::nesting_limits::NestingLimits;
use crate::sql::allowlist::{
    stored_view_body_relations, validate_sql_tokens_with_subquery_ctx_limits, SqlSurfaceError,
    StoredBodyRelations, TableLookup,
};
use crate::sql::lexer::{tokenize_stored_view_body, Token};
use crate::sql::mode::SessionState;
use crate::sql::temp_catalog::{
    ExpandedView, RelationHits, SessionRelationLookup, SessionTempCatalog,
};
use crate::storage::read_source::ReadSource;

use super::columns::{ColumnSpec, Want};
use super::read::judge_in_txn;
use super::{check, Principal, PrivilegeTarget};

/// ビューへ書く文が使う権限。
const WRITES: u16 = PRIV_INSERT | PRIV_UPDATE | PRIV_DELETE;

/// ビューの本文が読む物へ求める権限。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Demand {
    /// どれか 1 つを表単位で持てばよい（`LOCK TABLE`）。
    AnyOf(u16),
    /// 権限の種類を問わず、列単位の付与も含めて何か 1 つを持てばよい（解析が失敗した文。利用者自身の権限の判定と同じ基準）。
    Anything,
    /// すべてを持つ（それ以外の文）。`row_lock` は行ロック句の `UPDATE`（いずれかの列でよい）。
    Each { bits: u16, row_lock: bool },
}

impl Demand {
    /// 要求 `wants` のうちビュー `view` への分を、本文へ求める権限にする。`triggers` は、そのビューのトリガー。文のコマンドを
    /// トリガーが置き換えるときだけ、書き込みの権限を求めない（実行の振り分けと同じ [`ViewWriteCommand::is_replaced_by`]）。
    fn of_statement(wants: &[Want], view: &str, triggers: &[TriggerDef]) -> Self {
        let (mut all, mut row_lock) = (0u16, false);
        for w in wants.iter().filter(|w| w.relation == view) {
            let mut bits = w.bits;
            // 行ロック句だけが `UPDATE` を「いずれかの列」で求める（`read::read_wants`）。
            if bits & PRIV_UPDATE != 0 && w.cols == ColumnSpec::Any {
                row_lock = true;
                bits &= !PRIV_UPDATE;
            }
            if let Some(command) = w.command.filter(|_| bits & WRITES != 0) {
                if triggers.iter().any(|t| command.is_replaced_by(t)) {
                    bits = (bits & !WRITES) | command.bits_when_replaced();
                }
            }
            all |= bits;
        }
        // ほかの権限（`TRUNCATE` など）を使う文はビューを対象にできず、別の理由で拒否される。
        Self::Each {
            bits: all & (PRIV_SELECT | WRITES),
            row_lock,
        }
    }

    fn is_empty(self) -> bool {
        matches!(
            self,
            Self::AnyOf(0)
                | Self::Each {
                    bits: 0,
                    row_lock: false
                }
        )
    }
}

/// 判定に使うビューの定義（1 回の判定の間だけ覚える）。
///
/// 解析が展開した定義がカタログの今の定義と違うビュー（解析の後に別のセッションが作り直したもの）は、全部の本文を判定する。
/// 拡張クエリは、準備と束縛の両方で展開した定義を渡す（`core/temp_route.rs` の `SessionRoutedSql`）ので、どちらの本文を実行しても
/// 判定していない本文にはならない。
struct Views<'a, R: ReadSource> {
    catalog: ViewWriteSnapshot<'a, R>,
    expanded: &'a [ExpandedView],
    known: BTreeMap<String, Vec<ViewDef>>,
}

impl<'a, R: ReadSource> Views<'a, R> {
    fn over(src: &'a R, expanded: &'a [ExpandedView]) -> Self {
        Self {
            catalog: ViewWriteSnapshot::over(src),
            expanded,
            known: BTreeMap::new(),
        }
    }

    /// `name` の定義。ビューでなければ空。
    fn get(&mut self, name: &str) -> Result<&[ViewDef], SqlSurfaceError> {
        if !self.known.contains_key(name) {
            let mut defs: Vec<ViewDef> = self.catalog.view_definition(name)?.into_iter().collect();
            let current = !defs.is_empty();
            for e in self.expanded.iter().filter(|e| e.name == name) {
                if !current {
                    // 解析の後に消えたか、別の種類の物に変わった（fail-closed）。
                    return Err(SqlSurfaceError::RelationPermissionDenied);
                }
                if !defs.contains(&e.def) {
                    defs.push(e.def.clone());
                }
            }
            self.known.insert(name.to_string(), defs);
        }
        Ok(self.known.get(name).map_or(&[], Vec::as_slice))
    }

    /// 文が名前を書いた `name` がビューか。解析の後に消えていれば、所有者相当の主体にも表と同じ `42P01` を返す。
    fn names_view(&mut self, name: &str) -> Result<bool, SqlSurfaceError> {
        match self.get(name).map(|defs| !defs.is_empty()) {
            Err(SqlSurfaceError::RelationPermissionDenied)
                if !self.catalog.table_exists(name)? =>
            {
                Err(SqlSurfaceError::undefined_table(relation_name_part(name)))
            }
            other => other,
        }
    }
}

/// 要求 `wants` が名指しするビューの本文を判定する。`executor` は文の実行者で、束縛済みであること（未束縛は何もしない）。
///
/// `expanded` は、解析が展開したビューの定義（[`Views`]）。
pub(super) fn require_view_bodies<R: ReadSource>(
    executor: &Principal,
    src: &R,
    tenant: &str,
    wants: &[Want],
    expanded: &[ExpandedView],
) -> Result<(), SqlSurfaceError> {
    if executor.current_role_id().is_none() {
        return Ok(());
    }
    let mut views = Views::over(src, expanded);
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    let mut pending: Vec<(String, Demand)> = Vec::new();
    for want in wants {
        let view = want.relation.as_str();
        if !seen.insert(view) || !views.names_view(view)? {
            continue;
        }
        // トリガーは、文が直接書くビューのものだけを見る（内側のビューのトリガーは使われず、表へ直接書く）。
        let triggers = if wants
            .iter()
            .any(|w| w.relation == view && w.command.is_some())
        {
            list_triggers_in_source(src, tenant, view).map_err(table_lookup_error)?
        } else {
            Vec::new()
        };
        let demand = Demand::of_statement(wants, view, &triggers);
        pending.push((view.to_string(), demand));
    }
    walk(executor, src, tenant, &mut views, pending)
}

/// 解析が失敗した文が直接参照する `relations` のうち、ビューの本文を判定する。所有者が、本文の読む物のどれかに権限を 1 つも
/// 持たなければ拒否する（成功した文と違う応答から、本文の表の列・型を分からせない）。`expanded` は失敗した解析が展開した定義。
pub(super) fn require_any_on_bodies<R: ReadSource>(
    executor: &Principal,
    src: &R,
    tenant: &str,
    relations: &[String],
    expanded: &[ExpandedView],
) -> Result<(), SqlSurfaceError> {
    if executor.current_role_id().is_none() {
        return Ok(());
    }
    let mut views = Views::over(src, expanded);
    let mut pending: Vec<(String, Demand)> = Vec::new();
    for name in relations {
        if views.names_view(name)? {
            pending.push((name.clone(), Demand::Anything));
        }
    }
    walk(executor, src, tenant, &mut views, pending)
}

/// `LOCK TABLE` の対象のビュー `name` の本文を判定する。
pub(super) fn require_lockable_body<R: ReadSource>(
    executor: &Principal,
    src: &R,
    tenant: &str,
    name: &str,
    any_of: u16,
) -> Result<(), SqlSurfaceError> {
    if executor.current_role_id().is_none() {
        return Ok(());
    }
    let pending = vec![(name.to_string(), Demand::AnyOf(any_of))];
    walk(executor, src, tenant, &mut Views::over(src, &[]), pending)
}

/// 権限ゲートの対象外の文（`CREATE TABLE AS` など）の問い合わせ `tokens` が直接参照するビューの本文を、`SELECT` で判定する。
/// 参照する表・ビュー自身の権限は、これらの文の主体の検査（DDL の権限）が別に決める。部分クエリの中は実行の段
/// （[`super::deferred::DeferredBodies`]）が判定する。
pub(crate) fn require_query_view_bodies<R: ReadSource>(
    src: &R,
    tenant: &str,
    session: &SessionState,
    tokens: &[Token],
    limits: NestingLimits,
) -> Result<(), SqlSurfaceError> {
    if session.current_role_id().is_none() {
        return Ok(());
    }
    let hits = RelationHits::default();
    let no_temp = SessionTempCatalog::default();
    let catalog = ViewWriteSnapshot::over(src);
    let lookup =
        SessionRelationLookup::new(&catalog, &no_temp, hits.temp_cell()).with_recorded_names(&hits);
    validate_sql_tokens_with_subquery_ctx_limits(tokens, &lookup, 0, limits)?;
    require_relation_view_bodies(src, tenant, session, &hits.recorded_names())
}

/// [`require_query_view_bodies`] の、直接参照する表・ビューの名前が分かっている版（`CREATE`・`REFRESH MATERIALIZED VIEW`）。
pub(crate) fn require_relation_view_bodies<R: ReadSource>(
    src: &R,
    tenant: &str,
    session: &SessionState,
    relations: &[String],
) -> Result<(), SqlSurfaceError> {
    let wants: Vec<Want> = relations
        .iter()
        .flat_map(|n| Want::all(n, PRIV_SELECT))
        .collect();
    require_view_bodies(&Principal::from_session(session), src, tenant, &wants, &[])
}

/// `pending` のビューの本文を、入れ子をたどって判定する。同じビュー・同じ要求は 1 回だけ見る（本文の判定に使う主体は、
/// たどり着いた経路によらずそのビューだけで決まる）。
fn walk<R: ReadSource>(
    executor: &Principal,
    src: &R,
    tenant: &str,
    views: &mut Views<'_, R>,
    mut pending: Vec<(String, Demand)>,
) -> Result<(), SqlSurfaceError> {
    let denied = || SqlSurfaceError::RelationPermissionDenied;
    let mut seen: BTreeSet<(String, Demand)> = pending.iter().cloned().collect();
    while let Some((name, demand)) = pending.pop() {
        if demand.is_empty() {
            continue;
        }
        let owner = view_owner_principal(src, tenant, executor, &name)?;
        let defs = views.get(&name)?.to_vec();
        if defs.is_empty() {
            return Err(denied());
        }
        // 所有者の権限を引く判定は、読む物の存在を同じ照会で確かめる（`judge_in_txn`）。引かない所有者の分だけ、ここで見る。
        let unchecked = owner.as_ref().is_some_and(|o| !o.needs_acl_lookup());
        for def in &defs {
            let (relations, tokens) = body_relations(def)?;
            let mut inner = Vec::new();
            for relation in &relations {
                if !views.get(relation)?.is_empty() {
                    inner.push(relation.clone());
                } else if unchecked && !views.catalog.table_exists(relation)? {
                    // 本文が読む物を確かめられない（fail-closed）。
                    return Err(denied());
                }
            }
            // 所有者の記録が無い段は、その段の判定だけを省く。内側のビューは、それぞれの所有者で判定する。
            if let Some(owner) = &owner {
                require_of_owner(owner, src, tenant, &relations, &tokens, demand)?;
            }
            for relation in inner {
                let next = (relation, demand);
                if seen.insert(next.clone()) {
                    pending.push(next);
                }
            }
        }
    }
    Ok(())
}

/// 本文 `tokens` が読む `relations` に、`owner` が `demand` の権限を持つか。
fn require_of_owner<R: ReadSource>(
    owner: &Principal,
    src: &R,
    tenant: &str,
    relations: &[String],
    tokens: &[Token],
    demand: Demand,
) -> Result<(), SqlSurfaceError> {
    let (bits, row_lock) = match demand {
        Demand::AnyOf(any_of) => {
            for relation in relations {
                check_any(src, tenant, owner, relation, any_of)?;
            }
            return Ok(());
        }
        Demand::Anything => {
            let Some(role) = owner.current_role_id().filter(|_| owner.needs_acl_lookup()) else {
                return Ok(());
            };
            let grants =
                relation_grants_in_txn(src, tenant, relations, role).map_err(table_lookup_error)?;
            // 見つからない物も拒否する（fail-closed）。
            let lacks = grants
                .iter()
                .any(|g| g.as_ref().is_none_or(|g| g.holds_nothing()));
            return if lacks {
                Err(SqlSurfaceError::RelationPermissionDenied)
            } else {
                Ok(())
            };
        }
        Demand::Each { bits, row_lock } => (bits, row_lock),
    };
    if !owner.needs_acl_lookup() {
        return check(
            owner,
            PrivilegeTarget::Relation {
                required_bits: bits,
                granted_bits: 0,
            },
        )
        .map(|_| ());
    }
    let mut wants: Vec<Want> = Vec::new();
    for relation in relations {
        wants.extend(Want::split(relation, bits & PRIV_SELECT, ColumnSpec::Scan));
        wants.extend(Want::all(relation, bits & !PRIV_SELECT));
        if row_lock {
            wants.extend(Want::split(relation, PRIV_UPDATE, ColumnSpec::Any));
        }
    }
    judge_in_txn(owner, src, tenant, relations, &wants, tokens, relations).map_err(|e| match e {
        // 本文が読む物の名前を応答に出さない。
        SqlSurfaceError::UndefinedTable { .. } => SqlSurfaceError::RelationPermissionDenied,
        other => other,
    })
}

/// `principal` が `name` に `any_of` のどれかを表単位で持つか。relation が見つからなければ拒否する。
pub(super) fn check_any<R: ReadSource>(
    src: &R,
    tenant: &str,
    principal: &Principal,
    name: &str,
    any_of: u16,
) -> Result<(), SqlSurfaceError> {
    let held = match principal.current_role_id() {
        Some(role) if principal.needs_acl_lookup() => {
            relation_grants_in_txn(src, tenant, &[name.to_string()], role)
                .map_err(table_lookup_error)?
                .into_iter()
                .next()
                .flatten()
                .is_some_and(|g| g.table_bits & any_of != 0)
        }
        _ => false,
    };
    check(
        principal,
        PrivilegeTarget::Relation {
            required_bits: any_of,
            granted_bits: if held { any_of } else { 0 },
        },
    )
    .map(|_| ())
}

/// 保存済みの本文が直接読む表・ビュー（構文解析の結果と、定義の `FROM` の先頭）と、本文の字句列。読めない本文と、集め
/// 切れない本文は拒否する。
fn body_relations(view: &ViewDef) -> Result<(Vec<String>, Vec<Token>), SqlSurfaceError> {
    let denied = || SqlSurfaceError::RelationPermissionDenied;
    let tokens = tokenize_stored_view_body(&view.body_sql).map_err(|_| denied())?;
    let mut names: BTreeSet<String> =
        match stored_view_body_relations(&tokens).map_err(|_| denied())? {
            StoredBodyRelations::Listed(names) => names.into_iter().collect(),
            StoredBodyRelations::UnlistedFilterSubquery => return Err(denied()),
        };
    names.insert(view.base_relation.clone());
    Ok((names.into_iter().collect(), tokens))
}

/// ビュー `view` の所有者を、本文を判定する主体として返す（記録が無ければ `None`）。所有者の運用者権限はカタログに無く、
/// 本人のセッションでだけ分かるため、実行者が所有者本人でその権限が効いているときは、実行者の主体をそのまま使う。
/// `SET ROLE` で所有者へ切り替えている間は、カタログの初期ロールの権限を引く（matview の `REFRESH` と同じ扱い）。
fn view_owner_principal<R: ReadSource>(
    src: &R,
    tenant: &str,
    executor: &Principal,
    view: &str,
) -> Result<Option<Principal>, SqlSurfaceError> {
    let Some(owner) = owner_of_in_txn(src, tenant, &PrivilegeObject::Table(view.to_string()))
        .map_err(table_lookup_error)?
    else {
        return Ok(None);
    };
    if executor.current_role_id() == Some(owner) && !executor.needs_acl_lookup() {
        return Ok(Some(*executor));
    }
    let mut as_owner = SessionState::default();
    as_owner.bind_role_ids(owner, owner);
    if bootstrap_privileges_in_txn(src, tenant, owner)
        .map_err(table_lookup_error)?
        .all_object_privileges
    {
        as_owner.grant_bootstrap_all_privileges();
    }
    Ok(Some(Principal::from_session(&as_owner)))
}
