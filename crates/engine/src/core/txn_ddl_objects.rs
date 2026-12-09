//! 明示・暗黙トランザクション内の VIEW・SEQUENCE・SCHEMA・ENUM 型の DDL の実行本体（SQL-80。設計記録:
//! `docs/design/explicit-transaction.md`「明示トランザクション内の DDL の方式」）。
//!
//! `core/txn_ddl.rs` の `execute_table_ddl_in_txn_inner` が、表・索引以外の DDL をここへ委ねる。本体は
//! autocommit と同じ `sql::ddl` の `*_in_txn`（共有 write txn を受け取る）で、第 2 の DDL 実行器は作らない。
//! commit は Tx の COMMIT が 1 回だけ行い、メモリ上の状態は `SessionTransaction::mark_ddl_done` が積んだ
//! commit 後フックだけが変える。
//!
//! 判定順（権限の無い主体へ対象の有無を返さない）: DDL 権限（`42501`）→ 作成先の検査 → 未対応の形の拒否
//! （`0A000`。writer を取る前・カタログを読む前）→ writer の取得（`55P03`・`40001`）→ 作成先の再判定 → DDL 本体。
//! 本体が失敗した Tx は `Failed` になる。
//!
//! 未対応の形（fail-closed の `0A000`）: SCHEMA 配下の関係（内部キー `#<id>.<name>`）の
//! `CREATE OR REPLACE VIEW`（#3701）、matview を道連れにする SCHEMA 配下の `DROP VIEW ... CASCADE`（#3703）。
//! SCHEMA 配下の `CREATE VIEW`・`DROP VIEW`（#4020）、`CREATE SEQUENCE`・`DROP SEQUENCE`（#4021）、`ALTER SEQUENCE`（#4022）・SCHEMA 配下の `DROP TYPE`（#4023）は受理し、SCHEMA の判定は writer 取得後に write txn 上で行う。
//! `ALTER SEQUENCE ... RENAME TO` の後の `nextval`・`setval`、matview を含む SCHEMA の `DROP SCHEMA ... CASCADE`、
//! DDL を積んだ後の一部の `CREATE VIEW`・`CREATE OR REPLACE VIEW`・要素つき `CREATE SCHEMA`
//! （関数・guarded・削除・SCHEMA の DDL の後。`view_precheck_blocked`）。マテリアライズドビューは `core.rs` の入口が `0A000` で拒否する。
//!
//! SEQUENCE の採番状態は非トランザクション性を保つ（ROLLBACK しても採番済みの値は戻らない）。`RESTART` の後の
//! 同じ Tx の採番は共有メモリでなく Tx カーソル（`storage::txn_sequence`）で行い、COMMIT でだけ状態行へ書き戻す。
//! ROLLBACK・失敗・期限切れ・接続断では共有の現在値は変わらない。

use super::txn_ddl::RecreatedKind;
use super::{EngineCore, ParsedSql};
use crate::catalog::ViewCheckOption;
use crate::policy::PolicyContext;
use crate::sql::allowlist::SqlSurfaceError;
use crate::sql::ddl::TxnDropSchema;
use crate::sql::mode::SessionState;
use crate::sql::privilege_gate::{require_ddl, require_ddl_or_owner, DdlStatementKind};
use crate::sql::transaction::SessionTransaction;
use crate::sql::SqlOutcome;

fn internal() -> SqlSurfaceError {
    SqlSurfaceError::Internal {
        detail: "internal error".to_string(),
    }
}

/// DDL を積んだ Tx の `CREATE VIEW`（列別名・CHECK OPTION つき）の本文が、共有 write txn 上でビューまたは
/// マテリアライズドビューを指すか（Issue #3750・SQL-80。呼び出し元は `CreateView` の腕だけ）。
/// 指すなら腕は固定文言の `0A000` で拒否する（ビューの展開は Tx 内で未結線。受け皿は #3693）。判定は
/// カタログの有無だけで決まり、行・ACL・テナント別の状態を読まない。本文を検証できないときは拒否側に倒す。
fn body_reads_a_view_in_txn(
    w: &redb::WriteTransaction,
    stmt: &crate::sql::allowlist::ValidatedCreateView,
) -> Result<bool, SqlSurfaceError> {
    relations_read_a_view_in_txn(w, stmt.body_sql(), stmt.base_relation())
}

