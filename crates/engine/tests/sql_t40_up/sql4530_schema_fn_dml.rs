//! 書き込み文と行ロック句つき `SELECT` の `current_schema()`・`current_schemas()`（TABLE-27 のポインタ）。
//!
//! 検証する契約: 値が FROM なしの形と一致する／書き込みは 1 回だけ／同じ Tx の SCHEMA と `search_path` に
//! 追随する／トリガ本体へ外側の値が漏れない／他テナントの有無で応答が変わらない。

use engine::core::EngineCore;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::mode::SessionState;
use engine::sql::SqlOutcome;

use crate::sql3748_common::{auto, base_world, ctx, read, session_for, tx_as, tx_ok, wire_ext};

/// `RETURNING` の行も `rows [...]` の形で表示する。
fn verdict(r: &Result<SqlOutcome, SqlSurfaceError>) -> String {
    match r {
        Ok(SqlOutcome::Returning(o)) => format!(
            "rows {:?}",
            o.result.rows.iter().map(|r| &r.cells).collect::<Vec<_>>()
        ),
        other => crate::sql3748_common::verdict(other),
    }
}

fn run(core: &EngineCore, s: &mut SessionState, sql: &str) -> String {
    verdict(&core.execute_sql_in_session(&ctx("alice"), s, sql))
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

/// `search_path` を `s0, public` にしたセッション。
fn alice(core: &EngineCore) -> SessionState {
    let mut s = session_for("alice");
    run(core, &mut s, "SET search_path TO s0, public");
    s
}

fn ok(core: &EngineCore, s: &mut SessionState, sql: &str) -> String {
    let r = core.execute_sql_in_session(&ctx("alice"), s, sql);
    assert!(r.is_ok(), "{sql}: {}", verdict(&r));
    verdict(&r)
}

fn rows(core: &EngineCore, sql: &str) -> String {
    read(core, "alice", sql)
}

const BY_ID: &str = "SELECT ns FROM public.n ORDER BY id";

fn texts(v: &[&str]) -> String {
    let cells: Vec<String> = v
        .iter()
        .map(|t| match *t {
            "NULL" => "[Null]".to_string(),
            t => format!("[Text({t:?})]"),
        })
        .collect();
    format!("rows [{}]", cells.join(", "))
}

// `text` の列への配列の代入は未対応（`ARRAY[..]` の代入と同じ拒否）。
// tracked: #4530
#[test]
fn update_and_delete_accept_schema_functions() {
    let (core, _g) = world("sql4530-dml-ud", false);
    let mut s = alice(&core);
    let r = ok(
        &core,
        &mut s,
        "UPDATE n SET ns = current_schema() WHERE ns = ANY (current_schemas(false)) \
         RETURNING ns, current_schema()",
    );
    assert_eq!(
        r.matches("Text(\"s0\")").count(),
        4,
        "2 rows, both cells: {r}"
    );
    assert_eq!(rows(&core, BY_ID), texts(&["s0", "s0", "NULL", "other"]));
    let r = ok(
        &core,
        &mut s,
        "UPDATE n SET ns = current_schema() WHERE id = 4 RETURNING current_schemas(false)",
    );
    assert!(r.contains("public"), "{r}");
    ok(
        &core,
        &mut s,
        "DELETE FROM n WHERE ns = current_schema() AND id > 1",
    );
    assert_eq!(rows(&core, BY_ID), texts(&["s0", "NULL"]));
    let r = ok(
        &core,
        &mut s,
        "DELETE FROM n WHERE id = 1 RETURNING current_schema()",
    );
    assert!(r.contains("Text(\"s0\")"), "{r}");
    // 型の違う代入は、配列コンストラクタを代入したときと同じ応答。
    let want = run(&core, &mut s, "UPDATE n SET ns = ARRAY['a'] WHERE id = 3");
    let got = run(
        &core,
        &mut s,
        "UPDATE n SET ns = current_schemas(false) WHERE id = 3",
    );
    assert!(
        want.starts_with("0A000|") || want.starts_with("42804|"),
        "{want}"
    );
    assert_eq!(got, want);
    // 空の path は NULL。
    run(&core, &mut s, "SET search_path TO nosuch");
    ok(
        &core,
        &mut s,
        "UPDATE public.n SET ns = current_schema() WHERE id = 3",
    );
    assert_eq!(rows(&core, BY_ID), texts(&["NULL"]));
}

#[test]
fn array_column_accepts_current_schemas() {
    let (core, _g) = world("sql4530-dml-array", false);
    let mut s = alice(&core);
    auto(
        &core,
        "alice",
        "CREATE TABLE a (id BIGINT PRIMARY KEY, v TEXT[])",
    );
    auto(&core, "alice", "INSERT INTO a (id) VALUES (1)");
    ok(
        &core,
        &mut s,
        "UPDATE public.a SET v = current_schemas(false) WHERE id = 1",
    );
    let r = rows(&core, "SELECT v FROM public.a");
    assert!(r.contains("s0") && r.contains("public"), "{r}");
}

#[test]
fn insert_returning_and_on_conflict() {
    let (core, _g) = world("sql4530-dml-upsert", false);
    let mut s = alice(&core);
    let r = ok(
        &core,
        &mut s,
        "INSERT INTO n (id, ns) VALUES (9, 'z') RETURNING current_schema()",
    );
    assert!(r.contains("Text(\"s0\")"), "{r}");
    ok(
        &core,
        &mut s,
        "INSERT INTO n (id, ns) VALUES (9, 'y') ON CONFLICT (id) DO UPDATE SET ns = current_schema() \
         WHERE n.ns <> current_schema()",
    );
    assert_eq!(
        rows(&core, "SELECT ns FROM public.n WHERE id = 9"),
        texts(&["s0"])
    );
    let r = ok(
        &core,
        &mut s,
        "INSERT INTO n (id, ns) SELECT id + 20, ns FROM public.m WHERE id = 1 \
         RETURNING current_schema(), ns",
    );
    assert!(
        r.contains("Text(\"s0\")") && r.contains("Text(\"public\")"),
        "{r}"
    );
}

#[test]
fn joined_dml_and_merge() {
    let (core, _g) = world("sql4530-dml-join", false);
    let mut s = alice(&core);
    let r = ok(
        &core,
        &mut s,
        "UPDATE public.n SET ns = current_schema() FROM public.m b WHERE n.id = b.id AND n.id = 1 \
         RETURNING current_schema()",
    );
    assert!(r.contains("Text(\"s0\")"), "{r}");
    assert_eq!(
        rows(&core, "SELECT ns FROM public.n WHERE id = 1"),
        texts(&["s0"])
    );
    let r = ok(
        &core,
        &mut s,
        "DELETE FROM public.n USING public.m b WHERE n.id = b.id AND n.id = 4 \
         RETURNING current_schema()",
    );
    assert!(r.contains("Text(\"s0\")"), "{r}");
    ok(
        &core,
        &mut s,
        "MERGE INTO public.n USING public.m b ON n.id = b.id \
         WHEN MATCHED AND b.id = 2 THEN UPDATE SET ns = current_schema() \
         WHEN NOT MATCHED THEN INSERT (id, ns) VALUES (b.id, current_schema())",
    );
    assert_eq!(rows(&core, BY_ID), texts(&["s0", "s0", "NULL", "s0"]));
}

#[test]
fn data_modifying_cte_substatements() {
    let (core, _g) = world("sql4530-dml-cte", false);
    let mut s = alice(&core);
    let cte = "WITH x AS (INSERT INTO n (id, ns) VALUES (9, 'z') RETURNING current_schema() AS s) \
               SELECT s FROM x";
    let parsed = core.parse_sql(cte).expect("parse");
    core.describe_parsed_in_session(&s, &parsed)
        .expect("describe");
    assert_eq!(run(&core, &mut s, cte), texts(&["s0"]));
    ok(
        &core,
        &mut s,
        "WITH x AS (UPDATE n SET ns = current_schema() WHERE ns = 'z' RETURNING ns) \
         SELECT ns FROM m WHERE ns = current_schema()",
    );
    assert_eq!(
        rows(&core, "SELECT ns FROM public.n WHERE id = 9"),
        texts(&["s0"])
    );
}

#[test]
fn explain_dml_does_not_write_and_analyze_writes_once() {
    let (core, _g) = world("sql4530-dml-explain", false);
    let mut s = alice(&core);
    ok(
        &core,
        &mut s,
        "EXPLAIN UPDATE n SET ns = current_schema() WHERE ns = current_schema()",
    );
    ok(
        &core,
        &mut s,
        "EXPLAIN INSERT INTO n (id, ns) VALUES (9, 'z') RETURNING current_schema()",
    );
    assert_eq!(
        rows(&core, BY_ID),
        texts(&["public", "s0", "NULL", "other"])
    );
    ok(
        &core,
        &mut s,
        "EXPLAIN ANALYZE INSERT INTO n (id, ns) VALUES (9, 'z') RETURNING current_schema()",
    );
    assert_eq!(
        rows(&core, BY_ID),
        texts(&["public", "s0", "NULL", "other", "z"])
    );
}

#[test]
fn row_locking_select_accepts_schema_functions() {
    let (core, _g) = world("sql4530-dml-lock", false);
    let mut s = alice(&core);
    let want = "rows [[SignedInteger(2)]]";
    for tail in ["FOR UPDATE", "FOR SHARE NOWAIT", "FOR UPDATE SKIP LOCKED"] {
        let sql = format!("SELECT id FROM public.n WHERE ns = current_schema() {tail}");
        assert_eq!(run(&core, &mut s, &sql), want, "{tail}");
        let mut t = core.new_session_transaction();
        tx_ok(&core, &mut s, &mut t, "BEGIN");
        for extended in [false, true] {
            let r = if extended {
                verdict(&wire_ext(&core, "alice", &mut s, &mut t, &sql))
            } else {
                verdict(&tx_as(&core, "alice", &mut s, &mut t, &sql))
            };
            assert_eq!(r, want, "{tail} extended={extended}");
        }
        tx_ok(&core, &mut s, &mut t, "ROLLBACK");
    }
    // 競合して読み飛ばす場合も、列は同じで行は空。
    let mut holder = session_for("alice");
    let mut t = core.new_session_transaction();
    tx_ok(&core, &mut holder, &mut t, "BEGIN");
    tx_ok(
        &core,
        &mut holder,
        &mut t,
        "UPDATE n SET ns = 'q' WHERE id = 1",
    );
    let skip = "SELECT current_schema() FROM public.n WHERE ns = current_schema() \
                AND id IN (SELECT id FROM public.m WHERE ns = current_schema()) FOR UPDATE SKIP LOCKED";
    assert_eq!(run(&core, &mut s, skip), "rows []");
    let mut other = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut other, "BEGIN");
    assert_eq!(
        verdict(&tx_as(&core, "alice", &mut s, &mut other, skip)),
        "rows []"
    );
    tx_ok(&core, &mut s, &mut other, "ROLLBACK");
    tx_ok(&core, &mut holder, &mut t, "ROLLBACK");
}

