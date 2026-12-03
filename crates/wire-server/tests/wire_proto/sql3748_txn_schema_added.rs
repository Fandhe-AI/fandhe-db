//! 空の SCHEMA を足しただけの明示 Tx（`BEGIN; CREATE SCHEMA s; ...`）の後続文が wire 越しに受理されること
//! （SQL-80・TABLE-27 のポインタ、Issue #3748。親 #3700。設計記録: `docs/design/explicit-transaction.md` の
//! 「#3748 の実装記録」）を、生バイトの wire クライアントで検証する結合テスト。`sql3982_*` と同じ 3 接続の流儀
//! （alice・bob・carol）。psql 形（文末 `;`）の簡易クエリのコマンドタグと ReadyForQuery の状態、新 SCHEMA 配下の名前の
//! `42P01`、`current_schema()` の固定文言の `0A000`、別テナントから未コミットの変更が見えないことを固定する。

use crate::common;
use crate::temp_db;

use std::net::TcpStream;
use std::sync::Arc;

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::storage::Storage;

use common::*;

fn new_core() -> (Arc<EngineCore>, temp_db::CleanupGuard) {
    let path = temp_db::unique_db_path("sql3748-txn-schema-added-wire");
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

fn connect_three(core: Arc<EngineCore>) -> (TcpStream, TcpStream, TcpStream) {
    let users_path = write_user_store_file(&[
        ("alice", "tenant-a", "correct-horse"),
        ("bob", "tenant-b", "battery-staple"),
        ("carol", "tenant-c", "staple-battery"),
    ]);
    let addr = spawn_server_with_engine_ddl_users(&users_path, core, &["alice", "bob", "carol"]);
    (
        authenticate_to_ready_for_query(addr, "alice", "correct-horse"),
        authenticate_to_ready_for_query(addr, "bob", "battery-staple"),
        authenticate_to_ready_for_query(addr, "carol", "staple-battery"),
    )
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

fn count_rows(stream: &mut TcpStream, sql: &str) -> usize {
    send_simple_query(stream, sql);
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

/// 世界: 公開表 `t`（alice 2 行・bob 1 行・carol 1 行。行はテナントごと）。bob だけが同名の SCHEMA `s` と `s.t` を持つ。
fn seed(alice: &mut TcpStream, bob: &mut TcpStream, carol: &mut TcpStream) {
    expect_tag(
        alice,
        "CREATE TABLE t (id BIGINT PRIMARY KEY, body TEXT);",
        "CREATE TABLE",
        b'I',
    );
    expect_tag(
        alice,
        "INSERT INTO t (id, body) VALUES (1, 'a'), (2, 'b') USING OPERATION_ID 'a-seed';",
        "INSERT 0 2",
        b'I',
    );
    expect_tag(
        bob,
        "INSERT INTO t (id, body) VALUES (1, 'bob') USING OPERATION_ID 'b-seed';",
        "INSERT 0 1",
        b'I',
    );
    expect_tag(
        carol,
        "INSERT INTO t (id, body) VALUES (1, 'carol') USING OPERATION_ID 'c-seed';",
        "INSERT 0 1",
        b'I',
    );
    expect_tag(bob, "CREATE SCHEMA s;", "CREATE SCHEMA", b'I');
    expect_tag(
        bob,
        "CREATE TABLE s.t (id BIGINT PRIMARY KEY, body TEXT);",
        "CREATE TABLE",
        b'I',
    );
}

/// psql 形の Tx: `CREATE SCHEMA` の後の SELECT・DML が受理され、未コミットの変更は他テナントから見えず、COMMIT の後に
/// alice にだけ確定する。新 SCHEMA 配下の名前は `42P01`（bob の `s.t` へは解決されない）で、Tx は `E` になる。
#[test]
fn schema_added_tx_accepts_select_and_dml_over_the_wire() {
    let (core, _g) = new_core();
    let (mut alice, mut bob, mut carol) = connect_three(core);
    seed(&mut alice, &mut bob, &mut carol);

    expect_tag(&mut alice, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut alice, "CREATE SCHEMA s;", "CREATE SCHEMA", b'T');
    expect_tag(&mut alice, "SET search_path = s, public;", "SET", b'T');
    assert_eq!(count_rows(&mut alice, "SELECT id FROM t LIMIT 100;"), 2);
    expect_tag(
        &mut alice,
        "INSERT INTO t (id, body) VALUES (3, 'c') USING OPERATION_ID 'a-w1';",
        "INSERT 0 1",
        b'T',
    );
    expect_tag(
        &mut alice,
        "UPDATE t SET body = 'u' WHERE id = 1;",
        "UPDATE 1",
        b'T',
    );
    expect_tag(&mut alice, "DELETE FROM t WHERE id = 2;", "DELETE 1", b'T');
    assert_eq!(count_rows(&mut alice, "SELECT id FROM t LIMIT 100;"), 2);

    // 別テナントから未コミットの変更は見えない（bob・carol は自分の行だけ）。
    assert_eq!(count_rows(&mut bob, "SELECT id FROM t LIMIT 100;"), 1);
    assert_eq!(count_rows(&mut carol, "SELECT id FROM t LIMIT 100;"), 1);
    assert_eq!(count_rows(&mut bob, "SELECT id FROM s.t LIMIT 100;"), 0);

    expect_tag(&mut alice, "COMMIT;", "COMMIT", b'I');
    assert_eq!(count_rows(&mut alice, "SELECT id FROM t LIMIT 100;"), 2);
    assert_eq!(count_rows(&mut bob, "SELECT id FROM t LIMIT 100;"), 1);
    assert_eq!(count_rows(&mut carol, "SELECT id FROM t LIMIT 100;"), 1);
}

/// `ROLLBACK` で行も SCHEMA も残らない。新 SCHEMA 配下の名前は `42P01` で Tx は `E`。`current_schema()` は固定文言の
/// `0A000`（確定済みの古い答えを返さない）。
// tracked: #3700
#[test]
fn schema_added_tx_rolls_back_and_rejects_unwired_reads() {
    let (core, _g) = new_core();
    let (mut alice, mut bob, mut carol) = connect_three(core);
    seed(&mut alice, &mut bob, &mut carol);

    expect_tag(&mut alice, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut alice, "CREATE SCHEMA s;", "CREATE SCHEMA", b'T');
    expect_tag(
        &mut alice,
        "INSERT INTO t (id, body) VALUES (3, 'c') USING OPERATION_ID 'a-w2';",
        "INSERT 0 1",
        b'T',
    );
    expect_error(&mut alice, "SELECT id FROM s.t;", "42P01", b'E');
    expect_tag(&mut alice, "ROLLBACK;", "ROLLBACK", b'I');
    assert_eq!(count_rows(&mut alice, "SELECT id FROM t LIMIT 100;"), 2);
    // 取り消した SCHEMA は無い（bob の `s` は alice からは見えない）。
    expect_error(&mut alice, "SELECT id FROM s.t;", "3F000", b'I');

    expect_tag(&mut alice, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut alice, "CREATE SCHEMA s;", "CREATE SCHEMA", b'T');
    expect_error(&mut alice, "SELECT current_schema();", "0A000", b'E');
    expect_tag(&mut alice, "ROLLBACK;", "ROLLBACK", b'I');
    assert_eq!(count_rows(&mut bob, "SELECT id FROM s.t LIMIT 100;"), 0);
    assert_eq!(count_rows(&mut carol, "SELECT id FROM t LIMIT 100;"), 1);
}
