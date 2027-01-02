//! 読む表の `SELECT` を、wire の経路ごとに確かめる（SQL-40・RLS-12・WIRE-12 のポインタ）。
//!
//! 確定オラクルは engine の `tests/table_rls/sql40_read_target_collection.rs`。本ファイルは、users ファイルのユーザーと
//! 同名の LOGIN ロールに束縛される本番どおりの接続で、簡易クエリ・拡張クエリ・カーソル・`COPY` の応答が、読めない表では
//! `42501`、読める表では成功になることだけを固定する。

use crate::common;
use crate::temp_db;

use std::net::TcpStream;
use std::sync::Arc;

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::recovery::required_op_id::LedgerMode;
use engine::sql::mode::SessionState;
use engine::storage::{Storage, Visibility};

use common::*;

const TENANT: &str = "tenant-a";

fn serve() -> (std::net::SocketAddr, temp_db::CleanupGuard) {
    let (addr, guard, _) = serve_with_core();
    (addr, guard)
}

fn serve_with_core() -> (std::net::SocketAddr, temp_db::CleanupGuard, Arc<EngineCore>) {
    let path = temp_db::unique_db_path("wire-read-targets");
    let guard = temp_db::CleanupGuard(path.clone());
    let core = Arc::new(
        EngineCore::from_storage(
            Storage::open(&path).expect("open storage"),
            Box::new(CpuScalarProvider),
        )
        .with_ledger_mode(LedgerMode::CompareOnlyWithoutLedger),
    );
    let ctx = PolicyContext::with_visibilities(TENANT, [Visibility::Public, Visibility::Private])
        .expect("tenant");
    let run = |s: &mut SessionState, sql: &str| {
        core.execute_sql_in_session(&ctx, s, sql).expect(sql);
    };
    let mut op = SessionState::default();
    op.allow_ddl();
    run(&mut op, "CREATE ROLE alice LOGIN");
    run(&mut op, "CREATE ROLE own");
    run(&mut op, "CREATE ROLE vown");
    let mut own = SessionState::default();
    own.bind_role_ids(2, 2);
    own.allow_ddl();
    for sql in [
        "CREATE TABLE mine (v BIGINT PRIMARY KEY)",
        "INSERT INTO mine (v) VALUES (1)",
        "GRANT SELECT, INSERT, UPDATE, DELETE ON mine TO alice",
        "CREATE TABLE closed (id BIGINT PRIMARY KEY)",
        "INSERT INTO closed (id) VALUES (1)",
        "CREATE TABLE open (id BIGINT PRIMARY KEY)",
        "INSERT INTO open (id) VALUES (1)",
        "GRANT SELECT ON open TO alice",
        // 所有者が `closed` を読めず `open` を読めるビュー。
        "CREATE VIEW v_closed AS SELECT id FROM closed",
        "CREATE VIEW v_open AS SELECT id FROM open",
        "GRANT SELECT ON v_closed TO alice",
        "GRANT SELECT ON v_open TO alice",
        "ALTER VIEW v_closed OWNER TO vown",
        "ALTER VIEW v_open OWNER TO vown",
        "GRANT SELECT ON open TO vown",
    ] {
        run(&mut own, sql);
    }
    let users_path = write_user_store_file(&[("alice", TENANT, "pw-alice")]);
    let store =
        Arc::new(wire_server::auth::UserStore::load_from_file(&users_path).expect("user store"));
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    let limiter = wire_server::limits::ConnectionLimiter::new(4);
    let shared = Arc::clone(&core);
    std::thread::spawn(move || {
        wire_server::server::accept_loop_with_engine(
            listener,
            store,
            core,
            limiter,
            std::time::Duration::from_secs(5),
        );
    });
    (addr, guard, shared)
}

/// `ReadyForQuery` まで読み、最初の ErrorResponse の SQLSTATE か `ok`（行・COPY のデータの件数つき）を返す。
fn outcome(stream: &mut TcpStream) -> String {
    let (mut code, mut rows) = (None, 0);
    loop {
        let (ty, body) = read_message(stream);
        match ty {
            b'E' => {
                let field = body.split(|b| *b == 0).find(|f| f.first() == Some(&b'C'));
                let text = String::from_utf8_lossy(&field.expect("C field")[1..]).into_owned();
                code.get_or_insert(text);
            }
            b'D' | b'd' => rows += 1,
            b'Z' => return code.unwrap_or_else(|| format!("ok {rows}")),
            _ => {}
        }
    }
}

