//! DDL を積んだ明示 Tx の、一時表だけの文（Issue #4341。SQL-80 のポインタ。設計記録:
//! `docs/design/explicit-transaction.md` の「#4341 の実装記録」）。
//!
//! 一時コアだけで完結する文は、`removed`・SCHEMA・guarded の後も、同じ DDL を先に確定させた世界と一致する。
//! 永続表との混在・`USING OPERATION_ID`・行ロック句・`MERGE`・CTAS・一時表の DDL は閉じたまま。

use engine::core::EngineCore;
use engine::sql::mode::SessionState;
use engine::sql::transaction::TransactionStatus;

use crate::sql4341_common::{
    auto_ok, new_core, observe, owner, read_auto, run, run_ok, seed, seed_temp, show, state, Entry,
    State, ENTRIES, READ1, STATES,
};

const FORMS: &[&str] = &[
    "SELECT id, body FROM tmp1 ORDER BY id",
    "SELECT id FROM tmp1",
    "SELECT count(*) FROM tmp1",
    "SELECT tmp1.id, tmp2.body FROM tmp1 JOIN tmp2 ON tmp1.id = tmp2.id ORDER BY tmp1.id",
    "SELECT id FROM tmp1 UNION SELECT id FROM tmp2 ORDER BY id",
    "EXPLAIN SELECT id FROM tmp1",
    "EXPLAIN (FORMAT JSON) SELECT id FROM tmp1",
    "INSERT INTO tmp1 (id, body) VALUES (4, 'd')",
    "INSERT INTO tmp1 (id, body) VALUES (4, 'd') RETURNING id, body",
    "UPDATE tmp1 SET body = 'z' WHERE id = 1",
    "UPDATE tmp1 SET body = 'z' WHERE id = 1 RETURNING id, body",
    "DELETE FROM tmp1 WHERE id = 1",
    "DELETE FROM tmp1 WHERE id = 1 RETURNING id",
    "TRUNCATE TABLE tmp1",
    "UPDATE tmp1 SET body = tmp2.body FROM tmp2 WHERE tmp1.id = tmp2.id RETURNING tmp1.id",
    "DELETE FROM tmp1 USING tmp2 WHERE tmp1.id = tmp2.id",
    "INSERT INTO tmp1 (id, body) VALUES (1, 'd') ON CONFLICT (id) DO NOTHING",
    "INSERT INTO tmp1 (id, body) VALUES (1, 'd') ON CONFLICT (id) DO UPDATE SET body = EXCLUDED.body",
    "UPDATE tmp1 SET body = 'z' WHERE id > 1",
    "DELETE FROM tmp1 WHERE id > 1",
];

// DDL の状態 × 文の形 × 入口 × 終端が、オラクルと一致する。
#[test]
fn temp_only_statements_after_ddl_match_the_committed_ddl_oracle() {
    for st in STATES {
        for (i, stmt) in FORMS.iter().enumerate() {
            // 終端は形ごとに交互にし、状態ごとに両方の終端を通す。
            let end = if i % 2 == 0 { "COMMIT" } else { "ROLLBACK" };
            for entry in ENTRIES {
                let want = observe(st, stmt, true, entry, end);
                assert!(
                    !want[0].starts_with("ERR"),
                    "{} {entry:?} {stmt}: {}",
                    st.name,
                    want[0]
                );
                let got = observe(st, stmt, false, entry, end);
                assert_eq!(got, want, "{} {entry:?} {stmt} {end}", st.name);
            }
        }
    }
}

