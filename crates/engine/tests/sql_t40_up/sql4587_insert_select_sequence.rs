//! `INSERT ... SELECT` の内側の `nextval`・`currval`（SQL-40・SQL-51・SQL-80・TABLE-24 のポインタ、
//! Issue #4587。設計記録: `docs/design/sequence-namespace-and-ledger.md`）の結合テスト。
//!
//! 値と消費数は絶対値で固定する。PostgreSQL 17 の実測は `scripts/pg17_compare/select_sequence/insert_select.scn`。

use std::num::NonZeroUsize;

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::result_limits::ResultLimits;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::exec::Cell;
use engine::sql::mode::SessionState;
use engine::sql::parser::DmlLimits;
use engine::sql::transaction::SessionTransaction;
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::legacy_table;
use crate::temp_db;
use legacy_table::LegacyExec as _;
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

fn ok(core: &EngineCore, s: &mut SessionState, sql: &str) {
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

fn int(c: &Cell) -> i64 {
    match c {
        Cell::SignedInteger(v) => *v,
        Cell::Integer(v) => i64::try_from(*v).expect("fits"),
        other => panic!("unexpected cell: {other:?}"),
    }
}

fn grid(out: Result<SqlOutcome, SqlSurfaceError>) -> Vec<Vec<i64>> {
    let SqlOutcome::Query(q) = out.unwrap_or_else(|e| panic!("{e:?}")) else {
        panic!("expected a query result");
    };
    q.rows
        .iter()
        .map(|r| r.cells.iter().map(int).collect())
        .collect()
}

fn rows_of(core: &EngineCore, s: &mut SessionState, table: &str) -> Vec<Vec<i64>> {
    grid(auto(
        core,
        s,
        &format!("SELECT n, a FROM {table} ORDER BY a, n"),
    ))
}

fn next(core: &EngineCore, s: &mut SessionState, seq: &str) -> i64 {
    grid(auto(core, s, &format!("SELECT nextval('{seq}')")))[0][0]
}

fn affected(out: Result<SqlOutcome, SqlSurfaceError>) -> u64 {
    match out.unwrap_or_else(|e| panic!("{e:?}")) {
        SqlOutcome::Insert(o) => o.rows_affected,
        SqlOutcome::Returning(o) => o.rows_affected,
        other => panic!("unexpected outcome: {other:?}"),
    }
}

/// `sq`（START 1）・`t (a)`（3,1,2 の順に挿入）・空の `u (n, a)`。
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
        ok(&core, &mut s, &format!("INSERT INTO t (a) VALUES ({i})"));
    }
    ok(&core, &mut s, "CREATE TABLE u (n BIGINT, a INTEGER)");
    (core, g, s)
}

fn setup(label: &str) -> (EngineCore, CleanupGuard, SessionState) {
    setup_with(label, |c| c)
}

const BASIC: &str = "INSERT INTO u (n, a) SELECT nextval('sq'), a FROM t ORDER BY a";

#[test]
fn values_follow_the_select_order_and_consume_like_postgresql() {
    /// 文・挿入される行・消費数。
    type Case = (&'static str, &'static [[i64; 2]], i64);
    let cases: &[Case] = &[
        (BASIC, &[[1, 1], [2, 2], [3, 3]], 3),
        (
            "INSERT INTO u (n, a) SELECT nextval('sq') AS x, a FROM t ORDER BY x DESC LIMIT 1",
            &[[3, 2]],
            3,
        ),
        (
            "INSERT INTO u (n, a) SELECT nextval('sq'), a FROM t ORDER BY a LIMIT 1 OFFSET 1",
            &[[2, 2]],
            2,
        ),
        (
            "INSERT INTO u (n, a) SELECT nextval('sq'), 0 WHERE false",
            &[],
            0,
        ),
        (
            "INSERT INTO u (n, a) SELECT nextval('sq'), a FROM t WHERE a > 100",
            &[],
            0,
        ),
        ("INSERT INTO u (n, a) SELECT nextval('sq'), 0", &[[1, 0]], 1),
        (
            "INSERT INTO u (n, a) SELECT 7, 0 WHERE nextval('sq') > 0",
            &[[7, 0]],
            1,
        ),
        (
            "INSERT INTO u (n, a) SELECT CASE WHEN 1 = 1 THEN nextval('sq') END, 0",
            &[[1, 0]],
            1,
        ),
        (
            "INSERT INTO u (n, a) SELECT a + nextval('sq'), a FROM t",
            &[[3, 1], [5, 2], [4, 3]],
            3,
        ),
    ];
    for (i, (sql, rows, consumed)) in cases.iter().enumerate() {
        let (core, _g, mut s) = setup(&format!("sql4587i_values_{i}"));
        assert_eq!(
            affected(auto(&core, &mut s, sql)),
            rows.len() as u64,
            "{sql}"
        );
        let want: Vec<Vec<i64>> = rows.iter().map(|r| r.to_vec()).collect();
        assert_eq!(rows_of(&core, &mut s, "u"), want, "{sql}");
        assert_eq!(next(&core, &mut s, "sq"), consumed + 1, "{sql}");
    }
}

#[test]
fn self_reference_reads_only_the_rows_before_the_statement() {
    let (core, _g, mut s) = setup("sql4587i_self");
    assert_eq!(
        affected(auto(
            &core,
            &mut s,
            "INSERT INTO t (a) SELECT nextval('sq') FROM t"
        )),
        3
    );
    let got = grid(auto(&core, &mut s, "SELECT a FROM t ORDER BY a"));
    assert_eq!(
        got,
        vec![vec![1], vec![1], vec![2], vec![2], vec![3], vec![3]]
    );
    assert_eq!(next(&core, &mut s, "sq"), 4);
}

