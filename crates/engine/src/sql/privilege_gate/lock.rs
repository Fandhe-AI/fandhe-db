//! `LOCK [TABLE]` の権限検査（SQL-38・SQL-40・RLS-12 のポインタ。Issue #4675。設計記録:
//! `docs/design/privilege-check-paths.md` の「`LOCK TABLE` の権限」節）。
//!
//! 呼び出し元は `core/lock_exec.rs` だけで、占有の前（確定済みスナップショット）と後（write txn）の両方から同じ関数を呼ぶ。
//! 判定は `postgres:17.11` の実測に合わせる:
//! - モードごとに決まる権限の**どれか 1 つ**を表単位で持てばよい（[`lock_mode_bits`]）。列単位の付与は数えない。
//! - ビューは、ビュー自身を実行者の権限で、本文が読む表・ビューをそのビューの所有者の権限で判定する（入れ子も同じ。
//!   実行者が全権限を持っていても、ビューの所有者の不足は拒否する）。本文に matview は書けない。
//! - 所有者の記録が無いビュー（ロールに束縛しない主体・ほかのテナントが作った共有のビュー）は、ビュー自身だけを判定し、
//!   本文は判定しない（ビューの `SELECT`・`INSERT`・`UPDATE`・`DELETE` と同じ規則）。
//! - 現在ロールが未束縛の主体は、ほかの文と同じくオブジェクト権限を判定しない。
//!
//! 拒否は固定文言の `42501` で、名前・ロールを含めない。

use std::collections::BTreeSet;

use crate::catalog::privilege::owner::owner_of_in_txn;
use crate::catalog::privilege::{
    relation_grants_in_txn, PrivilegeObject, PRIV_DELETE, PRIV_INSERT, PRIV_MAINTAIN, PRIV_SELECT,
    PRIV_TRUNCATE, PRIV_UPDATE,
};
use crate::catalog::role::bootstrap::bootstrap_privileges_in_txn;
use crate::catalog::{table_lookup_error, ViewDef, ViewWriteSnapshot};
use crate::sql::allowlist::{
    stored_view_body_relations, SqlSurfaceError, StoredBodyRelations, TableLookup,
};
use crate::sql::lexer::tokenize_stored_view_body;
use crate::sql::lock_table::LockMode;
use crate::sql::mode::SessionState;
use crate::storage::read_source::ReadSource;

use super::{check, Principal, PrivilegeTarget};

/// `mode` を許す権限の集合（どれか 1 つでよい）。
fn lock_mode_bits(mode: LockMode) -> u16 {
    let any_mode = PRIV_UPDATE | PRIV_DELETE | PRIV_TRUNCATE | PRIV_MAINTAIN;
    match mode {
        LockMode::AccessShare => any_mode | PRIV_INSERT | PRIV_SELECT,
        LockMode::RowShare | LockMode::RowExclusive => any_mode | PRIV_INSERT,
        LockMode::ShareUpdateExclusive
        | LockMode::Share
        | LockMode::ShareRowExclusive
        | LockMode::Exclusive
        | LockMode::AccessExclusive => any_mode,
    }
}

/// `principal` が `name` に `any_of` のどれかを表単位で持つか。relation が見つからなければ拒否する。
fn check_any<R: ReadSource>(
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

/// `LOCK` の対象 1 件の判定。`Ok(false)` は表でもビューでもない（不在・種別違い。応答は呼び出し元が分類する）。
pub(crate) fn check_lock_target<R: ReadSource>(
    src: &R,
    tenant: &str,
    session: &SessionState,
    mode: LockMode,
    name: &str,
) -> Result<bool, SqlSurfaceError> {
    let catalog = ViewWriteSnapshot::over(src);
    let any_of = lock_mode_bits(mode);
    let executor = Principal::from_session(session);
    if catalog.table_exists(name)? {
        return check_any(src, tenant, &executor, name, any_of).map(|()| true);
    }
    let Some(view) = catalog.view_definition(name)? else {
        return Ok(false);
    };
    check_any(src, tenant, &executor, name, any_of)?;
    if executor.current_role_id().is_some() {
        check_view_body(src, tenant, session, name, view, any_of)?;
    }
    Ok(true)
}

/// ビュー `name` の本文が読む表・ビューを、入れ子をたどって判定する。同じビューは 1 回だけ見る（本文の判定に使う主体は、
/// たどり着いた経路によらずそのビューだけで決まる）。
fn check_view_body<R: ReadSource>(
    src: &R,
    tenant: &str,
    session: &SessionState,
    name: &str,
    view: ViewDef,
    any_of: u16,
) -> Result<(), SqlSurfaceError> {
    let catalog = ViewWriteSnapshot::over(src);
    let mut seen: BTreeSet<String> = BTreeSet::from([name.to_string()]);
    let mut pending: Vec<(String, ViewDef)> = vec![(name.to_string(), view)];
    while let Some((name, view)) = pending.pop() {
        let Some(owner) = view_owner_principal(src, tenant, session, &name)? else {
            continue;
        };
        let mut relations = body_relations(&view.body_sql)?;
        relations.insert(view.base_relation);
        for relation in relations {
            if catalog.table_exists(&relation)? {
                check_any(src, tenant, &owner, &relation, any_of)?;
            } else if let Some(inner) = catalog.view_definition(&relation)? {
                check_any(src, tenant, &owner, &relation, any_of)?;
                if seen.insert(relation.clone()) {
                    pending.push((relation, inner));
                }
            } else {
                // 本文が読む物を確かめられない（fail-closed）。
                return Err(SqlSurfaceError::RelationPermissionDenied);
            }
        }
    }
    Ok(())
}

/// 保存済みの本文が直接読む表・ビューを、構文解析の結果から集める。読めない本文と、集め切れない本文は拒否する。
fn body_relations(body_sql: &str) -> Result<BTreeSet<String>, SqlSurfaceError> {
    let denied = || SqlSurfaceError::RelationPermissionDenied;
    let tokens = tokenize_stored_view_body(body_sql).map_err(|_| denied())?;
    match stored_view_body_relations(&tokens).map_err(|_| denied())? {
        StoredBodyRelations::Listed(names) => Ok(names.into_iter().collect()),
        StoredBodyRelations::UnlistedFilterSubquery => Err(denied()),
    }
}

/// ビュー `view` の所有者を、本文を判定する主体として返す（記録が無ければ `None`）。所有者の運用者権限はカタログに無く、
/// 本人のセッションでだけ分かるため、実行者が所有者本人でその権限が効いているときは、セッションの主体をそのまま使う。
/// `SET ROLE` で所有者へ切り替えている間は、カタログの初期ロールの権限を引く（matview の `REFRESH` と同じ扱い）。
fn view_owner_principal<R: ReadSource>(
    src: &R,
    tenant: &str,
    session: &SessionState,
    view: &str,
) -> Result<Option<Principal>, SqlSurfaceError> {
    let Some(owner) = owner_of_in_txn(src, tenant, &PrivilegeObject::Table(view.to_string()))
        .map_err(table_lookup_error)?
    else {
        return Ok(None);
    };
    if session.current_role_id() == Some(owner) && session.owner_equivalent() {
        return Ok(Some(Principal::from_session(session)));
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
