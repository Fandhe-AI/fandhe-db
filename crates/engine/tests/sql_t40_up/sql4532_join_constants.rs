//! JOIN を含む `SELECT` の `WHERE` の定数の項（`true`・`<列> = NULL`）
//! （SQL-67・WIRE-12 のポインタ。親 #3562）。
//!
//! 検証する契約: `true` は条件を書かない文と同じ結果／`<列> = NULL` はどの結合でも 0 行／引用付きの
//! 名前は列のまま／受理を広げない形は従来の誤りコード／権限と RLS は定数の項で緩まない。

use engine::core::EngineCore;
use engine::sql::mode::SessionState;

use crate::sql3748_common::{auto, base_world, ctx, session_for, verdict};

fn world(label: &str) -> (EngineCore, crate::temp_db::CleanupGuard) {
    let (core, g) = base_world(label, false);
    for q in [
        "CREATE TABLE ka (id BIGINT PRIMARY KEY, k INTEGER, s TEXT, v VARCHAR(8))",
        "CREATE TABLE kb (id BIGINT PRIMARY KEY, aid INTEGER, s TEXT)",
        "INSERT INTO ka (id, k, s, v) VALUES (1, 10, 'public', 'pub'), (2, -20, 'other', 'oth'), \
         (3, 30, 'p%x', 'p_')",
        "INSERT INTO kb (id, aid, s) VALUES (1, 1, 'a'), (2, 1, 'b'), (3, 2, 'a'), (4, 9, 'z')",
    ] {
        auto(&core, "alice", q);
    }
    (core, g)
}

fn run(core: &EngineCore, sql: &str) -> String {
    verdict(&core.execute_sql_in_session(&ctx("alice"), &mut session_for("alice"), sql))
}

fn bound(core: &EngineCore, sql: &str, values: &[Option<&str>]) -> String {
    let mut session = session_for("alice");
    let out = core.parse_sql_prepared(sql).and_then(|prepared| {
        core.describe_prepared_in_session(&session, &prepared)?;
        let values: Vec<_> = values
            .iter()
            .map(|v| v.map(|v| v.as_bytes().to_vec()))
            .collect();
        let parsed = core.bind_prepared(&prepared, &values)?;
        core.execute_parsed_in_session(&ctx("alice"), &mut session, &parsed)
    });
    verdict(&out)
}

const JOINS: [&str; 4] = ["JOIN", "LEFT JOIN", "RIGHT JOIN", "FULL JOIN"];

fn joined(join: &str, tail: &str) -> String {
    format!(
        "SELECT a.id, b.id FROM ka AS a {join} kb AS b ON a.id = b.aid {tail} ORDER BY a.id, b.id"
    )
}

#[test]
fn constant_true_is_the_same_as_no_condition() {
    let (core, _g) = world("sql4532-const-true");
    for join in JOINS {
        let none = run(&core, &joined(join, ""));
        assert!(none.starts_with("rows ["), "{join}: {none}");
        for w in ["true", "TRUE AND true"] {
            assert_eq!(run(&core, &joined(join, &format!("WHERE {w}"))), none);
        }
        for (with_true, without) in [
            ("true AND a.id = 1", "a.id = 1"),
            ("a.s = 'other' AND true", "a.s = 'other'"),
            ("(true AND a.s = 'other')", "a.s = 'other'"),
            (
                "true AND b.s = 'a' AND true AND a.k = 10",
                "b.s = 'a' AND a.k = 10",
            ),
        ] {
            let expected = run(&core, &joined(join, &format!("WHERE {without}")));
            assert!(expected.starts_with("rows ["), "{without}: {expected}");
            assert_eq!(
                run(&core, &joined(join, &format!("WHERE {with_true}"))),
                expected,
                "{join} {with_true}"
            );
        }
    }
    // 派生表の本文は単一の `SELECT` の外なので読まない。
    let sql = "SELECT t.bs FROM (SELECT b.s AS bs, c.id AS cid FROM kb AS b JOIN ka AS c \
               ON c.id = b.aid WHERE true AND c.s = $1) AS t ORDER BY bs";
    let out = bound(&core, sql, &[Some("public")]);
    assert!(out.starts_with("42703|"), "{out}");
}

#[test]
fn equality_with_a_null_constant_matches_no_rows() {
    let (core, _g) = world("sql4532-const-null");
    for join in JOINS {
        for w in [
            "a.s = NULL",
            "b.s = null",
            "a.id = NULL",
            "b.aid = NULL",
            "a.v = NULL",
            "s = NULL AND a.k = 10",
            "true AND a.k = NULL",
        ] {
            let out = run(&core, &joined(join, &format!("WHERE {w}")));
            // 未修飾の `s` は両表にあるため曖昧（列の解決は飛ばさない）。
            if w.starts_with("s ") {
                assert!(out.starts_with("42702|"), "{join} {w}: {out}");
            } else {
                assert_eq!(out, "rows []", "{join} {w}");
            }
        }
    }
    let sql = "SELECT count(*) FROM ka AS a FULL JOIN kb AS b ON a.id = b.aid WHERE a.s = NULL";
    assert_eq!(run(&core, sql), run(&core, &sql.replace("NULL", "'none'")));
    let out = run(&core, &joined("JOIN", "WHERE a.nosuch = NULL"));
    assert!(out.starts_with("42703|"), "{out}");
}

/// `JOIN` を持つ `SELECT` を含む文でも定数の項は同じ意味になる（`MERGE` の条件そのものは変えない）。
/// `MERGE` の入力の中の JOIN は定数を読まず、何も書き換えない。
// tracked: #4532
#[test]
fn constant_conjuncts_in_enclosing_statements() {
    let (core, _g) = world("sql4532-const-ctx");
    auto(
        &core,
        "alice",
        "CREATE TABLE kt (id BIGINT PRIMARY KEY, s TEXT)",
    );
    auto(
        &core,
        "alice",
        "INSERT INTO kt (id, s) VALUES (1, 'x'), (2, 'x')",
    );
    let select = "SELECT id, s FROM kt ORDER BY id";
    let before = run(&core, select);
    for w in ["a.s = NULL", "true AND b.id = 3"] {
        let out = run(
            &core,
            &format!(
                "MERGE INTO kt AS t USING (SELECT a.id AS sid FROM ka AS a JOIN kb AS b \
                 ON a.id = b.aid WHERE {w}) AS s ON t.id = s.sid WHEN MATCHED THEN \
                 UPDATE SET s = 'm'"
            ),
        );
        assert!(out.starts_with("42703|"), "{w}: {out}");
        assert_eq!(run(&core, select), before);
    }
}

