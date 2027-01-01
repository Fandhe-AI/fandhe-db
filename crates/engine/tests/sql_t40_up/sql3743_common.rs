//! `sql3743_*` の追加テスト（Issue #3743。SQL-80 のポインタ。設計記録: `docs/design/explicit-transaction.md` の
//! 「#3743 の実装記録」）が共有する部品。スタブ LLM（プロンプトの記録・応答の切り替え）・世界の組み立て・観測値の簡約表示・
//! 入口（簡易クエリ・拡張クエリの Execute・暗黙 Tx）の呼び出しを持つ。
//!
//! 基準（オラクル）は「同じ DDL を autocommit で先に確定させた世界の、DDL を積んでいない Tx」。各観測は 1 本の Tx
//! （`BEGIN` から `ROLLBACK`／`COMMIT`）の中で 1 文だけを流し、直前の拒否で `Failed` になった Tx の `25P02` を比べて
//! しまう誤りを構造的に避ける。

use std::sync::{Arc, Mutex};

use engine::core::{EngineCore, PreparedSql};
use engine::embedding::HashingEmbedder;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::query_planner::{LlmClient, PlanError};
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::mode::SessionState;
use engine::sql::transaction::{SessionTransaction, TransactionLimits};
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::sql3737_common::rows_text;
use crate::temp_db::{unique_db_path, CleanupGuard};

pub(crate) const DIM: u32 = 8;
pub(crate) const EXPANSION: &str =
    r#"{"search_terms": ["alpha"], "path_hint": null, "kind_hint": null}"#;
pub(crate) const CREATE: &str =
    "CREATE TABLE files (path TEXT NOT NULL, body TEXT NOT NULL, embedding VECTOR(8))";
pub(crate) const ADD_COL: &str = "ALTER TABLE files ADD COLUMN tag TEXT";
pub(crate) const SELECT: &str = "SELECT path FROM files USING PLAN('find alpha') LIMIT 10";

/// スタブ LLM の応答の切り替え。
#[derive(Clone, Debug)]
pub(crate) enum Behavior {
    /// 検索語 `alpha` の展開を返す。
    Expand,
    /// JSON でない応答（プランの拒否になる）。
    NotJson,
    /// LLM の呼び出し自体の失敗。
    Fail(PlanError),
}

struct Llm {
    prompts: Arc<Mutex<Vec<String>>>,
    behavior: Arc<Mutex<Behavior>>,
}

impl LlmClient for Llm {
    fn complete(&self, prompt: &str) -> Result<String, PlanError> {
        self.prompts.lock().expect("lock").push(prompt.to_string());
        match self.behavior.lock().expect("lock").clone() {
            Behavior::Expand => Ok(EXPANSION.to_string()),
            Behavior::NotJson => Ok("not json".to_string()),
            Behavior::Fail(e) => Err(e),
        }
    }
}

/// 1 つの DB。`prompts` は LLM へ渡されたプロンプトの記録（辞書の語彙が入るため、他テナントの語彙が
/// 入っていないことの観測に使う）。
pub(crate) struct World {
    pub(crate) core: EngineCore,
    pub(crate) prompts: Arc<Mutex<Vec<String>>>,
    pub(crate) behavior: Arc<Mutex<Behavior>>,
    _guard: CleanupGuard,
}

pub(crate) fn world(label: &str) -> World {
    world_with_limits(label, TransactionLimits::default())
}

pub(crate) fn world_with_limits(label: &str, limits: TransactionLimits) -> World {
    let w = build_world(label, limits);
    // [`owner`] が束縛するロール（ID 1）。束縛ロールは実在しないと文が拒否される。
    let mut unbound = SessionState::default();
    unbound.allow_ddl();
    w.core
        .execute_sql_in_session(&ctx("alice"), &mut unbound, "CREATE ROLE owner_r")
        .expect("owner role");
    w
}

/// [`world`] と違い束縛先のロールを作らない。`ra`（ID 1）から順にロールを自分で作る試験が使う。
pub(crate) fn world_without_roles(label: &str) -> World {
    build_world(label, TransactionLimits::default())
}

