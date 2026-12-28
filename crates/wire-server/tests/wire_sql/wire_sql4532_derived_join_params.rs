//! 派生表と実表を JOIN する文の外側の WHERE の `$n` の wire 越し検証（Issue #4532。ポインタ: WIRE-12）。
//!
//! 意味の確定オラクルは engine の `sql4532_array_upper_series`。本ファイルは拡張クエリが
//! wire フレーミング越しに簡易クエリのリテラル形と同じ応答を返すことを固定する。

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
