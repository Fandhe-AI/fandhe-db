//! Tx 内の `CREATE TABLE ... AS` の台帳・`IF NOT EXISTS`・`WITH NO DATA`（SQL-52・SQL-80 のポインタ、Issue #3859。
//! 設計記録: `docs/design/explicit-transaction.md`「#3859 の実装記録」）の結合テスト。
//!
//! 期待値は同じ操作を autocommit で流した結果（オラクル）と突き合わせる。台帳は表の作成と同じ共有 write txn に積まれ、
//! COMMIT でだけ残る。同じ Tx 内の `operation_id` の再利用は台帳の照合より前に `25000`（表を問わない保守的な規則）。
//! alice・bob・carol の 3 テナントで、台帳の判定が他テナントの `operation_id`・台帳の有無に左右されないことを固定する。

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
        "CREATE TABLE src (id BIGINT PRIMARY KEY, a INTEGER)",
    );
    for (tenant, rows) in [
        ("alice", "(1, 10), (2, 20)"),
        ("bob", "(3, 30)"),
        ("carol", "(4, 40), (5, 50), (6, 60)"),
    ] {
        // 台帳必須モードでも通るよう、種データは常に `operation_id` を付ける。
        auto_ok(
            &core,
            tenant,
            &format!("INSERT INTO src (id, a) VALUES {rows} USING OPERATION_ID 'seed-{tenant}'"),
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

fn count(core: &EngineCore, tenant: &str, table: &str) -> Result<u64, String> {
    match auto(core, tenant, &format!("SELECT COUNT(*) FROM {table}")) {
        Ok(SqlOutcome::Query(r)) => match r.rows[0].cells[0] {
            Cell::Integer(v) => Ok(v),
            ref o => panic!("unexpected {o:?}"),
        },
        Ok(other) => panic!("expected Query, got {other:?}"),
        Err(e) => Err(e.wire_code().to_string()),
    }
}

fn tx<'a>(
    core: &'a EngineCore,
    tenant: &str,
    s: &mut SessionState,
    t: &mut SessionTransaction<'a>,
    sql: &str,
) -> Result<SqlOutcome, SqlSurfaceError> {
    core.execute_sql_in_txn(&ctx(tenant), s, t, sql)
}

fn tx_ok<'a>(
    core: &'a EngineCore,
    tenant: &str,
    s: &mut SessionState,
    t: &mut SessionTransaction<'a>,
    sql: &str,
) -> SqlOutcome {
    tx(core, tenant, s, t, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"))
}

/// 1 文だけを Tx で実行して結果を返す。成功なら COMMIT、失敗なら ROLLBACK する。
fn one_txn(core: &EngineCore, tenant: &str, sql: &str) -> Result<SqlOutcome, SqlSurfaceError> {
    let mut s = ddl_session();
    let mut t = core.new_session_transaction();
    tx_ok(core, tenant, &mut s, &mut t, "BEGIN");
    let r = tx(core, tenant, &mut s, &mut t, sql);
    let end = if r.is_ok() { "COMMIT" } else { "ROLLBACK" };
    tx_ok(core, tenant, &mut s, &mut t, end);
    r
}

fn skipped(o: &SqlOutcome) -> bool {
    match o {
        SqlOutcome::CreateTableAs(c) => c.skipped(),
        other => panic!("expected CreateTableAs, got {other:?}"),
    }
}

fn rows_of(o: &SqlOutcome) -> Option<u64> {
    match o {
        SqlOutcome::CreateTableAs(c) => c.rows(),
        other => panic!("expected CreateTableAs, got {other:?}"),
    }
}

const OP1: &str = "CREATE TABLE dst AS SELECT id, a FROM src USING OPERATION_ID 'op-1'";
const OTHER: &str = "CREATE TABLE dst AS SELECT id FROM src USING OPERATION_ID 'op-1'";

/// COMMIT で表・行・台帳が残る。確定後の再送は autocommit と同じ結果（同じ文 `23505`・別の文 `22023`。`42P07` より前）。
#[test]
fn commit_keeps_the_ledger_and_replays_match_autocommit() {
    let (core, _g) = world("sql3859-commit", None);
    auto_ok(&core, "alice", &OP1.replace("dst", "oracle"));
    let oracle_same = code(auto(&core, "alice", &OP1.replace("dst", "oracle")));
    let oracle_other = code(auto(&core, "alice", &OTHER.replace("dst", "oracle")));
    assert_eq!(oracle_same, "23505");
    assert_eq!(oracle_other, "22023");

    let out = one_txn(&core, "alice", OP1).expect("ctas");
    assert_eq!(rows_of(&out), Some(2));
    assert_eq!(count(&core, "alice", "dst"), Ok(2));
    assert_eq!(code(one_txn(&core, "alice", OP1)), oracle_same);
    assert_eq!(code(one_txn(&core, "alice", OTHER)), oracle_other);
    assert_eq!(code(auto(&core, "alice", OP1)), "23505");
}

/// ROLLBACK・`ROLLBACK TO`・後続文の失敗では表も台帳も残らず、同じ `operation_id` で作り直せる。
#[test]
fn rollback_paths_leave_no_table_and_no_ledger() {
    let (core, _g) = world("sql3859-rollback", None);
    let mut s = ddl_session();
    let mut t = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut t, "BEGIN");
    tx_ok(&core, "alice", &mut s, &mut t, OP1);
    tx_ok(&core, "alice", &mut s, &mut t, "ROLLBACK");
    assert_eq!(count(&core, "alice", "dst"), Err("42P01".to_string()));

    // SAVEPOINT 後の CTAS を `ROLLBACK TO` で戻すと、同じ Tx 内でも同じ `operation_id` を再利用できる。
    let mut t = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut t, "BEGIN");
    tx_ok(&core, "alice", &mut s, &mut t, "SAVEPOINT sp");
    tx_ok(&core, "alice", &mut s, &mut t, OP1);
    tx_ok(&core, "alice", &mut s, &mut t, "ROLLBACK TO sp");
    tx_ok(&core, "alice", &mut s, &mut t, OP1);
    tx_ok(&core, "alice", &mut s, &mut t, "COMMIT");
    assert_eq!(count(&core, "alice", "dst"), Ok(2));
    assert_eq!(code(auto(&core, "alice", OP1)), "23505");

    // 後続文の失敗後の ROLLBACK でも台帳は残らない。
    let d2 = "CREATE TABLE d2 AS SELECT id FROM src USING OPERATION_ID 'op-2'";
    let mut t = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut t, "BEGIN");
    tx_ok(&core, "alice", &mut s, &mut t, d2);
    assert!(tx(&core, "alice", &mut s, &mut t, "SELECT * FROM no_such").is_err());
    tx_ok(&core, "alice", &mut s, &mut t, "ROLLBACK");
    auto_ok(&core, "alice", d2);
}

