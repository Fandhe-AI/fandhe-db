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
    ] {
        for sql in [
            format!("SELECT * FROM generate_series(1, {expr})"),
            format!("SELECT * FROM (SELECT * FROM generate_series(1, {expr})) AS r"),
        ] {
            assert!(run(&core, &mut s, &sql).starts_with("0A000|"), "{sql}");
        }
    }
    // `current_schemas` は派生表の中だけで引数にできる。
    let call = "generate_series(1, array_upper(current_schemas(true),1))";
    let top = run(&core, &mut s, &format!("SELECT * FROM {call}"));
    assert!(top.starts_with("0A000|"), "{top}");
    let derived = run(
        &core,
        &mut s,
        &format!("SELECT * FROM (SELECT * FROM {call}) AS r"),
    );
    assert_eq!(derived, int_rows(&[&[Some(1)], &[Some(2)]]));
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

/// pgjdbc の原文に残る形（派生表を含む文の `$n` の残り）は受理していない。
// tracked: #4532
#[test]
fn other_parameters_with_a_derived_table_stay_unsupported() {
    let (core, _g) = world("sql4532-remaining", false);
    let err = core
        .parse_sql_prepared(&format!("SELECT * FROM {SERIES} AS r WHERE r = $1"))
        .map(|_| ())
        .expect_err("$n with a derived table");
    assert_eq!(err.wire_code(), "42601");
}

/// 派生表の中の `current_schemas` は、系列の本文と JOIN の本文の `WHERE` で受理する。
#[test]
fn current_schemas_inside_a_derived_table_is_evaluated() {
    let (core, _g) = world("sql4532-schemas", false);
    let mut s = session_for("alice");
    let path = "Array(Text([Some(\"pg_catalog\"), Some(\"public\")]))";
    for (sql, want) in [
        (
            "SELECT * FROM (SELECT current_schemas(true) FROM generate_series(1, 2)) AS r",
            format!("rows [[{path}], [{path}]]"),
        ),
        (
            "SELECT * FROM (SELECT a.id FROM ns AS a JOIN ns AS b USING (id) \
             WHERE a.nspname = ANY(current_schemas(true))) AS d ORDER BY id",
            "rows [[SignedInteger(1)]]".to_string(),
        ),
    ] {
        assert_eq!(run(&core, &mut s, sql), want, "{sql}");
    }
}

/// pgjdbc の `TypeInfoCache` と同じ、系列を JOIN した派生表を包んで外側の表へ LEFT JOIN する形。
fn pgjdbc_shape() -> String {
    format!(
        "SELECT t.id, d.r FROM t LEFT JOIN (SELECT n.id AS nsid, r.r FROM ns AS n \
         JOIN {SERIES} AS r USING (nspname)) AS d ON t.id = d.nsid ORDER BY d.r, t.id DESC"
    )
}

#[test]
fn derived_table_with_a_join_body_returns_pg_rows() {
    let (core, _g) = world("sql4532-body", false);
    let mut s = session_for("alice");
    let mut q = |sql: String| run(&core, &mut s, &sql);
    assert_eq!(
        q(pgjdbc_shape()),
        int_rows(&[&[Some(1), Some(1)], &[Some(2), Some(2)]])
    );
    assert_eq!(
        q(format!("{} LIMIT 1", pgjdbc_shape())),
        int_rows(&[&[Some(1), Some(1)]])
    );
    // 単独の派生表・系列を含まない本文・列名リスト・カンマ結合。
    assert_eq!(
        q("SELECT * FROM (SELECT a.id, b.nspname FROM ns AS a JOIN ns AS b USING (id)) AS d(i, n) \
           WHERE i < 3 ORDER BY i"
            .into()),
        "rows [[SignedInteger(1), Text(\"public\")], [SignedInteger(2), Text(\"s0\")]]"
    );
    assert_eq!(
        q(
            "SELECT d.x, d.y FROM (SELECT a.id AS x, b.id AS y FROM ns AS a, ns AS b \
           WHERE a.id = b.id) AS d ORDER BY d.x LIMIT 2"
                .into()
        ),
        int_rows(&[&[Some(1), Some(1)], &[Some(2), Some(2)]])
    );
    // 派生表を先頭要素にする本文と、入れ子の JOIN 本文。
    assert_eq!(
        q(format!(
            "SELECT d.r FROM (SELECT x.r FROM (SELECT y.r FROM {SERIES} AS y JOIN ns AS m \
             USING (nspname)) AS x JOIN ns AS n ON x.r = n.id) AS d ORDER BY d.r"
        )),
        int_rows(&[&[Some(1)], &[Some(2)]])
    );
    // 外部結合の NULL 補完と空の結果。
    for (kind, rows) in [
        (
            "LEFT",
            int_rows(&[&[Some(1), Some(1)], &[Some(2), Some(2)], &[Some(3), None]]),
        ),
        (
            "RIGHT",
            int_rows(&[&[Some(1), Some(1)], &[Some(2), Some(2)]]),
        ),
        (
            "FULL",
            int_rows(&[&[Some(1), Some(1)], &[Some(2), Some(2)], &[Some(3), None]]),
        ),
    ] {
        assert_eq!(
            q(format!(
                "SELECT d.a, d.b FROM (SELECT n.id AS a, r.r AS b FROM ns AS n {kind} JOIN \
                 {SERIES} AS r USING (nspname)) AS d ORDER BY d.a"
            )),
            rows,
            "{kind}"
        );
    }
    assert_eq!(
        q("SELECT * FROM (SELECT a.id FROM ns AS a JOIN ns AS b USING (id) WHERE a.nspname = 'x') \
           AS d"
            .into()),
        "rows []"
    );
    assert_eq!(
        q("SELECT count(*) FROM (SELECT a.id FROM ns AS a CROSS JOIN ns AS b) AS d".into()),
        "rows [[Integer(9)]]"
    );
}

#[test]
fn derived_table_with_a_join_body_matches_extended_protocol() {
    let (core, _g) = world("sql4532-body-ext", false);
    let mut s = session_for("alice");
    let mut t = core.new_session_transaction();
    for sql in [
        pgjdbc_shape(),
        "SELECT * FROM (SELECT a.id, b.nspname FROM ns AS a JOIN ns AS b USING (id)) AS d".into(),
    ] {
        let simple = run(&core, &mut s, &sql);
        assert!(simple.starts_with("rows"), "{sql}: {simple}");
        assert_eq!(
            verdict(&wire_ext(&core, "alice", &mut s, &mut t, &sql)),
            simple,
            "{sql}"
        );
    }
}