#[test]
fn returning_currval_and_text_column() {
    let (core, _g, mut s) = setup("sql4587i_ret");
    let got = grid(
        match auto(
            &core,
            &mut s,
            "INSERT INTO u (n, a) SELECT nextval('sq'), a FROM t RETURNING n, a",
        ) {
            Ok(SqlOutcome::Returning(o)) => Ok(SqlOutcome::Query(o.result)),
            other => other,
        },
    );
    assert_eq!(got, vec![vec![1, 3], vec![2, 1], vec![3, 2]]);
    ok(
        &core,
        &mut s,
        "INSERT INTO u (n, a) SELECT currval('sq'), a + 10 FROM t",
    );
    assert_eq!(
        rows_of(&core, &mut s, "u")
            .into_iter()
            .filter(|r| r[1] > 10)
            .collect::<Vec<_>>(),
        vec![vec![3, 11], vec![3, 12], vec![3, 13]]
    );
    assert_eq!(next(&core, &mut s, "sq"), 4);
    ok(&core, &mut s, "CREATE TABLE w (x TEXT)");
    ok(
        &core,
        &mut s,
        "INSERT INTO w (x) SELECT nextval('sq') FROM t",
    );
    assert_eq!(next(&core, &mut s, "sq"), 8);
}

#[test]
fn on_conflict_forms_consume_every_row() {
    for (label, action, stored) in [
        (
            "nothing",
            "DO NOTHING",
            vec![vec![99, 1], vec![1, 3], vec![3, 2]],
        ),
        (
            "update",
            "DO UPDATE SET n = excluded.n",
            vec![vec![2, 1], vec![1, 3], vec![3, 2]],
        ),
    ] {
        let (core, _g, mut s) = setup(&format!("sql4587i_conflict_{label}"));
        ok(&core, &mut s, "CREATE TABLE k (n BIGINT, a INTEGER UNIQUE)");
        ok(&core, &mut s, "INSERT INTO k (n, a) VALUES (99, 1)");
        ok(
            &core,
            &mut s,
            &format!(
                "INSERT INTO k (n, a) SELECT nextval('sq'), a FROM t ON CONFLICT (a) {action}"
            ),
        );
        let mut got = rows_of(&core, &mut s, "k");
        let mut want = stored;
        got.sort();
        want.sort();
        assert_eq!(got, want, "{label}");
        assert_eq!(next(&core, &mut s, "sq"), 4, "{label}");
    }
}

#[test]
fn explicit_transactions_keep_consumed_values() {
    let (core, _g, mut s) = setup("sql4587i_txn");
    let mut txn = core.new_session_transaction();
    tx(&core, &mut s, &mut txn, "BEGIN").unwrap();
    tx(&core, &mut s, &mut txn, "INSERT INTO t (a) VALUES (4)").unwrap();
    // 同じ Tx の未 commit の行を読む。
    assert_eq!(affected(tx(&core, &mut s, &mut txn, BASIC)), 4);
    tx(&core, &mut s, &mut txn, "SAVEPOINT p").unwrap();
    assert_eq!(affected(tx(&core, &mut s, &mut txn, BASIC)), 4);
    tx(&core, &mut s, &mut txn, "ROLLBACK TO SAVEPOINT p").unwrap();
    tx(&core, &mut s, &mut txn, "ROLLBACK").unwrap();
    assert!(rows_of(&core, &mut s, "u").is_empty());
    assert_eq!(next(&core, &mut s, "sq"), 9);

    for begin in ["BEGIN READ ONLY", "BEGIN"] {
        let mut txn = core.new_session_transaction();
        tx(&core, &mut s, &mut txn, begin).unwrap();
        if begin == "BEGIN" {
            tx(&core, &mut s, &mut txn, "COMMIT").unwrap();
            continue;
        }
        assert_eq!(code(tx(&core, &mut s, &mut txn, BASIC)), "25006");
    }
    assert_eq!(next(&core, &mut s, "sq"), 10);
}

#[test]
fn ledger_rejects_replays_without_consuming() {
    let (core, _g, mut s) = setup("sql4587i_ledger");
    let sql = format!("{BASIC} USING OPERATION_ID 'op-1'");
    ok(&core, &mut s, &sql);
    assert_eq!(code(auto(&core, &mut s, &sql)), "23505");
    let other = "INSERT INTO u (n, a) SELECT nextval('sq'), a FROM t USING OPERATION_ID 'op-1'";
    assert_eq!(code(auto(&core, &mut s, other)), "22023");
    assert_eq!(next(&core, &mut s, "sq"), 4);
    // 0 行でも台帳に記録する。
    let empty =
        "INSERT INTO u (n, a) SELECT nextval('sq'), a FROM t WHERE a > 100 USING OPERATION_ID 'op-0'";
    ok(&core, &mut s, empty);
    assert_eq!(code(auto(&core, &mut s, empty)), "23505");
    assert_eq!(next(&core, &mut s, "sq"), 5);
}

/// 移行済みの表 `items (n, a)`（`id` は `items_id_seq` が書き込み段で採番する。既存行の `id` は 10）。
fn migrated_setup(label: &str) -> (CleanupGuard, EngineCore, SessionState) {
    let path = unique_db_path(label);
    let guard = CleanupGuard(path.clone());
    {
        let core = EngineCore::open(&path).expect("open");
        let mut s = ddl_session();
        for sql in [
            "CREATE TABLE items (n BIGINT, a INTEGER)",
            "INSERT INTO items (id, n, a) VALUES (10, 0, 0)",
        ] {
            core.execute_sql_in_session_legacy(&ctx("alice"), &mut s, sql)
                .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        }
    }
    let core = EngineCore::open(&path).expect("reopen");
    let mut s = ddl_session();
    ok(&core, &mut s, "CREATE SEQUENCE sq START 1");
    ok(&core, &mut s, "CREATE TABLE t (a INTEGER)");
    for i in [3, 1, 2] {
        ok(&core, &mut s, &format!("INSERT INTO t (a) VALUES ({i})"));
    }
    (guard, core, s)
}

