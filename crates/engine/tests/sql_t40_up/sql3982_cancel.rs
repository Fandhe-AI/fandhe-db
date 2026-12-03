//! `dropped` の Tx の `INSERT`・`INSERT ... SELECT`（`ON CONFLICT DO UPDATE` を含む）のトリガ発火の中断（`57014`。
//! SQL-80・TABLE-45 のポインタ、Issue #3982。設計記録: `docs/design/explicit-transaction.md` の「#3982 の実装記録」。
//! 手本は `sql3977_cancel.rs`。既存の `sql3772_tenants_rewind_cancel` の `dropped-insert` セル〔SELECT・簡易・AFTER ROW のみ〕
//! を、文 5 形 × 簡易・拡張 × 全トリガ種別へ広げる）。
//!
//! 文の途中のキャンセル（確認点の N 回目・`InterruptScope` の N 回目の poll）と期限切れ（`DeadlineScope`）の後に、部分適用
//! （対象表・監査行・子表・台帳）が残らず、`ROLLBACK TO` で復帰でき、同じ operation id の再送が台帳の `23505` にならず
//! 通常どおり適用されることを固定する。DDL を積んだ Tx と、同じ DDL を autocommit で先に確定させた基準の世界は、掃引の全体
//! （較正の確認点・poll の総数を含む）が一致する。位置は回数で決めるため時間に依存しない。

use std::cell::Cell;
use std::rc::Rc;
use std::time::Instant;

use engine::interrupt::{
    checks_seen, install_fire_after_checks_counting_immediate, DeadlineScope, InterruptReason,
    InterruptScope, StatementDeadline,
};
use engine::sql::mode::SessionState;
use engine::sql::transaction::{SessionTransaction, TransactionLimits};

use crate::sql3743_common::{ext, ok, operator, run, shown, world_with_limits, World};
use crate::sql3982_common::*;

/// 中断の掃引の観測。`calibration` は較正（確認点・poll の総数）、`rows` は各位置の観測。
#[derive(Debug, PartialEq, Eq)]
struct Sweep {
    calibration: (u32, u32),
    /// 中断なしで流したときの結果（部分適用なしの比較対象）。
    applied: String,
    rows: Vec<String>,
}

impl Sweep {
    /// 位置の番号を除いた観測の種類。他テナントの行の有無で総数が変わっても、応答の種類は変わらない。
    fn normalized_kinds(&self) -> std::collections::BTreeSet<String> {
        self.kinds()
            .into_iter()
            .map(|k| k.replace(" [InTransaction]", " [Failed]"))
            .collect()
    }

    fn kinds(&self) -> std::collections::BTreeSet<String> {
        self.rows
            .iter()
            .map(|r| r.split_once(": ").map_or(r.clone(), |(_, o)| o.to_string()))
            .collect()
    }
}

fn fire<'a>(
    w: &'a World,
    s: &mut SessionState,
    t: &mut SessionTransaction<'a>,
    extended: bool,
    sql: &str,
) -> String {
    let r = if extended {
        ext(&w.core, "alice", s, t, sql)
    } else {
        run(&w.core, "alice", s, t, sql)
    };
    format!("{} [{:?}]", shown(&r), t.status())
}

/// 中断の後始末。`ROLLBACK TO sp` で復帰し、probe が baseline と同じ（部分適用なし）こと、同じ文を中断なしで再送すると
/// 台帳に残骸が無く通常どおり適用されること（結果は `applied` と一致）を確かめ、再送を `ROLLBACK TO sp` で戻す。
#[allow(clippy::too_many_arguments)]
fn recover<'a>(
    w: &'a World,
    s: &mut SessionState,
    t: &mut SessionTransaction<'a>,
    extended: bool,
    sql: &str,
    baseline: &[String],
    applied: &str,
    what: &str,
) {
    ok(&w.core, "alice", s, t, "ROLLBACK TO sp");
    assert_eq!(
        format!("{:?}", t.status()),
        "InTransaction",
        "{what}: recovered"
    );
    assert_eq!(probes(w, s, t), baseline, "{what}: partial application");
    assert_eq!(fire(w, s, t, extended, sql), applied, "{what}: resend");
    ok(&w.core, "alice", s, t, "ROLLBACK TO sp");
    assert_eq!(probes(w, s, t), baseline, "{what}: after resend rollback");
}

