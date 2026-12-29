//! 派生表の中の `current_schema()`・`current_schemas()`（TABLE-27 のポインタ。親 #3562）。
//!
//! 検証する契約: pgjdbc の系列を使う形が定数配列を書いた形と同じ結果になる／値は Execute のたびに
//! セッションから解決する／受理しない位置は固定の拒否／権限とテナント境界は変わらない。

use engine::core::EngineCore;
use engine::sql::mode::SessionState;

use crate::sql3748_common::{auto, base_world, ctx, session_for, tx_as, tx_ok, verdict, wire_ext};

const FIXED: &str =
    "0A000|feature not supported: current_schema() is not supported in this context";
const NARROW_JOIN: &str = "0A000|feature not supported: only a constant projection over \
     generate_series is supported in a JOIN input";

/// pgjdbc の `TypeInfoCache` の系列の派生表。
const SERIES_FN: &str = "(SELECT s.r, (current_schemas(false))[s.r] AS nspname \
     FROM generate_series(1, array_upper(current_schemas(false), 1)) AS s(r))";

fn run(core: &EngineCore, s: &mut SessionState, sql: &str) -> String {
    verdict(&core.execute_sql_in_session(&ctx("alice"), s, sql))
}

fn world(label: &str, with_others: bool) -> (EngineCore, crate::temp_db::CleanupGuard) {
    let (core, g) = base_world(label, with_others);
    for q in [
        "CREATE TABLE ns (id BIGINT PRIMARY KEY, nspname TEXT)",
        "INSERT INTO ns (id, nspname) VALUES (1, 'public'), (2, 's0'), (3, 'other')",
        // 外側の表。`s0.t` を持つ `t` は `search_path` で解決先が変わるため使わない。
        "CREATE TABLE u (id BIGINT PRIMARY KEY, body TEXT)",
        "INSERT INTO u (id, body) VALUES (1, 'a'), (2, 'b')",
    ] {
        auto(&core, "alice", q);
    }
    (core, g)
}

/// 系列を JOIN した派生表を包んで外側の表へ LEFT JOIN する形。
fn shape(series: &str) -> String {
    format!(
        "SELECT u.id, d.r FROM u LEFT JOIN (SELECT n.id AS nsid, r.r FROM ns AS n \
         JOIN {series} AS r USING (nspname)) AS d ON u.id = d.nsid ORDER BY d.r, u.id DESC LIMIT 10"
    )
}

fn literal_series(array: &str) -> String {
    format!(
        "(SELECT s.r, ({array})[s.r] AS nspname \
         FROM generate_series(1, array_upper({array}, 1)) AS s(r))"
    )
}

fn set_path(core: &EngineCore, s: &mut SessionState, path: &str) {
    let out = run(core, s, &format!("SET search_path TO {path}"));
    assert!(out.starts_with("SetSearch"), "{out}");
}

#[test]
fn pgjdbc_shape_matches_the_literal_array_form() {
    let (core, _g) = world("sql4530-derived-shape", false);
    let mut s = session_for("alice");
    let mut t = core.new_session_transaction();
    for (path, array) in [
        ("public", "ARRAY['public']"),
        ("s0, public", "ARRAY['s0','public']"),
        ("public, nosuch, s0", "ARRAY['public','s0']"),
    ] {
        set_path(&core, &mut s, path);
        for (sql, literal) in [
            (shape(SERIES_FN), shape(&literal_series(array))),
            (
                format!("SELECT * FROM {SERIES_FN} AS r"),
                format!("SELECT * FROM {} AS r", literal_series(array)),
            ),
            (
                format!("SELECT ns.id, r.r FROM ns JOIN {SERIES_FN} AS r USING (nspname)"),
                format!(
                    "SELECT ns.id, r.r FROM ns JOIN {} AS r USING (nspname)",
                    literal_series(array)
                ),
            ),
        ] {
            let want = core
                .execute_sql_in_session(&ctx("alice"), &mut s, &literal)
                .expect("literal");
            let got = core
                .execute_sql_in_session(&ctx("alice"), &mut s, &sql)
                .unwrap_or_else(|e| panic!("{path}: {sql}: {e:?}"));
            assert_eq!(
                verdict(&Ok(got)),
                verdict(&Ok(want.clone())),
                "{path}: {sql}"
            );
            let prepared = core.parse_sql_prepared(&sql).expect("parse");
            let described = core
                .describe_prepared_in_session(&s, &prepared)
                .expect("describe")
                .expect("columns");
            let engine::sql::SqlOutcome::Query(q) = want else {
                panic!("query")
            };
            assert_eq!(described, q.columns, "{path}: {sql}");
            assert_eq!(
                verdict(&wire_ext(&core, "alice", &mut s, &mut t, &sql)),
                run(&core, &mut s, &literal),
                "{path}: {sql}"
            );
        }
    }
}

