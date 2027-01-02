//! `CREATE TABLE ... AS`（CTAS。SQL-52）の `EngineCore` 側の実行本体。
//!
//! 構文検証は `sql::allowlist`、出力列から列定義を導く純粋関数は `sql::ctas` が担い、本モジュールは
//! `execute_parsed_in_session_inner` の `CreateTableAs` 腕（DDL 権限ゲート・作成先判定の通過後）から呼ばれ、
//! それらを **1 つの write txn** に束ねる。内側に採番を持つ形は暗黙・明示 Tx の経路だけで扱う。実行本体（`create_table_as_body`）は呼び出し元の write txn を受け取り
//! begin も commit もしない。autocommit の包み（`execute_create_table_as`）が writer の取得と commit を担う（Issue #3851）。
//! `USING OPERATION_ID` 付きは台帳の照合（表の重複判定 `42P07` より
//! 前）を行い、記録は表の作成と同じ commit に入れる。台帳必須モード（`Ledgered`）で `operation_id` 無しの
//! `WITH DATA` は `23502` で拒否する（fail-closed）。
//!
//! 原子性: 書き込みゲート（単一ライタ）を取った write txn を読み取り源にも書き込み先にも使い、
//! (1) 出力列の確定、(2) 表の作成、(3) 内側の問い合わせの評価、(4) 行の投入、を同一スナップショット上で
//! 行って commit は 1 回だけにする。途中で失敗したら commit 前に txn を破棄するため表は残らない。
//! CTAS が作る表は FK・DEFAULT・SEQUENCE を持たないため、DEFERRED の検査が COMMIT へ先送りされることはない。
//!
//! テナント境界（P0）: 内側の問い合わせは書き込むセッションの `PolicyContext` で既存の読み取り経路
//! （RLS を暗黙に適用）にだけ通す。挿入行の所有テナントと可視性は書き込み段が `ctx` と `Private` に固定する。
//! 内側の問い合わせの実カタログでの再検証（`42P01` 等）は DDL 権限ゲートの後に行い、権限の無い主体へ
//! 表の存在を観測させない。評価中は書き込みゲートを保持するため、行数（`--max-result-rows`・
//! `--max-insert-rows`・INDEX-4 のバッチ上限）で有界にする。

use super::routine_call::NumberingGuard;
use super::{EngineCore, ParsedSql};
use crate::catalog::{ColumnDef, ColumnType};
use crate::policy::PolicyContext;
use crate::result_limits::ResultLimits;
use crate::sql::allowlist::{SqlSurfaceError, Statement, ValidatedCreateTableAs};
use crate::sql::ddl::{map_create_table_catalog_error, CreateTableAsOutcome};
use crate::sql::exec::QueryResult;
use crate::sql::mode::SessionState;
use crate::sql::privilege_gate::view_body::require_query_view_bodies;
use crate::sql::transaction::SessionTransaction;
use crate::sql::SqlOutcome;
use crate::storage::writer_use::WriterUse;
use crate::storage::Storage;
use crate::tenant::WriteTarget;

/// 本体が write txn に書いた内容。包みの commit 要否と、Tx 側の DDL 印の判断に使う。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CtasTxnEffect {
    /// 表を作った（DDL の記録と世代 bump 済み）。
    Created,
    /// 既存の表への no-op で、台帳だけを書いた。
    LedgerOnly,
    /// 何も書いていない（commit 不要）。
    Nothing,
}

/// 本体の前段（表の作成まで）の結果。
enum CtasStart {
    /// 表を作らずに終わった（no-op・台帳だけ）。
    Finished(CreateTableAsOutcome, CtasTxnEffect),
    /// 表を作った。行の書き込みと確定が残る。
    TableCreated,
}

/// 文の時刻。外側で束縛済みならそれを使い、無ければ確定して戻り値の区間の間だけ束縛する。
fn ctas_statement_clock() -> Result<
    (
        crate::sql::time_fn::StatementClock,
        Option<crate::sql::time_fn::ClockScope>,
    ),
    SqlSurfaceError,
> {
    if let Some(clock) = crate::sql::time_fn::current_clock() {
        return Ok((clock, None));
    }
    let now = crate::sql::time_fn::now_micros()?;
    let clock = crate::sql::time_fn::StatementClock {
        txn_start_micros: now,
        stmt_start_micros: now,
    };
    Ok((clock, Some(crate::sql::time_fn::ClockScope::enter(clock))))
}

impl EngineCore {
    /// `statement` の出力列と任意の列名リストから CTAS の列定義を導く。
    pub(crate) fn ctas_output_column_defs(
        &self,
        session: &crate::sql::mode::SessionState,
        statement: &Statement,
        column_names: &[String],
        writer: Option<&redb::WriteTransaction>,
    ) -> Result<Vec<ColumnDef>, SqlSurfaceError> {
        // `writer` が `Some`（DDL を積んだ Tx）なら、列の導出は確定済みカタログではなく共有 write txn を読む
        // （結線済みの形だけを受け付け、ほかは `0A000`。世代キャッシュには触れない）。
        let query = ParsedSql::Statement(statement.clone());
        // 列の型の公告だけに使う（値は引かない）。
        let _schema_fn = super::schema_fn_scope::describe_schema_fn_scope(&query);
        let metas = self
            .describe_parsed_in_session_src(
                session,
                &query,
                &crate::sql::parser::LiteralSkip::NONE,
                &[],
                &self.result_limits,
                None,
                None,
                writer,
            )?
            .ok_or_else(|| SqlSurfaceError::Internal {
                detail: "internal error".to_string(),
            })?;
        let outputs = crate::sql::ctas::output_columns_from_metas(metas);
        crate::sql::ctas::derive_ctas_column_defs(&outputs, column_names)
    }

