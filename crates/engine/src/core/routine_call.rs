//! `LANGUAGE sql|plpgsql` 関数の呼び出し位置の実行（Issue #2218・SQL-67 (5)。設計は
//! `docs/design/plpgsql-subset.md` の「Issue #2218 追記」）。
//!
//! 役割: `FROM` の無い `SELECT` がセッションのルーチンを呼ぶとき、`execute_in_active_txn` の
//! `ConstSelect` 腕がここへ来る。式の畳み込み（`sql::routine_fold`）が評価した引数を [`RoutineCallHost`]
//! が受け取り、`core::plpgsql_host` の入口（`run_routine_active`）で本体を呼び出し元と同じ Tx・
//! `PolicyContext`（RLS）・権限で実行する。ルーチンを呼ぶ文は暗黙 Tx（`execute_parsed_in_session_inner`
//! が `execute_subquery_dml_autocommit` へ振り分ける）か明示 Tx の上でだけ実行されるため、本体の書き込みは
//! 外側の文と同じ write txn に載り、失敗時は副作用が残らない。テナントを切り替える API は持たない。
//!
//! 揮発性のゲート: `IMMUTABLE`／`STABLE` の関数は書き込めず（`0A000`）、その本体から呼んだ入れ子の関数も
//! 書き込めない（PostgreSQL より厳しいが fail-closed。[`NonWritingGuard`]）。呼び出し深さ（`54001`）と
//! 文数（`54000`）は `plpgsql::interp::ExecBudget` の共有カウンタが入れ子を跨いで数える。

use std::cell::Cell as StdCell;

use super::EngineCore;
use crate::plpgsql::host::PlScalar;
use crate::policy::PolicyContext;
use crate::sql::allowlist::{SequenceFunc, SqlSurfaceError, ValidatedConstSelect};
use crate::sql::mode::SessionState;
use crate::sql::routine_fold::{RoutineInvoker, SequenceArgName, SequenceInvoker};
use crate::sql::temp_rows::TempRowStore;
use crate::sql::transaction::SessionTransaction;
use crate::sql::udf_call::RoutineDefinition;

thread_local! {
    /// 書き込み不可の関数の実行中（入れ子の深さ）。0 でなければ入れ子の呼び出しも書き込めない。
    static NON_WRITING: StdCell<usize> = const { StdCell::new(0) };
}

/// 書き込み不可の関数の実行区間を現スレッドへ張る RAII（エラー・早期 return でも戻す）。
struct NonWritingGuard;

impl NonWritingGuard {
    fn enter() -> Self {
        NON_WRITING.with(|c| c.set(c.get().saturating_add(1)));
        Self
    }
}

impl Drop for NonWritingGuard {
    fn drop(&mut self) {
        NON_WRITING.with(|c| c.set(c.get().saturating_sub(1)));
    }
}

/// 書き込み不可の関数の実行中か。
fn in_non_writing_call() -> bool {
    NON_WRITING.with(StdCell::get) > 0
}

/// ルーチン `def` の起動の書き込み可否と、書き込み不可なら区間を張る RAII を返す（スカラー位置の
/// 起動 [`RoutineCallHost::invoke`] と FROM 句の関数呼び出し [`EngineCore::execute_function_scan`] が
/// 同じ規則を共有する。`IMMUTABLE`／`STABLE` の関数とその入れ子は書き込めない）。
fn enter_routine_call(def: &RoutineDefinition) -> (bool, Option<NonWritingGuard>) {
    let may_write = def.attrs.allows_writes() && !in_non_writing_call();
    (may_write, (!may_write).then(NonWritingGuard::enter))
}

/// [`RoutineInvoker`] の core 実装。1 回の文の実行の間だけ生きる（`'e` は `EngineCore` と Tx の寿命）。
struct RoutineCallHost<'a, 'e> {
    core: &'e EngineCore,
    ctx: &'a PolicyContext,
    session: &'a mut SessionState,
    txn: &'a mut SessionTransaction<'e>,
    /// 呼び出しを禁じる SEQUENCE の内部 ID（書き込み段が同じ SEQUENCE から採番する `INSERT ... SELECT`）。
    forbidden_sequence: Option<u64>,
    /// 文の開始時点の権限を判定し終えた呼び出し。行ごとに最新の読み取り Tx を開かない。
    checked_at_start: Vec<(SequenceFunc, String)>,
}

/// 採番つきの走査・定数 SELECT を、別の文の内側として実行するときの採番前の条件。
pub(super) struct NumberingGuard<'a> {
    pub(super) forbidden_sequence: Option<u64>,
    /// 返す行数の上界を受け取る。残りの走査の後・最初の採番の前に呼ぶ。
    pub(super) check_rows: &'a dyn Fn(usize) -> Result<(), SqlSurfaceError>,
}

impl EngineCore {
    /// 名前引数を relation キーへ解決する。文字列リテラルは、簡易クエリの Parse と同じ規則（テナント SCHEMA の
    /// 修飾 → `search_path`）を実行セッションで適用する（Bind 後の文字列は Parse の書き換えを通らないため）。
    fn resolve_sequence_key_in(
        &self,
        ctx: &PolicyContext,
        session: &SessionState,
        txn: Option<&SessionTransaction<'_>>,
        name: &SequenceArgName,
    ) -> Result<String, SqlSurfaceError> {
        use crate::sql::lexer::{Keyword, Token};
        let SequenceArgName::Literal(lit) = name else {
            return crate::sql::sequence_fn::resolve_arg_name(name);
        };
        let mut tokens = vec![
            Token::Keyword(Keyword::Select),
            Token::Ident("nextval".to_string()),
            Token::Punct('('),
            Token::StringLiteral(lit.clone()),
            Token::Punct(')'),
        ];
        let tenant = ctx.tenant_id();
        let writer = match txn {
            Some(txn) => EngineCore::schema_resolve_writer(txn)?,
            None => None,
        };
        let resolver = self.schema_resolver_for_src(ctx, session, writer);
        crate::sql::relation_name::rewrite_relation_names_full(&mut tokens, Some(&resolver))?;
        let gate = self.resolve_search_path_for_statement(
            &mut tokens,
            session,
            tenant,
            writer.map(super::PathSnap::Writer),
            // 簡易クエリの Parse と同じ照会先。DDL 済みの Tx で消えた・改名した名前を確定済みカタログの在りで解決しない。
            txn.and_then(crate::sql::txn_overlay::probe_of),
        )?;
        if let Some(e) = gate.deferred {
            return Err(e);
        }
        match tokens.get(3) {
            Some(Token::Ident(key)) => {
                crate::sql::sequence_fn::resolve_arg_name(&SequenceArgName::Key(key.clone()))
            }
            Some(Token::StringLiteral(s)) => crate::sql::sequence_fn::normalize_sequence_name(s),
            _ => Err(SqlSurfaceError::Internal {
                detail: "internal error".to_string(),
            }),
        }
    }
}

