//! `array_upper` と、組み込みの `generate_series` を使う pgjdbc の形（SQL-67・TABLE-35 のポインタ。親 #3562）。
//!
//! 検証する契約: 系列の引数は副作用の無い組み込みだけ／派生表は単独でも JOIN の入力でも PostgreSQL 17 と
//! 同じ行・列名になる／行数上限は評価後の引数に `54000`／未対応の形は固定の拒否／他テナントの有無で応答が
//! 変わらない。

use std::sync::Arc;

use engine::core::EngineCore;
use engine::sql::mode::SessionState;
use engine::wasm_udf::{WasmUdfBackend, WasmUdfError};

use crate::sql3748_common::{auto, base_world, ctx, session_for, tx_as, tx_ok, verdict, wire_ext};

/// pgjdbc の `TypeInfoCache` の派生表と同じ形（カタログの表を除く）。
const SERIES: &str = "(SELECT s.r, (ARRAY['public','s0'])[s.r] AS nspname \
     FROM generate_series(1, array_upper(ARRAY['public','s0'],1)) AS s(r))";

fn run(core: &EngineCore, s: &mut SessionState, sql: &str) -> String {
    verdict(&core.execute_sql_in_session(&ctx("alice"), s, sql))
}

fn world(label: &str, with_others: bool) -> (EngineCore, crate::temp_db::CleanupGuard) {
    let (core, g) = base_world(label, with_others);
    for q in [
        "CREATE TABLE ns (id BIGINT PRIMARY KEY, nspname TEXT)",
        "INSERT INTO ns (id, nspname) VALUES (1, 'public'), (2, 's0'), (3, 'other')",
    ] {
        auto(&core, "alice", q);
    }
    (core, g)
}

/// `rows [[..], ..]` の期待文字列を整数の行から作る（`None` は NULL）。
fn int_rows(rows: &[&[Option<i64>]]) -> String {
    let body: Vec<String> = rows
        .iter()
        .map(|r| {
            let cells: Vec<String> = r
                .iter()
                .map(|c| match c {
                    Some(v) => format!("SignedInteger({v})"),
                    None => "Null".to_string(),
                })
                .collect();
            format!("[{}]", cells.join(", "))
        })
        .collect();
    format!("rows [{}]", body.join(", "))
}

#[test]
fn series_bounds_follow_the_evaluated_arguments() {
    let (core, _g) = world("sql4532-args", false);
    let mut s = session_for("alice");
    let mut q = |sql: &str| run(&core, &mut s, sql);
    assert_eq!(
        q("SELECT * FROM generate_series(1, array_upper(ARRAY[7,8],1))"),
        int_rows(&[&[Some(1)], &[Some(2)]])
    );
    for empty in [
        "SELECT * FROM generate_series(1, array_upper(ARRAY[]::int[],1))",
        "SELECT * FROM generate_series(1, array_upper(NULL::int[],1))",
        "SELECT * FROM generate_series(1, array_upper(ARRAY[1],2))",
    ] {
        assert_eq!(q(empty), "rows []", "{empty}");
    }
    assert!(
        q("SELECT * FROM generate_series(1, 100000000 + array_upper(ARRAY[1],1))")
            .starts_with("54000|")
    );
    // 引数に直接置いた配列定数は分割の誤りで別の意味にならない。
    assert!(q("SELECT * FROM generate_series(1, ARRAY[1,2])").starts_with("42601|"));
}

/// 呼ばれないことを前提にした WASM UDF の代役。
#[derive(Debug)]
struct UnusedWasm;

impl WasmUdfBackend for UnusedWasm {
    fn call_vector_scalar(&self, _v: &[f32], _scalar: f64) -> Result<f64, WasmUdfError> {
        panic!("a rejected series argument must not call the function")
    }
}

const ARG_CALL: &str =
    "0A000|feature not supported: a function call as an argument of a function in FROM is not supported";

