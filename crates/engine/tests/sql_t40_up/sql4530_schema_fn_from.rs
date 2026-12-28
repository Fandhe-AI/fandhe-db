//! 表を読む文の `current_schema()`・`current_schemas()`（TABLE-27 のポインタ。親 #3562）。
//!
//! 検証する契約: 値が FROM なしの形と一致する／同じ Tx の未 commit の SCHEMA と `search_path` に追随する／
//! JOIN の条件と、`EXPLAIN`・`COPY ... TO`・`DECLARE`・`INSERT ... SELECT`・CTAS・採番項目の内側で使える／
//! 定義・書き込みの文脈は閉じたまま／他テナントの有無で応答が変わらない。

use engine::core::{CopyPlan, EngineCore};
use engine::sql::mode::SessionState;
use engine::sql::SqlOutcome;

use crate::sql3748_common::{
    auto, base_world, ctx, read, session_for, tx_as, tx_ok, verdict, wire_ext,
};

const FIXED: &str =
    "0A000|feature not supported: current_schema() is not supported in this context";

fn run(core: &EngineCore, s: &mut SessionState, sql: &str) -> String {
    verdict(&core.execute_sql_in_session(&ctx("alice"), s, sql))
}

fn cells(rows: &[&str]) -> String {
    format!("rows [{}]", rows.join(", "))
}

fn text(v: &str) -> String {
    format!("[Text({v:?})]")
}

fn world(label: &str, with_others: bool) -> (EngineCore, crate::temp_db::CleanupGuard) {
    let (core, g) = base_world(label, with_others);
    for q in [
        "CREATE TABLE n (id BIGINT PRIMARY KEY, ns TEXT)",
        "INSERT INTO n (id, ns) VALUES (1, 'public'), (2, 's0'), (3, NULL), (4, 'other')",
        "CREATE TABLE m (id BIGINT PRIMARY KEY, ns TEXT)",
        "INSERT INTO m (id, ns) VALUES (1, 'public'), (2, 's0'), (3, NULL), (4, 'x')",
    ] {
        auto(&core, "alice", q);
    }
    (core, g)
}

fn ids(v: &[i64]) -> String {
    format!(
        "rows [{}]",
        v.iter()
            .map(|i| format!("[SignedInteger({i})]"))
            .collect::<Vec<_>>()
            .join(", ")
    )
}

/// 値は同じセッションの FROM なしの形と一致する（`search_path` の並び・`$user`・不在の SCHEMA・空）。
#[test]
fn values_match_the_fromless_form() {
    let (core, _g) = world("sql4530-match", false);
    for path in [
        "public",
        "s0, public",
        "nosuch, s0",
        "\"$user\", public",
        "pg_catalog, s0",
        "pg_temp, s0",
        "nosuch",
    ] {
        let mut s = session_for("alice");
        s.set_session_user("s0");
        assert!(run(&core, &mut s, &format!("SET search_path TO {path}")).starts_with("SetSearch"));
        for expr in [
            "current_schema()",
            "current_schemas(false)",
            "current_schemas(true)",
            "current_schemas(NULL)",
            "(current_schemas(false))[1]",
        ] {
            let fromless = run(&core, &mut s, &format!("SELECT {expr}"));
            let from = run(
                &core,
                &mut s,
                &format!("SELECT {expr} FROM public.n WHERE id = 1"),
            );
            assert!(fromless.starts_with("rows"), "{path} {expr}: {fromless}");
            assert_eq!(from, fromless, "{path} {expr}");
        }
    }
}

#[test]
fn where_and_array_forms_filter_rows() {
    let (core, _g) = world("sql4530-where", false);
    let mut s = session_for("alice");
    run(&core, &mut s, "SET search_path TO s0, public");
    for (pred, want) in [
        ("ns = current_schema()", vec![2]),
        ("current_schema() = ns", vec![2]),
        ("ns = ANY (current_schemas(false))", vec![1, 2]),
        ("ns <> ALL (current_schemas(false))", vec![4]),
        ("ns = (current_schemas(false))[2]", vec![1]),
        ("ns = (current_schemas(false))[9]", vec![]),
        ("ns = ANY (current_schemas(NULL))", vec![]),
    ] {
        let sql = format!("SELECT id FROM public.n WHERE {pred} ORDER BY id");
        assert_eq!(run(&core, &mut s, &sql), ids(&want), "{pred}");
    }
    for sql in [
        "SELECT count(*) FROM public.n WHERE ns = current_schema()",
        "SELECT id FROM public.n WHERE ns = current_schema() \
         UNION SELECT id FROM public.m WHERE ns = current_schema()",
        "SELECT id FROM public.n WHERE EXISTS (SELECT 1 FROM public.m WHERE ns = current_schema()) \
         AND id = 1",
    ] {
        assert!(run(&core, &mut s, sql).starts_with("rows"), "{sql}");
    }
    // セッションを持たない入口は既定のセッションの値。
    let r = core
        .execute_sql(
            &ctx("alice"),
            "SELECT id FROM n WHERE ns = current_schema()",
        )
        .expect("session-less");
    assert_eq!(r.rows.len(), 1);
}

#[test]
fn join_conditions_accept_schema_functions() {
    let (core, _g) = world("sql4530-join", false);
    let mut s = session_for("alice");
    run(&core, &mut s, "SET search_path TO s0, public");
    let select = "SELECT a.id FROM public.n a";
    for (tail, want) in [
        (
            "JOIN public.m b ON a.id = b.id WHERE a.ns = current_schema()",
            vec![2],
        ),
        (
            "JOIN public.m b ON a.id = b.id AND b.ns = ANY (current_schemas(false))",
            vec![1, 2],
        ),
        (
            "JOIN public.m b ON a.id = b.id WHERE a.ns = (current_schemas(false))[2] \
             OR b.ns = current_schema()",
            vec![1, 2],
        ),
        (
            "LEFT JOIN public.m b ON a.id = b.id AND b.ns = current_schema() \
             WHERE a.ns = SOME (current_schemas(false))",
            vec![1, 2],
        ),
        (
            "RIGHT JOIN public.m b ON a.id = b.id WHERE a.ns = current_schema()",
            vec![2],
        ),
        (
            "FULL JOIN public.m b ON a.id = b.id WHERE a.ns >= current_schema()",
            vec![2],
        ),
    ] {
        let sql = format!("{select} {tail} ORDER BY a.id");
        assert_eq!(run(&core, &mut s, &sql), ids(&want), "{tail}");
    }
    // `ALL` は構文として受理しない。
    // tracked: #4530
    let sql = "SELECT a.id FROM public.n a JOIN public.m b ON a.id = b.id \
               WHERE a.ns = ALL (current_schemas(false))";
    let r = run(&core, &mut s, sql);
    assert!(r.starts_with("42601|"), "{sql}: {r}");
}

/// JOIN の条件の添字は数値リテラルだけを受理する。列名を含む式は、左辺の表へ押し下げて解決せず拒否する。
// tracked: #4530
// intentional: docs/design/system-catalog-tenant-boundary.md
#[test]
fn join_subscript_accepts_only_numeric_literals() {
    let (core, _g) = world("sql4530-join-subscript", false);
    let mut s = session_for("alice");
    for q in [
        "CREATE TABLE a (id BIGINT PRIMARY KEY, ns TEXT, i BIGINT)",
        "INSERT INTO a (id, ns, i) VALUES (1, 'public', 2)",
        "CREATE TABLE b (id BIGINT PRIMARY KEY, i BIGINT, k BIGINT)",
        "INSERT INTO b (id, i, k) VALUES (1, 1, 1)",
    ] {
        auto(&core, "alice", q);
    }
    let from = "SELECT a.id FROM public.a a JOIN public.b b ON a.id = b.id";
    let shape = "42601|unsupported SQL syntax: unsupported JOIN WHERE predicate shape";
    // 曖昧な列・左辺だけの列・右辺だけの列・定数式・数値リテラル以外の定数。
    for index in ["i", "id", "k", "1 + 0", "1::int", "'1'", "NULL"] {
        for tail in ["WHERE", "AND"] {
            let sql = format!("{from} {tail} a.ns = (current_schemas(false))[{index}]");
            assert_eq!(run(&core, &mut s, &sql), shape, "{sql}");
        }
    }
    // 修飾名は式の構文解析の段で閉じる。
    for index in ["a.i", "b.i"] {
        let sql = format!("{from} WHERE a.ns = (current_schemas(false))[{index}]");
        let r = run(&core, &mut s, &sql);
        assert!(r.starts_with("42601|"), "{sql}: {r}");
    }
    for (index, want) in [("1", ids(&[1])), ("9", ids(&[]))] {
        let sql = format!("{from} WHERE a.ns = (current_schemas(false))[{index}]");
        assert_eq!(run(&core, &mut s, &sql), want, "{sql}");
    }
}

/// CTE の本体と派生表の中の 2 関数はビュー本文の文法で閉じる。
// tracked: #4530
#[test]
fn cte_body_and_derived_table_stay_closed() {
    let (core, _g) = world("sql4530-inner", false);
    let mut s = session_for("alice");
    for sql in [
        "WITH c AS (SELECT id FROM n WHERE ns = current_schema()) SELECT id FROM c",
        "WITH c AS (SELECT current_schema() AS s FROM n) SELECT s FROM c",
        "SELECT id FROM (SELECT id FROM n WHERE ns = current_schema()) x",
        "SELECT s FROM (SELECT current_schema() AS s FROM n) x",
    ] {
        let r = run(&core, &mut s, sql);
        assert!(r.starts_with("42601|"), "{sql}: {r}");
    }
}

/// USAGE を持たない SCHEMA は FROM なしの形と同じく値から飛ばす（未 commit の剥奪も反映する）。
#[test]
fn schemas_without_usage_are_skipped() {
    use crate::sql4041_common::{member, owner, revoker, run_prep, step, step_ok, world, CASES};
    let (core, _g) = world("sql4530-usage", false);
    run_prep(&core, "alice", 0, CASES[0].prep);
    for q in [
        "CREATE TABLE pub (a TEXT)",
        "INSERT INTO pub (a) VALUES ('x') USING OPERATION_ID 'op-pub'",
        "GRANT SELECT ON pub TO rb",
    ] {
        crate::sql4041_common::run(&core, "alice", &mut owner(0), q);
    }
    let mut r = revoker(0);
    let mut m = member(0);
    let mut txn = core.new_session_transaction();
    step_ok(&core, "alice", &mut r, &mut txn, "BEGIN");
    step_ok(
        &core,
        "alice",
        &mut m,
        &mut txn,
        "SET search_path TO s, public",
    );
    let fromless = "SELECT current_schema()";
    let from =
        "SELECT current_schema() FROM public.pub UNION ALL SELECT current_schema() FROM public.pub";
    step_ok(
        &core,
        "alice",
        &mut r,
        &mut txn,
        "REVOKE USAGE ON SCHEMA s FROM rb",
    );
    let a = step(&core, "alice", &mut m, &mut txn, fromless);
    assert!(a.contains("public"), "{a}");
    let b = step(&core, "alice", &mut m, &mut txn, from);
    assert!(b.starts_with("rows"), "{b}");
    assert!(b.contains("Text(\"public\")"), "{b}");
    assert!(!b.contains("Text(\"s\")"), "{b}");
}

