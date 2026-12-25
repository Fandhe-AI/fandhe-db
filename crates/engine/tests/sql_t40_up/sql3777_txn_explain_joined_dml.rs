//! DDL を積んだ明示トランザクションでの `EXPLAIN [ANALYZE] UPDATE ... FROM`・`EXPLAIN [ANALYZE] DELETE ... USING`
//! （SQL-75・SQL-76・SQL-80・SQL-53 のポインタ、Issue #3777。設計記録: `docs/design/explicit-transaction.md`
//! 「#3777 の実装記録」）の結合テスト。
//!
//! 基準（オラクル）は「同じ DDL を autocommit で先に確定させた世界の、DDL を積んでいない Tx」。両世界の一致に加え、
//! 行の値・件数・SQLSTATE を絶対値でも固定する。残る拒否（removed・SCHEMA・guarded）は
//! 固定文言の `0A000` のままで、各行に受け皿を `tracked:` で付ける。

use engine::core::EngineCore;
use engine::interrupt::{DeadlineScope, StatementDeadline};
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::mode::SessionState;
use engine::sql::transaction::{SessionTransaction, TransactionStatus};
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::temp_db;
use temp_db::{unique_db_path, CleanupGuard};

type Obs = Result<String, (&'static str, String)>;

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

fn auto(core: &EngineCore, tenant: &str, sql: &str) {
    core.execute_sql_in_session(&ctx(tenant), &mut ddl_session(), sql)
        .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
}

fn auto_obs(core: &EngineCore, tenant: &str, sql: &str) -> Obs {
    observe(core.execute_sql_in_session(&ctx(tenant), &mut SessionState::default(), sql))
}

fn tx<'a>(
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

fn tx_ok<'a>(
    core: &'a EngineCore,
    s: &mut SessionState,
    t: &mut SessionTransaction<'a>,
    sql: &str,
) {
    tx(core, "alice", s, t, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
}

fn tx_obs<'a>(
    core: &'a EngineCore,
    s: &mut SessionState,
    t: &mut SessionTransaction<'a>,
    sql: &str,
) -> Obs {
    observe(tx(core, "alice", s, t, sql))
}

/// 観測値。計画・問い合わせの行、DML のタグ、エラーは `(SQLSTATE, 文言)`。
fn observe(r: Result<SqlOutcome, SqlSurfaceError>) -> Obs {
    match r {
        Ok(SqlOutcome::Explain(res)) => Ok(format!("{:?}", res.rows)),
        Ok(SqlOutcome::Query(res)) => Ok(format!("{:?}", res.rows)),
        Ok(other) => Ok(format!("{other:?}")),
        Err(e) => Err((e.wire_code(), e.to_string())),
    }
}

const SETUP: [&str; 4] = [
    "CREATE TABLE t (id BIGINT PRIMARY KEY, n INTEGER, body TEXT)",
    "CREATE TABLE u (id BIGINT PRIMARY KEY, body TEXT)",
    "INSERT INTO t (id, n, body) VALUES (1, 10, 'a'), (2, 20, 'b'), (3, 30, 'c') USING OPERATION_ID 'op-t'",
    "INSERT INTO u (id, body) VALUES (1, 'x'), (2, 'y') USING OPERATION_ID 'op-u'",
];

const READ_T: &str = "SELECT id, n, body FROM t ORDER BY id";
const READ_U: &str = "SELECT id, body FROM u ORDER BY id";

fn seeded(label: &str) -> (EngineCore, CleanupGuard) {
    let (core, g) = new_core(label);
    for s in SETUP {
        auto(&core, "alice", s);
    }
    (core, g)
}

/// write txn 上の走査は可視ビットマップのキャッシュを使わず `full_scan` と表示される（V4。sql3776 と同じ正規化）。
fn norm(o: Obs) -> Obs {
    o.map(|x| x.replace("visible_bitmap_cache", "full_scan"))
}

fn in_tx_world(label: &str, ddls: &[&str], sql: &str) -> Obs {
    let (core, _g) = seeded(label);
    let mut s = ddl_session();
    let mut t = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut t, "BEGIN");
    for d in ddls {
        tx_ok(&core, &mut s, &mut t, d);
    }
    let r = tx_obs(&core, &mut s, &mut t, sql);
    let _ = tx(&core, "alice", &mut s, &mut t, "ROLLBACK");
    r
}