/// 準備済み文は Parse 時点の値を持たず、Execute 時点の `search_path` に従う。
#[test]
fn prepared_shape_follows_the_current_path() {
    let (core, _g) = world("sql4530-derived-prepared", false);
    let mut s = session_for("alice");
    let sql = shape(SERIES_FN);
    let prepared = core.parse_sql_prepared(&sql).expect("parse");
    for (path, array) in [
        ("public", "ARRAY['public']"),
        ("s0, public", "ARRAY['s0','public']"),
        ("public", "ARRAY['public']"),
    ] {
        set_path(&core, &mut s, path);
        let parsed = core.bind_prepared(&prepared, &[]).expect("bind");
        let got = verdict(&core.execute_parsed_in_session(&ctx("alice"), &mut s, &parsed));
        assert_eq!(
            got,
            run(&core, &mut s, &shape(&literal_series(array))),
            "{path}"
        );
    }
}

/// 明示 Tx の未 commit の SCHEMA を JOIN の形が返し、`ROLLBACK` で戻る。単独の派生表は固定の拒否。
// tracked: #3533
#[test]
fn transaction_sees_uncommitted_schema_through_the_nested_shape() {
    let (core, _g) = world("sql4530-derived-txn", false);
    auto(
        &core,
        "alice",
        "INSERT INTO ns (id, nspname) VALUES (7, 'fresh')",
    );
    let sql = shape(SERIES_FN);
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
        let before = go(&mut s, &mut t, &sql);
        tx_ok(&core, &mut s, &mut t, "CREATE SCHEMA fresh");
        let after = go(&mut s, &mut t, &sql);
        assert_eq!(
            after,
            go(
                &mut s,
                &mut t,
                &shape(&literal_series("ARRAY['fresh','public']"))
            ),
        );
        assert_ne!(before, after);
        let single = go(&mut s, &mut t, &format!("SELECT * FROM {SERIES_FN} AS r"));
        assert!(single.starts_with("0A000|"), "{single}");
        tx_ok(&core, &mut s, &mut t, "ROLLBACK");
        tx_ok(&core, &mut s, &mut t, "BEGIN");
        tx_ok(&core, &mut s, &mut t, "SET search_path TO fresh, public");
        assert_eq!(go(&mut s, &mut t, &sql), before);
        tx_ok(&core, &mut s, &mut t, "ROLLBACK");
    }
}

#[test]
fn values_and_conditions_inside_derived_tables() {
    let (core, _g) = world("sql4530-derived-values", false);
    let mut s = session_for("alice");
    set_path(&core, &mut s, "s0, public");
    for (sql, want) in [
        (
            "SELECT * FROM (SELECT current_schema() AS c FROM generate_series(1, 1)) AS d",
            "rows [[Text(\"s0\")]]",
        ),
        (
            "SELECT * FROM (SELECT s.r FROM generate_series(1, array_upper(current_schemas(true), 1)) \
             AS s(r)) AS d",
            "rows [[SignedInteger(1)], [SignedInteger(2)], [SignedInteger(3)]]",
        ),
        (
            "SELECT * FROM (SELECT s.r FROM generate_series(1, array_upper(current_schemas(NULL), 1)) \
             AS s(r)) AS d",
            "rows []",
        ),
        (
            "SELECT ns.id FROM ns JOIN (SELECT x.id FROM ns AS x JOIN ns AS y USING (id) \
             WHERE x.nspname = current_schema()) AS d USING (id) ORDER BY ns.id LIMIT 5",
            "rows [[SignedInteger(2)]]",
        ),
        (
            "SELECT ns.id FROM ns JOIN (SELECT x.id FROM ns AS x JOIN ns AS y \
             ON x.id = y.id AND y.nspname = ANY (current_schemas(false))) AS d USING (id) \
             ORDER BY ns.id LIMIT 5",
            "rows [[SignedInteger(1)], [SignedInteger(2)]]",
        ),
        (
            "SELECT * FROM (SELECT a.id FROM ns AS a JOIN ns AS b USING (id) \
             WHERE a.nspname = ANY(current_schemas(true))) AS d ORDER BY id LIMIT 5",
            "rows [[SignedInteger(1)], [SignedInteger(2)]]",
        ),
        (
            "SELECT * FROM (SELECT a.id FROM ns AS a JOIN ns AS b USING (id) \
             WHERE a.nspname = pg_catalog.current_schema()) AS d",
            "rows [[SignedInteger(2)]]",
        ),
        (
            "SELECT * FROM (SELECT a.id, row_number() OVER (ORDER BY a.id) AS rn \
             FROM ns AS a JOIN ns AS b USING (id) WHERE a.nspname = current_schema()) AS d",
            "rows [[SignedInteger(2), Integer(1)]]",
        ),
        (
            "SELECT * FROM (SELECT a.id FROM (SELECT x.id FROM ns AS x JOIN ns AS y USING (id) \
             WHERE x.nspname = current_schema()) AS a JOIN ns AS b USING (id)) AS d",
            "rows [[SignedInteger(2)]]",
        ),
    ] {
        assert_eq!(run(&core, &mut s, sql), want, "{sql}");
    }
    // 空になる path では系列は 0 行。
    set_path(&core, &mut s, "nosuch");
    assert_eq!(
        run(&core, &mut s, &format!("SELECT * FROM {SERIES_FN} AS r")),
        "rows []"
    );
}

