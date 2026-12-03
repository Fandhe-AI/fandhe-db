//! `dropped` の Tx（表・索引・ビューを DROP した明示 Tx。SQL-80・TABLE-45 の周辺。Issue #3770）の
//! `INSERT ... VALUES`（`ON CONFLICT DO UPDATE` を含む）が、トリガを事前拒否せず実行本体で発火することの結合テスト。
//!
//! 同じ DDL を autocommit で先に確定させた世界（DDL を積まない Tx）をオラクルとし、簡易・拡張クエリの結果・
//! コマンドタグ・SQLSTATE・Tx 内の観測・終端後の確定済みの状態の一致を `sql3737_common::assert_oracle_ddl` で固定する。
//! あわせて監査表の行を絶対値でも固定する。本体が別のトリガ付き表へ INSERT する連鎖形（オラクルと同じ `0A000` 拒否）と、
//! `ON CONFLICT DO UPDATE` が外部キーの参照アクションで子表へ波及し子表のトリガが発火する形も固定する。`INSERT ... SELECT`（#3771）・`UPDATE ... FROM`（#3979）・
//! `DELETE ... USING`（#3980）は事前拒否を外した。
//! `MERGE` は #3981 で受理した。`COPY`（#3773）は別 Issue の対象で、本ファイルの対象外。

use crate::sql3737_common::{assert_oracle_ddl, probe_auto, Run, PROBE_SET};
use crate::sql3737_txn_update_delete_triggers::{auto, ddl_session, new_core, tx_ok, SETUP};

/// INSERT 起点の監査用トリガ関数。行の NEW.v を記録する（SETUP 済みの `rec` は UPDATE の OLD/NEW を記録する）。
const RECINS: &str = "CREATE FUNCTION recins() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO audit (tg, op, o, n) VALUES (TG_NAME, TG_OP, NULL, NEW.v); RETURN NEW; END $$";
/// NEW.v を 100 足して返す BEFORE 用の関数（NEW の書き換え）。
const BUMP: &str = "CREATE FUNCTION bump() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN NEW.v := NEW.v + 100; RETURN NEW; END $$";

/// DROP 対象（public の表・索引・ビュー）の準備。トリガは `s.t`（SCHEMA 配下）に付ける。
const DROP_PREP: [&str; 4] = [
    "CREATE TABLE dx (k INTEGER)",
    "CREATE TABLE dw (k INTEGER)",
    "CREATE INDEX dix ON dx (k)",
    "CREATE VIEW dv AS SELECT k FROM dw",
];

const DROPS: [&str; 3] = ["DROP TABLE dx", "DROP INDEX dix", "DROP VIEW dv"];

