//! `ALTER TABLE ... ADD COLUMN ... DEFAULT nextval('<既存 SEQUENCE>')`（SQL-80・TABLE-24 のポインタ、Issue #3731。
//! 設計記録: `docs/design/explicit-transaction.md`「#3731 の実装記録」）の結合テスト。
//!
//! 列の追加と既存行への採番の埋め戻しは 1 つの write txn で行われ、採番は各テナントの現在位置から続く。
//! 払い出しは非トランザクション（ROLLBACK・失敗の後も消費済み）で、列・行の書き換えだけが巻き戻る。
//! autocommit・複数アクション・明示 Tx は同じ helper を通るため、あわせて固定する。

use engine::core::EngineCore;
use engine::interrupt::{install_fire_after_checks_counting_immediate, probe_fired_site};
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

fn auto(core: &EngineCore, tenant: &str, sql: &str) -> Result<SqlOutcome, SqlSurfaceError> {
    core.execute_sql_in_session(&ctx(tenant), &mut ddl_session(), sql)
}

fn auto_ok(core: &EngineCore, tenant: &str, sql: &str) {
    auto(core, tenant, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
}

fn auto_code(core: &EngineCore, tenant: &str, sql: &str) -> &'static str {
    auto(core, tenant, sql).expect_err(sql).wire_code()
}

fn int_cell(cell: Option<&Cell>) -> i64 {
    match cell {
        Some(Cell::SignedInteger(v)) => *v,
        Some(Cell::Integer(v)) => i64::try_from(*v).expect("fits"),
        other => panic!("integer cell expected, got {other:?}"),
    }
}

/// `<col>` を `id` 昇順で返す。
fn column_of(core: &EngineCore, tenant: &str, table: &str, col: &str) -> Vec<i64> {
    let r = core
        .execute_sql(
            &ctx(tenant),
            &format!("SELECT id, {col} FROM {table} LIMIT 1000"),
        )
        .unwrap_or_else(|e| panic!("select {table}.{col}: {e:?}"));
    let mut rows: Vec<(i64, i64)> = r
        .rows
        .iter()
        .map(|row| (int_cell(row.cells.first()), int_cell(row.cells.get(1))))
        .collect();
    rows.sort_unstable();
    rows.into_iter().map(|(_, n)| n).collect()
}

fn column_present(core: &EngineCore, table: &str, col: &str) -> bool {
    core.execute_sql(&ctx("alice"), &format!("SELECT {col} FROM {table} LIMIT 1"))
        .is_ok()
}

const CREATE_T: &str = "CREATE TABLE t (id BIGINT PRIMARY KEY, body TEXT)";

fn ins_as(core: &EngineCore, tenant: &str, table: &str, id: i64) {
    auto_ok(
        core,
        tenant,
        &format!(
            "INSERT INTO {table} (id, body) VALUES ({id}, 'x') USING OPERATION_ID '{tenant}-{table}-{id}'"
        ),
    );
}

/// alice に 3 行・bob に 2 行・carol に 1 行を入れる。
fn seed(core: &EngineCore) {
    auto_ok(core, "alice", CREATE_T);
    for id in 1..=3 {
        ins_as(core, "alice", "t", id);
    }
    for id in 11..=12 {
        ins_as(core, "bob", "t", id);
    }
    ins_as(core, "carol", "t", 21);
}

