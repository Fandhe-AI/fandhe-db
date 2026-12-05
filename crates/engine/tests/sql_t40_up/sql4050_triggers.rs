//! DDL を積んだ明示 Tx の結合形 DML・`MERGE` の `EXPLAIN ANALYZE` が、トリガの発火について本体の実行と一致することの
//! 結合テスト（Issue #4050。SQL-80・SQL-76・SQL-79・SQL-53・TABLE-45 のポインタ。設計記録:
//! `docs/design/explicit-transaction.md` の「#4050 の実装記録」）。
//!
//! `EXPLAIN ANALYZE` は本体と同じ書き込み経路で実行するため、行トリガ・文トリガ（本体が受理する形）の発火と、その効果
//! （監査表・対象表・参照アクションの子表）は同じ文を `EXPLAIN` なしで流したときと一致する。各ケースで次を固定する。
//!
//! 1. DDL を積んだ Tx の中の効果が、本体と一致し、絶対値とも一致する。
//! 2. DDL を先に確定させた世界の `EXPLAIN ANALYZE` と、計画・`actual_rows`・Tx 内の観測・終端後の観測の全部が一致する。
//! 3. `ROLLBACK` の後は何も残らない。`COMMIT` の後は本体の `COMMIT` と同じ状態が確定する。
//! 4. 静的な `EXPLAIN`（ANALYZE なし）は発火しない。
//!
//! 本体でも拒否される形（文トリガ・`RETURNING` 付き・子表の文トリガ）は、`EXPLAIN ANALYZE` でも同じ SQLSTATE・文言で拒否される。
//! 世界は `SETUP` の SCHEMA `s` の表（トリガは public の共有表に作れない）を対象にし、`USING` の元は public の表（`tg_*`）にする。
//! 結合形・`MERGE` の `EXPLAIN` は `USING` 句の SCHEMA 修飾を構文の段で拒否するため。

use crate::sql3737_common::Ddl;
use crate::sql4050_common::{run_simple, strs, tg_world, trig, ANALYZE, BASE_PROBES, TG_PROBES};

const UF: &str = "UPDATE s.t AS x SET v = 9 FROM tg_par AS p WHERE x.id = p.id";
const UF_ZERO: &str = "UPDATE s.t AS x SET v = 9 FROM tg_par AS p WHERE x.id = p.id AND p.id = 99";
const UF_CASCADE: &str =
    "UPDATE s.par AS p SET id = 10 FROM tg_x AS x WHERE p.id = x.id AND x.id = 1";
const DU: &str = "DELETE FROM s.t AS x USING tg_par AS p WHERE x.id = p.id";
const DU_ZERO: &str = "DELETE FROM s.t AS x USING tg_par AS p WHERE x.id = p.id AND p.id = 99";
const DU_CASCADE: &str = "DELETE FROM s.par AS p USING tg_x AS x WHERE p.id = x.id";
const M_UPD: &str =
    "MERGE INTO s.t AS x USING tg_src AS q ON x.id = q.id WHEN MATCHED THEN UPDATE SET v = q.v";
const M_DEL: &str = "MERGE INTO s.t AS x USING tg_src AS q ON x.id = q.id WHEN MATCHED THEN DELETE";
const M_INS: &str = "MERGE INTO s.t AS x USING tg_src AS q ON x.id = q.id WHEN NOT MATCHED THEN INSERT (id, v, w) VALUES (q.id, q.v, 0)";
const M_NOTHING: &str =
    "MERGE INTO s.t AS x USING tg_src AS q ON x.id = q.id WHEN MATCHED THEN DO NOTHING";
