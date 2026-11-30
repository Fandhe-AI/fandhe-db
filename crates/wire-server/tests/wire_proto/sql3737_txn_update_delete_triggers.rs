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

// ---- 拡張クエリ（Parse / Bind / Describe / Execute / Sync）----

/// RowDescription（'T'）の本体から列名を取り出す。
fn row_desc_names(body: &[u8]) -> Vec<String> {
    let count = i16::from_be_bytes([body[0], body[1]]) as usize;
    let mut pos = 2usize;
    let mut names = Vec::new();
    for _ in 0..count {
        let nul = body[pos..].iter().position(|&b| b == 0).expect("nul");
        names.push(String::from_utf8_lossy(&body[pos..pos + nul]).into_owned());
        pos += nul + 1 + 4 + 2 + 4 + 2 + 4 + 2;
    }
    names
}

/// Parse → Bind → Describe（ポータル）→ Execute → Sync を 1 文ぶん行い、
/// `(Describe の列名。行を返さない文は None, DataRow の数, コマンドタグ)` を返す。`ReadyForQuery` の状態も確認する。
fn ext_run_describing(stream: &mut TcpStream, sql: &str) -> (Option<Vec<String>>, usize, String) {
    send_length_prefixed_message(stream, b'P', &parse_body("", sql, 0));
    send_length_prefixed_message(stream, b'B', &bind_body("", ""));
    send_length_prefixed_message(stream, b'D', b"P\0");
    send_length_prefixed_message(stream, b'E', &execute_body("", 0));
    send_length_prefixed_message(stream, b'S', b"");
    assert_eq!(read_message(stream).0, b'1', "ParseComplete: {sql}");
    assert_eq!(read_message(stream).0, b'2', "BindComplete: {sql}");
    let (kind, body) = read_message(stream);
    let described = match kind {
        b'T' => Some(row_desc_names(&body)),
        b'n' => None,
        other => panic!("unexpected Describe response {} for {sql}", other as char),
    };
    let mut rows = 0;
    let tag = loop {
        let (kind, body) = read_message(stream);
        match kind {
            b'D' => rows += 1,
            b'C' => break String::from_utf8_lossy(&body[..body.len() - 1]).into_owned(),
            other => panic!("unexpected message {} for {sql}", other as char),
        }
    };
    assert_eq!(read_message(stream).0, b'Z');
    (described, rows, tag)
}

/// 拡張クエリの Execute が失敗したとき: ParseComplete・BindComplete の後に ErrorResponse、Sync の後の
/// `ReadyForQuery` の状態を返す。
fn ext_run_failing(stream: &mut TcpStream, sql: &str, sqlstate: &str) -> u8 {
    send_length_prefixed_message(stream, b'P', &parse_body("", sql, 0));
    send_length_prefixed_message(stream, b'B', &bind_body("", ""));
    send_length_prefixed_message(stream, b'E', &execute_body("", 0));
    send_length_prefixed_message(stream, b'S', b"");
    assert_eq!(read_message(stream).0, b'1');
    assert_eq!(read_message(stream).0, b'2');
    expect_error_response_with_sqlstate(stream, sqlstate);
    read_ready_for_query_status(stream)
}

/// 拡張クエリの Execute: DDL の後の UPDATE・DELETE（`RETURNING` つき・なし）が Describe の列名・DataRow 数・タグどおりに
/// 通ってトリガが発火し、ROLLBACK で痕跡が残らず、COMMIT の後にだけ確定する。
#[test]
fn extended_update_and_delete_fire_triggers_after_ddl() {
    let (core, _guard) = new_core();
    let (mut alice, mut bob) = connect_two(core);
    seed(&mut alice);
    expect_tag(&mut alice, "BEGIN;", "BEGIN", b'T');
    expect_tag(
        &mut alice,
        "ALTER TABLE audit ADD COLUMN z INTEGER;",
        "ALTER TABLE",
        b'T',
    );
    let (d, rows, tag) = ext_run_describing(&mut alice, "UPDATE s.t SET v = 10 RETURNING id, v");
    assert_eq!(d, Some(vec!["id".to_string(), "v".to_string()]));
    assert_eq!((rows, tag.as_str()), (2, "UPDATE 2"));
    let (d, rows, tag) =
        ext_run_describing(&mut alice, "DELETE FROM s.t WHERE id = 2 RETURNING id");
    assert_eq!(d, Some(vec!["id".to_string()]));
    assert_eq!((rows, tag.as_str()), (1, "DELETE 1"));
    let (d, rows, tag) = ext_run_describing(&mut alice, "UPDATE s.t SET v = 11 WHERE id = 1");
    assert_eq!((d, rows, tag.as_str()), (None, 0, "UPDATE 1"));
    // 発火: UPDATE 2 行 + DELETE 1 行 + UPDATE 1 行。
    assert_eq!(count_rows(&mut alice, "audit"), 4);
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
    let (_, _, tag) = ext_run_describing(&mut alice, "DELETE FROM s.t WHERE id = 1");
    assert_eq!(tag, "DELETE 1");
    expect_tag(&mut alice, "COMMIT;", "COMMIT", b'I');
    assert_eq!(count_rows(&mut alice, "audit"), 1);
    assert_eq!(count_rows(&mut alice, "s.t"), 1);
}

/// 拡張クエリの Execute の失敗（トリガ本体の `23505`）は ErrorResponse の後の `ReadyForQuery` が失敗状態（'E'）で、
/// 先に発火した行の効果も残らない。ROLLBACK で復帰できる。
#[test]
fn extended_failure_in_a_trigger_body_fails_the_transaction_without_residue() {
    let (core, _guard) = new_core();
    let (mut alice, _bob) = connect_two(core);
    seed(&mut alice);
    for sql in [
        "CREATE TABLE uq (id BIGINT PRIMARY KEY);",
        "INSERT INTO uq (id) VALUES (1) USING OPERATION_ID 'uq1';",
        "CREATE FUNCTION bad() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO uq (id) VALUES (1); RETURN NEW; END $$;",
        "CREATE TRIGGER g_bad AFTER UPDATE ON s.t FOR EACH ROW WHEN (NEW.id = 2) EXECUTE FUNCTION bad();",
    ] {
        send_simple_query(&mut alice, sql);
        let _ = read_command_complete(&mut alice);
        assert_eq!(read_ready_for_query_status(&mut alice), b'I', "{sql}");
    }
    expect_tag(&mut alice, "BEGIN;", "BEGIN", b'T');
    expect_tag(
        &mut alice,
        "ALTER TABLE audit ADD COLUMN z INTEGER;",
        "ALTER TABLE",
        b'T',
    );
    // id = 1 の g_u が発火した後、id = 2 の g_bad が失敗する。
    assert_eq!(
        ext_run_failing(&mut alice, "UPDATE s.t SET v = 20", "23505"),
        b'E'
    );
    expect_error(&mut alice, "SELECT id FROM s.t LIMIT 1;", "25P02", b'E');
    expect_tag(&mut alice, "ROLLBACK;", "ROLLBACK", b'I');
    assert_eq!(count_rows(&mut alice, "audit"), 0);
    assert_eq!(count_rows(&mut alice, "s.t"), 2);
}