const JOIN_BODY_SHAPE: &str = "0A000|feature not supported: a derived table with a JOIN body \
     supports only column references and WHERE";

/// JOIN を本文に持つ派生表は、列参照と `WHERE` だけを受理する。
// intentional: docs/design/system-catalog-tenant-boundary.md
#[test]
fn other_join_body_forms_are_rejected() {
    let (core, _g) = world("sql4532-body-rej", false);
    auto(
        &core,
        "alice",
        "CREATE TABLE col (id BIGINT PRIMARY KEY, v TEXT COLLATE \"und-x-icu\")",
    );
    let mut s = session_for("alice");
    let join = "FROM ns AS a JOIN ns AS b USING (id)";
    for body in [
        format!("SELECT * {join}"),
        format!("SELECT count(*) AS n {join}"),
        format!("SELECT a.id {join} GROUP BY a.id"),
        format!("SELECT DISTINCT a.id {join}"),
        format!("SELECT DISTINCT ON (a.id) a.id {join}"),
        format!("SELECT a.id {join} ORDER BY a.id"),
        format!("SELECT a.id {join} LIMIT 1"),
        format!("SELECT a.id {join} OFFSET 1"),
    ] {
        let sql = format!("SELECT * FROM ({body}) AS d");
        assert_eq!(run(&core, &mut s, &sql), JOIN_BODY_SHAPE, "{sql}");
    }
    for (sql, expected) in [
        (
            "WITH w AS (SELECT id FROM ns) SELECT * FROM (SELECT a.id FROM w AS a JOIN ns AS b USING (id)) AS d".to_string(),
            "0A000|feature not supported: a derived table with a JOIN body cannot read a CTE",
        ),
        (
            "SELECT * FROM (SELECT a.id FROM col AS a JOIN ns AS b USING (id)) AS d".to_string(),
            "0A000|feature not supported: a derived table with a JOIN body cannot read a collated column",
        ),
        (
            format!("SELECT * FROM (SELECT id FROM (SELECT a.id {join}) AS x) AS d"),
            "0A000|feature not supported: a derived table with a JOIN body cannot be referenced here",
        ),
    ] {
        assert_eq!(run(&core, &mut s, &sql), expected, "{sql}");
    }
    // 2 段以上の派生表の先で CTE・照合順序つきの列を読んでも同じ拒否になる。
    let nested = |table: &str| {
        format!(
            "SELECT * FROM (SELECT x.id FROM (SELECT id FROM (SELECT id FROM {table}) AS y) AS x \
             JOIN ns AS b USING (id)) AS d"
        )
    };
    // 再帰 CTE・データ変更 CTE と派生表の組み合わせは、JOIN 本文の CTE 読み取り検査より前の段で拒否される。
    for (with, code) in [
        (
            "WITH RECURSIVE w(id) AS (SELECT id FROM ns UNION ALL SELECT id FROM w WHERE id < 0)",
            "42601",
        ),
        (
            "WITH w AS (INSERT INTO ns (id, nspname) VALUES (99, 'x') RETURNING id)",
            "0A000",
        ),
    ] {
        let sql = format!("{with} {}", nested("w"));
        let out = run(&core, &mut s, &sql);
        assert!(out.starts_with(&format!("{code}|")), "{sql}: {out}");
    }
    let sql = format!("WITH w AS (SELECT id FROM ns) {}", nested("w"));
    assert_eq!(
        run(&core, &mut s, &sql),
        "0A000|feature not supported: a derived table with a JOIN body cannot read a CTE"
    );
    let sql = nested("col");
    let out = run(&core, &mut s, &sql);
    assert!(out.starts_with("0A000|"), "{sql}: {out}");
    for (sql, code) in [
        (
            format!("SELECT * FROM (SELECT a.id {join}) AS d(i, j)"),
            "42P10",
        ),
        (
            format!("SELECT * FROM (SELECT a.id, count(*) OVER () AS n {join}) AS d"),
            "42601",
        ),
        (
            format!("EXPLAIN SELECT * FROM (SELECT a.id {join}) AS d"),
            "42601",
        ),
        (
            format!("EXPLAIN SELECT ns.id FROM ns JOIN (SELECT a.id {join}) AS d USING (id)"),
            "0A000",
        ),
        (
            format!("CREATE VIEW vw AS SELECT * FROM (SELECT a.id {join}) AS d"),
            "42601",
        ),
        (
            format!("CREATE TABLE ct AS SELECT * FROM (SELECT a.id {join}) AS d"),
            "42601",
        ),
        (
            format!("DECLARE c CURSOR FOR SELECT * FROM (SELECT a.id {join}) AS d"),
            "42601",
        ),
        (
            format!("SELECT * FROM (SELECT a.id {join}) AS d FOR UPDATE"),
            "0A000",
        ),
        (
            "SELECT * FROM (SELECT b.id FROM ns AS b JOIN pg_catalog.pg_class AS c \
             ON c.oid = b.id) AS d"
                .to_string(),
            // JOIN の文法はスキーマ修飾の表名を読まない（通常の JOIN と同じ）。
            "42601",
        ),
    ] {
        let out = run(&core, &mut s, &sql);
        assert!(out.starts_with(&format!("{code}|")), "{sql}: {out}");
    }
}

/// 本文だけが読む表の権限も検査し、他テナントの行の有無で応答が変わらない。
#[test]
fn join_body_reads_only_the_callers_rows() {
    let observe = |core: &EngineCore| {
        let mut s = session_for("alice");
        [
            pgjdbc_shape(),
            "SELECT * FROM (SELECT a.id, b.body FROM t AS a JOIN t AS b USING (id)) AS d".into(),
        ]
        .iter()
        .map(|q| run(core, &mut s, q))
        .collect::<Vec<_>>()
    };
    let (alone, _g1) = world("sql4532-body-alone", false);
    let (shared, _g2) = world("sql4532-body-shared", true);
    let seen = observe(&shared);
    assert!(seen.iter().all(|r| r.starts_with("rows")), "{seen:?}");
    assert_eq!(seen, observe(&alone));
}

