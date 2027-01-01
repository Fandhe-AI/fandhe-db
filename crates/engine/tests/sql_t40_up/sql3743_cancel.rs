//! DDL を積んだ Tx の `SELECT ... USING PLAN` の中断（`57014`。SQL-80 のポインタ、Issue #3743。設計記録:
//! `docs/design/explicit-transaction.md` の「#3743 の実装記録」。手本は `sql3737_savepoints_and_cancel.rs`）。
//!
//! 文の途中のキャンセル（確認点の N 回目・`InterruptScope` の N 回目の poll）と期限切れ（`DeadlineScope`。wire-server が
//! `statement_timeout` から張る）の後に、部分適用が残らず、`ROLLBACK TO` で復帰できることを固定する。位置は回数で決めるため
//! 時間（sleep・実測時間）に依存しない。

use std::cell::Cell;
use std::rc::Rc;
use std::time::Instant;

use engine::interrupt::{
    checks_seen, install_fire_after_checks_counting_immediate, DeadlineScope, InterruptReason,
    InterruptScope, StatementDeadline,
};
use engine::sql::transaction::TransactionStatus;

use crate::sql3743_common::*;

const PROBES: [&str; 2] = [
    "SELECT path, body FROM files ORDER BY path",
    "SELECT path FROM files USING PLAN('find alpha') LIMIT 10",
];

fn probes<'a>(
    w: &'a World,
    s: &mut engine::sql::mode::SessionState,
    t: &mut engine::sql::transaction::SessionTransaction<'a>,
) -> Vec<String> {
    PROBES
        .iter()
        .map(|q| shown(&run(&w.core, "alice", s, t, q)))
        .collect()
}

/// 中断の後始末: Tx は `Failed`。`ROLLBACK TO sp` で復帰し、復帰後の probe は中断前と同じ（部分適用なし）。
fn recover<'a>(
    w: &'a World,
    baseline: &[String],
    what: String,
    r: String,
    t: &mut engine::sql::transaction::SessionTransaction<'a>,
    s: &mut engine::sql::mode::SessionState,
    out: &mut Vec<String>,
) {
    assert_eq!(t.status(), TransactionStatus::Failed, "{what}");
    ok(&w.core, "alice", s, t, "ROLLBACK TO sp");
    assert_eq!(t.status(), TransactionStatus::InTransaction, "{what}");
    assert_eq!(probes(w, s, t), baseline, "{what}: partial application");
    out.push(format!("{what}: {r}"));
}

/// 1 つの世界で、確認点の N 回目・poll の N 回目・期限切れのそれぞれで中断し、各回の観測（結果・Tx の状態・復帰後の probe）を返す。
/// `ddl_in_tx` が偽なら DDL を先に確定させた基準の世界。
fn sweep(label: &str, ddl_in_tx: bool) -> Vec<String> {
    let w = world(label);
    let mut s = operator("alice");
    if !ddl_in_tx {
        auto(&w, "alice", &mut s, CREATE);
    }
    let mut t = w.core.new_session_transaction();
    ok(&w.core, "alice", &mut s, &mut t, "BEGIN");
    if ddl_in_tx {
        ok(&w.core, "alice", &mut s, &mut t, CREATE);
    }
    ok(
        &w.core,
        "alice",
        &mut s,
        &mut t,
        "INSERT INTO files (path, body) VALUES ('a.md', 'alpha') USING OPERATION_ID 'o1'",
    );
    ok(&w.core, "alice", &mut s, &mut t, "SAVEPOINT sp");
    let baseline = probes(&w, &mut s, &mut t);
    assert_eq!(baseline, ["SELECT 1 [a.md,alpha]", "SELECT 1 [a.md]"]);
    let mut out = Vec::new();

    // 較正: 確認点・poll の総数（0 回なら「通らない」ことも固定になる）。
    let checks = {
        let _g = install_fire_after_checks_counting_immediate(u32::MAX);
        let r = run(&w.core, "alice", &mut s, &mut t, SELECT);
        assert_eq!(shown(&r), "SELECT 1 [a.md]");
        checks_seen()
    };
    // LLM を待つ前後の 2 点、埋め込みの直後の 1 点、走査の 1 点、検索の前後の 2 点。
    assert_eq!(checks, 6, "the statement passes exactly six check points");
    let polls = Rc::new(Cell::new(0u32));
    {
        let c = polls.clone();
        let _g = InterruptScope::install(Box::new(move || {
            c.set(c.get() + 1);
            None
        }));
        assert!(run(&w.core, "alice", &mut s, &mut t, SELECT).is_ok());
    }
    assert_eq!(polls.get(), 6);

    // 確認点の N 回目（N < 総数）で中断。
    for n in 0..checks {
        let r = {
            let _g = install_fire_after_checks_counting_immediate(n);
            run(&w.core, "alice", &mut s, &mut t, SELECT)
        };
        let shown_r = shown(&r);
        recover(
            &w,
            &baseline,
            format!("check {n}"),
            shown_r,
            &mut t,
            &mut s,
            &mut out,
        );
    }
    // 境界: 総数ぶん通せば完了する。
    {
        let _g = install_fire_after_checks_counting_immediate(checks);
        let r = run(&w.core, "alice", &mut s, &mut t, SELECT);
        assert_eq!(shown(&r), "SELECT 1 [a.md]", "boundary");
    }
    // poll の N 回目。
    for fire_at in 1..=polls.get() {
        let seen = Rc::new(Cell::new(0u32));
        let c = seen.clone();
        let r = {
            let _g = InterruptScope::install(Box::new(move || {
                c.set(c.get() + 1);
                (c.get() == fire_at).then_some(InterruptReason::UserCancel)
            }));
            run(&w.core, "alice", &mut s, &mut t, SELECT)
        };
        let shown_r = shown(&r);
        recover(
            &w,
            &baseline,
            format!("poll {fire_at}"),
            shown_r,
            &mut t,
            &mut s,
            &mut out,
        );
    }
    // 期限切れ（すでに過ぎた期限。時間の経過に依存しない）。
    let r = {
        let _g = DeadlineScope::install(StatementDeadline::at(Instant::now()));
        run(&w.core, "alice", &mut s, &mut t, SELECT)
    };
    let shown_r = shown(&r);
    recover(
        &w,
        &baseline,
        "deadline".to_string(),
        shown_r,
        &mut t,
        &mut s,
        &mut out,
    );
    // 復帰後は中断なしで同じ文が通り、ROLLBACK で全体を巻き戻せる。
    assert_eq!(
        shown(&run(&w.core, "alice", &mut s, &mut t, SELECT)),
        "SELECT 1 [a.md]"
    );
    ok(&w.core, "alice", &mut s, &mut t, "ROLLBACK");
    out
}

