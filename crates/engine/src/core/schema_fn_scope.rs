//! FROM のある文で `current_schema()`・`current_schemas()` の値を束縛へ渡す結線（TABLE-27。
//! 設計記録 `docs/design/system-catalog-tenant-boundary.md`）。
//!
//! - 読み取り文は、束縛が 2 関数に当たってから値を解決して 1 回だけやり直す（`USING PLAN` は先に解決する）
//! - 書き込み文はやり直せないため、構文上 2 関数を含む文だけが束縛の前に 1 回だけ解決する
//! - 定義の文脈（DEFAULT・CHECK・ビュー等）とトリガ・ルーチンの本体へは、外側の値を渡さない
//! - 値は自テナントのキーの点照会と USAGE 判定から作る

use super::EngineCore;
use crate::policy::PolicyContext;
use crate::sql::allowlist::{
    BufferedOrigin, BufferedOuter, DeleteStatement, InsertLiteral, JoinCondition, JoinWhereExpr,
    JoinWherePredicate, OnConflictAction, OnConflictClause, Projection, SelectItem, SetValue,
    SqlSurfaceError, Statement, UpsertValue, ValidatedInsert, ValidatedUpdateForm, WherePredicate,
};
use crate::sql::explain_analyze::ExplainAnalyzeDmlTarget;
use crate::sql::explain_dml::ExplainDml;
use crate::sql::insert_explain::ExplainInsertTarget;
use crate::sql::mode::SessionState;
use crate::sql::search_path::{
    current_schema_fn_mode, IdentityName, SchemaFnMode, SchemaFnScope, SchemaFnValues,
    SessionCalls, SessionIdentity,
};
use crate::sql::transaction::{SessionTransaction, TxnReadSource};
use crate::sql::udf_call::Expr;

/// `current_schema` 系を開いてよい読み取り文の形（Execute と Describe が共有する許可リスト）。
/// FROM なしの `SELECT`・`EXPLAIN`（[`resolution`] が対象の文で判定する）・再帰 CTE・`FROM` の関数呼び出しは
/// 含まない。
pub(super) fn opens_schema_fn(stmt: &Statement) -> bool {
    match stmt {
        Statement::Select(_)
        | Statement::Aggregate(_)
        | Statement::Scan(_)
        | Statement::SetOperation(_)
        | Statement::Join(_) => true,
        Statement::BufferedView(v) => !matches!(
            v.body.as_ref(),
            Statement::FunctionScan(_) | Statement::RecursiveCte(_)
        ),
        _ => false,
    }
}

/// 値を解決する時期。
#[derive(Debug, PartialEq, Eq)]
enum Resolution {
    /// スコープを張らず 1 回だけ実行する（2 関数は束縛が拒否する）。
    None,
    /// 束縛が 2 関数に当たってから解決してやり直す。
    OnDemand,
    /// 束縛の前に、文が要する値だけを解決する。
    Eager(SessionCalls),
}

/// `USING PLAN` は束縛の前後に LLM 呼び出しを持つためやり直せない。構文上 2 関数を含む文だけ
/// 先に解決し、含まない文は SCHEMA を照会しない。
fn resolution(stmt: &Statement) -> Resolution {
    match stmt {
        // `EXPLAIN` は対象の読み取り文と同じ時期に解決する。Describe は結果列が固定なので
        // [`opens_schema_fn`] には含めない。
        Statement::Explain(target) => {
            resolution(&crate::sql::explain_analyze::executable_statement(target))
        }
        Statement::Select(v) if v.using_plan().is_some() => {
            if v.calls_schema_fn.any() {
                Resolution::Eager(v.calls_schema_fn)
            } else {
                Resolution::None
            }
        }
        // 本文の実行の後に外側の定数項目を束縛するため、やり直すと JOIN が 2 回走る。
        Statement::BufferedView(v)
            if v.origin == BufferedOrigin::JoinWindow && outer_calls(&v.outer).any() =>
        {
            // 先に解決してやり直さないため、本文の条件が要る値もここで合算する。
            Resolution::Eager(outer_calls(&v.outer) | join_condition_calls(&v.body))
        }
        _ if opens_schema_fn(stmt) => Resolution::OnDemand,
        _ => Resolution::None,
    }
}

