//! Idle の拡張クエリの Sync 区間が暗黙 Tx で実行される挙動の固定（WIRE-11・RECOVER-12 のポインタ、
//! Issue #4321、親 #3672）。
//!
//! 最初の書き込み Execute で暗黙 Tx を始め、Sync で commit する。区間内の失敗では区間全体を rollback する。
//! PG17 との照合と意図的な差は `docs/design/wire-extended-query-bind-execute-sync.md`。
//! 明示 Tx 側の固定は `wire942_extended_transaction.rs` と `wire19_ready_for_query_status.rs`。

use crate::common;
use crate::legacy_table::LegacyExec;
use crate::temp_db;

use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::storage::Storage;

use common::*;

type Rows = Vec<Vec<Option<String>>>;

fn new_core() -> (Arc<EngineCore>, temp_db::CleanupGuard) {
    let path = temp_db::unique_db_path("wire11-idle-sync-autocommit");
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

/// DDL 権限を持つ `alice` で接続し、接続済みの stream とサーバーのアドレスを返す。
fn connect(core: Arc<EngineCore>) -> (TcpStream, SocketAddr) {
    let users_path = write_user_store_file(&[("alice", "tenant-a", "correct-horse")]);
    let addr = spawn_server_with_engine_ddl_users(&users_path, core, &["alice"]);
    (
        authenticate_to_ready_for_query(addr, "alice", "correct-horse"),
        addr,
    )
}

fn simple_tag(stream: &mut TcpStream, sql: &str, tag: &str, status: u8) {
    send_simple_query(stream, sql);
    assert_eq!(read_command_complete(stream), tag, "{sql}");
    assert_eq!(read_ready_for_query_status(stream), status, "{sql}");
}

/// 簡易クエリの SELECT の全行を読み、ReadyForQuery が Idle であることまで確かめる。
fn select_rows(stream: &mut TcpStream, sql: &str) -> Rows {
    send_simple_query(stream, sql);
    let _ = read_row_description(stream);
    let mut rows = Vec::new();
    loop {
        let (kind, body) = read_message(stream);
        match kind {
            b'D' => rows.push(parse_data_row(&body)),
            b'C' => {}
            b'Z' => {
                assert_eq!(body.last().copied(), Some(b'I'), "{sql}");
                return rows;
            }
            other => panic!("unexpected message {}", other as char),
        }
    }
}

fn parse_data_row(body: &[u8]) -> Vec<Option<String>> {
    let count = i16::from_be_bytes(body[0..2].try_into().expect("count")) as usize;
    let mut pos = 2usize;
    let mut cells = Vec::new();
    for _ in 0..count {
        let len = i32::from_be_bytes(body[pos..pos + 4].try_into().expect("len"));
        pos += 4;
        if len < 0 {
            cells.push(None);
            continue;
        }
        let end = pos + len as usize;
        cells.push(Some(String::from_utf8_lossy(&body[pos..end]).into_owned()));
        pos = end;
    }
    cells
}

fn row(cells: &[&str]) -> Vec<Option<String>> {
    cells.iter().map(|c| Some((*c).to_string())).collect()
}

pub(crate) fn bind_with_params(portal: &str, statement: &str, values: &[&str]) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(portal.as_bytes());
    body.push(0);
    body.extend_from_slice(statement.as_bytes());
    body.push(0);
    body.extend_from_slice(&0i16.to_be_bytes());
    body.extend_from_slice(&(values.len() as i16).to_be_bytes());
    for v in values {
        body.extend_from_slice(&(v.len() as i32).to_be_bytes());
        body.extend_from_slice(v.as_bytes());
    }
    body.extend_from_slice(&0i16.to_be_bytes());
    body
}

fn send_parse(stream: &mut TcpStream, statement: &str, sql: &str) {
    send_length_prefixed_message(stream, b'P', &parse_body(statement, sql, 0));
}

fn send_bind(stream: &mut TcpStream, portal: &str, statement: &str, values: &[&str]) {
    send_length_prefixed_message(stream, b'B', &bind_with_params(portal, statement, values));
}

fn send_execute(stream: &mut TcpStream, portal: &str) {
    send_length_prefixed_message(stream, b'E', &execute_body(portal, 0));
}