/// 本文だけで読む表の `SELECT` 権限も要る。
#[test]
fn join_body_requires_privileges_on_the_tables_it_reads() {
    let (core, _g) = world("sql4532-body-acl", false);
    let run_as = |s: &mut SessionState, sql: &str| run(&core, s, sql);
    let mut operator = session_for("alice");
    operator.allow_ddl();
    for sql in ["CREATE ROLE ra", "CREATE ROLE rb"] {
        let out = run_as(&mut operator, sql);
        assert!(!out.contains('|'), "{sql}: {out}");
    }
    // 付与は束縛ロール 1（DDL 許可）で行い、ロール 2（rb）で読む。
    let mut owner = SessionState::default();
    assert!(owner.bind_resolution_tenant("alice"));
    owner.bind_role_ids(1, 1);
    owner.allow_ddl();
    let out = run_as(&mut owner, "GRANT SELECT ON ns TO rb");
    assert!(!out.contains('|'), "{out}");
    let mut acl = SessionState::default();
    assert!(acl.bind_resolution_tenant("alice"));
    acl.bind_role_ids(2, 2);
    let sql = "SELECT ns.id FROM ns JOIN (SELECT a.id FROM ns AS a JOIN t AS b USING (id)) AS d \
               USING (id) ORDER BY ns.id LIMIT 1";
    let denied = run_as(&mut acl, sql);
    assert!(denied.starts_with("42501"), "{denied}");
    // 拡張クエリは Describe の段で同じ拒否になり、列の情報を返さない。
    let prepared = core.parse_sql_prepared(sql).expect("parse");
    let described = core.describe_prepared_in_session(&acl, &prepared);
    assert_eq!(described.expect_err("describe").wire_code(), "42501");
    let out = run_as(&mut owner, "GRANT SELECT ON t TO rb");
    assert!(!out.contains('|'), "{out}");
    assert_eq!(run_as(&mut acl, sql), int_rows(&[&[Some(1)]]));
}

/// 内側の件数は結果行数上限に従い、外側の `LIMIT` があっても切り詰めず `54000`。
#[test]
fn join_body_output_is_bounded_by_the_result_row_limit() {
    let (core, _g) = world("sql4532-body-cap", false);
    let core = core.with_result_limits(engine::result_limits::ResultLimits::new(2));
    let mut s = session_for("alice");
    let out = run(
        &core,
        &mut s,
        "SELECT * FROM (SELECT a.id FROM ns AS a JOIN ns AS b USING (id)) AS d LIMIT 1",
    );
    assert!(out.starts_with("54000|"), "{out}");
}

fn integer_world(label: &str) -> (EngineCore, crate::temp_db::CleanupGuard) {
    let (core, g) = world(label, false);
    for q in [
        "CREATE TABLE a (id BIGINT PRIMARY KEY, n INTEGER, s TEXT)",
        "CREATE TABLE b (id BIGINT PRIMARY KEY, n INTEGER)",
        "INSERT INTO a (id, n, s) VALUES (1, 10, 'x'), (2, -20, 'y'), (3, NULL, 'z')",
        "INSERT INTO b (id, n) VALUES (1, 10), (2, 30)",
    ] {
        auto(&core, "alice", q);
    }
    (core, g)
}

/// SELECT の JOIN の WHERE は、実表の整数列の等値を最上位の `AND` で受理する。
// intentional: docs/design/system-catalog-tenant-boundary.md
// tracked: #4532
#[test]
fn integer_equality_in_a_join_where_matches_pg() {
    let (core, _g) = integer_world("sql4532-inteq");
    let mut s = session_for("alice");
    let mut q = |sql: &str| run(&core, &mut s, sql);
    let from = "FROM a LEFT JOIN b ON a.id = b.id";
    assert_eq!(
        q(&format!("SELECT a.s {from} WHERE a.n = 10 ORDER BY a.s")),
        "rows [[Text(\"x\")]]"
    );
    assert_eq!(
        q(&format!("SELECT a.s {from} WHERE a.n = -20 AND a.id = 2")),
        "rows [[Text(\"y\")]]"
    );
    assert_eq!(q(&format!("SELECT a.s {from} WHERE a.n = 99")), "rows []");
    // NULL を補う側の列への等値は、内部結合と同じ結果になる。
    assert_eq!(
        q(&format!("SELECT a.s {from} WHERE b.n = 30")),
        "rows [[Text(\"y\")]]"
    );
    // `FULL` の統合列は WHERE の葉の種類に依らず参照できない（既存の制約）。
    for kind in ["", "LEFT", "RIGHT"] {
        assert_eq!(
            q(&format!(
                "SELECT a.s FROM a {kind} JOIN b USING (n) WHERE n = 10"
            )),
            "rows [[Text(\"x\")]]",
            "{kind}"
        );
    }
    for (sql, code) in [
        (
            format!("SELECT a.s {from} WHERE a.n = 1 OR a.n = 10"),
            "42601",
        ),
        (format!("SELECT a.s {from} WHERE NOT a.n = 10"), "42601"),
        (
            "SELECT a.s FROM a JOIN b ON a.id = b.id AND a.n = 10".into(),
            "42601",
        ),
        (format!("SELECT a.s {from} WHERE a.n = 1.5"), "42601"),
        (
            "SELECT a.s FROM a JOIN (SELECT id, n FROM b) AS d ON a.id = d.id WHERE d.n = 10"
                .into(),
            "0A000",
        ),
    ] {
        let out = q(&sql);
        assert!(out.starts_with(&format!("{code}|")), "{sql}: {out}");
    }
}

