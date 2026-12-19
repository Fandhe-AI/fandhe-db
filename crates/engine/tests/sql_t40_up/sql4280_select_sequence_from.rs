//! `SELECT ... FROM` の投影位置の `nextval`・`currval`（SQL-40・SQL-80・TABLE-24・TABLE-27 のポインタ、
//! Issue #4280。設計記録: `docs/design/sequence-namespace-and-ledger.md`）の結合テスト。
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

fn query(out: Result<SqlOutcome, SqlSurfaceError>) -> engine::sql::exec::QueryResult {
    let SqlOutcome::Query(q) = out.unwrap_or_else(|e| panic!("{e:?}")) else {
        panic!("expected a query result");
    };
    q
}

/// 全セルを整数（`NULL` は `None`）として行ごとに読む。
fn grid(out: Result<SqlOutcome, SqlSurfaceError>) -> Vec<Vec<Option<i64>>> {
    query(out)
        .rows
        .iter()
        .map(|r| {
            r.cells
                .iter()
                .map(|c| match c {
                    Cell::SignedInteger(v) => Some(*v),
                    Cell::Integer(v) => Some(i64::try_from(*v).expect("fits")),
                    Cell::Null => None,
                    other => panic!("unexpected cell: {other:?}"),
                })
                .collect()
        })
        .collect()
}

fn names(out: Result<SqlOutcome, SqlSurfaceError>) -> Vec<String> {
    query(out)
        .columns
        .iter()
        .map(|c| match c {
            ColumnMeta::Computed { name, .. } | ColumnMeta::Scalar { name, .. } => name.clone(),
            other => panic!("unexpected column meta: {other:?}"),
        })
        .collect()
}

fn next(core: &EngineCore, s: &mut SessionState, seq: &str) -> i64 {
    grid(auto(core, s, &format!("SELECT nextval('{seq}')")))[0][0].expect("value")
}

fn setup(label: &str, rows: usize) -> (EngineCore, CleanupGuard, SessionState) {
    let (core, g) = new_core(label);
    let mut s = ddl_session();
    auto(&core, &mut s, "CREATE SEQUENCE sq START 1").unwrap();
    auto(&core, &mut s, "CREATE TABLE t (a INTEGER)").unwrap();
    for i in 1..=rows {
        auto(&core, &mut s, &format!("INSERT INTO t (a) VALUES ({i})")).unwrap();
    }
    (core, g, s)
}

fn some(v: &[i64]) -> Vec<Option<i64>> {
    v.iter().map(|x| Some(*x)).collect()
}

#[test]
fn nextval_per_output_row() {
    let (core, _g, mut s) = setup("sql4280_basic", 3);
    let out = auto(&core, &mut s, "SELECT nextval('sq') FROM t");
    assert_eq!(names(out.clone()), vec!["nextval"]);
    assert_eq!(grid(out), vec![some(&[1]), some(&[2]), some(&[3])]);
    assert_eq!(next(&core, &mut s, "sq"), 4);
}

#[test]
fn row_major_left_to_right_and_mixed_columns() {
    let (core, _g, mut s) = setup("sql4280_order", 3);
    let out = auto(
        &core,
        &mut s,
        "SELECT nextval('sq'), a, nextval('sq') FROM t",
    );
    assert_eq!(names(out.clone()), vec!["nextval", "a", "nextval"]);
    assert_eq!(
        grid(out),
        vec![
            vec![Some(1), Some(1), Some(2)],
            vec![Some(3), Some(2), Some(4)],
            vec![Some(5), Some(3), Some(6)],
        ]
    );
    // 採番した項目は同じ文の currval から見える（左から右）。
    let out = auto(
        &core,
        &mut s,
        "SELECT a, nextval('sq') AS n, currval('sq') FROM t",
    );
    assert_eq!(names(out.clone()), vec!["a", "n", "currval"]);
    assert_eq!(
        grid(out),
        vec![
            vec![Some(1), Some(7), Some(7)],
            vec![Some(2), Some(8), Some(8)],
            vec![Some(3), Some(9), Some(9)],
        ]
    );
}

