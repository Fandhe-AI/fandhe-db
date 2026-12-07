//! DDL 済みの Tx の `current_schema()` と `42P01` の表示名を wire 越しに固定する（SQL-80・TABLE-27 のポインタ、
//! Issue #4037。親 #3700）。alice・bob・carol の 3 接続で、他テナントの同名 SCHEMA が値にも文言にも現れないことも確かめる。

use crate::common;
use crate::temp_db;

use std::net::TcpStream;
use std::sync::Arc;

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::storage::Storage;

use common::*;

fn setup() -> (TcpStream, TcpStream, TcpStream, temp_db::CleanupGuard) {
    let path = temp_db::unique_db_path("sql4037-txn-schema-fn-wire");
    let guard = temp_db::CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    let core = Arc::new(EngineCore::from_storage(
        storage,
        Box::new(CpuScalarProvider),
    ));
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
        guard,
    )
}

fn tag(stream: &mut TcpStream, sql: &str, tag: &str, status: u8) {
    send_simple_query(stream, sql);
    assert_eq!(read_command_complete(stream), tag, "{sql}");
    assert_eq!(read_ready_for_query_status(stream), status, "{sql}");
}

/// 1 列 1 行の問い合わせの値と ReadyForQuery の状態。
fn one_value(stream: &mut TcpStream, sql: &str) -> (Option<String>, u8) {
    send_simple_query(stream, sql);
    let _ = read_row_description(stream);
    let row = read_data_row(stream);
    let _ = read_command_complete(stream);
    (
        row.into_iter().next().flatten(),
        read_ready_for_query_status(stream),
    )
}

/// 新しい SCHEMA を `search_path` の先頭へ置くと `current_schema()` が `s` を返し、Tx は `T` のまま。取り消した後は
/// 現れない。bob が同名の SCHEMA を持っていても値は変わらない。
#[test]
fn current_schema_sees_the_schema_added_in_the_same_tx() {
    let (mut alice, mut bob, _carol, _g) = setup();
    tag(&mut bob, "CREATE SCHEMA s;", "CREATE SCHEMA", b'I');
    tag(&mut alice, "BEGIN;", "BEGIN", b'T');
    tag(&mut alice, "CREATE SCHEMA s;", "CREATE SCHEMA", b'T');
    tag(&mut alice, "SET search_path = s, public;", "SET", b'T');
    assert_eq!(
        one_value(&mut alice, "SELECT current_schema();"),
        (Some("s".to_string()), b'T')
    );
    tag(&mut alice, "ROLLBACK;", "ROLLBACK", b'I');
    assert_eq!(
        one_value(&mut alice, "SELECT current_schema();"),
        (Some("public".to_string()), b'I')
    );
}

/// 新しい SCHEMA 配下の存在しない表は `42P01` で、文言は `s.nosuch`（内部キーを出さない）。Tx は `E`。
#[test]
fn undefined_table_under_the_new_schema_is_displayed_with_its_schema() {
    let (mut alice, _bob, _carol, _g) = setup();
    tag(&mut alice, "BEGIN;", "BEGIN", b'T');
    tag(&mut alice, "CREATE SCHEMA s;", "CREATE SCHEMA", b'T');
    send_simple_query(&mut alice, "SELECT id FROM s.nosuch;");
    expect_error_response_with_sqlstate_and_message(&mut alice, "42P01", "s.nosuch");
    assert_eq!(read_ready_for_query_status(&mut alice), b'E');
    tag(&mut alice, "ROLLBACK;", "ROLLBACK", b'I');
}

/// bob・carol の接続は、alice の未コミットの `s` を値としても存在としても見ない。
#[test]
fn other_tenants_never_see_the_uncommitted_schema() {
    let (mut alice, mut bob, mut carol, _g) = setup();
    tag(&mut alice, "BEGIN;", "BEGIN", b'T');
    tag(&mut alice, "CREATE SCHEMA s;", "CREATE SCHEMA", b'T');
    tag(&mut alice, "SET search_path = s, public;", "SET", b'T');
    assert_eq!(
        one_value(&mut alice, "SELECT current_schema();")
            .0
            .as_deref(),
        Some("s")
    );
    for stream in [&mut bob, &mut carol] {
        tag(stream, "SET search_path = s, public;", "SET", b'I');
        assert_eq!(
            one_value(stream, "SELECT current_schema();"),
            (Some("public".to_string()), b'I')
        );
    }
    tag(&mut alice, "ROLLBACK;", "ROLLBACK", b'I');
}