/// SELECT の JOIN の WHERE の整数等値は、整数でない列を従来どおり `42601` で拒否する。
// intentional: docs/design/system-catalog-tenant-boundary.md
// tracked: #4532
#[test]
fn integer_equality_on_a_non_integer_column_in_a_join_where_stays_rejected() {
    let (core, _g) = integer_world("sql4532-inteq-type");
    for q in [
        "CREATE TABLE z (id BIGINT PRIMARY KEY, f DOUBLE PRECISION, num NUMERIC(10,2), flag BOOLEAN)",
        "INSERT INTO z (id, f, num, flag) VALUES (1, 1, 1, true)",
    ] {
        auto(&core, "alice", q);
    }
    let mut s = session_for("alice");
    for pred in ["z.f = 1", "z.num = 1", "z.flag = 1", "a.s = 1"] {
        for from in [
            "FROM a JOIN z ON a.id = z.id",
            "FROM a JOIN z ON a.id = z.id JOIN (SELECT id AS bid FROM b) AS d ON a.id = d.bid",
        ] {
            let sql = format!("SELECT a.id {from} WHERE {pred}");
            let out = run(&core, &mut s, &sql);
            assert!(out.starts_with("42601|"), "{sql}: {out}");
        }
    }
}

/// Parse → Describe → Bind → Execute（拡張クエリの経路）。失敗は `<SQLSTATE>|...`。
fn bound(core: &EngineCore, sql: &str, values: &[Option<&str>]) -> String {
    bound_as(core, "alice", sql, values)
}

fn bound_as(core: &EngineCore, tenant: &str, sql: &str, values: &[Option<&str>]) -> String {
    let run = || {
        let prepared = core.parse_sql_prepared(sql)?;
        let mut session = session_for(tenant);
        let described = core.describe_prepared_in_session(&session, &prepared)?;
        let values: Vec<_> = values
            .iter()
            .map(|v| v.map(|v| v.as_bytes().to_vec()))
            .collect();
        let parsed = core.bind_prepared(&prepared, &values)?;
        let out = core.execute_parsed_in_session(&ctx(tenant), &mut session, &parsed);
        if let (Some(columns), Ok(engine::sql::SqlOutcome::Query(r))) = (&described, &out) {
            assert_eq!(columns, &r.columns, "{sql}");
        }
        out
    };
    verdict(&run())
}

/// 派生表と実表を JOIN する文の外側の WHERE の `<列> = $n` は、同じ値のリテラルの文と同じ結果になる。
// intentional: docs/design/wire-extended-query-param-binding.md
// tracked: #4532
#[test]
fn parameters_in_the_outer_where_match_the_literal_form() {
    let (core, _g) = integer_world("sql4532-params");
    let mut s = session_for("alice");
    let from =
        "FROM a LEFT JOIN (SELECT x.id AS bid, x.n AS bn FROM b AS x JOIN b AS y USING (id) \
                WHERE y.n > x.id AND y.n = 10) AS d ON a.id = d.bid";
    for (predicate, literal, values) in [
        ("s = $1", "s = 'x'", vec!["x"]),
        ("a.s = $1", "a.s = 'y'", vec!["y"]),
        ("a.n = $1", "a.n = 10", vec!["10"]),
        ("a.n = $1", "a.n = -20", vec!["-20"]),
        ("a.n = $1", "a.n = 99", vec!["99"]),
        ("a.n = $1 AND n = $1", "a.n = 10 AND n = 10", vec!["10"]),
        (
            "a.n = $2 AND a.s = $1",
            "a.n = 10 AND a.s = 'x'",
            vec!["x", "10"],
        ),
        ("a.id = $1", "a.id = 2", vec!["2"]),
    ] {
        let sql = format!("SELECT a.s, d.bn {from} WHERE {predicate}");
        let literal = format!("SELECT a.s, d.bn {from} WHERE {literal}");
        let values: Vec<_> = values.iter().map(|v| Some(*v)).collect();
        let expected = run(&core, &mut s, &literal);
        assert!(expected.starts_with("rows"), "{literal}: {expected}");
        assert_eq!(bound(&core, &sql, &values), expected, "{sql}");
        // 他テナントの応答もリテラルの文と同じ。
        for tenant in ["bob", "carol"] {
            let literal =
                core.execute_sql_in_session(&ctx(tenant), &mut session_for(tenant), &literal);
            assert_eq!(
                bound_as(&core, tenant, &sql, &values),
                verdict(&literal),
                "{sql} ({tenant})"
            );
        }
    }
    // 修飾名の大文字小文字・派生表だけの未修飾名・型の違う列への同じ `$n` も、文字列リテラルの文と同じ応答。
    for (predicate, value) in [
        ("A.n = $1", "10"),
        ("D.bid = $1", "1"),
        ("bid = $1", "1"),
        ("a.n = $1 AND a.s = $1", "10"),
    ] {
        let sql = format!("SELECT a.s {from} WHERE {predicate}");
        let literal = sql.replace("$1", &format!("'{value}'"));
        assert_eq!(
            bound(&core, &sql, &[Some(value)]),
            run(&core, &mut s, &literal),
            "{sql}"
        );
    }
    // 系列を JOIN した派生表を外側の表へ LEFT JOIN する形（pgjdbc の形）。
    let sql = format!(
        "SELECT t.id, d.r FROM t LEFT JOIN (SELECT n.id AS nsid, r.r FROM ns AS n \
         JOIN {SERIES} AS r USING (nspname)) AS d ON t.id = d.nsid WHERE t.body = $1"
    );
    assert_eq!(
        bound(&core, &sql, &[Some("b")]),
        int_rows(&[&[Some(2), Some(2)]])
    );
    let sql = format!("SELECT a.s {from} WHERE a.n = $1");
    assert!(bound(&core, &sql, &[Some("ten")]).starts_with("22P02|"));
    assert_eq!(bound(&core, &sql, &[None]), "rows []");
    // 列を引けないときは、リテラルの文と同じ応答。
    for (column, literal) in [("a.nosuch", "a.nosuch"), ("id", "id")] {
        let sql = format!("SELECT a.s {from} JOIN b ON a.id = b.id WHERE {column} = $1");
        let literal = format!("SELECT a.s {from} JOIN b ON a.id = b.id WHERE {literal} = '1'");
        assert_eq!(
            bound(&core, &sql, &[Some("1")]),
            run(&core, &mut s, &literal),
            "{sql}"
        );
    }
}

