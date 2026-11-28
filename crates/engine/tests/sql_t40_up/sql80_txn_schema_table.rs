//! 明示トランザクション内の SCHEMA 配下の表の `CREATE TABLE`（SQL-80・SQL-31・TABLE-27・TASK-349 のポインタ、
//! Issue #3607。設計記録: `docs/design/explicit-transaction.md`「#3607 の実装記録」）の結合テスト。
//!
//! 受理（修飾名・`search_path` で解決した未修飾名）、COMMIT・ROLLBACK・ROLLBACK TO の matrix、後続の文の
//! 名前解決（同名の `public` の表を変えない。P0）、拡張クエリの Execute の拒否、テナント境界（他テナントの
//! SCHEMA と存在しない SCHEMA で応答が同一）、残す拒否（SERIAL・IDENTITY は #3608、ENUM は #3609、
//! 同じ Tx の `CREATE SCHEMA` の直後は #3533）を固定する。`sql80_txn_serial_columns.rs` と同じ流儀。

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::exec::Cell;
use engine::sql::mode::SessionState;
use engine::sql::transaction::{SessionTransaction, TransactionStatus};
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

/// 接続にテナント `alice` を束縛したセッション（拡張クエリの Parse が SCHEMA 修飾を解決するのに要る）。
fn bound_session() -> SessionState {
    let mut session = ddl_session();
    assert!(session.bind_resolution_tenant("alice"));
    session
}

/// 拡張クエリ相当: Parse して Bind した文（`public` の表を指す文も、Parse 時点の確定済みカタログで束縛する）。
fn parse_bound(core: &EngineCore, session: &SessionState, sql: &str) -> engine::core::ParsedSql {
    let prepared = core
        .parse_sql_prepared_with_declared_in_session(session, sql, &[])
        .unwrap_or_else(|e| panic!("parse {sql}: {e:?}"));
    core.bind_prepared(&prepared, &[])
        .unwrap_or_else(|e| panic!("bind {sql}: {e:?}"))
}

fn tx_as<'a>(
    core: &'a EngineCore,
    tenant: &str,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> Result<SqlOutcome, SqlSurfaceError> {
    core.execute_sql_in_txn(&ctx(tenant), session, txn, sql)
}

fn tx<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> Result<SqlOutcome, SqlSurfaceError> {
    tx_as(core, "alice", session, txn, sql)
}

fn tx_ok<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> SqlOutcome {
    tx(core, session, txn, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"))
}

/// Tx 内の `SELECT` の行数。
fn tx_rows<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> usize {
    match tx_ok(core, session, txn, sql) {
        SqlOutcome::Query(r) => r.rows.len(),
        other => panic!("{sql}: query expected, got {other:?}"),
    }
}

fn tx_code<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> &'static str {
    tx(core, session, txn, sql).expect_err(sql).wire_code()
}

fn begin<'a>(core: &'a EngineCore, session: &mut SessionState, txn: &mut SessionTransaction<'a>) {
    assert_eq!(tx_ok(core, session, txn, "BEGIN"), SqlOutcome::Begin);
}

fn auto_as(core: &EngineCore, tenant: &str, sql: &str) -> Result<SqlOutcome, SqlSurfaceError> {
    core.execute_sql_in_session(&ctx(tenant), &mut ddl_session(), sql)
}

fn auto_ok(core: &EngineCore, sql: &str) {
    auto_as(core, "alice", sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
}

fn auto_code(core: &EngineCore, tenant: &str, sql: &str) -> &'static str {
    auto_as(core, tenant, sql).expect_err(sql).wire_code()
}

fn int_cell(cell: Option<&Cell>) -> i64 {
    match cell {
        Some(Cell::SignedInteger(v)) => *v,
        Some(Cell::Integer(v)) => i64::try_from(*v).expect("fits"),
        other => panic!("integer cell expected, got {other:?}"),
    }
}

