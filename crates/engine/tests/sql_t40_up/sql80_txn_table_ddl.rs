//! 明示トランザクション内の表・索引の DDL（SQL-80・SQL-31・SQL-23・TABLE-22・TASK-349 のポインタ、
//! Issue #3313。設計記録: `docs/design/explicit-transaction.md`「明示トランザクション内の DDL の方式」）の
//! 結合テスト。
//!
//! `EngineCore::execute_sql_in_txn`（明示 Tx の production 入口）で、`CREATE TABLE`・`ALTER TABLE` の一部・
//! `DROP TABLE`・`CREATE INDEX`・`DROP INDEX` を共有 write txn へ積み、COMMIT で原子的に確定し、
//! ROLLBACK・失敗では痕跡を残さないことを固定する。DDL 後に実行できる文は暫定の許可リストに限り、
//! それ以外は `0A000` で fail-closed になる（受け皿は #3533。権限の再判定等）。拡張クエリの Parse／Bind／Execute は
//! Issue #3551 で受理した（`sql3551_txn_extended_after_ddl.rs`）。
//! `UPDATE`・`DELETE`・`TRUNCATE` は Issue #3546 で受理した（束縛・実行とも共有 write txn の表スキーマを読む）。
//! `INSERT ... SELECT`・`ON CONFLICT ON CONSTRAINT`・ファイル形の `INSERT` は Issue #3548 で受理した
//! （挿入先スキーマ・内側 SELECT の結果列・索引名の判定を共有 write txn から読み、DDL を積んでいない Tx と
//! 同じ結果・SQLSTATE になることを固定する。内側が結線外の形のときは 0A000 のまま）。
//! `sql31_transaction.rs` と同じ流儀（実 `Storage` ＋ `CpuScalarProvider`、`unique_db_path`／`CleanupGuard`）。

use engine::core::EngineCore;
use engine::embedding::HashingEmbedder;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::allowlist::SqlSurfaceError;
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
        EngineCore::from_storage(storage, Box::new(CpuScalarProvider)),
        CleanupGuard(path),
    )
}

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

/// DDL 権限を持つセッション（`--ddl-allowed-users` 相当）。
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

/// 別セッション（autocommit）からの SELECT。`Ok(行数)`／`Err(wire_code)`。
fn read_rows(core: &EngineCore, tenant: &str, sql: &str) -> Result<usize, &'static str> {
    match core.execute_sql_in_session(&ctx(tenant), &mut SessionState::default(), sql) {
        Ok(SqlOutcome::Query(result)) => Ok(result.rows.len()),
        Ok(other) => panic!("expected Query, got {other:?}"),
        Err(e) => Err(e.wire_code()),
    }
}

fn tx_rows<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> usize {
    match tx_ok(core, session, txn, sql) {
        SqlOutcome::Query(result) => result.rows.len(),
        other => panic!("expected Query, got {other:?}"),
    }
}

fn begin<'a>(core: &'a EngineCore, session: &mut SessionState, txn: &mut SessionTransaction<'a>) {
    assert_eq!(tx_ok(core, session, txn, "BEGIN"), SqlOutcome::Begin);
}

fn insert(id: u64, body: &str) -> String {
    format!("INSERT INTO t (id, body) VALUES ({id}, '{body}') USING OPERATION_ID 'op-{id}-{body}'")
}

const CREATE_T: &str = "CREATE TABLE t (id BIGINT PRIMARY KEY, body TEXT)";

#[test]
fn create_insert_select_commit_persists_atomically() {
    let (core, _guard) = new_core("sql80-create-commit");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, CREATE_T);
    tx_ok(&core, &mut session, &mut txn, &insert(1, "a"));
    assert_eq!(
        tx_rows(&core, &mut session, &mut txn, "SELECT id, body FROM t"),
        1
    );
    // COMMIT 前は別セッション（別テナントを含む）から表の存在も見えない（存在しない表と同じ結果）。
    assert_eq!(read_rows(&core, "alice", "SELECT id FROM t"), Err("42P01"));
    assert_eq!(read_rows(&core, "bob", "SELECT id FROM t"), Err("42P01"));
    assert_eq!(
        tx_ok(&core, &mut session, &mut txn, "COMMIT"),
        SqlOutcome::Commit
    );
    assert_eq!(txn.status(), TransactionStatus::Idle);
    assert_eq!(read_rows(&core, "alice", "SELECT id FROM t"), Ok(1));
    // RLS: 別テナントには自分の行しか見えない（表は共有・行は不可視）。
    assert_eq!(read_rows(&core, "bob", "SELECT id FROM t"), Ok(0));
}

#[test]
fn rollback_leaves_no_table_rows_or_catalog_residue() {
    let (core, _guard) = new_core("sql80-create-rollback");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, CREATE_T);
    tx_ok(&core, &mut session, &mut txn, &insert(1, "a"));
    assert_eq!(
        tx_ok(&core, &mut session, &mut txn, "ROLLBACK"),
        SqlOutcome::Rollback
    );
    assert_eq!(read_rows(&core, "alice", "SELECT id FROM t"), Err("42P01"));
    // 同名の再作成が通る（カタログに残骸が無い）。別スキーマで作り直しても前の世代に引きずられない。
    core.execute_sql_in_session(
        &ctx("alice"),
        &mut session,
        "CREATE TABLE t (id BIGINT PRIMARY KEY, other INTEGER)",
    )
    .expect("recreate after rollback");
    assert_eq!(read_rows(&core, "alice", "SELECT other FROM t"), Ok(0));
    assert_eq!(
        read_rows(&core, "alice", "SELECT body FROM t"),
        Err("42703")
    );
}

#[test]
fn ddl_only_transaction_persists_on_commit() {
    let (core, _guard) = new_core("sql80-ddl-only");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, CREATE_T);
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(read_rows(&core, "alice", "SELECT id FROM t"), Ok(0));
}

#[test]
fn alter_add_column_then_insert_and_select_use_the_new_schema() {
    let (core, _guard) = new_core("sql80-add-column");
    let mut session = ddl_session();
    core.execute_sql_in_session(&ctx("alice"), &mut session, CREATE_T)
        .expect("create");
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER TABLE t ADD COLUMN note TEXT",
    );
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "INSERT INTO t (id, body, note) VALUES (1, 'a', 'n') USING OPERATION_ID 'op-note'",
    );
    assert_eq!(
        tx_rows(&core, &mut session, &mut txn, "SELECT note FROM t"),
        1
    );
    // 確定前の別セッションは古いスキーマのまま。
    assert_eq!(
        read_rows(&core, "alice", "SELECT note FROM t"),
        Err("42703")
    );
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(read_rows(&core, "alice", "SELECT note FROM t"), Ok(1));
}

#[test]
fn alter_then_rollback_restores_the_committed_schema() {
    let (core, _guard) = new_core("sql80-add-column-rollback");
    let mut session = ddl_session();
    core.execute_sql_in_session(&ctx("alice"), &mut session, CREATE_T)
        .expect("create");
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER TABLE t ADD COLUMN note TEXT",
    );
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    assert_eq!(
        read_rows(&core, "alice", "SELECT note FROM t"),
        Err("42703")
    );
}

#[test]
fn drop_table_commits_and_rolls_back_with_rows() {
    let (core, _guard) = new_core("sql80-drop");
    let mut session = ddl_session();
    core.execute_sql_in_session(&ctx("alice"), &mut session, CREATE_T)
        .expect("create");
    core.execute_sql_in_session(&ctx("alice"), &mut session, &insert(1, "a"))
        .expect("seed");
    // ROLLBACK: 行ごと戻る。
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "DROP TABLE t");
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    assert_eq!(read_rows(&core, "alice", "SELECT id FROM t"), Ok(1));
    // COMMIT: 表が消える。
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "DROP TABLE t");
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(read_rows(&core, "alice", "SELECT id FROM t"), Err("42P01"));
}

#[test]
fn create_then_drop_in_one_transaction_leaves_nothing() {
    let (core, _guard) = new_core("sql80-create-drop");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, CREATE_T);
    tx_ok(&core, &mut session, &mut txn, &insert(1, "a"));
    tx_ok(&core, &mut session, &mut txn, "DROP TABLE t");
    // 遅延 FK 検査の対象から外れ、COMMIT が成功する。
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(read_rows(&core, "alice", "SELECT id FROM t"), Err("42P01"));
}

#[test]
fn unique_index_is_enforced_in_the_transaction_and_vanishes_on_rollback() {
    let (core, _guard) = new_core("sql80-unique-index");
    let mut session = ddl_session();
    core.execute_sql_in_session(&ctx("alice"), &mut session, CREATE_T)
        .expect("create");
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE UNIQUE INDEX t_body_u ON t (body)",
    );
    tx_ok(&core, &mut session, &mut txn, &insert(1, "a"));
    assert_eq!(
        tx_code(&core, &mut session, &mut txn, &insert(2, "a")),
        "23505"
    );
    assert_eq!(txn.status(), TransactionStatus::Failed);
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    // 索引は残らない（重複した値の INSERT が通る）。
    core.execute_sql_in_session(&ctx("alice"), &mut session, &insert(1, "a"))
        .expect("first");
    core.execute_sql_in_session(&ctx("alice"), &mut session, &insert(2, "a"))
        .expect("duplicate is allowed without the index");
}

#[test]
fn drop_index_in_a_transaction_commits_and_rolls_back() {
    let (core, _guard) = new_core("sql80-drop-index");
    let mut session = ddl_session();
    for sql in [CREATE_T, "CREATE UNIQUE INDEX t_body_u ON t (body)"] {
        core.execute_sql_in_session(&ctx("alice"), &mut session, sql)
            .expect(sql);
    }
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "DROP INDEX t_body_u");
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    core.execute_sql_in_session(&ctx("alice"), &mut session, &insert(1, "a"))
        .expect("first");
    assert_eq!(
        core.execute_sql_in_session(&ctx("alice"), &mut session, &insert(2, "a"))
            .expect_err("index still enforced after rollback")
            .wire_code(),
        "23505"
    );
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "DROP INDEX t_body_u");
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    core.execute_sql_in_session(&ctx("alice"), &mut session, &insert(2, "a"))
        .expect("index dropped by commit");
}

#[test]
fn failed_ddl_fails_the_transaction_and_commit_persists_nothing() {
    let (core, _guard) = new_core("sql80-failed-ddl");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, CREATE_T);
    // 同名の再作成は `42P07`。Tx は `Failed`（DDL を積んだ Tx は復帰不可）。
    assert_eq!(tx_code(&core, &mut session, &mut txn, CREATE_T), "42P07");
    assert_eq!(txn.status(), TransactionStatus::Failed);
    assert_eq!(tx_code(&core, &mut session, &mut txn, "COMMIT"), "25P02");
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    assert_eq!(read_rows(&core, "alice", "SELECT id FROM t"), Err("42P01"));
}

#[test]
fn ddl_in_a_read_only_transaction_is_rejected_without_side_effects() {
    let (core, _guard) = new_core("sql80-read-only");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut session, &mut txn, "BEGIN READ ONLY");
    assert_eq!(tx_code(&core, &mut session, &mut txn, CREATE_T), "25006");
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    assert_eq!(read_rows(&core, "alice", "SELECT id FROM t"), Err("42P01"));
}

#[test]
fn ddl_without_ddl_permission_is_42501_and_leaks_no_existence() {
    let (core, _guard) = new_core("sql80-permission");
    let mut allowed = ddl_session();
    core.execute_sql_in_session(&ctx("alice"), &mut allowed, CREATE_T)
        .expect("create");
    let mut session = SessionState::default();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    // 既存の表と存在しない表で結果が変わらない。
    assert_eq!(tx_code(&core, &mut session, &mut txn, CREATE_T), "42501");
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    begin(&core, &mut session, &mut txn);
    assert_eq!(
        tx_code(
            &core,
            &mut session,
            &mut txn,
            "CREATE TABLE other (id BIGINT PRIMARY KEY)"
        ),
        "42501"
    );
}

/// 結果の署名（種類・行数・`wire_code`）。DDL を積んだ Tx と積んでいない Tx の結果を比べるために使う
/// （値は比べない。行の中身は別に検査する）。
fn sig(r: Result<SqlOutcome, SqlSurfaceError>) -> String {
    match r {
        Ok(SqlOutcome::Insert(o)) => format!("insert:{}", o.rows_affected),
        Ok(SqlOutcome::Returning(r)) => {
            format!("returning:{}:{}", r.rows_affected, r.result.rows.len())
        }
        Ok(SqlOutcome::Query(q)) => format!("query:{}", q.rows.len()),
        Ok(other) => format!("ok:{other:?}"),
        Err(e) => format!("err:{}", e.wire_code()),
    }
}

/// `INSERT ... SELECT` の元表 `t`（id 1・2）を autocommit で作る。
fn seed_source_t(core: &EngineCore, session: &mut SessionState) {
    core.execute_sql_in_session(&ctx("alice"), session, CREATE_T)
        .expect("create t");
    for (id, body) in [(1, "a"), (2, "b")] {
        core.execute_sql_in_session(&ctx("alice"), session, &insert(id, body))
            .expect("seed t");
    }
}

/// `INSERT ... SELECT` の一連の文を流す。`pre == true` なら DDL を autocommit で先に済ませて Tx は DDL を積まず、
/// `false` なら同じ DDL を Tx の中で積む。どちらも同じ文を同じ順に流すので、署名は一致しなければならない。
fn run_insert_select_script(
    label: &str,
    pre: bool,
    finish: &str,
) -> (Vec<String>, EngineCore, CleanupGuard) {
    let (core, guard) = new_core(label);
    let mut session = ddl_session();
    seed_source_t(&core, &mut session);
    let ddls = [
        "CREATE TABLE u (id BIGINT PRIMARY KEY, body TEXT, extra TEXT)",
        "ALTER TABLE t ADD COLUMN extra TEXT",
        "CREATE UNIQUE INDEX ui ON u (body)",
    ];
    if pre {
        for ddl in ddls {
            core.execute_sql_in_session(&ctx("alice"), &mut session, ddl)
                .expect("pre ddl");
        }
    }
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    if !pre {
        for ddl in ddls {
            tx_ok(&core, &mut session, &mut txn, ddl);
        }
    }
    let mut sigs = Vec::new();
    for sql in [
        // 列リスト付き（`extra` は省略）
        "INSERT INTO u (id, body) SELECT id, body FROM t",
        // 追加した列を元表から読み、挿入先の列にも書く。`ON CONFLICT (id) DO UPDATE` を併用する
        "UPDATE t SET extra = 'e' WHERE id = 1",
        "INSERT INTO u (id, body, extra) SELECT id, body, extra FROM t ON CONFLICT (id) DO UPDATE SET extra = EXCLUDED.extra",
        "SELECT id, body, extra FROM u",
        // 列リスト省略（宣言順）と RETURNING
        "INSERT INTO t (id, body, extra) VALUES (3, 'c', 'z')",
        "INSERT INTO u SELECT id, body, extra FROM t WHERE id = 3 RETURNING id, extra",
        // 元表を集計・結合した形
        "INSERT INTO u (id, body) SELECT id + 10, body FROM t WHERE id = 1 ON CONFLICT DO NOTHING",
    ] {
        sigs.push(sig(tx(&core, &mut session, &mut txn, sql)));
    }
    sigs.push(sig(tx(&core, &mut session, &mut txn, finish)));
    drop(txn);
    (sigs, core, guard)
}

#[test]
fn insert_select_after_ddl_commits_and_matches_a_non_ddl_txn() {
    let (with_ddl, core, _guard) =
        run_insert_select_script("sql80-ins-sel-commit-ddl", false, "COMMIT");
    let (without_ddl, _core2, _guard2) =
        run_insert_select_script("sql80-ins-sel-commit-pre", true, "COMMIT");
    assert_eq!(with_ddl, without_ddl);
    // 受理されている（各文が期待どおりの結果。先頭の 3 件は挿入）。
    assert_eq!(with_ddl[0], "insert:2");
    assert_eq!(with_ddl[2], "insert:2");
    assert_eq!(with_ddl[3], "query:2");
    assert_eq!(with_ddl[5], "returning:1:1");
    assert_eq!(with_ddl[7], "ok:Commit");
    // COMMIT 後は別セッションから確定した行が見え、別テナントには見えない。
    assert_eq!(read_rows(&core, "alice", "SELECT id FROM u"), Ok(3));
    assert_eq!(read_rows(&core, "bob", "SELECT id FROM u"), Ok(0));
}

#[test]
fn insert_select_after_ddl_rolls_back_every_trace() {
    let (with_ddl, core, _guard) =
        run_insert_select_script("sql80-ins-sel-rb-ddl", false, "ROLLBACK");
    let (without_ddl, core2, _guard2) =
        run_insert_select_script("sql80-ins-sel-rb-pre", true, "ROLLBACK");
    assert_eq!(with_ddl, without_ddl);
    assert_eq!(with_ddl[0], "insert:2");
    // 表も行も残らない。DDL 済みの Tx では表自体が消え、積んでいない Tx では作成済みの表が空に戻る。
    assert_eq!(read_rows(&core, "alice", "SELECT id FROM u"), Err("42P01"));
    assert_eq!(read_rows(&core2, "alice", "SELECT id FROM u"), Ok(0));
    // 元表も ADD COLUMN と挿入が巻き戻り、確定済みの 2 行だけに戻る。
    assert_eq!(read_rows(&core, "alice", "SELECT id FROM t"), Ok(2));
}

#[test]
fn insert_select_unique_violation_after_ddl_matches_a_non_ddl_txn() {
    // 同じ Tx で作った一意索引が、`INSERT ... SELECT` の挿入にも効く（23505。Tx は Failed）。
    for pre in [false, true] {
        let (core, _guard) = new_core(&format!("sql80-ins-sel-unique-{pre}"));
        let mut session = ddl_session();
        seed_source_t(&core, &mut session);
        let ddls = [
            "CREATE TABLE u (id BIGINT PRIMARY KEY, body TEXT)",
            "CREATE UNIQUE INDEX ui ON u (body)",
        ];
        if pre {
            for ddl in ddls {
                core.execute_sql_in_session(&ctx("alice"), &mut session, ddl)
                    .expect("pre ddl");
            }
        }
        let mut txn = core.new_session_transaction();
        begin(&core, &mut session, &mut txn);
        if !pre {
            for ddl in ddls {
                tx_ok(&core, &mut session, &mut txn, ddl);
            }
        }
        tx_ok(
            &core,
            &mut session,
            &mut txn,
            "INSERT INTO u (id, body) SELECT id, body FROM t",
        );
        tx_ok(
            &core,
            &mut session,
            &mut txn,
            "INSERT INTO t (id, body) VALUES (9, 'a') USING OPERATION_ID 'op-9'",
        );
        assert_eq!(
            tx_code(
                &core,
                &mut session,
                &mut txn,
                "INSERT INTO u (id, body) SELECT id, body FROM t WHERE id = 9"
            ),
            "23505",
            "pre={pre}"
        );
        assert_eq!(txn.status(), TransactionStatus::Failed);
        tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    }
}

