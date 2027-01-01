//! 短い時間の上限・小さい変更ログの上限の下でも、作り直しが再試行のたびに進み、無関係な Tx を失敗させないことの
//! 試験（TABLE-16、Issue #4661。設計記録: `docs/design/unique-index-split-rebuild.md`）。
//!
//! 1 行の時間を [`ROW_DELAY`] で固定し、直す前は必ず上限を超えるようにする。直した後の側は 1 回ごとの成否に頼らず、
//! 有限回の再試行で進むことだけを見る（機械の遅さで揺れない）。

use super::rename::*;
use super::resume::*;
use super::*;
use crate::sql::transaction::TransactionLimits;
use crate::storage::change_log::CaptureLimits;
use std::sync::Arc;
use std::time::{Duration, Instant};

const LIMIT: Duration = Duration::from_millis(100);

/// 作り直しの 1 行にかかる時間を、このスレッドだけで固定する。
struct RowDelay;

impl RowDelay {
    fn set(ms: u64) -> Self {
        ROW_DELAY.with(|d| d.set(Duration::from_millis(ms)));
        Self
    }
}

impl Drop for RowDelay {
    fn drop(&mut self) {
        ROW_DELAY.with(|d| d.set(Duration::ZERO));
    }
}

fn short(core: EngineCore) -> Arc<EngineCore> {
    with_limit(core, LIMIT)
}

fn with_limit(core: EngineCore, max_duration: Duration) -> Arc<EngineCore> {
    Arc::new(core.with_transaction_limits(TransactionLimits {
        max_duration,
        ..TransactionLimits::default()
    }))
}

/// 登録された作り直しは、無関係な Tx の時間を使い切らない。作り直しを進めた Tx 自身が成功する。
#[test]
fn a_registered_rebuild_leaves_time_for_an_unrelated_transaction() {
    let (_g, path) = stuck("uniq-limits-unrelated");
    run(&path, &["CREATE TABLE other (id INT PRIMARY KEY)"]);
    // 1 commit 分は 7 行（1,120 ms）で、時間で切らなければ必ず上限を超える。切れば 2 行（320 ms）で終わり、残りは
    // 機械の遅さに対して十分に長い。
    let core = with_limit(open_with_max_keys(&path, 200), LIMIT * 10);
    let failed = try_txn(&core, "t1", &["BEGIN", INSERT, "COMMIT"]);
    assert_eq!(failed, Err("54000".to_string()));
    let _delay = RowDelay::set(160);
    let started = Instant::now();
    for id in 0.. {
        let insert = format!("INSERT INTO other (id) VALUES ({id})");
        let (result, steps) = count_steps(&core, || {
            try_txn(&core, "t1", &["BEGIN", &insert, "COMMIT"])
        });
        assert!(steps <= 1, "{steps}");
        if result.is_ok() && steps == 1 {
            break;
        }
        assert!(
            started.elapsed() < Duration::from_secs(60),
            "never succeeded"
        );
    }
}

/// 残り時間が短ければ試さずに譲り、時間を使いすぎた作り直しはしばらく試さない。
#[test]
fn a_registered_rebuild_is_skipped_when_it_would_exhaust_the_time() {
    let (_g, path) = stuck("uniq-limits-skip");
    let core = limited(&path);
    let failed = try_txn(&core, "t1", &["BEGIN", INSERT, "COMMIT"]);
    assert_eq!(failed, Err("54000".to_string()));
    let _delay = RowDelay::set(600);
    let advance = |left: u64| {
        let until = Instant::now().checked_add(Duration::from_millis(left));
        let storage = core.storage_handle();
        count_steps(&core, || {
            crate::constraint::rebuild::advance_registered(storage, "t1", until).map(|c| c.finish())
        })
        .1
    };
    assert_eq!(advance(20), 0, "too little time is left");
    assert_eq!(
        advance(1_000),
        1,
        "one row takes more than half of the time"
    );
    assert_eq!(advance(20_000), 0, "postponed");
}