// tracked: #4587
#[test]
fn write_stage_id_numbering_and_same_sequence() {
    let (_g, core, mut s) = migrated_setup("sql4587i_stage");
    // 内側と別の SEQUENCE なら、内側の全行の後に書き込み段が `id` を採番する。
    ok(
        &core,
        &mut s,
        "INSERT INTO items (n, a) SELECT nextval('sq'), a FROM t",
    );
    assert_eq!(
        grid(auto(&core, &mut s, "SELECT currval('sq')")),
        vec![vec![3]]
    );
    assert_eq!(
        grid(auto(&core, &mut s, "SELECT lastval()")),
        vec![vec![13]]
    );

    // 同じ SEQUENCE は PostgreSQL の行ごとに交互の値にならないため拒否し、消費しない。
    // tracked: #4587
    for sql in [
        "INSERT INTO items (n, a) SELECT nextval('items_id_seq'), a FROM t",
        "INSERT INTO items (n, a) SELECT currval('items_id_seq'), a FROM t",
        "INSERT INTO items (n, a) SELECT nextval('items_id_seq'), 0",
        "INSERT INTO items (n, a) SELECT nextval('sq') + nextval('items_id_seq'), 0",
        "INSERT INTO items (n, a) SELECT nextval('sq') + nextval('items_id_seq'), a FROM t",
    ] {
        assert_eq!(code(auto(&core, &mut s, sql)), "0A000", "{sql}");
    }
    assert_eq!(next(&core, &mut s, "sq"), 4);
    assert_eq!(next(&core, &mut s, "items_id_seq"), 14);
    // `id` を明示すれば書き込み段は採番しないので受理する。
    ok(
        &core,
        &mut s,
        "INSERT INTO items (id, n, a) SELECT nextval('items_id_seq') + 100, 0, a FROM t",
    );
    // 名前の誤りは拒否より先に返る。
    assert_eq!(
        code(auto(
            &core,
            &mut s,
            "INSERT INTO items (n, a) SELECT nextval('nope'), a FROM t"
        )),
        "42P01"
    );
}

/// `id` を採番する SEQUENCE の呼び出しは、権限の無い主体には `0A000` ではなく `42501` を返す。列の値で
/// 名前が決まる呼び出しは、指す先と権限に依らず同じ `0A000`。どちらも消費しない。
// tracked: #4587
#[test]
fn privilege_is_checked_before_the_id_sequence_rejection() {
    let (_g, core, mut op) = migrated_setup("sql4587i_stage_priv");
    ok(&core, &mut op, "CREATE TABLE names (x TEXT)");
    ok(
        &core,
        &mut op,
        "INSERT INTO names (x) VALUES ('items_id_seq')",
    );
    ok(&core, &mut op, "CREATE ROLE ra");
    ok(&core, &mut op, "CREATE ROLE rb");
    let mut owner = SessionState::default();
    owner.bind_role_ids(1, 1);
    owner.allow_ddl();
    ok(&core, &mut owner, "GRANT INSERT ON items TO rb");
    ok(&core, &mut owner, "GRANT SELECT ON names TO rb");
    ok(&core, &mut owner, "GRANT USAGE ON SEQUENCE sq TO rb");
    let mut b = SessionState::default();
    assert!(b.bind_resolution_tenant("alice"));
    b.bind_role_ids(2, 2);
    let literal = ["nextval", "currval"].map(|f| {
        format!(
            "INSERT INTO items (n, a) SELECT CASE WHEN x = 'a' THEN nextval('sq') \
             ELSE {f}('items_id_seq') END, 0 FROM names"
        )
    });
    let column = ["nextval", "currval"]
        .map(|f| format!("INSERT INTO items (n, a) SELECT {f}(x), 0 FROM names"));
    for sql in &literal {
        assert_eq!(code(auto(&core, &mut b, sql)), "42501", "{sql}");
    }
    for sql in &column {
        assert_eq!(code(auto(&core, &mut b, sql)), "0A000", "{sql}");
    }
    ok(
        &core,
        &mut owner,
        "GRANT USAGE ON SEQUENCE items_id_seq TO rb",
    );
    for sql in literal.iter().chain(&column) {
        assert_eq!(code(auto(&core, &mut b, sql)), "0A000", "{sql}");
    }
    assert_eq!(next(&core, &mut op, "sq"), 1);
    assert_eq!(next(&core, &mut op, "items_id_seq"), 11);
}

/// `id` の列指定が必須の表は、採番の前に拒否する。
#[test]
fn a_table_requiring_id_is_rejected_before_consuming() {
    let (core, _g, mut s) = setup("sql4587i_legacy");
    core.execute_sql_in_session_legacy(&ctx("alice"), &mut s, "CREATE TABLE l (n BIGINT)")
        .expect("create");
    assert_eq!(
        code(auto(
            &core,
            &mut s,
            "INSERT INTO l (n) SELECT nextval('sq') FROM t"
        )),
        "22000"
    );
    assert_eq!(next(&core, &mut s, "sq"), 1);
}

/// 省略した列の SEQUENCE の `DEFAULT`・IDENTITY は、`INSERT ... SELECT` の書き込み段が受けないため、
/// 採番の前に拒否する。
// tracked: #4587
#[test]
fn omitted_sequence_default_columns_are_rejected_before_consuming() {
    let (core, _g, mut s) = setup("sql4587i_default");
    ok(&core, &mut s, "CREATE SEQUENCE other START 100");
    ok(
        &core,
        &mut s,
        "CREATE TABLE d (k BIGINT DEFAULT nextval('other'), n BIGINT)",
    );
    ok(
        &core,
        &mut s,
        "CREATE TABLE i (k BIGINT GENERATED ALWAYS AS IDENTITY, n BIGINT)",
    );
    for sql in [
        "INSERT INTO d (n) SELECT nextval('sq') FROM t",
        "INSERT INTO d (n) SELECT nextval('other') FROM t",
        "INSERT INTO i (n) SELECT nextval('sq') FROM t",
        "INSERT INTO i (n) SELECT nextval('sq')",
    ] {
        assert_eq!(code(auto(&core, &mut s, sql)), "0A000", "{sql}");
    }
    assert_eq!(next(&core, &mut s, "sq"), 1);
    assert_eq!(next(&core, &mut s, "other"), 100);
}

const BASIC_S: &str = "INSERT INTO s.u (n, a) SELECT nextval('sq'), a FROM t ORDER BY a";

/// トリガは SCHEMA 配下の表にだけ置ける。本体は `sq` を 1 つ消費して `log` へ残す。
fn trigger_setup(label: &str, timing: &str) -> (EngineCore, CleanupGuard, SessionState) {
    let (core, g, mut s) = setup(label);
    ok(&core, &mut s, "CREATE SCHEMA s");
    ok(&core, &mut s, "CREATE TABLE s.u (n BIGINT, a INTEGER)");
    ok(&core, &mut s, "CREATE TABLE log (n BIGINT)");
    ok(
        &core,
        &mut s,
        "CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO log (n) VALUES (nextval('sq')); RETURN NEW; END $$",
    );
    let (when, level) = timing.split_once('/').expect("timing");
    ok(
        &core,
        &mut s,
        &format!("CREATE TRIGGER g {when} ON s.u FOR EACH {level} EXECUTE FUNCTION f()"),
    );
    (core, g, s)
}

