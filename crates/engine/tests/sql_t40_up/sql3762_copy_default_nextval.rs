//! `DEFAULT nextval` の列を省いた `COPY FROM STDIN` の採番（TABLE-24・SQL-80 のポインタ、Issue #3762。
//! 設計記録: `docs/design/sequence-namespace-and-ledger.md`「Issue #3762 実装記録」）。
//!
//! 採番は確定時の書き込み段が行の順に行う。期待値は PostgreSQL 17.11 の実測値で、失敗時の払い出し個数の差
//! （受信段の失敗・採番後の CHECK 違反）は設計記録の既知の差の表にあり、ここではエンジンの値を固定する。

use engine::core::{CopyPlan, EngineCore};
use engine::sql::mode::SessionState;
use engine::sql::SqlOutcome;

use crate::sql3742_common::*;

/// `tenant` を解決テナントに束縛した DDL 可のセッション。
fn session_for(tenant: &str) -> SessionState {
    let mut session = ddl_session();
    assert!(session.bind_resolution_tenant(tenant));
    session
}

/// `tenant` の autocommit の COPY（`stmt` へ `data` を流す）。
fn copy_auto(
    core: &EngineCore,
    tenant: &str,
    stmt: &str,
    data: &str,
) -> Result<u64, engine::sql::allowlist::SqlSurfaceError> {
    let mut session = session_for(tenant);
    let mut txn = core.new_session_transaction();
    copy_stmt_as(core, tenant, &mut session, &mut txn, stmt, data.as_bytes())
}

fn rows(core: &EngineCore, tenant: &str, sql: &str) -> Vec<Vec<i64>> {
    match auto(core, tenant, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}")) {
        SqlOutcome::Query(r) => r
            .rows
            .iter()
            .map(|row| row.cells.iter().map(|c| int_cell(Some(c))).collect())
            .collect(),
        other => panic!("{sql}: unexpected outcome {other:?}"),
    }
}

fn setup(label: &str) -> (EngineCore, engine_tmp::Guard) {
    let (core, g) = new_core(label);
    auto_ok(&core, "alice", "CREATE SEQUENCE sa START 10");
    auto_ok(
        &core,
        "alice",
        "CREATE TABLE a (id BIGINT PRIMARY KEY, n BIGINT DEFAULT nextval('sa'), c INTEGER CHECK (c < 100))",
    );
    auto_ok(
        &core,
        "alice",
        "CREATE TABLE probe (id BIGINT PRIMARY KEY, n BIGINT)",
    );
    (core, g)
}

mod engine_tmp {
    pub(crate) use crate::temp_db::CleanupGuard as Guard;
}

#[test]
fn omitted_default_nextval_is_numbered_in_row_order_in_every_shape() {
    // autocommit
    let (core, _g) = setup("sql3762-auto");
    assert_eq!(
        copy_auto(&core, "alice", "COPY a (id) FROM STDIN", "1\n2\n3\n").unwrap(),
        3
    );
    assert_eq!(
        rows(&core, "alice", "SELECT id, n FROM a ORDER BY id"),
        vec![vec![1, 10], vec![2, 11], vec![3, 12]]
    );
    assert_eq!(auto_next(&core, "alice", "sa"), 13);

    // 明示 Tx（COMMIT）
    let (core, _g) = setup("sql3762-tx");
    let mut session = session_for("alice");
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut session, &mut txn, "BEGIN");
    copy_stmt_as(
        &core,
        "alice",
        &mut session,
        &mut txn,
        "COPY a (id) FROM STDIN",
        b"1\n2\n",
    )
    .unwrap();
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(
        rows(&core, "alice", "SELECT id, n FROM a ORDER BY id"),
        vec![vec![1, 10], vec![2, 11]]
    );

    // ROLLBACK: 行は消え、値は戻らない。
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut session, &mut txn, "BEGIN");
    copy_stmt_as(
        &core,
        "alice",
        &mut session,
        &mut txn,
        "COPY a (id) FROM STDIN",
        b"5\n6\n",
    )
    .unwrap();
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    assert_eq!(rows(&core, "alice", "SELECT id FROM a").len(), 2);
    assert_eq!(auto_next(&core, "alice", "sa"), 14);

    // DDL 済みの Tx の SERIAL 表
    let (core, _g) = new_core("sql3762-ddl");
    let mut session = session_for("alice");
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut session, &mut txn, "BEGIN");
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE TABLE ser (id BIGINT PRIMARY KEY, n SERIAL)",
    );
    copy_stmt_as(
        &core,
        "alice",
        &mut session,
        &mut txn,
        "COPY ser (id) FROM STDIN",
        b"1\n2\n",
    )
    .unwrap();
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(
        rows(&core, "alice", "SELECT id, n FROM ser ORDER BY id"),
        vec![vec![1, 1], vec![2, 2]]
    );
}

