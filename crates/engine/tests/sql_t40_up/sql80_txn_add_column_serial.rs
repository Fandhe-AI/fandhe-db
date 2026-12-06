//! `ALTER TABLE ... ADD COLUMN` の SERIAL 系・IDENTITY 列（SQL-80・TABLE-24・TABLE-5 のポインタ、Issue #3605。
//! 設計記録: `docs/design/explicit-transaction.md`・`docs/design/sequence-namespace-and-ledger.md`）の結合テスト。
//!
//! 暗黙 SEQUENCE の作成・列の追加・既存行への採番の埋め戻しは 1 つの write txn で行われ、COMMIT で一括確定し、
//! ROLLBACK・`ROLLBACK TO` では列も暗黙 SEQUENCE も状態行も残らない。採番はテナントごとに START から振られ
//! （TABLE-24 (2)）、後続の INSERT は埋め戻しの続きから採番する。`sql80_txn_serial_columns.rs`（`CREATE TABLE`
//! 側）と同じ流儀で、失敗の種類 × savepoint の位置 × 終わり方の matrix を固定する。autocommit・複数アクションも
//! 同じ helper を通るため、あわせて固定する。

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

use crate::legacy_table::LegacyExec;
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
) -> SqlOutcome {
    tx(core, session, txn, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"))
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

/// `SELECT id, <col> FROM <table>` を `id` 昇順の `<col>` の値列で返す。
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

const CREATE_T: &str = "CREATE TABLE t (id BIGINT PRIMARY KEY, body TEXT)";

fn ins(table: &str, id: i64) -> String {
    format!("INSERT INTO {table} (id, body) VALUES ({id}, 'x') USING OPERATION_ID '{table}-{id}'")
}

fn ins_as(core: &EngineCore, tenant: &str, table: &str, id: i64) {
    auto_ok(
        core,
        tenant,
        &format!(
            "INSERT INTO {table} (id, body) VALUES ({id}, 'x') USING OPERATION_ID '{tenant}-{table}-{id}'"
        ),
    );
}

/// `t` を作り、alice に 3 行・bob に 2 行を入れる（採番の埋め戻しがテナントごとになることの検証用）。
fn seed(core: &EngineCore) {
    seed_table(core, "t");
}

fn seed_table(core: &EngineCore, table: &str) {
    auto_ok(
        core,
        "alice",
        &CREATE_T.replacen("TABLE t", &format!("TABLE {table}"), 1),
    );
    for id in 1..=3 {
        ins_as(core, "alice", table, id);
    }
    for id in 1..=2 {
        ins_as(core, "bob", table, id);
    }
}

fn seq_present(core: &EngineCore, name: &str) -> bool {
    match auto_code(core, "alice", &format!("DROP SEQUENCE {name}")) {
        "2BP01" => true,
        "42P01" => false,
        other => panic!("{name}: unexpected code {other}"),
    }
}

fn column_present(core: &EngineCore, table: &str, col: &str) -> bool {
    match auto(core, "alice", &format!("SELECT {col} FROM {table} LIMIT 1")) {
        Ok(_) => true,
        Err(e) => {
            assert_eq!(e.wire_code(), "42703", "{table}.{col}");
            false
        }
    }
}

#[test]
fn kinds_are_accepted_in_tx_and_backfill_per_tenant() {
    for (label, ddl, alice, bob, next_alice, next_bob) in [
        (
            "smallserial",
            "n SMALLSERIAL",
            vec![1, 2, 3],
            vec![1, 2],
            4,
            3,
        ),
        ("serial", "n SERIAL", vec![1, 2, 3], vec![1, 2], 4, 3),
        ("bigserial", "n BIGSERIAL", vec![1, 2, 3], vec![1, 2], 4, 3),
        (
            "always",
            "n INTEGER GENERATED ALWAYS AS IDENTITY",
            vec![1, 2, 3],
            vec![1, 2],
            4,
            3,
        ),
        (
            "bydefault-options",
            "n BIGINT GENERATED BY DEFAULT AS IDENTITY (START WITH 100 INCREMENT BY 10)",
            vec![100, 110, 120],
            vec![100, 110],
            130,
            120,
        ),
    ] {
        let (core, _g) = new_core(&format!("sql3605-kinds-{label}"));
        seed(&core);
        let mut session = ddl_session();
        let mut txn = core.new_session_transaction();
        begin(&core, &mut session, &mut txn);
        tx_ok(
            &core,
            &mut session,
            &mut txn,
            &format!("ALTER TABLE t ADD COLUMN {ddl}"),
        );
        // 同じ Tx の中の読み取りも埋め戻し後の値を見る。
        tx_ok(&core, &mut session, &mut txn, "SELECT n FROM t LIMIT 10");
        tx_ok(&core, &mut session, &mut txn, "COMMIT");
        assert_eq!(column_of(&core, "alice", "t", "n"), alice, "{label}");
        assert_eq!(column_of(&core, "bob", "t", "n"), bob, "{label}");
        // 暗黙 SEQUENCE は表の列が所有している。
        assert_eq!(auto_code(&core, "alice", "DROP SEQUENCE t_n_seq"), "2BP01");
        // 後続の INSERT は埋め戻しの続きから採番する（他テナントの進みに影響されない）。
        ins_as(&core, "alice", "t", 4);
        ins_as(&core, "bob", "t", 3);
        let a = column_of(&core, "alice", "t", "n");
        let b = column_of(&core, "bob", "t", "n");
        assert_eq!(a.last().copied(), Some(next_alice), "{label}");
        assert_eq!(b.last().copied(), Some(next_bob), "{label}");
    }
}

#[test]
fn identity_always_rejects_explicit_values_after_add_column() {
    let (core, _g) = new_core("sql3605-always");
    seed(&core);
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER TABLE t ADD COLUMN n INTEGER GENERATED ALWAYS AS IDENTITY",
    );
    assert_eq!(
        tx_code(
            &core,
            &mut session,
            &mut txn,
            "INSERT INTO t (id, body, n) VALUES (9, 'x', 5) USING OPERATION_ID 'op-always'"
        ),
        "428C9"
    );
}

#[test]
fn rows_inserted_before_and_after_add_in_the_same_tx_are_numbered() {
    let (core, _g) = new_core("sql3605-same-tx");
    seed(&core);
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, &ins("t", 10));
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER TABLE t ADD COLUMN n SERIAL",
    );
    tx_ok(&core, &mut session, &mut txn, &ins("t", 11));
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    // alice: 既存 3 行 + ADD の前に入れた 1 行が 1..4、ADD の後の行が 5。
    assert_eq!(column_of(&core, "alice", "t", "n"), vec![1, 2, 3, 4, 5]);
    assert_eq!(column_of(&core, "bob", "t", "n"), vec![1, 2]);
}

