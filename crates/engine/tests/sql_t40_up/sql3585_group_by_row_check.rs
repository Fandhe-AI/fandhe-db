//! GROUP BY の索引の列挙形のスロットループの中断確認を N 行ごとにする変更（Issue #3585・SQL-71 のポインタ。
//! 設計記録: `docs/design/aggregate-loop-regression.md`）の結合テスト。`sql3208_aggregate_row_check.rs` と同じ
//! 観点を固定する。全走査・候補走査形・JOIN 集約は計測で採用しなかったため確認が行ごとのままで、
//! それらの中断・結果・RLS・明示 Tx の契約もここで固定する。
//!
//! 確認回数（`checks_seen`）で「列挙形の確認が行数ではなく ⌈行数/N⌉ 回になった」ことを固定し、
//! どの確認点でも `57014` で中断されること、結果が従来と一致すること、RLS で不可視な行だけの走査でも
//! 中断できること、明示 Tx の中断後に `25P02`・`ROLLBACK` で復帰できることを確かめる。
//! 時計・sleep には依存しない。

use std::time::{Duration, Instant};

use engine::core::EngineCore;
use engine::interrupt::{
    checks_seen, install_fire_after_checks, DeadlineScope, InterruptReason, InterruptScope,
    StatementDeadline,
};
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::mode::SessionState;
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::temp_db;
use temp_db::{unique_db_path, CleanupGuard};

/// `engine::interrupt::ROW_CHECK_INTERVAL` と同じ（行ループ局所の間引き間隔）。
const N: u64 = 1024;
const ROWS: u64 = 2 * N + 452;

/// 経路ごとの SQL。EXPLAIN の `access_path` で経路を確かめる（`paths_are_the_intended_ones`）。
const FULL: &str = "SELECT g, k, COUNT(*), SUM(v) FROM t GROUP BY g, k";
const ENUM: &str = "SELECT k, SUM(v), MAX(v) FROM t GROUP BY k";
const CAND: &str = "SELECT k, SUM(v) FROM t WHERE g = 'g1' GROUP BY k";
const JOIN: &str = "SELECT t.k, COUNT(*), SUM(u.w) FROM t JOIN u ON t.n = u.n GROUP BY t.k";
const QUERIES: &[&str] = &[FULL, ENUM, CAND, JOIN];

fn ctx_of(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn alice() -> PolicyContext {
    ctx_of("alice")
}

fn open(label: &str) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(label);
    let storage = Storage::open(&path).expect("open storage");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    let mut session = SessionState::default();
    session.allow_ddl();
    for ddl in [
        "CREATE TABLE t (id BIGINT PRIMARY KEY, embedding VECTOR(2) NOT NULL, k TEXT, g TEXT, n INTEGER, v INTEGER)",
        "CREATE TABLE u (id BIGINT PRIMARY KEY, n INTEGER, w INTEGER)",
    ] {
        core.execute_sql_in_session(&alice(), &mut session, ddl)
            .unwrap_or_else(|e| panic!("ddl {ddl}: {e:?}"));
    }
    core.execute_insert_sql(
        &alice(),
        "INSERT INTO u (id, n, w) VALUES (0, 0, 100), (1, 1, 200), (2, 2, 300), (3, 3, 400)",
    )
    .expect("seed u");
    (core, CleanupGuard(path))
}

/// `[from, to)` を投入する。k は 4 値と NULL、g は 7 値（`g0`〜`g6`）、n は 0〜5（u には 0〜3 だけある）。
fn seed(core: &EngineCore, ctx: &PolicyContext, from: u64, to: u64) {
    let mut id = from;
    while id < to {
        let end = (id + 60).min(to);
        let values: Vec<String> = (id..end)
            .map(|i| {
                let k = if i % 5 == 4 {
                    "NULL".to_string()
                } else {
                    format!("'k{}'", i % 5)
                };
                format!(
                    "({i}, '[1.0, 0.0]', {k}, 'g{}', {}, {})",
                    i % 7,
                    i % 6,
                    i % 11
                )
            })
            .collect();
        core.execute_insert_sql(
            ctx,
            &format!(
                "INSERT INTO t (id, embedding, k, g, n, v) VALUES {}",
                values.join(", ")
            ),
        )
        .expect("seed t");
        id = end;
    }
}

fn run(core: &EngineCore, ctx: &PolicyContext, sql: &str) -> Result<SqlOutcome, SqlSurfaceError> {
    core.execute_sql_in_session(ctx, &mut SessionState::default(), sql)
}

