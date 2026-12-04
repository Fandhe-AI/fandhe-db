//! `dropped` の Tx（表・索引を DROP した明示 Tx）の簡易クエリ `COPY ... TO STDOUT`（SQL-80・WIRE-17・WIRE-20 の
//! ポインタ、Issue #3774。設計記録: `docs/design/explicit-transaction.md`「#3774 の実装記録」）を、生バイトの
//! wire クライアント越しに検証する結合テスト。psql 形（`CopyOutResponse`・`CopyData`・`CopyDone`・`CommandComplete`）、
//! `WITH` オプションのバイト列、複数文メッセージの暗黙 Tx、拡張クエリの `COPY TO`（`dropped` でも Issue #4046 で受理）を固定する。
//! `sql3773_txn_dropped_copy_from.rs` と同じ流儀。

use crate::common;
use crate::temp_db;

use std::net::TcpStream;
use std::sync::Arc;

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::storage::Storage;

use common::*;

fn new_core() -> (Arc<EngineCore>, temp_db::CleanupGuard) {
    let path = temp_db::unique_db_path("sql3774-txn-dropped-copy-from-wire");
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

fn connect(core: Arc<EngineCore>) -> TcpStream {
    let users_path = write_user_store_file(&[("alice", "tenant-a", "correct-horse")]);
    let addr = spawn_server_with_engine_ddl_users(&users_path, core, &["alice"]);
    authenticate_to_ready_for_query(addr, "alice", "correct-horse")
}

fn expect_tag(stream: &mut TcpStream, sql: &str, tag: &str, status: u8) {
    send_simple_query(stream, sql);
    assert_eq!(read_command_complete(stream), tag, "{sql}");
    assert_eq!(read_ready_for_query_status(stream), status, "{sql}");
}

/// 表 `t`・索引 `t_body`・別表 `u` を autocommit で作る。
fn seed(stream: &mut TcpStream) {
    expect_tag(
        stream,
        "CREATE TABLE t (id BIGINT PRIMARY KEY, body TEXT);",
        "CREATE TABLE",
        b'I',
    );
    expect_tag(stream, "CREATE TABLE u (k INTEGER);", "CREATE TABLE", b'I');
    expect_tag(
        stream,
        "CREATE INDEX t_body ON t (body);",
        "CREATE INDEX",
        b'I',
    );
}

/// `COPY ... TO STDOUT` の応答を読み、`CopyOutResponse`（形式・列数）・`CopyData` の連結・`CommandComplete` を返す。
fn read_copy_out(stream: &mut TcpStream, sql: &str) -> (u8, u16, Vec<u8>, String) {
    let (kind, body) = read_message(stream);
    assert_eq!(kind, b'H', "expected CopyOutResponse for {sql}");
    let format = body[0];
    let cols = u16::from_be_bytes([body[1], body[2]]);
    let mut data = Vec::new();
    loop {
        let (kind, body) = read_message(stream);
        match kind {
            b'd' => data.extend_from_slice(&body),
            b'c' => break,
            other => panic!("unexpected message {other} in {sql}"),
        }
    }
    let tag = read_command_complete(stream);
    (format, cols, data, tag)
}

fn copy_out(stream: &mut TcpStream, sql: &str, status: u8) -> (u8, u16, Vec<u8>, String) {
    send_simple_query(stream, sql);
    let r = read_copy_out(stream, sql);
    assert_eq!(read_ready_for_query_status(stream), status, "{sql}");
    r
}

fn seed_rows(stream: &mut TcpStream) {
    seed(stream);
    expect_tag(
        stream,
        "INSERT INTO t (id, body) VALUES (1, 'a') USING OPERATION_ID 'w3774-s1';",
        "INSERT 0 1",
        b'I',
    );
    expect_tag(
        stream,
        "INSERT INTO t (id, body) VALUES (2, 'b') USING OPERATION_ID 'w3774-s2';",
        "INSERT 0 1",
        b'I',
    );
}

/// psql 形: DROP の後の `COPY TO STDOUT` は `CopyOutResponse` で始まり、行のバイト列が出る。Tx は `T` のまま、COMMIT・ROLLBACK の後も同じ。
#[test]
fn psql_style_copy_to_after_drop_streams_rows() {
    for drop_sql in ["DROP INDEX t_body;", "DROP TABLE u;"] {
        for end in ["COMMIT", "ROLLBACK"] {
            let (core, _guard) = new_core();
            let mut stream = connect(core);
            seed_rows(&mut stream);
            expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
            send_simple_query(&mut stream, drop_sql);
            let _ = read_command_complete(&mut stream);
            assert_eq!(read_ready_for_query_status(&mut stream), b'T');
            let (format, cols, data, tag) = copy_out(&mut stream, "COPY t TO STDOUT;", b'T');
            assert_eq!((format, cols, tag.as_str()), (0, 2, "COPY 2"), "{drop_sql}");
            assert_eq!(data, b"1\ta\n2\tb\n", "{drop_sql}");
            let (_, cols, data, tag) = copy_out(&mut stream, "COPY t (id) TO STDOUT;", b'T');
            assert_eq!(
                (cols, tag.as_str(), data.as_slice()),
                (1, "COPY 2", &b"1\n2\n"[..])
            );
            expect_tag(&mut stream, &format!("{end};"), end, b'I');
            let (_, _, data, _) = copy_out(&mut stream, "COPY t TO STDOUT;", b'I');
            assert_eq!(data, b"1\ta\n2\tb\n", "{drop_sql} {end}");
        }
    }
}

/// `WITH (FORMAT csv, HEADER)` のバイト列と、同じ Tx で挿入した行が含まれること。
#[test]
fn csv_header_and_same_tx_rows_are_streamed() {
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    seed_rows(&mut stream);
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut stream, "DROP TABLE u;", "DROP TABLE", b'T');
    expect_tag(
        &mut stream,
        "INSERT INTO t (id, body) VALUES (3, 'c') USING OPERATION_ID 'w3774-s3';",
        "INSERT 0 1",
        b'T',
    );
    let (_, cols, data, tag) = copy_out(
        &mut stream,
        "COPY t TO STDOUT WITH (FORMAT csv, HEADER);",
        b'T',
    );
    assert_eq!((cols, tag.as_str()), (2, "COPY 3"));
    assert_eq!(data, b"id,body\n1,a\n2,b\n3,c\n");
    expect_tag(&mut stream, "ROLLBACK;", "ROLLBACK", b'I');
    let (_, _, data, tag) = copy_out(&mut stream, "COPY t TO STDOUT;", b'I');
    assert_eq!(
        (data.as_slice(), tag.as_str()),
        (&b"1\ta\n2\tb\n"[..], "COPY 2")
    );
}

