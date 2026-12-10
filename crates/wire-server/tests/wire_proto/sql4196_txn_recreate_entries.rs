//! 同じ Tx で消した表の作り直しの後の参照を、生バイトの wire クライアントで固定する（SQL-80 のポインタ、Issue #4196。
//! 設計記録: `docs/design/explicit-transaction.md`「#4196 の実装記録」）。
//!
//! psql 形（文末 `;` の単独送信）・複数文メッセージ（暗黙 Tx）・COPY・EXPLAIN・DDL の前に Bind した portal・
//! `search_path = public, s` を、alice・bob・carol の 3 接続で確かめる。bob・carol は同じキーの行と同名の SCHEMA `s` を持つ。

use crate::common::*;
use crate::explain_ddl_wire::{
    assert_no_leak, connect_three, error_fields, expect_error, expect_tag, new_core, simple,
};

use std::net::TcpStream;

const CREATE_NEW: &str = "CREATE TABLE t (id BIGINT PRIMARY KEY, w TEXT);";

/// alice の表 `t`・SCHEMA `s`・`s.t` と、bob・carol の同じキーの行・同名の SCHEMA `s` を用意する。
fn seed(a: &mut TcpStream, b: &mut TcpStream, c: &mut TcpStream) {
    expect_tag(
        a,
        "CREATE TABLE t (id BIGINT PRIMARY KEY, v BIGINT);",
        "CREATE TABLE",
        b'I',
    );
    expect_tag(a, "CREATE SCHEMA s;", "CREATE SCHEMA", b'I');
    expect_tag(
        a,
        "CREATE TABLE s.t (id BIGINT PRIMARY KEY, body TEXT);",
        "CREATE TABLE",
        b'I',
    );
    expect_tag(
        a,
        "INSERT INTO s.t (id, body) VALUES (1, 's-row');",
        "INSERT 0 1",
        b'I',
    );
    expect_tag(
        a,
        "INSERT INTO t (id, v) VALUES (1, 10);",
        "INSERT 0 1",
        b'I',
    );
    for other in [b, c] {
        expect_tag(
            other,
            "INSERT INTO t (id, v) VALUES (1, 10);",
            "INSERT 0 1",
            b'I',
        );
        expect_tag(other, "CREATE SCHEMA s;", "CREATE SCHEMA", b'I');
        expect_tag(
            other,
            "CREATE TABLE s.t (id BIGINT PRIMARY KEY, body TEXT);",
            "CREATE TABLE",
            b'I',
        );
        expect_tag(
            other,
            "INSERT INTO s.t (id, body) VALUES (1, 'x');",
            "INSERT 0 1",
            b'I',
        );
    }
}

/// 応答メッセージを ReadyForQuery まで読み、`(完了タグの並び, エラー（SQLSTATE・文言）, 状態)` を返す。
fn drain(stream: &mut TcpStream) -> (Vec<String>, Option<(String, String)>, u8) {
    let (mut tags, mut err) = (Vec::new(), None);
    loop {
        let (kind, body) = read_message(stream);
        match kind {
            b'C' => {
                let end = body.iter().position(|b| *b == 0).unwrap_or(body.len());
                tags.push(String::from_utf8_lossy(&body[..end]).into_owned());
            }
            b'E' => err = Some(error_fields(&body)),
            b'Z' => return (tags, err, body.first().copied().unwrap_or(0)),
            _ => {}
        }
    }
}

/// 他の 2 接続から見て、bob・carol の `s.t` が 1 行（`x`）のまま、alice の新しい行が見えないこと。
fn others_untouched(b: &mut TcpStream, c: &mut TcpStream) {
    for s in [b, c] {
        assert_eq!(simple(s, "SELECT id, body FROM s.t;").rows, ["1|x"]);
    }
}

/// psql 形: DROP → CREATE の後、新しい列は読め、旧列は `42703` で Tx は `E`。ROLLBACK で旧定義の行へ戻る。
#[test]
fn psql_style_references_after_recreate() {
    let (core, _g) = new_core("sql4196-wire-psql");
    let (mut a, mut b, mut c) = connect_three(core);
    seed(&mut a, &mut b, &mut c);
    expect_tag(&mut a, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut a, "DROP TABLE t;", "DROP TABLE", b'T');
    expect_tag(&mut a, CREATE_NEW, "CREATE TABLE", b'T');
    let r = simple(&mut a, "SELECT w FROM t;");
    assert_eq!((r.rows.len(), r.status), (0, b'T'));
    let msg = expect_error(&mut a, "SELECT v FROM t;", "42703", b'E');
    assert_no_leak(&msg, &["bob", "carol"]);
    expect_tag(&mut a, "ROLLBACK;", "ROLLBACK", b'I');
    assert_eq!(simple(&mut a, "SELECT id, v FROM t;").rows, ["1|10"]);
    others_untouched(&mut b, &mut c);

    expect_tag(&mut a, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut a, "DROP TABLE t;", "DROP TABLE", b'T');
    expect_tag(&mut a, CREATE_NEW, "CREATE TABLE", b'T');
    expect_tag(
        &mut a,
        "INSERT INTO t (id, w) VALUES (2, 'zz9');",
        "INSERT 0 1",
        b'T',
    );
    expect_tag(&mut a, "COMMIT;", "COMMIT", b'I');
    assert_eq!(simple(&mut a, "SELECT id, w FROM t;").rows, ["2|zz9"]);
    assert!(!simple(&mut b, "SELECT id, w FROM t;").has("zz9"));
    assert!(!simple(&mut c, "SELECT id, w FROM t;").has("zz9"));
    others_untouched(&mut b, &mut c);
}

