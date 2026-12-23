//! 明示トランザクション内の DDL と持続時間の上限（SQL-80・SQL-31・SQL-71・TABLE-22 のポインタ、Issue #3314。
//! 設計記録: `docs/design/explicit-transaction.md`「#3314 の実装記録」・`docs/design/transaction-limits-cli.md`）の
//! 時間依存テスト。
//!
//! `TransactionLimits::max_duration` を小さく取り、(1) 上限を過ぎた後の DDL が `54000` になること、
//! (2) 既存行を走査する DDL が走査の途中で Tx の期限に当たって `54000`・復帰不可の `Failed` になり痕跡を
//! 残さないこと、(3) 共有 writer の待機が Tx の残り時間で打ち切られることを固定する。時間計測に依存する
//! ため、他のテストと束ねない単独のバイナリにしている（`.claude/rules/coding-rust.md`）。(2) は確認点の回数で
//! 位置を決めてそこで実時計を期限まで進め、(3) の保持側は別の上限にし、(1) は sleep の下限で決まる。

use std::cell::Cell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use engine::core::EngineCore;
use engine::interrupt::InterruptScope;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::mode::SessionState;
use engine::sql::transaction::{SessionTransaction, TransactionLimits, TransactionStatus};
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

#[path = "../src/test_util/temp_db.rs"]
mod temp_db;
use temp_db::{unique_db_path, CleanupGuard};

fn new_core(label: &str, max_duration: Duration) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(label);
    let storage = Storage::open(&path).expect("open storage");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider))
        .with_transaction_limits(TransactionLimits {
            max_duration,
            max_statements: 1000,
        });
    (core, CleanupGuard(path))
}

