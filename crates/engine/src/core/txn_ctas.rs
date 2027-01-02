//! 明示・暗黙トランザクション内の `CREATE TABLE ... AS`（CTAS。SQL-52・SQL-80）の実行入口（設計記録:
//! `docs/design/explicit-transaction.md`「#3856・#3860 の実装記録」）。
//!
//! `core/txn_ddl.rs` の `execute_table_ddl_in_txn` が委ねる。本体は autocommit と同じ `ctas_exec.rs` の
//! `create_table_as_body` で、Tx の共有 write txn を受け取り begin も commit もしない（commit は Tx の COMMIT が
//! 1 回だけ行う）。内側の問い合わせは write txn を読み取り源にするため、同じ Tx の先行 DML の結果を読む。
//! 内側に `nextval`・`currval` を持つ形は、名前と権限を事前に確かめてから採番用の本体へ進む（採番した値は戻らない）。
//! DDL を積んだ Tx（#3860）では、出力列の導出・ENUM の解決も write txn を読み、内側の検証は Tx の重ね見の区間で行う。
//!
//! 判定順（権限の無い主体へ表の有無を返さない）: READ ONLY（`25006`。入口の前段）→ 同じ Tx 内の `operation_id` の
//! 再利用（`25000`。`core.rs` の `check_and_register_statement`）→ DDL 権限（`42501`）→ 作成先の検査 →
//! DDL 済みで閉じる形の `0A000`（writer を取る前・カタログを読む前）→ writer の取得（`55P03`・`40001`）→
//! SCHEMA 配下なら write txn 上の作成先の再判定（生存 → USAGE → CREATE。#3861）→ 台帳の事前照合（`operation_id` 指定時。同じ文の再送は `23505`、別の文は `22023`。`42P07` より前）→ 名前の存在確認
//! （write txn 上。既存なら `42P07`・no-op・台帳だけの記録）→ 内側の問い合わせの検証・台帳必須モードの `23502` →
//! DDL 済みなら内側の形のゲート → 採番を持つ形の事前検査 → DDL の印 → 本体。本体が失敗した Tx は `Failed` になる（前の savepoint への
//! `ROLLBACK TO` を除く）。
//!
//! 台帳（SQL-52・SQL-80）: 記録は本体が共有 write txn に積み、Tx の COMMIT だけが確定する（ROLLBACK・`ROLLBACK TO`・
//! 文の失敗では表と共に残らない）。台帳だけを書く no-op（既存の表への `IF NOT EXISTS` ＋ `operation_id`）は DDL の印を立てず `has_writes` だけを立てる（立てないと COMMIT が write txn を破棄して台帳が落ちる）。
//!
//! テナント境界（P0）: 内側の問い合わせは書き込むセッションの `PolicyContext` で既存の読み取り経路（RLS を暗黙に適用）に
//! だけ通し、成功応答の行数は実行者自身の文脈の行数だけ。台帳の鍵はテナント単位で、他テナントの `operation_id`・
//! 台帳の有無は結果に影響しない。write txn の内容を世代を鍵にするキャッシュへ載せない（本体の読み取りは `snapshot()` が無い）。
//!
//! SCHEMA の削除・改名・要素つき作成の後は、本文と作成先を write txn で解決して受理する（`EngineCore::reshaped_writer`）。
//! 未対応の形（fail-closed の `0A000`）: 結線していない guarded の混在（関数 DDL 等）・名前が消える DDL・作り直しの後と、
//! 結線していない内側の形。ACL で判定される主体の CTAS も DDL 済みの Tx では閉じる（V2）。一時表の CTAS は構文段で、PL/pgSQL・`DO` の中は `plpgsql_host` で、それぞれ拒否済み。

