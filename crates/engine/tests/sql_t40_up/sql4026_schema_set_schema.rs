//! Tx 内の SCHEMA 配下の表の `ALTER TABLE ... SET SCHEMA`（SQL-80・TABLE-27 のポインタ、Issue #4026）の結合テスト。
//! 設計記録: `docs/design/explicit-transaction.md`「#4026 の実装記録」。
//! 基準は同じ DDL を autocommit で流した世界。受理・印・巻き戻し・SCHEMA の再判定・中断・3 テナントを固定する。

use std::time::Instant;

use engine::core::EngineCore;
use engine::interrupt::{DeadlineScope, StatementDeadline};
use engine::sql::transaction::TransactionStatus;

use crate::sql3746_common::*;

fn world(core: &EngineCore, tenant: &str) {
    auto_ok_as(core, tenant, "CREATE SCHEMA s1");
    auto_ok_as(core, tenant, "CREATE SCHEMA s2");
    auto_ok_as(
        core,
        tenant,
        "CREATE TABLE s1.t (id BIGINT PRIMARY KEY, body TEXT, k SERIAL)",
    );
    auto_ok_as(core, tenant, "CREATE INDEX t_body_ix ON s1.t (body)");
    auto_ok_as(core, tenant, "CREATE TABLE s1.c (id BIGINT PRIMARY KEY)");
    for i in 1..=3 {
        auto_ok_as(
            core,
            tenant,
            &format!("INSERT INTO s1.t (id, body) VALUES ({i}, 'b{i}') USING OPERATION_ID 'w{i}'"),
        );
    }
}

fn dump(core: &EngineCore, tenant: &str, table: &str) -> String {
    format!("{:?}", ids_of(core, tenant, table))
}

fn contents(core: &EngineCore, tenant: &str) -> Vec<String> {
    ["s1.t", "s2.t", "s1.c", "s2.c"]
        .iter()
        .map(|t| dump(core, tenant, t))
        .collect()
}

/// 基準の autocommit と Tx 内で、結果と確定後の中身が一致する。
#[test]
fn accepted_shapes_match_autocommit() {
    let shapes = [
        "ALTER TABLE s1.t SET SCHEMA s2",
        "ALTER TABLE s1.t SET SCHEMA s1",
        "ALTER TABLE s1.t SET SCHEMA public",
        "ALTER TABLE s1.t SET SCHEMA ghost",
        "ALTER TABLE s1.t SET SCHEMA pg_catalog",
        "ALTER TABLE s1.t SET SCHEMA pg_temp",
        "ALTER TABLE s1.t SET SCHEMA information_schema",
        "ALTER TABLE s1.nosuch SET SCHEMA s2",
        "ALTER TABLE t SET SCHEMA s2",
        "ALTER TABLE t SET SCHEMA public",
        "ALTER TABLE t SET SCHEMA PUBLIC",
        "ALTER TABLE ghosttable SET SCHEMA s2",
    ];
    let prep = |c: &EngineCore| {
        world(c, "alice");
        auto_ok(c, "CREATE TABLE t (id BIGINT PRIMARY KEY)");
    };
    for sql in shapes {
        let (base, _g1) = new_core("sql4026-base");
        prep(&base);
        let want = shown(&auto_as(&base, "alice", sql));
        let (core, _g2) = new_core("sql4026-tx");
        prep(&core);
        let (mut session, mut txn) = begin_session(&core, None);
        assert_eq!(
            shown(&tx(&core, &mut session, &mut txn, sql)),
            want,
            "{sql}"
        );
        let _ = tx(&core, &mut session, &mut txn, "COMMIT");
        assert_eq!(contents(&core, "alice"), contents(&base, "alice"), "{sql}");
        assert_eq!(
            dump(&core, "alice", "t"),
            dump(&base, "alice", "t"),
            "{sql}"
        );
    }
}

/// 移動先の衝突（表・ビュー・索引の名前）は基準と同じ SQLSTATE になる。
#[test]
fn conflicts_match_autocommit() {
    let preps = [
        "CREATE TABLE s2.t (id BIGINT PRIMARY KEY)",
        "CREATE VIEW s2.t AS SELECT id FROM s1.c",
        "CREATE TABLE s2.u (id BIGINT PRIMARY KEY)",
    ];
    for prep in preps {
        let sql = "ALTER TABLE s1.t SET SCHEMA s2";
        let (base, _g1) = new_core("sql4026-cf-base");
        world(&base, "alice");
        auto_ok(&base, prep);
        let want = shown(&auto_as(&base, "alice", sql));
        let (core, _g2) = new_core("sql4026-cf-tx");
        world(&core, "alice");
        auto_ok(&core, prep);
        let (mut s, mut t) = begin_session(&core, None);
        assert_eq!(shown(&tx(&core, &mut s, &mut t, sql)), want, "{prep}");
    }
}

