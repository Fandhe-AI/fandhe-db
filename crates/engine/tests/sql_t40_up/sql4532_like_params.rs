//! 派生表を含む文の `<列> LIKE $n`（WIRE-12・SQL-54 のポインタ。親 #3562・#4532）。
//!
//! 検証する契約: 束縛した文は定数を書いた文と同じ結果になる／パターンの型は列によらず `text`／NULL の束縛は
//! PostgreSQL 17 と同じく該当なし／受理する形の外は `42601`／権限と RLS は定数を書いた文と同じ。

use engine::core::EngineCore;
use engine::sql::mode::SessionState;
use engine::sql::params::{DeclaredParamType, PreparedParamType};

use crate::sql3748_common::{auto, base_world, ctx, session_for, verdict};

fn world(label: &str) -> (EngineCore, crate::temp_db::CleanupGuard) {
    let (core, g) = base_world(label, false);
    for q in [
        "CREATE TABLE ns (id BIGINT PRIMARY KEY, name TEXT, k INTEGER)",
        "CREATE TABLE ct (id BIGINT PRIMARY KEY, nsid INTEGER, name TEXT, v VARCHAR(10), k INTEGER, \
         c5 CHAR(5), dt DATE, b BOOLEAN)",
        "INSERT INTO ns (id, name, k) VALUES (1, 'public', 10), (2, 'pub_x', 20)",
        "INSERT INTO ct (id, nsid, name, v, k) VALUES (1, 1, 'abc', 'abc', 1), (2, 1, 'aXc', 'x', 2), \
         (3, 2, 'a%c', 'a%c', 3), (4, 2, '', '', 4), (5, 1, NULL, NULL, 5)",
    ] {
        auto(&core, "alice", q);
    }
    (core, g)
}

fn run_as(core: &EngineCore, tenant: &str, session: &mut SessionState, sql: &str) -> String {
    verdict(&core.execute_sql_in_session(&ctx(tenant), session, sql))
}

/// Parse → Describe → Bind → Execute。Describe の列と実行結果の列が一致することも確かめる。
fn bound_in(
    core: &EngineCore,
    tenant: &str,
    session: &mut SessionState,
    sql: &str,
    values: &[Option<&str>],
) -> String {
    let mut run = || {
        let prepared = core.parse_sql_prepared_with_declared_in_session(session, sql, &[])?;
        let described = core.describe_prepared_in_session(session, &prepared)?;
        let values: Vec<_> = values
            .iter()
            .map(|v| v.map(|v| v.as_bytes().to_vec()))
            .collect();
        let parsed = core.bind_prepared_in_session(session, &prepared, &values)?;
        let out = core.execute_parsed_in_session(&ctx(tenant), session, &parsed);
        if let (Some(columns), Ok(engine::sql::SqlOutcome::Query(r))) = (&described, &out) {
            assert_eq!(columns, &r.columns, "{sql}");
        }
        out
    };
    verdict(&run())
}

fn bound(core: &EngineCore, sql: &str, values: &[Option<&str>]) -> String {
    bound_in(core, "alice", &mut session_for("alice"), sql, values)
}

fn literal(core: &EngineCore, sql: &str) -> String {
    run_as(core, "alice", &mut session_for("alice"), sql)
}

/// `$n` を受理する位置ごとの文。`{p}` は `ct` の列の条件。
const POSITIONS: [&str; 5] = [
    // JOIN を本文に持つ派生表の本文。
    "SELECT d.id FROM (SELECT c.id AS id FROM ct AS c JOIN ns AS n ON c.nsid = n.id WHERE c.{p}) AS d \
     ORDER BY id",
    // その派生表だけを読む外側。
    "SELECT * FROM (SELECT c.id AS id, c.name, c.v, c.k FROM ct AS c JOIN ns AS n ON c.nsid = n.id) AS d \
     WHERE true AND {p} ORDER BY id",
    "SELECT d.id FROM (SELECT c.id AS id, c.name, c.v, c.k FROM ct AS c JOIN ns AS n ON c.nsid = n.id \
     WHERE n.name LIKE 'pub%') AS d WHERE d.{p} ORDER BY id",
    // 派生表と実表の JOIN の外側。
    "SELECT c.id FROM ct AS c JOIN (SELECT a.id AS i FROM ct AS a JOIN ns AS n ON a.nsid = n.id) AS d \
     ON c.id = d.i WHERE c.{p} ORDER BY id",
    // 窓関数を持つ本文。
    "SELECT d.id, d.rn FROM (SELECT c.id AS id, row_number() OVER (PARTITION BY n.id ORDER BY c.id) AS rn \
     FROM ct AS c JOIN ns AS n ON c.nsid = n.id WHERE c.{p}) AS d ORDER BY id",
];

