//! Idle の拡張クエリの Sync 区間 Tx への上限と切断の固定（Issue #4322・WIRE-11・SQL-46 のポインタ）。
//!
//! 持続時間・切断による writer の解放を、別接続の書き込みの成否で確かめる。
//! 時間に依存するため束ねない。

#[path = "common/mod.rs"]
mod common;

#[path = "../../engine/src/test_util/temp_db.rs"]
mod temp_db;

use std::io::Write;
use std::net::TcpStream;
use std::sync::Arc;
use std::time::{Duration, Instant};

use engine::catalog::{ColumnDef, ColumnType, TableSchema};
use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::sql::transaction::TransactionLimits;
use engine::storage::Storage;

use common::*;

fn start(max_duration: Duration) -> (std::net::SocketAddr, temp_db::CleanupGuard) {
    let path = temp_db::unique_db_path("wire4322-section-limits");
    let guard = temp_db::CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    storage
        .create_table(&TableSchema::new(
            "documents",
            vec![ColumnDef::new("embedding", ColumnType::Vector(3), false)],
        ))
        .expect("create table");
    let core = Arc::new(
        EngineCore::from_storage(storage, Box::new(CpuScalarProvider))
            .with_write_lock_wait(Duration::from_millis(100))
            .with_transaction_limits(TransactionLimits {
                max_duration,
                ..Default::default()
            }),
    );
    let users_path = write_user_store_file(&[
        ("alice", "tenant-a", "correct-horse"),
        ("bob", "tenant-b", "battery-staple"),
    ]);
    (spawn_server_with_engine(&users_path, core), guard)
}

fn insert_sql(id: u32) -> String {
    format!(
        "INSERT INTO documents (id, embedding) VALUES ({id}, '[0.1,0.2,0.3]') USING OPERATION_ID 'op-4322-{id}'"
    )
}

fn pipeline(stream: &mut TcpStream, name: &str, sql: &str) {
    send_length_prefixed_message(stream, b'P', &parse_body(name, sql, 0));
    send_length_prefixed_message(stream, b'B', &bind_body(name, name));
    send_length_prefixed_message(stream, b'E', &execute_body(name, 0));
}

fn flush(stream: &mut TcpStream) {
    send_length_prefixed_message(stream, b'H', b"");
}

fn sync(stream: &mut TcpStream) {
    send_length_prefixed_message(stream, b'S', b"");
}

fn expect_kinds(stream: &mut TcpStream, kinds: &[u8]) {
    for want in kinds {
        let (kind, body) = read_message(stream);
        assert_eq!(
            kind as char,
            *want as char,
            "{}",
            String::from_utf8_lossy(&body)
        );
    }
}

/// A が区間 Tx を書き込みで開始した状態にし、B の書き込みが保持中の `55P03` になることを確かめる。
fn open_write_section(addr: std::net::SocketAddr) -> (TcpStream, TcpStream) {
    let mut a = authenticate_to_ready_for_query(addr, "alice", "correct-horse");
    let mut b = authenticate_to_ready_for_query(addr, "bob", "battery-staple");
    pipeline(&mut a, "w", &insert_sql(1));
    flush(&mut a);
    expect_kinds(&mut a, b"12C");
    send_simple_query(&mut b, &insert_sql(2));
    expect_error_response_with_sqlstate(&mut b, "55P03");
    read_ready_for_query(&mut b);
    (a, b)
}

/// B の書き込みが期限内に成功するまで繰り返す（`55P03` は writer が未解放のしるし）。
fn wait_until_b_can_write(b: &mut TcpStream, id: u32, within: Duration) {
    let deadline = Instant::now() + within;
    loop {
        send_simple_query(b, &insert_sql(id));
        let (kind, body) = read_message(b);
        if kind == b'C' {
            read_ready_for_query(b);
            return;
        }
        assert_eq!(kind, b'E', "{}", String::from_utf8_lossy(&body));
        read_ready_for_query(b);
        assert!(Instant::now() < deadline, "writer was not released in time");
    }
}

/// alice の新しい接続で区間の行が残っていないことを確かめる。
fn assert_alice_sees_no_rows(addr: std::net::SocketAddr) {
    let mut a2 = authenticate_to_ready_for_query(addr, "alice", "correct-horse");
    send_simple_query(&mut a2, "SELECT id FROM documents");
    let _ = read_row_description(&mut a2);
    let (kind, _) = read_message(&mut a2);
    assert_eq!(kind, b'C', "section writes must be rolled back");
    read_ready_for_query(&mut a2);
}