impl RoutineCallHost<'_, '_> {
    fn resolve_sequence_key(&self, name: &SequenceArgName) -> Result<String, SqlSurfaceError> {
        self.core
            .resolve_sequence_key_in(self.ctx, self.session, Some(self.txn), name)
    }

    /// `key` が禁じた SEQUENCE なら `0A000`。内部 ID で比べる（名前の書き方に依らない）。
    /// 一致しても権限の無い主体には先に `42501` を返す（どれが禁じた SEQUENCE かを知らせない）。
    fn reject_forbidden(&self, func: SequenceFunc, key: &str) -> Result<(), SqlSurfaceError> {
        let Some(forbidden) = self.forbidden_sequence else {
            return Ok(());
        };
        // 判定できない状態は拒否する（呼び出し元は writer を取得済み）。
        let write_txn = self
            .txn
            .write_txn()
            .ok_or_else(|| SqlSurfaceError::Internal {
                detail: "internal error".to_string(),
            })?;
        let def = crate::catalog::sequence::resolve_sequence_in_src(write_txn, key)
            .map_err(|e| crate::sql::ddl::map_sequence_error(e, "nextval failed"))?;
        if def.id == forbidden {
            crate::sql::sequence_fn::check_sequence_access(
                write_txn,
                self.session,
                self.ctx.tenant_id(),
                func,
                key,
            )?;
            return Err(SqlSurfaceError::feature_not_supported(
                "INSERT ... SELECT cannot call nextval or currval on the sequence that fills the id column of the target table",
            ));
        }
        Ok(())
    }
}

/// 占有を持たない Tx の読み取りのスナップショット。2 つ目は `BEGIN` の時点か（真なら文の開始時点でも判定する）。
/// 占有を持つ・持たないの不変条件に反する状態は `XX000`。
fn unlocked_snapshot<'t>(
    txn: &'t SessionTransaction<'_>,
) -> Result<(&'t redb::ReadTransaction, bool), SqlSurfaceError> {
    match txn.read_source()? {
        crate::sql::transaction::TxnReadSource::BeginSnapshot(snap) => Ok((snap, true)),
        crate::sql::transaction::TxnReadSource::StatementSnapshot(snap) => Ok((snap, false)),
        _ => Err(SqlSurfaceError::Internal {
            detail: "internal error".to_string(),
        }),
    }
}

impl EngineCore {
    /// `begin` の時点で通した SEQUENCE の権限を、文の開始時点の確定済みの状態でも判定する（SQL-40。
    /// 権限を強制しないセッションには何もしない）。
    fn check_sequence_at_statement_start(
        &self,
        begin: &redb::ReadTransaction,
        session: &SessionState,
        tenant: &str,
        func: SequenceFunc,
        key: &str,
    ) -> Result<(), SqlSurfaceError> {
        if !crate::sql::privilege_gate::Principal::from_session(session).needs_acl_lookup() {
            return Ok(());
        }
        crate::sql::privilege_gate::read::require_at_statement_start(
            &self.storage,
            begin,
            &[],
            None,
            |latest| {
                crate::sql::sequence_fn::check_sequence_access(latest, session, tenant, func, key)
            },
        )
    }
}

/// 静的な `EXPLAIN` 用の事前検証だけを行う側（名前の解決と権限。値は消費しない）。
struct SequenceChecker<'a, 'e, R> {
    core: &'a EngineCore,
    ctx: &'a PolicyContext,
    session: &'a SessionState,
    txn: Option<&'a SessionTransaction<'e>>,
    read: &'a R,
}

impl<R: crate::storage::read_source::ReadSource> SequenceInvoker for SequenceChecker<'_, '_, R> {
    fn sequence_check(
        &mut self,
        func: SequenceFunc,
        name: &SequenceArgName,
    ) -> Result<(), SqlSurfaceError> {
        let key = self
            .core
            .resolve_sequence_key_in(self.ctx, self.session, self.txn, name)?;
        let tenant = self.ctx.tenant_id();
        crate::sql::sequence_fn::check_sequence_access(
            self.read,
            self.session,
            tenant,
            func,
            &key,
        )?;
        match self
            .txn
            .map(EngineCore::describe_snapshot)
            .transpose()?
            .flatten()
        {
            Some(begin) => {
                self.core
                    .check_sequence_at_statement_start(begin, self.session, tenant, func, &key)
            }
            None => Ok(()),
        }
    }

    fn sequence_call(
        &mut self,
        _func: SequenceFunc,
        _name: &SequenceArgName,
    ) -> Result<i64, SqlSurfaceError> {
        Err(SqlSurfaceError::Internal {
            detail: "internal error".to_string(),
        })
    }
}

impl RoutineCallHost<'_, '_> {
    /// `call` が `checked` に無ければ `check` を 1 回だけ流し、通った呼び出しを覚える。
    fn check_once_at_start(
        checked: &mut Vec<(SequenceFunc, String)>,
        call: (SequenceFunc, &str),
        check: impl FnOnce() -> Result<(), SqlSurfaceError>,
    ) -> Result<(), SqlSurfaceError> {
        if checked.iter().any(|(f, k)| *f == call.0 && k == call.1) {
            return Ok(());
        }
        check()?;
        checked.push((call.0, call.1.to_string()));
        Ok(())
    }
}

impl SequenceInvoker for RoutineCallHost<'_, '_> {
    /// 事前検証: 名前の解決と権限を確認する（採番・現在値の参照はしない）。
    fn sequence_check(
        &mut self,
        func: SequenceFunc,
        name: &SequenceArgName,
    ) -> Result<(), SqlSurfaceError> {
        let key = self.resolve_sequence_key(name)?;
        let tenant = self.ctx.tenant_id();
        if let Some(write_txn) = self.txn.write_txn() {
            crate::sql::sequence_fn::check_sequence_access(
                write_txn,
                self.session,
                tenant,
                func,
                &key,
            )?;
            return self.reject_forbidden(func, &key);
        }
        let (snap, from_begin) = unlocked_snapshot(self.txn)?;
        crate::sql::sequence_fn::check_sequence_access(snap, self.session, tenant, func, &key)?;
        if from_begin {
            Self::check_once_at_start(&mut self.checked_at_start, (func, &key), || {
                self.core
                    .check_sequence_at_statement_start(snap, self.session, tenant, func, &key)
            })?;
        }
        // 禁じる SEQUENCE の指定は writer 取得後の文だけが使う（指定があればここで拒否される）。
        self.reject_forbidden(func, &key)
    }

