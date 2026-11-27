//! 明示トランザクションで表・索引を `DROP` した後の参照の受理（SQL-80、Issue #3549。設計記録:
//! `docs/design/explicit-transaction.md` の「#3549 の実装記録」）の結合テスト。
//!
//! `EngineCore::execute_sql_in_txn`（明示 Tx の production 入口）で、`DROP TABLE`・`DROP INDEX` の後に、
//! 残っている表への読み取り・DML が通ること、消した表・ビュー・索引の参照が DDL を積まない Tx の DROP 後と同じ
//! SQLSTATE になること、COMMIT・ROLLBACK の後の状態、3 テナントで越境しないことを固定する。結線していない形
//! （SEQUENCE・matview を道連れにした DROP、同名の再作成、INSERT トリガのある表）は固定文言の `0A000` のまま。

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

fn affected(o: SqlOutcome) -> u64 {
    match o {
        SqlOutcome::Update(u) => u.rows_affected,
        SqlOutcome::Delete(d) => d.rows_affected,
        SqlOutcome::Returning(r) => r.rows_affected,
        other => panic!("expected a DML outcome, got {other:?}"),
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

#[test]
fn reads_and_dml_on_other_tables_after_drop_table() {
    let (core, _guard) = new_core("sql3549-basic");
    seed(&core);
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, "alice", &mut session, &mut txn);
    tx_ok(&core, "alice", &mut session, &mut txn, "DROP TABLE t");
    // 読み取りの各形（alice の行だけ）。
    for (sql, rows) in [
        ("SELECT id FROM u", 2),
        ("SELECT id FROM u WHERE id = 10", 1),
        ("SELECT COUNT(*) FROM u", 1),
        ("SELECT a.id FROM u a JOIN u b ON a.id = b.id", 2),
        ("SELECT id FROM u UNION SELECT id FROM u", 2),
    ] {
        assert_eq!(
            tx_rows(&core, "alice", &mut session, &mut txn, sql),
            rows,
            "{sql}"
        );
    }
    // DML。
    tx_ok(
        &core,
        "alice",
        &mut session,
        &mut txn,
        &ins("u", "alice", 12),
    );
    assert_eq!(
        affected(tx_ok(
            &core,
            "alice",
            &mut session,
            &mut txn,
            "UPDATE u SET body = 'y' WHERE id = 12"
        )),
        1
    );
    assert_eq!(
        affected(tx_ok(
            &core,
            "alice",
            &mut session,
            &mut txn,
            "DELETE FROM u WHERE id = 10"
        )),
        1
    );
    assert_eq!(
        tx_rows(&core, "alice", &mut session, &mut txn, "SELECT id FROM u"),
        2
    );
    tx_ok(&core, "alice", &mut session, &mut txn, "TRUNCATE u");
    assert_eq!(
        tx_rows(&core, "alice", &mut session, &mut txn, "SELECT id FROM u"),
        0
    );
    tx_ok(&core, "alice", &mut session, &mut txn, "COMMIT");
    // COMMIT 後: t は全テナントで無く、u の TRUNCATE は alice の行だけ消す。
    for tenant in ["alice", "bob", "carol"] {
        assert_eq!(read_rows(&core, tenant, "SELECT id FROM t"), Err("42P01"));
        let expect = if tenant == "alice" { 0 } else { 2 };
        assert_eq!(
            read_rows(&core, tenant, "SELECT id FROM u"),
            Ok(expect),
            "{tenant}"
        );
    }
}

#[test]
fn rollback_restores_the_dropped_table_and_untouched_rows() {
    let (core, _guard) = new_core("sql3549-rollback");
    seed(&core);
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, "alice", &mut session, &mut txn);
    tx_ok(&core, "alice", &mut session, &mut txn, "DROP TABLE t");
    tx_ok(
        &core,
        "alice",
        &mut session,
        &mut txn,
        "DELETE FROM u WHERE id > 0",
    );
    tx_ok(
        &core,
        "alice",
        &mut session,
        &mut txn,
        &ins("u", "alice", 13),
    );
    tx_ok(&core, "alice", &mut session, &mut txn, "ROLLBACK");
    for tenant in ["alice", "bob", "carol"] {
        assert_eq!(read_rows(&core, tenant, "SELECT id FROM t"), Ok(2));
        assert_eq!(read_rows(&core, tenant, "SELECT id FROM u"), Ok(2));
    }
}

