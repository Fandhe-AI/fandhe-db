//! 一時表のセッション内 OID（`sql::temp_oid`・Issue #4381。対象ビヘイビア: TABLE-44）の単体試験。
//! 払い出し器の契約と、`EngineCore` の本番経路（`CREATE`／`DROP TEMP TABLE`・索引 DDL）を通した
//! 割り当て・再利用の禁止・セッション間の独立・枯渇（`54000`）を検証する。

use crate::core::EngineCore;
use crate::kernel::CpuScalarProvider;
use crate::policy::PolicyContext;
use crate::sql::mode::SessionState;
use crate::sql::temp_catalog::{oid_demand, TempRelationOids};
use crate::sql::temp_oid::{
    SessionOidAllocator, SESSION_OID_EXHAUSTED, SESSION_OID_MAX, SESSION_OID_MIN,
};
use crate::storage::{Storage, Visibility};
use crate::test_util::temp_db::{unique_db_path, CleanupGuard};

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn open_core(path: &std::path::Path) -> EngineCore {
    let storage = Storage::open(path).expect("open storage");
    EngineCore::from_storage(storage, Box::new(CpuScalarProvider))
}

fn exec_as(
    core: &EngineCore,
    tenant: &str,
    s: &mut SessionState,
    sql: &str,
) -> Result<(), (String, String)> {
    core.execute_sql_in_session(&ctx(tenant), s, sql)
        .map(|_| ())
        .map_err(|e| (e.wire_code().to_string(), e.to_string()))
}

