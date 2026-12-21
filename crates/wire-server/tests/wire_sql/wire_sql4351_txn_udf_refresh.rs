//! 明示 Tx の中の UDF レジストリの再ロードが Tx 対応の refresh に従うことを、生バイトのクライアント越しに
//! 固定する（SQL-66・SQL-80 のポインタ、Issue #4351。設計記録: `docs/design/explicit-transaction.md`
//! 「#4351 の実装記録」）。
//!
//! 他セッションの関数 DDL が Tx の途中で commit されても、Tx で削除した関数が復活しないこと、
//! `COMMIT`・`ROLLBACK` の後に確定済みカタログへ戻ること、未確定の関数が他テナント・他セッションから
//! 見えないことを確かめる。writer を取る前に表を読まない順序で組み、ブロック待ちを作らない。

use crate::common;
use crate::temp_db;

use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::storage::Storage;

use common::*;

const CALL_F: &str = "SELECT f(1)";
const CALL_G: &str = "SELECT g(1)";
const CALL_H: &str = "SELECT h(1)";
const CALL_U: &str = "SELECT u(1)";

#[derive(Debug, PartialEq, Clone, Default)]
struct Resp {
    tags: Vec<String>,
    rows: Vec<String>,
    err: Option<String>,
    status: u8,
}

fn serve(label: &str) -> (SocketAddr, temp_db::CleanupGuard) {
    let path = temp_db::unique_db_path(label);
    let guard = temp_db::CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    let core = Arc::new(EngineCore::from_storage(
        storage,
        Box::new(CpuScalarProvider),
    ));
    let users_path = write_user_store_file(&[
        ("alice", "tenant-a", "pw-alice"),
        ("alice2", "tenant-a", "pw-alice2"),
        ("bob", "tenant-b", "pw-bob"),
        ("carol", "tenant-c", "pw-carol"),
    ]);
    let addr =
        spawn_server_with_engine_ddl_users(&users_path, core, &["alice", "alice2", "bob", "carol"]);
    (addr, guard)
}

fn connect(addr: SocketAddr, user: &str) -> TcpStream {
    authenticate_to_ready_for_query(addr, user, &format!("pw-{user}"))
}

fn error_code(body: &[u8]) -> String {
    let mut rest = body;
    while let Some((&kind, tail)) = rest.split_first() {
        if kind == 0 {
            break;
        }
        let end = tail.iter().position(|b| *b == 0).expect("terminated field");
        if kind == b'C' {
            return String::from_utf8_lossy(&tail[..end]).to_string();
        }
        rest = &tail[end + 1..];
    }
    String::new()
}

fn data_row(body: &[u8]) -> String {
    let n = i16::from_be_bytes([body[0], body[1]]) as usize;
    let mut pos = 2;
    let mut cells = Vec::new();
    for _ in 0..n {
        let len = i32::from_be_bytes(body[pos..pos + 4].try_into().expect("len"));
        pos += 4;
        if len < 0 {
            cells.push("NULL".to_string());
        } else {
            let l = len as usize;
            cells.push(String::from_utf8_lossy(&body[pos..pos + l]).to_string());
            pos += l;
        }
    }
    cells.join("|")
}

fn read_resp(s: &mut TcpStream) -> Resp {
    let mut r = Resp::default();
    loop {
        let (kind, body) = read_message(s);
        match kind {
            b'C' => r
                .tags
                .push(String::from_utf8_lossy(&body[..body.len() - 1]).to_string()),
            b'E' => {
                r.err.get_or_insert_with(|| error_code(&body));
            }
            b'D' => r.rows.push(data_row(&body)),
            b'Z' => {
                r.status = *body.last().expect("status");
                return r;
            }
            _ => {}
        }
    }
}

/// 簡易クエリ。
fn q(s: &mut TcpStream, sql: &str) -> Resp {
    send_simple_query(s, sql);
    read_resp(s)
}

/// 拡張クエリ（Parse・Bind・Execute・Sync）。
fn ext(s: &mut TcpStream, sql: &str) -> Resp {
    send_length_prefixed_message(s, b'P', &parse_body("", sql, 0));
    send_length_prefixed_message(s, b'B', &bind_body("", ""));
    send_length_prefixed_message(s, b'E', &execute_body("", 0));
    send_length_prefixed_message(s, b'S', b"");
    read_resp(s)
}

