//! DDL を積んだ Tx の `TRUNCATE` が文トリガを発火させること（SQL-80・TABLE-45 のポインタ、Issue #3738。
//! 設計記録: `docs/design/explicit-transaction.md`「#3738 の実装記録」）を、生バイトの wire クライアント越しに検証する
//! 結合テスト。psql 形（1 メッセージ 1 文・文末 `;`）の BEGIN → DDL → TRUNCATE → COMMIT／ROLLBACK のタグ、
//! 複数文メッセージの暗黙 Tx の巻き戻し、拡張クエリ（Parse・Bind・Execute）、別テナントからの不可視を固定する。
//! `sql3737_txn_update_delete_triggers.rs`（wire 層）と同じ流儀。

use crate::common;
use crate::temp_db;

use std::net::TcpStream;
use std::sync::Arc;

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::storage::Storage;

use common::*;

fn new_core() -> (Arc<EngineCore>, temp_db::CleanupGuard) {
    let path = temp_db::unique_db_path("sql3738-txn-truncate-wire");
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

/// alice の世界: SCHEMA `s` の表 `s.t`（2 行）に TRUNCATE の文トリガがあり、発火のたびに監査表 `audit` へ 1 行入れる。
fn seed(alice: &mut TcpStream) {
    for sql in [
        "CREATE SCHEMA s;",
        "CREATE TABLE audit (id BIGINT, tg TEXT);",
        "CREATE TABLE s.t (id BIGINT PRIMARY KEY, v INTEGER);",
        "INSERT INTO s.t (id, v) VALUES (1, 1) USING OPERATION_ID 'w1';",
        "INSERT INTO s.t (id, v) VALUES (2, 2) USING OPERATION_ID 'w2';",
        "CREATE FUNCTION rec() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO audit (id, tg) VALUES (1, TG_OP); RETURN NULL; END $$;",
        "CREATE TRIGGER g_b BEFORE TRUNCATE ON s.t FOR EACH STATEMENT EXECUTE FUNCTION rec();",
        "CREATE TRIGGER g_a AFTER TRUNCATE ON s.t FOR EACH STATEMENT EXECUTE FUNCTION rec();",
    ] {
        send_simple_query(alice, sql);
        let _ = read_command_complete(alice);
        assert_eq!(read_ready_for_query_status(alice), b'I', "{sql}");
    }
}

const ADD_Z: &str = "ALTER TABLE audit ADD COLUMN z INTEGER;";

/// psql 形の Tx: DDL の後の TRUNCATE が `TRUNCATE TABLE` のタグで通ってトリガが 2 回（BEFORE・AFTER）発火し、COMMIT の前は
/// 他テナントから見えず、ROLLBACK で痕跡が残らない。COMMIT の後にだけ確定する。
#[test]
fn truncate_fires_statement_triggers_after_ddl_over_the_wire() {
    let (core, _guard) = new_core();
    let (mut alice, mut bob) = connect_two(core);
    seed(&mut alice);
    expect_tag(&mut alice, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut alice, ADD_Z, "ALTER TABLE", b'T');
    expect_tag(&mut alice, "TRUNCATE s.t;", "TRUNCATE TABLE", b'T');
    assert_eq!(count_rows(&mut alice, "audit"), 2);
    assert_eq!(count_rows(&mut alice, "s.t"), 0);
    expect_error(&mut bob, "SELECT id FROM s.t LIMIT 1;", "3F000", b'I');
    expect_tag(&mut alice, "ROLLBACK;", "ROLLBACK", b'I');
    assert_eq!(count_rows(&mut alice, "audit"), 0);
    assert_eq!(count_rows(&mut alice, "s.t"), 2);
    // COMMIT: 確定する。
    expect_tag(&mut alice, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut alice, ADD_Z, "ALTER TABLE", b'T');
    expect_tag(&mut alice, "TRUNCATE s.t;", "TRUNCATE TABLE", b'T');
    expect_tag(&mut alice, "COMMIT;", "COMMIT", b'I');
    assert_eq!(count_rows(&mut alice, "audit"), 2);
    assert_eq!(count_rows(&mut alice, "s.t"), 0);
    expect_error(&mut bob, "SELECT id FROM s.t LIMIT 1;", "3F000", b'I');
}

/// 複数文メッセージ（暗黙 Tx）: DDL の後の TRUNCATE が発火し、後続の文の失敗でメッセージ全体が巻き戻る。
#[test]
fn implicit_transaction_rolls_back_a_fired_truncate_with_the_failing_message() {
    let (core, _guard) = new_core();
    let (mut alice, _bob) = connect_two(core);
    seed(&mut alice);
    send_simple_query(
        &mut alice,
        "ALTER TABLE audit ADD COLUMN z INTEGER; TRUNCATE s.t; SELECT nope FROM s.t;",
    );
    assert_eq!(read_command_complete(&mut alice), "ALTER TABLE");
    assert_eq!(read_command_complete(&mut alice), "TRUNCATE TABLE");
    expect_error_response_with_sqlstate(&mut alice, "42703");
    assert_eq!(read_ready_for_query_status(&mut alice), b'I');
    assert_eq!(count_rows(&mut alice, "audit"), 0);
    assert_eq!(count_rows(&mut alice, "s.t"), 2);
}

/// 拡張クエリ（Parse → Bind → Execute → Sync）の TRUNCATE も発火し、ROLLBACK で痕跡が残らない。
#[test]
fn extended_truncate_fires_statement_triggers_after_ddl() {
    let (core, _guard) = new_core();
    let (mut alice, _bob) = connect_two(core);
    seed(&mut alice);
    expect_tag(&mut alice, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut alice, ADD_Z, "ALTER TABLE", b'T');
    send_length_prefixed_message(&mut alice, b'P', &parse_body("", "TRUNCATE s.t", 0));
    send_length_prefixed_message(&mut alice, b'B', &bind_body("", ""));
    send_length_prefixed_message(&mut alice, b'E', &execute_body("", 0));
    send_length_prefixed_message(&mut alice, b'S', b"");
    assert_eq!(read_message(&mut alice).0, b'1');
    assert_eq!(read_message(&mut alice).0, b'2');
    let (kind, body) = read_message(&mut alice);
    assert_eq!(kind, b'C');
    assert_eq!(&body[..body.len() - 1], b"TRUNCATE TABLE");
    assert_eq!(read_message(&mut alice).0, b'Z');
    assert_eq!(count_rows(&mut alice, "audit"), 2);
    assert_eq!(count_rows(&mut alice, "s.t"), 0);
    expect_tag(&mut alice, "ROLLBACK;", "ROLLBACK", b'I');
    assert_eq!(count_rows(&mut alice, "audit"), 0);
    assert_eq!(count_rows(&mut alice, "s.t"), 2);
}

/// 巻き戻し（psql 形）: DDL の前の `SAVEPOINT` への `ROLLBACK TO` は DDL（`audit.z`）とともに `TRUNCATE`（行・発火）を戻し、
/// 同じ DDL を積み直せる（戻っていなければ「既にある」で失敗する）。DDL の後の `SAVEPOINT` への `ROLLBACK TO` は
/// `TRUNCATE` だけを戻す。いずれも COMMIT の後に 1 回分だけ確定する。
#[test]
fn rollback_to_savepoints_around_ddl_undoes_the_truncate_over_the_wire() {
    let (core, _guard) = new_core();
    let (mut alice, _bob) = connect_two(core);
    seed(&mut alice);
    // DDL の前の SAVEPOINT。
    expect_tag(&mut alice, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut alice, "SAVEPOINT sp;", "SAVEPOINT", b'T');
    expect_tag(&mut alice, ADD_Z, "ALTER TABLE", b'T');
    expect_tag(&mut alice, "TRUNCATE s.t;", "TRUNCATE TABLE", b'T');
    assert_eq!(count_rows(&mut alice, "audit"), 2);
    expect_tag(&mut alice, "ROLLBACK TO sp;", "ROLLBACK", b'T');
    assert_eq!(count_rows(&mut alice, "audit"), 0);
    assert_eq!(count_rows(&mut alice, "s.t"), 2);
    // 戻した後の積み直し（`z` が戻っていなければここで失敗する）。
    expect_tag(&mut alice, ADD_Z, "ALTER TABLE", b'T');
    expect_tag(&mut alice, "TRUNCATE s.t;", "TRUNCATE TABLE", b'T');
    expect_tag(&mut alice, "COMMIT;", "COMMIT", b'I');
    assert_eq!(count_rows(&mut alice, "audit"), 2);
    assert_eq!(count_rows(&mut alice, "s.t"), 0);
    // DDL の後の SAVEPOINT（`z` は確定済みなので、この Tx の DDL は別の列にする）。
    expect_tag(&mut alice, "BEGIN;", "BEGIN", b'T');
    expect_tag(
        &mut alice,
        "ALTER TABLE audit ADD COLUMN y INTEGER;",
        "ALTER TABLE",
        b'T',
    );
    expect_tag(&mut alice, "SAVEPOINT sp;", "SAVEPOINT", b'T');
    expect_tag(
        &mut alice,
        "INSERT INTO s.t (id, v) VALUES (5, 5) USING OPERATION_ID 'w5';",
        "INSERT 0 1",
        b'T',
    );
    expect_tag(&mut alice, "TRUNCATE s.t;", "TRUNCATE TABLE", b'T');
    assert_eq!(count_rows(&mut alice, "audit"), 4);
    expect_tag(&mut alice, "ROLLBACK TO sp;", "ROLLBACK", b'T');
    assert_eq!(count_rows(&mut alice, "audit"), 2);
    assert_eq!(count_rows(&mut alice, "s.t"), 0);
    expect_tag(&mut alice, "ROLLBACK;", "ROLLBACK", b'I');
    assert_eq!(count_rows(&mut alice, "audit"), 2);
}

/// 失敗した `TRUNCATE`（存在しない表）は psql 形の Tx を `E`（失敗）にし、後続は `25P02`。`ROLLBACK TO` で `T` へ復帰し、
/// 部分適用（発火の記録・行の削除）を残さず、続く `TRUNCATE` は 1 回分だけ通る。
#[test]
fn failed_truncate_after_ddl_recovers_with_rollback_to_over_the_wire() {
    let (core, _guard) = new_core();
    let (mut alice, _bob) = connect_two(core);
    seed(&mut alice);
    expect_tag(&mut alice, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut alice, ADD_Z, "ALTER TABLE", b'T');
    expect_tag(&mut alice, "SAVEPOINT sp;", "SAVEPOINT", b'T');
    expect_error(&mut alice, "TRUNCATE s.t, s.missing;", "42P01", b'E');
    expect_error(&mut alice, "TRUNCATE s.t;", "25P02", b'E');
    expect_tag(&mut alice, "ROLLBACK TO sp;", "ROLLBACK", b'T');
    assert_eq!(count_rows(&mut alice, "audit"), 0);
    assert_eq!(count_rows(&mut alice, "s.t"), 2);
    expect_tag(&mut alice, "TRUNCATE s.t;", "TRUNCATE TABLE", b'T');
    expect_tag(&mut alice, "COMMIT;", "COMMIT", b'I');
    assert_eq!(count_rows(&mut alice, "audit"), 2);
    assert_eq!(count_rows(&mut alice, "s.t"), 0);
}