/// 移動しない成功（no-op）の後は Tx が開いたままで、後続の SELECT・DML が通る。
#[test]
fn no_op_keeps_transaction_open() {
    let (core, _g) = new_core("sql4026-noop");
    world(&core, "alice");
    let (mut session, mut txn) = begin_session(&core, None);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER TABLE s1.t SET SCHEMA s1",
    );
    tx_ok(&core, &mut session, &mut txn, "SELECT id FROM s1.t");
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "INSERT INTO s1.t (id, body) VALUES (9, 'x') USING OPERATION_ID 'n9'",
    );
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(ids_of(&core, "alice", "s1.t"), Ok(vec![1, 2, 3, 9]));
}

/// 移動の後は後続の非 DDL 文が閉じ、`ROLLBACK TO` で戻る。COMMIT・ROLLBACK の後の状態も確かめる。
// tracked: #3782, #3693
#[test]
fn move_state_and_savepoints() {
    let (core, _g) = new_core("sql4026-move");
    world(&core, "alice");
    let (mut session, mut txn) = begin_session(&core, None);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "INSERT INTO s1.t (id, body) VALUES (4, 'b4') USING OPERATION_ID 'w4'",
    );
    tx_ok(&core, &mut session, &mut txn, "SAVEPOINT before");
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER TABLE s1.t SET SCHEMA s2",
    );
    tx_ok(&core, &mut session, &mut txn, "SAVEPOINT after");
    for (sql, code) in [
        ("SELECT id FROM s2.t", "0A000"),
        ("SELECT id FROM s1.t", "42P01"),
    ] {
        assert_eq!(tx_code(&core, &mut session, &mut txn, sql), code, "{sql}");
        tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO after");
    }
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO before");
    tx_ok(&core, &mut session, &mut txn, "SELECT id FROM s1.t");
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER TABLE s1.t SET SCHEMA s2",
    );
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(ids_of(&core, "alice", "s2.t"), Ok(vec![1, 2, 3, 4]));
    assert_eq!(ids_of(&core, "alice", "s1.t"), Err("42P01".to_string()));
    // 索引・SERIAL の採番が移動先で働く。
    auto_ok(
        &core,
        "INSERT INTO s2.t (id, body) VALUES (5, 'b5') USING OPERATION_ID 'w5'",
    );
    assert_eq!(ids_of(&core, "alice", "s2.t"), Ok(vec![1, 2, 3, 4, 5]));
    auto_ok(&core, "DROP INDEX s2.t_body_ix");
    auto_ok(&core, "ALTER TABLE s2.t SET SCHEMA s1");

    let (mut s2, mut t2) = begin_session(&core, None);
    tx_ok(&core, &mut s2, &mut t2, "ALTER TABLE s1.t SET SCHEMA s2");
    tx_ok(&core, &mut s2, &mut t2, "ROLLBACK");
    assert_eq!(ids_of(&core, "alice", "s1.t"), Ok(vec![1, 2, 3, 4, 5]));
    assert_eq!(ids_of(&core, "alice", "s2.t"), Err("42P01".to_string()));
}

/// 移動の後、未修飾名が `search_path` 上の `public` の同名へ取り違えられず、`public` は無傷。
// tracked: #3782, #3693
#[test]
fn statements_after_move_never_resolve_to_public() {
    let (core, _g) = new_core("sql4026-public");
    world(&core, "alice");
    auto_ok(&core, "CREATE TABLE t (id BIGINT PRIMARY KEY)");
    let (mut session, mut txn) = begin_session(&core, Some("s1, public"));
    tx_ok(&core, &mut session, &mut txn, "ALTER TABLE t SET SCHEMA s2");
    tx_ok(&core, &mut session, &mut txn, "SAVEPOINT sp");
    for sql in ["SELECT id FROM t", "DROP TABLE t"] {
        assert_eq!(
            tx_code(&core, &mut session, &mut txn, sql),
            "0A000",
            "{sql}"
        );
        tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO sp");
    }
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    assert_eq!(ids_of(&core, "alice", "t"), Ok(vec![]));
}

/// writer を取った後の write txn 上の再判定: 基準と同じ SQLSTATE になる。
#[test]
fn rechecks_on_write_txn() {
    let sql = "ALTER TABLE s1.t SET SCHEMA s2";
    for (label, concurrent) in [
        ("drop target", "DROP SCHEMA s2 CASCADE"),
        ("drop source", "DROP SCHEMA s1 CASCADE"),
        (
            "target conflict",
            "CREATE TABLE s2.t (id BIGINT PRIMARY KEY)",
        ),
    ] {
        let (base, _g1) = new_core("sql4026-rc-base");
        world(&base, "alice");
        auto_ok(&base, concurrent);
        let want = shown(&auto_as(&base, "alice", sql));
        let (core, _g2) = new_core("sql4026-rc-tx");
        world(&core, "alice");
        let (mut session, mut txn) = begin_session(&core, None);
        auto_ok(&core, concurrent);
        assert_eq!(
            shown(&tx(&core, &mut session, &mut txn, sql)),
            want,
            "{label}"
        );
    }
}

