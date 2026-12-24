//! Idle の拡張クエリの Sync 区間が writer を握る範囲の固定（Issue #4321・WIRE-11・SQL-46 のポインタ）。
//!
//! 読み取りだけの区間は writer を取らず、書き込みで区間 Tx を始めた後は別接続の書き込みが
//! 書き込みロック待機の超過で `55P03` になり、Sync の後は進む。待機時間に依存するため束ねない。

#[path = "common/mod.rs"]
mod common;

#[path = "../../engine/src/test_util/temp_db.rs"]
mod temp_db;

use std::net::TcpStream;
use std::sync::Arc;
use std::time::Duration;

use engine::catalog::{ColumnDef, ColumnType, TableSchema};
use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::storage::Storage;

use common::*;

fn start() -> (std::net::SocketAddr, temp_db::CleanupGuard) {
    start_with(engine::sql::transaction::TransactionLimits::default())
}

fn start_with(
    limits: engine::sql::transaction::TransactionLimits,
) -> (std::net::SocketAddr, temp_db::CleanupGuard) {
    let path = temp_db::unique_db_path("wire4321-section-writer");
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
            .with_write_lock_wait(Duration::from_millis(300))
            .with_transaction_limits(limits),
    );
    let users_path = write_user_store_file(&[
        ("alice", "tenant-a", "correct-horse"),
        ("bob", "tenant-b", "battery-staple"),
    ]);
    (
        spawn_server_with_engine_ddl_users(&users_path, core, &["alice"]),
        guard,
    )
}