#[test]
fn insert_select_between_tables_created_in_the_same_txn() {
    // 元表も挿入先も同じ Tx で作った表（確定済みカタログには存在しない）。
    let (core, _guard) = new_core("sql80-ins-sel-both-new");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE TABLE w (id BIGINT PRIMARY KEY, body TEXT)",
    );
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE TABLE x (id BIGINT PRIMARY KEY, body TEXT)",
    );
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "INSERT INTO w (id, body) VALUES (1, 'a') USING OPERATION_ID 'w1'",
    );
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "INSERT INTO w (id, body) VALUES (2, 'b') USING OPERATION_ID 'w2'",
    );
    assert_eq!(
        sig(tx(
            &core,
            &mut session,
            &mut txn,
            "INSERT INTO x (id, body) SELECT id, body FROM w"
        )),
        "insert:2"
    );
    assert_eq!(
        tx_rows(&core, &mut session, &mut txn, "SELECT id FROM x"),
        2
    );
    // 存在しない元表・挿入先は DDL を積んでいない Tx と同じ `42P01`。
    assert_eq!(
        tx_code(
            &core,
            &mut session,
            &mut txn,
            "INSERT INTO x (id, body) SELECT id, body FROM missing"
        ),
        "42P01"
    );
    assert_eq!(txn.status(), TransactionStatus::Failed);
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    assert_eq!(read_rows(&core, "alice", "SELECT id FROM x"), Err("42P01"));
}

/// 同じ Tx の DDL（作成・追加した制約・一意索引）と、DDL を積んでいない Tx で、`ON CONFLICT ON CONSTRAINT` の
/// 名前の判定が一致することを確かめる。`pre == true` は DDL を autocommit で先に済ませる。
fn conflict_on_constraint_sig(
    pre: bool,
    constraint: &str,
    action: &str,
    select_form: bool,
) -> String {
    let (core, _guard) = new_core(&format!("sql80-conflict-{pre}-{constraint}-{select_form}"));
    let mut session = ddl_session();
    let ddls = [
        "CREATE TABLE v (id BIGINT PRIMARY KEY, k INTEGER, m INTEGER, n INTEGER, CONSTRAINT v_k_key UNIQUE (k))",
        "ALTER TABLE v ADD CONSTRAINT v_n_key UNIQUE (n)",
        "CREATE UNIQUE INDEX ui ON v (m)",
    ];
    // 元表（`INSERT ... SELECT` 形が読む）は autocommit で作っておく。
    core.execute_sql_in_session(
        &ctx("alice"),
        &mut session,
        "CREATE TABLE src (id BIGINT PRIMARY KEY, k INTEGER, m INTEGER, n INTEGER)",
    )
    .expect("create src");
    core.execute_sql_in_session(
        &ctx("alice"),
        &mut session,
        "INSERT INTO src (id, k, m, n) VALUES (1, 5, 6, 7) USING OPERATION_ID 'src-1'",
    )
    .expect("seed src");
    if pre {
        for ddl in ddls {
            core.execute_sql_in_session(&ctx("alice"), &mut session, ddl)
                .expect("pre ddl");
        }
    }
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    if !pre {
        for ddl in ddls {
            tx_ok(&core, &mut session, &mut txn, ddl);
        }
    }
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "INSERT INTO v (id, k, m, n) VALUES (1, 5, 6, 7) USING OPERATION_ID 'v-1'",
    );
    let sql = if select_form {
        format!("INSERT INTO v (id, k, m, n) SELECT id, k, m, n FROM src ON CONFLICT ON CONSTRAINT {constraint} {action}")
    } else {
        format!("INSERT INTO v (id, k, m, n) VALUES (1, 5, 6, 7) ON CONFLICT ON CONSTRAINT {constraint} {action}")
    };
    let result = sig(tx(&core, &mut session, &mut txn, &sql));
    let count = if result.starts_with("err:") {
        String::new()
    } else {
        format!(
            ",rows={}",
            tx_rows(&core, &mut session, &mut txn, "SELECT id FROM v")
        )
    };
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    format!("{result}{count}")
}

#[test]
fn conflict_on_constraint_after_ddl_matches_a_non_ddl_txn() {
    // (名前, 期待する署名)。制約名（PK・`CONSTRAINT .. UNIQUE`・`ALTER TABLE ADD CONSTRAINT`）は受理し、
    // `CREATE UNIQUE INDEX` 由来の名前・存在しない名前は 42704（SQL-49・INDEX-9 (3)）。
    for (name, action, expected_ok) in [
        ("v_pkey", "DO NOTHING", true),
        ("v_k_key", "DO NOTHING", true),
        ("v_n_key", "DO NOTHING", true),
        ("v_pkey", "DO UPDATE SET m = 60", true),
        ("ui", "DO NOTHING", false),
        ("ui", "DO UPDATE SET m = 60", false),
        ("no_such_name", "DO NOTHING", false),
    ] {
        for select_form in [false, true] {
            let with_ddl = conflict_on_constraint_sig(false, name, action, select_form);
            let without_ddl = conflict_on_constraint_sig(true, name, action, select_form);
            assert_eq!(
                with_ddl, without_ddl,
                "{name} {action} select={select_form}"
            );
            if expected_ok {
                assert!(
                    with_ddl.starts_with("insert:") || with_ddl.starts_with("ok:"),
                    "{name}: {with_ddl}"
                );
                assert!(with_ddl.ends_with("rows=1"), "{name}: {with_ddl}");
            } else {
                assert_eq!(
                    with_ddl, "err:42704",
                    "{name} {action} select={select_form}"
                );
            }
        }
    }
}

#[test]
fn conflict_on_constraint_failure_after_ddl_fails_the_transaction_and_commits_nothing() {
    let (core, _guard) = new_core("sql80-conflict-failed");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE TABLE v (id BIGINT PRIMARY KEY, m INTEGER)",
    );
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE UNIQUE INDEX ui ON v (m)",
    );
    assert_eq!(
        tx_code(
            &core,
            &mut session,
            &mut txn,
            "INSERT INTO v (id, m) VALUES (1, 1) ON CONFLICT ON CONSTRAINT ui DO NOTHING"
        ),
        "42704"
    );
    assert_eq!(txn.status(), TransactionStatus::Failed);
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    assert_eq!(read_rows(&core, "alice", "SELECT id FROM v"), Err("42P01"));
}

/// ファイル形 `INSERT` を試す表 `f`（疑似列 `id` を持つ従来方式。`execute_sql_in_session_legacy` で作る）。
const CREATE_F: &str = "CREATE TABLE f (embedding VECTOR(3), path TEXT, body TEXT)";

fn file_insert(path: &str, body: &str, op: &str) -> String {
    format!("INSERT INTO f (path, body) VALUES ('{path}', '{body}') USING OPERATION_ID '{op}'")
}

fn new_core_with_embedder(label: &str) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(label);
    let storage = Storage::open(&path).expect("open storage");
    (
        EngineCore::from_storage(storage, Box::new(CpuScalarProvider))
            .with_embedder(Box::new(HashingEmbedder::new(3).expect("valid dim"))),
        CleanupGuard(path),
    )
}

/// ファイル形 `INSERT` の一連の文。`pre == true` は DDL を autocommit で先に済ませる（Tx は DDL を積まない）。
fn run_file_form_script(
    label: &str,
    pre: bool,
    finish: &str,
) -> (Vec<String>, EngineCore, CleanupGuard) {
    let (core, guard) = new_core_with_embedder(label);
    let mut session = ddl_session();
    core.execute_sql_in_session_legacy(&ctx("alice"), &mut session, CREATE_F)
        .expect("create f");
    let ddls = [
        "ALTER TABLE f ADD COLUMN extra TEXT",
        "CREATE UNIQUE INDEX fi ON f (path, body)",
    ];
    if pre {
        for ddl in ddls {
            core.execute_sql_in_session_legacy(&ctx("alice"), &mut session, ddl)
                .expect("pre ddl");
        }
    }
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    if !pre {
        for ddl in ddls {
            tx_ok(&core, &mut session, &mut txn, ddl);
        }
    }
    let mut sigs = Vec::new();
    for sql in [
        file_insert("a.txt", "hello world", "op-f1"),
        // 同じ path の 2 回目は置換される（行数は増えない）。
        file_insert("a.txt", "goodbye world", "op-f2"),
        file_insert("b.txt", "other file", "op-f3"),
        "SELECT id FROM f".to_string(),
    ] {
        sigs.push(sig(tx(&core, &mut session, &mut txn, &sql)));
    }
    sigs.push(sig(tx(&core, &mut session, &mut txn, finish)));
    drop(txn);
    (sigs, core, guard)
}

#[test]
fn file_form_insert_after_ddl_matches_a_non_ddl_txn() {
    let (with_ddl, core, _guard) = run_file_form_script("sql80-file-commit-ddl", false, "COMMIT");
    let (without_ddl, _core2, _guard2) =
        run_file_form_script("sql80-file-commit-pre", true, "COMMIT");
    assert_eq!(with_ddl, without_ddl);
    assert!(with_ddl[0].starts_with("insert:"), "{with_ddl:?}");
    assert!(with_ddl[1].starts_with("insert:"), "{with_ddl:?}");
    assert_eq!(with_ddl[4], "ok:Commit");
    // 置換されるので、a.txt の旧チャンクは残らず b.txt と合わせた行だけが確定する。
    let committed = read_rows(&core, "alice", "SELECT id FROM f").expect("read f");
    assert!(committed >= 2, "{committed}");
    assert_eq!(read_rows(&core, "bob", "SELECT id FROM f"), Ok(0));
}

#[test]
fn file_form_insert_after_ddl_rolls_back_every_row() {
    let (with_ddl, core, _guard) = run_file_form_script("sql80-file-rb-ddl", false, "ROLLBACK");
    let (without_ddl, core2, _guard2) = run_file_form_script("sql80-file-rb-pre", true, "ROLLBACK");
    assert_eq!(with_ddl, without_ddl);
    assert_eq!(read_rows(&core, "alice", "SELECT id FROM f"), Ok(0));
    assert_eq!(read_rows(&core2, "alice", "SELECT id FROM f"), Ok(0));
}

#[test]
fn file_form_insert_after_ddl_changes_nothing_for_other_tenants() {
    // 他テナントの同じ path の行は、置換でも消えず、件数にも出ない。
    let (core, _guard) = new_core_with_embedder("sql80-file-tenants");
    let mut session = ddl_session();
    core.execute_sql_in_session_legacy(&ctx("alice"), &mut session, CREATE_F)
        .expect("create f");
    for tenant in ["bob", "carol"] {
        core.execute_sql_in_session_legacy(
            &ctx(tenant),
            &mut SessionState::default(),
            &file_insert("a.txt", "tenant body", &format!("seed-{tenant}")),
        )
        .expect("seed");
    }
    let before_bob = read_rows(&core, "bob", "SELECT id FROM f").expect("bob");
    let before_carol = read_rows(&core, "carol", "SELECT id FROM f").expect("carol");
    assert!(before_bob >= 1 && before_carol >= 1);
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER TABLE f ADD COLUMN extra TEXT",
    );
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        &file_insert("a.txt", "alice body", "alice-1"),
    );
    // alice の可視行は自分の分だけ（bob・carol の同じ path の行は見えない）。
    let alice_rows = tx_rows(&core, &mut session, &mut txn, "SELECT id FROM f");
    assert!(alice_rows >= 1);
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(read_rows(&core, "bob", "SELECT id FROM f"), Ok(before_bob));
    assert_eq!(
        read_rows(&core, "carol", "SELECT id FROM f"),
        Ok(before_carol)
    );
    assert_eq!(
        read_rows(&core, "alice", "SELECT id FROM f"),
        Ok(alice_rows)
    );
}

/// 内側が `USING PLAN` の形は構文の段で `0A000`（DDL の有無に依らず autocommit も同じ。Tx は Failed で何も書かれない）。
// intentional: docs/design/insert-select.md, docs/design/explicit-transaction.md
#[test]
fn insert_select_with_using_plan_inner_after_ddl_is_rejected_with_0a000() {
    let (core, _guard) = new_core("sql80-ins-sel-using-plan");
    let mut session = ddl_session();
    seed_source_t(&core, &mut session);
    core.execute_sql_in_session(
        &ctx("alice"),
        &mut session,
        "CREATE TABLE u (id BIGINT PRIMARY KEY, body TEXT)",
    )
    .expect("create u");
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER TABLE t ADD COLUMN extra TEXT",
    );
    let sql = "INSERT INTO u (id, body) SELECT id, body FROM t USING PLAN('x')";
    assert_eq!(
        tx_code(&core, &mut session, &mut txn, sql),
        "0A000",
        "{sql}"
    );
    assert_eq!(txn.status(), TransactionStatus::Failed);
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    assert_eq!(read_rows(&core, "alice", "SELECT id FROM u"), Ok(0));
}

/// 内側が matview の形は DDL 済みの Tx で受理され（Issue #3695）、2 行が入る。
#[test]
fn insert_select_from_matview_after_ddl_is_accepted() {
    let (core, _guard) = new_core("sql80-ins-sel-matview");
    let mut session = ddl_session();
    seed_source_t(&core, &mut session);
    for ddl in [
        "CREATE TABLE u (id BIGINT PRIMARY KEY, body TEXT)",
        "CREATE MATERIALIZED VIEW mv AS SELECT id, body FROM t",
    ] {
        core.execute_sql_in_session(&ctx("alice"), &mut session, ddl)
            .expect("setup");
    }
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER TABLE t ADD COLUMN extra TEXT",
    );
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "INSERT INTO u (id, body) SELECT id, body FROM mv",
    );
    assert_eq!(
        tx_rows(&core, &mut session, &mut txn, "SELECT id FROM u"),
        2
    );
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    assert_eq!(read_rows(&core, "alice", "SELECT id FROM u"), Ok(0));
}

/// 内側がビュー（単純形）の形は、解析の段の重ね見のゲートが閉じたまま `0A000`（Tx は Failed で何も書かれない。
/// オラクルは受理。受け皿は #3769）。
// tracked: #3769
#[test]
fn insert_select_from_view_after_ddl_is_rejected_with_0a000() {
    let (core, _guard) = new_core("sql80-ins-sel-view");
    let mut session = ddl_session();
    seed_source_t(&core, &mut session);
    for ddl in [
        "CREATE TABLE u (id BIGINT PRIMARY KEY, body TEXT)",
        "CREATE VIEW vw AS SELECT id, body FROM t",
    ] {
        core.execute_sql_in_session(&ctx("alice"), &mut session, ddl)
            .expect("setup");
    }
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER TABLE t ADD COLUMN extra TEXT",
    );
    let sql = "INSERT INTO u (id, body) SELECT id, body FROM vw";
    assert_eq!(
        tx_code(&core, &mut session, &mut txn, sql),
        "0A000",
        "{sql}"
    );
    assert_eq!(txn.status(), TransactionStatus::Failed);
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    assert_eq!(read_rows(&core, "alice", "SELECT id FROM u"), Ok(0));
}

#[test]
fn insert_select_after_ddl_rollback_leaves_no_cache_residue() {
    // DDL 済みの Tx で挿入・読み取りした後の ROLLBACK で、世代キャッシュに残骸が無い（V4）。
    let (core, _guard) = new_core("sql80-ins-sel-cache");
    let mut session = ddl_session();
    seed_source_t(&core, &mut session);
    core.execute_sql_in_session(
        &ctx("alice"),
        &mut session,
        "CREATE TABLE u (id BIGINT PRIMARY KEY, body TEXT)",
    )
    .expect("create u");
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER TABLE u ADD COLUMN extra TEXT",
    );
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "INSERT INTO u (id, body) SELECT id, body FROM t",
    );
    assert_eq!(
        tx_rows(&core, &mut session, &mut txn, "SELECT id, extra FROM u"),
        2
    );
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    assert_eq!(read_rows(&core, "alice", "SELECT id FROM u"), Ok(0));
    assert_eq!(
        read_rows(&core, "alice", "SELECT id, extra FROM u"),
        Err("42703")
    );
    // 巻き戻した行は、その後の autocommit の挿入でも読み取りでも現れない。
    core.execute_sql_in_session(
        &ctx("alice"),
        &mut session,
        "INSERT INTO u (id, body) SELECT id, body FROM t",
    )
    .expect("autocommit insert-select");
    assert_eq!(read_rows(&core, "alice", "SELECT id FROM u"), Ok(2));
}

#[test]
fn three_tenants_do_not_leak_through_post_ddl_insert_select() {
    // alice の DDL 済みの Tx から `INSERT ... SELECT`・`ON CONFLICT ON CONSTRAINT` を実行しても、
    // bob・carol の行は結果にも件数にも出ず、他テナントの行は更新されない。
    let (core, _guard) = new_core("sql80-ins-sel-tenants");
    let mut session = ddl_session();
    core.execute_sql_in_session(&ctx("alice"), &mut session, CREATE_T)
        .expect("create t");
    core.execute_sql_in_session(
        &ctx("alice"),
        &mut session,
        "CREATE TABLE u (id BIGINT PRIMARY KEY, body TEXT)",
    )
    .expect("create u");
    for (tenant, base) in [("alice", 10u64), ("bob", 20), ("carol", 30)] {
        for i in 0..2 {
            let id = base + i;
            let sql = format!(
                "INSERT INTO t (id, body) VALUES ({id}, '{tenant}') USING OPERATION_ID 'seed-{tenant}-{id}'"
            );
            core.execute_sql_in_session(&ctx(tenant), &mut SessionState::default(), &sql)
                .expect("seed");
        }
    }
    // bob の行は u にもあり、alice の `ON CONFLICT` はそれに衝突しない。
    core.execute_sql_in_session(
        &ctx("bob"),
        &mut SessionState::default(),
        "INSERT INTO u (id, body) VALUES (10, 'bob-original') USING OPERATION_ID 'bob-u-10'",
    )
    .expect("seed u");
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER TABLE u ADD COLUMN extra TEXT",
    );
    let r = tx_ok(
        &core,
        &mut session,
        &mut txn,
        "INSERT INTO u (id, body) SELECT id, body FROM t ON CONFLICT ON CONSTRAINT u_pkey DO UPDATE SET body = EXCLUDED.body RETURNING id, body",
    );
    let result = returning_of(r);
    // 挿入されたのは alice の可視行 2 件だけ（bob・carol の行は材料にならず、RETURNING にも出ない）。
    assert_eq!(result.rows.len(), 2);
    assert_eq!(
        tx_rows(&core, &mut session, &mut txn, "SELECT id FROM u"),
        2
    );
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(read_rows(&core, "bob", "SELECT id FROM u"), Ok(1));
    assert_eq!(read_rows(&core, "carol", "SELECT id FROM u"), Ok(0));
    assert_eq!(read_rows(&core, "alice", "SELECT id FROM u"), Ok(2));
    // bob の行は更新されていない。
    match core
        .execute_sql_in_session(
            &ctx("bob"),
            &mut SessionState::default(),
            "SELECT body FROM u WHERE id = 10",
        )
        .expect("bob read")
    {
        SqlOutcome::Query(q) => assert!(format!("{:?}", q.rows).contains("bob-original")),
        other => panic!("{other:?}"),
    }
}

