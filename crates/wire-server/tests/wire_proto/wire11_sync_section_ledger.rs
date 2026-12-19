//! Sync 区間の暗黙 Tx と台帳（`USING OPERATION_ID`）の再送検査（WIRE-11・RECOVER-12・SQL-31 のポインタ、
//! Issue #4324、親 #3672）。
//!
//! commit 済みの区間の再送は台帳由来の `23505` で拒否され、区間内の重複・失敗は区間全体を rollback する。
//! 台帳由来と行制約由来の `23505` は `C` が同じなので `M` の固定文言で区別する。
//! kill 耐性は `scripts/crash_test_txn_kill_points.sh` の段 D と `wire_fault_injection_cli.rs`。

use crate::common;
use crate::temp_db;

use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::storage::Storage;

use common::*;

/// 台帳由来の重複（commit 済み再送）の固定文言。
const LEDGER_MESSAGE: &str = "operation_id already recorded with the same content";
/// 行制約由来の固定文言。
const ROW_CONSTRAINT_MESSAGE: &str = "unique constraint violation";

/// 区間 1 つ分の応答。`tags` は成功した `CommandComplete`、`error` は `(C, M)`。
struct Section {
    tags: Vec<String>,
    error: Option<(String, String)>,
    status: u8,
}

fn new_core() -> (Arc<EngineCore>, temp_db::CleanupGuard) {
    let path = temp_db::unique_db_path("wire11-sync-section-ledger");
    let guard = temp_db::CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    (
        Arc::new(EngineCore::from_storage(
            storage,
            Box::new(CpuScalarProvider),
        )),
        guard,
    )
}

/// `alice`（tenant-a・DDL 可）と `bob`（tenant-b）を受け付けるサーバーを起動する。
fn spawn(core: Arc<EngineCore>) -> SocketAddr {
    let users = write_user_store_file(&[
        ("alice", "tenant-a", "correct-horse"),
        ("bob", "tenant-b", "battery-staple"),
    ]);
    spawn_server_with_engine_ddl_users(&users, core, &["alice"])
}

fn connect(addr: SocketAddr) -> TcpStream {
    authenticate_to_ready_for_query(addr, "alice", "correct-horse")
}

fn simple_ok(stream: &mut TcpStream, sql: &str, tag: &str) {
    send_simple_query(stream, sql);
    assert_eq!(read_command_complete(stream), tag, "{sql}");
    assert_eq!(read_ready_for_query_status(stream), b'I', "{sql}");
}

fn setup(stream: &mut TcpStream) {
    simple_ok(
        stream,
        "CREATE TABLE sl_rows (id INTEGER PRIMARY KEY, v INTEGER)",
        "CREATE TABLE",
    );
}

fn ins(id: u32, op: &str) -> String {
    format!("INSERT INTO sl_rows (id, v) VALUES ({id}, 1) USING OPERATION_ID '{op}'")
}

/// 無名の文とポータルで Parse／Bind／Execute を送る（区間をまたいで名前が残らない）。
fn send_stmt(stream: &mut TcpStream, sql: &str) {
    send_length_prefixed_message(stream, b'P', &parse_body("", sql, 0));
    send_length_prefixed_message(stream, b'B', &bind_body("", ""));
    send_length_prefixed_message(stream, b'E', &execute_body("", 0));
}

fn fields(body: &[u8]) -> (String, String) {
    let (mut c, mut m) = (String::new(), String::new());
    let mut pos = 0usize;
    while let Some(&tag) = body.get(pos) {
        if tag == 0 {
            break;
        }
        let rest = body.get(pos + 1..).expect("field body");
        let end = rest.iter().position(|b| *b == 0).expect("terminator");
        let text = String::from_utf8_lossy(&rest[..end]).into_owned();
        match tag {
            b'C' => c = text,
            b'M' => m = text,
            _ => {}
        }
        pos += 1 + end + 1;
    }
    (c, m)
}

