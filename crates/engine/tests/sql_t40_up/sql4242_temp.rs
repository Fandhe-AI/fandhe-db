//! `SET CONSTRAINTS` が一時表の制約名も解決することの結合テスト（Issue #4242。TABLE-17・TABLE-21・TABLE-44 の
//! ポインタ。設計記録: `docs/design/foreign-key.md`「SET CONSTRAINTS」節）。
//!
//! 一時表は `FOREIGN KEY` を持てないので、一時表の制約は常に `NOT DEFERRABLE` 側（`DEFERRED` は `42809`、
//! `IMMEDIATE` は受理）。未修飾名は暗黙の `pg_temp` として永続の関係より先に見る。

use super::sql4242_common::{auto, both, ctx, ddl_session_for, new_core, run, tx_ok};
use engine::core::EngineCore;

/// 永続表: 親 `p`、子 `cd`（`shadow_fk` は `DEFERRABLE`）。
fn permanent(core: &EngineCore) {
    let mut s = ddl_session_for("alice");
    for q in [
        "CREATE TABLE p (id BIGINT PRIMARY KEY)",
        "CREATE TABLE cd (id BIGINT PRIMARY KEY, pid BIGINT, CONSTRAINT shadow_fk FOREIGN KEY (pid) REFERENCES p DEFERRABLE INITIALLY IMMEDIATE)",
    ] {
        auto(core, "alice", &mut s, q);
    }
}

const TEMP_DDL: &str = "CREATE TEMP TABLE tt (id BIGINT, v BIGINT, CONSTRAINT tt_pk PRIMARY KEY (id), \
     CONSTRAINT tt_uq UNIQUE (v), CONSTRAINT tt_chk CHECK (v > 0), CONSTRAINT shadow_fk CHECK (v < 100))";

/// トランザクション外の結果（自動コミット）。
fn outside(
    core: &EngineCore,
    tenant: &str,
    s: &mut engine::sql::mode::SessionState,
    sql: &str,
) -> String {
    match core.execute_sql_in_session(&ctx(tenant), s, sql) {
        Ok(_) => "OK".to_string(),
        Err(e) => e.wire_code().to_string(),
    }
}

/// 一時表の PK・UNIQUE・CHECK は名前で指せる。`DEFERRED` は `42809`、`IMMEDIATE` は受理。未知の名前は `42704`。
#[test]
fn temp_table_constraints_are_resolved_by_name() {
    both(|e| {
        let (core, _guard) = new_core("sql4242-temp-names");
        permanent(&core);
        let mut s = ddl_session_for("alice");
        auto(&core, "alice", &mut s, TEMP_DDL);
        let mut txn = core.new_session_transaction();
        for (sql, code) in [
            ("SET CONSTRAINTS tt_pk DEFERRED", "42809"),
            ("SET CONSTRAINTS tt_uq DEFERRED", "42809"),
            ("SET CONSTRAINTS tt_chk DEFERRED", "42809"),
            ("SET CONSTRAINTS pg_temp.tt_chk DEFERRED", "42809"),
            ("SET CONSTRAINTS tt_pk IMMEDIATE", "OK"),
            ("SET CONSTRAINTS tt_chk, tt_uq IMMEDIATE", "OK"),
            ("SET CONSTRAINTS pg_temp.tt_chk IMMEDIATE", "OK"),
            ("SET CONSTRAINTS tt_missing DEFERRED", "42704"),
            ("SET CONSTRAINTS pg_temp.tt_missing IMMEDIATE", "42704"),
            // 永続の表の名前は `pg_temp` では引かない。
            ("SET CONSTRAINTS pg_temp.shadow_fk DEFERRED", "42809"),
            ("SET CONSTRAINTS pg_temp.cd_missing DEFERRED", "42704"),
        ] {
            tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
            assert_eq!(run(&core, e, "alice", &mut s, &mut txn, sql), code, "{sql}");
            tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
        }
        // トランザクション外も同じ名前解決（効果は無いが、名前の誤りと `42809` は観測できる）。
        assert_eq!(
            outside(&core, "alice", &mut s, "SET CONSTRAINTS tt_chk DEFERRED"),
            "42809"
        );
        assert_eq!(
            outside(&core, "alice", &mut s, "SET CONSTRAINTS tt_chk IMMEDIATE"),
            "OK"
        );
    });
}

/// 同名なら一時表が先（暗黙の `pg_temp`）。`public.` で修飾すれば永続の `DEFERRABLE` な外部キーに当たる。
#[test]
fn unqualified_name_prefers_the_temp_table() {
    both(|e| {
        let (core, _guard) = new_core("sql4242-temp-shadow");
        permanent(&core);
        let mut s = ddl_session_for("alice");
        let mut txn = core.new_session_transaction();
        // 一時表が無い間は永続の外部キーに当たる。
        tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
        assert_eq!(
            run(
                &core,
                e,
                "alice",
                &mut s,
                &mut txn,
                "SET CONSTRAINTS shadow_fk DEFERRED"
            ),
            "OK"
        );
        tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
        auto(&core, "alice", &mut s, TEMP_DDL);
        for (sql, code) in [
            ("SET CONSTRAINTS shadow_fk DEFERRED", "42809"),
            ("SET CONSTRAINTS public.shadow_fk DEFERRED", "OK"),
            ("SET CONSTRAINTS pg_temp.shadow_fk DEFERRED", "42809"),
        ] {
            tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
            assert_eq!(run(&core, e, "alice", &mut s, &mut txn, sql), code, "{sql}");
            tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
        }
    });
}

/// 一時表は自セッションのものだけが見える。別セッション・別テナントからは名前が存在しない（`42704`）。
#[test]
fn temp_table_constraints_are_invisible_to_other_sessions() {
    both(|e| {
        let (core, _guard) = new_core("sql4242-temp-iso");
        permanent(&core);
        let mut alice = ddl_session_for("alice");
        auto(&core, "alice", &mut alice, TEMP_DDL);
        let mut bob = ddl_session_for("bob");
        let mut alice2 = ddl_session_for("alice");
        for (tenant, s) in [("bob", &mut bob), ("alice", &mut alice2)] {
            let mut txn = core.new_session_transaction();
            tx_ok(&core, tenant, s, &mut txn, "BEGIN");
            assert_eq!(
                run(
                    &core,
                    e,
                    tenant,
                    s,
                    &mut txn,
                    "SET CONSTRAINTS tt_chk IMMEDIATE"
                ),
                "42704",
                "{tenant}"
            );
            tx_ok(&core, tenant, s, &mut txn, "ROLLBACK");
        }
    });
}
