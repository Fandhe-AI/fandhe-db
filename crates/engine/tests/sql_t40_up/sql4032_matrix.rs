//! 同じ Tx で作った SCHEMA の配下に表・型を作った後の簡易クエリ（SELECT・DML・EXPLAIN）の受理（SQL-80・TABLE-27 のポインタ、
//! Issue #4032。親 #3700。設計記録: `docs/design/explicit-transaction.md` の「#4032 の実装記録」）の表駆動の結合テスト。
//!
//! 各ケースは、作成を autocommit で先に確定させた世界（オラクル）と同じ Tx で作った世界で同じ文列を流し、結果・件数・
//! SQLSTATE・Tx の状態・`COMMIT` 後の中身の一致を確かめる。両世界が同じ理由で失敗しても検出できるよう絶対値も持つ。

use crate::sql4032_common::*;

/// (名前, 作成, 先に流す `SET`, 検査する文, 最後の文の表示に含まれる絶対値)
pub(crate) type Case = (
    &'static str,
    &'static [&'static str],
    &'static str,
    &'static str,
    &'static str,
);

pub(crate) const AFTER: &[&str] = &[
    "SELECT id, body FROM t ORDER BY id",
    "SELECT id, body FROM s0.t ORDER BY id",
];

pub(crate) const CASES: &[Case] = &[
    (
        "select-first",
        DDL_TABLE,
        PATH_FIRST,
        "SELECT id, body FROM t ORDER BY id",
        "Text(\"s10\")",
    ),
    (
        "select-last",
        DDL_TABLE,
        PATH_LAST,
        "SELECT id, body FROM t ORDER BY id",
        "Text(\"b\")",
    ),
    (
        "select-default",
        DDL_TABLE,
        "SHOW search_path",
        "SELECT id, body FROM t ORDER BY id",
        "Text(\"a\")",
    ),
    (
        "select-qualified-new",
        DDL_TABLE,
        PATH_LAST,
        "SELECT id, body FROM s.t",
        "Text(\"s10\")",
    ),
    (
        "select-qualified-public",
        DDL_TABLE,
        PATH_FIRST,
        "SELECT id, body FROM public.t ORDER BY id",
        "Text(\"a\")",
    ),
    (
        "insert-first",
        DDL_TABLE,
        PATH_FIRST,
        "INSERT INTO t (id, body) VALUES (3, 'c')",
        "Insert",
    ),
    (
        "insert-last",
        DDL_TABLE,
        PATH_LAST,
        "INSERT INTO t (id, body) VALUES (3, 'c')",
        "Insert",
    ),
    (
        "insert-dup-public",
        DDL_TABLE,
        PATH_LAST,
        "INSERT INTO t (id, body) VALUES (1, 'x')",
        "23505",
    ),
    (
        "insert-dup-new",
        DDL_TABLE,
        PATH_FIRST,
        "INSERT INTO t (id, body) VALUES (10, 'x')",
        "23505",
    ),
    (
        "insert-select-s-to-public",
        DDL_TABLE,
        PATH_LAST,
        "INSERT INTO t (id, body) SELECT id + 10, body FROM s.t",
        "Insert",
    ),
    (
        "insert-select-public-to-s",
        DDL_TABLE,
        PATH_FIRST,
        "INSERT INTO t (id, body) SELECT id + 10, body FROM public.t",
        "Insert",
    ),
    (
        "update-first",
        DDL_TABLE,
        PATH_FIRST,
        "UPDATE t SET body = 'u'",
        "UPDATE 1",
    ),
    (
        "update-last",
        DDL_TABLE,
        PATH_LAST,
        "UPDATE t SET body = 'u' WHERE id = 1",
        "UPDATE 1",
    ),
    (
        "delete-first",
        DDL_TABLE,
        PATH_FIRST,
        "DELETE FROM t",
        "DELETE 1",
    ),
    (
        "delete-last",
        DDL_TABLE,
        PATH_LAST,
        "DELETE FROM t WHERE id = 2",
        "DELETE 1",
    ),
    (
        "truncate-first",
        DDL_TABLE,
        PATH_FIRST,
        "TRUNCATE t",
        "Truncate",
    ),
    (
        "truncate-last",
        DDL_TABLE,
        PATH_LAST,
        "TRUNCATE t",
        "Truncate",
    ),
    (
        "explain-select",
        DDL_TABLE,
        PATH_FIRST,
        "EXPLAIN SELECT id FROM t",
        "Explain",
    ),
    (
        "explain-analyze-select",
        DDL_TABLE,
        PATH_FIRST,
        "EXPLAIN ANALYZE SELECT id FROM t",
        "Explain",
    ),
    (
        "explain-analyze-update",
        DDL_TABLE,
        PATH_FIRST,
        "EXPLAIN ANALYZE UPDATE t SET body = 'u'",
        "Explain",
    ),
    (
        "explain-analyze-delete",
        DDL_TABLE,
        PATH_LAST,
        "EXPLAIN ANALYZE DELETE FROM t WHERE id = 1",
        "Explain",
    ),
    (
        "explain-insert",
        DDL_TABLE,
        PATH_FIRST,
        "EXPLAIN INSERT INTO t (id, body) VALUES (5, 'x')",
        "Explain",
    ),
    (
        "enum-insert",
        DDL_ENUM_TABLE,
        PATH_FIRST,
        "INSERT INTO t (id, body, k) VALUES (1, 'x', 'a')",
        "Insert",
    ),
    (
        "enum-bad-label",
        DDL_ENUM_TABLE,
        PATH_FIRST,
        "INSERT INTO t (id, body, k) VALUES (1, 'x', 'zz')",
        "22P02",
    ),
    (
        "type-only-select",
        DDL_TYPE_ONLY,
        PATH_FIRST,
        "SELECT id, body FROM t ORDER BY id",
        "Text(\"a\")",
    ),
    (
        "type-only-insert",
        DDL_TYPE_ONLY,
        PATH_FIRST,
        "INSERT INTO t (id, body) VALUES (3, 'c')",
        "Insert",
    ),
    (
        "fk-violation",
        DDL_FK,
        PATH_FIRST,
        "INSERT INTO c (id, p) VALUES (1, 99)",
        "23503",
    ),
    (
        "fk-ok",
        DDL_FK,
        PATH_FIRST,
        "INSERT INTO c (id, p) VALUES (1, 10)",
        "Insert",
    ),
    (
        "serial-insert",
        DDL_SERIAL,
        PATH_FIRST,
        "INSERT INTO t (body) VALUES ('x')",
        "Insert",
    ),
    (
        "missing-name",
        DDL_TABLE,
        PATH_FIRST,
        "SELECT id FROM nosuch_x",
        "42P01",
    ),
];

