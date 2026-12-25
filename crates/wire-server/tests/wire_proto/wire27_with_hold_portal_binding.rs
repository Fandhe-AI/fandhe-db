//! 持ち越したカーソル（`WITH HOLD`）への `FETCH` の portal が、Describe・最初の Execute・中断後の再開の
//! たびに個体とロールを照合し、D4 の再検査を行うこと（WIRE-27・RLS-7・SQL-40・WIRE-15。設計記録:
//! `docs/design/sql-cursor-with-hold.md`）。受理は既定で行われる。
//!
//! 束縛の作り方は `wire_sql/wire_schema_usage_extended.rs` と同じ（users ファイルの `alice` と同名の LOGIN ロール）。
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
    let core = Arc::new(EngineCore::from_storage(
        storage,
        Box::new(CpuScalarProvider),
    ));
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

#[test]
fn describe_portal_after_set_role_is_34000_and_keeps_the_cursor() {
    let (mut s, _core, _g) = serve("wire27-binding-set-role");
    declare_hold(&mut s, "c");
    parse_bind(&mut s, "pf", "FETCH 3 FROM c");
    simple_ok(&mut s, "SET ROLE other_r");
    assert_describe_code(describe(&mut s, b'P', "pf"), "34000");
    simple_ok(&mut s, "RESET ROLE");
    assert_eq!(simple_result(&mut s, "FETCH 1 FROM c"), Ok(1));
}

#[test]
fn describe_portal_after_revoke_is_42501_and_closes_the_cursor() {
    let (mut s, core, _g) = serve("wire27-binding-revoke");
    declare_hold(&mut s, "secret_cur");
    parse_bind(&mut s, "pf", "FETCH 3 FROM secret_cur");
    revoke(&core, "t");
    let r = describe(&mut s, b'P', "pf");
    let e = r.clone().expect_err("expected an error");
    assert!(e.contains("42501"), "{e:?}");
    assert!(!e.contains("secret_cur"), "error must not name the cursor");
    assert_describe_code(r, "42501");
    assert_code(simple_result(&mut s, "FETCH 1 FROM secret_cur"), "34000");
}

#[test]
fn describe_portal_after_view_replace_is_55000_and_closes_the_cursor() {
    let (mut s, core, _g) = serve("wire27-binding-view");
    simple_ok(
        &mut s,
        "DECLARE c CURSOR WITH HOLD FOR SELECT id FROM v ORDER BY id",
    );
    parse_bind(&mut s, "pf", "FETCH 3 FROM c");
    run(
        &core,
        &mut owner_session(),
        "CREATE OR REPLACE VIEW v AS SELECT id, name FROM t WHERE id > 0",
    );
    assert_describe_code(describe(&mut s, b'P', "pf"), "55000");
    assert_code(simple_result(&mut s, "FETCH 1 FROM c"), "34000");
}

#[test]
fn describe_portal_after_close_and_redeclare_is_34000() {
    let (mut s, _core, _g) = serve("wire27-binding-redeclare");
    declare_hold(&mut s, "c");
    parse_bind(&mut s, "pf", "FETCH 3 FROM c");
    simple_ok(&mut s, "CLOSE c");
    declare_hold(&mut s, "c");
    assert_describe_code(describe(&mut s, b'P', "pf"), "34000");
    assert_eq!(simple_result(&mut s, "FETCH 1 FROM c"), Ok(1));
}

#[test]
fn first_execute_after_close_and_redeclare_is_34000_without_rows() {
    let (mut s, _core, _g) = serve("wire27-binding-first-exec");
    declare_hold(&mut s, "c");
    parse_bind(&mut s, "pf", "FETCH 3 FROM c");
    simple_ok(&mut s, "CLOSE c");
    declare_hold(&mut s, "c");
    let (rows, err) = execute(&mut s, "pf", 0);
    assert_eq!(rows, 0);
    assert!(err.is_some_and(|e| e.contains("34000")));
    assert_eq!(simple_result(&mut s, "FETCH 1 FROM c"), Ok(1));
}