#[test]
fn after_triggers_run_after_every_row_is_numbered() {
    for (label, timing, logged) in [
        ("row", "AFTER INSERT/ROW", vec![4, 5, 6]),
        ("stmt", "AFTER INSERT/STATEMENT", vec![4]),
    ] {
        let (core, _g, mut s) = trigger_setup(&format!("sql4587i_after_{label}"), timing);
        ok(&core, &mut s, BASIC_S);
        assert_eq!(
            rows_of(&core, &mut s, "s.u"),
            vec![vec![1, 1], vec![2, 2], vec![3, 3]]
        );
        let got: Vec<i64> = grid(auto(&core, &mut s, "SELECT n FROM log ORDER BY n"))
            .into_iter()
            .map(|r| r[0])
            .collect();
        assert_eq!(got, logged, "{label}");
    }
}

// tracked: #4587
#[test]
fn before_triggers_are_rejected_before_consuming() {
    for (label, timing) in [
        ("row", "BEFORE INSERT/ROW"),
        ("stmt", "BEFORE INSERT/STATEMENT"),
    ] {
        let (core, _g, mut s) = trigger_setup(&format!("sql4587i_before_{label}"), timing);
        assert_eq!(code(auto(&core, &mut s, BASIC_S)), "0A000", "{label}");
        assert!(rows_of(&core, &mut s, "s.u").is_empty());
        assert_eq!(next(&core, &mut s, "sq"), 1);
    }
}

// tracked: #4587
#[test]
fn before_update_trigger_closes_only_do_update() {
    let (core, _g, mut s) = setup("sql4587i_before_update");
    ok(&core, &mut s, "CREATE SCHEMA s");
    ok(
        &core,
        &mut s,
        "CREATE TABLE s.k (n BIGINT, a INTEGER UNIQUE)",
    );
    ok(
        &core,
        &mut s,
        "CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END $$",
    );
    ok(
        &core,
        &mut s,
        "CREATE TRIGGER g BEFORE UPDATE ON s.k FOR EACH ROW EXECUTE FUNCTION f()",
    );
    let base = "INSERT INTO s.k (n, a) SELECT nextval('sq'), a FROM t ON CONFLICT (a)";
    assert_eq!(
        code(auto(
            &core,
            &mut s,
            &format!("{base} DO UPDATE SET n = excluded.n")
        )),
        "0A000"
    );
    assert_eq!(next(&core, &mut s, "sq"), 1);
    ok(&core, &mut s, &format!("{base} DO NOTHING"));
    assert_eq!(next(&core, &mut s, "sq"), 5);
}

#[test]
fn row_limits_are_checked_before_consuming() {
    let insert_limit = |n: usize| {
        move |c: EngineCore| {
            c.with_dml_limits(DmlLimits {
                max_affected_rows: None,
                max_insert_rows_per_statement: NonZeroUsize::new(n),
            })
        }
    };
    let (core, _g, mut s) = setup_with("sql4587i_lim_insert", insert_limit(2));
    assert_eq!(code(auto(&core, &mut s, BASIC)), "54000");
    let desc = "INSERT INTO u (n, a) SELECT nextval('sq') AS x, a FROM t ORDER BY x";
    assert_eq!(code(auto(&core, &mut s, desc)), "54000");
    assert_eq!(next(&core, &mut s, "sq"), 1);
    // 返る行数が上限内なら、読み飛ばし分を消費しても成功する。
    ok(
        &core,
        &mut s,
        "INSERT INTO u (n, a) SELECT nextval('sq'), a FROM t LIMIT 2 OFFSET 1",
    );

    let (core, _g, mut s) = setup_with("sql4587i_lim_exact", insert_limit(3));
    assert_eq!(affected(auto(&core, &mut s, BASIC)), 3);

    // `--max-result-rows` は走査が採番前に判定する。
    let result_limit = |n: usize| move |c: EngineCore| c.with_result_limits(ResultLimits::new(n));
    let (core, _g, mut s) = setup_with("sql4587i_lim_result_exact", result_limit(3));
    assert_eq!(affected(auto(&core, &mut s, BASIC)), 3);
    assert_eq!(next(&core, &mut s, "sq"), 4);
    let (core, _g, mut s) = setup("sql4587i_lim_result_ng");
    let core = core.with_result_limits(ResultLimits::new(2));
    assert_eq!(code(auto(&core, &mut s, BASIC)), "54000");
    assert_eq!(next(&core, &mut s, "sq"), 1);
}

/// 値・制約の失敗は行と台帳を残さない。内側を全行評価してから書くため消費数は行数分になる
/// （PostgreSQL は失敗した行まで。既知の差）。
#[test]
fn failures_at_write_time_leave_no_rows_but_keep_the_values() {
    let (core, _g, mut s) = setup("sql4587i_fail");
    ok(&core, &mut s, "CREATE TABLE q (n BIGINT, a INTEGER UNIQUE)");
    ok(&core, &mut s, "INSERT INTO q (n, a) VALUES (0, 1)");
    ok(
        &core,
        &mut s,
        "CREATE TABLE c (n BIGINT CHECK (n < 2), a INTEGER)",
    );
    ok(&core, &mut s, "CREATE TABLE sm (n SMALLINT, a INTEGER)");
    ok(&core, &mut s, "CREATE SEQUENCE big START 32767");
    for (sql, sqlstate) in [
        (
            "INSERT INTO q (n, a) SELECT nextval('sq'), a FROM t ORDER BY a",
            "23505",
        ),
        (
            "INSERT INTO c (n, a) SELECT nextval('sq'), a FROM t ORDER BY a",
            "23514",
        ),
        (
            "INSERT INTO sm (n, a) SELECT nextval('big'), a FROM t ORDER BY a",
            "22003",
        ),
    ] {
        let sql = format!("{sql} USING OPERATION_ID 'op-{sqlstate}'");
        assert_eq!(code(auto(&core, &mut s, &sql)), sqlstate, "{sql}");
        // 台帳も残らないので、再送は台帳ではなく同じ失敗になる。
        assert_eq!(code(auto(&core, &mut s, &sql)), sqlstate, "{sql}");
    }
    assert_eq!(rows_of(&core, &mut s, "q"), vec![vec![0, 1]]);
    assert!(rows_of(&core, &mut s, "c").is_empty());
    assert!(rows_of(&core, &mut s, "sm").is_empty());
    assert_eq!(next(&core, &mut s, "sq"), 13);
    assert_eq!(next(&core, &mut s, "big"), 32773);

    // 明示 Tx でも消費数は同じで、値は戻らない。
    let mut txn = core.new_session_transaction();
    tx(&core, &mut s, &mut txn, "BEGIN").unwrap();
    assert_eq!(
        code(tx(
            &core,
            &mut s,
            &mut txn,
            "INSERT INTO q (n, a) SELECT nextval('sq'), a FROM t ORDER BY a"
        )),
        "23505"
    );
    tx(&core, &mut s, &mut txn, "ROLLBACK").unwrap();
    assert_eq!(next(&core, &mut s, "sq"), 17);
}