/// 引数の UDF・採番・設定の書き換えは起動せずに拒否する。
// intentional: docs/design/system-catalog-tenant-boundary.md
#[test]
fn side_effecting_and_user_functions_stay_rejected_as_series_arguments() {
    let (core, _g) = world("sql4532-udf", false);
    let mut s = session_for("alice");
    for q in [
        "CREATE SEQUENCE sq",
        "CREATE FUNCTION dudf(x) AS x + 1",
        "CREATE FUNCTION rf() RETURNS int LANGUAGE sql AS $$SELECT 4$$",
        // 引数の型をそのまま返す UDF は型検査を通るので、呼び出しの拒否だけが起動を止める。
        "CREATE FUNCTION idf(x) AS x",
    ] {
        let out = run(&core, &mut s, q);
        assert!(!out.contains('|'), "{q}: {out}");
    }
    s.register_wasm_udf("wfn", Arc::new(UnusedWasm))
        .expect("register wasm udf");
    for expr in [
        "dudf(1)",
        "idf(array_upper(ARRAY[1],1))",
        "rf()",
        "wfn('[1,0]', 1)",
    ] {
        for sql in [
            format!("SELECT * FROM generate_series(1, {expr})"),
            format!("SELECT * FROM (SELECT * FROM generate_series(1, {expr})) AS r"),
        ] {
            assert_eq!(run(&core, &mut s, &sql), ARG_CALL, "{sql}");
        }
    }
    for expr in [
        "nextval('sq')::int",
        "currval('sq')::int",
        "setval('sq', 3)::int",
        "lastval()::int",
        "array_upper(current_schemas(true),1)",
    ] {
        for sql in [
            format!("SELECT * FROM generate_series(1, {expr})"),
            format!("SELECT * FROM (SELECT * FROM generate_series(1, {expr})) AS r"),
        ] {
            assert!(run(&core, &mut s, &sql).starts_with("0A000|"), "{sql}");
        }
    }
    assert!(run(
        &core,
        &mut s,
        "SELECT * FROM generate_series(1, set_config('TimeZone','UTC',false)::int)"
    )
    .starts_with("42883|"));
    // 拒否した呼び出しは採番を進めない。
    assert_eq!(
        run(&core, &mut s, "SELECT nextval('sq')"),
        int_rows(&[&[Some(1)]])
    );
}

#[test]
fn derived_table_over_a_series_returns_pg_rows() {
    let (core, _g) = world("sql4532-derived", false);
    let mut s = session_for("alice");
    let mut q = |sql: String| run(&core, &mut s, &sql);
    assert_eq!(
        q(format!("SELECT * FROM {SERIES} AS r")),
        "rows [[SignedInteger(1), Text(\"public\")], [SignedInteger(2), Text(\"s0\")]]"
    );
    assert_eq!(
        q(format!("SELECT r.nspname FROM {SERIES} AS r WHERE r > 1")),
        "rows [[Text(\"s0\")]]"
    );
    assert_eq!(
        q(format!(
            "SELECT * FROM {SERIES} AS r(a, b) ORDER BY a DESC LIMIT 1"
        )),
        "rows [[SignedInteger(2), Text(\"s0\")]]"
    );
    assert_eq!(
        q("SELECT * FROM (SELECT * FROM generate_series(1, 2) WITH ORDINALITY) AS r".into()),
        int_rows(&[&[Some(1), Some(1)], &[Some(2), Some(2)]])
    );
    assert_eq!(
        q("SELECT * FROM (SELECT * FROM generate_series(1, 0) AS s(r)) AS r".into()),
        "rows []"
    );
    assert!(
        q("SELECT * FROM (SELECT x.r FROM generate_series(1, 2) AS s(r)) AS r".into())
            .starts_with("42P01|")
    );
    assert!(
        q("SELECT * FROM (SELECT r FROM generate_series(1, 2, 0) AS s(r)) AS r".into())
            .starts_with("22023|")
    );
}

