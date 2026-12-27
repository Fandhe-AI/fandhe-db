//! アドバイザリロックの待ち（Issue #4531）。時間に依存するため束ねない。
//! 設計は `docs/design/advisory-lock.md`。

#[path = "../src/test_util/temp_db.rs"]
mod temp_db;

use std::time::{Duration, Instant};

use engine::core::EngineCore;
use engine::interrupt::{DeadlineScope, InterruptReason, InterruptScope, StatementDeadline};
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::mode::SessionState;
use engine::sql::transaction::{SessionTransaction, TransactionLimits};
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};
use temp_db::{unique_db_path, CleanupGuard};

fn new_core(label: &str, limits: Option<TransactionLimits>) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(label);
    let storage = Storage::open(&path).expect("open storage");
    let mut core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    if let Some(limits) = limits {
        core = core.with_transaction_limits(limits);
    }
    (core, CleanupGuard(path))
}

struct Conn<'e> {
    core: &'e EngineCore,
    ctx: PolicyContext,
    session: SessionState,
    txn: SessionTransaction<'e>,
}

impl<'e> Conn<'e> {
    fn new(core: &'e EngineCore, tenant: &str) -> Self {
        let mut session = SessionState::default();
        session.allow_ddl();
        session.bind_resolution_tenant(tenant);
        Conn {
            core,
            ctx: PolicyContext::with_visibilities(
                tenant,
                [Visibility::Public, Visibility::Private],
            )
            .expect("valid tenant"),
            session,
            txn: core.new_session_transaction(),
        }
    }

    /// 成功なら `Ok`、失敗なら SQLSTATE。
    fn run(&mut self, sql: &str) -> Result<(), &'static str> {
        self.core
            .execute_sql_in_txn(&self.ctx, &mut self.session, &mut self.txn, sql)
            .map(|_| ())
            .map_err(|e| e.wire_code())
    }

    fn ok(&mut self, sql: &str) {
        self.run(sql)
            .unwrap_or_else(|e| panic!("{sql:?} should succeed: {e}"));
    }

    fn row_count(&mut self, sql: &str) -> usize {
        match self
            .core
            .execute_sql_in_txn(&self.ctx, &mut self.session, &mut self.txn, sql)
        {
            Ok(SqlOutcome::Query(r)) => r.rows.len(),
            other => panic!("expected rows for {sql:?}, got {other:?}"),
        }
    }
}