fn oracle_world(label: &str, ddls: &[&str], sql: &str) -> Obs {
    let (core, _g) = seeded(label);
    for d in ddls {
        auto(&core, "alice", d);
    }
    let mut s = ddl_session();
    let mut t = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut t, "BEGIN");
    let r = tx_obs(&core, &mut s, &mut t, sql);
    let _ = tx(&core, "alice", &mut s, &mut t, "ROLLBACK");
    r
}

fn agree(ddls: &[&str], sql: &str) -> Obs {
    let a = norm(in_tx_world("sql3777-tx", ddls, sql));
    let b = norm(oracle_world("sql3777-oracle", ddls, sql));
    assert_eq!(a, b, "{ddls:?} / {sql}");
    a
}

const ANALYZE: &str = "EXPLAIN (ANALYZE, TIMING OFF, SUMMARY OFF) ";
const UPD: &str = "UPDATE t SET body = u.body FROM u WHERE t.id = u.id";
const DEL: &str = "DELETE FROM t USING u WHERE t.id = u.id";
const UPD_RET: &str = "UPDATE t SET body = u.body FROM u WHERE t.id = u.id RETURNING t.id";
const DEL_RET: &str = "DELETE FROM t USING u WHERE t.id = u.id RETURNING t.id";

#[test]
fn every_form_agrees_with_the_committed_world_per_ddl() {
    let ddls: [&[&str]; 4] = [
        &["ALTER TABLE t ADD COLUMN extra TEXT"],
        &["CREATE TABLE u2 (id BIGINT PRIMARY KEY, extra TEXT)"],
        &["CREATE INDEX t_body ON t (body)"],
        &["CREATE INDEX t_body2 ON t (body)", "DROP INDEX t_body2"],
    ];
    for d in ddls {
        for stmt in [UPD, DEL, UPD_RET, DEL_RET] {
            for pre in ["EXPLAIN ", ANALYZE, "EXPLAIN (FORMAT JSON) "] {
                let r = agree(d, &format!("{pre}{stmt}"));
                assert!(r.is_ok(), "{d:?} {pre}{stmt}: {r:?}");
            }
        }
    }
}

#[test]
fn analyze_reports_actual_rows_as_absolute_values() {
    let add = ["ALTER TABLE t ADD COLUMN extra TEXT"];
    // `actual_rows` は RETURNING の可視行数（無ければ 0）。
    for (stmt, rows) in [(UPD, 0), (DEL, 0), (UPD_RET, 2), (DEL_RET, 2)] {
        let r = agree(&add, &format!("{ANALYZE}{stmt}")).expect("ok");
        assert!(r.contains(&format!("actual_rows: {rows}")), "{stmt}: {r}");
    }
}

#[test]
fn same_transaction_table_and_column_are_usable_on_both_sides() {
    let ddls = [
        "CREATE TABLE v (id BIGINT PRIMARY KEY, body TEXT)",
        "ALTER TABLE t ADD COLUMN extra TEXT",
    ];
    for sql in [
        "EXPLAIN UPDATE t SET extra = v.body FROM v WHERE t.id = v.id",
        "EXPLAIN DELETE FROM t USING v WHERE t.id = v.id AND t.extra IS NULL",
        "EXPLAIN UPDATE v SET body = t.extra FROM t WHERE t.id = v.id",
        "EXPLAIN DELETE FROM v USING t WHERE t.id = v.id",
    ] {
        assert!(agree(&ddls, sql).is_ok(), "{sql}");
    }
    // 同じ Tx で足した列を ANALYZE で書く。事後の状態は ROLLBACK の後に残らない。
    let (core, _g) = seeded("sql3777-new-col");
    let mut s = ddl_session();
    let mut t = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut t, "BEGIN");
    tx_ok(&core, &mut s, &mut t, "ALTER TABLE t ADD COLUMN extra TEXT");
    let r = tx_obs(
        &core,
        &mut s,
        &mut t,
        &format!("{ANALYZE}UPDATE t SET extra = u.body FROM u WHERE t.id = u.id RETURNING t.id"),
    )
    .expect("analyze");
    assert!(r.contains("actual_rows: 2"), "{r}");
    let inside = tx_obs(&core, &mut s, &mut t, "SELECT id, extra FROM t ORDER BY id").expect("ok");
    assert!(
        inside.contains("Text(\"x\")") && inside.contains("Text(\"y\")"),
        "{inside}"
    );
    tx_ok(&core, &mut s, &mut t, "ROLLBACK");
    assert_eq!(
        auto_obs(&core, "alice", "SELECT extra FROM t")
            .expect_err("no column")
            .0,
        "42703"
    );
}

