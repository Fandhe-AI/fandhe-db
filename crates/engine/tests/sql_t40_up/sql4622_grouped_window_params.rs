//! 集計とウィンドウ関数を併用する文の `$n`（SQL-64・SQL-14・Issue #4622）。
//! `Describe(Statement)` は、ウィンドウ項目を除いた素の集計文と同じ結果になる。

use engine::core::EngineCore;
use engine::policy::PolicyContext;
use engine::sql::exec::{Cell, QueryResult};
use engine::sql::mode::SessionState;
use engine::sql::SqlOutcome;
use engine::storage::Visibility;

use crate::sql3737_txn_update_delete_triggers::ddl_session;
use crate::sql4533_srf_call_forms::{
    describe_statement, execute_prepared, open_typed, TYPED_COLUMNS,
};

const WINDOW: &str = "row_number() OVER (ORDER BY count(*))";

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn exec(core: &EngineCore, tenant: &str, sql: &str) {
    let mut session = SessionState::default();
    session.allow_ddl();
    core.execute_sql_in_session(&ctx(tenant), &mut session, sql)
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
}

fn literal(core: &EngineCore, sql: &str) -> QueryResult {
    match core.execute_sql_in_session(&ctx("alice"), &mut SessionState::default(), sql) {
        Ok(SqlOutcome::Query(r)) => r,
        other => panic!("{sql}: {other:?}"),
    }
}

/// `Parse`→`Describe`→`Bind`→`Execute`。Describe の列と実行結果を返す。
fn prepared(core: &EngineCore, sql: &str, values: &[&str]) -> (String, QueryResult) {
    let prepared = core
        .parse_sql_prepared(sql)
        .unwrap_or_else(|e| panic!("parse {sql}: {e}"));
    let mut session = SessionState::default();
    let described = core
        .describe_prepared_in_session(&session, &prepared)
        .unwrap_or_else(|e| panic!("describe {sql}: {e}"));
    let values: Vec<Option<Vec<u8>>> = values.iter().map(|v| Some(v.as_bytes().to_vec())).collect();
    let bound = core
        .bind_prepared_in_session(&session, &prepared, &values)
        .unwrap_or_else(|e| panic!("bind {sql}: {e}"));
    match core.execute_parsed_in_session(&ctx("alice"), &mut session, &bound) {
        Ok(SqlOutcome::Query(r)) => (format!("{:?}", described.expect("columns")), r),
        other => panic!("execute {sql}: {other:?}"),
    }
}

fn cells(r: &QueryResult) -> Vec<Vec<Cell>> {
    r.rows.iter().map(|row| row.cells.clone()).collect()
}

/// `$n` の文が、同じ値を直接書いた文と列・行ともに一致することを確かめる。
fn assert_matches_literal(core: &EngineCore, sql: &str, values: &[&str], inline: &str) {
    let expected = literal(core, inline);
    assert!(!expected.rows.is_empty(), "{inline}: no rows");
    let (described, got) = prepared(core, sql, values);
    assert_eq!(described, format!("{:?}", expected.columns), "{sql}");
    assert_eq!(
        format!("{:?}", got.columns),
        format!("{:?}", expected.columns),
        "{sql}"
    );
    assert_eq!(cells(&got), cells(&expected), "{sql}");
}

/// `open_typed` の表へ、同じ列型で値の違う行を足す。
fn add_rows(core: &EngineCore, tenant: &str, base: u32) {
    for (id, label, n) in [(base, "sad", "2.50"), (base + 1, "happy", "3.50")] {
        exec(
            core,
            tenant,
            &format!(
                "INSERT INTO p (id, e, u, d, ts, n, t) VALUES ({id}, '{label}', \
                 '550e8400-e29b-41d4-a716-44665544000{}', '2026-02-0{}', \
                 '2026-02-0{} 00:00:00', {n}, 'y{id}')",
                id % 10,
                id % 9 + 1,
                id % 9 + 1,
            ),
        );
    }
}

const E1: &str = "SELECT e, row_number() OVER (ORDER BY count(*)) FROM p";

