//! 権限の無いロールの文が、wire の拡張クエリ・簡易クエリ・明示 Tx のどれでも、書き込みの占有を取る前に拒否されること
//! （SQL-40・RLS-12・WIRE-11 のポインタ。Issue #4675）。拡張クエリの DML は Sync 区間の暗黙 Tx が Execute の前に占有を
//! 取るため、engine の行列試験（`table_rls/sql40_authorize_before_writer.rs`）とは別に、生バイトの往復で確かめる。

use crate::common;
use crate::temp_db;

use std::io::Write;
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::time::Duration;

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::mode::SessionState;
use engine::storage::{Storage, Visibility};

use common::*;

fn setup(core: &EngineCore, tenant: &str, role: Option<u64>, sql: &str) {
    let ctx = PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant");
    let mut s = SessionState::default();
    if let Some(id) = role {
        s.bind_role_ids(id, id);
    }
    s.allow_ddl();
    if let Err(e) = core.execute_sql_in_session(&ctx, &mut s, sql) {
        panic!("setup {tenant}: {sql}: {e}");
    }
}

/// `alice`（所有者。DDL 可）と `eve`（一部の権限だけ）が tenant-a、`bob` が tenant-b。占有の待ちは短い。
fn serve() -> (SocketAddr, temp_db::CleanupGuard) {
    let path = temp_db::unique_db_path("sql40-authorize-before-writer-wire");
    let guard = temp_db::CleanupGuard(path.clone());
    let core = Arc::new(
        EngineCore::from_storage(
            Storage::open(&path).expect("open storage"),
            Box::new(CpuScalarProvider),
        )
        .with_write_lock_wait(Duration::from_millis(200)),
    );
    setup(&core, "tenant-a", None, "CREATE ROLE alice LOGIN");
    setup(&core, "tenant-a", None, "CREATE ROLE eve LOGIN");
    setup(&core, "tenant-b", None, "CREATE ROLE bob LOGIN");
    for sql in [
        "CREATE TABLE t (id BIGINT PRIMARY KEY, n BIGINT)",
        "CREATE TABLE ins (id BIGINT PRIMARY KEY, n BIGINT)",
        "CREATE TABLE par (id BIGINT PRIMARY KEY)",
        "CREATE TABLE chi (id BIGINT PRIMARY KEY, p BIGINT REFERENCES par (id))",
        "CREATE SEQUENCE sq",
        "CREATE SCHEMA se",
        "GRANT INSERT ON ins TO eve",
        "GRANT TRUNCATE ON par TO eve",
        "CREATE TABLE o (id BIGINT PRIMARY KEY)",
    ] {
        setup(&core, "tenant-a", Some(1), sql);
    }
    setup(&core, "tenant-b", Some(3), "GRANT INSERT ON o TO bob");
    let users = write_user_store_file(&[
        ("alice", "tenant-a", "pw-alice"),
        ("eve", "tenant-a", "pw-eve"),
        ("bob", "tenant-b", "pw-bob"),
    ]);
    (
        spawn_server_with_engine_ddl_users(&users, core, &["alice"]),
        guard,
    )
}

const DENIED: [&str; 7] = [
    "ALTER TABLE t OWNER TO eve",
    "GRANT SELECT ON t TO eve",
    "DROP SCHEMA se",
    "SELECT nextval('sq')",
    "INSERT INTO ins (id, n) VALUES (1, nextval('sq')) USING OPERATION_ID 'e1'",
    "INSERT INTO ins (id, n) VALUES (1, 1), (2, nextval('sq')) RETURNING id USING OPERATION_ID 'e2'",
    "TRUNCATE par CASCADE USING OPERATION_ID 'e3'",
];

