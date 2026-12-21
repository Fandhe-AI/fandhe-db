//! `SET CONSTRAINTS` が遅延可能な外部キーの検査時点を切り替えることの結合テスト（Issue #4242。TABLE-17・
//! TABLE-21 のポインタ。設計記録: `docs/design/foreign-key.md`「SET CONSTRAINTS（Issue #4242）」）。
//! 簡易クエリと拡張クエリの両方、明示 Tx と DDL 済みの Tx で固定する。

use super::sql4242_common::{auto, both, ctx, ddl_session_for, new_core, rows, run, schema, tx_ok};
use engine::sql::transaction::TransactionStatus;

/// 親 99 の無い子行を 1 件書く文（`USING OPERATION_ID` は明示 Tx の中では不要）。
fn child(table: &str, id: i64) -> String {
    format!("INSERT INTO {table} (id, pid) VALUES ({id}, 99)")
}

macro_rules! fixture {
    ($label:expr, $core:ident, $s:ident, $txn:ident) => {
        let ($core, _guard) = new_core(&format!("sql4242-{}", $label));
        schema(&$core);
        let mut $s = ddl_session_for("alice");
        let mut $txn = $core.new_session_transaction();
    };
}

/// 溜まっている違反は、`IMMEDIATE` への切り替えの文自身が `23503` で失敗する。次の文は `25P02`。ROLLBACK で何も残らない。
#[test]
fn switching_to_immediate_fails_on_a_pending_violation() {
    for sql in [
        "SET CONSTRAINTS ALL IMMEDIATE",
        "SET CONSTRAINTS cd_fk IMMEDIATE",
        "SET CONSTRAINTS public.cd_fk IMMEDIATE",
        "SET CONSTRAINTS cd_fk, cd2_fk IMMEDIATE",
    ] {
        both(|e| {
            fixture!("imm-fail", core, s, txn);
            tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
            assert_eq!(
                run(&core, e, "alice", &mut s, &mut txn, &child("cd", 1)),
                "OK"
            );
            assert_eq!(
                run(&core, e, "alice", &mut s, &mut txn, sql),
                "23503",
                "{sql}"
            );
            assert_eq!(txn.status(), TransactionStatus::Failed);
            assert_eq!(
                run(&core, e, "alice", &mut s, &mut txn, "SELECT 1"),
                "25P02"
            );
            tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
            assert_eq!(rows(&core, "alice", "SELECT id FROM cd"), "[]");
        });
    }
}

/// 違反が無ければ切り替えは成功し、以後の違反は文末に `23503`（親側の DELETE も同じ）。
#[test]
fn after_switching_to_immediate_violations_are_checked_per_statement() {
    both(|e| {
        fixture!("imm-ok", core, s, txn);
        auto(
            &core,
            "alice",
            &mut s,
            "INSERT INTO p (id) VALUES (99) USING OPERATION_ID 'p99'",
        );
        tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
        assert_eq!(
            run(
                &core,
                e,
                "alice",
                &mut s,
                &mut txn,
                "SET CONSTRAINTS ALL IMMEDIATE"
            ),
            "OK"
        );
        assert_eq!(
            run(&core, e, "alice", &mut s, &mut txn, &child("cd", 1)),
            "OK"
        );
        assert_eq!(
            run(
                &core,
                e,
                "alice",
                &mut s,
                &mut txn,
                &child("cd", 2).replace("99", "98")
            ),
            "23503"
        );
        tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");

        tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
        assert_eq!(
            run(&core, e, "alice", &mut s, &mut txn, &child("cd", 1)),
            "OK"
        );
        assert_eq!(
            run(
                &core,
                e,
                "alice",
                &mut s,
                &mut txn,
                "SET CONSTRAINTS cd_fk IMMEDIATE"
            ),
            "OK"
        );
        assert_eq!(
            run(
                &core,
                e,
                "alice",
                &mut s,
                &mut txn,
                "DELETE FROM p WHERE id = 99"
            ),
            "23503"
        );
        tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
    });
}

