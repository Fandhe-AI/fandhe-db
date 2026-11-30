//! DDL を積んだ Tx の `UPDATE`・`DELETE` の部分適用の検出（途中の行で失敗する文・中断 `57014`）と、DDL の前の
//! `SAVEPOINT` への `ROLLBACK TO`（古い定義へ戻ること）を固定する結合テスト（Issue #3737。SQL-80・TABLE-45 の
//! ポインタ。設計記録: `docs/design/explicit-transaction.md` の「#3737 の実装記録」）。
//! 中断は確認点の通過回数で位置を決める（`InterruptScope` の N 回目の poll・期限切れのプローブの N 回目の確認）ため、
//! 時間（sleep・実測時間）に依存しない。

use std::cell::Cell;
use std::rc::Rc;
use std::time::Instant;

use engine::interrupt::{
    checks_seen, install_fire_after_checks_counting_immediate, DeadlineScope, InterruptReason,
    InterruptScope, StatementDeadline,
};
use engine::sql::transaction::TransactionStatus;

use crate::sql3737_common::{assert_oracle, brief, probe_in_tx, with_world, Ddl, PROBE_SET};
use crate::sql3737_txn_update_delete_triggers::{ctx, ddl_session, trigger, tx, tx_ok, PUBLIC_DDL};

const BAD: &str = "CREATE FUNCTION bad() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO uq (k) VALUES (1); RETURN NEW; END $$";
const UQ: [&str; 2] = [
    "CREATE TABLE uq (k INTEGER PRIMARY KEY)",
    "INSERT INTO uq (k) VALUES (1) USING OPERATION_ID 'uq1'",
];

/// A4: DDL → SAVEPOINT sp1 → 成功する文 → SAVEPOINT sp2 → 途中の行（`id = 3`）の本体が `23505` で失敗する文
/// → `ROLLBACK TO sp2` → 成功した文の値だけが残る。失敗した文の行・監査・先に発火した行の効果は残らず、COMMIT の後の
/// autocommit でも同じ値。
#[test]
fn mid_statement_failure_leaves_only_the_earlier_statement_applied() {
    for (label, ev, ok_stmt, bad_stmt, want_stmt, want_audit, want_t) in [
        (
            "update",
            "UPDATE",
            "UPDATE s.t SET v = v + 100 WHERE id = 1",
            "UPDATE s.t SET v = v + 1000",
            "UPDATE 1",
            "a_rec,UPDATE,1,101",
            "1,101,10;2,2,20;3,3,30",
        ),
        (
            "delete",
            "DELETE",
            "DELETE FROM s.t WHERE id = 1",
            "DELETE FROM s.t",
            "DELETE 1",
            "a_rec,DELETE,1,NULL",
            "2,2,20;3,3,30",
        ),
    ] {
        let mut extra: Vec<String> = UQ.iter().map(|s| s.to_string()).collect();
        extra.push(BAD.to_string());
        extra.push(trigger(
            "a_rec",
            &format!("AFTER {ev}"),
            "s.t",
            "ROW",
            "rec",
        ));
        extra.push(format!(
            "CREATE TRIGGER b_bad AFTER {ev} ON s.t FOR EACH ROW WHEN ({}.id = 3) EXECUTE FUNCTION bad()",
            if ev == "UPDATE" { "NEW" } else { "OLD" }
        ));
        let extra: Vec<&str> = extra.iter().map(String::as_str).collect();
        let stmts = [
            "SAVEPOINT sp1",
            ok_stmt,
            "SAVEPOINT sp2",
            bad_stmt,
            "ROLLBACK TO sp2",
        ];
        let probes = [PROBE_SET[0], PROBE_SET[1], "SELECT k FROM uq ORDER BY k"];
        let got = assert_oracle(label, &extra, &stmts, &probes, "COMMIT");
        assert_eq!(
            got.stmts[1],
            format!("{want_stmt} [InTransaction]"),
            "{label}"
        );
        assert!(
            got.stmts[3].starts_with("23505:") && got.stmts[3].ends_with("[Failed]"),
            "{label}: {:?}",
            got.stmts
        );
        assert!(got.stmts[4].ends_with("[InTransaction]"), "{label}");
        // 失敗した文の行・監査（a_rec が先に id = 1・2 で発火していても）・本体の書き込みは残らない。
        let want = vec![want_audit.to_string(), want_t.to_string(), "1".to_string()];
        assert_eq!(got.probes, want, "{label}: in tx");
        assert_eq!(got.after, want, "{label}: after COMMIT");
    }
}