/// どの確認点・どの poll・期限切れで止まっても `57014`・部分適用なし・`ROLLBACK TO` で復帰でき、基準の世界と文言まで一致する。
#[test]
fn cancellation_and_expired_deadline_leave_no_partial_effect_and_match_the_oracle() {
    let a = sweep("sql3743-cancel-a", true);
    let b = sweep("sql3743-cancel-b", false);
    assert_eq!(a, b);
    assert_eq!(
        a,
        [
            "check 0: 57014: canceling statement due to statement timeout",
            "check 1: 57014: canceling statement due to statement timeout",
            "check 2: 57014: canceling statement due to statement timeout",
            "check 3: 57014: canceling statement due to statement timeout",
            "check 4: 57014: canceling statement due to statement timeout",
            "check 5: 57014: canceling statement due to statement timeout",
            "poll 1: 57014: canceling statement due to user request",
            "poll 2: 57014: canceling statement due to user request",
            "poll 3: 57014: canceling statement due to user request",
            "poll 4: 57014: canceling statement due to user request",
            "poll 5: 57014: canceling statement due to user request",
            "poll 6: 57014: canceling statement due to user request",
            "deadline: 57014: canceling statement due to statement timeout",
        ]
    );
}

/// Tx の文数の上限（`TransactionLimits::max_statements`）は DDL 済みの Tx の `USING PLAN` にも効く。上限を超えた文は LLM を
/// 呼ぶ前に拒否され（プロンプトが増えない）、DDL を同じ数だけ積んだ基準の世界と SQLSTATE・文言・回数まで一致する。
/// Tx の持続時間の上限は時間依存のため `tests/sql3743_txn_duration.rs` に単独で置く。
#[test]
fn statement_count_limit_applies_before_the_planner_is_called() {
    use engine::sql::transaction::TransactionLimits;
    let limits = TransactionLimits {
        max_duration: std::time::Duration::from_secs(20),
        max_statements: 6,
    };
    let run_world = |label: &str, ddl_in_tx: bool| -> (usize, String, usize) {
        let w = world_with_limits(label, limits);
        let mut s = operator("alice");
        if !ddl_in_tx {
            auto(&w, "alice", &mut s, CREATE);
        }
        let mut t = w.core.new_session_transaction();
        ok(&w.core, "alice", &mut s, &mut t, "BEGIN");
        // 文数を揃えるため、DDL を積む世界は DDL 1 文、基準の世界は同じ数の書き込み 1 文を足す。
        if ddl_in_tx {
            ok(&w.core, "alice", &mut s, &mut t, CREATE);
        } else {
            ok(&w.core, "alice", &mut s, &mut t, "SELECT path FROM files");
        }
        ok(
            &w.core,
            "alice",
            &mut s,
            &mut t,
            "INSERT INTO files (path, body) VALUES ('a.md', 'alpha') USING OPERATION_ID 'o1'",
        );
        for i in 0..20 {
            let r = run(&w.core, "alice", &mut s, &mut t, SELECT);
            if r.is_err() {
                return (i, shown(&r), w.prompt_count());
            }
        }
        panic!("the statement count limit never applied");
    };
    let a = run_world("sql3743-lim-a", true);
    let b = run_world("sql3743-lim-b", false);
    assert_eq!(a, b);
    // 4 回の `SELECT` は通り（LLM を 4 回呼び）、5 回目は上限の拒否（LLM を呼ばない）。
    assert_eq!(
        a,
        (
            4,
            "54000: payload too large: transaction exceeded duration or statement limit"
                .to_string(),
            4
        )
    );
}