/// 参照する表に 3 語の名前の列がある文は、定数の形を読まずに `42703`。引用付きの語はつねに列参照。
// tracked: #4532
#[test]
fn word_columns_reject_constants_and_quoted_words_stay_columns() {
    let (core, _g) = world("sql4532-const-quoted");
    for q in [
        "CREATE TABLE kq (id BIGINT PRIMARY KEY, s TEXT, \"true\" BOOLEAN, \"false\" BOOLEAN, \"null\" TEXT)",
        "INSERT INTO kq (id, s, \"true\", \"false\", \"null\") \
         VALUES (1, 'x', false, true, 'x'), (2, 'y', true, false, 'y')",
    ] {
        auto(&core, "alice", q);
    }
    let sql = |w: &str| format!("SELECT q.id FROM kq AS q JOIN ka AS a ON a.id = q.id WHERE {w}");
    let both = "rows [[SignedInteger(1)], [SignedInteger(2)]]";
    for tail in ["", " ORDER BY q.id", " LIMIT 5", " FOR UPDATE"] {
        let w = format!("\"true\"{tail}");
        assert_eq!(run(&core, &sql(&w)), "rows [[SignedInteger(2)]]", "{w}");
        let w = format!("\"false\"{tail}");
        assert_eq!(run(&core, &sql(&w)), "rows [[SignedInteger(1)]]", "{w}");
        for w in ["true", "TRUE", "false"] {
            let out = run(&core, &sql(&format!("{w}{tail}")));
            assert!(out.starts_with("42703|"), "{w}{tail}: {out}");
        }
    }
    let w = "q.s = \"null\" ORDER BY q.id";
    assert_eq!(run(&core, &sql(w)), both, "{w}");
    for w in [
        "q.s = null",
        "q.s = NULL ORDER BY q.id",
        "true AND q.s = null",
    ] {
        let out = run(&core, &sql(w));
        assert!(out.starts_with("42703|"), "{w}: {out}");
    }
}

/// `ha` は列 `"null"` を、`hc` は列 `"true"`・`"false"` を持つ。
fn word_world(label: &str) -> (EngineCore, crate::temp_db::CleanupGuard) {
    let (core, g) = base_world(label, false);
    for q in [
        "CREATE TABLE ha (id INTEGER PRIMARY KEY, s TEXT, \"null\" TEXT)",
        "CREATE TABLE hb (id INTEGER PRIMARY KEY, s TEXT)",
        "CREATE TABLE hc (id INTEGER PRIMARY KEY, s TEXT, \"true\" BOOLEAN, \"false\" BOOLEAN)",
        "INSERT INTO ha (id, s, \"null\") VALUES (1, 'x', 'x'), (2, 'y', 'q')",
        "INSERT INTO ha (id) VALUES (3)",
        "INSERT INTO hb (id, s) VALUES (1, 'x'), (2, 'y'), (3, 'z')",
        "INSERT INTO hc (id, s, \"true\", \"false\") VALUES (1, 'x', false, true), (2, 'y', true, false)",
    ] {
        auto(&core, "alice", q);
    }
    (core, g)
}

/// 定数を読む JOIN の外側・内側の、JOIN でない部分が 3 語を列として読む文は、どの形でも行を返さない。
// tracked: #4532
#[test]
fn statements_around_a_constant_join_never_read_the_words_as_columns() {
    let (core, _g) = word_world("sql4532-const-around");
    let join = |t: &str, w: &str| {
        format!("SELECT a.id, a.s FROM {t} a JOIN hb b ON a.id = b.id WHERE {w}")
    };
    let q = "(SELECT a.id, a.s, \"null\" FROM ha a JOIN hb b ON a.id = b.id WHERE true) q";
    let mut sqls = vec![
        format!("SELECT id FROM {q} WHERE s = null"),
        format!("SELECT id, null FROM {q}"),
        "WITH RECURSIVE r AS (SELECT id FROM ha WHERE s = null UNION SELECT b.id FROM hb b \
         JOIN r ON b.id = r.id WHERE true) SELECT id FROM r"
            .to_string(),
        "SELECT a.id FROM hb a, LATERAL (SELECT c.id FROM ha c WHERE c.s = a.s AND c.id = 9 \
         OR c.s = null) q WHERE true"
            .to_string(),
        "SELECT a.id FROM hb a, LATERAL (SELECT c.id FROM hc c WHERE c.s = a.s OR true) q WHERE true"
            .to_string(),
        format!("SELECT count(*) FROM {q} WHERE s = null"),
        format!("SELECT count(*) FILTER (WHERE s = null) FROM {q}"),
        format!("SELECT id, count(*) OVER (ORDER BY null) FROM {q}"),
        format!("SELECT id FROM {q} WHERE s <> null"),
        format!("SELECT id FROM {q} WHERE NOT (s = null)"),
        format!("SELECT id FROM {q} WHERE id = 9 OR s = null"),
        "SELECT a.id AS null FROM ha a JOIN hb b ON a.id = b.id WHERE true".to_string(),
        "SELECT id FROM (SELECT a.id AS i FROM hb a JOIN hb b ON a.id = b.id WHERE true) AS q (null)"
            .to_string(),
        format!("CREATE TABLE hx AS SELECT id FROM {q} WHERE s = null"),
        "SELECT id FROM ha WHERE s = null AND id IN (SELECT a.id FROM hb a JOIN hb b \
         ON a.id = b.id WHERE true)"
            .to_string(),
    ];
    for t in ["ha", "hc"] {
        for w in ["true", "a.s = null"] {
            let inner = join(t, w);
            sqls.push(inner.clone());
            sqls.push(format!("SELECT q.id FROM ({inner}) q WHERE q.id = 1"));
            sqls.push(format!("WITH c AS ({inner}) SELECT id FROM c"));
        }
    }
    sqls.push(
        "SELECT a.id FROM hc a JOIN hb b ON a.id = b.id WHERE \"true\" AND a.s = null".to_string(),
    );
    // 先頭の 5 件は、定数を読むと PostgreSQL と違う行が返る形。
    for sql in sqls.iter().take(5) {
        for out in [run(&core, sql), bound(&core, sql, &[])] {
            assert!(out.starts_with("42703|"), "{sql}: {out}");
        }
    }
    auto(
        &core,
        "alice",
        "CREATE FUNCTION fw() RETURNS bigint LANGUAGE sql AS $$ SELECT count(*) FROM ha a \
         JOIN hb b ON a.id = b.id WHERE true $$",
    );
    for out in [run(&core, "SELECT fw()"), bound(&core, "SELECT fw()", &[])] {
        assert!(!out.starts_with("rows "), "{out}");
    }
    for sql in &sqls {
        for out in [run(&core, sql), bound(&core, sql, &[])] {
            assert!(
                ["42703|", "42601|", "0A000|"]
                    .iter()
                    .any(|c| out.starts_with(c)),
                "{sql}: {out}"
            );
        }
    }
}