const M_MULTI: &str = "MERGE INTO s.t AS x USING tg_src AS q ON x.id = q.id WHEN MATCHED AND q.v > 1000 THEN DELETE WHEN MATCHED THEN UPDATE SET v = q.v WHEN NOT MATCHED THEN INSERT (id, v, w) VALUES (q.id, q.v, 0)";
const M_ZERO: &str = "MERGE INTO s.t AS x USING tg_src AS q ON x.id = q.id AND q.id = 99 WHEN MATCHED THEN UPDATE SET v = 0";
const M_CASCADE: &str =
    "MERGE INTO s.par AS p USING tg_x AS x ON p.id = x.id WHEN MATCHED THEN DELETE";

/// 本体でも拒否される形の文言（絶対値。`sql3979`〜`sql3981` と同じ）。
const STMT_MSG: &str = "0A000: feature not supported: statement-level triggers are not supported for this write path [Failed]";
const RETURNING_MSG: &str =
    "0A000: feature not supported: triggers are not supported for this write path [Failed]";
const MERGE_RETURNING_MSG: &str = "0A000: feature not supported: MERGE with RETURNING on a table with triggers is not supported [Failed]";
const CHILD_STMT_MSG: &str = "0A000: feature not supported: statement-level triggers on tables affected by referential actions are not supported [Failed]";