#[test]
fn like_parameters_match_the_literal_form_at_every_position() {
    let (core, _g) = world("sql4532-like");
    for template in POSITIONS {
        let mut seen = std::collections::BTreeSet::new();
        for column in ["name", "v"] {
            let sql = template.replace("{p}", &format!("{column} LIKE $1"));
            for value in ["a%c", "a_c", "%", "", "a\\%c", "zz%", "ABC", "x'; --"] {
                let quoted = format!("'{}'", value.replace('\'', "''"));
                let expected = literal(&core, &sql.replace("$1", &quoted));
                assert!(expected.starts_with("rows"), "{sql} {value}: {expected}");
                assert_eq!(
                    bound(&core, &sql, &[Some(value)]),
                    expected,
                    "{sql} {value}"
                );
                seen.insert(expected);
            }
        }
        assert!(seen.len() >= 4, "{template}: {seen:?}");
    }
}

/// 1 つの文の複数の位置・番号の順・再利用。pgjdbc の `getColumns` と同じ並び（本文に 2 つ、外側に 1 つ）を含む。
#[test]
fn like_parameters_combine_across_the_body_and_the_outer_where() {
    let (core, _g) = world("sql4532-like-mix");
    let body = "SELECT n.name AS ns, c.name AS nm, c.id AS id, c.k AS k, \
                row_number() OVER (PARTITION BY n.id ORDER BY c.id) AS rn \
                FROM ct AS c JOIN ns AS n ON c.nsid = n.id WHERE ";
    for (inner, outer, values, selected) in [
        (
            "n.name LIKE $1 AND c.v LIKE $2",
            "true AND nm LIKE $3",
            vec!["pub%", "a%", "a_c"],
            vec![1, 3],
        ),
        (
            "n.name LIKE $2 AND c.v LIKE $3",
            "true AND nm LIKE $1",
            vec!["a%", "public", "%"],
            vec![1, 2],
        ),
        (
            "c.k = $1 AND n.name LIKE $2",
            "nm LIKE $3",
            vec!["3", "pub_x", "a%"],
            vec![3],
        ),
        (
            "c.name LIKE $1 AND c.v LIKE $1",
            "nm LIKE $1",
            vec!["a%c"],
            vec![1, 3],
        ),
    ] {
        let sql = format!("SELECT * FROM ({body}{inner}) c WHERE {outer} ORDER BY ns, c.id");
        let values: Vec<_> = values.into_iter().map(Some).collect();
        let mut text = sql.clone();
        for (i, v) in values.iter().enumerate() {
            text = text.replace(
                &format!("${}", i + 1),
                &v.map(|v| {
                    if v == "3" {
                        v.to_string()
                    } else {
                        format!("'{v}'")
                    }
                })
                .unwrap_or_default(),
            );
        }
        let expected = literal(&core, &text);
        for id in 1..=5 {
            let found = expected.contains(&format!("SignedInteger({id})"));
            assert!(!selected.contains(&id) || found, "{text}: {expected}");
        }
        assert_eq!(
            expected.matches("], [").count() + 1,
            selected.len(),
            "{text}: {expected}"
        );
        assert_eq!(bound(&core, &sql, &values), expected, "{sql}");
    }
}