/// 切り替えの対象外の FK は遅延したまま。1 件を直して名前指定で切り替えても、残りの違反は COMMIT で拾う。
#[test]
fn switching_one_fk_leaves_the_others_deferred() {
    both(|e| {
        fixture!("two-fks", core, s, txn);
        tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
        assert_eq!(
            run(&core, e, "alice", &mut s, &mut txn, &child("cd", 1)),
            "OK"
        );
        // cd2 には別の違反（親 77 は無い）。親 99 を足すと cd の違反だけが解消する。
        assert_eq!(
            run(
                &core,
                e,
                "alice",
                &mut s,
                &mut txn,
                "INSERT INTO cd2 (id, pid) VALUES (2, 77)"
            ),
            "OK"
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
        assert_eq!(
            run(
                &core,
                e,
                "alice",
                &mut s,
                &mut txn,
                "SET CONSTRAINTS cd_fk IMMEDIATE"
            ),
            "OK"
        );
        assert_eq!(txn.status(), TransactionStatus::InTransaction);
        assert_eq!(run(&core, e, "alice", &mut s, &mut txn, "COMMIT"), "23503");
        assert_eq!(rows(&core, "alice", "SELECT id FROM cd"), "[]");
    });
}

/// `DEFERRABLE INITIALLY IMMEDIATE` の FK は、`ALL DEFERRED`・名前指定の `DEFERRED` で COMMIT まで遅延できる。
#[test]
fn deferred_switch_delays_an_initially_immediate_fk_until_commit() {
    for sql in [
        "SET CONSTRAINTS ALL DEFERRED",
        "SET CONSTRAINTS ci_fk DEFERRED",
        "SET CONSTRAINTS public.ci_fk DEFERRED",
    ] {
        both(|e| {
            fixture!("def", core, s, txn);
            // 宣言どおりなら文末に失敗する。
            tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
            assert_eq!(
                run(&core, e, "alice", &mut s, &mut txn, &child("ci", 1)),
                "23503"
            );
            tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");

            // 切り替えれば文は成功し、親を足せば COMMIT が成功する。
            tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
            assert_eq!(run(&core, e, "alice", &mut s, &mut txn, sql), "OK", "{sql}");
            assert_eq!(
                run(&core, e, "alice", &mut s, &mut txn, &child("ci", 1)),
                "OK"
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
            assert!(rows(&core, "alice", "SELECT id FROM ci").contains("SignedInteger(1)"));

            // 足さなければ COMMIT で `23503` になり Tx ごと巻き戻る。
            let (core2, _g) = new_core("sql4242-def2");
            schema(&core2);
            let mut s2 = ddl_session_for("alice");
            let mut txn2 = core2.new_session_transaction();
            tx_ok(&core2, "alice", &mut s2, &mut txn2, "BEGIN");
            assert_eq!(run(&core2, e, "alice", &mut s2, &mut txn2, sql), "OK");
            assert_eq!(
                run(&core2, e, "alice", &mut s2, &mut txn2, &child("ci", 1)),
                "OK"
            );
            assert_eq!(
                run(&core2, e, "alice", &mut s2, &mut txn2, "COMMIT"),
                "23503"
            );
            assert_eq!(txn2.status(), TransactionStatus::Idle);
            assert_eq!(rows(&core2, "alice", "SELECT id FROM ci"), "[]");
        });
    }
}

/// 親側の検査（親行の DELETE）も遅延に従う。
#[test]
fn deferred_switch_applies_to_the_parent_side_check() {
    both(|e| {
        fixture!("parent", core, s, txn);
        auto(
            &core,
            "alice",
            &mut s,
            "INSERT INTO p (id) VALUES (99) USING OPERATION_ID 'p99'",
        );
        auto(
            &core,
            "alice",
            &mut s,
            "INSERT INTO ci (id, pid) VALUES (1, 99) USING OPERATION_ID 'c1'",
        );
        tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
        assert_eq!(
            run(
                &core,
                e,
                "alice",
                &mut s,
                &mut txn,
                "DELETE FROM p WHERE id = 99"
            ),
            "23503"
        );
        tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
        tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
        assert_eq!(
            run(
                &core,
                e,
                "alice",
                &mut s,
                &mut txn,
                "SET CONSTRAINTS ci_fk DEFERRED"
            ),
            "OK"
        );
        assert_eq!(
            run(
                &core,
                e,
                "alice",
                &mut s,
                &mut txn,
                "DELETE FROM p WHERE id = 99"
            ),
            "OK"
        );
        assert_eq!(run(&core, e, "alice", &mut s, &mut txn, "COMMIT"), "23503");
        assert!(rows(&core, "alice", "SELECT id FROM p").contains("SignedInteger(99)"));
    });
}

/// `NOT DEFERRABLE`: 名指しの `DEFERRED` は `42809`、`IMMEDIATE` は受理（無変化）。`ALL DEFERRED` でも文末に検査する。
#[test]
fn not_deferrable_constraints_stay_immediate() {
    both(|e| {
        fixture!("nd", core, s, txn);
        tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
        assert_eq!(
            run(
                &core,
                e,
                "alice",
                &mut s,
                &mut txn,
                "SET CONSTRAINTS cn_fk DEFERRED"
            ),
            "42809"
        );
        assert_eq!(txn.status(), TransactionStatus::Failed);
        tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");

        tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
        assert_eq!(
            run(
                &core,
                e,
                "alice",
                &mut s,
                &mut txn,
                "SET CONSTRAINTS cn_fk IMMEDIATE"
            ),
            "OK"
        );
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
            run(&core, e, "alice", &mut s, &mut txn, &child("cn", 1)),
            "23503"
        );
        tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");

        // 主キー・CHECK の制約名も同じ（`DEFERRED` は `42809`、`IMMEDIATE` は受理）。
        tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
        assert_eq!(
            run(
                &core,
                e,
                "alice",
                &mut s,
                &mut txn,
                "SET CONSTRAINTS cn_pkey IMMEDIATE"
            ),
            "OK"
        );
        assert_eq!(
            run(
                &core,
                e,
                "alice",
                &mut s,
                &mut txn,
                "SET CONSTRAINTS cn_pkey DEFERRED"
            ),
            "42809"
        );
        tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
    });
}

/// 名前: 存在しない名前は `42704`、入力順の最初の問題で止まる。存在しない SCHEMA は `3F000`。
/// 同名の制約が複数の表にあれば両方に効く。
#[test]
fn name_resolution_errors_and_multiple_targets() {
    both(|e| {
        fixture!("names", core, s, txn);
        for (sql, code) in [
            ("SET CONSTRAINTS nope DEFERRED", "42704"),
            ("SET CONSTRAINTS cd_fk, nope DEFERRED", "42704"),
            ("SET CONSTRAINTS nope, cn_fk DEFERRED", "42704"),
            ("SET CONSTRAINTS cn_fk, nope DEFERRED", "42809"),
            ("SET CONSTRAINTS nosuch.cd_fk DEFERRED", "3F000"),
            ("SET CONSTRAINTS pg_catalog.cd_fk DEFERRED", "42704"),
        ] {
            tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
            assert_eq!(run(&core, e, "alice", &mut s, &mut txn, sql), code, "{sql}");
            tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
        }
    });
    // 同名の FK が 2 つの表にある（`x_fk`）。1 つの名前で両方を遅延できる。
    both(|e| {
        let (core, _g) = new_core("sql4242-samename");
        let mut s = ddl_session_for("alice");
        for q in [
            "CREATE TABLE p (id BIGINT PRIMARY KEY)",
            "CREATE TABLE a (id BIGINT PRIMARY KEY, pid BIGINT, CONSTRAINT x_fk FOREIGN KEY (pid) REFERENCES p DEFERRABLE INITIALLY IMMEDIATE)",
            "CREATE TABLE b (id BIGINT PRIMARY KEY, pid BIGINT, CONSTRAINT x_fk FOREIGN KEY (pid) REFERENCES p DEFERRABLE INITIALLY IMMEDIATE)",
        ] {
            auto(&core, "alice", &mut s, q);
        }
        let mut txn = core.new_session_transaction();
        tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
        assert_eq!(
            run(
                &core,
                e,
                "alice",
                &mut s,
                &mut txn,
                "SET CONSTRAINTS x_fk DEFERRED"
            ),
            "OK"
        );
        assert_eq!(
            run(
                &core,
                e,
                "alice",
                &mut s,
                &mut txn,
                "INSERT INTO a (id, pid) VALUES (1, 5)"
            ),
            "OK"
        );
        assert_eq!(
            run(
                &core,
                e,
                "alice",
                &mut s,
                &mut txn,
                "INSERT INTO b (id, pid) VALUES (1, 5)"
            ),
            "OK"
        );
        assert_eq!(run(&core, e, "alice", &mut s, &mut txn, "COMMIT"), "23503");
    });
}

/// 優先順位: `ALL` の後の個別指定が優先し、個別指定の後の `ALL` は個別指定を消す。
#[test]
fn explicit_names_override_all_and_all_resets_them() {
    both(|e| {
        fixture!("prec", core, s, txn);
        tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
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
            run(
                &core,
                e,
                "alice",
                &mut s,
                &mut txn,
                "SET CONSTRAINTS ci_fk IMMEDIATE"
            ),
            "OK"
        );
        assert_eq!(
            run(&core, e, "alice", &mut s, &mut txn, &child("ci", 1)),
            "23503"
        );
        tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");

        tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
        assert_eq!(
            run(
                &core,
                e,
                "alice",
                &mut s,
                &mut txn,
                "SET CONSTRAINTS ci_fk IMMEDIATE"
            ),
            "OK"
        );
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
            run(&core, e, "alice", &mut s, &mut txn, &child("ci", 1)),
            "OK"
        );
        tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
    });
}