/// 束縛ロールのセッション（`bind_role_ids`。`allow_ddl` は付けない）。
fn role_session(tenant: &str, role_id: u64) -> SessionState {
    let mut s = SessionState::default();
    s.bind_role_ids(role_id, role_id);
    assert!(s.bind_resolution_tenant(tenant));
    s
}

type Verdict = Result<(), (String, String)>;

fn verdict(r: Result<SqlOutcome, SqlSurfaceError>) -> Verdict {
    r.map(|_| ())
        .map_err(|e| (e.wire_code().to_string(), e.to_string()))
}

/// 運用者権限（`allow_ddl`。所有者相当で ACL 照会の対象外）を持つ束縛ロールが、同じ Tx で作った表へ DML できる範囲の
/// テスト（Issue #3546・PR 指摘）。表を作れるのは運用者権限のセッションだけで、ACL の対象になる主体が同じ Tx で作った表を
/// 操作する経路はここでは扱わない。
#[test]
fn operator_bound_role_can_dml_a_table_created_in_the_same_txn() {
    let (core, _guard) = new_core("sql80-bound-role-dml");
    let c = ctx("alice");
    let mut op = ddl_session();
    assert!(op.bind_resolution_tenant("alice"));
    core.execute_sql_in_session(&c, &mut op, "CREATE ROLE own")
        .expect("role");
    let mut s = role_session("alice", 1);
    s.allow_ddl();
    let mut txn = core.new_session_transaction();
    let mut run = |sql: &str| verdict(core.execute_sql_in_txn(&c, &mut s, &mut txn, sql));
    assert_eq!(run("BEGIN"), Ok(()));
    assert_eq!(run("CREATE TABLE tb (n INTEGER, m INTEGER)"), Ok(()));
    let steps = [
        "INSERT INTO tb (n, m) VALUES (1, 1) USING OPERATION_ID 'op-tb-1'",
        "UPDATE tb SET m = 2 WHERE n = 1",
        "DELETE FROM tb WHERE n = 1",
        "TRUNCATE tb",
    ];
    for sql in steps {
        assert_eq!(run(sql), Ok(()), "{sql}");
    }
    assert_eq!(run("COMMIT"), Ok(()));
}

/// DDL 済みの Tx の UPDATE・DELETE からルーチン（PL/pgSQL 関数）を呼ぶ文は、確定済みカタログの旧定義を
/// 読ませず `0A000` で拒否される（Issue #3546・PR 指摘。意図的な拒否。`docs/design/plpgsql-subset.md` D5 の「UPDATE・DELETE の WHERE のルーチン呼び出し」）。
#[test]
// intentional: docs/design/plpgsql-subset.md
fn routine_call_in_update_or_delete_after_ddl_is_rejected() {
    let (core, _guard) = new_core("sql80-fn-after-ddl");
    let c = ctx("alice");
    let mut session = ddl_session();
    for sql in [
        "CREATE TABLE docs (n INTEGER, m INTEGER)",
        "INSERT INTO docs (n, m) VALUES (1, 1) USING OPERATION_ID 'op-fn-1'",
        "CREATE FUNCTION f(a INTEGER) RETURNS INTEGER LANGUAGE plpgsql AS $$ DECLARE extra INTEGER := 1; x INTEGER; BEGIN SELECT n INTO x FROM docs WHERE n >= extra; RETURN a; END $$",
    ] {
        core.execute_sql_in_session(&c, &mut session, sql)
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    }
    for sql in [
        "UPDATE docs SET m = 2 WHERE f(n) > 0",
        "DELETE FROM docs WHERE f(n) > 0",
    ] {
        let mut txn = core.new_session_transaction();
        let mut s = session.clone();
        let mut run = |q: &str| verdict(core.execute_sql_in_txn(&c, &mut s, &mut txn, q));
        assert_eq!(run("BEGIN"), Ok(()));
        assert_eq!(run("ALTER TABLE docs ADD COLUMN extra INTEGER"), Ok(()));
        assert_eq!(
            run(sql).err().map(|e| e.0),
            Some("0A000".to_string()),
            "{sql}"
        );
    }
}

/// UPDATE・DELETE の WHERE にあるルーチン呼び出しの拒否が、DDL に依らず autocommit・DDL なしの Tx・同じ DDL を確定させた
/// 世界の Tx・DDL 済みの Tx の 4 世界で同じ SQLSTATE・文言になり、本体が起動せず行も変わらないことを固定する
/// （Issue #3852・SQL-80 のポインタ。親 #3729 の「#3695 の `INSERT ... SELECT` と同じ手順が使えるか」の確認）。
/// 拒否する層は束縛器（`sql::udf_call` の `get_routine`）で、DDL 後のゲート（`check_post_ddl_statement`）は UPDATE・DELETE を
/// 通す。対照として、許可された呼び出し位置（`FROM` の無い `SELECT f(1)`）は DDL なしの Tx で受理される。
/// 設計記録は `docs/design/explicit-transaction.md` の「#3852 の確認記録」。
#[test]
// intentional: docs/design/plpgsql-subset.md
fn routine_call_in_update_or_delete_where_matches_the_rejection_without_ddl() {
    const REJECT: &str = "0A000: feature not supported: calling a LANGUAGE sql or plpgsql function is not supported in this context";
    let msg = |r: Result<SqlOutcome, SqlSurfaceError>| match r {
        Ok(o) => format!("ok:{o:?}"),
        Err(e) => format!("{}: {e}", e.wire_code()),
    };
    let fns = [
        "CREATE FUNCTION f(a INTEGER) RETURNS INTEGER LANGUAGE plpgsql AS $$ DECLARE extra INTEGER := 1; x INTEGER; BEGIN SELECT n INTO x FROM docs WHERE n >= extra; RETURN a; END $$",
        "CREATE FUNCTION f(a INTEGER) RETURNS INTEGER LANGUAGE sql AS $$ SELECT 1 $$",
    ];
    let ddl = "ALTER TABLE docs ADD COLUMN extra INTEGER";
    for func in fns {
        for sql in [
            "UPDATE docs SET m = 2 WHERE f(n) > 0",
            "DELETE FROM docs WHERE f(n) > 0",
        ] {
            let (core, _guard) = new_core("sql80-fn-where-worlds");
            let c = ctx("alice");
            let mut session = ddl_session();
            for q in [
                "CREATE TABLE docs (n INTEGER, m INTEGER)",
                "INSERT INTO docs (n, m) VALUES (1, 1) USING OPERATION_ID 'op-w-1'",
                func,
            ] {
                core.execute_sql_in_session(&c, &mut session, q)
                    .unwrap_or_else(|e| panic!("{q}: {e:?}"));
            }
            // 実行前の列値（n・m）を保存し、autocommit の拒否直後と各世界の ROLLBACK 後の列値をこれと比べる。
            let col_rows = |core: &EngineCore| match core.execute_sql_in_session(
                &c,
                &mut SessionState::default(),
                "SELECT n, m FROM docs",
            ) {
                Ok(SqlOutcome::Query(result)) => format!("{:?}", result.rows),
                other => panic!("expected Query, got {other:?}"),
            };
            let before_rows = col_rows(&core);
            // autocommit
            let mut auto = session.clone();
            let auto_sig = msg(core.execute_sql_in_session(&c, &mut auto, sql));
            let auto_rows = col_rows(&core);
            // DDL なしの Tx
            let tx_sig = |ddl_in_tx: Option<&str>, core: &EngineCore| {
                let mut s = session.clone();
                let mut txn = core.new_session_transaction();
                begin(core, &mut s, &mut txn);
                if let Some(d) = ddl_in_tx {
                    tx_ok(core, &mut s, &mut txn, d);
                }
                let r = msg(core.execute_sql_in_txn(&c, &mut s, &mut txn, sql));
                let _ = core.execute_sql_in_txn(&c, &mut s, &mut txn, "ROLLBACK");
                // ROLLBACK 後の永続状態を列値（n・m）で取る。Tx 内の途中変更は ROLLBACK で隠れるため検証しない。
                let rows = col_rows(core);
                (r, rows)
            };
            let (plain, plain_rows) = tx_sig(None, &core);
            let (in_tx, in_tx_rows) = tx_sig(Some(ddl), &core);
            // オラクル: 同じ DDL を autocommit で確定させた世界の Tx
            core.execute_sql_in_session(&c, &mut ddl_session(), ddl)
                .expect("oracle ddl");
            let (oracle, oracle_rows) = tx_sig(None, &core);
            assert_eq!(auto_sig, REJECT, "{sql}");
            assert_eq!(plain, auto_sig, "{sql}");
            assert_eq!(oracle, auto_sig, "{sql}");
            assert_eq!(in_tx, auto_sig, "{sql}");
            // autocommit の拒否直後と各世界の ROLLBACK 後の列値が、実行前の列値と一致する。
            assert_eq!(auto_rows, before_rows, "{sql}");
            assert_eq!(plain_rows, before_rows, "{sql}");
            assert_eq!(in_tx_rows, before_rows, "{sql}");
            assert_eq!(oracle_rows, before_rows, "{sql}");
        }
    }
    // 対照: 許可された呼び出し位置は DDL なしの Tx で受理される。
    let (core, _guard) = new_core("sql80-fn-where-control");
    let c = ctx("alice");
    let mut session = ddl_session();
    for q in [
        "CREATE TABLE docs (n INTEGER, m INTEGER)",
        "CREATE FUNCTION f(a INTEGER) RETURNS INTEGER LANGUAGE sql AS $$ SELECT 1 $$",
    ] {
        core.execute_sql_in_session(&c, &mut session, q)
            .unwrap_or_else(|e| panic!("{q}: {e:?}"));
    }
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    assert_eq!(tx_rows(&core, &mut session, &mut txn, "SELECT f(1)"), 1);
}

/// トリガの発火を調べるテスト用の世界: 表 `tt`・`audit`・外部キーの親子 `par`/`chi` と、`audit` へ 1 行入れる
/// トリガ関数 `trg()`。`trigger_ddls` の `CREATE TRIGGER` を積む（運用者権限・自テナント alice）。
fn trigger_world(core: &EngineCore, trigger_ddls: &[&str]) {
    let mut session = ddl_session();
    let mut setup = vec![
        "CREATE SCHEMA s",
        "CREATE TABLE s.tt (n INTEGER)",
        "CREATE TABLE audit (n INTEGER)",
        "CREATE TABLE s.par (id BIGINT PRIMARY KEY)",
        "CREATE TABLE s.chi (id BIGINT PRIMARY KEY, pid BIGINT REFERENCES s.par ON DELETE CASCADE)",
        "INSERT INTO s.tt (n) VALUES (1) USING OPERATION_ID 'seed-tt'",
        "INSERT INTO s.par (id) VALUES (1) USING OPERATION_ID 'seed-par'",
        "INSERT INTO s.chi (id, pid) VALUES (1, 1) USING OPERATION_ID 'seed-chi'",
        "CREATE FUNCTION trg() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO audit (n) VALUES (1); RETURN NULL; END $$",
    ];
    setup.extend_from_slice(trigger_ddls);
    for sql in setup {
        core.execute_sql_in_session(&ctx("alice"), &mut session, sql)
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    }
}

/// `trigger_world` の 4 表（監査・対象・親・子）の Tx 内の行数（発火の結果をオラクルと比べるための観測）。
fn trigger_world_counts<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
) -> [usize; 4] {
    [
        "SELECT n FROM audit",
        "SELECT n FROM s.tt",
        "SELECT id FROM s.par",
        "SELECT id FROM s.chi",
    ]
    .map(|q| tx_rows(core, session, txn, q))
}

/// DDL 済みの Tx の UPDATE・DELETE・TRUNCATE は、行・文トリガ（外部キーの波及先を含む）を発火させ、同じ DDL を自動コミットで
/// 確定させた世界の Tx と同じ結果・同じ行数になる（Issue #3737・#3738 で事前拒否を外した。発火件数は絶対値も固定）。
/// `INSERT` 起点は main と同じく通る。`UPDATE ... FROM` の発火は Issue #3979 で受理側へ移した。`DELETE ... USING` の
/// 発火の拒否は別テスト `delete_using_with_triggers_after_ddl_stays_rejected` が固定する（Issue #3772 で受理側と拒否側を分けた）。
#[test]
fn triggers_firing_from_update_delete_after_ddl_match_the_committed_ddl_oracle() {
    let row = |ev: &str, tbl: &str| {
        format!("CREATE TRIGGER g {ev} ON s.{tbl} FOR EACH ROW EXECUTE FUNCTION trg()")
    };
    let stmt = |ev: &str, tbl: &str| {
        format!("CREATE TRIGGER g {ev} ON s.{tbl} FOR EACH STATEMENT EXECUTE FUNCTION trg()")
    };
    let cases: Vec<(&str, String, &str, bool)> = vec![
        (
            "after-row-update",
            row("AFTER UPDATE", "tt"),
            "UPDATE s.tt SET n = 2 WHERE n = 1",
            false,
        ),
        (
            "before-row-update",
            row("BEFORE UPDATE", "tt"),
            "UPDATE s.tt SET n = 2 WHERE n = 1",
            false,
        ),
        (
            "update-from",
            row("AFTER UPDATE", "tt"),
            "UPDATE s.tt AS t SET n = 2 FROM s.par AS p WHERE t.n = p.id",
            false,
        ),
        (
            "single-row-form",
            row("AFTER UPDATE", "chi"),
            "UPDATE s.chi SET pid = 1 WHERE id = 1",
            false,
        ),
        (
            "before-row-delete",
            row("BEFORE DELETE", "tt"),
            "DELETE FROM s.tt WHERE n = 1",
            false,
        ),
        (
            "after-row-delete",
            row("AFTER DELETE", "tt"),
            "DELETE FROM s.tt WHERE n = 1",
            false,
        ),
        (
            "stmt-update-zero-rows",
            stmt("AFTER UPDATE", "tt"),
            "UPDATE s.tt SET n = 2 WHERE n = 99",
            false,
        ),
        (
            "row-update-zero-rows",
            row("AFTER UPDATE", "tt"),
            "UPDATE s.tt SET n = 2 WHERE n = 99",
            false,
        ),
        (
            "stmt-delete",
            stmt("BEFORE DELETE", "tt"),
            "DELETE FROM s.tt WHERE n = 99",
            false,
        ),
        (
            "truncate-stmt",
            stmt("AFTER TRUNCATE", "tt"),
            "TRUNCATE s.tt",
            false,
        ),
        (
            "truncate-cascade-child",
            stmt("AFTER TRUNCATE", "chi"),
            "TRUNCATE s.par CASCADE",
            false,
        ),
        (
            "fk-cascade-delete-child",
            row("AFTER DELETE", "chi"),
            "DELETE FROM s.par WHERE id = 1",
            false,
        ),
        // 該当イベントのトリガが無ければ通る（拒否は発火しうる場合だけ）。
        (
            "other-event-update",
            row("AFTER INSERT", "tt"),
            "UPDATE s.tt SET n = 2 WHERE n = 1",
            true,
        ),
        (
            "other-event-delete",
            row("AFTER UPDATE", "tt"),
            "DELETE FROM s.tt WHERE n = 1",
            true,
        ),
        (
            "truncate-no-trigger",
            row("AFTER UPDATE", "tt"),
            "TRUNCATE s.tt",
            true,
        ),
        // INSERT 起点は main と同じく通る（発火を許す）。
        (
            "insert-after-row",
            row("AFTER INSERT", "tt"),
            "INSERT INTO s.tt (n) VALUES (5) USING OPERATION_ID 'op-ins-1'",
            true,
        ),
        (
            "insert-before-row",
            row("BEFORE INSERT", "tt"),
            "INSERT INTO s.tt (n) VALUES (5) USING OPERATION_ID 'op-ins-2'",
            true,
        ),
        (
            "insert-with-update-trigger-present",
            row("AFTER UPDATE", "tt"),
            "INSERT INTO s.tt (n) VALUES (5) USING OPERATION_ID 'op-ins-3'",
            true,
        ),
    ];
    // 発火した場合の、Tx 内（ROLLBACK の前）の監査表の行数。
    let fired_audit = |label: &str| -> Option<usize> {
        match label {
            "after-row-update"
            | "before-row-update"
            | "update-from"
            | "single-row-form"
            | "before-row-delete"
            | "after-row-delete"
            | "stmt-update-zero-rows"
            | "stmt-delete"
            | "truncate-stmt"
            | "truncate-cascade-child"
            | "fk-cascade-delete-child" => Some(1),
            "row-update-zero-rows" => Some(0),
            _ => None,
        }
    };
    for (label, trigger, sql, allowed) in cases {
        let (core, _guard) = new_core(&format!("sql80-trg-reject-{label}"));
        trigger_world(&core, &[trigger.as_str()]);
        let mut session = ddl_session();
        let mut txn = core.new_session_transaction();
        begin(&core, &mut session, &mut txn);
        tx_ok(
            &core,
            &mut session,
            &mut txn,
            "ALTER TABLE audit ADD COLUMN z INTEGER",
        );
        let r = tx(&core, &mut session, &mut txn, sql);
        if let Some(audit) = fired_audit(label) {
            // オラクル: 同じ DDL を自動コミットで確定させた世界の、DDL なしの Tx。
            let (oracle, _og) = new_core(&format!("sql80-trg-oracle-{label}"));
            trigger_world(&oracle, &[trigger.as_str()]);
            let mut os = ddl_session();
            oracle
                .execute_sql_in_session(
                    &ctx("alice"),
                    &mut os,
                    "ALTER TABLE audit ADD COLUMN z INTEGER",
                )
                .expect("committed ddl");
            let mut otxn = oracle.new_session_transaction();
            begin(&oracle, &mut os, &mut otxn);
            let want = tx(&oracle, &mut os, &mut otxn, sql);
            assert!(r.is_ok(), "{label}: {r:?}");
            assert_eq!(format!("{r:?}"), format!("{want:?}"), "{label}");
            let got_counts = trigger_world_counts(&core, &mut session, &mut txn);
            assert_eq!(
                got_counts,
                trigger_world_counts(&oracle, &mut os, &mut otxn),
                "{label}"
            );
            assert_eq!(got_counts[0], audit, "{label}");
            tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
            tx_ok(&oracle, &mut os, &mut otxn, "ROLLBACK");
            // ROLLBACK で本体の書き込みも対象表の変更も残らない。
            assert_eq!(
                read_rows(&core, "alice", "SELECT n FROM audit"),
                Ok(0),
                "{label}"
            );
            assert_eq!(
                read_rows(&core, "alice", "SELECT n FROM s.tt WHERE n = 1"),
                Ok(1),
                "{label}"
            );
            assert_eq!(
                read_rows(&core, "alice", "SELECT id FROM s.chi"),
                Ok(1),
                "{label}"
            );
            continue;
        }
        if allowed {
            assert!(r.is_ok(), "{label}: {r:?}");
            tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
            continue;
        }
        panic!("{label}: case is neither fired nor allowed");
    }
}

