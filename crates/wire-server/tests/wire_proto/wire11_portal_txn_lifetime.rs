//! 明示トランザクション内の名前付き portal を Sync を越えて保持する契約
//! （WIRE-11・SQL-31・TASK-221・Issue #1174）の層 A 結合テスト。
//!
//! `extended_query::handle_sync` は `BEGIN` 中（同一トランザクション世代で
//! Bind した名前付き portal のみ）を保持し、それ以外は全破棄する。Sync を
//! 越えた portal は `COMMIT`／`ROLLBACK`／abort で次メッセージ処理の先頭で
//! 失効する（`handshake::post_auth_loop`）。

use crate::common;

use crate::temp_db;

use std::net::TcpStream;
use std::sync::Arc;

use engine::catalog::{ColumnDef, ColumnType, TableSchema};
use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::storage::Storage;

use common::*;

fn connect() -> (TcpStream, temp_db::CleanupGuard) {
    let path = temp_db::unique_db_path("wire11-portal-txn-lifetime");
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
    let core = Arc::new(EngineCore::from_storage(
        storage,
        Box::new(CpuScalarProvider),
    ));
    let users_path = write_user_store_file(&[("alice", "tenant-a", "correct-horse")]);
    let addr = spawn_server_with_engine(&users_path, Arc::clone(&core));
    let mut stream = authenticate_to_ready_for_query(addr, "alice", "correct-horse");
    for id in 1..=2 {
        send_simple_query(
            &mut stream,
            &format!(
                "INSERT INTO documents (id, embedding, body) VALUES ({id}, '[0.1,0.2,0.3]', 'row') USING OPERATION_ID 'op-1174-{id}'"
            ),
        );
        assert_eq!(read_command_complete(&mut stream), "INSERT 0 1");
        read_ready_for_query(&mut stream);
    }
    (stream, guard)
}

fn simple(stream: &mut TcpStream, sql: &str, tag: &str) {
    send_simple_query(stream, sql);
    assert_eq!(read_command_complete(stream), tag);
    read_ready_for_query(stream);
}

fn sync_expect(stream: &mut TcpStream, status: u8) {
    send_length_prefixed_message(stream, b'S', b"");
    let (kind, body) = read_message(stream);
    assert_eq!(kind, b'Z', "expected ReadyForQuery");
    assert_eq!(body.last().copied(), Some(status));
}

fn parse(stream: &mut TcpStream, statement: &str, sql: &str) {
    send_length_prefixed_message(stream, b'P', &parse_body(statement, sql, 0));
    assert_eq!(read_message(stream).0, b'1', "expected ParseComplete");
}

fn bind(stream: &mut TcpStream, portal: &str, statement: &str) {
    send_length_prefixed_message(stream, b'B', &bind_body(portal, statement));
    assert_eq!(read_message(stream).0, b'2', "expected BindComplete");
}

fn execute_all(stream: &mut TcpStream, portal: &str, max_rows: i32) -> (usize, u8) {
    send_length_prefixed_message(stream, b'E', &execute_body(portal, max_rows));
    let mut rows = 0;
    loop {
        let (kind, _) = read_message(stream);
        match kind {
            b'D' => rows += 1,
            b'C' | b's' => return (rows, kind),
            other => panic!("unexpected message {:?}", other as char),
        }
    }
}

/// portal 不在で Execute が拒否され（行を送出せず）、Sync で回復する。
fn assert_execute_rejected(stream: &mut TcpStream, portal: &str, status: u8) {
    send_length_prefixed_message(stream, b'E', &execute_body(portal, 0));
    let (kind, body) = read_message(stream);
    assert_eq!(kind, b'E', "portal must not be usable");
    assert!(
        String::from_utf8_lossy(&body).contains("C08P01"),
        "expected 08P01 for a missing portal"
    );
    sync_expect(stream, status);
}

const SELECT: &str = "SELECT id FROM documents LIMIT 10";

#[test]
fn named_portal_survives_sync_inside_transaction_and_is_describable() {
    let (mut s, _g) = connect();
    simple(&mut s, "BEGIN", "BEGIN");
    parse(&mut s, "s1", SELECT);
    bind(&mut s, "p1", "s1");
    sync_expect(&mut s, b'T');

    send_length_prefixed_message(&mut s, b'D', b"Pp1\0");
    assert_eq!(read_message(&mut s).0, b'T', "expected RowDescription");
    assert_eq!(execute_all(&mut s, "p1", 0), (2, b'C'));
    sync_expect(&mut s, b'T');
    simple(&mut s, "ROLLBACK", "ROLLBACK");
}

