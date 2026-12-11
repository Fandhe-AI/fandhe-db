//! BEFORE・AFTER ROW INSERT トリガ付きの行書き込み（TABLE-45）。
//!
//! `tenant::insert_typed_row_impl`／`insert_typed_rows_unchecked` が、台帳照合（再送判定は書き換え前の値の
//! ハッシュで行う）・SEQUENCE／`id`／rowid の払い出しまでを済ませた後、トリガのある表に限って
//! 行を書くループだけをこのモジュールへ差し替える。トリガの無い表は通常経路のまま。
//!
//! 行ごとの順序（PostgreSQL と同じ: BEFORE → 制約検査）:
//! 1. redb の表ハンドルを 1 つも開かずにトリガを連鎖実行する（トリガ本体が同じ write txn へ再入しても
//!    排他を壊さない。実行モデルの D5）。`NULL` 返却ならその行は書かず次の行へ
//! 2. BEFORE の後に全生成列を計算し直し、最終 NEW の NOT NULL 検査（`23502`。BEFORE が補えるよう、省略列の
//!    `MissingNotNull` の事前検査はトリガ経路ではここまで遅らせる）
//! 3. VECTOR 列の次元検査 → 行 codec の encode → 行ストアへ 1 行書く
//! 4. その 1 行の制約検査（索引同期・CHECK・式索引・部分索引・UNIQUE・GIN・ビュー。FK は除く）
//!
//! 全行の後に、書いた行すべての FK を 1 回検査する（同じ文の後の行を参照する行を誤って `23503` にしない）。
//! その後（D4 段 6）、書いた行（最終 NEW）ごと・トリガ名のバイト順で AFTER ROW を発火する。この時点で
//! redb の表ハンドルは開いておらず、トリガ本体は [`TriggerWriteHandle`] 経由で同じ write txn へ再入して書ける。
//! AFTER の失敗は文全体の失敗で、行・トリガの書いた行・台帳・索引は残らない。トリガが書いた表の遅延 FK は、
//! `Autocommit` では文の終わりに検査し、`InTxn` では COMMIT 時の検査対象にする（[`super::trigger_writes`]）。
//! 呼び出し元は `tenant.rs` のみ。エラーは `TenantWriteError`（トリガ由来は `TriggerFailed`）。

use super::{
    encode_row, insert_unique_row, row_key, user_rows_table_def, user_rows_table_name, CapturedRow,
    CapturedRowOrigin, ReturningProjectFn, RowId, TenantWriteError, WriteTarget,
};
use crate::catalog::{map_row_table_error, CatalogError, ColumnType, TableSchema};
use crate::policy::PolicyContext;
use crate::row_codec::Value;
use crate::sql::allowlist::SqlSurfaceError;
use crate::storage::change_log::CaptureWriteTxn as _;
use crate::storage::{RowInput, Visibility};
use crate::trigger::plan::InsertTriggerPlan;
use crate::trigger::write_handle::TriggerWriteHandle;

/// トリガが返した行を行 codec が受理しなかったときの固定文言（値・列名を含めない）。
const ROW_ENCODE_MISMATCH: &str = "trigger function returned a row that does not match the table";

