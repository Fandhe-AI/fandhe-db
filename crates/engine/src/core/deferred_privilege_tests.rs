//! 実行の段の権限の検査（`sql::privilege_gate::deferred`）が、入口のゲートと独立に働くことの単体テスト（SQL-40・RLS-12 のポインタ）。
//!
//! 入口のゲートを通さずに実行の本体を直接呼び、実行の段だけでも `42501` になることを確かめる。

use super::EngineCore;
use crate::catalog::get_table_schema_in_txn;
use crate::kernel::CpuScalarProvider;
use crate::policy::PolicyContext;
use crate::sql::allowlist::{
    validate_session_sql_tokens, ExplainTarget, SqlSurfaceError, Statement,
};
use crate::sql::lexer::tokenize;
use crate::sql::mode::SessionState;
use crate::storage::{Storage, Visibility};
use crate::tenant::WriteTarget;
use crate::test_util::temp_db::{unique_db_path, CleanupGuard};
use redb::ReadableDatabase;

const TENANT: &str = "t1";

fn ctx() -> PolicyContext {
    PolicyContext::with_visibilities(TENANT, [Visibility::Public, Visibility::Private])
        .expect("tenant")
}

fn session(role: u64, ddl: bool) -> SessionState {
    let mut s = SessionState::default();
    assert!(s.bind_resolution_tenant(TENANT));
    s.bind_role_ids(role, role);
    if ddl {
        s.allow_ddl();
    }
    s
}

fn fixture(label: &str) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(label);
    let guard = CleanupGuard(path.clone());
    let core = EngineCore::from_storage(
        Storage::open(&path).expect("open storage"),
        Box::new(CpuScalarProvider),
    )
    .with_ledger_mode(crate::recovery::required_op_id::LedgerMode::CompareOnlyWithoutLedger);
    let run = |s: &mut SessionState, sql: &str| {
        core.execute_sql_in_session(&ctx(), s, sql).expect(sql);
    };
    let mut op = SessionState::default();
    op.allow_ddl();
    run(&mut op, "CREATE ROLE reader");
    run(&mut op, "CREATE ROLE own");
    let mut own = session(2, true);
    for sql in [
        "CREATE TABLE a (n BIGINT, m BIGINT)",
        "INSERT INTO a (n, m) VALUES (1, 1)",
        "CREATE TABLE b (n BIGINT, m BIGINT)",
        "INSERT INTO b (n, m) VALUES (1, 1)",
        "CREATE VIEW v AS SELECT n FROM a WHERE n IN (SELECT n FROM b LIMIT 5) LIMIT 5",
        "CREATE VIEW w AS SELECT n FROM b",
        "GRANT SELECT, UPDATE ON a TO reader",
        "GRANT SELECT ON v TO reader",
        "GRANT SELECT ON w TO reader",
    ] {
        run(&mut own, sql);
    }
    (core, guard)
}

fn parse(core: &EngineCore, sql: &str) -> Statement {
    validate_session_sql_tokens(
        &tokenize(sql).expect("lex"),
        &core.storage,
        0,
        core.nesting_limits,
    )
    .expect(sql)
}

const DENIED: &str = "42501";

/// 結果を比べる形（成功は `ok`、失敗は SQLSTATE）にする。
fn code<T>(r: Result<T, SqlSurfaceError>) -> String {
    r.map_or_else(|e| e.wire_code().to_string(), |_| "ok".to_string())
}

#[test]
fn every_execution_route_checks_the_bodies_it_parses() {
    let (core, _g) = fixture("deferred-routes");
    let snap = core.storage.db().begin_read().expect("read");
    let read = |role: u64, sql: &str| {
        code(core.execute_read_statement(
            &ctx(),
            &mut session(role, role == 2),
            parse(&core, sql),
            &snap,
        ))
    };
    for sql in [
        "SELECT n FROM a WHERE n IN (SELECT n FROM b)",
        "SELECT n FROM a WHERE EXISTS (SELECT 1 FROM b WHERE b.n = a.n)",
        "SELECT n, (SELECT max(n) FROM b) FROM a",
        "SELECT n, (SELECT m FROM b WHERE b.n = a.n) FROM a",
        "SELECT n + (SELECT max(m) FROM b WHERE b.n = a.n) FROM a",
        "SELECT count(*) FROM a WHERE n IN (SELECT n FROM b)",
        "SELECT count(*) FILTER (WHERE n IN (SELECT n FROM b)) FROM a",
        "SELECT n FROM a WHERE n IN (SELECT n FROM a WHERE m IN (SELECT m FROM b))",
    ] {
        assert_eq!(read(2, sql), "ok", "{sql}");
        assert_eq!(read(1, sql), DENIED, "{sql}");
        // `EXPLAIN` は、`WHERE` の部分クエリを計画の前に解決する形だけを受け付ける。
        if sql.starts_with("SELECT n FROM a WHERE n IN") {
            let Statement::Explain(ExplainTarget::Scan(v)) =
                parse(&core, &format!("EXPLAIN {sql}"))
            else {
                panic!("explain of a scan expected: {sql}");
            };
            let explain = |role| {
                code(core.run_relational_explain_scan_in(&v, &session(role, role == 2), &snap))
            };
            assert_eq!(explain(2), "ok", "EXPLAIN {sql}");
            assert_eq!(explain(1), DENIED, "EXPLAIN {sql}");
        }
    }
    // 保存されたビューの本文と、読める表だけの本体は通る。
    for sql in [
        "SELECT n FROM v",
        "SELECT n FROM a WHERE n IN (SELECT n FROM w)",
        "SELECT n FROM a WHERE n IN (SELECT n FROM a)",
    ] {
        assert_eq!(read(1, sql), "ok", "{sql}");
    }
}

#[test]
fn cursor_rows_and_dml_predicates_check_the_same_way() {
    let (core, _g) = fixture("deferred-cursor-dml");
    let snap = core.storage.db().begin_read().expect("read");
    let query = tokenize("SELECT n FROM b").expect("lex");
    let inner = parse(&core, "SELECT n FROM b");
    let declare = |role: u64| {
        code(core.declare_cursor_source(
            &ctx(),
            &mut session(role, role == 2),
            &inner,
            &query,
            &["b".to_string()],
            1 << 20,
            false,
            &snap,
            None,
        ))
    };
    assert_eq!(declare(2), "ok");
    assert_eq!(declare(1), DENIED);

    let Statement::Scan(scan) = parse(&core, "SELECT n FROM a WHERE n IN (SELECT n FROM b)") else {
        panic!("scan expected");
    };
    let schema = get_table_schema_in_txn(&snap, "a").expect("schema");
    let write = core.storage.db().begin_write().expect("write");
    let resolve = |role: u64| {
        code(core.resolve_dml_where(
            &WriteTarget::InTxn(&write),
            &ctx(),
            &session(role, role == 2),
            &schema,
            &scan.where_predicates,
        ))
    };
    assert_eq!(resolve(2), "ok");
    assert_eq!(resolve(1), DENIED);
}
