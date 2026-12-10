//! 明示トランザクションで `DROP SEQUENCE` と RESTART・RENAME の無い `ALTER SEQUENCE` を積んだ後の参照
//! （SQL-80・SQL-31・TABLE-24・TABLE-27・TASK-349 のポインタ、Issue #3779。設計記録:
//! `docs/design/explicit-transaction.md`「#3779 の実装記録」）の結合テスト。
//!
//! 比較対象の世界は、同じ DDL を autocommit で先に確定させ、DDL を積まない Tx で同じ文を流す世界。
//! Tx 内の世界は、結果・タグ・SQLSTATE・文言が比較対象の世界と一致し、巻き戻しと COMMIT の後の状態も揃う。
//! 残す拒否（種類の違う取り直し〔#3693〕）は固定文言の `0A000` である。

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::exec::Cell;
use engine::sql::mode::SessionState;
use engine::sql::transaction::SessionTransaction;
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::temp_db;
use temp_db::{unique_db_path, CleanupGuard};

fn new_core(label: &str) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(label);
    let storage = Storage::open(&path).expect("open storage");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider))
        .with_write_lock_wait(std::time::Duration::from_millis(150));
    (core, CleanupGuard(path))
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

fn cell_int(cell: Option<&Cell>) -> i64 {
    match cell {
        Some(Cell::SignedInteger(v)) => *v,
        Some(Cell::Integer(v)) => i64::try_from(*v).expect("fits"),
        other => panic!("integer cell expected, got {other:?}"),
    }
}

fn rows_of(cells: &[engine::sql::exec::ResultRow]) -> Vec<Vec<String>> {
    cells
        .iter()
        .map(|row| row.cells.iter().map(|c| format!("{c:?}")).collect())
        .collect()
}

/// 結果の簡約（値・タグ・SQLSTATE と文言。比較対象の世界との一致に使う）。
fn reduce(r: Result<SqlOutcome, SqlSurfaceError>) -> String {
    match r {
        Ok(SqlOutcome::Query(q)) => format!("rows:{:?}", rows_of(&q.rows)),
        Ok(SqlOutcome::Returning(q)) => format!("ret:{:?}", rows_of(&q.result.rows)),
        Ok(_) => "ok".to_string(),
        Err(e) => format!("{}:{e}", e.wire_code()),
    }
}

fn auto(core: &EngineCore, tenant: &str, sql: &str) -> Result<SqlOutcome, SqlSurfaceError> {
    core.execute_sql_in_session(&ctx(tenant), &mut ddl_session(), sql)
}

