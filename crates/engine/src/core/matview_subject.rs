//! matview の本文を「誰として」評価するか（評価の主体）の決定（TABLE-42・RLS-13・SQL-40 のポインタ。Issue #4665。設計記録:
//! `docs/design/role-privilege-model.md` の「matview の REFRESH」節）。
//!
//! 役割: `REFRESH`（autocommit・明示 Tx）と 1 文脈の実体化ジョブ（`matview_job`）は、実行者ではなく matview の所有者として
//! 本文を評価する。`TO <ロール>` のポリシーが実行者のロールで判定されると、実行者に見える行が、matview を読むほかのロールへ
//! 渡るため。評価の唯一の入口 `matview_exec::eval_matview_body_for` は [`BodySubject`] を必須の引数で受け取り、中身の
//! ロールは本モジュールでしか作れない。評価の経路を足すときに主体を決め忘れる形は書けない。
//!
//! 不変条件（テナント境界・fail-closed）:
//! - 所有者は評価する文脈のテナントの所有者行だけから引く。別テナントの所有者ロールを当てると、制限（`RESTRICTIVE`）
//!   ポリシーが「効かないロール」として外れうるため、他テナントの文脈へ所有者を流用しない。
//! - 所有者行の無い（記録の導入前・ほかのテナントが作った共有の）matview は、呼び出し元の束縛のまま評価する（従来と同じ）。
//! - 所有者行が指すロールが実在しなければ評価しない（破損。固定文言の内部エラー）。
//! - `row_security` は実行者の値を引き継ぐ。off なら、ポリシーが適用される表を読む本文は拒否される（PostgreSQL 17 と同じ）。
//! - 所有者が本文の relation の `SELECT` を持つことを、評価と同じ write txn で確かめる。省くのは論理ダンプの復元だけ
//!   （[`OwnerSelectCheck::SkippedForRestore`]。行ポリシーは省かない）。

use super::{EngineCore, ParsedSql};
use crate::catalog::materialized::MaterializedViewDef;
use crate::catalog::privilege::owner::owner_of_in_txn;
use crate::catalog::privilege::PrivilegeObject;
use crate::catalog::role::bootstrap::bootstrap_privileges_in_txn;
use crate::catalog::role::roles_exist_by_ids_in_txn;
use crate::catalog::CatalogError;
use crate::datetime::SessionTimeZone;
use crate::policy::PolicyContext;
use crate::sql::allowlist::{SqlSurfaceError, Statement};
use crate::sql::mode::SessionState;
use crate::sql::policy_applicability::{current_row_security, RowSecurityScope};
use crate::sql::privilege_gate::read::{
    classify_statement, require_read_privileges_resolved, AclSource, ParsedScope,
};
use crate::storage::read_source::ReadSource;

/// 本文を評価する主体。中身は非公開で、[`Self::creator`] と [`EngineCore::matview_body_subject_in_txn`] だけが作る。
pub(super) struct BodySubject {
    role: SubjectRole,
    time_zone: SessionTimeZone,
}

enum SubjectRole {
    /// 呼び出し元のスレッドに束縛されたロールのまま評価する（`CREATE` の作成者＝所有者、所有者行の無い matview）。
    Ambient,
    /// matview の所有者（文脈のテナントのロール ID）。
    Owner(u64),
}

impl BodySubject {
    /// `CREATE MATERIALIZED VIEW` の作成者。作成者の現在ロールが同じ write txn で所有者として記録される
    /// （`arm_created_relation_owner`）ため、文の実行区間に束縛済みのロールがそのまま所有者である。
    pub(super) fn creator(session: &SessionState) -> Self {
        Self {
            role: SubjectRole::Ambient,
            time_zone: session.time_zone().clone(),
        }
    }

    /// 評価の区間のロールを束縛する（RAII。成功・失敗・panic のどれでも抜けるときに呼び出し元の束縛へ戻る）。
    pub(super) fn enter(&self) -> Option<RowSecurityScope> {
        match self.role {
            SubjectRole::Ambient => None,
            SubjectRole::Owner(role) => {
                Some(RowSecurityScope::enter(current_row_security(), Some(role)))
            }
        }
    }

    /// 評価用セッションへ写す TimeZone。
    pub(super) fn time_zone(&self) -> &SessionTimeZone {
        &self.time_zone
    }
}

/// 所有者が本文の relation の `SELECT` を持つかの検査の仕方。
#[derive(Clone, Copy)]
pub(super) enum OwnerSelectCheck<'a> {
    /// 検査する。`executor` は文を実行するセッション（ジョブは `None`）。所有者の運用者権限（`--ddl-allowed-users`）は
    /// カタログに無く、所有者本人のセッションでだけ分かるため、本人の実行に限って数える。
    Required { executor: Option<&'a SessionState> },
    /// 論理ダンプの復元だけが使う（[`EngineCore::restore_refresh_materialized_view`]）。
    SkippedForRestore,
}

/// [`EngineCore::matview_body_subject_in_txn`] の失敗。呼び出し元（文・ジョブ）がそれぞれのエラー型へ写す。
pub(super) enum SubjectError {
    /// カタログの読み取りの失敗・破損（所有者のロールの不在を含む）。
    Catalog(CatalogError),
    /// 所有者の `SELECT` の不足（`42501`。relation 名を含まない固定文言）など、検査の拒否。
    Denied(SqlSurfaceError),
}

impl From<CatalogError> for SubjectError {
    fn from(e: CatalogError) -> Self {
        Self::Catalog(e)
    }
}

/// `tenant` に記録された matview `name` の所有者ロール ID（記録が無ければ `None`）。
pub(super) fn matview_owner_in_txn<R: ReadSource>(
    src: &R,
    tenant: &str,
    name: &str,
) -> Result<Option<u64>, CatalogError> {
    owner_of_in_txn(src, tenant, &PrivilegeObject::Table(name.to_string()))
}