/// `SET CONSTRAINTS` を writer 取得の前に受理しても、最初の書き込みから効く。
#[test]
fn switch_before_the_first_write_applies_when_the_writer_is_acquired() {
    both(|e| {
        fixture!("pre-writer", core, s, txn);
        tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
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
            run(&core, e, "alice", &mut s, &mut txn, &child("ci", 1)),
            "OK"
        );
        assert_eq!(run(&core, e, "alice", &mut s, &mut txn, "COMMIT"), "23503");
    });
}

/// COMMIT・ROLLBACK の後の次の Tx では宣言どおりに戻る。
#[test]
fn modes_do_not_survive_commit_or_rollback() {
    both(|e| {
        fixture!("reset", core, s, txn);
        for end in ["COMMIT", "ROLLBACK"] {
            tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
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
            assert_eq!(run(&core, e, "alice", &mut s, &mut txn, end), "OK");
            tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
            assert_eq!(
                run(&core, e, "alice", &mut s, &mut txn, &child("ci", 1)),
                "23503",
                "{end}"
            );
            tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
        }
    });
}

/// DDL 済みの Tx でも受理し、同じ Tx で作った FK の名前も引ける。
#[test]
fn works_in_a_tx_with_ddl_and_resolves_names_created_in_the_tx() {
    both(|e| {
        fixture!("ddl", core, s, txn);
        tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
        tx_ok(
            &core,
            "alice",
            &mut s,
            &mut txn,
            "ALTER TABLE t ADD COLUMN extra TEXT",
        );
        assert_eq!(
            run(&core, e, "alice", &mut s, &mut txn,
                "CREATE TABLE cx (id BIGINT PRIMARY KEY, pid BIGINT, CONSTRAINT cx_fk FOREIGN KEY (pid) REFERENCES p DEFERRABLE INITIALLY IMMEDIATE)"),
            "OK"
        );
        assert_eq!(
            run(
                &core,
                e,
                "alice",
                &mut s,
                &mut txn,
                "SET CONSTRAINTS cx_fk DEFERRED"
            ),
            "OK"
        );
        assert_eq!(
            run(
                &core,
                e,
                "alice",
                &mut s,
                &mut txn,
                "SET CONSTRAINTS ci_fk DEFERRED"
            ),
            "OK"
        );
        assert_eq!(
            run(&core, e, "alice", &mut s, &mut txn, &child("ci", 1)),
            "OK"
        );
        assert_eq!(
            run(
                &core,
                e,
                "alice",
                &mut s,
                &mut txn,
                "SET CONSTRAINTS cx_fk IMMEDIATE"
            ),
            "OK"
        );
        assert_eq!(
            run(
                &core,
                e,
                "alice",
                &mut s,
                &mut txn,
                "SET CONSTRAINTS ci_fk IMMEDIATE"
            ),
            "23503"
        );
        tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
    });
}

