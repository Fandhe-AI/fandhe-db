//! `SET CONSTRAINTS`（Issue #4242。TABLE-17・TABLE-21 のポインタ）の wire 結合テスト。CommandComplete タグ
//! `SET CONSTRAINTS`・トランザクション外の `25P01` の警告（NoticeResponse）・切り替え時の `23503` と
//! ReadyForQuery の状態バイト・拡張クエリの Describe（NoData）・暗黙トランザクションの複数文メッセージを固定する。

use crate::common;
use crate::temp_db;

use std::collections::BTreeMap;
use std::net::TcpStream;
use std::sync::Arc;

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::storage::Storage;

use common::*;

fn connect() -> (TcpStream, temp_db::CleanupGuard) {
    let path = temp_db::unique_db_path("sql4242-set-constraints-wire");
    let guard = temp_db::CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    let core = Arc::new(EngineCore::from_storage(
        storage,
        Box::new(CpuScalarProvider),
    ));
    let users_path = write_user_store_file(&[("alice", "tenant-a", "correct-horse")]);
    let addr = spawn_server_with_engine_ddl_users(&users_path, core, &["alice"]);
    let mut s = authenticate_to_ready_for_query(addr, "alice", "correct-horse");
    for q in [
        "CREATE TABLE p (id BIGINT PRIMARY KEY)",
        "CREATE TABLE cd (id BIGINT PRIMARY KEY, pid BIGINT, CONSTRAINT cd_fk FOREIGN KEY (pid) REFERENCES p DEFERRABLE INITIALLY DEFERRED)",
        "CREATE TABLE ci (id BIGINT PRIMARY KEY, pid BIGINT, CONSTRAINT ci_fk FOREIGN KEY (pid) REFERENCES p DEFERRABLE INITIALLY IMMEDIATE)",
    ] {
        send_simple_query(&mut s, q);
        let tag = read_command_complete(&mut s);
        assert_eq!(tag, "CREATE TABLE", "{q}");
        assert_eq!(read_ready_for_query_status(&mut s), b'I');
    }
    (s, guard)
}

fn fields(body: &[u8]) -> BTreeMap<u8, String> {
    let mut out = BTreeMap::new();
    let mut i = 0usize;
    while let Some(&tag) = body.get(i) {
        if tag == 0 {
            break;
        }
        let rest = &body[i + 1..];
        let end = rest.iter().position(|b| *b == 0).expect("NUL terminated");
        out.insert(
            tag,
            String::from_utf8(rest[..end].to_vec()).expect("utf-8 field"),
        );
        i += 1 + end + 1;
    }
    out
}

fn expect_tag(s: &mut TcpStream, sql: &str, tag: &str, status: u8) {
    send_simple_query(s, sql);
    assert_eq!(read_command_complete(s), tag, "{sql}");
    assert_eq!(read_ready_for_query_status(s), status, "{sql}");
}

fn expect_error(s: &mut TcpStream, sql: &str, code: &str, status: u8) {
    send_simple_query(s, sql);
    let (t, body) = read_message(s);
    assert_eq!(t, b'E', "{sql}");
    assert_eq!(fields(&body)[&b'C'], code, "{sql}");
    assert_eq!(read_ready_for_query_status(s), status, "{sql}");
}

#[test]
fn simple_query_tag_warning_and_switch_time_error() {
    let (mut s, _g) = connect();

    // トランザクション外: 警告（25P01）つきで成功する。
    send_simple_query(&mut s, "SET CONSTRAINTS ALL DEFERRED");
    let (t, body) = read_message(&mut s);
    assert_eq!(t, b'N');
    let f = fields(&body);
    assert_eq!(f[&b'S'], "WARNING");
    assert_eq!(f[&b'C'], "25P01");
    assert_eq!(
        f[&b'M'],
        "SET CONSTRAINTS can only be used in transaction blocks"
    );
    assert_eq!(read_command_complete(&mut s), "SET CONSTRAINTS");
    assert_eq!(read_ready_for_query_status(&mut s), b'I');

    // トランザクション内: 警告は出ない。
    expect_tag(&mut s, "BEGIN", "BEGIN", b'T');
    expect_tag(
        &mut s,
        "SET CONSTRAINTS ALL DEFERRED",
        "SET CONSTRAINTS",
        b'T',
    );
    expect_tag(
        &mut s,
        "INSERT INTO ci (id, pid) VALUES (1, 99)",
        "INSERT 0 1",
        b'T',
    );
    // 溜まった違反は切り替えの文自身が `23503` で失敗する。ReadyForQuery は `E`。
    expect_error(&mut s, "SET CONSTRAINTS ALL IMMEDIATE", "23503", b'E');
    expect_error(&mut s, "SELECT 1", "25P02", b'E');
    expect_tag(&mut s, "ROLLBACK", "ROLLBACK", b'I');

    // 名前のエラー（トランザクション外では、PostgreSQL と同じく警告が先に届く）。
    send_simple_query(&mut s, "SET CONSTRAINTS nope DEFERRED");
    assert_eq!(read_message(&mut s).0, b'N');
    let (t, body) = read_message(&mut s);
    assert_eq!(t, b'E');
    assert_eq!(fields(&body)[&b'C'], "42704");
    assert_eq!(read_ready_for_query_status(&mut s), b'I');
}

