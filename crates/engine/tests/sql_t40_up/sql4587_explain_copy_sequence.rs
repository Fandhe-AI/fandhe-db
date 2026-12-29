//! `EXPLAIN`・`EXPLAIN ANALYZE`・`COPY (SELECT ...) TO STDOUT` の内側の採番つき単一表走査
//! （SQL-40・SQL-80・TABLE-24 のポインタ、Issue #4587。設計記録: `docs/design/sequence-namespace-and-ledger.md`）。
//!
//! 値・消費数は PostgreSQL 17 の実測（使い捨てコンテナ）の絶対値で固定する。

use engine::core::{CopyPlan, EngineCore};
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::exec::Cell;
use engine::sql::mode::SessionState;
use engine::sql::transaction::SessionTransaction;
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::temp_db;
use temp_db::{unique_db_path, CleanupGuard};

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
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

fn verdict(r: Result<SqlOutcome, SqlSurfaceError>) -> Option<&'static str> {
    r.err().map(|e| e.wire_code())
}

/// 結果の全セルを文字列にする（`EXPLAIN` の計画の行・`SELECT` の値の両方を読む）。
fn texts(out: Result<SqlOutcome, SqlSurfaceError>) -> Vec<String> {
    let q = match out.unwrap_or_else(|e| panic!("{e:?}")) {
        SqlOutcome::Query(q) | SqlOutcome::Explain(q) => q,
        other => panic!("unexpected outcome: {other:?}"),
    };
    q.rows
        .iter()
        .map(|r| {
            r.cells
                .iter()
                .map(|c| match c {
                    Cell::Text(v) => v.to_string(),
                    other => format!("{other:?}"),
                })
                .collect::<Vec<_>>()
                .join(",")
        })
        .collect()
}

fn next(core: &EngineCore, s: &mut SessionState, seq: &str) -> i64 {
    match auto(core, s, &format!("SELECT nextval('{seq}')")) {
        Ok(SqlOutcome::Query(q)) => match q.rows[0].cells[0] {
            Cell::SignedInteger(v) => v,
            ref other => panic!("unexpected cell: {other:?}"),
        },
        other => panic!("unexpected outcome: {other:?}"),
    }
}

/// 3,1,2 の順に挿入した表 `t`・空表 `e0`・SEQUENCE `sq` を持つ構成。
fn setup(label: &str) -> (EngineCore, CleanupGuard, SessionState) {
    let path = unique_db_path(label);
    let core = EngineCore::from_storage(
        Storage::open(&path).expect("open storage"),
        Box::new(CpuScalarProvider),
    )
    .with_write_lock_wait(std::time::Duration::from_millis(150));
    let mut s = SessionState::default();
    s.allow_ddl();
    for sql in [
        "CREATE SEQUENCE sq START 1",
        "CREATE TABLE t (a INTEGER)",
        "CREATE TABLE e0 (a INTEGER)",
        "INSERT INTO t (a) VALUES (3)",
        "INSERT INTO t (a) VALUES (1)",
        "INSERT INTO t (a) VALUES (2)",
    ] {
        auto(&core, &mut s, sql).unwrap();
    }
    (core, CleanupGuard(path), s)
}

/// 実行後の次の払い出し値（= 1 + 消費数）。この確認自体も 1 つ払い出す。
fn consumed(core: &EngineCore, s: &mut SessionState) -> i64 {
    next(core, s, "sq") - 1
}

const STATIC_FORMS: [&str; 3] = ["EXPLAIN", "EXPLAIN (FORMAT JSON)", "EXPLAIN (VERBOSE)"];

#[test]
fn static_explain_consumes_nothing_and_shows_the_same_scan() {
    let (core, _g, mut s) = setup("sql4587x_static");
    for prefix in STATIC_FORMS {
        for body in [
            "SELECT nextval('sq'), a FROM t",
            "SELECT nextval('sq') AS n, a FROM t ORDER BY n DESC LIMIT 1",
            "SELECT a + nextval('sq') FROM t",
        ] {
            texts(auto(&core, &mut s, &format!("{prefix} {body}")));
        }
    }
    assert_eq!(
        texts(auto(
            &core,
            &mut s,
            "EXPLAIN SELECT nextval('sq'), a FROM t"
        )),
        texts(auto(&core, &mut s, "EXPLAIN SELECT a FROM t")),
    );
    assert_eq!(consumed(&core, &mut s), 0);
}

#[test]
fn static_explain_does_not_wait_for_the_writer() {
    let (core, _g, mut s) = setup("sql4587x_writer");
    let mut other = SessionState::default();
    let mut txn = core.new_session_transaction();
    tx(&core, &mut other, &mut txn, "BEGIN").unwrap();
    tx(&core, &mut other, &mut txn, "INSERT INTO e0 (a) VALUES (1)").unwrap();
    for prefix in STATIC_FORMS {
        texts(auto(
            &core,
            &mut s,
            &format!("{prefix} SELECT nextval('sq') FROM t"),
        ));
    }
}

