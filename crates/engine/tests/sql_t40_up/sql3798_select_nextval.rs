//! `SELECT nextval('<名>')` の単独形（SQL-80・TABLE-24・TABLE-27・TASK-349 のポインタ、Issue #3798。
//! 設計記録: `docs/design/explicit-transaction.md`「#3798 の実装記録」）の結合テスト。
//!
//! 値・件数は PG17 の実測に合わせた絶対値で固定する。採番は非トランザクション（ROLLBACK で値を戻さない）。

use engine::catalog::ColumnType;
use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::exec::{Cell, ColumnMeta};
use engine::sql::mode::SessionState;
use engine::sql::transaction::SessionTransaction;
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::temp_db;
use temp_db::{unique_db_path, CleanupGuard};

fn new_core(label: &str) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(label);
    let storage = Storage::open(&path).expect("open storage");
    (
        EngineCore::from_storage(storage, Box::new(CpuScalarProvider))
            .with_write_lock_wait(std::time::Duration::from_millis(150)),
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

fn tx<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> Result<SqlOutcome, SqlSurfaceError> {
    core.execute_sql_in_txn(&ctx("alice"), session, txn, sql)
}

fn tx_ok<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) {
    tx(core, session, txn, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
}

fn auto(
    core: &EngineCore,
    tenant: &str,
    session: &mut SessionState,
    sql: &str,
) -> Result<SqlOutcome, SqlSurfaceError> {
    core.execute_sql_in_session(&ctx(tenant), session, sql)
}

/// 1 行 1 列の `bigint` 結果の値。件数・列名も同時に固定する。
fn single(out: SqlOutcome, column: &str) -> i64 {
    let SqlOutcome::Query(q) = out else {
        panic!("expected a query result");
    };
    assert_eq!(q.columns.len(), 1);
    assert_eq!(q.rows.len(), 1);
    match &q.columns[0] {
        ColumnMeta::Computed { name, ty, .. } => {
            assert_eq!(name, column);
            assert_eq!(*ty, Some(ColumnType::BigInt));
        }
        other => panic!("unexpected column meta: {other:?}"),
    }
    match q.rows[0].cells[0] {
        Cell::SignedInteger(v) => v,
        ref c => panic!("unexpected cell: {c:?}"),
    }
}

fn nv(core: &EngineCore, tenant: &str, session: &mut SessionState, sql: &str) -> i64 {
    single(
        auto(core, tenant, session, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}")),
        "nextval",
    )
}

fn code(r: Result<SqlOutcome, SqlSurfaceError>) -> &'static str {
    r.expect_err("must fail").wire_code()
}

fn tnv<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> i64 {
    single(
        tx(core, session, txn, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}")),
        "nextval",
    )
}

#[test]
fn autocommit_sequence_of_values_and_alias() {
    let (core, _g) = new_core("sql3798_auto");
    let mut s = ddl_session();
    auto(&core, "alice", &mut s, "CREATE SEQUENCE sq START 5").unwrap();
    assert_eq!(nv(&core, "alice", &mut s, "SELECT nextval('sq')"), 5);
    assert_eq!(nv(&core, "alice", &mut s, "select NEXTVAL('sq');"), 6);
    let aliased = auto(&core, "alice", &mut s, "SELECT nextval('sq') AS x").unwrap();
    assert_eq!(single(aliased, "x"), 7);
    auto(&core, "alice", &mut s, "SELECT setval('sq', 500)").unwrap();
    assert_eq!(nv(&core, "alice", &mut s, "SELECT nextval('sq')"), 501);
    let last = auto(&core, "alice", &mut s, "SELECT lastval()").unwrap();
    assert_eq!(single(last, "lastval"), 501);
}