#[test]
fn transaction_writes_see_uncommitted_schema_and_path() {
    let (core, _g) = world("sql4530-dml-txn", false);
    for extended in [false, true] {
        let mut s = session_for("alice");
        let mut t = core.new_session_transaction();
        tx_ok(&core, &mut s, &mut t, "BEGIN");
        tx_ok(&core, &mut s, &mut t, "SET search_path TO fresh, public");
        tx_ok(&core, &mut s, &mut t, "SAVEPOINT a");
        tx_ok(&core, &mut s, &mut t, "CREATE SCHEMA fresh");
        let sql = "UPDATE public.n SET ns = current_schema() WHERE id = 1 RETURNING ns";
        let go = |s: &mut SessionState, t: &mut _| {
            if extended {
                verdict(&wire_ext(&core, "alice", s, t, sql))
            } else {
                verdict(&tx_as(&core, "alice", s, t, sql))
            }
        };
        assert_eq!(go(&mut s, &mut t), texts(&["fresh"]), "{extended}");
        tx_ok(&core, &mut s, &mut t, "ROLLBACK TO a");
        assert_eq!(go(&mut s, &mut t), texts(&["public"]), "{extended}");
        tx_ok(&core, &mut s, &mut t, "ROLLBACK");
    }
}

/// 準備済みの書き込み文は Execute 時点の `search_path` に従い、列は Describe と一致する。
/// 同じ `operation_id` の再送は `search_path` が変わっても同じ文として扱う。
#[test]
fn prepared_write_follows_the_current_path_and_ledger_is_syntactic() {
    let (core, _g) = world("sql4530-dml-prepared", false);
    let mut s = session_for("alice");
    let sql = "UPDATE public.n SET ns = current_schema() WHERE id = 1 RETURNING current_schema()";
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
        let engine::sql::SqlOutcome::Returning(o) = outcome else {
            panic!("returning")
        };
        assert_eq!(o.result.columns, described, "{path}");
        let first = path.split(',').next().unwrap_or_default();
        assert_eq!(
            rows(&core, "SELECT ns FROM public.n WHERE id = 1"),
            texts(&[first])
        );
    }
    let keyed = "INSERT INTO n (id, ns) VALUES (30, 'k') RETURNING current_schema() \
                 USING OPERATION_ID 'sql4530-dml'";
    ok(&core, &mut s, keyed);
    // `search_path` が同じ再送（対照）と、変えた後の再送は同じ応答。違う文は別の応答。
    let same = run(&core, &mut s, keyed);
    run(&core, &mut s, "SET search_path TO public");
    assert_eq!(run(&core, &mut s, keyed), same);
    let other = run(
        &core,
        &mut s,
        "INSERT INTO n (id, ns) VALUES (31, 'other') RETURNING current_schema() \
         USING OPERATION_ID 'sql4530-dml'",
    );
    assert!(same.starts_with("23505|"), "{same}");
    assert_ne!(other, same);
}