/// 同じ Tx で作った表を移す。SCHEMA DDL の後の制限は既存のゲートで、本 Issue では広げない。
#[test]
fn same_transaction_table() {
    let (core, _g) = new_core("sql4026-same-tx");
    world(&core, "alice");
    let (mut s2, mut t2) = begin_session(&core, None);
    tx_ok(
        &core,
        &mut s2,
        &mut t2,
        "CREATE TABLE s1.n (id BIGINT PRIMARY KEY)",
    );
    tx_ok(&core, &mut s2, &mut t2, "ALTER TABLE s1.n SET SCHEMA s2");
    tx_ok(&core, &mut s2, &mut t2, "COMMIT");
    assert_eq!(ids_of(&core, "alice", "s2.n"), Ok(vec![]));
    assert_eq!(ids_of(&core, "alice", "s1.n"), Err("42P01".to_string()));
}

/// 期限切れの後に部分適用が残らず、復帰後は同じ文が通る。
#[test]
fn deadline_leaves_nothing() {
    let (core, _g) = new_core("sql4026-deadline");
    world(&core, "alice");
    let (mut session, mut txn) = begin_session(&core, None);
    tx_ok(&core, &mut session, &mut txn, "SAVEPOINT sp");
    let r = {
        let _g = DeadlineScope::install(StatementDeadline::at(Instant::now()));
        tx(
            &core,
            &mut session,
            &mut txn,
            "ALTER TABLE s1.t SET SCHEMA s2",
        )
    };
    assert_eq!(r.expect_err("deadline").wire_code(), "57014");
    assert_eq!(txn.status(), TransactionStatus::Failed);
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO sp");
    tx_ok(&core, &mut session, &mut txn, "SELECT id FROM s1.t");
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER TABLE s1.t SET SCHEMA s2",
    );
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(ids_of(&core, "alice", "s2.t"), Ok(vec![1, 2, 3]));
}

/// 他テナントの同名 SCHEMA・表・SCHEMA の有無が alice の応答に現れず、他テナントは変わらない。
#[test]
fn three_tenants_do_not_leak() {
    for sql in [
        "ALTER TABLE s1.t SET SCHEMA s2",
        "ALTER TABLE s1.t SET SCHEMA only_bob",
    ] {
        let (solo, _g0) = new_core("sql4026-solo");
        world(&solo, "alice");
        let (mut s0, mut t0) = begin_session(&solo, None);
        let alone = shown(&tx(&solo, &mut s0, &mut t0, sql));
        let _ = tx(&solo, &mut s0, &mut t0, "ROLLBACK");

        let (core, _g) = new_core("sql4026-tenants");
        world(&core, "alice");
        for other in ["bob", "carol"] {
            world(&core, other);
            auto_ok_as(
                &core,
                other,
                "CREATE TABLE s2.t (id BIGINT PRIMARY KEY, body TEXT, k SERIAL)",
            );
        }
        auto_ok_as(&core, "bob", "CREATE SCHEMA only_bob");
        let before: Vec<Vec<String>> = ["bob", "carol"]
            .iter()
            .map(|o| contents(&core, o))
            .collect();
        let (mut s, mut t) = begin_session(&core, None);
        let got = shown(&tx(&core, &mut s, &mut t, sql));
        assert_eq!(got, alone, "{sql}");
        assert!(!got.contains('#'), "{sql}: {got}");
        let _ = tx(&core, &mut s, &mut t, "ROLLBACK");
        let after: Vec<Vec<String>> = ["bob", "carol"]
            .iter()
            .map(|o| contents(&core, o))
            .collect();
        assert_eq!(before, after, "{sql}");
    }
}

/// 一時表が永続表を隠すとき、autocommit と同じ固定文言の `0A000` になる。
// intentional: docs/design/explicit-transaction.md
#[test]
fn temp_table_matches_autocommit() {
    let sql = "ALTER TABLE tmpt SET SCHEMA public";
    let (base, _g1) = new_core("sql4026-tmp-base");
    world(&base, "alice");
    let mut bs = ddl_session();
    base.execute_sql_in_session(&ctx("alice"), &mut bs, "CREATE TEMP TABLE tmpt (id BIGINT)")
        .expect("temp");
    let want = shown(&base.execute_sql_in_session(&ctx("alice"), &mut bs, sql));
    let (core, _g2) = new_core("sql4026-tmp-tx");
    world(&core, "alice");
    let mut s = ddl_session();
    core.execute_sql_in_session(&ctx("alice"), &mut s, "CREATE TEMP TABLE tmpt (id BIGINT)")
        .expect("temp");
    let mut t = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut t, "BEGIN");
    assert_eq!(shown(&tx(&core, &mut s, &mut t, sql)), want);
    assert!(want.starts_with("0A000"), "{want}");
}
