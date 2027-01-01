//! セッションロールの削除後の実接続の拒否（Issue #4713。SQL-39・SQL-40 のポインタ）。
//!
//! 文の種類と主体の区分の網羅は engine の `sql_t40_up/sql4713_dropped_session_role.rs` が受け持ち、
//! ここは簡易・拡張・中断した portal・カーソル・`COPY` の実接続の経路を固定する。

use crate::common;
use crate::temp_db;

use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::mode::SessionState;
use engine::storage::{Storage, Visibility};

use common::*;

const TENANT: &str = "tenant-a";
const DENIED: &str = "E:42501";

struct Server {
    addr: SocketAddr,
    core: Arc<EngineCore>,
    _guard: temp_db::CleanupGuard,
}

fn operator(core: &EngineCore, sql: &str) {
    let ctx = PolicyContext::with_visibilities(TENANT, [Visibility::Public, Visibility::Private])
        .expect("valid tenant");
    let mut op = SessionState::default();
    // `CREATE ROLE` は束縛なしで実行し、他の文は専用のロール `root`（ID 2）に束縛する（権限の付与に要る）。
    if !sql.starts_with("CREATE ROLE") {
        op.bind_role_ids(2, 2);
        op.grant_bootstrap_all_privileges();
    }
    op.allow_ddl();
    core.execute_sql_in_session(&ctx, &mut op, sql).expect(sql);
}

/// `alice` はロール `alice` に束縛され、`--ddl-allowed-users` に載る。
fn serve(label: &str) -> Server {
    let path = temp_db::unique_db_path(label);
    let guard = temp_db::CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    let core = Arc::new(EngineCore::from_storage(
        storage,
        Box::new(CpuScalarProvider),
    ));
    for sql in [
        "CREATE ROLE alice LOGIN",
        "CREATE ROLE root",
        "CREATE TABLE secret (id BIGINT PRIMARY KEY)",
        "INSERT INTO secret (id) VALUES (1), (2)",
        "GRANT SELECT, INSERT ON secret TO PUBLIC",
    ] {
        operator(&core, sql);
    }
    let users = write_user_store_file(&[("alice", TENANT, "pw-alice")]);
    let addr = spawn_server_with_engine_ddl_users(&users, Arc::clone(&core), &["alice"]);
    Server {
        addr,
        core,
        _guard: guard,
    }
}

/// `ReadyForQuery` まで読み、`C:タグ`・`E:SQLSTATE`・`D`・`G`・`H`・`suspended`・`Z` の列にする。
fn cycle(s: &mut TcpStream) -> Vec<String> {
    let mut out = Vec::new();
    loop {
        let (kind, body) = read_message(s);
        let text = |b: &[u8]| {
            String::from_utf8_lossy(b)
                .trim_end_matches('\0')
                .to_string()
        };
        match kind {
            b'E' => {
                let code = body
                    .split(|b| *b == 0)
                    .find_map(|f| f.strip_prefix(b"C"))
                    .expect("SQLSTATE");
                out.push(format!("E:{}", text(code)));
            }
            b'C' => out.push(format!("C:{}", text(&body))),
            b'D' => out.push("D".to_string()),
            b'G' => {
                out.push("G".to_string());
                return out;
            }
            b'H' => out.push("H".to_string()),
            b's' => out.push("suspended".to_string()),
            b'Z' => {
                out.push("Z".to_string());
                return out;
            }
            _ => {}
        }
    }
}

fn simple(s: &mut TcpStream, sql: &str) -> Vec<String> {
    send_simple_query(s, sql);
    cycle(s)
}

fn send_and_sync(s: &mut TcpStream, messages: &[(u8, Vec<u8>)]) -> Vec<String> {
    for (kind, body) in messages {
        send_length_prefixed_message(s, *kind, body);
    }
    send_length_prefixed_message(s, b'S', &[]);
    cycle(s)
}

fn assert_denied(got: &[String], what: &str) {
    let refused = got.iter().any(|l| l == DENIED);
    let leaked = got.iter().any(|l| l == "D" || l == "H" || l == "G");
    assert!(refused && !leaked, "{what}: {got:?}");
}

