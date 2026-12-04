//! `dropped` の Tx（表・索引を DROP した明示 Tx）の簡易クエリ `COPY ... FROM STDIN`（SQL-80・WIRE-17・WIRE-20 の
//! ポインタ、Issue #3773。設計記録: `docs/design/explicit-transaction.md`「#3773 の実装記録」）を、生バイトの
//! wire クライアント越しに検証する結合テスト。psql 形（`CopyInResponse`・`CopyData`・`CopyDone`・`CopyFail`）、
//! 複数文メッセージの暗黙 Tx、拡張クエリの `COPY FROM`（`dropped` でも Issue #4046 で受理）を固定する。
//! `sql3770_txn_dropped_insert_triggers.rs` と同じ流儀。

use crate::common;
use crate::temp_db;

use std::net::TcpStream;
use std::sync::Arc;

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::storage::Storage;

use common::*;

fn new_core() -> (Arc<EngineCore>, temp_db::CleanupGuard) {
    let path = temp_db::unique_db_path("sql3773-txn-dropped-copy-from-wire");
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

/// `COPY ... FROM STDIN` を送り、`CopyInResponse` → データ → `CopyDone` → 完了タグまで進める。
fn copy_in(stream: &mut TcpStream, sql: &str, data: &[u8], tag: &str, status: u8) {
    send_simple_query(stream, sql);
    let (kind, _) = read_message(stream);
    assert_eq!(kind, b'G', "expected CopyInResponse for {sql}");
    send_length_prefixed_message(stream, b'd', data);
    send_length_prefixed_message(stream, b'c', b"");
    assert_eq!(read_command_complete(stream), tag, "{sql}");
    assert_eq!(read_ready_for_query_status(stream), status, "{sql}");
}

/// psql 形: DROP の後の `COPY FROM STDIN` は `CopyInResponse` で始まり、COMMIT の後に行が残る。ROLLBACK では残らない。
#[test]
fn psql_style_copy_from_after_drop_commits_and_rolls_back() {
    for drop_sql in ["DROP INDEX t_body;", "DROP TABLE u;"] {
        for end in ["COMMIT", "ROLLBACK"] {
            let (core, _guard) = new_core();
            let mut stream = connect(core);
            seed(&mut stream);
            expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
            send_simple_query(&mut stream, drop_sql);
            let _ = read_command_complete(&mut stream);
            assert_eq!(read_ready_for_query_status(&mut stream), b'T');
            copy_in(
                &mut stream,
                "COPY t (id, body) FROM STDIN USING OPERATION_ID 'w3773-1';",
                b"1\ta\n2\tb\n",
                "COPY 2",
                b'T',
            );
            assert_eq!(count_rows(&mut stream, "t"), 2);
            expect_tag(&mut stream, &format!("{end};"), end, b'I');
            let want = if end == "COMMIT" { 2 } else { 0 };
            assert_eq!(count_rows(&mut stream, "t"), want, "{drop_sql} {end}");
        }
    }
}

/// `CopyFail`: Tx は `E`、行は残らない。`ROLLBACK TO` で復帰し、積み直した COPY が成功する。
#[test]
fn copy_fail_after_drop_leaves_nothing_and_recovers() {
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    seed(&mut stream);
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut stream, "SAVEPOINT sp;", "SAVEPOINT", b'T');
    expect_tag(&mut stream, "DROP INDEX t_body;", "DROP INDEX", b'T');
    send_simple_query(&mut stream, "COPY t (id, body) FROM STDIN;");
    let (kind, _) = read_message(&mut stream);
    assert_eq!(kind, b'G');
    send_length_prefixed_message(&mut stream, b'd', b"1\ta\n");
    send_length_prefixed_message(&mut stream, b'f', b"abort\0");
    let (kind, _) = read_message(&mut stream);
    assert_eq!(kind, b'E', "CopyFail must produce an ErrorResponse");
    assert_eq!(read_ready_for_query_status(&mut stream), b'E');
    expect_tag(&mut stream, "ROLLBACK TO sp;", "ROLLBACK", b'T');
    copy_in(
        &mut stream,
        "COPY t (id, body) FROM STDIN;",
        b"5\te\n",
        "COPY 1",
        b'T',
    );
    expect_tag(&mut stream, "COMMIT;", "COMMIT", b'I');
    assert_eq!(count_rows(&mut stream, "t"), 1);
}