/// 登録がいくつあっても、1 つが時間を使いすぎたらテナントの全部を休ませる。休みの後は順番に進み、全部が完成する。
/// 別のテナントと、表へ書いた自動コミットの文は、休みに関わらず進む。
#[test]
fn one_overrun_rests_every_registered_rebuild_of_the_tenant() {
    let (_g, path) = stuck("uniq-limits-rest");
    let rows: Vec<String> = (1..=ROWS).map(|i| format!("({i}, {i})")).collect();
    for table in ["uy", "uz", "uw"] {
        run(
            &path,
            &[
                &format!("CREATE TABLE {table} (id INT PRIMARY KEY, a INT UNIQUE)"),
                &format!("INSERT INTO {table} (id, a) VALUES {}", rows.join(", ")),
            ],
        );
    }
    delete_every_index_table(&path);
    let core = limited(&path);
    let write = |table: &str| format!("INSERT INTO {table} (id, a) VALUES (900, 900)");
    for (tenant, sql) in [
        ("t1", INSERT.to_string()),
        ("t1", write("uy")),
        ("t1", write("uz")),
        ("t1", write("uw")),
        ("t2", INSERT.to_string()),
    ] {
        let failed = try_txn(&core, tenant, &["BEGIN", &sql, "COMMIT"]);
        assert_eq!(failed, Err("54000".to_string()), "{tenant}: {sql}");
        core.storage_handle()
            .pending_rebuilds()
            .end_rests_for_test();
    }
    let pending = |tenant| {
        core.storage_handle()
            .pending_rebuilds()
            .tables_for_test(tenant)
            .len()
    };
    let advance = |tenant: &str, left: u64| {
        let until = Instant::now().checked_add(Duration::from_millis(left));
        let storage = core.storage_handle();
        count_steps(&core, || {
            crate::constraint::rebuild::advance_registered(storage, tenant, until)
                .map(|c| c.finish())
        })
        .1
    };
    let delay = RowDelay::set(600);
    assert_eq!(advance("t1", 1_000), 1, "one row takes more than half");
    drop(delay);
    for _ in 0..5 {
        assert_eq!(advance("t1", 60_000), 0, "resting");
    }
    assert_eq!(
        advance("t2", 60_000),
        0,
        "the writer is not taken again yet"
    );
    core.storage_handle()
        .pending_rebuilds()
        .end_shared_rest_for_test();
    assert_eq!(
        advance("t2", 60_000),
        1,
        "another tenant advances once the shared rest ends"
    );
    let (result, steps) = count_steps(&core, || exec(&core, "t1", &write("uy")));
    assert_eq!(result, Ok(()));
    assert!(steps > 0, "an autocommit write is not affected by the rest");

    let before = pending("t1");
    assert!(before >= 3, "{before}");
    let mut attempts = 0;
    while pending("t1") > 0 {
        core.storage_handle()
            .pending_rebuilds()
            .end_rests_for_test();
        advance("t1", 60_000);
        attempts += 1;
        assert!(attempts < 200, "some entries never finish");
    }
}

/// 文の期限が短い無関係な Tx は、Tx の上限が長くても、登録された作り直しに期限を使われない。
#[test]
fn a_registered_rebuild_is_skipped_under_a_short_statement_deadline() {
    let (_g, path) = stuck("uniq-limits-statement");
    run(&path, &["CREATE TABLE other (id INT PRIMARY KEY)"]);
    let core = limited(&path);
    let failed = try_txn(&core, "t1", &["BEGIN", INSERT, "COMMIT"]);
    assert_eq!(failed, Err("54000".to_string()));
    let delay = RowDelay::set(60);
    for id in 0..5 {
        let insert = format!("INSERT INTO other (id) VALUES ({id})");
        let deadline =
            crate::interrupt::StatementDeadline::after(Instant::now(), Duration::from_millis(30));
        let _scope = crate::interrupt::DeadlineScope::install(deadline);
        let (result, steps) = count_steps(&core, || {
            try_txn(&core, "t1", &["BEGIN", &insert, "COMMIT"])
        });
        assert_eq!(steps, 0, "{result:?}");
    }
    drop(delay);
    // 1 度でも試していれば（1 行で期限を過ぎて捨てる）休みに入り、すぐには進まない。
    let (result, steps) = count_steps(&core, || {
        try_txn(
            &core,
            "t1",
            &["BEGIN", "INSERT INTO other (id) VALUES (90)", "COMMIT"],
        )
    });
    assert_eq!(
        (result, steps),
        (Ok(()), 1),
        "it was tried under the short deadline"
    );
}

