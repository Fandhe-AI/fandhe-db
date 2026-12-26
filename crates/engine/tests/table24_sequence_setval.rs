//! `setval` と `lastval`（TABLE-24・SQL-23、Issue #1691）の結合テスト。
//! ポインタ: `docs/spec/04-behavior/data-model.md` TABLE-24 (1)(2)(4)、
//! `docs/spec/04-behavior/error-format.md` ERR-6。設計記録: `docs/design/sequence-namespace-and-ledger.md` §10。
//! 実 `Storage` ＋ `CpuScalarProvider`、`EngineCore::execute_sql_in_session`／`execute_sql_in_txn` を
//! production 経路として使い、期待値は PostgreSQL 17 の挙動（`do_setval`／`lastval`）に揃える。
//!
//! | 手順 | 期待 |
//! | ---- | ---- |
//! | `CREATE SEQUENCE s; SELECT setval('s', 10)` | 戻り値 10、次の nextval は 11 |
//! | `SELECT setval('s', 10, false)` | 戻り値 10、次の nextval は 10、その次は 11 |
//! | `INCREMENT BY -1` の SEQUENCE へ `setval(-5)` | 次の nextval は -6 |
//! | `MAXVALUE 3` の SEQUENCE へ `setval(3)` | 次の nextval は `2200H`（CYCLE なら 1） |
//! | 範囲外（MIN 未満・MAX 超過・i64 範囲外） | `22003` |
//! | `setval('s', 10)` → `currval('s')` | 10 |
//! | `setval('s', 10, false)` のみ → `currval('s')`、`setval` のみ → `lastval()` | `55000` |
//! | `nextval('a')` → `nextval('b')` → `lastval()` | b の値 |
//! | `nextval('s')` → `setval('s', 50)` → `lastval()` | 50 |
//! | nextval → DROP SEQUENCE → `lastval()` | `55000`（同名で作り直しても `55000`） |
//! | nextval → RENAME → `lastval()` | 値を返す（内部 ID で照合） |

use engine::catalog::ColumnType;
use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::exec::{Cell, ColumnMeta};
use engine::sql::mode::SessionState;
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};
use std::sync::atomic::{AtomicU64, Ordering};

#[path = "../src/test_util/temp_db.rs"]
mod temp_db;
use temp_db::{unique_db_path, CleanupGuard};

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn ddl_session() -> SessionState {
    let mut s = SessionState::default();
    s.allow_ddl();
    s
}

fn open_core(path: &std::path::Path) -> EngineCore {
    EngineCore::from_storage(
        Storage::open(path).expect("open storage"),
        Box::new(CpuScalarProvider),
    )
}

fn run(
    core: &EngineCore,
    tenant: &str,
    session: &mut SessionState,
    sql: &str,
) -> Result<SqlOutcome, SqlSurfaceError> {
    core.execute_sql_in_session(&ctx(tenant), session, sql)
}

fn ok(core: &EngineCore, tenant: &str, session: &mut SessionState, sql: &str) -> SqlOutcome {
    run(core, tenant, session, sql).unwrap_or_else(|e| panic!("{sql} must succeed: {e}"))
}

fn code(core: &EngineCore, tenant: &str, session: &mut SessionState, sql: &str) -> &'static str {
    match run(core, tenant, session, sql) {
        Ok(o) => panic!("{sql} must fail, got {o:?}"),
        Err(e) => e.wire_code(),
    }
}

/// 1 行 1 列の bigint 結果から値を取り出す。
fn scalar(out: SqlOutcome) -> i64 {
    match out {
        SqlOutcome::Query(q) => {
            assert_eq!(q.rows.len(), 1);
            match q.rows[0].cells.as_slice() {
                [Cell::SignedInteger(v)] => *v,
                other => panic!("unexpected cells {other:?}"),
            }
        }
        other => panic!("expected Query, got {other:?}"),
    }
}

fn sv(core: &EngineCore, tenant: &str, s: &mut SessionState, sql: &str) -> i64 {
    scalar(ok(core, tenant, s, sql))
}

/// `nextval(seq)` を `INSERT ... RETURNING` で 1 つ払い出して観測する（autocommit）。
fn nv(core: &EngineCore, tenant: &str, s: &mut SessionState, seq: &str) -> i64 {
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let sql = format!(
        "INSERT INTO t (id, n) VALUES ({id}, nextval('{seq}')) RETURNING n \
         USING OPERATION_ID 'op-{id}'"
    );
    match ok(core, tenant, s, &sql) {
        SqlOutcome::Returning(o) => match o.result.rows[0].cells[0] {
            Cell::SignedInteger(v) => v,
            ref c => panic!("cell {c:?}"),
        },
        other => panic!("expected Returning, got {other:?}"),
    }
}

fn nv_err(core: &EngineCore, tenant: &str, s: &mut SessionState, seq: &str) -> &'static str {
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let sql = format!(
        "INSERT INTO t (id, n) VALUES ({id}, nextval('{seq}')) USING OPERATION_ID 'op-{id}'"
    );
    code(core, tenant, s, &sql)
}

fn insert_sql(seq: &str) -> String {
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    format!("INSERT INTO t (id, n) VALUES ({id}, nextval('{seq}')) USING OPERATION_ID 'op-{id}'")
}

