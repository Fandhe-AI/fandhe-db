//! 持ち越したカーソルの `FETCH` の portal の最初の Execute が、D2 の優先順位の行 4（文数の上限）を個体の
//! 照合・再検査（行 5・6）より先に適用すること（Issue #4410。設計記録: `docs/design/sql-cursor-with-hold.md`）。
//!
//! サーバーはポート 0・一意な一時 DB で独立させる。

use crate::common;
use crate::temp_db;

use std::io::Read;
use std::net::TcpStream;
use std::sync::Arc;

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::mode::SessionState;
use engine::storage::{Storage, Visibility};

use common::*;

const TENANT: &str = "tenant-a";
/// 管理ロール `adm` の ID（作成順で 1。表の所有者。`alice` は 2、切替先 `other_r` は 3）。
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

/// `alice` に `t`・`v`（`t` のビュー）の SELECT を付与し、`other_r` の成員にしたサーバーを起動する。
fn serve(label: &str) -> (TcpStream, Arc<EngineCore>, temp_db::CleanupGuard) {
    let path = temp_db::unique_db_path(label);
    let guard = temp_db::CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    let core = Arc::new(
        EngineCore::from_storage(storage, Box::new(CpuScalarProvider)).with_transaction_limits(
            engine::sql::transaction::TransactionLimits {
                max_duration: std::time::Duration::from_secs(600),
                max_statements: 1,
            },
        ),
    );
    let mut op = SessionState::default();
    op.allow_ddl();
    for sql in [
        "CREATE ROLE adm",
        "CREATE ROLE alice LOGIN",
        "CREATE ROLE other_r",
    ] {
        run(&core, &mut op, sql);
    }
    let mut owner = owner_session();
    for sql in [
        "GRANT other_r TO alice",
        "CREATE TABLE t (id BIGINT PRIMARY KEY, name TEXT)",
        "INSERT INTO t (id, name) VALUES (1, 'a')",
        "INSERT INTO t (id, name) VALUES (2, 'b')",
        "INSERT INTO t (id, name) VALUES (3, 'c')",
        "CREATE VIEW v AS SELECT id, name FROM t",
        "GRANT SELECT ON t TO alice",
        "GRANT SELECT ON v TO alice",
    ] {
        run(&core, &mut owner, sql);
    }
    let users = write_user_store_file(&[("alice", TENANT, "pw-alice")]);
    let addr = spawn_server_with_engine(&users, Arc::clone(&core));
    let stream = authenticate_to_ready_for_query(addr, "alice", "pw-alice");
    (stream, core, guard)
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

fn parse_bind(stream: &mut TcpStream, name: &str, sql: &str) {
    parse(stream, name, sql);
    assert_eq!(bind(stream, name, name).0, b'2');
}

/// Execute して Sync まで読み、`DataRow` の件数とエラー本文（無ければ `None`）を返す。
fn execute(stream: &mut TcpStream, portal: &str, max_rows: i32) -> (usize, Option<String>) {
    send_length_prefixed_message(stream, b'E', &cstr_body(&[portal], &max_rows.to_be_bytes()));
    send_length_prefixed_message(stream, b'S', b"");
    let (kinds, err) = drain(stream);
    (kinds.iter().filter(|k| **k == b'D').count(), err)
}

fn declare_hold(stream: &mut TcpStream, name: &str) {
    simple_ok(
        stream,
        &format!("DECLARE {name} CURSOR WITH HOLD FOR SELECT id FROM t ORDER BY id"),
    );
}

fn revoke(core: &EngineCore, table: &str) {
    run(
        core,
        &mut owner_session(),
        &format!("REVOKE SELECT ON {table} FROM alice"),
    );
}

/// 行 4 > 行 6: 上限に達した Tx の最初の Execute は、`REVOKE` 済みでも `54000`。個体は閉じない。
#[test]
fn first_execute_statement_limit_beats_revoke_recheck_and_keeps_the_cursor() {
    let (mut s, core, _g) = serve("wire27-precedence-row4");
    declare_hold(&mut s, "c");
    parse_bind(&mut s, "pf", "FETCH 3 FROM c");
    simple_ok(&mut s, "BEGIN");
    simple_ok(&mut s, "SELECT id FROM t LIMIT 1");
    revoke(&core, "t");
    let (rows, err) = execute(&mut s, "pf", 0);
    assert_eq!(rows, 0);
    assert!(
        err.as_deref().is_some_and(|e| e.contains("54000")),
        "{err:?}"
    );
    simple_ok(&mut s, "ROLLBACK");
    // 個体が残っていたので、次の使用で再検査が `42501` で閉じる（`34000` ではない）。
    assert_code(simple_result(&mut s, "FETCH 1 FROM c"), "42501");
    assert_code(simple_result(&mut s, "FETCH 1 FROM c"), "34000");
}

/// 行 4 > 行 5: 上限に達した Tx の最初の Execute は、個体が入れ替わっていても `54000`。
#[test]
fn first_execute_statement_limit_beats_a_swapped_cursor() {
    let (mut s, _core, _g) = serve("wire27-precedence-row4-swap");
    declare_hold(&mut s, "c");
    parse_bind(&mut s, "pf", "FETCH 3 FROM c");
    simple_ok(&mut s, "CLOSE c");
    declare_hold(&mut s, "c");
    simple_ok(&mut s, "BEGIN");
    simple_ok(&mut s, "SELECT id FROM t LIMIT 1");
    let (rows, err) = execute(&mut s, "pf", 0);
    assert_eq!(rows, 0);
    assert!(err.is_some_and(|e| e.contains("54000")));
    simple_ok(&mut s, "ROLLBACK");
    assert_eq!(simple_result(&mut s, "FETCH 1 FROM c"), Ok(1));
}

/// 行 6 は `CLOSE` に掛からない: `REVOKE` の commit の後でも `CLOSE` は成功し、以後 `34000`（Issue #3341）。
#[test]
fn close_after_revoke_succeeds_row6_not_applied() {
    let (mut s, core, _g) = serve("wire27-precedence-row6-close");
    declare_hold(&mut s, "c");
    revoke(&core, "t");
    simple_ok(&mut s, "CLOSE c");
    assert_code(simple_result(&mut s, "FETCH 1 FROM c"), "34000");
}

/// 行 5 > 行 6: `SET ROLE` 中は `34000` で個体は閉じず、`RESET ROLE` の後で初めて `42501`（Issue #3341）。
#[test]
fn set_role_beats_revoke_on_fetch_then_reset_role_is_42501() {
    let (mut s, core, _g) = serve("wire27-precedence-row5-row6");
    declare_hold(&mut s, "c");
    revoke(&core, "t");
    simple_ok(&mut s, "SET ROLE other_r");
    assert_code(simple_result(&mut s, "FETCH 1 FROM c"), "34000");
    simple_ok(&mut s, "RESET ROLE");
    assert_code(simple_result(&mut s, "FETCH 1 FROM c"), "42501");
    assert_code(simple_result(&mut s, "FETCH 1 FROM c"), "34000");
}
