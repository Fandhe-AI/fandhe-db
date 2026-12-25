//! DDL を積んだ Tx での `EXPLAIN (VERBOSE)`（SQL-80・SQL-76 のポインタ、Issue #4051。engine 側は Issue #3775。
//! 設計記録: `docs/design/explicit-transaction.md`「#3775 の実装記録」「#4051 の実装記録」）を、
//! 生バイトの wire クライアント越しに検証する結合テスト。
//!
//! psql の `BEGIN; ALTER TABLE ...; EXPLAIN (VERBOSE) ...` の形（簡易クエリ）・複数文メッセージの暗黙 Tx・
//! 拡張クエリ（Parse・Describe・Bind・Execute）で、QUERY PLAN の行・完了タグ・ReadyForQuery の状態・
//! ErrorResponse の SQLSTATE を固定する。サーバーはポート 0・一意な一時ディレクトリで独立させる。
//! 3 テナント（alice・bob・carol）で他テナントの値が出力・エラーに現れないことも固定する。

use crate::common;
use crate::explain_ddl_wire::*;

use std::net::TcpStream;

use common::*;

const ADD_EXTRA: &str = "ALTER TABLE t ADD COLUMN extra TEXT;";

fn seed(stream: &mut TcpStream) {
    expect_tag(
        stream,
        "CREATE TABLE t (id BIGINT PRIMARY KEY, n INTEGER, body TEXT);",
        "CREATE TABLE",
        b'I',
    );
    expect_tag(
        stream,
        "CREATE TABLE u (id BIGINT PRIMARY KEY, body TEXT);",
        "CREATE TABLE",
        b'I',
    );
    expect_tag(
        stream,
        "INSERT INTO t (id, n, body) VALUES (1, 10, 'a'), (2, 20, 'b'), (3, 30, 'c') USING OPERATION_ID 'w3775-t';",
        "INSERT 0 3",
        b'I',
    );
    expect_tag(
        stream,
        "INSERT INTO u (id, body) VALUES (1, 'x'), (2, 'y') USING OPERATION_ID 'w3775-u';",
        "INSERT 0 2",
        b'I',
    );
}

fn count_rows(stream: &mut TcpStream, sql: &str) -> usize {
    simple(stream, sql).rows.len()
}

#[test]
fn psql_style_verbose_after_alter_table() {
    let (core, _guard) = new_core("sql3775-psql-wire");
    let (mut alice, _bob, _carol) = connect_three(core);
    seed(&mut alice);
    expect_tag(&mut alice, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut alice, ADD_EXTRA, "ALTER TABLE", b'T');
    for sql in [
        "EXPLAIN (VERBOSE) SELECT * FROM t;",
        "EXPLAIN VERBOSE SELECT id, extra FROM t;",
        "EXPLAIN (VERBOSE) SELECT n, count(*) FROM t GROUP BY n;",
        "EXPLAIN (VERBOSE) UPDATE t SET n = 1 WHERE id = 1 RETURNING extra;",
        "EXPLAIN (VERBOSE) DELETE FROM t WHERE id = 1 RETURNING id, extra;",
        // Issue #4043 で受理した結合形。
        "EXPLAIN (VERBOSE) UPDATE t SET body = u.body FROM u WHERE t.id = u.id RETURNING t.extra;",
    ] {
        let r = simple(&mut alice, sql);
        assert_eq!(r.cols, vec!["QUERY PLAN".to_string()], "{sql}");
        assert_eq!((r.tag.as_str(), r.status), ("EXPLAIN", b'T'), "{sql}");
        if !sql.contains("count(*)") {
            assert!(r.has("output:") && r.has("extra"), "{sql}: {:?}", r.rows);
        }
    }
    // 同じ Tx で作った表も VERBOSE で受理される。
    expect_tag(
        &mut alice,
        "CREATE TABLE v (id BIGINT PRIMARY KEY, extra TEXT);",
        "CREATE TABLE",
        b'T',
    );
    let r = simple(&mut alice, "EXPLAIN (VERBOSE) SELECT * FROM v;");
    assert_eq!((r.tag.as_str(), r.status), ("EXPLAIN", b'T'));
    assert!(r.has("extra"), "{:?}", r.rows);
    // VERBOSE は書き込まない。
    assert_eq!(count_rows(&mut alice, "SELECT id FROM t;"), 3);
    expect_tag(&mut alice, "ROLLBACK;", "ROLLBACK", b'I');
    // ROLLBACK の後は足した列が見えない。
    let r = simple(&mut alice, "EXPLAIN (VERBOSE) SELECT * FROM t;");
    assert!(!r.has("extra"), "{:?}", r.rows);
    expect_error(&mut alice, "SELECT extra FROM t;", "42703", b'I');
    expect_error(&mut alice, "SELECT id FROM v;", "42P01", b'I');
}

