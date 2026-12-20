//! `REFRESH ... CONCURRENTLY` の未実体化の判定が実行者の文脈の状態だけで決まることの固定（TABLE-42・Issue #4314）。
//! - 他テナントの実体・待ち・失敗・破損を変えても、実行者の SQLSTATE と文言は変わらない
//! - 実行者が未実体化なら `0A000` が適格判定の `55000` より先に出る
//! - 実行者のメタが読めないときは受理せず `0A000`（fail-closed）

use super::matview_job_tests::{new_core_with, run, run_ok, seed, TENANTS};
use super::EngineCore;

const CONC: &str = "REFRESH MATERIALIZED VIEW CONCURRENTLY mv";
const MV: &str = "CREATE MATERIALIZED VIEW mv AS SELECT body FROM docs";
const UNIQ: &str = "CREATE UNIQUE INDEX mv_u ON mv (body)";

fn assert_fixed_0a000(out: &str) {
    assert!(out.starts_with("err 0A000"), "{out}");
    for t in TENANTS {
        assert!(!out.contains(t), "固定文言: {out}");
    }
}

fn corrupt_meta(core: &EngineCore, tenant: &str) {
    // 現行世代の文脈のメタを消して「実体なし」へ倒す（decode 不能は `unreadable_meta_is_rejected_fail_closed`）。
    crate::catalog::materialized::test_support::remove_context_meta_raw(
        &core.storage,
        "mv",
        &super::matview_job_tests::ctx(tenant),
    );
}

// intentional: docs/design/matview-materialization-boundary.md
// 3.6 と 4 節（未実体化の判定は実行者の文脈キーの点読み。他テナントの世界に依存しない）
#[test]
fn first_pending_refresher_gets_0a000_regardless_of_other_tenants_worlds() {
    let mut seen = Vec::new();
    for (label, bob_materialized, extra_rows) in
        [("cs-a", true, 0u64), ("cs-b", false, 0), ("cs-c", true, 5)]
    {
        let (core, _g) = new_core_with(label, Some(&["bob", "carol"]));
        for i in 0..extra_rows {
            seed(&core.storage, "bob", 100 + i, "bb");
        }
        run_ok(&core, "bob", MV);
        core.drain_materialization_jobs_for_test(10_000);
        if !bob_materialized {
            corrupt_meta(&core, "bob");
        }
        // 前提の確認: 実体化済みの bob は索引なしで 55000、未実体化の bob は 0A000。
        let bob = run(&core, "bob", CONC);
        if bob_materialized {
            assert!(bob.starts_with("err 55000"), "{label}: {bob}");
        } else {
            assert_fixed_0a000(&bob);
        }
        // alice は注入文脈に無く、初回待ちのまま（旧実体なし）。
        let out = run(&core, "alice", CONC);
        assert_fixed_0a000(&out);
        seen.push(out);
    }
    assert!(seen.windows(2).all(|w| w[0] == w[1]), "{seen:?}");
}

// intentional: docs/design/matview-materialization-boundary.md
// 4 節（判定順: 未実体化 0A000 が適格なし 55000 より先。実体化済みで索引なしは 55000）
#[test]
fn order_is_unpopulated_first_then_eligibility() {
    let (core, _g) = new_core_with("cs-order", Some(&["alice", "bob", "carol"]));
    run_ok(&core, "bob", MV);
    core.drain_materialization_jobs_for_test(10_000);
    // alice の実体を落とす: 未実体化かつ索引なし。
    corrupt_meta(&core, "alice");
    assert_fixed_0a000(&run(&core, "alice", CONC));
    // 実体化済みの bob は索引が無いので 55000。
    let out = run(&core, "bob", CONC);
    assert!(out.starts_with("err 55000"), "{out}");
    // 索引ありの実体化済みなら成功する。
    run_ok(&core, "bob", UNIQ);
    run_ok(&core, "bob", "REFRESH MATERIALIZED VIEW mv");
    run_ok(&core, "bob", CONC);
}

// intentional: docs/design/matview-materialization-boundary.md
// 4 節（他テナントの WITH NO DATA の後に別テナントが WITH DATA しても、初回待ちの実行者は 0A000）
#[test]
fn shared_populated_flag_does_not_make_a_pending_refresher_eligible() {
    let (core, _g) = new_core_with("cs-flag", Some(&["bob", "carol"]));
    run_ok(&core, "bob", MV);
    run_ok(&core, "bob", "REFRESH MATERIALIZED VIEW mv WITH NO DATA");
    run_ok(&core, "carol", "REFRESH MATERIALIZED VIEW mv");
    let out = run(&core, "alice", CONC);
    assert_fixed_0a000(&out);
}

// intentional: docs/design/matview-materialization-boundary.md
// 4 節（共有定義への DDL の効果として受容: 他テナントの WITH NO DATA は 0A000、DROP は 42P01）
#[test]
fn shared_ddl_effects_are_accepted_differences() {
    let (core, _g) = new_core_with("cs-ddl", Some(&["alice", "bob", "carol"]));
    run_ok(&core, "alice", MV);
    core.drain_materialization_jobs_for_test(10_000);
    run_ok(&core, "bob", "REFRESH MATERIALIZED VIEW mv WITH NO DATA");
    assert_fixed_0a000(&run(&core, "alice", CONC));
    run_ok(&core, "bob", "DROP MATERIALIZED VIEW mv");
    let out = run(&core, "alice", CONC);
    assert!(out.starts_with("err 42P01"), "{out}");
}

// intentional: docs/design/matview-materialization-boundary.md
// 4 節（状態が decode できないときは受理しない: 索引なしの実体化済みなら 55000 になるところが 0A000 で拒否される）
#[test]
fn unreadable_meta_is_rejected_fail_closed() {
    let (core, _g) = new_core_with("cs-corrupt", Some(&["bob", "carol"]));
    run_ok(&core, "bob", MV);
    core.drain_materialization_jobs_for_test(10_000);
    assert!(run(&core, "bob", CONC).starts_with("err 55000"));
    crate::catalog::materialized::test_support::corrupt_context_meta_raw(
        &core.storage,
        "mv",
        &super::matview_job_tests::ctx("bob"),
    );
    assert_fixed_0a000(&run(&core, "bob", CONC));
}