/// DEFERRED を受理した Tx は、個別指定の鍵（子表の内部キー）が同じ Tx の RENAME でずれても違反を見逃さない。
#[test]
fn a_rename_after_deferred_does_not_hide_a_violation_from_commit() {
    both(|e| {
        fixture!("rename", core, s, txn);
        tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
        assert_eq!(
            run(
                &core,
                e,
                "alice",
                &mut s,
                &mut txn,
                "SET CONSTRAINTS ci_fk DEFERRED"
            ),
            "OK"
        );
        assert_eq!(
            run(&core, e, "alice", &mut s, &mut txn, &child("ci", 1)),
            "OK"
        );
        assert_eq!(
            run(
                &core,
                e,
                "alice",
                &mut s,
                &mut txn,
                "ALTER TABLE ci RENAME TO ci_moved"
            ),
            "OK"
        );
        assert_eq!(run(&core, e, "alice", &mut s, &mut txn, "COMMIT"), "23503");
        assert_eq!(rows(&core, "alice", "SELECT id FROM ci"), "[]");
    });
}

/// savepoint: `ROLLBACK TO` は指定を時点へ戻し、`RELEASE` は戻さない。切り替えの失敗は `ROLLBACK TO` で復帰できる。
#[test]
fn savepoints_restore_the_modes() {
    both(|e| {
        fixture!("sp", core, s, txn);
        // ROLLBACK TO: 遅延が取り消され、違反行も消える。
        tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
        tx_ok(&core, "alice", &mut s, &mut txn, "SAVEPOINT a");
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
            run(&core, e, "alice", &mut s, &mut txn, &child("ci", 1)),
            "OK"
        );
        tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK TO a");
        assert_eq!(
            run(&core, e, "alice", &mut s, &mut txn, &child("ci", 2)),
            "23503"
        );
        tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");

        // RELEASE: 遅延のまま。
        tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
        tx_ok(&core, "alice", &mut s, &mut txn, "SAVEPOINT a");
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
        tx_ok(&core, "alice", &mut s, &mut txn, "RELEASE a");
        assert_eq!(
            run(&core, e, "alice", &mut s, &mut txn, &child("ci", 1)),
            "OK"
        );
        assert_eq!(run(&core, e, "alice", &mut s, &mut txn, "COMMIT"), "23503");

        // 切り替えの失敗（違反あり）は `ROLLBACK TO` で復帰でき、savepoint より前の違反は COMMIT で拾う。
        tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
        assert_eq!(
            run(&core, e, "alice", &mut s, &mut txn, &child("cd", 1)),
            "OK"
        );
        tx_ok(&core, "alice", &mut s, &mut txn, "SAVEPOINT a");
        assert_eq!(
            run(
                &core,
                e,
                "alice",
                &mut s,
                &mut txn,
                "SET CONSTRAINTS ALL IMMEDIATE"
            ),
            "23503"
        );
        tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK TO a");
        assert_eq!(run(&core, e, "alice", &mut s, &mut txn, "COMMIT"), "23503");
    });
}

