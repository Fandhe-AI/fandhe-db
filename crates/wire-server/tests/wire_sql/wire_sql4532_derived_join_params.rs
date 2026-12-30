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

fn bind_text(value: &str) -> Vec<u8> {
    let mut body = vec![0u8, 0u8];
    body.extend_from_slice(&0i16.to_be_bytes());
    body.extend_from_slice(&1i16.to_be_bytes());
    body.extend_from_slice(&(value.len() as i32).to_be_bytes());
    body.extend_from_slice(value.as_bytes());
    body.extend_from_slice(&0i16.to_be_bytes());
    body
}

/// 定数の項（`true`・`= NULL`）と `LIKE $n` の wire 越しの応答。`LIKE` のパラメータ型は `text`。
#[test]
fn extended_query_binds_like_with_constant_conjuncts_like_the_literal_form() {
    let (addr, _g) = setup("wire-sql4532-like");
    let mut s = connect(addr, "alice");
    let sql = "SELECT t.dl FROM (SELECT x.lang AS dl FROM docs x JOIN docs y USING (id) \
               WHERE true AND x.lang LIKE $1) AS t ORDER BY dl";
    let literal = simple(&mut s, &sql.replace("$1", "'j%'"));
    assert_eq!(literal.sqlstate, None, "{literal:?}");
    assert_eq!(literal.rows.len(), 2, "{literal:?}");
    // 未指定は text、宣言した型はその型を公告する（pgjdbc の `setString` は 1043 か未指定）。
    for (declared, described_oid) in [(0, 25), (25, 25), (1043, 1043)] {
        send(&mut s, b'P', &parse_declared(sql, declared));
        send(&mut s, b'D', &describe_msg(b'S', ""));
        send(&mut s, b'S', b"");
        let described = collect(&mut s);
        assert_eq!(described.sqlstate, None, "{described:?}");
        assert_eq!(described.param_oids, Some(vec![described_oid]));
        send(&mut s, b'P', &parse_declared(sql, declared));
        send(&mut s, b'B', &bind_text("j%"));
        send(&mut s, b'E', &execute_body("", 0));
        send(&mut s, b'S', b"");
        let out = collect(&mut s);
        assert_eq!(
            (out.sqlstate, out.rows),
            (None, literal.rows.clone()),
            "{declared}"
        );
    }
    let ext = extended(&mut s, sql, &["j%"]);
    assert_eq!(
        (ext.sqlstate, ext.rows, ext.tag),
        (None, literal.rows, literal.tag)
    );

    send(&mut s, b'P', &parse_msg("", sql));
    send(&mut s, b'B', &bind_null());
    send(&mut s, b'E', &execute_body("", 0));
    send(&mut s, b'S', b"");
    let null = collect(&mut s);
    assert_eq!((null.sqlstate, null.tag.as_str()), (None, "SELECT 0"));

    let null_equality = simple(
        &mut s,
        "SELECT d.id FROM docs d JOIN docs e USING (id) WHERE d.lang = NULL",
    );
    assert_eq!(null_equality.sqlstate, None, "{null_equality:?}");
    assert_eq!(null_equality.tag, "SELECT 0");
}
