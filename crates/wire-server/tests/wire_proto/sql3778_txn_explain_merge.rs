//! DDL を積んだ Tx での `EXPLAIN [ANALYZE] MERGE`（SQL-80・SQL-79・SQL-75 のポインタ、Issue #4051。engine 側は Issue #3778。
//! 設計記録: `docs/design/explicit-transaction.md`「#3778 の実装記録」「#4051 の実装記録」）を、
//! 生バイトの wire クライアント越しに検証する結合テスト。
//!
//! psql の `BEGIN; ALTER TABLE ...; EXPLAIN ... MERGE ...` の形（簡易クエリ）・複数文メッセージの暗黙 Tx・
//! 拡張クエリ（Parse・Describe・Bind・Execute）で、QUERY PLAN の行・完了タグ・ReadyForQuery の状態・
//! ErrorResponse の SQLSTATE を固定する。ANALYZE の書き込みが ROLLBACK で残らないことと、
//! 3 テナント（alice・bob・carol）で他テナントの値が出力・エラーに現れないことも固定する。

use crate::common;
use crate::explain_ddl_wire::*;

use std::net::TcpStream;

use common::*;

const ADD_EXTRA: &str = "ALTER TABLE t ADD COLUMN extra TEXT;";
const ANALYZE: &str = "EXPLAIN (ANALYZE, TIMING OFF, SUMMARY OFF) ";
const M_DEL: &str = "MERGE INTO t USING u ON t.id = u.id WHEN MATCHED THEN DELETE";
const M_UPD: &str =
    "MERGE INTO t USING u ON t.id = u.id WHEN MATCHED THEN UPDATE SET body = u.body";
const M_INS: &str = "MERGE INTO t USING u ON t.id = u.id WHEN NOT MATCHED THEN INSERT (id, n, body) VALUES (u.id, 0, u.body)";
const M_EXTRA_RET: &str = "MERGE INTO t USING u ON t.id = u.id WHEN MATCHED THEN UPDATE SET extra = u.body RETURNING t.id";
const READ_T: &str = "SELECT id, n, body FROM t ORDER BY id;";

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
        "INSERT INTO t (id, n, body) VALUES (1, 10, 'a'), (2, 20, 'b'), (3, 30, 'c') USING OPERATION_ID 'w3778-t';",
        "INSERT 0 3",
        b'I',
    );
    expect_tag(
        stream,
        "INSERT INTO u (id, body) VALUES (1, 'x'), (2, 'y') USING OPERATION_ID 'w3778-u';",
        "INSERT 0 2",
        b'I',
    );
}

fn count_rows(stream: &mut TcpStream, sql: &str) -> usize {
    simple(stream, sql).rows.len()
}

#[test]
fn psql_style_explain_merge_after_alter_table() {
    let (core, _guard) = new_core("sql3778-psql-wire");
    let (mut alice, _bob, _carol) = connect_three(core);
    seed(&mut alice);
    let before = simple(&mut alice, READ_T);
    expect_tag(&mut alice, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut alice, ADD_EXTRA, "ALTER TABLE", b'T');
    let del = simple(&mut alice, &format!("EXPLAIN {M_DEL};"));
    assert_eq!(del.cols, vec!["QUERY PLAN".to_string()]);
    assert_eq!((del.tag.as_str(), del.status), ("EXPLAIN", b'T'));
    assert!(del.has("when_clauses: 1"), "{:?}", del.rows);
    let ins = simple(&mut alice, &format!("EXPLAIN {M_INS};"));
    assert_eq!((ins.tag.as_str(), ins.status), ("EXPLAIN", b'T'));
    assert_ne!(del.rows, ins.rows);
    // 素の EXPLAIN は書き込まない。
    assert_eq!(count_rows(&mut alice, "SELECT id FROM t;"), 3);
    // Issue #4043 で受理した VERBOSE。同じ Tx で足した列が出力に出る。
    let verbose = simple(
        &mut alice,
        "EXPLAIN (VERBOSE) MERGE INTO t USING u ON t.id = u.id WHEN MATCHED THEN UPDATE SET extra = u.body RETURNING t.id, t.extra;",
    );
    assert_eq!((verbose.tag.as_str(), verbose.status), ("EXPLAIN", b'T'));
    assert!(
        verbose.has("output:") && verbose.has("extra"),
        "{:?}",
        verbose.rows
    );
    let analyze = simple(&mut alice, &format!("{ANALYZE}{M_EXTRA_RET};"));
    assert_eq!((analyze.tag.as_str(), analyze.status), ("EXPLAIN", b'T'));
    assert!(analyze.has("actual_rows: 2"), "{:?}", analyze.rows);
    let inside = simple(&mut alice, "SELECT id, extra FROM t ORDER BY id;");
    assert_eq!(inside.rows, ["1|x", "2|y", "3|<null>"], "{:?}", inside.rows);
    expect_tag(&mut alice, "ROLLBACK;", "ROLLBACK", b'I');
    expect_error(&mut alice, "SELECT extra FROM t;", "42703", b'I');
    // ANALYZE の書き込みは ROLLBACK で残らない。
    assert_eq!(simple(&mut alice, READ_T), before);
}

