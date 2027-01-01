//! 書き込みの占有を持つ Tx の時間の上限を、実時間で確かめる（SQL-31・SQL-46 ポインタ、Issue #4661。設計記録:
//! `docs/design/explicit-transaction.md`「占有を持ち続けられる時間」）。
//!
//! 固定することは 3 つ。(1) 占有を持つ Tx の長い `DO` は、上限で止まって占有を放す（直す前は最後まで動いて成功した）。
//! (2) 占有を待つ文は、既定の待機上限ではなく Tx の残り時間で、待機上限と同じ `55P03` で終わる。(3) 占有なしで上限より長く読んだ Tx の応答は、
//! 1 つの文の中で読んでから書く形を除いて変わらない。実時間に依存するため、ほかの試験と束ねない。
//! 機械の速さには頼らない: 文が上限の内側で始まらなかった回は捨て、上限を倍にしてやり直す（[`within_the_limit`]）。
//! 文の種類ごとの網羅は、時計を進める単体テスト（`src/core/txn_duration_tests.rs`）が受け持つ。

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
use engine::storage::{Storage, Visibility};

#[path = "../src/test_util/temp_db.rs"]
mod temp_db;
use temp_db::{unique_db_path, CleanupGuard};

/// 最初に試す上限。自動コミットの `DO` の上限にも使う。
const LIMIT: Duration = Duration::from_secs(1);

/// `attempt` を、上限を倍にしながら `Some` が返るまで繰り返す。`None` は、文が上限の内側で始まらなかった回。
/// 上限は、占有の既定の待機上限（30 秒）を超えない範囲で伸ばす。
fn within_the_limit<T>(mut attempt: impl FnMut(Duration) -> Option<T>) -> T {
    (0..5)
        .find_map(|n| attempt(LIMIT * 2u32.pow(n)))
        .expect("a statement never started within the limit")
}

fn limits(max_duration: Duration) -> TransactionLimits {
    TransactionLimits {
        max_duration,
        max_statements: 1000,
    }
}

struct Conn<'a> {
    core: &'a EngineCore,
    session: SessionState,
    txn: SessionTransaction<'a>,
}

impl<'a> Conn<'a> {
    fn new(core: &'a EngineCore, max_duration: Duration) -> Self {
        let mut session = SessionState::default();
        session.allow_ddl();
        Self {
            core,
            session,
            txn: SessionTransaction::new(limits(max_duration)),
        }
    }

    fn run(&mut self, sql: &str) -> Result<(), SqlSurfaceError> {
        let ctx = PolicyContext::with_visibilities("t1", [Visibility::Public, Visibility::Private])
            .expect("tenant");
        self.core
            .execute_sql_in_txn(&ctx, &mut self.session, &mut self.txn, sql)
            .map(|_| ())
    }
}

fn open(label: &str) -> (CleanupGuard, EngineCore) {
    let path = unique_db_path(label);
    let guard = CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    // 自動コミットの `DO` が開く Tx は、接続ではなく core の上限を使う。
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider))
        .with_transaction_limits(limits(LIMIT));
    let rows: Vec<String> = (0..2000).map(|i| format!("({i})")).collect();
    let mut c = Conn::new(&core, Duration::from_secs(600));
    for sql in [
        "CREATE TABLE t (id INT PRIMARY KEY)",
        "CREATE TABLE r (id INT PRIMARY KEY)",
        &format!("INSERT INTO r (id) VALUES {}", rows.join(", ")),
    ] {
        c.run(sql).expect("setup");
    }
    drop(c);
    (guard, core)
}

#[test]
fn a_long_do_block_stops_at_the_limit_and_releases_the_writer() {
    let (_g, core) = open("sql4661-duration-do");
    let (mut c, error) = within_the_limit(|limit| {
        let mut c = Conn::new(&core, limit);
        let began = Instant::now();
        c.run("BEGIN").expect("begin");
        if let Err(e) = c.run(WRITE) {
            assert_eq!(e.wire_code(), "54000", "only a late start fails here");
            return None;
        }
        let result = run_past_the_limit(&mut c, began, limit, &long_read(""))?;
        Some((c, result.expect_err("the block outlives the limit")))
    });
    assert_eq!(error.wire_code(), "54000");
    assert_eq!(c.txn.status(), TransactionStatus::Failed);

    let mut other = Conn::new(&core, Duration::from_secs(600));
    other.run("BEGIN").expect("begin");
    other
        .run("LOCK TABLE t IN ACCESS EXCLUSIVE MODE NOWAIT")
        .expect("the writer is free before ROLLBACK");
    other.run("ROLLBACK").expect("rollback");
    c.run("ROLLBACK").expect("rollback");
}