/// 1 commit 分の作り直しが文の期限より長くても、自動コミットの文は再試行のたびに進み、有限回で通る。
#[test]
fn an_autocommit_statement_makes_progress_under_a_short_deadline() {
    let (_g, path) = stuck("uniq-limits-autocommit");
    // 1 commit 分は 4 行以上（64 ms 以上）で、時間で切らなければ必ず期限を超える。
    let _delay = RowDelay::set(16);
    let mut failures = 0;
    let succeeded = loop {
        let core = limited(&path);
        let (result, steps) = {
            let deadline = crate::interrupt::StatementDeadline::after(
                Instant::now(),
                Duration::from_millis(50),
            );
            let _scope = crate::interrupt::DeadlineScope::install(deadline);
            count_steps(&core, || exec(&core, "t1", INSERT))
        };
        drop(core);
        let Err(code) = result else { break true };
        assert_eq!(code, "57014");
        failures += 1;
        assert!(steps > 0, "attempt {failures} made no progress");
        assert!(failures <= ROWS, "too many attempts");
        if is_complete(&path, "t1") {
            break false;
        }
    };
    assert!(failures > 0);
    if !succeeded {
        assert_eq!(exec(&limited(&path), "t1", INSERT), Ok(()));
    }
}

/// 分割実行の DML は、作り直しの間も文の期限で止まり、進んだ分から再開できる。
#[test]
fn a_partitioned_update_stops_at_its_deadline_during_the_rebuild() {
    let (_g, path) = stuck("uniq-limits-partitioned");
    let core = limited(&path);
    let sql =
        "UPDATE ux SET a2 = a2 + 5000 WHERE id > 0 USING OPERATION_ID 'p1' PARTITIONED CHUNK 3";
    {
        // 作り直しの全体は 40 行で 1.2 秒以上かかる。
        let _delay = RowDelay::set(30);
        let deadline =
            crate::interrupt::StatementDeadline::after(Instant::now(), Duration::from_millis(300));
        let _scope = crate::interrupt::DeadlineScope::install(deadline);
        assert_eq!(exec(&core, "t1", sql), Err("57014".to_string()));
    }
    drop(core);
    assert!(
        !is_complete(&path, "t1"),
        "the rebuild ran past the deadline"
    );
    let core = limited(&path);
    assert_eq!(exec(&core, "t1", sql), Ok(()));
}

/// 別の書き手を待つ時間も、続けて動く Tx の残り時間の一部まで。
#[test]
fn waiting_for_the_writer_is_bounded_by_the_remaining_time() {
    let (_g, path) = stuck("uniq-limits-wait");
    let core = limited(&path);
    let failed = try_txn(&core, "t1", &["BEGIN", INSERT, "COMMIT"]);
    assert_eq!(failed, Err("54000".to_string()));
    let storage = core.storage_handle();
    let _writer = storage.begin_write_txn().expect("writer");
    std::thread::scope(|s| {
        s.spawn(|| {
            let started = Instant::now();
            let until = started.checked_add(LIMIT);
            drop(crate::constraint::rebuild::advance_registered(
                storage, "t1", until,
            ));
            let waited = started.elapsed();
            assert!(waited < Duration::from_secs(1), "{waited:?}");
        });
    });
}