/// JOIN の本文の `ON`・`WHERE` が要る値。
fn join_condition_calls(body: &Statement) -> SessionCalls {
    let Statement::Join(join) = body else {
        return SessionCalls::default();
    };
    let on: SessionCalls = join
        .steps
        .iter()
        .map(|step| match &step.condition {
            JoinCondition::On(expr) => join_expr_calls(expr),
            JoinCondition::Using(_) | JoinCondition::Natural | JoinCondition::Cross => {
                SessionCalls::default()
            }
        })
        .sum();
    join.where_clause
        .as_deref()
        .map_or(on, |expr| on | join_expr_calls(expr))
}

fn join_expr_calls(expr: &JoinWhereExpr) -> SessionCalls {
    match expr {
        JoinWhereExpr::And(children) | JoinWhereExpr::Or(children) => {
            children.iter().map(join_expr_calls).sum()
        }
        JoinWhereExpr::Leaf(pred) => join_leaf_calls(pred),
    }
}

/// `_ =>` を置かず網羅する（variant の追加で判定漏れに気づく）。
fn join_leaf_calls(pred: &JoinWherePredicate) -> SessionCalls {
    match pred {
        JoinWherePredicate::SchemaFn { rhs, .. } => expr_calls(rhs),
        JoinWherePredicate::Not(inner) => join_leaf_calls(inner),
        JoinWherePredicate::Equality { .. }
        | JoinWherePredicate::Prefix { .. }
        | JoinWherePredicate::Compare { .. }
        | JoinWherePredicate::BoolEquality { .. }
        | JoinWherePredicate::BoolColumn { .. }
        | JoinWherePredicate::InList { .. }
        | JoinWherePredicate::ColumnCompare { .. }
        | JoinWherePredicate::NumericCompare { .. }
        | JoinWherePredicate::IsNull { .. } => SessionCalls::default(),
    }
}

fn outer_calls(outer: &BufferedOuter) -> SessionCalls {
    match outer {
        BufferedOuter::Rows(r) => returning_calls(Some(&r.projection)),
        _ => SessionCalls::default(),
    }
}

/// クライアント向け Describe の型の公告（値は使わないためカタログを引かない）。
/// 開かない形は、Execute（[`drive`]）と同じく外側の文が張った値も使わせない。
pub(super) fn describe_schema_fn_scope(parsed: &super::ParsedSql) -> SchemaFnScope {
    use super::ParsedSql;
    let opens = match parsed.peel_session_route() {
        ParsedSql::Statement(stmt) => opens_schema_fn(stmt),
        ParsedSql::LockingSelect(locking) => opens_schema_fn(locking.statement()),
        ParsedSql::Update(v) => !is_partitioned_update(v),
        ParsedSql::Delete(v) => !is_partitioned_delete(v),
        ParsedSql::Insert(_)
        | ParsedSql::InsertSelect(_)
        | ParsedSql::ViewInsert(_)
        | ParsedSql::ViewUpdate(_)
        | ParsedSql::ViewDelete(_)
        | ParsedSql::UpdateFrom(_)
        | ParsedSql::DeleteUsing(_)
        | ParsedSql::Merge(_)
        | ParsedSql::DataModifyingCte(_) => true,
        _ => false,
    };
    if opens {
        SchemaFnScope::enter(SchemaFnMode::TypesOnly)
    } else {
        SchemaFnScope::mask()
    }
}

/// 分割実行の文は、値をチャンクをまたいで固定できる保証が無いため開かない。
fn is_partitioned_update(form: &ValidatedUpdateForm) -> bool {
    matches!(form, ValidatedUpdateForm::Predicate(v) if v.partitioned.is_some())
}

