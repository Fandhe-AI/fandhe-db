//! 採番方式の表の `id` 列への `DROP COLUMN`・`RENAME COLUMN`・`ALTER COLUMN TYPE`（TABLE-23・TABLE-24 のポインタ、
//! Issue #4209。設計記録: `docs/design/rowid-primary-key-separation.md`）の結合テスト。
//!
//! 採番方式の表の `id` は通常の列で PG17 と同じ結果になる。疑似列 `id` を持つ表（従来方式・移行済み）は拒否のまま。

use engine::catalog::ColumnType;
use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::exec::{Cell, ColumnMeta};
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

fn session() -> SessionState {
    let mut s = SessionState::default();
    s.allow_ddl();
    s
}

fn run(core: &EngineCore, t: &str, sql: &str) -> Result<SqlOutcome, SqlSurfaceError> {
    core.execute_sql_in_session(&ctx(t), &mut session(), sql)
}

fn ok(core: &EngineCore, t: &str, sql: &str) -> SqlOutcome {
    run(core, t, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"))
}

fn code(core: &EngineCore, t: &str, sql: &str) -> &'static str {
    run(core, t, sql).expect_err(sql).wire_code()
}

/// 明示 Tx（共有の `SessionTransaction`）の 1 文。
struct Tx<'a> {
    core: &'a EngineCore,
    session: SessionState,
    txn: engine::sql::transaction::SessionTransaction<'a>,
}

impl<'a> Tx<'a> {
    fn new(core: &'a EngineCore) -> Self {
        Tx {
            core,
            session: session(),
            txn: core.new_session_transaction(),
        }
    }

    fn step(&mut self, sql: &str) -> Result<SqlOutcome, SqlSurfaceError> {
        self.core
            .execute_sql_in_txn(&ctx("alice"), &mut self.session, &mut self.txn, sql)
    }
}

fn select(core: &EngineCore, t: &str, sql: &str) -> engine::sql::exec::QueryResult {
    match core.execute_sql(&ctx(t), sql) {
        Ok(r) => r,
        Err(e) => panic!("{sql}: {e:?}"),
    }
}

fn int(c: Option<&Cell>) -> Option<i64> {
    match c {
        Some(Cell::SignedInteger(v)) => Some(*v),
        Some(Cell::Integer(v)) => Some(i64::try_from(*v).expect("fits")),
        Some(Cell::Null) => None,
        other => panic!("integer cell expected, got {other:?}"),
    }
}

fn col_ints(core: &EngineCore, t: &str, sql: &str) -> Vec<Option<i64>> {
    select(core, t, sql)
        .rows
        .iter()
        .map(|r| int(r.cells.first()))
        .collect()
}

fn seed(core: &EngineCore) {
    ok(core, "alice", "CREATE TABLE t (id INTEGER, k INTEGER)");
    ok(
        core,
        "alice",
        "INSERT INTO t (id, k) VALUES (100, 10), (5, 20)",
    );
}

#[test]
fn rename_id_column_keeps_values_and_rowid_order() {
    let (core, _g) = new_core("sql4209-rename");
    seed(&core);
    ok(&core, "alice", "ALTER TABLE t RENAME COLUMN id TO uid");
    assert_eq!(code(&core, "alice", "SELECT id FROM t"), "42703");
    assert_eq!(
        col_ints(&core, "alice", "SELECT uid FROM t ORDER BY k"),
        vec![Some(100), Some(5)]
    );
    assert_eq!(
        col_ints(&core, "alice", "SELECT k FROM t WHERE uid = 100"),
        vec![Some(10)]
    );
    ok(&core, "alice", "ALTER TABLE t RENAME COLUMN uid TO id");
    assert_eq!(
        col_ints(&core, "alice", "SELECT id FROM t ORDER BY k"),
        vec![Some(100), Some(5)]
    );
    // 改名先が既存の `id` なら 42701、`id` を消した後は受理される。
    assert_eq!(
        code(&core, "alice", "ALTER TABLE t RENAME COLUMN k TO id"),
        "42701"
    );
    ok(&core, "alice", "ALTER TABLE t DROP COLUMN id");
    ok(&core, "alice", "ALTER TABLE t RENAME COLUMN k TO id");
    assert_eq!(
        col_ints(&core, "alice", "SELECT id FROM t ORDER BY id"),
        vec![Some(10), Some(20)]
    );
}

