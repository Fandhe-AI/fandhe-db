//! `dropped` の Tx（表を DROP した明示 Tx）の `INSERT ... SELECT`（`ON CONFLICT DO UPDATE` を含む）がトリガを発火させること
//! （SQL-80・TABLE-45 のポインタ、Issue #3982。設計記録: `docs/design/explicit-transaction.md`「#3982 の実装記録」）を、
//! 生バイトの wire クライアント越しに検証する結合テスト。`sql3770_txn_dropped_insert_triggers.rs`（`INSERT ... VALUES`・
//! 簡易クエリ・alice と bob）の流儀を、`INSERT ... SELECT`・拡張クエリ・3 テナント（alice・bob・carol。bob・carol は同じ公開表
//! `audit`・`src` に別の行を持つ）へ広げる。psql 形の簡易の COMMIT・ROLLBACK のタグ、暗黙 Tx の巻き戻し、拡張クエリの
//! 発火・失敗後の `E`（Failed）と、別テナントから未コミットの行・監査行が見えないことを固定する。

use crate::common;
use crate::temp_db;

use std::net::TcpStream;
use std::sync::Arc;

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::storage::Storage;

use common::*;

fn new_core() -> (Arc<EngineCore>, temp_db::CleanupGuard) {
    let path = temp_db::unique_db_path("sql3982-txn-dropped-insert-select-wire");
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

/// alice（tenant-a）・bob（tenant-b）・carol（tenant-c）の 3 接続を、同じ engine を共有するサーバーへ張る。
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

/// alice の世界: public の `dx`（DROP 対象）・元表 `src`（id 10・11）・監査表 `audit`、SCHEMA `s` の表 `s.t`（id 1 を持つ）に
/// INSERT・UPDATE の行トリガ（監査表へ 1 行）。bob・carol は公開表 `audit`・`src` に自分の行を持つ（`s` は alice だけ）。
fn seed(alice: &mut TcpStream, bob: &mut TcpStream, carol: &mut TcpStream) {
    for sql in [
        "CREATE SCHEMA s;",
        "CREATE TABLE dx (k INTEGER);",
        "CREATE TABLE audit (id BIGINT, tg TEXT);",
        "CREATE TABLE src (id BIGINT PRIMARY KEY, v INTEGER);",
        "CREATE TABLE s.t (id BIGINT PRIMARY KEY, v INTEGER);",
        "INSERT INTO src (id, v) VALUES (10, 1), (11, 2), (1, 5) USING OPERATION_ID 'seed-src';",
        "INSERT INTO s.t (id, v) VALUES (1, 0) USING OPERATION_ID 'seed-t';",
        "CREATE FUNCTION rec() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO audit (id, tg) VALUES (NEW.id, TG_OP); RETURN NEW; END $$;",
        "CREATE TRIGGER g_i AFTER INSERT ON s.t FOR EACH ROW EXECUTE FUNCTION rec();",
        "CREATE TRIGGER g_u AFTER UPDATE ON s.t FOR EACH ROW EXECUTE FUNCTION rec();",
    ] {
        send_simple_query(alice, sql);
        let _ = read_command_complete(alice);
        assert_eq!(read_ready_for_query_status(alice), b'I', "{sql}");
    }
    for (stream, tenant) in [(bob, "bob"), (carol, "carol")] {
        for (sql, tag) in [
            (format!("INSERT INTO audit (id, tg) VALUES (900, '{tenant}-pre') USING OPERATION_ID '{tenant}-a';"), "INSERT 0 1"),
            (format!("INSERT INTO src (id, v) VALUES (10, 99), (77, 7) USING OPERATION_ID '{tenant}-s';"), "INSERT 0 2"),
        ] {
            expect_tag(stream, &sql, tag, b'I');
        }
    }
}

const SELECT_FORM: &str =
    "INSERT INTO s.t (id, v) SELECT id, v FROM src WHERE id >= 10 USING OPERATION_ID 'w1';";
const DO_UPDATE_FORM: &str = "INSERT INTO s.t (id, v) SELECT id, v FROM src WHERE id IN (1, 10) ON CONFLICT (id) DO UPDATE SET v = EXCLUDED.v USING OPERATION_ID 'w3';";

/// bob・carol の観測が変わっていない（自分の監査行 1・元表 2 行。`s` は見えない）。
fn others_unchanged(bob: &mut TcpStream, carol: &mut TcpStream) {
    for stream in [bob, carol] {
        assert_eq!(count_rows(stream, "audit"), 1);
        assert_eq!(count_rows(stream, "src"), 2);
        expect_error(stream, "SELECT id FROM s.t LIMIT 1;", "3F000", b'I');
    }
}

/// psql 形の Tx: DROP の後の `INSERT ... SELECT` がコマンドタグどおりに通ってトリガが発火し、COMMIT の前は他テナントから
/// 未コミットの行・監査行が見えず、ROLLBACK で痕跡が残らない。COMMIT の後は alice にだけ確定し、bob・carol は変わらない。
#[test]
fn insert_select_fires_triggers_after_drop_over_the_wire() {
    let (core, _guard) = new_core();
    let (mut alice, mut bob, mut carol) = connect_three(core);
    seed(&mut alice, &mut bob, &mut carol);
    expect_tag(&mut alice, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut alice, "DROP TABLE dx;", "DROP TABLE", b'T');
    expect_tag(&mut alice, SELECT_FORM, "INSERT 0 2", b'T');
    assert_eq!(count_rows(&mut alice, "audit"), 2);
    assert_eq!(count_rows(&mut alice, "s.t"), 3);
    others_unchanged(&mut bob, &mut carol);
    expect_tag(&mut alice, "ROLLBACK;", "ROLLBACK", b'I');
    assert_eq!(count_rows(&mut alice, "audit"), 0);
    assert_eq!(count_rows(&mut alice, "s.t"), 1);
    others_unchanged(&mut bob, &mut carol);
    // COMMIT: alice にだけ確定する。
    expect_tag(&mut alice, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut alice, "DROP TABLE dx;", "DROP TABLE", b'T');
    expect_tag(&mut alice, SELECT_FORM, "INSERT 0 2", b'T');
    expect_tag(&mut alice, "COMMIT;", "COMMIT", b'I');
    assert_eq!(count_rows(&mut alice, "audit"), 2);
    assert_eq!(count_rows(&mut alice, "s.t"), 3);
    others_unchanged(&mut bob, &mut carol);
}

/// `ON CONFLICT DO UPDATE` 形: 衝突行（id 1）は UPDATE、非衝突行（id 10）は INSERT のトリガが発火し、タグは 2 行。
/// ROLLBACK で痕跡が残らず、他テナントは変わらない。
#[test]
fn insert_select_do_update_fires_triggers_after_drop_over_the_wire() {
    let (core, _guard) = new_core();
    let (mut alice, mut bob, mut carol) = connect_three(core);
    seed(&mut alice, &mut bob, &mut carol);
    expect_tag(&mut alice, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut alice, "DROP TABLE dx;", "DROP TABLE", b'T');
    expect_tag(&mut alice, DO_UPDATE_FORM, "INSERT 0 2", b'T');
    assert_eq!(count_rows(&mut alice, "audit"), 2);
    assert_eq!(count_rows(&mut alice, "s.t"), 2);
    others_unchanged(&mut bob, &mut carol);
    expect_tag(&mut alice, "ROLLBACK;", "ROLLBACK", b'I');
    assert_eq!(count_rows(&mut alice, "audit"), 0);
    assert_eq!(count_rows(&mut alice, "s.t"), 1);
    others_unchanged(&mut bob, &mut carol);
}

/// 複数文メッセージ（暗黙 Tx）: DROP の後の `INSERT ... SELECT` が発火し、後続の文の失敗でメッセージ全体（DDL・発火の効果）が
/// 巻き戻る（`dx` も残る）。他テナントは変わらない。
#[test]
fn implicit_transaction_rolls_back_fired_insert_select_triggers() {
    let (core, _guard) = new_core();
    let (mut alice, mut bob, mut carol) = connect_three(core);
    seed(&mut alice, &mut bob, &mut carol);
    send_simple_query(
        &mut alice,
        "DROP TABLE dx; INSERT INTO s.t (id, v) SELECT id, v FROM src WHERE id >= 10 USING OPERATION_ID 'w1'; SELECT nope FROM s.t;",
    );
    assert_eq!(read_command_complete(&mut alice), "DROP TABLE");
    assert_eq!(read_command_complete(&mut alice), "INSERT 0 2");
    expect_error_response_with_sqlstate(&mut alice, "42703");
    assert_eq!(read_ready_for_query_status(&mut alice), b'I');
    assert_eq!(count_rows(&mut alice, "audit"), 0);
    assert_eq!(count_rows(&mut alice, "s.t"), 1);
    others_unchanged(&mut bob, &mut carol);
    // 巻き戻ったので `dx` は残っている（再度 DROP できる）。
    expect_tag(&mut alice, "DROP TABLE dx;", "DROP TABLE", b'I');
}

/// Parse → Bind → Describe（ポータル）→ Execute → Sync を 1 文ぶん行い、
/// `(Describe の列名。行を返さない文は None, DataRow の数, コマンドタグ)` を返す。
fn ext_run_describing(stream: &mut TcpStream, sql: &str) -> (bool, usize, String) {
    send_length_prefixed_message(stream, b'P', &parse_body("", sql, 0));
    send_length_prefixed_message(stream, b'B', &bind_body("", ""));
    send_length_prefixed_message(stream, b'D', b"P\0");
    send_length_prefixed_message(stream, b'E', &execute_body("", 0));
    send_length_prefixed_message(stream, b'S', b"");
    assert_eq!(read_message(stream).0, b'1', "ParseComplete: {sql}");
    assert_eq!(read_message(stream).0, b'2', "BindComplete: {sql}");
    let (kind, _) = read_message(stream);
    let described = match kind {
        b'T' => true,
        b'n' => false,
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

/// 拡張クエリの Execute が失敗したとき: ParseComplete・BindComplete の後に ErrorResponse、Sync の後の `ReadyForQuery` の
/// 状態を返す。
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

/// 拡張クエリ: DROP の後の `INSERT ... SELECT`（`DO UPDATE` を含む）がタグどおりに通ってトリガが発火し、本体で失敗する形は
/// ErrorResponse の後に `E`（Failed）になり、ROLLBACK で痕跡が残らない。他テナントは変わらない。
#[test]
fn extended_insert_select_fires_triggers_after_drop_and_fails_closed() {
    let (core, _guard) = new_core();
    let (mut alice, mut bob, mut carol) = connect_three(core);
    seed(&mut alice, &mut bob, &mut carol);
    expect_tag(&mut alice, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut alice, "DROP TABLE dx;", "DROP TABLE", b'T');
    let (described, rows, tag) = ext_run_describing(&mut alice, SELECT_FORM.trim_end_matches(';'));
    assert_eq!((described, rows, tag.as_str()), (false, 0, "INSERT 0 2"));
    assert_eq!(count_rows(&mut alice, "audit"), 2);
    assert_eq!(count_rows(&mut alice, "s.t"), 3);
    others_unchanged(&mut bob, &mut carol);
    // 本体で失敗する形（主キー重複）は Tx を `Failed` にし、ROLLBACK で全体が巻き戻る。
    let status = ext_run_failing(
        &mut alice,
        "INSERT INTO s.t (id, v) SELECT id + 0, v FROM s.t USING OPERATION_ID 'w2'",
        "23505",
    );
    assert_eq!(status, b'E');
    expect_tag(&mut alice, "ROLLBACK;", "ROLLBACK", b'I');
    assert_eq!(count_rows(&mut alice, "audit"), 0);
    assert_eq!(count_rows(&mut alice, "s.t"), 1);
    others_unchanged(&mut bob, &mut carol);
    // `DO UPDATE` 形（拡張）。
    expect_tag(&mut alice, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut alice, "DROP TABLE dx;", "DROP TABLE", b'T');
    let (_, rows, tag) = ext_run_describing(&mut alice, DO_UPDATE_FORM.trim_end_matches(';'));
    assert_eq!((rows, tag.as_str()), (0, "INSERT 0 2"));
    assert_eq!(count_rows(&mut alice, "audit"), 2);
    expect_tag(&mut alice, "COMMIT;", "COMMIT", b'I');
    assert_eq!(count_rows(&mut alice, "audit"), 2);
    assert_eq!(count_rows(&mut alice, "s.t"), 2);
    others_unchanged(&mut bob, &mut carol);
}