/// 明示 Tx の未 commit の SCHEMA・`search_path` に追随する（簡易・拡張クエリ）。
#[test]
fn transaction_sees_uncommitted_schema_and_path() {
    let (core, _g) = world("sql4530-txn", false);
    let sql = "SELECT current_schema() FROM public.n WHERE id = 1";
    let join = "SELECT a.id FROM public.n a JOIN public.m b ON a.id = b.id \
                WHERE b.ns = current_schema()";
    for extended in [false, true] {
        let mut s = session_for("alice");
        let mut t = core.new_session_transaction();
        let go = |s: &mut SessionState, t: &mut _, q: &str| {
            if extended {
                verdict(&wire_ext(&core, "alice", s, t, q))
            } else {
                verdict(&tx_as(&core, "alice", s, t, q))
            }
        };
        tx_ok(&core, &mut s, &mut t, "BEGIN");
        tx_ok(&core, &mut s, &mut t, "SET search_path TO fresh, public");
        assert_eq!(go(&mut s, &mut t, sql), cells(&[&text("public")]));
        tx_ok(&core, &mut s, &mut t, "SAVEPOINT a");
        tx_ok(&core, &mut s, &mut t, "CREATE SCHEMA fresh");
        assert_eq!(go(&mut s, &mut t, sql), cells(&[&text("fresh")]));
        assert_eq!(go(&mut s, &mut t, join), "rows []");
        tx_ok(&core, &mut s, &mut t, "ROLLBACK TO a");
        assert_eq!(go(&mut s, &mut t, sql), cells(&[&text("public")]));
        assert_eq!(go(&mut s, &mut t, join), ids(&[1]));
        tx_ok(&core, &mut s, &mut t, "ROLLBACK");
    }
}

/// 準備済み文は Parse 時点の値を持たず、Execute 時点の `search_path` に従う。Describe の列は Execute と一致する。
#[test]
fn prepared_statement_follows_the_current_path() {
    let (core, _g) = world("sql4530-prepared", false);
    let sql = "SELECT current_schema(), current_schemas(false) FROM public.n WHERE id = 1";
    let mut s = session_for("alice");
    let mut other = session_for("alice");
    let prepared = core.parse_sql_prepared(sql).expect("parse");
    let described = core
        .describe_prepared_in_session(&s, &prepared)
        .expect("describe")
        .expect("columns");
    for path in ["public", "s0, public", "public"] {
        for session in [&mut s, &mut other] {
            run(&core, session, &format!("SET search_path TO {path}"));
            let parsed = core.bind_prepared(&prepared, &[]).expect("bind");
            let outcome = core
                .execute_parsed_in_session(&ctx("alice"), session, &parsed)
                .expect("execute");
            let first = path.split(',').next().unwrap_or_default();
            assert!(verdict(&Ok(outcome.clone())).starts_with(&format!("rows [[Text({first:?})")));
            let SqlOutcome::Query(q) = outcome else {
                panic!("query")
            };
            assert_eq!(q.columns, described, "{path}");
        }
        run(&core, &mut other, "SET search_path TO s0");
    }
}

/// 開かない文脈は固定文言で閉じ、何も作らず、行も変えない。定義の文脈は意図した拒否で、
/// FROM のある文の裸の形は未対応。
// tracked: #4530
// intentional: docs/design/schema-tenant-namespace.md
#[test]
fn definition_and_write_contexts_stay_closed() {
    let (core, _g) = world("sql4530-closed", false);
    let mut s = session_for("alice");
    for sql in [
        "CREATE VIEW v AS SELECT current_schema() AS s FROM n",
        "CREATE VIEW v AS SELECT id FROM n WHERE ns = current_schema()",
        "CREATE VIEW v AS SELECT id FROM n WHERE ns = ANY (current_schemas(false))",
        "CREATE VIEW v AS SELECT id FROM n WHERE EXISTS (SELECT 1 FROM m WHERE ns = current_schema())",
        "CREATE VIEW v AS SELECT id FROM n WHERE ns = pg_catalog.current_schema()",
        "CREATE MATERIALIZED VIEW v AS SELECT id, current_schema() AS s FROM n",
        "SELECT x FROM generate_series(1, 2) AS g(x) WHERE current_schema() = 'public'",
        "WITH RECURSIVE r(k) AS (SELECT id FROM n WHERE ns = current_schema() \
         UNION ALL SELECT k + 1 FROM r WHERE k < 2) SELECT k FROM r",
        "EXPLAIN WITH RECURSIVE r(k) AS (SELECT id FROM n WHERE ns = current_schema() \
         UNION ALL SELECT k + 1 FROM r WHERE k < 2) SELECT k FROM r",
    ] {
        assert_eq!(run(&core, &mut s, sql), FIXED, "{sql}");
    }
    // 定義ごとの構文・束縛の検査で閉じる形。
    for (sql, want) in [
        (
            "INSERT INTO n (id, ns) VALUES (9, current_schema())",
            "42601|unsupported SQL syntax: only built-in functions are allowed in a constant expression",
        ),
        (
            "CREATE TABLE v (id BIGINT PRIMARY KEY, n TEXT DEFAULT current_schema())",
            "42601|unsupported SQL syntax: only built-in functions are allowed in a constant expression",
        ),
        (
            "CREATE TABLE v (id BIGINT PRIMARY KEY, n TEXT CHECK (n = current_schema()))",
            "42601|unsupported SQL syntax: CHECK constraint predicate must not call non-builtin function current_schema()",
        ),
        (
            "CREATE TABLE v (id BIGINT PRIMARY KEY, n TEXT, g TEXT GENERATED ALWAYS AS (current_schema()) STORED)",
            "42P17|user-defined functions in generated column expressions are not supported",
        ),
        (
            "CREATE INDEX i ON n ((ns || current_schema()))",
            "0A000|feature not supported: user-defined functions in index expressions are not supported",
        ),
        (
            "CREATE INDEX i ON n (id) WHERE ns = current_schema()",
            "0A000|feature not supported: user-defined functions in index predicates are not supported",
        ),
        ("CREATE POLICY p ON n USING (ns = current_schema())", FIXED),
        (
            "ALTER TABLE n ALTER COLUMN ns TYPE TEXT USING current_schema()",
            "42601|unsupported SQL syntax: only built-in functions are allowed in a USING expression",
        ),
        (
            "CREATE FUNCTION f(a text) RETURNS text AS current_schema()",
            "42883|undefined function: function current_schema does not exist",
        ),
    ] {
        assert_eq!(run(&core, &mut s, sql), want, "{sql}");
    }
    assert!(run(&core, &mut s, "SELECT id FROM v LIMIT 1").starts_with("42P01|"));
    // FROM のある文の裸の形は列参照のまま。
    let r = run(&core, &mut s, "SELECT current_schema FROM n");
    assert!(r.starts_with("42703|"), "{r}");
    assert_eq!(
        read(&core, "alice", "SELECT id FROM n ORDER BY id"),
        ids(&[1, 2, 3, 4])
    );
}

/// `COPY ... TO` の結果の行。拒否は `wire_code|文言`。
fn copy_rows<'a>(
    core: &'a EngineCore,
    s: &SessionState,
    t: Option<&mut engine::sql::transaction::SessionTransaction<'a>>,
    query: &str,
) -> String {
    let sql = format!("COPY ({query}) TO STDOUT");
    let plan = match t {
        Some(t) => core.begin_copy_in_txn(&ctx("alice"), s, t, &sql),
        None => core.begin_copy(&ctx("alice"), s, &sql),
    };
    match plan {
        Ok(CopyPlan::To(_, result, _)) => {
            format!(
                "rows {:?}",
                result.rows.iter().map(|r| &r.cells).collect::<Vec<_>>()
            )
        }
        Ok(CopyPlan::From(_)) => "from".to_string(),
        Err(e) => format!("{}|{e}", e.wire_code()),
    }
}

/// `COPY ... TO` の問い合わせはリテラルで書いた形と同じ行を返し、同じ Tx の未 commit の SCHEMA に追随する。
#[test]
fn copy_to_query_matches_the_literal_form() {
    let (core, _g) = world("sql4530-copy", false);
    let mut s = session_for("alice");
    run(&core, &mut s, "SET search_path TO s0, public");
    for (got, want) in [
        (
            "SELECT current_schema() FROM public.n WHERE id = 1",
            "SELECT ns FROM public.n WHERE id = 2",
        ),
        (
            "SELECT id FROM public.n WHERE ns = current_schema()",
            "SELECT id FROM public.n WHERE ns = 's0'",
        ),
        (
            "SELECT count(*) FROM public.n WHERE ns = current_schema()",
            "SELECT count(*) FROM public.n WHERE ns = 's0'",
        ),
        (
            "SELECT id FROM public.n WHERE ns = ANY (current_schemas(false))",
            "SELECT id FROM public.n WHERE ns = 's0' OR ns = 'public'",
        ),
    ] {
        let expected = copy_rows(&core, &s, None, want);
        assert!(expected.starts_with("rows [["), "{want}: {expected}");
        assert_eq!(copy_rows(&core, &s, None, got), expected, "{got}");
        let mut t = core.new_session_transaction();
        tx_ok(&core, &mut s, &mut t, "BEGIN");
        assert_eq!(copy_rows(&core, &s, Some(&mut t), got), expected, "{got}");
        tx_ok(&core, &mut s, &mut t, "ROLLBACK");
    }
    let q = "SELECT current_schema() FROM public.n WHERE id = 1";
    let mut t = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut t, "BEGIN");
    tx_ok(&core, &mut s, &mut t, "SET search_path TO fresh, public");
    tx_ok(&core, &mut s, &mut t, "CREATE SCHEMA fresh");
    assert_eq!(
        copy_rows(&core, &s, Some(&mut t), q),
        cells(&[&text("fresh")])
    );
    tx_ok(&core, &mut s, &mut t, "ROLLBACK");
}

/// 一時表の `COPY ... TO` も SCHEMA は永続側で解決する（先頭が利用者の SCHEMA でも抜け落ちない）。
#[test]
fn copy_from_a_temp_table_resolves_schemas_on_the_permanent_side() {
    let (core, _g) = world("sql4530-copy-temp", false);
    let mut s = session_for("alice");
    run(&core, &mut s, "SET search_path TO s0, public");
    run(
        &core,
        &mut s,
        "CREATE TEMP TABLE tmp (id BIGINT PRIMARY KEY, ns TEXT)",
    );
    run(&core, &mut s, "INSERT INTO tmp (id, ns) VALUES (1, 's0')");
    let q = "SELECT current_schema() FROM tmp WHERE ns = current_schema()";
    let want = cells(&[&text("s0")]);
    assert_eq!(copy_rows(&core, &s, None, q), want);
    let mut t = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut t, "BEGIN");
    assert_eq!(copy_rows(&core, &s, Some(&mut t), q), want);
    tx_ok(&core, &mut s, &mut t, "ROLLBACK");
    let sql = format!("EXPLAIN (FORMAT JSON) {q}");
    assert!(run(&core, &mut s, &sql).starts_with("Explain"), "{sql}");
    let mut t = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut t, "BEGIN");
    let r = verdict(&tx_as(&core, "alice", &mut s, &mut t, &sql));
    assert!(r.starts_with("Explain"), "{r}");
    tx_ok(&core, &mut s, &mut t, "ROLLBACK");
}