    /// `CREATE TABLE ... AS` の autocommit の包み（SQL-52・Issue #1678・#1679・#3851）。呼び出し元の腕が
    /// DDL 権限ゲートと作成先判定（`require_creation_target`）を通過済みであることが前提。
    ///
    /// 書き込みゲート（write txn）の取得前の判定と、本体 [`Self::create_table_as_body`] の呼び出し、
    /// 効果に応じた commit（1 回だけ）を担う。write txn はどの経路でもちょうど 1 つだけ開く。
    ///
    /// 判定順（決定的）: 台帳の事前照合（`operation_id` 指定時。同じ文の再送は `23505`、別の文は
    /// `22023`）→ 同名の関係の有無（`IF NOT EXISTS` は no-op、無指定は `42P07`）→ 内側の問い合わせの
    /// 実カタログ検証 → 台帳必須モードの `WITH DATA` `23502` → 書き込みゲート取得 → 本体。
    /// 名前の早期判定は最適化で、最終判定（`42P07`）は本体が write txn 上で確定する（V3）。
    pub(super) fn execute_create_table_as(
        &self,
        ctx: &PolicyContext,
        session: &mut SessionState,
        stmt: &ValidatedCreateTableAs,
    ) -> Result<CreateTableAsOutcome, SqlSurfaceError> {
        let internal = || SqlSurfaceError::Internal {
            detail: "internal error".to_string(),
        };
        let operation_id = stmt.operation_id();
        // 台帳の照合は表の重複判定より前に行う（再送は `42P07` ではなく `23505`／`22023`）。
        if operation_id.is_some() {
            crate::sql::exec::precheck_insert_select_ledger(
                &WriteTarget::Autocommit(&self.storage),
                ctx,
                stmt.table_name(),
                operation_id,
                self.ledger_mode,
                &stmt.statement_hash,
            )?;
        }
        // 早期の名前衝突判定（高価な検証・評価の前に抜ける）。最終判定は write txn 上（本体）が担う。
        let exists = self
            .storage
            .relation_name_exists(stmt.table_name())
            .map_err(|_| internal())?;
        if exists {
            if operation_id.is_none() {
                if !stmt.if_not_exists() {
                    return Err(SqlSurfaceError::duplicate_table(
                        stmt.table_name().to_string(),
                    ));
                }
                return Ok(Self::ctas_skipped());
            }
            // `operation_id` 指定時は、事前照合から名前判定までの間に別 writer が同じ文を commit した
            // 場合でも契約（再送は `23505`／別文は `22023`）を保つため、書き込みゲートの中で台帳を
            // 再照合してから確定する。
            let write_txn = self.begin_ctas_write_txn()?;
            let (outcome, effect) =
                self.ctas_existing_target_in_txn(&write_txn, ctx, stmt, true)?;
            return Self::finish_ctas_txn(write_txn, outcome, effect);
        }
        // 誤りのある文は、ゲートを待たずに拒否する。
        self.validate_ctas_query_for_write(stmt)?;

        // 書き込みゲートを取る。以降の読み取りは、このゲートを保持している間は他の writer が commit できない
        // ため、write txn 開始時点のスナップショットと一致する。
        let write_txn = self.begin_ctas_write_txn()?;
        // ビューは、ゲートを取った後の定義で展開して実行する。本体の判定（`require_query_view_bodies`）も同じ定義を見るので、
        // 実行する本文は必ず判定済みになる（SQL-40・Issue #4693）。
        let query = self.validate_ctas_query_for_write(stmt)?;
        let (outcome, effect) =
            self.create_table_as_body(&write_txn, ctx, session, stmt, query, false)?;
        Self::finish_ctas_txn(write_txn, outcome, effect)
    }

    /// 内側の問い合わせの実カタログでの検証と、台帳必須モードの `23502` 判定。autocommit の包みは、書き込みゲートの
    /// 取得の前（誤りを待たずに返す）と後（結果を実行する）に呼ぶ。autocommit の包みと Tx 内の入口（`core/txn_ctas.rs`）が共有する（第 2 の実装を作らない）。
    ///
    /// 構文段は構造だけを検証したため、実カタログでの検証（`42P01` 等）はここで行う。台帳必須モードでは
    /// `operation_id` 無しの行投入を書き込みの前に拒否する（`WITH NO DATA` は行を書かないため対象外。
    /// 落とすと台帳なしで行が書かれる fail-open になる）。
    pub(super) fn validate_ctas_query_for_write(
        &self,
        stmt: &ValidatedCreateTableAs,
    ) -> Result<Statement, SqlSurfaceError> {
        let query = crate::sql::allowlist::validate_sql_tokens_with_subquery_ctx_limits(
            &stmt.query_tokens,
            &self.storage,
            0,
            self.nesting_limits,
        )?;
        crate::sql::allowlist::require_row_query_statement(&query, "CREATE TABLE AS")?;
        if stmt.with_data() {
            self.ledger_mode
                .resolve(stmt.operation_id())
                .map_err(|_| SqlSurfaceError::MissingOperationId)?;
        }
        Ok(query)
    }

