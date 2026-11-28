//! DDL を積んだトランザクションでの `COPY` と `EXPLAIN`（SQL-80・WIRE-17・WIRE-20・WIRE-21 のポインタ、Issue #3550。
//! 設計記録: `docs/design/explicit-transaction.md`「明示トランザクション内の DDL の方式」・
//! `docs/design/wire-copy-protocol.md`）を、生バイトの wire クライアント越しに検証する結合テスト。
//!
//! psql の `BEGIN; CREATE TABLE ...; COPY t FROM STDIN` の形（簡易クエリ）が通り、COMMIT・ROLLBACK 後の行数が
//! 期待どおりになる。複数文メッセージの暗黙トランザクションでは COPY の失敗で表ごと消える（WIRE-20）。
//! 拡張クエリ（Parse・Bind・Execute）の COPY は、同じ Tx で作った表への Parse・Bind が通っても、DDL 済みの Tx では
//! `0A000`（Execute の入口 `arm_copy_target` が拒否する。受け皿は #3533）。

use crate::common;
use crate::temp_db;

use std::net::TcpStream;
use std::sync::Arc;

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::storage::Storage;

use common::*;

fn new_core() -> (Arc<EngineCore>, temp_db::CleanupGuard) {
    let path = temp_db::unique_db_path("sql3550-txn-explain-copy-wire");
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

/// DDL 権限を持つユーザー `alice`（`--ddl-allowed-users` 相当）で接続する。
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

fn expect_error(stream: &mut TcpStream, sql: &str, sqlstate: &str, status: u8) {
    send_simple_query(stream, sql);
    expect_error_response_with_sqlstate(stream, sqlstate);
    assert_eq!(read_ready_for_query_status(stream), status, "{sql}");
}

/// `SELECT id FROM <table>` の行数。
fn count_rows(stream: &mut TcpStream, table: &str) -> usize {
    send_simple_query(
        stream,
        &format!("SELECT id FROM {table} ORDER BY id LIMIT 10"),
    );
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

const CREATE_T: &str = "CREATE TABLE t (id BIGINT PRIMARY KEY, body TEXT);";

/// `COPY ... FROM STDIN` を送り、CopyInResponse → データ → CopyDone → 完了タグまで進める。
fn copy_in(stream: &mut TcpStream, sql: &str, data: &[u8], tag: &str, status: u8) {
    send_simple_query(stream, sql);
    let (kind, _) = read_message(stream);
    assert_eq!(kind, b'G', "expected CopyInResponse for {sql}");
    send_length_prefixed_message(stream, b'd', data);
    send_length_prefixed_message(stream, b'c', b"");
    assert_eq!(read_command_complete(stream), tag, "{sql}");
    assert_eq!(read_ready_for_query_status(stream), status, "{sql}");
}

#[test]
fn psql_style_create_table_then_copy_from_stdin_commits() {
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut stream, CREATE_T, "CREATE TABLE", b'T');
    expect_tag(
        &mut stream,
        "CREATE INDEX t_body ON t (body);",
        "CREATE INDEX",
        b'T',
    );
    copy_in(
        &mut stream,
        "COPY t (id, body) FROM STDIN USING OPERATION_ID 'w3550-1';",
        b"1\ta\n2\tb\n3\tc\n",
        "COPY 3",
        b'T',
    );
    // 同じ Tx の EXPLAIN。
    send_simple_query(&mut stream, "EXPLAIN SELECT id FROM t;");
    let _ = read_row_description(&mut stream);
    loop {
        let (kind, _) = read_message(&mut stream);
        if kind == b'Z' {
            break;
        }
    }
    assert_eq!(count_rows(&mut stream, "t"), 3);
    expect_tag(&mut stream, "COMMIT;", "COMMIT", b'I');
    assert_eq!(count_rows(&mut stream, "t"), 3);
}

#[test]
fn psql_style_create_table_then_copy_from_stdin_rolls_back() {
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut stream, CREATE_T, "CREATE TABLE", b'T');
    copy_in(
        &mut stream,
        "COPY t (id, body) FROM STDIN USING OPERATION_ID 'w3550-2';",
        b"1\ta\n",
        "COPY 1",
        b'T',
    );
    expect_tag(&mut stream, "ROLLBACK;", "ROLLBACK", b'I');
    expect_error(&mut stream, "SELECT id FROM t LIMIT 1;", "42P01", b'I');
}

/// 暗黙トランザクション（複数文メッセージの最後が COPY。WIRE-20）: DDL と COPY が 1 つの原子的な単位になる。
#[test]
fn implicit_transaction_message_ending_in_copy_after_ddl_commits_as_a_whole() {
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    send_simple_query(
        &mut stream,
        "CREATE TABLE t (id BIGINT PRIMARY KEY, body TEXT); COPY t (id, body) FROM STDIN USING OPERATION_ID 'w3550-3';",
    );
    assert_eq!(read_command_complete(&mut stream), "CREATE TABLE");
    let (kind, _) = read_message(&mut stream);
    assert_eq!(kind, b'G', "expected CopyInResponse");
    send_length_prefixed_message(&mut stream, b'd', b"1\ta\n2\tb\n");
    send_length_prefixed_message(&mut stream, b'c', b"");
    assert_eq!(read_command_complete(&mut stream), "COPY 2");
    assert_eq!(read_ready_for_query_status(&mut stream), b'I');
    assert_eq!(count_rows(&mut stream, "t"), 2);
}