/// 3 テナントで採番位置が違っても、各テナントの行は自分の位置の続きで埋まる。
#[test]
fn backfill_continues_from_each_tenants_own_position() {
    let (core, _g) = new_core("sql3731-tenants");
    seed(&core);
    auto_ok(&core, "alice", "CREATE SEQUENCE q");
    auto_ok(
        &core,
        "alice",
        "CREATE TABLE s (id BIGINT PRIMARY KEY, n BIGINT DEFAULT nextval('q'))",
    );
    // alice 5 回・carol 2 回、nextval を進める。
    for (tenant, times) in [("alice", 5), ("carol", 2)] {
        for i in 0..times {
            auto_ok(
                &core,
                tenant,
                &format!("INSERT INTO s (id) VALUES ({i}) USING OPERATION_ID 'pre-{tenant}-{i}'"),
            );
        }
    }
    auto_ok(
        &core,
        "alice",
        "ALTER TABLE t ADD COLUMN n BIGINT DEFAULT nextval('q')",
    );
    assert_eq!(column_of(&core, "alice", "t", "n"), vec![6, 7, 8]);
    assert_eq!(column_of(&core, "bob", "t", "n"), vec![1, 2]);
    assert_eq!(column_of(&core, "carol", "t", "n"), vec![3]);
    // 後続の INSERT は続きから。
    ins_as(&core, "alice", "t", 4);
    ins_as(&core, "bob", "t", 13);
    assert_eq!(column_of(&core, "alice", "t", "n"), vec![6, 7, 8, 9]);
    assert_eq!(column_of(&core, "bob", "t", "n"), vec![1, 2, 3]);
}

/// 型 3 種・NOT NULL・複数アクション・明示 Tx で受理される。
#[test]
fn accepted_in_autocommit_multi_action_and_tx() {
    let (core, _g) = new_core("sql3731-forms");
    seed(&core);
    auto_ok(&core, "alice", "CREATE SEQUENCE q");
    auto_ok(
        &core,
        "alice",
        "ALTER TABLE t ADD COLUMN a SMALLINT NOT NULL DEFAULT nextval('q')",
    );
    assert_eq!(column_of(&core, "alice", "t", "a"), vec![1, 2, 3]);
    auto_ok(
        &core,
        "alice",
        "ALTER TABLE t ADD COLUMN b INTEGER DEFAULT nextval('q'), ADD COLUMN c BIGSERIAL",
    );
    assert_eq!(column_of(&core, "alice", "t", "b"), vec![4, 5, 6]);
    assert_eq!(column_of(&core, "alice", "t", "c"), vec![1, 2, 3]);
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut session, &mut txn, "BEGIN");
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER TABLE t ADD COLUMN d BIGINT DEFAULT nextval('q')",
    );
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(column_of(&core, "alice", "t", "d"), vec![7, 8, 9]);
    ins_as(&core, "alice", "t", 4);
    assert_eq!(column_of(&core, "alice", "t", "d"), vec![7, 8, 9, 12]);
}

/// ROLLBACK では列が消え、払い出した値は消費済みのまま（RESTART なし）。
#[test]
fn rollback_drops_the_column_but_values_stay_consumed() {
    let (core, _g) = new_core("sql3731-rollback");
    seed(&core);
    auto_ok(&core, "alice", "CREATE SEQUENCE q");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut session, &mut txn, "BEGIN");
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER TABLE t ADD COLUMN n BIGINT DEFAULT nextval('q')",
    );
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    assert!(!column_present(&core, "t", "n"));
    auto_ok(
        &core,
        "alice",
        "ALTER TABLE t ADD COLUMN n BIGINT DEFAULT nextval('q')",
    );
    assert_eq!(column_of(&core, "alice", "t", "n"), vec![4, 5, 6]);
}

/// ADD の前の savepoint への `ROLLBACK TO` で列が消え、後の savepoint なら残る。
#[test]
fn rollback_to_savepoint_around_the_add() {
    let (core, _g) = new_core("sql3731-savepoint");
    seed(&core);
    auto_ok(&core, "alice", "CREATE SEQUENCE q");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut session, &mut txn, "BEGIN");
    tx_ok(&core, &mut session, &mut txn, "SAVEPOINT before_add");
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER TABLE t ADD COLUMN n BIGINT DEFAULT nextval('q')",
    );
    tx_ok(&core, &mut session, &mut txn, "SAVEPOINT after_add");
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO after_add");
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO before_add");
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert!(!column_present(&core, "t", "n"));
}