#[test]
fn null_patterns_match_no_rows() {
    let (core, _g) = world("sql4532-like-null");
    for template in POSITIONS {
        for column in ["name", "v"] {
            let sql = template.replace("{p}", &format!("{column} LIKE $1"));
            assert_eq!(bound(&core, &sql, &[None]), "rows []", "{sql}");
        }
        // 列の解決と型の検査は、値を束縛した文と同じ。
        for column in ["k", "nosuch"] {
            let sql = template.replace("{p}", &format!("{column} LIKE $1"));
            let expected = bound(&core, &sql, &[Some("x")]);
            assert!(expected.contains('|'), "{sql}: {expected}");
            assert_eq!(bound(&core, &sql, &[None]), expected, "{sql}");
            let prepared = core.parse_sql_prepared(&sql).expect("parse");
            let code = |value: Option<&[u8]>| {
                let parsed = core.bind_prepared(&prepared, &[value.map(<[u8]>::to_vec)]);
                verdict(&parsed.and_then(|p| {
                    core.execute_parsed_in_session(&ctx("alice"), &mut session_for("alice"), &p)
                }))
            };
            assert_eq!(code(None), code(Some(b"x")), "{sql}");
        }
    }
    // 集計の外側・外部結合でも行が残らない。
    let sql = "SELECT c.id FROM ct AS c LEFT JOIN (SELECT a.id AS i FROM ct AS a JOIN ns AS n \
               ON a.nsid = n.id) AS d ON c.id = d.i WHERE c.name LIKE $1 AND c.v LIKE $2";
    assert_eq!(bound(&core, sql, &[Some("%"), None]), "rows []");
    assert_eq!(bound(&core, sql, &[None, Some("%")]), "rows []");
    assert_ne!(bound(&core, sql, &[Some("%"), Some("%")]), "rows []");
}

/// パターンの型は列によらず `text`。表の権限があるロールでは、宣言型は `text`・`varchar` だけを受理し、`bpchar` は `42601`
/// （末尾の空白の扱いが PostgreSQL 17 と違うため）、ほかは列の型によらず `42883`。権限の無いロールはどれも `42501`。
#[test]
fn patterns_are_text_and_reject_other_declared_types() {
    let (core, _g) = world("sql4532-like-types");
    let session = session_for("alice");
    for template in POSITIONS {
        for column in ["name", "v", "k", "nosuch"] {
            let sql = template.replace("{p}", &format!("{column} LIKE $1"));
            for declared in [
                None,
                Some(DeclaredParamType::Text),
                Some(DeclaredParamType::Varchar),
            ] {
                let prepared = core
                    .parse_sql_prepared_with_declared_in_session(&session, &sql, &[declared])
                    .unwrap_or_else(|e| panic!("{sql}: {}", e.wire_code()));
                assert_eq!(prepared.param_types(), [PreparedParamType::Text], "{sql}");
            }
            let out = core.parse_sql_prepared_with_declared_in_session(
                &session,
                &sql,
                &[Some(DeclaredParamType::Bpchar)],
            );
            assert_eq!(
                out.map(|_| ()).expect_err(&sql).wire_code(),
                "42601",
                "{sql}"
            );
            for declared in [
                DeclaredParamType::Int4,
                DeclaredParamType::Bool,
                DeclaredParamType::Date,
                DeclaredParamType::Bytea,
            ] {
                let out = core.parse_sql_prepared_with_declared_in_session(
                    &session,
                    &sql,
                    &[Some(declared)],
                );
                let code = out.map(|_| ()).expect_err(&sql).wire_code();
                assert_eq!(code, "42883", "{sql} {declared:?}");
            }
        }
    }
}

// tracked: #4532
#[test]
fn like_forms_outside_the_accepted_shape_stay_unsupported() {
    let (core, _g) = world("sql4532-like-rej");
    for template in POSITIONS {
        for predicate in [
            "name NOT LIKE $1",
            "name ILIKE $1",
            "name LIKE $1 ESCAPE '!'",
            "name LIKE 'a' ESCAPE $1",
            "name LIKE $1::text",
            "name LIKE ($1)",
            "name LIKE $1 || '%'",
            "name LIKE ANY($1)",
            "name LIKE $1 OR k = 1",
            "name LIKE $1 AND k > $2",
        ] {
            let sql = template.replace("{p}", predicate);
            let out = bound(&core, &sql, &[Some("a"), Some("1")]);
            assert!(out.starts_with("42601|"), "{sql}: {out}");
        }
    }
    let body = "SELECT c.id AS id, c.name FROM ct AS c JOIN ns AS n ON c.nsid = n.id";
    for sql in [
        format!("SELECT id FROM ({body}) AS d WHERE $1 LIKE name"),
        format!("SELECT id FROM ({body}) AS d WHERE (name LIKE $1)"),
        format!("SELECT id FROM ({body}) AS d WHERE name = $1"),
        format!("SELECT count(*) FROM ({body}) AS d WHERE name LIKE $1"),
        format!("SELECT id FROM ({body}) AS d WHERE name LIKE $1 LIMIT $2"),
        format!("SELECT id FROM ({body} ORDER BY c.id) AS d WHERE name LIKE $1"),
        format!("SELECT id FROM ({body}) AS d WHERE name LIKE $1 UNION SELECT id FROM ct"),
        "SELECT id FROM (SELECT id, name FROM ct) AS d WHERE name LIKE $1".to_string(),
        "SELECT id FROM (SELECT id FROM ct WHERE name LIKE $1) AS d".to_string(),
    ] {
        let out = bound(&core, &sql, &[Some("a"), Some("1")]);
        assert!(out.starts_with("42601|"), "{sql}: {out}");
    }
}

