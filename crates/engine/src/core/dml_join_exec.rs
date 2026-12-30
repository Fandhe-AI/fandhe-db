//! 結合形 `UPDATE ... FROM`／`DELETE ... USING` の実行入口（SQL-53 (b)・RLS-10・RECOVER-11）。
//!
//! 束縛済みの実行入力（[`JoinedDmlPlan`]）を受け取り、write txn 内で FROM／USING 側を走査して結合の probe を
//! 用意し、述語形 DML の書き込み経路（`tenant::update_rows_joined_unchecked`／`delete_rows_where_unchecked`）へ
//! 渡す。結合・一意化・上限は `sql::join::dml`、書き込み・制約検査・世代 bump は `tenant` が担い、本モジュールは
//! ゲート（`WriteTarget`・台帳・未対応形）と結果・エラーの写像だけを持つ。計画（[`JoinedDmlPlan::returning`]）が
//! `Some` なら収集コールバックを組み立てて渡し、返却行を [`JoinedDmlOutcome::returning_rows`] で返す。
//!
//! テナント境界（P0）: 対象側は既存の候補列挙（テナントのキー範囲に閉じた走査・所有かつ可視）だけ、
//! FROM／USING 側は書き込むセッションの `PolicyContext`（RLS 暗黙適用）で走査する。エラー文言に
//! 表名・テナント・行 id・他テナントの件数を含めない。
//!
//! fail-closed: `WriteTarget::InTxn` 以外・未対応の形は固定文言の `0A000` で拒否する。上限超過（`54000`）や
//! エラーは write txn を commit しないため副作用ゼロ。呼び出し元の責務: 書き込み後に
//! `SessionTransaction::mark_written`（テナント・対象表）で書き込みを記録する（commit 時の遅延 FK 検査に必要）。
//!
//! 台帳（RECOVER-10/11・SQL-53 (5)）: 呼び出し元が構文段で算出した正規化文ハッシュ
//! （`ValidatedUpdateFrom::statement_hash`／`ValidatedDeleteUsing::statement_hash`。結合結果は材料外）を
//! 受け取り、FROM／USING 側の走査より**前**に台帳を事前照合する（再送は結果・上限・データ変化に
//! 左右されず `23505`、別文への `operation_id` 再利用は `22023`）。確定記録は書き込み本体が同じ txn で行う。

use super::EngineCore;
use crate::policy::PolicyContext;
use crate::recovery::content_hash::ContentHash;
use crate::recovery::required_op_id::OperationId;
use crate::sql::allowlist::SqlSurfaceError;
use crate::sql::dml_from_returning::{joined_returning_collector, FromRowRef};
use crate::sql::exec::ResultRow;
use crate::sql::join::dml::{JoinedDmlPlan, JoinedProbe};
use crate::sql::join::JoinLimits;
use crate::sql::mode::SessionState;
use crate::tenant::{PredicateDmlError, PredicateDmlOutcome, ReturningProjectFn, WriteTarget};

fn not_supported(detail: &str) -> SqlSurfaceError {
    SqlSurfaceError::FeatureNotSupported {
        detail: detail.to_string(),
    }
}

/// matview の定義の列が束縛時と同じか、write txn の最新の定義で照合する（Issue #4372）。不在は `42P01`、
/// 束縛後に作り直されて列が変わっていれば `22023`。`MERGE` の元（`core::merge_exec`）と共有する。
pub(super) fn check_matview_definition(
    write_txn: &redb::WriteTransaction,
    read: &crate::sql::allowlist::ValidatedMaterializedViewRead,
) -> Result<(), SqlSurfaceError> {
    let live = crate::storage::Storage::materialized_view_definition_in(write_txn, &read.name)
        .map_err(|_| SqlSurfaceError::Internal {
            detail: "failed to load materialized view definition".to_string(),
        })?;
    match live {
        None => Err(SqlSurfaceError::UndefinedTable {
            name: read.name.clone(),
        }),
        Some(def) if def.columns != read.columns => Err(SqlSurfaceError::invalid_input(
            "table schema changed after the statement was bound",
        )),
        Some(_) => Ok(()),
    }
}

/// 結合形 DML の実行結果。`matches` は一致した対象行 id と採った source の走査位置。
/// `returning_rows` は計画が `RETURNING` を持つときの返却行（持たなければ `None`）。
pub(crate) struct JoinedDmlOutcome {
    pub(crate) rows_affected: u64,
    // SQL 経路の RETURNING は `JoinedProbe` の共有ハンドルから直接読むため、本フィールドを読むのは
    // 単体テスト（`dml_join_exec_tests`）だけ。本番ビルドへ死んだ値を持ち込まないよう `cfg(test)` に限る。
    #[cfg(test)]
    pub(crate) matches: Vec<(u64, u32)>,
    pub(crate) returning_rows: Option<Vec<ResultRow>>,
}

