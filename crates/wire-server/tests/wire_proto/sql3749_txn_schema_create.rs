//! 同じ明示 Tx の `CREATE SCHEMA s` 直後の `CREATE TABLE`・`CREATE TYPE` が wire 越しに受理されること
//! （SQL-80・TABLE-27 のポインタ、Issue #3749。親 #3700。設計記録: `docs/design/explicit-transaction.md` の
//! 「#3749 の実装記録」）を、生バイトの wire クライアントで検証する結合テスト。`sql3748_*` と同じ 3 接続の流儀
//! （alice・bob・carol）。psql 形（文末 `;`）の簡易クエリのコマンドタグと ReadyForQuery の状態、作成後の後続文の
//! 固定文言の `0A000`（Tx は `E`）、未コミットの SCHEMA・表が他テナントから見えないこと、ROLLBACK で残らないことを固定する。

use crate::common;
use crate::temp_db;

use std::net::TcpStream;
use std::sync::Arc;

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::storage::Storage;

use common::*;

fn new_core() -> (Arc<EngineCore>, temp_db::CleanupGuard) {
    let path = temp_db::unique_db_path("sql3749-txn-schema-create-wire");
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

/// 世界: 公開表 `t`（alice 2 行）。bob だけが同名の SCHEMA `s` と `s.t`（1 行）を持つ。
fn seed(alice: &mut TcpStream, bob: &mut TcpStream) {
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
    expect_tag(bob, "CREATE SCHEMA s;", "CREATE SCHEMA", b'I');
    expect_tag(
        bob,
        "CREATE TABLE s.t (id BIGINT PRIMARY KEY, body TEXT);",
        "CREATE TABLE",
        b'I',
    );
    expect_tag(
        bob,
        "INSERT INTO s.t (id, body) VALUES (1, 'bobs') USING OPERATION_ID 'b-seed';",
        "INSERT 0 1",
        b'I',
    );
}

/// psql 形の Tx: `CREATE SCHEMA` の後の `CREATE TABLE`・`CREATE TYPE`・その型を使う表が受理され、未コミットの間は
/// 他テナントからも自分の別セッションからも見えず（bob の `s.t` は bob の行のまま）、COMMIT の後に alice にだけ確定する。
/// 作成の後の SELECT は固定文言の `0A000` で Tx は `E`。
// tracked: #3700
#[test]
fn create_table_and_type_after_create_schema_over_the_wire() {
    let (core, _g) = new_core();
    let (mut alice, mut bob, mut carol) = connect_three(core);
    seed(&mut alice, &mut bob);

    expect_tag(&mut alice, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut alice, "CREATE SCHEMA s;", "CREATE SCHEMA", b'T');
    expect_tag(
        &mut alice,
        "CREATE TABLE s.t (id BIGINT PRIMARY KEY, body TEXT);",
        "CREATE TABLE",
        b'T',
    );
    expect_tag(
        &mut alice,
        "CREATE TYPE s.e AS ENUM ('a', 'b');",
        "CREATE TYPE",
        b'T',
    );
    expect_tag(
        &mut alice,
        "CREATE TABLE s.u (id BIGINT PRIMARY KEY, k s.e);",
        "CREATE TABLE",
        b'T',
    );
    // 未コミットの SCHEMA・表は別テナントから見えず、bob の `s.t` は bob の行のまま。
    assert_eq!(count_rows(&mut bob, "SELECT id FROM s.t LIMIT 100;"), 1);
    expect_error(&mut carol, "SELECT id FROM s.t;", "3F000", b'I');
    // 作成の後の読み取りは固定文言の `0A000`（`public` の同名の表へ落とさない）。
    expect_error(&mut alice, "SELECT id FROM t;", "0A000", b'E');
    expect_tag(&mut alice, "ROLLBACK;", "ROLLBACK", b'I');

    // ROLLBACK で SCHEMA も配下も残らない。
    expect_error(&mut alice, "SELECT id FROM s.t;", "3F000", b'I');
    assert_eq!(count_rows(&mut bob, "SELECT id FROM s.t LIMIT 100;"), 1);

    expect_tag(&mut alice, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut alice, "CREATE SCHEMA s;", "CREATE SCHEMA", b'T');
    expect_tag(
        &mut alice,
        "CREATE TABLE s.t (id BIGINT PRIMARY KEY, body TEXT);",
        "CREATE TABLE",
        b'T',
    );
    expect_tag(&mut alice, "COMMIT;", "COMMIT", b'I');
    assert_eq!(count_rows(&mut alice, "SELECT id FROM s.t LIMIT 100;"), 0);
    assert_eq!(count_rows(&mut alice, "SELECT id FROM t LIMIT 100;"), 2);
    assert_eq!(count_rows(&mut bob, "SELECT id FROM s.t LIMIT 100;"), 1);
}

/// 未修飾の作成は `search_path` の先頭の新しい SCHEMA へ作られ、`public` の同名の表へ落ちない。
#[test]
fn unqualified_create_goes_to_the_new_schema_over_the_wire() {
    let (core, _g) = new_core();
    let (mut alice, mut bob, _carol) = connect_three(core);
    seed(&mut alice, &mut bob);

    expect_tag(&mut alice, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut alice, "CREATE SCHEMA s;", "CREATE SCHEMA", b'T');
    expect_tag(&mut alice, "SET search_path = s, public;", "SET", b'T');
    expect_tag(
        &mut alice,
        "CREATE TABLE t (id BIGINT PRIMARY KEY, extra TEXT);",
        "CREATE TABLE",
        b'T',
    );
    expect_tag(&mut alice, "COMMIT;", "COMMIT", b'I');
    assert_eq!(count_rows(&mut alice, "SELECT id FROM s.t LIMIT 100;"), 0);
    // `public.t` は元の 2 行のまま（列も `body` のまま）。
    assert_eq!(
        count_rows(&mut alice, "SELECT id, body FROM public.t LIMIT 100;"),
        2
    );
}