#[test]
fn rollback_leaves_no_column_sequence_or_state_and_readd_restarts() {
    let (core, _g) = new_core("sql3605-rollback");
    seed(&core);
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER TABLE t ADD COLUMN n SERIAL",
    );
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    assert!(!column_present(&core, "t", "n"));
    assert!(!seq_present(&core, "t_n_seq"));
    // 既存行は元の値のまま読める。
    assert_eq!(column_of(&core, "alice", "t", "id"), vec![1, 2, 3]);
    assert_eq!(column_of(&core, "bob", "t", "id"), vec![1, 2]);
    // 作り直すと START から。名前に衝突番号は付かない。
    auto_ok(&core, "alice", "ALTER TABLE t ADD COLUMN n SERIAL");
    assert_eq!(column_of(&core, "alice", "t", "n"), vec![1, 2, 3]);
    assert!(seq_present(&core, "t_n_seq"));
    assert!(!seq_present(&core, "t_n_seq1"));
}

#[test]
fn rollback_to_savepoint_before_add_discards_everything_and_readd_restarts() {
    let (core, _g) = new_core("sql3605-sp-before");
    seed(&core);
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "SAVEPOINT a");
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER TABLE t ADD COLUMN n SERIAL",
    );
    tx_ok(&core, &mut session, &mut txn, &ins("t", 20));
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO a");
    // 再 ADD は START から採番する（再利用された内部 ID が埋め戻しのカーソルを引き継がない）。
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER TABLE t ADD COLUMN n SERIAL",
    );
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(column_of(&core, "alice", "t", "n"), vec![1, 2, 3]);
    assert_eq!(column_of(&core, "bob", "t", "n"), vec![1, 2]);
    assert!(seq_present(&core, "t_n_seq"));
    assert!(!seq_present(&core, "t_n_seq1"));
}

