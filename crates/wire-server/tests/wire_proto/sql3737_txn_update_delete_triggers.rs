//! DDL を積んだ Tx の `UPDATE`・`DELETE` がトリガを発火させること（SQL-80・TABLE-45 のポインタ、Issue #3737。
//! 設計記録: `docs/design/explicit-transaction.md`「#3737 の実装記録」）を、生バイトの wire クライアント越しに検証する
//! 結合テスト。psql 形（1 メッセージ 1 文・文末 `;`）の BEGIN → DDL → UPDATE／DELETE → COMMIT／ROLLBACK と、
//! 複数文メッセージの暗黙 Tx（後続の失敗で全体を巻き戻す）、別テナントからの不可視を固定する。
//! `sql80_txn_table_ddl.rs`（wire 層）と同じ流儀。

use crate::common;
use crate::temp_db;

use std::net::TcpStream;
use std::sync::Arc;

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::storage::Storage;

use common::*;

fn new_core() -> (Arc<EngineCore>, temp_db::CleanupGuard) {
    let path = temp_db::unique_db_path("sql3737-txn-update-delete-wire");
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

/// alice の世界: SCHEMA `s` の表 `s.t` に UPDATE・DELETE の行トリガがあり、発火のたびに監査表 `audit` へ 1 行入れる。
fn seed(alice: &mut TcpStream) {
    for sql in [
        "CREATE SCHEMA s;",
        "CREATE TABLE audit (id BIGINT, tg TEXT);",
        "CREATE TABLE s.t (id BIGINT PRIMARY KEY, v INTEGER);",
        "INSERT INTO s.t (id, v) VALUES (1, 1) USING OPERATION_ID 'w1';",
        "INSERT INTO s.t (id, v) VALUES (2, 2) USING OPERATION_ID 'w2';",
        "CREATE FUNCTION rec() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO audit (id, tg) VALUES (1, TG_OP); RETURN NULL; END $$;",
        "CREATE TRIGGER g_u AFTER UPDATE ON s.t FOR EACH ROW EXECUTE FUNCTION rec();",
        "CREATE TRIGGER g_d AFTER DELETE ON s.t FOR EACH ROW EXECUTE FUNCTION rec();",
    ] {
        send_simple_query(alice, sql);
        let _ = read_command_complete(alice);
        assert_eq!(read_ready_for_query_status(alice), b'I', "{sql}");
    }
}

/// psql 形の Tx: DDL の後の UPDATE・DELETE がコマンドタグどおりに通ってトリガが発火し、COMMIT の前は他テナントから
/// 見えず、ROLLBACK で痕跡が残らない。COMMIT の後にだけ確定する。
#[test]
fn update_and_delete_fire_triggers_after_ddl_over_the_wire() {
    let (core, _guard) = new_core();
    let (mut alice, mut bob) = connect_two(core);
    seed(&mut alice);
    // ROLLBACK: 発火の効果も対象表の変更も残らない。
    expect_tag(&mut alice, "BEGIN;", "BEGIN", b'T');
    expect_tag(
        &mut alice,
        "ALTER TABLE audit ADD COLUMN z INTEGER;",
        "ALTER TABLE",
        b'T',
    );
    expect_tag(&mut alice, "UPDATE s.t SET v = 10;", "UPDATE 2", b'T');
    expect_tag(
        &mut alice,
        "DELETE FROM s.t WHERE id = 2;",
        "DELETE 1",
        b'T',
    );
    assert_eq!(count_rows(&mut alice, "audit"), 3);
    assert_eq!(count_rows(&mut alice, "s.t"), 1);
    // 別テナントには見えない（bob は SCHEMA `s` を持たない）。
    expect_error(&mut bob, "SELECT id FROM s.t LIMIT 1;", "3F000", b'I');
    expect_tag(&mut alice, "ROLLBACK;", "ROLLBACK", b'I');
    assert_eq!(count_rows(&mut alice, "audit"), 0);
    assert_eq!(count_rows(&mut alice, "s.t"), 2);
    // COMMIT: 確定する。
    expect_tag(&mut alice, "BEGIN;", "BEGIN", b'T');
    expect_tag(
        &mut alice,
        "ALTER TABLE audit ADD COLUMN z INTEGER;",
        "ALTER TABLE",
        b'T',
    );
    expect_tag(
        &mut alice,
        "UPDATE s.t SET v = 10 WHERE id = 1;",
        "UPDATE 1",
        b'T',
    );
    expect_tag(&mut alice, "COMMIT;", "COMMIT", b'I');
    assert_eq!(count_rows(&mut alice, "audit"), 1);
    // 同一テナントの別接続ではなく、他テナントの接続からは alice の表・監査表の行が見えない。
    expect_error(&mut bob, "SELECT id FROM s.t LIMIT 1;", "3F000", b'I');
}

/// 複数文メッセージ（暗黙 Tx）: DDL の後の UPDATE が発火し、後続の文の失敗でメッセージ全体（DDL・発火の効果）が
/// 巻き戻る。
#[test]
fn implicit_transaction_rolls_back_fired_triggers_with_the_failing_message() {
    let (core, _guard) = new_core();
    let (mut alice, _bob) = connect_two(core);
    seed(&mut alice);
    send_simple_query(
        &mut alice,
        "ALTER TABLE audit ADD COLUMN z INTEGER; UPDATE s.t SET v = 10; SELECT nope FROM s.t;",
    );
    assert_eq!(read_command_complete(&mut alice), "ALTER TABLE");
    assert_eq!(read_command_complete(&mut alice), "UPDATE 2");
    expect_error_response_with_sqlstate(&mut alice, "42703");
    assert_eq!(read_ready_for_query_status(&mut alice), b'I');
    assert_eq!(count_rows(&mut alice, "audit"), 0);
    // 失敗したメッセージの DDL（z 列）も残らない。
    expect_error(
        &mut alice,
        "INSERT INTO audit (id, tg, z) VALUES (1, 'x', 1) USING OPERATION_ID 'z1';",
        "42703",
        b'I',
    );
}