#[test]
fn derived_table_over_a_series_joins_like_pg() {
    let (core, _g) = world("sql4532-join", false);
    let mut s = session_for("alice");
    let mut q = |sql: String| run(&core, &mut s, &sql);
    let matched = int_rows(&[&[Some(1), Some(1)], &[Some(2), Some(2)]]);
    assert_eq!(
        q(format!(
            "SELECT ns.id, r.r FROM ns JOIN {SERIES} AS r USING (nspname)"
        )),
        matched
    );
    assert_eq!(
        q(format!(
            "SELECT ns.id, r.r FROM ns JOIN {SERIES} AS r ON ns.nspname = r.nspname \
             ORDER BY r.r DESC LIMIT 5"
        )),
        int_rows(&[&[Some(2), Some(2)], &[Some(1), Some(1)]])
    );
    assert_eq!(
        q(format!(
            "SELECT ns.id, r.r FROM ns LEFT JOIN {SERIES} AS r ON ns.nspname = r.nspname"
        )),
        int_rows(&[&[Some(1), Some(1)], &[Some(2), Some(2)], &[Some(3), None]])
    );
    assert_eq!(
        q(format!(
            "SELECT a.r, b.r FROM {SERIES} AS a CROSS JOIN {SERIES} AS b"
        )),
        int_rows(&[
            &[Some(1), Some(1)],
            &[Some(1), Some(2)],
            &[Some(2), Some(1)],
            &[Some(2), Some(2)]
        ])
    );
    assert_eq!(
        q(format!(
            "WITH w AS (SELECT id, nspname FROM ns) SELECT w.id, r.r FROM w \
             JOIN {SERIES} AS r USING (nspname)"
        )),
        matched
    );
    assert_eq!(
        q(
            "SELECT ns.id FROM ns JOIN (SELECT * FROM generate_series(1, 0) AS s(r)) AS r \
           ON r.r = ns.id"
                .into()
        ),
        "rows []"
    );
    assert!(q(
        "SELECT ns.id FROM ns JOIN (SELECT r FROM generate_series(1, 1000000000) \
                AS s(r)) AS r ON r.r = ns.id"
            .into()
    )
    .starts_with("54000|"));
}

#[test]
fn describe_and_extended_protocol_match_execute() {
    let (core, _g) = world("sql4532-ext", false);
    let mut s = session_for("alice");
    let mut t = core.new_session_transaction();
    for sql in [
        format!("SELECT * FROM {SERIES} AS r"),
        format!("SELECT ns.id, r.r FROM ns JOIN {SERIES} AS r USING (nspname)"),
    ] {
        let simple = run(&core, &mut s, &sql);
        let extended = verdict(&wire_ext(&core, "alice", &mut s, &mut t, &sql));
        assert!(simple.starts_with("rows"), "{sql}: {simple}");
        assert_eq!(extended, simple, "{sql}");
    }
}

const NARROW_JOIN: &str = "0A000|feature not supported: only a constant projection over \
     generate_series is supported in a JOIN input";

/// JOIN の入力の系列の派生表は、系列の列・序数列・定数配列の添字だけを受理する。
#[test]
fn constant_projections_over_a_series_are_accepted_as_join_inputs() {
    let (core, _g) = world("sql4532-narrow-ok", false);
    let mut s = session_for("alice");
    let pairs = int_rows(&[&[Some(1), Some(10)], &[Some(2), Some(20)]]);
    for body in [
        "SELECT s.r, (ARRAY[10,20]::int[])[s.r] AS v FROM generate_series(1, 2) AS s(r)",
        "SELECT r, (ARRAY['10','20']::int[])[r] FROM generate_series(+1, \
         array_upper(ARRAY['a',NULL]::text[], 1), 1) AS s(r)",
    ] {
        let sql = format!(
            "SELECT x.r, x.v FROM ns JOIN ({body}) AS x(r, v) ON ns.id = x.r ORDER BY x.r LIMIT 5"
        );
        assert_eq!(run(&core, &mut s, &sql), pairs, "{sql}");
    }
    for body in [
        "SELECT * FROM generate_series(1, 2) WITH ORDINALITY",
        "SELECT s.* FROM generate_series(1, 2) WITH ORDINALITY AS s(r, o)",
        "SELECT o, r FROM generate_series(1, 2) WITH ORDINALITY AS s(r, o)",
    ] {
        let sql = format!(
            "SELECT x.a, x.b FROM ns JOIN ({body}) AS x(a, b) ON ns.id = x.a ORDER BY x.a LIMIT 5"
        );
        assert_eq!(
            run(&core, &mut s, &sql),
            int_rows(&[&[Some(1), Some(1)], &[Some(2), Some(2)]]),
            "{sql}"
        );
    }
    let sql = "SELECT x.r, x.t FROM ns JOIN (SELECT s.r, (ARRAY['a','b'])[2] AS t \
               FROM generate_series(1, 1) AS s(r)) AS x ON ns.id = x.r";
    assert_eq!(
        run(&core, &mut s, sql),
        "rows [[SignedInteger(1), Text(\"b\")]]"
    );
}

