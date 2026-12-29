//! CTAS の内側の `nextval`・`currval`（SQL-40・SQL-52・SQL-80・TABLE-24 のポインタ、Issue #4587。
//! 設計記録: `docs/design/sequence-namespace-and-ledger.md`）の結合テスト。
//!
//! 値と消費数は絶対値で固定する。PostgreSQL 17 との照合は `scripts/pg17_compare/select_sequence/ctas.scn`。

use std::num::NonZeroUsize;

use engine::catalog::ColumnType;
use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::recovery::required_op_id::LedgerMode;
use engine::result_limits::ResultLimits;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::exec::{Cell, ColumnMeta};
use engine::sql::mode::SessionState;
use engine::sql::parser::DmlLimits;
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

fn ok(core: &EngineCore, s: &mut SessionState, sql: &str) -> SqlOutcome {
    auto(core, s, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"))
}

fn tx<'a>(
    core: &'a EngineCore,
    s: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> Result<SqlOutcome, SqlSurfaceError> {
    core.execute_sql_in_txn(&ctx("alice"), s, txn, sql)
}

fn tx_ok<'a>(
    core: &'a EngineCore,
    s: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> SqlOutcome {
    tx(core, s, txn, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"))
}

fn code(r: Result<SqlOutcome, SqlSurfaceError>) -> &'static str {
    r.expect_err("must fail").wire_code()
}

fn text(c: &Cell) -> String {
    match c {
        Cell::SignedInteger(v) => v.to_string(),
        Cell::Integer(v) => v.to_string(),
        Cell::Text(v) => v.to_string(),
        Cell::Float(v) => v.to_string(),
        other => format!("{other:?}"),
    }
}

fn col_name(meta: &ColumnMeta) -> String {
    match meta {
        ColumnMeta::Id => "id".to_string(),
        ColumnMeta::Scalar { name, .. }
        | ColumnMeta::Computed { name, .. }
        | ColumnMeta::AliasedId { name }
        | ColumnMeta::Record { name, .. } => name.clone(),
    }
}

/// 列名と行（文字列化）。
fn table(
    core: &EngineCore,
    tenant: &str,
    s: &mut SessionState,
    sql: &str,
) -> (Vec<String>, Vec<Vec<String>>) {
    let out = auto_as(core, tenant, s, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    let SqlOutcome::Query(q) = out else {
        panic!("expected a query result: {sql}");
    };
    (
        q.columns.iter().map(col_name).collect(),
        q.rows
            .iter()
            .map(|r| r.cells.iter().map(text).collect())
            .collect(),
    )
}

fn rows(core: &EngineCore, s: &mut SessionState, sql: &str) -> Vec<Vec<String>> {
    table(core, "alice", s, sql).1
}

fn strs(v: &[&[&str]]) -> Vec<Vec<String>> {
    v.iter()
        .map(|r| r.iter().map(|c| c.to_string()).collect())
        .collect()
}

fn next(core: &EngineCore, s: &mut SessionState, seq: &str) -> i64 {
    rows(core, s, &format!("SELECT nextval('{seq}')"))[0][0]
        .parse()
        .expect("integer")
}

/// 作成した行数（`skipped` なら panic）。
fn created(out: SqlOutcome) -> Option<u64> {
    match out {
        SqlOutcome::CreateTableAs(o) => {
            assert!(!o.skipped());
            o.rows()
        }
        other => panic!("unexpected outcome: {other:?}"),
    }
}

fn absent(core: &EngineCore, s: &mut SessionState, name: &str) {
    let sql = format!("SELECT * FROM {name} LIMIT 10");
    assert_eq!(code(auto(core, s, &sql)), "42P01", "{sql}");
}

/// `sq`（START 1）・`t (a)`（3,1,2 の順に挿入）。
fn setup_with(
    label: &str,
    configure: impl FnOnce(EngineCore) -> EngineCore,
) -> (EngineCore, CleanupGuard, SessionState) {
    let (core, g) = new_core(label);
    let core = configure(core);
    let mut s = ddl_session();
    ok(&core, &mut s, "CREATE SEQUENCE sq START 1");
    ok(&core, &mut s, "CREATE TABLE t (a INTEGER)");
    for i in [3, 1, 2] {
        ok(
            &core,
            &mut s,
            &format!("INSERT INTO t (a) VALUES ({i}) USING OPERATION_ID 'seed-{i}'"),
        );
    }
    (core, g, s)
}

fn setup(label: &str) -> (EngineCore, CleanupGuard, SessionState) {
    setup_with(label, |c| c)
}

const BASIC: &str = "CREATE TABLE c AS SELECT nextval('sq') AS n, a FROM t";

#[test]
fn rows_and_consumption_match_postgresql() {
    /// 内側の問い合わせ・読み戻しの並び・行・消費数。
    type Case = (
        &'static str,
        &'static str,
        &'static [&'static [&'static str]],
        i64,
    );
    let cases: [Case; 10] = [
        (
            "SELECT nextval('sq') AS n, a FROM t",
            "n",
            &[&["1", "3"], &["2", "1"], &["3", "2"]],
            3,
        ),
        (
            "SELECT nextval('sq') AS n, a FROM t ORDER BY a",
            "n",
            &[&["1", "1"], &["2", "2"], &["3", "3"]],
            3,
        ),
        (
            "SELECT nextval('sq') AS n, a FROM t ORDER BY a LIMIT 1 OFFSET 1",
            "n",
            &[&["2", "2"]],
            2,
        ),
        (
            "SELECT nextval('sq') AS n, a FROM t ORDER BY n DESC LIMIT 1",
            "n",
            &[&["3", "2"]],
            3,
        ),
        (
            "SELECT a + nextval('sq') AS x, a FROM t",
            "a",
            &[&["3", "1"], &["5", "2"], &["4", "3"]],
            3,
        ),
        (
            "SELECT CASE WHEN a > 1 THEN nextval('sq') ELSE 0 END AS x, a FROM t",
            "a",
            &[&["0", "1"], &["2", "2"], &["1", "3"]],
            2,
        ),
        ("SELECT nextval('sq') AS n", "n", &[&["1"]], 1),
        ("SELECT 7 AS n WHERE nextval('sq') > 0", "n", &[&["7"]], 1),
        (
            "SELECT pg_catalog.nextval('sq') AS n, a FROM public.t",
            "n",
            &[&["1", "3"], &["2", "1"], &["3", "2"]],
            3,
        ),
        (
            "SELECT nextval('sq') AS n FROM t WHERE a > 100",
            "n",
            &[],
            0,
        ),
    ];
    for (idx, (query, order, want, consumed)) in cases.into_iter().enumerate() {
        let (core, _g, mut s) = setup(&format!("sql4587c_case{idx}"));
        let sql = format!("CREATE TABLE c AS {query}");
        assert_eq!(
            created(ok(&core, &mut s, &sql)),
            Some(want.len() as u64),
            "{sql}"
        );
        let read = format!("SELECT * FROM c ORDER BY {order} LIMIT 10");
        assert_eq!(rows(&core, &mut s, &read), strs(want), "{sql}");
        assert_eq!(next(&core, &mut s, "sq"), consumed + 1, "{sql}");
    }
}

#[test]
fn column_names_types_and_currval() {
    let (core, _g, mut s) = setup("sql4587c_names");
    ok(
        &core,
        &mut s,
        "CREATE TABLE c AS SELECT nextval('sq') FROM t",
    );
    let (names, got) = table(&core, "alice", &mut s, "SELECT * FROM c LIMIT 10");
    assert_eq!(names, ["nextval"]);
    assert_eq!(got, strs(&[&["1"], &["2"], &["3"]]));
    // `bigint` の列になる（`integer` を超える値を足せる）。
    ok(
        &core,
        &mut s,
        "INSERT INTO c (nextval) VALUES (9000000000) USING OPERATION_ID 'big'",
    );

    ok(
        &core,
        &mut s,
        "CREATE TABLE d (k) AS SELECT currval('sq') FROM t",
    );
    let (names, got) = table(&core, "alice", &mut s, "SELECT * FROM d LIMIT 10");
    assert_eq!(names, ["k"]);
    assert_eq!(got, strs(&[&["3"], &["3"], &["3"]]));

    ok(&core, &mut s, "CREATE VIEW v AS SELECT a FROM t");
    ok(
        &core,
        &mut s,
        "CREATE TABLE e AS SELECT nextval('sq') AS n, a FROM v",
    );
    assert_eq!(next(&core, &mut s, "sq"), 7);
}

/// 保存できる関数は、採番の有無で受理と値が変わらない。
#[test]
fn schema_functions_are_stored_next_to_numbering() {
    let (core, _g, mut s) = setup("sql4587c_fns");
    let pairs = [
        (
            "SELECT nextval('sq') AS n, current_schema() AS s FROM t",
            "3",
        ),
        ("SELECT nextval('sq') AS n, current_schema() AS s", "1"),
    ];
    for (idx, (query, count)) in pairs.into_iter().enumerate() {
        let sql = format!("CREATE TABLE c{idx} AS {query}");
        let out = created(ok(&core, &mut s, &sql));
        assert_eq!(out.map(|n| n.to_string()).as_deref(), Some(count), "{sql}");
        let got = rows(&core, &mut s, &format!("SELECT s FROM c{idx} LIMIT 10"));
        assert!(got.iter().all(|r| r[0] == "public"), "{sql}: {got:?}");
    }
    assert_eq!(next(&core, &mut s, "sq"), 5);
}

#[test]
fn schema_qualified_target_and_sequence() {
    let (core, _g, mut s) = setup("sql4587c_schema");
    ok(&core, &mut s, "CREATE SCHEMA s1");
    ok(&core, &mut s, "CREATE SEQUENCE s1.q START 10");
    ok(
        &core,
        &mut s,
        "CREATE TABLE s1.c AS SELECT nextval('s1.q') AS n, a FROM t",
    );
    assert_eq!(
        rows(&core, &mut s, "SELECT n FROM s1.c ORDER BY n LIMIT 10"),
        strs(&[&["10"], &["11"], &["12"]])
    );
    assert_eq!(next(&core, &mut s, "s1.q"), 13);
}

#[test]
fn casts_and_arithmetic_keep_the_static_column_type() {
    let cases = [
        ("nextval('sq')::text", ColumnType::Text, ["1", "2", "3"]),
        ("nextval('sq')::int", ColumnType::Integer, ["1", "2", "3"]),
        (
            "nextval('sq') + 0.5",
            ColumnType::Double,
            ["1.5", "2.5", "3.5"],
        ),
    ];
    for (idx, (expr, want_ty, want)) in cases.into_iter().enumerate() {
        let (core, _g, mut s) = setup(&format!("sql4587c_cast{idx}"));
        let sql = format!("CREATE TABLE c AS SELECT {expr} AS x FROM t");
        ok(&core, &mut s, &sql);
        let SqlOutcome::Query(q) = ok(&core, &mut s, "SELECT x FROM c ORDER BY x LIMIT 10") else {
            panic!("expected a query result: {sql}");
        };
        let [ColumnMeta::Scalar { ty, .. }] = q.columns.as_slice() else {
            panic!("expected one scalar column: {sql}: {:?}", q.columns);
        };
        assert_eq!(ty, &want_ty, "{sql}");
        let got: Vec<String> = q.rows.iter().map(|r| text(&r.cells[0])).collect();
        assert_eq!(got, want, "{sql}");
        assert_eq!(next(&core, &mut s, "sq"), 4, "{sql}");
    }
}

/// 別名の無い `FROM` なしの `CASE` も受理し、列名は `case`。
#[test]
fn from_less_case_without_alias() {
    let (core, _g, mut s) = setup("sql4587c_case_fromless");
    let sql = "CREATE TABLE c AS SELECT CASE WHEN 1 = 1 THEN nextval('sq') END";
    assert_eq!(created(ok(&core, &mut s, sql)), Some(1));
    let (names, got) = table(&core, "alice", &mut s, "SELECT * FROM c LIMIT 10");
    assert_eq!(names, ["case"]);
    assert_eq!(got, strs(&[&["1"]]));
    assert_eq!(next(&core, &mut s, "sq"), 2);
}

/// 採番と時刻関数の併用は素の `SELECT` と同じく受理し、時刻は Tx 開始時刻に揃う。
#[test]
fn current_time_functions_are_accepted_next_to_numbering() {
    let cases = [
        ("SELECT nextval('sq') AS n, now() AS ts FROM t", "", 3),
        (
            "SELECT nextval('sq') AS n, CURRENT_TIMESTAMP AS ts FROM t",
            "",
            3,
        ),
        ("SELECT nextval('sq') AS n, now() AS ts", "", 1),
        (
            "SELECT nextval('sq') AS n, now() AS ts FROM t WHERE now() > TIMESTAMPTZ '2000-01-01 00:00:00'",
            "",
            3,
        ),
        (
            "SELECT nextval('sq') AS n, now() AS ts FROM t",
            " WITH NO DATA",
            0,
        ),
    ];
    for (idx, (query, suffix, count)) in cases.into_iter().enumerate() {
        let (core, _g, mut s) = setup(&format!("sql4587c_clock{idx}"));
        let sql = format!("CREATE TABLE c AS {query}{suffix}");
        ok(&core, &mut s, &sql);
        let got = rows(&core, &mut s, "SELECT n, ts FROM c ORDER BY n LIMIT 10");
        assert_eq!(got.len(), count, "{sql}");
        for (i, row) in got.iter().enumerate() {
            assert_eq!(row[0], (i + 1).to_string(), "{sql}");
            assert_eq!(row[1], got[0][1], "{sql}");
        }
        let used = i64::try_from(count).expect("count");
        assert_eq!(next(&core, &mut s, "sq"), used + 1, "{sql}");

        // 明示 Tx。同じ Tx の `now()` と同じ値になる。
        let (core, _g, mut s) = setup(&format!("sql4587c_clock_tx{idx}"));
        let mut txn = core.new_session_transaction();
        tx_ok(&core, &mut s, &mut txn, "BEGIN");
        let SqlOutcome::Query(q) = tx_ok(&core, &mut s, &mut txn, "SELECT now() AS ts") else {
            panic!("expected a query result");
        };
        let now = text(&q.rows[0].cells[0]);
        tx_ok(&core, &mut s, &mut txn, &sql);
        tx_ok(&core, &mut s, &mut txn, "COMMIT");
        let got = rows(&core, &mut s, "SELECT n, ts FROM c ORDER BY n LIMIT 10");
        assert_eq!(got.len(), count, "{sql}");
        assert!(got.iter().all(|r| r[1] == now), "{sql}: {now} {got:?}");
        assert_eq!(next(&core, &mut s, "sq"), used + 1, "{sql}");
    }
}

#[test]
fn with_no_data_creates_the_table_without_consuming() {
    let (core, _g, mut s) = setup("sql4587c_nodata");
    let sql = "CREATE TABLE c AS SELECT nextval('sq') AS n FROM t WITH NO DATA";
    assert_eq!(created(ok(&core, &mut s, sql)), None);
    assert!(rows(&core, &mut s, "SELECT n FROM c LIMIT 10").is_empty());
    for sql in [
        "CREATE TABLE d AS SELECT nextval('nope') AS n FROM t WITH NO DATA",
        "CREATE TABLE d AS SELECT nextval('nope') AS n WITH NO DATA",
    ] {
        assert_eq!(code(auto(&core, &mut s, sql)), "42P01", "{sql}");
    }
    absent(&core, &mut s, "d");
    assert_eq!(next(&core, &mut s, "sq"), 1);
}

#[test]
fn explicit_transactions() {
    let (core, _g, mut s) = setup("sql4587c_tx");
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    tx_ok(&core, &mut s, &mut txn, BASIC);
    tx_ok(&core, &mut s, &mut txn, "ROLLBACK");
    absent(&core, &mut s, "c");
    assert_eq!(next(&core, &mut s, "sq"), 4);

    // 同じ Tx で作った SEQUENCE・表・先行 DML の行を読む。`ROLLBACK TO` の後も値は戻らない。
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    tx_ok(&core, &mut s, &mut txn, "CREATE SEQUENCE own START 100");
    tx_ok(&core, &mut s, &mut txn, "CREATE TABLE made (a INTEGER)");
    tx_ok(
        &core,
        &mut s,
        &mut txn,
        "INSERT INTO made (a) VALUES (7) USING OPERATION_ID 'made-1'",
    );
    tx_ok(&core, &mut s, &mut txn, "SAVEPOINT p");
    let sql = "CREATE TABLE c AS SELECT nextval('own') AS n, a FROM made";
    assert_eq!(created(tx_ok(&core, &mut s, &mut txn, sql)), Some(1));
    tx_ok(&core, &mut s, &mut txn, "ROLLBACK TO SAVEPOINT p");
    assert_eq!(created(tx_ok(&core, &mut s, &mut txn, sql)), Some(1));
    tx_ok(&core, &mut s, &mut txn, "COMMIT");
    assert_eq!(
        rows(&core, &mut s, "SELECT n, a FROM c LIMIT 10"),
        strs(&[&["101", "7"]])
    );
    assert_eq!(next(&core, &mut s, "own"), 102);
}

#[test]
fn ledger_resend_consumes_nothing() {
    let (core, _g, mut s) = setup("sql4587c_ledger");
    let sql = format!("{BASIC} USING OPERATION_ID 'op-1'");
    ok(&core, &mut s, &sql);
    assert_eq!(code(auto(&core, &mut s, &sql)), "23505");
    let other = "CREATE TABLE c AS SELECT nextval('sq') AS m, a FROM t USING OPERATION_ID 'op-1'";
    assert_eq!(code(auto(&core, &mut s, other)), "22023");
    assert_eq!(next(&core, &mut s, "sq"), 4);

    // 0 行でも台帳を記録する。
    let empty = "CREATE TABLE z AS SELECT nextval('sq') AS n FROM t WHERE a > 100 \
                 USING OPERATION_ID 'op-2'";
    assert_eq!(created(ok(&core, &mut s, empty)), Some(0));
    assert_eq!(code(auto(&core, &mut s, empty)), "23505");
    assert_eq!(next(&core, &mut s, "sq"), 5);
}

#[test]
fn ledgered_mode_requires_operation_id_before_consuming() {
    let (core, _g, mut s) = setup_with("sql4587c_ledgered", |c| {
        c.with_ledger_mode(LedgerMode::Ledgered)
    });
    assert_eq!(code(auto(&core, &mut s, BASIC)), "23502");
    absent(&core, &mut s, "c");
    assert_eq!(next(&core, &mut s, "sq"), 1);
}

// tracked: #3534
#[test]
fn rejections_leave_no_table_and_consume_nothing() {
    let (core, _g, mut s) = setup("sql4587c_reject");
    ok(&core, &mut s, "CREATE TABLE ar (xs INTEGER[4])");
    ok(&core, &mut s, "CREATE TEMP TABLE tt (a INTEGER)");
    for (query, sqlstate) in [
        ("SELECT nextval('sq') AS n, a AS n FROM t", "42701"),
        ("SELECT a + nextval('sq') FROM t", "42601"),
        ("SELECT 1 WHERE nextval('sq') > 0", "42601"),
        ("SELECT nextval('nope') AS n FROM t", "42P01"),
        ("SELECT nextval('t') AS n FROM t", "42809"),
        ("SELECT nextval('nope') AS n FROM t WHERE a > 100", "42P01"),
        ("SELECT nextval('sq') AS n, version() AS v", "0A000"),
        ("SELECT version() AS v", "0A000"),
        ("SELECT 7 AS n WHERE nextval('nope') > 0", "42P01"),
        (
            "SELECT nextval('sq') AS n FROM t ORDER BY a FETCH FIRST 2 ROWS WITH TIES",
            "0A000",
        ),
        ("SELECT nextval('sq') AS n, version() AS v FROM t", "0A000"),
        ("SELECT version() AS v FROM t", "0A000"),
        (
            "SELECT nextval('sq') AS n FROM t WHERE nextval('sq') > 0",
            "0A000",
        ),
        ("SELECT DISTINCT nextval('sq') AS n FROM t", "42601"),
        ("SELECT max(a) AS m, nextval('sq') AS n FROM t", "0A000"),
        (
            "SELECT nextval('sq') AS n FROM t x JOIN t y ON x.a = y.a",
            "42601",
        ),
        ("SELECT nextval('sq') AS n FROM tt", "0A000"),
        ("SELECT nextval('sq') AS n, xs FROM ar", "0A000"),
    ] {
        let sql = format!("CREATE TABLE c AS {query}");
        let got = auto(&core, &mut s, &sql);
        let err = got.expect_err(&sql);
        assert_eq!(err.wire_code(), sqlstate, "{sql}: {err:?}");
        absent(&core, &mut s, "c");
    }
    // 作成先の名前。
    for name in ["t", "sq"] {
        let sql = format!("CREATE TABLE {name} AS SELECT nextval('sq') AS n FROM t");
        assert_eq!(code(auto(&core, &mut s, &sql)), "42P07", "{sql}");
    }
    let noop = "CREATE TABLE IF NOT EXISTS t AS SELECT nextval('sq') AS n FROM t";
    assert!(matches!(
        ok(&core, &mut s, noop),
        SqlOutcome::CreateTableAs(o) if o.skipped()
    ));
    assert_eq!(next(&core, &mut s, "sq"), 1);
}

#[test]
fn read_only_and_missing_ddl_privilege() {
    let (core, _g, mut s) = setup("sql4587c_priv");
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN READ ONLY");
    assert_eq!(code(tx(&core, &mut s, &mut txn, BASIC)), "25006");
    tx_ok(&core, &mut s, &mut txn, "ROLLBACK");
    let set = "SET SESSION CHARACTERISTICS AS TRANSACTION READ ONLY";
    tx_ok(&core, &mut s, &mut txn, set);
    assert_eq!(code(auto(&core, &mut s, BASIC)), "25006");
    let set = "SET SESSION CHARACTERISTICS AS TRANSACTION READ WRITE";
    tx_ok(&core, &mut s, &mut txn, set);

    // DDL 権限の無い主体は、別のセッションが writer を持っていても `42501`（`55P03` ではない）。
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    tx_ok(
        &core,
        &mut s,
        &mut txn,
        "INSERT INTO t (a) VALUES (9) USING OPERATION_ID 'hold'",
    );
    let mut plain = SessionState::default();
    assert_eq!(code(auto(&core, &mut plain, BASIC)), "42501");
    tx_ok(&core, &mut s, &mut txn, "ROLLBACK");
    absent(&core, &mut s, "c");
    assert_eq!(next(&core, &mut s, "sq"), 1);
}

// intentional: docs/design/ctas-column-inference.md
#[test]
fn byte_order_collation_is_still_required() {
    let (core, _g, mut s) = setup("sql4587c_collate");
    ok(
        &core,
        &mut s,
        "CREATE TABLE co (x TEXT COLLATE \"und-x-icu\")",
    );
    let sql = "CREATE TABLE c AS SELECT nextval('sq') AS n, x FROM co";
    assert_eq!(code(auto(&core, &mut s, sql)), "0A000");
    assert_eq!(next(&core, &mut s, "sq"), 1);
}

#[test]
fn row_limits_are_checked_before_consuming() {
    let result = |n: usize| move |c: EngineCore| c.with_result_limits(ResultLimits::new(n));
    let insert = |n: usize| {
        move |c: EngineCore| {
            c.with_dml_limits(DmlLimits {
                max_affected_rows: None,
                max_insert_rows_per_statement: NonZeroUsize::new(n),
            })
        }
    };
    let (core, _g, mut s) = setup_with("sql4587c_lim_result_ok", result(3));
    ok(&core, &mut s, BASIC);
    let (core2, _g2, mut s2) = setup_with("sql4587c_lim_result_over", |c| c);
    let core2 = core2.with_result_limits(ResultLimits::new(2));
    assert_eq!(code(auto(&core2, &mut s2, BASIC)), "54000");
    assert_eq!(next(&core2, &mut s2, "sq"), 1);

    let (core, _g3, mut s) = setup_with("sql4587c_lim_insert_ok", insert(1_000));
    ok(&core, &mut s, BASIC);
    let (core, _g4, mut s) = setup_with("sql4587c_lim_insert_over", |c| c);
    let core = insert(2)(core);
    assert_eq!(code(auto(&core, &mut s, BASIC)), "54000");
    absent(&core, &mut s, "c");
    assert_eq!(next(&core, &mut s, "sq"), 1);
}

// tracked: #3533
#[test]
fn schema_ddl_in_the_transaction_stays_closed() {
    let (core, _g, mut s) = setup("sql4587c_schema_ddl");
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    tx_ok(&core, &mut s, &mut txn, "CREATE SCHEMA s2");
    assert_eq!(code(tx(&core, &mut s, &mut txn, BASIC)), "0A000");
    tx_ok(&core, &mut s, &mut txn, "ROLLBACK");
    assert_eq!(next(&core, &mut s, "sq"), 1);
}

#[test]
fn tenants_are_isolated() {
    let (core, _g) = new_core("sql4587c_tenants");
    let mut s = ddl_session();
    ok(&core, &mut s, "CREATE SEQUENCE sq START 1");
    ok(&core, &mut s, "CREATE TABLE t (a INTEGER)");
    for (tenant, value) in [("alice", 1), ("bob", 2), ("carol", 3)] {
        for i in 0..value {
            auto_as(
                &core,
                tenant,
                &mut s,
                &format!("INSERT INTO t (a) VALUES ({value}) USING OPERATION_ID '{tenant}-{i}'"),
            )
            .unwrap_or_else(|e| panic!("{e:?}"));
        }
    }
    for (tenant, value) in [("alice", 1), ("bob", 2), ("carol", 3)] {
        let sql = format!("CREATE TABLE c_{tenant} AS SELECT nextval('sq') AS n, a FROM t");
        let out = auto_as(&core, tenant, &mut s, &sql).unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(created(out), Some(value));
        let read = format!("SELECT n, a FROM c_{tenant} ORDER BY n LIMIT 10");
        let want: Vec<Vec<String>> = (1..=value)
            .map(|n| vec![n.to_string(), value.to_string()])
            .collect();
        assert_eq!(table(&core, tenant, &mut s, &read).1, want, "{tenant}");
    }
    // 他テナントが作った表の行は見えない。
    let read = "SELECT n FROM c_alice LIMIT 10";
    assert!(table(&core, "bob", &mut s, read).1.is_empty());
}

/// 事前検査は、実行が受理する並べ替え・`WHERE` の形を拒否しない。
#[test]
fn ordering_and_filter_forms_pass_the_preflight() {
    let (core, _g, mut s) = setup("sql4587c_forms");
    let cases = [
        ("SELECT nextval('sq') AS n, a FROM t WHERE a > 0", 3),
        ("SELECT nextval('sq') AS n, a FROM t ORDER BY n", 3),
    ];
    for (idx, (query, count)) in cases.into_iter().enumerate() {
        let sql = format!("CREATE TABLE c{idx} AS {query}");
        assert_eq!(created(ok(&core, &mut s, &sql)), Some(count), "{sql}");
    }
}

/// DDL を積んだ Tx で素の採番 `SELECT` が拒否される状態では、CTAS も拒否して消費しない。
// tracked: #3533
#[test]
fn ddl_states_are_no_wider_than_the_bare_select() {
    let states: [&[&str]; 5] = [
        &["CREATE TABLE s1.x (a INTEGER)"],
        &["GRANT SELECT ON t TO r1"],
        &["ALTER SEQUENCE other RENAME TO renamed"],
        &["DROP SEQUENCE other"],
        &["ALTER TABLE t2 RENAME TO t3"],
    ];
    for (idx, ddl) in states.into_iter().enumerate() {
        let (core, _g, mut s) = setup(&format!("sql4587c_state{idx}"));
        for sql in [
            "CREATE SCHEMA s1",
            "CREATE ROLE ra",
            "CREATE ROLE r1",
            "CREATE SEQUENCE other",
            "CREATE TABLE t2 (a INTEGER)",
        ] {
            ok(&core, &mut s, sql);
        }
        // `GRANT` は所有者（ロール `ra`）の文脈が要る。
        let mut owner = ddl_session();
        owner.bind_role_ids(1, 1);
        let mut consumed = 0;
        for (query, is_ctas) in [
            ("SELECT nextval('sq') AS n, a FROM t", false),
            (BASIC, true),
        ] {
            let mut txn = core.new_session_transaction();
            tx_ok(&core, &mut owner, &mut txn, "BEGIN");
            for sql in ddl {
                tx_ok(&core, &mut owner, &mut txn, sql);
            }
            let got = tx(&core, &mut owner, &mut txn, query);
            if is_ctas && consumed == 0 {
                assert!(got.is_err(), "{ddl:?}: bare select is closed");
            }
            if got.is_ok() {
                consumed += 3;
            }
            tx_ok(&core, &mut owner, &mut txn, "ROLLBACK");
        }
        assert_eq!(next(&core, &mut s, "sq"), consumed + 1, "{ddl:?}");
    }
}

/// OID 別名型への変換は、採番の有無で受理が変わらず、拒否は消費の前。
// intentional: docs/design/ctas-column-inference.md
#[test]
fn reg_type_casts_are_rejected_before_consuming() {
    let (core, _g, mut s) = setup("sql4587c_reg");
    for from in ["", " FROM t"] {
        let plain = format!("CREATE TABLE c AS SELECT 't'::regclass AS r{from}");
        let numbered =
            format!("CREATE TABLE c AS SELECT nextval('sq') AS n, 't'::regclass AS r{from}");
        let want = code(auto(&core, &mut s, &plain));
        assert_eq!(code(auto(&core, &mut s, &numbered)), want, "{numbered}");
        absent(&core, &mut s, "c");
    }
    assert_eq!(next(&core, &mut s, "sq"), 1);
}