/// 解決・種別・上限到達は PostgreSQL 17 と同じ SQLSTATE で、拒否は値を消費しない。
#[test]
fn autocommit_resolution_kind_and_limit() {
    let (core, _g) = new_core("sql3798_rej");
    let mut s = ddl_session();
    auto(
        &core,
        "alice",
        &mut s,
        "CREATE SEQUENCE lim MAXVALUE 2 START 1",
    )
    .unwrap();
    auto(&core, "alice", &mut s, "CREATE TABLE t (a INTEGER)").unwrap();
    let nope = auto(&core, "alice", &mut s, "SELECT nextval('nope')");
    assert_eq!(code(nope), "42P01");
    let table = auto(&core, "alice", &mut s, "SELECT nextval('t')");
    assert_eq!(code(table), "42809");
    assert_eq!(nv(&core, "alice", &mut s, "SELECT nextval('lim')"), 1);
    assert_eq!(nv(&core, "alice", &mut s, "SELECT nextval('lim')"), 2);
    for _ in 0..2 {
        let r = auto(&core, "alice", &mut s, "SELECT nextval('lim')");
        assert_eq!(code(r), "2200H");
    }
}

/// 存在しない SCHEMA の修飾は `3F000`、SCHEMA が在って SEQUENCE が無ければ `42P01`（PostgreSQL 17 と同じ）。
#[test]
fn autocommit_qualified_name_resolution_errors() {
    let (core, _g) = new_core("sql3798_qres");
    let mut s = ddl_session();
    auto(&core, "alice", &mut s, "CREATE SCHEMA s").unwrap();
    // `a` は未作成の SCHEMA。修飾の未実装ではなく未作成 SCHEMA の拒否（未実装の形は別テストで固定）。
    let missing_schema = auto(&core, "alice", &mut s, "SELECT nextval('a.b')");
    assert_eq!(code(missing_schema), "3F000");
    let missing_seq = auto(&core, "alice", &mut s, "SELECT nextval('s.nope')");
    assert_eq!(code(missing_seq), "42P01");
}

/// テナントの SCHEMA の修飾名は解決器を通して受理し、autocommit・Tx で同じ値を返す。
/// SCHEMA・SEQUENCE の定義は共有で、現在値はテナントごと。
#[test]
fn tenant_schema_qualified_name_is_accepted() {
    let (core, _g) = new_core("sql3798_qual");
    let mut sa = ddl_session();
    auto(&core, "alice", &mut sa, "CREATE SCHEMA s").unwrap();
    auto(&core, "alice", &mut sa, "CREATE SEQUENCE s.q START 5").unwrap();
    auto(&core, "alice", &mut sa, "CREATE SEQUENCE q START 50").unwrap();
    assert_eq!(nv(&core, "alice", &mut sa, "SELECT nextval('s.q')"), 5);
    // 修飾なしは別の SEQUENCE（public の `q`）。
    assert_eq!(nv(&core, "alice", &mut sa, "SELECT nextval('q')"), 50);
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut sa, &mut txn, "BEGIN");
    assert_eq!(tnv(&core, &mut sa, &mut txn, "SELECT nextval('s.q')"), 6);
    tx_ok(&core, &mut sa, &mut txn, "ROLLBACK");
    assert_eq!(nv(&core, "alice", &mut sa, "SELECT nextval('s.q')"), 7);
    // SCHEMA はテナントごと。他テナントからは存在せず `3F000`（応答は不在の SCHEMA と同じ）。
    let mut sb = ddl_session();
    let mut sc = ddl_session();
    let bob = auto(&core, "bob", &mut sb, "SELECT nextval('s.q')").expect_err("no schema");
    let carol = auto(&core, "carol", &mut sc, "SELECT nextval('s.q')").expect_err("no schema");
    assert_eq!(bob.wire_code(), "3F000");
    assert_eq!(carol.wire_code(), "3F000");
    assert_eq!(bob.to_string(), carol.to_string());
    // 拒否は alice の現在値に影響しない。
    assert_eq!(nv(&core, "alice", &mut sa, "SELECT nextval('s.q')"), 8);
}