/// 2 関数を含む書き込みは 1 回だけ実行する（行を `id` で絞る追記は、二重実行が値に現れる）。
#[test]
fn writes_are_not_repeated() {
    let (core, _g) = world("sql4530-dml-once", false);
    let mut s = alice(&core);
    let r = core
        .execute_sql_in_session(
            &ctx("alice"),
            &mut s,
            "UPDATE n SET ns = ns || current_schema() WHERE id = 1 RETURNING current_schema()",
        )
        .expect("update");
    let SqlOutcome::Returning(o) = r else {
        panic!("returning")
    };
    assert_eq!(o.rows_affected, 1);
    ok(
        &core,
        &mut s,
        "WITH x AS (UPDATE n SET ns = ns || current_schema() WHERE id > 3 \
         RETURNING current_schema()) SELECT ns FROM m WHERE ns = current_schema()",
    );
    ok(
        &core,
        &mut s,
        "INSERT INTO n (id, ns) VALUES (200, 'z') RETURNING current_schema()",
    );
    assert_eq!(
        rows(&core, BY_ID),
        texts(&["publics0", "s0", "NULL", "others0", "z"])
    );
}

/// 外側の文が 2 関数を使っても、トリガ本体の DML へは値を渡さない。本体の 2 関数は、外側の文の書き方に
/// 依らず同じ拒否になる。
// tracked: #4530
#[test]
fn trigger_bodies_do_not_see_the_outer_value() {
    for (i, (body, code)) in [
        (
            "UPDATE blog SET ns = current_schema() WHERE id = 1;",
            "42601|",
        ),
        ("DELETE FROM blog WHERE ns = current_schema();", "0A000|"),
    ]
    .into_iter()
    .enumerate()
    {
        let (core, _g) = world(&format!("sql4530-dml-trigger-{i}"), false);
        for q in [
            "CREATE TABLE blog (id BIGINT PRIMARY KEY, ns TEXT)",
            "INSERT INTO blog (id, ns) VALUES (1, 'x')",
            "CREATE TABLE s0.tr (id BIGINT PRIMARY KEY, ns TEXT)",
            "INSERT INTO s0.tr (id, ns) VALUES (1, 'a'), (2, 'b')",
        ] {
            auto(&core, "alice", q);
        }
        auto(
            &core,
            "alice",
            &format!(
                "CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN {body} RETURN NEW; END $$"
            ),
        );
        auto(
            &core,
            "alice",
            "CREATE TRIGGER g BEFORE UPDATE ON s0.tr FOR EACH ROW EXECUTE FUNCTION f()",
        );
        let mut s = alice(&core);
        for sql in [
            "UPDATE s0.tr SET ns = 'q' WHERE id = 1",
            "UPDATE s0.tr SET ns = current_schema() WHERE id = 2",
        ] {
            let r = run(&core, &mut s, sql);
            assert!(r.starts_with(code), "{body} {sql}: {r}");
            let mut t = core.new_session_transaction();
            tx_ok(&core, &mut s, &mut t, "BEGIN");
            let r = verdict(&tx_as(&core, "alice", &mut s, &mut t, sql));
            assert!(r.starts_with(code), "{body} {sql}: {r}");
            tx_ok(&core, &mut s, &mut t, "ROLLBACK");
        }
        assert_eq!(rows(&core, "SELECT ns FROM public.blog"), texts(&["x"]));
    }
}

