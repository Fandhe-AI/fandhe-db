//! `DO` の中の `SET CONSTRAINTS` の制約名の解決が自テナントの範囲だけを見ることの結合テスト（Issue #4507。
//! TABLE-21・RLS-10 のポインタ）。他テナントの制約名の有無で応答（SQLSTATE・文言）が変わらないことを固定する。

use super::sql4242_common::{auto, both, ddl_session_for, new_core, run_full, tx_ok};
use engine::core::EngineCore;

const PROBES: [&str; 5] = [
    "SET CONSTRAINTS fk_bob DEFERRED",
    "SET CONSTRAINTS s.fk_bob DEFERRED",
    "SET CONSTRAINTS fk_bob IMMEDIATE",
    "SET CONSTRAINTS ALL DEFERRED",
    "SET CONSTRAINTS fk_own, fk_bob DEFERRED",
];

fn world(core: &EngineCore, bob_has_fk: bool) {
    let mut a = ddl_session_for("alice");
    for q in [
        "CREATE SCHEMA s",
        "CREATE TABLE s.par (id BIGINT PRIMARY KEY)",
        "CREATE TABLE s.own (id BIGINT PRIMARY KEY, pid BIGINT, CONSTRAINT fk_own FOREIGN KEY (pid) REFERENCES s.par DEFERRABLE INITIALLY IMMEDIATE)",
    ] {
        auto(core, "alice", &mut a, q);
    }
    if bob_has_fk {
        let mut b = ddl_session_for("bob");
        for q in [
            "CREATE SCHEMA s",
            "CREATE TABLE s.par (id BIGINT PRIMARY KEY)",
            "CREATE TABLE s.c (id BIGINT PRIMARY KEY, pid BIGINT, CONSTRAINT fk_bob FOREIGN KEY (pid) REFERENCES s.par DEFERRABLE INITIALLY IMMEDIATE)",
        ] {
            auto(core, "bob", &mut b, q);
        }
    }
}

fn probe_all(core: &EngineCore, tenant: &str, extended: bool) -> Vec<String> {
    let mut out = Vec::new();
    for sql in PROBES {
        let mut s = ddl_session_for(tenant);
        let mut txn = core.new_session_transaction();
        tx_ok(core, tenant, &mut s, &mut txn, "BEGIN");
        let q = format!("DO $$ BEGIN {sql}; END $$");
        out.push(run_full(core, extended, tenant, &mut s, &mut txn, &q));
        tx_ok(core, tenant, &mut s, &mut txn, "ROLLBACK");
    }
    out
}

/// 他テナントの制約名の有無で、alice・carol の応答が変わらず、他テナントの情報が文言に出ない。
#[test]
fn another_tenants_constraint_names_are_invisible_from_a_do() {
    both(|e| {
        let (alone, _g1) = new_core("sql4507-ten-alone");
        world(&alone, false);
        let (shared, _g2) = new_core("sql4507-ten-shared");
        world(&shared, true);
        for tenant in ["alice", "carol"] {
            let a = probe_all(&alone, tenant, e);
            let b = probe_all(&shared, tenant, e);
            assert_eq!(a, b, "{tenant}");
            for line in &b {
                assert!(!line.contains('#'), "{line}");
                assert!(!line.contains("s.c"), "{line}");
            }
        }
        let alice = probe_all(&shared, "alice", e);
        assert!(alice[0].starts_with("42704"), "{}", alice[0]);
        assert!(alice[1].starts_with("42704"), "{}", alice[1]);
        let bob = probe_all(&shared, "bob", e);
        assert!(bob[1].starts_with("OK"), "{}", bob[1]);
    });
}
