//! `LOCK [TABLE]` の実行（SQL-38・Issue #1958）。
//!
//! 呼び出し元は `core.rs::execute_in_active_txn` の `ParsedSql::Lock` 腕だけ（トランザクション外は
//! 入口が `25P01` で拒否する）。単一ライタ（TABLE-3）のため、対象の存在とモードごとの権限（SQL-40。
//! `sql/privilege_gate/lock.rs`）を確かめてから [`SessionTransaction::ensure_writer`] で writer を確保し、終了まで
//! 保持する。判定は writer の前（`writer_precheck`）と後の 2 回で、同じ関数を使う。行・台帳・世代には
//! 触れず、`mark_written` も呼ばない（dirty にしない）。エラー時の `Failed` 遷移は呼び出し元が担う。
//! 存在しない表と他テナントの表は同一の応答にする（RLS-12。名前の解決は parse 時に tenant-scoped な
//! 解決器が済ませ、ここでは内部キー・名前を応答に含めない）。

use super::EngineCore;
use crate::sql::allowlist::SqlSurfaceError;
use crate::sql::lock_table::ValidatedLockTable;
use crate::sql::mode::SessionState;
use crate::sql::privilege_gate::lock::check_lock_target;
use crate::sql::transaction::{SessionTransaction, TxnAccessMode};
use crate::storage::read_source::ReadSource;

impl EngineCore {
    /// 開いている Tx の上で `LOCK` を実行する。
    pub(crate) fn execute_lock_in_active_txn(
        &self,
        ctx: &crate::policy::PolicyContext,
        session: &SessionState,
        txn: &mut SessionTransaction<'_>,
        stmt: &ValidatedLockTable,
    ) -> Result<crate::sql::SqlOutcome, SqlSurfaceError> {
        // 多層防御（fail-closed）: 読み取り専用 Tx の `LOCK` は `execute_in_active_txn_inner` の許可リストが
        // 先に `25006` で拒否する。ここは writer を取る前の最終防衛線（Issue #1934）。
        if txn.access_mode() == Some(TxnAccessMode::ReadOnly) {
            return Err(SqlSurfaceError::ReadOnlySqlTransaction);
        }
        // 占有の無い Tx の拒否は、呼び出し元の `writer_precheck` が同じ [`Self::check_lock_targets`] で済ませている。
        txn.ensure_writer_with(ctx, stmt.nowait)?;
        // writer 待機中に別セッションの DROP TABLE・REVOKE が確定しうるため、取得後に保持中の writer の
        // カタログで全対象を判定する（fail-closed。応答は取得前と同じ）。
        let write_txn = txn.write_txn().ok_or_else(|| SqlSurfaceError::Internal {
            detail: "internal error".to_string(),
        })?;
        self.check_lock_targets(write_txn, ctx, session, stmt)?;
        Ok(crate::sql::SqlOutcome::Lock)
    }

    /// 対象を書かれた順に、SCHEMA の `USAGE` → 存在・種別 → 権限の順で判定する（占有の前後で共有する。Issue #4675）。
    /// 最初の拒否で止まるので、権限の無い表の後ろに書いた表の有無は応答に出ない（SCHEMA の名前は解析時に全部を
    /// 解決するので、後ろに書いた無い SCHEMA は先に `3F000` になる）。
    pub(super) fn check_lock_targets<R: ReadSource>(
        &self,
        src: &R,
        ctx: &crate::policy::PolicyContext,
        session: &SessionState,
        stmt: &ValidatedLockTable,
    ) -> Result<(), SqlSurfaceError> {
        // 判定は読み取りではないので読み取り集合へ記録しない（記録すると read を伴わない
        // `LOCK` が先行 read 扱いになり、無関係な可視 commit で `40001` になる。#2405）。
        let _suspend = crate::sql::read_set::SuspendGuard::enter();
        for name in &stmt.table_names {
            self.recheck_security_target_schemas(ctx, session, src, &[name.as_str()], |n| {
                crate::catalog::relation_name_exists_in(src, n)
            })?;
            if !check_lock_target(src, ctx.tenant_id(), session, stmt.mode, name)? {
                // matview・索引は `42809`、不在（SEQUENCE を含む）は `42P01`（INSERT／TRUNCATE と同じ分類）。
                return Err(
                    self.reclassify_write_to_view_error(SqlSurfaceError::undefined_table(
                        name.clone(),
                    )),
                );
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use crate::catalog::DropBehavior;
    use crate::kernel::CpuScalarProvider;
    use crate::policy::PolicyContext;
    use crate::sql::mode::SessionState;
    use crate::storage::{Storage, Visibility};
    use crate::test_util::temp_db::{unique_db_path, CleanupGuard};

    use super::EngineCore;

    /// writer 待機中に別の書き込み者が `DROP TABLE` を確定した場合、取得後の再検証で `42P01`
    /// になる（SQL-38。取得前の存在確認だけでは通ってしまう）。
    #[test]
    fn table_dropped_while_waiting_for_writer_is_42p01() {
        let path = unique_db_path("lock-exec-drop-race");
        let _guard = CleanupGuard(path.clone());
        let core = EngineCore::from_storage(
            Storage::open(&path).expect("open storage"),
            Box::new(CpuScalarProvider),
        );
        let ctx = PolicyContext::with_visibilities("t1", [Visibility::Public, Visibility::Private])
            .expect("tenant");
        let mut ddl_session = SessionState::default();
        ddl_session.allow_ddl();
        core.execute_sql_in_session(
            &ctx,
            &mut ddl_session,
            "CREATE TABLE t (id BIGINT PRIMARY KEY)",
        )
        .expect("create");
        // 別の書き込み者が writer を保持したまま t を削除する（未確定）。
        let blocker = core
            .storage
            .begin_explicit_write_txn()
            .expect("blocker writer");
        core.storage
            .drop_tables_in_txn(&blocker, &["t".to_string()], false, DropBehavior::Restrict)
            .expect("drop in txn");
        let result = std::thread::scope(|scope| {
            let h = scope.spawn(|| {
                let mut session = SessionState::default();
                let mut txn = core.new_session_transaction();
                core.execute_sql_in_txn(&ctx, &mut session, &mut txn, "BEGIN")
                    .expect("begin");
                // 事前の存在確認は通る（drop は未確定）。writer 待機中に blocker が確定する。
                core.execute_sql_in_txn(&ctx, &mut session, &mut txn, "LOCK TABLE t")
                    .map_err(|e| e.wire_code().to_string())
            });
            std::thread::sleep(std::time::Duration::from_millis(300));
            blocker.commit_raw_for_test().expect("commit blocker");
            h.join().expect("join")
        });
        assert_eq!(result, Err("42P01".to_string()));
    }
}