/// 定数を読むのはクライアントが送った単一の `SELECT` の JOIN だけ。他の文・保存した本体の内側は、
/// 3 語の列が無くても `42703` で、何も作らない・書かない。
// tracked: #4532
#[test]
fn only_a_single_select_join_reads_constants() {
    let (core, _g) = world("sql4532-const-single");
    for q in [
        "CREATE TABLE kt (id BIGINT PRIMARY KEY)",
        "INSERT INTO kt (id) VALUES (1), (2)",
    ] {
        auto(&core, "alice", q);
    }
    let join = "SELECT a.id FROM ka AS a JOIN kb AS b ON a.id = b.aid WHERE a.s = NULL";
    let plain = "SELECT a.id FROM ka AS a JOIN kb AS b ON a.id = b.aid WHERE true AND b.id = 3";
    for (sql, expected) in [
        (join, "rows []"),
        (plain, "rows [[SignedInteger(2)]]"),
        (
            "SELECT count(*) FROM ka AS a JOIN kb AS b ON a.id = b.aid WHERE true",
            "rows [[Integer(3)]]",
        ),
    ] {
        for out in [run(&core, sql), bound(&core, sql, &[])] {
            assert_eq!(out, expected, "{sql}");
        }
    }
    // 定数を外した対照は成功し、定数を書くと `42703` で何も作らない・書かない。
    auto(&core, "alice", "CREATE TABLE kc (id BIGINT PRIMARY KEY)");
    let count = "SELECT id FROM kt ORDER BY id";
    let before = run(&core, count);
    let from = "FROM ka AS a JOIN kb AS b ON a.id = b.aid {w}";
    let body = format!("SELECT a.id AS i {from}");
    for template in [
        format!("SELECT q.i FROM ({body}) AS q"),
        "WITH RECURSIVE r AS (SELECT id FROM kt WHERE id = 1 UNION SELECT b.id FROM kb AS b \
         JOIN r ON b.aid = r.id {w}) SELECT id FROM r"
            .to_string(),
        format!("EXPLAIN {body}"),
        // 次の 4 形は単一の `SELECT` だが、JOIN を本文にした射影へ組み直す形・行ロックの形なので読まない。
        format!("SELECT a.id, current_schema() {from}"),
        format!("SELECT a.id, a.id = 1 AS x {from}"),
        format!("SELECT a.id, row_number() OVER (ORDER BY b.id) AS n {from}"),
        format!("{body} FOR UPDATE"),
        format!("INSERT INTO {{t}} (id) SELECT b.id {from} USING OPERATION_ID 'single-{{t}}'"),
        format!("CREATE TABLE {{t}}_new AS SELECT b.id {from}"),
    ] {
        let control = template.replace("{w}", "").replace("{t}", "kc");
        let out = run(&core, &control);
        assert!(!out.contains('|'), "{control}: {out}");
        let sql = template.replace("{w}", "WHERE true").replace("{t}", "kt");
        for out in [run(&core, &sql), bound(&core, &sql, &[])] {
            assert!(out.starts_with("42703|"), "{sql}: {out}");
        }
        assert_eq!(run(&core, count), before, "{sql}");
        let out = run(&core, "SELECT id FROM kt_new");
        assert!(out.starts_with("42P01|"), "{sql}: {out}");
    }
}

/// 関数の本体と `DO` の中の JOIN は定数を読まず、何も書かない。
// tracked: #4532
#[test]
fn stored_bodies_never_read_constants() {
    let (core, _g) = world("sql4532-const-bodies");
    let mut owner = session_for("alice");
    owner.allow_ddl();
    let mut as_owner =
        |sql: &str| verdict(&core.execute_sql_in_session(&ctx("alice"), &mut owner, sql));
    auto(&core, "alice", "CREATE TABLE kt (id BIGINT PRIMARY KEY)");
    let join = "SELECT count(*) FROM ka AS a JOIN kb AS b ON a.id = b.aid WHERE true";
    let insert = "INSERT INTO kt (id) SELECT a.id FROM ka AS a JOIN kb AS b ON a.id = b.aid \
                  WHERE true AND b.id = 3";
    for (define, call) in [
        (
            format!("CREATE FUNCTION f1() RETURNS bigint LANGUAGE sql AS $$ {join} $$"),
            "SELECT f1()".to_string(),
        ),
        (
            "CREATE FUNCTION f2() RETURNS bigint LANGUAGE plpgsql AS $$ DECLARE n bigint; \
             BEGIN SELECT count(*) INTO n FROM ka AS a JOIN kb AS b ON a.id = b.aid \
             WHERE true; RETURN n; END $$"
                .to_string(),
            "SELECT f2()".to_string(),
        ),
        (
            format!("CREATE FUNCTION f3() RETURNS bigint BEGIN ATOMIC {join}; END"),
            "SELECT f3()".to_string(),
        ),
        (
            String::new(),
            format!("DO $$ DECLARE r record; BEGIN FOR r IN {join} LOOP END LOOP; END $$"),
        ),
        (String::new(), format!("DO $$ BEGIN {insert}; END $$")),
    ] {
        if !define.is_empty() {
            as_owner(&define);
        }
        let out = as_owner(&call);
        assert!(out.starts_with("42703|"), "{define} {call}: {out}");
    }
    assert_eq!(run(&core, "SELECT id FROM kt"), "rows []");
}

