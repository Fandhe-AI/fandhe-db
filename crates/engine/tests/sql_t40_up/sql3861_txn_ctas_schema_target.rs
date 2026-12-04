//! 明示・暗黙トランザクション内の `CREATE TABLE ... AS` で作成先が SCHEMA 配下の形（SQL-52・SQL-80 のポインタ、
//! Issue #3861。設計記録: `docs/design/explicit-transaction.md`「#3861 の実装記録」）の結合テスト。
//!
//! 作成先の SCHEMA の生存・USAGE・CREATE は共有 write txn 上で判定し直す（`CREATE TABLE` の腕と同じ順・同じ SQLSTATE）。
//! COMMIT で表が当該 SCHEMA に残り、ROLLBACK・`ROLLBACK TO`・失敗では残らない。alice・bob・carol の 3 テナントで、
//! 越境（行・同名の SCHEMA の関係・COMMIT 前の表・SCHEMA の存否）が結果・件数・エラーに現れないことを固定する。

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::recovery::required_op_id::LedgerMode;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::exec::Cell;
use engine::sql::mode::SessionState;
use engine::sql::transaction::{SessionTransaction, TransactionStatus};
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::temp_db;
use temp_db::{unique_db_path, CleanupGuard};

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn ddl_session() -> SessionState {
    let mut s = SessionState::default();
    s.allow_ddl();
    s
}

fn bound_session() -> SessionState {
    let mut s = ddl_session();
    assert!(s.bind_resolution_tenant("alice"));
    s
}

/// alice と bob は同名の SCHEMA `s` と `s.src` を別内容で持つ。carol は `s` を持たない。
fn world(label: &str, mode: Option<LedgerMode>) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(label);
    let storage = Storage::open(&path).expect("open storage");
    let mut core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider))
        .with_write_lock_wait(std::time::Duration::from_millis(150));
    if let Some(m) = mode {
        core = core.with_ledger_mode(m);
    }
    auto_ok(
        &core,
        "alice",
        "CREATE TABLE src (id BIGINT PRIMARY KEY, a INTEGER, t TEXT)",
    );
    for (tenant, rows) in [
        ("alice", "(1, 10, 'a1'), (2, 20, 'a2')"),
        ("bob", "(3, 30, 'b1')"),
        ("carol", "(4, 40, 'c1'), (5, 50, 'c2'), (6, 60, 'c3')"),
    ] {
        auto_ok(
            &core,
            tenant,
            &format!("INSERT INTO src (id, a, t) VALUES {rows} USING OPERATION_ID 'seed-{tenant}'"),
        );
    }
    for (tenant, row) in [
        ("alice", "(101, 1, 'sa')"),
        ("bob", "(201, 2, 'sb'), (202, 3, 'sb2')"),
    ] {
        auto_ok(&core, tenant, "CREATE SCHEMA s");
        auto_ok(
            &core,
            tenant,
            "CREATE TABLE s.src (id BIGINT PRIMARY KEY, a INTEGER, t TEXT)",
        );
        auto_ok(
            &core,
            tenant,
            &format!(
                "INSERT INTO s.src (id, a, t) VALUES {row} USING OPERATION_ID 'seed-s-{tenant}'"
            ),
        );
    }
    (core, CleanupGuard(path))
}

fn auto(core: &EngineCore, tenant: &str, sql: &str) -> Result<SqlOutcome, SqlSurfaceError> {
    core.execute_sql_in_session(&ctx(tenant), &mut ddl_session(), sql)
}

