//! `dropped` の Tx（表を DROP した明示 Tx）の `INSERT ... VALUES` がトリガを発火させること（SQL-80・TABLE-45 の
//! ポインタ、Issue #3770。設計記録: `docs/design/explicit-transaction.md`「#3770 の実装記録」）を、生バイトの
//! wire クライアント越しに検証する結合テスト。psql 形の BEGIN → DROP TABLE → INSERT → COMMIT／ROLLBACK と、
//! 複数文メッセージの暗黙 Tx の巻き戻し、別テナントからの不可視を固定する。`sql3737_txn_update_delete_triggers.rs`
//! と同じ流儀。

use crate::common;
use crate::temp_db;

use std::net::TcpStream;
use std::sync::Arc;

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::storage::Storage;

use common::*;

fn new_core() -> (Arc<EngineCore>, temp_db::CleanupGuard) {
    let path = temp_db::unique_db_path("sql3770-txn-dropped-insert-wire");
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

/// alice（tenant-a）と bob（tenant-b）の 2 接続を、同じ engine を共有するサーバーへ張る。
fn connect_two(core: Arc<EngineCore>) -> (TcpStream, TcpStream) {
    let users_path = write_user_store_file(&[
        ("alice", "tenant-a", "correct-horse"),
        ("bob", "tenant-b", "battery-staple"),
    ]);
    let addr = spawn_server_with_engine_ddl_users(&users_path, core, &["alice", "bob"]);
    (
        authenticate_to_ready_for_query(addr, "alice", "correct-horse"),
        authenticate_to_ready_for_query(addr, "bob", "battery-staple"),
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

/// `SELECT id FROM <table>` の行数。
fn count_rows(stream: &mut TcpStream, table: &str) -> usize {
    send_simple_query(stream, &format!("SELECT id FROM {table} LIMIT 100"));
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

/// alice の世界: public の `dx`（DROP 対象）と、SCHEMA `s` の表 `s.t` に INSERT の行トリガ（監査表 `audit` へ 1 行）。
fn seed(alice: &mut TcpStream) {
    for sql in [
        "CREATE SCHEMA s;",
        "CREATE TABLE dx (k INTEGER);",
        "CREATE TABLE audit (id BIGINT, tg TEXT);",
        "CREATE TABLE s.t (id BIGINT PRIMARY KEY, v INTEGER);",
        "CREATE FUNCTION rec() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO audit (id, tg) VALUES (NEW.id, TG_OP); RETURN NEW; END $$;",
        "CREATE TRIGGER g_i AFTER INSERT ON s.t FOR EACH ROW EXECUTE FUNCTION rec();",
    ] {
        send_simple_query(alice, sql);
        let _ = read_command_complete(alice);
        assert_eq!(read_ready_for_query_status(alice), b'I', "{sql}");
    }
}

/// psql 形の Tx: DROP の後の INSERT がコマンドタグどおりに通ってトリガが発火し、COMMIT の前は他テナントから見えず、
/// ROLLBACK で痕跡が残らない。COMMIT の後にだけ確定する。
#[test]
fn insert_fires_triggers_after_drop_over_the_wire() {
    let (core, _guard) = new_core();
    let (mut alice, mut bob) = connect_two(core);
    seed(&mut alice);
    expect_tag(&mut alice, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut alice, "DROP TABLE dx;", "DROP TABLE", b'T');
    expect_tag(
        &mut alice,
        "INSERT INTO s.t (id, v) VALUES (1, 1), (2, 2) USING OPERATION_ID 'w1';",
        "INSERT 0 2",
        b'T',
    );
    assert_eq!(count_rows(&mut alice, "audit"), 2);
    assert_eq!(count_rows(&mut alice, "s.t"), 2);
    expect_error(&mut bob, "SELECT id FROM s.t LIMIT 1;", "3F000", b'I');
    expect_tag(&mut alice, "ROLLBACK;", "ROLLBACK", b'I');
    assert_eq!(count_rows(&mut alice, "audit"), 0);
    assert_eq!(count_rows(&mut alice, "s.t"), 0);
    // COMMIT: 確定する。
    expect_tag(&mut alice, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut alice, "DROP TABLE dx;", "DROP TABLE", b'T');
    expect_tag(
        &mut alice,
        "INSERT INTO s.t (id, v) VALUES (3, 3) USING OPERATION_ID 'w2';",
        "INSERT 0 1",
        b'T',
    );
    expect_tag(&mut alice, "COMMIT;", "COMMIT", b'I');
    assert_eq!(count_rows(&mut alice, "audit"), 1);
    assert_eq!(count_rows(&mut alice, "s.t"), 1);
    expect_error(&mut bob, "SELECT id FROM s.t LIMIT 1;", "3F000", b'I');
}

/// 複数文メッセージ（暗黙 Tx）: DROP の後の INSERT が発火し、後続の文の失敗でメッセージ全体（DDL・発火の効果）が
/// 巻き戻る（`dx` も残る）。
#[test]
fn implicit_transaction_rolls_back_fired_triggers_with_the_failing_message() {
    let (core, _guard) = new_core();
    let (mut alice, _bob) = connect_two(core);
    seed(&mut alice);
    send_simple_query(
        &mut alice,
        "DROP TABLE dx; INSERT INTO s.t (id, v) VALUES (1, 1) USING OPERATION_ID 'w1'; SELECT nope FROM s.t;",
    );
    assert_eq!(read_command_complete(&mut alice), "DROP TABLE");
    assert_eq!(read_command_complete(&mut alice), "INSERT 0 1");
    expect_error_response_with_sqlstate(&mut alice, "42703");
    assert_eq!(read_ready_for_query_status(&mut alice), b'I');
    assert_eq!(count_rows(&mut alice, "audit"), 0);
    assert_eq!(count_rows(&mut alice, "s.t"), 0);
    // 巻き戻ったので `dx` は残っている（再度 DROP できる）。
    expect_tag(&mut alice, "DROP TABLE dx;", "DROP TABLE", b'I');
}
