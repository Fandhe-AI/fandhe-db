//! 一意キー索引の大きい作り直しを、生バイトのクライアント越しに固定する（TABLE-16・WIRE-11 のポインタ、
//! Issue #4661。設計記録: `docs/design/unique-index-split-rebuild.md`）。
//!
//! 1,024 行を超える表に一意キーを足し、次の書き込みで作り直しを起こす。ドライバの自動コミットの書き込み（Sync 区間の
//! 最初の文）は失敗を見せず、やり直せない形は `54000` を 1 回だけ返して次は通ることを、応答の列で確かめる。

use crate::common;
use crate::temp_db;

use std::net::TcpStream;
use std::sync::Arc;

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::storage::Storage;

use common::*;

const INSERT: &str = "INSERT INTO t (id, n) VALUES (9001, 9001)";
const OTHER: &str = "INSERT INTO other (id) VALUES (1)";

fn start() -> (TcpStream, temp_db::CleanupGuard) {
    let path = temp_db::unique_db_path("table16-rebuild-section");
    let guard = temp_db::CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    let core = Arc::new(EngineCore::from_storage(
        storage,
        Box::new(CpuScalarProvider),
    ));
    let users = write_user_store_file(&[("alice", "tenant-a", "correct-horse")]);
    let addr = spawn_server_with_engine_ddl_users(&users, core, &["alice"]);
    (
        authenticate_to_ready_for_query(addr, "alice", "correct-horse"),
        guard,
    )
}

/// `ReadyForQuery` までの応答を、タグ・SQLSTATE・状態だけの列にする。`CopyInResponse` には 1 行を送って終える。
fn cycle(s: &mut TcpStream, resync: bool) -> Vec<String> {
    let mut out = Vec::new();
    let mut copied = false;
    loop {
        let (kind, body) = read_message(s);
        match kind {
            b'C' => {
                out.push(String::from_utf8_lossy(&body[..body.len() - 1]).to_string());
            }
            b'E' => {
                let code = body
                    .split(|b| *b == 0)
                    .find_map(|f| f.strip_prefix(b"C"))
                    .expect("sqlstate");
                out.push(String::from_utf8_lossy(code).to_string());
            }
            b'G' => {
                copied = true;
                send_length_prefixed_message(s, b'd', b"9001\t9001\n");
                send_length_prefixed_message(s, b'c', b"");
                if resync {
                    send_length_prefixed_message(s, b'S', b"");
                }
            }
            b'Z' => {
                out.push(char::from(body[0]).to_string());
                return out;
            }
            b'1' | b'2' | b'n' | b'T' | b'D' => {}
            other => panic!("unexpected message {} (copied: {copied})", other as char),
        }
    }
}

fn simple(s: &mut TcpStream, sql: &str) -> Vec<String> {
    send_simple_query(s, sql);
    cycle(s, false)
}

/// 文ごとに Parse／Bind／Execute を送り、最後に Sync を 1 回送る。
fn extended(s: &mut TcpStream, sqls: &[&str]) -> Vec<String> {
    for sql in sqls {
        send_length_prefixed_message(s, b'P', &parse_body("", sql, 0));
        send_length_prefixed_message(s, b'B', &bind_body("", ""));
        send_length_prefixed_message(s, b'E', &execute_body("", 0));
    }
    send_length_prefixed_message(s, b'S', b"");
    // copy-in の間に届いた Sync は読み捨てられるので、終えた後にもう一度送る。
    cycle(s, true)
}

/// 1,500 行の表に一意キーを足した直後の状態を作る。
fn invalidated(s: &mut TcpStream) {
    for sql in ["DROP TABLE IF EXISTS t", "DROP TABLE IF EXISTS other"] {
        simple(s, sql);
    }
    for sql in [
        "CREATE TABLE t (id INTEGER PRIMARY KEY, n INTEGER)",
        "CREATE TABLE other (id INTEGER PRIMARY KEY)",
    ] {
        assert_eq!(simple(s, sql), ["CREATE TABLE", "I"], "{sql}");
    }
    for chunk in 0..3 {
        let rows: Vec<String> = (1..=500)
            .map(|i| chunk * 500 + i)
            .map(|i| format!("({i}, {i})"))
            .collect();
        let sql = format!("INSERT INTO t (id, n) VALUES {}", rows.join(", "));
        assert_eq!(simple(s, &sql), ["INSERT 0 500", "I"]);
    }
    let add = "ALTER TABLE t ADD CONSTRAINT t_n UNIQUE (n)";
    assert_eq!(simple(s, add), ["ALTER TABLE", "I"]);
}

/// 自動コミットの 1 文は失敗を見せず、開き直した区間 Tx の後始末（確定・次の文・`ROLLBACK`）も変わらない。
#[test]
fn the_first_statement_of_a_section_is_retried_after_the_rebuild() {
    let (mut s, _guard) = start();
    invalidated(&mut s);
    assert_eq!(extended(&mut s, &[INSERT]), ["INSERT 0 1", "I"]);
    let duplicate = "INSERT INTO t (id, n) VALUES (9002, 7)";
    assert_eq!(extended(&mut s, &[duplicate]), ["23505", "I"]);

    // やり直した文と後の文は同じ区間 Tx にあり、後の文の失敗と `ROLLBACK` で一緒に取り消される。
    for (last, answer) in [(duplicate, "23505"), ("ROLLBACK", "ROLLBACK")] {
        invalidated(&mut s);
        let got = extended(&mut s, &[INSERT, last]);
        assert_eq!(got, ["INSERT 0 1", answer, "I"], "{last}");
        assert_eq!(simple(&mut s, INSERT), ["INSERT 0 1", "I"], "{last}");
    }
}

/// 前の文がある暗黙 Tx は、前の文だけが消えないようにやり直さない。`54000` を 1 回返し、同じ送り直しで通る。
#[test]
fn later_statements_of_an_implicit_transaction_fail_once() {
    let (mut s, _guard) = start();
    invalidated(&mut s);
    let section = [OTHER, INSERT];
    assert_eq!(extended(&mut s, &section), ["INSERT 0 1", "54000", "I"]);
    let done = ["INSERT 0 1", "INSERT 0 1", "I"];
    assert_eq!(extended(&mut s, &section), done);

    invalidated(&mut s);
    let message = format!("{OTHER}; {INSERT}");
    assert_eq!(simple(&mut s, &message), ["INSERT 0 1", "54000", "I"]);
    assert_eq!(simple(&mut s, &message), done);

    invalidated(&mut s);
    let copy = [OTHER, "COPY t (id, n) FROM STDIN"];
    assert_eq!(extended(&mut s, &copy), ["INSERT 0 1", "54000", "I"]);
    assert_eq!(extended(&mut s, &copy), ["INSERT 0 1", "COPY 1", "I"]);
}