/// 簡易・拡張の両入口で同じ文を流し、表示を返す（明示 Tx の中）。
fn both_entries(core: &EngineCore, s: &mut SessionState, sql: &str) -> [String; 2] {
    [false, true].map(|extended| {
        let mut t = core.new_session_transaction();
        tx_ok(core, s, &mut t, "BEGIN");
        let r = if extended {
            verdict(&wire_ext(core, "alice", s, &mut t, sql))
        } else {
            verdict(&tx_as(core, "alice", s, &mut t, sql))
        };
        tx_ok(core, s, &mut t, "ROLLBACK");
        r
    })
}

/// `EXPLAIN` の計画の行。
fn plan_lines(core: &EngineCore, s: &mut SessionState, sql: &str) -> Vec<String> {
    match core
        .execute_sql_in_session(&ctx("alice"), s, sql)
        .unwrap_or_else(|e| panic!("{sql}: {e}"))
    {
        SqlOutcome::Explain(q) => q.rows.iter().map(|r| format!("{:?}", r.cells)).collect(),
        other => panic!("{sql}: {other:?}"),
    }
}

/// `EXPLAIN` の対象の `SELECT` は、リテラルで書いた形と同じ計画になる。
#[test]
fn explain_accepts_schema_functions() {
    let (core, _g) = world("sql4530-explain", false);
    let mut s = session_for("alice");
    run(&core, &mut s, "SET search_path TO s0, public");
    let got = "SELECT current_schema() FROM public.n WHERE ns = current_schema()";
    let want = "SELECT ns FROM public.n WHERE ns = 's0'";
    for head in ["EXPLAIN", "EXPLAIN (FORMAT JSON)"] {
        assert_eq!(
            plan_lines(&core, &mut s, &format!("{head} {got}")),
            plan_lines(&core, &mut s, &format!("{head} {want}")),
            "{head}"
        );
    }
    let verbose = plan_lines(&core, &mut s, &format!("EXPLAIN (VERBOSE) {got}"));
    assert!(
        verbose.iter().any(|l| l.contains("output: current_schema")),
        "{verbose:?}"
    );
    let analyzed = plan_lines(&core, &mut s, &format!("EXPLAIN ANALYZE {got}"));
    assert!(
        analyzed.iter().any(|l| l.contains("actual_rows: 1")),
        "{analyzed:?}"
    );
    for sql in [
        format!("EXPLAIN {got}"),
        format!("EXPLAIN (FORMAT JSON) {got}"),
        format!("EXPLAIN (VERBOSE) {got}"),
        format!("EXPLAIN ANALYZE {got}"),
    ] {
        for r in both_entries(&core, &mut s, &sql) {
            assert!(r.starts_with("Explain"), "{sql}: {r}");
        }
    }
}

/// `EXPLAIN` の対象が `USING PLAN` の検索でも、LLM の呼び出し回数はリテラルの形と同じ。
#[test]
fn explain_using_plan_does_not_add_llm_calls() {
    use crate::sql3743_common as plan;
    let w = plan::world("sql4530-explain-plan");
    let mut s = plan::operator("alice");
    plan::auto(&w, "alice", &mut s, plan::CREATE);
    plan::auto(
        &w,
        "alice",
        &mut s,
        "INSERT INTO files (path, body) VALUES ('public', 'alpha') USING OPERATION_ID 'a'",
    );
    let mut ask = |sql: &str| {
        let before = w.prompt_count();
        let r = verdict(
            &w.core
                .execute_sql_in_session(&plan::ctx("alice"), &mut s, sql),
        );
        (r, w.prompt_count() - before)
    };
    let tail = "USING PLAN('find alpha') LIMIT 10";
    let want = ask(&format!(
        "EXPLAIN SELECT path FROM files WHERE path = 'public' {tail}"
    ));
    let got = ask(&format!(
        "EXPLAIN SELECT path FROM files WHERE path = current_schema() {tail}"
    ));
    assert!(want.0.starts_with("Explain"), "{}", want.0);
    assert_eq!(got, want);
}

fn fetched(r: &Result<SqlOutcome, engine::sql::allowlist::SqlSurfaceError>) -> String {
    match r {
        Ok(SqlOutcome::Fetch(q)) => format!(
            "rows {:?}",
            q.rows.iter().map(|r| &r.cells).collect::<Vec<_>>()
        ),
        other => verdict(other),
    }
}

/// `DECLARE ... CURSOR` は宣言時の値で行を確定する（通常・`WITH HOLD`、簡易・拡張、未 commit の SCHEMA）。
#[test]
fn declare_cursor_uses_the_value_at_declaration() {
    let (core, _g) = world("sql4530-cursor", false);
    let mut s = session_for("alice");
    let query = "SELECT current_schema() FROM public.n WHERE id = 1";
    for (hold, extended) in [
        ("", false),
        ("", true),
        ("WITH HOLD ", false),
        ("WITH HOLD ", true),
    ] {
        let mut t = core.new_session_transaction();
        tx_ok(&core, &mut s, &mut t, "BEGIN");
        tx_ok(&core, &mut s, &mut t, "SET search_path TO s0, public");
        let declare = format!("DECLARE cu CURSOR {hold}FOR {query}");
        let r = if extended {
            verdict(&wire_ext(&core, "alice", &mut s, &mut t, &declare))
        } else {
            verdict(&tx_as(&core, "alice", &mut s, &mut t, &declare))
        };
        assert!(r.starts_with("DeclareCursor"), "{declare}: {r}");
        tx_ok(&core, &mut s, &mut t, "SET search_path TO public");
        assert_eq!(
            fetched(&tx_as(&core, "alice", &mut s, &mut t, "FETCH ALL FROM cu")),
            cells(&[&text("s0")]),
            "{declare}"
        );
        tx_ok(&core, &mut s, &mut t, "ROLLBACK");
    }
}

/// `INSERT ... SELECT` は内側の値を書き込む。台帳の再送は従来どおり。
#[test]
fn insert_select_writes_the_resolved_value() {
    let (core, _g) = world("sql4530-insert", false);
    let mut s = session_for("alice");
    run(&core, &mut s, "SET search_path TO s0, public");
    auto(
        &core,
        "alice",
        "CREATE TABLE d (id BIGINT PRIMARY KEY, ns TEXT)",
    );
    let sql = "INSERT INTO d (id, ns) SELECT id, current_schema() FROM public.n \
               WHERE ns = ANY (current_schemas(false)) USING OPERATION_ID 'sql4530-a'";
    let r = run(&core, &mut s, sql);
    assert!(r.starts_with("Insert"), "{r}");
    assert_eq!(
        run(&core, &mut s, "SELECT ns FROM public.d ORDER BY id"),
        cells(&[&text("s0"), &text("s0")])
    );
    // 同じ文の再送は `23505`、同じ ID の別の文は `22023`。
    assert!(run(&core, &mut s, sql).starts_with("23505|"));
    let other = sql.replace("current_schema() FROM", "ns FROM");
    assert!(run(&core, &mut s, &other).starts_with("22023|"));
    for r in both_entries(&core, &mut s, &format!("EXPLAIN {sql}")) {
        assert!(r.starts_with("Explain"), "{r}");
    }
    // `EXPLAIN ANALYZE` は実際に書き込むため、別の台帳 ID と行で確かめる。
    let analyzed = "INSERT INTO d (id, ns) SELECT id + 20, current_schema() FROM public.n \
                    WHERE ns = ANY (current_schemas(false)) USING OPERATION_ID 'sql4530-c'";
    let r = run(&core, &mut s, &format!("EXPLAIN ANALYZE {analyzed}"));
    assert!(r.starts_with("Explain"), "{r}");
    assert_eq!(
        run(
            &core,
            &mut s,
            "SELECT ns FROM public.d WHERE id > 20 ORDER BY id"
        ),
        cells(&[&text("s0"), &text("s0")])
    );
    for (n, extended) in [false, true].into_iter().enumerate() {
        let mut t = core.new_session_transaction();
        tx_ok(&core, &mut s, &mut t, "BEGIN");
        tx_ok(&core, &mut s, &mut t, "SET search_path TO fresh, public");
        tx_ok(&core, &mut s, &mut t, "CREATE SCHEMA fresh");
        let q = format!(
            "INSERT INTO public.d (id, ns) SELECT id + 10, current_schema() FROM public.n \
             WHERE id = 1 USING OPERATION_ID 'sql4530-b{n}'"
        );
        let r = if extended {
            verdict(&wire_ext(&core, "alice", &mut s, &mut t, &q))
        } else {
            verdict(&tx_as(&core, "alice", &mut s, &mut t, &q))
        };
        assert!(r.starts_with("Insert"), "{r}");
        assert_eq!(
            verdict(&tx_as(
                &core,
                "alice",
                &mut s,
                &mut t,
                "SELECT ns FROM public.d WHERE id = 11"
            )),
            cells(&[&text("fresh")])
        );
        tx_ok(&core, &mut s, &mut t, "ROLLBACK");
    }
}

/// CTAS は内側の値を保存し、失敗した文は表を残さない。配列の列は CTAS の既存の契約で拒否する。
// intentional: docs/design/system-catalog-tenant-boundary.md
#[test]
fn ctas_stores_the_resolved_value() {
    let (core, _g) = world("sql4530-ctas", false);
    let mut s = session_for("alice");
    run(&core, &mut s, "SET search_path TO s0, public");
    let r = run(
        &core,
        &mut s,
        "CREATE TABLE public.d AS SELECT id, current_schema() AS s FROM public.n \
         WHERE ns = current_schema()",
    );
    assert!(r.starts_with("CreateTableAs"), "{r}");
    assert_eq!(
        run(&core, &mut s, "SELECT s FROM public.d"),
        cells(&[&text("s0")])
    );
    let r = run(
        &core,
        &mut s,
        "CREATE TABLE public.e AS SELECT current_schema() AS s FROM public.n WITH NO DATA",
    );
    assert!(r.starts_with("CreateTableAs"), "{r}");
    assert_eq!(run(&core, &mut s, "SELECT s FROM public.e"), "rows []");
    let r = run(
        &core,
        &mut s,
        "CREATE TABLE public.f AS SELECT current_schemas(false) AS s FROM public.n",
    );
    assert!(r.starts_with("0A000|"), "{r}");
    assert!(run(&core, &mut s, "SELECT s FROM public.f").starts_with("42P01|"));
    // データだけを変えた Tx でも受理する。
    let mut t = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut t, "BEGIN");
    tx_ok(
        &core,
        &mut s,
        &mut t,
        "CREATE TABLE public.g AS SELECT current_schema() AS s FROM public.n WHERE id = 1",
    );
    assert_eq!(
        verdict(&tx_as(
            &core,
            "alice",
            &mut s,
            &mut t,
            "SELECT s FROM public.g"
        )),
        cells(&[&text("s0")])
    );
    tx_ok(&core, &mut s, &mut t, "ROLLBACK");
}