/// `SELECT id FROM <table>` の `id` を昇順で返す（autocommit・テナント `alice`）。
fn ids_of(core: &EngineCore, table: &str) -> Vec<i64> {
    let r = core
        .execute_sql(&ctx("alice"), &format!("SELECT id FROM {table} LIMIT 1000"))
        .unwrap_or_else(|e| panic!("select {table}: {e:?}"));
    let mut v: Vec<i64> = r
        .rows
        .iter()
        .map(|row| int_cell(row.cells.first()))
        .collect();
    v.sort_unstable();
    v
}

const CREATE_ST: &str = "CREATE TABLE s.t (id BIGINT PRIMARY KEY, body TEXT)";

/// 終わり方。
#[derive(Clone, Copy, Debug)]
enum End {
    Commit,
    Rollback,
}

/// matrix: savepoint の位置（無し・作成前・作成後）× 終わり方。
/// - 作成前の savepoint へ `ROLLBACK TO` した後は表が無く、同じ名前で作り直せる。
/// - 作成後の savepoint へ `ROLLBACK TO` した後は表が残り、COMMIT で確定する。
/// - ROLLBACK では何も残らず、`DROP SCHEMA s`（RESTRICT）が通る。
#[test]
fn create_table_in_schema_matrix_of_savepoints_and_endings() {
    for (sp, rollback_to, end) in [
        (None, false, End::Commit),
        (None, false, End::Rollback),
        (Some("before"), true, End::Commit),
        (Some("before"), true, End::Rollback),
        (Some("after"), true, End::Commit),
        (Some("after"), true, End::Rollback),
    ] {
        let label = format!("{sp:?}-{rollback_to}-{end:?}");
        let (core, _g) = new_core("sql3607-matrix");
        auto_ok(&core, "CREATE SCHEMA s");
        let mut session = ddl_session();
        let mut txn = core.new_session_transaction();
        begin(&core, &mut session, &mut txn);
        if sp == Some("before") {
            tx_ok(&core, &mut session, &mut txn, "SAVEPOINT a");
        }
        tx_ok(&core, &mut session, &mut txn, CREATE_ST);
        tx_ok(
            &core,
            &mut session,
            &mut txn,
            "INSERT INTO s.t (id, body) VALUES (1, 'x')",
        );
        if sp == Some("after") {
            tx_ok(&core, &mut session, &mut txn, "SAVEPOINT a");
        }
        if rollback_to {
            tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO a");
        }
        let table_survives = sp != Some("before");
        if table_survives {
            assert_eq!(
                tx_rows(&core, &mut session, &mut txn, "SELECT id FROM s.t"),
                1,
                "{label}"
            );
        } else {
            assert_eq!(
                tx_code(&core, &mut session, &mut txn, "SELECT id FROM s.t"),
                "42P01",
                "{label}"
            );
            // 読みの失敗で Tx は `Failed`。savepoint へ戻って、同じ名前で作り直せる。
            tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO a");
            tx_ok(&core, &mut session, &mut txn, CREATE_ST);
        }
        match end {
            End::Commit => {
                tx_ok(&core, &mut session, &mut txn, "COMMIT");
                if table_survives {
                    assert_eq!(ids_of(&core, "s.t"), vec![1], "{label}");
                } else {
                    assert_eq!(ids_of(&core, "s.t"), Vec::<i64>::new(), "{label}");
                }
                // 別のセッションから使え、`DROP SCHEMA` は空でないため `2BP01`。
                auto_ok(&core, "INSERT INTO s.t (id, body) VALUES (2, 'y')");
                assert_eq!(
                    auto_code(&core, "alice", "DROP SCHEMA s"),
                    "2BP01",
                    "{label}"
                );
            }
            End::Rollback => {
                tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
                assert_eq!(
                    auto_code(&core, "alice", "SELECT id FROM s.t"),
                    "42P01",
                    "{label}"
                );
                auto_ok(&core, "DROP SCHEMA s");
                auto_ok(&core, "CREATE SCHEMA s");
                auto_ok(&core, CREATE_ST);
            }
        }
    }
}

