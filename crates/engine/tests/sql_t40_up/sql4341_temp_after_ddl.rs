//! DDL を積んだ明示 Tx の、一時表だけの文（Issue #4341。SQL-80 のポインタ。設計記録:
//! `docs/design/explicit-transaction.md` の「#4341 の実装記録」）。
//!
//! 一時コアだけで完結する文は、`removed`・SCHEMA・guarded の後も、同じ DDL を先に確定させた世界と一致する。
//! 永続表との混在・`USING OPERATION_ID`・行ロック句・`MERGE`・CTAS・一時表の DDL は閉じたまま。

use engine::sql::transaction::TransactionStatus;

use crate::sql4341_common::{
    auto_ok, new_core, observe, owner, read_auto, run, run_ok, seed, seed_temp, state, Entry,
    ENTRIES, READ1, STATES,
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

// 3 テナントと同じテナントの別セッション: 未確定の DDL と一時表の書き込みは、他から見えず、他の一時表を変えない。
#[test]
fn other_tenants_and_sessions_do_not_see_temp_writes_or_uncommitted_ddl() {
    for name in ["removed", "schema-cascade", "privilege"] {
        let st = state(name);
        for end in ["COMMIT", "ROLLBACK"] {
            let (core, _g) = new_core("sql4341-tenants");
            let mut a = owner("alice");
            seed(&core, "alice", &mut a);
            for sql in st.pre {
                auto_ok(&core, "alice", &mut a, sql);
            }
            let mut peers = Vec::new();
            for tenant in ["bob", "carol"] {
                let mut s = owner(tenant);
                seed_temp(&core, tenant, &mut s, "peer");
                peers.push((tenant, s));
            }
            let mut other = owner("alice");
            let mut txn = core.new_session_transaction();
            run_ok(&core, "alice", &mut a, &mut txn, "BEGIN");
            run_ok(&core, "alice", &mut a, &mut txn, st.ddl);
            run_ok(
                &core,
                "alice",
                &mut a,
                &mut txn,
                "UPDATE tmp1 SET body = 'z' WHERE id = 1",
            );
            for (tenant, s) in peers.iter_mut() {
                let seen = read_auto(&core, tenant, s, READ1);
                assert!(seen.contains("peer") && !seen.contains("\"z\""), "{seen}");
            }
            assert!(read_auto(&core, "alice", &mut other, READ1).starts_with("ERR 42P01"));
            run_ok(&core, "alice", &mut a, &mut txn, end);
            let mine = read_auto(&core, "alice", &mut a, READ1);
            assert_eq!(
                mine.contains("\"z\""),
                end == "COMMIT",
                "{name} {end}: {mine}"
            );
            for (tenant, s) in peers.iter_mut() {
                assert!(read_auto(&core, tenant, s, READ1).contains("peer"));
            }
        }
    }
}