fn sweep(
    label: &str,
    form: usize,
    ddl_in_tx: bool,
    extended: bool,
    others: bool,
    big_rows: usize,
) -> Sweep {
    let sql = FORMS[form].1;
    let w = world_with_limits(
        label,
        TransactionLimits {
            max_duration: std::time::Duration::from_secs(300),
            max_statements: u32::MAX,
        },
    );
    seed(&w, form, !ddl_in_tx, others, big_rows);
    let committed_before = committed_probes(&w);
    let mut s = operator("alice");
    let mut t = begin_with_drop(&w, &mut s, ddl_in_tx);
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
        let r = fire(&w, &mut s, &mut t, extended, sql);
        (r, checks_seen())
    };
    assert!(applied.ends_with("[InTransaction]"), "{applied}");
    ok(&w.core, "alice", &mut s, &mut t, "ROLLBACK TO sp");
    assert_eq!(probes(&w, &mut s, &mut t), baseline, "calibration rollback");

    let mut rows = Vec::new();
    let positions: Vec<u32> = if big_rows > 0 {
        // 大きい世界は位置が数千あるため、先頭・末尾と等間隔の位置だけを掃く（較正の総数は全位置の根拠）。
        let step = (checks / 10).max(1);
        let mut v: Vec<u32> = (0..checks).step_by(step as usize).collect();
        v.extend([checks.saturating_sub(2), checks.saturating_sub(1)]);
        v.dedup();
        v
    } else {
        (0..checks).collect()
    };
    for n in positions {
        let r = {
            let _g = install_fire_after_checks_counting_immediate(n);
            fire(&w, &mut s, &mut t, extended, sql)
        };
        rows.push(format!("check {n}: {r}"));
        recover(
            &w,
            &mut s,
            &mut t,
            extended,
            sql,
            &baseline,
            &applied,
            &format!("check {n}"),
        );
    }
    // 境界: 総数ぶん通せば完了する。
    {
        let _g = install_fire_after_checks_counting_immediate(checks);
        assert_eq!(fire(&w, &mut s, &mut t, extended, sql), applied, "boundary");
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
            fire(&w, &mut s, &mut t, extended, sql)
        };
        rows.push(format!("poll {fire_at}: {r}"));
        recover(
            &w,
            &mut s,
            &mut t,
            extended,
            sql,
            &baseline,
            &applied,
            &format!("poll {fire_at}"),
        );
    }
    // 期限切れ（すでに過ぎた期限。時間の経過に依存しない）。
    let r = {
        let _g = DeadlineScope::install(StatementDeadline::at(Instant::now()));
        fire(&w, &mut s, &mut t, extended, sql)
    };
    rows.push(format!("deadline: {r}"));
    recover(
        &w, &mut s, &mut t, extended, sql, &baseline, &applied, "deadline",
    );
    // 終端: 中断なしの再実行が通り、ROLLBACK で全体を巻き戻せる。
    assert_eq!(fire(&w, &mut s, &mut t, extended, sql), applied);
    ok(&w.core, "alice", &mut s, &mut t, "ROLLBACK");
    // ROLLBACK の後は確定済みの状態に何も残らず、他テナントも変わらない（行はテナントごと。alice の中断が波及しない）。
    assert_eq!(committed_probes(&w), committed_before, "committed state");
    if others {
        for tenant in ["bob", "carol"] {
            assert_eq!(
                other_tenant_reads(&w, tenant),
                [format!("{tenant}-pre"), "1,901;10,900;20,902".to_string()],
                "{tenant}"
            );
        }
    }
    Sweep {
        calibration: (checks, polls.get()),
        applied,
        rows,
    }
}

/// 中断の掃引を 4 通り（DROP を積む／基準 × 他テナントあり／なし）で流す。DROP を積む世界と基準は完全一致し（poll 回数・
/// 確認点の総数を含む）、他テナントの有無では応答の種類と poll 回数が一致する。
fn pinned(form: usize, extended: bool, big_rows: usize) -> (Sweep, Sweep) {
    let tag = format!("{form}-{extended}-{big_rows}");
    let name = FORMS[form].0;
    let a = sweep(
        &format!("sql3982-c-a-{tag}"),
        form,
        true,
        extended,
        false,
        big_rows,
    );
    let b = sweep(
        &format!("sql3982-c-b-{tag}"),
        form,
        false,
        extended,
        false,
        big_rows,
    );
    // 全位置の観測・poll 回数・受理時の結果は基準と一致する。確認点の総数だけは DROP を積む世界が基準より多い
    // （`dropped` の Tx の計画段階で通る確認点があるため。差は `EXPECTED` が絶対値で固定する）。
    assert_eq!(a.applied, b.applied, "applied: {name}");
    assert_eq!(a.calibration.1, b.calibration.1, "polls vs oracle: {name}");
    // 応答の種類: 簡易クエリは基準と一致する。拡張クエリは DROP を積む世界の Parse の段（世代の再照合）の確認点・poll で
    // 止まると Tx が `InTransaction` のまま残る（何も適用されない）ため、Tx の状態を除いた 57014 の文言の種類が一致する。
    if extended {
        assert_eq!(
            a.normalized_kinds(),
            b.normalized_kinds(),
            "kinds vs oracle: {name}"
        );
    } else {
        assert_eq!(a.kinds(), b.kinds(), "simple kinds vs oracle: {name}");
    }
    let c = sweep(
        &format!("sql3982-c-c-{tag}"),
        form,
        true,
        extended,
        true,
        big_rows,
    );
    let d = sweep(
        &format!("sql3982-c-d-{tag}"),
        form,
        false,
        extended,
        true,
        big_rows,
    );
    assert_eq!(c.applied, d.applied, "applied with tenants: {name}");
    assert_eq!(
        c.calibration,
        (
            d.calibration.0 + (a.calibration.0 - b.calibration.0),
            d.calibration.1
        ),
        "calibration with tenants: {name}"
    );
    assert_eq!(a.kinds(), c.kinds(), "tenant presence: {name}");
    assert_eq!(a.calibration.1, c.calibration.1, "polls: {name}");
    (a, b)
}