#[test]
fn rollback_to_savepoint_after_add_keeps_column_and_sequence() {
    let (core, _g) = new_core("sql3605-sp-after");
    seed(&core);
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER TABLE t ADD COLUMN n SERIAL",
    );
    tx_ok(&core, &mut session, &mut txn, "SAVEPOINT a");
    tx_ok(&core, &mut session, &mut txn, &ins("t", 20));
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO a");
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(column_of(&core, "alice", "t", "n"), vec![1, 2, 3]);
    assert!(seq_present(&core, "t_n_seq"));
}

#[test]
fn if_not_exists_on_an_existing_column_creates_no_sequence() {
    let (core, _g) = new_core("sql3605-if-not-exists");
    seed(&core);
    auto_ok(&core, "alice", "ALTER TABLE t ADD COLUMN m INTEGER");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER TABLE t ADD COLUMN IF NOT EXISTS m SERIAL",
    );
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert!(!seq_present(&core, "t_m_seq"));
    assert!(!seq_present(&core, "t_m_seq1"));
    // 既存の列は変わらない（NULL のまま）。
    auto_ok(
        &core,
        "alice",
        "ALTER TABLE t ADD COLUMN IF NOT EXISTS m SERIAL",
    );
    assert!(!seq_present(&core, "t_m_seq"));
}

#[test]
fn multiple_actions_add_serial_columns_and_replace_a_dropped_column_of_the_same_name() {
    for in_tx in [false, true] {
        let (core, _g) = new_core(&format!("sql3605-multi-{in_tx}"));
        seed(&core);
        auto_ok(&core, "alice", "ALTER TABLE t ADD COLUMN m SERIAL");
        assert!(seq_present(&core, "t_m_seq"));
        let sql = "ALTER TABLE t ADD COLUMN a SERIAL, ADD COLUMN b BIGSERIAL, DROP COLUMN m, ADD COLUMN m SERIAL";
        if in_tx {
            let mut session = ddl_session();
            let mut txn = core.new_session_transaction();
            begin(&core, &mut session, &mut txn);
            tx_ok(&core, &mut session, &mut txn, sql);
            tx_ok(&core, &mut session, &mut txn, "COMMIT");
        } else {
            auto_ok(&core, "alice", sql);
        }
        for col in ["a", "b", "m"] {
            assert_eq!(
                column_of(&core, "alice", "t", col),
                vec![1, 2, 3],
                "{in_tx}/{col}"
            );
            assert_eq!(
                column_of(&core, "bob", "t", col),
                vec![1, 2],
                "{in_tx}/{col}"
            );
        }
        // 同じ文で作った新しい `m` の SEQUENCE は、旧 `m` の所有 SEQUENCE の一括削除に巻き込まれない。
        // 旧 SEQUENCE が文の途中まで残るため、名前は衝突番号付きになる（PostgreSQL は `t_m_seq` を付ける既知の差）。
        assert!(seq_present(&core, "t_a_seq"));
        assert!(seq_present(&core, "t_b_seq"));
        assert!(seq_present(&core, "t_m_seq1"), "{in_tx}");
        assert!(
            !seq_present(&core, "t_m_seq"),
            "{in_tx}: old sequence is dropped"
        );
        // 後続の INSERT は新しい SEQUENCE から採番する。
        ins_as(&core, "alice", "t", 4);
        assert_eq!(column_of(&core, "alice", "t", "m").last().copied(), Some(4));
    }
}

