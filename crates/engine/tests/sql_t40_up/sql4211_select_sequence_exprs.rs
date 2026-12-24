//! `SELECT` 内の `nextval`・`currval` の式位置・`currval` 単独形・修飾名（SQL-40・SQL-80・TABLE-24・
//! TABLE-27 のポインタ、Issue #4211。設計記録: `docs/design/sequence-namespace-and-ledger.md`）の結合テスト。
//!
//! 値・件数は SEQUENCE の定義（START・INCREMENT）から決まる絶対値で固定する。採番は非トランザクション。

use engine::catalog::ColumnType;
use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::exec::{Cell, ColumnMeta};
use engine::sql::mode::SessionState;
use engine::sql::transaction::SessionTransaction;
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::temp_db;
use temp_db::{unique_db_path, CleanupGuard};

fn new_core(label: &str) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(label);
    let storage = Storage::open(&path).expect("open storage");
    (
        EngineCore::from_storage(storage, Box::new(CpuScalarProvider))
            .with_write_lock_wait(std::time::Duration::from_millis(150)),
        CleanupGuard(path),
    )
}

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn ddl_session() -> SessionState {
    let mut session = SessionState::default();
    session.allow_ddl();
    session
}

fn auto(
    core: &EngineCore,
    tenant: &str,
    s: &mut SessionState,
    sql: &str,
) -> Result<SqlOutcome, SqlSurfaceError> {
    core.execute_sql_in_session(&ctx(tenant), s, sql)
}

fn tx<'a>(
    core: &'a EngineCore,
    s: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> Result<SqlOutcome, SqlSurfaceError> {
    core.execute_sql_in_txn(&ctx("alice"), s, txn, sql)
}

fn code(r: Result<SqlOutcome, SqlSurfaceError>) -> &'static str {
    r.expect_err("must fail").wire_code()
}

/// 1 行の結果の全セルを `bigint` の値として読む（列名・型も固定する）。
fn row(out: Result<SqlOutcome, SqlSurfaceError>, names: &[&str]) -> Vec<i64> {
    let SqlOutcome::Query(q) = out.unwrap_or_else(|e| panic!("{e:?}")) else {
        panic!("expected a query result");
    };
    assert_eq!(q.rows.len(), 1);
    let got: Vec<&str> = q
        .columns
        .iter()
        .map(|c| match c {
            ColumnMeta::Computed { name, ty, .. } => {
                assert_eq!(*ty, Some(ColumnType::BigInt));
                name.as_str()
            }
            other => panic!("unexpected column meta: {other:?}"),
        })
        .collect();
    assert_eq!(got, names);
    q.rows[0]
        .cells
        .iter()
        .map(|c| match c {
            Cell::SignedInteger(v) => *v,
            other => panic!("unexpected cell: {other:?}"),
        })
        .collect()
}

fn one(core: &EngineCore, s: &mut SessionState, sql: &str, name: &str) -> i64 {
    row(auto(core, "alice", s, sql), &[name])[0]
}

#[test]
fn currval_standalone_and_undefined() {
    let (core, _g) = new_core("sql4211_currval");
    let mut s = ddl_session();
    auto(&core, "alice", &mut s, "CREATE SEQUENCE sq START 5").unwrap();
    // 未定義は 55000。拒否は値を消費しない。
    assert_eq!(
        code(auto(&core, "alice", &mut s, "SELECT currval('sq')")),
        "55000"
    );
    assert_eq!(one(&core, &mut s, "SELECT nextval('sq')", "nextval"), 5);
    assert_eq!(one(&core, &mut s, "SELECT currval('sq')", "currval"), 5);
    assert_eq!(one(&core, &mut s, "SELECT currval('sq') AS c", "c"), 5);
    assert_eq!(
        one(&core, &mut s, "SELECT currval('public.sq')", "currval"),
        5
    );
    assert_eq!(
        code(auto(&core, "alice", &mut s, "SELECT currval('nope')")),
        "42P01"
    );
    // currval は消費しない。
    assert_eq!(one(&core, &mut s, "SELECT nextval('sq')", "nextval"), 6);
}

