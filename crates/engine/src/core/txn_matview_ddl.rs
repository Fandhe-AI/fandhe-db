//! 明示・暗黙トランザクション内の `CREATE MATERIALIZED VIEW` の実行入口（SQL-80・TABLE-42。設計記録:
//! `docs/design/explicit-transaction.md`「明示トランザクションの DDL の方式」）。
//!
//! `core/txn_ddl.rs` の `execute_table_ddl_in_txn_inner` が委ねる。本体は autocommit と同じ `matview_exec.rs` の
//! `create_materialized_view_body` で、共有 write txn を受け取り commit しない（commit は Tx の COMMIT が 1 回だけ行う）。
//! 同期で評価するのは実行者の文脈だけで、他文脈は印を立てて COMMIT の成功後にジョブを起こす（Issue #3945）。
//! `REFRESH`・`DROP MATERIALIZED VIEW`（Issue #3703）も同じ入口。REFRESH は SCHEMA 配下・DDL を積んだ後を `0A000` で拒否し、
//! DROP は名前ごとに包含の認可（`42501`）を掛ける。
//!
//! 判定順（権限の無い主体へ対象の有無を返さない）: READ ONLY（`25006`）→ DDL 権限（`42501`）→ 作成先の検査 →
//! 未対応の形の拒否（`0A000`。writer を取る前・カタログを読む前）→ 実体化の認可（`42501`）→ writer の取得
//! （`55P03`・`40001`）→ 作成先の再判定・名前の存在確認 → 同じ Tx で DROP した名前の取り直しの拒否（`0A000`）→
//! 本文の束縛（出力列・評価計画・照合順序。DDL 済みなら write txn から読む）→ DDL 済みなら本文の形のゲート →
//! DDL の印 → 本体。本体が失敗した Tx は復帰不可になる（前の savepoint への `ROLLBACK TO` を除く）。
//!
//! テナント境界（P0）: 本文の評価主体と文脈の集合は autocommit と同じ `materialization_contexts_for` で解決し、
//! 成功応答の行数は実行者自身の文脈だけ。Tx 内の CREATE は、`WITH NO DATA`・`IF NOT EXISTS` を含めて、実行者が
//! 対象のすべての文脈を包含する場合に限り受理し、そうでなければ固定文言の `42501` で拒否する
//! （`authorize_txn_matview_targets`）。拒否は名前の存在判定・走査・カタログ変更より前で、他テナントの非公開行に
//! 依存する評価量が成否・期限超過に表れない（暗黙 Tx では writer 競合の `55P03` が先になりうるが、対象の内容には
//! 依存しない）。認可済みの文脈は `MatviewTargets::Authorized`（認可関数でしか作れない）で本体へ渡すため、検査を飛ばす経路は無い。
//! 未対応の形（fail-closed の `0A000`）: SCHEMA 配下のマテビュー（内部キー `#<id>.<name>`）の CREATE、権限・ポリシー・
//! 関数・SCHEMA の DDL や名前が消える DDL を積んだ後の CREATE、DROP した名前の取り直し、PL/pgSQL・`DO` の中
//! （受け皿は #3533）。表の DDL を積んだ後の CREATE は受理する（#4340）。

