//! DDL を積んだ Tx の `MERGE` の中断（`57014`。SQL-79・SQL-80 のポインタ、Issue #3977。設計記録:
//! `docs/design/explicit-transaction.md` の「#3977 の実装記録」。手本は `sql3743_cancel.rs`）。
//!
//! 文の途中のキャンセル（確認点の N 回目・`InterruptScope` の N 回目の poll）と期限切れ（`DeadlineScope`。wire-server が
//! `statement_timeout` から張る）の後に、部分適用（行・台帳）が残らず、`ROLLBACK TO` で復帰でき、同じ文の再送が
//! 台帳の `23505` にならず通常どおり適用されることを、簡易・拡張クエリの両方で固定する。位置は回数で決めるため
//! 時間（sleep・実測時間）に依存しない。

use std::cell::Cell;
use std::rc::Rc;
use std::time::Instant;

use engine::interrupt::{
    checks_seen, install_fire_after_checks_counting_immediate, DeadlineScope, InterruptReason,
    InterruptScope, StatementDeadline,
};
use engine::sql::mode::SessionState;
use engine::sql::transaction::{SessionTransaction, TransactionLimits};

use crate::sql3743_common::{ext, ok, run, shown, world_with_limits, World};
use crate::sql3977_common::*;

/// 中断の掃引の観測。`calibration` は較正（確認点・poll の総数）、`rows` は各位置の観測。
#[derive(Debug, PartialEq, Eq)]
struct Sweep {
    calibration: (u32, u32),
    /// 中断なしで流したときの結果（部分適用なしの比較対象）。
    applied: String,
    rows: Vec<String>,
}

fn fire<'a>(
    w: &'a World,
    s: &mut SessionState,
    t: &mut SessionTransaction<'a>,
    extended: bool,
) -> String {
    let r = if extended {
        ext(&w.core, "alice", s, t, M_ALL)
    } else {
        run(&w.core, "alice", s, t, M_ALL)
    };
    format!("{} [{:?}]", shown(&r), t.status())
}

fn probes<'a>(w: &'a World, s: &mut SessionState, t: &mut SessionTransaction<'a>) -> Vec<String> {
    [READ_T, READ_U]
        .iter()
        .map(|q| shown(&run(&w.core, "alice", s, t, q)))
        .collect()
}

/// 中断の後始末。`ROLLBACK TO sp` で復帰し、probe が baseline と同じ（部分適用なし）こと、同じ文を中断なしで再送すると
/// 台帳に残骸が無く通常どおり適用されること（結果は `applied` と一致）を確かめ、再送を `ROLLBACK TO sp` で戻す。
fn recover<'a>(
    w: &'a World,
    s: &mut SessionState,
    t: &mut SessionTransaction<'a>,
    extended: bool,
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
    assert_eq!(fire(w, s, t, extended), applied, "{what}: resend");
    ok(&w.core, "alice", s, t, "ROLLBACK TO sp");
    assert_eq!(probes(w, s, t), baseline, "{what}: after resend rollback");
}

