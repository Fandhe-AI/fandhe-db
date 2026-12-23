//! 改名・SET SCHEMA・巻き戻しと OID 台帳の結線（Issue #4377）の単体テスト。
//!
//! 改名・移動で OID が変わらないこと、ROLLBACK・ROLLBACK TO・再起動の後に値を再利用しないこと、
//! 停止中でも改名が通ること、他テナントの操作で台帳が動かないことを SQL 経由で固定する。

use super::EngineCore;
use crate::catalog::oid_ledger::{
    lookup_oid_in_txn, scan_reverse_in_txn, OidObjectKind, MAX_REVERSE_SCAN, TENANT_OID_MAX,
    TENANT_OID_MIN,
};
use crate::kernel::CpuScalarProvider;
use crate::policy::PolicyContext;
use crate::sql::mode::SessionState;
use crate::sql::transaction::{SessionTransaction, TransactionStatus};
use crate::storage::{Storage, Visibility};
use crate::test_util::temp_db::{unique_db_path, CleanupGuard};
use redb::ReadableDatabase;
use std::path::Path;

const A: &str = "tenant-a";
const B: &str = "tenant-b";

type Rows = Vec<(u32, OidObjectKind, String)>;

fn open_core(path: &Path) -> EngineCore {
    let storage = Storage::open(path).expect("open storage");
    EngineCore::from_storage(storage, Box::new(CpuScalarProvider))
}

fn new_core(tag: &str) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(tag);
    let guard = CleanupGuard(path.clone());
    (open_core(&path), guard)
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
    txn: &mut SessionTransaction<'e>,
    sql: &str,
) {
    if let Err(e) = core.execute_sql_in_txn(&ctx(tenant), s, txn, sql) {
        panic!("{sql} must succeed: {} {e}", e.wire_code());
    }
}

fn ledger(core: &EngineCore, scope: &str) -> Rows {
    let r = core.storage.db().begin_read().expect("read");
    scan_reverse_in_txn(&r, scope, TENANT_OID_MIN, TENANT_OID_MAX, MAX_REVERSE_SCAN).expect("scan")
}

/// Tx 内（未 commit を含む）のスコープの逆引き全件。
fn ledger_in_txn(txn: &SessionTransaction<'_>, scope: &str) -> Rows {
    let w = txn.write_txn().expect("writer");
    scan_reverse_in_txn(w, scope, TENANT_OID_MIN, TENANT_OID_MAX, MAX_REVERSE_SCAN).expect("scan")
}

fn oid_of(rows: &Rows, kind: OidObjectKind, name: &str) -> u32 {
    rows.iter()
        .find(|(_, k, key)| *k == kind && key.ends_with(&format!(".{name}")))
        .unwrap_or_else(|| panic!("no {name} in {rows:?}"))
        .0
}

fn only_schema(rows: &Rows) -> bool {
    rows.len() == 1 && rows[0].1 == OidObjectKind::Schema
}

fn max_oid(rows: &Rows) -> u32 {
    rows.iter().map(|r| r.0).max().expect("non-empty ledger")
}

fn sorted(mut rows: Rows) -> Rows {
    rows.sort_by_key(|r| r.0);
    rows
}

/// 逆引きの全件が正引きと 1 対 1 で一致する（件数・OID・鍵）。自スコープの行だけを読む。
fn assert_ledger_consistent(core: &EngineCore, scope: &str) {
    let rows = ledger(core, scope);
    let r = core.storage.db().begin_read().expect("read");
    for (oid, kind, key) in &rows {
        let fwd = lookup_oid_in_txn(&r, scope, *kind, key).expect("lookup");
        assert_eq!(fwd, Some(*oid), "forward row for {key} must match reverse");
    }
    let forward_rows = {
        use crate::catalog::oid_ledger::OID_LEDGER_FORWARD_TABLE;
        let t = match redb::ReadTransaction::open_table(&r, OID_LEDGER_FORWARD_TABLE) {
            Ok(t) => t,
            Err(redb::TableError::TableDoesNotExist(_)) => return assert!(rows.is_empty()),
            Err(e) => panic!("open forward: {e}"),
        };
        let lo = (scope, 0u8, "");
        let hi = (scope, u8::MAX, "\u{10FFFF}");
        t.range(lo..=hi).expect("range").count()
    };
    assert_eq!(
        forward_rows,
        rows.len(),
        "forward and reverse counts differ"
    );
}