/// 重複（`42P07`）で Tx は `Failed` になり、前の savepoint への `ROLLBACK TO` で復帰できる。文言は内部 ID
/// （`#<id>.`）を含まない。
#[test]
fn duplicate_in_schema_fails_the_tx_and_recovers_with_rollback_to() {
    let (core, _g) = new_core("sql3607-dup");
    auto_ok(&core, "CREATE SCHEMA s");
    auto_ok(&core, CREATE_ST);
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "SAVEPOINT a");
    let e = tx(&core, &mut session, &mut txn, CREATE_ST).expect_err("duplicate");
    assert_eq!(e.wire_code(), "42P07");
    assert!(!e.to_string().contains('#'), "{e}");
    assert_eq!(txn.status(), TransactionStatus::Failed);
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO a");
    assert_ne!(txn.status(), TransactionStatus::Failed);
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
}

/// `IF NOT EXISTS` で既存の名前は no-op（DDL の印を立てない）。後続の読みが通る。
#[test]
fn if_not_exists_on_an_existing_schema_table_is_a_noop() {
    let (core, _g) = new_core("sql3607-ine");
    auto_ok(&core, "CREATE SCHEMA s");
    auto_ok(&core, CREATE_ST);
    let mut session = bound_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE TABLE IF NOT EXISTS s.t (id BIGINT PRIMARY KEY, body TEXT)",
    );
    // DDL の印が立っていなければ、拡張クエリの Execute の DDL 後の拒否に掛からない。
    let parsed = parse_bound(
        &core,
        &session,
        "INSERT INTO s.t (id, body) VALUES (9, 'x')",
    );
    core.execute_parsed_in_txn(&ctx("alice"), &mut session, &mut txn, &parsed)
        .expect("no DDL mark after a no-op IF NOT EXISTS");
    tx_ok(&core, &mut session, &mut txn, "SELECT id FROM s.t");
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
}

/// `search_path` で解決した未修飾名の作成（内部キー経路）と、同じ Tx で作った親子表（`REFERENCES s.par`）。
#[test]
fn unqualified_create_via_search_path_and_foreign_key_between_schema_tables() {
    let (core, _g) = new_core("sql3607-path");
    auto_ok(&core, "CREATE SCHEMA s");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "SET search_path TO s");
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE TABLE par (id BIGINT PRIMARY KEY)",
    );
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE TABLE chi (id BIGINT PRIMARY KEY, p BIGINT REFERENCES s.par (id))",
    );
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "INSERT INTO s.par (id) VALUES (1)",
    );
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "INSERT INTO s.chi (id, p) VALUES (1, 1)",
    );
    assert_eq!(
        tx_code(
            &core,
            &mut session,
            &mut txn,
            "INSERT INTO s.chi (id, p) VALUES (2, 99)"
        ),
        "23503"
    );
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    // 作られていない（public にも無い）。
    assert_eq!(auto_code(&core, "alice", "SELECT id FROM s.par"), "42P01");
    assert_eq!(auto_code(&core, "alice", "SELECT id FROM par"), "42P01");

    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "SET search_path TO s");
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE TABLE par (id BIGINT PRIMARY KEY)",
    );
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(ids_of(&core, "s.par"), Vec::<i64>::new());
}

/// public の表への外部キーは autocommit と同じ拒否（D7）。
#[test]
fn foreign_key_to_a_public_table_is_the_same_denial_as_autocommit() {
    let (core, _g) = new_core("sql3607-fk-public");
    auto_ok(&core, "CREATE SCHEMA s");
    auto_ok(&core, "CREATE TABLE pub (id BIGINT PRIMARY KEY)");
    let sql = "CREATE TABLE s.c (id BIGINT PRIMARY KEY, p BIGINT REFERENCES pub (id))";
    let expected = auto_code(&core, "alice", sql);
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    assert_eq!(tx_code(&core, &mut session, &mut txn, sql), expected);
}

