//! `nextval`／`currval`（TABLE-24・Issue #1690）の wire 越し検証（層 A。ポインタ:
//! `docs/spec/04-behavior/data-model.md` TABLE-24、`docs/spec/04-behavior/error-format.md` ERR-6）。
//!
//! 採番・台帳・ROLLBACK の意味論は `crates/engine/tests/table24_sequence_nextval.rs` が確定
//! オラクルとして検証済みのため、本ファイルは (1) 簡易クエリで `RETURNING` が払い出した値を
//! bigint（OID 20）の列として返し、接続（セッション）内で `currval` が直近値を返すこと
//! (2) 未呼び出しの `currval` が `55000`、上限到達が `2200H` の SQLSTATE で返ること
//! (3) 拡張クエリプロトコルの Execute でも同じ採番経路を通ること、を確認する。

use crate::common;

use crate::temp_db;

use std::net::TcpStream;
use std::sync::Arc;

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::mode::SessionState;
use engine::storage::Storage;

use common::*;

fn new_core() -> (Arc<EngineCore>, temp_db::CleanupGuard) {
    let path = temp_db::unique_db_path("wire-sequence-nextval");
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

/// 管理用セッションで DDL を実行する（wire 経由の DDL 権限とは独立）。
fn ddl(core: &EngineCore, sql: &str) {
    let mut session = SessionState::default();
    session.allow_ddl();
    let ctx = PolicyContext::new("tenant-a").expect("valid tenant id");
    core.execute_sql_in_session(&ctx, &mut session, sql)
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
}

fn setup() -> (Arc<EngineCore>, temp_db::CleanupGuard) {
    let (core, guard) = new_core();
    ddl(&core, "CREATE SEQUENCE s");
    ddl(&core, "CREATE SEQUENCE capped MAXVALUE 2");
    ddl(&core, "CREATE TABLE t (id BIGINT PRIMARY KEY, n BIGINT)");
    (core, guard)
}

fn connect(core: Arc<EngineCore>) -> TcpStream {
    let users_path = write_user_store_file(&[("alice", "tenant-a", "pw-alice")]);
    let addr = spawn_server_with_engine(&users_path, core);
    authenticate_to_ready_for_query(addr, "alice", "pw-alice")
}

/// 簡易クエリ: `INSERT ... RETURNING` は払い出した値を bigint 列として返し、同じ接続の
/// `currval` は直近の値を返す。
#[test]
fn simple_query_returning_reports_assigned_values_and_currval() {
    let (core, _guard) = setup();
    let mut stream = connect(Arc::clone(&core));

    send_simple_query(
        &mut stream,
        "INSERT INTO t (id, n) VALUES (1, nextval('s')), (2, nextval('s')) RETURNING n \
         USING OPERATION_ID 'wire-seq-1'",
    );
    let columns = read_row_description_with_oids(&mut stream);
    assert_eq!(columns, vec![("n".to_string(), 20)]);
    assert_eq!(read_data_row(&mut stream), vec![Some("1".to_string())]);
    assert_eq!(read_data_row(&mut stream), vec![Some("2".to_string())]);
    assert_eq!(read_command_complete(&mut stream), "INSERT 0 2");
    read_ready_for_query(&mut stream);

    send_simple_query(
        &mut stream,
        "INSERT INTO t (id, n) VALUES (3, currval('s')) RETURNING n USING OPERATION_ID 'wire-seq-2'",
    );
    let _ = read_row_description(&mut stream);
    assert_eq!(read_data_row(&mut stream), vec![Some("2".to_string())]);
    assert_eq!(read_command_complete(&mut stream), "INSERT 0 1");
    read_ready_for_query(&mut stream);
}

/// 未呼び出しの `currval` は `55000`、NO CYCLE の上限到達は `2200H`。
#[test]
fn error_sqlstates_for_currval_before_nextval_and_limit() {
    let (core, _guard) = setup();
    let mut stream = connect(Arc::clone(&core));

    send_simple_query(
        &mut stream,
        "INSERT INTO t (id, n) VALUES (1, currval('s')) USING OPERATION_ID 'wire-seq-3'",
    );
    expect_error_response_with_sqlstate(&mut stream, "55000");
    read_ready_for_query(&mut stream);

    for (id, op) in [(1, "wire-seq-4"), (2, "wire-seq-5")] {
        send_simple_query(
            &mut stream,
            &format!(
                "INSERT INTO t (id, n) VALUES ({id}, nextval('capped')) USING OPERATION_ID '{op}'"
            ),
        );
        assert_eq!(read_command_complete(&mut stream), "INSERT 0 1");
        read_ready_for_query(&mut stream);
    }
    send_simple_query(
        &mut stream,
        "INSERT INTO t (id, n) VALUES (3, nextval('capped')) USING OPERATION_ID 'wire-seq-6'",
    );
    expect_error_response_with_sqlstate(&mut stream, "2200H");
    read_ready_for_query(&mut stream);
}

/// 拡張クエリ: Parse／Bind／Execute でも同じ採番経路を通り、値が連続する。
#[test]
fn extended_protocol_execute_assigns_values() {
    let (core, _guard) = setup();
    let mut stream = connect(Arc::clone(&core));

    for (i, expected) in ["1", "2"].iter().enumerate() {
        let sql = format!(
            "INSERT INTO t (id, n) VALUES ({}, nextval('s')) RETURNING n \
             USING OPERATION_ID 'wire-seq-ext-{i}'",
            10 + i
        );
        send_length_prefixed_message(&mut stream, b'P', &parse_body("", &sql, 0));
        let (kind, _) = read_message(&mut stream);
        assert_eq!(kind, b'1', "expected ParseComplete");
        send_length_prefixed_message(&mut stream, b'B', &bind_body("", ""));
        let (kind, _) = read_message(&mut stream);
        assert_eq!(kind, b'2', "expected BindComplete");
        send_length_prefixed_message(&mut stream, b'E', &execute_body("", 0));
        let (kind, row) = read_message(&mut stream);
        assert_eq!(kind, b'D', "expected DataRow");
        let text = String::from_utf8_lossy(&row);
        assert!(
            text.ends_with(expected),
            "row {text:?} must end with {expected}"
        );
        let (kind, tag) = read_message(&mut stream);
        assert_eq!(kind, b'C');
        assert_eq!(String::from_utf8_lossy(&tag[..tag.len() - 1]), "INSERT 0 1");
        send_length_prefixed_message(&mut stream, b'S', b"");
        let (kind, _) = read_message(&mut stream);
        assert_eq!(kind, b'Z', "expected ReadyForQuery");
    }
}

/// `FROM` つき `SELECT`（Issue #4280）: 出力行ごと・左から右に払い出し、列は bigint（OID 20）と列型、
/// タグは `SELECT n`。明示 Tx の ROLLBACK 後も払い出した値は戻らない。
// tracked: #4587
#[test]
fn select_from_table_assigns_values_per_row() {
    let (core, _guard) = setup();
    ddl(
        &core,
        "INSERT INTO t (id, n) VALUES (1, 10), (2, 20), (3, 30) USING OPERATION_ID 'wire-seq-seed'",
    );
    let mut stream = connect(Arc::clone(&core));

    // 対応しない形は拒否され、採番しない。
    send_simple_query(
        &mut stream,
        "SELECT nextval('s'), row_number() OVER () FROM t",
    );
    expect_error_response_with_sqlstate(&mut stream, "0A000");
    read_ready_for_query(&mut stream);

    send_simple_query(&mut stream, "SELECT nextval('s'), n FROM t");
    let columns = read_row_description_with_oids(&mut stream);
    assert_eq!(columns.len(), 2);
    assert_eq!(columns[0], ("nextval".to_string(), 20));
    for (v, n) in [("1", "10"), ("2", "20"), ("3", "30")] {
        assert_eq!(
            read_data_row(&mut stream),
            vec![Some(v.to_string()), Some(n.to_string())]
        );
    }
    assert_eq!(read_command_complete(&mut stream), "SELECT 3");
    read_ready_for_query(&mut stream);

    send_simple_query(&mut stream, "BEGIN");
    assert_eq!(read_command_complete(&mut stream), "BEGIN");
    read_ready_for_query(&mut stream);
    send_simple_query(&mut stream, "SELECT nextval('s') FROM t");
    let _ = read_row_description(&mut stream);
    for v in ["4", "5", "6"] {
        assert_eq!(read_data_row(&mut stream), vec![Some(v.to_string())]);
    }
    assert_eq!(read_command_complete(&mut stream), "SELECT 3");
    read_ready_for_query(&mut stream);
    send_simple_query(&mut stream, "ROLLBACK");
    assert_eq!(read_command_complete(&mut stream), "ROLLBACK");
    read_ready_for_query(&mut stream);

    send_simple_query(&mut stream, "SELECT nextval('s')");
    let _ = read_row_description(&mut stream);
    assert_eq!(read_data_row(&mut stream), vec![Some("7".to_string())]);
    assert_eq!(read_command_complete(&mut stream), "SELECT 1");
    read_ready_for_query(&mut stream);

    // ORDER BY・LIMIT は並べ替えの後に出力順で採番する（列は bigint と列型）。
    send_simple_query(
        &mut stream,
        "SELECT nextval('s'), n FROM t ORDER BY id DESC LIMIT 2",
    );
    let columns = read_row_description_with_oids(&mut stream);
    assert_eq!(columns[0], ("nextval".to_string(), 20));
    for (v, n) in [("8", "30"), ("9", "20")] {
        assert_eq!(
            read_data_row(&mut stream),
            vec![Some(v.to_string()), Some(n.to_string())]
        );
    }
    assert_eq!(read_command_complete(&mut stream), "SELECT 2");
    read_ready_for_query(&mut stream);

    // 行に依存する式（値 10・11・12）。ROLLBACK 後も払い出した値は戻らない。
    send_simple_query(&mut stream, "BEGIN");
    assert_eq!(read_command_complete(&mut stream), "BEGIN");
    read_ready_for_query(&mut stream);
    send_simple_query(&mut stream, "SELECT n + nextval('s') FROM t");
    let columns = read_row_description_with_oids(&mut stream);
    assert_eq!(columns, vec![("?column?".to_string(), 20)]);
    for v in ["20", "31", "42"] {
        assert_eq!(read_data_row(&mut stream), vec![Some(v.to_string())]);
    }
    assert_eq!(read_command_complete(&mut stream), "SELECT 3");
    read_ready_for_query(&mut stream);
    send_simple_query(&mut stream, "ROLLBACK");
    assert_eq!(read_command_complete(&mut stream), "ROLLBACK");
    read_ready_for_query(&mut stream);
    send_simple_query(&mut stream, "SELECT nextval('s')");
    let _ = read_row_description(&mut stream);
    assert_eq!(read_data_row(&mut stream), vec![Some("13".to_string())]);
    assert_eq!(read_command_complete(&mut stream), "SELECT 1");
    read_ready_for_query(&mut stream);
}

/// 拡張クエリ: 行に依存する式の Describe は値を消費せず、Execute が行ごとに払い出す。
#[test]
fn extended_select_row_dependent_expression() {
    let (core, _guard) = setup();
    ddl(
        &core,
        "INSERT INTO t (id, n) VALUES (1, 10) USING OPERATION_ID 'wire-seq-seed-dep'",
    );
    let mut stream = connect(Arc::clone(&core));

    let sql = "SELECT n + nextval('s') FROM t";
    send_length_prefixed_message(&mut stream, b'P', &parse_body("", sql, 0));
    let (kind, _) = read_message(&mut stream);
    assert_eq!(kind, b'1', "expected ParseComplete");
    send_length_prefixed_message(&mut stream, b'D', b"S\0");
    let (kind, _) = read_message(&mut stream);
    assert_eq!(kind, b't', "expected ParameterDescription");
    let (kind, _) = read_message(&mut stream);
    assert_eq!(kind, b'T', "expected RowDescription");
    send_length_prefixed_message(&mut stream, b'B', &bind_body("", ""));
    let (kind, _) = read_message(&mut stream);
    assert_eq!(kind, b'2', "expected BindComplete");
    send_length_prefixed_message(&mut stream, b'E', &execute_body("", 0));
    let (kind, row) = read_message(&mut stream);
    assert_eq!(kind, b'D', "expected DataRow");
    assert!(String::from_utf8_lossy(&row).ends_with("11"));
    let (kind, tag) = read_message(&mut stream);
    assert_eq!(kind, b'C');
    assert_eq!(String::from_utf8_lossy(&tag[..tag.len() - 1]), "SELECT 1");
    send_length_prefixed_message(&mut stream, b'S', b"");
    let (kind, _) = read_message(&mut stream);
    assert_eq!(kind, b'Z', "expected ReadyForQuery");
}

/// 拡張クエリ: Describe は値を消費せず、Execute が同じ値・タグを返す。
#[test]
fn extended_select_from_table_describe_and_execute() {
    let (core, _guard) = setup();
    ddl(
        &core,
        "INSERT INTO t (id, n) VALUES (1, 10), (2, 20) USING OPERATION_ID 'wire-seq-seed-ext'",
    );
    let mut stream = connect(Arc::clone(&core));

    let sql = "SELECT nextval('s'), n FROM t";
    send_length_prefixed_message(&mut stream, b'P', &parse_body("", sql, 0));
    let (kind, _) = read_message(&mut stream);
    assert_eq!(kind, b'1', "expected ParseComplete");
    send_length_prefixed_message(&mut stream, b'D', b"S\0");
    let (kind, _) = read_message(&mut stream);
    assert_eq!(kind, b't', "expected ParameterDescription");
    let (kind, _) = read_message(&mut stream);
    assert_eq!(kind, b'T', "expected RowDescription");
    send_length_prefixed_message(&mut stream, b'B', &bind_body("", ""));
    let (kind, _) = read_message(&mut stream);
    assert_eq!(kind, b'2', "expected BindComplete");
    send_length_prefixed_message(&mut stream, b'E', &execute_body("", 0));
    for expected in ["1", "2"] {
        let (kind, row) = read_message(&mut stream);
        assert_eq!(kind, b'D', "expected DataRow");
        assert!(String::from_utf8_lossy(&row).contains(expected));
    }
    let (kind, tag) = read_message(&mut stream);
    assert_eq!(kind, b'C');
    assert_eq!(String::from_utf8_lossy(&tag[..tag.len() - 1]), "SELECT 2");
    send_length_prefixed_message(&mut stream, b'S', b"");
    let (kind, _) = read_message(&mut stream);
    assert_eq!(kind, b'Z', "expected ReadyForQuery");
}

/// `ReadyForQuery` まで読み、`CopyData`・`DataRow` の本文と `ErrorResponse` の有無を集める。
fn read_until_ready(stream: &mut TcpStream) -> (Vec<String>, Vec<String>, bool) {
    let (mut copied, mut rows, mut failed) = (Vec::new(), Vec::new(), false);
    loop {
        let (kind, body) = read_message(stream);
        match kind {
            b'd' => copied.push(String::from_utf8_lossy(&body).into_owned()),
            b'D' => rows.push(String::from_utf8_lossy(&body).into_owned()),
            b'E' => failed = true,
            b'Z' => return (copied, rows, failed),
            _ => {}
        }
    }
}

/// `COPY (SELECT ...) TO STDOUT` の内側の採番（Issue #4587）: 簡易クエリ・拡張クエリ・複数文の途中と最後で
/// `SELECT` と同じ値を消費し、直後の `currval` が同じ接続で読める。
#[test]
fn copy_to_numbers_rows_on_simple_and_extended_queries() {
    let (core, _guard) = setup();
    ddl(
        &core,
        "INSERT INTO t (id, n) VALUES (1, 10), (2, 20) USING OPERATION_ID 'wire-seq-copy-seed'",
    );
    let mut stream = connect(Arc::clone(&core));
    let copy = "COPY (SELECT nextval('s'), n FROM t) TO STDOUT";

    send_simple_query(&mut stream, copy);
    let (copied, _, failed) = read_until_ready(&mut stream);
    assert!(!failed);
    assert_eq!(copied, vec!["1\t10\n", "2\t20\n"]);
    send_simple_query(&mut stream, "SELECT currval('s')");
    let (_, rows, _) = read_until_ready(&mut stream);
    assert!(rows[0].ends_with('2'), "{rows:?}");

    for sql in [
        format!("{copy}; SELECT currval('s')"),
        format!("SELECT currval('s'); {copy}"),
    ] {
        send_simple_query(&mut stream, &sql);
        let (copied, _, failed) = read_until_ready(&mut stream);
        assert!(!failed, "{sql}");
        assert_eq!(copied.len(), 2, "{sql}");
    }

    send_length_prefixed_message(&mut stream, b'P', &parse_body("", copy, 0));
    send_length_prefixed_message(&mut stream, b'B', &bind_body("", ""));
    send_length_prefixed_message(&mut stream, b'E', &execute_body("", 0));
    send_length_prefixed_message(&mut stream, b'S', b"");
    let (copied, _, failed) = read_until_ready(&mut stream);
    assert!(!failed);
    assert_eq!(copied, vec!["7\t10\n", "8\t20\n"]);

    send_simple_query(
        &mut stream,
        "COPY (SELECT nextval('s') AS v, n FROM t) TO STDOUT (FORMAT csv, HEADER)",
    );
    let (copied, _, failed) = read_until_ready(&mut stream);
    assert!(!failed);
    assert_eq!(copied, vec!["v,n\n", "9,10\n", "10,20\n"]);
}

/// バイナリ形式で出力できない型の列を含む採番つき `COPY TO`（Issue #4587）: 値を消費する前に拒否する。
/// 出力できる型だけなら採番して返す。
// intentional: docs/design/wire-copy-protocol.md
#[test]
fn copy_binary_rejects_unsupported_types_before_numbering() {
    let (core, _guard) = setup();
    ddl(&core, "CREATE TABLE d (d DATE)");
    ddl(
        &core,
        "INSERT INTO d (d) VALUES ('2026-01-01') USING OPERATION_ID 'wire-seq-copy-date'",
    );
    let mut stream = connect(Arc::clone(&core));
    let rejected = "COPY (SELECT nextval('s'), d FROM d) TO STDOUT (FORMAT binary)";

    send_simple_query(&mut stream, rejected);
    expect_error_response_with_sqlstate(&mut stream, "0A000");
    read_ready_for_query(&mut stream);

    send_length_prefixed_message(&mut stream, b'P', &parse_body("", rejected, 0));
    send_length_prefixed_message(&mut stream, b'B', &bind_body("", ""));
    send_length_prefixed_message(&mut stream, b'E', &execute_body("", 0));
    send_length_prefixed_message(&mut stream, b'S', b"");
    // エラーの前の応答（ParseComplete 等）を読み飛ばし、SQLSTATE を固定する。`CopyData` は出さない。
    let error = loop {
        let (kind, body) = read_message(&mut stream);
        match kind {
            b'E' => break body,
            b'd' | b'Z' => panic!("unexpected message before the error"),
            _ => {}
        }
    };
    assert!(
        error.split(|b| *b == 0).any(|f| f == b"C0A000"),
        "{}",
        String::from_utf8_lossy(&error)
    );
    read_ready_for_query(&mut stream);

    send_simple_query(
        &mut stream,
        "COPY (SELECT nextval('s') FROM d) TO STDOUT (FORMAT binary)",
    );
    let (copied, _, failed) = read_until_ready(&mut stream);
    assert!(!failed);
    assert!(!copied.is_empty());
    send_simple_query(&mut stream, "SELECT currval('s')");
    let (_, rows, _) = read_until_ready(&mut stream);
    assert!(rows[0].ends_with('1'), "{rows:?}");

    // `current_schema()` を含む形も、拡張クエリのバイナリ出力で素の `SELECT` と同じく通る。
    let sql = "COPY (SELECT current_schema(), nextval('s') FROM d \
               WHERE current_schema() = 'public') TO STDOUT (FORMAT binary)";
    send_length_prefixed_message(&mut stream, b'P', &parse_body("", sql, 0));
    send_length_prefixed_message(&mut stream, b'B', &bind_body("", ""));
    send_length_prefixed_message(&mut stream, b'E', &execute_body("", 0));
    send_length_prefixed_message(&mut stream, b'S', b"");
    let (copied, _, failed) = read_until_ready(&mut stream);
    assert!(!failed);
    assert!(!copied.is_empty());
    send_simple_query(&mut stream, "SELECT currval('s')");
    let (_, rows, _) = read_until_ready(&mut stream);
    assert!(rows[0].ends_with('2'), "{rows:?}");
}

/// 拡張クエリの `EXPLAIN`（Issue #4587）: Describe と静的な実行は値を消費せず、`ANALYZE` は行数分を消費する。
#[test]
fn extended_explain_of_a_numbering_scan() {
    let (core, _guard) = setup();
    ddl(
        &core,
        "INSERT INTO t (id, n) VALUES (1, 10), (2, 20) USING OPERATION_ID 'wire-seq-explain-seed'",
    );
    let mut stream = connect(Arc::clone(&core));

    for sql in [
        "EXPLAIN SELECT nextval('s'), n FROM t",
        "EXPLAIN ANALYZE SELECT nextval('s'), n FROM t",
    ] {
        send_length_prefixed_message(&mut stream, b'P', &parse_body("", sql, 0));
        send_length_prefixed_message(&mut stream, b'D', b"S\0");
        send_length_prefixed_message(&mut stream, b'B', &bind_body("", ""));
        send_length_prefixed_message(&mut stream, b'E', &execute_body("", 0));
        send_length_prefixed_message(&mut stream, b'S', b"");
        let (_, rows, failed) = read_until_ready(&mut stream);
        assert!(!failed, "{sql}");
        assert!(!rows.is_empty(), "{sql}");
    }
    send_simple_query(&mut stream, "SELECT nextval('s')");
    let (_, rows, _) = read_until_ready(&mut stream);
    assert!(rows[0].ends_with('3'), "{rows:?}");
}

/// `INSERT ... SELECT` の内側の採番（Issue #4587）: 簡易クエリのタグと値、拡張クエリの Describe・Execute の
/// 繰り返し、明示 Tx の `ROLLBACK` 後も値が戻らないこと。
#[test]
fn insert_select_numbers_rows_on_simple_and_extended_queries() {
    let (core, _guard) = setup();
    ddl(&core, "CREATE TABLE src (a BIGINT)");
    ddl(&core, "CREATE TABLE dst (n BIGINT, a BIGINT)");
    ddl(&core, "INSERT INTO src (a) VALUES (10), (20), (30)");
    let mut stream = connect(Arc::clone(&core));
    let sql = "INSERT INTO dst (n, a) SELECT nextval('s'), a FROM src";

    send_simple_query(&mut stream, sql);
    assert_eq!(read_command_complete(&mut stream), "INSERT 0 3");
    read_ready_for_query(&mut stream);

    let returning = format!("{sql} RETURNING n");
    for first in [4, 7] {
        send_length_prefixed_message(&mut stream, b'P', &parse_body("", &returning, 0));
        send_length_prefixed_message(&mut stream, b'B', &bind_body("", ""));
        send_length_prefixed_message(&mut stream, b'D', b"P\0");
        send_length_prefixed_message(&mut stream, b'E', &execute_body("", 0));
        send_length_prefixed_message(&mut stream, b'S', b"");
        assert_eq!(read_message(&mut stream).0, b'1', "ParseComplete");
        assert_eq!(read_message(&mut stream).0, b'2', "BindComplete");
        assert_eq!(read_message(&mut stream).0, b'T', "RowDescription");
        for value in first..first + 3 {
            let (kind, row) = read_message(&mut stream);
            assert_eq!(kind, b'D', "DataRow");
            assert!(String::from_utf8_lossy(&row).ends_with(&value.to_string()));
        }
        assert_eq!(read_command_complete(&mut stream), "INSERT 0 3");
        assert_eq!(read_message(&mut stream).0, b'Z', "ReadyForQuery");
    }

    send_simple_query(&mut stream, "BEGIN");
    assert_eq!(read_command_complete(&mut stream), "BEGIN");
    read_ready_for_query(&mut stream);
    send_simple_query(&mut stream, sql);
    assert_eq!(read_command_complete(&mut stream), "INSERT 0 3");
    read_ready_for_query(&mut stream);
    send_simple_query(&mut stream, "ROLLBACK");
    assert_eq!(read_command_complete(&mut stream), "ROLLBACK");
    read_ready_for_query(&mut stream);
    send_simple_query(&mut stream, "SELECT nextval('s')");
    let _ = read_row_description(&mut stream);
    assert_eq!(read_data_row(&mut stream), vec![Some("13".to_string())]);
    assert_eq!(read_command_complete(&mut stream), "SELECT 1");
    read_ready_for_query(&mut stream);
}

/// CTAS の内側の採番（Issue #4587）: 簡易クエリのタグ、拡張クエリの Describe（`NoData`・消費なし）と Execute、
/// 明示 Tx の `ROLLBACK` 後も値が戻らないこと。
#[test]
fn ctas_numbers_rows_on_simple_and_extended_queries() {
    let (core, _guard) = setup();
    ddl(&core, "CREATE TABLE src (a BIGINT)");
    ddl(&core, "INSERT INTO src (a) VALUES (10), (20), (30)");
    let users_path = write_user_store_file(&[("alice", "tenant-a", "pw-alice")]);
    let addr = spawn_server_with_engine_ddl_users(&users_path, Arc::clone(&core), &["alice"]);
    let mut stream = authenticate_to_ready_for_query(addr, "alice", "pw-alice");

    send_simple_query(
        &mut stream,
        "CREATE TABLE c1 AS SELECT nextval('s') AS n, a FROM src",
    );
    assert_eq!(read_command_complete(&mut stream), "SELECT 3");
    read_ready_for_query(&mut stream);

    let sql = "CREATE TABLE c2 AS SELECT nextval('s') AS n, a FROM src";
    send_length_prefixed_message(&mut stream, b'P', &parse_body("", sql, 0));
    send_length_prefixed_message(&mut stream, b'B', &bind_body("", ""));
    send_length_prefixed_message(&mut stream, b'D', b"P\0");
    send_length_prefixed_message(&mut stream, b'E', &execute_body("", 0));
    send_length_prefixed_message(&mut stream, b'S', b"");
    assert_eq!(read_message(&mut stream).0, b'1', "ParseComplete");
    assert_eq!(read_message(&mut stream).0, b'2', "BindComplete");
    assert_eq!(read_message(&mut stream).0, b'n', "NoData");
    assert_eq!(read_command_complete(&mut stream), "SELECT 3");
    assert_eq!(read_message(&mut stream).0, b'Z', "ReadyForQuery");

    send_simple_query(&mut stream, "BEGIN");
    assert_eq!(read_command_complete(&mut stream), "BEGIN");
    read_ready_for_query(&mut stream);
    send_simple_query(
        &mut stream,
        "CREATE TABLE c3 AS SELECT nextval('s') AS n, a FROM src",
    );
    assert_eq!(read_command_complete(&mut stream), "SELECT 3");
    read_ready_for_query(&mut stream);
    send_simple_query(&mut stream, "ROLLBACK");
    assert_eq!(read_command_complete(&mut stream), "ROLLBACK");
    read_ready_for_query(&mut stream);
    send_simple_query(&mut stream, "SELECT nextval('s')");
    let _ = read_row_description(&mut stream);
    assert_eq!(read_data_row(&mut stream), vec![Some("10".to_string())]);
    assert_eq!(read_command_complete(&mut stream), "SELECT 1");
    read_ready_for_query(&mut stream);
}