/// 本文 `body_sql` と基表 `base_relation` のどれかが、write txn 上でビューまたは matview か。
/// 新旧どちらの定義にも使う。
fn relations_read_a_view_in_txn(
    w: &redb::WriteTransaction,
    body_sql: &str,
    base_relation: &str,
) -> Result<bool, SqlSurfaceError> {
    let mut relations =
        crate::catalog::view_body_relations(body_sql).map_err(|_| SqlSurfaceError::Internal {
            detail: "invalid view definition".to_string(),
        })?;
    relations.push(base_relation.to_string());
    for rel in &relations {
        let is_view = crate::catalog::view_definition_in(w, rel)
            .map_err(|_| internal())?
            .is_some();
        if is_view {
            return Ok(true);
        }
        let is_matview = crate::storage::Storage::materialized_view_definition_in(w, rel)
            .map_err(|_| internal())?
            .is_some();
        if is_matview {
            return Ok(true);
        }
    }
    Ok(false)
}

/// write txn の Describe から見えない・名前の結線が未対応の状態を積んだ Tx か。
/// 真なら、DDL 後の事前検査（VIEW・要素つき `CREATE SCHEMA`）は writer を取る前に固定文言の `0A000` で拒否する。
pub(super) fn view_precheck_blocked(txn: &SessionTransaction<'_>) -> bool {
    txn.has_function_ddl()
        || txn.has_guarded_ddl()
        || txn.ddl_removed()
        || txn.ddl_renamed()
        || txn.ddl_column_renamed()
        || txn.ddl_recreated()
        || txn.ddl_schema_changed()
}

/// 内部キー（`#<id>.<name>`）で表す SCHEMA 配下の関係か（`txn_ddl.rs` の同名の判定と同じ規則）。
fn is_schema_key(name: &str) -> bool {
    name.starts_with('#')
}

fn schema_scoped_unsupported() -> SqlSurfaceError {
    SqlSurfaceError::transaction_feature_not_supported(
        "DDL on relations inside a schema is not supported inside a transaction block yet",
    )
}