fn schema_setup(core: &EngineCore, tenant: &str, s: &mut SessionState) {
    for sql in [
        "CREATE SCHEMA s",
        "CREATE SCHEMA s2",
        "CREATE TABLE s.t (a TEXT, n SERIAL)",
        "CREATE INDEX i ON s.t (a)",
        // ビュー・matview が参照する表は改名できないため、別の表を土台にする。
        "CREATE TABLE s.b (a TEXT)",
        "CREATE VIEW s.v AS SELECT a FROM s.b",
        "CREATE MATERIALIZED VIEW s.m AS SELECT a FROM s.b",
        "CREATE SEQUENCE s.q",
        "CREATE TYPE s.e AS ENUM ('x')",
    ] {
        run(core, tenant, s, sql);
    }
}

#[test]
fn full_rollback_never_reuses_an_oid_read_inside_the_txn() {
    let (core, _g) = new_core("oid-rn-rollback");
    let mut s = session();
    run(&core, A, &mut s, "CREATE SCHEMA s");
    let mut txn = core.new_session_transaction();
    txn_run(&core, A, &mut s, &mut txn, "BEGIN");
    txn_run(&core, A, &mut s, &mut txn, "CREATE TABLE s.a (a TEXT)");
    let inside = ledger_in_txn(&txn, A);
    assert_eq!(
        inside.len(),
        4,
        "the schema and the uncommitted table, row type and array type are readable in the txn"
    );
    let x = max_oid(&inside);
    txn_run(&core, A, &mut s, &mut txn, "ROLLBACK");
    assert!(only_schema(&ledger(&core, A)));
    run(&core, A, &mut s, "CREATE TABLE s.a (a TEXT)");
    let rows = ledger(&core, A);
    assert_eq!(rows.len(), 4);
    let table = oid_of(&rows, OidObjectKind::Table, "a");
    assert!(table > x, "{table} must be above the rolled back {x}");
    assert_ledger_consistent(&core, A);
}

#[test]
fn rollback_to_savepoint_never_reuses_oids_before_and_after_writes() {
    let (core, _g) = new_core("oid-rn-savepoint");
    let mut s = session();
    run(&core, A, &mut s, "CREATE SCHEMA s");
    // 書き込み前の SAVEPOINT（ephemeral savepoint の方式）。
    let mut txn = core.new_session_transaction();
    txn_run(&core, A, &mut s, &mut txn, "BEGIN");
    txn_run(&core, A, &mut s, &mut txn, "SAVEPOINT sp");
    txn_run(&core, A, &mut s, &mut txn, "CREATE SEQUENCE s.q");
    let x = max_oid(&ledger_in_txn(&txn, A));
    txn_run(&core, A, &mut s, &mut txn, "ROLLBACK TO sp");
    assert_eq!(txn.status(), TransactionStatus::InTransaction);
    assert!(only_schema(&ledger_in_txn(&txn, A)));
    txn_run(&core, A, &mut s, &mut txn, "CREATE SEQUENCE s.q");
    let again = ledger_in_txn(&txn, A);
    assert!(
        oid_of(&again, OidObjectKind::Sequence, "q") > x,
        "restorable savepoint reused {x}"
    );
    txn_run(&core, A, &mut s, &mut txn, "COMMIT");
    assert!(!ledger(&core, A).iter().any(|r| r.0 == x));

    // 書き込み後の SAVEPOINT（行単位の差分の方式）。
    let mut txn = core.new_session_transaction();
    txn_run(&core, A, &mut s, &mut txn, "BEGIN");
    txn_run(&core, A, &mut s, &mut txn, "CREATE TABLE s.c (a TEXT)");
    let x1 = oid_of(&ledger_in_txn(&txn, A), OidObjectKind::Table, "c");
    txn_run(&core, A, &mut s, &mut txn, "SAVEPOINT sp");
    txn_run(
        &core,
        A,
        &mut s,
        &mut txn,
        "CREATE VIEW s.v AS SELECT a FROM s.c",
    );
    let x2 = oid_of(&ledger_in_txn(&txn, A), OidObjectKind::View, "v");
    txn_run(&core, A, &mut s, &mut txn, "ROLLBACK TO sp");
    assert_eq!(txn.status(), TransactionStatus::InTransaction);
    let kept = ledger_in_txn(&txn, A);
    assert_eq!(oid_of(&kept, OidObjectKind::Table, "c"), x1);
    assert!(!kept.iter().any(|r| r.1 == OidObjectKind::View));
    txn_run(
        &core,
        A,
        &mut s,
        &mut txn,
        "CREATE VIEW s.v AS SELECT a FROM s.c",
    );
    let x3 = oid_of(&ledger_in_txn(&txn, A), OidObjectKind::View, "v");
    assert!(x3 > x2, "imaged savepoint reused {x2}");
    txn_run(&core, A, &mut s, &mut txn, "COMMIT");
    assert!(!ledger(&core, A).iter().any(|r| r.0 == x2));
    assert_ledger_consistent(&core, A);
}