impl EngineCore {
    /// matview の元の行を、実行者の文脈に完全一致する実体から実体化し、走査投影
    /// （[`JoinedDmlPlan::scan_columns`]）の並びへ射影する（Issue #4372。SQL-53 (b)・TABLE-42・RLS-10）。
    ///
    /// 手順: 定義の列を束縛時と照合（`42P01`／束縛後の変更は `22023`）→ 実体の読み取り（実体が無ければ `55000`。
    /// 他文脈の実体の有無は区別できない）→ source 側だけの述語を実体化した行へ適用 → 行数上限（`54000`）→ 射影。
    /// 述語を黙って捨てない。書き込みより前に完結する。
    fn materialize_matview_source(
        &self,
        ctx: &PolicyContext,
        session: &SessionState,
        write_txn: &redb::WriteTransaction,
        read: &crate::sql::allowlist::ValidatedMaterializedViewRead,
        plan: &JoinedDmlPlan,
        limits: &JoinLimits,
    ) -> Result<crate::sql::exec::QueryResult, SqlSurfaceError> {
        check_matview_definition(write_txn, read)?;
        let cap = self.write_input_cap()?;
        let too_many = || {
            SqlSurfaceError::payload_too_large(
                "UPDATE ... FROM / DELETE ... USING source exceeds the row limit",
            )
        };
        let mut result = crate::sql::matview::execute_read(write_txn, ctx, read)?;
        if !plan.source.where_predicates.is_empty() {
            let view = crate::sql::allowlist::ValidatedBufferedView {
                view_name: read.name.clone(),
                body: Box::new(crate::sql::allowlist::Statement::MaterializedView(
                    read.clone(),
                )),
                outer: crate::sql::allowlist::BufferedOuter::Rows(Box::new(
                    crate::sql::allowlist::BufferedRows {
                        projection: crate::sql::allowlist::Projection::All,
                        where_predicates: plan.source.where_predicates.clone(),
                        order_by: Vec::new(),
                        order_keys: Vec::new(),
                        window_items: Vec::new(),
                        limit: u32::MAX,
                        limit_explicit: false,
                        limit_implicit: false,
                        offset: 0,
                        distinct_on: None,
                        expand: None,
                    },
                )),
                column_aliases: Vec::new(),
                array_subqueries: None,
                window_exprs: Vec::new(),
                origin: crate::sql::allowlist::BufferedOrigin::View,
            };
            let outer =
                crate::sql::view_buffered::plan_outer(&result.columns, &view, session.udfs())?;
            result = crate::sql::view_buffered::apply_outer(result, &outer, self.group_by_limits)?;
        }
        if result.columns.len() != plan.source.schema.columns.len() {
            return Err(SqlSurfaceError::invalid_input(
                "table schema changed after the statement was bound",
            ));
        }
        if result.rows.len() > cap.cap || result.rows.len() > limits.max_input_rows {
            return Err(too_many());
        }
        let wanted = plan.scan_columns();
        let mut projected: Vec<ResultRow> = Vec::new();
        projected
            .try_reserve_exact(result.rows.len())
            .map_err(|_| too_many())?;
        for row in result.rows {
            let mut cells = Vec::with_capacity(wanted.len());
            for &c in &wanted {
                cells.push(
                    row.cells
                        .get(c)
                        .cloned()
                        .ok_or_else(|| SqlSurfaceError::Internal {
                            detail: "source column out of range".to_string(),
                        })?,
                );
            }
            projected.push(ResultRow { cells, ..row });
        }
        let columns = wanted
            .iter()
            .filter_map(|&c| result.columns.get(c).cloned())
            .collect();
        Ok(crate::sql::exec::QueryResult {
            columns,
            rows: projected,
        })
    }

    /// 結合形 DML の結合上限（起動時設定）。実行と `EXPLAIN`（Issue #3293）が同じ値で走査前検証を行う。
    pub(super) fn joined_dml_limits(&self) -> JoinLimits {
        JoinLimits {
            max_input_rows: self.join_limits.max_input_rows(),
            max_output_rows: self.join_limits.max_output_rows(),
            max_relations: self.join_limits.max_relations(),
            ..JoinLimits::default()
        }
    }