#[test]
fn explain_analyze_consumes_like_the_select() {
    for (body, rows, used) in [
        ("SELECT nextval('sq'), a FROM t", 3, 3),
        (
            "SELECT nextval('sq'), a FROM t ORDER BY a LIMIT 1 OFFSET 1",
            1,
            2,
        ),
        ("SELECT nextval('sq') FROM e0", 0, 0),
    ] {
        let (core, _g, mut s) = setup("sql4587x_analyze");
        let lines = texts(auto(&core, &mut s, &format!("EXPLAIN ANALYZE {body}")));
        let marker = format!("actual_rows: {rows}");
        assert!(
            lines.iter().any(|l| l.contains(&marker)),
            "{body}: {lines:?}"
        );
        assert_eq!(consumed(&core, &mut s), used, "{body}");
    }
}

#[test]
fn explain_checks_names_before_consuming() {
    let (core, _g, mut s) = setup("sql4587x_names");
    for prefix in ["EXPLAIN", "EXPLAIN ANALYZE"] {
        for (name, want) in [("nope", "42P01"), ("t", "42809")] {
            for table in ["t", "e0"] {
                let sql = format!("{prefix} SELECT nextval('{name}') FROM {table}");
                assert_eq!(code(auto(&core, &mut s, &sql)), want, "{sql}");
            }
        }
    }
    assert_eq!(consumed(&core, &mut s), 0);
}

#[test]
fn explain_in_a_transaction_does_not_rewind() {
    let (core, _g, mut s) = setup("sql4587x_rollback");
    let mut txn = core.new_session_transaction();
    tx(&core, &mut s, &mut txn, "BEGIN").unwrap();
    for sql in [
        "EXPLAIN SELECT nextval('sq') FROM t",
        "EXPLAIN ANALYZE SELECT nextval('sq') FROM t",
        "EXPLAIN (VERBOSE) SELECT nextval('sq') FROM t",
    ] {
        texts(tx(&core, &mut s, &mut txn, sql));
    }
    tx(&core, &mut s, &mut txn, "ROLLBACK").unwrap();
    assert_eq!(consumed(&core, &mut s), 3);
}

#[test]
fn read_only_transaction_allows_only_non_consuming_explain() {
    let (core, _g, mut s) = setup("sql4587x_readonly");
    for (sql, want) in [
        ("EXPLAIN SELECT nextval('sq') FROM t", None),
        ("EXPLAIN ANALYZE SELECT nextval('sq') FROM e0", None),
        ("EXPLAIN ANALYZE SELECT nextval('sq') FROM t", Some("25006")),
    ] {
        let mut txn = core.new_session_transaction();
        tx(&core, &mut s, &mut txn, "BEGIN READ ONLY").unwrap();
        assert_eq!(verdict(tx(&core, &mut s, &mut txn, sql)), want, "{sql}");
    }
    assert_eq!(consumed(&core, &mut s), 0);
}

/// DDL を積んだ Tx の可否は、包まない採番つき走査と同じ。
#[test]
fn explain_after_ddl_matches_the_bare_scan() {
    const BARE: &str = "SELECT nextval('sq') FROM t";
    let mut rejected = 0;
    let mut accepted = 0;
    for ddl in [
        "CREATE TABLE u (a INTEGER)",
        "ALTER TABLE e0 ADD COLUMN b INTEGER",
        "DROP TABLE e0",
        "CREATE SCHEMA q",
        "DROP SEQUENCE other",
        "CREATE ROLE r9",
        "GRANT USAGE ON SEQUENCE sq TO rb",
        "GRANT SELECT ON t TO rb",
        "CREATE VIEW v AS SELECT a FROM t",
    ] {
        let run = |sql: &str| {
            let (core, _g, mut s) = setup("sql4587x_ddl");
            auto(&core, &mut s, "CREATE SEQUENCE other").unwrap();
            auto(&core, &mut s, "CREATE ROLE ra").unwrap();
            auto(&core, &mut s, "CREATE ROLE rb").unwrap();
            // 所有者（ロール 1 = `ra`）として DDL と後続文を実行する。
            s.bind_role_ids(1, 1);
            let mut txn = core.new_session_transaction();
            tx(&core, &mut s, &mut txn, "BEGIN").unwrap();
            tx(&core, &mut s, &mut txn, ddl).unwrap_or_else(|e| panic!("{ddl}: {e:?}"));
            let got = verdict(tx(&core, &mut s, &mut txn, sql));
            drop(txn);
            let mut plain = SessionState::default();
            let used = consumed(&core, &mut plain);
            (got, used)
        };
        let (bare, _) = run(BARE);
        match bare {
            None => accepted += 1,
            Some(_) => rejected += 1,
        }
        for prefix in ["EXPLAIN", "EXPLAIN ANALYZE", "EXPLAIN (VERBOSE)"] {
            let (got, used) = run(&format!("{prefix} {BARE}"));
            assert_eq!(got, bare, "{ddl}: {prefix}");
            let want = i64::from(bare.is_none() && prefix == "EXPLAIN ANALYZE") * 3;
            assert_eq!(used, want, "{ddl}: {prefix}");
        }
    }
    assert!(accepted > 0 && rejected > 0, "{accepted} {rejected}");
}