/// DDL 済みの Tx の `DELETE ... USING` は、該当イベントのトリガがあると書き込みの前に固定の `0A000` で
/// 拒否される（0 件でも拒否。Issue #3735 の実表の形の受理はトリガの無い形だけ。結合実行器の発火の検証は親 #3692 の
/// 受け皿。`UPDATE ... FROM` は Issue #3979 で発火を受理した）。拒否された Tx は `Failed` になり、監査表・対象表・親子表に部分適用を残さない（Issue #3772 で受理側から分離）。
#[test]
// tracked: #3692
fn delete_using_with_triggers_after_ddl_stays_rejected() {
    let row = |ev: &str, tbl: &str| {
        format!("CREATE TRIGGER g {ev} ON s.{tbl} FOR EACH ROW EXECUTE FUNCTION trg()")
    };
    let cases = [(
        "delete-using",
        row("AFTER DELETE", "tt"),
        "DELETE FROM s.tt AS t USING s.par AS p WHERE t.n = p.id",
    )];
    for (label, trigger, sql) in cases {
        let (core, _guard) = new_core(&format!("sql80-trg-fromusing-{label}"));
        trigger_world(&core, &[trigger.as_str()]);
        let mut session = ddl_session();
        let mut txn = core.new_session_transaction();
        begin(&core, &mut session, &mut txn);
        tx_ok(
            &core,
            &mut session,
            &mut txn,
            "ALTER TABLE audit ADD COLUMN z INTEGER",
        );
        let r = tx(&core, &mut session, &mut txn, sql);
        assert_eq!(r.expect_err(label).wire_code(), "0A000", "{label}");
        assert_eq!(txn.status(), TransactionStatus::Failed, "{label}");
        tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
        // 部分適用・トリガ本体の書き込みが残っていない。
        for (q, want) in [
            ("SELECT n FROM audit", 0),
            ("SELECT n FROM s.tt WHERE n = 1", 1),
            ("SELECT id FROM s.par", 1),
            ("SELECT id FROM s.chi", 1),
        ] {
            assert_eq!(read_rows(&core, "alice", q), Ok(want), "{label}: {q}");
        }
    }
}

/// 他テナントのトリガは自テナントの判定に影響しない（トリガは自テナントの SCHEMA の表にだけ定義でき、判定は
/// 自テナントの定義だけを引く）。自テナントのトリガは UPDATE・TRUNCATE で発火し（Issue #3737・#3738）、savepoint 内の
/// TRUNCATE の発火と対象表の削除は `ROLLBACK TO` で戻る。
#[test]
fn trigger_firing_after_ddl_is_tenant_scoped_and_recoverable_in_a_savepoint() {
    let (core, _guard) = new_core("sql80-trg-reject-tenant");
    trigger_world(&core, &[]);
    // bob が自分のテナントの SCHEMA・表にトリガを張る。alice の表とは別の関係で、alice の UPDATE は通る。
    let mut bob = ddl_session();
    for sql in [
        "CREATE SCHEMA s",
        "CREATE TABLE s.tt (n INTEGER)",
        "CREATE FUNCTION trg_b() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NULL; END $$",
        "CREATE TRIGGER gb AFTER UPDATE ON s.tt FOR EACH ROW EXECUTE FUNCTION trg_b()",
    ] {
        core.execute_sql_in_session(&ctx("bob"), &mut bob, sql)
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    }
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER TABLE audit ADD COLUMN z INTEGER",
    );
    assert_eq!(
        affected(tx_ok(
            &core,
            &mut session,
            &mut txn,
            "UPDATE s.tt SET n = 2 WHERE n = 1"
        )),
        1
    );
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    // alice 自身のトリガがある場合、savepoint 内の拒否は ROLLBACK TO で復帰できる。
    let mut a = ddl_session();
    core.execute_sql_in_session(
        &ctx("alice"),
        &mut a,
        "CREATE TRIGGER g AFTER UPDATE ON s.tt FOR EACH ROW EXECUTE FUNCTION trg()",
    )
    .expect("trigger");
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER TABLE audit ADD COLUMN z INTEGER",
    );
    tx_ok(&core, &mut session, &mut txn, "SAVEPOINT sp");
    // 自分のトリガは発火する（bob のトリガは影響しない）。`ROLLBACK TO` で本体の書き込みも消える。
    assert_eq!(
        affected(tx_ok(
            &core,
            &mut session,
            &mut txn,
            "UPDATE s.tt SET n = 2 WHERE n = 1"
        )),
        1
    );
    assert_eq!(
        tx_rows(&core, &mut session, &mut txn, "SELECT n FROM audit"),
        1
    );
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO sp");
    assert_eq!(txn.status(), TransactionStatus::InTransaction);
    assert_eq!(
        tx_rows(&core, &mut session, &mut txn, "SELECT n FROM audit"),
        0
    );
    // TRUNCATE も発火し（Issue #3738）、savepoint 内の発火と削除は ROLLBACK TO で戻る。
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    core.execute_sql_in_session(
        &ctx("alice"),
        &mut a,
        "CREATE TRIGGER gt AFTER TRUNCATE ON s.tt FOR EACH STATEMENT EXECUTE FUNCTION trg()",
    )
    .expect("trigger");
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER TABLE audit ADD COLUMN z INTEGER",
    );
    tx_ok(&core, &mut session, &mut txn, "SAVEPOINT sp");
    tx_ok(&core, &mut session, &mut txn, "TRUNCATE s.tt");
    assert_eq!(txn.status(), TransactionStatus::InTransaction);
    assert_eq!(
        tx_rows(&core, &mut session, &mut txn, "SELECT n FROM audit"),
        1
    );
    assert_eq!(
        tx_rows(&core, &mut session, &mut txn, "SELECT n FROM s.tt"),
        0
    );
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO sp");
    assert_eq!(txn.status(), TransactionStatus::InTransaction);
    assert_eq!(
        tx_rows(&core, &mut session, &mut txn, "SELECT n FROM audit"),
        0
    );
    assert_eq!(
        tx_rows(&core, &mut session, &mut txn, "SELECT n FROM s.tt"),
        1
    );
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    assert_eq!(read_rows(&core, "alice", "SELECT n FROM audit"), Ok(0));
}

/// DDL 済みの Tx に ACL の対象になる主体（運用者権限を持たない束縛ロール）は到達できない（Issue #3546）。
/// 表・索引の DDL はすべて運用者権限（`ServerDdl`）を要求し、所有者の権限で通る DDL（`DROP SCHEMA`・`ALTER SCHEMA`・
/// `DROP FUNCTION`・`ALTER ... OWNER TO`）は、積んだ後の許可リストが UPDATE・DELETE・TRUNCATE を拒否する
/// （SCHEMA・権限系の DDL 後）。運用者権限は所有者相当で ACL 照会の対象外（`SET ROLE` でも外れない）なので、
/// `check_post_ddl_triggers` が書き込み権限ゲート（`42501`）より前に作用して、権限の無い主体へトリガの有無を
/// 示す経路は無い。念のため、書き込み権限ゲートは構文解析（`parse_tokens_gated`）で本検査より先に走る。
#[test]
fn principals_subject_to_acl_cannot_stack_table_ddl_in_a_transaction() {
    let (core, _guard) = new_core("sql80-trg-priv-order");
    trigger_world(
        &core,
        &["CREATE TRIGGER g1 AFTER UPDATE ON s.tt FOR EACH ROW EXECUTE FUNCTION trg()"],
    );
    let c = ctx("alice");
    let mut op = ddl_session();
    assert!(op.bind_resolution_tenant("alice"));
    for sql in ["CREATE ROLE own", "CREATE ROLE r"] {
        core.execute_sql_in_session(&c, &mut op, sql)
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    }
    // r が作成者（所有者）になる表。作成は運用者権限つきの r で行い、以降の Tx では運用者権限なしの r で使う。
    let mut maker = role_session("alice", 2);
    maker.allow_ddl();
    core.execute_sql_in_session(&c, &mut maker, "CREATE TABLE mine (a INTEGER)")
        .expect("create mine");
    let mut s = role_session("alice", 2);
    let mut txn = core.new_session_transaction();
    let mut run = |q: &str| verdict(core.execute_sql_in_txn(&c, &mut s, &mut txn, q));
    assert_eq!(run("BEGIN"), Ok(()));
    // 所有者でも運用者権限が無ければ表の DDL を積めない（`42501`）ので、DDL 済みの Tx にならない。
    let alter = run("ALTER TABLE mine ADD COLUMN z INTEGER");
    assert_eq!(alter.err().map(|e| e.0), Some("42501".to_string()));
}

/// 未修飾名の UPDATE・DELETE・TRUNCATE も、`search_path` 解決後の内部キーでトリガを判定する
/// （解決前の裸の名前でトリガを引き損ねて素通りしない。UPDATE・TRUNCATE とも発火）。
#[test]
fn trigger_firing_uses_the_search_path_resolved_table() {
    let (core, _guard) = new_core("sql80-trg-searchpath");
    trigger_world(
        &core,
        &["CREATE TRIGGER g AFTER UPDATE ON s.tt FOR EACH ROW EXECUTE FUNCTION trg()"],
    );
    let mut session = ddl_session();
    core.execute_sql_in_session(&ctx("alice"), &mut session, "SET search_path TO s, public")
        .expect("search_path");
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER TABLE audit ADD COLUMN z INTEGER",
    );
    // 未修飾名が `s.tt` へ解決され、そのトリガが発火する（監査表の行で確認。Issue #3737）。
    assert_eq!(
        affected(tx_ok(
            &core,
            &mut session,
            &mut txn,
            "UPDATE tt SET n = 2 WHERE n = 1"
        )),
        1
    );
    assert_eq!(
        tx_rows(&core, &mut session, &mut txn, "SELECT n FROM audit"),
        1
    );
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    // TRUNCATE の未修飾名も解決後のキーで発火する（Issue #3738）。
    core.execute_sql_in_session(
        &ctx("alice"),
        &mut session,
        "CREATE TRIGGER gt AFTER TRUNCATE ON s.tt FOR EACH STATEMENT EXECUTE FUNCTION trg()",
    )
    .expect("trigger");
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER TABLE audit ADD COLUMN z INTEGER",
    );
    tx_ok(&core, &mut session, &mut txn, "TRUNCATE tt");
    assert_eq!(
        tx_rows(&core, &mut session, &mut txn, "SELECT n FROM audit"),
        1
    );
    assert_eq!(
        tx_rows(&core, &mut session, &mut txn, "SELECT n FROM s.tt"),
        0
    );
}

/// `referential_actions_propagate_trigger_events_after_ddl` と拒否側のテストが共有する観測。`ddl_in_tx` が真なら DDL を Tx に
/// 積み、偽なら先に確定させる。返す値は（文の結果の表示, 文の後の Tx 内の監査表の行数, 文が成功したか）。
/// 失敗した文は ROLLBACK の後に監査表が 0 行であること（部分適用なし）も確かめる。
fn fk_observe(
    label: &str,
    tables: &[&str],
    seeds: &[&str],
    trigger: &str,
    sql: &str,
    ddl_in_tx: bool,
) -> (String, usize, bool) {
    let (core, _guard) = new_core(&format!("sql80-trg-fk-{label}-{ddl_in_tx}"));
    let mut session = ddl_session();
    let mut setup: Vec<&str> = vec![
            "CREATE SCHEMA s",
            "CREATE TABLE audit (n INTEGER)",
            "CREATE FUNCTION trg() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO audit (n) VALUES (1); RETURN NULL; END $$",
        ];
    setup.extend(tables.iter().copied());
    setup.extend(seeds.iter().copied());
    setup.push(trigger);
    if !ddl_in_tx {
        setup.push("ALTER TABLE audit ADD COLUMN z INTEGER");
    }
    for q in setup {
        core.execute_sql_in_session(&ctx("alice"), &mut session, q)
            .unwrap_or_else(|e| panic!("{label}: {q}: {e:?}"));
    }
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    if ddl_in_tx {
        tx_ok(
            &core,
            &mut session,
            &mut txn,
            "ALTER TABLE audit ADD COLUMN z INTEGER",
        );
    }
    let r = tx(&core, &mut session, &mut txn, sql);
    let shown = match &r {
        Ok(o) => format!("{o:?}"),
        Err(e) => format!("{}: {e}", e.wire_code()),
    };
    if r.is_err() {
        tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
        assert_eq!(
            read_rows(&core, "alice", "SELECT n FROM audit"),
            Ok(0),
            "{label}"
        );
        return (shown, 0, false);
    }
    let audit = tx_rows(&core, &mut session, &mut txn, "SELECT n FROM audit");
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    assert_eq!(
        read_rows(&core, "alice", "SELECT n FROM audit"),
        Ok(0),
        "{label}"
    );
    (shown, audit, true)
}

/// 外部キーの参照アクションで波及するトリガのイベント（親の DELETE → ON DELETE の動作、親の UPDATE → ON UPDATE の
/// 動作。CASCADE は同じイベント〔DELETE は DELETE、UPDATE は UPDATE〕、SET NULL・SET DEFAULT は UPDATE、
/// NO ACTION・RESTRICT は何も起きない）。自己参照・複数段の連鎖でも、表ごとにイベント別に辿り、循環で止まる。
/// Issue #3737 で事前拒否を外したため、実際に波及する行を入れて、発火件数（監査表の行数）をオラクル（同じ DDL を
/// 自動コミットで確定させた世界の Tx）と絶対値の両方で固定する。子表の FOR EACH STATEMENT トリガの拒否は別テスト
/// `statement_trigger_on_a_cascade_child_is_rejected_in_both_worlds` が固定する（Issue #3772 で受理側と拒否側を分けた）。
#[test]
fn referential_actions_propagate_trigger_events_after_ddl() {
    let trg = |ev: &str, tbl: &str| {
        format!("CREATE TRIGGER g {ev} ON s.{tbl} FOR EACH ROW EXECUTE FUNCTION trg()")
    };
    // (ラベル, 表の DDL, 初期行, トリガの DDL, 文, 期待: Ok なら発火件数・Err なら SQLSTATE)
    type FkCase<'a> = (&'a str, Vec<&'a str>, Vec<&'a str>, String, &'a str, usize);
    let cases: Vec<FkCase> = vec![
        (
            "self-ref-set-null",
            vec!["CREATE TABLE s.e (id BIGINT PRIMARY KEY, boss BIGINT REFERENCES s.e ON DELETE SET NULL)"],
            vec![
                "INSERT INTO s.e (id, boss) VALUES (1, NULL) USING OPERATION_ID 'e1'",
                "INSERT INTO s.e (id, boss) VALUES (2, 1) USING OPERATION_ID 'e2'",
            ],
            trg("AFTER UPDATE", "e"),
            "DELETE FROM s.e WHERE id = 1",
            1,
        ),
        (
            "self-ref-set-default",
            vec!["CREATE TABLE s.e (id BIGINT PRIMARY KEY, boss BIGINT DEFAULT 3 REFERENCES s.e ON DELETE SET DEFAULT)"],
            vec![
                "INSERT INTO s.e (id, boss) VALUES (1, NULL) USING OPERATION_ID 'e1'",
                "INSERT INTO s.e (id, boss) VALUES (3, NULL) USING OPERATION_ID 'e3'",
                "INSERT INTO s.e (id, boss) VALUES (2, 1) USING OPERATION_ID 'e2'",
            ],
            trg("AFTER UPDATE", "e"),
            "DELETE FROM s.e WHERE id = 1",
            1,
        ),
        (
            "self-ref-cascade",
            vec!["CREATE TABLE s.e (id BIGINT PRIMARY KEY, boss BIGINT REFERENCES s.e ON DELETE CASCADE)"],
            vec!["INSERT INTO s.e (id, boss) VALUES (1, NULL) USING OPERATION_ID 'e1'"],
            trg("AFTER DELETE", "e"),
            // UPDATE の連鎖は ON UPDATE（既定 NO ACTION）で何も起きず、起点にも DELETE トリガは無いため発火しない。
            "UPDATE s.e SET id = 2 WHERE id = 1",
            0,
        ),
        (
            "on-update-cascade-child",
            vec![
                "CREATE TABLE s.p (id BIGINT PRIMARY KEY)",
                "CREATE TABLE s.c (id BIGINT PRIMARY KEY, pid BIGINT REFERENCES s.p ON UPDATE CASCADE)",
            ],
            vec![
                "INSERT INTO s.p (id) VALUES (1) USING OPERATION_ID 'p1'",
                "INSERT INTO s.c (id, pid) VALUES (1, 1) USING OPERATION_ID 'c1'",
            ],
            trg("AFTER UPDATE", "c"),
            "UPDATE s.p SET id = 2 WHERE id = 1",
            1,
        ),
        (
            "no-action-child-is-not-affected",
            vec![
                "CREATE TABLE s.p (id BIGINT PRIMARY KEY)",
                "CREATE TABLE s.c (id BIGINT PRIMARY KEY, pid BIGINT REFERENCES s.p ON DELETE NO ACTION)",
            ],
            vec!["INSERT INTO s.p (id) VALUES (1) USING OPERATION_ID 'p1'"],
            trg("AFTER DELETE", "c"),
            "DELETE FROM s.p WHERE id = 1",
            0,
        ),
        (
            "cascade-delete-child-update-trigger-only",
            vec![
                "CREATE TABLE s.p (id BIGINT PRIMARY KEY)",
                "CREATE TABLE s.c (id BIGINT PRIMARY KEY, pid BIGINT REFERENCES s.p ON DELETE CASCADE)",
            ],
            vec![
                "INSERT INTO s.p (id) VALUES (1) USING OPERATION_ID 'p1'",
                "INSERT INTO s.c (id, pid) VALUES (1, 1) USING OPERATION_ID 'c1'",
            ],
            trg("AFTER UPDATE", "c"),
            "DELETE FROM s.p WHERE id = 1",
            0,
        ),
        (
            "three-level-chain",
            vec![
                "CREATE TABLE s.g1 (id BIGINT PRIMARY KEY)",
                "CREATE TABLE s.g2 (id BIGINT PRIMARY KEY, p BIGINT REFERENCES s.g1 ON DELETE CASCADE)",
                "CREATE TABLE s.g3 (id BIGINT PRIMARY KEY, p BIGINT REFERENCES s.g2 ON DELETE SET NULL)",
            ],
            vec![
                "INSERT INTO s.g1 (id) VALUES (1) USING OPERATION_ID 'g1'",
                "INSERT INTO s.g2 (id, p) VALUES (1, 1) USING OPERATION_ID 'g2'",
                "INSERT INTO s.g3 (id, p) VALUES (1, 1) USING OPERATION_ID 'g3'",
            ],
            trg("AFTER UPDATE", "g3"),
            "DELETE FROM s.g1 WHERE id = 1",
            1,
        ),
    ];
    for (label, tables, seeds, trigger, sql, expected) in cases {
        let observe =
            |ddl_in_tx: bool| fk_observe(label, &tables, &seeds, &trigger, sql, ddl_in_tx);
        let got = observe(true);
        assert_eq!(got, observe(false), "{label}");
        assert!(got.2, "{label}: {got:?}");
        assert_eq!(got.1, expected, "{label}");
    }
}

