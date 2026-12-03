//! `sql3748_*` 共通の世界の組み立てと観測の補助（Issue #3748。SQL-80・TABLE-27 のポインタ。親 #3700）。
//!
//! 空の SCHEMA を足しただけの Tx（`CREATE SCHEMA s` のみ）の後続文を、「`CREATE SCHEMA s` を autocommit で先に確定させた
//! 世界の、DDL を積んでいない Tx」（オラクル）と比べるための道具。各テストファイルは `sql3719_txn_trigger_body_schema.rs`
//! と同じ流儀（実 `Storage` ＋ `CpuScalarProvider`）で、結果・コマンドタグ・SQLSTATE を文字列にして突き合わせる。

use std::sync::Arc;

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::mode::SessionState;
use engine::sql::transaction::SessionTransaction;
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::temp_db;
use temp_db::{unique_db_path, CleanupGuard};

pub(crate) fn new_core(label: &str) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(label);
    let storage = Storage::open(&path).expect("open storage");
    (
        EngineCore::from_storage(storage, Box::new(CpuScalarProvider)),
        CleanupGuard(path),
    )
}

pub(crate) fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

/// DDL 権限を持ち、解決テナントを束縛したセッション（wire-server の接続と同じ）。
pub(crate) fn session_for(tenant: &str) -> SessionState {
    let mut session = SessionState::default();
    session.allow_ddl();
    assert!(session.bind_resolution_tenant(tenant));
    session
}

pub(crate) fn auto(core: &EngineCore, tenant: &str, sql: &str) {
    core.execute_sql_in_session(&ctx(tenant), &mut session_for(tenant), sql)
        .unwrap_or_else(|e| panic!("{tenant}: {sql}: {e:?}"));
}

/// 3 テナントの世界。alice は `public.t`（2 行）と既存 SCHEMA `s0` の `s0.t`（1 行）、bob は同名の表と同名の SCHEMA `s`・
/// `s.t`（alice が足す SCHEMA と同名）と bob だけの SCHEMA `bobonly`、carol は同名の表を持つ。
pub(crate) fn base_world(label: &str, with_others: bool) -> (EngineCore, CleanupGuard) {
    let (core, g) = new_core(label);
    for q in [
        "CREATE TABLE t (id BIGINT PRIMARY KEY, body TEXT)",
        "INSERT INTO t (id, body) VALUES (1, 'a'), (2, 'b')",
        "CREATE SCHEMA s0",
        "CREATE SCHEMA se",
        "CREATE TABLE s0.t (id BIGINT PRIMARY KEY, body TEXT)",
        "INSERT INTO s0.t (id, body) VALUES (1, 'z0')",
    ] {
        auto(&core, "alice", q);
    }
    if with_others {
        // 公開の表 `t` は全テナントで共有され、行がテナントで分かれる（SCHEMA はテナントごと）。
        for q in [
            "INSERT INTO t (id, body) VALUES (1, 'bob'), (7, 'bob7')",
            "CREATE SCHEMA s",
            "CREATE TABLE s.t (id BIGINT PRIMARY KEY, body TEXT)",
            "INSERT INTO s.t (id, body) VALUES (1, 'bobs')",
            "CREATE SCHEMA bobonly",
            "CREATE TABLE bobonly.t (id BIGINT PRIMARY KEY, body TEXT)",
        ] {
            auto(&core, "bob", q);
        }
        auto(
            &core,
            "carol",
            "INSERT INTO t (id, body) VALUES (1, 'carol')",
        );
    }
    (core, g)
}