/// 作成後の簡易クエリがオラクルと一致する。`SET` と検査する文の間に、`s.t` への行の投入を 1 つ挟む（`s.t` がある世界）。
#[test]
fn simple_queries_after_populating_match_the_autocommit_world() {
    for (name, ddls, set, stmt, want) in CASES {
        let has_table = ddls.iter().any(|d| d.starts_with("CREATE TABLE s.t"));
        let mut stmts: Vec<&str> = vec![set];
        if has_table {
            stmts.push("INSERT INTO s.t (id, body) VALUES (10, 's10')");
        }
        stmts.push(stmt);
        let label = format!("sql4032-{name}");
        let o = run_pop(&label, World::Oracle, Entry::Simple, ddls, &stmts, AFTER);
        let t = run_pop(&label, World::Target, Entry::Simple, ddls, &stmts, AFTER);
        let oo: Vec<_> = o.iter().map(|v| normalize(v)).collect();
        let tt: Vec<_> = t.iter().map(|v| normalize(v)).collect();
        assert_eq!(oo, tt, "{name}");
        let last = &t[stmts.len() - 1];
        assert!(last.contains(want), "{name}: {last}");
        assert!(!t.iter().any(|v| v.contains('#')), "{name}: {t:?}");
    }
}

/// 絶対値: `public, s` では `t` が `public.t`、`s, public` では `s.t` を読み書きし、`public.t` の行は変わらない。
#[test]
fn unqualified_names_follow_the_search_path_and_never_touch_the_other_table() {
    let o = run_pop(
        "sql4032-abs",
        World::Target,
        Entry::Simple,
        DDL_TABLE,
        &[
            PATH_FIRST,
            "INSERT INTO t (id, body) VALUES (5, 'five')",
            "UPDATE t SET body = 'five!'",
            PATH_LAST,
            "SELECT id, body FROM t ORDER BY id",
            PATH_FIRST,
            "SELECT id, body FROM t",
            "DELETE FROM t",
        ],
        AFTER,
    );
    assert!(o[2].starts_with("UPDATE 1"), "{o:?}");
    assert!(
        o[4].contains("Text(\"a\")") && !o[4].contains("five"),
        "{o:?}"
    );
    assert!(o[6].contains("five!"), "{o:?}");
    assert!(o[7].starts_with("DELETE 1"), "{o:?}");
    let n = o.len();
    assert!(
        o[n - 2].contains("Text(\"a\")") && o[n - 2].contains("Text(\"b\")"),
        "{o:?}"
    );
    assert!(o[n - 1].contains("z0"), "{o:?}");
}

/// 残す拒否: 列挙外の形は固定文言の `0A000`（結合 DML・データ変更 CTE・CTAS・SCHEMA 以外の DDL・`current_schema()`）。
// tracked: #4035, #4036, #4037
#[test]
fn shapes_outside_the_accepted_list_stay_closed() {
    for stmt in [
        "UPDATE t SET body = u.body FROM s0.t u WHERE t.id = u.id",
        "DELETE FROM t USING s0.t u WHERE t.id = u.id",
        "WITH d AS (DELETE FROM t RETURNING id) SELECT id FROM d",
        "CREATE TABLE t3 AS SELECT id FROM t",
        "SELECT current_schema()",
        "CREATE INDEX ix_t ON t (body)",
        "DROP TABLE t",
    ] {
        let o = run_pop(
            "sql4032-closed",
            World::Target,
            Entry::Simple,
            DDL_TABLE,
            &[PATH_FIRST, stmt],
            &[],
        );
        assert!(o[1].starts_with(FIXED), "{stmt}: {o:?}");
        assert!(!o[1].contains('#'), "{o:?}");
    }
}
