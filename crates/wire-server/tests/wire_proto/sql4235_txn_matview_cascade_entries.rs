//! matview を道連れにする `CASCADE` の後の参照を、生バイトの wire クライアントで固定する（SQL-80 のポインタ、Issue #4235。
//! 設計記録: `docs/design/explicit-transaction.md`「#4235 の実装記録」）。
//!
//! psql 形（文末 `;` の単独送信）・複数文メッセージ（暗黙 Tx）・COPY を、alice・bob・carol の 3 接続で確かめる。
//! bob・carol は同じ共有表 `u` に自分の行を持つ。

use crate::common::*;
use crate::explain_ddl_wire::{
    assert_no_leak, connect_three, error_fields, expect_error, expect_tag, new_core, simple,
};

use std::net::TcpStream;

fn seed(a: &mut TcpStream, b: &mut TcpStream, c: &mut TcpStream) {
    for q in [
        "CREATE TABLE t (id BIGINT PRIMARY KEY, body TEXT);",
        "CREATE TABLE u (id BIGINT PRIMARY KEY, body TEXT);",
        "INSERT INTO t (id, body) VALUES (1, 'a');",
        "INSERT INTO u (id, body) VALUES (7, 'x');",
        "CREATE VIEW v AS SELECT id FROM t;",
        "CREATE MATERIALIZED VIEW mv AS SELECT id FROM t;",
        "CREATE MATERIALIZED VIEW mvv AS SELECT id FROM v;",
        "CREATE MATERIALIZED VIEW mvu AS SELECT id FROM u;",
    ] {
        send_simple_query(a, q);
        let (_, err, _) = drain(a);
        assert!(err.is_none(), "{q}: {err:?}");
    }
    for (other, id) in [(b, 101), (c, 201)] {
        expect_tag(
            other,
            &format!("INSERT INTO u (id, body) VALUES ({id}, 'o');"),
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

/// bob・carol の観測が alice の未確定の変更に左右されない。
fn others_untouched(b: &mut TcpStream, c: &mut TcpStream) {
    assert_eq!(simple(b, "SELECT id FROM u;").rows, ["101"]);
    assert_eq!(simple(c, "SELECT id FROM u;").rows, ["201"]);
}

const CASCADES: [(&str, &str); 2] = [
    ("DROP TABLE t CASCADE;", "DROP TABLE"),
    ("DROP VIEW v CASCADE;", "DROP VIEW"),
];

/// psql 形: CASCADE の後、生存側は読め、消えた matview は `42P01` で Tx は `E`。ROLLBACK で matview の行が戻る。
#[test]
fn psql_style_references_after_cascade() {
    for (cascade, tag) in CASCADES {
        let (core, _g) = new_core("sql4235-wire-psql");
        let (mut a, mut b, mut c) = connect_three(core);
        seed(&mut a, &mut b, &mut c);
        expect_tag(&mut a, "BEGIN;", "BEGIN", b'T');
        expect_tag(&mut a, cascade, tag, b'T');
        let r = simple(&mut a, "SELECT id FROM mvu;");
        assert_eq!((r.rows, r.status), (vec!["7".to_string()], b'T'));
        // 未確定の消去は他の 2 接続から見えない。
        assert_eq!(simple(&mut b, "SELECT id FROM t;").status, b'I');
        others_untouched(&mut b, &mut c);
        let msg = expect_error(&mut a, "SELECT id FROM mvv;", "42P01", b'E');
        assert_no_leak(&msg, &["bob", "carol"]);
        expect_tag(&mut a, "ROLLBACK;", "ROLLBACK", b'I');
        assert_eq!(simple(&mut a, "SELECT id FROM mvv;").rows, ["1"]);
        assert_eq!(simple(&mut a, "SELECT id FROM mv;").rows, ["1"]);
        others_untouched(&mut b, &mut c);
    }
}

/// 複数文メッセージ（暗黙 Tx）: CASCADE と生存側の書き込みが 1 単位で確定し、消えた matview の参照を含めば全体が戻る。
#[test]
fn multi_statement_message_commits_or_aborts_as_a_whole() {
    let (core, _g) = new_core("sql4235-wire-implicit");
    let (mut a, mut b, mut c) = connect_three(core);
    seed(&mut a, &mut b, &mut c);
    send_simple_query(
        &mut a,
        "DROP TABLE t CASCADE; INSERT INTO u (id, body) VALUES (8, 'y'); SELECT id FROM mvu;",
    );
    let (tags, err, status) = drain(&mut a);
    assert_eq!(tags, ["DROP TABLE", "INSERT 0 1", "SELECT 1"]);
    assert!(err.is_none());
    assert_eq!(status, b'I');
    assert_eq!(simple(&mut a, "SELECT id FROM u;").rows, ["7", "8"]);
    expect_error(&mut a, "SELECT id FROM mv;", "42P01", b'I');
    others_untouched(&mut b, &mut c);

    let (core, _g2) = new_core("sql4235-wire-implicit-fail");
    let (mut a, mut b, mut c) = connect_three(core);
    seed(&mut a, &mut b, &mut c);
    send_simple_query(
        &mut a,
        "DROP TABLE t CASCADE; INSERT INTO u (id, body) VALUES (8, 'y'); SELECT id FROM mv;",
    );
    let (tags, err, status) = drain(&mut a);
    assert_eq!(tags, ["DROP TABLE", "INSERT 0 1"]);
    assert_eq!(err.map(|e| e.0).as_deref(), Some("42P01"));
    assert_eq!(status, b'I');
    assert_eq!(simple(&mut a, "SELECT id FROM u;").rows, ["7"]);
    assert_eq!(simple(&mut a, "SELECT id FROM mv;").rows, ["1"]);
    others_untouched(&mut b, &mut c);
}

/// psql 形の COPY: CASCADE と同じ Tx で生存側の表へ取り込め、ROLLBACK で戻る。
#[test]
fn psql_style_copy_after_cascade() {
    let (core, _g) = new_core("sql4235-wire-copy");
    let (mut a, mut b, mut c) = connect_three(core);
    seed(&mut a, &mut b, &mut c);
    expect_tag(&mut a, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut a, "DROP TABLE t CASCADE;", "DROP TABLE", b'T');
    send_simple_query(&mut a, "COPY u (id, body) FROM STDIN;");
    let (kind, _) = read_message(&mut a);
    assert_eq!(kind, b'G', "CopyInResponse");
    send_length_prefixed_message(&mut a, b'd', b"61\ta\n62\tb\n");
    send_length_prefixed_message(&mut a, b'c', b"");
    assert_eq!(drain(&mut a), (vec!["COPY 2".to_string()], None, b'T'));
    assert_eq!(simple(&mut a, "SELECT id FROM u;").rows, ["7", "61", "62"]);
    others_untouched(&mut b, &mut c);
    expect_tag(&mut a, "ROLLBACK;", "ROLLBACK", b'I');
    assert_eq!(simple(&mut a, "SELECT id FROM u;").rows, ["7"]);
    others_untouched(&mut b, &mut c);
}
