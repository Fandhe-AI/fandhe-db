//! 書き込みの占有（単一ライタ）を取る前の判定（SQL-40・RLS-12・SQL-80 のポインタ。Issue #4675。設計記録:
//! `docs/design/privilege-check-paths.md` の「占有の前の判定」節）。
//!
//! 役割: 占有はファイル全体で 1 つなので、拒否される文が占有を取ってから拒否されると、明示 Tx を開いたままにするだけで
//! 別テナントの書き込みを止められ、応答も書き込み中かどうかで `42501` と `55P03` に分かれる。autocommit
//! （`execute_parsed_statement_body`）と明示 Tx（`execute_in_active_txn_inner`）の両方が、文の本体へ入る直前に
//! [`EngineCore::precheck_before_writer`] を呼ぶ。
//!
//! 契約:
//! - 文の種類ごとの扱いは [`writer_use`] の網羅 `match` で決める。文を足すと、ここを決めるまでコンパイルできない。
//! - 判定は、占有を取ったときに見えるのと同じ最新の確定済みスナップショットに対して、本体と同じ関数で行う。拒否の
//!   コード・文言・検査の順番は本体と同じになる。
//! - 判定を通ったことは許可の根拠にしない。本体は占有を取ってから同じ判定をもう一度行う。
//! - 占有をすでに持つ Tx（同じ Tx の未確定の変更が見える必要がある）では呼ばない。

use super::{EngineCore, ParsedSql};
use crate::catalog::privilege::PRIV_TRUNCATE;
use crate::catalog::txn_target::{CatalogStage, CatalogTarget, Preflight};
use crate::catalog::{ColumnDefault, TableSchema};
use crate::policy::PolicyContext;
use crate::sql::allowlist::{
    InsertLiteral, SqlSurfaceError, ValidatedInsert, ValidatedTruncate, ValidatedViewInsert,
};
use crate::sql::ddl::TxnDropSchema;
use crate::sql::exec::map_insert_write_error;
use crate::sql::mode::SessionState;
use crate::sql::parser::BoundInsertForm;
use crate::sql::privilege_gate::write::RelationPrivilegeRecheck;
use crate::sql::privilege_gate::{require_ddl_or_owner, DdlStatementKind};
use crate::sql::schema_privilege::acl_checked_principal;
use crate::sql::SqlOutcome;

/// 文と占有の関係。
enum WriterUse<'a> {
    /// 占有を取らない。読み取りの文が呼ぶ関数の書き込みは、本体の各文と `nextval`（`core/routine_call.rs`）が判定する。
    None,
    /// 拒否は占有より前に決まる。運用者権限の静的な判定（DDL）か、解析時の relation の権限の判定（DML）による。
    DecidedEarlier,
    /// 本体の中でしか決まらない拒否がある。本モジュールが占有の前に同じ判定を行う。
    Check(&'a ParsedSql),
    /// 本体の中の拒否が占有の後に残っている（tracked: #4675）。
    AfterWriter,
}

