//! 権限の DDL を積んだ明示 Tx の後続文の結合テスト（Issue #3752・#4151・#4152。SQL-80・SQL-40 のポインタ。設計記録:
//! `docs/design/explicit-transaction.md`「#3752 の実装記録」「#4151 の実装記録」「#4152 の実装記録」）。読み取り系
//! （SELECT・EXPLAIN・COPY TO）と書き込み系（INSERT・UPDATE・DELETE・COPY FROM）を受理する。簡易クエリ・拡張クエリの
//! Execute・COPY の入口と、巻き戻し・他テナントの有無での一致を固定する。

use std::sync::Arc;

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::mode::SessionState;
use engine::sql::transaction::SessionTransaction;
use engine::storage::{Storage, Visibility};

use crate::temp_db;
use temp_db::{unique_db_path, CleanupGuard};

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn operator() -> SessionState {
    let mut s = SessionState::default();
    s.allow_ddl();
    s
}

/// ロール alice（ID 1）を束縛した運用者権限つきセッション。
fn alice() -> SessionState {
    let mut s = operator();
    s.bind_role_ids(1, 1);
    s
}

/// `t1` に alice・bob と表 `docs`・SCHEMA `s`・SEQUENCE `q`・関数 `fn1`。`extra` なら他テナントにもロールと SCHEMA を足す。
fn fixture(label: &str, extra: bool) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(label);
    let guard = CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    let mut op = operator();
    for sql in ["CREATE ROLE alice", "CREATE ROLE bob"] {
        core.execute_sql_in_session(&ctx("t1"), &mut op, sql)
            .expect("create role");
    }
    let mut a = alice();
    for sql in [
        "CREATE TABLE docs (a TEXT)",
        "CREATE SCHEMA s",
        "CREATE TABLE s.t (a TEXT)",
        "CREATE SEQUENCE q",
        "CREATE FUNCTION fn1() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END $$",
    ] {
        if let Err(e) = core.execute_sql_in_session(&ctx("t1"), &mut a, sql) {
            panic!("{sql}: {} {e}", e.wire_code());
        }
    }
    if extra {
        for t in ["t2", "t3"] {
            let mut o = operator();
            for sql in ["CREATE ROLE bob", "CREATE SCHEMA s"] {
                core.execute_sql_in_session(&ctx(t), &mut o, sql)
                    .expect("other tenant");
            }
        }
    }
    (core, guard)
}

fn tx<'a>(
    core: &'a EngineCore,
    s: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> Result<(), engine::sql::allowlist::SqlSurfaceError> {
    core.execute_sql_in_txn(&ctx("t1"), s, txn, sql).map(|_| ())
}

fn tx_ok<'a>(
    core: &'a EngineCore,
    s: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) {
    if let Err(e) = tx(core, s, txn, sql) {
        panic!("{sql} must succeed: {} {e}", e.wire_code());
    }
}

/// 権限の DDL（表・列・SCHEMA・SEQUENCE・関数・既定権限）。
const DDLS: &[&str] = &[
    "GRANT SELECT ON docs TO bob",
    "GRANT SELECT (a) ON docs TO bob",
    "GRANT USAGE ON SCHEMA s TO bob",
    "GRANT USAGE ON SEQUENCE q TO bob",
    "REVOKE EXECUTE ON FUNCTION fn1 FROM PUBLIC",
    "ALTER DEFAULT PRIVILEGES GRANT SELECT ON TABLES TO bob",
];

/// 受理する読み取り系の後続文（Issue #4151）。
const READS: &[&str] = &[
    "SELECT a FROM docs",
    "EXPLAIN SELECT a FROM docs",
    "COPY docs TO STDOUT",
];

/// 受理する書き込み系の後続文（Issue #4152）。
const WRITES: &[&str] = &[
    "INSERT INTO docs (a) VALUES ('x')",
    "UPDATE docs SET a = 'y'",
    "DELETE FROM docs",
    "COPY docs FROM STDIN",
];

