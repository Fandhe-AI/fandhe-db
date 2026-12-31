//! 未修飾の表名を `search_path` の順に解決する（SQL-23・SQL-40・TABLE-27 のポインタ）。
//! 設計は `docs/design/privilege-check-paths.md`「実行する構文木から集める対象」。
//!
//! 同じ名前の表を SCHEMA `hs` と `public` に置き、`search_path` の 2 つの順で、読んだ行からどちらの表に解決したかを決める。
//! [`CASES`] の期待値は、同じ文を [`WORDS`] の全部で PostgreSQL 17.11 に流して確かめた値。
//! あわせて、`public` の表だけ読めないロールが、`hs` が先なら所有者と同じ行を、`public` が先なら `42501` を受け取ることを見る。

use std::collections::BTreeMap;

use super::sql40_read_target_collection::{code, Route};
use super::sql40_read_target_collection::{ctx, prepared, World, OWNER, READER, WORDS};

/// 1 つの Tx で流す文（`{w}` は語）と、最後の文が返す整数（昇順）。
struct Case {
    name: &'static str,
    sql: &'static [&'static str],
    /// `search_path = hs, public` の結果。
    hs: &'static [i64],
    /// `search_path = public, hs` の結果。
    public: &'static [i64],
}

const fn case(
    name: &'static str,
    sql: &'static [&'static str],
    hs: &'static [i64],
    public: &'static [i64],
) -> Case {
    Case {
        name,
        sql,
        hs,
        public,
    }
}