fn fixture(label: &str) -> (std::path::PathBuf, CleanupGuard, EngineCore, SessionState) {
    let path = unique_db_path(label);
    let guard = CleanupGuard(path.clone());
    let core = open_core(&path);
    let mut s = ddl_session();
    ok(&core, "sys", &mut s, "CREATE SEQUENCE s");
    ok(
        &core,
        "sys",
        &mut s,
        "CREATE TABLE t (id BIGINT PRIMARY KEY, n BIGINT)",
    );
    (path, guard, core, s)
}

#[test]
fn setval_then_nextval_continues_from_the_value() {
    let (_p, _g, core, mut s) = fixture("setval-basic");
    assert_eq!(sv(&core, "alice", &mut s, "SELECT setval('s', 10)"), 10);
    assert_eq!(nv(&core, "alice", &mut s, "s"), 11);
    assert_eq!(nv(&core, "alice", &mut s, "s"), 12);
}

#[test]
fn setval_is_called_false_makes_the_value_the_next_one() {
    let (_p, _g, core, mut s) = fixture("setval-false");
    assert_eq!(
        sv(&core, "alice", &mut s, "SELECT setval('s', 10, false)"),
        10
    );
    assert_eq!(nv(&core, "alice", &mut s, "s"), 10);
    assert_eq!(nv(&core, "alice", &mut s, "s"), 11);
    assert_eq!(
        sv(&core, "alice", &mut s, "SELECT setval('s', 20, TRUE)"),
        20
    );
    assert_eq!(nv(&core, "alice", &mut s, "s"), 21);
}

#[test]
fn setval_on_descending_and_bounded_sequences() {
    let (_p, _g, core, mut s) = fixture("setval-bounds");
    ok(&core, "sys", &mut s, "CREATE SEQUENCE d INCREMENT BY -1");
    assert_eq!(sv(&core, "alice", &mut s, "SELECT setval('d', -5)"), -5);
    assert_eq!(nv(&core, "alice", &mut s, "d"), -6);

    ok(&core, "sys", &mut s, "CREATE SEQUENCE m MAXVALUE 3");
    assert_eq!(sv(&core, "alice", &mut s, "SELECT setval('m', 3)"), 3);
    assert_eq!(nv_err(&core, "alice", &mut s, "m"), "2200H");
    // is_called = false なら最大値そのものが次に出る。
    assert_eq!(
        sv(&core, "alice", &mut s, "SELECT setval('m', 3, false)"),
        3
    );
    assert_eq!(nv(&core, "alice", &mut s, "m"), 3);

    ok(&core, "sys", &mut s, "CREATE SEQUENCE c MAXVALUE 3 CYCLE");
    assert_eq!(sv(&core, "alice", &mut s, "SELECT setval('c', 3)"), 3);
    assert_eq!(nv(&core, "alice", &mut s, "c"), 1);
}

#[test]
fn setval_out_of_range_is_22003_and_changes_nothing() {
    let (_p, _g, core, mut s) = fixture("setval-range");
    ok(&core, "sys", &mut s, "CREATE SEQUENCE m MAXVALUE 3");
    for sql in [
        "SELECT setval('s', 0)",
        "SELECT setval('m', 4)",
        "SELECT setval('s', -1)",
        "SELECT setval('s', 9223372036854775808)",
        "SELECT setval('s', -9223372036854775809)",
        "SELECT setval('s', 99999999999999999999999999)",
    ] {
        assert_eq!(code(&core, "alice", &mut s, sql), "22003", "{sql}");
    }
    assert_eq!(nv(&core, "alice", &mut s, "s"), 1);
    assert_eq!(
        sv(
            &core,
            "alice",
            &mut s,
            "SELECT setval('s', 9223372036854775807)"
        ),
        i64::MAX
    );
    assert_eq!(nv_err(&core, "alice", &mut s, "s"), "2200H");
}

#[test]
fn currval_follows_setval_only_when_is_called() {
    let (_p, _g, core, mut s) = fixture("setval-currval");
    sv(&core, "alice", &mut s, "SELECT setval('s', 10, false)");
    assert_eq!(
        code(
            &core,
            "alice",
            &mut s,
            "INSERT INTO t (id, n) VALUES (900, currval('s')) USING OPERATION_ID 'cv0'"
        ),
        "55000"
    );
    sv(&core, "alice", &mut s, "SELECT setval('s', 10)");
    ok(
        &core,
        "alice",
        &mut s,
        "INSERT INTO t (id, n) VALUES (901, currval('s')) USING OPERATION_ID 'cv1'",
    );
    let r = core
        .execute_sql(&ctx("alice"), "SELECT id, n FROM t LIMIT 10")
        .expect("select");
    assert_eq!(r.rows.len(), 1);
    assert_eq!(r.rows[0].cells[1], Cell::SignedInteger(10));
}