fn ctx() -> PolicyContext {
    PolicyContext::with_visibilities("alice", [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn ddl_session() -> SessionState {
    let mut session = SessionState::default();
    session.allow_ddl();
    session
}

fn tx<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> Result<SqlOutcome, SqlSurfaceError> {
    core.execute_sql_in_txn(&ctx(), session, txn, sql)
}

fn auto(core: &EngineCore, session: &mut SessionState, sql: &str) {
    core.execute_sql_in_session(&ctx(), session, sql)
        .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
}

#[test]
fn ddl_after_the_duration_limit_is_54000_and_leaves_nothing() {
    let (core, _g) = new_core("sql80-deadline-after", Duration::from_millis(150));
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    tx(&core, &mut session, &mut txn, "BEGIN").expect("begin");
    std::thread::sleep(Duration::from_millis(400));
    let err = tx(
        &core,
        &mut session,
        &mut txn,
        "CREATE TABLE t (id BIGINT PRIMARY KEY)",
    )
    .expect_err("duration limit");
    assert_eq!(err.wire_code(), "54000");
    assert_eq!(txn.status(), TransactionStatus::Failed);
    let _ = tx(&core, &mut session, &mut txn, "ROLLBACK");
    let err = core
        .execute_sql_in_session(&ctx(), &mut session, "SELECT id FROM t")
        .expect_err("table was never created");
    assert_eq!(err.wire_code(), "42P01");
}

#[test]
fn scan_ddl_hits_the_transaction_deadline_mid_scan() {
    // 位置は時間ではなく中断確認点（poll）の回数で決める。較正で走査 DDL の総 poll 回数 K を数え、
    // 本番 run では K/2 回目の poll で Tx の期限が過ぎるまで待つ。次の確認点で期限切れが検出されるため、
    // 1 回目と 2 回目の速度差に依らず走査の途中で打ち切られる。
    // 前提: BEGIN から K/2 回目の poll までが `MAX_DURATION` に収まる（崩れたら「期限前に到達」の assert で落ちる）。
    const ROWS_PER_CHUNK: u64 = 1000;
    const CHUNKS: u64 = 32;
    const MAX_DURATION: Duration = Duration::from_secs(2);
    let path = unique_db_path("sql80-deadline-scan");
    let _guard = CleanupGuard(path.clone());
    let open_core = |max_duration: Duration| {
        let storage = Storage::open(&path).expect("open storage");
        EngineCore::from_storage(storage, Box::new(CpuScalarProvider)).with_transaction_limits(
            TransactionLimits {
                max_duration,
                max_statements: 1000,
            },
        )
    };
    // 総 poll 回数を数えるだけの poll で DDL を流し、ROLLBACK して回数を返す。
    let count_polls = |core: &EngineCore, session: &mut SessionState, sql: &str| -> u32 {
        let mut txn = core.new_session_transaction();
        tx(core, session, &mut txn, "BEGIN").expect("begin");
        let polls = Rc::new(Cell::new(0u32));
        let counter = Rc::clone(&polls);
        let guard = InterruptScope::install(Box::new(move || {
            counter.set(counter.get() + 1);
            None
        }));
        tx(core, session, &mut txn, sql).expect("calibration ddl");
        drop(guard);
        tx(core, session, &mut txn, "ROLLBACK").expect("rollback");
        polls.get()
    };
    let (total, empty_total) = {
        let core = open_core(Duration::from_secs(600));
        let mut session = ddl_session();
        auto(
            &core,
            &mut session,
            "CREATE TABLE t (id BIGINT PRIMARY KEY, k BIGINT)",
        );
        auto(
            &core,
            &mut session,
            "CREATE TABLE e (id BIGINT PRIMARY KEY, k BIGINT)",
        );
        for chunk in 0..CHUNKS {
            let values: Vec<String> = (0..ROWS_PER_CHUNK)
                .map(|i| {
                    let n = chunk * ROWS_PER_CHUNK + i + 1;
                    format!("({n}, {n})")
                })
                .collect();
            auto(
                &core,
                &mut session,
                &format!(
                    "INSERT INTO t (id, k) VALUES {} USING OPERATION_ID 'seed-{chunk}'",
                    values.join(", ")
                ),
            );
        }
        (
            count_polls(&core, &mut session, "CREATE UNIQUE INDEX t_k_u ON t (k)"),
            count_polls(&core, &mut session, "CREATE UNIQUE INDEX e_k_u ON e (k)"),
        )
    };
    // poll の大半は行の走査由来で、中間の回数は走査の最中に当たる。
    assert!(
        total > 2 * empty_total + 2,
        "scan did not dominate the poll count: {total} vs empty {empty_total}"
    );
    let target = total / 2;
    let core = open_core(MAX_DURATION);
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    let t0 = Instant::now();
    tx(&core, &mut session, &mut txn, "BEGIN").expect("begin");
    let t1 = Instant::now();
    let seen = Rc::new(Cell::new(0u32));
    let reached_before_deadline = Rc::new(Cell::new(false));
    let (seen_in, reached_in) = (Rc::clone(&seen), Rc::clone(&reached_before_deadline));
    let guard = InterruptScope::install(Box::new(move || {
        let n = seen_in.get() + 1;
        seen_in.set(n);
        if n == target {
            reached_in.set(Instant::now() < t0 + MAX_DURATION);
            // Tx の期限（`started_at` は t0..=t1）が確実に過ぎるまで待つ。
            while Instant::now() < t1 + MAX_DURATION {
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        None
    }));
    let err = tx(
        &core,
        &mut session,
        &mut txn,
        "CREATE UNIQUE INDEX t_k_u ON t (k)",
    )
    .expect_err("deadline during the scan");
    drop(guard);
    assert_eq!(err.wire_code(), "54000");
    assert_eq!(txn.status(), TransactionStatus::Failed);
    // 走査の途中（確認点 target 回目）に到達してから、残りの確認点を通らずに打ち切られた。
    assert!(seen.get() >= target, "did not reach poll {target}");
    assert!(
        reached_before_deadline.get(),
        "deadline passed before the scan started"
    );
    assert!(
        seen.get() < total,
        "scan ran to the end: {} of {total} polls",
        seen.get()
    );
    // 復帰不可の失敗状態は ROLLBACK で戻り、何も確定しない。
    tx(&core, &mut session, &mut txn, "ROLLBACK").expect("rollback");
    assert_eq!(txn.status(), TransactionStatus::Idle);
    // 索引は残っていない（同じ値の挿入が通る）。
    auto(
        &core,
        &mut session,
        "INSERT INTO t (id, k) VALUES (999999, 1) USING OPERATION_ID 'after-scan'",
    );
}

#[test]
fn writer_wait_is_cut_by_the_transaction_remaining_time() {
    const WRITE_LOCK_WAIT: Duration = Duration::from_secs(20);
    let (core, _g) = new_core("sql80-deadline-writer", Duration::from_millis(400));
    let core = core.with_write_lock_wait(WRITE_LOCK_WAIT);
    let mut holder_session = ddl_session();
    // 保持側は長い上限にし、自分の DDL が上限に当たる揺れを避ける。
    let mut holder = SessionTransaction::new(TransactionLimits {
        max_duration: Duration::from_secs(600),
        max_statements: 1000,
    });
    tx(&core, &mut holder_session, &mut holder, "BEGIN").expect("begin");
    tx(
        &core,
        &mut holder_session,
        &mut holder,
        "CREATE TABLE held (id BIGINT PRIMARY KEY)",
    )
    .expect("holder takes the writer");
    // 別スレッド（同一スレッドの再取得は待たずに `55P03` になる）の Tx の DDL は writer を待ち、
    // 既定の待機上限ではなく Tx の残り時間で打ち切られて `54000` になる。
    let (code, status, elapsed) = std::thread::scope(|scope| {
        scope
            .spawn(|| {
                let mut session = ddl_session();
                let mut txn = core.new_session_transaction();
                tx(&core, &mut session, &mut txn, "BEGIN").expect("begin");
                let started = Instant::now();
                let err = tx(
                    &core,
                    &mut session,
                    &mut txn,
                    "CREATE TABLE waiting (id BIGINT PRIMARY KEY)",
                )
                .expect_err("writer wait");
                (err.wire_code(), txn.status(), started.elapsed())
            })
            .join()
            .expect("thread")
    });
    assert_eq!(code, "54000");
    assert_eq!(status, TransactionStatus::Failed);
    assert!(
        elapsed < WRITE_LOCK_WAIT / 2,
        "wait was bounded by the Tx limit, not the writer wait: {elapsed:?}"
    );
    tx(&core, &mut holder_session, &mut holder, "ROLLBACK").expect("rollback holder");
}

const CTAS_OP: &str = "CREATE TABLE dst AS SELECT id, k FROM t USING OPERATION_ID 'ctas-op'";

/// `dst` が無く、台帳も残っていない（同じ CTAS が新しい Tx で通る）ことを確かめる。
fn assert_ctas_left_nothing(core: &EngineCore) {
    let mut session = ddl_session();
    let err = core
        .execute_sql_in_session(&ctx(), &mut session, "SELECT id FROM dst")
        .expect_err("table must not exist");
    assert_eq!(err.wire_code(), "42P01");
    let mut txn = core.new_session_transaction();
    tx(core, &mut session, &mut txn, "BEGIN").expect("begin");
    tx(core, &mut session, &mut txn, CTAS_OP).expect("no ledger or table left behind");
    tx(core, &mut session, &mut txn, "ROLLBACK").expect("rollback");
}

#[test]
fn ctas_after_the_duration_limit_is_54000_and_leaves_nothing() {
    // 期限切れにする Tx だけを短い上限にし、後始末の確認（`assert_ctas_left_nothing`）は長い上限で行う。
    let (core, _g) = new_core("sql3934-deadline-after", Duration::from_secs(600));
    let expiring = |max_duration| {
        SessionTransaction::new(TransactionLimits {
            max_duration,
            max_statements: 1000,
        })
    };
    const PAST: Duration = Duration::from_millis(250);
    let mut session = ddl_session();
    auto(
        &core,
        &mut session,
        "CREATE TABLE t (id BIGINT PRIMARY KEY, k BIGINT)",
    );
    auto(
        &core,
        &mut session,
        "INSERT INTO t (id, k) VALUES (1, 1), (2, 2) USING OPERATION_ID 'seed'",
    );
    // 明示 Tx（DDL を積む前・後）。上限は Tx の開始から数える。先に積む DDL は上限の内側で
    // 終わる必要があるため、その場合だけ上限に余裕を持たせる。
    for (pre, limit) in [
        (None, Duration::from_millis(150)),
        (
            Some("CREATE TABLE early (n INTEGER)"),
            Duration::from_secs(2),
        ),
    ] {
        let mut txn = expiring(limit);
        tx(&core, &mut session, &mut txn, "BEGIN").expect("begin");
        if let Some(pre) = pre {
            tx(&core, &mut session, &mut txn, pre).expect("ddl inside the limit");
        }
        std::thread::sleep(limit + PAST);
        let err = tx(&core, &mut session, &mut txn, CTAS_OP).expect_err("duration limit");
        assert_eq!(err.wire_code(), "54000", "{pre:?}");
        assert_eq!(txn.status(), TransactionStatus::Failed);
        let _ = tx(&core, &mut session, &mut txn, "ROLLBACK");
        assert_ctas_left_nothing(&core);
    }
    // 暗黙 Tx も同じ上限を受ける。
    let limit = Duration::from_millis(150);
    let mut txn = expiring(limit);
    core.begin_implicit_transaction(&mut txn, &session)
        .expect("begin implicit");
    std::thread::sleep(limit + PAST);
    let err = tx(&core, &mut session, &mut txn, CTAS_OP).expect_err("duration limit");
    assert_eq!(err.wire_code(), "54000");
    txn.abort_implicit();
    assert_ctas_left_nothing(&core);
}

/// 明示 Tx を開始し、DDL（`CREATE TABLE early`）を 1 つ積む。
fn begin<'a>(core: &'a EngineCore, session: &mut SessionState) -> SessionTransaction<'a> {
    let mut txn = core.new_session_transaction();
    tx(core, session, &mut txn, "BEGIN").expect("begin");
    tx(core, session, &mut txn, "CREATE TABLE early (n INTEGER)").expect("ddl");
    txn
}

#[test]
fn ctas_hits_the_transaction_deadline_mid_row_loop() {
    // 位置は中断確認点（poll）の回数で決める。較正で CTAS の総 poll 回数 K を数え、本番では目標の poll で Tx の期限が
    // 過ぎるまで待つ。全位置の網羅は `sql_t40_up` の確認点の掃引が担い、ここは `54000` への写像と痕跡なしの代表点。
    const ROWS_PER_CHUNK: u64 = 500;
    const CHUNKS: u64 = 7;
    const MAX_DURATION: Duration = Duration::from_secs(2);
    let path = unique_db_path("sql3934-deadline-loop");
    let _guard = CleanupGuard(path.clone());
    let open_core = |max_duration: Duration| {
        let storage = Storage::open(&path).expect("open storage");
        EngineCore::from_storage(storage, Box::new(CpuScalarProvider)).with_transaction_limits(
            TransactionLimits {
                max_duration,
                max_statements: 1000,
            },
        )
    };
    let (total, empty_total) = {
        let core = open_core(Duration::from_secs(600));
        let mut session = ddl_session();
        auto(
            &core,
            &mut session,
            "CREATE TABLE t (id BIGINT PRIMARY KEY, k BIGINT)",
        );
        auto(
            &core,
            &mut session,
            "CREATE TABLE e (id BIGINT PRIMARY KEY, k BIGINT)",
        );
        for chunk in 0..CHUNKS {
            let values: Vec<String> = (0..ROWS_PER_CHUNK)
                .map(|i| {
                    let n = chunk * ROWS_PER_CHUNK + i + 1;
                    format!("({n}, {n})")
                })
                .collect();
            auto(
                &core,
                &mut session,
                &format!(
                    "INSERT INTO t (id, k) VALUES {} USING OPERATION_ID 'seed-{chunk}'",
                    values.join(", ")
                ),
            );
        }
        let count_polls = |sql: &str| -> u32 {
            let mut session = ddl_session();
            let mut txn = begin(&core, &mut session);
            let polls = Rc::new(Cell::new(0u32));
            let counter = Rc::clone(&polls);
            let guard = InterruptScope::install(Box::new(move || {
                counter.set(counter.get() + 1);
                None
            }));
            tx(&core, &mut session, &mut txn, sql).expect("calibration ctas");
            drop(guard);
            tx(&core, &mut session, &mut txn, "ROLLBACK").expect("rollback");
            polls.get()
        };
        (
            count_polls(CTAS_OP),
            count_polls("CREATE TABLE dst AS SELECT id, k FROM e USING OPERATION_ID 'ctas-op'"),
        )
    };
    assert!(
        total >= 4 && total > empty_total + 3,
        "row loop did not dominate the poll count: {total} vs empty {empty_total}"
    );
    for target in [1, total / 2, total - 1] {
        let core = open_core(MAX_DURATION);
        let mut session = ddl_session();
        let t0 = Instant::now();
        let mut txn = begin(&core, &mut session);
        let t1 = Instant::now();
        let seen = Rc::new(Cell::new(0u32));
        let reached_before_deadline = Rc::new(Cell::new(false));
        let (seen_in, reached_in) = (Rc::clone(&seen), Rc::clone(&reached_before_deadline));
        let guard = InterruptScope::install(Box::new(move || {
            let n = seen_in.get() + 1;
            seen_in.set(n);
            if n == target {
                reached_in.set(Instant::now() < t0 + MAX_DURATION);
                while Instant::now() < t1 + MAX_DURATION {
                    std::thread::sleep(Duration::from_millis(20));
                }
            }
            None
        }));
        let err = tx(&core, &mut session, &mut txn, CTAS_OP).expect_err("deadline in the loop");
        drop(guard);
        assert_eq!(err.wire_code(), "54000", "target {target} of {total}");
        assert_eq!(txn.status(), TransactionStatus::Failed);
        assert!(seen.get() >= target, "did not reach poll {target}");
        assert!(
            reached_before_deadline.get(),
            "deadline passed before poll {target}"
        );
        assert!(
            seen.get() <= target + 1,
            "ran past the expiry check: {} (target {target} of {total})",
            seen.get()
        );
        tx(&core, &mut session, &mut txn, "ROLLBACK").expect("rollback");
        assert_eq!(txn.status(), TransactionStatus::Idle);
        assert_ctas_left_nothing(&core);
    }
}