const ROW_TRIGGERS: [&str; 4] = [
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
fn insert_values_fires_all_trigger_kinds_after_each_drop() {
    for (i, drop) in DROPS.iter().enumerate() {
        for (j, trg) in ROW_TRIGGERS.iter().enumerate() {
            let label = format!("m{i}{j}");
            let got = run(
                &label,
                drop,
                &[trg],
                &["INSERT INTO s.t (id, v, w) VALUES (10, 7, 70), (11, 8, 80) USING OPERATION_ID 'm1'"],
                "COMMIT",
            );
            // ROW は 2 行、STATEMENT は 1 行。
            let want_audit = if j < 2 { 2 } else { 1 };
            let audit = &got.after[0];
            assert_eq!(audit.split(';').count(), want_audit, "{label}: {audit}");
        }
    }
}

/// `ON CONFLICT DO UPDATE`: 衝突行は INSERT・UPDATE のトリガ、非衝突行は INSERT のトリガだけが発火する。
#[test]
fn on_conflict_do_update_fires_insert_and_update_triggers() {
    for (i, drop) in DROPS.iter().enumerate() {
        let got = run(
            &format!("cu{i}"),
            drop,
            &[
                "CREATE TRIGGER ti BEFORE INSERT ON s.t FOR EACH ROW EXECUTE FUNCTION recins()",
                "CREATE TRIGGER tu AFTER UPDATE ON s.t FOR EACH ROW EXECUTE FUNCTION rec()",
            ],
            &["INSERT INTO s.t (id, v, w) VALUES (1, 50, 0), (20, 60, 0) ON CONFLICT (id) DO UPDATE SET v = EXCLUDED.v USING OPERATION_ID 'cu1'"],
            "COMMIT",
        );
        // 監査: ti が 2 行（id=1・20）、tu が 1 行（id=1 の衝突）。
        assert_eq!(got.after[0].split(';').count(), 3, "{}", got.after[0]);
        assert!(got.after[0].contains("tu,UPDATE,1,50"), "{}", got.after[0]);
    }
}

/// NEW の書き換え・`ON CONFLICT DO NOTHING`。同じ Tx での `USING OPERATION_ID` の再送は、オラクルと同じ `25000` で Tx が `Failed` になる。
#[test]
fn before_row_rewrite_do_nothing_and_same_tx_replay() {
    let trg = ["CREATE TRIGGER tb BEFORE INSERT ON s.t FOR EACH ROW EXECUTE FUNCTION bump()"];
    let got = run(
        "rw",
        "DROP TABLE dx",
        &trg,
        &[
            "INSERT INTO s.t (id, v, w) VALUES (30, 1, 0) USING OPERATION_ID 'rw1'",
            "INSERT INTO s.t (id, v, w) VALUES (1, 9, 9) ON CONFLICT DO NOTHING USING OPERATION_ID 'rw2'",
        ],
        "COMMIT",
    );
    assert!(got.after[1].contains("30,101,0"), "{got:?}");
    assert!(got.after[1].contains("1,1,10"), "{got:?}");
    let got = run(
        "rp",
        "DROP TABLE dx",
        &trg,
        &[
            "INSERT INTO s.t (id, v, w) VALUES (30, 1, 0) USING OPERATION_ID 'rw1'",
            "INSERT INTO s.t (id, v, w) VALUES (30, 1, 0) USING OPERATION_ID 'rw1'",
        ],
        "COMMIT",
    );
    assert!(got.stmts[1].starts_with("25000"), "{got:?}");
}

/// トリガの無い表への INSERT は従来どおり通る。
#[test]
fn table_without_triggers_still_inserts() {
    let got = run(
        "nt",
        "DROP TABLE dx",
        &[],
        &["INSERT INTO s.t (id, v, w) VALUES (40, 4, 4) USING OPERATION_ID 'nt1'"],
        "COMMIT",
    );
    assert!(got.after[1].contains("40,4,4"), "{}", got.after[1]);
}

/// ROLLBACK では INSERT・監査行ともに残らない。SAVEPOINT への巻き戻しの後の積み直しもオラクルと一致する。
#[test]
fn rollback_and_savepoint_leave_no_trace() {
    let got = run(
        "rb",
        "DROP TABLE dx",
        &["CREATE TRIGGER tb AFTER INSERT ON s.t FOR EACH ROW EXECUTE FUNCTION recins()"],
        &["INSERT INTO s.t (id, v, w) VALUES (50, 5, 5) USING OPERATION_ID 'rb1'"],
        "ROLLBACK",
    );
    assert_eq!(got.after[0], "");
    let got = run(
        "sp",
        "DROP TABLE dx",
        &["CREATE TRIGGER tb AFTER INSERT ON s.t FOR EACH ROW EXECUTE FUNCTION recins()"],
        &[
            "SAVEPOINT p",
            "INSERT INTO s.t (id, v, w) VALUES (51, 5, 5) USING OPERATION_ID 'sp1'",
            "ROLLBACK TO p",
            "INSERT INTO s.t (id, v, w) VALUES (52, 6, 6) USING OPERATION_ID 'sp2'",
        ],
        "COMMIT",
    );
    assert_eq!(got.after[0].split(';').count(), 1, "{}", got.after[0]);
}

/// 失敗した INSERT（主キー重複）は Tx を `Failed` にし、部分適用（監査行）を残さない。結果はオラクルと一致する。
#[test]
fn failed_insert_leaves_no_partial_audit() {
    let got = run(
        "fl",
        "DROP TABLE dx",
        &["CREATE TRIGGER tb BEFORE INSERT ON s.t FOR EACH ROW EXECUTE FUNCTION recins()"],
        &["INSERT INTO s.t (id, v, w) VALUES (60, 1, 1), (1, 2, 2) USING OPERATION_ID 'fl1'"],
        "ROLLBACK",
    );
    assert_eq!(got.after[0], "");
}

/// 3 テナント: 未コミットの INSERT・監査行は別テナントに見えず、COMMIT の後も自テナントの行だけが増える。
#[test]
fn uncommitted_rows_are_invisible_to_other_tenants() {
    let (core, _g) = new_core("sql3770-tenants");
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
        "INSERT INTO s.t (id, v, w) VALUES (70, 7, 7) USING OPERATION_ID 'tn1'",
    );
    for tenant in ["alice", "bob", "carol"] {
        assert_eq!(probe_auto(&core, tenant, "SELECT tg FROM audit"), "");
    }
    tx_ok(&core, "alice", &mut s, &mut txn, "COMMIT");
    assert_eq!(probe_auto(&core, "alice", "SELECT tg FROM audit"), "tb");
    assert_eq!(probe_auto(&core, "bob", "SELECT tg FROM audit"), "");
    assert_eq!(probe_auto(&core, "carol", "SELECT tg FROM audit"), "");
}

