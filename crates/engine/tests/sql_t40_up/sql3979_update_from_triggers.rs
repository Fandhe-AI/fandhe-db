//! DDL を積んだ明示 Tx の `UPDATE ... FROM` のトリガ発火の結合テスト（Issue #3979。SQL-53・SQL-80・TABLE-45 のポインタ。
//! 設計記録: `docs/design/explicit-transaction.md` の #3979 の実装記録）。
//!
//! 結合実行器は素の `UPDATE` と同じトリガの計画・発火の部品を共有 write txn で通るため、`check_post_ddl_triggers` の
//! 事前拒否を外し、実行本体に任せる。オラクルは「同じ DDL を自動コミットで先に確定させた世界の Tx」で、簡易・拡張クエリとも
//! 結果・コマンドタグ・Tx の状態・Tx 内の観測・終端後の観測が一致し（`assert_oracle`）、絶対値も固定する。比較対象の世界でも
//! 拒否される形（結合形 UPDATE の文トリガ・`RETURNING` 付き）は、同じ SQLSTATE・文言で拒否されることだけを固定する。

use std::cell::Cell;
use std::rc::Rc;

use engine::core::EngineCore;
use engine::interrupt::{
    checks_seen, install_fire_after_checks_counting_immediate, InterruptReason, InterruptScope,
};
use engine::sql::mode::SessionState;
use engine::sql::transaction::{SessionTransaction, TransactionStatus};

use crate::sql3737_common::{
    assert_oracle, brief, probe_auto, probe_in_tx, with_world, Ddl, PROBE_SET,
};
use crate::sql3737_txn_update_delete_triggers::{
    auto, ddl_session_for, new_core, trigger, tx, tx_ok, PUBLIC_DDL, SETUP,
};

const SET_FROM: &str = "UPDATE s.t AS x SET v = 9 FROM s.par AS p WHERE x.id = p.id";
const BUMP: &str = "CREATE FUNCTION bump() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN NEW.w := NEW.w + 100; RETURN NEW; END $$";
const SKIP: &str = "CREATE FUNCTION skip() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO audit (tg, op, o, n) VALUES (TG_NAME, TG_OP, OLD.v, NULL); RETURN NULL; END $$";
const CASCADE: &str = "UPDATE s.par AS p SET id = 10 FROM s.t AS x WHERE p.id = x.id AND x.id = 1";
const ZERO: &str = "UPDATE s.t AS x SET v = 9 FROM s.par AS p WHERE x.id = p.id AND p.id = 99";
const OF_W: &str = "CREATE TRIGGER a AFTER UPDATE OF w ON s.t FOR EACH ROW EXECUTE FUNCTION rec()";
const BASE_ROWS: &str = "1,1,10;2,2,20;3,3,30";
/// 比較対象の世界でも拒否される形の文言（絶対値）。
const STMT_MSG: &str = "0A000: feature not supported: statement-level triggers are not supported for this write path [Failed]";
const RETURNING_MSG: &str =
    "0A000: feature not supported: triggers are not supported for this write path [Failed]";
const CHILD_STMT_MSG: &str = "0A000: feature not supported: statement-level triggers on tables affected by referential actions are not supported [Failed]";

fn t(name: &str, when: &str, target: &str, level: &str, func: &str) -> String {
    trigger(name, when, target, level, func)
}

fn strs(v: &[String]) -> Vec<&str> {
    v.iter().map(String::as_str).collect()
}