fn wait_for_waiters(core: &EngineCore, tenant: &str, n: usize) {
    let started = Instant::now();
    while core.advisory_lock_waiters(tenant) != n {
        assert!(started.elapsed() < Duration::from_secs(20), "timed out");
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn same_tenant_waits_and_other_tenants_do_not() {
    let (core, _g) = new_core("sql4531-wait", None);
    let mut holder = Conn::new(&core, "alice");
    holder.ok("SELECT pg_advisory_lock(1)");
    Conn::new(&core, "bob").ok("SELECT pg_advisory_lock(1)");
    assert_eq!(core.advisory_lock_waiters("bob"), 0);
    std::thread::scope(|scope| {
        let waiter = scope.spawn(|| {
            let mut w = Conn::new(&core, "alice");
            w.run("SELECT pg_advisory_lock(1)")
        });
        wait_for_waiters(&core, "alice", 1);
        holder.ok("SELECT pg_advisory_unlock(1)");
        assert_eq!(waiter.join().unwrap(), Ok(()));
    });
}

#[test]
fn statement_timeout_and_cancel_leave_the_queue() {
    let (core, _g) = new_core("sql4531-timeout", None);
    let mut holder = Conn::new(&core, "alice");
    holder.ok("SELECT pg_advisory_lock(1)");
    let mut w = Conn::new(&core, "alice");
    {
        let _deadline = DeadlineScope::install(StatementDeadline::after(
            Instant::now(),
            Duration::from_millis(200),
        ));
        assert_eq!(w.run("SELECT pg_advisory_lock(1)"), Err("57014"));
    }
    {
        let _cancel = InterruptScope::install(Box::new(|| Some(InterruptReason::UserCancel)));
        assert_eq!(w.run("SELECT pg_advisory_lock(1)"), Err("57014"));
    }
    assert_eq!(core.advisory_lock_waiters("alice"), 0);
    holder.ok("SELECT pg_advisory_unlock(1)");
    w.ok("SELECT pg_advisory_lock(1)");
}

#[test]
fn a_cycle_is_reported_as_deadlock() {
    let (core, _g) = new_core("sql4531-deadlock", None);
    let mut a = Conn::new(&core, "alice");
    let mut b = Conn::new(&core, "alice");
    a.ok("SELECT pg_advisory_lock(1)");
    b.ok("SELECT pg_advisory_lock(2)");
    std::thread::scope(|scope| {
        let first = scope.spawn(|| {
            let result = a.run("SELECT pg_advisory_lock(2)");
            (result, a)
        });
        wait_for_waiters(&core, "alice", 1);
        assert_eq!(b.run("SELECT pg_advisory_lock(1)"), Err("40P01"));
        b.ok("SELECT pg_advisory_unlock(2)");
        let (result, _a) = first.join().unwrap();
        assert_eq!(result, Ok(()));
    });
}

/// 単一 writer を持ったまま待つと全テナントの書き込みが止まるため、待たない。
///
/// intentional: docs/design/advisory-lock.md
#[test]
fn a_transaction_holding_the_writer_does_not_wait() {
    let (core, _g) = new_core("sql4531-writer", None);
    let mut holder = Conn::new(&core, "alice");
    holder.ok("SELECT pg_advisory_lock(1)");
    let mut w = Conn::new(&core, "alice");
    w.ok("CREATE TABLE t (id INTEGER)");
    w.ok("BEGIN");
    w.ok("CREATE TABLE u (id INTEGER)");
    assert_eq!(w.run("SELECT pg_advisory_lock(1)"), Err("55P03"));
    assert_eq!(core.advisory_lock_waiters("alice"), 0);
    w.ok("ROLLBACK");
    // 競合しなければ writer を持っていても取れる。
    w.ok("BEGIN");
    w.ok("CREATE TABLE u (id INTEGER)");
    w.ok("SELECT pg_advisory_lock(2)");
    w.ok("COMMIT");
}

#[test]
fn a_wait_inside_a_transaction_ends_with_its_time_limit() {
    let limits = TransactionLimits {
        max_duration: Duration::from_secs(1),
        ..TransactionLimits::default()
    };
    let (core, _g) = new_core("sql4531-txn-limit", Some(limits));
    let mut holder = Conn::new(&core, "alice");
    holder.ok("SELECT pg_advisory_lock(1)");
    let mut w = Conn::new(&core, "alice");
    w.ok("BEGIN");
    assert_eq!(w.run("SELECT pg_advisory_lock(1)"), Err("55P03"));
    assert_eq!(core.advisory_lock_waiters("alice"), 0);
}

/// ロックを待った Tx は、待っている間に保持者が commit した行を読んで更新できる。
#[test]
fn a_waiter_reads_what_the_holder_committed() {
    let (core, _g) = new_core("sql4531-wait-fresh", None);
    let mut holder = Conn::new(&core, "alice");
    holder.ok("CREATE TABLE t (id BIGINT PRIMARY KEY, v BIGINT)");
    holder.ok("SELECT pg_advisory_lock(1)");
    std::thread::scope(|scope| {
        let waiter = scope.spawn(|| {
            let mut w = Conn::new(&core, "alice");
            w.ok("BEGIN");
            w.ok("SELECT pg_advisory_lock(1)");
            let seen = w.row_count("SELECT v FROM t");
            w.ok("INSERT INTO t (id, v) VALUES (2, 2)");
            w.ok("COMMIT");
            seen
        });
        wait_for_waiters(&core, "alice", 1);
        holder.ok("INSERT INTO t (id, v) VALUES (1, 1)");
        holder.ok("SELECT pg_advisory_unlock(1)");
        assert_eq!(waiter.join().unwrap(), 1);
    });
}

/// `REPEATABLE READ` 以上は、待っている間に保持者が commit した行を読まない（PostgreSQL 17 と同じ）。
/// 同じ表への書き込みは `40001`（本実装の衝突判定は表単位）。
#[test]
fn a_repeatable_read_waiter_keeps_its_snapshot() {
    for (i, level) in ["REPEATABLE READ", "SERIALIZABLE"].iter().enumerate() {
        let (core, _g) = new_core(&format!("sql4531-wait-rr-{i}"), None);
        let mut holder = Conn::new(&core, "alice");
        holder.ok("CREATE TABLE t (id BIGINT PRIMARY KEY, v BIGINT)");
        holder.ok("SELECT pg_advisory_lock(1)");
        std::thread::scope(|scope| {
            let waiter = scope.spawn(|| {
                let mut w = Conn::new(&core, "alice");
                w.ok(&format!("BEGIN ISOLATION LEVEL {level}"));
                w.ok("SELECT pg_advisory_lock(1)");
                let seen = w.row_count("SELECT v FROM t");
                (seen, w.run("INSERT INTO t (id, v) VALUES (2, 2)"))
            });
            wait_for_waiters(&core, "alice", 1);
            holder.ok("INSERT INTO t (id, v) VALUES (1, 1)");
            holder.ok("SELECT pg_advisory_unlock(1)");
            assert_eq!(waiter.join().unwrap(), (0, Err("40001")), "{level}");
        });
    }
}