/// 他テナントの SCHEMA の有無で、修飾名の応答（SQLSTATE・文言）が変わらない。
#[test]
fn qualified_name_responses_do_not_depend_on_other_tenants_schemas() {
    let (core_with, _g1) = new_core("sql3798_qx_with");
    let (core_without, _g2) = new_core("sql3798_qx_without");
    let mut sa = ddl_session();
    auto(&core_with, "alice", &mut sa, "CREATE SCHEMA other").unwrap();
    auto(&core_with, "alice", &mut sa, "CREATE SEQUENCE other.q").unwrap();
    for sql in ["SELECT nextval('other.q')", "SELECT nextval('other.zz')"] {
        let mut s1 = ddl_session();
        let mut s2 = ddl_session();
        let with = auto(&core_with, "bob", &mut s1, sql).expect_err(sql);
        let without = auto(&core_without, "bob", &mut s2, sql).expect_err(sql);
        assert_eq!(with.wire_code(), "3F000", "{sql}");
        assert_eq!(with.wire_code(), without.wire_code(), "{sql}");
        assert_eq!(with.to_string(), without.to_string(), "{sql}");
    }
}

/// `public.` の修飾は受理し、組み込み SCHEMA・`pg_temp` の修飾は SEQUENCE が無いため `42P01`（Issue #4211）。
/// 引用付きは意図的に `0A000`、数値引数は `42601`。拒否は値を消費しない。
// intentional: docs/design/sequence-namespace-and-ledger.md
#[test]
fn autocommit_public_and_builtin_qualified_names() {
    let (core, _g) = new_core("sql3798_unimpl");
    let mut s = ddl_session();
    auto(&core, "alice", &mut s, "CREATE SEQUENCE lim START 1").unwrap();
    for q in [
        "SELECT nextval('pg_catalog.x')",
        "SELECT nextval('information_schema.x')",
        "SELECT nextval('pg_temp.lim')",
    ] {
        assert_eq!(code(auto(&core, "alice", &mut s, q)), "42P01", "{q}");
    }
    let quoted = auto(&core, "alice", &mut s, "SELECT nextval('\"lim\"')");
    assert_eq!(code(quoted), "0A000");
    let number = auto(&core, "alice", &mut s, "SELECT nextval(1)");
    assert_eq!(code(number), "42601");
    assert_eq!(
        nv(&core, "alice", &mut s, "SELECT nextval('public.lim')"),
        1
    );
    assert_eq!(nv(&core, "alice", &mut s, "SELECT nextval('lim')"), 2);
}

#[test]
fn tx_create_rollback_and_commit_continue() {
    let (core, _g) = new_core("sql3798_tx");
    let mut s = ddl_session();
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    tx_ok(&core, &mut s, &mut txn, "CREATE SEQUENCE sq START 5");
    assert_eq!(tnv(&core, &mut s, &mut txn, "SELECT nextval('sq')"), 5);
    tx_ok(&core, &mut s, &mut txn, "ROLLBACK");
    let gone = auto(&core, "alice", &mut s, "SELECT nextval('sq')");
    assert_eq!(code(gone), "42P01");

    auto(&core, "alice", &mut s, "CREATE SEQUENCE sq2 START 5").unwrap();
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    assert_eq!(tnv(&core, &mut s, &mut txn, "SELECT nextval('sq2')"), 5);
    tx_ok(&core, &mut s, &mut txn, "COMMIT");
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    assert_eq!(tnv(&core, &mut s, &mut txn, "SELECT nextval('sq2')"), 6);
    tx_ok(&core, &mut s, &mut txn, "ROLLBACK");
    assert_eq!(nv(&core, "alice", &mut s, "SELECT nextval('sq2')"), 7);
}

#[test]
fn tx_restart_rollback_and_commit() {
    let (core, _g) = new_core("sql3798_restart");
    let mut s = ddl_session();
    auto(&core, "alice", &mut s, "CREATE SEQUENCE sq START 5").unwrap();
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    tx_ok(
        &core,
        &mut s,
        &mut txn,
        "ALTER SEQUENCE sq RESTART WITH 100",
    );
    assert_eq!(tnv(&core, &mut s, &mut txn, "SELECT nextval('sq')"), 100);
    tx_ok(&core, &mut s, &mut txn, "SELECT setval('sq', 500)");
    assert_eq!(tnv(&core, &mut s, &mut txn, "SELECT nextval('sq')"), 501);
    tx_ok(&core, &mut s, &mut txn, "ROLLBACK");
    assert_eq!(nv(&core, "alice", &mut s, "SELECT nextval('sq')"), 5);

    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    tx_ok(
        &core,
        &mut s,
        &mut txn,
        "ALTER SEQUENCE sq RESTART WITH 100",
    );
    tx_ok(&core, &mut s, &mut txn, "COMMIT");
    assert_eq!(nv(&core, "alice", &mut s, "SELECT nextval('sq')"), 100);
}

