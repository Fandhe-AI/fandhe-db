//! 採番方式の表への `ALTER TABLE ... ADD COLUMN id ...`（SERIAL 系を含む。SQL-80・TABLE-23・TABLE-24 のポインタ、
//! Issue #3800。設計記録: `docs/design/explicit-transaction.md`）の結合テスト。
//!
//! `id` は従来方式・移行済みの表だけ実行段で 42601 になり、採番方式の表では通常の列として受理される。

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::exec::Cell;
use engine::sql::mode::SessionState;
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::legacy_table::LegacyExec;
use crate::temp_db;
use temp_db::{unique_db_path, CleanupGuard};

fn new_core(label: &str) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(label);
    let storage = Storage::open(&path).expect("open storage");
    (
        EngineCore::from_storage(storage, Box::new(CpuScalarProvider)),
        CleanupGuard(path),
    )
}

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn ddl_session() -> SessionState {
    let mut session = SessionState::default();
    session.allow_ddl();
    session
}

fn run(core: &EngineCore, tenant: &str, sql: &str) -> Result<SqlOutcome, SqlSurfaceError> {
    core.execute_sql_in_session(&ctx(tenant), &mut ddl_session(), sql)
}

fn ok(core: &EngineCore, tenant: &str, sql: &str) -> SqlOutcome {
    run(core, tenant, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"))
}

fn code(core: &EngineCore, tenant: &str, sql: &str) -> &'static str {
    run(core, tenant, sql).expect_err(sql).wire_code()
}

fn int_cell(cell: Option<&Cell>) -> Option<i64> {
    match cell {
        Some(Cell::SignedInteger(v)) => Some(*v),
        Some(Cell::Integer(v)) => Some(i64::try_from(*v).expect("fits")),
        Some(Cell::Null) => None,
        other => panic!("integer cell expected, got {other:?}"),
    }
}

/// `SELECT k, <col> FROM <table> ORDER BY k` を `(k, col)` の列で返す。
fn pairs(core: &EngineCore, tenant: &str, table: &str, col: &str) -> Vec<(i64, Option<i64>)> {
    let r = core
        .execute_sql(
            &ctx(tenant),
            &format!("SELECT k, {col} FROM {table} ORDER BY k LIMIT 1000"),
        )
        .unwrap_or_else(|e| panic!("select {table}.{col}: {e:?}"));
    r.rows
        .iter()
        .map(|row| {
            (
                int_cell(row.cells.first()).expect("k"),
                int_cell(row.cells.get(1)),
            )
        })
        .collect()
}

fn ids(core: &EngineCore, tenant: &str, table: &str) -> Vec<Option<i64>> {
    pairs(core, tenant, table, "id")
        .iter()
        .map(|p| p.1)
        .collect()
}

fn fill(core: &EngineCore, tenant: &str, table: &str, n: i64) {
    for k in 1..=n {
        ok(
            core,
            tenant,
            &format!(
                "INSERT INTO {table} (k) VALUES ({k}) USING OPERATION_ID '{tenant}-{table}-{k}'"
            ),
        );
    }
}

fn some(v: &[i64]) -> Vec<Option<i64>> {
    v.iter().map(|x| Some(*x)).collect()
}

fn column_present(core: &EngineCore, table: &str, col: &str) -> bool {
    match run(core, "alice", &format!("SELECT {col} FROM {table} LIMIT 1")) {
        Ok(_) => true,
        Err(e) => {
            assert_eq!(e.wire_code(), "42703");
            false
        }
    }
}

#[test]
fn autocommit_backfills_id_in_insert_order_and_continues() {
    for (label, ty, name) in [
        ("serial", "SERIAL", "id"),
        ("big", "BIGSERIAL", "id"),
        ("small", "SMALLSERIAL", "id"),
        ("upper", "SERIAL", "ID"),
    ] {
        let (core, _g) = new_core(&format!("sql3800-auto-{label}"));
        ok(&core, "alice", "CREATE TABLE fill (k INTEGER)");
        fill(&core, "alice", "fill", 3);
        let out = ok(
            &core,
            "alice",
            &format!("ALTER TABLE fill ADD COLUMN {name} {ty}"),
        );
        assert!(matches!(out, SqlOutcome::AlterTable { .. }), "{out:?}");
        assert_eq!(
            pairs(&core, "alice", "fill", name)
                .iter()
                .map(|p| p.1)
                .collect::<Vec<_>>(),
            some(&[1, 2, 3])
        );
        ok(
            &core,
            "alice",
            "INSERT INTO fill (k) VALUES (4) USING OPERATION_ID 'next'",
        );
        assert_eq!(
            pairs(&core, "alice", "fill", name)
                .iter()
                .map(|p| p.1)
                .collect::<Vec<_>>(),
            some(&[1, 2, 3, 4])
        );
    }
}

#[test]
fn plain_id_column_is_accepted_and_null_for_existing_rows() {
    let (core, _g) = new_core("sql3800-plain");
    ok(&core, "alice", "CREATE TABLE fill (k INTEGER)");
    fill(&core, "alice", "fill", 2);
    ok(&core, "alice", "ALTER TABLE fill ADD COLUMN id INTEGER");
    assert_eq!(
        pairs(&core, "alice", "fill", "id"),
        vec![(1, None), (2, None)]
    );
}

