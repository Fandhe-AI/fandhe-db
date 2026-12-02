//! `dropped` の Tx（表・索引・ビューを DROP した明示 Tx。SQL-80・TABLE-45 の周辺。Issue #3771）の
//! `INSERT ... SELECT`（`ON CONFLICT DO UPDATE` を含む）が、トリガを事前拒否せず実行本体で発火することの結合テスト。
//!
//! 手本は `sql3770_txn_dropped_insert_triggers`。同じ DDL を autocommit で先に確定させた世界（DDL を積まない Tx）を
//! オラクルとし、簡易・拡張クエリの結果・タグ・SQLSTATE・Tx 内の観測・終端後の状態の一致を
//! `sql3737_common::assert_oracle_ddl` で固定する。あわせて監査表の行を絶対値でも固定する。
//! `UPDATE ... FROM`・`DELETE ... USING`・`MERGE` の事前拒否（受け皿は #3692）は残る。その拒否は
//! 本ファイルでは固定せず、`sql3718_txn_update_from`・`sql3735_txn_delete_using`・`sql3736_txn_merge` が固定する。

use crate::sql3737_common::{assert_oracle_ddl, probe_auto, Run, PROBE_SET};
use crate::sql3737_txn_update_delete_triggers::{auto, ddl_session, new_core, tx_ok, SETUP};

const RECINS: &str = "CREATE FUNCTION recins() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO audit (tg, op, o, n) VALUES (TG_NAME, TG_OP, NULL, NEW.v); RETURN NEW; END $$";
const BUMP: &str = "CREATE FUNCTION bump() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN NEW.v := NEW.v + 100; RETURN NEW; END $$";

/// DROP 対象と、`INSERT ... SELECT` の元表 `src`（2 行）。
const DROP_PREP: [&str; 6] = [
    "CREATE TABLE dx (k INTEGER)",
    "CREATE TABLE dw (k INTEGER)",
    "CREATE INDEX dix ON dx (k)",
    "CREATE VIEW dv AS SELECT k FROM dw",
    "CREATE TABLE src (id BIGINT PRIMARY KEY, v INTEGER, w INTEGER)",
    "INSERT INTO src (id, v, w) VALUES (10, 7, 70), (11, 8, 80) USING OPERATION_ID 'seed-src'",
];

const DROPS: [&str; 3] = ["DROP TABLE dx", "DROP INDEX dix", "DROP VIEW dv"];

const TRIGGERS: [&str; 4] = [
    "CREATE TRIGGER b_r BEFORE INSERT ON s.t FOR EACH ROW EXECUTE FUNCTION recins()",
    "CREATE TRIGGER a_r AFTER INSERT ON s.t FOR EACH ROW EXECUTE FUNCTION recins()",
    "CREATE TRIGGER b_s BEFORE INSERT ON s.t FOR EACH STATEMENT EXECUTE FUNCTION recs()",
    "CREATE TRIGGER a_s AFTER INSERT ON s.t FOR EACH STATEMENT EXECUTE FUNCTION recs()",
];

