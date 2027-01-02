//! 書き込みロック待機上限の CLI 注入（`EngineCore::with_write_lock_wait`。Issue #1554・
//! SQL-46 ポインタ）の結合テスト。wire-server の `--write-lock-wait-ms` が通る経路
//! （`validate_write_lock_wait_ms` → `EngineCore::with_write_lock_wait`）が `Storage` の
//! 待機上限まで届き、超過時に従来どおり `55P03` を返すことを固定する。
//!
//! 境界: 上限ちょうど（60,000 ms）は実時間で待てないため `validate_*` のユニットテスト
//! （`storage.rs`）で固定し、挙動側は下限ちょうど（100 ms）で固定する。
//!
//! Issue #2409（SQL-31・SQL-46・SQL-38・TASK-335 ポインタ）: 明示 Tx の writer 取得が最初の
//! 書き込み文（DML・`LOCK TABLE`）へ移った後の契約を固定する。T5 は `BEGIN`・読み取りが待たない
//! こと、T6 は待ちが最初の書き込み文で起きること、T7 は `LOCK TABLE` の `55P03`（2 セッション E2E）、
//! T8・T9 は文数・持続時間の上限が writer の待機より前に `BEGIN` 起点で検査されること、
//! T10 はロック待ちの時間も `BEGIN` 起点の持続時間に入り、残り時間で待つのをやめることを確認する。
//! Issue #1933（SQL-38 ポインタ）: T11 は `BEGIN READ ONLY` が開いている間も別セッションの書き込みが待たないこと。
//! Issue #2230（SQL-38 ポインタ）: T12〜T15 は行ロック句つき SELECT の writer 取得（待機上限・`NOWAIT` の
//! `55P03`、解放後の再取得、autocommit の文末解放）を 2 セッションで確認する。
//! `sql31_transaction.rs` と同じ流儀（実 `Storage`・チャネル同期・holder を先に解放して join）。

use std::sync::Arc;
use std::time::{Duration, Instant};

use engine::catalog::{ColumnDef, ColumnType, TableSchema};
use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::mode::SessionState;
use engine::sql::transaction::{TransactionLimits, TransactionStatus};
use engine::storage::{validate_write_lock_wait_ms, Storage, Visibility};

#[path = "../src/test_util/temp_db.rs"]
mod temp_db;
use temp_db::{unique_db_path, CleanupGuard};

const TABLE: &str = "documents";

fn new_core(wait_ms: u64) -> (Arc<EngineCore>, std::path::PathBuf) {
    new_core_with_limits(wait_ms, TransactionLimits::default())
}

fn new_core_with_limits(
    wait_ms: u64,
    limits: TransactionLimits,
) -> (Arc<EngineCore>, std::path::PathBuf) {
    let path = unique_db_path("write-lock-wait");
    let storage = Storage::open(&path).expect("open storage");
    storage
        .create_table(&TableSchema::new(
            TABLE,
            vec![ColumnDef::new("embedding", ColumnType::Vector(2), false)],
        ))
        .expect("create table");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider))
        .with_write_lock_wait(validate_write_lock_wait_ms(wait_ms).expect("in range"))
        .with_transaction_limits(limits);
    (Arc::new(core), path)
}

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn insert_sql(id: u64, op_id: &str) -> String {
    format!(
        "INSERT INTO {TABLE} (id, embedding) VALUES ({id}, '[1.0, 0.0]') USING OPERATION_ID '{op_id}'"
    )
}

/// holder が `BEGIN` ＋最初の書き込み文（Issue #2400）で writer を握り、解放シグナル受信後に
/// `ROLLBACK` する。明示 Tx の writer は `BEGIN` ではなく最初の書き込み文で取得される。
fn spawn_holder(
    engine: &Arc<EngineCore>,
) -> (std::thread::JoinHandle<()>, std::sync::mpsc::Sender<()>) {
    let (began_tx, began_rx) = std::sync::mpsc::channel::<()>();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let e = Arc::clone(engine);
    let h = std::thread::spawn(move || {
        let caller = ctx("tenant-a");
        let mut session = SessionState::default();
        let mut txn = e.new_session_transaction();
        e.execute_sql_in_txn(&caller, &mut session, &mut txn, "BEGIN")
            .expect("begin");
        e.execute_sql_in_txn(
            &caller,
            &mut session,
            &mut txn,
            &insert_sql(900, "op-holder"),
        )
        .expect("first write holds writer_gate");
        began_tx.send(()).expect("notify");
        release_rx.recv().expect("release signal");
        e.execute_sql_in_txn(&caller, &mut session, &mut txn, "ROLLBACK")
            .expect("rollback");
    });
    began_rx.recv().expect("holder began");
    (h, release_tx)
}

