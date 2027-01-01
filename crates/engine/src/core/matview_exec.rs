//! `CREATE MATERIALIZED VIEW`（TABLE-42 (2)(3)）と `REFRESH MATERIALIZED VIEW`（TABLE-42 (1)(3)(4)）の
//! 実行本体。
//!
//! 構文検証は `sql::allowlist`、カタログと文脈単位の実体ストアは `catalog::materialized`、列の確定とセル変換は
//! `sql::matview` が担い、本モジュールは `execute_parsed_in_session_inner` の `CreateMaterializedView` 腕
//! （DDL 権限ゲート通過後）から呼ばれ、それらを **1 つの write txn** に束ねる。autocommit の
//! CREATE ... WITH DATA と REFRESH ... WITH DATA は同じ境界で、定義（または版の更新）・実行者の文脈の評価と書き込み・
//! 他文脈の印だけを 1 つの write txn で行い（Issue #3943・#3944。設計記録
//! `docs/design/matview-materialization-boundary.md` の 3.1・3.5）、他文脈の評価と書き込みは commit 後に
//! 実行器（`matview_executor`）へ積む。失敗時は txn 破棄により定義・印・版・旧実体が commit 前の状態で残る。
//! Tx 内の CREATE も同じ境界で（Issue #3945。3.7）、他文脈の印は Tx の COMMIT の成功後にだけ実行器へ積む。`REFRESH ... WITH NO DATA` は #3948 まで全文脈の旧実体を
//! 同じ txn で消す。
//!
//! 原子性: 書き込みゲート（単一ライタ）を取った write txn を読み取り源（`ReadSource`）としても使い、
//! (1) 本文の出力列の確定、(2) 実行者の文脈の本文評価、(3) 定義と実体・印の書き込み、を同一
//! スナップショット上で行う。評価で失敗（行数超過・変換失敗・文脈数超過）しても commit 前に txn を破棄するため、
//! 定義も実体も印も残らない。
//!
//! テナント境界（P0）: 各文脈の実体は、その文脈の `PolicyContext` で既存の実行経路（RLS の暗黙適用）を通して
//! 評価する。実体化対象の文脈は認証構成から導出した集合（未設定なら作成セッションの文脈のみ）で、クライアントの
//! 申告値は使わない。成功応答の行数は作成セッション自身の文脈ぶんだけで、他文脈の件数は合算しない。
//! 評価中は書き込みゲートを保持するため、文脈ごとの行数上限（`--max-result-rows`）と文脈数上限
//! （`MAX_MATVIEW_CONTEXTS`）で有界にする。

use super::matview_subject::{AuthorizedRefresh, BodySubject, OwnerSelectCheck, SubjectError};
use super::EngineCore;
use crate::catalog::materialized::lineage::MatviewLineage;
use crate::catalog::materialized::materialization_marks::{
    remove_superseded_mark_in_txn, stamp_pending_mark_in_txn,
};
use crate::catalog::materialized::{
    begin_streamed_create_in_txn, finish_streamed_create_in_txn, finish_streamed_refresh_in_txn,
    replace_context_entity_in_txn, write_context_entity_in_txn, ContextKey, MaterializedViewDef,
    MAX_MATVIEW_CONTEXTS,
};
use crate::catalog::CatalogError;
use crate::policy::PolicyContext;
use crate::result_limits::ResultLimits;
use crate::row_codec::Value;
use crate::sql::allowlist::{
    classify_view_body, validate_sql_tokens, SqlSurfaceError, Statement,
    ValidatedCreateMaterializedView, ValidatedRefreshMaterializedView, ViewBodyCheck, ViewBodyKind,
};
use crate::sql::ddl::{
    map_create_matview_error, map_refresh_matview_error, CreateMaterializedViewOutcome,
    RefreshMaterializedViewOutcome,
};
use crate::sql::lexer::{Keyword, Token};
use crate::sql::mode::SessionState;
use crate::sql::privilege_gate::view_body::require_relation_view_bodies;
use crate::storage::writer_use::WriterUse;

/// 共有の本体（`create_materialized_view_body`・`refresh_materialized_view_body`）へ渡す、実体化対象の
/// 文脈の出所。autocommit と Tx で第 2 の実装を作らずに、Tx だけ認可済みの文脈を要求するための型。
pub(super) enum MatviewTargets {
    /// autocommit の包み（`execute_*_materialized_view`）が渡す。本体が `materialization_contexts_for` で
    /// 従来どおり解決する（包含の検査も、期限・切断の追加の確認も行わない）。CREATE は #3944 から、実行者の文脈だけを
    /// 評価・書き込みし、他文脈は評価せず印を立てて commit 後のジョブへ回す（他文脈の評価失敗・期限切れは実行者の文に
    /// 現れない）。
    /// 不変条件: [`AutocommitToken`] の中身はこのモジュールの外から作れないため、Tx の入口はこの variant を
    /// 構築できない（Tx で検査を飛ばせない）。
    Autocommit(AutocommitToken),
    /// Tx の入口（`core/txn_matview_ddl.rs`）が [`EngineCore::authorize_txn_matview_targets`] で解決・
    /// 認可（#3629）した文脈。本体はこの値を再解決せずそのまま使うため、Tx で検査を飛ばせない。
    Authorized(AuthorizedContexts),
}

/// 認可済みの実体化対象の文脈。中身（フィールド）が非公開で、[`EngineCore::authorize_txn_matview_targets`]
/// 以外からは作れない（Tx の入口が認可を経ずに [`MatviewTargets::Authorized`] を作れないようにする）。
pub(super) struct AuthorizedContexts(Vec<PolicyContext>);