fn simple(stream: &mut TcpStream, sql: &str) -> String {
    send_simple_query(stream, sql);
    outcome(stream)
}

fn extended(stream: &mut TcpStream, sql: &str) -> String {
    send_length_prefixed_message(stream, b'P', &parse_body("", sql, 0));
    send_length_prefixed_message(stream, b'B', &bind_body("", ""));
    send_length_prefixed_message(stream, b'D', b"P\0");
    send_length_prefixed_message(stream, b'E', &execute_body("", 0));
    send_length_prefixed_message(stream, b'S', b"");
    outcome(stream)
}

// intentional: docs/design/privilege-check-paths.md
#[test]
fn wire_statements_are_checked_against_every_table_they_read() {
    let (addr, _guard) = serve();
    let mut s = authenticate_to_ready_for_query(addr, "alice", "pw-alice");
    for word in crate::sql_words::quotable_words() {
        for (table, want) in [("closed", "42501"), ("open", "ok 1")] {
            let body = format!("SELECT id AS \"{word}\" FROM {table}");
            let within = format!("SELECT v FROM mine WHERE v IN ({body})");
            for sql in [body.clone(), within.clone()] {
                assert_eq!(simple(&mut s, &sql), want, "simple: {sql}");
                // 拡張クエリは、部分クエリを含む `SELECT` を束縛で受け付けない（権限の検査はその前）。
                let refused = table == "open" && sql == within;
                let extended_want = if refused { "42601" } else { want };
                assert_eq!(extended(&mut s, &sql), extended_want, "extended: {sql}");
            }
            let explain = format!("EXPLAIN {within}");
            for got in [simple(&mut s, &explain), extended(&mut s, &explain)] {
                assert_eq!(got.starts_with("ok"), table == "open", "{explain}: {got}");
                assert!(table == "open" || got == want, "{explain}: {got}");
            }
            let copy = format!("COPY ({body}) TO STDOUT");
            assert_eq!(simple(&mut s, &copy), want, "{copy}");
            assert_eq!(extended(&mut s, &copy), want, "extended {copy}");
            for route in [simple, extended] {
                assert_eq!(simple(&mut s, "BEGIN"), "ok 0");
                let declared = route(&mut s, &format!("DECLARE k CURSOR FOR {body}"));
                if table == "open" {
                    assert_eq!(declared, "ok 0", "{body}");
                    assert_eq!(simple(&mut s, "FETCH ALL FROM k"), want, "{body}");
                } else {
                    assert_eq!(declared, want, "{body}");
                }
                assert_eq!(simple(&mut s, "ROLLBACK"), "ok 0");
                assert_eq!(simple(&mut s, "BEGIN"), "ok 0");
                let dml = format!("DELETE FROM mine WHERE v IN ({body})");
                let got = route(&mut s, &dml);
                assert_eq!(got.starts_with("ok"), table == "open", "{dml}: {got}");
                assert!(table == "open" || got == want, "{dml}: {got}");
                assert_eq!(simple(&mut s, "ROLLBACK"), "ok 0");
            }
        }
    }
}

/// ビューの本文の表は、ビューの所有者の権限で判定する（Issue #4693）。
// intentional: docs/design/privilege-check-paths.md
#[test]
fn wire_statements_are_checked_against_the_view_owner() {
    let (addr, _guard) = serve();
    let mut s = authenticate_to_ready_for_query(addr, "alice", "pw-alice");
    for (view, want) in [("v_closed", "42501"), ("v_open", "ok 1")] {
        let body = format!("SELECT id FROM {view}");
        for sql in [
            body.clone(),
            format!("SELECT max(id) FROM {view}"),
            format!("COPY ({body}) TO STDOUT"),
        ] {
            assert_eq!(simple(&mut s, &sql), want, "simple: {sql}");
            assert_eq!(extended(&mut s, &sql), want, "extended: {sql}");
        }
        let within = format!("SELECT v FROM mine WHERE v IN ({body})");
        assert_eq!(simple(&mut s, &within), want, "{within}");
        for route in [simple, extended] {
            assert_eq!(simple(&mut s, "BEGIN"), "ok 0");
            let declared = route(&mut s, &format!("DECLARE k CURSOR FOR {body}"));
            assert_eq!(declared.starts_with("ok"), view == "v_open", "{declared}");
            assert!(view == "v_open" || declared == want, "{declared}");
            assert_eq!(simple(&mut s, "ROLLBACK"), "ok 0");
        }
    }
}

