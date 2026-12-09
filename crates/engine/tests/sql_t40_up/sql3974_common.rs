//! `sql3974_*` の追加テスト（Issue #3974。SQL-80・TABLE-43 のポインタ。設計記録: `docs/design/explicit-transaction.md` の
//! 「#3974 の実装記録」）が共有する部品。DDL を同じ Tx に積んだ世界 A と、同じ DDL を先に確定させた世界 B（オラクル）に
//! 同じ文列を流し、各文の結果・Tx の状態・終端後の autocommit の読みを並べて返す。

use engine::sql::mode::SessionState;
use engine::sql::transaction::TransactionStatus;

use crate::sql3737_common::brief;
use crate::sql3743_common::{ctx, operator, run, World};
use crate::sql3769_common::built;

/// 1 本の Tx（`BEGIN` から）で `steps` を流し、各文の簡約表示と Tx の状態を返す。Tx が開いたままなら巻き戻す。
pub(crate) fn script(w: &World, tenant: &str, s: &mut SessionState, steps: &[&str]) -> Vec<String> {
    let mut t = w.core.new_session_transaction();
    let mut out = Vec::new();
    for q in std::iter::once(&"BEGIN").chain(steps.iter()) {
        let r = run(&w.core, tenant, s, &mut t, q);
        out.push(format!("{} [{:?}]", brief(&r), t.status()));
    }
    if t.status() != TransactionStatus::Idle {
        let _ = run(&w.core, tenant, s, &mut t, "ROLLBACK");
    }
    out
}

/// 終端後の autocommit の読み（運用者権限）。
pub(crate) fn read(w: &World, tenant: &str, sql: &str) -> String {
    let mut s = operator(tenant);
    brief(&w.core.execute_sql_in_session(&ctx(tenant), &mut s, sql))
}

/// 世界 A（`ddls` を Tx に積む）と世界 B（`ddls` を確定済み）の出力。`BEGIN` と `ddls` の出力は除き、`rest` の各文の
/// 出力に続けて `probes`（autocommit の読み）の結果を並べる。
pub(crate) fn run_pair(
    label: &str,
    ddls: &[&'static str],
    rest: &[&str],
    probes: &[&str],
) -> (Vec<String>, Vec<String>) {
    run_pair_with(label, &[], ddls, rest, probes)
}

/// [`run_pair`] に、両世界で先に確定させる `extra`（関数・トリガ・SCHEMA 等）を足す。
pub(crate) fn run_pair_with(
    label: &str,
    extra: &[&'static str],
    ddls: &[&'static str],
    rest: &[&str],
    probes: &[&str],
) -> (Vec<String>, Vec<String>) {
    let a = built(&format!("{label}-a"), extra);
    let both: Vec<&'static str> = extra.iter().chain(ddls.iter()).copied().collect();
    let b = built(&format!("{label}-b"), &both);
    let mut steps_a: Vec<&str> = ddls.to_vec();
    steps_a.extend_from_slice(rest);
    let mut out_a = script(&a, "alice", &mut operator("alice"), &steps_a);
    // DDL が Tx 内で失敗していないこと（失敗すると以降の比較が意味を失う）。
    assert!(
        out_a[..=ddls.len()].iter().all(|o| !o.contains("[Failed]")),
        "{out_a:?}"
    );
    out_a.drain(0..=ddls.len());
    let mut out_b = script(&b, "alice", &mut operator("alice"), rest);
    out_b.remove(0);
    for p in probes {
        out_a.push(read(&a, "alice", p));
        out_b.push(read(&b, "alice", p));
    }
    (out_a, out_b)
}
