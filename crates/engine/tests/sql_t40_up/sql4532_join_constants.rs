//! JOIN を含む `SELECT` の `WHERE` の定数の項（`true`・`<列> = NULL`）と、派生表の本文の `LIKE $n`
//! （SQL-28・WIRE-12 のポインタ。親 #3562）。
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
    // 派生表の本文と外側（pgjdbc の `WHERE true AND <列> = ?` の形）。
    let sql = "SELECT t.bs FROM (SELECT b.s AS bs, c.id AS cid FROM kb AS b JOIN ka AS c \
               ON c.id = b.aid WHERE true AND c.s = $1) AS t ORDER BY bs";
    assert_eq!(
        bound(&core, sql, &[Some("public")]),
        run(&core, &sql.replace("true AND c.s = $1", "c.s = 'public'"))
    );
    assert_eq!(bound(&core, sql, &[None]), "rows []");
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
    let source = |w: &str| {
        format!(
            "MERGE INTO kt AS t USING (SELECT a.id AS sid FROM ka AS a JOIN kb AS b ON a.id = b.aid \
             WHERE {w}) AS s ON t.id = s.sid WHEN MATCHED THEN UPDATE SET s = 'm'"
        )
    };
    let select = "SELECT id, s FROM kt ORDER BY id";
    let before = run(&core, select);
    let out = run(&core, &source("a.s = NULL"));
    assert!(!out.contains('|'), "{out}");
    assert_eq!(run(&core, select), before);
    let out = run(&core, &source("true AND b.id = 3"));
    assert!(!out.contains('|'), "{out}");
    assert_eq!(
        run(&core, select),
        "rows [[SignedInteger(1), Text(\"x\")], [SignedInteger(2), Text(\"m\")]]"
    );
}

#[test]
fn quoted_names_stay_columns() {
    let (core, _g) = world("sql4532-const-quoted");
    for q in [
        "CREATE TABLE kq (id BIGINT PRIMARY KEY, \"true\" BOOLEAN)",
        "INSERT INTO kq (id, \"true\") VALUES (1, false), (2, true)",
    ] {
        auto(&core, "alice", q);
    }
    let sql = |w: &str| {
        format!("SELECT q.id FROM kq AS q JOIN ka AS a ON a.id = q.id WHERE {w} ORDER BY q.id")
    };
    assert_eq!(
        run(&core, &sql("\"true\"")),
        "rows [[SignedInteger(2)]]",
        "引用付きは列"
    );
    assert_eq!(
        run(&core, &sql("true")),
        "rows [[SignedInteger(1)], [SignedInteger(2)]]",
        "裸の語は定数"
    );
}

