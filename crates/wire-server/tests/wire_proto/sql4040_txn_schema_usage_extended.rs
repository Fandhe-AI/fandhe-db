//! SCHEMA の USAGE の `GRANT` だけを積んだ明示 Tx（`BEGIN; GRANT USAGE ON SCHEMA s TO rb; ...`）の後の拡張クエリが
//! wire 越しに受理されること（SQL-80・SQL-40 のポインタ、Issue #4040。親 #3700）を、生バイトの wire クライアントで検証する。
//! 接続は users ファイルのユーザーと同名の LOGIN ロールへ束縛される（ACL を引く主体）。本番の呼び出し順
//! （Parse → Describe(S) → Bind → Describe(P) → Execute → Sync）で受理され、
//! 他テナントの同名 SCHEMA の付与は応答に影響しない。REVOKE の後の `42501` は engine の `sql4040_*` が固定する。

use crate::common;
use crate::temp_db;

use std::net::TcpStream;
use std::sync::Arc;

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::mode::SessionState;
use engine::storage::{Storage, Visibility};

use common::*;

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn setup(core: &EngineCore, tenant: &str, role: Option<u64>, sql: &str) {
    let mut s = SessionState::default();
    if let Some(id) = role {
        s.bind_role_ids(id, id);
    }
    s.allow_ddl();
    if let Err(e) = core.execute_sql_in_session(&ctx(tenant), &mut s, sql) {
        panic!("setup {tenant}: {sql}: {e}");
    }
}

/// 各テナントに LOGIN ロール（users ファイルのユーザーと同名）・`rb`・SCHEMA `s`・`s.t`（所有者はそのロール）を置く。
/// ロール ID は作成順の通し番号（alice=1・rb=2、bob=3・rb=4）。
fn serve() -> (std::net::SocketAddr, temp_db::CleanupGuard) {
    let path = temp_db::unique_db_path("sql4040-txn-schema-usage-ext-wire");
    let guard = temp_db::CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    let core = Arc::new(EngineCore::from_storage(
        storage,
        Box::new(CpuScalarProvider),
    ));
    for (tenant, login, owner_id) in [("tenant-a", "alice", 1u64), ("tenant-b", "bob", 3)] {
        setup(&core, tenant, None, &format!("CREATE ROLE {login} LOGIN"));
        setup(&core, tenant, None, "CREATE ROLE rb");
        setup(&core, tenant, Some(owner_id), "CREATE SCHEMA s");
        setup(
            &core,
            tenant,
            Some(owner_id),
            "CREATE TABLE s.t (id BIGINT PRIMARY KEY, body TEXT)",
        );
        setup(
            &core,
            tenant,
            Some(owner_id),
            &format!(
                "INSERT INTO s.t (id, body) VALUES (1, 'seed') USING OPERATION_ID 'seed-{tenant}'"
            ),
        );
    }
    // bob 側の付与は alice の応答に影響しない。
    setup(&core, "tenant-b", Some(3), "GRANT USAGE ON SCHEMA s TO rb");
    let users_path = write_user_store_file(&[
        ("alice", "tenant-a", "pw-alice"),
        ("bob", "tenant-b", "pw-bob"),
    ]);
    let store =
        Arc::new(wire_server::auth::UserStore::load_from_file(&users_path).expect("user store"));
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    let limiter = wire_server::limits::ConnectionLimiter::new(16);
    std::thread::spawn(move || {
        wire_server::server::accept_loop_with_engine(
            listener,
            store,
            core,
            limiter,
            std::time::Duration::from_secs(5),
        );
    });
    (addr, guard)
}

fn expect_tag(stream: &mut TcpStream, sql: &str, tag: &str, status: u8) {
    send_simple_query(stream, sql);
    assert_eq!(read_command_complete(stream), tag, "{sql}");
    assert_eq!(read_ready_for_query_status(stream), status, "{sql}");
}

fn describe_body(kind: u8, name: &str) -> Vec<u8> {
    let mut body = vec![kind];
    body.extend_from_slice(name.as_bytes());
    body.push(0);
    body
}

/// 応答の要約。`types` は Sync までの応答メッセージの型バイト列、`error` は ErrorResponse の SQLSTATE。
struct Reply {
    types: Vec<u8>,
    error: Option<String>,
}

/// Parse → Describe(S) → Bind → Describe(P) → Execute → Sync を 1 往復で流し、応答を ReadyForQuery まで読む。
fn extended(stream: &mut TcpStream, sql: &str) -> Reply {
    send_length_prefixed_message(stream, b'P', &parse_body("", sql, 0));
    send_length_prefixed_message(stream, b'D', &describe_body(b'S', ""));
    send_length_prefixed_message(stream, b'B', &bind_body("", ""));
    send_length_prefixed_message(stream, b'D', &describe_body(b'P', ""));
    send_length_prefixed_message(stream, b'E', &execute_body("", 0));
    send_length_prefixed_message(stream, b'S', &[]);
    let mut types = Vec::new();
    let mut error = None;
    loop {
        let (ty, body) = read_message(stream);
        types.push(ty);
        if ty == b'E' {
            let mut i = 0;
            while i < body.len() && body[i] != 0 {
                let field = body[i];
                let end = body[i + 1..].iter().position(|b| *b == 0).unwrap_or(0) + i + 1;
                if field == b'C' {
                    error = Some(String::from_utf8_lossy(&body[i + 1..end]).to_string());
                }
                i = end + 1;
            }
        }
        if ty == b'Z' {
            return Reply { types, error };
        }
    }
}

/// GRANT の後の SELECT・INSERT は拡張クエリで受理され、SELECT は RowDescription を返す。
#[test]
fn usage_grant_tx_accepts_the_extended_protocol() {
    let (addr, _g) = serve();
    let mut alice = authenticate_to_ready_for_query(addr, "alice", "pw-alice");
    expect_tag(&mut alice, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut alice, "GRANT USAGE ON SCHEMA s TO rb;", "GRANT", b'T');
    let r = extended(&mut alice, "SELECT id FROM s.t");
    assert_eq!(r.error, None, "{:?}", r.types);
    assert!(r.types.contains(&b'T'), "{:?}", r.types);
    let r = extended(
        &mut alice,
        "INSERT INTO s.t (id, body) VALUES (2, 'b') USING OPERATION_ID 'a-w1'",
    );
    assert_eq!(r.error, None, "{:?}", r.types);
    expect_tag(&mut alice, "ROLLBACK;", "ROLLBACK", b'I');
}

/// データ変更 CTE は、拡張クエリでも受理され、ROLLBACK の後に残らない。
#[test]
fn data_modifying_cte_is_accepted_over_the_extended_protocol() {
    let (addr, _g) = serve();
    let mut alice = authenticate_to_ready_for_query(addr, "alice", "pw-alice");
    expect_tag(&mut alice, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut alice, "GRANT USAGE ON SCHEMA s TO rb;", "GRANT", b'T');
    let r = extended(
        &mut alice,
        "WITH d AS (DELETE FROM s.t RETURNING id) SELECT id FROM d",
    );
    assert_eq!(r.error, None, "{:?}", r.types);
    expect_tag(&mut alice, "ROLLBACK;", "ROLLBACK", b'I');
    // 削除は取り消され、確定済みの行が残る。
    let r = extended(&mut alice, "SELECT id FROM s.t");
    assert_eq!(r.error, None, "{:?}", r.types);
    assert!(
        r.types.contains(&b'D'),
        "row must survive ROLLBACK: {:?}",
        r.types
    );
}