fn exec(core: &EngineCore, s: &mut SessionState, sql: &str) {
    exec_as(core, "tenant-a", s, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
}

fn oids(s: &SessionState, table: &str) -> TempRelationOids {
    s.temp_tables().get(table).expect("temp table").oids.clone()
}

fn flatten(o: &TempRelationOids) -> Vec<u32> {
    let mut v = vec![o.relation];
    v.extend(o.constraints.iter().map(|(_, x)| *x));
    v.extend(o.constraint_indexes.iter().map(|(_, x)| *x));
    v.extend(o.defaults.iter().map(|(_, x)| *x));
    v.extend(o.indexes.values().copied());
    v
}

const WIDE: &str = "CREATE TEMP TABLE t (a INTEGER PRIMARY KEY, b TEXT UNIQUE DEFAULT 'x', c INTEGER CHECK (c > 0))";

#[test]
fn table_44_allocator_reserves_contiguous_values_from_range_start() {
    let a = SessionOidAllocator::default();
    let mut b = a.reserve(3).unwrap();
    assert_eq!(
        [b.take().unwrap(), b.take().unwrap(), b.take().unwrap()],
        [SESSION_OID_MIN, SESSION_OID_MIN + 1, SESSION_OID_MIN + 2]
    );
    assert!(b.take().is_err());
    assert!(a.reserve(0).unwrap().take().is_err());
    assert_eq!(a.used(), 3);
}

#[test]
fn table_44_allocator_clone_shares_counter_and_default_is_independent() {
    let a = SessionOidAllocator::default();
    let old = a.clone();
    a.reserve(2).unwrap();
    // 古い複製（ROLLBACK の復元を模す）から払い出しても値は重ならない。
    assert_eq!(old.reserve(1).unwrap().take().unwrap(), SESSION_OID_MIN + 2);
    assert_eq!(SessionOidAllocator::default().used(), 0);
}

#[test]
fn table_44_allocator_exhaustion_is_all_or_nothing_with_fixed_message() {
    let total = SESSION_OID_MAX - SESSION_OID_MIN + 1;
    let a = SessionOidAllocator::with_used_for_test(total - 2);
    let e = a.reserve(3).unwrap_err();
    assert_eq!(e.wire_code(), "54000");
    assert!(e.to_string().contains(SESSION_OID_EXHAUSTED));
    assert_eq!(a.used(), total - 2, "failed reserve must not consume");
    let mut b = a.reserve(2).unwrap();
    b.take().unwrap();
    assert_eq!(b.take().unwrap(), SESSION_OID_MAX);
    assert_eq!(a.reserve(1).unwrap_err().wire_code(), "54000");
}

#[test]
fn table_44_create_assigns_distinct_in_range_oids_matching_demand() {
    let path = unique_db_path("temp-oid-create");
    let _g = CleanupGuard(path.clone());
    let core = open_core(&path);
    let mut s = SessionState::default();
    exec(&core, &mut s, WIDE);
    let o = oids(&s, "t");
    let all = flatten(&o);
    // 表 1 + PK 2 + UNIQUE 2 + CHECK 1 + DEFAULT 1。行型・配列型の分は含まない。
    let schema = s.temp_tables().get("t").unwrap().schema.clone();
    assert_eq!(oid_demand(&schema).unwrap(), 7);
    assert_eq!(all.len(), 7);
    assert_eq!(s.temp_tables().oid_allocator().used(), 7);
    let mut sorted = all.clone();
    sorted.sort_unstable();
    sorted.dedup();
    assert_eq!(sorted.len(), 7);
    assert!(all
        .iter()
        .all(|v| (SESSION_OID_MIN..=SESSION_OID_MAX).contains(v)));
    assert_eq!(o.relation, SESSION_OID_MIN);
    // 連続した 7 個（確保したブロックをそのまま使い切る）。
    assert_eq!(
        sorted,
        (SESSION_OID_MIN..SESSION_OID_MIN + 7).collect::<Vec<_>>()
    );
}

#[test]
fn table_44_if_not_exists_noop_and_rejected_create_do_not_advance_counter() {
    let path = unique_db_path("temp-oid-noop");
    let _g = CleanupGuard(path.clone());
    let core = open_core(&path);
    let mut s = SessionState::default();
    exec(&core, &mut s, "CREATE TEMP TABLE t (a INTEGER)");
    let used = s.temp_tables().oid_allocator().used();
    assert_eq!(used, 1);
    exec(
        &core,
        &mut s,
        "CREATE TEMP TABLE IF NOT EXISTS t (a INTEGER)",
    );
    let e = exec_as(&core, "tenant-a", &mut s, "CREATE TEMP TABLE t (a INTEGER)").unwrap_err();
    assert_eq!(e.0, "42P07");
    assert_eq!(s.temp_tables().oid_allocator().used(), used);
}

#[test]
fn table_44_table_count_limit_rejection_happens_before_allocation() {
    let path = unique_db_path("temp-oid-limit");
    let _g = CleanupGuard(path.clone());
    let core = open_core(&path)
        .with_temp_table_limits(crate::temp_table_limits::TempTableLimits::new(1, 1 << 20));
    let mut s = SessionState::default();
    exec(&core, &mut s, "CREATE TEMP TABLE t1 (a INTEGER)");
    let e = exec_as(
        &core,
        "tenant-a",
        &mut s,
        "CREATE TEMP TABLE t2 (a INTEGER)",
    )
    .unwrap_err();
    assert_eq!(e.0, "54000");
    assert_eq!(s.temp_tables().oid_allocator().used(), 1);
}

#[test]
fn table_44_oids_are_never_reused_after_drop_on_commit_drop_or_rollback() {
    let path = unique_db_path("temp-oid-reuse");
    let _g = CleanupGuard(path.clone());
    let core = open_core(&path);
    let mut s = SessionState::default();
    exec(&core, &mut s, "CREATE TEMP TABLE t (a INTEGER)");
    let first = oids(&s, "t").relation;
    exec(&core, &mut s, "DROP TABLE t");
    exec(&core, &mut s, "CREATE TEMP TABLE t (a INTEGER)");
    let second = oids(&s, "t").relation;
    assert!(second > first);

    exec(
        &core,
        &mut s,
        "CREATE TEMP TABLE d (a INTEGER) ON COMMIT DROP",
    );
    // 自動コミットの文が終わると ON COMMIT DROP の表は消える。
    exec(&core, &mut s, "SELECT 1");
    exec(&core, &mut s, "CREATE TEMP TABLE d (a INTEGER)");
    let third = oids(&s, "d").relation;
    assert!(third > second);

    let c = ctx("tenant-a");
    let mut txn = core.new_session_transaction();
    for sql in ["BEGIN", "INSERT INTO t (a) VALUES (1)", "ROLLBACK"] {
        core.execute_sql_in_txn(&c, &mut s, &mut txn, sql)
            .expect(sql);
    }
    exec(&core, &mut s, "CREATE TEMP TABLE e (a INTEGER)");
    assert!(oids(&s, "e").relation > third);
}

#[test]
fn table_44_index_oids_are_recorded_and_released_with_the_index_or_table() {
    let path = unique_db_path("temp-oid-index");
    let _g = CleanupGuard(path.clone());
    let core = open_core(&path);
    let mut s = SessionState::default();
    exec(&core, &mut s, "CREATE TEMP TABLE t (a INTEGER, b INTEGER)");
    exec(&core, &mut s, "CREATE INDEX ia ON t (a)");
    let used = s.temp_tables().oid_allocator().used();
    let o1 = *oids(&s, "t").indexes.get("ia").expect("recorded");
    assert!((SESSION_OID_MIN..=SESSION_OID_MAX).contains(&o1));
    exec(&core, &mut s, "CREATE INDEX IF NOT EXISTS ia ON t (a)");
    assert_eq!(s.temp_tables().oid_allocator().used(), used);
    exec(&core, &mut s, "DROP INDEX ia");
    assert!(oids(&s, "t").indexes.is_empty());
    exec(&core, &mut s, "CREATE INDEX ia ON t (a)");
    assert!(*oids(&s, "t").indexes.get("ia").unwrap() > o1);
    exec(&core, &mut s, "DROP TABLE t");
    assert!(s.temp_tables().is_empty());
}

fn churn(core: &EngineCore, tenant: &str, s: &mut SessionState) {
    for i in 0..3 {
        exec_as(
            core,
            tenant,
            s,
            &format!("CREATE TEMP TABLE c{i} (a INTEGER)"),
        )
        .unwrap();
        exec_as(core, tenant, s, &format!("CREATE INDEX ci{i} ON c{i} (a)")).unwrap();
        exec_as(core, tenant, s, &format!("DROP TABLE c{i}")).unwrap();
    }
}

#[test]
fn table_44_other_sessions_and_tenants_do_not_change_own_oids() {
    let path = unique_db_path("temp-oid-isolation");
    let _g = CleanupGuard(path.clone());
    let core = open_core(&path);
    // 対照: S1 だけが動く。
    let mut ctl = SessionState::default();
    exec(&core, &mut ctl, WIDE);
    let ctl_t1 = oids(&ctl, "t");
    exec(&core, &mut ctl, "CREATE TEMP TABLE t2 (a INTEGER)");
    let ctl_t2 = oids(&ctl, "t2");

    // 比較: S2（同テナント）・S3（他テナント）が間に作成・削除を繰り返す。
    let mut s1 = SessionState::default();
    exec(&core, &mut s1, WIDE);
    let mut s2 = SessionState::default();
    let mut s3 = SessionState::default();
    churn(&core, "tenant-a", &mut s2);
    churn(&core, "tenant-b", &mut s3);
    assert_eq!(oids(&s1, "t"), ctl_t1);
    exec(&core, &mut s1, "CREATE TEMP TABLE t2 (a INTEGER)");
    assert_eq!(oids(&s1, "t2"), ctl_t2);
    // 他セッションの並びも S1 の有無に依らず最初の値から始まる。
    exec_as(
        &core,
        "tenant-a",
        &mut s2,
        "CREATE TEMP TABLE z (a INTEGER)",
    )
    .unwrap();
    assert_eq!(oids(&s2, "z").relation, SESSION_OID_MIN + 6);
}

#[test]
fn table_44_exhaustion_is_fixed_54000_decided_by_own_session_only() {
    let path = unique_db_path("temp-oid-exhaust");
    let _g = CleanupGuard(path.clone());
    let core = open_core(&path);
    let total = SESSION_OID_MAX - SESSION_OID_MIN + 1;
    let mut s1 = SessionState::default();
    s1.temp_tables_mut()
        .set_oid_allocator_for_test(SessionOidAllocator::with_used_for_test(total - 3));

    let e = exec_as(&core, "tenant-a", &mut s1, WIDE).unwrap_err();
    assert_eq!(e.0, "54000");
    assert!(e.1.contains(SESSION_OID_EXHAUSTED));
    assert!(s1.temp_tables().is_empty());
    assert!(
        s1.temp_rows_arc().is_none(),
        "row store must not be created"
    );

    // 残りちょうど（3: 表 + PK 2）の表は作れ、次で拒否される。
    exec(
        &core,
        &mut s1,
        "CREATE TEMP TABLE u (a INTEGER PRIMARY KEY)",
    );
    // 残りは無い。
    let e2 = exec_as(
        &core,
        "tenant-a",
        &mut s1,
        "CREATE TEMP TABLE v (a INTEGER)",
    )
    .unwrap_err();
    assert_eq!(e2.0, "54000");
    assert_eq!(e2, e);
    let e3 = exec_as(&core, "tenant-a", &mut s1, "CREATE INDEX iu ON u (a)").unwrap_err();
    assert_eq!(e3.0, "54000");
    assert!(oids(&s1, "u").indexes.is_empty());

    // 他セッション（同テナント・他テナント）は枯渇の影響を受けない。
    let mut s2 = SessionState::default();
    let mut s3 = SessionState::default();
    exec(&core, &mut s2, WIDE);
    exec_as(&core, "tenant-b", &mut s3, WIDE).unwrap();
    assert_eq!(oids(&s2, "t").relation, SESSION_OID_MIN);
    assert_eq!(oids(&s3, "t").relation, SESSION_OID_MIN);
}

// tracked: #3345, #3346
#[test]
fn table_44_catalog_reads_stay_rejected_with_temp_tables() {
    let path = unique_db_path("temp-oid-catalog");
    let _g = CleanupGuard(path.clone());
    let core = open_core(&path);
    let mut s = SessionState::default();
    exec(&core, &mut s, "CREATE TEMP TABLE t (a INTEGER)");
    for sql in [
        "SELECT * FROM pg_catalog.pg_class",
        "SELECT * FROM information_schema.tables",
    ] {
        let e = exec_as(&core, "tenant-a", &mut s, sql).unwrap_err();
        assert_eq!(e.0, "0A000", "{sql}");
    }
}

#[test]
fn table_44_named_pk_uses_effective_name_and_unique_index_records_constraint_oid() {
    let path = unique_db_path("temp-oid-pk-unique-index");
    let _g = CleanupGuard(path.clone());
    let core = open_core(&path);
    let mut s = SessionState::default();
    exec(
        &core,
        &mut s,
        "CREATE TEMP TABLE t (a INTEGER, b INTEGER, CONSTRAINT my_pk PRIMARY KEY (a))",
    );
    let o = oids(&s, "t");
    assert!(o.constraints.iter().any(|(n, _)| n == "my_pk"));
    assert!(o.constraint_indexes.iter().any(|(n, _)| n == "my_pk"));
    assert!(!o.constraints.iter().any(|(n, _)| n == "t_pkey"));
    let used = s.temp_tables().oid_allocator().used();
    exec(&core, &mut s, "CREATE UNIQUE INDEX ub ON t (b)");
    // 索引 1 + 展開された UNIQUE 制約 1。
    assert_eq!(s.temp_tables().oid_allocator().used(), used + 2);
    let o = oids(&s, "t");
    assert!(o.indexes.contains_key("ub"));
    assert!(o.constraints.iter().any(|(n, _)| n == "ub"));
    exec(&core, &mut s, "DROP INDEX ub");
    let o = oids(&s, "t");
    assert!(o.indexes.is_empty());
    assert!(!o.constraints.iter().any(|(n, _)| n == "ub"));
}
