//! アドバイザリロックの関数（Issue #4531）の pg wire 結合テスト。
//! 切断による解放は `tests/wire4531_advisory_lock_disconnect.rs`。

use crate::common;

use crate::temp_db;

use std::net::TcpStream;
use std::sync::Arc;

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::storage::Storage;

use common::*;

const PASSWORD: &str = "correct-horse";
const BOOL_OID: i32 = 16;
const TEXT_OID: i32 = 25;

fn server() -> (std::net::SocketAddr, temp_db::CleanupGuard) {
    let path = temp_db::unique_db_path("wire-advisory-lock");
    let guard = temp_db::CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    let core = Arc::new(EngineCore::from_storage(
        storage,
        Box::new(CpuScalarProvider),
    ));
    let users = write_user_store_file(&[("alice", "tenant-a", PASSWORD)]);
    (spawn_server_with_engine(&users, core), guard)
}

fn login(addr: std::net::SocketAddr) -> TcpStream {
    let mut stream = TcpStream::connect(addr).expect("connect");
    send_ssl_request_and_startup(&mut stream, "alice", "app");
    assert_eq!(read_auth_request_type(&mut stream), 3);
    send_password_message(&mut stream, PASSWORD);
    until_ready(&mut stream);
    stream
}

fn connect() -> (TcpStream, temp_db::CleanupGuard) {
    let (addr, guard) = server();
    (login(addr), guard)
}

fn until_ready(stream: &mut TcpStream) -> Vec<(u8, Vec<u8>)> {
    let mut out = Vec::new();
    loop {
        let msg = read_message(stream);
        let done = msg.0 == b'Z';
        out.push(msg);
        if done {
            return out;
        }
    }
}

fn simple(stream: &mut TcpStream, sql: &str) -> Vec<(u8, Vec<u8>)> {
    send_simple_query(stream, sql);
    until_ready(stream)
}

fn tags(msgs: &[(u8, Vec<u8>)]) -> String {
    msgs.iter().map(|(t, _)| *t as char).collect()
}

fn body_of(msgs: &[(u8, Vec<u8>)], tag: u8) -> &[u8] {
    &msgs
        .iter()
        .find(|(t, _)| *t == tag)
        .unwrap_or_else(|| panic!("missing {:?} in {msgs:?}", tag as char))
        .1
}

fn field(body: &[u8], code: u8) -> String {
    body.split(|b| *b == 0)
        .find(|f| f.first() == Some(&code))
        .map(|f| String::from_utf8_lossy(&f[1..]).into_owned())
        .expect("field")
}

/// 先頭の DataRow の先頭セル（テキスト形式）。
fn value(msgs: &[(u8, Vec<u8>)]) -> String {
    String::from_utf8_lossy(&body_of(msgs, b'D')[6..]).into_owned()
}

/// RowDescription の先頭列の（列名, 型 OID）。
fn column(msgs: &[(u8, Vec<u8>)]) -> (String, i32) {
    let body = body_of(msgs, b'T');
    let end = 2 + body[2..].iter().position(|b| *b == 0).expect("nul");
    let name = String::from_utf8_lossy(&body[2..end]).into_owned();
    let oid = i32::from_be_bytes(body[end + 7..end + 11].try_into().expect("oid"));
    (name, oid)
}

#[test]
fn simple_query_returns_columns_values_and_the_unowned_warning() {
    let (mut s, _g) = connect();
    let r = simple(&mut s, "SELECT pg_advisory_lock(72707369)");
    assert_eq!(column(&r), ("pg_advisory_lock".to_string(), TEXT_OID));
    assert_eq!(value(&r), "");
    let r = simple(&mut s, "SELECT pg_catalog.pg_try_advisory_lock(72707369)");
    assert_eq!(column(&r), ("pg_try_advisory_lock".to_string(), BOOL_OID));
    assert_eq!(value(&r), "t");
    let r = simple(&mut s, "SELECT pg_advisory_unlock_all()");
    assert_eq!(tags(&r), "TDCZ");
    let r = simple(&mut s, "SELECT pg_advisory_unlock(72707369)");
    assert_eq!(value(&r), "f");
    let notice = body_of(&r, b'N');
    assert_eq!(field(notice, b'S'), "WARNING");
    assert_eq!(field(notice, b'C'), "01000");
    assert_eq!(
        field(notice, b'M'),
        "you don't own a lock of type ExclusiveLock"
    );
}