#[test]
fn psql_style_explain_analyze_merge_commit() {
    let (core, _guard) = new_core("sql3778-commit-wire");
    let (mut alice, _bob, _carol) = connect_three(core);
    seed(&mut alice);
    expect_tag(&mut alice, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut alice, ADD_EXTRA, "ALTER TABLE", b'T');
    let r = simple(&mut alice, &format!("{ANALYZE}{M_DEL};"));
    assert_eq!((r.tag.as_str(), r.status), ("EXPLAIN", b'T'));
    expect_tag(&mut alice, "COMMIT;", "COMMIT", b'I');
    let r = simple(&mut alice, "SELECT id FROM t;");
    assert_eq!(r.rows, ["3"], "{:?}", r.rows);
}

#[test]
fn implicit_transaction_multi_statement_explain_merge() {
    let (core, _guard) = new_core("sql3778-implicit-wire");
    let (mut alice, _bob, _carol) = connect_three(core);
    seed(&mut alice);
    send_simple_query(&mut alice, &format!("{ADD_EXTRA} {ANALYZE}{M_EXTRA_RET};"));
    assert_eq!(read_command_complete(&mut alice), "ALTER TABLE");
    let r = read_reply_from_row_description(&mut alice);
    assert_eq!(r.cols, vec!["QUERY PLAN".to_string()]);
    assert_eq!((r.tag.as_str(), r.status), ("EXPLAIN", b'I'));
    assert!(r.has("actual_rows: 2"), "{:?}", r.rows);
    // 暗黙 Tx は COMMIT されており、ANALYZE の書き込みが確定している。
    let r = simple(&mut alice, "SELECT id, extra FROM t ORDER BY id;");
    assert_eq!(r.rows, ["1|x", "2|y", "3|<null>"], "{:?}", r.rows);
    // 素の EXPLAIN は書き込まない。
    send_simple_query(
        &mut alice,
        &format!("ALTER TABLE t ADD COLUMN extra2 TEXT; EXPLAIN {M_DEL};"),
    );
    assert_eq!(read_command_complete(&mut alice), "ALTER TABLE");
    let r = read_reply_from_row_description(&mut alice);
    assert_eq!((r.tag.as_str(), r.status), ("EXPLAIN", b'I'));
    assert_eq!(count_rows(&mut alice, "SELECT id FROM t;"), 3);
}

#[test]
fn extended_explain_merge_matches_simple_query() {
    let (core, _guard) = new_core("sql3778-extended-wire");
    let (mut alice, _bob, _carol) = connect_three(core);
    seed(&mut alice);
    let before = simple(&mut alice, READ_T);
    expect_tag(&mut alice, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut alice, ADD_EXTRA, "ALTER TABLE", b'T');
    // 書き込まない形。
    for sql in [
        format!("EXPLAIN {M_DEL}"),
        format!("EXPLAIN {M_UPD}"),
        "EXPLAIN (VERBOSE) MERGE INTO t USING u ON t.id = u.id WHEN MATCHED THEN UPDATE SET extra = u.body RETURNING t.id, t.extra".to_string(),
        format!("EXPLAIN (FORMAT JSON) {M_UPD}"),
    ] {
        let s = simple(&mut alice, &sql);
        let e = extended(&mut alice, &sql);
        assert_eq!(s, e, "{sql}");
        assert_eq!(e.cols, vec!["QUERY PLAN".to_string()], "{sql}");
        assert_eq!((e.tag.as_str(), e.status), ("EXPLAIN", b'T'), "{sql}");
    }
    // 書き込む形（ANALYZE）は SAVEPOINT で開始状態を揃えて比べる。
    let sql = format!("{ANALYZE}{M_EXTRA_RET}");
    expect_tag(&mut alice, "SAVEPOINT s1;", "SAVEPOINT", b'T');
    let s = simple(&mut alice, &sql);
    expect_tag(&mut alice, "ROLLBACK TO s1;", "ROLLBACK", b'T');
    let e = extended(&mut alice, &sql);
    assert_eq!(s, e);
    assert!(e.has("actual_rows: 2"), "{:?}", e.rows);
    assert_eq!((e.tag.as_str(), e.status), ("EXPLAIN", b'T'));
    expect_tag(&mut alice, "ROLLBACK;", "ROLLBACK", b'I');
    assert_eq!(simple(&mut alice, READ_T), before);
}