/// 1 つの世界で、確認点の N 回目・poll の N 回目・期限切れのそれぞれで `MERGE` を中断し、各位置の観測を返す。
/// `ddl_in_tx` が偽なら DDL を先に確定させた基準の世界。
fn sweep(
    label: &str,
    ddl_in_tx: bool,
    extended: bool,
    others: bool,
    big_rows: usize,
    sample: bool,
) -> Sweep {
    let w = world_with_limits(
        label,
        TransactionLimits {
            max_duration: std::time::Duration::from_secs(300),
            max_statements: u32::MAX,
        },
    );
    seed(&w, !ddl_in_tx, others, big_rows);
    let mut s = owner_session();
    let mut t = begin_with_ddl(&w, &mut s, ddl_in_tx);
    ok(
        &w.core,
        "alice",
        &mut s,
        &mut t,
        "INSERT INTO t (id, body, extra) VALUES (50, 'x', 'y') USING OPERATION_ID 'o1'",
    );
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
        let r = fire(&w, &mut s, &mut t, extended);
        (r, checks_seen())
    };
    ok(&w.core, "alice", &mut s, &mut t, "ROLLBACK TO sp");
    assert_eq!(probes(&w, &mut s, &mut t), baseline, "calibration rollback");

    let mut rows = Vec::new();
    let positions: Vec<u32> = if sample {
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
            fire(&w, &mut s, &mut t, extended)
        };
        rows.push(format!("check {n}: {r}"));
        recover(
            &w,
            &mut s,
            &mut t,
            extended,
            &baseline,
            &applied,
            &format!("check {n}"),
        );
    }
    // 境界: 総数ぶん通せば完了する。
    {
        let _g = install_fire_after_checks_counting_immediate(checks);
        assert_eq!(fire(&w, &mut s, &mut t, extended), applied, "boundary");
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
            fire(&w, &mut s, &mut t, extended)
        };
        rows.push(format!("poll {fire_at}: {r}"));
        recover(
            &w,
            &mut s,
            &mut t,
            extended,
            &baseline,
            &applied,
            &format!("poll {fire_at}"),
        );
    }
    // 期限切れ（すでに過ぎた期限。時間の経過に依存しない）。
    let r = {
        let _g = DeadlineScope::install(StatementDeadline::at(Instant::now()));
        fire(&w, &mut s, &mut t, extended)
    };
    rows.push(format!("deadline: {r}"));
    recover(
        &w, &mut s, &mut t, extended, &baseline, &applied, "deadline",
    );
    // 終端: 中断なしの再実行が通り、ROLLBACK で全体を巻き戻せる。
    assert_eq!(fire(&w, &mut s, &mut t, extended), applied);
    ok(&w.core, "alice", &mut s, &mut t, "ROLLBACK");
    // 他テナントは変わらない（ROLLBACK 後も確定済みの内容のまま）。
    if others {
        for tenant in ["bob", "carol"] {
            assert_eq!(
                other_tenant_reads(&w, tenant),
                [
                    format!("SELECT 2 [1,{tenant}-a;2,{tenant}-b]"),
                    format!("SELECT 2 [1,{tenant}-ua;7,{tenant}-n]"),
                ],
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

impl Sweep {
    /// 位置の番号を除いた観測の種類（重複なし）。他テナントの行の有無で確認点の総数が変わっても、応答の種類は変わらない。
    fn kinds(&self) -> std::collections::BTreeSet<String> {
        self.rows
            .iter()
            .map(|r| r.split_once(": ").map_or(r.clone(), |(_, o)| o.to_string()))
            .collect()
    }
}

/// 中断の掃引を 4 通り（DDL を積む／基準 × 他テナントあり／なし）で流す。DDL を積む世界と基準は完全一致し、他テナントの
/// 有無では応答の種類が一致する（確認点の総数は他テナントの行を走査するぶん変わりうる）。
fn pinned(extended: bool, big_rows: usize) -> Sweep {
    let tag = format!("{extended}-{big_rows}");
    let sample = big_rows > 0;
    let a = sweep(
        &format!("sql3977-c-a-{tag}"),
        true,
        extended,
        false,
        big_rows,
        sample,
    );
    let b = sweep(
        &format!("sql3977-c-b-{tag}"),
        false,
        extended,
        false,
        big_rows,
        sample,
    );
    assert_eq!(a, b, "ddl-in-tx vs oracle");
    if !sample {
        let c = sweep(
            &format!("sql3977-c-c-{tag}"),
            true,
            extended,
            true,
            big_rows,
            sample,
        );
        let d = sweep(
            &format!("sql3977-c-d-{tag}"),
            false,
            extended,
            true,
            big_rows,
            sample,
        );
        assert_eq!(c, d, "oracle with tenants");
        assert_eq!(a.kinds(), c.kinds(), "tenant presence");
        assert_eq!(a.calibration.1, c.calibration.1, "polls");
    }
    a
}

/// 各位置の応答の種類の絶対値: 確認点・期限切れは `statement timeout`、poll は `user request`。どちらも `57014` で、文は
/// Tx を `Failed` にする（拡張クエリも同じ。`ROLLBACK TO` で復帰する）。
fn assert_kinds(s: &Sweep) {
    let kinds: Vec<String> = s.kinds().into_iter().collect();
    assert_eq!(
        kinds,
        [
            "57014: canceling statement due to statement timeout [Failed]",
            "57014: canceling statement due to user request [Failed]",
        ]
    );
}

/// 簡易クエリ: 較正の総数（確認点 28・poll 1）は計画段階と書き込み段の確認点の合計で、どの位置でも `57014`・部分適用なし
/// （行・台帳とも）・`ROLLBACK TO` で復帰・同じ文の再送が通常どおり適用される。基準の世界・他テナントの有無でも一致する。
#[test]
fn merge_cancellation_at_every_position_leaves_no_partial_effect_simple() {
    let s = pinned(false, 0);
    assert_eq!(s.calibration, (28, 1));
    assert!(
        s.applied.contains("command: Merge, rows_affected: 3"),
        "{}",
        s.applied
    );
    assert!(s.applied.ends_with("[InTransaction]"), "{}", s.applied);
    assert_kinds(&s);
}

/// 拡張クエリ（Parse・Describe・Bind・Execute の全段を中断の範囲に含める）。較正の総数は簡易クエリと同じで、同じ観測になる。
#[test]
fn merge_cancellation_at_every_position_leaves_no_partial_effect_extended() {
    let s = pinned(true, 0);
    assert_eq!(s.calibration, (28, 1));
    assert!(
        s.applied.contains("command: Merge, rows_affected: 3"),
        "{}",
        s.applied
    );
    assert_kinds(&s);
}

/// 元の行が 1,024 行を超える世界。確認点は行ごとに増える（総数 2229）ため、先頭・末尾と等間隔の位置を掃く。
#[test]
fn merge_cancellation_with_a_large_source_leaves_no_partial_effect() {
    let s = pinned(false, 1100);
    assert_eq!(s.calibration, (2229, 3));
    assert!(
        s.applied.contains("command: Merge, rows_affected: 1103"),
        "{}",
        s.applied
    );
    assert_kinds(&s);
}