/// 作り直しを進めた Tx が成功すれば、使った時間に比例する休みだけになる。上限で終わった・失敗したなら長く休ませる。
///
/// 休みの長さは実時間で決まるので、長さではなく、休みの期限が Tx の終わりで置き換わったかどうかで見分ける。
#[test]
fn a_transaction_that_does_not_finish_well_rests_the_registered_rebuilds() {
    /// 失敗した Tx の後の休み。
    const LONG: Duration = Duration::from_secs(5);
    const FIRST: &str = "INSERT INTO other (id) VALUES (50)";
    // 作り直しは、最初の書き込みが占有を取る前に 1 回だけ進む。その後の文と、その応答。`expire` なら途中で上限を過ぎる。
    for (last, expire, expected) in [
        ("COMMIT", false, Ok(())),
        ("ROLLBACK", false, Ok(())),
        (FIRST, false, Err("23505")),
        ("SELECT id FROM ux", true, Err("54000")),
    ] {
        let (_g, path) = stuck("uniq-limits-carried");
        run(&path, &OTHER_TABLE);
        let core = limited(&path);
        assert_eq!(
            try_txn(&core, "t1", &["BEGIN", INSERT, "COMMIT"]),
            Err("54000".to_string())
        );
        let pending = core.storage_handle().pending_rebuilds();
        pending.end_rests_for_test();
        let rest = || pending.rest_until_for_test("t1").expect("resting");
        let ((after_write, before_last), steps) = count_steps(&core, || {
            let ctx = PolicyContext::with_visibilities("t1", [Visibility::Public]).expect("tenant");
            let mut session = SessionState::default();
            let mut txn = core.new_session_transaction();
            let mut exec = |sql: &str| {
                core.execute_sql_in_txn(&ctx, &mut session, &mut txn, sql)
                    .map(drop)
                    .map_err(|e| e.wire_code())
            };
            assert_eq!(exec("BEGIN"), Ok(()));
            let started = Instant::now();
            assert_eq!(exec(FIRST), Ok(()));
            let (after_write, now) = (rest(), Instant::now());
            // 作り直しに使った時間は、この文の時間より長くない。
            assert!(after_write <= now + (now - started) * 10, "{last}");
            let _jump =
                expire.then(|| crate::interrupt::schedule_clock_jump(0, Duration::from_secs(3600)));
            let before_last = Instant::now();
            assert_eq!(exec(last), expected, "{last}");
            (after_write, before_last)
        });
        assert_eq!(steps, 1, "{last}");
        if expected.is_ok() {
            assert_eq!(rest(), after_write, "{last}: the rest is not replaced");
        } else {
            assert!(rest() >= before_last + LONG, "{last}");
        }
    }
}

type Attempt = fn(&EngineCore) -> Result<(), String>;

/// 文の中で作り終える大きさの作り直しも、上限で取り消されたら登録され、再試行のたびに進んで必ず完成する。
#[test]
fn a_small_rebuild_discarded_by_the_duration_limit_makes_progress() {
    const OTHER: &str = "INSERT INTO other (id) VALUES (2)";
    let entries: [(&str, Attempt); 5] = [
        ("explicit", |core| {
            try_txn(core, "t1", &["BEGIN", INSERT, "COMMIT"])
        }),
        ("explicit, limit at the next statement", |core| {
            try_txn(core, "t1", &["BEGIN", INSERT, OTHER, "COMMIT"])
        }),
        ("section, limit at commit", |core| section(core, &[INSERT])),
        ("section, limit at the next statement", |core| {
            section(core, &[INSERT, OTHER])
        }),
        ("section, second statement", |core| {
            section(core, &[OTHER, INSERT])
        }),
    ];
    for (label, attempt) in entries {
        let (_g, path) = stuck("uniq-limits-small");
        run(&path, &OTHER_TABLE);
        super::resume::with_admin_role(&path);
        let core = short(EngineCore::open(&path).expect("open"));
        // 40 行で 400 ms。文の中で作り終えようとする限り、必ず上限を超える。
        let _delay = RowDelay::set(10);
        let pending = || {
            core.storage_handle()
                .pending_rebuilds()
                .tables_for_test("t1")
        };
        // 1 回の失敗ごとに少なくとも 1 行か 1 件のキーが進むので、遅い機械でも行の数で終わる。
        let mut attempts = 0;
        let succeeded = loop {
            let (result, steps) = count_steps(&core, || attempt(&core));
            let Err(code) = result else { break true };
            assert_eq!(code, "54000", "{label}");
            attempts += 1;
            if pending().is_empty() {
                break false;
            }
            assert!(steps > 0, "{label}: attempt {attempts} made no progress");
            assert!(attempts <= ROWS, "{label}: too many attempts");
        };
        assert!(attempts > 0, "{label}: the limit was never hit");
        drop(core);
        assert!(is_complete(&path, "t1"), "{label}");
        if !succeeded {
            let core = EngineCore::open(&path).expect("open");
            assert_eq!(attempt(&core), Ok(()), "{label}");
        }
    }
}

/// 1 行を読むだけで期限を過ぎる遅さでも、自動コミットの文は期限で終わるたびに必ず 1 区切り進む。文の外の大きい
/// 作り直しと、文の中の小さい作り直しの両方。
#[test]
fn an_autocommit_statement_ended_by_its_deadline_always_advances() {
    for (label, open) in [
        ("large", open_limited as fn(&Path) -> EngineCore),
        ("small", |p| EngineCore::open(p).expect("open")),
    ] {
        let (_g, path) = stuck("uniq-limits-deadline");
        let core = Arc::new(open(&path));
        {
            // 1 行（60 ms）が期限（50 ms）より長いので、期限の中では 1 行も終わらない。
            let _delay = RowDelay::set(60);
            for attempt in 0..3 {
                let deadline = crate::interrupt::StatementDeadline::after(
                    Instant::now(),
                    Duration::from_millis(50),
                );
                let _scope = crate::interrupt::DeadlineScope::install(deadline);
                let (result, steps) = count_steps(&core, || exec(&core, "t1", INSERT));
                assert_eq!(result, Err("57014".to_string()), "{label}");
                assert!(steps > 0, "{label}: attempt {attempt} made no progress");
            }
        }
        assert_eq!(exec(&core, "t1", INSERT), Ok(()), "{label}");
    }
}

