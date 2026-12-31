//! 明示・暗黙トランザクション内の関数・ポリシー・行セキュリティ・権限・所有者・ロール・トリガの DDL
//! （`CREATE`／`DROP FUNCTION`・`CREATE`／`ALTER`／`DROP POLICY`・`ALTER TABLE ... ROW LEVEL SECURITY`・
//! `GRANT`／`REVOKE`・`ALTER DEFAULT PRIVILEGES`・`ALTER ... OWNER TO`・`CREATE`／`DROP`／`ALTER ROLE`・
//! `CREATE`／`DROP TRIGGER`）の実行入口（SQL-80。設計記録: `docs/design/explicit-transaction.md`）。
//!
//! `core.rs` の `execute_in_active_txn_inner` が [`EngineCore::execute_security_ddl_in_txn`] を呼ぶ。本体は
//! autocommit と同じ `sql/*_ddl.rs` の `execute_*_in`（共有 write txn を渡す）で、第 2 の実行器は作らない。
//! commit は Tx の COMMIT が 1 回だけ行う。判定順（権限の無い主体へ対象の有無を返さない）: 権限ゲート（`42501`）→
//! 未対応の形の拒否（`0A000`）→ writer の取得（`55P03`・`40001`）→ SCHEMA 配下の対象の生存・USAGE の write txn 上での
//! 再判定 → DDL を積んだ印 → 本体。本体が失敗した Tx は `Failed` になり COMMIT できない。付与者の権限・所有者・
//! 依存の判定は本体が write txn の上で行う。
//!
//! 後続文の扱い（P0）: 権限・ポリシー・ロール・トリガ・関数削除の DDL を積んだ Tx は `SessionTransaction::mark_ddl_guarded`
//! の種別つきの印（`GuardedKind`。権限・ロール・所有者・ポリシー・トリガ・関数削除。ロールのメンバーシップはロール）を持ち、`core/txn_ddl.rs::check_post_ddl_statement` が DDL・Tx 制御・セッション変数以外の文を `0A000` にする。
//! 権限判定・ポリシー適用・トリガの発火・関数の解決は確定済みのカタログを読むため、同じ Tx の変更を見ずに古い判定で
//! 通す fail-open を作らない。関数の解決は、関数 DDL の直後にレジストリを write txn から入れ直して揃える
//! （`reload_udfs_after_function_written`。`CREATE [OR REPLACE] FUNCTION` は印を立てない）。
//!
//! 受理しない形（`0A000`）: PL/pgSQL 本体・`DO`・動的 `EXECUTE` の中の本種別、共有 public 表への `CREATE TRIGGER`、
//! 一時表への `OWNER TO`。SCHEMA 配下の関数（`DROP FUNCTION`・関数への `GRANT`・トリガ関数）と `OWNER TO` の対象は、
//! 表・索引・関数の DDL を積んだ後は [`reject_schema_keys_after_shape_change`] が拒否する（意図的な拒否。根拠は設計記録の #4031 の整理記録）。
//! 関係を対象にする文は、名前解決が write txn と重ね見に結線済みのため受理する。

use super::{EngineCore, ParsedSql};
use crate::catalog::txn_target::CatalogTarget;
use crate::policy::PolicyContext;
use crate::sql::allowlist::{GrantTarget, SqlSurfaceError, Statement};
use crate::sql::mode::SessionState;
use crate::sql::privilege_gate::{require_ddl, DdlStatementKind};
use crate::sql::transaction::{GuardedKind, SessionTransaction};
use crate::sql::SqlOutcome;

fn internal() -> SqlSurfaceError {
    SqlSurfaceError::Internal {
        detail: "internal error".to_string(),
    }
}