/// P0: `search_path = s, public` で `public.t` が確定済みのとき、同じ Tx で `s.t` を作った後の未修飾名は
/// `s.t` へ解決され、`public.t` は変わらない。変更系の DDL・GRANT は `0A000`（GRANT は `42501` の形もある。
/// 同じ Tx で作った SCHEMA 配下の表への DDL は受け皿 #3533）。
// tracked: #3533
#[test]
fn later_statements_never_touch_the_public_table_of_the_same_name() {
    let (core, _g) = new_core("sql3607-resolve");
    auto_ok(&core, "CREATE SCHEMA s");
    auto_ok(
        &core,
        "CREATE TABLE public.t (id BIGINT PRIMARY KEY, body TEXT)",
    );
    auto_ok(&core, "INSERT INTO public.t (id, body) VALUES (100, 'pub')");
    for sql in [
        "CREATE INDEX t_body_i ON t (body)",
        "ALTER TABLE t ADD COLUMN extra TEXT",
        "DROP TABLE t",
        "GRANT SELECT ON t TO PUBLIC",
    ] {
        let mut txn2 = core.new_session_transaction();
        let mut session2 = ddl_session();
        begin(&core, &mut session2, &mut txn2);
        tx_ok(
            &core,
            &mut session2,
            &mut txn2,
            "SET search_path TO s, public",
        );
        tx_ok(&core, &mut session2, &mut txn2, CREATE_ST);
        // `GRANT` は対象の解決後の権限判定で `42501` になる形もある（どちらも拒否で、`public.t` へは当たらない）。
        let code = tx_code(&core, &mut session2, &mut txn2, sql);
        assert!(["0A000", "42501"].contains(&code), "{sql}: {code}");
        tx_ok(&core, &mut session2, &mut txn2, "ROLLBACK");
    }
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "SET search_path TO s, public",
    );
    tx_ok(&core, &mut session, &mut txn, CREATE_ST);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "INSERT INTO t (id, body) VALUES (1, 'a')",
    );
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "UPDATE t SET body = 'b' WHERE id = 1",
    );
    assert_eq!(
        tx_rows(&core, &mut session, &mut txn, "SELECT id FROM t"),
        1
    );
    tx_ok(&core, &mut session, &mut txn, "DELETE FROM t WHERE id = 1");
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "INSERT INTO t (id, body) VALUES (2, 'c')",
    );
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(ids_of(&core, "public.t"), vec![100]);
    assert_eq!(ids_of(&core, "s.t"), vec![2]);
    // public の表に列・索引の変化は無い。
    assert_eq!(
        auto_code(&core, "alice", "SELECT extra FROM public.t"),
        "42703"
    );
}

/// 逆の順序 `search_path = public, s` では未修飾名は `public.t` へ解決される。
#[test]
fn public_first_search_path_keeps_resolving_to_the_public_table() {
    let (core, _g) = new_core("sql3607-resolve-rev");
    auto_ok(&core, "CREATE SCHEMA s");
    auto_ok(
        &core,
        "CREATE TABLE public.t (id BIGINT PRIMARY KEY, body TEXT)",
    );
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "SET search_path TO public, s",
    );
    tx_ok(&core, &mut session, &mut txn, CREATE_ST);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "INSERT INTO t (id, body) VALUES (7, 'a')",
    );
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(ids_of(&core, "public.t"), vec![7]);
    assert_eq!(ids_of(&core, "s.t"), Vec::<i64>::new());
}

/// 同じ Tx で作った SCHEMA 配下の表が残っていれば、`DROP SCHEMA`（RESTRICT）は `2BP01` で、表が孤児にならない。
#[test]
fn drop_schema_after_creating_a_table_in_it_is_refused() {
    let (core, _g) = new_core("sql3607-drop-schema");
    auto_ok(&core, "CREATE SCHEMA s");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, CREATE_ST);
    assert_eq!(
        tx_code(&core, &mut session, &mut txn, "DROP SCHEMA s"),
        "2BP01"
    );
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    auto_ok(&core, "DROP SCHEMA s");
}

