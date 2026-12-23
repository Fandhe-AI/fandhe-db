//! 制約・既定値・行型・配列型の従属物と OID 台帳の結線（Issue #4379）の単体テスト。
//!
//! 作成・ALTER・削除・失敗・テナント独立（R1）・一時表・停止中・カタログの閉鎖を SQL 経由で固定する。

use super::EngineCore;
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

fn ledger(core: &EngineCore, scope: &str) -> Rows {
    let r = core.storage.db().begin_read().expect("read");
    scan_reverse_in_txn(&r, scope, TENANT_OID_MIN, TENANT_OID_MAX, MAX_REVERSE_SCAN).expect("scan")
}

fn of_kind(rows: &Rows, kind: OidObjectKind) -> Rows {
    rows.iter().filter(|r| r.1 == kind).cloned().collect()
}

fn is_dependent(kind: OidObjectKind) -> bool {
    matches!(
        kind,
        OidObjectKind::Constraint
            | OidObjectKind::ColumnDefault
            | OidObjectKind::RowType
            | OidObjectKind::ArrayType
    )
}

/// 従属物の行（鍵つき）を OID 順で返す。
fn dependents(core: &EngineCore, scope: &str) -> Rows {
    ledger(core, scope)
        .into_iter()
        .filter(|r| is_dependent(r.1))
        .collect()
}

fn setup_parent(core: &EngineCore, tenant: &str, s: &mut SessionState) {
    run(core, tenant, s, "CREATE SCHEMA s");
    run(core, tenant, s, "CREATE TABLE s.p (id INTEGER PRIMARY KEY)");
}

const RICH_TABLE: &str = "CREATE TABLE s.t (id INTEGER PRIMARY KEY, a TEXT UNIQUE, \
     b INTEGER CHECK (b > 0), c INTEGER DEFAULT 5, d INTEGER DEFAULT 7, \
     pid INTEGER REFERENCES s.p (id))";

/// 外部キーを持たない版（参照先の表を要らない）。
const RICH_TABLE_NO_FK: &str = "CREATE TABLE s.u (id INTEGER PRIMARY KEY, a TEXT UNIQUE, \
     b INTEGER CHECK (b > 0), c INTEGER DEFAULT 5, d INTEGER DEFAULT 7)";

fn table_oid(rows: &Rows, name: &str) -> u32 {
    rows.iter()
        .find(|r| r.1 == OidObjectKind::Table && r.2.ends_with(&format!(".{name}")))
        .unwrap_or_else(|| panic!("no table {name}"))
        .0
}

#[test]
fn create_assigns_oids_to_constraints_defaults_row_and_array_types() {
    let (core, _g) = new_core("oid-dep-create");
    let mut s = session();
    setup_parent(&core, A, &mut s);
    run(&core, A, &mut s, RICH_TABLE);
    let rows = ledger(&core, A);
    let t = table_oid(&rows, "t");
    let p = format!("{t:010}");
    let constraints: Vec<String> = of_kind(&rows, OidObjectKind::Constraint)
        .into_iter()
        .map(|r| r.2)
        .filter(|k| k.starts_with(&p))
        .collect();
    assert_eq!(constraints.len(), 4, "{constraints:?}");
    assert!(constraints.contains(&format!("{p}/p")));
    for tag in ["u", "c", "f"] {
        assert_eq!(
            constraints
                .iter()
                .filter(|k| k.starts_with(&format!("{p}/{tag}/")))
                .count(),
            1,
            "{tag}"
        );
    }
    let defaults: Vec<String> = of_kind(&rows, OidObjectKind::ColumnDefault)
        .into_iter()
        .map(|r| r.2)
        .filter(|k| k.starts_with(&p))
        .collect();
    assert_eq!(defaults, vec![format!("{p}/3"), format!("{p}/4")]);
    // 行型は表の OID、配列型は行型の OID を鍵にする。
    let row_type = of_kind(&rows, OidObjectKind::RowType)
        .into_iter()
        .find(|r| r.2 == p)
        .expect("row type");
    assert_eq!(row_type.0, t + 1);
    assert!(rows
        .iter()
        .any(|r| r.1 == OidObjectKind::ArrayType && r.2 == format!("{:010}", row_type.0)));
    // すべての OID が互いに異なりテナントの範囲に収まる。
    let mut oids: Vec<u32> = rows.iter().map(|r| r.0).collect();
    oids.sort_unstable();
    oids.dedup();
    assert_eq!(oids.len(), rows.len());
    assert!(oids
        .iter()
        .all(|o| (TENANT_OID_MIN..=TENANT_OID_MAX).contains(o)));
}