/// 次の `ReadyForQuery` まで、または `until_error` なら ErrorResponse まで読み、SQLSTATE（無ければ `ok`）を返す。
fn outcome(stream: &mut TcpStream, until_error: bool) -> String {
    let mut code = "ok".to_string();
    loop {
        let (ty, body) = read_message(stream);
        if ty == b'E' {
            code = body
                .split(|b| *b == 0)
                .find_map(|f| f.strip_prefix(b"C"))
                .map(|c| String::from_utf8_lossy(c).to_string())
                .expect("sqlstate");
            if until_error {
                return code;
            }
        }
        if ty == b'Z' {
            return code;
        }
    }
}

fn simple(stream: &mut TcpStream, sql: &str) -> String {
    send_simple_query(stream, sql);
    outcome(stream, false)
}

fn send_extended(stream: &mut TcpStream, sql: &str) {
    send_length_prefixed_message(stream, b'P', &parse_body("", sql, 0));
    send_length_prefixed_message(stream, b'B', &bind_body("", ""));
    send_length_prefixed_message(stream, b'E', &execute_body("", 0));
}

fn bob_insert(n: &mut u32) -> String {
    *n += 1;
    format!("INSERT INTO o (id) VALUES ({n}) USING OPERATION_ID 'b{n}'")
}

/// 別テナントが占有している間も `42501` のままで、拒否の後（Sync の前・明示 Tx を開いたまま）に別テナントが書ける。
#[test]
fn denied_statements_never_take_the_writer_over_the_wire() {
    let (addr, _g) = serve();
    let mut eve = authenticate_to_ready_for_query(addr, "eve", "pw-eve");
    let mut bob = authenticate_to_ready_for_query(addr, "bob", "pw-bob");
    let mut n = 0;
    for sql in DENIED {
        // Sync を送る前。
        send_extended(&mut eve, sql);
        send_length_prefixed_message(&mut eve, b'H', &[]);
        eve.flush().expect("flush");
        assert_eq!(outcome(&mut eve, true), "42501", "{sql}");
        assert_eq!(simple(&mut bob, &bob_insert(&mut n)), "ok", "{sql}");
        send_length_prefixed_message(&mut eve, b'S', &[]);
        assert_eq!(outcome(&mut eve, false), "ok", "{sql}");

        // 明示 Tx を開いたまま（簡易・拡張）。
        for extended in [false, true] {
            // SAVEPOINT があると、失敗した Tx も占有を手放さない。
            assert_eq!(simple(&mut eve, "BEGIN"), "ok");
            assert_eq!(simple(&mut eve, "SAVEPOINT a"), "ok");
            let got = if extended {
                send_extended(&mut eve, sql);
                send_length_prefixed_message(&mut eve, b'S', &[]);
                outcome(&mut eve, false)
            } else {
                simple(&mut eve, sql)
            };
            assert_eq!(got, "42501", "extended={extended} {sql}");
            assert_eq!(simple(&mut bob, &bob_insert(&mut n)), "ok", "{sql}");
            assert_eq!(simple(&mut eve, "ROLLBACK"), "ok");
        }

        // 別テナントが占有している間。
        assert_eq!(simple(&mut bob, "BEGIN"), "ok");
        assert_eq!(simple(&mut bob, &bob_insert(&mut n)), "ok");
        assert_eq!(simple(&mut eve, sql), "42501", "busy simple {sql}");
        send_extended(&mut eve, sql);
        send_length_prefixed_message(&mut eve, b'S', &[]);
        assert_eq!(outcome(&mut eve, false), "42501", "busy extended {sql}");
        assert_eq!(simple(&mut bob, "COMMIT"), "ok");
    }
}