#[test]
fn every_wire_entry_is_refused_after_the_role_is_dropped() {
    let srv = serve("sql4713-wire");
    let mut s = authenticate_to_ready_for_query(srv.addr, "alice", "pw-alice");
    let read = "SELECT id FROM secret";
    // 準備した文・中断した portal・カーソルを持った状態で削除する。
    for sql in [
        "BEGIN",
        "DECLARE c CURSOR WITH HOLD FOR SELECT id FROM secret",
        "COMMIT",
        "BEGIN",
    ] {
        let got = simple(&mut s, sql);
        assert!(!got.iter().any(|l| l.starts_with("E:")), "{sql}: {got:?}");
    }
    let got = send_and_sync(
        &mut s,
        &[
            (b'P', parse_body("named", read, 0)),
            (b'B', bind_body("p", "named")),
            (b'E', execute_body("p", 1)),
        ],
    );
    assert!(got.iter().any(|l| l == "suspended"), "{got:?}");
    let got = send_and_sync(&mut s, &[(b'P', parse_body("fetch", "FETCH 1 FROM c", 0))]);
    assert!(!got.iter().any(|l| l.starts_with("E:")), "{got:?}");

    operator(&srv.core, "DROP ROLE alice");

    let got = send_and_sync(&mut s, &[(b'E', execute_body("p", 0))]);
    assert_denied(&got, "suspended portal");
    simple(&mut s, "ROLLBACK");

    for sql in [
        read,
        "SELECT 1",
        "INSERT INTO secret (id) VALUES (9)",
        "SELECT id FROM missing",
        "FETCH 1 FROM c",
        "COPY secret TO STDOUT",
        "COPY secret (id) FROM STDIN",
    ] {
        assert_denied(&simple(&mut s, sql), sql);
    }
    for (what, messages) in [
        ("parse", vec![(b'P', parse_body("", read, 0))]),
        (
            "parse missing",
            vec![(b'P', parse_body("", "SELECT id FROM missing", 0))],
        ),
        ("bind", vec![(b'B', bind_body("", "named"))]),
        ("bind fetch", vec![(b'B', bind_body("", "fetch"))]),
        (
            "describe fetch",
            vec![(b'D', [b"S".as_slice(), b"fetch\0"].concat())],
        ),
        (
            "describe",
            vec![(b'D', [b"S".as_slice(), b"named\0"].concat())],
        ),
    ] {
        assert_denied(&send_and_sync(&mut s, &messages), what);
    }
    let got = simple(&mut s, "RESET ROLE");
    assert!(!got.iter().any(|l| l.starts_with("E:")), "{got:?}");
    assert_denied(&simple(&mut s, read), "after reset");
}

/// 文の入口のロール確認は、占有を持つ Tx の `SAVEPOINT` を壊さない（束縛だけ・`SET ROLE` 中の両方。複数文の
/// メッセージと拡張クエリの `Sync` 区間）。
#[test]
fn savepoints_stay_usable_in_implicit_blocks() {
    let srv = serve("sql4713-savepoint-wire");
    operator(&srv.core, "CREATE ROLE sw");
    operator(&srv.core, "GRANT sw TO alice");
    operator(&srv.core, "GRANT UPDATE ON secret TO PUBLIC");
    let statements = [
        "SELECT id FROM secret",
        "BEGIN",
        "SAVEPOINT p",
        "SELECT id FROM secret",
        "ROLLBACK TO SAVEPOINT p",
        "COMMIT",
    ];
    for setup in [None, Some("SET ROLE sw")] {
        let mut s = authenticate_to_ready_for_query(srv.addr, "alice", "pw-alice");
        if let Some(sql) = setup {
            let got = simple(&mut s, sql);
            assert!(!got.iter().any(|l| l.starts_with("E:")), "{got:?}");
        }
        let got = simple(&mut s, &statements.join("; "));
        assert!(
            !got.iter().any(|l| l.starts_with("E:")),
            "{setup:?}: {got:?}"
        );
        let mut messages = Vec::new();
        // 区間の最初の文は、行を変えずに占有を取る行ロックの `SELECT`（区間を張る文）。
        for sql in ["SELECT id FROM secret FOR UPDATE"]
            .iter()
            .chain(&statements[1..])
        {
            messages.push((b'P', parse_body("", sql, 0)));
            messages.push((b'B', bind_body("", "")));
            messages.push((b'E', execute_body("", 0)));
        }
        let got = send_and_sync(&mut s, &messages);
        assert!(
            !got.iter().any(|l| l.starts_with("E:")),
            "{setup:?}: {got:?}"
        );
    }
}