/// 子表（外部キーの参照アクションの波及先）の `FOR EACH STATEMENT` トリガは、DDL 済みの Tx でも DDL の無い Tx でも、
/// 波及の実行本体で固定文言の `0A000` になる（両世界で一致。監査行は 0。Issue #3772 で受理側から分離）。
/// 参照アクションの内部クエリごとの文トリガの回数を再現できないため、意図的な拒否である
/// （根拠は `docs/design/trigger-execution-model.md`）。
#[test]
// intentional: docs/design/trigger-execution-model.md
fn statement_trigger_on_a_cascade_child_is_rejected_in_both_worlds() {
    let tables = [
        "CREATE TABLE s.p (id BIGINT PRIMARY KEY)",
        "CREATE TABLE s.c (id BIGINT PRIMARY KEY, pid BIGINT REFERENCES s.p ON DELETE CASCADE)",
    ];
    let seeds = [
        "INSERT INTO s.p (id) VALUES (1) USING OPERATION_ID 'p1'",
        "INSERT INTO s.c (id, pid) VALUES (1, 1) USING OPERATION_ID 'c1'",
    ];
    let trigger = "CREATE TRIGGER g AFTER DELETE ON s.c FOR EACH STATEMENT EXECUTE FUNCTION trg()";
    let sql = "DELETE FROM s.p WHERE id = 1";
    let label = "statement-trigger-on-cascade-child";
    let got = fk_observe(label, &tables, &seeds, trigger, sql, true);
    assert_eq!(got, fk_observe(label, &tables, &seeds, trigger, sql, false));
    assert!(got.0.starts_with("0A000"), "{got:?}");
    assert_eq!(got.1, 0);
    assert!(!got.2);
}

/// セッションの一時表へ振り分けた文は永続側のトリガ判定の対象外で、同名の永続表（`s.tt`。トリガあり）があっても
/// 一時表に効く。修飾名 `s.tt` は永続表なのでトリガが発火する（#3737）。一時・永続が混ざる `TRUNCATE` は拒否される。
#[test]
// intentional: docs/design/temp-table.md
fn temp_table_statements_are_not_subject_to_persistent_trigger_rejection() {
    let (core, _guard) = new_core("sql80-trg-temp-route");
    trigger_world(
        &core,
        &[
            "CREATE TRIGGER g1 AFTER UPDATE ON s.tt FOR EACH ROW EXECUTE FUNCTION trg()",
            "CREATE TRIGGER g2 AFTER DELETE ON s.tt FOR EACH ROW EXECUTE FUNCTION trg()",
            "CREATE TRIGGER g3 AFTER TRUNCATE ON s.tt FOR EACH STATEMENT EXECUTE FUNCTION trg()",
        ],
    );
    let c = ctx("alice");
    let mut session = ddl_session();
    for sql in [
        "CREATE TEMP TABLE tt (n INTEGER)",
        "SET search_path TO s, public",
    ] {
        core.execute_sql_in_session(&c, &mut session, sql)
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    }
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER TABLE audit ADD COLUMN z INTEGER",
    );
    // 一時表（未修飾名は一時表が先）への UPDATE・DELETE・TRUNCATE は永続側のトリガ判定を受けない。
    for sql in [
        "UPDATE tt SET n = 2 WHERE n = 1",
        "DELETE FROM tt WHERE n = 1",
        "TRUNCATE tt",
    ] {
        let r = tx(&core, &mut session, &mut txn, sql);
        assert!(r.is_ok(), "{sql}: {r:?}");
    }
    // 一時表への文では永続側のトリガは発火しない（監査表は空のまま）。
    assert_eq!(
        tx_rows(&core, &mut session, &mut txn, "SELECT n FROM audit"),
        0
    );
    // 修飾名は永続表: トリガが発火する（Issue #3737）。
    assert_eq!(
        affected(tx_ok(
            &core,
            &mut session,
            &mut txn,
            "UPDATE s.tt SET n = 2 WHERE n = 1"
        )),
        1
    );
    assert_eq!(
        tx_rows(&core, &mut session, &mut txn, "SELECT n FROM audit"),
        1
    );
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    // 一時・永続が混ざる TRUNCATE は拒否される（成功して永続表を空にしない）。
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER TABLE audit ADD COLUMN z INTEGER",
    );
    let r = tx(&core, &mut session, &mut txn, "TRUNCATE tt, s.tt");
    assert_eq!(r.expect_err("mixed truncate").wire_code(), "0A000");
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    assert_eq!(read_rows(&core, "alice", "SELECT n FROM s.tt"), Ok(1));
}

/// DDL 済みの Tx のトリガ判定の中断（`57014`）は、`XX000`・`0A000`・`22000` へ化けず、Tx は `ROLLBACK TO` で復帰できる
/// （Issue #3546。判定の走査・子表の走査・`TRUNCATE` の対象集合・名前解決の走査の各経路。各確認点の発火は
/// `catalog/dependency.rs` の単体テストが固定する）。
#[test]
fn cancellation_during_trigger_rejection_is_57014_and_recoverable_with_rollback_to() {
    use engine::interrupt::{InterruptReason, InterruptScope};
    // (ラベル, 文, 未修飾名の `search_path` か, 中断なしで再実行したときの期待: `None` は成功、`Some` は SQLSTATE,
    // 文の対象に足す発火するトリガの DDL)。
    // `s.chi` のトリガは UPDATE・TRUNCATE だけなので、`s.tt`・`s.par` の UPDATE・DELETE は成功し、`TRUNCATE s.par CASCADE` は
    // 子表 `s.chi` の TRUNCATE トリガを発火して成功する（Issue #3738）。最後の 4 行は、対象の表（`s.tt`）や波及先（`s.chi`）が発火する
    // 行トリガを持つ UPDATE・DELETE（Issue #3737）で、判定だけでなく本体の実行の途中でも 57014 になり復帰できる。
    let none: &[&str] = &[];
    let tt_u = &["CREATE TRIGGER g3 AFTER UPDATE ON s.tt FOR EACH ROW EXECUTE FUNCTION trg()"][..];
    let tt_d = &["CREATE TRIGGER g3 AFTER DELETE ON s.tt FOR EACH ROW EXECUTE FUNCTION trg()"][..];
    let tt_t = &[
        "CREATE TRIGGER g3 BEFORE TRUNCATE ON s.tt FOR EACH STATEMENT EXECUTE FUNCTION trg()",
    ][..];
    let chi_d =
        &["CREATE TRIGGER g3 AFTER DELETE ON s.chi FOR EACH ROW EXECUTE FUNCTION trg()"][..];
    for (label, sql, path, expected, extra_triggers) in [
        (
            "update",
            "UPDATE s.tt SET n = 2 WHERE n = 1",
            false,
            None,
            none,
        ),
        (
            "delete-fk-walk",
            "DELETE FROM s.par WHERE id = 1",
            false,
            None,
            none,
        ),
        (
            "truncate-cascade",
            "TRUNCATE s.par CASCADE",
            false,
            None,
            none,
        ),
        (
            "truncate-fires-statement-trigger",
            "TRUNCATE s.tt",
            false,
            None,
            tt_t,
        ),
        (
            "unqualified-search-path",
            "UPDATE tt SET n = 2 WHERE n = 1",
            true,
            None,
            none,
        ),
        (
            "update-fires-row-trigger",
            "UPDATE s.tt SET n = 2 WHERE n = 1",
            false,
            None,
            tt_u,
        ),
        (
            "delete-fires-after-row-trigger",
            "DELETE FROM s.tt WHERE n = 1",
            false,
            None,
            tt_d,
        ),
        (
            "delete-cascade-fires-child-row-trigger",
            "DELETE FROM s.par WHERE id = 1",
            false,
            None,
            chi_d,
        ),
        (
            "unqualified-update-fires-row-trigger",
            "UPDATE tt SET n = 2 WHERE n = 1",
            true,
            None,
            tt_u,
        ),
    ] {
        let (core, _guard) = new_core(&format!("sql80-trg-cancel-{label}"));
        let mut triggers = vec![
            "CREATE TRIGGER g1 AFTER UPDATE ON s.chi FOR EACH ROW EXECUTE FUNCTION trg()",
            "CREATE TRIGGER g2 AFTER TRUNCATE ON s.chi FOR EACH STATEMENT EXECUTE FUNCTION trg()",
        ];
        triggers.extend_from_slice(extra_triggers);
        trigger_world(&core, &triggers);
        let mut session = ddl_session();
        if path {
            core.execute_sql_in_session(
                &ctx("alice"),
                &mut session,
                "SET search_path TO s, public",
            )
            .expect("search_path");
        }
        let mut txn = core.new_session_transaction();
        begin(&core, &mut session, &mut txn);
        tx_ok(
            &core,
            &mut session,
            &mut txn,
            "ALTER TABLE audit ADD COLUMN z INTEGER",
        );
        tx_ok(&core, &mut session, &mut txn, "SAVEPOINT sp");
        let r = {
            let _scope = InterruptScope::install(Box::new(|| Some(InterruptReason::UserCancel)));
            tx(&core, &mut session, &mut txn, sql)
        };
        assert_eq!(r.expect_err(label).wire_code(), "57014", "{label}");
        assert_eq!(txn.status(), TransactionStatus::Failed, "{label}");
        tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO sp");
        assert_eq!(txn.status(), TransactionStatus::InTransaction, "{label}");
        // 復帰後は同じ文を中断なしで実行でき、期待どおりの結果になる（中断の状態が残らない）。
        let again = tx(&core, &mut session, &mut txn, sql);
        assert_eq!(
            again.as_ref().err().map(|e| e.wire_code()),
            expected,
            "{label}: {again:?}"
        );
        tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
        assert_eq!(
            read_rows(&core, "alice", "SELECT n FROM audit"),
            Ok(0),
            "{label}"
        );
    }
}

/// 名前を解決しない文では、非表の関係キーの収集（走査）が走らない。中断確認の poll の回数で観測する:
/// 先頭コメント付きの `ROLLBACK TO`・`COMMIT`・`SELECT 1` は 0 回、未修飾の関係名を持つ文は走査で 1 回以上。
/// 完全修飾名だけの文の判定は `statement_may_resolve_names` の単体テストが固定する。
#[test]
fn name_free_statements_do_not_scan_the_catalog_in_a_ddl_transaction() {
    use engine::interrupt::InterruptScope;
    use std::cell::Cell;
    use std::rc::Rc;
    let (core, _guard) = new_core("sql80-no-scan");
    let mut session = ddl_session();
    for sql in [
        "CREATE SCHEMA s",
        "CREATE TABLE audit (n INTEGER)",
        "CREATE VIEW vv AS SELECT n FROM audit",
        "CREATE SEQUENCE sq",
        "SET search_path TO s, public",
    ] {
        core.execute_sql_in_session(&ctx("alice"), &mut session, sql)
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    }
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER TABLE audit ADD COLUMN z INTEGER",
    );
    tx_ok(&core, &mut session, &mut txn, "SAVEPOINT sp");
    fn polls<'a>(
        core: &'a EngineCore,
        session: &mut SessionState,
        txn: &mut SessionTransaction<'a>,
        sql: &str,
    ) -> u32 {
        let calls = Rc::new(Cell::new(0u32));
        let seen = Rc::clone(&calls);
        let _scope = InterruptScope::install(Box::new(move || {
            seen.set(seen.get() + 1);
            None
        }));
        let r = tx(core, session, txn, sql);
        assert!(r.is_ok(), "{sql}: {r:?}");
        calls.get()
    }
    assert_eq!(polls(&core, &mut session, &mut txn, "-- c\nSELECT 1"), 0);
    assert!(polls(&core, &mut session, &mut txn, "SELECT n FROM audit") >= 1);
    assert_eq!(
        polls(&core, &mut session, &mut txn, "/* c */ ROLLBACK TO sp"),
        0
    );
    assert_eq!(polls(&core, &mut session, &mut txn, "-- c\n commit"), 0);
}

/// 引用付きで書いた SQL 値関数・予約語由来の名前（`"current_date"`・`"null"`・`"user"` 等。字句解析では `QuotedNull` など）の
/// 同名表でも、DDL 済みの Tx の未修飾名は `search_path = public, s` の先順位の `public` の新しい表へ解決され、
/// 後順位の確定済み `s` の同名表は不変（INSERT・UPDATE・DELETE・TRUNCATE・SELECT。Issue #3546・PR 指摘）。
/// `"current_date"`・`"null"` 等（字句解析では `QuotedNull`）は SCHEMA 配下に表を作れず（`0A000`）、この形の統合テストにできない。
/// 走査の要否が解決側と同じ集合になることは `catalog/dependency.rs` の単体テスト（`statements_that_resolve_names_...`）が固定する。
#[test]
// intentional: docs/design/explicit-transaction.md
// 根拠は同文書の「決定（#3729。2026-12-03 オーナー）」。PG17 は受理するが本実装は `0A000`。
fn quoted_reserved_word_table_names_resolve_to_the_earlier_path_table_after_ddl() {
    // SCHEMA 配下に作れない名前（`"current_date"` 等は `0A000`）は対象外。作れた名前は必ず検証し、1 つも作れなければ失敗する。
    let mut exercised: Vec<&str> = Vec::new();
    for (i, name) in [
        "true",
        "false",
        "null",
        "user",
        "current_user",
        "session_user",
        "current_date",
        "current_timestamp",
    ]
    .into_iter()
    .enumerate()
    {
        let (core, _guard) = new_core(&format!("sql80-quoted-name-{i}"));
        let c = ctx("alice");
        let mut session = ddl_session();
        // 引用付きの修飾名（`s."x"`）は字句解析できないため、`search_path` で s 配下に作る。
        let mut skipped = false;
        for sql in [
            "CREATE SCHEMA s".to_string(),
            "SET search_path TO s, public".to_string(),
            format!("CREATE TABLE \"{name}\" (n INTEGER)"),
            format!("INSERT INTO \"{name}\" (n) VALUES (1) USING OPERATION_ID 'q-seed-{i}'"),
            "SET search_path TO public, s".to_string(),
        ] {
            match core.execute_sql_in_session(&c, &mut session, &sql) {
                Ok(_) => {}
                Err(e) if e.wire_code() == "0A000" && sql.starts_with("CREATE TABLE") => {
                    skipped = true;
                    break;
                }
                Err(e) => panic!("{name}: {sql}: {e:?}"),
            }
        }
        if skipped {
            continue;
        }
        exercised.push(name);
        let mut txn = core.new_session_transaction();
        begin(&core, &mut session, &mut txn);
        tx_ok(
            &core,
            &mut session,
            &mut txn,
            &format!("CREATE TABLE \"{name}\" (n INTEGER)"),
        );
        tx_ok(
            &core,
            &mut session,
            &mut txn,
            &format!("INSERT INTO \"{name}\" (n) VALUES (7) USING OPERATION_ID 'q-ins-{i}'"),
        );
        assert_eq!(
            tx_rows(
                &core,
                &mut session,
                &mut txn,
                &format!("SELECT n FROM \"{name}\" WHERE n = 7")
            ),
            1,
            "{name}: select"
        );
        assert_eq!(
            affected(tx_ok(
                &core,
                &mut session,
                &mut txn,
                &format!("UPDATE \"{name}\" SET n = 8 WHERE n = 7")
            )),
            1,
            "{name}: update"
        );
        assert_eq!(
            affected(tx_ok(
                &core,
                &mut session,
                &mut txn,
                &format!("DELETE FROM \"{name}\" WHERE n = 8")
            )),
            1,
            "{name}: delete"
        );
        tx_ok(
            &core,
            &mut session,
            &mut txn,
            &format!("INSERT INTO \"{name}\" (n) VALUES (9) USING OPERATION_ID 'q-ins2-{i}'"),
        );
        tx_ok(
            &core,
            &mut session,
            &mut txn,
            &format!("TRUNCATE \"{name}\""),
        );
        tx_ok(&core, &mut session, &mut txn, "COMMIT");
        // 先順位の public の表は空（TRUNCATE が効いた）。後順位の s の表は不変（1 行・値 1）。
        assert_eq!(
            read_rows_in(&core, &session, &format!("SELECT n FROM \"{name}\"")),
            Ok(0),
            "{name}: public"
        );
        let mut only_s = session.clone();
        core.execute_sql_in_session(&c, &mut only_s, "SET search_path TO s")
            .expect("search_path");
        assert_eq!(
            read_rows_in(
                &core,
                &only_s,
                &format!("SELECT n FROM \"{name}\" WHERE n = 1")
            ),
            Ok(1),
            "{name}: s unchanged"
        );
    }
    assert!(
        !exercised.is_empty(),
        "no quoted name could be created inside a schema"
    );
}