#[test]
fn first_execute_after_revoke_is_42501_without_rows_and_closes_the_cursor() {
    let (mut s, core, _g) = serve("wire27-binding-first-exec-revoke");
    declare_hold(&mut s, "c");
    parse_bind(&mut s, "pf", "FETCH 3 FROM c");
    revoke(&core, "t");
    let (rows, err) = execute(&mut s, "pf", 0);
    assert_eq!(rows, 0);
    assert!(err.is_some_and(|e| e.contains("42501")));
    assert_code(simple_result(&mut s, "FETCH 1 FROM c"), "34000");
}

#[test]
fn first_execute_without_swap_returns_the_held_rows() {
    let (mut s, _core, _g) = serve("wire27-binding-first-exec-ok");
    declare_hold(&mut s, "c");
    parse_bind(&mut s, "pf", "FETCH 3 FROM c");
    let (rows, err) = execute(&mut s, "pf", 0);
    assert_eq!((rows, err), (3, None));
}

#[test]
fn describe_statement_and_portal_return_columns_while_idle() {
    let (mut s, _core, _g) = serve("wire27-binding-idle-describe");
    declare_hold(&mut s, "c");
    parse(&mut s, "sf", "FETCH 3 FROM c");
    send_length_prefixed_message(&mut s, b'D', &cstr_body(&["Ssf"], b"")[..]);
    let mut kinds = Vec::new();
    loop {
        let (k, _) = read_message(&mut s);
        kinds.push(k);
        if matches!(k, b'T' | b'n' | b'E') {
            break;
        }
    }
    assert_eq!(kinds.last(), Some(&b'T'), "{kinds:?}");
    send_length_prefixed_message(&mut s, b'S', b"");
    let (kinds, _) = drain(&mut s);
    assert_eq!(kinds.last(), Some(&b'Z'));
    assert_eq!(bind(&mut s, "pf", "sf").0, b'2');
    assert_eq!(describe(&mut s, b'P', "pf"), Ok(b'T'));
}

#[test]
fn bind_under_a_different_role_is_34000() {
    let (mut s, _core, _g) = serve("wire27-binding-bind-role");
    declare_hold(&mut s, "c");
    simple_ok(&mut s, "SET ROLE other_r");
    parse(&mut s, "sf", "FETCH 3 FROM c");
    let (k, body) = bind(&mut s, "pf", "sf");
    assert_eq!(k, b'E');
    assert!(String::from_utf8_lossy(&body).contains("34000"));
    sync(&mut s);
    simple_ok(&mut s, "RESET ROLE");
    assert_eq!(simple_result(&mut s, "FETCH 1 FROM c"), Ok(1));
}

#[test]
fn describe_statement_after_revoke_is_42501_and_closes_the_cursor() {
    let (mut s, core, _g) = serve("wire27-binding-describe-stmt");
    declare_hold(&mut s, "c");
    parse(&mut s, "sf", "FETCH 3 FROM c");
    revoke(&core, "t");
    assert_describe_code(describe(&mut s, b'S', "sf"), "42501");
    assert_code(simple_result(&mut s, "FETCH 1 FROM c"), "34000");
}

/// 1 行を送って中断した名前付き portal を用意する。
fn suspended_portal(s: &mut TcpStream) {
    declare_hold(s, "c");
    parse_bind(s, "pf", "FETCH 3 FROM c");
    send_length_prefixed_message(s, b'E', &cstr_body(&["pf"], &1i32.to_be_bytes()));
    assert_eq!(read_message(s).0, b'D');
    assert_eq!(read_message(s).0, b's');
}

#[test]
fn resume_after_set_role_is_34000_and_closes_the_bound_cursor() {
    let (mut s, _core, _g) = serve("wire27-binding-resume-role");
    suspended_portal(&mut s);
    simple_ok(&mut s, "SET ROLE other_r");
    let (rows, err) = execute(&mut s, "pf", 0);
    assert_eq!(rows, 0);
    assert!(err.is_some_and(|e| e.contains("34000")));
    simple_ok(&mut s, "RESET ROLE");
    assert_code(simple_result(&mut s, "FETCH 1 FROM c"), "34000");
}