#[test]
fn three_tenants_never_see_each_others_rows_after_drop() {
    let (core, _guard) = new_core("sql3549-tenants");
    seed(&core);
    for tenant in ["alice", "bob", "carol"] {
        let mut session = ddl_session();
        let mut txn = core.new_session_transaction();
        begin(&core, tenant, &mut session, &mut txn);
        tx_ok(&core, tenant, &mut session, &mut txn, "DROP TABLE t");
        assert_eq!(
            tx_rows(&core, tenant, &mut session, &mut txn, "SELECT id FROM u"),
            2,
            "{tenant}"
        );
        assert_eq!(
            affected(tx_ok(
                &core,
                tenant,
                &mut session,
                &mut txn,
                "UPDATE u SET body = 'z' WHERE id > 0"
            )),
            2,
            "{tenant}"
        );
        assert_eq!(
            affected(tx_ok(
                &core,
                tenant,
                &mut session,
                &mut txn,
                "DELETE FROM u WHERE id > 0"
            )),
            2,
            "{tenant}"
        );
        tx_ok(&core, tenant, &mut session, &mut txn, "ROLLBACK");
        // 他テナントの行は変わらない。
        for other in ["alice", "bob", "carol"] {
            assert_eq!(read_rows(&core, other, "SELECT id FROM u"), Ok(2));
            assert_eq!(read_rows(&core, other, "SELECT id FROM t"), Ok(2));
        }
    }
}

#[test]
// tracked: #3533
fn references_to_dropped_objects_use_the_same_sqlstate_as_autocommit() {
    let (core, _guard) = new_core("sql3549-sqlstate");
    seed(&core);
    setup(&core, "alice", "CREATE VIEW vt AS SELECT id FROM t");
    setup(&core, "alice", "CREATE VIEW vu AS SELECT id FROM u");
    setup(&core, "alice", "CREATE INDEX t_body ON t (body)");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    // 依存ビューがある状態の RESTRICT は 2BP01（Tx は Failed）。
    begin(&core, "alice", &mut session, &mut txn);
    assert_eq!(
        tx_code(&core, "alice", &mut session, &mut txn, "DROP TABLE t"),
        "2BP01"
    );
    tx_ok(&core, "alice", &mut session, &mut txn, "ROLLBACK");
    // CASCADE の後: 消えたビューは 42P01、消えていないビューは従来どおり 0A000。
    begin(&core, "alice", &mut session, &mut txn);
    tx_ok(
        &core,
        "alice",
        &mut session,
        &mut txn,
        "DROP TABLE t CASCADE",
    );
    assert_eq!(
        tx_code(&core, "alice", &mut session, &mut txn, "SELECT id FROM vt"),
        "42P01"
    );
    assert_eq!(txn.status(), TransactionStatus::Failed);
    tx_ok(&core, "alice", &mut session, &mut txn, "ROLLBACK");
    // 修飾済みの参照（`public.vt`）も未修飾と同じ 42P01 になる（修飾の有無でエラー契約を分けない）。
    begin(&core, "alice", &mut session, &mut txn);
    tx_ok(
        &core,
        "alice",
        &mut session,
        &mut txn,
        "DROP TABLE t CASCADE",
    );
    assert_eq!(
        tx_code(
            &core,
            "alice",
            &mut session,
            &mut txn,
            "SELECT id FROM public.vt"
        ),
        "42P01"
    );
    tx_ok(&core, "alice", &mut session, &mut txn, "ROLLBACK");
    begin(&core, "alice", &mut session, &mut txn);
    tx_ok(
        &core,
        "alice",
        &mut session,
        &mut txn,
        "DROP TABLE t CASCADE",
    );
    assert_eq!(
        tx_code(&core, "alice", &mut session, &mut txn, "SELECT id FROM vu"),
        "0A000"
    );
    tx_ok(&core, "alice", &mut session, &mut txn, "ROLLBACK");
    // 消した表への INSERT・SELECT は 42P01。
    for sql in [ins("t", "alice", 99), "SELECT id FROM t".to_string()] {
        begin(&core, "alice", &mut session, &mut txn);
        tx_ok(
            &core,
            "alice",
            &mut session,
            &mut txn,
            "DROP TABLE t CASCADE",
        );
        assert_eq!(
            tx_code(&core, "alice", &mut session, &mut txn, &sql),
            "42P01",
            "{sql}"
        );
        tx_ok(&core, "alice", &mut session, &mut txn, "ROLLBACK");
    }
    // 消した索引: 再 DROP は 42704、IF EXISTS は成功。名前での参照は 42P01。
    begin(&core, "alice", &mut session, &mut txn);
    tx_ok(&core, "alice", &mut session, &mut txn, "DROP INDEX t_body");
    tx_ok(
        &core,
        "alice",
        &mut session,
        &mut txn,
        "DROP INDEX IF EXISTS t_body",
    );
    assert_eq!(
        tx_code(&core, "alice", &mut session, &mut txn, "DROP INDEX t_body"),
        "42704"
    );
    tx_ok(&core, "alice", &mut session, &mut txn, "ROLLBACK");
    begin(&core, "alice", &mut session, &mut txn);
    tx_ok(&core, "alice", &mut session, &mut txn, "DROP INDEX t_body");
    assert_eq!(
        tx_code(
            &core,
            "alice",
            &mut session,
            &mut txn,
            "SELECT id FROM t_body"
        ),
        "42P01"
    );
    tx_ok(&core, "alice", &mut session, &mut txn, "ROLLBACK");
}