/// 値が左に書かれた JOIN の条件は、列が左の形と同じ行になる。
#[test]
fn join_conditions_accept_the_reversed_order() {
    let (core, _g) = world("sql4530-join-rev", false);
    let mut s = session_for("alice");
    run(&core, &mut s, "SET search_path TO s0, public");
    let value = ["current_schema()", "(current_schemas(false))[2]"];
    for kind in ["JOIN", "LEFT JOIN", "RIGHT JOIN", "FULL JOIN"] {
        for v in value {
            for (op, mirrored) in [
                ("=", "="),
                ("<", ">"),
                ("<=", ">="),
                (">", "<"),
                (">=", "<="),
            ] {
                for tail in ["WHERE", "AND"] {
                    let head = format!(
                        "SELECT a.id FROM public.n a {kind} public.m b ON a.id = b.id {tail}"
                    );
                    let got = run(
                        &core,
                        &mut s,
                        &format!("{head} {v} {op} a.ns ORDER BY a.id"),
                    );
                    let want = run(
                        &core,
                        &mut s,
                        &format!("{head} a.ns {mirrored} {v} ORDER BY a.id"),
                    );
                    assert!(want.starts_with("rows"), "{head} {v}: {want}");
                    assert_eq!(got, want, "{head} {v} {op}");
                }
            }
        }
    }
    let grouped = "SELECT a.id FROM public.n a JOIN public.m b ON a.id = b.id \
                   WHERE ((current_schemas(false))[2] = a.ns OR current_schema() = b.ns) \
                   AND a.id = b.id ORDER BY a.id";
    assert_eq!(run(&core, &mut s, grouped), ids(&[1, 2]));
    let head = "SELECT a.id FROM public.n a JOIN public.m b ON a.id = b.id WHERE";
    for tail in [
        "current_schema() = 'public'",
        "current_schema() = true",
        "current_schema() = current_schema()",
        "current_schema() <> a.ns",
        "(current_schemas(false))[b.id] = a.ns",
        "(current_schemas(false)) = a.ns",
    ] {
        let r = run(&core, &mut s, &format!("{head} {tail}"));
        assert!(r.starts_with("42601|"), "{tail}: {r}");
    }
    let leaves = vec!["current_schema() = a.ns"; 1000].join(" AND ");
    let r = run(&core, &mut s, &format!("{head} {leaves}"));
    assert!(r.starts_with("54000|"), "{r}");
}

/// 採番項目の式の中の 2 関数は、採番を 1 回だけ進めて値を返す。失敗した文は採番を進めない。
#[test]
fn sequence_items_accept_schema_functions() {
    let (core, _g) = world("sql4530-seqitem", false);
    let mut s = session_for("alice");
    run(&core, &mut s, "SET search_path TO s0, public");
    run(&core, &mut s, "CREATE SEQUENCE public.sq");
    assert_eq!(
        run(
            &core,
            &mut s,
            "SELECT nextval('sq') || current_schema() FROM public.n WHERE id = 1"
        ),
        cells(&[&text("1s0")])
    );
    let r = run(
        &core,
        &mut s,
        "SELECT CASE WHEN ns = current_schema() THEN nextval('sq') ELSE 0 END FROM public.n \
         ORDER BY id",
    );
    assert_eq!(r.matches("SignedInteger(2)").count(), 1, "{r}");
    let r = run(
        &core,
        &mut s,
        "SELECT nextval('sq') || current_schema(), nosuch FROM public.n",
    );
    assert!(r.starts_with("42703|"), "{r}");
    assert_eq!(
        run(&core, &mut s, "SELECT nextval('sq')"),
        "rows [[SignedInteger(3)]]"
    );
    for r in both_entries(
        &core,
        &mut s,
        "SELECT nextval('sq') || current_schema() FROM public.n WHERE id = 1",
    ) {
        assert!(r.starts_with("rows [[Text(") && r.contains("s0"), "{r}");
    }
}

/// 採番項目の中でも `current_schemas` の引数は定数だけ。列参照は行の値へ置き換わる前に拒否し、採番は進まない。
// intentional: docs/design/system-catalog-tenant-boundary.md
#[test]
fn sequence_items_reject_column_arguments() {
    let (core, _g) = keyword_probes();
    let mut s = session_for("alice");
    run(&core, &mut s, "CREATE SEQUENCE public.sq");
    auto(
        &core,
        "alice",
        "CREATE TABLE e (id BIGINT PRIMARY KEY, t BOOLEAN)",
    );
    for sql in [
        "SELECT nextval('sq') || (current_schemas(t))[1] FROM public.k",
        "SELECT nextval('sq') || (current_schemas(f))[1] FROM public.k",
        "SELECT nextval('sq') || (current_schemas(t::boolean))[1] FROM public.k",
        "SELECT nextval('sq') || (current_schemas(CAST(ns AS boolean)))[1] FROM public.k",
        "SELECT nextval('sq'), current_schemas(t) FROM public.k",
        "SELECT currval('sq') || (current_schemas(t))[1] FROM public.k",
        "SELECT nextval('sq') || (current_schemas(t))[1] FROM public.e",
    ] {
        let [simple, extended] = both_entries(&core, &mut s, sql);
        for r in [run(&core, &mut s, sql), simple, extended] {
            assert_eq!(r, FIXED, "{sql}");
        }
    }
    assert_eq!(
        run(
            &core,
            &mut s,
            "SELECT nextval('sq') || (current_schemas(false))[1] FROM public.k"
        ),
        cells(&[&text("1public")])
    );
}

/// 引数の個数の違反は、第 1 引数が列参照でも `42883`（束縛器の検査）で拒否し、採番は進まない。
// intentional: docs/design/system-catalog-tenant-boundary.md
#[test]
fn sequence_items_reject_extra_arguments_as_undefined_function() {
    let (core, _g) = keyword_probes();
    let mut s = session_for("alice");
    run(&core, &mut s, "CREATE SEQUENCE public.sq");
    for sql in [
        "SELECT nextval('sq') || (current_schemas(t, 1))[1] FROM public.k",
        "SELECT nextval('sq') || (current_schemas(t, f))[1] FROM public.k",
        "SELECT nextval('sq'), current_schemas(t, 1) FROM public.k",
        "SELECT nextval('sq') || (current_schemas(t, 1))[1] FROM public.k WHERE id < 0",
    ] {
        let [simple, extended] = both_entries(&core, &mut s, sql);
        for r in [run(&core, &mut s, sql), simple, extended] {
            assert!(r.starts_with("42883|"), "{sql}: {r}");
        }
    }
    assert_eq!(
        run(&core, &mut s, "SELECT nextval('sq')"),
        "rows [[SignedInteger(1)]]"
    );
}

/// 外側の条件・射影に書いた形は、CTE・ビュー読み・ルーチン本体の中でも受理する。
#[test]
fn ctes_views_and_routine_bodies() {
    let (core, _g) = world("sql4530-outer", false);
    let mut s = session_for("alice");
    run(&core, &mut s, "CREATE VIEW vw AS SELECT id, ns FROM n");
    for sql in [
        "SELECT id FROM vw WHERE ns = ANY (current_schemas(false))",
        "WITH c AS (SELECT id, ns FROM n) SELECT id FROM c WHERE ns = current_schema()",
    ] {
        assert_eq!(run(&core, &mut s, sql), ids(&[1]), "{sql}");
    }
    let r = run(
        &core,
        &mut s,
        "CREATE FUNCTION f() RETURNS bigint AS $$ DECLARE k bigint; BEGIN \
         SELECT count(*) INTO k FROM n WHERE ns = current_schema(); RETURN k; END $$ \
         LANGUAGE plpgsql",
    );
    assert!(r.starts_with("CreateFunction"), "{r}");
    let r = run(&core, &mut s, "SELECT f()");
    assert!(r.starts_with("rows [[") && r.contains('1'), "{r}");
}

/// 一時表の文も SCHEMA は永続側で判定する。採番は束縛のやり直しで二重に進まない。
#[test]
fn temp_tables_and_sequences() {
    let (core, _g) = world("sql4530-temp", false);
    let mut s = session_for("alice");
    run(&core, &mut s, "SET search_path TO s0, public");
    run(
        &core,
        &mut s,
        "CREATE TEMP TABLE tmp (id BIGINT PRIMARY KEY, ns TEXT)",
    );
    run(&core, &mut s, "INSERT INTO tmp (id, ns) VALUES (1, 's0')");
    let q = "SELECT current_schema() FROM tmp WHERE ns = current_schema()";
    assert_eq!(run(&core, &mut s, q), cells(&[&text("s0")]));
    let mut t = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut t, "BEGIN");
    assert_eq!(
        verdict(&tx_as(&core, "alice", &mut s, &mut t, q)),
        cells(&[&text("s0")])
    );
    tx_ok(&core, &mut s, &mut t, "ROLLBACK");

    run(&core, &mut s, "CREATE SEQUENCE public.sq");
    let r = run(
        &core,
        &mut s,
        "SELECT nextval('sq'), current_schema() FROM public.n WHERE id = 1",
    );
    assert!(
        r.starts_with("rows [[SignedInteger(1), Text(\"s0\")]]"),
        "{r}"
    );
    let r = run(&core, &mut s, "SELECT nextval('sq')");
    assert!(r.starts_with("rows [[SignedInteger(2)]]"), "{r}");
    // `WITH TIES` は走査を読み直す。どの読み取りでも値が引け、採番は返る行の分だけ進む。
    let r = run(
        &core,
        &mut s,
        "SELECT nextval('sq'), current_schema() FROM public.n WHERE ns = current_schema() \
         ORDER BY ns FETCH FIRST 1 ROWS WITH TIES",
    );
    assert!(
        r.starts_with("rows [[SignedInteger(3), Text(\"s0\")]]"),
        "{r}"
    );
}