#[test]
fn suspended_portal_resumes_across_sync_inside_transaction() {
    let (mut s, _g) = connect();
    simple(&mut s, "BEGIN", "BEGIN");
    parse(&mut s, "s1", SELECT);
    bind(&mut s, "p1", "s1");
    assert_eq!(execute_all(&mut s, "p1", 1), (1, b's'));
    sync_expect(&mut s, b'T');
    assert_eq!(execute_all(&mut s, "p1", 0), (1, b'C'));
    sync_expect(&mut s, b'T');
    simple(&mut s, "ROLLBACK", "ROLLBACK");
}

#[test]
fn portals_are_discarded_at_sync_outside_transaction() {
    let (mut s, _g) = connect();
    parse(&mut s, "s1", SELECT);
    bind(&mut s, "p1", "s1");
    sync_expect(&mut s, b'I');
    assert_execute_rejected(&mut s, "p1", b'I');
}

#[test]
fn unnamed_portal_is_discarded_at_sync_inside_transaction() {
    let (mut s, _g) = connect();
    simple(&mut s, "BEGIN", "BEGIN");
    parse(&mut s, "s1", SELECT);
    bind(&mut s, "", "s1");
    sync_expect(&mut s, b'T');
    // エラーで明示トランザクションは Failed（'E'）になる。
    assert_execute_rejected(&mut s, "", b'E');
    simple(&mut s, "ROLLBACK", "ROLLBACK");
}

#[test]
fn retained_portal_expires_after_commit_or_rollback() {
    for end in ["COMMIT", "ROLLBACK"] {
        let (mut s, _g) = connect();
        simple(&mut s, "BEGIN", "BEGIN");
        parse(&mut s, "s1", SELECT);
        bind(&mut s, "p1", "s1");
        sync_expect(&mut s, b'T');
        simple(&mut s, end, end);
        assert_execute_rejected(&mut s, "p1", b'I');
    }
}

#[test]
fn retained_portal_does_not_leak_into_next_transaction_and_name_is_reusable() {
    let (mut s, _g) = connect();
    simple(&mut s, "BEGIN", "BEGIN");
    parse(&mut s, "s1", SELECT);
    bind(&mut s, "p1", "s1");
    sync_expect(&mut s, b'T');
    simple(&mut s, "COMMIT", "COMMIT");
    simple(&mut s, "BEGIN", "BEGIN");
    // 失効済みの旧 portal が重複名判定に残らない。
    bind(&mut s, "p1", "s1");
    assert_eq!(execute_all(&mut s, "p1", 0), (2, b'C'));
    sync_expect(&mut s, b'T');
    simple(&mut s, "ROLLBACK", "ROLLBACK");
}

#[test]
fn portal_bound_while_idle_is_discarded_when_begin_happens_in_same_cycle() {
    let (mut s, _g) = connect();
    parse(&mut s, "s1", SELECT);
    bind(&mut s, "p1", "s1");
    parse(&mut s, "sb", "BEGIN");
    bind(&mut s, "pb", "sb");
    assert_eq!(execute_all(&mut s, "pb", 0), (0, b'C'));
    sync_expect(&mut s, b'T');
    assert_execute_rejected(&mut s, "p1", b'E');
    simple(&mut s, "ROLLBACK", "ROLLBACK");
}

#[test]
fn retained_portal_is_discarded_by_extended_commit() {
    let (mut s, _g) = connect();
    simple(&mut s, "BEGIN", "BEGIN");
    parse(&mut s, "s1", SELECT);
    bind(&mut s, "p1", "s1");
    sync_expect(&mut s, b'T');
    parse(&mut s, "sc", "COMMIT");
    bind(&mut s, "pc", "sc");
    assert_eq!(execute_all(&mut s, "pc", 0), (0, b'C'));
    sync_expect(&mut s, b'I');
    assert_execute_rejected(&mut s, "p1", b'I');
}

/// Describe(Portal) がエラー `code` で拒否され、Sync 後の Tx 状態が `status` になる。
fn assert_describe_rejected(stream: &mut TcpStream, body: &[u8], code: &str, status: u8) {
    send_length_prefixed_message(stream, b'D', body);
    let (kind, reply) = read_message(stream);
    assert_eq!(kind, b'E', "expected ErrorResponse");
    assert!(
        String::from_utf8_lossy(&reply).contains(&format!("C{code}\0")),
        "expected {code}"
    );
    sync_expect(stream, status);
}

/// 簡易クエリの失敗で Tx を失敗させる。
fn fail_simple(stream: &mut TcpStream) {
    send_simple_query(stream, "SELECT id FROM no_such_table");
    assert_eq!(read_message(stream).0, b'E');
    assert_eq!(read_ready_for_query_status(stream), b'E');
}

