//! DDL を積んだ明示 Tx の `DELETE ... USING` のトリガ発火の結合テスト（Issue #3980。SQL-53・SQL-80・TABLE-45 のポインタ。
//! 設計記録: `docs/design/explicit-transaction.md` の #3980 の実装記録）。
//!
//! 結合実行器は素の `DELETE` と同じトリガの計画・発火の部品を共有 write txn で通るため、`check_post_ddl_triggers` の
//! 事前拒否を外し、実行本体に任せる。オラクルは「同じ DDL を自動コミットで先に確定させた世界の Tx」で、簡易・拡張クエリとも
//! 結果・コマンドタグ・Tx の状態・Tx 内の観測・終端後の観測が一致し（`assert_oracle`）、絶対値も固定する。比較対象の世界でも
//! 拒否される形は、同じ SQLSTATE・文言で拒否されることだけを固定する。拡張クエリは Parse を DDL の前後の両方で行い、
//! Describe の列と Execute の結果・発火も比較対象と一致させる。

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;

use engine::core::{EngineCore, PreparedSql};
use engine::interrupt::{
    checks_seen, install_fire_after_checks_counting_immediate, InterruptReason, InterruptScope,
};
use engine::sql::mode::SessionState;
use engine::sql::transaction::{SessionTransaction, TransactionStatus};

use crate::sql3737_common::{
    assert_oracle, brief, probe_auto, probe_in_tx, with_world, Ddl, PROBE_SET,
};
use crate::sql3737_txn_update_delete_triggers::{
    auto, ctx, ddl_session_for, new_core, trigger, tx, tx_ok, PUBLIC_DDL, SETUP,
};