fn send_sync(stream: &mut TcpStream) {
    send_length_prefixed_message(stream, b'S', b"");
}

/// ErrorResponse の本文から SQLSTATE（フィールド 'C'）を取り出す。
fn error_sqlstate(body: &[u8]) -> String {
    let mut pos = 0usize;
    while let Some(&tag) = body.get(pos) {
        if tag == 0 {
            break;
        }
        let rest = body.get(pos + 1..).expect("field body");
        let end = rest.iter().position(|b| *b == 0).expect("field terminator");
        if tag == b'C' {
            return String::from_utf8_lossy(&rest[..end]).into_owned();
        }
        pos += 1 + end + 1;
    }
    panic!("no SQLSTATE field in ErrorResponse");
}

fn expect_kind(stream: &mut TcpStream, kind: u8) -> Vec<u8> {
    let (got, body) = read_message(stream);
    assert_eq!(
        got as char,
        kind as char,
        "{}",
        String::from_utf8_lossy(&body)
    );
    body
}

/// 先に成功した Execute の応答（BindComplete・CommandComplete）を読み、2 つ目の失敗の
/// SQLSTATE と Sync の ReadyForQuery の状態バイトを返す。2 つ目の Bind は成功する形に限る。
fn read_success_then_execute_error(stream: &mut TcpStream) -> (String, u8) {
    expect_kind(stream, b'2');
    let tag = expect_kind(stream, b'C');
    assert_eq!(tag, b"INSERT 0 1\0");
    expect_kind(stream, b'2');
    let err = expect_kind(stream, b'E');
    let status = read_ready_for_query_status(stream);
    (error_sqlstate(&err), status)
}

fn assert_visible_from_both(stream: &mut TcpStream, other: &mut TcpStream, sql: &str, want: &Rows) {
    assert_eq!(&select_rows(stream, sql), want, "same connection: {sql}");
    assert_eq!(&select_rows(other, sql), want, "other connection: {sql}");
}

#[test]
fn idle_sync_rolls_back_first_insert_after_unique_violation_in_same_sync() {
    let (core, _guard) = new_core();
    let (mut stream, addr) = connect(core);
    simple_tag(
        &mut stream,
        "CREATE TABLE fs_dup (id INTEGER PRIMARY KEY, v INTEGER)",
        "CREATE TABLE",
        b'I',
    );
    simple_tag(
        &mut stream,
        "INSERT INTO fs_dup (id, v) VALUES (2, 0)",
        "INSERT 0 1",
        b'I',
    );
    let mut other = authenticate_to_ready_for_query(addr, "alice", "correct-horse");

    send_parse(
        &mut stream,
        "ins",
        "INSERT INTO fs_dup (id, v) VALUES ($1, $2)",
    );
    send_bind(&mut stream, "p1", "ins", &["1", "10"]);
    send_execute(&mut stream, "p1");
    send_bind(&mut stream, "p2", "ins", &["2", "20"]);
    send_execute(&mut stream, "p2");
    send_sync(&mut stream);
    expect_kind(&mut stream, b'1');
    let (sqlstate, status) = read_success_then_execute_error(&mut stream);
    assert_eq!(sqlstate, "23505");
    assert_eq!(status, b'I');

    // 区間全体が巻き戻り、1 つ目の行も残らない（PG17 と一致）。
    assert_visible_from_both(
        &mut stream,
        &mut other,
        "SELECT id, v FROM fs_dup ORDER BY id",
        &vec![row(&["2", "0"])],
    );
}