#[test]
fn issue_form_describes_and_executes_like_the_inline_statement() {
    let (core, _g) = open_typed();
    add_rows(&core, "alice", 2);
    assert_matches_literal(
        &core,
        "SELECT e, row_number() OVER (ORDER BY count(*)) FROM p WHERE e = $1 GROUP BY e",
        &["happy"],
        "SELECT e, row_number() OVER (ORDER BY count(*)) FROM p WHERE e = 'happy' GROUP BY e",
    );
}

#[test]
fn typed_predicates_behave_like_the_plain_aggregate() {
    let (core, _g) = open_typed();
    let mut failures = Vec::new();
    let mut executed = 0usize;
    for (col, value) in TYPED_COLUMNS {
        for (pred, params) in [
            (format!("{col} = $1"), 1usize),
            (format!("{col} < $1"), 1),
            (format!("{col} > $1"), 1),
            (format!("{col} <> $1"), 1),
            (format!("{col} BETWEEN $1 AND $2"), 2),
            (format!("{col} = $1 AND id = $2"), 2),
            (format!("id = $1 AND {col} = $2"), 2),
            (format!("{col} IS DISTINCT FROM $1"), 1),
        ] {
            let values: Vec<&str> = if pred.contains("id = $2") {
                vec![value, "1"]
            } else if pred.starts_with("id = $1") {
                vec!["1", value]
            } else {
                vec![value; params]
            };
            let control = format!("SELECT t, count(*) FROM p WHERE {pred} GROUP BY t");
            let sql = format!("SELECT t, count(*), {WINDOW} FROM p WHERE {pred} GROUP BY t");
            let expected = describe_statement(&core, &control);
            let got = describe_statement(&core, &sql);
            if expected != got {
                failures.push(format!("{sql}: {got:?} != {expected:?}"));
                continue;
            }
            if got.is_ok() {
                let plain = execute_prepared(&core, &control, &values);
                let windowed = execute_prepared(&core, &sql, &values);
                if plain.is_ok() {
                    executed += 1;
                }
                if plain != windowed {
                    failures.push(format!("{sql} {values:?}: {windowed:?} != {plain:?}"));
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    assert!(executed > 0);
}

#[test]
fn bound_values_return_the_same_rows_as_inline_values() {
    let (core, _g) = open_typed();
    add_rows(&core, "alice", 2);
    for (col, op, value) in [
        ("e", "=", "happy"),
        ("e", "<>", "happy"),
        ("u", "=", "550e8400-e29b-41d4-a716-446655440000"),
        ("d", ">", "2026-01-02"),
        ("ts", ">", "2026-01-02 03:04:05"),
        ("n", ">", "1.50"),
        ("jb", "=", "{\"a\": 1}"),
    ] {
        assert_matches_literal(
            &core,
            &format!("SELECT t, {WINDOW} FROM p WHERE {col} {op} $1 GROUP BY t"),
            &[value],
            &format!("SELECT t, {WINDOW} FROM p WHERE {col} {op} '{value}' GROUP BY t"),
        );
    }
}

#[test]
fn several_and_reused_params_match_inline_values() {
    let (core, _g) = open_typed();
    add_rows(&core, "alice", 2);
    let uuid = "550e8400-e29b-41d4-a716-446655440000";
    for (pred, values, inline) in [
        (
            "e = $1 AND u = $2",
            vec!["happy", uuid],
            format!("e = 'happy' AND u = '{uuid}'"),
        ),
        (
            "e = $1 OR e = $1",
            vec!["sad"],
            "e = 'sad' OR e = 'sad'".to_string(),
        ),
        (
            "u = $2 AND e = $1",
            vec!["happy", uuid],
            format!("u = '{uuid}' AND e = 'happy'"),
        ),
    ] {
        assert_matches_literal(
            &core,
            &format!("{E1} WHERE {pred} GROUP BY e"),
            &values,
            &format!("{E1} WHERE {inline} GROUP BY e"),
        );
    }
}

/// 実リテラルと `$n` が混在しても、印は `$n` の位置にだけ掛かる。
#[test]
fn real_literals_next_to_params_match_inline_values() {
    let (core, _g) = open_typed();
    add_rows(&core, "alice", 2);
    let head = format!("SELECT e, {WINDOW} FROM p");
    let filtered = "count(*) FILTER (WHERE e = 'happy')";
    for sql in [
        format!("{head} WHERE e = 'happy' AND e = $1 GROUP BY e"),
        format!("{head} WHERE e = $1 AND e = 'happy' GROUP BY e"),
        format!("{head} WHERE e <> 'sad' AND e = $1 GROUP BY e"),
        format!("{head} WHERE (e = $1 OR e = 'sad') GROUP BY e"),
        format!("SELECT e, {filtered}, {WINDOW} FROM p WHERE e = $1 GROUP BY e"),
        format!("SELECT e, row_number() OVER (ORDER BY {filtered}) FROM p WHERE e = $1 GROUP BY e"),
        format!("SELECT e, sum({filtered}) OVER () FROM p WHERE e = $1 GROUP BY e"),
        format!("{head} WHERE e = $1 GROUP BY e HAVING {filtered} > 0"),
    ] {
        assert_matches_literal(&core, &sql, &["happy"], &sql.replace("$1", "'happy'"));
    }
}

#[test]
fn params_in_where_without_group_by_match_inline_values() {
    let (core, _g) = open_typed();
    add_rows(&core, "alice", 2);
    let head = format!("SELECT count(*), {WINDOW} FROM p");
    for sql in [
        format!("{head} WHERE e = $1"),
        format!("{head} WHERE e = $1 HAVING count(*) > 0"),
    ] {
        assert_matches_literal(&core, &sql, &["happy"], &sql.replace("$1", "'happy'"));
    }
}

// intentional: docs/design/wire-extended-query-param-binding.md
/// ダミー値の語彙照合の省略は `$n` の位置だけで、本文の不正な実リテラルは `Describe` でも拒否する。
#[test]
fn describe_still_checks_real_literals_next_to_params() {
    let (core, _g) = open_typed();
    let head = format!("SELECT e, {WINDOW} FROM p");
    let filtered = "count(*) FILTER (WHERE e = 'bogus')";
    for sql in [
        format!("{head} WHERE e = 'bogus' GROUP BY e"),
        format!("{head} WHERE e = 'bogus' AND e = $1 GROUP BY e"),
        format!("{head} WHERE e = $1 AND e = 'bogus' GROUP BY e"),
        format!("{head} WHERE e <> 'bogus' AND e = $1 GROUP BY e"),
        format!("{head} WHERE (e = $1 OR e = 'bogus') GROUP BY e"),
        format!("SELECT e, {filtered}, {WINDOW} FROM p WHERE e = $1 GROUP BY e"),
        format!("SELECT e, row_number() OVER (ORDER BY {filtered}) FROM p WHERE e = $1 GROUP BY e"),
        format!("SELECT e, sum({filtered}) OVER () FROM p WHERE e = $1 GROUP BY e"),
        format!("{head} WHERE e = $1 GROUP BY e HAVING {filtered} > 0"),
    ] {
        let prepared = core
            .parse_sql_prepared(&sql)
            .unwrap_or_else(|e| panic!("parse {sql}: {e}"));
        let err = core
            .describe_prepared_in_session(&SessionState::default(), &prepared)
            .expect_err(&sql);
        assert_eq!(err.wire_code(), "22P02", "{sql}");
    }
}

// intentional: docs/design/wire-extended-query-param-binding.md
/// `WHERE` 以外の `$n` は固定の文言で拒否する。
#[test]
fn params_outside_where_stay_rejected_with_a_fixed_message() {
    let (core, _g) = open_typed();
    let filtered = "count(*) FILTER (WHERE e = $2)";
    for sql in [
        format!("SELECT e, {WINDOW} FROM p GROUP BY e HAVING count(*) > $1"),
        format!("SELECT e, {WINDOW} FROM p GROUP BY e HAVING e = $1"),
        format!("SELECT e, {WINDOW} FROM p WHERE e = $1 GROUP BY e HAVING count(*) > $2"),
        format!("SELECT e, {WINDOW} FROM p WHERE e = $1 GROUP BY e HAVING {filtered} > 0"),
        format!("SELECT count(*), {WINDOW} FROM p WHERE e = $1 HAVING {filtered} > 0"),
        format!("SELECT count(*), {WINDOW} FROM p WHERE e = $1 HAVING (e = $2)"),
        format!("SELECT count(*), {WINDOW} FROM p HAVING (e = $1)"),
        // `WHERE` が `]` で終わる形。
        format!("SELECT count(*), {WINDOW} FROM p WHERE e = $1 AND ta = ARRAY[5,6] HAVING {filtered} > 0"),
        format!("SELECT count(*), {WINDOW} FROM p WHERE e = $1 AND ta @> ARRAY[5] HAVING {filtered} > 0"),
        // 名前付きウィンドウ（`OVER w`）で書いた形も同じく拒否する。
        format!(
            "SELECT count(*), row_number() OVER w FROM p WHERE e = $1 HAVING {filtered} > 0 \
             WINDOW w AS ()"
        ),
        "SELECT count(*), row_number() OVER w FROM p WHERE e = $1 HAVING (e = $2) \
         WINDOW w AS (ORDER BY id)"
            .to_string(),
        format!("SELECT e, {WINDOW} FROM p GROUP BY e LIMIT $1"),
        "SELECT e, ntile($1) OVER (ORDER BY e) FROM p GROUP BY e".to_string(),
        "SELECT e, count(*) FILTER (WHERE e = $1), row_number() OVER (ORDER BY e) \
         FROM p GROUP BY e"
            .to_string(),
    ] {
        let err = match core.parse_sql_prepared(&sql) {
            Ok(p) => panic!(
                "{sql}: parse accepted; describe: {:?}",
                core.describe_prepared_in_session(&SessionState::default(), &p)
                    .map_err(|e| e.to_string())
            ),
            Err(e) => e,
        };
        assert_eq!(err.wire_code(), "42601", "{sql}: {err}");
        assert!(
            err.to_string().contains("parameter placeholder"),
            "{sql}: {err}"
        );
    }
}

#[test]
fn describe_inside_an_explicit_transaction() {
    let (core, _g) = open_typed();
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    core.execute_sql_in_txn(&ctx("alice"), &mut session, &mut txn, "BEGIN")
        .expect("begin");
    let sql = format!("SELECT e, {WINDOW} FROM p WHERE e = $1 GROUP BY e");
    let prepared = core
        .parse_sql_prepared_with_declared_in_txn(&session, &txn, &sql, &[])
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
    let columns = core
        .describe_prepared_in_txn(&session, &txn, &prepared)
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
    assert_eq!(columns.map(|c| c.len()), Some(2), "{sql}");
}

// intentional: docs/design/wire-extended-query-param-binding.md
/// ビューの述語が前に足される形は受理しないので、`$n` の位置の印が実リテラルへずれない。
#[test]
fn a_view_is_not_accepted_as_the_input() {
    let (core, _g) = open_typed();
    exec(
        &core,
        "alice",
        "CREATE VIEW pv AS SELECT * FROM p WHERE t = 'x' AND e <> 'sad'",
    );
    let sql = format!("SELECT e, {WINDOW} FROM pv WHERE e = 'bogus' AND t = $1 GROUP BY e");
    assert_eq!(
        describe_statement(&core, &sql),
        Err(("parse", "42601")),
        "{sql}"
    );
}

#[test]
fn other_tenant_rows_never_change_results() {
    let (core, _g) = open_typed();
    add_rows(&core, "alice", 2);
    let sql = format!("SELECT e, count(*), {WINDOW} FROM p WHERE e = $1 GROUP BY e");
    let inline = format!("SELECT e, count(*), {WINDOW} FROM p WHERE e = 'happy' GROUP BY e");
    let before = cells(&literal(&core, &inline));
    let bad =
        |core: &EngineCore| execute_prepared(core, &sql, &["bogus"]).expect_err("unknown label");
    let bad_before = bad(&core);
    add_rows(&core, "bob", 20);
    assert_matches_literal(&core, &sql, &["happy"], &inline);
    assert_eq!(cells(&literal(&core, &inline)), before);
    assert_eq!(bad(&core), bad_before);
}
