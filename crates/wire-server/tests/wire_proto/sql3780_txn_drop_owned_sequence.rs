//! SERIAL の所有 SEQUENCE を道連れにする `DROP TABLE` を積んだ明示 Tx・暗黙 Tx（SQL-80・WIRE-20 のポインタ、
//! Issue #3780。設計記録: `docs/design/explicit-transaction.md`「#3780 の実装記録」）の、生バイトの wire クライアント
//! 越しの結合テスト。psql 形（`;` 付きの 1 文ずつの送信）の ReadyForQuery の状態（`T`・`E`・`I`）、暗黙 Tx、
//! 簡易クエリの `COPY ... TO STDOUT`、拡張クエリの Execute を固定する。`sql3774_txn_dropped_copy_to.rs` と同じ流儀。

use crate::common;
use crate::temp_db;

use std::net::TcpStream;
use std::sync::Arc;

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::storage::Storage;

use common::*;

fn new_core() -> (Arc<EngineCore>, temp_db::CleanupGuard) {
    let path = temp_db::unique_db_path("sql3780-txn-drop-owned-seq-wire");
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

/// SERIAL の表 `sq`・別表 `u`（2 行）を autocommit で作る。
fn seed(core: Arc<EngineCore>) -> (std::net::SocketAddr, TcpStream) {
    let users_path = write_user_store_file(&[("alice", "tenant-a", "correct-horse")]);
    let addr = spawn_server_with_engine_ddl_users(&users_path, core, &["alice"]);
    let mut stream = authenticate_to_ready_for_query(addr, "alice", "correct-horse");
    expect_tag(
        &mut stream,
        "CREATE TABLE sq (id SERIAL PRIMARY KEY, v INTEGER);",
        "CREATE TABLE",
        b'I',
    );
    expect_tag(
        &mut stream,
        "CREATE TABLE u (k INTEGER);",
        "CREATE TABLE",
        b'I',
    );
    expect_tag(
        &mut stream,
        "INSERT INTO u (k) VALUES (1), (2);",
        "INSERT 0 2",
        b'I',
    );
    (addr, stream)
}

/// psql 形: DROP の後の他表の書き込みは通り（`T`）、消えた SEQUENCE の `nextval` は `42P01`（`E`）。
#[test]
fn psql_shape_drop_then_other_tables_then_failure_then_rollback() {
    let (core, _guard) = new_core();
    let (_addr, mut stream) = seed(core);
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut stream, "DROP TABLE sq;", "DROP TABLE", b'T');
    expect_tag(
        &mut stream,
        "INSERT INTO u (k) VALUES (3);",
        "INSERT 0 1",
        b'T',
    );
    send_simple_query(
        &mut stream,
        "INSERT INTO u (k) VALUES (nextval('sq_id_seq'));",
    );
    expect_error_response_with_sqlstate(&mut stream, "42P01");
    assert_eq!(read_ready_for_query_status(&mut stream), b'E');
    expect_tag(&mut stream, "ROLLBACK;", "ROLLBACK", b'I');
    // 巻き戻して表・SEQUENCE が戻っている。
    expect_tag(
        &mut stream,
        "INSERT INTO sq (v) VALUES (1);",
        "INSERT 0 1",
        b'I',
    );
}

/// COMMIT の後は SEQUENCE も表も無い（`42P01`）。
#[test]
fn commit_publishes_the_drop() {
    let (core, _guard) = new_core();
    let (_addr, mut stream) = seed(core);
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut stream, "DROP TABLE sq;", "DROP TABLE", b'T');
    expect_tag(&mut stream, "COMMIT;", "COMMIT", b'I');
    send_simple_query(
        &mut stream,
        "INSERT INTO u (k) VALUES (nextval('sq_id_seq'));",
    );
    expect_error_response_with_sqlstate(&mut stream, "42P01");
    assert_eq!(read_ready_for_query_status(&mut stream), b'I');
}

/// 暗黙 Tx（複数文メッセージ）: DROP の後の他表への INSERT が同じ単位で commit される。
#[test]
fn implicit_tx_drop_then_insert_is_atomic() {
    let (core, _guard) = new_core();
    let (addr, mut stream) = seed(core);
    send_simple_query(&mut stream, "DROP TABLE sq; INSERT INTO u (k) VALUES (9);");
    assert_eq!(read_command_complete(&mut stream), "DROP TABLE");
    assert_eq!(read_command_complete(&mut stream), "INSERT 0 1");
    assert_eq!(read_ready_for_query_status(&mut stream), b'I');
    let mut other = authenticate_to_ready_for_query(addr, "alice", "correct-horse");
    send_simple_query(
        &mut other,
        "INSERT INTO u (k) VALUES (nextval('sq_id_seq'));",
    );
    expect_error_response_with_sqlstate(&mut other, "42P01");
    assert_eq!(read_ready_for_query_status(&mut other), b'I');
}

/// 簡易クエリの `COPY u TO STDOUT` は受理される（`CopyOutResponse` から `CommandComplete`、状態は `T`）。
#[test]
fn simple_copy_to_after_drop_is_accepted() {
    let (core, _guard) = new_core();
    let (_addr, mut stream) = seed(core);
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut stream, "DROP TABLE sq;", "DROP TABLE", b'T');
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
    assert_eq!(data, b"1\n2\n");
    assert_eq!(read_command_complete(&mut stream), "COPY 2");
    assert_eq!(read_ready_for_query_status(&mut stream), b'T');
    expect_tag(&mut stream, "ROLLBACK;", "ROLLBACK", b'I');
}

/// 拡張クエリ: DROP の後の Parse・Bind・Execute は受理される。
#[test]
fn extended_execute_after_drop_is_accepted() {
    let (core, _guard) = new_core();
    let (_addr, mut stream) = seed(core);
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut stream, "DROP TABLE sq;", "DROP TABLE", b'T');
    send_length_prefixed_message(
        &mut stream,
        b'P',
        &parse_body("", "INSERT INTO u (k) VALUES (7)", 0),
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