/// T1: 下限ちょうど（100 ms）。既定 30 秒のままなら満たせない短時間で `55P03`。
#[test]
fn lowered_wait_times_out_quickly_with_55p03() {
    let (engine, path) = new_core(100);
    let _cleanup = CleanupGuard(path);
    let (holder, release) = spawn_holder(&engine);

    let started = Instant::now();
    let res = engine.execute_sql_in_session(
        &ctx("tenant-b"),
        &mut SessionState::default(),
        &insert_sql(1, "op-1"),
    );
    let elapsed = started.elapsed();

    release.send(()).expect("release");
    holder.join().expect("holder");

    let err = res.expect_err("must time out");
    assert_eq!(err.wire_code(), "55P03");
    assert!(elapsed >= Duration::from_millis(100), "elapsed={elapsed:?}");
    assert!(elapsed < Duration::from_secs(10), "elapsed={elapsed:?}");
}

/// T2: 上げた待機上限の範囲内で holder が解放されれば待っていた INSERT は成功する。
#[test]
fn raised_wait_lets_blocked_insert_succeed_after_release() {
    let (engine, path) = new_core(5_000);
    let _cleanup = CleanupGuard(path);
    let (holder, release) = spawn_holder(&engine);

    let releaser = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        release.send(()).expect("release");
    });
    let res = engine.execute_sql_in_session(
        &ctx("tenant-b"),
        &mut SessionState::default(),
        &insert_sql(1, "op-1"),
    );
    releaser.join().expect("releaser");
    holder.join().expect("holder");
    res.expect("insert succeeds once writer is released within the wait");
}

/// T3: 待つ側が明示トランザクションなら `BEGIN` は待たず成功し、最初の書き込み文が `55P03`
/// になる（Issue #2400）。`Failed` 後は `25P02`、`ROLLBACK` だけが成功する。
#[test]
fn explicit_first_write_times_out_with_55p03() {
    let (engine, path) = new_core(100);
    let _cleanup = CleanupGuard(path);
    let (holder, release) = spawn_holder(&engine);

    let mut session = SessionState::default();
    let mut txn = engine.new_session_transaction();
    let begin_started = Instant::now();
    let begin = engine.execute_sql_in_txn(&ctx("tenant-b"), &mut session, &mut txn, "BEGIN");
    let begin_elapsed = begin_started.elapsed();
    let write = engine.execute_sql_in_txn(
        &ctx("tenant-b"),
        &mut session,
        &mut txn,
        &insert_sql(1, "op-t3"),
    );
    let after = engine.execute_sql_in_txn(&ctx("tenant-b"), &mut session, &mut txn, "SELECT 1");
    let rollback = engine.execute_sql_in_txn(&ctx("tenant-b"), &mut session, &mut txn, "ROLLBACK");

    release.send(()).expect("release");
    holder.join().expect("holder");
    begin.expect("BEGIN does not wait for the writer");
    assert!(
        begin_elapsed < Duration::from_millis(100),
        "begin_elapsed={begin_elapsed:?}"
    );
    assert_eq!(write.expect_err("must time out").wire_code(), "55P03");
    assert_eq!(after.expect_err("failed txn").wire_code(), "25P02");
    rollback.expect("rollback");
}

/// T3b: 待つ側が暗黙トランザクションなら、開始は待たず、最初の書き込みの文が待機上限で `55P03` になって `Idle` へ
/// 戻る（Issue #4675。SQL-31・WIRE-16）。
#[test]
fn implicit_first_write_times_out_with_55p03() {
    let (engine, path) = new_core(100);
    let _cleanup = CleanupGuard(path);
    let (holder, release) = spawn_holder(&engine);

    let caller = ctx("tenant-b");
    let mut session = SessionState::default();
    let mut txn = engine.new_session_transaction();
    let begin = engine.begin_implicit_transaction(&mut txn, &session);
    let started = Instant::now();
    let write = engine.execute_sql_in_txn(&caller, &mut session, &mut txn, &insert_sql(2, "op-w"));
    let elapsed = started.elapsed();
    let status = txn.status();

    release.send(()).expect("release");
    holder.join().expect("holder");
    begin.expect("begin does not wait");
    assert_eq!(write.expect_err("must time out").wire_code(), "55P03");
    assert!(elapsed >= Duration::from_millis(100), "elapsed={elapsed:?}");
    assert_eq!(status, engine::sql::transaction::TransactionStatus::Idle);

    engine
        .begin_implicit_transaction(&mut txn, &session)
        .expect("begin implicit after release");
    txn.commit_implicit(&mut session).expect("commit");
}