type FiringCase = (
    &'static str,
    Vec<String>,
    &'static str,
    &'static str,
    [&'static str; 3],
);

/// (ラベル, 追加の世界, 文, 期待する文の結果, 期待する Tx 内の probe)。probe は監査・対象表 `s.t`・子表 `s.chi`。
/// 各ケースは簡易・拡張クエリとも比較対象の世界と全一致する（`assert_oracle`）。
#[test]
fn update_from_trigger_firing_matches_the_committed_ddl_oracle() {
    let cases: Vec<FiringCase> = vec![
        (
            "after-row",
            vec![t("a", "AFTER UPDATE", "s.t", "ROW", "rec")],
            SET_FROM,
            "UPDATE 1",
            ["a,UPDATE,1,9", "1,9,10;2,2,20;3,3,30", "1"],
        ),
        (
            "before-row",
            vec![t("a", "BEFORE UPDATE", "s.t", "ROW", "rec")],
            SET_FROM,
            "UPDATE 1",
            ["a,UPDATE,1,9", "1,9,10;2,2,20;3,3,30", "1"],
        ),
        (
            "before-row-new-rewrite",
            vec![BUMP.into(), t("a", "BEFORE UPDATE", "s.t", "ROW", "bump")],
            SET_FROM,
            "UPDATE 1",
            ["", "1,9,110;2,2,20;3,3,30", "1"],
        ),
        (
            "before-row-return-null",
            vec![SKIP.into(), t("a", "BEFORE UPDATE", "s.t", "ROW", "skip")],
            SET_FROM,
            "UPDATE 0",
            ["a,UPDATE,1,NULL", BASE_ROWS, "1"],
        ),
        (
            "zero-rows",
            vec![t("a", "AFTER UPDATE", "s.t", "ROW", "rec")],
            ZERO,
            "UPDATE 0",
            ["", BASE_ROWS, "1"],
        ),
        (
            "multi-match",
            vec![t("a", "AFTER UPDATE", "s.t", "ROW", "rec")],
            "UPDATE s.t AS x SET v = 9 FROM s.t AS y WHERE x.id = y.id",
            "UPDATE 3",
            [
                "a,UPDATE,1,9;a,UPDATE,2,9;a,UPDATE,3,9",
                "1,9,10;2,9,20;3,9,30",
                "1",
            ],
        ),
        (
            "two-triggers-name-order",
            vec![
                t("z", "AFTER UPDATE", "s.t", "ROW", "rec"),
                t("a", "BEFORE UPDATE", "s.t", "ROW", "rec"),
            ],
            SET_FROM,
            "UPDATE 1",
            ["a,UPDATE,1,9;z,UPDATE,1,9", "1,9,10;2,2,20;3,3,30", "1"],
        ),
        (
            "cascade-child-after-row",
            vec![t("c", "AFTER UPDATE", "s.chi", "ROW", "recs")],
            CASCADE,
            "UPDATE 1",
            ["c,UPDATE,NULL,NULL", BASE_ROWS, "1"],
        ),
        (
            "when-true",
            vec!["CREATE TRIGGER a AFTER UPDATE ON s.t FOR EACH ROW WHEN (NEW.v > 1) EXECUTE FUNCTION rec()".into()],
            SET_FROM,
            "UPDATE 1",
            ["a,UPDATE,1,9", "1,9,10;2,2,20;3,3,30", "1"],
        ),
        (
            "when-false",
            vec!["CREATE TRIGGER a AFTER UPDATE ON s.t FOR EACH ROW WHEN (NEW.v > 100) EXECUTE FUNCTION rec()".into()],
            SET_FROM,
            "UPDATE 1",
            ["", "1,9,10;2,2,20;3,3,30", "1"],
        ),
        (
            "update-of-untouched-col",
            vec![OF_W.into()],
            SET_FROM,
            "UPDATE 1",
            ["", "1,9,10;2,2,20;3,3,30", "1"],
        ),
        (
            "update-of-from-col",
            vec![OF_W.into()],
            "UPDATE s.t AS x SET w = p.id FROM s.par AS p WHERE x.id = p.id",
            "UPDATE 1",
            ["a,UPDATE,1,1", "1,1,1;2,2,20;3,3,30", "1"],
        ),
        (
            "update-of-literal-col",
            vec![OF_W.into()],
            "UPDATE s.t AS x SET w = 7 FROM s.par AS p WHERE x.id = p.id",
            "UPDATE 1",
            ["a,UPDATE,1,1", "1,1,7;2,2,20;3,3,30", "1"],
        ),
        (
            "other-event-only",
            vec![t("a", "AFTER DELETE", "s.t", "ROW", "rec")],
            SET_FROM,
            "UPDATE 1",
            ["", "1,9,10;2,2,20;3,3,30", "1"],
        ),
    ];
    for (label, extra, stmt, want_stmt, want_probes) in cases {
        let got = assert_oracle(label, &strs(&extra), &[stmt], &PROBE_SET, "ROLLBACK");
        assert_eq!(
            got.stmts,
            vec![format!("{want_stmt} [InTransaction]")],
            "{label}"
        );
        assert_eq!(got.probes, want_probes, "{label}: probes");
        // ROLLBACK の後は確定済みの状態に戻る（監査行・更新とも残らない）。
        assert_eq!(got.after, ["", BASE_ROWS, "1"], "{label}: after rollback");
    }
}

/// 比較対象の世界でも拒否される形（結合形 UPDATE の文トリガ・`RETURNING` 付き・参照アクションの子表の文トリガ）は、
/// DDL の有無によらず同じ SQLSTATE・文言で拒否され、Tx は `Failed` になり、部分適用は残らない。
// intentional: docs/design/trigger-statement-truncate.md, docs/design/trigger-execution-model.md
#[test]
fn update_from_trigger_rejections_match_the_oracle() {
    let cases: Vec<(&str, Vec<String>, &str, &str)> = vec![
        (
            "stmt-after",
            vec![t("a", "AFTER UPDATE", "s.t", "STATEMENT", "recs")],
            SET_FROM,
            STMT_MSG,
        ),
        (
            "stmt-before-zero-rows",
            vec![t("a", "BEFORE UPDATE", "s.t", "STATEMENT", "recs")],
            ZERO,
            STMT_MSG,
        ),
        (
            "returning",
            vec![t("a", "AFTER UPDATE", "s.t", "ROW", "rec")],
            "UPDATE s.t AS x SET v = 9 FROM s.par AS p WHERE x.id = p.id RETURNING x.id",
            RETURNING_MSG,
        ),
        (
            "cascade-child-stmt",
            vec![t("c", "AFTER UPDATE", "s.chi", "STATEMENT", "recs")],
            CASCADE,
            CHILD_STMT_MSG,
        ),
    ];
    for (label, extra, stmt, want) in cases {
        let got = assert_oracle(label, &strs(&extra), &[stmt], &PROBE_SET, "ROLLBACK");
        assert_eq!(got.stmts, vec![want.to_string()], "{label}");
        assert!(got.probes.is_empty(), "{label}: Failed Tx has no probes");
        assert_eq!(
            got.after,
            ["", BASE_ROWS, "1"],
            "{label}: no partial application"
        );
    }
}

/// COMMIT・DDL の後の SAVEPOINT への `ROLLBACK TO`・途中で失敗する形（`23505`）の後の状態が比較対象の世界と一致する。
#[test]
fn update_from_triggers_rewind_on_commit_and_savepoints() {
    let extra = [t("a", "AFTER UPDATE", "s.t", "ROW", "rec")];
    let ex = strs(&extra);
    // COMMIT: 監査行・対象表の更新が確定する。
    let got = assert_oracle("commit", &ex, &[SET_FROM], &PROBE_SET, "COMMIT");
    assert_eq!(got.probes, ["a,UPDATE,1,9", "1,9,10;2,2,20;3,3,30", "1"]);
    assert_eq!(got.after, got.probes);
    // DDL の後の SAVEPOINT への ROLLBACK TO: 取り消した文の監査行と更新は消え、積み直せる。
    let got = assert_oracle(
        "rollback-to-after-ddl",
        &ex,
        &[
            "SAVEPOINT sp",
            SET_FROM,
            "ROLLBACK TO sp",
            "UPDATE s.t AS x SET v = 8 FROM s.par AS p WHERE x.id = p.id",
        ],
        &PROBE_SET,
        "COMMIT",
    );
    assert_eq!(got.probes, ["a,UPDATE,1,8", "1,8,10;2,2,20;3,3,30", "1"]);
    assert_eq!(got.after, got.probes);
    // 起点が途中で失敗する（主キー重複 23505）: 先に発火した効果も残らず、ROLLBACK TO で復帰する。
    let got = assert_oracle(
        "failure-mid-statement",
        &ex,
        &[
            "SAVEPOINT sp",
            "UPDATE s.t AS x SET id = 1 FROM s.par AS p WHERE x.id > p.id",
            "ROLLBACK TO sp",
        ],
        &PROBE_SET,
        "ROLLBACK",
    );
    assert!(got.stmts[1].starts_with("23505"), "{:?}", got.stmts);
    assert_eq!(got.probes, ["", BASE_ROWS, "1"]);
}

/// DDL の前の SAVEPOINT への `ROLLBACK TO`: DDL と発火の効果がともに消え、積み直すと再び発火する。
#[test]
fn rollback_to_before_ddl_discards_the_update_from_firing() {
    let extra = [t("a", "AFTER UPDATE", "s.t", "ROW", "rec")];
    with_world(
        "rb-before-ddl",
        Ddl::Never,
        &strs(&extra),
        |core, s, txn| {
            tx_ok(core, "alice", s, txn, "SAVEPOINT sp0");
            tx_ok(core, "alice", s, txn, PUBLIC_DDL[0]);
            tx_ok(core, "alice", s, txn, SET_FROM);
            assert_eq!(probe_in_tx(core, s, txn, PROBE_SET[0]), "a,UPDATE,1,9");
            tx_ok(core, "alice", s, txn, "ROLLBACK TO sp0");
            assert_eq!(probe_in_tx(core, s, txn, PROBE_SET[0]), "");
            assert_eq!(probe_in_tx(core, s, txn, PROBE_SET[1]), BASE_ROWS);
            // 積み直し。
            tx_ok(core, "alice", s, txn, PUBLIC_DDL[0]);
            tx_ok(core, "alice", s, txn, SET_FROM);
            assert_eq!(probe_in_tx(core, s, txn, PROBE_SET[0]), "a,UPDATE,1,9");
            tx_ok(core, "alice", s, txn, "ROLLBACK");
        },
    );
}

const CANCEL_CASES: [(&str, &str); 2] = [("own", SET_FROM), ("cascade", CASCADE)];
const CANCEL_EXTRA: [&str; 3] = [
    "CREATE FUNCTION recc() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO audit (tg, op, o, n) VALUES (TG_NAME, TG_OP, NULL, NULL); RETURN NEW; END $$",
    "CREATE TRIGGER a_rec AFTER UPDATE ON s.t FOR EACH ROW EXECUTE FUNCTION rec()",
    "CREATE TRIGGER c_chi AFTER UPDATE ON s.chi FOR EACH ROW EXECUTE FUNCTION recc()",
];

fn snap<'a>(
    core: &'a EngineCore,
    s: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
) -> Vec<String> {
    PROBE_SET
        .iter()
        .map(|q| probe_in_tx(core, s, txn, q))
        .collect()
}