#[test]
fn idle_sync_rolls_back_first_insert_after_division_by_zero_in_same_sync() {
    let (core, _guard) = new_core();
    let (mut stream, addr) = connect(core);
    simple_tag(
        &mut stream,
        "CREATE TABLE fs_div (id INTEGER PRIMARY KEY, v INTEGER)",
        "CREATE TABLE",
        b'I',
    );
    let mut other = authenticate_to_ready_for_query(addr, "alice", "correct-horse");

    send_parse(
        &mut stream,
        "ins",
        "INSERT INTO fs_div (id, v) VALUES ($1, 10 / $2)",
    );
    send_bind(&mut stream, "q1", "ins", &["1", "1"]);
    send_execute(&mut stream, "q1");
    send_bind(&mut stream, "q2", "ins", &["2", "0"]);
    send_execute(&mut stream, "q2");
    send_sync(&mut stream);
    // 2 つ目の失敗は Bind 段で返る（実測の応答列をそのまま固定する）。
    expect_kind(&mut stream, b'1');
    expect_kind(&mut stream, b'2');
    assert_eq!(expect_kind(&mut stream, b'C'), b"INSERT 0 1\0");
    let err = expect_kind(&mut stream, b'E');
    assert_eq!(error_sqlstate(&err), "22012");
    assert_eq!(read_ready_for_query_status(&mut stream), b'I');

    assert_visible_from_both(
        &mut stream,
        &mut other,
        "SELECT id, v FROM fs_div ORDER BY id",
        &Vec::new(),
    );
}

#[test]
fn idle_sync_rolls_back_first_insert_after_parse_error_in_same_sync() {
    let (core, _guard) = new_core();
    let (mut stream, addr) = connect(core);
    simple_tag(
        &mut stream,
        "CREATE TABLE fs_parse (id INTEGER PRIMARY KEY, v INTEGER)",
        "CREATE TABLE",
        b'I',
    );
    let mut other = authenticate_to_ready_for_query(addr, "alice", "correct-horse");

    send_parse(
        &mut stream,
        "ins",
        "INSERT INTO fs_parse (id, v) VALUES ($1, $2)",
    );
    send_bind(&mut stream, "p1", "ins", &["1", "10"]);
    send_execute(&mut stream, "p1");
    send_parse(&mut stream, "bad", "SELEC 1");
    send_bind(&mut stream, "p2", "ins", &["2", "20"]);
    send_execute(&mut stream, "p2");
    send_sync(&mut stream);
    expect_kind(&mut stream, b'1');
    expect_kind(&mut stream, b'2');
    assert_eq!(expect_kind(&mut stream, b'C'), b"INSERT 0 1\0");
    let err = expect_kind(&mut stream, b'E');
    assert_eq!(error_sqlstate(&err), "42601");
    assert_eq!(read_ready_for_query_status(&mut stream), b'I');

    assert_visible_from_both(
        &mut stream,
        &mut other,
        "SELECT id, v FROM fs_parse ORDER BY id",
        &Vec::new(),
    );
}

/// 対照: 明示 Tx の区間は失敗で `E` になり、ROLLBACK まで他接続に見えず、ROLLBACK で捨てられる。
#[test]
fn explicit_transaction_sync_section_failure_fails_and_rollback_discards_rows() {
    let (core, _guard) = new_core();
    let (mut stream, addr) = connect(core);
    simple_tag(
        &mut stream,
        "CREATE TABLE fs_tx (id INTEGER PRIMARY KEY, v INTEGER)",
        "CREATE TABLE",
        b'I',
    );
    simple_tag(
        &mut stream,
        "INSERT INTO fs_tx (id, v) VALUES (2, 0)",
        "INSERT 0 1",
        b'I',
    );
    let mut other = authenticate_to_ready_for_query(addr, "alice", "correct-horse");
    simple_tag(&mut stream, "BEGIN", "BEGIN", b'T');

    send_parse(
        &mut stream,
        "ins",
        "INSERT INTO fs_tx (id, v) VALUES ($1, $2)",
    );
    send_bind(&mut stream, "p1", "ins", &["1", "10"]);
    send_execute(&mut stream, "p1");
    send_bind(&mut stream, "p2", "ins", &["2", "20"]);
    send_execute(&mut stream, "p2");
    send_sync(&mut stream);
    expect_kind(&mut stream, b'1');
    let (sqlstate, status) = read_success_then_execute_error(&mut stream);
    assert_eq!(sqlstate, "23505");
    assert_eq!(status, b'E');

    let want = vec![row(&["2", "0"])];
    assert_eq!(
        select_rows(&mut other, "SELECT id, v FROM fs_tx ORDER BY id"),
        want
    );
    simple_tag(&mut stream, "ROLLBACK", "ROLLBACK", b'I');
    assert_visible_from_both(
        &mut stream,
        &mut other,
        "SELECT id, v FROM fs_tx ORDER BY id",
        &want,
    );
}

