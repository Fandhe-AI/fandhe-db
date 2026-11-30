//! DDL を積んだ Tx の `UPDATE`・`DELETE` の発火の意味（名前順・BEFORE ROW の取り消し・NEW の書き換えと `RETURNING`・
//! `WHEN`）を、同じ DDL を autocommit で先に確定させた世界の Tx（オラクル）との一致と絶対値の両方で固定する
//! 結合テスト（Issue #3737。SQL-80・TABLE-45 のポインタ。設計記録: `docs/design/explicit-transaction.md` の
//! 「#3737 の実装記録」）。入口は `sql3737_common.rs` の `assert_oracle`（簡易・拡張クエリの両方）。

use crate::sql3737_common::{assert_oracle, PROBE_SET};
use crate::sql3737_txn_update_delete_triggers::trigger;

const SEQ_ROW: &str = "CREATE FUNCTION seqrec() RETURNS trigger LANGUAGE plpgsql AS $$ DECLARE c BIGINT; BEGIN SELECT COUNT(*) INTO c FROM audit; INSERT INTO audit (tg, op, o, n) VALUES (TG_NAME, TG_OP, c, NULL); IF TG_OP = 'DELETE' THEN RETURN OLD; END IF; RETURN NEW; END $$";
const SEQ_STMT: &str = "CREATE FUNCTION seqs() RETURNS trigger LANGUAGE plpgsql AS $$ DECLARE c BIGINT; BEGIN SELECT COUNT(*) INTO c FROM audit; INSERT INTO audit (tg, op, o, n) VALUES (TG_NAME, TG_OP, c, NULL); RETURN NULL; END $$";
const ADD_ONE: &str = "CREATE FUNCTION addone() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN NEW.w := NEW.w + 1; RETURN NEW; END $$";
const DOUBLE: &str = "CREATE FUNCTION dbl() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN NEW.w := NEW.w * 2; RETURN NEW; END $$";
const SKIP_ALL: &str = "CREATE FUNCTION skip_all() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO audit (tg, op, o, n) VALUES (TG_NAME, TG_OP, OLD.v, NULL); RETURN NULL; END $$";
const SKIP_TWO: &str = "CREATE FUNCTION skip_two() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN IF OLD.id = 2 THEN RETURN NULL; END IF; IF TG_OP = 'DELETE' THEN RETURN OLD; END IF; RETURN NEW; END $$";
const REWRITE: &str = "CREATE FUNCTION rewrite() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN NEW.w := NEW.w + 100; NEW.v := NEW.v * 10; RETURN NEW; END $$";

/// 1 件の表駆動ケース。`probes` は観測する SELECT、`want_stmts`・`want_probes` は絶対値（オラクル一致に加えて固定）。
struct Case {
    label: &'static str,
    extra: Vec<String>,
    stmts: Vec<&'static str>,
    probes: Vec<&'static str>,
    want_stmts: Vec<&'static str>,
    want_probes: Vec<&'static str>,
}

fn run(case: Case) {
    let extra: Vec<&str> = case.extra.iter().map(String::as_str).collect();
    let got = assert_oracle(case.label, &extra, &case.stmts, &case.probes, "ROLLBACK");
    assert_eq!(got.stmts, case.want_stmts, "{}: statements", case.label);
    assert_eq!(got.probes, case.want_probes, "{}: probes", case.label);
}

const SEQ_PROBE: &str = "SELECT tg, o FROM audit ORDER BY o";

