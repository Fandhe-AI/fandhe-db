//! `RENAME TO`（表・SEQUENCE）の後の参照の検証で共有する、2 つの世界の構築と観測（SQL-80 のポインタ、Issue #3782）。
//!
//! 世界 A（基準）は、DDL を先に autocommit で確定させて DDL を積んでいない Tx で文を流す。世界 B は、同じ DDL を
//! Tx に積んでから同じ文を流す。1 文ごとに新しい Tx を張るため、失敗した文の後続（`25P02`）で他の文の観測が潰れない。

use engine::core::EngineCore;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::mode::SessionState;
use engine::sql::transaction::SessionTransaction;
use engine::sql::SqlOutcome;

use crate::sql3737_common::rows_text;
use crate::sql3737_txn_update_delete_triggers::{auto, ddl_session, new_core, tx};
use crate::temp_db::CleanupGuard;

/// 結果の簡約表示。成功は件数・行・コマンドの種類、失敗は `<SQLSTATE>: <文言>`。
pub(crate) fn tag(r: &Result<SqlOutcome, SqlSurfaceError>) -> String {
    match r {
        Ok(SqlOutcome::Query(q)) => format!("ok SELECT {} [{}]", q.rows.len(), rows_text(q)),
        Ok(SqlOutcome::Update(o)) => format!("ok UPDATE {}", o.rows_affected),
        Ok(SqlOutcome::Delete(o)) => format!("ok DELETE {}", o.rows_affected),
        Ok(SqlOutcome::Insert(o)) => format!("ok INSERT {}", o.rows_affected),
        Ok(other) => {
            let d = format!("{other:?}");
            let name: String = d.chars().take_while(|c| c.is_alphanumeric()).collect();
            format!("ok {name}")
        }
        Err(e) => format!("{}: {e}", e.wire_code()),
    }
}

/// 基準の世界と DDL を積む世界を 1 組にした入れ物。`setup` は両方へ autocommit で流す。
pub(crate) struct Worlds {
    pub(crate) oracle: EngineCore,
    pub(crate) stacked: EngineCore,
    _guards: [CleanupGuard; 2],
}

impl Worlds {
    /// `setup` を両方の世界へ流し、`ddl` を基準の世界にだけ autocommit で確定させる。
    pub(crate) fn new(label: &str, setup: &[&str], ddl: &[&str]) -> Self {
        let (oracle, g1) = new_core(&format!("{label}-oracle"));
        let (stacked, g2) = new_core(&format!("{label}-stacked"));
        for core in [&oracle, &stacked] {
            let mut s = ddl_session();
            let mut own = owner_session();
            // `owner_session` が束縛するロール（ID 1）。`setup` が作らない世界では先に作る。
            if !setup.iter().any(|q| q.starts_with("CREATE ROLE")) {
                auto(core, "alice", &mut s, "CREATE ROLE ra");
            }
            for q in setup {
                // 権限の DDL は束縛ロール `ra`（ID 1）が流す（未束縛のセッションは付与できない）。
                let who = if q.starts_with("GRANT") || q.starts_with("REVOKE") {
                    &mut own
                } else {
                    &mut s
                };
                auto(core, "alice", who, q);
            }
        }
        let mut s = ddl_session();
        for q in ddl {
            auto(&oracle, "alice", &mut s, q);
        }
        Self {
            oracle,
            stacked,
            _guards: [g1, g2],
        }
    }

    /// 基準の世界で、新しい Tx に `stmts` を流した各段の簡約表示（最後に `ROLLBACK`）。
    pub(crate) fn oracle_run(&self, who: &mut SessionState, stmts: &[&str]) -> Vec<String> {
        run(&self.oracle, who, &[], stmts)
    }

    /// DDL を積む世界で、新しい Tx に `ddl` を積んでから `stmts` を流した各段の簡約表示（最後に `ROLLBACK`）。
    pub(crate) fn stacked_run(
        &self,
        who: &mut SessionState,
        ddl: &[&str],
        stmts: &[&str],
    ) -> Vec<String> {
        run(&self.stacked, who, ddl, stmts)
    }
}

impl Worlds {
    /// 所有者が DDL を積み、別の主体 `subject` が同じ Tx で `stmts` を流す（実接続では起こらないテスト上の形）。
    pub(crate) fn stacked_split(
        &self,
        owner: &mut SessionState,
        subject: &mut SessionState,
        ddl: &[&str],
        stmts: &[&str],
    ) -> Vec<String> {
        let core = &self.stacked;
        let mut t = core.new_session_transaction();
        step_ok(core, owner, &mut t, "BEGIN");
        for q in ddl {
            step_ok(core, owner, &mut t, q);
        }
        let out = stmts
            .iter()
            .map(|q| tag(&tx(core, "alice", subject, &mut t, q)))
            .collect();
        let _ = tx(core, "alice", owner, &mut t, "ROLLBACK");
        out
    }
}

/// `BEGIN`・`ddl`（全部成功する前提）・`stmts` を流して `ROLLBACK` する。各 `stmts` の簡約表示を返す。
fn run(core: &EngineCore, who: &mut SessionState, ddl: &[&str], stmts: &[&str]) -> Vec<String> {
    let mut t = core.new_session_transaction();
    step_ok(core, who, &mut t, "BEGIN");
    for q in ddl {
        step_ok(core, who, &mut t, q);
    }
    let out = stmts
        .iter()
        .map(|q| tag(&tx(core, "alice", who, &mut t, q)))
        .collect();
    let _ = tx(core, "alice", who, &mut t, "ROLLBACK");
    out
}

pub(crate) fn step_ok<'a>(
    core: &'a EngineCore,
    who: &mut SessionState,
    t: &mut SessionTransaction<'a>,
    sql: &str,
) {
    tx(core, "alice", who, t, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
}

/// 運用者権限つきの束縛ロール `ra`（ID 1。所有者相当で ACL を引かない）。
pub(crate) fn owner_session() -> SessionState {
    let mut s = SessionState::default();
    assert!(s.bind_resolution_tenant("alice"));
    s.bind_role_ids(1, 1);
    s.allow_ddl();
    s
}

/// ACL の対象の束縛ロール（ID 2。付与されたものだけ使える）。
pub(crate) fn acl_session() -> SessionState {
    let mut s = SessionState::default();
    assert!(s.bind_resolution_tenant("alice"));
    s.bind_role_ids(2, 2);
    s
}