#[test]
fn queries_after_drop_index_return_the_right_rows_and_roll_back_cleanly() {
    let (core, _guard) = new_core("sql3549-dropindex");
    seed(&core);
    setup(&core, "alice", "CREATE INDEX t_body ON t (body)");
    setup(&core, "alice", "CREATE UNIQUE INDEX t_uniq ON t (body, id)");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, "alice", &mut session, &mut txn);
    tx_ok(&core, "alice", &mut session, &mut txn, "DROP INDEX t_body");
    assert_eq!(
        tx_rows(
            &core,
            "alice",
            &mut session,
            &mut txn,
            "SELECT id FROM t WHERE body = 'x'"
        ),
        2
    );
    assert_eq!(
        affected(tx_ok(
            &core,
            "alice",
            &mut session,
            &mut txn,
            "UPDATE t SET body = 'y' WHERE body = 'x'"
        )),
        2
    );
    assert_eq!(
        tx_rows(
            &core,
            "alice",
            &mut session,
            &mut txn,
            "SELECT id FROM t WHERE body = 'y'"
        ),
        2
    );
    // 同名の索引の再作成の後も、正しい行が返る。
    tx_ok(
        &core,
        "alice",
        &mut session,
        &mut txn,
        "CREATE INDEX t_body ON t (body)",
    );
    assert_eq!(
        tx_rows(
            &core,
            "alice",
            &mut session,
            &mut txn,
            "SELECT id FROM t WHERE body = 'y'"
        ),
        2
    );
    tx_ok(&core, "alice", &mut session, &mut txn, "ROLLBACK");
    // ROLLBACK の後、別セッションの検索結果が元に戻り、世代の再利用で古い宣言が漏れない。
    for tenant in ["alice", "bob", "carol"] {
        assert_eq!(
            read_rows(&core, tenant, "SELECT id FROM t WHERE body = 'x'"),
            Ok(2)
        );
        assert_eq!(
            read_rows(&core, tenant, "SELECT id FROM t WHERE body = 'y'"),
            Ok(0)
        );
    }
    // COMMIT 版: 索引を消して確定した後も、読み取りは正しい。
    begin(&core, "alice", &mut session, &mut txn);
    tx_ok(&core, "alice", &mut session, &mut txn, "DROP INDEX t_body");
    tx_ok(&core, "alice", &mut session, &mut txn, "COMMIT");
    assert_eq!(
        read_rows(&core, "bob", "SELECT id FROM t WHERE body = 'x'"),
        Ok(2)
    );
    assert_eq!(
        tx_code_after_commit(&core),
        "42704",
        "the committed drop removes the index"
    );
}

