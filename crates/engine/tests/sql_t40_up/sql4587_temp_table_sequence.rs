//! 一時表の単一表走査での `nextval`・`currval`（SQL-40・SQL-80・TABLE-24・TABLE-44 のポインタ、Issue #4587。
//! 設計記録: `docs/design/sequence-namespace-and-ledger.md`）。走査は一時表、採番は永続側の SEQUENCE。
//!
//! 値・順・消費数は PostgreSQL 17.11 の実測（`scripts/pg17_compare/select_sequence/temp_table.scn`）の
//! 絶対値で固定する。

use std::sync::Arc;

use engine::core::{EngineCore, PreparedSql};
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

fn auto_as(
    core: &EngineCore,
    tenant: &str,
    s: &mut SessionState,
    sql: &str,
) -> Result<SqlOutcome, SqlSurfaceError> {
    core.execute_sql_in_session(&ctx(tenant), s, sql)
}

fn auto(core: &EngineCore, s: &mut SessionState, sql: &str) -> Result<SqlOutcome, SqlSurfaceError> {
    auto_as(core, "alice", s, sql)
}

fn run(core: &EngineCore, s: &mut SessionState, sql: &str) {
    auto(core, s, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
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

/// 全セルを整数として行ごとに読む。
fn grid(out: Result<SqlOutcome, SqlSurfaceError>) -> Vec<Vec<i64>> {
    let SqlOutcome::Query(q) = out.unwrap_or_else(|e| panic!("{e:?}")) else {
        panic!("expected a query result");
    };
    q.rows
        .iter()
        .map(|r| {
            r.cells
                .iter()
                .map(|c| match c {
                    Cell::SignedInteger(v) => *v,
                    Cell::Integer(v) => i64::try_from(*v).expect("fits"),
                    other => panic!("unexpected cell: {other:?}"),
                })
                .collect()
        })
        .collect()
}

fn next(core: &EngineCore, s: &mut SessionState, seq: &str) -> i64 {
    grid(auto(core, s, &format!("SELECT nextval('{seq}')")))[0][0]
}

/// 一時表 `tt`（3,1,2 の順に挿入）と SEQUENCE `sq`。
fn setup(label: &str) -> (EngineCore, CleanupGuard, SessionState) {
    let (core, g) = new_core(label);
    let mut s = ddl_session();
    run(&core, &mut s, "CREATE SEQUENCE sq START 1");
    run(&core, &mut s, "CREATE TEMP TABLE tt (a INTEGER)");
    run(&core, &mut s, "INSERT INTO tt (a) VALUES (3), (1), (2)");
    (core, g, s)
}

#[test]
fn values_order_and_consumption_match_pg17() {
    let (core, _g, mut s) = setup("sql4587_temp_values");
    let one = |v: i64| vec![v];
    for (sql, want) in [
        ("SELECT nextval('sq') FROM tt", vec![one(1), one(2), one(3)]),
        ("SELECT currval('sq')", vec![one(3)]),
        (
            "SELECT a + nextval('sq') FROM tt",
            vec![one(7), one(6), one(8)],
        ),
        (
            "SELECT CASE WHEN a > 1 THEN nextval('sq') ELSE 0 END, a FROM tt",
            vec![vec![7, 3], vec![0, 1], vec![8, 2]],
        ),
        (
            "SELECT nextval('sq'), a FROM tt ORDER BY a",
            vec![vec![9, 1], vec![10, 2], vec![11, 3]],
        ),
        (
            "SELECT nextval('sq') AS n, a FROM tt ORDER BY n DESC LIMIT 1",
            vec![vec![14, 2]],
        ),
        ("SELECT nextval('sq'), a FROM tt LIMIT 1", vec![vec![15, 3]]),
        (
            "SELECT nextval('sq'), a FROM tt ORDER BY a LIMIT 1 OFFSET 1",
            vec![vec![17, 2]],
        ),
        (
            "SELECT nextval('sq'), a FROM tt ORDER BY a FETCH FIRST 1 ROWS WITH TIES",
            vec![vec![18, 1]],
        ),
        ("SELECT nextval('sq')", vec![one(20)]),
        (
            "SELECT nextval('sq'), a FROM tt WHERE a > 1",
            vec![vec![21, 3], vec![22, 2]],
        ),
    ] {
        assert_eq!(grid(auto(&core, &mut s, sql)), want, "{sql}");
    }
}

/// 一時表の走査の採番項目と残りの項目の `current_schema` 系は、永続側の SCHEMA で解決し、
/// 内側の読み取りをやり直しても採番は行の数だけ進む（値は PostgreSQL 17.11 の実測）。
#[test]
fn schema_functions_resolve_on_the_permanent_side_without_consuming_twice() {
    let (core, _g, mut s) = setup("sql4587_temp_schema_fn");
    // `s1` は永続側にだけある。一時コアで解決すると値が変わる。
    run(&core, &mut s, "CREATE SCHEMA s1");
    run(&core, &mut s, "SET search_path TO s1, public");
    let texts = |out: Result<SqlOutcome, SqlSurfaceError>| -> Vec<String> {
        let SqlOutcome::Query(q) = out.unwrap_or_else(|e| panic!("{e:?}")) else {
            panic!("expected a query result");
        };
        q.rows
            .iter()
            .map(|r| match &r.cells[0] {
                Cell::Text(t) => t.clone(),
                other => panic!("unexpected cell: {other:?}"),
            })
            .collect()
    };
    for (sql, want) in [
        (
            "SELECT nextval('public.sq') || current_schema() FROM tt",
            ["1s1", "2s1", "3s1"],
        ),
        (
            "SELECT nextval('public.sq') || (current_schemas(false))[1] FROM tt",
            ["4s1", "5s1", "6s1"],
        ),
        (
            "SELECT nextval('public.sq') || (current_schemas(false))[1] FROM tt \
             WHERE current_schema() = 's1'",
            ["7s1", "8s1", "9s1"],
        ),
    ] {
        assert_eq!(texts(auto(&core, &mut s, sql)), want, "{sql}");
    }
    // 2 関数が残りの項目だけにある形（走査の側で解決する）。
    let SqlOutcome::Query(q) = auto(
        &core,
        &mut s,
        "SELECT nextval('public.sq'), current_schema() FROM tt",
    )
    .unwrap_or_else(|e| panic!("{e:?}")) else {
        panic!("expected a query result");
    };
    assert_eq!(q.rows.len(), 3);
    for (row, n) in q.rows.iter().zip(10..) {
        assert_eq!(
            row.cells,
            [Cell::SignedInteger(n), Cell::Text("s1".to_string())]
        );
    }
    // 拡張クエリの Describe と Execute。
    let sql = "SELECT nextval('public.sq') || current_schema() FROM tt";
    let prepared = core
        .parse_sql_prepared_with_declared_in_session(&s, sql, &[])
        .unwrap_or_else(|e| panic!("{e:?}"));
    core.describe_prepared_in_session(&s, &prepared)
        .unwrap_or_else(|e| panic!("{e:?}"));
    let out = core
        .bind_prepared_in_session(&s, &prepared, &[])
        .and_then(|p| core.execute_parsed_in_session(&ctx("alice"), &mut s, &p));
    assert_eq!(texts(out), ["13s1", "14s1", "15s1"]);
    // 明示 Tx の `ROLLBACK` の後も値は戻らない。
    let mut txn = core.new_session_transaction();
    tx(&core, &mut s, &mut txn, "BEGIN").unwrap();
    assert_eq!(
        texts(tx(&core, &mut s, &mut txn, sql)),
        ["16s1", "17s1", "18s1"]
    );
    tx(&core, &mut s, &mut txn, "ROLLBACK").unwrap();
    assert_eq!(next(&core, &mut s, "public.sq"), 19);
    // 定数の `NULL` で採番を省いても、残る 2 関数は解決する。
    let sql =
        "SELECT CASE nextval('public.sq') WHEN NULL::integer THEN 'y' ELSE current_schema() END \
               FROM tt";
    assert_eq!(texts(auto(&core, &mut s, sql)), ["s1", "s1", "s1"]);
    assert_eq!(next(&core, &mut s, "public.sq"), 20);
}

/// 一時表の採番項目の `current_schemas` は、列引数が `0A000`、引数の個数の違反が `42883` で、
/// どちらも採番の前に拒否する。定数の `NULL` で評価されない枝の中の呼び出しも同じ。
// tracked: #3534
#[test]
fn invalid_schema_function_calls_are_rejected_before_consuming() {
    let (core, _g, mut s) = setup("sql4587_temp_schema_fn_args");
    run(&core, &mut s, "CREATE TEMP TABLE te (t BOOLEAN)");
    run(&core, &mut s, "INSERT INTO te (t) VALUES (true)");
    for (sql, want) in [
        (
            "SELECT nextval('sq') || (current_schemas(t))[1] FROM te",
            "0A000",
        ),
        ("SELECT nextval('sq'), current_schemas(t) FROM te", "0A000"),
        (
            "SELECT nextval('sq') || (current_schemas(t, 1))[1] FROM te",
            "42883",
        ),
        (
            "SELECT nextval('sq'), current_schemas(t, 1) FROM te",
            "42883",
        ),
        (
            "SELECT nextval('sq') || (current_schemas(t, 1))[1] FROM te WHERE t = false",
            "42883",
        ),
        (
            "SELECT CASE nextval('sq') WHEN NULL::integer THEN (current_schemas(t, 1))[1] \
             ELSE 'x' END FROM te",
            "42883",
        ),
        (
            "SELECT CASE nextval('sq') WHEN NULL::integer THEN (current_schemas(t))[1] \
             ELSE 'x' END FROM te",
            "0A000",
        ),
        (
            "SELECT CASE NULL::integer WHEN nextval('sq') THEN (current_schemas(true, 1))[1] \
             ELSE 'x' END FROM tt",
            "42883",
        ),
        (
            "SELECT CASE nextval('sq') WHEN NULL::integer THEN (current_schemas(true, 1))[1] \
             ELSE 'x' END",
            "42883",
        ),
        (
            "SELECT NULL::integer + nextval('sq') || (current_schemas(t, 1))[1] FROM te",
            "42883",
        ),
    ] {
        assert_eq!(code(auto(&core, &mut s, sql)), want, "{sql}");
    }
    // Describe も Execute と同じ SQLSTATE を返す。
    for (sql, want) in [
        (
            "SELECT nextval('sq') || (current_schemas(t))[1] FROM te",
            "0A000",
        ),
        (
            "SELECT nextval('sq') || (current_schemas(t, 1))[1] FROM te",
            "42883",
        ),
    ] {
        let described = core
            .parse_sql_prepared_with_declared_in_session(&s, sql, &[])
            .and_then(|p| core.describe_prepared_in_session(&s, &p))
            .map(|_| ())
            .expect_err("describe must reject");
        assert_eq!(described.wire_code(), want, "{sql}");
    }
    assert_eq!(next(&core, &mut s, "sq"), 1);
}

#[test]
fn zero_rows_unknown_names_and_on_commit_delete_rows() {
    let (core, _g, mut s) = setup("sql4587_temp_zero");
    run(&core, &mut s, "CREATE TEMP TABLE te (a INTEGER)");
    assert!(grid(auto(&core, &mut s, "SELECT nextval('sq') FROM te")).is_empty());
    for q in [
        "SELECT nextval('nope') FROM tt",
        "SELECT nextval('nope') FROM te",
    ] {
        assert_eq!(code(auto(&core, &mut s, q)), "42P01", "{q}");
    }
    assert_eq!(next(&core, &mut s, "sq"), 1);
    run(
        &core,
        &mut s,
        "CREATE TEMP TABLE tc (a INTEGER) ON COMMIT DELETE ROWS",
    );
    let mut txn = core.new_session_transaction();
    tx(&core, &mut s, &mut txn, "BEGIN").unwrap();
    tx(
        &core,
        &mut s,
        &mut txn,
        "INSERT INTO tc (a) VALUES (1), (2)",
    )
    .unwrap();
    assert_eq!(
        grid(tx(
            &core,
            &mut s,
            &mut txn,
            "SELECT nextval('sq'), a FROM tc"
        )),
        vec![vec![2, 1], vec![3, 2]]
    );
    tx(&core, &mut s, &mut txn, "COMMIT").unwrap();
    assert!(grid(auto(&core, &mut s, "SELECT nextval('sq'), a FROM tc")).is_empty());
    assert_eq!(next(&core, &mut s, "sq"), 4);
}

#[test]
fn explicit_transactions_keep_consumed_values() {
    let (core, _g, mut s) = setup("sql4587_temp_txn");
    let mut txn = core.new_session_transaction();
    tx(&core, &mut s, &mut txn, "BEGIN").unwrap();
    let sql = "SELECT nextval('sq') FROM tt";
    assert_eq!(
        grid(tx(&core, &mut s, &mut txn, sql)),
        vec![vec![1], vec![2], vec![3]]
    );
    tx(&core, &mut s, &mut txn, "SAVEPOINT p").unwrap();
    tx(&core, &mut s, &mut txn, "INSERT INTO tt (a) VALUES (4)").unwrap();
    assert_eq!(grid(tx(&core, &mut s, &mut txn, sql)).len(), 4);
    tx(&core, &mut s, &mut txn, "ROLLBACK TO SAVEPOINT p").unwrap();
    assert_eq!(
        grid(tx(&core, &mut s, &mut txn, sql)),
        vec![vec![8], vec![9], vec![10]]
    );
    tx(&core, &mut s, &mut txn, "ROLLBACK").unwrap();
    assert_eq!(
        grid(auto(&core, &mut s, "SELECT currval('sq')")),
        vec![vec![10]]
    );
    assert_eq!(next(&core, &mut s, "sq"), 11);
}

// intentional: docs/design/sequence-namespace-and-ledger.md
#[test]
fn read_only_and_non_volatile_bodies_cannot_consume() {
    let (core, _g, mut s) = setup("sql4587_temp_readonly");
    run(&core, &mut s, "CREATE TEMP TABLE te (a INTEGER)");
    let mut txn = core.new_session_transaction();
    tx(&core, &mut s, &mut txn, "BEGIN READ ONLY").unwrap();
    assert_eq!(
        code(tx(&core, &mut s, &mut txn, "SELECT nextval('sq') FROM tt")),
        "25006"
    );
    tx(&core, &mut s, &mut txn, "ROLLBACK").unwrap();
    tx(&core, &mut s, &mut txn, "BEGIN READ ONLY").unwrap();
    assert!(grid(tx(&core, &mut s, &mut txn, "SELECT nextval('sq') FROM te")).is_empty());
    tx(&core, &mut s, &mut txn, "ROLLBACK").unwrap();
    run(
        &core,
        &mut s,
        "CREATE FUNCTION f() RETURNS bigint LANGUAGE plpgsql STABLE AS $$ DECLARE x bigint; BEGIN SELECT nextval('sq') INTO x FROM tt; RETURN x; END $$",
    );
    assert_eq!(code(auto(&core, &mut s, "SELECT f()")), "0A000");
    assert_eq!(next(&core, &mut s, "sq"), 1);
}

/// 名前は永続表の走査と同じ SEQUENCE に解決する（別の SEQUENCE を進めない）。
#[test]
fn names_resolve_like_a_persistent_table_scan() {
    let (core, _g, mut s) = setup("sql4587_temp_names");
    run(&core, &mut s, "CREATE SCHEMA other");
    run(&core, &mut s, "CREATE SEQUENCE other.sq START 100");
    run(&core, &mut s, "CREATE TABLE public.pt (a INTEGER)");
    run(&core, &mut s, "INSERT INTO pt (a) VALUES (1)");
    run(&core, &mut s, "CREATE TEMP TABLE one (a INTEGER)");
    run(&core, &mut s, "INSERT INTO one (a) VALUES (1)");
    let both = |core: &EngineCore, s: &mut SessionState, arg: &str| {
        let temp = grid(auto(core, s, &format!("SELECT nextval('{arg}') FROM one")))[0][0];
        let persistent = grid(auto(core, s, &format!("SELECT nextval('{arg}') FROM pt")))[0][0];
        assert_eq!(persistent, temp + 1, "{arg}");
        temp
    };
    assert_eq!(both(&core, &mut s, "sq"), 1);
    assert_eq!(both(&core, &mut s, "public.sq"), 3);
    assert_eq!(both(&core, &mut s, "other.sq"), 100);
    // Parse の後の `SET search_path` は、永続表の走査と同じく実行時の解決に従う。
    let prepare = |s: &SessionState, table: &str| {
        let sql = format!("SELECT nextval('sq') FROM {table}");
        core.parse_sql_prepared_with_declared_in_session(s, &sql, &[])
            .unwrap_or_else(|e| panic!("{e:?}"))
    };
    let prepared = [prepare(&s, "pt"), prepare(&s, "one")];
    run(&core, &mut s, "SET search_path TO other, public");
    for (prepared, want) in prepared.iter().zip([102, 103]) {
        let out = core
            .bind_prepared_in_session(&s, prepared, &[])
            .and_then(|p| core.execute_parsed_in_session(&ctx("alice"), &mut s, &p));
        assert_eq!(grid(out), vec![vec![want]]);
    }
    assert_eq!(
        grid(auto(&core, &mut s, "SELECT nextval('public.sq')")),
        vec![vec![5]]
    );
}

/// 同名の永続表があっても、一時表の行と列定義だけを読む。
#[test]
fn shadowed_persistent_table_is_not_read() {
    let (core, _g) = new_core("sql4587_temp_shadow");
    let mut s = ddl_session();
    run(&core, &mut s, "CREATE SEQUENCE sq START 1");
    run(&core, &mut s, "CREATE TABLE x (b INTEGER, a TEXT)");
    run(&core, &mut s, "INSERT INTO x (b, a) VALUES (9, 'p')");
    run(&core, &mut s, "CREATE TEMP TABLE x (a INTEGER)");
    run(&core, &mut s, "INSERT INTO x (a) VALUES (20), (10)");
    assert_eq!(
        grid(auto(&core, &mut s, "SELECT a + nextval('sq') FROM x")),
        vec![vec![21], vec![12]]
    );
    assert_eq!(
        grid(auto(
            &core,
            &mut s,
            "SELECT nextval('sq') AS n, a FROM x ORDER BY n DESC"
        )),
        vec![vec![4, 10], vec![3, 20]]
    );
}

/// 一時表の列定義の参照は読み取り集合に入らず、同名の永続表への他セッションの書き込みで `40001` にしない。
#[test]
fn temp_scan_does_not_join_the_read_set() {
    for (i, sql) in [
        "SELECT a + nextval('sq') FROM x",
        "SELECT nextval('sq'), a FROM x ORDER BY a",
        "SELECT nextval('sq') AS n, a FROM x ORDER BY n",
    ]
    .into_iter()
    .enumerate()
    {
        let (core, _g) = new_core(&format!("sql4587_temp_read_set_{i}"));
        let mut s = ddl_session();
        run(&core, &mut s, "CREATE SEQUENCE sq START 1");
        run(&core, &mut s, "CREATE TABLE pt (a INTEGER)");
        run(&core, &mut s, "CREATE TABLE x (a INTEGER)");
        run(&core, &mut s, "CREATE TEMP TABLE x (a INTEGER)");
        run(&core, &mut s, "INSERT INTO x (a) VALUES (1)");
        let mut txn = core.new_session_transaction();
        tx(&core, &mut s, &mut txn, "BEGIN").unwrap();
        tx(&core, &mut s, &mut txn, "SELECT a FROM pt").unwrap();
        run(
            &core,
            &mut ddl_session(),
            "INSERT INTO public.x (a) VALUES (9)",
        );
        assert_eq!(grid(tx(&core, &mut s, &mut txn, sql)).len(), 1, "{sql}");
        tx(&core, &mut s, &mut txn, "COMMIT").unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    }
}

#[test]
fn sequence_privilege_is_required() {
    let (core, _g) = new_core("sql4587_temp_acl");
    let mut op = ddl_session();
    run(&core, &mut op, "CREATE ROLE ra");
    run(&core, &mut op, "CREATE ROLE rb");
    run(&core, &mut op, "CREATE SEQUENCE sq START 1");
    run(&core, &mut op, "CREATE SEQUENCE sq2 START 1");
    let mut own = SessionState::default();
    own.bind_role_ids(1, 1);
    own.allow_ddl();
    run(&core, &mut own, "GRANT USAGE ON SEQUENCE sq TO rb");
    let mut b = SessionState::default();
    assert!(b.bind_resolution_tenant("alice"));
    b.bind_role_ids(2, 2);
    run(&core, &mut b, "CREATE TEMP TABLE tt (a INTEGER)");
    run(&core, &mut b, "INSERT INTO tt (a) VALUES (1)");
    for q in [
        "SELECT nextval('sq2') FROM tt",
        "SELECT nextval('sq'), nextval('sq2') FROM tt",
        // 定数の NULL で呼ばれない採番も、権限は検査する（PostgreSQL より厳しい）。
        "SELECT NULL::integer + nextval('sq2') FROM tt",
    ] {
        assert_eq!(code(auto(&core, &mut b, q)), "42501", "{q}");
    }
    assert_eq!(
        grid(auto(&core, &mut b, "SELECT nextval('sq') FROM tt")),
        vec![vec![1]]
    );
}

#[test]
fn tenants_are_isolated() {
    let (core, _g) = new_core("sql4587_temp_tenants");
    let mut def = ddl_session();
    auto_as(&core, "sys", &mut def, "CREATE SEQUENCE sq START 1").unwrap();
    let rows = [("alice", 3usize), ("bob", 1), ("carol", 0)];
    let mut sessions = Vec::new();
    for (t, n) in rows {
        let mut s = SessionState::default();
        auto_as(&core, t, &mut s, "CREATE TEMP TABLE tt (a INTEGER)").unwrap();
        for i in 0..n {
            auto_as(
                &core,
                t,
                &mut s,
                &format!("INSERT INTO tt (a) VALUES ({i})"),
            )
            .unwrap();
        }
        sessions.push(s);
    }
    for ((t, n), s) in rows.iter().zip(sessions.iter_mut()) {
        let got = grid(auto_as(&core, t, s, "SELECT nextval('sq') FROM tt"));
        let want: Vec<Vec<i64>> = (1..=i64::try_from(*n).unwrap()).map(|v| vec![v]).collect();
        assert_eq!(got, want, "{t}");
    }
    // 別テナントのコンテキストで他人のセッションの一時表は読めず、採番もしない。
    let foreign = sessions.first_mut().expect("alice session");
    let err = auto_as(&core, "bob", foreign, "SELECT nextval('sq') FROM tt")
        .expect_err("foreign temp table");
    assert_eq!(err.wire_code(), "XX000");
    let message = err.to_string();
    for hidden in ["alice", "bob", "carol", "tt", "sq"] {
        assert!(
            !message
                .split(|c: char| !c.is_alphanumeric())
                .any(|w| w == hidden),
            "{message}"
        );
    }
    assert_eq!(
        grid(auto_as(
            &core,
            "bob",
            &mut sessions[1],
            "SELECT nextval('sq')"
        )),
        vec![vec![2]]
    );
}

/// 一時表の他の経路と、永続表との混在は閉じたまま。いずれも値を消費しない。
// tracked: #3534
#[test]
fn other_temp_paths_stay_rejected() {
    let (core, _g, mut s) = setup("sql4587_temp_rejected");
    run(&core, &mut s, "CREATE TABLE pt (a INTEGER)");
    run(&core, &mut s, "INSERT INTO pt (a) VALUES (1)");
    // `42601` は構文段の拒否（永続表でも同じ）。
    for (q, want) in [
        ("SELECT nextval('sq') FROM tt FOR UPDATE", "0A000"),
        ("EXPLAIN SELECT nextval('sq') FROM tt", "0A000"),
        (
            "EXPLAIN (FORMAT JSON) SELECT nextval('sq') FROM tt",
            "0A000",
        ),
        ("EXPLAIN (VERBOSE) SELECT nextval('sq') FROM tt", "0A000"),
        ("EXPLAIN ANALYZE SELECT nextval('sq') FROM tt", "0A000"),
        ("SELECT DISTINCT nextval('sq') FROM tt", "42601"),
        ("SELECT nextval('sq') FROM tt, pt", "42601"),
        (
            "SELECT nextval('sq') FROM tt UNION SELECT a FROM pt",
            "0A000",
        ),
        ("INSERT INTO pt (a) SELECT nextval('sq') FROM tt", "0A000"),
    ] {
        assert_eq!(code(auto(&core, &mut s, q)), want, "{q}");
    }
    let copy = "COPY (SELECT nextval('sq') FROM tt) TO STDOUT";
    let copy_code = core
        .begin_copy(&ctx("alice"), &s, copy)
        .err()
        .map(|e| e.wire_code());
    assert_eq!(copy_code, Some("0A000"));
    let mut txn = core.new_session_transaction();
    tx(&core, &mut s, &mut txn, "BEGIN").unwrap();
    assert_eq!(
        code(tx(
            &core,
            &mut s,
            &mut txn,
            "DECLARE c CURSOR FOR SELECT nextval('sq') FROM tt"
        )),
        "0A000"
    );
    tx(&core, &mut s, &mut txn, "ROLLBACK").unwrap();
    assert_eq!(next(&core, &mut s, "sq"), 1);
}

#[test]
fn describe_matches_execute_and_name_parameter_works() {
    let (core, _g, mut s) = setup("sql4587_temp_describe");
    let sql = "SELECT nextval($1), a FROM tt ORDER BY a";
    let prepared = core
        .parse_sql_prepared_with_declared_in_session(&s, sql, &[])
        .unwrap_or_else(|e| panic!("{e:?}"));
    let described: Vec<ColumnMeta> = core
        .describe_prepared_in_session(&s, &prepared)
        .unwrap_or_else(|e| panic!("{e:?}"))
        .expect("columns");
    let bound = core
        .bind_prepared_in_session(&s, &prepared, &[Some(b"sq".to_vec())])
        .unwrap_or_else(|e| panic!("{e:?}"));
    let out = core
        .execute_parsed_in_session(&ctx("alice"), &mut s, &bound)
        .unwrap_or_else(|e| panic!("{e:?}"));
    let SqlOutcome::Query(q) = &out else {
        panic!("expected a query result");
    };
    assert_eq!(q.columns, described);
    assert_eq!(grid(Ok(out)), vec![vec![1, 1], vec![2, 2], vec![3, 3]]);
}

/// Parse から Bind まで。portal に相当する組を返す。
fn bind<'a>(
    core: &'a EngineCore,
    s: &SessionState,
    txn: &SessionTransaction<'a>,
    prepared: &Arc<PreparedSql>,
) -> Result<(Arc<PreparedSql>, engine::core::ParsedSql), SqlSurfaceError> {
    let refreshed = core.refresh_prepared_in_txn(s, txn, prepared)?;
    let parsed = core.bind_refreshed_in_txn(s, txn, &refreshed, &[])?;
    Ok((refreshed, parsed))
}

/// DDL を積んだ Tx は、簡易・DDL 前後の portal・Describe のいずれも `0A000` で、値を消費しない。
// tracked: #3534
#[test]
fn ddl_in_transaction_closes_the_temp_scan() {
    let sql = "SELECT nextval('sq') FROM tt";
    for (i, ddl) in [
        "CREATE TABLE made (a INTEGER)",
        "ALTER SEQUENCE other_sq RENAME TO renamed_sq",
        "REVOKE USAGE ON SEQUENCE other_sq FROM ra",
        "CREATE SCHEMA made_schema",
    ]
    .into_iter()
    .enumerate()
    {
        let (core, _g) = new_core(&format!("sql4587_temp_ddl_{i}"));
        run(&core, &mut ddl_session(), "CREATE ROLE ra");
        // `REVOKE` は所有者のロールに束縛したセッションだけが実行できる。
        let mut s = ddl_session();
        s.bind_role_ids(1, 1);
        // Parse は ctx を受け取らないので、ロールの実在はセッションのテナントで確かめる（wire の接続と同じ）。
        assert!(s.bind_resolution_tenant("alice"));
        run(&core, &mut s, "CREATE SEQUENCE sq START 1");
        run(&core, &mut s, "CREATE SEQUENCE other_sq");
        run(&core, &mut s, "GRANT USAGE ON SEQUENCE other_sq TO ra");
        run(&core, &mut s, "CREATE TEMP TABLE tt (a INTEGER)");
        run(&core, &mut s, "INSERT INTO tt (a) VALUES (3), (1), (2)");
        let prepare = |s: &SessionState, txn: &SessionTransaction<'_>| {
            core.parse_sql_prepared_with_declared_in_txn(s, txn, sql, &[])
                .map(Arc::new)
        };

        // 簡易クエリ。
        let mut txn = core.new_session_transaction();
        tx(&core, &mut s, &mut txn, "BEGIN").unwrap();
        tx(&core, &mut s, &mut txn, ddl).unwrap_or_else(|e| panic!("{ddl}: {e:?}"));
        let out = tx(&core, &mut s, &mut txn, sql);
        assert_eq!(code(out), "0A000", "{ddl}");
        tx(&core, &mut s, &mut txn, "ROLLBACK").unwrap();

        // DDL の前に Bind した portal。
        let mut txn = core.new_session_transaction();
        tx(&core, &mut s, &mut txn, "BEGIN").unwrap();
        let prepared = prepare(&s, &txn).unwrap_or_else(|e| panic!("{e:?}"));
        let portal = bind(&core, &s, &txn, &prepared).unwrap_or_else(|e| panic!("{e:?}"));
        tx(&core, &mut s, &mut txn, ddl).unwrap_or_else(|e| panic!("{ddl}: {e:?}"));
        let out =
            core.execute_prepared_in_txn(&ctx("alice"), &mut s, &mut txn, &portal.0, &portal.1);
        assert_eq!(code(out), "0A000", "{ddl}");
        tx(&core, &mut s, &mut txn, "ROLLBACK").unwrap();

        // DDL の後の Parse・Describe・Bind・Execute。
        let mut txn = core.new_session_transaction();
        tx(&core, &mut s, &mut txn, "BEGIN").unwrap();
        tx(&core, &mut s, &mut txn, ddl).unwrap_or_else(|e| panic!("{ddl}: {e:?}"));
        let prepared = prepare(&s, &txn).unwrap_or_else(|e| panic!("{e:?}"));
        let described = core
            .describe_prepared_in_txn(&s, &txn, &prepared)
            .expect_err("describe must reject");
        assert_eq!(described.wire_code(), "0A000", "{ddl}");
        let out = bind(&core, &s, &txn, &prepared).and_then(|p| {
            core.execute_prepared_in_txn(&ctx("alice"), &mut s, &mut txn, &p.0, &p.1)
        });
        assert_eq!(code(out), "0A000", "{ddl}");
        tx(&core, &mut s, &mut txn, "ROLLBACK").unwrap();

        assert_eq!(next(&core, &mut s, "sq"), 1, "{ddl}");
    }
}