/// JOIN の入力の系列の派生表は、必要量が行を作る前に決まらない形を固定の `0A000` にする。
/// 簡易・拡張の両プロトコルで同じ応答になる。
// tracked: #4532
#[test]
fn other_forms_of_a_series_join_input_stay_unsupported() {
    let (core, _g) = world("sql4532-narrow", false);
    let mut s = session_for("alice");
    let mut t = core.new_session_transaction();
    let series = "FROM generate_series(1, 2) AS s(r)";
    let bodies = [
        format!("SELECT s.r {series} WHERE s.r > 1"),
        format!("SELECT DISTINCT s.r {series}"),
        format!("SELECT s.r, count(*) AS n {series} GROUP BY s.r"),
        format!("SELECT count(*) AS r {series}"),
        format!("SELECT max(s.r) AS r {series}"),
        format!("SELECT s.r, count(*) OVER () AS n {series}"),
        format!("SELECT s.r {series} ORDER BY s.r"),
        format!("SELECT s.r {series} LIMIT 1"),
        format!("SELECT s.r {series} OFFSET 1"),
        format!("SELECT s.r + 1 AS r {series}"),
        format!("SELECT upper('a') AS t, s.r {series}"),
        format!("SELECT ARRAY[s.r] AS a, s.r {series}"),
        format!("SELECT (ARRAY[upper('a')])[1] AS t, s.r {series}"),
        format!("SELECT (ARRAY['a']::varchar(9)[])[1] AS t, s.r {series}"),
        format!("SELECT (ARRAY['a'])[s.r + 0] AS t, s.r {series}"),
        "SELECT s.r FROM generate_series(1, 1 + 1) AS s(r)".to_string(),
        "SELECT s.r FROM generate_series(1, NULL) AS s(r)".to_string(),
        "SELECT s.r FROM generate_series(1, abs(2)) AS s(r)".to_string(),
        "SELECT s.r FROM generate_series(1, array_upper(ARRAY[upper('a')], 1)) AS s(r)".to_string(),
        "SELECT s.r FROM generate_series(1, array_upper(ARRAY[1], 0 + 1)) AS s(r)".to_string(),
    ];
    for body in &bodies {
        let sql = format!("SELECT ns.id FROM ns JOIN ({body}) AS x ON ns.id = x.r");
        assert_eq!(run(&core, &mut s, &sql), NARROW_JOIN, "{sql}");
        assert_eq!(
            verdict(&wire_ext(&core, "alice", &mut s, &mut t, &sql)),
            NARROW_JOIN,
            "{sql}"
        );
        // Describe（実行前の列の導出）も同じ拒否になる。
        let err = core
            .parse_sql_prepared(&sql)
            .map(|_| ())
            .expect_err("rejected at describe");
        assert_eq!(err.wire_code(), "0A000", "{sql}");
    }
}

/// DDL を積んだ Tx では、JOIN の入力は読める。単独の派生表は、最上位の `generate_series` と同じ固定の拒否。
// tracked: #3533
#[test]
fn series_derived_table_inside_a_transaction_with_ddl() {
    let (core, _g) = world("sql4532-txn", false);
    for (sql, expected) in [
        (
            format!("SELECT ns.id, r.r FROM ns JOIN {SERIES} AS r USING (nspname)"),
            int_rows(&[&[Some(1), Some(1)], &[Some(2), Some(2)]]),
        ),
        (format!("SELECT * FROM {SERIES} AS r"), "0A000|".to_string()),
        (
            "SELECT * FROM generate_series(1, 2)".to_string(),
            "0A000|".to_string(),
        ),
    ] {
        let mut s = session_for("alice");
        let mut t = core.new_session_transaction();
        tx_ok(&core, &mut s, &mut t, "BEGIN");
        tx_ok(&core, &mut s, &mut t, "CREATE SCHEMA s1");
        let out = verdict(&tx_as(&core, "alice", &mut s, &mut t, &sql));
        assert!(out.starts_with(&expected), "{sql}: {out}");
        tx_ok(&core, &mut s, &mut t, "ROLLBACK");
    }
}