/// USAGE の無いロール・列権限の無い列は `42501` で何も消費しない。
#[test]
fn explain_requires_the_same_privileges() {
    let (core, _g, mut op) = setup("sql4587x_acl");
    for sql in [
        "CREATE ROLE ra",
        "CREATE ROLE rb",
        "CREATE TABLE p (a INTEGER, secret INTEGER)",
        "INSERT INTO p (a, secret) VALUES (1, 2)",
    ] {
        auto(&core, &mut op, sql).unwrap();
    }
    let mut owner = SessionState::default();
    owner.bind_role_ids(1, 1);
    owner.allow_ddl();
    auto(&core, &mut owner, "GRANT SELECT (a) ON p TO rb").unwrap();
    let mut b = SessionState::default();
    assert!(b.bind_resolution_tenant("alice"));
    b.bind_role_ids(2, 2);
    for prefix in ["EXPLAIN", "EXPLAIN ANALYZE"] {
        let sql = format!("{prefix} SELECT nextval('sq'), a FROM p");
        assert_eq!(code(auto(&core, &mut b, &sql)), "42501", "{sql}");
    }
    auto(&core, &mut owner, "GRANT USAGE ON SEQUENCE sq TO rb").unwrap();
    for prefix in ["EXPLAIN", "EXPLAIN ANALYZE"] {
        let sql = format!("{prefix} SELECT secret + nextval('sq') FROM p");
        assert_eq!(code(auto(&core, &mut b, &sql)), "42501", "{sql}");
    }
    assert_eq!(consumed(&core, &mut op), 0);
}

#[test]
fn explain_resolves_schema_names_like_the_select() {
    let (core, _g, mut s) = setup("sql4587x_schema");
    for sql in [
        "CREATE SCHEMA q",
        "CREATE TABLE q.u (a INTEGER)",
        "INSERT INTO q.u (a) VALUES (1)",
        "CREATE SEQUENCE q.s",
    ] {
        auto(&core, &mut s, sql).unwrap();
    }
    texts(auto(
        &core,
        &mut s,
        "EXPLAIN SELECT nextval('q.s') FROM q.u",
    ));
    auto(&core, &mut s, "SET search_path = q").unwrap();
    texts(auto(&core, &mut s, "EXPLAIN SELECT nextval('s') FROM u"));
    texts(auto(
        &core,
        &mut s,
        "EXPLAIN ANALYZE SELECT nextval('s') FROM u",
    ));
    assert_eq!(next(&core, &mut s, "s"), 2);
}

#[test]
fn explain_analyze_counts_only_the_tenants_visible_rows() {
    let (core, _g, mut s) = setup("sql4587x_tenants");
    // 各テナントは自分の表領域の行だけを見る（`setup` は alice の 3 行）。
    auto_as(&core, "bob", &mut s, "INSERT INTO t (a) VALUES (9)").unwrap();
    for (tenant, rows) in [("alice", 3), ("bob", 1), ("carol", 0)] {
        let lines = texts(auto_as(
            &core,
            tenant,
            &mut s,
            "EXPLAIN ANALYZE SELECT nextval('sq'), a FROM t",
        ));
        let marker = format!("actual_rows: {rows}");
        assert!(
            lines.iter().any(|l| l.contains(&marker)),
            "{tenant}: {lines:?}"
        );
    }
}

/// 受理していない形と、包んだときの SQLSTATE（`42601` は構文段の拒否）。
const UNSUPPORTED_FORMS: [(&str, &str); 5] = [
    (
        "SELECT nextval('sq') FROM t x JOIN t y ON x.a = y.a",
        "42601",
    ),
    ("SELECT DISTINCT nextval('sq') FROM t", "42601"),
    (
        "SELECT nextval('sq') FROM t WHERE nextval('sq') > 0",
        "0A000",
    ),
    ("SELECT nextval('sq'), count(*) FROM t", "0A000"),
    ("SELECT nextval('sq')", "42601"),
];

/// 受理していない形は `EXPLAIN` で包んでも拒否で、何も消費しない。
// tracked: #3534
#[test]
fn unsupported_forms_stay_rejected_inside_explain() {
    let (core, _g, mut s) = setup("sql4587x_unsupported");
    let mut got = Vec::new();
    let mut want = Vec::new();
    for (body, expected) in UNSUPPORTED_FORMS {
        for prefix in ["EXPLAIN", "EXPLAIN ANALYZE"] {
            let sql = format!("{prefix} {body}");
            got.push((sql.clone(), verdict(auto(&core, &mut s, &sql))));
            want.push((sql, Some(expected)));
        }
    }
    assert_eq!(got, want);
    // `INSERT ... SELECT` の内側は、`EXPLAIN` でも受理しない。
    for prefix in ["EXPLAIN", "EXPLAIN (FORMAT JSON)", "EXPLAIN ANALYZE"] {
        let sql = format!("{prefix} INSERT INTO e0 (a) SELECT nextval('sq') FROM t");
        assert_eq!(code(auto(&core, &mut s, &sql)), "0A000", "{sql}");
    }
    assert_eq!(consumed(&core, &mut s), 0);
}

/// `COPY` の結果の行（整数セルは `NULL` を `None` にする）。
fn copy_rows(plan: Result<CopyPlan, SqlSurfaceError>) -> Vec<Vec<Option<i64>>> {
    let CopyPlan::To(_, result, _) = plan.unwrap_or_else(|e| panic!("{e:?}")) else {
        panic!("expected COPY TO");
    };
    result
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

fn copy(
    core: &EngineCore,
    s: &SessionState,
    body: &str,
) -> Result<Vec<Vec<Option<i64>>>, &'static str> {
    let sql = format!("COPY ({body}) TO STDOUT");
    match core.begin_copy(&ctx("alice"), s, &sql) {
        Ok(plan) => Ok(copy_rows(Ok(plan))),
        Err(e) => Err(e.wire_code()),
    }
}

