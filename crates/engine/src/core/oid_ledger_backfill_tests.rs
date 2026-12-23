//! 既存 DB のオブジェクトへ起動時に OID を後付けする処理（Issue #4380）の単体テスト。
//!
//! 台帳の結線より前に作られた状態は、SQL で作ってから台帳の行を点操作で消して再現する。

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use super::EngineCore;
use crate::catalog::oid_backfill::{assign_missing_oids, assign_missing_oids_with, BackfillStage};
use crate::catalog::oid_floor::{write_state_in_txn, FloorState};
use crate::catalog::oid_ledger::{
    lookup_oid_in_txn, remove_in_txn, scan_reverse_in_txn, OidObjectKind, MAX_REVERSE_SCAN,
    TENANT_OID_MAX, TENANT_OID_MIN,
};
use crate::kernel::CpuScalarProvider;
use crate::policy::PolicyContext;
use crate::sql::mode::SessionState;
use crate::storage::{Storage, Visibility};
use crate::test_util::temp_db::{unique_db_path, CleanupGuard};
use redb::ReadableDatabase;

const A: &str = "tenant-a";
const B: &str = "tenant-b";
const C: &str = "tenant-c";
const TRG_BODY: &str = "RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END $$";

type Rows = Vec<(u32, OidObjectKind, String)>;

fn open_core(path: &Path) -> EngineCore {
    EngineCore::from_storage(
        Storage::open(path).expect("open storage"),
        Box::new(CpuScalarProvider),
    )
}