fn ok(s: &mut TcpStream, sql: &str) {
    let r = q(s, sql);
    assert_eq!(r.err, None, "{sql}");
}

/// 呼べる（`None`）か、SQLSTATE で失敗するか。失敗は SAVEPOINT で挟み Tx を保つ。
fn probe(s: &mut TcpStream, sql: &str, in_tx: bool) -> Option<String> {
    if in_tx {
        ok(s, "SAVEPOINT p");
    }
    let r = q(s, sql);
    if in_tx {
        if r.err.is_some() {
            ok(s, "ROLLBACK TO p");
        }
        ok(s, "RELEASE p");
    }
    r.err
}

fn setup(addr: SocketAddr) {
    let mut a = connect(addr, "alice");
    ok(&mut a, "CREATE TABLE t (id BIGINT PRIMARY KEY)");
    ok(&mut a, "INSERT INTO t (id) VALUES (1)");
    ok(&mut a, "CREATE FUNCTION f(x) AS x + 1");
    ok(&mut a, "CREATE FUNCTION h(x) AS x + 3");
}

/// 他セッションの commit が Tx の途中に入っても、削除した関数は復活せず、確定した関数は見える。
#[test]
fn concurrent_commit_does_not_resurrect_dropped_function() {
    let (addr, _g) = serve("wire-4351-a");
    setup(addr);
    let mut a = connect(addr, "alice");
    let mut b = connect(addr, "alice2");
    ok(&mut a, "BEGIN");
    ok(&mut b, "CREATE FUNCTION g(x) AS x + 2");
    ok(&mut b, "DROP FUNCTION h");
    ok(&mut a, "DROP FUNCTION f");
    for _ in 0..2 {
        assert_eq!(probe(&mut a, CALL_F, true).as_deref(), Some("42883"));
        assert_eq!(probe(&mut a, CALL_G, true), None);
        assert_eq!(probe(&mut a, CALL_H, true).as_deref(), Some("42883"));
    }
    ok(&mut a, "COMMIT");
    for c in [&mut a, &mut b] {
        assert_eq!(probe(c, CALL_F, false).as_deref(), Some("42883"));
        assert_eq!(probe(c, CALL_G, false), None);
    }
}

/// 同じ Query の中で DROP の後に呼んでも復活しない（複数文）。
#[test]
fn multi_statement_query_sees_own_drop() {
    let (addr, _g) = serve("wire-4351-multi");
    setup(addr);
    let mut a = connect(addr, "alice");
    ok(&mut a, "BEGIN");
    let r = q(&mut a, &format!("DROP FUNCTION f; {CALL_F}"));
    assert_eq!(r.err.as_deref(), Some("42883"));
    assert_eq!(r.status, b'E');
    ok(&mut a, "ROLLBACK");
    assert_eq!(probe(&mut a, CALL_F, false), None);
}

/// 拡張クエリ: Parse の後に他セッションが commit しても、Execute 後の呼び出しで復活しない。
#[test]
fn extended_query_does_not_resurrect_dropped_function() {
    let (addr, _g) = serve("wire-4351-ext");
    setup(addr);
    let mut a = connect(addr, "alice");
    let mut b = connect(addr, "alice2");
    ok(&mut a, "BEGIN");
    send_length_prefixed_message(&mut a, b'P', &parse_body("d", "DROP FUNCTION f", 0));
    send_length_prefixed_message(&mut a, b'S', b"");
    assert_eq!(read_resp(&mut a).err, None);
    ok(&mut b, "CREATE FUNCTION g(x) AS x + 2");
    send_length_prefixed_message(&mut a, b'B', &bind_body("", "d"));
    send_length_prefixed_message(&mut a, b'E', &execute_body("", 0));
    send_length_prefixed_message(&mut a, b'S', b"");
    let r = read_resp(&mut a);
    assert_eq!(r.err, None);
    assert_eq!(r.tags, vec!["DROP FUNCTION"]);
    assert_eq!(probe(&mut a, CALL_F, true).as_deref(), Some("42883"));
    assert_eq!(probe(&mut a, CALL_G, true), None);
    // 拡張クエリの呼び出しも簡易クエリと一致する。
    let simple = q(&mut a, CALL_G);
    let extended = ext(&mut a, CALL_G);
    assert_eq!(simple.rows, extended.rows);
    assert_eq!(extended.err, None);
    ok(&mut a, "SAVEPOINT e");
    let r = ext(&mut a, CALL_F);
    assert_eq!(r.err.as_deref(), Some("42883"));
    ok(&mut a, "ROLLBACK TO e");
    ok(&mut a, "ROLLBACK");
}

