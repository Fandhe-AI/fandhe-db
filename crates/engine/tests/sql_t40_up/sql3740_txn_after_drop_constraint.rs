//! 明示トランザクションで `ALTER TABLE ... DROP CONSTRAINT` を積んだ後の参照（Issue #3740。SQL-80 のポインタ。
//! 設計記録: `docs/design/explicit-transaction.md`）の結合テスト。
//!
//! `EngineCore::execute_sql_in_txn`（明示 Tx の production 入口）で、制約の削除が表・列・ビューの名前も
//! ACL・ポリシー・トリガの対応先も変えないため、後続の非 DDL 文が write txn／重ね見のスキーマで受理されること、
//! 外した制約は効かず残る制約は効くこと、`ROLLBACK TO`・`ROLLBACK` で制約が復元すること、他テナントの行が
//! 判定に現れないことを固定する。RENAME との併用は従来どおり `0A000`（受け皿 #3693）。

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

fn auto(core: &EngineCore, tenant: &str, sql: &str) {
    core.execute_sql_in_session(&ctx(tenant), &mut ddl_session(), sql)
        .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
}

fn auto_code(core: &EngineCore, tenant: &str, sql: &str) -> &'static str {
    core.execute_sql_in_session(&ctx(tenant), &mut ddl_session(), sql)
        .expect_err(sql)
        .wire_code()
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

fn query_len(out: SqlOutcome) -> usize {
    match out {
        SqlOutcome::Query(r) => r.rows.len(),
        other => panic!("expected Query, got {other:?}"),
    }
}

/// 別セッション（autocommit）の SELECT の行数。`Err` は `wire_code`。
fn rows(core: &EngineCore, tenant: &str, sql: &str) -> Result<usize, &'static str> {
    match core.execute_sql_in_session(&ctx(tenant), &mut SessionState::default(), sql) {
        Ok(out) => Ok(query_len(out)),
        Err(e) => Err(e.wire_code()),
    }
}

/// `t(id PK, code UNIQUE `t_code`, n CHECK `t_ck` (n >= 0))` に 2 行。
fn setup(label: &str) -> (EngineCore, CleanupGuard) {
    let (core, guard) = new_core(label);
    auto(
        &core,
        "alice",
        "CREATE TABLE t (id BIGINT PRIMARY KEY, code TEXT, n INTEGER)",
    );
    auto(
        &core,
        "alice",
        "ALTER TABLE t ADD CONSTRAINT t_code UNIQUE (code)",
    );
    auto(
        &core,
        "alice",
        "ALTER TABLE t ADD CONSTRAINT t_ck CHECK (n >= 0)",
    );
    for i in 1..=2 {
        auto(
            &core,
            "alice",
            &format!(
                "INSERT INTO t (id, code, n) VALUES ({i}, 'c{i}', {i}) USING OPERATION_ID 'op-{i}'"
            ),
        );
    }
    (core, guard)
}

fn begin(core: &EngineCore) -> (SessionState, SessionTransaction<'_>) {
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    tx_ok(core, &mut session, &mut txn, "BEGIN");
    (session, txn)
}

#[test]
fn dml_and_select_after_drop_constraint_are_accepted() {
    let (core, _g) = setup("sql3740-accept");
    let (mut s, mut t) = begin(&core);
    tx_ok(&core, &mut s, &mut t, "ALTER TABLE t DROP CONSTRAINT t_ck");
    // 外した CHECK に反する INSERT・UPDATE が通る。
    tx_ok(
        &core,
        &mut s,
        &mut t,
        "INSERT INTO t (id, code, n) VALUES (3, 'c3', -1) USING OPERATION_ID 'x-3'",
    );
    tx_ok(
        &core,
        &mut s,
        &mut t,
        "UPDATE t SET n = -5 WHERE id = 1 USING OPERATION_ID 'x-u'",
    );
    assert_eq!(
        query_len(tx_ok(&core, &mut s, &mut t, "SELECT id FROM t WHERE n < 0")),
        2
    );
    tx_ok(
        &core,
        &mut s,
        &mut t,
        "DELETE FROM t WHERE id = 2 USING OPERATION_ID 'x-d'",
    );
    assert_eq!(
        query_len(tx_ok(&core, &mut s, &mut t, "SELECT id FROM t")),
        2
    );
    tx_ok(&core, &mut s, &mut t, "TRUNCATE t");
    assert_eq!(
        query_len(tx_ok(&core, &mut s, &mut t, "SELECT id FROM t")),
        0
    );
    tx_ok(&core, &mut s, &mut t, "COMMIT");
    assert_eq!(t.status(), TransactionStatus::Idle);
    // COMMIT 後も CHECK は外れたまま、UNIQUE は残る。
    auto(
        &core,
        "alice",
        "INSERT INTO t (id, code, n) VALUES (9, 'z', -1) USING OPERATION_ID 'a-9'",
    );
    assert_eq!(
        auto_code(
            &core,
            "alice",
            "INSERT INTO t (id, code, n) VALUES (10, 'z', 1) USING OPERATION_ID 'a-10'"
        ),
        "23505"
    );
}