/// 同名の SCHEMA・表が他テナントにあってもなくても、応答は一致する。内部キーは出ない。
#[test]
fn answers_do_not_depend_on_other_tenants() {
    let probes = [
        "SET search_path TO s, bobonly, s0, public",
        "SELECT current_schema(), current_schemas(true) FROM public.n WHERE id = 1",
        "SELECT id FROM public.n WHERE ns = ANY (current_schemas(false)) ORDER BY id",
        "SELECT a.id FROM public.n a JOIN public.m b ON a.id = b.id WHERE a.ns = current_schema()",
        "SELECT current_schema() FROM s.t",
        "SELECT current_schema() FROM nosuch.t",
        "EXPLAIN SELECT current_schema() FROM public.n WHERE ns = current_schema()",
        "SELECT a.id FROM public.n a JOIN public.m b ON a.id = b.id WHERE current_schema() = a.ns",
        "CREATE TABLE public.cp (id BIGINT PRIMARY KEY, ns TEXT)",
        "INSERT INTO public.cp (id, ns) SELECT id, current_schema() FROM public.n \
         USING OPERATION_ID 'sql4530-ten'",
        "SELECT ns FROM public.cp ORDER BY id",
        "CREATE TABLE public.ct AS SELECT id, current_schema() AS s FROM public.n",
        "SELECT s FROM public.ct ORDER BY id",
        "CREATE SEQUENCE public.sq",
        "SELECT nextval('sq') || current_schema() FROM public.n WHERE id = 1",
        "SELECT a.id, current_schema(), current_schemas(true) FROM public.n a \
         JOIN public.m b ON a.id = b.id ORDER BY a.id",
    ];
    let mut answers = Vec::new();
    for with_others in [true, false] {
        let (core, _g) = world(&format!("sql4530-ten-{with_others}"), with_others);
        let mut s = session_for("alice");
        let mut out: Vec<String> = probes.iter().map(|q| run(&core, &mut s, q)).collect();
        out.push(copy_rows(
            &core,
            &s,
            None,
            "SELECT current_schemas(true) FROM public.n WHERE id = 1",
        ));
        answers.push(out);
    }
    assert_eq!(answers[0], answers[1]);
    for a in &answers[0] {
        for needle in ["#", "bob", "carol"] {
            assert!(!a.contains(needle), "{needle} leaked: {a}");
        }
    }
    // 他テナントの画面では自分の SCHEMA だけが値になる。
    let (core, _g) = world("sql4530-ten-bob", true);
    let mut s = session_for("bob");
    let _ = core.execute_sql_in_session(
        &ctx("bob"),
        &mut s,
        "SET search_path TO s0, bobonly, public",
    );
    let r = verdict(&core.execute_sql_in_session(
        &ctx("bob"),
        &mut s,
        "SELECT current_schema() FROM public.t WHERE id = 7",
    ));
    assert_eq!(r, cells(&[&text("bobonly")]));
}

/// 距離順の検索でも、選択リストと `WHERE` の値はリテラルで書いた形と一致する。
#[test]
fn vector_search_accepts_schema_functions() {
    let (core, _g) = world("sql4530-search", false);
    let mut s = session_for("alice");
    for q in [
        "CREATE TABLE d (id BIGINT PRIMARY KEY, ns TEXT, embedding VECTOR(3))",
        "INSERT INTO d (id, ns, embedding) VALUES (1, 's0', '[1,0,0]'), \
         (2, 'public', '[0,1,0]'), (3, 's0', '[0,0,1]')",
    ] {
        auto(&core, "alice", q);
    }
    run(&core, &mut s, "SET search_path TO s0, public");
    let tail = "ORDER BY embedding <=> '[1,0,0]' LIMIT 3";
    let got = run(
        &core,
        &mut s,
        &format!("SELECT id, current_schema() FROM public.d WHERE ns = current_schema() {tail}"),
    );
    let want = run(
        &core,
        &mut s,
        &format!("SELECT id, ns FROM public.d WHERE ns = 's0' {tail}"),
    );
    assert!(want.starts_with("rows [["), "{want}");
    assert_eq!(got, want);
}

/// `USING PLAN`（値を先に解決する分岐）も、行と LLM の呼び出し回数がリテラルで書いた形と一致する。
#[test]
fn using_plan_accepts_schema_functions() {
    use crate::sql3743_common as plan;
    let w = plan::world("sql4530-using-plan");
    let mut s = plan::operator("alice");
    plan::auto(&w, "alice", &mut s, plan::CREATE);
    for (path, op) in [("public", "a"), ("other", "b")] {
        let sql = format!(
            "INSERT INTO files (path, body) VALUES ('{path}', 'alpha') USING OPERATION_ID '{op}'"
        );
        plan::auto(&w, "alice", &mut s, &sql);
    }
    let mut ask = |sql: &str| {
        let before = w.prompt_count();
        let r = verdict(
            &w.core
                .execute_sql_in_session(&plan::ctx("alice"), &mut s, sql),
        );
        (r, w.prompt_count() - before)
    };
    let tail = "USING PLAN('find alpha') LIMIT 10";
    let want = ask(&format!(
        "SELECT path FROM files WHERE path = 'public' {tail}"
    ));
    let got = ask(&format!(
        "SELECT path FROM files WHERE path = current_schema() {tail}"
    ));
    assert!(
        want.0.starts_with("rows [[") && want.1 > 0,
        "{}: {}",
        want.0,
        want.1
    );
    assert_eq!(got, want);
    let selected = ask(&format!(
        "SELECT current_schema() FROM files WHERE path = current_schema() {tail}"
    ));
    assert_eq!(selected, (cells(&[&text("public")]), want.1));
}

/// 列・引用付き語・キーワードの取り違えを調べる文。表 `k` は引数の名前と同じ列を持ち、`k0` は持たない。
fn keyword_probes() -> (EngineCore, crate::temp_db::CleanupGuard) {
    let (core, g) = world("sql4530-keyword", false);
    for q in [
        "CREATE TABLE k (id BIGINT PRIMARY KEY, ns TEXT, t BOOLEAN, f BOOLEAN, \
         \"true\" BOOLEAN, \"false\" BOOLEAN, \"null\" BOOLEAN)",
        "INSERT INTO k (id, ns, t, f, \"true\", \"false\", \"null\") \
         VALUES (1, 'public', false, true, false, true, true)",
        "CREATE TABLE k0 (id BIGINT PRIMARY KEY, ns TEXT)",
        "INSERT INTO k0 (id, ns) VALUES (1, 'public')",
    ] {
        auto(&core, "alice", q);
    }
    (core, g)
}