/// 応答の種類の絶対値: 確認点・期限切れは `statement timeout`、poll は `user request`。どちらも `57014` で Tx を `Failed` にする。
fn assert_kinds(s: &Sweep) {
    let kinds: Vec<String> = s
        .kinds()
        .into_iter()
        .map(|k| k.replace(" [InTransaction]", " [Failed]"))
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect();
    assert_eq!(
        kinds,
        [
            "57014: canceling statement due to statement timeout [Failed]",
            "57014: canceling statement due to user request [Failed]",
        ]
    );
}

/// 5 形の較正値。`(DROP を積む世界の簡易の確認点, 同じく拡張の確認点, 基準の確認点, poll の総数, 受理時の件数)`。
/// 簡易は基準より確認点が 1、拡張は 5 多い（`dropped` の Tx の計画・世代の再照合の段の確認点）。poll の総数は一致する。
const EXPECTED: [(u32, u32, u32, u32, usize); 5] = [
    (42, 46, 41, 1, 2),
    (61, 65, 60, 1, 3),
    (65, 69, 64, 8, 2),
    (69, 73, 68, 8, 2),
    (44, 48, 43, 15, 1),
];

fn check_form(form: usize, extended: bool) {
    let (tx_simple, tx_ext, oracle, polls, rows) = EXPECTED[form];
    let (a, b) = pinned(form, extended, 0);
    assert_kinds(&a);
    assert_eq!(
        a.calibration,
        (if extended { tx_ext } else { tx_simple }, polls),
        "calibration (ddl in tx)"
    );
    assert_eq!(b.calibration, (oracle, polls), "calibration (oracle)");
    let want = format!("rows_affected: {rows},");
    assert!(a.applied.contains(&want), "{}", a.applied);
    // Parse の段で止まる位置（拡張の DROP を積む世界の確認点 5 と poll 1）は Tx が `InTransaction` のまま残る。簡易は 0。
    let nonfail = a
        .rows
        .iter()
        .filter(|r| r.ends_with("[InTransaction]"))
        .count();
    assert_eq!(
        nonfail,
        if extended { 6 } else { 0 },
        "non-failing positions"
    );
}

#[test]
fn insert_values_cancellation_leaves_no_partial_effect_simple() {
    check_form(0, false);
}

#[test]
fn insert_values_cancellation_leaves_no_partial_effect_extended() {
    check_form(0, true);
}

#[test]
fn insert_select_cancellation_leaves_no_partial_effect_simple() {
    check_form(1, false);
}

#[test]
fn insert_select_cancellation_leaves_no_partial_effect_extended() {
    check_form(1, true);
}

#[test]
fn insert_values_do_update_cancellation_leaves_no_partial_effect_simple() {
    check_form(2, false);
}

#[test]
fn insert_values_do_update_cancellation_leaves_no_partial_effect_extended() {
    check_form(2, true);
}

#[test]
fn insert_select_do_update_cancellation_leaves_no_partial_effect_simple() {
    check_form(3, false);
}

#[test]
fn insert_select_do_update_cancellation_leaves_no_partial_effect_extended() {
    check_form(3, true);
}

#[test]
fn do_update_cascade_to_child_trigger_cancellation_leaves_no_partial_effect_simple() {
    check_form(4, false);
}

#[test]
fn do_update_cascade_to_child_trigger_cancellation_leaves_no_partial_effect_extended() {
    check_form(4, true);
}

/// 元の行が 1,024 行を超える世界（計画段階のループの確認点が複数回通る）。先頭・末尾と等間隔の位置を掃く。
#[test]
fn insert_select_with_a_large_source_cancellation_leaves_no_partial_effect() {
    let (a, b) = pinned(1, false, 1100);
    assert_kinds(&a);
    // 確認点は行ごとに増え、DROP を積む世界は基準より 1 多い。poll は 2（行数に依らない）。
    assert_eq!(a.calibration, (1161, 2));
    assert_eq!(b.calibration, (1160, 2));
    assert!(a.applied.contains("rows_affected: 3,"), "{}", a.applied);
}