fn writer_use(parsed: &ParsedSql) -> WriterUse<'_> {
    match parsed {
        ParsedSql::SessionRouted(routed) if routed.is_persistent() => writer_use(routed.inner()),
        // 一時表だけに触れる文。
        ParsedSql::SessionRouted(_) | ParsedSql::CreateTempTable(_) => WriterUse::None,
        ParsedSql::Statement(_)
        | ParsedSql::Transaction(_)
        | ParsedSql::SetTransaction(_)
        | ParsedSql::SetConstraints(_)
        | ParsedSql::Cursor(_)
        | ParsedSql::ExplainInsert(_)
        | ParsedSql::ExplainDml(_)
        | ParsedSql::ExplainJson(_)
        | ParsedSql::ExplainAnalyze(_)
        | ParsedSql::ExplainVerbose(_)
        | ParsedSql::SetRole(_)
        | ParsedSql::DiscardAll => WriterUse::None,
        ParsedSql::ViewDelete(_)
        | ParsedSql::ViewUpdate(_)
        | ParsedSql::Delete(_)
        | ParsedSql::Update(_)
        | ParsedSql::UpdateFrom(_)
        | ParsedSql::DeleteUsing(_)
        | ParsedSql::LockingSelect(_)
        | ParsedSql::Partitioned(_)
        | ParsedSql::DropTable(_)
        | ParsedSql::CreateTable(_)
        | ParsedSql::CreateTableAs(_)
        | ParsedSql::AlterTable(_)
        | ParsedSql::CreateView(_)
        | ParsedSql::DropView(_)
        | ParsedSql::CreateMaterializedView(_)
        | ParsedSql::DropMaterializedView(_)
        // `REFRESH` は `core/matview_subject.rs` の `precheck_refresh` が判定する。
        | ParsedSql::RefreshMaterializedView(_)
        | ParsedSql::CreateIndex(_)
        | ParsedSql::DropIndex(_)
        | ParsedSql::CreateType(_)
        | ParsedSql::DropType(_)
        | ParsedSql::CreateSequence(_)
        | ParsedSql::DropSequence(_)
        | ParsedSql::AlterSequence(_)
        | ParsedSql::CreateTrigger(_)
        | ParsedSql::DropTrigger(_)
        | ParsedSql::CreatePolicy(_)
        | ParsedSql::AlterPolicy(_)
        | ParsedSql::DropPolicy(_)
        | ParsedSql::CreateRole(_)
        | ParsedSql::DropRole(_)
        | ParsedSql::AlterRole(_)
        | ParsedSql::CreateSchema(_) => WriterUse::DecidedEarlier,
        ParsedSql::Insert(_)
        | ParsedSql::ViewInsert(_)
        | ParsedSql::Truncate(_)
        | ParsedSql::DropFunction(_)
        | ParsedSql::GrantRevoke(_)
        | ParsedSql::AlterDefaultPrivileges(_)
        | ParsedSql::AlterOwner(_)
        | ParsedSql::DropSchema(_)
        | ParsedSql::AlterSchema(_)
        | ParsedSql::SequenceFunction(_)
        | ParsedSql::Lock(_) => WriterUse::Check(parsed),
        // 副文・`SELECT`・本体の中の `nextval` と、文単位の暗黙 Tx の開始。
        ParsedSql::InsertSelect(_)
        | ParsedSql::DataModifyingCte(_)
        | ParsedSql::Merge(_)
        | ParsedSql::Do(_)
        | ParsedSql::Copy(_)
        | ParsedSql::ExplainAnalyzeDml(_) => WriterUse::AfterWriter,
    }
}

impl EngineCore {
    /// 占有を取る前の判定。`Err` は拒否（本体と同じ応答）、`Ok(Some)` は何も変えずに終わる文の成功、`Ok(None)` は本体へ
    /// 進む。`in_txn` は明示 Tx の中か（本体の分岐と揃える）。
    pub(super) fn precheck_before_writer(
        &self,
        ctx: &PolicyContext,
        session: &SessionState,
        parsed: &ParsedSql,
        in_txn: bool,
    ) -> Result<Option<SqlOutcome>, SqlSurfaceError> {
        let WriterUse::Check(parsed) = writer_use(parsed) else {
            return Ok(None);
        };
        let outcome = self.precheck_statement(ctx, session, parsed, in_txn)?;
        #[cfg(feature = "test-sync-points")]
        if outcome.is_none() {
            self.storage
                .sync_point(crate::test_sync::SyncPoint::WriterPrechecked);
        }
        Ok(outcome)
    }