// tracked: #4587
#[test]
fn static_errors_consume_nothing() {
    let (core, _g, mut s) = setup("sql4587i_static");
    ok(&core, &mut s, "CREATE TABLE b (n BOOLEAN)");
    ok(&core, &mut s, "CREATE VIEW v AS SELECT n, a FROM u");
    ok(&core, &mut s, "CREATE TABLE e (a INTEGER)");
    for (sql, sqlstate) in [
        ("INSERT INTO u (n) SELECT nextval('sq'), a FROM t", "42601"),
        ("INSERT INTO b (n) SELECT nextval('sq') FROM t", "42804"),
        ("INSERT INTO nope (n) SELECT nextval('sq') FROM t", "42P01"),
        (
            "INSERT INTO u (n, a) SELECT nextval('nope'), a FROM e",
            "42P01",
        ),
        (
            "INSERT INTO u (n, a) SELECT nextval('t'), a FROM t",
            "42809",
        ),
        (
            "INSERT INTO v (n, a) SELECT nextval('sq'), a FROM t",
            "0A000",
        ),
    ] {
        assert_eq!(code(auto(&core, &mut s, sql)), sqlstate, "{sql}");
    }
    assert_eq!(next(&core, &mut s, "sq"), 1);
}

#[test]
fn privileges_are_checked_before_consuming() {
    let (core, _g, mut op) = setup("sql4587i_priv");
    ok(&core, &mut op, "CREATE ROLE ra");
    ok(&core, &mut op, "CREATE ROLE rb");
    let mut owner = SessionState::default();
    owner.bind_role_ids(1, 1);
    owner.allow_ddl();
    let mut b = SessionState::default();
    assert!(b.bind_resolution_tenant("alice"));
    b.bind_role_ids(2, 2);
    // 挿入先の INSERT → 元表の SELECT → SEQUENCE の USAGE の順に付け、揃うまで `42501`。
    for grant in [
        "GRANT INSERT ON u TO rb",
        "GRANT SELECT ON t TO rb",
        "GRANT USAGE ON SEQUENCE sq TO rb",
    ] {
        assert_eq!(code(auto(&core, &mut b, BASIC)), "42501", "before {grant}");
        ok(&core, &mut owner, grant);
    }
    assert_eq!(affected(auto(&core, &mut b, BASIC)), 3);
    assert_eq!(next(&core, &mut op, "sq"), 4);
}

#[test]
fn describe_matches_execute_and_consumes_nothing() {
    for (i, (sql, after)) in [
        (BASIC.to_string(), 4),
        (format!("{BASIC} RETURNING n, a"), 4),
        (
            "INSERT INTO u (n) SELECT nextval('sq') RETURNING n".to_string(),
            2,
        ),
    ]
    .into_iter()
    .enumerate()
    {
        // Describe だけの後の値と、Describe に続けて実行した後の値を別々の DB で固定する。
        let (core, _g, mut s) = setup(&format!("sql4587i_describe_only_{i}"));
        let prepared = core
            .parse_sql_prepared(&sql)
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        core.describe_prepared_in_session(&s, &prepared)
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        assert_eq!(next(&core, &mut s, "sq"), 1, "{sql}");

        let (core, _g, mut s) = setup(&format!("sql4587i_describe_exec_{i}"));
        let prepared = core
            .parse_sql_prepared(&sql)
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        let described = core
            .describe_prepared_in_session(&s, &prepared)
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        match auto(&core, &mut s, &sql).unwrap_or_else(|e| panic!("{sql}: {e:?}")) {
            SqlOutcome::Returning(o) => assert_eq!(described, Some(o.result.columns), "{sql}"),
            SqlOutcome::Insert(_) => assert_eq!(described, None, "{sql}"),
            other => panic!("unexpected: {other:?}"),
        }
        assert_eq!(next(&core, &mut s, "sq"), after, "{sql}");
    }
}

// tracked: #4587
#[test]
fn procedural_bodies() {
    let (core, _g, mut s) = setup("sql4587i_bodies");
    ok(&core, &mut s, &format!("DO $$ BEGIN {BASIC}; END $$"));
    ok(
        &core,
        &mut s,
        &format!(
            "CREATE FUNCTION f() RETURNS integer LANGUAGE plpgsql VOLATILE AS $$ BEGIN {BASIC}; RETURN 1; END $$"
        ),
    );
    ok(
        &core,
        &mut s,
        "CREATE FUNCTION e() RETURNS integer LANGUAGE plpgsql VOLATILE AS $$ BEGIN EXECUTE 'INSERT INTO u (n, a) SELECT nextval(''sq''), a FROM t ORDER BY a'; RETURN 1; END $$",
    );
    ok(&core, &mut s, "SELECT f()");
    ok(&core, &mut s, "SELECT e()");
    assert_eq!(rows_of(&core, &mut s, "u").len(), 9);
    assert_eq!(next(&core, &mut s, "sq"), 10);
    ok(
        &core,
        &mut s,
        &format!(
            "CREATE FUNCTION st() RETURNS integer LANGUAGE plpgsql STABLE AS $$ BEGIN {BASIC}; RETURN 1; END $$"
        ),
    );
    assert_eq!(code(auto(&core, &mut s, "SELECT st()")), "0A000");
    assert_eq!(next(&core, &mut s, "sq"), 11);
}