/// 本体が別のトリガ付き表へ INSERT する連鎖形（`s.t` の AFTER INSERT → `s.tc` への INSERT）。エンジンはトリガ付き表への
/// 本体内 INSERT を `0A000` で拒否する。`dropped` の Tx でも DROP 確定済みの世界と同じ拒否になり、部分適用が残らない。
#[test]
// intentional: docs/design/trigger-execution-model.md
fn chained_insert_into_triggered_table_matches_oracle_rejection() {
    let setup = [
        "CREATE TABLE s.tc (id BIGINT PRIMARY KEY, v INTEGER)",
        // 本体 SQL は SCHEMA 修飾名を受理しないため、search_path 経由で `tc` を指す。
        "SET search_path = s, public",
        "CREATE FUNCTION fwd() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO tc (id, v) VALUES (NEW.id, NEW.v); RETURN NEW; END $$",
        "CREATE FUNCTION rec2() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO audit (tg, op, o, n) VALUES (TG_NAME, TG_OP, NULL, NEW.v); RETURN NEW; END $$",
        "CREATE TRIGGER c1 AFTER INSERT ON s.t FOR EACH ROW EXECUTE FUNCTION fwd()",
        "CREATE TRIGGER c2 AFTER INSERT ON s.tc FOR EACH ROW EXECUTE FUNCTION rec2()",
    ];
    for (i, drop) in DROPS.iter().enumerate() {
        let got = run(
            &format!("ch{i}"),
            drop,
            &setup,
            &["INSERT INTO s.t (id, v, w) VALUES (80, 8, 8), (81, 9, 9) USING OPERATION_ID 'ch1'"],
            "COMMIT",
        );
        // 拒否は DROP 確定済みの世界と同一（assert_oracle_ddl で確認済み）。Tx は Failed になり、監査行・本表の行は増えない。
        assert!(got.stmts[0].starts_with("0A000"), "{got:?}");
        assert_eq!(got.after[0], "", "{got:?}");
        assert_eq!(got.after[1], "1,1,10;2,2,20;3,3,30", "{got:?}");
    }
}

/// `ON CONFLICT DO UPDATE` の UPDATE が外部キーの `ON UPDATE CASCADE` で子表へ波及し、子表のトリガが発火する。
#[test]
fn do_update_cascades_to_child_table_trigger() {
    let setup = [
        "CREATE FUNCTION recc() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO audit (tg, op, o, n) VALUES (TG_NAME, TG_OP, OLD.pid, NEW.pid); RETURN NEW; END $$",
        "CREATE TRIGGER cu AFTER UPDATE ON s.chi FOR EACH ROW EXECUTE FUNCTION recc()",
    ];
    for (i, drop) in DROPS.iter().enumerate() {
        let got = run(
            &format!("fk{i}"),
            drop,
            &setup,
            &["INSERT INTO s.par (id) VALUES (1) ON CONFLICT (id) DO UPDATE SET id = 9 USING OPERATION_ID 'fk1'"],
            "COMMIT",
        );
        // 子表の UPDATE トリガが 1 行分（pid 1 → 9）発火する。
        assert!(got.after[0].contains("cu,UPDATE,1,9"), "{}", got.after[0]);
    }
}