#[test]
fn views_matviews_and_enum_types_get_row_and_array_types() {
    let (core, _g) = new_core("oid-dep-rel-types");
    let mut s = session();
    setup_parent(&core, A, &mut s);
    for sql in [
        "CREATE VIEW s.v AS SELECT id FROM s.p",
        "CREATE MATERIALIZED VIEW s.m AS SELECT id FROM s.p",
        "CREATE TYPE s.e AS ENUM ('x')",
        "CREATE SEQUENCE s.q",
        "CREATE INDEX i ON s.p (id)",
    ] {
        run(&core, A, &mut s, sql);
    }
    let rows = ledger(&core, A);
    // 表・ビュー・matview に行型と配列型、ENUM 型に配列型。索引・SEQUENCE には付かない。
    assert_eq!(of_kind(&rows, OidObjectKind::RowType).len(), 3);
    assert_eq!(of_kind(&rows, OidObjectKind::ArrayType).len(), 4);
    let e = rows
        .iter()
        .find(|r| r.1 == OidObjectKind::EnumType)
        .expect("enum")
        .0;
    assert!(rows
        .iter()
        .any(|r| r.1 == OidObjectKind::ArrayType && r.2 == format!("{e:010}")));
}

#[test]
fn public_and_temp_objects_get_no_dependents() {
    let (core, _g) = new_core("oid-dep-public");
    let mut s = session();
    run(
        &core,
        A,
        &mut s,
        "CREATE TABLE pub (id INTEGER PRIMARY KEY, a TEXT UNIQUE, c INTEGER DEFAULT 5)",
    );
    run(
        &core,
        A,
        &mut s,
        "CREATE TEMP TABLE tt (id INTEGER PRIMARY KEY, c INTEGER DEFAULT 1)",
    );
    run(&core, A, &mut s, "CREATE SCHEMA s");
    run(
        &core,
        A,
        &mut s,
        "CREATE TEMP TABLE tt2 (id INTEGER PRIMARY KEY, c INTEGER DEFAULT 1)",
    );
    assert!(dependents(&core, A).is_empty());
}

#[test]
fn alter_adds_and_removes_rows_and_keeps_oids_stable() {
    let (core, _g) = new_core("oid-dep-alter");
    let mut s = session();
    setup_parent(&core, A, &mut s);
    run(&core, A, &mut s, RICH_TABLE);
    let base = dependents(&core, A);

    run(
        &core,
        A,
        &mut s,
        "ALTER TABLE s.t ADD CONSTRAINT ck CHECK (c < 100)",
    );
    let added = dependents(&core, A);
    assert_eq!(added.len(), base.len() + 1);
    assert!(base.iter().all(|r| added.contains(r)), "existing OIDs stay");
    run(&core, A, &mut s, "ALTER TABLE s.t DROP CONSTRAINT ck");
    assert_eq!(dependents(&core, A).len(), base.len());

    // ADD COLUMN DEFAULT は行を足し、DROP DEFAULT は消す。SET DEFAULT の置き換えは OID を保つ。
    run(
        &core,
        A,
        &mut s,
        "ALTER TABLE s.t ADD COLUMN e INTEGER DEFAULT 1",
    );
    assert_eq!(dependents(&core, A).len(), base.len() + 1);
    let before = dependents(&core, A);
    run(
        &core,
        A,
        &mut s,
        "ALTER TABLE s.t ALTER COLUMN c SET DEFAULT 6",
    );
    assert_eq!(dependents(&core, A), before);
    run(
        &core,
        A,
        &mut s,
        "ALTER TABLE s.t ALTER COLUMN c DROP DEFAULT",
    );
    assert_eq!(dependents(&core, A).len(), before.len() - 1);
    run(
        &core,
        A,
        &mut s,
        "ALTER TABLE s.t ALTER COLUMN c SET DEFAULT 6",
    );
    let with_c = dependents(&core, A);
    assert!(with_c
        .iter()
        .any(|r| r.0 > before.iter().map(|b| b.0).max().unwrap_or(0)));

    // DROP COLUMN は列の既定値を消す。
    run(&core, A, &mut s, "ALTER TABLE s.t DROP COLUMN d");
    assert_eq!(dependents(&core, A).len(), with_c.len() - 1);
}

#[test]
fn rename_and_set_schema_keep_dependent_oids() {
    let (core, _g) = new_core("oid-dep-rename");
    let mut s = session();
    setup_parent(&core, A, &mut s);
    run(&core, A, &mut s, "CREATE SCHEMA s2");
    run(&core, A, &mut s, RICH_TABLE);
    let before = dependents(&core, A);
    for sql in [
        "ALTER TABLE s.t RENAME COLUMN c TO c2",
        "ALTER TABLE s.t ALTER COLUMN a TYPE VARCHAR(50)",
        "ALTER TABLE s.t RENAME TO t2",
        "ALTER TABLE s.t2 SET SCHEMA s2",
    ] {
        run(&core, A, &mut s, sql);
        assert_eq!(dependents(&core, A), before, "{sql}");
    }
}