fn new_core(tag: &str) -> (EngineCore, PathBuf, CleanupGuard) {
    let path = unique_db_path(tag);
    let guard = CleanupGuard(path.clone());
    (open_core(&path), path, guard)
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

fn ledger_all(core: &EngineCore, scope: &str) -> Rows {
    let r = core.storage.db().begin_read().expect("read");
    scan_reverse_in_txn(&r, scope, TENANT_OID_MIN, TENANT_OID_MAX, MAX_REVERSE_SCAN).expect("scan")
}

fn count(rows: &Rows, kind: OidObjectKind) -> usize {
    rows.iter().filter(|r| r.1 == kind).count()
}

/// 台帳の行のうち `keep` が偽のものを点操作で消す（台帳の結線より前の状態を作る）。
fn strip(core: &EngineCore, scope: &str, keep: impl Fn(OidObjectKind) -> bool) {
    let rows = ledger_all(core, scope);
    let w = core.storage.begin_write_txn().expect("txn");
    for (_, kind, key) in rows {
        if !keep(kind) {
            remove_in_txn(&w, scope, kind, &key).expect("remove");
        }
    }
    crate::recovery::commit_boundary::commit(w).expect("commit");
}

fn wipe(core: &EngineCore, scope: &str) {
    strip(core, scope, |_| false);
}

/// SCHEMA `sc` の下に全種別のオブジェクトを作る。
fn populate_schema(core: &EngineCore, tenant: &str, s: &mut SessionState, sc: &str) {
    for sql in [
        format!("CREATE SCHEMA {sc}"),
        format!("CREATE TABLE {sc}.p (id INTEGER PRIMARY KEY)"),
        format!(
            "CREATE TABLE {sc}.t (id INTEGER PRIMARY KEY, a TEXT UNIQUE, \
             b INTEGER CHECK (b > 0), c INTEGER DEFAULT 5, pid INTEGER REFERENCES {sc}.p (id))"
        ),
        format!("CREATE VIEW {sc}.v AS SELECT id FROM {sc}.p"),
        format!("CREATE MATERIALIZED VIEW {sc}.m AS SELECT id FROM {sc}.p"),
        format!("CREATE TYPE {sc}.e AS ENUM ('x')"),
        format!("CREATE SEQUENCE {sc}.q"),
        format!("CREATE INDEX i ON {sc}.p (id)"),
        format!("CREATE FUNCTION {sc}.f() {TRG_BODY}"),
        format!("CREATE TRIGGER tg AFTER INSERT ON {sc}.t FOR EACH ROW EXECUTE FUNCTION {sc}.f()"),
        format!("CREATE POLICY sp ON {sc}.t FOR ALL USING (a = 'en')"),
    ] {
        run(core, tenant, s, &sql);
    }
}

/// 共有の `public` 側（表・UDF・ロール・ポリシー）を作る。
fn populate_public(core: &EngineCore, tenant: &str, s: &mut SessionState) {
    for sql in [
        "CREATE TABLE pt (lang TEXT)".to_string(),
        "CREATE ROLE r".to_string(),
        format!("CREATE FUNCTION f() {TRG_BODY}"),
        "CREATE POLICY pol ON pt FOR ALL USING (lang = 'en')".to_string(),
    ] {
        run(core, tenant, s, &sql);
    }
}

/// 台帳の対象の集合（値を含まない。従属物は親の名前で表す）。
fn keys(core: &EngineCore, scope: &str) -> BTreeSet<String> {
    named(core, scope).into_keys().collect()
}

/// 台帳を、内部 ID を含まない名前の対応 `種別:名前 -> OID` に直す（テナントの組み合わせが違う DB 同士の比較用）。
fn named(core: &EngineCore, scope: &str) -> BTreeMap<String, u32> {
    let names = {
        let r = core.storage.db().begin_read().expect("read");
        crate::catalog::namespace::schema_names_for_tenant_in_txn(&r, scope).expect("names")
    };
    let norm = |key: &str| -> String {
        let name_of = |id: &str| names[&id.parse::<u64>().expect("id")].clone();
        match key.strip_prefix('#') {
            Some(r) => match r.split_once('.') {
                Some((id, rest)) => format!("{}.{rest}", name_of(id)),
                // SCHEMA 自体の鍵は `#<id>`。
                None => name_of(r),
            },
            None => key.to_string(),
        }
    };
    let rows = ledger_all(core, scope);
    let mut by_oid: HashMap<u32, String> = HashMap::new();
    let mut out = BTreeMap::new();
    let order = |k: OidObjectKind| match k {
        OidObjectKind::RowType => 1,
        OidObjectKind::ArrayType => 2,
        OidObjectKind::Constraint | OidObjectKind::ColumnDefault => 3,
        _ => 0,
    };
    let mut sorted = rows;
    sorted.sort_by_key(|r| (order(r.1), r.0));
    for (oid, kind, key) in sorted {
        let name = if order(kind) == 0 {
            norm(&key)
        } else {
            let (parent, rest) = key.split_at(10);
            let p = by_oid[&parent.parse::<u32>().expect("parent oid")].clone();
            format!("{p}{rest}")
        };
        let full = format!("{kind:?}:{name}");
        by_oid.insert(oid, full.clone());
        assert!(out.insert(full, oid).is_none(), "duplicate name");
    }
    out
}

fn assert_consistent(core: &EngineCore, scope: &str) {
    let rows = ledger_all(core, scope);
    let r = core.storage.db().begin_read().expect("read");
    let mut seen = BTreeSet::new();
    for (oid, kind, key) in &rows {
        assert!(seen.insert(*oid), "oid reused");
        assert!((TENANT_OID_MIN..=TENANT_OID_MAX).contains(oid));
        assert_eq!(
            lookup_oid_in_txn(&r, scope, *kind, key).expect("lookup"),
            Some(*oid)
        );
    }
}

#[test]
fn assigns_every_kind_and_dependent() {
    let (core, _p, _g) = new_core("backfill-all");
    let mut s = session();
    populate_schema(&core, A, &mut s, "s");
    populate_public(&core, A, &mut s);
    wipe(&core, A);
    assert!(ledger_all(&core, A).is_empty());
    let sum = core.assign_missing_object_identifiers().expect("assign");
    assert!(!sum.suspended && sum.skipped_tenants == 0);
    let rows = ledger_all(&core, A);
    assert_eq!(sum.assigned, rows.len());
    assert_eq!(count(&rows, OidObjectKind::Schema), 1);
    assert_eq!(count(&rows, OidObjectKind::Table), 2);
    assert_eq!(count(&rows, OidObjectKind::View), 1);
    assert_eq!(count(&rows, OidObjectKind::MaterializedView), 1);
    assert_eq!(count(&rows, OidObjectKind::Index), 1);
    assert_eq!(count(&rows, OidObjectKind::Sequence), 1);
    assert_eq!(count(&rows, OidObjectKind::EnumType), 1);
    // SCHEMA 内の UDF とトリガ、`public` の UDF・ロール・ポリシーは鍵の形を問わず付く。
    assert_eq!(count(&rows, OidObjectKind::Function), 2);
    assert_eq!(count(&rows, OidObjectKind::Role), 1);
    assert_eq!(count(&rows, OidObjectKind::Trigger), 1);
    assert_eq!(count(&rows, OidObjectKind::Policy), 2);
    assert_eq!(count(&rows, OidObjectKind::RowType), 4);
    assert_eq!(count(&rows, OidObjectKind::ArrayType), 5);
    assert!(count(&rows, OidObjectKind::Constraint) >= 5);
    assert!(count(&rows, OidObjectKind::ColumnDefault) >= 1);
    // 共有の `public` の表は対象外（方式は別 Issue）。
    assert!(rows
        .iter()
        .all(|r| r.1 != OidObjectKind::Table || r.2.starts_with('#')));
    assert_consistent(&core, A);
}

#[test]
fn second_run_is_a_noop_even_after_reopen() {
    let (core, path, _g) = new_core("backfill-idem");
    let mut s = session();
    populate_schema(&core, A, &mut s, "s");
    populate_public(&core, A, &mut s);
    wipe(&core, A);
    core.assign_missing_object_identifiers().expect("first");
    let before = ledger_all(&core, A);
    drop(core);
    let core = open_core(&path);
    let creations = core.storage.write_txn_creations();
    let sum = core.assign_missing_object_identifiers().expect("second");
    assert_eq!(sum.assigned, 0);
    // 対象が無ければ write txn も先取りの commit も開かない。
    assert_eq!(core.storage.write_txn_creations(), creations);
    assert_eq!(ledger_all(&core, A), before);
}

#[test]
fn completes_partial_state_without_changing_existing_values() {
    let (core, _p, _g) = new_core("backfill-partial");
    let mut s = session();
    populate_schema(&core, A, &mut s, "s");
    let full = ledger_all(&core, A);
    // 親だけ残し、行型・配列型・制約・既定値を消す。
    strip(&core, A, |k| {
        !matches!(
            k,
            OidObjectKind::RowType
                | OidObjectKind::ArrayType
                | OidObjectKind::Constraint
                | OidObjectKind::ColumnDefault
        )
    });
    let parents = ledger_all(&core, A);
    let sum = core.assign_missing_object_identifiers().expect("assign");
    assert_eq!(sum.assigned, full.len() - parents.len());
    let after = ledger_all(&core, A);
    assert_eq!(after.len(), full.len());
    for row in &parents {
        assert!(after.contains(row), "existing value changed");
    }
    assert_eq!(keys(&core, A).len(), full.len());
    assert_consistent(&core, A);
}

fn interleaved(core: &EngineCore, with_other: bool) {
    let mut s = session();
    if with_other {
        // 他テナントが先に SCHEMA を作り、内部 ID の桁を変える。
        for i in 0..9 {
            run(core, B, &mut s, &format!("CREATE SCHEMA x{i}"));
        }
        run(core, C, &mut s, "CREATE SCHEMA z");
    }
    populate_schema(core, A, &mut s, "s1");
    if with_other {
        populate_schema(core, B, &mut s, "bs");
        run(core, B, &mut s, "CREATE ROLE rb");
    }
    populate_schema(core, A, &mut s, "s2");
    populate_public(core, A, &mut s);
    wipe(core, A);
    if with_other {
        wipe(core, B);
        wipe(core, C);
    }
}

#[test]
fn values_depend_only_on_own_tenant_state() {
    let (alone, _p1, _g1) = new_core("backfill-iso-1");
    interleaved(&alone, false);
    alone.assign_missing_object_identifiers().expect("alone");
    let (mixed, _p2, _g2) = new_core("backfill-iso-2");
    interleaved(&mixed, true);
    let sum = mixed.assign_missing_object_identifiers().expect("mixed");
    assert_eq!(sum.skipped_tenants, 0);
    assert_eq!(named(&alone, A), named(&mixed, A));
    assert!(!ledger_all(&mixed, B).is_empty());
    assert_consistent(&mixed, B);
}

fn many_tables(core: &EngineCore) {
    let mut s = session();
    populate_schema(core, A, &mut s, "s");
    populate_public(core, A, &mut s);
    for i in 0..12 {
        run(
            core,
            A,
            &mut s,
            &format!("CREATE TABLE s.n{i} (id INTEGER PRIMARY KEY, c INTEGER DEFAULT 1)"),
        );
    }
    wipe(core, A);
}

#[test]
fn interrupted_runs_complete_without_duplicates_or_gaps_in_coverage() {
    let (reference, _p, _g) = new_core("backfill-int-ref");
    many_tables(&reference);
    reference.assign_missing_object_identifiers().expect("ref");
    let expected = keys(&reference, A);
    let points = [
        (BackfillStage::AfterHeadroom, 0),
        (BackfillStage::BeforeCommit, 0),
        (BackfillStage::AfterCommit, 0),
        (BackfillStage::AfterHeadroom, 1),
        (BackfillStage::BeforeCommit, 1),
        (BackfillStage::AfterCommit, 1),
    ];
    for (i, (stage, batch)) in points.into_iter().enumerate() {
        let (core, path, _g) = new_core(&format!("backfill-int-{i}"));
        many_tables(&core);
        let r = assign_missing_oids_with(&core.storage, &mut |st, b| st == stage && b == batch);
        assert!(r.is_err(), "{stage:?} {batch}");
        let committed = ledger_all(&core, A);
        assert!(committed.len() < expected.len());
        drop(core);
        let core = open_core(&path);
        core.assign_missing_object_identifiers().expect("resume");
        let after = ledger_all(&core, A);
        for row in &committed {
            assert!(after.contains(row), "committed value changed");
        }
        assert_eq!(keys(&core, A), expected, "{stage:?} {batch}");
        assert_eq!(after.len(), expected.len());
        assert_consistent(&core, A);
    }
}

#[test]
fn replica_writes_nothing() {
    let (core, path, _g) = new_core("backfill-replica");
    let mut s = session();
    populate_schema(&core, A, &mut s, "s");
    wipe(&core, A);
    drop(core);
    let mut storage = Storage::open(&path).expect("open");
    storage.mark_read_replica();
    let creations = storage.write_txn_creations();
    let sum = assign_missing_oids(&storage).expect("replica");
    assert_eq!(sum.assigned, 0);
    assert_eq!(storage.write_txn_creations(), creations);
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    assert!(ledger_all(&core, A).is_empty());
}

#[test]
fn read_statements_never_assign() {
    let (core, _p, _g) = new_core("backfill-reads");
    let mut s = session();
    populate_schema(&core, A, &mut s, "s");
    wipe(&core, A);
    for sql in [
        "SELECT * FROM s.p",
        "EXPLAIN SELECT * FROM s.t",
        "SELECT * FROM s.v",
    ] {
        run(&core, A, &mut s, sql);
    }
    let mut txn = core.new_session_transaction();
    for sql in ["BEGIN READ ONLY", "SELECT * FROM s.p", "COMMIT"] {
        core.execute_sql_in_txn(&ctx(A), &mut s, &mut txn, sql)
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    assert!(ledger_all(&core, A).is_empty());
}

#[test]
fn suspended_allocation_assigns_nothing_until_a_floor_is_set() {
    let (core, path, _g) = new_core("backfill-suspended");
    let mut s = session();
    populate_schema(&core, A, &mut s, "s");
    wipe(&core, A);
    drop(core);
    {
        let storage = Storage::open(&path).expect("open");
        let w = storage.db().begin_write().expect("begin");
        write_state_in_txn(
            &w,
            FloorState {
                suspended: true,
                floor: TENANT_OID_MIN,
            },
        )
        .expect("mark");
        w.commit().expect("commit");
    }
    let mut storage = Storage::open(&path).expect("open");
    let sum = assign_missing_oids(&storage).expect("suspended");
    assert!(sum.suspended);
    assert_eq!(sum.assigned, 0);
    let floor = TENANT_OID_MIN + 1_000_000;
    storage.set_oid_floor(floor).expect("floor");
    let sum = assign_missing_oids(&storage).expect("after floor");
    assert!(!sum.suspended && sum.assigned > 0);
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    assert!(ledger_all(&core, A).iter().all(|r| r.0 >= floor));
}

#[test]
fn exhausted_tenant_is_skipped_alone() {
    let (core, _p, _g) = new_core("backfill-exhausted");
    let mut s = session();
    populate_schema(&core, A, &mut s, "s");
    populate_schema(&core, B, &mut s, "s");
    wipe(&core, A);
    wipe(&core, B);
    let end = TENANT_OID_MAX + 1;
    core.storage
        .oid_allocator()
        .set_state_for_test(A, end - 3, end - 3);
    let sum = core.assign_missing_object_identifiers().expect("assign");
    assert_eq!(sum.skipped_tenants, 1);
    assert!(ledger_all(&core, A).is_empty());
    assert!(!ledger_all(&core, B).is_empty());
    assert_consistent(&core, B);
}

/// 台帳の行が壊れたテナントは付与を続けず見送り、ほかのテナントには影響しない（D4 の fail-closed）。
#[test]
fn corrupt_ledger_row_skips_the_tenant_alone() {
    let (core, _p, _g) = new_core("backfill-corrupt");
    let mut s = session();
    populate_schema(&core, A, &mut s, "s");
    populate_schema(&core, B, &mut s, "s");
    // A は既定値と VIEW の行を欠かせ、制約の 1 行を壊す。B は全消去して付与の対象にする。
    strip(&core, A, |k| {
        !matches!(k, OidObjectKind::ColumnDefault | OidObjectKind::View)
    });
    wipe(&core, B);
    let bad = ledger_all(&core, A)
        .into_iter()
        .find(|r| r.1 == OidObjectKind::Constraint)
        .expect("constraint row")
        .2;
    {
        let w = core.storage.begin_write_txn().expect("txn");
        {
            let mut t = w
                .open_table(crate::catalog::oid_ledger::OID_LEDGER_FORWARD_TABLE)
                .expect("table");
            t.insert(
                (A, OidObjectKind::Constraint.to_code(), bad.as_str()),
                &[0u8][..],
            )
            .expect("insert");
        }
        crate::recovery::commit_boundary::commit(w).expect("commit");
    }
    let before = ledger_all(&core, A);
    let sum = core.assign_missing_object_identifiers().expect("assign");
    assert_eq!(sum.skipped_tenants, 1);
    assert_eq!(ledger_all(&core, A), before);
    assert!(!ledger_all(&core, B).is_empty());
    assert_consistent(&core, B);
}

// tracked: #3345, #3346
#[test]
fn catalog_reads_stay_rejected_after_backfill() {
    let (core, _p, _g) = new_core("backfill-catalog");
    let mut s = session();
    populate_schema(&core, A, &mut s, "s");
    wipe(&core, A);
    core.assign_missing_object_identifiers().expect("assign");
    for sql in [
        "SELECT * FROM pg_catalog.pg_class",
        "SELECT * FROM pg_catalog.pg_proc",
        "SELECT * FROM pg_catalog.pg_roles",
        "SELECT * FROM information_schema.tables",
    ] {
        assert_eq!(code(&core, A, &mut s, sql), "0A000", "{sql}");
    }
}

#[test]
fn ddl_after_backfill_follows_the_assigned_rows() {
    let (core, _p, _g) = new_core("backfill-ddl");
    let mut s = session();
    populate_schema(&core, A, &mut s, "s");
    populate_public(&core, A, &mut s);
    wipe(&core, A);
    core.assign_missing_object_identifiers().expect("assign");
    let table_oid = |core: &EngineCore, suffix: &str| {
        ledger_all(core, A)
            .into_iter()
            .find(|r| r.1 == OidObjectKind::Table && r.2.ends_with(suffix))
            .map(|r| r.0)
    };
    let t = table_oid(&core, ".t").expect("t");
    run(&core, A, &mut s, "ALTER TABLE s.t RENAME TO t2");
    assert_eq!(table_oid(&core, ".t2"), Some(t));
    assert_eq!(table_oid(&core, ".t"), None);
    for sql in [
        "DROP POLICY pol ON pt",
        "DROP TRIGGER tg ON s.t2",
        "DROP POLICY sp ON s.t2",
        "DROP FUNCTION s.f",
        "DROP FUNCTION f",
        "DROP ROLE r",
        "DROP SCHEMA s CASCADE",
    ] {
        run(&core, A, &mut s, sql);
    }
    assert!(ledger_all(&core, A).is_empty());
}

#[test]
fn assigns_only_missing_schema_rows_once() {
    let (core, _p, _g) = new_core("backfill-schema");
    let mut s = session();
    populate_schema(&core, A, &mut s, "s");
    run(&core, A, &mut s, "CREATE SCHEMA empty");
    strip(&core, A, |k| k != OidObjectKind::Schema);
    let kept = ledger_all(&core, A);
    let sum = core.assign_missing_object_identifiers().expect("assign");
    assert_eq!(sum.assigned, 2);
    let after = ledger_all(&core, A);
    assert_eq!(after.len(), kept.len() + 2);
    assert!(kept.iter().all(|r| after.contains(r)));
    assert_eq!(count(&after, OidObjectKind::Schema), 2);
    let creations = core.storage.write_txn_creations();
    let sum = core.assign_missing_object_identifiers().expect("second");
    assert_eq!(sum.assigned, 0);
    assert_eq!(core.storage.write_txn_creations(), creations);
    assert_eq!(ledger_all(&core, A), after);
    assert_consistent(&core, A);
}
