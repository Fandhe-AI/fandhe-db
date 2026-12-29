//! JOIN の選択リストの `<列> = <定数>` の wire 越し検証（Issue #4532。ポインタ: WIRE-12）。
//!
//! 意味の確定オラクルは engine の `sql4532_join_select_expr`。本ファイルは拡張クエリが
//! wire フレーミング越しに簡易クエリと同じ列・行を返すことを固定する。

use crate::wire_lateral::{
    collect, connect, describe_msg, extended, parse_msg, send, setup, simple,
};

const SQL: &str = "SELECT d.lang = 'ja' AS is_ja, d.lang FROM docs d \
                   JOIN (SELECT x.lang AS dl FROM docs x JOIN docs y USING (id) WHERE x.id = 1) AS t \
                   ON d.lang = t.dl WHERE d.lang = $1";

#[test]
fn extended_query_returns_the_boolean_column_like_the_simple_query() {
    let (addr, _g) = setup("wire-sql4532-join-select-expr");
    let mut s = connect(addr, "alice");
    send(&mut s, b'P', &parse_msg("", SQL));
    send(&mut s, b'D', &describe_msg(b'S', ""));
    send(&mut s, b'S', b"");
    let described = collect(&mut s);
    assert_eq!(described.sqlstate, None, "{described:?}");
    let ext = extended(&mut s, SQL, &["ja"]);
    assert_eq!(ext.sqlstate, None, "{ext:?}");
    let literal = simple(&mut s, &SQL.replace("$1", "'ja'"));
    assert_eq!(literal.sqlstate, None, "{literal:?}");
    assert_eq!(described.columns, literal.columns);
    assert_eq!(ext.columns, literal.columns);
    assert_eq!(ext.rows, literal.rows);
    assert_eq!(ext.tag, literal.tag);
    assert!(!ext.rows.is_empty(), "{ext:?}");
}
