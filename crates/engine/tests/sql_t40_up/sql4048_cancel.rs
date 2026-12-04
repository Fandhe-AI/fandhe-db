//! DDL を積んだ Tx の `EXPLAIN` の残形（`EXPLAIN (VERBOSE)`・CTE・`UPDATE ... FROM`・`DELETE ... USING`・`MERGE`。
//! SQL-80・SQL-76 のポインタ、Issue #4048）の中断（`57014`）の掃引。設計記録: `docs/design/explicit-transaction.md` の
//! 「#4048 の実装記録」。手本は `sql3977_cancel.rs`。
//!
//! 確認点の N 回目・`InterruptScope` の N 回目の poll・既に過ぎた期限のそれぞれで文を中断し、Tx が `Failed` になり、
//! 部分適用（行・件数・列）が残らず、`ROLLBACK TO` で復帰して同じ文の再送が中断なしの結果と一致することを、DDL を積んだ世界と
//! 先に確定させた基準の世界、他テナントあり・なしで固定する。位置は回数で決めるため時間に依存せず、束ねてよい。

use std::cell::Cell;
use std::rc::Rc;
use std::time::Instant;

use engine::interrupt::{
    checks_seen, install_fire_after_checks_counting_immediate, DeadlineScope, InterruptReason,
    InterruptScope, StatementDeadline,
};
use engine::sql::mode::SessionState;
use engine::sql::transaction::SessionTransaction;

use crate::sql3743_common::{ctx, ok, shown, World};
use crate::sql4048_common::*;

/// 中断の掃引の観測。
#[derive(Debug, PartialEq, Eq)]
struct Sweep {
    /// 較正（確認点・poll の総数）。
    calibration: (u32, u32),
    /// 中断なしで流したときの結果。
    applied: String,
    /// 各位置の応答（種類の集合の比較に使う）。
    rows: Vec<String>,
}

impl Sweep {
    /// 位置の番号を除いた応答の種類（重複なし）。
    fn kinds(&self) -> std::collections::BTreeSet<String> {
        self.rows
            .iter()
            .map(|r| r.split_once(": ").map_or(r.clone(), |(_, o)| o.to_string()))
            .collect()
    }
}

/// 中断の後始末。`ROLLBACK TO sp` で復帰し、probe が baseline と同じ（部分適用なし）こと、同じ文の再送が中断なしの結果と
/// 一致することを確かめ、再送を `ROLLBACK TO sp` で戻す。`r` は中断した文の応答。
fn recover<'a>(
    w: &'a World,
    s: &mut SessionState,
    t: &mut SessionTransaction<'a>,
    (sql, baseline, applied): (&str, &[String], &str),
    what: &str,
    r: &str,
) {
    assert!(r.starts_with("57014"), "{what}: {r}");
    assert!(r.ends_with("[Failed]"), "{what}: {r}");
    ok(&w.core, "alice", s, t, "ROLLBACK TO sp");
    assert_eq!(format!("{:?}", t.status()), "InTransaction", "{what}");
    assert_eq!(probes(w, s, t), baseline, "{what}: partial application");
    assert_eq!(fire(w, s, t, sql), applied, "{what}: resend");
    ok(&w.core, "alice", s, t, "ROLLBACK TO sp");
    assert_eq!(probes(w, s, t), baseline, "{what}: after resend rollback");
}

/// 別セッション（autocommit）から見た確定済みの読み（行・統計・列の有無）。
fn committed_reads(w: &World, tenant: &str) -> Vec<String> {
    let mut s = SessionState::default();
    [
        READ_T,
        // `extra` は DDL を Tx に積む形では常に 42703 になるため、常に存在する列の行データを別に読む。
        "SELECT id, n, body FROM t ORDER BY id",
        READ_U,
        "SELECT count(*) FROM t",
        "EXPLAIN (VERBOSE) SELECT * FROM t",
    ]
    .iter()
    .map(|q| {
        norm(shown(&w.core.execute_sql_in_session(
            &ctx(tenant),
            &mut s,
            q,
        )))
    })
    .collect()
}