#[test]
fn waiting_for_the_writer_ends_at_the_limit() {
    let (_g, core) = open("sql4661-duration-wait");
    let mut holder = Conn::new(&core, Duration::from_secs(600));
    holder.run("BEGIN").expect("begin");
    holder.run(WRITE).expect("take the writer");
    // 占有は最後まで空かない。待機上限（30 秒）より先に返れば、Tx の残り時間で待つのをやめている。
    let attempt = |limit: Duration| {
        let mut c = Conn::new(&core, limit);
        c.run("BEGIN").expect("begin");
        let started = Instant::now();
        let error = c
            .run("INSERT INTO t (id) VALUES (2)")
            .expect_err("the writer is held");
        assert_eq!(c.txn.status(), TransactionStatus::Failed);
        if error.wire_code() == "54000" {
            return None;
        }
        // 待機上限で切れたときと同じ文言で、残り時間も占有の持ち主も載せない。
        let expected = SqlSurfaceError::LockNotAvailable;
        assert_eq!(error.to_string(), expected.to_string());
        Some((error.wire_code(), started.elapsed()))
    };
    // 同じスレッドの再取得は待たずに `55P03` になるので、別スレッドから待つ。
    let (code, elapsed) = std::thread::scope(|scope| {
        let wait = scope.spawn(|| within_the_limit(attempt));
        wait.join().expect("thread")
    });
    assert_eq!(code, "55P03");
    assert!(
        elapsed < engine::storage::DEFAULT_WRITE_LOCK_WAIT,
        "{elapsed:?}"
    );

    // 待つ前から上限を過ぎていれば、占有が空いていなくても `54000`。
    let block = long_read(&format!("{WRITE};"));
    let late = std::thread::scope(|scope| {
        let wait = scope.spawn(|| answers(&core, &["BEGIN", &block, "ROLLBACK"]));
        wait.join().expect("thread")
    });
    assert_eq!(late, ["ok", "54000", "ok"]);
    holder.run("ROLLBACK").expect("rollback");
}

/// DDL・権限・ロールの文だけは、占有を待つうちに上限が来ると、以前と同じ `54000` で終わる。
#[test]
fn waiting_ddl_ends_with_the_limit_code() {
    let (_g, core) = open("sql4661-duration-wait-ddl");
    // 最初に作るロール（ID 1）が、権限を配る表の所有者になる。
    let owner = |limit: Duration| {
        let mut c = Conn::new(&core, limit);
        c.session.bind_role_ids(1, 1);
        assert!(c.session.bind_resolution_tenant("t1"));
        c
    };
    let mut setup = Conn::new(&core, Duration::from_secs(600));
    for sql in ["CREATE ROLE owner", "CREATE ROLE granted"] {
        setup.run(sql).expect(sql);
    }
    let mut setup = owner(Duration::from_secs(600));
    for sql in [
        "CREATE TABLE owned (id INT PRIMARY KEY)",
        "GRANT SELECT ON owned TO granted",
    ] {
        setup.run(sql).expect(sql);
    }
    let mut holder = Conn::new(&core, Duration::from_secs(600));
    holder.run("BEGIN").expect("begin");
    holder.run(WRITE).expect("take the writer");
    let mut answers = Vec::new();
    for sql in [
        "CREATE TABLE made (id INT PRIMARY KEY)",
        "CREATE ROLE made",
        "GRANT INSERT ON owned TO granted",
        "REVOKE SELECT ON owned FROM granted",
    ] {
        let attempt = |limit: Duration| {
            let mut c = if sql.starts_with("CREATE") {
                Conn::new(&core, limit)
            } else {
                owner(limit)
            };
            let began = Instant::now();
            c.run("BEGIN").expect("begin");
            // 上限の内側で始まったなら、待ってから終わっている。
            let in_time = began.elapsed() < limit;
            let error = c.run(sql).expect_err("the writer is held");
            assert_eq!(c.txn.status(), TransactionStatus::Failed, "{sql}");
            in_time.then(|| (error.wire_code(), began.elapsed() >= limit))
        };
        let answer = std::thread::scope(|scope| {
            let wait = scope.spawn(|| within_the_limit(attempt));
            wait.join().expect("thread")
        });
        answers.push(answer);
    }
    assert_eq!(answers, [("54000", true); 4]);
    holder.run("ROLLBACK").expect("rollback");
}