#[test]
fn implicit_transaction_switch_reports_the_violation() {
    let (mut s, _g) = connect();
    send_simple_query(
        &mut s,
        "INSERT INTO cd (id, pid) VALUES (1, 99); SET CONSTRAINTS ALL IMMEDIATE; SELECT 1",
    );
    let mut kinds = Vec::new();
    loop {
        let (t, body) = read_message(&mut s);
        kinds.push(t);
        if t == b'E' {
            assert_eq!(fields(&body)[&b'C'], "23503");
        }
        if t == b'Z' {
            break;
        }
    }
    assert!(kinds.contains(&b'E'), "{kinds:?}");
    // 暗黙トランザクションは全体が取り消され、何も残らない。
    send_simple_query(&mut s, "SELECT id FROM cd ORDER BY id LIMIT 10");
    let _ = read_row_description(&mut s);
    let (t, _) = read_message(&mut s);
    assert_eq!(t, b'C');
    assert_eq!(read_ready_for_query_status(&mut s), b'I');
}

#[test]
fn extended_protocol_returns_no_data_and_the_set_constraints_tag() {
    let (mut s, _g) = connect();
    expect_tag(&mut s, "BEGIN", "BEGIN", b'T');

    send_length_prefixed_message(
        &mut s,
        b'P',
        &parse_body("", "SET CONSTRAINTS ALL DEFERRED", 0),
    );
    send_length_prefixed_message(&mut s, b'B', &bind_body("", ""));
    let mut describe = vec![b'P'];
    describe.extend_from_slice(b"\0");
    send_length_prefixed_message(&mut s, b'D', &describe);
    send_length_prefixed_message(&mut s, b'E', &execute_body("", 0));
    send_length_prefixed_message(&mut s, b'S', &[]);
    let mut kinds = Vec::new();
    let mut tag = String::new();
    loop {
        let (t, body) = read_message(&mut s);
        kinds.push(t);
        if t == b'C' {
            tag = String::from_utf8_lossy(&body[..body.len().saturating_sub(1)]).to_string();
        }
        if t == b'Z' {
            assert_eq!(body.last().copied(), Some(b'T'));
            break;
        }
    }
    // ParseComplete・BindComplete・NoData・CommandComplete・ReadyForQuery。
    assert_eq!(kinds, vec![b'1', b'2', b'n', b'C', b'Z']);
    assert_eq!(tag, "SET CONSTRAINTS");

    // 拡張クエリでも遅延が効き、切り替え時の違反は ErrorResponse になる。
    for (sql, kinds_expected) in [
        (
            "INSERT INTO ci (id, pid) VALUES (1, 99)",
            vec![b'1', b'2', b'C', b'Z'],
        ),
        (
            "SET CONSTRAINTS ALL IMMEDIATE",
            vec![b'1', b'2', b'E', b'Z'],
        ),
    ] {
        send_length_prefixed_message(&mut s, b'P', &parse_body("", sql, 0));
        send_length_prefixed_message(&mut s, b'B', &bind_body("", ""));
        send_length_prefixed_message(&mut s, b'E', &execute_body("", 0));
        send_length_prefixed_message(&mut s, b'S', &[]);
        let mut kinds = Vec::new();
        loop {
            let (t, _) = read_message(&mut s);
            kinds.push(t);
            if t == b'Z' {
                break;
            }
        }
        assert_eq!(kinds, kinds_expected, "{sql}");
    }
}
