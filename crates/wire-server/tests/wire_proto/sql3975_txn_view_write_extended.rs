//! DDL を積んだ明示 Tx の単純形ビューへの `INSERT`・`UPDATE`・`DELETE` の拡張クエリ
//! （Parse・Describe(S)・Bind・Describe(P)・Execute）を、生バイトの wire クライアント越しに固定する結合テスト
//! （Issue #3975。SQL-80・TABLE-43 のポインタ。設計記録: `docs/design/explicit-transaction.md` の「#3975 の実装記録」）。
//! INSTEAD OF トリガを持つビューは固定文言の `0A000` のまま。

use crate::common;
use crate::temp_db;

use std::net::TcpStream;
use std::sync::Arc;

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::storage::Storage;

use common::*;

fn connect() -> (TcpStream, temp_db::CleanupGuard) {
    let path = temp_db::unique_db_path("sql3975-wire");
    let guard = temp_db::CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    let core = Arc::new(EngineCore::from_storage(
        storage,
        Box::new(CpuScalarProvider),
    ));
    let users_path = write_user_store_file(&[("alice", "tenant-a", "correct-horse")]);
    let addr = spawn_server_with_engine_ddl_users(&users_path, core, &["alice"]);
    (
        authenticate_to_ready_for_query(addr, "alice", "correct-horse"),
        guard,
    )
}

fn expect_tag(stream: &mut TcpStream, sql: &str, tag: &str, status: u8) {
    send_simple_query(stream, sql);
    assert_eq!(read_command_complete(stream), tag, "{sql}");
    assert_eq!(read_ready_for_query_status(stream), status, "{sql}");
}

fn send_sync(stream: &mut TcpStream) {
    send_length_prefixed_message(stream, b'S', b"");
}

fn send_describe(stream: &mut TcpStream, kind: u8, name: &str) {
    let mut body = vec![kind];
    body.extend_from_slice(name.as_bytes());
    body.push(0);
    send_length_prefixed_message(stream, b'D', &body);
}

fn send_execute_portal(stream: &mut TcpStream) {
    let mut body = vec![0u8];
    body.extend_from_slice(&0i32.to_be_bytes());
    send_length_prefixed_message(stream, b'E', &body);
}

fn ext_parse(stream: &mut TcpStream, sql: &str) {
    send_length_prefixed_message(stream, b'P', &parse_body("", sql, 0));
    let (kind, body) = read_message(stream);
    assert_eq!(
        kind,
        b'1',
        "ParseComplete: {}",
        String::from_utf8_lossy(&body)
    );
}