/// `CREATE MATERIALIZED VIEW` を積んだ Tx の基底表への UPDATE・DELETE・TRUNCATE は、autocommit と同じ結果になる
/// （マテビューは作成時点のスナップショットのまま、基底表だけが変わる。COMMIT 後も壊れない）。
#[test]
fn dml_on_the_base_table_after_create_materialized_view_matches_autocommit() {
    let observe = |core: &EngineCore, session: &mut SessionState| {
        let c = ctx("alice");
        let mut q = |sql: &str| match core.execute_sql_in_session(&c, session, sql) {
            Ok(SqlOutcome::Query(r)) => Ok(r.rows.len()),
            Ok(o) => panic!("{sql}: {o:?}"),
            Err(e) => Err(e.wire_code()),
        };
        (q("SELECT n FROM base"), q("SELECT n FROM mv"))
    };
    let setup = [
        "CREATE TABLE base (n INTEGER)",
        "INSERT INTO base (n) VALUES (1) USING OPERATION_ID 'mv-1'",
        "INSERT INTO base (n) VALUES (2) USING OPERATION_ID 'mv-2'",
        "INSERT INTO base (n) VALUES (3) USING OPERATION_ID 'mv-3'",
    ];
    let steps = [
        "CREATE MATERIALIZED VIEW mv AS SELECT n FROM base",
        "UPDATE base SET n = 10 WHERE n = 1",
        "DELETE FROM base WHERE n = 2",
        "TRUNCATE base",
    ];
    // autocommit の基準。
    let (core, _g) = new_core("sql80-mv-dml-auto");
    let mut session = ddl_session();
    for sql in setup.iter().chain(steps.iter()) {
        core.execute_sql_in_session(&ctx("alice"), &mut session, sql)
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    }
    let expected = observe(&core, &mut session);
    // 明示 Tx（同じ文列を 1 つの Tx で）。
    let (core2, _g2) = new_core("sql80-mv-dml-tx");
    let mut session2 = ddl_session();
    for sql in setup {
        core2
            .execute_sql_in_session(&ctx("alice"), &mut session2, sql)
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    }
    let mut txn = core2.new_session_transaction();
    begin(&core2, &mut session2, &mut txn);
    for sql in steps {
        tx_ok(&core2, &mut session2, &mut txn, sql);
    }
    tx_ok(&core2, &mut session2, &mut txn, "COMMIT");
    assert_eq!(observe(&core2, &mut session2), expected);
}

/// DDL 後の `EXPLAIN` は受理する（`UPDATE`・`DELETE`・`TRUNCATE` は Issue #3546、`EXPLAIN` は Issue #3550 で受理に移した）。
/// 各形の網羅は `sql3550_txn_explain_copy.rs`。
#[test]
fn explain_after_ddl_is_accepted() {
    let (core, _guard) = new_core("sql80-post-ddl-gate");
    let mut session = ddl_session();
    core.execute_sql_in_session(&ctx("alice"), &mut session, CREATE_T)
        .expect("create");
    let sql = "EXPLAIN SELECT id FROM t";
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE INDEX t_body ON t (body)",
    );
    assert!(
        matches!(
            tx_ok(&core, &mut session, &mut txn, sql),
            SqlOutcome::Explain(_)
        ),
        "{sql}"
    );
    assert_eq!(txn.status(), TransactionStatus::InTransaction);
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
}

/// テナント指定の Tx 内実行（越境試験用）。
fn txt<'a>(
    core: &'a EngineCore,
    tenant: &str,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> Result<SqlOutcome, SqlSurfaceError> {
    core.execute_sql_in_txn(&ctx(tenant), session, txn, sql)
}

fn affected(o: SqlOutcome) -> u64 {
    match o {
        SqlOutcome::Update(u) => u.rows_affected,
        SqlOutcome::Delete(d) => d.rows_affected,
        SqlOutcome::Returning(r) => r.rows_affected,
        other => panic!("expected a DML outcome, got {other:?}"),
    }
}

/// `RETURNING` 付き DML の結果（投影列・返却行）を取り出す。
fn returning_of(o: SqlOutcome) -> engine::sql::exec::QueryResult {
    match o {
        SqlOutcome::Returning(r) => {
            assert_eq!(r.result.rows.len() as u64, r.rows_affected);
            r.result
        }
        other => panic!("expected a RETURNING outcome, got {other:?}"),
    }
}

fn seed_three_tenants(core: &EngineCore) {
    let mut session = ddl_session();
    core.execute_sql_in_session(&ctx("alice"), &mut session, CREATE_T)
        .expect("create");
    for (tenant, base) in [("alice", 10u64), ("bob", 20), ("carol", 30)] {
        for i in 0..2 {
            let id = base + i;
            let sql = format!(
                "INSERT INTO t (id, body) VALUES ({id}, 'x') USING OPERATION_ID 'seed-{tenant}-{id}'"
            );
            core.execute_sql_in_session(&ctx(tenant), &mut SessionState::default(), &sql)
                .expect("seed");
        }
    }
}

#[test]
fn backfill_update_after_add_column_commits_and_rolls_back() {
    // Issue #3546（SQL-80）: ADD COLUMN の直後の UPDATE（バックフィル）と SET NOT NULL が同じ Tx で通る。
    let (core, _guard) = new_core("sql80-backfill");
    seed_three_tenants(&core);
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER TABLE t ADD COLUMN c TEXT",
    );
    // alice の行だけが対象（件数にも他テナントの行は現れない）。
    assert_eq!(
        affected(tx_ok(
            &core,
            &mut session,
            &mut txn,
            "UPDATE t SET c = 'z' WHERE id > 0"
        )),
        2
    );
    // SET NOT NULL は全テナントの既存行を走査する（他テナントの行は NULL のままなので、ここでは付けない。
    // 単一テナントの版は `backfill_then_set_not_null_commits` が固定する）。
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(
        read_rows(&core, "alice", "SELECT id FROM t WHERE c = 'z'"),
        Ok(2)
    );
    assert_eq!(
        read_rows(&core, "bob", "SELECT id FROM t WHERE c = 'z'"),
        Ok(0)
    );
    assert_eq!(
        read_rows(&core, "carol", "SELECT id FROM t WHERE c = 'z'"),
        Ok(0)
    );

    // ROLLBACK 版: 列も値も残らない。
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER TABLE t ADD COLUMN d TEXT",
    );
    assert_eq!(
        affected(tx_ok(
            &core,
            &mut session,
            &mut txn,
            "UPDATE t SET d = 'q' WHERE id > 0"
        )),
        2
    );
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    assert!(read_rows(&core, "alice", "SELECT d FROM t").is_err());
}

#[test]
fn backfill_then_set_not_null_commits() {
    // Issue #3546（SQL-80）: 単一テナントの表で ADD COLUMN、UPDATE（バックフィル）、SET NOT NULL が同じ Tx で通り、
    // ROLLBACK では何も残らない。
    let (core, _guard) = new_core("sql80-backfill-nn");
    let mut session = ddl_session();
    core.execute_sql_in_session(&ctx("alice"), &mut session, CREATE_T)
        .expect("create");
    for id in [1u64, 2] {
        let sql = format!(
            "INSERT INTO t (id, body) VALUES ({id}, 'x') USING OPERATION_ID 'seed-nn-{id}'"
        );
        core.execute_sql_in_session(&ctx("alice"), &mut SessionState::default(), &sql)
            .expect("seed");
    }
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER TABLE t ADD COLUMN c TEXT",
    );
    assert_eq!(
        affected(tx_ok(
            &core,
            &mut session,
            &mut txn,
            "UPDATE t SET c = 'z' WHERE id > 0"
        )),
        2
    );
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER TABLE t ALTER COLUMN c SET NOT NULL",
    );
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(
        read_rows(&core, "alice", "SELECT id FROM t WHERE c = 'z'"),
        Ok(2)
    );
}

#[test]
fn update_delete_truncate_after_create_table_and_index() {
    let (core, _guard) = new_core("sql80-dml-after-ddl");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, CREATE_T);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE UNIQUE INDEX t_body_u ON t (body)",
    );
    for i in 1..=3u64 {
        tx_ok(&core, &mut session, &mut txn, &insert(i, &format!("b{i}")));
    }
    // 単一行・述語形の UPDATE。
    assert_eq!(
        affected(tx_ok(
            &core,
            &mut session,
            &mut txn,
            "UPDATE t SET body = 'u1' WHERE id = 1"
        )),
        1
    );
    assert_eq!(
        affected(tx_ok(
            &core,
            &mut session,
            &mut txn,
            "UPDATE t SET body = 'u2' WHERE id > 1 AND body = 'b2'"
        )),
        1
    );
    // RETURNING 付き（UPDATE 後の値が返る）。
    let r = returning_of(tx_ok(
        &core,
        &mut session,
        &mut txn,
        "UPDATE t SET body = 'u3' WHERE id = 3 RETURNING id, body",
    ));
    assert_eq!(r.columns.len(), 2);
    assert_eq!(r.rows.len(), 1);
    assert_eq!(
        r.rows[0].cells[0],
        engine::sql::exec::Cell::SignedInteger(3)
    );
    assert_eq!(
        r.rows[0].cells[1],
        engine::sql::exec::Cell::Text("u3".into())
    );
    // 一意索引の違反（23505）は Tx を Failed にする。
    assert_eq!(
        tx_code(
            &core,
            &mut session,
            &mut txn,
            "UPDATE t SET body = 'u1' WHERE id = 2"
        ),
        "23505"
    );
    assert_eq!(txn.status(), TransactionStatus::Failed);
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    assert_eq!(read_rows(&core, "alice", "SELECT id FROM t"), Err("42P01"));

    // DELETE・TRUNCATE と COMMIT／ROLLBACK。
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, CREATE_T);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE INDEX t_body ON t (body)",
    );
    for i in 1..=3u64 {
        tx_ok(&core, &mut session, &mut txn, &insert(i, &format!("b{i}")));
    }
    assert_eq!(
        affected(tx_ok(
            &core,
            &mut session,
            &mut txn,
            "DELETE FROM t WHERE id = 1"
        )),
        1
    );
    // RETURNING 付き（DELETE 前の値が返る）。
    let r = returning_of(tx_ok(
        &core,
        &mut session,
        &mut txn,
        "DELETE FROM t WHERE body = 'b2' RETURNING id, body",
    ));
    assert_eq!(r.columns.len(), 2);
    assert_eq!(r.rows.len(), 1);
    assert_eq!(
        r.rows[0].cells[0],
        engine::sql::exec::Cell::SignedInteger(2)
    );
    assert_eq!(
        r.rows[0].cells[1],
        engine::sql::exec::Cell::Text("b2".into())
    );
    assert_eq!(
        tx_rows(
            &core,
            &mut session,
            &mut txn,
            "SELECT id FROM t WHERE body = 'b3'"
        ),
        1
    );
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(read_rows(&core, "alice", "SELECT id FROM t"), Ok(1));

    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER TABLE t ADD COLUMN extra TEXT",
    );
    tx_ok(&core, &mut session, &mut txn, "TRUNCATE t");
    assert_eq!(
        tx_rows(&core, &mut session, &mut txn, "SELECT id FROM t"),
        0
    );
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    assert_eq!(read_rows(&core, "alice", "SELECT id FROM t"), Ok(1));
    assert!(read_rows(&core, "alice", "SELECT extra FROM t").is_err());

    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER TABLE t ADD COLUMN extra TEXT",
    );
    tx_ok(&core, &mut session, &mut txn, "TRUNCATE t");
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(read_rows(&core, "alice", "SELECT id FROM t"), Ok(0));
}

#[test]
fn truncate_in_same_txn_as_create_table_keeps_table_and_clears_rows() {
    let (core, _guard) = new_core("sql80-truncate-same-txn");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    // 同一 Tx で作った（未確定の）表へ行を入れてから TRUNCATE する。
    tx_ok(&core, &mut session, &mut txn, CREATE_T);
    for i in 1..=3u64 {
        tx_ok(&core, &mut session, &mut txn, &insert(i, &format!("b{i}")));
    }
    tx_ok(&core, &mut session, &mut txn, "TRUNCATE t");
    // 表は残り、行だけが消える。
    assert_eq!(
        tx_rows(&core, &mut session, &mut txn, "SELECT id FROM t"),
        0
    );
    tx_ok(&core, &mut session, &mut txn, &insert(10, "after"));
    assert_eq!(
        tx_rows(&core, &mut session, &mut txn, "SELECT id FROM t"),
        1
    );
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(read_rows(&core, "alice", "SELECT id FROM t"), Ok(1));
}

/// Issue #3546（PR 指摘）: `search_path` が `public, s` で確定済みの `s.t` があるとき、同じ Tx で作った
/// `public.t` への未修飾 `UPDATE`・`DELETE`・`TRUNCATE` は `public.t` に作用し、`s.t` を変更しない。
#[test]
fn unqualified_dml_after_ddl_targets_the_earlier_path_table_not_a_later_schema_one() {
    // (DML, COMMIT 後の public.t の行数, 同 body='changed' の行数)。
    let cases: [(&str, usize, usize); 3] = [
        ("TRUNCATE t", 0, 0),
        ("DELETE FROM t WHERE id = 1", 0, 0),
        ("UPDATE t SET body = 'changed' WHERE id = 1", 1, 1),
    ];
    for (n, (dml, public_rows, changed_rows)) in cases.into_iter().enumerate() {
        let (core, _guard) = new_core(&format!("sql80-dml-path-order-{n}"));
        let mut session = ddl_session();
        for sql in [
            "CREATE SCHEMA s",
            "CREATE TABLE s.t (id BIGINT PRIMARY KEY, body TEXT)",
            "INSERT INTO s.t (id, body) VALUES (1, 'keep') USING OPERATION_ID 'op-s-1'",
            "SET search_path TO public, s",
        ] {
            core.execute_sql_in_session(&ctx("alice"), &mut session, sql)
                .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        }
        let mut txn = core.new_session_transaction();
        begin(&core, &mut session, &mut txn);
        tx_ok(&core, &mut session, &mut txn, CREATE_T);
        tx_ok(&core, &mut session, &mut txn, &insert(1, "mine"));
        // DML の成功を要求する（拒否や黙った無効化を見逃さない）。
        tx_ok(&core, &mut session, &mut txn, dml);
        tx_ok(&core, &mut session, &mut txn, "COMMIT");
        // COMMIT 後に修飾名で変更先を確認する: 作用したのは public.t だけで、s.t は不変。
        assert_eq!(
            read_rows_in(&core, &session, "SELECT id FROM public.t"),
            Ok(public_rows),
            "{dml}"
        );
        assert_eq!(
            read_rows_in(
                &core,
                &session,
                "SELECT id FROM public.t WHERE body = 'changed'"
            ),
            Ok(changed_rows),
            "{dml}"
        );
        assert_eq!(
            read_rows_in(&core, &session, "SELECT id FROM s.t WHERE body = 'keep'"),
            Ok(1),
            "{dml}"
        );
        assert_eq!(
            read_rows_in(&core, &session, "SELECT id FROM s.t"),
            Ok(1),
            "{dml}"
        );
    }
}

/// Issue #3546（PR 指摘）: 先順位の `public` に同じ Tx で作ったビュー・SEQUENCE があるとき、未修飾の
/// `UPDATE`・`DELETE`・`TRUNCATE` は後順位の確定済み `s.t` へ落ちず、`s.t` は変更されない。
#[test]
fn unqualified_dml_after_view_or_sequence_never_falls_through_to_a_later_schema_table() {
    let shadows = [
        "CREATE VIEW t AS SELECT id, body FROM base",
        "CREATE SEQUENCE t",
    ];
    let dmls = [
        "TRUNCATE t",
        "DELETE FROM t WHERE id = 1",
        "UPDATE t SET body = 'changed' WHERE id = 1",
    ];
    for (i, shadow) in shadows.into_iter().enumerate() {
        for (j, dml) in dmls.into_iter().enumerate() {
            let (core, _guard) = new_core(&format!("sql80-dml-shadow-{i}-{j}"));
            let mut session = ddl_session();
            for sql in [
                "CREATE SCHEMA s",
                "CREATE TABLE s.t (id BIGINT PRIMARY KEY, body TEXT)",
                "INSERT INTO s.t (id, body) VALUES (1, 'keep') USING OPERATION_ID 'op-s-1'",
                "SET search_path TO public, s",
            ] {
                core.execute_sql_in_session(&ctx("alice"), &mut session, sql)
                    .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
            }
            let mut txn = core.new_session_transaction();
            begin(&core, &mut session, &mut txn);
            tx_ok(
                &core,
                &mut session,
                &mut txn,
                "CREATE TABLE base (id BIGINT PRIMARY KEY, body TEXT)",
            );
            tx_ok(&core, &mut session, &mut txn, shadow);
            // 先順位の関係が名前を占めるため、DML はその関係へ解決されて拒否される（`s.t` へ落ちて成功しない）。
            let rejected = tx(&core, &mut session, &mut txn, dml);
            assert!(
                rejected.is_err(),
                "{shadow} / {dml}: resolved to a later-path table: {rejected:?}"
            );
            assert_eq!(txn.status(), TransactionStatus::Failed);
            let _ = tx(&core, &mut session, &mut txn, "COMMIT");
            assert_eq!(
                read_rows_in(&core, &session, "SELECT id FROM s.t WHERE body = 'keep'"),
                Ok(1),
                "{shadow} / {dml}"
            );
            assert_eq!(
                read_rows_in(&core, &session, "SELECT id FROM s.t"),
                Ok(1),
                "{shadow} / {dml}"
            );
        }
    }
}