/// 上限の半分より長い間（[`late_attempt`]）。
const PAUSE: &str = "";
/// wire 層が要求のたびに行う期限の確認。
const RELEASE: &str = "<release>";

/// 上限で必ず失敗する明示 Tx を 1 回試し、`(失敗した文, 作り直しの commit の数)` を返す。
fn late_attempt<'s>(
    core: &Arc<EngineCore>,
    limit: Duration,
    steps: &[&'s str],
) -> (&'s str, usize) {
    let ctx = PolicyContext::with_visibilities("t1", [Visibility::Public, Visibility::Private])
        .expect("valid tenant");
    let mut session = SessionState::default();
    let mut txn = core.new_session_transaction();
    let (failed, count) = count_steps(core, || {
        let mut failed = None;
        for sql in steps {
            match *sql {
                PAUSE => std::thread::sleep(limit.mul_f32(0.6)),
                RELEASE => {
                    txn.release_if_expired();
                }
                sql => {
                    if let Err(e) = core.execute_sql_in_txn(&ctx, &mut session, &mut txn, sql) {
                        failed = Some((sql, e.wire_code().to_string()));
                        break;
                    }
                }
            }
        }
        core.execute_sql_in_txn(&ctx, &mut session, &mut txn, "ROLLBACK")
            .expect("rollback");
        failed
    });
    let (sql, code) = failed.expect("the transaction must fail");
    assert_eq!(code, "54000", "{steps:?}");
    (sql, count)
}

/// 始まる前に上限を過ぎていた文は、何も実行しないので、作り直しを頼まず、進めもしない。
#[test]
fn a_statement_that_starts_after_the_limit_advances_nothing() {
    let (_g, path) = stuck("uniq-limits-late-start");
    let core = short(open_limited(&path));
    let steps = ["BEGIN", PAUSE, PAUSE, INSERT, "COMMIT"];
    assert_eq!(late_attempt(&core, LIMIT, &steps), (INSERT, 0));
    let pending = core.storage_handle().pending_rebuilds();
    assert!(pending.tables_for_test("t1").is_empty());
}

/// 上限の後半に書き始めて上限で失敗する明示 Tx も、失敗のたびに作り直しを必ず進める。休みと残り時間に頼らない。
///
/// 混んだ機械で `INSERT` が上限の内側で始まらなかった回は、この形にならないので数えず、上限を倍にして試し直す。
/// `INSERT` の途中で過ぎる形は、時計の位置を全部試す `expiry.rs` が固定する。
#[test]
fn an_explicit_transaction_ended_by_a_limit_always_advances() {
    let forms: [(&str, &[&str]); 5] = [
        ("commit", &["BEGIN", PAUSE, INSERT, PAUSE, "COMMIT"]),
        (
            "next statement",
            &[
                "BEGIN",
                PAUSE,
                INSERT,
                PAUSE,
                "SELECT id FROM other",
                "COMMIT",
            ],
        ),
        (
            "next request",
            &["BEGIN", PAUSE, INSERT, PAUSE, RELEASE, "COMMIT"],
        ),
        (
            "change log limit",
            &["BEGIN", PAUSE, INSERT, PAUSE, "COMMIT"],
        ),
        (
            "change log limit, savepoint",
            &["BEGIN", "SAVEPOINT p", PAUSE, INSERT, PAUSE, "COMMIT"],
        ),
    ];
    for (label, steps) in forms {
        let (_g, path) = stuck("uniq-limits-late");
        run(&path, &OTHER_TABLE);
        let open = || {
            if label.starts_with("change log") {
                open_limited(&path)
            } else {
                EngineCore::open(&path).expect("open")
            }
        };
        let mut limit = LIMIT;
        let mut core = with_limit(open(), limit);
        // 1 回で少なくとも 1 行か 1 件のキーが進むので、行の数で必ず終わる。
        for attempt in 0.. {
            let (failed, count) = late_attempt(&core, limit, steps);
            if failed == INSERT {
                limit *= 2;
                assert!(limit < LIMIT * 100, "{label}: INSERT never started in time");
                drop(core);
                core = with_limit(open(), limit);
                continue;
            }
            let pending = core.storage_handle().pending_rebuilds();
            if pending.tables_for_test("t1").is_empty() {
                break;
            }
            assert!(count > 0, "{label}: attempt {attempt} made no progress");
            assert!(attempt <= ROWS, "{label}: too many attempts");
        }
        drop(core);
        assert!(is_complete(&path, "t1"), "{label}");
        assert_eq!(exec(&open(), "t1", INSERT), Ok(()), "{label}");
    }
}