/// 受理しない位置は固定の拒否。
// intentional: docs/design/system-catalog-tenant-boundary.md
// tracked: #3534
#[test]
fn unsupported_positions_stay_rejected() {
    let (core, _g) = world("sql4530-derived-closed", false);
    let mut s = session_for("alice");
    let body = "FROM ns AS a JOIN ns AS b USING (id)";
    for (sql, want) in [
        (
            format!("SELECT * FROM (SELECT current_schema() AS c, a.id {body}) AS d"),
            FIXED,
        ),
        (
            format!("SELECT * FROM (SELECT current_schemas(false), a.id {body}) AS d"),
            FIXED,
        ),
        (
            format!("SELECT * FROM (SELECT a.id {body} WHERE a.nspname = current_schema) AS d"),
            FIXED,
        ),
        (
            "SELECT * FROM (SELECT current_schema FROM generate_series(1, 2)) AS d".to_string(),
            FIXED,
        ),
        (
            "SELECT ns.id FROM ns JOIN (SELECT current_schema() AS t, s.r \
             FROM generate_series(1, 2) AS s(r)) AS x ON ns.id = x.r"
                .to_string(),
            NARROW_JOIN,
        ),
        (
            "SELECT ns.id FROM ns JOIN (SELECT current_schemas(false) AS t, s.r \
             FROM generate_series(1, 2) AS s(r)) AS x ON ns.id = x.r"
                .to_string(),
            NARROW_JOIN,
        ),
        (
            "SELECT ns.id FROM ns JOIN (SELECT s.r FROM generate_series(1, \
             array_upper(current_schemas(r), 1)) AS s(r)) AS x ON ns.id = x.r"
                .to_string(),
            NARROW_JOIN,
        ),
        (
            "SELECT ns.id FROM ns JOIN (SELECT s.r FROM generate_series(1, \
             array_upper(current_schemas(\"true\"), 1)) AS s(r)) AS x ON ns.id = x.r"
                .to_string(),
            "0A000|feature not supported: current_schemas() accepts only a boolean constant",
        ),
        (
            "CREATE VIEW vw AS SELECT * FROM (SELECT current_schema() AS c FROM ns) AS d"
                .to_string(),
            FIXED,
        ),
        (
            format!("CREATE VIEW vw AS SELECT * FROM {SERIES_FN} AS r"),
            FIXED,
        ),
        (
            "SELECT * FROM generate_series(1, array_upper(current_schemas(false), 1))".to_string(),
            FIXED,
        ),
        (
            format!("SELECT * FROM (SELECT pg_catalog.current_schema(), a.id {body}) AS d"),
            FIXED,
        ),
        (
            format!("SELECT * FROM (SELECT a.id {body} WHERE a.nspname = \"current_schema\") AS d"),
            FIXED,
        ),
        (
            format!(
                "SELECT * FROM (SELECT current_schema() AS c, row_number() OVER (ORDER BY a.id) \
                 AS rn {body}) AS d"
            ),
            FIXED,
        ),
        (
            "SELECT * FROM (SELECT * FROM generate_series(1, 2) AS current_schema(r)) AS d"
                .to_string(),
            FIXED,
        ),
        (
            "SELECT * FROM (SELECT * FROM generate_series(1, 2) current_schemas(r)) AS d"
                .to_string(),
            FIXED,
        ),
        (
            "SELECT * FROM (SELECT * FROM generate_series(1, 2) WITH ORDINALITY \
             current_schema(r, o)) AS d"
                .to_string(),
            FIXED,
        ),
        (
            "SELECT ns.id FROM ns JOIN (SELECT * FROM generate_series(1, 2) AS \
             current_schemas(r)) AS x ON ns.id = x.r"
                .to_string(),
            FIXED,
        ),
        (
            format!(
                "SELECT * FROM (SELECT a.id {body} WHERE EXISTS \
                 (SELECT 1 FROM ns WHERE nspname = current_schema())) AS d"
            ),
            FIXED,
        ),
        (
            "SELECT * FROM (SELECT b.id FROM ns AS a JOIN ns AS current_schema(id) USING (id)) AS d"
                .to_string(),
            FIXED,
        ),
        (
            "EXPLAIN SELECT ns.id FROM ns JOIN (SELECT x.id FROM ns AS x JOIN ns AS y USING (id) \
             WHERE x.nspname = current_schema()) AS d USING (id)"
                .to_string(),
            "0A000|feature not supported: EXPLAIN is not supported for a derived table with a JOIN body",
        ),
        (
            "SELECT * FROM (SELECT a.id FROM ns AS a JOIN ns AS b USING (id), \
             LATERAL (SELECT current_schema() AS c FROM ns) AS l) AS d"
                .to_string(),
            "0A000|feature not supported: LATERAL inside a derived table is not supported yet",
        ),
    ] {
        assert_eq!(run(&core, &mut s, &sql), want, "{sql}");
        // 拡張クエリ（Describe を含む）も同じ拒否になる。
        if sql.starts_with("SELECT") {
            let mut t = core.new_session_transaction();
            let ext = verdict(&wire_ext(&core, "alice", &mut s, &mut t, &sql));
            assert_eq!(ext, want, "{sql}");
        }
    }
    // 引数の `$n` は派生表を持つ文では受理しない。
    let sql = "SELECT ns.id FROM ns JOIN (SELECT s.r FROM generate_series(1, \
               array_upper(current_schemas($1), 1)) AS s(r)) AS x ON ns.id = x.r";
    let code = core.parse_sql_prepared(sql).map(|_| ()).expect_err("$n");
    assert_eq!(code.wire_code(), "42601");
    // 本文のほかの形（入れ子の単一の表・選択リストの集合返却関数）は構文として閉じる。
    for sql in [
        "SELECT * FROM (SELECT a.id FROM (SELECT id FROM ns WHERE nspname = current_schema()) AS a \
         JOIN ns AS b USING (id)) AS d"
            .to_string(),
        "SELECT * FROM (SELECT unnest(current_schemas(false)) AS n FROM ns) AS d".to_string(),
        "SELECT * FROM (SELECT s.r FROM generate_series(1, 2) AS s(r) \
         WHERE (current_schemas(false))[1] = 'public') AS d"
            .to_string(),
    ] {
        assert!(run(&core, &mut s, &sql).starts_with("42601|"), "{sql}");
    }
    // 引数の個数の違いは束縛の `42883`（Describe も同じ）。
    for call in ["current_schemas()", "current_schemas(true, false)"] {
        let sql = format!(
            "SELECT ns.id FROM ns JOIN (SELECT s.r FROM generate_series(1, \
             array_upper({call}, 1)) AS s(r)) AS x ON ns.id = x.r"
        );
        assert!(run(&core, &mut s, &sql).starts_with("42883|"), "{sql}");
    }
}

