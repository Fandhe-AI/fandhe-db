//! 同じ明示 Tx で作った SCHEMA の配下へ表を作った後の SELECT・DML・EXPLAIN・`COPY` が簡易クエリで受理されること
//! （SQL-80・TABLE-27 のポインタ、Issue #4032。親 #3700。設計記録: `docs/design/explicit-transaction.md` の
//! 「#4032 の実装記録」）を、生バイトの wire クライアントで検証する結合テスト。psql 形の簡易クエリのコマンドタグと
//! ReadyForQuery の状態、拡張クエリの Execute の固定文言の `0A000`、未コミットの変更が他テナントから見えないことを固定する。

use crate::common;
use crate::temp_db;

use std::net::TcpStream;
use std::sync::Arc;

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::storage::Storage;

use common::*;

fn new_core() -> (Arc<EngineCore>, temp_db::CleanupGuard) {
    let path = temp_db::unique_db_path("sql4032-txn-schema-populated-wire");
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

/// 世界: 公開表 `t`（alice 2 行）。bob だけが同名の SCHEMA `s` と `s.t`（1 行）を持つ。
fn seed(alice: &mut TcpStream, bob: &mut TcpStream) {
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
    expect_tag(bob, "CREATE SCHEMA s;", "CREATE SCHEMA", b'I');
    expect_tag(
        bob,
        "CREATE TABLE s.t (id BIGINT PRIMARY KEY, body TEXT);",
        "CREATE TABLE",
        b'I',
    );
    expect_tag(
        bob,
        "INSERT INTO s.t (id, body) VALUES (1, 'bobs') USING OPERATION_ID 'b-seed';",
        "INSERT 0 1",
        b'I',
    );
}

/// 作成の後の SELECT・DML・EXPLAIN が `search_path` の先頭の `s.t` へ向かい、`public.t` と bob の `s.t` は変わらない。
/// COMMIT の後に alice の `s.t` にだけ確定する。
#[test]
fn populated_tx_accepts_select_dml_and_explain_over_the_wire() {
    let (core, _g) = new_core();
    let (mut alice, mut bob, mut carol) = connect_three(core);
    seed(&mut alice, &mut bob);

    expect_tag(&mut alice, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut alice, "CREATE SCHEMA s;", "CREATE SCHEMA", b'T');
    expect_tag(
        &mut alice,
        "CREATE TABLE s.t (id BIGINT PRIMARY KEY, body TEXT);",
        "CREATE TABLE",
        b'T',
    );
    expect_tag(&mut alice, "SET search_path = s, public;", "SET", b'T');
    assert_eq!(count_rows(&mut alice, "SELECT id FROM t LIMIT 100;"), 0);
    expect_tag(
        &mut alice,
        "INSERT INTO t (id, body) VALUES (3, 'c') USING OPERATION_ID 'a-w1';",
        "INSERT 0 1",
        b'T',
    );
    expect_tag(
        &mut alice,
        "UPDATE t SET body = 'u' WHERE id = 3;",
        "UPDATE 1",
        b'T',
    );
    assert!(count_rows(&mut alice, "EXPLAIN SELECT id FROM t;") > 0);
    assert_eq!(count_rows(&mut alice, "SELECT id FROM t LIMIT 100;"), 1);
    assert_eq!(
        count_rows(&mut alice, "SELECT id FROM public.t LIMIT 100;"),
        2
    );
    expect_tag(&mut alice, "DELETE FROM t WHERE id = 3;", "DELETE 1", b'T');
    expect_tag(
        &mut alice,
        "INSERT INTO t (id, body) VALUES (4, 'd') USING OPERATION_ID 'a-w2';",
        "INSERT 0 1",
        b'T',
    );
    // 別テナントから未コミットの変更は見えない。
    assert_eq!(count_rows(&mut bob, "SELECT id FROM s.t LIMIT 100;"), 1);
    assert_eq!(count_rows(&mut carol, "SELECT id FROM t LIMIT 100;"), 0);
    expect_tag(&mut alice, "COMMIT;", "COMMIT", b'I');
    assert_eq!(count_rows(&mut alice, "SELECT id FROM s.t LIMIT 100;"), 1);
    assert_eq!(
        count_rows(&mut alice, "SELECT id FROM public.t LIMIT 100;"),
        2
    );
    assert_eq!(count_rows(&mut bob, "SELECT id FROM s.t LIMIT 100;"), 1);
}

/// 拡張クエリの Execute は簡易クエリと同じく受理し、`search_path` の先頭の `s.t` の行だけを返す（Issue #4033）。
#[test]
fn populated_tx_extended_execute_is_accepted_over_the_wire() {
    let (core, _g) = new_core();
    let (mut alice, mut bob, _carol) = connect_three(core);
    seed(&mut alice, &mut bob);
    expect_tag(&mut alice, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut alice, "CREATE SCHEMA s;", "CREATE SCHEMA", b'T');
    expect_tag(
        &mut alice,
        "CREATE TABLE s.t (id BIGINT PRIMARY KEY, body TEXT);",
        "CREATE TABLE",
        b'T',
    );
    expect_tag(&mut alice, "SET search_path = s, public;", "SET", b'T');
    expect_tag(
        &mut alice,
        "INSERT INTO s.t (id, body) VALUES (42, 'x');",
        "INSERT 0 1",
        b'T',
    );
    send_length_prefixed_message(&mut alice, b'P', &parse_body("q1", "SELECT id FROM t", 0));
    send_length_prefixed_message(&mut alice, b'B', &bind_body("p1", "q1"));
    send_length_prefixed_message(&mut alice, b'E', &execute_body("p1", 0));
    send_length_prefixed_message(&mut alice, b'S', b"");
    let mut rows = 0;
    loop {
        let (kind, body) = read_message(&mut alice);
        match kind {
            b'E' => panic!("{}", String::from_utf8_lossy(&body)),
            b'D' => rows += 1,
            b'Z' => break,
            _ => {}
        }
    }
    assert_eq!(rows, 1);
}
