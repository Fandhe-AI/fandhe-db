//! `--ddl-allowed-users` のユーザーが `SET ROLE` した後、判定が切り替え先のロールに従うことの実接続の検証
//! （SQL-39・SQL-40・SQL-23・WIRE-11・WIRE-17 のポインタ。Issue #4676。設計記録: `docs/design/role-privilege-model.md`
//! の「`SET ROLE` の間の運用者権限」節）。
//!
//! 文の種類の網羅は engine の `table_rls/sql4676_set_role_operator_privilege.rs` が受け持ち、ここは実接続でしか通らない
//! 経路（`COPY`・複数文の簡易クエリ・準備済み文の再実行・中断した portal・接続の再利用と別接続）を固定する。基準は、
//! 同じロールで直接ログインした接続の応答と、`postgres:17.11` の実測。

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
const READ: &str = "SELECT id FROM secret";
const DENIED: [&str; 2] = ["E:42501", "Z:I"];

struct Server {
    addr: SocketAddr,
    _guard: temp_db::CleanupGuard,
}

/// `alice` は `--ddl-allowed-users` に載る運用者、`low` は何の権限も無いロール（どちらもログインできる）。
fn serve() -> Server {
    let path = temp_db::unique_db_path("sql4676-set-role");
    let guard = temp_db::CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    let core = Arc::new(EngineCore::from_storage(
        storage,
        Box::new(CpuScalarProvider),
    ));
    let ctx = PolicyContext::with_visibilities(TENANT, [Visibility::Public, Visibility::Private])
        .expect("valid tenant");
    let mut op = SessionState::default();
    op.allow_ddl();
    // ロール ID は作成順（`alice` = 1）。
    for sql in ["CREATE ROLE alice LOGIN", "CREATE ROLE low LOGIN"] {
        core.execute_sql_in_session(&ctx, &mut op, sql).expect(sql);
    }
    op.bind_role_ids(1, 1);
    for sql in [
        "GRANT low TO alice",
        "CREATE TABLE secret (id BIGINT PRIMARY KEY)",
        "INSERT INTO secret (id) VALUES (1), (2)",
    ] {
        core.execute_sql_in_session(&ctx, &mut op, sql).expect(sql);
    }
    let users = write_user_store_file(&[("alice", TENANT, "pw-alice"), ("low", TENANT, "pw-low")]);
    let addr = spawn_server_with_engine_ddl_users(&users, core, &["alice"]);
    Server {
        addr,
        _guard: guard,
    }
}

fn login(srv: &Server, user: &str) -> TcpStream {
    authenticate_to_ready_for_query(srv.addr, user, &format!("pw-{user}"))
}

/// `ReadyForQuery` まで読み、`C:タグ`・`D:先頭セル`・`E:SQLSTATE`・`Z:状態` の列にする（他のメッセージは種別だけ）。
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
            b'G' | b'H' => out.push("copy".to_string()),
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

fn prepare(s: &mut TcpStream, name: &str, sql: &str) {
    send_length_prefixed_message(s, b'P', &parse_body(name, sql, 0));
    assert_eq!(sync(s), ["Z:I"], "{sql}");
}

/// 準備済み文を Bind し直して実行する。
fn execute(s: &mut TcpStream, name: &str) -> Vec<String> {
    send_length_prefixed_message(s, b'B', &bind_body("", name));
    send_length_prefixed_message(s, b'E', &execute_body("", 0));
    sync(s)
}

/// 無名の文で Parse から実行まで行う。
fn extended(s: &mut TcpStream, sql: &str) -> Vec<String> {
    send_length_prefixed_message(s, b'P', &parse_body("", sql, 0));
    execute(s, "")
}

/// 読み書き・`COPY`・`GRANT`・DDL が、簡易クエリ・拡張クエリとも `42501` になり、`low` の直接ログインと一致する。
/// `COPY` はデータの受け渡しを始める前に拒否する。`RESET ROLE` で戻る。
#[test]
fn statements_and_copy_are_denied_like_a_direct_login() {
    let srv = serve();
    let mut alice = login(&srv, "alice");
    let mut low = login(&srv, "low");
    assert_eq!(simple(&mut alice, "SET ROLE low"), ["C:SET", "Z:I"]);
    for sql in [
        READ,
        "INSERT INTO secret (id) VALUES (9)",
        "DELETE FROM secret WHERE id = 1",
        "TRUNCATE secret",
        "COPY secret TO STDOUT",
        "COPY secret (id) TO STDOUT",
        "COPY secret FROM STDIN",
        "GRANT SELECT ON secret TO low",
        "CREATE TABLE n1 (id BIGINT PRIMARY KEY)",
        "ALTER TABLE secret OWNER TO low",
        "CREATE ROLE nr",
    ] {
        assert_eq!(simple(&mut low, sql), DENIED, "direct {sql}");
        assert_eq!(simple(&mut alice, sql), DENIED, "simple {sql}");
        assert_eq!(extended(&mut low, sql), DENIED, "direct extended {sql}");
        assert_eq!(extended(&mut alice, sql), DENIED, "extended {sql}");
    }
    assert_eq!(simple(&mut alice, "RESET ROLE"), ["C:RESET", "Z:I"]);
    assert_eq!(
        simple(&mut alice, READ),
        ["D:1", "D:2", "C:SELECT 2", "Z:I"]
    );
    assert_eq!(
        simple(&mut alice, "COPY secret TO STDOUT"),
        ["copy", "C:COPY 2", "Z:I"]
    );
}