#[test]
fn expressions_casts_and_increment() {
    let (core, _g, mut s) = setup("sql4280_expr", 2);
    auto(&core, &mut s, "CREATE SEQUENCE s5 START 10 INCREMENT 5").unwrap();
    let out = auto(
        &core,
        &mut s,
        "SELECT nextval('s5') + 1, nextval('s5')::text FROM t",
    );
    assert_eq!(names(out.clone()), vec!["?column?", "nextval"]);
    let q = query(out);
    assert_eq!(q.rows[0].cells[0], Cell::SignedInteger(11));
    assert_eq!(q.rows[0].cells[1], Cell::Text("15".to_string()));
    assert_eq!(q.rows[1].cells[0], Cell::SignedInteger(21));
    assert_eq!(q.rows[1].cells[1], Cell::Text("25".to_string()));
    assert_eq!(next(&core, &mut s, "s5"), 30);
    // 修飾名・NULL 引数。
    assert_eq!(
        grid(auto(&core, &mut s, "SELECT nextval('public.sq') FROM t")),
        vec![some(&[1]), some(&[2])]
    );
    assert_eq!(
        grid(auto(&core, &mut s, "SELECT nextval(NULL) FROM t")),
        vec![vec![None], vec![None]]
    );
    assert_eq!(next(&core, &mut s, "sq"), 3);
}

#[test]
fn where_filters_before_consuming() {
    let (core, _g, mut s) = setup("sql4280_where", 3);
    let out = auto(&core, &mut s, "SELECT nextval('sq'), a FROM t WHERE a = 2");
    assert_eq!(grid(out), vec![vec![Some(1), Some(2)]]);
    assert_eq!(next(&core, &mut s, "sq"), 2);
    let out = auto(&core, &mut s, "SELECT nextval('sq') FROM t WHERE a > 99");
    assert!(grid(out).is_empty());
    assert_eq!(next(&core, &mut s, "sq"), 3);
}

#[test]
fn zero_rows_consume_nothing_and_currval_succeeds() {
    let (core, _g, mut s) = setup("sql4280_zero", 0);
    assert!(grid(auto(&core, &mut s, "SELECT nextval('sq') FROM t")).is_empty());
    // 0 行なら currval は未定義でも評価されず成功する。
    assert!(grid(auto(&core, &mut s, "SELECT currval('sq') FROM t")).is_empty());
    assert_eq!(next(&core, &mut s, "sq"), 1);
}

#[test]
fn currval_first_rows_and_undefined() {
    let (core, _g, mut s) = setup("sql4280_currval", 2);
    assert_eq!(
        code(auto(
            &core,
            &mut s,
            "SELECT currval('sq'), nextval('sq') FROM t"
        )),
        "55000"
    );
    // 拒否は値を消費しない。
    assert_eq!(next(&core, &mut s, "sq"), 1);
    assert_eq!(
        grid(auto(
            &core,
            &mut s,
            "SELECT currval('sq'), nextval('sq') FROM t"
        )),
        vec![some(&[1, 2]), some(&[2, 3])]
    );
}

#[test]
fn limit_reached_mid_statement_keeps_consumed_values() {
    let (core, _g, mut s) = setup("sql4280_limit", 3);
    auto(&core, &mut s, "CREATE SEQUENCE lim MAXVALUE 2 START 1").unwrap();
    assert_eq!(
        code(auto(&core, &mut s, "SELECT nextval('lim') FROM t")),
        "2200H"
    );
    assert_eq!(
        grid(auto(&core, &mut s, "SELECT currval('lim')")),
        vec![some(&[2])]
    );
    assert_eq!(code(auto(&core, &mut s, "SELECT nextval('lim')")), "2200H");
}

