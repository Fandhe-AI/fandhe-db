//! DDL の後の `SET ROLE`・`RESET ROLE` の実接続の検証（Issue #4354。SQL-39・SQL-40・SQL-80・WIRE-11 のポインタ。
//! 設計記録: `docs/design/explicit-transaction.md` の「#4354 の実装記録」）。
//!
//! 文の種類の網羅は engine の `sql_t40_up/sql4354_set_role_after_ddl.rs` が受け持ち、ここは実接続でしか通らない経路
//! （複数文の暗黙 Tx・拡張クエリの `Sync` 区間・DDL より前に Bind した portal・別接続の `DROP ROLE`）を固定する。

use crate::common;
use crate::temp_db;

use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::time::Duration;

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::mode::SessionState;
use engine::storage::{Storage, Visibility};

use common::*;

const TENANT: &str = "tenant-a";
const READ: &str = "SELECT id FROM secret";
const ROWS: [&str; 4] = ["D:1", "D:2", "C:SELECT 2", "Z:I"];

struct Server {
    addr: SocketAddr,
    _guard: temp_db::CleanupGuard,
}

/// `alice` は `--ddl-allowed-users` に載る運用者、`low` は `secret` の権限が無いロール。
fn serve(label: &str) -> Server {
    let path = temp_db::unique_db_path(label);
    let guard = temp_db::CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    let core = Arc::new(
        EngineCore::from_storage(storage, Box::new(CpuScalarProvider))
            .with_write_lock_wait(Duration::from_millis(200)),
    );
    let ctx = PolicyContext::with_visibilities(TENANT, [Visibility::Public, Visibility::Private])
        .expect("valid tenant");
    let mut op = SessionState::default();
    op.allow_ddl();
    for sql in ["CREATE ROLE alice LOGIN", "CREATE ROLE low"] {
        core.execute_sql_in_session(&ctx, &mut op, sql).expect(sql);
    }
    // ロール ID は作成順（`alice` = 1）。
    op.bind_role_ids(1, 1);
    for sql in [
        "GRANT low TO alice",
        "CREATE TABLE secret (id BIGINT PRIMARY KEY)",
        "INSERT INTO secret (id) VALUES (1), (2)",
    ] {
        core.execute_sql_in_session(&ctx, &mut op, sql).expect(sql);
    }
    let users = write_user_store_file(&[("alice", TENANT, "pw-alice")]);
    let addr = spawn_server_with_engine_ddl_users(&users, core, &["alice"]);
    Server {
        addr,
        _guard: guard,
    }
}

fn login(srv: &Server) -> TcpStream {
    authenticate_to_ready_for_query(srv.addr, "alice", "pw-alice")
}