/// 消えた表への `COPY TO` は `ErrorResponse 42P01`（`CopyOutResponse` を送らない）。Tx は `E`、`ROLLBACK TO` で復帰する。
#[test]
fn copy_to_the_dropped_table_is_42p01_and_recovers() {
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    seed_rows(&mut stream);
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut stream, "SAVEPOINT sp;", "SAVEPOINT", b'T');
    expect_tag(&mut stream, "DROP TABLE u;", "DROP TABLE", b'T');
    send_simple_query(&mut stream, "COPY u TO STDOUT;");
    expect_error_response_with_sqlstate(&mut stream, "42P01");
    assert_eq!(read_ready_for_query_status(&mut stream), b'E');
    expect_tag(&mut stream, "ROLLBACK TO sp;", "ROLLBACK", b'T');
    let (_, _, data, tag) = copy_out(&mut stream, "COPY u TO STDOUT;", b'T');
    assert_eq!((data.as_slice(), tag.as_str()), (&b""[..], "COPY 0"));
    expect_tag(&mut stream, "ROLLBACK;", "ROLLBACK", b'I');
}

/// 暗黙 Tx（複数文メッセージの最後が COPY。WIRE-20）: DROP と COPY が 1 つの原子的な単位で、出力の前に commit される。
#[test]
fn implicit_tx_drop_then_copy_to_is_atomic() {
    let (core, _guard) = new_core();
    let users_path = write_user_store_file(&[("alice", "tenant-a", "correct-horse")]);
    let addr = spawn_server_with_engine_ddl_users(&users_path, core, &["alice"]);
    let mut stream = authenticate_to_ready_for_query(addr, "alice", "correct-horse");
    seed_rows(&mut stream);
    send_simple_query(&mut stream, "DROP TABLE u; COPY t TO STDOUT;");
    assert_eq!(read_command_complete(&mut stream), "DROP TABLE");
    let (_, cols, data, tag) = read_copy_out(&mut stream, "implicit");
    assert_eq!(
        (cols, tag.as_str(), data.as_slice()),
        (2, "COPY 2", &b"1\ta\n2\tb\n"[..])
    );
    assert_eq!(read_ready_for_query_status(&mut stream), b'I');
    // 別接続から DROP が見える。
    let mut other = authenticate_to_ready_for_query(addr, "alice", "correct-horse");
    send_simple_query(&mut other, "SELECT k FROM u LIMIT 1;");
    expect_error_response_with_sqlstate(&mut other, "42P01");
    assert_eq!(read_ready_for_query_status(&mut other), b'I');
}

/// 暗黙 Tx で COPY が失敗（消えた表）すると、同じメッセージの DROP ごと消える。
#[test]
fn implicit_tx_failed_copy_to_rolls_back_the_drop() {
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    seed_rows(&mut stream);
    send_simple_query(&mut stream, "DROP TABLE u; COPY u TO STDOUT;");
    assert_eq!(read_command_complete(&mut stream), "DROP TABLE");
    expect_error_response_with_sqlstate(&mut stream, "42P01");
    assert_eq!(read_ready_for_query_status(&mut stream), b'I');
    // DROP も巻き戻っている。
    expect_tag(&mut stream, "DROP TABLE u;", "DROP TABLE", b'I');
}

/// 拡張クエリの `COPY TO`（`dropped`）は Issue #4046 で受理: `CopyOutResponse`・`CopyData` のバイト列・`CopyDone`・タグが
/// 簡易クエリと一致し、Tx は `T` のまま。
#[test]
fn extended_copy_to_after_drop_matches_the_simple_query() {
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    seed_rows(&mut stream);
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut stream, "DROP INDEX t_body;", "DROP INDEX", b'T');
    let simple = copy_out(&mut stream, "COPY t TO STDOUT;", b'T');
    send_length_prefixed_message(&mut stream, b'P', &parse_body("", "COPY t TO STDOUT", 0));
    send_length_prefixed_message(&mut stream, b'B', &bind_body("", ""));
    send_length_prefixed_message(&mut stream, b'E', &execute_body("", 0));
    send_length_prefixed_message(&mut stream, b'S', b"");
    let (kind, _) = read_message(&mut stream);
    assert_eq!(kind, b'1', "ParseComplete");
    let (kind, _) = read_message(&mut stream);
    assert_eq!(kind, b'2', "BindComplete");
    let extended = read_copy_out(&mut stream, "extended");
    assert_eq!(read_ready_for_query_status(&mut stream), b'T');
    assert_eq!(extended, simple);
    assert_eq!(extended.2, b"1\ta\n2\tb\n");
    assert_eq!(extended.3, "COPY 2");
    expect_tag(&mut stream, "ROLLBACK;", "ROLLBACK", b'I');
}