#[test]
fn tx_savepoint_rollback_does_not_rewind() {
    let (core, _g) = new_core("sql3798_sp");
    let mut s = ddl_session();
    auto(&core, "alice", &mut s, "CREATE SEQUENCE sq START 5").unwrap();
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    tx_ok(&core, &mut s, &mut txn, "SAVEPOINT p");
    assert_eq!(tnv(&core, &mut s, &mut txn, "SELECT nextval('sq')"), 5);
    tx_ok(&core, &mut s, &mut txn, "ROLLBACK TO p");
    assert_eq!(tnv(&core, &mut s, &mut txn, "SELECT nextval('sq')"), 6);
    tx_ok(&core, &mut s, &mut txn, "COMMIT");
}

#[test]
fn tx_read_only_rejects_nextval() {
    let (core, _g) = new_core("sql3798_ro");
    let mut s = ddl_session();
    auto(&core, "alice", &mut s, "CREATE SEQUENCE sq").unwrap();
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN READ ONLY");
    let e = tx(&core, &mut s, &mut txn, "SELECT nextval('sq')").expect_err("ro");
    assert_eq!(e.wire_code(), "25006");
}

#[test]
fn tenants_are_independent_and_absent_responses_match() {
    let (core, _g) = new_core("sql3798_tenants");
    let mut sa = ddl_session();
    let mut sb = ddl_session();
    let mut sc = ddl_session();
    auto(&core, "alice", &mut sa, "CREATE SEQUENCE sq START 5").unwrap();
    assert_eq!(nv(&core, "alice", &mut sa, "SELECT nextval('sq')"), 5);
    assert_eq!(nv(&core, "bob", &mut sb, "SELECT nextval('sq')"), 5);
    assert_eq!(nv(&core, "alice", &mut sa, "SELECT nextval('sq')"), 6);
    assert_eq!(nv(&core, "bob", &mut sb, "SELECT nextval('sq')"), 6);
    // 定義は共有で状態はテナントごと。carol の初回は START から始まり、他テナントの進みに依らない。
    assert_eq!(nv(&core, "carol", &mut sc, "SELECT nextval('sq')"), 5);
    // 不在の名前の応答は名前以外が一致する。
    let a = auto(&core, "carol", &mut sc, "SELECT nextval('yy')").expect_err("absent");
    let b = auto(&core, "carol", &mut sc, "SELECT nextval('zz')").expect_err("absent");
    assert_eq!(a.wire_code(), "42P01");
    assert_eq!(a.wire_code(), b.wire_code());
    assert_eq!(a.to_string().replace("yy", "zz"), b.to_string());
}

#[test]
fn tx_savepoint_around_ddl_rolls_back_the_sequence_but_not_issued_values() {
    let (core, _g) = new_core("sql3798_sp_ddl");
    let mut s = ddl_session();
    auto(&core, "alice", &mut s, "CREATE SEQUENCE keep START 5").unwrap();
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    tx_ok(&core, &mut s, &mut txn, "SAVEPOINT p");
    tx_ok(&core, &mut s, &mut txn, "CREATE SEQUENCE inner_sq START 7");
    assert_eq!(
        tnv(&core, &mut s, &mut txn, "SELECT nextval('inner_sq')"),
        7
    );
    assert_eq!(tnv(&core, &mut s, &mut txn, "SELECT nextval('keep')"), 5);
    tx_ok(&core, &mut s, &mut txn, "ROLLBACK TO p");
    // DDL は戻り、確定済みの SEQUENCE の払い出し済みの値は戻らない。
    assert_eq!(tnv(&core, &mut s, &mut txn, "SELECT nextval('keep')"), 6);
    let gone = tx(&core, &mut s, &mut txn, "SELECT nextval('inner_sq')").expect_err("rolled back");
    assert_eq!(gone.wire_code(), "42P01");
    tx_ok(&core, &mut s, &mut txn, "ROLLBACK");
    assert_eq!(nv(&core, "alice", &mut s, "SELECT nextval('keep')"), 7);
}

