//! DDL を積んだ Tx の `TRUNCATE` が文トリガ（BEFORE・AFTER。`CASCADE` で加わる表を含む）を発火させることの結合テスト
//! （Issue #3738。SQL-80・TABLE-45 のポインタ。設計記録: `docs/design/explicit-transaction.md` の「#3738 の実装記録」）。
//!
//! 方式は #3737 と同じく、「DDL を同じ Tx に積んだ世界」と「同じ DDL を自動コミットで確定させた世界の、DDL なしの Tx」を
//! 同じ文列で動かして一致を確かめ（簡易・拡張クエリの両方）、監査表の件数・行の残りなどの絶対値も固定する。
//! 越境（別テナントの行・トリガに触れない）と、中断（`57014`。確認点を 0 から全回数まで掃引）もここで固定する。

use engine::interrupt::{
    checks_seen, install_fire_after_checks_counting_immediate, probe_fired_site,
};
use engine::sql::transaction::TransactionStatus;

use crate::sql3737_common::{assert_oracle, probe_auto, probe_in_tx, PROBE_SET};
use crate::sql3737_txn_update_delete_triggers::{
    auto, ddl_session, ddl_session_for, new_core, trigger, tx, tx_ok, PUBLIC_DDL, SETUP,
};

/// 1 件の表駆動ケース。`want_stmts`（各文の簡約表示の前方一致）・`want_probes`（監査・`s.t`・`s.chi` の 3 本）は
/// 絶対値で、オラクル一致に加えて固定する。
struct Case {
    label: &'static str,
    extra: Vec<String>,
    stmts: Vec<&'static str>,
    want_stmts: Vec<&'static str>,
    want_probes: Vec<&'static str>,
    end: &'static str,
}

fn run(case: Case) {
    let extra: Vec<&str> = case.extra.iter().map(String::as_str).collect();
    let got = assert_oracle(case.label, &extra, &case.stmts, &PROBE_SET, case.end);
    assert_eq!(got.stmts.len(), case.want_stmts.len(), "{}", case.label);
    for (i, want) in case.want_stmts.iter().enumerate() {
        assert!(
            got.stmts.get(i).is_some_and(|g| g.starts_with(want)),
            "{}: statement {i}: {:?} vs {want}",
            case.label,
            got.stmts
        );
    }
    assert_eq!(got.probes, case.want_probes, "{}: probes", case.label);
}

fn ts(name: &str, when: &str, target: &str) -> String {
    trigger(name, when, target, "STATEMENT", "recs")
}

/// A1: BEFORE・AFTER の TRUNCATE 文トリガが発火し、対象表は空になる。0 行の表・複数表の列挙・`CASCADE` で加わる表でも
/// 文トリガは表ごとに 1 回発火する。巻き戻し（`ROLLBACK`・`ROLLBACK TO`）では発火の記録も削除も残らない。
#[test]
fn truncate_statement_triggers_fire_after_ddl_like_the_committed_oracle() {
    for case in [
        Case {
            label: "tr-before-after",
            extra: vec![
                ts("b_after", "AFTER TRUNCATE", "s.t"),
                ts("a_before", "BEFORE TRUNCATE", "s.t"),
            ],
            stmts: vec!["TRUNCATE s.t"],
            want_stmts: vec!["Truncate("],
            want_probes: vec![
                "a_before,TRUNCATE,NULL,NULL;b_after,TRUNCATE,NULL,NULL",
                "",
                "1",
            ],
            end: "ROLLBACK",
        },
        Case {
            label: "tr-empty-table",
            extra: vec![ts("g", "BEFORE TRUNCATE", "s.t")],
            stmts: vec!["DELETE FROM s.t", "TRUNCATE s.t"],
            want_stmts: vec!["DELETE 3", "Truncate("],
            want_probes: vec!["g,TRUNCATE,NULL,NULL", "", "1"],
            end: "ROLLBACK",
        },
        Case {
            label: "tr-list-two-tables",
            extra: vec![
                ts("g_t", "AFTER TRUNCATE", "s.t"),
                ts("g_c", "AFTER TRUNCATE", "s.chi"),
            ],
            stmts: vec!["TRUNCATE s.t, s.chi"],
            want_stmts: vec!["Truncate("],
            want_probes: vec!["g_c,TRUNCATE,NULL,NULL;g_t,TRUNCATE,NULL,NULL", "", ""],
            end: "ROLLBACK",
        },
        Case {
            label: "tr-cascade-child",
            extra: vec![ts("g_c", "AFTER TRUNCATE", "s.chi")],
            stmts: vec!["TRUNCATE s.par CASCADE"],
            want_stmts: vec!["Truncate("],
            want_probes: vec!["g_c,TRUNCATE,NULL,NULL", "1,1,10;2,2,20;3,3,30", ""],
            end: "ROLLBACK",
        },
        Case {
            label: "tr-commit",
            extra: vec![ts("g", "AFTER TRUNCATE", "s.t")],
            stmts: vec!["TRUNCATE s.t"],
            want_stmts: vec!["Truncate("],
            want_probes: vec!["g,TRUNCATE,NULL,NULL", "", "1"],
            end: "COMMIT",
        },
        Case {
            label: "tr-savepoint-rollback-to",
            extra: vec![ts("g", "AFTER TRUNCATE", "s.t")],
            stmts: vec!["SAVEPOINT sp", "TRUNCATE s.t", "ROLLBACK TO sp"],
            want_stmts: vec!["", "Truncate(", ""],
            want_probes: vec!["", "1,1,10;2,2,20;3,3,30", "1"],
            end: "ROLLBACK",
        },
    ] {
        run(case);
    }
}