fn extra(triggers: &[&'static str]) -> Vec<&'static str> {
    let mut v = vec![RECINS, BUMP];
    v.extend(DROP_PREP);
    v.extend(triggers.iter().copied());
    v
}

fn run(label: &str, ddl: &str, trig: &[&'static str], stmts: &[&str], end: &str) -> Run {
    assert_oracle_ddl(label, &[ddl], &extra(trig), stmts, &PROBE_SET, end)
}

/// 3 種の DROP × BEFORE・AFTER × ROW・STATEMENT: 発火してオラクルと一致し、監査表の件数も絶対値で固定する。
#[test]
fn insert_select_fires_all_trigger_kinds_after_each_drop() {
    for (i, drop) in DROPS.iter().enumerate() {
        for (j, trg) in TRIGGERS.iter().enumerate() {
            let label = format!("m{i}{j}");
            let got = run(
                &label,
                drop,
                &[trg],
                &["INSERT INTO s.t (id, v, w) SELECT id, v, w FROM src USING OPERATION_ID 'm1'"],
                "COMMIT",
            );
            let want_audit = if j < 2 { 2 } else { 1 };
            assert_eq!(rows(&got.after[0]), want_audit, "{label}");
        }
    }
}

/// 0 行の `INSERT ... SELECT` でも文トリガは 1 回発火する（行トリガは発火しない）。
#[test]
fn zero_row_insert_select_fires_statement_trigger_once() {
    let got = run(
        "z0",
        "DROP TABLE dx",
        &[TRIGGERS[2], TRIGGERS[0]],
        &["INSERT INTO s.t (id, v, w) SELECT id, v, w FROM src WHERE id > 1000 USING OPERATION_ID 'z1'"],
        "COMMIT",
    );
    assert_eq!(rows(&got.after[0]), 1, "{}", got.after[0]);
}

/// `ON CONFLICT DO UPDATE`: 衝突行（id=1）は INSERT・UPDATE のトリガ、非衝突行（id=20）は INSERT のトリガだけが発火する。
#[test]
fn on_conflict_do_update_select_fires_insert_and_update_triggers() {
    for (i, drop) in DROPS.iter().enumerate() {
        let got = run(
            &format!("cu{i}"),
            drop,
            &[
                "CREATE TRIGGER ti BEFORE INSERT ON s.t FOR EACH ROW EXECUTE FUNCTION recins()",
                "CREATE TRIGGER tu AFTER UPDATE ON s.t FOR EACH ROW EXECUTE FUNCTION rec()",
                "INSERT INTO src (id, v, w) VALUES (1, 50, 0), (20, 60, 0) USING OPERATION_ID 'cu-src'",
            ],
            &["INSERT INTO s.t (id, v, w) SELECT id, v, w FROM src WHERE id IN (1, 20) ON CONFLICT (id) DO UPDATE SET v = EXCLUDED.v USING OPERATION_ID 'cu1'"],
            "COMMIT",
        );
        assert_eq!(rows(&got.after[0]), 3, "{}", got.after[0]);
        assert!(got.after[0].contains("tu,UPDATE,1,50"), "{}", got.after[0]);
    }
}

/// BEFORE ROW での NEW の書き換え。
#[test]
fn before_row_rewrite_applies() {
    let got = run(
        "rw",
        "DROP TABLE dx",
        &["CREATE TRIGGER tb BEFORE INSERT ON s.t FOR EACH ROW EXECUTE FUNCTION bump()"],
        &["INSERT INTO s.t (id, v, w) SELECT id, v, w FROM src USING OPERATION_ID 'rw1'"],
        "COMMIT",
    );
    assert!(got.after[1].contains("10,107,70"), "{got:?}");
}

/// ROLLBACK・SAVEPOINT への巻き戻しは、INSERT・監査行とも残さない。
#[test]
fn rollback_and_savepoint_leave_no_trace() {
    let trg = ["CREATE TRIGGER tb AFTER INSERT ON s.t FOR EACH ROW EXECUTE FUNCTION recins()"];
    let got = run(
        "rb",
        "DROP TABLE dx",
        &trg,
        &["INSERT INTO s.t (id, v, w) SELECT id, v, w FROM src USING OPERATION_ID 'rb1'"],
        "ROLLBACK",
    );
    assert_eq!(got.after[0], "");
    let got = run(
        "sp",
        "DROP TABLE dx",
        &trg,
        &[
            "SAVEPOINT p",
            "INSERT INTO s.t (id, v, w) SELECT id, v, w FROM src USING OPERATION_ID 'sp1'",
            "ROLLBACK TO p",
            "INSERT INTO s.t (id, v, w) SELECT id, v, w FROM src WHERE id = 10 USING OPERATION_ID 'sp2'",
        ],
        "COMMIT",
    );
    assert_eq!(rows(&got.after[0]), 1, "{}", got.after[0]);
}

/// 失敗した文（主キー重複。DROP 済みの表の読み取りの `42P01` は sql3549 が固定する）は Tx を `Failed` にし、部分適用を残さない。
#[test]
fn failed_insert_select_leaves_no_partial_audit() {
    let trg = ["CREATE TRIGGER tb BEFORE INSERT ON s.t FOR EACH ROW EXECUTE FUNCTION recins()"];
    let got = run(
        "fl",
        "DROP TABLE dx",
        &trg,
        &["INSERT INTO s.t (id, v, w) SELECT id + 0, v, w FROM s.t USING OPERATION_ID 'fl1'"],
        "ROLLBACK",
    );
    assert_eq!(got.after[0], "");
}

/// 3 テナント: 未コミットの挿入・監査行は別テナントに見えず、COMMIT の後も自テナントだけが増える。
#[test]
fn uncommitted_rows_are_invisible_to_other_tenants() {
    let (core, _g) = new_core("sql3771-tenants");
    let mut s = ddl_session();
    for q in SETUP
        .iter()
        .copied()
        .chain([RECINS])
        .chain(DROP_PREP)
        .chain(["CREATE TRIGGER tb AFTER INSERT ON s.t FOR EACH ROW EXECUTE FUNCTION recins()"])
    {
        auto(&core, "alice", &mut s, q);
    }
    let mut txn = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    tx_ok(&core, "alice", &mut s, &mut txn, "DROP TABLE dx");
    tx_ok(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "INSERT INTO s.t (id, v, w) SELECT id, v, w FROM src WHERE id = 10 USING OPERATION_ID 'tn1'",
    );
    for tenant in ["alice", "bob", "carol"] {
        assert_eq!(probe_auto(&core, tenant, "SELECT tg FROM audit"), "");
    }
    tx_ok(&core, "alice", &mut s, &mut txn, "COMMIT");
    assert_eq!(probe_auto(&core, "alice", "SELECT tg FROM audit"), "tb");
    assert_eq!(probe_auto(&core, "bob", "SELECT tg FROM audit"), "");
    assert_eq!(probe_auto(&core, "carol", "SELECT tg FROM audit"), "");
}

/// `ON CONFLICT DO UPDATE` が外部キーの `ON UPDATE CASCADE` で子表へ波及し、子表のトリガが発火する。
#[test]
fn do_update_select_cascades_to_child_table_trigger() {
    let setup = [
        "CREATE FUNCTION recc() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO audit (tg, op, o, n) VALUES (TG_NAME, TG_OP, OLD.pid, NEW.pid); RETURN NEW; END $$",
        "CREATE TRIGGER cu AFTER UPDATE ON s.chi FOR EACH ROW EXECUTE FUNCTION recc()",
        "CREATE TABLE psrc (id BIGINT PRIMARY KEY)",
        "INSERT INTO psrc (id) VALUES (1) USING OPERATION_ID 'psrc1'",
    ];
    for (i, drop) in DROPS.iter().enumerate() {
        let got = run(
            &format!("fk{i}"),
            drop,
            &setup,
            &["INSERT INTO s.par (id) SELECT id FROM psrc ON CONFLICT (id) DO UPDATE SET id = 9 USING OPERATION_ID 'fk1'"],
            "COMMIT",
        );
        assert!(got.after[0].contains("cu,UPDATE,1,9"), "{}", got.after[0]);
    }
}

/// audit 文字列の行数。空文字列は 0 行として数える（split で数えると空でも 1 になり発火漏れを隠すため）。
fn rows(s: &str) -> usize {
    if s.is_empty() {
        0
    } else {
        s.split(';').count()
    }
}