/// 一時表への書き込みも、SCHEMA は永続側で解決する。
#[test]
fn temp_table_writes_resolve_on_the_permanent_side() {
    let (core, _g) = world("sql4530-dml-temp", false);
    let mut s = alice(&core);
    ok(
        &core,
        &mut s,
        "CREATE TEMP TABLE tmp (id BIGINT PRIMARY KEY, ns TEXT)",
    );
    ok(&core, &mut s, "INSERT INTO tmp (id, ns) VALUES (1, 'x')");
    let update = "UPDATE tmp SET ns = current_schema() WHERE id = 1 RETURNING ns";
    assert_eq!(run(&core, &mut s, update), texts(&["s0"]));
    let mut t = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut t, "BEGIN");
    assert_eq!(
        verdict(&tx_as(&core, "alice", &mut s, &mut t, update)),
        texts(&["s0"])
    );
    tx_ok(&core, &mut s, &mut t, "ROLLBACK");
}

/// alice の応答は他テナントの SCHEMA・表の有無で変わらず、他テナントの行も変わらない。
#[test]
fn other_tenants_do_not_change_the_responses() {
    let script = [
        "UPDATE n SET ns = current_schema() WHERE ns = ANY (current_schemas(true)) RETURNING ns",
        "INSERT INTO n (id, ns) VALUES (9, 'z') RETURNING current_schemas(true)",
        "DELETE FROM n WHERE ns = current_schema() RETURNING current_schema()",
        "SELECT current_schemas(false) FROM public.n FOR UPDATE",
        "UPDATE public.t SET body = current_schema() WHERE id = 1 RETURNING body",
        "DELETE FROM public.t WHERE body <> current_schema() RETURNING id",
        "UPDATE public.n SET ns = 'j' FROM public.m b WHERE n.id = b.id AND b.ns <> current_schema() \
         RETURNING n.id",
        "DELETE FROM public.n USING public.m b WHERE n.id = b.id \
         AND b.ns = ANY (current_schemas(true)) RETURNING n.id",
        "MERGE INTO public.n USING public.m b ON n.id = b.id AND n.ns = current_schema() \
         WHEN MATCHED THEN DELETE",
    ];
    let [alone, shared] = [false, true].map(|with_others| {
        let (core, g) = world(&format!("sql4530-dml-tenants-{with_others}"), with_others);
        let others =
            ["bob", "carol"].map(|t| read(&core, t, "SELECT id, body FROM public.t ORDER BY id"));
        let mut s = session_for("alice");
        run(&core, &mut s, "SET search_path TO s, bobonly, s0, public");
        let out: Vec<String> = script.iter().map(|q| run(&core, &mut s, q)).collect();
        for (t, before) in ["bob", "carol"].into_iter().zip(others) {
            assert_eq!(
                read(&core, t, "SELECT id, body FROM public.t ORDER BY id"),
                before,
                "{t}"
            );
        }
        drop(g);
        out
    });
    assert_eq!(alone, shared);
    for r in &shared {
        assert!(!r.contains("bobonly") && !r.contains('#'), "{r}");
    }
}