/// 1 通に並べた文。`SET ROLE` の後の文は切り替え先で判定し、失敗すると `SET ROLE` も取り消される（PostgreSQL 17 と同じ）。
#[test]
fn multi_statement_query_follows_the_switch() {
    let srv = serve();
    let mut s = login(&srv, "alice");
    assert_eq!(
        simple(&mut s, "SET ROLE low; SELECT id FROM secret"),
        ["C:SET", "E:42501", "Z:I"]
    );
    assert_eq!(simple(&mut s, READ).last().map(String::as_str), Some("Z:I"));
    assert_eq!(
        simple(&mut s, "SET ROLE low; RESET ROLE; SELECT id FROM secret"),
        ["C:SET", "C:RESET", "D:1", "D:2", "C:SELECT 2", "Z:I"]
    );
}

/// 運用者として準備した文を、切り替えた後に再実行すると `42501`。戻せばまた通る（作り直しは要らない）。
#[test]
fn prepared_statements_follow_the_switch() {
    let srv = serve();
    let mut s = login(&srv, "alice");
    prepare(&mut s, "r", READ);
    prepare(&mut s, "g", "GRANT SELECT ON secret TO low");
    prepare(&mut s, "d", "CREATE TABLE n1 (id BIGINT PRIMARY KEY)");
    prepare(&mut s, "c", "COPY secret TO STDOUT");
    simple(&mut s, "SET ROLE low");
    for name in ["r", "g", "d", "c"] {
        assert_eq!(execute(&mut s, name), DENIED, "{name}");
    }
    simple(&mut s, "RESET ROLE");
    for (name, tag) in [
        ("r", "C:SELECT 2"),
        ("g", "C:GRANT"),
        ("d", "C:CREATE TABLE"),
        ("c", "C:COPY 2"),
    ] {
        let got = execute(&mut s, name);
        assert!(got.iter().any(|l| l == tag), "{name}: {got:?}");
    }
}

/// 運用者として途中まで読んだ portal の続きも、切り替えた後は今のロールで判定して `42501` にする。PostgreSQL は開始時の判定の
/// まま続きを返すが、本 DB は `REVOKE` と同じく再送の前に毎回判定し直す（狭い側）。
// intentional: docs/design/role-privilege-model.md
// 根拠の節: 「`SET ROLE` の間の運用者権限」
#[test]
fn suspended_portal_is_rechecked_after_the_switch() {
    let srv = serve();
    let mut s = login(&srv, "alice");
    prepare(&mut s, "r", READ);
    for (switch, want) in [
        ("SELECT 1", &["D:2", "C:SELECT 1", "Z:T"][..]),
        ("SET ROLE low", &["E:42501", "Z:E"]),
    ] {
        assert_eq!(simple(&mut s, "BEGIN"), ["C:BEGIN", "Z:T"]);
        send_length_prefixed_message(&mut s, b'B', &bind_body("p", "r"));
        send_length_prefixed_message(&mut s, b'E', &execute_body("p", 1));
        assert_eq!(sync(&mut s), ["D:1", "suspended", "Z:T"]);
        simple(&mut s, switch);
        send_length_prefixed_message(&mut s, b'E', &execute_body("p", 0));
        assert_eq!(sync(&mut s), want, "{switch}");
        assert_eq!(simple(&mut s, "ROLLBACK"), ["C:ROLLBACK", "Z:I"]);
    }
    // `ROLLBACK` で元のロールに戻っている。
    assert_eq!(execute(&mut s, "r"), ["D:1", "D:2", "C:SELECT 2", "Z:I"]);
}

/// 接続を使い回す側（プール）が流す `DISCARD ALL` で元のロールと運用者の権限に戻る。ほかの接続・新しい接続には、
/// 切り替えが伝わらない。
#[test]
fn switch_stays_within_the_connection() {
    let srv = serve();
    let mut a = login(&srv, "alice");
    let mut b = login(&srv, "alice");
    simple(&mut a, "SET ROLE low");
    assert_eq!(simple(&mut a, READ), DENIED);
    for other in [&mut b, &mut login(&srv, "alice")] {
        assert_eq!(simple(other, READ), ["D:1", "D:2", "C:SELECT 2", "Z:I"]);
    }
    assert_eq!(simple(&mut a, "DISCARD ALL"), ["C:DISCARD ALL", "Z:I"]);
    assert_eq!(simple(&mut a, READ), ["D:1", "D:2", "C:SELECT 2", "Z:I"]);
    assert_eq!(
        simple(&mut a, "CREATE TABLE n1 (id BIGINT PRIMARY KEY)"),
        ["C:CREATE TABLE", "Z:I"]
    );
}
