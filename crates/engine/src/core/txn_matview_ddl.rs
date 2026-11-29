//! 明示・暗黙トランザクション内の `CREATE MATERIALIZED VIEW` の実行入口（SQL-80・SQL-31・SQL-23・TABLE-42・
//! TASK-349 のポインタ、Issue #3555 の一部。親: #3533。設計記録: `docs/design/explicit-transaction.md`
//! 「明示トランザクションの DDL の方式」）。
//!
//! 責務境界: `core/txn_ddl.rs` の `execute_table_ddl_in_txn_inner`（Tx の持続時間の期限を張った区間）が
//! 本モジュールへ委ねる。実行本体は autocommit と同じ `matview_exec.rs` の `create_materialized_view_body` で、
//! 共有 write txn を受け取り commit しない（第 2 の実装を作らない）。commit は Tx の COMMIT が 1 回だけ行う。
//! マテビューは redb の外の状態を持たないため、commit 後フックに積むものは無い。
//! `REFRESH`・`DROP MATERIALIZED VIEW` は Tx 内では受理せず、`core.rs` の入口が既定の腕（`0A000`）で拒否する
//! まま（main と同じ。受け皿は #3555）。
//!
//! 判定順（`txn_ddl.rs` と同じ。権限の無い主体へ対象の有無を返さない）: READ ONLY（`25006`。呼び出し元の
//! `read_only_permits`）→ DDL 権限（`42501`）→ 作成先の検査 → 未対応の形の拒否（`0A000`。writer を取る前・
//! カタログを読む前）→ 実体化の認可（`42501`）→ writer の取得（`55P03`・`40001`）→ 作成先の再判定・名前の
//! 存在確認（write txn 上）→ DDL の印 → 本体。本体が失敗した Tx は復帰不可になる（前の savepoint への
//! `ROLLBACK TO` を除く）。
//!
//! テナント境界（P0）: 本文の評価主体と文脈の集合は autocommit と同じ `materialization_contexts_for` で解決し、
//! 成功応答の行数は実行者自身の文脈だけ。Tx 内の CREATE は、`WITH NO DATA`・`IF NOT EXISTS` を含めて、実行者が
//! 対象のすべての文脈（注入された文脈の集合）を包含する場合に限り受理し、そうでなければ固定文言の `42501` で
//! 拒否する。拒否の位置は、明示 Tx（`BEGIN` 後の文）では writer の取得・名前の存在判定・走査・カタログ変更より前、
//! 暗黙 Tx（複数文メッセージ）では main の既存の契約で開始時に writer を取るため、競合時は `55P03` が先で、
//! 競合が無ければ名前の存在判定・走査・カタログ変更より前（`55P03` は writer の使用状況だけに依存し、対象名・
//! 行・テナントの内容に依存しない）（`authorize_txn_matview_targets`。#3629 の
//! 判断。他テナントの非公開行に依存する評価量が実行者の成否・期限超過に表れないようにする）。認可済みの文脈は
//! `MatviewTargets::Authorized`（認可関数でしか作れない）として本体へ渡すため、Tx で検査を飛ばす経路は無い。
//! autocommit は main のまま（扱いは #3632）。
//!
//! 未対応の形（fail-closed の `0A000`。受け皿は #3533）:
//! - SCHEMA 配下のマテビュー（内部キー `#<id>.<name>`）の CREATE
//! - 本文の束縛が確定済みカタログを読むため、同じ Tx で DDL を積んだ後の CREATE
//!   （`txn_ddl.rs` の許可リストの既定の腕と、本モジュールの防御的な再判定）
//! - PL/pgSQL・`DO` の中（`plpgsql_host::classify` が DML と SELECT 系以外を拒否する。設計 D6）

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

fn schema_scoped_unsupported() -> SqlSurfaceError {
    SqlSurfaceError::transaction_feature_not_supported(
        "DDL on relations inside a schema is not supported inside a transaction block yet",
    )
}

