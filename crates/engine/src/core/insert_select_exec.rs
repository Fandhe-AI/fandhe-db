//! `INSERT ... SELECT` の実行本体（SQL-51）。
//!
//! 検証済みの内側 SELECT を **書き込むセッションの `PolicyContext`** で既存の読み取り経路
//! （`execute_read_statement_with_limits`）に通して実体化し、結果行を `Vec<BoundInsert>` へ変換して、複数行
//! `VALUES`・COPY と同じ書き込み経路（`sql::exec::execute_insert_*_in`）へ渡す（第 2 の書き込み経路は作らない）。
//! 渡された文ハッシュで台帳を照合・記録する（内側 SELECT の評価前に事前照合し、0 行でも記録する）。
//!
//! テナント境界（P0）: 内側 SELECT は RLS を暗黙に適用する既存経路でしか評価しないため、他テナントの
//! Private 行・不可視行は材料にならない。挿入行の所有テナントと可視性は書き込み段が `ctx` と `Private` に
//! 固定する。エラー文言には行の値・他テナントの存在を含めない（行数超過は固定文言の `54000`）。
//!
//! 原子性・上限: 内側の結果は全行を実体化してから書き込む（自己参照の `INSERT INTO t SELECT ... FROM t`
//! でも挿入行を同じ文は読まない）。上限は実体化時に `--max-result-rows`（`cap+1` 超過検出）、挿入前に
//! `--max-insert-rows` と INDEX-4 のバッチ上限を判定する。すべて書き込みの前なので、超過・変換失敗では
//! 何も書かれない。書き込みは単一 write txn で行い、制約違反も txn の abort で全体が拒否される。
//!
//! スナップショット: autocommit は確定済みスナップショットで評価し、挿入は `WriteTarget::Autocommit`
//! （DEFERRED の FK 検査を含む）で行う。明示トランザクションは共有 write txn を読み取り源にも書き込み先にも
//! 使う（未 commit の変更が見え、ROLLBACK で破棄される）。設計: `docs/design/insert-select.md`。
//!
//! 内側に採番（`nextval`／`currval`）を持つ形は [`EngineCore::execute_numbering_insert_select`] が扱う
//! （autocommit も暗黙 Tx に載る）。
//! 呼び出し元: `core.rs` の autocommit 腕・明示トランザクション腕の `ParsedSql::InsertSelect`。

use super::routine_call::NumberingGuard;
use super::write_input_cap::WriteInputCap;
use super::EngineCore;
use crate::catalog::TableSchema;
use crate::policy::PolicyContext;
use crate::recovery::content_hash::ContentHash;
use crate::recovery::required_op_id::OperationId;
use crate::sql::allowlist::{OnConflictClause, Projection, SqlSurfaceError, Statement};
use crate::sql::exec::{InsertOutcome, QueryResult, ReturningOutcome};
use crate::sql::insert_select::{resolve_target_columns, rows_to_bound_inserts, ConversionPlan};
use crate::sql::mode::SessionState;
use crate::sql::parser::{ExprAggregateGuard, ExprAggregates};
use crate::sql::transaction::SessionTransaction;
use crate::sql::SqlOutcome;
use crate::tenant::WriteTarget;

/// 実行モード。autocommit か、明示トランザクションの共有 write txn か。
pub(super) enum InsertSelectTxn<'a> {
    Autocommit,
    InTxn(&'a redb::WriteTransaction),
}

/// 内側 SELECT の評価より前に決まる束縛結果（所有値。共有 write txn の借用を残さない）。
struct PreparedInsertSelect {
    schema: TableSchema,
    returning: Option<Vec<crate::sql::parser::ProjectedColumn>>,
    targets: Vec<crate::sql::insert_select::TargetColumn>,
    upsert_plan: Option<(
        crate::sql::parser::BoundConflictTarget,
        crate::sql::parser::BoundConflictAction,
    )>,
}

impl InsertSelectTxn<'_> {
    /// 書き込み先。台帳の事前照合・0 行の台帳記録・本書き込みで同じ形に揃える。
    fn target<'t>(&'t self, storage: &'t crate::storage::Storage) -> WriteTarget<'t> {
        match self {
            InsertSelectTxn::Autocommit => WriteTarget::Autocommit(storage),
            InsertSelectTxn::InTxn(write_txn) => WriteTarget::InTxn(write_txn),
        }
    }

    fn writer(&self) -> Option<&redb::WriteTransaction> {
        match self {
            InsertSelectTxn::InTxn(write_txn) => Some(*write_txn),
            InsertSelectTxn::Autocommit => None,
        }
    }
}

/// 文の時刻を確定して張る区間（内側 SELECT の `now()` と省略列の `DEFAULT now()` が共有する）。
struct StatementClockScopes {
    clock: crate::sql::time_fn::StatementClock,
    _default: crate::sql::time_fn::DefaultClockScope,
    _expr: Option<crate::sql::time_fn::ClockScope>,
}

impl StatementClockScopes {
    fn enter() -> Result<Self, SqlSurfaceError> {
        // 外側の式スコープ（明示トランザクション等）が確定済みならそれを使う（SQL-37・Issue #2188）。
        let outer_clock = crate::sql::time_fn::current_clock();
        let clock = match outer_clock {
            Some(c) => c,
            None => {
                let now = crate::sql::time_fn::now_micros()?;
                crate::sql::time_fn::StatementClock {
                    txn_start_micros: now,
                    stmt_start_micros: now,
                }
            }
        };
        let _expr = if outer_clock.is_none() {
            Some(crate::sql::time_fn::ClockScope::enter(clock))
        } else {
            None
        };
        let _default = crate::sql::time_fn::DefaultClockScope::enter(clock);
        Ok(Self {
            clock,
            _default,
            _expr,
        })
    }
}

fn internal_error() -> SqlSurfaceError {
    SqlSurfaceError::Internal {
        detail: "internal error".to_string(),
    }
}

/// 書き込み段へ渡す文の属性。
struct InsertSelectWrite<'a> {
    table_name: &'a str,
    operation_id: Option<&'a OperationId>,
    statement_hash: ContentHash,
    clock: crate::sql::time_fn::StatementClock,
    cap: usize,
}

/// 検証済みの `INSERT ... SELECT` 1 文（#1732 の束縛結果から組み立てる受け口）。
pub(super) struct InsertSelectRequest<'a> {
    /// 挿入先の表名（存在確認済み）。
    pub table_name: &'a str,
    /// 列リスト。`None` は省略（宣言順。`resolve_target_columns` 参照）。
    pub columns: Option<&'a [String]>,
    /// 検証済みの内側 SELECT。`LIMIT` 省略時の `cap+1` 付与は構文段（`core.rs::parse_insert_select`。
    /// Issue #2615）が済ませており、実行側も結果行数を `cap` と照合して超過を `54000` にする
    /// （`LIMIT` 不要の集計・定数 SELECT は付与されないため、この照合が上限判定を担う）。
    pub select: Statement,
    pub operation_id: Option<OperationId>,
    /// 正規化済みの文から導いた台帳照合ハッシュ（`recovery::content_hash::for_insert_select`・#1734）。
    /// 内側 SELECT の**結果行の値は材料にしない**ため、再送時に結果が変わっても同一文は `23505`、
    /// 別の文は `22023` になる。呼び出し元（#1732 の束縛側）が `USING OPERATION_ID` 句を除いた
    /// トークン列から算出して渡す。
    pub statement_hash: ContentHash,
    pub returning: Option<&'a Projection>,
    /// `ON CONFLICT` 句（Issue #2614）。ある場合は結果行を VALUES 形と同じ UPSERT 経路
    /// （`sql::exec::execute_upsert_in`）へ流す。`None` は従来の INSERT 経路。
    pub on_conflict: Option<&'a OnConflictClause>,
    /// 構文段が内側 SELECT へ `LIMIT cap+1` を注入した文か（`ValidatedInsertSelect::implicit_limit` 由来）。
    /// 注入した文はハード上限の 1 つ手前へ丸めた上限、注入しない文は設定値そのものを使う
    /// （`core/write_input_cap.rs`。Issue #2212）。
    pub limit_injected: bool,
}

/// 内側 SELECT が投影（`FROM` なしは式）で `nextval`／`currval` を呼ぶか。振り分け・許可リスト・実行の腕が
/// この述語を共有する。利用者ルーチンとの混在は偽（通常の経路が `0A000` にする）。
pub(super) fn insert_select_calls_sequence(
    session: &SessionState,
    stmt: &crate::sql::allowlist::ValidatedInsertSelect,
) -> bool {
    select_calls_sequence(session, &stmt.query)
}

