//! SCHEMA 配下の作成・削除と OID 台帳の結線（Issue #4376）の単体テスト。
//!
//! 作成・削除・失敗・テナント独立（R1）・先取り・カタログの閉鎖を SQL 経由で固定する。

use super::EngineCore;
use crate::catalog::oid_alloc::{OID_LEDGER_SCOPE_NAME, OID_RANGE_EXHAUSTED};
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

fn new_core(tag: &str) -> (EngineCore, CleanupGuard) {
    new_core_with(tag, false)
}

fn new_core_with(tag: &str, change_log: bool) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(tag);
    let guard = CleanupGuard(path.clone());
    let mut storage = Storage::open(&path).expect("open storage");
    if change_log {
        storage.enable_change_log().expect("enable change log");
    }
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
fn ledger(core: &EngineCore, scope: &str) -> Vec<(u32, OidObjectKind, String)> {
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

/// スコープの逆引き全件 `(oid, kind, key)`。
fn ledger_all(core: &EngineCore, scope: &str) -> Vec<(u32, OidObjectKind, String)> {
    let r = core.storage.db().begin_read().expect("read");
    scan_reverse_in_txn(&r, scope, TENANT_OID_MIN, TENANT_OID_MAX, MAX_REVERSE_SCAN).expect("scan")
}

fn kinds(rows: &[(u32, OidObjectKind, String)]) -> Vec<u8> {
    let mut k: Vec<u8> = rows.iter().map(|(_, k, _)| k.to_code()).collect();
    k.sort_unstable();
    k
}

/// 払い出し器を「枠が無い状態」にする。台帳と衝突しないよう、既存の最大値の次から始める。
fn drain_headroom(core: &EngineCore, scope: &str) {
    let next = ledger_all(core, scope)
        .iter()
        .map(|r| r.0 + 1)
        .max()
        .unwrap_or(TENANT_OID_MIN);
    core.storage
        .oid_allocator()
        .set_state_for_test(scope, next, next);
}

fn oid_by_kind(rows: &[(u32, OidObjectKind, String)], kind: OidObjectKind) -> u32 {
    rows.iter().find(|r| r.1 == kind).expect("row of kind").0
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

fn create_all_kinds(core: &EngineCore, tenant: &str, s: &mut SessionState) {
    for sql in [
        "CREATE SCHEMA s",
        "CREATE TABLE s.t (a TEXT, n SERIAL)",
        "CREATE VIEW s.v AS SELECT a FROM s.t",
        "CREATE INDEX i ON s.t (a)",
        "CREATE MATERIALIZED VIEW s.m AS SELECT a FROM s.t",
        "CREATE SEQUENCE s.q",
        "CREATE TYPE s.e AS ENUM ('x')",
    ] {
        run(core, tenant, s, sql);
    }
}

#[test]
fn schema_objects_get_one_oid_each_in_the_tenant_range() {
    let (core, _g) = new_core("oid-ddl-create");
    let mut s = session();
    create_all_kinds(&core, A, &mut s);
    let rows = ledger(&core, A);
    // SCHEMA・表・暗黙 SEQUENCE（n の SERIAL）・SEQUENCE・ビュー・matview・索引・ENUM。
    let mut want = vec![
        OidObjectKind::Schema,
        OidObjectKind::Table,
        OidObjectKind::Sequence,
        OidObjectKind::Sequence,
        OidObjectKind::View,
        OidObjectKind::MaterializedView,
        OidObjectKind::Index,
        OidObjectKind::EnumType,
    ]
    .into_iter()
    .map(OidObjectKind::to_code)
    .collect::<Vec<_>>();
    want.sort_unstable();
    assert_eq!(kinds(&rows), want);
    let mut oids: Vec<u32> = rows.iter().map(|r| r.0).collect();
    oids.sort_unstable();
    oids.dedup();
    assert_eq!(oids.len(), rows.len());
    assert!(oids
        .iter()
        .all(|o| (TENANT_OID_MIN..=TENANT_OID_MAX).contains(o)));
}

#[test]
fn public_objects_and_noop_ddl_do_not_touch_the_ledger() {
    let (core, _g) = new_core("oid-ddl-public");
    let mut s = session();
    for sql in [
        "CREATE TABLE p (a TEXT)",
        "CREATE VIEW pv AS SELECT a FROM p",
        "CREATE INDEX pi ON p (a)",
        "CREATE SEQUENCE pq",
        "CREATE TYPE pe AS ENUM ('x')",
    ] {
        run(&core, A, &mut s, sql);
    }
    assert!(ledger_all(&core, A).is_empty());
    assert!(
        !scope_table_exists(&core),
        "public-only DDL must not prefetch"
    );

    run(&core, A, &mut s, "CREATE SCHEMA s");
    run(&core, A, &mut s, "CREATE TABLE s.t (a TEXT)");
    let before = ledger(&core, A);
    assert_eq!(before.len(), 2);
    run(&core, A, &mut s, "CREATE TABLE IF NOT EXISTS s.t (a TEXT)");
    run(&core, A, &mut s, "CREATE VIEW s.v AS SELECT a FROM s.t");
    let with_view = ledger(&core, A);
    run(
        &core,
        A,
        &mut s,
        "CREATE OR REPLACE VIEW s.v AS SELECT a FROM s.t",
    );
    run(&core, A, &mut s, "TRUNCATE TABLE s.t");
    assert_eq!(ledger(&core, A), with_view);
    // IF NOT EXISTS は払い出さない（次の作成が直前の OID の次になる）。
    let last = ledger_all(&core, A).iter().map(|r| r.0).max().expect("max");
    run(&core, A, &mut s, "CREATE SEQUENCE s.q");
    let q = ledger(&core, A)
        .into_iter()
        .find(|r| r.1 == OidObjectKind::Sequence)
        .expect("seq");
    assert_eq!(q.0, last + 1);
}

#[test]
fn drops_remove_rows_and_values_are_not_reused() {
    let (core, _g) = new_core("oid-ddl-drop");
    let mut s = session();
    create_all_kinds(&core, A, &mut s);
    let max_before = ledger_all(&core, A).iter().map(|r| r.0).max().expect("max");
    for sql in [
        "DROP MATERIALIZED VIEW s.m",
        "DROP VIEW s.v",
        "DROP INDEX s.i",
        "DROP SEQUENCE s.q",
        "DROP TYPE s.e",
    ] {
        run(&core, A, &mut s, sql);
    }
    // SCHEMA・表・暗黙 SEQUENCE だけが残る。
    assert_eq!(ledger(&core, A).len(), 3);
    run(&core, A, &mut s, "DROP TABLE s.t");
    assert_eq!(
        kinds(&ledger_all(&core, A)),
        vec![OidObjectKind::Schema.to_code()]
    );
    run(&core, A, &mut s, "CREATE TABLE s.t (a TEXT)");
    let rows = ledger(&core, A);
    assert_eq!(rows.len(), 2);
    assert!(
        oid_by_kind(&rows, OidObjectKind::Table) > max_before,
        "dropped values must not be reused"
    );
}

#[test]
fn cascading_drops_clear_every_dependent_row() {
    let (core, _g) = new_core("oid-ddl-cascade");
    let mut s = session();
    create_all_kinds(&core, A, &mut s);
    run(&core, A, &mut s, "DROP TABLE s.t CASCADE");
    // 残るのは SCHEMA と、表に属さない SEQUENCE と ENUM 型。
    assert_eq!(
        kinds(&ledger(&core, A)),
        vec![
            OidObjectKind::Schema.to_code(),
            OidObjectKind::Sequence.to_code(),
            OidObjectKind::EnumType.to_code()
        ]
    );
    run(&core, A, &mut s, "DROP SCHEMA s CASCADE");
    assert!(ledger_all(&core, A).is_empty());

    // DROP COLUMN は列を含む索引と、列が所有する SEQUENCE を道連れにする。
    for sql in [
        "CREATE SCHEMA s",
        "CREATE TABLE s.t (a TEXT, b TEXT, n SERIAL)",
        "CREATE INDEX i ON s.t (a)",
    ] {
        run(&core, A, &mut s, sql);
    }
    assert_eq!(ledger(&core, A).len(), 4);
    run(&core, A, &mut s, "ALTER TABLE s.t DROP COLUMN a");
    assert_eq!(ledger(&core, A).len(), 3);
    run(&core, A, &mut s, "ALTER TABLE s.t DROP COLUMN n");
    assert_eq!(
        kinds(&ledger(&core, A)),
        vec![
            OidObjectKind::Schema.to_code(),
            OidObjectKind::Table.to_code()
        ]
    );
}

#[test]
fn failed_ddl_leaves_no_rows() {
    let (core, _g) = new_core("oid-ddl-fail");
    let mut s = session();
    run(&core, A, &mut s, "CREATE SCHEMA s");
    run(&core, A, &mut s, "CREATE TABLE s.t (a TEXT)");
    let before = ledger(&core, A);
    assert_eq!(code(&core, A, &mut s, "CREATE TABLE s.t (a TEXT)"), "42P07");
    assert_eq!(
        code(
            &core,
            A,
            &mut s,
            "CREATE TABLE s.u (a TEXT, b INT REFERENCES s.nope (id))"
        ),
        "42P01"
    );
    assert_eq!(ledger(&core, A), before);
    let mut plain = SessionState::default();
    assert_eq!(
        code(&core, A, &mut plain, "CREATE TABLE s.w (a TEXT)"),
        "42501"
    );
    assert_eq!(ledger(&core, A), before);

    // 明示 Tx の ROLLBACK・失敗後の巻き戻しでも行は残らない。
    let mut txn = core.new_session_transaction();
    txn_run(&core, A, &mut s, &mut txn, "BEGIN");
    txn_run(&core, A, &mut s, &mut txn, "CREATE TABLE s.x (a TEXT)");
    txn_run(&core, A, &mut s, &mut txn, "SAVEPOINT sp");
    txn_run(&core, A, &mut s, &mut txn, "CREATE TABLE s.y (a TEXT)");
    txn_run(&core, A, &mut s, &mut txn, "ROLLBACK TO sp");
    txn_run(&core, A, &mut s, &mut txn, "ROLLBACK");
    assert_eq!(ledger(&core, A), before);
    // 失敗で消費した値は再利用されない。
    run(&core, A, &mut s, "CREATE TABLE s.z (a TEXT)");
    let max_before = before.iter().map(|r| r.0).max().expect("max");
    let z = ledger(&core, A)
        .into_iter()
        .map(|r| r.0)
        .max()
        .expect("max");
    assert!(z > max_before + 1, "rolled back OIDs must be skipped");
}

#[test]
fn another_tenants_activity_never_moves_this_tenants_oids() {
    let (core, _g) = new_core("oid-ddl-r1");
    let mut s = session();
    for t in [A, B] {
        run(&core, t, &mut s, "CREATE SCHEMA s");
    }
    run(&core, A, &mut s, "CREATE TABLE s.t (a TEXT)");
    let a_before = ledger(&core, A);
    assert_eq!(a_before.len(), 2);
    // B の作成・削除・ROLLBACK・SAVEPOINT の巻き戻し・失敗。
    run(&core, B, &mut s, "CREATE TABLE s.t (a TEXT)");
    run(&core, B, &mut s, "CREATE TABLE s.u (a TEXT)");
    run(&core, B, &mut s, "DROP TABLE s.t");
    let mut txn = core.new_session_transaction();
    txn_run(&core, B, &mut s, &mut txn, "BEGIN");
    txn_run(&core, B, &mut s, &mut txn, "CREATE TABLE s.r (a TEXT)");
    txn_run(&core, B, &mut s, &mut txn, "SAVEPOINT sp");
    txn_run(&core, B, &mut s, &mut txn, "CREATE TABLE s.r2 (a TEXT)");
    txn_run(&core, B, &mut s, &mut txn, "ROLLBACK TO sp");
    txn_run(&core, B, &mut s, &mut txn, "ROLLBACK");
    assert_eq!(code(&core, B, &mut s, "CREATE TABLE s.u (a TEXT)"), "42P07");
    assert_eq!(ledger(&core, A), a_before);
    // A の次の作成は直前の値 + 1。
    run(&core, A, &mut s, "CREATE TABLE s.t2 (a TEXT)");
    // 表の直後に行型・配列型が続くので、次の表は表の OID + 3。
    let last = oid_by_kind(&a_before, OidObjectKind::Table) + 2;
    assert!(ledger(&core, A).iter().any(|r| r.0 == last + 1));
    // B の範囲はそれぞれ自分の開始位置から始まる。
    assert!(ledger(&core, B).iter().all(|r| r.0 >= TENANT_OID_MIN));
}

#[test]
fn exhausted_scope_rejects_schema_ddl_only() {
    let (core, _g) = new_core("oid-ddl-exhaust");
    let mut s = session();
    run(&core, A, &mut s, "CREATE SCHEMA s");
    run(&core, B, &mut s, "CREATE SCHEMA s");
    core.storage
        .oid_allocator()
        .set_state_for_test(A, TENANT_OID_MAX + 1, TENANT_OID_MAX + 1);
    for sql in [
        "CREATE TABLE s.t (a TEXT)",
        "CREATE SEQUENCE s.q",
        "CREATE TYPE s.e AS ENUM ('x')",
    ] {
        let e = core
            .execute_sql_in_session(&ctx(A), &mut s, sql)
            .expect_err(sql);
        assert_eq!(e.wire_code(), "54000", "{sql}");
        assert!(e.to_string().contains(OID_RANGE_EXHAUSTED), "{sql}");
    }
    assert_eq!(
        kinds(&ledger_all(&core, A)),
        vec![OidObjectKind::Schema.to_code()]
    );
    // public と他テナントは通る。
    run(&core, A, &mut s, "CREATE TABLE p (a TEXT)");
    run(&core, B, &mut s, "CREATE TABLE s.t (a TEXT)");
    // 明示 Tx の中でも同じ SQLSTATE。
    let mut txn = core.new_session_transaction();
    txn_run(&core, A, &mut s, &mut txn, "BEGIN");
    let e = core
        .execute_sql_in_txn(&ctx(A), &mut s, &mut txn, "CREATE TABLE s.t (a TEXT)")
        .expect_err("exhausted");
    assert_eq!(e.wire_code(), "54000");
}

/// 新しいプロセス（空の払い出し状態）での最初の作成が、入口ごとに 1 回で通る。
#[test]
fn first_use_succeeds_in_autocommit() {
    let (core, _g) = new_core("oid-ddl-first-auto");
    let mut s = session();
    run(&core, A, &mut s, "CREATE SCHEMA s");
    run(&core, A, &mut s, "CREATE TABLE s.t (a TEXT)");
    assert_eq!(ledger(&core, A).len(), 2);
}

#[test]
fn first_use_succeeds_in_explicit_txn_after_other_writes() {
    let (core, _g) = new_core("oid-ddl-first-txn");
    let mut s = session();
    run(&core, A, &mut s, "CREATE SCHEMA s");
    run(&core, A, &mut s, "CREATE TABLE p (a TEXT)");
    // 先取りの枠が無い状態で、DML の後に DDL を流す。
    drain_headroom(&core, A);
    let mut txn = core.new_session_transaction();
    txn_run(&core, A, &mut s, &mut txn, "BEGIN");
    txn_run(&core, A, &mut s, &mut txn, "SELECT a FROM p");
    txn_run(&core, A, &mut s, &mut txn, "CREATE TABLE s.t (a TEXT)");
    txn_run(&core, A, &mut s, &mut txn, "COMMIT");
    assert_eq!(ledger(&core, A).len(), 2);
}

#[test]
fn first_use_succeeds_in_implicit_txn() {
    let (core, _g) = new_core("oid-ddl-first-implicit");
    let mut s = session();
    assert!(s.bind_resolution_tenant(A));
    run(&core, A, &mut s, "CREATE SCHEMA s");
    let mut txn = core.new_session_transaction();
    core.begin_implicit_transaction(&mut txn, &s)
        .expect("begin implicit");
    txn_run(&core, A, &mut s, &mut txn, "CREATE TABLE s.t (a TEXT)");
    txn_run(&core, A, &mut s, &mut txn, "CREATE TABLE s.u (a TEXT)");
    txn.commit_implicit(&mut s).expect("commit");
    assert_eq!(ledger(&core, A).len(), 3);
}

// tracked: #3345, #3346
#[test]
fn catalog_reads_stay_rejected_after_ddl() {
    let (core, _g) = new_core("oid-ddl-catalog");
    let mut s = session();
    create_all_kinds(&core, A, &mut s);
    for sql in [
        "SELECT * FROM pg_catalog.pg_class",
        "SELECT * FROM information_schema.tables",
    ] {
        assert_eq!(code(&core, A, &mut s, sql), "0A000", "{sql}");
    }
}

/// 先取りの commit が `40001`（書き込み時直列化検査）を誘発しない。自分の Tx の先取りと、他の Tx が待つ間の
/// 先取りの両方を、変更ログの有無で確かめる。
#[test]
fn prefetch_commit_does_not_raise_serialization_failure() {
    for change_log in [false, true] {
        let (core, _g) = new_core_with(&format!("oid-ddl-40001-{change_log}"), change_log);
        let mut s = session();
        for t in [A, B] {
            run(&core, t, &mut s, "CREATE SCHEMA s");
        }
        run(&core, A, &mut s, "CREATE TABLE p (a TEXT)");
        // 他セッションの Tx が読んだ後、別セッションの先取りと DDL が commit される。
        let mut s1 = session();
        let mut txn = core.new_session_transaction();
        txn_run(&core, A, &mut s1, &mut txn, "BEGIN");
        txn_run(&core, A, &mut s1, &mut txn, "SELECT a FROM p");
        let mut s2 = session();
        run(&core, B, &mut s2, "CREATE TABLE s.x (a TEXT)");
        // 自分の Tx の最初の書き込みで先取りが走る（B は先取り済み、A は未先取りの状態にしてから）。
        drain_headroom(&core, A);
        txn_run(&core, A, &mut s1, &mut txn, "CREATE TABLE s.y (a TEXT)");
        txn_run(&core, A, &mut s1, &mut txn, "COMMIT");
        assert_eq!(ledger(&core, A).len(), 2, "change_log={change_log}");
    }
}

/// 権限のないセッションは先取りの commit を起こさず、本来の `42501` で失敗する。
#[test]
fn denied_ddl_does_not_prefetch() {
    let (core, _g) = new_core("oid-ddl-denied-prefetch");
    // guard の無い直接の作成なので、台帳の表はまだ無い。
    core.storage
        .create_schema(A, "s", false)
        .expect("create schema");
    assert!(!scope_table_exists(&core));
    let mut denied = SessionState::default();
    assert_eq!(
        code(&core, A, &mut denied, "CREATE TABLE s.t (a TEXT)"),
        "42501"
    );
    assert_eq!(code(&core, A, &mut denied, "CREATE SCHEMA x"), "42501");
    assert!(!scope_table_exists(&core));
}

/// 停止中は OID を要る作成だけが `55000`。DML・明示 Tx の書き込み・`public` 向け DDL は拒否しない。
#[test]
fn suspended_rejects_only_oid_allocating_ddl() {
    let (core, _g) = new_core("oid-ddl-suspended");
    let mut s = session();
    run(&core, A, &mut s, "CREATE SCHEMA s");
    run(&core, A, &mut s, "CREATE TABLE p (a TEXT)");
    let mut core = core;
    core.storage
        .advance_restore_generation_with_floor(0)
        .expect("advance");
    core.storage
        .oid_allocator()
        .set_state_for_test(A, TENANT_OID_MIN, TENANT_OID_MIN);
    run(&core, A, &mut s, "INSERT INTO p (a) VALUES ('x')");
    run(&core, A, &mut s, "CREATE TABLE q (a TEXT)");
    let mut txn = core.new_session_transaction();
    txn_run(&core, A, &mut s, &mut txn, "BEGIN");
    txn_run(&core, A, &mut s, &mut txn, "INSERT INTO p (a) VALUES ('y')");
    txn_run(&core, A, &mut s, &mut txn, "UPDATE p SET a = 'z'");
    txn_run(&core, A, &mut s, &mut txn, "COMMIT");
    assert_eq!(code(&core, A, &mut s, "CREATE TABLE s.t (a TEXT)"), "55000");
    assert_eq!(
        kinds(&ledger_all(&core, A)),
        vec![OidObjectKind::Schema.to_code()]
    );
}

/// 待たない取得で writer を得た明示 Tx でも、先取りの枠が確保され SCHEMA 配下の作成が `54000` にならない。
#[test]
fn nowait_writer_txn_can_create_schema_objects() {
    {
        let lock = "LOCK TABLE p IN ACCESS EXCLUSIVE MODE NOWAIT";
        let (core, _g) = new_core("oid-ddl-nowait");
        let mut s = session();
        run(&core, A, &mut s, "CREATE SCHEMA s");
        run(&core, A, &mut s, "CREATE TABLE p (a TEXT)");
        drain_headroom(&core, A);
        let mut txn = core.new_session_transaction();
        txn_run(&core, A, &mut s, &mut txn, "BEGIN");
        txn_run(&core, A, &mut s, &mut txn, lock);
        txn_run(&core, A, &mut s, &mut txn, "CREATE TABLE s.t (a TEXT)");
        txn_run(&core, A, &mut s, &mut txn, "COMMIT");
        assert_eq!(ledger(&core, A).len(), 2, "{lock}");
    }
}

/// 種別ごとの `(kind, oid)` の組（キーを除いた多重集合）。
fn oids_by_kind(rows: &[(u32, OidObjectKind, String)]) -> Vec<(u8, u32)> {
    let mut v: Vec<(u8, u32)> = rows.iter().map(|(o, k, _)| (k.to_code(), *o)).collect();
    v.sort_unstable();
    v
}

#[test]
fn rename_and_set_schema_keep_oids_and_drop_leaves_no_rows() {
    let (core, _g) = new_core("oid-ddl-rename");
    let mut s = session();
    for sql in [
        "CREATE SCHEMA s",
        "CREATE SCHEMA s2",
        "CREATE TABLE s.t (a TEXT, n SERIAL)",
        "CREATE INDEX i ON s.t (a)",
        "CREATE SEQUENCE s.q",
    ] {
        run(&core, A, &mut s, sql);
    }
    let before = ledger(&core, A);
    assert_eq!(before.len(), 6);

    // 明示 Tx の ROLLBACK では台帳も元に戻る。
    let mut txn = core.new_session_transaction();
    txn_run(&core, A, &mut s, &mut txn, "BEGIN");
    txn_run(&core, A, &mut s, &mut txn, "ALTER TABLE s.t RENAME TO u");
    txn_run(&core, A, &mut s, &mut txn, "ROLLBACK");
    assert_eq!(ledger(&core, A), before);

    for sql in [
        "ALTER TABLE s.t RENAME TO u",
        "ALTER SEQUENCE s.q RENAME TO r",
        "ALTER TABLE s.u SET SCHEMA s2",
    ] {
        run(&core, A, &mut s, sql);
    }
    let after = ledger(&core, A);
    // 改名・移動の前後で、どの種別の OID も変わらず、キーだけが付け替わる。
    assert_eq!(oids_by_kind(&after), oids_by_kind(&before));
    let keys = |rows: &[(u32, OidObjectKind, String)]| {
        let mut k: Vec<String> = rows.iter().map(|r| r.2.clone()).collect();
        k.sort_unstable();
        k
    };
    assert_ne!(keys(&after), keys(&before));

    run(&core, A, &mut s, "DROP TABLE s2.u");
    run(&core, A, &mut s, "DROP SEQUENCE s.r");
    assert_eq!(
        kinds(&ledger_all(&core, A)),
        vec![OidObjectKind::Schema.to_code(); 2],
        "renamed objects must leave no rows behind after DROP"
    );
}

/// SCHEMA を持たないテナントの DML だけの明示 Tx は、先取りの commit を作らない（Issue #4462）。
#[test]
fn schemaless_explicit_dml_txn_skips_prefetch_commit() {
    for change_log in [false, true] {
        let (core, _g) = new_core_with(&format!("oid-ddl-skip-{change_log}"), change_log);
        let mut s = session();
        run(&core, A, &mut s, "CREATE TABLE p (a TEXT)");
        let before = core.storage.write_txn_creations();
        let mut txn = core.new_session_transaction();
        txn_run(&core, A, &mut s, &mut txn, "BEGIN");
        txn_run(&core, A, &mut s, &mut txn, "INSERT INTO p (a) VALUES ('x')");
        txn_run(&core, A, &mut s, &mut txn, "UPDATE p SET a = 'y'");
        txn_run(&core, A, &mut s, &mut txn, "COMMIT");
        assert_eq!(
            core.storage.write_txn_creations(),
            before + 1,
            "change_log={change_log}"
        );
        assert!(!scope_table_exists(&core), "change_log={change_log}");
    }
}

/// 省いた Tx の後から払い出しを要する文（`CREATE SCHEMA`）が来たら固定文言の `54000` で拒否し、再試行は先取りして成功する。
#[test]
fn skipped_prefetch_then_allocating_ddl_fails_closed_and_retry_converges() {
    let (core, _g) = new_core("oid-ddl-skip-retry");
    let mut s = session();
    run(&core, A, &mut s, "CREATE TABLE p (a TEXT)");
    let attempt = |s: &mut SessionState| {
        let mut txn = core.new_session_transaction();
        txn_run(&core, A, s, &mut txn, "BEGIN");
        txn_run(&core, A, s, &mut txn, "INSERT INTO p (a) VALUES ('x')");
        let err = core
            .execute_sql_in_txn(&ctx(A), s, &mut txn, "CREATE SCHEMA s")
            .err();
        (txn, err)
    };
    let (mut txn, err) = attempt(&mut s);
    let err = err.expect("allocation must be rejected");
    assert_eq!(err.wire_code(), "54000");
    assert!(err
        .to_string()
        .ends_with("too many object identifiers requested in one transaction"));
    txn_run(&core, A, &mut s, &mut txn, "ROLLBACK");
    assert!(ledger_all(&core, A).is_empty());
    // 再試行: 未充足の要求があるため先取りして成功する。
    let mut txn = core.new_session_transaction();
    txn_run(&core, A, &mut s, &mut txn, "BEGIN");
    txn_run(&core, A, &mut s, &mut txn, "INSERT INTO p (a) VALUES ('x')");
    txn_run(&core, A, &mut s, &mut txn, "CREATE SCHEMA s");
    txn_run(&core, A, &mut s, &mut txn, "CREATE TABLE s.t (a TEXT)");
    txn_run(&core, A, &mut s, &mut txn, "COMMIT");
    assert_eq!(ledger(&core, A).len(), 2);
}

/// DDL から始まる明示 Tx は、SCHEMA を持たないテナントでも初回から成功する。
#[test]
fn schemaless_explicit_txn_starting_with_ddl_succeeds_first_time() {
    let (core, _g) = new_core("oid-ddl-skip-ddl-first");
    let mut s = session();
    let mut txn = core.new_session_transaction();
    txn_run(&core, A, &mut s, &mut txn, "BEGIN");
    txn_run(&core, A, &mut s, &mut txn, "CREATE SCHEMA s");
    txn_run(&core, A, &mut s, &mut txn, "CREATE TABLE s.t (a TEXT)");
    txn_run(&core, A, &mut s, &mut txn, "COMMIT");
    assert_eq!(ledger(&core, A).len(), 2);
}

/// 判定は自テナントの状態だけで決まる。他テナントが SCHEMA を持っていても、A の省略・拒否は変わらない。
#[test]
fn skip_decision_ignores_other_tenants_state() {
    let (core, _g) = new_core("oid-ddl-skip-tenants");
    let mut s = session();
    run(&core, B, &mut s, "CREATE SCHEMA s");
    run(&core, B, &mut s, "CREATE TABLE s.x (a TEXT)");
    run(&core, A, &mut s, "CREATE TABLE p (a TEXT)");
    let before = core.storage.write_txn_creations();
    let mut txn = core.new_session_transaction();
    txn_run(&core, A, &mut s, &mut txn, "BEGIN");
    txn_run(&core, A, &mut s, &mut txn, "INSERT INTO p (a) VALUES ('x')");
    txn_run(&core, A, &mut s, &mut txn, "COMMIT");
    assert_eq!(core.storage.write_txn_creations(), before + 1);
    // 逆向き: A が SCHEMA を持てば、B が持たなくても A は先取りする。
    run(&core, A, &mut s, "CREATE SCHEMA s");
    drain_headroom(&core, A);
    let mut txn = core.new_session_transaction();
    txn_run(&core, A, &mut s, &mut txn, "BEGIN");
    txn_run(&core, A, &mut s, &mut txn, "INSERT INTO p (a) VALUES ('x')");
    txn_run(&core, A, &mut s, &mut txn, "CREATE TABLE s.t (a TEXT)");
    txn_run(&core, A, &mut s, &mut txn, "COMMIT");
    assert_eq!(ledger(&core, A).len(), 2);
}

/// `NOWAIT` の `LOCK TABLE` 起点でも省き、後続の DML は成功する。
#[test]
fn nowait_lock_in_schemaless_tenant_skips_prefetch() {
    let (core, _g) = new_core("oid-ddl-skip-nowait");
    let mut s = session();
    run(&core, A, &mut s, "CREATE TABLE p (a TEXT)");
    let before = core.storage.write_txn_creations();
    let mut txn = core.new_session_transaction();
    txn_run(&core, A, &mut s, &mut txn, "BEGIN");
    txn_run(
        &core,
        A,
        &mut s,
        &mut txn,
        "LOCK TABLE p IN ACCESS EXCLUSIVE MODE NOWAIT",
    );
    txn_run(&core, A, &mut s, &mut txn, "INSERT INTO p (a) VALUES ('x')");
    txn_run(&core, A, &mut s, &mut txn, "COMMIT");
    assert_eq!(core.storage.write_txn_creations(), before + 1);
    assert!(!scope_table_exists(&core));
}

fn schema_rows(rows: &[(u32, OidObjectKind, String)]) -> Vec<(u32, String)> {
    rows.iter()
        .filter(|r| r.1 == OidObjectKind::Schema)
        .map(|r| (r.0, r.2.clone()))
        .collect()
}

/// 全経路の `CREATE SCHEMA` が、新しい DB の最初の 1 回で SCHEMA 自体の行を 1 件作る。
#[test]
fn every_create_schema_path_assigns_one_oid() {
    for (i, sql) in [
        "CREATE SCHEMA s",
        "CREATE SCHEMA IF NOT EXISTS s",
        "CREATE SCHEMA s CREATE TABLE t (a TEXT)",
    ]
    .into_iter()
    .enumerate()
    {
        let (core, _g) = new_core(&format!("oid-schema-auto-{i}"));
        let mut s = session();
        run(&core, A, &mut s, sql);
        assert_eq!(schema_rows(&ledger_all(&core, A)).len(), 1, "{sql}");

        let (core, _g) = new_core(&format!("oid-schema-txn-{i}"));
        let mut txn = core.new_session_transaction();
        txn_run(&core, A, &mut s, &mut txn, "BEGIN");
        txn_run(&core, A, &mut s, &mut txn, sql);
        let inside = {
            let w = txn.write_txn().expect("writer");
            scan_reverse_in_txn(w, A, TENANT_OID_MIN, TENANT_OID_MAX, MAX_REVERSE_SCAN)
                .expect("scan")
        };
        assert_eq!(schema_rows(&inside).len(), 1, "{sql}");
        txn_run(&core, A, &mut s, &mut txn, "COMMIT");
        assert_eq!(schema_rows(&ledger_all(&core, A)), schema_rows(&inside));

        let (core, _g) = new_core(&format!("oid-schema-implicit-{i}"));
        let mut s = session();
        assert!(s.bind_resolution_tenant(A));
        let mut txn = core.new_session_transaction();
        core.begin_implicit_transaction(&mut txn, &s)
            .expect("begin implicit");
        txn_run(&core, A, &mut s, &mut txn, sql);
        txn.commit_implicit(&mut s).expect("commit");
        assert_eq!(schema_rows(&ledger_all(&core, A)).len(), 1, "{sql}");
    }
}

#[test]
fn noop_and_rejected_create_schema_allocate_nothing() {
    let (core, _g) = new_core("oid-schema-rejected");
    let mut s = session();
    run(&core, A, &mut s, "CREATE SCHEMA IF NOT EXISTS public");
    assert_eq!(code(&core, A, &mut s, "CREATE SCHEMA pg_x"), "42939");
    assert_eq!(code(&core, A, &mut s, "CREATE SCHEMA public"), "42P06");
    assert!(
        !scope_table_exists(&core),
        "rejected names must not prefetch"
    );

    run(&core, A, &mut s, "CREATE SCHEMA s");
    let before = ledger_all(&core, A);
    let state = core.storage.oid_allocator().state_for_test(A);
    run(&core, A, &mut s, "CREATE SCHEMA IF NOT EXISTS s");
    assert_eq!(code(&core, A, &mut s, "CREATE SCHEMA s"), "42P06");
    assert_eq!(ledger_all(&core, A), before);
    assert_eq!(core.storage.oid_allocator().state_for_test(A), state);

    // 要素の作成に失敗した要素つき作成は、SCHEMA も行も残さない。
    assert_eq!(
        code(
            &core,
            A,
            &mut s,
            "CREATE SCHEMA u CREATE TABLE t (a TEXT) CREATE TABLE t (a TEXT)"
        ),
        "42P07"
    );
    assert_eq!(ledger_all(&core, A), before);
    assert_eq!(code(&core, A, &mut s, "DROP SCHEMA u"), "3F000");
    // 失敗は払い出しの後に起きている（消費した値は欠番になり、次の SCHEMA は飛ばした値を得る）。
    let max_before = before.iter().map(|r| r.0).max().expect("max");
    run(&core, A, &mut s, "CREATE SCHEMA v");
    let next = schema_rows(&ledger_all(&core, A))
        .iter()
        .map(|r| r.0)
        .max()
        .expect("max");
    assert!(next > max_before + 1, "{next} vs {max_before}");
}

#[test]
fn drop_schema_removes_its_row_and_never_reuses_the_value() {
    for (i, drop_sql) in ["DROP SCHEMA s", "DROP SCHEMA s CASCADE"]
        .into_iter()
        .enumerate()
    {
        let (core, _g) = new_core(&format!("oid-schema-drop-{i}"));
        let mut s = session();
        run(&core, A, &mut s, "CREATE SCHEMA s");
        let first = schema_rows(&ledger_all(&core, A))[0].0;
        run(&core, A, &mut s, drop_sql);
        assert!(ledger_all(&core, A).is_empty(), "{drop_sql}");
        run(&core, A, &mut s, "CREATE SCHEMA s");
        assert!(schema_rows(&ledger_all(&core, A))[0].0 > first);
        // 中身のある RESTRICT は拒否され、行が残る。
        run(&core, A, &mut s, "CREATE TABLE s.t (a TEXT)");
        let before = ledger_all(&core, A);
        assert_eq!(code(&core, A, &mut s, "DROP SCHEMA s"), "2BP01");
        assert_eq!(ledger_all(&core, A), before);
        run(&core, A, &mut s, "DROP SCHEMA s CASCADE");
        assert!(ledger_all(&core, A).is_empty());
    }
}

#[test]
fn suspended_and_exhausted_reject_new_schemas_only() {
    let (core, _g) = new_core("oid-schema-suspended");
    let mut s = session();
    run(&core, A, &mut s, "CREATE SCHEMA s");
    let mut core = core;
    core.storage
        .advance_restore_generation_with_floor(0)
        .expect("advance");
    for sql in ["CREATE SCHEMA u", "CREATE SCHEMA u CREATE TABLE t (a TEXT)"] {
        assert_eq!(code(&core, A, &mut s, sql), "55000", "{sql}");
    }
    assert_eq!(code(&core, A, &mut s, "DROP SCHEMA u"), "3F000");
    run(&core, A, &mut s, "CREATE SCHEMA IF NOT EXISTS s");
    run(&core, A, &mut s, "ALTER SCHEMA s RENAME TO s2");
    run(&core, A, &mut s, "DROP SCHEMA s2");
    assert!(ledger_all(&core, A).is_empty());

    let (core, _g) = new_core("oid-schema-exhausted");
    core.storage
        .oid_allocator()
        .set_state_for_test(A, TENANT_OID_MAX + 1, TENANT_OID_MAX + 1);
    assert_eq!(code(&core, A, &mut s, "CREATE SCHEMA s"), "54000");
    assert_eq!(code(&core, A, &mut s, "DROP SCHEMA s"), "3F000");
}
