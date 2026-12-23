//! `regtype`・`regproc`・`regnamespace`（Issue #4386）の wire 経路の結合テスト。`RowDescription` が型 OID
//! 2206・24・4089 と typlen 4 を公告すること、バイナリ要求と宣言 OID が `0A000` で拒否されること、
//! 準備済み文が解決結果を持ち回らず Execute ごとに解決し直すことを固定する。

use crate::common;

use crate::temp_db;

use std::sync::Arc;

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::storage::Storage;

use common::*;

type Stream = std::net::TcpStream;

fn spawn() -> (std::net::SocketAddr, temp_db::CleanupGuard) {
    let path = temp_db::unique_db_path("wire-reg-types");
    let guard = temp_db::CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    let core = Arc::new(EngineCore::from_storage(
        storage,
        Box::new(CpuScalarProvider),
    ));
    let users = write_user_store_file(&[("alice", "tenant-a", "correct-horse")]);
    (
        spawn_server_with_engine_ddl_users(&users, core, &["alice"]),
        guard,
    )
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
fn simple_query_announces_reg_type_oids_and_resolved_text() {
    let (addr, _guard) = spawn();
    let mut stream = authenticate_to_ready_for_query(addr, "alice", "correct-horse");
    for (sql, oid, text) in [
        ("SELECT 'int4'::regtype AS c", 2206, "integer"),
        ("SELECT 'array_in'::regproc AS c", 24, "array_in"),
        ("SELECT 'pg_catalog'::regnamespace AS c", 4089, "pg_catalog"),
    ] {
        send_simple_query(&mut stream, sql);
        let columns = read_row_description_with_typmods(&mut stream);
        assert_eq!(columns, vec![("c".to_string(), oid, 4, -1)], "{sql}");
        assert_eq!(read_data_row(&mut stream), vec![Some(text.to_string())]);
        assert_eq!(read_command_complete(&mut stream), "SELECT 1");
        read_ready_for_query(&mut stream);
    }
}

#[test]
fn extended_describe_announces_types_without_reading_the_catalog() {
    let (addr, _guard) = spawn();
    let mut stream = authenticate_to_ready_for_query(addr, "alice", "correct-horse");
    for (sql, oid) in [
        ("SELECT 'int4'::regtype", 2206),
        ("SELECT 'nosuch_fn'::regproc", 24),
        ("SELECT 'pg_catalog'::regnamespace", 4089),
    ] {
        send(&mut stream, b'P', &parse_msg(sql, &[]));
        expect_kind(&mut stream, b'1');
        send(&mut stream, b'D', b"S\0");
        expect_kind(&mut stream, b't');
        let t = expect_kind(&mut stream, b'T');
        assert_eq!(first_column_type(&t), (oid, 4, -1), "{sql}");
        send(&mut stream, b'S', b"");
        expect_kind(&mut stream, b'Z');
    }
}

// tracked: #3562
#[test]
fn binary_result_request_is_rejected_unsupported() {
    let (addr, _guard) = spawn();
    let mut stream = authenticate_to_ready_for_query(addr, "alice", "correct-horse");
    send(&mut stream, b'P', &parse_msg("SELECT 'int4'::regtype", &[]));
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
fn declared_reg_type_parameters_are_rejected_unsupported() {
    for oid in [2206, 24, 4089] {
        let (addr, _guard) = spawn();
        let mut stream = authenticate_to_ready_for_query(addr, "alice", "correct-horse");
        send(&mut stream, b'P', &parse_msg("SELECT $1::int4", &[oid]));
        let err = String::from_utf8_lossy(&expect_kind(&mut stream, b'E')).to_string();
        assert!(err.contains("0A000"), "{oid}: {err:?}");
        send(&mut stream, b'S', b"");
        expect_kind(&mut stream, b'Z');
    }
}

/// 準備済み文は解決結果を持ち回らず、Execute のたびに文と同じ読み取り元から解決し直す。
#[test]
fn prepared_statement_resolves_again_on_every_execute() {
    let (addr, _guard) = spawn();
    let mut stream = authenticate_to_ready_for_query(addr, "alice", "correct-horse");
    for ddl in ["CREATE SCHEMA app", "CREATE TYPE app.mood AS ENUM ('a')"] {
        send_simple_query(&mut stream, ddl);
        let _ = read_command_complete(&mut stream);
        read_ready_for_query(&mut stream);
    }
    send(
        &mut stream,
        b'P',
        &parse_body("s1", "SELECT 'app.mood'::regtype::text", 0),
    );
    expect_kind(&mut stream, b'1');
    let run = |stream: &mut Stream| {
        send(stream, b'B', &bind_body("", "s1"));
        send(stream, b'E', &execute_body("", 0));
        send(stream, b'S', b"");
        expect_kind(stream, b'2');
        let first = read_message(stream);
        let mut rest = Vec::new();
        loop {
            let (k, b) = read_message(stream);
            if k == b'Z' {
                break;
            }
            rest.push((k, b));
        }
        (first, rest)
    };
    let (first, _) = run(&mut stream);
    assert_eq!(first.0, b'D', "first execute should return a row");
    assert!(String::from_utf8_lossy(&first.1).contains("app.mood"));
    send_simple_query(&mut stream, "DROP TYPE app.mood");
    let _ = read_command_complete(&mut stream);
    read_ready_for_query(&mut stream);
    let (second, _) = run(&mut stream);
    assert_eq!(
        second.0, b'E',
        "dropped type must not resolve from a stale result"
    );
    assert!(String::from_utf8_lossy(&second.1).contains("42704"));
}

fn simple_ddl(stream: &mut Stream, sql: &str) {
    send_simple_query(stream, sql);
    let _ = read_command_complete(stream);
    read_ready_for_query(stream);
}

fn simple_value(stream: &mut Stream, sql: &str) -> String {
    send_simple_query(stream, sql);
    let _ = read_row_description_with_typmods(stream);
    let row = read_data_row(stream);
    assert_eq!(read_command_complete(stream), "SELECT 1", "{sql}");
    read_ready_for_query(stream);
    row.first().cloned().flatten().expect("a value")
}

/// 準備済み文 `name` を 1 回 Bind・Execute し、行かエラーの本文を返す。
fn execute_prepared(stream: &mut Stream, name: &str) -> (u8, String) {
    send(stream, b'B', &bind_body("", name));
    send(stream, b'E', &execute_body("", 0));
    send(stream, b'S', b"");
    expect_kind(stream, b'2');
    let (kind, body) = read_message(stream);
    while read_message(stream).0 != b'Z' {}
    (kind, String::from_utf8_lossy(&body).to_string())
}

#[test]
fn own_schema_regnamespace_round_trips_in_the_simple_query_protocol() {
    let (addr, _guard) = spawn();
    let mut stream = authenticate_to_ready_for_query(addr, "alice", "correct-horse");
    simple_ddl(&mut stream, "CREATE SCHEMA app");
    send_simple_query(&mut stream, "SELECT 'app'::regnamespace AS c");
    let columns = read_row_description_with_typmods(&mut stream);
    assert_eq!(columns, vec![("c".to_string(), 4089, 4, -1)]);
    assert_eq!(read_data_row(&mut stream), vec![Some("app".to_string())]);
    assert_eq!(read_command_complete(&mut stream), "SELECT 1");
    read_ready_for_query(&mut stream);
    let oid = simple_value(&mut stream, "SELECT 'app'::regnamespace::oid");
    let by_oid = format!("SELECT {oid}::regnamespace");
    assert_eq!(simple_value(&mut stream, &by_oid), "app");
    simple_ddl(&mut stream, "ALTER SCHEMA app RENAME TO renamed");
    assert_eq!(simple_value(&mut stream, &by_oid), "renamed");
}

/// 拡張クエリでも往復でき、同じ準備済み文は改名の後に解決し直す。
#[test]
fn own_schema_regnamespace_prepared_statements_follow_rename() {
    let (addr, _guard) = spawn();
    let mut stream = authenticate_to_ready_for_query(addr, "alice", "correct-horse");
    simple_ddl(&mut stream, "CREATE SCHEMA app");
    let oid = simple_value(&mut stream, "SELECT 'app'::regnamespace::oid");
    for (name, sql) in [
        ("by_oid", format!("SELECT {oid}::regnamespace")),
        ("by_name", "SELECT 'app'::regnamespace::oid".to_string()),
    ] {
        send(&mut stream, b'P', &parse_body(name, &sql, 0));
        expect_kind(&mut stream, b'1');
        send(&mut stream, b'S', b"");
        expect_kind(&mut stream, b'Z');
    }
    let (kind, row) = execute_prepared(&mut stream, "by_oid");
    assert_eq!(kind, b'D', "{row}");
    assert!(row.ends_with("app"), "{row:?}");
    let (kind, row) = execute_prepared(&mut stream, "by_name");
    assert_eq!(kind, b'D', "{row}");
    assert!(row.ends_with(&oid), "{row:?}");

    simple_ddl(&mut stream, "ALTER SCHEMA app RENAME TO renamed");

    let (kind, row) = execute_prepared(&mut stream, "by_oid");
    assert_eq!(kind, b'D', "{row}");
    assert!(row.ends_with("renamed"), "{row:?}");
    let (kind, err) = execute_prepared(&mut stream, "by_name");
    assert_eq!(kind, b'E', "the old name must not resolve");
    assert!(err.contains("3F000"), "{err:?}");
}