fn send_flush(stream: &mut TcpStream) {
    send_length_prefixed_message(stream, b'H', b"");
}

fn setup_table(stream: &mut TcpStream, name: &str, seed: bool) {
    simple_tag(
        stream,
        &format!("CREATE TABLE {name} (id INTEGER PRIMARY KEY, v INTEGER)"),
        "CREATE TABLE",
        b'I',
    );
    if seed {
        simple_tag(
            stream,
            &format!("INSERT INTO {name} (id, v) VALUES (2, 0)"),
            "INSERT 0 1",
            b'I',
        );
    }
}

/// Bind が失敗する形（パラメータ数の不一致 `08P01`・整数への不正な文字列 `22P02`）でも区間全体が巻き戻る。
#[test]
fn idle_sync_rolls_back_first_insert_after_bind_error_in_same_sync() {
    for (case, values, want) in [
        ("count", vec!["2"], "08P01"),
        ("text", vec!["abc", "1"], "22P02"),
    ] {
        let (core, _guard) = new_core();
        let (mut stream, addr) = connect(core);
        let table = format!("fs_bind_{case}");
        setup_table(&mut stream, &table, false);
        let mut other = authenticate_to_ready_for_query(addr, "alice", "correct-horse");

        send_parse(
            &mut stream,
            "ins",
            &format!("INSERT INTO {table} (id, v) VALUES ($1, $2)"),
        );
        send_bind(&mut stream, "p1", "ins", &["1", "10"]);
        send_execute(&mut stream, "p1");
        send_bind(&mut stream, "p2", "ins", &values);
        send_execute(&mut stream, "p2");
        send_sync(&mut stream);
        expect_kind(&mut stream, b'1');
        expect_kind(&mut stream, b'2');
        assert_eq!(expect_kind(&mut stream, b'C'), b"INSERT 0 1\0");
        let err = expect_kind(&mut stream, b'E');
        assert_eq!(error_sqlstate(&err), want);
        assert_eq!(read_ready_for_query_status(&mut stream), b'I');
        assert_visible_from_both(
            &mut stream,
            &mut other,
            &format!("SELECT id, v FROM {table} ORDER BY id"),
            &Vec::new(),
        );
    }
}

/// Flush の後（Sync の前）は別接続から見えず、Sync の後に見える。
#[test]
fn idle_sync_section_is_invisible_to_others_until_sync() {
    let (core, _guard) = new_core();
    let (mut stream, addr) = connect(core);
    setup_table(&mut stream, "fs_flush", false);
    let mut other = authenticate_to_ready_for_query(addr, "alice", "correct-horse");

    send_parse(
        &mut stream,
        "ins",
        "INSERT INTO fs_flush (id, v) VALUES ($1, $2)",
    );
    send_bind(&mut stream, "p1", "ins", &["1", "10"]);
    send_execute(&mut stream, "p1");
    send_flush(&mut stream);
    expect_kind(&mut stream, b'1');
    expect_kind(&mut stream, b'2');
    assert_eq!(expect_kind(&mut stream, b'C'), b"INSERT 0 1\0");
    assert_eq!(
        select_rows(&mut other, "SELECT id, v FROM fs_flush ORDER BY id"),
        Vec::<Vec<Option<String>>>::new()
    );

    send_bind(&mut stream, "p2", "ins", &["2", "20"]);
    send_execute(&mut stream, "p2");
    send_flush(&mut stream);
    expect_kind(&mut stream, b'2');
    assert_eq!(expect_kind(&mut stream, b'C'), b"INSERT 0 1\0");
    assert_eq!(
        select_rows(&mut other, "SELECT id, v FROM fs_flush ORDER BY id"),
        Vec::<Vec<Option<String>>>::new()
    );

    send_sync(&mut stream);
    assert_eq!(read_ready_for_query_status(&mut stream), b'I');
    assert_visible_from_both(
        &mut stream,
        &mut other,
        "SELECT id, v FROM fs_flush ORDER BY id",
        &vec![row(&["1", "10"]), row(&["2", "20"])],
    );
}