/// ビュー経由・述語のサブクエリ・`MERGE` の元・副文を読む主クエリでも、値は文の `search_path` に従う。
#[test]
fn view_subquery_merge_source_and_cte_main() {
    let (core, _g) = world("sql4530-dml-forms", false);
    auto(&core, "alice", "CREATE VIEW vw AS SELECT id, ns FROM n");
    let mut s = alice(&core);
    for (sql, want) in [
        (
            "UPDATE vw SET ns = current_schema() WHERE ns = current_schema() RETURNING current_schema()",
            texts(&["s0"]),
        ),
        (
            "DELETE FROM vw WHERE ns = current_schema() AND id = 2 RETURNING current_schema()",
            texts(&["s0"]),
        ),
        (
            "WITH x AS (UPDATE n SET ns = 'k' WHERE id > 3 RETURNING ns) \
             SELECT ns FROM x WHERE ns <> current_schema()",
            texts(&["k"]),
        ),
    ] {
        let parsed = core.parse_sql(sql).expect("parse");
        core.describe_parsed_in_session(&s, &parsed)
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
        assert_eq!(run(&core, &mut s, sql), want, "{sql}");
    }
    ok(
        &core,
        &mut s,
        "MERGE INTO public.n USING (SELECT id, current_schema() AS ns FROM public.m) b ON n.id = b.id \
         WHEN MATCHED THEN UPDATE SET ns = b.ns",
    );
    assert_eq!(rows(&core, BY_ID), texts(&["s0", "s0", "s0"]));
    ok(
        &core,
        &mut s,
        "DELETE FROM n WHERE id IN (SELECT id FROM public.n WHERE ns = current_schema())",
    );
    assert_eq!(rows(&core, BY_ID), "rows []");
}

/// 読み取りの側で開かない形は、書き込み側が 2 関数を使うかに依らず閉じる。
// tracked: #4530
#[test]
fn closed_read_shapes_stay_closed_inside_writes() {
    let (core, _g) = world("sql4530-dml-closed-read", false);
    auto(&core, "alice", "CREATE TABLE k (id BIGINT PRIMARY KEY)");
    let mut s = alice(&core);
    for returning in ["", " RETURNING id", " RETURNING current_schema()"] {
        let sql = format!(
            "INSERT INTO k (id) SELECT x FROM generate_series(1, 2) AS g(x) \
             WHERE current_schema() = 's0'{returning}"
        );
        let r = run(&core, &mut s, &sql);
        assert!(r.starts_with("0A000|"), "{sql}: {r}");
        // Describe（simple・拡張）も Execute と同じく拒否する。
        let parsed = core.parse_sql(&sql).expect("parse");
        let e = core
            .describe_parsed_in_session(&s, &parsed)
            .expect_err(&sql);
        assert_eq!(e.wire_code(), "0A000", "{sql}: {e}");
        let prepared = core.parse_sql_prepared(&sql).expect("prepare");
        let e = core
            .describe_prepared_in_session(&s, &prepared)
            .expect_err(&sql);
        assert_eq!(e.wire_code(), "0A000", "{sql}: {e}");
        let t = core.new_session_transaction();
        let e = core
            .describe_prepared_in_txn(&s, &t, &prepared)
            .expect_err(&sql);
        assert_eq!(e.wire_code(), "0A000", "{sql}: {e}");
    }
    assert_eq!(rows(&core, "SELECT id FROM public.k"), "rows []");
}

/// 残る拒否は固定の文言で閉じ、何も書かない。
// tracked: #4530
#[test]
fn remaining_forms_stay_closed() {
    let (core, _g) = world("sql4530-dml-closed", false);
    let mut s = alice(&core);
    for (sql, want) in [
        (
            "INSERT INTO n (id, ns) VALUES (9, current_schema())",
            "42601|unsupported SQL syntax: only built-in functions are allowed in a constant expression",
        ),
        // 分割実行は 2 関数を開かない（`SET` 側・`WHERE` 側・`DELETE`）。
        (
            "UPDATE public.n SET ns = current_schema() WHERE ns = 'nomatch' USING OPERATION_ID 'p1' PARTITIONED",
            "42601|unsupported SQL syntax: only built-in functions are allowed in a SET expression",
        ),
        (
            "UPDATE public.n SET ns = 'z' WHERE ns = current_schema() USING OPERATION_ID 'p2' PARTITIONED",
            "0A000|feature not supported: current_schema() is not supported in this context",
        ),
        (
            "DELETE FROM public.n WHERE ns = current_schema() USING OPERATION_ID 'p3' PARTITIONED",
            "0A000|feature not supported: current_schema() is not supported in this context",
        ),
    ] {
        assert_eq!(run(&core, &mut s, sql), want, "{sql}");
    }
    assert_eq!(
        rows(&core, BY_ID),
        texts(&["public", "s0", "NULL", "other"])
    );
}