/// 単独の DML・UPSERT・複数行 INSERT・UPDATE で切り替えが効く。
#[test]
fn switch_applies_to_every_write_form() {
    both(|e| {
        fixture!("forms", core, s, txn);
        auto(
            &core,
            "alice",
            &mut s,
            "INSERT INTO p (id) VALUES (1) USING OPERATION_ID 'p1'",
        );
        for stmt in [
            "INSERT INTO ci (id, pid) VALUES (1, 99), (2, 99)",
            "INSERT INTO ci (id, pid) VALUES (1, 99) ON CONFLICT (id) DO UPDATE SET pid = 99",
        ] {
            tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
            assert_eq!(
                run(&core, e, "alice", &mut s, &mut txn, stmt),
                "23503",
                "{stmt}"
            );
            tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
            tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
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
                run(&core, e, "alice", &mut s, &mut txn, stmt),
                "OK",
                "{stmt}"
            );
            tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
        }
        // UPDATE
        auto(
            &core,
            "alice",
            &mut s,
            "INSERT INTO ci (id, pid) VALUES (7, 1) USING OPERATION_ID 'c7'",
        );
        tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
        assert_eq!(
            run(
                &core,
                e,
                "alice",
                &mut s,
                &mut txn,
                "UPDATE ci SET pid = 99 WHERE id >= 7 AND id <= 7"
            ),
            "23503"
        );
        tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
        tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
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
            run(
                &core,
                e,
                "alice",
                &mut s,
                &mut txn,
                "UPDATE ci SET pid = 99 WHERE id >= 7 AND id <= 7"
            ),
            "OK"
        );
        assert_eq!(run(&core, e, "alice", &mut s, &mut txn, "COMMIT"), "23503");
    });
}