#[test]
fn tenants_are_isolated_and_errors_do_not_leak_them() {
    let (core, _g) = new_core("sql3605-tenants");
    seed(&core);
    ins_as(&core, "carol", "t", 1);
    // alice の行が 3 行あるため MAXVALUE 2 の IDENTITY は上限に達する。文言に値・テナントを含めない。
    let e = auto(
        &core,
        "alice",
        "ALTER TABLE t ADD COLUMN n INTEGER GENERATED BY DEFAULT AS IDENTITY (MAXVALUE 2)",
    )
    .expect_err("limit");
    assert_eq!(e.wire_code(), "2200H");
    let text = format!("{e:?}{e}");
    for needle in ["alice", "bob", "carol"] {
        assert!(!text.contains(needle), "{needle} leaked in {text}");
    }
    assert!(!column_present(&core, "t", "n"));
    assert!(!seq_present(&core, "t_n_seq"));
    // MAXVALUE 3 なら全テナントが収まり、テナントごとに START から振られる。
    auto_ok(
        &core,
        "alice",
        "ALTER TABLE t ADD COLUMN n INTEGER GENERATED BY DEFAULT AS IDENTITY (MAXVALUE 3)",
    );
    assert_eq!(column_of(&core, "alice", "t", "n"), vec![1, 2, 3]);
    assert_eq!(column_of(&core, "bob", "t", "n"), vec![1, 2]);
    assert_eq!(column_of(&core, "carol", "t", "n"), vec![1]);
}

#[test]
fn numbering_continues_after_reopen() {
    let path = unique_db_path("sql3605-reopen");
    let _guard = CleanupGuard(path.clone());
    {
        let storage = Storage::open(&path).expect("open");
        let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
        seed(&core);
        let mut session = ddl_session();
        let mut txn = core.new_session_transaction();
        begin(&core, &mut session, &mut txn);
        tx_ok(
            &core,
            &mut session,
            &mut txn,
            "ALTER TABLE t ADD COLUMN n SERIAL",
        );
        tx_ok(&core, &mut session, &mut txn, "COMMIT");
    }
    let storage = Storage::open(&path).expect("reopen");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    ins_as(&core, "alice", "t", 4);
    ins_as(&core, "bob", "t", 3);
    assert_eq!(column_of(&core, "alice", "t", "n"), vec![1, 2, 3, 4]);
    assert_eq!(column_of(&core, "bob", "t", "n"), vec![1, 2, 3]);
}

#[test]
fn autocommit_single_action_is_accepted_and_failures_leave_nothing() {
    let (core, _g) = new_core("sql3605-autocommit");
    seed(&core);
    auto_ok(&core, "alice", "ALTER TABLE t ADD COLUMN n SERIAL");
    assert_eq!(column_of(&core, "alice", "t", "n"), vec![1, 2, 3]);
    // 重複列は 42701 で、SEQUENCE を作らない。
    assert_eq!(
        auto_code(&core, "alice", "ALTER TABLE t ADD COLUMN body SERIAL"),
        "42701"
    );
    assert!(!seq_present(&core, "t_body_seq"));
    // 上限到達（2200H）では列も SEQUENCE も残らない。
    assert_eq!(
        auto_code(
            &core,
            "alice",
            "ALTER TABLE t ADD COLUMN k SMALLINT GENERATED ALWAYS AS IDENTITY (MAXVALUE 2)"
        ),
        "2200H"
    );
    assert!(!column_present(&core, "t", "k"));
    assert!(!seq_present(&core, "t_k_seq"));
    // 組み合わせ規則は CREATE TABLE と同じ SQLSTATE。
    for (sql, code) in [
        ("ALTER TABLE t ADD COLUMN k SERIAL DEFAULT 1", "42601"),
        ("ALTER TABLE t ADD COLUMN k SERIAL DEFAULT NULL", "42601"),
        (
            "ALTER TABLE t ADD COLUMN k INTEGER DEFAULT 1 GENERATED ALWAYS AS IDENTITY",
            "42601",
        ),
        (
            "ALTER TABLE t ADD COLUMN k TEXT GENERATED ALWAYS AS IDENTITY",
            "22023",
        ),
        ("ALTER TABLE t ADD COLUMN k SERIAL UNIQUE", "42601"),
    ] {
        assert_eq!(auto_code(&core, "alice", sql), code, "{sql}");
    }
    assert!(!seq_present(&core, "t_k_seq"));
}