/// `current_schemas` の引数は真偽の定数だけ。列名（引用付きの真偽語・`NULL` を含む）を定数として読まない。
// tracked: #4530
// intentional: docs/design/system-catalog-tenant-boundary.md
#[test]
fn column_names_are_not_read_as_boolean_constants() {
    let (core, _g) = keyword_probes();
    let mut s = session_for("alice");
    let mut wrong = Vec::new();
    for arg in [
        "t",
        "f",
        "\"t\"",
        "\"f\"",
        "\"true\"",
        "\"false\"",
        "\"null\"",
        "(\"true\")",
        "((t))",
        "nosuch",
        "t::boolean",
        "CAST(f AS boolean)",
    ] {
        for table in ["k", "k0"] {
            // 引用付きの語は構文段で閉じる。裸の名前は束縛で、JOIN の葉は構文の形で閉じる。
            let quoted_keyword = ["true", "false", "null"]
                .iter()
                .any(|w| arg.contains(&format!("\"{w}\"")));
            let (scan, join, fromless) = if quoted_keyword {
                ("0A000", "0A000", "0A000")
            } else {
                ("0A000", "42601", "42703")
            };
            for (sql, want) in [
                (
                    format!("SELECT current_schemas({arg}) FROM public.{table}"),
                    scan,
                ),
                (
                    format!(
                        "SELECT id FROM public.{table} WHERE ns = ANY (current_schemas({arg}))"
                    ),
                    scan,
                ),
                (
                    format!(
                        "SELECT id FROM public.{table} t WHERE ns = (current_schemas({arg}))[1]"
                    ),
                    scan,
                ),
                (
                    format!(
                        "SELECT a.id FROM public.{table} a JOIN public.m b ON a.id = b.id \
                         AND a.ns = ANY (current_schemas({arg}))"
                    ),
                    join,
                ),
                (
                    format!(
                        "SELECT a.id FROM public.{table} a JOIN public.m b ON a.id = b.id \
                         WHERE a.ns = (current_schemas({arg}))[1]"
                    ),
                    join,
                ),
                (format!("SELECT current_schemas({arg})"), fromless),
            ] {
                let mut t = core.new_session_transaction();
                let extended = verdict(&wire_ext(&core, "alice", &mut s, &mut t, &sql));
                for r in [run(&core, &mut s, &sql), extended] {
                    if !r.starts_with(&format!("{want}|")) {
                        wrong.push(format!("{sql} => {r}"));
                    }
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// 裸のキーワードと型を付けた定数は、同じ名前の列がある表でも定数のまま（FROM の無い形と同じ値）。
#[test]
fn keyword_arguments_stay_constants() {
    let (core, _g) = keyword_probes();
    let mut s = session_for("alice");
    for arg in [
        "true",
        "false",
        "TRUE",
        "NULL",
        "'t'::boolean",
        "'f'::boolean",
    ] {
        let fromless = run(&core, &mut s, &format!("SELECT current_schemas({arg})"));
        assert!(fromless.starts_with("rows"), "{arg}: {fromless}");
        for table in ["k", "k0"] {
            let sql = format!("SELECT current_schemas({arg}) FROM public.{table}");
            assert_eq!(run(&core, &mut s, &sql), fromless, "{sql}");
        }
    }
}

/// 引数の位置の `$n` は構文として受理しない（FROM の有無を問わない）。
// tracked: #4530
#[test]
fn parameter_argument_is_not_accepted() {
    let (core, _g) = keyword_probes();
    for sql in [
        "SELECT current_schemas($1)",
        "SELECT current_schemas($1) FROM public.k",
        "SELECT id FROM public.k WHERE ns = ANY (current_schemas($1))",
        "SELECT a.id FROM public.k a JOIN public.m b ON a.id = b.id AND a.ns = ANY (current_schemas($1))",
    ] {
        let got = core.parse_sql_prepared(sql).map(|_| ()).map_err(|e| e.wire_code());
        assert_eq!(got, Err("42601"), "{sql}");
    }
}

/// JOIN の条件の葉は、裸の `true`・`false`・`null` を左辺の列として読まない。
// intentional: docs/design/system-catalog-tenant-boundary.md
#[test]
fn join_leaf_does_not_read_keywords_as_columns() {
    let (core, _g) = keyword_probes();
    let mut s = session_for("alice");
    for q in [
        "CREATE TABLE kk (id BIGINT PRIMARY KEY, \"null\" TEXT, \"true\" TEXT)",
        "INSERT INTO kk (id, \"null\", \"true\") VALUES (1, 'public', 'public')",
    ] {
        auto(&core, "alice", q);
    }
    for lhs in ["null", "true", "NULL"] {
        let sql = format!(
            "SELECT a.id FROM public.kk a JOIN public.m b ON a.id = b.id WHERE {lhs} = current_schema()"
        );
        let r = run(&core, &mut s, &sql);
        assert!(r.starts_with("42601|"), "{sql}: {r}");
    }
}

/// 引数の引用の印は、同じ字面の表名・列名の並びに影響しない。
#[test]
fn quoted_words_after_a_same_named_relation_stay_identifiers() {
    let (core, _g) = world("sql4530-relname", false);
    let mut s = session_for("alice");
    for sql in [
        "CREATE TABLE current_schemas (\"true\" BOOLEAN, id BIGINT PRIMARY KEY)",
        "INSERT INTO current_schemas (\"true\", id) VALUES (true, 1)",
        "SELECT id FROM current_schemas WHERE \"true\" = true",
        "CREATE TABLE public.current_schemas2 (id BIGINT PRIMARY KEY, \"null\" TEXT)",
        "CREATE SCHEMA q",
        "CREATE TABLE q.current_schemas (\"null\" TEXT, id BIGINT PRIMARY KEY)",
        "INSERT INTO q.current_schemas (\"null\", id) VALUES ('x', 1)",
        "SELECT \"null\" FROM q.current_schemas",
        "CREATE TABLE q.one (id BIGINT PRIMARY KEY)",
        "CREATE SCHEMA r",
        "CREATE TABLE r.current_schemas (\"true\" BIGINT PRIMARY KEY)",
        "INSERT INTO r.current_schemas (\"true\") VALUES (1)",
        "SELECT \"true\" FROM r.current_schemas",
        "CREATE INDEX cs_i ON r.current_schemas (\"true\")",
        "DROP TABLE current_schemas",
        "CREATE VIEW current_schemas (\"true\") AS SELECT id FROM n",
        "WITH current_schemas (\"true\") AS (SELECT id FROM n) SELECT \"true\" FROM current_schemas",
    ] {
        let r = core.execute_sql_in_session(&ctx("alice"), &mut s, sql);
        assert!(r.is_ok(), "{sql}: {r:?}");
    }
}

/// `DISTINCT ON` の形も同じ境界に従う。定義は閉じ、最上位は受理し、CTE の本体・派生表・LATERAL の内側は閉じる。
// tracked: #4530
// intentional: docs/design/system-catalog-tenant-boundary.md
#[test]
fn distinct_on_forms_keep_the_same_boundaries() {
    let (core, _g) = world("sql4530-distinct-on", false);
    let mut s = session_for("alice");
    run(&core, &mut s, "SET search_path TO s0, public");
    let inner = "SELECT DISTINCT ON (ns) id FROM n WHERE ns = current_schema() ORDER BY ns";
    for sql in [
        format!("CREATE VIEW v AS {inner}"),
        format!("CREATE MATERIALIZED VIEW v AS {inner}"),
        format!("CREATE VIEW v AS WITH c AS ({inner}) SELECT id FROM c"),
    ] {
        assert_eq!(run(&core, &mut s, &sql), FIXED, "{sql}");
    }
    for sql in [
        inner.to_string(),
        "WITH c AS (SELECT id, ns FROM n) SELECT DISTINCT ON (ns) id FROM c \
         WHERE ns = current_schema() ORDER BY ns"
            .to_string(),
    ] {
        assert_eq!(run(&core, &mut s, &sql), ids(&[2]), "{sql}");
    }
    for sql in [
        format!("WITH c AS ({inner}) SELECT id FROM c"),
        format!("SELECT id FROM ({inner}) x"),
        "SELECT a.id FROM n a JOIN LATERAL (SELECT DISTINCT ON (ns) id FROM m \
         WHERE m.id = a.id AND ns = current_schema() ORDER BY ns) b ON true"
            .to_string(),
    ] {
        let r = run(&core, &mut s, &sql);
        assert!(r.starts_with("42601|"), "{sql}: {r}");
    }
}

/// `RESET search_path` の後は、表を読む文の値も既定の並びに追随する。
#[test]
fn values_follow_reset_search_path() {
    let (core, _g) = world("sql4530-reset", false);
    let mut s = session_for("alice");
    let sql = "SELECT current_schema() FROM public.n WHERE id = 1";
    run(&core, &mut s, "SET search_path TO s0, public");
    assert_eq!(run(&core, &mut s, sql), cells(&[&text("s0")]));
    run(&core, &mut s, "RESET search_path");
    assert_eq!(run(&core, &mut s, sql), cells(&[&text("public")]));
}

/// Issue #4586: `current_schema()` を内側で受理する入口（#4530）でも、`DISTINCT ON` は閉じたまま。
// tracked: #4586
// intentional: docs/design/select-distinct-on.md
#[test]
fn distinct_on_stays_closed_in_entries_that_accept_schema_functions() {
    let (core, _g) = world("sql4586-distinct-on-entries", false);
    let mut s = session_for("alice");
    run(&core, &mut s, "SET search_path TO s0, public");
    for inner in [
        "SELECT DISTINCT ON (ns) ns, current_schema() FROM n ORDER BY ns",
        "SELECT DISTINCT ON (current_schema()) 1",
    ] {
        for sql in [
            format!("EXPLAIN {inner}"),
            format!("DECLARE c CURSOR FOR {inner}"),
            format!("INSERT INTO n (id, ns) {inner}"),
            format!("CREATE TABLE ct AS {inner}"),
        ] {
            let r = run(&core, &mut s, &sql);
            assert!(r.starts_with("0A000|"), "{sql}: {r}");
        }
        let r = copy_rows(&core, &s, None, inner);
        assert!(r.starts_with("0A000|"), "COPY {inner}: {r}");
    }
}

fn columns_and_rows(core: &EngineCore, s: &mut SessionState, sql: &str) -> (String, String) {
    let r = core
        .execute_sql_in_session(&ctx("alice"), s, sql)
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
    let engine::sql::SqlOutcome::Query(q) = r else {
        panic!("{sql}: query")
    };
    let parsed = core.parse_sql(sql).expect("parse");
    let described = core
        .describe_parsed_in_session(s, &parsed)
        .unwrap_or_else(|e| panic!("{sql}: {e}"))
        .expect("columns");
    assert_eq!(q.columns, described, "{sql}");
    (
        format!("{:?}", q.columns),
        format!("{:?}", q.rows.iter().map(|r| &r.cells).collect::<Vec<_>>()),
    )
}

/// JOIN の選択リストの定数項目は、値・列名・型が FROM なしと単一表の形に一致し、行は定数項目の無い
/// 同じ JOIN と一致する。
#[test]
fn join_select_list_accepts_schema_functions() {
    let (core, _g) = world("sql4530-join-list", false);
    let mut s = session_for("alice");
    run(&core, &mut s, "SET search_path TO s0, public");
    for item in [
        "current_schema()",
        "current_schemas(false)",
        "current_schemas(true)",
        "current_schemas(NULL)",
        "(current_schemas(false))[1]",
        "current_schema() AS sch",
    ] {
        let (single_cols, _) = columns_and_rows(
            &core,
            &mut s,
            &format!("SELECT {item} FROM public.n WHERE id = 1"),
        );
        let (fromless_cols, _) = columns_and_rows(&core, &mut s, &format!("SELECT {item}"));
        assert_eq!(single_cols, fromless_cols, "{item}");
        let tail = "FROM public.n a JOIN public.m b ON a.id = b.id WHERE a.ns = 'public'";
        let (cols, got) = columns_and_rows(&core, &mut s, &format!("SELECT {item} {tail}"));
        assert_eq!(cols, single_cols, "{item}");
        let (_, want) = columns_and_rows(
            &core,
            &mut s,
            &format!("SELECT {item} FROM public.n WHERE id = 1"),
        );
        assert_eq!(got, want, "{item}");
    }
}

/// 列の項目と混ぜた形は、定数を抜いた同じ JOIN の行・順序に、定数の列を足したものになる。
#[test]
fn join_select_list_keeps_rows_order_and_limits() {
    let (core, _g) = world("sql4530-join-list-rows", false);
    let mut s = session_for("alice");
    run(&core, &mut s, "SET search_path TO s0, public");
    let ab = "FROM public.n a JOIN public.m b ON a.id = b.id";
    let cs = "current_schema()";
    // (定数項目つきの文, 定数を抜いた文, 定数の位置)
    let cases: Vec<(String, String, Vec<usize>)> = vec![
        (
            format!("SELECT {cs}, a.id {ab} ORDER BY a.id"),
            format!("SELECT a.id {ab} ORDER BY a.id"),
            vec![0],
        ),
        (
            format!("SELECT a.id, {cs}, b.id {ab} ORDER BY 3 DESC"),
            format!("SELECT a.id, b.id {ab} ORDER BY 2 DESC"),
            vec![1],
        ),
        (
            format!("SELECT {cs}, a.id AS k, {cs} AS z {ab} ORDER BY k DESC LIMIT 2 OFFSET 1"),
            format!("SELECT a.id AS k {ab} ORDER BY k DESC LIMIT 2 OFFSET 1"),
            vec![0, 2],
        ),
        (
            format!("SELECT a.id, {cs} FROM public.n a LEFT JOIN public.m b ON a.ns = b.ns ORDER BY 1"),
            "SELECT a.id FROM public.n a LEFT JOIN public.m b ON a.ns = b.ns ORDER BY 1".to_string(),
            vec![1],
        ),
        (
            format!("SELECT a.id, {cs} FROM public.n a FULL JOIN public.m b ON a.ns = b.ns ORDER BY a.id"),
            "SELECT a.id FROM public.n a FULL JOIN public.m b ON a.ns = b.ns ORDER BY a.id".to_string(),
            vec![1],
        ),
        (
            format!("SELECT ns, {cs} FROM public.n a JOIN public.m b USING (ns) ORDER BY ns"),
            "SELECT ns FROM public.n a JOIN public.m b USING (ns) ORDER BY ns".to_string(),
            vec![1],
        ),
        (
            format!("SELECT {cs}, a.id FROM public.n a, public.m b WHERE a.id = b.id ORDER BY 2"),
            "SELECT a.id FROM public.n a, public.m b WHERE a.id = b.id ORDER BY 1".to_string(),
            vec![0],
        ),
        (
            format!("SELECT a.ns, {cs}, count(*) {ab} GROUP BY a.ns ORDER BY 3, a.ns"),
            format!("SELECT a.ns, count(*) {ab} GROUP BY a.ns ORDER BY 2, a.ns"),
            vec![1],
        ),
        (
            format!("SELECT {cs}, count(*) {ab} WHERE a.ns = {cs}"),
            format!("SELECT count(*) {ab} WHERE a.ns = {cs}"),
            vec![0],
        ),
        (
            format!("SELECT a.id, {cs} {ab} AND b.ns = {cs}"),
            format!("SELECT a.id {ab} AND b.ns = {cs}"),
            vec![1],
        ),
    ];
    for (sql, base, constants) in cases {
        let (_, got) = columns_and_rows(&core, &mut s, &sql);
        let (_, want) = columns_and_rows(&core, &mut s, &base);
        let split = |r: &str| -> Vec<Vec<String>> {
            r.trim_start_matches('[')
                .trim_end_matches(']')
                .split("], [")
                .map(|row| row.split(", ").map(str::to_string).collect())
                .collect()
        };
        let stripped: Vec<Vec<String>> = split(&got)
            .into_iter()
            .map(|row| {
                row.into_iter()
                    .enumerate()
                    .filter_map(|(i, cell)| {
                        if constants.contains(&i) {
                            assert_eq!(cell, "Text(\"s0\")", "{sql}");
                            None
                        } else {
                            Some(cell)
                        }
                    })
                    .collect()
            })
            .collect();
        assert_eq!(stripped, split(&want), "{sql}");
    }
    // 一時表との結合の応答は、定数項目の有無で変わらない。
    run(
        &core,
        &mut s,
        "CREATE TEMP TABLE tmp (id BIGINT PRIMARY KEY)",
    );
    let tail = "FROM tmp t JOIN public.n a ON t.id = a.id";
    assert_eq!(
        run(&core, &mut s, &format!("SELECT current_schema() {tail}")),
        run(&core, &mut s, &format!("SELECT a.id {tail}"))
    );
}

/// 結果行数の上限は、定数項目の無い同じ JOIN と同じく本文の `LIMIT` で決まる。
#[test]
fn join_select_list_keeps_the_row_cap() {
    let (core, _g) = world("sql4530-join-list-cap", false);
    let mut s = session_for("alice");
    for t in ["big1", "big2"] {
        auto(
            &core,
            "alice",
            &format!("CREATE TABLE {t} (id BIGINT PRIMARY KEY, k BIGINT)"),
        );
        let values: Vec<String> = (0..120).map(|i| format!("({i}, 1)")).collect();
        auto(
            &core,
            "alice",
            &format!("INSERT INTO {t} (id, k) VALUES {}", values.join(", ")),
        );
    }
    let tail = "FROM big1 a JOIN big2 b ON a.k = b.k";
    for slice in ["", " LIMIT 5", " LIMIT 5 OFFSET 14000", " OFFSET 14395"] {
        let base = run(&core, &mut s, &format!("SELECT a.id {tail}{slice}"));
        for items in ["a.id, current_schema()", "current_schema()"] {
            let got = run(&core, &mut s, &format!("SELECT {items} {tail}{slice}"));
            assert_eq!(
                got.starts_with("rows"),
                base.starts_with("rows"),
                "{items}{slice}: {got:.80} / {base:.80}"
            );
            assert_eq!(
                got.matches("], [").count(),
                base.matches("], [").count(),
                "{items}{slice}"
            );
            if !base.starts_with("rows") {
                assert_eq!(got, base, "{items}{slice}");
            }
        }
    }
}

/// 準備済み文は Execute の時点の `search_path` と同じ Tx の未 commit の SCHEMA に追随する。
#[test]
fn join_select_list_follows_path_and_uncommitted_schema() {
    let (core, _g) = world("sql4530-join-list-prep", false);
    let mut s = session_for("alice");
    let sql = "SELECT a.id, current_schema() FROM public.n a JOIN public.m b ON a.id = b.id \
               WHERE a.ns = 'public'";
    let prepared = core.parse_sql_prepared(sql).expect("parse");
    let described = core
        .describe_prepared_in_session(&s, &prepared)
        .expect("describe")
        .expect("columns");
    for path in ["public", "s0, public"] {
        run(&core, &mut s, &format!("SET search_path TO {path}"));
        let parsed = core.bind_prepared(&prepared, &[]).expect("bind");
        let outcome = core
            .execute_parsed_in_session(&ctx("alice"), &mut s, &parsed)
            .expect("execute");
        let engine::sql::SqlOutcome::Query(q) = outcome else {
            panic!("query")
        };
        assert_eq!(q.columns, described, "{path}");
        let first = path.split(',').next().unwrap_or_default();
        assert!(
            format!("{:?}", q.rows[0].cells).contains(&format!("Text(\"{first}\")")),
            "{path}"
        );
    }
    let mut t = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut t, "BEGIN");
    tx_ok(&core, &mut s, &mut t, "SET search_path TO fresh, public");
    tx_ok(&core, &mut s, &mut t, "CREATE SCHEMA fresh");
    let r = verdict(&tx_as(
        &core,
        "alice",
        &mut s,
        &mut t,
        "SELECT current_schema() FROM public.n a JOIN public.m b ON a.id = b.id WHERE a.ns = 'public'",
    ));
    assert!(r.contains("Text(\"fresh\")"), "{r}");
    tx_ok(&core, &mut s, &mut t, "ROLLBACK");
}

/// 受理しない形は固定の拒否に保ち、内部エラーにしない（内側・定義の文脈を含む）。
// tracked: #4530
#[test]
fn join_select_list_closed_shapes() {
    let (core, _g) = world("sql4530-join-list-closed", false);
    let mut s = session_for("alice");
    let tail = "FROM public.n a JOIN public.m b ON a.id = b.id";
    let cs = "current_schema()";
    for sql in [
        format!("SELECT *, {cs} {tail}"),
        format!("SELECT DISTINCT a.id, {cs} {tail}"),
        format!("SELECT DISTINCT ON (a.id) a.id, {cs} {tail}"),
        format!("SELECT a.id || 'x', {cs} {tail}"),
        format!("SELECT {cs} || 'x', a.id {tail}"),
        format!("SELECT row_number() OVER (), {cs} {tail}"),
        format!("SELECT a.id, {cs} {tail} ORDER BY 2"),
        format!("SELECT a.id, {cs} AS z {tail} ORDER BY z"),
        format!("SELECT a.id, {cs} {tail} ORDER BY current_schema"),
        format!("SELECT a.id, {cs} {tail} ORDER BY 3"),
        format!("SELECT {cs} {tail} GROUP BY a.id"),
        format!("SELECT a.id, {cs} {tail} UNION SELECT a.id, {cs} {tail}"),
        format!("EXPLAIN SELECT a.id, {cs} {tail}"),
        format!("COPY (SELECT a.id, {cs} {tail}) TO STDOUT"),
        format!("DECLARE c CURSOR FOR SELECT a.id, {cs} {tail}"),
        format!("INSERT INTO n (id, ns) SELECT a.id + 100, {cs} {tail}"),
        format!("CREATE TABLE copied AS SELECT a.id, {cs} {tail}"),
        format!("CREATE VIEW vx AS SELECT a.id, {cs} {tail}"),
        format!("WITH x AS (SELECT a.id, {cs} {tail}) SELECT id FROM x"),
    ] {
        let r = run(&core, &mut s, &sql);
        assert!(
            r.starts_with("42601|") || r.starts_with("0A000|"),
            "{sql}: {r}"
        );
    }
}

/// 定数項目だけの選択リストでも、本文の `ORDER BY`・`USING` は列を選ぶ JOIN と同じ行数になる。
// tracked: #4530
#[test]
fn join_constant_only_list_follows_the_column_form() {
    let (core, _g) = world("sql4530-join-const-only", false);
    let mut s = session_for("alice");
    for tail in [
        "FROM public.n a JOIN public.m b ON a.id = b.id ORDER BY b.ns DESC LIMIT 2",
        "FROM public.n a JOIN public.m b ON a.id = b.id ORDER BY b.ns",
        "FROM public.n a JOIN public.m b USING (ns) ORDER BY ns",
    ] {
        let base = run(&core, &mut s, &format!("SELECT a.id {tail}"));
        let got = run(&core, &mut s, &format!("SELECT current_schema() {tail}"));
        assert!(base.starts_with("rows"), "{tail}: {base}");
        assert!(got.starts_with("rows"), "{tail}: {got}");
        assert_eq!(
            got.matches("], [").count(),
            base.matches("], [").count(),
            "{tail}"
        );
    }
    let lock_base = run(
        &core,
        &mut s,
        "SELECT a.id FROM public.n a JOIN public.m b ON a.id = b.id FOR UPDATE",
    );
    assert!(lock_base.starts_with("rows"), "{lock_base}");
    let locked = run(
        &core,
        &mut s,
        "SELECT a.id, current_schema() FROM public.n a JOIN public.m b ON a.id = b.id FOR UPDATE",
    );
    assert!(locked.starts_with("0A000|"), "{locked}");
}

/// 一時表どうしの JOIN は列を選べば読めるが、定数項目を持つ形は一時側へ振り分けず閉じる。
// tracked: #4530
#[test]
fn join_constant_items_stay_closed_on_temp_tables() {
    let (core, _g) = world("sql4530-join-const-temp", false);
    let mut s = session_for("alice");
    for q in [
        "CREATE TEMP TABLE t1 (id BIGINT PRIMARY KEY)",
        "INSERT INTO t1 (id) VALUES (1)",
        "CREATE TEMP TABLE t2 (id BIGINT PRIMARY KEY)",
        "INSERT INTO t2 (id) VALUES (1)",
    ] {
        run(&core, &mut s, q);
    }
    let tail = "FROM t1 a JOIN t2 b ON a.id = b.id";
    let base = run(&core, &mut s, &format!("SELECT a.id {tail}"));
    assert!(base.starts_with("rows"), "{base}");
    let got = run(
        &core,
        &mut s,
        &format!("SELECT a.id, current_schema() {tail}"),
    );
    assert!(got.starts_with("0A000|"), "{got}");
}

/// 句の語と同名の列（`having`・`offset`）をキーにしても、後ろの序数は定数項目の無い形と同じ列を指す。
#[test]
fn join_ordinals_after_clause_named_columns_point_to_the_same_column() {
    let (core, _g) = world("sql4530-join-clause-names", false);
    let mut s = session_for("alice");
    for q in [
        "CREATE TABLE a (id BIGINT PRIMARY KEY, having BIGINT, offset BIGINT, x BIGINT, y BIGINT)",
        "INSERT INTO a (id, having, offset, x, y) VALUES (1, 0, 0, 1, 2), (2, 0, 0, 2, 1)",
        "CREATE TABLE b (id BIGINT PRIMARY KEY)",
        "INSERT INTO b (id) VALUES (1), (2)",
    ] {
        auto(&core, "alice", q);
    }
    let tail = "FROM a JOIN b ON a.id = b.id";
    for keys in ["having", "offset", "a.having", "offset DESC", "\"having\""] {
        // 定数項目を 2 番目に置くため、`x`・`y` は序数 3・4 になる。
        for (ordinal, id, x, y) in [(3, 1, 1, 2), (4, 2, 2, 1)] {
            let sql = format!(
                "SELECT a.id, current_schema(), a.x, a.y {tail} ORDER BY {keys}, {ordinal} LIMIT 1"
            );
            let want = format!(
                "rows [[SignedInteger({id}), Text(\"public\"), SignedInteger({x}), SignedInteger({y})]]"
            );
            assert_eq!(run(&core, &mut s, &sql), want, "{sql}");
        }
    }
    // 式を続ける数値は序数ではないため、本文の拒否は入力の値を報告する。
    let r = run(
        &core,
        &mut s,
        &format!("SELECT current_schema(), a.id {tail} ORDER BY 2 + a.x"),
    );
    assert!(
        r.starts_with("42601|") && !r.contains("Number(\"1\")"),
        "{r}"
    );
}

/// 定数項目だけの選択リストでは、`having`・`group` という列の参照を句と数えない。
/// 句の `GROUP BY`・`HAVING` は拒否のまま。
// tracked: #4530
#[test]
fn join_constant_only_list_reads_clause_named_columns() {
    let (core, _g) = world("sql4530-join-const-clause-names", false);
    let mut s = session_for("alice");
    for q in [
        "CREATE TABLE a (id BIGINT PRIMARY KEY, having TEXT, group TEXT)",
        "INSERT INTO a (id, having, group) VALUES (1, 'n', 'y'), (2, 'y', 'n')",
        "CREATE TABLE b (id BIGINT PRIMARY KEY)",
        "INSERT INTO b (id) VALUES (1), (2)",
    ] {
        auto(&core, "alice", q);
    }
    let from = "FROM a JOIN b ON a.id = b.id";
    for (rest, count) in [
        ("ORDER BY having", 2),
        ("ORDER BY group DESC", 2),
        ("WHERE having = 'n'", 1),
        ("WHERE group = 'n' ORDER BY having LIMIT 1", 1),
        (
            "WHERE group = 'y' AND having = 'n' ORDER BY group, having",
            1,
        ),
    ] {
        let sql = format!("SELECT current_schema() {from} {rest}");
        let want = cells(&vec![r#"[Text("public")]"#; count]);
        assert_eq!(run(&core, &mut s, &sql), want, "{sql}");
    }
    for rest in [
        "GROUP BY a.id",
        "GROUP BY group",
        "HAVING count > 0",
        "WHERE having = 'n' GROUP BY a.id HAVING count > 0",
    ] {
        let sql = format!("SELECT current_schema() {from} {rest}");
        let r = run(&core, &mut s, &sql);
        assert!(
            r.starts_with("42601|") || r.starts_with("0A000|"),
            "{sql}: {r}"
        );
    }
}

/// `FROM` が派生表・`LATERAL` の JOIN は、定数項目が無ければ受理し、足すと拒否する。
// tracked: #4530
// intentional: docs/design/system-catalog-tenant-boundary.md
#[test]
fn join_constant_items_stay_closed_on_derived_and_lateral_sources() {
    let (core, _g) = world("sql4530-join-const-derived", false);
    let mut s = session_for("alice");
    for tail in [
        "FROM (SELECT id FROM public.n) a JOIN public.m b ON a.id = b.id",
        "FROM public.n a JOIN (SELECT id FROM public.m) b ON a.id = b.id",
        "FROM public.n a JOIN LATERAL (SELECT id FROM public.m WHERE m.id = a.id) b ON true",
    ] {
        let base = run(&core, &mut s, &format!("SELECT a.id {tail}"));
        assert!(base.starts_with("rows"), "{tail}: {base}");
        let got = run(
            &core,
            &mut s,
            &format!("SELECT a.id, current_schema() {tail}"),
        );
        assert!(got.starts_with("42601|"), "{tail}: {got}");
    }
}

/// 定数項目の有無だけが違う 2 文を比べる。定数列を抜けば列メタと行が一致し、エラーなら同じ応答になる。
/// 戻り値は食い違いの説明（一致なら `None`）。内部名はどちらの入口の応答にも出ない。
fn constant_item_diff(
    core: &EngineCore,
    s: &mut SessionState,
    base: &str,
    sql: &str,
    constants: &[usize],
) -> Option<String> {
    let mut eval = |sql: &str| {
        let executed = core.execute_sql_in_session(&ctx("alice"), s, sql);
        let described = core
            .parse_sql(sql)
            .and_then(|p| core.describe_parsed_in_session(s, &p));
        let shown = format!("{} / {described:?}", verdict(&executed));
        assert!(
            !shown.contains("srfc") && !shown.contains('\u{1}') && !shown.contains("\\u{1}"),
            "internal name leaked: {sql}: {shown}"
        );
        (executed, described)
    };
    let (want, want_described) = eval(base);
    let (got, got_described) = eval(sql);
    let (Ok(engine::sql::SqlOutcome::Query(want)), Ok(engine::sql::SqlOutcome::Query(got))) =
        (&want, &got)
    else {
        let (want, got) = (verdict(&want), verdict(&got));
        return (want != got).then(|| format!("{sql}\n  base: {want:.200}\n  got: {got:.200}"));
    };
    let strip = |i: &usize| !constants.contains(i);
    let columns: Vec<_> = got
        .columns
        .iter()
        .enumerate()
        .filter(|(i, _)| strip(i))
        .map(|(_, c)| c.clone())
        .collect();
    let rows: Vec<Vec<_>> = got
        .rows
        .iter()
        .map(|r| {
            r.cells
                .iter()
                .enumerate()
                .filter(|(i, _)| strip(i))
                .map(|(_, c)| c.clone())
                .collect()
        })
        .collect();
    let want_rows: Vec<_> = want.rows.iter().map(|r| r.cells.clone()).collect();
    assert_eq!(
        want_described.ok().flatten(),
        Some(want.columns.clone()),
        "{base}"
    );
    assert_eq!(
        got_described.ok().flatten(),
        Some(got.columns.clone()),
        "{sql}"
    );
    (columns != want.columns || rows != want_rows).then(|| {
        format!(
            "{sql}\n  base: {:?} {want_rows:?}\n  got: {columns:?} {rows:?}",
            want.columns
        )
    })
}

/// 本文の列は型（`VECTOR`・配列を含む）・項目の種類・キー・JOIN の種類によらず、定数項目の無い
/// 同じ JOIN と同じ列メタ・行・エラーになる。
// tracked: #4530
#[test]
fn join_select_list_carries_every_body_column_type() {
    let (core, _g) = world("sql4530-join-list-types", false);
    let mut s = session_for("alice");
    for q in [
        "CREATE TABLE va (id BIGINT PRIMARY KEY, ns TEXT, e VECTOR(3), tags TEXT[])",
        "CREATE TABLE vb (id BIGINT PRIMARY KEY, ns TEXT, e VECTOR(3), tags TEXT[])",
        "CREATE TABLE vc (id BIGINT PRIMARY KEY)",
        "INSERT INTO va (id, ns, e, tags) VALUES (1, 'public', '[1,2,3]', ARRAY['x']), \
         (2, 's0', NULL, NULL), (3, NULL, '[3,2,1]', ARRAY['y', 'z'])",
        "INSERT INTO vb (id, ns, e, tags) VALUES (1, 'public', '[4,5,6]', ARRAY['w']), \
         (4, 's0', '[6,5,4]', ARRAY['v'])",
        "INSERT INTO vc (id) VALUES (1)",
    ] {
        auto(&core, "alice", q);
    }
    let on = "FROM va a JOIN vb b ON a.id = b.id";
    let tails = [
        on.to_string(),
        "FROM va a LEFT JOIN vb b ON a.id = b.id".to_string(),
        "FROM va a RIGHT JOIN vb b ON a.id = b.id".to_string(),
        "FROM va a FULL JOIN vb b ON a.id = b.id".to_string(),
        "FROM va a CROSS JOIN vc b".to_string(),
        "FROM va a, vb b WHERE a.id = b.id".to_string(),
        "FROM va a JOIN vb b USING (id)".to_string(),
        "FROM va a JOIN va b ON a.id = b.id".to_string(),
        format!("{on} JOIN vc c ON a.id = c.id"),
        "FROM public.va a JOIN public.vb b ON a.id = b.id".to_string(),
    ];
    let lists = [
        "a.e",
        "a.tags",
        "a.e, a.tags",
        "a.e AS v, a.tags AS t, a.id",
        "a.id, a.id, a.ns",
        "tags, a.ns",
        "a.*",
        "a.*, a.id",
        "*",
        "a.id + 1",
    ];
    let cs = "current_schema()";
    let mut diffs = Vec::new();
    for tail in &tails {
        for list in lists {
            let base = format!("SELECT {list} {tail}");
            let n = list.split(", ").count();
            for (sql, at) in [
                (format!("SELECT {cs}, {list} {tail}"), 0),
                (format!("SELECT {list}, {cs} {tail}"), n),
            ] {
                // `*` と式は受理しない（下の `join_select_list_closed_shapes`）。
                if list.contains('*') || list.contains('+') {
                    let r = run(&core, &mut s, &sql);
                    assert!(
                        r.starts_with("42601|") || r.starts_with("0A000|"),
                        "{sql}: {r}"
                    );
                    continue;
                }
                diffs.extend(constant_item_diff(&core, &mut s, &base, &sql, &[at]));
            }
        }
    }
    // キーの形（`{k}` は定数項目の後ろの 1 番目の本文項目の序数）。
    let lists = [
        ("a.id, a.e, a.tags", "{k}"),
        ("a.id AS k, a.e, b.tags", "k"),
    ];
    for (list, named) in lists {
        for key in [named, "a.id DESC", "a.e", "a.tags", "a.id + 0", "(1)", "e"] {
            for limit in ["", " LIMIT 2 OFFSET 1"] {
                let order = format!("ORDER BY {key}{limit}");
                let base = format!("SELECT {list} {on} {}", order.replace("{k}", "1"));
                let sql = format!("SELECT {cs}, {list} {on} {}", order.replace("{k}", "2"));
                diffs.extend(constant_item_diff(&core, &mut s, &base, &sql, &[0]));
            }
        }
    }
    // 集計（結果が `VECTOR` の形を含む）と `GROUP BY`。
    for (list, tail) in [
        ("count(*)", ""),
        ("sum(a.id), avg(a.id), min(a.ns), max(a.ns)", ""),
        ("sum(a.e), avg(a.e)", ""),
        ("count(a.e), count(a.tags)", ""),
        ("min(a.e)", ""),
        ("max(a.tags)", ""),
        ("array_agg(a.tags)", ""),
        ("string_agg(a.ns, ',')", ""),
        ("count(*) FILTER (WHERE a.id > 0)", ""),
        ("sum(a.id) + 1", ""),
        ("a.ns, sum(a.e)", " GROUP BY a.ns ORDER BY a.ns"),
        ("a.e, count(*)", " GROUP BY a.e"),
        ("a.tags, count(*)", " GROUP BY a.tags"),
    ] {
        let base = format!("SELECT {list} {on}{tail}");
        let sql = format!("SELECT {cs}, {list} {on}{tail}");
        diffs.extend(constant_item_diff(&core, &mut s, &base, &sql, &[0]));
    }
    // 選択リストの集合返却関数も本文の列を内部名で受ける層。
    for list in ["a.e, unnest(a.tags)", "a.tags, unnest(a.tags)"] {
        let r = run(&core, &mut s, &format!("SELECT {list} {on}"));
        assert!(r.starts_with("rows"), "{list}: {r}");
    }
    assert!(diffs.is_empty(), "{}\n{}", diffs.len(), diffs.join("\n"));
    // 上の比較は両方が同じエラーでも通るため、受理する形は行が返ることを固定する。
    for list in ["a.e", "a.tags", "a.e, a.tags"] {
        let r = run(&core, &mut s, &format!("SELECT {cs}, {list} {on}"));
        assert!(r.starts_with("rows"), "{list}: {r}");
    }
}