// tracked: #4587
#[test]
fn trigger_function_bodies_stay_closed() {
    let (core, _g, mut s) = setup("sql4587i_trgbody");
    ok(&core, &mut s, "CREATE SCHEMA s");
    ok(&core, &mut s, "CREATE TABLE s.x (a INTEGER)");
    ok(
        &core,
        &mut s,
        "CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO u (n, a) SELECT nextval('sq'), a FROM t; RETURN NEW; END $$",
    );
    ok(
        &core,
        &mut s,
        "CREATE TRIGGER g AFTER INSERT ON s.x FOR EACH ROW EXECUTE FUNCTION f()",
    );
    assert_eq!(
        code(auto(&core, &mut s, "INSERT INTO s.x (a) VALUES (1)")),
        "0A000"
    );
    assert_eq!(next(&core, &mut s, "sq"), 1);
}

/// `RETURNING` 付きの `ON CONFLICT` はトリガの発火が未結線のため、該当トリガがあれば採番の前に拒否する。
// tracked: #4587
#[test]
fn upsert_returning_with_triggers_is_rejected_before_consuming() {
    for (label, timing, action) in [
        (
            "insert_row",
            "AFTER INSERT ON s.k FOR EACH ROW",
            "DO NOTHING",
        ),
        (
            "insert_stmt",
            "AFTER INSERT ON s.k FOR EACH STATEMENT",
            "DO NOTHING",
        ),
        (
            "update_row",
            "AFTER UPDATE ON s.k FOR EACH ROW",
            "DO UPDATE SET n = excluded.n",
        ),
    ] {
        let (core, _g, mut s) =
            upsert_trigger_setup(&format!("sql4587i_upsert_ret_{label}"), timing);
        let sql = format!(
            "INSERT INTO s.k (n, a) SELECT nextval('sq'), a FROM t ON CONFLICT (a) {action} RETURNING n"
        );
        assert_eq!(code(auto(&core, &mut s, &sql)), "0A000", "{label}");
        assert_eq!(next(&core, &mut s, "sq"), 1, "{label}");
    }
    // `DO NOTHING` は UPDATE を行わないので UPDATE トリガでは閉じない。
    let (core, _g, mut s) = upsert_trigger_setup(
        "sql4587i_upsert_ret_ctrl",
        "AFTER UPDATE ON s.k FOR EACH ROW",
    );
    let sql =
        "INSERT INTO s.k (n, a) SELECT nextval('sq'), a FROM t ON CONFLICT (a) DO NOTHING RETURNING n";
    assert_eq!(affected(auto(&core, &mut s, sql)), 3);
    assert_eq!(next(&core, &mut s, "sq"), 4);
}

/// `RETURNING` の無い `DO UPDATE` も、参照アクションが及ぶ子表の文トリガは採番の前に拒否する。
#[test]
// intentional: docs/design/trigger-execution-model.md
fn referential_child_statement_trigger_closes_do_update_before_consuming() {
    let (core, _g, mut s) = setup("sql4587i_upsert_ref_child");
    ok(&core, &mut s, "CREATE SCHEMA s");
    ok(
        &core,
        &mut s,
        "CREATE TABLE s.k (n BIGINT, a INTEGER UNIQUE)",
    );
    ok(
        &core,
        &mut s,
        "CREATE TABLE s.c (a INTEGER REFERENCES s.k (a) ON UPDATE CASCADE)",
    );
    ok(
        &core,
        &mut s,
        "CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NULL; END $$",
    );
    ok(
        &core,
        &mut s,
        "CREATE TRIGGER g AFTER UPDATE ON s.c FOR EACH STATEMENT EXECUTE FUNCTION f()",
    );
    let base = "INSERT INTO s.k (n, a) SELECT nextval('sq'), a FROM t ON CONFLICT (a)";
    let update = format!("{base} DO UPDATE SET n = excluded.n");
    assert_eq!(code(auto(&core, &mut s, &update)), "0A000");
    assert_eq!(next(&core, &mut s, "sq"), 1);
    // `DO NOTHING` は UPDATE を行わないので子表のトリガでは閉じない。
    ok(&core, &mut s, &format!("{base} DO NOTHING"));
    assert_eq!(next(&core, &mut s, "sq"), 5);
}

fn upsert_trigger_setup(label: &str, clause: &str) -> (EngineCore, CleanupGuard, SessionState) {
    let (core, g, mut s) = setup(label);
    ok(&core, &mut s, "CREATE SCHEMA s");
    ok(
        &core,
        &mut s,
        "CREATE TABLE s.k (n BIGINT, a INTEGER UNIQUE)",
    );
    ok(
        &core,
        &mut s,
        "CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END $$",
    );
    ok(
        &core,
        &mut s,
        &format!("CREATE TRIGGER g {clause} EXECUTE FUNCTION f()"),
    );
    (core, g, s)
}

/// 書き込み段が値に依らず拒否する形は、内側の行数（1 行・複数行・0 行）と `ON CONFLICT` の有無によらず
/// 採番の前に返し、値を消費しない。
const WRITE_STAGE_SHAPES: [&str; 4] = [
    "SELECT nextval('sq'), 1",
    "SELECT nextval('sq'), a FROM t",
    "SELECT nextval('sq'), a FROM t WHERE a > 100",
    "SELECT nextval('sq'), 1 WHERE false",
];

fn write_stage_statements(returning: &str) -> Vec<String> {
    let mut out = Vec::new();
    for select in WRITE_STAGE_SHAPES {
        out.push(format!("INSERT INTO u (n, a) {select}{returning}"));
        out.push(format!(
            "INSERT INTO k (n, a) {select} ON CONFLICT (a) DO NOTHING{returning}"
        ));
        out.push(format!(
            "INSERT INTO k (n, a) {select} ON CONFLICT (a) DO UPDATE SET n = excluded.n{returning}"
        ));
    }
    out
}

fn setup_write_stage(label: &str) -> (EngineCore, CleanupGuard, SessionState) {
    let (core, g, mut s) = setup(label);
    ok(&core, &mut s, "CREATE TABLE k (n BIGINT, a INTEGER UNIQUE)");
    (core, g, s)
}