#[test]
fn expression_positions_and_multiple_items() {
    let (core, _g) = new_core("sql4211_expr");
    let mut s = ddl_session();
    auto(&core, "alice", &mut s, "CREATE SEQUENCE sq START 5").unwrap();
    assert_eq!(
        one(&core, &mut s, "SELECT nextval('sq') + 1", "?column?"),
        6
    );
    assert_eq!(
        one(&core, &mut s, "SELECT nextval('sq') * 2", "?column?"),
        12
    );
    // 1 行の中の複数項目は左から右。
    let r = row(
        auto(
            &core,
            "alice",
            &mut s,
            "SELECT nextval('sq'), currval('sq') AS c, nextval('sq')",
        ),
        &["nextval", "c", "nextval"],
    );
    assert_eq!(r, vec![7, 7, 8]);
    // 文字列へのキャスト。
    let out = auto(&core, "alice", &mut s, "SELECT nextval('sq')::text AS t").unwrap();
    let SqlOutcome::Query(q) = out else { panic!() };
    assert_eq!(q.rows[0].cells[0], Cell::Text("9".to_string()));
    // NULL 引数は NULL を返し値を消費しない。
    let out = auto(&core, "alice", &mut s, "SELECT nextval(NULL)").unwrap();
    let SqlOutcome::Query(q) = out else { panic!() };
    assert_eq!(q.rows[0].cells[0], Cell::Null);
    assert_eq!(one(&core, &mut s, "SELECT nextval('sq')", "nextval"), 10);
}

// tracked: #4587
#[test]
fn rejected_forms_do_not_consume() {
    let (core, _g) = new_core("sql4211_rej");
    let mut s = ddl_session();
    auto(&core, "alice", &mut s, "CREATE SEQUENCE sq START 1").unwrap();
    auto(&core, "alice", &mut s, "CREATE TABLE t (a INTEGER)").unwrap();
    for q in [
        "SELECT CASE WHEN true THEN 1 ELSE nextval('sq') END",
        "SELECT COALESCE(1, nextval('sq'))",
        "SELECT max(nextval('sq'))",
        "SELECT nextval('sq'::text)",
        "SELECT 1 WHERE nextval('sq') > 0",
        "SELECT nextval('sq') WHERE nextval('sq') > 0",
        "SELECT nextval(\"#1.sq\")",
    ] {
        let r = auto(&core, "alice", &mut s, q);
        assert!(r.is_err(), "{q}");
    }
    for q in [
        "SELECT nextval('nope') + 1",
        "SELECT nextval('t') + 1",
        "SELECT nextval('pg_temp.sq') + 1",
    ] {
        let r = code(auto(&core, "alice", &mut s, q));
        assert!(r == "42P01" || r == "42809", "{q}: {r}");
    }
    assert_eq!(one(&core, &mut s, "SELECT nextval('sq')", "nextval"), 1);
}

#[test]
fn limit_reached_mid_statement_keeps_consumed_values() {
    let (core, _g) = new_core("sql4211_limit");
    let mut s = ddl_session();
    auto(
        &core,
        "alice",
        &mut s,
        "CREATE SEQUENCE lim MAXVALUE 2 START 1",
    )
    .unwrap();
    let r = auto(
        &core,
        "alice",
        &mut s,
        "SELECT nextval('lim'), nextval('lim'), nextval('lim')",
    );
    assert_eq!(code(r), "2200H");
    // 2 件は消費済みで、currval は最後に払い出した値。
    assert_eq!(one(&core, &mut s, "SELECT currval('lim')", "currval"), 2);
}