#[test]
fn dropped_unique_allows_duplicates_and_remaining_constraints_still_hold() {
    let (core, _g) = setup("sql3740-unique");
    let (mut s, mut t) = begin(&core);
    tx_ok(
        &core,
        &mut s,
        &mut t,
        "ALTER TABLE t DROP CONSTRAINT t_code",
    );
    tx_ok(
        &core,
        &mut s,
        &mut t,
        "INSERT INTO t (id, code, n) VALUES (3, 'c1', 3) USING OPERATION_ID 'x-3'",
    );
    // 残る CHECK は効く。失敗した Tx は Failed。
    assert_eq!(
        tx_code(
            &core,
            &mut s,
            &mut t,
            "INSERT INTO t (id, code, n) VALUES (4, 'c4', -1) USING OPERATION_ID 'x-4'"
        ),
        "23514"
    );
    assert_eq!(t.status(), TransactionStatus::Failed);
    tx_ok(&core, &mut s, &mut t, "ROLLBACK");
    // ROLLBACK 後は UNIQUE が復元している。
    assert_eq!(
        auto_code(
            &core,
            "alice",
            "INSERT INTO t (id, code, n) VALUES (3, 'c1', 3) USING OPERATION_ID 'y-3'"
        ),
        "23505"
    );
}

#[test]
fn rollback_to_savepoint_restores_unique_after_duplicate_written() {
    let (core, _g) = setup("sql3740-savepoint");
    let (mut s, mut t) = begin(&core);
    tx_ok(&core, &mut s, &mut t, "SAVEPOINT s0");
    tx_ok(
        &core,
        &mut s,
        &mut t,
        "ALTER TABLE t DROP CONSTRAINT t_code",
    );
    tx_ok(
        &core,
        &mut s,
        &mut t,
        "INSERT INTO t (id, code, n) VALUES (3, 'c1', 3) USING OPERATION_ID 'x-3'",
    );
    tx_ok(&core, &mut s, &mut t, "ROLLBACK TO SAVEPOINT s0");
    assert_eq!(
        query_len(tx_ok(&core, &mut s, &mut t, "SELECT id FROM t")),
        2
    );
    // UNIQUE が Tx 内でも復元している。
    assert_eq!(
        tx_code(
            &core,
            &mut s,
            &mut t,
            "INSERT INTO t (id, code, n) VALUES (3, 'c1', 3) USING OPERATION_ID 'x-5'"
        ),
        "23505"
    );
    tx_ok(&core, &mut s, &mut t, "ROLLBACK");
    assert_eq!(rows(&core, "alice", "SELECT id FROM t"), Ok(2));
}

#[test]
fn re_adding_constraint_detects_duplicates_written_while_dropped() {
    let (core, _g) = setup("sql3740-readd");
    let (mut s, mut t) = begin(&core);
    tx_ok(
        &core,
        &mut s,
        &mut t,
        "ALTER TABLE t DROP CONSTRAINT t_code",
    );
    tx_ok(
        &core,
        &mut s,
        &mut t,
        "INSERT INTO t (id, code, n) VALUES (3, 'c1', 3) USING OPERATION_ID 'x-3'",
    );
    // 古い索引を信じず、足し直しの検査が重複を見つける。
    assert_eq!(
        tx_code(
            &core,
            &mut s,
            &mut t,
            "ALTER TABLE t ADD CONSTRAINT t_code UNIQUE (code)"
        ),
        "23505"
    );
    tx_ok(&core, &mut s, &mut t, "ROLLBACK");
}