/// 拡張クエリ: SCHEMA 配下の表を作った後の Execute は、Tx 制御と `SET`/`SHOW` 以外を `0A000` にする
/// （Bind の再解決が重ね見を見ず、未修飾名が `public` の表へ解決されて別の表を変えるのを防ぐ）。
// tracked: #3533
#[test]
fn extended_execute_after_creating_a_schema_table_is_rejected() {
    let (core, _g) = new_core("sql3607-extended");
    auto_ok(&core, "CREATE SCHEMA s");
    auto_ok(
        &core,
        "CREATE TABLE public.t (id BIGINT PRIMARY KEY, body TEXT)",
    );
    let mut session = bound_session();
    let parsed_insert = parse_bound(
        &core,
        &session,
        "INSERT INTO public.t (id, body) VALUES (1, 'x')",
    );
    let parsed_grant = parse_bound(&core, &session, "GRANT SELECT ON public.t TO PUBLIC");
    let parsed_index = parse_bound(&core, &session, "CREATE INDEX t_body_i ON public.t (body)");
    let parsed_create = parse_bound(&core, &session, "CREATE TABLE s.t2 (id BIGINT PRIMARY KEY)");
    let parsed_set = parse_bound(&core, &session, "SET search_path TO public");
    for rejected in [&parsed_insert, &parsed_grant, &parsed_index, &parsed_create] {
        let mut txn = core.new_session_transaction();
        begin(&core, &mut session, &mut txn);
        // 印が立つ前の拡張クエリの CREATE TABLE は受理される。
        core.execute_parsed_in_txn(&ctx("alice"), &mut session, &mut txn, &parsed_create)
            .expect("extended create before the mark");
        let err = core
            .execute_parsed_in_txn(&ctx("alice"), &mut session, &mut txn, rejected)
            .expect_err("rejected after creating a schema table");
        assert_eq!(err.wire_code(), "0A000");
        assert_eq!(txn.status(), TransactionStatus::Failed);
        tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    }
    // Tx 制御・セッション変数は通る。
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, CREATE_ST);
    core.execute_parsed_in_txn(&ctx("alice"), &mut session, &mut txn, &parsed_set)
        .expect("SET after the mark");
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    // public.t は変わらない。
    assert_eq!(ids_of(&core, "public.t"), Vec::<i64>::new());
}

/// 配線の経路（`execute_prepared_in_txn`）: SCHEMA 配下の表を作った後に Parse・Bind した版一致の portal は、
/// ACL 非検査のセッションでも DML を `0A000` にする。Tx 制御・`SET`/`SHOW` は通る。
// tracked: #3533
#[test]
fn version_matched_portal_after_creating_a_schema_table_is_rejected() {
    let (core, _g) = new_core("sql3607-portal");
    auto_ok(&core, "CREATE SCHEMA s");
    auto_ok(
        &core,
        "CREATE TABLE public.t (id BIGINT PRIMARY KEY, body TEXT)",
    );
    let mut session = bound_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, CREATE_ST);
    for sql in [
        "INSERT INTO public.t (id, body) VALUES (1, 'x')",
        "UPDATE public.t SET body = 'y'",
        "DELETE FROM public.t",
    ] {
        let prepared = core
            .parse_sql_prepared_with_declared_in_session(&session, sql, &[])
            .unwrap_or_else(|e| panic!("parse {sql}: {e:?}"));
        let refreshed = core
            .refresh_prepared_in_txn(&session, &txn, &std::sync::Arc::new(prepared))
            .expect("refresh");
        let parsed = core
            .bind_refreshed_in_txn(&session, &txn, &refreshed, &[])
            .expect("bind");
        let err = core
            .execute_prepared_in_txn(&ctx("alice"), &mut session, &mut txn, &refreshed, &parsed)
            .expect_err("rejected on a version-matched portal");
        assert_eq!(err.wire_code(), "0A000", "{sql}");
        assert_eq!(txn.status(), TransactionStatus::Failed);
        tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
        begin(&core, &mut session, &mut txn);
        tx_ok(&core, &mut session, &mut txn, CREATE_ST);
    }
    let prepared = core
        .parse_sql_prepared_with_declared_in_session(&session, "SET search_path TO public", &[])
        .expect("parse set");
    let refreshed = core
        .refresh_prepared_in_txn(&session, &txn, &std::sync::Arc::new(prepared))
        .expect("refresh");
    let parsed = core
        .bind_refreshed_in_txn(&session, &txn, &refreshed, &[])
        .expect("bind");
    core.execute_prepared_in_txn(&ctx("alice"), &mut session, &mut txn, &refreshed, &parsed)
        .expect("SET passes");
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(ids_of(&core, "public.t"), Vec::<i64>::new());
}