fn auto_ok(core: &EngineCore, tenant: &str, sql: &str) {
    auto(core, tenant, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
}

fn code<T: std::fmt::Debug>(r: Result<T, SqlSurfaceError>) -> String {
    match r {
        Ok(v) => panic!("expected error, got {v:?}"),
        Err(e) => e.wire_code().to_string(),
    }
}

fn tx<'a>(
    core: &'a EngineCore,
    tenant: &str,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> Result<SqlOutcome, SqlSurfaceError> {
    core.execute_sql_in_txn(&ctx(tenant), session, txn, sql)
}

fn tx_ok<'a>(
    core: &'a EngineCore,
    tenant: &str,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> SqlOutcome {
    tx(core, tenant, session, txn, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"))
}

fn ctas_rows(outcome: &SqlOutcome) -> Option<u64> {
    match outcome {
        SqlOutcome::CreateTableAs(o) => o.rows(),
        other => panic!("expected CreateTableAs, got {other:?}"),
    }
}

/// 行の `id` 列を昇順で返す。失敗は SQLSTATE。
fn ids(core: &EngineCore, tenant: &str, table: &str) -> Result<Vec<i64>, String> {
    match auto(core, tenant, &format!("SELECT id FROM {table} ORDER BY id")) {
        Ok(SqlOutcome::Query(r)) => Ok(r
            .rows
            .iter()
            .map(|row| match row.cells[0] {
                Cell::SignedInteger(v) => v,
                ref o => panic!("unexpected {o:?}"),
            })
            .collect()),
        Ok(other) => panic!("unexpected {other:?}"),
        Err(e) => Err(e.wire_code().to_string()),
    }
}

/// 拡張クエリ相当（Parse・Bind した文）を共有 write txn の Tx で実行する。
fn execute_extended<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> Result<SqlOutcome, SqlSurfaceError> {
    let prepared = core
        .parse_sql_prepared_with_declared_in_session(session, sql, &[])
        .unwrap_or_else(|e| panic!("parse {sql}: {e:?}"));
    let parsed = core
        .bind_prepared(&prepared, &[])
        .unwrap_or_else(|e| panic!("bind {sql}: {e:?}"));
    core.execute_parsed_in_txn(&ctx("alice"), session, txn, &parsed)
}

const MISSING: &str = "42P01";

/// COMMIT で `s.dst` が残り（内容は autocommit のオラクルと一致）、ROLLBACK・`ROLLBACK TO` では残らない。
#[test]
fn commit_keeps_and_rollback_discards_the_schema_table() {
    let (core, _g) = world("sql3861-matrix", None);
    for (src, want) in [("s.src", vec![101]), ("src", vec![1, 2])] {
        let sql = format!("CREATE TABLE s.dst AS SELECT id FROM {src}");
        // オラクル: autocommit
        auto_ok(&core, "alice", &sql);
        let oracle = ids(&core, "alice", "s.dst").expect("oracle");
        assert_eq!(oracle, want);
        auto_ok(&core, "alice", "DROP TABLE s.dst");

        let mut s = ddl_session();
        let mut t = core.new_session_transaction();
        tx_ok(&core, "alice", &mut s, &mut t, "BEGIN");
        let out = tx_ok(&core, "alice", &mut s, &mut t, &sql);
        assert_eq!(ctas_rows(&out), Some(want.len() as u64));
        tx_ok(&core, "alice", &mut s, &mut t, "COMMIT");
        assert_eq!(ids(&core, "alice", "s.dst"), Ok(oracle));
        auto_ok(&core, "alice", "DROP TABLE s.dst");

        for end in ["ROLLBACK", "ROLLBACK TO sp"] {
            let mut s = ddl_session();
            let mut t = core.new_session_transaction();
            tx_ok(&core, "alice", &mut s, &mut t, "BEGIN");
            tx_ok(&core, "alice", &mut s, &mut t, "SAVEPOINT sp");
            tx_ok(&core, "alice", &mut s, &mut t, &sql);
            tx_ok(&core, "alice", &mut s, &mut t, end);
            if end != "ROLLBACK" {
                tx_ok(&core, "alice", &mut s, &mut t, "ROLLBACK");
            }
            assert_eq!(
                ids(&core, "alice", "s.dst"),
                Err(MISSING.to_string()),
                "{end}"
            );
        }
    }
}

/// 失敗した CTAS（内側の `42P01`）は何も残さない。
#[test]
fn failed_inner_query_leaves_nothing() {
    let (core, _g) = world("sql3861-fail", None);
    let mut s = ddl_session();
    let mut t = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut t, "BEGIN");
    let r = tx(
        &core,
        "alice",
        &mut s,
        &mut t,
        "CREATE TABLE s.dst AS SELECT id FROM s.nosuch",
    );
    assert_eq!(code(r), MISSING);
    assert_eq!(t.status(), TransactionStatus::Failed);
    tx_ok(&core, "alice", &mut s, &mut t, "ROLLBACK");
    assert_eq!(ids(&core, "alice", "s.dst"), Err(MISSING.to_string()));
}

/// `search_path` で解決した未修飾名は `s` に作られ、`public` には作られない。
#[test]
fn search_path_resolves_the_unqualified_target() {
    let (core, _g) = world("sql3861-search-path", None);
    let mut s = ddl_session();
    let mut t = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut t, "BEGIN");
    tx_ok(&core, "alice", &mut s, &mut t, "SET search_path TO s");
    tx_ok(
        &core,
        "alice",
        &mut s,
        &mut t,
        "CREATE TABLE dst AS SELECT id FROM src",
    );
    tx_ok(&core, "alice", &mut s, &mut t, "COMMIT");
    assert_eq!(ids(&core, "alice", "s.dst"), Ok(vec![101]));
    assert_eq!(ids(&core, "alice", "dst"), Err(MISSING.to_string()));
}