fn pairs(v: &[(i64, i64)]) -> Vec<Vec<Option<i64>>> {
    v.iter().map(|(a, b)| vec![Some(*a), Some(*b)]).collect()
}

#[test]
fn copy_numbers_like_the_select() {
    for (body, want, used) in [
        (
            "SELECT nextval('sq'), a FROM t",
            pairs(&[(1, 3), (2, 1), (3, 2)]),
            3,
        ),
        (
            "SELECT a + nextval('sq') AS x FROM t ORDER BY a",
            vec![vec![Some(2)], vec![Some(4)], vec![Some(6)]],
            3,
        ),
        (
            "SELECT nextval('sq') AS n, a FROM t ORDER BY n DESC LIMIT 1",
            pairs(&[(3, 2)]),
            3,
        ),
        ("SELECT nextval('sq') FROM e0", vec![], 0),
    ] {
        let (core, _g, mut s) = setup("sql4587x_copy");
        assert_eq!(copy(&core, &s, body), Ok(want), "{body}");
        assert_eq!(consumed(&core, &mut s), used, "{body}");
    }
}

#[test]
fn copy_reads_the_current_value_and_keeps_it_for_the_session() {
    let (core, _g, mut s) = setup("sql4587x_copy_currval");
    copy(&core, &s, "SELECT nextval('sq') FROM t").unwrap();
    let current = texts(auto(&core, &mut s, "SELECT currval('sq')"));
    assert_eq!(current, vec!["SignedInteger(3)".to_string()]);
    let got = copy(&core, &s, "SELECT currval('sq'), a FROM t");
    assert_eq!(got, Ok(pairs(&[(3, 3), (3, 1), (3, 2)])));
    assert_eq!(consumed(&core, &mut s), 3);
}

#[test]
fn copy_failures_return_no_rows() {
    let (core, _g, mut s) = setup("sql4587x_copy_fail");
    // 先頭行で失敗する。払い出した 1 件は戻らない。
    assert_eq!(
        copy(&core, &s, "SELECT nextval('sq') + 1 / (a - 3) FROM t"),
        Err("22012")
    );
    assert_eq!(consumed(&core, &mut s), 1);
    for (body, want) in [
        ("SELECT nextval('nope') FROM t", "42P01"),
        ("SELECT nextval('nope') FROM e0", "42P01"),
        ("SELECT nextval('t') FROM t", "42809"),
    ] {
        assert_eq!(copy(&core, &s, body), Err(want), "{body}");
    }
}

/// 出力できない型の列を含む形は、採番の前に `0A000`。
// intentional: docs/design/wire-copy-protocol.md
#[test]
fn copy_rejects_unsupported_column_types_before_numbering() {
    let (core, _g, mut s) = setup("sql4587x_copy_halfvec");
    auto(&core, &mut s, "CREATE TABLE h (v HALFVEC(2))").unwrap();
    auto(&core, &mut s, "INSERT INTO h (v) VALUES ('[1,2]')").unwrap();
    assert_eq!(
        copy(&core, &s, "SELECT nextval('sq'), v FROM h"),
        Err("0A000")
    );
    assert_eq!(consumed(&core, &mut s), 0);
}

#[test]
fn copy_in_a_transaction_does_not_rewind_and_honors_read_only() {
    let (core, _g, mut s) = setup("sql4587x_copy_txn");
    let mut txn = core.new_session_transaction();
    tx(&core, &mut s, &mut txn, "BEGIN").unwrap();
    let sql = "COPY (SELECT nextval('sq'), a FROM t) TO STDOUT";
    let got = copy_rows(core.begin_copy_in_txn(&ctx("alice"), &s, &mut txn, sql));
    assert_eq!(got, pairs(&[(1, 3), (2, 1), (3, 2)]));
    tx(&core, &mut s, &mut txn, "ROLLBACK").unwrap();
    assert_eq!(consumed(&core, &mut s), 3);

    for (table, want) in [("t", Some("25006")), ("e0", None)] {
        let mut txn = core.new_session_transaction();
        tx(&core, &mut s, &mut txn, "BEGIN READ ONLY").unwrap();
        let sql = format!("COPY (SELECT nextval('sq') FROM {table}) TO STDOUT");
        let got = core
            .begin_copy_in_txn(&ctx("alice"), &s, &mut txn, &sql)
            .err()
            .map(|e| e.wire_code());
        assert_eq!(got, want, "{table}");
    }
    // 直前の確認の 1 件を足して、次の払い出しは 5。
    assert_eq!(next(&core, &mut s, "sq"), 5);
}