// SCHEMA 配下の表への ADD COLUMN SERIAL は、autocommit・Tx 内とも暗黙 SEQUENCE を同じ SCHEMA に作る（Issue #4027）。
#[test]
fn add_to_a_table_in_a_schema_creates_the_sequence_in_the_same_schema() {
    let (core, _g) = new_core("sql3605-schema");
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
    auto_ok(&core, "alice", "ALTER TABLE s.t ADD COLUMN n BIGSERIAL");
    assert_eq!(column_of(&core, "alice", "s.t", "n"), vec![1, 2]);
    assert_eq!(
        auto_code(&core, "alice", "DROP SEQUENCE s.t_n_seq"),
        "2BP01"
    );
    assert_eq!(
        auto_code(&core, "alice", "DROP SEQUENCE public.t_n_seq"),
        "42P01"
    );
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER TABLE s.t ADD COLUMN m SERIAL",
    );
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(column_of(&core, "alice", "s.t", "m"), vec![1, 2]);
    assert_eq!(
        auto_code(&core, "alice", "DROP SEQUENCE s.t_m_seq"),
        "2BP01"
    );
    assert_eq!(
        auto_code(&core, "alice", "DROP SEQUENCE public.t_m_seq"),
        "42P01"
    );
}

/// 採番方式以外の行識別方式の表（従来方式）は固定文言の `0A000`（挿入が暗黙 SEQUENCE の既定値を採番するかを
/// 確認できていないため、安全側に倒す）。何も作らない。
// intentional: docs/design/sequence-namespace-and-ledger.md, docs/design/explicit-transaction.md
#[test]
fn legacy_id_table_rejects_serial_column_with_nothing_left() {
    let (core, _g) = new_core("sql3605-legacy");
    core.execute_sql_in_session_legacy(
        &ctx("alice"),
        &mut ddl_session(),
        "CREATE TABLE lt (body TEXT)",
    )
    .expect("create legacy table");
    for in_tx in [false, true] {
        let sql = "ALTER TABLE lt ADD COLUMN n SERIAL";
        if in_tx {
            let mut session = ddl_session();
            let mut txn = core.new_session_transaction();
            begin(&core, &mut session, &mut txn);
            assert_eq!(tx_code(&core, &mut session, &mut txn, sql), "0A000");
            tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
        } else {
            assert_eq!(auto_code(&core, "alice", sql), "0A000");
        }
        assert!(!column_present(&core, "lt", "n"));
        assert!(!seq_present(&core, "lt_n_seq"));
    }
}

const IDENTITY_CHANGE_FORMS: [&str; 6] = [
    "ALTER TABLE {t} ALTER COLUMN v ADD GENERATED ALWAYS AS IDENTITY",
    "ALTER TABLE {t} ALTER COLUMN n SET GENERATED ALWAYS",
    "ALTER TABLE {t} ALTER COLUMN n DROP IDENTITY",
    "ALTER TABLE {t} ALTER COLUMN n RESTART WITH 5",
    "ALTER TABLE {t} ALTER COLUMN n SET INCREMENT BY 2",
    "ALTER TABLE {t} ALTER COLUMN n TYPE BIGINT",
];

fn seed_identity_table(core: &EngineCore, tenant: &str, table: &str) {
    auto_ok(
        core,
        tenant,
        &format!(
            "CREATE TABLE {table} (id BIGINT PRIMARY KEY, n INTEGER GENERATED BY DEFAULT AS IDENTITY, v INTEGER)"
        ),
    );
}

fn ins_identity(core: &EngineCore, tenant: &str, table: &str, id: i64) {
    auto_ok(
        core,
        tenant,
        &format!(
            "INSERT INTO {table} (id, v) VALUES ({id}, 0) USING OPERATION_ID '{tenant}-{table}-{id}'"
        ),
    );
}

/// 既存列の IDENTITY の追加・変更・削除は Tx 内でも固定文言の `0A000`。列・暗黙 SEQUENCE・採番は変わらない。
/// 拒否の後の Tx は中断状態（`25P02`）になり、`ROLLBACK` で抜ける。
// intentional: docs/design/explicit-transaction.md, docs/design/sequence-namespace-and-ledger.md
#[test]
fn existing_column_identity_changes_are_rejected_in_tx_with_nothing_changed() {
    let (core, _g) = new_core("sql3712-identity-change");
    seed_identity_table(&core, "alice", "i");
    ins_identity(&core, "alice", "i", 1);
    for form in IDENTITY_CHANGE_FORMS {
        let sql = form.replace("{t}", "i");
        let mut session = ddl_session();
        let mut txn = core.new_session_transaction();
        begin(&core, &mut session, &mut txn);
        assert_eq!(
            tx_code(&core, &mut session, &mut txn, &sql),
            "0A000",
            "{sql}"
        );
        assert_eq!(
            tx_code(&core, &mut session, &mut txn, "SELECT 1"),
            "25P02",
            "{sql}"
        );
        tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
        assert!(seq_present(&core, "i_n_seq"), "{sql}");
    }
    ins_identity(&core, "alice", "i", 2);
    assert_eq!(column_of(&core, "alice", "i", "n"), vec![1, 2]);
}