/// [`MatviewTargets::Autocommit`] を `matview_exec.rs` の中でだけ作れるようにする印（フィールドが非公開）。
pub(super) struct AutocommitToken(());

impl MatviewTargets {
    /// autocommit の包みだけが使う。
    fn autocommit() -> Self {
        Self::Autocommit(AutocommitToken(()))
    }

    /// Tx 内（認可済み）か。Tx 内でだけ、実行者の文脈の評価に掛かる期限・切断の確認と、最後のカタログ変更後の
    /// 即時確認を行う（他文脈は評価しないため、その確認点は無い）。autocommit は main のまま。
    fn is_in_txn(&self) -> bool {
        matches!(self, Self::Authorized(_))
    }
}

/// REFRESH の版の更新・印の打ち直しが破損でだけ失敗したときの固定文言のエラー（`XX000`）。版・世代・テナント・
/// 他文脈の印の状態を文言に含めない（fail-closed。実行者の結果が変わるのは破損時だけで、他テナントの本文・量に依存しない）。
fn refresh_internal_error() -> SqlSurfaceError {
    SqlSurfaceError::Internal {
        detail: "REFRESH MATERIALIZED VIEW failed".to_string(),
    }
}

/// `CREATE MATERIALIZED VIEW` の固定文言の内部エラー（`XX000`）。世代・版・テナント・印の状態を含めない。
fn create_internal_error() -> SqlSurfaceError {
    SqlSurfaceError::Internal {
        detail: "CREATE MATERIALIZED VIEW failed".to_string(),
    }
}

/// 本文の束縛の読み取り源。`Writer` は同じ Tx で関係の DDL を積んだ後の経路で、確定済みカタログを読まない。
#[derive(Clone, Copy)]
pub(super) enum MatviewBinding<'a> {
    Committed,
    Writer(&'a redb::WriteTransaction),
}

/// 束縛済みの CREATE（出力列と評価計画）。[`EngineCore::prepare_create_matview`] だけが作る。
pub(super) struct PreparedCreate {
    columns: Vec<crate::catalog::ColumnDef>,
    plan: EvalPlan,
}

impl PreparedCreate {
    /// 評価に使う束縛済みの読み取り文（DDL 後の形のゲートが見る）。
    pub(super) fn stmt(&self) -> &Statement {
        &self.plan.stmt
    }
}

/// `create_materialized_view_body` の戻り値。`enqueue` は autocommit の包みが commit の成功後に（Tx は COMMIT の成功後に）実行器へ
/// 積む版（他文脈へ印を立てたときだけ `Some`。Tx の入口は COMMIT の成功後にだけ積むよう保留する）。
pub(super) struct CreateBody {
    pub(super) outcome: CreateMaterializedViewOutcome,
    pub(super) enqueue: Option<MatviewLineage>,
}

/// `refresh_materialized_view_body` の戻り値。`enqueue` の扱いは [`CreateBody`] と同じ。
pub(super) struct RefreshBody {
    pub(super) outcome: RefreshMaterializedViewOutcome,
    pub(super) enqueue: Option<MatviewLineage>,
}

/// 実行可能な本文 1 件と、その評価に渡す結果行数上限。
pub(super) struct EvalPlan {
    pub(super) stmt: Statement,
    limits: ResultLimits,
    /// 1 文脈あたりの行数上限（超過は `54000`）。
    pub(super) cap: usize,
}

/// `eval_matview_body_for` の上限と中断確認の指定（引数の数を抑えるための束ね）。
/// `cap` は文脈ごとの行数上限、`interruptible` は変換ループの行ごとの中断確認の有無
/// （Tx 内の CREATE だけ真。Issue #3555）。
#[derive(Clone, Copy)]
pub(super) struct EvalLimits {
    pub(super) cap: usize,
    pub(super) interruptible: bool,
}

impl EngineCore {
    /// 実体化の対象文脈を解決する（`CREATE`〔本 Issue〕と後続の `REFRESH`〔#1665〕が共有する）。
    /// 注入済みの集合があればそれを、無ければ作成/更新したセッションの文脈だけを返す。
    /// 文脈数が [`MAX_MATVIEW_CONTEXTS`] を超えたら `54000`（確保・評価の前に検査する）。
    ///
    /// `matview_name` が SCHEMA 配下の内部キー（`#<id>.<name>`。Issue #3287）のときは、テナントの
    /// SCHEMA は自テナントの名前解決でしか到達できないため、作成・更新者と同じ `tenant_id` の文脈だけに
    /// 絞る（可視性の違う文脈は残す）。他テナントの文脈で本文を評価して他テナントの ContextKey の実体を
    /// 書く不要な経路を作らない（テナント境界の多層防御）。`public` の matview は従来どおり。
    pub(super) fn materialization_contexts_for(
        &self,
        creator: &PolicyContext,
        matview_name: &str,
    ) -> Result<Vec<PolicyContext>, SqlSurfaceError> {
        let contexts: Vec<PolicyContext> = match &self.materialization_contexts {
            Some(list) => {
                if list.len() > MAX_MATVIEW_CONTEXTS {
                    return Err(SqlSurfaceError::payload_too_large(
                        "too many materialized view contexts",
                    ));
                }
                list.as_ref().clone()
            }
            None => vec![creator.clone()],
        };
        if matview_name.starts_with('#') {
            return Ok(contexts
                .into_iter()
                .filter(|c| c.tenant_id() == creator.tenant_id())
                .collect());
        }
        Ok(contexts)
    }