fn is_partitioned_delete(stmt: &DeleteStatement) -> bool {
    matches!(stmt, DeleteStatement::Predicate(v) if v.partitioned.is_some())
}

/// 書き込み文が 2 関数・裸の `current_user` 等を含むかを構文から判定する（含まない文は SCHEMA を照会しない）。
/// 読み取り部分（`INSERT ... SELECT` の内側など）は [`EngineCore::run_with_schema_fn`] が扱う。
/// 過大判定は照会が増えるだけ、過小判定は束縛が `0A000` で拒否する（どちらも fail-closed）。
pub(super) fn write_calls_schema_fn(parsed: &super::ParsedSql) -> SessionCalls {
    use super::ParsedSql;
    match parsed {
        ParsedSql::SessionRouted(routed) => write_calls_schema_fn(routed.inner()),
        ParsedSql::ExplainJson(inner) | ParsedSql::ExplainVerbose(inner) => {
            write_calls_schema_fn(inner)
        }
        ParsedSql::Insert(v) => insert_calls(v),
        ParsedSql::InsertSelect(v) => {
            returning_calls(v.returning.as_ref()) | on_conflict_calls(v.on_conflict.as_ref())
        }
        ParsedSql::Update(v) => update_calls(v),
        ParsedSql::Delete(v) => delete_calls(v),
        ParsedSql::ViewInsert(v) => insert_calls(&v.shape),
        ParsedSql::ViewUpdate(v) => update_calls(&v.shape),
        ParsedSql::ViewDelete(v) => delete_calls(&v.shape),
        ParsedSql::UpdateFrom(v) => v.calls_schema_fn,
        ParsedSql::DeleteUsing(v) => v.calls_schema_fn,
        ParsedSql::Merge(v) => v.calls_schema_fn,
        ParsedSql::DataModifyingCte(v) => v.calls_schema_fn,
        ParsedSql::ExplainInsert(target) => explain_insert_calls(target),
        ParsedSql::ExplainDml(explain) => explain_dml_calls(explain),
        ParsedSql::ExplainAnalyzeDml(ea) => match &ea.target {
            ExplainAnalyzeDmlTarget::Dml(explain) => explain_dml_calls(explain),
            ExplainAnalyzeDmlTarget::Insert(target) => explain_insert_calls(target),
        },
        _ => SessionCalls::default(),
    }
}

fn explain_insert_calls(target: &ExplainInsertTarget) -> SessionCalls {
    match target {
        ExplainInsertTarget::Values(v) => insert_calls(v),
        ExplainInsertTarget::Select { insert, .. } => {
            returning_calls(insert.returning.as_ref())
                | on_conflict_calls(insert.on_conflict.as_ref())
        }
    }
}

fn explain_dml_calls(explain: &ExplainDml) -> SessionCalls {
    match explain {
        ExplainDml::Delete(v) => when_whole(
            v.partitioned.is_some(),
            predicates_call(&v.where_predicates) | returning_calls(v.returning.as_ref()),
        ),
        ExplainDml::Update(v) => when_whole(
            v.partitioned.is_some(),
            assignments_call(&v.assignments)
                | predicates_call(&v.where_predicates)
                | returning_calls(v.returning.as_ref()),
        ),
        ExplainDml::UpdateFrom(v) => v.calls_schema_fn,
        ExplainDml::DeleteUsing(v) => v.calls_schema_fn,
        ExplainDml::Merge(v) => v.calls_schema_fn,
    }
}

fn insert_calls(v: &ValidatedInsert) -> SessionCalls {
    let values = SessionCalls {
        schema: false,
        identity: v
            .rows
            .iter()
            .flatten()
            .any(|l| matches!(l, InsertLiteral::SessionIdentity(_))),
    };
    values | returning_calls(v.returning.as_ref()) | on_conflict_calls(v.on_conflict.as_ref())
}

