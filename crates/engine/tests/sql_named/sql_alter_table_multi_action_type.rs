//! `ALTER COLUMN TYPE` を含む `ALTER TABLE` の複数アクション（TABLE-39 (5)・TABLE-40・TABLE-19、
//! Issue #4370）の結合テスト。PostgreSQL 17 との照合結果は `docs/design/alter-table-multi-action.md`。
//!
//! 受理した形の列型と行の値、途中失敗の原子性、PostgreSQL と値が変わりうる形の固定文言の `0A000`、
//! 3 テナントでの非漏えいを固定する。

use engine::catalog::ColumnType;
use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::exec::{Cell, ColumnMeta, QueryResult};
use engine::sql::mode::SessionState;
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::temp_db;
use temp_db::{unique_db_path, CleanupGuard};

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn open(label: &str) -> (CleanupGuard, EngineCore) {
    let path = unique_db_path(label);
    let guard = CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    (
        guard,
        EngineCore::from_storage(storage, Box::new(CpuScalarProvider)),
    )
}

fn exec_as(core: &EngineCore, tenant: &str, sql: &str) -> Result<SqlOutcome, SqlSurfaceError> {
    let mut s = SessionState::default();
    s.allow_ddl();
    core.execute_sql_in_session(&ctx(tenant), &mut s, sql)
}

fn ok(core: &EngineCore, sql: &str) {
    exec_as(core, "alice", sql).unwrap_or_else(|e| panic!("{sql} must succeed, got {e:?}"));
}

fn fail(core: &EngineCore, sql: &str) -> SqlSurfaceError {
    exec_as(core, "alice", sql).expect_err(&format!("{sql} must fail"))
}

fn query_as(core: &EngineCore, tenant: &str, sql: &str) -> QueryResult {
    core.execute_sql(&ctx(tenant), sql)
        .unwrap_or_else(|e| panic!("{sql} must succeed, got {e:?}"))
}

/// 全列を表示用の文字列（NULL は `NULL`）の行として id 昇順に返す。
fn rows_as(core: &EngineCore, tenant: &str, sql: &str) -> Vec<Vec<String>> {
    query_as(core, tenant, sql)
        .rows
        .into_iter()
        .map(|r| {
            r.cells
                .into_iter()
                .map(|c| match c {
                    Cell::Null => "NULL".to_string(),
                    other => format!("{other:?}"),
                })
                .collect()
        })
        .collect()
}

fn column_type(core: &EngineCore, table: &str, col: &str) -> ColumnType {
    let r = query_as(core, "alice", &format!("SELECT {col} FROM {table} LIMIT 1"));
    match r.columns.first().expect("column") {
        ColumnMeta::Scalar { ty, .. } => ty.clone(),
        ColumnMeta::Computed { ty, .. } => ty.clone().expect("static type"),
        other => panic!("unexpected column meta {other:?}"),
    }
}