/// Parse・Bind の後に別セッションが SCHEMA を DROP した場合、write txn 上の再判定で `42P01`
/// （台帳必須モードでも `23502` にならない。再判定が台帳・内側の検証より前であることの固定）。
#[test]
fn dropped_schema_is_refused_in_the_write_txn_before_the_ledger_check() {
    for mode in [None, Some(LedgerMode::Ledgered)] {
        let (core, _g) = world("sql3861-dropped", mode);
        let mut session = bound_session();
        let prepared = core
            .parse_sql_prepared_with_declared_in_session(
                &session,
                "CREATE TABLE s.dst AS SELECT id FROM src",
                &[],
            )
            .expect("parse");
        let parsed = core.bind_prepared(&prepared, &[]).expect("bind");
        let mut txn = core.new_session_transaction();
        tx_ok(&core, "alice", &mut session, &mut txn, "BEGIN");
        auto_ok(&core, "alice", "DROP SCHEMA s CASCADE");
        let err = core
            .execute_parsed_in_txn(&ctx("alice"), &mut session, &mut txn, &parsed)
            .expect_err("schema is gone");
        assert_eq!(err.wire_code(), MISSING, "{mode:?}");
        assert!(!err.to_string().contains('#'), "{err}");
        assert_eq!(txn.status(), TransactionStatus::Failed);
    }
}

/// 判定順: 権限なしは SCHEMA の有無によらず `42501`。DDL 権限ありの既存名は `42P07`・元表なしは `42P01`。
#[test]
fn decision_order_matches_create_table() {
    let (core, _g) = world("sql3861-order", None);
    {
        let mut s = SessionState::default();
        let mut t = core.new_session_transaction();
        tx_ok(&core, "alice", &mut s, &mut t, "BEGIN");
        let r = tx(
            &core,
            "alice",
            &mut s,
            &mut t,
            "CREATE TABLE s.dst AS SELECT id FROM src",
        );
        assert_eq!(code(r), "42501");
        tx_ok(&core, "alice", &mut s, &mut t, "ROLLBACK");
    }
    let mut s = ddl_session();
    let mut t = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut t, "BEGIN");
    tx_ok(&core, "alice", &mut s, &mut t, "SAVEPOINT sp");
    let e = tx(
        &core,
        "alice",
        &mut s,
        &mut t,
        "CREATE TABLE s.src AS SELECT id FROM src",
    )
    .unwrap_err();
    assert_eq!(e.wire_code(), "42P07");
    assert!(!e.to_string().contains('#'), "{e}");
    tx_ok(&core, "alice", &mut s, &mut t, "ROLLBACK TO sp");
    let r = tx(
        &core,
        "alice",
        &mut s,
        &mut t,
        "CREATE TABLE s.dst AS SELECT id FROM s.nosuch",
    );
    assert_eq!(code(r), MISSING);
}

