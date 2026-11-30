//! 明示トランザクションで `DROP VIEW` した後の参照の受理（SQL-80、Issue #3720。設計記録:
//! `docs/design/explicit-transaction.md` の「#3720 の実装記録」）の結合テスト。
//!
//! `EngineCore::execute_sql_in_txn` で、`DROP VIEW` の後の SELECT・DML・TRUNCATE が、DDL を積まない Tx
//! （自動コミットで `DROP VIEW` 済み）と同じ結果・SQLSTATE になること、`IF EXISTS` の no-op が印を立てないこと、
//! `RESTRICT`・`CASCADE`、COMMIT・ROLLBACK、3 テナントで越境しないことを固定する。matview を道連れにした
//! CASCADE は固定文言の `0A000` のまま。

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::allowlist::SqlSurfaceError;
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

/// 自動コミットで 1 文実行する（準備用）。
fn setup(core: &EngineCore, tenant: &str, sql: &str) {
    core.execute_sql_in_session(&ctx(tenant), &mut ddl_session(), sql)
        .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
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

fn tx_code<'a>(
    core: &'a EngineCore,
    tenant: &str,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> &'static str {
    tx(core, tenant, session, txn, sql)
        .expect_err(sql)
        .wire_code()
}

fn tx_rows<'a>(
    core: &'a EngineCore,
    tenant: &str,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> usize {
    match tx_ok(core, tenant, session, txn, sql) {
        SqlOutcome::Query(result) => result.rows.len(),
        other => panic!("expected Query, got {other:?}"),
    }
}

/// 別セッション（自動コミット）からの SELECT。`Ok(行数)`／`Err(wire_code)`。
fn read_rows(core: &EngineCore, tenant: &str, sql: &str) -> Result<usize, &'static str> {
    match core.execute_sql_in_session(&ctx(tenant), &mut SessionState::default(), sql) {
        Ok(SqlOutcome::Query(result)) => Ok(result.rows.len()),
        Ok(other) => panic!("expected Query, got {other:?}"),
        Err(e) => Err(e.wire_code()),
    }
}

fn ins(table: &str, tenant: &str, id: u64) -> String {
    format!(
        "INSERT INTO {table} (id, body) VALUES ({id}, 'x') USING OPERATION_ID 'op-{table}-{tenant}-{id}'"
    )
}

/// t・u を作り、alice・bob・carol がそれぞれ 2 行ずつ（id = 10,11 / 20,21 / 30,31）を持つ状態にする。
fn seed(core: &EngineCore) {
    for table in ["t", "u"] {
        setup(
            core,
            "alice",
            &format!("CREATE TABLE {table} (id BIGINT PRIMARY KEY, body TEXT)"),
        );
        for (tenant, base) in [("alice", 10u64), ("bob", 20), ("carol", 30)] {
            for i in 0..2 {
                setup(core, tenant, &ins(table, tenant, base + i));
            }
        }
    }
}

fn begin<'a>(
    core: &'a EngineCore,
    tenant: &str,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
) {
    assert_eq!(
        tx_ok(core, tenant, session, txn, "BEGIN"),
        SqlOutcome::Begin
    );
}

/// 1 文を新しい Tx で実行した結果を `Ok(行数または影響行数)`／`Err(wire_code)` に要約し、Tx は ROLLBACK で閉じる。
fn probe(core: &EngineCore, tenant: &str, pre: &[&str], sql: &str) -> Result<u64, &'static str> {
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(core, tenant, &mut session, &mut txn);
    for p in pre {
        tx_ok(core, tenant, &mut session, &mut txn, p);
    }
    let r = match tx(core, tenant, &mut session, &mut txn, sql) {
        Ok(SqlOutcome::Query(q)) => Ok(q.rows.len() as u64),
        Ok(SqlOutcome::Update(u)) => Ok(u.rows_affected),
        Ok(SqlOutcome::Delete(d)) => Ok(d.rows_affected),
        Ok(SqlOutcome::Returning(r)) => Ok(r.rows_affected),
        Ok(_) => Ok(0),
        Err(e) => Err(e.wire_code()),
    };
    let _ = tx(core, tenant, &mut session, &mut txn, "ROLLBACK");
    r
}