fn sweep(label: &str, sql: &str, ddl_in_tx: bool, others: bool) -> Sweep {
    let w = sweep_world(label);
    seed(&w, !ddl_in_tx, others);
    let mut s = owner_session();
    let alice_before = committed_reads(&w, "alice");
    let mut t = begin_with_ddl(&w, &mut s, ddl_in_tx);
    ok(&w.core, "alice", &mut s, &mut t, "SAVEPOINT sp");
    let baseline = probes(&w, &mut s, &mut t);

    // 較正: 中断なしで流して結果（`applied`）と確認点・poll の総数を得る。
    let polls = Rc::new(Cell::new(0u32));
    let (applied, checks) = {
        let _g = install_fire_after_checks_counting_immediate(u32::MAX);
        let c = polls.clone();
        let _p = InterruptScope::install(Box::new(move || {
            c.set(c.get() + 1);
            None
        }));
        let r = fire(&w, &mut s, &mut t, sql);
        (r, checks_seen())
    };
    ok(&w.core, "alice", &mut s, &mut t, "ROLLBACK TO sp");
    assert!(applied.ends_with("[InTransaction]"), "{label}: {applied}");
    assert_eq!(probes(&w, &mut s, &mut t), baseline, "calibration rollback");

    let mut rows = Vec::new();
    for n in 0..checks {
        let r = {
            let _g = install_fire_after_checks_counting_immediate(n);
            fire(&w, &mut s, &mut t, sql)
        };
        rows.push(format!("check {n}: {r}"));
        recover(
            &w,
            &mut s,
            &mut t,
            (sql, &baseline, &applied),
            &format!("check {n}"),
            &r,
        );
    }
    // 境界: 総数ぶん通せば完了する。
    {
        let _g = install_fire_after_checks_counting_immediate(checks);
        assert_eq!(fire(&w, &mut s, &mut t, sql), applied, "boundary");
        ok(&w.core, "alice", &mut s, &mut t, "ROLLBACK TO sp");
    }
    for fire_at in 1..=polls.get() {
        let seen = Rc::new(Cell::new(0u32));
        let c = seen.clone();
        let r = {
            let _g = InterruptScope::install(Box::new(move || {
                c.set(c.get() + 1);
                (c.get() == fire_at).then_some(InterruptReason::UserCancel)
            }));
            fire(&w, &mut s, &mut t, sql)
        };
        rows.push(format!("poll {fire_at}: {r}"));
        recover(
            &w,
            &mut s,
            &mut t,
            (sql, &baseline, &applied),
            &format!("poll {fire_at}"),
            &r,
        );
    }
    // 期限切れ（すでに過ぎた期限。時間の経過に依存しない）。
    let r = {
        let _g = DeadlineScope::install(StatementDeadline::at(Instant::now()));
        fire(&w, &mut s, &mut t, sql)
    };
    rows.push(format!("deadline: {r}"));
    if checks == 0 && polls.get() == 0 {
        // 確認点も poll も通らない形は、期限が過ぎていても中断されず中断なしの結果になる（通らないことの固定）。
        assert_eq!(
            r, applied,
            "{label}: no check site, deadline is not observed"
        );
        ok(&w.core, "alice", &mut s, &mut t, "ROLLBACK TO sp");
    } else {
        recover(
            &w,
            &mut s,
            &mut t,
            (sql, &baseline, &applied),
            "deadline",
            &r,
        );
    }
    // 終端: 中断なしの再実行が通り、ROLLBACK で全体を巻き戻せる。
    assert_eq!(fire(&w, &mut s, &mut t, sql), applied);
    ok(&w.core, "alice", &mut s, &mut t, "ROLLBACK");
    // ROLLBACK の後、alice の別セッションは確定済みの値（Tx 前と同じ）、他テナントも自分の確定済みの値のまま。
    assert_eq!(
        committed_reads(&w, "alice"),
        alice_before,
        "{label}: alice after ROLLBACK"
    );
    if others {
        for tenant in ["bob", "carol"] {
            assert_eq!(
                other_tenant_reads(&w, tenant),
                [
                    format!("SELECT 2 [1,99,{tenant}-a;9,99,{tenant}-z]"),
                    format!("SELECT 2 [1,{tenant}-ua;7,{tenant}-n]"),
                    "SELECT 1 [2]".to_string(),
                ],
                "{tenant}"
            );
        }
    }
    // 応答・較正・観測に他テナントの値が現れない。
    for o in rows.iter().chain([&applied]) {
        for mark in ["bob-", "carol-", "99"] {
            assert!(!o.contains(mark), "{label}: leaked {mark}: {o}");
        }
    }
    Sweep {
        calibration: (checks, polls.get()),
        applied,
        rows,
    }
}

/// 4 通り（DDL を積む／基準 × 他テナントなし／あり）で流す。
fn pinned(name: &str, sql: &str) -> [Sweep; 4] {
    [
        sweep(&format!("sql4048-c-a-{name}"), sql, true, false),
        sweep(&format!("sql4048-c-b-{name}"), sql, false, false),
        sweep(&format!("sql4048-c-c-{name}"), sql, true, true),
        sweep(&format!("sql4048-c-d-{name}"), sql, false, true),
    ]
}

