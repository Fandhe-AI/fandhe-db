//! `sql4039_*` 共通の世界の組み立てと観測の補助（Issue #4039。SQL-80・SQL-40 のポインタ。親 #3700）。
//!
//! SCHEMA の USAGE の `GRANT`／`REVOKE` だけを積んだ明示 Tx の後続文を、「同じ文を autocommit で先に確定させた世界の、
//! DDL を積んでいない Tx」（オラクル）と比べる。主体の切り替えは `SET ROLE` ではなく、同じ Tx へ別の `SessionState`
//! （束縛のみ・所有者相当でない）で文を流す（`SET ROLE` は DDL 後の許可リストの外のため）。

use engine::core::{CopyPlan, EngineCore};
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::mode::SessionState;
use engine::sql::transaction::SessionTransaction;
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::temp_db;
use temp_db::{unique_db_path, CleanupGuard};

pub(crate) const TENANTS: [&str; 3] = ["alice", "bob", "carol"];

pub(crate) fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

/// テナント番号 `i` の所有者ロール `ra` の ID（ロール ID は全テナントで通し番号。テナントごとに `ra`・`rb`・`rc`・`grp`）。
pub(crate) fn ra_id(i: usize) -> u64 {
    4 * i as u64 + 1
}

/// `rb`（ACL で判定される主体）の ID。
pub(crate) fn rb_id(i: usize) -> u64 {
    4 * i as u64 + 2
}

/// 運用者権限つきで `ra` を束縛したセッション（付与者・DDL の実行者）。
pub(crate) fn owner(i: usize) -> SessionState {
    let mut s = SessionState::default();
    s.allow_ddl();
    s.bind_role_ids(ra_id(i), ra_id(i));
    s
}

/// ACL で判定される `rb` のセッション（所有者相当ではない）。
pub(crate) fn member(i: usize) -> SessionState {
    let mut s = SessionState::default();
    s.bind_role_ids(rb_id(i), rb_id(i));
    s
}

pub(crate) fn run(core: &EngineCore, tenant: &str, s: &mut SessionState, sql: &str) {
    if let Err(e) = core.execute_sql_in_session(&ctx(tenant), s, sql) {
        panic!("{tenant}: {sql} must succeed: {} {e}", e.wire_code());
    }
}

/// 3 テナントの世界。各テナントに `ra`・`rb`・`rc`・`grp`（`rb` は `grp` のメンバー）、SCHEMA `s`、`s.t`（`s1`）、
/// 公開の `t`（`p1`）。`rb` には `s.t`・`t` の表の権限（SELECT・INSERT・UPDATE・DELETE・TRUNCATE）だけを付ける
/// （SCHEMA の USAGE は付けない）。`with_others` が偽ならテナント 0（alice）だけを作る。
pub(crate) fn world(label: &str, with_others: bool) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(label);
    let guard = CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    let n = if with_others { 3 } else { 1 };
    for (i, t) in TENANTS.iter().enumerate().take(n) {
        let mut op = SessionState::default();
        op.allow_ddl();
        for r in ["ra", "rb", "rc", "grp"] {
            run(&core, t, &mut op, &format!("CREATE ROLE {r}"));
        }
        let mut a = owner(i);
        let shared: &[&str] = if i == 0 {
            &["CREATE TABLE t (a TEXT)"]
        } else {
            &[]
        };
        for sql in shared.iter().chain(
            [
                "CREATE SCHEMA s",
                "CREATE TABLE s.t (a TEXT)",
                "INSERT INTO s.t (a) VALUES ('s1')",
                "INSERT INTO t (a) VALUES ('p1')",
                "GRANT grp TO rb",
                "GRANT SELECT, INSERT, UPDATE, DELETE, TRUNCATE ON s.t TO rb",
                "GRANT SELECT, INSERT, UPDATE, DELETE, TRUNCATE ON t TO rb",
            ]
            .iter(),
        ) {
            run(&core, t, &mut a, sql);
        }
    }
    (core, guard)
}

/// 結果の簡約表示（成功は行・件数・種類、失敗は `<SQLSTATE>|<文言>`）。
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
            d.chars().take_while(|c| c.is_alphanumeric()).collect()
        }
        Err(e) => format!("{}|{e}", e.wire_code()),
    }
}

/// 文を流す（`COPY` は開始まで。`COPY FROM` のデータは流さない）。
pub(crate) fn step<'a>(
    core: &'a EngineCore,
    tenant: &str,
    s: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> String {
    if sql.starts_with("COPY") {
        return match core.begin_copy_in_txn(&ctx(tenant), s, txn, sql) {
            Ok(CopyPlan::To(..)) => "copy-to ok".to_string(),
            Ok(_) => "copy-from ok".to_string(),
            Err(e) => format!("{}|{e}", e.wire_code()),
        };
    }
    verdict(&core.execute_sql_in_txn(&ctx(tenant), s, txn, sql))
}

pub(crate) fn step_ok<'a>(
    core: &'a EngineCore,
    tenant: &str,
    s: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) {
    if let Err(e) = core.execute_sql_in_txn(&ctx(tenant), s, txn, sql) {
        panic!("{sql} must succeed: {} {e}", e.wire_code());
    }
}

/// 別セッション（autocommit）の観測。確定済みの状態だけが見える。
pub(crate) fn observe(core: &EngineCore, tenant: &str, mut s: SessionState, sql: &str) -> String {
    verdict(&core.execute_sql_in_session(&ctx(tenant), &mut s, sql))
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum World {
    /// DDL を autocommit で先に確定させてから、DDL を積んでいない Tx で流す。
    Oracle,
    /// 同じ Tx の先頭で DDL を積む。
    Target,
}

/// 1 つの世界で、`scenarios` の各シナリオを新しい Tx（`ROLLBACK` で終える）で `rb` として流した表示を返す。
/// 世界ごとに DB を 1 つ作り、`pre`（両世界で先に確定させる DDL）→（Oracle のみ）`ddls` の順に確定させる。
pub(crate) fn run_world(
    label: &str,
    world_kind: World,
    pre: &[&str],
    ddls: &[&str],
    scenarios: &[&[&str]],
) -> Vec<Vec<String>> {
    let (core, _g) = world(&format!("{label}-{world_kind:?}"), false);
    let mut a = owner(0);
    for sql in pre {
        run(&core, "alice", &mut a, sql);
    }
    if world_kind == World::Oracle {
        for sql in ddls {
            run(&core, "alice", &mut a, sql);
        }
    }
    let mut out = Vec::new();
    for stmts in scenarios {
        let mut a = owner(0);
        let mut m = member(0);
        let mut txn = core.new_session_transaction();
        step_ok(&core, "alice", &mut a, &mut txn, "BEGIN");
        if world_kind == World::Target {
            for sql in ddls {
                step_ok(&core, "alice", &mut a, &mut txn, sql);
            }
        }
        let mut row = Vec::new();
        for sql in *stmts {
            row.push(format!(
                "{} [{:?}]",
                step(&core, "alice", &mut m, &mut txn, sql),
                txn.status()
            ));
        }
        let _ = core.execute_sql_in_txn(&ctx("alice"), &mut a, &mut txn, "ROLLBACK");
        out.push(row);
    }
    out
}