/// Parse が DROP 済みの SCHEMA を指す文を Execute した場合、write txn 上の生存確認で `42P01`（autocommit と同じ写像）。
#[test]
fn parsed_create_against_a_dropped_schema_is_refused_in_the_write_txn() {
    let (core, _g) = new_core("sql3607-dropped");
    auto_ok(&core, "CREATE SCHEMA s");
    let mut session = bound_session();
    let parsed = parse_bound(&core, &session, CREATE_ST);
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    auto_ok(&core, "DROP SCHEMA s");
    let err = core
        .execute_parsed_in_txn(&ctx("alice"), &mut session, &mut txn, &parsed)
        .expect_err("schema is gone");
    assert_eq!(err.wire_code(), "42P01");
    assert!(!err.to_string().contains('#'), "{err}");
    assert_eq!(txn.status(), TransactionStatus::Failed);
}

/// テナント境界: 他テナントだけにある SCHEMA と存在しない SCHEMA で、SQLSTATE・文言・Tx の遷移が同一。
#[test]
fn other_tenants_schema_and_missing_schema_are_indistinguishable() {
    let (core, _g) = new_core("sql3607-tenant");
    auto_as(&core, "bob", "CREATE SCHEMA secret").expect("bob schema");
    let mut seen = Vec::new();
    for schema in ["secret", "nosuch"] {
        let mut session = ddl_session();
        let mut txn = core.new_session_transaction();
        tx_as(&core, "alice", &mut session, &mut txn, "BEGIN").expect("begin");
        tx_as(&core, "alice", &mut session, &mut txn, "SAVEPOINT a").expect("sp");
        let e = tx_as(
            &core,
            "alice",
            &mut session,
            &mut txn,
            &format!("CREATE TABLE {schema}.x (id BIGINT PRIMARY KEY)"),
        )
        .expect_err("denied");
        let status = txn.status();
        tx_as(&core, "alice", &mut session, &mut txn, "ROLLBACK TO a").expect("recover");
        seen.push((
            e.wire_code(),
            e.to_string().replace(schema, "<s>"),
            status,
            txn.status(),
        ));
    }
    assert_eq!(seen[0], seen[1], "{seen:?}");
}

/// 両テナントに `s` があるとき、alice の Tx で作った `s.t` は bob から見えず、bob も同じ名前で作れる。
#[test]
fn schema_table_created_in_a_tx_is_invisible_to_another_tenant() {
    let (core, _g) = new_core("sql3607-tenant-iso");
    auto_ok(&core, "CREATE SCHEMA s");
    auto_as(&core, "bob", "CREATE SCHEMA s").expect("bob schema");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, CREATE_ST);
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(auto_code(&core, "bob", "SELECT id FROM s.t"), "42P01");
    auto_as(&core, "bob", CREATE_ST).expect("bob creates the same name");
    assert_eq!(ids_of(&core, "s.t"), Vec::<i64>::new());
}

