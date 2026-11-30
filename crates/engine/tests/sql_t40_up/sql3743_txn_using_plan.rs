//! DDL を積んだ明示トランザクションでの `SELECT ... USING PLAN` の結合テスト（SQL-80 のポインタ、Issue #3743。
//! 設計記録: `docs/design/explicit-transaction.md` の V5・「#3743 の実装記録」）。
//!
//! 同じ Tx の `CREATE TABLE`・`ALTER TABLE ... ADD COLUMN` の後に、表スキーマ・世代の照合・辞書・行の読みを共有
//! write txn から行い、同じ DDL を先に確定させた世界（DDL を積んでいない Tx）と結果・SQLSTATE・文言が一致することを
//! 固定する。テナント越境・ROLLBACK 後のキャッシュ残骸・プラン失敗時の `Failed` 遷移・残す拒否も確かめる。

use std::sync::{Arc, Mutex};

use engine::core::EngineCore;
use engine::embedding::HashingEmbedder;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::query_planner::{LlmClient, PlanError};
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::mode::SessionState;
use engine::sql::transaction::{SessionTransaction, TransactionStatus};
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::temp_db;
use temp_db::{unique_db_path, CleanupGuard};

const DIM: u32 = 8;
const EXPANSION: &str = r#"{"search_terms": ["alpha"], "path_hint": null, "kind_hint": null}"#;
const CREATE: &str =
    "CREATE TABLE files (path TEXT NOT NULL, body TEXT NOT NULL, embedding VECTOR(8))";
const ADD_COL: &str = "ALTER TABLE files ADD COLUMN tag TEXT";
const SELECT: &str = "SELECT path FROM files USING PLAN('find alpha') LIMIT 10";

/// LLM へ渡されたプロンプトを記録し、`fail` のときは不正な応答（拒否される）を返すスタブ。
struct Llm {
    prompts: Arc<Mutex<Vec<String>>>,
    fail: bool,
}

impl LlmClient for Llm {
    fn complete(&self, prompt: &str) -> Result<String, PlanError> {
        self.prompts.lock().expect("lock").push(prompt.to_string());
        if self.fail {
            Ok("not json".to_string())
        } else {
            Ok(EXPANSION.to_string())
        }
    }
}

struct World {
    core: EngineCore,
    prompts: Arc<Mutex<Vec<String>>>,
    _guard: CleanupGuard,
}

fn world(label: &str, fail: bool) -> World {
    let path = unique_db_path(label);
    let storage = Storage::open(&path).expect("open storage");
    let prompts = Arc::new(Mutex::new(Vec::new()));
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider))
        .with_query_planner(Box::new(Llm {
            prompts: prompts.clone(),
            fail,
        }))
        .with_embedder(Box::new(HashingEmbedder::new(DIM).expect("dim")));
    World {
        core,
        prompts,
        _guard: CleanupGuard(path),
    }
}

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn ddl_session() -> SessionState {
    let mut s = SessionState::default();
    s.allow_ddl();
    s
}

fn insert(path: &str, op: &str) -> String {
    format!(
        "INSERT INTO files (path, body) VALUES ('{path}', 'alpha body') USING OPERATION_ID '{op}'"
    )
}

/// 観測値。`Ok(行の昇順)` か `Err((wire_code, 文言))`。
type Obs = Result<Vec<String>, (&'static str, String)>;

fn obs(r: Result<SqlOutcome, SqlSurfaceError>) -> Obs {
    match r {
        Ok(SqlOutcome::Query(q)) => {
            let mut v: Vec<String> = q
                .rows
                .iter()
                .map(|row| format!("{:?}", row.cells))
                .collect();
            v.sort();
            Ok(v)
        }
        Ok(other) => panic!("expected Query, got {other:?}"),
        Err(e) => Err((e.wire_code(), e.to_string())),
    }
}

fn run<'a>(
    core: &'a EngineCore,
    tenant: &str,
    s: &mut SessionState,
    t: &mut SessionTransaction<'a>,
    sql: &str,
) -> Result<SqlOutcome, SqlSurfaceError> {
    core.execute_sql_in_txn(&ctx(tenant), s, t, sql)
}