/// JOIN の本文だけが読む表の `SELECT` 権限も要る。Describe も同じ拒否になる。
#[test]
fn derived_body_requires_privileges_with_schema_functions() {
    let (core, _g) = world("sql4530-derived-acl", false);
    let mut operator = session_for("alice");
    for sql in ["CREATE ROLE ra", "CREATE ROLE rb"] {
        let out = run(&core, &mut operator, sql);
        assert!(!out.contains('|'), "{sql}: {out}");
    }
    let mut owner = SessionState::default();
    assert!(owner.bind_resolution_tenant("alice"));
    owner.bind_role_ids(1, 1);
    owner.allow_ddl();
    let out = run(&core, &mut owner, "GRANT SELECT ON ns TO rb");
    assert!(!out.contains('|'), "{out}");
    let mut acl = SessionState::default();
    assert!(acl.bind_resolution_tenant("alice"));
    acl.bind_role_ids(2, 2);
    let sql = "SELECT ns.id FROM ns JOIN (SELECT a.id FROM ns AS a JOIN t AS b USING (id) \
               WHERE a.nspname = current_schema()) AS d USING (id) ORDER BY ns.id LIMIT 1";
    let denied = run(&core, &mut acl, sql);
    assert!(denied.starts_with("42501"), "{denied}");
    let prepared = core.parse_sql_prepared(sql).expect("parse");
    let described = core.describe_prepared_in_session(&acl, &prepared);
    assert_eq!(described.expect_err("describe").wire_code(), "42501");
}

