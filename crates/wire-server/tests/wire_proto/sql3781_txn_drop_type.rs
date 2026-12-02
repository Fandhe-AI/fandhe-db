//! `public` の ENUM 型の `DROP TYPE` を積んだ明示 Tx・暗黙 Tx（SQL-80・WIRE-20 のポインタ、
//! Issue #3781。設計記録: `docs/design/explicit-transaction.md`「#3781 の実装記録」）の、生バイトの wire クライアント
//! 越しの結合テスト。psql 形（`;` 付きの 1 文ずつの送信）の ReadyForQuery の状態（`T`・`E`・`I`）、暗黙 Tx、
//! 簡易クエリの `COPY`、拡張クエリの Execute、`EXPLAIN` を固定する。`sql3780_txn_drop_owned_sequence.rs` と同じ流儀。

use crate::common;
use crate::temp_db;

use std::net::TcpStream;
use std::sync::Arc;

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::storage::Storage;

use common::*;

fn new_core() -> (Arc<EngineCore>, temp_db::CleanupGuard) {
    let path = temp_db::unique_db_path("sql3781-txn-drop-type-wire");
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

fn expect_tag(stream: &mut TcpStream, sql: &str, tag: &str, status: u8) {
    send_simple_query(stream, sql);
    assert_eq!(read_command_complete(stream), tag, "{sql}");
    assert_eq!(read_ready_for_query_status(stream), status, "{sql}");
}

/// 型 `mood`（依存なし）・別の型 `mood2` の列を持つ表 `u`（2 行）を autocommit で作る。
fn seed(core: Arc<EngineCore>) -> (std::net::SocketAddr, TcpStream) {
    let users_path = write_user_store_file(&[("alice", "tenant-a", "correct-horse")]);
    let addr = spawn_server_with_engine_ddl_users(&users_path, core, &["alice"]);
    let mut stream = authenticate_to_ready_for_query(addr, "alice", "correct-horse");
    expect_tag(
        &mut stream,
        "CREATE TYPE mood AS ENUM ('a', 'b');",
        "CREATE TYPE",
        b'I',
    );
    expect_tag(
        &mut stream,
        "CREATE TYPE mood2 AS ENUM ('x', 'y');",
        "CREATE TYPE",
        b'I',
    );
    expect_tag(
        &mut stream,
        "CREATE TABLE u (id INTEGER PRIMARY KEY, c mood2);",
        "CREATE TABLE",
        b'I',
    );
    expect_tag(
        &mut stream,
        "INSERT INTO u (id, c) VALUES (1, 'x'), (2, 'y');",
        "INSERT 0 2",
        b'I',
    );
    (addr, stream)
}

/// psql 形: DROP の後の他の型の列の書き込みは通り（`T`）、消えた型の参照は `42704`（`E`）。
#[test]
fn psql_shape_drop_then_writes_then_failure_then_rollback() {
    let (core, _guard) = new_core();
    let (_addr, mut stream) = seed(core);
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut stream, "DROP TYPE mood;", "DROP TYPE", b'T');
    expect_tag(
        &mut stream,
        "INSERT INTO u (id, c) VALUES (3, 'x');",
        "INSERT 0 1",
        b'T',
    );
    send_simple_query(&mut stream, "CREATE TABLE t (c mood);");
    expect_error_response_with_sqlstate(&mut stream, "42704");
    assert_eq!(read_ready_for_query_status(&mut stream), b'E');
    expect_tag(&mut stream, "ROLLBACK;", "ROLLBACK", b'I');
    // 巻き戻して型が戻っている。
    expect_tag(
        &mut stream,
        "CREATE TABLE t (c mood);",
        "CREATE TABLE",
        b'I',
    );
}

/// 同じ Tx で型を作り直すと新しい定義で表が作れる。COMMIT の後に公開される。
#[test]
fn recreate_in_the_same_tx_then_commit() {
    let (core, _guard) = new_core();
    let (_addr, mut stream) = seed(core);
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut stream, "DROP TYPE mood;", "DROP TYPE", b'T');
    expect_tag(
        &mut stream,
        "CREATE TYPE mood AS ENUM ('z', 'y');",
        "CREATE TYPE",
        b'T',
    );
    expect_tag(
        &mut stream,
        "CREATE TABLE t (c mood);",
        "CREATE TABLE",
        b'T',
    );
    expect_tag(
        &mut stream,
        "INSERT INTO t (c) VALUES ('z');",
        "INSERT 0 1",
        b'T',
    );
    send_simple_query(&mut stream, "INSERT INTO t (c) VALUES ('a');");
    expect_error_response_with_sqlstate(&mut stream, "22P02");
    assert_eq!(read_ready_for_query_status(&mut stream), b'E');
    expect_tag(&mut stream, "ROLLBACK;", "ROLLBACK", b'I');

    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut stream, "DROP TYPE mood;", "DROP TYPE", b'T');
    expect_tag(
        &mut stream,
        "CREATE TYPE mood AS ENUM ('z', 'y');",
        "CREATE TYPE",
        b'T',
    );
    expect_tag(&mut stream, "COMMIT;", "COMMIT", b'I');
    expect_tag(
        &mut stream,
        "CREATE TABLE t (c mood);",
        "CREATE TABLE",
        b'I',
    );
    send_simple_query(&mut stream, "INSERT INTO t (c) VALUES ('a');");
    expect_error_response_with_sqlstate(&mut stream, "22P02");
    assert_eq!(read_ready_for_query_status(&mut stream), b'I');
}