/// Sync まで読み切る（`1`・`2` は読み飛ばし、`C` と `E` を集める）。
fn read_section(stream: &mut TcpStream) -> Section {
    let mut out = Section {
        tags: Vec::new(),
        error: None,
        status: 0,
    };
    loop {
        let (kind, body) = read_message(stream);
        match kind {
            b'1' | b'2' => {}
            b'C' => out.tags.push(
                String::from_utf8_lossy(&body)
                    .trim_end_matches('\0')
                    .to_string(),
            ),
            b'E' => out.error = Some(fields(&body)),
            b'Z' => {
                out.status = body.last().copied().expect("status");
                return out;
            }
            other => panic!("unexpected message {}", other as char),
        }
    }
}

/// 区間（文の列 + Sync）を送って応答を読む。
fn run_section(stream: &mut TcpStream, sqls: &[String]) -> Section {
    for sql in sqls {
        send_stmt(stream, sql);
    }
    send_length_prefixed_message(stream, b'S', b"");
    read_section(stream)
}

fn assert_applied(s: &Section, n: usize) {
    assert_eq!(s.error, None);
    assert_eq!(s.tags, vec!["INSERT 0 1".to_string(); n]);
    assert_eq!(s.status, b'I');
}

fn assert_rejected(s: &Section, sqlstate: &str, message: &str) {
    let (c, m) = s.error.clone().expect("section must fail");
    assert_eq!((c.as_str(), m.as_str()), (sqlstate, message));
    assert_eq!(s.status, b'I', "implicit section ends Idle");
}

fn count_rows(stream: &mut TcpStream) -> usize {
    send_simple_query(stream, "SELECT id FROM sl_rows");
    let _ = read_row_description(stream);
    let mut n = 0;
    loop {
        let (kind, _) = read_message(stream);
        match kind {
            b'D' => n += 1,
            b'C' => {}
            b'Z' => return n,
            other => panic!("unexpected message {}", other as char),
        }
    }
}

/// commit 済みの区間の再送は先頭文が台帳由来の `23505` で拒否され、後続は無視され、行は増えない。
#[test]
fn resend_of_committed_sync_section_is_rejected_by_ledger() {
    let (core, _guard) = new_core();
    let mut s = connect(spawn(core));
    setup(&mut s);
    let section = [ins(1, "a"), ins(2, "b")];
    assert_applied(&run_section(&mut s, &section), 2);
    assert_eq!(count_rows(&mut s), 2);

    let again = run_section(&mut s, &section);
    assert!(again.tags.is_empty());
    assert_rejected(&again, "23505", LEDGER_MESSAGE);
    assert_eq!(count_rows(&mut s), 2, "no double apply");
}

/// 2 文目だけが記録済みでも区間全体が rollback され、新しい ID の 1 文目も残らない。
#[test]
fn ledger_hit_on_later_statement_rolls_back_whole_section() {
    let (core, _guard) = new_core();
    let mut s = connect(spawn(core));
    setup(&mut s);
    assert_applied(&run_section(&mut s, &[ins(1, "a")]), 1);

    let mixed = run_section(&mut s, &[ins(10, "n1"), ins(1, "a")]);
    assert_eq!(mixed.tags, vec!["INSERT 0 1".to_string()]);
    assert_rejected(&mixed, "23505", LEDGER_MESSAGE);
    assert_eq!(count_rows(&mut s), 1, "first statement was rolled back");

    assert_applied(&run_section(&mut s, &[ins(10, "n1")]), 1);
    assert_eq!(count_rows(&mut s), 2);
}