fn shown(core: &EngineCore, ctx: &PolicyContext, sql: &str) -> String {
    format!(
        "{:?}",
        run(core, ctx, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"))
    )
}

/// 各 SQL が狙った経路（全走査・索引の列挙形・索引の候補走査形）に入ることを固定する。経路が変わると
/// 以降の確認回数の検査が別のループを測ってしまうため。
#[test]
fn sql3585_paths_are_the_intended_ones() {
    let (core, _g) = open("sql3585-path");
    seed(&core, &alice(), 0, ROWS);
    for (sql, path) in [
        (FULL, "full_scan"),
        (ENUM, "scalar_index_group_enumeration"),
        (CAND, "scalar_index_candidates"),
    ] {
        // 索引は初回の走査で構築されるため、2 回流してから確かめる。
        for _ in 0..2 {
            run(&core, &alice(), sql).expect(sql);
        }
        let plan = shown(&core, &alice(), &format!("EXPLAIN {sql}"));
        assert!(plan.contains(path), "{sql}: {plan}");
    }
}

/// 列挙形の確認回数が行数ではなく ⌈行数/N⌉ にグループごとの確認を足した水準になる（最適化の回帰ピン）。
/// 全走査・候補走査形・JOIN 集約は行ごとの確認が残るため対象にしない。
#[test]
fn sql3585_enumeration_checks_scale_with_interval_not_rows() {
    let (core, _g) = open("sql3585-count");
    seed(&core, &alice(), 0, ROWS);
    // 1 回目は索引を構築する走査、2 回目以降が索引の消費（列挙形）。
    for _ in 0..3 {
        let _probe = install_fire_after_checks(u32::MAX);
        run(&core, &alice(), ENUM).expect(ENUM);
        let seen = checks_seen();
        assert!(seen >= 1, "first slot must be checked");
        assert!(u64::from(seen) < ROWS / 8, "seen={seen} not per-row");
    }
}

/// 全走査は行ごとの確認のまま（採用しなかった形の前提を固定する。確認回数が行数の水準にある）。
#[test]
fn sql3585_full_scan_still_checks_per_row() {
    let (core, _g) = open("sql3585-fullscan");
    seed(&core, &alice(), 0, ROWS);
    let _probe = install_fire_after_checks(u32::MAX);
    run(&core, &alice(), FULL).expect(FULL);
    assert!(u64::from(checks_seen()) >= ROWS, "seen={}", checks_seen());
}

/// 列挙形でも、グループごとの確認（グループ値ごと・確定・射影）とソート直後の確認が残っている。
/// スロットの確認を間引いてもグループごとの確認までは減らさない。
#[test]
fn sql3585_group_stage_checks_remain() {
    let (core, _g) = open("sql3585-stage");
    seed(&core, &alice(), 0, ROWS);
    run(&core, &alice(), ENUM).expect(ENUM);
    let groups = match run(&core, &alice(), ENUM).expect(ENUM) {
        SqlOutcome::Query(q) => q.rows.len() as u32,
        other => panic!("unexpected outcome: {other:?}"),
    };
    let _probe = install_fire_after_checks(u32::MAX);
    run(&core, &alice(), ENUM).expect(ENUM);
    let seen = checks_seen();
    // グループごとに 2 回以上、ソート直後で 1 回、スロットの最初の確認で 1 回以上。
    assert!(seen > groups * 2, "seen={seen} groups={groups}");
}

/// どの確認点で発火しても 57014 になり、全確認点を通れば成功する（JOIN 集約は確認点が多いため間引いて確かめる）。
#[test]
fn sql3585_every_check_point_can_interrupt() {
    let (core, _g) = open("sql3585-fire");
    seed(&core, &alice(), 0, ROWS);
    for sql in QUERIES {
        for _ in 0..2 {
            let total = {
                let _p = install_fire_after_checks(u32::MAX);
                run(&core, &alice(), sql).expect(sql);
                checks_seen()
            };
            let step = (total / 48).max(1);
            let mut n = 0;
            while n < total {
                let _p = install_fire_after_checks(n);
                let e = run(&core, &alice(), sql).expect_err(sql);
                assert_eq!(e.wire_code(), "57014", "{sql} n={n}");
                n += step;
            }
            // 末尾付近は間引かずに確かめる（ソート直後・出力射影の確認点）。
            for n in total.saturating_sub(8)..total {
                let _p = install_fire_after_checks(n);
                let e = run(&core, &alice(), sql).expect_err(sql);
                assert_eq!(e.wire_code(), "57014", "{sql} n={n}");
            }
            let _p = install_fire_after_checks(total);
            run(&core, &alice(), sql).expect(sql);
        }
    }
}

/// `InterruptScope` の poll が 2 回目で発火しても 57014（部分結果を返さない）。候補走査形は候補が
/// N 件に満たず評価が 1 回だけなので対象にしない。
#[test]
fn sql3585_liveness_poll_fires_on_later_interval() {
    let (core, _g) = open("sql3585-poll");
    seed(&core, &alice(), 0, ROWS);
    for sql in [FULL, ENUM, JOIN] {
        let mut calls = 0u32;
        let _s = InterruptScope::install(Box::new(move || {
            calls += 1;
            (calls >= 2).then_some(InterruptReason::ClientGone)
        }));
        let e = run(&core, &alice(), sql).expect_err(sql);
        assert_eq!(e.wire_code(), "57014", "{sql}");
    }
}

/// スコープ無し・遠い期限・発火しない poll の 3 条件で結果が完全に一致する（NULL グループ・空集合を含む）。
#[test]
fn sql3585_results_identical_with_and_without_scopes() {
    let (core, _g) = open("sql3585-same");
    seed(&core, &alice(), 0, ROWS);
    let mut queries: Vec<&str> = QUERIES.to_vec();
    queries.push("SELECT k, SUM(v) FROM t WHERE g = 'none' GROUP BY k");
    queries.push("SELECT g, COUNT(*) FROM t WHERE id < 0 GROUP BY g, k");
    let base: Vec<String> = queries.iter().map(|q| shown(&core, &alice(), q)).collect();
    {
        let _d = DeadlineScope::install(StatementDeadline::after(
            Instant::now(),
            Duration::from_secs(3600),
        ));
        for (q, b) in queries.iter().zip(&base) {
            assert_eq!(&shown(&core, &alice(), q), b, "{q}");
        }
    }
    let _s = InterruptScope::install(Box::new(|| None));
    for (q, b) in queries.iter().zip(&base) {
        assert_eq!(&shown(&core, &alice(), q), b, "{q}");
    }
}

/// RLS: 他テナントの行が 2 区間以上続いても結果は自テナント分だけ。期限切れなら不可視行の確認で 57014 になる。
#[test]
fn sql3585_rls_unchanged_and_invisible_rows_are_checked() {
    let (core, _g) = open("sql3585-rls");
    seed(&core, &ctx_of("bob"), 0, ROWS);
    seed(&core, &alice(), ROWS, ROWS + 3);
    // alice の 3 行だけが見える（bob の行は混ざらない）。
    let out = shown(&core, &alice(), "SELECT g, COUNT(*) FROM t GROUP BY g, k");
    assert!(!out.contains("2500"), "{out}");
    match run(
        &core,
        &alice(),
        "SELECT g, k, COUNT(*) FROM t GROUP BY g, k",
    )
    .expect("rls")
    {
        SqlOutcome::Query(q) => assert_eq!(q.rows.len(), 3, "{q:?}"),
        other => panic!("unexpected outcome: {other:?}"),
    }
    let _d = DeadlineScope::install(StatementDeadline::at(Instant::now()));
    for sql in QUERIES {
        let e = run(&core, &alice(), sql).expect_err("expired");
        assert_eq!(e.wire_code(), "57014", "{sql}");
    }
}

/// 明示 Tx の中の中断は `Failed`（25P02）にし、`ROLLBACK` で復帰できる。
#[test]
fn sql3585_explicit_tx_interrupt_then_rollback() {
    let (core, _g) = open("sql3585-tx");
    seed(&core, &alice(), 0, ROWS);
    let caller = alice();
    for sql in QUERIES {
        let mut session = SessionState::default();
        let mut txn = core.new_session_transaction();
        core.execute_sql_in_txn(&caller, &mut session, &mut txn, "BEGIN")
            .expect("begin");
        {
            let _scope = DeadlineScope::install(StatementDeadline::at(Instant::now()));
            let err = core
                .execute_sql_in_txn(&caller, &mut session, &mut txn, sql)
                .expect_err("timed out");
            assert_eq!(err.wire_code(), "57014", "{sql}");
        }
        let err = core
            .execute_sql_in_txn(&caller, &mut session, &mut txn, "SELECT * FROM u")
            .expect_err("failed transaction");
        assert_eq!(err.wire_code(), "25P02", "{sql}");
        core.execute_sql_in_txn(&caller, &mut session, &mut txn, "ROLLBACK")
            .expect("rollback");
    }
}