    /// 何も書かずに終わる（`IF NOT EXISTS` の no-op）ときの結果。
    fn ctas_skipped() -> CreateTableAsOutcome {
        CreateTableAsOutcome {
            skipped: true,
            populated: false,
            rows: None,
        }
    }

    /// 包みが書き込みゲートを取る（失敗は CTAS のカタログ系エラー写像へ）。
    fn begin_ctas_write_txn(&self) -> Result<crate::storage::GatedWriteTxn, SqlSurfaceError> {
        self.storage
            .begin_write_txn_for(WriterUse::Statement)
            .map_err(crate::catalog::convert_storage_error)
            .map_err(map_create_table_catalog_error)
    }

    /// 本体の効果に応じて commit（1 回だけ）か破棄を行う。`Nothing` は何も書いていないため commit せず破棄する。
    fn finish_ctas_txn(
        write_txn: crate::storage::GatedWriteTxn,
        outcome: CreateTableAsOutcome,
        effect: CtasTxnEffect,
    ) -> Result<CreateTableAsOutcome, SqlSurfaceError> {
        if effect == CtasTxnEffect::Nothing {
            drop(write_txn);
            return Ok(outcome);
        }
        crate::recovery::commit_boundary::commit(write_txn)
            .map_err(crate::catalog::convert_storage_error)
            .map_err(map_create_table_catalog_error)?;
        Ok(outcome)
    }

    /// CTAS の実行本体（SQL-52・Issue #3851）。呼び出し元の `write_txn` 上で動き、begin も commit もしない。
    /// autocommit の包み [`Self::execute_create_table_as`] が commit を担い、Tx 側（`txn_ctas.rs`）は共有 write txn を渡す。
    ///
    /// 呼び出し前提: 書き込みゲートを保持した write txn で、`query` は実カタログで検証済み。
    /// `after_ddl` が偽のとき `ctas_output_column_defs`・ENUM の解決は確定済みカタログを読む（autocommit と
    /// DDL を積む前の Tx）。真（同じ Tx で DDL を積んだ後。Issue #3860）のときは共有 write txn を読み、
    /// 呼び出し元は重ね見の区間で内側の形を検証済みであること。
    ///
    /// 順序: write txn 内の台帳再照合 → 列定義の導出と検査 → write txn 上の名前の確定（V3。既存なら
    /// [`Self::ctas_existing_target_in_txn`] へ）→ 表の作成 → （`WITH DATA`）評価・投入 → `note_ddl`・世代 bump
    /// （commit の直前に置く契約）。戻り値の効果で commit の要否を呼び出し元へ伝える。失敗した作成の txn は
    /// commit しない（呼び出し元が破棄する）。
    pub(super) fn create_table_as_body(
        &self,
        write_txn: &redb::WriteTransaction,
        ctx: &PolicyContext,
        session: &mut SessionState,
        stmt: &ValidatedCreateTableAs,
        query: Statement,
        after_ddl: bool,
    ) -> Result<(CreateTableAsOutcome, CtasTxnEffect), SqlSurfaceError> {
        // 内側の問い合わせの結果は保存されるので、OID 別名型の解決を使わせない（D2）。
        let _reg_block = crate::sql::reg_resolve::RegBlock::enter();
        if let CtasStart::Finished(outcome, effect) =
            self.create_ctas_table(write_txn, ctx, session, stmt, &query, after_ddl)?
        {
            return Ok((outcome, effect));
        }
        let mut inserted: Option<u64> = None;
        if stmt.with_data() {
            inserted = Some(self.populate_ctas_table(ctx, session, write_txn, stmt, query)?);
        } else if stmt.operation_id().is_some() {
            // 行を書かない経路は台帳だけを記録する（再送が二重作成にならないように）。
            self.record_ctas_ledger_only(ctx, write_txn, stmt)?;
        }
        self.finish_ctas_table(write_txn, stmt, inserted)
    }