/// 区間内で同じ `operation_id` を 2 回使うと `25000` で区間全体が rollback され、台帳に残骸が残らない。
#[test]
fn duplicate_operation_id_inside_section_rolls_back_whole_section() {
    let (core, _guard) = new_core();
    let mut s = connect(spawn(core));
    setup(&mut s);
    let dup = run_section(&mut s, &[ins(20, "x"), ins(21, "x")]);
    assert_eq!(dup.tags, vec!["INSERT 0 1".to_string()]);
    let (c, _) = dup.error.clone().expect("must fail");
    assert_eq!(c, "25000");
    assert_eq!(dup.status, b'I');
    assert_eq!(count_rows(&mut s), 0);

    assert_applied(&run_section(&mut s, &[ins(20, "x"), ins(21, "y")]), 2);
    assert_eq!(count_rows(&mut s), 2);
}

/// 行制約の `23505` で失敗した区間の台帳は消え、値を直した同じ ID の再送は適用される。
#[test]
fn row_constraint_failure_leaves_no_ledger_entry() {
    let (core, _guard) = new_core();
    let mut s = connect(spawn(core));
    setup(&mut s);
    assert_applied(&run_section(&mut s, &[ins(1, "a")]), 1);

    let bad = run_section(&mut s, &[ins(30, "y"), ins(1, "z")]);
    assert_rejected(&bad, "23505", ROW_CONSTRAINT_MESSAGE);
    assert_eq!(count_rows(&mut s), 1);

    assert_applied(&run_section(&mut s, &[ins(30, "y"), ins(31, "z")]), 2);
    assert_eq!(count_rows(&mut s), 3);
}

/// Flush まで進めて Sync を送らず切断した区間は適用されず、再送は 1 回だけ適用される。
#[test]
fn disconnect_before_sync_leaves_no_ledger_entry() {
    let (core, _guard) = new_core();
    let addr = spawn(core);
    let mut s = connect(addr);
    setup(&mut s);
    {
        let mut c = connect(addr);
        send_stmt(&mut c, &ins(40, "d"));
        send_length_prefixed_message(&mut c, b'H', b"");
        expect(&mut c, b'1');
        expect(&mut c, b'2');
        expect(&mut c, b'C');
    }
    assert_eq!(count_rows(&mut s), 0);
    assert_applied(&run_section(&mut s, &[ins(40, "d")]), 1);
    let again = run_section(&mut s, &[ins(40, "d")]);
    assert_rejected(&again, "23505", LEDGER_MESSAGE);
    assert_eq!(count_rows(&mut s), 1);
}

fn expect(stream: &mut TcpStream, kind: u8) {
    let (got, body) = read_message(stream);
    assert_eq!(
        got as char,
        kind as char,
        "{}",
        String::from_utf8_lossy(&body)
    );
}

/// 記録済みの ID で内容の違う文を送ると区間全体が rollback される。
#[test]
fn same_operation_id_with_different_content_rolls_back_whole_section() {
    let (core, _guard) = new_core();
    let mut s = connect(spawn(core));
    setup(&mut s);
    assert_applied(&run_section(&mut s, &[ins(1, "a")]), 1);

    let diff = run_section(&mut s, &[ins(50, "n2"), ins(99, "a")]);
    assert_eq!(diff.tags, vec!["INSERT 0 1".to_string()]);
    let (c, _) = diff.error.clone().expect("must fail");
    assert_eq!(c, "22023");
    assert_eq!(diff.status, b'I');
    assert_eq!(count_rows(&mut s), 1);
}

/// 台帳はテナントごとで、同じ `operation_id` でも別テナントの区間は適用される。
#[test]
fn ledger_is_scoped_per_tenant() {
    let (core, _guard) = new_core();
    let addr = spawn(core);
    let mut a = connect(addr);
    setup(&mut a);
    assert_applied(&run_section(&mut a, &[ins(1, "shared")]), 1);

    let mut b = authenticate_to_ready_for_query(addr, "bob", "battery-staple");
    assert_applied(&run_section(&mut b, &[ins(1, "shared")]), 1);
    assert_rejected(
        &run_section(&mut b, &[ins(1, "shared")]),
        "23505",
        LEDGER_MESSAGE,
    );
}
