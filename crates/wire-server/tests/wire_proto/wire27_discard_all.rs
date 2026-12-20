//! `DISCARD ALL` がセッションの状態を接続の外側（準備済み文）まで含めて初期化すること、トランザクション内・
//! 複数文・パイプラインでは拒否されること、3 テナントの越境が起きないこと（WIRE-27・TASK-348。設計記録:
//! `docs/design/discard-all.md`）。サーバーはポート 0・一意な一時 DB で独立させる。

use crate::common;
use crate::temp_db;

use std::io::Read;
use std::net::TcpStream;
use std::sync::Arc;

use engine::catalog::{ColumnDef, ColumnType, TableSchema};
use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::mode::SessionState;
use engine::storage::{Storage, Visibility};

use common::*;

const TENANT: &str = "tenant-a";
/// 管理ロール `adm` の ID（作成順で 1。表の所有者。`alice` は 2、切替先 `other_r` は 3）。
const OWNER: u64 = 1;

fn ctx_of(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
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
    if let Err(e) = core.execute_sql_in_session(&ctx_of(TENANT), s, sql) {
        panic!("{sql}: {e}");
    }
}

/// `alice`（`other_r` の成員。権限は継承しない）と、`other_r` だけが読める表 `t`（3 行）のサーバーを起動する。
fn serve_roles(label: &str) -> (TcpStream, temp_db::CleanupGuard) {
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
        "CREATE ROLE alice LOGIN NOINHERIT",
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
        "GRANT SELECT ON t TO other_r",
        "GRANT INSERT ON t TO other_r",
        "GRANT INSERT ON t TO alice",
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

/// 3 テナント（各 1・2・3 行の `documents`）のサーバーを起動し、各テナントの接続を返す。
fn serve_tenants(label: &str) -> (Vec<TcpStream>, temp_db::CleanupGuard) {
    let path = temp_db::unique_db_path(label);
    let guard = temp_db::CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    storage
        .create_table(&TableSchema::new(
            "documents",
            vec![ColumnDef::new("body", ColumnType::Text, false)],
        ))
        .expect("create table");
    let core = Arc::new(EngineCore::from_storage(
        storage,
        Box::new(CpuScalarProvider),
    ));
    let tenants = [
        ("alice", "tenant-a", 1u64),
        ("bob", "tenant-b", 2),
        ("carol", "tenant-c", 3),
    ];
    for (_, tenant, n) in tenants {
        for i in 1..=n {
            let sql = format!(
                "INSERT INTO documents (id, body) VALUES ({i}, 'r') USING OPERATION_ID 'seed-{tenant}-{i}'"
            );
            let mut session = SessionState::default();
            core.execute_sql_in_session(&ctx_of(tenant), &mut session, &sql)
                .expect("seed");
        }
    }
    let users = write_user_store_file(&[
        ("alice", "tenant-a", "pw-a"),
        ("bob", "tenant-b", "pw-b"),
        ("carol", "tenant-c", "pw-c"),
    ]);
    let addr = spawn_server_with_engine(&users, core);
    let streams = [("alice", "pw-a"), ("bob", "pw-b"), ("carol", "pw-c")]
        .iter()
        .map(|(u, p)| authenticate_to_ready_for_query(addr, u, p))
        .collect();
    (streams, guard)
}

fn read_message(stream: &mut TcpStream) -> (u8, Vec<u8>) {
    let mut head = [0u8; 5];
    stream.read_exact(&mut head).expect("read head");
    let len = i32::from_be_bytes([head[1], head[2], head[3], head[4]]) as usize;
    let mut body = vec![0u8; len.saturating_sub(4)];
    stream.read_exact(&mut body).expect("read body");
    (head[0], body)
}

/// 1 回の応答（`ReadyForQuery` まで）。
#[derive(Debug, Default)]
struct Reply {
    rows: usize,
    tags: Vec<String>,
    errors: Vec<String>,
    /// `ParameterStatus` の `(名前, 値)` と、`ReadyForQuery` の直前までに出た順序（`Z` の位置）。
    params: Vec<(String, String)>,
    status: u8,
}

fn cstr(b: &[u8]) -> (String, &[u8]) {
    let end = b.iter().position(|c| *c == 0).unwrap_or(b.len());
    (
        String::from_utf8_lossy(&b[..end]).into_owned(),
        b.get(end + 1..).unwrap_or(&[]),
    )
}

fn drain(stream: &mut TcpStream) -> Reply {
    let mut r = Reply::default();
    loop {
        let (k, body) = read_message(stream);
        match k {
            b'D' => r.rows += 1,
            b'C' => r.tags.push(cstr(&body).0),
            b'E' => r.errors.push(String::from_utf8_lossy(&body).into_owned()),
            b'S' => {
                let (n, rest) = cstr(&body);
                r.params.push((n, cstr(rest).0));
            }
            b'Z' => {
                r.status = body.first().copied().unwrap_or(0);
                return r;
            }
            _ => {}
        }
    }
}

fn query(stream: &mut TcpStream, sql: &str) -> Reply {
    send_simple_query(stream, sql);
    drain(stream)
}

fn ok(stream: &mut TcpStream, sql: &str) -> Reply {
    let r = query(stream, sql);
    assert!(r.errors.is_empty(), "{sql}: {:?}", r.errors);
    r
}

fn assert_code(r: &Reply, code: &str) {
    assert!(
        r.errors.iter().any(|e| e.contains(code)),
        "expected {code}, got {:?}",
        r.errors
    );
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

fn parse(stream: &mut TcpStream, name: &str, sql: &str) {
    send_length_prefixed_message(stream, b'P', &cstr_body(&[name, sql], &0i16.to_be_bytes()));
}

fn bind(stream: &mut TcpStream, portal: &str, stmt: &str) {
    send_length_prefixed_message(stream, b'B', &bind_body(portal, stmt));
}

fn execute(stream: &mut TcpStream, portal: &str) {
    send_length_prefixed_message(stream, b'E', &execute_body(portal, 0));
}

fn sync(stream: &mut TcpStream) -> Reply {
    send_length_prefixed_message(stream, b'S', b"");
    drain(stream)
}

/// 存在しない準備済み文への Bind の SQLSTATE（`DISCARD ALL` で消えた文も同じ）。
const UNKNOWN_STATEMENT: &str = "08P01";

#[test]
fn simple_discard_all_returns_the_tag_and_idle() {
    let (mut s, _g) = serve_roles("wire27-discard-tag");
    let r = ok(&mut s, "DISCARD ALL");
    assert_eq!(r.tags, vec!["DISCARD ALL".to_string()]);
    assert_eq!(r.status, b'I');
    let r = ok(&mut s, "discard all;");
    assert_eq!(r.tags, vec!["DISCARD ALL".to_string()]);
}

#[test]
fn set_role_is_reset_so_the_switched_roles_table_is_denied() {
    let (mut s, _g) = serve_roles("wire27-discard-role");
    assert_code(&query(&mut s, "SELECT id FROM t"), "42501");
    ok(&mut s, "SET ROLE other_r");
    assert_eq!(ok(&mut s, "SELECT id FROM t").rows, 3);
    ok(&mut s, "DISCARD ALL");
    assert_code(&query(&mut s, "SELECT id FROM t"), "42501");
}

#[test]
fn time_zone_is_restored_with_a_parameter_status_before_ready_for_query() {
    let (mut s, _g) = serve_roles("wire27-discard-tz");
    let r = ok(&mut s, "SET TIME ZONE 'Asia/Tokyo'");
    assert!(r.params.contains(&("TimeZone".into(), "Asia/Tokyo".into())));
    let r = ok(&mut s, "DISCARD ALL");
    assert_eq!(r.params, vec![("TimeZone".to_string(), "UTC".to_string())]);
}

#[test]
fn named_statements_are_dropped_and_the_unnamed_statement_survives() {
    let (mut s, _g) = serve_roles("wire27-discard-stmts");
    parse(&mut s, "keep_me_not", "SELECT 1");
    parse(&mut s, "", "DISCARD ALL");
    assert!(sync(&mut s).errors.is_empty());
    // 拡張クエリの `DISCARD ALL`（無名の文）。
    bind(&mut s, "", "");
    execute(&mut s, "");
    let r = sync(&mut s);
    assert!(r.errors.is_empty(), "{:?}", r.errors);
    assert_eq!(r.tags, vec!["DISCARD ALL".to_string()]);
    // 名前付きの文は消え（存在しない文への Bind と同じ分類）、無名の文は同じ接続でもう一度束縛できる。
    bind(&mut s, "p", "keep_me_not");
    assert_code(&sync(&mut s), UNKNOWN_STATEMENT);
    bind(&mut s, "", "");
    execute(&mut s, "");
    let r = sync(&mut s);
    assert!(r.errors.is_empty(), "{:?}", r.errors);
    assert_eq!(r.tags, vec!["DISCARD ALL".to_string()]);
}

/// 残した無名の文は、初期化後のロールで再検査される（`SET ROLE` 中に解析した文が権限を持ち越さない）。
#[test]
fn retained_unnamed_statement_is_rechecked_with_the_reset_role() {
    let (mut s, _g) = serve_roles("wire27-discard-unnamed");
    ok(&mut s, "SET ROLE other_r");
    parse(&mut s, "", "SELECT id FROM t");
    parse(&mut s, "d", "DISCARD ALL");
    bind(&mut s, "pd", "d");
    execute(&mut s, "pd");
    let r = sync(&mut s);
    assert_eq!(r.tags, vec!["DISCARD ALL".to_string()]);
    bind(&mut s, "", "");
    execute(&mut s, "");
    let r = sync(&mut s);
    assert_code(&r, "42501");
    assert_eq!(r.rows, 0);
}

/// プーラーの手順: 前の利用者の持ち越しカーソル・一時表・`SET ROLE`・名前付きの文が `ROLLBACK` と `DISCARD ALL`
/// だけで次の利用者から見えなくなる（`CLOSE ALL` などの個別の初期化は要らない）。
#[test]
fn pooler_reset_removes_everything_the_previous_user_left() {
    let (mut s, _g) = serve_roles("wire27-discard-pooler");
    ok(&mut s, "SET ROLE other_r");
    ok(&mut s, "BEGIN");
    ok(
        &mut s,
        "DECLARE c CURSOR WITH HOLD FOR SELECT id FROM t LIMIT 100",
    );
    ok(&mut s, "COMMIT");
    ok(&mut s, "CREATE TEMP TABLE tt (a INTEGER)");
    ok(&mut s, "INSERT INTO tt (a) VALUES (1)");
    parse(&mut s, "named", "SELECT id FROM t");
    assert!(sync(&mut s).errors.is_empty());
    ok(&mut s, "BEGIN");
    ok(&mut s, "DECLARE d CURSOR FOR SELECT id FROM t LIMIT 100");
    // Tx の中は拒否され、状態は変わらない。
    assert_code(&query(&mut s, "DISCARD ALL"), "25001");
    ok(&mut s, "ROLLBACK");
    assert_eq!(ok(&mut s, "FETCH 1 FROM c").rows, 1);
    ok(&mut s, "DISCARD ALL");
    assert_code(&query(&mut s, "FETCH 1 FROM c"), "34000");
    assert_code(&query(&mut s, "SELECT a FROM tt"), "42P01");
    assert_code(&query(&mut s, "SELECT id FROM t"), "42501");
    bind(&mut s, "p", "named");
    assert_code(&sync(&mut s), UNKNOWN_STATEMENT);
}

// intentional: docs/design/discard-all.md
#[test]
fn inside_a_transaction_and_in_a_multi_statement_message_it_is_25001() {
    let (mut s, _g) = serve_roles("wire27-discard-reject");
    ok(&mut s, "SET ROLE other_r");
    ok(&mut s, "BEGIN");
    let r = query(&mut s, "DISCARD ALL");
    assert_code(&r, "25001");
    assert_eq!(r.status, b'E');
    ok(&mut s, "ROLLBACK");
    // 複数文は何も実行しない（`SELECT 1` の行も返らない）。
    for sql in ["SELECT 1; DISCARD ALL", "DISCARD ALL; SELECT 1"] {
        let r = query(&mut s, sql);
        assert_code(&r, "25001");
        assert_eq!(r.rows, 0, "{sql}");
        assert_eq!(r.status, b'I', "{sql}");
    }
    // 状態は変わっていない。
    assert_eq!(ok(&mut s, "SELECT id FROM t").rows, 3);
    // 個別形は 0A000、不正な形は 42601。
    assert_code(&query(&mut s, "DISCARD TEMP"), "0A000");
    assert_code(&query(&mut s, "DISCARD"), "42601");
    assert_eq!(ok(&mut s, "SELECT id FROM t").rows, 3);
}

#[test]
fn in_a_pipeline_after_an_execute_it_is_25001_and_first_it_succeeds() {
    let (mut s, _g) = serve_roles("wire27-discard-pipeline");
    ok(&mut s, "SET ROLE other_r");
    parse(&mut s, "a", "SELECT id FROM t");
    parse(&mut s, "b", "DISCARD ALL");
    bind(&mut s, "pa", "a");
    execute(&mut s, "pa");
    bind(&mut s, "pb", "b");
    execute(&mut s, "pb");
    assert_code(&sync(&mut s), "25001");
    // 拒否は状態を変えない。
    assert_eq!(ok(&mut s, "SELECT id FROM t").rows, 3);
    // 先頭なら成功し、続く文は初期化後の状態で実行される（`DISCARD ALL` の前に Parse した名前付きの文は消える）。
    parse(&mut s, "b2", "DISCARD ALL");
    bind(&mut s, "pb", "b2");
    execute(&mut s, "pb");
    parse(&mut s, "", "SELECT id FROM t");
    bind(&mut s, "", "");
    execute(&mut s, "");
    let r = sync(&mut s);
    assert_eq!(r.tags.first().map(String::as_str), Some("DISCARD ALL"));
    assert_code(&r, "42501");
}

/// 先行文が `COMMIT` で区間を閉じても、同じ Sync サイクルの `DISCARD ALL` は `25001` のまま。
#[test]
fn in_a_pipeline_after_begin_commit_it_is_still_25001() {
    let (mut s, _g) = serve_roles("wire27-discard-after-commit");
    for (i, sql) in ["BEGIN", "COMMIT", "DISCARD ALL"].iter().enumerate() {
        let (stmt, portal) = (format!("s{i}"), format!("p{i}"));
        parse(&mut s, &stmt, sql);
        bind(&mut s, &portal, &stmt);
        execute(&mut s, &portal);
    }
    assert_code(&sync(&mut s), "25001");
}

/// 前の Sync から続く明示 Tx を `COMMIT`・`ROLLBACK` で終えた直後でも、同じサイクルの `DISCARD ALL` は `25001`。
#[test]
fn in_a_pipeline_after_ending_a_carried_over_tx_it_is_25001() {
    for (label, end) in [("commit", "COMMIT"), ("rollback", "ROLLBACK")] {
        let (mut s, _g) = serve_roles(&format!("wire27-discard-carried-{label}"));
        ok(&mut s, "SET ROLE other_r");
        ok(&mut s, "BEGIN");
        for (i, sql) in [end, "DISCARD ALL"].iter().enumerate() {
            let (stmt, portal) = (format!("s{i}"), format!("p{i}"));
            parse(&mut s, &stmt, sql);
            bind(&mut s, &portal, &stmt);
            execute(&mut s, &portal);
        }
        assert_code(&sync(&mut s), "25001");
        // 拒否は状態を変えない（ロールは戻らない）。
        assert_eq!(ok(&mut s, "SELECT id FROM t").rows, 3);
    }
}

/// 一時表があり `search_path` を変えた接続でも、拡張クエリの `DISCARD ALL` は成功する。
#[test]
fn extended_discard_all_works_with_a_temp_table_and_changed_search_path() {
    let (mut s, _g) = serve_roles("wire27-discard-ext-temp");
    ok(&mut s, "CREATE TEMP TABLE tt (a INTEGER)");
    ok(&mut s, "SET search_path TO pg_temp");
    parse(&mut s, "d", "DISCARD ALL");
    bind(&mut s, "pd", "d");
    execute(&mut s, "pd");
    let r = sync(&mut s);
    assert_eq!(r.tags.first().map(String::as_str), Some("DISCARD ALL"));
}

/// 同じ Sync サイクルで `DISCARD ALL` の後に失敗する書き込みが続いても、区間の巻き戻しで前のロールへ戻らない。
#[test]
fn a_failing_write_after_discard_in_the_same_cycle_does_not_restore_the_role() {
    let (mut s, _g) = serve_roles("wire27-discard-snapshot");
    ok(&mut s, "SET ROLE other_r");
    parse(&mut s, "d", "DISCARD ALL");
    parse(&mut s, "w", "INSERT INTO t (id, name) VALUES (1, 'dup')");
    bind(&mut s, "pd", "d");
    execute(&mut s, "pd");
    bind(&mut s, "pw", "w");
    execute(&mut s, "pw");
    let r = sync(&mut s);
    assert!(!r.errors.is_empty(), "the write must fail");
    assert_eq!(r.tags.first().map(String::as_str), Some("DISCARD ALL"));
    assert_code(&query(&mut s, "SELECT id FROM t"), "42501");
}

#[test]
fn three_tenants_see_only_their_own_rows_after_discard_all() {
    let (mut streams, _g) = serve_tenants("wire27-discard-tenants");
    for (i, s) in streams.iter_mut().enumerate() {
        let expected = i + 1;
        assert_eq!(ok(s, "SELECT id FROM documents").rows, expected);
        ok(s, "DISCARD ALL");
        assert_eq!(ok(s, "SELECT id FROM documents").rows, expected);
    }
}