/// COMMIT 済みの索引の再 DROP が `42704` になること（自動コミット）。
fn tx_code_after_commit(core: &EngineCore) -> &'static str {
    core.execute_sql_in_session(&ctx("alice"), &mut ddl_session(), "DROP INDEX t_body")
        .expect_err("dropped index")
        .wire_code()
}

#[test]
// tracked: #3548
fn on_conflict_after_dropping_the_arbiter_index_is_never_silently_accepted() {
    // 裁定役の一意索引を消した後の `ON CONFLICT (col)`。PG は `42P10`。確定済みの索引カタログで推論して
    // 消した索引を使う fail-open にならないこと（受理するなら重複は 23505 ではなく挿入される）を固定する。
    let (core, _guard) = new_core("sql3549-arbiter");
    setup(
        &core,
        "alice",
        "CREATE TABLE t (id BIGINT PRIMARY KEY, body TEXT)",
    );
    setup(&core, "alice", "CREATE UNIQUE INDEX t_body_u ON t (body)");
    setup(
        &core,
        "alice",
        "CREATE TABLE u (id BIGINT PRIMARY KEY, body TEXT)",
    );
    setup(&core, "alice", &ins("t", "alice", 1));
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, "alice", &mut session, &mut txn);
    tx_ok(
        &core,
        "alice",
        &mut session,
        &mut txn,
        "DROP INDEX t_body_u",
    );
    let r = tx(
        &core,
        "alice",
        &mut session,
        &mut txn,
        "INSERT INTO t (id, body) VALUES (2, 'x') ON CONFLICT (body) DO NOTHING USING OPERATION_ID 'op-arb'",
    );
    match r {
        Err(e) => assert!(
            ["42P10", "0A000"].contains(&e.wire_code()),
            "unexpected code {}",
            e.wire_code()
        ),
        Ok(_) => panic!("ON CONFLICT on a dropped arbiter index must not be accepted"),
    }
    tx_ok(&core, "alice", &mut session, &mut txn, "ROLLBACK");
}

#[test]
fn search_path_skips_a_table_dropped_in_the_transaction() {
    let (core, _guard) = new_core("sql3549-search-path");
    setup(&core, "alice", "CREATE SCHEMA s");
    setup(
        &core,
        "alice",
        "CREATE TABLE t (id BIGINT PRIMARY KEY, body TEXT)",
    );
    setup(
        &core,
        "alice",
        "CREATE TABLE s.t (id BIGINT PRIMARY KEY, body TEXT)",
    );
    setup(&core, "alice", &ins("t", "alice", 1));
    setup(
        &core,
        "alice",
        "INSERT INTO s.t (id, body) VALUES (7, 'x') USING OPERATION_ID 'op-st-7'",
    );
    setup(
        &core,
        "alice",
        "INSERT INTO s.t (id, body) VALUES (8, 'x') USING OPERATION_ID 'op-st-8'",
    );
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, "alice", &mut session, &mut txn);
    tx_ok(
        &core,
        "alice",
        &mut session,
        &mut txn,
        "SET search_path TO public, s",
    );
    assert_eq!(
        tx_rows(&core, "alice", &mut session, &mut txn, "SELECT id FROM t"),
        1
    );
    tx_ok(
        &core,
        "alice",
        &mut session,
        &mut txn,
        "DROP TABLE public.t",
    );
    // PG と同じく、消した public.t を飛ばして s.t へ解決する。
    assert_eq!(
        tx_rows(&core, "alice", &mut session, &mut txn, "SELECT id FROM t"),
        2
    );
    tx_ok(&core, "alice", &mut session, &mut txn, "ROLLBACK");
}