/// 上限（NO CYCLE）に達したら文全体が失敗し、列も行の書き換えも残らない（autocommit・Tx）。
#[test]
fn limit_reached_leaves_nothing_behind() {
    let (core, _g) = new_core("sql3731-limit");
    seed(&core);
    auto_ok(&core, "alice", "CREATE SEQUENCE q MAXVALUE 2");
    let sql = "ALTER TABLE t ADD COLUMN n BIGINT DEFAULT nextval('q')";
    assert_eq!(auto_code(&core, "alice", sql), "2200H");
    assert!(!column_present(&core, "t", "n"));
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut session, &mut txn, "BEGIN");
    assert_eq!(tx_code(&core, &mut session, &mut txn, sql), "2200H");
    assert_eq!(txn.status(), TransactionStatus::Failed);
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    assert!(!column_present(&core, "t", "n"));
}

/// 列型に収まらない値は `22003` で何も残さない。
#[test]
fn value_out_of_column_range_is_22003() {
    let (core, _g) = new_core("sql3731-range");
    seed(&core);
    auto_ok(&core, "alice", "CREATE SEQUENCE big START 40000");
    assert_eq!(
        auto_code(
            &core,
            "alice",
            "ALTER TABLE t ADD COLUMN n SMALLINT DEFAULT nextval('big')"
        ),
        "22003"
    );
    assert!(!column_present(&core, "t", "n"));
}

/// 中断（`57014`）では列・値の書き換えが残らない。
#[test]
fn interrupt_leaves_no_column() {
    let (core, _g) = new_core("sql3731-interrupt");
    seed(&core);
    auto_ok(&core, "alice", "CREATE SEQUENCE q");
    for n in 1..=6 {
        let (r, site) = {
            let _p = install_fire_after_checks_counting_immediate(n);
            let r = auto(
                &core,
                "alice",
                "ALTER TABLE t ADD COLUMN n BIGINT DEFAULT nextval('q')",
            );
            (r, probe_fired_site())
        };
        match r {
            Err(e) => {
                assert_eq!(e.wire_code(), "57014", "n={n} site={site:?}");
                assert!(!column_present(&core, "t", "n"), "n={n} site={site:?}");
            }
            Ok(_) => {
                assert_eq!(site, None, "n={n}");
                break;
            }
        }
    }
}

/// `IF NOT EXISTS` で既存の列があれば値を払い出さない。
#[test]
fn if_not_exists_does_not_consume_values() {
    let (core, _g) = new_core("sql3731-ifne");
    seed(&core);
    auto_ok(&core, "alice", "CREATE SEQUENCE q");
    auto_ok(&core, "alice", "ALTER TABLE t ADD COLUMN body2 BIGINT");
    auto_ok(
        &core,
        "alice",
        "ALTER TABLE t ADD COLUMN IF NOT EXISTS body2 BIGINT DEFAULT nextval('q')",
    );
    auto_ok(
        &core,
        "alice",
        "ALTER TABLE t ADD COLUMN n BIGINT DEFAULT nextval('q')",
    );
    assert_eq!(column_of(&core, "alice", "t", "n"), vec![1, 2, 3]);
}

/// 依存は `DROP SEQUENCE` を `2BP01` にし、列を落とせば DROP できる。
#[test]
fn dependency_blocks_drop_sequence() {
    let (core, _g) = new_core("sql3731-dep");
    seed(&core);
    auto_ok(&core, "alice", "CREATE SEQUENCE q");
    auto_ok(
        &core,
        "alice",
        "ALTER TABLE t ADD COLUMN n BIGINT DEFAULT nextval('q')",
    );
    assert_eq!(auto_code(&core, "alice", "DROP SEQUENCE q"), "2BP01");
    auto_ok(&core, "alice", "ALTER TABLE t DROP COLUMN n");
    auto_ok(&core, "alice", "DROP SEQUENCE q");
}

/// 存在しない SEQUENCE・表・ビューの名前は `42P01`。整数以外の列は `42601`。何も残らない。
// intentional: docs/design/sequence-namespace-and-ledger.md
#[test]
fn missing_or_wrong_kind_sequence_is_42p01() {
    let (core, _g) = new_core("sql3731-missing");
    seed(&core);
    auto_ok(&core, "alice", "CREATE VIEW v AS SELECT id FROM t");
    for name in ["nope", "t", "v"] {
        let sql = format!("ALTER TABLE t ADD COLUMN n BIGINT DEFAULT nextval('{name}')");
        assert_eq!(auto_code(&core, "alice", &sql), "42P01", "{sql}");
        assert!(!column_present(&core, "t", "n"));
    }
    auto_ok(&core, "alice", "CREATE SEQUENCE q");
    assert_eq!(
        auto_code(
            &core,
            "alice",
            "ALTER TABLE t ADD COLUMN n TEXT DEFAULT nextval('q')"
        ),
        "42601"
    );
    assert_eq!(
        auto_code(
            &core,
            "alice",
            "ALTER TABLE t ADD COLUMN n BIGINT DEFAULT currval('q')"
        ),
        "0A000"
    );
}