/// `WITH NO DATA`: 表は作られ行は 0 件。`operation_id` ありは台帳に記録され、なしは台帳必須モードでも受理する。
#[test]
fn with_no_data_creates_an_empty_table_and_records_the_ledger() {
    let (core, _g) = world("sql3859-nodata", None);
    let nd = "CREATE TABLE e1 AS SELECT id FROM src WITH NO DATA USING OPERATION_ID 'nd-1'";
    let out = one_txn(&core, "alice", nd).expect("no data");
    assert!(!skipped(&out));
    assert_eq!(count(&core, "alice", "e1"), Ok(0));
    assert_eq!(code(one_txn(&core, "alice", nd)), "23505");
    one_txn(
        &core,
        "alice",
        "CREATE TABLE e2 AS SELECT id FROM src WITH NO DATA",
    )
    .expect("plain");
    assert_eq!(count(&core, "alice", "e2"), Ok(0));

    let (core, _g) = world("sql3859-nodata-ledgered", Some(LedgerMode::Ledgered));
    one_txn(
        &core,
        "alice",
        "CREATE TABLE e3 AS SELECT id FROM src WITH NO DATA",
    )
    .expect("no data needs no operation_id");
    assert_eq!(count(&core, "alice", "e3"), Ok(0));
}

/// 0 行の `WITH DATA` に `operation_id` を付けても台帳に記録され、確定後の再送は `23505`。
#[test]
fn zero_row_with_data_records_the_ledger() {
    let (core, _g) = world("sql3859-zero", None);
    let z = "CREATE TABLE z AS SELECT id FROM src WHERE id > 1000 USING OPERATION_ID 'z-1'";
    let out = one_txn(&core, "alice", z).expect("zero rows");
    assert_eq!(rows_of(&out), Some(0));
    assert_eq!(code(one_txn(&core, "alice", z)), "23505");
}