/// A1: 同じイベントの複数トリガは名前順に発火する（作成順と逆の名前で作る）。発火順は連番つき監査
/// （`seqrec` が書く時点の監査行数）と、2 本目が 1 本目の NEW の書き換え結果を受ける形で観測し、`ORDER BY` に
/// 頼らない。BEFORE・AFTER × ROW・STATEMENT × UPDATE・DELETE。
#[test]
fn triggers_fire_in_name_order_not_creation_order() {
    let rows = |ev: &str| {
        vec![
            SEQ_ROW.to_string(),
            trigger("z_second", ev, "s.t", "ROW", "seqrec"),
            trigger("a_first", ev, "s.t", "ROW", "seqrec"),
        ]
    };
    let stmts = |ev: &str| {
        vec![
            SEQ_STMT.to_string(),
            trigger("z_second", ev, "s.t", "STATEMENT", "seqs"),
            trigger("a_first", ev, "s.t", "STATEMENT", "seqs"),
        ]
    };
    for case in [
        Case {
            label: "name-order-before-row-delete",
            extra: rows("BEFORE DELETE"),
            stmts: vec!["DELETE FROM s.t WHERE id = 1"],
            probes: vec![SEQ_PROBE],
            want_stmts: vec!["DELETE 1 [InTransaction]"],
            want_probes: vec!["a_first,0;z_second,1"],
        },
        Case {
            label: "name-order-after-row-delete",
            extra: rows("AFTER DELETE"),
            stmts: vec!["DELETE FROM s.t WHERE id = 1"],
            probes: vec![SEQ_PROBE],
            want_stmts: vec!["DELETE 1 [InTransaction]"],
            want_probes: vec!["a_first,0;z_second,1"],
        },
        Case {
            label: "name-order-before-row-update-two-rows",
            extra: rows("BEFORE UPDATE"),
            stmts: vec!["UPDATE s.t SET v = v + 10 WHERE id <= 2"],
            probes: vec![SEQ_PROBE],
            want_stmts: vec!["UPDATE 2 [InTransaction]"],
            want_probes: vec!["a_first,0;z_second,1;a_first,2;z_second,3"],
        },
        Case {
            label: "name-order-after-row-update",
            extra: rows("AFTER UPDATE"),
            stmts: vec!["UPDATE s.t SET v = v + 10 WHERE id = 1"],
            probes: vec![SEQ_PROBE],
            want_stmts: vec!["UPDATE 1 [InTransaction]"],
            want_probes: vec!["a_first,0;z_second,1"],
        },
        Case {
            label: "name-order-before-statement-delete",
            extra: stmts("BEFORE DELETE"),
            stmts: vec!["DELETE FROM s.t WHERE id = 1"],
            probes: vec![SEQ_PROBE],
            want_stmts: vec!["DELETE 1 [InTransaction]"],
            want_probes: vec!["a_first,0;z_second,1"],
        },
        Case {
            label: "name-order-after-statement-update",
            extra: stmts("AFTER UPDATE"),
            stmts: vec!["UPDATE s.t SET v = v + 10 WHERE id = 1"],
            probes: vec![SEQ_PROBE],
            want_stmts: vec!["UPDATE 1 [InTransaction]"],
            want_probes: vec!["a_first,0;z_second,1"],
        },
        // 2 本目が 1 本目の NEW の書き換え結果を受ける: ((10 + 1) * 2) = 22（逆順なら 10 * 2 + 1 = 21）。
        Case {
            label: "name-order-new-rewrite-chain",
            extra: vec![
                ADD_ONE.to_string(),
                DOUBLE.to_string(),
                trigger("z_second", "BEFORE UPDATE", "s.t", "ROW", "dbl"),
                trigger("a_first", "BEFORE UPDATE", "s.t", "ROW", "addone"),
            ],
            stmts: vec!["UPDATE s.t SET v = 7 WHERE id = 1 RETURNING id, v, w"],
            probes: vec!["SELECT id, v, w FROM s.t ORDER BY id"],
            want_stmts: vec!["RETURNING Update 1 [1,7,22] [InTransaction]"],
            want_probes: vec!["1,7,22;2,2,20;3,3,30"],
        },
    ] {
        run(case);
    }
}

/// A2: BEFORE ROW が `RETURN NULL` した行は更新・削除されず、その行の AFTER ROW は発火せず、件数に数えず、
/// `RETURNING` にも出ない。全行取り消し・一部取り消し × UPDATE・DELETE。
#[test]
fn before_row_return_null_skips_the_row_and_its_after_triggers() {
    let setup = |ev: &str, func: &str| {
        vec![
            SKIP_ALL.to_string(),
            SKIP_TWO.to_string(),
            trigger("a_skip", &format!("BEFORE {ev}"), "s.t", "ROW", func),
            trigger("b_after", &format!("AFTER {ev}"), "s.t", "ROW", "rec"),
        ]
    };
    let before_all = "a_skip,UPDATE,1,NULL;a_skip,UPDATE,2,NULL;a_skip,UPDATE,3,NULL";
    for case in [
        Case {
            label: "skip-all-update",
            extra: setup("UPDATE", "skip_all"),
            stmts: vec!["UPDATE s.t SET v = v + 10"],
            probes: vec![PROBE_SET[0], PROBE_SET[1]],
            want_stmts: vec!["UPDATE 0 [InTransaction]"],
            want_probes: vec![before_all, "1,1,10;2,2,20;3,3,30"],
        },
        Case {
            label: "skip-all-update-returning",
            extra: setup("UPDATE", "skip_all"),
            stmts: vec!["UPDATE s.t SET v = v + 10 RETURNING id, v"],
            probes: vec![PROBE_SET[0], PROBE_SET[1]],
            want_stmts: vec!["RETURNING Update 0 [] [InTransaction]"],
            want_probes: vec![before_all, "1,1,10;2,2,20;3,3,30"],
        },
        Case {
            label: "skip-one-update",
            extra: setup("UPDATE", "skip_two"),
            stmts: vec!["UPDATE s.t SET v = v + 10"],
            probes: vec![PROBE_SET[0], PROBE_SET[1]],
            want_stmts: vec!["UPDATE 2 [InTransaction]"],
            want_probes: vec![
                "b_after,UPDATE,1,11;b_after,UPDATE,3,13",
                "1,11,10;2,2,20;3,13,30",
            ],
        },
        Case {
            label: "skip-one-update-returning",
            extra: setup("UPDATE", "skip_two"),
            stmts: vec!["UPDATE s.t SET v = v + 10 RETURNING id, v"],
            probes: vec![PROBE_SET[1]],
            want_stmts: vec!["RETURNING Update 2 [1,11;3,13] [InTransaction]"],
            want_probes: vec!["1,11,10;2,2,20;3,13,30"],
        },
        Case {
            label: "skip-all-delete",
            extra: setup("DELETE", "skip_all"),
            stmts: vec!["DELETE FROM s.t"],
            probes: vec![PROBE_SET[0], PROBE_SET[1]],
            want_stmts: vec!["DELETE 0 [InTransaction]"],
            want_probes: vec![
                "a_skip,DELETE,1,NULL;a_skip,DELETE,2,NULL;a_skip,DELETE,3,NULL",
                "1,1,10;2,2,20;3,3,30",
            ],
        },
        Case {
            label: "skip-all-delete-returning",
            extra: setup("DELETE", "skip_all"),
            stmts: vec!["DELETE FROM s.t RETURNING id, v"],
            probes: vec![PROBE_SET[1]],
            want_stmts: vec!["RETURNING Delete 0 [] [InTransaction]"],
            want_probes: vec!["1,1,10;2,2,20;3,3,30"],
        },
        Case {
            label: "skip-one-delete",
            extra: setup("DELETE", "skip_two"),
            stmts: vec!["DELETE FROM s.t"],
            probes: vec![PROBE_SET[0], PROBE_SET[1]],
            want_stmts: vec!["DELETE 2 [InTransaction]"],
            want_probes: vec!["b_after,DELETE,1,NULL;b_after,DELETE,3,NULL", "2,2,20"],
        },
    ] {
        run(case);
    }
}