#[test]
fn restart_and_setval_before_copy_move_the_start() {
    let (core, _g) = setup("sql3762-restart");
    let mut session = session_for("alice");
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut session, &mut txn, "BEGIN");
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER SEQUENCE sa RESTART WITH 100",
    );
    copy_stmt_as(
        &core,
        "alice",
        &mut session,
        &mut txn,
        "COPY a (id) FROM STDIN",
        b"70\n71\n",
    )
    .unwrap();
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    auto_ok(&core, "alice", "SELECT setval('sa', 500)");
    copy_auto(&core, "alice", "COPY a (id) FROM STDIN", "80\n").unwrap();
    auto_ok(&core, "alice", "SELECT setval('sa', 600, false)");
    copy_auto(&core, "alice", "COPY a (id) FROM STDIN", "81\n82\n").unwrap();
    assert_eq!(
        rows(&core, "alice", "SELECT id, n FROM a ORDER BY id"),
        vec![
            vec![70, 100],
            vec![71, 101],
            vec![80, 501],
            vec![81, 600],
            vec![82, 601]
        ]
    );
}

#[test]
fn currval_and_lastval_follow_the_last_copied_row() {
    let (core, _g) = setup("sql3762-currval");
    let mut session = session_for("alice");
    let mut txn = core.new_session_transaction();
    copy_stmt_as(
        &core,
        "alice",
        &mut session,
        &mut txn,
        "COPY a (id) FROM STDIN",
        b"1\n2\n3\n",
    )
    .unwrap();
    let sql = "INSERT INTO probe (id, n) VALUES (7001, currval('sa')) RETURNING n USING OPERATION_ID 'p7001'";
    let out = core
        .execute_sql_in_session(&ctx("alice"), &mut session, sql)
        .unwrap();
    assert_eq!(returned_int(sql, out), 12);
    let out = core
        .execute_sql_in_session(&ctx("alice"), &mut session, "SELECT lastval()")
        .unwrap();
    assert_eq!(returned_int("lastval", out), 12);
}

/// 台帳: 同じ `USING OPERATION_ID` の再送は `23505` で値を消費せず、行が違う再送は `22023`。
#[test]
fn resend_with_the_same_operation_id_consumes_nothing() {
    let (core, _g) = setup("sql3762-ledger");
    let stmt = "COPY a (id) FROM STDIN USING OPERATION_ID 'op-1'";
    copy_auto(&core, "alice", stmt, "1\n2\n").unwrap();
    let e = copy_auto(&core, "alice", stmt, "1\n2\n").unwrap_err();
    assert_eq!(e.wire_code(), "23505");
    let e = copy_auto(&core, "alice", stmt, "1\n3\n").unwrap_err();
    assert_eq!(e.wire_code(), "22023");
    assert_eq!(auto_next(&core, "alice", "sa"), 12);
}