#[test]
fn lastval_rules() {
    let (_p, _g, core, mut s) = fixture("lastval-rules");
    ok(&core, "sys", &mut s, "CREATE SEQUENCE a");
    ok(&core, "sys", &mut s, "CREATE SEQUENCE b START 100");

    // nextval 未呼び出し（setval のみ）は 55000。
    assert_eq!(code(&core, "alice", &mut s, "SELECT lastval()"), "55000");
    sv(&core, "alice", &mut s, "SELECT setval('a', 7)");
    assert_eq!(code(&core, "alice", &mut s, "SELECT lastval()"), "55000");

    // 直近に nextval した SEQUENCE の値。
    assert_eq!(nv(&core, "alice", &mut s, "a"), 8);
    assert_eq!(nv(&core, "alice", &mut s, "b"), 100);
    assert_eq!(sv(&core, "alice", &mut s, "SELECT lastval()"), 100);
    assert_eq!(sv(&core, "alice", &mut s, "SELECT LASTVAL() AS v;"), 100);

    // setval(is_called) は currval を上書きするが lastval の対象は変えない。
    sv(&core, "alice", &mut s, "SELECT setval('a', 50)");
    assert_eq!(sv(&core, "alice", &mut s, "SELECT lastval()"), 100);
    // 対象の SEQUENCE への setval は lastval に反映される。
    sv(&core, "alice", &mut s, "SELECT setval('b', 500)");
    assert_eq!(sv(&core, "alice", &mut s, "SELECT lastval()"), 500);

    // 別セッションは未定義。別テナントの nextval は見えない。
    let mut other = ddl_session();
    assert_eq!(
        code(&core, "alice", &mut other, "SELECT lastval()"),
        "55000"
    );
    assert_eq!(nv(&core, "bob", &mut other, "a"), 1);
    assert_eq!(sv(&core, "bob", &mut other, "SELECT lastval()"), 1);
    // 同じセッションを別テナントの文脈で使っても他テナントの値は見えない。
    assert_eq!(
        code(&core, "carol", &mut other, "SELECT lastval()"),
        "55000"
    );
}

#[test]
fn nextval_then_setval_then_lastval_returns_the_set_value() {
    let (_p, _g, core, mut s) = fixture("lastval-after-setval");
    assert_eq!(nv(&core, "alice", &mut s, "s"), 1);
    sv(&core, "alice", &mut s, "SELECT setval('s', 50)");
    assert_eq!(sv(&core, "alice", &mut s, "SELECT lastval()"), 50);
}

#[test]
fn lastval_after_drop_is_55000_even_if_recreated() {
    let (_p, _g, core, mut s) = fixture("lastval-drop");
    assert_eq!(nv(&core, "alice", &mut s, "s"), 1);
    ok(&core, "sys", &mut s, "DROP SEQUENCE s");
    assert_eq!(code(&core, "alice", &mut s, "SELECT lastval()"), "55000");
    ok(&core, "sys", &mut s, "CREATE SEQUENCE s");
    assert_eq!(code(&core, "alice", &mut s, "SELECT lastval()"), "55000");

    // 作り直した後に nextval すれば有効になる。
    assert_eq!(nv(&core, "alice", &mut s, "s"), 1);
    ok(&core, "sys", &mut s, "DROP SEQUENCE s");
    ok(&core, "sys", &mut s, "CREATE SEQUENCE s");
    assert_eq!(code(&core, "alice", &mut s, "SELECT lastval()"), "55000");
}

#[test]
fn lastval_survives_rename() {
    let (_p, _g, core, mut s) = fixture("lastval-rename");
    assert_eq!(nv(&core, "alice", &mut s, "s"), 1);
    ok(&core, "sys", &mut s, "ALTER SEQUENCE s RENAME TO s2");
    assert_eq!(sv(&core, "alice", &mut s, "SELECT lastval()"), 1);
    assert_eq!(sv(&core, "alice", &mut s, "SELECT setval('s2', 9)"), 9);
    assert_eq!(nv(&core, "alice", &mut s, "s2"), 10);
}

#[test]
fn unknown_and_wrong_kind_names_are_uniform_across_tenants() {
    let (_p, _g, core, mut s) = fixture("setval-names");
    for tenant in ["alice", "bob", "carol"] {
        assert_eq!(
            code(&core, tenant, &mut s, "SELECT setval('nothere', 1)"),
            "42P01"
        );
        assert_eq!(
            code(&core, tenant, &mut s, "SELECT setval('t', 1)"),
            "42809"
        );
    }
}

#[test]
fn tenants_are_independent() {
    let (_p, _g, core, mut s) = fixture("setval-tenants");
    sv(&core, "alice", &mut s, "SELECT setval('s', 100)");
    assert_eq!(nv(&core, "bob", &mut s, "s"), 1);
    assert_eq!(nv(&core, "alice", &mut s, "s"), 101);
    sv(&core, "bob", &mut s, "SELECT setval('s', 5, false)");
    assert_eq!(nv(&core, "alice", &mut s, "s"), 102);
    assert_eq!(nv(&core, "bob", &mut s, "s"), 5);
}

#[test]
fn setval_does_not_need_ddl_permission() {
    let (_p, _g, core, _s) = fixture("setval-no-ddl");
    let mut plain = SessionState::default();
    assert_eq!(sv(&core, "alice", &mut plain, "SELECT setval('s', 3)"), 3);
    assert_eq!(nv(&core, "alice", &mut plain, "s"), 4);
    assert_eq!(sv(&core, "alice", &mut plain, "SELECT lastval()"), 4);
}

#[test]
fn autocommit_setval_is_durable_across_reopen() {
    let (p, _g, core, mut s) = fixture("setval-reopen");
    sv(&core, "alice", &mut s, "SELECT setval('s', 100)");
    drop(core);
    let core = open_core(&p);
    let mut s2 = ddl_session();
    assert_eq!(nv(&core, "alice", &mut s2, "s"), 101);
}

