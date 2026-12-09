//! `dropped` の Tx（表・索引・ビューを DROP した明示 Tx。SQL-80・TABLE-45 の周辺。Issue #3774）の簡易クエリ
//! `COPY ... TO STDOUT` が、入口で拒否されず write txn（重ね見つき）を読み取り源にして受理されることの結合テスト。
//!
//! 同じ DDL を autocommit で先に確定させた世界（DDL を積まない Tx）をオラクルとし、各文の結果・コマンドタグ・SQLSTATE・Tx の
//! 状態・終端後の確定済みの状態の一致を確かめる（`sql3737_common::run_script_ddl` が `COPY` を流せる）。あわせて絶対値も固定する。
//! `removed`・SCHEMA の DDL・権限の DDL の後は拒否のままで（拡張クエリの `COPY` は Issue #4046 で受理）、末尾で固定する。
//! 設計記録: `docs/design/explicit-transaction.md`「#3774 の実装記録」。

use std::cell::Cell as StdCell;
use std::rc::Rc;
use std::time::Instant;

use engine::interrupt::{
    checks_seen, install_fire_after_checks_counting_immediate, DeadlineScope, InterruptReason,
    InterruptScope, StatementDeadline,
};
use engine::sql::transaction::TransactionStatus;

use crate::sql3737_common::{copy_in, probe_auto, run_script_ddl, Ddl, Run, PROBE_SET};
use crate::sql3737_txn_update_delete_triggers::{
    auto, ddl_session, ddl_session_for, new_core, tx, tx_ok, SETUP,
};

const DROP_PREP: [&str; 4] = [
    "CREATE TABLE dx (k INTEGER)",
    "CREATE TABLE dw (k INTEGER)",
    "CREATE INDEX dix ON dx (k)",
    "CREATE VIEW dv AS SELECT k FROM dw",
];

const DROPS: [&str; 3] = ["DROP TABLE dx", "DROP INDEX dix", "DROP VIEW dv"];

/// `SETUP` の `s.t`（id 1..3）の全行。走査順も主キー順になる。
const ALL_ROWS: &str = "1,1,10;2,2,20;3,3,30";

