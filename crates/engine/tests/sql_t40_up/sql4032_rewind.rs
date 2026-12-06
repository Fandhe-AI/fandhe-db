//! 同じ Tx で作った SCHEMA の配下へ表を作った後の巻き戻し（SQL-80・TABLE-27 のポインタ、Issue #4032。親 #3700）の結合テスト。
//! COMMIT・ROLLBACK と、DDL の前後の `ROLLBACK TO` の後の簡易クエリの結果を、Tx の中と終端後の autocommit の両方で固定する。

use crate::sql4032_common::*;

const PUB: &str = "rows [[SignedInteger(1), Text(\"a\")], [SignedInteger(2), Text(\"b\")]]";

/// 作成の後の簡易クエリは `s.t` へ向かい、COMMIT の後に確定する。`public.t` は変わらない。
#[test]
fn commit_publishes_the_writes_to_the_new_schema_only() {
    let (core, _g) = base_world("sql4032-commit", true);
    let mut s = session_for("alice");
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    tx_ok(&core, &mut s, &mut txn, "CREATE SCHEMA s");
    tx_ok(
        &core,
        &mut s,
        &mut txn,
        &format!("CREATE TABLE s.t {T_DEF}"),
    );
    tx_ok(&core, &mut s, &mut txn, PATH_FIRST);
    tx_ok(
        &core,
        &mut s,
        &mut txn,
        "INSERT INTO t (id, body) VALUES (7, 'w')",
    );
    let v = verdict(&tx_as(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "SELECT id, body FROM t",
    ));
    assert_eq!(v, "rows [[SignedInteger(7), Text(\"w\")]]");
    tx_ok(&core, &mut s, &mut txn, "COMMIT");
    assert_eq!(
        read(&core, "alice", "SELECT id, body FROM s.t"),
        "rows [[SignedInteger(7), Text(\"w\")]]"
    );
    assert_eq!(
        read(&core, "alice", "SELECT id, body FROM public.t ORDER BY id"),
        PUB
    );
}

/// ROLLBACK は書き込みごと消し、同じ名前を別の定義で作り直しても古い行が現れない。
#[test]
fn rollback_leaves_nothing_and_recreation_starts_empty() {
    let (core, _g) = base_world("sql4032-rollback", true);
    let mut s = session_for("alice");
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    tx_ok(&core, &mut s, &mut txn, "CREATE SCHEMA s");
    tx_ok(
        &core,
        &mut s,
        &mut txn,
        &format!("CREATE TABLE s.t {T_DEF}"),
    );
    tx_ok(&core, &mut s, &mut txn, PATH_FIRST);
    tx_ok(
        &core,
        &mut s,
        &mut txn,
        "INSERT INTO t (id, body) VALUES (7, 'w')",
    );
    tx_ok(&core, &mut s, &mut txn, "ROLLBACK");
    assert!(read(&core, "alice", "SELECT id FROM s.t").starts_with("3F000|"));
    auto(&core, "alice", "CREATE SCHEMA s");
    auto(
        &core,
        "alice",
        "CREATE TABLE s.t (id BIGINT PRIMARY KEY, other TEXT)",
    );
    assert_eq!(read(&core, "alice", "SELECT id, other FROM s.t"), "rows []");
    assert_eq!(
        read(&core, "alice", "SELECT id, body FROM public.t ORDER BY id"),
        PUB
    );
}

/// `ROLLBACK TO` の位置 3 つ（CREATE SCHEMA の前・作成の前・作成の後）の後の簡易クエリは、巻き戻した状態のオラクルと一致する。
#[test]
fn rollback_to_each_position_matches_the_resulting_state() {
    let (core, _g) = base_world("sql4032-rbto", true);
    let mut s = session_for("alice");
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    tx_ok(&core, &mut s, &mut txn, "SAVEPOINT a");
    tx_ok(&core, &mut s, &mut txn, "CREATE SCHEMA s");
    tx_ok(&core, &mut s, &mut txn, "SAVEPOINT b");
    tx_ok(
        &core,
        &mut s,
        &mut txn,
        &format!("CREATE TABLE s.t {T_DEF}"),
    );
    tx_ok(&core, &mut s, &mut txn, "SAVEPOINT c");
    tx_ok(&core, &mut s, &mut txn, PATH_FIRST);
    tx_ok(
        &core,
        &mut s,
        &mut txn,
        "INSERT INTO t (id, body) VALUES (7, 'w')",
    );
    // 作成の後の位置: `s.t` は残るが行は消える。
    tx_ok(&core, &mut s, &mut txn, "ROLLBACK TO c");
    // `SET` も巻き戻るので、経路を入れ直す。
    tx_ok(&core, &mut s, &mut txn, PATH_FIRST);
    let v = verdict(&tx_as(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "SELECT id, body FROM t",
    ));
    assert_eq!(v, "rows []");
    // 作成の前の位置: `s` は空で `t` は `public.t`。
    tx_ok(&core, &mut s, &mut txn, "ROLLBACK TO b");
    let v = verdict(&tx_as(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "SELECT id, body FROM t ORDER BY id",
    ));
    assert_eq!(v, PUB);
    // CREATE SCHEMA の前の位置: `s` が無く、検索経路の先頭が飛ばされて `public.t`。
    tx_ok(&core, &mut s, &mut txn, "ROLLBACK TO a");
    let v = verdict(&tx_as(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "SELECT id, body FROM t ORDER BY id",
    ));
    assert_eq!(v, PUB);
    tx_ok(&core, &mut s, &mut txn, "COMMIT");
    assert!(read(&core, "alice", "SELECT id FROM s.t").starts_with("3F000|"));
    assert_eq!(
        read(&core, "alice", "SELECT id, body FROM t ORDER BY id"),
        PUB
    );
}