// tracked: #3534
/// text の `||` は STRICT で、定数の `NULL` があれば採番しない（PostgreSQL 17.11 と同じ消費数）。
#[test]
fn constant_null_concat_does_not_consume() {
    let (core, _g, mut s) = setup("sql4587_temp_null_concat");
    for expr in [
        "NULL::text || nextval('sq')",
        "nextval('sq') || NULL::text",
        "('a' || NULL::text) || nextval('sq')",
        "nextval('sq') || ('a' || NULL::text)",
        "NULL::text || 'x' || nextval('sq')",
        "NULL::jsonb || to_jsonb(nextval('sq'))",
    ] {
        for from in ["", " FROM tt"] {
            let sql = format!("SELECT {expr}{from}");
            let SqlOutcome::Query(q) =
                auto(&core, &mut s, &sql).unwrap_or_else(|e| panic!("{e:?}"))
            else {
                panic!("expected a query result");
            };
            assert_eq!(q.rows.len(), if from.is_empty() { 1 } else { 3 }, "{sql}");
            for row in &q.rows {
                assert!(
                    matches!(row.cells[..], [Cell::Null]),
                    "{sql}: {:?}",
                    row.cells
                );
            }
        }
    }
    assert_eq!(next(&core, &mut s, "sq"), 1);
    // 配列の `||` は非 STRICT。受理するようになったら省略の条件を見直す。
    for (q, want) in [
        ("SELECT NULL::integer[] || nextval('sq')", "0A000"),
        ("SELECT NULL::integer[] || nextval('sq')::integer", "0A000"),
        (
            "SELECT NULL::integer[] || nextval('sq')::integer FROM tt",
            "0A000",
        ),
        ("SELECT NULL::text || ARRAY[nextval('sq')]", "42883"),
        ("SELECT NULL::text || ARRAY[nextval('sq')::text]", "0A000"),
        (
            "SELECT NULL::text || ARRAY[nextval('sq')::text] FROM tt",
            "0A000",
        ),
        ("SELECT NULL || ARRAY[nextval('sq')] FROM tt", "0A000"),
        // 型なしの `NULL` の `||` は `FROM` の有無にかかわらず受理しない（設計記録の「既知の差」）。
        ("SELECT NULL || nextval('sq')", "42703"),
        ("SELECT nextval('sq') || NULL", "42703"),
        ("SELECT NULL || nextval('sq') FROM tt", "0A000"),
    ] {
        assert_eq!(code(auto(&core, &mut s, q)), want, "{q}");
    }
    assert_eq!(next(&core, &mut s, "sq"), 2);
}

