//! `sql4341_*` 共通の定義（Issue #4341。SQL-80 のポインタ）。
//!
//! オラクルは「同じ DDL を autocommit で先に確定させた世界の、DDL を積んでいない Tx」。一時表はセッションごとのため、
//! 終端の後も同じセッションで読む。

use std::sync::Arc;

use engine::core::{EngineCore, PreparedSql};
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::mode::SessionState;
use engine::sql::transaction::{SessionTransaction, TransactionStatus};
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::temp_db;
use temp_db::{unique_db_path, CleanupGuard};

pub(crate) const READ1: &str = "SELECT id, body FROM tmp1 ORDER BY id";

/// DDL の状態。`pre` は両方の世界で先に確定させ、`ddl`（` ;; ` 区切り）は対象の世界だけ Tx に積む。
pub(crate) struct State {
    pub(crate) name: &'static str,
    pub(crate) pre: &'static [&'static str],
    pub(crate) ddl: &'static str,
}

const REMOVED: &str = "ALTER TABLE t RENAME TO t_rn ;; ALTER TABLE t_rn RENAME TO t";

pub(crate) const STATES: &[State] = &[
    State {
        name: "removed",
        pre: &[],
        ddl: REMOVED,
    },
    State {
        name: "schema-with-elements",
        pre: &[],
        ddl: "CREATE SCHEMA s1 CREATE TABLE s1t (k INTEGER)",
    },
    State {
        name: "schema-rename",
        pre: &["CREATE SCHEMA sr"],
        ddl: "ALTER SCHEMA sr RENAME TO sr2",
    },
    State {
        name: "schema-cascade",
        pre: &["CREATE SCHEMA sc", "CREATE TABLE sc.x (k INTEGER)"],
        ddl: "DROP SCHEMA sc CASCADE",
    },
    State {
        name: "privilege",
        pre: &[],
        ddl: "REVOKE SELECT ON t FROM rb",
    },
    State {
        name: "role",
        pre: &[],
        ddl: "CREATE ROLE rx",
    },
    State {
        name: "policy",
        pre: &[],
        ddl: "ALTER TABLE t ENABLE ROW LEVEL SECURITY",
    },
    State {
        name: "trigger",
        pre: &[
            "CREATE SCHEMA tr",
            "CREATE TABLE tr.x (k INTEGER)",
            "CREATE FUNCTION trg() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END $$",
        ],
        ddl: "CREATE TRIGGER tg BEFORE INSERT ON tr.x FOR EACH ROW EXECUTE FUNCTION trg()",
    },
    State {
        name: "function",
        pre: &["CREATE FUNCTION gg(a int) AS a + 1"],
        ddl: "DROP FUNCTION gg",
    },
    State {
        name: "removed-and-privilege",
        pre: &[],
        ddl: "ALTER TABLE t RENAME TO t_rn ;; ALTER TABLE t_rn RENAME TO t ;; REVOKE SELECT ON t FROM rb",
    },
];

pub(crate) fn state(name: &str) -> &'static State {
    STATES.iter().find(|s| s.name == name).expect("known state")
}

pub(crate) fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

/// テナント順の所有者ロール ID（`ra` は各テナントの 1 番目のロール）。
fn role_of(tenant: &str) -> u64 {
    match tenant {
        "alice" => 1,
        "bob" => 3,
        _ => 5,
    }
}

/// DDL を実行できる所有者のセッション。
pub(crate) fn owner(tenant: &str) -> SessionState {
    let mut s = SessionState::default();
    s.allow_ddl();
    assert!(s.bind_resolution_tenant(tenant));
    s.bind_role_ids(role_of(tenant), role_of(tenant));
    s
}

pub(crate) fn new_core(label: &str) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(label);
    let storage = Storage::open(&path).expect("open storage");
    (
        EngineCore::from_storage(storage, Box::new(CpuScalarProvider)),
        CleanupGuard(path),
    )
}

pub(crate) fn auto_ok(core: &EngineCore, tenant: &str, s: &mut SessionState, sql: &str) {
    core.execute_sql_in_session(&ctx(tenant), s, sql)
        .unwrap_or_else(|e| panic!("{tenant}: {sql}: {e:?}"));
}

pub(crate) fn show(r: Result<SqlOutcome, SqlSurfaceError>) -> String {
    match r {
        Ok(SqlOutcome::Query(q)) => format!("rows {:?}", q.rows),
        Ok(o) => format!("{o:?}"),
        Err(e) => format!("ERR {}: {e}", e.wire_code()),
    }
}

pub(crate) fn read_auto(
    core: &EngineCore,
    tenant: &str,
    s: &mut SessionState,
    sql: &str,
) -> String {
    show(core.execute_sql_in_session(&ctx(tenant), s, sql))
}