fn parse_bind_execute(stream: &mut TcpStream, name: &str, sql: &str) {
    send_parse(stream, name, sql);
    send_bind(stream, name, name, &[]);
    send_execute(stream, name);
}

/// 区間内の `BEGIN` は区間 Tx を明示 Tx へ昇格する。ReadyForQuery は `T`、別接続からは見えず、
/// `ROLLBACK` で 2 行とも消える。
#[test]
fn idle_sync_begin_promotes_section_to_explicit_transaction() {
    let (core, _guard) = new_core();
    let (mut stream, addr) = connect(core);
    setup_table(&mut stream, "fs_begin", false);
    let mut other = authenticate_to_ready_for_query(addr, "alice", "correct-horse");

    parse_bind_execute(
        &mut stream,
        "a",
        "INSERT INTO fs_begin (id, v) VALUES (1, 10)",
    );
    parse_bind_execute(&mut stream, "b", "BEGIN");
    parse_bind_execute(
        &mut stream,
        "c",
        "INSERT INTO fs_begin (id, v) VALUES (2, 20)",
    );
    send_sync(&mut stream);
    for tag in [&b"INSERT 0 1\0"[..], b"BEGIN\0", b"INSERT 0 1\0"] {
        expect_kind(&mut stream, b'1');
        expect_kind(&mut stream, b'2');
        assert_eq!(expect_kind(&mut stream, b'C'), tag);
    }
    assert_eq!(read_ready_for_query_status(&mut stream), b'T');

    assert_eq!(
        select_rows_in_txn(&mut stream, "SELECT id, v FROM fs_begin ORDER BY id"),
        vec![row(&["1", "10"]), row(&["2", "20"])]
    );
    assert_eq!(
        select_rows(&mut other, "SELECT id, v FROM fs_begin ORDER BY id"),
        Vec::<Vec<Option<String>>>::new()
    );
    simple_tag(&mut stream, "ROLLBACK", "ROLLBACK", b'I');
    assert_visible_from_both(
        &mut stream,
        &mut other,
        "SELECT id, v FROM fs_begin ORDER BY id",
        &Vec::new(),
    );
}

/// `select_rows` の Tx 内版（ReadyForQuery は `T`）。
fn select_rows_in_txn(stream: &mut TcpStream, sql: &str) -> Rows {
    send_simple_query(stream, sql);
    let _ = read_row_description(stream);
    let mut rows = Vec::new();
    loop {
        let (kind, body) = read_message(stream);
        match kind {
            b'D' => rows.push(parse_data_row(&body)),
            b'C' => {}
            b'Z' => {
                assert_eq!(body.last().copied(), Some(b'T'), "{sql}");
                return rows;
            }
            other => panic!("unexpected message {}", other as char),
        }
    }
}

/// 区間内の `COMMIT` は区間 Tx を確定し、その後の失敗は新しい区間だけを巻き戻す。
#[test]
fn idle_sync_commit_in_section_commits_then_later_failure_keeps_it() {
    let (core, _guard) = new_core();
    let (mut stream, addr) = connect(core);
    setup_table(&mut stream, "fs_commit", true);
    let mut other = authenticate_to_ready_for_query(addr, "alice", "correct-horse");

    parse_bind_execute(
        &mut stream,
        "a",
        "INSERT INTO fs_commit (id, v) VALUES (1, 10)",
    );
    parse_bind_execute(&mut stream, "b", "COMMIT");
    parse_bind_execute(
        &mut stream,
        "c",
        "INSERT INTO fs_commit (id, v) VALUES (2, 20)",
    );
    send_sync(&mut stream);
    for tag in [&b"INSERT 0 1\0"[..], b"COMMIT\0"] {
        expect_kind(&mut stream, b'1');
        expect_kind(&mut stream, b'2');
        assert_eq!(expect_kind(&mut stream, b'C'), tag);
    }
    expect_kind(&mut stream, b'1');
    expect_kind(&mut stream, b'2');
    let err = expect_kind(&mut stream, b'E');
    assert_eq!(error_sqlstate(&err), "23505");
    assert_eq!(read_ready_for_query_status(&mut stream), b'I');
    assert_visible_from_both(
        &mut stream,
        &mut other,
        "SELECT id, v FROM fs_commit ORDER BY id",
        &vec![row(&["1", "10"]), row(&["2", "0"])],
    );
}