#[test]
fn alias_and_column_metadata() {
    let (_p, _g, core, mut s) = fixture("setval-columns");
    for (sql, name) in [
        ("SELECT setval('s', 1)", "setval"),
        ("SELECT setval('s', 1) AS x", "x"),
        ("SELECT lastval() AS y", "y"),
    ] {
        let out = run(&core, "alice", &mut s, sql);
        if sql.contains("lastval") {
            assert_eq!(out.unwrap_err().wire_code(), "55000");
            continue;
        }
        match out.expect("ok") {
            SqlOutcome::Query(q) => match &q.columns[0] {
                ColumnMeta::Computed { name: n, ty } => {
                    assert_eq!(n, name);
                    assert_eq!(*ty, Some(ColumnType::BigInt));
                }
                other => panic!("column {other:?}"),
            },
            other => panic!("{other:?}"),
        }
    }
}

fn txn_run<'a>(
    core: &'a EngineCore,
    tenant: &str,
    session: &mut SessionState,
    txn: &mut engine::sql::transaction::SessionTransaction<'a>,
    sql: &str,
) -> Result<SqlOutcome, SqlSurfaceError> {
    core.execute_sql_in_txn(&ctx(tenant), session, txn, sql)
}

#[test]
fn setval_only_transaction_commit_is_durable() {
    let (p, _g, core, _s) = fixture("setval-txn-only");
    {
        let mut session = SessionState::default();
        let mut txn = core.new_session_transaction();
        for sql in ["BEGIN", "SELECT setval('s', 100)", "COMMIT"] {
            txn_run(&core, "alice", &mut session, &mut txn, sql)
                .unwrap_or_else(|e| panic!("{sql}: {e}"));
        }
    }
    drop(core);
    let core = open_core(&p);
    let mut s2 = ddl_session();
    assert_eq!(nv(&core, "alice", &mut s2, "s"), 101);
}

#[test]
fn setval_in_transaction_is_seen_by_following_nextval_and_persists() {
    let (p, _g, core, _s) = fixture("setval-txn-next");
    {
        let mut session = SessionState::default();
        let mut txn = core.new_session_transaction();
        txn_run(&core, "alice", &mut session, &mut txn, "BEGIN").expect("begin");
        let out = txn_run(
            &core,
            "alice",
            &mut session,
            &mut txn,
            "SELECT setval('s', 100)",
        )
        .expect("setval");
        assert_eq!(scalar(out), 100);
        txn_run(&core, "alice", &mut session, &mut txn, &insert_sql("s")).expect("insert");
        let last =
            txn_run(&core, "alice", &mut session, &mut txn, "SELECT lastval()").expect("lastval");
        assert_eq!(scalar(last), 101);
        txn_run(&core, "alice", &mut session, &mut txn, "COMMIT").expect("commit");
    }
    drop(core);
    let core = open_core(&p);
    let mut s2 = ddl_session();
    assert_eq!(nv(&core, "alice", &mut s2, "s"), 102);
}