/// 暗黙トランザクションで COPY が失敗（一意違反）すると、同じメッセージで作った表ごと消える。
#[test]
fn implicit_transaction_message_rolls_back_the_table_when_copy_fails() {
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    send_simple_query(
        &mut stream,
        "CREATE TABLE t (id BIGINT PRIMARY KEY, body TEXT); COPY t (id, body) FROM STDIN USING OPERATION_ID 'w3550-4';",
    );
    assert_eq!(read_command_complete(&mut stream), "CREATE TABLE");
    let (kind, _) = read_message(&mut stream);
    assert_eq!(kind, b'G', "expected CopyInResponse");
    send_length_prefixed_message(&mut stream, b'd', b"1\ta\n1\tb\n");
    send_length_prefixed_message(&mut stream, b'c', b"");
    expect_error_response_with_sqlstate(&mut stream, "23505");
    assert_eq!(read_ready_for_query_status(&mut stream), b'I');
    expect_error(&mut stream, "SELECT id FROM t LIMIT 1;", "42P01", b'I');
}

/// `COPY ... TO STDOUT` の結果とタグ（DDL 済みの Tx の未 commit 行）。
#[test]
fn copy_to_stdout_after_ddl_returns_uncommitted_rows() {
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut stream, CREATE_T, "CREATE TABLE", b'T');
    expect_tag(
        &mut stream,
        "INSERT INTO t (id, body) VALUES (1, 'a') USING OPERATION_ID 'w3550-5';",
        "INSERT 0 1",
        b'T',
    );
    send_simple_query(&mut stream, "COPY t TO STDOUT;");
    let (kind, _) = read_message(&mut stream);
    assert_eq!(kind, b'H', "expected CopyOutResponse");
    let mut data_rows = 0;
    loop {
        let (kind, _) = read_message(&mut stream);
        match kind {
            b'd' => data_rows += 1,
            b'c' => break,
            other => panic!("unexpected message {}", other as char),
        }
    }
    assert_eq!(data_rows, 1);
    assert_eq!(read_command_complete(&mut stream), "COPY 1");
    assert_eq!(read_ready_for_query_status(&mut stream), b'T');
    expect_tag(&mut stream, "ROLLBACK;", "ROLLBACK", b'I');
}

/// 拡張クエリ（Parse・Bind・Execute）の COPY は DDL 済みの Tx で `0A000`（CopyInResponse を送らない）。
// tracked: #3533
#[test]
fn extended_query_copy_after_ddl_is_rejected_with_0a000() {
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    // 確定済みの表に対して DDL（索引）を積んだ Tx で確かめる。同じ Tx で作った表への COPY も、Parse・Bind は
    // 重ね見で通る（#3551）が、Execute の入口（`arm_copy_target`）が同じく `0A000` にする
    // （下の `extended_query_copy_into_a_table_created_in_the_tx_is_rejected_with_0a000`。受け皿は #3533）。
    expect_tag(&mut stream, CREATE_T, "CREATE TABLE", b'I');
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(
        &mut stream,
        "CREATE INDEX t_body ON t (body);",
        "CREATE INDEX",
        b'T',
    );
    send_length_prefixed_message(
        &mut stream,
        b'P',
        &parse_body(
            "",
            "COPY t (id, body) FROM STDIN USING OPERATION_ID 'w3550-6'",
            0,
        ),
    );
    send_length_prefixed_message(&mut stream, b'B', &bind_body("", ""));
    send_length_prefixed_message(&mut stream, b'E', &execute_body("", 0));
    send_length_prefixed_message(&mut stream, b'S', b"");
    let mut saw_0a000 = false;
    let status;
    loop {
        let (kind, body) = read_message(&mut stream);
        match kind {
            b'G' => panic!("CopyInResponse must not be sent after DDL on the extended path"),
            b'E' => {
                saw_0a000 |= String::from_utf8_lossy(&body).contains("0A000");
            }
            b'Z' => {
                status = body[0];
                break;
            }
            _ => {}
        }
    }
    assert!(saw_0a000, "expected a 0A000 error");
    assert_eq!(status, b'E', "the transaction must be failed");
    expect_tag(&mut stream, "ROLLBACK;", "ROLLBACK", b'I');
}

/// 同じ Tx で作った表への拡張クエリの COPY も `0A000`（#3551 で Parse・Bind は通るが、Execute の入口が拒否する。
/// CopyInResponse を送らない）。
// tracked: #3533
#[test]
fn extended_query_copy_into_a_table_created_in_the_tx_is_rejected_with_0a000() {
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut stream, CREATE_T, "CREATE TABLE", b'T');
    send_length_prefixed_message(
        &mut stream,
        b'P',
        &parse_body(
            "",
            "COPY t (id, body) FROM STDIN USING OPERATION_ID 'w3551-1'",
            0,
        ),
    );
    send_length_prefixed_message(&mut stream, b'B', &bind_body("", ""));
    send_length_prefixed_message(&mut stream, b'E', &execute_body("", 0));
    send_length_prefixed_message(&mut stream, b'S', b"");
    let mut saw_0a000 = false;
    let status;
    loop {
        let (kind, body) = read_message(&mut stream);
        match kind {
            b'G' => panic!("CopyInResponse must not be sent after DDL on the extended path"),
            b'E' => {
                saw_0a000 |= String::from_utf8_lossy(&body).contains("0A000");
            }
            b'Z' => {
                status = body[0];
                break;
            }
            _ => {}
        }
    }
    assert!(saw_0a000, "expected a 0A000 error");
    assert_eq!(status, b'E', "the transaction must be failed");
    expect_tag(&mut stream, "ROLLBACK;", "ROLLBACK", b'I');
}