#[test]
fn explicit_tx_rollback_does_not_rewind() {
    let (core, _g) = new_core("sql4211_tx");
    let mut s = ddl_session();
    auto(&core, "alice", &mut s, "CREATE SEQUENCE sq START 5").unwrap();
    let mut txn = core.new_session_transaction();
    tx(&core, &mut s, &mut txn, "BEGIN").unwrap();
    assert_eq!(
        row(
            tx(&core, &mut s, &mut txn, "SELECT nextval('sq') + 1"),
            &["?column?"]
        ),
        vec![6]
    );
    tx(&core, &mut s, &mut txn, "SAVEPOINT p").unwrap();
    let r = row(
        tx(
            &core,
            &mut s,
            &mut txn,
            "SELECT nextval('sq'), nextval('sq')",
        ),
        &["nextval", "nextval"],
    );
    assert_eq!(r, vec![6, 7]);
    tx(&core, &mut s, &mut txn, "ROLLBACK TO p").unwrap();
    let r = row(
        tx(&core, &mut s, &mut txn, "SELECT currval('sq')"),
        &["currval"],
    );
    assert_eq!(r, vec![7]);
    tx(&core, &mut s, &mut txn, "ROLLBACK").unwrap();
    assert_eq!(one(&core, &mut s, "SELECT currval('sq')", "currval"), 7);
    assert_eq!(one(&core, &mut s, "SELECT nextval('sq')", "nextval"), 8);
}

#[test]
fn read_only_tx_rejects_nextval_expression() {
    let (core, _g) = new_core("sql4211_ro");
    let mut s = ddl_session();
    auto(&core, "alice", &mut s, "CREATE SEQUENCE sq").unwrap();
    let mut txn = core.new_session_transaction();
    tx(&core, &mut s, &mut txn, "BEGIN READ ONLY").unwrap();
    let e = tx(&core, &mut s, &mut txn, "SELECT nextval('sq') + 1").expect_err("ro");
    assert_eq!(e.wire_code(), "25006");
}

#[test]
fn tenant_schema_qualified_in_expression_and_isolation() {
    let (core, _g) = new_core("sql4211_tenant");
    let mut sa = ddl_session();
    auto(&core, "alice", &mut sa, "CREATE SCHEMA s").unwrap();
    auto(&core, "alice", &mut sa, "CREATE SEQUENCE s.q START 5").unwrap();
    auto(&core, "alice", &mut sa, "CREATE SEQUENCE q START 50").unwrap();
    assert_eq!(
        one(&core, &mut sa, "SELECT nextval('s.q') + 0", "?column?"),
        5
    );
    assert_eq!(one(&core, &mut sa, "SELECT currval('s.q')", "currval"), 5);
    assert_eq!(
        one(&core, &mut sa, "SELECT nextval('public.q') + 0", "?column?"),
        50
    );
    let mut sb = ddl_session();
    // bob は alice の現在値を読めない。応答は未定義と同じ 55000。
    assert_eq!(
        code(auto(&core, "bob", &mut sb, "SELECT currval('q')")),
        "55000"
    );
    let bob = auto(&core, "bob", &mut sb, "SELECT currval('s.q')").expect_err("no schema");
    assert_eq!(bob.wire_code(), "3F000");
    assert_eq!(
        row(
            auto(&core, "bob", &mut sb, "SELECT nextval('q') + 0"),
            &["?column?"]
        ),
        vec![50]
    );
}

#[test]
fn integer_boundaries() {
    let (core, _g) = new_core("sql4211_bounds");
    let mut s = ddl_session();
    auto(
        &core,
        "alice",
        &mut s,
        "CREATE SEQUENCE big START 9223372036854775806 MAXVALUE 9223372036854775807",
    )
    .unwrap();
    assert_eq!(
        one(&core, &mut s, "SELECT nextval('big')", "nextval"),
        9223372036854775806
    );
    assert_eq!(
        one(&core, &mut s, "SELECT currval('big')", "currval"),
        9223372036854775806
    );
    assert_eq!(
        one(&core, &mut s, "SELECT nextval('big')", "nextval"),
        i64::MAX
    );
    assert_eq!(
        one(&core, &mut s, "SELECT currval('big')", "currval"),
        i64::MAX
    );
}