/// 繰り返しの多い `DO`。長く動かすのは [`run_past_the_limit`] で、繰り返しの速さには頼らない。
fn long_read(then: &str) -> String {
    format!(
        "DO $$ DECLARE i INT := 0; n BIGINT; BEGIN \
         WHILE i < 100 LOOP i := i + 1; SELECT count(*) INTO n FROM r WHERE id > i; END LOOP; \
         {then} END $$"
    )
}

/// 最初の中断の確認点で、上限を過ぎるまで眠る。残りは必ず上限を過ぎてから動く。`began`（Tx の開始より前）から
/// 確認点までに上限を過ぎていれば、文が上限の内側で始まったと言えないので `None`。
fn run_past_the_limit(
    c: &mut Conn<'_>,
    began: Instant,
    limit: Duration,
    sql: &str,
) -> Option<Result<(), SqlSurfaceError>> {
    let first = Rc::new(Cell::new(None));
    let seen = Rc::clone(&first);
    let _poll = InterruptScope::install(Box::new(move || {
        if seen.get().is_none() {
            seen.set(Some(began.elapsed()));
            std::thread::sleep(limit + Duration::from_millis(50));
        }
        None
    }));
    let result = c.run(sql);
    match first.get() {
        Some(elapsed) => (elapsed < limit).then_some(result),
        // 開始時に上限を過ぎていた。
        None => {
            assert_eq!(result.expect_err(sql).wire_code(), "54000", "{sql}");
            None
        }
    }
}

const WRITE: &str = "INSERT INTO t (id) VALUES (1)";

/// 文ごとの結果（`ok` か SQLSTATE）。`DO` は必ず上限の内側で始め、上限より長く動かす。
fn answers(core: &EngineCore, statements: &[&str]) -> Vec<&'static str> {
    within_the_limit(|limit| {
        let mut c = Conn::new(core, limit);
        let began = Instant::now();
        statements
            .iter()
            .map(|sql| {
                let result = if sql.starts_with("DO") {
                    run_past_the_limit(&mut c, began, limit, sql)?
                } else {
                    c.run(sql)
                };
                Some(result.map_or_else(|e| e.wire_code(), |()| "ok"))
            })
            .collect()
    })
}

fn count(core: &EngineCore) -> usize {
    let ctx = PolicyContext::with_visibilities("t1", [Visibility::Public, Visibility::Private])
        .expect("tenant");
    match core.execute_sql_in_session(&ctx, &mut SessionState::default(), "SELECT id FROM t") {
        Ok(engine::sql::SqlOutcome::Query(result)) => result.rows.len(),
        other => panic!("{other:?}"),
    }
}

/// 占有なしで上限より長く読んだ Tx の応答は、文の実行中の上限を入れる前と同じ。上限の起点が、文と文の間の判定と
/// 同じ（Tx の開始）だから、最初の書き込みは占有を待つ前に `54000` になる。
#[test]
fn answers_after_a_long_read_are_unchanged() {
    let (_g, core) = open("sql4661-duration-read-first");
    let read = long_read("");
    let read_then_write = long_read(&format!("{WRITE};"));
    let shapes: &[(&[&str], &[&str])] = &[
        (
            &["BEGIN", &read, WRITE, "ROLLBACK"],
            &["ok", "ok", "54000", "ok"],
        ),
        (
            &["BEGIN", &read, "SELECT id FROM t", "ROLLBACK"],
            &["ok", "ok", "54000", "ok"],
        ),
        (&["BEGIN", &read, "COMMIT"], &["ok", "ok", "54000"]),
        (&["BEGIN", &read, "ROLLBACK"], &["ok", "ok", "ok"]),
        (
            &["BEGIN READ ONLY", &read, "COMMIT"],
            &["ok", "ok", "54000"],
        ),
        // 自動コミットの `DO` は 1 つの Tx で動き、読むだけでも、書いても、確定で上限に当たる。
        (&[&read], &["54000"]),
        (&[&read_then_write], &["54000"]),
    ];
    for (statements, expected) in shapes {
        assert_eq!(&answers(&core, statements), expected, "{statements:?}");
    }
    assert_eq!(count(&core), 0);
}