#[test]
fn rename_inside_a_rolled_back_savepoint_keeps_the_original_oid() {
    let (core, _g) = new_core("oid-rn-rename-sp");
    let mut s = session();
    schema_setup(&core, A, &mut s);
    let before = sorted(ledger(&core, A));
    let t = oid_of(&before, OidObjectKind::Table, "t");
    let mut txn = core.new_session_transaction();
    txn_run(&core, A, &mut s, &mut txn, "BEGIN");
    txn_run(&core, A, &mut s, &mut txn, "SAVEPOINT sp");
    txn_run(&core, A, &mut s, &mut txn, "ALTER TABLE s.t RENAME TO u");
    let renamed = ledger_in_txn(&txn, A);
    assert_eq!(oid_of(&renamed, OidObjectKind::Table, "u"), t);
    txn_run(&core, A, &mut s, &mut txn, "ROLLBACK TO sp");
    assert_eq!(sorted(ledger_in_txn(&txn, A)), before);
    txn_run(&core, A, &mut s, &mut txn, "ALTER TABLE s.t RENAME TO u");
    txn_run(&core, A, &mut s, &mut txn, "COMMIT");
    let after = ledger(&core, A);
    assert_eq!(oid_of(&after, OidObjectKind::Table, "u"), t);
    assert_eq!(after.len(), before.len());
    assert_ledger_consistent(&core, A);
}

#[test]
fn failed_statement_and_implicit_txn_roll_the_rename_back() {
    let (core, _g) = new_core("oid-rn-implicit");
    let mut s = session();
    assert!(s.bind_resolution_tenant(A));
    schema_setup(&core, A, &mut s);
    let before = sorted(ledger(&core, A));

    // 明示 Tx: 改名の後に失敗した文があると、ROLLBACK で全体が戻る。
    let mut txn = core.new_session_transaction();
    txn_run(&core, A, &mut s, &mut txn, "BEGIN");
    txn_run(&core, A, &mut s, &mut txn, "ALTER TABLE s.t RENAME TO u");
    assert!(core
        .execute_sql_in_txn(&ctx(A), &mut s, &mut txn, "ALTER TABLE s.t RENAME TO w")
        .is_err());
    assert_eq!(txn.status(), TransactionStatus::Failed);
    txn_run(&core, A, &mut s, &mut txn, "ROLLBACK");
    assert_eq!(sorted(ledger(&core, A)), before);

    // 暗黙 Tx: 同じ形で abort すると台帳も戻る。
    let mut txn = core.new_session_transaction();
    core.begin_implicit_transaction(&mut txn, &s)
        .expect("begin implicit");
    txn_run(&core, A, &mut s, &mut txn, "ALTER TABLE s.t RENAME TO u");
    assert!(core
        .execute_sql_in_txn(&ctx(A), &mut s, &mut txn, "CREATE TABLE s.u (a TEXT)")
        .is_err());
    txn.abort_implicit();
    assert_eq!(sorted(ledger(&core, A)), before);
    assert_ledger_consistent(&core, A);
}

#[test]
fn oids_survive_restart_and_rename_and_rolled_back_values_stay_skipped() {
    let path = unique_db_path("oid-rn-restart");
    let _g = CleanupGuard(path.clone());
    let (before, skipped) = {
        let core = open_core(&path);
        let mut s = session();
        schema_setup(&core, A, &mut s);
        let mut txn = core.new_session_transaction();
        txn_run(&core, A, &mut s, &mut txn, "BEGIN");
        txn_run(&core, A, &mut s, &mut txn, "CREATE TABLE s.z (a TEXT)");
        let skipped = max_oid(&ledger_in_txn(&txn, A));
        txn_run(&core, A, &mut s, &mut txn, "ROLLBACK");
        (sorted(ledger(&core, A)), skipped)
    };
    assert_eq!(
        before.len(),
        20,
        "2 schemas, 8 objects plus 4 row types, 5 array types and 1 SERIAL default"
    );

    let core = open_core(&path);
    let mut s = session();
    assert_eq!(sorted(ledger(&core, A)), before, "restart changes no OID");
    assert_ledger_consistent(&core, A);

    // 再起動後の改名・移動。種別ごとの OID は変わらず、旧キーは正引きから消える。
    for sql in [
        "ALTER TABLE s.t RENAME TO u",
        "ALTER SEQUENCE s.q RENAME TO r",
        "ALTER TABLE s.u SET SCHEMA s2",
    ] {
        run(&core, A, &mut s, sql);
    }
    let after = sorted(ledger(&core, A));
    let oids = |rows: &Rows| {
        let mut v: Vec<(u8, u32)> = rows.iter().map(|r| (r.1.to_code(), r.0)).collect();
        v.sort_unstable();
        v
    };
    assert_eq!(oids(&after), oids(&before));
    assert_ne!(after, before);
    assert_ledger_consistent(&core, A);
    {
        let r = core.storage.db().begin_read().expect("read");
        for (_, kind, key) in &before {
            if after.iter().all(|a| a.1 != *kind || &a.2 != key) {
                assert_eq!(lookup_oid_in_txn(&r, A, *kind, key).expect("lookup"), None);
            }
        }
    }
    drop(core);

    let core = open_core(&path);
    let mut s = session();
    assert_eq!(sorted(ledger(&core, A)), after, "restart after rename");
    run(&core, A, &mut s, "CREATE TABLE s.fresh (a TEXT)");
    let fresh = oid_of(&ledger(&core, A), OidObjectKind::Table, "fresh");
    assert!(
        fresh > skipped,
        "{fresh} must be above the rolled back {skipped}"
    );
    assert!(fresh > max_oid(&after));
    assert_ledger_consistent(&core, A);
}

