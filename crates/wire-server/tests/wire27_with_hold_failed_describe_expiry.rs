//! 期限切れで失敗した Tx の Describe（portal・`FETCH` の statement）が `25P02` で拒否され、未通知の
//! `54000` を消費せず、持ち越したカーソルを閉じないこと（Issue #4407・WIRE-27。設計記録:
//! `docs/design/sql-cursor-with-hold.md`）。sleep に依存するため束ねず単独で置く。

#[path = "common/mod.rs"]
mod common;

#[path = "../../engine/src/test_util/temp_db.rs"]
mod temp_db;

use std::io::Read;
use std::net::TcpStream;
use std::sync::Arc;
use std::time::Duration;

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::mode::SessionState;
use engine::sql::transaction::TransactionLimits;
use engine::storage::{Storage, Visibility};

use common::*;

const TENANT: &str = "tenant-a";
const OWNER: u64 = 1;

fn ctx() -> PolicyContext {
    PolicyContext::with_visibilities(TENANT, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn owner_session() -> SessionState {
    let mut s = SessionState::default();
    s.bind_role_ids(OWNER, OWNER);
    s.grant_bootstrap_all_privileges();
    s.allow_ddl();
    s
}

fn run(core: &EngineCore, s: &mut SessionState, sql: &str) {
    if let Err(e) = core.execute_sql_in_session(&ctx(), s, sql) {
        panic!("{sql}: {e}");
    }
}

/// 200ms の Tx 上限で `alice` に表 `t` の SELECT を付与したサーバーを起動する。
fn serve(label: &str, max_duration: Duration) -> (TcpStream, temp_db::CleanupGuard) {
    let path = temp_db::unique_db_path(label);
    let guard = temp_db::CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    let core = Arc::new(
        EngineCore::from_storage(storage, Box::new(CpuScalarProvider)).with_transaction_limits(
            TransactionLimits {
                max_duration,
                max_statements: 1_000,
            },
        ),
    );
    let mut op = SessionState::default();
    op.allow_ddl();
    for sql in ["CREATE ROLE adm", "CREATE ROLE alice LOGIN"] {
        run(&core, &mut op, sql);
    }
    let mut owner = owner_session();
    for sql in [
        "CREATE TABLE t (id BIGINT PRIMARY KEY, name TEXT)",
        "INSERT INTO t (id, name) VALUES (1, 'a')",
        "INSERT INTO t (id, name) VALUES (2, 'b')",
        "GRANT SELECT ON t TO alice",
    ] {
        run(&core, &mut owner, sql);
    }
    let users = write_user_store_file(&[("alice", TENANT, "pw-alice")]);
    let addr = spawn_server_with_engine(&users, Arc::clone(&core));
    (
        authenticate_to_ready_for_query(addr, "alice", "pw-alice"),
        guard,
    )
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

/// 応答を `ReadyForQuery` まで読み、種別の並びと最初のエラーの本文を返す。
fn drain(stream: &mut TcpStream) -> (Vec<u8>, Option<String>) {
    let (mut kinds, mut err) = (Vec::new(), None);
    loop {
        let (k, body) = read_message(stream);
        kinds.push(k);
        if k == b'E' && err.is_none() {
            err = Some(String::from_utf8_lossy(&body).into_owned());
        }
        if k == b'Z' {
            return (kinds, err);
        }
    }
}

fn simple_ok(stream: &mut TcpStream, sql: &str) {
    send_simple_query(stream, sql);
    let (_, err) = drain(stream);
    assert!(err.is_none(), "{sql}: {err:?}");
}

/// 簡易クエリの結果。`Ok` は `DataRow` の件数、`Err` は SQLSTATE 付きのエラー本文。
fn simple_result(stream: &mut TcpStream, sql: &str) -> Result<usize, String> {
    send_simple_query(stream, sql);
    let (kinds, err) = drain(stream);
    err.map_or(Ok(kinds.iter().filter(|k| **k == b'D').count()), Err)
}

fn assert_code(r: Result<usize, String>, code: &str) {
    let e = r.expect_err("expected an error");
    assert!(e.contains(code), "expected {code}, got {e:?}");
}

fn parse(stream: &mut TcpStream, name: &str, sql: &str) {
    send_length_prefixed_message(stream, b'P', &cstr_body(&[name, sql], &0i16.to_be_bytes()));
    assert_eq!(read_message(stream).0, b'1');
}

fn bind(stream: &mut TcpStream, portal: &str, statement: &str) -> (u8, Vec<u8>) {
    send_length_prefixed_message(
        stream,
        b'B',
        &cstr_body(&[portal, statement], &[0, 0, 0, 0, 0, 0]),
    );
    read_message(stream)
}

/// Describe の応答。`Ok` は列情報の種別（`T`・`n`）、`Err` はエラー本文。いずれも直後に Sync で戻す。
fn describe(stream: &mut TcpStream, target: u8, name: &str) -> Result<u8, String> {
    let mut body = vec![target];
    body.extend_from_slice(name.as_bytes());
    body.push(0);
    send_length_prefixed_message(stream, b'D', &body);
    let result = loop {
        let (k, body) = read_message(stream);
        match k {
            b'T' | b'n' => break Ok(k),
            b'E' => break Err(String::from_utf8_lossy(&body).into_owned()),
            _ => {}
        }
    };
    sync(stream);
    result
}

fn assert_describe_code(r: Result<u8, String>, code: &str) {
    let e = r.expect_err("expected an error, got a description");
    assert!(e.contains(code), "expected {code}, got {e:?}");
}

fn sync(stream: &mut TcpStream) {
    send_length_prefixed_message(stream, b'S', b"");
    drain(stream);
}

fn declare_hold(stream: &mut TcpStream, name: &str) {
    simple_ok(
        stream,
        &format!("DECLARE {name} CURSOR WITH HOLD FOR SELECT id FROM t ORDER BY id"),
    );
}

fn first_id(stream: &mut TcpStream, sql: &str) -> Result<String, String> {
    send_simple_query(stream, sql);
    let (mut first, mut err) = (None, None);
    loop {
        let (k, body) = read_message(stream);
        match k {
            b'D' if first.is_none() => {
                let len = i32::from_be_bytes([body[2], body[3], body[4], body[5]]) as usize;
                first = Some(String::from_utf8_lossy(&body[6..6 + len]).into_owned());
            }
            b'E' if err.is_none() => err = Some(String::from_utf8_lossy(&body).into_owned()),
            b'Z' => break,
            _ => {}
        }
    }
    err.map_or_else(|| first.ok_or_else(|| "no row".to_string()), Err)
}

#[test]
fn describe_after_expiry_is_25p02_without_consuming_54000_or_closing() {
    // 上限の内側で終わるべき操作が、混雑した CI でも期限に当たらない長さにする。
    let max_duration = Duration::from_secs(2);
    let (mut s, _g) = serve("wire27-failed-describe-expiry", max_duration);
    declare_hold(&mut s, "c");
    parse(&mut s, "sf", "FETCH 1 FROM c");
    sync(&mut s);
    simple_ok(&mut s, "BEGIN");
    parse(&mut s, "pf0", "FETCH 1 FROM c");
    assert_eq!(bind(&mut s, "pf", "pf0").0, b'2');
    std::thread::sleep(max_duration + Duration::from_millis(500));
    assert_describe_code(describe(&mut s, b'P', "pf"), "25P02");
    assert_describe_code(describe(&mut s, b'S', "sf"), "25P02");
    // Describe が未通知の 54000 を消費していないこと。
    assert_code(simple_result(&mut s, "SELECT 1"), "54000");
    assert_code(simple_result(&mut s, "SELECT 1"), "25P02");
    simple_ok(&mut s, "ROLLBACK");
    assert_eq!(first_id(&mut s, "FETCH 1 FROM c"), Ok("1".into()));
}

#[test]
fn describe_of_retained_portal_after_expiry_is_25p02_without_consuming_54000() {
    let max_duration = Duration::from_secs(2);
    let (mut s, _g) = serve("wire27-failed-describe-expiry-retained", max_duration);
    simple_ok(&mut s, "BEGIN");
    parse(&mut s, "ps", "SELECT id FROM t");
    assert_eq!(bind(&mut s, "p", "ps").0, b'2');
    sync(&mut s);
    std::thread::sleep(max_duration + Duration::from_millis(500));
    // 期限切れの失敗で portal は破棄済み。Describe は未通知の 54000 を消費しない。
    assert_describe_code(describe(&mut s, b'P', "p"), "25P02");
    assert_code(simple_result(&mut s, "SELECT 1"), "54000");
    assert_code(simple_result(&mut s, "SELECT 1"), "25P02");
    simple_ok(&mut s, "ROLLBACK");
}

#[test]
fn describe_of_live_portal_after_expiry_is_25p02_without_consuming_54000() {
    let max_duration = Duration::from_secs(2);
    let (mut s, _g) = serve("wire27-failed-describe-expiry-live", max_duration);
    simple_ok(&mut s, "BEGIN");
    parse(&mut s, "ps", "SELECT id FROM t");
    assert_eq!(bind(&mut s, "p", "ps").0, b'2');
    std::thread::sleep(max_duration + Duration::from_millis(500));
    assert_describe_code(describe(&mut s, b'P', "p"), "25P02");
    assert_code(simple_result(&mut s, "SELECT 1"), "54000");
    assert_code(simple_result(&mut s, "SELECT 1"), "25P02");
    simple_ok(&mut s, "ROLLBACK");
}

/// 行を返す文の Describe(Statement) も、未通知の `54000` を消費せず `25P02` にする（Issue #4583）。
#[test]
fn describe_of_row_statement_after_expiry_is_25p02_without_consuming_54000() {
    let max_duration = Duration::from_secs(2);
    let (mut s, _g) = serve("wire27-failed-describe-expiry-statement", max_duration);
    parse(&mut s, "ps", "SELECT id FROM t");
    sync(&mut s);
    simple_ok(&mut s, "BEGIN");
    std::thread::sleep(max_duration + Duration::from_millis(500));
    assert_describe_code(describe(&mut s, b'S', "ps"), "25P02");
    assert_code(simple_result(&mut s, "SELECT 1"), "54000");
    assert_code(simple_result(&mut s, "SELECT 1"), "25P02");
    simple_ok(&mut s, "ROLLBACK");
}