/// `IF NOT EXISTS`: 既存の表への no-op は DDL の印を立てず、`operation_id` ありだけ台帳に残る。
#[test]
fn if_not_exists_noop_records_ledger_only_with_operation_id() {
    let (core, _g) = world("sql3859-ine", None);
    auto_ok(&core, "alice", "CREATE TABLE dst (id BIGINT PRIMARY KEY)");
    // operation_id なし: skipped。後続の文が DDL 後のゲートに掛からない。
    let mut s = ddl_session();
    let mut t = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut t, "BEGIN");
    let out = tx_ok(
        &core,
        "alice",
        &mut s,
        &mut t,
        "CREATE TABLE IF NOT EXISTS dst AS SELECT id FROM src",
    );
    assert!(skipped(&out));
    tx_ok(&core, "alice", &mut s, &mut t, "SELECT id FROM src");
    tx_ok(&core, "alice", &mut s, &mut t, "COMMIT");

    // operation_id あり: COMMIT 後の再送は `23505`（`has_writes` で台帳が永続化されている）。
    let sql = "CREATE TABLE IF NOT EXISTS dst AS SELECT id FROM src USING OPERATION_ID 'ine-1'";
    assert!(skipped(&one_txn(&core, "alice", sql).expect("noop")));
    assert_eq!(code(one_txn(&core, "alice", sql)), "23505");
    assert_eq!(code(auto(&core, "alice", sql)), "23505");
    // 別の文に同じ ID は `22023`。
    let other = "CREATE TABLE IF NOT EXISTS dst AS SELECT a FROM src USING OPERATION_ID 'ine-1'";
    assert_eq!(code(one_txn(&core, "alice", other)), "22023");

    // ROLLBACK すると台帳は残らない（最初の本物の使用が通る）。
    let sql2 = "CREATE TABLE IF NOT EXISTS dst AS SELECT id FROM src USING OPERATION_ID 'ine-2'";
    let mut t = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut t, "BEGIN");
    assert!(skipped(&tx_ok(&core, "alice", &mut s, &mut t, sql2)));
    tx_ok(&core, "alice", &mut s, &mut t, "ROLLBACK");
    assert!(skipped(
        &one_txn(&core, "alice", sql2).expect("first real use")
    ));
    assert_eq!(code(one_txn(&core, "alice", sql2)), "23505");

    // ビューへの no-op は台帳を記録しない（再送も skipped）。名前が無ければ通常の作成。
    auto_ok(&core, "alice", "CREATE VIEW v1 AS SELECT id FROM src");
    let sql3 = "CREATE TABLE IF NOT EXISTS v1 AS SELECT id FROM src USING OPERATION_ID 'ine-3'";
    assert!(skipped(&one_txn(&core, "alice", sql3).expect("view")));
    assert!(skipped(&one_txn(&core, "alice", sql3).expect("view again")));
    let fresh = "CREATE TABLE IF NOT EXISTS fresh AS SELECT id FROM src USING OPERATION_ID 'ine-4'";
    assert!(!skipped(&one_txn(&core, "alice", fresh).expect("fresh")));
    assert_eq!(count(&core, "alice", "fresh"), Ok(2));
}