/// 区間内の `ROLLBACK` は区間 Tx を破棄し、続く書き込みは新しい区間になる。
#[test]
fn idle_sync_rollback_in_section_discards_only_the_section() {
    let (core, _guard) = new_core();
    let (mut stream, addr) = connect(core);
    setup_table(&mut stream, "fs_rb", false);
    let mut other = authenticate_to_ready_for_query(addr, "alice", "correct-horse");

    parse_bind_execute(&mut stream, "a", "INSERT INTO fs_rb (id, v) VALUES (1, 10)");
    parse_bind_execute(&mut stream, "b", "ROLLBACK");
    parse_bind_execute(&mut stream, "c", "INSERT INTO fs_rb (id, v) VALUES (2, 20)");
    send_sync(&mut stream);
    for tag in [&b"INSERT 0 1\0"[..], b"ROLLBACK\0", b"INSERT 0 1\0"] {
        expect_kind(&mut stream, b'1');
        expect_kind(&mut stream, b'2');
        assert_eq!(expect_kind(&mut stream, b'C'), tag);
    }
    assert_eq!(read_ready_for_query_status(&mut stream), b'I');
    assert_visible_from_both(
        &mut stream,
        &mut other,
        "SELECT id, v FROM fs_rb ORDER BY id",
        &vec![row(&["2", "20"])],
    );
}

/// 書き込み → 読み取り → 衝突: 区間内で自分の書き込みが読め、全体が巻き戻る。
#[test]
fn idle_sync_section_reads_own_writes_then_rolls_back_on_conflict() {
    let (core, _guard) = new_core();
    let (mut stream, addr) = connect(core);
    setup_table(&mut stream, "fs_rw", true);
    let mut other = authenticate_to_ready_for_query(addr, "alice", "correct-horse");

    parse_bind_execute(&mut stream, "a", "INSERT INTO fs_rw (id, v) VALUES (1, 10)");
    parse_bind_execute(&mut stream, "b", "SELECT id, v FROM fs_rw ORDER BY id");
    parse_bind_execute(&mut stream, "c", "INSERT INTO fs_rw (id, v) VALUES (2, 20)");
    send_sync(&mut stream);
    expect_kind(&mut stream, b'1');
    expect_kind(&mut stream, b'2');
    expect_kind(&mut stream, b'C');
    expect_kind(&mut stream, b'1');
    expect_kind(&mut stream, b'2');
    let mut seen = Vec::new();
    loop {
        let (kind, body) = read_message(&mut stream);
        match kind {
            b'D' => seen.push(parse_data_row(&body)),
            b'C' => break,
            other => panic!("unexpected {}", other as char),
        }
    }
    assert_eq!(seen, vec![row(&["1", "10"]), row(&["2", "0"])]);
    expect_kind(&mut stream, b'1');
    expect_kind(&mut stream, b'2');
    let err = expect_kind(&mut stream, b'E');
    assert_eq!(error_sqlstate(&err), "23505");
    assert_eq!(read_ready_for_query_status(&mut stream), b'I');
    assert_visible_from_both(
        &mut stream,
        &mut other,
        "SELECT id, v FROM fs_rw ORDER BY id",
        &vec![row(&["2", "0"])],
    );
}

/// 読み取りだけの区間は従来どおり成功し、ReadyForQuery は `I`。
#[test]
fn idle_sync_read_only_section_completes_with_idle_status() {
    let (core, _guard) = new_core();
    let (mut stream, _addr) = connect(core);
    setup_table(&mut stream, "fs_ro", true);

    parse_bind_execute(&mut stream, "a", "SELECT id, v FROM fs_ro ORDER BY id");
    parse_bind_execute(&mut stream, "b", "SELECT id FROM fs_ro ORDER BY id");
    send_sync(&mut stream);
    for _ in 0..2 {
        expect_kind(&mut stream, b'1');
        expect_kind(&mut stream, b'2');
        expect_kind(&mut stream, b'D');
        assert_eq!(expect_kind(&mut stream, b'C'), b"SELECT 1\0");
    }
    assert_eq!(read_ready_for_query_status(&mut stream), b'I');
}