/// カーソル・`INSERT ... SELECT` は読まず、明示トランザクションの単一の `SELECT` は読む。同じ
/// トランザクションで 3 語の列を足した後は読まない。
#[test]
fn explicit_transactions_follow_the_same_rule() {
    let (core, _g) = world("sql4532-const-exec");
    let mut session = session_for("alice");
    session.allow_ddl();
    let mut txn = core.new_session_transaction();
    let mut step =
        |sql: &str| verdict(&core.execute_sql_in_txn(&ctx("alice"), &mut session, &mut txn, sql));
    let select = "SELECT a.id FROM ka AS a JOIN kb AS b ON a.id = b.aid WHERE a.s = NULL";
    for sql in [
        format!("DECLARE c1 CURSOR FOR {select}"),
        format!("INSERT INTO kb (id) {select}"),
    ] {
        assert_eq!(step("BEGIN").split('|').count(), 1);
        let out = step(&sql);
        assert!(out.starts_with("42703|"), "{sql}: {out}");
        step("ROLLBACK");
    }
    step("BEGIN");
    assert_eq!(step(select), "rows []");
    // 拡張クエリも同じで、同じ Tx で書いた後も読む。
    let extended = |session: &mut SessionState, txn: &mut _| {
        verdict(
            &core
                .parse_sql_prepared_with_declared_in_txn(session, txn, select, &[])
                .and_then(|p| {
                    core.describe_prepared_in_txn(session, txn, &p)?;
                    let parsed = core.bind_prepared_in_txn(session, txn, &p, &[])?;
                    core.execute_parsed_in_txn(&ctx("alice"), session, txn, &parsed)
                }),
        )
    };
    step("ROLLBACK");
    let mut other = session_for("alice");
    let mut writing = core.new_session_transaction();
    for sql in [
        "BEGIN",
        "INSERT INTO kb (id, aid) VALUES (50, 9) USING OPERATION_ID 'txn-w'",
    ] {
        let out = verdict(&core.execute_sql_in_txn(&ctx("alice"), &mut other, &mut writing, sql));
        assert!(!out.contains('|'), "{sql}: {out}");
        assert_eq!(extended(&mut other, &mut writing), "rows []", "{sql}");
    }
    drop(writing);
    step("BEGIN");
    let out = step("ALTER TABLE ka ADD COLUMN \"null\" TEXT");
    assert!(!out.contains('|'), "{out}");
    let out = step(select);
    assert!(out.starts_with("42703|"), "{out}");
}

/// ビューの公開する列、列の別名の並びに 3 語がある文は、定数を読まない。
#[test]
fn view_columns_and_column_lists_naming_the_words_reject_constants() {
    let (core, _g) = word_world("sql4532-const-viewcols");
    auto(&core, "alice", "CREATE VIEW hv AS SELECT id, s FROM ha");
    auto(
        &core,
        "alice",
        "CREATE VIEW hw (id, \"null\") AS SELECT id, s FROM hb",
    );
    let join = "JOIN hb AS b ON q.id = b.id WHERE true";
    for from in [
        "(SELECT id FROM hw) AS q",
        "(SELECT id, s FROM hb) AS q(id, \"null\")",
        "(SELECT id, s FROM hb) q(\"true\", s)",
    ] {
        let sql = format!("SELECT b.id FROM {from} {join}");
        let out = run(&core, &sql);
        assert!(!out.starts_with("rows "), "{sql}: {out}");
    }
}

/// 定数を読むかは、引用付きの語・`AS` の別名でも決まり、参照する表に列が無くても拒否する。
#[test]
fn quoted_or_aliased_words_in_the_statement_reject_constants() {
    let (core, _g) = world("sql4532-const-lexical");
    for head in [
        "a.id AS null",
        "a.id AS \"true\"",
        "a.id AS \"null\"",
        "a.id, \"false\"",
    ] {
        let sql = format!("SELECT {head} FROM ka AS a JOIN kb AS b ON a.id = b.aid WHERE true");
        let out = run(&core, &sql);
        assert!(!out.starts_with("rows "), "{sql}: {out}");
    }
}

/// 解析の後、行を読む前に 3 語の列が足された文は、実行の時点の定義で拒否する。
#[test]
fn a_word_column_added_after_parse_rejects_the_constant_at_execution() {
    let (core, _g) = world("sql4532-const-prepared");
    let sql = joined("JOIN", "WHERE a.s = NULL");
    let mut session = session_for("alice");
    let prepared = core.parse_sql_prepared(&sql).expect("parse");
    let simple = core.parse_sql(&sql).expect("parse");
    let execute = |session: &mut SessionState| {
        [
            verdict(&core.bind_prepared(&prepared, &[]).and_then(|parsed| {
                core.execute_parsed_in_session(&ctx("alice"), session, &parsed)
            })),
            verdict(&core.execute_parsed_in_session(&ctx("alice"), session, &simple)),
        ]
    };
    assert_eq!(execute(&mut session), ["rows []", "rows []"]);
    auto(&core, "alice", "ALTER TABLE ka ADD COLUMN \"null\" TEXT");
    for out in execute(&mut session) {
        assert!(out.starts_with("42703|"), "{out}");
    }
}