/// 結果の簡約表示（成功は行・件数・コマンドの種類、失敗は `<SQLSTATE>|<文言>`）。`EXPLAIN` の中身は計測値を含みうるため
/// 種類だけにする。
pub(crate) fn verdict(r: &Result<SqlOutcome, SqlSurfaceError>) -> String {
    match r {
        Ok(SqlOutcome::Query(q)) => format!(
            "rows {:?}",
            q.rows.iter().map(|r| &r.cells).collect::<Vec<_>>()
        ),
        Ok(SqlOutcome::Update(o)) => format!("UPDATE {}", o.rows_affected),
        Ok(SqlOutcome::Delete(o)) => format!("DELETE {}", o.rows_affected),
        Ok(other) => {
            let d = format!("{other:?}");
            let name: String = d.chars().take_while(|c| c.is_alphanumeric()).collect();
            if name.starts_with("Explain") {
                name
            } else {
                d
            }
        }
        Err(e) => format!("{}|{e}", e.wire_code()),
    }
}

pub(crate) fn tx_as<'a>(
    core: &'a EngineCore,
    tenant: &str,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> Result<SqlOutcome, SqlSurfaceError> {
    core.execute_sql_in_txn(&ctx(tenant), session, txn, sql)
}

pub(crate) fn tx_ok<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) {
    tx_as(core, "alice", session, txn, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
}

/// 拡張クエリを wire-server と同じ順（Parse → Describe → Bind → Describe → Execute）で流す。
pub(crate) fn wire_ext<'a>(
    core: &'a EngineCore,
    tenant: &str,
    s: &mut SessionState,
    t: &mut SessionTransaction<'a>,
    sql: &str,
) -> Result<SqlOutcome, SqlSurfaceError> {
    let prepared = Arc::new(core.parse_sql_prepared_with_declared_in_txn(s, t, sql, &[])?);
    core.describe_prepared_in_txn(s, t, &prepared)?;
    let refreshed = core.refresh_prepared_in_txn(s, t, &prepared)?;
    let parsed = core.bind_refreshed_in_txn(s, t, &refreshed, &[])?;
    core.describe_parsed_in_txn(s, t, &parsed)?;
    core.recheck_prepared_read_privileges_in_txn(s, t, &refreshed, &parsed)?;
    core.execute_prepared_in_txn(&ctx(tenant), s, t, &refreshed, &parsed)
}

/// 別セッション（autocommit）の観測。確定済みの状態だけが見える。
pub(crate) fn read(core: &EngineCore, tenant: &str, sql: &str) -> String {
    verdict(&core.execute_sql_in_session(&ctx(tenant), &mut session_for(tenant), sql))
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum World {
    /// `CREATE SCHEMA s` を autocommit で確定させてから、DDL を積んでいない Tx で流す。
    Oracle,
    /// 同じ Tx の先頭で `CREATE SCHEMA s` を積む。
    Target,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Entry {
    Simple,
    Extended,
}

/// 1 つの世界で `stmts` を 1 つの Tx で順に流し、各文の表示（Tx の状態つき）・`COMMIT` の表示・確定後の観測 `after` を返す。
pub(crate) fn run_world(
    label: &str,
    world: World,
    entry: Entry,
    stmts: &[&str],
    after: &[&str],
) -> Vec<String> {
    let (core, _g) = base_world(&format!("{label}-{world:?}-{entry:?}"), true);
    if world == World::Oracle {
        auto(&core, "alice", "CREATE SCHEMA s");
    }
    let mut session = session_for("alice");
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut session, &mut txn, "BEGIN");
    if world == World::Target {
        tx_ok(&core, &mut session, &mut txn, "CREATE SCHEMA s");
    }
    let mut out = Vec::new();
    for sql in stmts {
        let r = match entry {
            Entry::Simple => tx_as(&core, "alice", &mut session, &mut txn, sql),
            Entry::Extended => wire_ext(&core, "alice", &mut session, &mut txn, sql),
        };
        out.push(format!("{} [{:?}]", verdict(&r), txn.status()));
    }
    let c = tx_as(&core, "alice", &mut session, &mut txn, "COMMIT");
    out.push(format!("COMMIT {}", verdict(&c)));
    for q in after {
        out.push(read(&core, "alice", q));
    }
    out
}