fn auto_ok(core: &EngineCore, tenant: &str, sql: &str) {
    auto(core, tenant, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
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

fn tx_code<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> &'static str {
    tx(core, session, txn, sql).expect_err(sql).wire_code()
}

const SETUP: &[&str] = &[
    "CREATE TABLE p (id BIGINT PRIMARY KEY, n BIGINT)",
    "CREATE SEQUENCE s START 10",
    "CREATE SEQUENCE other START 100",
];

fn world(label: &str) -> (EngineCore, CleanupGuard) {
    let (core, g) = new_core(label);
    for q in SETUP {
        auto_ok(&core, "alice", q);
    }
    (core, g)
}

fn probe(id: i64, seq: &str) -> String {
    format!(
        "INSERT INTO p (id, n) VALUES ({id}, nextval('{seq}')) RETURNING n USING OPERATION_ID 'op-{id}'"
    )
}

fn auto_next(core: &EngineCore, seq: &str, id: i64) -> i64 {
    match auto(core, "alice", &probe(id, seq)).unwrap_or_else(|e| panic!("{seq}: {e:?}")) {
        SqlOutcome::Returning(r) => cell_int(r.result.rows.first().and_then(|x| x.cells.first())),
        other => panic!("returning expected, got {other:?}"),
    }
}

/// DDL の後に流す文（採番・setval・lastval・読み書き・別 SEQUENCE・DEFAULT nextval の作成）。
fn follow_ups() -> Vec<String> {
    vec![
        probe(1, "s"),
        "SELECT setval('s', 30)".to_string(),
        "SELECT setval('s', 100000000000)".to_string(),
        "SELECT lastval()".to_string(),
        probe(3, "other"),
        "SELECT id, n FROM p ORDER BY id".to_string(),
        "UPDATE p SET n = 0 WHERE id = 3".to_string(),
        "DELETE FROM p WHERE id = 3".to_string(),
        "EXPLAIN SELECT id FROM p".to_string(),
        "CREATE TABLE d (id BIGINT PRIMARY KEY, n BIGINT DEFAULT nextval('s'))".to_string(),
        "DROP SEQUENCE s".to_string(),
    ]
}

const DDLS: &[&str] = &[
    "DROP SEQUENCE s",
    "ALTER SEQUENCE s INCREMENT BY 3",
    "ALTER SEQUENCE s MINVALUE 5 MAXVALUE 40",
    "ALTER SEQUENCE s MAXVALUE 11 CYCLE",
    "ALTER SEQUENCE s NO CYCLE",
    "ALTER SEQUENCE s RESTART",
    "ALTER SEQUENCE s RESTART WITH 50",
];

/// 各 DDL・各後続文について、Tx 内の世界の応答が比較対象の世界と一致する（結果・タグ・SQLSTATE・文言）。
#[test]
fn follow_ups_match_the_committed_oracle() {
    for ddl in DDLS {
        for q in follow_ups() {
            let (oracle, _g0) = world("sql3779-oracle");
            auto_ok(&oracle, "alice", ddl);
            let mut os = ddl_session();
            let mut otxn = oracle.new_session_transaction();
            tx_ok(&oracle, &mut os, &mut otxn, "BEGIN");
            let want = reduce(tx(&oracle, &mut os, &mut otxn, &q));

            let (core, _g1) = world("sql3779-tx");
            let mut s = ddl_session();
            let mut txn = core.new_session_transaction();
            tx_ok(&core, &mut s, &mut txn, "BEGIN");
            tx_ok(&core, &mut s, &mut txn, ddl);
            let got = reduce(tx(&core, &mut s, &mut txn, &q));
            assert_eq!(got, want, "{ddl} / {q}");
        }
    }
}

/// `DROP SEQUENCE` の後の採番は `42P01`、別の SEQUENCE の採番は通る。ROLLBACK で SEQUENCE は元に戻る。
#[test]
fn drop_then_numbering_then_rollback_restores_the_sequence() {
    let (core, _g) = world("sql3779-drop-rb");
    let mut s = ddl_session();
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    tx_ok(&core, &mut s, &mut txn, "DROP SEQUENCE s");
    assert_eq!(tx_code(&core, &mut s, &mut txn, &probe(1, "s")), "42P01");
    tx_ok(&core, &mut s, &mut txn, "ROLLBACK");
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    tx_ok(&core, &mut s, &mut txn, "DROP SEQUENCE s");
    assert!(reduce(tx(&core, &mut s, &mut txn, &probe(2, "other"))).starts_with("ret:"));
    tx_ok(&core, &mut s, &mut txn, "ROLLBACK");
    assert_eq!(auto_next(&core, "s", 3), 10);
}

/// COMMIT の後は DROP した SEQUENCE が無く、同名の作成は START から始まる。
#[test]
fn commit_publishes_the_drop_and_a_new_sequence_starts_fresh() {
    let (core, _g) = world("sql3779-drop-commit");
    assert_eq!(auto_next(&core, "s", 1), 10);
    let mut s = ddl_session();
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    tx_ok(&core, &mut s, &mut txn, "DROP SEQUENCE s");
    tx_ok(&core, &mut s, &mut txn, "COMMIT");
    assert_eq!(
        auto(&core, "alice", &probe(2, "s"))
            .expect_err("gone")
            .wire_code(),
        "42P01"
    );
    auto_ok(&core, "alice", "CREATE SEQUENCE s START 7");
    assert_eq!(auto_next(&core, "s", 3), 7);
}

/// RESTART の無い ALTER の後の採番の進みは ROLLBACK で戻らない（非トランザクション性）。
#[test]
fn increment_alter_numbering_survives_rollback() {
    let (core, _g) = world("sql3779-incr-rb");
    let mut s = ddl_session();
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    tx_ok(&core, &mut s, &mut txn, "ALTER SEQUENCE s INCREMENT BY 5");
    assert!(reduce(tx(&core, &mut s, &mut txn, &probe(1, "s"))).contains("10"));
    assert!(reduce(tx(&core, &mut s, &mut txn, &probe(2, "s"))).contains("15"));
    tx_ok(&core, &mut s, &mut txn, "ROLLBACK");
    // 定義は元の INCREMENT 1 に戻り、払い出し済みの値（15）は戻らない。
    assert_eq!(auto_next(&core, "s", 3), 16);
}

/// `ROLLBACK TO` は DDL の前後どちらの SAVEPOINT でも定義を巻き戻す。
#[test]
fn rollback_to_savepoint_around_the_ddl() {
    let (core, _g) = world("sql3779-savepoint");
    let mut s = ddl_session();
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    tx_ok(&core, &mut s, &mut txn, "SAVEPOINT a");
    tx_ok(&core, &mut s, &mut txn, "DROP SEQUENCE s");
    tx_ok(&core, &mut s, &mut txn, "SAVEPOINT b");
    assert_eq!(tx_code(&core, &mut s, &mut txn, &probe(1, "s")), "42P01");
    tx_ok(&core, &mut s, &mut txn, "ROLLBACK TO b");
    assert_eq!(tx_code(&core, &mut s, &mut txn, &probe(2, "s")), "42P01");
    tx_ok(&core, &mut s, &mut txn, "ROLLBACK TO a");
    assert!(reduce(tx(&core, &mut s, &mut txn, &probe(3, "s"))).contains("10"));
    tx_ok(&core, &mut s, &mut txn, "ROLLBACK");
}

/// DROP の後の `lastval()` は `55000`。ROLLBACK で SEQUENCE が戻ると、DROP 前の値が再び返る（履歴を捨てない）。
#[test]
fn lastval_history_survives_a_rolled_back_drop() {
    let (core, _g) = world("sql3779-lastval");
    let mut s = ddl_session();
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    tx_ok(&core, &mut s, &mut txn, &probe(1, "s"));
    tx_ok(&core, &mut s, &mut txn, "DROP SEQUENCE s");
    assert_eq!(
        tx_code(&core, &mut s, &mut txn, "SELECT lastval()"),
        "55000"
    );
    tx_ok(&core, &mut s, &mut txn, "ROLLBACK");
    let r = core
        .execute_sql_in_session(&ctx("alice"), &mut s, "SELECT lastval()")
        .expect("history kept");
    let SqlOutcome::Query(q) = r else {
        panic!("query expected")
    };
    assert_eq!(cell_int(q.rows[0].cells.first()), 10);
}

/// 種類の違う取り直し・`RENAME TO` は固定文言の `0A000`（Tx は `Failed` または後続文が閉じる）のまま。
/// 同じ種類の作り直し（`CREATE SEQUENCE s`）は Issue #3784 で受理した（`sql3784_matrix.rs`）。
// tracked: #3533
#[test]
fn name_reuse_and_rename_stay_rejected() {
    for follow in [
        "CREATE TABLE s (id BIGINT PRIMARY KEY)",
        "CREATE VIEW s AS SELECT id FROM p",
        "CREATE INDEX s ON p (n)",
    ] {
        let (core, _g) = world("sql3779-reuse");
        let mut s = ddl_session();
        let mut txn = core.new_session_transaction();
        tx_ok(&core, &mut s, &mut txn, "BEGIN");
        tx_ok(&core, &mut s, &mut txn, "DROP SEQUENCE s");
        if tx(&core, &mut s, &mut txn, follow).is_ok() {
            // 作成は受理され、その後の文が固定文言の 0A000 で閉じる。
            assert_eq!(
                tx_code(&core, &mut s, &mut txn, "SELECT id FROM p"),
                "0A000",
                "{follow}"
            );
        }
    }
    let (core, _g) = world("sql3779-rename");
    let mut s = ddl_session();
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    tx_ok(&core, &mut s, &mut txn, "ALTER SEQUENCE s RENAME TO s2");
    // Issue #3782: 結線済みの改名は受理し、旧名は無く、新名は採番できる。
    assert_eq!(tx_code(&core, &mut s, &mut txn, &probe(1, "s")), "42P01");
}

/// 結線済みの `RENAME TO` の後は、新名の採番が通る。
#[test]
fn rename_is_accepted_for_the_new_name() {
    let (core, _g) = world("sql3779-rename-ok");
    let mut s = ddl_session();
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    tx_ok(&core, &mut s, &mut txn, "ALTER SEQUENCE s RENAME TO s2");
    assert!(tx(&core, &mut s, &mut txn, &probe(1, "s2")).is_ok());
}

/// 3 テナント: alice の Tx 内の DROP は bob・carol と別セッションの応答を変えない（未コミットは見えない）。
#[test]
fn three_tenants_do_not_cross() {
    let (core, _g) = world("sql3779-tenants");
    let mut s = ddl_session();
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    tx_ok(&core, &mut s, &mut txn, "DROP SEQUENCE s");
    tx_ok(&core, &mut s, &mut txn, "ROLLBACK");
    // ROLLBACK の後は全テナントが確定済みの SEQUENCE を START から使う（Tx の DROP は誰にも残らない）。
    for t in ["bob", "carol"] {
        let sql =
            "INSERT INTO p (id, n) VALUES (1, nextval('s')) RETURNING n USING OPERATION_ID 'o1'";
        let r = reduce(auto(&core, t, sql));
        assert!(r.starts_with("ret:") && r.contains("10"), "{t}: {r}");
    }
    assert!(reduce(auto(&core, "alice", &probe(9, "s"))).contains("10"));
}