/// 確認点の通過回数 N を 0 から全回数まで掃引する中断（`57014`）と、poll の N 回目のキャンセル: どの位置でも
/// 部分適用が無く、`ROLLBACK TO` で復帰でき、全回数ぶん通せば完了する。起点は自表のトリガと、CASCADE の子表のトリガ。
#[test]
fn update_from_trigger_cancellation_leaves_no_partial_effect() {
    for (label, stmt) in CANCEL_CASES {
        with_world(label, Ddl::InTx, &CANCEL_EXTRA, |core, s, txn| {
            tx_ok(core, "alice", s, txn, "SAVEPOINT sp");
            let base = snap(core, s, txn);
            let total = {
                let _g = install_fire_after_checks_counting_immediate(u32::MAX);
                let r = tx(core, "alice", s, txn, stmt);
                assert!(r.is_ok(), "{label}: calibration {}", brief(&r));
                checks_seen()
            };
            assert_ne!(snap(core, s, txn), base, "{label}: effect");
            tx_ok(core, "alice", s, txn, "ROLLBACK TO sp");
            for n in 0..total {
                let r = {
                    let _g = install_fire_after_checks_counting_immediate(n);
                    tx(core, "alice", s, txn, stmt)
                };
                assert_eq!(
                    r.as_ref().err().map(|e| e.wire_code()),
                    Some("57014"),
                    "{label}: n={n}: {}",
                    brief(&r)
                );
                assert_eq!(txn.status(), TransactionStatus::Failed, "{label}: n={n}");
                tx_ok(core, "alice", s, txn, "ROLLBACK TO sp");
                assert_eq!(snap(core, s, txn), base, "{label}: n={n}: partial");
            }
            let done = {
                let _g = install_fire_after_checks_counting_immediate(total);
                tx(core, "alice", s, txn, stmt)
            };
            assert!(done.is_ok(), "{label}: n={total}: {}", brief(&done));
            assert_ne!(snap(core, s, txn), base, "{label}: completes");
            tx_ok(core, "alice", s, txn, "ROLLBACK TO sp");
            // poll の N 回目のキャンセル。
            let polls = Rc::new(Cell::new(0u32));
            {
                let p = polls.clone();
                let _g = InterruptScope::install(Box::new(move || {
                    p.set(p.get() + 1);
                    None
                }));
                assert!(tx(core, "alice", s, txn, stmt).is_ok(), "{label}");
            }
            tx_ok(core, "alice", s, txn, "ROLLBACK TO sp");
            for fire_at in 1..=polls.get() {
                let seen = Rc::new(Cell::new(0u32));
                let k = seen.clone();
                let r = {
                    let _g = InterruptScope::install(Box::new(move || {
                        k.set(k.get() + 1);
                        (k.get() == fire_at).then_some(InterruptReason::UserCancel)
                    }));
                    tx(core, "alice", s, txn, stmt)
                };
                assert_eq!(
                    r.as_ref().err().map(|e| e.wire_code()),
                    Some("57014"),
                    "{label}: poll {fire_at}: {}",
                    brief(&r)
                );
                tx_ok(core, "alice", s, txn, "ROLLBACK TO sp");
                assert_eq!(snap(core, s, txn), base, "{label}: poll {fire_at}");
            }
            tx_ok(core, "alice", s, txn, "ROLLBACK");
        });
    }
}