    /// 明示・暗黙 Tx の入口（`core/txn_matview_ddl.rs`）が、`CREATE MATERIALIZED VIEW`（
    /// `WITH NO DATA`・`IF NOT EXISTS` を含む全形）の実行前に、実体化対象の文脈を解決して認可する
    /// （#3629 の判断。P0。autocommit は対象外。分離した実行境界で、#3632 で決定）。対象のどの文脈についても、実行者が
    /// その文脈の見える行をすべて見られる（同一テナントで可視性が包含される）場合に限り受理し、満たさなければ
    /// 固定文言の `42501` を返す。判定は注入された文脈の集合と実行者の値だけで決まり、文の対象名・存在・
    /// 本文・データに依存しないため、名前の有無で応答が変わらない。入口が名前の存在判定
    /// （`IF [NOT] EXISTS` の no-op を含む）・カタログ読み取り・旧実体の削除と、明示 Tx の writer の取得より前に
    /// 呼ぶので（暗黙 Tx は main の既存の契約で開始時に writer を取るため、競合時の `55P03` が先になる）、他テナントの
    /// 非公開行に依存する評価量・削除量が、実行者の文の成否・所要時間・期限超過（`57014`・`54000`）に表れない
    /// （fail-closed）。エラーに対象文脈のテナント・件数を含めない。
    pub(super) fn authorize_txn_matview_targets(
        &self,
        executor: &PolicyContext,
        matview_name: &str,
    ) -> Result<MatviewTargets, SqlSurfaceError> {
        self.require_matview_targets_covered(executor, matview_name)?;
        let contexts = self.materialization_contexts_for(executor, matview_name)?;
        Ok(MatviewTargets::Authorized(AuthorizedContexts(contexts)))
    }

    /// 実体化対象のすべての文脈を実行者が包含しなければ、固定文言の `42501` を返す（P0。判定は注入された文脈の集合と
    /// 実行者の値だけで決まり、名前の存在・データに依存しない）。Tx の `DROP MATERIALIZED VIEW` は各名前についてこれだけを呼ぶ。
    pub(super) fn require_matview_targets_covered(
        &self,
        executor: &PolicyContext,
        matview_name: &str,
    ) -> Result<(), SqlSurfaceError> {
        // 包含の判定を文脈数の上限検査（`materialization_contexts_for` の `54000`）より先に行う（包含しない
        // 実行者へは、注入数が上限を超える構成でも、全形で固定の `42501` を返す。最初の外れで打ち切り、
        // 参照のまま走査して確保しない）。SCHEMA 配下の絞り込みは `materialization_contexts_for` と同じ。
        let injected: &[PolicyContext] = match &self.materialization_contexts {
            Some(list) => list.as_slice(),
            None => std::slice::from_ref(executor),
        };
        let schema_scoped = matview_name.starts_with('#');
        let covered = injected
            .iter()
            .filter(|c| !schema_scoped || c.tenant_id() == executor.tenant_id())
            .all(|c| executor.covers_all_visible_to(c));
        if covered {
            Ok(())
        } else {
            Err(SqlSurfaceError::InsufficientPrivilege)
        }
    }

    /// 本文（格納形）を、文脈ごとに実行できる 1 つの読み取り文へ変える。1 文脈あたりの行数上限
    /// （`--max-result-rows`。算出は共有の `write_input_cap`・SQL-34・Issue #2212）も併せて決める。
    /// 単純形は、まず `LIMIT` を足さずに検証し、読み取り経路の暗黙上限（#1796）が受ける形なら設定値
    /// そのものを上限とする。受理されない形だけ `LIMIT cap+1` を注入して超過を検出する
    /// （ハード上限の 1 つ手前へ丸める）。評価後射影形（集計・LIMIT・JOIN 等）は検証済みの文をそのまま使い、
    /// 評価上限は既定値と `cap+1` の大きい方（設定値を上げれば本文の暗黙上限も上がる）。
    pub(super) fn matview_eval_plan(&self, body_sql: &str) -> Result<EvalPlan, SqlSurfaceError> {
        self.matview_eval_plan_with(&self.storage, body_sql)
    }

    /// [`Self::matview_eval_plan`] の本体。`lookup` が表・ビューの解決先（確定済みカタログか、共有 write txn を読む
    /// [`crate::catalog::ViewWriteSnapshot`]）。
    pub(super) fn matview_eval_plan_with(
        &self,
        lookup: &impl crate::sql::allowlist::TableLookup,
        body_sql: &str,
    ) -> Result<EvalPlan, SqlSurfaceError> {
        let invalid_body = || SqlSurfaceError::Internal {
            detail: "invalid materialized view definition".to_string(),
        };
        let tokens =
            crate::sql::lexer::tokenize_stored_view_body(body_sql).map_err(|_| invalid_body())?;
        match classify_view_body(&tokens, lookup, ViewBodyCheck::Resolved)? {
            ViewBodyKind::Simple(_) => {
                if let Ok(stmt) = validate_sql_tokens(&tokens, lookup) {
                    let c = self.write_input_cap()?;
                    return Ok(EvalPlan {
                        stmt,
                        limits: c.eval_limits,
                        cap: c.cap,
                    });
                }
                let c = self.write_input_cap_injected()?;
                let mut limited = tokens;
                limited.push(Token::Keyword(Keyword::Limit));
                limited.push(Token::Number(c.fetch.to_string()));
                let stmt = validate_sql_tokens(&limited, lookup)?;
                Ok(EvalPlan {
                    stmt,
                    limits: c.eval_limits,
                    cap: c.cap,
                })
            }
            // Issue #3324: 具体化ビューの本文は LATERAL を受理しない（作成時に拒否済み。到達しない）。
            ViewBodyKind::LateralDeferred { .. } => Err(invalid_body()),
            ViewBodyKind::Buffered { stmt, .. } => {
                let c = self.write_input_cap()?;
                Ok(EvalPlan {
                    stmt: *stmt,
                    limits: ResultLimits::new(
                        crate::result_limits::DEFAULT_MAX_RESULT_ROWS.max(c.fetch),
                    ),
                    cap: c.cap,
                })
            }
        }
    }