/// 中断の対象にする 3 つの文と、1 行版（確認点の通過回数の差を取る）。
const CANCEL_CASES: [(&str, &str, &str); 3] = [
    (
        "update",
        "UPDATE s.t SET v = v + 1",
        "UPDATE s.t SET v = v + 1 WHERE id = 1",
    ),
    (
        "delete",
        "DELETE FROM s.t WHERE id >= 1",
        "DELETE FROM s.t WHERE id = 1",
    ),
    (
        "delete-fk-walk",
        "DELETE FROM s.par WHERE id = 1",
        "DELETE FROM s.par WHERE id = 1",
    ),
];

const CANCEL_EXTRA: [&str; 4] = [
    "CREATE FUNCTION recchild() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO audit (tg, op, o, n) VALUES (TG_NAME, TG_OP, NULL, NULL); RETURN OLD; END $$",
    "CREATE TRIGGER a_rec AFTER UPDATE ON s.t FOR EACH ROW EXECUTE FUNCTION rec()",
    "CREATE TRIGGER b_rec AFTER DELETE ON s.t FOR EACH ROW EXECUTE FUNCTION rec()",
    "CREATE TRIGGER c_chi AFTER DELETE ON s.chi FOR EACH ROW EXECUTE FUNCTION recchild()",
];

/// A5: どこで止まっても 57014・部分適用なし・`ROLLBACK TO` で復帰できる。確認点の通過回数 N を 0 から全回数まで掃引し
/// （最初・途中・最後付近のすべて）、最後の確認点の 1 つ後（N = 全回数）で完了することを境界として固定する。
/// 3 行の文の全回数が 1 行の文より多いことで、複数行の途中（行ループの内側）に当たる N が存在することを示す。
#[test]
fn cancellation_at_every_check_point_leaves_no_partial_effect() {
    for (label, many, one) in CANCEL_CASES {
        with_world(label, Ddl::InTx, &CANCEL_EXTRA, |core, s, txn| {
            tx_ok(core, "alice", s, txn, "SAVEPOINT sp");
            let baseline: Vec<String> = PROBE_SET
                .iter()
                .map(|q| probe_in_tx(core, s, txn, q))
                .collect();
            // 較正: 発火させずに通した確認点の総数。
            let total = |sql: &str, txn: &mut _, s: &mut _| -> u32 {
                let n;
                {
                    let _g = install_fire_after_checks_counting_immediate(u32::MAX);
                    let r = tx(core, "alice", s, txn, sql);
                    assert!(r.is_ok(), "{label}: calibration {}", brief(&r));
                    n = checks_seen();
                }
                tx_ok(core, "alice", s, txn, "ROLLBACK TO sp");
                n
            };
            let k_many = total(many, txn, s);
            let k_one = total(one, txn, s);
            if label != "delete-fk-walk" {
                assert!(
                    k_many > k_one,
                    "{label}: a multi-row statement must pass more check points ({k_many} vs {k_one})"
                );
            }
            // 掃引: 全回数より前のどの位置でも 57014。
            for n in 0..k_many {
                let r = {
                    let _g = install_fire_after_checks_counting_immediate(n);
                    tx(core, "alice", s, txn, many)
                };
                assert_eq!(
                    r.as_ref().err().map(|e| e.wire_code()),
                    Some("57014"),
                    "{label}: n={n}: {}",
                    brief(&r)
                );
                assert_eq!(txn.status(), TransactionStatus::Failed, "{label}: n={n}");
                tx_ok(core, "alice", s, txn, "ROLLBACK TO sp");
                assert_eq!(txn.status(), TransactionStatus::InTransaction);
                let now: Vec<String> = PROBE_SET
                    .iter()
                    .map(|q| probe_in_tx(core, s, txn, q))
                    .collect();
                assert_eq!(now, baseline, "{label}: n={n}: partial application");
            }
            // 境界: 全回数ぶん通せば完了し、効果が現れる。
            let done = {
                let _g = install_fire_after_checks_counting_immediate(k_many);
                tx(core, "alice", s, txn, many)
            };
            assert!(done.is_ok(), "{label}: n={k_many}: {}", brief(&done));
            let after: Vec<String> = PROBE_SET
                .iter()
                .map(|q| probe_in_tx(core, s, txn, q))
                .collect();
            assert_ne!(after, baseline, "{label}: the completed statement applies");
            tx_ok(core, "alice", s, txn, "ROLLBACK");
        });
    }
}