/// 切断（COPY の取り込み中）: サーバーに何も残らない。別接続から見て行は無く、表は DROP されていない。
#[test]
fn disconnect_during_copy_after_drop_leaves_nothing() {
    let (core, _guard) = new_core();
    let users_path = write_user_store_file(&[("alice", "tenant-a", "correct-horse")]);
    let addr = spawn_server_with_engine_ddl_users(&users_path, core, &["alice"]);
    {
        let mut stream = authenticate_to_ready_for_query(addr, "alice", "correct-horse");
        seed(&mut stream);
        expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
        expect_tag(&mut stream, "DROP TABLE u;", "DROP TABLE", b'T');
        send_simple_query(&mut stream, "COPY t (id, body) FROM STDIN;");
        let (kind, _) = read_message(&mut stream);
        assert_eq!(kind, b'G');
        send_length_prefixed_message(&mut stream, b'd', b"1\ta\n");
        // CopyDone を送らずに切断する。
    }
    let mut other = authenticate_to_ready_for_query(addr, "alice", "correct-horse");
    assert_eq!(count_rows(&mut other, "t"), 0);
    // `u` の DROP も巻き戻っているので、再度 DROP できる。
    expect_tag(&mut other, "DROP TABLE u;", "DROP TABLE", b'I');
}

/// 暗黙 Tx（複数文メッセージの最後が COPY。WIRE-20）: DROP と COPY が 1 つの原子的な単位になる。
#[test]
fn implicit_tx_drop_then_copy_is_atomic() {
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    seed(&mut stream);
    send_simple_query(
        &mut stream,
        "DROP TABLE u; COPY t (id, body) FROM STDIN USING OPERATION_ID 'w3773-2';",
    );
    assert_eq!(read_command_complete(&mut stream), "DROP TABLE");
    let (kind, _) = read_message(&mut stream);
    assert_eq!(kind, b'G');
    send_length_prefixed_message(&mut stream, b'd', b"1\ta\n2\tb\n");
    send_length_prefixed_message(&mut stream, b'c', b"");
    assert_eq!(read_command_complete(&mut stream), "COPY 2");
    assert_eq!(read_ready_for_query_status(&mut stream), b'I');
    assert_eq!(count_rows(&mut stream, "t"), 2);
    // 表 `u` は確定済みで消えている。
    send_simple_query(&mut stream, "SELECT k FROM u LIMIT 1;");
    expect_error_response_with_sqlstate(&mut stream, "42P01");
    assert_eq!(read_ready_for_query_status(&mut stream), b'I');
}

/// 暗黙 Tx で COPY が失敗（一意違反）すると、同じメッセージの DROP ごと消える。
#[test]
fn implicit_tx_failed_copy_rolls_back_the_drop() {
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    seed(&mut stream);
    send_simple_query(
        &mut stream,
        "DROP TABLE u; COPY t (id, body) FROM STDIN USING OPERATION_ID 'w3773-3';",
    );
    assert_eq!(read_command_complete(&mut stream), "DROP TABLE");
    let (kind, _) = read_message(&mut stream);
    assert_eq!(kind, b'G');
    send_length_prefixed_message(&mut stream, b'd', b"1\ta\n1\tb\n");
    send_length_prefixed_message(&mut stream, b'c', b"");
    let (kind, _) = read_message(&mut stream);
    assert_eq!(kind, b'E');
    assert_eq!(read_ready_for_query_status(&mut stream), b'I');
    assert_eq!(count_rows(&mut stream, "t"), 0);
    // DROP も巻き戻っている。
    expect_tag(&mut stream, "DROP TABLE u;", "DROP TABLE", b'I');
}

/// 拡張クエリの `COPY FROM`（`dropped`）は Issue #4046 で受理: `CopyInResponse` → `CopyDone` → `CommandComplete` を返し、
/// Tx は `T` のまま、COMMIT の後に行が確定する。
#[test]
fn extended_copy_from_after_drop_is_accepted() {
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    seed(&mut stream);
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut stream, "DROP INDEX t_body;", "DROP INDEX", b'T');
    send_length_prefixed_message(
        &mut stream,
        b'P',
        &parse_body("", "COPY t (id, body) FROM STDIN", 0),
    );
    send_length_prefixed_message(&mut stream, b'B', &bind_body("", ""));
    send_length_prefixed_message(&mut stream, b'E', &execute_body("", 0));
    send_length_prefixed_message(&mut stream, b'H', b"");
    let (kind, _) = read_message(&mut stream);
    assert_eq!(kind, b'1', "ParseComplete");
    let (kind, _) = read_message(&mut stream);
    assert_eq!(kind, b'2', "BindComplete");
    let (kind, body) = read_message(&mut stream);
    assert_eq!(kind, b'G', "CopyInResponse");
    assert_eq!(&body[1..3], 2i16.to_be_bytes());
    send_length_prefixed_message(&mut stream, b'd', b"1\ta\n2\tb\n");
    send_length_prefixed_message(&mut stream, b'c', b"");
    assert_eq!(read_command_complete(&mut stream), "COPY 2");
    send_length_prefixed_message(&mut stream, b'S', b"");
    assert_eq!(read_ready_for_query_status(&mut stream), b'T');
    expect_tag(&mut stream, "COMMIT;", "COMMIT", b'I');
    assert_eq!(count_rows(&mut stream, "t"), 2);
}