    /// `CREATE MATERIALIZED VIEW` の自動コミット側の包み（DDL 権限ゲートは呼び出し元が通過済み）。
    /// 書き込みゲートを取った専用の write txn で [`Self::create_materialized_view_body`] を実行し、
    /// commit を 1 回だけ行う。本体は明示・暗黙 Tx（`core/txn_matview_ddl.rs`）と共有する（第 2 の実装を作らない）。
    pub(super) fn execute_create_materialized_view(
        &self,
        creator: &PolicyContext,
        session: &SessionState,
        stmt: &ValidatedCreateMaterializedView,
    ) -> Result<CreateMaterializedViewOutcome, SqlSurfaceError> {
        let skipped = CreateMaterializedViewOutcome {
            skipped: true,
            populated: false,
            own_rows: None,
        };
        // 早期の名前衝突判定（高価な評価の前に抜ける）。最終判定は下の write txn が担う。
        let exists = self
            .storage
            .relation_name_exists(stmt.name())
            .map_err(map_create_matview_error)?;
        if exists {
            return if stmt.if_not_exists() {
                Ok(skipped)
            } else {
                Err(SqlSurfaceError::DuplicateTable {
                    name: stmt.name().to_string(),
                })
            };
        }

        // 書き込みゲート（単一ライタ）を取る。以降の読み取りは、このゲートを保持している間は
        // 他の writer が commit できないため、write txn 開始時点のスナップショットと一致する。
        let write_txn = self
            .storage
            .begin_write_txn_for(WriterUse::Statement)
            .map_err(crate::catalog::convert_storage_error)
            .map_err(map_create_matview_error)?;
        let prepared =
            self.prepare_create_matview(MatviewBinding::Committed, &write_txn, session, stmt)?;
        let CreateBody { outcome, enqueue } = self.create_materialized_view_body(
            &write_txn,
            creator,
            session,
            stmt,
            prepared,
            MatviewTargets::autocommit(),
        )?;
        if outcome.skipped {
            // 何も書いていない（`IF NOT EXISTS` の競合）。commit せず破棄する。
            return Ok(outcome);
        }
        // 表単位の世代の bump は `create_materialized_view_in_txn` が同じ txn 内で
        // `bump_table_generation_in_txn` により済ませている（commit は唯一のこの 1 回）。
        #[cfg(feature = "test-sync-points")]
        self.storage
            .sync_point(crate::test_sync::SyncPoint::CreateMaterializedViewBeforeCommit);
        crate::recovery::commit_boundary::commit(write_txn)
            .map_err(crate::catalog::convert_storage_error)
            .map_err(map_create_matview_error)?;
        // commit の成功後にだけ積む（O(1)・失敗しない。Issue #3944）。commit 前の失敗・クラッシュでは定義も印も
        // 残らない。commit の成否が不明で印が残った場合は起動時の再開（#3942）が回収する。
        if let Some(lineage) = enqueue {
            self.enqueue_materialization(stmt.name(), lineage);
        }
        Ok(outcome)
    }

    /// `CREATE MATERIALIZED VIEW` の本文の束縛（出力列・評価計画・照合順序の検査）。書き込みは何もしない。
    /// 実体は列照合を運ばないため、非バイト順照合の列を持つ表を読む本文は拒否する（後続の ORDER BY・比較が
    /// バイト順で黙って行われる意味論のずれを作らない）。`WITH NO DATA` でも同じ本文が後で `REFRESH` されるため
    /// 定義時に弾く。`binding` が `Writer` のときは表・ビューの解決を共有 write txn から行う。
    pub(super) fn prepare_create_matview(
        &self,
        binding: MatviewBinding<'_>,
        write_txn: &redb::WriteTransaction,
        session: &SessionState,
        stmt: &ValidatedCreateMaterializedView,
    ) -> Result<PreparedCreate, SqlSurfaceError> {
        let (view_columns, plan) = match binding {
            MatviewBinding::Committed => (
                self.view_output_columns(session, stmt.body_sql(), stmt.column_aliases())?,
                self.matview_eval_plan(stmt.body_sql())?,
            ),
            MatviewBinding::Writer(w) => {
                let lookup = crate::catalog::ViewWriteSnapshot::over(w);
                (
                    self.view_output_columns_with(
                        &lookup,
                        session,
                        stmt.body_sql(),
                        stmt.column_aliases(),
                        None,
                        Some(w),
                    )?,
                    self.matview_eval_plan_with(&lookup, stmt.body_sql())?,
                )
            }
        };
        let columns = crate::sql::matview::column_defs_from_view_columns(&view_columns)?;
        self.check_matview_body_collations(write_txn, &plan.stmt)?;
        Ok(PreparedCreate { columns, plan })
    }