/// 挿入行が文脈から見えない（`Public` のみ）`RETURNING` は、採番の前に `XX000`。
#[test]
fn invisible_returning_rows_are_rejected_before_consuming() {
    let (core, _g, mut s) = setup_write_stage("sql4587i_ret_invisible");
    let public_only = PolicyContext::new("alice").expect("valid tenant");
    for sql in write_stage_statements(" RETURNING n") {
        let result = core.execute_sql_in_session(&public_only, &mut s, &sql);
        assert_eq!(next_and_reset(&core, &mut s), 1, "{sql}");
        assert_eq!(code(result), "XX000", "{sql}");
    }
    assert!(rows_of(&core, &mut s, "u").is_empty());
}

/// RLS 有効な挿入先への `row_security = off` は、採番の前に `42501`。
#[test]
fn row_security_off_is_rejected_before_consuming() {
    let (core, _g, mut s) = setup_write_stage("sql4587i_rls_off");
    ok(&core, &mut s, "ALTER TABLE u ENABLE ROW LEVEL SECURITY");
    ok(&core, &mut s, "ALTER TABLE k ENABLE ROW LEVEL SECURITY");
    for returning in ["", " RETURNING n"] {
        for sql in write_stage_statements(returning) {
            ok(&core, &mut s, "SET row_security = off");
            let result = auto(&core, &mut s, &sql);
            ok(&core, &mut s, "SET row_security = on");
            assert_eq!(next_and_reset(&core, &mut s), 1, "{sql}");
            assert_eq!(code(result), "42501", "{sql}");
        }
    }
}

/// `RETURNING` の式項目は、採番の前に `0A000`（定数の評価エラーを PostgreSQL は計画時に返す）。
// tracked: #4587
#[test]
fn computed_returning_is_rejected_before_consuming() {
    let (core, _g, mut s) = setup_write_stage("sql4587i_ret_expr");
    for returning in [" RETURNING n + 1/0", " RETURNING n + 1"] {
        for sql in write_stage_statements(returning) {
            let result = auto(&core, &mut s, &sql);
            assert_eq!(next_and_reset(&core, &mut s), 1, "{sql}");
            assert_eq!(code(result), "0A000", "{sql}");
        }
    }
}

/// 省略した `NOT NULL` 列（`DEFAULT` なし）と、それを参照する `EXCLUDED` の代入は、内側が 0 行でも採番の
/// 前に `23502`（PostgreSQL は 1 行目で失敗し、0 行や衝突なしなら成功する）。
// tracked: #4587
#[test]
fn omitted_not_null_columns_are_rejected_before_consuming() {
    let (core, _g, mut s) = setup("sql4587i_not_null");
    ok(
        &core,
        &mut s,
        "CREATE TABLE d (n BIGINT, b INTEGER NOT NULL)",
    );
    ok(
        &core,
        &mut s,
        "CREATE TABLE dv (n BIGINT, b VECTOR(2) NOT NULL)",
    );
    ok(
        &core,
        &mut s,
        "CREATE TABLE nn (n BIGINT NOT NULL, a INTEGER UNIQUE, c BIGINT)",
    );
    for select in WRITE_STAGE_SHAPES {
        for sql in [
            "INSERT INTO d (n) SELECT nextval('sq')".to_string(),
            "INSERT INTO d (n) SELECT nextval('sq') FROM t".to_string(),
            "INSERT INTO d (n) SELECT nextval('sq') WHERE false".to_string(),
            "INSERT INTO dv (n) SELECT nextval('sq')".to_string(),
            format!("INSERT INTO nn (n, a) {select} ON CONFLICT (a) DO UPDATE SET n = excluded.c"),
        ] {
            let result = auto(&core, &mut s, &sql);
            assert_eq!(next_and_reset(&core, &mut s), 1, "{sql}");
            assert_eq!(code(result), "23502", "{sql}");
        }
    }
}

/// 次の値を読み、`sq` を 1 から払い直せる状態へ戻す。
fn next_and_reset(core: &EngineCore, s: &mut SessionState) -> i64 {
    let value = next(core, s, "sq");
    grid(auto(core, s, "SELECT setval('sq', 1, false)"));
    value
}

/// `ON CONFLICT DO UPDATE` の `WHERE` が値に依らず拒否される形も、値を消費しない。
#[test]
fn rejected_upsert_conditions_consume_nothing() {
    let (core, _g, mut s) = setup_write_stage("sql4587i_upsert_where");
    for (condition, sqlstate) in [
        ("visible()", "42601"),
        ("nope(k.n) > 0", "42601"),
        ("k.nope = 1", "42703"),
        ("k.n = 'x'", "22P02"),
    ] {
        for select in WRITE_STAGE_SHAPES {
            let sql = format!(
                "INSERT INTO k (n, a) {select} ON CONFLICT (a) DO UPDATE SET n = excluded.n WHERE {condition}"
            );
            let result = auto(&core, &mut s, &sql);
            assert_eq!(next_and_reset(&core, &mut s), 1, "{sql}");
            assert_eq!(code(result), sqlstate, "{sql}");
        }
    }
}

/// 書き込み段が `id` を採番する文は、`RETURNING` の式項目を採番の前に拒否する（0 行でも同じ）。
// tracked: #4587
#[test]
fn computed_returning_with_stage_numbered_id_is_rejected_before_consuming() {
    let (_g, core, mut s) = migrated_setup("sql4587i_ret_computed");
    for sql in [
        "INSERT INTO items (n, a) SELECT nextval('sq'), a FROM t RETURNING n + 1",
        "INSERT INTO items (n, a) SELECT nextval('sq'), 0 RETURNING n + 1",
        "INSERT INTO items (n, a) SELECT nextval('sq'), a FROM t WHERE a > 100 RETURNING n + 1",
    ] {
        assert_eq!(code(auto(&core, &mut s, sql)), "0A000", "{sql}");
    }
    assert_eq!(next(&core, &mut s, "sq"), 1);
    assert_eq!(next(&core, &mut s, "items_id_seq"), 11);
    // `id` を明示すれば書き込み段は採番しない。列だけの `RETURNING` は受理する。
    ok(
        &core,
        &mut s,
        "INSERT INTO items (id, n, a) SELECT nextval('sq') + 100, 0, a FROM t RETURNING n",
    );
    // 式項目は `id` を明示しても採番の前に拒否する（PostgreSQL は受理する）。
    let sql =
        "INSERT INTO items (id, n, a) SELECT nextval('sq') + 200, 0, a FROM t RETURNING n + 1";
    assert_eq!(code(auto(&core, &mut s, sql)), "0A000");
}

