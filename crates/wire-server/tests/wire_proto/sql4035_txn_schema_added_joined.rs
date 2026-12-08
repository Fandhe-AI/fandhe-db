//! 空の SCHEMA を足しただけの明示 Tx（`BEGIN; CREATE SCHEMA s; ...`）の結合 DML（`UPDATE ... FROM`・`DELETE ... USING`・
//! `MERGE`）が wire 越しに受理されること（SQL-80・TABLE-27 のポインタ、Issue #4035。親 #3700。設計記録:
//! `docs/design/explicit-transaction.md`）を、生バイトの wire クライアントで検証する結合テスト。3 接続（alice・bob・carol）。
//! コマンドタグと ReadyForQuery の状態、SCHEMA 配下に表を作った後の固定文言の `0A000`、別テナントの非観測を固定する。

use crate::common;
use crate::temp_db;

use std::net::TcpStream;
use std::sync::Arc;

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::storage::Storage;

use common::*;

fn new_core() -> (Arc<EngineCore>, temp_db::CleanupGuard) {
    let path = temp_db::unique_db_path("sql4035-txn-schema-joined-wire");
    let guard = temp_db::CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    (
        Arc::new(EngineCore::from_storage(
            storage,
            Box::new(CpuScalarProvider),
        )),
        guard,
    )
}

fn connect_three(core: Arc<EngineCore>) -> (TcpStream, TcpStream, TcpStream) {
    let users_path = write_user_store_file(&[
        ("alice", "tenant-a", "correct-horse"),
        ("bob", "tenant-b", "battery-staple"),
        ("carol", "tenant-c", "staple-battery"),
    ]);
    let addr = spawn_server_with_engine_ddl_users(&users_path, core, &["alice", "bob", "carol"]);
    (
        authenticate_to_ready_for_query(addr, "alice", "correct-horse"),
        authenticate_to_ready_for_query(addr, "bob", "battery-staple"),
        authenticate_to_ready_for_query(addr, "carol", "staple-battery"),
    )
}

fn expect_tag(stream: &mut TcpStream, sql: &str, tag: &str, status: u8) {
    send_simple_query(stream, sql);
    assert_eq!(read_command_complete(stream), tag, "{sql}");
    assert_eq!(read_ready_for_query_status(stream), status, "{sql}");
}

fn expect_error(stream: &mut TcpStream, sql: &str, sqlstate: &str, status: u8) {
    send_simple_query(stream, sql);
    expect_error_response_with_sqlstate(stream, sqlstate);
    assert_eq!(read_ready_for_query_status(stream), status, "{sql}");
}

fn count_rows(stream: &mut TcpStream, sql: &str) -> usize {
    send_simple_query(stream, sql);
    let _ = read_row_description(stream);
    let mut n = 0;
    loop {
        let (kind, _) = read_message(stream);
        match kind {
            b'D' => n += 1,
            b'C' => {}
            b'Z' => return n,
            other => panic!("unexpected message {other}"),
        }
    }
}

/// 世界: 公開表 `t`（alice 2 行・bob 1 行・carol 1 行。行はテナントごと）。bob だけが同名の SCHEMA `s` と `s.t` を持つ。
fn seed(alice: &mut TcpStream, bob: &mut TcpStream, carol: &mut TcpStream) {
    expect_tag(
        alice,
        "CREATE TABLE t (id BIGINT PRIMARY KEY, body TEXT);",
        "CREATE TABLE",
        b'I',
    );
    expect_tag(
        alice,
        "INSERT INTO t (id, body) VALUES (1, 'a'), (2, 'b') USING OPERATION_ID 'a-seed';",
        "INSERT 0 2",
        b'I',
    );
    expect_tag(
        alice,
        "CREATE TABLE u (id BIGINT PRIMARY KEY, body TEXT);",
        "CREATE TABLE",
        b'I',
    );
    expect_tag(
        alice,
        "INSERT INTO u (id, body) VALUES (1, 'u1'), (2, 'u2'), (3, 'u3') USING OPERATION_ID 'a-seed-u';",
        "INSERT 0 3",
        b'I',
    );
    expect_tag(
        bob,
        "INSERT INTO t (id, body) VALUES (1, 'bob') USING OPERATION_ID 'b-seed';",
        "INSERT 0 1",
        b'I',
    );
    expect_tag(
        carol,
        "INSERT INTO t (id, body) VALUES (1, 'carol') USING OPERATION_ID 'c-seed';",
        "INSERT 0 1",
        b'I',
    );
    expect_tag(bob, "CREATE SCHEMA s;", "CREATE SCHEMA", b'I');
    expect_tag(
        bob,
        "CREATE TABLE s.t (id BIGINT PRIMARY KEY, body TEXT);",
        "CREATE TABLE",
        b'I',
    );
}