/// MERGE の補完走査も実効モードに従う。
#[test]
fn merge_follows_the_effective_mode() {
    both(|e| {
        fixture!("merge", core, s, txn);
        auto(
            &core,
            "alice",
            &mut s,
            "INSERT INTO u (id) VALUES (1) USING OPERATION_ID 'u1'",
        );
        let merge = "MERGE INTO ci USING u ON ci.id = u.id WHEN NOT MATCHED THEN INSERT (id, pid) VALUES (u.id, 99)";
        tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
        let immediate = run(&core, e, "alice", &mut s, &mut txn, merge);
        tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
        assert_eq!(immediate, "23503");
        tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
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
        assert_eq!(run(&core, e, "alice", &mut s, &mut txn, merge), "OK");
        assert_eq!(run(&core, e, "alice", &mut s, &mut txn, "COMMIT"), "23503");
    });
}

/// トランザクション外: 警告つきで成功し効果は無い。名前の解決エラーは出る。セッション専用入口も同じ。
#[test]
fn outside_a_transaction_it_succeeds_without_effect() {
    let (core, _g) = new_core("sql4242-auto");
    schema(&core);
    let mut s = ddl_session_for("alice");
    for (sql, code) in [
        ("SET CONSTRAINTS ALL DEFERRED", "OK"),
        ("SET CONSTRAINTS ci_fk DEFERRED", "OK"),
        ("SET CONSTRAINTS nope DEFERRED", "42704"),
        ("SET CONSTRAINTS cn_fk DEFERRED", "42809"),
        ("SET CONSTRAINTS cn_fk IMMEDIATE", "OK"),
    ] {
        let r = core.execute_sql_in_session(&ctx("alice"), &mut s, sql);
        let got = match &r {
            Ok(_) => "OK".to_string(),
            Err(e) => e.wire_code().to_string(),
        };
        assert_eq!(got, code, "session: {sql}");
        let mut txn = core.new_session_transaction();
        both(|e| {
            assert_eq!(
                run(&core, e, "alice", &mut s, &mut txn, sql),
                code,
                "idle: {sql}"
            )
        });
    }
    // 効果が無いので、次の autocommit の違反は文末に検査される。
    let r = core.execute_sql_in_session(
        &ctx("alice"),
        &mut s,
        "INSERT INTO ci (id, pid) VALUES (1, 99) USING OPERATION_ID 'x1'",
    );
    assert_eq!(r.expect_err("immediate").wire_code(), "23503");
}