    /// `CREATE MATERIALIZED VIEW` の本体。渡された write txn（自動コミットでは専用、明示・暗黙 Tx では
    /// Tx の共有 txn）へ列の確定・定義と、実行者の文脈の実体と他文脈の印（autocommit・Tx 共通）を
    /// 書く。戻り値の `enqueue` は、印を立てたときだけ `Some`（autocommit の包みが commit の成功後に実行器へ積む）。**commit はしない**（呼び出し元が 1 回だけ行う）。
    /// 失敗時は呼び出し元が txn を破棄する（自動コミット）か Tx を復帰不可にする（Tx）ため、部分書き込みが
    /// 確定する経路は無い。本文の束縛は `prepared`（[`Self::prepare_create_matview`]）が済ませており、同じ Tx で関係の DDL を
    /// 積んだ後は呼び出し元が `MatviewBinding::Writer` で用意する（確定済みカタログを読まない。SQL-80）。
    pub(super) fn create_materialized_view_body(
        &self,
        write_txn: &redb::WriteTransaction,
        creator: &PolicyContext,
        session: &SessionState,
        stmt: &ValidatedCreateMaterializedView,
        prepared: PreparedCreate,
        targets: MatviewTargets,
    ) -> Result<CreateBody, SqlSurfaceError> {
        let in_txn = targets.is_in_txn();
        let skipped = CreateBody {
            outcome: CreateMaterializedViewOutcome {
                skipped: true,
                populated: false,
                own_rows: None,
            },
            enqueue: None,
        };
        let PreparedCreate { columns, plan } = prepared;
        if stmt.with_data() {
            // 作成者は DDL の権限で読むが、本文が読むビューの本文は、そのビューの所有者で判定する（評価しない
            // `WITH NO DATA` は、後の `REFRESH` が判定する）。
            require_relation_view_bodies(
                write_txn,
                creator.tenant_id(),
                session,
                stmt.base_relations(),
            )?;
        }
        let def = MaterializedViewDef {
            name: stmt.name().to_string(),
            base_relations: stmt.base_relations().to_vec(),
            body_sql: stmt.body_sql().to_string(),
            column_aliases: stmt.column_aliases().to_vec(),
            columns: columns.clone(),
            populated: stmt.with_data(),
        };

        let cap = plan.cap;

        // 定義の登録。`WITH DATA` では文脈ごとに評価した直後に同じ write txn へ保存し行値を解放する
        // （全文脈の行をメモリへ蓄積するとピークが文脈数に比例するため）。途中失敗は呼び出し元が
        // txn を破棄して原子性を保つ。
        let mut own_rows: Option<u64> = None;
        let mut enqueue: Option<MatviewLineage> = None;
        match begin_streamed_create_in_txn(write_txn, &def, self.schema_limits.object_counts()) {
            Ok(()) => {}
            Err(CatalogError::TableAlreadyExists(_)) if stmt.if_not_exists() => return Ok(skipped),
            Err(e) => return Err(map_create_matview_error(e)),
        }
        if stmt.with_data() {
            // autocommit・Tx 共通（Issue #3944・#3945。設計記録 3.1・3.7）: 同期で評価・書き込みするのは実行者の
            // 文脈だけ。他文脈は評価せず「待ち」の印だけを同じ txn に書き、commit 後に実行器へ積む
            // （積むのは呼び出し元。Tx は COMMIT の成功後にだけ積む）。
            let contexts = match targets {
                MatviewTargets::Autocommit(_) => {
                    self.materialization_contexts_for(creator, stmt.name())?
                }
                MatviewTargets::Authorized(contexts) => contexts.0,
            };
            let lineage =
                crate::catalog::materialized::lineage::read_lineage_in(write_txn, &def.name)
                    .map_err(|_| create_internal_error())?
                    .filter(|l| l.generation != 0 && l.version != 0)
                    .ok_or_else(create_internal_error)?;
            let creator_key = ContextKey::from_context(creator);
            let mut seen: Vec<ContextKey> = Vec::new();
            let mut stamped = false;
            for ctx in &contexts {
                let key = ContextKey::from_context(ctx);
                if key != creator_key {
                    stamp_pending_mark_in_txn(
                        write_txn,
                        &def.name,
                        lineage,
                        &key,
                        session.time_zone(),
                    )
                    .map_err(|_| create_internal_error())?;
                    stamped = true;
                    continue;
                }
                // Tx 内の期限・切断の確認点は実行者の文脈の評価だけに掛かる（他文脈の評価は無く、
                // 他文脈の期限切れが実行者へ伝わる経路も無い）。
                if in_txn {
                    crate::interrupt::check()?;
                }
                // 実行者の文脈の失敗はそのまま実行者へ返す（txn 破棄・Tx 失敗で定義も印も残らない）。
                let rows = self.eval_matview_body_for(
                    write_txn,
                    ctx,
                    &BodySubject::creator(session),
                    &plan,
                    &columns,
                    EvalLimits {
                        cap,
                        interruptible: in_txn,
                    },
                )?;
                own_rows = Some(rows.len() as u64);
                write_context_entity_in_txn(write_txn, &def, ctx, &rows, &mut seen, cap, in_txn)
                    .map_err(map_create_matview_error)?;
                drop(rows);
            }
            if stamped {
                enqueue = Some(lineage);
            }
        }
        finish_streamed_create_in_txn(write_txn, &def.name).map_err(map_create_matview_error)?;
        // Tx 内のみ: 最後のカタログ変更の後・成功を返す前の即時確認（`WITH NO DATA` を含む。`check` は
        // 間引きで時計・切断を読まない場合があり、最後の書き込み中に期限切れ・切断が生じても成功へ進むため）。
        if in_txn {
            crate::interrupt::check_now()?;
        }
        Ok(CreateBody {
            outcome: CreateMaterializedViewOutcome {
                skipped: false,
                populated: stmt.with_data(),
                own_rows,
            },
            enqueue,
        })
    }