const STMTS: &[&str] = &[
    "SELECT id FROM v",
    "SELECT id FROM public.v",
    "SELECT COUNT(*) FROM v",
    "SELECT a.id FROM v a JOIN u b ON a.id = b.id",
    "SELECT id FROM u UNION SELECT id FROM v",
    "SELECT id FROM (SELECT id FROM v) s",
    "WITH c AS (SELECT id FROM v) SELECT id FROM c",
    "INSERT INTO v (id, body) VALUES (99, 'x')",
    "INSERT INTO v (id, body) SELECT id, body FROM u",
    "INSERT INTO u (id, body) SELECT id, body FROM v",
    "UPDATE v SET body = 'y' WHERE id = 10",
    "DELETE FROM v WHERE id = 10",
    "TRUNCATE v",
    "SELECT id FROM u",
    "UPDATE u SET body = 'y' WHERE id = 10",
    "DELETE FROM u WHERE id = 10",
    "TRUNCATE u",
];

fn diff_against_autocommit(view_sql: &str, label: &str) {
    // 基準: 自動コミットで DROP VIEW 済みの DB 上の、DDL なしの Tx。
    let (base, _g1) = new_core(&format!("sql3720-base-{label}"));
    seed(&base);
    setup(&base, "alice", view_sql);
    setup(&base, "alice", "DROP VIEW v");
    // 検証: 同じ fixture で、Tx 内の DROP VIEW の後。
    let (core, _g2) = new_core(&format!("sql3720-txn-{label}"));
    seed(&core);
    setup(&core, "alice", view_sql);
    for sql in STMTS {
        let expect = probe(&base, "alice", &[], sql);
        let got = probe(&core, "alice", &["DROP VIEW v"], sql);
        assert_eq!(got, expect, "{label}: {sql}");
    }
}

#[test]
fn after_drop_view_matches_autocommit_for_auto_updatable_view() {
    diff_against_autocommit("CREATE VIEW v AS SELECT id, body FROM t", "upd");
}

#[test]
fn after_drop_view_matches_autocommit_for_non_updatable_view() {
    diff_against_autocommit("CREATE VIEW v AS SELECT COUNT(*) AS id FROM t", "agg");
}

#[test]
fn dropped_view_is_undefined_table_qualified_or_not() {
    let (core, _g) = new_core("sql3720-42p01");
    seed(&core);
    setup(&core, "alice", "CREATE VIEW v AS SELECT id, body FROM t");
    for sql in ["SELECT id FROM v", "SELECT id FROM public.v", "TRUNCATE v"] {
        assert_eq!(
            probe(&core, "alice", &["DROP VIEW v"], sql),
            Err("42P01"),
            "{sql}"
        );
    }
}

#[test]
fn if_exists_noop_does_not_close_the_transaction() {
    let (core, _g) = new_core("sql3720-noop");
    seed(&core);
    setup(&core, "alice", "CREATE VIEW w AS SELECT id FROM t");
    for sql in [
        "SELECT id FROM u",
        "SELECT id FROM w",
        "UPDATE u SET body = 'z' WHERE id = 10",
    ] {
        let expect = probe(&core, "alice", &[], sql);
        let got = probe(&core, "alice", &["DROP VIEW IF EXISTS nothere"], sql);
        assert_eq!(got, expect, "{sql}");
    }
}

#[test]
fn restrict_fails_and_cascade_removes_dependents() {
    let (core, _g) = new_core("sql3720-cascade");
    seed(&core);
    setup(&core, "alice", "CREATE VIEW v AS SELECT id, body FROM t");
    setup(&core, "alice", "CREATE VIEW dep AS SELECT id FROM v");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, "alice", &mut session, &mut txn);
    assert_eq!(
        tx_code(&core, "alice", &mut session, &mut txn, "DROP VIEW v"),
        "2BP01"
    );
    assert_eq!(txn.status(), TransactionStatus::Failed);
    tx_ok(&core, "alice", &mut session, &mut txn, "ROLLBACK");
    for sql in ["SELECT id FROM dep", "SELECT id FROM v"] {
        assert_eq!(
            probe(&core, "alice", &["DROP VIEW v CASCADE"], sql),
            Err("42P01"),
            "{sql}"
        );
    }
    assert_eq!(
        probe(&core, "alice", &["DROP VIEW v CASCADE"], "SELECT id FROM u"),
        Ok(2)
    );
}

#[test]
fn drop_table_cascade_removed_view_dml_is_undefined_table() {
    let (core, _g) = new_core("sql3720-tcascade");
    seed(&core);
    setup(&core, "alice", "CREATE VIEW v AS SELECT id, body FROM t");
    for sql in [
        "INSERT INTO v (id, body) VALUES (99, 'x')",
        "UPDATE v SET body = 'y' WHERE id = 10",
        "DELETE FROM v WHERE id = 10",
        "TRUNCATE v",
    ] {
        assert_eq!(
            probe(&core, "alice", &["DROP TABLE t CASCADE"], sql),
            Err("42P01"),
            "{sql}"
        );
    }
}

