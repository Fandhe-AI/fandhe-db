//! Tx の guarded の印を DDL の種別ごとに分けても、受理・拒否の範囲が変わらないことの結合テスト
//! （Issue #3727。SQL-80 のポインタ。設計記録: `docs/design/explicit-transaction.md`「#3727 の実装記録」）。
//!
//! どの種別の DDL を積んでも、DDL・Tx 制御・`SET`/`SHOW` 以外の後続文は同じ固定文言の `0A000` になる。
//! `ROLLBACK TO` は savepoint の時点の集合へ戻す。種別の分類そのものは `core/txn_security_ddl_tests.rs` が固定する。

use std::sync::Arc;

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::mode::SessionState;
use engine::sql::transaction::{SessionTransaction, TransactionStatus};
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::temp_db;
use temp_db::{unique_db_path, CleanupGuard};

const TENANT: &str = "t1";

const FIXED: &str = "this statement is not supported after privilege, policy, role or trigger DDL inside a transaction block yet";

fn ctx() -> PolicyContext {
    PolicyContext::with_visibilities(TENANT, [Visibility::Public, Visibility::Private])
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

fn fixture(label: &str) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(label);
    let guard = CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    let mut op = operator();
    for sql in ["CREATE ROLE alice", "CREATE ROLE bob", "CREATE ROLE carol"] {
        core.execute_sql_in_session(&ctx(), &mut op, sql)
            .expect("create role");
    }
    let mut a = alice();
    for sql in [
        "CREATE TABLE docs (a TEXT)",
        "CREATE SCHEMA sa",
        "CREATE TABLE sa.t (a TEXT)",
        "CREATE FUNCTION trg() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END $$",
        "CREATE FUNCTION trg2() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END $$",
        "CREATE TRIGGER g BEFORE INSERT ON sa.t FOR EACH ROW EXECUTE FUNCTION trg()",
    ] {
        if let Err(e) = core.execute_sql_in_session(&ctx(), &mut a, sql) {
            panic!("{sql}: {} {e}", e.wire_code());
        }
    }
    (core, guard)
}