use super::matview_exec::MatviewBinding;
use super::{EngineCore, ParsedSql};
use crate::policy::PolicyContext;
use crate::sql::allowlist::SqlSurfaceError;
use crate::sql::mode::SessionState;
use crate::sql::privilege_gate::{require_ddl, require_ddl_or_owner, DdlStatementKind};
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
                // 表の DDL を積んだ Tx（#4340）は、束縛・評価・名前の確認とも共有 write txn から読む。許可リストが先に閉じる
                // 形（権限・関数・名前が消える DDL・SCHEMA の DDL・V2）を、ここでも writer を取る前に再確認する（多重防御）。
                let after_ddl = txn.has_ddl();
                if after_ddl
                    && (txn.has_guarded_ddl()
                        || txn.has_function_ddl()
                        || txn.ddl_removed()
                        || txn.ddl_schema_changed()
                        || txn.ddl_schema_relations_created()
                        || super::txn_ddl::extended_after_ddl_needs_acl(session))
                {
                    return Err(after_ddl_unsupported());
                }
                // 実体化の認可（#3629。`WITH NO DATA` も対象）は、この入口の writer の取得・名前の存在確認（`IF NOT EXISTS`
                // の no-op を含む）より前（権限の無い主体へ対象の有無を返さない。暗黙 Tx は開始時に writer 取得済み）。結果は本体へ渡す（再解決しない）。
                let targets = self.authorize_txn_matview_targets(ctx, stmt.name())?;
                txn.ensure_writer(ctx)?;
                self.require_creation_target(ctx, session, stmt.public_qualified, stmt.name())?;
                // 名前の存在確認（`42P07`・`IF NOT EXISTS` の skip）。DDL を積む前は writer の取得後の確定済みスナップショットの
                // 点引き（write txn の起点と一致する）、積んだ後は write txn 上で行う。何も作らず、物理表を列挙しない。
                // 最終的な衝突判定は `begin_streamed_create_in_txn` が write txn 上で行う。
                let exists = if after_ddl {
                    let w = txn.write_txn().ok_or_else(internal)?;
                    crate::catalog::relation_name_exists_in(w, stmt.name())
                        .and_then(|taken| {
                            Ok(taken
                                || crate::catalog::sequence::sequence_exists_in(w, stmt.name())?)
                        })
                        .map_err(crate::sql::ddl::map_create_matview_error)?
                } else {
                    self.storage
                        .relation_name_taken_snapshot(stmt.name())
                        .map_err(crate::sql::ddl::map_create_matview_error)?
                };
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
                // 同じ Tx で DROP した名前の取り直しは閉じる（DROP が積む掃除要求・旧 ACL との関係が未検証。fail-closed）。
                if after_ddl && self.reuses_dropped_name(txn, stmt.name())? {
                    return Err(after_ddl_unsupported());
                }
                // 重ね見の区間が張られていない経路は、確定済みカタログで検証してしまうため閉じる。
                if after_ddl && !crate::sql::txn_overlay::overlay_active(&self.storage) {
                    return Err(after_ddl_unsupported());
                }
                // 本文の束縛は DDL の印の前（失敗しても `ROLLBACK TO` で戻せる）。形のゲートは束縛の後（`42P01`・`42703` を
                // オラクルと同じく先に返す）。
                let prepared = {
                    let w = txn.write_txn().ok_or_else(internal)?;
                    let binding = if after_ddl {
                        MatviewBinding::Writer(w)
                    } else {
                        MatviewBinding::Committed
                    };
                    self.prepare_create_matview(binding, w, session, stmt)?
                };
                if after_ddl {
                    super::txn_ddl::check_post_ddl_ctas_inner(
                        session,
                        prepared.stmt(),
                        false,
                        false,
                    )?;
                }
                txn.mark_ddl_started();
                let write_txn = txn.write_txn().ok_or_else(internal)?;
                let _owner_guard = self.arm_created_relation_owner(ctx, session, stmt.name());
                // 本体は autocommit と同じ境界（Issue #3945。設計記録 3.7）: 共有 write txn へ書くのは定義・実行者の
                // 文脈の実体・他文脈の印だけ。印を立てたときの `enqueue` は、Tx の COMMIT が成功した後にだけ
                // ジョブへ積むよう保留する（ROLLBACK・`ROLLBACK TO`・commit 失敗では積まれない）。本体が失敗したときは
                // 保留せず、残った印は Tx の復帰不可・巻き戻しで定義と一緒に消える。
                let body = self.create_materialized_view_body(
                    write_txn, ctx, session, stmt, prepared, targets,
                )?;
                if let Some(lineage) = body.enqueue {
                    txn.defer_matview_enqueue(self, stmt.name(), lineage);
                }
                txn.mark_ddl_done(false, Vec::new());
                Ok(SqlOutcome::CreateMaterializedView(body.outcome))
            }
            ParsedSql::RefreshMaterializedView(stmt) => {
                // 所有者・`MAINTAIN` の保持者は DDL 権限が無くても実行できる（Issue #4665）。ここでは未束縛・DDL 権限なしの
                // 主体だけを落とし、残りは writer の取得前の `precheck_refresh` と、取得後の権威ある判定
                // `authorize_refresh_in_txn` が落とす。
                require_ddl_or_owner(session, DdlStatementKind::RefreshMaterializedView)?;
                // 未対応の形は writer を取る前・カタログを読む前に `0A000`（本体の束縛・列照合が確定済みカタログを読むため）。
                // DDL 権限の無い主体へは、認可の後に返す（SCHEMA 配下の対象の有無を `0A000` と `42501` の差で示さない）。
                let schema_scoped = is_schema_key(stmt.name());
                if schema_scoped && session.operator_privilege_active() {
                    return Err(schema_scoped_unsupported());
                }
                if txn.has_ddl() {
                    return Err(after_ddl_unsupported());
                }
                // 包含の認可は writer の取得・名前の存在判定より前（CREATE と同じ。権限の無い主体へ対象の有無を返さない）。
                let targets = self.authorize_txn_matview_targets(ctx, stmt.name())?;
                // 拒否される主体は、ここで（まだ持っていなければ）writer を取らずに抜ける。取ると、Tx の終わりまで
                // 他テナントの書き込みを待たせる。
                self.precheck_refresh(txn.write_txn(), ctx, session, stmt)?;
                if schema_scoped {
                    return Err(schema_scoped_unsupported());
                }
                txn.ensure_writer(ctx)?;
                // 実行者の認可は DDL の印の前（拒否は何も書いていないので `ROLLBACK TO` で戻せる）。
                let authorized = {
                    let w = txn.write_txn().ok_or_else(internal)?;
                    self.authorize_refresh_in_txn(w, ctx, session, stmt)?
                };
                txn.mark_ddl_started();
                let write_txn = txn.write_txn().ok_or_else(internal)?;
                // 他文脈の印を立てたときの `enqueue` は、COMMIT の成功後にだけ積む（ROLLBACK・`ROLLBACK TO`・commit
                // 失敗では積まれない）。本体が失敗したときは保留せず、Tx の復帰不可・巻き戻しで印も消える。
                let body = self.refresh_materialized_view_body(
                    write_txn, ctx, session, stmt, targets, authorized,
                )?;
                if let Some(lineage) = body.enqueue {
                    txn.defer_matview_enqueue(self, stmt.name(), lineage);
                }
                txn.mark_ddl_done(false, Vec::new());
                Ok(SqlOutcome::RefreshMaterializedView(body.outcome))
            }
            ParsedSql::DropMaterializedView(stmt) => {
                require_ddl(session, DdlStatementKind::DropMaterializedView)?;
                // 包含の認可は名前ごと・存在に依存せず、writer の取得・存在判定より前（P0）。
                for name in stmt.names() {
                    self.require_matview_targets_covered(ctx, name)?;
                }
                txn.ensure_writer(ctx)?;
                let in_schema = stmt.names().iter().any(|n| is_schema_key(n));
                if in_schema {
                    let write_txn = txn.write_txn().ok_or_else(internal)?;
                    self.recheck_drop_matview_schemas_in_write_txn(ctx, session, write_txn, stmt)?;
                }
                let snap = txn.mark_ddl_started();
                let write_txn = txn.write_txn().ok_or_else(internal)?;
                let outcome =
                    crate::sql::ddl::execute_drop_materialized_view_in_txn(write_txn, stmt)?;
                if outcome.skipped {
                    // `IF EXISTS` で対象が無い no-op は印を巻き戻す。
                    txn.restore_ddl_started(snap);
                    txn.mark_ddl_done(false, Vec::new());
                } else if in_schema {
                    // SCHEMA 配下の matview の DROP は未結線のため厳格側（`removed`）に倒す。
                    txn.mark_ddl_done(true, Vec::new());
                    txn.mark_schema_relation_names_changed();
                } else {
                    txn.mark_ddl_done(false, Vec::new());
                    txn.mark_ddl_dropped();
                }
                Ok(SqlOutcome::DropMaterializedView(outcome))
            }
            // 呼び出し元の腕が上の種類だけを渡す。到達したら fail-closed。
            _ => Err(internal()),
        }
    }
}

// 世代の再利用（Issue #3634）の前提を固定する単体テスト。
#[cfg(test)]
mod generation_reuse_tests;