/// 既存名に `IF NOT EXISTS` なしは `42P07`。台帳の照合が先なので、確定済みの文の再送は `23505`。
#[test]
fn existing_name_without_if_not_exists_is_42p07_after_the_ledger_check() {
    let (core, _g) = world("sql3859-42p07", None);
    one_txn(&core, "alice", OP1).expect("create");
    let other_id = "CREATE TABLE dst AS SELECT id, a FROM src USING OPERATION_ID 'op-9'";
    assert_eq!(code(one_txn(&core, "alice", other_id)), "42P07");
    assert_eq!(code(auto(&core, "alice", other_id)), "42P07");
}

/// 同じ Tx 内の `operation_id` の再利用は `25000`（表を問わない保守的な規則）。
#[test]
fn reuse_within_the_same_transaction_is_25000() {
    let (core, _g) = world("sql3859-reuse", None);
    let ins = "INSERT INTO src (id, a) VALUES (70, 7) USING OPERATION_ID 'op-1'";
    let cases: [(&str, &str); 4] = [(OP1, OP1), (OP1, OTHER), (ins, OP1), (OP1, ins)];
    for (first, second) in cases {
        let mut s = ddl_session();
        let mut t = core.new_session_transaction();
        tx_ok(&core, "alice", &mut s, &mut t, "BEGIN");
        tx_ok(&core, "alice", &mut s, &mut t, first);
        assert_eq!(code(tx(&core, "alice", &mut s, &mut t, second)), "25000");
        assert_eq!(t.status(), TransactionStatus::Failed);
        tx_ok(&core, "alice", &mut s, &mut t, "ROLLBACK");
    }
    // no-op（台帳だけ）が先でも同じ。
    auto_ok(&core, "alice", "CREATE TABLE dst (id BIGINT PRIMARY KEY)");
    let noop = "CREATE TABLE IF NOT EXISTS dst AS SELECT id FROM src USING OPERATION_ID 'op-1'";
    let mut s = ddl_session();
    let mut t = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut t, "BEGIN");
    tx_ok(&core, "alice", &mut s, &mut t, noop);
    assert_eq!(code(tx(&core, "alice", &mut s, &mut t, noop)), "25000");
    tx_ok(&core, "alice", &mut s, &mut t, "ROLLBACK");
}

/// 台帳必須モード: `operation_id` なしの `WITH DATA` は `23502`（何も残らない）。既存名への `IF NOT EXISTS` は skipped。
/// `CompareOnlyWithoutLedger` は台帳に触れず再送は `42P07`。いずれも autocommit と一致する。
#[test]
fn ledger_modes_match_autocommit() {
    let (core, _g) = world("sql3859-modes", Some(LedgerMode::Ledgered));
    let plain = "CREATE TABLE dst AS SELECT id FROM src";
    assert_eq!(code(one_txn(&core, "alice", plain)), "23502");
    assert_eq!(code(auto(&core, "alice", plain)), "23502");
    assert_eq!(count(&core, "alice", "dst"), Err("42P01".to_string()));
    auto_ok(&core, "alice", "CREATE TABLE dst2 (id BIGINT PRIMARY KEY)");
    let sql = "CREATE TABLE IF NOT EXISTS dst2 AS SELECT id FROM src";
    assert!(skipped(&one_txn(&core, "alice", sql).expect("tx")));
    assert!(skipped(&auto(&core, "alice", sql).expect("auto")));

    let (core, _g) = world(
        "sql3859-compare",
        Some(LedgerMode::CompareOnlyWithoutLedger),
    );
    one_txn(&core, "alice", OP1).expect("create");
    let tx_code = code(one_txn(&core, "alice", OP1));
    assert_eq!(tx_code, code(auto(&core, "alice", OP1)));
    assert_eq!(tx_code, "42P07");
}