fn build_world(label: &str, limits: TransactionLimits) -> World {
    let path = unique_db_path(label);
    let storage = Storage::open(&path).expect("open storage");
    let prompts = Arc::new(Mutex::new(Vec::new()));
    let behavior = Arc::new(Mutex::new(Behavior::Expand));
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider))
        .with_transaction_limits(limits)
        .with_query_planner(Box::new(Llm {
            prompts: prompts.clone(),
            behavior: behavior.clone(),
        }))
        .with_embedder(Box::new(HashingEmbedder::new(DIM).expect("dim")));
    World {
        core,
        prompts,
        behavior,
        _guard: CleanupGuard(path),
    }
}

impl World {
    pub(crate) fn set_behavior(&self, b: Behavior) {
        *self.behavior.lock().expect("lock") = b;
    }

    /// これまでに LLM へ渡したプロンプトの数。
    pub(crate) fn prompt_count(&self) -> usize {
        self.prompts.lock().expect("lock").len()
    }

    /// `from` 番目以降のプロンプト。
    pub(crate) fn prompts_since(&self, from: usize) -> Vec<String> {
        self.prompts
            .lock()
            .expect("lock")
            .iter()
            .skip(from)
            .cloned()
            .collect()
    }
}

pub(crate) fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

/// 運用者権限（DDL 可）で解決テナントを束縛したセッション（wire-server の接続と同じ）。
pub(crate) fn operator(tenant: &str) -> SessionState {
    let mut s = SessionState::default();
    s.allow_ddl();
    assert!(s.bind_resolution_tenant(tenant));
    s
}

/// 運用者権限つきの束縛ロール（所有者。ID 1）。DDL を積む主体。
pub(crate) fn owner(tenant: &str) -> SessionState {
    let mut s = SessionState::default();
    assert!(s.bind_resolution_tenant(tenant));
    s.bind_role_ids(1, 1);
    s.allow_ddl();
    s
}

pub(crate) fn auto(w: &World, tenant: &str, s: &mut SessionState, sql: &str) {
    w.core
        .execute_sql_in_session(&ctx(tenant), s, sql)
        .unwrap_or_else(|e| panic!("{tenant}: {sql}: {e:?}"));
}

pub(crate) fn run<'a>(
    core: &'a EngineCore,
    tenant: &str,
    s: &mut SessionState,
    t: &mut SessionTransaction<'a>,
    sql: &str,
) -> Result<SqlOutcome, SqlSurfaceError> {
    let mut last = None;
    for part in sql.split(" ;; ") {
        let r = core.execute_sql_in_txn(&ctx(tenant), s, t, part);
        let failed = r.is_err();
        last = Some(r);
        if failed {
            break;
        }
    }
    last.expect("non-empty sql")
}

pub(crate) fn ok<'a>(
    core: &'a EngineCore,
    tenant: &str,
    s: &mut SessionState,
    t: &mut SessionTransaction<'a>,
    sql: &str,
) {
    run(core, tenant, s, t, sql).unwrap_or_else(|e| panic!("{tenant}: {sql}: {e:?}"));
}

/// 拡張クエリ（Parse → 世代の再照合 → Bind → Describe → Execute）の 1 文。
pub(crate) fn ext<'a>(
    core: &'a EngineCore,
    tenant: &str,
    s: &mut SessionState,
    t: &mut SessionTransaction<'a>,
    sql: &str,
) -> Result<SqlOutcome, SqlSurfaceError> {
    let prepared = Arc::new(core.parse_sql_prepared_with_declared_in_txn(s, t, sql, &[])?);
    let refreshed: Arc<PreparedSql> = core.refresh_prepared_in_txn(s, t, &prepared)?;
    let parsed = core.bind_refreshed_in_txn(s, t, &refreshed, &[])?;
    core.describe_parsed_in_txn(s, t, &parsed)?;
    core.execute_prepared_in_txn(&ctx(tenant), s, t, &refreshed, &parsed)
}