#[test]
fn alter_schema_rename_keeps_every_ledger_row() {
    let path = unique_db_path("oid-rn-schema-rename");
    let _g = CleanupGuard(path.clone());
    let before = {
        let core = open_core(&path);
        let mut s = session();
        schema_setup(&core, A, &mut s);
        let before = sorted(ledger(&core, A));
        assert!(!before.is_empty());
        run(&core, A, &mut s, "ALTER SCHEMA s RENAME TO s3");
        assert_eq!(sorted(ledger(&core, A)), before);
        assert_ledger_consistent(&core, A);
        before
    };
    let core = open_core(&path);
    assert_eq!(sorted(ledger(&core, A)), before);
}

#[test]
fn uncommitted_rename_dropped_with_the_process_leaves_the_ledger_untouched() {
    let path = unique_db_path("oid-rn-abort");
    let _g = CleanupGuard(path.clone());
    let before = {
        let core = open_core(&path);
        let mut s = session();
        schema_setup(&core, A, &mut s);
        let before = sorted(ledger(&core, A));
        let mut txn = core.new_session_transaction();
        txn_run(&core, A, &mut s, &mut txn, "BEGIN");
        txn_run(&core, A, &mut s, &mut txn, "ALTER TABLE s.t RENAME TO u");
        assert_ne!(sorted(ledger_in_txn(&txn, A)), before);
        // COMMIT せずに Tx とコアを捨てる（異常終了の代わり）。
        drop(txn);
        before
    };
    let core = open_core(&path);
    assert_eq!(sorted(ledger(&core, A)), before);
    let mut s = session();
    run(&core, A, &mut s, "ALTER TABLE s.t RENAME TO u");
    assert_ledger_consistent(&core, A);
}

#[test]
fn suspended_scope_still_allows_rename_but_not_creation() {
    let (core, _g) = new_core("oid-rn-suspended");
    let mut s = session();
    schema_setup(&core, A, &mut s);
    let before = sorted(ledger(&core, A));
    let mut core = core;
    core.storage
        .advance_restore_generation_with_floor(0)
        .expect("advance");
    core.storage
        .oid_allocator()
        .set_state_for_test(A, TENANT_OID_MIN, TENANT_OID_MIN);
    assert_eq!(code(&core, A, &mut s, "CREATE TABLE s.w (a TEXT)"), "55000");
    run(&core, A, &mut s, "ALTER TABLE s.t RENAME TO u");
    run(&core, A, &mut s, "ALTER TABLE s.u SET SCHEMA s2");
    let after = ledger(&core, A);
    assert_eq!(
        oid_of(&after, OidObjectKind::Table, "u"),
        oid_of(&before, OidObjectKind::Table, "t")
    );
    assert_eq!(after.len(), before.len());
    assert_ledger_consistent(&core, A);
}