/// `$n` の引数は Parse・Describe・Bind・実行を通り、`nextval`・`currval` とも Text（OID 25）の引数として公告される。
#[test]
fn bind_parameter_argument_is_accepted() {
    let (core, _g) = new_core("sql4211_param");
    let mut s = ddl_session();
    auto(&core, "alice", &mut s, "CREATE SEQUENCE sq START 5").unwrap();
    for (sql, expected) in [
        ("SELECT nextval($1)", 5),
        ("SELECT currval($1)", 5),
        ("SELECT nextval($1) + 1", 7),
    ] {
        let prepared = core
            .parse_sql_prepared(sql)
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        assert!(
            core.describe_prepared_in_session(&s, &prepared).is_ok(),
            "{sql}"
        );
        let parsed = core
            .bind_prepared(&prepared, &[Some(b"sq".to_vec())])
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        let out = core
            .execute_parsed_in_session(&ctx("alice"), &mut s, &parsed)
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        let SqlOutcome::Query(q) = out else { panic!() };
        assert_eq!(q.rows[0].cells[0], Cell::SignedInteger(expected), "{sql}");
    }
}

/// 行に依存する式の拒否の固定。PG17 が受理する未実装の形で、拒否は値を消費しない。
/// `FROM` つきで行に依存しない形の受理は `sql4280_select_sequence_from`。
// tracked: #4587
#[test]
fn row_dependent_forms_are_rejected_without_consuming() {
    let (core, _g) = new_core("sql4211_from");
    let mut s = ddl_session();
    auto(&core, "alice", &mut s, "CREATE SEQUENCE sq START 1").unwrap();
    auto(&core, "alice", &mut s, "CREATE TABLE t (a INTEGER)").unwrap();
    let q = "SELECT a + nextval('sq') FROM t";
    assert_eq!(code(auto(&core, "alice", &mut s, q)), "0A000", "{q}");
    assert_eq!(one(&core, &mut s, "SELECT nextval('sq')", "nextval"), 1);
}

/// 混在した拒否対象の式は、先行項目の採番より前に拒否する。
#[test]
fn mixed_rejected_expression_consumes_nothing() {
    let (core, _g) = new_core("sql4211_mixed");
    let mut s = ddl_session();
    auto(&core, "alice", &mut s, "CREATE SEQUENCE sq START 1").unwrap();
    let r = auto(
        &core,
        "alice",
        &mut s,
        "SELECT nextval('sq'), COALESCE(1, nextval('sq'))",
    );
    assert!(r.is_err());
    assert_eq!(
        code(auto(&core, "alice", &mut s, "SELECT currval('sq')")),
        "55000"
    );
    assert_eq!(one(&core, &mut s, "SELECT nextval('sq')", "nextval"), 1);
}

/// READ ONLY Tx の `currval` は writer を要求せず読める。
#[test]
fn read_only_tx_allows_currval() {
    let (core, _g) = new_core("sql4211_ro_currval");
    let mut s = ddl_session();
    auto(&core, "alice", &mut s, "CREATE SEQUENCE sq START 7").unwrap();
    assert_eq!(one(&core, &mut s, "SELECT nextval('sq')", "nextval"), 7);
    let mut txn = core.new_session_transaction();
    tx(&core, &mut s, &mut txn, "BEGIN READ ONLY").unwrap();
    let out = tx(&core, &mut s, &mut txn, "SELECT currval('sq')");
    assert_eq!(row(out, &["currval"]), vec![7]);
    let e = tx(&core, &mut s, &mut txn, "SELECT nextval('sq') + 1").expect_err("ro");
    assert_eq!(e.wire_code(), "25006");
}