/// 結合 DML の WHERE を 1 件ずつ試し、書いた行の `id`（昇順）を返す。書き込みは `ROLLBACK` で戻す。
fn hit_ids(core: &EngineCore, s: &mut SessionState, sql: &str) -> Vec<i64> {
    let mut t = core.new_session_transaction();
    tx_ok(core, s, &mut t, "BEGIN");
    let r = tx_as(core, "alice", s, &mut t, sql);
    let Ok(SqlOutcome::Returning(o)) = &r else {
        panic!("{sql}: {}", verdict(&r))
    };
    let mut out: Vec<i64> = o
        .result
        .rows
        .iter()
        .map(|row| match row.cells.first() {
            Some(cell) => format!("{cell:?}")
                .chars()
                .filter(char::is_ascii_digit)
                .collect::<String>()
                .parse()
                .expect("id"),
            None => panic!("{sql}: empty row"),
        })
        .collect();
    tx_ok(core, s, &mut t, "ROLLBACK");
    out.sort_unstable();
    out
}

/// 結合 DML の WHERE の葉。NULL の行は、否定の形でも対象にならない。
#[test]
fn joined_dml_where_accepts_schema_functions() {
    let (core, _g) = world("sql4530-dml-join-where", false);
    let mut s = alice(&core);
    let cases: &[(&str, &[i64])] = &[
        ("n.ns = current_schema()", &[2]),
        ("current_schema() = n.ns", &[2]),
        ("n.ns <> current_schema()", &[1, 4]),
        ("n.ns != current_schema()", &[1, 4]),
        ("current_schema() <> n.ns", &[1, 4]),
        ("NOT n.ns = current_schema()", &[1, 4]),
        ("NOT current_schema() = n.ns", &[1, 4]),
        ("NOT (n.ns <> current_schema())", &[2]),
        ("n.ns < current_schema()", &[1, 4]),
        ("current_schema() > n.ns", &[1, 4]),
        ("NOT n.ns < current_schema()", &[2]),
        ("n.ns >= current_schema()", &[2]),
        ("n.ns = ANY (current_schemas(false))", &[1, 2]),
        ("n.ns = SOME (current_schemas(false))", &[1, 2]),
        ("n.ns = (current_schemas(false))[2]", &[1]),
        ("(current_schemas(false))[1] = n.ns", &[2]),
        ("(current_schemas(false))[1] <> n.ns", &[1, 4]),
        ("NOT (current_schemas(false))[1] = n.ns", &[1, 4]),
        ("b.ns = current_schema()", &[2]),
        ("b.ns <> current_schema()", &[1, 4]),
        ("(n.ns = current_schema() OR b.ns = 'x')", &[2, 4]),
        ("NOT (n.ns = current_schema() OR b.ns = 'x')", &[1]),
    ];
    for (cond, want) in cases {
        for sql in [
            format!(
                "UPDATE public.n SET ns = 'z' FROM public.m b WHERE n.id = b.id AND {cond} \
                 RETURNING n.id"
            ),
            format!(
                "DELETE FROM public.n USING public.m b WHERE n.id = b.id AND {cond} RETURNING n.id"
            ),
            // 元が複数 relation の形。
            format!(
                "UPDATE public.n SET ns = 'z' FROM public.m b, public.m c \
                 WHERE n.id = b.id AND b.id = c.id AND {cond} RETURNING n.id"
            ),
            format!(
                "UPDATE public.n SET ns = 'z' FROM public.m b, public.m c \
                 WHERE n.id = c.id AND c.id = b.id AND {cond} RETURNING n.id"
            ),
        ] {
            assert_eq!(hit_ids(&core, &mut s, &sql), *want, "{sql}");
        }
    }
    // 値が NULL（該当 SCHEMA なし）なら、どの向きでも 0 行。
    run(&core, &mut s, "SET search_path TO nosuch");
    for cond in [
        "n.ns = current_schema()",
        "n.ns <> current_schema()",
        "NOT n.ns = current_schema()",
        "NOT n.ns < current_schema()",
    ] {
        let sql = format!(
            "DELETE FROM public.n USING public.m b WHERE n.id = b.id AND {cond} RETURNING n.id"
        );
        assert!(hit_ids(&core, &mut s, &sql).is_empty(), "{sql}");
    }
}