/// 区間 Tx の portal は Sync で全部破棄される（再 Execute は未知の portal で `08P01`）。
#[test]
fn idle_sync_section_portals_are_dropped_at_sync() {
    let (core, _guard) = new_core();
    let (mut stream, _addr) = connect(core);
    setup_table(&mut stream, "fs_portal", false);

    parse_bind_execute(
        &mut stream,
        "a",
        "INSERT INTO fs_portal (id, v) VALUES (1, 10)",
    );
    send_sync(&mut stream);
    expect_kind(&mut stream, b'1');
    expect_kind(&mut stream, b'2');
    expect_kind(&mut stream, b'C');
    assert_eq!(read_ready_for_query_status(&mut stream), b'I');

    send_execute(&mut stream, "a");
    let err = expect_kind(&mut stream, b'E');
    assert_eq!(error_sqlstate(&err), "08P01");
    send_sync(&mut stream);
    assert_eq!(read_ready_for_query_status(&mut stream), b'I');
}

/// 区間 Tx が生きている間の簡易クエリは `0A000` で区間全体を rollback し、`I` を返す。
#[test]
// intentional: docs/design/wire-extended-query-bind-execute-sync.md
fn idle_sync_simple_query_during_section_rolls_back_the_section() {
    let (core, _guard) = new_core();
    let (mut stream, addr) = connect(core);
    setup_table(&mut stream, "fs_q", false);
    let mut other = authenticate_to_ready_for_query(addr, "alice", "correct-horse");

    parse_bind_execute(&mut stream, "a", "INSERT INTO fs_q (id, v) VALUES (1, 10)");
    send_flush(&mut stream);
    expect_kind(&mut stream, b'1');
    expect_kind(&mut stream, b'2');
    expect_kind(&mut stream, b'C');
    send_simple_query(&mut stream, "SELECT 1");
    let err = expect_kind(&mut stream, b'E');
    assert_eq!(error_sqlstate(&err), "0A000");
    assert_eq!(read_ready_for_query_status(&mut stream), b'I');
    assert_visible_from_both(
        &mut stream,
        &mut other,
        "SELECT id, v FROM fs_q ORDER BY id",
        &Vec::new(),
    );
}

/// 遅延 FK の子表を作る（親 `p`・子 `c`）。違反は commit で初めて検出される。
fn setup_deferred_fk_tables(core: &EngineCore) {
    let mut ddl_session = engine::sql::mode::SessionState::default();
    ddl_session.allow_ddl();
    let sys = engine::policy::PolicyContext::new("sys").expect("valid tenant id");
    for sql in [
        "CREATE TABLE p (name TEXT)",
        "CREATE TABLE c (parent_id BIGINT REFERENCES p DEFERRABLE INITIALLY DEFERRED)",
    ] {
        core.execute_sql_in_session_legacy(&sys, &mut ddl_session, sql)
            .expect("ddl succeeds");
    }
}

/// ErrorResponse の本文を `(タグ, 値)` の列へ分解する。
fn error_fields(body: &[u8]) -> Vec<(u8, String)> {
    let mut fields = Vec::new();
    let mut pos = 0usize;
    while let Some(&tag) = body.get(pos) {
        if tag == 0 {
            break;
        }
        let rest = body.get(pos + 1..).expect("field body");
        let end = rest.iter().position(|b| *b == 0).expect("field terminator");
        fields.push((tag, String::from_utf8_lossy(&rest[..end]).into_owned()));
        pos += 1 + end + 1;
    }
    fields
}

