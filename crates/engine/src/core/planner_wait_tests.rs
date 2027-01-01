//! `USING PLAN` の LLM の応答を待つ間にも、書き込みの占有を持つ Tx の時間の上限・文の期限・取り消しが効くことの
//! 単体テスト（SQL-31・SQL-71・PLAN-9 ポインタ、Issue #4661。設計記録: `docs/design/explicit-transaction.md`）。
//!
//! 実時間では待たない。LLM の代わりのスタブが、呼ばれている間に試験用の時計を進めるか取り消しを立てる。待つ間に
//! 確かめる実装（[`Kind::Watching`]）と、確かめない実装（[`Kind::Blocking`]。戻った直後に止まる）の両方で見る。

use super::*;
use crate::embedding::{EmbedError, Embedder, HashingEmbedder};
use crate::interrupt::{
    advance_clock, take_site_log, DeadlineScope, InterruptReason, InterruptScope, StatementDeadline,
};
use crate::kernel::CpuScalarProvider;
use crate::query_planner::{LlmClient, PlanError};
use crate::sql::allowlist::SqlSurfaceError;
use crate::sql::mode::SessionState;
use crate::sql::transaction::{
    transaction_limit_exceeded_error, SessionTransaction, TransactionLimits, TransactionStatus,
    TxnReadSource,
};
use crate::sql::SqlOutcome;
use crate::storage::{Storage, Visibility};
use crate::test_util::temp_db::{unique_db_path, CleanupGuard};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const DIM: u32 = 8;
const LIMIT: Duration = Duration::from_secs(600);
/// 上限（[`LIMIT`]）を確実に過ぎる進み幅。
const JUMP: Duration = Duration::from_secs(3600);
/// 文の期限（300 秒）だけを過ぎ、Tx の上限（[`LIMIT`]）は過ぎない進み幅。
const SHORT_JUMP: Duration = Duration::from_secs(400);
const ANSWER: &str = r#"{"search_terms": ["alpha"], "path_hint": null, "kind_hint": null}"#;
/// 質問の文。エラーへ出ないことを確かめるための目印を含む。
const SECRET: &str = "marker4661";

const SELECT: &str = "SELECT path FROM files USING PLAN('alpha marker4661') LIMIT 10";
const WRITE: &str =
    "INSERT INTO files (path, body, embedding) VALUES ('b.md', 'beta', '[1,0,0,0,0,0,0,0]')";

#[derive(Debug, Clone, Copy, PartialEq)]
enum Kind {
    /// 待つ間に中断を確かめる実装。
    Watching,
    /// 既定の実装のままの、中断を確かめない実装。
    Blocking,
}

/// LLM が応答するまでに起きること。
#[derive(Debug, Clone, Copy, PartialEq)]
enum Event {
    Nothing,
    TimePasses,
    /// 文の期限だけが過ぎる。
    StatementTimePasses,
    Canceled,
    /// 応答せずに失敗する。
    Fails,
    TimePassesAndFails,
}

#[derive(Default)]
struct Control {
    event: Mutex<Option<Event>>,
    embedder_is_slow: AtomicBool,
    canceled: AtomicBool,
    calls: AtomicUsize,
    embedded: AtomicUsize,
}

impl Control {
    fn event(&self) -> Event {
        self.event.lock().expect("event").unwrap_or(Event::Nothing)
    }

    /// 応答するまでの出来事を起こす。時計の進みは、試験の側の [`advance_clock`] のガードが戻す。
    fn happen(&self) {
        match self.event() {
            Event::TimePasses | Event::TimePassesAndFails => {
                std::mem::forget(advance_clock(JUMP));
            }
            Event::StatementTimePasses => std::mem::forget(advance_clock(SHORT_JUMP)),
            Event::Canceled => self.canceled.store(true, Ordering::SeqCst),
            Event::Nothing | Event::Fails => {}
        }
    }

    fn answer(&self) -> Result<String, PlanError> {
        match self.event() {
            Event::Fails | Event::TimePassesAndFails => Err(PlanError::Unavailable),
            _ => Ok(ANSWER.to_string()),
        }
    }
}

