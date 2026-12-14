//! 中断 portal の保持行を手放す経路で、束縛した `WITH HOLD` の個体が閉じること（WIRE-27・TASK-347・TASK-348。
//! 設計記録: `docs/design/sql-cursor-with-hold.md`）。受理は `accept_with_hold_cursors_for_tests` で開ける。

use crate::common;

use crate::temp_db;

use std::io::Read;
use std::net::TcpStream;
use std::sync::Arc;

use engine::catalog::{ColumnDef, ColumnType, TableSchema};
use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::storage::Storage;

use common::*;

fn new_core() -> (Arc<EngineCore>, temp_db::CleanupGuard) {
    let path = temp_db::unique_db_path("wire27-with-hold-portal-release");
    let guard = temp_db::CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    storage
        .create_table(&TableSchema::new(
            "documents",
            vec![
                ColumnDef::new("embedding", ColumnType::Vector(3), false),
                ColumnDef::new("body", ColumnType::Text, false),
            ],
        ))
        .expect("create table");
    let ctx = engine::policy::PolicyContext::new("tenant-a").expect("tenant");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    for i in 1..=6u64 {
        let sql = format!(
            "INSERT INTO documents (id, embedding, body) VALUES ({i}, '[0.1,0.2,0.3]', 'r') USING OPERATION_ID 'seed-{i}'"
        );
        let mut session = engine::sql::mode::SessionState::default();
        core.execute_sql_in_session(&ctx, &mut session, &sql)
            .expect("seed");
    }
    (Arc::new(core.accept_with_hold_cursors_for_tests()), guard)
}

fn cstr_body(parts: &[&str], tail: &[u8]) -> Vec<u8> {
    let mut b = Vec::new();
    for p in parts {
        b.extend_from_slice(p.as_bytes());
        b.push(0);
    }
    b.extend_from_slice(tail);
    b
}

fn read_message(stream: &mut TcpStream) -> (u8, Vec<u8>) {
    let mut head = [0u8; 5];
    stream.read_exact(&mut head).expect("read head");
    let len = i32::from_be_bytes([head[1], head[2], head[3], head[4]]) as usize;
    let mut body = vec![0u8; len.saturating_sub(4)];
    stream.read_exact(&mut body).expect("read body");
    (head[0], body)
}

fn simple_ok(stream: &mut TcpStream, sql: &str) {
    send_simple_query(stream, sql);
    loop {
        let (k, body) = read_message(stream);
        assert_ne!(k, b'E', "{sql}: {}", String::from_utf8_lossy(&body));
        if k == b'Z' {
            return;
        }
    }
}

/// 簡易クエリの結果。`Ok` は受け取った `DataRow` の件数、`Err` は SQLSTATE 付きのエラー本文。
fn simple_result(stream: &mut TcpStream, sql: &str) -> Result<usize, String> {
    send_simple_query(stream, sql);
    let (mut rows, mut err) = (0, None);
    loop {
        let (k, body) = read_message(stream);
        match k {
            b'D' => rows += 1,
            b'E' => err = Some(String::from_utf8_lossy(&body).into_owned()),
            b'Z' => return err.map_or(Ok(rows), Err),
            _ => {}
        }
    }
}

fn sync(stream: &mut TcpStream) {
    send_length_prefixed_message(stream, b'S', b"");
    loop {
        if read_message(stream).0 == b'Z' {
            return;
        }
    }
}

fn parse_bind(stream: &mut TcpStream, portal: &str, sql: &str) {
    send_length_prefixed_message(
        stream,
        b'P',
        &cstr_body(&[portal, sql], &0i16.to_be_bytes()),
    );
    assert_eq!(read_message(stream).0, b'1');
    send_length_prefixed_message(
        stream,
        b'B',
        &cstr_body(&[portal, portal], &[0, 0, 0, 0, 0, 0]),
    );
    assert_eq!(read_message(stream).0, b'2');
}

/// 1 行 + `PortalSuspended` を受け取る（`FETCH 3` の 3 行のうち 1 行を送り、2 行を保持する）。
fn execute_suspending(stream: &mut TcpStream, portal: &str, max_rows: i32) {
    send_length_prefixed_message(stream, b'E', &cstr_body(&[portal], &max_rows.to_be_bytes()));
    assert_eq!(read_message(stream).0, b'D');
    assert_eq!(read_message(stream).0, b's');
}

fn connect(core: Arc<EngineCore>) -> TcpStream {
    let users = write_user_store_file(&[("alice", "tenant-a", "correct-horse")]);
    let addr = spawn_server_with_engine(&users, core);
    authenticate_to_ready_for_query(addr, "alice", "correct-horse")
}

