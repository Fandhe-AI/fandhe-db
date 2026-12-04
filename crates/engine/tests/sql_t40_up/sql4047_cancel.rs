//! `dropped` の Tx（SQL-80 のポインタ、Issue #4047）の簡易クエリ `COPY ... FROM STDIN` の中断（`57014`）の固定。
//! 設計記録: `docs/design/explicit-transaction.md` の「#4047 の実装記録」。手本は `sql3774_txn_dropped_copy_to.rs` の
//! 中断の掃引と `sql3977_cancel.rs`。
//!
//! 確認点の N 回目・`InterruptScope` の N 回目の poll・既に過ぎた期限のそれぞれで `COPY` を中断し、部分適用（行・索引・
//! 監査行・台帳）が残らず、Tx は `Failed` になり、`ROLLBACK TO` で復帰して同じ文の再送が通常どおり適用されることを、
//! DDL を積んだ世界と先に確定させた基準の世界の両方で固定する。位置は回数で決めるため時間に依存せず、束ねてよい。
//! 取り込み中（feed・finish）の期限切れは、開始時に写し取った期限を実時間で過ぎさせるしかないため、単独バイナリ
//! `tests/sql4047_txn_dropped_copy_from_deadline.rs` が担う。

use std::cell::Cell as StdCell;
use std::rc::Rc;
use std::time::Instant;

use engine::interrupt::{
    install_fire_after_checks_counting_immediate, DeadlineScope, InterruptReason, InterruptScope,
    StatementDeadline,
};
use engine::sql::transaction::TransactionStatus;

use crate::sql3737_common::copy_in;
use crate::sql3737_txn_update_delete_triggers::tx_ok;
use crate::sql4047_common::*;

/// 中断した位置の観測。
#[derive(Debug, PartialEq, Eq)]
struct Sweep {
    /// 較正（確認点・poll の総数）。
    calibration: (u32, u32),
    /// 中断なしで流したときの結果。
    applied: String,
    /// 各位置で得た結果の文言（`57014` だけが並ぶ）。
    outcomes: Vec<String>,
    /// 終端（COMMIT）の後の確定済みの状態（alice の別セッション・他テナント）。
    after: Vec<String>,
}

/// 中断の後始末。`ROLLBACK TO sp` で復帰し、probe が baseline と同じ（部分適用なし）こと、同じ文を中断なしで再送すると
/// 台帳に残骸が無く通常どおり適用されること（結果は `applied` と一致）を確かめ、再送を `ROLLBACK TO sp` で戻す。
fn recover_at<'a>(
    core: &'a engine::core::EngineCore,
    s: &mut engine::sql::mode::SessionState,
    t: &mut engine::sql::transaction::SessionTransaction<'a>,
    (baseline, applied, copy): (&[String], &str, &str),
    what: &str,
    r: &str,
) {
    assert!(r.starts_with("57014"), "{what}: {r}");
    assert_eq!(t.status(), TransactionStatus::Failed, "{what}");
    tx_ok(core, "alice", s, t, "ROLLBACK TO sp");
    assert_eq!(t.status(), TransactionStatus::InTransaction, "{what}");
    assert_eq!(probes_in_tx(core, s, t), baseline, "{what}: partial");
    assert_eq!(
        copy_in(core, "alice", s, t, copy),
        applied,
        "{what}: resend"
    );
    tx_ok(core, "alice", s, t, "ROLLBACK TO sp");
    assert_eq!(probes_in_tx(core, s, t), baseline, "{what}: after resend");
}