/// READ ONLY の Tx でも受理し、`SET TRANSACTION` を妨げない。構文の誤りは `42601`。
#[test]
fn read_only_ordering_and_syntax() {
    both(|e| {
        fixture!("misc", core, s, txn);
        tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN READ ONLY");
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
        tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");

        tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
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
            run(
                &core,
                e,
                "alice",
                &mut s,
                &mut txn,
                "SET TRANSACTION ISOLATION LEVEL SERIALIZABLE"
            ),
            "OK"
        );
        assert_eq!(
            run(
                &core,
                e,
                "alice",
                &mut s,
                &mut txn,
                "SET CONSTRAINTS ALL DEFERRED;"
            ),
            "OK"
        );
        tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");

        for sql in [
            "SET CONSTRAINTS ALL, cd_fk DEFERRED",
            "SET CONSTRAINTS DEFERRED",
            "SET CONSTRAINTS ALL",
            "SET CONSTRAINTS cd_fk DEFERRED extra",
        ] {
            tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
            assert_eq!(
                run(&core, e, "alice", &mut s, &mut txn, sql),
                "42601",
                "{sql}"
            );
            tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
        }
    });
}

/// 名前解決は読み取り集合へ記録しない（記録すると、無関係な commit の後の最初の書き込みが `40001` になる）。
#[test]
fn name_resolution_does_not_poison_the_read_set() {
    let (core, _g) = new_core("sql4242-readset");
    schema(&core);
    let mut s = ddl_session_for("alice");
    let mut other = ddl_session_for("alice");
    let mut txn = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    assert_eq!(
        run(
            &core,
            false,
            "alice",
            &mut s,
            &mut txn,
            "SET CONSTRAINTS cd_fk DEFERRED"
        ),
        "OK"
    );
    auto(
        &core,
        "alice",
        &mut other,
        "INSERT INTO p (id) VALUES (1) USING OPERATION_ID 'o1'",
    );
    assert_eq!(
        run(
            &core,
            false,
            "alice",
            &mut s,
            &mut txn,
            "INSERT INTO u (id) VALUES (1)"
        ),
        "OK"
    );
    assert_eq!(run(&core, false, "alice", &mut s, &mut txn, "COMMIT"), "OK");
}

/// 一時表があるセッション・`public` を隠す `search_path` でも、名前は解決される（トークンを関係参照と誤認しない）。
#[test]
fn works_with_temp_tables_and_a_search_path_that_hides_public() {
    both(|e| {
        fixture!("temp-path", core, s, txn);
        auto(
            &core,
            "alice",
            &mut s,
            "CREATE TEMP TABLE tmp (id BIGINT PRIMARY KEY)",
        );
        tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
        assert_eq!(
            run(
                &core,
                e,
                "alice",
                &mut s,
                &mut txn,
                "SET CONSTRAINTS ci_fk DEFERRED"
            ),
            "OK"
        );
        assert_eq!(
            run(
                &core,
                e,
                "alice",
                &mut s,
                &mut txn,
                "SET CONSTRAINTS public.ci_fk IMMEDIATE"
            ),
            "OK"
        );
        tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");

        auto(&core, "alice", &mut s, "CREATE SCHEMA hid");
        auto(&core, "alice", &mut s, "SET search_path = hid");
        tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
        // `public` が経路に無いので未修飾名は見つからない。修飾名は引ける。
        assert_eq!(
            run(
                &core,
                e,
                "alice",
                &mut s,
                &mut txn,
                "SET CONSTRAINTS ci_fk DEFERRED"
            ),
            "42704"
        );
        tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
        tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
        assert_eq!(
            run(
                &core,
                e,
                "alice",
                &mut s,
                &mut txn,
                "SET CONSTRAINTS public.ci_fk DEFERRED"
            ),
            "OK"
        );
        tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
    });
}

/// `DO` の中の `SET CONSTRAINTS`（Issue #4507）は Tx の指定として効く（黙って成功するだけにならない）。
#[test]
fn inside_a_do_block_it_switches_the_tx_modes() {
    both(|e| {
        fixture!("do", core, s, txn);
        tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
        let r = run(
            &core,
            e,
            "alice",
            &mut s,
            &mut txn,
            "DO $$ BEGIN SET CONSTRAINTS ALL DEFERRED; END $$",
        );
        assert_eq!(r, "OK");
        assert_eq!(
            run(&core, e, "alice", &mut s, &mut txn, &child("ci", 1)),
            "OK"
        );
        assert_eq!(run(&core, e, "alice", &mut s, &mut txn, "COMMIT"), "23503");
        assert_eq!(rows(&core, "alice", "SELECT id FROM ci"), "[]");
    });
}

