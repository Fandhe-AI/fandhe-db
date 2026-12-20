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

/// 簡易クエリ 1 通の応答を ReadyForQuery まで集める（`(種別, 本文)` の列。最後は `Z`）。
fn collect(s: &mut TcpStream, sql: &str) -> Vec<(u8, Vec<u8>)> {
    send_simple_query(s, sql);
    let mut out = Vec::new();
    loop {
        let (t, body) = read_message(s);
        out.push((t, body.clone()));
        if t == b'Z' {
            return out;
        }
    }
}

/// エラー応答の SQLSTATE（無ければ `None`）。
fn error_code(msgs: &[(u8, Vec<u8>)]) -> Option<String> {
    msgs.iter()
        .find(|(t, _)| *t == b'E')
        .map(|(_, b)| fields(b)[&b'C'].clone())
}

/// 行の有無（`SELECT id FROM <table>` の DataRow 件数）。
fn count_rows(s: &mut TcpStream, table: &str) -> usize {
    collect(s, &format!("SELECT id FROM {table} ORDER BY id LIMIT 10"))
        .iter()
        .filter(|(t, _)| *t == b'D')
        .count()
}

/// 暗黙トランザクションの複数文メッセージ（PostgreSQL と同じくメッセージ全体が 1 つのブロック）では、
/// 先頭の `SET CONSTRAINTS ... DEFERRED` が後続の書き込みに効く。効かなければ `23503` で失敗する形で固定する。
#[test]
fn implicit_transaction_applies_the_switch_to_following_statements() {
    let (mut s, _g) = connect();
    // 対照: SET が無ければ、孤児の子行が文末の検査で失敗し、親も残らない（全体が取り消される）。
    let msgs = collect(
        &mut s,
        "INSERT INTO ci (id, pid) VALUES (1, 99); INSERT INTO p (id) VALUES (99)",
    );
    assert_eq!(error_code(&msgs).as_deref(), Some("23503"), "control");
    assert_eq!(count_rows(&mut s, "ci"), 0);
    assert_eq!(count_rows(&mut s, "p"), 0);

    // 切り替えが効けば、後から親が入って COMMIT で成功する。警告（`N`）は出ない。
    let msgs = collect(
        &mut s,
        "SET CONSTRAINTS ci_fk DEFERRED; INSERT INTO ci (id, pid) VALUES (1, 99); INSERT INTO p (id) VALUES (99)",
    );
    assert_eq!(error_code(&msgs), None, "{msgs:?}");
    assert!(
        msgs.iter().all(|(t, _)| *t != b'N'),
        "no warning in an implicit block"
    );
    assert_eq!(count_rows(&mut s, "ci"), 1);
    assert_eq!(count_rows(&mut s, "p"), 1);

    // 効果はメッセージの終わりまで。次のメッセージ（autocommit）では宣言どおり即時に検査する。
    let msgs = collect(&mut s, "INSERT INTO ci (id, pid) VALUES (2, 77)");
    assert_eq!(error_code(&msgs).as_deref(), Some("23503"));
    assert_eq!(count_rows(&mut s, "ci"), 1);
}

/// 書き込みが最後だけ・読み取りだけの複数文メッセージでも、`SET CONSTRAINTS` は暗黙ブロックの中で警告なく効く。
/// 切り替えた孤児の書き込みは COMMIT の検査で `23503` になり、何も残らない。
#[test]
fn implicit_block_without_a_leading_write_still_applies_the_switch() {
    let (mut s, _g) = connect();
    let msgs = collect(&mut s, "SET CONSTRAINTS ALL DEFERRED; SELECT 1");
    assert_eq!(error_code(&msgs), None);
    assert!(msgs.iter().all(|(t, _)| *t != b'N'), "{msgs:?}");
    let tags: Vec<String> = msgs
        .iter()
        .filter(|(t, _)| *t == b'C')
        .map(|(_, b)| String::from_utf8_lossy(&b[..b.len().saturating_sub(1)]).to_string())
        .collect();
    assert_eq!(tags, ["SET CONSTRAINTS", "SELECT 1"]);

    let msgs = collect(
        &mut s,
        "SET CONSTRAINTS ci_fk DEFERRED; INSERT INTO ci (id, pid) VALUES (1, 99)",
    );
    assert_eq!(error_code(&msgs).as_deref(), Some("23503"), "{msgs:?}");
    assert_eq!(count_rows(&mut s, "ci"), 0);
}

/// `BEGIN` を含むメッセージは従来どおり逐次実行で、`SET CONSTRAINTS` はそのブロックの中で効く。
#[test]
fn explicit_block_in_one_message_applies_the_switch() {
    let (mut s, _g) = connect();
    let msgs = collect(
        &mut s,
        "BEGIN; SET CONSTRAINTS ci_fk DEFERRED; INSERT INTO ci (id, pid) VALUES (1, 99); INSERT INTO p (id) VALUES (99); COMMIT",
    );
    assert_eq!(error_code(&msgs), None, "{msgs:?}");
    assert_eq!(count_rows(&mut s, "ci"), 1);
}