#[test]
fn three_tenants_do_not_leak_into_explain_merge() {
    let (core, _guard) = new_core("sql3778-tenants-wire");
    let (mut alice, mut bob, mut carol) = connect_three(core);
    seed(&mut alice);
    for (stream, secret, op) in [
        (&mut bob, "bob-secret", "w-b"),
        (&mut carol, "carol-secret", "w-c"),
    ] {
        expect_tag(
            stream,
            &format!("INSERT INTO t (id, n, body) VALUES (1, 99, '{secret}'), (9, 99, '{secret}') USING OPERATION_ID '{op}-t';"),
            "INSERT 0 2",
            b'I',
        );
        expect_tag(
            stream,
            &format!(
                "INSERT INTO u (id, body) VALUES (1, '{secret}') USING OPERATION_ID '{op}-u';"
            ),
            "INSERT 0 1",
            b'I',
        );
    }
    let needles = ["bob", "carol", "secret"];
    let run = |alice: &mut TcpStream| -> Vec<Reply> {
        expect_tag(alice, "BEGIN;", "BEGIN", b'T');
        expect_tag(alice, ADD_EXTRA, "ALTER TABLE", b'T');
        let mut out = Vec::new();
        for sql in [
            format!("{ANALYZE}{M_EXTRA_RET};"),
            format!("EXPLAIN {M_DEL};"),
        ] {
            let r = simple(alice, &sql);
            assert_eq!(r.tag, "EXPLAIN", "{sql}");
            assert_no_leak(&r.rows.join("\n"), &needles);
            out.push(r);
        }
        assert!(out[0].has("actual_rows: 2"), "{:?}", out[0].rows);
        out
    };
    let with_others = run(&mut alice);
    // alice の Tx の間、bob・carol には未確定の列が見えず、自分の 2 行がそのまま見える。
    for stream in [&mut bob, &mut carol] {
        expect_error(stream, "SELECT extra FROM t;", "42703", b'I');
        assert_eq!(count_rows(stream, "SELECT id FROM t;"), 2);
    }
    expect_tag(&mut alice, "COMMIT;", "COMMIT", b'I');
    for stream in [&mut bob, &mut carol] {
        assert_eq!(count_rows(stream, "SELECT id FROM t;"), 2);
    }
    // 他テナントの行が無い世界でも、同じ文の出力は一致する。
    let (core2, _guard2) = new_core("sql3778-tenants-wire-solo");
    let (mut solo, _b, _c) = connect_three(core2);
    seed(&mut solo);
    assert_eq!(run(&mut solo), with_others);
    expect_tag(&mut solo, "ROLLBACK;", "ROLLBACK", b'I');
}

const SUBQUERY_SOURCE: &str =
    "MERGE INTO t USING (SELECT id, body FROM u) AS q ON t.id = q.id WHEN MATCHED THEN DELETE";