/// T4: 構築経路（`open`）に関係なく設定が効き、検索エンジン種別は変わらない。
#[test]
fn builder_applies_to_opened_core_without_changing_engine_kind() {
    let path = unique_db_path("write-lock-wait-open");
    let _cleanup = CleanupGuard(path.clone());
    let core = EngineCore::open(&path).expect("open");
    let kind = core.search_engine_kind();
    assert_eq!(
        core.write_lock_wait(),
        engine::storage::DEFAULT_WRITE_LOCK_WAIT
    );
    let core = core.with_write_lock_wait(Duration::from_millis(250));
    assert_eq!(core.write_lock_wait(), Duration::from_millis(250));
    assert_eq!(core.search_engine_kind(), kind);
}

const SELECT_SQL: &str = "SELECT id FROM documents ORDER BY embedding <=> '[1.0, 0.0]' LIMIT 10";

type Txn<'e> = engine::sql::transaction::SessionTransaction<'e>;

fn run<'e>(
    engine: &'e Arc<EngineCore>,
    session: &mut SessionState,
    txn: &mut Txn<'e>,
    sql: &str,
) -> Result<engine::sql::SqlOutcome, engine::sql::allowlist::SqlSurfaceError> {
    engine.execute_sql_in_txn(&ctx("tenant-b"), session, txn, sql)
}

fn count_rows(engine: &Arc<EngineCore>) -> usize {
    let outcome = engine
        .execute_sql_in_session(
            &ctx("tenant-b"),
            &mut SessionState::default(),
            "SELECT id FROM documents LIMIT 100",
        )
        .expect("select");
    match outcome {
        engine::sql::SqlOutcome::Query(q) => q.rows.len(),
        _ => panic!("unexpected outcome"),
    }
}

/// T5: writer を他セッションが握っていても、`BEGIN`・読み取り文・`BEGIN READ ONLY` は待たない。
#[test]
fn begin_and_reads_do_not_wait_while_writer_is_held() {
    let (engine, path) = new_core(5_000);
    let _cleanup = CleanupGuard(path);
    let (holder, release) = spawn_holder(&engine);

    let mut session = SessionState::default();
    let mut txn = engine.new_session_transaction();
    let started = Instant::now();
    let begin = run(&engine, &mut session, &mut txn, "BEGIN");
    let select = run(&engine, &mut session, &mut txn, SELECT_SQL);
    let status = txn.status();
    let expired = txn.release_if_expired();
    let rollback = run(&engine, &mut session, &mut txn, "ROLLBACK");

    let mut ro = engine.new_session_transaction();
    let ro_begin = run(&engine, &mut session, &mut ro, "BEGIN READ ONLY");
    let ro_select = run(&engine, &mut session, &mut ro, SELECT_SQL);
    let ro_rollback = run(&engine, &mut session, &mut ro, "ROLLBACK");
    let elapsed = started.elapsed();

    release.send(()).expect("release");
    holder.join().expect("holder");
    begin.expect("BEGIN does not wait");
    select.expect("read does not wait");
    ro_begin.expect("BEGIN READ ONLY does not wait");
    ro_select.expect("read-only read does not wait");
    rollback.expect("rollback");
    ro_rollback.expect("rollback read only");
    assert_eq!(status, TransactionStatus::InTransaction);
    assert!(!expired);
    assert!(elapsed < Duration::from_secs(1), "elapsed={elapsed:?}");
}

