//! 派生表を含む文の `$n` の wire 越し検証（Issue #4532。ポインタ: WIRE-12）。
//!
//! 意味の確定オラクルは engine の `sql4532_array_upper_series`。本ファイルは拡張クエリが
//! wire フレーミング越しに簡易クエリのリテラル形と同じ応答を返すことを固定する。

use crate::common::execute_body;
use crate::wire_lateral::{
    collect, connect, describe_msg, extended, parse_msg, send, setup, simple,
};

const SQL: &str = "SELECT d.id, t.dl FROM docs d JOIN (SELECT x.lang AS dl FROM docs x \
                   JOIN docs y USING (id) WHERE x.id = 1) AS t ON d.lang = t.dl \
                   WHERE d.lang = $1";

#[test]
fn extended_query_binds_a_param_in_the_outer_where_like_the_literal_form() {
    let (addr, _g) = setup("wire-sql4532-params");
    let mut s = connect(addr, "alice");
    send(&mut s, b'P', &parse_msg("", SQL));
    send(&mut s, b'D', &describe_msg(b'S', ""));
    send(&mut s, b'S', b"");
    let described = collect(&mut s);
    assert_eq!(described.sqlstate, None, "{described:?}");
    // PostgreSQL の型 OID（text）。
    assert_eq!(described.param_oids, Some(vec![25]));
    let ext = extended(&mut s, SQL, &["ja"]);
    assert_eq!(ext.sqlstate, None, "{ext:?}");
    let literal = simple(&mut s, &SQL.replace("$1", "'ja'"));
    assert_eq!(described.columns, literal.columns);
    assert_eq!(ext.columns, literal.columns);
    assert_eq!(ext.rows, literal.rows);
    assert_eq!(ext.tag, literal.tag);
    assert_eq!(ext.rows.len(), 2, "{ext:?}");
}

const BODY_SQL: &str = "SELECT t.dl FROM (SELECT x.lang AS dl FROM docs x JOIN docs y USING (id) \
                        WHERE x.lang = $1) AS t ORDER BY dl";

/// 宣言型つきの Parse（pgjdbc の `setString` は 1043 か未指定）と、NULL の Bind。
fn parse_declared(sql: &str, oid: i32) -> Vec<u8> {
    let mut body = vec![0u8];
    body.extend_from_slice(sql.as_bytes());
    body.push(0);
    body.extend_from_slice(&1i16.to_be_bytes());
    body.extend_from_slice(&oid.to_be_bytes());
    body
}

fn bind_null() -> Vec<u8> {
    let mut body = vec![0u8, 0u8];
    body.extend_from_slice(&0i16.to_be_bytes());
    body.extend_from_slice(&1i16.to_be_bytes());
    body.extend_from_slice(&(-1i32).to_be_bytes());
    body.extend_from_slice(&0i16.to_be_bytes());
    body
}

#[test]
fn extended_query_binds_a_param_in_a_join_body_like_the_literal_form() {
    let (addr, _g) = setup("wire-sql4532-body-params");
    let mut s = connect(addr, "alice");
    let literal = simple(&mut s, &BODY_SQL.replace("$1", "'ja'"));
    assert_eq!(literal.sqlstate, None, "{literal:?}");
    assert_eq!(literal.rows.len(), 2, "{literal:?}");
    // 未指定は列の型、宣言した型はその型を公告する（text と varchar）。
    for (declared, described_oid) in [(0, 25), (25, 25), (1043, 1043)] {
        send(&mut s, b'P', &parse_declared(BODY_SQL, declared));
        send(&mut s, b'D', &describe_msg(b'S', ""));
        send(&mut s, b'S', b"");
        let described = collect(&mut s);
        assert_eq!(described.sqlstate, None, "{described:?}");
        assert_eq!(described.param_oids, Some(vec![described_oid]));
        assert_eq!(described.columns, literal.columns);
    }
    let ext = extended(&mut s, BODY_SQL, &["ja"]);
    assert_eq!(
        (ext.sqlstate, ext.rows, ext.tag),
        (None, literal.rows, literal.tag)
    );

    send(&mut s, b'P', &parse_msg("", BODY_SQL));
    send(&mut s, b'B', &bind_null());
    send(&mut s, b'D', &describe_msg(b'P', ""));
    send(&mut s, b'E', &execute_body("", 0));
    send(&mut s, b'S', b"");
    let null = collect(&mut s);
    assert_eq!(null.sqlstate, None, "{null:?}");
    assert_eq!(null.columns, literal.columns);
    assert!(null.rows.is_empty(), "{null:?}");
    assert_eq!(null.tag, "SELECT 0");
}