    /// `REFRESH MATERIALIZED VIEW` の実行本体（未束縛・DDL 権限なしの主体は呼び出し元が拒否済み。
    /// TABLE-42 (1)(3)(4)・Issue #1665）。
    ///
    /// 判定順: 占有の前の認可（[`Self::precheck_refresh`]）→ 書き込みゲート → 定義のロードと実行者の認可（[`Self::authorize_refresh_in_txn`]。無ければ `42P01`、
    /// 表・ビュー・索引の名前なら `42809`、権限が無ければ `42501`）→ （`CONCURRENTLY` なら）実行者の文脈が未実体化 `0A000` → 実行者の文脈で一意性が有効な UNIQUE 索引なし `55000`
    /// → 列形状の再検証 → 照合順序 → 実行者の文脈の評価と入れ替え → 他文脈の印の打ち直し
    /// → commit（1 回だけ）。評価の読み取り源と書き込みは同一 write txn で、読み手は MVCC
    /// スナップショットで旧実体を読み続けブロックされない。
    ///
    /// `CONCURRENTLY` は前提検査を通れば非 CONCURRENTLY と同じ経路・同じ結果（差分適用は採らない。
    /// 読み手は MVCC で旧実体を読み続け元からブロックされず、実体の行キーは連番で差分でも振り直しが
    /// 要るため）。
    ///
    /// 失敗方針（fail-closed・テナント境界）: 実行者自身の文脈の評価失敗はそのまま返し、txn 破棄で
    /// 全文脈の旧実体を残す。他の文脈はここでは評価せず、commit 後のジョブが作り直す（成否・所要時間の差から
    /// 他テナントの件数・内容を探れないため）。ジョブが終わるまでと失敗したときは、その文脈の読み取りは旧実体を返し、
    /// 旧実体が無いときだけ `55000`（設計記録: `docs/design/matview-materialization-boundary.md` の 3.5・3.6）。
    pub(super) fn execute_refresh_materialized_view(
        &self,
        refresher: &PolicyContext,
        session: &SessionState,
        stmt: &ValidatedRefreshMaterializedView,
    ) -> Result<RefreshMaterializedViewOutcome, SqlSurfaceError> {
        // 拒否される主体は書き込みの占有を取らない。権威ある判定は占有の後の `authorize_refresh_in_txn`（Issue #4665）。
        self.precheck_refresh(None, refresher, session, stmt)?;
        let write_txn = self
            .storage
            .begin_write_txn_for(WriterUse::Statement)
            .map_err(crate::catalog::convert_storage_error)
            .map_err(map_refresh_matview_error)?;
        let authorized = self.authorize_refresh_in_txn(&write_txn, refresher, session, stmt)?;
        let RefreshBody { outcome, enqueue } = self.refresh_materialized_view_body(
            &write_txn,
            refresher,
            session,
            stmt,
            MatviewTargets::autocommit(),
            authorized,
        )?;
        // 表単位の世代の bump は本体が同じ txn 内で `bump_table_generation_in_txn` により済ませている（commit は唯一のこの 1 回）。
        #[cfg(feature = "test-sync-points")]
        if outcome.populated {
            self.storage
                .sync_point(crate::test_sync::SyncPoint::RefreshMaterializedViewBeforeCommit);
        }
        crate::recovery::commit_boundary::commit(write_txn)
            .map_err(crate::catalog::convert_storage_error)
            .map_err(map_refresh_matview_error)?;
        // commit の成功後にだけ新しい版で積む（O(1)・失敗しない）。commit の成否が不明で印が残った場合は
        // 起動時の再開（#3942）が回収する。
        if let Some(lineage) = enqueue {
            self.enqueue_materialization(stmt.name(), lineage);
        }
        Ok(outcome)
    }

