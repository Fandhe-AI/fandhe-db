//! DDL を積んだ Tx の `UPDATE`・`DELETE` の、外部キーの波及（循環・自己参照・複数段・失敗時の `Failed`）、本体が読む
//! 表の DDL（列の削除・型変更・同じ Tx で作った表）、`UPDATE OF` に同じ Tx で足した列を指す形の到達性、
//! NOT NULL の延期、残る拒否の固定文言（対象の有無・名前で変わらない）、閉じたままの形、拡張クエリの Describe・
//! `EXPLAIN ANALYZE`・`USING OPERATION_ID` を固定する結合テスト（Issue #3737。SQL-80・TABLE-45 のポインタ。設計記録:
//! `docs/design/explicit-transaction.md` の「#3737 の実装記録」）。各ケースは「同じ DDL を autocommit で先に確定させた
//! 世界の、DDL を積んでいない Tx」（オラクル）と一致させ、あわせて絶対値を固定する。

use engine::sql::transaction::TransactionStatus;
use std::sync::Arc;

use crate::sql3737_common::{
    assert_oracle, assert_oracle_ddl, brief, probe_auto, with_world, Ddl, PROBE_SET,
};
use crate::sql3737_txn_update_delete_triggers::{auto, ctx, ddl_session, trigger, tx, tx_ok};

const REC_ID: &str = "CREATE FUNCTION recid() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO audit (tg, op, o, n) VALUES (TG_NAME, TG_OP, OLD.id, NULL); RETURN NULL; END $$";
const RD: &str = "CREATE FUNCTION rd() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO audit (tg, op, o, n, z) VALUES (TG_NAME, TG_OP, NULL, 1, 7); RETURN NEW; END $$";
const AUDIT_O: &str = "SELECT tg, op, o, n FROM audit ORDER BY o, tg";