/// `rows`（払い出し済みの行キーと、DEFAULT・SEQUENCE 確定後の NEW）を、BEFORE ROW トリガを通して
/// 書き、全行の後に AFTER ROW トリガを発火する。書いた行の行キーを返す（`NULL` 返却でスキップした行は
/// 含まない）。あわせて、トリガ本体が別表へ書き込んだか（BEFORE・AFTER・文トリガを問わない）を返す。
/// 全行スキップでも別表への書き込みがあれば、呼び出し元は txn を commit 対象にする。
///
/// `writes` は文ごとに 1 個、呼び出し元が作って BEFORE STATEMENT から共有する（文トリガ・行トリガが
/// 書いた表をまとめて遅延 FK の確定対象にするため。Issue #1726）。BEFORE STATEMENT は呼び出し元が
/// 台帳の記録の後・SEQUENCE の採番の前に発火済みで、本関数は AFTER STATEMENT までを担う。
///
/// `project`（`RETURNING`。Issue #3192）が `Some` なら、BEFORE 連鎖・制約検査を通って書いた各行の
/// 最終 NEW を、行ごとに commit 前・この write txn の中で 1 回ずつ渡す（`NULL` 返却でスキップした行は
/// 渡さない。AFTER の書き換えは投影に影響しない）。表ハンドルは行ごとのブロックで閉じ済みのため、
/// 投影コールバックは再入の不変条件を壊さない。`Err` は txn の abort（行・台帳・トリガの書き込みは残らない）。
#[allow(clippy::too_many_arguments)]
pub(super) fn write_rows_with_triggers(
    write_txn: &redb::WriteTransaction,
    target: &WriteTarget<'_>,
    table: &str,
    ctx: &PolicyContext,
    schema: &TableSchema,
    visibility: Visibility,
    rows: &[(RowId, &[Value])],
    plan: &InsertTriggerPlan<'_>,
    writes: &TriggerWriteHandle<'_>,
    mut project: Option<&mut ReturningProjectFn<'_>>,
    generated: Option<&crate::sql::generated_column::CompiledGeneratedColumns>,
) -> Result<(Vec<RowId>, bool), TenantWriteError> {
    // 行数が 0 でも `row_security = off` の拒否を開始時点で適用する（RLS-13・Issue #2278）。
    crate::sql::policy_eval::reject_row_security_off_in_txn(write_txn, ctx.tenant_id(), table)?;
    let vector_idx = schema
        .columns
        .iter()
        .position(|c| matches!(c.ty, ColumnType::Vector(_)));
    let mut written: Vec<RowId> = Vec::new();
    written.try_reserve_exact(rows.len()).map_err(|_| {
        TenantWriteError::Storage(crate::storage::StorageError::Codec(
            "failed to reserve trigger insert batch".to_string(),
        ))
    })?;
    // AFTER ROW に渡す最終 NEW（書いた順）。確保は行数（呼び出し元がバッチ上限で検証済み）に抑える。
    let mut after_queue: Vec<(Vec<Value>, Vec<usize>)> = Vec::new();
    if !plan.after.is_empty() {
        after_queue.try_reserve_exact(rows.len()).map_err(|_| {
            TenantWriteError::Storage(crate::storage::StorageError::Codec(
                "failed to reserve trigger insert batch".to_string(),
            ))
        })?;
    }
    // 行ループの間は、トリガ本体が同じ表の行を消せない（`trigger::row_loop`。D6 の暫定ガード）。
    let row_loop_guard = crate::trigger::row_loop::RowLoopGuard::enter(ctx.tenant_id(), table);
    for (row_id, values) in rows {
        crate::interrupt::check().map_err(TenantWriteError::TriggerFailed)?;
        // 表ハンドルを開く前に発火する（再入の不変条件）。
        let fired = crate::trigger::fire::fire_before_row_insert(
            plan.runtime,
            writes,
            table,
            schema,
            &plan.before,
            values.to_vec(),
        )
        .map_err(TenantWriteError::TriggerFailed)?;
        let Some(mut final_row) = fired else {
            continue;
        };
        // 生成列（TABLE-50・Issue #3329）は BEFORE ROW の連鎖の後に、最終 NEW の通常列から全生成列を計算する
        // （トリガが NEW の生成列へ代入しても計算結果で上書きする）。NOT NULL 検査・次元検査・encode より前。
        super::trigger_dml::apply_generated_columns(
            generated,
            schema,
            row_id.legacy_id(),
            &mut final_row,
            None,
        )?;
        for (col, value) in schema.columns.iter().zip(final_row.iter()) {
            if !col.nullable && matches!(value, Value::Null) {
                return Err(TenantWriteError::Catalog(
                    CatalogError::NotNullConstraintViolation(col.name.clone()),
                ));
            }
        }
        let embedding: &[f32] = match vector_idx {
            Some(idx) => super::vector_embedding_slice(schema, idx, &final_row)?,
            None => &[],
        };
        schema.validate_row_embedding_dim(embedding.len())?;
        let metadata =
            crate::row_codec::encode_scalar_columns(schema, &final_row).map_err(|_| {
                TenantWriteError::TriggerFailed(SqlSurfaceError::DatatypeMismatch {
                    detail: ROW_ENCODE_MISMATCH.to_string(),
                })
            })?;
        let row = RowInput {
            tenant_id: ctx.tenant_id(),
            visibility,
            embedding,
            metadata: &metadata,
        };
        let key = row_key(ctx.tenant_id(), *row_id);
        let encoded = encode_row(&row)?;
        {
            let row_table_name = user_rows_table_name(table);
            let mut row_table = write_txn
                .open_table_logged(user_rows_table_def(&row_table_name))
                .map_err(map_row_table_error)?;
            insert_unique_row(write_txn, table, &mut row_table, key, encoded.as_slice())?;
        }
        // この 1 行の制約検査（FK は全行の後に 1 回）。
        crate::constraint::enforce_row_constraints_in_txn(
            write_txn,
            table,
            schema,
            ctx.tenant_id(),
            &[*row_id],
            crate::constraint::FkCheckMode::Skip,
            crate::constraint::RowPolicyWrite::Insert,
        )?;
        written.push(*row_id);
        if let Some(project) = project.as_mut() {
            project(&CapturedRow {
                id: row_id.legacy_id(),
                tenant_id: ctx.tenant_id().to_string(),
                visibility,
                origin: CapturedRowOrigin::Inserted,
                values: final_row.clone(),
            })?;
        }
        // AFTER ROW の WHEN は行の変更時に評価し、TRUE のトリガだけをキューへ積む（D7）。
        if !plan.after.is_empty() {
            let selected = crate::trigger::fire::select_after_row(
                plan.runtime,
                writes,
                table,
                schema,
                &plan.after,
                crate::trigger::call::TriggerOp::Insert,
                None,
                &final_row,
            )
            .map_err(TenantWriteError::TriggerFailed)?;
            if !selected.is_empty() {
                after_queue.push((final_row, selected));
            }
        }
    }
    drop(row_loop_guard);
    if !written.is_empty() {
        crate::constraint::enforce_foreign_keys_for_rows_in_txn(
            write_txn,
            table,
            schema,
            ctx.tenant_id(),
            &written,
            target.insert_fk_check_mode(table),
        )?;
    }
    // AFTER ROW（段 6）。変更の順（書いた順）× トリガ名のバイト順。
    for (new_row, selected) in &after_queue {
        crate::trigger::fire::invoke_after_row(
            plan.runtime,
            writes,
            table,
            schema,
            &plan.after,
            selected,
            crate::trigger::call::TriggerOp::Insert,
            None,
            new_row,
        )
        .map_err(TenantWriteError::TriggerFailed)?;
    }
    // AFTER STATEMENT（段 7。Issue #1726）。全行スキップ・0 行でも 1 回発火する。
    crate::trigger::fire::fire_statement(
        plan.runtime,
        writes,
        table,
        schema,
        &plan.after_stmt,
        crate::trigger::call::TriggerOp::Insert,
        crate::catalog::trigger::TriggerTiming::After,
    )
    .map_err(TenantWriteError::TriggerFailed)?;
    settle_trigger_written_tables(write_txn, target, ctx, writes)?;
    let trigger_wrote = !writes.written_tables().is_empty();
    Ok((written, trigger_wrote))
}

