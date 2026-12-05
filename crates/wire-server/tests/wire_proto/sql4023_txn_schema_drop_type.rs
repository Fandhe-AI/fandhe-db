//! pg wire 経由の SCHEMA 配下の `DROP TYPE`（SQL-80・TABLE-27 のポインタ。設計記録:
//! `docs/design/explicit-transaction.md`「#4023 の実装記録」）。明示 Tx のタグ・依存列の `2BP01`・
//! COMMIT／ROLLBACK 後の状態を固定する。

use crate::common::*;
use crate::temp_db;

use std::sync::Arc;

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::storage::Storage;

fn new_core() -> (Arc<EngineCore>, temp_db::CleanupGuard) {
    let path = temp_db::unique_db_path("sql4023-wire");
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

/// 明示 Tx: 削除は COMMIT で確定し、ROLLBACK では型が戻る。
#[test]
fn explicit_txn_drop_type_commits_or_rolls_back() {
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    expect_tag(&mut stream, "CREATE SCHEMA s;", "CREATE SCHEMA", b'I');
    expect_tag(
        &mut stream,
        "CREATE TYPE s.mood AS ENUM ('a');",
        "CREATE TYPE",
        b'I',
    );
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut stream, "DROP TYPE s.mood;", "DROP TYPE", b'T');
    expect_tag(&mut stream, "ROLLBACK;", "ROLLBACK", b'I');
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut stream, "DROP TYPE s.mood;", "DROP TYPE", b'T');
    expect_tag(&mut stream, "COMMIT;", "COMMIT", b'I');
    expect_error(&mut stream, "DROP TYPE s.mood;", "42704", b'I');
}

/// 依存列があれば `2BP01` で Tx は失敗状態になり、ROLLBACK で戻る。
#[test]
fn explicit_txn_drop_type_with_dependent_column_fails() {
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    expect_tag(&mut stream, "CREATE SCHEMA s;", "CREATE SCHEMA", b'I');
    expect_tag(
        &mut stream,
        "CREATE TYPE s.mood AS ENUM ('a');",
        "CREATE TYPE",
        b'I',
    );
    expect_tag(
        &mut stream,
        "CREATE TABLE s.t (id BIGINT PRIMARY KEY, m s.mood);",
        "CREATE TABLE",
        b'I',
    );
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_error(&mut stream, "DROP TYPE s.mood;", "2BP01", b'E');
    expect_tag(&mut stream, "ROLLBACK;", "ROLLBACK", b'I');
}