#[test]
fn dropped_table_is_42p01_on_both_sides() {
    for sql in [
        "EXPLAIN UPDATE t SET body = u.body FROM u WHERE t.id = u.id",
        "EXPLAIN DELETE FROM t USING u WHERE t.id = u.id",
        "EXPLAIN DELETE FROM u USING t WHERE t.id = u.id",
    ] {
        let e = agree(&["DROP TABLE u"], sql).expect_err(sql);
        assert_eq!(e.0, "42P01", "{sql}");
    }
}

#[test]
fn plain_explain_writes_nothing_and_leaves_the_ledger_unused() {
    let (core, _g) = seeded("sql3777-nowrite");
    let before_t = auto_obs(&core, "alice", READ_T);
    let before_u = auto_obs(&core, "alice", READ_U);
    let mut s = ddl_session();
    let mut t = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut t, "BEGIN");
    tx_ok(&core, &mut s, &mut t, "ALTER TABLE t ADD COLUMN extra TEXT");
    for sql in [
        "EXPLAIN UPDATE t SET body = u.body FROM u WHERE t.id = u.id USING OPERATION_ID 'op-x'",
        "EXPLAIN DELETE FROM t USING u WHERE t.id = u.id USING OPERATION_ID 'op-y'",
    ] {
        assert!(tx_obs(&core, &mut s, &mut t, sql).is_ok(), "{sql}");
    }
    // 台帳を消費していないため、同じ ID の本実行が通る。
    tx_ok(
        &core,
        &mut s,
        &mut t,
        "UPDATE t SET body = u.body FROM u WHERE t.id = u.id USING OPERATION_ID 'op-x'",
    );
    tx_ok(&core, &mut s, &mut t, "ROLLBACK");
    assert_eq!(auto_obs(&core, "alice", READ_T), before_t);
    assert_eq!(auto_obs(&core, "alice", READ_U), before_u);
}

#[test]
fn analyze_effects_match_the_plain_statement_and_roll_back() {
    let ddl = "ALTER TABLE t ADD COLUMN extra TEXT";
    for stmt in [UPD, DEL] {
        let run = |sql: &str| {
            let (core, _g) = seeded("sql3777-eff");
            let mut s = ddl_session();
            let mut t = core.new_session_transaction();
            tx_ok(&core, &mut s, &mut t, "BEGIN");
            tx_ok(&core, &mut s, &mut t, ddl);
            tx_ok(&core, &mut s, &mut t, sql);
            let after = tx_obs(&core, &mut s, &mut t, READ_T);
            tx_ok(&core, &mut s, &mut t, "COMMIT");
            (after, auto_obs(&core, "alice", READ_T))
        };
        let plain = run(stmt);
        let analyzed = run(&format!("{ANALYZE}{stmt}"));
        assert_eq!(plain, analyzed, "{stmt}");
    }
    // DELETE の ANALYZE は COMMIT の後、id=3 の 1 行だけが残る。
    let (core, _g) = seeded("sql3777-eff-del");
    let mut s = ddl_session();
    let mut t = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut t, "BEGIN");
    tx_ok(&core, &mut s, &mut t, ddl);
    tx_ok(&core, &mut s, &mut t, &format!("{ANALYZE}{DEL}"));
    tx_ok(&core, &mut s, &mut t, "COMMIT");
    let rows = auto_obs(&core, "alice", READ_T).expect("ok");
    assert_eq!(rows.matches("SignedInteger").count(), 2, "{rows}");
    assert!(rows.contains("SignedInteger(3)"), "{rows}");
    // ROLLBACK の後に痕跡が残らない。
    let (core, _g) = seeded("sql3777-eff-rb");
    let before = auto_obs(&core, "alice", READ_T);
    let mut s = ddl_session();
    let mut t = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut t, "BEGIN");
    tx_ok(&core, &mut s, &mut t, ddl);
    tx_ok(&core, &mut s, &mut t, &format!("{ANALYZE}{DEL}"));
    tx_ok(&core, &mut s, &mut t, "ROLLBACK");
    assert_eq!(auto_obs(&core, "alice", READ_T), before);
}