/// 非 VOLATILE 関数の本体は `nextval` を式位置でも呼べない。
#[test]
fn non_volatile_function_body_cannot_call_nextval() {
    let (core, _g) = new_core("sql4211_stable");
    let mut s = ddl_session();
    auto(&core, "alice", &mut s, "CREATE SEQUENCE sq START 1").unwrap();
    auto(
        &core,
        "alice",
        &mut s,
        "CREATE FUNCTION f() RETURNS int AS 'SELECT nextval(''sq'') + 0' LANGUAGE sql STABLE",
    )
    .unwrap();
    assert!(auto(&core, "alice", &mut s, "SELECT f()").is_err());
    assert_eq!(one(&core, &mut s, "SELECT nextval('sq')", "nextval"), 1);
}

/// Bind した修飾名はリテラルと同じ名前解決を通る。
#[test]
fn bound_qualified_name_resolves_like_a_literal() {
    let (core, _g) = new_core("sql4211_bind_qual");
    let mut s = ddl_session();
    auto(&core, "alice", &mut s, "CREATE SCHEMA s").unwrap();
    auto(&core, "alice", &mut s, "CREATE SEQUENCE s.q START 5").unwrap();
    let prepared = core.parse_sql_prepared("SELECT nextval($1)").unwrap();
    let parsed = core
        .bind_prepared(&prepared, &[Some(b"s.q".to_vec())])
        .unwrap();
    let out = core
        .execute_parsed_in_session(&ctx("alice"), &mut s, &parsed)
        .unwrap();
    let SqlOutcome::Query(q) = out else { panic!() };
    assert_eq!(q.rows[0].cells[0], Cell::SignedInteger(5));
}

/// Bind した未修飾名も、リテラルと同じく実行セッションの `search_path` を通って同じ SEQUENCE を採番する。
#[test]
fn bound_unqualified_name_follows_search_path_like_a_literal() {
    let (core, _g) = new_core("sql4211_bind_path");
    let mut s = ddl_session();
    auto(&core, "alice", &mut s, "CREATE SCHEMA s").unwrap();
    auto(&core, "alice", &mut s, "CREATE SEQUENCE s.q START 100").unwrap();
    auto(&core, "alice", &mut s, "CREATE SEQUENCE q START 1").unwrap();
    auto(&core, "alice", &mut s, "SET search_path = s, public").unwrap();
    let prepared = core.parse_sql_prepared("SELECT nextval($1)").unwrap();
    let parsed = core
        .bind_prepared(&prepared, &[Some(b"q".to_vec())])
        .unwrap();
    let out = core
        .execute_parsed_in_session(&ctx("alice"), &mut s, &parsed)
        .unwrap();
    let SqlOutcome::Query(q) = out else { panic!() };
    assert_eq!(q.rows[0].cells[0], Cell::SignedInteger(100));
    // 同じ名前のリテラルも s.q（次の値 101）、public.q は未消費。
    assert_eq!(one(&core, &mut s, "SELECT nextval('q')", "nextval"), 101);
    assert_eq!(
        one(&core, &mut s, "SELECT nextval('public.q')", "nextval"),
        1
    );
}

/// 名前の形が不正な項目は、先行項目の採番より前に拒否する（値も `currval` も変わらない）。
#[test]
fn invalid_name_shape_in_later_item_consumes_nothing() {
    let (core, _g) = new_core("sql4211_shape_prescan");
    let mut s = ddl_session();
    auto(&core, "alice", &mut s, "CREATE SEQUENCE sq START 1").unwrap();
    for q in [
        "SELECT nextval('sq'), nextval('\"sq\"')",
        "SELECT nextval('sq'), nextval('1bad')",
        "SELECT nextval('sq'), currval('a.b.c')",
    ] {
        assert!(auto(&core, "alice", &mut s, q).is_err(), "{q}");
    }
    assert_eq!(
        code(auto(&core, "alice", &mut s, "SELECT currval('sq')")),
        "55000"
    );
    assert_eq!(one(&core, &mut s, "SELECT nextval('sq')", "nextval"), 1);
}

