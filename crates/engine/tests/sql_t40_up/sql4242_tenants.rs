//! `SET CONSTRAINTS` の制約名の解決が自テナントの範囲だけを見ることの結合テスト（Issue #4242。TABLE-17・
//! TABLE-21・RLS-10 のポインタ）。3 テナント（alice・bob・carol）で、他テナントの制約名の有無が応答
//! （SQLSTATE・文言）を変えないこと、検査が他テナントの行に影響されないことを固定する。

use super::sql4242_common::{
    auto, both, ctx, ddl_session_for, new_core, rows, run, run_full, tx_ok,
};
use engine::core::EngineCore;

const PROBES: [&str; 6] = [
    "SET CONSTRAINTS fk_bob DEFERRED",
    "SET CONSTRAINTS s.fk_bob DEFERRED",
    "SET CONSTRAINTS fk_bob IMMEDIATE",
    "SET CONSTRAINTS s.fk_bob IMMEDIATE",
    "SET CONSTRAINTS ALL DEFERRED",
    "SET CONSTRAINTS fk_own, fk_bob DEFERRED",
];

fn public_tables(core: &EngineCore) {
    let mut s = ddl_session_for("alice");
    auto(
        core,
        "alice",
        &mut s,
        "CREATE TABLE p (id BIGINT PRIMARY KEY)",
    );
    auto(
        core,
        "alice",
        &mut s,
        "CREATE TABLE cd (id BIGINT PRIMARY KEY, pid BIGINT, CONSTRAINT cd_fk FOREIGN KEY (pid) REFERENCES p DEFERRABLE INITIALLY DEFERRED)",
    );
}

/// alice だけが自分の SCHEMA `s` に `fk_own` を持つ。`bob_has_fk` なら bob も `s` に `fk_bob` を持つ。
fn world(core: &EngineCore, bob_has_fk: bool) {
    public_tables(core);
    let mut a = ddl_session_for("alice");
    auto(core, "alice", &mut a, "CREATE SCHEMA s");
    auto(
        core,
        "alice",
        &mut a,
        "CREATE TABLE s.par (id BIGINT PRIMARY KEY)",
    );
    auto(
        core,
        "alice",
        &mut a,
        "CREATE TABLE s.own (id BIGINT PRIMARY KEY, pid BIGINT, CONSTRAINT fk_own FOREIGN KEY (pid) REFERENCES s.par DEFERRABLE INITIALLY IMMEDIATE)",
    );
    if bob_has_fk {
        let mut b = ddl_session_for("bob");
        auto(core, "bob", &mut b, "CREATE SCHEMA s");
        auto(
            core,
            "bob",
            &mut b,
            "CREATE TABLE s.par (id BIGINT PRIMARY KEY)",
        );
        auto(
            core,
            "bob",
            &mut b,
            "CREATE TABLE s.c (id BIGINT PRIMARY KEY, pid BIGINT, CONSTRAINT fk_bob FOREIGN KEY (pid) REFERENCES s.par DEFERRABLE INITIALLY IMMEDIATE)",
        );
    }
}

fn probe_all(core: &EngineCore, tenant: &str, extended: bool) -> Vec<String> {
    let mut out = Vec::new();
    for sql in PROBES {
        let mut s = ddl_session_for(tenant);
        let mut txn = core.new_session_transaction();
        tx_ok(core, tenant, &mut s, &mut txn, "BEGIN");
        out.push(run_full(core, extended, tenant, &mut s, &mut txn, sql));
        tx_ok(core, tenant, &mut s, &mut txn, "ROLLBACK");
    }
    out
}