/// A2: 残る拒否（`RESTART IDENTITY` と TRUNCATE トリガの組み合わせ・`RESTRICT` で参照元がある形）は、DDL を積んだ Tx でも
/// 確定させた世界の Tx と同じ SQLSTATE・文言で、Tx は `Failed`、部分適用（削除・発火記録）を残さない。
// intentional: docs/design/explicit-transaction.md
#[test]
fn remaining_truncate_rejections_match_the_committed_oracle() {
    for (label, stmt) in [
        ("tr-restart-identity", "TRUNCATE s.t RESTART IDENTITY"),
        ("tr-restrict-referenced", "TRUNCATE s.par"),
    ] {
        let extra = [
            ts("g", "AFTER TRUNCATE", "s.t"),
            ts("g_p", "AFTER TRUNCATE", "s.par"),
        ];
        let extra: Vec<&str> = extra.iter().map(String::as_str).collect();
        let got = assert_oracle(label, &extra, &[stmt], &PROBE_SET, "ROLLBACK");
        assert_eq!(got.stmts.len(), 1, "{label}");
        assert!(
            got.stmts[0].starts_with("0A000") && got.stmts[0].ends_with("[Failed]"),
            "{label}: {:?}",
            got.stmts
        );
        assert!(got.probes.is_empty(), "{label}");
        assert_eq!(
            got.after,
            vec![
                "".to_string(),
                "1,1,10;2,2,20;3,3,30".to_string(),
                "1".to_string()
            ],
            "{label}: no partial application"
        );
    }
}

/// B1: 越境。alice の TRUNCATE は bob の行を消さず、bob のトリガも発火させない。bob の行・トリガの有無で alice の応答は変わらない。
#[test]
fn truncate_after_ddl_does_not_touch_other_tenants() {
    let mut texts = Vec::new();
    for with_bob in [true, false] {
        let (core, _g) = new_core(&format!("sql3738-tenants-{with_bob}"));
        let mut a = ddl_session();
        for q in SETUP {
            auto(&core, "alice", &mut a, q);
        }
        auto(&core, "alice", &mut a, &ts("g", "AFTER TRUNCATE", "s.t"));
        if with_bob {
            let mut b = ddl_session_for("bob");
            // 表・関数の定義は全テナント共有のカタログなので、bob は自分の SCHEMA・トリガ・行だけを持つ。
            for q in SETUP
                .iter()
                .filter(|q| !q.starts_with("CREATE TABLE audit") && !q.starts_with("INSERT"))
            {
                auto(&core, "bob", &mut b, q);
            }
            auto(&core, "bob", &mut b, &ts("g", "AFTER TRUNCATE", "s.t"));
            for (id, v, w) in [(1, 101, 11), (2, 102, 12)] {
                auto(
                    &core,
                    "bob",
                    &mut b,
                    &format!(
                        "INSERT INTO s.t (id, v, w) VALUES ({id}, {v}, {w}) USING OPERATION_ID 'bob-{id}'"
                    ),
                );
            }
        }
        let mut txn = core.new_session_transaction();
        tx_ok(&core, "alice", &mut a, &mut txn, "BEGIN");
        for q in PUBLIC_DDL {
            tx_ok(&core, "alice", &mut a, &mut txn, q);
        }
        let r = tx_ok(&core, "alice", &mut a, &mut txn, "TRUNCATE s.t");
        texts.push(format!("{r:?}"));
        assert_eq!(
            probe_in_tx(&core, &mut a, &mut txn, PROBE_SET[0]),
            "g,TRUNCATE,NULL,NULL"
        );
        assert_eq!(probe_in_tx(&core, &mut a, &mut txn, PROBE_SET[1]), "");
        if with_bob {
            // 未コミットの変更は別テナントから見えず、bob の行・監査は不変。
            assert_eq!(probe_auto(&core, "bob", PROBE_SET[1]), "1,101,11;2,102,12");
            assert_eq!(probe_auto(&core, "bob", PROBE_SET[0]), "");
        }
        tx_ok(&core, "alice", &mut a, &mut txn, "COMMIT");
        if with_bob {
            assert_eq!(probe_auto(&core, "bob", PROBE_SET[1]), "1,101,11;2,102,12");
            assert_eq!(probe_auto(&core, "bob", PROBE_SET[0]), "");
        }
        assert_eq!(probe_auto(&core, "alice", PROBE_SET[1]), "");
    }
    assert_eq!(texts[0], texts[1]);
}