struct Blocking(Arc<Control>);

impl LlmClient for Blocking {
    fn complete(&self, _prompt: &str) -> Result<String, PlanError> {
        self.0.calls.fetch_add(1, Ordering::SeqCst);
        self.0.happen();
        self.0.answer()
    }
}

/// 中断されるまで応答しない（何も起きないときだけ応答する）。
struct Watching(Arc<Control>);

impl LlmClient for Watching {
    fn complete(&self, _prompt: &str) -> Result<String, PlanError> {
        unreachable!("the engine must use the interruptible entry");
    }

    fn complete_interruptible(
        &self,
        _prompt: &str,
        interrupted: &dyn Fn() -> bool,
    ) -> Result<String, PlanError> {
        self.0.calls.fetch_add(1, Ordering::SeqCst);
        assert!(!interrupted(), "nothing has happened yet");
        self.0.happen();
        if interrupted() {
            return Err(PlanError::Timeout);
        }
        assert!(
            matches!(self.0.event(), Event::Nothing | Event::Fails),
            "the wait was not interrupted: {:?}",
            self.0.event()
        );
        self.0.answer()
    }
}

/// 呼ばれている間に時間が過ぎることのある埋め込み。
struct SlowEmbedder(Arc<Control>, HashingEmbedder);

impl Embedder for SlowEmbedder {
    fn dim(&self) -> u32 {
        self.1.dim()
    }

    fn embed_batch(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>, EmbedError> {
        self.0.embedded.fetch_add(1, Ordering::SeqCst);
        if self.0.embedder_is_slow.load(Ordering::SeqCst) {
            std::mem::forget(advance_clock(JUMP));
        }
        self.1.embed_batch(texts)
    }
}

struct World {
    _guard: CleanupGuard,
    core: EngineCore,
    control: Arc<Control>,
}

fn open(label: &str, kind: Kind) -> World {
    let path = unique_db_path(label);
    let guard = CleanupGuard(path.clone());
    let control = Arc::new(Control::default());
    let client: Box<dyn LlmClient> = match kind {
        Kind::Watching => Box::new(Watching(control.clone())),
        Kind::Blocking => Box::new(Blocking(control.clone())),
    };
    let core = EngineCore::from_storage(
        Storage::open(&path).expect("open"),
        Box::new(CpuScalarProvider),
    )
    .with_transaction_limits(TransactionLimits {
        max_duration: LIMIT,
        max_statements: 1_000,
    })
    .with_query_planner(client)
    .with_embedder(Box::new(SlowEmbedder(
        control.clone(),
        HashingEmbedder::new(DIM).expect("dim"),
    )));
    let world = World {
        _guard: guard,
        core,
        control,
    };
    let mut c = Conn::new(&world.core);
    for sql in [
        "CREATE TABLE files (path TEXT PRIMARY KEY, body TEXT NOT NULL, embedding VECTOR(8))",
        "INSERT INTO files (path, body, embedding) VALUES ('a.md', 'alpha', '[0,1,0,0,0,0,0,0]')",
        "CREATE FUNCTION ask() RETURNS TEXT LANGUAGE plpgsql AS $$ DECLARE p TEXT; BEGIN \
         SELECT path INTO p FROM files USING PLAN('alpha marker4661') LIMIT 1; RETURN p; END $$",
    ] {
        c.ok(sql);
    }
    drop(c);
    world
}

struct Conn<'a> {
    core: &'a EngineCore,
    ctx: PolicyContext,
    session: SessionState,
    txn: SessionTransaction<'a>,
}

impl<'a> Conn<'a> {
    fn new(core: &'a EngineCore) -> Self {
        let ctx = PolicyContext::with_visibilities("t1", [Visibility::Public, Visibility::Private])
            .expect("valid tenant");
        let mut session = SessionState::default();
        session.allow_ddl();
        core.load_session_udfs(&ctx, &mut session)
            .expect("load functions");
        Self {
            core,
            ctx,
            session,
            txn: core.new_session_transaction(),
        }
    }