#[test]
fn resolution_failures_precede_scan_and_consume_nothing() {
    let (core, _g, mut s) = setup("sql4280_resolve", 2);
    for (q, want) in [
        ("SELECT nextval('sq'), nextval('nope') FROM t", "42P01"),
        ("SELECT nextval('sq'), nextval('t') FROM t", "42809"),
        ("SELECT nextval('sq'), currval('nope') FROM t", "42P01"),
        (
            "SELECT nextval('sq'), nextval('pg_temp.sq') FROM t",
            "42P01",
        ),
    ] {
        assert_eq!(code(auto(&core, &mut s, q)), want, "{q}");
    }
    // 行が 0 件でも同じコード（fail-closed。PostgreSQL との既知の差は設計記録）。
    auto(&core, &mut s, "CREATE TABLE e (a INTEGER)").unwrap();
    assert_eq!(
        code(auto(&core, &mut s, "SELECT nextval('nope') FROM e")),
        "42P01"
    );
    assert_eq!(next(&core, &mut s, "sq"), 1);
}

#[test]
fn privilege_denied_precedes_scan_and_consumes_nothing() {
    let (core, _g) = new_core("sql4280_acl");
    let mut op = ddl_session();
    auto(&core, &mut op, "CREATE ROLE ra").unwrap();
    auto(&core, &mut op, "CREATE ROLE rb").unwrap();
    auto(&core, &mut op, "CREATE SEQUENCE sq START 1").unwrap();
    auto(&core, &mut op, "CREATE SEQUENCE sq2 START 1").unwrap();
    auto(&core, &mut op, "CREATE TABLE t (a INTEGER)").unwrap();
    auto(&core, &mut op, "INSERT INTO t (a) VALUES (1)").unwrap();
    let mut own = SessionState::default();
    own.bind_role_ids(1, 1);
    own.allow_ddl();
    auto(&core, &mut own, "GRANT USAGE ON SEQUENCE sq TO rb").unwrap();
    auto(&core, &mut own, "GRANT SELECT ON t TO rb").unwrap();
    let mut b = SessionState::default();
    assert!(b.bind_resolution_tenant("alice"));
    b.bind_role_ids(2, 2);
    for q in [
        "SELECT nextval('sq'), nextval('sq2') FROM t",
        "SELECT nextval('sq'), currval('sq2') FROM t",
        "SELECT nextval('nope'), nextval('sq2') FROM t",
    ] {
        let want = if q.contains("nope") { "42P01" } else { "42501" };
        assert_eq!(code(auto(&core, &mut b, q)), want, "{q}");
    }
    assert_eq!(next(&core, &mut b, "sq"), 1);
}

#[test]
fn explicit_transactions_keep_consumed_values() {
    let (core, _g, mut s) = setup("sql4280_txn", 2);
    let mut txn = core.new_session_transaction();
    tx(&core, &mut s, &mut txn, "BEGIN").unwrap();
    assert_eq!(
        grid(tx(&core, &mut s, &mut txn, "SELECT nextval('sq') FROM t")),
        vec![some(&[1]), some(&[2])]
    );
    tx(&core, &mut s, &mut txn, "COMMIT").unwrap();
    assert_eq!(next(&core, &mut s, "sq"), 3);

    tx(&core, &mut s, &mut txn, "BEGIN").unwrap();
    assert_eq!(
        grid(tx(&core, &mut s, &mut txn, "SELECT nextval('sq') FROM t")),
        vec![some(&[4]), some(&[5])]
    );
    tx(&core, &mut s, &mut txn, "ROLLBACK").unwrap();
    assert_eq!(next(&core, &mut s, "sq"), 6);

    tx(&core, &mut s, &mut txn, "BEGIN").unwrap();
    tx(&core, &mut s, &mut txn, "SAVEPOINT sp").unwrap();
    assert_eq!(
        grid(tx(&core, &mut s, &mut txn, "SELECT nextval('sq') FROM t")),
        vec![some(&[7]), some(&[8])]
    );
    tx(&core, &mut s, &mut txn, "ROLLBACK TO sp").unwrap();
    assert_eq!(
        grid(tx(&core, &mut s, &mut txn, "SELECT nextval('sq') FROM t")),
        vec![some(&[9]), some(&[10])]
    );
    tx(&core, &mut s, &mut txn, "COMMIT").unwrap();
    assert_eq!(next(&core, &mut s, "sq"), 11);
}