fn insert_sql(id: u32) -> String {
    format!(
        "INSERT INTO documents (id, embedding) VALUES ({id}, '[0.1,0.2,0.3]') USING OPERATION_ID 'op-4321-{id}'"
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

/// 読み取りだけの区間は writer を取らないため、Sync の前でも別接続の書き込みが進む。
#[test]
fn read_only_section_does_not_hold_the_writer() {
    let (addr, _guard) = start();
    let mut a = authenticate_to_ready_for_query(addr, "alice", "correct-horse");
    let mut b = authenticate_to_ready_for_query(addr, "bob", "battery-staple");

    pipeline(&mut a, "r", "SELECT id FROM documents");
    flush(&mut a);
    expect_kinds(&mut a, b"12");
    // 区間は読み取りだけ。行は無いので C まで読む。
    let (kind, _) = read_message(&mut a);
    assert_eq!(kind, b'C');

    send_simple_query(&mut b, &insert_sql(1));
    assert_eq!(read_command_complete(&mut b), "INSERT 0 1");
    read_ready_for_query(&mut b);

    sync(&mut a);
    assert_eq!(read_ready_for_query_status(&mut a), b'I');
}

/// 書き込みで区間 Tx を始めた後は別接続の書き込みが `55P03`、Sync の後は進む。
#[test]
fn write_section_holds_the_writer_until_sync() {
    let (addr, _guard) = start();
    let mut a = authenticate_to_ready_for_query(addr, "alice", "correct-horse");
    let mut b = authenticate_to_ready_for_query(addr, "bob", "battery-staple");

    pipeline(&mut a, "w", &insert_sql(1));
    flush(&mut a);
    expect_kinds(&mut a, b"12C");

    send_simple_query(&mut b, &insert_sql(2));
    expect_error_response_with_sqlstate(&mut b, "55P03");
    read_ready_for_query(&mut b);

    sync(&mut a);
    assert_eq!(read_ready_for_query_status(&mut a), b'I');

    send_simple_query(&mut b, &insert_sql(2));
    assert_eq!(read_command_complete(&mut b), "INSERT 0 1");
    read_ready_for_query(&mut b);
}

/// 区間内の失敗は writer を解放する（rollback）。
#[test]
fn failed_section_releases_the_writer() {
    let (addr, _guard) = start();
    let mut a = authenticate_to_ready_for_query(addr, "alice", "correct-horse");
    let mut b = authenticate_to_ready_for_query(addr, "bob", "battery-staple");

    pipeline(&mut a, "w", &insert_sql(1));
    // 同じ operation_id の再送は `25000` で失敗する。
    pipeline(&mut a, "w2", &insert_sql(1));
    flush(&mut a);
    expect_kinds(&mut a, b"12C12E");

    send_simple_query(&mut b, &insert_sql(3));
    assert_eq!(read_command_complete(&mut b), "INSERT 0 1");
    read_ready_for_query(&mut b);

    sync(&mut a);
    assert_eq!(read_ready_for_query_status(&mut a), b'I');
}

/// 持続時間の上限で区間 Tx が破棄されたら、次の Execute は成功に見せず `54000` を返し、
/// 区間全体を巻き戻して writer を解放する。Sync は追加のエラーなしで `I` を返す。
#[test]
fn expired_section_reports_54000_and_rolls_back() {
    let (addr, _guard) = start_with(engine::sql::transaction::TransactionLimits {
        // 1 つ目の書き込みが、混雑した CI でも期限に当たらない長さにする。
        max_duration: Duration::from_secs(2),
        ..Default::default()
    });
    let mut a = authenticate_to_ready_for_query(addr, "alice", "correct-horse");
    let mut b = authenticate_to_ready_for_query(addr, "bob", "battery-staple");

    pipeline(&mut a, "w", &insert_sql(1));
    flush(&mut a);
    expect_kinds(&mut a, b"12C");
    std::thread::sleep(Duration::from_millis(2_500));

    pipeline(&mut a, "w2", &insert_sql(2));
    flush(&mut a);
    // 失われた区間は最初に届いた要求（Parse）への応答として報告される。
    let (kind, body) = read_message(&mut a);
    assert_eq!(kind, b'E');
    assert!(String::from_utf8_lossy(&body).contains("54000"));
    sync(&mut a);
    assert_eq!(read_ready_for_query_status(&mut a), b'I');

    // writer は解放済み（bob の書き込みが進む）。
    send_simple_query(&mut b, &insert_sql(9));
    assert_eq!(read_command_complete(&mut b), "INSERT 0 1");
    read_ready_for_query(&mut b);

    // 区間全体が巻き戻っている（alice の新しい接続で確かめる）。
    let mut a2 = authenticate_to_ready_for_query(addr, "alice", "correct-horse");
    send_simple_query(&mut a2, "SELECT id FROM documents");
    let _ = read_row_description(&mut a2);
    let (kind, _) = read_message(&mut a2);
    assert_eq!(kind, b'C', "no rows were committed");
    read_ready_for_query(&mut a2);
}

/// 関数の呼び出しを含まない読み取り（組み込み関数を含む）。
const PURE_READS: [&str; 4] = [
    "SELECT 1",
    "SELECT abs(-1)",
    "SELECT id FROM documents",
    "SELECT * FROM generate_series(1, 3)",
];

/// Flush した文の応答を `CommandComplete` まで読む（エラーなら失敗）。
fn read_to_complete(stream: &mut TcpStream) {
    loop {
        let (kind, body) = read_message(stream);
        assert_ne!(kind, b'E', "{}", String::from_utf8_lossy(&body));
        if kind == b'C' {
            return;
        }
    }
}

/// 読み取りと組み込み関数は、別接続が writer を持つ間も待たない（Issue #4569）。
#[test]
fn pure_reads_do_not_wait_for_the_writer() {
    let (addr, _guard) = start();
    let mut a = authenticate_to_ready_for_query(addr, "alice", "correct-horse");
    let mut b = authenticate_to_ready_for_query(addr, "bob", "battery-staple");

    pipeline(&mut b, "w", &insert_sql(1));
    flush(&mut b);
    expect_kinds(&mut b, b"12C");

    for (i, sql) in PURE_READS.iter().enumerate() {
        pipeline(&mut a, &format!("r{i}"), sql);
        flush(&mut a);
        read_to_complete(&mut a);
        sync(&mut a);
        assert_eq!(read_ready_for_query_status(&mut a), b'I', "{sql}");
    }

    sync(&mut b);
    assert_eq!(read_ready_for_query_status(&mut b), b'I');
}

/// 読み取りだけの区間は、Sync の前でも別接続の書き込みを止めない（Issue #4569）。
#[test]
fn pure_read_section_does_not_hold_the_writer() {
    let (addr, _guard) = start();
    let mut a = authenticate_to_ready_for_query(addr, "alice", "correct-horse");
    let mut b = authenticate_to_ready_for_query(addr, "bob", "battery-staple");

    for (i, sql) in PURE_READS.iter().enumerate() {
        pipeline(&mut a, &format!("r{i}"), sql);
        flush(&mut a);
        read_to_complete(&mut a);
    }
    send_simple_query(&mut b, &insert_sql(1));
    assert_eq!(read_command_complete(&mut b), "INSERT 0 1");
    read_ready_for_query(&mut b);

    sync(&mut a);
    assert_eq!(read_ready_for_query_status(&mut a), b'I');
}

/// 書き込みをする関数の呼び出しは、Sync か区間の失敗まで writer を持つ（Issue #4569）。
#[test]
fn routine_call_section_holds_the_writer_until_sync_or_failure() {
    let (addr, _guard) = start();
    let mut a = authenticate_to_ready_for_query(addr, "alice", "correct-horse");
    let mut b = authenticate_to_ready_for_query(addr, "bob", "battery-staple");
    for sql in [
        "CREATE TABLE log (id INTEGER PRIMARY KEY)",
        "CREATE FUNCTION w(x int) RETURNS int LANGUAGE sql AS $$ INSERT INTO log (id) VALUES (x); SELECT x $$",
    ] {
        send_simple_query(&mut a, sql);
        let _ = read_command_complete(&mut a);
        read_ready_for_query(&mut a);
    }
    let blocked = |b: &mut TcpStream, id: u32| {
        send_simple_query(b, &insert_sql(id));
        expect_error_response_with_sqlstate(b, "55P03");
        read_ready_for_query(b);
    };
    let proceeds = |b: &mut TcpStream, id: u32| {
        send_simple_query(b, &insert_sql(id));
        assert_eq!(read_command_complete(b), "INSERT 0 1");
        read_ready_for_query(b);
    };

    pipeline(&mut a, "c1", "SELECT w(1)");
    flush(&mut a);
    read_to_complete(&mut a);
    blocked(&mut b, 1);
    sync(&mut a);
    assert_eq!(read_ready_for_query_status(&mut a), b'I');
    proceeds(&mut b, 1);

    pipeline(&mut a, "c2", "SELECT w(2)");
    flush(&mut a);
    read_to_complete(&mut a);
    pipeline(&mut a, "bad", "SELECT id FROM nope");
    flush(&mut a);
    let (kind, _) = read_message(&mut a);
    assert_eq!(kind, b'E');
    proceeds(&mut b, 2);
    sync(&mut a);
    assert_eq!(read_ready_for_query_status(&mut a), b'I');
}
