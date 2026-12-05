//! Tx 内の SCHEMA 配下の表の `RENAME TO`・`DROP CONSTRAINT`（SQL-80・TABLE-27 のポインタ、Issue #4025）の結合テスト。
//! 設計記録: `docs/design/explicit-transaction.md`「#4025 の実装記録」。
//! 基準は同じ DDL を autocommit で流した世界。受理・印・巻き戻し・SCHEMA の再判定・3 テナントを固定する。

use engine::core::EngineCore;

use crate::sql3746_common::*;

fn world(core: &EngineCore, tenant: &str) {
    auto_ok_as(core, tenant, "CREATE SCHEMA s");
    auto_ok_as(
        core,
        tenant,
        "CREATE TABLE s.t (id BIGINT PRIMARY KEY, body TEXT, n INTEGER, \
         CONSTRAINT t_body UNIQUE (body), CONSTRAINT t_n CHECK (n < 100))",
    );
    auto_ok_as(core, tenant, "CREATE TABLE s.c (id BIGINT PRIMARY KEY)");
    for i in 1..=3 {
        auto_ok_as(
            core,
            tenant,
            &format!(
                "INSERT INTO s.t (id, body, n) VALUES ({i}, 'b{i}', {i}) USING OPERATION_ID 'w{i}'"
            ),
        );
    }
}

fn dump(core: &EngineCore, tenant: &str, table: &str) -> String {
    format!("{:?}", ids_of(core, tenant, table))
}

/// 基準の autocommit と Tx 内で、結果と確定後の中身が一致する。
#[test]
fn accepted_shapes_match_autocommit() {
    let shapes = [
        "ALTER TABLE s.t RENAME TO u",
        "ALTER TABLE s.t RENAME TO t",
        "ALTER TABLE s.t RENAME TO c",
        "ALTER TABLE s.nosuch RENAME TO u",
        "ALTER TABLE s.t DROP CONSTRAINT t_body",
        "ALTER TABLE s.t DROP CONSTRAINT t_n",
        "ALTER TABLE s.t DROP CONSTRAINT t_pkey",
        "ALTER TABLE s.t DROP CONSTRAINT nosuch",
        "ALTER TABLE s.t DROP CONSTRAINT IF EXISTS t_n",
        "ALTER TABLE s.t DROP CONSTRAINT t_n CASCADE",
        "ALTER TABLE s.t DROP CONSTRAINT t_n RESTRICT",
    ];
    for sql in shapes {
        let (base, _g1) = new_core("sql4025-base");
        world(&base, "alice");
        let want = shown(&auto_as(&base, "alice", sql));
        let (core, _g2) = new_core("sql4025-tx");
        world(&core, "alice");
        let (mut session, mut txn) = begin_session(&core, None);
        assert_eq!(
            shown(&tx(&core, &mut session, &mut txn, sql)),
            want,
            "{sql}"
        );
        let _ = tx(&core, &mut session, &mut txn, "COMMIT");
        for table in ["s.t", "s.u", "s.c"] {
            assert_eq!(
                dump(&core, "alice", table),
                dump(&base, "alice", table),
                "{sql}"
            );
        }
    }
}

/// 改名の後は後続の DDL 以外が閉じ、`ROLLBACK TO` で戻る。COMMIT・ROLLBACK の後の状態も確かめる。
// tracked: #3782, #3693
#[test]
fn rename_state_and_savepoints() {
    let (core, _g) = new_core("sql4025-rename");
    world(&core, "alice");
    let (mut session, mut txn) = begin_session(&core, None);
    tx_ok(&core, &mut session, &mut txn, "SAVEPOINT before");
    tx_ok(&core, &mut session, &mut txn, "ALTER TABLE s.t RENAME TO u");
    tx_ok(&core, &mut session, &mut txn, "SAVEPOINT after");
    assert_eq!(
        tx_code(&core, &mut session, &mut txn, "SELECT id FROM s.u"),
        "0A000"
    );
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO after");
    assert_eq!(
        tx_code(&core, &mut session, &mut txn, "DROP TABLE s.u"),
        "0A000"
    );
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO after");
    assert_eq!(
        tx_code(&core, &mut session, &mut txn, "SELECT id FROM s.u"),
        "0A000"
    );
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO before");
    tx_ok(&core, &mut session, &mut txn, "SELECT id FROM s.t");
    tx_ok(&core, &mut session, &mut txn, "ALTER TABLE s.t RENAME TO u");
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(ids_of(&core, "alice", "s.u"), Ok(vec![1, 2, 3]));
    assert_eq!(ids_of(&core, "alice", "s.t"), Err("42P01".to_string()));

    let (mut s2, mut t2) = begin_session(&core, None);
    tx_ok(&core, &mut s2, &mut t2, "ALTER TABLE s.u RENAME TO w");
    tx_ok(&core, &mut s2, &mut t2, "ROLLBACK");
    assert_eq!(ids_of(&core, "alice", "s.u"), Ok(vec![1, 2, 3]));
    assert_eq!(ids_of(&core, "alice", "s.w"), Err("42P01".to_string()));
}