/// 受理位置の外の `$n` は拒否のまま。
// tracked: #4532
#[test]
fn parameters_outside_the_outer_where_stay_unsupported() {
    let (core, _g) = integer_world("sql4532-params-rej");
    let d = "(SELECT x.id AS bid FROM b AS x JOIN b AS y USING (id)) AS d";
    for sql in [
        format!("SELECT a.s FROM a JOIN {d} ON a.id = d.bid WHERE a.n = $1 OR a.n = 1"),
        format!("SELECT a.s FROM a JOIN {d} ON a.id = d.bid WHERE a.s = $1 AND a.n = 1 OR a.n = 2"),
        format!("SELECT a.s FROM a JOIN {d} ON a.id = d.bid WHERE a.n = 1 OR a.n = 2 AND a.s = $1"),
        format!("SELECT a.s FROM a JOIN {d} ON a.id = d.bid WHERE (a.n = $1)"),
        format!("SELECT a.s FROM a JOIN {d} ON a.id = d.bid WHERE a.n = $1::int"),
        format!("SELECT a.s FROM a JOIN {d} ON a.id = d.bid WHERE d.bid = $1"),
        format!("SELECT a.s FROM a JOIN {d} ON a.id = d.bid WHERE a.n > $1"),
        format!("SELECT a.s FROM a JOIN {d} ON a.id = d.bid AND a.n = $1"),
        format!("SELECT a.s FROM a JOIN {d} ON a.id = d.bid LIMIT $1"),
        format!("SELECT a.s FROM a, {d} WHERE a.n = $1"),
        "SELECT a.s FROM a JOIN (SELECT id FROM b WHERE n = $1) AS d ON a.id = d.id".to_string(),
        "SELECT a.s FROM a JOIN b ON a.id = b.id WHERE a.n = $1".to_string(),
    ] {
        let out = bound(&core, &sql, &[Some("1")]);
        assert!(out.starts_with("42601|"), "{sql}: {out}");
    }
}

/// 対応していない型の列への `$n` は固定の拒否。
// intentional: docs/design/wire-extended-query-param-binding.md
// tracked: #4532
#[test]
fn parameters_on_other_column_types_are_rejected() {
    let (core, _g) = integer_world("sql4532-params-type");
    auto(
        &core,
        "alice",
        "CREATE TABLE f (id BIGINT PRIMARY KEY, v BOOLEAN)",
    );
    let out = bound(
        &core,
        "SELECT f.id FROM f JOIN (SELECT x.id AS bid FROM b AS x JOIN b AS y USING (id)) AS d \
         ON f.id = d.bid WHERE f.v = $1",
        &[Some("t")],
    );
    assert!(out.starts_with("42601|"), "{out}");
}

