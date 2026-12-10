//! 拡張クエリの `INSERT ... ON CONFLICT (列)` の索引推論の失敗（`42P10`）が、PG17 と同じく Bind の段で返ること
//! （SQL-49・SQL-80・WIRE-16 のポインタ、Issue #3933。設計記録: `docs/design/sql-upsert.md`）を、生バイトの wire
//! クライアント越しに固定する。Execute の判定は多重防御として残る。

use crate::common;
use crate::temp_db;

use std::sync::Arc;

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::storage::Storage;

use common::*;

fn new_core() -> (Arc<EngineCore>, temp_db::CleanupGuard) {
    let path = temp_db::unique_db_path("sql3933-conflict-bind");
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

fn connect_as(addr: std::net::SocketAddr, user: &str) -> std::net::TcpStream {
    authenticate_to_ready_for_query(addr, user, "correct-horse")
}

fn start(core: Arc<EngineCore>) -> std::net::SocketAddr {
    let users_path = write_user_store_file(&[
        ("alice", "tenant-a", "correct-horse"),
        ("bob", "tenant-b", "correct-horse"),
        ("carol", "tenant-c", "correct-horse"),
    ]);
    spawn_server_with_engine_ddl_users(&users_path, core, &["alice", "bob", "carol"])
}

fn expect_tag(stream: &mut std::net::TcpStream, sql: &str, tag: &str, status: u8) {
    send_simple_query(stream, sql);
    assert_eq!(read_command_complete(stream), tag, "{sql}");
    assert_eq!(read_ready_for_query_status(stream), status, "{sql}");
}

fn count_rows(stream: &mut std::net::TcpStream) -> usize {
    send_simple_query(stream, "SELECT id FROM t ORDER BY id LIMIT 10");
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

/// `t(id PK, code, n)`（`code` に一意索引は無い）に 1 行。
fn seed(stream: &mut std::net::TcpStream) {
    expect_tag(
        stream,
        "CREATE TABLE t (id BIGINT PRIMARY KEY, code TEXT, n INTEGER);",
        "CREATE TABLE",
        b'I',
    );
    expect_tag(
        stream,
        "INSERT INTO t (id, code, n) VALUES (1, 'c1', 1) USING OPERATION_ID 'seed';",
        "INSERT 0 1",
        b'I',
    );
}

fn bind_with_params(portal: &str, statement: &str, values: &[&str]) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(portal.as_bytes());
    body.push(0);
    body.extend_from_slice(statement.as_bytes());
    body.push(0);
    body.extend_from_slice(&0i16.to_be_bytes());
    body.extend_from_slice(&(values.len() as i16).to_be_bytes());
    for v in values {
        body.extend_from_slice(&(v.len() as i32).to_be_bytes());
        body.extend_from_slice(v.as_bytes());
    }
    body.extend_from_slice(&0i16.to_be_bytes());
    body
}

fn send_sync(stream: &mut std::net::TcpStream) {
    send_length_prefixed_message(stream, b'S', b"");
}

fn ext_parse(stream: &mut std::net::TcpStream, statement: &str, sql: &str) {
    send_length_prefixed_message(stream, b'P', &parse_body(statement, sql, 0));
    let (kind, body) = read_message(stream);
    assert_eq!(
        kind,
        b'1',
        "ParseComplete: {}",
        String::from_utf8_lossy(&body)
    );
}

fn ext_bind(stream: &mut std::net::TcpStream, portal: &str, statement: &str, values: &[&str]) {
    send_length_prefixed_message(stream, b'B', &bind_with_params(portal, statement, values));
    let (kind, body) = read_message(stream);
    assert_eq!(
        kind,
        b'2',
        "BindComplete: {}",
        String::from_utf8_lossy(&body)
    );
}

/// Bind・Execute・Sync を 1 パイプラインで送り、Bind の段の `ErrorResponse` の本文を返す。
/// Execute は読み捨てられ、2 つ目の `ErrorResponse` も `BindComplete` も出ない。
fn bind_execute_sync_expect_bind_error(
    stream: &mut std::net::TcpStream,
    portal: &str,
    statement: &str,
    values: &[&str],
    status: u8,
) -> Vec<u8> {
    send_length_prefixed_message(stream, b'B', &bind_with_params(portal, statement, values));
    send_length_prefixed_message(stream, b'E', &execute_body(portal, 0));
    send_sync(stream);
    let (kind, body) = read_message(stream);
    assert_eq!(
        kind,
        b'E',
        "ErrorResponse at Bind: {}",
        String::from_utf8_lossy(&body)
    );
    assert!(
        String::from_utf8_lossy(&body).contains("42P10"),
        "{}",
        String::from_utf8_lossy(&body)
    );
    assert_eq!(read_ready_for_query_status(stream), status);
    body
}

const UPS_PARAM: &str =
    "INSERT INTO t (id, code, n) VALUES ($1, $2, $3) ON CONFLICT (code) DO NOTHING";
const UPS_LIT: &str =
    "INSERT INTO t (id, code, n) VALUES (4, 'c1', 4) ON CONFLICT (code) DO UPDATE SET n = 9";

#[test]
fn autocommit_named_and_unnamed_forms_fail_at_bind() {
    let (core, _guard) = new_core();
    let addr = start(core);
    let mut s = connect_as(addr, "alice");
    seed(&mut s);
    for (name, name2, portal) in [("", "", ""), ("st1", "st2", "pt")] {
        ext_parse(&mut s, name, UPS_PARAM);
        bind_execute_sync_expect_bind_error(&mut s, portal, name, &["2", "c1", "2"], b'I');
        ext_parse(&mut s, name2, UPS_LIT);
        bind_execute_sync_expect_bind_error(&mut s, portal, name2, &[], b'I');
    }
    assert_eq!(count_rows(&mut s), 1);
}

#[test]
fn describe_statement_still_succeeds_and_bind_fails() {
    let (core, _guard) = new_core();
    let addr = start(core);
    let mut s = connect_as(addr, "alice");
    seed(&mut s);
    ext_parse(&mut s, "st", UPS_PARAM);
    send_length_prefixed_message(&mut s, b'D', b"Sst\0");
    send_sync(&mut s);
    let (k1, _) = read_message(&mut s);
    assert_eq!(k1, b't', "ParameterDescription");
    let (k2, _) = read_message(&mut s);
    assert_eq!(k2, b'n', "NoData");
    assert_eq!(read_ready_for_query_status(&mut s), b'I');
    bind_execute_sync_expect_bind_error(&mut s, "", "st", &["2", "c1", "2"], b'I');
}

#[test]
fn in_transaction_bind_error_fails_the_tx_and_rollback_leaves_no_rows() {
    let (core, _guard) = new_core();
    let addr = start(core);
    let mut s = connect_as(addr, "alice");
    seed(&mut s);
    expect_tag(&mut s, "BEGIN;", "BEGIN", b'T');
    ext_parse(&mut s, "st", UPS_PARAM);
    bind_execute_sync_expect_bind_error(&mut s, "", "st", &["2", "c1", "2"], b'E');
    expect_tag(&mut s, "ROLLBACK;", "ROLLBACK", b'I');
    assert_eq!(count_rows(&mut s), 1);
}

#[test]
fn in_transaction_after_drop_index_fails_at_bind() {
    let (core, _guard) = new_core();
    let addr = start(core);
    let mut s = connect_as(addr, "alice");
    seed(&mut s);
    expect_tag(
        &mut s,
        "CREATE UNIQUE INDEX t_code ON t (code);",
        "CREATE INDEX",
        b'I',
    );
    expect_tag(&mut s, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut s, "DROP INDEX t_code;", "DROP INDEX", b'T');
    ext_parse(&mut s, "st", UPS_PARAM);
    bind_execute_sync_expect_bind_error(&mut s, "", "st", &["2", "c1", "2"], b'E');
    expect_tag(&mut s, "ROLLBACK;", "ROLLBACK", b'I');
}

#[test]
fn valid_inference_still_binds_and_executes() {
    let (core, _guard) = new_core();
    let addr = start(core);
    let mut s = connect_as(addr, "alice");
    seed(&mut s);
    expect_tag(
        &mut s,
        "CREATE UNIQUE INDEX t_code ON t (code);",
        "CREATE INDEX",
        b'I',
    );
    ext_parse(&mut s, "st", UPS_PARAM);
    ext_bind(&mut s, "", "st", &["2", "c1", "2"]);
    send_length_prefixed_message(&mut s, b'E', &execute_body("", 0));
    send_sync(&mut s);
    assert_eq!(read_command_complete(&mut s), "INSERT 0 0");
    assert_eq!(read_ready_for_query_status(&mut s), b'I');
}

/// Bind の後、Execute の前に別接続が索引を落とすと、Execute の判定が `42P10` を返す（多重防御）。
#[test]
fn drop_index_between_bind_and_execute_is_rejected_at_execute() {
    let (core, _guard) = new_core();
    let addr = start(core);
    let mut s = connect_as(addr, "alice");
    seed(&mut s);
    expect_tag(
        &mut s,
        "CREATE UNIQUE INDEX t_code ON t (code);",
        "CREATE INDEX",
        b'I',
    );
    ext_parse(&mut s, "st", UPS_PARAM);
    ext_bind(&mut s, "p", "st", &["2", "c1", "2"]);
    let mut other = connect_as(addr, "alice");
    expect_tag(&mut other, "DROP INDEX t_code;", "DROP INDEX", b'I');
    send_length_prefixed_message(&mut s, b'E', &execute_body("p", 0));
    expect_error_response_with_sqlstate(&mut s, "42P10");
    send_sync(&mut s);
    assert_eq!(read_ready_for_query_status(&mut s), b'I');
    assert_eq!(count_rows(&mut s), 1);
}

/// 3 テナント（alice・bob・carol）で Bind の段・文言が同じで、列名・値・件数を含まない。
#[test]
fn bind_error_is_identical_across_tenants_and_leaks_nothing() {
    let (core, _guard) = new_core();
    let addr = start(core);
    let mut a = connect_as(addr, "alice");
    seed(&mut a);
    let mut bodies = Vec::new();
    for user in ["alice", "bob", "carol"] {
        let mut s = connect_as(addr, user);
        ext_parse(&mut s, "st", UPS_PARAM);
        bodies.push(bind_execute_sync_expect_bind_error(
            &mut s,
            "",
            "st",
            &["2", "c1", "2"],
            b'I',
        ));
    }
    assert!(bodies.windows(2).all(|w| w[0] == w[1]));
    let text = String::from_utf8_lossy(&bodies[0]).into_owned();
    assert!(!text.contains("code") && !text.contains("c1"), "{text}");
    assert_eq!(count_rows(&mut a), 1);
}
