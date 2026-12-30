//! 派生表を含む文の `$n` のうち、JOIN を本文に持つ派生表の本文の位置と、NULL の束縛（WIRE-12・SQL-67 の
//! ポインタ。親 #3562）。
//!
//! 検証する契約: 束縛した文は定数を書いた文と同じ結果になる（番号の順・再利用を含む）／NULL の束縛は
//! PostgreSQL 17 と同じく該当なし／受理位置の外は `42601`／読み取り権限と RLS は定数を書いた文と同じ。

use engine::core::EngineCore;
use engine::sql::mode::SessionState;
use engine::sql::params::PreparedParamType;

use crate::sql3748_common::{auto, base_world, ctx, session_for, verdict};

fn world(label: &str) -> (EngineCore, crate::temp_db::CleanupGuard) {
    let (core, g) = base_world(label, false);
    for q in [
        "CREATE TABLE ns (id BIGINT PRIMARY KEY, name TEXT, k INTEGER)",
        "CREATE TABLE ct (id BIGINT PRIMARY KEY, nsid INTEGER, name TEXT, kind TEXT)",
        "INSERT INTO ns (id, name, k) VALUES (1, 'public', 10), (2, 'other', -20)",
        "INSERT INTO ct (id, nsid, name, kind) VALUES \
         (1, 1, 'a', 'p'), (2, 1, 'b', 'u'), (3, 2, 'a', 'p'), (4, NULL, NULL, 'p')",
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
        let prepared = core.parse_sql_prepared(sql)?;
        let described = core.describe_prepared_in_session(session, &prepared)?;
        let values: Vec<_> = values
            .iter()
            .map(|v| v.map(|v| v.as_bytes().to_vec()))
            .collect();
        let parsed = core.bind_prepared(&prepared, &values)?;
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

/// pgjdbc の `getIndexInfo` と同じ形（カタログの表を利用者の表に替える）。`{w}` は本文の WHERE。
fn single(w: &str) -> String {
    format!(
        "SELECT tmp.nm, tmp.cid FROM (SELECT c.name AS nm, c.id AS cid FROM ct AS c \
         JOIN ns AS n ON c.nsid = n.id WHERE {w}) AS tmp ORDER BY cid"
    )
}

#[test]
fn parameters_in_a_join_body_match_the_literal_form() {
    let (core, _g) = world("sql4532-bodyp");
    let mut s = session_for("alice");
    for (predicate, literal, values) in [
        ("n.name = $1", "n.name = 'public'", vec!["public"]),
        ("n.name = $1", "n.name = 'nothing'", vec!["nothing"]),
        ("kind = $1", "kind = 'p'", vec!["p"]),
        (
            "n.name = $2 AND c.name = $1",
            "n.name = 'public' AND c.name = 'b'",
            vec!["b", "public"],
        ),
        (
            "n.name = $1 AND c.name = $2",
            "n.name = 'public' AND c.name = 'a'",
            vec!["public", "a"],
        ),
        (
            "c.name = $1 AND n.name = $1",
            "c.name = 'a' AND n.name = 'a'",
            vec!["a"],
        ),
        (
            "n.k = $1 AND c.kind = 'p'",
            "n.k = -20 AND c.kind = 'p'",
            vec!["-20"],
        ),
        ("c.id = $1", "c.id = 2", vec!["2"]),
        (
            "c.nsid = $1 AND n.id = $1",
            "c.nsid = 1 AND n.id = 1",
            vec!["1"],
        ),
    ] {
        let values: Vec<_> = values.iter().map(|v| Some(*v)).collect();
        let expected = run_as(&core, "alice", &mut s, &single(literal));
        assert!(expected.starts_with("rows"), "{literal}: {expected}");
        assert_eq!(
            bound(&core, &single(predicate), &values),
            expected,
            "{predicate}"
        );
    }
    // 値を変えれば結果が変わる（定数の埋め込み違いが無い）。
    let sql = single("n.name = $1");
    assert_ne!(
        bound(&core, &sql, &[Some("public")]),
        bound(&core, &sql, &[Some("other")])
    );
    // 型は本文の実表の列から引く（派生表の別名と同じ名前の本文の別名は混ざらない）。
    let sql = "SELECT c.nm FROM (SELECT c.name AS nm FROM ct AS c JOIN ns AS n ON c.nsid = n.id \
               WHERE n.k = $2 AND c.name = $1) AS c";
    let prepared = core.parse_sql_prepared(sql).expect("parse");
    let types = prepared.param_types();
    assert_eq!(types.len(), 2);
    assert_ne!(types.first(), types.get(1), "{types:?}");
    assert!(matches!(types.first(), Some(PreparedParamType::Column(_))));
    assert!(bound(&core, sql, &[Some("a"), Some("10")]).starts_with("rows"));
    let out = bound(&core, sql, &[Some("a"), Some("ten")]);
    assert!(out.starts_with("22P02|"), "{out}");
    // 列の型の範囲外は、定数を書いた文と同じ該当なし（単一表の `$n` と同じ。PostgreSQL は `22003`）。
    assert_eq!(
        bound(&core, sql, &[Some("a"), Some("3000000000")]),
        "rows []"
    );
}

#[test]
fn null_parameters_match_no_rows_like_pg() {
    let (core, _g) = world("sql4532-nullp");
    let empty = "rows []";
    for predicate in ["n.name = $1", "n.k = $1", "c.id = $1", "c.name = $1"] {
        assert_eq!(
            bound(&core, &single(predicate), &[None]),
            empty,
            "{predicate}"
        );
    }
    // 同じ番号を 2 箇所で使う形と、値と NULL を混ぜる形。
    let sql = single("c.name = $1 AND n.name = $1");
    assert_eq!(bound(&core, &sql, &[None]), empty);
    let sql = single("c.name = $1 AND n.name = $2");
    assert_eq!(bound(&core, &sql, &[Some("a"), None]), empty);
    assert_eq!(bound(&core, &sql, &[None, Some("public")]), empty);
    // 外側の WHERE の位置。内部結合・外部結合・完全外部結合のどれでも行が残らない。
    let d = "(SELECT c.nsid AS ni FROM ct AS c JOIN ns AS n ON c.nsid = n.id) AS d";
    for join in ["JOIN", "LEFT JOIN", "RIGHT JOIN", "FULL JOIN"] {
        for column in ["a.name", "a.k", "a.id", "name"] {
            let sql =
                format!("SELECT a.id FROM ns AS a {join} {d} ON a.id = d.ni WHERE {column} = $1");
            assert_eq!(bound(&core, &sql, &[None]), empty, "{sql}");
        }
    }
    // 外側が集計でも同じ。
    let sql =
        format!("SELECT count(*) FROM ns AS a LEFT JOIN {d} ON a.id = d.ni WHERE a.name = $1");
    assert!(bound(&core, &sql, &[None]).starts_with("rows ["), "{sql}");
    assert_eq!(
        bound(&core, &sql, &[None]),
        run_as(
            &core,
            "alice",
            &mut session_for("alice"),
            &sql.replace("$1", "'nothing'")
        )
    );
    // 本文の外部結合でも行が残らない。列の解決は飛ばさない。
    let sql = "SELECT t.cid FROM (SELECT c.id AS cid FROM ct AS c LEFT JOIN ns AS n \
               ON c.nsid = n.id WHERE n.name = $1) AS t";
    assert_eq!(bound(&core, sql, &[None]), empty);
    let out = bound(&core, &single("n.nosuch = $1"), &[None]);
    assert!(out.starts_with("42703"), "{out}");
    let out = bound(&core, &single("name = $1"), &[None]);
    assert!(out.starts_with("42702"), "{out}");
}

// tracked: #4532
#[test]
fn parameters_outside_the_accepted_positions_stay_unsupported() {
    let (core, _g) = world("sql4532-bodyp-rej");
    let body = "SELECT c.name AS nm, c.nsid AS ni FROM ct AS c JOIN ns AS n ON c.nsid = n.id";
    let with = |w: &str| format!("SELECT t.nm FROM ({body} WHERE {w}) AS t");
    for sql in [
        with("n.name = $1 OR n.name = 'x'"),
        with("(n.name = $1)"),
        with("n.name = $1::text"),
        with("n.name NOT LIKE $1"),
        with("n.name ILIKE $1"),
        with("n.k LIKE $1"),
        with("n.name IN ($1)"),
        with("n.k > $1"),
        with("$1 = n.name"),
        // 外側の位置・本文との混在。
        format!("SELECT t.nm FROM ({body}) AS t WHERE t.nm = $1"),
        format!("SELECT t.nm FROM ({body}) AS t WHERE nm LIKE $1"),
        format!("SELECT t.nm FROM ({body} WHERE n.name = $1) AS t WHERE t.nm = $2"),
        format!("SELECT a.id FROM ns AS a JOIN ({body} WHERE n.name = $1) AS d ON a.id = d.ni"),
        format!("SELECT t.nm FROM ({body} WHERE n.name = $1) AS t JOIN ({body}) AS u USING (nm)"),
        // 外側の項目・別名の形。
        format!("SELECT count(*) FROM ({body} WHERE n.name = $1) AS t"),
        format!("SELECT DISTINCT t.nm FROM ({body} WHERE n.name = $1) AS t"),
        format!("SELECT x FROM ({body} WHERE n.name = $1) AS t (x, y)"),
        format!("SELECT t.nm FROM ({body} WHERE n.name = $1) AS t LIMIT $2"),
        // 本文が JOIN でない・入れ子・後処理を持つ形。
        "SELECT t.name FROM (SELECT name FROM ct WHERE kind = $1) AS t".to_string(),
        format!("SELECT u.nm FROM (SELECT t.nm FROM ({body} WHERE n.name = $1) AS t) AS u"),
        format!("SELECT t.nm FROM ({body} WHERE n.name = $1 ORDER BY nm) AS t"),
        format!("SELECT t.nm FROM ({body} AND c.kind = $1) AS t"),
    ] {
        let out = bound(&core, &sql, &[Some("1"), Some("1")]);
        assert!(out.starts_with("42601|"), "{sql}: {out}");
    }
}

/// 読み取り権限・RLS・テナント境界は定数を書いた文と同じ。
#[test]
fn join_body_parameters_respect_privileges_and_row_policies() {
    let (core, _g) = world("sql4532-bodyp-acl");
    let mut operator = session_for("alice");
    operator.allow_ddl();
    for sql in ["CREATE ROLE ra", "CREATE ROLE rb"] {
        let out = run_as(&core, "alice", &mut operator, sql);
        assert!(!out.contains('|'), "{sql}: {out}");
    }
    let mut owner = SessionState::default();
    assert!(owner.bind_resolution_tenant("alice"));
    owner.bind_role_ids(1, 1);
    owner.allow_ddl();
    let reader = || {
        let mut s = SessionState::default();
        assert!(s.bind_resolution_tenant("alice"));
        s.bind_role_ids(2, 2);
        s
    };
    let sql = single("n.name = $1");
    let literal = single("n.name = 'public'");
    for grant in [
        "GRANT SELECT ON ct TO rb",
        // 本文の片方の表は一部の列だけ（参照する `name` が無い）。
        "GRANT SELECT (id) ON ns TO rb",
    ] {
        let out = run_as(&core, "alice", &mut owner, grant);
        assert!(!out.contains('|'), "{out}");
        let denied = run_as(&core, "alice", &mut reader(), &literal);
        assert!(denied.starts_with("42501"), "{denied}");
        for value in [Some("public"), None] {
            assert_eq!(
                bound_in(&core, "alice", &mut reader(), &sql, &[value]),
                denied,
                "{grant}"
            );
        }
        // Describe の段で拒否し、列の情報を返さない。
        let prepared = core.parse_sql_prepared(&sql).expect("parse");
        let described = core.describe_prepared_in_session(&reader(), &prepared);
        assert_eq!(described.expect_err("describe").wire_code(), "42501");
    }
    let out = run_as(&core, "alice", &mut owner, "GRANT SELECT ON ns TO rb");
    assert!(!out.contains('|'), "{out}");
    let all = bound_in(&core, "alice", &mut reader(), &sql, &[Some("public")]);
    assert!(all.starts_with("rows ["), "{all}");
    assert_eq!(all, run_as(&core, "alice", &mut reader(), &literal));

    for q in [
        "ALTER TABLE ct ENABLE ROW LEVEL SECURITY",
        "CREATE POLICY p_sel ON ct FOR SELECT USING (kind = 'u')",
    ] {
        let out = run_as(&core, "alice", &mut owner, q);
        assert!(!out.contains('|'), "{q}: {out}");
    }
    let restricted = bound_in(&core, "alice", &mut reader(), &sql, &[Some("public")]);
    assert_eq!(restricted, run_as(&core, "alice", &mut reader(), &literal));
    assert_ne!(restricted, all);
    // 他テナントは、束縛した値によらず定数を書いた文と同じ応答。
    for tenant in ["bob", "carol"] {
        let expected = run_as(&core, tenant, &mut session_for(tenant), &literal);
        assert_eq!(
            bound_in(
                &core,
                tenant,
                &mut session_for(tenant),
                &sql,
                &[Some("public")]
            ),
            expected,
            "{tenant}"
        );
    }
}

/// 外側の定数の `WHERE` を併用しても、本文の `$n` は本文の位置へ束縛される。
#[test]
fn body_parameters_combine_with_an_outer_literal_where() {
    let (core, _g) = world("sql4532-bodyp-outer");
    let mut s = session_for("alice");
    let sql = |p: &str| {
        format!(
            "SELECT t.nm FROM (SELECT c.name AS nm, c.kind AS kd FROM ct AS c JOIN ns AS n \
             ON c.nsid = n.id WHERE n.name = {p}) AS t WHERE kd = 'u'"
        )
    };
    let expected = run_as(&core, "alice", &mut s, &sql("'public'"));
    assert_eq!(expected, "rows [[Text(\"b\")]]");
    assert_eq!(bound(&core, &sql("$1"), &[Some("public")]), expected);
    assert_eq!(bound(&core, &sql("$1"), &[Some("u")]), "rows []");
    assert_eq!(bound(&core, &sql("$1"), &[None]), "rows []");
}

/// NULL は列の型によらず該当なしで、外部結合の簡約も値を束縛した文と変わらない。
#[test]
fn null_parameters_cover_every_accepted_column_type() {
    let (core, _g) = world("sql4532-nullp-types");
    for q in [
        "CREATE TABLE ty (id BIGINT PRIMARY KEY, a SMALLINT, b BIGINT, v VARCHAR(5), t TEXT)",
        "INSERT INTO ty (id, a, b, v, t) VALUES (1, 1, 1, 'x', 'x')",
    ] {
        auto(&core, "alice", q);
    }
    let d = "(SELECT x.id AS did FROM ty AS x JOIN ty AS y USING (id)) AS d";
    for column in ["id", "a", "b", "v", "t"] {
        let sql =
            format!("SELECT m.id FROM ty AS m JOIN {d} ON m.id = d.did WHERE m.{column} = $1");
        let value = if matches!(column, "id" | "a" | "b") {
            "1"
        } else {
            "x"
        };
        assert_eq!(
            bound(&core, &sql, &[Some(value)]),
            "rows [[SignedInteger(1)]]",
            "{sql}"
        );
        assert_eq!(bound(&core, &sql, &[None]), "rows []", "{sql}");
    }
    // キーの無い `FULL JOIN` は WHERE の strict な条件で片側の保存に簡約される。NULL でも同じ。
    let sql = "SELECT a.id FROM ns AS a FULL JOIN (SELECT c.nsid AS ni FROM ct AS c JOIN ns AS n \
               ON c.nsid = n.id) AS d ON a.id < d.ni WHERE a.k = $1";
    assert_eq!(bound(&core, sql, &[Some("999")]), "rows []");
    assert_eq!(bound(&core, sql, &[None]), "rows []");
}

/// Describe を挟まない実行でも、権限は値と NULL の両方に掛かる。印は利用者の SQL から書けない。
#[test]
fn null_marker_is_not_writable_and_execution_checks_privileges() {
    let (core, _g) = world("sql4532-nullp-marker");
    let mut s = session_for("alice");
    for literal in ["$nil", "\"$nil\""] {
        let sql = single(&format!("n.name = {literal}"));
        let out = run_as(&core, "alice", &mut s, &sql);
        assert!(out.contains('|'), "{out}");
        assert!(core.parse_sql_prepared(&sql).is_err(), "{sql}");
    }
    let mut operator = session_for("alice");
    operator.allow_ddl();
    for sql in ["CREATE ROLE ra", "CREATE ROLE rb"] {
        let out = run_as(&core, "alice", &mut operator, sql);
        assert!(!out.contains('|'), "{sql}: {out}");
    }
    let mut owner = SessionState::default();
    assert!(owner.bind_resolution_tenant("alice"));
    owner.bind_role_ids(1, 1);
    owner.allow_ddl();
    let mut reader = SessionState::default();
    assert!(reader.bind_resolution_tenant("alice"));
    reader.bind_role_ids(2, 2);
    let body = single("n.name = $1");
    let outer = "SELECT a.id FROM ns AS a JOIN (SELECT c.nsid AS ni FROM ct AS c JOIN ns AS n \
                 ON c.nsid = n.id) AS d ON a.id = d.ni WHERE a.name = $1";
    for grant in ["GRANT SELECT ON ct TO rb", "GRANT SELECT (id) ON ns TO rb"] {
        let out = run_as(&core, "alice", &mut owner, grant);
        assert!(!out.contains('|'), "{out}");
        for sql in [body.as_str(), outer] {
            for value in [Some(b"public".to_vec()), None] {
                let prepared = core.parse_sql_prepared(sql).expect("parse");
                let out = core
                    .bind_prepared_in_session(&reader, &prepared, &[value])
                    .and_then(|p| core.execute_parsed_in_session(&ctx("alice"), &mut reader, &p));
                let out = verdict(&out);
                assert!(out.starts_with("42501|"), "{grant}: {sql}: {out}");
            }
        }
    }
    // 対照: 権限がそろえば同じ経路で結果を返す（上の拒否がロールそのものの拒否でない）。
    let out = run_as(&core, "alice", &mut owner, "GRANT SELECT ON ns TO rb");
    assert!(!out.contains('|'), "{out}");
    for sql in [body.as_str(), outer] {
        for (value, empty) in [(Some(b"public".to_vec()), false), (None, true)] {
            let prepared = core.parse_sql_prepared(sql).expect("parse");
            let out = core
                .bind_prepared_in_session(&reader, &prepared, &[value])
                .and_then(|p| core.execute_parsed_in_session(&ctx("alice"), &mut reader, &p));
            let out = verdict(&out);
            assert!(out.starts_with("rows ["), "{sql}: {out}");
            assert_eq!(out == "rows []", empty, "{sql}: {out}");
        }
    }
}

/// 型を引けない統合列は NULL でも該当なし。照合順序つきの列は `<` の比較が未対応のため、NULL の束縛だけ
/// 固定の `0A000`（値の束縛は通る）。
// tracked: #4532
#[test]
fn null_parameters_on_unresolved_column_types_stay_fail_closed() {
    let (core, _g) = world("sql4532-nullp-other");
    for q in [
        "CREATE TABLE g (id BIGINT PRIMARY KEY, flag BOOLEAN, s TEXT COLLATE \"ja-x-icu\")",
        "CREATE TABLE h (id BIGINT PRIMARY KEY, flag BOOLEAN)",
        "INSERT INTO g (id, flag, s) VALUES (1, true, 'x')",
        "INSERT INTO h (id, flag) VALUES (1, true)",
    ] {
        auto(&core, "alice", q);
    }
    let d = "(SELECT c.id AS did FROM ct AS c JOIN ns AS n ON c.nsid = n.id) AS d";
    let sql =
        format!("SELECT g.id FROM g JOIN h USING (flag) JOIN {d} ON g.id = d.did WHERE flag = $1");
    assert_eq!(bound(&core, &sql, &[None]), "rows []", "{sql}");
    let sql = format!("SELECT g.id FROM g JOIN {d} ON g.id = d.did WHERE g.s = $1");
    assert_eq!(
        bound(&core, &sql, &[Some("x")]),
        "rows [[SignedInteger(1)]]"
    );
    let out = bound(&core, &sql, &[None]);
    assert!(out.starts_with("0A000|"), "{out}");
}