/// 定数の項は最上位の `AND` の要素だけ。`OR` の下・括弧の中・定数 `false`・ON・結合 DML は従来どおり。
// tracked: #4532
#[test]
fn other_constant_shapes_stay_rejected() {
    let (core, _g) = world("sql4532-const-rej");
    for w in [
        "false",
        "NULL",
        "(true)",
        "(a.s = NULL)",
        "a.id = 1 AND (b.s = NULL)",
        "a.id < NULL",
        "true = true",
    ] {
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

/// 本文の `LIKE $n` は定数を書いた文と同じ結果で、NULL は該当なし。
#[test]
fn like_parameters_match_the_literal_form() {
    let (core, _g) = world("sql4532-like");
    for join in JOINS {
        let body = |w: &str| {
            format!(
                "SELECT t.cs, t.bs FROM (SELECT c.s AS cs, b.s AS bs FROM ka AS c {join} kb AS b \
                 ON c.id = b.aid WHERE {w}) AS t ORDER BY cs, bs"
            )
        };
        for pattern in ["p%", "%", "p\\%x", "oth_r", "none"] {
            let expected = run(&core, &body(&format!("c.s LIKE '{pattern}'")));
            assert!(expected.starts_with("rows"), "{pattern}: {expected}");
            assert_eq!(
                bound(&core, &body("c.s LIKE $1"), &[Some(pattern)]),
                expected,
                "{join} {pattern}"
            );
        }
        assert_eq!(bound(&core, &body("c.s LIKE $1"), &[None]), "rows []");
        let expected = run(&core, &body("c.v LIKE 'p%' AND b.s LIKE 'a'"));
        assert_eq!(expected, "rows [[Text(\"public\"), Text(\"a\")]]", "{join}");
        let sql = body("c.v LIKE $1 AND b.s LIKE $2");
        assert_eq!(bound(&core, &sql, &[Some("p%"), Some("a")]), expected);
        assert_eq!(bound(&core, &sql, &[None, Some("a")]), "rows []");
        assert_eq!(bound(&core, &sql, &[Some("p%"), None]), "rows []");
    }
}

/// `LIKE $n` は、本文の実表の `TEXT`・`VARCHAR` の列だけ。それ以外の位置と型は `42601`。
// tracked: #4532
#[test]
fn like_parameters_outside_the_accepted_positions_stay_unsupported() {
    let (core, _g) = world("sql4532-like-rej");
    for q in [
        "CREATE TABLE la (id BIGINT PRIMARY KEY, c CHAR(3))",
        "CREATE TABLE lb (id BIGINT PRIMARY KEY, c CHAR(3))",
    ] {
        auto(&core, "alice", q);
    }
    let d = "(SELECT b.aid AS ba, b.s AS dbs FROM kb AS b JOIN ka AS c ON c.id = b.aid) AS d";
    let body = |w: &str| {
        format!("SELECT t.id FROM (SELECT x.id AS id FROM la AS x JOIN lb AS y USING (c) WHERE {w}) AS t")
    };
    for sql in [
        format!("SELECT a.id FROM ka AS a JOIN {d} ON a.id = d.ba WHERE a.s LIKE $1"),
        format!("SELECT a.id FROM ka AS a JOIN {d} ON a.id = d.ba WHERE dbs LIKE $1"),
        format!(
            "SELECT t.dbs FROM {} WHERE t.dbs LIKE $1",
            d.replace("AS d", "AS t")
        ),
        // `USING` で統合した `char(n)` の列と、単独の `char(n)` の列。
        body("c LIKE $1"),
        body("x.c LIKE $1"),
        "SELECT t.id FROM (SELECT c.id AS id FROM kb AS b JOIN ka AS c ON c.id = b.aid \
         WHERE c.k LIKE $1) AS t"
            .to_string(),
        "SELECT t.id FROM (SELECT c.id AS id FROM kb AS b JOIN ka AS c ON c.id = b.aid \
         WHERE c.id LIKE $1) AS t"
            .to_string(),
        "SELECT a.id FROM ka AS a JOIN kb AS b ON a.id = b.aid WHERE a.s LIKE $1".to_string(),
        "SELECT id FROM ka WHERE s LIKE $1".to_string(),
    ] {
        let out = bound(&core, &sql, &[Some("x")]);
        assert!(out.starts_with("42601|"), "{sql}: {out}");
    }
}

/// 本文の `LIKE $n` の列の有無は `=` と同じく定数を書いた文の応答になり、権限の無いロールと他テナントに
/// `=` で分からないことを見せない。
#[test]
fn like_parameters_reveal_no_more_than_equality() {
    let (core, _g) = world("sql4532-like-leak");
    let mut operator = session_for("alice");
    operator.allow_ddl();
    for sql in ["CREATE ROLE ra", "CREATE ROLE rb"] {
        let out = verdict(&core.execute_sql_in_session(&ctx("alice"), &mut operator, sql));
        assert!(!out.contains('|'), "{sql}: {out}");
    }
    let respond = |tenant: &str, role: bool, sql: &str| {
        let mut session = session_for(tenant);
        if role {
            session = SessionState::default();
            assert!(session.bind_resolution_tenant("alice"));
            session.bind_role_ids(2, 2);
        }
        let out = core.parse_sql_prepared(sql).and_then(|prepared| {
            core.describe_prepared_in_session(&session, &prepared)?;
            let parsed = core.bind_prepared(&prepared, &[Some(b"x".to_vec())])?;
            core.execute_parsed_in_session(&ctx(tenant), &mut session, &parsed)
        });
        verdict(&out)
    };
    let sql = |w: &str| {
        format!("SELECT t.id FROM (SELECT c.id AS id FROM ka AS c JOIN kb AS b ON c.id = b.aid WHERE {w}) AS t")
    };
    for (tenant, role) in [("bob", false), ("carol", false), ("alice", true)] {
        for column in ["c.s", "c.nosuch"] {
            assert_eq!(
                respond(tenant, role, &sql(&format!("{column} LIKE $1"))),
                respond(tenant, role, &sql(&format!("{column} = $1"))),
                "{tenant} {role} {column}"
            );
        }
    }
}

/// 本文の `LIKE $n` の列の有無は `=` と同じ応答になり、権限の無いロールと他テナントに `=` で
/// 分からないことを見せない。
#[test]
fn like_parameters_reveal_no_more_than_equality() {
    let (core, _g) = world("sql4532-like-leak");
    let mut operator = session_for("alice");
    operator.allow_ddl();
    for sql in ["CREATE ROLE ra", "CREATE ROLE rb"] {
        let out = verdict(&core.execute_sql_in_session(&ctx("alice"), &mut operator, sql));
        assert!(!out.contains('|'), "{sql}: {out}");
    }
    let respond = |tenant: &str, role: bool, sql: &str| {
        let mut session = session_for(tenant);
        if role {
            session = SessionState::default();
            assert!(session.bind_resolution_tenant("alice"));
            session.bind_role_ids(2, 2);
        }
        let out = core.parse_sql_prepared(sql).and_then(|prepared| {
            core.describe_prepared_in_session(&session, &prepared)?;
            let parsed = core.bind_prepared(&prepared, &[Some(b"x".to_vec())])?;
            core.execute_parsed_in_session(&ctx(tenant), &mut session, &parsed)
        });
        verdict(&out)
    };
    let sql = |w: &str| {
        format!(
            "SELECT t.id FROM (SELECT c.id AS id FROM ka AS c JOIN kb AS b ON c.id = b.aid \
             WHERE {w}) AS t"
        )
    };
    for (tenant, role) in [("bob", false), ("carol", false), ("alice", true)] {
        for column in ["c.s", "c.nosuch"] {
            assert_eq!(
                respond(tenant, role, &sql(&format!("{column} LIKE $1"))),
                respond(tenant, role, &sql(&format!("{column} = $1"))),
                "{tenant} {role} {column}"
            );
        }
    }
}

/// 定数の項を併用しても、読み取り権限と RLS は変わらない。
#[test]
fn constant_conjuncts_keep_privileges_and_row_policies() {
    let (core, _g) = world("sql4532-const-acl");
    let mut operator = session_for("alice");
    operator.allow_ddl();
    for sql in ["CREATE ROLE ra", "CREATE ROLE rb"] {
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
    // 本文の `LIKE` の値と NULL の束縛も同じ権限と行ポリシーの下で読む。
    let like = "SELECT t.bs FROM (SELECT b.s AS bs FROM kb AS b JOIN ka AS a ON a.id = b.aid \
                WHERE b.s LIKE $1) AS t ORDER BY bs";
    let bound_as_reader = |value: Option<&str>| {
        let mut reader = SessionState::default();
        assert!(reader.bind_resolution_tenant("alice"));
        reader.bind_role_ids(2, 2);
        let prepared = core.parse_sql_prepared(like).expect("parse");
        let value = value.map(|v| v.as_bytes().to_vec());
        let out = core
            .bind_prepared_in_session(&reader, &prepared, &[value])
            .and_then(|p| core.execute_parsed_in_session(&ctx("alice"), &mut reader, &p));
        verdict(&out)
    };
    assert_eq!(bound_as_reader(Some("%")), "rows [[Text(\"b\")]]");
    assert_eq!(bound_as_reader(None), "rows []");
    as_owner(&mut owner, "REVOKE SELECT ON ka FROM rb");
    for value in [Some("%"), None] {
        let out = bound_as_reader(value);
        assert!(out.starts_with("42501|"), "{out}");
    }
    as_owner(&mut owner, "GRANT SELECT ON ka TO rb");
    // 列単位の権限だけのロールも、定数の項の語を列として数えない。
    as_owner(&mut owner, "REVOKE SELECT ON ka FROM rb");
    as_owner(&mut owner, "GRANT SELECT (id, s) ON ka TO rb");
    assert_eq!(
        as_reader(&joined("JOIN", "WHERE true")),
        "rows [[SignedInteger(1), SignedInteger(2)]]"
    );
    assert_eq!(as_reader(&joined("JOIN", "WHERE a.s = NULL")), "rows []");
    let out = as_reader(&joined("JOIN", "WHERE a.k = NULL"));
    assert!(out.starts_with("42501|"), "{out}");
    // 列単位の権限だけのロールも、定数の項の語を列として数えない。
    as_owner(&mut owner, "REVOKE SELECT ON ka FROM rb");
    as_owner(&mut owner, "GRANT SELECT (id, s) ON ka TO rb");
    assert_eq!(
        as_reader(&joined("JOIN", "WHERE true")),
        "rows [[SignedInteger(1), SignedInteger(2)]]"
    );
    assert_eq!(as_reader(&joined("JOIN", "WHERE a.s = NULL")), "rows []");
    let out = as_reader(&joined("JOIN", "WHERE a.k = NULL"));
    assert!(out.starts_with("42501|"), "{out}");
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
