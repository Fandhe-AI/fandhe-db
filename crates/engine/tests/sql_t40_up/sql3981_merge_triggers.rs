//! DDL を積んだ明示 Tx の `MERGE` のトリガ発火の結合テスト（Issue #3981。SQL-79・SQL-80・TABLE-45 のポインタ。
//! 設計記録: `docs/design/explicit-transaction.md` の #3981 の実装記録）。
//!
//! `MERGE` の束縛・文トリガの計画・行トリガの計画と発火は共有 write txn を読むため、`check_post_ddl_triggers` の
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

/// MERGE の元（id 1 は対象と一致、id 4 は対象に無い。対象の id 2・3 は元に無い）。
const SRC: [&str; 3] = [
    "CREATE TABLE s.src (id BIGINT PRIMARY KEY, v INTEGER)",
    "INSERT INTO s.src (id, v) VALUES (1, 100) USING OPERATION_ID 'm-s1'",
    "INSERT INTO s.src (id, v) VALUES (4, 400) USING OPERATION_ID 'm-s4'",
];
/// INSERT・UPDATE・DELETE のどれでも 1 行を記録する行トリガ関数（INSERT は OLD を持たない）。
const RECM: &str = "CREATE FUNCTION recm() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN IF TG_OP = 'DELETE' THEN INSERT INTO audit (tg, op, o, n) VALUES (TG_NAME, TG_OP, OLD.v, NULL); RETURN OLD; ELSE IF TG_OP = 'UPDATE' THEN INSERT INTO audit (tg, op, o, n) VALUES (TG_NAME, TG_OP, OLD.v, NEW.v); RETURN NEW; ELSE INSERT INTO audit (tg, op, o, n) VALUES (TG_NAME, TG_OP, NULL, NEW.v); RETURN NEW; END IF; END IF; END $$";
const SKIP: &str = "CREATE FUNCTION skip() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO audit (tg, op, o, n) VALUES (TG_NAME, TG_OP, OLD.v, NULL); RETURN NULL; END $$";

const ON0: &str = "MERGE INTO s.t AS x USING s.src AS q ON x.id = q.id AND q.id = 99";
const UPD: &str =
    "MERGE INTO s.t AS x USING s.src AS q ON x.id = q.id WHEN MATCHED THEN UPDATE SET v = q.v";
const DEL: &str = "MERGE INTO s.t AS x USING s.src AS q ON x.id = q.id WHEN MATCHED THEN DELETE";
const INS: &str = "MERGE INTO s.t AS x USING s.src AS q ON x.id = q.id WHEN NOT MATCHED THEN INSERT (id, v, w) VALUES (q.id, q.v, 0)";
const NOTHING: &str =
    "MERGE INTO s.t AS x USING s.src AS q ON x.id = q.id WHEN MATCHED THEN DO NOTHING";
const MULTI: &str = "MERGE INTO s.t AS x USING s.src AS q ON x.id = q.id WHEN MATCHED AND q.v > 1000 THEN DELETE WHEN MATCHED THEN UPDATE SET v = q.v WHEN NOT MATCHED THEN INSERT (id, v, w) VALUES (q.id, q.v, 0)";
const CASCADE: &str =
    "MERGE INTO s.par AS p USING s.t AS x ON p.id = x.id WHEN MATCHED THEN DELETE";
const CASCADE_ZERO: &str =
    "MERGE INTO s.par AS p USING s.t AS x ON p.id = x.id AND x.id = 99 WHEN MATCHED THEN DELETE";
const BASE_ROWS: &str = "1,1,10;2,2,20;3,3,30";
const RETURNING_MSG: &str = "0A000: feature not supported: MERGE with RETURNING on a table with triggers is not supported [Failed]";
const CHILD_STMT_MSG: &str = "0A000: feature not supported: statement-level triggers on tables affected by referential actions are not supported [Failed]";

fn t(name: &str, when: &str, target: &str, level: &str, func: &str) -> String {
    trigger(name, when, target, level, func)
}

/// `MERGE` の結果の簡約表示（`<WHEN 句の種類> <件数>` の件数だけを使う）。
fn merge_tag(label: &str) -> String {
    let n = label.rsplit(' ').next().unwrap_or("0");
    format!("Merge(MergeOutcome {{ rows_affected: {n} }})")
}