/// DDL を積んだ Tx の可否は、包まない採番つき走査と同じ。
#[test]
fn copy_after_ddl_matches_the_bare_scan() {
    for ddl in [
        "CREATE TABLE u (a INTEGER)",
        "DROP TABLE e0",
        "CREATE SCHEMA q",
        "DROP SEQUENCE other",
        "CREATE ROLE r9",
    ] {
        let run = |as_copy: bool| {
            let (core, _g, mut s) = setup("sql4587x_copy_ddl");
            auto(&core, &mut s, "CREATE SEQUENCE other").unwrap();
            let mut txn = core.new_session_transaction();
            tx(&core, &mut s, &mut txn, "BEGIN").unwrap();
            tx(&core, &mut s, &mut txn, ddl).unwrap();
            let body = "SELECT nextval('sq') FROM t";
            if as_copy {
                core.begin_copy_in_txn(
                    &ctx("alice"),
                    &s,
                    &mut txn,
                    &format!("COPY ({body}) TO STDOUT"),
                )
                .err()
                .map(|e| e.wire_code())
            } else {
                verdict(tx(&core, &mut s, &mut txn, body))
            }
        };
        assert_eq!(run(true), run(false), "{ddl}");
    }
}

#[test]
fn copy_requires_the_same_privileges_and_numbers_only_visible_rows() {
    let (core, _g, mut s) = setup("sql4587x_copy_acl");
    for sql in ["CREATE ROLE ra", "CREATE ROLE rb"] {
        auto(&core, &mut s, sql).unwrap();
    }
    let mut owner = SessionState::default();
    owner.bind_role_ids(1, 1);
    owner.allow_ddl();
    auto(&core, &mut owner, "GRANT SELECT ON t TO rb").unwrap();
    let mut b = SessionState::default();
    assert!(b.bind_resolution_tenant("alice"));
    b.bind_role_ids(2, 2);
    assert_eq!(copy(&core, &b, "SELECT nextval('sq') FROM t"), Err("42501"));
    // USAGE と一部の列の付与だけでは、付与の無い列を読めない。
    for sql in [
        "CREATE TABLE p (a INTEGER, secret INTEGER)",
        "INSERT INTO p (a, secret) VALUES (1, 2)",
    ] {
        auto(&core, &mut s, sql).unwrap();
    }
    for sql in [
        "GRANT SELECT (a) ON p TO rb",
        "GRANT USAGE ON SEQUENCE sq TO rb",
    ] {
        auto(&core, &mut owner, sql).unwrap();
    }
    assert_eq!(
        copy(&core, &b, "SELECT secret + nextval('sq') FROM p"),
        Err("42501")
    );
    assert_eq!(consumed(&core, &mut s), 0);

    // 値はテナントごとで、可視行の数だけ消費する。
    auto_as(&core, "bob", &mut s, "INSERT INTO t (a) VALUES (9)").unwrap();
    for (tenant, sql_rows) in [("bob", vec![(1, 9)]), ("carol", vec![])] {
        let got = copy_rows(core.begin_copy(
            &ctx(tenant),
            &s,
            "COPY (SELECT nextval('sq'), a FROM t) TO STDOUT",
        ));
        assert_eq!(got, pairs(&sql_rows), "{tenant}");
    }
}

fn copy_in_txn_code<'a>(
    core: &'a EngineCore,
    s: &SessionState,
    txn: &mut SessionTransaction<'a>,
    body: &str,
) -> Option<&'static str> {
    core.begin_copy_in_txn(&ctx("alice"), s, txn, &format!("COPY ({body}) TO STDOUT"))
        .err()
        .map(|e| e.wire_code())
}

/// 関数 EXECUTE を持たない主体は、`COPY` で包んでも素の `SELECT` と同じく採番の前に `42501`。
/// 自動コミット・明示 Tx・同じ Tx の `REVOKE EXECUTE` の後で確かめる。
#[test]
fn copy_requires_function_execute_before_numbering() {
    let (core, _g, mut s) = setup("sql4587x_copy_fn_acl");
    for sql in ["CREATE ROLE ra", "CREATE ROLE rb"] {
        auto(&core, &mut s, sql).unwrap();
    }
    let mut owner = SessionState::default();
    owner.bind_role_ids(1, 1);
    owner.allow_ddl();
    for sql in [
        "CREATE FUNCTION g(x) AS x + 1",
        "GRANT SELECT ON t TO rb",
        "GRANT USAGE ON SEQUENCE sq TO rb",
    ] {
        auto(&core, &mut owner, sql).unwrap();
    }
    let member = || {
        let mut b = SessionState::default();
        assert!(b.bind_resolution_tenant("alice"));
        b.bind_role_ids(2, 2);
        core.load_session_udfs(&ctx("alice"), &mut b).unwrap();
        b
    };
    let bodies = [
        "SELECT nextval('sq'), g(a) FROM t",
        "SELECT g(a) + nextval('sq') FROM t",
        "SELECT g(a) FROM t",
    ];
    // 同じ Tx の `REVOKE EXECUTE` の後は、確定済みの権限が残っていても拒否する。
    for body in bodies {
        let b = member();
        let mut txn = core.new_session_transaction();
        tx(&core, &mut owner, &mut txn, "BEGIN").unwrap();
        tx(
            &core,
            &mut owner,
            &mut txn,
            "REVOKE EXECUTE ON FUNCTION g FROM PUBLIC",
        )
        .unwrap();
        assert_eq!(
            copy_in_txn_code(&core, &b, &mut txn, body),
            Some("42501"),
            "{body}"
        );
    }

    auto(
        &core,
        &mut owner,
        "REVOKE EXECUTE ON FUNCTION g FROM PUBLIC",
    )
    .unwrap();
    for body in bodies {
        let mut b = member();
        assert_eq!(verdict(auto(&core, &mut b, body)), Some("42501"), "{body}");
        assert_eq!(copy(&core, &b, body), Err("42501"), "{body}");
        let mut txn = core.new_session_transaction();
        tx(&core, &mut b, &mut txn, "BEGIN").unwrap();
        assert_eq!(
            copy_in_txn_code(&core, &b, &mut txn, body),
            Some("42501"),
            "{body}"
        );
    }
    assert_eq!(consumed(&core, &mut s), 0);
}