/// 系列の派生表が通らない文脈は、書き込みをせずに拒否する。
// tracked: #3534
#[test]
fn contexts_without_series_support_stay_unsupported() {
    let (core, _g) = world("sql4532-closed", false);
    let mut s = session_for("alice");
    for (sql, code) in [
        (format!("EXPLAIN SELECT * FROM {SERIES} AS r"), "42601"),
        (
            format!("EXPLAIN SELECT ns.id FROM ns JOIN {SERIES} AS r USING (nspname)"),
            "0A000",
        ),
        (
            format!("CREATE VIEW vw AS SELECT * FROM {SERIES} AS r"),
            "42601",
        ),
        (
            format!("CREATE TABLE ct AS SELECT * FROM {SERIES} AS r"),
            "42601",
        ),
        (
            format!("DECLARE c CURSOR FOR SELECT * FROM {SERIES} AS r"),
            "42601",
        ),
        (
            format!("SELECT * FROM ns WHERE id IN (SELECT r FROM {SERIES} AS r)"),
            "42601",
        ),
        (
            format!("WITH w AS (SELECT * FROM {SERIES} AS r) SELECT * FROM w"),
            "42601",
        ),
    ] {
        let out = run(&core, &mut s, &sql);
        assert!(out.starts_with(&format!("{code}|")), "{sql}: {out}");
    }
}

/// pgjdbc の原文に残る形（JOIN を本文に持つ派生表・派生表を含む文の `$n`・派生表の中の
/// `current_schemas`）は受理していない。
// tracked: #4532
#[test]
fn join_bodies_and_parameters_stay_unsupported() {
    let (core, _g) = world("sql4532-remaining", false);
    let mut s = session_for("alice");
    let out = run(
        &core,
        &mut s,
        "SELECT * FROM ns LEFT JOIN (SELECT a.id FROM ns AS a JOIN ns AS b USING (id)) AS d ON true",
    );
    assert!(out.starts_with("42601|"), "{out}");
    let out = run(
        &core,
        &mut s,
        "SELECT * FROM (SELECT current_schemas(true) FROM generate_series(1, 2)) AS r",
    );
    assert!(out.starts_with("0A000|"), "{out}");
    let err = core
        .parse_sql_prepared(&format!("SELECT * FROM {SERIES} AS r WHERE r = $1"))
        .map(|_| ())
        .expect_err("$n with a derived table");
    assert_eq!(err.wire_code(), "42601");
}

/// 他テナントの行・同名の関数の有無で、結果も拒否も変わらない。
#[test]
fn other_tenants_do_not_change_the_response() {
    let observe = |core: &EngineCore| {
        let mut s = session_for("alice");
        [
            format!("SELECT * FROM {SERIES} AS r"),
            format!("SELECT ns.id, r.r FROM ns JOIN {SERIES} AS r USING (nspname)"),
            "SELECT * FROM generate_series(1, nosuch())".to_string(),
        ]
        .iter()
        .map(|q| run(core, &mut s, q))
        .collect::<Vec<_>>()
    };
    let (alone, _g1) = world("sql4532-alone", false);
    let (shared, _g2) = world("sql4532-shared", true);
    for q in [
        "CREATE FUNCTION nosuch() RETURNS int LANGUAGE sql AS $$SELECT 1$$",
        "CREATE FUNCTION generate_series(a int, b int) RETURNS SETOF int LANGUAGE sql AS $$SELECT 9$$",
    ] {
        auto(&shared, "bob", q);
    }
    assert_eq!(observe(&shared), observe(&alone));
}

fn lateral_world(label: &str, with_others: bool) -> (EngineCore, crate::temp_db::CleanupGuard) {
    let (core, g) = world(label, with_others);
    for q in [
        "CREATE TABLE d (id BIGINT PRIMARY KEY, arr TEXT[], name TEXT)",
        "INSERT INTO d (id, arr, name) VALUES (1, ARRAY['a','b'], 'x'), (2, '{}', 'y'), (3, NULL, 'z')",
    ] {
        auto(&core, "alice", q);
    }
    if with_others {
        // 他テナントの同名の関数は、LATERAL の系列の受理を変えない。
        auto(
            &core,
            "bob",
            "CREATE FUNCTION generate_series(a int, b int) RETURNS SETOF int LANGUAGE sql \
             AS $$SELECT 9$$",
        );
        auto(
            &core,
            "bob",
            "INSERT INTO d (id, arr, name) VALUES (9, ARRAY['p','q','r'], 'bob')",
        );
    }
    (core, g)
}