#[test]
fn uncommitted_rows_of_the_transaction_are_counted() {
    let (core, _g, mut s) = setup("sql4280_dirty", 1);
    let mut txn = core.new_session_transaction();
    tx(&core, &mut s, &mut txn, "BEGIN").unwrap();
    tx(&core, &mut s, &mut txn, "INSERT INTO t (a) VALUES (2), (3)").unwrap();
    assert_eq!(
        grid(tx(&core, &mut s, &mut txn, "SELECT nextval('sq') FROM t")),
        vec![some(&[1]), some(&[2]), some(&[3])]
    );
    tx(&core, &mut s, &mut txn, "COMMIT").unwrap();
    assert_eq!(next(&core, &mut s, "sq"), 4);
}

#[test]
fn read_only_transaction() {
    let (core, _g, mut s) = setup("sql4280_ro", 2);
    assert_eq!(next(&core, &mut s, "sq"), 1);
    let mut txn = core.new_session_transaction();
    tx(&core, &mut s, &mut txn, "BEGIN READ ONLY").unwrap();
    assert_eq!(
        grid(tx(&core, &mut s, &mut txn, "SELECT currval('sq') FROM t")),
        vec![some(&[1]), some(&[1])]
    );
    let e = tx(&core, &mut s, &mut txn, "SELECT nextval('sq') FROM t").expect_err("ro");
    assert_eq!(e.wire_code(), "25006");
    tx(&core, &mut s, &mut txn, "ROLLBACK").unwrap();
    assert_eq!(next(&core, &mut s, "sq"), 2);
}

/// 3 テナント: 定義は共通でも、消費は自テナントの可視行だけで決まり（系列も別）、他テナントの行の有無は
/// 応答を変えない。名前の不在は全テナントで同じ `42P01`。
#[test]
fn tenants_are_isolated() {
    let (core, _g) = new_core("sql4280_tenants");
    let mut def = ddl_session();
    auto_as(&core, "sys", &mut def, "CREATE SEQUENCE sq START 1").unwrap();
    auto_as(&core, "sys", &mut def, "CREATE TABLE t (a INTEGER)").unwrap();
    let rows = [("alice", 3usize), ("bob", 1), ("carol", 0)];
    let mut sessions = Vec::new();
    for (t, n) in rows {
        let mut s = SessionState::default();
        for i in 0..n {
            auto_as(&core, t, &mut s, &format!("INSERT INTO t (a) VALUES ({i})")).unwrap();
        }
        sessions.push(s);
    }
    for ((t, n), s) in rows.iter().zip(sessions.iter_mut()) {
        let got = grid(auto_as(&core, t, s, "SELECT nextval('sq') FROM t"));
        assert_eq!(got.len(), *n, "{t}");
        assert_eq!(
            got,
            (1..=i64::try_from(*n).unwrap())
                .map(|v| some(&[v]))
                .collect::<Vec<_>>(),
            "{t}"
        );
    }
    // 次の単独形は各テナントの消費数 + 1（系列は別）。
    for ((t, n), s) in rows.iter().zip(sessions.iter_mut()) {
        let v = grid(auto_as(&core, t, s, "SELECT nextval('sq')"))[0][0];
        assert_eq!(v, Some(i64::try_from(*n).unwrap() + 1), "{t}");
    }
    for ((t, _), s) in rows.iter().zip(sessions.iter_mut()) {
        assert_eq!(
            code(auto_as(&core, t, s, "SELECT nextval('nope') FROM t")),
            "42P01",
            "{t}"
        );
    }
}

