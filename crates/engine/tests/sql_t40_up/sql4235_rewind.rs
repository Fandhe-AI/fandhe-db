//! matview を道連れにする `CASCADE` の後の `ROLLBACK`・`ROLLBACK TO`・積み直し・COMMIT（SQL-80 のポインタ、Issue #4235）。
//! 設計記録: `docs/design/explicit-transaction.md`「#4235 の実装記録」。

use engine::core::EngineCore;
use engine::sql::mode::SessionState;
use engine::sql::transaction::SessionTransaction;

use crate::sql3737_txn_update_delete_triggers::{ddl_session, tx};
use crate::sql3782_common::{step_ok, tag, Worlds};
use crate::sql4235_common::*;

const PROBES: &[&str] = &[
    "SELECT id, body FROM u ORDER BY id",
    "SELECT id FROM mvu ORDER BY id",
    "SELECT id FROM mv ORDER BY id",
    "SELECT id FROM mvv ORDER BY id",
    "SELECT id FROM mvd ORDER BY id",
    "SELECT id FROM v ORDER BY id",
    "SELECT id FROM dep ORDER BY id",
    "SELECT id FROM t ORDER BY id",
];

/// 各 PROBES が参照する名前（`SELECT ... FROM <名前> ORDER BY id` の名前）。
fn name_of(q: &str) -> &str {
    q.split(" FROM ")
        .nth(1)
        .and_then(|r| r.split_whitespace().next())
        .unwrap_or("")
}

const FOLLOW: &str = "INSERT INTO u (id, body) VALUES (50, 'f')";

fn probe<'a>(
    core: &'a EngineCore,
    who: &mut SessionState,
    t: &mut SessionTransaction<'a>,
) -> Vec<String> {
    PROBES
        .iter()
        .map(|q| {
            step_ok(core, who, t, "SAVEPOINT pr");
            let r = tag(&tx(core, "alice", who, t, q));
            step_ok(core, who, t, "ROLLBACK TO pr");
            step_ok(core, who, t, "RELEASE pr");
            r
        })
        .collect()
}

/// `ROLLBACK` の後は、CASCADE の前と同じ（消えた matview・ビュー・表が戻る）。
#[test]
fn rollback_restores_every_object_the_cascade_took() {
    for (label, ddl, _) in FORMS {
        let w = Worlds::new(&format!("sql4235-rb-{label}"), SETUP, &[]);
        let core = &w.stacked;
        let mut who = ddl_session();
        let mut t = core.new_session_transaction();
        step_ok(core, &mut who, &mut t, "BEGIN");
        let before = probe(core, &mut who, &mut t);
        assert!(before.iter().all(|r| r.starts_with("ok")), "{before:?}");
        step_ok(core, &mut who, &mut t, ddl);
        step_ok(core, &mut who, &mut t, FOLLOW);
        let during = probe(core, &mut who, &mut t);
        assert!(
            during.iter().any(|r| r.starts_with("42P01")),
            "{label}: {during:?}"
        );
        step_ok(core, &mut who, &mut t, "ROLLBACK");
        let mut t = core.new_session_transaction();
        step_ok(core, &mut who, &mut t, "BEGIN");
        assert_eq!(probe(core, &mut who, &mut t), before, "{label}");
    }
}

/// `ROLLBACK TO` の 3 点（CASCADE の前・CASCADE の後・後続の書き込みの後）で消えた側と書き込みの有無が期待どおり。
/// 戻した後に積み直せて、COMMIT 後は同じ DDL を autocommit で確定させた世界と一致する。
#[test]
fn rollback_to_each_point_then_restack_and_commit_matches_the_oracle() {
    for (label, ddl, gone) in FORMS {
        let w = Worlds::new(&format!("sql4235-sp-{label}"), SETUP, &[]);
        let core = &w.stacked;
        let mut who = ddl_session();
        let mut t = core.new_session_transaction();
        for q in [
            "BEGIN",
            "SAVEPOINT a",
            ddl,
            "SAVEPOINT b",
            FOLLOW,
            "SAVEPOINT c",
        ] {
            step_ok(core, &mut who, &mut t, q);
        }
        let at_c = probe(core, &mut who, &mut t);
        assert!(at_c[0].contains("50"), "{label}: {at_c:?}");
        step_ok(core, &mut who, &mut t, "ROLLBACK TO SAVEPOINT b");
        let at_b = probe(core, &mut who, &mut t);
        assert!(!at_b[0].contains("50"), "{label}: {at_b:?}");
        for (q, r) in PROBES.iter().zip(&at_b) {
            let name = name_of(q);
            let dropped: &[&str] = match ddl {
                CASCADE_VIEW_DIRECT => &["v", "dep"],
                CASCADE_VIEW_VIA_VIEW => &["dep"],
                _ => &["t", "v", "dep"],
            };
            let is_gone = gone.contains(&name) || dropped.contains(&name);
            assert_eq!(r.starts_with("42P01"), is_gone, "{label}: {q}: {r}");
        }
        step_ok(core, &mut who, &mut t, "ROLLBACK TO SAVEPOINT a");
        let at_a = probe(core, &mut who, &mut t);
        assert!(
            at_a.iter().all(|r| r.starts_with("ok")),
            "{label}: {at_a:?}"
        );
        step_ok(core, &mut who, &mut t, ddl);
        assert_eq!(probe(core, &mut who, &mut t), at_b, "{label}: restacked");
        step_ok(core, &mut who, &mut t, FOLLOW);
        step_ok(core, &mut who, &mut t, "COMMIT");
        let oracle = Worlds::new(&format!("sql4235-spo-{label}"), SETUP, &[ddl, FOLLOW]);
        let (mut a, mut b) = (ddl_session(), ddl_session());
        assert_eq!(
            oracle.oracle_run(&mut a, PROBES),
            w.stacked_run(&mut b, &[], PROBES),
            "{label}: committed"
        );
    }
}
