//! UDF・ロール・トリガ・ポリシーの DDL と OID 台帳の結線（Issue #4378）の単体テスト。
//!
//! 作成・置換・改名・削除・失敗・テナント独立（R1）・停止中・カタログの閉鎖を SQL 経由で固定する。

use super::EngineCore;
use crate::catalog::oid_alloc::OID_LEDGER_SCOPE_NAME;
use crate::catalog::oid_ledger::{
    scan_reverse_in_txn, OidObjectKind, MAX_REVERSE_SCAN, TENANT_OID_MAX, TENANT_OID_MIN,
};
use crate::kernel::CpuScalarProvider;
use crate::policy::PolicyContext;
use crate::sql::mode::SessionState;
use crate::storage::{Storage, Visibility};
use crate::test_util::temp_db::{unique_db_path, CleanupGuard};
use redb::ReadableDatabase;

const A: &str = "tenant-a";
const B: &str = "tenant-b";
const TRG_BODY: &str = "RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END $$";

type Rows = Vec<(u32, OidObjectKind, String)>;

fn new_core(tag: &str) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(tag);
    let guard = CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    (
        EngineCore::from_storage(storage, Box::new(CpuScalarProvider)),
        guard,
    )
}

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn session() -> SessionState {
    let mut s = SessionState::default();
    s.allow_ddl();
    s
}

fn run(core: &EngineCore, tenant: &str, s: &mut SessionState, sql: &str) {
    if let Err(e) = core.execute_sql_in_session(&ctx(tenant), s, sql) {
        panic!("{sql} must succeed: {} {e}", e.wire_code());
    }
}

fn code(core: &EngineCore, tenant: &str, s: &mut SessionState, sql: &str) -> String {
    core.execute_sql_in_session(&ctx(tenant), s, sql)
        .expect_err(sql)
        .wire_code()
        .to_string()
}

fn txn_run<'e>(
    core: &'e EngineCore,
    tenant: &str,
    s: &mut SessionState,
    txn: &mut crate::sql::transaction::SessionTransaction<'e>,
    sql: &str,
) {
    if let Err(e) = core.execute_sql_in_txn(&ctx(tenant), s, txn, sql) {
        panic!("{sql} must succeed: {} {e}", e.wire_code());
    }
}

/// 主たるオブジェクトの行だけ（制約・既定値・行型・配列型の従属物は除く。従属物は `oid_ledger_dependent_tests`）。
fn ledger(core: &EngineCore, scope: &str) -> Rows {
    ledger_all(core, scope)
        .into_iter()
        .filter(|(_, k, _)| {
            !matches!(
                k,
                OidObjectKind::Constraint
                    | OidObjectKind::ColumnDefault
                    | OidObjectKind::RowType
                    | OidObjectKind::ArrayType
            )
        })
        .collect()
}

fn ledger_all(core: &EngineCore, scope: &str) -> Rows {
    let r = core.storage.db().begin_read().expect("read");
    scan_reverse_in_txn(&r, scope, TENANT_OID_MIN, TENANT_OID_MAX, MAX_REVERSE_SCAN).expect("scan")
}

fn of_kind(rows: &Rows, kind: OidObjectKind) -> Rows {
    rows.iter().filter(|r| r.1 == kind).cloned().collect()
}

fn scope_table_exists(core: &EngineCore) -> bool {
    let w = core.storage.db().begin_write().expect("begin");
    let found = w
        .list_tables()
        .expect("list")
        .any(|h| redb::TableHandle::name(&h) == OID_LEDGER_SCOPE_NAME);
    w.abort().expect("abort");
    found
}

fn max_oid(rows: &Rows) -> u32 {
    rows.iter().map(|r| r.0).max().unwrap_or(0)
}

fn create_four(core: &EngineCore, tenant: &str, s: &mut SessionState) {
    for sql in [
        "CREATE TABLE p (lang TEXT)",
        "CREATE ROLE r",
        &format!("CREATE FUNCTION f() {TRG_BODY}"),
        "CREATE POLICY pol ON p FOR ALL USING (lang = 'en')",
    ] {
        run(core, tenant, s, sql);
    }
}

fn create_in_schema(core: &EngineCore, tenant: &str, s: &mut SessionState) {
    for sql in [
        "CREATE SCHEMA s",
        "CREATE TABLE s.t (lang TEXT)",
        &format!("CREATE FUNCTION s.tf() {TRG_BODY}"),
        "CREATE TRIGGER tg AFTER INSERT ON s.t FOR EACH ROW EXECUTE FUNCTION s.tf()",
        "CREATE POLICY sp ON s.t FOR ALL USING (lang = 'en')",
    ] {
        run(core, tenant, s, sql);
    }
}