#[test]
fn savepoint_rollback_restores_the_dropped_mark() {
    let (core, _guard) = new_core("sql3549-savepoint");
    seed(&core);
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, "alice", &mut session, &mut txn);
    tx_ok(&core, "alice", &mut session, &mut txn, "SAVEPOINT a");
    tx_ok(&core, "alice", &mut session, &mut txn, "DROP TABLE t");
    tx_ok(&core, "alice", &mut session, &mut txn, "ROLLBACK TO a");
    // DROP より前へ戻ると表が読める。
    assert_eq!(
        tx_rows(&core, "alice", &mut session, &mut txn, "SELECT id FROM t"),
        2
    );
    tx_ok(&core, "alice", &mut session, &mut txn, "DROP TABLE t");
    tx_ok(&core, "alice", &mut session, &mut txn, "SAVEPOINT b");
    tx_ok(
        &core,
        "alice",
        &mut session,
        &mut txn,
        "DELETE FROM u WHERE id = 10",
    );
    tx_ok(&core, "alice", &mut session, &mut txn, "ROLLBACK TO b");
    // DROP より後の savepoint へ戻しても、t は無く u は読める。
    assert_eq!(
        tx_rows(&core, "alice", &mut session, &mut txn, "SELECT id FROM u"),
        2
    );
    tx_ok(&core, "alice", &mut session, &mut txn, "COMMIT");
    assert_eq!(read_rows(&core, "alice", "SELECT id FROM t"), Err("42P01"));
}

#[test]
fn fk_children_of_a_cascaded_parent_stay_writable() {
    let (core, _guard) = new_core("sql3549-fk");
    setup(&core, "alice", "CREATE TABLE p (id BIGINT PRIMARY KEY)");
    setup(
        &core,
        "alice",
        "CREATE TABLE c (id BIGINT PRIMARY KEY, body TEXT, pid BIGINT REFERENCES p (id))",
    );
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, "alice", &mut session, &mut txn);
    tx_ok(
        &core,
        "alice",
        &mut session,
        &mut txn,
        "DROP TABLE p CASCADE",
    );
    // 外部キーが外れているため、親が無くても子へ挿入できる。
    tx_ok(
        &core,
        "alice",
        &mut session,
        &mut txn,
        "INSERT INTO c (id, body, pid) VALUES (1, 'x', 999) USING OPERATION_ID 'op-c-1'",
    );
    tx_ok(&core, "alice", &mut session, &mut txn, "ROLLBACK");
    // ROLLBACK 後は制約が戻る。
    assert!(core
        .execute_sql_in_session(
            &ctx("alice"),
            &mut ddl_session(),
            "INSERT INTO c (id, body, pid) VALUES (1, 'x', 999) USING OPERATION_ID 'op-c-2'",
        )
        .is_err());
}