    fn precheck_statement(
        &self,
        ctx: &PolicyContext,
        session: &SessionState,
        parsed: &ParsedSql,
        in_txn: bool,
    ) -> Result<Option<SqlOutcome>, SqlSurfaceError> {
        let tenant = ctx.tenant_id();
        let storage = &self.storage;
        match parsed {
            ParsedSql::Insert(_) | ParsedSql::ViewInsert(_) | ParsedSql::Truncate(_) => {
                self.precheck_write(tenant, session, parsed)?;
                Ok(None)
            }
            ParsedSql::SequenceFunction(stmt) => {
                if !stmt.writes() {
                    return Ok(None);
                }
                let pre = self.preflight()?;
                Ok(
                    crate::sql::sequence_fn::precheck_in_src(
                        pre.read_txn(),
                        session,
                        tenant,
                        stmt,
                    )?
                    .map(SqlOutcome::Query),
                )
            }
            ParsedSql::Lock(stmt) => {
                // Tx の外は本体が `25P01` で拒否する。
                if in_txn {
                    let pre = self.preflight()?;
                    self.check_lock_targets(pre.read_txn(), tenant, session, stmt)?;
                }
                Ok(None)
            }
            ParsedSql::DropFunction(stmt) => Ok(crate::sql::udf_ddl::precheck_drop_function(
                storage,
                &self.preflight()?,
                tenant,
                session,
                stmt,
            )?
            .map(SqlOutcome::DropFunction)),
            ParsedSql::GrantRevoke(stmt) => {
                let pre = self.preflight()?;
                if in_txn {
                    // Tx 内の本体は、付与の判定の前に対象の SCHEMA の生存と `USAGE` を判定し直す。何も変えない文も同じ。
                    crate::sql::grant_ddl::require_grant_principal(session)?;
                    self.recheck_security_target_schemas(
                        ctx,
                        session,
                        pre.read_txn(),
                        &super::txn_security_ddl::security_ddl_relation_keys(parsed),
                        |name| {
                            Ok(
                                crate::catalog::relation_name_exists_in(pre.read_txn(), name)?
                                    || crate::catalog::sequence::sequence_exists_in_txn(
                                        pre.read_txn(),
                                        name,
                                    )?,
                            )
                        },
                    )?;
                }
                Ok(pre
                    .run(|target| {
                        crate::sql::grant_ddl::execute_grant_revoke_in(
                            storage, target, tenant, session, stmt,
                        )
                    })?
                    .map(|(outcome, _)| SqlOutcome::GrantRevoke(outcome)))
            }
            ParsedSql::AlterDefaultPrivileges(stmt) => Ok(self
                .preflight()?
                .run(|target| {
                    crate::sql::default_privileges_ddl::execute_alter_default_privileges_in(
                        storage, target, tenant, session, stmt,
                    )
                })?
                .map(|(outcome, _)| SqlOutcome::AlterDefaultPrivileges(outcome))),
            ParsedSql::AlterOwner(stmt) => {
                // 一時表への `OWNER TO` は本体が占有の前に `0A000` で返す。
                if stmt
                    .relation_name()
                    .is_some_and(|name| session.temp_tables().contains(name))
                {
                    return Ok(None);
                }
                Ok(self
                    .preflight()?
                    .run(|target| {
                        crate::sql::owner_ddl::execute_alter_owner_in(
                            storage, target, tenant, session, stmt,
                        )
                    })?
                    .map(|(outcome, _)| SqlOutcome::AlterOwner(outcome)))
            }
            ParsedSql::DropSchema(stmt) => {
                let gate =
                    require_ddl_or_owner(session, DdlStatementKind::DropSchema)?.owner_gate();
                crate::sql::ddl::precheck_drop_schema_in_txn(tenant, stmt)?;
                let matviews = self.schema_cascade_matviews(ctx, in_txn);
                let result = self.preflight()?.run(|target| {
                    crate::sql::ddl::execute_drop_schema_in_txn(
                        storage,
                        &preflight_stage(target)?,
                        tenant,
                        stmt,
                        gate,
                        matviews,
                    )
                })?;
                match result {
                    Some(TxnDropSchema::Skipped) => Ok(Some(SqlOutcome::DropSchema(
                        crate::sql::ddl::DropSchemaOutcome {},
                    ))),
                    // `Dropped` は書き込みの後にだけ返るので、事前判定では現れない。
                    Some(TxnDropSchema::Dropped { .. }) | None => Ok(None),
                }
            }
            ParsedSql::AlterSchema(stmt) => {
                let gate =
                    require_ddl_or_owner(session, DdlStatementKind::AlterSchema)?.owner_gate();
                crate::sql::ddl::precheck_alter_schema_in_txn(tenant, stmt)?;
                self.preflight()?.run(|target| {
                    crate::sql::ddl::execute_alter_schema_in_txn(
                        &preflight_stage(target)?,
                        tenant,
                        stmt,
                        gate,
                    )
                })?;
                Ok(None)
            }
            // [`writer_use`] が `Check` にしない文はここへ来ない。
            _ => Ok(None),
        }
    }

