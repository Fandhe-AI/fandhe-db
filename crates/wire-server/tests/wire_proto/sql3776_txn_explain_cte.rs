//! DDL を積んだトランザクションでの具体化 CTE・再帰 CTE・CTE を入力にする JOIN の読み取りと `EXPLAIN [ANALYZE]`
//! （SQL-75・SQL-80・WIRE-17 のポインタ、Issue #3776。設計記録: `docs/design/explicit-transaction.md`「#3776 の実装記録」）を、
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
    let path = temp_db::unique_db_path("sql3776-txn-explain-cte-wire");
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
        "INSERT INTO t (id, n, body) VALUES (1, 10, 'a'), (2, 20, 'b'), (3, 30, 'c') USING OPERATION_ID 'w3776-1';",
        "INSERT 0 3",
        b'I',
    );
}

const RECURSIVE: &str =
    "WITH RECURSIVE r(x) AS (SELECT id FROM t UNION ALL SELECT x + 1 FROM r WHERE x < 5) SELECT x FROM r";
const MATERIALIZED: &str =
    "WITH c AS (SELECT id, extra FROM t ORDER BY id LIMIT 2) SELECT id, extra FROM c";
const JOINED: &str = "WITH c AS (SELECT id, extra FROM t) SELECT c.id FROM c JOIN t ON c.id = t.id";

#[test]
fn psql_style_cte_reads_and_explain_after_alter_table() {
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    setup(&mut stream);
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(
        &mut stream,
        "ALTER TABLE t ADD COLUMN extra TEXT;",
        "ALTER TABLE",
        b'T',
    );
    let (rows, tag) = query_lines(&mut stream, &format!("{MATERIALIZED};"));
    assert_eq!((rows.len(), tag.as_str()), (2, "SELECT 2"));
    let (rows, tag) = query_lines(&mut stream, &format!("{RECURSIVE};"));
    assert_eq!(rows.len(), 12, "{rows:?}");
    assert_eq!(tag, format!("SELECT {}", rows.len()));
    let (plan, tag) = query_lines(&mut stream, &format!("EXPLAIN {RECURSIVE};"));
    assert_eq!(tag, "EXPLAIN");
    assert!(plan.iter().any(|l| l == "cte_mode: recursive"), "{plan:?}");
    let (plan, _) = query_lines(&mut stream, &format!("EXPLAIN {JOINED};"));
    assert!(plan.iter().any(|l| l.contains("relation: 1")), "{plan:?}");
    let (plan, _) = query_lines(
        &mut stream,
        &format!("EXPLAIN (ANALYZE, TIMING OFF, SUMMARY OFF) {MATERIALIZED};"),
    );
    assert!(plan.iter().any(|l| l == "actual_rows: 2"), "{plan:?}");
    // Issue #4044: VERBOSE も受理し、同じ Tx で足した列を `output:` に出す。Tx は失敗しない。
    let (plan, tag) = query_lines(&mut stream, &format!("EXPLAIN (VERBOSE) {MATERIALIZED};"));
    assert_eq!(tag, "EXPLAIN");
    assert!(
        plan.iter()
            .any(|l| l.contains("output:") && l.contains("extra")),
        "{plan:?}"
    );
    expect_tag(&mut stream, "ROLLBACK;", "ROLLBACK", b'I');
    // ROLLBACK の後は列が無い。
    expect_error(&mut stream, &format!("{MATERIALIZED};"), "42703", b'I');
}

#[test]
fn implicit_transaction_multi_statement_message_reads_new_column() {
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    setup(&mut stream);
    // 暗黙 Tx（複数文の簡易クエリ）の中でも、DDL の後の CTE を読める。最後の文の結果が返る。
    send_simple_query(
        &mut stream,
        &format!("ALTER TABLE t ADD COLUMN extra TEXT; EXPLAIN {MATERIALIZED};"),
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
    let (rows, _) = query_lines(&mut stream, &format!("{MATERIALIZED};"));
    assert_eq!(rows.len(), 2);
}