// 変えない拒否: 混在・`OPERATION_ID`・行ロック句・`MERGE`・CTAS・一時表の DDL は `0A000`。
// tracked: #3533
// intentional: docs/design/explicit-transaction.md
#[test]
fn unsupported_temp_forms_stay_rejected_after_ddl() {
    for name in ["removed", "schema-rename", "privilege"] {
        let st = state(name);
        for stmt in [
            "SELECT tmp1.id FROM tmp1 JOIN t ON tmp1.id = t.id",
            "UPDATE tmp1 SET body = t.body FROM t WHERE tmp1.id = t.id",
            "DELETE FROM t USING tmp1 WHERE t.id = tmp1.id",
            "UPDATE tmp1 SET body = 'z' WHERE id = 1 USING OPERATION_ID 'op-1'",
            "DELETE FROM tmp1 USING tmp2 WHERE tmp1.id = tmp2.id USING OPERATION_ID 'op-2'",
            "SELECT id FROM tmp1 FOR UPDATE",
            "MERGE INTO tmp1 USING tmp2 ON tmp1.id = tmp2.id WHEN MATCHED THEN DELETE",
            "CREATE TABLE copy1 AS SELECT id FROM tmp1",
            "CREATE TEMP TABLE tmp9 (id BIGINT PRIMARY KEY)",
            "DROP TABLE tmp2",
        ] {
            for entry in [Entry::Simple, Entry::ParsedAfterDdl] {
                let got = observe(st, stmt, false, entry, "COMMIT");
                // 一時表の DDL の拡張クエリは Tx の版の照合が先に閉じる形もあるため、SQLSTATE だけを固定する。
                assert!(
                    got[0].starts_with("ERR 0A000"),
                    "{name} {entry:?} {stmt}: {}",
                    got[0]
                );
                // Parse の失敗で Tx を失敗にするのは呼び出し側（wire）のため、状態は簡易クエリで固定する。
                if entry == Entry::Simple {
                    assert!(got[0].ends_with("[Failed]"), "{name} {stmt}: {}", got[0]);
                }
                assert!(!got[0].contains("tmp9"), "{}", got[0]);
                assert!(got[2].contains("\"a\""), "{name} {stmt}: {}", got[2]);
            }
        }
    }
}

// 同じ Tx で作った・消した永続の関係との混在は受理しない。
// intentional: docs/design/explicit-transaction.md
#[test]
fn mixtures_with_relations_changed_in_the_transaction_are_not_accepted() {
    for (ddl, stmt) in [
        (
            "CREATE TABLE n (id BIGINT PRIMARY KEY)",
            "SELECT tmp1.id FROM tmp1 JOIN n ON tmp1.id = n.id",
        ),
        (
            "DROP TABLE t",
            "SELECT tmp1.id FROM tmp1 JOIN t ON tmp1.id = t.id",
        ),
    ] {
        let (core, _g) = new_core("sql4341-mixed-tx");
        let mut s = owner("alice");
        seed(&core, "alice", &mut s);
        let mut txn = core.new_session_transaction();
        run_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
        run_ok(&core, "alice", &mut s, &mut txn, ddl);
        let e = run(&core, "alice", &mut s, &mut txn, stmt).expect_err(stmt);
        assert!(
            matches!(e.wire_code(), "0A000" | "42P01"),
            "{stmt}: {} {e}",
            e.wire_code()
        );
        assert_eq!(txn.status(), TransactionStatus::Failed, "{stmt}");
    }
}

// 版の照合の除外: UDF を呼ぶ一時表の結合 DML は、関係の DDL の後も全入口でオラクルと一致する。
#[test]
fn udf_calling_temp_joined_dml_after_table_ddl_matches_the_oracle() {
    let st = State {
        name: "create-table",
        pre: &["CREATE FUNCTION d(a bigint) AS a + 1"],
        ddl: "CREATE TABLE n (id BIGINT PRIMARY KEY)",
    };
    for stmt in [
        "UPDATE tmp1 SET body = tmp2.body FROM tmp2 WHERE tmp1.id = tmp2.id RETURNING d(tmp1.id)",
        "DELETE FROM tmp1 USING tmp2 WHERE tmp1.id = tmp2.id RETURNING d(tmp1.id)",
    ] {
        for entry in ENTRIES {
            let want = observe(&st, stmt, true, entry, "COMMIT");
            assert!(!want[0].starts_with("ERR"), "{entry:?} {stmt}: {}", want[0]);
            assert_eq!(
                observe(&st, stmt, false, entry, "COMMIT"),
                want,
                "{entry:?} {stmt}"
            );
        }
    }
}

/// 未確定の DDL の効果を観測する形: DDL・他セッションが流す読み取り。
struct Effect {
    pre: &'static [&'static str],
    ddl: &'static str,
    probes: &'static [&'static str],
}

const EFFECTS: &[Effect] = &[
    // `removed` の印を立てた上で、確定すれば見える改名を残す。
    Effect {
        pre: &[],
        ddl: "ALTER TABLE t RENAME TO t_rn ;; ALTER TABLE t_rn RENAME TO t ;; ALTER TABLE t RENAME TO t2",
        probes: &["SELECT id FROM t", "SELECT id FROM t2"],
    },
    Effect {
        pre: &["CREATE SCHEMA sc", "CREATE TABLE sc.x (k INTEGER)"],
        ddl: "DROP SCHEMA sc CASCADE",
        probes: &["SELECT k FROM sc.x"],
    },
    Effect {
        pre: &[],
        ddl: "REVOKE SELECT ON t FROM rb",
        probes: &["SELECT id FROM t"],
    },
];