/// 拡張クエリの失敗（以降のメッセージは Sync まで無視される）で Tx を失敗させる。
fn fail_extended(stream: &mut TcpStream) {
    send_length_prefixed_message(
        stream,
        b'P',
        &parse_body("bad", "SELECT id FROM no_such_table", 0),
    );
    send_length_prefixed_message(stream, b'B', &bind_body("bad", "bad"));
    send_length_prefixed_message(stream, b'E', &execute_body("bad", 0));
    send_length_prefixed_message(stream, b'S', b"");
    let mut errors = 0;
    loop {
        let (kind, body) = read_message(stream);
        match kind {
            b'E' => errors += 1,
            b'Z' => {
                assert_eq!(body.last().copied(), Some(b'E'));
                break;
            }
            _ => {}
        }
    }
    assert_eq!(errors, 1, "expected exactly one extended error");
}

/// 明示 Tx で `p1` を Bind（`suspend` なら 1 行で中断）して Sync を越えさせる。
fn retain_portal(stream: &mut TcpStream, suspend: bool) {
    parse(stream, "s1", SELECT);
    bind(stream, "p1", "s1");
    if suspend {
        assert_eq!(execute_all(stream, "p1", 1), (1, b's'));
    }
    sync_expect(stream, b'T');
}

#[test]
fn failed_tx_describe_of_retained_portal_is_25p02() {
    for suspend in [false, true] {
        for fail in [fail_simple, fail_extended] {
            let (mut s, _g) = connect();
            simple(&mut s, "BEGIN", "BEGIN");
            retain_portal(&mut s, suspend);
            fail(&mut s);
            assert_describe_rejected(&mut s, b"Pp1\0", "25P02", b'E');
            assert_describe_rejected(&mut s, b"Pp1\0", "25P02", b'E');
            simple(&mut s, "ROLLBACK", "ROLLBACK");
        }
    }
}

#[test]
fn describe_of_discarded_portal_is_08p01_after_rollback() {
    let (mut s, _g) = connect();
    simple(&mut s, "BEGIN", "BEGIN");
    retain_portal(&mut s, true);
    fail_simple(&mut s);
    simple(&mut s, "ROLLBACK", "ROLLBACK");
    assert_describe_rejected(&mut s, b"Pp1\0", "08P01", b'I');
    assert_execute_rejected(&mut s, "p1", b'I');
}

#[test]
fn describe_of_discarded_portal_is_08p01_after_rollback_to() {
    let (mut s, _g) = connect();
    simple(&mut s, "BEGIN", "BEGIN");
    simple(&mut s, "SAVEPOINT sp", "SAVEPOINT");
    retain_portal(&mut s, true);
    fail_simple(&mut s);
    simple(&mut s, "ROLLBACK TO SAVEPOINT sp", "ROLLBACK");
    assert_describe_rejected(&mut s, b"Pp1\0", "08P01", b'E');
    simple(&mut s, "ROLLBACK TO SAVEPOINT sp", "ROLLBACK");
    assert_execute_rejected(&mut s, "p1", b'E');
    simple(&mut s, "ROLLBACK", "ROLLBACK");
}

#[test]
fn describe_of_unknown_portal_is_25p02_only_in_failed_transaction() {
    let (mut s, _g) = connect();
    assert_describe_rejected(&mut s, b"Pnosuch\0", "08P01", b'I');
    simple(&mut s, "BEGIN", "BEGIN");
    fail_simple(&mut s);
    assert_describe_rejected(&mut s, b"Pnosuch\0", "25P02", b'E');
    // 本体の構造検証は状態の判定より先。
    assert_describe_rejected(&mut s, b"Pnosuch", "08P01", b'E');
    simple(&mut s, "ROLLBACK", "ROLLBACK");
}

#[test]
fn retained_portal_is_discarded_before_the_sync_that_follows_the_failure() {
    let (mut s, _g) = connect();
    simple(&mut s, "BEGIN", "BEGIN");
    retain_portal(&mut s, true);
    fail_simple(&mut s);
    // portal が残っていれば重複名で拒否される。BindComplete は破棄済みであることを示す。
    parse(&mut s, "rb", "ROLLBACK");
    bind(&mut s, "p1", "rb");
    sync_expect(&mut s, b'E');
    simple(&mut s, "ROLLBACK", "ROLLBACK");
}

// 同じ Sync のサイクルで生きている portal（Issue #4574）。簡易クエリの割り込みで Tx が失敗する。

/// `ParseComplete`・`BindComplete` まで（Sync しない）。
fn parse_bind(stream: &mut TcpStream, portal: &str, statement: &str, sql: &str) {
    parse(stream, statement, sql);
    bind(stream, portal, statement);
}

/// Describe(Portal) の応答の種別（`T`・`n`）。エラーは本文つきで失敗させ、Sync はしない。
fn describe_kind(stream: &mut TcpStream, body: &[u8]) -> u8 {
    send_length_prefixed_message(stream, b'D', body);
    let (kind, reply) = read_message(stream);
    assert_ne!(kind, b'E', "{}", String::from_utf8_lossy(&reply));
    kind
}

