//! `removed` の残形（SCHEMA 配下を除く）の後の参照を、生バイトの wire クライアントで固定する（SQL-80 のポインタ、
//! Issue #4335。設計記録: `docs/design/explicit-transaction.md`「#4335 の実装記録」）。
//!
//! psql 形（文末 `;` の単独送信）・複数文メッセージ（暗黙 Tx）・`COPY`・拡張クエリを、alice・bob・carol の
//! 3 接続で確かめる。

use crate::common::*;
use crate::explain_ddl_wire::{
    connect_three, expect_error, expect_tag, extended, new_core, send_extended, simple,
};

use std::net::TcpStream;

const NEW_N: &str = "CREATE TABLE n (id BIGINT PRIMARY KEY, w TEXT);";

/// alice の表 `b` とビュー `n` を用意し、bob・carol は `b` に同じキーの行を持つ。
fn seed(a: &mut TcpStream, b: &mut TcpStream, c: &mut TcpStream) {
    expect_tag(
        a,
        "CREATE TABLE b (id BIGINT PRIMARY KEY, x BIGINT);",
        "CREATE TABLE",
        b'I',
    );
    expect_tag(a, "CREATE VIEW n AS SELECT id FROM b;", "CREATE VIEW", b'I');
    for s in [a, b, c] {
        expect_tag(
            s,
            "INSERT INTO b (id, x) VALUES (1, 10);",
            "INSERT 0 1",
            b'I',
        );
    }
}

/// 他の 2 接続から見て `n` は旧定義のビューのまま（未確定の DDL は見えない）。
fn others_see_the_old_view(b: &mut TcpStream, c: &mut TcpStream) {
    for s in [b, c] {
        assert_eq!(simple(s, "SELECT id FROM n;").rows, ["1"]);
    }
}

/// psql 形: ビュー名を表が取り直した後、旧定義を見ずに読み書きでき、拡張クエリも同じ表を読む。
#[test]
fn psql_style_and_extended_references_after_a_view_name_becomes_a_table() {
    let (core, _g) = new_core("sql4335-wire-psql");
    let (mut a, mut b, mut c) = connect_three(core);
    seed(&mut a, &mut b, &mut c);
    expect_tag(&mut a, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut a, "DROP VIEW n;", "DROP VIEW", b'T');
    expect_tag(&mut a, NEW_N, "CREATE TABLE", b'T');
    expect_tag(
        &mut a,
        "INSERT INTO n (id, w) VALUES (2, 'zz9');",
        "INSERT 0 1",
        b'T',
    );
    let r = simple(&mut a, "SELECT id, w FROM n;");
    assert_eq!(
        (r.rows.as_slice(), r.status),
        (&["2|zz9".to_string()][..], b'T')
    );
    let r = extended(&mut a, "SELECT id, w FROM n");
    assert_eq!(r.rows, ["2|zz9"]);
    assert!(!extended(&mut a, "EXPLAIN SELECT id FROM n").rows.is_empty());
    send_extended(&mut a, "UPDATE n SET w = 'zz9' WHERE id = 2");
    loop {
        match read_message(&mut a) {
            (b'E', _) => panic!("unexpected error"),
            (b'C', body) => assert_eq!(body, b"UPDATE 1\0"),
            (b'Z', body) => {
                assert_eq!(body, b"T");
                break;
            }
            _ => {}
        }
    }
    others_see_the_old_view(&mut b, &mut c);
    expect_tag(&mut a, "COMMIT;", "COMMIT", b'I');
    assert_eq!(simple(&mut a, "SELECT id, w FROM n;").rows, ["2|zz9"]);
}

/// 複数文メッセージ（暗黙 Tx）と `COPY TO STDOUT`: 置換したビューは新しい定義を読み、ROLLBACK で旧定義へ戻る。
#[test]
fn implicit_message_and_rollback_after_replace() {
    let (core, _g) = new_core("sql4335-wire-replace");
    let (mut a, mut b, mut c) = connect_three(core);
    seed(&mut a, &mut b, &mut c);
    expect_tag(&mut a, "BEGIN;", "BEGIN", b'T');
    expect_tag(
        &mut a,
        "CREATE OR REPLACE VIEW n AS SELECT id, x FROM b;",
        "CREATE VIEW",
        b'T',
    );
    assert_eq!(simple(&mut a, "SELECT id, x FROM n;").rows, ["1|10"]);
    others_see_the_old_view(&mut b, &mut c);
    expect_tag(&mut a, "ROLLBACK;", "ROLLBACK", b'I');
    expect_error(&mut a, "SELECT x FROM n;", "42703", b'I');

    send_simple_query(
        &mut a,
        "DROP VIEW n; CREATE TABLE n (id BIGINT PRIMARY KEY, w TEXT); INSERT INTO n (id, w) VALUES (3, 'q'); COPY n TO STDOUT;",
    );
    let mut data = Vec::new();
    loop {
        let (kind, body) = read_message(&mut a);
        match kind {
            b'd' => data.extend_from_slice(&body),
            b'E' => panic!("unexpected error"),
            b'Z' => break,
            _ => {}
        }
    }
    assert_eq!(String::from_utf8_lossy(&data), "3\tq\n");
    assert_eq!(simple(&mut a, "SELECT id, w FROM n;").rows, ["3|q"]);
}

/// 改名して元の名前へ戻す形は固定文言の `0A000` のまま（意図的な拒否）。
// intentional: docs/design/explicit-transaction.md
#[test]
fn rename_back_stays_rejected() {
    let (core, _g) = new_core("sql4335-wire-rename-back");
    let (mut a, mut b, mut c) = connect_three(core);
    seed(&mut a, &mut b, &mut c);
    expect_tag(&mut a, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut a, "ALTER TABLE b RENAME TO b2;", "ALTER TABLE", b'T');
    expect_tag(&mut a, "ALTER TABLE b2 RENAME TO b;", "ALTER TABLE", b'T');
    expect_error(&mut a, "SELECT 1;", "0A000", b'E');
    expect_tag(&mut a, "ROLLBACK;", "ROLLBACK", b'I');
}