#[test]
fn rolled_back_setval_keeps_the_in_process_value() {
    let (_p, _g, core, _s) = fixture("setval-rollback");
    let mut session = SessionState::default();
    let mut txn = core.new_session_transaction();
    for sql in ["BEGIN", "SELECT setval('s', 100)", "ROLLBACK"] {
        txn_run(&core, "alice", &mut session, &mut txn, sql)
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    // PostgreSQL の setval は非トランザクション的で、同じプロセスでは ROLLBACK 後も続きの値が出る。
    let mut s2 = ddl_session();
    assert_eq!(nv(&core, "alice", &mut s2, "s"), 101);
}

#[test]
fn failed_setval_in_transaction_fails_the_transaction_and_changes_nothing() {
    let (_p, _g, core, _s) = fixture("setval-txn-fail");
    let mut session = SessionState::default();
    let mut txn = core.new_session_transaction();
    txn_run(&core, "alice", &mut session, &mut txn, "BEGIN").expect("begin");
    let err = txn_run(
        &core,
        "alice",
        &mut session,
        &mut txn,
        "SELECT setval('s', 0)",
    )
    .expect_err("out of range");
    assert_eq!(err.wire_code(), "22003");
    let err = txn_run(
        &core,
        "alice",
        &mut session,
        &mut txn,
        "SELECT setval('s', 5)",
    )
    .expect_err("txn is failed");
    assert_eq!(err.wire_code(), "25P02");
    txn_run(&core, "alice", &mut session, &mut txn, "ROLLBACK").expect("rollback");
    let mut s2 = ddl_session();
    assert_eq!(nv(&core, "alice", &mut s2, "s"), 1);
}

/// 単独形以外は実行されず、`0A000`（単独形の近傍）／`42601`（式位置など許可リスト外の関数呼び出し）／
/// `42723`（UDF 名の予約）で閉じる。副作用（次の nextval の値）が変わらない。
// tracked: #4587
#[test]
fn unsupported_positions_are_rejected_without_side_effects() {
    let (_p, _g, core, mut s) = fixture("setval-reject");
    let mut mismatches: Vec<String> = Vec::new();
    for (sql, expected) in [
        ("SELECT 1, setval('s', 50)", "0A000"),
        ("SELECT setval('s', 50), 1", "0A000"),
        ("SELECT setval('s', 50) FROM t", "0A000"),
        ("SELECT setval('s', 50) WHERE 1 = 1", "0A000"),
        ("SELECT setval('s', 50) LIMIT 1", "0A000"),
        ("SELECT setval('s', 50) + 1", "0A000"),
        ("SELECT setval('s', 50) AS a, 2", "0A000"),
        ("SELECT setval('s', 50)::bigint", "0A000"),
        ("SELECT setval('s', 50); SELECT 1", "0A000"),
        ("SELECT lastval() FROM t", "0A000"),
        ("SELECT lastval() + 1", "0A000"),
        ("SELECT setval('s', 50, 1)", "42883"),
        ("SELECT setval('s', 50, 'true')", "0A000"),
        ("SELECT setval('s', nextval('s'))", "0A000"),
        ("SELECT setval('s', n + 1)", "0A000"),
        ("SELECT setval('nope', NULL)", "42P01"),
        ("SELECT setval('t', NULL)", "42809"),
        ("SELECT setval('nope', 1 / 0)", "42P01"),
        ("SELECT setval('s', 1 / 0)", "22012"),
        ("SELECT setval('s', 2147483647 + 1)", "22003"),
        ("SELECT setval('s', 1.5 + 1)", "42883"),
        ("SELECT setval('s', 0 - 5)", "22003"),
        ("SELECT setval('public.s', 50)", "0A000"),
        ("SELECT setval('\"s\"', 50)", "0A000"),
        ("SELECT setval(NULL, 50)", "42601"),
        ("SELECT setval('s', 1.5)", "42601"),
        ("SELECT setval('s', '5')", "42601"),
        ("SELECT setval('s')", "42601"),
        ("SELECT setval()", "42601"),
        ("SELECT setval('s', 5, true, 1)", "0A000"),
        ("SELECT lastval(1)", "42601"),
        ("SELECT setval('bad name', 50)", "42601"),
        // Issue #1796: `LIMIT` 省略が構文上有効になり、従来 `LIMIT` 欠落の 42601 で
        // 隠れていた「非対応位置での setval」が本来の 0A000 で拒否される。
        ("SELECT n, setval('s', 50) FROM t LIMIT 1", "0A000"),
        ("SELECT * FROM t WHERE n = setval('s', 50)", "0A000"),
        ("UPDATE t SET n = setval('s', 50) WHERE id = 1", "42601"),
        (
            "INSERT INTO t (id, n) VALUES (1, setval('s', 50)) USING OPERATION_ID 'rj1'",
            "42601",
        ),
        (
            "INSERT INTO t (id, n) VALUES (2, lastval()) USING OPERATION_ID 'rj2'",
            "42601",
        ),
        ("CREATE FUNCTION setval(x) AS x + 1", "42723"),
        ("CREATE VIEW v AS SELECT setval('s', 50)", "42601"),
    ] {
        let got = code(&core, "alice", &mut s, sql);
        if got != expected {
            mismatches.push(format!("{sql}: got {got}, want {expected}"));
        }
    }
    assert!(mismatches.is_empty(), "{mismatches:#?}");
    // どれも副作用を起こしていない。
    assert_eq!(nv(&core, "alice", &mut s, "s"), 1);
}

/// `NULL` と定数式の引数（PostgreSQL 17 の実測値）。`NULL` は `NULL` を返し状態を変えない。
#[test]
fn null_and_constant_expression_arguments() {
    let (_p, _g, core, mut s) = fixture("setval-null-expr");
    ok(&core, "alice", &mut s, "SELECT setval('s', 50)");
    for sql in [
        "SELECT setval('s', NULL)",
        "SELECT setval('s', 5, NULL)",
        "SELECT setval('s', NULL, false)",
    ] {
        let SqlOutcome::Query(q) = ok(&core, "alice", &mut s, sql) else {
            panic!("expected a query result");
        };
        assert_eq!(
            q.rows[0].cells,
            vec![engine::sql::exec::Cell::Null],
            "{sql}"
        );
    }
    assert_eq!(nv(&core, "alice", &mut s, "s"), 51);
    assert_eq!(sv(&core, "alice", &mut s, "SELECT setval('s', 1 + 4)"), 5);
    assert_eq!(nv(&core, "alice", &mut s, "s"), 6);
    let sql = "SELECT setval('s', 9007199254740993 + 1)";
    assert_eq!(sv(&core, "alice", &mut s, sql), 9_007_199_254_740_994);
    assert_eq!(nv(&core, "alice", &mut s, "s"), 9_007_199_254_740_995);
    assert_eq!(
        sv(&core, "alice", &mut s, "SELECT setval('s', 10, 2 > 3)"),
        10
    );
    assert_eq!(nv(&core, "alice", &mut s, "s"), 10);
}

#[test]
fn explain_and_cursor_forms_do_not_execute_setval() {
    let (_p, _g, core, mut s) = fixture("setval-explain");
    for sql in [
        "EXPLAIN SELECT setval('s', 50)",
        "DECLARE c CURSOR FOR SELECT setval('s', 50)",
        "WITH x AS (SELECT setval('s', 50)) SELECT * FROM x",
    ] {
        let got = code(&core, "alice", &mut s, sql);
        assert!(
            ["0A000", "42601", "42883"].contains(&got),
            "{sql}: unexpected {got}"
        );
    }
    assert_eq!(nv(&core, "alice", &mut s, "s"), 1);
}

#[test]
fn works_in_a_session_that_has_temp_tables() {
    let (_p, _g, core, mut s) = fixture("setval-temp");
    ok(
        &core,
        "alice",
        &mut s,
        "CREATE TEMP TABLE tmp (id BIGINT PRIMARY KEY, a BIGINT)",
    );
    assert_eq!(sv(&core, "alice", &mut s, "SELECT setval('s', 10)"), 10);
    assert_eq!(nv(&core, "alice", &mut s, "s"), 11);
    assert_eq!(sv(&core, "alice", &mut s, "SELECT lastval()"), 11);
}

// --- 大きい整数を含む式（Issue #4599）。期待値は PostgreSQL 17 との照合（scripts/pg17_compare/setval_expr）。

/// 範囲を `bigint` 全体に広げた採番 `w` を足した fixture。
fn wide_fixture(label: &str) -> (std::path::PathBuf, CleanupGuard, EngineCore, SessionState) {
    let (path, guard, core, mut s) = fixture(label);
    ok(
        &core,
        "sys",
        &mut s,
        "CREATE SEQUENCE w MINVALUE -9223372036854775808",
    );
    (path, guard, core, s)
}

/// `setval('w', <expr>, false)` が `expected` を返し、次の採番がその値そのものになる。
fn assert_sets(core: &EngineCore, s: &mut SessionState, expr: &str, expected: i64) {
    let sql = format!("SELECT setval('w', {expr}, false)");
    assert_eq!(sv(core, "alice", s, &sql), expected, "{sql}");
    assert_eq!(nv(core, "alice", s, "w"), expected, "{sql}");
}

#[test]
fn setval_large_integers_through_functions_are_exact() {
    let (_p, _g, core, mut s) = wide_fixture("setval-big-values");
    for v in [
        9_007_199_254_740_991_i64,
        9_007_199_254_740_992,
        9_007_199_254_740_993,
        9_223_372_036_854_775_806,
        i64::MAX,
    ] {
        assert_sets(&core, &mut s, &format!("abs({v})"), v);
        assert_sets(&core, &mut s, &format!("abs(-{v})"), v);
        assert_sets(&core, &mut s, &format!("nullif({v}, 1)"), v);
        assert_sets(&core, &mut s, &format!("nullif(-{v}, 1)"), -v);
    }
    assert_sets(&core, &mut s, "nullif(-9223372036854775808, 1)", i64::MIN);
    assert_sets(&core, &mut s, "0 - 9223372036854775808", i64::MIN);
    for (expr, expected) in [
        (
            "nullif(9007199254740993, 9007199254740992)",
            9_007_199_254_740_993,
        ),
        ("coalesce(NULL, 9007199254740993)", 9_007_199_254_740_993),
        (
            "coalesce(NULL, abs(9007199254740993))",
            9_007_199_254_740_993,
        ),
        (
            "CASE WHEN 1 > 0 THEN 9007199254740993 ELSE 1 END",
            9_007_199_254_740_993,
        ),
        ("(9007199254740993)", 9_007_199_254_740_993),
        (
            "greatest(9007199254740993, 9007199254740992)",
            9_007_199_254_740_993,
        ),
        (
            "least(9007199254740993, 9007199254740992)",
            9_007_199_254_740_992,
        ),
        ("abs(9007199254740993) + 1", 9_007_199_254_740_994),
        ("coalesce(5, abs(9007199254740993)) / 2", 2),
    ] {
        assert_sets(&core, &mut s, expr, expected);
    }
    for sql in [
        "SELECT setval('w', 5, abs(9007199254740993) > 0)",
        "SELECT setval('w', 5, nullif(9007199254740993, 9007199254740992) > 9007199254740992)",
    ] {
        assert_eq!(sv(&core, "alice", &mut s, sql), 5, "{sql}");
        assert_eq!(nv(&core, "alice", &mut s, "w"), 6, "{sql}");
    }
}

#[test]
fn setval_large_integer_rejections_keep_the_current_value() {
    let (_p, _g, core, mut s) = wide_fixture("setval-big-reject");
    ok(&core, "alice", &mut s, "SELECT setval('w', 50)");
    let mut expected_next = 51;
    for (expr, expected) in [
        ("trunc(5)", "42883"),
        ("trunc(9007199254740993)", "42883"),
        ("trunc(9223372036854775807)", "42883"),
        ("trunc(-9223372036854775808)", "42883"),
        ("floor(9007199254740993)", "42883"),
        ("9007199254740993 + 1.5", "42883"),
        // 倍精度だけを扱う関数へ 2^53 超を渡すと、丸めずに拒否する（PostgreSQL は numeric で評価する）。
        (
            "CASE WHEN trunc(9007199254740993) > 0 THEN 1 ELSE 2 END",
            "22003",
        ),
        ("abs(-9223372036854775808)", "22003"),
        ("abs(9223372036854775807) + 1", "22003"),
        // `bigint` を超える値は PostgreSQL では numeric 型で、`setval` の型が合わない。
        ("abs(9223372036854775808)", "42883"),
        ("nullif(9223372036854775808, 1)", "42883"),
        ("9223372036854775808 / 3", "22003"),
        ("9223372036854775808 - 1", "22003"),
        // 2^63 は `0 - 9223372036854775808` の字面だけで使える。値が同じになる他の形は拒否する。
        ("0 - abs(9223372036854775808)", "22003"),
        ("0 - nullif(9223372036854775808, 1)", "22003"),
        ("0 - coalesce(NULL, 9223372036854775808)", "22003"),
        ("(1 - 1) - 9223372036854775808", "22003"),
    ] {
        let sql = format!("SELECT setval('w', {expr})");
        assert_eq!(code(&core, "alice", &mut s, &sql), expected, "{sql}");
        assert_eq!(nv(&core, "alice", &mut s, "w"), expected_next, "{sql}");
        expected_next += 1;

        // 明示トランザクションで失敗して巻き戻しても現在値は変わらない。
        let mut session = SessionState::default();
        let mut txn = core.new_session_transaction();
        txn_run(&core, "alice", &mut session, &mut txn, "BEGIN").expect("begin");
        let err = txn_run(&core, "alice", &mut session, &mut txn, &sql).expect_err("must fail");
        assert_eq!(err.wire_code(), expected, "{sql}");
        txn_run(&core, "alice", &mut session, &mut txn, "ROLLBACK").expect("rollback");
        drop(txn);
        assert_eq!(nv(&core, "alice", &mut s, "w"), expected_next, "{sql}");
        expected_next += 1;
    }
    let SqlOutcome::Query(q) = ok(
        &core,
        "alice",
        &mut s,
        "SELECT setval('w', nullif(9007199254740993, 9007199254740993))",
    ) else {
        panic!("expected a query result");
    };
    assert_eq!(q.rows[0].cells, vec![Cell::Null]);
    assert_eq!(nv(&core, "alice", &mut s, "w"), expected_next);
    assert_eq!(
        code(
            &core,
            "alice",
            &mut s,
            "SELECT setval('nope', abs(9007199254740993))"
        ),
        "42P01"
    );
}

/// 大きい整数をどの式へ渡しても内部エラーにしない。失敗した形は現在値を変えない。
#[test]
fn setval_large_integers_never_raise_internal_errors() {
    let (_p, _g, core, mut s) = wide_fixture("setval-big-sweep");
    let forms = [
        "{x}",
        "-({x})",
        "abs({x})",
        "floor({x})",
        "ceil({x})",
        "sign({x})",
        "sqrt({x})",
        "ln({x})",
        "log({x})",
        "log({x}, {x})",
        "exp({x})",
        "round({x})",
        "round({x}, 1)",
        "round(1.5, {x})",
        "trunc({x})",
        "trunc({x}, 1)",
        "trunc(1.5, {x})",
        "mod({x}, 3)",
        "power({x}, 1)",
        "power(2, {x})",
        "{x} % 3",
        "{x} + 1",
        "{x} - 1",
        "{x} * 1",
        "{x} / 3",
        "{x} + 1.5",
        "{x} = {x}",
        "{x} > 1.5",
        "1.5 < {x}",
        "{x} IS NULL",
        "{x} IS DISTINCT FROM 1",
        "{x} BETWEEN 1 AND 2",
        "{x} IN (1, 2)",
        "nullif({x}, 1)",
        "nullif(1, {x})",
        "nullif(1.5, {x})",
        "coalesce({x}, 1.5)",
        "greatest({x}, 1.5)",
        "least({x}, 1)",
        "CASE {x} WHEN 1 THEN 1 ELSE 2 END",
        "CASE WHEN trunc({x}) > 0 THEN 1 ELSE 2 END",
        "CAST({x} AS smallint)",
        "CAST({x} AS integer)",
        "CAST({x} AS bigint)",
        "CAST({x} AS real)",
        "CAST({x} AS double precision)",
        "CAST({x} AS numeric)",
        "CAST({x} AS text)",
        "CAST({x} AS boolean)",
        "CAST({x} AS oid)",
        "CAST({x} AS regclass)",
        "CAST({x} AS regtype)",
        "CAST(abs({x}) AS oid)",
        "CAST(abs({x}) AS regclass)",
        "CAST(nullif({x}, 1) AS oid)",
        "CAST(nullif(1.5, {x}) AS oid)",
        "CAST(greatest({x}, 1) AS oid)",
        "CAST(least({x}, 1.5) AS oid)",
        "CAST(coalesce({x}, 1) AS oid)",
        "CAST(coalesce(NULL, {x}) AS oid)",
        "CAST(coalesce({x}, 1.5) AS oid)",
        "CAST(coalesce(1.5, {x}) AS oid)",
        "CAST(coalesce(1.5, {x}) AS regclass)",
        "CAST(ARRAY[abs({x})] AS oid[])",
        "abs({x}) % 3",
        "coalesce(NULL, {x}) % 3",
        "CAST(abs({x}) AS double precision)",
        "{x} || 'a'",
        "length(concat({x}, 'a'))",
        "left('abc', {x})",
        "right('abc', {x})",
        "substr('abc', {x})",
        "substr('abc', 1, {x})",
        "lpad('a', {x})",
        "rpad('a', {x}, 'b')",
        "split_part('a,b', ',', {x})",
        "replace({x}, 'a', 'b')",
        "lower({x})",
        "md5({x})",
        "position({x}, 'a')",
        "to_json({x})",
        "json_build_array({x})",
        "json_build_object('k', {x})",
        "json_build_object({x}, 1)",
        "jsonb_build_array({x})",
        "justify_hours({x})",
        "date_part('year', {x})",
        "vec_norm({x})",
        "array_length(ARRAY[{x}], 1)",
        "cardinality(ARRAY[{x}])",
        "(ARRAY[1, 2])[{x}]",
    ];
    let inputs = [
        "9007199254740993",
        "9223372036854775807",
        "abs(9007199254740993)",
        "9223372036854775808",
    ];
    let mut next = 100;
    ok(&core, "alice", &mut s, "SELECT setval('w', 100, false)");
    let mut internal: Vec<String> = Vec::new();
    for form in forms {
        for x in inputs {
            let expr = form.replace("{x}", x);
            // 文字列・JSON の結果は、文字列との比較にすると型検査を通って評価器まで届く。
            for sql in [
                format!("SELECT setval('w', {expr})"),
                format!("SELECT setval('w', 5, ({expr}) > 0)"),
                format!("SELECT setval('w', 5, ({expr}) = '0')"),
                format!("SELECT setval('w', 5, ({expr}) ->> 0 = '0')"),
            ] {
                match run(&core, "alice", &mut s, &sql) {
                    Ok(_) => {
                        ok(&core, "alice", &mut s, "SELECT setval('w', 100, false)");
                        next = 100;
                    }
                    Err(e) if e.wire_code() == "XX000" => internal.push(sql),
                    Err(_) => {
                        assert_eq!(nv(&core, "alice", &mut s, "w"), next, "{sql}");
                        next += 1;
                    }
                }
            }
        }
    }
    assert!(internal.is_empty(), "internal errors: {internal:#?}");
}

/// json 型の関数は 2^53 超の整数を十進のまま書き、倍精度と混ざる式の整数への変換は丸めず拒否する。
// intentional: docs/design/sequence-namespace-and-ledger.md
#[test]
fn setval_large_integers_in_text_json_and_casts_are_exact_or_rejected() {
    let (_p, _g, core, mut s) = wide_fixture("setval-big-text");
    for (text, expected) in [
        (
            "json_build_array(9007199254740993) ->> 0",
            "9007199254740993",
        ),
        (
            "json_build_object('k', abs(9007199254740993)) ->> 'k'",
            "9007199254740993",
        ),
        (
            "json_build_object(9007199254740993, 1) ->> '9007199254740993'",
            "1",
        ),
    ] {
        for (literal, matched) in [(expected, true), ("9007199254740992", false)] {
            let sql = format!("SELECT setval('w', 5, ({text}) = '{literal}')");
            assert_eq!(sv(&core, "alice", &mut s, &sql), 5, "{sql}");
            let next = if matched { 6 } else { 5 };
            assert_eq!(nv(&core, "alice", &mut s, "w"), next, "{sql}");
        }
    }
    ok(&core, "alice", &mut s, "SELECT setval('w', 50)");
    // `jsonb_build_*` は 2^53 超を受け付けない。
    for (next, json) in [
        (51, "jsonb_build_array(9007199254740993) ->> 0"),
        (52, "jsonb_build_object('k', 9007199254740993) ->> 'k'"),
    ] {
        let sql = format!("SELECT setval('w', 5, ({json}) = '1')");
        assert_eq!(code(&core, "alice", &mut s, &sql), "0A000", "{sql}");
        assert_eq!(nv(&core, "alice", &mut s, "w"), next, "{sql}");
    }
    let sql = "SELECT setval('w', CAST(nullif(9007199254740993, 1.0) AS bigint))";
    assert_eq!(code(&core, "alice", &mut s, sql), "22003", "{sql}");
    assert_eq!(nv(&core, "alice", &mut s, "w"), 53, "{sql}");
}

/// 種別を確定できない整数の式の `oid` への変換は、値か定義済みの SQLSTATE になる。
#[test]
fn setval_large_integer_oid_casts_have_defined_results() {
    let (_p, _g, core, mut s) = wide_fixture("setval-big-oid");
    for expr in [
        "CAST(abs(5) AS oid) > 0",
        // int4 を超え `oid` の範囲に収まる値は `int8` の規則で変換する。
        "CAST(abs(3000000000) AS oid) > 0",
    ] {
        let sql = format!("SELECT setval('w', 5, {expr})");
        assert_eq!(sv(&core, "alice", &mut s, &sql), 5, "{sql}");
        assert_eq!(nv(&core, "alice", &mut s, "w"), 6, "{sql}");
    }
    for (next, (expr, expected)) in (7..).zip([
        ("CAST(abs(9007199254740993) AS oid) > 0", "22003"),
        ("CAST(abs(9007199254740993) AS oid) = '0'", "22003"),
        ("CAST(nullif(9007199254740993, 1) AS oid) > 0", "22003"),
        ("CAST(coalesce(NULL, 9007199254740993) AS oid) > 0", "22003"),
        ("CAST(coalesce(1.5, 9007199254740993) AS oid) > 0", "42846"),
    ]) {
        let sql = format!("SELECT setval('w', 5, {expr})");
        assert_eq!(code(&core, "alice", &mut s, &sql), expected, "{sql}");
        assert_eq!(nv(&core, "alice", &mut s, "w"), next, "{sql}");
    }
}

/// `%` の受理範囲は `INSERT` の値で広げない。
#[test]
fn insert_modulo_of_large_integer_expressions_stays_rejected() {
    let (_p, _g, core, mut s) = wide_fixture("setval-big-rem");
    ok(&core, "alice", &mut s, "CREATE TABLE r (id INT, n BIGINT)");
    for (expr, expected) in [
        ("(coalesce(9007199254740993, 1)) % 3", "22003"),
        ("(coalesce(5, 9007199254740993)) % 3", "42883"),
        ("coalesce(NULL, 9007199254740993) % 3", "22003"),
    ] {
        let sql = format!("INSERT INTO r (id, n) VALUES (1, {expr})");
        assert_eq!(code(&core, "alice", &mut s, &sql), expected, "{sql}");
    }
}

#[test]
fn plpgsql_setval_accepts_a_large_variable_through_abs() {
    let (_p, _g, core, mut s) = wide_fixture("setval-big-plpgsql");
    ok(
        &core,
        "alice",
        &mut s,
        "DO $$ DECLARE x BIGINT := 9007199254740993; \
         BEGIN PERFORM setval('w', abs(x)); END $$",
    );
    assert_eq!(nv(&core, "alice", &mut s, "w"), 9_007_199_254_740_994);
}