#[test]
fn failed_tx_describe_of_live_row_portal_is_25p02() {
    let returning =
        "INSERT INTO documents (id, embedding, body) VALUES (3, '[0.1,0.2,0.3]', 'row') \
                     RETURNING id USING OPERATION_ID 'op-4574'";
    for (sql, suspend) in [(SELECT, false), (SELECT, true), (returning, false)] {
        let (mut s, _g) = connect();
        simple(&mut s, "BEGIN", "BEGIN");
        parse_bind(&mut s, "p1", "s1", sql);
        if suspend {
            assert_eq!(execute_all(&mut s, "p1", 1), (1, b's'));
        }
        fail_simple(&mut s);
        send_length_prefixed_message(&mut s, b'D', b"Pp1\0");
        let (kind, reply) = read_message(&mut s);
        assert_eq!(kind, b'E', "{sql}");
        let reply = String::from_utf8_lossy(&reply);
        assert!(reply.contains("C25P02\0"), "{sql}: {reply}");
        assert!(!reply.contains("documents"), "{reply}");
        sync_expect(&mut s, b'E');
        simple(&mut s, "ROLLBACK", "ROLLBACK");
    }
}

/// 無名 portal は簡易クエリが破棄するため、見つからない portal として `25P02` になる。
#[test]
fn failed_tx_describe_of_unnamed_portal_is_25p02() {
    let (mut s, _g) = connect();
    simple(&mut s, "BEGIN", "BEGIN");
    parse_bind(&mut s, "", "s1", SELECT);
    fail_simple(&mut s);
    assert_describe_rejected(&mut s, b"P\0", "25P02", b'E');
    simple(&mut s, "ROLLBACK", "ROLLBACK");
}

#[test]
fn failed_tx_describe_of_live_portal_without_columns_is_no_data() {
    let insert = "INSERT INTO documents (id, embedding, body) VALUES (3, '[0.1,0.2,0.3]', 'row') \
                  USING OPERATION_ID 'op-4574'";
    for sql in [insert, "MOVE 1 IN c", "/* empty */"] {
        let (mut s, _g) = connect();
        simple(&mut s, "BEGIN", "BEGIN");
        simple(
            &mut s,
            "DECLARE c CURSOR FOR SELECT id FROM documents LIMIT 10",
            "DECLARE CURSOR",
        );
        parse_bind(&mut s, "p1", "s1", sql);
        fail_simple(&mut s);
        assert_eq!(describe_kind(&mut s, b"Pp1\0"), b'n', "{sql}");
        sync_expect(&mut s, b'E');
        simple(&mut s, "ROLLBACK", "ROLLBACK");
    }
}

/// 機械的に Describe するクライアントも `ROLLBACK` で Tx を抜けられる。
#[test]
fn failed_tx_describe_then_execute_of_rollback_portal_leaves_the_transaction() {
    let (mut s, _g) = connect();
    simple(&mut s, "BEGIN", "BEGIN");
    fail_simple(&mut s);
    parse_bind(&mut s, "p1", "rb", "ROLLBACK");
    assert_eq!(describe_kind(&mut s, b"Pp1\0"), b'n');
    send_length_prefixed_message(&mut s, b'E', &execute_body("p1", 0));
    assert_eq!(read_command_complete(&mut s), "ROLLBACK");
    sync_expect(&mut s, b'I');
}

/// 同じサイクルで回復した後の Describe の応答（`ROLLBACK`・savepoint の前後の portal への `ROLLBACK TO`）。
#[test]
fn describe_of_live_portal_after_recovery_in_the_same_cycle_returns_columns() {
    let (mut s, _g) = connect();
    simple(&mut s, "BEGIN", "BEGIN");
    parse_bind(&mut s, "p1", "s1", SELECT);
    fail_simple(&mut s);
    simple(&mut s, "ROLLBACK", "ROLLBACK");
    assert_eq!(describe_kind(&mut s, b"Pp1\0"), b'T');
    sync_expect(&mut s, b'I');

    for savepoint_first in [false, true] {
        let (mut s, _g) = connect();
        simple(&mut s, "BEGIN", "BEGIN");
        if savepoint_first {
            simple(&mut s, "SAVEPOINT sp", "SAVEPOINT");
        }
        parse_bind(&mut s, "p1", "s1", SELECT);
        if !savepoint_first {
            simple(&mut s, "SAVEPOINT sp", "SAVEPOINT");
        }
        fail_simple(&mut s);
        simple(&mut s, "ROLLBACK TO SAVEPOINT sp", "ROLLBACK");
        assert_eq!(describe_kind(&mut s, b"Pp1\0"), b'T', "{savepoint_first}");
        sync_expect(&mut s, b'T');
        simple(&mut s, "ROLLBACK", "ROLLBACK");
    }
}