fn tx<'a>(
    core: &'a EngineCore,
    s: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> Result<SqlOutcome, SqlSurfaceError> {
    core.execute_sql_in_txn(&ctx(), s, txn, sql)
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

/// 未結線の種別ごとの代表の DDL（束縛ロール alice で通る形。結線済みの `Policy` は含めない）。
const KINDS: &[(&str, &str)] = &[
    ("privilege", "GRANT SELECT ON docs TO bob"),
    ("role-membership", "GRANT bob TO carol"),
    ("role", "CREATE ROLE dave"),
    ("owner", "ALTER TABLE docs OWNER TO bob"),
    ("trigger", "DROP TRIGGER g ON sa.t"),
    ("function", "DROP FUNCTION trg2"),
];

/// 受理しない後続文。
const FOLLOWERS: &[&str] = &[
    "SELECT a FROM docs",
    "INSERT INTO docs (a) VALUES ('x')",
    "UPDATE docs SET a = 'y'",
    "DELETE FROM docs",
    "EXPLAIN SELECT a FROM docs",
    "SET ROLE bob",
    "DECLARE c CURSOR FOR SELECT a FROM docs",
];

/// どの種別の印でも、後続文は同じ固定文言の `0A000` になり（名前を含まない）、Tx は `Failed` になる。
/// 対照として、DDL と `SET`/`SHOW` は通る（権限・ロール・所有者の印だけは読み取り・書き込みも通る）。
// tracked: #3713
// intentional: docs/design/explicit-transaction.md
// 根拠の節: 「#3727 の実装記録」
#[test]
fn followers_are_rejected_with_a_fixed_message_for_every_kind() {
    let (core, _g) = fixture("sql3727_followers");
    for (kind, ddl) in KINDS {
        for follower in FOLLOWERS {
            let mut s = alice();
            let mut txn = core.new_session_transaction();
            tx_ok(&core, &mut s, &mut txn, "BEGIN");
            tx_ok(&core, &mut s, &mut txn, ddl);
            // 権限・ロール・所有者だけの Tx の読み取り・書き込みは受理する（Issue #4151・#4152・#4154）。
            if ["privilege", "role-membership", "role", "owner"].contains(kind)
                && [
                    "SELECT a FROM docs",
                    "EXPLAIN SELECT a FROM docs",
                    "INSERT INTO docs (a) VALUES ('x')",
                    "UPDATE docs SET a = 'y'",
                    "DELETE FROM docs",
                ]
                .contains(follower)
            {
                tx_ok(&core, &mut s, &mut txn, follower);
                tx_ok(&core, &mut s, &mut txn, "ROLLBACK");
                continue;
            }
            let e = tx(&core, &mut s, &mut txn, follower)
                .expect_err(&format!("{kind}: {follower} must be rejected"));
            assert_eq!(e.wire_code(), "0A000", "{kind}: {follower}");
            let msg = e.to_string();
            assert!(msg.contains(FIXED), "{kind}: {follower}: {msg}");
            assert!(
                !msg.contains("docs") && !msg.contains("bob"),
                "{kind}: {follower}: {msg}"
            );
            assert_eq!(
                txn.status(),
                TransactionStatus::Failed,
                "{kind}: {follower}"
            );
            tx_ok(&core, &mut s, &mut txn, "ROLLBACK");
        }
        let mut s = alice();
        let mut txn = core.new_session_transaction();
        tx_ok(&core, &mut s, &mut txn, "BEGIN");
        tx_ok(&core, &mut s, &mut txn, ddl);
        tx_ok(&core, &mut s, &mut txn, "SET TIME ZONE 'UTC'");
        tx_ok(&core, &mut s, &mut txn, "CREATE TABLE ctl (a TEXT)");
        tx_ok(&core, &mut s, &mut txn, "ROLLBACK");
    }
}

/// `ROLLBACK TO` は savepoint の時点の集合へ戻す。前の種別が残る間は拒否が残り、残らなければ通る。
// tracked: #3713
// intentional: docs/design/explicit-transaction.md
// 根拠の節: 「#3727 の実装記録」
#[test]
fn rollback_to_returns_to_the_savepoint_set() {
    let (core, _g) = fixture("sql3727_rollback_to");
    let role = "CREATE ROLE dave";
    let policy = "CREATE POLICY p ON docs FOR SELECT USING (a = 'x')";
    let trigger = "DROP TRIGGER g ON sa.t";
    // (savepoint より前の DDL, 後の DDL, 戻した後に SELECT が通るか)
    let cases: [(&[&str], &[&str], bool); 4] = [
        (&[], &[role], true),
        (&[role], &[policy], true),
        (&[role], &[], true),
        (&[trigger], &[role], false),
    ];
    for (before, after, passes) in cases {
        let mut s = alice();
        let mut txn = core.new_session_transaction();
        tx_ok(&core, &mut s, &mut txn, "BEGIN");
        for sql in before {
            tx_ok(&core, &mut s, &mut txn, sql);
        }
        tx_ok(&core, &mut s, &mut txn, "SAVEPOINT sp");
        for sql in after {
            tx_ok(&core, &mut s, &mut txn, sql);
        }
        tx_ok(&core, &mut s, &mut txn, "ROLLBACK TO sp");
        let r = tx(&core, &mut s, &mut txn, "SELECT a FROM docs");
        match (passes, r) {
            (true, Ok(_)) => {}
            (false, Err(e)) => {
                assert_eq!(e.wire_code(), "0A000", "{before:?} {after:?}");
                assert!(e.to_string().contains(FIXED));
            }
            (p, r) => panic!("{before:?} {after:?}: passes={p} got {r:?}"),
        }
    }
}

/// 版が一致する拡張クエリ（Parse → Bind → Execute）の Execute も、印が立っている間は固定文言の `0A000`。
// tracked: #3696, #3713
// intentional: docs/design/explicit-transaction.md
// 根拠の節: 「#3727 の実装記録」
#[test]
fn matching_extended_execute_is_rejected_with_the_fixed_message() {
    let (core, _g) = fixture("sql3727_extended");
    for (kind, ddl) in [
        ("trigger", "DROP TRIGGER g ON sa.t"),
        ("function", "DROP FUNCTION trg2"),
    ] {
        let mut s = operator();
        let mut txn = core.new_session_transaction();
        tx_ok(&core, &mut s, &mut txn, "BEGIN");
        tx_ok(&core, &mut s, &mut txn, ddl);
        let prepared = Arc::new(
            core.parse_sql_prepared_with_declared_in_txn(&s, &txn, "SELECT a FROM docs", &[])
                .unwrap_or_else(|e| panic!("{kind}: parse {e:?}")),
        );
        let refreshed = core
            .refresh_prepared_in_txn(&s, &txn, &prepared)
            .unwrap_or_else(|e| panic!("{kind}: refresh {e:?}"));
        let parsed = core
            .bind_refreshed_in_txn(&s, &txn, &refreshed, &[])
            .unwrap_or_else(|e| panic!("{kind}: bind {e:?}"));
        let e = core
            .execute_prepared_in_txn(&ctx(), &mut s, &mut txn, &refreshed, &parsed)
            .expect_err(&format!("{kind}: execute must be rejected"));
        assert_eq!(e.wire_code(), "0A000", "{kind}");
        assert!(e.to_string().contains(FIXED), "{kind}: {e}");
        let _ = tx(&core, &mut s, &mut txn, "ROLLBACK");
    }
}