#[test]
fn implicit_transaction_multi_statement_verbose() {
    let (core, _guard) = new_core("sql3775-implicit-wire");
    let (mut alice, _bob, _carol) = connect_three(core);
    seed(&mut alice);
    send_simple_query(
        &mut alice,
        &format!("{ADD_EXTRA} EXPLAIN (VERBOSE) SELECT * FROM t;"),
    );
    assert_eq!(read_command_complete(&mut alice), "ALTER TABLE");
    let r = read_reply_from_row_description(&mut alice);
    assert_eq!(r.cols, vec!["QUERY PLAN".to_string()]);
    assert_eq!((r.tag.as_str(), r.status), ("EXPLAIN", b'I'));
    assert!(r.has("output:") && r.has("extra"), "{:?}", r.rows);
    // 暗黙 Tx は COMMIT されている。
    let r = simple(&mut alice, "SELECT id, extra FROM t;");
    assert_eq!((r.rows.len(), r.status), (3, b'I'));
}

#[test]
fn extended_verbose_matches_simple_query() {
    let (core, _guard) = new_core("sql3775-extended-wire");
    let (mut alice, _bob, _carol) = connect_three(core);
    seed(&mut alice);
    expect_tag(&mut alice, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut alice, ADD_EXTRA, "ALTER TABLE", b'T');
    for sql in [
        "EXPLAIN (VERBOSE) SELECT * FROM t",
        "EXPLAIN (VERBOSE) SELECT n, count(*) FROM t GROUP BY n",
        "EXPLAIN (VERBOSE) UPDATE t SET n = 1 WHERE id = 1 RETURNING extra",
        "EXPLAIN (VERBOSE) UPDATE t SET body = u.body FROM u WHERE t.id = u.id RETURNING t.extra",
    ] {
        let s = simple(&mut alice, sql);
        let e = extended(&mut alice, sql);
        assert_eq!(s, e, "{sql}");
        assert_eq!(e.cols, vec!["QUERY PLAN".to_string()], "{sql}");
        assert_eq!((e.tag.as_str(), e.status), ("EXPLAIN", b'T'), "{sql}");
    }
    expect_tag(&mut alice, "ROLLBACK;", "ROLLBACK", b'I');
}

#[test]
fn three_tenants_do_not_leak_into_verbose() {
    let (core, _guard) = new_core("sql3775-tenants-wire");
    let (mut alice, mut bob, mut carol) = connect_three(core);
    seed(&mut alice);
    for (stream, secret, op) in [
        (&mut bob, "bob-secret", "w-b"),
        (&mut carol, "carol-secret", "w-c"),
    ] {
        expect_tag(
            stream,
            &format!(
                "INSERT INTO t (id, n, body) VALUES (1, 99, '{secret}') USING OPERATION_ID '{op}';"
            ),
            "INSERT 0 1",
            b'I',
        );
    }
    let needles = ["bob", "carol", "secret"];
    let run = |alice: &mut TcpStream| -> Vec<Vec<String>> {
        expect_tag(alice, "BEGIN;", "BEGIN", b'T');
        expect_tag(alice, ADD_EXTRA, "ALTER TABLE", b'T');
        expect_tag(
            alice,
            "CREATE TABLE v (id BIGINT PRIMARY KEY, extra TEXT);",
            "CREATE TABLE",
            b'T',
        );
        let mut out = Vec::new();
        for sql in [
            "EXPLAIN (VERBOSE) SELECT * FROM t;",
            "EXPLAIN (VERBOSE) SELECT * FROM v;",
            "EXPLAIN (VERBOSE) UPDATE t SET n = 1 WHERE id = 1 RETURNING extra;",
        ] {
            let r = simple(alice, sql);
            assert_eq!(r.tag, "EXPLAIN", "{sql}");
            assert_no_leak(&r.rows.join("\n"), &needles);
            out.push(r.rows);
        }
        out
    };
    let with_others = run(&mut alice);
    // alice の Tx の間、bob・carol には alice の未確定の列が見えず、自分の行だけが見える。
    for stream in [&mut bob, &mut carol] {
        expect_error(stream, "SELECT extra FROM t;", "42703", b'I');
        assert_eq!(count_rows(stream, "SELECT id FROM t;"), 1);
    }
    expect_tag(&mut alice, "ROLLBACK;", "ROLLBACK", b'I');
    for stream in [&mut bob, &mut carol] {
        assert_eq!(count_rows(stream, "SELECT id FROM t;"), 1);
    }
    // 他テナントの行が無い世界でも、同じ文の出力は一致する。
    let (core2, _guard2) = new_core("sql3775-tenants-wire-solo");
    let (mut solo, _b, _c) = connect_three(core2);
    seed(&mut solo);
    assert_eq!(run(&mut solo), with_others);
    expect_tag(&mut solo, "ROLLBACK;", "ROLLBACK", b'I');
}