/// 1 つの文の中で、上限を過ぎてから初めて書く形だけは変わる。以前はその文が成功し、`COMMIT` が必ず `54000` に
/// なった。今は、占有を取った時点で、書く前に `54000` になる。どちらも何も残らない。
#[test]
fn a_block_that_first_writes_after_the_limit_stops_before_writing() {
    let (_g, core) = open("sql4661-duration-late-write");
    let block = long_read(&format!("{WRITE};"));
    assert_eq!(
        answers(&core, &["BEGIN", &block, "ROLLBACK"]),
        ["ok", "54000", "ok"]
    );
    assert_eq!(count(&core), 0);
}

/// 最初の確認点の後に上限を過ぎた文は、時計を読む確認点がまだあれば `54000` で止まり、無ければ成功と返る。
/// どちらでもその Tx は確定できず、何も残らない。Tx を開かない自動コミットの 1 文だけは、上限の対象外なので確定する。
#[test]
fn a_statement_that_outlives_the_limit_is_never_committed_in_a_transaction() {
    // (文, Tx の中の応答, 自動コミットで確定した後にもう一度流したときの応答)
    let statements = [
        ("CREATE UNIQUE INDEX ix ON small (id, a)", "ok", "42P07"),
        (
            "CREATE TABLE copied AS SELECT id FROM small",
            "54000",
            "42P07",
        ),
        ("INSERT INTO t (id) SELECT id FROM small", "54000", "23505"),
    ];
    for (sql, in_txn, exists) in statements {
        // 成功と返った文の後は、確定か次の文が `54000`。止まった文の後は、失敗した Tx として拒む。
        let next = if in_txn == "ok" { "54000" } else { "25P02" };
        // 暗黙 Tx の区間は、失敗した文で終わる。
        let section = if in_txn == "ok" { "54000" } else { "ended" };
        for (begin, end, expected) in [
            ("BEGIN", "COMMIT", [in_txn, next, "ok"]),
            ("BEGIN", "SELECT id FROM t", [in_txn, next, "ok"]),
            ("implicit", "implicit", [in_txn, section, "ok"]),
            ("", "", ["ok", "ok", exists]),
        ] {
            let code = |r: Result<(), SqlSurfaceError>| r.map_or_else(|e| e.wire_code(), |()| "ok");
            let got = within_the_limit(|limit| {
                let (_g, core) = open("sql4661-duration-finished");
                let mut other = Conn::new(&core, Duration::from_secs(600));
                for sql in [
                    "CREATE TABLE small (id INT PRIMARY KEY, a INT)",
                    "INSERT INTO small (id, a) VALUES (1, 1), (2, 2)",
                ] {
                    other.run(sql).expect(sql);
                }
                let mut c = Conn::new(&core, limit);
                let began = Instant::now();
                match begin {
                    "" => {}
                    "implicit" => core
                        .begin_implicit_transaction(&mut c.txn, &c.session)
                        .expect(begin),
                    _ => c.run(begin).expect(begin),
                }
                let finished = code(run_past_the_limit(&mut c, began, limit, sql)?);
                let ended = match end {
                    "" => "ok",
                    "implicit" if finished != "ok" => {
                        assert_eq!(c.txn.status(), TransactionStatus::Idle);
                        "ended"
                    }
                    "implicit" => code(c.txn.commit_implicit(&mut c.session)),
                    _ => code(c.run(end)),
                };
                // 成功すれば、1 回目は残っていない。
                Some([finished, ended, code(other.run(sql))])
            });
            assert_eq!(got, expected, "{sql}, {begin:?}, {end:?}");
        }
    }
}