/// DDL を積んだ Tx では、JOIN の入力は読める。単独の形は固定の拒否。
// tracked: #3533
#[test]
fn join_body_inside_a_transaction_with_ddl() {
    let (core, _g) = world("sql4532-body-txn", false);
    let body = "(SELECT a.id FROM ns AS a JOIN ns AS b USING (id))";
    for (sql, expected) in [
        (
            format!("SELECT ns.id FROM ns JOIN {body} AS d USING (id) ORDER BY ns.id LIMIT 1"),
            int_rows(&[&[Some(1)]]),
        ),
        (format!("SELECT * FROM {body} AS d"), "0A000|".to_string()),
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

/// `USING`・`NATURAL` で統合した列を未修飾で参照する `$n` は、統合した列の型を公告し、その型のリテラルの
/// 文と同じ応答になる。統合していない同名の列の曖昧さは、束縛と同じく `42702` のまま。
// intentional: docs/design/wire-extended-query-param-binding.md
// tracked: #4532
#[test]
fn parameters_on_merged_join_columns_take_the_column_type() {
    let (core, _g) = integer_world("sql4532-params-merged");
    for q in [
        "CREATE TABLE e (id BIGINT PRIMARY KEY, n INTEGER)",
        "CREATE TABLE m (id BIGINT PRIMARY KEY, n INTEGER, s TEXT)",
        "INSERT INTO e (id, n) VALUES (1, 10)",
        "INSERT INTO m (id, n, s) VALUES (1, 10, 'x')",
        "CREATE TABLE g (id BIGINT PRIMARY KEY, s TEXT, flag BOOLEAN)",
        "CREATE TABLE h (id BIGINT PRIMARY KEY, flag BOOLEAN)",
        "CREATE TABLE k (id BIGINT PRIMARY KEY, n TEXT)",
        "INSERT INTO g (id, s, flag) VALUES (1, 'x', true)",
        "INSERT INTO h (id, flag) VALUES (1, true)",
        "INSERT INTO k (id, n) VALUES (1, '10')",
    ] {
        auto(&core, "alice", q);
    }
    let mut s = session_for("alice");
    // 外側の WHERE の受理には、FROM に派生表が 1 つ要る。
    let d = "(SELECT x.id AS did FROM b AS x JOIN b AS y USING (id)) AS d";
    let dn = "(SELECT x.n AS n FROM b AS x JOIN b AS y USING (id)) AS d";
    let on_d = |from: &str, key: &str| format!("SELECT m.s FROM {from} JOIN {d} ON {key} = d.did");
    let mut failures = Vec::new();
    // (FROM と SELECT, `$1` を使う述語, 値, 公告する型)。
    let cases = [
        (on_d("m JOIN e USING (n)", "m.id"), "n = $1", "10", "int4"),
        (
            on_d("m LEFT JOIN e USING (n)", "m.id"),
            "n = $1",
            "10",
            "int4",
        ),
        (
            on_d("m RIGHT JOIN e USING (n)", "m.id"),
            "n = $1",
            "10",
            "int4",
        ),
        // `FULL` の統合列は、リテラルの文でも拒否される。
        (
            on_d("m FULL JOIN e USING (n)", "m.id"),
            "n = $1",
            "10",
            "int4",
        ),
        (on_d("m JOIN e USING (id)", "m.id"), "id = $1", "1", "int8"),
        (on_d("m NATURAL JOIN e", "m.id"), "id = $1", "1", "int8"),
        (on_d("m NATURAL JOIN e", "m.id"), "n = $1", "10", "int4"),
        (
            on_d("m JOIN e USING (n) JOIN b USING (n)", "m.id"),
            "n = $1",
            "10",
            "int4",
        ),
        (
            on_d("m AS p JOIN m AS q USING (n)", "p.id").replace("m.s", "p.s"),
            "n = $1",
            "10",
            "int4",
        ),
        (on_d("m JOIN a USING (s)", "m.id"), "s = $1", "x", "text"),
        (
            format!("SELECT m.s FROM m JOIN e USING (n) JOIN {dn} USING (n)"),
            "n = $1",
            "10",
            "int4",
        ),
        // 対応していない型の統合列は型を採らず、文字列リテラルの文と同じ応答。
        (
            "SELECT g.s FROM g JOIN h USING (flag) JOIN (SELECT x.id AS did FROM b AS x \
             JOIN b AS y USING (id)) AS d ON g.id = d.did"
                .to_string(),
            "flag = $1",
            "t",
            "unmerged",
        ),
    ];
    for (base, predicate, value, kind) in cases {
        let sql = format!("{base} WHERE {predicate}");
        let literal = match kind {
            "text" | "unmerged" => sql.replace("$1", &format!("'{value}'")),
            _ => sql.replace("$1", value),
        };
        let expected = run(&core, &mut s, &literal);
        // `FULL` の統合列だけが拒否で、ほかは 1 行を返す。
        if base.contains("FULL JOIN") {
            assert!(expected.starts_with("0A000|"), "{literal}: {expected}");
        } else {
            assert_eq!(expected, "rows [[Text(\"x\")]]", "{literal}");
        }
        let out = bound(&core, &sql, &[Some(value)]);
        if out != expected {
            failures.push(format!("{sql}: {out} != {expected}"));
        }
        for tenant in ["bob", "carol"] {
            let literal =
                core.execute_sql_in_session(&ctx(tenant), &mut session_for(tenant), &literal);
            let out = bound_as(&core, tenant, &sql, &[Some(value)]);
            if out != verdict(&literal) {
                failures.push(format!("{sql} ({tenant}): {out}"));
            }
        }
        let types = core.parse_sql_prepared(&sql).expect("parse");
        let advertised = format!("{:?}", types.param_types());
        let want = match kind {
            "int8" => "[Column(Scalar { name: \"id\", ty: BigInt })]",
            "int4" => "[Column(Scalar { name: \"n\", ty: Integer })]",
            "text" => "[Column(Scalar { name: \"s\", ty: Text })]",
            _ => "[Text]",
        };
        if advertised != want {
            failures.push(format!("{sql}: advertised {advertised}"));
        }
    }
    // 統合していない同名の列は曖昧のまま。型が非対応・食い違う場合も型のエラーにせず、Describe が `42702`。
    let ambiguous = [
        (on_d("m JOIN e ON m.id = e.id", "m.id"), "id = $1", "1"),
        (on_d("m JOIN e ON m.id = e.id", "m.id"), "n = $1", "10"),
        (on_d("m JOIN k ON m.id = k.id", "m.id"), "n = $1", "10"),
        (
            "SELECT g.s FROM g JOIN h ON g.id = h.id JOIN (SELECT x.id AS did FROM b AS x \
             JOIN b AS y USING (id)) AS d ON g.id = d.did"
                .to_string(),
            "flag = $1",
            "t",
        ),
    ];
    for (base, predicate, value) in ambiguous {
        let sql = format!("{base} WHERE {predicate}");
        let prepared = core.parse_sql_prepared(&sql).expect("parse");
        let described = core.describe_prepared_in_session(&session_for("alice"), &prepared);
        assert_eq!(
            described.expect_err("describe").wire_code(),
            "42702",
            "{sql}"
        );
        let out = bound(&core, &sql, &[Some(value)]);
        assert!(out.starts_with("42702|"), "{sql}: {out}");
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// 再帰項の JOIN では、作業表の整数列の等値を受理し、整数でない列は拒否する。
// intentional: docs/design/system-catalog-tenant-boundary.md
// tracked: #4532
#[test]
fn integer_equality_on_a_recursive_working_table_column() {
    let (core, _g) = world("sql4532-rec-inteq", false);
    for q in [
        "CREATE TABLE seed (id BIGINT PRIMARY KEY, n INTEGER, t TEXT)",
        "CREATE TABLE link (id BIGINT PRIMARY KEY, prev INTEGER)",
        "INSERT INTO seed (id, n, t) VALUES (1, 1, 'q'), (2, 2, 'r')",
        "INSERT INTO link (id, prev) VALUES (10, 1), (20, 2)",
    ] {
        auto(&core, "alice", q);
    }
    let mut s = session_for("alice");
    let mut q = |seed: &str, predicate: &str| {
        run(
            &core,
            &mut s,
            &format!(
                "WITH RECURSIVE w(i, v) AS (SELECT id, {seed} FROM seed UNION ALL \
                 SELECT link.id, w.v FROM w JOIN link ON w.i = link.prev WHERE {predicate}) \
                 SELECT i, v FROM w ORDER BY i"
            ),
        )
    };
    let expected = int_rows(&[
        &[Some(1), Some(1)],
        &[Some(2), Some(2)],
        &[Some(10), Some(1)],
    ]);
    assert_eq!(q("n", "w.v = 1"), expected);
    assert_eq!(q("n", "v = 1"), expected);
    for seed in ["t", "1.5"] {
        let out = q(seed, "w.v = 1");
        assert_eq!(
            out,
            "42601|unsupported SQL syntax: integer comparison in JOIN WHERE is only supported \
             for integer columns",
            "{seed}"
        );
    }
}

/// `current_schema()` の受理と、整数の等値・派生表の `$n` の併用。
fn schema_fn_world(label: &str) -> (EngineCore, crate::temp_db::CleanupGuard) {
    let (core, g) = integer_world(label);
    auto(
        &core,
        "alice",
        "INSERT INTO a (id, n, s) VALUES (4, 10, 'public')",
    );
    auto(&core, "alice", "INSERT INTO b (id, n) VALUES (4, 10)");
    (core, g)
}

const JOINED_DERIVED: &str = "FROM a JOIN (SELECT x.id AS did FROM b AS x JOIN b AS y USING (id)) \
     AS d ON a.id = d.did";

#[test]
fn join_select_list_schema_function_combines_with_an_integer_equality() {
    let (core, _g) = schema_fn_world("sql4532-schemafn-int");
    let mut s = session_for("alice");
    let from = "FROM a JOIN b ON a.id = b.id";
    for (sql, expected) in [
        (
            format!("SELECT current_schema(), a.s {from} WHERE a.n = 10"),
            "rows [[Text(\"public\"), Text(\"x\")], [Text(\"public\"), Text(\"public\")]]",
        ),
        (
            format!(
                "SELECT current_schema(), a.s {from} WHERE a.s = current_schema() AND a.n = 10"
            ),
            "rows [[Text(\"public\"), Text(\"public\")]]",
        ),
    ] {
        assert_eq!(run(&core, &mut s, &sql), expected, "{sql}");
        assert_eq!(bound(&core, &sql, &[]), expected, "{sql}");
    }
}

/// JOIN の選択リストの `current_schema()` は、派生表を持つ `FROM` では受理しない（`$n` の有無・
/// 拡張クエリによらず同じ固定の拒否）。派生表の本文の選択リストも同じ。
// intentional: docs/design/system-catalog-tenant-boundary.md
// tracked: #3534
#[test]
fn join_select_list_schema_function_with_a_derived_table_stays_rejected() {
    let (core, _g) = schema_fn_world("sql4532-schemafn-derived");
    let mut s = session_for("alice");
    const FROM_ITEM: &str =
        "42601|unsupported SQL syntax: expected keyword From, got Some(Punct('('))";
    for (sql, values) in [
        (
            format!("SELECT current_schema(), a.s {JOINED_DERIVED}"),
            vec![],
        ),
        (
            format!("SELECT current_schema(), a.s {JOINED_DERIVED} WHERE a.n = 10"),
            vec![],
        ),
        (
            format!("SELECT current_schema(), a.s {JOINED_DERIVED} WHERE a.s = $1"),
            vec![Some("public")],
        ),
        (
            format!(
                "SELECT current_schema(), a.s {JOINED_DERIVED} WHERE a.n = $1 \
                 AND a.s = current_schema()"
            ),
            vec![Some("10")],
        ),
    ] {
        if values.is_empty() {
            assert_eq!(run(&core, &mut s, &sql), FROM_ITEM, "{sql}");
        }
        assert_eq!(bound(&core, &sql, &values), FROM_ITEM, "{sql}");
    }
    let sql = "SELECT * FROM (SELECT current_schema(), a.id FROM a JOIN b USING (id)) AS d";
    let expected = "0A000|feature not supported: current_schema() is not supported in this context";
    assert_eq!(run(&core, &mut s, sql), expected, "{sql}");
    assert_eq!(bound(&core, sql, &[]), expected, "{sql}");
    // 派生表の本文の条件は受理する。
    let sql = "SELECT a.s FROM a JOIN (SELECT x.id AS did FROM a AS x JOIN b AS y USING (id) \
               WHERE x.s = current_schema()) AS d ON a.id = d.did";
    let expected = "rows [[Text(\"public\")]]";
    assert_eq!(run(&core, &mut s, sql), expected, "{sql}");
    assert_eq!(bound(&core, sql, &[]), expected, "{sql}");
}

/// 派生表を含む文の外側の `WHERE` は、`<列> = $n` と 2 関数の条件を併用できる。
#[test]
fn outer_where_parameters_combine_with_schema_function_conditions() {
    let (core, _g) = schema_fn_world("sql4532-schemafn-params");
    let mut s = session_for("alice");
    let int4 = "[Column(Scalar { name: \"n\", ty: Integer })]";
    let text = "[Column(Scalar { name: \"s\", ty: Text })]";
    for (predicate, value, kind) in [
        ("a.n = $1 AND a.s = current_schema()", "10", int4),
        ("a.s = current_schema() AND a.n = $1", "10", int4),
        ("a.s = $1 AND current_schema() = a.s", "public", text),
        (
            "a.n = $1 AND a.s = ANY (current_schemas(false))",
            "10",
            int4,
        ),
        ("a.n = $1 AND a.s = (current_schemas(false))[1]", "10", int4),
    ] {
        let sql = format!("SELECT a.s {JOINED_DERIVED} WHERE {predicate}");
        let literal = match kind {
            k if k == text => sql.replace("$1", &format!("'{value}'")),
            _ => sql.replace("$1", value),
        };
        let expected = "rows [[Text(\"public\")]]";
        assert_eq!(run(&core, &mut s, &literal), expected, "{literal}");
        assert_eq!(bound(&core, &sql, &[Some(value)]), expected, "{sql}");
        let prepared = core.parse_sql_prepared(&sql).expect("parse");
        assert_eq!(format!("{:?}", prepared.param_types()), kind, "{sql}");
        for tenant in ["bob", "carol"] {
            let out = core.execute_sql_in_session(&ctx(tenant), &mut session_for(tenant), &literal);
            assert_eq!(
                bound_as(&core, tenant, &sql, &[Some(value)]),
                verdict(&out),
                "{sql} ({tenant})"
            );
        }
    }
}

/// JOIN を本文に持つ派生表と、集合返却関数を本文に持つ派生表の併用（SQL-64 ポインタ）。
fn mixed_world(label: &str) -> (EngineCore, crate::temp_db::CleanupGuard) {
    let (core, g) = integer_world(label);
    for q in [
        "CREATE TABLE arrs (id BIGINT PRIMARY KEY, arr INTEGER[])",
        "INSERT INTO arrs (id, arr) VALUES (1, ARRAY[1,2]), (2, ARRAY[3])",
    ] {
        auto(&core, "alice", q);
    }
    (core, g)
}

const JOIN_BODY: &str = "(SELECT x.id AS bid FROM b x JOIN b y USING (id))";
const SRF_BODY: &str = "(SELECT id AS eid, unnest(arr) AS v FROM arrs)";
const SRF_JOIN_BODY: &str =
    "(SELECT x.id AS eid, unnest(x.arr) AS v FROM arrs x JOIN a y ON x.id = y.id)";

fn mixed_statements() -> Vec<String> {
    vec![
        // 1 つの文で 2 種類を JOIN する（走査と結合の本文）。
        format!(
            "SELECT d.bid, e.v FROM {JOIN_BODY} AS d JOIN a ON a.id = d.bid \
             JOIN {SRF_BODY} AS e ON a.id = e.eid"
        ),
        format!(
            "SELECT d.bid, e.v FROM a JOIN {JOIN_BODY} AS d ON a.id = d.bid \
             JOIN {SRF_JOIN_BODY} AS e ON a.id = e.eid"
        ),
        // JOIN を本文に持つ派生表の中へ入れ子にする（単独と JOIN の入力）。
        format!(
            "SELECT * FROM (SELECT e.eid, e.v FROM {SRF_BODY} AS e JOIN a ON a.id = e.eid) AS z"
        ),
        format!(
            "SELECT z.eid, z.v FROM a JOIN (SELECT e.eid, e.v FROM a JOIN {SRF_JOIN_BODY} AS e \
             ON a.id = e.eid) AS z ON a.id = z.eid"
        ),
    ]
}

#[test]
fn join_body_and_set_returning_derived_tables_combine() {
    let (core, _g) = mixed_world("sql4532-mixed");
    let mut s = session_for("alice");
    let expected = int_rows(&[
        &[Some(1), Some(1)],
        &[Some(1), Some(2)],
        &[Some(2), Some(3)],
    ]);
    for sql in mixed_statements() {
        assert_eq!(run(&core, &mut s, &sql), expected, "{sql}");
        assert_eq!(bound(&core, &sql, &[]), expected, "{sql}");
    }
    // 他テナントの同じキーの行は、どの段の読み取りにも現れない。
    for q in [
        "INSERT INTO a (id, n, s) VALUES (1, 10, 'x')",
        "INSERT INTO b (id, n) VALUES (1, 10)",
        "INSERT INTO arrs (id, arr) VALUES (1, ARRAY[7,8,9]), (2, ARRAY[7])",
    ] {
        auto(&core, "bob", q);
    }
    for sql in mixed_statements() {
        assert_eq!(run(&core, &mut s, &sql), expected, "{sql}");
    }
}

/// 集合返却関数の派生表を含む文の外側の `WHERE` は、`$n`・整数の等値・2 関数の条件を併用できる。
#[test]
fn outer_where_over_a_set_returning_derived_table() {
    let (core, _g) = mixed_world("sql4532-mixed-params");
    let mut s = session_for("alice");
    let from = format!("FROM a JOIN {SRF_BODY} AS e ON a.id = e.eid");
    let expected = "rows [[Text(\"x\"), SignedInteger(1)], [Text(\"x\"), SignedInteger(2)]]";
    assert_eq!(
        run(
            &core,
            &mut s,
            &format!("SELECT a.s, e.v {from} WHERE a.n = 10")
        ),
        expected
    );
    for (predicate, literal, value, kind) in [
        (
            "a.n = $1",
            "a.n = 10",
            "10",
            "[Column(Scalar { name: \"n\", ty: Integer })]",
        ),
        (
            "a.s = $1 AND a.n = 10",
            "a.s = 'x' AND a.n = 10",
            "x",
            "[Column(Scalar { name: \"s\", ty: Text })]",
        ),
    ] {
        let sql = format!("SELECT a.s, e.v {from} WHERE {predicate}");
        let literal = format!("SELECT a.s, e.v {from} WHERE {literal}");
        assert_eq!(run(&core, &mut s, &literal), expected, "{literal}");
        assert_eq!(bound(&core, &sql, &[Some(value)]), expected, "{sql}");
        let prepared = core.parse_sql_prepared(&sql).expect("parse");
        assert_eq!(format!("{:?}", prepared.param_types()), kind, "{sql}");
    }
    let sql = format!("SELECT a.s, e.v {from} WHERE a.n = $1 AND a.s = current_schema()");
    assert_eq!(bound(&core, &sql, &[Some("10")]), "rows []");
}

/// 受理済みの外側の位置は、派生表の種類・列の形によらず NULL の束縛が該当なしになる。
#[test]
fn null_parameters_over_other_derived_table_kinds_match_no_rows() {
    let (core, _g) = mixed_world("sql4532-mixed-null");
    let srf = format!("FROM a JOIN {SRF_BODY} AS e ON a.id = e.eid");
    let join = format!("FROM a JOIN {JOIN_BODY} AS d ON a.id = d.bid");
    let series = format!(
        "FROM ns JOIN (SELECT n.id AS nsid, r.r FROM ns AS n JOIN {SERIES} AS r USING (nspname)) \
         AS d ON ns.id = d.nsid"
    );
    for sql in [
        format!("SELECT a.s {srf} WHERE a.n = $1"),
        format!("SELECT a.s {srf} WHERE a.s = $1"),
        format!("SELECT a.s {join} WHERE a.n = $1 AND a.s = current_schema()"),
        format!("SELECT a.s {join} WHERE bid = $1"),
        format!("SELECT count(*) {join} WHERE a.n = $1 GROUP BY a.n"),
        format!(
            "SELECT a.s FROM a JOIN {JOIN_BODY} AS d ON a.id = d.bid JOIN b USING (n) WHERE n = $1"
        ),
        format!("SELECT ns.id {series} WHERE ns.nspname = $1"),
    ] {
        assert_eq!(bound(&core, &sql, &[None]), "rows []", "{sql}");
    }
}

/// 2 種類の派生表の本文だけが読む表にも `SELECT` 権限が要る（Describe も同じ）。
#[test]
fn mixed_derived_tables_require_privileges_on_every_table() {
    let (core, _g) = mixed_world("sql4532-mixed-acl");
    let mut operator = session_for("alice");
    operator.allow_ddl();
    for sql in ["CREATE ROLE ra", "CREATE ROLE rb"] {
        let out = run(&core, &mut operator, sql);
        assert!(!out.contains('|'), "{sql}: {out}");
    }
    let mut owner = SessionState::default();
    assert!(owner.bind_resolution_tenant("alice"));
    owner.bind_role_ids(1, 1);
    owner.allow_ddl();
    for sql in ["GRANT SELECT ON a TO rb", "GRANT SELECT ON b TO rb"] {
        let out = run(&core, &mut owner, sql);
        assert!(!out.contains('|'), "{sql}: {out}");
    }
    let mut acl = SessionState::default();
    assert!(acl.bind_resolution_tenant("alice"));
    acl.bind_role_ids(2, 2);
    for sql in mixed_statements() {
        let denied = run(&core, &mut acl, &sql);
        assert!(denied.starts_with("42501"), "{sql}: {denied}");
        let prepared = core.parse_sql_prepared(&sql).expect("parse");
        let described = core.describe_prepared_in_session(&acl, &prepared);
        assert_eq!(
            described.expect_err("describe").wire_code(),
            "42501",
            "{sql}"
        );
    }
}
