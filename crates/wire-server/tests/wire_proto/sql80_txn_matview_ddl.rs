//! 明示・暗黙トランザクション内のマテリアライズドビューの DDL（SQL-80・SQL-31・WIRE-16・TABLE-42 のポインタ、
//! Issue #3555。設計記録: `docs/design/explicit-transaction.md`）を、生バイトの wire クライアント越しに検証する
//! 結合テスト。コマンドタグ（`SELECT n`・`CREATE MATERIALIZED VIEW`・`REFRESH MATERIALIZED VIEW`・
//! `DROP MATERIALIZED VIEW`）と、暗黙トランザクションの原子性（後続の文の失敗でメッセージ全体がロールバックされる）、
//! 未対応の形の `0A000`（受け皿は #3533）を固定する。`sql80_txn_table_ddl.rs` と同じ流儀。

use crate::common;
use crate::temp_db;

use std::sync::Arc;

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::storage::Storage;

use common::*;

fn new_core() -> (Arc<EngineCore>, temp_db::CleanupGuard) {
    let path = temp_db::unique_db_path("sql80-txn-matview-wire");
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

/// DDL 権限を持つユーザー `alice`（`--ddl-allowed-users` 相当）で接続する。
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

/// `SELECT body FROM <relation>` の行数。
fn count_rows(stream: &mut std::net::TcpStream, relation: &str) -> usize {
    send_simple_query(
        stream,
        &format!("SELECT body FROM {relation} ORDER BY body LIMIT 10"),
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

fn seed(stream: &mut std::net::TcpStream) {
    expect_tag(
        stream,
        "CREATE TABLE t (id BIGINT PRIMARY KEY, body TEXT);",
        "CREATE TABLE",
        b'I',
    );
    expect_tag(
        stream,
        "INSERT INTO t (id, body) VALUES (1, 'a') USING OPERATION_ID 'mv-seed-1';",
        "INSERT 0 1",
        b'I',
    );
}

/// psql 形（文末 `;`）の明示 Tx で、各文のコマンドタグが autocommit と同じで、COMMIT で確定する。
#[test]
fn psql_style_transaction_tags_and_commit() {
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    seed(&mut stream);
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(
        &mut stream,
        "CREATE MATERIALIZED VIEW mv AS SELECT body FROM t;",
        "SELECT 1",
        b'T',
    );
    expect_tag(&mut stream, "COMMIT;", "COMMIT", b'I');
    assert_eq!(count_rows(&mut stream, "mv"), 1);

    // 同じ Tx で 2 つ目の CREATE は未対応（DDL を積んだ後。受け皿 #3533）のため、別の Tx で作る。
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(
        &mut stream,
        "CREATE MATERIALIZED VIEW mv_nd AS SELECT body FROM t WITH NO DATA;",
        "CREATE MATERIALIZED VIEW",
        b'T',
    );
    expect_tag(&mut stream, "COMMIT;", "COMMIT", b'I');

    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(
        &mut stream,
        "REFRESH MATERIALIZED VIEW mv;",
        "REFRESH MATERIALIZED VIEW",
        b'T',
    );
    expect_tag(&mut stream, "COMMIT;", "COMMIT", b'I');

    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(
        &mut stream,
        "DROP MATERIALIZED VIEW mv_nd;",
        "DROP MATERIALIZED VIEW",
        b'T',
    );
    expect_tag(&mut stream, "ROLLBACK;", "ROLLBACK", b'I');
    // ROLLBACK では消えていない（再度作成すると重複）。
    expect_error(
        &mut stream,
        "CREATE MATERIALIZED VIEW mv_nd AS SELECT body FROM t;",
        "42P07",
        b'I',
    );
}

/// ROLLBACK では作成した matview が残らない。
#[test]
fn psql_style_transaction_rolls_back_create() {
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    seed(&mut stream);
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(
        &mut stream,
        "CREATE MATERIALIZED VIEW mv AS SELECT body FROM t;",
        "SELECT 1",
        b'T',
    );
    expect_tag(&mut stream, "ROLLBACK;", "ROLLBACK", b'I');
    expect_error(&mut stream, "SELECT body FROM mv LIMIT 1;", "42P01", b'I');
}

/// 暗黙 Tx: `INSERT; REFRESH` は 1 メッセージで原子的に反映され、後続の文の失敗では両方ロールバックされる。
#[test]
fn implicit_transaction_is_atomic() {
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    seed(&mut stream);
    expect_tag(
        &mut stream,
        "CREATE MATERIALIZED VIEW mv AS SELECT body FROM t;",
        "SELECT 1",
        b'I',
    );
    send_simple_query(
        &mut stream,
        "INSERT INTO t (id, body) VALUES (2, 'b') USING OPERATION_ID 'mv-imp-1'; \
         REFRESH MATERIALIZED VIEW mv",
    );
    assert_eq!(read_command_complete(&mut stream), "INSERT 0 1");
    assert_eq!(
        read_command_complete(&mut stream),
        "REFRESH MATERIALIZED VIEW"
    );
    assert_eq!(read_ready_for_query_status(&mut stream), b'I');
    assert_eq!(count_rows(&mut stream, "mv"), 2);

    // 後続の文が失敗すれば、INSERT も REFRESH もロールバックされる。
    send_simple_query(
        &mut stream,
        "INSERT INTO t (id, body) VALUES (3, 'c') USING OPERATION_ID 'mv-imp-2'; \
         REFRESH MATERIALIZED VIEW mv; \
         SELECT body FROM no_such_table LIMIT 1",
    );
    assert_eq!(read_command_complete(&mut stream), "INSERT 0 1");
    assert_eq!(
        read_command_complete(&mut stream),
        "REFRESH MATERIALIZED VIEW"
    );
    expect_error_response_with_sqlstate(&mut stream, "42P01");
    assert_eq!(read_ready_for_query_status(&mut stream), b'I');
    assert_eq!(count_rows(&mut stream, "mv"), 2);
    assert_eq!(count_rows(&mut stream, "t"), 2);
}

/// 未対応の形（同じ Tx で表の DDL を積んだ後の CREATE）は `0A000` で、Tx は失敗状態になり ROLLBACK で戻る。
// tracked: #3533
#[test]
fn create_after_table_ddl_is_rejected_with_0a000() {
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    seed(&mut stream);
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(
        &mut stream,
        "CREATE TABLE side (note TEXT);",
        "CREATE TABLE",
        b'T',
    );
    expect_error(
        &mut stream,
        "CREATE MATERIALIZED VIEW mv AS SELECT body FROM t;",
        "0A000",
        b'E',
    );
    expect_tag(&mut stream, "ROLLBACK;", "ROLLBACK", b'I');
    expect_error(&mut stream, "SELECT body FROM mv LIMIT 1;", "42P01", b'I');
}