/// `SET CONSTRAINTS` は表の改名後も個別指定を保つ（宣言へ戻らず、文末で検査される）。
#[test]
fn an_immediate_override_survives_a_table_rename() {
    both(|e| {
        fixture!("rename-override", core, s, txn);
        tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
        assert_eq!(
            run(
                &core,
                e,
                "alice",
                &mut s,
                &mut txn,
                "SET CONSTRAINTS cd_fk IMMEDIATE"
            ),
            "OK"
        );
        assert_eq!(
            run(
                &core,
                e,
                "alice",
                &mut s,
                &mut txn,
                "ALTER TABLE cd RENAME TO cd_moved"
            ),
            "OK"
        );
        assert_eq!(
            run(&core, e, "alice", &mut s, &mut txn, &child("cd_moved", 1)),
            "23503"
        );
    });
}

/// SCHEMA の USAGE が無い主体は、修飾名では `42501`、未修飾名の探索では当該 SCHEMA を飛ばす。
#[test]
fn schema_usage_is_required_to_resolve_a_constraint_name() {
    use super::sql4039_common::{member, owner, run as prep, world};
    let (core, _guard) = world("sql4242-usage", false);
    let mut o = owner(0);
    for q in [
        "CREATE TABLE s.par (id BIGINT PRIMARY KEY)",
        "CREATE TABLE s.chd (id BIGINT, pid BIGINT, CONSTRAINT chd_fk FOREIGN KEY (pid) REFERENCES s.par (id) DEFERRABLE)",
    ] {
        prep(&core, "alice", &mut o, q);
    }
    both(|e| {
        let mut m = member(0);
        assert!(m.bind_resolution_tenant("alice"));
        let mut txn = core.new_session_transaction();
        tx_ok(&core, "alice", &mut m, &mut txn, "BEGIN");
        assert_eq!(
            run(
                &core,
                e,
                "alice",
                &mut m,
                &mut txn,
                "SET CONSTRAINTS s.chd_fk DEFERRED"
            ),
            "42501"
        );
        let mut m = member(0);
        assert!(m.bind_resolution_tenant("alice"));
        let mut txn = core.new_session_transaction();
        tx_ok(&core, "alice", &mut m, &mut txn, "BEGIN");
        assert_eq!(
            run(
                &core,
                e,
                "alice",
                &mut m,
                &mut txn,
                "SET CONSTRAINTS ALL DEFERRED"
            ),
            "OK"
        );
        let mut m = member(0);
        assert!(m.bind_resolution_tenant("alice"));
        let mut txn = core.new_session_transaction();
        tx_ok(&core, "alice", &mut m, &mut txn, "BEGIN");
        tx_ok(&core, "alice", &mut m, &mut txn, "SET search_path = s");
        assert_eq!(
            run(
                &core,
                e,
                "alice",
                &mut m,
                &mut txn,
                "SET CONSTRAINTS chd_fk DEFERRED"
            ),
            "42704"
        );
    });
}

/// `SET CONSTRAINTS` は 1 文として文数の上限に数える。上限を越えた文はカタログを走査せず `54000` で失敗する。
#[test]
fn set_constraints_counts_toward_the_statement_limit() {
    use engine::sql::transaction::TransactionLimits;
    use std::time::Duration;
    both(|e| {
        let (core, _guard) = new_core("sql4242-stmt-limit");
        schema(&core);
        let core = core.with_transaction_limits(TransactionLimits {
            max_duration: Duration::from_secs(60),
            max_statements: 3,
        });
        let mut s = ddl_session_for("alice");
        let mut txn = core.new_session_transaction();
        tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
        for _ in 0..3 {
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
        }
        assert_eq!(
            run(
                &core,
                e,
                "alice",
                &mut s,
                &mut txn,
                "SET CONSTRAINTS ALL DEFERRED"
            ),
            "54000"
        );
        assert_eq!(txn.status(), TransactionStatus::Failed);
    });
}