/// 読み取り権限・RLS・テナント境界は定数を書いた文と同じ。権限の無いロールの応答は、パターン・列の有無・型によらない。
#[test]
fn like_parameters_respect_privileges_and_row_policies() {
    let (core, _g) = world("sql4532-like-acl");
    let mut operator = session_for("alice");
    operator.allow_ddl();
    for sql in ["CREATE ROLE ra", "CREATE ROLE rb"] {
        let out = run_as(&core, "alice", &mut operator, sql);
        assert!(!out.contains('|'), "{sql}: {out}");
    }
    let role = |id: u64| {
        let mut s = SessionState::default();
        assert!(s.bind_resolution_tenant("alice"));
        s.bind_role_ids(id, id);
        s
    };
    let grant = |sql: &str| {
        let mut owner = role(1);
        owner.allow_ddl();
        let out = run_as(&core, "alice", &mut owner, sql);
        assert!(!out.contains('|'), "{sql}: {out}");
    };
    let mut denials = std::collections::BTreeSet::new();
    for given in [None, Some("GRANT SELECT ON ns TO rb")] {
        if let Some(sql) = given {
            grant(sql);
        }
        for template in POSITIONS {
            for column in ["name", "k", "nosuch"] {
                let sql = template.replace("{p}", &format!("{column} LIKE $1"));
                for declared in [
                    None,
                    Some(DeclaredParamType::Int4),
                    Some(DeclaredParamType::Bpchar),
                ] {
                    let out = core.parse_sql_prepared_with_declared_in_session(
                        &role(2),
                        &sql,
                        &[declared],
                    );
                    let e = out.map(|_| ()).expect_err(&sql);
                    denials.insert(format!("{}|{e}", e.wire_code()));
                }
                denials.insert(run_as(
                    &core,
                    "alice",
                    &mut role(2),
                    &sql.replace("$1", "'x'"),
                ));
            }
            let shared = template.replace("{p}", "k = $1 AND name LIKE $1");
            let out = core.parse_sql_prepared_with_declared_in_session(&role(2), &shared, &[]);
            let e = out.map(|_| ()).expect_err(&shared);
            denials.insert(format!("{}|{e}", e.wire_code()));
        }
    }
    assert_eq!(denials.len(), 1, "{denials:?}");
    assert!(
        denials.iter().all(|d| d.starts_with("42501|")),
        "{denials:?}"
    );

    grant("GRANT SELECT ON ct TO rb");
    let sqls = POSITIONS.map(|t| t.replace("{p}", "name LIKE $1"));
    let all: Vec<_> = sqls
        .iter()
        .map(|sql| bound_in(&core, "alice", &mut role(2), sql, &[Some("a%")]))
        .collect();
    grant("ALTER TABLE ct ENABLE ROW LEVEL SECURITY");
    grant("CREATE POLICY p_sel ON ct FOR SELECT USING (k > 1)");
    for (sql, all) in sqls.iter().zip(&all) {
        assert!(all.starts_with("rows [["), "{sql}: {all}");
        let text = sql.replace("$1", "'a%'");
        let restricted = bound_in(&core, "alice", &mut role(2), sql, &[Some("a%")]);
        assert_eq!(
            restricted,
            run_as(&core, "alice", &mut role(2), &text),
            "{sql}"
        );
        assert_ne!(&restricted, all, "{sql}");
        for tenant in ["bob", "carol"] {
            let expected = run_as(&core, tenant, &mut session_for(tenant), &text);
            let mut session = session_for(tenant);
            let out = bound_in(&core, tenant, &mut session, sql, &[Some("a%")]);
            assert_eq!(out, expected, "{tenant} {sql}");
        }
    }
}