/// alice の応答（件数・タグ・文言・監査行）は、bob・carol が同名の世界（SCHEMA・表・関数・トリガ・行）を持つか
/// どうかで変わらず、他テナントの確定済みの状態は alice の Tx の最中も変わらない。
#[test]
fn update_from_triggers_do_not_cross_tenants() {
    let extra = [
        t("a", "AFTER UPDATE", "s.t", "ROW", "rec"),
        t("c", "AFTER UPDATE", "s.chi", "ROW", "recs"),
    ];
    let observe = |others: bool| -> (Vec<String>, Vec<String>) {
        let (core, _g) = new_core(&format!("sql3979-tenants-{others}"));
        let tenants: &[&str] = if others {
            &["alice", "bob", "carol"]
        } else {
            &["alice"]
        };
        for tenant in tenants {
            let mut s = ddl_session_for(tenant);
            for q in SETUP
                .iter()
                .copied()
                .chain(extra.iter().map(String::as_str))
            {
                // 公開表 `audit` は全テナント共通の名前空間のため、最初のテナントだけが作る。
                if *tenant != "alice" && q.starts_with("CREATE TABLE audit") {
                    continue;
                }
                auto(&core, tenant, &mut s, q);
            }
        }
        let mut s = ddl_session_for("alice");
        let mut txn = core.new_session_transaction();
        let mut out = Vec::new();
        tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
        for q in PUBLIC_DDL {
            tx_ok(&core, "alice", &mut s, &mut txn, q);
        }
        // 他テナントだけにあるかもしれない表名（s.zz）は、誰も持たない世界と同じ文言で拒否される。
        for q in [
            SET_FROM,
            CASCADE,
            "UPDATE s.t AS x SET v = 1 FROM s.zz AS z WHERE x.id = z.id",
        ] {
            out.push(brief(&tx(&core, "alice", &mut s, &mut txn, q)));
            if txn.status() == TransactionStatus::Failed {
                tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
                txn = core.new_session_transaction();
                tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
            }
        }
        out.extend(snap(&core, &mut s, &mut txn));
        let mut others_view = Vec::new();
        if others {
            for tenant in ["bob", "carol"] {
                for q in PROBE_SET {
                    others_view.push(probe_auto(&core, tenant, q));
                }
            }
        }
        tx_ok(&core, "alice", &mut s, &mut txn, "COMMIT");
        (out, others_view)
    };
    let (alone, _) = observe(false);
    let (shared, others_view) = observe(true);
    assert_eq!(
        shared, alone,
        "alice's responses do not depend on other tenants"
    );
    // bob・carol の確定済みの状態は初期のまま（監査行なし・v は初期値）。
    assert_eq!(others_view.len(), 6);
    for chunk in others_view.chunks(3) {
        assert_eq!(chunk, ["", BASE_ROWS, "1"]);
    }
}