/// ロール `rb` で ACL を判定される別セッション。
fn role_member(tenant: &str) -> SessionState {
    let mut s = SessionState::default();
    assert!(s.bind_resolution_tenant(tenant));
    s.bind_role_ids(2, 2);
    s
}

/// 別セッション（alice と、他テナント）が DDL の対象を読んだ結果。
fn probe(core: &EngineCore, effect: &Effect) -> Vec<String> {
    let mut out = Vec::new();
    for tenant in ["alice", "bob", "carol"] {
        let mut s = role_member(tenant);
        for sql in effect.probes {
            out.push(read_auto(core, tenant, &mut s, sql));
        }
    }
    out
}

/// alice の応答・状態と、他から見た DDL の対象。`with_peers` は他テナントが同名の一時表と行を持つ世界。
fn tenant_world(effect: &Effect, end: &str, with_peers: bool) -> Vec<String> {
    let (core, _g) = new_core("sql4341-tenants");
    let mut a = owner("alice");
    seed(&core, "alice", &mut a);
    for sql in effect.pre {
        auto_ok(&core, "alice", &mut a, sql);
    }
    let mut peers = Vec::new();
    if with_peers {
        for tenant in ["bob", "carol"] {
            let mut s = owner(tenant);
            create_peer_roles(&core, tenant);
            seed_temp(&core, tenant, &mut s, "peer");
            auto_ok(
                &core,
                tenant,
                &mut s,
                &format!(
                    "INSERT INTO t (id, body) VALUES (9, 'peer') USING OPERATION_ID 'seed-{tenant}'"
                ),
            );
            peers.push((tenant, s));
        }
    }
    let before = probe(&core, effect);
    let mut other = owner("alice");
    let mut txn = core.new_session_transaction();
    run_ok(&core, "alice", &mut a, &mut txn, "BEGIN");
    run_ok(&core, "alice", &mut a, &mut txn, effect.ddl);
    let mut mine = Vec::new();
    for sql in ["UPDATE tmp1 SET body = 'z' WHERE id = 1", READ1] {
        let r = show(run(&core, "alice", &mut a, &mut txn, sql));
        mine.push(format!("{r} [{:?}]", txn.status()));
    }
    // 未確定の DDL は、別セッションにも他テナントにも見えない。
    assert_eq!(probe(&core, effect), before, "{} {end}", effect.ddl);
    for (tenant, s) in peers.iter_mut() {
        let seen = read_auto(&core, tenant, s, READ1);
        assert!(seen.contains("peer") && !seen.contains("\"z\""), "{seen}");
    }
    assert!(read_auto(&core, "alice", &mut other, READ1).starts_with("ERR 42P01"));
    run_ok(&core, "alice", &mut a, &mut txn, end);
    mine.push(read_auto(&core, "alice", &mut a, READ1));
    // 観測が DDL の効果を捉えていること（COMMIT の後だけ変わる）。
    assert_eq!(
        probe(&core, effect) != before,
        end == "COMMIT",
        "{} {end}",
        effect.ddl
    );
    for (tenant, s) in peers.iter_mut() {
        assert!(read_auto(&core, tenant, s, READ1).contains("peer"));
    }
    mine
}

/// `owner(tenant)` が束縛するロールを、そのテナントに作る（ID は全テナントで通し。alice の `ra`・`rb` の続き）。
fn create_peer_roles(core: &EngineCore, tenant: &str) {
    let mut unbound = SessionState::default();
    unbound.allow_ddl();
    assert!(unbound.bind_resolution_tenant(tenant));
    for sql in ["CREATE ROLE ra", "CREATE ROLE rb"] {
        auto_ok(core, tenant, &mut unbound, sql);
    }
}

// 3 テナント: alice の応答・Tx の状態は他テナントの有無で変わらず、未確定の DDL は他から見えない。
#[test]
fn other_tenants_and_sessions_do_not_see_temp_writes_or_uncommitted_ddl() {
    for effect in EFFECTS {
        for end in ["COMMIT", "ROLLBACK"] {
            let alone = tenant_world(effect, end, false);
            assert!(!alone[0].starts_with("ERR"), "{}", alone[0]);
            assert_eq!(
                tenant_world(effect, end, true),
                alone,
                "{} {end}",
                effect.ddl
            );
        }
    }
}
