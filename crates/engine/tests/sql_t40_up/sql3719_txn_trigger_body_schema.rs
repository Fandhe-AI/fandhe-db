//! DDL を積んだ明示トランザクションで発火する INSERT トリガの本体が、同じ Tx の DDL 済みの表の形を読むこと
//! （SQL-80 のポインタ、Issue #3719。設計記録: `docs/design/explicit-transaction.md`「#3719 の実装記録」）。
//!
//! 本体の `%TYPE`・`%ROWTYPE` の解決と `42702` 検査が確定済みカタログを読むと、同じ Tx で足した列・作った表・
//! 落とした列と食い違う。各ケースは「同じ DDL を先に autocommit で済ませ、DDL を積んでいない Tx で同じ文を
//! 流した結果」と「DDL を同じ Tx に積んで流した結果」を比べ、一致することを固定する（表駆動）。
//! 入口は簡易 `INSERT`・`COPY FROM STDIN`。他テナントの表は不在と区別のない応答で拒否する（P0）。
//! `sql3550_txn_explain_copy.rs` と同じ流儀（実 `Storage` ＋ `CpuScalarProvider`）。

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

fn new_core(label: &str) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(label);
    let storage = Storage::open(&path).expect("open storage");
    (
        EngineCore::from_storage(storage, Box::new(CpuScalarProvider)),
        CleanupGuard(path),
    )
}

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn ddl_session() -> SessionState {
    let mut session = SessionState::default();
    session.allow_ddl();
    session
}

fn setup(core: &EngineCore, tenant: &str, sql: &str) {
    core.execute_sql_in_session(&ctx(tenant), &mut ddl_session(), sql)
        .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
}

fn tx_as<'a>(
    core: &'a EngineCore,
    tenant: &str,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> Result<SqlOutcome, SqlSurfaceError> {
    core.execute_sql_in_txn(&ctx(tenant), session, txn, sql)
}

/// 観測結果。成功は `s.tt` の件数、失敗は SQLSTATE。
type Observed = Result<usize, &'static str>;

fn count_tt(core: &EngineCore) -> usize {
    match core.execute_sql_in_session(
        &ctx("alice"),
        &mut SessionState::default(),
        "SELECT id FROM s.tt",
    ) {
        Ok(SqlOutcome::Query(r)) => r.rows.len(),
        other => panic!("count: {other:?}"),
    }
}

/// `COPY s.tt FROM STDIN` を開始→投入→確定する。
fn copy_in<'e>(
    core: &'e EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'e>,
    data: &[u8],
) -> Result<u64, SqlSurfaceError> {
    let policy = ctx("alice");
    let plan = core.begin_copy_in_txn(&policy, session, txn, "COPY s.tt (id, body) FROM STDIN")?;
    let CopyPlan::From(mut cs) = plan else {
        panic!("expected COPY FROM STDIN plan");
    };
    cs.feed(data)?;
    let batch = cs.finish()?;
    core.commit_copy_in_txn_in_session(&policy, session, txn, batch)
        .map(|o| o.rows_affected)
}

#[derive(Clone, Copy)]
enum Entry {
    Insert,
    Copy,
}

/// 1 ケースを 2 つの世界で流す。`in_tx` が真なら DDL を発火と同じ Tx に積む。偽なら先に autocommit で済ませる。
fn run(label: &str, ddl: &[&str], body: &str, entry: Entry, in_tx: bool) -> Observed {
    let (core, _guard) = new_core(label);
    setup(
        &core,
        "alice",
        "CREATE TABLE p (id BIGINT PRIMARY KEY, a TEXT)",
    );
    setup(&core, "alice", "CREATE SCHEMA s");
    setup(
        &core,
        "alice",
        "CREATE TABLE s.tt (id BIGINT PRIMARY KEY, body TEXT)",
    );
    setup(
        &core,
        "alice",
        &format!("CREATE FUNCTION trg() RETURNS trigger LANGUAGE plpgsql AS $${body}$$"),
    );
    setup(
        &core,
        "alice",
        "CREATE TRIGGER tt BEFORE INSERT ON s.tt FOR EACH ROW EXECUTE FUNCTION trg()",
    );
    if !in_tx {
        for d in ddl {
            setup(&core, "alice", d);
        }
    }
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    tx_as(&core, "alice", &mut session, &mut txn, "BEGIN").expect("begin");
    if in_tx {
        for d in ddl {
            tx_as(&core, "alice", &mut session, &mut txn, d)
                .unwrap_or_else(|e| panic!("{d}: {e:?}"));
        }
    }
    let fired = match entry {
        Entry::Insert => tx_as(
            &core,
            "alice",
            &mut session,
            &mut txn,
            "INSERT INTO s.tt (id, body) VALUES (1, 'x')",
        )
        .map(|_| ()),
        Entry::Copy => copy_in(&core, &mut session, &mut txn, b"1\tx\n").map(|_| ()),
    };
    match fired {
        Ok(()) => {
            tx_as(&core, "alice", &mut session, &mut txn, "COMMIT").expect("commit");
            Ok(count_tt(&core))
        }
        Err(e) => {
            let _ = tx_as(&core, "alice", &mut session, &mut txn, "ROLLBACK");
            Err(e.wire_code())
        }
    }
}

struct Case {
    name: &'static str,
    ddl: &'static [&'static str],
    body: &'static str,
}