/// T6: 待ちは最初の書き込み文で起き、holder の解放後に取得して成功・COMMIT できる。
#[test]
fn first_write_waits_for_release_then_acquires() {
    let (engine, path) = new_core(5_000);
    let _cleanup = CleanupGuard(path);
    let (holder, release) = spawn_holder(&engine);

    let mut session = SessionState::default();
    let mut txn = engine.new_session_transaction();
    run(&engine, &mut session, &mut txn, "BEGIN").expect("begin");
    run(&engine, &mut session, &mut txn, SELECT_SQL).expect("read");
    let releaser = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        release.send(()).expect("release");
    });
    let started = Instant::now();
    let write = run(&engine, &mut session, &mut txn, &insert_sql(1, "op-t6"));
    let elapsed = started.elapsed();
    releaser.join().expect("releaser");
    holder.join().expect("holder");
    write.expect("first write succeeds after release");
    assert!(elapsed >= Duration::from_millis(200), "elapsed={elapsed:?}");
    run(&engine, &mut session, &mut txn, "COMMIT").expect("commit");
    assert_eq!(count_rows(&engine), 1);
}

/// T7: 最初の書き込み文が `LOCK TABLE` のときも `55P03`。NOWAIT は即時、通常形は待機上限で失敗する。
/// エラー文は固定文言で、holder のテナント名・表名を含まない（SQL-38・#1958 の 2 セッション E2E）。
#[test]
fn lock_table_as_first_write_reports_55p03() {
    for (wait_ms, sql, nowait) in [
        (5_000, "LOCK TABLE documents NOWAIT", true),
        (100, "LOCK TABLE documents", false),
    ] {
        let (engine, path) = new_core(wait_ms);
        let _cleanup = CleanupGuard(path);
        let (holder, release) = spawn_holder(&engine);

        let mut session = SessionState::default();
        let mut txn = engine.new_session_transaction();
        run(&engine, &mut session, &mut txn, "BEGIN").expect("begin");
        let started = Instant::now();
        let lock = run(&engine, &mut session, &mut txn, sql);
        let elapsed = started.elapsed();
        let status = txn.status();
        let after = run(&engine, &mut session, &mut txn, SELECT_SQL);
        let rollback = run(&engine, &mut session, &mut txn, "ROLLBACK");

        release.send(()).expect("release");
        holder.join().expect("holder");
        let err = lock.expect_err("lock must fail");
        assert_eq!(err.wire_code(), "55P03", "{sql}");
        let msg = err.to_string();
        assert!(!msg.contains("tenant-a") && !msg.contains(TABLE), "{msg}");
        if nowait {
            assert!(elapsed < Duration::from_secs(1), "elapsed={elapsed:?}");
        } else {
            assert!(elapsed >= Duration::from_millis(100), "elapsed={elapsed:?}");
        }
        assert_eq!(status, TransactionStatus::Failed);
        assert_eq!(after.expect_err("failed txn").wire_code(), "25P02");
        rollback.expect("rollback");
    }
}

/// T8: writer 取得前の読み取りも文数に入り、上限超過の `54000` は writer の待機より前に決まる。
#[test]
fn statement_limit_hit_before_writer_wait() {
    let limits = TransactionLimits {
        max_duration: Duration::from_secs(20),
        max_statements: 2,
    };
    let (engine, path) = new_core_with_limits(5_000, limits);
    let _cleanup = CleanupGuard(path);
    let (holder, release) = spawn_holder(&engine);

    let mut session = SessionState::default();
    let mut txn = engine.new_session_transaction();
    run(&engine, &mut session, &mut txn, "BEGIN").expect("begin");
    run(&engine, &mut session, &mut txn, SELECT_SQL).expect("read 1");
    run(&engine, &mut session, &mut txn, SELECT_SQL).expect("read 2");
    let started = Instant::now();
    let write = run(&engine, &mut session, &mut txn, &insert_sql(1, "op-t8"));
    let elapsed = started.elapsed();
    let status = txn.status();
    let _ = run(&engine, &mut session, &mut txn, "ROLLBACK");

    release.send(()).expect("release");
    holder.join().expect("holder");
    assert_eq!(
        write.expect_err("over statement limit").wire_code(),
        "54000"
    );
    assert!(elapsed < Duration::from_secs(1), "elapsed={elapsed:?}");
    assert_eq!(status, TransactionStatus::Failed);
}