fn follow<'a>(
    core: &'a EngineCore,
    s: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> Result<(), engine::sql::allowlist::SqlSurfaceError> {
    if sql.starts_with("COPY") {
        core.begin_copy_in_txn(&ctx("t1"), s, txn, sql).map(|_| ())
    } else {
        tx(core, s, txn, sql)
    }
}

/// 権限の DDL の後の SELECT・EXPLAIN・COPY TO（簡易クエリ・COPY の入口）は受理する（Issue #4151）。
#[test]
fn reads_after_privilege_ddl_are_accepted_for_simple_query_and_copy() {
    let (core, _g) = fixture("sql3752_reads", false);
    for ddl in DDLS {
        for f in READS {
            let mut s = alice();
            let mut txn = core.new_session_transaction();
            tx_ok(&core, &mut s, &mut txn, "BEGIN");
            tx_ok(&core, &mut s, &mut txn, ddl);
            if let Err(e) = follow(&core, &mut s, &mut txn, f) {
                panic!("{ddl} / {f} must succeed: {} {e}", e.wire_code());
            }
            let _ = tx(&core, &mut s, &mut txn, "ROLLBACK");
        }
    }
}

/// 権限の DDL の後の DML・`COPY FROM`（簡易クエリ・COPY の入口）は受理する（Issue #4152）。
#[test]
fn writes_after_privilege_ddl_are_accepted_for_simple_query_and_copy() {
    let (core, _g) = fixture("sql3752_followers", false);
    for ddl in DDLS.iter().filter(|d| !d.contains("ON SCHEMA")) {
        for f in WRITES {
            let mut s = alice();
            let mut txn = core.new_session_transaction();
            tx_ok(&core, &mut s, &mut txn, "BEGIN");
            tx_ok(&core, &mut s, &mut txn, ddl);
            if let Err(e) = follow(&core, &mut s, &mut txn, f) {
                panic!("{ddl} / {f} must succeed: {} {e}", e.wire_code());
            }
            let _ = tx(&core, &mut s, &mut txn, "ROLLBACK");
        }
    }
}

/// 拡張クエリの Execute は、読み取り・書き込みとも受理する（Issue #4152。`sql4040_oracle` と同じ形）。
#[test]
fn extended_execute_after_privilege_ddl_accepts_reads_and_writes() {
    let (core, _g) = fixture("sql3752_extended", false);
    for ddl in DDLS.iter().filter(|d| !d.contains("ON SCHEMA")) {
        for sql in [
            "SELECT a FROM docs",
            "INSERT INTO docs (a) VALUES ('x')",
            "EXPLAIN SELECT a FROM docs",
        ] {
            let mut s = alice();
            assert!(s.bind_resolution_tenant("t1"));
            let mut txn = core.new_session_transaction();
            tx_ok(&core, &mut s, &mut txn, "BEGIN");
            tx_ok(&core, &mut s, &mut txn, ddl);
            let prepared = Arc::new(
                core.parse_sql_prepared_with_declared_in_txn(&s, &txn, sql, &[])
                    .unwrap_or_else(|e| panic!("{ddl} / {sql}: parse {e:?}")),
            );
            let refreshed = core
                .refresh_prepared_in_txn(&s, &txn, &prepared)
                .unwrap_or_else(|e| panic!("{ddl} / {sql}: refresh {e:?}"));
            let parsed = core
                .bind_refreshed_in_txn(&s, &txn, &refreshed, &[])
                .unwrap_or_else(|e| panic!("{ddl} / {sql}: bind {e:?}"));
            let r = core
                .execute_prepared_in_txn(&ctx("t1"), &mut s, &mut txn, &refreshed, &parsed)
                .map(|_| ());
            if let Err(e) = r {
                panic!("{ddl} / {sql} must succeed: {} {e}", e.wire_code());
            }
            let _ = tx(&core, &mut s, &mut txn, "ROLLBACK");
        }
    }
}

