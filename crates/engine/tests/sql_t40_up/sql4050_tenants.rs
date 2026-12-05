//! DDL を積んだ明示 Tx の `EXPLAIN` の各形について、3 テナント（alice・bob・carol）の越境の全面行列の固定（Issue #4050。SQL-80・
//! SQL-76・SQL-79 のポインタ。設計記録: `docs/design/explicit-transaction.md` の「#4050 の実装記録」）。
//!
//! 世界: 3 テナントが public の表 `t`・`u` に同じ主キーの行を持ち（値にテナント名の印を埋める）、各自の SCHEMA `s` に同名の表を持つ
//! （定義も変える。bob の `s.t` だけが `bob_secret` 列を持つ）。bob だけが SCHEMA `sb` を持つ。
//!
//! 検査: 操作するテナント（actor）3 者 × 形の行列について、応答（計画・`actual_rows`・JSON・`output:`・エラー）が、
//! 他テナントのデータの有無で完全に一致し、他テナントの印を含まないこと。`ANALYZE` の書き込みは `ROLLBACK` の後に他テナントの行へ
//! 残らないこと。他テナントだけが持つ SCHEMA は、誰も持たない世界と同じ応答になること。未確定の DDL・書き込みが他テナントから見えないこと。

use engine::sql::mode::SessionState;
use engine::sql::transaction::SessionTransaction;

use crate::sql3743_common::{auto, ctx, ok, operator, run, shown, world, World};
use crate::sql4050_common::{norm, ANALYZE};

const TENANTS: [&str; 3] = ["alice", "bob", "carol"];

/// テナントごとの行の数値の基底（alice が 1xx、bob が 2xx、carol が 3xx）。
fn base(tenant: &str) -> i32 {
    match tenant {
        "alice" => 100,
        "bob" => 200,
        _ => 300,
    }
}

/// Tx に積む DDL（テナントごとに別名の表。公開表の定義は共有のため、列の追加は避ける）。
fn ddl_of(tenant: &str) -> String {
    format!("CREATE TABLE side_{tenant} (k INTEGER)")
}

/// 世界を作る。`present` のテナントだけが行・SCHEMA `s` を持つ。`sb_owner` が真なら bob だけが SCHEMA `sb` を持つ。
fn tenant_world(label: &str, present: &[&str], sb_owner: bool) -> World {
    let w = world(label);
    let mut op = operator("alice");
    for q in [
        "CREATE TABLE t (id BIGINT PRIMARY KEY, n INTEGER, body TEXT)",
        "CREATE TABLE u (id BIGINT PRIMARY KEY, body TEXT)",
    ] {
        auto(&w, "alice", &mut op, q);
    }
    for &tenant in present {
        let mut s = operator(tenant);
        let b = base(tenant);
        let secret = if tenant == "bob" {
            ", bob_secret TEXT"
        } else {
            ""
        };
        for q in [
            format!("INSERT INTO t (id, n, body) VALUES (1, {}, '{tenant}-a'), (2, {}, '{tenant}-b'), (3, {}, '{tenant}-c') USING OPERATION_ID '{tenant}-t'", b + 1, b + 2, b + 3),
            format!("INSERT INTO u (id, body) VALUES (1, '{tenant}-ua'), (2, 'del'), (9, '{tenant}-new') USING OPERATION_ID '{tenant}-u'"),
            "CREATE SCHEMA s".to_string(),
            format!("CREATE TABLE s.t (id BIGINT PRIMARY KEY, n INTEGER{secret})"),
            format!("INSERT INTO s.t (id, n) VALUES (1, {}) USING OPERATION_ID '{tenant}-st'", b + 7),
        ] {
            auto(&w, tenant, &mut s, &q);
        }
    }
    if sb_owner {
        let mut s = operator("bob");
        for q in [
            "CREATE SCHEMA sb",
            "CREATE TABLE sb.t (id BIGINT PRIMARY KEY, bob_hidden TEXT)",
        ] {
            auto(&w, "bob", &mut s, q);
        }
    }
    w
}

/// 形の本体（public の表）。
const BODIES: [(&str, &str); 6] = [
    ("update-from", "UPDATE t SET body = u.body FROM u WHERE t.id = u.id"),
    ("delete-using", "DELETE FROM t USING u WHERE t.id = u.id"),
    (
        "merge",
        "MERGE INTO t USING u ON t.id = u.id WHEN MATCHED THEN UPDATE SET body = u.body",
    ),
    (
        "cte-materialized",
        "WITH c AS (SELECT id, body FROM t ORDER BY id LIMIT 2) SELECT id, body FROM c",
    ),
    (
        "cte-recursive",
        "WITH RECURSIVE r(x) AS (SELECT id FROM t UNION ALL SELECT x + 10 FROM r WHERE x < 30) SELECT x FROM r",
    ),
    (
        "cte-join",
        "WITH c AS (SELECT id, body FROM t) SELECT c.id, u.body FROM c JOIN u ON c.id = u.id",
    ),
];