/// 厳格側へ倒す形（後続の参照を結線していない。受け皿 #3533）は `0A000` のまま、ROLLBACK で痕跡が残らない。
#[test]
// tracked: #3533
fn unwired_forms_after_drop_stay_rejected_with_0a000() {
    let (core, _guard) = new_core("sql3549-strict");
    seed(&core);
    setup(
        &core,
        "alice",
        "CREATE TABLE sq (id SERIAL PRIMARY KEY, body TEXT)",
    );
    setup(
        &core,
        "alice",
        "CREATE FUNCTION trg() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END $$",
    );
    setup(&core, "alice", "CREATE SCHEMA s");
    setup(
        &core,
        "alice",
        "CREATE TABLE s.tt (id BIGINT PRIMARY KEY, body TEXT)",
    );
    setup(
        &core,
        "alice",
        "CREATE TRIGGER tt BEFORE INSERT ON s.tt FOR EACH ROW EXECUTE FUNCTION trg()",
    );
    let mut session = ddl_session();
    // ルーチン（セッション内の関数）は呼び出すセッションで定義する。
    core.execute_sql_in_session(
        &ctx("alice"),
        &mut session,
        "CREATE FUNCTION rf(x BIGINT) RETURNS BIGINT LANGUAGE plpgsql AS $$ BEGIN RETURN x; END $$",
    )
    .expect("create rf");
    let mut txn = core.new_session_transaction();
    // SERIAL 列の表（SEQUENCE を道連れ）の DROP の後。
    begin(&core, "alice", &mut session, &mut txn);
    tx_ok(&core, "alice", &mut session, &mut txn, "DROP TABLE sq");
    assert_eq!(
        tx_code(&core, "alice", &mut session, &mut txn, "SELECT id FROM u"),
        "0A000"
    );
    tx_ok(&core, "alice", &mut session, &mut txn, "ROLLBACK");
    // DROP の後の同名の再作成（表・ビュー・SEQUENCE）。
    for create in [
        "CREATE TABLE t (id BIGINT PRIMARY KEY, body TEXT)",
        "CREATE VIEW t AS SELECT id FROM u",
        "CREATE SEQUENCE t",
    ] {
        begin(&core, "alice", &mut session, &mut txn);
        tx_ok(&core, "alice", &mut session, &mut txn, "DROP TABLE t");
        tx_ok(&core, "alice", &mut session, &mut txn, create);
        assert_eq!(
            tx_code(&core, "alice", &mut session, &mut txn, "SELECT id FROM u"),
            "0A000",
            "{create}"
        );
        tx_ok(&core, "alice", &mut session, &mut txn, "ROLLBACK");
    }
    // 別名の作成は厳格側へ倒さない。
    begin(&core, "alice", &mut session, &mut txn);
    tx_ok(&core, "alice", &mut session, &mut txn, "DROP TABLE t");
    tx_ok(
        &core,
        "alice",
        &mut session,
        &mut txn,
        "CREATE TABLE fresh (id BIGINT PRIMARY KEY)",
    );
    assert_eq!(
        tx_rows(&core, "alice", &mut session, &mut txn, "SELECT id FROM u"),
        2
    );
    tx_ok(&core, "alice", &mut session, &mut txn, "ROLLBACK");
    // INSERT トリガのある表への INSERT。
    begin(&core, "alice", &mut session, &mut txn);
    tx_ok(&core, "alice", &mut session, &mut txn, "DROP TABLE t");
    assert_eq!(
        tx_code(
            &core,
            "alice",
            &mut session,
            &mut txn,
            "INSERT INTO s.tt (id, body) VALUES (1, 'x') USING OPERATION_ID 'op-tt-1'"
        ),
        "0A000"
    );
    tx_ok(&core, "alice", &mut session, &mut txn, "ROLLBACK");
    // ルーチン呼び出しを含む SELECT は拒否のまま（DROP の有無に関わらず DDL 後の既存の規則）。
    begin(&core, "alice", &mut session, &mut txn);
    tx_ok(&core, "alice", &mut session, &mut txn, "DROP TABLE t");
    assert_eq!(
        tx_code(&core, "alice", &mut session, &mut txn, "SELECT rf(1)"),
        "0A000"
    );
    tx_ok(&core, "alice", &mut session, &mut txn, "ROLLBACK");
    for tenant in ["alice", "bob", "carol"] {
        assert_eq!(read_rows(&core, tenant, "SELECT id FROM t"), Ok(2));
    }
}

/// DROP 済みの Tx の `INSERT ... SELECT` も、`INSERT ... VALUES` と同じトリガ判定（`check_post_ddl_triggers`）を受ける。
/// INSERT トリガのある表、`ON CONFLICT DO UPDATE` 付きで UPDATE トリガだけがある表は `0A000`（書き込みの前に拒否し、
/// 痕跡を残さない）。トリガの無い表は受理し、DDL を積まない Tx と結果が一致する。
#[test]
// tracked: #3533
fn insert_select_after_drop_follows_the_trigger_rule() {
    let (core, _guard) = new_core("sql3549-insel-trigger");
    seed(&core);
    setup(
        &core,
        "alice",
        "CREATE FUNCTION trg() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END $$",
    );
    setup(&core, "alice", "CREATE SCHEMA s");
    for table in ["ti", "tu", "tn"] {
        setup(
            &core,
            "alice",
            &format!("CREATE TABLE s.{table} (id BIGINT PRIMARY KEY, body TEXT)"),
        );
    }
    setup(
        &core,
        "alice",
        "CREATE TRIGGER tg_ti BEFORE INSERT ON s.ti FOR EACH ROW EXECUTE FUNCTION trg()",
    );
    setup(
        &core,
        "alice",
        "CREATE TRIGGER tg_tu BEFORE UPDATE ON s.tu FOR EACH ROW EXECUTE FUNCTION trg()",
    );
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    let cases = [
        // (SQL, 期待)
        (
            "INSERT INTO s.ti (id, body) SELECT id, body FROM u",
            "0A000",
        ),
        (
            "INSERT INTO s.tu (id, body) SELECT id, body FROM u \
             ON CONFLICT (id) DO UPDATE SET body = 'z'",
            "0A000",
        ),
    ];
    for (sql, want) in cases {
        begin(&core, "alice", &mut session, &mut txn);
        tx_ok(&core, "alice", &mut session, &mut txn, "DROP TABLE t");
        assert_eq!(
            tx_code(&core, "alice", &mut session, &mut txn, sql),
            want,
            "{sql}"
        );
        tx_ok(&core, "alice", &mut session, &mut txn, "ROLLBACK");
    }
    // 拒否した文は何も書かない。
    for table in ["ti", "tu"] {
        assert_eq!(
            read_rows(&core, "alice", &format!("SELECT id FROM s.{table}")),
            Ok(0)
        );
    }
    // トリガの無い表は受理され、DDL を積まない Tx と結果が一致する。
    let sql = "INSERT INTO s.tn (id, body) SELECT id, body FROM u";
    begin(&core, "alice", &mut session, &mut txn);
    let plain = format!("{:?}", tx_ok(&core, "alice", &mut session, &mut txn, sql));
    let plain_rows = tx_rows(
        &core,
        "alice",
        &mut session,
        &mut txn,
        "SELECT id FROM s.tn",
    );
    tx_ok(&core, "alice", &mut session, &mut txn, "ROLLBACK");
    begin(&core, "alice", &mut session, &mut txn);
    tx_ok(&core, "alice", &mut session, &mut txn, "DROP TABLE t");
    let dropped = format!("{:?}", tx_ok(&core, "alice", &mut session, &mut txn, sql));
    let dropped_rows = tx_rows(
        &core,
        "alice",
        &mut session,
        &mut txn,
        "SELECT id FROM s.tn",
    );
    tx_ok(&core, "alice", &mut session, &mut txn, "ROLLBACK");
    assert_eq!(plain, dropped);
    assert_eq!(plain_rows, 2);
    assert_eq!(plain_rows, dropped_rows);
}