/// 結果の簡約表示。`SELECT <件数> [<行>]`（返った順。コマンドタグ `SELECT n` と同じ件数）・`EXPLAIN [<計画>]`
/// （`*_time_ms` を除く）・失敗は `<SQLSTATE>: <文言>`。
pub(crate) fn shown(r: &Result<SqlOutcome, SqlSurfaceError>) -> String {
    match r {
        Ok(SqlOutcome::Query(q)) => format!("SELECT {} [{}]", q.rows.len(), rows_text(q)),
        Ok(SqlOutcome::Explain(q)) => {
            let lines: Vec<String> = q
                .rows
                .iter()
                .filter_map(|row| row.cells.first().map(crate::sql3737_common::cell))
                .filter(|l| !l.contains("_time_ms"))
                .collect();
            format!("EXPLAIN [{}]", lines.join(";"))
        }
        Ok(other) => format!("{other:?}"),
        Err(e) => format!("{}: {e}", e.wire_code()),
    }
}

/// SQLSTATE だけを取り出す（成功は `OK`）。
pub(crate) fn code(r: &Result<SqlOutcome, SqlSurfaceError>) -> &'static str {
    match r {
        Ok(_) => "OK",
        Err(e) => e.wire_code(),
    }
}

/// 入口。`Simple` は簡易クエリ、`Ext` は拡張クエリの Execute、`Implicit` は `BEGIN` なしの複数文メッセージ
/// （暗黙 Tx。wire-server が先頭で `begin_implicit_transaction_for` を 1 回呼び、最後の文の成功後に確定する）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Entry {
    Simple,
    Ext,
    Implicit,
}

/// 1 つの世界での 1 回の観測。`ddls` は DDL を同じ Tx に積むとき（世界 A）だけ流し、基準（世界 B）は事前に確定済みの
/// ため空を渡す。`dml` は未コミットの書き込み。観測するのは最後の `sql` の結果と、その直後の Tx の状態。
/// 失敗して `Failed` になった Tx・暗黙 Tx は `ROLLBACK`・中止で閉じる。
pub(crate) fn observe_one(
    w: &World,
    tenant: &str,
    entry: Entry,
    s: &mut SessionState,
    ddls: &[&str],
    dml: &[String],
    sql: &str,
) -> String {
    let mut t = w.core.new_session_transaction();
    match entry {
        Entry::Simple | Entry::Ext => {
            ok(&w.core, tenant, s, &mut t, "BEGIN");
            for q in ddls
                .iter()
                .map(|q| q.to_string())
                .chain(dml.iter().cloned())
            {
                ok(&w.core, tenant, s, &mut t, &q);
            }
            let r = if entry == Entry::Simple {
                run(&w.core, tenant, s, &mut t, sql)
            } else {
                ext(&w.core, tenant, s, &mut t, sql)
            };
            let out = format!("{} [{:?}]", shown(&r), t.status());
            let _ = run(&w.core, tenant, s, &mut t, "ROLLBACK");
            out
        }
        Entry::Implicit => {
            let before = s.clone();
            let mut all: Vec<String> = ddls.iter().map(|q| q.to_string()).collect();
            all.extend(dml.iter().cloned());
            all.push(sql.to_string());
            let refs: Vec<&str> = all.iter().map(String::as_str).collect();
            w.core
                .begin_implicit_transaction_for(&mut t, s, &refs)
                .expect("begin implicit");
            let mut last = None;
            for q in &all {
                let r = run(&w.core, tenant, s, &mut t, q);
                if r.is_err() {
                    last = Some(r);
                    break;
                }
                last = Some(r);
            }
            let r = last.expect("at least one statement");
            let out = format!("{} [{:?}]", shown(&r), t.status());
            // 暗黙 Tx は最後の文の成功後に確定するが、観測の独立のため中止して巻き戻す（確定した場合の効果は別途固定する）。
            t.abort_implicit();
            *s = before;
            out
        }
    }
}