const CASES: &[Case] = &[
    case(
        "alias",
        &[r#"SELECT id AS "{w}" FROM t"#],
        &[10, 20],
        &[1, 3],
    ),
    case(
        "expression",
        &[r#"SELECT id + 0 AS "{w}" FROM t"#],
        &[10, 20],
        &[1, 3],
    ),
    case(
        "aggregate",
        &[r#"SELECT max(id) AS "{w}" FROM t"#],
        &[20],
        &[3],
    ),
    case(
        "bare alias",
        &[r#"SELECT max(id) AS {w} FROM t"#],
        &[20],
        &[3],
    ),
    case(
        "join",
        &[r#"SELECT a.id AS "{w}" FROM t a JOIN u b ON a.id = b.id"#],
        &[10],
        &[1],
    ),
    case(
        "join bare alias",
        &[r#"SELECT a.id AS {w} FROM t a JOIN u b ON a.id = b.id"#],
        &[10],
        &[1],
    ),
    case(
        "join where",
        &[r#"SELECT a.id AS "{w}" FROM t a JOIN u b ON a.id = b.id WHERE a.n = 1"#],
        &[10],
        &[1],
    ),
    case(
        "join where true",
        &[r#"SELECT a.id AS "{w}" FROM t a JOIN u b ON a.id = b.id WHERE true"#],
        &[10],
        &[1],
    ),
    case(
        "left join",
        &[r#"SELECT a.id AS "{w}" FROM t a LEFT JOIN u b ON a.id = b.id"#],
        &[10, 20],
        &[1, 3],
    ),
    case(
        "join limit",
        &[r#"SELECT a.id AS "{w}" FROM t a JOIN u b ON a.id = b.id ORDER BY a.id LIMIT 5"#],
        &[10],
        &[1],
    ),
    case(
        "in",
        &[r#"SELECT id FROM p WHERE id IN (SELECT id AS "{w}" FROM t)"#],
        &[10],
        &[1],
    ),
    case(
        "nested in",
        &[
            r#"SELECT id FROM p WHERE id IN (SELECT id FROM u WHERE id IN (SELECT id AS "{w}" FROM t))"#,
        ],
        &[10],
        &[1],
    ),
    case(
        "scalar",
        &[r#"SELECT (SELECT max(id) AS "{w}" FROM t) FROM h"#],
        &[20],
        &[3],
    ),
    case(
        "exists",
        &[r#"SELECT id FROM h WHERE EXISTS (SELECT id AS "{w}" FROM t WHERE id = 20)"#],
        &[10],
        &[],
    ),
    case(
        "derived",
        &[r#"SELECT * FROM (SELECT max(id) AS "{w}" FROM t) d"#],
        &[20],
        &[3],
    ),
    case(
        "cte",
        &[r#"WITH c AS (SELECT max(id) AS "{w}" FROM t) SELECT * FROM c"#],
        &[20],
        &[3],
    ),
    case(
        "union",
        &[r#"SELECT id AS "{w}" FROM t UNION ALL SELECT id FROM u"#],
        &[10, 10, 20, 30],
        &[1, 1, 3, 30],
    ),
    case(
        "cursor",
        &[
            r#"DECLARE k CURSOR FOR SELECT id AS "{w}" FROM t"#,
            "FETCH ALL FROM k",
        ],
        &[10, 20],
        &[1, 3],
    ),
    case(
        "cursor join",
        &[
            r#"DECLARE k CURSOR FOR SELECT a.id AS "{w}" FROM t a JOIN u b ON a.id = b.id"#,
            "FETCH ALL FROM k",
        ],
        &[10],
        &[1],
    ),
    case(
        "cursor join with hold",
        &[
            r#"DECLARE k CURSOR WITH HOLD FOR SELECT a.id AS "{w}" FROM t a JOIN u b ON a.id = b.id"#,
            "FETCH ALL FROM k",
        ],
        &[10],
        &[1],
    ),
    case(
        "update",
        &[
            r#"UPDATE p SET n = 9 WHERE id IN (SELECT id AS "{w}" FROM t)"#,
            "SELECT id FROM p WHERE n = 9",
        ],
        &[10],
        &[1],
    ),
    case(
        "delete",
        &[
            r#"DELETE FROM p WHERE id IN (SELECT id AS "{w}" FROM t)"#,
            "SELECT id FROM p",
        ],
        &[1],
        &[10],
    ),
    case(
        "insert select",
        &[
            r#"INSERT INTO s (id) SELECT id AS "{w}" FROM t"#,
            "SELECT id FROM s",
        ],
        &[10, 20],
        &[1, 3],
    ),
    case(
        "merge",
        &[
            r#"MERGE INTO p USING (SELECT id, n AS "{w}" FROM t) AS src ON p.id = src.id WHEN MATCHED THEN DELETE"#,
            "SELECT id FROM p",
        ],
        &[1],
        &[10],
    ),
    case(
        "update returning",
        &[r#"UPDATE t SET n = 5 WHERE n = 1 RETURNING id AS "{w}""#],
        &[10],
        &[1],
    ),
    case(
        "delete returning",
        &[r#"DELETE FROM t WHERE n = 1 RETURNING id AS "{w}""#],
        &[10],
        &[1],
    ),
    case(
        "update from",
        &[r#"UPDATE p SET n = 7 FROM t WHERE p.id = t.id RETURNING p.id AS "{w}""#],
        &[10],
        &[1],
    ),
    case(
        "delete using",
        &[r#"DELETE FROM p USING t WHERE p.id = t.id RETURNING p.id AS "{w}""#],
        &[10],
        &[1],
    ),
    case(
        "data-modifying cte",
        &[r#"WITH d AS (DELETE FROM t WHERE n = 1 RETURNING id AS "{w}") SELECT * FROM d"#],
        &[10],
        &[1],
    ),
];

const SETUP: &[&str] = &[
    "CREATE SCHEMA hs",
    "CREATE TABLE hs.t (id BIGINT PRIMARY KEY, n BIGINT)",
    "INSERT INTO hs.t (id, n) VALUES (10, 1), (20, 2)",
    "CREATE TABLE public.t (id BIGINT PRIMARY KEY, n BIGINT)",
    "INSERT INTO public.t (id, n) VALUES (1, 1), (3, 2)",
    "CREATE TABLE hs.u (id BIGINT PRIMARY KEY)",
    "INSERT INTO hs.u (id) VALUES (10), (30)",
    "CREATE TABLE public.u (id BIGINT PRIMARY KEY)",
    "INSERT INTO public.u (id) VALUES (1), (30)",
    "CREATE TABLE public.p (id BIGINT PRIMARY KEY, n BIGINT)",
    "INSERT INTO public.p (id, n) VALUES (1, 0), (10, 0)",
    "CREATE TABLE hs.h (id BIGINT PRIMARY KEY)",
    "INSERT INTO hs.h (id) VALUES (10)",
    "CREATE TABLE public.s (id BIGINT PRIMARY KEY)",
];

/// `public` の `t`・`u` だけを読めないようにする付与。
const GRANTS: &[&str] = &[
    "GRANT USAGE ON SCHEMA hs TO reader",
    "GRANT SELECT, UPDATE, DELETE ON hs.t TO reader",
    "GRANT SELECT ON hs.u TO reader",
    "GRANT SELECT ON hs.h TO reader",
    "GRANT SELECT, UPDATE, DELETE ON public.p TO reader",
    "GRANT SELECT, INSERT ON public.s TO reader",
];

/// `path` のもとで `sqls` を明示 Tx で流して取り消し、最後の文が返した整数（昇順）か SQLSTATE を返す。
fn read(
    w: &World,
    role: u64,
    path: &str,
    route: Route,
    sqls: &[String],
) -> Result<Vec<i64>, String> {
    let mut s = w.session(role);
    let mut t = w.core.new_session_transaction();
    let set = format!("SET search_path = {path}");
    for sql in ["BEGIN", &set] {
        w.core
            .execute_sql_in_txn(&ctx(), &mut s, &mut t, sql)
            .expect("prologue");
    }
    let mut last = Ok(Vec::new());
    for sql in sqls {
        let r = match route {
            Route::Simple => w.core.execute_sql_in_txn(&ctx(), &mut s, &mut t, sql),
            Route::Extended => prepared(&w.core, &mut s, &mut t, sql),
        };
        last = match r {
            Ok(o) => Ok(integers(&format!("{o:?}"))),
            Err(e) => Err(code(&e)),
        };
        if last.is_err() {
            break;
        }
    }
    let _ = w
        .core
        .execute_sql_in_txn(&ctx(), &mut s, &mut t, "ROLLBACK");
    last
}

/// 応答の `Debug` 表現に現れる整数のセルの値（昇順）。
fn integers(text: &str) -> Vec<i64> {
    let mut v: Vec<i64> = text
        .split("Integer(")
        .skip(1)
        .filter_map(|r| r.split(')').next().and_then(|n| n.parse().ok()))
        .collect();
    v.sort_unstable();
    v
}

/// 拡張クエリでも成功することを確かめる文（部分クエリを含む `SELECT` は束縛で受け付けない）。
const EXTENDED: &[&str] = &[
    "alias",
    "join",
    "join where true",
    "cte",
    "cursor join",
    "delete",
    "merge",
];

/// 文 `name` が仕様として受け付けない語。
///
/// JOIN の `WHERE` の裸の `true` は、集合演算・`WITH` の語か、別名としての `true`・`false`・`null` が文に現れると
/// 定数として読まず、列の名前として `42703` にする（SQL-67 のポインタ。`sql::constant_words` と
/// `docs/design/system-catalog-tenant-boundary.md`「P9 の実装（#4532）」）。
fn unread_words(name: &str) -> &'static [&'static str] {
    match name {
        "join where true" => &[
            "except",
            "false",
            "intersect",
            "null",
            "true",
            "union",
            "with",
        ],
        _ => &[],
    }
}

// intentional: docs/design/privilege-check-paths.md
#[test]
fn unqualified_names_follow_the_search_path() {
    let w = World::new("sql40-target-resolution");
    for sql in SETUP.iter().chain(GRANTS) {
        w.owner(sql);
    }
    let mut ran: BTreeMap<(&str, Route), usize> = BTreeMap::new();
    let mut bad: Vec<String> = Vec::new();
    for word in WORDS {
        for c in CASES {
            let sqls: Vec<String> = c.sql.iter().map(|s| s.replace("{w}", word)).collect();
            for (path, want) in [("hs, public", c.hs), ("public, hs", c.public)] {
                for route in [Route::Simple, Route::Extended] {
                    let own = read(&w, OWNER, path, route, &sqls);
                    let got = read(&w, READER, path, route, &sqls);
                    let at = format!("{word}/{}/{path}/{route:?}", c.name);
                    // 所有者にも受け付けない形（書けない語・拡張クエリの部分クエリなど）は、行を返さないことだけを見る。
                    let Ok(rows) = own else {
                        if got.is_ok() {
                            bad.push(format!("{at}: only reader: {got:?}"));
                        }
                        continue;
                    };
                    *ran.entry((c.name, route)).or_default() += 1;
                    if rows != want {
                        bad.push(format!("{at}: owner read {rows:?}, want {want:?}"));
                    }
                    let expected = if path.starts_with("hs") {
                        Ok(want.to_vec())
                    } else {
                        Err("42501".to_string())
                    };
                    if got != expected {
                        bad.push(format!("{at}: reader {got:?}"));
                    }
                }
            }
        }
    }
    assert!(
        bad.is_empty(),
        "{} cells: {:#?}",
        bad.len(),
        &bad[..bad.len().min(60)]
    );
    // 空振りの防止: 受け付けない語（[`unread_words`]）を除いた語の 7 割以上で、2 つの順とも成功している
    // （結合は、予約語の裸の別名を受け付けない分だけ少ない）。
    let check = |c: &Case, route| {
        let words = WORDS.iter().filter(|w| !unread_words(c.name).contains(w));
        let least = words.count() * 2 * 7 / 10;
        let n = ran.get(&(c.name, route)).copied().unwrap_or(0);
        assert!(n >= least, "{}/{route:?}: only {n} cells ran", c.name);
    };
    for c in CASES {
        check(c, Route::Simple);
        if EXTENDED.contains(&c.name) {
            check(c, Route::Extended);
        }
    }
    let known = |name: &&str| CASES.iter().any(|c| c.name == *name);
    assert!(EXTENDED.iter().all(known));
}