/// `ReadyForQuery` まで読み、`C:タグ`・`D:先頭セル`・`E:SQLSTATE`・`Z:状態` の列にする。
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
            b'D' => out.push(format!("D:{}", text(body.get(6..).unwrap_or_default()))),
            b's' => out.push("suspended".to_string()),
            b'Z' => {
                out.push(format!("Z:{}", text(&body)));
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

fn sync(s: &mut TcpStream) -> Vec<String> {
    send_length_prefixed_message(s, b'S', &[]);
    cycle(s)
}

fn execute_portal(s: &mut TcpStream, portal: &str) -> Vec<String> {
    send_length_prefixed_message(s, b'E', &execute_body(portal, 0));
    sync(s)
}

/// 名前付きの文と portal を作る（実行はしない）。
fn bind_portal(s: &mut TcpStream, name: &str, sql: &str) {
    send_length_prefixed_message(s, b'P', &parse_body(name, sql, 0));
    send_length_prefixed_message(s, b'B', &bind_body(name, name));
    let got = sync(s);
    assert!(!got.iter().any(|l| l.starts_with("E:")), "{sql}: {got:?}");
}

/// 1 つの `Sync` 区間で、文を順に Parse・Bind・Execute する。
fn section(s: &mut TcpStream, sqls: &[&str]) -> Vec<String> {
    for sql in sqls {
        send_length_prefixed_message(s, b'P', &parse_body("", sql, 0));
        send_length_prefixed_message(s, b'B', &bind_body("", ""));
        send_length_prefixed_message(s, b'E', &execute_body("", 0));
    }
    sync(s)
}

/// 暗黙 Tx の失敗は、切り替えと同じ区間の DDL を一緒に取り消す。成功すれば切り替えは残る。
#[test]
fn implicit_transactions_restore_the_switch_on_failure() {
    let srv = serve("sql4354-implicit");
    let mut s = login(&srv);
    let create = "CREATE TABLE n1 (id BIGINT PRIMARY KEY)";

    let message = format!("{create}; SET ROLE low; {READ}");
    assert_eq!(
        simple(&mut s, &message),
        ["C:CREATE TABLE", "C:SET", "E:42501", "Z:I"]
    );
    assert_eq!(simple(&mut s, READ), ROWS);

    // 書き込みで区間の Tx が開いた後の DDL と切り替えは、失敗で一緒に戻る。
    let insert = "INSERT INTO secret (id) VALUES (3)";
    assert_eq!(
        section(&mut s, &[insert, create, "SET ROLE low", READ]),
        ["C:INSERT 0 1", "C:CREATE TABLE", "C:SET", "E:42501", "Z:I"]
    );
    assert_eq!(simple(&mut s, READ), ROWS);

    // 区間の先頭の DDL は区間の Tx を開かず自動コミットで残る（従来の挙動）。切り替えは失敗で戻る。
    let alone = "CREATE TABLE n2 (id BIGINT PRIMARY KEY)";
    assert_eq!(
        section(&mut s, &[alone, "SET ROLE low", READ]),
        ["C:CREATE TABLE", "C:SET", "E:42501", "Z:I"]
    );
    assert_eq!(simple(&mut s, READ), ROWS);
    assert_eq!(simple(&mut s, alone), ["E:42P07", "Z:I"]);

    assert_eq!(
        simple(&mut s, &format!("{create}; SET ROLE low")),
        ["C:CREATE TABLE", "C:SET", "Z:I"]
    );
    assert_eq!(simple(&mut s, READ), ["E:42501", "Z:I"]);
}

/// DDL より前に Bind した `SET ROLE`・`RESET ROLE` の portal は、実行時点の Tx の見え方で受理する。DDL より前に Bind した
/// 読み取りの portal は、切り替えた後に行を返さない。
#[test]
fn portals_bound_before_ddl_follow_the_current_transaction() {
    let srv = serve("sql4354-portal");
    let mut s = login(&srv);
    assert_eq!(simple(&mut s, "BEGIN"), ["C:BEGIN", "Z:T"]);
    bind_portal(&mut s, "set", "SET ROLE low");
    bind_portal(&mut s, "reset", "RESET ROLE");
    bind_portal(&mut s, "read", READ);
    assert_eq!(
        simple(&mut s, "CREATE TABLE n1 (id BIGINT PRIMARY KEY)"),
        ["C:CREATE TABLE", "Z:T"]
    );
    assert_eq!(execute_portal(&mut s, "set"), ["C:SET", "Z:T"]);
    assert_eq!(execute_portal(&mut s, "reset"), ["C:RESET", "Z:T"]);
    assert_eq!(simple(&mut s, READ), ["D:1", "D:2", "C:SELECT 2", "Z:T"]);
    assert_eq!(simple(&mut s, "SET ROLE low"), ["C:SET", "Z:T"]);
    assert_eq!(execute_portal(&mut s, "read"), ["E:42501", "Z:E"]);
    assert_eq!(simple(&mut s, "ROLLBACK"), ["C:ROLLBACK", "Z:I"]);
    assert_eq!(simple(&mut s, READ), ROWS);
}

/// 別の接続が現在ロールを削除すると、切り替え中の接続は簡易・拡張クエリとも `42501` になる。`RESET ROLE` で戻る。
#[test]
fn a_role_dropped_by_another_connection_is_refused_until_reset() {
    let srv = serve("sql4354-dropped");
    let mut admin = login(&srv);
    for sql in ["CREATE ROLE gone", "GRANT gone TO alice"] {
        let got = simple(&mut admin, sql);
        assert!(!got.iter().any(|l| l.starts_with("E:")), "{sql}: {got:?}");
    }
    assert_eq!(
        simple(&mut admin, "GRANT SELECT ON secret TO PUBLIC"),
        ["C:GRANT", "Z:I"]
    );
    let mut s = login(&srv);
    assert_eq!(simple(&mut s, "SET ROLE gone"), ["C:SET", "Z:I"]);
    assert_eq!(simple(&mut s, READ), ROWS);
    send_length_prefixed_message(&mut s, b'P', &parse_body("r", READ, 0));
    assert_eq!(sync(&mut s), ["Z:I"]);

    assert_eq!(simple(&mut s, "BEGIN"), ["C:BEGIN", "Z:T"]);
    bind_portal(&mut s, "d", READ);

    assert_eq!(simple(&mut admin, "DROP ROLE gone"), ["C:DROP ROLE", "Z:I"]);

    // portal の Describe も、Bind で決めた列を返さない。
    let mut describe = vec![b'P'];
    describe.extend_from_slice(b"d\0");
    send_length_prefixed_message(&mut s, b'D', &describe);
    assert_eq!(sync(&mut s), ["E:42501", "Z:E"]);
    assert_eq!(simple(&mut s, "ROLLBACK"), ["C:ROLLBACK", "Z:I"]);

    let denied = ["E:42501", "Z:I"];
    assert_eq!(simple(&mut s, READ), denied);
    assert_eq!(section(&mut s, &[READ]), denied);
    // 解析に失敗する文も同じ応答（列の有無を返さない）。
    assert_eq!(simple(&mut s, "SELECT nope FROM secret"), denied);
    assert_eq!(section(&mut s, &["SELECT nope FROM secret"]), denied);
    send_length_prefixed_message(&mut s, b'B', &bind_body("", "r"));
    send_length_prefixed_message(&mut s, b'E', &execute_body("", 0));
    assert_eq!(sync(&mut s), denied);
    assert_eq!(simple(&mut s, "COPY secret TO STDOUT"), denied);
    assert_eq!(simple(&mut s, "BEGIN"), ["C:BEGIN", "Z:T"]);
    assert_eq!(simple(&mut s, READ), ["E:42501", "Z:E"]);
    assert_eq!(simple(&mut s, "ROLLBACK"), ["C:ROLLBACK", "Z:I"]);
    assert_eq!(simple(&mut s, "RESET ROLE"), ["C:RESET", "Z:I"]);
    assert_eq!(simple(&mut s, READ), ROWS);
}

/// 中断した portal の残りの行も、現在ロールが削除された後は返さない（PostgreSQL は返す。狭い側の差）。`DISCARD ALL` は
/// 簡易・拡張クエリとも通って現在ロールを戻し、Tx の中では `25001`。
#[test]
fn suspended_portals_are_refused_and_discard_all_recovers_the_connection() {
    let srv = serve("sql4354-suspended");
    let mut admin = login(&srv);
    for sql in [
        "CREATE ROLE gone",
        "GRANT gone TO alice",
        "GRANT SELECT ON secret TO PUBLIC",
    ] {
        let got = simple(&mut admin, sql);
        assert!(!got.iter().any(|l| l.starts_with("E:")), "{sql}: {got:?}");
    }
    let mut s = login(&srv);
    assert_eq!(simple(&mut s, "SET ROLE gone"), ["C:SET", "Z:I"]);
    assert_eq!(simple(&mut s, "BEGIN"), ["C:BEGIN", "Z:T"]);
    bind_portal(&mut s, "p", READ);
    send_length_prefixed_message(&mut s, b'E', &execute_body("p", 1));
    assert_eq!(sync(&mut s), ["D:1", "suspended", "Z:T"]);

    assert_eq!(simple(&mut admin, "DROP ROLE gone"), ["C:DROP ROLE", "Z:I"]);
    assert_eq!(execute_portal(&mut s, "p"), ["E:42501", "Z:E"]);
    assert_eq!(simple(&mut s, "ROLLBACK"), ["C:ROLLBACK", "Z:I"]);

    assert_eq!(simple(&mut s, "BEGIN"), ["C:BEGIN", "Z:T"]);
    assert_eq!(simple(&mut s, "DISCARD ALL"), ["E:25001", "Z:E"]);
    assert_eq!(simple(&mut s, "ROLLBACK"), ["C:ROLLBACK", "Z:I"]);
    assert_eq!(simple(&mut s, READ), ["E:42501", "Z:I"]);
    assert_eq!(simple(&mut s, "DISCARD ALL"), ["C:DISCARD ALL", "Z:I"]);
    assert_eq!(simple(&mut s, READ), ROWS);

    // 拡張クエリでも同じ（削除されたロールへは切り替え直せないので、別のロールで作り直す）。
    for sql in ["CREATE ROLE gone", "GRANT gone TO alice"] {
        let got = simple(&mut admin, sql);
        assert!(!got.iter().any(|l| l.starts_with("E:")), "{sql}: {got:?}");
    }
    assert_eq!(simple(&mut s, "SET ROLE gone"), ["C:SET", "Z:I"]);
    assert_eq!(simple(&mut admin, "DROP ROLE gone"), ["C:DROP ROLE", "Z:I"]);
    assert_eq!(section(&mut s, &["DISCARD ALL"]), ["C:DISCARD ALL", "Z:I"]);
    assert_eq!(simple(&mut s, READ), ROWS);
}