/// 本文の束縛が確定済みカタログを読む CREATE を、DDL を積んだ後に実行しようとしたときの拒否。
/// 文言は文の種類だけで、対象の名前・存在を含めない。
fn after_ddl_unsupported() -> SqlSurfaceError {
    SqlSurfaceError::transaction_feature_not_supported(
        "this statement is not supported after DDL inside a transaction block yet",
    )
}

impl EngineCore {
    /// `CREATE MATERIALIZED VIEW` を Tx の共有 write txn へ積む。`execute_table_ddl_in_txn_inner` から呼ばれる。
    /// 判定順・失敗時の Tx の遷移はモジュールドキュメントのとおり。
    pub(super) fn execute_matview_ddl_in_txn_inner<'e>(
        &'e self,
        ctx: &PolicyContext,
        session: &mut SessionState,
        txn: &mut SessionTransaction<'e>,
        parsed: &ParsedSql,
    ) -> Result<SqlOutcome, SqlSurfaceError> {
        match parsed {
            ParsedSql::CreateMaterializedView(stmt) => {
                require_ddl(session, DdlStatementKind::CreateMaterializedView)?;
                self.require_creation_target(ctx, session, stmt.public_qualified, stmt.name())?;
                crate::sql::schema_dependency::check_view_body(stmt.name(), stmt.body_sql())?;
                if is_schema_key(stmt.name()) {
                    return Err(schema_scoped_unsupported());
                }
                if txn.has_ddl() {
                    return Err(after_ddl_unsupported());
                }
                // 実体化の認可（#3629。`WITH NO DATA` も対象）は、この入口の writer の取得・名前の存在確認（`IF NOT EXISTS`
                // の no-op を含む）より前（権限の無い主体へ対象の有無を返さない。暗黙 Tx は開始時に writer 取得済み）。結果は本体へ渡す（再解決しない）。
                let targets = self.authorize_txn_matview_targets(ctx, stmt.name())?;
                txn.ensure_writer(ctx)?;
                self.require_creation_target(ctx, session, stmt.public_qualified, stmt.name())?;
                // 名前の存在確認（`42P07`・`IF NOT EXISTS` の skip）は、writer の取得後の確定済みスナップショットの
                // 点引きで行う（先行する DDL を積んだ Tx は上で `0A000` 済みのため write txn の起点と一致する。何も
                // 作らず、物理表を列挙しない）。最終的な衝突判定は `begin_streamed_create_in_txn` が write txn 上で行う。
                let exists = self
                    .storage
                    .relation_name_taken_snapshot(stmt.name())
                    .map_err(crate::sql::ddl::map_create_matview_error)?;
                if exists {
                    // 何も変えない成功（`IF NOT EXISTS`）は DDL の印を立てない。成功を返す直前に期限・切断を
                    // 即時確認する（writer の取得・存在確認中に生じた期限切れを成功へ変えない）。
                    return if stmt.if_not_exists() {
                        crate::interrupt::check_now()?;
                        Ok(SqlOutcome::CreateMaterializedView(
                            crate::sql::ddl::CreateMaterializedViewOutcome {
                                skipped: true,
                                populated: false,
                                own_rows: None,
                            },
                        ))
                    } else {
                        Err(SqlSurfaceError::DuplicateTable {
                            name: stmt.name().to_string(),
                        })
                    };
                }
                txn.mark_ddl_started();
                let write_txn = txn.write_txn().ok_or_else(internal)?;
                let _owner_guard = self.arm_created_relation_owner(ctx, session, stmt.name());
                let outcome =
                    self.create_materialized_view_body(write_txn, ctx, session, stmt, targets)?;
                txn.mark_ddl_done(false, Vec::new());
                Ok(SqlOutcome::CreateMaterializedView(outcome))
            }
            // 呼び出し元の腕が上の種類だけを渡す。到達したら fail-closed。
            _ => Err(internal()),
        }
    }
}

// 世代の再利用（Issue #3634）の前提を固定する単体テスト。
#[cfg(test)]
mod generation_reuse_tests;