#[test]
fn another_tenants_rename_and_rollback_never_move_this_tenants_ledger() {
    let (core, _g) = new_core("oid-rn-r1");
    let mut s = session();
    schema_setup(&core, A, &mut s);
    schema_setup(&core, B, &mut s);
    let a_before = sorted(ledger(&core, A));
    let a_state = core.storage.oid_allocator().state_for_test(A);
    for sql in [
        "ALTER TABLE s.t RENAME TO u",
        "ALTER TABLE s.u SET SCHEMA s2",
        "ALTER SEQUENCE s.q RENAME TO r",
    ] {
        run(&core, B, &mut s, sql);
    }
    let mut txn = core.new_session_transaction();
    txn_run(&core, B, &mut s, &mut txn, "BEGIN");
    txn_run(&core, B, &mut s, &mut txn, "CREATE TABLE s.x (a TEXT)");
    txn_run(&core, B, &mut s, &mut txn, "ALTER TABLE s2.u RENAME TO y");
    txn_run(&core, B, &mut s, &mut txn, "ROLLBACK");
    assert_eq!(sorted(ledger(&core, A)), a_before);
    assert_eq!(core.storage.oid_allocator().state_for_test(A), a_state);
    run(&core, A, &mut s, "CREATE TABLE s.next (a TEXT)");
    assert_eq!(
        oid_of(&ledger(&core, A), OidObjectKind::Table, "next"),
        max_oid(&a_before) + 1
    );
    assert_ledger_consistent(&core, A);
    assert_ledger_consistent(&core, B);
}

// tracked: #3345, #3346
#[test]
fn catalog_reads_stay_rejected_after_rename_and_rollback() {
    let (core, _g) = new_core("oid-rn-catalog");
    let mut s = session();
    schema_setup(&core, A, &mut s);
    run(&core, A, &mut s, "ALTER TABLE s.t RENAME TO u");
    let mut txn = core.new_session_transaction();
    txn_run(&core, A, &mut s, &mut txn, "BEGIN");
    txn_run(&core, A, &mut s, &mut txn, "CREATE TABLE s.x (a TEXT)");
    txn_run(&core, A, &mut s, &mut txn, "ROLLBACK");
    for sql in [
        "SELECT * FROM pg_catalog.pg_class",
        "SELECT * FROM information_schema.tables",
    ] {
        assert_eq!(code(&core, A, &mut s, sql), "0A000", "{sql}");
    }
}

#[test]
fn schema_oid_survives_rename_and_reopen() {
    let path = unique_db_path("oid-rn-schema");
    let _g = CleanupGuard(path.clone());
    let before = {
        let core = open_core(&path);
        let mut s = session();
        run(&core, A, &mut s, "CREATE SCHEMA s");
        let before = ledger(&core, A);
        run(&core, A, &mut s, "ALTER SCHEMA s RENAME TO s2");
        assert_eq!(ledger(&core, A), before);
        before
    };
    let core = open_core(&path);
    assert_eq!(ledger(&core, A), before);
}

#[test]
fn rollback_restores_schema_rows_and_skips_consumed_values() {
    let (core, _g) = new_core("oid-rn-schema-rollback");
    let mut s = session();
    run(&core, A, &mut s, "CREATE SCHEMA keep");
    let base = ledger(&core, A);
    let mut highest = max_oid(&base);
    // 0: ROLLBACK、1: 書き込み前の SAVEPOINT、2: 書き込み後の SAVEPOINT。
    for mode in 0..3 {
        let mut txn = core.new_session_transaction();
        txn_run(&core, A, &mut s, &mut txn, "BEGIN");
        if mode == 2 {
            txn_run(&core, A, &mut s, &mut txn, "CREATE SEQUENCE keep.q");
        }
        // 書き込み前の Tx は writer を持たないため、確定済みの内容が残る状態になる。
        let kept = if mode == 2 {
            ledger_in_txn(&txn, A)
        } else {
            base.clone()
        };
        if mode > 0 {
            txn_run(&core, A, &mut s, &mut txn, "SAVEPOINT sp");
        }
        txn_run(&core, A, &mut s, &mut txn, "CREATE SCHEMA gone");
        let made = max_oid(&ledger_in_txn(&txn, A));
        assert!(made > highest, "mode {mode}");
        highest = made;
        if mode < 2 {
            txn_run(&core, A, &mut s, &mut txn, "DROP SCHEMA keep");
        }
        if mode == 0 {
            txn_run(&core, A, &mut s, &mut txn, "ROLLBACK");
            assert_eq!(ledger(&core, A), base);
        } else {
            txn_run(&core, A, &mut s, &mut txn, "ROLLBACK TO sp");
            assert_eq!(sorted(ledger_in_txn(&txn, A)), sorted(kept), "mode {mode}");
            txn_run(&core, A, &mut s, &mut txn, "ROLLBACK");
        }
        assert_eq!(ledger(&core, A), base, "mode {mode}");
    }
    run(&core, A, &mut s, "CREATE SCHEMA next");
    assert!(max_oid(&ledger(&core, A)) > highest);
    assert_ledger_consistent(&core, A);
}