/// `ANY` の否定は `ALL` が要るので受理しない。`<>` は結合 DML の外へ広げない。何も書かない。
// tracked: #4530
#[test]
fn joined_dml_negated_any_stays_closed() {
    let (core, _g) = world("sql4530-dml-join-any", false);
    let mut s = alice(&core);
    let head = "DELETE FROM public.n USING public.m b WHERE n.id = b.id AND";
    for sql in [
        format!("{head} NOT (n.ns = ANY (current_schemas(false)))"),
        format!("{head} n.ns <> ANY (current_schemas(false))"),
        format!("{head} NOT (n.ns <> ANY (current_schemas(false)))"),
        format!("{head} n.ns = ALL (current_schemas(false))"),
        format!("{head} n.ns <> current_schema() AND current_schema() <> current_schema()"),
        "MERGE INTO public.n USING public.m b ON n.id = b.id AND n.ns <> current_schema() \
         WHEN MATCHED THEN DELETE"
            .to_string(),
        "MERGE INTO public.n USING public.m b ON n.id = b.id \
         WHEN MATCHED AND current_schema() <> n.ns THEN DELETE"
            .to_string(),
        "SELECT n.id FROM public.n JOIN public.m b ON n.id = b.id WHERE n.ns <> current_schema()"
            .to_string(),
    ] {
        let r = run(&core, &mut s, &sql);
        assert!(r.starts_with("42601|"), "{sql}: {r}");
    }
    assert_eq!(
        rows(&core, BY_ID),
        texts(&["public", "s0", "NULL", "other"])
    );
}

/// 結合 DML の `FROM` の中の `JOIN ... ON` の葉は、2 関数を受理しない。何も書かない。
// tracked: #4530
// intentional: docs/design/system-catalog-tenant-boundary.md
#[test]
fn joined_dml_from_join_on_leaf_stays_closed() {
    let (core, _g) = world("sql4530-dml-join-on-leaf", false);
    let mut s = alice(&core);
    let from = "public.m b JOIN public.m c ON b.id = c.id";
    // 対照: 2 関数でない葉を足した形は受理する（拒否は葉の中身による）。
    let control = format!(
        "DELETE FROM public.n USING {from} AND c.ns = 's0' WHERE n.id = b.id RETURNING n.id"
    );
    assert_eq!(hit_ids(&core, &mut s, &control), [2], "{control}");
    for leaf in [
        "c.ns = current_schema()",
        "current_schema() = c.ns",
        "c.ns = ANY (current_schemas(false))",
        "c.ns = (current_schemas(false))[1]",
    ] {
        for sql in [
            format!("UPDATE public.n SET ns = 'z' FROM {from} AND {leaf} WHERE n.id = b.id"),
            format!("DELETE FROM public.n USING {from} AND {leaf} WHERE n.id = b.id"),
        ] {
            let r = run(&core, &mut s, &sql);
            assert!(r.starts_with("42601|"), "{sql}: {r}");
        }
    }
    assert_eq!(
        rows(&core, BY_ID),
        texts(&["public", "s0", "NULL", "other"])
    );
}