/// tracked: #3693
#[test]
fn dropped_constraint_name_is_not_a_relation_and_if_exists_is_unsupported() {
    let (core, _g) = setup("sql3740-name");
    let (mut s, mut t) = begin(&core);
    tx_ok(&core, &mut s, &mut t, "ALTER TABLE t DROP CONSTRAINT t_ck");
    assert_eq!(
        tx_code(&core, &mut s, &mut t, "SELECT id FROM t_ck"),
        "42P01"
    );
    tx_ok(&core, &mut s, &mut t, "ROLLBACK");
    let (mut s, mut t) = begin(&core);
    assert_eq!(
        tx_code(
            &core,
            &mut s,
            &mut t,
            "ALTER TABLE t DROP CONSTRAINT IF EXISTS nope"
        ),
        "42601"
    );
    tx_ok(&core, &mut s, &mut t, "ROLLBACK");
}

#[test]
fn missing_constraint_failure_leaves_no_ddl_mark_after_rollback_to() {
    let (core, _g) = setup("sql3740-missing");
    let (mut s, mut t) = begin(&core);
    tx_ok(&core, &mut s, &mut t, "SAVEPOINT s0");
    assert_eq!(
        tx_code(&core, &mut s, &mut t, "ALTER TABLE t DROP CONSTRAINT nope"),
        "42704"
    );
    tx_ok(&core, &mut s, &mut t, "ROLLBACK TO SAVEPOINT s0");
    assert_eq!(
        query_len(tx_ok(&core, &mut s, &mut t, "SELECT id FROM t")),
        2
    );
    tx_ok(&core, &mut s, &mut t, "COMMIT");
}

/// tracked: #3693
#[test]
fn drop_constraint_combined_with_rename_stays_rejected() {
    let (core, _g) = setup("sql3740-rename");
    for ddls in [
        [
            "ALTER TABLE t DROP CONSTRAINT t_ck",
            "ALTER TABLE t RENAME TO t2",
        ],
        [
            "ALTER TABLE t RENAME TO t2",
            "ALTER TABLE t2 DROP CONSTRAINT t_ck",
        ],
    ] {
        let (mut s, mut t) = begin(&core);
        for d in ddls {
            tx_ok(&core, &mut s, &mut t, d);
        }
        assert_eq!(
            tx_code(&core, &mut s, &mut t, "SELECT id FROM t2"),
            "0A000",
            "{ddls:?}"
        );
        tx_ok(&core, &mut s, &mut t, "ROLLBACK");
    }
}

#[test]
fn drop_constraint_does_not_leak_or_touch_other_tenants() {
    let (core, _g) = setup("sql3740-tenant");
    // 表カタログは共有で行だけがテナント別。bob は同じキー・同じ code の行を持つ。
    auto(
        &core,
        "bob",
        "INSERT INTO t (id, code, n) VALUES (1, 'c1', 1) USING OPERATION_ID 'b-1'",
    );
    let (mut s, mut t) = begin(&core);
    tx_ok(&core, &mut s, &mut t, "ALTER TABLE t DROP CONSTRAINT t_ck");
    // alice の件数は bob の行に影響されず、未コミットの内容は他テナントから見えない。
    assert_eq!(
        query_len(tx_ok(&core, &mut s, &mut t, "SELECT id FROM t")),
        2
    );
    tx_ok(
        &core,
        &mut s,
        &mut t,
        "INSERT INTO t (id, code, n) VALUES (3, 'c3', -1) USING OPERATION_ID 'x-3'",
    );
    assert_eq!(rows(&core, "bob", "SELECT id FROM t"), Ok(1));
    assert_eq!(rows(&core, "alice", "SELECT id FROM t"), Ok(2));
    tx_ok(&core, &mut s, &mut t, "COMMIT");
    assert_eq!(rows(&core, "alice", "SELECT id FROM t"), Ok(3));
    assert_eq!(rows(&core, "bob", "SELECT id FROM t"), Ok(1));
}