const DEL_USING: &str = "DELETE FROM s.t AS x USING s.par AS p WHERE x.id = p.id";
const ZERO: &str = "DELETE FROM s.t AS x USING s.par AS p WHERE x.id = p.id AND p.id = 99";
const CASCADE: &str = "DELETE FROM s.par AS p USING s.t AS x WHERE p.id = x.id";
const CASCADE_ZERO: &str = "DELETE FROM s.par AS p USING s.t AS x WHERE p.id = x.id AND x.id = 99";
const SKIP: &str = "CREATE FUNCTION skip() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO audit (tg, op, o, n) VALUES (TG_NAME, TG_OP, OLD.v, NULL); RETURN NULL; END $$";
const BASE_ROWS: &str = "1,1,10;2,2,20;3,3,30";
const AFTER_ROWS: &str = "2,2,20;3,3,30";
/// 子表の追加（SET NULL・SET DEFAULT・NO ACTION）。親 `s.par` は id 1 と 2（SET DEFAULT の既定値の行先）を持つ。
const CHILDREN: [&str; 7] = [
    "INSERT INTO s.par (id) VALUES (2) USING OPERATION_ID 'sd-p2'",
    "CREATE TABLE s.cn (id BIGINT PRIMARY KEY, pid BIGINT REFERENCES s.par ON DELETE SET NULL)",
    "CREATE TABLE s.cd (id BIGINT PRIMARY KEY, pid BIGINT DEFAULT 2 REFERENCES s.par ON DELETE SET DEFAULT)",
    "CREATE TABLE s.cx (id BIGINT PRIMARY KEY, pid BIGINT REFERENCES s.par)",
    "INSERT INTO s.cn (id, pid) VALUES (1, 1) USING OPERATION_ID 'sd-cn1'",
    "INSERT INTO s.cd (id, pid) VALUES (1, 1) USING OPERATION_ID 'sd-cd1'",
    "INSERT INTO s.cx (id, pid) VALUES (1, 2) USING OPERATION_ID 'sd-cx1'",
];
/// 比較対象の世界でも拒否される形の文言（絶対値）。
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
fn delete_using_trigger_firing_matches_the_committed_ddl_oracle() {
    let cases: Vec<FiringCase> = vec![
        (
            "after-row",
            vec![t("a", "AFTER DELETE", "s.t", "ROW", "rec")],
            DEL_USING,
            "DELETE 1",
            ["a,DELETE,1,NULL", AFTER_ROWS, "1"],
        ),
        (
            "before-row",
            vec![t("a", "BEFORE DELETE", "s.t", "ROW", "rec")],
            DEL_USING,
            "DELETE 1",
            ["a,DELETE,1,NULL", AFTER_ROWS, "1"],
        ),
        (
            "before-row-return-null",
            vec![SKIP.into(), t("a", "BEFORE DELETE", "s.t", "ROW", "skip")],
            DEL_USING,
            "DELETE 0",
            ["a,DELETE,1,NULL", BASE_ROWS, "1"],
        ),
        (
            "zero-rows",
            vec![t("a", "AFTER DELETE", "s.t", "ROW", "rec")],
            ZERO,
            "DELETE 0",
            ["", BASE_ROWS, "1"],
        ),
        (
            "multi-match",
            vec![t("a", "AFTER DELETE", "s.t", "ROW", "rec")],
            "DELETE FROM s.t AS x USING s.t AS y WHERE x.id = y.id",
            "DELETE 3",
            ["a,DELETE,1,NULL;a,DELETE,2,NULL;a,DELETE,3,NULL", "", "1"],
        ),
        (
            "two-triggers-name-order",
            vec![
                t("z", "AFTER DELETE", "s.t", "ROW", "rec"),
                t("a", "BEFORE DELETE", "s.t", "ROW", "rec"),
            ],
            DEL_USING,
            "DELETE 1",
            ["a,DELETE,1,NULL;z,DELETE,1,NULL", AFTER_ROWS, "1"],
        ),
        (
            "stmt-after",
            vec![t("a", "AFTER DELETE", "s.t", "STATEMENT", "recs")],
            DEL_USING,
            "DELETE 1",
            ["a,DELETE,NULL,NULL", AFTER_ROWS, "1"],
        ),
        (
            "stmt-before-zero-rows",
            vec![t("a", "BEFORE DELETE", "s.t", "STATEMENT", "recs")],
            ZERO,
            "DELETE 0",
            ["a,DELETE,NULL,NULL", BASE_ROWS, "1"],
        ),
        (
            "cascade-child-after-row",
            vec![t("c", "AFTER DELETE", "s.chi", "ROW", "recs")],
            CASCADE,
            "DELETE 1",
            ["c,DELETE,NULL,NULL", BASE_ROWS, ""],
        ),
        (
            "cascade-zero-rows",
            vec![t("c", "AFTER DELETE", "s.chi", "ROW", "recs")],
            CASCADE_ZERO,
            "DELETE 0",
            ["", BASE_ROWS, "1"],
        ),
        (
            "when-true",
            vec!["CREATE TRIGGER a AFTER DELETE ON s.t FOR EACH ROW WHEN (OLD.v > 0) EXECUTE FUNCTION rec()".into()],
            DEL_USING,
            "DELETE 1",
            ["a,DELETE,1,NULL", AFTER_ROWS, "1"],
        ),
        (
            "when-false",
            vec!["CREATE TRIGGER a AFTER DELETE ON s.t FOR EACH ROW WHEN (OLD.v > 100) EXECUTE FUNCTION rec()".into()],
            DEL_USING,
            "DELETE 1",
            ["", AFTER_ROWS, "1"],
        ),
        (
            "other-event-only",
            vec![t("a", "AFTER UPDATE", "s.t", "ROW", "rec")],
            DEL_USING,
            "DELETE 1",
            ["", AFTER_ROWS, "1"],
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
        // ROLLBACK の後は確定済みの状態に戻る（監査行・削除とも残らない）。
        assert_eq!(got.after, ["", BASE_ROWS, "1"], "{label}: after rollback");
    }
}

const CHILD_PROBES: [&str; 4] = [
    "SELECT tg, op, o, n FROM audit ORDER BY o, n, tg, op",
    "SELECT id, pid FROM s.cn ORDER BY id",
    "SELECT id, pid FROM s.cd ORDER BY id",
    "SELECT id, pid FROM s.cx ORDER BY id",
];

/// 参照アクション（SET NULL・SET DEFAULT・NO ACTION）で波及する子表のトリガの発火も比較対象の世界と一致する。
#[test]
fn delete_using_referential_action_children_match_the_oracle() {
    let cases: Vec<(&str, &str, &str, [&str; 4])> = vec![
        (
            "set-null-child-update-trigger",
            "CREATE TRIGGER c AFTER UPDATE ON s.cn FOR EACH ROW EXECUTE FUNCTION recs()",
            "DELETE FROM s.par AS p USING s.t AS x WHERE p.id = x.id AND x.id = 1",
            ["c,UPDATE,NULL,NULL", "1,NULL", "1,2", "1,2"],
        ),
        (
            "set-default-child-update-trigger",
            "CREATE TRIGGER c AFTER UPDATE ON s.cd FOR EACH ROW EXECUTE FUNCTION recs()",
            "DELETE FROM s.par AS p USING s.t AS x WHERE p.id = x.id AND x.id = 1",
            ["c,UPDATE,NULL,NULL", "1,NULL", "1,2", "1,2"],
        ),
        (
            "set-null-child-delete-trigger-does-not-fire",
            "CREATE TRIGGER c AFTER DELETE ON s.cn FOR EACH ROW EXECUTE FUNCTION recs()",
            "DELETE FROM s.par AS p USING s.t AS x WHERE p.id = x.id AND x.id = 1",
            ["", "1,NULL", "1,2", "1,2"],
        ),
        (
            "no-action-child-without-reference",
            "CREATE TRIGGER c AFTER DELETE ON s.cx FOR EACH ROW EXECUTE FUNCTION recs()",
            "DELETE FROM s.par AS p USING s.t AS x WHERE p.id = x.id AND x.id = 99",
            ["", "1,1", "1,1", "1,2"],
        ),
    ];
    for (label, trg, stmt, want) in cases {
        let mut extra: Vec<&str> = CHILDREN.to_vec();
        extra.push(trg);
        let got = assert_oracle(label, &extra, &[stmt], &CHILD_PROBES, "ROLLBACK");
        assert_eq!(
            got.stmts,
            [format!(
                "DELETE {} [InTransaction]",
                u8::from(!label.starts_with("no-action"))
            )],
            "{label}: {:?}",
            got.stmts
        );
        assert_eq!(got.probes, want, "{label}: probes");
        assert_eq!(
            got.after,
            ["", "1,1", "1,1", "1,2"],
            "{label}: after rollback"
        );
    }
}

/// NO ACTION の子表が参照中の親を消す形（`23503`）は、比較対象の世界と同じ SQLSTATE・文言で拒否され、部分適用が残らない。
#[test]
fn delete_using_no_action_violation_matches_the_oracle() {
    let mut extra: Vec<&str> = CHILDREN.to_vec();
    extra.push("CREATE TRIGGER c AFTER UPDATE ON s.cn FOR EACH ROW EXECUTE FUNCTION recs()");
    let got = assert_oracle(
        "no-action-violation",
        &extra,
        &["DELETE FROM s.par AS p USING s.t AS x WHERE p.id = x.id AND x.id = 2"],
        &CHILD_PROBES,
        "ROLLBACK",
    );
    assert_eq!(
        got.stmts,
        ["23503: foreign key constraint violation [Failed]"]
    );
    assert_eq!(got.after, ["", "1,1", "1,1", "1,2"]);
}

/// 比較対象の世界でも拒否される形（`RETURNING` 付き・参照アクションの子表の文トリガ）は、DDL の有無によらず
/// 同じ SQLSTATE・文言で拒否され、Tx は `Failed` になり、部分適用は残らない。
// intentional: docs/design/trigger-statement-truncate.md, docs/design/trigger-execution-model.md
#[test]
fn delete_using_trigger_rejections_match_the_oracle() {
    let cases: Vec<(&str, Vec<String>, &str, &str)> = vec![
        (
            "returning",
            vec![t("a", "AFTER DELETE", "s.t", "ROW", "rec")],
            "DELETE FROM s.t AS x USING s.par AS p WHERE x.id = p.id RETURNING x.id",
            RETURNING_MSG,
        ),
        (
            "cascade-child-stmt",
            vec![t("c", "AFTER DELETE", "s.chi", "STATEMENT", "recs")],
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

/// 拡張クエリ: Parse を DDL の前・後の両方で行い、Describe(S)・Bind・Describe(P)・Execute の順に流した結果
/// （Describe の列・Execute の結果・監査行・削除後の行）を観測する。
fn ext_observe(parse_before_ddl: bool, ddl_in_tx: bool, extra: &[&str], sql: &str) -> Vec<String> {
    let label = format!("sql3980-ext-{parse_before_ddl}-{ddl_in_tx}");
    let (core, _g) = new_core(&label);
    let mut s = ddl_session_for("alice");
    for q in SETUP.iter().chain(extra.iter()) {
        auto(&core, "alice", &mut s, q);
    }
    if !ddl_in_tx {
        for q in PUBLIC_DDL {
            auto(&core, "alice", &mut s, q);
        }
    }
    let mut txn = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    let parse = |core: &EngineCore, s: &SessionState, txn: &SessionTransaction<'_>| {
        core.parse_sql_prepared_with_declared_in_txn(s, txn, sql, &[])
            .map(Arc::new)
    };
    let mut prepared: Option<Arc<PreparedSql>> = None;
    if parse_before_ddl {
        prepared = Some(parse(&core, &s, &txn).expect("parse before ddl"));
    }
    if ddl_in_tx {
        for q in PUBLIC_DDL {
            tx_ok(&core, "alice", &mut s, &mut txn, q);
        }
    }
    let prepared = prepared.unwrap_or_else(|| parse(&core, &s, &txn).expect("parse"));
    let mut out = vec![format!(
        "describe-s: {:?}",
        core.describe_prepared_in_txn(&s, &txn, &prepared)
    )];
    let refreshed = core
        .refresh_prepared_in_txn(&s, &txn, &prepared)
        .expect("refresh");
    let parsed = core
        .bind_refreshed_in_txn(&s, &txn, &refreshed, &[])
        .expect("bind");
    out.push(format!(
        "describe-p: {:?}",
        core.describe_parsed_in_txn(&s, &txn, &parsed)
    ));
    let r = core.execute_prepared_in_txn(&ctx("alice"), &mut s, &mut txn, &refreshed, &parsed);
    out.push(brief(&r));
    if txn.status() != TransactionStatus::Failed {
        for q in PROBE_SET {
            out.push(probe_in_tx(&core, &mut s, &mut txn, q));
        }
    }
    tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
    for q in PROBE_SET {
        out.push(probe_auto(&core, "alice", q));
    }
    out
}

/// 拡張クエリは、Parse が DDL の前でも後でも、DDL を確定させた世界と Describe の列・Execute の結果・発火が一致する。
/// `RETURNING` 付きの形だけは比較対象の世界でも拒否される（DDL の有無によらない既存の拒否）。
// intentional: docs/design/trigger-execution-model.md
#[test]
fn extended_delete_using_triggers_match_the_oracle_parse_before_and_after_ddl() {
    let rec = t("a", "AFTER DELETE", "s.t", "ROW", "rec");
    let stmt_trg = t("a", "BEFORE DELETE", "s.t", "STATEMENT", "recs");
    let child = t("c", "AFTER DELETE", "s.chi", "ROW", "recs");
    let returning = "DELETE FROM s.t AS x USING s.par AS p WHERE x.id = p.id RETURNING x.id";
    let cases: Vec<(&str, &str, &str)> = vec![
        ("own-row", rec.as_str(), DEL_USING),
        ("own-stmt-zero", stmt_trg.as_str(), ZERO),
        ("cascade-child", child.as_str(), CASCADE),
        ("returning", rec.as_str(), returning),
    ];
    for (label, trg, sql) in cases {
        let want = ext_observe(false, false, &[trg], sql);
        for before in [false, true] {
            let got = ext_observe(before, true, &[trg], sql);
            assert_eq!(got, want, "{label}: parse_before_ddl={before}");
        }
        // 絶対値: `RETURNING` 付きだけが比較対象でも拒否される。
        assert_eq!(
            want[2].starts_with("0A000"),
            label == "returning",
            "{label}: {}",
            want[2]
        );
        if label == "own-row" {
            assert_eq!(want[2], "DELETE 1");
            assert_eq!(want[3..6], ["a,DELETE,1,NULL", AFTER_ROWS, "1"]);
            assert_eq!(want[6..], ["", BASE_ROWS, "1"]);
        }
    }
}

/// COMMIT・DDL の後の SAVEPOINT への `ROLLBACK TO`・途中で失敗する形（`22012`）の後の状態が比較対象の世界と一致する。
#[test]
fn delete_using_triggers_rewind_on_commit_and_savepoints() {
    let extra = [t("a", "AFTER DELETE", "s.t", "ROW", "rec")];
    let ex = strs(&extra);
    // COMMIT: 監査行・削除が確定する。
    let got = assert_oracle("commit", &ex, &[DEL_USING], &PROBE_SET, "COMMIT");
    assert_eq!(got.probes, ["a,DELETE,1,NULL", AFTER_ROWS, "1"]);
    assert_eq!(got.after, got.probes);
    // DDL の後の SAVEPOINT への ROLLBACK TO: 取り消した文の監査行と削除は消え、積み直せる。
    let got = assert_oracle(
        "rollback-to-after-ddl",
        &ex,
        &[
            "SAVEPOINT sp",
            DEL_USING,
            "ROLLBACK TO sp",
            "DELETE FROM s.t AS x USING s.par AS p WHERE x.id = p.id AND x.v = 1",
        ],
        &PROBE_SET,
        "COMMIT",
    );
    assert_eq!(got.probes, ["a,DELETE,1,NULL", AFTER_ROWS, "1"]);
    assert_eq!(got.after, got.probes);
    // 本体が途中で失敗する（AFTER ROW の本体が 0 除算 22012）: 先に発火した効果も残らず、ROLLBACK TO で復帰する。
    let got = assert_oracle(
        "failure-mid-statement",
        &[
            "CREATE FUNCTION boom() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO audit (tg, op, o, n) VALUES (TG_NAME, TG_OP, 1 / 0, NULL); RETURN OLD; END $$",
            "CREATE TRIGGER a AFTER DELETE ON s.t FOR EACH ROW EXECUTE FUNCTION boom()",
        ],
        &[
            "SAVEPOINT sp",
            "DELETE FROM s.t AS x USING s.par AS p WHERE x.id = p.id",
            "ROLLBACK TO sp",
        ],
        &PROBE_SET,
        "ROLLBACK",
    );
    assert!(got.stmts[1].starts_with("22012"), "{:?}", got.stmts);
    assert_eq!(got.probes, ["", BASE_ROWS, "1"]);
}

/// DDL の前の SAVEPOINT への `ROLLBACK TO`: DDL と発火の効果がともに消え、積み直すと再び発火する。
#[test]
fn rollback_to_before_ddl_discards_the_delete_using_firing() {
    let extra = [t("a", "AFTER DELETE", "s.t", "ROW", "rec")];
    with_world(
        "rb-before-ddl",
        Ddl::Never,
        &strs(&extra),
        |core, s, txn| {
            tx_ok(core, "alice", s, txn, "SAVEPOINT sp0");
            tx_ok(core, "alice", s, txn, PUBLIC_DDL[0]);
            tx_ok(core, "alice", s, txn, DEL_USING);
            assert_eq!(probe_in_tx(core, s, txn, PROBE_SET[0]), "a,DELETE,1,NULL");
            tx_ok(core, "alice", s, txn, "ROLLBACK TO sp0");
            assert_eq!(probe_in_tx(core, s, txn, PROBE_SET[0]), "");
            assert_eq!(probe_in_tx(core, s, txn, PROBE_SET[1]), BASE_ROWS);
            // 積み直し。
            tx_ok(core, "alice", s, txn, PUBLIC_DDL[0]);
            tx_ok(core, "alice", s, txn, DEL_USING);
            assert_eq!(probe_in_tx(core, s, txn, PROBE_SET[0]), "a,DELETE,1,NULL");
            tx_ok(core, "alice", s, txn, "ROLLBACK");
        },
    );
}

const CANCEL_CASES: [(&str, &str); 2] = [("own", DEL_USING), ("cascade-and-set-null", CASCADE)];
const CANCEL_EXTRA: [&str; 7] = [
    "CREATE FUNCTION recc() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO audit (tg, op, o, n) VALUES (TG_NAME, TG_OP, NULL, NULL); RETURN OLD; END $$",
    "CREATE TRIGGER a_rec AFTER DELETE ON s.t FOR EACH ROW EXECUTE FUNCTION rec()",
    "CREATE TRIGGER c_chi AFTER DELETE ON s.chi FOR EACH ROW EXECUTE FUNCTION recc()",
    "CREATE TABLE s.cn (id BIGINT PRIMARY KEY, pid BIGINT REFERENCES s.par ON DELETE SET NULL)",
    "INSERT INTO s.cn (id, pid) VALUES (1, 1) USING OPERATION_ID 'sd-cn1'",
    "CREATE FUNCTION recu() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO audit (tg, op, o, n) VALUES (TG_NAME, TG_OP, 1, 1); RETURN NEW; END $$",
    "CREATE TRIGGER n_cn AFTER UPDATE ON s.cn FOR EACH ROW EXECUTE FUNCTION recu()",
];

fn snap<'a>(
    core: &'a EngineCore,
    s: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
) -> Vec<String> {
    PROBE_SET
        .iter()
        .chain(["SELECT id, pid FROM s.cn ORDER BY id"].iter())
        .map(|q| probe_in_tx(core, s, txn, q))
        .collect()
}

/// 確認点の通過回数 N を 0 から全回数まで掃引する中断（`57014`）と、poll の N 回目のキャンセル: どの位置でも
/// 部分適用が無く、`ROLLBACK TO` で復帰でき、全回数ぶん通せば完了する。起点は自表の行トリガと、親の削除が同時に
/// 波及する CASCADE の子表の行トリガ・SET NULL の子表の UPDATE 行トリガ。
#[test]
fn delete_using_trigger_cancellation_leaves_no_partial_effect() {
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

fn snap_plain<'a>(
    core: &'a EngineCore,
    s: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
) -> Vec<String> {
    PROBE_SET
        .iter()
        .map(|q| probe_in_tx(core, s, txn, q))
        .collect()
}

/// alice の応答（件数・タグ・文言・監査行）は、bob・carol が同名の世界（SCHEMA・表・関数・トリガ・行）を持つか
/// どうかで変わらず、他テナントの確定済みの状態は alice の Tx の最中も変わらない。
#[test]
fn delete_using_triggers_do_not_cross_tenants() {
    let extra = [
        t("a", "AFTER DELETE", "s.t", "ROW", "rec"),
        t("c", "AFTER DELETE", "s.chi", "ROW", "recs"),
    ];
    let observe = |others: bool| -> (Vec<String>, Vec<String>) {
        let (core, _g) = new_core(&format!("sql3980-tenants-{others}"));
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
            DEL_USING,
            CASCADE,
            "DELETE FROM s.t AS x USING s.zz AS z WHERE x.id = z.id",
        ] {
            out.push(brief(&tx(&core, "alice", &mut s, &mut txn, q)));
            if txn.status() == TransactionStatus::Failed {
                tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
                txn = core.new_session_transaction();
                tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
            }
        }
        out.extend(snap_plain(&core, &mut s, &mut txn));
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
    // bob・carol の確定済みの状態は初期のまま（監査行なし・行は初期値）。
    assert_eq!(others_view.len(), 6);
    for chunk in others_view.chunks(3) {
        assert_eq!(chunk, ["", BASE_ROWS, "1"]);
    }
}