/// 列の別名の並びとマテリアライズドビューの公開する列に 3 語がある文は、定数を読まず何も消さない。
// tracked: #4532
#[test]
fn materialized_names_reject_constants() {
    let (core, _g) = world("sql4532-const-names");
    let mut owner = session_for("alice");
    owner.allow_ddl();
    for sql in [
        "CREATE MATERIALIZED VIEW km (id, \"null\") AS SELECT id, s FROM ka",
        "CREATE TABLE kt (id BIGINT PRIMARY KEY)",
        "INSERT INTO kt (id) VALUES (1), (2) USING OPERATION_ID 'names-i'",
    ] {
        let out = verdict(&core.execute_sql_in_session(&ctx("alice"), &mut owner, sql));
        assert!(!out.contains('|'), "{sql}: {out}");
    }
    let count = "SELECT id FROM kt ORDER BY id";
    let before = run(&core, count);
    let with = "WITH r (id, s, \"null\") AS MATERIALIZED (SELECT id, s, s FROM ka) \
                SELECT r.id FROM r JOIN kb AS b ON r.id = b.id WHERE true";
    let matview = "SELECT q.id FROM km AS q JOIN kb AS b ON q.id = b.id WHERE true";
    for sql in [
        with.to_string(),
        matview.to_string(),
        "SELECT q.id FROM (SELECT id FROM km) AS q JOIN kb AS b ON q.id = b.id WHERE true"
            .to_string(),
        format!(
            "MERGE INTO kt AS t USING ({matview}) AS u ON t.id = u.id WHEN MATCHED THEN DELETE"
        ),
    ] {
        for out in [run(&core, &sql), bound(&core, &sql, &[])] {
            assert!(
                ["42703|", "42601|", "0A000|"]
                    .iter()
                    .any(|c| out.starts_with(c)),
                "{sql}: {out}"
            );
        }
        assert_eq!(run(&core, count), before, "{sql}");
    }
}

/// JOIN の外側の表（`MERGE` の書き込み先・再帰項の起点・外側の副問い合わせの表）に 3 語の列がある文は、
/// 定数を読まず何も書き換えない。
// tracked: #4532
#[test]
fn outer_tables_with_word_columns_are_never_read_as_constants() {
    let (core, _g) = world("sql4532-const-outer");
    for q in [
        "CREATE TABLE ko (id BIGINT PRIMARY KEY, s TEXT)",
        "INSERT INTO ko (id, s) VALUES (1, 'x'), (2, 'y')",
        "ALTER TABLE ko ADD COLUMN \"null\" TEXT",
    ] {
        auto(&core, "alice", q);
    }
    let src = "SELECT a.id AS i FROM ka AS a JOIN kb AS b ON a.id = b.aid WHERE true";
    let select = "SELECT id, s FROM ko ORDER BY id";
    let before = run(&core, select);
    for sql in [
        format!(
            "MERGE INTO ko AS t USING ({src}) AS q ON t.id = q.i AND t.s = null \
             WHEN MATCHED THEN DELETE USING OPERATION_ID 'outer-m'"
        ),
        "WITH RECURSIVE r AS (SELECT id FROM ko WHERE s = null UNION SELECT b.id FROM kb AS b \
         JOIN r ON b.id = r.id WHERE true) SELECT id FROM r"
            .to_string(),
        format!("SELECT id FROM ko WHERE s = null AND id IN ({src})"),
    ] {
        // 副問い合わせの JOIN は構文の拒否（`42601`）が先に返る。
        for out in [run(&core, &sql), bound(&core, &sql, &[])] {
            assert!(
                ["42703|", "42601|"].iter().any(|c| out.starts_with(c)),
                "{sql}: {out}"
            );
        }
        assert_eq!(run(&core, select), before, "{sql}");
    }
}