/// SCHEMA 配下の表でも同じ。
// intentional: docs/design/explicit-transaction.md, docs/design/sequence-namespace-and-ledger.md
#[test]
fn existing_column_identity_changes_are_rejected_in_tx_for_a_table_in_a_schema() {
    let (core, _g) = new_core("sql3712-identity-schema");
    auto_ok(&core, "alice", "CREATE SCHEMA s");
    seed_identity_table(&core, "alice", "s.i");
    for form in [IDENTITY_CHANGE_FORMS[0], IDENTITY_CHANGE_FORMS[2]] {
        let sql = form.replace("{t}", "s.i");
        let mut session = ddl_session();
        let mut txn = core.new_session_transaction();
        begin(&core, &mut session, &mut txn);
        assert_eq!(
            tx_code(&core, &mut session, &mut txn, &sql),
            "0A000",
            "{sql}"
        );
        tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    }
}

/// 構文段の拒否なので、表の有無で応答の SQLSTATE・文言は変わらない。他テナントだけが持つ SCHEMA は、
/// 誰も持たない SCHEMA と同じ SQLSTATE になる（存在の判別手段にならない）。
// intentional: docs/design/explicit-transaction.md, docs/design/sequence-namespace-and-ledger.md
#[test]
fn identity_change_rejection_does_not_reveal_whether_a_table_exists() {
    let (core, _g) = new_core("sql3712-identity-tenant");
    seed_identity_table(&core, "alice", "i");
    auto_ok(&core, "bob", "CREATE SCHEMA bobs");
    seed_identity_table(&core, "bob", "bobs.bi");
    let respond = |table: &str| {
        let sql = IDENTITY_CHANGE_FORMS[1].replace("{t}", table);
        let mut session = ddl_session();
        let mut txn = core.new_session_transaction();
        begin(&core, &mut session, &mut txn);
        let e = tx(&core, &mut session, &mut txn, &sql).expect_err("rejected");
        tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
        (e.wire_code(), format!("{e:?}"))
    };
    let existing = respond("i");
    assert_eq!(existing.0, "0A000");
    assert_eq!(existing, respond("ghost"));
    // 他テナントだけが持つ SCHEMA は、誰も持たない SCHEMA と同じ SQLSTATE（文言は自分が書いた名前だけ）。
    assert_eq!(respond("bobs.bi").0, "3F000");
    assert_eq!(respond("nobody.bi").0, "3F000");
}