#[test]
fn derived_primary_key_name_does_not_move_the_row_on_rename() {
    let (core, _g) = new_core("oid-dep-pkname");
    let mut s = session();
    run(&core, A, &mut s, "CREATE SCHEMA s");
    run(
        &core,
        A,
        &mut s,
        "CREATE TABLE s.t (id INTEGER PRIMARY KEY)",
    );
    let before = dependents(&core, A);
    run(&core, A, &mut s, "ALTER TABLE s.t RENAME TO t2");
    assert_eq!(dependents(&core, A), before);
    assert!(before
        .iter()
        .any(|r| r.1 == OidObjectKind::Constraint && r.2.ends_with("/p")));
}

#[test]
fn drops_remove_every_dependent_row_and_values_are_not_reused() {
    let (core, _g) = new_core("oid-dep-drop");
    let mut s = session();
    setup_parent(&core, A, &mut s);
    for sql in [
        RICH_TABLE,
        "CREATE VIEW s.v AS SELECT id FROM s.p",
        "CREATE MATERIALIZED VIEW s.m AS SELECT id FROM s.p",
        "CREATE TYPE s.e AS ENUM ('x')",
    ] {
        run(&core, A, &mut s, sql);
    }
    let max_before = ledger(&core, A).iter().map(|r| r.0).max().expect("max");
    run(&core, A, &mut s, "DROP VIEW s.v");
    run(&core, A, &mut s, "DROP MATERIALIZED VIEW s.m");
    run(&core, A, &mut s, "DROP TYPE s.e");
    assert!(of_kind(&ledger(&core, A), OidObjectKind::EnumType).is_empty());
    run(&core, A, &mut s, "DROP TABLE s.t");
    run(&core, A, &mut s, "DROP TABLE s.p");
    let left = ledger(&core, A);
    assert_eq!(left.len(), 1, "{left:?}");
    assert_eq!(left[0].1, OidObjectKind::Schema);
    run(&core, A, &mut s, RICH_TABLE_NO_FK);
    assert!(ledger(&core, A)
        .iter()
        .filter(|r| r.1 != OidObjectKind::Schema)
        .all(|r| r.0 > max_before));
}

#[test]
fn drop_cascade_and_drop_schema_clear_dependents() {
    let (core, _g) = new_core("oid-dep-cascade");
    let mut s = session();
    setup_parent(&core, A, &mut s);
    run(&core, A, &mut s, RICH_TABLE);
    run(&core, A, &mut s, "CREATE VIEW s.v AS SELECT id FROM s.p");
    run(&core, A, &mut s, "DROP TABLE s.p CASCADE");
    let rows = ledger(&core, A);
    // 親の表・ビューが消え、子の表の FK の行も消える。
    assert!(of_kind(&rows, OidObjectKind::View).is_empty());
    assert!(!rows
        .iter()
        .any(|r| r.1 == OidObjectKind::Constraint && r.2.contains("/f/")));
    assert_eq!(of_kind(&rows, OidObjectKind::Table).len(), 1);
    run(&core, A, &mut s, "DROP SCHEMA s CASCADE");
    assert!(ledger(&core, A).is_empty());
}

#[test]
fn failed_and_rolled_back_ddl_leave_no_dependent_rows() {
    let (core, _g) = new_core("oid-dep-fail");
    let mut s = session();
    setup_parent(&core, A, &mut s);
    run(&core, A, &mut s, RICH_TABLE);
    run(
        &core,
        A,
        &mut s,
        "INSERT INTO s.t (id, a, b) VALUES (1, 'x', 1)",
    );
    let before = ledger(&core, A);
    assert_eq!(code(&core, A, &mut s, RICH_TABLE), "42P07");
    assert_eq!(
        code(
            &core,
            A,
            &mut s,
            "ALTER TABLE s.t ADD CONSTRAINT ck CHECK (b < 0)"
        ),
        "23514"
    );
    assert_eq!(ledger(&core, A), before);

    let mut txn = core.new_session_transaction();
    for sql in [
        "BEGIN",
        "ALTER TABLE s.t ADD COLUMN z INTEGER DEFAULT 1",
        "SAVEPOINT sp",
        "ALTER TABLE s.t ADD CONSTRAINT ck2 CHECK (c < 100)",
        "ROLLBACK TO sp",
        "ROLLBACK",
    ] {
        if let Err(e) = core.execute_sql_in_txn(&ctx(A), &mut s, &mut txn, sql) {
            panic!("{sql}: {} {e}", e.wire_code());
        }
    }
    assert_eq!(ledger(&core, A), before);
    // 巻き戻した値は再利用しない。
    run(
        &core,
        A,
        &mut s,
        "ALTER TABLE s.t ADD COLUMN z INTEGER DEFAULT 1",
    );
    let max_before = before.iter().map(|r| r.0).max().expect("max");
    let added: Vec<_> = ledger(&core, A)
        .into_iter()
        .filter(|r| !before.contains(r))
        .collect();
    assert_eq!(added.len(), 1);
    assert!(
        added[0].0 > max_before + 1,
        "rolled back values stay skipped"
    );
}

