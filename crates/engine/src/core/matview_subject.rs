//! matview の本文を「誰として」評価するか（評価の主体）の決定（TABLE-42・RLS-13・SQL-40 のポインタ。Issue #4665。設計記録:
//! `docs/design/role-privilege-model.md` の「matview の REFRESH」節）。
//!
//! 役割: `REFRESH`（autocommit・明示 Tx）と 1 文脈の実体化ジョブ（`matview_job`）は、実行者ではなく matview の所有者として
//! 本文を評価する。`TO <ロール>` のポリシーが実行者のロールで判定されると、実行者に見える行が、matview を読むほかのロールへ
//! 渡るため。評価の唯一の入口 `matview_exec::eval_matview_body_for` は [`BodySubject`] を必須の引数で受け取り、中身の
//! ロールは本モジュールでしか作れない。評価の経路を足すときに主体を決め忘れる形は書けない。
//!
//! あわせて `REFRESH` の実行者の認可（[`EngineCore::authorize_refresh_in_txn`]）を持つ。結果の [`AuthorizedRefresh`] は
//! そこでしか作れず、本体（`refresh_materialized_view_body`）が必須の引数で受け取る。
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
use crate::catalog::materialized::{
    context_materialized_in, load_refresh_def_in_txn, MaterializedViewDef,
};
use crate::catalog::privilege::owner::owner_of_in_txn;
use crate::catalog::privilege::{relation_grants_in_txn, PrivilegeObject, PRIV_MAINTAIN};
use crate::catalog::role::bootstrap::bootstrap_privileges_in_txn;
use crate::catalog::role::roles_exist_by_ids_in_txn;
use crate::catalog::CatalogError;
use crate::datetime::SessionTimeZone;
use crate::policy::PolicyContext;
use crate::sql::allowlist::{SqlSurfaceError, Statement, ValidatedRefreshMaterializedView};
use crate::sql::ddl::map_refresh_matview_error;
use crate::sql::mode::SessionState;
use crate::sql::policy_applicability::{current_row_security, RowSecurityScope, MSG_ROLE_UNBOUND};
use crate::sql::privilege_gate::read::{
    classify_statement, require_read_privileges_resolved, AclSource, ParsedScope,
};
use crate::sql::privilege_gate::view_body::require_relation_view_bodies;
use crate::sql::privilege_gate::writer_recheck::WriterRecheckScope;
use crate::storage::read_source::ReadSource;
use redb::ReadableDatabase as _;

/// 本文を評価する主体。中身は非公開で、[`Self::creator`] と [`EngineCore::matview_body_subject_in_txn`] だけが作る。
pub(super) struct BodySubject {
    role: SubjectRole,
    time_zone: SessionTimeZone,
}

#[cfg(test)]
impl BodySubject {
    /// 束縛の後始末のテスト用に、検査なしで所有者の主体を作る。
    pub(super) fn owner_for_test(owner: u64) -> Self {
        Self {
            role: SubjectRole::Owner(owner),
            time_zone: SessionState::default().time_zone().clone(),
        }
    }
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

/// 論理ダンプの復元での再計算の結果（[`EngineCore::restore_refresh_materialized_view`]。Issue #4666）。
/// `Populated` 以外は、その matview を中身なし（読むと `55000`）のまま残したことを表し、運用者の対処が要る。
#[must_use]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestoredMatview {
    /// 中身を作り直した。
    Populated,
    /// 所有者の記録が無く、本文が読む表に `TO <ロール>` のポリシーがあるため、評価するロールが決まらない。
    EvaluationRoleUnknown,
    /// 本文が読む matview に中身が無い。
    SourceNotPopulated,
}

/// 認可を通った `REFRESH`（対象の定義と、実行者のテナントの所有者）。[`EngineCore::authorize_refresh_in_txn`] だけが作る。
pub(super) struct AuthorizedRefresh {
    def: MaterializedViewDef,
    owner: Option<u64>,
}