#[test]
fn tx_commit_rollback_and_savepoints() {
    let (core, _g) = new_core("sql3800-tx");
    ok(&core, "alice", "CREATE TABLE fill (k INTEGER)");
    fill(&core, "alice", "fill", 3);
    let c = ctx("alice");

    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    let mut step = |sql: &str| core.execute_sql_in_txn(&c, &mut session, &mut txn, sql);
    step("BEGIN").expect("begin");
    step("SAVEPOINT before").expect("sp");
    step("ALTER TABLE fill ADD COLUMN id SERIAL").expect("add");
    step("SAVEPOINT after").expect("sp2");
    step("INSERT INTO fill (k) VALUES (4)").expect("ins");
    step("ROLLBACK TO after").expect("rb after");
    let SqlOutcome::Query(r) = step("SELECT k, id FROM fill ORDER BY k").expect("sel") else {
        panic!("select expected")
    };
    assert_eq!(r.rows.len(), 3);
    step("ROLLBACK TO before").expect("rb before");
    assert_eq!(
        step("SELECT id FROM fill").expect_err("gone").wire_code(),
        "42703"
    );
    step("ROLLBACK TO before").expect("recover");
    step("ALTER TABLE fill ADD COLUMN id SERIAL").expect("re-add");
    step("ROLLBACK").expect("rollback");
    assert!(!column_present(&core, "fill", "id"));

    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    let mut step = |sql: &str| core.execute_sql_in_txn(&c, &mut session, &mut txn, sql);
    step("BEGIN").expect("begin");
    step("ALTER TABLE fill ADD COLUMN id SERIAL").expect("add");
    step("COMMIT").expect("commit");
    assert_eq!(ids(&core, "alice", "fill"), some(&[1, 2, 3]));
}

#[test]
fn multi_action_with_id_serial() {
    let (core, _g) = new_core("sql3800-multi");
    ok(&core, "alice", "CREATE TABLE fill (k INTEGER)");
    fill(&core, "alice", "fill", 2);
    ok(
        &core,
        "alice",
        "ALTER TABLE fill ADD COLUMN k2 INTEGER, ADD COLUMN id SERIAL",
    );
    assert_eq!(ids(&core, "alice", "fill"), some(&[1, 2]));
}

#[test]
fn if_not_exists_skips_when_declared_and_legacy_still_rejects() {
    let (core, _g) = new_core("sql3800-ifne");
    ok(&core, "alice", "CREATE TABLE d (id INTEGER, k INTEGER)");
    ok(
        &core,
        "alice",
        "ALTER TABLE d ADD COLUMN IF NOT EXISTS id SERIAL",
    );
    assert_eq!(code(&core, "alice", "DROP SEQUENCE d_id_seq"), "42P01");

    core.execute_sql_in_session_legacy(
        &ctx("alice"),
        &mut ddl_session(),
        "CREATE TABLE lt (body TEXT)",
    )
    .expect("legacy");
    for sql in [
        "ALTER TABLE lt ADD COLUMN id SERIAL",
        "ALTER TABLE lt ADD COLUMN ID TEXT",
        "ALTER TABLE lt ADD COLUMN IF NOT EXISTS id TEXT",
        "ALTER TABLE lt ADD COLUMN x INTEGER, ADD COLUMN id SERIAL",
    ] {
        // intentional: docs/design/rowid-primary-key-separation.md
        assert_eq!(code(&core, "alice", sql), "42601", "{sql}");
    }
    assert!(!column_present(&core, "lt", "x"));
}

#[test]
fn permission_and_existence_come_before_id_check() {
    let (core, _g) = new_core("sql3800-order");
    ok(&core, "alice", "CREATE TABLE fill (k INTEGER)");
    let e = core
        .execute_sql_in_session(
            &ctx("alice"),
            &mut SessionState::default(),
            "ALTER TABLE fill ADD COLUMN id SERIAL",
        )
        .expect_err("no ddl");
    assert_eq!(e.wire_code(), "42501");
    let a = run(&core, "alice", "ALTER TABLE nope ADD COLUMN id SERIAL").expect_err("a");
    let b = run(&core, "alice", "ALTER TABLE nope ADD COLUMN zz SERIAL").expect_err("b");
    assert_eq!(a.wire_code(), "42P01");
    assert_eq!(format!("{a:?}"), format!("{b:?}"));
}

#[test]
fn tenants_are_independent() {
    let (core, _g) = new_core("sql3800-tenants");
    ok(&core, "alice", "CREATE TABLE fill (k INTEGER)");
    fill(&core, "alice", "fill", 3);
    fill(&core, "carol", "fill", 5);
    let out = ok(&core, "carol", "ALTER TABLE fill ADD COLUMN id SERIAL");
    assert!(matches!(out, SqlOutcome::AlterTable { .. }));
    for (t, n) in [("alice", 3), ("bob", 0), ("carol", 5)] {
        assert_eq!(
            ids(&core, t, "fill"),
            some(&(1..=n).collect::<Vec<_>>()),
            "{t}"
        );
    }
}