/// `INSERT ... SELECT` の結果の挿入行数。
fn insert_rows(o: SqlOutcome) -> u64 {
    match o {
        SqlOutcome::Insert(i) => i.rows_affected,
        other => panic!("expected Insert, got {other:?}"),
    }
}

/// DROP 済みの Tx の `INSERT ... SELECT` は、消えた表・ビューを読むと DDL を積まない Tx の DROP 後と同じ `42P01` になる
/// （書き込みの前に拒否し、挿入先に痕跡を残さない）。残っている表からの `INSERT ... SELECT` は受理する。
#[test]
fn insert_select_after_drop_reads_dropped_relations_as_missing() {
    let (core, _guard) = new_core("sql3549-insel-missing");
    seed(&core);
    setup(&core, "alice", "CREATE VIEW vt AS SELECT id, body FROM t");
    setup(
        &core,
        "alice",
        "CREATE TABLE src (id BIGINT PRIMARY KEY, body TEXT)",
    );
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    // 消した表からの読み取り。
    begin(&core, "alice", &mut session, &mut txn);
    tx_ok(&core, "alice", &mut session, &mut txn, "DROP TABLE src");
    assert_eq!(
        tx_code(
            &core,
            "alice",
            &mut session,
            &mut txn,
            "INSERT INTO u (id, body) SELECT id, body FROM src"
        ),
        "42P01"
    );
    tx_ok(&core, "alice", &mut session, &mut txn, "ROLLBACK");
    // CASCADE で消えたビューの読み取り。
    begin(&core, "alice", &mut session, &mut txn);
    tx_ok(
        &core,
        "alice",
        &mut session,
        &mut txn,
        "DROP TABLE t CASCADE",
    );
    assert_eq!(
        tx_code(
            &core,
            "alice",
            &mut session,
            &mut txn,
            "INSERT INTO u (id, body) SELECT id, body FROM vt"
        ),
        "42P01"
    );
    tx_ok(&core, "alice", &mut session, &mut txn, "ROLLBACK");
    // 消えていない表からの INSERT ... SELECT は受理され、挿入先の他テナント分は変わらない。
    begin(&core, "alice", &mut session, &mut txn);
    tx_ok(&core, "alice", &mut session, &mut txn, "DROP TABLE src");
    tx_ok(
        &core,
        "alice",
        &mut session,
        &mut txn,
        "CREATE TABLE w (id BIGINT PRIMARY KEY, body TEXT)",
    );
    assert_eq!(
        insert_rows(tx_ok(
            &core,
            "alice",
            &mut session,
            &mut txn,
            "INSERT INTO w (id, body) SELECT id, body FROM u"
        )),
        2
    );
    tx_ok(&core, "alice", &mut session, &mut txn, "ROLLBACK");
    assert_eq!(read_rows(&core, "alice", "SELECT id FROM t"), Ok(2));
    assert_eq!(read_rows(&core, "alice", "SELECT id FROM w"), Err("42P01"));
    for tenant in ["bob", "carol"] {
        assert_eq!(read_rows(&core, tenant, "SELECT id FROM u"), Ok(2));
    }
}

