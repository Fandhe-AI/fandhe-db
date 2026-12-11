//! `SET CONSTRAINTS` の切り替えが、データ変更 CTE の副文のトリガが書いた表の遅延 FK へ効くことの結合テスト
//! （Issue #4242。#4232 の世界。TABLE-17・TABLE-45・SQL-63 のポインタ）。

use super::sql4242_common::{auto, both, ddl_session_for, new_core, rows, run, tx_ok};
use engine::core::EngineCore;

const CTE: &str =
    "WITH d AS (INSERT INTO s.tt (id, body) VALUES (5, 'n') RETURNING id) SELECT id FROM d";

/// 子表 `dc`（`INITIALLY DEFERRED`）・`ii`（`INITIALLY IMMEDIATE`）へ親の無い行（pid = 99）を書く AFTER トリガ。
fn world(core: &EngineCore, timing: &str) {
    let mut s = ddl_session_for("alice");
    let mut stmts: Vec<String> = vec![
        "CREATE TABLE t (id BIGINT PRIMARY KEY)".into(),
        "CREATE TABLE p (id BIGINT PRIMARY KEY)".into(),
        "CREATE TABLE dc (id BIGINT PRIMARY KEY, pid BIGINT REFERENCES p DEFERRABLE INITIALLY DEFERRED)".into(),
        "CREATE TABLE ii (id BIGINT PRIMARY KEY, pid BIGINT REFERENCES p DEFERRABLE INITIALLY IMMEDIATE)".into(),
        "CREATE SCHEMA s".into(),
        "CREATE TABLE s.tt (id BIGINT PRIMARY KEY, body TEXT)".into(),
    ];
    for k in ["dc", "ii"] {
        stmts.push(format!(
            "CREATE FUNCTION w{k}() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN \
             INSERT INTO {k} (id, pid) VALUES (NEW.id, 99); RETURN NEW; END $$"
        ));
        stmts.push(format!(
            "CREATE TRIGGER g_{k} {timing} INSERT ON s.tt FOR EACH ROW EXECUTE FUNCTION w{k}()"
        ));
    }
    for q in stmts {
        auto(core, "alice", &mut s, &q);
    }
}

fn begin<'a>(
    core: &'a EngineCore,
    with_ddl: bool,
    s: &mut engine::sql::mode::SessionState,
    txn: &mut engine::sql::transaction::SessionTransaction<'a>,
) {
    tx_ok(core, "alice", s, txn, "BEGIN");
    if with_ddl {
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        tx_ok(
            core,
            "alice",
            s,
            txn,
            &format!("ALTER TABLE t ADD COLUMN extra{n} TEXT"),
        );
    }
}

fn drop_trigger(core: &EngineCore, k: &str) {
    let mut s = ddl_session_for("alice");
    auto(
        core,
        "alice",
        &mut s,
        &format!("DROP TRIGGER g_{k} ON s.tt"),
    );
}

/// `ii`（`INITIALLY IMMEDIATE`）は `SET CONSTRAINTS ALL DEFERRED` で COMMIT まで遅延する（親を足せば成功、
/// 足さなければ `23503`）。`dc`（`INITIALLY DEFERRED`）は `SET CONSTRAINTS ALL IMMEDIATE`・名前指定で文末に検査される。
#[test]
fn switch_reaches_trigger_writes_of_a_dm_cte_substatement() {
    for timing in ["AFTER", "BEFORE"] {
        for with_ddl in [false, true] {
            both(|e| {
                let (core, _g) = new_core(&format!("sql4242-dm-{timing}-{with_ddl}-{e}"));
                world(&core, timing);
                drop_trigger(&core, "dc");
                let mut s = ddl_session_for("alice");
                let mut txn = core.new_session_transaction();
                // 宣言どおり（即時）なら文末に失敗する。
                begin(&core, with_ddl, &mut s, &mut txn);
                assert_eq!(
                    run(&core, e, "alice", &mut s, &mut txn, CTE),
                    "23503",
                    "{timing} {with_ddl} {e}"
                );
                tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");

                // 遅延へ切り替えれば文は成功し、親を足せば COMMIT が成功する。
                begin(&core, with_ddl, &mut s, &mut txn);
                assert_eq!(
                    run(
                        &core,
                        e,
                        "alice",
                        &mut s,
                        &mut txn,
                        "SET CONSTRAINTS ALL DEFERRED"
                    ),
                    "OK"
                );
                assert_eq!(
                    run(&core, e, "alice", &mut s, &mut txn, CTE),
                    "OK",
                    "{timing} {with_ddl} {e}"
                );
                assert_eq!(
                    run(
                        &core,
                        e,
                        "alice",
                        &mut s,
                        &mut txn,
                        "INSERT INTO p (id) VALUES (99)"
                    ),
                    "OK"
                );
                assert_eq!(run(&core, e, "alice", &mut s, &mut txn, "COMMIT"), "OK");
                assert!(rows(&core, "alice", "SELECT id FROM ii").contains("SignedInteger(5)"));
                auto(
                    &core,
                    "alice",
                    &mut s,
                    "DELETE FROM ii WHERE id = 5 USING OPERATION_ID 'cl'",
                );
                auto(
                    &core,
                    "alice",
                    &mut s,
                    "DELETE FROM p WHERE id = 99 USING OPERATION_ID 'cl2'",
                );
                auto(
                    &core,
                    "alice",
                    &mut s,
                    "DELETE FROM s.tt WHERE id = 5 USING OPERATION_ID 'cl3'",
                );

                // 親が無ければ COMMIT で拒否され、何も残らない。
                begin(&core, with_ddl, &mut s, &mut txn);
                assert_eq!(
                    run(
                        &core,
                        e,
                        "alice",
                        &mut s,
                        &mut txn,
                        "SET CONSTRAINTS ii_pid_fkey DEFERRED"
                    ),
                    "OK"
                );
                assert_eq!(run(&core, e, "alice", &mut s, &mut txn, CTE), "OK");
                assert_eq!(run(&core, e, "alice", &mut s, &mut txn, "COMMIT"), "23503");
                assert_eq!(rows(&core, "alice", "SELECT id FROM ii"), "[]");
                assert_eq!(rows(&core, "alice", "SELECT id FROM s.tt"), "[]");
            });
        }
    }
}

/// `INITIALLY DEFERRED` の FK を即時へ切り替えると、副文のトリガの書き込みも文末に検査される。
#[test]
fn immediate_switch_makes_trigger_writes_fail_at_the_end_of_the_statement() {
    for with_ddl in [false, true] {
        both(|e| {
            let (core, _g) = new_core(&format!("sql4242-dm-imm-{with_ddl}-{e}"));
            world(&core, "AFTER");
            drop_trigger(&core, "ii");
            let mut s = ddl_session_for("alice");
            let mut txn = core.new_session_transaction();
            for sql in [
                "SET CONSTRAINTS ALL IMMEDIATE",
                "SET CONSTRAINTS dc_pid_fkey IMMEDIATE",
            ] {
                tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
                if with_ddl {
                    tx_ok(
                        &core,
                        "alice",
                        &mut s,
                        &mut txn,
                        "ALTER TABLE t ADD COLUMN extra TEXT",
                    );
                }
                assert_eq!(run(&core, e, "alice", &mut s, &mut txn, sql), "OK");
                assert_eq!(
                    run(&core, e, "alice", &mut s, &mut txn, CTE),
                    "23503",
                    "{sql} {with_ddl} {e}"
                );
                tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
                assert_eq!(rows(&core, "alice", "SELECT id FROM dc"), "[]");
            }
        });
    }
}
