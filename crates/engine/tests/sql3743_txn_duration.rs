//! DDL を積んだ Tx の `SELECT ... USING PLAN` に Tx の持続時間の上限（`TransactionLimits::max_duration`）が効くこと
//! （SQL-80・SQL-46 のポインタ、Issue #3743。設計記録: `docs/design/explicit-transaction.md` の「#3743 の実装記録」）。
//!
//! 実時間（sleep）に依存するため、束ねている `sql_t40_up` には入れず単独のバイナリに置く（`.claude/rules/coding-rust.md`）。
//! 上限を越えた `USING PLAN` は LLM を呼ぶ前に `54000` で拒否され、同じ DDL を先に確定させた世界の Tx と SQLSTATE・文言が一致し、
//! Tx は `Failed` になる。上限の内側では DDL 済みの Tx でも受理される。

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use engine::core::EngineCore;
use engine::embedding::HashingEmbedder;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::query_planner::{LlmClient, PlanError};
use engine::sql::mode::SessionState;
use engine::sql::transaction::{TransactionLimits, TransactionStatus};
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

#[path = "../src/test_util/temp_db.rs"]
mod temp_db;
use temp_db::{unique_db_path, CleanupGuard};

const CREATE: &str =
    "CREATE TABLE files (path TEXT NOT NULL, body TEXT NOT NULL, embedding VECTOR(8))";
const INSERT: &str =
    "INSERT INTO files (path, body) VALUES ('a.md', 'alpha') USING OPERATION_ID 'o1'";
const SELECT: &str = "SELECT path FROM files USING PLAN('find alpha') LIMIT 10";

struct Counting(Arc<AtomicUsize>);

impl LlmClient for Counting {
    fn complete(&self, _prompt: &str) -> Result<String, PlanError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(r#"{"search_terms": ["alpha"], "path_hint": null, "kind_hint": null}"#.to_string())
    }
}

fn ctx() -> PolicyContext {
    PolicyContext::with_visibilities("alice", [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn go<'a>(
    core: &'a EngineCore,
    s: &mut SessionState,
    t: &mut engine::sql::transaction::SessionTransaction<'a>,
    sql: &str,
) -> Result<SqlOutcome, engine::sql::allowlist::SqlSurfaceError> {
    core.execute_sql_in_txn(&ctx(), s, t, sql)
}

fn session() -> SessionState {
    let mut s = SessionState::default();
    s.allow_ddl();
    assert!(s.bind_resolution_tenant("alice"));
    s
}

/// 返り値は `(上限の内側の SELECT の結果, 上限を越えた SELECT の結果, Tx の状態, LLM の呼び出し回数)`。
fn run_world(label: &str, ddl_in_tx: bool) -> (String, String, TransactionStatus, usize) {
    let path = unique_db_path(label);
    let _guard = CleanupGuard(path.clone());
    let calls = Arc::new(AtomicUsize::new(0));
    let core = EngineCore::from_storage(
        Storage::open(&path).expect("open"),
        Box::new(CpuScalarProvider),
    )
    .with_transaction_limits(TransactionLimits {
        max_duration: Duration::from_millis(300),
        max_statements: 1_000,
    })
    .with_query_planner(Box::new(Counting(calls.clone())))
    .with_embedder(Box::new(HashingEmbedder::new(8).expect("dim")));
    let mut s = session();
    if !ddl_in_tx {
        core.execute_sql_in_session(&ctx(), &mut s, CREATE)
            .expect("create");
    }
    let mut t = core.new_session_transaction();
    go(&core, &mut s, &mut t, "BEGIN").expect("begin");
    if ddl_in_tx {
        go(&core, &mut s, &mut t, CREATE).expect("create in tx");
    }
    go(&core, &mut s, &mut t, INSERT).expect("insert");
    let inside = match go(&core, &mut s, &mut t, SELECT).expect("within the limit") {
        SqlOutcome::Query(q) => format!("rows={}", q.rows.len()),
        other => panic!("{other:?}"),
    };
    std::thread::sleep(Duration::from_millis(600));
    let over = go(&core, &mut s, &mut t, SELECT).expect_err("over the duration limit");
    let status = t.status();
    let _ = go(&core, &mut s, &mut t, "ROLLBACK");
    (
        inside,
        format!("{}: {over}", over.wire_code()),
        status,
        calls.load(Ordering::SeqCst),
    )
}

#[test]
fn duration_limit_applies_before_the_planner_is_called_in_a_ddl_tx() {
    let a = run_world("sql3743-dur-a", true);
    let b = run_world("sql3743-dur-b", false);
    assert_eq!(a, b);
    assert_eq!(
        a,
        (
            "rows=1".to_string(),
            "54000: payload too large: transaction exceeded duration or statement limit"
                .to_string(),
            TransactionStatus::Failed,
            // 上限の内側の 1 回だけ LLM を呼ぶ（越えた後は呼ばない）。
            1
        )
    );
}