fn strs(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

fn refs(v: &[String]) -> Vec<&str> {
    v.iter().map(String::as_str).collect()
}

/// B1: 外部キーの波及先の行トリガ。循環（SET NULL 同士）・自己参照の CASCADE DELETE の連鎖（AFTER DELETE ROW が
/// 連鎖した行数ぶん）を、オラクル一致と絶対値で固定する。
#[test]
fn referential_cycles_and_self_cascade_fire_child_row_triggers() {
    let cycle = strs(&[
        "CREATE TABLE s.ca (id BIGINT PRIMARY KEY, b BIGINT)",
        "CREATE TABLE s.cb (id BIGINT PRIMARY KEY, a BIGINT REFERENCES s.ca ON DELETE SET NULL)",
        "INSERT INTO s.ca (id, b) VALUES (1, NULL) USING OPERATION_ID 'ca1'",
        "INSERT INTO s.cb (id, a) VALUES (1, 1) USING OPERATION_ID 'cb1'",
        "ALTER TABLE s.ca ADD CONSTRAINT fk_b FOREIGN KEY (b) REFERENCES s.cb ON DELETE SET NULL",
        "UPDATE s.ca SET b = 1 WHERE id = 1",
        REC_ID,
        &trigger("t_cb", "AFTER UPDATE", "s.cb", "ROW", "recid"),
        &trigger("t_ca", "AFTER UPDATE", "s.ca", "ROW", "recid"),
    ]);
    let chain = strs(&[
        "CREATE TABLE s.e (id BIGINT PRIMARY KEY, boss BIGINT REFERENCES s.e ON DELETE CASCADE)",
        "INSERT INTO s.e (id, boss) VALUES (1, NULL) USING OPERATION_ID 'e1'",
        "INSERT INTO s.e (id, boss) VALUES (2, 1) USING OPERATION_ID 'e2'",
        "INSERT INTO s.e (id, boss) VALUES (3, 2) USING OPERATION_ID 'e3'",
        "INSERT INTO s.e (id, boss) VALUES (4, 3) USING OPERATION_ID 'e4'",
        REC_ID,
        &trigger("t_e", "AFTER DELETE", "s.e", "ROW", "recid"),
    ]);
    let probes = [
        AUDIT_O,
        "SELECT id, a FROM s.cb ORDER BY id",
        "SELECT id, b FROM s.ca ORDER BY id",
    ];
    // 循環: ca の行の削除で cb.a が SET NULL（cb の UPDATE トリガ）、cb の行の削除で ca.b が SET NULL（ca の UPDATE
    // トリガ）。互いに連鎖し続けず、1 件ずつ発火して止まる。
    let got = assert_oracle(
        "cycle-delete-ca",
        &refs(&cycle),
        &["DELETE FROM s.ca WHERE id = 1"],
        &probes,
        "ROLLBACK",
    );
    assert_eq!(got.stmts, ["DELETE 1 [InTransaction]"]);
    assert_eq!(got.probes, ["t_cb,UPDATE,1,NULL", "1,NULL", ""]);
    let got = assert_oracle(
        "cycle-delete-cb",
        &refs(&cycle),
        &["DELETE FROM s.cb WHERE id = 1"],
        &probes,
        "ROLLBACK",
    );
    assert_eq!(got.stmts, ["DELETE 1 [InTransaction]"]);
    assert_eq!(got.probes, ["t_ca,UPDATE,1,NULL", "", "1,NULL"]);
    // 自己参照の CASCADE DELETE: 1 → 2 → 3 → 4 の連鎖で、AFTER DELETE ROW が 4 行ぶん発火する。タグは起点の 1 行。
    let got = assert_oracle(
        "self-cascade",
        &refs(&chain),
        &["DELETE FROM s.e WHERE id = 1"],
        &[AUDIT_O, "SELECT id FROM s.e ORDER BY id"],
        "ROLLBACK",
    );
    assert_eq!(got.stmts, ["DELETE 1 [InTransaction]"]);
    assert_eq!(
        got.probes,
        [
            "t_e,DELETE,1,NULL;t_e,DELETE,2,NULL;t_e,DELETE,3,NULL;t_e,DELETE,4,NULL",
            ""
        ]
    );
    // 途中の行からの連鎖: 3 → 4 の 2 行。
    let got = assert_oracle(
        "self-cascade-mid",
        &refs(&chain),
        &["DELETE FROM s.e WHERE id = 3"],
        &[AUDIT_O, "SELECT id FROM s.e ORDER BY id"],
        "COMMIT",
    );
    assert_eq!(got.probes[0], "t_e,DELETE,3,NULL;t_e,DELETE,4,NULL");
    assert_eq!(got.probes[1], "1;2");
    assert_eq!(got.after, got.probes);
}

/// B1: 子表の `FOR EACH STATEMENT` トリガは、波及する起点の文を固定文言の `0A000` で拒否し、Tx は `Failed`。
/// 書き込みの前に拒否されるため部分適用はなく、続く文は `25P02`、`ROLLBACK TO` で復帰できる（両世界で一致）。
// intentional: docs/design/trigger-execution-model.md
#[test]
fn statement_trigger_on_a_referential_child_fails_the_tx_without_partial_effects() {
    let extra = strs(&[
        "CREATE TABLE s.p (id BIGINT PRIMARY KEY)",
        "CREATE TABLE s.c (id BIGINT PRIMARY KEY, pid BIGINT REFERENCES s.p ON DELETE CASCADE ON UPDATE CASCADE)",
        "INSERT INTO s.p (id) VALUES (1) USING OPERATION_ID 'p1'",
        "INSERT INTO s.c (id, pid) VALUES (1, 1) USING OPERATION_ID 'c1'",
        REC_ID,
        "CREATE FUNCTION recs2() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO audit (tg, op, o, n) VALUES (TG_NAME, TG_OP, NULL, NULL); RETURN NULL; END $$",
        "CREATE TRIGGER g_stmt AFTER DELETE ON s.c FOR EACH STATEMENT EXECUTE FUNCTION recs2()",
    ]);
    let stmts = [
        "SAVEPOINT sp",
        "DELETE FROM s.p WHERE id = 1",
        "SELECT id FROM s.p",
        "ROLLBACK TO sp",
        "DELETE FROM s.p WHERE id = 99",
        "ROLLBACK TO sp",
        "UPDATE s.p SET id = 2 WHERE id = 1",
    ];
    let got = assert_oracle(
        "child-statement",
        &refs(&extra),
        &stmts,
        &[
            AUDIT_O,
            "SELECT id FROM s.p ORDER BY id",
            "SELECT id FROM s.c ORDER BY id",
        ],
        "ROLLBACK",
    );
    assert!(
        got.stmts[1].starts_with("0A000:") && got.stmts[1].ends_with("[Failed]"),
        "{:?}",
        got.stmts
    );
    assert!(got.stmts[2].starts_with("25P02:"), "{:?}", got.stmts);
    assert!(got.stmts[3].ends_with("[InTransaction]"), "{:?}", got.stmts);
    // 0 行の起点（id = 99）でも、計画の段で同じ固定文言の拒否になる（対象の有無で変わらない）。UPDATE の連鎖は
    // DELETE の文トリガに関係しないので通る。
    assert_eq!(got.stmts[4], got.stmts[1]);
    assert!(got.stmts[5].ends_with("[InTransaction]"));
    assert_eq!(got.stmts[6], "UPDATE 1 [InTransaction]");
    assert_eq!(got.probes, ["", "2", "1"]);
}

/// B2: 本体が読む表の DDL。DROP COLUMN の後に本体が旧列を参照すると `42703`（古い定義で通さない）、列の型変更の後は
/// 新しい型で書き込み、同じ Tx で作った表へ本体が書ける。いずれもオラクルと一致し、Failed・巻き戻しも一致する。
#[test]
fn trigger_body_follows_dropped_retyped_and_created_tables() {
    let with_z = strs(&[
        "ALTER TABLE audit ADD COLUMN z INTEGER",
        RD,
        "CREATE TRIGGER a_rd AFTER UPDATE ON s.t FOR EACH ROW EXECUTE FUNCTION rd()",
        "CREATE TRIGGER b_rd AFTER DELETE ON s.t FOR EACH ROW EXECUTE FUNCTION rd()",
    ]);
    // DROP COLUMN: 旧列 z を書く本体は 42703。
    for (label, stmt) in [
        ("drop-col-update", "UPDATE s.t SET v = 10 WHERE id = 1"),
        ("drop-col-delete", "DELETE FROM s.t WHERE id = 1"),
    ] {
        let got = assert_oracle_ddl(
            label,
            &["ALTER TABLE audit DROP COLUMN z"],
            &refs(&with_z),
            &[stmt],
            &PROBE_SET,
            "ROLLBACK",
        );
        assert!(
            got.stmts[0].starts_with("42703:") && got.stmts[0].ends_with("[Failed]"),
            "{label}: {:?}",
            got.stmts
        );
        // 失敗した文の効果はなく、ROLLBACK の後は元の行のまま。
        assert_eq!(got.after[1], "1,1,10;2,2,20;3,3,30", "{label}");
        assert_eq!(got.after[0], "", "{label}");
    }
    // 型変更: audit.n を TEXT へ。整数を書く本体は変換して通る（結果はオラクルと一致）。
    let rec = strs(&[&trigger("a_rec", "AFTER UPDATE", "s.t", "ROW", "rec")]);
    let got = assert_oracle_ddl(
        "retype",
        &["ALTER TABLE audit ALTER COLUMN n TYPE TEXT"],
        &refs(&rec),
        &["UPDATE s.t SET v = 10 WHERE id = 1"],
        &["SELECT tg, op, o, n FROM audit ORDER BY tg"],
        "COMMIT",
    );
    assert!(
        got.stmts[0].starts_with("22000:") && got.stmts[0].ends_with("[Failed]"),
        "{:?}",
        got.stmts
    );
    assert_eq!(got.after, [""]);
    // 互換な型への変更（INTEGER → BIGINT）は新しい型のまま書き込めて、確定した後も値が残る。
    let got = assert_oracle_ddl(
        "retype-compatible",
        &["ALTER TABLE audit ALTER COLUMN n TYPE BIGINT"],
        &refs(&rec),
        &["UPDATE s.t SET v = 10 WHERE id = 1"],
        &["SELECT tg, op, o, n FROM audit ORDER BY tg"],
        "COMMIT",
    );
    assert_eq!(got.stmts, ["UPDATE 1 [InTransaction]"]);
    assert_eq!(got.probes, ["a_rec,UPDATE,1,10"]);
    assert_eq!(got.after, got.probes);
    // 同じ Tx で作った表へ本体が書く。
    let wn = strs(&[
        "CREATE FUNCTION wn() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO audit2 (tg, op) VALUES (TG_NAME, TG_OP); RETURN NULL; END $$",
        "CREATE TRIGGER a_wn AFTER UPDATE ON s.t FOR EACH ROW EXECUTE FUNCTION wn()",
        "CREATE TRIGGER b_wn AFTER DELETE ON s.t FOR EACH ROW EXECUTE FUNCTION wn()",
    ]);
    for (stmt, want_stmt, want_row) in [
        (
            "UPDATE s.t SET v = 10 WHERE id <= 2",
            "UPDATE 2 [InTransaction]",
            "a_wn,UPDATE;a_wn,UPDATE",
        ),
        (
            "DELETE FROM s.t WHERE id = 3",
            "DELETE 1 [InTransaction]",
            "b_wn,DELETE",
        ),
    ] {
        let got = assert_oracle_ddl(
            "created-table",
            &["CREATE TABLE audit2 (tg TEXT, op TEXT)"],
            &refs(&wn),
            &[stmt],
            &["SELECT tg, op FROM audit2 ORDER BY tg, op"],
            "COMMIT",
        );
        assert_eq!(got.stmts, [want_stmt], "{stmt}");
        assert_eq!(got.probes, [want_row], "{stmt}");
        assert_eq!(got.after, got.probes, "{stmt}");
    }
}

/// B2: `UPDATE OF` に同じ Tx で追加した列を指す形は到達できない。SCHEMA 配下の表の `ADD COLUMN` は Issue #3747 で Tx 内でも
/// 受理され、その後の `CREATE TRIGGER` は固定文言の `0A000`。追加前の列を指す `CREATE TRIGGER ... UPDATE OF q` は `42703`（autocommit でも同じ）。
// tracked: #3699
#[test]
fn update_of_a_column_added_in_the_same_tx_is_unreachable() {
    let alter = "ALTER TABLE s.t ADD COLUMN q INTEGER";
    let trg = "CREATE TRIGGER a_of AFTER UPDATE OF q ON s.t FOR EACH ROW EXECUTE FUNCTION rec()";
    let in_tx = with_world("updof", Ddl::Never, &[], |core, s, txn| {
        let a = tx(core, "alice", s, txn, alter);
        let a_trg = tx(core, "alice", s, txn, trg);
        let st = txn.status();
        tx_ok(core, "alice", s, txn, "ROLLBACK");
        let mut txn2 = core.new_session_transaction();
        tx_ok(core, "alice", s, &mut txn2, "BEGIN");
        let t = tx(core, "alice", s, &mut txn2, trg);
        (brief(&a), st, brief(&t), brief(&a_trg))
    });
    // Issue #3747: SCHEMA 配下の表の `ADD COLUMN` は Tx 内で受理され、その直後の SCHEMA 配下の表への
    // `CREATE TRIGGER` は固定文言の `0A000`（Tx は `Failed`）。
    assert!(in_tx.0.starts_with("AlterTable("), "{}", in_tx.0);
    assert!(in_tx.3.starts_with("0A000:"), "{}", in_tx.3);
    assert_eq!(in_tx.1, TransactionStatus::Failed);
    assert!(in_tx.2.starts_with("42703:"), "{}", in_tx.2);
    // autocommit でも、列が無いうちは同じ 42703。
    let (core, _g) = crate::sql3737_txn_update_delete_triggers::new_core("sql3737-updof-auto");
    let mut s = ddl_session();
    for q in crate::sql3737_txn_update_delete_triggers::SETUP {
        auto(&core, "alice", &mut s, q);
    }
    let r = core.execute_sql_in_session(&ctx("alice"), &mut s, trg);
    assert_eq!(brief(&r), in_tx.2);
}

/// B5: NOT NULL の延期（BEFORE ROW が NULL を補正する形）。補正する列は成功して値が `x = 5` になり、別のエラーで
/// 通ったのではないことを値で固定する。補正しない列は `23502` のまま。
#[test]
fn not_null_deferral_succeeds_with_the_corrected_value() {
    let fix = strs(&[
        "CREATE TABLE s.nn (id BIGINT PRIMARY KEY, x INTEGER NOT NULL, y INTEGER NOT NULL)",
        "INSERT INTO s.nn (id, x, y) VALUES (1, 1, 1) USING OPERATION_ID 'nn1'",
        "CREATE FUNCTION fixnn() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN IF NEW.x IS NULL THEN NEW.x := 5; END IF; RETURN NEW; END $$",
        "CREATE TRIGGER a_fix BEFORE UPDATE OF x ON s.nn FOR EACH ROW EXECUTE FUNCTION fixnn()",
    ]);
    let probe = ["SELECT id, x, y FROM s.nn ORDER BY id"];
    let got = assert_oracle(
        "nn-ok",
        &refs(&fix),
        &["UPDATE s.nn SET x = NULL WHERE id = 1"],
        &probe,
        "COMMIT",
    );
    assert_eq!(got.stmts, ["UPDATE 1 [InTransaction]"]);
    assert_eq!(got.probes, ["1,5,1"]);
    assert_eq!(got.after, ["1,5,1"]);
    let got = assert_oracle(
        "nn-bad",
        &refs(&fix),
        &["UPDATE s.nn SET y = NULL WHERE id = 1"],
        &probe,
        "ROLLBACK",
    );
    assert!(
        got.stmts[0].starts_with("23502:") && got.stmts[0].ends_with("[Failed]"),
        "{:?}",
        got.stmts
    );
    assert_eq!(got.after, ["1,1,1"]);
}

/// B8: 拡張クエリの Describe（`RETURNING` の列名・型）は DDL 済みの Tx でオラクルと一致し、`RETURNING` なしは行を
/// 返さない形（`None`）。
#[test]
fn describe_of_update_delete_returning_after_ddl_matches_the_oracle() {
    let extra = strs(&[&trigger("a_rec", "AFTER UPDATE", "s.t", "ROW", "rec")]);
    let forms = [
        "UPDATE s.t SET v = 1 WHERE id = 1 RETURNING id, v, w",
        "DELETE FROM s.t WHERE id = 2 RETURNING id, w",
        "UPDATE s.t SET v = 1 WHERE id = 1",
        "DELETE FROM s.t WHERE id = 2",
    ];
    let describe = |ddl: Ddl| -> Vec<String> {
        with_world("describe", ddl, &refs(&extra), |core, s, txn| {
            forms
                .iter()
                .map(|sql| {
                    let prepared = Arc::new(
                        core.parse_sql_prepared_with_declared_in_txn(s, txn, sql, &[])
                            .expect("parse"),
                    );
                    let refreshed = core
                        .refresh_prepared_in_txn(s, txn, &prepared)
                        .expect("refresh");
                    let parsed = core
                        .bind_refreshed_in_txn(s, txn, &refreshed, &[])
                        .expect("bind");
                    format!("{:?}", core.describe_parsed_in_txn(s, txn, &parsed))
                })
                .collect()
        })
    };
    let got = describe(Ddl::InTx);
    assert_eq!(got, describe(Ddl::Committed));
    assert!(
        got[0].contains("id") && got[0].contains("v") && got[0].contains("w"),
        "{}",
        got[0]
    );
    assert!(
        got[1].contains("id") && got[1].contains("w") && !got[1].contains("\"v\""),
        "{}",
        got[1]
    );
    assert_eq!(got[2], "Ok(None)");
    assert_eq!(got[3], "Ok(None)");
}

const ANALYZE: &str = "EXPLAIN (ANALYZE, TIMING OFF, SUMMARY OFF)";

/// B8: `EXPLAIN ANALYZE UPDATE／DELETE` の失敗（本体の `23505`）は Tx を `Failed` にして効果を残さず、成功した
/// `EXPLAIN ANALYZE` の効果は `ROLLBACK TO` で巻き戻る（SAVEPOINT の前の状態に戻る）。オラクル一致と絶対値。
#[test]
fn explain_analyze_failure_and_rollback_to_restore_the_state() {
    let mut extra = strs(&[
        "CREATE TABLE uq (k INTEGER PRIMARY KEY)",
        "INSERT INTO uq (k) VALUES (1) USING OPERATION_ID 'uq1'",
        "CREATE FUNCTION bad() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO uq (k) VALUES (1); RETURN NEW; END $$",
    ]);
    extra.push(trigger("a_rec", "AFTER UPDATE", "s.t", "ROW", "rec"));
    extra.push(trigger("b_rec", "AFTER DELETE", "s.t", "ROW", "rec"));
    extra.push(
        "CREATE TRIGGER c_bad AFTER UPDATE ON s.t FOR EACH ROW WHEN (NEW.id = 3) EXECUTE FUNCTION bad()"
            .to_string(),
    );
    let ok_update = format!("{ANALYZE} UPDATE s.t SET v = 9 WHERE id = 1");
    let bad_update = format!("{ANALYZE} UPDATE s.t SET v = 9 WHERE id >= 2");
    let ok_delete = format!("{ANALYZE} DELETE FROM s.t WHERE id = 2");
    let stmts = [
        "SAVEPOINT sp",
        ok_update.as_str(),
        "ROLLBACK TO sp",
        bad_update.as_str(),
        "ROLLBACK TO sp",
        ok_delete.as_str(),
        "ROLLBACK TO sp",
        ok_update.as_str(),
    ];
    let got = assert_oracle(
        "explain-analyze",
        &refs(&extra),
        &stmts,
        &PROBE_SET,
        "COMMIT",
    );
    assert!(
        got.stmts[1].ends_with("[InTransaction]") && !got.stmts[1].starts_with("23"),
        "{:?}",
        got.stmts
    );
    assert!(
        got.stmts[3].starts_with("23505:") && got.stmts[3].ends_with("[Failed]"),
        "{:?}",
        got.stmts
    );
    assert!(got.stmts[4].ends_with("[InTransaction]"));
    // 最後の成功した EXPLAIN ANALYZE UPDATE（id = 1）の効果だけが残る。
    assert_eq!(got.probes[1], "1,9,10;2,2,20;3,3,30");
    assert_eq!(got.probes[0], "a_rec,UPDATE,1,9");
    assert_eq!(got.after, got.probes);
}

/// B9: `USING OPERATION_ID` つきの `UPDATE`・`DELETE`。DDL 済みの Tx でも受理され発火する。同じ Tx 内の再送は固定の
/// `25000` で Tx は `Failed`、COMMIT の後の再送（autocommit・別の Tx）は `23505` の再送検出で、二重に発火しない
/// （監査表の行数が増えない）。オラクルと一致する。
#[test]
fn operation_id_retry_does_not_fire_triggers_twice() {
    for (label, first, ev) in [
        (
            "update",
            "UPDATE s.t SET v = 9 WHERE id = 1 USING OPERATION_ID 'u1'",
            "UPDATE",
        ),
        (
            "delete",
            "DELETE FROM s.t WHERE id = 2 USING OPERATION_ID 'u1'",
            "DELETE",
        ),
    ] {
        let extra = strs(&[&trigger(
            "a_rec",
            &format!("AFTER {ev}"),
            "s.t",
            "ROW",
            "rec",
        )]);
        let mut seen: Vec<Vec<String>> = Vec::new();
        for ddl in [Ddl::InTx, Ddl::Committed] {
            seen.push(with_world(label, ddl, &refs(&extra), |core, s, txn| {
                let mut out = Vec::new();
                let first_r = tx(core, "alice", s, txn, first);
                out.push(format!("{} [{:?}]", brief(&first_r), txn.status()));
                tx_ok(core, "alice", s, txn, "SAVEPOINT sp");
                let again = tx(core, "alice", s, txn, first);
                out.push(format!("{} [{:?}]", brief(&again), txn.status()));
                tx_ok(core, "alice", s, txn, "ROLLBACK TO sp");
                out.push(crate::sql3737_common::probe_in_tx(
                    core,
                    s,
                    txn,
                    "SELECT tg FROM audit",
                ));
                tx_ok(core, "alice", s, txn, "COMMIT");
                let mut a = ddl_session();
                let r = core.execute_sql_in_session(&ctx("alice"), &mut a, first);
                out.push(brief(&r));
                out.push(probe_auto(core, "alice", "SELECT tg FROM audit"));
                let mut txn2 = core.new_session_transaction();
                tx_ok(core, "alice", &mut a, &mut txn2, "BEGIN");
                let r = tx(core, "alice", &mut a, &mut txn2, first);
                out.push(brief(&r));
                tx_ok(core, "alice", &mut a, &mut txn2, "ROLLBACK");
                out
            }));
        }
        assert_eq!(seen[0], seen[1], "{label}");
        let want_first = if ev == "UPDATE" {
            "UPDATE 1"
        } else {
            "DELETE 1"
        };
        assert_eq!(
            seen[0][0],
            format!("{want_first} [InTransaction]"),
            "{label}"
        );
        assert!(
            seen[0][1].starts_with("25000:") && seen[0][1].ends_with("[Failed]"),
            "{label}: {}",
            seen[0][1]
        );
        assert_eq!(seen[0][2], "a_rec", "{label}: fired once");
        assert!(seen[0][3].starts_with("23505:"), "{label}: {}", seen[0][3]);
        assert_eq!(
            seen[0][4], "a_rec",
            "{label}: no second firing after the replayed id"
        );
        assert!(seen[0][5].starts_with("23505:"), "{label}: {}", seen[0][5]);
    }
}