/// 改名の後、未修飾名が `search_path` 上の `public` の同名へ取り違えられず、`public` は無傷。
// tracked: #3782, #3693
#[test]
fn statements_after_rename_never_resolve_to_public() {
    let (core, _g) = new_core("sql4025-public");
    world(&core, "alice");
    auto_ok(&core, "CREATE TABLE u (id BIGINT PRIMARY KEY)");
    auto_ok(&core, "CREATE TABLE t (id BIGINT PRIMARY KEY)");
    let (mut session, mut txn) = begin_session(&core, Some("s, public"));
    tx_ok(&core, &mut session, &mut txn, "ALTER TABLE t RENAME TO u2");
    tx_ok(&core, &mut session, &mut txn, "SAVEPOINT sp");
    for sql in [
        "DROP TABLE u",
        "DROP TABLE t",
        "SELECT id FROM u",
        "SELECT id FROM t",
    ] {
        assert_eq!(
            tx_code(&core, &mut session, &mut txn, sql),
            "0A000",
            "{sql}"
        );
        tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO sp");
    }
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    assert_eq!(ids_of(&core, "alice", "u"), Ok(vec![]));
    assert_eq!(ids_of(&core, "alice", "t"), Ok(vec![]));
}

/// `DROP CONSTRAINT` の後は Tx が開いたままで、外した制約に縛られない。`ROLLBACK TO` で戻る。
#[test]
fn drop_constraint_keeps_following_statements_open() {
    let (core, _g) = new_core("sql4025-dropc");
    world(&core, "alice");
    let dup = "INSERT INTO s.t (id, body, n) VALUES (9, 'b1', 1) USING OPERATION_ID 'x9'";
    let big = "INSERT INTO s.t (id, body, n) VALUES (8, 'b8', 500) USING OPERATION_ID 'x8'";
    let (mut session, mut txn) = begin_session(&core, None);
    tx_ok(&core, &mut session, &mut txn, "SAVEPOINT sp");
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER TABLE s.t DROP CONSTRAINT t_body",
    );
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER TABLE s.t DROP CONSTRAINT t_n",
    );
    tx_ok(&core, &mut session, &mut txn, dup);
    tx_ok(&core, &mut session, &mut txn, big);
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO sp");
    assert_eq!(tx_code(&core, &mut session, &mut txn, dup), "23505");
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO sp");
    assert_eq!(tx_code(&core, &mut session, &mut txn, big), "23514");
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO sp");
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER TABLE s.t DROP CONSTRAINT t_body",
    );
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    auto_ok(&core, &dup.replace("'x9'", "'y9'"));
    let err = auto_as(&core, "alice", &big.replace("'x8'", "'y8'")).expect_err("t_n");
    assert_eq!(err.wire_code(), "23514");
}

/// 別セッションが確定した `DROP SCHEMA` の後は、基準と同じ SQLSTATE になる。
#[test]
fn dropped_schema_matches_autocommit() {
    for sql in [
        "ALTER TABLE s.t RENAME TO u",
        "ALTER TABLE s.t DROP CONSTRAINT t_n",
    ] {
        let (base, _g1) = new_core("sql4025-ds-base");
        world(&base, "alice");
        auto_ok(&base, "DROP SCHEMA s CASCADE");
        let want = shown(&auto_as(&base, "alice", sql));
        let (core, _g2) = new_core("sql4025-ds-tx");
        world(&core, "alice");
        let (mut session, mut txn) = begin_session(&core, None);
        auto_ok(&core, "DROP SCHEMA s CASCADE");
        assert_eq!(
            shown(&tx(&core, &mut session, &mut txn, sql)),
            want,
            "{sql}"
        );
    }
}

/// 他テナントの同名の表・制約の有無が、alice の結果にも文言にも現れず、他テナントは変わらない。
#[test]
fn three_tenants_do_not_leak() {
    for sql in [
        "ALTER TABLE s.t RENAME TO u",
        "ALTER TABLE s.t DROP CONSTRAINT t_body",
    ] {
        let (solo, _g0) = new_core("sql4025-solo");
        world(&solo, "alice");
        let (mut s0, mut t0) = begin_session(&solo, None);
        let alone = shown(&tx(&solo, &mut s0, &mut t0, sql));
        tx_ok(&solo, &mut s0, &mut t0, "COMMIT");

        let (core, _g) = new_core("sql4025-tenants");
        world(&core, "alice");
        for other in ["bob", "carol"] {
            world(&core, other);
            auto_ok_as(&core, other, "ALTER TABLE s.t RENAME TO u");
        }
        let snap = |c: &EngineCore| -> Vec<String> {
            ["bob", "carol"].iter().map(|o| dump(c, o, "s.u")).collect()
        };
        let before = snap(&core);
        let (mut s, mut t) = begin_session(&core, None);
        let got = shown(&tx(&core, &mut s, &mut t, sql));
        assert_eq!(got, alone, "{sql}");
        assert!(!got.contains('#'), "{sql}: {got}");
        tx_ok(&core, &mut s, &mut t, "COMMIT");
        assert_eq!(before, snap(&core), "{sql}");
        assert_eq!(
            dump(&core, "alice", "s.t"),
            dump(&solo, "alice", "s.t"),
            "{sql}"
        );
    }
}