    /// 式位置の `nextval`／`currval`（Issue #4211）。名前の解決・権限・採番は standalone の `nextval` と
    /// 同じ順で行う。`nextval` は書き込み不可の関数の中では拒否し、READ ONLY Tx では `25006`。
    /// `currval` は値を消費しないため writer を取らず、writer 取得済みのときだけ同じ txn へ現在値を永続化する。
    fn sequence_call(
        &mut self,
        func: SequenceFunc,
        name: &SequenceArgName,
    ) -> Result<i64, SqlSurfaceError> {
        let key = self.resolve_sequence_key(name)?;
        // 事前検証を通らない呼び出しが届いても消費させない（消費の直前にも確かめる）。
        self.reject_forbidden(func, &key)?;
        let tenant = self.ctx.tenant_id();
        let storage = &self.core.storage;
        if func == SequenceFunc::Currval {
            let Some(write_txn) = self.txn.write_txn() else {
                let (snap, from_begin) = unlocked_snapshot(self.txn)?;
                // 順は 解決 → 権限（`BEGIN` の時点を読む形は両時点）→ 現在値。未定義の `55000` を権限の判定より先に返さない。
                crate::sql::sequence_fn::check_sequence_access(
                    snap,
                    self.session,
                    tenant,
                    func,
                    &key,
                )?;
                if from_begin {
                    Self::check_once_at_start(&mut self.checked_at_start, (func, &key), || {
                        self.core.check_sequence_at_statement_start(
                            snap,
                            self.session,
                            tenant,
                            func,
                            &key,
                        )
                    })?;
                }
                let value = crate::sql::sequence_fn::currval_value(
                    storage,
                    snap,
                    self.session,
                    tenant,
                    &key,
                )
                .map(|(v, _)| v)?;
                return Ok(value);
            };
            let value = crate::sql::sequence_fn::currval_value_persisting(
                storage,
                write_txn,
                self.session,
                tenant,
                &key,
            )?;
            self.txn.mark_sequence_written();
            return Ok(value);
        }
        if in_non_writing_call() {
            return Err(SqlSurfaceError::unsupported(
                "a non-volatile function cannot modify data",
            ));
        }
        // 占有を取る前に、同じ解決と権限の判定をする（Issue #4675。値は進めない。採番の直前にもう一度判定する）。
        // READ ONLY の Tx は、判定より先に下の `ensure_writer` が `25006` で拒否する。
        let acquires = self.txn.write_txn().is_none();
        if acquires
            && self.txn.access_mode() != Some(crate::sql::transaction::TxnAccessMode::ReadOnly)
        {
            let pre = storage
                .begin_preflight()
                .map_err(crate::catalog::table_lookup_error)?;
            crate::sql::sequence_fn::precheck_nextval_in_src(
                pre.read_txn(),
                self.session,
                tenant,
                &key,
            )?;
        }
        self.txn.ensure_writer(self.ctx)?;
        // 実行のときに決まる名前は、文の要求に SCHEMA が載らない。占有の後の状態で解決し直し、`USAGE` も見る。
        if acquires && self.resolve_sequence_key(name)? != key {
            return Err(SqlSurfaceError::SerializationFailure);
        }
        let write_txn = self
            .txn
            .write_txn()
            .ok_or_else(|| SqlSurfaceError::Internal {
                detail: "internal error".to_string(),
            })?;
        let value =
            crate::sql::sequence_fn::nextval_value(storage, write_txn, self.session, tenant, &key)?;
        self.txn.mark_sequence_written();
        Ok(value)
    }
}

impl RoutineInvoker for RoutineCallHost<'_, '_> {
    fn invoke(
        &mut self,
        def: &RoutineDefinition,
        args: Vec<PlScalar>,
    ) -> Result<PlScalar, SqlSurfaceError> {
        let (may_write, _guard) = enter_routine_call(def);
        // 外側の文の接続情報を本体の中の文へ漏らさない。
        let _mask = crate::sql::session_settings::SessionInfoScope::mask();
        let _schema_mask = crate::sql::search_path::SchemaFnScope::mask();
        self.core
            .run_routine_active(self.ctx, self.session, self.txn, def, args, may_write)
    }
}

impl EngineCore {
    /// `parsed` が、セッションのルーチンを呼ぶ `FROM` なし `SELECT` か。autocommit の入口が暗黙 Tx へ
    /// 振り分ける判定に使う（ルーチンが 1 件も無いセッションでは式木を走査しない）。
    pub(super) fn calls_session_routine(session: &SessionState, parsed: &super::ParsedSql) -> bool {
        use crate::sql::allowlist::Statement;
        // 実行を伴う `EXPLAIN ANALYZE` だけを暗黙 Tx へ載せる（静的な `EXPLAIN` は writer を取らない）。
        if matches!(
            Self::explained_sequence_scan(session, parsed),
            Some((_, true))
        ) {
            return true;
        }
        match parsed {
            super::ParsedSql::Statement(Statement::ConstSelect(v)) => {
                crate::sql::const_select::calls_routine(v, session.udfs())
            }
            // Issue #2220: FROM 句の関数呼び出しは、組み込みの系列を除き構造で振り分ける（存在しない
            // 関数は実行段で `42883` にする。他の入口の `Internal` にしない）。
            super::ParsedSql::Statement(Statement::BufferedView(v)) => {
                Self::is_function_scan_view(v) && !Self::is_builtin_series_view(session, v)
            }
            // Issue #4280: 投影に `nextval`／`currval` を持つ単一表走査も暗黙 Tx で実行する。
            super::ParsedSql::Statement(Statement::Scan(v)) => {
                crate::sql::sequence_scan::scan_calls_sequence(v, session.udfs())
            }
            // 一時表の採番つき走査も、採番を永続側の Tx へ載せるため暗黙 Tx で実行する。
            super::ParsedSql::SessionRouted(_) => {
                super::temp_route::is_temp_sequence_scan(parsed, session)
            }
            // 採番の関数を持つ CTAS も暗黙 Tx で実行する（カタログを読まず広めに拾う）。DDL 権限の無い主体は
            // 振り分けず（writer の取得と OID の先取りを起こさせない）、自動コミットの腕が `42501` を返す。
            super::ParsedSql::CreateTableAs(v) => {
                crate::sql::privilege_gate::require_ddl(
                    session,
                    crate::sql::privilege_gate::DdlStatementKind::CreateTableAs,
                )
                .is_ok()
                    && super::txn_ddl::uses_sequence_function(&v.query_tokens)
            }
            // 内側に採番を持つ `INSERT ... SELECT` は、台帳の照合・採番・書き込みを 1 つの Tx で行う。
            super::ParsedSql::InsertSelect(v) => {
                super::insert_select_exec::insert_select_calls_sequence(session, v)
            }
            _ => false,
        }
    }