/// Sync での commit 失敗（WIRE-11・RECOVER-5）: 先行する CommandComplete の後に ErrorResponse と
/// `ReadyForQuery('I')` を返し、区間の変更は全部消える。writer は解放され、次の区間は普通に commit できる。
#[test]
fn idle_sync_commit_failure_reports_error_and_rolls_back_whole_section() {
    let (core, _guard) = new_core();
    setup_deferred_fk_tables(&core);
    let (mut stream, addr) = connect(core);
    simple_tag(
        &mut stream,
        "CREATE TABLE t (id INTEGER PRIMARY KEY)",
        "CREATE TABLE",
        b'I',
    );
    let mut other = authenticate_to_ready_for_query(addr, "alice", "correct-horse");

    parse_bind_execute(
        &mut stream,
        "a",
        "INSERT INTO c (id, parent_id) VALUES (1, 999)",
    );
    parse_bind_execute(&mut stream, "b", "INSERT INTO t (id) VALUES (1)");
    send_sync(&mut stream);
    for _ in 0..2 {
        expect_kind(&mut stream, b'1');
        expect_kind(&mut stream, b'2');
        assert_eq!(expect_kind(&mut stream, b'C'), b"INSERT 0 1\0");
    }
    let err = expect_kind(&mut stream, b'E');
    let fields = error_fields(&err);
    assert!(fields.contains(&(b'C', "23503".to_string())), "{fields:?}");
    assert!(fields.iter().all(|(tag, _)| *tag != b'D'), "{fields:?}");
    assert!(
        fields.contains(&(b'M', "foreign key constraint violation".to_string())),
        "{fields:?}"
    );
    assert_eq!(read_ready_for_query_status(&mut stream), b'I');

    assert_visible_from_both(&mut stream, &mut other, "SELECT id FROM c", &vec![]);
    assert_visible_from_both(&mut stream, &mut other, "SELECT id FROM t", &vec![]);

    // writer が解放されており、同じ接続の次の区間も別の接続の書き込みも通る。
    simple_tag(
        &mut other,
        "INSERT INTO t (id) VALUES (2)",
        "INSERT 0 1",
        b'I',
    );
    parse_bind_execute(&mut stream, "c", "INSERT INTO t (id) VALUES (3)");
    send_sync(&mut stream);
    expect_kind(&mut stream, b'1');
    expect_kind(&mut stream, b'2');
    assert_eq!(expect_kind(&mut stream, b'C'), b"INSERT 0 1\0");
    assert_eq!(read_ready_for_query_status(&mut stream), b'I');
    assert_visible_from_both(
        &mut stream,
        &mut other,
        "SELECT id FROM t ORDER BY id",
        &vec![row(&["2"]), row(&["3"])],
    );
}

/// commit 失敗の応答は他テナントの親行の存在・値を含まない（遅延 FK の検査はテナント単位）。
#[test]
fn idle_sync_commit_failure_does_not_reveal_other_tenant_parent() {
    let (core, _guard) = new_core();
    setup_deferred_fk_tables(&core);
    let users_path = write_user_store_file(&[
        ("alice", "tenant-a", "correct-horse"),
        ("bob", "tenant-b", "battery-staple"),
    ]);
    let addr = spawn_server_with_engine_ddl_users(&users_path, core, &["alice"]);
    let mut alice = authenticate_to_ready_for_query(addr, "alice", "correct-horse");
    let mut bob = authenticate_to_ready_for_query(addr, "bob", "battery-staple");

    simple_tag(
        &mut bob,
        "INSERT INTO p (id, name) VALUES (999, 'bob-secret-parent')",
        "INSERT 0 1",
        b'I',
    );

    parse_bind_execute(
        &mut alice,
        "a",
        "INSERT INTO c (id, parent_id) VALUES (1, 999)",
    );
    send_sync(&mut alice);
    expect_kind(&mut alice, b'1');
    expect_kind(&mut alice, b'2');
    expect_kind(&mut alice, b'C');
    let err = expect_kind(&mut alice, b'E');
    let fields = error_fields(&err);
    assert!(fields.contains(&(b'C', "23503".to_string())), "{fields:?}");
    let text = String::from_utf8_lossy(&err).into_owned();
    for needle in ["999", "tenant-b", "bob", "secret"] {
        assert!(!text.contains(needle), "{needle} leaked: {text:?}");
    }
    assert_eq!(read_ready_for_query_status(&mut alice), b'I');
    assert_eq!(
        select_rows(&mut alice, "SELECT id FROM c"),
        Vec::<Vec<Option<String>>>::new()
    );
}