/// Issue #3546（PR 指摘）: 疑似列 `id` を持つ従来方式（`RowIdentity::LegacyId`）の表でも、DDL 後の
/// 単一行形・`RETURNING` 付きの `UPDATE`・`DELETE` が共有 write txn の表スキーマで動く。
#[test]
fn update_delete_returning_after_ddl_on_a_legacy_id_table() {
    let (core, _guard) = new_core("sql80-dml-legacy-id");
    let mut session = ddl_session();
    core.execute_sql_in_session_legacy(&ctx("alice"), &mut session, "CREATE TABLE lt (body TEXT)")
        .expect("create legacy table");
    for i in 1..=4u64 {
        core.execute_sql_in_session(
            &ctx("alice"),
            &mut session,
            &format!(
                "INSERT INTO lt (id, body) VALUES ({i}, 'b{i}') USING OPERATION_ID 'op-lt-{i}'"
            ),
        )
        .expect("seed");
    }
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER TABLE lt ADD COLUMN extra TEXT",
    );
    assert_eq!(
        affected(tx_ok(
            &core,
            &mut session,
            &mut txn,
            "UPDATE lt SET body = 'u1', extra = 'e' WHERE id = 1"
        )),
        1
    );
    let r = returning_of(tx_ok(
        &core,
        &mut session,
        &mut txn,
        "UPDATE lt SET body = 'u2' WHERE id = 2 RETURNING id, body, extra",
    ));
    assert_eq!(r.rows.len(), 1);
    assert_eq!(r.rows[0].cells[0], engine::sql::exec::Cell::Integer(2));
    assert_eq!(
        r.rows[0].cells[1],
        engine::sql::exec::Cell::Text("u2".into())
    );
    assert_eq!(
        affected(tx_ok(
            &core,
            &mut session,
            &mut txn,
            "DELETE FROM lt WHERE id = 3"
        )),
        1
    );
    let r = returning_of(tx_ok(
        &core,
        &mut session,
        &mut txn,
        "DELETE FROM lt WHERE id = 4 RETURNING id, body",
    ));
    assert_eq!(r.rows.len(), 1);
    assert_eq!(
        r.rows[0].cells[1],
        engine::sql::exec::Cell::Text("b4".into())
    );
    assert_eq!(
        tx_rows(&core, &mut session, &mut txn, "SELECT id FROM lt"),
        2
    );
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    assert_eq!(read_rows(&core, "alice", "SELECT id FROM lt"), Ok(4));
}

fn read_rows_in(
    core: &EngineCore,
    session: &SessionState,
    sql: &str,
) -> Result<usize, &'static str> {
    let mut s = session.clone();
    match core.execute_sql_in_session(&ctx("alice"), &mut s, sql) {
        Ok(SqlOutcome::Query(result)) => Ok(result.rows.len()),
        Ok(other) => panic!("expected Query, got {other:?}"),
        Err(e) => Err(e.wire_code()),
    }
}

#[test]
fn dml_after_ddl_never_crosses_tenants() {
    let (core, _guard) = new_core("sql80-dml-tenants");
    seed_three_tenants(&core);
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    let t = "alice";
    txt(
        &core,
        t,
        &mut session,
        &mut txn,
        "ALTER TABLE t ADD COLUMN c TEXT",
    )
    .expect("alter");
    // 同一 Tx で追加した列 c を RETURNING で束縛でき、alice の行だけが返る。
    let r = returning_of(
        txt(
            &core,
            t,
            &mut session,
            &mut txn,
            "UPDATE t SET c = 'a' WHERE id > 0 RETURNING id, c",
        )
        .expect("upd"),
    );
    assert_eq!(r.columns.len(), 2);
    let mut ids: Vec<engine::sql::exec::Cell> = r.rows.iter().map(|x| x.cells[0].clone()).collect();
    ids.sort_by_key(|c| format!("{c:?}"));
    assert_eq!(
        ids,
        vec![
            engine::sql::exec::Cell::SignedInteger(10),
            engine::sql::exec::Cell::SignedInteger(11)
        ]
    );
    for row in &r.rows {
        assert_eq!(row.cells[1], engine::sql::exec::Cell::Text("a".into()));
    }
    // DELETE の RETURNING は削除前（UPDATE 後）の値を返す。
    let r = returning_of(
        txt(
            &core,
            t,
            &mut session,
            &mut txn,
            "DELETE FROM t WHERE id > 0 RETURNING id, c",
        )
        .expect("del"),
    );
    let mut ids: Vec<engine::sql::exec::Cell> = r.rows.iter().map(|x| x.cells[0].clone()).collect();
    ids.sort_by_key(|c| format!("{c:?}"));
    assert_eq!(
        ids,
        vec![
            engine::sql::exec::Cell::SignedInteger(10),
            engine::sql::exec::Cell::SignedInteger(11)
        ]
    );
    for row in &r.rows {
        assert_eq!(row.cells[1], engine::sql::exec::Cell::Text("a".into()));
    }
    // bob の行（id 20）は件数にも結果にも現れない。
    assert_eq!(
        affected(
            txt(
                &core,
                t,
                &mut session,
                &mut txn,
                "UPDATE t SET c = 'a' WHERE id = 20"
            )
            .expect("upd")
        ),
        0
    );
    txt(&core, t, &mut session, &mut txn, "TRUNCATE t").expect("truncate");
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    for tenant in ["alice", "bob", "carol"] {
        assert_eq!(
            read_rows(&core, tenant, "SELECT id FROM t"),
            Ok(2),
            "{tenant} rolled back"
        );
    }

    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    txt(
        &core,
        t,
        &mut session,
        &mut txn,
        "ALTER TABLE t ADD COLUMN c TEXT",
    )
    .expect("alter");
    // alice の行を 1 件だけ消して 1 件残し、TRUNCATE が実際に残りを消すことを確かめる。
    txt(
        &core,
        t,
        &mut session,
        &mut txn,
        "DELETE FROM t WHERE id = 10",
    )
    .expect("del");
    assert_eq!(
        tx_rows(&core, &mut session, &mut txn, "SELECT id FROM t"),
        1,
        "one alice row remains before TRUNCATE"
    );
    txt(&core, t, &mut session, &mut txn, "TRUNCATE t").expect("truncate");
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(read_rows(&core, "alice", "SELECT id FROM t"), Ok(0));
    assert_eq!(
        read_rows(&core, "bob", "SELECT id FROM t"),
        Ok(2),
        "bob untouched"
    );
    assert_eq!(
        read_rows(&core, "carol", "SELECT id FROM t"),
        Ok(2),
        "carol untouched"
    );
}

#[test]
fn dml_rolled_back_after_ddl_does_not_leak_stale_state() {
    // V4: ROLLBACK 後に世代を再利用しても、write txn から読んだ内容が別セッションへ漏れない。
    let (core, _guard) = new_core("sql80-dml-v4");
    seed_three_tenants(&core);
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER TABLE t ADD COLUMN c TEXT",
    );
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "UPDATE t SET c = 'a' WHERE id > 0",
    );
    tx_ok(&core, &mut session, &mut txn, "DELETE FROM t WHERE id > 0");
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    for tenant in ["alice", "bob", "carol"] {
        assert_eq!(read_rows(&core, tenant, "SELECT id FROM t"), Ok(2));
        assert!(read_rows(&core, tenant, "SELECT c FROM t").is_err());
    }
    // 世代を再利用させる: 取り消した列 c とは別の列 d を確定し、値も変える。
    core.execute_sql_in_session(
        &ctx("alice"),
        &mut session,
        "ALTER TABLE t ADD COLUMN d INTEGER",
    )
    .expect("alter d");
    core.execute_sql_in_session(
        &ctx("alice"),
        &mut session,
        "UPDATE t SET d = 5 WHERE id = 10",
    )
    .expect("update d");
    for tenant in ["alice", "bob", "carol"] {
        assert_eq!(read_rows(&core, tenant, "SELECT id FROM t"), Ok(2));
        assert!(
            read_rows(&core, tenant, "SELECT c FROM t").is_err(),
            "{tenant}: rolled back column must not appear"
        );
        let expect = usize::from(tenant == "alice");
        assert_eq!(
            read_rows(&core, tenant, "SELECT id FROM t WHERE d = 5"),
            Ok(expect),
            "{tenant}: committed column d and value visible only to the owner"
        );
    }
}

#[test]
fn dml_forms_with_real_table_sources_accepted_after_ddl() {
    // `UPDATE ... FROM`（Issue #3718）・`DELETE ... USING`（Issue #3735）は実表だけの形を受理する（束縛・実行とも共有
    // write txn のスキーマを読む）。0 件の更新・削除で、DDL を積んでいない Tx と同じタグになる。
    let (core, _guard) = new_core("sql80-dml-accepted");
    let mut session = ddl_session();
    core.execute_sql_in_session(&ctx("alice"), &mut session, CREATE_T)
        .expect("create");
    core.execute_sql_in_session(
        &ctx("alice"),
        &mut session,
        "CREATE TABLE u (id BIGINT PRIMARY KEY, body TEXT)",
    )
    .expect("create u");
    for (sql, expected) in [
        (
            "UPDATE t SET body = u.body FROM u WHERE t.id = u.id",
            SqlOutcome::Update(engine::sql::exec::UpdateOutcome { rows_affected: 0 }),
        ),
        (
            "DELETE FROM t USING u WHERE t.id = u.id",
            SqlOutcome::Delete(engine::sql::exec::DeleteOutcome { rows_affected: 0 }),
        ),
    ] {
        let mut txn = core.new_session_transaction();
        begin(&core, &mut session, &mut txn);
        tx_ok(
            &core,
            &mut session,
            &mut txn,
            "ALTER TABLE t ADD COLUMN extra TEXT",
        );
        assert_eq!(tx_ok(&core, &mut session, &mut txn, sql), expected, "{sql}");
        tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    }
}

#[test]
fn reads_after_a_drop_see_the_remaining_tables() {
    // Issue #3549: DROP の後、消した表への参照は 42P01、残っている表への参照は受理される。
    let (core, _guard) = new_core("sql80-after-drop");
    let mut session = ddl_session();
    for sql in [CREATE_T, "CREATE TABLE u (id BIGINT PRIMARY KEY)"] {
        core.execute_sql_in_session(&ctx("alice"), &mut session, sql)
            .expect(sql);
    }
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "DROP TABLE t");
    assert_eq!(
        tx_code(&core, &mut session, &mut txn, "SELECT id FROM t"),
        "42P01"
    );
    assert_eq!(txn.status(), TransactionStatus::Failed);
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "DROP TABLE t");
    assert_eq!(
        tx_rows(&core, &mut session, &mut txn, "SELECT id FROM u"),
        0
    );
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    assert_eq!(read_rows(&core, "alice", "SELECT id FROM t"), Ok(0));
}

#[test]
fn ddl_counts_toward_the_statement_limit() {
    use engine::sql::transaction::TransactionLimits;
    let (core, _guard) = new_core("sql80-statement-limit");
    let core = core.with_transaction_limits(TransactionLimits {
        max_duration: std::time::Duration::from_secs(20),
        max_statements: 2,
    });
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, CREATE_T);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE INDEX t_body ON t (body)",
    );
    assert_eq!(
        tx_code(&core, &mut session, &mut txn, "DROP INDEX t_body"),
        "54000"
    );
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
}

#[test]
fn create_if_not_exists_sees_this_transactions_own_table() {
    let (core, _guard) = new_core("sql80-if-not-exists");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, CREATE_T);
    // 同じ Tx で作った表は存在する（no-op で成功）。
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE TABLE IF NOT EXISTS t (id BIGINT PRIMARY KEY, body TEXT)",
    );
    tx_ok(&core, &mut session, &mut txn, "DROP TABLE t");
    // DROP した表は存在しない（作成される）。
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE TABLE IF NOT EXISTS t (id BIGINT PRIMARY KEY, other INTEGER)",
    );
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(read_rows(&core, "alice", "SELECT other FROM t"), Ok(0));
}

#[test]
fn generation_reuse_after_rollback_does_not_leak_stale_declarations() {
    // 世代番号は ROLLBACK 後の次の commit で再利用されうる。Tx 内で作った索引・表の宣言が、別セッションの
    // 読み取り・後続の作成に漏れない（V4。世代を鍵にするキャッシュに write txn の内容を載せない）。
    let (core, _guard) = new_core("sql80-generation-reuse");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, CREATE_T);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE INDEX t_body ON t (body)",
    );
    tx_ok(&core, &mut session, &mut txn, &insert(1, "a"));
    assert_eq!(
        tx_rows(
            &core,
            &mut session,
            &mut txn,
            "SELECT id FROM t WHERE body = 'a'"
        ),
        1
    );
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    core.execute_sql_in_session(
        &ctx("alice"),
        &mut session,
        "CREATE TABLE t (id BIGINT PRIMARY KEY, body TEXT, extra INTEGER)",
    )
    .expect("recreate with another shape");
    core.execute_sql_in_session(
        &ctx("alice"),
        &mut session,
        "INSERT INTO t (id, body, extra) VALUES (7, 'z', 1) USING OPERATION_ID 'op-gen'",
    )
    .expect("insert");
    assert_eq!(
        read_rows(&core, "bob", "SELECT id FROM t WHERE body = 'a'"),
        Ok(0)
    );
    assert_eq!(
        read_rows(&core, "alice", "SELECT id FROM t WHERE body = 'a'"),
        Ok(0)
    );
    assert_eq!(
        read_rows(&core, "alice", "SELECT id FROM t WHERE body = 'z'"),
        Ok(1)
    );
}
#[test]
fn hnsw_and_gin_declarations_in_a_transaction_do_not_outlive_a_rollback() {
    // V4（P0）: Tx 内で宣言した HNSW・GIN 索引と、その上の検索結果が、ROLLBACK 後に別セッションの検索へ
    // 漏れない（世代を鍵にするキャッシュに write txn の内容を載せない）。
    let (core, _guard) = new_core("sql80-hnsw-gin");
    let mut session = ddl_session();
    core.execute_sql_in_session(
        &ctx("alice"),
        &mut session,
        "CREATE TABLE d (id BIGINT PRIMARY KEY, v VECTOR(2), j JSONB)",
    )
    .expect("create");
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE INDEX d_v ON d USING hnsw (v)",
    );
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE INDEX d_j ON d USING gin (j)",
    );
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "INSERT INTO d (id, v, j) VALUES (1, '[1.0, 0.0]', '{\"k\": 1}') USING OPERATION_ID 'hg-1'",
    );
    assert_eq!(
        tx_rows(
            &core,
            &mut session,
            &mut txn,
            "SELECT id FROM d ORDER BY v <=> '[1.0, 0.0]' LIMIT 3"
        ),
        1
    );
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    // 別セッションの検索は、Tx 内の行・索引宣言の影響を受けない。
    assert_eq!(
        read_rows(
            &core,
            "alice",
            "SELECT id FROM d ORDER BY v <=> '[1.0, 0.0]' LIMIT 3"
        ),
        Ok(0)
    );
    core.execute_sql_in_session(
        &ctx("alice"),
        &mut session,
        "INSERT INTO d (id, v, j) VALUES (2, '[0.0, 1.0]', '{\"k\": 2}') USING OPERATION_ID 'hg-2'",
    )
    .expect("insert after rollback");
    assert_eq!(
        read_rows(
            &core,
            "alice",
            "SELECT id FROM d ORDER BY v <=> '[1.0, 0.0]' LIMIT 3"
        ),
        Ok(1)
    );
}

#[test]
fn rows_inserted_into_a_table_touched_in_the_transaction_stay_tenant_scoped() {
    // RLS: 表は共有・行は不可視。別テナントの Tx が DDL を積んでも、SELECT は自テナントの行だけを返す。
    let (core, _guard) = new_core("sql80-rls");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, CREATE_T);
    tx_ok(&core, &mut session, &mut txn, &insert(1, "a"));
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    let mut bob_session = ddl_session();
    let mut bob_txn = core.new_session_transaction();
    let bob = ctx("bob");
    core.execute_sql_in_txn(&bob, &mut bob_session, &mut bob_txn, "BEGIN")
        .expect("begin");
    core.execute_sql_in_txn(
        &bob,
        &mut bob_session,
        &mut bob_txn,
        "CREATE INDEX t_body ON t (body)",
    )
    .expect("bob index");
    core.execute_sql_in_txn(
        &bob,
        &mut bob_session,
        &mut bob_txn,
        "INSERT INTO t (id, body) VALUES (2, 'b') USING OPERATION_ID 'bob-1'",
    )
    .expect("bob insert");
    match core
        .execute_sql_in_txn(&bob, &mut bob_session, &mut bob_txn, "SELECT id FROM t")
        .expect("bob select")
    {
        SqlOutcome::Query(result) => assert_eq!(result.rows.len(), 1),
        other => panic!("expected Query, got {other:?}"),
    }
    core.execute_sql_in_txn(&bob, &mut bob_session, &mut bob_txn, "COMMIT")
        .expect("bob commit");
    assert_eq!(read_rows(&core, "alice", "SELECT id FROM t"), Ok(1));
    assert_eq!(read_rows(&core, "bob", "SELECT id FROM t"), Ok(1));
}

#[test]
fn a_second_writer_waits_and_does_not_observe_the_pending_table() {
    // 別セッションの同名 CREATE は writer の待機で `55P03` になり、COMMIT 前の表の存在を漏らさない。
    let (core, _guard) = new_core("sql80-second-writer");
    let core = core.with_write_lock_wait(std::time::Duration::from_millis(50));
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, CREATE_T);
    let mut other = ddl_session();
    assert_eq!(
        core.execute_sql_in_session(&ctx("bob"), &mut other, CREATE_T)
            .expect_err("second writer")
            .wire_code(),
        "55P03"
    );
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    core.execute_sql_in_session(&ctx("bob"), &mut other, CREATE_T)
        .expect("create after the writer is released");
}
#[test]
fn deferred_foreign_key_violation_on_tables_created_in_the_transaction_fails_the_commit() {
    // 親子を同じ Tx で作り、`INITIALLY DEFERRED` の FK 違反は COMMIT で `23503`。何も残らない。
    let (core, _guard) = new_core("sql80-deferred-fk");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE TABLE p (id BIGINT PRIMARY KEY)",
    );
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE TABLE c (id BIGINT PRIMARY KEY, pid BIGINT REFERENCES p DEFERRABLE INITIALLY DEFERRED)",
    );
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "INSERT INTO c (id, pid) VALUES (1, 99) USING OPERATION_ID 'fk-1'",
    );
    assert_eq!(tx_code(&core, &mut session, &mut txn, "COMMIT"), "23503");
    assert_eq!(txn.status(), TransactionStatus::Idle);
    assert_eq!(read_rows(&core, "alice", "SELECT id FROM c"), Err("42P01"));
    assert_eq!(read_rows(&core, "alice", "SELECT id FROM p"), Err("42P01"));
}