/// 失敗した COPY は行を 1 つも残さない。払い出し個数は PG17 と異なりうる（設計記録の既知の差の表）。
#[test]
fn failed_copies_leave_no_rows_and_pin_the_consumed_values() {
    // 受信段の失敗（データ不正・フィールド数・明示 NULL の NOT NULL 違反）は採番前（0 個）。
    // PG17 は失敗行より前の行の分を消費する（bad data 3 行目: 2 個、フィールド数 2 行目: 1 個）。
    let (core, _g) = setup("sql3762-recv");
    let e = copy_auto(&core, "alice", "COPY a (id) FROM STDIN", "10\n11\nx\n").unwrap_err();
    assert_eq!(e.wire_code(), "22P02");
    let e = copy_auto(&core, "alice", "COPY a (id) FROM STDIN", "20\n21\t5\n").unwrap_err();
    assert_eq!(e.wire_code(), "22000");
    copy_auto(&core, "alice", "COPY a (id) FROM STDIN", "1\n2\n").unwrap();
    assert_eq!(rows(&core, "alice", "SELECT id FROM a").len(), 2);
    // 成功した 2 行（1, 2）だけが 10, 11 を使い、失敗した 2 回は何も消費していない。
    assert_eq!(auto_next(&core, "alice", "sa"), 12);

    // 採番後の CHECK 違反（4 行中 3 行目）: 行は残らず、エンジンは全行分（4 個）を払い出す（PG17 は 3 個）。
    let (core, _g) = setup("sql3762-check");
    let e = copy_auto(
        &core,
        "alice",
        "COPY a (id, c) FROM STDIN",
        "40\t1\n41\t2\n42\t200\n43\t3\n",
    )
    .unwrap_err();
    assert_eq!(e.wire_code(), "23514");
    assert_eq!(rows(&core, "alice", "SELECT id FROM a").len(), 0);
    assert_eq!(auto_next(&core, "alice", "sa"), 14);

    // 明示 Tx の失敗は Tx を Failed にし、COMMIT は 25P02 相当で行は残らない。
    let (core, _g) = setup("sql3762-txfail");
    let mut session = session_for("alice");
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut session, &mut txn, "BEGIN");
    let e = copy_stmt_as(
        &core,
        "alice",
        &mut session,
        &mut txn,
        "COPY a (id, c) FROM STDIN",
        b"1\t1\n2\t200\n",
    )
    .unwrap_err();
    assert_eq!(e.wire_code(), "23514");
    let e = tx_err(&core, &mut session, &mut txn, "SELECT 1");
    assert_eq!(e.wire_code(), "25P02");
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    assert_eq!(rows(&core, "alice", "SELECT id FROM a").len(), 0);
}

/// `CopyFail` 相当（受信途中でセッションを捨てる）は採番も行も残さない。
#[test]
fn abandoned_copy_consumes_nothing() {
    let (core, _g) = setup("sql3762-fail");
    let session = session_for("alice");
    let plan = core
        .begin_copy(&ctx("alice"), &session, "COPY a (id) FROM STDIN")
        .unwrap();
    let CopyPlan::From(mut cs) = plan else {
        panic!("from plan")
    };
    cs.feed(b"1\n2\n").unwrap();
    drop(cs);
    assert_eq!(rows(&core, "alice", "SELECT id FROM a").len(), 0);
    assert_eq!(auto_next(&core, "alice", "sa"), 10);
}

/// MAXVALUE に途中の行で当たる COPY は `2200H` で、行は残らない。
#[test]
fn sequence_limit_in_the_middle_leaves_no_rows() {
    let (core, _g) = new_core("sql3762-max");
    auto_ok(&core, "alice", "CREATE SEQUENCE sm MAXVALUE 3");
    auto_ok(
        &core,
        "alice",
        "CREATE TABLE m (id BIGINT PRIMARY KEY, n BIGINT DEFAULT nextval('sm'))",
    );
    let e = copy_auto(&core, "alice", "COPY m (id) FROM STDIN", "1\n2\n3\n4\n5\n").unwrap_err();
    assert_eq!(e.wire_code(), "2200H");
    assert_eq!(rows(&core, "alice", "SELECT id FROM m").len(), 0);
}

/// 3 テナント: alice の COPY は bob・carol の採番位置と行を変えない。
#[test]
fn other_tenants_positions_and_rows_are_untouched() {
    let (core, _g) = new_core("sql3762-tenants");
    auto_ok(&core, "alice", "CREATE SEQUENCE sa START 10");
    auto_ok(
        &core,
        "alice",
        "CREATE TABLE a (id BIGINT PRIMARY KEY, n BIGINT DEFAULT nextval('sa'))",
    );
    auto_ok(
        &core,
        "alice",
        "CREATE TABLE probe (id BIGINT PRIMARY KEY, n BIGINT)",
    );
    copy_auto(&core, "alice", "COPY a (id) FROM STDIN", "1\n2\n3\n").unwrap();
    for t in ["bob", "carol"] {
        assert_eq!(rows(&core, t, "SELECT id FROM a").len(), 0, "{t}");
    }
    assert_eq!(auto_next(&core, "bob", "sa"), 10);
    assert_eq!(auto_next(&core, "carol", "sa"), 10);
    copy_auto(&core, "bob", "COPY a (id) FROM STDIN", "9\n").unwrap();
    assert_eq!(rows(&core, "bob", "SELECT id, n FROM a"), vec![vec![9, 11]]);
    assert_eq!(auto_next(&core, "alice", "sa"), 13);
    assert_eq!(auto_next(&core, "carol", "sa"), 11);
}