    /// `parsed` が `EXPLAIN` 系で包んだ永続表の採番つき単一表走査なら、その走査と、実行を伴うか
    /// （`ANALYZE`）を返す。一時側へ振り分けた文は対象外。
    pub(super) fn explained_sequence_scan<'p>(
        session: &SessionState,
        parsed: &'p super::ParsedSql,
    ) -> Option<(&'p crate::sql::allowlist::ValidatedScan, bool)> {
        use crate::sql::allowlist::{ExplainTarget, Statement};
        let (target, analyze) = match parsed {
            super::ParsedSql::Statement(Statement::Explain(target)) => (target, false),
            super::ParsedSql::ExplainAnalyze(ea) => (&ea.target, true),
            super::ParsedSql::ExplainJson(inner) | super::ParsedSql::ExplainVerbose(inner) => {
                return Self::explained_sequence_scan(session, inner)
            }
            super::ParsedSql::SessionRouted(routed) if routed.is_persistent() => {
                return Self::explained_sequence_scan(session, routed.inner())
            }
            _ => return None,
        };
        match target {
            ExplainTarget::Scan(v)
                if crate::sql::sequence_scan::scan_calls_sequence(v, session.udfs()) =>
            {
                Some((v, analyze))
            }
            _ => None,
        }
    }

    /// 採番つき単一表走査の静的な `EXPLAIN`。名前と権限は実行と同じ順で検証し、値は消費せず writer も
    /// 取らない。計画の行は採番項目を除いた走査のもの。`txn` が `None` なら確定済みカタログを読む。
    pub(super) fn explain_sequence_scan(
        &self,
        ctx: &PolicyContext,
        session: &SessionState,
        txn: Option<&SessionTransaction<'_>>,
        validated: &crate::sql::allowlist::ValidatedScan,
    ) -> Result<crate::sql::SqlOutcome, SqlSurfaceError> {
        use crate::sql::transaction::TxnReadSource;
        match txn.map(SessionTransaction::read_source).transpose()? {
            Some(TxnReadSource::BeginSnapshot(snap) | TxnReadSource::StatementSnapshot(snap)) => {
                self.explain_sequence_scan_in(ctx, session, txn, validated, snap)
            }
            Some(TxnReadSource::Writer(w)) => {
                self.explain_sequence_scan_in(ctx, session, txn, validated, w)
            }
            Some(TxnReadSource::Committed) | None => {
                let read = self.statement_read_txn()?;
                self.explain_sequence_scan_in(ctx, session, txn, validated, &*read)
            }
        }
    }

    fn explain_sequence_scan_in<R: crate::storage::read_source::ReadSource>(
        &self,
        ctx: &PolicyContext,
        session: &SessionState,
        txn: Option<&SessionTransaction<'_>>,
        validated: &crate::sql::allowlist::ValidatedScan,
        read: &R,
    ) -> Result<crate::sql::SqlOutcome, SqlSurfaceError> {
        let udfs = session.udfs().clone();
        let plan = crate::sql::sequence_scan::split(validated, &udfs, &self.result_limits)?;
        let calls = crate::sql::const_select::session_calls(&plan.items);
        let _schema_fn = if calls.any() {
            let writer = match txn {
                Some(txn) => EngineCore::schema_fn_writer(txn)?,
                None => None,
            };
            let values = self.schema_fn_values(ctx, session, writer, calls)?;
            Some(crate::sql::search_path::SchemaFnScope::enter(
                crate::sql::search_path::SchemaFnMode::Values(values),
            ))
        } else {
            None
        };
        let schema = super::table_schema_in(read, plan.remaining.table_name())?;
        let columns = match plan.hidden_columns(&schema)? {
            Some(columns) => columns,
            // 表に無い名前は走査の束縛にエラー（`42703` 等）を出させる。
            None => {
                self.run_relational_explain_scan_in(&plan.remaining, session, read)?;
                return Err(crate::sql::sequence_scan::unsupported());
            }
        };
        let items = plan.items_for_row(&plan.items, &udfs, &columns, None)?;
        let mut checker = SequenceChecker {
            core: self,
            ctx,
            session,
            txn,
            read,
        };
        crate::sql::const_select::preflight_sequences(&items, &udfs, &mut checker)?;
        let outcome = self.run_relational_explain_scan_in(&plan.remaining, session, read)?;
        // 採番項目を参照する並べ替えキーの型は、Describe と同じ関数で確かめる。
        if plan.post_sort.is_some() {
            let bound = crate::sql::parser::bind_scan_with_dummy_flags(
                &plan.remaining,
                &schema,
                &udfs,
                &[],
                &self.result_limits,
            )?;
            let columns = crate::sql::describe::scan_columns(&bound, &schema)?;
            Self::sequence_result_columns(&plan, &schema, &udfs, columns)?;
        }
        Ok(outcome)
    }

    /// 採番を持つ内側の問い合わせの、採番前の検査。名前と権限を行の有無によらず確かめ、値は消費しない。
    /// - 前提: `query` は単一表走査か定数 SELECT で、`txn` は writer を取得済み
    /// - エラー: 不在は `42P01`、SEQUENCE でなければ `42809`、権限なしは `42501`。接続情報の関数との併用は
    ///   `0A000`（値を保存する文では、定数式の実行本体が張る接続情報の区間を使わせない）
    pub(super) fn preflight_numbering_query<'e>(
        &'e self,
        ctx: &PolicyContext,
        session: &mut SessionState,
        txn: &mut SessionTransaction<'e>,
        query: &crate::sql::allowlist::Statement,
    ) -> Result<(), SqlSurfaceError> {
        use crate::sql::allowlist::Statement;
        match query {
            // 残りの走査の `current_schema` 系は、実行と同じく値を解決してやり直す（検査は消費しない）。
            Statement::Scan(v) => {
                let writer = EngineCore::schema_fn_writer(txn)?;
                self.run_with_schema_fn(ctx, session, writer, query, |s| {
                    self.explain_sequence_scan(ctx, s, Some(txn), v).map(drop)
                })
            }
            Statement::ConstSelect(v) => {
                if crate::sql::const_select::uses_session_info_fn(v) {
                    return Err(crate::sql::session_settings::unsupported_here());
                }
                let udfs = session.udfs().clone();
                let writer = EngineCore::schema_added_writer(txn)?;
                let _schema_fn = self.enter_schema_fn_scope(ctx, session, v, writer)?;
                let mut host = RoutineCallHost {
                    core: self,
                    ctx,
                    session,
                    txn,
                    forbidden_sequence: None,
                    checked_at_start: Vec::new(),
                };
                crate::sql::const_select::preflight_sequences(v, &udfs, &mut host).map(drop)
            }
            _ => Err(SqlSurfaceError::Internal {
                detail: "internal error".to_string(),
            }),
        }
    }

    /// 残りの走査の結果列 `columns` から、採番項目を合流した文の結果列を作る（値は消費しない）。
    /// 採番項目を参照する `ORDER BY` のキーの型もここで確かめる。
    pub(super) fn sequence_result_columns(
        plan: &crate::sql::sequence_scan::SequenceScanPlan,
        schema: &crate::catalog::TableSchema,
        udfs: &crate::sql::udf_call::UdfRegistry,
        mut columns: Vec<crate::sql::exec::ColumnMeta>,
    ) -> Result<Vec<crate::sql::exec::ColumnMeta>, SqlSurfaceError> {
        let hidden = plan
            .hidden_columns(schema)?
            .ok_or_else(crate::sql::sequence_scan::unsupported)?;
        let items = plan.items_for_row(&plan.items, udfs, &hidden, None)?;
        let metas = crate::sql::const_select::bind_describe(&items, udfs)?.columns();
        if let Some(post) = &plan.post_sort {
            let shape = crate::sql::sequence_scan::merge(
                crate::sql::exec::QueryResult {
                    columns: columns.clone(),
                    rows: Vec::new(),
                },
                metas.clone(),
                Vec::new(),
                &plan.positions,
            )?;
            post.order_plan(&shape.columns, schema)?;
        }
        let hidden_total = hidden.len().saturating_add(plan.sort_hidden);
        columns.truncate(columns.len().saturating_sub(hidden_total));
        let empty = crate::sql::exec::QueryResult {
            columns,
            rows: Vec::new(),
        };
        Ok(crate::sql::sequence_scan::merge(empty, metas, Vec::new(), &plan.positions)?.columns)
    }

    /// `parsed` が、登録済みの利用者ルーチン（本体が書き込みうる）を呼ぶ `SELECT` か。
    ///
    /// [`Self::calls_session_routine`] と違い、採番だけの文と組み込みの `FROM` 関数は偽。
    pub(super) fn calls_user_routine(session: &SessionState, parsed: &super::ParsedSql) -> bool {
        use crate::sql::allowlist::Statement;
        match parsed {
            super::ParsedSql::Statement(Statement::ConstSelect(v)) => {
                crate::sql::const_select::calls_user_routine(v, session.udfs())
            }
            super::ParsedSql::Statement(Statement::BufferedView(v)) => match &*v.body {
                Statement::FunctionScan(scan) => session.udfs().get_routine(&scan.name).is_some(),
                _ => false,
            },
            _ => false,
        }
    }

    /// 本文が組み込みの `generate_series` の呼び出しか（解決の条件は `sql::function_scan::plan` と同じ）。
    /// 読み取り経路で純粋に評価でき、writer を取らない。
    fn is_builtin_series_view(
        session: &SessionState,
        v: &crate::sql::allowlist::ValidatedBufferedView,
    ) -> bool {
        let crate::sql::allowlist::Statement::FunctionScan(scan) = &*v.body else {
            return false;
        };
        let udfs = session.udfs();
        udfs.get_routine(&scan.name).is_none()
            && crate::sql::function_scan::is_series_name(&scan.name)
            && !udfs.is_name_taken(&scan.name.to_ascii_lowercase())
    }

    /// 評価後射影形ビューの本文が FROM 句の関数呼び出し（[`Statement::FunctionScan`]）か。
    ///
    /// [`Statement::FunctionScan`]: crate::sql::allowlist::Statement::FunctionScan
    pub(super) fn is_function_scan_view(v: &crate::sql::allowlist::ValidatedBufferedView) -> bool {
        matches!(&*v.body, crate::sql::allowlist::Statement::FunctionScan(_))
    }

    /// FROM 句の集合返却関数の呼び出し（評価後射影形ビューで本文が `FunctionScan`）を、開いている Tx の
    /// 上で実行する（Issue #2220・SQL-67 のポインタ）。呼び出し元は `execute_in_active_txn` の専用の腕
    /// だけ（エラー時の Tx 遷移は呼び出し元が担う）。関数の解決・引数の型検査（Describe と同じ
    /// `sql::function_scan::plan`）→ 引数の評価 → 本体の実行（呼び出し元と同じ Tx・`PolicyContext`・
    /// 権限。`core::plpgsql_host::run_set_routine_active`）→ 外側の WHERE・射影・ORDER BY・集計・LIMIT を
    /// 既存の評価後射影の後処理（`finish_buffered_view`）で適用する。本体の行数は `--max-result-rows` を
    /// 超えたら黙って切り詰めず `54000`。他テナントの関数は不在と同じ `42883`。
    pub(super) fn execute_function_scan<'e>(
        &'e self,
        ctx: &PolicyContext,
        session: &mut SessionState,
        txn: &mut SessionTransaction<'e>,
        validated: &crate::sql::allowlist::ValidatedBufferedView,
    ) -> Result<crate::sql::SqlOutcome, SqlSurfaceError> {
        let crate::sql::allowlist::Statement::FunctionScan(scan) = &*validated.body else {
            return Err(SqlSurfaceError::Internal {
                detail: "buffered view body is not a function scan".to_string(),
            });
        };
        let limits = self.result_limits;
        Self::check_buffered_outer_limit(validated, &limits)?;
        // 本体の実行がセッションを可変借用するため、解決・束縛にはレジストリの複製を使う
        // （本体は DDL を実行できず、実行中にレジストリは変わらない）。
        let udfs = session.udfs().clone();
        let plan = crate::sql::function_scan::plan(&udfs, scan)?;
        crate::sql::function_scan::column_metas(&plan)?;
        let rows = match &plan.source {
            // 組み込みの整数 `generate_series`: ルーチンを起動せず純粋に行を作る。
            crate::sql::function_scan::ScanSource::Series { wide } => {
                crate::sql::function_scan::series_cells(
                    &udfs,
                    scan,
                    *wide,
                    limits.max_result_rows(),
                )?
            }
            crate::sql::function_scan::ScanSource::Routine(def) => {
                match crate::sql::function_scan::eval_args(&udfs, scan, &plan)? {
                    // STRICT で NULL 引数: 本体を実行せず空集合（PostgreSQL と同じ）。
                    None => Vec::new(),
                    Some(values) => {
                        let (may_write, _guard) = enter_routine_call(def);
                        self.run_set_routine_active(ctx, session, txn, def, values, may_write)?
                    }
                }
            }
        };
        let result = crate::sql::function_scan::result_from_rows(&plan, scan.ordinality, rows)?;
        // 列名リスト（`AS x(c)`）の改名・外側の処理は `plan_outer`／`apply_outer`。
        self.finish_buffered_view(&*session, validated, result, &limits)
    }

    /// ルーチンを呼ぶ `FROM` なし `SELECT` を、開いている Tx（`InTransaction`）の上で実行する。呼び出し元は
    /// `execute_in_active_txn` の `ConstSelect` 腕だけ（エラー時の Tx 遷移は呼び出し元が担う）。
    pub(super) fn execute_const_select_routines<'e>(
        &'e self,
        ctx: &PolicyContext,
        session: &mut SessionState,
        txn: &mut SessionTransaction<'e>,
        validated: &ValidatedConstSelect,
    ) -> Result<crate::sql::SqlOutcome, SqlSurfaceError> {
        self.execute_const_select_guarded(ctx, session, txn, validated, None)
    }

    /// [`Self::execute_const_select_routines`] の本体。`guard` があれば、全呼び出しの名前と条件を
    /// 最初の採番の前に確かめる（高々 1 行なので行数は 1 で確かめる）。
    pub(super) fn execute_const_select_guarded<'e>(
        &'e self,
        ctx: &PolicyContext,
        session: &mut SessionState,
        txn: &mut SessionTransaction<'e>,
        validated: &ValidatedConstSelect,
        guard: Option<&NumberingGuard<'_>>,
    ) -> Result<crate::sql::SqlOutcome, SqlSurfaceError> {
        // 本体の実行がセッションを可変借用するため、束縛・畳み込みにはレジストリの複製を使う
        // （本体は DDL を実行できず、実行中にレジストリは変わらない）。
        let udfs = session.udfs().clone();
        let writer = EngineCore::schema_added_writer(txn)?;
        let _schema_fn = self.enter_schema_fn_scope(ctx, session, validated, writer)?;
        let _session_info = self.enter_session_info_scope(session, validated, txn.access_mode());
        let forbidden_sequence = guard.and_then(|g| g.forbidden_sequence);
        let mut host = RoutineCallHost {
            core: self,
            ctx,
            session,
            txn,
            forbidden_sequence,
            checked_at_start: Vec::new(),
        };
        if let Some(guard) = guard {
            if forbidden_sequence.is_some() {
                crate::sql::const_select::preflight_sequences(validated, &udfs, &mut host)?;
            }
            (guard.check_rows)(1)?;
        }
        let result = crate::sql::const_select::run_with_routines(validated, &udfs, &mut host)?;
        Ok(crate::sql::SqlOutcome::Query(result))
    }

    /// 投影に `nextval`／`currval` を持つ単一表走査（Issue #4280）を、開いている Tx の上で実行する。呼び出し元は
    /// `execute_in_active_txn` の専用の腕だけ。
    /// - 順序: 形の検査（`0A000`）→ 採番項目の名前解決・権限（`42P01`／`42809`→`42501`。行の有無によらない）→
    ///   残りの走査（`54000` はここで返り消費ゼロ）→ 出力行ごと・項目の左から右に採番 → 位置へ合流。
    /// - 行が 0 件なら writer を取らず採番しない。途中の失敗は払い出し済みの値を戻さない。
    /// - 走査は呼び出し元の `PolicyContext`（RLS）だけで行う。
    /// - `temp` があれば走査元は一時表ストア（開いた一時 Tx の上で読む）。採番は常に永続側の Tx が行う。
    pub(super) fn execute_scan_with_sequences<'e>(
        &'e self,
        ctx: &PolicyContext,
        session: &mut SessionState,
        txn: &mut SessionTransaction<'e>,
        validated: &crate::sql::allowlist::ValidatedScan,
        temp: Option<&TempRowStore>,
    ) -> Result<crate::sql::SqlOutcome, SqlSurfaceError> {
        self.execute_scan_with_sequences_guarded(ctx, session, txn, validated, temp, None)
    }

    /// [`Self::execute_scan_with_sequences`] の本体。`guard` は別の文の内側として実行するときの採番前の条件。
    pub(super) fn execute_scan_with_sequences_guarded<'e>(
        &'e self,
        ctx: &PolicyContext,
        session: &mut SessionState,
        txn: &mut SessionTransaction<'e>,
        validated: &crate::sql::allowlist::ValidatedScan,
        temp: Option<&TempRowStore>,
        guard: Option<&NumberingGuard<'_>>,
    ) -> Result<crate::sql::SqlOutcome, SqlSurfaceError> {
        let forbidden_sequence = guard.and_then(|g| g.forbidden_sequence);
        let udfs = session.udfs().clone();
        let plan = crate::sql::sequence_scan::split(validated, &udfs, &self.result_limits)?;
        // 採番項目の式の `current_schema` 系は、採番より前に値を解決する（やり直すと採番が二重に進む）。
        let calls = crate::sql::const_select::session_calls(&plan.items);
        let _schema_fn = if calls.any() {
            let writer = EngineCore::schema_fn_writer(txn)?;
            let values = self.schema_fn_values(ctx, session, writer, calls)?;
            Some(crate::sql::search_path::SchemaFnScope::enter(
                crate::sql::search_path::SchemaFnMode::Values(values),
            ))
        } else {
            None
        };
        let mut sort_schema = None;
        let columns = if plan.hidden.is_empty() && plan.post_sort.is_none() {
            Vec::new()
        } else {
            let schema = if let Some(store) = temp {
                Self::temp_scan_schema(txn, store, plan.remaining.table_name())?
            } else if let Some(writer) = txn.write_txn() {
                self.describe_table_schema(None, Some(writer), plan.remaining.table_name())?
            } else {
                let (snap, _) = unlocked_snapshot(txn)?;
                self.describe_table_schema(Some(snap), None, plan.remaining.table_name())?
            };
            let columns = plan.hidden_columns(&schema)?;
            sort_schema = Some(schema);
            match columns {
                Some(columns) => columns,
                // 表に無い名前は走査の束縛にエラー（`42703` 等）を出させる。
                None => {
                    self.scan_for_sequences(ctx, session, txn, temp, plan.remaining.clone())?;
                    return Err(crate::sql::sequence_scan::unsupported());
                }
            }
        };
        // `checked_at_start` は次の行ごとの呼び出し元へ引き継ぎ、最新の権限の判定を文ごとに 1 回にする。
        let (metas, checked_at_start) = {
            let mut host = RoutineCallHost {
                core: self,
                ctx,
                session,
                txn,
                forbidden_sequence,
                checked_at_start: Vec::new(),
            };
            let items = plan.items_for_row(&plan.items, &udfs, &columns, None)?;
            let metas =
                crate::sql::const_select::preflight_sequences(&items, &udfs, &mut host)?.columns();
            (metas, host.checked_at_start)
        };
        // `WITH TIES` は、返る行数 R を得てから R + 1 行を読み直す。
        let max_rows = self.result_limits.max_result_rows();
        let mut remaining = plan.remaining.clone();
        let mut ties_rows = 0usize;
        if plan.ties {
            let first = self.scan_for_sequences(ctx, session, txn, temp, remaining.clone())?;
            ties_rows = first.rows.len();
            remaining.with_ties = false;
            let mut fetch = ties_rows.saturating_add(1);
            // R が結果行数上限に達したときは R + 1 行を読めないため、R 行を読み飛ばした 1 行の有無で
            // 次の行を確かめる。無ければ R 行で足り、あれば上限超過として採番の前に拒否する。
            if fetch > max_rows {
                let mut probe = remaining.clone();
                probe.offset = u32::try_from(ties_rows)
                    .map_err(|_| crate::sql::sequence_scan::unsupported())?;
                probe.limit = 1;
                let beyond = self.scan_for_sequences(ctx, session, txn, temp, probe)?;
                if ties_rows > max_rows || !beyond.rows.is_empty() {
                    return Err(SqlSurfaceError::payload_too_large(
                        "FETCH FIRST WITH TIES exceeds the result row limit",
                    ));
                }
                fetch = ties_rows.max(1);
            }
            remaining.limit =
                u32::try_from(fetch).map_err(|_| crate::sql::sequence_scan::unsupported())?;
        }
        let mut result = self.scan_for_sequences(ctx, session, txn, temp, remaining)?;
        // LIMIT + OFFSET が上限を超える形は、走査が上限で打ち切られた可能性があるため採番前に拒否する。
        if !plan.ties && plan.fetch_clamped && result.rows.len() >= max_rows {
            return Err(SqlSurfaceError::payload_too_large(
                "LIMIT plus OFFSET exceeds the result row limit",
            ));
        }
        // 並べ替えキーの型は採番の前に確かめる。
        let order = match plan.post_sort.as_ref().zip(sort_schema.as_ref()) {
            Some((post, schema)) => {
                let shape = crate::sql::exec::QueryResult {
                    columns: result.columns.clone(),
                    rows: Vec::new(),
                };
                let shape = crate::sql::sequence_scan::merge(
                    shape,
                    metas.clone(),
                    Vec::new(),
                    &plan.positions,
                )?;
                Some(post.order_plan(&shape.columns, schema)?)
            }
            None => None,
        };
        let hidden_total = columns.len().saturating_add(plan.sort_hidden);
        // 式評価器が正確に扱えない大きさの参照値は、採番の前に拒否する。
        crate::sql::sequence_scan::check_hidden_values(&result, hidden_total, columns.len())?;
        if let Some(guard) = guard {
            let total = result.rows.len();
            let returned = match &plan.post_sort {
                Some(post) => post.returned_upper_bound(total),
                None if plan.ties => ties_rows.saturating_sub(plan.skip),
                None => total.saturating_sub(plan.skip),
            };
            (guard.check_rows)(returned)?;
        }
        let mut per_row: Vec<Vec<crate::sql::exec::Cell>> = Vec::new();
        per_row
            .try_reserve(result.rows.len())
            .map_err(|_| SqlSurfaceError::Internal {
                detail: "sequence select result is too large".to_string(),
            })?;
        {
            let mut host = RoutineCallHost {
                core: self,
                ctx,
                session,
                txn,
                forbidden_sequence,
                checked_at_start,
            };
            // 走査結果の分を先に計上し、採番結果は 1 行ごとに保持前へ累計して上限（1 GiB）で打ち切る。
            let mut total = crate::sql::cursor::estimate_result_value_bytes(&result);
            for row in &result.rows {
                crate::interrupt::check()?;
                let cells = if columns.is_empty() {
                    crate::sql::const_select::run_sequence_row(&plan.row_items, &udfs, &mut host)?
                } else {
                    let start = row.cells.len().saturating_sub(hidden_total);
                    let cells = row.cells.get(start..);
                    let items = plan.items_for_row(&plan.row_items, &udfs, &columns, cells)?;
                    crate::sql::const_select::run_sequence_row(&items, &udfs, &mut host)?
                };
                total = crate::sql::sequence_scan::charge_row(total, &cells)?;
                per_row.push(cells);
            }
        }
        if plan.ties {
            // R + 1 行目は採番だけして返さない。
            result.rows.truncate(ties_rows);
            per_row.truncate(ties_rows);
        }
        // OFFSET の読み飛ばし行は採番済みで、結果からだけ落とす。
        let skip = plan.skip.min(result.rows.len());
        result.rows.drain(..skip);
        per_row.drain(..skip);
        let mut merged = crate::sql::sequence_scan::merge(result, metas, per_row, &plan.positions)?;
        if let (Some(post), Some(order)) = (&plan.post_sort, &order) {
            merged = post.apply(merged, order)?;
        }
        crate::sql::sequence_scan::strip_hidden(&mut merged, hidden_total);
        Ok(crate::sql::SqlOutcome::Query(merged))
    }

    /// 採番項目を除いた走査を、開いている Tx の上で実行する。走査の `current_schema` 系は同じ Tx の値で解決する。
    fn scan_for_sequences<'e>(
        &'e self,
        ctx: &PolicyContext,
        session: &mut SessionState,
        txn: &SessionTransaction<'e>,
        temp: Option<&TempRowStore>,
        scan: crate::sql::allowlist::ValidatedScan,
    ) -> Result<crate::sql::exec::QueryResult, SqlSurfaceError> {
        if let Some(store) = temp {
            return self.scan_temp_for_sequences(ctx, session, txn, store, scan);
        }
        let statement = crate::sql::allowlist::Statement::Scan(scan);
        let writer = EngineCore::schema_fn_writer(txn)?;
        let outcome = self.run_with_schema_fn(ctx, session, writer, &statement, |s| {
            self.read_only_in_active_txn(ctx, s, txn, statement.clone())
        })?;
        match outcome {
            crate::sql::SqlOutcome::Query(result) => Ok(result),
            _ => Err(SqlSurfaceError::Internal {
                detail: "sequence scan did not return a query result".to_string(),
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::recreated_table_identity_tests::{bound, ctx, exec_rows, fx, prepare_read};
    use super::super::{AutocommitReadPoint, EngineCore};

    /// 組み込みの `generate_series` は writer を取る経路へ回さず、読み取り経路でも明示 Tx と同じ行を返す。
    #[test]
    fn builtin_series_reads_without_the_routine_path() {
        let f = fx("routinecall-builtin-series");
        let mut session = bound(f.alice, false);
        let mut txn = f.core.new_session_transaction();
        for (sql, want) in [
            ("SELECT * FROM generate_series(1, 3)", 3),
            (
                "SELECT * FROM generate_series(1, 3) AS g(n) WHERE n > 1 ORDER BY n DESC LIMIT 1",
                1,
            ),
            ("SELECT * FROM generate_series(1, 5, 2) WITH ORDINALITY", 3),
            ("SELECT count(*) FROM generate_series(1, 4)", 1),
        ] {
            let stmt = prepare_read(&f, &session, &txn, sql);
            assert!(
                !EngineCore::calls_session_routine(&session, &stmt.1),
                "{sql}"
            );
            let point = f
                .core
                .open_autocommit_read_point(&session, &txn)
                .expect("point");
            assert_eq!(
                exec_rows(&f, &mut session, &mut txn, &stmt, point),
                want,
                "{sql}"
            );
            f.core
                .execute_sql_in_txn(&ctx(), &mut session, &mut txn, "BEGIN")
                .expect("begin");
            assert_eq!(
                exec_rows(
                    &f,
                    &mut session,
                    &mut txn,
                    &stmt,
                    AutocommitReadPoint::empty()
                ),
                want,
                "in txn: {sql}"
            );
            f.core
                .execute_sql_in_txn(&ctx(), &mut session, &mut txn, "ROLLBACK")
                .expect("rollback");
        }
        // 未登録の名前は従来どおりルーチン経路に残り `42883`。
        let stmt = prepare_read(&f, &session, &txn, "SELECT * FROM nosuch(1)");
        assert!(EngineCore::calls_session_routine(&session, &stmt.1));
    }

    /// Sync 区間の開始判定。登録済みルーチンの呼び出しだけが真で、採番・組み込み・未登録名は偽。
    #[test]
    fn sync_section_starts_only_with_registered_routine_calls() {
        let f = fx("routinecall-section-start");
        f.admin_run("CREATE SEQUENCE q");
        f.admin_run("CREATE FUNCTION w(x int) RETURNS int LANGUAGE sql AS $$ SELECT x $$");
        f.admin_run("CREATE FUNCTION s(x int) RETURNS SETOF int LANGUAGE sql AS $$ SELECT x $$");
        f.admin_run("GRANT SELECT ON ca TO alice");
        f.admin_run("GRANT USAGE ON SEQUENCE q TO alice");

        let check = |sql: &str, want: bool| {
            let mut session = bound(f.alice, false);
            f.core
                .load_session_udfs(&ctx(), &mut session)
                .expect("load");
            let txn = f.core.new_session_transaction();
            let parsed = prepare_read(&f, &session, &txn, sql).1;
            assert_eq!(
                EngineCore::sync_section_starts_with(&session, &parsed),
                want,
                "{sql}"
            );
        };
        for sql in [
            "SELECT w(1)",
            "SELECT 1 WHERE w(1) = 1",
            "SELECT * FROM s(1)",
            "SELECT w(1), nextval('q')",
        ] {
            check(sql, true);
        }
        for sql in [
            "SELECT 1",
            "SELECT abs(-1)",
            "SELECT nextval('q')",
            "SELECT nextval('q') FROM ca",
            "SELECT * FROM generate_series(1, 3)",
            "SELECT n FROM ca LIMIT 1",
            "SELECT * FROM nosuch(1)",
        ] {
            check(sql, false);
        }

        // 組み込みと同名の利用者定義関数は、本体が走るため真。
        f.admin_run(
            "CREATE FUNCTION generate_series(lo int, hi int) RETURNS SETOF int LANGUAGE sql AS $$ SELECT 5 $$",
        );
        check("SELECT * FROM generate_series(1, 3)", true);
    }

    /// 採番つき走査を包む `EXPLAIN` は、実行を伴う `ANALYZE` だけが暗黙 Tx の経路へ入る。
    #[test]
    fn only_explain_analyze_of_a_numbering_scan_takes_the_implicit_txn() {
        let f = fx("routinecall-explain-sequence");
        f.admin_run("CREATE SEQUENCE q");
        f.admin_run("GRANT SELECT ON ca TO alice");
        f.admin_run("GRANT USAGE ON SEQUENCE q TO alice");
        let session = bound(f.alice, false);
        let txn = f.core.new_session_transaction();
        for (sql, want) in [
            ("EXPLAIN SELECT nextval('q') FROM ca", false),
            ("EXPLAIN (VERBOSE) SELECT nextval('q') FROM ca", false),
            ("EXPLAIN ANALYZE SELECT nextval('q') FROM ca", true),
            ("EXPLAIN ANALYZE SELECT n FROM ca", false),
        ] {
            let parsed = prepare_read(&f, &session, &txn, sql).1;
            assert_eq!(
                EngineCore::calls_session_routine(&session, &parsed),
                want,
                "{sql}"
            );
        }
    }
}