fn ok<'a>(
    core: &'a EngineCore,
    tenant: &str,
    s: &mut SessionState,
    t: &mut SessionTransaction<'a>,
    sql: &str,
) {
    run(core, tenant, s, t, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
}

/// 世界 A: DDL を同じ Tx に積んで未コミットの行を入れ、`sqls` を順に実行する。
fn in_ddl_tx(w: &World, tenant: &str, sqls: &[&str]) -> Vec<Obs> {
    let mut s = ddl_session();
    let mut t = w.core.new_session_transaction();
    ok(&w.core, tenant, &mut s, &mut t, "BEGIN");
    ok(&w.core, tenant, &mut s, &mut t, CREATE);
    ok(&w.core, tenant, &mut s, &mut t, ADD_COL);
    ok(&w.core, tenant, &mut s, &mut t, &insert("a.md", "op-a"));
    let out = sqls
        .iter()
        .map(|q| obs(run(&w.core, tenant, &mut s, &mut t, q)))
        .collect();
    let _ = run(&w.core, tenant, &mut s, &mut t, "ROLLBACK");
    out
}

/// 世界 B: 同じ DDL を autocommit で確定させた後の、DDL なしの Tx。
fn in_oracle_tx(w: &World, tenant: &str, sqls: &[&str]) -> Vec<Obs> {
    let mut s = ddl_session();
    for ddl in [CREATE, ADD_COL] {
        w.core
            .execute_sql_in_session(&ctx(tenant), &mut s, ddl)
            .expect("ddl");
    }
    let mut t = w.core.new_session_transaction();
    ok(&w.core, tenant, &mut s, &mut t, "BEGIN");
    ok(&w.core, tenant, &mut s, &mut t, &insert("a.md", "op-a"));
    let out = sqls
        .iter()
        .map(|q| obs(run(&w.core, tenant, &mut s, &mut t, q)))
        .collect();
    let _ = run(&w.core, tenant, &mut s, &mut t, "ROLLBACK");
    out
}

// `EXPLAIN ANALYZE ... USING PLAN` の拒否は意図した仕様（オラクルと一致）。
// intentional: docs/design/explain-search-engine-exposure.md
#[test]
fn using_plan_select_after_ddl_matches_the_committed_ddl_oracle() {
    let queries = [
        SELECT,
        "SELECT path, tag FROM files USING PLAN('find alpha') LIMIT 10",
        "SELECT path FROM files WHERE tag IS NULL USING PLAN('find alpha') LIMIT 1",
        "EXPLAIN ANALYZE SELECT path FROM files USING PLAN('find alpha') LIMIT 10",
        "SELECT path FROM nope USING PLAN('find alpha') LIMIT 10",
    ];
    let a = in_ddl_tx(&world("sql3743-a", false), "alice", &queries);
    let b = in_oracle_tx(&world("sql3743-b", false), "alice", &queries);
    assert_eq!(a, b);
    // 絶対値: 未コミットの行が 1 件見える。
    assert_eq!(a[0].as_ref().map(Vec::len), Ok(1));
    assert_eq!(a[1].as_ref().map(Vec::len), Ok(1));
    assert_eq!(a[3].as_ref().err().map(|e| e.0), Some("0A000"));
    // 直前の拒否で Tx は Failed のため、続く文は 25P02（オラクルと一致）。
    assert_eq!(a[4].as_ref().err().map(|e| e.0), Some("25P02"));
}

#[test]
fn plan_failure_after_ddl_fails_the_tx_and_leaves_nothing() {
    let w = world("sql3743-fail", true);
    let mut s = ddl_session();
    let mut t = w.core.new_session_transaction();
    ok(&w.core, "alice", &mut s, &mut t, "BEGIN");
    ok(&w.core, "alice", &mut s, &mut t, CREATE);
    ok(&w.core, "alice", &mut s, &mut t, &insert("a.md", "op-a"));
    assert!(run(&w.core, "alice", &mut s, &mut t, SELECT).is_err());
    assert_eq!(t.status(), TransactionStatus::Failed);
    ok(&w.core, "alice", &mut s, &mut t, "ROLLBACK");
    // ROLLBACK 後は表も行も残らない。
    let r = w.core.execute_sql_in_session(
        &ctx("alice"),
        &mut SessionState::default(),
        "SELECT path FROM files",
    );
    assert_eq!(r.expect_err("table gone").wire_code(), "42P01");
}

#[test]
fn uncommitted_state_is_invisible_to_other_tenants_and_sessions_and_prompts() {
    let w = world("sql3743-tenant", false);
    let mut s = ddl_session();
    let mut t = w.core.new_session_transaction();
    ok(&w.core, "alice", &mut s, &mut t, "BEGIN");
    ok(&w.core, "alice", &mut s, &mut t, CREATE);
    ok(
        &w.core,
        "alice",
        &mut s,
        &mut t,
        &insert("alice-secret.md", "op-s"),
    );
    assert_eq!(
        obs(run(&w.core, "alice", &mut s, &mut t, SELECT)).map(|v| v.len()),
        Ok(1)
    );
    // 別セッション（同一テナント・別テナント）からは表自体が見えない。
    for tenant in ["alice", "bob"] {
        let r = w
            .core
            .execute_sql_in_session(&ctx(tenant), &mut SessionState::default(), SELECT);
        assert_eq!(r.expect_err("invisible").wire_code(), "42P01", "{tenant}");
    }
    ok(&w.core, "alice", &mut s, &mut t, "ROLLBACK");
    // ROLLBACK 後に bob が同じ表を作っても alice の語彙・行は結果にもプロンプトにも出ない。
    let seen = w.prompts.lock().expect("lock").len();
    let mut bs = ddl_session();
    for sql in [CREATE.to_string(), insert("bob.md", "op-b")] {
        w.core
            .execute_sql_in_session(&ctx("bob"), &mut bs, &sql)
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    }
    let rows = obs(w.core.execute_sql_in_session(&ctx("bob"), &mut bs, SELECT)).expect("bob");
    assert!(rows.iter().all(|r| !r.contains("alice-secret")), "{rows:?}");
    assert!(w
        .prompts
        .lock()
        .expect("lock")
        .iter()
        .skip(seen)
        .all(|p| !p.contains("alice-secret")));
}

// tracked: #3695
#[test]
fn inner_using_plan_of_insert_select_stays_rejected_after_ddl() {
    let w = world("sql3743-inner", false);
    let mut s = ddl_session();
    let mut t = w.core.new_session_transaction();
    ok(&w.core, "alice", &mut s, &mut t, "BEGIN");
    ok(&w.core, "alice", &mut s, &mut t, CREATE);
    ok(&w.core, "alice", &mut s, &mut t, ADD_COL);
    let e = run(
        &w.core,
        "alice",
        &mut s,
        &mut t,
        "INSERT INTO files (path, body) SELECT path, body FROM files USING PLAN('x')",
    )
    .expect_err("inner USING PLAN");
    assert_eq!(e.wire_code(), "0A000");
    assert_eq!(t.status(), TransactionStatus::Failed);
}