/// 暗黙 Tx（複数文メッセージ）: DROP の後の INSERT が同じ単位で commit される。
#[test]
fn implicit_tx_drop_then_insert_is_atomic() {
    let (core, _guard) = new_core();
    let (addr, mut stream) = seed(core);
    send_simple_query(
        &mut stream,
        "DROP TYPE mood; INSERT INTO u (id, c) VALUES (9, 'y');",
    );
    assert_eq!(read_command_complete(&mut stream), "DROP TYPE");
    assert_eq!(read_command_complete(&mut stream), "INSERT 0 1");
    assert_eq!(read_ready_for_query_status(&mut stream), b'I');
    let mut other = authenticate_to_ready_for_query(addr, "alice", "correct-horse");
    send_simple_query(&mut other, "CREATE TABLE t (c mood);");
    expect_error_response_with_sqlstate(&mut other, "42704");
    assert_eq!(read_ready_for_query_status(&mut other), b'I');
}

/// 簡易クエリの `COPY u TO STDOUT` は受理される（`CopyOutResponse` から `CommandComplete`、状態は `T`）。
#[test]
fn simple_copy_to_after_drop_is_accepted() {
    let (core, _guard) = new_core();
    let (_addr, mut stream) = seed(core);
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut stream, "DROP TYPE mood;", "DROP TYPE", b'T');
    send_simple_query(&mut stream, "COPY u TO STDOUT;");
    let (kind, _) = read_message(&mut stream);
    assert_eq!(kind, b'H', "CopyOutResponse");
    let mut data = Vec::new();
    loop {
        let (kind, body) = read_message(&mut stream);
        match kind {
            b'd' => data.extend_from_slice(&body),
            b'c' => break,
            other => panic!("unexpected message {other}"),
        }
    }
    assert_eq!(data, b"1\tx\n2\ty\n");
    assert_eq!(read_command_complete(&mut stream), "COPY 2");
    assert_eq!(read_ready_for_query_status(&mut stream), b'T');
    expect_tag(&mut stream, "ROLLBACK;", "ROLLBACK", b'I');
}

/// `EXPLAIN` は受理される（行を返す。状態は `T`）。
#[test]
fn explain_after_drop_is_accepted() {
    let (core, _guard) = new_core();
    let (_addr, mut stream) = seed(core);
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut stream, "DROP TYPE mood;", "DROP TYPE", b'T');
    send_simple_query(&mut stream, "EXPLAIN SELECT id, c FROM u;");
    let (kind, _) = read_message(&mut stream);
    assert_eq!(kind, b'T', "RowDescription");
    loop {
        let (kind, _) = read_message(&mut stream);
        match kind {
            b'D' => {}
            b'C' => break,
            other => panic!("unexpected message {other}"),
        }
    }
    assert_eq!(read_ready_for_query_status(&mut stream), b'T');
    expect_tag(&mut stream, "ROLLBACK;", "ROLLBACK", b'I');
}

/// 拡張クエリ: DROP の後の Parse・Bind・Execute は受理される。
#[test]
fn extended_execute_after_drop_is_accepted() {
    let (core, _guard) = new_core();
    let (_addr, mut stream) = seed(core);
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut stream, "DROP TYPE mood;", "DROP TYPE", b'T');
    send_length_prefixed_message(
        &mut stream,
        b'P',
        &parse_body("", "INSERT INTO u (id, c) VALUES (7, 'x')", 0),
    );
    send_length_prefixed_message(&mut stream, b'B', &bind_body("", ""));
    send_length_prefixed_message(&mut stream, b'E', &execute_body("", 0));
    send_length_prefixed_message(&mut stream, b'S', b"");
    let (kind, _) = read_message(&mut stream);
    assert_eq!(kind, b'1', "ParseComplete");
    let (kind, _) = read_message(&mut stream);
    assert_eq!(kind, b'2', "BindComplete");
    assert_eq!(read_command_complete(&mut stream), "INSERT 0 1");
    assert_eq!(read_ready_for_query_status(&mut stream), b'T');
    expect_tag(&mut stream, "ROLLBACK;", "ROLLBACK", b'I');
}