// ---------------------------------------------------------------------------
// 失敗の種類 × savepoint の位置 × 終わり方の matrix
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq)]
enum Failure {
    /// 確認回数 `n` で期限切れを発火させる（`57014`）。`n` が確認点の総数以上なら発火せず成功する。
    Deadline(u32),
    /// 部分的な埋め戻しの後に NO CYCLE の上限へ達する（`2200H`）。
    Exhausted,
    /// 書き込み前の失敗（重複列。`42701`）。
    DuplicateColumn,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Sp {
    None,
    Before,
    After,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum End {
    Commit,
    Rollback,
    RollbackTo,
}

const ADD_N: &str = "ALTER TABLE t ADD COLUMN n SERIAL";

/// 1 ケースを実行し、期限切れの軸では発火した確認点の名前（発火せず成功なら `None`）を返す。
/// `recreate` が真なら（`ROLLBACK TO` の終わり方だけ）復帰後に同じ文を作り直して `COMMIT` し、名前の残骸が
/// 無いことも確かめる。
fn run_case(failure: Failure, sp: Sp, end: End, recreate: bool) -> Option<&'static str> {
    let label = format!("sql3605-matrix-{failure:?}-{sp:?}-{end:?}-{recreate}");
    let (core, _g) = new_core(&label.replace(['(', ')'], ""));
    seed(&core);
    if sp == Sp::After {
        seed_table(&core, "w");
    }
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    if sp == Sp::After {
        tx_ok(
            &core,
            &mut session,
            &mut txn,
            "ALTER TABLE w ADD COLUMN k SERIAL",
        );
    }
    if sp != Sp::None {
        tx_ok(&core, &mut session, &mut txn, "SAVEPOINT sp");
    }
    let add = match failure {
        Failure::Deadline(_) => ADD_N,
        Failure::Exhausted => {
            "ALTER TABLE t ADD COLUMN n INTEGER GENERATED BY DEFAULT AS IDENTITY (MAXVALUE 2)"
        }
        Failure::DuplicateColumn => "ALTER TABLE t ADD COLUMN body SERIAL",
    };
    let (first, site) = {
        let _p = match failure {
            Failure::Deadline(n) => Some(install_fire_after_checks_counting_immediate(n)),
            _ => None,
        };
        let r = tx(&core, &mut session, &mut txn, add);
        // ガードを drop する前に読む（drop で導入前の記録へ戻る）。
        (r, probe_fired_site())
    };
    let label = format!("{label} site={site:?}");
    let failed = first.is_err();
    match (&failure, &first) {
        (Failure::Deadline(_), Err(e)) => {
            assert!(site.is_some(), "{label}: a failure needs a fired site");
            assert_eq!(e.wire_code(), "57014", "{label}");
        }
        (Failure::Deadline(_), Ok(_)) => assert_eq!(site, None, "{label}"),
        (Failure::Exhausted, Err(e)) => assert_eq!(e.wire_code(), "2200H", "{label}"),
        (Failure::DuplicateColumn, Err(e)) => assert_eq!(e.wire_code(), "42701", "{label}"),
        (_, Ok(_)) => panic!("{label}: the statement must fail"),
    }
    assert_eq!(
        txn.status(),
        if failed {
            TransactionStatus::Failed
        } else {
            TransactionStatus::InTransaction
        },
        "{label}"
    );

    // `committed_n`: t.n が確定する、`keeps_w`: 先行表 w の列が確定する。
    let (committed_n, keeps_w) = match end {
        End::Commit if failed => {
            assert_eq!(
                tx_code(&core, &mut session, &mut txn, "COMMIT"),
                "25P02",
                "{label}"
            );
            assert_eq!(txn.status(), TransactionStatus::Failed, "{label}");
            tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
            (false, false)
        }
        End::Commit => {
            tx_ok(&core, &mut session, &mut txn, "COMMIT");
            (true, sp == Sp::After)
        }
        End::Rollback => {
            tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
            (false, false)
        }
        End::RollbackTo if sp == Sp::None => {
            assert!(
                tx(&core, &mut session, &mut txn, "ROLLBACK TO sp").is_err(),
                "{label}"
            );
            assert_eq!(txn.status(), TransactionStatus::Failed, "{label}");
            tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
            (false, false)
        }
        End::RollbackTo => {
            tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO sp");
            assert_eq!(txn.status(), TransactionStatus::InTransaction, "{label}");
            if recreate {
                // 復帰後に同じ文を作り直せる（途中まで積んだ暗黙 SEQUENCE の名前が残っていれば `seq1` が付く）。
                tx_ok(&core, &mut session, &mut txn, ADD_N);
                tx_ok(&core, &mut session, &mut txn, "COMMIT");
                assert!(!seq_present(&core, "t_n_seq1"), "{label}: leftover seq1");
                (true, sp == Sp::After)
            } else {
                tx_ok(&core, &mut session, &mut txn, "COMMIT");
                (false, sp == Sp::After)
            }
        }
    };
    assert_eq!(txn.status(), TransactionStatus::Idle, "{label}");
    assert_eq!(column_present(&core, "t", "n"), committed_n, "{label}: t.n");
    assert_eq!(seq_present(&core, "t_n_seq"), committed_n, "{label}: seq");
    assert!(!seq_present(&core, "t_body_seq"), "{label}");
    if committed_n {
        // 部分的な埋め戻しの痕跡（状態行）が残らず、START から連続して採番されている。
        assert_eq!(
            column_of(&core, "alice", "t", "n"),
            vec![1, 2, 3],
            "{label}"
        );
        assert_eq!(column_of(&core, "bob", "t", "n"), vec![1, 2], "{label}");
        ins_as(&core, "alice", "t", 4);
        assert_eq!(
            column_of(&core, "alice", "t", "n"),
            vec![1, 2, 3, 4],
            "{label}"
        );
    } else {
        assert_eq!(
            column_of(&core, "alice", "t", "id"),
            vec![1, 2, 3],
            "{label}"
        );
    }
    if sp == Sp::After {
        assert_eq!(column_present(&core, "w", "k"), keeps_w, "{label}: w.k");
        assert_eq!(seq_present(&core, "w_k_seq"), keeps_w, "{label}: w seq");
    }
    site
}

/// 掃引の上限（確認点の総数は数十個。届かなければ確認点が際限なく増えた不具合として落とす）。
const MAX_SWEEP: u32 = 1024;

/// `n` を 0 から増やし、発火した確認点の名前を順に集める。発火せず成功した最初の `n`（確認点の総数）で終わる。
fn sweep_deadline(sp: Sp, end: End) -> Vec<&'static str> {
    let mut sites = Vec::new();
    for n in 0..MAX_SWEEP {
        match run_case(Failure::Deadline(n), sp, end, false) {
            Some(site) => sites.push(site),
            None => return sites,
        }
    }
    panic!("{sp:?}/{end:?}: the sweep did not terminate within {MAX_SWEEP} checks");
}