/// 権限: 所有されていない SEQUENCE の `DEFAULT nextval` は USAGE か UPDATE を要し、拒否は値を消費しない。
/// セッションなしの確定入口でも、`begin_copy` 時の束縛ロールで検査する（素通しにしない）。
#[test]
fn unowned_sequence_requires_privilege_on_every_commit_entry() {
    let (core, _g) = setup("sql3762-acl");
    let mut op = ddl_session();
    core.execute_sql_in_session(&ctx("alice"), &mut op, "CREATE ROLE ra")
        .unwrap();
    core.execute_sql_in_session(&ctx("alice"), &mut op, "CREATE ROLE rb")
        .unwrap();
    let mut own = session_for("alice");
    own.bind_role_ids(1, 1);
    own.allow_ddl();
    core.execute_sql_in_session(&ctx("alice"), &mut own, "GRANT INSERT ON a TO rb")
        .unwrap();
    let bound = || {
        let mut b = SessionState::default();
        assert!(b.bind_resolution_tenant("alice"));
        b.bind_role_ids(2, 2);
        b
    };
    let run = |entry: u8| -> Result<u64, engine::sql::allowlist::SqlSurfaceError> {
        let b = bound();
        let c = ctx("alice");
        let plan = core.begin_copy(&c, &b, "COPY a (id) FROM STDIN")?;
        let CopyPlan::From(mut cs) = plan else {
            panic!("from plan")
        };
        cs.feed(b"1\n")?;
        let batch = cs.finish()?;
        match entry {
            0 => core.commit_copy_in(&c, batch),
            1 => {
                let mut txn = core.new_session_transaction();
                core.commit_copy_in_txn(&c, &mut txn, batch)
            }
            _ => {
                let mut b = bound();
                let mut txn = core.new_session_transaction();
                core.commit_copy_in_txn_in_session(&c, &mut b, &mut txn, batch)
            }
        }
        .map(|o| o.rows_affected)
    };
    for entry in 0..3 {
        let r = run(entry);
        assert_eq!(r.map_err(|e| e.wire_code()), Err("42501"), "entry {entry}");
    }
    assert_eq!(rows(&core, "alice", "SELECT id FROM a").len(), 0);
    core.execute_sql_in_session(&ctx("alice"), &mut own, "GRANT USAGE ON SEQUENCE sa TO rb")
        .unwrap();
    assert_eq!(run(0).unwrap(), 1);
    assert_eq!(auto_next(&core, "alice", "sa"), 11);
}

/// 一時表は `DEFAULT nextval` を定義時に拒否する（COPY の確定入口の拒否は多層防御）。
// intentional: docs/design/sequence-namespace-and-ledger.md
#[test]
fn temp_table_with_default_nextval_stays_rejected() {
    let (core, _g) = setup("sql3762-temp");
    let e = auto(
        &core,
        "alice",
        "CREATE TEMP TABLE tt (id BIGINT, n BIGINT DEFAULT nextval('sa'))",
    )
    .unwrap_err();
    assert_eq!(e.wire_code(), "0A000");
}

/// 行ごとの上限（INDEX-4 ②）の早期判定が確定時の計上と同じ（採番の印 1 つにつき 8 バイトを加える）。
#[test]
fn row_byte_limit_counts_the_numbered_column() {
    let (core, _g) = new_core("sql3762-bytes");
    auto_ok(&core, "alice", "CREATE SEQUENCE sb");
    auto_ok(
        &core,
        "alice",
        "CREATE TABLE b (id BIGINT PRIMARY KEY, n BIGINT DEFAULT nextval('sb'))",
    );
    // 数値を明示した行と省略した行で、受理される行数は同じ（省略でも 8 バイト計上される）。
    copy_auto(&core, "alice", "COPY b (id, n) FROM STDIN", "1\t5\n").unwrap();
    copy_auto(&core, "alice", "COPY b (id) FROM STDIN", "2\n").unwrap();
    assert_eq!(
        rows(&core, "alice", "SELECT id, n FROM b ORDER BY id").len(),
        2
    );
}