/// `DROP INDEX` の後の `ON CONFLICT ON CONSTRAINT`: 主キーの制約名は受理し、消した一意索引の名前は
/// 制約ではないため `42704`（DDL を積まない Tx と同じ）。
#[test]
fn on_conflict_on_constraint_after_drop_index() {
    let (core, _guard) = new_core("sql3549-onconstraint");
    seed(&core);
    setup(&core, "alice", "CREATE UNIQUE INDEX u_body ON u (body, id)");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, "alice", &mut session, &mut txn);
    tx_ok(&core, "alice", &mut session, &mut txn, "DROP INDEX u_body");
    assert_eq!(
        insert_rows(tx_ok(
            &core,
            "alice",
            &mut session,
            &mut txn,
            "INSERT INTO u (id, body) SELECT id, body FROM t ON CONFLICT ON CONSTRAINT u_pkey DO NOTHING"
        )),
        0
    );
    assert_eq!(
        tx_code(
            &core,
            "alice",
            &mut session,
            &mut txn,
            "INSERT INTO u (id, body) SELECT id, body FROM t ON CONFLICT ON CONSTRAINT u_body DO NOTHING"
        ),
        "42704"
    );
    tx_ok(&core, "alice", &mut session, &mut txn, "ROLLBACK");
}

/// DROP 済みの Tx のファイル形 `INSERT`（別の表 `f` へ）は、DDL を積まない Tx と同じ結果で受理され、ROLLBACK で残らない。
#[test]
fn file_form_insert_after_drop_matches_a_non_ddl_txn() {
    let run = |label: &str, drop_first: bool| -> Vec<String> {
        let path = unique_db_path(label);
        let _guard = CleanupGuard(path.clone());
        let storage = Storage::open(&path).expect("open storage");
        let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider))
            .with_embedder(Box::new(HashingEmbedder::new(3).expect("valid dim")));
        let mut session = ddl_session();
        for sql in [
            "CREATE TABLE f (embedding VECTOR(3), path TEXT, body TEXT)",
            "CREATE TABLE gone (k BIGINT PRIMARY KEY)",
        ] {
            core.execute_sql_in_session_legacy(&ctx("alice"), &mut session, sql)
                .expect("setup");
        }
        let mut txn = core.new_session_transaction();
        begin(&core, "alice", &mut session, &mut txn);
        if drop_first {
            tx_ok(&core, "alice", &mut session, &mut txn, "DROP TABLE gone");
        }
        let mut sigs = Vec::new();
        for sql in [
            "INSERT INTO f (path, body) VALUES ('a.txt', 'hello') USING OPERATION_ID 'fd-1'",
            "INSERT INTO f (path, body) VALUES ('a.txt', 'bye') USING OPERATION_ID 'fd-2'",
            "SELECT id FROM f",
            "ROLLBACK",
        ] {
            let r = tx(&core, "alice", &mut session, &mut txn, sql);
            sigs.push(match r {
                Ok(SqlOutcome::Query(q)) => format!("rows:{}", q.rows.len()),
                Ok(other) => format!(
                    "ok:{}",
                    format!("{other:?}").chars().take(12).collect::<String>()
                ),
                Err(e) => format!("err:{}", e.wire_code()),
            });
        }
        assert_eq!(read_rows(&core, "alice", "SELECT id FROM f"), Ok(0));
        sigs
    };
    let plain = run("sql3549-file-plain", false);
    let dropped = run("sql3549-file-dropped", true);
    assert_eq!(plain, dropped);
    assert!(plain[2].starts_with("rows:"), "{plain:?}");
}
