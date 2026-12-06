//! DDL を積んだ Tx の `RENAME TO`（表）の後の参照を、生バイトの wire クライアント越しに検証する
//! （SQL-80 のポインタ、Issue #3782。設計記録: `docs/design/explicit-transaction.md`「#3782 の実装記録」）。
//!
//! psql の `BEGIN; ALTER TABLE t RENAME TO u; SELECT ...` の形（簡易クエリ）と拡張クエリで、新名の読み書き・
//! 旧名の `42P01`・COMMIT の後の状態・他テナントの行が見えないことを固定する。

use crate::explain_ddl_wire::*;

fn seed(alice: &mut std::net::TcpStream) {
    expect_tag(
        alice,
        "CREATE TABLE t (id BIGINT PRIMARY KEY, body TEXT);",
        "CREATE TABLE",
        b'I',
    );
    expect_tag(
        alice,
        "INSERT INTO t (id, body) VALUES (1, 'a'), (2, 'b') USING OPERATION_ID 'w3782-a';",
        "INSERT 0 2",
        b'I',
    );
}

#[test]
fn psql_style_rename_then_read_write_commit() {
    let (core, _guard) = new_core("sql3782-wire");
    let (mut alice, mut bob, _carol) = connect_three(core);
    seed(&mut alice);
    expect_tag(
        &mut bob,
        "INSERT INTO t (id, body) VALUES (100, 'bob-secret') USING OPERATION_ID 'w3782-b';",
        "INSERT 0 1",
        b'I',
    );
    expect_tag(&mut alice, "BEGIN;", "BEGIN", b'T');
    expect_tag(
        &mut alice,
        "ALTER TABLE t RENAME TO u;",
        "ALTER TABLE",
        b'T',
    );
    let rows = simple(&mut alice, "SELECT id FROM u ORDER BY id;");
    assert_eq!(rows.rows.len(), 2, "{:?}", rows.rows);
    assert_eq!(rows.status, b'T');
    assert!(!rows.has("100") && !rows.has("secret"), "{:?}", rows.rows);
    expect_tag(
        &mut alice,
        "INSERT INTO u (id, body) VALUES (3, 'c') USING OPERATION_ID 'w3782-c';",
        "INSERT 0 1",
        b'T',
    );
    expect_error(&mut alice, "SELECT id FROM t;", "42P01", b'E');
    expect_tag(&mut alice, "ROLLBACK;", "ROLLBACK", b'I');
    // ROLLBACK の後は旧名のまま。他テナントの行も変わらない。
    assert_eq!(simple(&mut alice, "SELECT id FROM t;").rows.len(), 2);
    assert_eq!(simple(&mut bob, "SELECT id FROM t;").rows.len(), 1);
    expect_tag(&mut alice, "BEGIN;", "BEGIN", b'T');
    expect_tag(
        &mut alice,
        "ALTER TABLE t RENAME TO u;",
        "ALTER TABLE",
        b'T',
    );
    expect_tag(&mut alice, "COMMIT;", "COMMIT", b'I');
    assert_eq!(simple(&mut alice, "SELECT id FROM u;").rows.len(), 2);
    assert_eq!(simple(&mut bob, "SELECT id FROM u;").rows.len(), 1);
}

#[test]
fn extended_query_after_rename_rejects_the_old_name() {
    let (core, _guard) = new_core("sql3782-wire-ext");
    let (mut alice, _bob, _carol) = connect_three(core);
    seed(&mut alice);
    expect_tag(&mut alice, "BEGIN;", "BEGIN", b'T');
    expect_tag(
        &mut alice,
        "ALTER TABLE t RENAME TO u;",
        "ALTER TABLE",
        b'T',
    );
    let (_stage, code, _msg, status) = extended_error(&mut alice, "SELECT id FROM t");
    assert_eq!((code.as_str(), status), ("42P01", b'E'));
    expect_tag(&mut alice, "ROLLBACK;", "ROLLBACK", b'I');
}