fn strs(v: &[String]) -> Vec<&str> {
    v.iter().map(String::as_str).collect()
}

/// 追加の世界の先頭へ元の表と関数を足す。
fn world(extra: &[String]) -> Vec<String> {
    let mut w: Vec<String> = SRC.iter().map(|s| s.to_string()).collect();
    w.push(RECM.into());
    w.push(SKIP.into());
    w.extend(extra.iter().cloned());
    w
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
fn merge_trigger_firing_matches_the_committed_ddl_oracle() {
    let cases: Vec<FiringCase> = vec![
        (
            "update-after-row",
            vec![t("a", "AFTER UPDATE", "s.t", "ROW", "recm")],
            UPD,
            "UPDATE 1",
            ["a,UPDATE,1,100", "1,100,10;2,2,20;3,3,30", "1"],
        ),
        (
            "update-before-row",
            vec![t("a", "BEFORE UPDATE", "s.t", "ROW", "recm")],
            UPD,
            "UPDATE 1",
            ["a,UPDATE,1,100", "1,100,10;2,2,20;3,3,30", "1"],
        ),
        (
            "delete-after-row",
            vec![t("a", "AFTER DELETE", "s.t", "ROW", "recm")],
            DEL,
            "DELETE 1",
            ["a,DELETE,1,NULL", "2,2,20;3,3,30", "1"],
        ),
        (
            "insert-after-row",
            vec![t("a", "AFTER INSERT", "s.t", "ROW", "recm")],
            INS,
            "INSERT 1",
            ["a,INSERT,NULL,400", "1,1,10;2,2,20;3,3,30;4,400,0", "1"],
        ),
        (
            "insert-before-row",
            vec![t("a", "BEFORE INSERT", "s.t", "ROW", "recm")],
            INS,
            "INSERT 1",
            ["a,INSERT,NULL,400", "1,1,10;2,2,20;3,3,30;4,400,0", "1"],
        ),
        (
            "before-row-return-null",
            vec![t("a", "BEFORE DELETE", "s.t", "ROW", "skip")],
            DEL,
            "DELETE 0",
            ["a,DELETE,1,NULL", "1,1,10;2,2,20;3,3,30", "1"],
        ),
        (
            "do-nothing-fires-nothing",
            vec![t("a", "AFTER UPDATE", "s.t", "ROW", "recm"), t("b", "AFTER DELETE", "s.t", "STATEMENT", "recs")],
            NOTHING,
            "UPDATE 0",
            ["", "1,1,10;2,2,20;3,3,30", "1"],
        ),
        (
            "zero-rows-stmt-update",
            vec![t("a", "BEFORE UPDATE", "s.t", "STATEMENT", "recs")],
            "MERGE INTO s.t AS x USING s.src AS q ON x.id = q.id AND q.id = 99 WHEN MATCHED THEN UPDATE SET v = 0",
            "UPDATE 0",
            ["a,UPDATE,NULL,NULL", "1,1,10;2,2,20;3,3,30", "1"],
        ),
        (
            "stmt-after-delete",
            vec![t("a", "AFTER DELETE", "s.t", "STATEMENT", "recs")],
            DEL,
            "DELETE 1",
            ["a,DELETE,NULL,NULL", "2,2,20;3,3,30", "1"],
        ),
        (
            "multi-all-row-triggers",
            vec![t("i", "AFTER INSERT", "s.t", "ROW", "recm"), t("u", "AFTER UPDATE", "s.t", "ROW", "recm"), t("d", "AFTER DELETE", "s.t", "ROW", "recm")],
            MULTI,
            "UPDATE 2",
            ["u,UPDATE,1,100;i,INSERT,NULL,400", "1,100,10;2,2,20;3,3,30;4,400,0", "1"],
        ),
        (
            "two-triggers-name-order",
            vec![t("z", "AFTER UPDATE", "s.t", "ROW", "recm"), t("a", "BEFORE UPDATE", "s.t", "ROW", "recm")],
            UPD,
            "UPDATE 1",
            ["a,UPDATE,1,100;z,UPDATE,1,100", "1,100,10;2,2,20;3,3,30", "1"],
        ),
        (
            "when-true",
            vec!["CREATE TRIGGER a AFTER UPDATE ON s.t FOR EACH ROW WHEN (OLD.v > 0) EXECUTE FUNCTION recm()".into()],
            UPD,
            "UPDATE 1",
            ["a,UPDATE,1,100", "1,100,10;2,2,20;3,3,30", "1"],
        ),
        (
            "when-false",
            vec!["CREATE TRIGGER a AFTER UPDATE ON s.t FOR EACH ROW WHEN (OLD.v > 100) EXECUTE FUNCTION recm()".into()],
            UPD,
            "UPDATE 1",
            ["", "1,100,10;2,2,20;3,3,30", "1"],
        ),
        (
            "update-of-matching-column",
            vec!["CREATE TRIGGER a AFTER UPDATE OF v ON s.t FOR EACH ROW EXECUTE FUNCTION recm()".into()],
            UPD,
            "UPDATE 1",
            ["a,UPDATE,1,100", "1,100,10;2,2,20;3,3,30", "1"],
        ),
        (
            "update-of-other-column",
            vec!["CREATE TRIGGER a AFTER UPDATE OF w ON s.t FOR EACH ROW EXECUTE FUNCTION recm()".into()],
            UPD,
            "UPDATE 1",
            ["", "1,100,10;2,2,20;3,3,30", "1"],
        ),
        (
            "other-event-only",
            vec![t("a", "AFTER INSERT", "s.t", "ROW", "recm")],
            UPD,
            "UPDATE 1",
            ["", "1,100,10;2,2,20;3,3,30", "1"],
        ),
        (
            "cascade-child-delete-row",
            vec![t("c", "AFTER DELETE", "s.chi", "ROW", "recs")],
            CASCADE,
            "DELETE 1",
            ["c,DELETE,NULL,NULL", "1,1,10;2,2,20;3,3,30", ""],
        ),
        (
            "cascade-zero-rows",
            vec![t("c", "AFTER DELETE", "s.chi", "ROW", "recs")],
            CASCADE_ZERO,
            "DELETE 0",
            ["", "1,1,10;2,2,20;3,3,30", "1"],
        ),
        (
            "update-and-delete-clauses-child-delete",
            vec![t("c", "AFTER DELETE", "s.chi", "ROW", "recs")],
            "MERGE INTO s.par AS p USING s.t AS x ON p.id = x.id WHEN MATCHED AND x.id > 1000 THEN UPDATE SET id = 7 WHEN MATCHED THEN DELETE",
            "DELETE 1",
            ["c,DELETE,NULL,NULL", "1,1,10;2,2,20;3,3,30", ""],
        ),
        (
            "update-key-child-update-cascade",
            vec![t("c", "AFTER UPDATE", "s.chi", "ROW", "recs")],
            "MERGE INTO s.par AS p USING s.t AS x ON p.id = x.id WHEN MATCHED THEN UPDATE SET id = 7",
            "UPDATE 1",
            ["c,UPDATE,NULL,NULL", "1,1,10;2,2,20;3,3,30", "1"],
        ),
    ];
    for (label, extra, stmt, want_stmt, want_probes) in cases {
        let w = world(&extra);
        let got = assert_oracle(label, &strs(&w), &[stmt], &PROBE_SET, "ROLLBACK");
        assert_eq!(
            got.stmts,
            vec![format!("{} [InTransaction]", merge_tag(want_stmt))],
            "{label}"
        );
        assert_eq!(got.probes, want_probes, "{label}: probes");
        // ROLLBACK の後は確定済みの状態に戻る（監査行・変更とも残らない）。
        assert_eq!(got.after, ["", BASE_ROWS, "1"], "{label}: after rollback");
    }
}

const CHILDREN: [&str; 7] = [
    "INSERT INTO s.par (id) VALUES (2) USING OPERATION_ID 'sd-p2'",
    "CREATE TABLE s.cn (id BIGINT PRIMARY KEY, pid BIGINT REFERENCES s.par ON DELETE SET NULL)",
    "CREATE TABLE s.cd (id BIGINT PRIMARY KEY, pid BIGINT DEFAULT 2 REFERENCES s.par ON DELETE SET DEFAULT)",
    "CREATE TABLE s.cx (id BIGINT PRIMARY KEY, pid BIGINT REFERENCES s.par)",
    "INSERT INTO s.cn (id, pid) VALUES (1, 1) USING OPERATION_ID 'sd-cn1'",
    "INSERT INTO s.cd (id, pid) VALUES (1, 1) USING OPERATION_ID 'sd-cd1'",
    "INSERT INTO s.cx (id, pid) VALUES (1, 2) USING OPERATION_ID 'sd-cx1'",
];
const CHILD_PROBES: [&str; 4] = [
    "SELECT tg, op, o, n FROM audit ORDER BY o, n, tg, op",
    "SELECT id, pid FROM s.cn ORDER BY id",
    "SELECT id, pid FROM s.cd ORDER BY id",
    "SELECT id, pid FROM s.cx ORDER BY id",
];
const DEL_P1: &str =
    "MERGE INTO s.par AS p USING s.t AS x ON p.id = x.id AND x.id = 1 WHEN MATCHED THEN DELETE";

/// 参照アクション（SET NULL・SET DEFAULT・NO ACTION）で波及する子表のトリガの発火も比較対象の世界と一致する。
#[test]
fn merge_referential_action_children_match_the_oracle() {
    let cases: Vec<(&str, &str, &str, [&str; 4])> = vec![
        (
            "set-null-child-update-trigger",
            "CREATE TRIGGER c AFTER UPDATE ON s.cn FOR EACH ROW EXECUTE FUNCTION recs()",
            DEL_P1,
            ["c,UPDATE,NULL,NULL", "1,NULL", "1,2", "1,2"],
        ),
        (
            "set-default-child-update-trigger",
            "CREATE TRIGGER c AFTER UPDATE ON s.cd FOR EACH ROW EXECUTE FUNCTION recs()",
            DEL_P1,
            ["c,UPDATE,NULL,NULL", "1,NULL", "1,2", "1,2"],
        ),
        (
            "set-null-child-delete-trigger-does-not-fire",
            "CREATE TRIGGER c AFTER DELETE ON s.cn FOR EACH ROW EXECUTE FUNCTION recs()",
            DEL_P1,
            ["", "1,NULL", "1,2", "1,2"],
        ),
        (
            "no-action-child-without-reference",
            "CREATE TRIGGER c AFTER DELETE ON s.cx FOR EACH ROW EXECUTE FUNCTION recs()",
            "MERGE INTO s.par AS p USING s.t AS x ON p.id = x.id AND x.id = 99 WHEN MATCHED THEN DELETE",
            ["", "1,1", "1,1", "1,2"],
        ),
    ];
    for (label, trg, stmt, want) in cases {
        let mut extra: Vec<&str> = SRC.to_vec();
        extra.extend(CHILDREN);
        extra.push(RECM);
        extra.push(trg);
        let got = assert_oracle(label, &extra, &[stmt], &CHILD_PROBES, "ROLLBACK");
        assert_eq!(
            got.stmts,
            [format!(
                "{} [InTransaction]",
                merge_tag(&format!("X {}", u8::from(!label.starts_with("no-action"))))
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
fn merge_no_action_violation_matches_the_oracle() {
    let mut extra: Vec<&str> = SRC.to_vec();
    extra.extend(CHILDREN);
    extra.push("CREATE TRIGGER c AFTER UPDATE ON s.cn FOR EACH ROW EXECUTE FUNCTION recs()");
    let got = assert_oracle(
        "no-action-violation",
        &extra,
        &["MERGE INTO s.par AS p USING s.t AS x ON p.id = x.id AND x.id = 2 WHEN MATCHED THEN DELETE"],
        &CHILD_PROBES,
        "ROLLBACK",
    );
    assert_eq!(
        got.stmts,
        ["23503: foreign key constraint violation [Failed]"]
    );
    assert_eq!(got.after, ["", "1,1", "1,1", "1,2"]);
}

/// 文トリガの発火順: BEFORE STATEMENT は INSERT → UPDATE → DELETE、AFTER STATEMENT は DELETE → UPDATE → INSERT。
/// 監査行の並びを持つ関数（`k` は発火時点の監査行数）で順序を観測し、比較対象の世界と一致させる。
#[test]
fn merge_statement_trigger_order_matches_the_oracle() {
    let ordered = "CREATE FUNCTION record() RETURNS trigger LANGUAGE plpgsql AS $$ DECLARE k INTEGER; BEGIN SELECT count(*) INTO k FROM audit; INSERT INTO audit (tg, op, o, n) VALUES (TG_NAME, TG_OP, k, NULL); RETURN NULL; END $$";
    let mut extra: Vec<String> = vec![ordered.into()];
    for when in ["BEFORE", "AFTER"] {
        for ev in ["INSERT", "UPDATE", "DELETE"] {
            let name = format!("{}_{}", when.to_lowercase(), ev.to_lowercase());
            extra.push(t(
                &name,
                &format!("{when} {ev}"),
                "s.t",
                "STATEMENT",
                "record",
            ));
        }
    }
    let w = world(&extra);
    let got = assert_oracle(
        "stmt-order",
        &strs(&w),
        &[MULTI],
        &["SELECT o, tg FROM audit ORDER BY o"],
        "ROLLBACK",
    );
    assert_eq!(
        got.probes,
        ["0,before_insert;1,before_update;2,before_delete;3,after_delete;4,after_update;5,after_insert"]
    );
}

/// 比較対象の世界でも拒否される形（`RETURNING` 付き・参照アクションの子表の文トリガ）は、DDL の有無によらず
/// 同じ SQLSTATE・文言で拒否され、Tx は `Failed` になり、部分適用は残らない。
// intentional: docs/design/sql-merge.md, docs/design/trigger-statement-truncate.md
#[test]
fn merge_trigger_rejections_match_the_oracle() {
    let cases: Vec<(&str, Vec<String>, String, &str)> = vec![
        (
            "returning",
            vec![t("a", "AFTER UPDATE", "s.t", "ROW", "recm")],
            format!("{UPD} RETURNING x.id"),
            RETURNING_MSG,
        ),
        (
            "cascade-child-stmt",
            vec![t("c", "AFTER DELETE", "s.chi", "STATEMENT", "recs")],
            CASCADE.to_string(),
            CHILD_STMT_MSG,
        ),
    ];
    for (label, extra, stmt, want) in cases {
        let w = world(&extra);
        let got = assert_oracle(label, &strs(&w), &[&stmt], &PROBE_SET, "ROLLBACK");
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
    let label = format!("sql3981-ext-{parse_before_ddl}-{ddl_in_tx}");
    let (core, _g) = new_core(&label);
    let mut s = ddl_session_for("alice");
    for q in SETUP
        .iter()
        .chain(SRC.iter())
        .chain([RECM, SKIP].iter())
        .chain(extra.iter())
    {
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

const CANCEL_CASES: [(&str, &str); 2] = [("own", MULTI), ("cascade-and-set-null", CASCADE)];
const CANCEL_EXTRA: [&str; 13] = [
    "CREATE TABLE s.src (id BIGINT PRIMARY KEY, v INTEGER)",
    "INSERT INTO s.src (id, v) VALUES (1, 100) USING OPERATION_ID 'm-s1'",
    "INSERT INTO s.src (id, v) VALUES (4, 400) USING OPERATION_ID 'm-s4'",
    RECM,
    "CREATE TRIGGER s_ins AFTER INSERT ON s.t FOR EACH STATEMENT EXECUTE FUNCTION recs()",
    "CREATE TRIGGER s_upd AFTER UPDATE ON s.t FOR EACH ROW EXECUTE FUNCTION recm()",
    "CREATE FUNCTION recc() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO audit (tg, op, o, n) VALUES (TG_NAME, TG_OP, NULL, NULL); RETURN OLD; END $$",
    "CREATE TRIGGER a_rec AFTER DELETE ON s.t FOR EACH ROW EXECUTE FUNCTION recm()",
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
fn merge_trigger_cancellation_leaves_no_partial_effect() {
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

/// 拡張クエリは、Parse が DDL の前でも後でも、DDL を確定させた世界と Describe の列・Execute の結果・発火が一致する。
/// `RETURNING` 付きの形だけは比較対象の世界でも拒否される（DDL の有無によらない既存の拒否）。
// intentional: docs/design/sql-merge.md
#[test]
fn extended_merge_triggers_match_the_oracle_parse_before_and_after_ddl() {
    let upd = t("a", "AFTER UPDATE", "s.t", "ROW", "recm");
    let stmt_trg = t("a", "BEFORE UPDATE", "s.t", "STATEMENT", "recs");
    let child = t("c", "AFTER DELETE", "s.chi", "ROW", "recs");
    let returning = format!("{UPD} RETURNING x.id");
    let zero = format!("{ON0} WHEN MATCHED THEN UPDATE SET v = 0");
    let cases: Vec<(&str, &str, String)> = vec![
        ("own-row", upd.as_str(), UPD.to_string()),
        ("own-multi", upd.as_str(), MULTI.to_string()),
        ("own-stmt-zero", stmt_trg.as_str(), zero),
        ("cascade-child", child.as_str(), CASCADE.to_string()),
        ("returning", upd.as_str(), returning),
    ];
    for (label, trg, sql) in cases {
        let want = ext_observe(false, false, &[trg], &sql);
        for before in [false, true] {
            let got = ext_observe(before, true, &[trg], &sql);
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
            assert_eq!(want[2], merge_tag("UPDATE 1"));
            assert_eq!(
                want[3..6],
                ["a,UPDATE,1,100", "1,100,10;2,2,20;3,3,30", "1"]
            );
            assert_eq!(want[6..], ["", BASE_ROWS, "1"]);
        }
    }
}

/// COMMIT・DDL の後の SAVEPOINT への `ROLLBACK TO`・途中で失敗する形（`22012`）の後の状態が比較対象の世界と一致する。
#[test]
fn merge_triggers_rewind_on_commit_and_savepoints() {
    let extra = world(&[t("a", "AFTER UPDATE", "s.t", "ROW", "recm")]);
    let ex = strs(&extra);
    // COMMIT: 監査行・更新が確定する。
    let got = assert_oracle("commit", &ex, &[UPD], &PROBE_SET, "COMMIT");
    assert_eq!(
        got.probes,
        ["a,UPDATE,1,100", "1,100,10;2,2,20;3,3,30", "1"]
    );
    assert_eq!(got.after, got.probes);
    // DDL の後の SAVEPOINT への ROLLBACK TO: 取り消した文の監査行と更新は消え、積み直せる。
    let got = assert_oracle(
        "rollback-to-after-ddl",
        &ex,
        &["SAVEPOINT sp", UPD, "ROLLBACK TO sp", UPD],
        &PROBE_SET,
        "COMMIT",
    );
    assert_eq!(
        got.probes,
        ["a,UPDATE,1,100", "1,100,10;2,2,20;3,3,30", "1"]
    );
    assert_eq!(got.after, got.probes);
    // 本体が途中で失敗する（AFTER ROW の本体が 0 除算 22012）: 先に発火した効果も残らず、ROLLBACK TO で復帰する。
    let boom = [
        "CREATE FUNCTION boom() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO audit (tg, op, o, n) VALUES (TG_NAME, TG_OP, 1 / 0, NULL); RETURN NEW; END $$",
        "CREATE TRIGGER a AFTER UPDATE ON s.t FOR EACH ROW EXECUTE FUNCTION boom()",
    ];
    let mut bw: Vec<&str> = SRC.to_vec();
    bw.extend(boom);
    let got = assert_oracle(
        "failure-mid-statement",
        &bw,
        &["SAVEPOINT sp", UPD, "ROLLBACK TO sp"],
        &PROBE_SET,
        "ROLLBACK",
    );
    assert!(got.stmts[1].starts_with("22012"), "{:?}", got.stmts);
    assert_eq!(got.probes, ["", BASE_ROWS, "1"]);
}

/// DDL の前の SAVEPOINT への `ROLLBACK TO`: DDL と発火の効果がともに消え、積み直すと再び発火する。
#[test]
fn rollback_to_before_ddl_discards_the_merge_firing() {
    let extra = world(&[t("a", "AFTER UPDATE", "s.t", "ROW", "recm")]);
    with_world(
        "rb-before-ddl",
        Ddl::Never,
        &strs(&extra),
        |core, s, txn| {
            tx_ok(core, "alice", s, txn, "SAVEPOINT sp0");
            tx_ok(core, "alice", s, txn, PUBLIC_DDL[0]);
            tx_ok(core, "alice", s, txn, UPD);
            assert_eq!(probe_in_tx(core, s, txn, PROBE_SET[0]), "a,UPDATE,1,100");
            tx_ok(core, "alice", s, txn, "ROLLBACK TO sp0");
            assert_eq!(probe_in_tx(core, s, txn, PROBE_SET[0]), "");
            assert_eq!(probe_in_tx(core, s, txn, PROBE_SET[1]), BASE_ROWS);
            // 積み直し。
            tx_ok(core, "alice", s, txn, PUBLIC_DDL[0]);
            tx_ok(core, "alice", s, txn, UPD);
            assert_eq!(probe_in_tx(core, s, txn, PROBE_SET[0]), "a,UPDATE,1,100");
            tx_ok(core, "alice", s, txn, "ROLLBACK");
        },
    );
}

/// `USING OPERATION_ID` の再送: 同じ Tx の中では同じ文も別の文も `25000` で、BEFORE STATEMENT・走査より前に止まり
/// 監査行は増えない。比較対象の世界と一致し、確定後に台帳は 1 件だけ（autocommit の再送が `23505`）。
#[test]
fn merge_ledger_resend_with_triggers_matches_the_oracle() {
    let extra = world(&[
        t("a", "AFTER UPDATE", "s.t", "ROW", "recm"),
        t("b", "BEFORE UPDATE", "s.t", "STATEMENT", "recs"),
    ]);
    let with_op = format!("{UPD} USING OPERATION_ID 'm-1'");
    let other = format!(
        "{} USING OPERATION_ID 'm-1'",
        UPD.replace("SET v = q.v", "SET v = 0")
    );
    let observe = |ddl: Ddl| -> Vec<String> {
        with_world("ledger", ddl, &strs(&extra), |core, s, txn| {
            let mut out = vec![brief(&tx(core, "alice", s, txn, &with_op))];
            for stmt in [&with_op, &other] {
                tx_ok(core, "alice", s, txn, "SAVEPOINT sp");
                out.push(brief(&tx(core, "alice", s, txn, stmt)));
                tx_ok(core, "alice", s, txn, "ROLLBACK TO sp");
                out.push(probe_in_tx(core, s, txn, PROBE_SET[0]));
            }
            tx_ok(core, "alice", s, txn, "COMMIT");
            out.push(probe_auto(core, "alice", PROBE_SET[0]));
            out.push(brief(&core.execute_sql_in_session(
                &ctx("alice"),
                &mut SessionState::default(),
                &with_op,
            )));
            out
        })
    };
    let want = observe(Ddl::Committed);
    assert_eq!(observe(Ddl::InTx), want);
    // 同じ Tx の中での台帳つきの文の再送は、同じ文でも別の文でも `25000`（比較対象の世界と同じ）。
    assert!(want[1].starts_with("25000"), "{want:?}");
    assert!(want[3].starts_with("25000"), "{want:?}");
    // 監査行は初回の 2 行（BEFORE STATEMENT・AFTER ROW）のまま増えない。
    assert_eq!(want[2], "a,UPDATE,1,100;b,UPDATE,NULL,NULL");
    assert_eq!(want[4], want[2]);
    assert_eq!(want[5], want[2]);
    assert!(want[6].starts_with("23505"), "{want:?}");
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
fn merge_triggers_do_not_cross_tenants() {
    let extra = world(&[
        t("a", "AFTER UPDATE", "s.t", "ROW", "recm"),
        t("c", "AFTER DELETE", "s.chi", "ROW", "recs"),
    ]);
    let observe = |others: bool| -> (Vec<String>, Vec<String>) {
        let (core, _g) = new_core(&format!("sql3981-tenants-{others}"));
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
            UPD,
            CASCADE,
            "MERGE INTO s.t AS x USING s.zz AS z ON x.id = z.id WHEN MATCHED THEN DELETE",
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