/// A5: `InterruptScope`（切断・取り消しの poll）が N 回目の poll で発火する形。poll の総数は文の行数に依らないため
/// （行ループの内側の確認は期限切れのプローブが担う）、確認点の位置は N 回目の poll で動かし、最初・途中・最後の
/// すべてで 57014・部分適用なし・復帰、総数の 1 つ後（N = 総数 + 1）で完了することを固定する。期限切れ（deadline）の
/// 形も 1 つ: 既に過ぎた期限は最初の確認点で 57014 になる。
#[test]
fn interrupt_scope_and_expired_deadline_cancel_without_partial_effect() {
    for (label, many, _) in CANCEL_CASES {
        with_world(label, Ddl::InTx, &CANCEL_EXTRA, |core, s, txn| {
            tx_ok(core, "alice", s, txn, "SAVEPOINT sp");
            let baseline: Vec<String> = PROBE_SET
                .iter()
                .map(|q| probe_in_tx(core, s, txn, q))
                .collect();
            let polls = Rc::new(Cell::new(0u32));
            {
                let c = polls.clone();
                let _g = InterruptScope::install(Box::new(move || {
                    c.set(c.get() + 1);
                    None
                }));
                assert!(tx(core, "alice", s, txn, many).is_ok(), "{label}");
            }
            tx_ok(core, "alice", s, txn, "ROLLBACK TO sp");
            let total = polls.get();
            assert!(total >= 2, "{label}: expect several polls, got {total}");
            for fire_at in 1..=total {
                let seen = Rc::new(Cell::new(0u32));
                let c = seen.clone();
                let r = {
                    let _g = InterruptScope::install(Box::new(move || {
                        c.set(c.get() + 1);
                        (c.get() == fire_at).then_some(InterruptReason::UserCancel)
                    }));
                    tx(core, "alice", s, txn, many)
                };
                assert_eq!(
                    r.as_ref().err().map(|e| e.wire_code()),
                    Some("57014"),
                    "{label}: poll {fire_at}: {}",
                    brief(&r)
                );
                assert_eq!(txn.status(), TransactionStatus::Failed);
                tx_ok(core, "alice", s, txn, "ROLLBACK TO sp");
                let now: Vec<String> = PROBE_SET
                    .iter()
                    .map(|q| probe_in_tx(core, s, txn, q))
                    .collect();
                assert_eq!(
                    now, baseline,
                    "{label}: poll {fire_at}: partial application"
                );
            }
            // 境界: 総数より後の poll で発火する設定は、文が完了した後に効くだけで文を止めない。
            {
                let c = Rc::new(Cell::new(0u32));
                let _g = InterruptScope::install(Box::new(move || {
                    c.set(c.get() + 1);
                    (c.get() == total + 1).then_some(InterruptReason::UserCancel)
                }));
                assert!(tx(core, "alice", s, txn, many).is_ok(), "{label}: boundary");
            }
            tx_ok(core, "alice", s, txn, "ROLLBACK TO sp");
            // 期限切れ: すでに過ぎた期限（時間の経過に依存しない）。
            let r = {
                let _g = DeadlineScope::install(StatementDeadline::at(Instant::now()));
                tx(core, "alice", s, txn, many)
            };
            assert_eq!(
                r.as_ref().err().map(|e| e.wire_code()),
                Some("57014"),
                "{label}: deadline: {}",
                brief(&r)
            );
            assert_eq!(txn.status(), TransactionStatus::Failed);
            tx_ok(core, "alice", s, txn, "ROLLBACK TO sp");
            let now: Vec<String> = PROBE_SET
                .iter()
                .map(|q| probe_in_tx(core, s, txn, q))
                .collect();
            assert_eq!(now, baseline, "{label}: deadline: partial application");
            // 復帰後は中断なしで同じ文が通る。
            assert!(
                tx(core, "alice", s, txn, many).is_ok(),
                "{label}: recovered"
            );
            tx_ok(core, "alice", s, txn, "ROLLBACK");
        });
    }
}

const RD: &str = "CREATE FUNCTION rd() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO audit (tg, op, o, n, z) VALUES (TG_NAME, TG_OP, NULL, 1, 7); RETURN NEW; END $$";

fn step<'a>(
    core: &'a engine::core::EngineCore,
    s: &mut engine::sql::mode::SessionState,
    txn: &mut engine::sql::transaction::SessionTransaction<'a>,
    sql: &str,
) -> String {
    let r = tx(core, "alice", s, txn, sql);
    format!("{} [{:?}]", brief(&r), txn.status())
}