/// [`insert_select_calls_sequence`] の判定本体（内側の `SELECT` だけを持つ呼び出し元と共有する）。
pub(super) fn select_calls_sequence(session: &SessionState, query: &Statement) -> bool {
    match query {
        Statement::Scan(v) => crate::sql::sequence_scan::scan_calls_sequence(v, session.udfs()),
        Statement::ConstSelect(v) => {
            crate::sql::const_select::calls_sequence_only(v, session.udfs())
        }
        _ => false,
    }
}

/// 省略列だけで決まる `23502`（`DEFAULT` の無い `NOT NULL` 列と、それを読む `EXCLUDED` の代入）を、書き込み段と
/// 同じ補完関数で採番の前に返す。内側が 0 行でも同じ扱い。
fn check_omitted_not_null(
    table_name: &str,
    prepared: &PreparedInsertSelect,
    operation_id: Option<&OperationId>,
    clock: crate::sql::time_fn::StatementClock,
) -> Result<(), SqlSurfaceError> {
    use crate::sql::insert_select::TargetColumn;
    use crate::sql::parser::{BoundConflictAction, BoundUpsertValue};
    let columns = &prepared.schema.columns;
    let provided: Vec<bool> = (0..columns.len())
        .map(|idx| prepared.targets.contains(&TargetColumn::Column(idx)))
        .collect();
    let omitted = crate::sql::insert_select::finish_bound_insert(
        table_name,
        &prepared.schema,
        0,
        vec![crate::row_codec::Value::Null; columns.len()],
        &provided,
        false,
        operation_id,
        clock,
    )?;
    let Some((_, BoundConflictAction::DoUpdate { assignments, .. })) = &prepared.upsert_plan else {
        return Ok(());
    };
    for (target, value) in assignments {
        let BoundUpsertValue::Excluded(source) = value else {
            continue;
        };
        let always_null = provided.get(*source) == Some(&false)
            && columns.get(*source).is_some_and(|c| c.generated.is_none())
            && matches!(
                omitted.values.get(*source),
                Some(crate::row_codec::Value::Null)
            );
        if let Some(column) = columns.get(*target).filter(|c| always_null && !c.nullable) {
            return Err(SqlSurfaceError::not_null_violation(column.name.clone()));
        }
    }
    Ok(())
}