/// T9: 持続時間は `BEGIN` から数える。writer 未取得のまま期限を越えた最初の書き込み文は
/// 待たずに `54000`（`55P03` ではない）。
#[test]
fn duration_limit_hit_before_writer_wait() {
    // 上限の内側で終わるべき操作が、混雑した CI でも期限に当たらない長さにする。
    let limits = TransactionLimits {
        max_duration: Duration::from_secs(2),
        max_statements: 1_000,
    };
    let (engine, path) = new_core_with_limits(5_000, limits);
    let _cleanup = CleanupGuard(path);
    let (holder, release) = spawn_holder(&engine);

    let mut session = SessionState::default();
    let mut txn = engine.new_session_transaction();
    run(&engine, &mut session, &mut txn, "BEGIN").expect("begin");
    run(&engine, &mut session, &mut txn, SELECT_SQL).expect("read");
    std::thread::sleep(Duration::from_millis(2_500));
    let started = Instant::now();
    let write = run(&engine, &mut session, &mut txn, &insert_sql(1, "op-t9"));
    let elapsed = started.elapsed();
    let status = txn.status();
    let _ = run(&engine, &mut session, &mut txn, "ROLLBACK");

    release.send(()).expect("release");
    holder.join().expect("holder");
    assert_eq!(write.expect_err("expired").wire_code(), "54000");
    assert!(elapsed < Duration::from_secs(1), "elapsed={elapsed:?}");
    assert_eq!(status, TransactionStatus::Failed);
}

/// T10: ロック待ちの時間も `BEGIN` 起点の持続時間に入る。文の開始時点で上限内でも、待つのは残り時間までで、
/// 待機上限（30 秒）もロックの解放も待たずに `55P03` で終わり、何も永続化しない。
#[test]
fn lock_wait_time_counts_toward_duration_from_begin() {
    const WAIT_MS: u64 = 30_000;
    // 書き込み文が上限の内側で始まらなかった回（`54000`）は、上限を倍にしてやり直す。
    for seconds in [2, 4, 8, 16] {
        let limits = TransactionLimits {
            max_duration: Duration::from_secs(seconds),
            max_statements: 1_000,
        };
        let (engine, path) = new_core_with_limits(WAIT_MS, limits);
        let _cleanup = CleanupGuard(path);
        // この holder も同じ上限を持つが、次の文を送るまで占有を放さない。
        let (holder, release) = spawn_holder(&engine);

        let mut session = SessionState::default();
        let mut txn = engine.new_session_transaction();
        run(&engine, &mut session, &mut txn, "BEGIN").expect("begin");
        let started = Instant::now();
        let write = run(&engine, &mut session, &mut txn, &insert_sql(1, "op-t10"));
        let elapsed = started.elapsed();
        let status = txn.status();
        // 解放するのは、書き込み文が返った後。
        release.send(()).expect("release");
        holder.join().expect("holder");
        let _ = run(&engine, &mut session, &mut txn, "ROLLBACK");
        assert_eq!(status, TransactionStatus::Failed);
        assert_eq!(count_rows(&engine), 0);
        let code = write.expect_err("expired during wait").wire_code();
        if code == "54000" {
            continue;
        }
        assert_eq!(code, "55P03");
        assert!(elapsed < Duration::from_millis(WAIT_MS), "{elapsed:?}");
        return;
    }
    panic!("the write never started within the limit");
}

/// T11（Issue #1933）: READ ONLY Tx が開いている間、別セッションの autocommit 書き込みと
/// 明示 Tx の書き込みは待たずに確定し、READ ONLY 側の COMMIT は読み取りの解放だけで成功する。
#[test]
fn read_only_txn_does_not_block_other_sessions_writes() {
    let (engine, path) = new_core(100);
    let _cleanup = CleanupGuard(path);

    let mut session_a = SessionState::default();
    let mut ro = engine.new_session_transaction();
    run(&engine, &mut session_a, &mut ro, "BEGIN READ ONLY").expect("begin read only");
    run(&engine, &mut session_a, &mut ro, SELECT_SQL).expect("read-only select");

    let started = Instant::now();
    engine
        .execute_sql_in_session(
            &ctx("tenant-b"),
            &mut SessionState::default(),
            &insert_sql(1, "op-t11-auto"),
        )
        .expect("autocommit write is not blocked");
    let mut session_b = SessionState::default();
    let mut txn_b = engine.new_session_transaction();
    run(&engine, &mut session_b, &mut txn_b, "BEGIN").expect("begin b");
    run(
        &engine,
        &mut session_b,
        &mut txn_b,
        &insert_sql(2, "op-t11-txn"),
    )
    .expect("write b");
    run(&engine, &mut session_b, &mut txn_b, "COMMIT").expect("commit b");
    let elapsed = started.elapsed();

    let commit = run(&engine, &mut session_a, &mut ro, "COMMIT").expect("commit read only");
    assert!(matches!(commit, engine::sql::SqlOutcome::Commit));
    assert_eq!(ro.status(), TransactionStatus::Idle);
    assert!(elapsed < Duration::from_secs(1), "elapsed={elapsed:?}");
    assert_eq!(count_rows(&engine), 2);
}
const LOCK_SQL: &str = "SELECT id FROM documents LIMIT 100 FOR UPDATE";
const PLAIN_LOCK_SHAPE_SQL: &str = "SELECT id FROM documents LIMIT 100";