fn update_calls(form: &ValidatedUpdateForm) -> SessionCalls {
    match form {
        ValidatedUpdateForm::Single(v) => {
            assignments_call(&v.assignments) | returning_calls(v.returning.as_ref())
        }
        ValidatedUpdateForm::Predicate(v) => when_whole(
            v.partitioned.is_some(),
            assignments_call(&v.assignments)
                | predicates_call(&v.where_predicates)
                | returning_calls(v.returning.as_ref()),
        ),
    }
}

/// 分割実行の文は値を開かないため、何も要さない。
fn when_whole(partitioned: bool, calls: SessionCalls) -> SessionCalls {
    if partitioned {
        SessionCalls::default()
    } else {
        calls
    }
}

fn delete_calls(stmt: &DeleteStatement) -> SessionCalls {
    match stmt {
        DeleteStatement::SingleRow(v) => returning_calls(v.returning.as_ref()),
        DeleteStatement::Predicate(v) => when_whole(
            v.partitioned.is_some(),
            predicates_call(&v.where_predicates) | returning_calls(v.returning.as_ref()),
        ),
    }
}

fn expr_calls(expr: &Expr) -> SessionCalls {
    use crate::sql::const_select::expr_any;
    SessionCalls {
        schema: expr_any(expr, &|e| {
            matches!(e, Expr::Call { name, .. }
                if crate::sql::udf_call::is_schema_fn_name(&name.to_ascii_lowercase()))
        }),
        identity: expr_any(
            expr,
            &|e| matches!(e, Expr::ValueFunction { kind, .. } if kind.is_session_identity()),
        ),
    }
}

fn assignments_call(assignments: &[(String, SetValue)]) -> SessionCalls {
    assignments
        .iter()
        .map(|(_, v)| match v {
            SetValue::Expr(e) => expr_calls(e),
            _ => SessionCalls::default(),
        })
        .sum()
}

fn returning_calls(returning: Option<&Projection>) -> SessionCalls {
    let Some(Projection::Items(items)) = returning else {
        return SessionCalls::default();
    };
    items
        .iter()
        .map(|i| match i {
            SelectItem::Expr { expr, .. } => expr_calls(expr),
            SelectItem::Column(_) => SessionCalls::default(),
        })
        .sum()
}

fn on_conflict_calls(clause: Option<&OnConflictClause>) -> SessionCalls {
    let Some(OnConflictAction::DoUpdate {
        assignments,
        condition,
    }) = clause.map(|c| &c.action)
    else {
        return SessionCalls::default();
    };
    let assigned: SessionCalls = assignments
        .iter()
        .map(|(_, v)| match v {
            UpsertValue::Expr(e) => expr_calls(e),
            _ => SessionCalls::default(),
        })
        .sum();
    assigned | predicates_call(condition)
}

/// `_ =>` を置かず網羅する（variant の追加で判定漏れに気づく）。
fn predicates_call(predicates: &[WherePredicate]) -> SessionCalls {
    predicates
        .iter()
        .map(|p| match p {
            WherePredicate::Prefix { lhs, .. } => expr_calls(lhs),
            WherePredicate::Expression(e) => expr_calls(e),
            WherePredicate::RowCompare { lhs, rhs, .. } => {
                lhs.iter().chain(rhs).map(expr_calls).sum()
            }
            WherePredicate::Not(inner) => predicates_call(std::slice::from_ref(inner)),
            WherePredicate::Or(branches) => branches.iter().map(|b| predicates_call(b)).sum(),
            WherePredicate::InSubquery { inner_tokens, .. }
            | WherePredicate::Exists { inner_tokens, .. }
            | WherePredicate::ScalarSubqueryCompare { inner_tokens, .. }
            | WherePredicate::QuantifiedSubqueryCompare { inner_tokens, .. } => {
                crate::sql::allowlist::body_calls_schema_fn(inner_tokens)
            }
            WherePredicate::Equality { .. }
            | WherePredicate::PredicateCall { .. }
            | WherePredicate::BoolEquality { .. }
            | WherePredicate::BoolColumn { .. }
            | WherePredicate::Compare { .. }
            | WherePredicate::InList { .. }
            | WherePredicate::Between { .. }
            | WherePredicate::IsNull { .. }
            | WherePredicate::IdCompare { .. }
            | WherePredicate::CorrelatedExists(_) => SessionCalls::default(),
        })
        .sum()
}