/// 同じ Tx で SCHEMA 配下に作った表を読む CTAS が通り、ROLLBACK では両方残らない。
#[test]
fn ctas_over_a_schema_table_created_in_the_same_txn() {
    let (core, _g) = world("sql3861-same-txn", None);
    for end in ["COMMIT", "ROLLBACK"] {
        let mut s = ddl_session();
        let mut t = core.new_session_transaction();
        tx_ok(&core, "alice", &mut s, &mut t, "BEGIN");
        tx_ok(
            &core,
            "alice",
            &mut s,
            &mut t,
            "CREATE TABLE s.src2 (id BIGINT PRIMARY KEY)",
        );
        tx_ok(
            &core,
            "alice",
            &mut s,
            &mut t,
            "INSERT INTO s.src2 (id) VALUES (7), (8)",
        );
        let out = tx_ok(
            &core,
            "alice",
            &mut s,
            &mut t,
            "CREATE TABLE s.dst AS SELECT id FROM s.src2",
        );
        assert_eq!(ctas_rows(&out), Some(2));
        tx_ok(&core, "alice", &mut s, &mut t, end);
        if end == "COMMIT" {
            assert_eq!(ids(&core, "alice", "s.dst"), Ok(vec![7, 8]));
            assert_eq!(ids(&core, "alice", "s.src2"), Ok(vec![7, 8]));
            auto_ok(&core, "alice", "DROP TABLE s.dst");
            auto_ok(&core, "alice", "DROP TABLE s.src2");
        } else {
            assert_eq!(ids(&core, "alice", "s.dst"), Err(MISSING.to_string()));
            assert_eq!(ids(&core, "alice", "s.src2"), Err(MISSING.to_string()));
        }
    }
}

/// 既存の `s.dst` への `IF NOT EXISTS` は no-op で、SCHEMA 配下の関係を作った印を立てない（後続の拡張 Execute が通る）。
/// `WITH NO DATA` は 0 行の表になる。
#[test]
fn if_not_exists_and_no_data_in_a_schema() {
    let (core, _g) = world("sql3861-forms", None);
    auto_ok(&core, "alice", "CREATE TABLE s.dst AS SELECT id FROM s.src");
    let mut session = bound_session();
    let mut t = core.new_session_transaction();
    tx_ok(&core, "alice", &mut session, &mut t, "BEGIN");
    let out = tx_ok(
        &core,
        "alice",
        &mut session,
        &mut t,
        "CREATE TABLE IF NOT EXISTS s.dst AS SELECT id FROM src",
    );
    assert!(matches!(out, SqlOutcome::CreateTableAs(_)));
    execute_extended(&core, &mut session, &mut t, "SELECT id FROM s.dst")
        .expect("a no-op leaves the extended path open");
    let out = tx_ok(
        &core,
        "alice",
        &mut session,
        &mut t,
        "CREATE TABLE s.empty AS SELECT id FROM src WITH NO DATA",
    );
    assert_ne!(ctas_rows(&out), Some(1));
    tx_ok(&core, "alice", &mut session, &mut t, "COMMIT");
    assert_eq!(ids(&core, "alice", "s.empty"), Ok(vec![]));
}