#[test]
fn alter_id_type_converts_values_and_result_type() {
    let (core, _g) = new_core("sql4209-type");
    seed(&core);
    ok(&core, "alice", "ALTER TABLE t ALTER COLUMN id TYPE BIGINT");
    let r = select(&core, "alice", "SELECT id FROM t ORDER BY k");
    assert_eq!(
        r.columns.first(),
        Some(&ColumnMeta::Scalar {
            name: "id".to_string(),
            ty: ColumnType::BigInt
        })
    );
    assert_eq!(
        col_ints(&core, "alice", "SELECT id FROM t ORDER BY k"),
        vec![Some(100), Some(5)]
    );
    ok(
        &core,
        "alice",
        "ALTER TABLE t ALTER COLUMN id SET DATA TYPE TEXT",
    );
    let r = select(&core, "alice", "SELECT id FROM t ORDER BY k");
    assert!(matches!(r.rows[0].cells.first(), Some(Cell::Text(s)) if s == "100"));
    ok(
        &core,
        "alice",
        "ALTER TABLE t ALTER COLUMN id TYPE INTEGER USING id::integer * 2",
    );
    assert_eq!(
        col_ints(&core, "alice", "SELECT id FROM t ORDER BY k"),
        vec![Some(200), Some(10)]
    );
}

#[test]
fn drop_id_column_then_readd_is_null() {
    let (core, _g) = new_core("sql4209-drop");
    seed(&core);
    ok(&core, "alice", "ALTER TABLE t DROP COLUMN id");
    assert_eq!(code(&core, "alice", "SELECT id FROM t"), "42703");
    assert_eq!(
        col_ints(&core, "alice", "SELECT k FROM t ORDER BY k"),
        vec![Some(10), Some(20)]
    );
    ok(&core, "alice", "ALTER TABLE t ADD COLUMN id TEXT");
    let r = select(&core, "alice", "SELECT id FROM t");
    assert_eq!(r.rows.len(), 2);
    assert!(r
        .rows
        .iter()
        .all(|row| matches!(row.cells.first(), Some(Cell::Null))));
    // 複数アクション。
    ok(
        &core,
        "alice",
        "ALTER TABLE t DROP COLUMN id, ADD COLUMN id INTEGER",
    );
}

#[test]
fn primary_key_and_serial_follow_rename_and_drop() {
    let (core, _g) = new_core("sql4209-follow");
    ok(
        &core,
        "alice",
        "CREATE TABLE p (id BIGINT PRIMARY KEY, v INTEGER)",
    );
    ok(&core, "alice", "INSERT INTO p (id, v) VALUES (1, 1)");
    ok(&core, "alice", "ALTER TABLE p RENAME COLUMN id TO uid");
    assert_eq!(
        code(&core, "alice", "INSERT INTO p (uid, v) VALUES (1, 2)"),
        "23505"
    );
    ok(
        &core,
        "alice",
        "ALTER TABLE p ALTER COLUMN uid TYPE INTEGER",
    );
    assert_eq!(
        code(&core, "alice", "INSERT INTO p (uid, v) VALUES (1, 2)"),
        "23505"
    );

    ok(&core, "alice", "CREATE TABLE s (k INTEGER)");
    ok(&core, "alice", "INSERT INTO s (k) VALUES (1)");
    ok(&core, "alice", "ALTER TABLE s ADD COLUMN id SERIAL");
    ok(&core, "alice", "ALTER TABLE s RENAME COLUMN id TO n");
    ok(&core, "alice", "INSERT INTO s (k) VALUES (2)");
    assert_eq!(
        col_ints(&core, "alice", "SELECT n FROM s ORDER BY k"),
        vec![Some(1), Some(2)]
    );
    assert_eq!(code(&core, "alice", "DROP SEQUENCE s_id_seq"), "2BP01");
    ok(&core, "alice", "ALTER TABLE s RENAME COLUMN n TO id");
    ok(&core, "alice", "ALTER TABLE s DROP COLUMN id");
    assert_eq!(code(&core, "alice", "DROP SEQUENCE s_id_seq"), "42P01");
}