/// A6: DDL の前の SAVEPOINT へ `ROLLBACK TO` すると、本体が使う列（DDL で足す `audit.z`）が消えて古い定義に戻り、
/// DDL を積み直すと再び発火する。各段を「DDL を流さない世界」「DDL を確定させた世界」の Tx と比べ、COMMIT の後の
/// autocommit も確定させた世界と一致させる。
#[test]
fn rollback_to_before_ddl_restores_the_old_definition_and_reapplying_fires_again() {
    let ddl = PUBLIC_DDL[0];
    for (label, ev, stmt1, stmt2, want_ok, want_audit) in [
        (
            "update",
            "UPDATE",
            "UPDATE s.t SET v = 10 WHERE id = 1",
            "UPDATE s.t SET v = 20 WHERE id = 2",
            "UPDATE 1",
            "a_rd,UPDATE,NULL,1",
        ),
        (
            "delete",
            "DELETE",
            "DELETE FROM s.t WHERE id = 1",
            "DELETE FROM s.t WHERE id = 2",
            "DELETE 1",
            "a_rd,DELETE,NULL,1",
        ),
    ] {
        let extra = [
            RD.to_string(),
            format!("CREATE TRIGGER a_rd AFTER {ev} ON s.t FOR EACH ROW EXECUTE FUNCTION rd()"),
        ];
        let extra: Vec<&str> = extra.iter().map(String::as_str).collect();
        // オラクル: 古い定義（DDL なし）は本体が `z` を書けず 42703、新しい定義（確定済み）は発火する。
        let old = with_world(label, Ddl::Never, &extra, |core, s, txn| {
            step(core, s, txn, stmt1)
        });
        assert!(
            old.starts_with("42703:") && old.ends_with("[Failed]"),
            "{label}: {old}"
        );
        let new = with_world(label, Ddl::Committed, &extra, |core, s, txn| {
            step(core, s, txn, stmt1)
        });
        assert_eq!(new, format!("{want_ok} [InTransaction]"), "{label}");
        // 検証対象: 同じ Tx で SAVEPOINT → DDL → 発火 → 巻き戻し → 古い定義 → 積み直し → 発火。
        let core_view = {
            with_world(label, Ddl::Never, &extra, |core, s, txn| {
                let mut seen = Vec::new();
                tx_ok(core, "alice", s, txn, "SAVEPOINT sp0");
                tx_ok(core, "alice", s, txn, ddl);
                seen.push(step(core, s, txn, stmt1));
                tx_ok(core, "alice", s, txn, "ROLLBACK TO sp0");
                seen.push(step(core, s, txn, stmt1));
                tx_ok(core, "alice", s, txn, "ROLLBACK TO sp0");
                tx_ok(core, "alice", s, txn, ddl);
                seen.push(step(core, s, txn, stmt1));
                seen.push(probe_in_tx(core, s, txn, PROBE_SET[0]));
                // 古い定義へ戻った間の失敗が残した効果はなく、積み直しの後の 1 回だけが監査に現れる。
                tx_ok(core, "alice", s, txn, "COMMIT");
                seen.push(brief(&core.execute_sql_in_session(
                    &ctx("alice"),
                    &mut engine::sql::mode::SessionState::default(),
                    "SELECT tg, op, o, n, z FROM audit ORDER BY tg",
                )));
                seen.push(brief(&core.execute_sql_in_session(
                    &ctx("alice"),
                    &mut ddl_session(),
                    stmt2,
                )));
                seen
            })
        };
        assert_eq!(core_view[0], new, "{label}: first firing");
        assert_eq!(
            core_view[1], old,
            "{label}: after ROLLBACK TO the old definition returns"
        );
        assert_eq!(core_view[2], new, "{label}: re-applied DDL fires again");
        assert_eq!(core_view[3], want_audit, "{label}: audit in tx");
        assert_eq!(
            core_view[4],
            format!("ROWS [{want_audit},7]"),
            "{label}: audit after COMMIT"
        );
        // COMMIT の後の autocommit は、DDL を確定させた世界の autocommit と同じ。
        let oracle_after = with_world(label, Ddl::Committed, &extra, |core, s, txn| {
            tx_ok(core, "alice", s, txn, "COMMIT");
            brief(&core.execute_sql_in_session(&ctx("alice"), &mut ddl_session(), stmt2))
        });
        assert_eq!(
            core_view[5], oracle_after,
            "{label}: autocommit after COMMIT"
        );
    }
}