fn autocommit(
    engine: &Arc<EngineCore>,
    sql: &str,
) -> Result<engine::sql::SqlOutcome, engine::sql::allowlist::SqlSurfaceError> {
    engine.execute_sql_in_session(&ctx("tenant-b"), &mut SessionState::default(), sql)
}

/// T12（Issue #2230・SQL-38）: 明示 Tx の行ロック句は writer の待機上限を超えると `55P03`、`NOWAIT` は
/// 待たずに即時 `55P03`。Tx は `Failed`（後続は `25P02`）で、エラー文に holder の tenant 名・表名を含まない。
#[test]
fn explicit_row_lock_reports_55p03_when_writer_is_held() {
    for (wait_ms, sql, nowait) in [
        (5_000, format!("{LOCK_SQL} NOWAIT"), true),
        (100, LOCK_SQL.to_string(), false),
    ] {
        let (engine, path) = new_core(wait_ms);
        let _cleanup = CleanupGuard(path);
        let (holder, release) = spawn_holder(&engine);

        let mut session = SessionState::default();
        let mut txn = engine.new_session_transaction();
        run(&engine, &mut session, &mut txn, "BEGIN").expect("begin");
        let started = Instant::now();
        let lock = run(&engine, &mut session, &mut txn, &sql);
        let elapsed = started.elapsed();
        let status = txn.status();
        let after = run(&engine, &mut session, &mut txn, SELECT_SQL);
        let rollback = run(&engine, &mut session, &mut txn, "ROLLBACK");

        release.send(()).expect("release");
        holder.join().expect("holder");
        let err = lock.expect_err("row lock must fail");
        assert_eq!(err.wire_code(), "55P03", "{sql}");
        let msg = err.to_string();
        assert!(!msg.contains("tenant-a") && !msg.contains(TABLE), "{msg}");
        if nowait {
            assert!(elapsed < Duration::from_secs(1), "elapsed={elapsed:?}");
        } else {
            assert!(elapsed >= Duration::from_millis(100), "elapsed={elapsed:?}");
        }
        assert_eq!(status, TransactionStatus::Failed);
        assert_eq!(after.expect_err("failed txn").wire_code(), "25P02");
        rollback.expect("rollback");
    }
}

/// T13: 明示 Tx の行ロック句は holder の解放後に取得して成功し、結果は句なし SELECT と同一。
/// 取得後も writer を保持し続け、続く書き込みと COMMIT が成功する。
#[test]
fn explicit_row_lock_waits_for_release_then_acquires() {
    let (engine, path) = new_core(5_000);
    let _cleanup = CleanupGuard(path);
    let (holder, release) = spawn_holder(&engine);

    let mut session = SessionState::default();
    let mut txn = engine.new_session_transaction();
    run(&engine, &mut session, &mut txn, "BEGIN").expect("begin");
    let releaser = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        release.send(()).expect("release");
    });
    let started = Instant::now();
    let locked = run(&engine, &mut session, &mut txn, LOCK_SQL);
    let elapsed = started.elapsed();
    releaser.join().expect("releaser");
    holder.join().expect("holder");
    let locked = locked.expect("row lock succeeds after release");
    assert!(elapsed >= Duration::from_millis(200), "elapsed={elapsed:?}");
    let plain = run(&engine, &mut session, &mut txn, PLAIN_LOCK_SHAPE_SQL).expect("plain read");
    assert_eq!(format!("{plain:?}"), format!("{locked:?}"));
    run(&engine, &mut session, &mut txn, &insert_sql(1, "op-t13")).expect("write after lock");
    run(&engine, &mut session, &mut txn, "COMMIT").expect("commit");
    assert_eq!(count_rows(&engine), 1);
}