/// 結合 DML は受理され、未コミットの変更は他テナントから見えず、COMMIT の後に alice にだけ確定する。
#[test]
fn schema_added_tx_accepts_joined_dml_over_the_wire() {
    let (core, _g) = new_core();
    let (mut alice, mut bob, mut carol) = connect_three(core);
    seed(&mut alice, &mut bob, &mut carol);

    expect_tag(&mut alice, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut alice, "CREATE SCHEMA s;", "CREATE SCHEMA", b'T');
    expect_tag(
        &mut alice,
        "UPDATE t SET body = u.body FROM u WHERE t.id = u.id;",
        "UPDATE 2",
        b'T',
    );
    expect_tag(
        &mut alice,
        "MERGE INTO t USING u ON t.id = u.id WHEN NOT MATCHED THEN INSERT (id, body) VALUES (u.id, u.body);",
        "MERGE 1",
        b'T',
    );
    expect_tag(
        &mut alice,
        "DELETE FROM t USING u WHERE t.id = u.id AND u.id = 2;",
        "DELETE 1",
        b'T',
    );
    send_simple_query(
        &mut alice,
        "EXPLAIN DELETE FROM t USING u WHERE t.id = u.id;",
    );
    let _ = read_row_description(&mut alice);
    loop {
        let (kind, _) = read_message(&mut alice);
        if kind == b'Z' {
            break;
        }
    }
    assert_eq!(count_rows(&mut alice, "SELECT id FROM t LIMIT 100;"), 2);
    assert_eq!(count_rows(&mut bob, "SELECT id FROM t LIMIT 100;"), 1);
    assert_eq!(count_rows(&mut carol, "SELECT id FROM t LIMIT 100;"), 1);
    expect_tag(&mut alice, "COMMIT;", "COMMIT", b'I');
    assert_eq!(count_rows(&mut alice, "SELECT id FROM t LIMIT 100;"), 2);
    assert_eq!(count_rows(&mut bob, "SELECT id FROM t LIMIT 100;"), 1);
    assert_eq!(count_rows(&mut carol, "SELECT id FROM t LIMIT 100;"), 1);
}

/// SCHEMA 配下に表を作った後（populated）の結合 DML は固定文言の `0A000` で、Tx は `E` になる。
// intentional: docs/design/explicit-transaction.md
#[test]
fn populated_schema_tx_rejects_joined_dml_over_the_wire() {
    let (core, _g) = new_core();
    let (mut alice, mut bob, mut carol) = connect_three(core);
    seed(&mut alice, &mut bob, &mut carol);

    expect_tag(&mut alice, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut alice, "CREATE SCHEMA s;", "CREATE SCHEMA", b'T');
    expect_tag(
        &mut alice,
        "CREATE TABLE s.x (k INTEGER);",
        "CREATE TABLE",
        b'T',
    );
    expect_error(
        &mut alice,
        "UPDATE t SET body = u.body FROM u WHERE t.id = u.id;",
        "0A000",
        b'E',
    );
    expect_tag(&mut alice, "ROLLBACK;", "ROLLBACK", b'I');
    assert_eq!(count_rows(&mut alice, "SELECT id FROM t LIMIT 100;"), 2);
}