    /// 内側に採番を持つ `WITH DATA` の CTAS の実行本体。[`Self::create_table_as_body`] と前段・後段を共有し、
    /// 評価だけを採番つきの経路（Tx の可変借用が要る）にする。
    /// - 前提: writer 取得済みの Tx で、呼び出し元が採番の名前と権限を事前に確かめていること
    /// - 順序: 表の作成 → 残りの走査 → 行数の上限（`54000`）→ 採番 → 書き込み。採番した値は戻らない
    pub(super) fn create_numbering_table_as_body<'e>(
        &'e self,
        ctx: &PolicyContext,
        session: &mut SessionState,
        txn: &mut SessionTransaction<'e>,
        stmt: &ValidatedCreateTableAs,
        query: Statement,
        after_ddl: bool,
    ) -> Result<(CreateTableAsOutcome, CtasTxnEffect), SqlSurfaceError> {
        let internal = || SqlSurfaceError::Internal {
            detail: "internal error".to_string(),
        };
        let _reg_block = crate::sql::reg_resolve::RegBlock::enter();
        let write_txn = txn.write_txn().ok_or_else(internal)?;
        if let CtasStart::Finished(outcome, effect) =
            self.create_ctas_table(write_txn, ctx, session, stmt, &query, after_ddl)?
        {
            return Ok((outcome, effect));
        }
        let (clock, _clock_scope) = ctas_statement_clock()?;
        let (cap, _) = self.ctas_input_row_limit()?;
        let check_rows = |rows: usize| {
            Self::check_ctas_input_rows(rows, cap)?;
            self.check_insert_row_count_limit(rows)?;
            self.validate_row_count_chunk_limit(rows)
        };
        let guard = NumberingGuard {
            forbidden_sequence: None,
            check_rows: &check_rows,
        };
        let outcome = match &query {
            Statement::Scan(v) => {
                self.execute_scan_with_sequences_guarded(ctx, session, txn, v, None, Some(&guard))?
            }
            Statement::ConstSelect(v) => {
                self.execute_const_select_guarded(ctx, session, txn, v, Some(&guard))?
            }
            _ => return Err(internal()),
        };
        let write_txn = txn.write_txn().ok_or_else(internal)?;
        let inserted = self.write_ctas_rows(ctx, write_txn, stmt, outcome, clock)?;
        self.finish_ctas_table(write_txn, stmt, Some(inserted))
    }

    /// 本体の前段: 台帳の再照合・列定義の導出と検査・名前の確定・表の作成。行は書かない。
    fn create_ctas_table(
        &self,
        write_txn: &redb::WriteTransaction,
        ctx: &PolicyContext,
        session: &mut SessionState,
        stmt: &ValidatedCreateTableAs,
        query: &Statement,
        after_ddl: bool,
    ) -> Result<CtasStart, SqlSurfaceError> {
        let operation_id = stmt.operation_id();
        // ゲート待ちの間に同じ文が先に commit した場合（TOCTOU）も `42P07` ではなく `23505` にする。
        if operation_id.is_some() {
            crate::sql::exec::precheck_insert_select_ledger(
                &WriteTarget::InTxn(write_txn),
                ctx,
                stmt.table_name(),
                operation_id,
                self.ledger_mode,
                &stmt.statement_hash,
            )?;
        }

        let columns = self.ctas_output_column_defs(
            session,
            query,
            stmt.column_names(),
            after_ddl.then_some(write_txn),
        )?;
        let validated = crate::sql::ctas::ctas_validated_create_table(
            stmt.table_name().to_string(),
            stmt.if_not_exists(),
            stmt.public_qualified,
            columns,
        );
        crate::sql::schema_dependency::check_create_table(&validated)?;
        let enum_exists = crate::storage::read_source::TableExistenceCache::default();
        let enum_source = if after_ddl {
            crate::sql::ddl::EnumTypeSource::WriteTxn(write_txn, &enum_exists)
        } else {
            crate::sql::ddl::EnumTypeSource::Committed(&self.storage)
        };
        let schema = crate::sql::ddl::build_table_schema_with(
            Some(enum_source),
            &validated,
            &self.schema_limits,
        )?;
        // 配列列は代入変換が未対応で、0 行のときだけ成功する結果のぶれを避けるため、評価の前に決定的に拒否する。
        if stmt.with_data()
            && schema
                .columns
                .iter()
                .any(|c| matches!(c.ty, ColumnType::Array(_)))
        {
            return Err(SqlSurfaceError::feature_not_supported(
                "CREATE TABLE AS does not support array columns",
            ));
        }
        // 作った表は列の照合順序を引き継がないため、非バイト順照合の列を持つ表を読む問い合わせは拒否する。
        self.check_matview_body_collations(write_txn, query)?;

        // write txn 上の名前の確定（V3）。早期判定を通った後に別 writer が作った場合もここで拾う。
        let name_taken = crate::catalog::relation_name_exists_in(write_txn, stmt.table_name())
            .map_err(|_| SqlSurfaceError::Internal {
                detail: "internal error".to_string(),
            })?;
        if name_taken {
            let (outcome, effect) =
                self.ctas_existing_target_in_txn(write_txn, ctx, stmt, false)?;
            return Ok(CtasStart::Finished(outcome, effect));
        }
        if stmt.with_data() {
            // 実行者は DDL の権限で読むが、問い合わせが読むビューの本文は、そのビューの所有者で判定する（行を読まない
            // `WITH NO DATA` は判定しない）。
            require_query_view_bodies(
                write_txn,
                ctx.tenant_id(),
                session,
                &stmt.query_tokens,
                self.nesting_limits,
            )?;
        }

        match Storage::create_table_in_write_txn(write_txn, &schema) {
            Ok(()) => Ok(CtasStart::TableCreated),
            // 名前判定の対象外（SEQUENCE 名など）との衝突に限って来る最終の防波堤。
            Err(crate::catalog::CatalogError::TableAlreadyExists(_)) if stmt.if_not_exists() => {
                if operation_id.is_some() {
                    Err(SqlSurfaceError::Internal {
                        detail: "CREATE TABLE AS target changed concurrently; retry".to_string(),
                    })
                } else {
                    Ok(CtasStart::Finished(
                        Self::ctas_skipped(),
                        CtasTxnEffect::Nothing,
                    ))
                }
            }
            Err(e) => Err(map_create_table_catalog_error(e)),
        }
    }

    /// 行を書かない経路の台帳記録。
    fn record_ctas_ledger_only(
        &self,
        ctx: &PolicyContext,
        write_txn: &redb::WriteTransaction,
        stmt: &ValidatedCreateTableAs,
    ) -> Result<(), SqlSurfaceError> {
        crate::sql::exec::record_insert_select_ledger_only(
            WriteTarget::InTxn(write_txn),
            ctx,
            stmt.table_name(),
            stmt.operation_id(),
            self.ledger_mode,
            &stmt.statement_hash,
            crate::tenant::LedgerOnlyTriggers::Skip,
        )
    }

    /// 本体の後段: DDL の記録と世代 bump。
    fn finish_ctas_table(
        &self,
        write_txn: &redb::WriteTransaction,
        stmt: &ValidatedCreateTableAs,
        inserted: Option<u64>,
    ) -> Result<(CreateTableAsOutcome, CtasTxnEffect), SqlSurfaceError> {
        // 表の作成の世代 bump は commit の直前に行う（`commit_boundary::commit` の悉皆検査の契約）。
        // commit 記録（SQL-38・Issue #2404）: スキーマ・カタログ・実体を変える書き込みは DDL として記録する。
        crate::storage::commit_log::note_ddl(write_txn, stmt.table_name());
        crate::catalog::bump_table_generation_in_txn(write_txn, stmt.table_name())
            .map_err(map_create_table_catalog_error)?;
        Ok((
            CreateTableAsOutcome {
                skipped: false,
                populated: stmt.with_data(),
                rows: inserted,
            },
            CtasTxnEffect::Created,
        ))
    }

    /// 作成先の名前が既にある場合の確定（`42P07`・no-op・台帳だけの記録）。begin も commit もしない。
    /// 包み（早期判定で在り `operation_id` 指定時）と本体（write txn 上の確定）から呼ばれる。
    ///
    /// `recheck_ledger` は write txn 内の台帳再照合の要否（本体からは照合済みのため偽）。並行 DROP で名前が
    /// 消えていれば fail-closed で再試行可能なエラーにする。`IF NOT EXISTS` ＋ `operation_id` で対象が表なら
    /// 台帳だけを記録し（`LedgerOnly`）、ビュー・索引は記録しない（台帳の寿命は表の DROP にのみ紐づくため）。
    pub(super) fn ctas_existing_target_in_txn(
        &self,
        write_txn: &redb::WriteTransaction,
        ctx: &PolicyContext,
        stmt: &ValidatedCreateTableAs,
        recheck_ledger: bool,
    ) -> Result<(CreateTableAsOutcome, CtasTxnEffect), SqlSurfaceError> {
        let operation_id = stmt.operation_id();
        if recheck_ledger && operation_id.is_some() {
            crate::sql::exec::precheck_insert_select_ledger(
                &WriteTarget::InTxn(write_txn),
                ctx,
                stmt.table_name(),
                operation_id,
                self.ledger_mode,
                &stmt.statement_hash,
            )?;
        }
        // 書き込みゲートを保持している間は他の writer が commit できないため、この確認は txn と一致する。
        let still_exists = crate::catalog::relation_name_exists_in(write_txn, stmt.table_name())
            .map_err(|_| SqlSurfaceError::Internal {
                detail: "internal error".to_string(),
            })?;
        if !still_exists && operation_id.is_some() {
            // 並行 DROP で消えた。クライアントの再送で通常の作成になる。
            return Err(SqlSurfaceError::Internal {
                detail: "CREATE TABLE AS target changed concurrently; retry".to_string(),
            });
        }
        if !stmt.if_not_exists() {
            return Err(SqlSurfaceError::duplicate_table(
                stmt.table_name().to_string(),
            ));
        }
        if operation_id.is_none() {
            return Ok((Self::ctas_skipped(), CtasTxnEffect::Nothing));
        }
        // 表以外（ビュー・索引）への no-op は台帳を記録しない。DROP VIEW 等は台帳を削除しないため、
        // 記録すると DROP 後の再送が対象不在のまま `23505` になる。
        match crate::catalog::get_table_schema_in_txn(write_txn, stmt.table_name()) {
            Ok(_) => {}
            Err(crate::catalog::CatalogError::TableNotFound(_)) => {
                return Ok((Self::ctas_skipped(), CtasTxnEffect::Nothing));
            }
            Err(_) => {
                return Err(SqlSurfaceError::Internal {
                    detail: "internal error".to_string(),
                })
            }
        }
        crate::sql::exec::record_insert_select_ledger_only(
            WriteTarget::InTxn(write_txn),
            ctx,
            stmt.table_name(),
            operation_id,
            self.ledger_mode,
            &stmt.statement_hash,
            crate::tenant::LedgerOnlyTriggers::Skip,
        )?;
        Ok((Self::ctas_skipped(), CtasTxnEffect::LedgerOnly))
    }

    /// CTAS の入力側行数上限（SQL-52 (2)・SQL-34。`--max-result-rows` 由来）。算出は
    /// `INSERT ... SELECT`・MATERIALIZED VIEW・COPY と共有の `write_input_cap`（Issue #2212）。
    /// 内側の文は構文段で検証済みで `LIMIT` を注入しないため、設定値そのものを `cap` にする。
    fn ctas_input_row_limit(&self) -> Result<(usize, ResultLimits), SqlSurfaceError> {
        let c = self.write_input_cap()?;
        Ok((c.cap, c.eval_limits))
    }

    /// 入力を実体化した時点の入力側上限判定（超過は `54000`。書き込みの前に行う）。
    fn check_ctas_input_rows(len: usize, cap: usize) -> Result<(), SqlSurfaceError> {
        if len > cap {
            return Err(SqlSurfaceError::payload_too_large(
                "CREATE TABLE AS result exceeds the row limit",
            ));
        }
        Ok(())
    }

    /// 内側の問い合わせを書き込むセッションの文脈で評価し、同じ write txn で作成済みの表へ投入する。
    /// 評価結果は全行を実体化してから上限（`--max-result-rows`・`--max-insert-rows`・INDEX-4）を判定し、
    /// すべて書き込みの前に行う（投入は既存の複数行 `VALUES`・`INSERT ... SELECT` と同じ書き込み経路。
    /// 第 2 の書き込み経路を作らない）。戻り値は挿入した行数。
    fn populate_ctas_table(
        &self,
        ctx: &PolicyContext,
        session: &mut SessionState,
        write_txn: &redb::WriteTransaction,
        stmt: &ValidatedCreateTableAs,
        query: Statement,
    ) -> Result<u64, SqlSurfaceError> {
        let (_, limits) = self.ctas_input_row_limit()?;
        // 時刻は文の先頭で 1 度だけ確定し、内側の問い合わせの `now()` で共有する（`INSERT ... SELECT` と同じ）。
        let (clock, _clock_scope) = ctas_statement_clock()?;

        let outcome = if matches!(query, Statement::ConstSelect(_)) {
            // `FROM` なしの定数式はテーブルを読まないため、定数式の実行本体へ渡す。接続情報の関数は
            // 保存する値にしないため、外側の文の値を隠し、スコープを張らない実行本体で拒否する（`0A000`）。
            match &query {
                Statement::ConstSelect(v) if crate::sql::const_select::uses_session_info_fn(v) => {
                    let _mask = crate::sql::session_settings::SessionInfoScope::mask();
                    self.execute_const_select_src(ctx, session, v, Some(write_txn))?
                }
                _ => self.execute_validated_in_session(ctx, session, query)?,
            }
        } else {
            // `current_schema` 系でやり直すのは内側の読み取りだけ（台帳・行の投入は包まない）。
            self.run_with_schema_fn(ctx, session, Some(write_txn), &query, |s| {
                self.execute_read_statement_with_limits(
                    ctx,
                    s,
                    query.clone(),
                    write_txn,
                    limits,
                    self.statement_rights(),
                )
            })?
        };
        self.write_ctas_rows(ctx, write_txn, stmt, outcome, clock)
    }

    /// 内側の評価結果を作成済みの表へ書く。上限の判定はすべて書き込みの前。戻り値は挿入した行数。
    fn write_ctas_rows(
        &self,
        ctx: &PolicyContext,
        write_txn: &redb::WriteTransaction,
        stmt: &ValidatedCreateTableAs,
        outcome: SqlOutcome,
        clock: crate::sql::time_fn::StatementClock,
    ) -> Result<u64, SqlSurfaceError> {
        let (cap, _) = self.ctas_input_row_limit()?;
        let SqlOutcome::Query(QueryResult { columns, rows }) = outcome else {
            return Err(SqlSurfaceError::Internal {
                detail: "internal error".to_string(),
            });
        };
        let schema = super::table_schema_in(write_txn, stmt.table_name())?;
        if columns.len() != schema.columns.len() {
            return Err(SqlSurfaceError::Internal {
                detail: "CREATE TABLE AS result shape changed during the statement".to_string(),
            });
        }
        // 1 段目の上限。ここまで行は書いていない（表の作成も commit 前で、失敗すれば txn ごと破棄される）。
        Self::check_ctas_input_rows(rows.len(), cap)?;
        self.check_insert_row_count_limit(rows.len())?;
        let row_count = u64::try_from(rows.len()).map_err(|_| SqlSurfaceError::Internal {
            detail: "internal error".to_string(),
        })?;
        if rows.is_empty() {
            // 0 行でも台帳には記録する（再送が二重作成にならないように）。
            if stmt.operation_id().is_some() {
                self.record_ctas_ledger_only(ctx, write_txn, stmt)?;
            }
            return Ok(0);
        }
        let targets = crate::sql::insert_select::resolve_target_columns(&schema, None)?;
        let bounds = crate::sql::insert_select::rows_to_bound_inserts(
            stmt.table_name(),
            &schema,
            &targets,
            rows,
            stmt.operation_id(),
            clock,
            &crate::sql::insert_select::ConversionPlan::direct_only(),
        )?;
        // 1 行でもバイト量・チャンク総量の上限（INDEX-4）を必ず通す（委譲先の書き込み段はこの検査を補わない）。
        self.validate_insert_row_batch_limits(&bounds)?;
        // 書き込み経路が台帳へ記録するハッシュを結果行の値ではなく文のハッシュへ差し替える。
        let _ledger_scope = crate::sql::insert_select_scope::InsertSelectLedgerScope::enter(
            stmt.table_name(),
            stmt.statement_hash,
        );
        crate::sql::exec::execute_insert_batch_with_schema_in(
            WriteTarget::InTxn(write_txn),
            ctx,
            &bounds,
            self.ledger_mode,
            Some(&schema),
            // CTAS が作る表にトリガは無い（作成と同じ txn で書く）。
            None,
        )?;
        Ok(row_count)
    }
}
/// 実ストレージ上の元表から CTAS の列定義を導く結合テスト（SQL-52 (1)・(5)）。
#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::{ColumnType, RowIdentity};
    use crate::kernel::CpuScalarProvider;
    use crate::policy::PolicyContext;
    use crate::schema_limits::SchemaLimits;
    use crate::sql::ctas::ctas_validated_create_table;
    use crate::sql::ddl::build_table_schema;
    use crate::sql::mode::SessionState;
    use crate::storage::{Storage, Visibility};
    use crate::test_util::temp_db::{unique_db_path, CleanupGuard};

    fn fixture(label: &str) -> (CleanupGuard, EngineCore) {
        let path = unique_db_path(label);
        let guard = CleanupGuard(path.clone());
        let core = EngineCore::from_storage(
            Storage::open(&path).expect("open storage"),
            Box::new(CpuScalarProvider),
        );
        (guard, core)
    }

    fn ddl(core: &EngineCore, sql: &str) {
        let ctx = PolicyContext::with_visibilities("t1", [Visibility::Public, Visibility::Private])
            .expect("tenant");
        let mut session = SessionState::default();
        session.allow_ddl();
        core.execute_sql_in_session(&ctx, &mut session, sql)
            .unwrap_or_else(|e| panic!("{sql} must succeed: {e}"));
    }

    fn defs(
        core: &EngineCore,
        sql: &str,
        names: &[&str],
    ) -> Result<Vec<ColumnDef>, SqlSurfaceError> {
        let stmt = crate::sql::allowlist::validate_sql(sql, &core.storage).expect("valid select");
        let names: Vec<String> = names.iter().map(|s| s.to_string()).collect();
        core.ctas_output_column_defs(&SessionState::default(), &stmt, &names, None)
    }

    fn setup(core: &EngineCore) {
        ddl(core, "CREATE TYPE mood AS ENUM ('happy', 'sad')");
        ddl(
            core,
            "CREATE TABLE src (a NUMERIC(10,2), b VARCHAR(8), c CHAR(4), d VECTOR(3), \
             e INTEGER[4], f mood, g TEXT)",
        );
    }

    #[test]
    fn sql52_1_qualified_types_flow_into_table_schema() {
        let (_g, core) = fixture("ctas-types");
        setup(&core);
        let d = defs(&core, "SELECT a, b, c, d, e, f, g FROM src LIMIT 1", &[]).unwrap();
        let v = ctas_validated_create_table("dst".to_string(), false, false, d);
        let schema = build_table_schema(Some(&core.storage), &v, &SchemaLimits::default()).unwrap();
        assert_eq!(schema.row_identity(), RowIdentity::Allocated);
        assert!(schema.primary_key().is_none());
        let src = core.storage.get_table_schema("src").expect("src");
        for (got, want) in schema.columns.iter().zip(src.columns.iter()) {
            assert_eq!(got.name, want.name);
            assert_eq!(got.ty, want.ty, "type of {}", got.name);
        }
        let nullable: Vec<bool> = schema.columns.iter().map(|c| c.nullable).collect();
        assert_eq!(nullable, [true, true, true, true, true, true, true]);
    }

    #[test]
    fn sql52_1_literals_and_expressions_have_types() {
        let (_g, core) = fixture("ctas-literals");
        setup(&core);
        // 文字列リテラルの投影は現行の SELECT 構文が受理しない（検証段で 42601）。
        // 受理される式は静的な型を持ち、Text 以外へ確定する。
        let d = defs(&core, "SELECT 1 + 1 AS n FROM src LIMIT 1", &[]).unwrap();
        assert!(d[0].ty != ColumnType::Text);
        let e = defs(&core, "SELECT 1 + 1 FROM src LIMIT 1", &[]).unwrap_err();
        assert_eq!(e.wire_code(), "42601");
        assert!(defs(&core, "SELECT 1 + 1 FROM src LIMIT 1", &["n"]).is_ok());
    }

    #[test]
    fn sql52_1_name_list_applies_to_described_columns() {
        let (_g, core) = fixture("ctas-id");
        setup(&core);
        let d = defs(&core, "SELECT g FROM src LIMIT 1", &["k"]).unwrap();
        assert_eq!(d[0].name, "k");
    }

    #[test]
    fn sql52_1_missing_source_fails_and_column_limit_applies() {
        let (_g, core) = fixture("ctas-limits");
        setup(&core);
        let missing =
            crate::sql::allowlist::validate_sql("SELECT a FROM nope LIMIT 1", &core.storage);
        assert_eq!(missing.unwrap_err().wire_code(), "42P01");
        let d = defs(&core, "SELECT a, b, c FROM src LIMIT 1", &[]).unwrap();
        let v = ctas_validated_create_table("dst".to_string(), false, false, d);
        let tight = SchemaLimits::new(2, 1024, 1024);
        let err = build_table_schema(Some(&core.storage), &v, &tight).unwrap_err();
        assert_eq!(err.wire_code(), "54000");
    }

    #[test]
    fn sql52_1_enum_is_rejected_for_temp_route() {
        let (_g, core) = fixture("ctas-enum-temp");
        setup(&core);
        let d = defs(&core, "SELECT f FROM src LIMIT 1", &[]).unwrap();
        let v = ctas_validated_create_table("dst".to_string(), false, false, d);
        let err = build_table_schema(None, &v, &SchemaLimits::default()).unwrap_err();
        assert_eq!(err.wire_code(), "0A000");
    }

    fn ctas_stmt(sql: &str) -> ValidatedCreateTableAs {
        let tokens = crate::sql::lexer::tokenize(sql).expect("tokenize");
        crate::sql::allowlist::validate_create_table_as_tokens(&tokens).expect("valid ctas")
    }

    fn run_body(
        core: &EngineCore,
        txn: &redb::WriteTransaction,
        stmt: &ValidatedCreateTableAs,
    ) -> Result<(CreateTableAsOutcome, CtasTxnEffect), SqlSurfaceError> {
        let ctx = PolicyContext::with_visibilities("t1", [Visibility::Public, Visibility::Private])
            .expect("tenant");
        let query = crate::sql::allowlist::validate_sql_tokens_with_subquery_ctx_limits(
            &stmt.query_tokens,
            &core.storage,
            0,
            core.nesting_limits,
        )
        .expect("query");
        let mut session = SessionState::default();
        core.create_table_as_body(txn, &ctx, &mut session, stmt, query, false)
    }

    /// 本体は begin も commit もしない（Issue #3851）。呼び出し元が破棄すれば表も台帳も残らない。
    #[test]
    fn body_leaves_commit_to_the_caller_and_drop_discards_everything() {
        let (_g, core) = fixture("ctas-body-drop");
        ddl(&core, "CREATE TABLE src (a INTEGER)");
        let stmt = ctas_stmt(
            "CREATE TABLE dst AS SELECT a FROM src LIMIT 10 WITH NO DATA USING OPERATION_ID 'op-1'",
        );
        let txn = core.storage.begin_write_txn().expect("txn");
        let (_, effect) = run_body(&core, &txn, &stmt).expect("body");
        assert_eq!(effect, CtasTxnEffect::Created);
        drop(txn);
        assert!(!core.storage.relation_name_exists("dst").unwrap());
        // 台帳も残っていないため、同じ operation_id で作成に成功する。
        let ctx = PolicyContext::with_visibilities("t1", [Visibility::Public, Visibility::Private])
            .expect("tenant");
        let mut session = SessionState::default();
        let out = core
            .execute_create_table_as(&ctx, &mut session, &stmt)
            .expect("retry");
        assert!(!out.skipped);
        assert!(core.storage.relation_name_exists("dst").unwrap());
    }

    /// 呼び出し元が commit すると、表と行が残る。
    #[test]
    fn body_changes_become_visible_when_the_caller_commits() {
        let (_g, core) = fixture("ctas-body-commit");
        ddl(&core, "CREATE TABLE src (a INTEGER)");
        ddl(&core, "INSERT INTO src (a) VALUES (1)");
        let stmt = ctas_stmt("CREATE TABLE dst AS SELECT a FROM src LIMIT 10");
        let txn = core.storage.begin_write_txn().expect("txn");
        let (out, effect) = run_body(&core, &txn, &stmt).expect("body");
        assert_eq!(effect, CtasTxnEffect::Created);
        assert_eq!(out.rows, Some(1));
        crate::recovery::commit_boundary::commit(txn).expect("commit");
        assert!(core.storage.relation_name_exists("dst").unwrap());
    }

    /// 既存の名前は write txn 上で確定する（V3）。無指定は `42P07`、`IF NOT EXISTS` は何も書かない。
    #[test]
    fn body_confirms_existing_name_on_the_write_txn() {
        let (_g, core) = fixture("ctas-body-exists");
        ddl(&core, "CREATE TABLE src (a INTEGER)");
        let dup = ctas_stmt("CREATE TABLE src AS SELECT a FROM src LIMIT 10");
        let txn = core.storage.begin_write_txn().expect("txn");
        assert_eq!(
            run_body(&core, &txn, &dup).unwrap_err().wire_code(),
            "42P07"
        );
        drop(txn);
        let noop = ctas_stmt("CREATE TABLE IF NOT EXISTS src AS SELECT a FROM src LIMIT 10");
        let txn = core.storage.begin_write_txn().expect("txn");
        let (out, effect) = run_body(&core, &txn, &noop).expect("noop");
        assert!(out.skipped);
        assert_eq!(effect, CtasTxnEffect::Nothing);
    }

    /// `IF NOT EXISTS` ＋ `operation_id` で既存の表なら台帳だけを書く（`LedgerOnly`）。
    #[test]
    fn existing_target_with_operation_id_writes_ledger_only() {
        let (_g, core) = fixture("ctas-body-ledger");
        ddl(&core, "CREATE TABLE src (a INTEGER)");
        let stmt = ctas_stmt(
            "CREATE TABLE IF NOT EXISTS src AS SELECT a FROM src LIMIT 10 USING OPERATION_ID 'op-2'",
        );
        let txn = core.storage.begin_write_txn().expect("txn");
        let (out, effect) = run_body(&core, &txn, &stmt).expect("noop");
        assert!(out.skipped);
        assert_eq!(effect, CtasTxnEffect::LedgerOnly);
    }

    /// 対象が消えていれば（並行 DROP の再現）、`operation_id` 指定時は台帳を書かず再試行可能なエラーで fail-closed にする。
    /// Tx 内では writer を保持するため結合テストでは再現できず、共有本体のここで担保する（Issue #3859）。
    #[test]
    fn vanished_target_with_operation_id_fails_closed_without_ledger() {
        let (_g, core) = fixture("ctas-vanished");
        ddl(&core, "CREATE TABLE src (a INTEGER)");
        let stmt = ctas_stmt(
            "CREATE TABLE IF NOT EXISTS gone AS SELECT a FROM src LIMIT 10 USING OPERATION_ID 'op-3'",
        );
        let ctx = PolicyContext::with_visibilities("t1", [Visibility::Public, Visibility::Private])
            .expect("tenant");
        let txn = core.storage.begin_write_txn().expect("txn");
        let err = core
            .ctas_existing_target_in_txn(&txn, &ctx, &stmt, false)
            .unwrap_err();
        assert!(err.to_string().contains("retry"), "{err}");
        drop(txn);
        // 台帳は書かれておらず、同じ operation_id で通常の作成に成功する。
        let mut session = SessionState::default();
        let out = core
            .execute_create_table_as(&ctx, &mut session, &stmt)
            .expect("create");
        assert!(!out.skipped);
    }
}