/// 列 `"null"`・`"true"`・`"false"` がある表で、定数を含む条件はどの位置でも PostgreSQL と同じ行か、拒否になる。
/// 書き込みの文（`MERGE`・`INSERT ... SELECT`・`UPDATE ... FROM`）も同じで、拒否した文は何も変えない。
// tracked: #4532
#[test]
fn words_that_name_columns_never_read_differently_from_constants() {
    let (core, _g) = world("sql4532-const-matrix");
    for q in [
        "CREATE TABLE ga (id BIGINT PRIMARY KEY, s TEXT, \"null\" TEXT, \"true\" BOOLEAN, \"false\" BOOLEAN)",
        "CREATE TABLE gb (id BIGINT PRIMARY KEY)",
        "INSERT INTO ga (id, s, \"null\", \"true\", \"false\") \
         VALUES (1, 'x', 'x', false, true), (2, 'y', 'q', true, false)",
        "INSERT INTO gb (id) VALUES (1), (2)",
    ] {
        auto(&core, "alice", q);
    }
    let all: &[i64] = &[1, 2];
    let y: &[i64] = &[2];
    let none: &[i64] = &[];
    // （ON へ足す条件, WHERE, PostgreSQL の行）。
    let mut cases: Vec<(String, String, &[i64])> = Vec::new();
    let mut add = |on: &str, w: &str, rows| cases.push((on.to_string(), w.to_string(), rows));
    for (w, rows) in [
        ("true", all),
        ("false", none),
        ("a.s = null", none),
        ("true AND null", none),
        ("true AND false", none),
        ("true AND true", all),
        ("true AND a.s = null", none),
        ("true AND null = a.s", none),
        ("true AND a.s >= null", none),
        ("true AND a.s < null", none),
        ("true AND null < a.s", none),
        ("true AND null = null", none),
        ("true AND (a.s = 'y' OR a.s = null)", y),
        ("true AND (a.s = 'y' OR null = a.s)", y),
        ("true AND (a.s = 'y' OR null)", y),
        ("true AND (a.s = 'y' OR true)", all),
        ("true AND (a.s = 'y' OR false)", y),
        ("true AND (a.s = 'y' OR NULL)", y),
        ("TRUE AND (a.s = 'y' OR TRUE)", all),
        ("true AND NOT null", none),
        ("true AND NOT false", all),
        ("true AND (a.s = null OR a.s = 'y')", y),
        ("a.s = 'x' AND a.s = null", none),
    ] {
        add("", w, rows);
    }
    for (on, rows) in [
        (" AND true", all),
        (" AND null", none),
        (" AND false", none),
        (" AND a.s = null", none),
        (" AND (a.s = 'y' OR true)", all),
    ] {
        add(on, "true", rows);
        add(on, "a.s = null", none);
    }
    let join =
        |on: &str, w: &str| format!("FROM ga AS a JOIN gb AS b ON a.id = b.id{on} WHERE {w}");
    let ids = |rows: &[i64]| {
        let cells: Vec<String> = rows
            .iter()
            .map(|i| format!("[SignedInteger({i})]"))
            .collect();
        format!("rows [{}]", cells.join(", "))
    };
    // `ON` の裸の語が真偽列でない列に解決される文は、束縛段の型の拒否（`22000`）が先に返る。
    let rejected = |out: &str| {
        ["42703|", "42601|", "22000|"]
            .iter()
            .any(|code| out.starts_with(code))
    };
    let count = |t: &str| run(&core, &format!("SELECT id FROM {t} ORDER BY id"));
    for (n, (on, w, rows)) in cases.iter().enumerate() {
        let q = format!("SELECT a.id AS i {}", join(on, w));
        let out = run(&core, &format!("{q} ORDER BY a.id"));
        assert!(rejected(&out) || out == ids(rows), "{q}: {out}");
        let rest: Vec<i64> = all.iter().copied().filter(|i| !rows.contains(i)).collect();
        for (kind, table) in [("merge", "gm"), ("insert", "gi"), ("update", "gu")] {
            let t = format!("{table}{n}");
            auto(
                &core,
                "alice",
                &format!("CREATE TABLE {t} (id BIGINT PRIMARY KEY, v INTEGER)"),
            );
            if kind != "insert" {
                auto(
                    &core,
                    "alice",
                    &format!("INSERT INTO {t} (id, v) VALUES (1, 0), (2, 0)"),
                );
            }
            let before = count(&t);
            let (sql, check, expected) = match kind {
                "merge" => (
                    format!(
                        "MERGE INTO {t} USING ({q}) AS u ON {t}.id = u.i WHEN MATCHED THEN DELETE \
                         USING OPERATION_ID 'm{n}'"
                    ),
                    format!("SELECT id FROM {t} ORDER BY id"),
                    ids(&rest),
                ),
                "insert" => (
                    format!("INSERT INTO {t} (id) {q} USING OPERATION_ID 'i{n}'"),
                    format!("SELECT id FROM {t} ORDER BY id"),
                    ids(rows),
                ),
                _ => (
                    format!(
                        "UPDATE {t} SET v = 1 FROM ({q}) AS u WHERE {t}.id = u.i USING OPERATION_ID 'u{n}'"
                    ),
                    format!("SELECT id FROM {t} WHERE v = 1 ORDER BY id"),
                    ids(rows),
                ),
            };
            let out = run(&core, &sql);
            if rejected(&out) {
                assert_eq!(count(&t), before, "{sql}");
                if kind == "update" {
                    assert_eq!(run(&core, &check), ids(none), "{sql}");
                }
            } else {
                assert!(!out.contains('|'), "{sql}: {out}");
                assert_eq!(run(&core, &check), expected, "{sql}");
            }
        }
    }
    // 選択リストなど、条件の外の位置で同じ語を列として読む文も拒否する。
    for head in ["a.id, null", "a.id, true", "a.id, false"] {
        let out = run(
            &core,
            &format!("SELECT {head} {}", join("", "true AND a.s = null")),
        );
        assert!(rejected(&out), "{head}: {out}");
    }
    // 定数を含む派生表の本文を、定数の無い JOIN の中で読む形。
    for w in ["c.s = 'y' OR null", "c.s = 'y' OR true"] {
        let sql = format!(
            "SELECT q.i FROM (SELECT a.id AS i {}) AS q JOIN ga AS c ON c.id = q.i WHERE {w} ORDER BY q.i",
            join("", "true")
        );
        let out = run(&core, &sql);
        let rows = if w.ends_with("true") { all } else { y };
        assert!(rejected(&out) || out == ids(rows), "{sql}: {out}");
    }
    // 逆向き: 定数が外側にあり、本文が同じ語を列として読む形。
    let sql = format!(
        "SELECT q.i FROM (SELECT a.id AS i {}) AS q JOIN ga AS c ON c.id = q.i WHERE true ORDER BY q.i",
        join("", "a.s >= null")
    );
    let out = run(&core, &sql);
    assert!(rejected(&out) || out == ids(none), "{sql}: {out}");
}

/// 列の無い引用付きの語は定数にならず、簡易クエリと拡張クエリのどちらも `42703`。`MERGE` の
/// `WHEN NOT MATCHED BY SOURCE THEN DELETE` は 1 行も消さない。
#[test]
fn quoted_words_without_a_column_are_never_constants() {
    let (core, _g) = world("sql4532-const-nocolumn");
    let shapes = [
        joined("JOIN", "WHERE \"true\""),
        joined("JOIN", "WHERE \"false\""),
        joined("JOIN", "WHERE a.s = \"null\""),
        joined("LEFT JOIN", "WHERE a.s = \"NULL\""),
        joined("JOIN", "WHERE true AND \"true\""),
        joined("JOIN", "WHERE true AND a.s = \"end\""),
    ];
    let mut shapes = shapes.to_vec();
    for tail in ["", " FOR UPDATE", " FOR SHARE", " FETCH FIRST 2 ROWS ONLY"] {
        for w in ["\"true\"", "\"false\"", "a.s = \"null\""] {
            shapes.push(format!(
                "SELECT a.id FROM ka AS a JOIN kb AS b ON a.id = b.aid WHERE {w}{tail}"
            ));
        }
    }
    for w in ["\"true\"", "a.s = \"null\""] {
        shapes.push(format!(
            "MERGE INTO kb AS t USING (SELECT a.id AS x FROM ka AS a JOIN kb AS b ON a.id = b.aid \
             WHERE {w}) AS u ON t.id = u.x WHEN NOT MATCHED BY SOURCE THEN DELETE \
             USING OPERATION_ID 'op-quoted'"
        ));
    }
    let count = "SELECT count(*) FROM kb";
    let before = run(&core, count);
    for sql in &shapes {
        for out in [run(&core, sql), bound(&core, sql, &[])] {
            assert!(out.starts_with("42703|"), "{sql}: {out}");
        }
        assert_eq!(run(&core, count), before, "{sql}");
    }
}