    /// Sync 区間の暗黙 Tx は最初の書き込みの Execute の前に占有を取るので、その前に同じ判定をする（拡張クエリ。
    /// `begin_sync_section_transaction` が呼ぶ）。`read_only` の文は本体が `25006` で拒否するので判定しない。
    /// 文脈のスコープは `execute_parsed_statement_body` と同じ値を張り、束縛の結果を揃える。
    pub(super) fn precheck_section_start(
        &self,
        session: &SessionState,
        parsed: &ParsedSql,
        read_only: bool,
    ) -> Result<(), SqlSurfaceError> {
        let (WriterUse::Check(parsed), Some(tenant), false) =
            (writer_use(parsed), session.resolution_tenant(), read_only)
        else {
            return Ok(());
        };
        let _jsonpath = crate::sql::jsonpath_fn::JsonPathLimitsScope::enter(self.jsonpath_limits);
        let _regex = crate::sql::regex_op::RegexLimitsScope::enter(self.regex_limits);
        let _sparsevec = self.sparsevec_limits_scope();
        let _time_zone = super::session_time_zone_scope(session);
        let _default_clock = super::insert_default_clock_scope(parsed, None)?;
        let _sequence = super::insert_sequence_scope(&self.storage, session, parsed);
        self.precheck_write(tenant, session, parsed)
    }

    /// `INSERT`・ビューへの `INSERT`・`TRUNCATE` の判定。ほかの文は対象外。
    fn precheck_write(
        &self,
        tenant: &str,
        session: &SessionState,
        parsed: &ParsedSql,
    ) -> Result<(), SqlSurfaceError> {
        match parsed {
            ParsedSql::Insert(stmt) => {
                let Some(role) = acl_checked_principal(session) else {
                    return Ok(());
                };
                let pre = self.preflight()?;
                // 表の不在は本体が返す（解析時に確かめてあり、ここで見えるのは並行の DROP だけ）。
                match crate::catalog::get_table_schema_in_txn(pre.read_txn(), &stmt.table_name) {
                    Ok(schema) => self.precheck_insert(&pre, tenant, session, stmt, &schema, role),
                    Err(_) => Ok(()),
                }
            }
            ParsedSql::ViewInsert(stmt) => match acl_checked_principal(session) {
                Some(role) => self.precheck_view_insert(tenant, session, stmt, role),
                None => Ok(()),
            },
            ParsedSql::Truncate(stmt) => self.precheck_truncate(tenant, session, stmt),
            _ => Ok(()),
        }
    }

    fn preflight(&self) -> Result<Preflight, SqlSurfaceError> {
        self.storage
            .begin_preflight()
            .map_err(crate::catalog::table_lookup_error)
    }

    /// `DROP SCHEMA ... CASCADE` が matview に届いたときの扱い。明示 Tx では、実行者が全文脈を包含しなければ拒否する。
    pub(super) fn schema_cascade_matviews(
        &self,
        ctx: &PolicyContext,
        in_txn: bool,
    ) -> crate::catalog::namespace::MatviewCascade {
        if !in_txn || self.require_matview_targets_covered(ctx, "").is_ok() {
            crate::catalog::namespace::MatviewCascade::Drop
        } else {
            crate::catalog::namespace::MatviewCascade::Reject
        }
    }

    /// 対象の表の `TRUNCATE` は解析時に判定済み。`CASCADE` の連鎖先の権限と、連鎖しない参照の拒否を判定する。
    fn precheck_truncate(
        &self,
        tenant: &str,
        session: &SessionState,
        stmt: &ValidatedTruncate,
    ) -> Result<(), SqlSurfaceError> {
        let Some(recheck) = RelationPrivilegeRecheck::for_session(session, tenant, PRIV_TRUNCATE)
        else {
            return Ok(());
        };
        self.reject_truncate_view_targets(stmt)?;
        self.ledger_mode
            .resolve(stmt.operation_id.as_ref())
            .map_err(|_| SqlSurfaceError::MissingOperationId)?;
        crate::tenant::precheck_truncate_tables(
            self.preflight()?.read_txn(),
            &stmt.table_names,
            stmt.behavior,
            &recheck,
        )
        .map_err(map_insert_write_error)
    }