// intentional: docs/design/explicit-transaction.md
#[test]
fn remaining_rejections_are_fixed_0a000_without_leaking() {
    let cases: [(&str, &[&str], &str, &str); 3] = [
        // intentional: docs/design/explicit-transaction.md
        (
            "removed",
            &["CREATE SEQUENCE q"],
            "ALTER TABLE t RENAME TO t_rn ;; ALTER TABLE t_rn RENAME TO t",
            "EXPLAIN UPDATE t SET body = u.body FROM u WHERE t.id = u.id",
        ),
        // intentional: docs/design/explicit-transaction.md
        (
            "schema-changed",
            &[],
            "CREATE SCHEMA s1 CREATE TABLE s1t (k INTEGER)",
            "EXPLAIN DELETE FROM t USING u WHERE t.id = u.id",
        ),
        // intentional: docs/design/explicit-transaction.md
        (
            "guarded-removed",
            &[],
            "ALTER TABLE t RENAME TO t_rn ;; ALTER TABLE t_rn RENAME TO t ;; CREATE ROLE rx",
            "EXPLAIN UPDATE t SET body = u.body FROM u WHERE t.id = u.id",
        ),
    ];
    for (label, setup, ddl, sql) in cases {
        let run = |seed_rows: bool| {
            let (core, _g) = new_core(&format!("sql3777-rej-{label}-{seed_rows}"));
            for s in SETUP.iter().take(2) {
                auto(&core, "alice", s);
            }
            if seed_rows {
                auto(
                    &core,
                    "bob",
                    "INSERT INTO t (id, n, body) VALUES (1, 1, 'bob') USING OPERATION_ID 'b1'",
                );
            }
            for q in setup {
                auto(&core, "alice", q);
            }
            let mut s = ddl_session();
            let mut t = core.new_session_transaction();
            tx_ok(&core, &mut s, &mut t, "BEGIN");
            tx_ok(&core, &mut s, &mut t, ddl);
            let e = tx(&core, "alice", &mut s, &mut t, sql).expect_err(label);
            assert_eq!(t.status(), TransactionStatus::Failed, "{label}");
            let _ = tx(&core, "alice", &mut s, &mut t, "ROLLBACK");
            (e.wire_code(), e.to_string())
        };
        let (code, msg) = run(false);
        assert_eq!(code, "0A000", "{label}: {msg}");
        assert_eq!((code, msg.clone()), run(true), "{label}");
        for needle in ["alice", "bob", "carol"] {
            assert!(!msg.contains(needle), "{label}: {msg}");
        }
    }
}

#[test]
fn uncommitted_state_is_invisible_to_other_sessions_and_tenants() {
    let (core, _g) = seeded("sql3777-vis");
    auto(
        &core,
        "bob",
        "INSERT INTO t (id, n, body) VALUES (1, 99, 'z') USING OPERATION_ID 'op-bob'",
    );
    let mut s = ddl_session();
    let mut t = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut t, "BEGIN");
    tx_ok(&core, &mut s, &mut t, "ALTER TABLE t ADD COLUMN extra TEXT");
    let r = tx_obs(
        &core,
        &mut s,
        &mut t,
        &format!("{ANALYZE}UPDATE t SET extra = u.body FROM u WHERE t.id = u.id RETURNING t.id"),
    )
    .expect("analyze");
    assert!(r.contains("actual_rows: 2"), "{r}");
    for tenant in ["alice", "bob", "carol"] {
        let e = auto_obs(&core, tenant, "SELECT extra FROM t").expect_err("not visible");
        assert_eq!(e.0, "42703", "{tenant}");
    }
    tx_ok(&core, &mut s, &mut t, "COMMIT");
    let alice = auto_obs(&core, "alice", "SELECT id, extra FROM t ORDER BY id").expect("ok");
    assert!(alice.contains("Text(\"x\")"), "{alice}");
    let bob = auto_obs(&core, "bob", "SELECT id, extra FROM t").expect("ok");
    assert!(!bob.contains("Text(\"x\")"), "{bob}");
}