use super::ctas_exec::CtasTxnEffect;
use super::{EngineCore, ParsedSql};
use crate::policy::PolicyContext;
use crate::sql::allowlist::SqlSurfaceError;
use crate::sql::mode::SessionState;
use crate::sql::privilege_gate::{require_ddl, DdlStatementKind};
use crate::sql::transaction::SessionTransaction;
use crate::sql::SqlOutcome;
use crate::tenant::WriteTarget;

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
    /// CTAS を Tx の共有 write txn へ積む。`execute_table_ddl_in_txn` から呼ばれる。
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
        self.require_creation_target_with(
            ctx,
            session,
            stmt.public_qualified,
            stmt.table_name(),
            Self::reshaped_writer(txn)?,
        )?;
        let in_schema = is_schema_key(stmt.table_name());
        // DDL を積んだ Tx。許可リスト（`check_post_ddl_statement`）が先に閉じる形（権限・名前が消える DDL）を、
        // ここでも再確認する（多重防御。この入口へ別経路から届いても確定済みカタログで読まない）。
        let after_ddl = txn.has_ddl();
        if after_ddl
            && (!txn.guarded_marks_open()
                || !super::txn_ddl::post_ddl_ctas_state_allowed(txn)
                // V2: DDL 権限ゲートを通る主体は所有者相当で ACL を引かない。引く主体がここへ届いたら閉じる。
                || super::txn_ddl::extended_after_ddl_needs_acl(session))
        {
            return Err(unsupported(AFTER_DDL_DETAIL));
        }
        // 取得済みでなければここで取る（明示 Tx と暗黙 Tx の最初の書き込み）。待機超過は `55P03`、読んだ表の更新は `40001`。
        txn.ensure_writer(ctx)?;
        let write_txn = txn.write_txn().ok_or_else(internal)?;
        // SCHEMA 配下は、作成先の生存・USAGE・CREATE を write txn 上で判定し直す（同じ Tx の変更と別セッションの確定を
        // 反映する）。台帳・名前の判定より前に置き、消えた・権限の無い SCHEMA について台帳や表の有無を返さない
        // （`CREATE TABLE` の腕と同じ順）。
        if in_schema {
            self.recheck_schema_creation_in_write_txn(ctx, session, write_txn, stmt.table_name())?;
        }
        // 台帳の照合は表の重複判定より前（再送は `42P07` ではなく `23505`／`22023`）。writer を保持するため、
        // 以降に別の writer が同じ文を commit することはなく、再照合は不要。
        if stmt.operation_id().is_some() {
            crate::sql::exec::precheck_insert_select_ledger(
                &WriteTarget::InTxn(write_txn),
                ctx,
                stmt.table_name(),
                stmt.operation_id(),
                self.ledger_mode,
                &stmt.statement_hash,
            )?;
        }
        // 名前の存在確認は write txn 上で行う（autocommit の早期判定と同じく内側の検証より前）。
        let taken = crate::catalog::relation_name_exists_in(write_txn, stmt.table_name())
            .map_err(|_| internal())?;
        if taken {
            let (outcome, effect) =
                self.ctas_existing_target_in_txn(write_txn, ctx, stmt, false)?;
            if effect == CtasTxnEffect::LedgerOnly {
                // 台帳だけを書いた。`has_writes` を立てないと COMMIT が write txn を破棄して台帳が落ちる（fail-open）。
                txn.mark_written(ctx.tenant_id(), stmt.table_name());
            } else if effect != CtasTxnEffect::Nothing {
                return Err(internal());
            }
            return Ok(SqlOutcome::CreateTableAs(outcome));
        }
        // DDL を積んだ Tx は、内側の検証（`TableLookup for Storage`）が Tx の重ね見を読む前提で動く。張られていない
        // 区間では確定済みカタログで検証してしまうため閉じる（fail-closed）。
        if after_ddl && !crate::sql::txn_overlay::overlay_active(&self.storage) {
            return Err(unsupported(AFTER_DDL_DETAIL));
        }
        // 内側の問い合わせの実カタログ検証と台帳必須モードの `23502`（autocommit の包みと共有）。
        let query = self.validate_ctas_query_for_write(stmt)?;
        let numbering = super::insert_select_exec::select_calls_sequence(session, &query);
        // `42P01`・`42703` をオラクルと同じく先に返すため、形のゲートは検証の後。DDL の印の前なので
        // `ROLLBACK TO` で戻せる状態のまま拒否できる。
        if after_ddl && numbering {
            super::txn_ddl::check_post_ddl_numbering_ctas(txn)?;
        } else if after_ddl {
            super::txn_ddl::check_post_ddl_ctas_inner(
                session,
                &query,
                txn.ddl_schema_changed(),
                crate::sql::allowlist::body_calls_schema_fn(&stmt.query_tokens).any(),
            )?;
        }
        // 内側の `now()` を同じ Tx の他の文と揃える（CTAS は入口の時刻の束縛対象外のため、ここで Tx 開始時刻を張る）。
        // 採番の事前検査も束縛を行うため、検査より前に張る。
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
        // 名前と権限は `WITH NO DATA`・0 行でも確かめる。拒否は DDL の印と最初の採番より前に返す。
        if numbering {
            self.preflight_numbering_query(ctx, session, txn, &query)?;
        }
        let snap = txn.mark_ddl_started();
        let write_txn = txn.write_txn().ok_or_else(internal)?;
        let _owner_guard = self.arm_created_relation_owner(ctx, session, stmt.table_name());
        let (outcome, effect) = if numbering && stmt.with_data() {
            self.create_numbering_table_as_body(ctx, session, txn, stmt, query, after_ddl)?
        } else {
            self.create_table_as_body(write_txn, ctx, session, stmt, query, after_ddl)?
        };
        match effect {
            CtasTxnEffect::Created => {
                // 同じ Tx で空けた名前の作成は `CREATE TABLE` と同じ区分（省くと旧 ACL を読む fail-open）。
                let retake = if after_ddl {
                    self.classify_retake(txn, stmt.table_name(), in_schema)?
                } else {
                    super::txn_ddl::NameRetake::None
                };
                // SCHEMA 配下に作った印（`ROLLBACK TO` で戻さない安全側の印。拡張 Execute の再解決が public の
                // 同名の表へ向く fail-open を防ぐ。`Created` のときだけ立てる）。
                if in_schema {
                    txn.mark_schema_relation_created();
                    // 同じ Tx で足した SCHEMA の配下なら、空でなくなった印を立てる（`CREATE TABLE` と同じ）。
                    if txn.ddl_schema_added() && self.schema_key_added_in_txn(stmt.table_name())? {
                        txn.mark_schema_added_then_populated();
                    }
                }
                txn.mark_ddl_done(retake == super::txn_ddl::NameRetake::Strict, Vec::new());
                if retake == super::txn_ddl::NameRetake::Wired {
                    txn.mark_ddl_recreated();
                }
                // 行を書いた表として記録する（COMMIT 時の検査範囲の導出元。省くと fail-open）。
                txn.mark_written(ctx.tenant_id(), stmt.table_name());
            }
            CtasTxnEffect::LedgerOnly => {
                // 表は作っていない。DDL の印は戻し、台帳が COMMIT で残るよう書き込みだけを記録する。
                txn.restore_ddl_started(snap);
                txn.mark_written(ctx.tenant_id(), stmt.table_name());
            }
            CtasTxnEffect::Nothing => txn.restore_ddl_started(snap),
        }
        Ok(SqlOutcome::CreateTableAs(outcome))
    }
}