/// C1: 中断。文の途中のどの確認点で `57014` にしても、Tx は `Failed` で `ROLLBACK TO` により復帰し、削除・発火記録は残らない。
/// 全回数ぶん通せば完了する。`CASCADE` の閉包の走査の確認点（`truncate_closure`）が掃引に含まれる。
#[test]
fn cancellation_sweep_during_truncate_after_ddl_leaves_no_partial_state() {
    let (core, _g) = new_core("sql3738-sweep");
    let mut s = ddl_session();
    for q in SETUP {
        auto(&core, "alice", &mut s, q);
    }
    auto(&core, "alice", &mut s, &ts("g1", "BEFORE TRUNCATE", "s.t"));
    auto(&core, "alice", &mut s, &ts("g2", "AFTER TRUNCATE", "s.chi"));
    let stmt = "TRUNCATE s.t, s.par CASCADE";
    let mut txn = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    for q in PUBLIC_DDL {
        tx_ok(&core, "alice", &mut s, &mut txn, q);
    }
    tx_ok(&core, "alice", &mut s, &mut txn, "SAVEPOINT sp");
    let base: Vec<String> = PROBE_SET
        .iter()
        .map(|q| probe_in_tx(&core, &mut s, &mut txn, q))
        .collect();
    // 較正: 全回数を数える。
    let total = {
        let g = install_fire_after_checks_counting_immediate(u32::MAX);
        let r = tx(&core, "alice", &mut s, &mut txn, stmt);
        let seen = checks_seen();
        drop(g);
        assert!(r.is_ok(), "{r:?}");
        seen
    };
    assert_eq!(
        probe_in_tx(&core, &mut s, &mut txn, PROBE_SET[0]),
        "g1,TRUNCATE,NULL,NULL;g2,TRUNCATE,NULL,NULL"
    );
    tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK TO sp");
    assert!(total > 4, "{total} check points");
    let mut sites = std::collections::BTreeSet::new();
    for n in 0..total {
        let (r, site) = {
            let _g = install_fire_after_checks_counting_immediate(n);
            let r = tx(&core, "alice", &mut s, &mut txn, stmt);
            (r, probe_fired_site())
        };
        let e = r.expect_err(&format!("n={n}: must be interrupted"));
        assert_eq!(e.wire_code(), "57014", "n={n}");
        sites.insert(site.unwrap_or_else(|| panic!("n={n}: no site")));
        assert_eq!(txn.status(), TransactionStatus::Failed, "n={n}");
        tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK TO sp");
        let now: Vec<String> = PROBE_SET
            .iter()
            .map(|q| probe_in_tx(&core, &mut s, &mut txn, q))
            .collect();
        assert_eq!(now, base, "n={n}: partial application");
    }
    assert!(sites.contains("truncate_closure"), "{sites:?}");
    // 全回数ぶんで完了する。
    {
        let _g = install_fire_after_checks_counting_immediate(total);
        let r = tx(&core, "alice", &mut s, &mut txn, stmt);
        assert!(r.is_ok(), "{r:?}");
    }
    tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
}