/// 残る拒否（受け皿 #4363）。いずれも値を消費しない。
// tracked: #4363
#[test]
fn unsupported_combinations_are_rejected_without_consuming() {
    let (core, _g, mut s) = setup("sql4280_reject", 2);
    auto(&core, &mut s, "CREATE VIEW v AS SELECT a FROM t").unwrap();
    for q in [
        "SELECT a + nextval('sq') FROM t",
        "SELECT DISTINCT nextval('sq') FROM t",
        "SELECT max(a), nextval('sq') FROM t",
        "SELECT nextval('sq') FROM t GROUP BY a",
        "SELECT nextval('sq'), row_number() OVER () FROM t",
        "SELECT nextval('sq'), (SELECT 1) FROM t",
        "SELECT nextval('sq') FROM t x JOIN t y ON x.a = y.a",
        "SELECT nextval('sq') FROM t WHERE nextval('sq') > 0",
        "SELECT nextval('sq') FROM t FOR UPDATE",
        "SELECT nextval('sq') FROM t UNION SELECT 1",
        "EXPLAIN SELECT nextval('sq') FROM t",
        "INSERT INTO t (a) SELECT nextval('sq') FROM t",
        "CREATE TABLE c AS SELECT nextval('sq') AS n FROM t",
        "CREATE VIEW vv AS SELECT nextval('sq') AS n FROM t",
    ] {
        assert!(auto(&core, &mut s, q).is_err(), "{q}");
    }
    assert_eq!(next(&core, &mut s, "sq"), 1);
}

#[test]
fn simple_view_is_folded_and_accepted() {
    let (core, _g, mut s) = setup("sql4280_view", 2);
    auto(&core, &mut s, "CREATE VIEW v AS SELECT a FROM t").unwrap();
    assert_eq!(
        grid(auto(&core, &mut s, "SELECT nextval('sq'), a FROM v")),
        vec![vec![Some(1), Some(1)], vec![Some(2), Some(2)]]
    );
}

#[test]
fn extended_protocol_describe_and_execute() {
    let (core, _g, mut s) = setup("sql4280_ext", 2);
    let sql = "SELECT nextval('sq'), a FROM t";
    let prepared = core
        .parse_sql_prepared(sql)
        .unwrap_or_else(|e| panic!("{e:?}"));
    let cols = core
        .describe_prepared_in_session(&s, &prepared)
        .unwrap_or_else(|e| panic!("{e:?}"))
        .expect("columns");
    assert_eq!(cols.len(), 2);
    assert!(matches!(
        &cols[0],
        ColumnMeta::Computed {
            ty: Some(ColumnType::BigInt),
            ..
        }
    ));
    // Describe は値を消費しない。
    let parsed = core.bind_prepared(&prepared, &[]).unwrap();
    let out = core
        .execute_parsed_in_session(&ctx("alice"), &mut s, &parsed)
        .unwrap();
    assert_eq!(
        grid(Ok(out)),
        vec![vec![Some(1), Some(1)], vec![Some(2), Some(2)]]
    );
}

/// 非 VOLATILE 関数の本体は `FROM` つきの `nextval` を呼べず、値を消費しない。
#[test]
fn stable_function_body_cannot_consume() {
    let (core, _g, mut s) = setup("sql4280_stable", 2);
    auto(
        &core,
        &mut s,
        "CREATE FUNCTION f() RETURNS bigint LANGUAGE plpgsql STABLE AS $$ DECLARE x bigint; BEGIN SELECT nextval('sq') INTO x FROM t; RETURN x; END $$",
    )
    .unwrap();
    assert!(auto(&core, &mut s, "SELECT f()").is_err());
    assert_eq!(next(&core, &mut s, "sq"), 1);
}

/// 名前の `$n` 引数: Describe は値を消費せず、Bind 後の実行が値を払い出す。
#[test]
fn parameter_name_argument() {
    let (core, _g, mut s) = setup("sql4280_param", 2);
    let prepared = core
        .parse_sql_prepared("SELECT nextval($1), a FROM t")
        .unwrap_or_else(|e| panic!("{e:?}"));
    let cols = core
        .describe_prepared_in_session(&s, &prepared)
        .unwrap_or_else(|e| panic!("{e:?}"))
        .expect("columns");
    assert_eq!(cols.len(), 2);
    let parsed = core
        .bind_prepared(&prepared, &[Some(b"sq".to_vec())])
        .unwrap();
    let out = core.execute_parsed_in_session(&ctx("alice"), &mut s, &parsed);
    assert_eq!(grid(out), vec![some(&[1, 1]), some(&[2, 2])]);
    assert_eq!(next(&core, &mut s, "sq"), 3);
}