/// トリガが書いた表の遅延 FK の扱いを決める（fail-open の防止）。トリガ内の書き込みは `InTxn` 経由の
/// ため文単位検査から遅延 FK が外れる。`Autocommit` は COMMIT 時検査が無いのでここで検査し、`InTxn` は
/// 記録区間があれば `mark_written` 経由で COMMIT 時検査へ載せ、区間が無ければここで即時検査する。
pub(super) fn settle_trigger_written_tables(
    write_txn: &redb::WriteTransaction,
    target: &WriteTarget<'_>,
    ctx: &PolicyContext,
    writes: &TriggerWriteHandle<'_>,
) -> Result<(), TenantWriteError> {
    let tables = writes.written_tables();
    if tables.is_empty() {
        return Ok(());
    }
    if matches!(target, WriteTarget::InTxn(_)) && super::trigger_writes::record(&tables) {
        return Ok(());
    }
    // `SET CONSTRAINTS ... DEFERRED` を受理した Tx では、宣言が即時の FK も遅延されうる。記録区間が無い
    // この経路は COMMIT 時検査へ載せられないため、`NOT DEFERRABLE` 以外をすべてここで検査する（fail-closed）。
    let deferred_ever =
        crate::storage::commit_log::with_constraint_modes(write_txn, |m| m.deferred_ever())
            .unwrap_or(false);
    let scope = if deferred_ever {
        crate::constraint::DeferredScope::AllDeferrable
    } else {
        crate::constraint::DeferredScope::Declared
    };
    for t in &tables {
        crate::constraint::enforce_deferred_foreign_keys_in_txn(
            write_txn,
            ctx.tenant_id(),
            t,
            &scope,
        )?;
    }
    Ok(())
}