/// A3: BEFORE ROW が書き換えた NEW（`v`・`w` の 2 列）が行・`RETURNING` の両方に絶対値で現れる。`WHEN` は
/// UPDATE の NEW・OLD と DELETE の OLD で評価され、満たさない行は発火しない。DELETE の `RETURNING` は削除した行の値。
#[test]
fn new_rewrite_returning_and_when_have_absolute_values() {
    for case in [
        Case {
            label: "rewrite-single-returning",
            extra: vec![
                REWRITE.to_string(),
                trigger("a_rw", "BEFORE UPDATE", "s.t", "ROW", "rewrite"),
            ],
            stmts: vec!["UPDATE s.t SET v = 7 WHERE id = 1 RETURNING id, v, w"],
            probes: vec![PROBE_SET[1]],
            want_stmts: vec!["RETURNING Update 1 [1,70,110] [InTransaction]"],
            want_probes: vec!["1,70,110;2,2,20;3,3,30"],
        },
        Case {
            label: "rewrite-multi-returning",
            extra: vec![
                REWRITE.to_string(),
                trigger("a_rw", "BEFORE UPDATE", "s.t", "ROW", "rewrite"),
            ],
            stmts: vec!["UPDATE s.t SET v = v + 1 WHERE id <= 2 RETURNING id, v, w"],
            probes: vec![PROBE_SET[1]],
            want_stmts: vec!["RETURNING Update 2 [1,20,110;2,30,120] [InTransaction]"],
            want_probes: vec!["1,20,110;2,30,120;3,3,30"],
        },
        Case {
            label: "update-when-old-new",
            extra: vec![
                "CREATE TRIGGER a_wn AFTER UPDATE ON s.t FOR EACH ROW WHEN (OLD.v <> NEW.v) EXECUTE FUNCTION rec()"
                    .to_string(),
            ],
            stmts: vec!["UPDATE s.t SET v = 2"],
            probes: vec![PROBE_SET[0], PROBE_SET[1]],
            want_stmts: vec!["UPDATE 3 [InTransaction]"],
            want_probes: vec!["a_wn,UPDATE,1,2;a_wn,UPDATE,3,2", "1,2,10;2,2,20;3,2,30"],
        },
        Case {
            label: "delete-when-old-returning",
            extra: vec![
                "CREATE TRIGGER a_wd AFTER DELETE ON s.t FOR EACH ROW WHEN (OLD.v > 1) EXECUTE FUNCTION rec()"
                    .to_string(),
            ],
            stmts: vec!["DELETE FROM s.t WHERE id >= 1 RETURNING id, v, w"],
            probes: vec![PROBE_SET[0], PROBE_SET[1]],
            want_stmts: vec!["RETURNING Delete 3 [1,1,10;2,2,20;3,3,30] [InTransaction]"],
            want_probes: vec!["a_wd,DELETE,2,NULL;a_wd,DELETE,3,NULL", ""],
        },
    ] {
        run(case);
    }
}