#[test]
fn midway_add_column_failure_matrix_is_consistent_for_every_combination() {
    for failure in [Failure::Exhausted, Failure::DuplicateColumn] {
        for sp in [Sp::None, Sp::Before, Sp::After] {
            for end in [End::Commit, End::Rollback, End::RollbackTo] {
                assert_eq!(run_case(failure, sp, end, false), None);
            }
        }
    }
    // 部分的な埋め戻しの後の失敗でも、復帰後の再 ADD は START から採番する。
    for sp in [Sp::Before, Sp::After] {
        assert_eq!(
            run_case(Failure::Exhausted, sp, End::RollbackTo, true),
            None
        );
    }
    // 期限なし相当（確認点の総数より十分大きい `n`）は必ず成功し、発火位置は無い。
    for sp in [Sp::None, Sp::Before, Sp::After] {
        for end in [End::Commit, End::Rollback, End::RollbackTo] {
            assert_eq!(run_case(Failure::Deadline(u32::MAX), sp, end, false), None);
        }
    }
    for sp in [Sp::None, Sp::Before, Sp::After] {
        let sites = sweep_deadline(sp, End::Commit);
        // 発火位置は終わり方に依存しない（決定性）。
        for end in [End::Rollback, End::RollbackTo] {
            assert_eq!(sweep_deadline(sp, end), sites, "{sp:?}/{end:?}");
        }
        // 名前付きの確認点は設計どおりの順で届く。確認点を消す・付け替えるとここが変わる。
        let mut named: Vec<&str> = sites
            .iter()
            .copied()
            .filter(|s| {
                [
                    "add_column_sequence",
                    "name_candidates",
                    "add_column_backfill",
                    "add_column_owner",
                    "add_column_final",
                ]
                .contains(s)
            })
            .collect();
        named.dedup();
        assert_eq!(
            named,
            [
                "add_column_sequence",
                "name_candidates",
                "add_column_backfill",
                "add_column_owner",
                "add_column_final"
            ],
            "{sp:?}: all sites {sites:?}"
        );
        // 部分書き込みの後（埋め戻しの途中・所有者の設定前・最後の確認点）の中断を、復帰後の同じ文の
        // 再実行まで含めて確かめる（`Sp::None` は `ROLLBACK TO` が拒否されるため対象外）。
        if sp != Sp::None {
            for name in [
                "add_column_backfill",
                "add_column_owner",
                "add_column_final",
            ] {
                let n = sites.iter().position(|s| *s == name).expect("site reached");
                let site = run_case(
                    Failure::Deadline(u32::try_from(n).expect("small")),
                    sp,
                    End::RollbackTo,
                    true,
                );
                assert_eq!(site, Some(name), "{sp:?}: n={n}");
            }
        }
    }
}
