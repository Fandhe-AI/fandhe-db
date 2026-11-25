//! 明示・暗黙トランザクション内のマテリアライズドビューの DDL（`CREATE`・`REFRESH`・`DROP MATERIALIZED VIEW`）の
//! 実行入口（SQL-80・SQL-31・SQL-23・TABLE-42・TASK-349 のポインタ、Issue #3555。親: #3533。
//! 設計記録: `docs/design/explicit-transaction.md`「明示トランザクションの DDL の方式」）。
//!
//! 責務境界: `core/txn_ddl.rs` の `execute_table_ddl_in_txn_inner`（Tx の持続時間の期限を張った区間）が
//! 本モジュールへ委ねる。実行本体は autocommit と同じ `matview_exec.rs` の `create_materialized_view_body`・
//! `refresh_materialized_view_body` と `catalog::materialized::drop_materialized_views_in_txn` で、
//! 共有 write txn を受け取り commit しない（第 2 の実装を作らない）。commit は Tx の COMMIT が 1 回だけ行う。
//! マテビューは redb の外の状態を持たないため、commit 後フックに積むものは無い。
//!
//! 判定順（`txn_ddl.rs` と同じ。権限の無い主体へ対象の有無を返さない）: READ ONLY（`25006`。呼び出し元の
//! `read_only_permits`）→ DDL 権限（`42501`）→ 作成先の検査（CREATE）→ 未対応の形の拒否（`0A000`。
//! writer を取る前・カタログを読む前）→ writer の取得（`55P03`・`40001`）→ 作成先の再判定・名前の存在確認
//! （write txn 上）→ DDL の印 → 本体。本体が失敗した Tx は復帰不可になり（前の savepoint への `ROLLBACK TO`
//! を除く）、REFRESH が先に消した旧実体や部分的な実体を COMMIT する経路は無い。
//!
//! テナント境界（P0）: 本文の評価主体と文脈の集合は autocommit と同じ `materialization_contexts_for` で解決し、
//! 成功応答の行数は実行者自身の文脈だけ。Tx 内の CREATE・REFRESH・DROP は、`WITH NO DATA`・`IF [NOT] EXISTS`・
//! 存在しない名前を含めて、実行者が対象のすべての文脈（注入された文脈の集合）を包含する場合に限り受理し、
//! そうでなければ writer の取得・名前の存在判定・走査・削除・カタログ変更より前に固定文言の `42501` で拒否する
//! （`authorize_txn_matview_targets`。#3629 の判断。他テナントの非公開行に依存する評価量・削除量が実行者の
//! 成否・期限超過に表れないようにする。判定は文の対象名に依存せず、名前の有無で応答は変わらない）。認可済みの
//! 文脈は `MatviewTargets::Authorized`（認可関数でしか作れない）として本体へ渡すため、Tx で検査を飛ばす経路は
//! 無い。autocommit の扱いは #3632 で決める（本 PR では main の挙動のまま）。REFRESH・DROP は、保存済みの実体の文脈
//! （認証構成から外した文脈を含む。`CASCADE` の依存先の matview も）をすべて実行者が包含することも、旧実体の
//! 削除より前に実体のメタ（文脈数に比例）で確かめ、外れていれば同じ `42501` で拒否する。包含する範囲の同一テナントの
//! 文脈の評価失敗は実行者へ返さない（期限・切断だけは伝播する）。
//!
//! 未対応の形（fail-closed の `0A000`。受け皿は #3533）:
//! - SCHEMA 配下のマテビュー（内部キー `#<id>.<name>`）の CREATE・REFRESH・DROP
//! - 本文の束縛が確定済みカタログを読むため、同じ Tx で DDL を積んだ後の CREATE・REFRESH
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

/// 本文の束縛が確定済みカタログを読む CREATE・REFRESH を、DDL を積んだ後に実行しようとしたときの拒否。
/// 文言は文の種類だけで、対象の名前・存在を含めない。
fn after_ddl_unsupported() -> SqlSurfaceError {
    SqlSurfaceError::transaction_feature_not_supported(
        "this statement is not supported after DDL inside a transaction block yet",
    )
}