/// 定数の項は最上位の `AND` の要素だけ。`OR` の下・定数 `false`・ON・結合 DML は従来どおり。
// tracked: #4532
#[test]
fn other_constant_shapes_stay_rejected() {
    let (core, _g) = world("sql4532-const-rej");
    for w in ["false", "NULL", "a.id < NULL", "true = true", "NULL = a.s"] {
        let out = run(&core, &joined("JOIN", &format!("WHERE {w}")));
        assert!(out.starts_with("42703|"), "{w}: {out}");
    }
    for (w, code) in [
        ("true OR a.s = 'x'", "42703|"),
        ("a.s = 'x' OR b.s = NULL", "42703|"),
        ("a.s = 'x' OR a.s = 'y' AND true", "42703|"),
        ("true AND a.s = 'x' OR a.s = 'y'", "42703|"),
        // 整数の等値は `OR` の下で従来どおりの固定の拒否。
        ("true OR a.id = 1", "42601|"),
    ] {
        let out = run(&core, &joined("JOIN", &format!("WHERE {w}")));
        assert!(out.starts_with(code), "{w}: {out}");
    }
    for sql in [
        "SELECT a.id FROM ka AS a JOIN kb AS b ON a.id = b.aid AND a.s = NULL",
        "UPDATE kb SET s = 'u' FROM ka AS a WHERE a.id = kb.aid AND true",
        "DELETE FROM kb USING ka AS a WHERE a.id = kb.aid AND a.s = NULL",
    ] {
        let out = run(&core, sql);
        assert!(out.starts_with("42703|"), "{sql}: {out}");
    }
    let sql = "MERGE INTO kb AS t USING ka AS a ON a.id = t.aid AND true \
               WHEN MATCHED THEN UPDATE SET s = 'm'";
    let out = run(&core, sql);
    assert!(out.starts_with("42601|"), "{out}");
}

/// 定数の項を併用しても、読み取り権限と RLS は変わらない。
#[test]
fn constant_conjuncts_keep_privileges_and_row_policies() {
    let (core, _g) = world("sql4532-const-acl");
    let mut operator = session_for("alice");
    operator.allow_ddl();
    for sql in ["CREATE ROLE ra", "CREATE ROLE rb", "CREATE ROLE rc"] {
        let out = verdict(&core.execute_sql_in_session(&ctx("alice"), &mut operator, sql));
        assert!(!out.contains('|'), "{sql}: {out}");
    }
    let mut owner = SessionState::default();
    assert!(owner.bind_resolution_tenant("alice"));
    owner.bind_role_ids(1, 1);
    owner.allow_ddl();
    let as_owner = |owner: &mut SessionState, sql: &str| {
        let out = verdict(&core.execute_sql_in_session(&ctx("alice"), owner, sql));
        assert!(!out.contains('|'), "{sql}: {out}");
    };
    let as_reader = |sql: &str| {
        let mut reader = SessionState::default();
        assert!(reader.bind_resolution_tenant("alice"));
        reader.bind_role_ids(2, 2);
        verdict(&core.execute_sql_in_session(&ctx("alice"), &mut reader, sql))
    };
    let shapes = [
        joined("JOIN", "WHERE true"),
        joined("JOIN", "WHERE a.s = NULL"),
    ];
    as_owner(&mut owner, "GRANT SELECT ON kb TO rb");
    for sql in &shapes {
        let out = as_reader(sql);
        assert!(out.starts_with("42501|"), "{sql}: {out}");
    }
    as_owner(&mut owner, "GRANT SELECT ON ka TO rb");
    as_owner(&mut owner, "ALTER TABLE kb ENABLE ROW LEVEL SECURITY");
    as_owner(
        &mut owner,
        "CREATE POLICY p_sel ON kb FOR SELECT USING (s = 'b')",
    );
    assert_eq!(
        as_reader(&joined("JOIN", "WHERE true")),
        "rows [[SignedInteger(1), SignedInteger(2)]]"
    );
    assert_eq!(as_reader(&joined("JOIN", "WHERE a.s = NULL")), "rows []");
    // 3 語の列の有無は、権限の無いロールの応答に現れない（判定は権限の検査の後）。
    let probe = |sql: &str| {
        let mut reader = SessionState::default();
        assert!(reader.bind_resolution_tenant("alice"));
        reader.bind_role_ids(3, 3);
        verdict(&core.execute_sql_in_session(&ctx("alice"), &mut reader, sql))
    };
    let without: Vec<String> = shapes.iter().map(|sql| probe(sql)).collect();
    as_owner(&mut owner, "ALTER TABLE ka ADD COLUMN \"null\" TEXT");
    for (sql, expected) in shapes.iter().zip(&without) {
        assert!(expected.starts_with("42501|"), "{sql}: {expected}");
        assert_eq!(&probe(sql), expected, "{sql}");
    }
    as_owner(&mut owner, "ALTER TABLE ka DROP COLUMN \"null\"");
    // 列単位の権限だけでは定数の項が無くても JOIN は読めず、定数の項を足しても応答は変わらない。
    as_owner(&mut owner, "REVOKE SELECT ON ka FROM rb");
    as_owner(&mut owner, "GRANT SELECT (id, s) ON ka TO rb");
    let base = as_reader(&joined("JOIN", ""));
    assert!(base.starts_with("42501|"), "{base}");
    for tail in ["WHERE true", "WHERE a.s = NULL", "WHERE a.k = NULL"] {
        assert_eq!(as_reader(&joined("JOIN", tail)), base, "{tail}");
    }
    // 他テナントは定数の項の有無で応答が変わらない。
    for tenant in ["bob", "carol"] {
        let on = |sql: &str| {
            verdict(&core.execute_sql_in_session(&ctx(tenant), &mut session_for(tenant), sql))
        };
        assert_eq!(
            on(&joined("JOIN", "WHERE true")),
            on(&joined("JOIN", "")),
            "{tenant}"
        );
    }
}

