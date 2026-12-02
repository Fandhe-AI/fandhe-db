//! 明示・暗黙トランザクション内の `CREATE TABLE ... AS`（CTAS。SQL-52・SQL-80）の実行入口（設計記録:
//! `docs/design/explicit-transaction.md`「#3856 の実装記録」）。
//!
//! `core/txn_ddl.rs` の `execute_table_ddl_in_txn_inner` が委ねる。本体は autocommit と同じ `ctas_exec.rs` の
//! `create_table_as_body` で、Tx の共有 write txn を受け取り begin も commit もしない（commit は Tx の COMMIT が
//! 1 回だけ行う）。内側の問い合わせは write txn を読み取り源にするため、同じ Tx の先行 DML の結果を読む。
//!
//! 判定順（権限の無い主体へ表の有無を返さない）: READ ONLY（`25006`。入口の前段）→ DDL 権限（`42501`）→ 作成先の検査 →
//! 未対応の形の拒否（`0A000`。writer を取る前・カタログを読む前）→ writer の取得（`55P03`・`40001`）→ 名前の存在確認
//! （`42P07`。write txn 上）→ 内側の問い合わせの実カタログ検証・台帳必須モードの `23502` → DDL の印 → 本体。
//! 本体が失敗した Tx は `Failed` になる（前の savepoint への `ROLLBACK TO` を除く）。
//!
//! テナント境界（P0）: 内側の問い合わせは書き込むセッションの `PolicyContext` で既存の読み取り経路（RLS を暗黙に適用）に
//! だけ通し、成功応答の行数は実行者自身の文脈の行数だけ。他テナントの行・同名の関係・COMMIT 前の表は結果・件数・
//! エラーに現れない。write txn の内容を世代を鍵にするキャッシュへ載せない（本体の読み取りは `snapshot()` が無い）。
//!
//! 未対応の形（fail-closed の `0A000`）: `USING OPERATION_ID`・`IF NOT EXISTS`・`WITH NO DATA`（#3859）、同じ Tx で
//! DDL を積んだ後の CTAS（#3860。本体の列定義の導出が確定済みカタログを読むため）、SCHEMA 配下の作成先（#3861）。
//! 一時表の CTAS は構文段で、PL/pgSQL・`DO` の中は `plpgsql_host` で、それぞれ拒否済み。

use super::ctas_exec::CtasTxnEffect;
use super::{EngineCore, ParsedSql};
use crate::policy::PolicyContext;
use crate::sql::allowlist::SqlSurfaceError;
use crate::sql::mode::SessionState;
use crate::sql::privilege_gate::{require_ddl, DdlStatementKind};
use crate::sql::transaction::SessionTransaction;
use crate::sql::SqlOutcome;

fn internal() -> SqlSurfaceError {
    SqlSurfaceError::Internal {
        detail: "internal error".to_string(),
    }
}

/// 内部キー（`#<id>.<name>`）で表す SCHEMA 配下の関係か。
fn is_schema_key(name: &str) -> bool {
    name.starts_with('#')
}

/// 未対応の形の拒否。文言は形の種類だけで、対象の名前・存在を含めない。
fn unsupported(detail: &'static str) -> SqlSurfaceError {
    SqlSurfaceError::transaction_feature_not_supported(detail)
}

impl EngineCore {
    /// CTAS を Tx の共有 write txn へ積む。`execute_table_ddl_in_txn_inner` から呼ばれる。
    /// 判定順・失敗時の Tx の遷移はモジュールドキュメントのとおり。
    pub(super) fn execute_ctas_in_txn_inner<'e>(
        &'e self,
        ctx: &PolicyContext,
        session: &mut SessionState,
        txn: &mut SessionTransaction<'e>,
        parsed: &ParsedSql,
    ) -> Result<SqlOutcome, SqlSurfaceError> {
        let ParsedSql::CreateTableAs(stmt) = parsed else {
            // 呼び出し元の腕が CTAS だけを渡す。到達したら fail-closed。
            return Err(internal());
        };
        require_ddl(session, DdlStatementKind::CreateTableAs)?;
        self.require_creation_target(ctx, session, stmt.public_qualified, stmt.table_name())?;
        if is_schema_key(stmt.table_name()) {
            return Err(unsupported(
                "CREATE TABLE AS inside a schema is not supported inside a transaction block yet",
            ));
        }
        if stmt.operation_id().is_some() || stmt.if_not_exists() || !stmt.with_data() {
            return Err(unsupported(
                "this form of CREATE TABLE AS is not supported inside a transaction block yet",
            ));
        }
        if txn.has_ddl() {
            return Err(unsupported(
                "this statement is not supported after DDL inside a transaction block yet",
            ));
        }
        // 暗黙 Tx は開始時に writer 取得済み。待機超過は `55P03`、読んだ表の更新は `40001`。
        txn.ensure_writer(ctx)?;
        let write_txn = txn.write_txn().ok_or_else(internal)?;
        // 名前の存在確認は write txn 上で行う（autocommit の早期判定と同じく内側の検証より前）。
        let taken = crate::catalog::relation_name_exists_in(write_txn, stmt.table_name())
            .map_err(|_| internal())?;
        if taken {
            return Err(SqlSurfaceError::duplicate_table(
                stmt.table_name().to_string(),
            ));
        }
        // 内側の問い合わせの実カタログ検証と台帳必須モードの `23502`（autocommit の包みと共有）。
        let query = self.validate_ctas_query_for_write(stmt)?;
        // 内側の `now()` を同じ Tx の他の文と揃える（CTAS は入口の時刻の束縛対象外のため、ここで Tx 開始時刻を張る）。
        let _clock_scope = if crate::sql::time_fn::current_clock().is_none() {
            let txn_start_micros = txn.txn_start_micros().ok_or_else(internal)?;
            Some(crate::sql::time_fn::ClockScope::enter(
                crate::sql::time_fn::StatementClock {
                    txn_start_micros,
                    stmt_start_micros: crate::sql::time_fn::now_micros()?,
                },
            ))
        } else {
            None
        };
        txn.mark_ddl_started();
        let write_txn = txn.write_txn().ok_or_else(internal)?;
        let _owner_guard = self.arm_created_relation_owner(ctx, session, stmt.table_name());
        let (outcome, effect) = self.create_table_as_body(write_txn, ctx, session, stmt, query)?;
        // 上で no-op になる形を拒否済みのため `Created` 以外は不変条件の違反（fail-closed）。
        if effect != CtasTxnEffect::Created {
            return Err(internal());
        }
        txn.mark_ddl_done(false, Vec::new());
        // 行を書いた表として記録する（COMMIT 時の検査範囲の導出元。省くと fail-open）。
        txn.mark_written(ctx.tenant_id(), stmt.table_name());
        Ok(SqlOutcome::CreateTableAs(outcome))
    }
}