const LIKE_SQL: &str = "SELECT * FROM (SELECT x.id AS id, x.lang AS lang, \
                        row_number() OVER (PARTITION BY x.lang ORDER BY x.id) AS n \
                        FROM docs x JOIN docs y USING (id) WHERE x.lang LIKE $1) c \
                        WHERE true AND lang LIKE $2 ORDER BY id";

/// 窓関数を持つ本文とその外側の `LIKE $n`（pgjdbc の `getColumns` の並び）。
#[test]
fn extended_query_binds_like_patterns_in_the_body_and_the_outer_where() {
    let (addr, _g) = setup("wire-sql4532-like-params");
    let mut s = connect(addr, "alice");
    send(&mut s, b'P', &parse_msg("", LIKE_SQL));
    send(&mut s, b'D', &describe_msg(b'S', ""));
    send(&mut s, b'S', b"");
    let described = collect(&mut s);
    assert_eq!(described.sqlstate, None, "{described:?}");
    assert_eq!(described.param_oids, Some(vec![25, 25]));
    for (body, outer, found) in [("j%", "%a", true), ("%", "_a", true), ("j%", "x%", false)] {
        let text = LIKE_SQL
            .replace("$1", &format!("'{body}'"))
            .replace("$2", &format!("'{outer}'"));
        let literal = simple(&mut s, &text);
        assert_eq!(literal.sqlstate, None, "{literal:?}");
        assert_eq!(!literal.rows.is_empty(), found, "{literal:?}");
        assert_eq!(described.columns, literal.columns);
        let ext = extended(&mut s, LIKE_SQL, &[body, outer]);
        assert_eq!(
            (ext.sqlstate, ext.columns, ext.rows, ext.tag),
            (None, literal.columns, literal.rows, literal.tag)
        );
    }
    // 整数を宣言したパターンは演算子が無い。
    let sql = BODY_SQL.replace("x.lang = $1", "x.lang LIKE $1");
    send(&mut s, b'P', &parse_declared(&sql, 23));
    send(&mut s, b'S', b"");
    assert_eq!(collect(&mut s).sqlstate.as_deref(), Some("42883"));

    send(&mut s, b'P', &parse_msg("", &sql));
    send(&mut s, b'B', &bind_null());
    send(&mut s, b'E', &execute_body("", 0));
    send(&mut s, b'S', b"");
    let null = collect(&mut s);
    assert_eq!(null.sqlstate, None, "{null:?}");
    assert_eq!(null.tag, "SELECT 0");
}

/// 定数の項（`true`・`= NULL`）は単一の `SELECT` の JOIN だけが読み、簡易クエリと拡張クエリで同じ応答になる。
// tracked: #4532
#[test]
fn extended_query_runs_constant_conjuncts_like_the_literal_form() {
    let (addr, _g) = setup("wire-sql4532-const");
    let mut s = connect(addr, "alice");
    let sql = "SELECT d.id FROM docs d JOIN docs e USING (id) WHERE true AND d.lang = e.lang \
               ORDER BY d.id";
    let without = "SELECT d.id FROM docs d JOIN docs e USING (id) WHERE d.lang = e.lang \
                   ORDER BY d.id";
    let literal = simple(&mut s, without);
    assert_eq!(literal.sqlstate, None, "{literal:?}");
    for out in [simple(&mut s, sql), extended(&mut s, sql, &[])] {
        assert_eq!(
            (out.sqlstate, out.rows, out.tag),
            (None, literal.rows.clone(), literal.tag.clone())
        );
    }
    let derived = "SELECT t.id FROM (SELECT d.id AS id FROM docs d JOIN docs e USING (id) \
                   WHERE true) AS t";
    for out in [simple(&mut s, derived), extended(&mut s, derived, &[])] {
        assert_eq!(out.sqlstate.as_deref(), Some("42703"), "{out:?}");
    }

    let null_equality = "SELECT d.id FROM docs d JOIN docs e USING (id) WHERE d.lang = NULL";
    for out in [
        simple(&mut s, null_equality),
        extended(&mut s, null_equality, &[]),
    ] {
        assert_eq!(out.sqlstate, None, "{out:?}");
        assert_eq!(out.tag, "SELECT 0");
    }
}