impl EngineCore {
    /// 明示 Tx の文が SCHEMA の実在と USAGE を引く write txn（`None` は確定済みカタログ）。
    /// 文の読み取り元が共有 write txn なら常にそれを使い、未 commit の変更を落とさない。
    pub(super) fn schema_fn_writer<'t>(
        txn: &'t SessionTransaction<'_>,
    ) -> Result<Option<&'t redb::WriteTransaction>, SqlSurfaceError> {
        match txn.read_source()? {
            TxnReadSource::Writer(w) => Ok(Some(w)),
            _ => Self::schema_resolve_writer(txn),
        }
    }

    /// `search_path` を `writer`（無ければ確定済みカタログ）で解決した値。
    /// ロール表は `calls.identity` の文だけが読む（`current_schema()` だけの文を巻き込まない）。
    pub(super) fn schema_fn_values(
        &self,
        ctx: &PolicyContext,
        session: &SessionState,
        writer: Option<&redb::WriteTransaction>,
        calls: SessionCalls,
    ) -> Result<SchemaFnValues, SqlSurfaceError> {
        let probe = |schema: &str| self.schema_visible_for_src(ctx, session, schema, writer);
        let values = crate::sql::search_path::resolve_schema_functions(session, &probe)?;
        if !calls.identity {
            return Ok(values);
        }
        Ok(values.with_identity(self.session_identity(ctx, session, writer)?))
    }

    /// `current_user` 等の値。ロール名は呼び出し元テナントの範囲だけを ID で引く
    /// （他テナントのロールには構造上届かない）。
    fn session_identity(
        &self,
        ctx: &PolicyContext,
        session: &SessionState,
        writer: Option<&redb::WriteTransaction>,
    ) -> Result<SessionIdentity, SqlSurfaceError> {
        let tenant = ctx.tenant_id();
        let name_of = |role: Option<u64>| -> Result<IdentityName, SqlSurfaceError> {
            let Some(id) = role else {
                return Ok(session
                    .session_user()
                    .map_or(IdentityName::Unavailable, |u| {
                        IdentityName::Known(u.to_string())
                    }));
            };
            let found = match writer {
                Some(w) => crate::catalog::role::get_role_by_id_in_txn(w, tenant, id),
                None => self.storage.role_by_id(tenant, id),
            }
            .map_err(crate::catalog::table_lookup_error)?;
            Ok(found.map_or(IdentityName::RoleMissing, |def| {
                IdentityName::Known(def.name)
            }))
        };
        Ok(SessionIdentity {
            current_user: name_of(session.current_role_id())?,
            session_user: name_of(session.session_role_id())?,
            catalog: Some(session.current_database().to_string()),
        })
    }

    /// 2 関数を含む書き込み文（[`write_calls_schema_fn`]）の値を解決して張る。
    /// - 前提: `writer` は文が読む write txn（[`Self::schema_fn_writer`]）。`self` は SCHEMA を持つ永続側
    /// - 戻り値: 外側が値を張り済みなら `None`（一時コア側の再入で値を置き換えない）
    pub(super) fn enter_write_schema_fn_scope(
        &self,
        ctx: &PolicyContext,
        session: &SessionState,
        writer: Option<&redb::WriteTransaction>,
        calls: SessionCalls,
    ) -> Result<Option<SchemaFnScope>, SqlSurfaceError> {
        if matches!(current_schema_fn_mode(), Some(SchemaFnMode::Values(_))) {
            return Ok(None);
        }
        let values = self.schema_fn_values(ctx, session, writer, calls)?;
        Ok(Some(SchemaFnScope::enter(SchemaFnMode::Values(values))))
    }

    /// `DECLARE` の内側の読み取り用。行は `DECLARE` の時点で確定し `FETCH` までに `SET ROLE` が
    /// 変わりうるため、`current_user` 等は束縛が `0A000` で拒否する。
    pub(super) fn run_with_schema_fn_for_cursor<T>(
        &self,
        ctx: &PolicyContext,
        session: &mut SessionState,
        writer: Option<&redb::WriteTransaction>,
        stmt: &Statement,
        run: impl FnMut(&mut SessionState) -> Result<T, SqlSurfaceError>,
    ) -> Result<T, SqlSurfaceError> {
        drive(
            resolution(stmt),
            session,
            |s, _| {
                let values = self.schema_fn_values(ctx, s, writer, SessionCalls::default())?;
                Ok(values.with_identity(SessionIdentity::default()))
            },
            run,
        )
    }

    /// 読み取り文 `stmt` を `run` で実行する。2 関数の束縛に当たったら値を解決して 1 回だけやり直す。
    /// - 前提: `run` は副作用の無い読み取り（やり直しで結果が二重にならない）
    /// - 開かない形の文は、外側の値を隠して `run` を 1 回呼ぶ
    pub(super) fn run_with_schema_fn<T>(
        &self,
        ctx: &PolicyContext,
        session: &mut SessionState,
        writer: Option<&redb::WriteTransaction>,
        stmt: &Statement,
        run: impl FnMut(&mut SessionState) -> Result<T, SqlSurfaceError>,
    ) -> Result<T, SqlSurfaceError> {
        drive(
            resolution(stmt),
            session,
            |s, calls| self.schema_fn_values(ctx, s, writer, calls),
            run,
        )
    }

    /// `COPY (<SELECT>) TO` の走査版の [`Self::run_with_schema_fn`]。
    /// - `self` は SCHEMA を持つ永続側のコア（一時表の走査でも値は永続側で解決する）
    pub(super) fn run_copy_to_with_schema_fn<T>(
        &self,
        ctx: &PolicyContext,
        session: &SessionState,
        writer: Option<&redb::WriteTransaction>,
        mut scan: impl FnMut() -> Result<T, SqlSurfaceError>,
    ) -> Result<T, SqlSurfaceError> {
        drive(
            Resolution::OnDemand,
            &mut (),
            |_, calls| self.schema_fn_values(ctx, session, writer, calls),
            |_| scan(),
        )
    }

    /// 読み取り文の autocommit（と、セッションを持たない入口）の実行。
    pub(super) fn execute_top_read(
        &self,
        ctx: &PolicyContext,
        session: &mut SessionState,
        stmt: &Statement,
    ) -> Result<crate::sql::SqlOutcome, SqlSurfaceError> {
        self.run_with_schema_fn(ctx, session, None, stmt, |s| {
            self.execute_validated_in_session(ctx, s, stmt.clone())
        })
    }
}