#[test]
fn schemaless_tenant_gets_rows_for_public_scoped_creations() {
    let (core, _g) = new_core("oid-to-public");
    let mut s = session();
    create_four(&core, A, &mut s);
    let rows = ledger(&core, A);
    assert_eq!(of_kind(&rows, OidObjectKind::Role).len(), 1);
    assert_eq!(of_kind(&rows, OidObjectKind::Role)[0].2, "r");
    assert_eq!(of_kind(&rows, OidObjectKind::Function)[0].2, "f");
    assert_eq!(of_kind(&rows, OidObjectKind::Policy)[0].2, "p/pol");
    assert_eq!(rows.len(), 3);
    assert!(rows
        .iter()
        .all(|r| (TENANT_OID_MIN..=TENANT_OID_MAX).contains(&r.0)));
}

#[test]
fn first_use_in_explicit_and_implicit_txns_prefetches() {
    let (core, _g) = new_core("oid-to-txn");
    let mut s = session();
    let mut txn = core.new_session_transaction();
    txn_run(&core, A, &mut s, &mut txn, "BEGIN");
    txn_run(&core, A, &mut s, &mut txn, "CREATE ROLE r1");
    txn_run(&core, A, &mut s, &mut txn, "COMMIT");
    let mut txn = core.new_session_transaction();
    core.begin_implicit_transaction(&mut txn, &s)
        .expect("begin implicit");
    txn_run(&core, A, &mut s, &mut txn, "CREATE ROLE r2");
    txn_run(&core, A, &mut s, &mut txn, "CREATE ROLE r3");
    txn.commit_implicit(&mut s).expect("commit");
    assert_eq!(of_kind(&ledger(&core, A), OidObjectKind::Role).len(), 3);
}

#[test]
fn schema_scoped_objects_get_rows() {
    let (core, _g) = new_core("oid-to-schema");
    let mut s = session();
    create_in_schema(&core, A, &mut s);
    let rows = ledger(&core, A);
    for kind in [
        OidObjectKind::Function,
        OidObjectKind::Trigger,
        OidObjectKind::Policy,
    ] {
        let got = of_kind(&rows, kind);
        assert_eq!(got.len(), 1, "{kind:?}");
        assert!(got[0].2.starts_with('#'), "{kind:?} {}", got[0].2);
    }
    assert!(of_kind(&rows, OidObjectKind::Trigger)[0]
        .2
        .ends_with(".t/tg"));
}

#[test]
fn role_row_exposes_neither_login_identifier_nor_role_id() {
    let (core, _g) = new_core("oid-to-role-key");
    let mut s = session();
    run(&core, A, &mut s, "CREATE ROLE alice");
    let rows = of_kind(&ledger(&core, A), OidObjectKind::Role);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].2, "alice");
    let ident = crate::catalog::role::login_identifier_for(A, "alice").expect("ident");
    assert!(!rows[0].2.contains(&ident));
    assert!(!rows[0].2.contains(A));
}

#[test]
fn replace_and_alter_keep_rows_and_oids() {
    let (core, _g) = new_core("oid-to-replace");
    let mut s = session();
    create_in_schema(&core, A, &mut s);
    create_four(&core, A, &mut s);
    let before = ledger(&core, A);
    for sql in [
        &format!("CREATE OR REPLACE FUNCTION f() {TRG_BODY}"),
        &format!("CREATE OR REPLACE FUNCTION s.tf() {TRG_BODY}"),
        "CREATE OR REPLACE TRIGGER tg AFTER INSERT ON s.t FOR EACH ROW EXECUTE FUNCTION s.tf()",
        "ALTER POLICY pol ON p USING (lang = 'ja')",
    ] {
        run(&core, A, &mut s, sql);
    }
    assert_eq!(ledger(&core, A), before);
}