/// 他テナントの同名の SCHEMA・表の有無で応答が変わらない。
#[test]
fn other_tenants_do_not_change_the_response() {
    let observe = |core: &EngineCore| {
        let mut s = session_for("alice");
        set_path(core, &mut s, "s, bobonly, s0, public");
        [
            shape(SERIES_FN),
            format!("SELECT * FROM {SERIES_FN} AS r"),
            "SELECT * FROM (SELECT a.id FROM t AS a JOIN t AS b USING (id) \
             WHERE a.body = current_schema()) AS d"
                .to_string(),
        ]
        .iter()
        .map(|q| run(core, &mut s, q))
        .collect::<Vec<_>>()
    };
    let (alone, _g1) = world("sql4530-derived-alone", false);
    let (shared, _g2) = world("sql4530-derived-shared", true);
    let seen = observe(&shared);
    assert!(seen.iter().all(|r| r.starts_with("rows")), "{seen:?}");
    assert!(
        seen.iter().all(|r| !r.contains('#') && !r.contains("bob")),
        "{seen:?}"
    );
    assert_eq!(seen, observe(&alone));
}

/// 派生表の本文の形ごとに、定数を書いた同じ文と簡易・拡張・Describe が一致し、path の変更に追随する。
#[test]
fn accepted_bodies_match_the_literal_form_in_both_protocols() {
    let (core, _g) = world("sql4530-derived-ext", false);
    let mut s = session_for("alice");
    let mut t = core.new_session_transaction();
    let join = "FROM ns AS x JOIN ns AS y USING (id)";
    for (path, schema, any_rows) in [
        ("public", "'public'", "rows [[SignedInteger(1)]]"),
        (
            "s0, public",
            "'s0'",
            "rows [[SignedInteger(1)], [SignedInteger(2)]]",
        ),
    ] {
        set_path(&core, &mut s, path);
        let mut cases = Vec::new();
        for template in [
            format!("SELECT * FROM (SELECT x.id {join} WHERE x.nspname = @one) AS d"),
            format!(
                "SELECT * FROM (SELECT x.id, row_number() OVER (ORDER BY x.id) AS rn {join} \
                 WHERE x.nspname = @one) AS d"
            ),
            format!(
                "SELECT * FROM (SELECT a.id FROM (SELECT x.id {join} WHERE x.nspname = @one) AS a \
                 JOIN ns AS b USING (id)) AS d"
            ),
        ] {
            let sql = template.replace("@one", "current_schema()");
            let want = run(&core, &mut s, &template.replace("@one", schema));
            assert!(want.starts_with("rows [["), "{path}: {sql}: {want}");
            cases.push((sql, want));
        }
        // 定数の配列を書いた `ANY` はこの位置で受理しないため、期待する行を直接書く。
        cases.push((
            "SELECT ns.id FROM ns JOIN (SELECT x.id FROM ns AS x JOIN ns AS y \
             ON x.id = y.id AND y.nspname = ANY (current_schemas(false))) AS d USING (id) \
             ORDER BY ns.id LIMIT 5"
                .to_string(),
            any_rows.to_string(),
        ));
        for (sql, want) in cases {
            let simple = run(&core, &mut s, &sql);
            assert_eq!(simple, want, "{path}: {sql}");
            assert_eq!(
                verdict(&wire_ext(&core, "alice", &mut s, &mut t, &sql)),
                simple,
                "{path}: {sql}"
            );
            let prepared = core.parse_sql_prepared(&sql).expect("parse");
            let described = core
                .describe_prepared_in_session(&s, &prepared)
                .expect("describe")
                .expect("columns");
            let outcome = core
                .execute_sql_in_session(&ctx("alice"), &mut s, &sql)
                .expect("execute");
            let engine::sql::SqlOutcome::Query(q) = outcome else {
                panic!("query")
            };
            assert_eq!(described, q.columns, "{path}: {sql}");
        }
    }
}