/// T14: autocommit の行ロック句は、`NOWAIT` なら holder の保持中に即時 `55P03`、通常形は待機して
/// 解放後に成功する。
#[test]
fn autocommit_row_lock_reports_55p03_or_waits() {
    let (engine, path) = new_core(5_000);
    let _cleanup = CleanupGuard(path);
    let (holder, release) = spawn_holder(&engine);

    let started = Instant::now();
    let nowait = autocommit(&engine, &format!("{LOCK_SQL} NOWAIT"));
    let nowait_elapsed = started.elapsed();
    let releaser = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        release.send(()).expect("release");
    });
    let started = Instant::now();
    let waited = autocommit(&engine, LOCK_SQL);
    let waited_elapsed = started.elapsed();
    releaser.join().expect("releaser");
    holder.join().expect("holder");

    let err = nowait.expect_err("nowait must fail while held");
    assert_eq!(err.wire_code(), "55P03");
    let msg = err.to_string();
    assert!(!msg.contains("tenant-a") && !msg.contains(TABLE), "{msg}");
    assert!(
        nowait_elapsed < Duration::from_secs(1),
        "elapsed={nowait_elapsed:?}"
    );
    waited.expect("blocking form waits and succeeds after release");
    assert!(
        waited_elapsed >= Duration::from_millis(200),
        "elapsed={waited_elapsed:?}"
    );
}

/// T15: autocommit の行ロック句は文の終わりで writer を解放する。直後の別セッションの書き込みは
/// 待たずに成功する。
#[test]
fn autocommit_row_lock_releases_writer_at_statement_end() {
    let (engine, path) = new_core(5_000);
    let _cleanup = CleanupGuard(path);
    autocommit(&engine, LOCK_SQL).expect("autocommit row lock");
    let started = Instant::now();
    let other = {
        let e = Arc::clone(&engine);
        std::thread::spawn(move || {
            e.execute_sql_in_session(
                &ctx("tenant-b"),
                &mut SessionState::default(),
                &insert_sql(1, "op-t15"),
            )
        })
        .join()
        .expect("join")
    };
    let elapsed = started.elapsed();
    other.expect("write after statement end");
    assert!(elapsed < Duration::from_secs(1), "elapsed={elapsed:?}");
    assert_eq!(count_rows(&engine), 1);
}
/// T16（Issue #2231・SQL-38 (4)）: `SKIP LOCKED` が writer の待機上限を待たないことを固定する。
#[test]
fn skip_locked_returns_zero_rows_immediately_while_writer_is_held() {
    let (engine, path) = new_core(5_000);
    let _cleanup = CleanupGuard(path);
    let (holder, release) = spawn_holder(&engine);
    let sql = format!("{LOCK_SQL} SKIP LOCKED");

    let started = Instant::now();
    let auto = autocommit(&engine, &sql);
    let auto_elapsed = started.elapsed();

    let mut session = SessionState::default();
    let mut txn = engine.new_session_transaction();
    run(&engine, &mut session, &mut txn, "BEGIN").expect("begin");
    let started = Instant::now();
    let explicit = run(&engine, &mut session, &mut txn, &sql);
    let explicit_elapsed = started.elapsed();
    let status = txn.status();
    let after = run(&engine, &mut session, &mut txn, SELECT_SQL);
    let rollback = run(&engine, &mut session, &mut txn, "ROLLBACK");

    release.send(()).expect("release");
    holder.join().expect("holder");
    for (label, outcome, elapsed) in [
        ("autocommit", auto, auto_elapsed),
        ("explicit", explicit, explicit_elapsed),
    ] {
        match outcome.unwrap_or_else(|e| panic!("{label}: {e}")) {
            engine::sql::SqlOutcome::Query(q) => assert!(q.rows.is_empty(), "{label}"),
            other => panic!("{label}: {other:?}"),
        }
        assert!(elapsed < Duration::from_secs(1), "{label}: {elapsed:?}");
    }
    assert_eq!(status, TransactionStatus::InTransaction);
    after.expect("txn remains usable");
    rollback.expect("rollback");
}