/// 3 テナントの越境: 行・COMMIT 前後の表・存在しない SCHEMA と他テナントだけの SCHEMA の区別が現れない。
#[test]
fn three_tenants_do_not_cross() {
    let (core, _g) = world("sql3861-tenants", None);
    let mut sa = ddl_session();
    let mut ta = core.new_session_transaction();
    tx_ok(&core, "alice", &mut sa, &mut ta, "BEGIN");
    tx_ok(
        &core,
        "alice",
        &mut sa,
        &mut ta,
        "CREATE TABLE s.dst AS SELECT id FROM s.src",
    );
    // COMMIT 前: bob から見えない。
    assert_eq!(ids(&core, "bob", "s.dst"), Err(MISSING.to_string()));
    tx_ok(&core, "alice", &mut sa, &mut ta, "COMMIT");
    assert_eq!(ids(&core, "alice", "s.dst"), Ok(vec![101]));
    assert_eq!(ids(&core, "bob", "s.dst"), Err(MISSING.to_string()));
    // bob は同名を別内容で作れる。
    let mut sb = ddl_session();
    let mut tb = core.new_session_transaction();
    tx_ok(&core, "bob", &mut sb, &mut tb, "BEGIN");
    let out = tx_ok(
        &core,
        "bob",
        &mut sb,
        &mut tb,
        "CREATE TABLE s.dst AS SELECT id FROM s.src",
    );
    assert_eq!(ctas_rows(&out), Some(2));
    tx_ok(&core, "bob", &mut sb, &mut tb, "COMMIT");
    assert_eq!(ids(&core, "bob", "s.dst"), Ok(vec![201, 202]));
    assert_eq!(ids(&core, "alice", "s.dst"), Ok(vec![101]));
    // carol（`s` なし）と、どのテナントにも無い SCHEMA は区別できない。
    auto_ok(&core, "bob", "CREATE SCHEMA sx");
    let mut seen = Vec::new();
    for schema in ["sx", "nosuch"] {
        let mut s = ddl_session();
        let mut t = core.new_session_transaction();
        tx_ok(&core, "carol", &mut s, &mut t, "BEGIN");
        tx_ok(&core, "carol", &mut s, &mut t, "SAVEPOINT a");
        let e = tx(
            &core,
            "carol",
            &mut s,
            &mut t,
            &format!("CREATE TABLE {schema}.dst AS SELECT id FROM src"),
        )
        .unwrap_err();
        let status = t.status();
        tx_ok(&core, "carol", &mut s, &mut t, "ROLLBACK TO a");
        seen.push((e.wire_code(), e.to_string().replace(schema, "<s>"), status));
    }
    assert_eq!(seen[0], seen[1], "{seen:?}");
}

/// SCHEMA 配下に作った後の拡張 Execute は固定文言の `0A000`（public の同名の表へ再解決される fail-open を防ぐ印）。
#[test]
// tracked: #3700
fn extended_execute_after_creating_in_a_schema_is_rejected() {
    let (core, _g) = world("sql3861-ext", None);
    let mut session = bound_session();
    let mut t = core.new_session_transaction();
    tx_ok(&core, "alice", &mut session, &mut t, "BEGIN");
    tx_ok(
        &core,
        "alice",
        &mut session,
        &mut t,
        "CREATE TABLE s.dst AS SELECT id FROM s.src",
    );
    let e = execute_extended(&core, &mut session, &mut t, "SELECT id FROM src").unwrap_err();
    assert_eq!(e.wire_code(), "0A000");
    assert!(
        e.to_string()
            .contains("after creating a relation inside a schema"),
        "{e}"
    );
}

/// 同じ Tx の `CREATE SCHEMA` の直後は、`CREATE TABLE` は受理し（Issue #3749）、CTAS は固定文言の `0A000` で拒否する
/// （受け皿は #3700）。
#[test]
// tracked: #3700
fn right_after_create_schema_ctas_is_rejected_and_create_table_is_accepted() {
    let (core, _g) = world("sql3861-after-schema", None);
    let mut out = Vec::new();
    for sql in [
        "CREATE TABLE s2.t (id BIGINT PRIMARY KEY)",
        "CREATE TABLE s2.t AS SELECT id FROM src",
    ] {
        let mut s = ddl_session();
        let mut t = core.new_session_transaction();
        tx_ok(&core, "alice", &mut s, &mut t, "BEGIN");
        tx_ok(&core, "alice", &mut s, &mut t, "CREATE SCHEMA s2");
        let r = tx(&core, "alice", &mut s, &mut t, sql);
        out.push((r.err().map(|e| e.wire_code()), t.status()));
        let _ = tx(&core, "alice", &mut s, &mut t, "ROLLBACK");
    }
    assert_eq!(out[0], (None, TransactionStatus::InTransaction), "{out:?}");
    assert_eq!(
        out[1],
        (Some("0A000"), TransactionStatus::Failed),
        "{out:?}"
    );
}