/// 解決の時期 `resolution` に従ってスコープを張り、`run` を実行する。やり直しは最大 2 回で、
/// 2 回目は 1 回目のやり直しで初めて `current_user` 等に当たった文だけに起きる。
fn drive<S, T>(
    resolution: Resolution,
    state: &mut S,
    values: impl Fn(&S, SessionCalls) -> Result<SchemaFnValues, SqlSurfaceError>,
    mut run: impl FnMut(&mut S) -> Result<T, SqlSurfaceError>,
) -> Result<T, SqlSurfaceError> {
    match resolution {
        // 開かない形は、外側の書き込み文が張った値も使わせない（書き込み側の書き方で受理が変わらないように）。
        Resolution::None => {
            let _mask = SchemaFnScope::mask();
            return run(state);
        }
        Resolution::Eager(calls) => {
            let values = values(state, calls)?;
            let _scope = SchemaFnScope::enter(SchemaFnMode::Values(values));
            return run(state);
        }
        Resolution::OnDemand => {}
    }
    // 認可と同じ時点で読むため、固定したスナップショットはやり直しまで残す。
    let _retain = super::autocommit_read_point::RetainPinScope::enter();
    let (scope, miss) = SchemaFnScope::unresolved();
    let result = run(state);
    drop(scope);
    let calls = miss.get();
    if !calls.any() {
        return result;
    }
    let first = values(state, calls)?;
    let identity_miss = first.identity_miss();
    let scope = SchemaFnScope::enter(SchemaFnMode::Values(first));
    let result = run(state);
    drop(scope);
    if calls.identity || !identity_miss.get() {
        return result;
    }
    let all = values(
        state,
        SessionCalls {
            schema: true,
            identity: true,
        },
    )?;
    let _scope = SchemaFnScope::enter(SchemaFnMode::Values(all));
    run(state)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sql::allowlist::validate_sql;

    const SCHEMA: SessionCalls = SessionCalls {
        schema: true,
        identity: false,
    };

    /// 表の実在だけを答える（値の解決の時期は構文の形で決まる）。
    struct AnyTable;

    impl crate::sql::allowlist::TableLookup for AnyTable {
        fn table_exists(&self, _: &str) -> Result<bool, SqlSurfaceError> {
            Ok(true)
        }
    }

    fn of(sql: &str) -> Resolution {
        resolution(&validate_sql(sql, &AnyTable).expect("validate"))
    }

    /// 束縛中のロールの行が無ければ、`current_user` 等はセッションのユーザー名へ代替しない（公開の入口は
    /// 手前の実在確認で拒否するので、値の解決をここで直接確かめる）。
    // intentional: docs/design/role-privilege-model.md
    #[test]
    fn a_missing_role_is_not_replaced_by_the_user_name() {
        let path = crate::test_util::temp_db::unique_db_path("schema-fn-missing-role");
        let _guard = crate::test_util::temp_db::CleanupGuard(path.clone());
        let storage = crate::storage::Storage::open(&path).expect("open storage");
        let core = EngineCore::from_storage(storage, Box::new(crate::kernel::CpuScalarProvider));
        let ctx = PolicyContext::new("tenant-a").expect("ctx");
        let mut session = SessionState::default();
        session.set_session_user("login_u");
        session.bind_role_ids(99, 99);
        let identity = core
            .session_identity(&ctx, &session, None)
            .expect("identity");
        assert!(matches!(identity.current_user, IdentityName::RoleMissing));
        assert!(matches!(identity.session_user, IdentityName::RoleMissing));
    }

    /// JOIN の定数項目の形は先に解決し、JOIN を 1 回だけ実行する。
    #[test]
    fn join_constant_items_resolve_before_the_join_runs() {
        // 選択リストの書き換えはセッション最上位の入口だけが行う。
        let of = |sql: &str| {
            let tokens = crate::sql::lexer::tokenize(sql).expect("lex");
            let stmt = crate::sql::allowlist::validate_session_sql_tokens(
                &tokens,
                &AnyTable,
                0,
                Default::default(),
            )
            .expect("validate");
            resolution(&stmt)
        };
        let tail = "FROM a JOIN b ON a.id = b.id";
        assert_eq!(
            of(&format!("SELECT a.id, current_schema() {tail}")),
            Resolution::Eager(SCHEMA)
        );
        for sql in [
            format!("SELECT a.id, row_number() OVER (ORDER BY a.id) {tail}"),
            format!("SELECT a.id {tail} WHERE a.ns = current_schema()"),
        ] {
            assert_eq!(of(&sql), Resolution::OnDemand, "{sql}");
        }
    }

    /// `USING PLAN` の文は、2 関数を含むときだけ先に解決する（含まない文は照会しない）。
    #[test]
    fn using_plan_resolves_only_when_the_statement_calls_the_functions() {
        let tail = "USING PLAN('find alpha') LIMIT 10";
        for sql in [
            format!("SELECT path FROM files {tail}"),
            format!("SELECT path FROM files WHERE path = 'current_schema()' {tail}"),
        ] {
            assert_eq!(of(&sql), Resolution::None, "{sql}");
        }
        for sql in [
            format!("SELECT current_schema() FROM files {tail}"),
            format!("SELECT path FROM files WHERE path = current_schema() {tail}"),
            format!("SELECT path FROM files WHERE path = ANY (current_schemas(false)) {tail}"),
        ] {
            assert_eq!(of(&sql), Resolution::Eager(SCHEMA), "{sql}");
        }
        assert_eq!(of("SELECT path FROM files LIMIT 1"), Resolution::OnDemand);
        // `EXPLAIN` は対象の文と同じ。
        assert_eq!(
            of("EXPLAIN SELECT path FROM files LIMIT 1"),
            Resolution::OnDemand
        );
        assert_eq!(
            of(&format!("EXPLAIN SELECT path FROM files {tail}")),
            Resolution::None
        );
        assert_eq!(
            of(&format!(
                "EXPLAIN SELECT current_schema() FROM files {tail}"
            )),
            Resolution::Eager(SCHEMA)
        );
    }

    /// ロール表を読むのは裸の `current_user` 等を束縛する文だけで、`current_schema()` だけの文は
    /// 読まない。束縛の途中で初めて当たった語は、値を足してもう 1 度だけやり直す。
    // intentional: docs/design/role-privilege-model.md
    #[test]
    fn identity_is_resolved_only_when_the_statement_binds_it() {
        const IDENTITY: SessionCalls = SessionCalls {
            schema: false,
            identity: true,
        };
        let both = SCHEMA | IDENTITY;
        // `touches` は 1 回の束縛が順に当たる値。戻り値は解決に渡った要求と束縛の回数。
        let observe = |resolution: Resolution, touches: &[SessionCalls]| {
            let resolved = std::cell::RefCell::new(Vec::new());
            let mut runs = 0usize;
            let out = drive(
                resolution,
                &mut runs,
                |_, calls| {
                    resolved.borrow_mut().push(calls);
                    let values = crate::sql::search_path::resolve_schema_functions(
                        &SessionState::default(),
                        &|_| Ok(true),
                    )?;
                    Ok(if calls.identity {
                        values.with_identity(SessionIdentity::default())
                    } else {
                        values
                    })
                },
                |runs| {
                    *runs += 1;
                    for touch in touches {
                        match current_schema_fn_mode() {
                            Some(SchemaFnMode::Unresolved(miss)) => {
                                miss.set(*touch);
                                return Err(crate::sql::udf_call::schema_fn_unsupported());
                            }
                            Some(SchemaFnMode::Values(v)) if touch.identity => {
                                v.identity()
                                    .ok_or_else(crate::sql::udf_call::schema_fn_unsupported)?;
                            }
                            _ => {}
                        }
                    }
                    Ok(())
                },
            );
            (out.is_ok(), resolved.into_inner(), runs)
        };
        let on_demand = |touches: &[SessionCalls]| observe(Resolution::OnDemand, touches);
        assert_eq!(on_demand(&[]), (true, vec![], 1));
        assert_eq!(on_demand(&[SCHEMA]), (true, vec![SCHEMA], 2));
        assert_eq!(on_demand(&[IDENTITY]), (true, vec![IDENTITY], 2));
        assert_eq!(on_demand(&[IDENTITY, SCHEMA]), (true, vec![IDENTITY], 2));
        assert_eq!(
            on_demand(&[SCHEMA, IDENTITY]),
            (true, vec![SCHEMA, both], 3)
        );
        // 先に解決する形は、構文から求めた要求どおりに 1 回だけ実行する。
        assert_eq!(
            observe(Resolution::Eager(both), &[SCHEMA, IDENTITY]),
            (true, vec![both], 1)
        );
        assert_eq!(
            observe(Resolution::Eager(SCHEMA), &[IDENTITY]),
            (false, vec![SCHEMA], 1)
        );
    }
}