/// オラクル（DDL を先に確定）と DDL を Tx に積んだ世界を、簡易クエリで比べて一致を確かめ、積んだ側の観測を返す。
fn run(label: &str, ddl: &[&str], more: &[&'static str], stmts: &[&str], end: &str) -> Run {
    let mut ex: Vec<&str> = DROP_PREP.to_vec();
    ex.extend(more.iter().copied());
    let r = |d| run_script_ddl(label, ddl, d, false, &ex, stmts, &PROBE_SET, end);
    let want = r(Ddl::Committed);
    let got = r(Ddl::InTx);
    assert_eq!(got, want, "{label}: dropped Tx vs committed-DDL oracle");
    got
}

/// 3 種の DROP × 形。受理され、オラクルと一致し、件数・行・Tx の状態を絶対値で固定する。
#[test]
fn copy_to_forms_after_each_drop_match_oracle() {
    let forms: [(&str, &str); 6] = [
        ("COPY s.t TO STDOUT", "COPY 3 "),
        ("COPY s.t (id, v) TO STDOUT", "COPY 3 "),
        ("COPY s.t TO STDOUT WITH (FORMAT csv, HEADER)", "COPY 3 "),
        (
            "COPY s.t TO STDOUT WITH (DELIMITER '|', NULL 'x')",
            "COPY 3 ",
        ),
        (
            "COPY (SELECT id, v FROM s.t WHERE v > 1) TO STDOUT",
            "COPY 2 ",
        ),
        ("COPY (SELECT count(*) FROM s.t) TO STDOUT", "COPY 1 "),
    ];
    for (i, drop) in DROPS.iter().enumerate() {
        for (j, (form, tag)) in forms.iter().enumerate() {
            let got = run(&format!("m{i}{j}"), &[drop], &[], &[form], "COMMIT");
            assert!(got.stmts[0].starts_with(tag), "{form}: {got:?}");
            assert!(got.stmts[0].ends_with("[InTransaction]"), "{form}: {got:?}");
            assert_eq!(got.after[1], ALL_ROWS, "{form}");
        }
    }
    // 行の内容（列リスト・問い合わせ形・集計形）。
    let got = run(
        "rows",
        &["DROP TABLE dx"],
        &[],
        &[
            "COPY s.t TO STDOUT",
            "COPY s.t (id, v) TO STDOUT",
            "COPY (SELECT id, v FROM s.t WHERE v > 1) TO STDOUT",
            "COPY (SELECT count(*) FROM s.t) TO STDOUT",
        ],
        "ROLLBACK",
    );
    assert!(got.stmts[0].contains(&format!("[{ALL_ROWS}]")), "{got:?}");
    assert!(got.stmts[1].contains("[1,1;2,2;3,3]"), "{got:?}");
    assert!(got.stmts[2].contains("[2,2;3,3]"), "{got:?}");
    assert!(got.stmts[3].contains("[3]"), "{got:?}");
}

/// 同じ Tx で挿入した行・作った表・空の表・DROP の前に積んだ行が出力に含まれる。
#[test]
fn copy_to_sees_same_tx_rows_and_tables() {
    for (i, drop) in DROPS.iter().enumerate() {
        let got = run(
            &format!("same{i}"),
            &[drop],
            &[],
            &[
                "INSERT INTO s.t (id, v, w) VALUES (10, 7, 70) USING OPERATION_ID 'c1'",
                "COPY s.t TO STDOUT",
                "CREATE TABLE nw (a INTEGER)",
                "INSERT INTO nw (a) VALUES (5)",
                "COPY nw TO STDOUT",
                "COPY dw TO STDOUT",
            ],
            "COMMIT",
        );
        assert!(got.stmts[1].contains("COPY 4 "), "{got:?}");
        assert!(got.stmts[1].contains("3,3,30;10,7,70]"), "{got:?}");
        assert!(
            got.stmts[4].contains("COPY 1 ") && got.stmts[4].contains("[5]"),
            "{got:?}"
        );
        assert!(got.stmts[5].contains("COPY 0 "), "{got:?}");
    }
    // DROP の前に積んだ行（DDL を Tx の途中で流す。DROP した表の行は出ない）。
    let (core, _g) = new_core("sql3774-before");
    let mut s = ddl_session();
    for q in SETUP.iter().copied().chain(DROP_PREP) {
        auto(&core, "alice", &mut s, q);
    }
    let mut txn = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    tx_ok(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "INSERT INTO dx (k) VALUES (1)",
    );
    tx_ok(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "INSERT INTO s.t (id, v, w) VALUES (20, 1, 1) USING OPERATION_ID 'c2'",
    );
    tx_ok(&core, "alice", &mut s, &mut txn, "DROP TABLE dx");
    let shown = copy_in(&core, "alice", &mut s, &mut txn, "COPY s.t TO STDOUT");
    assert!(
        shown.contains("COPY 4 ") && shown.contains("3,3,30;20,1,1]"),
        "{shown}"
    );
    let gone = copy_in(&core, "alice", &mut s, &mut txn, "COPY dx TO STDOUT");
    assert!(gone.starts_with("42P01"), "{gone}");
    assert_eq!(txn.status(), TransactionStatus::Failed);
    tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
}

/// 消えた表・ビューへの `COPY TO` は `42P01`、残るビューは `42809`、ビューを読む問い合わせ形は受理（`COPY 0`）。オラクルと一致する。
#[test]
fn copy_to_dropped_and_view_targets_match_oracle() {
    for (drop, target, code) in [
        ("DROP TABLE dx", "COPY dx TO STDOUT", "42P01"),
        ("DROP VIEW dv", "COPY dv TO STDOUT", "42P01"),
        ("DROP TABLE dx", "COPY dv TO STDOUT", "42809"),
        (
            "DROP TABLE dx",
            "COPY (SELECT k FROM dv) TO STDOUT",
            "COPY 0 ",
        ),
    ] {
        let got = run("tgt", &[drop], &[], &[target], "ROLLBACK");
        assert!(got.stmts[0].starts_with(code), "{target}: {got:?}");
        assert_eq!(
            got.stmts[0].ends_with("[Failed]"),
            code != "COPY 0 ",
            "{target}: {got:?}"
        );
    }
}

/// `search_path = public, s` で public の同名の表を DROP した後の解決が、オラクルと一致する。
#[test]
fn dropping_first_path_table_resolves_like_oracle() {
    let got = run(
        "sp",
        &["DROP TABLE dx"],
        &["CREATE TABLE t (a INTEGER)"],
        &[
            "SET search_path = public, s",
            "COPY t TO STDOUT",
            "DROP TABLE t",
            "COPY t TO STDOUT",
        ],
        "ROLLBACK",
    );
    assert!(got.stmts[1].starts_with("COPY 0 "), "{got:?}");
    assert!(got.stmts[3].contains(&format!("[{ALL_ROWS}]")), "{got:?}");
}

/// 一時表（Tx の前に session で作ったもの）への `COPY TO` も、`dropped` の Tx でオラクルと一致する。
#[test]
fn temp_table_copy_to_matches_oracle() {
    let got = run(
        "tmp",
        &["DROP TABLE dx"],
        &[
            "CREATE TEMP TABLE tt (a INTEGER)",
            "INSERT INTO tt (a) VALUES (9)",
        ],
        &["COPY tt TO STDOUT"],
        "ROLLBACK",
    );
    assert!(
        got.stmts[0].contains("COPY 1 ") && got.stmts[0].contains("[9]"),
        "{got:?}"
    );
}

/// 巻き戻し: COMMIT・ROLLBACK・DDL の前後の SAVEPOINT への `ROLLBACK TO`・失敗後の復帰・積み直しがオラクルと一致する。
#[test]
fn rewind_forms_match_oracle() {
    let ins = |id: u32| {
        format!("INSERT INTO s.t (id, v, w) VALUES ({id}, 1, 1) USING OPERATION_ID 'r{id}'")
    };
    for end in ["COMMIT", "ROLLBACK"] {
        let (i1, i2) = (ins(50), ins(51));
        let got = run(
            &format!("rw-{end}"),
            &["DROP TABLE dx"],
            &[],
            &[
                "SAVEPOINT after_drop",
                &i1,
                "COPY s.t TO STDOUT",
                "ROLLBACK TO after_drop",
                "COPY s.t TO STDOUT",
                &i2,
                "COPY dx TO STDOUT",
                "ROLLBACK TO after_drop",
                "COPY s.t TO STDOUT",
            ],
            end,
        );
        assert!(got.stmts[2].contains("COPY 4 "), "{got:?}");
        assert!(got.stmts[4].contains(&format!("[{ALL_ROWS}]")), "{got:?}");
        assert!(
            got.stmts[6].starts_with("42P01") && got.stmts[6].ends_with("[Failed]"),
            "{got:?}"
        );
        assert!(got.stmts[8].contains(&format!("[{ALL_ROWS}]")), "{got:?}");
        assert_eq!(got.after[1], ALL_ROWS, "{end}");
    }
    // DDL の前の SAVEPOINT へ戻すと `dropped` が外れ、積み直した DROP の後も受理される。
    for end in ["COMMIT", "ROLLBACK"] {
        let (core, _g) = new_core(&format!("sql3774-restack-{end}"));
        let mut s = ddl_session();
        for q in SETUP.iter().copied().chain(DROP_PREP) {
            auto(&core, "alice", &mut s, q);
        }
        let mut txn = core.new_session_transaction();
        tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
        tx_ok(&core, "alice", &mut s, &mut txn, "SAVEPOINT before");
        tx_ok(&core, "alice", &mut s, &mut txn, "DROP TABLE dx");
        assert!(
            copy_in(&core, "alice", &mut s, &mut txn, "COPY s.t TO STDOUT").starts_with("COPY 3 ")
        );
        tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK TO before");
        // 戻した後は `dx` が見える（DROP が取り消されている）。
        assert!(
            copy_in(&core, "alice", &mut s, &mut txn, "COPY dx TO STDOUT").starts_with("COPY 0 ")
        );
        tx_ok(&core, "alice", &mut s, &mut txn, "DROP VIEW dv");
        assert!(
            copy_in(&core, "alice", &mut s, &mut txn, "COPY s.t TO STDOUT").starts_with("COPY 3 ")
        );
        tx_ok(&core, "alice", &mut s, &mut txn, end);
        let mut after_txn = core.new_session_transaction();
        let after = copy_in(&core, "alice", &mut s, &mut after_txn, "COPY s.t TO STDOUT");
        assert!(after.starts_with("COPY 3 "), "{after}");
        let dv = probe_auto(&core, "alice", "SELECT k FROM dv");
        assert_eq!(
            dv.starts_with("probe failed"),
            end == "COMMIT",
            "{end}: {dv}"
        );
    }
}

/// 可視性: 未コミットの行・DROP は、同じテナントの別セッションにも別テナントにも見えない。COMMIT の後にだけ見える。
#[test]
fn uncommitted_changes_are_invisible_to_other_sessions() {
    let (core, _g) = new_core("sql3774-vis");
    let mut a = ddl_session();
    for q in SETUP.iter().copied().chain(DROP_PREP) {
        auto(&core, "alice", &mut a, q);
    }
    let mut b = ddl_session_for("bob");
    auto(&core, "bob", &mut b, "CREATE SCHEMA s");
    auto(
        &core,
        "bob",
        &mut b,
        "CREATE TABLE s.t (id BIGINT PRIMARY KEY, v INTEGER, w INTEGER)",
    );
    auto(
        &core,
        "bob",
        &mut b,
        "INSERT INTO s.t (id, v, w) VALUES (1, 100, 1000) USING OPERATION_ID 'b1'",
    );
    let mut txn = core.new_session_transaction();
    tx_ok(&core, "alice", &mut a, &mut txn, "BEGIN");
    tx_ok(&core, "alice", &mut a, &mut txn, "DROP TABLE dx");
    tx_ok(
        &core,
        "alice",
        &mut a,
        &mut txn,
        "INSERT INTO s.t (id, v, w) VALUES (70, 7, 7) USING OPERATION_ID 'v1'",
    );
    let inside = copy_in(&core, "alice", &mut a, &mut txn, "COPY s.t TO STDOUT");
    assert!(
        inside.contains("COPY 4 ") && inside.contains("70,7,7]"),
        "{inside}"
    );
    // 同じテナントの別セッション（autocommit）。
    let mut other = ddl_session();
    let mut other_txn = core.new_session_transaction();
    let seen = copy_in(
        &core,
        "alice",
        &mut other,
        &mut other_txn,
        "COPY s.t TO STDOUT",
    );
    assert!(
        seen.starts_with("COPY 3 ") && !seen.contains("70,7,7"),
        "{seen}"
    );
    assert!(copy_in(
        &core,
        "alice",
        &mut other,
        &mut other_txn,
        "COPY dx TO STDOUT"
    )
    .starts_with("COPY 0 "));
    // 別テナント。
    let mut bob_txn = core.new_session_transaction();
    let bob = copy_in(&core, "bob", &mut b, &mut bob_txn, "COPY s.t TO STDOUT");
    assert!(
        bob.starts_with("COPY 1 ") && bob.contains("[1,100,1000]"),
        "{bob}"
    );
    tx_ok(&core, "alice", &mut a, &mut txn, "COMMIT");
    let mut after_txn = core.new_session_transaction();
    let after = copy_in(
        &core,
        "alice",
        &mut other,
        &mut after_txn,
        "COPY s.t TO STDOUT",
    );
    assert!(
        after.starts_with("COPY 4 ") && after.contains("70,7,7]"),
        "{after}"
    );
    assert!(copy_in(
        &core,
        "alice",
        &mut other,
        &mut after_txn,
        "COPY dx TO STDOUT"
    )
    .starts_with("42P01"));
}

/// 3 テナントの越境（a）他テナントの行・（b）他テナントの SCHEMA を指す文の応答・（c）他テナントの有無で alice の応答が変わらない。
#[test]
fn tenant_boundaries_hold() {
    let world = |label: &str, others: bool| -> Vec<String> {
        let (core, _g) = new_core(label);
        let mut a = ddl_session();
        for q in SETUP.iter().copied().chain(DROP_PREP) {
            auto(&core, "alice", &mut a, q);
        }
        if others {
            for (t, v) in [("bob", 100), ("carol", 200)] {
                let mut s = ddl_session_for(t);
                auto(&core, t, &mut s, "CREATE SCHEMA s");
                auto(&core, t, &mut s, "CREATE SCHEMA bobonly");
                auto(
                    &core,
                    t,
                    &mut s,
                    "CREATE TABLE bobonly.t (id BIGINT PRIMARY KEY)",
                );
                auto(
                    &core,
                    t,
                    &mut s,
                    "CREATE TABLE s.t (id BIGINT PRIMARY KEY, v INTEGER, w INTEGER)",
                );
                auto(
                    &core,
                    t,
                    &mut s,
                    &format!(
                        "INSERT INTO s.t (id, v, w) VALUES (1, {v}, {v}) USING OPERATION_ID '{t}1'"
                    ),
                );
            }
        }
        let mut txn = core.new_session_transaction();
        tx_ok(&core, "alice", &mut a, &mut txn, "BEGIN");
        tx_ok(&core, "alice", &mut a, &mut txn, "DROP TABLE dx");
        // 他テナントの SCHEMA のオブジェクトを指す文は失敗するので最後に流す。
        let out = [
            "COPY s.t TO STDOUT",
            "COPY (SELECT count(*) FROM s.t) TO STDOUT",
            "COPY bobonly.t TO STDOUT",
        ]
        .map(|q| copy_in(&core, "alice", &mut a, &mut txn, q))
        .to_vec();
        tx_ok(&core, "alice", &mut a, &mut txn, "ROLLBACK");
        out
    };
    let with = world("sql3774-ten-with", true);
    let without = world("sql3774-ten-without", false);
    assert_eq!(with, without);
    assert!(
        with[0].starts_with("COPY 3 ") && with[0].contains(&format!("[{ALL_ROWS}]")),
        "{with:?}"
    );
    assert!(with[1].contains("[3]"), "{with:?}");
    assert!(
        with[2] == "3F000: schema does not exist: bobonly",
        "{with:?}"
    );
}

/// V4: 世代を鍵にするキャッシュ（集計形）へ write txn の内容を載せない。ROLLBACK の後に世代が再利用されても漏れない。
#[test]
fn rolled_back_dropped_tx_never_poisons_generation_caches() {
    let agg = "COPY (SELECT count(*) FROM dx WHERE k > 1) TO STDOUT";
    let (core, _g) = new_core("sql3774-v4");
    let mut a = ddl_session();
    for q in SETUP.iter().copied().chain(DROP_PREP) {
        auto(&core, "alice", &mut a, q);
    }
    for k in [1, 2, 3] {
        auto(
            &core,
            "alice",
            &mut a,
            &format!("INSERT INTO dx (k) VALUES ({k})"),
        );
    }
    let mut other = ddl_session();
    let mut t0 = core.new_session_transaction();
    let warm = copy_in(&core, "alice", &mut other, &mut t0, agg);
    assert!(warm.contains("[2]"), "{warm}");
    let mut txn = core.new_session_transaction();
    tx_ok(&core, "alice", &mut a, &mut txn, "BEGIN");
    tx_ok(&core, "alice", &mut a, &mut txn, "DROP VIEW dv");
    tx_ok(
        &core,
        "alice",
        &mut a,
        &mut txn,
        "INSERT INTO dx (k) VALUES (9)",
    );
    tx_ok(&core, "alice", &mut a, &mut txn, "DROP INDEX dix");
    let inside = copy_in(&core, "alice", &mut a, &mut txn, agg);
    assert!(
        inside.contains("COPY 1 ") && inside.contains("[3]"),
        "{inside}"
    );
    tx_ok(&core, "alice", &mut a, &mut txn, "ROLLBACK");
    // 別セッションが同じ世代を再利用する commit を行う（count の結果は変わらない k = 0）。
    auto(&core, "alice", &mut other, "INSERT INTO dx (k) VALUES (0)");
    let mut t1 = core.new_session_transaction();
    let after = copy_in(&core, "alice", &mut other, &mut t1, agg);
    assert!(after.contains("[2]"), "{after}");
    let mut t2 = core.new_session_transaction();
    let all = copy_in(&core, "alice", &mut other, &mut t2, "COPY dx TO STDOUT");
    assert!(
        all.starts_with("COPY 4 ") && all.ends_with("[1;2;3;0]"),
        "{all}"
    );
}

/// 中断（`57014`）: 確認点の N 回目・poll の N 回目・期限切れの後に部分適用が残らず、`ROLLBACK TO` で復帰できる。
/// DDL を先に確定させた世界と観測が一致する。
#[test]
fn cancellation_leaves_no_partial_effect_and_matches_oracle() {
    let sweep = |label: &str, ddl_in_tx: bool| -> Vec<String> {
        let (core, _g) = new_core(label);
        let mut s = ddl_session();
        for q in SETUP.iter().copied().chain(DROP_PREP) {
            auto(&core, "alice", &mut s, q);
        }
        if !ddl_in_tx {
            auto(&core, "alice", &mut s, "DROP TABLE dx");
        }
        let mut t = core.new_session_transaction();
        tx_ok(&core, "alice", &mut s, &mut t, "BEGIN");
        if ddl_in_tx {
            tx_ok(&core, "alice", &mut s, &mut t, "DROP TABLE dx");
        }
        tx_ok(&core, "alice", &mut s, &mut t, "SAVEPOINT sp");
        let mut out = Vec::new();
        for form in [
            "COPY s.t TO STDOUT",
            "COPY (SELECT count(*) FROM s.t) TO STDOUT",
        ] {
            let checks = {
                let _g = install_fire_after_checks_counting_immediate(u32::MAX);
                let r = copy_in(&core, "alice", &mut s, &mut t, form);
                assert!(r.starts_with("COPY "), "{r}");
                checks_seen()
            };
            let polls = Rc::new(StdCell::new(0u32));
            {
                let c = polls.clone();
                let _g = InterruptScope::install(Box::new(move || {
                    c.set(c.get() + 1);
                    None
                }));
                assert!(copy_in(&core, "alice", &mut s, &mut t, form).starts_with("COPY "));
            }
            out.push(format!("{form}: checks={checks} polls={}", polls.get()));
            let mut attempts: Vec<(String, String)> = Vec::new();
            for n in 0..checks {
                let r = {
                    let _g = install_fire_after_checks_counting_immediate(n);
                    copy_in(&core, "alice", &mut s, &mut t, form)
                };
                attempts.push((format!("{form} check {n}"), r));
                recover(&core, &mut s, &mut t, attempts.last().expect("pushed"));
            }
            for fire_at in 1..=polls.get() {
                let seen = Rc::new(StdCell::new(0u32));
                let c = seen.clone();
                let r = {
                    let _g = InterruptScope::install(Box::new(move || {
                        c.set(c.get() + 1);
                        (c.get() == fire_at).then_some(InterruptReason::UserCancel)
                    }));
                    copy_in(&core, "alice", &mut s, &mut t, form)
                };
                attempts.push((format!("{form} poll {fire_at}"), r));
                recover(&core, &mut s, &mut t, attempts.last().expect("pushed"));
            }
            let r = {
                let _g = DeadlineScope::install(StatementDeadline::at(Instant::now()));
                copy_in(&core, "alice", &mut s, &mut t, form)
            };
            attempts.push((format!("{form} deadline"), r));
            recover(&core, &mut s, &mut t, attempts.last().expect("pushed"));
            out.extend(attempts.iter().map(|(w, r)| format!("{w}: {r}")));
            // 復帰後は中断なしで同じ文が通る。
            assert!(copy_in(&core, "alice", &mut s, &mut t, form).starts_with("COPY "));
        }
        tx_ok(&core, "alice", &mut s, &mut t, "ROLLBACK");
        out
    };
    let a = sweep("sql3774-cancel-a", true);
    let b = sweep("sql3774-cancel-b", false);
    // 確認点・poll の総数は DDL 済みの Tx（重ね見の張り直しぶん）のほうが多いため、較正の行は比べず絶対値で固定する。
    assert!(a[0].ends_with("checks=4 polls=1"), "{a:?}");
    assert!(b[0].ends_with("checks=3 polls=1"), "{b:?}");
    let outcomes = |v: &[String]| -> std::collections::BTreeSet<String> {
        v.iter()
            .filter(|l| l.contains(": 57014"))
            .map(|l| {
                l.split_once(": 57014")
                    .map(|x| x.1.to_string())
                    .unwrap_or_default()
            })
            .collect()
    };
    assert_eq!(outcomes(&a), outcomes(&b));
    assert!(a.iter().any(|l| l.contains("deadline: 57014")), "{a:?}");
}

/// 中断した文は `57014` で Tx を `Failed` にする。`ROLLBACK TO sp` で復帰して `InTransaction` に戻る。
fn recover<'a>(
    core: &'a engine::core::EngineCore,
    s: &mut engine::sql::mode::SessionState,
    t: &mut engine::sql::transaction::SessionTransaction<'a>,
    attempt: &(String, String),
) {
    let (what, r) = attempt;
    assert!(r.starts_with("57014"), "{what}: {r}");
    assert_eq!(t.status(), TransactionStatus::Failed, "{what}");
    tx_ok(core, "alice", s, t, "ROLLBACK TO sp");
    assert_eq!(t.status(), TransactionStatus::InTransaction, "{what}");
}