#[test]
fn merge_conditions_accept_schema_functions() {
    for (i, (sql, want)) in [
        (
            "MERGE INTO public.n USING public.m b ON n.id = b.id AND n.ns = current_schema() \
             WHEN MATCHED THEN UPDATE SET ns = 'hit'",
            ["public", "hit", "NULL", "other"],
        ),
        (
            "MERGE INTO public.n USING public.m b ON n.id = b.id AND b.ns = ANY (current_schemas(false)) \
             WHEN MATCHED THEN UPDATE SET ns = 'hit'",
            ["hit", "hit", "NULL", "other"],
        ),
        (
            "MERGE INTO public.n USING public.m b ON n.id = b.id \
             WHEN MATCHED AND current_schema() = n.ns THEN UPDATE SET ns = 'hit'",
            ["public", "hit", "NULL", "other"],
        ),
        (
            "MERGE INTO public.n USING public.m b ON n.id = b.id \
             WHEN MATCHED AND b.ns = (current_schemas(false))[2] THEN UPDATE SET ns = 'hit'",
            ["hit", "s0", "NULL", "other"],
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let (core, _g) = world(&format!("sql4530-dml-merge-{i}"), false);
        let mut s = alice(&core);
        ok(&core, &mut s, sql);
        assert_eq!(rows(&core, BY_ID), texts(&want), "{sql}");
    }
    let (core, _g) = world("sql4530-dml-merge-insert", false);
    let mut s = alice(&core);
    auto(&core, "alice", "DELETE FROM n WHERE id > 1");
    ok(
        &core,
        &mut s,
        "MERGE INTO public.n USING public.m b ON n.id = b.id \
         WHEN NOT MATCHED AND b.ns = current_schema() THEN INSERT (id, ns) VALUES (b.id, 'new')",
    );
    assert_eq!(rows(&core, BY_ID), texts(&["public", "new"]));
}

/// 結合 DML の葉は、`$n`・`EXPLAIN`・未 commit の SCHEMA・台帳の再送と併せて使える。
#[test]
fn joined_dml_leaves_follow_path_and_parameters() {
    let (core, _g) = world("sql4530-dml-join-prep", false);
    let mut s = session_for("alice");
    let sql = "UPDATE public.n SET ns = 'z' FROM public.m b \
               WHERE n.id = b.id AND b.id = $1 AND b.ns = current_schema() RETURNING n.id";
    let prepared = core.parse_sql_prepared(sql).expect("parse");
    let described = core
        .describe_prepared_in_session(&s, &prepared)
        .expect("describe")
        .expect("columns");
    for (path, n) in [("public", 1), ("s0, public", 0)] {
        run(&core, &mut s, &format!("SET search_path TO {path}"));
        let parsed = core
            .bind_prepared(&prepared, &[Some(b"1".to_vec())])
            .expect("bind");
        let outcome = core
            .execute_parsed_in_session(&ctx("alice"), &mut s, &parsed)
            .expect("execute");
        let engine::sql::SqlOutcome::Returning(o) = outcome else {
            panic!("returning")
        };
        assert_eq!(o.result.columns, described, "{path}");
        assert_eq!(o.rows_affected, n, "{path}");
    }
    run(&core, &mut s, "SET search_path TO s0, public");
    ok(
        &core,
        &mut s,
        "EXPLAIN DELETE FROM public.n USING public.m b \
         WHERE n.id = b.id AND n.ns <> current_schema()",
    );
    assert_eq!(rows(&core, BY_ID), texts(&["z", "s0", "NULL", "other"]));

    let keyed = "UPDATE public.n SET ns = 'k' FROM public.m b \
                 WHERE n.id = b.id AND n.ns = current_schema() USING OPERATION_ID 'sql4530-join'";
    ok(&core, &mut s, keyed);
    let same = run(&core, &mut s, keyed);
    run(&core, &mut s, "SET search_path TO public");
    assert_eq!(run(&core, &mut s, keyed), same);

    let mut t = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut t, "BEGIN");
    tx_ok(&core, &mut s, &mut t, "SET search_path TO fresh, public");
    tx_ok(&core, &mut s, &mut t, "CREATE SCHEMA fresh");
    tx_ok(
        &core,
        &mut s,
        &mut t,
        "INSERT INTO public.m (id, ns) VALUES (50, 'fresh')",
    );
    tx_ok(
        &core,
        &mut s,
        &mut t,
        "INSERT INTO public.n (id, ns) VALUES (50, 'q')",
    );
    let update = "UPDATE public.n SET ns = 'seen' FROM public.m b \
                  WHERE n.id = b.id AND b.ns = current_schema() RETURNING n.ns";
    assert_eq!(
        verdict(&tx_as(&core, "alice", &mut s, &mut t, update)),
        texts(&["seen"])
    );
    tx_ok(&core, &mut s, &mut t, "ROLLBACK");
}

/// 結合 DML の葉を持つトリガ本体へも、外側の値は渡さない。
// tracked: #4530
#[test]
fn trigger_bodies_with_joined_leaves_stay_closed() {
    // 2 要素目は定義の可否。結合 `UPDATE` は定義でき発火で拒否、`MERGE` は定義の段で拒否する。
    for (i, (body, definable)) in [
        (
            "UPDATE blog SET ns = 'y' FROM m WHERE blog.id = m.id AND blog.ns = current_schema();",
            true,
        ),
        (
            "MERGE INTO blog USING m ON blog.id = m.id AND blog.ns = current_schema() \
             WHEN MATCHED THEN DELETE;",
            false,
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let (core, _g) = world(&format!("sql4530-dml-trigger-join-{i}"), false);
        for q in [
            "CREATE TABLE blog (id BIGINT PRIMARY KEY, ns TEXT)",
            "INSERT INTO blog (id, ns) VALUES (1, 's0')",
            "CREATE TABLE s0.tr (id BIGINT PRIMARY KEY, ns TEXT)",
            "INSERT INTO s0.tr (id, ns) VALUES (1, 'a')",
        ] {
            auto(&core, "alice", q);
        }
        let define = run(
            &core,
            &mut session_for("alice"),
            &format!(
                "CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN {body} RETURN NEW; END $$"
            ),
        );
        if !definable {
            assert!(define.starts_with("0A000|"), "{body}: {define}");
            continue;
        }
        assert!(define.starts_with("CreateFunction"), "{body}: {define}");
        auto(
            &core,
            "alice",
            "CREATE TRIGGER g BEFORE UPDATE ON s0.tr FOR EACH ROW EXECUTE FUNCTION f()",
        );
        let mut s = alice(&core);
        for sql in [
            "UPDATE s0.tr SET ns = 'q' WHERE id = 1",
            "UPDATE s0.tr SET ns = current_schema() WHERE id = 1",
        ] {
            let r = run(&core, &mut s, sql);
            assert!(
                r.starts_with("42601|") || r.starts_with("0A000|"),
                "{body} {sql}: {r}"
            );
        }
        assert_eq!(rows(&core, "SELECT ns FROM public.blog"), texts(&["s0"]));
    }
}