/// 表 `u`・ビュー `vw` を作り、`BEGIN` して `ALTER TABLE`（DDL）を積む。
fn begin_with_ddl(stream: &mut TcpStream) {
    for (sql, tag) in [
        (
            "CREATE TABLE u (id BIGINT PRIMARY KEY, body TEXT);",
            "CREATE TABLE",
        ),
        (
            "INSERT INTO u (id, body) VALUES (1, 'a'), (2, 'b'), (3, 'c');",
            "INSERT 0 3",
        ),
        ("CREATE VIEW vw AS SELECT id, body FROM u;", "CREATE VIEW"),
    ] {
        expect_tag(stream, sql, tag, b'I');
    }
    expect_tag(stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(
        stream,
        "ALTER TABLE u ADD COLUMN extra TEXT;",
        "ALTER TABLE",
        b'T',
    );
}

/// Parse・Describe(S)・Bind・Describe(P)・Execute・Sync を送り、期待する列（`None` は NoData）・DataRow の件数・
/// コマンドタグ・`ReadyForQuery`（`T`）を確かめる。
fn run_extended(stream: &mut TcpStream, sql: &str, cols: Option<&[&str]>, rows: usize, tag: &str) {
    ext_parse(stream, sql);
    send_describe(stream, b'S', "");
    send_length_prefixed_message(stream, b'B', &bind_body("", ""));
    send_describe(stream, b'P', "");
    send_execute_portal(stream);
    send_sync(stream);
    let (kind, _) = read_message(stream);
    assert_eq!(kind, b't', "ParameterDescription: {sql}");
    let expect: Option<Vec<String>> = cols.map(|c| c.iter().map(|s| s.to_string()).collect());
    let read_desc = |stream: &mut TcpStream| match &expect {
        Some(e) => assert_eq!(&read_row_description(stream), e, "{sql}"),
        None => {
            let (kind, _) = read_message(stream);
            assert_eq!(kind, b'n', "NoData: {sql}");
        }
    };
    read_desc(stream);
    let (kind, body) = read_message(stream);
    assert_eq!(
        kind,
        b'2',
        "BindComplete: {}",
        String::from_utf8_lossy(&body)
    );
    read_desc(stream);
    for _ in 0..rows {
        let (kind, _) = read_message(stream);
        assert_eq!(kind, b'D', "DataRow: {sql}");
    }
    assert_eq!(read_command_complete(stream), tag, "{sql}");
    assert_eq!(read_ready_for_query_status(stream), b'T', "{sql}");
}

#[test]
fn extended_view_writes_are_accepted_after_ddl() {
    let (mut stream, _guard) = connect();
    begin_with_ddl(&mut stream);
    run_extended(
        &mut stream,
        "INSERT INTO vw (id, body) VALUES (10, 'n') RETURNING id, body",
        Some(&["id", "body"]),
        1,
        "INSERT 0 1",
    );
    run_extended(
        &mut stream,
        "UPDATE vw SET body = 'x' WHERE id = 1",
        None,
        0,
        "UPDATE 1",
    );
    run_extended(
        &mut stream,
        "DELETE FROM vw WHERE id = 2 RETURNING id",
        Some(&["id"]),
        1,
        "DELETE 1",
    );
    expect_tag(&mut stream, "COMMIT;", "COMMIT", b'I');
    send_simple_query(&mut stream, "SELECT id, body FROM u ORDER BY id;");
    assert_eq!(
        read_row_description(&mut stream),
        vec!["id".to_string(), "body".to_string()]
    );
    for _ in 0..3 {
        let (kind, _) = read_message(&mut stream);
        assert_eq!(kind, b'D', "DataRow");
    }
    assert_eq!(read_command_complete(&mut stream), "SELECT 3");
    assert_eq!(read_ready_for_query_status(&mut stream), b'I');
}

// 同じ Tx で作ったビュー・足した列を `RETURNING` で返す形も、Describe が Execute と同じ列を公告する。
#[test]
fn extended_view_created_in_the_same_tx_is_accepted() {
    let (mut stream, _guard) = connect();
    begin_with_ddl(&mut stream);
    expect_tag(
        &mut stream,
        "CREATE VIEW nv AS SELECT id, body, extra FROM u;",
        "CREATE VIEW",
        b'T',
    );
    run_extended(
        &mut stream,
        "INSERT INTO nv (id, body, extra) VALUES (10, 'n', 'e') RETURNING id, extra",
        Some(&["id", "extra"]),
        1,
        "INSERT 0 1",
    );
    expect_tag(&mut stream, "ROLLBACK;", "ROLLBACK", b'I');
}

// INSTEAD OF つきビューへの `RETURNING` は autocommit と同じ固定文言の `0A000`（INSTEAD OF の本体は受理する）。
// tracked: #3534
#[test]
fn extended_instead_of_view_returning_is_rejected_like_autocommit() {
    let (mut stream, _guard) = connect();
    for sql in [
        "CREATE SCHEMA s;",
        "CREATE TABLE s.t (id BIGINT PRIMARY KEY, body TEXT);",
        "CREATE FUNCTION f_io() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NULL; END $$;",
        "CREATE VIEW s.v AS SELECT id, body FROM s.t;",
        "CREATE TRIGGER g_i INSTEAD OF INSERT ON s.v FOR EACH ROW EXECUTE FUNCTION f_io();",
        "CREATE TABLE u (id BIGINT PRIMARY KEY);",
    ] {
        send_simple_query(&mut stream, sql);
        let (kind, body) = read_message(&mut stream);
        assert_eq!(kind, b'C', "{sql}: {}", String::from_utf8_lossy(&body));
        assert_eq!(read_ready_for_query_status(&mut stream), b'I', "{sql}");
    }
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(
        &mut stream,
        "ALTER TABLE u ADD COLUMN extra TEXT;",
        "ALTER TABLE",
        b'T',
    );
    ext_parse(
        &mut stream,
        "INSERT INTO s.v (id, body) VALUES (1, 'a') RETURNING id",
    );
    send_describe(&mut stream, b'S', "");
    send_sync(&mut stream);
    expect_error_response_with_sqlstate_and_message(&mut stream, "0A000", "INSTEAD OF triggers");
    assert_eq!(read_ready_for_query_status(&mut stream), b'E');
    expect_tag(&mut stream, "ROLLBACK;", "ROLLBACK", b'I');
}

#[test]
fn extended_instead_of_view_is_accepted_after_ddl() {
    let (mut stream, _guard) = connect();
    for sql in [
        "CREATE SCHEMA s;",
        "CREATE TABLE s.t (id BIGINT PRIMARY KEY, body TEXT);",
        "CREATE FUNCTION f_io() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NULL; END $$;",
        "CREATE VIEW s.v AS SELECT id, body FROM s.t;",
        "CREATE TRIGGER g_i INSTEAD OF INSERT ON s.v FOR EACH ROW EXECUTE FUNCTION f_io();",
        "CREATE TABLE u (id BIGINT PRIMARY KEY);",
    ] {
        send_simple_query(&mut stream, sql);
        let (kind, body) = read_message(&mut stream);
        assert_eq!(kind, b'C', "{sql}: {}", String::from_utf8_lossy(&body));
        assert_eq!(read_ready_for_query_status(&mut stream), b'I', "{sql}");
    }
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(
        &mut stream,
        "ALTER TABLE u ADD COLUMN extra TEXT;",
        "ALTER TABLE",
        b'T',
    );
    run_extended(
        &mut stream,
        "INSERT INTO s.v (id, body) VALUES (1, 'a')",
        None,
        0,
        "INSERT 0 0",
    );
    expect_tag(&mut stream, "ROLLBACK;", "ROLLBACK", b'I');
}