impl EngineCore {
    /// 内側に採番を持つ `INSERT ... SELECT`（[`insert_select_calls_sequence`] が真）を、開いている Tx の上で
    /// 実行する。
    /// - 順序: 束縛と台帳の事前照合 → 決定的な拒否 → 内側の評価と採番 → 書き込み。採番した値は戻らない。
    /// - テナント境界: 内側は `ctx` の RLS で読み、トリガは自テナントの定義だけを見る。
    /// - エラー: 書き込み段が同じ SEQUENCE を使う形・`BEFORE` トリガのある表・省略列が SEQUENCE の
    ///   `DEFAULT`／IDENTITY の形・`RETURNING` の式項目（[`Self::check_numbering_insert_target`]）は `0A000`、
    ///   省略列で決まる `NOT NULL` 違反と `id` を採番できない表は `23502`、行数の上限は `54000`（どれも採番の前）。
    pub(super) fn execute_numbering_insert_select<'e>(
        &'e self,
        ctx: &PolicyContext,
        session: &mut SessionState,
        txn: &mut SessionTransaction<'e>,
        stmt: &crate::sql::allowlist::ValidatedInsertSelect,
    ) -> Result<SqlOutcome, SqlSurfaceError> {
        // 暗黙 `LIMIT` の付く内側は単一表走査と定数 SELECT では起きない（付いていれば拒否する）。
        if stmt.implicit_limit.is_some() {
            return Err(crate::sql::sequence_scan::unsupported());
        }
        let bind_from_writer = txn.has_ddl();
        txn.ensure_writer(ctx)?;
        let WriteInputCap { cap, .. } = self.write_input_cap()?;
        let clocks = StatementClockScopes::enter()?;
        let (prepared, forbidden_sequence, columns) = {
            let write_txn = txn.write_txn().ok_or_else(internal_error)?;
            let writer = bind_from_writer.then_some(write_txn);
            let (bound, _) = self.bind_insert_select(
                session,
                stmt,
                &crate::sql::parser::LiteralSkip::NONE,
                &self.result_limits,
                writer,
                None,
            )?;
            let mode = InsertSelectTxn::InTxn(write_txn);
            let prepared = self.prepare_insert_select(
                &mode,
                ctx,
                session,
                &InsertSelectRequest {
                    table_name: &stmt.table_name,
                    columns: Some(&bound.columns),
                    select: (*stmt.query).clone(),
                    operation_id: stmt.operation_id.clone(),
                    statement_hash: stmt.statement_hash,
                    returning: stmt.returning.as_ref(),
                    on_conflict: stmt.on_conflict.as_ref(),
                    limit_injected: false,
                },
            )?;
            let forbidden =
                self.check_numbering_insert_target(ctx, write_txn, &stmt.table_name, &prepared)?;
            // 値に依らない変換・列指定の拒否は、書き込み段と同じ関数を空の行で通して採番の前に返す。
            let plan = ConversionPlan::build(&prepared.schema, &prepared.targets, &bound.source)?;
            rows_to_bound_inserts(
                &stmt.table_name,
                &prepared.schema,
                &prepared.targets,
                Vec::new(),
                stmt.operation_id.as_ref(),
                clocks.clock,
                &plan,
            )?;
            check_omitted_not_null(
                &stmt.table_name,
                &prepared,
                stmt.operation_id.as_ref(),
                clocks.clock,
            )?;
            (prepared, forbidden, bound.columns.len())
        };
        let check_rows = |rows: usize| {
            self.check_insert_row_count_limit(rows)?;
            self.validate_row_count_chunk_limit(rows)
        };
        let guard = NumberingGuard {
            forbidden_sequence,
            check_rows: &check_rows,
        };
        let outcome = match &*stmt.query {
            Statement::Scan(v) => {
                self.execute_scan_with_sequences_guarded(ctx, session, txn, v, None, Some(&guard))?
            }
            Statement::ConstSelect(v) => {
                self.execute_const_select_guarded(ctx, session, txn, v, Some(&guard))?
            }
            _ => return Err(internal_error()),
        };
        let SqlOutcome::Query(QueryResult {
            columns: result_columns,
            rows,
        }) = outcome
        else {
            return Err(internal_error());
        };
        if result_columns.len() != columns {
            return Err(internal_error());
        }
        let write_txn = txn.write_txn().ok_or_else(internal_error)?;
        self.write_insert_select_rows(
            &InsertSelectTxn::InTxn(write_txn),
            ctx,
            &InsertSelectWrite {
                table_name: &stmt.table_name,
                operation_id: stmt.operation_id.as_ref(),
                statement_hash: stmt.statement_hash,
                clock: clocks.clock,
                cap,
            },
            prepared,
            result_columns,
            rows,
        )
    }

    /// 書き込み段が内側の採番と値の順を崩す形と、書き込み段が値に依らず拒否する形を、採番の前に拒否する
    /// （内側が 0 行でも同じ扱い）。戻り値は内側が呼んではならない SEQUENCE（`id` を省略した移行済み表の
    /// 所有 SEQUENCE）の内部 ID。
    fn check_numbering_insert_target(
        &self,
        ctx: &PolicyContext,
        write_txn: &redb::WriteTransaction,
        table_name: &str,
        prepared: &PreparedInsertSelect,
    ) -> Result<Option<u64>, SqlSurfaceError> {
        use crate::catalog::trigger::{TriggerEvents, TriggerTiming};
        use crate::sql::insert_select::TargetColumn;
        // `RETURNING` は、返せない行（`XX000`）と式項目（`0A000`）を採番の前に拒否する。式項目の評価は
        // 書き込みの中なので、定数の `1/0` のような値に依らないエラーも採番の後になる。
        if let Some(projection) = prepared.returning.as_ref() {
            crate::sql::exec::ensure_inserted_rows_returnable(ctx)?;
            if crate::sql::returning::ReturningProjector::new(projection, &prepared.schema)
                .has_computed()
            {
                return Err(crate::sql::exec::computed_returning_with_sequence_unsupported());
            }
        }
        crate::sql::policy_eval::reject_row_security_off_in_txn(
            write_txn,
            ctx.tenant_id(),
            table_name,
        )
        .map_err(crate::sql::exec::map_insert_write_error)?;
        // 省略列の SEQUENCE の `DEFAULT`・IDENTITY は書き込み段が受けない（0 行でも同じ扱いにする）。
        let omitted_sequence_default =
            prepared
                .schema
                .columns
                .iter()
                .enumerate()
                .any(|(idx, column)| {
                    column.generated.is_none()
                        && !prepared.targets.contains(&TargetColumn::Column(idx))
                        && column
                            .default_expr
                            .as_ref()
                            .is_some_and(|d| d.sequence_name().is_some())
                });
        if omitted_sequence_default {
            return Err(crate::sql::parser::reject_sequence_call_literal());
        }
        // `BEFORE` トリガは本体が行ごとに採番しうる。読み取りの失敗は拒否する。
        let updates = matches!(
            prepared.upsert_plan,
            Some((_, crate::sql::parser::BoundConflictAction::DoUpdate { .. }))
        );
        let triggers = crate::catalog::trigger::list_triggers_in_source(
            write_txn,
            ctx.tenant_id(),
            table_name,
        )
        .map_err(|_| internal_error())?;
        if triggers.iter().any(|t| {
            t.timing == TriggerTiming::Before
                && (t.events.contains(TriggerEvents::INSERT)
                    || (updates && t.events.contains(TriggerEvents::UPDATE)))
        }) {
            return Err(SqlSurfaceError::feature_not_supported(
                "INSERT ... SELECT that calls nextval or currval is not supported on a table with BEFORE triggers",
            ));
        }
        // `ON CONFLICT` 付きの発火計画は値に依らず拒否しうる（参照アクションが及ぶ子表の文トリガなど）。
        // 書き込み段と同じ計画関数・同じ通過証（`RETURNING` 付きは未結線）で、採番の前に拒否する。
        if let Some((_, action)) = &prepared.upsert_plan {
            let tenant = ctx.tenant_id();
            let bound_triggers = self.trigger_runtime.bind(self);
            let runtime = prepared.returning.is_none().then_some(&bound_triggers);
            crate::trigger::plan::plan_insert(write_txn, tenant, table_name, runtime)
                .map_err(crate::sql::exec::map_insert_write_error)?;
            if let crate::sql::parser::BoundConflictAction::DoUpdate { assignments, .. } = action {
                let mut set_columns: Vec<usize> = assignments.iter().map(|(idx, _)| *idx).collect();
                set_columns.sort_unstable();
                set_columns.dedup();
                crate::trigger::plan::plan_row_triggers(
                    write_txn,
                    tenant,
                    table_name,
                    TriggerEvents::UPDATE,
                    Some(&crate::trigger::plan::UpdateTarget {
                        schema: &prepared.schema,
                        set_columns: &set_columns,
                    }),
                    runtime,
                )
                .map_err(crate::sql::exec::map_insert_write_error)?;
            }
        }
        let fills_id = prepared.schema.has_pseudo_id()
            && prepared.schema.is_migrated_id()
            && !prepared.targets.contains(&TargetColumn::Id);
        if !fills_id {
            return Ok(None);
        }
        let Some((_, def)) =
            crate::catalog::sequence::migrated_id_sequence_in_txn(write_txn, table_name)
                .map_err(|_| internal_error())?
        else {
            return Err(crate::sql::exec::map_insert_write_error(
                crate::tenant::TenantWriteError::Catalog(
                    crate::catalog::CatalogError::NotNullConstraintViolation("id".to_string()),
                ),
            ));
        };
        Ok(Some(def.id))
    }

    /// `ParsedSql::InsertSelect` の実行腕から呼ぶ入口（SQL-51・Issue #1732・#1733）。束縛（列数・型の
    /// 静的照合。内側 SELECT の結果列メタは Describe で導出）を挿入より前に通し、検証済みの文を
    /// [`InsertSelectRequest`] へ詰めて [`Self::execute_insert_select`] へ渡す。`ON CONFLICT` 句は
    /// そのまま実行本体へ渡す（Issue #2614）。
    ///
    /// `bind_from_writer` は、DDL を積んだ Tx（`SessionTransaction::has_ddl`）の実行腕だけが `true` を渡す
    /// （Issue #3548・SQL-80）。`mode` が `InTxn` かつ `true` のとき、束縛（挿入先スキーマ・内側 SELECT の
    /// 結果列・`ON CONFLICT ON CONSTRAINT` の索引名の判定）を共有 write txn から読み、同じ Tx の DDL の結果を
    /// 見る。それ以外は従来どおり確定済みカタログで束縛する（挙動不変）。
    pub(super) fn execute_parsed_insert_select(
        &self,
        mode: InsertSelectTxn<'_>,
        ctx: &PolicyContext,
        session: &mut SessionState,
        stmt: &crate::sql::allowlist::ValidatedInsertSelect,
        bind_from_writer: bool,
    ) -> Result<SqlOutcome, SqlSurfaceError> {
        // 列リスト省略（Issue #2613）は束縛が展開した列名を実行側へ渡す。実行側は実行時のスキーマで
        // 同じ名前を解決し直す（明示形と同じ TOCTOU 特性）。
        let writer = match (&mode, bind_from_writer) {
            (InsertSelectTxn::InTxn(write_txn), true) => Some(*write_txn),
            _ => None,
        };
        let (bound, _) = self.bind_insert_select(
            session,
            stmt,
            &crate::sql::parser::LiteralSkip::NONE,
            &self.result_limits,
            writer,
            None,
        )?;
        self.execute_insert_select(
            mode,
            ctx,
            session,
            InsertSelectRequest {
                table_name: &stmt.table_name,
                columns: Some(&bound.columns),
                select: (*stmt.query).clone(),
                operation_id: stmt.operation_id.clone(),
                statement_hash: stmt.statement_hash,
                returning: stmt.returning.as_ref(),
                on_conflict: stmt.on_conflict.as_ref(),
                limit_injected: stmt.implicit_limit.is_some(),
            },
        )
    }

    /// `INSERT ... SELECT` の実行本体。手順は先頭の `//!` を参照（全検査を書き込みの前に行う）。
    pub(super) fn execute_insert_select(
        &self,
        mode: InsertSelectTxn<'_>,
        ctx: &PolicyContext,
        session: &mut SessionState,
        req: InsertSelectRequest<'_>,
    ) -> Result<SqlOutcome, SqlSurfaceError> {
        let _aggs = ExprAggregateGuard::enter(ExprAggregates::NoNumeric);
        // 内側の採番は [`Self::execute_numbering_insert_select`] だけが扱う（この経路に届けば拒否する）。
        if select_calls_sequence(session, &req.select) {
            return Err(crate::sql::sequence_scan::unsupported());
        }
        let PreparedInsertSelect {
            schema,
            returning,
            targets,
            upsert_plan,
        } = self.prepare_insert_select(&mode, ctx, session, &req)?;

        // 入力側の上限は行 SELECT と同じ `--max-result-rows`（SQL-34・Issue #2212。算出は共有ヘルパー）。
        let WriteInputCap {
            cap,
            eval_limits: limits,
            ..
        } = if req.limit_injected {
            self.write_input_cap_injected()?
        } else {
            self.write_input_cap()?
        };

        // ガードは台帳書き込みまで保持する。
        let clocks = StatementClockScopes::enter()?;

        // 内側 SELECT を書き込むセッションの文脈で評価する（RLS 暗黙適用）。
        let outcome = if matches!(req.select, Statement::ConstSelect(_)) {
            // `FROM` なしの定数式はテーブルを読まないため、読み取り経路ではなく定数式の実行本体へ渡す。
            // `current_schema` 系の SCHEMA 実在は、Tx なら共有 write txn から引く（Issue #4037）。
            let Statement::ConstSelect(validated) = &req.select else {
                return Err(SqlSurfaceError::Internal {
                    detail: "internal error".to_string(),
                });
            };
            let writer = mode.writer();
            self.execute_const_select_src(ctx, session, validated, writer)?
        } else {
            // `current_schema` 系でやり直すのは内側の読み取りだけ（台帳・書き込みは包まない）。
            let query = req.select;
            match &mode {
                InsertSelectTxn::Autocommit => {
                    let read_txn = self.begin_read_txn()?;
                    self.run_with_schema_fn(ctx, session, None, &query, |s| {
                        self.execute_read_statement_with_limits(
                            ctx,
                            s,
                            query.clone(),
                            &read_txn,
                            limits,
                        )
                    })?
                }
                InsertSelectTxn::InTxn(write_txn) => {
                    self.run_with_schema_fn(ctx, session, Some(write_txn), &query, |s| {
                        self.execute_read_statement_with_limits(
                            ctx,
                            s,
                            query.clone(),
                            *write_txn,
                            limits,
                        )
                    })?
                }
            }
        };
        let SqlOutcome::Query(QueryResult { columns, rows }) = outcome else {
            return Err(SqlSurfaceError::Internal {
                detail: "internal error".to_string(),
            });
        };
        self.write_insert_select_rows(
            &mode,
            ctx,
            &InsertSelectWrite {
                table_name: req.table_name,
                operation_id: req.operation_id.as_ref(),
                statement_hash: req.statement_hash,
                clock: clocks.clock,
                cap,
            },
            PreparedInsertSelect {
                schema,
                returning,
                targets,
                upsert_plan,
            },
            columns,
            rows,
        )
    }

    /// 挿入先スキーマ・`RETURNING`・列・`ON CONFLICT` の束縛と、台帳の事前照合。内側 SELECT の評価
    /// （と採番）より前に決まる拒否はここで返す。
    fn prepare_insert_select(
        &self,
        mode: &InsertSelectTxn<'_>,
        ctx: &PolicyContext,
        session: &SessionState,
        req: &InsertSelectRequest<'_>,
    ) -> Result<PreparedInsertSelect, SqlSurfaceError> {
        let target = &mode.target(&self.storage);
        // 挿入先スキーマは書き込み先に合わせた読み取り源から引く（Issue #3548・SQL-80。`InTxn` は共有 write txn
        // で、同じ Tx の `CREATE TABLE`・`ALTER TABLE` の結果を含む。`Autocommit` は確定済みカタログ）。
        // 書き込み段の `expected_schema` 照合と同じ読み取り源にそろえる。エラーの写像は `dml_table_schema` が持つ
        // （`TableNotFound` は `42P01`、他は格納済みカタログ断片・I/O 情報を出さない固定文言の `XX000`）。
        let schema: TableSchema = self.dml_table_schema(target, req.table_name)?;
        // RETURNING は評価より前に束縛する（未知の列は SELECT を走らせる前に `42703`）。
        let returning =
            crate::sql::parser::bind_returning_with_udfs(req.returning, &schema, session.udfs())?;
        // Issue #3564: Bind 後に定義が変わっていれば、台帳・内側 SELECT・書き込みの前に拒否する。
        if let Some(projection) = returning.as_ref() {
            super::returning_expect::verify(req.returning, || {
                crate::sql::returning::column_meta(projection, &schema)
            })?;
        }
        let targets = resolve_target_columns(&schema, req.columns)?;

        // `ON CONFLICT` の静的束縛（対象解決・SET 右辺）は台帳照合・内側 SELECT の評価より前に行う
        // （Issue #2614。誤りは何も評価せず返す）。移行済み表で `id` を省略した UPSERT は VALUES 形と
        // 同じく fail-closed（衝突時の欠番と `DO UPDATE` の意味が未設計。Issue #1699）。
        let upsert_plan = match req.on_conflict {
            None => None,
            Some(clause) => {
                // 索引名の判定も書き込み先と同じ読み取り源から行う（Issue #3548。`InTxn` は共有 write txn）。
                let writer = mode.writer();
                self.reject_index_derived_conflict_constraint(
                    req.table_name,
                    Some(clause),
                    writer,
                )?;
                let plan = crate::sql::parser::bind_conflict_clause(clause, &schema)?;
                crate::sql::insert_select::reject_omitted_id_upsert(&schema, &targets)?;
                Some(plan)
            }
        };

        // 台帳の事前照合は内側 SELECT の評価より前に行う（SQL-51 (5)・RECOVER-10/11）。既に記録済みの
        // `operation_id` は、結果が変わっていても同一文なら `23505`、別文なら `22023` で、SELECT を
        // 評価せずに拒否する。
        crate::sql::exec::precheck_insert_select_ledger(
            target,
            ctx,
            req.table_name,
            req.operation_id.as_ref(),
            self.ledger_mode,
            &req.statement_hash,
        )?;
        Ok(PreparedInsertSelect {
            schema,
            returning,
            targets,
            upsert_plan,
        })
    }

    /// 内側の結果行を照合・上限判定・変換して書き込む（0 行は台帳記録だけ）。
    fn write_insert_select_rows(
        &self,
        mode: &InsertSelectTxn<'_>,
        ctx: &PolicyContext,
        req: &InsertSelectWrite<'_>,
        prepared: PreparedInsertSelect,
        columns: Vec<crate::sql::exec::ColumnMeta>,
        rows: Vec<crate::sql::exec::ResultRow>,
    ) -> Result<SqlOutcome, SqlSurfaceError> {
        let PreparedInsertSelect {
            schema,
            returning,
            targets,
            upsert_plan,
        } = prepared;
        let InsertSelectWrite { cap, clock, .. } = *req;
        if columns.len() != targets.len() {
            return Err(SqlSurfaceError::Internal {
                detail: "INSERT ... SELECT result shape changed during the statement".to_string(),
            });
        }
        // 1 段目の上限。ここまで何も書いていない。
        if rows.len() > cap {
            return Err(SqlSurfaceError::payload_too_large(
                "INSERT ... SELECT result exceeds the row limit",
            ));
        }
        // 2 段目の上限の前に、行数だけで弾けるものを先に判定する（変換コストを払わない）。
        self.check_insert_row_count_limit(rows.len())?;

        // 結果列の型から値変換の方式を文ごとに 1 回決める（代入変換は Issue #2613）。
        let plan = ConversionPlan::build(&schema, &targets, &columns)?;
        let bounds = rows_to_bound_inserts(
            req.table_name,
            &schema,
            &targets,
            rows,
            req.operation_id,
            clock,
            &plan,
        )?;
        // 1 行でもバイト量・チャンク総量の上限（INDEX-4）を必ず通す（fail-closed。
        // 委譲先の書き込み段はこの検査を補わない）。0 行は台帳記録のみの経路へ進む。
        if !bounds.is_empty() {
            self.validate_insert_row_batch_limits(&bounds)?;
        }

        // 書き込み経路が台帳へ記録するハッシュを、結果行の値ではなく文のハッシュへ差し替える
        // （記録先の表が一致する記録だけ。ガードは本関数の末尾まで保持する）。
        let _ledger_scope = crate::sql::insert_select_scope::InsertSelectLedgerScope::enter(
            req.table_name,
            req.statement_hash,
        );

        // 0 行は行を書かないが、台帳には記録する（後日の同一 `operation_id` 再送が新たに挿入される
        // 事故を防ぐ。既存のバッチ経路は空を `22000` にするためここで分岐）。
        if bounds.is_empty() {
            // 束縛済みの通過証は引数の間だけ生かす必要がある（`LedgerOnlyTriggers` が借用する）。
            let bound_triggers = self.trigger_runtime.bind(self);
            crate::sql::exec::record_insert_select_ledger_only(
                mode.target(&self.storage),
                ctx,
                req.table_name,
                req.operation_id,
                self.ledger_mode,
                &req.statement_hash,
                // INSERT 文トリガは 0 行でも 1 回発火する（Issue #1726）。RETURNING 付きでも同様で、
                // 0 行を返しつつ文トリガを発火する（非空経路と同じ runtime を渡す）。
                // `ON CONFLICT` 付きは非空と同じく INSERT 文トリガと（`DO UPDATE` なら）UPDATE 文トリガを
                // 1 回ずつ発火する（Issue #3191）。`RETURNING` 付きは未結線（トリガがあれば `0A000`）。
                if let Some((_, conflict_action)) = &upsert_plan {
                    crate::tenant::LedgerOnlyTriggers::Upsert {
                        triggers: if returning.is_some() {
                            None
                        } else {
                            Some(&bound_triggers)
                        },
                        update_set_columns: match conflict_action {
                            crate::sql::parser::BoundConflictAction::DoUpdate {
                                assignments,
                                ..
                            } => Some(assignments.iter().map(|(idx, _)| *idx).collect()),
                            crate::sql::parser::BoundConflictAction::DoNothing => None,
                        },
                    }
                } else {
                    crate::tenant::LedgerOnlyTriggers::Insert(Some(&bound_triggers))
                },
            )?;
            return Ok(match returning {
                None => SqlOutcome::Insert(InsertOutcome {
                    rows_affected: 0,
                    incremental: None,
                }),
                Some(projection) => SqlOutcome::Returning(ReturningOutcome {
                    command: crate::sql::returning::DmlCommand::Insert,
                    rows_affected: 0,
                    result: QueryResult {
                        columns: crate::sql::returning::column_meta(&projection, &schema)?,
                        rows: Vec::new(),
                    },
                }),
            });
        }

        // 生成列（TABLE-50・Issue #3328）の計算点が結線された SQL 表層の書き込み区間（`INSERT ... SELECT`）。
        let _generated_scope =
            crate::sql::generated_column::GeneratedComputeScope::enter(req.table_name);
        // `ON CONFLICT` 付きは同じ結果行を UPSERT 経路へ流す（第 2 の書き込み経路を作らない）。
        // 文内重複の扱い（`DO UPDATE` は `21000`、`DO NOTHING` は先勝ち）は束縛側で書き込み前に決まり、
        // 台帳は上で張ったスコープの文ハッシュ（`ON CONFLICT` 句を含む）で照合・記録される。
        if let Some((conflict_target, conflict_action)) = upsert_plan {
            let bound = crate::sql::parser::build_upsert_from_select_rows(
                req.table_name,
                bounds,
                conflict_target,
                conflict_action,
                &schema,
                req.operation_id.cloned(),
            )?;
            self.validate_upsert_batch_limits(&bound.rows)?;
            let target = mode.target(&self.storage);
            return match returning {
                None => crate::sql::exec::execute_upsert_in(
                    target,
                    ctx,
                    &bound,
                    self.ledger_mode,
                    &schema,
                    // INSERT・UPDATE トリガを発火する（Issue #3191）。
                    Some(&self.trigger_runtime.bind(self)),
                )
                .map(SqlOutcome::Insert),
                Some(projection) => crate::sql::exec::execute_upsert_returning_in(
                    target,
                    ctx,
                    &bound,
                    self.ledger_mode,
                    &projection,
                    &schema,
                    // `RETURNING` 付きのトリガ発火は未結線（トリガがあれば `0A000`）。
                    None,
                )
                .map(SqlOutcome::Returning),
            };
        }

        // `id` を省略した行（移行済み表）の採番は書き込み段が文脈から行う。autocommit で文脈が無い
        // 場合だけ、セッション状態なしの採番スコープを張る（`execute_insert_returning_in` と同じ）。
        let _local_scope = match (mode, bounds.iter().any(|b| b.id_omitted)) {
            (InsertSelectTxn::Autocommit, true)
                if crate::sql::sequence_scope::current().is_none() =>
            {
                Some(
                    crate::sql::sequence_scope::SequenceScope::enter_sessionless(
                        std::sync::Arc::clone(self.storage.sequence_allocator()),
                    ),
                )
            }
            _ => None,
        };
        let target = mode.target(&self.storage);
        match returning {
            None => crate::sql::exec::execute_insert_batch_with_schema_in(
                target,
                ctx,
                &bounds,
                self.ledger_mode,
                Some(&schema),
                Some(&self.trigger_runtime.bind(self)),
            )
            .map(SqlOutcome::Insert),
            Some(projection) => crate::sql::exec::execute_insert_returning_in(
                target,
                ctx,
                &bounds,
                self.ledger_mode,
                &projection,
                &schema,
                Some(&self.trigger_runtime.bind(self)),
            )
            .map(SqlOutcome::Returning),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::{ColumnDef, ColumnType};
    use crate::result_limits::ResultLimits;
    use crate::sql::exec::Cell;
    use crate::storage::{Storage, Visibility};
    use crate::test_util::temp_db::tempdir;

    fn open(dir: &std::path::Path) -> EngineCore {
        let storage = Storage::open(dir.join("db.redb")).expect("open storage");
        for name in ["src", "dst"] {
            storage
                .create_table(&TableSchema::new(
                    name,
                    vec![
                        ColumnDef::new("embedding", ColumnType::Vector(2), false),
                        ColumnDef::new("lang", ColumnType::Text, false),
                    ],
                ))
                .expect("create table");
        }
        EngineCore::from_storage(storage, Box::new(crate::kernel::CpuScalarProvider))
    }

    fn ctx(tenant: &str) -> PolicyContext {
        PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
            .expect("valid tenant")
    }

    fn run(core: &EngineCore, c: &PolicyContext, sql: &str) -> Result<SqlOutcome, SqlSurfaceError> {
        let mut s = SessionState::default();
        core.execute_sql_in_session(c, &mut s, sql)
    }

    fn seed(core: &EngineCore, c: &PolicyContext, table: &str, n: u64, op: &str) {
        let rows: Vec<String> = (1..=n)
            .map(|i| format!("({i}, '[{i}.0,0.0]', 'ja')"))
            .collect();
        run(
            core,
            c,
            &format!(
                "INSERT INTO {table} (id, embedding, lang) VALUES {} USING OPERATION_ID '{op}'",
                rows.join(", ")
            ),
        )
        .expect("seed");
    }

    fn select_stmt(core: &EngineCore, sql: &str) -> Statement {
        let tokens = crate::sql::lexer::tokenize(sql).expect("tokenize");
        crate::sql::allowlist::validate_sql_tokens(&tokens, &core.storage).expect("validate")
    }

    fn count(core: &EngineCore, c: &PolicyContext, table: &str) -> u64 {
        let SqlOutcome::Query(q) =
            run(core, c, &format!("SELECT COUNT(*) FROM {table}")).expect("count")
        else {
            panic!("expected query");
        };
        match q.rows[0].cells[0] {
            Cell::Integer(v) => v,
            ref o => panic!("unexpected {o:?}"),
        }
    }

    /// 文ハッシュ（#1734）。`INSERT INTO <table> <select>` のトークン列から導く（句の有無は無関係）。
    fn test_stmt_hash(table: &str, select: &str) -> ContentHash {
        let sql = format!("INSERT INTO {table} {select}");
        let toks = crate::sql::lexer::tokenize(&sql).expect("tokenize");
        crate::recovery::content_hash::for_insert_select(
            crate::recovery::content_hash::strip_operation_id_clause(&toks),
        )
        .expect("hash")
    }

    fn insert_select(
        core: &EngineCore,
        c: &PolicyContext,
        select: &str,
        op: &str,
    ) -> Result<SqlOutcome, SqlSurfaceError> {
        let cols = vec![
            "id".to_string(),
            "embedding".to_string(),
            "lang".to_string(),
        ];
        let mut s = SessionState::default();
        core.execute_insert_select(
            InsertSelectTxn::Autocommit,
            c,
            &mut s,
            InsertSelectRequest {
                table_name: "dst",
                columns: Some(&cols),
                select: select_stmt(core, select),
                operation_id: Some(OperationId::parse(op).expect("op id")),
                statement_hash: test_stmt_hash("dst", select),
                returning: None,
                on_conflict: None,
                limit_injected: false,
            },
        )
    }

    // 対象ビヘイビア: SQL-51・TABLE-24（ポインタ）。所有 SEQUENCE の無い移行済み表で `id` を省略すると、
    // 内側の採番の前に `23502`（内側が 0 行でも同じ）。SQL ではこの状態を作れないため移行の 1 段目だけを通す。
    #[test]
    fn migrated_table_without_id_sequence_is_rejected_before_consuming() {
        let dir = tempdir();
        let storage = Storage::open(dir.path().join("db.redb")).expect("open storage");
        storage
            .create_table(&TableSchema::new(
                "items",
                vec![ColumnDef::new("n", ColumnType::BigInt, true)],
            ))
            .expect("create items");
        crate::catalog::legacy_id_migration::migrate_marks_only(&storage).expect("migrate");
        let core = EngineCore::from_storage(storage, Box::new(crate::kernel::CpuScalarProvider));
        let a = ctx("tenant-a");
        let mut s = SessionState::default();
        s.allow_ddl();
        core.execute_sql_in_session(&a, &mut s, "CREATE SEQUENCE sq START 1")
            .expect("create sequence");
        for sql in [
            "INSERT INTO items (n) SELECT nextval('sq')",
            "INSERT INTO items (n) SELECT nextval('sq') WHERE false",
        ] {
            let err = core
                .execute_sql_in_session(&a, &mut s, sql)
                .expect_err("must fail");
            assert_eq!(err.wire_code(), "23502", "{sql}");
        }
        let SqlOutcome::Query(q) = core
            .execute_sql_in_session(&a, &mut s, "SELECT nextval('sq')")
            .expect("nextval")
        else {
            panic!("expected query");
        };
        assert_eq!(q.rows[0].cells[0], Cell::SignedInteger(1));
    }

    // 対象ビヘイビア: SQL-51（ポインタ）。`FROM` なしの定数式 SELECT も内部エラーにならず挿入できる。
    #[test]
    fn const_select_inner_is_accepted() {
        let dir = tempdir();
        let core = open(dir.path());
        let a = ctx("tenant-a");
        core.storage
            .create_table(&TableSchema::new(
                "plain",
                vec![ColumnDef::new("lang", ColumnType::Text, false)],
            ))
            .expect("create plain");
        let cols = vec!["id".to_string(), "lang".to_string()];
        let mut s = SessionState::default();
        let out = core
            .execute_insert_select(
                InsertSelectTxn::Autocommit,
                &a,
                &mut s,
                InsertSelectRequest {
                    table_name: "plain",
                    columns: Some(&cols),
                    select: select_stmt(&core, "SELECT 1, 'ja'"),
                    operation_id: Some(OperationId::parse("op-const").expect("op id")),
                    statement_hash: test_stmt_hash("t", "s389"),
                    returning: None,
                    on_conflict: None,
                    limit_injected: false,
                },
            )
            .expect("const select insert");
        assert!(matches!(
            out,
            SqlOutcome::Insert(InsertOutcome {
                rows_affected: 1,
                ..
            })
        ));
        assert_eq!(count(&core, &a, "plain"), 1);
    }

    // 対象ビヘイビア: SQL-51・RLS-7（ポインタ）。他テナントの Private 行は材料にならない。
    #[test]
    fn inner_select_applies_rls_of_writing_session() {
        let dir = tempdir();
        let core = open(dir.path());
        let a = ctx("tenant-a");
        let b = ctx("tenant-b");
        seed(&core, &a, "src", 2, "op-seed-a");
        seed(&core, &b, "src", 3, "op-seed-b");

        let out = insert_select(
            &core,
            &a,
            "SELECT id, embedding, lang FROM src LIMIT 100",
            "op-is-a",
        )
        .expect("insert select");
        assert!(matches!(
            out,
            SqlOutcome::Insert(InsertOutcome {
                rows_affected: 2,
                ..
            })
        ));
        assert_eq!(count(&core, &a, "dst"), 2);
        // B の視点では A の挿入行は見えない（所有は A の Private 行）。
        assert_eq!(count(&core, &b, "dst"), 0);
    }

    // 対象ビヘイビア: SQL-51・RLS-10（ポインタ）。他テナントの行だけに当たる場合は
    // 該当行が存在しない場合と同じ応答（`INSERT 0 0`）になる。
    #[test]
    fn invisible_rows_behave_like_no_rows() {
        let dir = tempdir();
        let core = open(dir.path());
        let a = ctx("tenant-a");
        let b = ctx("tenant-b");
        seed(&core, &b, "src", 3, "op-seed-b");

        let out = insert_select(
            &core,
            &a,
            "SELECT id, embedding, lang FROM src LIMIT 100",
            "op-is-none",
        )
        .expect("insert select");
        assert!(matches!(
            out,
            SqlOutcome::Insert(InsertOutcome {
                rows_affected: 0,
                ..
            })
        ));
        assert_eq!(count(&core, &a, "dst"), 0);
    }

    // 対象ビヘイビア: SQL-51・SQL-34（ポインタ）。結果行数上限の超過は `54000`・副作用なし。
    #[test]
    fn result_row_cap_overflow_is_54000_without_side_effects() {
        let dir = tempdir();
        let core = open(dir.path()).with_result_limits(ResultLimits::new(2));
        let a = ctx("tenant-a");
        seed(&core, &a, "src", 5, "op-seed-a");

        let err = insert_select(
            &core,
            &a,
            "SELECT id, embedding, lang FROM src",
            "op-is-cap",
        )
        .unwrap_err();
        assert_eq!(err.wire_code(), "54000");
        assert_eq!(count(&core, &a, "dst"), 0);
    }

    // 対象ビヘイビア: SQL-51・INDEX-4（ポインタ）。挿入行数上限の超過も `54000`・副作用なし。
    #[test]
    fn insert_row_limit_overflow_is_54000_without_side_effects() {
        let dir = tempdir();
        let core = open(dir.path()).with_dml_limits(crate::sql::parser::DmlLimits {
            max_insert_rows_per_statement: std::num::NonZeroUsize::new(2),
            ..Default::default()
        });
        let a = ctx("tenant-a");
        seed(&core, &a, "src", 2, "op-seed-a");
        // 上限 2 のため seed は 2 行まで。3 行目は別 INSERT で足す。
        run(
            &core,
            &a,
            "INSERT INTO src (id, embedding, lang) VALUES (3, '[3.0,0.0]', 'ja') \
             USING OPERATION_ID 'op-seed-3'",
        )
        .expect("seed 3");

        let err = insert_select(
            &core,
            &a,
            "SELECT id, embedding, lang FROM src LIMIT 100",
            "op-is-limit",
        )
        .unwrap_err();
        assert_eq!(err.wire_code(), "54000");
        assert_eq!(count(&core, &a, "dst"), 0);
    }

    // 対象ビヘイビア: SQL-51・INDEX-4（ポインタ）。結果が 1 行でもバイト量上限を超えれば
    // 54000 で拒否され、何も挿入されない。
    #[test]
    fn single_row_result_is_subject_to_byte_limit() {
        let dir = tempdir();
        let core = open(dir.path());
        let a = ctx("tenant-a");
        seed(&core, &a, "src", 1, "op-seed-single");
        let core = core.with_batch_limits(crate::batch_limits::BatchLimits {
            max_files_per_batch: 64,
            max_file_body_bytes: 1,
            max_batch_total_bytes: 1_000_000,
            max_batch_chunks: 1_000_000,
        });
        let err = insert_select(
            &core,
            &a,
            "SELECT id, embedding, lang FROM src LIMIT 100",
            "op-is-single",
        )
        .unwrap_err();
        assert_eq!(err.wire_code(), "54000");
        assert_eq!(count(&core, &a, "dst"), 0);
    }

    // 対象ビヘイビア: SQL-51（ポインタ）。途中行の制約違反で文全体が拒否され 1 行も残らない。
    #[test]
    fn constraint_violation_rejects_whole_statement() {
        let dir = tempdir();
        let core = open(dir.path());
        let a = ctx("tenant-a");
        seed(&core, &a, "src", 3, "op-seed-a");
        seed(&core, &a, "dst", 1, "op-seed-dst");

        // dst に id=1 が既にあり、src の id=1 と衝突する。
        let err = insert_select(
            &core,
            &a,
            "SELECT id, embedding, lang FROM src LIMIT 100",
            "op-is-dup",
        )
        .unwrap_err();
        assert_eq!(err.wire_code(), "23505");
        assert_eq!(count(&core, &a, "dst"), 1);
    }

    // 対象ビヘイビア: SQL-51・RECOVER-10（ポインタ）。同じ operation_id・同じ文の再送は二重挿入しない。
    #[test]
    fn same_operation_id_resend_does_not_double_insert() {
        let dir = tempdir();
        let core = open(dir.path());
        let a = ctx("tenant-a");
        seed(&core, &a, "src", 2, "op-seed-a");
        let sql = "SELECT id, embedding, lang FROM src LIMIT 100";
        insert_select(&core, &a, sql, "op-is-resend").expect("first");
        let _ = insert_select(&core, &a, sql, "op-is-resend");
        assert_eq!(count(&core, &a, "dst"), 2);
    }

    // 対象ビヘイビア: SQL-51・SQL-21（ポインタ）。RETURNING は VALUES 形と同じ列・行を返す。
    #[test]
    fn returning_matches_values_form() {
        let dir = tempdir();
        let core = open(dir.path());
        let a = ctx("tenant-a");
        seed(&core, &a, "src", 2, "op-seed-a");

        let returning_stmt = crate::sql::allowlist::validate_insert(
            "INSERT INTO dst (id, embedding, lang) VALUES (1, '[1.0,0.0]', 'ja') \
             RETURNING id, lang USING OPERATION_ID 'op-shape'",
            &core.storage,
            core.ledger_mode,
        )
        .expect("validate");
        let projection = returning_stmt.returning.clone().expect("returning");
        let cols = vec![
            "id".to_string(),
            "embedding".to_string(),
            "lang".to_string(),
        ];
        let mut s = SessionState::default();
        let out = core
            .execute_insert_select(
                InsertSelectTxn::Autocommit,
                &a,
                &mut s,
                InsertSelectRequest {
                    table_name: "dst",
                    columns: Some(&cols),
                    select: select_stmt(
                        &core,
                        "SELECT id, embedding, lang FROM src ORDER BY id LIMIT 100",
                    ),
                    operation_id: Some(OperationId::parse("op-is-ret").expect("op")),
                    statement_hash: test_stmt_hash("t", "s578"),
                    returning: Some(&projection),
                    on_conflict: None,
                    limit_injected: false,
                },
            )
            .expect("insert select returning");
        let SqlOutcome::Returning(sel) = out else {
            panic!("expected returning");
        };

        let values = run(
            &core,
            &a,
            "INSERT INTO src (id, embedding, lang) VALUES (11, '[1.0,0.0]', 'ja'), \
             (12, '[2.0,0.0]', 'ja') RETURNING id, lang USING OPERATION_ID 'op-values'",
        )
        .expect("values");
        let SqlOutcome::Returning(val) = values else {
            panic!("expected returning");
        };
        assert_eq!(sel.result.columns, val.result.columns);
        assert_eq!(sel.rows_affected, 2);
        assert_eq!(sel.result.rows.len(), val.result.rows.len());
        // 疑似列 id の値だけが異なる（挿入元の id と VALUES の id）。ほかのセルは一致する。
        assert_eq!(sel.result.rows[0].cells[1..], val.result.rows[0].cells[1..]);
    }

    // 対象ビヘイビア: SQL-51・SQL-21（ポインタ）。0 行でも RETURNING の列だけを返す。
    #[test]
    fn zero_rows_with_returning_returns_columns_only() {
        let dir = tempdir();
        let core = open(dir.path());
        let a = ctx("tenant-a");
        let stmt = crate::sql::allowlist::validate_insert(
            "INSERT INTO dst (id, embedding, lang) VALUES (1, '[1.0,0.0]', 'ja') \
             RETURNING * USING OPERATION_ID 'op-shape'",
            &core.storage,
            core.ledger_mode,
        )
        .expect("validate");
        let projection = stmt.returning.clone().expect("returning");
        let cols = vec![
            "id".to_string(),
            "embedding".to_string(),
            "lang".to_string(),
        ];
        let mut s = SessionState::default();
        let out = core
            .execute_insert_select(
                InsertSelectTxn::Autocommit,
                &a,
                &mut s,
                InsertSelectRequest {
                    table_name: "dst",
                    columns: Some(&cols),
                    select: select_stmt(&core, "SELECT id, embedding, lang FROM src LIMIT 100"),
                    operation_id: Some(OperationId::parse("op-zero").expect("op")),
                    statement_hash: test_stmt_hash("t", "s634"),
                    returning: Some(&projection),
                    on_conflict: None,
                    limit_injected: false,
                },
            )
            .expect("insert select");
        let SqlOutcome::Returning(r) = out else {
            panic!("expected returning");
        };
        assert_eq!(r.rows_affected, 0);
        assert!(r.result.rows.is_empty());
        assert!(!r.result.columns.is_empty());
    }

    // 対象ビヘイビア: SQL-51・SQL-49（ポインタ）。ON CONFLICT との併用は UPSERT 経路へ流れる（Issue #2614）。
    #[test]
    fn on_conflict_routes_rows_through_upsert_path() {
        let dir = tempdir();
        let core = open(dir.path());
        let a = ctx("tenant-a");
        seed(&core, &a, "src", 3, "seed-src");
        seed(&core, &a, "dst", 1, "seed-dst");
        let out = run(
            &core,
            &a,
            "INSERT INTO dst (id, embedding, lang) SELECT id, embedding, lang FROM src LIMIT 100 \
             ON CONFLICT (id) DO NOTHING USING OPERATION_ID 'op-oc-1'",
        )
        .expect("insert select on conflict");
        let SqlOutcome::Insert(o) = out else {
            panic!("expected insert outcome");
        };
        // id=1 は衝突して飛ばされ、id=2・3 だけが入る。
        assert_eq!(o.rows_affected, 2);
        assert_eq!(count(&core, &a, "dst"), 3);
        // 同じ文脈で DO UPDATE の文内重複は 21000 で文全体が拒否される。
        let err = run(
            &core,
            &a,
            "INSERT INTO dst (id, embedding, lang) SELECT 1, embedding, lang FROM src LIMIT 100 \
             ON CONFLICT (id) DO UPDATE SET lang = EXCLUDED.lang USING OPERATION_ID 'op-oc-2'",
        )
        .unwrap_err();
        assert_eq!(err.wire_code(), "21000");
        assert_eq!(count(&core, &a, "dst"), 3);
    }

    fn ddl(core: &EngineCore, c: &PolicyContext, sql: &str) {
        let mut s = SessionState::default();
        s.allow_ddl();
        core.execute_sql_in_session(c, &mut s, sql).expect("ddl");
    }

    fn insert_select_into(
        core: &EngineCore,
        c: &PolicyContext,
        mode: InsertSelectTxn<'_>,
        table: &str,
        cols: &[&str],
        select: &str,
        op: &str,
    ) -> Result<SqlOutcome, SqlSurfaceError> {
        let cols: Vec<String> = cols.iter().map(|c| c.to_string()).collect();
        let mut s = SessionState::default();
        core.execute_insert_select(
            mode,
            c,
            &mut s,
            InsertSelectRequest {
                table_name: table,
                columns: Some(&cols),
                select: select_stmt(core, select),
                operation_id: Some(OperationId::parse(op).expect("op id")),
                statement_hash: test_stmt_hash(table, select),
                returning: None,
                on_conflict: None,
                limit_injected: false,
            },
        )
    }

    // 対象ビヘイビア: SQL-51（ポインタ）。自己参照でも挿入行を同じ文が読まない（行数がちょうど 2 倍）。
    #[test]
    fn self_reference_doubles_row_count_exactly() {
        let dir = tempdir();
        let core = open(dir.path());
        let a = ctx("tenant-a");
        ddl(
            &core,
            &a,
            "CREATE TABLE selfref (n INTEGER NOT NULL, lang TEXT)",
        );
        run(
            &core,
            &a,
            "INSERT INTO selfref (n, lang) VALUES (1, 'a'), (2, 'b'), (3, 'c') \
             USING OPERATION_ID 'op-seed-self'",
        )
        .expect("seed");
        insert_select_into(
            &core,
            &a,
            InsertSelectTxn::Autocommit,
            "selfref",
            &["n", "lang"],
            "SELECT n, lang FROM selfref LIMIT 100",
            "op-self",
        )
        .expect("self insert select");
        assert_eq!(count(&core, &a, "selfref"), 6);
    }

    // 対象ビヘイビア: SQL-51（ポインタ）。代入変換（整数の拡大・NUMERIC 再検証）と、
    // 変換失敗（VARCHAR 超過 `22001`・NOT NULL `23502`）で何も残らないこと。
    #[test]
    fn assignment_conversion_and_failures_leave_nothing() {
        let dir = tempdir();
        let core = open(dir.path());
        let a = ctx("tenant-a");
        ddl(&core, &a, "CREATE TABLE s1 (n INTEGER, t TEXT)");
        ddl(
            &core,
            &a,
            "CREATE TABLE d1 (b BIGINT NOT NULL, m NUMERIC(10,2), v VARCHAR(3))",
        );
        run(
            &core,
            &a,
            "INSERT INTO s1 (n, t) VALUES (1, 'abc'), (2, 'abcd') USING OPERATION_ID 'op-s1'",
        )
        .expect("seed");

        let err = insert_select_into(
            &core,
            &a,
            InsertSelectTxn::Autocommit,
            "d1",
            &["b", "m", "v"],
            "SELECT n, n, t FROM s1 LIMIT 100",
            "op-conv-bad",
        )
        .unwrap_err();
        assert_eq!(err.wire_code(), "22001");
        assert_eq!(count(&core, &a, "d1"), 0);

        let out = insert_select_into(
            &core,
            &a,
            InsertSelectTxn::Autocommit,
            "d1",
            &["b", "m", "v"],
            "SELECT n, n, t FROM s1 WHERE n = 1 LIMIT 100",
            "op-conv-ok",
        )
        .expect("convert");
        assert!(matches!(
            out,
            SqlOutcome::Insert(InsertOutcome {
                rows_affected: 1,
                ..
            })
        ));
        assert_eq!(count(&core, &a, "d1"), 1);

        // NOT NULL 列（省略列 b）への NULL。
        let err = insert_select_into(
            &core,
            &a,
            InsertSelectTxn::Autocommit,
            "d1",
            &["v"],
            "SELECT t FROM s1 WHERE n = 1 LIMIT 100",
            "op-conv-null",
        )
        .unwrap_err();
        assert_eq!(err.wire_code(), "23502");
        assert_eq!(count(&core, &a, "d1"), 1);
    }

    // 対象ビヘイビア: SQL-51・SQL-31（ポインタ）。明示トランザクションでは自分の未 commit の行を
    // 読み取り源にも使え、破棄（ROLLBACK 相当）で何も残らず、commit で残る。
    #[test]
    fn in_txn_sees_own_writes_and_rolls_back() {
        let dir = tempdir();
        let core = open(dir.path());
        let a = ctx("tenant-a");
        ddl(&core, &a, "CREATE TABLE s2 (n INTEGER)");
        ddl(&core, &a, "CREATE TABLE d2 (n INTEGER)");
        run(
            &core,
            &a,
            "INSERT INTO s2 (n) VALUES (1), (2) USING OPERATION_ID 'op-s2'",
        )
        .expect("seed");

        {
            let txn = core.storage.begin_write_txn().expect("write txn");
            insert_select_into(
                &core,
                &a,
                InsertSelectTxn::InTxn(&txn),
                "d2",
                &["n"],
                "SELECT n FROM s2 LIMIT 100",
                "op-txn-1",
            )
            .expect("first");
            // 自トランザクションの未 commit 行を内側 SELECT が読む（d2 -> d2）。
            let out = insert_select_into(
                &core,
                &a,
                InsertSelectTxn::InTxn(&txn),
                "d2",
                &["n"],
                "SELECT n FROM d2 LIMIT 100",
                "op-txn-2",
            )
            .expect("second reads own rows");
            assert!(matches!(
                out,
                SqlOutcome::Insert(InsertOutcome {
                    rows_affected: 2,
                    ..
                })
            ));
            // 破棄（ROLLBACK 相当）。
        }
        assert_eq!(count(&core, &a, "d2"), 0);

        let txn = core.storage.begin_write_txn().expect("write txn");
        insert_select_into(
            &core,
            &a,
            InsertSelectTxn::InTxn(&txn),
            "d2",
            &["n"],
            "SELECT n FROM s2 LIMIT 100",
            "op-txn-3",
        )
        .expect("insert");
        crate::recovery::commit_boundary::commit(txn).expect("commit");
        assert_eq!(count(&core, &a, "d2"), 2);
    }

    const ALL_SRC: &str = "SELECT id, embedding, lang FROM src LIMIT 100";

    // 対象ビヘイビア: SQL-51 (5)・RECOVER-10/11（ポインタ）。結果が変わった後の同一文の再送は、
    // 結果値ベースの `22023` ではなく文ハッシュ照合の `23505` になり、二重挿入しない。
    #[test]
    fn resend_after_result_change_is_23505() {
        let dir = tempdir();
        let core = open(dir.path());
        let a = ctx("tenant-a");
        seed(&core, &a, "src", 2, "op-seed-a");
        insert_select(&core, &a, ALL_SRC, "op-is-chg").expect("first");
        assert_eq!(count(&core, &a, "dst"), 2);
        run(
            &core,
            &a,
            "INSERT INTO src (id, embedding, lang) VALUES (9, '[9.0,0.0]', 'ja') \
             USING OPERATION_ID 'op-seed-more'",
        )
        .expect("seed more");
        let err = insert_select(&core, &a, ALL_SRC, "op-is-chg").unwrap_err();
        assert_eq!(err.wire_code(), "23505");
        assert_eq!(count(&core, &a, "dst"), 2);
    }

    // 対象ビヘイビア: SQL-51 (5)・RECOVER-10（ポインタ）。同じ operation_id で別の文は `22023`。
    #[test]
    fn same_operation_id_different_statement_is_22023() {
        let dir = tempdir();
        let core = open(dir.path());
        let a = ctx("tenant-a");
        seed(&core, &a, "src", 2, "op-seed-a");
        insert_select(&core, &a, ALL_SRC, "op-is-diff").expect("first");
        let err = insert_select(
            &core,
            &a,
            "SELECT id, embedding, lang FROM src WHERE lang = 'ja' LIMIT 100",
            "op-is-diff",
        )
        .unwrap_err();
        assert_eq!(err.wire_code(), "22023");
        assert_eq!(count(&core, &a, "dst"), 2);
    }

    // 対象ビヘイビア: SQL-51 (5)・RECOVER-11（ポインタ）。初回が 0 行でも台帳に記録され、
    // 後日（元が増えた後）の同一 operation_id・同一文の再送は挿入せず `23505`。
    #[test]
    fn zero_row_first_run_is_recorded_in_ledger() {
        let dir = tempdir();
        let core = open(dir.path());
        let a = ctx("tenant-a");
        let out = insert_select(&core, &a, ALL_SRC, "op-is-zero").expect("zero rows");
        assert!(matches!(
            out,
            SqlOutcome::Insert(InsertOutcome {
                rows_affected: 0,
                ..
            })
        ));
        seed(&core, &a, "src", 2, "op-seed-a");
        let err = insert_select(&core, &a, ALL_SRC, "op-is-zero").unwrap_err();
        assert_eq!(err.wire_code(), "23505");
        assert_eq!(count(&core, &a, "dst"), 0);
    }

    // 対象ビヘイビア: SQL-51 (5)（ポインタ）。照合は内側 SELECT の評価前: 記録済みの operation_id・
    // 同一文ハッシュなら、評価すれば形不一致（`XX000`）になる SELECT でも `23505` で拒否する。
    #[test]
    fn ledger_precheck_runs_before_inner_select_evaluation() {
        let dir = tempdir();
        let core = open(dir.path());
        let a = ctx("tenant-a");
        seed(&core, &a, "src", 2, "op-seed-a");
        insert_select(&core, &a, ALL_SRC, "op-is-pre").expect("first");
        let cols = vec![
            "id".to_string(),
            "embedding".to_string(),
            "lang".to_string(),
        ];
        let mut s = SessionState::default();
        let err = core
            .execute_insert_select(
                InsertSelectTxn::Autocommit,
                &a,
                &mut s,
                InsertSelectRequest {
                    table_name: "dst",
                    columns: Some(&cols),
                    select: select_stmt(&core, "SELECT id FROM src LIMIT 1"),
                    operation_id: Some(OperationId::parse("op-is-pre").expect("op id")),
                    statement_hash: test_stmt_hash("dst", ALL_SRC),
                    returning: None,
                    on_conflict: None,
                    limit_injected: false,
                },
            )
            .unwrap_err();
        assert_eq!(err.wire_code(), "23505");
    }

    // 対象ビヘイビア: SQL-51 (5)・SQL-31（ポインタ）。明示トランザクションでも 0 行の記録・再送の
    // 照合が働く（commit 後の同一文の再送は `23505`）。
    #[test]
    fn in_txn_zero_row_run_is_recorded_and_resend_is_23505() {
        let dir = tempdir();
        let core = open(dir.path());
        let a = ctx("tenant-a");
        let txn = core.storage.begin_write_txn().expect("write txn");
        insert_select_into(
            &core,
            &a,
            InsertSelectTxn::InTxn(&txn),
            "dst",
            &["id", "embedding", "lang"],
            ALL_SRC,
            "op-txn-zero",
        )
        .expect("zero rows");
        let err = insert_select_into(
            &core,
            &a,
            InsertSelectTxn::InTxn(&txn),
            "dst",
            &["id", "embedding", "lang"],
            ALL_SRC,
            "op-txn-zero",
        )
        .unwrap_err();
        assert_eq!(err.wire_code(), "23505");
        crate::recovery::commit_boundary::commit(txn).expect("commit");
    }
}