const UPPER: &str = "generate_series(1, array_upper(d.arr, 1)) AS s(r)";

#[test]
fn lateral_series_over_an_array_column_matches_pg() {
    let (core, _g) = lateral_world("sql4532-lateral", false);
    let mut s = session_for("alice");
    let mut q = |sql: String| run(&core, &mut s, &sql);
    let inner = int_rows(&[&[Some(1), Some(1)], &[Some(1), Some(2)]]);
    for sql in [
        format!("SELECT d.id, s.r FROM d, LATERAL {UPPER}"),
        format!("SELECT d.id, s.r FROM d CROSS JOIN LATERAL {UPPER}"),
        format!("SELECT d.id, s.r FROM d JOIN LATERAL {UPPER} ON true"),
    ] {
        assert_eq!(q(sql.clone()), inner, "{sql}");
    }
    assert_eq!(
        q(format!(
            "SELECT d.id, s.r FROM d LEFT JOIN LATERAL {UPPER} ON true"
        )),
        int_rows(&[
            &[Some(1), Some(1)],
            &[Some(1), Some(2)],
            &[Some(2), None],
            &[Some(3), None]
        ])
    );
    assert_eq!(
        q(
            "SELECT d.id, s.r, s.o FROM d, LATERAL generate_series(2, array_upper(arr, 1)) \
           WITH ORDINALITY AS s(r, o)"
                .into()
        ),
        int_rows(&[&[Some(1), Some(2), Some(1)]])
    );
    assert_eq!(
        q(
            "SELECT s.r FROM d, LATERAL generate_series(2, array_upper(d.arr, 1), -1) AS s(r)"
                .into()
        ),
        int_rows(&[&[Some(2)]])
    );
    assert_eq!(
        q("SELECT s.r FROM d, LATERAL generate_series(1, array_upper(d.arr, 2)) AS s(r)".into()),
        "rows []"
    );
    assert!(q(
        "SELECT s.r FROM d, LATERAL generate_series(1, array_upper(d.arr, 1), 0) AS s(r)".into()
    )
    .starts_with("22023|"));
    assert!(q(
        "SELECT s.r FROM d, LATERAL generate_series(-2000000000, array_upper(d.arr, 1)) AS s(r)"
            .into()
    )
    .starts_with("54000|"));
    assert!(q(
        "SELECT s.r FROM d, LATERAL generate_series(1, array_upper(d.name, 1)) AS s(r)".into()
    )
    .starts_with("42883|"));
    assert!(q(format!(
        "SELECT s.r FROM d RIGHT JOIN LATERAL {UPPER} ON true"
    ))
    .starts_with("42P10|"));
}

/// 多次元の配列列は、次元ごとの長さを返す（空配列・`NULL`・範囲外の次元は `NULL`・0 行）。
#[test]
fn array_upper_over_a_multidimensional_column_follows_each_dimension() {
    let (core, _g) = world("sql4532-multidim", false);
    for q in [
        "CREATE TABLE md (id BIGINT PRIMARY KEY, m INTEGER[][])",
        "INSERT INTO md (id, m) VALUES (1, '{{1,2,3},{4,5,6}}'), (2, '{}'), (3, NULL)",
    ] {
        auto(&core, "alice", q);
    }
    let mut s = session_for("alice");
    let mut q = |sql: &str| run(&core, &mut s, sql);
    for (id, want) in [
        (1, [Some(2), Some(3), None]),
        (2, [None, None, None]),
        (3, [None, None, None]),
    ] {
        let sql = format!(
            "SELECT array_upper(m,1), array_upper(m,2), array_upper(m,3) FROM md \
             WHERE id = {id} LIMIT 1"
        );
        assert_eq!(q(&sql), int_rows(&[&want]), "{sql}");
    }
    assert_eq!(
        q("SELECT t.id, s.r FROM md AS t, LATERAL generate_series(1, array_upper(t.m, 2)) AS s(r)"),
        int_rows(&[
            &[Some(1), Some(1)],
            &[Some(1), Some(2)],
            &[Some(1), Some(3)]
        ])
    );
}