/// 残る拒否。どれも値を消費しない。`DISTINCT` と JOIN は素の `SELECT` と同じく構文段の `42601`。
// tracked: #4587
#[test]
fn remaining_forms_are_rejected_without_consuming() {
    let (core, _g, mut s) = setup("sql4587i_reject");
    ok(&core, &mut s, "CREATE TEMP TABLE tt (n BIGINT, a INTEGER)");
    ok(&core, &mut s, "INSERT INTO tt (n, a) VALUES (1, 1)");
    for (sql, sqlstate) in [
        ("WITH w AS (INSERT INTO u (n, a) SELECT nextval('sq'), a FROM t RETURNING n) SELECT * FROM w", "0A000"),
        ("INSERT INTO tt (n, a) SELECT nextval('sq'), a FROM t", "0A000"),
        ("INSERT INTO u (n, a) SELECT nextval('sq'), a FROM tt", "0A000"),
        ("EXPLAIN INSERT INTO u (n, a) SELECT nextval('sq'), a FROM t", "0A000"),
        ("EXPLAIN ANALYZE INSERT INTO u (n, a) SELECT nextval('sq'), a FROM t", "0A000"),
        ("EXPLAIN ANALYZE INSERT INTO u (n, a) SELECT nextval('sq'), 1", "0A000"),
        ("INSERT INTO u (n, a) SELECT DISTINCT nextval('sq'), a FROM t", "42601"),
        ("INSERT INTO u (n, a) SELECT max(a), nextval('sq') FROM t", "0A000"),
        ("INSERT INTO u (n, a) SELECT nextval('sq'), x.a FROM t x JOIN t y ON x.a = y.a", "42601"),
        ("INSERT INTO u (n, a) SELECT a, a FROM t WHERE nextval('sq') > 0", "0A000"),
        ("CREATE TABLE cc AS SELECT nextval('sq') AS n FROM t", "0A000"),
    ] {
        assert_eq!(code(auto(&core, &mut s, sql)), sqlstate, "{sql}");
    }
    let mut txn = core.new_session_transaction();
    tx(&core, &mut s, &mut txn, "BEGIN").unwrap();
    let sql = "EXPLAIN ANALYZE INSERT INTO u (n, a) SELECT nextval('sq'), 1";
    assert_eq!(code(tx(&core, &mut s, &mut txn, sql)), "0A000");
    tx(&core, &mut s, &mut txn, "ROLLBACK").unwrap();
    assert!(rows_of(&core, &mut s, "u").is_empty());
    assert_eq!(next(&core, &mut s, "sq"), 1);
}

// tracked: #4587
#[test]
fn transactions_with_ddl() {
    let (core, _g, mut s) = setup("sql4587i_ddl");
    let mut txn = core.new_session_transaction();
    tx(&core, &mut s, &mut txn, "BEGIN").unwrap();
    tx(
        &core,
        &mut s,
        &mut txn,
        "CREATE TABLE d (n BIGINT, a INTEGER)",
    )
    .unwrap();
    for sql in [
        "INSERT INTO d (n, a) SELECT nextval('sq'), a FROM t",
        "INSERT INTO d (n, a) SELECT nextval('sq'), 0",
    ] {
        tx(&core, &mut s, &mut txn, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    }
    tx(&core, &mut s, &mut txn, "ROLLBACK").unwrap();
    assert_eq!(next(&core, &mut s, "sq"), 5);

    // SCHEMA を消す DDL を積んだ Tx は、素の採番つき `SELECT` と同じ条件で拒否する。
    ok(&core, &mut s, "CREATE SCHEMA sx");
    for sql in [
        "SELECT nextval('sq') FROM t",
        "INSERT INTO u (n, a) SELECT nextval('sq'), a FROM t",
        "INSERT INTO u (n, a) SELECT nextval('sq'), 0",
    ] {
        let mut txn = core.new_session_transaction();
        tx(&core, &mut s, &mut txn, "BEGIN").unwrap();
        tx(&core, &mut s, &mut txn, "DROP SCHEMA sx").unwrap();
        assert_eq!(code(tx(&core, &mut s, &mut txn, sql)), "0A000", "{sql}");
        tx(&core, &mut s, &mut txn, "ROLLBACK").unwrap();
    }
    assert_eq!(next(&core, &mut s, "sq"), 6);
}

#[test]
fn tenants_are_isolated() {
    let (core, _g) = new_core("sql4587i_tenants");
    let mut def = ddl_session();
    for sql in [
        "CREATE SEQUENCE sq START 1",
        "CREATE TABLE t (a INTEGER)",
        "CREATE TABLE u (n BIGINT, a INTEGER)",
    ] {
        auto_as(&core, "sys", &mut def, sql).unwrap();
    }
    let tenants = [("alice", 3i64), ("bob", 1), ("carol", 0)];
    let mut sessions: Vec<SessionState> = tenants.iter().map(|_| SessionState::default()).collect();
    for ((t, n), s) in tenants.iter().zip(sessions.iter_mut()) {
        for i in 0..*n {
            auto_as(&core, t, s, &format!("INSERT INTO t (a) VALUES ({i})")).unwrap();
        }
    }
    for ((t, n), s) in tenants.iter().zip(sessions.iter_mut()) {
        assert_eq!(
            affected(auto_as(&core, t, s, BASIC)),
            u64::try_from(*n).unwrap(),
            "{t}"
        );
        let got = grid(auto_as(&core, t, s, "SELECT n, a FROM u ORDER BY n"));
        let want: Vec<Vec<i64>> = (0..*n).map(|i| vec![i + 1, i]).collect();
        assert_eq!(got, want, "{t}");
        let next = grid(auto_as(&core, t, s, "SELECT nextval('sq')"))[0][0];
        assert_eq!(next, n + 1, "{t}");
    }
}
