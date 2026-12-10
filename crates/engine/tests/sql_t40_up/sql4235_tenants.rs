//! matview を道連れにする `CASCADE` の後の参照が、他テナントの行・存在に応答を左右されず、未コミットの消去が他テナント・
//! 別セッションに見えないこと（SQL-80 のポインタ、Issue #4235。alice・bob・carol の 3 テナント）。
//! 設計記録: `docs/design/explicit-transaction.md`「#4235 の実装記録」。

use engine::core::EngineCore;

use crate::sql3737_common::probe_auto;
use crate::sql3746_common::tx_as;
use crate::sql3746_common::{auto_ok_as, ddl_session, new_core, tx_ok};
use crate::sql3782_common::tag;
use crate::sql4235_common::*;

const OBSERVE: &[&str] = &[
    "SELECT id FROM u ORDER BY id",
    "SELECT id FROM mvu ORDER BY id",
    "SELECT id FROM mv ORDER BY id",
    "SELECT id FROM mvv ORDER BY id",
    "SELECT id FROM t ORDER BY id",
    "SELECT id FROM v ORDER BY id",
];

fn world(label: &str, others: bool) -> (EngineCore, crate::temp_db::CleanupGuard) {
    let (core, g) = new_core(label);
    for q in SETUP {
        auto_ok_as(&core, "alice", q);
    }
    if others {
        for (tenant, id) in [("bob", 101), ("carol", 201)] {
            let mut s = ddl_session();
            assert!(s.bind_resolution_tenant(tenant));
            let sql = format!("INSERT INTO u (id, body) VALUES ({id}, 'x-{tenant}')");
            core.execute_sql_in_session(&crate::sql3746_common::ctx(tenant), &mut s, &sql)
                .unwrap_or_else(|e| panic!("{tenant}: {e:?}"));
        }
    }
    (core, g)
}

fn view_of(core: &EngineCore, tenant: &str) -> Vec<String> {
    OBSERVE
        .iter()
        .map(|q| format!("{q}: {}", probe_auto(core, tenant, q)))
        .collect()
}

/// alice の CASCADE ＋ 各参照の応答は、他テナントの行の有無で変わらず、テナント名を含まない。
#[test]
fn alice_replies_do_not_depend_on_other_tenants() {
    for (label, ddl, _) in FORMS {
        let mut results: Vec<Vec<String>> = Vec::new();
        for others in [false, true] {
            let (core, _g) = world(&format!("sql4235-ten-{label}-{others}"), others);
            let mut seen = Vec::new();
            for q in SURVIVING.iter().chain(GONE) {
                let mut s = ddl_session();
                let mut t = core.new_session_transaction();
                tx_ok(&core, &mut s, &mut t, "BEGIN");
                tx_ok(&core, &mut s, &mut t, ddl);
                let r = tag(&tx_as(&core, "alice", &mut s, &mut t, q));
                assert!(
                    !r.contains("bob") && !r.contains("carol"),
                    "{label}: {q}: {r}"
                );
                seen.push(r);
                tx_ok(&core, &mut s, &mut t, "ROLLBACK");
            }
            results.push(seen);
        }
        assert_eq!(results[0], results[1], "{label}");
    }
}

/// 未コミットの間は他テナント・alice の別セッションの観測が CASCADE の前と同じ。ROLLBACK 後も同じ。
/// COMMIT 後は 3 テナントとも同じ扱いで、bob・carol の `u` の行は変わらない。
#[test]
fn uncommitted_cascade_is_invisible_and_commit_applies_to_all_tenants() {
    for (label, ddl, _) in FORMS {
        let (core, _g) = world(&format!("sql4235-vis-{label}"), true);
        let tenants = ["alice", "bob", "carol"];
        let before: Vec<_> = tenants.iter().map(|t| view_of(&core, t)).collect();
        let mut s = ddl_session();
        let mut t = core.new_session_transaction();
        tx_ok(&core, &mut s, &mut t, "BEGIN");
        tx_ok(&core, &mut s, &mut t, ddl);
        tx_ok(
            &core,
            &mut s,
            &mut t,
            "INSERT INTO u (id, body) VALUES (50, 'f')",
        );
        let during: Vec<_> = tenants.iter().map(|x| view_of(&core, x)).collect();
        assert_eq!(during, before, "{label}: during");
        tx_ok(&core, &mut s, &mut t, "ROLLBACK");
        let after_rb: Vec<_> = tenants.iter().map(|x| view_of(&core, x)).collect();
        assert_eq!(after_rb, before, "{label}: rollback");

        let mut t = core.new_session_transaction();
        tx_ok(&core, &mut s, &mut t, "BEGIN");
        tx_ok(&core, &mut s, &mut t, ddl);
        tx_ok(&core, &mut s, &mut t, "COMMIT");
        let (oracle, _go) = world(&format!("sql4235-visoracle-{label}"), true);
        auto_ok_as(&oracle, "alice", ddl);
        for tenant in tenants {
            let got = view_of(&core, tenant);
            assert_eq!(got, view_of(&oracle, tenant), "{label}: {tenant}");
            assert!(!got.join("|").contains("alice"), "{label}: {got:?}");
        }
        for tenant in ["bob", "carol"] {
            assert_eq!(
                probe_auto(&core, tenant, "SELECT id FROM u ORDER BY id"),
                before[if tenant == "bob" { 1 } else { 2 }][0]
                    .split(": ")
                    .nth(1)
                    .unwrap_or("")
                    .to_string(),
                "{label}: {tenant} rows"
            );
        }
    }
}

/// 他テナントの SCHEMA に同名の表・matview がある世界と無い世界で、alice の `s.<名>` 参照の応答が一致する。
#[test]
fn other_tenants_schema_objects_do_not_leak_through_a_cascade() {
    let mut results: Vec<Vec<String>> = Vec::new();
    for others in [false, true] {
        let (core, _g) = world(&format!("sql4235-schema-{others}"), false);
        if others {
            for tenant in ["bob", "carol"] {
                let mut s = ddl_session();
                assert!(s.bind_resolution_tenant(tenant));
                for q in [
                    "CREATE SCHEMA s",
                    "CREATE TABLE s.t (id BIGINT PRIMARY KEY, body TEXT)",
                    "INSERT INTO s.t (id, body) VALUES (1, 'x')",
                    "CREATE MATERIALIZED VIEW s.m AS SELECT id FROM s.t",
                ] {
                    core.execute_sql_in_session(&crate::sql3746_common::ctx(tenant), &mut s, q)
                        .unwrap_or_else(|e| panic!("{tenant}: {q}: {e:?}"));
                }
            }
        }
        let mut seen = Vec::new();
        for q in [
            "SELECT id FROM s.t",
            "SELECT id FROM s.m",
            "INSERT INTO s.t (id) VALUES (2)",
            "DELETE FROM s.t",
        ] {
            let mut s = ddl_session();
            let mut t = core.new_session_transaction();
            tx_ok(&core, &mut s, &mut t, "BEGIN");
            tx_ok(&core, &mut s, &mut t, CASCADE_TABLE);
            let r = tag(&tx_as(&core, "alice", &mut s, &mut t, q));
            assert!(!r.starts_with("ok"), "{q}: {r}");
            assert!(!r.contains("bob") && !r.contains("carol"), "{q}: {r}");
            seen.push(r);
            tx_ok(&core, &mut s, &mut t, "ROLLBACK");
        }
        results.push(seen);
    }
    assert_eq!(results[0], results[1]);
}