fn read_error_body(stream: &mut TcpStream) -> String {
    let (kind, body) = read_message(stream);
    assert_eq!(kind, b'E');
    String::from_utf8_lossy(&body).to_string()
}

/// 無通信のまま持続時間を超えたら、A が接続を保っていても writer が解放される。
#[test]
fn idle_section_releases_the_writer_at_the_duration_limit() {
    let (addr, _guard) = start(Duration::from_millis(600));
    let (mut a, mut b) = open_write_section(addr);

    wait_until_b_can_write(&mut b, 2, Duration::from_secs(5));

    sync(&mut a);
    let text = read_error_body(&mut a);
    assert!(text.contains("54000"), "{text}");
    assert_eq!(read_ready_for_query_status(&mut a), b'I');
    assert_alice_sees_no_rows(addr);
}

/// 区間 Tx の期限切れでも、区間内の `SET`（Tx の開始前後とも）は区間の開始前へ戻る（Issue #4554）。
#[test]
fn expiry_reverts_settings_of_the_section() {
    let (addr, _guard) = start(Duration::from_millis(600));
    let mut a = authenticate_to_ready_for_query(addr, "alice", "correct-horse");
    let show = |s: &mut TcpStream| {
        send_simple_query(s, "SHOW hnsw.ef_search");
        let _ = read_row_description(s);
        let (kind, row) = read_message(s);
        assert_eq!(kind, b'D');
        let _ = read_command_complete(s);
        read_ready_for_query(s);
        row
    };
    let initial = show(&mut a);
    pipeline(&mut a, "s1", "SET hnsw.ef_search = 77");
    pipeline(&mut a, "w", &insert_sql(1));
    pipeline(&mut a, "s2", "SET hnsw.ef_search = 88");
    flush(&mut a);
    expect_kinds(&mut a, b"12C12C12C");
    std::thread::sleep(Duration::from_millis(1200));

    sync(&mut a);
    let text = read_error_body(&mut a);
    assert!(text.contains("54000"), "{text}");
    assert_eq!(read_ready_for_query_status(&mut a), b'I');
    assert_eq!(show(&mut a), initial);
}

/// 期限切れ後の最初の要求が Sync でも、E（`54000`）の後に `I` だけが返る。
#[test]
fn sync_after_expiry_reports_54000_once() {
    let (addr, _guard) = start(Duration::from_millis(600));
    let (mut a, _b) = open_write_section(addr);
    std::thread::sleep(Duration::from_millis(1200));

    sync(&mut a);
    let text = read_error_body(&mut a);
    assert!(text.contains("54000"), "{text}");
    assert_eq!(read_ready_for_query_status(&mut a), b'I');
    assert_alice_sees_no_rows(addr);
}

/// 明示 Tx の超過と区間の期限切れで ErrorResponse が一致する。
#[test]
fn expiry_error_matches_explicit_transaction_error() {
    let (addr, _guard) = start(Duration::from_millis(600));

    let mut x = authenticate_to_ready_for_query(addr, "alice", "correct-horse");
    send_simple_query(&mut x, "BEGIN");
    assert_eq!(read_command_complete(&mut x), "BEGIN");
    read_ready_for_query(&mut x);
    std::thread::sleep(Duration::from_millis(1200));
    send_simple_query(&mut x, "SELECT 1");
    let explicit = read_error_body(&mut x);

    let (mut a, _b) = open_write_section(addr);
    std::thread::sleep(Duration::from_millis(1200));
    sync(&mut a);
    let section = read_error_body(&mut a);

    assert!(explicit.contains("54000"), "{explicit}");
    assert_eq!(explicit, section);
    assert!(!section.contains("tenant"), "{section}");
}

/// ソケットを閉じたら、持続時間（既定）を待たず区間全体が巻き戻って writer が解放される。
#[test]
fn closing_the_socket_rolls_back_the_section() {
    let (addr, _guard) = start(Duration::from_secs(20));
    let (a, mut b) = open_write_section(addr);
    drop(a);

    wait_until_b_can_write(&mut b, 2, Duration::from_secs(5));
    assert_alice_sees_no_rows(addr);
}

/// Sync なしの Terminate でも commit されず writer が解放される。
#[test]
fn terminate_without_sync_rolls_back_the_section() {
    let (addr, _guard) = start(Duration::from_secs(20));
    let (mut a, mut b) = open_write_section(addr);
    send_length_prefixed_message(&mut a, b'X', b"");
    a.flush().expect("flush");
    drop(a);

    wait_until_b_can_write(&mut b, 2, Duration::from_secs(5));
    assert_alice_sees_no_rows(addr);
}