#[test]
fn lateral_series_describe_matches_execute_and_ignores_other_tenants_rows() {
    let observe = |core: &EngineCore| {
        let mut s = session_for("alice");
        let mut t = core.new_session_transaction();
        let sql = format!("SELECT d.id, s.r FROM d LEFT JOIN LATERAL {UPPER} ON true");
        let simple = run(core, &mut s, &sql);
        assert_eq!(
            verdict(&wire_ext(core, "alice", &mut s, &mut t, &sql)),
            simple
        );
        simple
    };
    let (alone, _g1) = lateral_world("sql4532-lat-alone", false);
    let (shared, _g2) = lateral_world("sql4532-lat-shared", true);
    assert_eq!(observe(&shared), observe(&alone));
}

/// LATERAL の系列は、定数と左側の配列列の `array_upper` の組だけを受理する。
// tracked: #3534
#[test]
fn other_lateral_series_forms_stay_unsupported() {
    let (core, _g) = lateral_world("sql4532-lat-closed", false);
    let mut s = session_for("alice");
    for (sql, code) in [
        ("SELECT s.r FROM d, LATERAL generate_series(1, d.id) AS s(r)", "0A000"),
        ("SELECT s.r FROM d, LATERAL generate_series(1, 2) AS s(r)", "0A000"),
        (
            "SELECT s.r FROM d, LATERAL generate_series(1, array_length(d.arr, 1)) AS s(r)",
            "0A000",
        ),
        ("SELECT s.r FROM d, LATERAL generate_series(1, array_upper(d.arr, 1))", "0A000"),
        ("SELECT s.r FROM d, LATERAL generate_series(1, array_upper(1, 1)) AS s(r)", "0A000"),
        ("SELECT s.r FROM d, generate_series(1, array_upper(d.arr, 1)) AS s(r)", "42601"),
        (
            "EXPLAIN SELECT s.r FROM d, LATERAL generate_series(1, array_upper(d.arr, 1)) AS s(r)",
            "0A000",
        ),
        (
            "CREATE VIEW v AS SELECT d.id FROM d, LATERAL generate_series(1, array_upper(d.arr, 1)) AS s(r)",
            "42601",
        ),
    ] {
        let out = run(&core, &mut s, sql);
        assert!(out.starts_with(&format!("{code}|")), "{sql}: {out}");
    }
    // 第 1 引数が列参照でなければ、系列の固定文言で拒否する。
    let out = run(
        &core,
        &mut s,
        "SELECT s.r FROM d, LATERAL generate_series(1, array_upper(1, 1)) AS s(r)",
    );
    assert_eq!(
        out,
        "0A000|feature not supported: LATERAL generate_series supports only \
         (integer, array_upper(column, integer) [, integer])"
    );
}

/// 系列の引数の `array_upper` は `INSERT ... SELECT` の内側でも同じ値になる。
#[test]
fn series_with_array_upper_feeds_insert_select() {
    let (core, _g) = world("sql4532-insert", false);
    let mut s = session_for("alice");
    auto(
        &core,
        "alice",
        "CREATE TABLE k (id BIGINT PRIMARY KEY, v BIGINT)",
    );
    let out = run(
        &core,
        &mut s,
        "INSERT INTO k (id, v) SELECT g, 0 \
         FROM generate_series(1, array_upper(ARRAY['a','b'], 1)) AS g",
    );
    assert!(!out.contains('|'), "{out}");
    assert_eq!(
        run(&core, &mut s, "SELECT id FROM k ORDER BY id"),
        int_rows(&[&[Some(1)], &[Some(2)]])
    );
}