impl EngineCore {
    /// 表・索引以外の DDL（本モジュールの冒頭の種別）を、Tx の共有 write txn へ積む。
    /// `execute_table_ddl_in_txn_inner` から呼ばれる。判定順・失敗時の Tx の遷移はモジュールドキュメントのとおり。
    pub(super) fn execute_object_ddl_in_txn_inner<'e>(
        &'e self,
        ctx: &PolicyContext,
        session: &mut SessionState,
        txn: &mut SessionTransaction<'e>,
        parsed: &ParsedSql,
    ) -> Result<SqlOutcome, SqlSurfaceError> {
        match parsed {
            ParsedSql::CreateView(stmt) => {
                require_ddl(session, DdlStatementKind::CreateView)?;
                self.require_creation_target(ctx, session, stmt.public_qualified, stmt.name())?;
                crate::sql::schema_dependency::check_view_body(stmt.name(), stmt.body_sql())?;
                // Issue #4020: SCHEMA 配下の `CREATE VIEW` は受理する（writer 取得後に write txn 上で SCHEMA を判定し直す）。
                // `OR REPLACE` は旧定義の比較・依存ビューの再検証が確定済みカタログを読むため固定文言の `0A000` のまま
                // （受け皿は #3701）。名前が public でも参照先が SCHEMA のキーになる形は `check_view_body` が
                // `42501` で拒否済みで、ここへ来たら不変条件の違反として拒否する（fail-closed）。
                let in_schema = is_schema_key(stmt.name());
                if in_schema && stmt.or_replace() {
                    return Err(schema_scoped_unsupported());
                }
                if !in_schema && is_schema_key(stmt.base_relation()) {
                    return Err(internal());
                }
                if stmt.or_replace() {
                    return self.execute_create_or_replace_view_in_txn(ctx, session, txn, stmt);
                }
                let needs_catalog_precheck = !stmt.column_aliases().is_empty()
                    || !matches!(stmt.check_option(), ViewCheckOption::None);
                // 列別名の突合・`WITH CHECK OPTION` の宣言検査はカタログを読む（Issue #3750・SQL-80）。DDL を
                // 積む前（`!has_ddl`）は writer 保持中の確定済みカタログが write txn の起点と一致するため従来どおり
                // 確定済みカタログで行い、積んだ後は共有 write txn の上で行う（下の `precheck_writer`）。
                // write txn の Describe から見えない・名前の結線が未対応の状態（関数・権限等の guarded・`removed`・
                // SCHEMA の DDL）を積んだ Tx は、確定済みの古い内容で通さず writer を取る前に固定文言で拒否する。
                if needs_catalog_precheck && view_precheck_blocked(txn) {
                    return Err(SqlSurfaceError::transaction_feature_not_supported(
                        "CREATE VIEW with column aliases or CHECK OPTION is not supported after DDL inside a transaction block yet",
                    ));
                }
                txn.ensure_writer(ctx)?;
                if in_schema {
                    let write_txn = txn.write_txn().ok_or_else(internal)?;
                    self.recheck_create_view_schemas_in_write_txn(ctx, session, write_txn, stmt)?;
                } else {
                    self.require_creation_target(ctx, session, stmt.public_qualified, stmt.name())?;
                }
                if needs_catalog_precheck {
                    let after_ddl = txn.has_ddl();
                    // 借用はこのブロックで閉じ、検査の失敗は印を立てる前に返す（`ROLLBACK TO` で復帰できる）。
                    let precheck_writer = if after_ddl {
                        Some(txn.write_txn().ok_or_else(internal)?)
                    } else {
                        None
                    };
                    if let Some(w) = precheck_writer {
                        if body_reads_a_view_in_txn(w, stmt)? {
                            return Err(SqlSurfaceError::transaction_feature_not_supported(
                                "CREATE VIEW with column aliases or CHECK OPTION over a view is not supported after DDL inside a transaction block yet",
                            ));
                        }
                    }
                    self.check_create_view_column_aliases_src(session, stmt, precheck_writer)?;
                    crate::sql::view_check::check_declaration_src(
                        &self.storage,
                        precheck_writer,
                        stmt.name(),
                        crate::catalog::ViewDef {
                            base_relation: stmt.base_relation().to_string(),
                            body_sql: stmt.body_sql().to_string(),
                            column_aliases: stmt.column_aliases().to_vec(),
                            check_option: stmt.check_option(),
                        },
                    )?;
                }
                txn.mark_ddl_started();
                let write_txn = txn.write_txn().ok_or_else(internal)?;
                let _owner_guard = self.arm_created_relation_owner(ctx, session, stmt.name());
                let outcome = crate::sql::ddl::execute_create_view_in_txn(write_txn, stmt)?;
                // Issue #3549: 同じ Tx で消した名前の再作成は厳格側へ倒す（`reuses_dropped_name`）。
                let mut reused = self.reuses_dropped_name(txn, stmt.name())?;
                // Issue #3784: 確定済みのビューを消して作り直す形は結線済み（`recreated`）として受理する。
                let recreated = reused
                    && self.recreate_is_wired(txn, stmt.name(), RecreatedKind::View, in_schema)?;
                if recreated {
                    reused = false;
                }
                if in_schema {
                    // 拡張クエリの Bind が write txn を見ない穴を塞ぐ印（#3607・#3725 と同じ）。
                    txn.mark_schema_relation_created();
                    // Issue #3749: 追加した SCHEMA が空でなくなった印（通常は `check_post_ddl_statement` が先に閉じる）。
                    if txn.ddl_schema_added() && self.schema_key_added_in_txn(stmt.name())? {
                        txn.mark_schema_added_then_populated();
                    }
                }
                txn.mark_ddl_done(reused, Vec::new());
                if recreated {
                    txn.mark_ddl_recreated();
                }
                Ok(SqlOutcome::CreateView(outcome))
            }
            ParsedSql::DropView(stmt) => {
                require_ddl(session, DdlStatementKind::DropView)?;
                // Issue #4020: SCHEMA 配下の `DROP VIEW` は、writer 取得後に SCHEMA の生存・USAGE を write txn 上で判定し直す。
                let in_schema = is_schema_key(stmt.name());
                txn.ensure_writer(ctx)?;
                if in_schema {
                    let write_txn = txn.write_txn().ok_or_else(internal)?;
                    self.recheck_drop_view_schema_in_write_txn(ctx, session, write_txn, stmt)?;
                }
                let snap = txn.mark_ddl_started();
                let write_txn = txn.write_txn().ok_or_else(internal)?;
                let outcome = crate::sql::ddl::execute_drop_view_in_txn(write_txn, stmt)?;
                if outcome.skipped {
                    // `IF EXISTS` で対象が無い no-op は印を巻き戻す。
                    txn.restore_ddl_started(snap);
                }
                // Issue #3720: `DROP VIEW` は `DROP TABLE` と同じく、重ね見が消えた名前を「無い」とする `dropped` で
                // 足りる。ただし CASCADE が matview を道連れにした場合は、`materialized_view_columns` が確定済みカタログ
                // の古い定義を読むため厳格側（`removed`）に倒す（受け皿は #3693）。
                let strict = outcome
                    .cascaded
                    .iter()
                    .any(|o| matches!(o, crate::catalog::CascadedObject::MaterializedView { .. }));
                if in_schema && !outcome.skipped {
                    // Issue #4020: SCHEMA 配下の DROP は常に厳格側（`removed`）に倒す（#3746 の `DROP TABLE` と同じ）。
                    // ACL・所有者・INSTEAD OF トリガを同じ write txn で消すため、確定済みカタログを読む後続を閉じ、
                    // 未修飾名が `public` の同名へ解決されうる後続文も閉じる（`schema_relations_dropped`。受け皿は #3693）。
                    txn.mark_ddl_done(true, Vec::new());
                    txn.mark_schema_relation_dropped();
                } else {
                    txn.mark_ddl_done(!outcome.skipped && strict, Vec::new());
                    if !outcome.skipped && !strict {
                        txn.mark_ddl_dropped();
                    }
                }
                Ok(SqlOutcome::DropView(outcome))
            }
            ParsedSql::CreateSequence(stmt) => {
                require_ddl(session, DdlStatementKind::CreateSequence)?;
                self.require_creation_target(ctx, session, stmt.public_qualified, stmt.name())?;
                // Issue #4021: SCHEMA 配下は writer 取得後に write txn 上で SCHEMA を判定し直す。
                let in_schema = is_schema_key(stmt.name());
                txn.ensure_writer(ctx)?;
                if in_schema {
                    let write_txn = txn.write_txn().ok_or_else(internal)?;
                    self.recheck_create_sequence_schema_in_write_txn(
                        ctx,
                        session,
                        write_txn,
                        stmt.name(),
                    )?;
                } else {
                    self.require_creation_target(ctx, session, stmt.public_qualified, stmt.name())?;
                }
                txn.mark_ddl_started();
                let write_txn = txn.write_txn().ok_or_else(internal)?;
                // 作成者の `SEQUENCES` の既定権限を同じ write txn の初期 ACL へ適用するため、作成の直前に
                // 作成者を予約する（autocommit の腕と同じ）。
                let _owner_guard = self.arm_created_relation_owner(ctx, session, stmt.name());
                let outcome = crate::sql::ddl::execute_create_sequence_in_txn(
                    &self.storage,
                    write_txn,
                    stmt,
                )?;
                // Issue #3549: 同じ Tx で消した名前の再作成は厳格側へ倒す（`reuses_dropped_name`）。
                let mut reused = self.reuses_dropped_name(txn, stmt.name())?;
                // Issue #3784: 確定済みの SEQUENCE を消して作り直す形は結線済み（`recreated`）として受理する。
                let recreated = reused
                    && self.recreate_is_wired(
                        txn,
                        stmt.name(),
                        RecreatedKind::Sequence,
                        in_schema,
                    )?;
                if recreated {
                    reused = false;
                }
                if in_schema {
                    // 拡張クエリの Bind が未修飾名を確定済みカタログで再解決する穴を塞ぐ印（#3607 と同じ）。
                    // 採番は非トランザクションのため、`public` の同名への取り違えは ROLLBACK で戻らない。
                    txn.mark_schema_relation_created();
                    if txn.ddl_schema_added() && self.schema_key_added_in_txn(stmt.name())? {
                        txn.mark_schema_added_then_populated();
                    }
                }
                txn.mark_ddl_done(reused, Vec::new());
                if recreated {
                    txn.mark_ddl_recreated();
                }
                Ok(SqlOutcome::CreateSequence(outcome))
            }
            ParsedSql::DropSequence(stmt) => {
                require_ddl(session, DdlStatementKind::DropSequence)?;
                let in_schema = is_schema_key(stmt.name());
                txn.ensure_writer(ctx)?;
                if in_schema {
                    let write_txn = txn.write_txn().ok_or_else(internal)?;
                    self.recheck_drop_sequence_schema_in_write_txn(
                        ctx,
                        session,
                        write_txn,
                        stmt.name(),
                    )?;
                }
                txn.mark_ddl_started();
                let write_txn = txn.write_txn().ok_or_else(internal)?;
                let (outcome, id) = crate::sql::ddl::execute_drop_sequence_in_txn(write_txn, stmt)?;
                // 採番器の現在値は commit 成功後にだけ捨てる（`vec![id]`）。
                if in_schema {
                    // SCHEMA 配下の DROP は厳格側（`removed`）に倒し、未修飾名が `public` の同名へ解決されうる
                    // 後続も閉じる（#3746・#4020 と同じ。受け皿 #3693）。
                    txn.mark_ddl_done(true, vec![id]);
                    txn.mark_schema_relation_dropped();
                } else {
                    // DROP の後の `nextval`・`setval`・`lastval` は write txn を読む（Issue #3779）ため `removed` にしない。
                    // 同名の再作成は `recreate_is_wired` が種類を照合し、一致しない取り直しは厳格側（`removed`）へ倒す。
                    txn.mark_ddl_done(false, vec![id]);
                    txn.mark_ddl_dropped();
                }
                Ok(SqlOutcome::DropSequence(outcome))
            }
            ParsedSql::AlterSequence(stmt) => {
                require_ddl(session, DdlStatementKind::AlterSequence)?;
                let in_schema = is_schema_key(stmt.name());
                txn.ensure_writer(ctx)?;
                if in_schema {
                    let write_txn = txn.write_txn().ok_or_else(internal)?;
                    self.recheck_alter_sequence_schema_in_write_txn(
                        ctx,
                        session,
                        write_txn,
                        stmt.name(),
                    )?;
                }
                txn.mark_ddl_started();
                let write_txn = txn.write_txn().ok_or_else(internal)?;
                let (outcome, _restarted) = crate::sql::ddl::execute_alter_sequence_in_txn(
                    &self.storage,
                    write_txn,
                    ctx.tenant_id(),
                    stmt,
                )?;
                // RESTART した ID は write txn 単位の Tx カーソルで採番する（`storage::commit_log`。Issue #3702）。
                // 共有メモリの現在値は COMMIT まで古いが、採番は読まない。COMMIT が Tx カーソルを状態行へ書き戻して
                // からメモリを捨て（`commit_active`）、ROLLBACK・失敗・接続断ではメモリを変えない。
                // RESTART を含む `ALTER SEQUENCE` は後続の `nextval`・`setval` を閉じない（同じ文のオプションは
                // write txn の定義へ反映済みで、採番・`setval` の実行本体は定義を write txn から読む）。RESTART の無い
                // オプション変更も同じ（共有メモリのカーソルを write txn の新しい定義で進める。Issue #3779）。
                // `RENAME TO` は、public の SEQUENCE で改名先が確定済みカタログに無い形だけ `renamed`＋`dropped` にとどめる
                // （Issue #3782。旧名は重ね見が「無い」とし、新名は write txn を正として解決する）。それ以外は閉じる（`removed`）。
                let renames = matches!(
                    stmt.action,
                    crate::sql::allowlist::AlterSequenceAction::Rename { .. }
                );
                let wired = match &stmt.action {
                    crate::sql::allowlist::AlterSequenceAction::Rename { new_name }
                        if !in_schema =>
                    {
                        let key = crate::catalog::namespace::sibling_key(stmt.name(), new_name)
                            .map_err(|_| internal())?;
                        self.target_key_is_fresh(&key)?
                    }
                    _ => false,
                };
                txn.mark_ddl_done(renames && !wired, Vec::new());
                if wired {
                    txn.mark_ddl_renamed();
                }
                if renames && in_schema {
                    // 未修飾名が確定済みカタログで `public` の同名へ解決されうる後続を全入口で閉じる
                    // （採番は非トランザクションのため取り違えは ROLLBACK で戻らない。受け皿 #3699・#3693）。
                    txn.mark_schema_relation_dropped();
                }
                Ok(SqlOutcome::AlterSequence(outcome))
            }
            ParsedSql::CreateSchema(stmt) => {
                require_ddl(session, DdlStatementKind::CreateSchema)?;
                if !stmt.elements.is_empty() {
                    // 要素つき作成は SCHEMA と配下の関係を 1 文の中で作る。DDL 後は write txn を読んで解決し、
                    // `view_precheck_blocked` の形だけ `0A000` で拒否する。
                    let outcome =
                        self.execute_create_schema_with_elements_in_txn(ctx, session, txn, stmt)?;
                    return Ok(SqlOutcome::CreateSchema(outcome));
                }
                crate::sql::ddl::precheck_create_schema_in_txn(ctx.tenant_id(), stmt)?;
                txn.ensure_writer(ctx)?;
                // Issue #3315: 名前付きロールは共有 write txn 上で解決する（同じ Tx の CREATE/ALTER ROLE を反映）。
                let owner = {
                    let write_txn = txn.write_txn().ok_or_else(internal)?;
                    crate::sql::owner_ddl::resolve_schema_owner_in_txn(
                        write_txn,
                        ctx.tenant_id(),
                        session,
                        stmt.authorization.as_ref(),
                    )?
                };
                let snap = txn.mark_ddl_started();
                let write_txn = txn.write_txn().ok_or_else(internal)?;
                let (outcome, created) = crate::sql::ddl::execute_create_schema_in_txn(
                    write_txn,
                    ctx.tenant_id(),
                    stmt,
                    owner,
                )?;
                if created {
                    txn.mark_schema_added();
                } else {
                    // `IF NOT EXISTS` で既存の no-op は印を巻き戻す。
                    txn.restore_ddl_started(snap);
                }
                txn.mark_ddl_done(false, Vec::new());
                Ok(SqlOutcome::CreateSchema(outcome))
            }
            ParsedSql::DropSchema(stmt) => {
                let decision = require_ddl_or_owner(session, DdlStatementKind::DropSchema)?;
                crate::sql::ddl::precheck_drop_schema_in_txn(ctx.tenant_id(), stmt)?;
                txn.ensure_writer(ctx)?;
                let snap = txn.mark_ddl_started();
                let write_txn = txn.write_txn().ok_or_else(internal)?;
                let result = crate::sql::ddl::execute_drop_schema_in_txn(
                    &self.storage,
                    write_txn,
                    ctx.tenant_id(),
                    stmt,
                    decision.owner_gate(),
                )?;
                match result {
                    TxnDropSchema::Dropped {
                        sequence_ids,
                        functions_touched,
                    } => {
                        txn.mark_schema_reshaped();
                        if functions_touched {
                            // CASCADE が配下の関数行を消すため、COMMIT 成功後に UDF カタログの世代を進める。
                            txn.mark_function_written(ctx.tenant_id());
                        }
                        // 配下 SEQUENCE のメモリ上の現在値は COMMIT 成功後にだけ捨てる（`evict_dropped`）。
                        txn.mark_ddl_done(false, sequence_ids);
                    }
                    TxnDropSchema::Skipped => {
                        // `IF EXISTS` で不在の no-op は印を巻き戻す。
                        txn.restore_ddl_started(snap);
                        txn.mark_ddl_done(false, Vec::new());
                    }
                    TxnDropSchema::MatviewBlocked => {
                        // 何も書いていない。Tx は `Failed` になる（他の `0A000` と同じ）。
                        txn.restore_ddl_started(snap);
                        return Err(SqlSurfaceError::transaction_feature_not_supported(
                            "DROP SCHEMA CASCADE of a schema with materialized views is not supported inside a transaction block yet",
                        ));
                    }
                }
                Ok(SqlOutcome::DropSchema(
                    crate::sql::ddl::DropSchemaOutcome {},
                ))
            }
            ParsedSql::AlterSchema(stmt) => {
                let decision = require_ddl_or_owner(session, DdlStatementKind::AlterSchema)?;
                crate::sql::ddl::precheck_alter_schema_in_txn(ctx.tenant_id(), stmt)?;
                txn.ensure_writer(ctx)?;
                txn.mark_ddl_started();
                let write_txn = txn.write_txn().ok_or_else(internal)?;
                let outcome = crate::sql::ddl::execute_alter_schema_in_txn(
                    write_txn,
                    ctx.tenant_id(),
                    stmt,
                    decision.owner_gate(),
                )?;
                txn.mark_schema_reshaped();
                txn.mark_ddl_done(false, Vec::new());
                Ok(SqlOutcome::AlterSchema(outcome))
            }
            ParsedSql::CreateType(stmt) => {
                require_ddl(session, DdlStatementKind::CreateType)?;
                // Issue #3749: `schema_added` のみの Tx は、作成先の SCHEMA の照会を共有 write txn から行う（多重防御）。
                self.require_creation_target_with(
                    ctx,
                    session,
                    stmt.public_qualified,
                    stmt.name(),
                    Self::schema_added_writer(txn)?,
                )?;
                let in_schema = is_schema_key(stmt.name());
                // 予約名・ラベル数の上限は writer 取得・印の前に検査する（失敗しても Tx を継続できる）。
                crate::sql::ddl::precheck_create_type_in_txn(stmt, &self.schema_limits)?;
                txn.ensure_writer(ctx)?;
                if in_schema {
                    // Issue #3609: SCHEMA 配下の型は、writer 取得後に作成先の SCHEMA の生存・USAGE・CREATE を
                    // write txn 上で判定し直す（同じ Tx の `GRANT`・`REVOKE` と、BEGIN 以降に確定した別セッションの
                    // 変更を反映する。表の作成先と同じ再判定）。失敗は DDL の印の前に返る。
                    let write_txn = txn.write_txn().ok_or_else(internal)?;
                    self.recheck_schema_creation_in_write_txn(
                        ctx,
                        session,
                        write_txn,
                        stmt.name(),
                    )?;
                } else {
                    let writer = Self::schema_added_writer(txn)?;
                    self.require_creation_target_with(
                        ctx,
                        session,
                        stmt.public_qualified,
                        stmt.name(),
                        writer,
                    )?;
                }
                txn.mark_ddl_started();
                let write_txn = txn.write_txn().ok_or_else(internal)?;
                let outcome = crate::sql::ddl::execute_create_type_in_txn(
                    write_txn,
                    stmt,
                    &self.schema_limits,
                )?;
                if in_schema {
                    // 拡張クエリの Bind が `ALTER TABLE` の型名を確定済みカタログで引く経路を塞ぐ印
                    // （`TxnDdlState::schema_types_created`。受け皿は #3621・#3533）。
                    txn.mark_schema_type_created();
                    // Issue #3749: 追加した SCHEMA が空でなくなった印（後続文を閉じる。`check_post_ddl_statement`）。
                    if txn.ddl_schema_added() && self.schema_key_added_in_txn(stmt.name())? {
                        txn.mark_schema_added_then_populated();
                    }
                }
                txn.mark_ddl_done(false, Vec::new());
                Ok(SqlOutcome::CreateType(outcome))
            }
            ParsedSql::DropType(stmt) => {
                require_ddl(session, DdlStatementKind::DropType)?;
                let in_schema = is_schema_key(stmt.name());
                txn.ensure_writer(ctx)?;
                if in_schema {
                    let write_txn = txn.write_txn().ok_or_else(internal)?;
                    self.recheck_drop_type_schema_in_write_txn(
                        ctx,
                        session,
                        write_txn,
                        stmt.name(),
                    )?;
                }
                let snap = txn.mark_ddl_started();
                let write_txn = txn.write_txn().ok_or_else(internal)?;
                let outcome = crate::sql::ddl::execute_drop_type_in_txn(write_txn, stmt)?;
                if outcome.skipped() {
                    txn.restore_ddl_started(snap);
                }
                // ENUM 型は関係（表・ビュー・SEQUENCE・索引）と名前空間が別で、後続の型名の解決は
                // 共有 write txn を読む（Issue #3781）。`removed` も `dropped` も立てない（`CREATE TYPE` と同じ）。
                // `dropped` は関係名・SEQUENCE 名の再作成検出にしか使われず、立てても得るものが無い。
                txn.mark_ddl_done(false, Vec::new());
                Ok(SqlOutcome::DropType(outcome))
            }
            // 呼び出し元が上の種別だけを渡す。到達したら fail-closed。
            _ => Err(internal()),
        }
    }

    /// `CREATE OR REPLACE VIEW` を共有 write txn へ積む（`CreateView` の腕から呼ばれる。SQL-80）。
    /// - DDL を積んでいない Tx: 確定済みカタログで検査する（writer 保持中は write txn の起点と一致）。
    /// - DDL を積んだ Tx: writer 取得後に write txn 上で検査し、失敗は `mark_ddl_started` の前に返す。
    /// - 関数・guarded・`removed`・SCHEMA の DDL の後は固定文言の `0A000`（受け皿は #3713・#3693）。
    fn execute_create_or_replace_view_in_txn<'e>(
        &'e self,
        ctx: &PolicyContext,
        session: &mut SessionState,
        txn: &mut SessionTransaction<'e>,
        stmt: &crate::sql::allowlist::ValidatedCreateView,
    ) -> Result<SqlOutcome, SqlSurfaceError> {
        if view_precheck_blocked(txn) {
            return Err(SqlSurfaceError::transaction_feature_not_supported(
                "CREATE OR REPLACE VIEW is not supported after DDL inside a transaction block yet",
            ));
        }
        if txn.has_ddl() {
            return self.replace_view_after_ddl(ctx, session, txn, stmt);
        }
        txn.ensure_writer(ctx)?;
        self.require_creation_target(ctx, session, stmt.public_qualified, stmt.name())?;
        self.check_create_view_column_aliases(session, stmt)?;
        // 新定義による循環（`42P17`）は、宣言検査より先に判定する（autocommit の腕と同じ順序）。
        if self
            .storage
            .view_definition(stmt.name())
            .map_err(crate::sql::ddl::map_replace_view_error)?
            .is_some()
            && self
                .storage
                .view_body_reaches_self(stmt.name(), stmt.body_sql())
                .map_err(crate::sql::ddl::map_replace_view_error)?
        {
            return Err(crate::sql::ddl::map_replace_view_error(
                crate::catalog::CatalogError::ViewReferenceCycle(stmt.name().to_string()),
            ));
        }
        crate::sql::view_check::check_declaration_src(
            &self.storage,
            None,
            stmt.name(),
            crate::catalog::ViewDef {
                base_relation: stmt.base_relation().to_string(),
                body_sql: stmt.body_sql().to_string(),
                column_aliases: stmt.column_aliases().to_vec(),
                check_option: stmt.check_option(),
            },
        )?;
        let plan = self.plan_replace_view(session, stmt)?;
        txn.mark_ddl_started();
        let write_txn = txn.write_txn().ok_or_else(internal)?;
        let _owner_guard = self.arm_created_relation_owner(ctx, session, stmt.name());
        let (outcome, replaced) = crate::sql::ddl::execute_create_or_replace_view_in_txn(
            write_txn,
            stmt,
            plan.old.as_ref(),
            plan.fingerprint.as_deref(),
            plan.appends_columns,
        )?;
        // 既存のビューを置換したときは、同じ名前のまま定義が入れ替わるため、後続の読み取り・INSERT を
        // 拒否する側（`removed`）に倒す。新規作成は `CREATE VIEW` と同じ印。
        txn.mark_ddl_done(replaced, Vec::new());
        Ok(SqlOutcome::CreateView(outcome))
    }

    /// DDL を積んだ Tx の `CREATE OR REPLACE VIEW`。検査は共有 write txn 上で行い、失敗は印の前に返す。
    /// 判定の順序と SQLSTATE は、DDL を積んでいない Tx の腕と同じ（列別名 → 循環 → 宣言 → 計画）。
    fn replace_view_after_ddl<'e>(
        &'e self,
        ctx: &PolicyContext,
        session: &mut SessionState,
        txn: &mut SessionTransaction<'e>,
        stmt: &crate::sql::allowlist::ValidatedCreateView,
    ) -> Result<SqlOutcome, SqlSurfaceError> {
        txn.ensure_writer(ctx)?;
        self.require_creation_target(ctx, session, stmt.public_qualified, stmt.name())?;
        // 借用はこのブロックで閉じる。計画は所有値として外へ出す。
        let plan = {
            let w = txn.write_txn().ok_or_else(internal)?;
            self.check_create_view_column_aliases_src(session, stmt, Some(w))?;
            let old = crate::catalog::view_definition_in(w, stmt.name())
                .map_err(crate::sql::ddl::map_replace_view_error)?;
            if old.is_some()
                && crate::catalog::view_body_reaches_self_in(w, stmt.name(), stmt.body_sql())
                    .map_err(crate::sql::ddl::map_replace_view_error)?
            {
                return Err(crate::sql::ddl::map_replace_view_error(
                    crate::catalog::CatalogError::ViewReferenceCycle(stmt.name().to_string()),
                ));
            }
            // ビューの展開は Tx 内で未結線のため、新旧どちらの本文もビューを指すなら拒否する（受け皿は #3826）。
            // 文言は対象名を含まない。
            let reads_view = body_reads_a_view_in_txn(w, stmt)?
                || match &old {
                    Some(o) => relations_read_a_view_in_txn(w, &o.body_sql, &o.base_relation)?,
                    None => false,
                };
            if reads_view {
                return Err(SqlSurfaceError::transaction_feature_not_supported(
                    "CREATE OR REPLACE VIEW over a view is not supported after DDL inside a transaction block yet",
                ));
            }
            crate::sql::view_check::check_declaration_src(
                &self.storage,
                Some(w),
                stmt.name(),
                crate::catalog::ViewDef {
                    base_relation: stmt.base_relation().to_string(),
                    body_sql: stmt.body_sql().to_string(),
                    column_aliases: stmt.column_aliases().to_vec(),
                    check_option: stmt.check_option(),
                },
            )?;
            self.plan_replace_view_src(session, stmt, Some(w))?
        };
        txn.mark_ddl_started();
        let write_txn = txn.write_txn().ok_or_else(internal)?;
        let _owner_guard = self.arm_created_relation_owner(ctx, session, stmt.name());
        let (outcome, replaced) = crate::sql::ddl::execute_create_or_replace_view_in_txn(
            write_txn,
            stmt,
            plan.old.as_ref(),
            plan.fingerprint.as_deref(),
            plan.appends_columns,
        )?;
        // 置換と、同じ Tx で消した名前の再作成は、後続の読み取りを拒否する側（`removed`）に倒す。
        let reused = self.reuses_dropped_name(txn, stmt.name())?;
        txn.mark_ddl_done(replaced || reused, Vec::new());
        Ok(SqlOutcome::CreateView(outcome))
    }
}