/// VOLATILE 関数の本体は `FROM` つきの `nextval` を呼べる。
#[test]
fn volatile_function_body_consumes() {
    let (core, _g, mut s) = setup("sql4280_volatile", 2);
    auto(
        &core,
        &mut s,
        "CREATE FUNCTION f() RETURNS bigint LANGUAGE plpgsql VOLATILE AS $$ DECLARE x bigint; BEGIN SELECT nextval('sq') INTO x FROM t; RETURN x; END $$",
    )
    .unwrap();
    assert_eq!(grid(auto(&core, &mut s, "SELECT f()")), vec![some(&[1])]);
    assert_eq!(next(&core, &mut s, "sq"), 3);
}

/// guarded DDL（POLICY）を積んだ Tx でも、採番付きの走査と `SELECT nextval(...)`（FROM なし）は write txn を読んで受理する
/// （Issue #4347）。採番は非トランザクションで、ROLLBACK の後も進んだ値が残る。
#[test]
fn guarded_ddl_transaction_accepts_sequence_scan() {
    let (core, _g, mut s) = setup("sql4280_guarded", 2);
    let mut txn = core.new_session_transaction();
    tx(&core, &mut s, &mut txn, "BEGIN").unwrap();
    tx(
        &core,
        &mut s,
        &mut txn,
        "CREATE POLICY t_sel ON t FOR SELECT USING (a > 0)",
    )
    .unwrap();
    assert_eq!(
        grid(tx(&core, &mut s, &mut txn, "SELECT nextval('sq') FROM t")),
        vec![vec![Some(1)], vec![Some(2)]]
    );
    assert_eq!(
        grid(tx(&core, &mut s, &mut txn, "SELECT nextval('sq')")),
        vec![vec![Some(3)]]
    );
    tx(&core, &mut s, &mut txn, "ROLLBACK").unwrap();
    assert_eq!(next(&core, &mut s, "sq"), 4);
}

/// 一時表に対する採番付き走査は Describe と Execute が同じ SQLSTATE で拒否する（残る拒否。受け皿 #3534）。
// tracked: #4363
#[test]
fn temp_table_sequence_scan_describe_matches_execute() {
    let (core, _g, mut s) = setup("sql4280_temp", 1);
    auto(&core, &mut s, "CREATE TEMP TABLE tt (a INTEGER)").unwrap();
    auto(&core, &mut s, "INSERT INTO tt (a) VALUES (1)").unwrap();
    let sql = "SELECT nextval('sq') FROM tt";
    let exec = code(auto(&core, &mut s, sql));
    let prepared = core
        .parse_sql_prepared_with_declared_in_session(&s, sql, &[])
        .unwrap_or_else(|e| panic!("{e:?}"));
    let desc = core
        .describe_prepared_in_session(&s, &prepared)
        .expect_err("describe must reject");
    assert_eq!(desc.wire_code(), exec);
    assert_eq!(next(&core, &mut s, "sq"), 1);
}

/// 組み替え前の LIMIT・OFFSET は採番前に範囲検証され、拒否は値を消費しない。
#[test]
fn invalid_limit_offset_is_rejected_before_consuming() {
    let (core, _g, mut s) = setup("sql4280_bad_limit_offset", 2);
    for sql in [
        "SELECT nextval('sq') FROM t LIMIT 0 OFFSET 1",
        "SELECT nextval('sq') FROM t LIMIT 1 OFFSET 10001",
        "SELECT nextval('sq') FROM t LIMIT 10001 OFFSET 1",
    ] {
        assert_eq!(code(auto(&core, &mut s, sql)), "22000", "{sql}");
    }
    assert_eq!(next(&core, &mut s, "sq"), 1);
}

/// 読み飛ばしを含む取得件数は利用者向けの LIMIT 範囲と分ける（`LIMIT 10000 OFFSET 1` は範囲内）。
#[test]
fn limit_at_the_cap_with_offset_is_accepted() {
    let (core, _g, mut s) = setup("sql4280_cap_offset", 2);
    let out = auto(
        &core,
        &mut s,
        "SELECT nextval('sq') FROM t LIMIT 10000 OFFSET 1",
    );
    assert_eq!(grid(out), vec![some(&[2])]);
}