// intentional: docs/design/explicit-transaction.md
#[test]
fn remaining_verbose_rejection_is_0a000_and_fails_the_tx() {
    let sql = "EXPLAIN (VERBOSE) SELECT id FROM u";
    let mut observed = Vec::new();
    for with_others in [false, true] {
        let (core, _guard) = new_core(&format!("sql3775-rej-wire-{with_others}"));
        let (mut alice, mut bob, _carol) = connect_three(core);
        seed(&mut alice);
        if with_others {
            expect_tag(
                &mut bob,
                "INSERT INTO u (id, body) VALUES (1, 'bob-secret') USING OPERATION_ID 'w-bu';",
                "INSERT 0 1",
                b'I',
            );
        }
        // removed: DROP の後に確定済みの名前への `RENAME TO`（`removed`）。
        expect_tag(&mut alice, "BEGIN;", "BEGIN", b'T');
        expect_tag(&mut alice, "DROP TABLE u;", "DROP TABLE", b'T');
        expect_tag(
            &mut alice,
            "CREATE TABLE u2 (id BIGINT PRIMARY KEY, body TEXT);",
            "CREATE TABLE",
            b'T',
        );
        expect_tag(
            &mut alice,
            "ALTER TABLE u2 RENAME TO u;",
            "ALTER TABLE",
            b'T',
        );
        let msg = expect_error(&mut alice, &format!("{sql};"), "0A000", b'E');
        assert_no_leak(&msg, &["bob", "carol", "secret", "extra"]);
        // 失敗した Tx は ROLLBACK まで他の文を受けない。
        expect_error(&mut alice, "SELECT 1;", "25P02", b'E');
        expect_tag(&mut alice, "ROLLBACK;", "ROLLBACK", b'I');
        // 拡張クエリでも同じ拒否になり、Tx は失敗状態になる。
        expect_tag(&mut alice, "BEGIN;", "BEGIN", b'T');
        expect_tag(&mut alice, "DROP TABLE u;", "DROP TABLE", b'T');
        expect_tag(
            &mut alice,
            "CREATE TABLE u2 (id BIGINT PRIMARY KEY, body TEXT);",
            "CREATE TABLE",
            b'T',
        );
        expect_tag(
            &mut alice,
            "ALTER TABLE u2 RENAME TO u;",
            "ALTER TABLE",
            b'T',
        );
        let (stage, code, ext_msg, status) = extended_error(&mut alice, sql);
        assert_eq!(
            (code.as_str(), status),
            ("0A000", b'E'),
            "{stage}: {ext_msg}"
        );
        // Parse・Describe(S)・Bind・Describe(P) は通り、Execute の段で拒否される。
        assert_eq!(stage, "1tT2T");
        assert_no_leak(&ext_msg, &["bob", "carol", "secret", "extra"]);
        expect_tag(&mut alice, "ROLLBACK;", "ROLLBACK", b'I');
        // ROLLBACK で DROP も巻き戻る。
        assert_eq!(count_rows(&mut alice, "SELECT id FROM u;"), 2);
        observed.push((msg, stage, ext_msg));
    }
    // 他テナントの行の有無で、段・文言は変わらない。
    assert_eq!(observed[0], observed[1]);
}