/// バイナリ形式の出力可否を宣言していない呼び出し元には、値を消費する前に `0A000`（fail-closed）。
// intentional: docs/design/wire-copy-protocol.md
#[test]
fn copy_binary_without_declared_support_is_rejected_before_numbering() {
    let (core, _g, mut s) = setup("sql4587x_copy_binary");
    let code = core
        .begin_copy(
            &ctx("alice"),
            &s,
            "COPY (SELECT nextval('sq') FROM t) TO STDOUT (FORMAT binary)",
        )
        .err()
        .map(|e| e.wire_code());
    assert_eq!(code, Some("0A000"));
    assert_eq!(consumed(&core, &mut s), 0);
}

/// 受理していない形は `COPY` で包んでも拒否で、何も消費しない。
// tracked: #3534
#[test]
fn unsupported_forms_stay_rejected_inside_copy() {
    let (core, _g, mut s) = setup("sql4587x_copy_unsupported");
    let got: Vec<_> = UNSUPPORTED_FORMS
        .iter()
        .map(|(body, _)| (*body, copy(&core, &s, body).err()))
        .collect();
    let want: Vec<_> = UNSUPPORTED_FORMS
        .iter()
        .map(|(body, code)| (*body, Some(*code)))
        .collect();
    assert_eq!(got, want);
    assert_eq!(consumed(&core, &mut s), 0);
}

/// 引用付きの `"null"` という名前の列を採番項目の式で参照する形は、採番を黙って省かず拒否する。
// tracked: #3534
#[test]
fn column_named_null_is_rejected_instead_of_skipping_the_call() {
    let (core, _g, mut s) = setup("sql4587x_quoted_null");
    auto(&core, &mut s, "CREATE TABLE q (\"null\" INTEGER)").unwrap();
    auto(&core, &mut s, "INSERT INTO q (\"null\") VALUES (5)").unwrap();
    for sql in [
        "SELECT \"null\" + nextval('sq') FROM q",
        "SELECT nextval('sq') + \"null\" FROM q",
    ] {
        assert_eq!(code(auto(&core, &mut s, sql)), "0A000", "{sql}");
    }
    assert_eq!(consumed(&core, &mut s), 0);
}

/// 自テナントの SCHEMA へ解決する名前でも、`COPY` は素の `SELECT` と同じ解決で採番する（自動コミットと、
/// 明示 Tx の最初の書き込み文）。
#[test]
fn copy_resolves_search_path_like_the_select() {
    let (core, _g, mut s) = setup("sql4587x_copy_schema");
    for sql in [
        "CREATE SCHEMA q",
        "CREATE TABLE q.u (a INTEGER)",
        "INSERT INTO q.u (a) VALUES (1)",
        "CREATE SEQUENCE q.s",
        "SET search_path = q",
    ] {
        auto(&core, &mut s, sql).unwrap();
    }
    let sql = "COPY (SELECT nextval('s'), a FROM u) TO STDOUT";
    let got = copy_rows(core.begin_copy(&ctx("alice"), &s, sql));
    assert_eq!(got, pairs(&[(1, 1)]));
    let mut txn = core.new_session_transaction();
    tx(&core, &mut s, &mut txn, "BEGIN").unwrap();
    let got = copy_rows(core.begin_copy_in_txn(&ctx("alice"), &s, &mut txn, sql));
    assert_eq!(got, pairs(&[(2, 1)]));
    tx(&core, &mut s, &mut txn, "COMMIT").unwrap();
    assert_eq!(next(&core, &mut s, "s"), 3);
}

/// ビューが公開しない列は、`EXPLAIN`・`COPY` の内側でも読めない。
#[test]
fn view_hidden_columns_stay_hidden_inside_explain_and_copy() {
    let (core, _g, mut s) = setup("sql4587x_view");
    for sql in [
        "CREATE TABLE p (a INTEGER, secret INTEGER)",
        "INSERT INTO p (a, secret) VALUES (1, 2)",
        "CREATE VIEW pv AS SELECT a FROM p",
    ] {
        auto(&core, &mut s, sql).unwrap();
    }
    let body = "SELECT secret + nextval('sq') FROM pv";
    for prefix in ["EXPLAIN", "EXPLAIN ANALYZE"] {
        let sql = format!("{prefix} {body}");
        assert_eq!(code(auto(&core, &mut s, &sql)), "42703", "{sql}");
    }
    assert_eq!(copy(&core, &s, body), Err("42703"));
    assert_eq!(consumed(&core, &mut s), 0);
}