/// ROLLBACK で確定済みカタログへ戻り、COMMIT は他セッションの次の Query に反映される。
#[test]
fn tx_end_returns_to_committed_catalog() {
    let (addr, _g) = serve("wire-4351-end");
    setup(addr);
    let mut a = connect(addr, "alice");
    let mut b = connect(addr, "alice2");
    ok(&mut a, "BEGIN");
    ok(&mut a, "CREATE FUNCTION k(x) AS x + 9");
    ok(&mut a, "DROP FUNCTION f");
    assert_eq!(probe(&mut b, CALL_F, false), None);
    assert_eq!(
        probe(&mut b, "SELECT k(1)", false).as_deref(),
        Some("42883")
    );
    ok(&mut a, "ROLLBACK");
    assert_eq!(probe(&mut a, CALL_F, false), None);
    assert_eq!(
        probe(&mut a, "SELECT k(1)", false).as_deref(),
        Some("42883")
    );

    ok(&mut a, "BEGIN");
    ok(&mut a, "SAVEPOINT s");
    ok(&mut a, "DROP FUNCTION f");
    assert_eq!(probe(&mut a, CALL_F, true).as_deref(), Some("42883"));
    ok(&mut a, "ROLLBACK TO s");
    assert_eq!(probe(&mut a, CALL_F, true), None);
    ok(&mut a, "DROP FUNCTION f");
    ok(&mut a, "COMMIT");
    assert_eq!(probe(&mut b, CALL_F, false).as_deref(), Some("42883"));
}

/// 3 テナント: 未確定の関数は他テナント・他セッションから見えず、alice の応答は他テナントの有無で変わらない。
#[test]
fn uncommitted_functions_are_invisible_and_responses_do_not_depend_on_other_tenants() {
    let mut worlds = Vec::new();
    for (label, others) in [("wire-4351-w1", true), ("wire-4351-w2", false)] {
        let (addr, _g) = serve(label);
        setup(addr);
        let mut bob = connect(addr, "bob");
        let mut carol = connect(addr, "carol");
        if others {
            for c in [&mut bob, &mut carol] {
                ok(c, "CREATE FUNCTION f(x) AS x + 100");
                ok(c, "CREATE FUNCTION u(x) AS x + 200");
            }
        }
        let mut a = connect(addr, "alice");
        let mut a2 = connect(addr, "alice2");
        let mut trace = Vec::new();
        trace.push(q(&mut a, "BEGIN"));
        trace.push(q(&mut a, "CREATE FUNCTION u(x) AS x + 7"));
        trace.push(q(&mut a, "DROP FUNCTION f"));
        trace.push(q(&mut a, "SAVEPOINT p"));
        trace.push(q(&mut a, CALL_F));
        trace.push(q(&mut a, "ROLLBACK TO p"));
        trace.push(q(&mut a, CALL_U));
        // 他セッション・他テナントから未確定の u は見えない（自分の u か 42883）。
        let a2_u = q(&mut a2, CALL_U);
        assert_eq!(a2_u.err.as_deref(), Some("42883"));
        assert_eq!(probe(&mut a2, CALL_F, false), None);
        for c in [&mut bob, &mut carol] {
            let r = q(c, CALL_U);
            if others {
                assert_eq!(r.rows, vec!["201"]);
            } else {
                assert_eq!(r.err.as_deref(), Some("42883"));
            }
        }
        trace.push(q(&mut a, "ROLLBACK"));
        worlds.push(trace);
    }
    assert_eq!(worlds[0], worlds[1]);
    assert_eq!(worlds[0][4].err.as_deref(), Some("42883"));
    assert_eq!(worlds[0][6].rows, vec!["8"]);
}