/// 列の書き方（`ANALYZE` と VERBOSE の併用は autocommit でも拒否される形のため入れない）。
const PREFIXES: [(&str, &str); 4] = [
    ("explain", "EXPLAIN "),
    ("analyze", ANALYZE),
    ("json", "EXPLAIN (FORMAT JSON) "),
    ("verbose", "EXPLAIN (VERBOSE) "),
];

/// SCHEMA 修飾と誤り系の形（受理・`42P01`・`3F000`・`42601` の応答だけ）。
const EXTRA_FORMS: [(&str, &str); 6] = [
    ("schema-select", "EXPLAIN SELECT id, n FROM s.t"),
    ("schema-verbose", "EXPLAIN (VERBOSE) SELECT * FROM s.t"),
    (
        "schema-analyze-update",
        "EXPLAIN (ANALYZE, TIMING OFF, SUMMARY OFF) UPDATE s.t SET n = 0 WHERE id = 1",
    ),
    ("unknown-table", "EXPLAIN SELECT id FROM nope"),
    ("other-tenant-schema", "EXPLAIN SELECT id FROM sb.t"),
    (
        "schema-qualified-using",
        "EXPLAIN DELETE FROM t USING s.t AS y WHERE t.id = y.id",
    ),
];

fn forms() -> Vec<(String, String)> {
    let mut v = Vec::new();
    for (bn, body) in BODIES {
        for (pn, prefix) in PREFIXES {
            v.push((format!("{bn}/{pn}"), format!("{prefix}{body}")));
        }
    }
    for (n, sql) in EXTRA_FORMS {
        v.push((n.to_string(), sql.to_string()));
    }
    v
}

/// `actor` が DDL を積んだ Tx で `sql` を流した応答（正規化済み・Tx の状態つき）。流した後は `ROLLBACK` する。
fn answer(w: &World, actor: &str, s: &mut SessionState, sql: &str) -> String {
    let mut t = w.core.new_session_transaction();
    ok(&w.core, actor, s, &mut t, "BEGIN");
    ok(&w.core, actor, s, &mut t, &ddl_of(actor));
    let r = run(&w.core, actor, s, &mut t, sql);
    let out = norm(format!("{} [{:?}]", shown(&r), t.status()));
    let _ = run(&w.core, actor, s, &mut t, "ROLLBACK");
    out
}

/// 確定済みの読み（actor 以外の他テナントの行が、書き込みの後も確定値のままであることの確認用）。
fn committed_reads(w: &World, tenant: &str) -> Vec<String> {
    let mut s = operator(tenant);
    [
        "SELECT id, n, body FROM t ORDER BY id",
        "SELECT id, body FROM u ORDER BY id",
        "SELECT count(*) FROM t",
        "SELECT id, n FROM s.t ORDER BY id",
    ]
    .iter()
    .map(|q| shown(&w.core.execute_sql_in_session(&ctx(tenant), &mut s, q)))
    .collect()
}

#[test]
fn every_tenant_sees_only_its_own_answers() {
    let all = forms();
    for actor in TENANTS {
        let alone = tenant_world(
            &format!("sql4050-ten-{actor}-alone"),
            &[actor],
            actor == "bob",
        );
        let shared = tenant_world(&format!("sql4050-ten-{actor}-shared"), &TENANTS, true);
        let before: Vec<(&str, Vec<String>)> = TENANTS
            .iter()
            .filter(|o| **o != actor)
            .map(|o| (*o, committed_reads(&shared, o)))
            .collect();
        let mut s_alone = operator(actor);
        let mut s_shared = operator(actor);
        for (name, sql) in &all {
            let a = answer(&alone, actor, &mut s_alone, sql);
            let b = answer(&shared, actor, &mut s_shared, sql);
            // (i) 他テナントのデータの有無で、統計・推定件数を含む応答全体が一致する。
            assert_eq!(a, b, "{actor} {name}: answer depends on other tenants");
            // 行列の本体の形（`<形>/<書き方>`）は、DDL 済みの Tx で受理される（空の応答の一致で通る形にしない）。
            if name.contains('/') {
                assert!(b.ends_with("[InTransaction]"), "{actor} {name}: {b}");
            }
            if name.ends_with("/analyze") {
                assert!(b.contains("actual_rows: "), "{actor} {name}: {b}");
            }
            // (ii) 他テナントの印・定義が現れない。
            for other in TENANTS.iter().filter(|o| **o != actor) {
                assert!(!b.contains(other), "{actor} {name}: leaks {other}: {b}");
            }
            if actor != "bob" {
                assert!(
                    !b.contains("bob_secret") && !b.contains("bob_hidden"),
                    "{actor} {name}: {b}"
                );
            }
        }
        // (iii) ANALYZE の書き込みは ROLLBACK の後に他テナントの行へ残らない。
        for (other, was) in before {
            assert_eq!(
                committed_reads(&shared, other),
                was,
                "{actor}: {other} rows changed"
            );
        }
        // actor 自身の行も ROLLBACK で戻っている。
        assert_eq!(
            committed_reads(&shared, actor),
            committed_reads(&alone, actor),
            "{actor}: own rows after rollback"
        );
    }
}

