//! pg wire 経由の SCHEMA 配下の `CREATE VIEW`・`DROP VIEW`（SQL-80・TABLE-27 のポインタ、Issue #4020。設計記録:
//! `docs/design/explicit-transaction.md`「#4020 の実装記録」）。簡易クエリの明示 Tx と複数文メッセージの暗黙 Tx で、
//! 受理のタグ・後続の閉じ方・COMMIT／ROLLBACK 後の状態を固定する。

use crate::common::*;
use crate::temp_db;

use std::sync::Arc;

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::storage::Storage;

fn new_core() -> (Arc<EngineCore>, temp_db::CleanupGuard) {
    let path = temp_db::unique_db_path("sql4020-wire");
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

/// DDL 権限を持つユーザー `alice` で接続する。
fn connect(core: Arc<EngineCore>) -> std::net::TcpStream {
    let users_path = write_user_store_file(&[("alice", "tenant-a", "correct-horse")]);
    let addr = spawn_server_with_engine_ddl_users(&users_path, core, &["alice"]);
    authenticate_to_ready_for_query(addr, "alice", "correct-horse")
}

fn expect_tag(stream: &mut std::net::TcpStream, sql: &str, tag: &str, status: u8) {
    send_simple_query(stream, sql);
    assert_eq!(read_command_complete(stream), tag, "{sql}");
    assert_eq!(read_ready_for_query_status(stream), status, "{sql}");
}

fn expect_error(stream: &mut std::net::TcpStream, sql: &str, sqlstate: &str, status: u8) {
    send_simple_query(stream, sql);
    expect_error_response_with_sqlstate(stream, sqlstate);
    assert_eq!(read_ready_for_query_status(stream), status, "{sql}");
}

fn count_rows(stream: &mut std::net::TcpStream, table: &str) -> usize {
    send_simple_query(
        stream,
        &format!("SELECT id FROM {table} ORDER BY id LIMIT 10"),
    );
    let _ = read_row_description(stream);
    let mut n = 0;
    loop {
        let (kind, _) = read_message(stream);
        match kind {
            b'D' => n += 1,
            b'C' => {}
            b'Z' => return n,
            other => panic!("unexpected message {other}"),
        }
    }
}

/// SCHEMA `s`（表 `t` に 1 行）を autocommit で用意する。
fn prepare(stream: &mut std::net::TcpStream) {
    for (sql, tag) in [
        ("CREATE SCHEMA s;", "CREATE SCHEMA"),
        (
            "CREATE TABLE s.t (id BIGINT PRIMARY KEY, body TEXT);",
            "CREATE TABLE",
        ),
        (
            "INSERT INTO s.t (id, body) VALUES (1, 'a') USING OPERATION_ID 'v4020-1';",
            "INSERT 0 1",
        ),
    ] {
        expect_tag(stream, sql, tag, b'I');
    }
}

/// 簡易クエリの明示 Tx: `CREATE VIEW s.v` は COMMIT で確定し、`DROP VIEW s.v` の後も後続文を受理し、
/// ROLLBACK で戻る。COMMIT 後は `s.v` が無い。
#[test]
fn psql_style_schema_view_create_and_drop_commit_or_roll_back() {
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    prepare(&mut stream);

    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(
        &mut stream,
        "CREATE VIEW s.v AS SELECT id FROM s.t;",
        "CREATE VIEW",
        b'T',
    );
    expect_tag(&mut stream, "COMMIT;", "COMMIT", b'I');
    assert_eq!(count_rows(&mut stream, "s.v"), 1);

    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut stream, "DROP VIEW s.v;", "DROP VIEW", b'T');
    expect_error(&mut stream, "SELECT id FROM s.v LIMIT 1;", "42P01", b'E');
    expect_tag(&mut stream, "ROLLBACK;", "ROLLBACK", b'I');
    assert_eq!(count_rows(&mut stream, "s.v"), 1);

    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut stream, "DROP VIEW s.v;", "DROP VIEW", b'T');
    expect_tag(&mut stream, "COMMIT;", "COMMIT", b'I');
    expect_error(&mut stream, "SELECT id FROM s.v LIMIT 1;", "42P01", b'I');
    assert_eq!(count_rows(&mut stream, "s.t"), 1);
}

/// psql 形の明示 Tx: SCHEMA 配下の `CREATE OR REPLACE VIEW`・SCHEMA の DDL の後の `ALTER TABLE` と CTAS は、
/// COMMIT で確定し ROLLBACK で戻る。
#[test]
fn psql_style_or_replace_view_alter_table_and_ctas_commit_or_roll_back() {
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    prepare(&mut stream);

    for end in ["ROLLBACK", "COMMIT"] {
        let committed = end == "COMMIT";
        expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
        expect_tag(
            &mut stream,
            "CREATE OR REPLACE VIEW s.v AS SELECT id FROM s.t;",
            "CREATE VIEW",
            b'T',
        );
        expect_tag(&mut stream, &format!("{end};"), end, b'I');

        expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
        expect_tag(&mut stream, "CREATE SCHEMA n;", "CREATE SCHEMA", b'T');
        expect_tag(
            &mut stream,
            "ALTER TABLE s.t ADD COLUMN extra TEXT;",
            "ALTER TABLE",
            b'T',
        );
        expect_tag(&mut stream, &format!("{end};"), end, b'I');

        expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
        expect_tag(
            &mut stream,
            "ALTER SCHEMA s RENAME TO s2;",
            "ALTER SCHEMA",
            b'T',
        );
        expect_tag(
            &mut stream,
            "CREATE TABLE s2.c AS SELECT id FROM s2.t;",
            "SELECT 1",
            b'T',
        );
        expect_tag(&mut stream, &format!("{end};"), end, b'I');

        if committed {
            assert_eq!(count_rows(&mut stream, "s2.c"), 1);
            assert_eq!(count_rows(&mut stream, "s2.v"), 1);
        } else {
            expect_error(&mut stream, "SELECT id FROM s.v LIMIT 1;", "42P01", b'I');
            expect_error(&mut stream, "SELECT extra FROM s.t LIMIT 1;", "42703", b'I');
            expect_error(&mut stream, "SELECT id FROM s2.c LIMIT 1;", "3F000", b'I');
        }
    }
}

/// 暗黙 Tx（複数文メッセージ）: 作成は確定し、`DROP VIEW` の後の消した名前の参照は `42P01` でメッセージ全体が戻る。
#[test]
fn implicit_transaction_message_with_schema_view_commits_or_rolls_back_as_a_whole() {
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    prepare(&mut stream);

    send_simple_query(&mut stream, "CREATE VIEW s.v AS SELECT id FROM s.t");
    assert_eq!(read_command_complete(&mut stream), "CREATE VIEW");
    assert_eq!(read_ready_for_query_status(&mut stream), b'I');
    assert_eq!(count_rows(&mut stream, "s.v"), 1);

    send_simple_query(&mut stream, "DROP VIEW s.v; SELECT id FROM s.v LIMIT 1");
    assert_eq!(read_command_complete(&mut stream), "DROP VIEW");
    expect_error_response_with_sqlstate(&mut stream, "42P01");
    assert_eq!(read_ready_for_query_status(&mut stream), b'I');
    assert_eq!(count_rows(&mut stream, "s.v"), 1);

    expect_tag(&mut stream, "DROP VIEW s.v;", "DROP VIEW", b'I');
    expect_error(&mut stream, "SELECT id FROM s.v LIMIT 1;", "42P01", b'I');
}