/// 越境: alice の定義の有無で、bob の不在・存在の応答（SQLSTATE・文言・値）が変わらない。
#[test]
fn other_tenants_definition_state_does_not_change_responses() {
    let (core_with, _g1) = new_core("sql3798_x_with");
    let (core_without, _g2) = new_core("sql3798_x_without");
    let mut sa = ddl_session();
    auto(&core_with, "alice", &mut sa, "CREATE SEQUENCE sq START 5").unwrap();
    assert_eq!(nv(&core_with, "alice", &mut sa, "SELECT nextval('sq')"), 5);
    let mut sb1 = ddl_session();
    let mut sb2 = ddl_session();
    let with = auto(&core_with, "bob", &mut sb1, "SELECT nextval('other')").expect_err("absent");
    let without =
        auto(&core_without, "bob", &mut sb2, "SELECT nextval('other')").expect_err("absent");
    assert_eq!(with.wire_code(), without.wire_code());
    assert_eq!(with.to_string(), without.to_string());
    // alice が採番を進めても、bob の初回は START から。
    assert_eq!(nv(&core_with, "bob", &mut sb1, "SELECT nextval('sq')"), 5);
}

/// 権限（束縛ロール）: 解決（`42P01`・`42809`）→ 権限（`42501`）の順で、USAGE だけ・UPDATE だけでも通り、
/// 拒否は値を消費しない。
#[test]
fn bound_role_privileges_for_select_nextval() {
    let (core, _g) = new_core("sql3798_acl");
    let mut op = ddl_session();
    auto(&core, "alice", &mut op, "CREATE ROLE ra").unwrap();
    auto(&core, "alice", &mut op, "CREATE ROLE rb").unwrap();
    auto(&core, "alice", &mut op, "CREATE SEQUENCE q START 5").unwrap();
    auto(&core, "alice", &mut op, "CREATE TABLE t (a INTEGER)").unwrap();
    let mut b = SessionState::default();
    assert!(b.bind_resolution_tenant("alice"));
    b.bind_role_ids(2, 2);

    // 権限なし: 42501。不在は権限なしでも 42P01、別の種類は 42809（どちらも権限より先）。
    assert_eq!(
        code(auto(&core, "alice", &mut b, "SELECT nextval('q')")),
        "42501"
    );
    assert_eq!(
        code(auto(&core, "alice", &mut b, "SELECT nextval('nope')")),
        "42P01"
    );
    assert_eq!(
        code(auto(&core, "alice", &mut b, "SELECT nextval('t')")),
        "42809"
    );

    // USAGE だけで通る。拒否の間に値は消費されていない。
    let mut own = SessionState::default();
    own.bind_role_ids(1, 1);
    own.allow_ddl();
    auto(&core, "alice", &mut own, "GRANT USAGE ON SEQUENCE q TO rb").unwrap();
    assert_eq!(nv(&core, "alice", &mut b, "SELECT nextval('q')"), 5);
    auto(
        &core,
        "alice",
        &mut own,
        "REVOKE USAGE ON SEQUENCE q FROM rb",
    )
    .unwrap();
    assert_eq!(
        code(auto(&core, "alice", &mut b, "SELECT nextval('q')")),
        "42501"
    );

    // UPDATE だけでも通る。
    auto(&core, "alice", &mut own, "GRANT UPDATE ON SEQUENCE q TO rb").unwrap();
    assert_eq!(nv(&core, "alice", &mut b, "SELECT nextval('q')"), 6);
    auto(
        &core,
        "alice",
        &mut own,
        "REVOKE UPDATE ON SEQUENCE q FROM rb",
    )
    .unwrap();

    // SELECT だけでは通らず、拒否の後も値は消費されていない（所有者の次の採番が 7）。
    auto(&core, "alice", &mut own, "GRANT SELECT ON SEQUENCE q TO rb").unwrap();
    assert_eq!(
        code(auto(&core, "alice", &mut b, "SELECT nextval('q')")),
        "42501"
    );
    assert_eq!(nv(&core, "alice", &mut op, "SELECT nextval('q')"), 7);
}
