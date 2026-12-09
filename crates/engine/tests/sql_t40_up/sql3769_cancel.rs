//! DDL を積んだ Tx のビュー経由の `INSERT ... SELECT` の中断（`57014`。SQL-80 のポインタ、Issue #3769。設計記録:
//! `docs/design/explicit-transaction.md` の「#3769 の実装記録」。手本は `sql3743_cancel.rs`）。
//!
//! 確認点の N 回目で中断した文は部分適用（行）を残さず、`ROLLBACK TO` で復帰でき、確認点の総数は DDL を先に確定させた世界の
//! Tx と同じになる（ビュー読み取りの区間が確認点を増やさない）。位置は回数で決めるため時間に依存しない。

use engine::interrupt::{checks_seen, install_fire_after_checks_counting_immediate};
use engine::sql::transaction::TransactionStatus;

use crate::sql3743_common::{ok, operator, run, shown};
use crate::sql3769_common::built;

const INSERT_FROM_VIEW: &str = "INSERT INTO t (id, body) SELECT id, body FROM vw";
const DDL: &str = "ALTER TABLE u ADD COLUMN extra TEXT";

/// 世界を組み、`ddl_in_tx` なら DDL を Tx に積む（偽なら先に確定済みの基準）。確認点の総数と、各位置で中断した後の観測を返す。
fn sweep(label: &str, ddl_in_tx: bool) -> (u32, Vec<String>) {
    let w = built(label, if ddl_in_tx { &[] } else { &[DDL] });
    let mut s = operator("alice");
    let mut t = w.core.new_session_transaction();
    ok(&w.core, "alice", &mut s, &mut t, "BEGIN");
    if ddl_in_tx {
        ok(&w.core, "alice", &mut s, &mut t, DDL);
    }
    ok(&w.core, "alice", &mut s, &mut t, "SAVEPOINT sp");
    let checks = {
        let _g = install_fire_after_checks_counting_immediate(u32::MAX);
        let r = run(&w.core, "alice", &mut s, &mut t, INSERT_FROM_VIEW);
        assert!(shown(&r).starts_with("Insert"), "{}", shown(&r));
        checks_seen()
    };
    ok(&w.core, "alice", &mut s, &mut t, "ROLLBACK TO sp");
    let mut out = Vec::new();
    for n in 0..checks {
        let r = {
            let _g = install_fire_after_checks_counting_immediate(n);
            run(&w.core, "alice", &mut s, &mut t, INSERT_FROM_VIEW)
        };
        assert_eq!(t.status(), TransactionStatus::Failed, "check {n}");
        out.push(shown(&r));
        ok(&w.core, "alice", &mut s, &mut t, "ROLLBACK TO sp");
        // 部分適用が残らない。
        assert_eq!(
            shown(&run(&w.core, "alice", &mut s, &mut t, "SELECT id FROM t")),
            "SELECT 0 []",
            "check {n}: partial application"
        );
    }
    // 境界: 総数ぶん通せば完了する。
    {
        let _g = install_fire_after_checks_counting_immediate(checks);
        let r = run(&w.core, "alice", &mut s, &mut t, INSERT_FROM_VIEW);
        assert_eq!(
            shown(&r),
            "Insert(InsertOutcome { rows_affected: 3, incremental: None })"
        );
    }
    ok(&w.core, "alice", &mut s, &mut t, "ROLLBACK");
    (checks, out)
}

#[test]
fn cancelled_view_insert_select_leaves_no_partial_effect_and_matches_the_oracle() {
    let (checks_a, out_a) = sweep("c3769-a", true);
    let (checks_b, out_b) = sweep("c3769-b", false);
    assert_eq!(checks_a, checks_b, "check point count");
    assert_eq!(out_a, out_b);
    assert!(out_a
        .iter()
        .all(|o| o.starts_with("57014: canceling statement")));
}