/// 窓関数を持つ本文の `<実表の列> = $n` も受理する。束縛した文は定数を書いた文と同じ結果になり、NULL は該当なし。
/// `bpchar` の宣言は `42601`（`LIKE $n` を持つ文の等値も同じ）。
#[test]
fn window_body_equality_parameters_are_accepted() {
    let (core, _g) = world("sql4532-like-window-eq");
    let window = POSITIONS[4];
    let session = session_for("alice");
    for (column, value, literal_value) in [("k", "3", "3"), ("name", "abc", "'abc'")] {
        let sql = window.replace("{p}", &format!("{column} = $1"));
        let expected = literal(&core, &sql.replace("$1", literal_value));
        assert!(expected.starts_with("rows [["), "{sql}: {expected}");
        assert_eq!(bound(&core, &sql, &[Some(value)]), expected, "{sql}");
        assert_eq!(bound(&core, &sql, &[None]), "rows []", "{sql}");
    }
    for sql in [
        window.replace("{p}", "name = $1"),
        window.replace("{p}", "v = $1"),
        POSITIONS[0].replace("{p}", "v = $1 AND c.name LIKE $2"),
        POSITIONS[3].replace("{p}", "v = $1 AND c.name LIKE $2"),
    ] {
        let out = core.parse_sql_prepared_with_declared_in_session(
            &session,
            &sql,
            &[Some(DeclaredParamType::Bpchar)],
        );
        assert_eq!(
            out.map(|_| ()).expect_err(&sql).wire_code(),
            "42601",
            "{sql}"
        );
    }
}

/// 同じ番号を、文字列でない列の比較と `LIKE` の両方に使う文は `42883`（並びの順によらない）。文字列の列どうしは受理する。
#[test]
fn a_parameter_shared_by_an_integer_column_and_a_pattern_is_rejected() {
    let (core, _g) = world("sql4532-like-shared");
    // 派生表 1 つだけの外側の等値は受理しないので、等値を置ける位置だけを見る。
    for template in [POSITIONS[0], POSITIONS[3], POSITIONS[4]] {
        for predicate in ["k = $1 AND c.name LIKE $1", "name LIKE $1 AND c.k = $1"] {
            let sql = template.replace("{p}", predicate);
            let out = core.parse_sql_prepared(&sql);
            assert_eq!(
                out.map(|_| ()).expect_err(&sql).wire_code(),
                "42883",
                "{sql}"
            );
        }
        let sql = template.replace("{p}", "name = $1 AND c.v LIKE $1");
        let expected = literal(&core, &sql.replace("$1", "'abc'"));
        assert!(expected.starts_with("rows [["), "{sql}: {expected}");
        assert_eq!(bound(&core, &sql, &[Some("abc")]), expected, "{sql}");
    }
}

/// `CASE` の中の `AND` に挟まれた `$n` は、受理位置にしない。
// tracked: #4532
#[test]
fn parameters_inside_a_case_expression_stay_unsupported() {
    let (core, _g) = world("sql4532-like-case");
    for template in POSITIONS {
        for op in ["LIKE", "="] {
            let column = if template.contains("d.{p}") || template.contains("AND {p}") {
                "d.name"
            } else {
                "c.name"
            };
            let case = format!(
                "CASE WHEN {column} IS NULL THEN true AND {column} {op} $1 AND true END IS NULL"
            );
            let sql = template
                .replace("c.{p}", &case)
                .replace("d.{p}", &case)
                .replace("{p}", &case);
            let out = core.parse_sql_prepared(&sql);
            assert_eq!(
                out.map(|_| ()).expect_err(&sql).wire_code(),
                "42601",
                "{sql}"
            );
        }
    }
}