/// 他テナントの制約名の有無で、alice・carol の応答（SQLSTATE と文言）が変わらない。
#[test]
fn another_tenants_constraint_names_are_invisible() {
    both(|e| {
        let (alone, _g1) = new_core("sql4242-ten-alone");
        world(&alone, false);
        let (shared, _g2) = new_core("sql4242-ten-shared");
        world(&shared, true);
        let mut c = ddl_session_for("carol");
        auto(&shared, "carol", &mut c, "SELECT 1");

        assert_eq!(
            probe_all(&alone, "alice", e),
            probe_all(&shared, "alice", e)
        );
        assert_eq!(
            probe_all(&alone, "carol", e),
            probe_all(&shared, "carol", e)
        );
        // 他テナントの内部キー・名前が文言に出ない。
        for line in probe_all(&shared, "alice", e)
            .into_iter()
            .chain(probe_all(&shared, "carol", e))
        {
            assert!(!line.contains('#'), "{line}");
            assert!(!line.contains("s.c"), "{line}");
        }
        // alice の結果の期待値（存在しない名前・自分の SCHEMA に無い名前は `42704`、SCHEMA の無い carol は `3F000`）。
        let alice = probe_all(&shared, "alice", e);
        assert!(alice[0].starts_with("42704"), "{}", alice[0]);
        assert!(alice[1].starts_with("42704"), "{}", alice[1]);
        let carol = probe_all(&shared, "carol", e);
        assert!(carol[1].starts_with("3F000"), "{}", carol[1]);
        // 自分の SCHEMA の名前は引ける（bob の `s.fk_bob` は bob だけが引ける）。
        let bob = probe_all(&shared, "bob", e);
        assert!(bob[1].starts_with("OK"), "{}", bob[1]);
        let mut s = ddl_session_for("alice");
        let mut txn = shared.new_session_transaction();
        tx_ok(&shared, "alice", &mut s, &mut txn, "BEGIN");
        assert_eq!(
            run(
                &shared,
                e,
                "alice",
                &mut s,
                &mut txn,
                "SET CONSTRAINTS s.fk_own DEFERRED"
            ),
            "OK"
        );
        tx_ok(&shared, "alice", &mut s, &mut txn, "ROLLBACK");
    });
}

/// alice の切り替え時検査・COMMIT の検査は bob の親行で満たされず、bob・carol の状態は alice の失敗で変わらない。
#[test]
fn checks_do_not_see_other_tenants_rows() {
    both(|e| {
        let (core, _g) = new_core("sql4242-ten-rows");
        public_tables(&core);
        let mut b = ddl_session_for("bob");
        auto(
            &core,
            "bob",
            &mut b,
            "INSERT INTO p (id) VALUES (99) USING OPERATION_ID 'bp99'",
        );

        let mut a = ddl_session_for("alice");
        let mut txn = core.new_session_transaction();
        tx_ok(&core, "alice", &mut a, &mut txn, "BEGIN");
        assert_eq!(
            run(
                &core,
                e,
                "alice",
                &mut a,
                &mut txn,
                "INSERT INTO cd (id, pid) VALUES (1, 99)"
            ),
            "OK"
        );
        assert_eq!(
            run(
                &core,
                e,
                "alice",
                &mut a,
                &mut txn,
                "SET CONSTRAINTS ALL IMMEDIATE"
            ),
            "23503"
        );
        tx_ok(&core, "alice", &mut a, &mut txn, "ROLLBACK");

        // bob は自分の親 99 で満たされ、確定する。carol は alice と同じく拒否される。
        for (tenant, expected) in [("bob", "OK"), ("carol", "23503")] {
            let mut s = ddl_session_for(tenant);
            let mut t = core.new_session_transaction();
            tx_ok(&core, tenant, &mut s, &mut t, "BEGIN");
            assert_eq!(
                run(
                    &core,
                    e,
                    tenant,
                    &mut s,
                    &mut t,
                    "INSERT INTO cd (id, pid) VALUES (1, 99)"
                ),
                "OK"
            );
            assert_eq!(
                run(
                    &core,
                    e,
                    tenant,
                    &mut s,
                    &mut t,
                    "SET CONSTRAINTS ALL IMMEDIATE"
                ),
                expected,
                "{tenant}"
            );
            let end = if expected == "OK" {
                "COMMIT"
            } else {
                "ROLLBACK"
            };
            tx_ok(&core, tenant, &mut s, &mut t, end);
        }
        assert!(rows(&core, "bob", "SELECT id FROM cd").contains("SignedInteger(1)"));
        assert_eq!(rows(&core, "carol", "SELECT id FROM cd"), "[]");
        assert_eq!(rows(&core, "alice", "SELECT id FROM cd"), "[]");
        let _ = ctx("alice");
    });
}