#[test]
fn resume_after_revoke_is_42501_and_closes_the_bound_cursor() {
    let (mut s, core, _g) = serve("wire27-binding-resume-revoke");
    suspended_portal(&mut s);
    revoke(&core, "t");
    let (rows, err) = execute(&mut s, "pf", 0);
    assert_eq!(rows, 0);
    assert!(err.is_some_and(|e| e.contains("42501")));
    assert_code(simple_result(&mut s, "FETCH 1 FROM c"), "34000");
}

#[test]
fn resume_after_close_and_redeclare_is_34000_and_keeps_the_new_cursor() {
    let (mut s, _core, _g) = serve("wire27-binding-resume-redeclare");
    suspended_portal(&mut s);
    simple_ok(&mut s, "CLOSE c");
    declare_hold(&mut s, "c");
    let (rows, err) = execute(&mut s, "pf", 0);
    assert_eq!(rows, 0);
    assert!(err.is_some_and(|e| e.contains("34000")));
    assert_eq!(simple_result(&mut s, "FETCH 1 FROM c"), Ok(1));
}

// 失敗済みの Tx の Describe（Issue #4407）。held 登録簿の個体への `FETCH` は照会も閉鎖もせず `25P02`。

/// 簡易クエリの先頭行の 1 列目（テキスト）。
fn simple_first(stream: &mut TcpStream, sql: &str) -> Result<String, String> {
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

/// 拡張クエリ（Parse/Bind/Execute/Sync）の先頭行の 1 列目。
fn ext_first(stream: &mut TcpStream, sql: &str) -> Result<String, String> {
    parse_bind(stream, "", sql);
    send_length_prefixed_message(stream, b'E', &cstr_body(&[""], &0i32.to_be_bytes()));
    send_length_prefixed_message(stream, b'S', b"");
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

/// 簡易クエリのエラーで Tx を失敗させる。
fn fail_tx(stream: &mut TcpStream) {
    assert_code(
        simple_result(stream, "SELECT * FROM no_such_table"),
        "42P01",
    );
}

#[test]
fn failed_tx_describe_held_portal_is_25p02_and_fetch_resumes_after_rollback() {
    let (mut s, _core, _g) = serve("wire27-failed-describe-portal");
    declare_hold(&mut s, "secret_cur");
    simple_ok(&mut s, "BEGIN");
    assert_eq!(
        simple_first(&mut s, "FETCH 1 FROM secret_cur"),
        Ok("1".into())
    );
    parse_bind(&mut s, "pf", "FETCH 1 FROM secret_cur");
    fail_tx(&mut s);
    let r = describe(&mut s, b'P', "pf");
    assert!(!r.clone().expect_err("rejected").contains("secret_cur"));
    assert_describe_code(r, "25P02");
    assert_code(simple_result(&mut s, "FETCH 1 FROM secret_cur"), "25P02");
    simple_ok(&mut s, "ROLLBACK");
    assert_eq!(
        simple_first(&mut s, "FETCH 1 FROM secret_cur"),
        Ok("2".into())
    );
    assert_eq!(ext_first(&mut s, "FETCH 1 FROM secret_cur"), Ok("3".into()));
}

#[test]
fn failed_tx_describe_held_portal_does_not_recheck_or_close_the_cursor() {
    let (mut s, core, _g) = serve("wire27-failed-describe-no-recheck");
    declare_hold(&mut s, "c");
    simple_ok(&mut s, "BEGIN");
    parse_bind(&mut s, "pf", "FETCH 1 FROM c");
    fail_tx(&mut s);
    revoke(&core, "t");
    assert_describe_code(describe(&mut s, b'P', "pf"), "25P02");
    simple_ok(&mut s, "ROLLBACK");
    // 閉じていれば 34000。42501 は Describe が個体を閉じていないことを表す。
    assert_code(simple_result(&mut s, "FETCH 1 FROM c"), "42501");
    assert_code(simple_result(&mut s, "FETCH 1 FROM c"), "34000");
}

/// 結果列を持つ portal は、Tx 登録簿の `FETCH` と `FETCH` 以外も `25P02`。以前は受理していたが、
/// PostgreSQL 17.11 の実測（2026-12-24）が `25P02` のため揃えた（Issue #4574）。
#[test]
fn failed_tx_describe_tx_registry_and_non_fetch_row_portals_are_25p02() {
    let (mut s, _core, _g) = serve("wire27-failed-describe-tx-registry");
    for (decl, body, savepoint) in [
        (
            Some("DECLARE secret_c2 CURSOR WITH HOLD FOR SELECT id AS secret_col FROM t"),
            "FETCH 1 FROM secret_c2",
            true,
        ),
        (
            Some("DECLARE secret_c3 CURSOR FOR SELECT id AS secret_col FROM t"),
            "FETCH 1 FROM secret_c3",
            true,
        ),
        (None, "SELECT id AS secret_col FROM t", true),
        (
            Some("DECLARE secret_c2 CURSOR WITH HOLD FOR SELECT id AS secret_col FROM t"),
            "FETCH 1 FROM secret_c2",
            false,
        ),
    ] {
        simple_ok(&mut s, "BEGIN");
        if savepoint {
            simple_ok(&mut s, "SAVEPOINT sp");
        }
        if let Some(decl) = decl {
            simple_ok(&mut s, decl);
        }
        // statement 名は Sync を越えて残るため、ケースごとに変える。
        let name = format!("pf{body}{savepoint}");
        parse_bind(&mut s, &name, body);
        fail_tx(&mut s);
        let r = describe(&mut s, b'P', &name);
        let reply = r.clone().expect_err("rejected");
        assert!(!reply.contains("secret_"), "{body} {savepoint}: {reply}");
        assert_describe_code(r, "25P02");
        simple_ok(&mut s, "ROLLBACK");
    }
}

#[test]
fn failed_tx_describe_statement_of_fetch_is_25p02() {
    let (mut s, core, _g) = serve("wire27-failed-describe-stmt");
    declare_hold(&mut s, "c");
    parse(&mut s, "sf", "FETCH 1 FROM c");
    sync(&mut s);
    simple_ok(&mut s, "BEGIN");
    assert_eq!(simple_first(&mut s, "FETCH 1 FROM c"), Ok("1".into()));
    fail_tx(&mut s);
    assert_describe_code(describe(&mut s, b'S', "sf"), "25P02");
    simple_ok(&mut s, "ROLLBACK");
    assert_eq!(simple_first(&mut s, "FETCH 1 FROM c"), Ok("2".into()));
    // REVOKE を挟んでも再検査せず 25P02 のままで、個体は閉じない。
    simple_ok(&mut s, "BEGIN");
    fail_tx(&mut s);
    revoke(&core, "t");
    assert_describe_code(describe(&mut s, b'S', "sf"), "25P02");
    simple_ok(&mut s, "ROLLBACK");
    assert_code(simple_result(&mut s, "FETCH 1 FROM c"), "42501");
}

#[test]
fn failed_tx_describe_statement_of_tx_registry_fetch_is_25p02() {
    let (mut s, _core, _g) = serve("wire27-failed-describe-stmt-tx");
    simple_ok(&mut s, "BEGIN");
    simple_ok(
        &mut s,
        "DECLARE c2 CURSOR WITH HOLD FOR SELECT id FROM t ORDER BY id",
    );
    parse(&mut s, "sf", "FETCH 1 FROM c2");
    fail_tx(&mut s);
    assert_describe_code(describe(&mut s, b'S', "sf"), "25P02");
    simple_ok(&mut s, "ROLLBACK");
}

#[test]
fn failed_recoverable_describe_held_portal_then_rollback_to_resumes() {
    let (mut s, _core, _g) = serve("wire27-failed-describe-recoverable");
    declare_hold(&mut s, "c");
    simple_ok(&mut s, "BEGIN");
    simple_ok(&mut s, "SAVEPOINT sp");
    parse_bind(&mut s, "pf", "FETCH 1 FROM c");
    fail_tx(&mut s);
    assert_describe_code(describe(&mut s, b'P', "pf"), "25P02");
    simple_ok(&mut s, "ROLLBACK TO sp");
    assert_eq!(simple_first(&mut s, "FETCH 1 FROM c"), Ok("1".into()));
    simple_ok(&mut s, "ROLLBACK");
}

#[test]
fn failed_tx_describe_hold_portal_promoted_across_commit_is_25p02() {
    let (mut s, _core, _g) = serve("wire27-failed-describe-promoted");
    simple_ok(&mut s, "BEGIN");
    simple_ok(
        &mut s,
        "DECLARE c2 CURSOR WITH HOLD FOR SELECT id FROM t ORDER BY id",
    );
    parse_bind(&mut s, "pf", "FETCH 1 FROM c2");
    // COMMIT で held 登録簿へ昇格した個体は、次の Tx が失敗していても同じ Tx の束縛とは見なさない。
    simple_ok(&mut s, "COMMIT");
    simple_ok(&mut s, "BEGIN");
    fail_tx(&mut s);
    assert_describe_code(describe(&mut s, b'P', "pf"), "25P02");
    simple_ok(&mut s, "ROLLBACK");
    assert_eq!(simple_first(&mut s, "FETCH 1 FROM c2"), Ok("1".into()));
}

// Sync を越えた `FETCH` の portal（Issue #4571）。失敗した Tx では破棄済みでも Describe は `25P02`。

/// `FETCH` の portal を 1 行で中断して Sync を越えさせる。`declare` が `None` なら持ち越し済みの `c`。
fn retained_fetch_portal(s: &mut TcpStream, declare: Option<&str>, savepoint: bool) {
    if declare.is_none() {
        declare_hold(s, "secret_cur");
    }
    simple_ok(s, "BEGIN");
    if let Some(with) = declare {
        simple_ok(
            s,
            &format!("DECLARE secret_cur CURSOR {with} FOR SELECT id FROM t ORDER BY id"),
        );
    }
    if savepoint {
        simple_ok(s, "SAVEPOINT sp");
    }
    parse_bind(s, "pf", "FETCH 3 FROM secret_cur");
    assert_eq!(execute(s, "pf", 1), (1, None));
}

/// 持ち越した `WITH HOLD`・その Tx で宣言した `WITH HOLD`・`WITHOUT HOLD`。
const CURSOR_FORMS: [Option<&str>; 3] = [None, Some("WITH HOLD"), Some("WITHOUT HOLD")];

#[test]
fn failed_tx_describe_of_retained_fetch_portal_is_25p02() {
    for declare in CURSOR_FORMS {
        let (mut s, _core, _g) = serve("wire27-retained-fetch-describe");
        retained_fetch_portal(&mut s, declare, false);
        fail_tx(&mut s);
        for _ in 0..2 {
            let r = describe(&mut s, b'P', "pf");
            assert!(
                !r.clone().expect_err("rejected").contains("secret_cur"),
                "{declare:?}"
            );
            assert_describe_code(r, "25P02");
        }
        simple_ok(&mut s, "ROLLBACK");
    }
}

#[test]
fn rollback_to_after_retained_fetch_portal_describe_is_08p01_and_cursor_is_closed() {
    for declare in CURSOR_FORMS {
        let (mut s, _core, _g) = serve("wire27-retained-fetch-rollback-to");
        retained_fetch_portal(&mut s, declare, true);
        fail_tx(&mut s);
        simple_ok(&mut s, "ROLLBACK TO sp");
        assert_describe_code(describe(&mut s, b'P', "pf"), "08P01");
        simple_ok(&mut s, "ROLLBACK TO sp");
        assert_code(simple_result(&mut s, "FETCH 1 FROM secret_cur"), "34000");
        simple_ok(&mut s, "ROLLBACK");
    }
}