/// 単純形 `CASE` の比較値がすべて型付きの定数 `NULL` なら、一時表の走査でも被演算子を採番しない。
#[test]
fn constant_null_case_whens_do_not_consume_on_temp_table() {
    let (core, _g, mut s) = setup("sql4587_temp_null_when");
    for func in ["currval", "nextval"] {
        let sql = format!("SELECT CASE {func}('sq') WHEN NULL::integer THEN 1 ELSE 0 END FROM tt");
        assert_eq!(grid(auto(&core, &mut s, &sql)), vec![vec![0]; 3], "{sql}");
    }
    assert_eq!(next(&core, &mut s, "sq"), 1);
}

/// 採番を含む投影の式と、`FROM` なしの `WHERE` の `$n` は、下の形では Parse で拒否する。
#[test]
fn projection_parameter_is_rejected_before_binding() {
    let (core, _g, s) = setup("sql4587_temp_null_param");
    for q in [
        "SELECT $1::int + nextval('sq')",
        "SELECT $1::int + nextval('sq') FROM tt",
        "SELECT 1 WHERE $1::int = nextval('sq')",
        "SELECT 1 WHERE $1 = nextval('sq')",
        "SELECT 1 WHERE nextval('sq') = $1",
    ] {
        let err = core
            .parse_sql_prepared_with_declared_in_session(&s, q, &[])
            .map(|_| ())
            .expect_err("must reject");
        assert_eq!(err.wire_code(), "42601", "{q}");
    }
}