impl AuthorizedRefresh {
    pub(super) fn into_parts(self) -> (MaterializedViewDef, Option<u64>) {
        (self.def, self.owner)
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
    /// `REFRESH MATERIALIZED VIEW` の実行者の認可（SQL-40・RLS-12 のポインタ。Issue #4665）。autocommit・明示 Tx とも、
    /// 書く write txn の中で・前提検査（`CONCURRENTLY`）と版の更新より前に呼ぶ。本体が要る [`AuthorizedRefresh`] を
    /// 作るのはここだけで、[`Self::precheck_refresh`] を通った後に取り消された権限もここで拒否する。
    pub(super) fn authorize_refresh_in_txn(
        &self,
        write_txn: &redb::WriteTransaction,
        refresher: &PolicyContext,
        session: &SessionState,
        stmt: &ValidatedRefreshMaterializedView,
    ) -> Result<AuthorizedRefresh, SqlSurfaceError> {
        let (def, owner) = self.decide_refresh_in(write_txn, refresher, session, stmt)?;
        Ok(AuthorizedRefresh { def, owner })
    }

    /// 書き込みの占有を取る前の認可（Issue #4665）。拒否される主体が占有を取って他テナントの書き込みを待たせたり、
    /// 応答が書き込み中かどうかで `42501` と `55P03` に分かれたりしないように、autocommit・明示 Tx の両方が占有の前に
    /// 呼ぶ。判定は [`Self::authorize_refresh_in_txn`] と同じ関数で、占有の後の判定より厳しくならない。
    ///
    /// `held` はすでに占有を持つ明示 Tx の write txn（同じ Tx の変更を見る）。無ければ、占有を取ったときに見えるのと同じ
    /// 最新の確定済みスナップショットを読む（占有の無い Tx は何も書いていない）。結果は許可の根拠にならないので返さない。
    pub(super) fn precheck_refresh(
        &self,
        held: Option<&redb::WriteTransaction>,
        refresher: &PolicyContext,
        session: &SessionState,
        stmt: &ValidatedRefreshMaterializedView,
    ) -> Result<(), SqlSurfaceError> {
        if let Some(write_txn) = held {
            self.decide_refresh_in(write_txn, refresher, session, stmt)?;
        } else {
            let read_txn = self
                .storage
                .db()
                .begin_read()
                .map_err(crate::storage::StorageError::from)
                .map_err(crate::catalog::convert_storage_error)
                .map_err(map_refresh_matview_error)?;
            self.decide_refresh_in(&read_txn, refresher, session, stmt)?;
        }
        #[cfg(feature = "test-sync-points")]
        self.storage
            .sync_point(crate::test_sync::SyncPoint::RefreshMaterializedViewPrechecked);
        Ok(())
    }

    /// 認可の判定の本体（占有の前後で共有する）。対象の定義と、実行者のテナントの所有者を返す。
    ///
    /// | 実行者 | 所有者の記録なし（実行者のテナント） | 記録あり |
    /// | ---- | ---- | ---- |
    /// | 未束縛・DDL 権限なし | `42501` | `42501` |
    /// | 未束縛・DDL 権限あり（運用者・復元） | 許可 | 許可 |
    /// | 束縛済み | DDL 権限 | `MAINTAIN`（所有者・継承するメンバー・PUBLIC への付与を含む）か、初期ロールの全権限 |
    ///
    /// - 記録がある matview では、DDL 権限だけの束縛済みロールは許可しない（PostgreSQL 17 と同じ）。
    /// - DDL 権限の無い主体へは、対象の不在・種別違いも権限の不足と同じ `42501` で返す（存在オラクルにしない）。DDL 権限の
    ///   ある主体は従来どおり `42P01`・`42809`。
    /// - `WITH NO DATA` は共有する全テナントの中身を読めなくするため、DDL 権限の無い主体には、対象のすべての文脈を実行者が
    ///   包含するときだけ許す（PostgreSQL 17 より厳しい差）。文脈の注入が無い構成（埋め込み利用）では、ほかの文脈の有無を
    ///   判定できないので拒否する（fail-closed。SCHEMA 配下も、同じテナントのより広い可視性の文脈がありうるので含める。
    ///   Issue #4666）。`WITH DATA` は実行者の文脈だけを同期で入れ替えるので許す。
    fn decide_refresh_in<R: ReadSource>(
        &self,
        src: &R,
        refresher: &PolicyContext,
        session: &SessionState,
        stmt: &ValidatedRefreshMaterializedView,
    ) -> Result<(MaterializedViewDef, Option<u64>), SqlSurfaceError> {
        let denied = || Err(SqlSurfaceError::InsufficientPrivilege);
        let ddl = session.operator_privilege_active();
        let role = session.current_role_id();
        // PUBLIC の予約 ID は主体になれない。
        if role == Some(0) || (role.is_none() && !ddl) {
            return denied();
        }
        let def = match load_refresh_def_in_txn(src, stmt.name()) {
            Ok(def) => def,
            Err(CatalogError::ViewNotFound(_)) if !ddl => return denied(),
            Err(CatalogError::ViewNotFound(name)) => {
                // 表・ビュー・索引と名前空間を共有する。存在すれば種別違い（42809）。
                return match self.storage.relation_name_exists(&name) {
                    Ok(true) => Err(SqlSurfaceError::WrongObjectType { name }),
                    Ok(false) => Err(SqlSurfaceError::UndefinedTable { name }),
                    Err(e) => Err(map_refresh_matview_error(e)),
                };
            }
            Err(e) => return Err(map_refresh_matview_error(e)),
        };
        let tenant = refresher.tenant_id();
        let owner =
            matview_owner_in_txn(src, tenant, &def.name).map_err(map_refresh_matview_error)?;
        let allowed = match (role, owner) {
            (None, _) | (_, None) => ddl,
            (Some(role), Some(_)) => {
                session.acts_with_all_object_privileges()
                    || relation_grants_in_txn(src, tenant, std::slice::from_ref(&def.name), role)
                        .map_err(map_refresh_matview_error)?
                        .first()
                        .and_then(Option::as_ref)
                        .is_some_and(|g| g.table_bits & PRIV_MAINTAIN != 0)
            }
        };
        if !allowed {
            return denied();
        }
        if !stmt.with_data() && !ddl {
            if self.materialization_contexts.is_none() {
                return denied();
            }
            self.require_matview_targets_covered(refresher, &def.name)?;
        }
        Ok((def, owner))
    }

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
        let executor = match check {
            OwnerSelectCheck::Required { executor } => executor,
            OwnerSelectCheck::SkippedForRestore => None,
        };
        let Some(owner) = owner else {
            // 所有者の記録が無い matview も、本文が読むビューの本文は、そのビューの所有者で判定する。
            if let Some(session) = executor {
                require_relation_view_bodies(write_txn, tenant, session, &def.base_relations)
                    .map_err(SubjectError::Denied)?;
            }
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
        if let OwnerSelectCheck::Required { .. } = check {
            match executor.filter(|s| s.current_role_id() == Some(owner) && s.owner_equivalent()) {
                // 所有者相当の権限が効いている所有者本人。本文の relation の判定は要らないが、その中のビューの本文は要る。
                Some(session) => {
                    require_relation_view_bodies(write_txn, tenant, session, &def.base_relations)
                        .map_err(SubjectError::Denied)?;
                }
                None => self.require_owner_select_in_txn(write_txn, tenant, owner, def, stmt)?,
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
                expanded: &[],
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
    ///
    /// 評価するロールが決まらない matview は、推測したロールや全行で評価せず、中身なしのまま残して成功の値で知らせる
    /// （Issue #4666。1 つの matview のために DB 全体を復元できなくしない）。それを読む matview も同じ。すでに中身が
    /// ある matview では、中身なしと報告できないのでエラーのまま返す（書き出したダンプでは起きない）。
    pub fn restore_refresh_materialized_view(
        &self,
        ctx: &PolicyContext,
        sql: &str,
    ) -> Result<RestoredMatview, SqlSurfaceError> {
        self.restore_refresh_materialized_view_unscrubbed(ctx, sql)
            .map_err(|e| self.scrub_error(ctx, e))
    }

    fn restore_refresh_materialized_view_unscrubbed(
        &self,
        ctx: &PolicyContext,
        sql: &str,
    ) -> Result<RestoredMatview, SqlSurfaceError> {
        let mut session = SessionState::default();
        session.allow_ddl();
        session.bind_resolution_tenant(ctx.tenant_id());
        let tokens = crate::sql::lexer::tokenize(sql)?;
        if !crate::sql::allowlist::is_refresh_materialized_view_statement(&tokens) {
            return Err(SqlSurfaceError::unsupported(
                "only REFRESH MATERIALIZED VIEW is accepted here",
            ));
        }
        let role = self.statement_role(Some(ctx.tenant_id()), &session)?;
        let recheck = WriterRecheckScope::enter(role);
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
                &recheck,
            )?
        };
        let ParsedSql::RefreshMaterializedView(stmt) = &mut parsed else {
            return Err(SqlSurfaceError::Internal {
                detail: "internal error".to_string(),
            });
        };
        stmt.for_restore = true;
        let name = stmt.name().to_string();
        let access_mode = crate::sql::transaction::session_access_mode(&session);
        let result = self.execute_parsed_in_session_inner(ctx, &mut session, &parsed, access_mode);
        let e = match recheck.finish(result) {
            Ok(_) => return Ok(RestoredMatview::Populated),
            Err(e) => e,
        };
        let left = match &e {
            SqlSurfaceError::FeatureNotSupported { detail } if detail == MSG_ROLE_UNBOUND => {
                RestoredMatview::EvaluationRoleUnknown
            }
            SqlSurfaceError::MaterializedViewNotPopulated => RestoredMatview::SourceNotPopulated,
            _ => return Err(e),
        };
        let read_txn = self
            .storage
            .db()
            .begin_read()
            .map_err(crate::storage::StorageError::from)
            .map_err(crate::catalog::convert_storage_error)
            .map_err(map_refresh_matview_error)?;
        match context_materialized_in(&read_txn, &name, ctx) {
            Ok(false) => Ok(left),
            _ => Err(e),
        }
    }
}