/// NULL を束縛した `LIKE $n` が増やす述語は文あたり 1 つ。値を束縛した文が述語の数の上限（256）ちょうどのときだけ、
/// NULL の束縛は `54000` になる。
#[test]
fn null_patterns_add_one_predicate_per_statement() {
    let (core, _g) = world("sql4532-like-leaves");
    let many = |n: usize| {
        let predicate = vec!["name LIKE $1"; n].join(" AND c.");
        POSITIONS[0].replace("{p}", &predicate)
    };
    for n in [129, 255] {
        assert_eq!(bound(&core, &many(n), &[None]), "rows []", "{n}");
        assert!(bound(&core, &many(n), &[Some("%")]).starts_with("rows [["));
    }
    assert!(bound(&core, &many(256), &[Some("%")]).starts_with("rows [["));
    assert!(bound(&core, &many(256), &[None]).starts_with("54000|"));
    // 外側と本文の両方に置いても同じ。
    let sql = POSITIONS[2].replace("{p}", "name LIKE $1");
    assert_eq!(bound(&core, &sql, &[None]), "rows []");
    let mixed = "SELECT d.id FROM (SELECT c.id AS id, c.name AS nm FROM ct AS c JOIN ns AS n \
                 ON c.nsid = n.id WHERE c.name LIKE $1 AND c.v LIKE $2) AS d WHERE nm LIKE $3";
    for values in [[None, Some("%"), Some("%")], [Some("%"), None, None]] {
        assert_eq!(bound(&core, mixed, &values), "rows []", "{values:?}");
    }
}

/// `LIKE $n` に使えない列は Parse では通り、Describe(S) が定数を書いた文と同じ誤りを返す。末尾が `\` のパターンは Bind の後に
/// `22025`。
// intentional: docs/design/system-catalog-tenant-boundary.md
#[test]
fn unsupported_columns_and_patterns_report_where_postgresql_differs() {
    let (core, _g) = world("sql4532-like-diff");
    let session = session_for("alice");
    for template in POSITIONS {
        for (column, code) in [
            ("k", "22000"),
            ("c5", "22000"),
            ("dt", "22000"),
            ("b", "22000"),
            ("nosuch", "42703"),
        ] {
            let sql = template
                .replace("c.name, c.v, c.k", "c.name, c.v, c.k, c.c5, c.dt, c.b")
                .replace("{p}", &format!("{column} LIKE $1"));
            let prepared = core.parse_sql_prepared(&sql).expect("parse");
            let described = core.describe_prepared_in_session(&session, &prepared);
            assert_eq!(
                described.map(|_| ()).expect_err(&sql).wire_code(),
                code,
                "{sql}"
            );
        }
        let sql = template.replace("{p}", "name LIKE $1");
        let out = bound(&core, &sql, &[Some("ab\\")]);
        assert!(out.starts_with("22025|"), "{sql}: {out}");
    }
}

/// 集計を持つ本文は、窓関数を併せても `$n` を受理しない（本文が空でも行が残るので、NULL の束縛の置き換えが成り立たない）。
// tracked: #4532
#[test]
fn aggregate_bodies_do_not_accept_parameters() {
    let (core, _g) = world("sql4532-like-agg");
    let from = "FROM ct AS c JOIN ns AS n ON c.nsid = n.id WHERE c.name LIKE $1";
    for items in [
        "max(c.name) AS m, row_number() OVER () AS rn",
        "coalesce(max(c.name), 'a') AS m, row_number() OVER () AS rn",
        "'a' AS m, count(*) AS k, row_number() OVER () AS rn",
        "count(*) AS m, row_number() OVER () AS rn",
        "max(c.name) OVER () AS m",
        "c.name AS m, count(*) OVER () AS total",
    ] {
        for outer in ["", " WHERE m LIKE $2"] {
            let sql = format!("SELECT d.m FROM (SELECT {items} {from}) AS d{outer}");
            let out = core.parse_sql_prepared(&sql);
            assert_eq!(
                out.map(|_| ()).expect_err(&sql).wire_code(),
                "42601",
                "{sql}"
            );
        }
    }
}