/// `Parse` と `Bind` の間にビューが作り直されても、実行する本文をビューの所有者の権限で判定する（Issue #4693）。`Bind` と
/// `Execute` の間に作り直されたビューは実行しない。権限は、今の定義と `Bind` のときに展開した本文の両方で満たすこと。
// intentional: docs/design/privilege-check-paths.md
#[test]
fn the_body_bound_over_the_wire_is_checked_against_the_view_owner() {
    let (addr, _guard, core) = serve_with_core();
    let ctx = PolicyContext::with_visibilities(TENANT, [Visibility::Public, Visibility::Private])
        .expect("tenant");
    let own = |sql: &str| {
        let mut s = SessionState::default();
        s.bind_role_ids(2, 2);
        s.allow_ddl();
        core.execute_sql_in_session(&ctx, &mut s, sql).expect(sql);
    };
    let replace = |table: &str| {
        own(&format!(
            "CREATE OR REPLACE VIEW v_moving AS SELECT id FROM {table}"
        ));
        own("ALTER VIEW v_moving OWNER TO vown");
    };
    replace("open");
    own("GRANT SELECT ON v_moving TO alice");
    let mut s = authenticate_to_ready_for_query(addr, "alice", "pw-alice");
    let mut got = Vec::new();
    let mut again = Vec::new();
    for last in ["closed", "open"] {
        for revoke in [false, true] {
            own("GRANT SELECT ON closed TO vown");
            replace("open");
            let sql = "SELECT id FROM v_moving WHERE id > $1";
            // 無名の文と portal は `Sync` を越えないので、`Flush` で応答だけを受け取る。
            send_length_prefixed_message(&mut s, b'P', &parse_body("", sql, 0));
            send_length_prefixed_message(&mut s, b'H', b"");
            assert_eq!(read_message(&mut s).0, b'1');
            replace("closed");
            send_length_prefixed_message(&mut s, b'B', &crate::wire_lateral::bind_msg(&["0"]));
            send_length_prefixed_message(&mut s, b'H', b"");
            assert_eq!(read_message(&mut s).0, b'2');
            if last == "open" {
                replace("open");
            }
            if revoke {
                own("REVOKE SELECT ON closed FROM vown");
            }
            send_length_prefixed_message(&mut s, b'E', &execute_body("", 0));
            send_length_prefixed_message(&mut s, b'S', b"");
            got.push((last, revoke, outcome(&mut s)));
            // 準備し直した文は、今の定義だけで判定する。
            send_length_prefixed_message(&mut s, b'P', &parse_body("", sql, 0));
            send_length_prefixed_message(&mut s, b'B', &crate::wire_lateral::bind_msg(&["0"]));
            send_length_prefixed_message(&mut s, b'E', &execute_body("", 0));
            send_length_prefixed_message(&mut s, b'S', b"");
            again.push((last, revoke, outcome(&mut s)));
        }
    }
    // `Bind` の後に作り直されたビューは、権限を満たせば同一性の照合が `0A000` で拒否する。
    let want = [
        ("closed", false, "ok 1".to_string()),
        ("closed", true, "42501".to_string()),
        ("open", false, "0A000".to_string()),
        ("open", true, "42501".to_string()),
    ];
    assert_eq!(got, want);
    let want_again = [
        ("closed", false, "ok 1".to_string()),
        ("closed", true, "42501".to_string()),
        ("open", false, "ok 1".to_string()),
        ("open", true, "ok 1".to_string()),
    ];
    assert_eq!(again, want_again);
}
