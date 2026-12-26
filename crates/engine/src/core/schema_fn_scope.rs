//! 表を読む `SELECT` で `current_schema()`・`current_schemas()` の値を束縛へ渡す結線（TABLE-27。
//! 設計記録 `docs/design/system-catalog-tenant-boundary.md`）。
//!
//! - 開くのは読み取りの区間（最上位の読み取り文と、`EXPLAIN`・`COPY ... TO`・`DECLARE`・`INSERT ... SELECT`・CTAS の
//!   内側の読み取り）だけ。共有の実行本体の中では開かない（定義・書き込みの文脈を閉じたままにする）
//! - 値は、束縛が 2 関数に当たった文だけが解決し、同じ文を 1 回だけやり直す（`USING PLAN` は
//!   構文上 2 関数を含む文だけが、束縛の前に解決する）
//! - 値は自テナントのキーの点照会と USAGE 判定から作る

use super::EngineCore;
use crate::policy::PolicyContext;
use crate::sql::allowlist::{SqlSurfaceError, Statement};
use crate::sql::mode::SessionState;
use crate::sql::search_path::{SchemaFnMode, SchemaFnScope, SchemaFnValues};
use crate::sql::transaction::{SessionTransaction, TxnReadSource};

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
    /// 束縛の前に解決する。
    Eager,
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
            if v.calls_schema_fn {
                Resolution::Eager
            } else {
                Resolution::None
            }
        }
        _ if opens_schema_fn(stmt) => Resolution::OnDemand,
        _ => Resolution::None,
    }
}

/// クライアント向け Describe の型の公告（値は使わないためカタログを引かない）。開かない文は `None`。
pub(super) fn describe_schema_fn_scope(parsed: &super::ParsedSql) -> Option<SchemaFnScope> {
    match parsed.peel_session_route() {
        super::ParsedSql::Statement(stmt) if opens_schema_fn(stmt) => {
            Some(SchemaFnScope::enter(SchemaFnMode::TypesOnly))
        }
        _ => None,
    }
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
    pub(super) fn schema_fn_values(
        &self,
        ctx: &PolicyContext,
        session: &SessionState,
        writer: Option<&redb::WriteTransaction>,
    ) -> Result<SchemaFnValues, SqlSurfaceError> {
        let probe = |schema: &str| self.schema_visible_for_src(ctx, session, schema, writer);
        crate::sql::search_path::resolve_schema_functions(session, &probe)
    }

    /// 読み取り文 `stmt` を `run` で実行する。2 関数の束縛に当たったら値を解決して 1 回だけやり直す。
    /// - 前提: `run` は副作用の無い読み取り（やり直しで結果が二重にならない）
    /// - 開かない形の文は `run` を 1 回呼ぶだけ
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
            |s| self.schema_fn_values(ctx, s, writer),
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
            |_| self.schema_fn_values(ctx, session, writer),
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

/// 解決の時期 `resolution` に従ってスコープを張り、`run` を実行する（やり直しは最大 1 回）。
fn drive<S, T>(
    resolution: Resolution,
    state: &mut S,
    values: impl Fn(&S) -> Result<SchemaFnValues, SqlSurfaceError>,
    mut run: impl FnMut(&mut S) -> Result<T, SqlSurfaceError>,
) -> Result<T, SqlSurfaceError> {
    match resolution {
        Resolution::None => return run(state),
        Resolution::Eager => {
            let values = values(state)?;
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
    if !miss.get() {
        return result;
    }
    let values = values(state)?;
    let _scope = SchemaFnScope::enter(SchemaFnMode::Values(values));
    run(state)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sql::allowlist::validate_sql;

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
            assert_eq!(of(&sql), Resolution::Eager, "{sql}");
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
            Resolution::Eager
        );
    }
}