// intentional: docs/design/explicit-transaction.md
#[test]
fn remaining_merge_rejections_are_0a000_and_fail_the_tx() {
    for form in ["removed"] {
        let mut observed = Vec::new();
        for with_others in [false, true] {
            let (core, _guard) = new_core(&format!("sql3778-rej-wire-{form}-{with_others}"));
            let (mut alice, mut bob, _carol) = connect_three(core);
            seed(&mut alice);
            if with_others {
                expect_tag(
                    &mut bob,
                    "INSERT INTO t (id, n, body) VALUES (1, 1, 'bob-secret') USING OPERATION_ID 'w-bt';",
                    "INSERT 0 1",
                    b'I',
                );
            }
            let ddl = "ALTER TABLE t RENAME TO t_rn;ALTER TABLE t_rn RENAME TO t;";
            let sql = format!("EXPLAIN {M_DEL}");
            let before = simple(&mut alice, READ_T);
            let mut seen = Vec::new();
            for extended_form in [false, true] {
                expect_tag(&mut alice, "BEGIN;", "BEGIN", b'T');
                for d in ddl.split_inclusive(';') {
                    expect_tag(&mut alice, d, "ALTER TABLE", b'T');
                }
                if extended_form {
                    let (stage, code, msg, status) = extended_error(&mut alice, &sql);
                    assert_eq!((code.as_str(), status), ("0A000", b'E'), "{form}: {msg}");
                    assert_no_leak(&msg, &["alice", "bob", "carol", "extra", "secret"]);
                    // Parse・Describe(S)・Bind・Describe(P) は通り、Execute の段で拒否される。
                    assert_eq!(stage, "1tT2T", "{form}");
                    seen.push((stage, msg));
                } else {
                    let msg = expect_error(&mut alice, &format!("{sql};"), "0A000", b'E');
                    assert_no_leak(&msg, &["alice", "bob", "carol", "extra", "secret"]);
                    seen.push((String::new(), msg));
                }
                expect_error(&mut alice, "SELECT 1;", "25P02", b'E');
                expect_tag(&mut alice, "ROLLBACK;", "ROLLBACK", b'I');
            }
            assert_eq!(simple(&mut alice, READ_T), before, "{form}");
            observed.push(seen);
        }
        // 他テナントの行の有無で、段・文言は変わらない。
        assert_eq!(observed[0], observed[1], "{form}");
    }
}

/// 部分クエリ元の `EXPLAIN MERGE` は暗黙 Tx でも受理され、先行の DDL と一緒に確定する。
#[test]
fn implicit_transaction_explain_merge_subquery_source_commits_with_the_ddl() {
    let (core, _guard) = new_core("sql3778-implicit-sub-wire");
    let (mut alice, _bob, _carol) = connect_three(core);
    seed(&mut alice);
    send_simple_query(
        &mut alice,
        &format!("{ADD_EXTRA} EXPLAIN {SUBQUERY_SOURCE};"),
    );
    assert_eq!(read_command_complete(&mut alice), "ALTER TABLE");
    let r = read_reply_from_row_description(&mut alice);
    assert_eq!((r.tag.as_str(), r.status), ("EXPLAIN", b'I'));
    assert!(r.has("source_kind: subquery"), "{:?}", r.rows);
    assert_eq!(count_rows(&mut alice, "SELECT id, extra FROM t;"), 3);
}

/// psql の形（簡易クエリ）と拡張クエリで、ビュー元・ビュー対象・部分クエリ元の `EXPLAIN [ANALYZE] MERGE` が同じ応答になる。
#[test]
fn view_and_subquery_merge_forms_match_in_simple_and_extended() {
    let (core, _guard) = new_core("sql3778-view-forms-wire");
    let (mut alice, _bob, _carol) = connect_three(core);
    seed(&mut alice);
    expect_tag(
        &mut alice,
        "CREATE VIEW vw AS SELECT id, body FROM u;",
        "CREATE VIEW",
        b'I',
    );
    expect_tag(
        &mut alice,
        "CREATE VIEW vt AS SELECT id, n, body FROM t;",
        "CREATE VIEW",
        b'I',
    );
    let before = simple(&mut alice, READ_T);
    expect_tag(&mut alice, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut alice, ADD_EXTRA, "ALTER TABLE", b'T');
    for body in [
        "MERGE INTO t USING vw ON t.id = vw.id WHEN MATCHED THEN DELETE",
        "MERGE INTO vt USING u ON vt.id = u.id WHEN MATCHED THEN DELETE",
        SUBQUERY_SOURCE,
    ] {
        for prefix in ["EXPLAIN ", ANALYZE] {
            let sql = format!("{prefix}{body}");
            expect_tag(&mut alice, "SAVEPOINT s1;", "SAVEPOINT", b'T');
            let s = simple(&mut alice, &sql);
            expect_tag(&mut alice, "ROLLBACK TO s1;", "ROLLBACK", b'T');
            let e = extended(&mut alice, &sql);
            assert_eq!(s, e, "{sql}");
            assert_eq!((e.tag.as_str(), e.status), ("EXPLAIN", b'T'), "{sql}");
            expect_tag(&mut alice, "ROLLBACK TO s1;", "ROLLBACK", b'T');
        }
    }
    expect_tag(&mut alice, "ROLLBACK;", "ROLLBACK", b'I');
    assert_eq!(simple(&mut alice, READ_T), before);
}