/// DDL を積んだ Tx の拡張クエリは、包んだ形の Describe と Execute が同じ可否になる。
// tracked: #3533
#[test]
fn describe_after_ddl_matches_execute() {
    for ddl in [
        "CREATE TABLE u (a INTEGER)",
        "DROP SEQUENCE other",
        "CREATE ROLE r9",
    ] {
        for prefix in ["EXPLAIN", "EXPLAIN ANALYZE"] {
            let (core, _g, mut s) = setup("sql4587x_describe");
            auto(&core, &mut s, "CREATE SEQUENCE other").unwrap();
            let sql = format!("{prefix} SELECT nextval('sq') FROM t");
            let parsed = core.parse_sql(&sql).unwrap();
            let mut txn = core.new_session_transaction();
            tx(&core, &mut s, &mut txn, "BEGIN").unwrap();
            tx(&core, &mut s, &mut txn, ddl).unwrap();
            let described = core
                .describe_parsed_in_txn(&s, &txn, &parsed)
                .err()
                .map(|e| e.wire_code());
            if txn.status() != engine::sql::transaction::TransactionStatus::InTransaction {
                assert_eq!(described, Some("0A000"), "{ddl}: {sql}");
                continue;
            }
            assert_eq!(
                described,
                verdict(tx(&core, &mut s, &mut txn, &sql)),
                "{ddl}: {sql}"
            );
        }
    }
}

/// `current_schema()` を投影・採番項目の式・`WHERE`・並べ替えに置いた採番つきの形（列を持たない結果は
/// 素の `SELECT` で受理されることが前提）。消費数はいずれも 3。
const SCHEMA_FN_BODIES: [&str; 7] = [
    "SELECT current_schema(), nextval('sq') FROM t",
    "SELECT nextval('sq') FROM t WHERE current_schema() = 'public'",
    "SELECT nextval('sq') + length(current_schema()) FROM t",
    "SELECT nextval('sq') AS n, current_schema() AS s FROM t ORDER BY n DESC",
    "SELECT nextval('sq') + length(current_schema()) AS n FROM t ORDER BY n",
    "SELECT nextval('sq') AS n FROM t WHERE current_schema() = 'public' ORDER BY n",
    "SELECT nextval('sq') FROM t WHERE current_schema() = 'public' ORDER BY a",
];