const CASES: &[Case] = &[
    Case {
        name: "add_column_typed",
        ddl: &["ALTER TABLE p ADD COLUMN c INTEGER"],
        body: "DECLARE v p.c%TYPE; BEGIN RETURN NEW; END",
    },
    Case {
        name: "drop_column_typed",
        ddl: &["ALTER TABLE p DROP COLUMN a"],
        body: "DECLARE v p.a%TYPE; BEGIN RETURN NEW; END",
    },
    Case {
        name: "alter_type_typed",
        ddl: &["ALTER TABLE p ALTER COLUMN a TYPE INTEGER USING NULL"],
        body: "DECLARE v p.a%TYPE; BEGIN v := 1; RETURN NEW; END",
    },
    Case {
        name: "add_column_rowtype",
        ddl: &["ALTER TABLE p ADD COLUMN c INTEGER"],
        body: "DECLARE r p%ROWTYPE; BEGIN r.c := 1; RETURN NEW; END",
    },
    Case {
        name: "created_table_typed",
        ddl: &["CREATE TABLE q (x INTEGER)"],
        body: "DECLARE v q.x%TYPE; BEGIN RETURN NEW; END",
    },
    Case {
        name: "created_schema_table_typed",
        ddl: &["CREATE TABLE s.q2 (x INTEGER)"],
        body: "DECLARE v s.q2.x%TYPE; BEGIN RETURN NEW; END",
    },
    Case {
        name: "add_column_clashes_with_variable",
        ddl: &["ALTER TABLE p ADD COLUMN c INTEGER"],
        body: "DECLARE c INTEGER := 1; BEGIN PERFORM 1 FROM p WHERE c = 1; RETURN NEW; END",
    },
    Case {
        name: "body_inserts_into_created_table",
        ddl: &["CREATE TABLE q (x INTEGER)"],
        body: "BEGIN INSERT INTO q (x) VALUES (1); RETURN NEW; END",
    },
    Case {
        name: "body_reads_added_column",
        ddl: &["ALTER TABLE p ADD COLUMN c INTEGER"],
        body: "BEGIN PERFORM 1 FROM p WHERE c IS NULL; RETURN NEW; END",
    },
    Case {
        name: "body_reads_dropped_column",
        ddl: &["ALTER TABLE p DROP COLUMN a"],
        body: "BEGIN PERFORM 1 FROM p WHERE a IS NULL; RETURN NEW; END",
    },
    Case {
        name: "drop_column_unclashes_variable",
        ddl: &["ALTER TABLE p DROP COLUMN a"],
        body: "DECLARE a TEXT := 'x'; BEGIN PERFORM 1 FROM p WHERE a = 'x'; RETURN NEW; END",
    },
];

#[test]
fn trigger_body_reads_ddl_of_the_same_tx_like_autocommit_ddl() {
    for (i, case) in CASES.iter().enumerate() {
        for (j, entry) in [Entry::Insert, Entry::Copy].into_iter().enumerate() {
            let label = format!("sql3719-{i}-{j}");
            let expected = run(&label, case.ddl, case.body, entry, false);
            let actual = run(&format!("{label}-tx"), case.ddl, case.body, entry, true);
            assert_eq!(actual, expected, "{} (entry {j})", case.name);
        }
    }
}

/// 他テナントの SCHEMA の表を `%TYPE` で指しても、不在の表と同じ SQLSTATE・文言（同じ Tx で作った表があっても）。
#[test]
fn other_tenant_schema_table_is_indistinguishable_from_missing() {
    let (core, _guard) = new_core("sql3719-tenant");
    setup(&core, "alice", "CREATE SCHEMA s");
    setup(
        &core,
        "alice",
        "CREATE TABLE s.tt (id BIGINT PRIMARY KEY, body TEXT)",
    );
    setup(&core, "bob", "CREATE SCHEMA hidden");
    setup(&core, "bob", "CREATE TABLE hidden.secret (x INTEGER)");
    let mut seen = Vec::new();
    for target in ["hidden.secret.x", "hidden.nothere.x", "nothere.nothere.x"] {
        let body = format!("DECLARE v {target}%TYPE; BEGIN RETURN NEW; END");
        let _ = core.execute_sql_in_session(
            &ctx("alice"),
            &mut ddl_session(),
            "DROP TRIGGER tt ON s.tt",
        );
        setup(
            &core,
            "alice",
            &format!(
                "CREATE OR REPLACE FUNCTION trg() RETURNS trigger LANGUAGE plpgsql AS $${body}$$"
            ),
        );
        setup(
            &core,
            "alice",
            "CREATE TRIGGER tt BEFORE INSERT ON s.tt FOR EACH ROW EXECUTE FUNCTION trg()",
        );
        let mut session = ddl_session();
        let mut txn = core.new_session_transaction();
        tx_as(&core, "alice", &mut session, &mut txn, "BEGIN").expect("begin");
        tx_as(
            &core,
            "alice",
            &mut session,
            &mut txn,
            "CREATE TABLE mine (x INTEGER)",
        )
        .expect("ddl");
        let err = tx_as(
            &core,
            "alice",
            &mut session,
            &mut txn,
            "INSERT INTO s.tt (id, body) VALUES (1, 'x')",
        )
        .expect_err(target);
        seen.push((err.wire_code(), format!("{err}")));
        let _ = tx_as(&core, "alice", &mut session, &mut txn, "ROLLBACK");
    }
    assert!(seen.iter().all(|s| *s == seen[0]), "{seen:?}");
    assert!(!seen[0].1.contains("secret"), "{seen:?}");
}
