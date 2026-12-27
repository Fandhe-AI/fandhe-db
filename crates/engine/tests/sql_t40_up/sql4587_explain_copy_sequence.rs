//! `EXPLAIN`・`EXPLAIN ANALYZE`・`COPY (SELECT ...) TO STDOUT` の内側の採番つき単一表走査
//! （SQL-40・SQL-80・TABLE-24 のポインタ、Issue #4587。設計記録: `docs/design/sequence-namespace-and-ledger.md`）。
//!
//! 値・消費数は PostgreSQL 17 の実測（使い捨てコンテナ）の絶対値で固定する。

use engine::core::EngineCore;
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

/// 受理していない形は `EXPLAIN` で包んでも拒否で、何も消費しない。
// tracked: #4587
#[test]
fn unsupported_forms_stay_rejected_inside_explain() {
    let (core, _g, mut s) = setup("sql4587x_unsupported");
    for body in [
        "SELECT nextval('sq') FROM t x JOIN t y ON x.a = y.a",
        "SELECT DISTINCT nextval('sq') FROM t",
        "SELECT nextval('sq') FROM t WHERE nextval('sq') > 0",
        "SELECT nextval('sq'), count(*) FROM t",
        "SELECT nextval('sq')",
    ] {
        for prefix in ["EXPLAIN", "EXPLAIN ANALYZE"] {
            let sql = format!("{prefix} {body}");
            assert!(auto(&core, &mut s, &sql).is_err(), "{sql}");
        }
    }
    assert_eq!(consumed(&core, &mut s), 0);
}