/// 3 テナント: 台帳はテナント単位。bob・carol の同じ `operation_id` は alice の台帳に左右されず、
/// `IF NOT EXISTS` なしは表の名前空間に従って `42P07`。autocommit の同じ操作と一致する。
#[test]
fn three_tenants_do_not_cross_through_the_ledger() {
    let (core, _g) = world("sql3859-tenants", None);
    one_txn(&core, "alice", OP1).expect("alice creates");
    let ine = "CREATE TABLE IF NOT EXISTS dst AS SELECT id, a FROM src USING OPERATION_ID 'op-1'";
    // bob は alice の `op-1` の影響を受けず、台帳だけの skipped。再送は自分の台帳で `23505`。
    assert!(skipped(&one_txn(&core, "bob", ine).expect("bob")));
    assert_eq!(code(one_txn(&core, "bob", ine)), "23505");
    assert_eq!(code(auto(&core, "bob", ine)), "23505");
    // carol には bob の記録も影響しない。
    assert!(skipped(&one_txn(&core, "carol", ine).expect("carol")));
    let plain = "CREATE TABLE dst AS SELECT id FROM src";
    assert_eq!(code(one_txn(&core, "carol", plain)), "42P07");
    assert_eq!(code(auto(&core, "carol", plain)), "42P07");
    // 行は alice 自身の 2 行だけ。他テナントの行は現れない。
    assert_eq!(count(&core, "alice", "dst"), Ok(2));
    assert_eq!(count(&core, "bob", "dst"), Ok(0));
    assert_eq!(count(&core, "carol", "dst"), Ok(0));
}

/// 判定順: 他セッションが writer を持つ間は `55P03`、DDL 権限の無い主体は `42501`、READ ONLY は `25006`。
#[test]
fn decision_order_for_the_new_forms() {
    let (core, _g) = world("sql3859-order", None);
    let forms = [
        OP1,
        "CREATE TABLE IF NOT EXISTS dst AS SELECT id FROM src",
        "CREATE TABLE dst AS SELECT id FROM src WITH NO DATA",
    ];
    for sql in forms {
        let mut holder = ddl_session();
        let mut ht = core.new_session_transaction();
        tx_ok(&core, "bob", &mut holder, &mut ht, "BEGIN");
        tx_ok(
            &core,
            "bob",
            &mut holder,
            &mut ht,
            "INSERT INTO src (id, a) VALUES (70, 1)",
        );
        let mut s = ddl_session();
        let mut t = core.new_session_transaction();
        tx_ok(&core, "alice", &mut s, &mut t, "BEGIN");
        assert_eq!(
            code(tx(&core, "alice", &mut s, &mut t, sql)),
            "55P03",
            "{sql}"
        );
        tx_ok(&core, "bob", &mut holder, &mut ht, "ROLLBACK");

        let mut nodd = SessionState::default();
        let mut t = core.new_session_transaction();
        tx_ok(&core, "alice", &mut nodd, &mut t, "BEGIN");
        assert_eq!(
            code(tx(&core, "alice", &mut nodd, &mut t, sql)),
            "42501",
            "{sql}"
        );
        tx_ok(&core, "alice", &mut nodd, &mut t, "ROLLBACK");

        let mut t = core.new_session_transaction();
        tx_ok(&core, "alice", &mut s, &mut t, "BEGIN READ ONLY");
        assert_eq!(
            code(tx(&core, "alice", &mut s, &mut t, sql)),
            "25006",
            "{sql}"
        );
        tx_ok(&core, "alice", &mut s, &mut t, "ROLLBACK");
    }
    assert_eq!(count(&core, "alice", "dst"), Err("42P01".to_string()));
}

/// 暗黙 Tx: `operation_id` 付きの CTAS の後に別の文が失敗すると、表も台帳も残らない。
#[test]
fn implicit_transaction_rolls_back_the_ledger() {
    let (core, _g) = world("sql3859-implicit", None);
    let mut s = ddl_session();
    let mut t = core.new_session_transaction();
    core.begin_implicit_transaction(&mut t, &s).expect("begin");
    tx_ok(&core, "alice", &mut s, &mut t, OP1);
    assert!(tx(&core, "alice", &mut s, &mut t, "SELECT * FROM no_such").is_err());
    t.abort_implicit();
    assert_eq!(count(&core, "alice", "dst"), Err("42P01".to_string()));
    one_txn(&core, "alice", OP1).expect("same id is reusable after the abort");
    assert_eq!(count(&core, "alice", "dst"), Ok(2));
}