    /// ビューへの `INSERT`。基表の形へ書き換えてから [`Self::precheck_insert`] と同じ判定をする。`INSTEAD OF` トリガが
    /// ある・書き換えられない文は本体に任せる。
    fn precheck_view_insert(
        &self,
        tenant: &str,
        session: &SessionState,
        stmt: &ValidatedViewInsert,
        role: u64,
    ) -> Result<(), SqlSurfaceError> {
        let pre = self.preflight()?;
        let triggers = crate::catalog::trigger::list_triggers_in_source(
            pre.read_txn(),
            tenant,
            stmt.view_name(),
        );
        if !triggers.is_ok_and(|t| t.is_empty()) {
            return Ok(());
        }
        let snap = crate::catalog::ViewWriteSnapshot::over(pre.read_txn());
        let Ok((rewritten, schema)) = Self::prepare_view_insert(
            &crate::sql::view_write_scope::ViewWriteSrc::Snapshot(&snap),
            stmt,
        ) else {
            return Ok(());
        };
        if crate::sql::parser::insert_omits_pseudo_id(&rewritten.insert, &schema) {
            return Ok(());
        }
        self.precheck_insert(&pre, tenant, session, &rewritten.insert, &schema, role)
    }

    /// `INSERT ... VALUES` が使う SEQUENCE の権限。基表の権限は解析時に判定済みで、束縛の失敗などほかの理由の拒否は
    /// 本体が返す（その表へ書ける主体なので、占有を取ること自体は正当）。
    fn precheck_insert(
        &self,
        pre: &Preflight,
        tenant: &str,
        session: &SessionState,
        stmt: &ValidatedInsert,
        schema: &TableSchema,
        role: u64,
    ) -> Result<(), SqlSurfaceError> {
        if !needs_sequence_privilege(pre, stmt, schema) {
            return Ok(());
        }
        let rejected_before_binding = self.check_insert_row_count_limit(stmt.rows.len()).is_err()
            || self
                .validate_row_count_chunk_limit(stmt.rows.len())
                .is_err()
            || crate::sql::parser::bind_returning_with_udfs(
                stmt.returning.as_ref(),
                schema,
                session.udfs(),
            )
            .is_err()
            || self
                .reject_index_derived_conflict_constraint(
                    &stmt.table_name,
                    stmt.on_conflict.as_ref(),
                    None,
                )
                .is_err();
        if rejected_before_binding {
            return Ok(());
        }
        let rows = match crate::sql::parser::bind_insert_form(stmt, schema) {
            Ok(BoundInsertForm::Row(row)) => vec![row],
            Ok(BoundInsertForm::RowBatch(rows)) => {
                if self.validate_insert_row_batch_limits(&rows).is_err() {
                    return Ok(());
                }
                rows
            }
            Ok(BoundInsertForm::File(_) | BoundInsertForm::Upsert(_)) | Err(_) => return Ok(()),
        };
        let _generated_scope =
            crate::sql::generated_column::GeneratedComputeScope::enter(&stmt.table_name);
        crate::tenant::precheck_insert_sequences(pre.read_txn(), tenant, schema, &rows, role)
            .map_err(map_insert_write_error)
    }
}

/// `VALUES` に SEQUENCE の関数があるか、既定値がその列に所有されていない SEQUENCE の列を持つか。どちらも無い文
/// （所有する SEQUENCE で採番する SERIAL を含む）は、本体でも SEQUENCE の権限を見ないので束縛を繰り返さない。
fn needs_sequence_privilege(pre: &Preflight, stmt: &ValidatedInsert, schema: &TableSchema) -> bool {
    stmt.rows
        .iter()
        .flatten()
        .any(|v| matches!(v, InsertLiteral::SequenceCall { .. }))
        || schema.columns.iter().any(|c| match &c.default_expr {
            Some(ColumnDefault::Sequence(name)) => {
                let owned = crate::catalog::sequence::sequence_definition_with_owner_in_txn(
                    pre.read_txn(),
                    name,
                )
                .ok()
                .flatten()
                .and_then(|(_, owner)| owner)
                .is_some_and(|o| o.table == schema.name && o.column == c.name);
                !owned
            }
            _ => false,
        })
}

/// 事前判定の実行先から、write txn の形で本体を持つ SCHEMA の文へ渡す入力源を作る。
fn preflight_stage(target: CatalogTarget<'_>) -> Result<CatalogStage<'_>, SqlSurfaceError> {
    match target {
        CatalogTarget::Preflight(pre) => Ok(CatalogStage::Preflight(pre)),
        CatalogTarget::Own | CatalogTarget::Shared(_) => Err(SqlSurfaceError::Internal {
            detail: "internal error".to_string(),
        }),
    }
}
