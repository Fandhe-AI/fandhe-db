//! `oid` 型（Issue #4385）の wire 経路の結合テスト。簡易クエリ・拡張クエリの
//! `RowDescription` が型 OID 26・typlen 4・typmod -1 を公告し、`DataRow` の text が
//! 符号なし 10 進であること、バイナリ要求と宣言 OID が `0A000` で拒否されることを固定する。

use crate::common;

use crate::temp_db;

use std::sync::Arc;

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::storage::Storage;

use common::*;

type Stream = std::net::TcpStream;

fn spawn() -> (std::net::SocketAddr, temp_db::CleanupGuard) {
    let path = temp_db::unique_db_path("wire-oid-type");
    let guard = temp_db::CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    let core = Arc::new(EngineCore::from_storage(
        storage,
        Box::new(CpuScalarProvider),
    ));
    let users = write_user_store_file(&[("alice", "tenant-a", "correct-horse")]);
    (spawn_server_with_engine(&users, core), guard)
}

fn send(stream: &mut Stream, kind: u8, body: &[u8]) {
    send_length_prefixed_message(stream, kind, body);
}

fn expect_kind(stream: &mut Stream, kind: u8) -> Vec<u8> {
    let (k, body) = read_message(stream);
    assert_eq!(
        k as char,
        kind as char,
        "unexpected message: {}",
        String::from_utf8_lossy(&body)
    );
    body
}

fn parse_msg(sql: &str, declared: &[i32]) -> Vec<u8> {
    let mut body = parse_body("", sql, i16::try_from(declared.len()).expect("len"));
    for oid in declared {
        body.extend_from_slice(&oid.to_be_bytes());
    }
    body
}

/// 結果の format code を 1 つ（`result_format`）指定する Bind（パラメータなし）。
fn bind_with_result_format(result_format: i16) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(b"\0\0");
    body.extend_from_slice(&0i16.to_be_bytes());
    body.extend_from_slice(&0i16.to_be_bytes());
    body.extend_from_slice(&1i16.to_be_bytes());
    body.extend_from_slice(&result_format.to_be_bytes());
    body
}

/// `RowDescription` の 1 列目の `(型 OID, typlen, typmod)`。
fn first_column_type(body: &[u8]) -> (i32, i16, i32) {
    let mut at = 2; // フィールド数
    while body[at] != 0 {
        at += 1;
    }
    at += 1 + 4 + 2; // NUL・テーブル OID・属性番号
    let oid = i32::from_be_bytes(body[at..at + 4].try_into().expect("oid"));
    let typlen = i16::from_be_bytes(body[at + 4..at + 6].try_into().expect("typlen"));
    let typmod = i32::from_be_bytes(body[at + 6..at + 10].try_into().expect("typmod"));
    (oid, typlen, typmod)
}

#[test]
fn simple_query_announces_oid_26_and_text_decimal() {
    let (addr, _guard) = spawn();
    let mut stream = authenticate_to_ready_for_query(addr, "alice", "correct-horse");
    send_simple_query(&mut stream, "SELECT '-1'::oid AS o");
    let columns = read_row_description_with_typmods(&mut stream);
    assert_eq!(columns, vec![("o".to_string(), 26, 4, -1)]);
    assert_eq!(
        read_data_row(&mut stream),
        vec![Some("4294967295".to_string())]
    );
    assert_eq!(read_command_complete(&mut stream), "SELECT 1");
    read_ready_for_query(&mut stream);
}

#[test]
fn extended_describe_announces_oid_26() {
    let (addr, _guard) = spawn();
    let mut stream = authenticate_to_ready_for_query(addr, "alice", "correct-horse");
    send(&mut stream, b'P', &parse_msg("SELECT '0x10'::oid", &[]));
    expect_kind(&mut stream, b'1');
    send(&mut stream, b'D', b"S\0");
    expect_kind(&mut stream, b't');
    let t = expect_kind(&mut stream, b'T');
    assert_eq!(first_column_type(&t), (26, 4, -1));
    send(&mut stream, b'S', b"");
    expect_kind(&mut stream, b'Z');
}

// tracked: #3562
#[test]
fn binary_result_request_is_rejected_unsupported() {
    let (addr, _guard) = spawn();
    let mut stream = authenticate_to_ready_for_query(addr, "alice", "correct-horse");
    send(&mut stream, b'P', &parse_msg("SELECT '1'::oid", &[]));
    send(&mut stream, b'B', &bind_with_result_format(1));
    send(&mut stream, b'E', &execute_body("", 0));
    send(&mut stream, b'S', b"");
    expect_kind(&mut stream, b'1');
    let err = String::from_utf8_lossy(&expect_kind(&mut stream, b'E')).to_string();
    assert!(err.contains("0A000"), "{err:?}");
    expect_kind(&mut stream, b'Z');
}

// tracked: #3562
#[test]
fn declared_oid_26_parameter_is_rejected_unsupported() {
    let (addr, _guard) = spawn();
    let mut stream = authenticate_to_ready_for_query(addr, "alice", "correct-horse");
    send(&mut stream, b'P', &parse_msg("SELECT $1::oid", &[26]));
    let err = String::from_utf8_lossy(&expect_kind(&mut stream, b'E')).to_string();
    assert!(err.contains("0A000"), "{err:?}");
    send(&mut stream, b'S', b"");
    expect_kind(&mut stream, b'Z');
}