#[test]
// tracked: #3693
fn cascade_removing_matview_stays_strict() {
    let (core, _g) = new_core("sql3720-matview");
    seed(&core);
    setup(&core, "alice", "CREATE VIEW v AS SELECT id, body FROM t");
    setup(
        &core,
        "alice",
        "CREATE MATERIALIZED VIEW mv AS SELECT id FROM v",
    );
    assert_eq!(
        probe(&core, "alice", &["DROP VIEW v CASCADE"], "SELECT id FROM u"),
        Err("0A000")
    );
}

#[test]
fn commit_and_rollback_restore_expected_state() {
    let (core, _g) = new_core("sql3720-commit");
    seed(&core);
    setup(&core, "alice", "CREATE VIEW v AS SELECT id, body FROM t");
    // ROLLBACK 後は元のビューが Tx 内外・別セッション・他テナントで見える（キャッシュ汚染なし）。
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, "alice", &mut session, &mut txn);
    tx_ok(&core, "alice", &mut session, &mut txn, "DROP VIEW v");
    assert_eq!(
        tx_code(&core, "alice", &mut session, &mut txn, "SELECT id FROM v"),
        "42P01"
    );
    tx_ok(&core, "alice", &mut session, &mut txn, "ROLLBACK");
    for tenant in ["alice", "bob", "carol"] {
        assert_eq!(
            read_rows(&core, tenant, "SELECT id FROM v"),
            Ok(2),
            "{tenant}"
        );
    }
    assert_eq!(probe(&core, "alice", &[], "SELECT id FROM v"), Ok(2));
    // COMMIT 後は全テナントで 42P01。
    let mut txn = core.new_session_transaction();
    begin(&core, "alice", &mut session, &mut txn);
    tx_ok(&core, "alice", &mut session, &mut txn, "DROP VIEW v");
    assert_eq!(
        tx_rows(&core, "alice", &mut session, &mut txn, "SELECT id FROM u"),
        2
    );
    tx_ok(&core, "alice", &mut session, &mut txn, "COMMIT");
    for tenant in ["alice", "bob", "carol"] {
        assert_eq!(
            read_rows(&core, tenant, "SELECT id FROM v"),
            Err("42P01"),
            "{tenant}"
        );
    }
}

#[test]
fn rollback_to_savepoint_before_and_after_drop_view() {
    let (core, _g) = new_core("sql3720-savepoint");
    seed(&core);
    setup(&core, "alice", "CREATE VIEW v AS SELECT id, body FROM t");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, "alice", &mut session, &mut txn);
    tx_ok(&core, "alice", &mut session, &mut txn, "SAVEPOINT s");
    tx_ok(&core, "alice", &mut session, &mut txn, "DROP VIEW v");
    assert_eq!(
        tx_code(&core, "alice", &mut session, &mut txn, "SELECT id FROM v"),
        "42P01"
    );
    tx_ok(&core, "alice", &mut session, &mut txn, "ROLLBACK TO s");
    assert_eq!(
        tx_rows(&core, "alice", &mut session, &mut txn, "SELECT id FROM v"),
        2
    );
    tx_ok(&core, "alice", &mut session, &mut txn, "DROP VIEW v");
    tx_ok(&core, "alice", &mut session, &mut txn, "SAVEPOINT s2");
    assert_eq!(
        tx_rows(&core, "alice", &mut session, &mut txn, "SELECT id FROM u"),
        2
    );
    tx_ok(&core, "alice", &mut session, &mut txn, "ROLLBACK TO s2");
    assert_eq!(
        tx_code(&core, "alice", &mut session, &mut txn, "SELECT id FROM v"),
        "42P01"
    );
    tx_ok(&core, "alice", &mut session, &mut txn, "ROLLBACK");
}

#[test]
fn three_tenants_see_identical_responses() {
    let (core, _g) = new_core("sql3720-tenants");
    seed(&core);
    setup(&core, "alice", "CREATE VIEW v AS SELECT id, body FROM t");
    for sql in STMTS {
        let a = probe(&core, "alice", &["DROP VIEW v"], sql);
        for tenant in ["bob", "carol"] {
            // 他テナントも同じ DDL 権限で同じ文を流す。応答の形（成功・SQLSTATE）はテナントで変わらない。
            let r = probe(&core, tenant, &["DROP VIEW IF EXISTS v"], sql);
            assert_eq!(r.is_ok(), a.is_ok(), "{tenant}: {sql}");
            if let (Err(x), Err(y)) = (&a, &r) {
                assert_eq!(x, y, "{tenant}: {sql}");
            }
        }
    }
}