/// DDL の無い Tx では、単独の系列の派生表も値を返す。
#[test]
fn standalone_series_is_readable_in_a_transaction_without_ddl() {
    let (core, _g) = world("sql4530-derived-plain-txn", false);
    let mut s = session_for("alice");
    let mut t = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut t, "BEGIN");
    tx_ok(&core, &mut s, &mut t, "SET search_path TO s0, public");
    let out = verdict(&tx_as(
        &core,
        "alice",
        &mut s,
        &mut t,
        &format!("SELECT * FROM {SERIES_FN} AS r"),
    ));
    assert_eq!(
        out,
        "rows [[SignedInteger(1), Text(\"s0\")], [SignedInteger(2), Text(\"public\")]]"
    );
}

/// 系列の本文の `WHERE` と、集計・`DISTINCT`・`ORDER BY`・`LIMIT` の併用は、簡易・拡張・Describe が
/// 一致し、準備済み文も Execute 時点の `search_path` に従う。
#[test]
fn series_body_conditions_follow_the_path_in_both_protocols() {
    let (core, _g) = world("sql4530-derived-series-where", false);
    let mut s = session_for("alice");
    let mut t = core.new_session_transaction();
    let series = "FROM generate_series(1, 3) AS s(r)";
    let on_s0 = "WHERE current_schema() = 's0'";
    let any_s0 = "WHERE 's0' = ANY (current_schemas(false))";
    let all = "rows [[SignedInteger(1)], [SignedInteger(2)], [SignedInteger(3)]]";
    let desc = "rows [[SignedInteger(3)], [SignedInteger(2)], [SignedInteger(1)]]";
    // (本文, path が `public` の行, path が `s0, public` の行)
    let cases = [
        (format!("SELECT s.r {series} {on_s0}"), "rows []", all),
        (format!("SELECT s.r {series} {any_s0}"), "rows []", all),
        (
            format!("SELECT count(*) {series} {on_s0}"),
            "rows [[Integer(0)]]",
            "rows [[Integer(3)]]",
        ),
        (
            format!("SELECT count(s.r) {series} {any_s0}"),
            "rows [[Integer(0)]]",
            "rows [[Integer(3)]]",
        ),
        (
            format!("SELECT DISTINCT s.r {series} {on_s0}"),
            "rows []",
            all,
        ),
        (
            format!("SELECT s.r {series} {on_s0} ORDER BY s.r DESC LIMIT 2"),
            "rows []",
            "rows [[SignedInteger(3)], [SignedInteger(2)]]",
        ),
        (
            format!("SELECT s.r {series} ORDER BY current_schema(), s.r DESC"),
            desc,
            desc,
        ),
    ]
    .map(|(body, public, s0)| {
        let sql = format!("SELECT * FROM ({body}) AS d");
        let prepared = core.parse_sql_prepared(&sql).expect("parse");
        (sql, prepared, public, s0)
    });
    for path in ["public", "s0, public", "public"] {
        set_path(&core, &mut s, path);
        for (sql, prepared, public, s0) in &cases {
            let want = if path == "public" { *public } else { *s0 };
            assert_eq!(run(&core, &mut s, sql), want, "{path}: {sql}");
            assert_eq!(
                verdict(&wire_ext(&core, "alice", &mut s, &mut t, sql)),
                want,
                "{path}: {sql}"
            );
            let bound = core.bind_prepared(prepared, &[]).expect("bind");
            assert_eq!(
                verdict(&core.execute_parsed_in_session(&ctx("alice"), &mut s, &bound)),
                want,
                "{path}: {sql}"
            );
            let described = core
                .describe_prepared_in_session(&s, prepared)
                .expect("describe")
                .expect("columns");
            let outcome = core
                .execute_sql_in_session(&ctx("alice"), &mut s, sql)
                .expect("execute");
            let engine::sql::SqlOutcome::Query(q) = outcome else {
                panic!("query")
            };
            assert_eq!(described, q.columns, "{path}: {sql}");
        }
    }
}
