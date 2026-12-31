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
    Arc::new(core.with_transaction_limits(TransactionLimits {
        max_duration: LIMIT,
        ..TransactionLimits::default()
    }))
}

/// 登録された作り直しは、無関係な Tx の時間を使い切らない。作り直しを進めた Tx 自身が成功する。
#[test]
fn a_registered_rebuild_leaves_time_for_an_unrelated_transaction() {
    let (_g, path) = stuck("uniq-limits-unrelated");
    run(&path, &["CREATE TABLE other (id INT PRIMARY KEY)"]);
    // 1 commit 分は 7 行（112 ms）で、時間で切らなければ必ず上限を超える。
    let core = short(open_with_max_keys(&path, 200));
    let failed = try_txn(&core, "t1", &["BEGIN", INSERT, "COMMIT"]);
    assert_eq!(failed, Err("54000".to_string()));
    let _delay = RowDelay::set(16);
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
    let _delay = RowDelay::set(60);
    let advance = |left: u64| {
        let until = Instant::now().checked_add(Duration::from_millis(left));
        let storage = core.storage_handle();
        count_steps(&core, || {
            crate::constraint::rebuild::advance_registered(storage, "t1", until)
        })
        .1
    };
    assert_eq!(advance(20), 0, "too little time is left");
    assert_eq!(advance(100), 1, "one row takes more than half of the time");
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
        })
        .1
    };
    let delay = RowDelay::set(60);
    assert_eq!(advance("t1", 100), 1, "one row takes more than half");
    drop(delay);
    for _ in 0..5 {
        assert_eq!(advance("t1", 60_000), 0, "resting");
    }
    assert_eq!(advance("t2", 60_000), 1, "another tenant is not resting");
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
    let _delay = RowDelay::set(60);
    let mut succeeded = 0;
    for id in 0..20 {
        let insert = format!("INSERT INTO other (id) VALUES ({id})");
        let deadline =
            crate::interrupt::StatementDeadline::after(Instant::now(), Duration::from_millis(30));
        let _scope = crate::interrupt::DeadlineScope::install(deadline);
        let (result, steps) = count_steps(&core, || {
            try_txn(&core, "t1", &["BEGIN", &insert, "COMMIT"])
        });
        assert_eq!(steps, 0, "{result:?}");
        succeeded += usize::from(result.is_ok());
    }
    // 遅い機械では 30 ms に収まらない回もあるので、全部の成功は求めない。
    assert!(succeeded > 0);
}

/// 1 commit 分の作り直しが文の期限より長くても、自動コミットの文は再試行のたびに進み、有限回で通る。
#[test]
fn an_autocommit_statement_makes_progress_under_a_short_deadline() {
    let (_g, path) = stuck("uniq-limits-autocommit");
    let core = limited(&path);
    // 1 commit 分は 4 行以上（64 ms 以上）で、時間で切らなければ必ず期限を超える。
    let _delay = RowDelay::set(16);
    let mut failures = 0;
    loop {
        let deadline =
            crate::interrupt::StatementDeadline::after(Instant::now(), Duration::from_millis(50));
        let _scope = crate::interrupt::DeadlineScope::install(deadline);
        match exec(&core, "t1", INSERT) {
            Ok(()) => break,
            Err(code) => assert_eq!(code, "57014"),
        }
        failures += 1;
        assert!(failures < 200, "no progress");
    }
    assert!(failures > 0);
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
            crate::constraint::rebuild::advance_registered(storage, "t1", until);
            let waited = started.elapsed();
            assert!(waited < Duration::from_secs(1), "{waited:?}");
        });
    });
}

type Attempt = fn(&EngineCore) -> Result<(), String>;

/// 文の中で作り終える大きさの作り直しも、上限で取り消されたら登録され、再試行のたびに進んで必ず通る。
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
        let core = short(EngineCore::open(&path).expect("open"));
        // 40 行で 400 ms。文の中で作り終えようとする限り、必ず上限を超える。
        let _delay = RowDelay::set(10);
        let mut attempts = 0;
        while let Err(code) = attempt(&core) {
            assert_eq!(code, "54000", "{label}");
            attempts += 1;
            assert!(attempts < 60, "{label}: no progress");
        }
        assert!(attempts > 0, "{label}: the limit was never hit");
        drop(core);
        assert!(is_complete(&path, "t1"), "{label}");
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
    let mut attempts = 0;
    while let Err(code) = try_txn(&core, "t1", &["BEGIN", &insert, "COMMIT"]) {
        assert_eq!(code, "54000");
        attempts += 1;
        assert!(attempts < 40, "no progress");
    }
    assert!(attempts > 1, "{attempts}");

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