fn begin_with_hold_cursor(stream: &mut TcpStream) {
    simple_ok(stream, "BEGIN");
    simple_ok(
        stream,
        "DECLARE c CURSOR WITH HOLD FOR SELECT id FROM documents LIMIT 100",
    );
}

fn assert_code(r: Result<usize, String>, code: &str) {
    let e = r.expect_err("expected an error");
    assert!(e.contains(code), "expected {code}, got {e:?}");
}

#[test]
fn named_suspended_portal_blocks_other_fetch_with_55000() {
    let (core, _g) = new_core();
    let mut s = connect(core);
    begin_with_hold_cursor(&mut s);
    parse_bind(&mut s, "p", "FETCH 3 FROM c");
    execute_suspending(&mut s, "p", 1);
    sync(&mut s);
    assert_code(simple_result(&mut s, "FETCH 1 FROM c"), "55000");
}

#[test]
fn anonymous_suspended_portal_is_closed_before_simple_query() {
    let (core, _g) = new_core();
    let mut s = connect(core);
    begin_with_hold_cursor(&mut s);
    parse_bind(&mut s, "", "FETCH 3 FROM c");
    execute_suspending(&mut s, "", 1);
    assert_code(simple_result(&mut s, "FETCH 1 FROM c"), "34000");
}

#[test]
fn suspended_portal_across_sync_then_commit_closes_the_cursor() {
    let (core, _g) = new_core();
    let mut s = connect(core);
    begin_with_hold_cursor(&mut s);
    parse_bind(&mut s, "p", "FETCH 3 FROM c");
    execute_suspending(&mut s, "p", 1);
    sync(&mut s);
    simple_ok(&mut s, "COMMIT");
    assert_code(simple_result(&mut s, "FETCH 1 FROM c"), "34000");
}

#[test]
fn completed_portal_then_commit_keeps_the_held_cursor() {
    let (core, _g) = new_core();
    let mut s = connect(core);
    begin_with_hold_cursor(&mut s);
    parse_bind(&mut s, "p", "FETCH 3 FROM c");
    send_length_prefixed_message(&mut s, b'E', &cstr_body(&["p"], &0i32.to_be_bytes()));
    for _ in 0..3 {
        assert_eq!(read_message(&mut s).0, b'D');
    }
    assert_eq!(read_message(&mut s).0, b'C');
    sync(&mut s);
    simple_ok(&mut s, "COMMIT");
    assert_eq!(simple_result(&mut s, "FETCH 1 FROM c"), Ok(1));
}

#[test]
fn resumed_portal_completing_releases_the_unsent_rows_mark() {
    let (core, _g) = new_core();
    let mut s = connect(core);
    begin_with_hold_cursor(&mut s);
    parse_bind(&mut s, "p", "FETCH 3 FROM c");
    execute_suspending(&mut s, "p", 1);
    send_length_prefixed_message(&mut s, b'E', &cstr_body(&["p"], &0i32.to_be_bytes()));
    for _ in 0..2 {
        assert_eq!(read_message(&mut s).0, b'D');
    }
    assert_eq!(read_message(&mut s).0, b'C');
    sync(&mut s);
    assert_eq!(simple_result(&mut s, "FETCH 1 FROM c"), Ok(1));
}

#[test]
fn close_portal_inside_tx_then_commit_does_not_carry_the_cursor_over() {
    let (core, _g) = new_core();
    let mut s = connect(core);
    begin_with_hold_cursor(&mut s);
    parse_bind(&mut s, "p", "FETCH 3 FROM c");
    execute_suspending(&mut s, "p", 1);
    let mut body = vec![b'P'];
    body.extend_from_slice(&cstr_body(&["p"], &[]));
    send_length_prefixed_message(&mut s, b'C', &body);
    assert_eq!(read_message(&mut s).0, b'3');
    sync(&mut s);
    simple_ok(&mut s, "COMMIT");
    assert_code(simple_result(&mut s, "FETCH 1 FROM c"), "34000");
}

#[test]
fn close_statement_inside_tx_then_commit_does_not_carry_the_cursor_over() {
    let (core, _g) = new_core();
    let mut s = connect(core);
    begin_with_hold_cursor(&mut s);
    parse_bind(&mut s, "p", "FETCH 3 FROM c");
    execute_suspending(&mut s, "p", 1);
    let mut body = vec![b'S'];
    body.extend_from_slice(&cstr_body(&["p"], &[]));
    send_length_prefixed_message(&mut s, b'C', &body);
    assert_eq!(read_message(&mut s).0, b'3');
    sync(&mut s);
    simple_ok(&mut s, "COMMIT");
    assert_code(simple_result(&mut s, "FETCH 1 FROM c"), "34000");
}