#[test]
fn explicit_transaction_commit_rollback_and_savepoint() {
    for (op, check_after, check_before) in [
        (
            "ALTER TABLE t RENAME COLUMN id TO uid",
            "SELECT uid FROM t ORDER BY k",
            "SELECT id FROM t ORDER BY k",
        ),
        (
            "ALTER TABLE t DROP COLUMN id",
            "SELECT k FROM t ORDER BY k",
            "SELECT id FROM t ORDER BY k",
        ),
        (
            "ALTER TABLE t ALTER COLUMN id TYPE BIGINT",
            "SELECT id FROM t ORDER BY k",
            "SELECT id FROM t ORDER BY k",
        ),
    ] {
        let (core, _g) = new_core("sql4209-tx");
        seed(&core);
        let mut t = Tx::new(&core);
        t.step("BEGIN").expect("begin");
        t.step(op).unwrap_or_else(|e| panic!("{op}: {e:?}"));
        t.step(check_after)
            .unwrap_or_else(|e| panic!("{check_after}: {e:?}"));
        t.step("ROLLBACK").expect("rollback");
        assert_eq!(
            col_ints(&core, "alice", "SELECT id FROM t ORDER BY k"),
            vec![Some(100), Some(5)],
            "{op}"
        );

        let mut t = Tx::new(&core);
        t.step("BEGIN").expect("begin");
        t.step("SAVEPOINT before").expect("sp");
        t.step(op).unwrap_or_else(|e| panic!("{op}: {e:?}"));
        t.step("SAVEPOINT after").expect("sp2");
        t.step("ROLLBACK TO after").expect("rb after");
        t.step(check_after)
            .unwrap_or_else(|e| panic!("{check_after}: {e:?}"));
        t.step("ROLLBACK TO before").expect("rb before");
        t.step(check_before)
            .unwrap_or_else(|e| panic!("{check_before}: {e:?}"));
        t.step(op).unwrap_or_else(|e| panic!("{op}: {e:?}"));
        t.step("COMMIT").expect("commit");
        run(&core, "alice", check_after).unwrap_or_else(|e| panic!("{check_after}: {e:?}"));
    }
}

#[test]
fn legacy_tables_keep_rejecting_pseudo_id() {
    let (core, _g) = new_core("sql4209-legacy");
    core.execute_sql_in_session_legacy(
        &ctx("alice"),
        &mut session(),
        "CREATE TABLE lt (body TEXT)",
    )
    .expect("legacy");
    for (sql, want) in [
        ("ALTER TABLE lt DROP COLUMN id", "42601"),
        ("ALTER TABLE lt DROP COLUMN \"ID\"", "42601"),
        ("ALTER TABLE lt ALTER COLUMN id TYPE TEXT", "42601"),
        ("ALTER TABLE lt ALTER COLUMN id SET DATA TYPE TEXT", "42601"),
        ("ALTER TABLE lt RENAME COLUMN id TO x", "42703"),
        ("ALTER TABLE lt RENAME COLUMN body TO id", "42703"),
        (
            "ALTER TABLE lt ADD COLUMN x INTEGER, DROP COLUMN id",
            "42601",
        ),
    ] {
        // intentional: docs/design/rowid-primary-key-separation.md
        assert_eq!(code(&core, "alice", sql), want, "{sql}");
        let mut t = Tx::new(&core);
        t.step("BEGIN").expect("begin");
        let e = t.step(sql).expect_err(sql);
        assert_eq!(e.wire_code(), want, "tx {sql}");
    }
    assert_eq!(
        col_ints(&core, "alice", "SELECT id FROM lt"),
        Vec::<Option<i64>>::new()
    );
}