#[test]
fn current_schema_works_on_every_route_like_the_select() {
    let (core, _g, mut s) = setup("sql4587x_schema_fn");
    s.set_copy_binary_support(|_| true);
    let mut failures = Vec::new();
    for body in SCHEMA_FN_BODIES {
        // 静的な `EXPLAIN` を先頭に置き、明示 Tx の writer を取る前（`BEGIN` 時点）の経路も通す。
        let mut sqls: Vec<String> = STATIC_FORMS
            .iter()
            .chain(["", "EXPLAIN ANALYZE "].iter())
            .map(|p| format!("{} {body}", p.trim()).trim().to_string())
            .collect();
        sqls.push(format!("{body} FOR UPDATE"));
        for explicit in [false, true] {
            let mut txn = core.new_session_transaction();
            if explicit {
                tx(&core, &mut s, &mut txn, "BEGIN").unwrap();
            }
            for sql in &sqls {
                // 拡張クエリが使う入口（Parse した準備文の Describe）も、実行の前の時点で通す。
                let prepared = core.parse_sql_prepared(sql).and_then(|p| {
                    if explicit {
                        core.describe_prepared_in_txn(&s, &txn, &p)
                    } else {
                        core.describe_prepared_in_session(&s, &p)
                    }
                });
                if let Err(e) = prepared {
                    failures.push(format!("prepared {explicit} {sql}: {}", e.wire_code()));
                }
                let got = if explicit {
                    tx(&core, &mut s, &mut txn, sql)
                } else {
                    auto(&core, &mut s, sql)
                };
                if let Err(e) = got {
                    failures.push(format!("{explicit} {sql}: {}", e.wire_code()));
                    if explicit {
                        tx(&core, &mut s, &mut txn, "ROLLBACK").unwrap();
                        tx(&core, &mut s, &mut txn, "BEGIN").unwrap();
                    }
                }
                let parsed = core.parse_sql(sql).unwrap();
                let described = if explicit {
                    core.describe_parsed_in_txn(&s, &txn, &parsed)
                } else {
                    core.describe_parsed_in_session(&s, &parsed)
                };
                if let Err(e) = described {
                    failures.push(format!("describe {explicit} {sql}: {}", e.wire_code()));
                }
            }
            for format in ["text", "csv", "binary"] {
                let sql = format!("COPY ({body}) TO STDOUT (FORMAT {format})");
                let got = if explicit {
                    core.begin_copy_in_txn(&ctx("alice"), &s, &mut txn, &sql)
                } else {
                    core.begin_copy(&ctx("alice"), &s, &sql)
                };
                if let Err(e) = got {
                    failures.push(format!("{explicit} {sql}: {}", e.wire_code()));
                    if explicit {
                        tx(&core, &mut s, &mut txn, "ROLLBACK").unwrap();
                        tx(&core, &mut s, &mut txn, "BEGIN").unwrap();
                    }
                }
            }
            if explicit {
                tx(&core, &mut s, &mut txn, "ROLLBACK").unwrap();
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// `SKIP LOCKED` で writer を取れない経路も、`current_schema()` を含む採番つきの形を受理して消費しない。
#[test]
fn current_schema_with_skip_locked_returns_empty_without_numbering() {
    let (core, _g, mut s) = setup("sql4587x_schema_fn_skip");
    let mut other = SessionState::default();
    let mut holder = core.new_session_transaction();
    tx(&core, &mut other, &mut holder, "BEGIN").unwrap();
    tx(
        &core,
        &mut other,
        &mut holder,
        "INSERT INTO e0 (a) VALUES (1)",
    )
    .unwrap();
    let mut failures = Vec::new();
    for body in SCHEMA_FN_BODIES {
        let sql = format!("{body} FOR UPDATE SKIP LOCKED");
        match auto(&core, &mut s, &sql) {
            Ok(SqlOutcome::Query(q)) if q.rows.is_empty() => {}
            other => failures.push(format!("{sql}: {:?}", verdict(other))),
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    tx(&core, &mut other, &mut holder, "ROLLBACK").unwrap();
    assert_eq!(consumed(&core, &mut s), 0);
}

/// `COPY` は、解決した `current_schema()` の値と消費数が素の `SELECT` と一致する（自テナントの SCHEMA へ
/// `search_path` を向けた場合。自動コミット・明示 Tx・DDL を積んだ Tx）。
#[test]
fn copy_reports_the_same_current_schema_value_as_the_select() {
    let (core, _g, mut s) = setup("sql4587x_schema_fn_value");
    for sql in [
        "CREATE SCHEMA q",
        "CREATE TABLE q.u (a INTEGER)",
        "INSERT INTO q.u (a) VALUES (1)",
        "CREATE SEQUENCE q.s",
        "SET search_path = q",
    ] {
        auto(&core, &mut s, sql).unwrap();
    }
    let body = "SELECT current_schema(), nextval('s') FROM u WHERE current_schema() = 'q'";
    assert_eq!(
        texts(auto(&core, &mut s, body)),
        vec!["q,SignedInteger(1)".to_string()]
    );
    let sql = format!("COPY ({body}) TO STDOUT");
    let cells = |plan: Result<CopyPlan, SqlSurfaceError>| match plan {
        Ok(CopyPlan::To(_, result, _)) => result.rows[0].cells.clone(),
        other => panic!("unexpected: {:?}", other.map(|_| ())),
    };
    let want = |n| vec![Cell::Text("q".into()), Cell::SignedInteger(n)];
    assert_eq!(cells(core.begin_copy(&ctx("alice"), &s, &sql)), want(2));
    for (ddl, n) in [(None, 3), (Some("CREATE TABLE q.w (a INTEGER)"), 4)] {
        let mut txn = core.new_session_transaction();
        tx(&core, &mut s, &mut txn, "BEGIN").unwrap();
        if let Some(ddl) = ddl {
            tx(&core, &mut s, &mut txn, ddl).unwrap();
        }
        let got = core.begin_copy_in_txn(&ctx("alice"), &s, &mut txn, &sql);
        assert_eq!(cells(got), want(n), "{ddl:?}");
        tx(&core, &mut s, &mut txn, "ROLLBACK").unwrap();
    }
    assert_eq!(next(&core, &mut s, "s"), 5);
}

/// `current_schema()` を含む形も、事前検査（形式ごとの非対応型）の拒否では値を消費しない。
// intentional: docs/design/wire-copy-protocol.md
#[test]
fn copy_preflight_rejection_with_current_schema_consumes_nothing() {
    let (core, _g, mut s) = setup("sql4587x_schema_fn_reject");
    auto(&core, &mut s, "CREATE TABLE h (v HALFVEC(2))").unwrap();
    auto(&core, &mut s, "INSERT INTO h (v) VALUES ('[1,2]')").unwrap();
    s.set_copy_binary_support(|_| false);
    // 文言が `current_schema()` を含まない同じ形の拒否と一致することで、事前検査まで到達した拒否だと固定する。
    for (sql, plain) in [
        (
            "SELECT current_schema(), nextval('sq') FROM t",
            "SELECT a, nextval('sq') FROM t",
        ),
        (
            "SELECT nextval('sq') + length(current_schema()) FROM t",
            "SELECT nextval('sq') + 1 FROM t",
        ),
        (
            "SELECT nextval('sq'), v FROM h WHERE current_schema() = 'public'",
            "SELECT nextval('sq'), v FROM h",
        ),
    ] {
        let wrap = |body: &str| {
            let format = if body.contains(" h") {
                ""
            } else {
                " (FORMAT binary)"
            };
            format!("COPY ({body}) TO STDOUT{format}")
        };
        let rejected = |r: Result<CopyPlan, SqlSurfaceError>| {
            let e = r.map(|_| ()).expect_err("must reject");
            (e.wire_code(), e.to_string())
        };
        let want = rejected(core.begin_copy(&ctx("alice"), &s, &wrap(plain)));
        assert_eq!(want.0, "0A000", "{plain}");
        let got = rejected(core.begin_copy(&ctx("alice"), &s, &wrap(sql)));
        assert_eq!(got, want, "{sql}");
        let mut txn = core.new_session_transaction();
        tx(&core, &mut s, &mut txn, "BEGIN").unwrap();
        let got = rejected(core.begin_copy_in_txn(&ctx("alice"), &s, &mut txn, &wrap(sql)));
        assert_eq!(got, want, "{sql}");
        tx(&core, &mut s, &mut txn, "ROLLBACK").unwrap();
    }
    assert_eq!(consumed(&core, &mut s), 0);
}