/// 後続項目の束縛エラー（未定義関数）は、先行項目の採番より前に拒否する。
#[test]
fn bind_error_in_later_item_consumes_nothing() {
    let (core, _g) = new_core("sql4211_bind_err");
    let mut s = ddl_session();
    auto(&core, "alice", &mut s, "CREATE SEQUENCE sq START 1").unwrap();
    let r = auto(
        &core,
        "alice",
        &mut s,
        "SELECT nextval('sq'), missing_function()",
    );
    assert!(r.is_err());
    assert_eq!(
        code(auto(&core, "alice", &mut s, "SELECT currval('sq')")),
        "55000"
    );
    assert_eq!(one(&core, &mut s, "SELECT nextval('sq')", "nextval"), 1);
}

/// 後続項目の名前解決の拒否（不在 `42P01`・他種別 `42809`・`pg_temp` 修飾 `42P01`）は、先行項目の採番より前に
/// 返り、値も `currval` も変わらない。
#[test]
fn name_resolution_failure_in_later_item_consumes_nothing() {
    let (core, _g) = new_core("sql4211_resolve_prescan");
    let mut s = ddl_session();
    auto(&core, "alice", &mut s, "CREATE SEQUENCE sq START 1").unwrap();
    auto(&core, "alice", &mut s, "CREATE TABLE t (a INT)").unwrap();
    for (q, want) in [
        ("SELECT nextval('sq'), nextval('nope')", "42P01"),
        ("SELECT nextval('sq'), nextval('pg_temp.sq')", "42P01"),
        ("SELECT nextval('sq'), nextval('t')", "42809"),
        ("SELECT nextval('sq'), currval('nope')", "42P01"),
    ] {
        assert_eq!(code(auto(&core, "alice", &mut s, q)), want, "{q}");
    }
    assert_eq!(
        code(auto(&core, "alice", &mut s, "SELECT currval('sq')")),
        "55000"
    );
    assert_eq!(one(&core, &mut s, "SELECT nextval('sq')", "nextval"), 1);
}

/// 後続項目の権限不足（`42501`）は、先行項目の採番より前に返り、値も `currval` も変わらない。
#[test]
fn privilege_denied_in_later_item_consumes_nothing() {
    let (core, _g) = new_core("sql4211_acl_prescan");
    let mut op = ddl_session();
    auto(&core, "alice", &mut op, "CREATE ROLE ra").unwrap();
    auto(&core, "alice", &mut op, "CREATE ROLE rb").unwrap();
    auto(&core, "alice", &mut op, "CREATE SEQUENCE sq START 1").unwrap();
    auto(&core, "alice", &mut op, "CREATE SEQUENCE sq2 START 1").unwrap();
    let mut own = SessionState::default();
    own.bind_role_ids(1, 1);
    own.allow_ddl();
    auto(&core, "alice", &mut own, "GRANT USAGE ON SEQUENCE sq TO rb").unwrap();
    let mut b = SessionState::default();
    assert!(b.bind_resolution_tenant("alice"));
    b.bind_role_ids(2, 2);
    for q in [
        "SELECT nextval('sq'), nextval('sq2')",
        "SELECT nextval('sq'), currval('sq2')",
    ] {
        assert_eq!(code(auto(&core, "alice", &mut b, q)), "42501", "{q}");
    }
    assert_eq!(one(&core, &mut b, "SELECT nextval('sq')", "nextval"), 1);
}

/// FROM なし SELECT の負の OFFSET は 22000 で拒否され、採番を消費しない。
#[test]
fn negative_offset_does_not_consume() {
    let (core, _g) = new_core("sql4211_neg_offset");
    let mut s = ddl_session();
    auto(&core, "alice", &mut s, "CREATE SEQUENCE sq START 5").unwrap();
    assert_eq!(
        code(auto(
            &core,
            "alice",
            &mut s,
            "SELECT nextval('sq') OFFSET -1"
        )),
        "22000"
    );
    assert_eq!(one(&core, &mut s, "SELECT nextval('sq')", "nextval"), 5);
}