/// 永続表 `t`・テナントの世界と、セッションの一時表 `tmp1`・`tmp2`。
pub(crate) fn seed(core: &EngineCore, tenant: &str, s: &mut SessionState) {
    for sql in [
        "CREATE ROLE ra",
        "CREATE ROLE rb",
        "CREATE TABLE t (id BIGINT PRIMARY KEY, body TEXT)",
        "INSERT INTO t (id, body) VALUES (1, 'pa') USING OPERATION_ID 'seed-t1'",
        "GRANT SELECT ON t TO rb",
    ] {
        // `s` が束縛するロールはここで作るので、`CREATE ROLE` は束縛しないセッションで流す。
        if sql.starts_with("CREATE ROLE") {
            let mut unbound = SessionState::default();
            unbound.allow_ddl();
            assert!(unbound.bind_resolution_tenant(tenant));
            auto_ok(core, tenant, &mut unbound, sql);
        } else {
            auto_ok(core, tenant, s, sql);
        }
    }
    seed_temp(core, tenant, s, "a");
}

pub(crate) fn seed_temp(core: &EngineCore, tenant: &str, s: &mut SessionState, first: &str) {
    for sql in [
        "CREATE TEMP TABLE tmp1 (id BIGINT PRIMARY KEY, body TEXT)",
        "CREATE TEMP TABLE tmp2 (id BIGINT PRIMARY KEY, body TEXT)",
        &format!("INSERT INTO tmp1 (id, body) VALUES (1, '{first}'), (2, 'b'), (3, 'c')"),
        "INSERT INTO tmp2 (id, body) VALUES (1, 'x'), (2, 'y')",
    ] {
        auto_ok(core, tenant, s, sql);
    }
}

pub(crate) fn run<'a>(
    core: &'a EngineCore,
    tenant: &str,
    s: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> Result<SqlOutcome, SqlSurfaceError> {
    let mut last = None;
    for part in sql.split(" ;; ") {
        let r = core.execute_sql_in_txn(&ctx(tenant), s, txn, part);
        let failed = r.is_err();
        last = Some(r);
        if failed {
            break;
        }
    }
    last.expect("non-empty sql")
}

pub(crate) fn run_ok<'a>(
    core: &'a EngineCore,
    tenant: &str,
    s: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) {
    run(core, tenant, s, txn, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
}

/// 文の入口。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Entry {
    Simple,
    /// DDL の前に Parse・Bind した portal を DDL の後に Execute する。
    BoundBeforeDdl,
    /// DDL の後に Parse・Describe・Bind・Execute する。
    ParsedAfterDdl,
}

pub(crate) const ENTRIES: [Entry; 3] =
    [Entry::Simple, Entry::BoundBeforeDdl, Entry::ParsedAfterDdl];

fn parse<'a>(
    core: &'a EngineCore,
    s: &SessionState,
    txn: &SessionTransaction<'a>,
    sql: &str,
) -> Result<Arc<PreparedSql>, SqlSurfaceError> {
    core.parse_sql_prepared_with_declared_in_txn(s, txn, sql, &[])
        .map(Arc::new)
}

/// 観測: 文の結果と状態・Tx 内の一時表・終端・終端後の一時表。`committed` が真ならオラクル。
pub(crate) fn observe(
    state: &State,
    stmt: &str,
    committed: bool,
    entry: Entry,
    end: &str,
) -> Vec<String> {
    let (core, _g) = new_core(&format!("sql4341-{}-{committed}-{entry:?}", state.name));
    let mut s = owner("alice");
    seed(&core, "alice", &mut s);
    for sql in state.pre {
        auto_ok(&core, "alice", &mut s, sql);
    }
    if committed {
        for sql in state.ddl.split(" ;; ") {
            auto_ok(&core, "alice", &mut s, sql);
        }
    }
    let mut txn = core.new_session_transaction();
    run_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    let bound = (entry == Entry::BoundBeforeDdl && !committed).then(|| {
        let p = parse(&core, &s, &txn, stmt).expect("parse before DDL");
        let p = core
            .refresh_prepared_in_txn(&s, &txn, &p)
            .expect("refresh before DDL");
        let parsed = core
            .bind_refreshed_in_txn(&s, &txn, &p, &[])
            .expect("bind before DDL");
        (p, parsed)
    });
    if !committed {
        run_ok(&core, "alice", &mut s, &mut txn, state.ddl);
    }
    let r = match (entry, bound) {
        (Entry::Simple, _) => run(&core, "alice", &mut s, &mut txn, stmt),
        (_, Some((p, parsed))) => {
            core.execute_prepared_in_txn(&ctx("alice"), &mut s, &mut txn, &p, &parsed)
        }
        // オラクルの `BoundBeforeDdl` も、DDL を積まない Tx の拡張クエリとして流す。
        _ => parse(&core, &s, &txn, stmt).and_then(|p| {
            core.describe_prepared_in_txn(&s, &txn, &p)?;
            let r = core.refresh_prepared_in_txn(&s, &txn, &p)?;
            let parsed = core.bind_refreshed_in_txn(&s, &txn, &r, &[])?;
            core.describe_parsed_in_txn(&s, &txn, &parsed)?;
            core.execute_prepared_in_txn(&ctx("alice"), &mut s, &mut txn, &r, &parsed)
        }),
    };
    let mut out = vec![format!("{} [{:?}]", show(r), txn.status())];
    out.push(show(run(&core, "alice", &mut s, &mut txn, READ1)));
    let end = if txn.status() == TransactionStatus::Failed {
        "ROLLBACK"
    } else {
        end
    };
    run_ok(&core, "alice", &mut s, &mut txn, end);
    out.push(read_auto(&core, "alice", &mut s, READ1));
    out
}