/// 同じ SCHEMA の SEQUENCE なら autocommit・Tx で受理し、public の SEQUENCE は `42501`。
#[test]
fn table_in_a_schema_uses_a_sequence_of_the_same_schema() {
    let (core, _g) = new_core("sql3731-schema");
    auto_ok(&core, "alice", "CREATE SCHEMA s");
    auto_ok(
        &core,
        "alice",
        "CREATE TABLE s.t (id BIGINT PRIMARY KEY, body TEXT)",
    );
    for id in 1..=2 {
        auto_ok(
            &core,
            "alice",
            &format!("INSERT INTO s.t (id, body) VALUES ({id}, 'x') USING OPERATION_ID 'st-{id}'"),
        );
    }
    auto_ok(&core, "alice", "CREATE SEQUENCE s.q");
    auto_ok(&core, "alice", "CREATE SEQUENCE pubq");
    auto_ok(
        &core,
        "alice",
        "ALTER TABLE s.t ADD COLUMN n BIGINT DEFAULT nextval('s.q')",
    );
    assert_eq!(column_of(&core, "alice", "s.t", "n"), vec![1, 2]);
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut session, &mut txn, "BEGIN");
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER TABLE s.t ADD COLUMN m BIGINT DEFAULT nextval('s.q')",
    );
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(column_of(&core, "alice", "s.t", "m"), vec![3, 4]);
    assert_eq!(
        auto_code(
            &core,
            "alice",
            "ALTER TABLE s.t ADD COLUMN k BIGINT DEFAULT nextval('pubq')"
        ),
        "42501"
    );
}

/// 従来方式の表は固定文言の `0A000`（挿入が列の DEFAULT nextval を採番するかを確認できていないため）。
// intentional: docs/design/sequence-namespace-and-ledger.md
#[test]
fn legacy_id_table_rejects_the_column_with_nothing_left() {
    use crate::legacy_table::LegacyExec;
    let (core, _g) = new_core("sql3731-legacy");
    core.execute_sql_in_session_legacy(
        &ctx("alice"),
        &mut ddl_session(),
        "CREATE TABLE lt (body TEXT)",
    )
    .expect("create legacy table");
    auto_ok(&core, "alice", "CREATE SEQUENCE q");
    assert_eq!(
        auto_code(
            &core,
            "alice",
            "ALTER TABLE lt ADD COLUMN n BIGINT DEFAULT nextval('q')"
        ),
        "0A000"
    );
    assert!(!column_present(&core, "lt", "n"));
}

/// 再オープンの後も採番が続く。
#[test]
fn numbering_continues_after_reopen() {
    let path = unique_db_path("sql3731-reopen");
    let _g = CleanupGuard(path.clone());
    {
        let core = EngineCore::from_storage(
            Storage::open(&path).expect("open"),
            Box::new(CpuScalarProvider),
        );
        seed(&core);
        auto_ok(&core, "alice", "CREATE SEQUENCE q");
        auto_ok(
            &core,
            "alice",
            "ALTER TABLE t ADD COLUMN n BIGINT DEFAULT nextval('q')",
        );
    }
    let core = EngineCore::from_storage(
        Storage::open(&path).expect("reopen"),
        Box::new(CpuScalarProvider),
    );
    ins_as(&core, "alice", "t", 4);
    ins_as(&core, "bob", "t", 13);
    assert_eq!(column_of(&core, "alice", "t", "n"), vec![1, 2, 3, 4]);
    assert_eq!(column_of(&core, "bob", "t", "n"), vec![1, 2, 3]);
}
