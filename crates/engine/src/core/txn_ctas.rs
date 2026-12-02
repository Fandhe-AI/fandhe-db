//! 明示・暗黙トランザクション内の `CREATE TABLE ... AS`（CTAS。SQL-52・SQL-80）の実行入口（設計記録:
//! `docs/design/explicit-transaction.md`「#3856・#3860 の実装記録」）。
//!
//! `core/txn_ddl.rs` の `execute_table_ddl_in_txn_inner` が委ねる。本体は autocommit と同じ `ctas_exec.rs` の
//! `create_table_as_body` で、Tx の共有 write txn を受け取り begin も commit もしない（commit は Tx の COMMIT が
//! 1 回だけ行う）。内側の問い合わせは write txn を読み取り源にするため、同じ Tx の先行 DML の結果を読む。
//! DDL を積んだ Tx（#3860）では、出力列の導出・ENUM の解決も write txn を読み、内側の検証は Tx の重ね見の区間で行う。
//!
//! 判定順（権限の無い主体へ表の有無を返さない）: READ ONLY（`25006`。入口の前段）→ DDL 権限（`42501`）→ 作成先の検査 →
//! 未対応の形・DDL 済みで閉じる形の拒否（`0A000`。writer を取る前・カタログを読む前）→ writer の取得（`55P03`・`40001`）→ 名前の存在確認
//! （`42P07`。write txn 上）→ 内側の問い合わせの検証・台帳必須モードの `23502` → DDL 済みなら内側の形のゲート → DDL の印 → 本体。
//! 本体が失敗した Tx は `Failed` になる（前の savepoint への `ROLLBACK TO` を除く）。
//!
//! テナント境界（P0）: 内側の問い合わせは書き込むセッションの `PolicyContext` で既存の読み取り経路（RLS を暗黙に適用）に
//! だけ通し、成功応答の行数は実行者自身の文脈の行数だけ。他テナントの行・同名の関係・COMMIT 前の表は結果・件数・
//! エラーに現れない。write txn の内容を世代を鍵にするキャッシュへ載せない（本体の読み取りは `snapshot()` が無い）。
//!
//! 未対応の形（fail-closed の `0A000`）: `USING OPERATION_ID`・`IF NOT EXISTS`・`WITH NO DATA`（#3859）、SCHEMA 配下の作成先（#3861）、
//! DDL 済みの Tx の権限・SCHEMA・名前が消える DDL の後と、結線していない内側の形。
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

/// DDL を積んだ後に受理しない形の固定文言（許可リストの文言と同じ）。
const AFTER_DDL_DETAIL: &str =
    "this statement is not supported after DDL inside a transaction block yet";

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
        // DDL を積んだ Tx。許可リスト（`check_post_ddl_statement`）が先に閉じる形（権限・SCHEMA・名前が消える DDL）を、
        // ここでも再確認する（多重防御。この入口へ別経路から届いても確定済みカタログで読まない）。
        let after_ddl = txn.has_ddl();
        if after_ddl
            && (txn.has_guarded_ddl()
                || txn.ddl_removed()
                || txn.ddl_schema_changed()
                || txn.ddl_schema_relations_dropped()
                // V2: DDL 権限ゲートを通る主体は所有者相当で ACL を引かない。引く主体がここへ届いたら閉じる。
                || super::txn_ddl::extended_after_ddl_needs_acl(session))
        {
            return Err(unsupported(AFTER_DDL_DETAIL));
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
        // DDL を積んだ Tx は、内側の検証（`TableLookup for Storage`）が Tx の重ね見を読む前提で動く。張られていない
        // 区間では確定済みカタログで検証してしまうため閉じる（fail-closed）。
        if after_ddl && !crate::sql::txn_overlay::overlay_active(&self.storage) {
            return Err(unsupported(AFTER_DDL_DETAIL));
        }
        // 内側の問い合わせの実カタログ検証と台帳必須モードの `23502`（autocommit の包みと共有）。
        let query = self.validate_ctas_query_for_write(stmt)?;
        // `42P01`・`42703` をオラクルと同じく先に返すため、形のゲートは検証の後。DDL の印の前なので
        // `ROLLBACK TO` で戻せる状態のまま拒否できる。
        if after_ddl {
            super::txn_ddl::check_post_ddl_ctas_inner(session, &query)?;
        }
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
        let (outcome, effect) =
            self.create_table_as_body(write_txn, ctx, session, stmt, query, after_ddl)?;
        // 上で no-op になる形を拒否済みのため `Created` 以外は不変条件の違反（fail-closed）。
        if effect != CtasTxnEffect::Created {
            return Err(internal());
        }
        // 同じ Tx で DROP した名前の再作成は `removed` の印を立てる（`CREATE TABLE` と同じ。省くと fail-open）。
        let reused = after_ddl && self.reuses_dropped_name(txn, stmt.table_name())?;
        txn.mark_ddl_done(reused, Vec::new());
        // 行を書いた表として記録する（COMMIT 時の検査範囲の導出元。省くと fail-open）。
        txn.mark_written(ctx.tenant_id(), stmt.table_name());
        Ok(SqlOutcome::CreateTableAs(outcome))
    }
}
