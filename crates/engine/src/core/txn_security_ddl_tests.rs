//! 明示 Tx の guarded の印の種別の分類を、実 SQL で固定する単体テスト（SQL-80・Issue #3727）。
//!
//! 後続の子が種別ごとに後続文を受理するとき、分類の誤りは fail-open になる。受理・拒否は和でしか観測できないため、
//! 積んだ後の集合（`SessionTransaction::guarded_marks`）を直接読んで期待と一致させる。

use super::EngineCore;
use crate::kernel::CpuScalarProvider;
use crate::policy::PolicyContext;
use crate::sql::mode::SessionState;
use crate::sql::transaction::{GuardedKind, GuardedMarks};
use crate::storage::{Storage, Visibility};
use crate::test_util::temp_db::{unique_db_path, CleanupGuard};

use GuardedKind::{Function, Owner, Policy, Privilege, Role, SchemaUsage, Trigger};

const TENANT: &str = "t1";

fn ctx() -> PolicyContext {
    PolicyContext::with_visibilities(TENANT, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

/// 運用者権限（`--ddl-allowed-users`）を持つ未束縛セッション。
fn operator() -> SessionState {
    let mut s = SessionState::default();
    s.allow_ddl();
    s
}

/// ロール alice（最初に作るので ID は 1）を束縛した運用者権限つきセッション。
fn alice() -> SessionState {
    let mut s = operator();
    s.bind_role_ids(1, 1);
    s
}

fn marks(kinds: &[GuardedKind]) -> GuardedMarks {
    let mut m = GuardedMarks::default();
    for k in kinds {
        m.insert(*k);
    }
    m
}

/// ロール・表・ポリシー・権限・SCHEMA 配下のトリガと関数を用意した DB。
fn fixture() -> (EngineCore, CleanupGuard) {
    let path = unique_db_path("txn_guarded_kinds");
    let guard = CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    let mut op = operator();
    for sql in [
        "CREATE ROLE alice",
        "CREATE ROLE bob",
        "CREATE ROLE carol",
        "CREATE ROLE tmp",
    ] {
        core.execute_sql_in_session(&ctx(), &mut op, sql)
            .expect("create role");
    }
    let mut op = alice();
    for sql in [
        "CREATE TABLE docs (a TEXT)",
        "GRANT SELECT ON docs TO bob",
        "GRANT bob TO alice",
        "CREATE POLICY p ON docs FOR SELECT USING (a = 'x')",
        "CREATE SCHEMA sa",
        "CREATE TABLE sa.t (a TEXT)",
        "CREATE FUNCTION trg() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END $$",
        "CREATE FUNCTION trg2() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END $$",
        "CREATE TRIGGER g BEFORE INSERT ON sa.t FOR EACH ROW EXECUTE FUNCTION trg()",
    ] {
        if let Err(e) = core.execute_sql_in_session(&ctx(), &mut op, sql) {
            panic!("{sql} must succeed: {} {e}", e.wire_code());
        }
    }
    (core, guard)
}

/// 文ごとに、積んだ後の集合が期待と一致する（各文は別の Tx で積み、ROLLBACK で捨てる）。
#[test]
fn statements_set_the_expected_guarded_kinds() {
    let (core, _guard) = fixture();
    let cases: &[(&str, GuardedMarks)] = &[
        ("GRANT SELECT ON docs TO carol", marks(&[Privilege])),
        ("REVOKE SELECT ON docs FROM bob", marks(&[Privilege])),
        (
            "ALTER DEFAULT PRIVILEGES GRANT SELECT ON TABLES TO bob",
            marks(&[Privilege]),
        ),
        // SCHEMA の USAGE だけの形は `SchemaUsage`。それ以外の権限形は `Privilege`（Issue #4039）。
        ("GRANT USAGE ON SCHEMA sa TO carol", marks(&[SchemaUsage])),
        ("GRANT USAGE ON SCHEMA sa TO PUBLIC", marks(&[SchemaUsage])),
        (
            "GRANT USAGE ON SCHEMA sa TO carol WITH GRANT OPTION",
            marks(&[Privilege]),
        ),
        ("GRANT CREATE ON SCHEMA sa TO carol", marks(&[Privilege])),
        ("GRANT ALL ON SCHEMA sa TO carol", marks(&[Privilege])),
        (
            "GRANT SELECT ON ALL TABLES IN SCHEMA sa TO carol",
            marks(&[Privilege]),
        ),
        ("GRANT bob TO carol", marks(&[Role])),
        ("REVOKE bob FROM alice", marks(&[Role])),
        ("CREATE ROLE dave", marks(&[Role])),
        ("ALTER ROLE bob LOGIN", marks(&[Role])),
        ("DROP ROLE tmp", marks(&[Role])),
        ("ALTER TABLE docs OWNER TO bob", marks(&[Owner])),
        (
            "CREATE POLICY p2 ON docs FOR SELECT USING (a = 'y')",
            marks(&[Policy]),
        ),
        (
            "ALTER POLICY p ON docs USING (a IS NOT NULL)",
            marks(&[Policy]),
        ),
        ("DROP POLICY p ON docs", marks(&[Policy])),
        (
            "ALTER TABLE docs ENABLE ROW LEVEL SECURITY",
            marks(&[Policy]),
        ),
        (
            "ALTER TABLE docs FORCE ROW LEVEL SECURITY",
            marks(&[Policy]),
        ),
        (
            "CREATE TRIGGER g2 BEFORE INSERT ON sa.t FOR EACH ROW EXECUTE FUNCTION trg2()",
            marks(&[Trigger]),
        ),
        ("DROP TRIGGER g ON sa.t", marks(&[Trigger])),
        ("DROP FUNCTION trg2", marks(&[Function])),
        // 印を立てない文・何も変えない no-op は空。
        (
            "CREATE FUNCTION f3() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END $$",
            marks(&[]),
        ),
        ("DROP ROLE IF EXISTS nosuch", marks(&[])),
        ("GRANT SELECT ON docs TO bob", marks(&[])),
    ];
    for (sql, expected) in cases {
        let mut op = alice();
        let mut txn = core.new_session_transaction();
        core.execute_sql_in_txn(&ctx(), &mut op, &mut txn, "BEGIN")
            .expect("begin");
        if let Err(e) = core.execute_sql_in_txn(&ctx(), &mut op, &mut txn, sql) {
            panic!("{sql} must succeed: {} {e}", e.wire_code());
        }
        assert_eq!(txn.guarded_marks(), *expected, "{sql}");
        core.execute_sql_in_txn(&ctx(), &mut op, &mut txn, "ROLLBACK")
            .expect("rollback");
    }
}

/// 2 種別を順に積むと和になり、後の no-op は先の印を消さない。
#[test]
fn kinds_accumulate_and_noop_keeps_earlier_marks() {
    let (core, _guard) = fixture();
    let mut op = alice();
    let mut txn = core.new_session_transaction();
    for (sql, expected) in [
        ("BEGIN", marks(&[])),
        ("CREATE ROLE erin", marks(&[Role])),
        ("DROP ROLE IF EXISTS nosuch", marks(&[Role])),
        ("DROP POLICY p ON docs", marks(&[Role, Policy])),
        ("GRANT SELECT ON docs TO bob", marks(&[Role, Policy])),
    ] {
        core.execute_sql_in_txn(&ctx(), &mut op, &mut txn, sql)
            .unwrap_or_else(|e| panic!("{sql} must succeed: {} {e}", e.wire_code()));
        assert_eq!(txn.guarded_marks(), expected, "{sql}");
    }
}