/// `GRANT`／`REVOKE` が立てる guarded の種別（Issue #4039）。
///
/// `SchemaUsage` は「`ON SCHEMA` の USAGE だけ・列なし・GRANT OPTION なし・CASCADE なし」の形に限る
/// （許可方式。それ以外の権限形は `Privilege` へ倒す）。
pub(super) fn grant_guarded_kind(
    stmt: &crate::sql::allowlist::ValidatedGrantRevoke,
) -> GuardedKind {
    use crate::catalog::privilege::PRIV_USAGE;
    use crate::sql::allowlist::GrantScope;
    match &stmt.target {
        GrantTarget::Roles(_) => GuardedKind::Role,
        GrantTarget::Objects(o) => {
            let usage_only = o.scope == GrantScope::Schemas
                && !o.items.is_empty()
                && o.items
                    .iter()
                    .all(|i| i.bits == PRIV_USAGE && i.columns.is_empty())
                && !o.grant_option
                && !o.cascade;
            if usage_only {
                GuardedKind::SchemaUsage
            } else {
                GuardedKind::Privilege
            }
        }
    }
}

/// 表・索引・関数の DDL を積んだ Tx で、SCHEMA 配下の内部キー（`#<id>.<name>`）に解決された関数・`OWNER TO` の対象を
/// 拒否する（`0A000`。P0・fail-closed。意図的な拒否。根拠は設計記録の #4031 の整理記録）。
///
/// 関数の未修飾名の解決は重ね見に結線されておらず、確定済みカタログが別の SCHEMA の同名の関数へ誤解決しうる。
/// 何も積んでいなければ解決は確定済みの状態と一致するため受理する。文言は固定で、名前・存在を含まない。
/// `shape_changed` は対象の種類に対応する集合が変わったか（関係なら `has_relation_ddl`、関数なら `has_function_ddl`）。
fn reject_schema_keys_after_shape_change<'a>(
    shape_changed: bool,
    keys: impl IntoIterator<Item = &'a str>,
) -> Result<(), SqlSurfaceError> {
    if !shape_changed {
        return Ok(());
    }
    if keys.into_iter().any(|k| k.starts_with('#')) {
        return Err(SqlSurfaceError::transaction_feature_not_supported(
            "DDL on relations inside a schema is not supported after table or function DDL inside a transaction block yet",
        ));
    }
    Ok(())
}

/// 権限・ポリシー・トリガ・行セキュリティの DDL が対象にする SCHEMA 配下の関係の内部キー（`#<id>.<name>`）。
/// 対象が無い文・関数キーは含めない（関数は [`reject_schema_keys_after_shape_change`] が扱う）。
pub(super) fn security_ddl_relation_keys(parsed: &ParsedSql) -> Vec<&str> {
    use crate::sql::allowlist::ValidatedAlterTable;
    let keys: Vec<&str> = match parsed {
        ParsedSql::CreatePolicy(s) => vec![s.table.as_str()],
        ParsedSql::AlterPolicy(s) => vec![s.table.as_str()],
        ParsedSql::DropPolicy(s) => vec![s.table.as_str()],
        ParsedSql::CreateTrigger(s) => vec![s.table.as_str()],
        ParsedSql::DropTrigger(s) => vec![s.table.as_str()],
        ParsedSql::AlterTable(ValidatedAlterTable::RowSecurity(rs)) => {
            vec![rs.table_name.as_str()]
        }
        ParsedSql::GrantRevoke(s) => match &s.target {
            GrantTarget::Objects(o) => o
                .tables
                .iter()
                .map(String::as_str)
                .chain(o.sequences.iter().map(String::as_str))
                .collect(),
            GrantTarget::Roles(_) => Vec::new(),
        },
        _ => Vec::new(),
    };
    keys.into_iter().filter(|k| k.starts_with('#')).collect()
}

impl EngineCore {
    /// 関数行を共有 write txn へ書いた直後（`mark_function_written` の直後）に、セッションの
    /// レジストリを write txn から入れ直す。関数行を書く経路は必ずこれを呼ぶこと。
    /// - エラー: 読み取り失敗は固定文言の `XX000`（確定済みカタログへは落ちない）。
    pub(crate) fn reload_udfs_after_function_written(
        &self,
        ctx: &PolicyContext,
        session: &mut SessionState,
        txn: &SessionTransaction<'_>,
    ) -> Result<(), SqlSurfaceError> {
        let write_txn = txn.write_txn().ok_or_else(internal)?;
        crate::sql::udf_load::reload_from_txn(write_txn, ctx.tenant_id(), session.udfs_mut())
    }