fn sweep(label: &str, ddl_in_tx: bool, others: bool, copy: &str, sample: bool) -> Sweep {
    let (core, _g, mut s) = world(label, !ddl_in_tx, others);
    let mut t = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut t, "BEGIN");
    if ddl_in_tx {
        tx_ok(&core, "alice", &mut s, &mut t, "DROP TABLE dx");
    }
    tx_ok(&core, "alice", &mut s, &mut t, "SAVEPOINT sp");
    let baseline = probes_in_tx(&core, &mut s, &mut t);

    // 較正。確認点の総数は、中断なしの通過後の `checks_seen()` からは取れない（確定処理が入れ子の `DeadlineScope` を張り、
    // drop で回数を巻き戻すため。行ストライドの確認点は入れ子の内側にある）。そこで位置ごとに発火させ、COPY が
    // 中断されずに通る最小の位置を総数とする（発火位置は入れ子の内外で同じ通し番号になる）。
    // 通るか否かは位置について単調（総数以上なら通る）なので、倍々で上限を見つけ二分探索する（Tx の文数の上限を避ける）。
    let checks = {
        let mut try_at = |n: u32| -> bool {
            let r = {
                let _g = install_fire_after_checks_counting_immediate(n);
                copy_in(&core, "alice", &mut s, &mut t, copy)
            };
            tx_ok(&core, "alice", &mut s, &mut t, "ROLLBACK TO sp");
            if r.starts_with("COPY ") {
                return true;
            }
            assert!(r.starts_with("57014"), "{label}: calibration {n}: {r}");
            false
        };
        let mut hi = 1u32;
        while !try_at(hi) {
            hi *= 2;
            assert!(hi < 1 << 20, "{label}: calibration did not converge");
        }
        let mut lo = 0u32;
        // 不変条件: lo 未満は中断される側、hi は通る側（hi == 1 のときは 0 も調べる）。
        if try_at(0) {
            hi = 0;
        }
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if try_at(mid) {
                hi = mid;
            } else {
                lo = mid + 1;
            }
        }
        hi
    };
    tx_ok(&core, "alice", &mut s, &mut t, "ROLLBACK TO sp");
    let polls = Rc::new(StdCell::new(0u32));
    let applied = {
        let c = polls.clone();
        let _g = InterruptScope::install(Box::new(move || {
            c.set(c.get() + 1);
            None
        }));
        copy_in(&core, "alice", &mut s, &mut t, copy)
    };
    tx_ok(&core, "alice", &mut s, &mut t, "ROLLBACK TO sp");
    assert!(applied.starts_with("COPY "), "{applied}");
    assert!(checks > 0 || !ddl_in_tx, "{label}: no check sites observed");

    // 位置の間引き（大データは先頭・末尾と等間隔の位置だけ）。
    let positions: Vec<u32> = if sample && checks > 6 {
        let mut v = vec![0, 1, checks / 2, checks - 2, checks - 1];
        v.dedup();
        v
    } else {
        (0..checks).collect()
    };
    let mut outcomes = Vec::new();
    for n in positions {
        let r = {
            let _g = install_fire_after_checks_counting_immediate(n);
            copy_in(&core, "alice", &mut s, &mut t, copy)
        };
        recover_at(
            &core,
            &mut s,
            &mut t,
            (&baseline, &applied, copy),
            &format!("check {n}"),
            &r,
        );
        outcomes.push(r);
    }
    for fire_at in 1..=polls.get() {
        let seen = Rc::new(StdCell::new(0u32));
        let c = seen.clone();
        let r = {
            let _g = InterruptScope::install(Box::new(move || {
                c.set(c.get() + 1);
                (c.get() == fire_at).then_some(InterruptReason::UserCancel)
            }));
            copy_in(&core, "alice", &mut s, &mut t, copy)
        };
        recover_at(
            &core,
            &mut s,
            &mut t,
            (&baseline, &applied, copy),
            &format!("poll {fire_at}"),
            &r,
        );
        outcomes.push(r);
    }
    let r = {
        let _g = DeadlineScope::install(StatementDeadline::at(Instant::now()));
        copy_in(&core, "alice", &mut s, &mut t, copy)
    };
    recover_at(
        &core,
        &mut s,
        &mut t,
        (&baseline, &applied, copy),
        "deadline",
        &r,
    );
    outcomes.push(r);

    // 復帰後は中断なしで通り、COMMIT の後に確定する。
    assert_eq!(copy_in(&core, "alice", &mut s, &mut t, copy), applied);
    tx_ok(&core, "alice", &mut s, &mut t, "COMMIT");
    let mut after = probes_auto(&core);
    after.extend(other_tenant_reads(&core));
    Sweep {
        calibration: (checks, polls.get()),
        applied,
        outcomes,
        after,
    }
}

/// 小データ: DDL 済みの Tx と基準の世界で、中断の結果・再送の結果・終端後の状態が一致する。
#[test]
fn copy_from_cancel_sweep_matches_oracle_small() {
    let a = sweep("sql4047-cancel-a", true, true, COPY_SMALL, false);
    let b = sweep("sql4047-cancel-b", false, true, COPY_SMALL, false);
    // 確認点・poll の総数は DDL 済みの Tx のほうが重ね見のぶん多くなりうるので比べず、結果の集合と再送・終端後を比べる。
    assert_eq!(a.applied, "COPY 2");
    assert_eq!(a.applied, b.applied);
    let set = |v: &[String]| -> std::collections::BTreeSet<String> { v.iter().cloned().collect() };
    assert_eq!(set(&a.outcomes), set(&b.outcomes));
    assert_eq!(a.after, b.after);
    // 較正の絶対値: 確認点は commit の内側（入れ子の期限の区間）の総数で、DDL 済みの Tx は重ね見の 2 点が加わる。poll はどちらも 1。
    // 取り込み中（feed・finish）の確認点は期限の写しを読むだけで、回数のプローブでは数えられない（単独バイナリが担う）。
    assert_eq!(a.calibration, (17, 1));
    assert_eq!(b.calibration, (15, 1));
    assert!(
        a.outcomes.iter().all(|o| o.starts_with("57014")),
        "{:?}",
        a.outcomes
    );
    // 終端後の状態: alice は元の 3 行＋取り込んだ 2 行・二次索引・主キー・監査行が揃い、他テナントは自分の行のまま
    // （alice の取り込みも同名の表も、互いの件数・エラーに現れない）。
    assert_eq!(
        a.after,
        [
            "1,1,10;2,2,20;3,3,30;10,7,70;11,8,80",
            "10",
            "10",
            "tb,INSERT,7;tb,INSERT,8",
            "bob: 10,1,99",
            "bob: ",
            "carol: 10,1,98",
            "carol: "
        ]
    );
    // 他テナントの有無で alice の観測が変わらない。
    let c = sweep("sql4047-cancel-c", true, false, COPY_SMALL, false);
    assert_eq!(c.outcomes, a.outcomes);
    assert_eq!(c.after[..4], a.after[..4]);
}