type FiringCase = (
    &'static str,
    Vec<String>,
    &'static str,
    &'static str,
    [&'static str; 3],
);

/// 期待するコマンドタグの表示。`MERGE` は `<WHEN 句の種類> <件数>` のうち件数だけを持つ形で返る。
fn shown_tag(stmt: &str, tag: &str) -> String {
    if stmt.starts_with("MERGE") {
        let n = tag.rsplit(' ').next().unwrap_or("0");
        format!("Merge(MergeOutcome {{ rows_affected: {n} }})")
    } else {
        tag.to_string()
    }
}

/// 本体の文列 `[stmt]` と `EXPLAIN ANALYZE` の文列を、DDL 済みの Tx・DDL 確定済みの世界・`COMMIT` 終端・静的な `EXPLAIN`
/// で比べ、Tx 内の観測（絶対値）を返す。
fn check_one(label: &str, extra: &[&str], stmt: &str, want_tag: &str, want: [&str; 3]) {
    let ana = format!("{ANALYZE}{stmt}");
    let st = format!("EXPLAIN {stmt}");
    let run = |ddl, stmts: &[&str], end| run_simple(label, ddl, extra, stmts, &TG_PROBES, end);

    let plain = run(Ddl::InTx, &[stmt], "ROLLBACK");
    assert_eq!(
        plain.stmts,
        vec![format!("{} [InTransaction]", shown_tag(stmt, want_tag))],
        "{label}: plain statement"
    );
    assert_eq!(plain.probes, want, "{label}: plain probes");

    // 1. ANALYZE の Tx 内の効果は本体と一致する。
    let got = run(Ddl::InTx, &[&ana], "ROLLBACK");
    assert_eq!(got.probes, plain.probes, "{label}: analyze probes vs plain");
    assert_eq!(got.probes, want, "{label}: analyze probes (absolute)");
    // `RETURNING` が無いので actual_rows は 0（トリガの発火は件数に出ない）。
    assert_eq!(got.stmts.len(), 1, "{label}");
    assert!(
        got.stmts[0].starts_with("Explain(") && got.stmts[0].contains("actual_rows: 0\""),
        "{label}: {:?}",
        got.stmts
    );
    // 3. ROLLBACK の後は何も残らない。
    assert_eq!(got.after, BASE_PROBES, "{label}: after rollback");

    // 2. DDL を確定させた世界の ANALYZE と、全部一致する。
    let oracle = run(Ddl::Committed, &[&ana], "ROLLBACK");
    assert_eq!(got, oracle, "{label}: committed-DDL oracle");

    // 3'. COMMIT の後は、本体の COMMIT と同じ状態が確定する。
    let got_c = run(Ddl::InTx, &[&ana], "COMMIT");
    let plain_c = run(Ddl::InTx, &[stmt], "COMMIT");
    assert_eq!(got_c.probes, plain_c.probes, "{label}: commit probes");
    assert_eq!(got_c.after, plain_c.after, "{label}: after commit");
    assert_eq!(got_c.after, want, "{label}: after commit (absolute)");

    // 4. 静的な EXPLAIN は発火せず、何も書かない。
    let stat = run(Ddl::InTx, &[&st], "COMMIT");
    assert_eq!(
        stat.probes, BASE_PROBES,
        "{label}: static EXPLAIN fires nothing"
    );
    assert_eq!(
        stat.after, BASE_PROBES,
        "{label}: static EXPLAIN commits nothing"
    );
}

fn run_cases(cases: Vec<FiringCase>) {
    for (label, triggers, stmt, want_tag, want) in cases {
        let w = tg_world(&triggers);
        check_one(label, &strs(&w), stmt, want_tag, want);
    }
}

#[test]
fn update_from_explain_analyze_fires_triggers_like_the_statement() {
    let t = |name, when, target, level, func| trig(name, when, target, level, func);
    run_cases(vec![
        (
            "uf-after-row",
            vec![t("a", "AFTER UPDATE", "s.t", "ROW", "rec")],
            UF,
            "UPDATE 1",
            ["a,UPDATE,1,9", "1,9,10;2,2,20;3,3,30", "1"],
        ),
        (
            "uf-before-row",
            vec![t("a", "BEFORE UPDATE", "s.t", "ROW", "rec")],
            UF,
            "UPDATE 1",
            ["a,UPDATE,1,9", "1,9,10;2,2,20;3,3,30", "1"],
        ),
        (
            "uf-before-row-new-rewrite",
            vec![t("a", "BEFORE UPDATE", "s.t", "ROW", "bump")],
            UF,
            "UPDATE 1",
            ["", "1,9,110;2,2,20;3,3,30", "1"],
        ),
        (
            "uf-before-row-return-null",
            vec![t("a", "BEFORE UPDATE", "s.t", "ROW", "skip")],
            UF,
            "UPDATE 0",
            ["a,UPDATE,1,NULL", "1,1,10;2,2,20;3,3,30", "1"],
        ),
        (
            "uf-zero-rows",
            vec![t("a", "AFTER UPDATE", "s.t", "ROW", "rec")],
            UF_ZERO,
            "UPDATE 0",
            ["", "1,1,10;2,2,20;3,3,30", "1"],
        ),
        (
            "uf-multi-match",
            vec![t("a", "AFTER UPDATE", "s.t", "ROW", "rec")],
            "UPDATE s.t AS x SET v = 9 FROM tg_x AS y WHERE x.id = y.id",
            "UPDATE 3",
            [
                "a,UPDATE,1,9;a,UPDATE,2,9;a,UPDATE,3,9",
                "1,9,10;2,9,20;3,9,30",
                "1",
            ],
        ),
        (
            "uf-two-triggers-name-order",
            vec![
                t("z", "AFTER UPDATE", "s.t", "ROW", "rec"),
                t("a", "BEFORE UPDATE", "s.t", "ROW", "rec"),
            ],
            UF,
            "UPDATE 1",
            ["a,UPDATE,1,9;z,UPDATE,1,9", "1,9,10;2,2,20;3,3,30", "1"],
        ),
        (
            "uf-when-true",
            vec!["CREATE TRIGGER a AFTER UPDATE ON s.t FOR EACH ROW WHEN (NEW.v > 1) EXECUTE FUNCTION rec()".into()],
            UF,
            "UPDATE 1",
            ["a,UPDATE,1,9", "1,9,10;2,2,20;3,3,30", "1"],
        ),
        (
            "uf-when-false",
            vec!["CREATE TRIGGER a AFTER UPDATE ON s.t FOR EACH ROW WHEN (NEW.v > 100) EXECUTE FUNCTION rec()".into()],
            UF,
            "UPDATE 1",
            ["", "1,9,10;2,2,20;3,3,30", "1"],
        ),
        (
            "uf-update-of-untouched-col",
            vec!["CREATE TRIGGER a AFTER UPDATE OF w ON s.t FOR EACH ROW EXECUTE FUNCTION rec()".into()],
            UF,
            "UPDATE 1",
            ["", "1,9,10;2,2,20;3,3,30", "1"],
        ),
        (
            "uf-update-of-touched-col",
            vec!["CREATE TRIGGER a AFTER UPDATE OF v ON s.t FOR EACH ROW EXECUTE FUNCTION rec()".into()],
            UF,
            "UPDATE 1",
            ["a,UPDATE,1,9", "1,9,10;2,2,20;3,3,30", "1"],
        ),
        (
            "uf-cascade-child-after-row",
            vec![t("c", "AFTER UPDATE", "s.chi", "ROW", "recs")],
            UF_CASCADE,
            "UPDATE 1",
            ["c,UPDATE,NULL,NULL", "1,1,10;2,2,20;3,3,30", "1"],
        ),
        (
            "uf-other-event-only",
            vec![t("a", "AFTER DELETE", "s.t", "ROW", "rec")],
            UF,
            "UPDATE 1",
            ["", "1,9,10;2,2,20;3,3,30", "1"],
        ),
    ]);
}

#[test]
fn delete_using_explain_analyze_fires_triggers_like_the_statement() {
    let t = |name, when, target, level, func| trig(name, when, target, level, func);
    run_cases(vec![
        (
            "du-after-row",
            vec![t("a", "AFTER DELETE", "s.t", "ROW", "rec")],
            DU,
            "DELETE 1",
            ["a,DELETE,1,NULL", "2,2,20;3,3,30", "1"],
        ),
        (
            "du-before-row",
            vec![t("a", "BEFORE DELETE", "s.t", "ROW", "rec")],
            DU,
            "DELETE 1",
            ["a,DELETE,1,NULL", "2,2,20;3,3,30", "1"],
        ),
        (
            "du-before-row-return-null",
            vec![t("a", "BEFORE DELETE", "s.t", "ROW", "skip")],
            DU,
            "DELETE 0",
            ["a,DELETE,1,NULL", "1,1,10;2,2,20;3,3,30", "1"],
        ),
        (
            "du-zero-rows",
            vec![t("a", "AFTER DELETE", "s.t", "ROW", "rec")],
            DU_ZERO,
            "DELETE 0",
            ["", "1,1,10;2,2,20;3,3,30", "1"],
        ),
        (
            "du-multi-match",
            vec![t("a", "AFTER DELETE", "s.t", "ROW", "rec")],
            "DELETE FROM s.t AS x USING tg_x AS y WHERE x.id = y.id",
            "DELETE 3",
            ["a,DELETE,1,NULL;a,DELETE,2,NULL;a,DELETE,3,NULL", "", "1"],
        ),
        (
            "du-two-triggers-name-order",
            vec![
                t("z", "AFTER DELETE", "s.t", "ROW", "rec"),
                t("a", "BEFORE DELETE", "s.t", "ROW", "rec"),
            ],
            DU,
            "DELETE 1",
            ["a,DELETE,1,NULL;z,DELETE,1,NULL", "2,2,20;3,3,30", "1"],
        ),
        (
            "du-stmt-after",
            vec![t("a", "AFTER DELETE", "s.t", "STATEMENT", "recs")],
            DU,
            "DELETE 1",
            ["a,DELETE,NULL,NULL", "2,2,20;3,3,30", "1"],
        ),
        (
            "du-stmt-before-zero-rows",
            vec![t("a", "BEFORE DELETE", "s.t", "STATEMENT", "recs")],
            DU_ZERO,
            "DELETE 0",
            ["a,DELETE,NULL,NULL", "1,1,10;2,2,20;3,3,30", "1"],
        ),
        (
            "du-cascade-child-after-row",
            vec![t("c", "AFTER DELETE", "s.chi", "ROW", "recs")],
            DU_CASCADE,
            "DELETE 1",
            ["c,DELETE,NULL,NULL", "1,1,10;2,2,20;3,3,30", ""],
        ),
        (
            "du-when-false",
            vec!["CREATE TRIGGER a AFTER DELETE ON s.t FOR EACH ROW WHEN (OLD.v > 100) EXECUTE FUNCTION rec()".into()],
            DU,
            "DELETE 1",
            ["", "2,2,20;3,3,30", "1"],
        ),
        (
            "du-other-event-only",
            vec![t("a", "AFTER UPDATE", "s.t", "ROW", "rec")],
            DU,
            "DELETE 1",
            ["", "2,2,20;3,3,30", "1"],
        ),
    ]);
}

#[test]
fn merge_explain_analyze_fires_triggers_like_the_statement() {
    let t = |name, when, target, level, func| trig(name, when, target, level, func);
    run_cases(vec![
        (
            "m-update-after-row",
            vec![t("a", "AFTER UPDATE", "s.t", "ROW", "recm")],
            M_UPD,
            "UPDATE 1",
            ["a,UPDATE,1,100", "1,100,10;2,2,20;3,3,30", "1"],
        ),
        (
            "m-update-before-row",
            vec![t("a", "BEFORE UPDATE", "s.t", "ROW", "recm")],
            M_UPD,
            "UPDATE 1",
            ["a,UPDATE,1,100", "1,100,10;2,2,20;3,3,30", "1"],
        ),
        (
            "m-delete-after-row",
            vec![t("a", "AFTER DELETE", "s.t", "ROW", "recm")],
            M_DEL,
            "DELETE 1",
            ["a,DELETE,1,NULL", "2,2,20;3,3,30", "1"],
        ),
        (
            "m-insert-after-row",
            vec![t("a", "AFTER INSERT", "s.t", "ROW", "recm")],
            M_INS,
            "INSERT 1",
            ["a,INSERT,NULL,400", "1,1,10;2,2,20;3,3,30;4,400,0", "1"],
        ),
        (
            "m-insert-before-row",
            vec![t("a", "BEFORE INSERT", "s.t", "ROW", "recm")],
            M_INS,
            "INSERT 1",
            ["a,INSERT,NULL,400", "1,1,10;2,2,20;3,3,30;4,400,0", "1"],
        ),
        (
            "m-before-row-return-null",
            vec![t("a", "BEFORE DELETE", "s.t", "ROW", "skip")],
            M_DEL,
            "DELETE 0",
            ["a,DELETE,1,NULL", "1,1,10;2,2,20;3,3,30", "1"],
        ),
        (
            "m-do-nothing-fires-nothing",
            vec![
                t("a", "AFTER UPDATE", "s.t", "ROW", "recm"),
                t("b", "AFTER DELETE", "s.t", "STATEMENT", "recs"),
            ],
            M_NOTHING,
            "UPDATE 0",
            ["", "1,1,10;2,2,20;3,3,30", "1"],
        ),
        (
            "m-zero-rows-stmt-update",
            vec![t("a", "BEFORE UPDATE", "s.t", "STATEMENT", "recs")],
            M_ZERO,
            "UPDATE 0",
            ["a,UPDATE,NULL,NULL", "1,1,10;2,2,20;3,3,30", "1"],
        ),
        (
            "m-stmt-after-delete",
            vec![t("a", "AFTER DELETE", "s.t", "STATEMENT", "recs")],
            M_DEL,
            "DELETE 1",
            ["a,DELETE,NULL,NULL", "2,2,20;3,3,30", "1"],
        ),
        (
            "m-multi-all-row-triggers",
            vec![
                t("i", "AFTER INSERT", "s.t", "ROW", "recm"),
                t("u", "AFTER UPDATE", "s.t", "ROW", "recm"),
                t("d", "AFTER DELETE", "s.t", "ROW", "recm"),
            ],
            M_MULTI,
            "UPDATE 2",
            [
                "u,UPDATE,1,100;i,INSERT,NULL,400",
                "1,100,10;2,2,20;3,3,30;4,400,0",
                "1",
            ],
        ),
        (
            "m-two-triggers-name-order",
            vec![
                t("z", "AFTER UPDATE", "s.t", "ROW", "recm"),
                t("a", "BEFORE UPDATE", "s.t", "ROW", "recm"),
            ],
            M_UPD,
            "UPDATE 1",
            [
                "a,UPDATE,1,100;z,UPDATE,1,100",
                "1,100,10;2,2,20;3,3,30",
                "1",
            ],
        ),
        (
            "m-update-of-other-column",
            vec![
                "CREATE TRIGGER a AFTER UPDATE OF w ON s.t FOR EACH ROW EXECUTE FUNCTION recm()"
                    .into(),
            ],
            M_UPD,
            "UPDATE 1",
            ["", "1,100,10;2,2,20;3,3,30", "1"],
        ),
        (
            "m-cascade-child-delete-row",
            vec![t("c", "AFTER DELETE", "s.chi", "ROW", "recs")],
            M_CASCADE,
            "DELETE 1",
            ["c,DELETE,NULL,NULL", "1,1,10;2,2,20;3,3,30", ""],
        ),
    ]);
}

/// 文トリガの発火順（BEFORE STATEMENT は INSERT → UPDATE → DELETE、AFTER STATEMENT は逆）が、`EXPLAIN ANALYZE` でも本体と同じ。
#[test]
fn merge_explain_analyze_statement_trigger_order_matches_the_statement() {
    let ordered = "CREATE FUNCTION record() RETURNS trigger LANGUAGE plpgsql AS $$ DECLARE k INTEGER; BEGIN SELECT count(*) INTO k FROM audit; INSERT INTO audit (tg, op, o, n) VALUES (TG_NAME, TG_OP, k, NULL); RETURN NULL; END $$";
    let mut triggers: Vec<String> = vec![ordered.into()];
    for when in ["BEFORE", "AFTER"] {
        for ev in ["INSERT", "UPDATE", "DELETE"] {
            let name = format!("{}_{}", when.to_lowercase(), ev.to_lowercase());
            triggers.push(trig(
                &name,
                &format!("{when} {ev}"),
                "s.t",
                "STATEMENT",
                "record",
            ));
        }
    }
    let w = tg_world(&triggers);
    let extra = strs(&w);
    let probes = ["SELECT o, tg FROM audit ORDER BY o"];
    let ana = format!("{ANALYZE}{M_MULTI}");
    let got = run_simple("m-order", Ddl::InTx, &extra, &[&ana], &probes, "ROLLBACK");
    let plain = run_simple(
        "m-order",
        Ddl::InTx,
        &extra,
        &[M_MULTI],
        &probes,
        "ROLLBACK",
    );
    assert_eq!(got.probes, plain.probes);
    assert_eq!(
        got.probes,
        ["0,before_insert;1,before_update;2,before_delete;3,after_delete;4,after_update;5,after_insert"]
    );
}

/// 本体でも拒否される形は、`EXPLAIN ANALYZE` でも同じ SQLSTATE・文言で拒否され、Tx は `Failed` になり、部分適用は残らない。
// intentional: docs/design/trigger-statement-truncate.md, docs/design/trigger-execution-model.md
#[test]
fn explain_analyze_rejections_match_the_plain_statement() {
    let t = |name, when, target, level, func| trig(name, when, target, level, func);
    let cases: Vec<(&str, Vec<String>, String, &str)> = vec![
        (
            "uf-stmt-after",
            vec![t("a", "AFTER UPDATE", "s.t", "STATEMENT", "recs")],
            UF.to_string(),
            STMT_MSG,
        ),
        (
            "uf-stmt-before-zero-rows",
            vec![t("a", "BEFORE UPDATE", "s.t", "STATEMENT", "recs")],
            UF_ZERO.to_string(),
            STMT_MSG,
        ),
        (
            "uf-returning",
            vec![t("a", "AFTER UPDATE", "s.t", "ROW", "rec")],
            format!("{UF} RETURNING x.id"),
            RETURNING_MSG,
        ),
        (
            "uf-cascade-child-stmt",
            vec![t("c", "AFTER UPDATE", "s.chi", "STATEMENT", "recs")],
            UF_CASCADE.to_string(),
            CHILD_STMT_MSG,
        ),
        (
            "du-returning",
            vec![t("a", "AFTER DELETE", "s.t", "ROW", "rec")],
            format!("{DU} RETURNING x.id"),
            RETURNING_MSG,
        ),
        (
            "du-cascade-child-stmt",
            vec![t("c", "AFTER DELETE", "s.chi", "STATEMENT", "recs")],
            DU_CASCADE.to_string(),
            CHILD_STMT_MSG,
        ),
        (
            "m-returning",
            vec![t("a", "AFTER UPDATE", "s.t", "ROW", "recm")],
            format!("{M_UPD} RETURNING x.id"),
            MERGE_RETURNING_MSG,
        ),
        (
            "m-cascade-child-stmt",
            vec![t("c", "AFTER DELETE", "s.chi", "STATEMENT", "recs")],
            M_CASCADE.to_string(),
            CHILD_STMT_MSG,
        ),
    ];
    for (label, triggers, stmt, want) in cases {
        let w = tg_world(&triggers);
        let extra = strs(&w);
        let ana = format!("{ANALYZE}{stmt}");
        for ddl in [Ddl::InTx, Ddl::Committed] {
            let plain = run_simple(label, ddl, &extra, &[&stmt], &TG_PROBES, "ROLLBACK");
            assert_eq!(
                plain.stmts,
                vec![want.to_string()],
                "{label} {ddl:?}: plain"
            );
            let got = run_simple(label, ddl, &extra, &[&ana], &TG_PROBES, "ROLLBACK");
            assert_eq!(
                got.stmts,
                vec![want.to_string()],
                "{label} {ddl:?}: analyze"
            );
            assert!(got.probes.is_empty(), "{label}: Failed Tx has no probes");
            assert_eq!(got.after, BASE_PROBES, "{label}: no partial application");
        }
    }
}

/// `RETURNING` を持つ形（トリガなし）の `EXPLAIN ANALYZE` の `actual_rows` は、本体が返す行数と一致する。
#[test]
fn explain_analyze_actual_rows_counts_returning_rows() {
    let w = tg_world(&[]);
    let extra = strs(&w);
    let cases = [
        (
            "uf",
            format!("{UF} RETURNING x.id"),
            "RETURNING Update 1 [1]",
            "actual_rows: 1",
        ),
        (
            "du",
            format!("{DU} RETURNING x.id"),
            "RETURNING Delete 1 [1]",
            "actual_rows: 1",
        ),
        (
            "m",
            format!("{M_MULTI} RETURNING x.id"),
            "RETURNING Merge 2 [1;4]",
            "actual_rows: 2",
        ),
    ];
    for (label, stmt, want_plain, want_rows) in cases {
        let plain = run_simple(label, Ddl::InTx, &extra, &[&stmt], &TG_PROBES, "ROLLBACK");
        assert_eq!(
            plain.stmts,
            vec![format!("{want_plain} [InTransaction]")],
            "{label}"
        );
        let ana = format!("{ANALYZE}{stmt}");
        let got = run_simple(label, Ddl::InTx, &extra, &[&ana], &TG_PROBES, "ROLLBACK");
        assert!(
            got.stmts[0].contains(&format!("{want_rows}\"")),
            "{label}: {:?}",
            got.stmts
        );
        assert_eq!(got.probes, plain.probes, "{label}");
        assert_eq!(got.after, BASE_PROBES, "{label}");
    }
}