const REJECT: &str =
    "0A000: not supported inside an explicit transaction: this statement is not supported after DDL inside a transaction block yet";

/// `removed`（`ALTER TABLE ... RENAME TO`）・SCHEMA 配下の DROP・SCHEMA の DDL の後の `COPY TO` は固定文言の `0A000` で
/// `Failed`。文言は対象の表が有る場合と無い場合で一致する（名前・存在を含めない）。
// tracked: #3693
// intentional: docs/design/explicit-transaction.md
#[test]
fn removed_and_schema_ddl_stay_rejected_with_fixed_text() {
    let scenarios: [&[&str]; 3] = [
        &["ALTER TABLE sq RENAME TO sq_rn ;; ALTER TABLE sq_rn RENAME TO sq"],
        &["CREATE TABLE s.z (a INTEGER)", "DROP TABLE s.z"],
        // 要素つき作成は `schema_reshaped`（空の SCHEMA を足しただけの形は Issue #3748 で受理に変わった）。
        &["CREATE SCHEMA s2 CREATE TABLE s2z (a INTEGER)"],
    ];
    for (i, ddls) in scenarios.iter().enumerate() {
        let shown: Vec<String> = ["COPY s.t TO STDOUT", "COPY nosuch.t TO STDOUT"]
            .iter()
            .map(|form| {
                let (core, _g) = new_core(&format!("sql3774-rej-{i}"));
                let mut s = ddl_session();
                for q in SETUP.iter().copied().chain(DROP_PREP) {
                    auto(&core, "alice", &mut s, q);
                }
                auto(
                    &core,
                    "alice",
                    &mut s,
                    "CREATE TABLE sq (id SERIAL PRIMARY KEY, w INTEGER)",
                );
                let mut txn = core.new_session_transaction();
                tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
                for d in ddls.iter() {
                    tx_ok(&core, "alice", &mut s, &mut txn, d);
                }
                let r = copy_in(&core, "alice", &mut s, &mut txn, form);
                assert_eq!(txn.status(), TransactionStatus::Failed, "{i}");
                r
            })
            .collect();
        assert_eq!(shown[0], REJECT, "{i}");
        assert_eq!(shown[0], shown[1], "{i}");
    }
}

/// 権限の DDL（guarded）の後の `COPY TO` は拒否のまま。
// intentional: docs/design/explicit-transaction.md
// 根拠の節: 「#4155 の整理記録」
#[test]
fn guarded_ddl_keeps_copy_to_rejected() {
    let (core, _g) = new_core("sql3774-guarded");
    let mut s = ddl_session();
    for q in SETUP.iter().copied().chain(DROP_PREP) {
        auto(&core, "alice", &mut s, q);
    }
    let mut txn = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    tx_ok(&core, "alice", &mut s, &mut txn, "DROP TABLE dx");
    let first = copy_in(&core, "alice", &mut s, &mut txn, "COPY s.t TO STDOUT");
    assert!(first.starts_with("COPY 3 "), "{first}");
    let r = tx(&core, "alice", &mut s, &mut txn, "CREATE ROLE gr1");
    assert!(r.is_ok(), "{r:?}");
    let shown = copy_in(&core, "alice", &mut s, &mut txn, "COPY s.t TO STDOUT");
    assert!(shown.starts_with("0A000"), "{shown}");
    assert_eq!(txn.status(), TransactionStatus::Failed);
}