fn insert_as(core: &EngineCore, tenant: &str, table: &str, id: u64, cols: &str, vals: &str) {
    let sql = format!(
        "INSERT INTO {table} (id, {cols}) VALUES ({id}, {vals}) USING OPERATION_ID '{tenant}-{table}-{id}'"
    );
    exec_as(core, tenant, &sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
}

fn new_t(core: &EngineCore) {
    ok(
        core,
        "CREATE TABLE t (id BIGINT PRIMARY KEY, qty INTEGER, note TEXT)",
    );
    insert_as(core, "alice", "t", 1, "qty, note", "5, 'n'");
}

#[test]
fn type_with_add_and_drop_is_applied_atomically() {
    let (_g, core) = open("mt-basic");
    new_t(&core);
    ok(
        &core,
        "ALTER TABLE t ALTER COLUMN qty TYPE BIGINT USING qty + 1, ADD COLUMN c TEXT DEFAULT 'd', DROP COLUMN note",
    );
    assert_eq!(column_type(&core, "t", "qty"), ColumnType::BigInt);
    assert_eq!(
        rows_as(&core, "alice", "SELECT qty, c FROM t ORDER BY id LIMIT 10").len(),
        1
    );
    let row = &rows_as(&core, "alice", "SELECT qty, c FROM t ORDER BY id LIMIT 10")[0];
    assert!(row[0].contains('6') && row[1].contains('d'), "{row:?}");
    // DROP COLUMN note が効いている。
    assert_eq!(
        fail(&core, "SELECT note FROM t LIMIT 1").wire_code(),
        "42703"
    );
}

#[test]
fn two_type_targets_and_generated_column_reads_the_new_type() {
    let (_g, core) = open("mt-two");
    ok(
        &core,
        "CREATE TABLE t (id BIGINT PRIMARY KEY, a INTEGER, b INTEGER)",
    );
    insert_as(&core, "alice", "t", 1, "a, b", "4, 20");
    ok(
        &core,
        "ALTER TABLE t ALTER COLUMN a TYPE BIGINT, ALTER COLUMN b TYPE TEXT, ADD COLUMN g BIGINT GENERATED ALWAYS AS (a * 2) STORED",
    );
    assert_eq!(column_type(&core, "t", "a"), ColumnType::BigInt);
    assert_eq!(column_type(&core, "t", "b"), ColumnType::Text);
    let row = &rows_as(&core, "alice", "SELECT a, b, g FROM t LIMIT 10")[0];
    assert!(row[2].contains('8'), "{row:?}");
}

#[test]
fn drop_default_and_drop_not_null_take_effect_before_the_type_change() {
    let (_g, core) = open("mt-attr");
    ok(
        &core,
        "CREATE TABLE d (id BIGINT PRIMARY KEY, a TEXT DEFAULT '5')",
    );
    // どちらの記述順でも DROP DEFAULT が先に効く（PostgreSQL 17 と同じ）。
    ok(
        &core,
        "ALTER TABLE d ALTER COLUMN a TYPE INTEGER USING 0, ALTER COLUMN a DROP DEFAULT",
    );
    assert_eq!(column_type(&core, "d", "a"), ColumnType::Integer);
    ok(
        &core,
        "INSERT INTO d (id) VALUES (1) USING OPERATION_ID 'd-1'",
    );
    assert!(rows_as(&core, "alice", "SELECT a FROM d LIMIT 10")[0][0] == "NULL");
    ok(
        &core,
        "CREATE TABLE nn (id BIGINT PRIMARY KEY, a INTEGER NOT NULL)",
    );
    insert_as(&core, "alice", "nn", 1, "a", "5");
    ok(
        &core,
        "ALTER TABLE nn ALTER COLUMN a TYPE INTEGER USING NULL, ALTER COLUMN a DROP NOT NULL",
    );
    assert!(rows_as(&core, "alice", "SELECT a FROM nn LIMIT 10")[0][0] == "NULL");
    // SET NOT NULL は型変更の後に効くため、USING NULL とは両立せず 23502 で何も変わらない。
    ok(&core, "CREATE TABLE sn (id BIGINT PRIMARY KEY, a INTEGER)");
    insert_as(&core, "alice", "sn", 1, "a", "5");
    assert_eq!(
        fail(
            &core,
            "ALTER TABLE sn ALTER COLUMN a TYPE INTEGER USING NULL, ALTER COLUMN a SET NOT NULL"
        )
        .wire_code(),
        "23502"
    );
    assert!(rows_as(&core, "alice", "SELECT a FROM sn LIMIT 10")[0][0].contains('5'));
}

#[test]
fn failing_type_leaves_no_column_row_or_sequence() {
    let (_g, core) = open("mt-atomic");
    ok(&core, "CREATE TABLE t (id BIGINT PRIMARY KEY, a TEXT)");
    insert_as(&core, "alice", "t", 1, "a", "'abcdef'");
    let err = fail(
        &core,
        "ALTER TABLE t ADD COLUMN s SERIAL, ALTER COLUMN a TYPE VARCHAR(1)",
    );
    assert_eq!(err.wire_code(), "22001");
    assert_eq!(column_type(&core, "t", "a"), ColumnType::Text);
    assert_eq!(fail(&core, "SELECT s FROM t LIMIT 1").wire_code(), "42703");
    assert_eq!(
        fail(&core, "SELECT nextval('t_s_seq')").wire_code(),
        "42P01"
    );
    assert!(rows_as(&core, "alice", "SELECT a FROM t LIMIT 10")[0][0].contains("abcdef"));
}

/// 他テナントの行が変換に失敗しても、文は固定の失敗で何も変わらず、文言に値・テナント・id が出ない。
/// 成功時は各テナントが自分の行を新しい型で読める。
#[test]
fn three_tenants_failure_and_success_do_not_leak() {
    let (_g, core) = open("mt-tenants");
    ok(&core, "CREATE TABLE t (id BIGINT PRIMARY KEY, a TEXT)");
    insert_as(&core, "alice", "t", 1, "a", "'x'");
    insert_as(&core, "bob", "t", 2, "a", "'secretbob'");
    insert_as(&core, "carol", "t", 3, "a", "'y'");
    let err = fail(
        &core,
        "ALTER TABLE t ADD COLUMN c INTEGER, ALTER COLUMN a TYPE VARCHAR(3)",
    );
    assert_eq!(err.wire_code(), "22001");
    let msg = err.to_string();
    for leaked in ["secretbob", "bob", "carol", "2"] {
        assert!(!msg.contains(leaked), "leaked {leaked:?} in {msg:?}");
    }
    assert_eq!(column_type(&core, "t", "a"), ColumnType::Text);
    ok(
        &core,
        "ALTER TABLE t ADD COLUMN c INTEGER, ALTER COLUMN a TYPE VARCHAR(20)",
    );
    for (tenant, want) in [("alice", "x"), ("bob", "secretbob"), ("carol", "y")] {
        let rows = rows_as(&core, tenant, "SELECT a, c FROM t LIMIT 10");
        assert_eq!(rows.len(), 1, "{tenant}");
        assert!(
            rows[0][0].contains(want) && rows[0][1] == "NULL",
            "{rows:?}"
        );
    }
}

/// 同じ列への型変更の重複は PostgreSQL 17 も `0A000` で拒否する。表は変わらない。
// intentional: docs/design/alter-table-multi-action.md
#[test]
fn altering_the_same_column_type_twice_is_rejected() {
    let (_g, core) = open("mt-twice");
    ok(&core, "CREATE TABLE t (id BIGINT PRIMARY KEY, a INTEGER)");
    let err = fail(
        &core,
        "ALTER TABLE t ALTER COLUMN a TYPE BIGINT, ALTER COLUMN a TYPE TEXT",
    );
    assert_eq!(err.wire_code(), "0A000");
    assert_eq!(column_type(&core, "t", "a"), ColumnType::Integer);
}

/// USING が同じ文の別の型変更対象・DROP 対象の列を読む形は、PostgreSQL 17 は受理するが元の表で評価するため
/// 本実装の逐次適用と値が変わりうる。固定文言の `0A000` で拒否し、表は変わらない。
// tracked: #3534
#[test]
fn using_that_reads_a_column_changed_by_the_same_statement_is_rejected() {
    let (_g, core) = open("mt-reject");
    ok(
        &core,
        "CREATE TABLE t (id BIGINT PRIMARY KEY, a INTEGER, b INTEGER, c TEXT)",
    );
    insert_as(&core, "alice", "t", 1, "a, b, c", "1, 2, '3'");
    for sql in [
        "ALTER TABLE t ALTER COLUMN a TYPE TEXT, ALTER COLUMN b TYPE TEXT USING a || 'x'",
        "ALTER TABLE t ALTER COLUMN b TYPE TEXT USING a + 1, ALTER COLUMN a TYPE TEXT",
        "ALTER TABLE t ALTER COLUMN a TYPE INTEGER USING c::int, DROP COLUMN c",
        "ALTER TABLE t DROP COLUMN c, ALTER COLUMN a TYPE INTEGER USING c::int",
    ] {
        let err = fail(&core, sql);
        assert_eq!(err.wire_code(), "0A000", "{sql}");
        assert!(!err.to_string().contains('3'), "{err}");
    }
    assert_eq!(column_type(&core, "t", "a"), ColumnType::Integer);
    assert_eq!(column_type(&core, "t", "c"), ColumnType::Text);
}

/// 存在しない列・ADD した列・DROP した列への型変更は PostgreSQL 17 と同じ `42703`。
#[test]
fn type_change_of_added_or_dropped_columns_is_42703() {
    let (_g, core) = open("mt-42703");
    ok(&core, "CREATE TABLE t (id BIGINT PRIMARY KEY, a INTEGER)");
    for sql in [
        "ALTER TABLE t ADD COLUMN x INTEGER, ALTER COLUMN x TYPE BIGINT",
        "ALTER TABLE t ALTER COLUMN a TYPE INTEGER USING x, ADD COLUMN x INTEGER DEFAULT 3",
        "ALTER TABLE t DROP COLUMN a, ALTER COLUMN a TYPE TEXT",
        "ALTER TABLE t ALTER COLUMN a TYPE TEXT, DROP COLUMN a",
    ] {
        assert_eq!(fail(&core, sql).wire_code(), "42703", "{sql}");
    }
    assert_eq!(column_type(&core, "t", "a"), ColumnType::Integer);
}

/// 2 本以上の型変更対象列を同時に参照する CHECK を持つ表は、列ごとの再検証が途中の状態で `23514` に
/// なるため固定文言の `0A000` で拒否する。行・列型は変わらない（PostgreSQL は最終状態を検証して受理する。
/// 同じ文の別の列の CHECK だけを参照する型変更は従来どおり受理する）。
// tracked: #3534
#[test]
fn type_changes_of_columns_sharing_a_check_are_rejected_without_side_effects() {
    let (_g, core) = open("mt-shared-check");
    ok(
        &core,
        "CREATE TABLE t (id BIGINT PRIMARY KEY, a INTEGER, b INTEGER, c INTEGER, CHECK (a = b), CHECK (c > 0))",
    );
    insert_as(&core, "alice", "t", 1, "a, b, c", "1, 1, 1");
    let err = fail(
        &core,
        "ALTER TABLE t ALTER COLUMN a TYPE BIGINT USING a + 1, ALTER COLUMN b TYPE BIGINT USING b + 1",
    );
    assert_eq!(err.wire_code(), "0A000");
    assert_eq!(column_type(&core, "t", "a"), ColumnType::Integer);
    assert_eq!(column_type(&core, "t", "b"), ColumnType::Integer);
    // 別々の CHECK にしか現れない列の同時変更は受理する。
    ok(
        &core,
        "ALTER TABLE t ALTER COLUMN a TYPE BIGINT, ALTER COLUMN c TYPE BIGINT",
    );
}