/// 同名の関数を持つセッションは、組み込みの系列として解決しない（派生表・LATERAL とも）。
// intentional: docs/design/system-catalog-tenant-boundary.md
#[test]
fn own_routine_named_generate_series_is_not_treated_as_the_builtin() {
    const LATERAL_SHADOWED: &str =
        "0A000|feature not supported: LATERAL generate_series is not supported while a \
                                    function of the same name exists";
    const DERIVED_SHADOWED: &str = "0A000|feature not supported: generate_series in a derived \
         table is not supported while a function of the same name exists";
    let lateral = format!("SELECT d.id, s.r FROM d, LATERAL {UPPER}");
    for (kind, ddl) in [
        (
            "declarative",
            Some("CREATE FUNCTION generate_series(x) AS x + 1"),
        ),
        ("wasm", None),
        (
            "routine",
            Some(
                "CREATE FUNCTION generate_series(a int, b int) RETURNS SETOF int LANGUAGE sql \
                 AS $$SELECT 9$$",
            ),
        ),
    ] {
        // 定義はテナントに残るので、形ごとに別の DB にする。
        let (core, _g) = lateral_world(&format!("sql4532-own-{kind}"), false);
        let mut s = session_for("alice");
        match ddl {
            Some(ddl) => {
                let created = run(&core, &mut s, ddl);
                assert!(!created.contains('|'), "{kind}: {created}");
            }
            None => s
                .register_wasm_udf("generate_series", Arc::new(UnusedWasm))
                .expect("register wasm udf"),
        }
        let mut t = core.new_session_transaction();
        assert_eq!(run(&core, &mut s, &lateral), LATERAL_SHADOWED, "{kind}");
        assert_eq!(
            verdict(&wire_ext(&core, "alice", &mut s, &mut t, &lateral)),
            LATERAL_SHADOWED,
            "{kind}"
        );
        // 引数がリテラルだけでも、同名の関数は起動せず同じ固定文言で拒否する。
        for sql in [
            format!("SELECT * FROM {SERIES} AS r"),
            format!("SELECT ns.id, r.r FROM ns JOIN {SERIES} AS r USING (nspname)"),
            "SELECT * FROM (SELECT * FROM generate_series(1, 2) AS s(r)) AS x".to_string(),
            "SELECT ns.id FROM ns JOIN (SELECT * FROM generate_series(1, 2) AS s(r)) AS x \
             ON ns.id = x.r"
                .to_string(),
        ] {
            assert_eq!(run(&core, &mut s, &sql), DERIVED_SHADOWED, "{kind}: {sql}");
            assert_eq!(
                verdict(&wire_ext(&core, "alice", &mut s, &mut t, &sql)),
                DERIVED_SHADOWED,
                "{kind}: {sql}"
            );
        }
    }
}

/// 系列の派生表を入れ子にする形・LATERAL から参照する形は受理していない。
// tracked: #3534
#[test]
fn nested_and_lateral_references_to_a_series_derived_table_stay_unsupported() {
    const NOT_REFERENCEABLE: &str =
        "0A000|feature not supported: a generate_series derived table cannot be referenced here";
    let (core, _g) = world("sql4532-nested", false);
    let mut s = session_for("alice");
    let inner = "(SELECT * FROM generate_series(1, 2) AS s(r))";
    let arrays = "(SELECT ARRAY[s.r] AS a FROM generate_series(1, 2) AS s(r)) AS x";
    for sql in [
        format!("SELECT * FROM (SELECT * FROM {inner} AS x) AS y"),
        format!("SELECT ns.id FROM ns JOIN (SELECT * FROM {inner} AS x) AS y ON ns.id = y.r"),
        format!("SELECT * FROM {arrays}, LATERAL unnest(x.a) AS u(e)"),
    ] {
        assert_eq!(run(&core, &mut s, &sql), NOT_REFERENCEABLE, "{sql}");
    }
    // `WHERE` で相関する LATERAL 副問い合わせは受理する。
    let sql = format!(
        "SELECT x.r, u.id FROM {inner} AS x, LATERAL (SELECT id FROM ns WHERE id = x.r) AS u"
    );
    assert_eq!(
        run(&core, &mut s, &sql),
        int_rows(&[&[Some(1), Some(1)], &[Some(2), Some(2)]])
    );
    let sql = format!("SELECT * FROM {inner} AS x, LATERAL (SELECT x.r) AS u");
    let out = run(&core, &mut s, &sql);
    assert!(out.starts_with("42601|"), "{sql}: {out}");
}