/// 複数文メッセージ（暗黙 Tx）: 全体が 1 つの単位になり、後の文の失敗で DROP・CREATE ごと戻る。
#[test]
fn multi_statement_message_commits_or_aborts_as_a_whole() {
    let (core, _g) = new_core("sql4196-wire-implicit");
    let (mut a, mut b, mut c) = connect_three(core);
    seed(&mut a, &mut b, &mut c);
    send_simple_query(
        &mut a,
        "DROP TABLE t; CREATE TABLE t (id BIGINT PRIMARY KEY, w TEXT); INSERT INTO t (id, w) VALUES (2, 'zz9'); SELECT w FROM t;",
    );
    let (tags, err, status) = drain(&mut a);
    assert_eq!(
        tags,
        ["DROP TABLE", "CREATE TABLE", "INSERT 0 1", "SELECT 1"]
    );
    assert!(err.is_none());
    assert_eq!(status, b'I');
    assert_eq!(simple(&mut a, "SELECT id, w FROM t;").rows, ["2|zz9"]);
    others_untouched(&mut b, &mut c);

    let (core, _g2) = new_core("sql4196-wire-implicit-fail");
    let (mut a, mut b, mut c) = connect_three(core);
    seed(&mut a, &mut b, &mut c);
    send_simple_query(
        &mut a,
        "DROP TABLE t; CREATE TABLE t (id BIGINT PRIMARY KEY, w TEXT); SELECT v FROM t;",
    );
    let (tags, err, status) = drain(&mut a);
    assert_eq!(tags, ["DROP TABLE", "CREATE TABLE"]);
    assert_eq!(err.map(|e| e.0).as_deref(), Some("42703"));
    assert_eq!(status, b'I');
    assert_eq!(simple(&mut a, "SELECT id, v FROM t;").rows, ["1|10"]);
    others_untouched(&mut b, &mut c);
}

/// `drain_copy_data` の戻り値。
struct DrainedCopy {
    data: Vec<u8>,
    tags: Vec<String>,
    err: Option<(String, String)>,
    status: u8,
}

/// 応答を ReadyForQuery まで読み、CopyData の本体を連結して返す（`drain` の内容に足す）。
fn drain_copy_data(stream: &mut TcpStream) -> DrainedCopy {
    let (mut data, mut tags, mut err) = (Vec::new(), Vec::new(), None);
    loop {
        let (kind, body) = read_message(stream);
        match kind {
            b'd' => data.extend_from_slice(&body),
            b'C' => {
                let end = body.iter().position(|b| *b == 0).unwrap_or(body.len());
                tags.push(String::from_utf8_lossy(&body[..end]).into_owned());
            }
            b'E' => err = Some(error_fields(&body)),
            b'Z' => {
                return DrainedCopy {
                    data,
                    tags,
                    err,
                    status: body.first().copied().unwrap_or(0),
                }
            }
            _ => {}
        }
    }
}

/// psql 形の COPY: 作り直しと同じ Tx で、旧列は `42703` で Tx は `E`（ROLLBACK で旧行へ戻る）。
/// 新しい列へは取り込め、`COPY TO` は新しい 2 行だけを返す。
#[test]
fn psql_style_copy_after_recreate() {
    let (core, _g) = new_core("sql4196-wire-copy");
    let (mut a, mut b, mut c) = connect_three(core);
    seed(&mut a, &mut b, &mut c);
    expect_tag(&mut a, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut a, "DROP TABLE t;", "DROP TABLE", b'T');
    expect_tag(&mut a, CREATE_NEW, "CREATE TABLE", b'T');
    send_simple_query(&mut a, "COPY t (v) FROM STDIN;");
    let (_, err, status) = drain(&mut a);
    assert_eq!(err.map(|e| e.0).as_deref(), Some("42703"));
    assert_eq!(status, b'E');
    expect_tag(&mut a, "ROLLBACK;", "ROLLBACK", b'I');
    assert_eq!(simple(&mut a, "SELECT id, v FROM t;").rows, ["1|10"]);
    others_untouched(&mut b, &mut c);

    expect_tag(&mut a, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut a, "DROP TABLE t;", "DROP TABLE", b'T');
    expect_tag(&mut a, CREATE_NEW, "CREATE TABLE", b'T');
    send_simple_query(&mut a, "COPY t (id, w) FROM STDIN;");
    let (kind, _) = read_message(&mut a);
    assert_eq!(kind, b'G', "CopyInResponse");
    send_length_prefixed_message(&mut a, b'd', b"1\ta\n2\tb\n");
    send_length_prefixed_message(&mut a, b'c', b"");
    assert_eq!(drain(&mut a), (vec!["COPY 2".to_string()], None, b'T'));
    send_simple_query(&mut a, "COPY t TO STDOUT;");
    let DrainedCopy {
        data,
        tags,
        err,
        status,
    } = drain_copy_data(&mut a);
    assert_eq!(
        (tags, err.is_none(), status),
        (vec!["COPY 2".to_string()], true, b'T')
    );
    let text = String::from_utf8_lossy(&data).into_owned();
    let mut lines: Vec<&str> = text.lines().collect();
    lines.sort_unstable();
    assert_eq!(lines, ["1\ta", "2\tb"], "{text:?}");
    expect_tag(&mut a, "COMMIT;", "COMMIT", b'I');
    assert_eq!(
        simple(&mut a, "SELECT id, w FROM t ORDER BY id;").rows,
        ["1|a", "2|b"]
    );
    others_untouched(&mut b, &mut c);
}