/// 各位置の応答の種類の絶対値: 確認点・期限切れは `statement timeout`、poll は `user request`。どちらも `57014` で、文は Tx を
/// `Failed` にする（`ROLLBACK TO` で復帰する）。
const KINDS: [&str; 2] = [
    "57014: canceling statement due to statement timeout [Failed]",
    "57014: canceling statement due to user request [Failed]",
];

/// 形ごとの掃引。DDL を積む世界と基準の世界は較正も応答も完全一致し、他テナントの有無では応答の種類・poll の総数が一致する
/// （確認点の総数は他テナントの行を走査するぶん変わる）。較正は `(確認点, poll)` の絶対値で固定する。
fn check_form(name: &str, calibration: (u32, u32), with_others: (u32, u32), applied_has: &str) {
    let sql = FORMS
        .iter()
        .find(|(n, _)| *n == name)
        .map(|(_, q)| *q)
        .expect("form");
    let [a, b, c, d] = pinned(name, sql);
    assert_eq!(a, b, "{name}: ddl-in-tx vs oracle");
    assert_eq!(c, d, "{name}: ddl-in-tx vs oracle with tenants");
    assert_eq!(a.calibration, calibration, "{name}");
    assert_eq!(c.calibration, with_others, "{name}: with tenants");
    assert_eq!(a.kinds(), c.kinds(), "{name}: tenant presence");
    assert_eq!(a.calibration.1, c.calibration.1, "{name}: polls");
    assert_eq!(a.kinds(), KINDS.iter().map(|k| k.to_string()).collect());
    assert!(a.applied.contains(applied_has), "{name}: {}", a.applied);
    assert!(a.applied.ends_with("[InTransaction]"), "{name}");
}

#[test]
fn cte_materialized_analyze_cancellation_leaves_no_partial_effect() {
    check_form(
        "cte-materialized",
        (7, 1),
        (11, 1),
        "cte_mode: materialized;actual_rows: 2",
    );
}

#[test]
fn cte_recursive_analyze_cancellation_leaves_no_partial_effect() {
    check_form(
        "cte-recursive",
        (23, 1),
        (27, 1),
        "cte_mode: recursive;actual_rows: 12",
    );
}

#[test]
fn cte_join_analyze_cancellation_leaves_no_partial_effect() {
    check_form(
        "cte-join",
        (24, 1),
        (32, 1),
        "join_type: inner;join_keys: 1;join_filter: none;actual_rows: 2",
    );
}

#[test]
fn update_from_analyze_cancellation_leaves_no_partial_effect() {
    check_form(
        "update-from",
        (10, 1),
        (14, 1),
        "update;assignments: 1;filter: none;returning: present;operation_id: none;actual_rows: 2",
    );
}

#[test]
fn delete_using_analyze_cancellation_leaves_no_partial_effect() {
    check_form(
        "delete-using",
        (11, 1),
        (15, 1),
        "delete;filter: none;returning: present;operation_id: none;actual_rows: 2",
    );
}

#[test]
fn merge_analyze_cancellation_leaves_no_partial_effect() {
    check_form("merge", (24, 1), (28, 1), "merge;when_clauses: 3;");
}

/// `EXPLAIN (VERBOSE)` の列の導出（ANALYZE なし）は確認点も poll も通らない。どの位置の発火・既に過ぎた期限を張っても中断されず、
/// 中断なしと同じ結果になり、書き込みも無い（較正の総数 0 を DDL を積む世界・基準の世界・他テナントあり・なしで固定する）。
#[test]
fn verbose_passes_no_check_site_and_is_never_interrupted() {
    for (name, sql) in FORMS.iter().take(2) {
        for (ddl_in_tx, others) in [(true, false), (false, false), (true, true), (false, true)] {
            let label = format!("sql4048-v-{name}-{ddl_in_tx}-{others}");
            let sw = sweep(&label, sql, ddl_in_tx, others);
            assert_eq!(sw.calibration, (0, 0), "{label}");
            assert!(
                sw.applied.starts_with("EXPLAIN ["),
                "{label}: {}",
                sw.applied
            );
            assert!(sw.applied.contains("[InTransaction]"), "{label}");
            // 位置 0 の発火・期限切れを張っても同じ。
            let w = sweep_world(&format!("{label}-z"));
            seed(&w, !ddl_in_tx, others);
            let mut s = owner_session();
            let mut t = begin_with_ddl(&w, &mut s, ddl_in_tx);
            let before = probes(&w, &mut s, &mut t);
            let r = {
                let _g = install_fire_after_checks_counting_immediate(0);
                let _d = DeadlineScope::install(StatementDeadline::at(Instant::now()));
                fire(&w, &mut s, &mut t, sql)
            };
            assert_eq!(r, sw.applied, "{label}");
            assert_eq!(probes(&w, &mut s, &mut t), before, "{label}: no write");
        }
    }
}