impl EngineCore {
    /// マテビューの DDL を Tx の共有 write txn へ積む。`execute_table_ddl_in_txn_inner` から呼ばれる。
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
                // 実体化の認可（#3629。`WITH NO DATA` も対象）は writer の取得・名前の存在確認（`IF NOT EXISTS`
                // の no-op を含む）より前（権限の無い主体へ対象の有無を返さない）。結果は本体へ渡す（再解決しない）。
                let targets = self.authorize_txn_matview_targets(ctx, stmt.name())?;
                txn.ensure_writer(ctx)?;
                self.require_creation_target(ctx, session, stmt.public_qualified, stmt.name())?;
                let write_txn = txn.write_txn().ok_or_else(internal)?;
                // 名前の存在確認は write txn 上で確定する（確定済みカタログは同じ Tx の変更を見ない）。
                let exists = crate::catalog::relation_name_exists_in_txn(write_txn, stmt.name())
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
            ParsedSql::RefreshMaterializedView(stmt) => {
                require_ddl(session, DdlStatementKind::RefreshMaterializedView)?;
                if is_schema_key(stmt.name()) {
                    return Err(schema_scoped_unsupported());
                }
                if txn.has_ddl() {
                    return Err(after_ddl_unsupported());
                }
                // 実体化の認可（#3629。`WITH NO DATA` も対象）は writer の取得・旧実体の削除より前。結果は本体へ
                // 渡す（再解決しない）。
                let targets = self.authorize_txn_matview_targets(ctx, stmt.name())?;
                txn.ensure_writer(ctx)?;
                let write_txn = txn.write_txn().ok_or_else(internal)?;
                // 保存済みの実体の文脈（認証構成から外した文脈・別テナントを含む）をすべて実行者が包含することを、
                // 旧実体の消去・行走査より前に確かめる（`WITH NO DATA` も同じ。#3629）。外れていれば既存の
                // 包含の拒否と同じ固定の `42501`。不在・種別違いの応答は包含する構成のまま（実体が無ければ通る）。
                if !crate::catalog::materialized::matview_entities_covered_in_txn(
                    write_txn,
                    stmt.name(),
                    ctx,
                )
                .map_err(crate::sql::ddl::map_refresh_matview_error)?
                {
                    return Err(SqlSurfaceError::InsufficientPrivilege);
                }
                // 本体は先に旧実体を消すため、印は本体より前に立てる（失敗した Tx は COMMIT できない）。
                txn.mark_ddl_started();
                let write_txn = txn.write_txn().ok_or_else(internal)?;
                let outcome =
                    self.refresh_materialized_view_body(write_txn, ctx, session, stmt, targets)?;
                txn.mark_ddl_done(false, Vec::new());
                Ok(SqlOutcome::RefreshMaterializedView(outcome))
            }
            ParsedSql::DropMaterializedView(stmt) => {
                require_ddl(session, DdlStatementKind::DropMaterializedView)?;
                if stmt.names().iter().any(|n| is_schema_key(n)) {
                    return Err(schema_scoped_unsupported());
                }
                // 実体化の認可（#3629）。DROP は全文脈の実体を消すため、`IF EXISTS` の no-op・存在判定・依存の列挙・
                // 削除より前に、実行者が対象のすべての文脈を包含することを要求する（対象名に依存しない）。
                let _authorized = self.authorize_txn_matview_targets(ctx, "")?;
                txn.ensure_writer(ctx)?;
                let write_txn = txn.write_txn().ok_or_else(internal)?;
                // 削除する全 matview（`CASCADE` の依存先を含む）の保存済みの実体の文脈をすべて実行者が包含する
                // ことを、依存の適用・削除より前に確かめる（#3629）。外れていれば同じ固定の `42501`。
                if !crate::catalog::materialized::matview_drop_targets_covered_in_txn(
                    write_txn,
                    stmt.names(),
                    stmt.behavior(),
                    ctx,
                )
                .map_err(crate::sql::ddl::map_drop_matview_error)?
                {
                    return Err(SqlSurfaceError::InsufficientPrivilege);
                }
                let snap = txn.mark_ddl_started();
                let write_txn = txn.write_txn().ok_or_else(internal)?;
                let outcome =
                    crate::sql::ddl::execute_drop_materialized_view_in_txn(write_txn, stmt)?;
                // 依存列挙・連鎖削除の後・成功を返す前の即時確認（期限切れ・切断なら Tx は復帰不可になり、
                // 削除は COMMIT されない）。
                crate::interrupt::check_now()?;
                if outcome.skipped {
                    // `IF EXISTS` で対象が無い no-op は印を巻き戻す。
                    txn.restore_ddl_started(snap);
                }
                txn.mark_ddl_done(!outcome.skipped, Vec::new());
                Ok(SqlOutcome::DropMaterializedView(outcome))
            }
            // 呼び出し元の腕が上の種類だけを渡す。到達したら fail-closed。
            _ => Err(internal()),
        }
    }
}