#[test]
fn drop_if_exists_of_a_missing_table_in_a_transaction_commits_without_effect() {
    let (core, _guard) = new_core("sql80-drop-ghost");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "DROP TABLE IF EXISTS ghost");
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(txn.status(), TransactionStatus::Idle);
}

#[test]
// intentional: docs/design/explicit-transaction.md
fn extended_execute_after_ddl_is_rejected_for_everything_but_ddl() {
    // V7 の安全弁（Issue #3551）: 照合の根拠（Tx の版の刻印）を持たない生の `ParsedSql`
    // （`parse_sql` が確定済みカタログで束縛した文）は、DDL を積んだ Tx では DDL・Tx 制御・`SET`/`SHOW` 以外を
    // 実行しない。古いスキーマで INSERT を束縛してしまう経路を作らない。刻印を持つ準備済み文
    // （txn 対応の Parse → Bind → `execute_prepared_in_txn`）は受理する（`sql3551_txn_extended_after_ddl.rs`）。
    let (core, _guard) = new_core("sql80-extended");
    let mut session = ddl_session();
    core.execute_sql_in_session(&ctx("alice"), &mut session, CREATE_T)
        .expect("create");
    let parsed_insert = core
        .parse_sql(&insert(1, "a"))
        .expect("parse insert against the committed schema");
    let parsed_index = core
        .parse_sql("CREATE UNIQUE INDEX t_body_u ON t (body)")
        .expect("parse index");
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    // DDL 自体は拡張クエリ経由でも受理される。
    core.execute_parsed_in_txn(&ctx("alice"), &mut session, &mut txn, &parsed_index)
        .expect("DDL through the extended path");
    let err = core
        .execute_parsed_in_txn(&ctx("alice"), &mut session, &mut txn, &parsed_insert)
        .expect_err("INSERT after DDL through the extended path");
    assert_eq!(err.wire_code(), "0A000");
    assert_eq!(txn.status(), TransactionStatus::Failed);
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    // 何も残らない（索引は作られていない）。
    core.execute_sql_in_session(&ctx("alice"), &mut session, &insert(1, "a"))
        .expect("first");
    core.execute_sql_in_session(&ctx("alice"), &mut session, &insert(2, "a"))
        .expect("no unique index remains");
}

/// DDL 後の `COPY`（簡易クエリの形）は受理する（Issue #3550）。拡張クエリ経由・権限等の DDL の後・DROP の後は
/// `sql3550_txn_explain_copy.rs` と wire-server の結合テストが `0A000` を固定する。
#[test]
fn copy_after_ddl_is_accepted() {
    let (core, _guard) = new_core("sql80-copy");
    let mut session = ddl_session();
    core.execute_sql_in_session(&ctx("alice"), &mut session, CREATE_T)
        .expect("create");
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE UNIQUE INDEX t_body_u ON t (body)",
    );
    core.begin_copy_in_txn(
        &ctx("alice"),
        &session,
        &mut txn,
        "COPY t (id, body) FROM STDIN USING OPERATION_ID 'copy-1'",
    )
    .expect("COPY after DDL");
    assert_eq!(txn.status(), TransactionStatus::InTransaction);
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
}

/// 走査を伴う DDL（一意索引・`SET NOT NULL`）は、走査ループに Tx の期限の確認点が結線された（Issue #3314）ため、
/// 行のある表でも Tx 内で通る。データ違反は従来どおりの SQLSTATE（`23505`・`23502`）で Tx を失敗にし、痕跡を残さない。
#[test]
fn scanning_ddl_on_a_non_empty_table_runs_inside_a_transaction() {
    let (core, _guard) = new_core("sql80-scan-ddl");
    let mut session = ddl_session();
    core.execute_sql_in_session(&ctx("alice"), &mut session, CREATE_T)
        .expect("create");
    core.execute_sql_in_session(&ctx("alice"), &mut session, &insert(1, "a"))
        .expect("seed");
    core.execute_sql_in_session(&ctx("alice"), &mut session, &insert(2, "b"))
        .expect("seed");
    // 重複の無い列への一意索引・SET NOT NULL は通り、COMMIT で確定する。
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE UNIQUE INDEX t_body_u ON t (body)",
    );
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER TABLE t ALTER COLUMN body SET NOT NULL",
    );
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(
        core.execute_sql_in_session(&ctx("alice"), &mut session, &insert(3, "a"))
            .expect_err("unique index was committed")
            .wire_code(),
        "23505"
    );
    // 重複のある列への一意索引は 23505。Tx は失敗状態で、ROLLBACK で痕跡を残さない。
    core.execute_sql_in_session(
        &ctx("alice"),
        &mut session,
        "CREATE TABLE d (id BIGINT PRIMARY KEY, k INTEGER)",
    )
    .expect("create d");
    for i in 1..=2 {
        core.execute_sql_in_session(
            &ctx("alice"),
            &mut session,
            &format!("INSERT INTO d (id, k) VALUES ({i}, 7) USING OPERATION_ID 'op-d-{i}'"),
        )
        .expect("seed d");
    }
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    assert_eq!(
        tx_code(
            &core,
            &mut session,
            &mut txn,
            "CREATE UNIQUE INDEX d_k_u ON d (k)"
        ),
        "23505"
    );
    assert_eq!(txn.status(), TransactionStatus::Failed);
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    core.execute_sql_in_session(
        &ctx("alice"),
        &mut session,
        "INSERT INTO d (id, k) VALUES (3, 7) USING OPERATION_ID 'op-d-3'",
    )
    .expect("no unique index remains");
    // NULL を含む列への SET NOT NULL は 23502。
    core.execute_sql_in_session(
        &ctx("alice"),
        &mut session,
        "INSERT INTO d (id) VALUES (4) USING OPERATION_ID 'op-d-4'",
    )
    .expect("null row");
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    assert_eq!(
        tx_code(
            &core,
            &mut session,
            &mut txn,
            "ALTER TABLE d ALTER COLUMN k SET NOT NULL"
        ),
        "23502"
    );
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
}

/// 走査ループの確認点（Issue #3314）: 文の期限・切断検出が走査中に効くと `57014` になり、Tx は失敗状態で、
/// カタログ・行・索引に痕跡を残さない。autocommit の走査 DDL も同じ確認点で中断できる。
#[test]
fn scan_ddl_checkpoint_interrupts_and_leaves_no_trace() {
    let (core, _guard) = new_core("sql80-scan-interrupt");
    let mut session = ddl_session();
    core.execute_sql_in_session(&ctx("alice"), &mut session, CREATE_T)
        .expect("create");
    core.execute_sql_in_session(&ctx("alice"), &mut session, &insert(1, "a"))
        .expect("seed");
    // 明示 Tx（Tx の期限を張った内側でもテストのプローブが発火する）。
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    {
        let _probe = engine::interrupt::install_fire_after_checks(0);
        assert_eq!(
            tx_code(
                &core,
                &mut session,
                &mut txn,
                "CREATE UNIQUE INDEX t_body_u ON t (body)"
            ),
            "57014"
        );
    }
    assert_eq!(txn.status(), TransactionStatus::Failed);
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    // autocommit。
    {
        let _probe = engine::interrupt::install_fire_after_checks(0);
        let err = core
            .execute_sql_in_session(
                &ctx("alice"),
                &mut session,
                "CREATE UNIQUE INDEX t_body_u ON t (body)",
            )
            .expect_err("interrupted");
        assert_eq!(err.wire_code(), "57014");
    }
    // 索引は作られていない（重複の挿入が通り、同名の索引を作れる）。
    core.execute_sql_in_session(&ctx("alice"), &mut session, &insert(2, "a"))
        .expect("no unique index remains");
    core.execute_sql_in_session(
        &ctx("alice"),
        &mut session,
        "CREATE UNIQUE INDEX t_id_body_u ON t (id, body)",
    )
    .expect("DDL works after the interrupt");
}

/// 走査しない no-op（名前衝突の `IF NOT EXISTS`・既に NOT NULL の列への `SET NOT NULL`）は、行のある表でも成功する。
#[test]
fn scan_free_noops_on_a_non_empty_table_still_succeed() {
    let (core, _guard) = new_core("sql80-scan-noop");
    let mut session = ddl_session();
    core.execute_sql_in_session(
        &ctx("alice"),
        &mut session,
        "CREATE TABLE t (id BIGINT PRIMARY KEY, body TEXT NOT NULL)",
    )
    .expect("create");
    core.execute_sql_in_session(&ctx("alice"), &mut session, &insert(1, "a"))
        .expect("seed");
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE INDEX t_body_i ON t (body)",
    );
    for sql in [
        "CREATE UNIQUE INDEX IF NOT EXISTS t_body_i ON t (body)",
        "CREATE INDEX IF NOT EXISTS t_body_i ON t USING gin (body)",
        "CREATE INDEX IF NOT EXISTS t_body_i ON t (lower(body))",
        "CREATE INDEX IF NOT EXISTS t_body_i ON t (body) WHERE id > 0",
        "ALTER TABLE t ALTER COLUMN body SET NOT NULL",
    ] {
        tx_ok(&core, &mut session, &mut txn, sql);
    }
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
}

/// DDL 後にビュー経由の読みは `0A000`（古いビュー本体を Tx 内の表の形へ束縛しない）。
#[test]
fn view_read_after_ddl_is_rejected() {
    let (core, _guard) = new_core("sql80-view-after-ddl");
    let mut session = ddl_session();
    core.execute_sql_in_session(&ctx("alice"), &mut session, CREATE_T)
        .expect("create");
    core.execute_sql_in_session(
        &ctx("alice"),
        &mut session,
        "CREATE VIEW v AS SELECT id FROM t",
    )
    .expect("view");
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER TABLE t ADD COLUMN extra TEXT",
    );
    assert_eq!(
        tx_code(&core, &mut session, &mut txn, "SELECT id FROM v"),
        "0A000"
    );
}
/// 行を持つ実体化ビューへの一意索引は、実体の走査に確認点が結線された（Issue #3314）ため Tx 内で通る。
#[test]
fn unique_index_on_a_populated_matview_runs_inside_a_transaction() {
    let (core, _guard) = new_core("sql80-matview-unique");
    let mut session = ddl_session();
    core.execute_sql_in_session(&ctx("alice"), &mut session, CREATE_T)
        .expect("create");
    core.execute_sql_in_session(&ctx("alice"), &mut session, &insert(1, "a"))
        .expect("seed");
    core.execute_sql_in_session(
        &ctx("alice"),
        &mut session,
        "CREATE MATERIALIZED VIEW mv AS SELECT id, body FROM t",
    )
    .expect("matview");
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE UNIQUE INDEX mv_u ON mv (id)",
    );
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
}

/// 何も変えない成功の DDL（`IF NOT EXISTS` の既存名・`IF EXISTS` の不在名）は、DDL を積んだ印を立てず、
/// 後続の通常文（ビュー読み取りを含む）を拒否しない。
#[test]
fn noop_ddl_does_not_mark_the_transaction_as_having_ddl() {
    let (core, _guard) = new_core("sql80-noop-mark");
    let mut session = ddl_session();
    core.execute_sql_in_session(&ctx("alice"), &mut session, CREATE_T)
        .expect("create");
    core.execute_sql_in_session(
        &ctx("alice"),
        &mut session,
        "CREATE VIEW v AS SELECT id FROM t",
    )
    .expect("view");
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE TABLE IF NOT EXISTS t (id BIGINT PRIMARY KEY, body TEXT)",
    );
    tx_ok(&core, &mut session, &mut txn, "DROP TABLE IF EXISTS ghost");
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "DROP INDEX IF EXISTS ghost_i",
    );
    tx_ok(&core, &mut session, &mut txn, &insert(1, "a"));
    assert_eq!(
        tx_rows(&core, &mut session, &mut txn, "SELECT id FROM v"),
        1
    );
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
}

/// 全アクションが no-op の `ALTER TABLE`（既存列への `ADD COLUMN IF NOT EXISTS`・既に NOT NULL の列への
/// `SET NOT NULL`）は印を立てず、後続の UPDATE・DELETE・INSERT・ビュー読み取りが通る。
#[test]
fn noop_alter_table_does_not_mark_the_transaction_as_having_ddl() {
    let (core, _guard) = new_core("sql80-noop-alter");
    let mut session = ddl_session();
    core.execute_sql_in_session(&ctx("alice"), &mut session, CREATE_T)
        .expect("create");
    core.execute_sql_in_session(
        &ctx("alice"),
        &mut session,
        "CREATE VIEW v AS SELECT id FROM t",
    )
    .expect("view");
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, &insert(1, "a"));
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER TABLE t ADD COLUMN IF NOT EXISTS body TEXT",
    );
    tx_ok(&core, &mut session, &mut txn, &insert(2, "b"));
    tx_ok(&core, &mut session, &mut txn, "DELETE FROM t WHERE id = 1");
    assert_eq!(
        tx_rows(&core, &mut session, &mut txn, "SELECT id FROM v"),
        1
    );
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
}

/// Tx 内で禁じる分割実行（SQL-32）は、DDL を積んだ後でも `25001` を先に返す（`0A000` より先）。Tx は失敗状態で、
/// COMMIT しても ROLLBACK 扱いになり、DDL は何も残らない（Issue #3314）。
#[test]
fn partitioned_dml_after_ddl_is_25001_and_nothing_persists() {
    let (core, _guard) = new_core("sql80-partitioned-25001");
    let mut session = ddl_session();
    for sql in [
        "UPDATE t SET body = 'x' WHERE id > 0 USING OPERATION_ID 'p-u' PARTITIONED",
        "DELETE FROM t WHERE id > 0 USING OPERATION_ID 'p-d' PARTITIONED",
        "CANCEL PARTITIONED DML 'x' ON t",
    ] {
        let mut txn = core.new_session_transaction();
        begin(&core, &mut session, &mut txn);
        tx_ok(&core, &mut session, &mut txn, CREATE_T);
        assert_eq!(
            tx_code(&core, &mut session, &mut txn, sql),
            "25001",
            "{sql}"
        );
        assert_eq!(txn.status(), TransactionStatus::Failed);
        assert_eq!(
            tx_code(&core, &mut session, &mut txn, "SELECT id FROM t"),
            "25P02"
        );
        tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
        assert_eq!(read_rows(&core, "alice", "SELECT id FROM t"), Err("42P01"));
    }
}

/// 拡張クエリの Execute でも、DDL 後の分割実行は `0A000` ではなく `25001`（Issue #3314。判定順の修正）。
#[test]
fn extended_execute_of_partitioned_dml_after_ddl_is_25001() {
    let (core, _guard) = new_core("sql80-extended-25001");
    let mut session = ddl_session();
    core.execute_sql_in_session(&ctx("alice"), &mut session, CREATE_T)
        .expect("create");
    let parsed = core
        .parse_sql("DELETE FROM t WHERE id > 0 USING OPERATION_ID 'p-e' PARTITIONED")
        .expect("parse partitioned delete");
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE INDEX t_body ON t (body)",
    );
    let err = core
        .execute_parsed_in_txn(&ctx("alice"), &mut session, &mut txn, &parsed)
        .expect_err("partitioned in txn");
    assert_eq!(err.wire_code(), "25001");
    assert_eq!(txn.status(), TransactionStatus::Failed);
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
}

/// 他セッション（同じテナント・別テナント）から見て、COMMIT 前の表は一度も作られていない名前と
/// エラーの種類が一致し、文言も名前を除いて一致する（存在を観測できない。Issue #3314・SQL-80 のポインタ）。
#[test]
fn uncommitted_table_is_indistinguishable_from_a_never_created_name() {
    let (core, _guard) = new_core("sql80-invisible");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, CREATE_T);
    for tenant in ["alice", "bob"] {
        let probe = |name: &str| {
            core.execute_sql_in_session(
                &ctx(tenant),
                &mut SessionState::default(),
                &format!("SELECT id FROM {name}"),
            )
            .expect_err(name)
        };
        let pending = probe("t");
        let never = probe("never_created");
        assert_eq!(pending.wire_code(), "42P01");
        assert_eq!(pending.wire_code(), never.wire_code());
        // 文言の差は名前だけ。
        assert_eq!(pending.to_string(), "undefined table: t");
        assert_eq!(never.to_string(), "undefined table: never_created");
    }
    // 別セッションの autocommit DDL は writer の待機（55P03）になり、名前が同じでも違っても結果が変わらない。
    let mut other = ddl_session();
    for name in ["t", "u"] {
        let err = core
            .execute_sql_in_session(
                &ctx("bob"),
                &mut other,
                &format!("CREATE TABLE {name} (id BIGINT PRIMARY KEY)"),
            )
            .expect_err(name);
        assert_eq!(err.wire_code(), "55P03", "{name}");
    }
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(read_rows(&core, "alice", "SELECT id FROM t"), Ok(0));
}

/// 読んだ表へ別セッションが commit した後の DDL は、writer の取得時に `40001`。DDL を積んだ印は立たず、
/// カタログに何も残らない。読んでいない表への書き込みでは `40001` にならない。
#[test]
fn ddl_after_a_conflicting_commit_fails_with_40001_and_leaves_nothing() {
    let (core, _guard) = new_core("sql80-40001");
    let mut session = ddl_session();
    core.execute_sql_in_session(&ctx("alice"), &mut session, CREATE_T)
        .expect("create");
    core.execute_sql_in_session(
        &ctx("alice"),
        &mut session,
        "CREATE TABLE other (id BIGINT PRIMARY KEY, body TEXT)",
    )
    .expect("create other");
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_rows(&core, &mut session, &mut txn, "SELECT id FROM t");
    core.execute_sql_in_session(&ctx("alice"), &mut ddl_session(), &insert(1, "a"))
        .expect("concurrent commit on the table read");
    assert_eq!(
        tx_code(
            &core,
            &mut session,
            &mut txn,
            "ALTER TABLE t ADD COLUMN extra TEXT"
        ),
        "40001"
    );
    assert_eq!(txn.status(), TransactionStatus::Failed);
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    assert_eq!(
        read_rows(&core, "alice", "SELECT extra FROM t"),
        Err("42703")
    );
    // 読んでいない表への書き込みは競合にならない。
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_rows(&core, &mut session, &mut txn, "SELECT id FROM t");
    core.execute_sql_in_session(
        &ctx("alice"),
        &mut ddl_session(),
        "INSERT INTO other (id, body) VALUES (1, 'x') USING OPERATION_ID 'op-other'",
    )
    .expect("commit on an unrelated table");
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER TABLE t ADD COLUMN extra TEXT",
    );
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
}