#[test]
fn renames_keep_oids_and_move_keys() {
    let (core, _g) = new_core("oid-to-rename");
    let mut s = session();
    create_in_schema(&core, A, &mut s);
    create_four(&core, A, &mut s);
    let oid_of = |kind| of_kind(&ledger(&core, A), kind)[0].0;
    let (role, pol, trg, spol) = (
        oid_of(OidObjectKind::Role),
        of_kind(&ledger(&core, A), OidObjectKind::Policy)
            .iter()
            .find(|r| r.2 == "p/pol")
            .expect("pol")
            .0,
        oid_of(OidObjectKind::Trigger),
        of_kind(&ledger(&core, A), OidObjectKind::Policy)
            .iter()
            .find(|r| r.2 != "p/pol")
            .expect("sp")
            .0,
    );
    run(&core, A, &mut s, "ALTER ROLE r RENAME TO r9");
    run(&core, A, &mut s, "ALTER POLICY pol ON p RENAME TO pol9");
    let rows = ledger(&core, A);
    assert!(rows.contains(&(role, OidObjectKind::Role, "r9".to_string())));
    assert!(rows.contains(&(pol, OidObjectKind::Policy, "p/pol9".to_string())));
    run(&core, A, &mut s, "ALTER TABLE s.t RENAME TO u");
    let rows = ledger(&core, A);
    let t = of_kind(&rows, OidObjectKind::Trigger);
    assert_eq!((t[0].0, t[0].2.ends_with(".u/tg")), (trg, true));
    let p = of_kind(&rows, OidObjectKind::Policy);
    assert!(p.iter().any(|r| r.0 == spol && r.2.ends_with(".u/sp")));
    run(&core, A, &mut s, "CREATE SCHEMA s2");
    run(&core, A, &mut s, "ALTER TABLE s.u SET SCHEMA s2");
    let rows = ledger(&core, A);
    assert_eq!(of_kind(&rows, OidObjectKind::Trigger)[0].0, trg);
    assert!(of_kind(&rows, OidObjectKind::Policy)
        .iter()
        .any(|r| r.0 == spol));
}

#[test]
fn drops_remove_rows_and_values_are_not_reused() {
    let (core, _g) = new_core("oid-to-drop");
    let mut s = session();
    create_in_schema(&core, A, &mut s);
    create_four(&core, A, &mut s);
    let max_before = max_oid(&ledger(&core, A));
    for sql in [
        "DROP POLICY pol ON p",
        "DROP ROLE r",
        "DROP FUNCTION f",
        "DROP TRIGGER tg ON s.t",
    ] {
        run(&core, A, &mut s, sql);
    }
    let rows = ledger(&core, A);
    // 残るのは SCHEMA と、配下の表・関数と、その表のポリシー。
    assert_eq!(rows.len(), 4, "{rows:?}");
    run(&core, A, &mut s, "DROP TABLE s.t");
    assert_eq!(of_kind(&ledger(&core, A), OidObjectKind::Policy).len(), 0);
    run(&core, A, &mut s, "DROP SCHEMA s CASCADE");
    assert!(ledger_all(&core, A).is_empty());
    run(&core, A, &mut s, "CREATE ROLE r");
    assert!(max_oid(&ledger(&core, A)) > max_before);
}

#[test]
fn cascading_drops_clear_trigger_and_function_rows() {
    let (core, _g) = new_core("oid-to-cascade");
    let mut s = session();
    create_in_schema(&core, A, &mut s);
    run(&core, A, &mut s, "DROP FUNCTION s.tf CASCADE");
    let rows = ledger(&core, A);
    assert!(of_kind(&rows, OidObjectKind::Function).is_empty());
    assert!(of_kind(&rows, OidObjectKind::Trigger).is_empty());
    run(&core, A, &mut s, "DROP SCHEMA s CASCADE");
    assert!(ledger_all(&core, A).is_empty());
}

#[test]
fn failures_and_rollbacks_leave_no_rows_and_skip_values() {
    let (core, _g) = new_core("oid-to-fail");
    let mut s = session();
    create_four(&core, A, &mut s);
    let before = ledger(&core, A);
    assert_eq!(code(&core, A, &mut s, "CREATE ROLE r"), "42710");
    assert_eq!(
        code(&core, A, &mut s, &format!("CREATE FUNCTION f() {TRG_BODY}")),
        "42723"
    );
    assert_eq!(
        code(
            &core,
            A,
            &mut s,
            "CREATE POLICY pol ON p FOR ALL USING (lang = 'en')"
        ),
        "42710"
    );
    assert_eq!(ledger(&core, A), before);
    let mut txn = core.new_session_transaction();
    txn_run(&core, A, &mut s, &mut txn, "BEGIN");
    txn_run(&core, A, &mut s, &mut txn, "CREATE ROLE x1");
    txn_run(&core, A, &mut s, &mut txn, "SAVEPOINT sp");
    txn_run(&core, A, &mut s, &mut txn, "CREATE ROLE x2");
    txn_run(&core, A, &mut s, &mut txn, "ROLLBACK TO sp");
    txn_run(&core, A, &mut s, &mut txn, "ROLLBACK");
    assert_eq!(ledger(&core, A), before);
    run(&core, A, &mut s, "CREATE ROLE x3");
    let x3 = of_kind(&ledger(&core, A), OidObjectKind::Role)
        .into_iter()
        .find(|r| r.2 == "x3")
        .expect("x3");
    assert!(x3.0 > max_oid(&before) + 1, "rolled back OIDs are skipped");
}