    /// 明示・暗黙 Tx の関数・ポリシー・権限・ロール・トリガの DDL を、Tx の共有 write txn へ積む。
    /// 判定順・失敗時の Tx の遷移はモジュールドキュメントのとおり。呼び出し元が `Err` で Tx を `Failed` にする。
    ///
    /// Tx の持続時間上限の期限を張り（writer の待機が打ち切る。`statement_timeout` との早い方が勝つ）、
    /// Tx の期限で打ち切られた場合は復帰不可の `Failed` と `54000` にする（表・索引の DDL と同じ契約）。
    pub(super) fn execute_security_ddl_in_txn<'e>(
        &'e self,
        ctx: &PolicyContext,
        session: &mut SessionState,
        txn: &mut SessionTransaction<'e>,
        parsed: &ParsedSql,
    ) -> Result<SqlOutcome, SqlSurfaceError> {
        let deadline = match txn.duration_deadline() {
            Ok(d) => d,
            Err(e) => {
                txn.fail_unrecoverable();
                return Err(e);
            }
        };
        let guard = deadline.map(crate::interrupt::DeadlineScope::install);
        let result = self.execute_security_ddl_in_txn_inner(ctx, session, txn, parsed);
        drop(guard);
        match result {
            Err(SqlSurfaceError::QueryCanceled {
                reason: crate::interrupt::InterruptReason::StatementTimeout,
            }) if txn.duration_exceeded() => Err(txn.fail_duration_exceeded()),
            other => other,
        }
    }

    fn execute_security_ddl_in_txn_inner<'e>(
        &'e self,
        ctx: &PolicyContext,
        session: &mut SessionState,
        txn: &mut SessionTransaction<'e>,
        parsed: &ParsedSql,
    ) -> Result<SqlOutcome, SqlSurfaceError> {
        let tenant = ctx.tenant_id();
        match parsed {
            ParsedSql::Statement(stmt @ Statement::CreateFunction { .. }) => {
                require_ddl(session, DdlStatementKind::CreateFunction)?;
                txn.ensure_writer(ctx)?;
                let write_txn = txn.write_txn().ok_or_else(internal)?;
                let outcome = self.execute_create_function_stmt(
                    ctx,
                    session,
                    stmt.clone(),
                    crate::sql::udf_ddl::CatalogWrite::InTxn(write_txn),
                )?;
                // 全 scope に印を付ける（漏れると commit 後の世代 bump が落ち、他セッションが新定義を読めない）。
                txn.mark_function_written(tenant);
                self.reload_udfs_after_function_written(ctx, session, txn)?;
                Ok(outcome)
            }
            ParsedSql::DropFunction(stmt) => {
                // 所有者（束縛ロール）の検査は本体が write txn の上で行う（未束縛は `42501`）。
                crate::sql::privilege_gate::require_ddl_or_owner(
                    session,
                    DdlStatementKind::DropFunction,
                )?;
                reject_schema_keys_after_shape_change(
                    txn.has_function_ddl(),
                    [stmt.name.as_str()],
                )?;
                txn.ensure_writer(ctx)?;
                let snap = txn.mark_ddl_guarded(GuardedKind::Function);
                // CASCADE は依存するトリガも消すため、消えたかを問わずトリガの印も立てる
                // （巻き戻しは最初の印の snap 1 つで両方戻る）。
                if stmt.behavior == crate::sql::allowlist::DropFunctionBehavior::Cascade {
                    txn.mark_ddl_guarded(GuardedKind::Trigger);
                }
                let write_txn = txn.write_txn().ok_or_else(internal)?;
                let outcome = crate::sql::udf_ddl::execute_drop_function_in(
                    &self.storage,
                    CatalogTarget::Shared(write_txn),
                    tenant,
                    session,
                    stmt,
                )?;
                if outcome.skipped() {
                    txn.restore_ddl_started(snap);
                } else {
                    txn.mark_function_written(tenant);
                    self.reload_udfs_after_function_written(ctx, session, txn)?;
                }
                Ok(SqlOutcome::DropFunction(outcome))
            }
            ParsedSql::CreatePolicy(stmt) => {
                require_ddl(session, DdlStatementKind::CreatePolicy)?;
                txn.ensure_writer(ctx)?;
                self.recheck_security_target_schemas_in_txn(
                    ctx,
                    session,
                    txn,
                    &[stmt.table.as_str()],
                )?;
                txn.mark_ddl_guarded(GuardedKind::Policy);
                let write_txn = txn.write_txn().ok_or_else(internal)?;
                let outcome = crate::sql::policy_ddl::execute_create_policy_in(
                    &self.storage,
                    Some(write_txn),
                    tenant,
                    session,
                    stmt,
                )?;
                Ok(SqlOutcome::CreatePolicy(outcome))
            }
            ParsedSql::AlterPolicy(stmt) => {
                require_ddl(session, DdlStatementKind::AlterPolicy)?;
                txn.ensure_writer(ctx)?;
                self.recheck_security_target_schemas_in_txn(
                    ctx,
                    session,
                    txn,
                    &[stmt.table.as_str()],
                )?;
                txn.mark_ddl_guarded(GuardedKind::Policy);
                let write_txn = txn.write_txn().ok_or_else(internal)?;
                let outcome = crate::sql::policy_ddl::execute_alter_policy_in(
                    &self.storage,
                    Some(write_txn),
                    tenant,
                    session,
                    stmt,
                )?;
                Ok(SqlOutcome::AlterPolicy(outcome))
            }
            ParsedSql::DropPolicy(stmt) => {
                require_ddl(session, DdlStatementKind::DropPolicy)?;
                txn.ensure_writer(ctx)?;
                self.recheck_security_target_schemas_in_txn(
                    ctx,
                    session,
                    txn,
                    &[stmt.table.as_str()],
                )?;
                let snap = txn.mark_ddl_guarded(GuardedKind::Policy);
                let write_txn = txn.write_txn().ok_or_else(internal)?;
                let outcome = crate::sql::policy_ddl::execute_drop_policy_in(
                    &self.storage,
                    Some(write_txn),
                    tenant,
                    stmt,
                )?;
                if outcome.skipped() {
                    // `IF EXISTS` で対象が無い no-op は印を巻き戻す。
                    txn.restore_ddl_started(snap);
                }
                Ok(SqlOutcome::DropPolicy(outcome))
            }
            ParsedSql::GrantRevoke(stmt) => {
                crate::sql::grant_ddl::require_grant_principal(session)?;
                if let crate::sql::allowlist::GrantTarget::Objects(o) = &stmt.target {
                    reject_schema_keys_after_shape_change(
                        txn.has_function_ddl(),
                        o.functions.iter().map(|f| f.name.as_str()),
                    )?;
                }
                txn.ensure_writer(ctx)?;
                self.recheck_security_target_schemas_in_txn(
                    ctx,
                    session,
                    txn,
                    &security_ddl_relation_keys(parsed),
                )?;
                let snap = txn.mark_ddl_guarded(grant_guarded_kind(stmt));
                let write_txn = txn.write_txn().ok_or_else(internal)?;
                let (outcome, changed) = crate::sql::grant_ddl::execute_grant_revoke_in(
                    &self.storage,
                    CatalogTarget::Shared(write_txn),
                    tenant,
                    session,
                    stmt,
                )?;
                if !changed {
                    // 既に反映済みの再実行（何も書かない no-op）は印を巻き戻す。
                    txn.restore_ddl_started(snap);
                }
                Ok(SqlOutcome::GrantRevoke(outcome))
            }
            ParsedSql::AlterDefaultPrivileges(stmt) => {
                crate::sql::grant_ddl::require_grant_principal(session)?;
                txn.ensure_writer(ctx)?;
                let snap = txn.mark_ddl_guarded(GuardedKind::Privilege);
                let write_txn = txn.write_txn().ok_or_else(internal)?;
                let (outcome, changed) =
                    crate::sql::default_privileges_ddl::execute_alter_default_privileges_in(
                        &self.storage,
                        CatalogTarget::Shared(write_txn),
                        tenant,
                        session,
                        stmt,
                    )?;
                if !changed {
                    txn.restore_ddl_started(snap);
                }
                Ok(SqlOutcome::AlterDefaultPrivileges(outcome))
            }
            ParsedSql::AlterOwner(stmt) => {
                // 自動コミットと同じく、運用者権限があっても現在ロールが未束縛なら `42501`（O8）。
                crate::sql::privilege_gate::bound_principal(session)?;
                require_ddl_or_owner_for_owner(session)?;
                if stmt
                    .relation_name()
                    .is_some_and(|name| session.temp_tables().contains(name))
                {
                    return Err(SqlSurfaceError::feature_not_supported(
                        "OWNER TO is not supported for temporary tables",
                    ));
                }
                reject_schema_keys_after_shape_change(
                    txn.has_relation_ddl(),
                    stmt.relation_name(),
                )?;
                txn.ensure_writer(ctx)?;
                let snap = txn.mark_ddl_guarded(GuardedKind::Owner);
                let write_txn = txn.write_txn().ok_or_else(internal)?;
                let (outcome, changed) = crate::sql::owner_ddl::execute_alter_owner_in(
                    &self.storage,
                    CatalogTarget::Shared(write_txn),
                    tenant,
                    session,
                    stmt,
                )?;
                if !changed {
                    txn.restore_ddl_started(snap);
                }
                Ok(SqlOutcome::AlterOwner(outcome))
            }
            ParsedSql::CreateRole(stmt) => {
                require_ddl(session, DdlStatementKind::CreateRole)?;
                txn.ensure_writer(ctx)?;
                txn.mark_ddl_guarded(GuardedKind::Role);
                let write_txn = txn.write_txn().ok_or_else(internal)?;
                let outcome = crate::sql::role_ddl::execute_create_role_in(
                    &self.storage,
                    Some(write_txn),
                    tenant,
                    session,
                    stmt,
                )?;
                Ok(SqlOutcome::CreateRole(outcome))
            }
            ParsedSql::DropRole(stmt) => {
                require_ddl(session, DdlStatementKind::DropRole)?;
                txn.ensure_writer(ctx)?;
                let snap = txn.mark_ddl_guarded(GuardedKind::Role);
                let write_txn = txn.write_txn().ok_or_else(internal)?;
                let (outcome, removed) = crate::sql::role_ddl::execute_drop_role_in(
                    &self.storage,
                    Some(write_txn),
                    tenant,
                    session,
                    stmt,
                )?;
                if !removed {
                    // 何も削除しなかった `IF EXISTS` の no-op は印を巻き戻す（一部でも消えたら残す）。
                    txn.restore_ddl_started(snap);
                }
                Ok(SqlOutcome::DropRole(outcome))
            }
            ParsedSql::AlterRole(stmt) => {
                crate::sql::ddl::require_ddl_permission(session)?;
                txn.ensure_writer(ctx)?;
                let snap = txn.mark_ddl_guarded(GuardedKind::Role);
                let write_txn = txn.write_txn().ok_or_else(internal)?;
                let (outcome, wrote) = crate::sql::role_ddl::execute_alter_role_in(
                    &self.storage,
                    Some(write_txn),
                    tenant,
                    session,
                    stmt,
                )?;
                if !wrote {
                    // オプション指定なしの存在確認だけ（何も書かない）は印を巻き戻す。
                    txn.restore_ddl_started(snap);
                }
                Ok(SqlOutcome::AlterRole(outcome))
            }
            ParsedSql::CreateTrigger(stmt) => {
                require_ddl(session, DdlStatementKind::CreateTrigger)?;
                // WHEN 条件の定義時の意味検査（Issue #3190。D7）。権限ゲートの後・カタログ書き込みの前。
                self.validate_trigger_when(stmt)?;
                reject_schema_keys_after_shape_change(
                    txn.has_function_ddl(),
                    [stmt.function.as_str()],
                )?;
                txn.ensure_writer(ctx)?;
                self.recheck_security_target_schemas_in_txn(
                    ctx,
                    session,
                    txn,
                    &[stmt.table.as_str()],
                )?;
                txn.mark_ddl_guarded(GuardedKind::Trigger);
                let write_txn = txn.write_txn().ok_or_else(internal)?;
                let outcome = crate::sql::trigger_ddl::execute_create_trigger_in(
                    &self.storage,
                    Some(write_txn),
                    tenant,
                    stmt,
                )?;
                Ok(SqlOutcome::CreateTrigger(outcome))
            }
            ParsedSql::DropTrigger(stmt) => {
                require_ddl(session, DdlStatementKind::DropTrigger)?;
                txn.ensure_writer(ctx)?;
                self.recheck_security_target_schemas_in_txn(
                    ctx,
                    session,
                    txn,
                    &[stmt.table.as_str()],
                )?;
                let snap = txn.mark_ddl_guarded(GuardedKind::Trigger);
                let write_txn = txn.write_txn().ok_or_else(internal)?;
                let outcome = crate::sql::trigger_ddl::execute_drop_trigger_in(
                    &self.storage,
                    Some(write_txn),
                    tenant,
                    stmt,
                )?;
                if outcome.skipped() {
                    txn.restore_ddl_started(snap);
                }
                Ok(SqlOutcome::DropTrigger(outcome))
            }
            // 呼び出し元の腕が上の種類だけを渡す。到達したら fail-closed。
            _ => Err(internal()),
        }
    }

    /// `ALTER TABLE ... [NO] FORCE／ENABLE／DISABLE ROW LEVEL SECURITY` を共有 write txn へ積む
    /// （`core/txn_ddl.rs` の `AlterTable` の腕から、DDL 権限ゲートの後に呼ばれる。期限のスコープは呼び出し元が
    /// 既に張っている）。再指定で状態が変わらない no-op は印を巻き戻す。
    pub(super) fn execute_row_security_in_txn<'e>(
        &'e self,
        ctx: &PolicyContext,
        session: &SessionState,
        txn: &mut SessionTransaction<'e>,
        stmt: &crate::sql::allowlist::ValidatedAlterTableRowSecurity,
    ) -> Result<SqlOutcome, SqlSurfaceError> {
        txn.ensure_writer(ctx)?;
        self.recheck_security_target_schemas_in_txn(
            ctx,
            session,
            txn,
            &[stmt.table_name.as_str()],
        )?;
        let snap = txn.mark_ddl_guarded(GuardedKind::Policy);
        let write_txn = txn.write_txn().ok_or_else(internal)?;
        let (outcome, changed) = crate::sql::ddl::execute_alter_table_row_security_in(
            &self.storage,
            Some(write_txn),
            ctx.tenant_id(),
            stmt,
        )?;
        if !changed {
            txn.restore_ddl_started(snap);
        }
        Ok(SqlOutcome::AlterTable(outcome))
    }
}

/// `ALTER ... OWNER TO` の権限ゲート（運用者権限、または束縛ロールによる所有者検査つき。本体が write txn で
/// 所有者を判定する）。
fn require_ddl_or_owner_for_owner(session: &SessionState) -> Result<(), SqlSurfaceError> {
    crate::sql::privilege_gate::require_ddl_or_owner(session, DdlStatementKind::AlterOwner)
        .map(|_| ())
}