/// ROLLBACK 後に作り直した同名の表が、古い所有者・ACL の行の影響を受けない。
#[test]
fn rollback_leaves_no_residue_for_a_schema_table() {
    let (core, _g) = new_core("sql3607-residue");
    auto_ok(&core, "CREATE SCHEMA s");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, CREATE_ST);
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    auto_ok(&core, CREATE_ST);
    auto_ok(&core, "INSERT INTO s.t (id, body) VALUES (1, 'x')");
    assert_eq!(ids_of(&core, "s.t"), vec![1]);
}

/// 再オープン後も COMMIT 済みの表が使える（永続化の往復）。
#[test]
fn committed_schema_table_survives_reopen() {
    let path = unique_db_path("sql3607-reopen");
    let _g = CleanupGuard(path.clone());
    {
        let core = EngineCore::from_storage(
            Storage::open(&path).expect("open"),
            Box::new(CpuScalarProvider),
        );
        auto_ok(&core, "CREATE SCHEMA s");
        let mut session = ddl_session();
        let mut txn = core.new_session_transaction();
        begin(&core, &mut session, &mut txn);
        tx_ok(&core, &mut session, &mut txn, CREATE_ST);
        tx_ok(
            &core,
            &mut session,
            &mut txn,
            "INSERT INTO s.t (id, body) VALUES (1, 'x')",
        );
        tx_ok(&core, &mut session, &mut txn, "COMMIT");
    }
    let core = EngineCore::from_storage(
        Storage::open(&path).expect("reopen"),
        Box::new(CpuScalarProvider),
    );
    assert_eq!(ids_of(&core, "s.t"), vec![1]);
}

/// 残す拒否は writer を取る前に固定の `0A000` で返り、別のセッションの書き込みを待たせない。
/// SERIAL・IDENTITY は #3608、ENUM（配列を含む）は #3609。
// tracked: #3608, #3609
#[test]
fn unsupported_forms_stay_rejected_before_taking_the_writer() {
    let (core, _g) = new_core("sql3607-rejects");
    auto_ok(&core, "CREATE SCHEMA s");
    auto_ok(&core, "CREATE TYPE s.mood AS ENUM ('a')");
    for sql in [
        "CREATE TABLE s.a (id BIGSERIAL PRIMARY KEY)",
        "CREATE TABLE s.b (id BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY)",
        "CREATE TABLE s.c (id BIGINT PRIMARY KEY, m s.mood)",
        "CREATE TABLE s.d (id BIGINT PRIMARY KEY, m s.mood[])",
    ] {
        let mut session = ddl_session();
        let mut txn = core.new_session_transaction();
        begin(&core, &mut session, &mut txn);
        assert_eq!(
            tx_code(&core, &mut session, &mut txn, sql),
            "0A000",
            "{sql}"
        );
        assert_eq!(txn.status(), TransactionStatus::Failed);
        // writer は未取得: 別セッションの書き込みが待たされない。
        auto_ok(
            &core,
            "CREATE TABLE IF NOT EXISTS other (id BIGINT PRIMARY KEY)",
        );
        tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    }
}

/// 同じ Tx で `CREATE SCHEMA` した直後の SCHEMA 配下の表は作れない（名前解決が確定済みカタログで SCHEMA を引くため
/// 未確定の SCHEMA は `3F000`。未確定の SCHEMA ID でキーを作る経路は無い。緩めるのは #3533）。
// tracked: #3533
#[test]
fn create_table_right_after_create_schema_in_the_same_tx_is_rejected() {
    let (core, _g) = new_core("sql3607-new-schema");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "CREATE SCHEMA s2");
    assert_eq!(
        tx_code(
            &core,
            &mut session,
            &mut txn,
            "CREATE TABLE s2.t (id BIGINT PRIMARY KEY)"
        ),
        "3F000"
    );
}