#[test]
fn other_id_actions_stay_syntax_errors_and_order_is_permission_then_existence() {
    let (core, _g) = new_core("sql4209-order");
    seed(&core);
    for sql in [
        "ALTER TABLE t ALTER COLUMN id SET NOT NULL",
        "ALTER TABLE t ALTER COLUMN id SET DEFAULT 1",
        "ALTER TABLE t ALTER COLUMN id DROP DEFAULT",
        "ALTER TABLE t ALTER COLUMN id DROP EXPRESSION",
    ] {
        assert_eq!(code(&core, "alice", sql), "42601", "{sql}");
    }
    let e = core
        .execute_sql_in_session(
            &ctx("alice"),
            &mut SessionState::default(),
            "ALTER TABLE t DROP COLUMN id",
        )
        .expect_err("no ddl");
    assert_eq!(e.wire_code(), "42501");
    for (a, b) in [
        (
            "ALTER TABLE nope DROP COLUMN id",
            "ALTER TABLE nope DROP COLUMN zz",
        ),
        (
            "ALTER TABLE nope ALTER COLUMN id TYPE TEXT",
            "ALTER TABLE nope ALTER COLUMN zz TYPE TEXT",
        ),
        (
            "ALTER TABLE nope RENAME COLUMN id TO x",
            "ALTER TABLE nope RENAME COLUMN zz TO x",
        ),
    ] {
        let ea = run(&core, "alice", a).expect_err(a);
        let eb = run(&core, "alice", b).expect_err(b);
        assert_eq!(ea.wire_code(), "42P01");
        assert_eq!(format!("{ea:?}"), format!("{eb:?}"));
    }
}

#[test]
fn other_tenants_rows_do_not_change_the_response() {
    let mut outcomes = Vec::new();
    for (alice_rows, carol_rows) in [(0, 0), (2, 0), (0, 3), (2, 3)] {
        let (core, _g) = new_core("sql4209-tenants");
        ok(&core, "alice", "CREATE TABLE t (id INTEGER, k INTEGER)");
        for i in 0..alice_rows {
            ok(
                &core,
                "alice",
                &format!("INSERT INTO t (id, k) VALUES ({i}, {i})"),
            );
        }
        for i in 0..carol_rows {
            ok(
                &core,
                "carol",
                &format!("INSERT INTO t (id, k) VALUES ({i}, {i})"),
            );
        }
        let a = ok(&core, "alice", "ALTER TABLE t ALTER COLUMN id TYPE BIGINT");
        let b = ok(&core, "bob", "ALTER TABLE t RENAME COLUMN id TO uid");
        let c = ok(&core, "carol", "ALTER TABLE t DROP COLUMN uid");
        outcomes.push(format!("{a:?}|{b:?}|{c:?}"));
        assert_eq!(
            col_ints(&core, "alice", "SELECT k FROM t ORDER BY k").len(),
            alice_rows as usize
        );
        assert_eq!(
            col_ints(&core, "carol", "SELECT k FROM t ORDER BY k").len(),
            carol_rows as usize
        );
    }
    assert!(outcomes.windows(2).all(|w| w[0] == w[1]));
}

#[test]
fn id_behaves_like_an_ordinary_column_for_dependencies() {
    let (core, _g) = new_core("sql4209-same-shape");
    ok(
        &core,
        "alice",
        "CREATE TABLE t (id INTEGER, k2 INTEGER, UNIQUE (id), UNIQUE (k2))",
    );
    let a = run(&core, "alice", "ALTER TABLE t DROP COLUMN id").expect_err("a");
    let b = run(&core, "alice", "ALTER TABLE t DROP COLUMN k2").expect_err("b");
    assert_eq!(a.wire_code(), b.wire_code());
}
