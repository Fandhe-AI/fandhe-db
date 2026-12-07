//! 権限の DDL を積んだ明示 Tx の後続文が、ACL ゲートの読み取り元の整理（Issue #3752。SQL-80・SQL-40 のポインタ。
//! 設計記録: `docs/design/explicit-transaction.md`「#3752 の実装記録」）の後も、従来どおり固定文言の `0A000` になる
//! ことの結合テスト。簡易クエリ・拡張クエリの Execute・COPY の入口と、巻き戻し・他テナントの有無での一致を固定する。

use std::sync::Arc;

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::mode::SessionState;
use engine::sql::transaction::{SessionTransaction, TransactionStatus};
use engine::storage::{Storage, Visibility};

use crate::temp_db;
use temp_db::{unique_db_path, CleanupGuard};

const FIXED: &str = "this statement is not supported after privilege, policy, role or trigger DDL inside a transaction block yet";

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

const FOLLOWERS: &[&str] = &[
    "SELECT a FROM docs",
    "INSERT INTO docs (a) VALUES ('x')",
    "UPDATE docs SET a = 'y'",
    "DELETE FROM docs",
    "EXPLAIN SELECT a FROM docs",
    "COPY docs TO STDOUT",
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

fn assert_fixed(r: Result<(), engine::sql::allowlist::SqlSurfaceError>, what: &str) -> String {
    let e = r.expect_err(&format!("{what} must be rejected"));
    assert_eq!(e.wire_code(), "0A000", "{what}");
    let msg = e.to_string();
    assert!(msg.contains(FIXED), "{what}: {msg}");
    assert!(
        !msg.contains("docs") && !msg.contains("bob"),
        "{what}: {msg}"
    );
    msg
}

/// 権限の DDL の後の SELECT・DML・EXPLAIN・COPY（簡易クエリ・COPY の入口）は固定文言の `0A000`。
// tracked: #3713
// intentional: docs/design/explicit-transaction.md
// 根拠の節: 「#3752 の実装記録」
#[test]
fn followers_after_privilege_ddl_stay_fixed_for_simple_query_and_copy() {
    let (core, _g) = fixture("sql3752_followers", false);
    // SCHEMA の USAGE だけの DDL は簡易クエリ・COPY を受理する（`sql4039_oracle`）。
    for ddl in DDLS.iter().filter(|d| !d.contains("ON SCHEMA")) {
        for f in FOLLOWERS {
            let mut s = alice();
            let mut txn = core.new_session_transaction();
            tx_ok(&core, &mut s, &mut txn, "BEGIN");
            tx_ok(&core, &mut s, &mut txn, ddl);
            assert_fixed(follow(&core, &mut s, &mut txn, f), &format!("{ddl} / {f}"));
            if !f.starts_with("COPY") {
                assert_eq!(txn.status(), TransactionStatus::Failed, "{ddl} / {f}");
            }
            let _ = tx(&core, &mut s, &mut txn, "ROLLBACK");
        }
    }
}

/// 拡張クエリの Execute も固定文言の `0A000`（SCHEMA の USAGE の DDL の後は受理する。`sql4040_oracle`）。
// tracked: #3713
// intentional: docs/design/explicit-transaction.md
// 根拠の節: 「#3752 の実装記録」
#[test]
fn extended_execute_after_privilege_ddl_stays_fixed() {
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
            assert_fixed(r, &format!("{ddl} / {sql}"));
            let _ = tx(&core, &mut s, &mut txn, "ROLLBACK");
        }
    }
}

/// COMMIT・ROLLBACK・SAVEPOINT の前後の `ROLLBACK TO`・戻した後の積み直しの後の結果。
/// Tx の中は印が残る間だけ `0A000`、Tx の後の autocommit は確定した内容で通る。
// tracked: #3713
// intentional: docs/design/explicit-transaction.md
// 根拠の節: 「#3752 の実装記録」
#[test]
fn rewinds_keep_the_rejection_inside_and_the_commit_result_outside() {
    let (core, _g) = fixture("sql3752_rewind", false);
    let grant = "GRANT SELECT ON docs TO bob";
    let select = "SELECT a FROM docs";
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
    assert_fixed(tx(&core, &mut s, &mut txn, select), "in-txn");
    tx_ok(&core, &mut s, &mut txn, "ROLLBACK");
    assert_eq!(auto(&core), Err("42501"));
    // DDL の前の SAVEPOINT への ROLLBACK TO の後は通り、積み直すと再び拒否。COMMIT で確定。
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    tx_ok(&core, &mut s, &mut txn, "SAVEPOINT sp");
    tx_ok(&core, &mut s, &mut txn, grant);
    tx_ok(&core, &mut s, &mut txn, "ROLLBACK TO sp");
    tx_ok(&core, &mut s, &mut txn, select);
    tx_ok(&core, &mut s, &mut txn, grant);
    assert_fixed(tx(&core, &mut s, &mut txn, select), "restacked");
    tx_ok(&core, &mut s, &mut txn, "ROLLBACK");
    assert_eq!(auto(&core), Err("42501"));
    // DDL の後の SAVEPOINT への ROLLBACK TO は前の DDL の印が残るので拒否のまま。COMMIT で前の DDL だけ確定。
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    tx_ok(&core, &mut s, &mut txn, grant);
    tx_ok(&core, &mut s, &mut txn, "SAVEPOINT sp");
    tx_ok(&core, &mut s, &mut txn, "GRANT SELECT ON docs TO alice");
    tx_ok(&core, &mut s, &mut txn, "ROLLBACK TO sp");
    assert_fixed(tx(&core, &mut s, &mut txn, select), "after rollback to");
    tx_ok(&core, &mut s, &mut txn, "ROLLBACK");
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    tx_ok(&core, &mut s, &mut txn, grant);
    tx_ok(&core, &mut s, &mut txn, "COMMIT");
    assert_eq!(auto(&core), Ok(()));
    revoke(&core);
    assert_eq!(auto(&core), Err("42501"));
}

/// 他テナントの有無で、alice の後続文の応答（SQLSTATE・文言）が変わらない。
// tracked: #3713
// intentional: docs/design/explicit-transaction.md
// 根拠の節: 「#3752 の実装記録」
#[test]
fn responses_do_not_depend_on_other_tenants() {
    let (solo, _g1) = fixture("sql3752_solo", false);
    let (multi, _g2) = fixture("sql3752_multi", true);
    for f in FOLLOWERS {
        let mut msgs = Vec::new();
        for core in [&solo, &multi] {
            let mut s = alice();
            let mut txn = core.new_session_transaction();
            tx_ok(core, &mut s, &mut txn, "BEGIN");
            tx_ok(core, &mut s, &mut txn, "GRANT SELECT ON docs TO bob");
            msgs.push(assert_fixed(follow(core, &mut s, &mut txn, f), f));
            let _ = tx(core, &mut s, &mut txn, "ROLLBACK");
        }
        assert_eq!(msgs[0], msgs[1], "{f}");
    }
}
