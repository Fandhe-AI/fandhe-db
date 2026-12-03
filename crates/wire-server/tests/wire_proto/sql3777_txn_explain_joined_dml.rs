//! DDL を積んだトランザクションでの `EXPLAIN [ANALYZE] UPDATE ... FROM`・`EXPLAIN [ANALYZE] DELETE ... USING`
//! （SQL-75・SQL-80・SQL-53・WIRE-17 のポインタ、Issue #3777。設計記録: `docs/design/explicit-transaction.md`「#3777 の実装記録」）を、
//! 生バイトの wire クライアント越しに検証する結合テスト。
//!
//! psql の `BEGIN; ALTER TABLE ...; EXPLAIN ...` の形（簡易クエリ）と、複数文メッセージの暗黙 Tx で、
//! QUERY PLAN の行・完了タグ・ErrorResponse の SQLSTATE を固定する。サーバーはポート 0・一意な一時ディレクトリで独立させる。

use crate::common;
use crate::temp_db;

use std::net::TcpStream;
use std::sync::Arc;

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::storage::Storage;

use common::*;

fn new_core() -> (Arc<EngineCore>, temp_db::CleanupGuard) {
    let path = temp_db::unique_db_path("sql3777-txn-explain-joined-wire");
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

fn connect(core: Arc<EngineCore>) -> TcpStream {
    let users_path = write_user_store_file(&[("alice", "tenant-a", "correct-horse")]);
    let addr = spawn_server_with_engine_ddl_users(&users_path, core, &["alice"]);
    authenticate_to_ready_for_query(addr, "alice", "correct-horse")
}

fn expect_tag(stream: &mut TcpStream, sql: &str, tag: &str, status: u8) {
    send_simple_query(stream, sql);
    assert_eq!(read_command_complete(stream), tag, "{sql}");
    assert_eq!(read_ready_for_query_status(stream), status, "{sql}");
}

fn expect_error(stream: &mut TcpStream, sql: &str, sqlstate: &str, status: u8) {
    send_simple_query(stream, sql);
    expect_error_response_with_sqlstate(stream, sqlstate);
    assert_eq!(read_ready_for_query_status(stream), status, "{sql}");
}

/// 1 文を流し、データ行（各行の最初の列）と完了タグを返す。
fn query_lines(stream: &mut TcpStream, sql: &str) -> (Vec<String>, String) {
    send_simple_query(stream, sql);
    let _ = read_row_description(stream);
    let mut lines = Vec::new();
    let mut tag = String::new();
    loop {
        let (kind, body) = read_message(stream);
        match kind {
            b'D' => {
                // DataRow: 列数 (i16) の後に、長さ (i32) と値の並び。最初の列だけを読む。
                let len = body
                    .get(2..6)
                    .map(|b| i32::from_be_bytes([b[0], b[1], b[2], b[3]]))
                    .unwrap_or(0);
                let end = 6usize.saturating_add(usize::try_from(len).unwrap_or(0));
                let text = body
                    .get(6..end)
                    .map(|b| String::from_utf8_lossy(b).into_owned())
                    .unwrap_or_default();
                lines.push(text);
            }
            b'C' => {
                let end = body.iter().position(|b| *b == 0).unwrap_or(body.len());
                tag = String::from_utf8_lossy(&body[..end]).into_owned();
            }
            b'Z' => return (lines, tag),
            other => panic!("unexpected message {other}"),
        }
    }
}

fn setup(stream: &mut TcpStream) {
    expect_tag(
        stream,
        "CREATE TABLE t (id BIGINT PRIMARY KEY, n INTEGER, body TEXT);",
        "CREATE TABLE",
        b'I',
    );
    expect_tag(
        stream,
        "INSERT INTO t (id, n, body) VALUES (1, 10, 'a'), (2, 20, 'b'), (3, 30, 'c') USING OPERATION_ID 'w3777-1';",
        "INSERT 0 3",
        b'I',
    );
}

const UPD: &str = "UPDATE t SET body = u.body FROM u WHERE t.id = u.id";
const DEL: &str = "DELETE FROM t USING u WHERE t.id = u.id";

fn setup_u(stream: &mut TcpStream) {
    expect_tag(
        stream,
        "CREATE TABLE u (id BIGINT PRIMARY KEY, body TEXT);",
        "CREATE TABLE",
        b'I',
    );
    expect_tag(
        stream,
        "INSERT INTO u (id, body) VALUES (1, 'x'), (2, 'y') USING OPERATION_ID 'w3777-u';",
        "INSERT 0 2",
        b'I',
    );
}

// tracked: #3694
#[test]
fn psql_style_explain_joined_dml_after_alter_table() {
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    setup(&mut stream);
    setup_u(&mut stream);
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(
        &mut stream,
        "ALTER TABLE t ADD COLUMN extra TEXT;",
        "ALTER TABLE",
        b'T',
    );
    let (plan, tag) = query_lines(&mut stream, &format!("EXPLAIN {UPD};"));
    assert_eq!(tag, "EXPLAIN");
    assert!(plan.iter().any(|l| l == "-> join"), "{plan:?}");
    let (plan, _) = query_lines(
        &mut stream,
        &format!("EXPLAIN (ANALYZE, TIMING OFF, SUMMARY OFF) {DEL} RETURNING t.id;"),
    );
    assert!(plan.iter().any(|l| l == "actual_rows: 2"), "{plan:?}");
    // VERBOSE の結合形は未結線で、固定文言の 0A000 のまま Tx を Failed にする。
    expect_error(
        &mut stream,
        &format!("EXPLAIN (VERBOSE) {DEL};"),
        "0A000",
        b'E',
    );
    expect_tag(&mut stream, "ROLLBACK;", "ROLLBACK", b'I');
    // ANALYZE の DELETE は ROLLBACK で巻き戻り、3 行とも残る。
    let (rows, _) = query_lines(&mut stream, "SELECT id FROM t;");
    assert_eq!(rows.len(), 3, "{rows:?}");
}

#[test]
fn implicit_transaction_multi_statement_message_plans_joined_dml() {
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    setup(&mut stream);
    setup_u(&mut stream);
    send_simple_query(
        &mut stream,
        &format!("ALTER TABLE t ADD COLUMN extra TEXT; EXPLAIN {UPD};"),
    );
    assert_eq!(read_command_complete(&mut stream), "ALTER TABLE");
    let _ = read_row_description(&mut stream);
    loop {
        let (kind, _) = read_message(&mut stream);
        if kind == b'Z' {
            break;
        }
    }
    // 暗黙 Tx は COMMIT されている。
    let (rows, _) = query_lines(&mut stream, "SELECT id, extra FROM t;");
    assert_eq!(rows.len(), 3);
}