/// Issue #4586: `DISTINCT ON` は、表の走査では採番と併用できず、FROM なしと定数枝ではキーの採番を
/// 持てない。拒否は採番の前で、定数の `NULL` で呼ばれない採番の形でも同じ。一時表でも永続表でも
/// 同じで、PostgreSQL 17.11 は受理する（`0A000` は本実装の差）。
// tracked: #3534
// intentional: docs/design/select-distinct-on.md
#[test]
fn distinct_on_with_sequences_rejects_before_consuming() {
    let (core, _g, mut s) = setup("sql4586_temp_distinct_on_seq");
    run(&core, &mut s, "CREATE TABLE pt (a INTEGER)");
    run(&core, &mut s, "INSERT INTO pt (a) VALUES (3), (1), (2)");
    assert_eq!(next(&core, &mut s, "sq"), 1);
    let mut rejected = vec![
        "SELECT DISTINCT ON (1 + 1) 1 ORDER BY 1 + 1, nextval('sq') + NULL::int".to_string(),
        "SELECT DISTINCT ON (nextval('sq') + NULL::int) 1".to_string(),
        "SELECT DISTINCT ON (1) 1 ORDER BY 1, nextval('sq') + NULL::int".to_string(),
        "SELECT DISTINCT ON (NULLIF(NULL::int, nextval('sq'))) 1".to_string(),
        "SELECT DISTINCT ON (CASE NULL::int WHEN nextval('sq') THEN 1 END) 1".to_string(),
        "SELECT DISTINCT ON (nextval('sq') + NULL::int) 1 UNION ALL SELECT a FROM tt".to_string(),
        "SELECT DISTINCT ON (1) nextval('sq') + NULL::int UNION ALL SELECT a FROM tt".to_string(),
    ];
    for t in ["tt", "pt"] {
        rejected.extend([
            format!("SELECT DISTINCT ON (a) nextval('sq'), a FROM {t} ORDER BY a"),
            format!("SELECT DISTINCT ON (a) nextval('sq') + NULL::int, a FROM {t} ORDER BY a"),
            format!("SELECT DISTINCT ON (nextval('sq')) a FROM {t}"),
            format!("SELECT DISTINCT ON (nextval('sq') + NULL::int) a FROM {t}"),
            format!("SELECT DISTINCT ON (a) a FROM {t} ORDER BY a, nextval('sq') + NULL::int"),
        ]);
    }
    for sql in &rejected {
        assert_eq!(code(auto(&core, &mut s, sql)), "0A000", "{sql}");
    }
    assert_eq!(next(&core, &mut s, "sq"), 2);

    // 定数の `NULL` で呼ばれない項目の採番は、キーが定数なら受理して進めない。
    for sql in [
        "SELECT DISTINCT ON (1) nextval('sq') + NULL::int",
        "SELECT DISTINCT ON (1 + 1) nextval('sq') + NULL::int ORDER BY 1 + 1",
        "SELECT DISTINCT ON (nextval('sq') + NULL::int) nextval('sq') + NULL::int",
    ] {
        let SqlOutcome::Query(q) = auto(&core, &mut s, sql).unwrap_or_else(|e| panic!("{e:?}"))
        else {
            panic!("expected a query result");
        };
        assert_eq!(q.rows.len(), 1, "{sql}");
        assert_eq!(q.rows[0].cells, [Cell::Null], "{sql}");
    }
    assert_eq!(next(&core, &mut s, "sq"), 3);

    // 一時表の `DISTINCT ON`（採番なし）は、永続表と同じ結果と SQLSTATE。
    for t in ["tt", "pt"] {
        let sql = format!("SELECT DISTINCT ON (a) a FROM {t} ORDER BY a DESC");
        assert_eq!(
            grid(auto(&core, &mut s, &sql)),
            [[3], [2], [1]].map(|r| r.to_vec()),
            "{sql}"
        );
        for (sql, want) in [
            (
                format!("SELECT DISTINCT ON (a) nope FROM {t} ORDER BY a"),
                "42703",
            ),
            (
                format!("SELECT DISTINCT ON (a + 1) a FROM {t} ORDER BY a"),
                "42P10",
            ),
            (
                format!("SELECT DISTINCT ON (a) a FROM {t} WHERE nope = 1 ORDER BY a, a"),
                "42703",
            ),
        ] {
            assert_eq!(code(auto(&core, &mut s, &sql)), want, "{sql}");
        }
    }
}
