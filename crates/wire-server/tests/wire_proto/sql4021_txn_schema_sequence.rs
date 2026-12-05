//! pg wire 経由の SCHEMA 配下の `CREATE SEQUENCE`・`DROP SEQUENCE`（SQL-80・TABLE-27 のポインタ。設計記録:
//! `docs/design/explicit-transaction.md`「#4021 の実装記録」）。簡易クエリの明示 Tx と複数文メッセージの暗黙 Tx で、
//! 受理のタグ・後続の閉じ方・COMMIT／ROLLBACK 後の状態を固定する。

use crate::common::*;
use crate::temp_db;

use std::sync::Arc;

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::storage::Storage;

fn new_core() -> (Arc<EngineCore>, temp_db::CleanupGuard) {
    let path = temp_db::unique_db_path("sql4021-wire");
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

/// DDL 権限を持つユーザー `alice` で接続する。
fn connect(core: Arc<EngineCore>) -> std::net::TcpStream {
    let users_path = write_user_store_file(&[("alice", "tenant-a", "correct-horse")]);
    let addr = spawn_server_with_engine_ddl_users(&users_path, core, &["alice"]);
    authenticate_to_ready_for_query(addr, "alice", "correct-horse")
}

fn expect_tag(stream: &mut std::net::TcpStream, sql: &str, tag: &str, status: u8) {
    send_simple_query(stream, sql);
    assert_eq!(read_command_complete(stream), tag, "{sql}");
    assert_eq!(read_ready_for_query_status(stream), status, "{sql}");
}

fn expect_error(stream: &mut std::net::TcpStream, sql: &str, sqlstate: &str, status: u8) {
    send_simple_query(stream, sql);
    expect_error_response_with_sqlstate(stream, sqlstate);
    assert_eq!(read_ready_for_query_status(stream), status, "{sql}");
}

/// SCHEMA `s` と、払い出し先の表 `d` を autocommit で用意する。
fn prepare(stream: &mut std::net::TcpStream) {
    expect_tag(stream, "CREATE SCHEMA s;", "CREATE SCHEMA", b'I');
    expect_tag(
        stream,
        "CREATE TABLE d (id BIGINT PRIMARY KEY, n BIGINT);",
        "CREATE TABLE",
        b'I',
    );
}

fn draw(id: u32) -> String {
    format!("INSERT INTO d (id, n) VALUES ({id}, nextval('s.q')) USING OPERATION_ID 'q4021-{id}';")
}

/// 簡易クエリの明示 Tx: 作成直後に払い出せて COMMIT で確定し、`DROP SEQUENCE s.q` の後は `0A000` で閉じて
/// （受け皿 #3693）ROLLBACK で戻る。COMMIT した DROP の後は `s.q` が無い。
#[test]
// tracked: #3693
fn psql_style_schema_sequence_create_and_drop_commit_or_roll_back() {
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    prepare(&mut stream);

    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut stream, "CREATE SEQUENCE s.q;", "CREATE SEQUENCE", b'T');
    expect_tag(&mut stream, &draw(1), "INSERT 0 1", b'T');
    expect_tag(&mut stream, "COMMIT;", "COMMIT", b'I');
    expect_tag(&mut stream, &draw(2), "INSERT 0 1", b'I');

    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut stream, "DROP SEQUENCE s.q;", "DROP SEQUENCE", b'T');
    expect_error(&mut stream, &draw(3), "0A000", b'E');
    expect_tag(&mut stream, "ROLLBACK;", "ROLLBACK", b'I');
    expect_tag(&mut stream, &draw(4), "INSERT 0 1", b'I');

    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut stream, "DROP SEQUENCE s.q;", "DROP SEQUENCE", b'T');
    expect_tag(&mut stream, "COMMIT;", "COMMIT", b'I');
    expect_error(&mut stream, &draw(5), "42P01", b'I');
}

/// 暗黙 Tx（複数文メッセージ）: 後続が失敗すると作成も戻り、`DROP SEQUENCE` の後の文は `0A000` でメッセージ全体が戻る。
#[test]
// tracked: #3693
fn implicit_transaction_message_with_schema_sequence_commits_or_rolls_back_as_a_whole() {
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    prepare(&mut stream);

    send_simple_query(&mut stream, "CREATE SEQUENCE s.q; DROP SEQUENCE s.ghost");
    assert_eq!(read_command_complete(&mut stream), "CREATE SEQUENCE");
    expect_error_response_with_sqlstate(&mut stream, "42P01");
    assert_eq!(read_ready_for_query_status(&mut stream), b'I');
    expect_error(&mut stream, &draw(1), "42P01", b'I');

    expect_tag(&mut stream, "CREATE SEQUENCE s.q;", "CREATE SEQUENCE", b'I');
    send_simple_query(&mut stream, &format!("DROP SEQUENCE s.q; {}", draw(2)));
    assert_eq!(read_command_complete(&mut stream), "DROP SEQUENCE");
    expect_error_response_with_sqlstate(&mut stream, "0A000");
    assert_eq!(read_ready_for_query_status(&mut stream), b'I');
    expect_tag(&mut stream, &draw(3), "INSERT 0 1", b'I');
}