#[test]
fn other_tenants_rows_do_not_change_alice_answers() {
    let sqls = [
        "EXPLAIN UPDATE t SET body = u.body FROM u WHERE t.id = u.id".to_string(),
        format!("{ANALYZE}{DEL}"),
    ];
    for sql in &sqls {
        let run = |others: bool| {
            let (core, _g) = seeded("sql3777-tenants");
            if others {
                for tenant in ["bob", "carol"] {
                    auto(
                        &core,
                        tenant,
                        &format!("INSERT INTO t (id, n, body) VALUES (1, 5, 'o') USING OPERATION_ID 'op-{tenant}'"),
                    );
                    auto(
                        &core,
                        tenant,
                        &format!("INSERT INTO u (id, body) VALUES (1, 'o') USING OPERATION_ID 'ou-{tenant}'"),
                    );
                }
            }
            let mut s = ddl_session();
            let mut t = core.new_session_transaction();
            tx_ok(&core, &mut s, &mut t, "BEGIN");
            tx_ok(&core, &mut s, &mut t, "ALTER TABLE t ADD COLUMN extra TEXT");
            let r = norm(tx_obs(&core, &mut s, &mut t, sql));
            let _ = tx(&core, "alice", &mut s, &mut t, "ROLLBACK");
            r
        };
        assert_eq!(run(false), run(true), "{sql}");
    }
}

#[test]
fn rollback_reuse_of_a_generation_does_not_leak_to_other_sessions() {
    let (core, _g) = seeded("sql3777-v4");
    let plan = "EXPLAIN UPDATE t SET extra = u.body FROM u WHERE t.id = u.id";
    for _ in 0..2 {
        let mut s = ddl_session();
        let mut t = core.new_session_transaction();
        tx_ok(&core, &mut s, &mut t, "BEGIN");
        tx_ok(&core, &mut s, &mut t, "ALTER TABLE t ADD COLUMN extra TEXT");
        assert!(tx_obs(&core, &mut s, &mut t, plan).is_ok());
        tx_ok(&core, &mut s, &mut t, "ROLLBACK");
        assert_eq!(auto_obs(&core, "alice", plan).expect_err(plan).0, "42703");
    }
}

#[test]
fn savepoint_rewind_and_restack_agree_with_the_committed_world() {
    let (core, _g) = seeded("sql3777-sp");
    let q = "EXPLAIN UPDATE t SET extra = u.body FROM u WHERE t.id = u.id";
    let mut s = ddl_session();
    let mut t = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut t, "BEGIN");
    tx_ok(&core, &mut s, &mut t, "SAVEPOINT before");
    tx_ok(&core, &mut s, &mut t, "ALTER TABLE t ADD COLUMN extra TEXT");
    tx_ok(&core, &mut s, &mut t, "SAVEPOINT after");
    assert!(tx_obs(&core, &mut s, &mut t, q).is_ok());
    tx_ok(&core, &mut s, &mut t, "ROLLBACK TO after");
    assert!(tx_obs(&core, &mut s, &mut t, q).is_ok());
    tx_ok(&core, &mut s, &mut t, "ROLLBACK TO before");
    assert_eq!(
        tx_obs(&core, &mut s, &mut t, q).expect_err("gone").0,
        "42703"
    );
    tx_ok(&core, &mut s, &mut t, "ROLLBACK TO before");
    tx_ok(&core, &mut s, &mut t, "ALTER TABLE t ADD COLUMN extra TEXT");
    assert!(tx_obs(&core, &mut s, &mut t, q).is_ok());
    tx_ok(&core, &mut s, &mut t, "COMMIT");
    assert!(auto_obs(&core, "alice", q).is_ok());
}

#[test]
fn expired_deadline_on_analyze_leaves_no_partial_effect() {
    let (core, _g) = seeded("sql3777-cancel");
    let mut s = ddl_session();
    let mut t = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut t, "BEGIN");
    tx_ok(&core, &mut s, &mut t, "ALTER TABLE t ADD COLUMN extra TEXT");
    tx_ok(&core, &mut s, &mut t, "SAVEPOINT sp");
    let before = tx_obs(&core, &mut s, &mut t, READ_T);
    let r = {
        let _g = DeadlineScope::install(StatementDeadline::at(std::time::Instant::now()));
        tx_obs(&core, &mut s, &mut t, &format!("{ANALYZE}{DEL}"))
    };
    assert_eq!(r.expect_err("deadline").0, "57014");
    assert_eq!(t.status(), TransactionStatus::Failed);
    tx_ok(&core, &mut s, &mut t, "ROLLBACK TO sp");
    assert_eq!(t.status(), TransactionStatus::InTransaction);
    assert_eq!(tx_obs(&core, &mut s, &mut t, READ_T), before);
    tx_ok(&core, &mut s, &mut t, "ROLLBACK");
}
