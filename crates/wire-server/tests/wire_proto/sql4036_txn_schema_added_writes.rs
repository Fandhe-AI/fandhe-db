//! 空の SCHEMA を足しただけの明示 Tx のデータ変更 CTE・`setval`/`lastval`・CTAS が wire 越しに受理されること
//! （SQL-63・SQL-52・SQL-80・TABLE-27 のポインタ、Issue #4036。親 #3700。設計記録: `docs/design/explicit-transaction.md`）を、
//! 生バイトの wire クライアントで検証する。コマンドタグ・ReadyForQuery の状態・COMMIT 後の確定・他テナントへの非越境を固定する。

use crate::common;
use crate::temp_db;

use std::net::TcpStream;
use std::sync::Arc;

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::storage::Storage;

use common::*;

fn new_core() -> (Arc<EngineCore>, temp_db::CleanupGuard) {
    let path = temp_db::unique_db_path("sql4036-txn-schema-added-wire");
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

/// `BEGIN; CREATE SCHEMA s;` の後のデータ変更 CTE・`setval`・`lastval`・CTAS が受理され、COMMIT の後に alice だけへ確定する。
#[test]
fn schema_added_tx_accepts_cte_setval_and_ctas_over_the_wire() {
    let (core, _g) = new_core();
    let (mut alice, mut bob, mut carol) = connect_three(core);
    seed(&mut alice, &mut bob, &mut carol);
    expect_tag(&mut alice, "CREATE SEQUENCE q;", "CREATE SEQUENCE", b'I');

    expect_tag(&mut alice, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut alice, "CREATE SCHEMA s;", "CREATE SCHEMA", b'T');
    expect_tag(&mut alice, "SET search_path = s, public;", "SET", b'T');
    assert_eq!(
        count_rows(
            &mut alice,
            "WITH x AS (INSERT INTO t (id, body) VALUES (10, 'n') RETURNING id) SELECT id FROM x;"
        ),
        1
    );
    assert_eq!(count_rows(&mut alice, "SELECT setval('q', 42);"), 1);
    expect_tag(
        &mut alice,
        "CREATE TABLE dst AS SELECT id FROM t;",
        "SELECT 3",
        b'T',
    );
    assert_eq!(count_rows(&mut alice, "SELECT id FROM s.dst LIMIT 100;"), 3);
    // 他テナントからは未コミットの変更も alice の表も見えない。
    assert_eq!(count_rows(&mut bob, "SELECT id FROM t LIMIT 100;"), 1);
    expect_tag(&mut alice, "COMMIT;", "COMMIT", b'I');
    assert_eq!(count_rows(&mut alice, "SELECT id FROM s.dst LIMIT 100;"), 3);
    assert_eq!(count_rows(&mut alice, "SELECT id FROM t LIMIT 100;"), 3);
    assert_eq!(count_rows(&mut bob, "SELECT id FROM t LIMIT 100;"), 1);
    assert_eq!(count_rows(&mut bob, "SELECT id FROM s.t LIMIT 100;"), 0);
    assert_eq!(count_rows(&mut carol, "SELECT id FROM t LIMIT 100;"), 1);
}

/// `current_schema()` を内側に持つ CTAS は固定の `0A000`（意図的な拒否）で、Tx は `E` になる。
// intentional: docs/design/explicit-transaction.md
#[test]
fn schema_function_inside_ctas_stays_closed_over_the_wire() {
    let (core, _g) = new_core();
    let (mut alice, mut bob, mut carol) = connect_three(core);
    seed(&mut alice, &mut bob, &mut carol);
    expect_tag(&mut alice, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut alice, "CREATE SCHEMA s;", "CREATE SCHEMA", b'T');
    expect_error(
        &mut alice,
        "CREATE TABLE dst AS SELECT current_schema() AS c;",
        "0A000",
        b'E',
    );
    expect_tag(&mut alice, "ROLLBACK;", "ROLLBACK", b'I');
}