/// 大データ（2,100 行。`CHECK_STRIDE` を 2 回越える）: 間引いた位置で掃引する。確認点の総数は実測で固定する。
#[test]
fn copy_from_cancel_sweep_large_sampled() {
    let big = copy_big();
    let a = sweep("sql4047-cancel-big-a", true, true, &big, true);
    let b = sweep("sql4047-cancel-big-b", false, true, &big, true);
    assert_eq!(a.applied, "COPY 2100");
    assert_eq!(a.applied, b.applied);
    assert_eq!(a.after, b.after);
    assert_eq!(a.calibration.1, b.calibration.1);
    // 確認点は取り込んだ行ごとの書き込みループの内側（commit の途中）にも並ぶ。行数（2,100）を超える数の位置があるので、
    // 間引いた位置（先頭・中央・末尾）は commit が行を一部書いた後にも着地する。DDL 済みの Tx の重ね見は 2 点だけ多い。
    assert!(a.calibration.0 > 2100, "{:?}", a.calibration);
    assert_eq!(a.calibration.0, b.calibration.0 + 2);
}

/// 中断から復帰した後、終端の形（COMMIT・ROLLBACK・DDL の前と後の SAVEPOINT への `ROLLBACK TO`）ごとに、終端後の
/// autocommit の状態が基準の世界と一致する。
#[test]
fn cancel_then_terminal_forms_match_oracle() {
    let run = |ddl_in_tx: bool, form: &str| -> Vec<String> {
        let (core, _g, mut s) = world(
            &format!("sql4047-term-{ddl_in_tx}-{}", form.replace(' ', "")),
            !ddl_in_tx,
            true,
        );
        let mut t = core.new_session_transaction();
        tx_ok(&core, "alice", &mut s, &mut t, "BEGIN");
        tx_ok(&core, "alice", &mut s, &mut t, "SAVEPOINT before");
        if ddl_in_tx {
            tx_ok(&core, "alice", &mut s, &mut t, "DROP TABLE dx");
        }
        tx_ok(&core, "alice", &mut s, &mut t, "SAVEPOINT sp");
        let r = {
            let _g = DeadlineScope::install(StatementDeadline::at(Instant::now()));
            copy_in(&core, "alice", &mut s, &mut t, COPY_SMALL)
        };
        assert!(r.starts_with("57014"), "{r}");
        tx_ok(&core, "alice", &mut s, &mut t, "ROLLBACK TO sp");
        assert!(copy_in(&core, "alice", &mut s, &mut t, COPY_SMALL).starts_with("COPY 2"));
        match form {
            "ROLLBACK TO before" => {
                tx_ok(&core, "alice", &mut s, &mut t, "ROLLBACK TO before");
                tx_ok(&core, "alice", &mut s, &mut t, "COMMIT");
            }
            other => {
                tx_ok(&core, "alice", &mut s, &mut t, other);
            }
        }
        let mut v = probes_auto(&core);
        v.extend(other_tenant_reads(&core));
        v
    };
    for form in ["COMMIT", "ROLLBACK", "ROLLBACK TO before"] {
        let got = run(true, form);
        let want = run(false, form);
        if form == "ROLLBACK TO before" {
            // 基準の世界では DDL が確定済みなので、DDL の前の SAVEPOINT へ戻しても `dx` は消えたまま、COPY の行だけが戻る。
            assert_eq!(got[0], "1,1,10;2,2,20;3,3,30", "{form}");
            assert_eq!(want[0], got[0], "{form}");
        } else if form == "COMMIT" {
            assert_eq!(got[0], "1,1,10;2,2,20;3,3,30;10,7,70;11,8,80");
            assert_eq!(got, want, "{form}");
        } else {
            assert_eq!(got[0], "1,1,10;2,2,20;3,3,30", "{form}");
            assert_eq!(got, want, "{form}");
        }
        assert_eq!(got[4..], want[4..], "{form}: other tenants");
        assert_eq!(got[4], "bob: 10,1,99", "{form}");
    }
}