/// Sync 区間の試験の主体（初期ロール）だけを足す。
pub(super) fn with_admin(path: &Path) {
    let core = EngineCore::open(path).expect("open");
    core.storage_handle()
        .create_role("t1", &role("admin_r"))
        .expect("role");
}

/// 1 つの Sync 区間で `statements` を実行し、確定する。
pub(super) fn section(core: &EngineCore, statements: &[&str]) -> Result<(), String> {
    let (ctx, mut session) = role_session(ADMIN);
    let mut txn = core.new_session_transaction();
    for sql in statements {
        in_section(core, &ctx, &mut session, &mut txn, sql)?;
    }
    txn.commit_implicit(&mut session)
        .map_err(|e| e.wire_code().to_string())
}

/// 登録は、作り直しが残っていない表には作らず、残りが無くなれば外れる。
#[test]
fn only_an_unfinished_rebuild_stays_registered() {
    let (_g, path) = stuck("uniq-limits-registry");
    let core = Arc::new(EngineCore::open(&path).expect("open"));
    let pending = || {
        core.storage_handle()
            .pending_rebuilds()
            .tables_for_test("t1")
    };
    exec(&core, "t1", "CREATE TABLE fresh (id INT PRIMARY KEY)").expect("create");
    let fresh = ["BEGIN", "INSERT INTO fresh (id) VALUES (1)", "COMMIT"];
    assert_eq!(try_txn(&core, "t1", &fresh), Ok(()));
    assert!(pending().is_empty(), "a new table has nothing to rebuild");

    assert_eq!(
        try_txn(&core, "t1", &["BEGIN", INSERT, "COMMIT"]),
        Ok(()),
        "built within the statement"
    );
    let next = ["BEGIN", "INSERT INTO fresh (id) VALUES (2)", "COMMIT"];
    let (result, steps) = count_steps(&core, || try_txn(&core, "t1", &next));
    assert_eq!((result, steps), (Ok(()), 0));
    assert!(pending().is_empty());
}

/// 1 commit に積めるバイト数の上限を `bytes` にして開く。
fn open_with_max_bytes(path: &Path, bytes: usize) -> Arc<EngineCore> {
    open_with(
        path,
        CaptureLimits {
            max_payload_bytes: bytes,
            ..CaptureLimits::default()
        },
    )
}

pub(super) fn open_with(path: &Path, limits: CaptureLimits) -> Arc<EngineCore> {
    let mut storage = crate::storage::Storage::open(path).expect("open");
    storage.enable_change_log_with(limits).expect("enable");
    Arc::new(EngineCore::from_storage(
        storage,
        Box::new(crate::kernel::CpuScalarProvider),
    ))
}