/// 他テナントだけが持つ SCHEMA・同名の表の定義は、誰も持たない世界と同じ応答になり、actor の列の一覧へ影響しない。
#[test]
fn other_tenant_schema_objects_look_absent() {
    for actor in ["alice", "carol"] {
        let with_sb = tenant_world(&format!("sql4050-sb-{actor}-with"), &TENANTS, true);
        let without_sb = tenant_world(&format!("sql4050-sb-{actor}-without"), &TENANTS, false);
        let mut s1 = operator(actor);
        let mut s2 = operator(actor);
        for sql in [
            "EXPLAIN SELECT id FROM sb.t",
            "EXPLAIN (VERBOSE) SELECT id FROM sb.t",
            "EXPLAIN (ANALYZE, TIMING OFF, SUMMARY OFF) UPDATE sb.t SET bob_hidden = 'x' WHERE id = 1",
            "EXPLAIN DELETE FROM t USING sb.t AS y WHERE t.id = y.id",
            "EXPLAIN SELECT bob_secret FROM s.t",
            "EXPLAIN (VERBOSE) SELECT * FROM s.t",
        ] {
            let a = answer(&with_sb, actor, &mut s1, sql);
            let b = answer(&without_sb, actor, &mut s2, sql);
            assert_eq!(a, b, "{actor}: {sql}");
            // 利用者が名指しした列名はエラー文言に現れてよい。応答に現れてはいけないのは、名指ししていない他テナントの列の定義。
            if sql.contains('*') {
                assert!(!a.contains("bob_secret") && !a.contains("bob_hidden"), "{a}");
            }
        }
        // 誰も持たない SCHEMA 名と、名前を除いて同じ応答。
        let mut s3 = operator(actor);
        let named = answer(&with_sb, actor, &mut s3, "EXPLAIN SELECT id FROM sb.t");
        let never = answer(&with_sb, actor, &mut s3, "EXPLAIN SELECT id FROM zz.t");
        assert_eq!(named.replace("sb", "zz"), never, "{actor}");
    }
}

/// actor の DDL・`ANALYZE` の書き込みは、COMMIT の前には他セッション・他テナントから見えず、COMMIT の後も他テナントの行は確定値のまま。
#[test]
fn uncommitted_ddl_and_writes_are_invisible_across_tenants() {
    let w = tenant_world("sql4050-vis", &TENANTS, false);
    let bob_before = committed_reads(&w, "bob");
    let carol_before = committed_reads(&w, "carol");
    let mut alice = operator("alice");
    let mut t: SessionTransaction = w.core.new_session_transaction();
    ok(&w.core, "alice", &mut alice, &mut t, "BEGIN");
    ok(&w.core, "alice", &mut alice, &mut t, &ddl_of("alice"));
    let r = run(
        &w.core,
        "alice",
        &mut alice,
        &mut t,
        &format!("{ANALYZE}UPDATE t SET body = u.body FROM u WHERE t.id = u.id RETURNING t.id"),
    );
    let shown_r = shown(&r);
    assert!(shown_r.contains("actual_rows: 2"), "{shown_r}");
    // 未確定の DDL は他テナント・他セッションから見えない（`42P01`）。他テナントの行は変わらない。
    for tenant in ["bob", "carol"] {
        let mut s = operator(tenant);
        let r = w
            .core
            .execute_sql_in_session(&ctx(tenant), &mut s, "SELECT k FROM side_alice");
        assert_eq!(crate::sql3743_common::code(&r), "42P01", "{tenant}");
    }
    let mut alice2 = operator("alice");
    let r = w
        .core
        .execute_sql_in_session(&ctx("alice"), &mut alice2, "SELECT k FROM side_alice");
    assert_eq!(crate::sql3743_common::code(&r), "42P01", "other session");
    assert_eq!(committed_reads(&w, "bob"), bob_before);
    assert_eq!(committed_reads(&w, "carol"), carol_before);
    ok(&w.core, "alice", &mut alice, &mut t, "COMMIT");
    // COMMIT の後: alice の書き込みは確定し、他テナントの行は確定値のまま。
    assert_eq!(committed_reads(&w, "bob"), bob_before);
    assert_eq!(committed_reads(&w, "carol"), carol_before);
    let mut s = operator("alice");
    let r =
        w.core
            .execute_sql_in_session(&ctx("alice"), &mut s, "SELECT id, body FROM t ORDER BY id");
    assert_eq!(shown(&r), "SELECT 3 [1,alice-ua;2,del;3,alice-c]");
}