/// R1: 他テナントの従属物の数は、このテナントの行と次の OID に現れない。
#[test]
fn another_tenants_dependents_never_move_this_tenants_oids() {
    let next_of_a = |dependent_heavy: bool| {
        let (core, _g) = new_core("oid-dep-r1");
        let mut s = session();
        for t in [A, B] {
            run(&core, t, &mut s, "CREATE SCHEMA s");
        }
        run(&core, A, &mut s, "CREATE TABLE s.t (a TEXT PRIMARY KEY)");
        let a_rows = ledger(&core, A);
        let before = core.storage.oid_allocator().state_for_test(A);
        let table = if dependent_heavy {
            RICH_TABLE_NO_FK.to_string()
        } else {
            "CREATE TABLE s.u (a TEXT)".to_string()
        };
        run(&core, B, &mut s, &table);
        run(
            &core,
            B,
            &mut s,
            "ALTER TABLE s.u ADD COLUMN q INTEGER DEFAULT 1",
        );
        run(&core, B, &mut s, "DROP TABLE s.u");
        assert_eq!(ledger(&core, A), a_rows);
        assert_eq!(core.storage.oid_allocator().state_for_test(A), before);
        run(&core, A, &mut s, "CREATE TABLE s.t2 (a TEXT)");
        let all = ledger(&core, A);
        table_oid(&all, "t2")
    };
    assert_eq!(next_of_a(false), next_of_a(true));
}

#[test]
fn suspended_scope_rejects_new_dependents_but_allows_drops() {
    let (core, _g) = new_core("oid-dep-suspended");
    let mut s = session();
    setup_parent(&core, A, &mut s);
    run(&core, A, &mut s, RICH_TABLE);
    let t = format!("{:010}", table_oid(&ledger(&core, A), "t"));
    let mut core = core;
    core.storage
        .advance_restore_generation_with_floor(0)
        .expect("advance");
    core.storage
        .oid_allocator()
        .set_state_for_test(A, TENANT_OID_MIN, TENANT_OID_MIN);
    assert_eq!(
        code(
            &core,
            A,
            &mut s,
            "ALTER TABLE s.t ADD COLUMN z INTEGER DEFAULT 1"
        ),
        "55000"
    );
    run(&core, A, &mut s, "DROP TABLE s.t");
    assert!(dependents(&core, A).iter().all(|r| !r.2.starts_with(&t)));
}

// tracked: #3345, #3346
#[test]
fn catalog_reads_of_dependents_stay_rejected() {
    let (core, _g) = new_core("oid-dep-catalog");
    let mut s = session();
    setup_parent(&core, A, &mut s);
    run(&core, A, &mut s, RICH_TABLE);
    for sql in [
        "SELECT * FROM pg_catalog.pg_type",
        "SELECT * FROM pg_catalog.pg_constraint",
        "SELECT * FROM pg_catalog.pg_attrdef",
        "SELECT * FROM information_schema.table_constraints",
    ] {
        assert_eq!(code(&core, A, &mut s, sql), "0A000", "{sql}");
    }
}

#[test]
fn identity_columns_get_no_default_row() {
    let (core, _g) = new_core("oid-dep-identity");
    let mut s = session();
    run(&core, A, &mut s, "CREATE SCHEMA s");
    run(
        &core,
        A,
        &mut s,
        "CREATE TABLE s.i (id BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY)",
    );
    let defaults = of_kind(&dependents(&core, A), OidObjectKind::ColumnDefault);
    assert!(defaults.is_empty(), "IDENTITY has no default OID");
}

#[test]
fn multi_action_alter_through_zero_live_columns_syncs_dependents() {
    let (core, _g) = new_core("oid-dep-zero-live");
    let mut s = session();
    run(&core, A, &mut s, "CREATE SCHEMA s");
    run(&core, A, &mut s, "CREATE TABLE s.z (a INTEGER DEFAULT 1)");
    run(
        &core,
        A,
        &mut s,
        "ALTER TABLE s.z DROP COLUMN a, ADD COLUMN b INTEGER DEFAULT 2",
    );
    let defaults = of_kind(&dependents(&core, A), OidObjectKind::ColumnDefault);
    assert_eq!(defaults.len(), 1);
}
