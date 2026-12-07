//! `CREATE SCHEMA s` だけを積んだ Tx のデータ変更 CTE・`setval`/`lastval`・CTAS の受理（Issue #4036。SQL-63・SQL-52・
//! SQL-80・TABLE-27 のポインタ。親 #3700）。
//!
//! 各形を、`CREATE SCHEMA s`（と配下の作成）を autocommit で先に確定させた世界（オラクル）と同じ Tx に積んだ世界で流し、
//! 結果・件数・コマンドタグ・SQLSTATE・COMMIT 後の状態が一致することを、`search_path` の両順で確かめる。

use crate::sql4036_common::*;

const AFTER: &[&str] = &[
    "SELECT id, body FROM t ORDER BY id",
    "SELECT id, body FROM p ORDER BY id",
    "SELECT id, body FROM s0.t ORDER BY id",
    "INSERT INTO obs (id, n) VALUES (900, nextval('q')) RETURNING n USING OPERATION_ID 'op-900'",
];

/// 作成の前後（空の SCHEMA・表あり・SERIAL 表あり）。
fn ddl_sets() -> [&'static [&'static str]; 3] {
    [&[], DDL_TABLE, DDL_SERIAL_P]
}

fn check(label: &str, stmts: &[&str], after: &[&str]) -> Vec<Vec<String>> {
    let mut all = Vec::new();
    for ddls in ddl_sets() {
        for path in [PATH_FIRST, PATH_LAST] {
            let mut st = vec![path];
            st.extend_from_slice(stmts);
            let mut af = after.to_vec();
            af.extend_from_slice(AFTER);
            let o = same_as_oracle(label, Entry::Simple, ddls, &st, &af);
            all.push(o);
        }
    }
    all
}

#[test]
fn data_modifying_cte_matches_the_oracle() {
    for stmts in [
        &["WITH x AS (INSERT INTO t (id, body) VALUES (10, 'n') RETURNING id) SELECT id FROM x"][..],
        &["WITH x AS (UPDATE t SET body = 'u' WHERE id = 1 RETURNING id, body) SELECT id, body FROM x"],
        &["WITH x AS (DELETE FROM t WHERE id = 2 RETURNING id) SELECT id FROM x"],
        &["WITH x AS (DELETE FROM t WHERE id = 2 RETURNING id) SELECT id FROM t ORDER BY id"],
        &["WITH x AS (INSERT INTO p (body) VALUES ('n') RETURNING id) SELECT id FROM x"],
    ] {
        let all = check("sql4036-cte", stmts, &[]);
        // 世界どうしの一致は `check` が確かめる。INSERT の副文は受理される。
        if stmts[0].contains("(INSERT") {
            assert!(all[0][1].contains("SignedInteger"), "{stmts:?}: {:?}", all[0]);
        }
    }
}

#[test]
fn data_modifying_cte_values_are_absolute() {
    let o = same_as_oracle(
        "sql4036-cte-abs",
        Entry::Simple,
        &[],
        &[
            "WITH x AS (INSERT INTO t (id, body) VALUES (10, 'n') RETURNING id) SELECT id FROM x",
            "WITH x AS (INSERT INTO t (id, body) VALUES (11, 'u') RETURNING id) SELECT id FROM x",
        ],
        &["SELECT id, body FROM t ORDER BY id"],
    );
    assert_eq!(o[0], "rows [[SignedInteger(10)]] [InTransaction]", "{o:?}");
    assert_eq!(o[1], "rows [[SignedInteger(11)]] [InTransaction]", "{o:?}");
    assert!(
        o[3].contains("SignedInteger(10)") && o[3].contains("SignedInteger(11)"),
        "{o:?}"
    );
}

#[test]
fn setval_and_lastval_match_the_oracle() {
    let (n1, n2, n3) = (obs(1, "q"), obs(2, "q"), obs(3, "q"));
    let o = same_as_oracle(
        "sql4036-setval-abs",
        Entry::Simple,
        &[],
        &[
            "SELECT setval('q', 42)",
            &n1,
            "SELECT lastval()",
            "SELECT setval('q', 100, false)",
            &n2,
            &n3,
            "SELECT lastval()",
        ],
        &[],
    );
    assert_eq!(o[0], "rows [[SignedInteger(42)]] [InTransaction]", "{o:?}");
    assert!(o[1].contains("SignedInteger(43)"), "{o:?}");
    assert_eq!(o[2], "rows [[SignedInteger(43)]] [InTransaction]", "{o:?}");
    assert!(o[4].contains("SignedInteger(100)"), "{o:?}");
    assert!(o[5].contains("SignedInteger(101)"), "{o:?}");
    assert_eq!(o[6], "rows [[SignedInteger(101)]] [InTransaction]", "{o:?}");
    let (a, b, c, d) = (
        obs(4, "p_id_seq"),
        obs(5, "s.p_id_seq"),
        obs(6, "public.p_id_seq"),
        obs(7, "p_id_seq"),
    );
    for stmts in [
        &["SELECT setval('q', 7, false)", &n1][..],
        &["SELECT setval('p_id_seq', 500)", &a, "SELECT lastval()"],
        &["SELECT setval('s.p_id_seq', 900)", &b],
        &["SELECT setval('public.p_id_seq', 600)", &c],
        &[&d, "SELECT lastval()"],
        &["SELECT lastval()"],
    ] {
        check("sql4036-setval", stmts, &[]);
    }
}

#[test]
fn create_table_as_matches_the_oracle() {
    for stmts in [
        &["CREATE TABLE dst AS SELECT id FROM t"][..],
        &["CREATE TABLE public.dst AS SELECT id, body FROM t WHERE id = 1"],
        &["CREATE TABLE s0.dst AS SELECT id FROM s0.t"],
        &["CREATE TABLE s.dst AS SELECT id FROM t"],
        &["CREATE TABLE dst AS SELECT id FROM t WITH NO DATA"],
        &[
            "CREATE TABLE IF NOT EXISTS dst AS SELECT id FROM t",
            "CREATE TABLE IF NOT EXISTS dst AS SELECT id FROM t",
        ],
        &[
            "CREATE TABLE dst AS SELECT id FROM t",
            "SELECT id FROM dst ORDER BY id",
        ],
        &[
            "CREATE TABLE s.dst AS SELECT id FROM t",
            "SELECT id FROM s.dst ORDER BY id",
        ],
        &[
            "CREATE TABLE dst AS SELECT id FROM t",
            "CREATE TABLE dst AS SELECT id FROM t",
        ],
        &["CREATE TABLE dst AS SELECT 1 AS n"],
        &["CREATE TABLE dst AS SELECT id FROM p"],
    ] {
        check(
            "sql4036-ctas",
            stmts,
            &[
                "SELECT id FROM public.dst ORDER BY id",
                "SELECT id FROM s.dst ORDER BY id",
            ],
        );
    }
}

#[test]
fn create_table_as_destinations_are_absolute() {
    let o = same_as_oracle(
        "sql4036-ctas-abs",
        Entry::Simple,
        &[],
        &[
            PATH_FIRST,
            "CREATE TABLE dst AS SELECT id FROM t",
            "SELECT id FROM s.dst ORDER BY id",
        ],
        &["SELECT id FROM public.dst"],
    );
    assert!(
        o[1].starts_with("CreateTableAs") || o[1].contains("2"),
        "{o:?}"
    );
    assert!(
        o[2].contains("SignedInteger(1)") && o[2].contains("SignedInteger(2)"),
        "{o:?}"
    );
    assert!(o.last().expect("last").starts_with("42P01"), "{o:?}");
}