/// Bind の後に取り消された権限は、別テナントが占有している間でも `42501`。権限が残っていれば今までどおり書ける。
#[test]
fn revoke_after_bind_is_denied_before_the_writer() {
    let (addr, _g) = serve();
    let mut alice = authenticate_to_ready_for_query(addr, "alice", "pw-alice");
    let mut eve = authenticate_to_ready_for_query(addr, "eve", "pw-eve");
    let mut bob = authenticate_to_ready_for_query(addr, "bob", "pw-bob");
    let mut n = 0;
    let bind = |eve: &mut TcpStream, id: u32| {
        let sql = format!("INSERT INTO ins (id, n) VALUES ({id}, 1) USING OPERATION_ID 'p{id}'");
        send_length_prefixed_message(eve, b'P', &parse_body("", &sql, 0));
        send_length_prefixed_message(eve, b'B', &bind_body("", ""));
        send_length_prefixed_message(eve, b'H', &[]);
        eve.flush().expect("flush");
        assert_eq!(read_message(eve).0, b'1');
        assert_eq!(read_message(eve).0, b'2');
    };
    let execute = |eve: &mut TcpStream| {
        send_length_prefixed_message(eve, b'E', &execute_body("", 0));
        send_length_prefixed_message(eve, b'S', &[]);
        outcome(eve, false)
    };

    bind(&mut eve, 1);
    assert_eq!(execute(&mut eve), "ok");

    bind(&mut eve, 2);
    assert_eq!(simple(&mut alice, "REVOKE INSERT ON ins FROM eve"), "ok");
    assert_eq!(simple(&mut bob, "BEGIN"), "ok");
    assert_eq!(simple(&mut bob, &bob_insert(&mut n)), "ok");
    assert_eq!(execute(&mut eve), "42501");
    assert_eq!(simple(&mut bob, "COMMIT"), "ok");
}

/// `LOCK TABLE` の拒否も占有を取らない。1 メッセージに `BEGIN` と並べた形・拡張クエリ・占有の競合中も `42501`・`42P01` のまま。
/// 権限を付ければ取れる。
#[test]
fn denied_lock_table_never_takes_the_writer_over_the_wire() {
    let (addr, _g) = serve();
    let mut alice = authenticate_to_ready_for_query(addr, "alice", "pw-alice");
    let mut eve = authenticate_to_ready_for_query(addr, "eve", "pw-eve");
    let mut bob = authenticate_to_ready_for_query(addr, "bob", "pw-bob");
    let mut n = 0;
    for (sql, want) in [
        ("LOCK TABLE t", "42501"),
        ("LOCK TABLE t IN ACCESS SHARE MODE NOWAIT", "42501"),
        ("LOCK TABLE ins", "42501"),
        ("LOCK TABLE nosuch", "42P01"),
    ] {
        for busy in [false, true] {
            for form in ["simple", "extended", "one message"] {
                if busy {
                    assert_eq!(simple(&mut bob, "BEGIN"), "ok");
                    assert_eq!(simple(&mut bob, &bob_insert(&mut n)), "ok");
                }
                let got = if form == "one message" {
                    simple(&mut eve, &format!("BEGIN; SAVEPOINT a; {sql}"))
                } else {
                    assert_eq!(simple(&mut eve, "BEGIN"), "ok");
                    assert_eq!(simple(&mut eve, "SAVEPOINT a"), "ok");
                    if form == "simple" {
                        simple(&mut eve, sql)
                    } else {
                        send_extended(&mut eve, sql);
                        send_length_prefixed_message(&mut eve, b'S', &[]);
                        outcome(&mut eve, false)
                    }
                };
                assert_eq!(got, want, "busy={busy} {form} {sql}");
                if busy {
                    assert_eq!(simple(&mut bob, "COMMIT"), "ok");
                }
                assert_eq!(simple(&mut bob, &bob_insert(&mut n)), "ok", "{form} {sql}");
                assert_eq!(simple(&mut eve, "ROLLBACK"), "ok");
            }
        }
    }
    let row_exclusive = "LOCK TABLE ins IN ROW EXCLUSIVE MODE";
    assert_eq!(simple(&mut alice, "GRANT MAINTAIN ON t TO eve"), "ok");
    for sql in ["LOCK TABLE t", row_exclusive] {
        assert_eq!(simple(&mut eve, "BEGIN"), "ok");
        assert_eq!(simple(&mut eve, sql), "ok", "{sql}");
        assert_eq!(simple(&mut bob, &bob_insert(&mut n)), "55P03", "{sql}");
        assert_eq!(simple(&mut eve, "COMMIT"), "ok");
    }
}