/// EXPLAIN は作り直した定義で解決する（旧列は `42703`）。
#[test]
fn psql_style_explain_after_recreate() {
    let (core, _g) = new_core("sql4196-wire-explain");
    let (mut a, mut b, mut c) = connect_three(core);
    seed(&mut a, &mut b, &mut c);
    expect_tag(&mut a, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut a, "DROP TABLE t;", "DROP TABLE", b'T');
    expect_tag(&mut a, CREATE_NEW, "CREATE TABLE", b'T');
    let r = simple(&mut a, "EXPLAIN SELECT w FROM t;");
    assert_eq!(r.status, b'T');
    assert!(!r.rows.is_empty());
    let msg = expect_error(&mut a, "EXPLAIN SELECT v FROM t;", "42703", b'E');
    assert_no_leak(&msg, &["bob", "carol"]);
    expect_tag(&mut a, "ROLLBACK;", "ROLLBACK", b'I');
    others_untouched(&mut b, &mut c);
}

/// DDL の前に Parse・Bind した portal は、作り直しの後の Execute で固定文言の `0A000` になる。Tx は `E`。
// intentional: docs/design/explicit-transaction.md
#[test]
fn portal_bound_before_recreate_is_rejected() {
    let (core, _g) = new_core("sql4196-wire-portal");
    let (mut a, mut b, mut c) = connect_three(core);
    seed(&mut a, &mut b, &mut c);
    expect_tag(&mut a, "BEGIN;", "BEGIN", b'T');
    send_length_prefixed_message(&mut a, b'P', &parse_body("", "SELECT v FROM t", 0));
    send_length_prefixed_message(&mut a, b'B', &bind_body("p1", ""));
    send_length_prefixed_message(&mut a, b'S', b"");
    assert_eq!(read_message(&mut a).0, b'1');
    assert_eq!(read_message(&mut a).0, b'2');
    assert_eq!(read_ready_for_query_status(&mut a), b'T');
    expect_tag(&mut a, "DROP TABLE t;", "DROP TABLE", b'T');
    expect_tag(&mut a, CREATE_NEW, "CREATE TABLE", b'T');
    send_length_prefixed_message(&mut a, b'E', &execute_body("p1", 0));
    send_length_prefixed_message(&mut a, b'S', b"");
    let (tags, err, status) = drain(&mut a);
    assert!(tags.is_empty());
    let (code, msg) = err.expect("error");
    assert_eq!(code, "0A000");
    assert!(
        msg.contains("the portal was bound before DDL in this transaction; bind it again"),
        "{msg}"
    );
    assert_no_leak(&msg, &["bob", "carol"]);
    assert_eq!(status, b'E');
    expect_tag(&mut a, "ROLLBACK;", "ROLLBACK", b'I');
    assert_eq!(simple(&mut a, "SELECT id, v FROM t;").rows, ["1|10"]);
}

/// `search_path = public, s`: 未修飾の `t` は作り直した `public.t` へ解決し、`s.t` は変わらない。
#[test]
fn later_schema_in_search_path_is_untouched() {
    let (core, _g) = new_core("sql4196-wire-path");
    let (mut a, mut b, mut c) = connect_three(core);
    seed(&mut a, &mut b, &mut c);
    expect_tag(&mut a, "SET search_path = public, s;", "SET", b'I');
    expect_tag(&mut a, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut a, "DROP TABLE t;", "DROP TABLE", b'T');
    expect_tag(&mut a, CREATE_NEW, "CREATE TABLE", b'T');
    expect_tag(
        &mut a,
        "INSERT INTO t (id, w) VALUES (2, 'zz9');",
        "INSERT 0 1",
        b'T',
    );
    expect_tag(&mut a, "UPDATE t SET w = 'u';", "UPDATE 1", b'T');
    expect_tag(&mut a, "COMMIT;", "COMMIT", b'I');
    assert_eq!(simple(&mut a, "SELECT id, w FROM t;").rows, ["2|u"]);
    assert_eq!(
        simple(&mut a, "SELECT id, body FROM s.t;").rows,
        ["1|s-row"]
    );
    others_untouched(&mut b, &mut c);
}