    /// 結合形 DML を実行する。起動時設定の上限（結合・走査・影響行数）を使う。`content_hash` は
    /// 構文段で算出した正規化文ハッシュ（台帳の照合・記録に使う）。
    #[allow(clippy::too_many_arguments)]
    pub(super) fn execute_joined_dml_in(
        &self,
        target: WriteTarget<'_>,
        ctx: &PolicyContext,
        session: &SessionState,
        plan: &JoinedDmlPlan,
        operation_id: Option<&OperationId>,
        content_hash: &ContentHash,
    ) -> Result<JoinedDmlOutcome, SqlSurfaceError> {
        let limits = self.joined_dml_limits();
        self.execute_joined_dml_with_limits(
            target,
            ctx,
            session,
            plan,
            operation_id,
            content_hash,
            &limits,
            self.dml_limits.max_affected_rows,
            self.scan_limits.max_scanned_rows(),
        )
    }

    /// [`Self::execute_joined_dml_in`] の本体。上限を明示で受け取る（テスト専用に差し替え可能にした
    /// もの。`sql::join::execute_with_limits` と同じ設計）。
    #[allow(clippy::too_many_arguments)]
    pub(super) fn execute_joined_dml_with_limits(
        &self,
        target: WriteTarget<'_>,
        ctx: &PolicyContext,
        session: &SessionState,
        plan: &JoinedDmlPlan,
        operation_id: Option<&OperationId>,
        content_hash: &ContentHash,
        limits: &JoinLimits,
        max_affected_rows: Option<std::num::NonZeroUsize>,
        max_scanned_rows: usize,
    ) -> Result<JoinedDmlOutcome, SqlSurfaceError> {
        // source の走査と書き込みを同じ write txn で行うため、暗黙・明示トランザクションの共有 txn に限る。
        let WriteTarget::InTxn(write_txn) = target else {
            return Err(not_supported(
                "UPDATE ... FROM / DELETE ... USING is not supported for this statement",
            ));
        };
        let ledger_write = self
            .ledger_mode
            .resolve(operation_id)
            .map_err(|_| SqlSurfaceError::MissingOperationId)?;
        let op = if plan.update.is_some() {
            "update"
        } else {
            "delete"
        };
        // 台帳の事前照合（読み取り専用・台帳表を作らない）。source 走査より前に置き、再送が走査コスト・
        // 上限超過・データ変化に左右されず `23505`／`22023` になるようにする。
        crate::recovery::ledger::precheck_in_write_txn(
            write_txn,
            ctx.tenant_id(),
            &plan.target.table,
            ledger_write,
            content_hash,
        )
        .map_err(|e| {
            crate::sql::exec::map_write_error(crate::tenant::TenantWriteError::from(e), op)
        })?;

        // source のスキーマが束縛後に変わっていないこと（対象表は書き込み側が照合する）。畳み込み
        // source（Issue #3294）は JOIN の全実表を照合する。畳み込みスキーマは合成で実表ではない。
        // matview の元は表ではないため、定義の列の照合を実体化の入口（`materialize_matview_source`）が行う。
        let single_source;
        let source_tables: &[(String, crate::catalog::TableSchema)] = match &plan.source.fold {
            _ if plan.source.matview.is_some() => &[],
            Some(fold) => &fold.real,
            None => {
                single_source = [(plan.source.table.clone(), plan.source.schema.clone())];
                &single_source
            }
        };
        for (table, bound_schema) in source_tables {
            let live_source = crate::catalog::require_table_schema_write_any_identity(
                write_txn, table,
            )
            .map_err(|e| match e {
                crate::catalog::CatalogError::TableNotFound(name) => {
                    SqlSurfaceError::UndefinedTable { name }
                }
                _ => SqlSurfaceError::Internal {
                    detail: "failed to load table schema".to_string(),
                },
            })?;
            if &live_source != bound_schema {
                return Err(SqlSurfaceError::invalid_input(
                    "table schema changed after the statement was bound",
                ));
            }
        }

        // FROM／USING 側を `ctx`（RLS 暗黙適用）で走査してハッシュ表にする。以降の書き込み側の
        // 候補列挙より前に完結させる（自己結合でも適用前に全部の一致を確定する）。
        let mut probe = match &plan.source.matview {
            Some(read) => {
                let rows =
                    self.materialize_matview_source(ctx, session, write_txn, read, plan, limits)?;
                JoinedProbe::new_with_rows(plan, limits, rows)?
            }
            None => JoinedProbe::new(write_txn, ctx, plan, session.udfs(), limits)?,
        };

        let hash = content_hash;
        let schema = &plan.target.schema;
        let target = WriteTarget::InTxn(write_txn);
        let needs_embedding_extra = probe.needs_embedding();

        // RETURNING の収集（Issue #3204）。述語クロージャが probe を可変借用する一方、収集は
        // 走査結果と一致記録の共有ハンドルだけを読む（書き込み経路は「候補列挙 → 適用」の順で、
        // 適用段に入ってから収集を呼ぶため借用は重ならない。重なっても `XX000` で fail-closed）。
        let index_handle = probe.index_handle();
        let matches_handle = probe.matches_handle();
        let index_ref: &crate::sql::join::dml::SourceIndex = &index_handle;
        // 畳み込み source の行は 1 本のセル列で、FROM／USING 側の各 relation が同じセル位置の
        // 規則（畳み込みスキーマの走査投影）で読む。relation ごとに同じ行を指す参照を並べる。
        let source_relations = plan.source_relation_count();
        let lookup = |id: u64| -> Option<Vec<FromRowRef<'_>>> {
            let pos = *matches_handle.try_borrow().ok()?.get(&id)?;
            let row = index_ref.rows.get(usize::try_from(pos).ok()?)?;
            Some(vec![FromRowRef { cells: &row.cells }; source_relations])
        };
        let mut returning_rows: Vec<ResultRow> = Vec::new();
        let mut returning_budget = 0usize;
        let mut collector = plan.returning.as_ref().map(|bound| {
            joined_returning_collector(
                ctx,
                bound,
                schema,
                // 採番方式の表は行 id を返さない（単一表の `RETURNING` と同じ規則）。
                schema.is_allocated(),
                &lookup,
                &mut returning_budget,
                &mut returning_rows,
            )
        });
        let project: Option<&mut ReturningProjectFn<'_>> =
            collector.as_mut().map(|c| c as &mut ReturningProjectFn<'_>);

        // 生成列（TABLE-50・Issue #3328）の計算点が結線された SQL 表層の書き込み区間（`UPDATE ... FROM`）。
        let _generated_scope =
            crate::sql::generated_column::GeneratedComputeScope::enter(&plan.target.table);
        let result = crate::sql::exec::run_where_predicate(
            schema,
            &plan.target.metadata_filters,
            &plan.target.expr_filters,
            &plan.target.or_filters,
            |needs_embedding, where_pred| match &plan.update {
                Some(update) => {
                    let predicate = |c: &crate::tenant::DmlCandidate<'_>| {
                        if !where_pred(c)? {
                            return Ok(None);
                        }
                        probe.probe_update(schema, c)
                    };
                    crate::tenant::update_rows_joined_unchecked(
                        target,
                        &plan.target.table,
                        ctx,
                        ledger_write,
                        hash,
                        Some(schema),
                        &update.literal_assignments,
                        needs_embedding || needs_embedding_extra,
                        max_affected_rows,
                        max_scanned_rows,
                        predicate,
                        project,
                        Some(&self.trigger_runtime.bind(self)),
                    )
                }
                None => {
                    let predicate = |c: &crate::tenant::DmlCandidate<'_>| {
                        if !where_pred(c)? {
                            return Ok(false);
                        }
                        probe.probe_delete(schema, c)
                    };
                    match project {
                        None => crate::tenant::delete_rows_where_with_triggers(
                            target,
                            &plan.target.table,
                            ctx,
                            ledger_write,
                            hash,
                            Some(schema),
                            needs_embedding,
                            max_affected_rows,
                            max_scanned_rows,
                            predicate,
                            Some(&self.trigger_runtime.bind(self)),
                            // 結合形は USING 側の列を参照する述語を必ず持つので既存行を読む（RLS-13）。
                            true,
                        ),
                        Some(project) => crate::tenant::delete_rows_where_capturing_unchecked(
                            target,
                            &plan.target.table,
                            ctx,
                            ledger_write,
                            hash,
                            Some(schema),
                            needs_embedding,
                            max_affected_rows,
                            max_scanned_rows,
                            predicate,
                            project,
                            true,
                            // 結合形の `RETURNING` はトリガを発火しない（Issue #3192 の対象外。0A000 のまま）。
                            None,
                        ),
                    }
                }
            },
        );
        drop(collector);
        let rows_affected = match result {
            Ok(PredicateDmlOutcome::Applied { rows_affected }) => rows_affected as u64,
            Ok(PredicateDmlOutcome::LimitExceeded { count }) => {
                // 影響行数は一意化**後**の対象行数。超過は副作用ゼロで `54000`。
                crate::sql::parser::check_dml_affected_rows_with_limit(count, max_affected_rows)?;
                return Err(SqlSurfaceError::Internal {
                    detail: "joined DML limit check did not reject an over-limit count".to_string(),
                });
            }
            Err(PredicateDmlError::Predicate(e)) => return Err(e),
            Err(PredicateDmlError::Write(e)) => {
                return Err(crate::sql::exec::map_write_error(e, op))
            }
        };
        Ok(JoinedDmlOutcome {
            rows_affected,
            #[cfg(test)]
            matches: probe.matches_sorted()?,
            returning_rows: plan.returning.is_some().then_some(returning_rows),
        })
    }
}