#[test]
fn a_multi_statement_message_runs_each_call() {
    let (mut s, _g) = connect();
    let r = simple(
        &mut s,
        "SELECT pg_advisory_lock(1); SELECT pg_advisory_unlock(1)",
    );
    assert_eq!(tags(&r), "TDCTDCZ");
}

/// Describe はロックを取らず、Execute だけが取る。
#[test]
fn extended_query_describes_without_locking() {
    let (mut s, _g) = connect();
    send_length_prefixed_message(
        &mut s,
        b'P',
        &parse_body("q", "SELECT pg_advisory_lock(5)", 0),
    );
    send_length_prefixed_message(&mut s, b'D', b"Sq\0");
    send_length_prefixed_message(&mut s, b'S', &[]);
    let r = until_ready(&mut s);
    assert_eq!(column(&r), ("pg_advisory_lock".to_string(), TEXT_OID));
    assert_eq!(value(&simple(&mut s, "SELECT pg_advisory_unlock(5)")), "f");

    send_length_prefixed_message(&mut s, b'B', &bind_body("", "q"));
    send_length_prefixed_message(&mut s, b'E', &execute_body("", 0));
    send_length_prefixed_message(&mut s, b'S', &[]);
    let r = until_ready(&mut s);
    assert_eq!(value(&r), "");
    assert_eq!(value(&simple(&mut s, "SELECT pg_advisory_unlock(5)")), "t");
}

/// `$n` の引数は受理しない。
///
/// tracked: #3562
#[test]
fn parameters_are_not_accepted() {
    let (mut s, _g) = connect();
    send_length_prefixed_message(
        &mut s,
        b'P',
        &parse_body("", "SELECT pg_advisory_lock($1)", 0),
    );
    send_length_prefixed_message(&mut s, b'S', &[]);
    let r = until_ready(&mut s);
    assert_eq!(field(body_of(&r, b'E'), b'C'), "42601");
}

/// ロックの一覧のカタログは参照できないまま。
///
/// intentional: docs/design/system-catalog-tenant-boundary.md
#[test]
fn pg_locks_stays_unsupported() {
    let (mut s, _g) = connect();
    let r = simple(&mut s, "SELECT * FROM pg_catalog.pg_locks");
    assert_eq!(field(body_of(&r, b'E'), b'C'), "0A000");
}

/// `COPY` の内側はロック関数を受けない。
///
/// tracked: #3562
#[test]
fn copy_of_a_lock_call_is_unsupported() {
    let (mut s, _g) = connect();
    let r = simple(&mut s, "COPY (SELECT pg_advisory_lock(1)) TO STDOUT");
    assert_eq!(field(body_of(&r, b'E'), b'C'), "42601");
    assert_eq!(value(&simple(&mut s, "SELECT pg_advisory_unlock(1)")), "f");
}

/// README のプーラー利用条件: 接続に残るロックは `ROLLBACK`・`RESET ALL`・`CLOSE ALL` では解放されず、
/// `pg_advisory_unlock_all`・`DISCARD ALL` で解放される。
#[test]
fn pooler_reset_statements_and_advisory_locks() {
    let (addr, _g) = server();
    let mut first = login(addr);
    let mut other = login(addr);
    let mut free = || {
        let got = value(&simple(&mut other, "SELECT pg_try_advisory_lock(60)"));
        if got == "t" {
            simple(&mut other, "SELECT pg_advisory_unlock(60)");
        }
        got == "t"
    };
    for release in ["SELECT pg_advisory_unlock_all()", "DISCARD ALL"] {
        for sql in ["BEGIN", "SELECT pg_advisory_lock(60)", "ROLLBACK"] {
            simple(&mut first, sql);
        }
        for sql in ["RESET ALL", "CLOSE ALL", "DEALLOCATE ALL"] {
            assert_eq!(tags(&simple(&mut first, sql)), "CZ", "{sql}");
        }
        assert!(!free(), "{release}");
        assert!(
            !tags(&simple(&mut first, release)).contains('E'),
            "{release}"
        );
        assert!(free(), "{release}");
    }
}