    /// `REFRESH MATERIALIZED VIEW` の本体。渡された write txn（autocommit は専用、Tx は共有）へ版の更新・
    /// 実行者の文脈の入れ替え・他文脈の印を書く。**commit はしない**。失敗時は呼び出し元が txn を破棄する
    /// （autocommit）か Tx を復帰不可にする（Tx）。`enqueue` は他文脈へ印を立てたときだけ `Some`
    /// （Tx は COMMIT の成功後にだけ積む）。Tx 内（`targets` が認可済み）では、実行者の文脈の評価・行ループ・
    /// 最後のカタログ変更後に期限・切断の確認を足す。呼び出し元は write txn の起点と確定済みカタログが一致する状態で呼ぶ。
    /// `authorized` は同じ write txn での認可の結果（定義と所有者）で、認可を経ずに本体を呼ぶ形は書けない（Issue #4665）。
    pub(super) fn refresh_materialized_view_body(
        &self,
        write_txn: &redb::WriteTransaction,
        refresher: &PolicyContext,
        session: &SessionState,
        stmt: &ValidatedRefreshMaterializedView,
        targets: MatviewTargets,
        authorized: AuthorizedRefresh,
    ) -> Result<RefreshBody, SqlSurfaceError> {
        let in_txn = targets.is_in_txn();
        let (def, owner) = authorized.into_parts();

        // CONCURRENTLY の前提検査（TABLE-42 (4)・Issue #1666・#3864）。適格は「実行者の文脈で一意性が
        // 有効な UNIQUE 索引があること」で、読むのは実行者の文脈の状態だけ（他文脈は読まない）。無効・印なしは
        // 55000 で、回復は plain の REFRESH を 1 回。版の更新・旧実体の入れ替えより前に判定する（入れ替えが
        // 状態も消すため）。Err は txn ごと破棄され旧実体が残る。
        // 未実体化（0A000）を適格判定（55000）より先に判定する（PostgreSQL と同順）。
        let refresher_key = ContextKey::from_context(refresher);
        if stmt.concurrently() {
            // 実行者の文脈の実体の有無を点読みで判定する。他文脈の状態は読まない。読めない・
            // decode できない・I/O エラーは受理せず同じ固定文言で拒否する（fail-closed）。
            if !crate::catalog::materialized::context_materialized_in(
                write_txn, &def.name, refresher,
            )
            .unwrap_or(false)
            {
                return Err(SqlSurfaceError::feature_not_supported(
                    "REFRESH MATERIALIZED VIEW CONCURRENTLY cannot be used when the materialized view is not populated",
                ));
            }
            if !crate::catalog::materialized::concurrent_refresh_eligible_in_txn(
                write_txn,
                &def.name,
                &refresher_key,
            )
            .map_err(map_refresh_matview_error)?
            {
                return Err(SqlSurfaceError::MaterializedViewNotRefreshableConcurrently);
            }
        }

        if !stmt.with_data() {
            // WITH NO DATA（TABLE-42。設計記録 3.8・Issue #3948）: 新しい世代へ進めて旧世代の掃除要求を 1 件書くだけ。
            // 評価・実体の削除・印の書き込み・ジョブの起動はしない（他テナントの実体量・文脈数が実行者の所要時間に
            // 乗らない）。commit の後は全文脈が固定文言の 55000 で、既存の印・起動済みのジョブは世代の不一致で捨てられる。
            // 世代・要求の失敗は値を含まない固定文言の内部エラーで txn を破棄する（旧状態が残る）。
            crate::catalog::materialized::retire_generation_for_no_data_in_txn(
                write_txn, &def.name,
            )
            .map_err(|_| refresh_internal_error())?;
            finish_streamed_refresh_in_txn(write_txn, &def, false)
                .map_err(map_refresh_matview_error)?;
            if in_txn {
                crate::interrupt::check_now()?;
            }
            return Ok(RefreshBody {
                outcome: RefreshMaterializedViewOutcome { populated: false },
                enqueue: None,
            });
        }

        // 列形状の再検証。単純形本文の `*` は展開されず保存されるため、基表への `ADD COLUMN` で
        // 出力列が保存済みの列とずれうる。カタログ構造だけに依存しテナントのデータに依存しないため、
        // 実行者へ返しても他テナントの情報は漏れない。ずれたら旧実体を残して拒否する。
        if !self.matview_columns_still_match(session, &def)? {
            return Err(SqlSurfaceError::feature_not_supported(
                "materialized view definition no longer matches its source columns",
            ));
        }

        let plan = self.matview_eval_plan(&def.body_sql)?;
        let cap = plan.cap;
        self.check_matview_body_collations(write_txn, &plan.stmt)?;
        // 評価の主体は実行者ではなく、実行者のテナントに記録された所有者（Issue #4665）。同期で評価するのは実行者の
        // 文脈だけなので、所有者も 1 人に決まる（他文脈はジョブがそれぞれのテナントの所有者で評価する）。
        let subject = self
            .matview_body_subject_in_txn(
                write_txn,
                refresher.tenant_id(),
                owner,
                session.time_zone(),
                &def,
                &plan.stmt,
                if stmt.for_restore {
                    OwnerSelectCheck::SkippedForRestore
                } else {
                    OwnerSelectCheck::Required {
                        executor: Some(session),
                    }
                },
            )
            .map_err(|e| match e {
                SubjectError::Catalog(e) => map_refresh_matview_error(e),
                SubjectError::Denied(e) => e,
            })?;

        let contexts = match targets {
            MatviewTargets::Autocommit(_) => {
                self.materialization_contexts_for(refresher, &def.name)?
            }
            MatviewTargets::Authorized(contexts) => contexts.0,
        };

        // 版を 1 進める（TABLE-42・#3943。設計記録 3.5）。実体の書き込みと印は txn の定義から版を引くので先に行う。
        // 世代 0・版の溢れ・破損は固定文言の内部エラーで txn を破棄する（旧実体・版・印が残る）。
        let lineage =
            crate::catalog::materialized::lineage::bump_version_in_txn(write_txn, &def.name)
                .map_err(|_| refresh_internal_error())?;

        // 同期で入れ替えるのは実行者自身の文脈だけ。他文脈の評価・旧実体の削除はここでは行わない
        // （他テナントの本文・量が実行者の所要時間・成否に乗らない）。
        let mut refresher_in_set = false;
        for ctx in &contexts {
            if ContextKey::from_context(ctx) != refresher_key {
                continue;
            }
            refresher_in_set = true;
            // Tx 内の確認点は実行者の文脈の評価だけに掛かる（他文脈は評価しない）。
            if in_txn {
                crate::interrupt::check()?;
            }
            let rows = self.eval_matview_body_for(
                write_txn,
                ctx,
                &subject,
                &plan,
                &def.columns,
                EvalLimits {
                    cap,
                    interruptible: in_txn,
                },
            )?;
            // 失敗は実行者へそのまま返し txn を破棄する（版・旧実体・印が残る）。
            replace_context_entity_in_txn(write_txn, &def, ctx, &rows, cap, in_txn)
                .map_err(map_refresh_matview_error)?;
            drop(rows);
        }
        if refresher_in_set {
            // 実行者の文脈は同じ txn で実体を入れ替えたので、以前の REFRESH が残した古い版の印は役目を終えている。
            remove_superseded_mark_in_txn(write_txn, &def.name, lineage, &refresher_key)
                .map_err(|_| refresh_internal_error())?;
        }

        // 他文脈は旧実体を残したまま、印を新しい版へ打ち直す（無条件。他文脈の実体・印の中身は読んで判断しない）。
        // 件数は文脈数（上限 MAX_MATVIEW_CONTEXTS）に比例する点の書き込みだけ。失敗は版の更新の直後なので
        // 破損でしか起きない。固定文言で txn を破棄し、文言から他文脈の印の状態を推せないようにする。
        let mut stamped = false;
        for ctx in &contexts {
            let key = ContextKey::from_context(ctx);
            if key == refresher_key {
                continue;
            }
            stamp_pending_mark_in_txn(write_txn, &def.name, lineage, &key, session.time_zone())
                .map_err(|_| refresh_internal_error())?;
            stamped = true;
        }

        finish_streamed_refresh_in_txn(write_txn, &def, true).map_err(map_refresh_matview_error)?;
        // 最後のカタログ変更の後・成功を返す前の即時確認（Tx 内のみ）。
        if in_txn {
            crate::interrupt::check_now()?;
        }
        Ok(RefreshBody {
            outcome: RefreshMaterializedViewOutcome { populated: true },
            enqueue: stamped.then_some(lineage),
        })
    }