/// `CASE` の中の `$n` は、同じ番号を整数の列の等値と共有していても、入れ子でも、単純形でも受理位置にしない（`42601`）。
/// 上下限の後ろに述語を続けた `BETWEEN` の `AND` でも区切らない。
// tracked: #4532
#[test]
fn case_and_between_conjunctions_never_make_parameter_positions() {
    let (core, _g) = world("sql4532-like-case-shapes");
    for template in POSITIONS {
        let (template, c) = if template.contains("c.{p}") {
            (template.replace("c.{p}", "{p}"), "c.")
        } else if template.contains("d.{p}") {
            (template.replace("d.{p}", "{p}"), "d.")
        } else {
            (template.to_string(), "")
        };
        for predicate in [
            "{c}k = $1 AND CASE WHEN {c}k = 1 THEN true AND {c}name LIKE $1 AND true END IS NULL",
            "{c}k = $1 AND CASE WHEN true THEN CASE WHEN true THEN true END AND {c}name LIKE $1 AND true END IS NULL",
            "{c}k = $1 AND CASE {c}k WHEN 1 THEN CASE {c}k WHEN 2 THEN true AND {c}name LIKE $1 AND true END END IS NULL",
            "{c}name LIKE $1 AND CASE WHEN true THEN true AND {c}k = $2 AND true END",
            "CASE WHEN true THEN true AND {c}k = $1 AND true END",
            "{c}k = $1 AND {c}k BETWEEN 1 AND {c}name LIKE $1",
        ] {
            let sql = template.replace("{p}", &predicate.replace("{c}", c));
            let out = core.parse_sql_prepared(&sql);
            assert_eq!(
                out.map(|_| ()).expect_err(&sql).wire_code(),
                "42601",
                "{sql}"
            );
        }
    }
}

/// 句の語と同じ綴りの列名（`"case"`・`"end"`・`"between"`）は、そのまま受理位置に置ける。
#[test]
fn columns_named_like_clause_words_keep_their_parameter_positions() {
    let (core, _g) = world("sql4532-like-words");
    for q in [
        "CREATE TABLE cw (id BIGINT PRIMARY KEY, \"case\" INTEGER, \"end\" INTEGER, \"between\" TEXT)",
        "INSERT INTO cw (id, \"case\", \"end\", \"between\") VALUES (1, 3, 3, '3'), (2, 4, 4, '4')",
    ] {
        auto(&core, "alice", q);
    }
    let template = "SELECT d.id FROM (SELECT c.id AS id FROM cw AS c JOIN ns AS n ON c.id = n.id WHERE {p}) AS d \
                    ORDER BY id";
    for predicate in [
        "\"case\" = $1 AND \"between\" LIKE $2",
        "\"end\" = $1 AND \"between\" LIKE $2",
        "\"between\" LIKE $2 AND \"case\" = $1",
        "\"case\" = $1 AND \"end\" = $1 AND \"between\" LIKE $2",
    ] {
        let sql = template.replace("{p}", predicate);
        let expected = literal(&core, &sql.replace("$1", "3").replace("$2", "'3'"));
        assert!(expected.starts_with("rows [["), "{sql}: {expected}");
        assert_eq!(
            bound(&core, &sql, &[Some("3"), Some("3")]),
            expected,
            "{sql}"
        );
    }
}

/// `USING`・`NATURAL` で型の違う列を統合する派生表の本文は、定数を書いた文も `$n` を束縛した文も `0A000`（行を返さない）。
/// PostgreSQL 17.11 は、定数の等値と `k = $1` では行を返し、`$1` を `LIKE` と共有する文と `k LIKE` は `42883`。
// tracked: #4532
#[test]
fn merged_join_columns_of_different_types_never_return_rows() {
    let (core, _g) = world("sql4532-like-using");
    for q in [
        "CREATE TABLE ul (id BIGINT PRIMARY KEY, k INTEGER, name TEXT)",
        "CREATE TABLE ur (rid BIGINT PRIMARY KEY, k BIGINT)",
        "INSERT INTO ul (id, k, name) VALUES (1, 3, '3')",
        "INSERT INTO ur (rid, k) VALUES (1, 3)",
    ] {
        auto(&core, "alice", q);
    }
    for join in [
        "ul AS a JOIN ur AS b USING (k)",
        "ul AS a NATURAL JOIN ur AS b",
    ] {
        for predicate in [
            "k = $1 AND a.name LIKE $1",
            "a.name LIKE $1 AND k = $1",
            "k = $1",
            "k LIKE $1",
        ] {
            let sql = format!(
                "SELECT d.id FROM (SELECT a.id AS id FROM {join} WHERE {predicate}) AS d ORDER BY id"
            );
            let literal_form = literal(&core, &sql.replace("$1", "'3'"));
            assert!(literal_form.starts_with("0A000|"), "{sql}: {literal_form}");
            for value in [Some("3"), None] {
                let out = bound(&core, &sql, &[value]);
                assert!(out.starts_with("0A000|"), "{sql} {value:?}: {out}");
            }
        }
    }
}