#[test]
fn denied_creation_does_not_prefetch() {
    let (core, _g) = new_core("oid-to-denied");
    let mut plain = SessionState::default();
    assert_eq!(code(&core, A, &mut plain, "CREATE ROLE r"), "42501");
    assert!(!scope_table_exists(&core));
}

#[test]
fn another_tenants_activity_never_moves_this_tenants_oids() {
    let (core, _g) = new_core("oid-to-r1");
    let mut s = session();
    run(&core, A, &mut s, "CREATE TABLE p (lang TEXT)");
    run(&core, A, &mut s, "CREATE ROLE ra");
    let a_before = ledger(&core, A);
    run(&core, B, &mut s, "CREATE ROLE rb");
    run(&core, B, &mut s, "CREATE ROLE rc");
    run(&core, B, &mut s, &format!("CREATE FUNCTION f() {TRG_BODY}"));
    run(
        &core,
        B,
        &mut s,
        "CREATE POLICY pol ON p FOR ALL USING (lang = 'en')",
    );
    run(&core, B, &mut s, "DROP POLICY pol ON p");
    run(&core, B, &mut s, "DROP ROLE rb");
    run(&core, B, &mut s, "DROP FUNCTION f");
    let mut txn = core.new_session_transaction();
    txn_run(&core, B, &mut s, &mut txn, "BEGIN");
    txn_run(&core, B, &mut s, &mut txn, "CREATE ROLE rd");
    txn_run(&core, B, &mut s, &mut txn, "SAVEPOINT sp");
    txn_run(&core, B, &mut s, &mut txn, "CREATE ROLE re");
    txn_run(&core, B, &mut s, &mut txn, "ROLLBACK TO sp");
    txn_run(&core, B, &mut s, &mut txn, "ROLLBACK");
    assert_eq!(code(&core, B, &mut s, "CREATE ROLE rc"), "42710");
    assert_eq!(ledger(&core, A), a_before);
    run(&core, A, &mut s, "CREATE ROLE rz");
    assert!(ledger(&core, A)
        .iter()
        .any(|r| r.0 == max_oid(&a_before) + 1 && r.2 == "rz"));
}

/// 停止中は ROLE・FUNCTION・TRIGGER・POLICY の作成が `55000`。削除と改名は通る。
#[test]
fn suspended_rejects_creation_but_not_drop_or_rename() {
    let (core, _g) = new_core("oid-to-suspended");
    let mut s = session();
    create_four(&core, A, &mut s);
    create_in_schema(&core, A, &mut s);
    let mut core = core;
    core.storage
        .advance_restore_generation_with_floor(0)
        .expect("advance");
    core.storage
        .oid_allocator()
        .set_state_for_test(A, TENANT_OID_MIN, TENANT_OID_MIN);
    let n = ledger(&core, A).len();
    for sql in [
        "CREATE ROLE r2".to_string(),
        "CREATE TRIGGER tg2 AFTER INSERT ON s.t FOR EACH ROW EXECUTE FUNCTION s.tf()".to_string(),
        format!("CREATE FUNCTION f2() {TRG_BODY}"),
        "CREATE POLICY pol2 ON p FOR ALL USING (lang = 'en')".to_string(),
    ] {
        assert_eq!(code(&core, A, &mut s, &sql), "55000", "{sql}");
    }
    assert_eq!(ledger(&core, A).len(), n);
    run(&core, A, &mut s, "ALTER ROLE r RENAME TO r2");
    run(&core, A, &mut s, "DROP POLICY pol ON p");
    run(&core, A, &mut s, "DROP TRIGGER tg ON s.t");
    run(&core, A, &mut s, "DROP POLICY sp ON s.t");
    run(&core, A, &mut s, "DROP FUNCTION s.tf");
    run(&core, A, &mut s, "DROP FUNCTION f");
    run(&core, A, &mut s, "DROP ROLE r2");
    run(&core, A, &mut s, "DROP SCHEMA s CASCADE");
    assert!(ledger_all(&core, A).is_empty());
}

// tracked: #3345, #3346
#[test]
fn catalog_reads_stay_rejected_after_ddl() {
    let (core, _g) = new_core("oid-to-catalog");
    let mut s = session();
    create_four(&core, A, &mut s);
    for sql in [
        "SELECT * FROM pg_catalog.pg_class",
        "SELECT * FROM pg_catalog.pg_proc",
        "SELECT * FROM pg_catalog.pg_roles",
        "SELECT * FROM information_schema.tables",
    ] {
        assert_eq!(code(&core, A, &mut s, sql), "0A000", "{sql}");
    }
}
