//! 消えた matview の索引名への書き込みの応答が、他テナントの行・SCHEMA の同名オブジェクトに左右されず、未コミットの消去が
//! 他テナント・別セッションに見えないこと（SQL-80 のポインタ、Issue #4237。alice・bob・carol の 3 テナント）。

use engine::core::EngineCore;

use crate::sql3746_common::{auto_ok_as, ddl_session, new_core, tx_as, tx_ok};
use crate::sql3782_common::tag;
use crate::sql4237_common::*;

fn world(
    label: &str,
    others: bool,
    schema_objects: bool,
) -> (EngineCore, crate::temp_db::CleanupGuard) {
    let (core, g) = new_core(label);
    for q in WORLD {
        auto_ok_as(&core, "alice", q);
    }
    if others {
        for (tenant, id) in [("bob", 101), ("carol", 201)] {
            let mut s = ddl_session();
            assert!(s.bind_resolution_tenant(tenant));
            let mut qs = vec![format!(
                "INSERT INTO u (id, body) VALUES ({id}, 'x-{tenant}')"
            )];
            if schema_objects {
                qs.extend(
                    [
                        "CREATE SCHEMA s",
                        "CREATE TABLE s.t (id BIGINT PRIMARY KEY, body TEXT)",
                        "INSERT INTO s.t (id, body) VALUES (1, 'x')",
                        "CREATE MATERIALIZED VIEW s.m AS SELECT id FROM s.t",
                        "CREATE INDEX m_idx ON s.m (id)",
                        "CREATE MATERIALIZED VIEW s.mv AS SELECT id FROM s.t",
                        "CREATE MATERIALIZED VIEW s.mvv AS SELECT id FROM s.t",
                        "CREATE MATERIALIZED VIEW s.mvd AS SELECT id FROM s.t",
                        "CREATE MATERIALIZED VIEW s.mvu AS SELECT id FROM s.t",
                        "CREATE UNIQUE INDEX mv_uidx ON s.mv (id)",
                        "CREATE INDEX mvv_idx ON s.mvv (id)",
                        "CREATE INDEX mvd_idx ON s.mvd (id)",
                        "CREATE INDEX mvu_idx ON s.mvu (id)",
                    ]
                    .map(String::from),
                );
            }
            for q in qs {
                core.execute_sql_in_session(&crate::sql3746_common::ctx(tenant), &mut s, &q)
                    .unwrap_or_else(|e| panic!("{tenant}: {q}: {e:?}"));
            }
        }
    }
    (core, g)
}

fn names() -> Vec<(
    &'static str,
    &'static str,
    &'static str,
    &'static [&'static str],
)> {
    FORMS.iter().map(|(l, _, c, g)| (*l, *c, *l, *g)).collect()
}

/// alice の CASCADE ＋ 各書き込みの応答は、他テナントの行・SCHEMA の有無で変わらず、テナント名を含まない。
#[test]
fn alice_replies_do_not_depend_on_other_tenants() {
    for (label, ddl, _, gone) in names() {
        let mut results: Vec<Vec<String>> = Vec::new();
        for (others, schema) in [(false, false), (true, false), (true, true)] {
            let (core, _g) = world(
                &format!("sql4237-ten-{label}-{others}{schema}"),
                others,
                schema,
            );
            let mut seen = Vec::new();
            for x in gone.iter().chain([&SURVIVING_INDEX]) {
                for tpl in STMTS {
                    let q = stmt(tpl, x);
                    let mut s = ddl_session();
                    let mut t = core.new_session_transaction();
                    tx_ok(&core, &mut s, &mut t, "BEGIN");
                    tx_ok(&core, &mut s, &mut t, ddl);
                    let r = tag(&tx_as(&core, "alice", &mut s, &mut t, &q));
                    assert!(!r.starts_with("ok"), "{label}: {q}: {r}");
                    assert!(
                        !r.contains("bob") && !r.contains("carol"),
                        "{label}: {q}: {r}"
                    );
                    seen.push(r);
                    tx_ok(&core, &mut s, &mut t, "ROLLBACK");
                }
            }
            results.push(seen);
        }
        assert_eq!(results[0], results[1], "{label}: rows");
        assert_eq!(results[0], results[2], "{label}: schema");
    }
}

/// 未コミットの間は bob・carol・alice の別セッションの書き込みの応答が CASCADE の前と同じ `42809`。ROLLBACK 後も同じ。
/// COMMIT 後は 3 テナントとも `42P01`。
#[test]
fn uncommitted_cascade_is_invisible_and_commit_applies_to_all_tenants() {
    for (label, ddl, _, gone) in names() {
        let (core, _g) = world(&format!("sql4237-vis-{label}"), true, true);
        let probe = |core: &EngineCore| -> Vec<String> {
            ["alice", "bob", "carol"]
                .iter()
                .flat_map(|t| {
                    gone.iter().map(move |x| {
                        let mut s = ddl_session();
                        let mut tx = core.new_session_transaction();
                        tx_as(core, t, &mut s, &mut tx, "BEGIN").expect("begin");
                        let r = tag(&tx_as(core, t, &mut s, &mut tx, &stmt(STMTS[0], x)));
                        let _ = tx_as(core, t, &mut s, &mut tx, "ROLLBACK");
                        assert!(!r.contains("alice") || *t == "alice", "{label}: {r}");
                        format!("{t}: {r}")
                    })
                })
                .collect()
        };
        let before = probe(&core);
        assert!(
            before.iter().all(|r| r.contains("42809")),
            "{label}: {before:?}"
        );
        let mut s = ddl_session();
        let mut t = core.new_session_transaction();
        tx_ok(&core, &mut s, &mut t, "BEGIN");
        tx_ok(&core, &mut s, &mut t, ddl);
        assert_eq!(probe(&core), before, "{label}: during");
        tx_ok(&core, &mut s, &mut t, "ROLLBACK");
        assert_eq!(probe(&core), before, "{label}: rollback");

        let mut t = core.new_session_transaction();
        tx_ok(&core, &mut s, &mut t, "BEGIN");
        tx_ok(&core, &mut s, &mut t, ddl);
        tx_ok(&core, &mut s, &mut t, "COMMIT");
        let after = probe(&core);
        assert!(
            after.iter().all(|r| r.contains("42P01")),
            "{label}: {after:?}"
        );
        let (oracle, _go) = world(&format!("sql4237-visoracle-{label}"), true, true);
        auto_ok_as(&oracle, "alice", ddl);
        assert_eq!(after, probe(&oracle), "{label}: oracle");
    }
}
