//! 持ち越したカーソルの応答の優先順位（D2 の行 2・4・5。設計記録: `docs/design/sql-cursor-with-hold.md`
//! 「実装記録（#4410）」）の簡易クエリの経路。実時間に依存する行 1 は `sql4410_cursor_precedence_expiry.rs`。

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::mode::SessionState;
use engine::sql::transaction::{SessionTransaction, TransactionLimits};
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};
use std::time::Duration;

use crate::temp_db;
use temp_db::{unique_db_path, CleanupGuard};

fn ctx() -> PolicyContext {
    PolicyContext::with_visibilities("alice", [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn public_only() -> PolicyContext {
    PolicyContext::with_visibilities("alice", [Visibility::Public]).expect("valid tenant")
}

struct Conn<'e> {
    engine: &'e EngineCore,
    session: SessionState,
    txn: SessionTransaction<'e>,
}

impl<'e> Conn<'e> {
    fn new(engine: &'e EngineCore) -> Self {
        let mut session = SessionState::default();
        session.allow_ddl();
        assert!(session.bind_resolution_tenant("alice"));
        Self {
            engine,
            session,
            txn: engine.new_session_transaction(),
        }
    }

    fn run_as(&mut self, c: &PolicyContext, sql: &str) -> Result<SqlOutcome, SqlSurfaceError> {
        self.engine
            .execute_sql_in_txn(c, &mut self.session, &mut self.txn, sql)
    }

    fn ok(&mut self, sql: &str) {
        self.run_as(&ctx(), sql)
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
    }

    /// 失敗の `wire_code` を返す。文言にカーソル名・件数が無いことも確かめる。
    fn code_as(&mut self, c: &PolicyContext, sql: &str) -> String {
        let e = self.run_as(c, sql).expect_err(sql);
        let text = e.to_string();
        assert!(!text.contains("hc_prec") && !text.contains("100"), "{text}");
        e.wire_code().to_string()
    }

    fn code(&mut self, sql: &str) -> String {
        self.code_as(&ctx(), sql)
    }

    fn first_n(&mut self, sql: &str) -> i64 {
        match self
            .run_as(&ctx(), sql)
            .unwrap_or_else(|e| panic!("{sql}: {e}"))
        {
            SqlOutcome::Fetch(r) => match r.rows.first().and_then(|row| row.cells.first()) {
                Some(engine::sql::exec::Cell::SignedInteger(n)) => *n,
                other => panic!("{other:?}"),
            },
            other => panic!("{other:?}"),
        }
    }
}

fn declare_held(c: &mut Conn<'_>) {
    c.ok("DECLARE hc_prec SCROLL CURSOR WITH HOLD FOR SELECT n FROM tb ORDER BY n LIMIT 100");
}

fn new_core(max_statements: u32) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path("sql-cursor-precedence");
    let core = EngineCore::from_storage(
        Storage::open(&path).expect("open storage"),
        Box::new(CpuScalarProvider),
    )
    .with_transaction_limits(TransactionLimits {
        max_duration: Duration::from_secs(600),
        max_statements,
    });
    let mut c = Conn::new(&core);
    c.ok("CREATE TABLE tb (n INTEGER)");
    for i in 1..=3 {
        c.ok(&format!(
            "INSERT INTO tb (n) VALUES ({i}) USING OPERATION_ID 'seed-{i}'"
        ));
    }
    (core, CleanupGuard(path))
}

/// 行 2: 失敗済みの Tx の FETCH・MOVE・CLOSE は `25P02`。位置は動かず、個体は残る。
#[test]
fn row2_failed_tx_rejects_fetch_move_close_and_keeps_the_cursor() {
    let (core, _g) = new_core(1_000);
    let mut c = Conn::new(&core);
    declare_held(&mut c);
    assert_eq!(c.first_n("FETCH 1 FROM hc_prec"), 1);
    c.ok("BEGIN");
    assert_eq!(c.code("SELECT * FROM missing_relation"), "42P01");
    for sql in [
        "FETCH 1 FROM hc_prec",
        "MOVE 1 FROM hc_prec",
        "CLOSE hc_prec",
    ] {
        assert_eq!(c.code(sql), "25P02", "{sql}");
    }
    c.ok("ROLLBACK");
    assert_eq!(c.first_n("FETCH 1 FROM hc_prec"), 2);
}

/// 行 3 > 行 4: 失敗済みの Tx の不正な FETCH は構文でなく `25P02`。
#[test]
fn row2_beats_row3_for_a_malformed_fetch() {
    let (core, _g) = new_core(1_000);
    let mut c = Conn::new(&core);
    declare_held(&mut c);
    c.ok("BEGIN");
    assert_eq!(c.code("SELECT * FROM missing_relation"), "42P01");
    assert_eq!(c.code("FETCH FORWARD FROM"), "25P02");
}

/// 行 4: 文数の上限は個体の照合より先。復帰できず、持ち越した個体は残る。
#[test]
fn row4_statement_limit_beats_row5_and_keeps_the_held_cursor() {
    let (core, _g) = new_core(1);
    let mut c = Conn::new(&core);
    declare_held(&mut c);
    c.ok("BEGIN");
    c.ok("SELECT n FROM tb LIMIT 1");
    // 上限超過の文は、名前の不在・`PolicyContext` の不一致より先に `54000`。
    assert_eq!(c.code("FETCH 1 FROM no_such_cursor"), "54000");
    assert_eq!(c.code("ROLLBACK TO s1"), "25P02");
    c.ok("ROLLBACK");
    assert_eq!(c.first_n("FETCH 1 FROM hc_prec"), 1);
}

/// 行 5: `PolicyContext` の不一致は `34000`。個体は閉じず、元の `ctx` で同じ位置から読める。
#[test]
fn row5_policy_context_mismatch_is_34000_and_keeps_the_cursor() {
    let (core, _g) = new_core(1_000);
    let mut c = Conn::new(&core);
    declare_held(&mut c);
    assert_eq!(c.first_n("FETCH 1 FROM hc_prec"), 1);
    let other = public_only();
    for sql in [
        "FETCH 1 FROM hc_prec",
        "MOVE 1 FROM hc_prec",
        "CLOSE hc_prec",
    ] {
        assert_eq!(c.code_as(&other, sql), "34000", "{sql}");
    }
    assert_eq!(c.first_n("FETCH 1 FROM hc_prec"), 2);
}