/// COMMIT・ROLLBACK・SAVEPOINT の前後の `ROLLBACK TO`・戻した後の積み直しの後の結果。
/// Tx の中は読み取り・書き込みとも受理し、Tx の後の autocommit は確定した内容で通る。
#[test]
fn rewinds_keep_the_commit_result_outside() {
    let (core, _g) = fixture("sql3752_rewind", false);
    let grant = "GRANT SELECT ON docs TO bob";
    let select = "SELECT a FROM docs";
    let write = "INSERT INTO docs (a) VALUES ('x')";
    let auto = |core: &EngineCore| {
        let mut bob = SessionState::default();
        bob.bind_role_ids(2, 2);
        core.execute_sql_in_session(&ctx("t1"), &mut bob, select)
            .map(|_| ())
            .map_err(|e| e.wire_code())
    };
    let revoke = |core: &EngineCore| {
        let mut a = alice();
        core.execute_sql_in_session(&ctx("t1"), &mut a, "REVOKE SELECT ON docs FROM bob")
            .expect("revoke");
    };
    let mut s = alice();
    // ROLLBACK
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    tx_ok(&core, &mut s, &mut txn, grant);
    tx_ok(&core, &mut s, &mut txn, select);
    tx_ok(&core, &mut s, &mut txn, write);
    tx_ok(&core, &mut s, &mut txn, "ROLLBACK");
    assert_eq!(auto(&core), Err("42501"));
    // DDL の前の SAVEPOINT への ROLLBACK TO の後も、積み直した後も通る。
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    tx_ok(&core, &mut s, &mut txn, "SAVEPOINT sp");
    tx_ok(&core, &mut s, &mut txn, grant);
    tx_ok(&core, &mut s, &mut txn, "ROLLBACK TO sp");
    tx_ok(&core, &mut s, &mut txn, select);
    tx_ok(&core, &mut s, &mut txn, grant);
    tx_ok(&core, &mut s, &mut txn, select);
    tx_ok(&core, &mut s, &mut txn, write);
    tx_ok(&core, &mut s, &mut txn, "ROLLBACK");
    assert_eq!(auto(&core), Err("42501"));
    // DDL の後の SAVEPOINT への ROLLBACK TO の後も通る。COMMIT で前の DDL だけ確定。
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    tx_ok(&core, &mut s, &mut txn, grant);
    tx_ok(&core, &mut s, &mut txn, "SAVEPOINT sp");
    tx_ok(&core, &mut s, &mut txn, "GRANT SELECT ON docs TO alice");
    tx_ok(&core, &mut s, &mut txn, "ROLLBACK TO sp");
    tx_ok(&core, &mut s, &mut txn, select);
    tx_ok(&core, &mut s, &mut txn, write);
    tx_ok(&core, &mut s, &mut txn, "ROLLBACK");
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    tx_ok(&core, &mut s, &mut txn, grant);
    tx_ok(&core, &mut s, &mut txn, "COMMIT");
    assert_eq!(auto(&core), Ok(()));
    revoke(&core);
    assert_eq!(auto(&core), Err("42501"));
}

/// 他テナントの有無で、alice の後続文の応答（成否）が変わらない。
#[test]
fn responses_do_not_depend_on_other_tenants() {
    let (solo, _g1) = fixture("sql3752_solo", false);
    let (multi, _g2) = fixture("sql3752_multi", true);
    for f in READS.iter().chain(WRITES) {
        let mut msgs = Vec::new();
        for core in [&solo, &multi] {
            let mut s = alice();
            let mut txn = core.new_session_transaction();
            tx_ok(core, &mut s, &mut txn, "BEGIN");
            tx_ok(core, &mut s, &mut txn, "GRANT SELECT ON docs TO bob");
            let r = follow(core, &mut s, &mut txn, f);
            msgs.push(r.map_err(|e| format!("{}|{e}", e.wire_code())));
            let _ = tx(core, &mut s, &mut txn, "ROLLBACK");
        }
        assert_eq!(msgs[0], msgs[1], "{f}");
        assert!(msgs[0].is_ok(), "{f}: {:?}", msgs[0]);
    }
}