/// 定数を読む文の外側（`JOIN` の外）の条件が、同じ語を列として読む形は拒否し、何も書き換えない。
// tracked: #4532
#[test]
fn enclosing_statements_never_read_the_words_as_columns() {
    let (core, _g) = world("sql4532-const-enclosing");
    for q in [
        "CREATE TABLE ga (id BIGINT PRIMARY KEY, s TEXT)",
        "INSERT INTO ga (id, s) VALUES (1, 'x'), (2, 'y')",
        "CREATE TABLE gb (id BIGINT PRIMARY KEY)",
        "INSERT INTO gb (id) VALUES (1), (2)",
        "CREATE TABLE gq (id BIGINT PRIMARY KEY, s TEXT, \"true\" BOOLEAN)",
        "INSERT INTO gq (id, s, \"true\") VALUES (1, 'x', false), (2, 'y', true)",
    ] {
        auto(&core, "alice", q);
    }
    let src = "SELECT a.id AS i FROM ga AS a JOIN gb AS b ON a.id = b.id WHERE true";
    let both = "rows [[SignedInteger(1), Text(\"x\")], [SignedInteger(2), Text(\"y\")]]";
    for (n, template) in [
        "MERGE INTO {t} AS t USING ({src}) AS q ON t.id = q.i AND t.s = null WHEN MATCHED THEN DELETE",
        "MERGE INTO {t} AS t USING ({src}) AS q ON t.id = q.i AND (t.s = 'y' OR true) WHEN MATCHED THEN DELETE",
        "MERGE INTO {t} AS t USING ({src}) AS q ON t.id = q.i WHEN MATCHED AND (t.s = 'y' OR true) THEN DELETE",
        "INSERT INTO {t} (id, s) SELECT a.id, a.s FROM ga AS a JOIN gb AS b ON a.id = b.id WHERE true \
         ON CONFLICT (id) DO UPDATE SET s = 'z' WHERE {t}.s = null",
    ]
    .iter()
    .enumerate()
    {
        let t = format!("gt{n}");
        auto(
            &core,
            "alice",
            &format!("CREATE TABLE {t} (id BIGINT PRIMARY KEY, s TEXT, \"null\" TEXT, \"true\" BOOLEAN)"),
        );
        auto(
            &core,
            "alice",
            &format!("INSERT INTO {t} (id, s, \"null\", \"true\") VALUES (1, 'x', 'x', false), (2, 'y', 'q', true)"),
        );
        let sql = format!(
            "{} USING OPERATION_ID 'e{n}'",
            template.replace("{t}", &t).replace("{src}", src)
        );
        let out = run(&core, &sql);
        assert!(out.starts_with("42703|"), "{sql}: {out}");
        assert_eq!(run(&core, &format!("SELECT id, s FROM {t} ORDER BY id")), both, "{sql}");
    }
    // 定数を最上位で読まない文は `main` と同じに読む（`OR` の下の `AND true` は定数の語にならない）。
    auto(
        &core,
        "alice",
        "CREATE TABLE go (id BIGINT PRIMARY KEY, \"on\" TEXT, \"true\" BOOLEAN)",
    );
    auto(
        &core,
        "alice",
        "INSERT INTO go (id, \"on\", \"true\") VALUES (1, 'x', false), (2, 'y', true)",
    );
    let from = "SELECT q.id FROM go AS q JOIN ga AS a ON a.id = q.id WHERE";
    let out = run(
        &core,
        &format!("{from} a.s = 'x' OR a.s = 'y' AND true ORDER BY q.id"),
    );
    assert_eq!(out, "rows [[SignedInteger(1)], [SignedInteger(2)]]");
    // 列 `"on"` があっても、定数の判定は `ON` 句と取り違えない。
    let out = run(
        &core,
        &format!("{from} \"on\" = 'x' AND true AND (a.s = 'y' OR true)"),
    );
    assert!(out.starts_with("42703|"), "{out}");
}

/// 同じトランザクションの未確定の DDL で足した 3 語の列も、実行と同じ読み取り源で数える。
#[test]
fn uncommitted_word_columns_reject_constants() {
    let (core, _g) = world("sql4532-const-uncommitted");
    let statements = [
        "WITH RECURSIVE r AS (SELECT id FROM ka WHERE s = null UNION SELECT b.id FROM kb AS b \
         JOIN r ON b.id = r.id WHERE true) SELECT id FROM r",
        "SELECT a.id FROM kb AS a, LATERAL (SELECT c.id FROM ka AS c WHERE c.s = a.s AND c.id = 9 \
         OR c.s = null) AS q WHERE true",
        "SELECT a.id FROM ka AS a JOIN kb AS b ON a.id = b.aid WHERE a.s = null",
        "CREATE TABLE kt AS SELECT a.id FROM ka AS a JOIN kb AS b ON a.id = b.aid WHERE true",
    ];
    for sql in statements {
        let mut session = session_for("alice");
        session.allow_ddl();
        let mut txn = core.new_session_transaction();
        let mut step = |sql: &str| {
            verdict(&core.execute_sql_in_txn(&ctx("alice"), &mut session, &mut txn, sql))
        };
        for setup in ["BEGIN", "ALTER TABLE ka ADD COLUMN \"null\" TEXT"] {
            let out = step(setup);
            assert!(!out.contains('|'), "{setup}: {out}");
        }
        let out = step(sql);
        assert!(out.starts_with("42703|"), "{sql}: {out}");
    }
}