    fn run(&mut self, sql: &str) -> Result<SqlOutcome, SqlSurfaceError> {
        self.core
            .execute_sql_in_txn(&self.ctx, &mut self.session, &mut self.txn, sql)
    }

    fn ok(&mut self, sql: &str) {
        self.run(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    }

    /// `event` が起きる LLM で 1 文を実行し、結果と LLM を呼んだ回数を返す。時計と取り消しは元へ戻す。
    fn run_with(
        &mut self,
        control: &Arc<Control>,
        event: Event,
        sql: &str,
    ) -> (Result<SqlOutcome, SqlSurfaceError>, usize) {
        let _clock = advance_clock(Duration::ZERO);
        let seen = control.clone();
        let _scope = InterruptScope::install(Box::new(move || {
            seen.canceled
                .load(Ordering::SeqCst)
                .then_some(InterruptReason::UserCancel)
        }));
        *control.event.lock().expect("event") = Some(event);
        let before = control.calls.load(Ordering::SeqCst);
        let result = self.run(sql);
        *control.event.lock().expect("event") = None;
        control.canceled.store(false, Ordering::SeqCst);
        let calls = control.calls.load(Ordering::SeqCst) - before;
        (result, calls)
    }
}

fn count_files(core: &EngineCore) -> usize {
    match Conn::new(core)
        .run("SELECT path FROM files ORDER BY path")
        .expect("read")
    {
        SqlOutcome::Query(q) => q.rows.len(),
        other => panic!("{other:?}"),
    }
}

/// 名前が `site` の確認点の、通った順の「中断したか」。
fn fired_at(site: &str) -> Vec<bool> {
    take_site_log()
        .into_iter()
        .filter(|(name, ..)| *name == site)
        .map(|(.., fired)| fired)
        .collect()
}

/// 質問の文がエラーの文言・詳細のどちらにも出ないこと。
fn assert_no_question(e: &SqlSurfaceError, what: &str) {
    for text in [e.to_string(), format!("{e:?}"), e.client_message()] {
        assert!(!text.contains(SECRET), "{what}: {text}");
    }
}

/// LLM を待つ文の形。`DO` と関数は、本体の `SELECT ... USING PLAN` から同じ待ちへ届く。
const STATEMENTS: [(&str, &str); 5] = [
    ("SELECT", SELECT),
    (
        "EXPLAIN",
        "EXPLAIN SELECT path FROM files USING PLAN('alpha marker4661') LIMIT 10",
    ),
    (
        "EXPLAIN VERBOSE",
        "EXPLAIN (VERBOSE) SELECT path FROM files USING PLAN('alpha marker4661') LIMIT 10",
    ),
    (
        "DO",
        "DO $$ DECLARE p TEXT; BEGIN \
         SELECT path INTO p FROM files USING PLAN('alpha marker4661') LIMIT 1; END $$",
    ),
    ("function", "SELECT ask()"),
];

/// 占有を取る文。書き込みの前（確定済みの状態を読む）と後（Tx の中の変更を読む）で、実行の枝が違う。
const PREPARATIONS: [(&str, &str); 2] = [
    (
        "before any write",
        "SELECT path FROM files WHERE path = 'a.md' FOR UPDATE",
    ),
    ("after a write", WRITE),
];

/// 占有を持つ Tx が LLM を待つうちに上限を過ぎたら、`54000` で占有をその場で放し、何も残さない。
#[test]
fn the_limit_stops_the_wait_while_the_writer_is_held() {
    for kind in [Kind::Watching, Kind::Blocking] {
        for (stage, prepare) in PREPARATIONS {
            for (form, sql) in STATEMENTS {
                let what = format!("{kind:?} {stage} {form}");
                let w = open("planner-wait-limit", kind);
                let mut c = Conn::new(&w.core);
                c.ok("BEGIN");
                c.ok(prepare);
                assert!(c.txn.write_txn().is_some(), "{what}: the writer is held");
                let unchanged = matches!(
                    c.txn.read_source().expect("source"),
                    TxnReadSource::Committed
                );
                assert_eq!(unchanged, prepare != WRITE, "{what}: another branch");

                // 対照: 何も起きなければ、同じ文が通る。
                let (result, calls) = c.run_with(&w.control, Event::Nothing, sql);
                result.unwrap_or_else(|e| panic!("{what}: {e:?}"));
                assert_eq!(calls, 1, "{what}");

                let embedded = w.control.embedded.load(Ordering::SeqCst);
                let _ = take_site_log();
                let (result, calls) = c.run_with(&w.control, Event::TimePasses, sql);
                let e = result.expect_err(&what);
                assert_eq!(calls, 1, "{what}");
                // 後ろの確認点ではなく、LLM から戻った直後に止まる。
                assert_eq!(fired_at("query_planner_wait"), [false, true], "{what}");
                assert_eq!(
                    w.control.embedded.load(Ordering::SeqCst),
                    embedded,
                    "{what}: the embedder ran after the limit"
                );
                assert_eq!(e.wire_code(), "54000", "{what}: {e:?}");
                assert_eq!(
                    e.to_string(),
                    transaction_limit_exceeded_error().to_string(),
                    "{what}"
                );
                assert_no_question(&e, &what);
                assert_eq!(c.txn.status(), TransactionStatus::Failed, "{what}");
                assert!(
                    w.core.storage.begin_explicit_write_txn_nowait().is_ok(),
                    "{what}: the writer is still held"
                );
                assert_eq!(count_files(&w.core), 1, "{what}: nothing is left");
            }
        }
    }
}

/// DDL を積んだ Tx（表の定義も Tx の中から読む枝）でも同じ。
#[test]
fn the_limit_stops_the_wait_after_ddl() {
    for kind in [Kind::Watching, Kind::Blocking] {
        for (form, sql) in &STATEMENTS[..3] {
            let what = format!("{kind:?} {form}");
            let w = open("planner-wait-ddl", kind);
            let mut c = Conn::new(&w.core);
            c.ok("BEGIN");
            c.ok("CREATE TABLE extra (id INT PRIMARY KEY)");
            let (result, _) = c.run_with(&w.control, Event::Nothing, sql);
            result.unwrap_or_else(|e| panic!("{what}: {e:?}"));
            let (result, _) = c.run_with(&w.control, Event::TimePasses, sql);
            assert_eq!(result.expect_err(&what).wire_code(), "54000", "{what}");
            assert!(c.txn.write_txn().is_none(), "{what}");
        }
    }
}

/// 占有を持たない Tx は、ほかの書き込みを止めないので、LLM を待つうちに上限を過ぎても文は最後まで動く。
#[test]
fn a_transaction_without_the_writer_keeps_waiting() {
    let w = open("planner-wait-reader", Kind::Blocking);
    let mut c = Conn::new(&w.core);
    c.ok("BEGIN");
    for (form, sql) in STATEMENTS {
        let (result, calls) = c.run_with(&w.control, Event::TimePasses, sql);
        result.unwrap_or_else(|e| panic!("{form}: {e:?}"));
        assert_eq!(calls, 1, "{form}");
    }
}

/// ルーチンの `EXCEPTION` 節は、LLM を待つうちに来た上限を捕まえられない（捕まえると上限を迂回できる）。
#[test]
fn an_exception_handler_cannot_catch_the_limit() {
    for kind in [Kind::Watching, Kind::Blocking] {
        let w = open("planner-wait-handler", kind);
        let mut c = Conn::new(&w.core);
        c.ok("BEGIN");
        c.ok(WRITE);
        let sql = "DO $$ DECLARE p TEXT; BEGIN \
             SELECT path INTO p FROM files USING PLAN('alpha marker4661') LIMIT 1; \
             EXCEPTION WHEN OTHERS THEN p := 'caught'; END $$";
        let (result, _) = c.run_with(&w.control, Event::TimePasses, sql);
        assert_eq!(result.expect_err("limit").wire_code(), "54000", "{kind:?}");
        assert!(c.txn.write_txn().is_none(), "{kind:?}");
    }
}

/// 文の期限と取り消しは、自動コミットでも Tx の中でも `57014`。Tx は `ROLLBACK TO` で復帰でき、前の書き込みが残る。
#[test]
fn the_statement_deadline_and_cancellation_stop_the_wait() {
    for kind in [Kind::Watching, Kind::Blocking] {
        for (event, reason) in [
            (
                Event::StatementTimePasses,
                InterruptReason::StatementTimeout,
            ),
            (Event::Canceled, InterruptReason::UserCancel),
        ] {
            for (form, sql) in STATEMENTS {
                let what = format!("{kind:?} {event:?} {form}");
                let w = open("planner-wait-statement", kind);
                let mut c = Conn::new(&w.core);
                let deadline = || {
                    DeadlineScope::install(StatementDeadline::after(
                        Instant::now(),
                        Duration::from_secs(300),
                    ))
                };
                let stopped = |result: Result<SqlOutcome, SqlSurfaceError>, at: &str| {
                    let e = result.expect_err(at);
                    assert_eq!(e.wire_code(), "57014", "{what} {at}: {e:?}");
                    assert!(
                        matches!(&e, SqlSurfaceError::QueryCanceled { reason: r } if *r == reason),
                        "{what} {at}: {e:?}"
                    );
                    assert_no_question(&e, &what);
                };
                {
                    let _deadline = deadline();
                    stopped(c.run_with(&w.control, event, sql).0, "autocommit");
                }
                for savepoint in ["BEGIN", WRITE, "SAVEPOINT s"] {
                    c.ok(savepoint);
                }
                {
                    let _deadline = deadline();
                    let _ = take_site_log();
                    stopped(c.run_with(&w.control, event, sql).0, "transaction");
                    assert_eq!(fired_at("query_planner_wait"), [false, true], "{what}");
                }
                c.ok("ROLLBACK TO s");
                c.ok("COMMIT");
                assert_eq!(count_files(&w.core), 2, "{what}");
            }
        }
    }
}

/// LLM 自体の失敗は今までどおり `XX000`。失敗する間に上限を過ぎていれば、上限のほうを返す。
#[test]
fn a_planner_failure_is_reported_unless_the_time_ran_out() {
    for kind in [Kind::Watching, Kind::Blocking] {
        for (event, code) in [
            (Event::Fails, "XX000"),
            (Event::TimePassesAndFails, "54000"),
        ] {
            let what = format!("{kind:?} {event:?}");
            let w = open("planner-wait-failure", kind);
            let mut c = Conn::new(&w.core);
            c.ok("BEGIN");
            c.ok(WRITE);
            let (result, _) = c.run_with(&w.control, event, SELECT);
            let e = result.expect_err(&what);
            assert_eq!(e.wire_code(), code, "{what}: {e:?}");
            assert_no_question(&e, &what);
            assert!(c.txn.write_txn().is_none(), "{what}");
        }
    }
}

/// 上限を過ぎてから LLM へ届いた文は、LLM を呼ばない。
#[test]
fn the_planner_is_not_called_after_the_limit() {
    let w = open("planner-wait-late", Kind::Blocking);
    let mut c = Conn::new(&w.core);
    c.ok("BEGIN");
    c.ok(WRITE);
    let _late = advance_clock(JUMP);
    let (result, calls) = c.run_with(&w.control, Event::Nothing, SELECT);
    assert_eq!(result.expect_err("late").wire_code(), "54000");
    assert_eq!(calls, 0);
}

/// 展開の後の埋め込みが待つうちに上限を過ぎた場合も、戻った直後に止まる。
#[test]
fn the_limit_is_checked_after_the_embedder_returns() {
    let w = open("planner-wait-embedder", Kind::Blocking);
    let mut c = Conn::new(&w.core);
    c.ok("BEGIN");
    c.ok(WRITE);
    w.control.embedder_is_slow.store(true, Ordering::SeqCst);
    let _ = take_site_log();
    let (result, calls) = c.run_with(&w.control, Event::Nothing, SELECT);
    assert_eq!(result.expect_err("slow embedder").wire_code(), "54000");
    assert_eq!(fired_at("query_embedder_wait"), [true]);
    assert_eq!(calls, 1);
    assert!(c.txn.write_txn().is_none());
}