impl EngineCore {
    /// 本文 `stmt`（`def` の保存本文から作った評価用の文）の評価の主体を、評価と同じ write txn で決める。
    ///
    /// `tenant` は評価する文脈のテナント、`owner` はそのテナントの所有者行（[`matview_owner_in_txn`]）。`time_zone` は
    /// 評価に使う値の出所のセッション。所有者のロールの実在と、本文の relation への `SELECT`（列単位の付与を含む）を
    /// 確かめてから返す。
    #[allow(clippy::too_many_arguments)]
    pub(super) fn matview_body_subject_in_txn(
        &self,
        write_txn: &redb::WriteTransaction,
        tenant: &str,
        owner: Option<u64>,
        time_zone: &SessionTimeZone,
        def: &MaterializedViewDef,
        stmt: &Statement,
        check: OwnerSelectCheck<'_>,
    ) -> Result<BodySubject, SubjectError> {
        let time_zone = time_zone.clone();
        let Some(owner) = owner else {
            return Ok(BodySubject {
                role: SubjectRole::Ambient,
                time_zone,
            });
        };
        if roles_exist_by_ids_in_txn(write_txn, tenant, &[owner])? != [true] {
            return Err(SubjectError::Catalog(CatalogError::CorruptSchema(
                "materialized view owner does not exist".to_string(),
            )));
        }
        if let OwnerSelectCheck::Required { executor } = check {
            let owner_runs_it = executor
                .is_some_and(|s| s.current_role_id() == Some(owner) && s.owner_equivalent());
            if !owner_runs_it {
                self.require_owner_select_in_txn(write_txn, tenant, owner, def, stmt)?;
            }
        }
        Ok(BodySubject {
            role: SubjectRole::Owner(owner),
            time_zone,
        })
    }

    /// 所有者 `owner` が本文の relation を `SELECT` できるか（不足は固定文言の `42501`）。所有者を束縛した
    /// セッションで通常の `SELECT` と同じゲートを通す（第 2 の判定系を作らない）。
    fn require_owner_select_in_txn(
        &self,
        write_txn: &redb::WriteTransaction,
        tenant: &str,
        owner: u64,
        def: &MaterializedViewDef,
        stmt: &Statement,
    ) -> Result<(), SubjectError> {
        let mut session = SessionState::default();
        session.bind_role_ids(owner, owner);
        if bootstrap_privileges_in_txn(write_txn, tenant, owner)?.all_object_privileges {
            session.grant_bootstrap_all_privileges();
        }
        let tokens = crate::sql::lexer::tokenize_stored_view_body(&def.body_sql).map_err(|_| {
            SubjectError::Catalog(CatalogError::CorruptSchema(
                "invalid materialized view definition".to_string(),
            ))
        })?;
        require_read_privileges_resolved(
            &self.storage,
            tenant,
            &session,
            &tokens,
            classify_statement(stmt),
            ParsedScope {
                acl_src: AclSource::Writer(write_txn),
                parsed_relations: &def.base_relations,
            },
        )
        .map_err(SubjectError::Denied)
    }

    /// 論理ダンプの復元（wire-server の `dump-restore`。空の一時 DB への復元）だけが呼ぶ `REFRESH MATERIALIZED VIEW` の
    /// 入口（RECOVER-16・TABLE-42 のポインタ。Issue #4665）。[`Self::apply_restore_directive`] と同じく、SQL・NoSQL の表層・
    /// 認証済みセッションからは呼べない。
    ///
    /// 復元は、matview の中身を元の DB の所有者に見える行として作り直す。元の DB では `REFRESH` の後に所有者の `SELECT` が
    /// 取り消されていてもよく、取り消し後の権限で検査するとダンプ全体が復元できなくなるため、通常の `REFRESH` と違い所有者の
    /// `SELECT` の検査だけを省く。行ポリシーは所有者として適用する。受け付けるのは `REFRESH MATERIALIZED VIEW` の 1 文だけで
    /// （ほかは `42601`）、セッションは内部で作る（呼び出し元の主体・設定を持ち込まない）。
    pub fn restore_refresh_materialized_view(
        &self,
        ctx: &PolicyContext,
        sql: &str,
    ) -> Result<(), SqlSurfaceError> {
        self.restore_refresh_materialized_view_unscrubbed(ctx, sql)
            .map_err(|e| self.scrub_error(ctx, e))
    }

    fn restore_refresh_materialized_view_unscrubbed(
        &self,
        ctx: &PolicyContext,
        sql: &str,
    ) -> Result<(), SqlSurfaceError> {
        let mut session = SessionState::default();
        session.allow_ddl();
        session.bind_resolution_tenant(ctx.tenant_id());
        let tokens = crate::sql::lexer::tokenize(sql)?;
        if !crate::sql::allowlist::is_refresh_materialized_view_statement(&tokens) {
            return Err(SqlSurfaceError::unsupported(
                "only REFRESH MATERIALIZED VIEW is accepted here",
            ));
        }
        let mut parsed = {
            let resolver = self.schema_resolver_for(ctx, &session);
            self.parse_tokens_gated(
                tokens,
                &session,
                ctx.tenant_id(),
                Some(&resolver),
                None,
                None,
                None,
            )?
        };
        let ParsedSql::RefreshMaterializedView(stmt) = &mut parsed else {
            return Err(SqlSurfaceError::Internal {
                detail: "internal error".to_string(),
            });
        };
        stmt.for_restore = true;
        let access_mode = crate::sql::transaction::session_access_mode(&session);
        self.execute_parsed_in_session_inner(ctx, &mut session, &parsed, access_mode)
            .map(|_| ())
    }
}