    /// 本文の現在の出力列が、保存済みの定義の列と一致するか（REFRESH と 1 文脈の実体化ジョブ〔#3940〕が共有する
    /// 再検証。単純形本文の `*` は展開されず保存されるため、基表への `ADD COLUMN` で出力列がずれうる）。
    /// 確定済みカタログだけを読み、書き手が write txn で何も書く前に呼ぶと write txn の起点と一致する。
    /// 列はカタログ構造だけで決まり、テナントのデータに依存しない。
    pub(super) fn matview_columns_still_match(
        &self,
        session: &SessionState,
        def: &crate::catalog::materialized::MaterializedViewDef,
    ) -> Result<bool, SqlSurfaceError> {
        let view_columns = self.view_output_columns(session, &def.body_sql, &def.column_aliases)?;
        let current = crate::sql::matview::column_defs_from_view_columns(&view_columns)?;
        Ok(current == def.columns)
    }

    /// 非バイト順照合の列を持つ表を本文が読むなら `0A000`（`check_buffered_view_collations` と同じ判定）。
    pub(super) fn check_matview_body_collations(
        &self,
        read_txn: &impl crate::storage::read_source::ReadSource,
        stmt: &Statement,
    ) -> Result<(), SqlSurfaceError> {
        let mut names = Vec::new();
        super::buffered_body_tables(stmt, &mut names);
        let schemas = super::table_schemas_in(read_txn, &names)?;
        let collated = schemas.values().any(|schema| {
            schema
                .columns
                .iter()
                .any(|c| c.collation.is_some_and(|coll| !coll.is_byte_order()))
        });
        if collated {
            return Err(SqlSurfaceError::FeatureNotSupported {
                detail: "this collation is not supported in this expression".to_string(),
            });
        }
        Ok(())
    }

    /// 本文を文脈 `ctx` の `PolicyContext` で、主体 `subject` として評価し、実体の行値へ変換する。行数が `cap` を超えたら
    /// `54000`（文脈ごとに数え、合計では数えない）。`subject` は `TO <ロール>` のポリシーが見るロールを決める
    /// （`ctx` のテナントの所有者。`matview_subject`。Issue #4665）。束縛は本関数を抜けるときに戻る。
    ///
    /// `limits.interruptible` が真のとき、行値への変換ループで行ごとに期限・切断を確認する（Issue #3555）。
    /// 呼び出し元は `create_materialized_view_body`（Tx 内の CREATE のみ真）と
    /// `execute_refresh_materialized_view`（常に偽）。autocommit は従来の確認点のまま（#3632 で決定）。
    /// 検出した `57014`・`54000` は呼び出し元が Tx 内では文脈によらず伝播する。
    pub(super) fn eval_matview_body_for(
        &self,
        read_txn: &impl crate::storage::read_source::ReadSource,
        ctx: &PolicyContext,
        subject: &BodySubject,
        plan: &EvalPlan,
        columns: &[crate::catalog::ColumnDef],
        limits: EvalLimits,
    ) -> Result<Vec<Vec<Value>>, SqlSurfaceError> {
        let EvalLimits { cap, interruptible } = limits;
        // 評価用セッションは UDF・検索モードを引き継がず（本文は UDF に依存できない）、
        // 主体の TimeZone だけを写す。
        let _subject = subject.enter();
        let mut eval_session = SessionState::default();
        eval_session.set_time_zone(subject.time_zone().clone());
        let outcome = self.execute_read_statement_with_limits(
            ctx,
            &mut eval_session,
            plan.stmt.clone(),
            read_txn,
            plan.limits,
            // 評価用セッションはロールを束縛しない。本文の表の `SELECT` は、呼び出し元が評価の前に所有者のロールで
            // 判定済み（`matview_subject`）。
            crate::sql::privilege_gate::deferred::ReadRights::StoredDefinition,
        )?;
        let crate::sql::SqlOutcome::Query(result) = outcome else {
            return Err(SqlSurfaceError::Internal {
                detail: "internal error".to_string(),
            });
        };
        if result.columns.len() != columns.len() {
            return Err(SqlSurfaceError::Internal {
                detail: "materialized view body changed during the statement".to_string(),
            });
        }
        if result.rows.len() > cap {
            return Err(SqlSurfaceError::payload_too_large(
                "materialized view result exceeds the row limit",
            ));
        }
        let mut rows: Vec<Vec<Value>> = Vec::new();
        rows.try_reserve_exact(result.rows.len())
            .map_err(|_| SqlSurfaceError::Internal {
                detail: "internal error".to_string(),
            })?;
        for row in result.rows {
            if interruptible {
                crate::interrupt::check()?;
            }
            if row.cells.len() != columns.len() {
                return Err(SqlSurfaceError::Internal {
                    detail: "materialized view body changed during the statement".to_string(),
                });
            }
            let mut values = Vec::with_capacity(columns.len());
            for (cell, col) in row.cells.into_iter().zip(columns) {
                values.push(crate::sql::matview::cell_to_value(cell, &col.ty)?);
            }
            rows.push(values);
        }
        Ok(rows)
    }
}