/// 行数が少なくても、キーのバイト数が 1 commit の上限を超える作り直しは分けて進み、必ず通る。
#[test]
fn a_rebuild_with_few_wide_keys_makes_progress() {
    const MAX_BYTES: usize = 40_000;
    let wide = |id: usize| format!("({id}, '{}')", format!("{id:04}").repeat(100));
    let fixture = |label: &str| {
        let path = unique_db_path(label);
        let guard = CleanupGuard(path.clone());
        let rows: Vec<String> = (1..=60).map(wide).collect();
        run(
            &path,
            &[
                "CREATE TABLE w (id INT PRIMARY KEY, t TEXT UNIQUE)",
                &format!("INSERT INTO w (id, t) VALUES {}", rows.join(", ")),
            ],
        );
        delete_every_index_table(&path);
        (guard, path)
    };
    let insert = format!("INSERT INTO w (id, t) VALUES {}", wide(900));

    let (_g, path) = fixture("uniq-limits-wide");
    let core = open_with_max_bytes(&path, MAX_BYTES);
    let (result, steps) = count_steps(&core, || exec(&core, "t1", &insert));
    assert_eq!(result, Ok(()));
    assert!(steps > 3, "{steps}");

    let (_g, path) = fixture("uniq-limits-wide-txn");
    let core = open_with_max_bytes(&path, MAX_BYTES);
    let (mut attempts, mut total) = (0, 0);
    loop {
        let (result, steps) = count_steps(&core, || {
            try_txn(&core, "t1", &["BEGIN", &insert, "COMMIT"])
        });
        total += steps;
        let Err(code) = result else { break };
        assert_eq!(code, "54000");
        attempts += 1;
        assert_eq!(steps, 1, "attempt {attempts}");
        assert!(attempts < 40, "no progress");
    }
    assert!(attempts > 0 && total > 1, "{attempts} {total}");

    // Sync 区間の最初の文はやり直し、2 文目は作り直しを終えて 1 回だけ失敗する。
    for (statements, failures) in [
        (vec![insert.as_str()], 0),
        (vec!["DELETE FROM w WHERE id = 1", insert.as_str()], 1),
    ] {
        let (_g, path) = fixture("uniq-limits-wide-section");
        with_admin(&path);
        let core = open_with_max_bytes(&path, MAX_BYTES);
        for _ in 0..failures {
            assert_eq!(section(&core, &statements), Err("54000".to_string()));
        }
        assert_eq!(section(&core, &statements), Ok(()), "{failures}");
    }
}

/// 文の書き込みだけで上限の大半を使い、残りの小さい作り直しが同じ commit に収まらない文も、失敗を見せずに通る。
/// 明示 Tx では、次の Tx が作り直しを進めてから通る。
#[test]
fn a_statement_close_to_the_commit_limit_is_retried_after_the_rebuild() {
    let path = unique_db_path("uniq-limits-near");
    let _g = CleanupGuard(path.clone());
    let row = |id: usize| format!("({id}, '{}')", format!("{id:04}").repeat(100));
    let rows = |from: usize, to: usize| (from..to).map(row).collect::<Vec<_>>().join(", ");
    run(
        &path,
        &[
            "CREATE TABLE w (id INT PRIMARY KEY, t TEXT UNIQUE)",
            &format!("INSERT INTO w (id, t) VALUES {}", rows(1, 9)),
        ],
    );
    with_admin(&path);
    let measured = |max_bytes: usize, count: usize, rebuild: bool| {
        if rebuild {
            delete_every_index_table(&path);
        }
        let core = open_with_max_bytes(&path, max_bytes);
        let sql = format!("INSERT INTO w (id, t) VALUES {}", rows(1000, 1000 + count));
        let result = exec(&core, "t1", &sql);
        if result.is_ok() {
            // 毎回同じ状態から始める。
            exec(&core, "t1", "DELETE FROM w WHERE id >= 1000").expect("cleanup");
        }
        result
    };
    // 索引が完成していれば通る最大の行数を求める。
    let max_bytes = 60_000;
    let fits = (1..200)
        .take_while(|n| measured(max_bytes, *n, false).is_ok())
        .last()
        .expect("some rows fit");
    assert_eq!(measured(max_bytes, fits, true), Ok(()));
    assert_eq!(
        measured(max_bytes, fits + 1, true),
        Err("54000".to_string()),
        "too large on its own"
    );

    delete_every_index_table(&path);
    let core = open_with_max_bytes(&path, max_bytes);
    let sql = format!("INSERT INTO w (id, t) VALUES {}", rows(1000, 1000 + fits));
    let attempt = || try_txn(&core, "t1", &["BEGIN", &sql, "COMMIT"]);
    assert_eq!(attempt(), Err("54000".to_string()));
    assert_eq!(attempt(), Ok(()));
    exec(&core, "t1", "DELETE FROM w WHERE id >= 1000").expect("cleanup");
    drop(core);

    // Sync 区間では確定のときに上限を超える。
    delete_every_index_table(&path);
    let core = open_with_max_bytes(&path, max_bytes);
    assert_eq!(section(&core, &[&sql]), Err("54000".to_string()));
    assert_eq!(section(&core, &[&sql]), Ok(()));
}
