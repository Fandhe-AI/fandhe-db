//! DDL を積んだ明示トランザクションでの `EXPLAIN` 系と `COPY`（SQL-80・WIRE-17・SQL-75 のポインタ、Issue #3550。
//! 設計記録: `docs/design/explicit-transaction.md`「明示トランザクション内の DDL の方式」）の結合テスト。
//!
//! 同じ Tx の `CREATE TABLE`・`ALTER TABLE ... ADD COLUMN`・`CREATE INDEX` の後に、`EXPLAIN`（検索・集計・広域取得・
//! JOIN・集合演算・CTE・`INSERT ... VALUES`・述語形 `UPDATE`／`DELETE`・`ANALYZE`・`VERBOSE`・`FORMAT JSON`）と
//! `COPY`（`FROM STDIN`・`TO STDOUT`）が、共有 write txn 上の表スキーマを読んで通ることを固定する。
//! DROP の後の `EXPLAIN` は #3721 で、`COPY FROM`（簡易クエリ）は #3773 で受理する（`COPY TO` は #3774 で拒否のまま）。結線していない形
//! （権限・ポリシー等の DDL の後、SCHEMA の DDL の後、DROP の後の `COPY TO`、`INSERT ... SELECT`・`UPDATE ... FROM` の `EXPLAIN` 等）は `0A000` で
//! fail-closed のまま残る。
//! PostgreSQL 17 との照合の記録は PR 本文に置く（本テストは engine 単体の期待値を固定する）。
//! `sql80_txn_table_ddl.rs` と同じ流儀（実 `Storage` ＋ `CpuScalarProvider`）。

use engine::core::{CopyPlan, EngineCore};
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

const CREATE_T: &str = "CREATE TABLE t (id BIGINT PRIMARY KEY, body TEXT)";

fn tx_as<'a>(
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
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> SqlOutcome {
    tx_as(core, "alice", session, txn, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"))
}

fn tx_code<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> &'static str {
    tx_as(core, "alice", session, txn, sql)
        .expect_err(sql)
        .wire_code()
}

fn begin<'a>(core: &'a EngineCore, session: &mut SessionState, txn: &mut SessionTransaction<'a>) {
    assert_eq!(tx_ok(core, session, txn, "BEGIN"), SqlOutcome::Begin);
}

/// 別セッション（autocommit）の SELECT。`Ok(行数)`／`Err(wire_code)`。
fn read_rows(core: &EngineCore, tenant: &str, sql: &str) -> Result<usize, &'static str> {
    match core.execute_sql_in_session(&ctx(tenant), &mut SessionState::default(), sql) {
        Ok(SqlOutcome::Query(result)) => Ok(result.rows.len()),
        Ok(other) => panic!("expected Query, got {other:?}"),
        Err(e) => Err(e.wire_code()),
    }
}

/// `EXPLAIN` の出力行（全セルのテキスト）。
fn explain_text(outcome: SqlOutcome) -> String {
    match outcome {
        SqlOutcome::Explain(result) => format!("{:?}", result.rows),
        other => panic!("expected Explain, got {other:?}"),
    }
}

/// `COPY ... FROM STDIN` を開始→データ投入→確定する。成功なら受理行数。
fn copy_from<'e>(
    core: &'e EngineCore,
    tenant: &str,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'e>,
    sql: &str,
    data: &[u8],
) -> Result<u64, SqlSurfaceError> {
    let policy = ctx(tenant);
    let plan = core.begin_copy_in_txn(&policy, session, txn, sql)?;
    let CopyPlan::From(mut cs) = plan else {
        panic!("expected COPY FROM STDIN plan");
    };
    cs.feed(data)?;
    let batch = cs.finish()?;
    core.commit_copy_in_txn_in_session(&policy, session, txn, batch)
        .map(|o| o.rows_affected)
}

fn copy_to_rows<'e>(
    core: &'e EngineCore,
    tenant: &str,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'e>,
    sql: &str,
) -> Result<usize, SqlSurfaceError> {
    match core.begin_copy_in_txn(&ctx(tenant), session, txn, sql)? {
        CopyPlan::To(_, result, _) => Ok(result.rows.len()),
        CopyPlan::From(_) => panic!("expected COPY TO plan"),
    }
}

/// DDL の 3 種（`CREATE TABLE`・`ADD COLUMN`・`CREATE INDEX`）を積んだ Tx を作る。
fn ddl_tx<'a>(core: &'a EngineCore, session: &mut SessionState) -> SessionTransaction<'a> {
    let mut txn = core.new_session_transaction();
    begin(core, session, &mut txn);
    tx_ok(core, session, &mut txn, CREATE_T);
    tx_ok(
        core,
        session,
        &mut txn,
        "ALTER TABLE t ADD COLUMN extra INTEGER",
    );
    tx_ok(core, session, &mut txn, "CREATE INDEX t_body ON t (body)");
    txn
}

/// 同じ Tx で作った表への `COPY FROM`: 受理行数・COMMIT 後の行数・ROLLBACK 後は表ごと消える。
#[test]
fn copy_from_after_create_table_commits_and_rolls_back() {
    let (core, _guard) = new_core("sql3550-copy-commit");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, CREATE_T);
    let n = copy_from(
        &core,
        "alice",
        &mut session,
        &mut txn,
        "COPY t (id, body) FROM STDIN USING OPERATION_ID 'c3550-1'",
        b"1\ta\n2\tb\n3\tc\n",
    )
    .expect("COPY after CREATE TABLE");
    assert_eq!(n, 3);
    assert_eq!(txn.status(), TransactionStatus::InTransaction);
    // COMMIT 前は別セッション（別テナントを含む）から表の存在も見えない。
    assert_eq!(read_rows(&core, "alice", "SELECT id FROM t"), Err("42P01"));
    assert_eq!(read_rows(&core, "bob", "SELECT id FROM t"), Err("42P01"));
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(read_rows(&core, "alice", "SELECT id FROM t"), Ok(3));
    // RLS: 別テナントには自テナントの行（0 件）しか見えない。
    assert_eq!(read_rows(&core, "bob", "SELECT id FROM t"), Ok(0));

    // ROLLBACK: 別の表を作って COPY した Tx は痕跡を残さない。
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE TABLE u (id BIGINT PRIMARY KEY)",
    );
    let n = copy_from(
        &core,
        "alice",
        &mut session,
        &mut txn,
        "COPY u (id) FROM STDIN USING OPERATION_ID 'c3550-2'",
        b"1\n2\n",
    )
    .expect("COPY");
    assert_eq!(n, 2);
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    assert_eq!(read_rows(&core, "alice", "SELECT id FROM u"), Err("42P01"));
}

/// `ADD COLUMN` の後の `COPY FROM` が新しい列を書け、ROLLBACK で列ごと消える。
#[test]
fn copy_from_after_add_column_writes_the_new_column() {
    let (core, _guard) = new_core("sql3550-copy-add-column");
    let mut session = ddl_session();
    core.execute_sql_in_session(&ctx("alice"), &mut session, CREATE_T)
        .expect("create");
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    // 確定済みの表に列が無い間は、新しい列を指す `COPY` が通らない（確定済みカタログと食い違わない）。
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER TABLE t ADD COLUMN extra INTEGER",
    );
    let n = copy_from(
        &core,
        "alice",
        &mut session,
        &mut txn,
        "COPY t (id, body, extra) FROM STDIN USING OPERATION_ID 'c3550-3'",
        b"1\ta\t10\n2\tb\t20\n",
    )
    .expect("COPY into the added column");
    assert_eq!(n, 2);
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    assert_eq!(read_rows(&core, "alice", "SELECT id FROM t"), Ok(0));
    assert_eq!(
        read_rows(&core, "alice", "SELECT extra FROM t"),
        Err("42703")
    );
}

/// 一意索引の後の `COPY FROM` の重複は `23505` で Tx を `Failed` にし、痕跡を残さない。
#[test]
fn copy_from_after_create_unique_index_rejects_duplicates() {
    let (core, _guard) = new_core("sql3550-copy-unique");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE TABLE t (id BIGINT PRIMARY KEY, body TEXT)",
    );
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE UNIQUE INDEX t_body_u ON t (body)",
    );
    let err = copy_from(
        &core,
        "alice",
        &mut session,
        &mut txn,
        "COPY t (id, body) FROM STDIN USING OPERATION_ID 'c3550-4'",
        b"1\tdup\n2\tdup\n",
    )
    .expect_err("duplicate under the unique index");
    assert_eq!(err.wire_code(), "23505");
    assert_eq!(txn.status(), TransactionStatus::Failed);
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    assert_eq!(read_rows(&core, "alice", "SELECT id FROM t"), Err("42P01"));
}

/// `COPY TO` は同じ Tx の未 commit 行を読み、3 テナントのうち自テナントの行だけが出る。
#[test]
fn copy_to_after_ddl_reads_own_uncommitted_rows_only() {
    let (core, _guard) = new_core("sql3550-copy-to");
    let mut session = ddl_session();
    core.execute_sql_in_session(&ctx("alice"), &mut session, CREATE_T)
        .expect("create");
    for (tenant, id) in [("bob", 100), ("carol", 200)] {
        core.execute_sql_in_session(
            &ctx(tenant),
            &mut SessionState::default(),
            &format!(
                "INSERT INTO t (id, body) VALUES ({id}, 'x') USING OPERATION_ID 'seed-{tenant}'"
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
        "CREATE INDEX t_body ON t (body)",
    );
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "INSERT INTO t (id, body) VALUES (1, 'a') USING OPERATION_ID 'own-1'",
    );
    let rows = copy_to_rows(&core, "alice", &mut session, &mut txn, "COPY t TO STDOUT")
        .expect("COPY TO after DDL");
    assert_eq!(rows, 1, "only the own tenant's uncommitted row is visible");
    // COPY FROM の後の件数にも他テナントの行は現れない。
    let n = copy_from(
        &core,
        "alice",
        &mut session,
        &mut txn,
        "COPY t (id, body) FROM STDIN USING OPERATION_ID 'c3550-5'",
        b"2\tb\n3\tc\n",
    )
    .expect("COPY FROM");
    assert_eq!(n, 2);
    let rows =
        copy_to_rows(&core, "alice", &mut session, &mut txn, "COPY t TO STDOUT").expect("COPY TO");
    assert_eq!(rows, 3);
    // 存在しない表は DDL の前後で同じ SQLSTATE（他テナントの表の存在を区別できない）。
    let err = copy_to_rows(
        &core,
        "alice",
        &mut session,
        &mut txn,
        "COPY nosuch TO STDOUT",
    )
    .expect_err("undefined table");
    assert_eq!(err.wire_code(), "42P01");
    assert_eq!(txn.status(), TransactionStatus::Failed);
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
}

/// DDL 済みの Tx の各形の `EXPLAIN` が受理される（`Explain` の結果を返す）。
#[test]
fn explain_forms_are_accepted_after_ddl() {
    let (core, _guard) = new_core("sql3550-explain-forms");
    let mut session = ddl_session();
    let forms = [
        "EXPLAIN SELECT id FROM t",
        "EXPLAIN SELECT extra FROM t WHERE id = 1 LIMIT 5",
        "EXPLAIN SELECT COUNT(*) FROM t",
        "EXPLAIN SELECT body, COUNT(*) FROM t GROUP BY body",
        "EXPLAIN SELECT a.id FROM t a JOIN t b ON a.id = b.id",
        "EXPLAIN SELECT id FROM t UNION SELECT id FROM t",
        "EXPLAIN WITH c AS (SELECT id FROM t) SELECT id FROM c",
        "EXPLAIN INSERT INTO t (id, body) VALUES (1, 'a')",
        "EXPLAIN UPDATE t SET body = 'x' WHERE id = 1",
        "EXPLAIN DELETE FROM t WHERE id = 1",
        "EXPLAIN ANALYZE SELECT id FROM t",
        "EXPLAIN (FORMAT JSON) SELECT id FROM t",
    ];
    for sql in forms {
        let mut txn = ddl_tx(&core, &mut session);
        let out = tx_as(&core, "alice", &mut session, &mut txn, sql)
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        assert!(
            matches!(out, SqlOutcome::Explain(_)),
            "{sql}: expected Explain, got {out:?}"
        );
        assert_eq!(txn.status(), TransactionStatus::InTransaction, "{sql}");
        tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    }
    // ROLLBACK 後は表が残らない（EXPLAIN が確定済みカタログへ何も書かない）。
    assert_eq!(read_rows(&core, "alice", "SELECT id FROM t"), Err("42P01"));
}

/// `EXPLAIN (VERBOSE)` は Issue #3775 で受理する。`output:` の列導出が共有 write txn を読むため、同じ Tx で
/// 追加した列（`extra`）が出る。詳細は `sql3775_txn_explain_verbose.rs`。
#[test]
fn explain_verbose_after_ddl_is_accepted() {
    let (core, _guard) = new_core("sql3550-explain-verbose");
    let mut session = ddl_session();
    let mut txn = ddl_tx(&core, &mut session);
    let text = explain_text(tx_ok(
        &core,
        &mut session,
        &mut txn,
        "EXPLAIN (VERBOSE) SELECT id, extra FROM t",
    ));
    assert!(text.contains("output:") && text.contains("extra"), "{text}");
    assert_eq!(txn.status(), TransactionStatus::InTransaction);
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
}

/// `EXPLAIN ANALYZE ... USING PLAN` は DDL の有無によらず構文の段で固定文言の `0A000` になる
/// （LLM・embedder の I/O を伴うため fail-closed。#2054）。DDL 済みの Tx でも、同じ DDL を先に確定させた世界の Tx
/// と SQLSTATE・文言が一致する。素の `SELECT ... USING PLAN` は Issue #3743 で受理へ移り、`0A000` にならない
/// （VECTOR 列を持たない表なので別の分類で失敗する。受理後の結果は `sql3743_matrix.rs`）。
// intentional: docs/design/explain-search-engine-exposure.md
#[test]
fn explain_analyze_using_plan_after_ddl_matches_the_committed_oracle_rejection() {
    let (core, _guard) = new_core("sql3550-analyze-using-plan");
    let mut session = ddl_session();
    let plain = "SELECT id FROM t USING PLAN('find a') LIMIT 5";
    let analyze = format!("EXPLAIN ANALYZE {plain}");

    let mut txn = ddl_tx(&core, &mut session);
    let err = tx_as(&core, "alice", &mut session, &mut txn, &analyze).expect_err("analyze");
    assert_eq!(err.wire_code(), "0A000");
    assert_eq!(
        err.to_string(),
        "feature not supported: EXPLAIN ANALYZE is not supported with USING PLAN"
    );
    assert_eq!(txn.status(), TransactionStatus::Failed);
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");

    // オラクル: DDL なしの Tx（表は先に確定済み）。
    let (oracle, _g2) = new_core("sql3550-analyze-oracle");
    let mut osession = ddl_session();
    oracle
        .execute_sql_in_session(&ctx("alice"), &mut osession, CREATE_T)
        .expect("create");
    let mut otxn = oracle.new_session_transaction();
    begin(&oracle, &mut osession, &mut otxn);
    let oerr = tx_as(&oracle, "alice", &mut osession, &mut otxn, &analyze).expect_err("oracle");
    assert_eq!(err.to_string(), oerr.to_string());
    assert_eq!(err.wire_code(), oerr.wire_code());

    // 素の SELECT は受理側へ移った（`0A000` ではなく、VECTOR 列を持たない表への検索は束縛前検証の `22000`）。
    // 受理後の結果は `sql3743_matrix.rs`。DDL を積んでいない Tx の SQLSTATE・文言と一致する。
    let mut txn = ddl_tx(&core, &mut session);
    let plain_err = tx_as(&core, "alice", &mut session, &mut txn, plain).expect_err("no planner");
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    let mut otxn = oracle.new_session_transaction();
    begin(&oracle, &mut osession, &mut otxn);
    let oplain = tx_as(&oracle, "alice", &mut osession, &mut otxn, plain).expect_err("oracle");
    assert_eq!(plain_err.wire_code(), "22000");
    assert_eq!(
        plain_err.to_string(),
        "invalid input: table has no VECTOR column"
    );
    assert_eq!(plain_err.to_string(), oplain.to_string());
}

/// DDL 済みの Tx の `EXPLAIN ANALYZE <DML>` は同じ Tx で実際に実行し、ROLLBACK で巻き戻る。
#[test]
fn explain_analyze_dml_runs_inside_the_ddl_transaction() {
    let (core, _guard) = new_core("sql3550-explain-analyze-dml");
    let mut session = ddl_session();
    let mut txn = ddl_tx(&core, &mut session);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "EXPLAIN ANALYZE INSERT INTO t (id, body) VALUES (1, 'a') USING OPERATION_ID 'ea-1'",
    );
    let out = tx_ok(&core, &mut session, &mut txn, "SELECT id FROM t");
    match out {
        SqlOutcome::Query(r) => assert_eq!(r.rows.len(), 1),
        other => panic!("expected Query, got {other:?}"),
    }
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    assert_eq!(read_rows(&core, "alice", "SELECT id FROM t"), Err("42P01"));
}

/// ADD COLUMN で足した列は同じ Tx の `EXPLAIN` が束縛でき、未知の列は確定済みの表と同じ `42703`。
#[test]
fn explain_binds_against_the_transaction_schema() {
    let (core, _guard) = new_core("sql3550-explain-bind");
    let mut session = ddl_session();
    core.execute_sql_in_session(&ctx("alice"), &mut session, CREATE_T)
        .expect("create");
    // 確定済みの表には `extra` 列が無い。
    assert_eq!(
        read_rows(&core, "alice", "SELECT extra FROM t"),
        Err("42703")
    );
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER TABLE t ADD COLUMN extra INTEGER",
    );
    let text = explain_text(tx_ok(
        &core,
        &mut session,
        &mut txn,
        "EXPLAIN SELECT extra FROM t WHERE extra = 1 LIMIT 3",
    ));
    assert!(!text.is_empty());
    assert_eq!(
        tx_code(
            &core,
            &mut session,
            &mut txn,
            "EXPLAIN SELECT nosuch FROM t"
        ),
        "42703"
    );
    assert_eq!(txn.status(), TransactionStatus::Failed);
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
}

/// V4: ROLLBACK した Tx の EXPLAIN・COPY が、後から同名の表・索引を作る別セッションへ古い内容を漏らさない。
#[test]
fn rolled_back_explain_and_copy_leave_no_stale_state_for_a_same_named_table() {
    let (core, _guard) = new_core("sql3550-stale");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE TABLE s1 (id BIGINT PRIMARY KEY, body TEXT)",
    );
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE INDEX s1_body ON s1 (body)",
    );
    tx_ok(&core, &mut session, &mut txn, "EXPLAIN SELECT body FROM s1");
    copy_from(
        &core,
        "alice",
        &mut session,
        &mut txn,
        "COPY s1 (id, body) FROM STDIN USING OPERATION_ID 'c3550-6'",
        b"1\tstale\n",
    )
    .expect("COPY");
    copy_to_rows(&core, "alice", &mut session, &mut txn, "COPY s1 TO STDOUT").expect("COPY TO");
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    // 同名で列構成の違う表を別セッションが作る。古い列・行・索引は見えない。
    core.execute_sql_in_session(
        &ctx("alice"),
        &mut session,
        "CREATE TABLE s1 (id BIGINT PRIMARY KEY, other TEXT)",
    )
    .expect("recreate");
    assert_eq!(read_rows(&core, "alice", "SELECT id FROM s1"), Ok(0));
    assert_eq!(
        read_rows(&core, "alice", "SELECT body FROM s1"),
        Err("42703")
    );
    let mut txn2 = core.new_session_transaction();
    let out = core
        .execute_sql_in_txn(
            &ctx("alice"),
            &mut session,
            &mut txn2,
            "EXPLAIN SELECT other FROM s1",
        )
        .expect("explain on the recreated table");
    assert!(matches!(out, SqlOutcome::Explain(_)));
}

/// 結線していない形は `0A000` で fail-closed（Tx は `Failed`）。SCHEMA の DDL・権限の DDL の後の `COPY`・`EXPLAIN`
/// （DROP の後の `EXPLAIN` は #3721、`COPY FROM` は #3773 で受理。DROP の後の `COPY TO` は別テスト）。
// tracked: #4338
// intentional: docs/design/explicit-transaction.md
#[test]
fn unwired_forms_after_ddl_are_rejected_with_0a000() {
    let (core, _guard) = new_core("sql3550-rejects");
    let mut session = ddl_session();
    core.execute_sql_in_session(&ctx("alice"), &mut session, CREATE_T)
        .expect("create");
    // (ラベル, 積む DDL)。
    let setups: [(&str, &[&str]); 1] = [
        // 要素つき作成は `schema_reshaped`（空の SCHEMA を足しただけの形は Issue #3748 で受理に変わった）。
        ("schema", &["CREATE SCHEMA sx CREATE TABLE sxt (k INTEGER)"]),
    ];
    // 結線済みの guarded の混在（ロールとポリシー）は受理する（Issue #4345。結果は `sql4345_guarded_mixtures` がオラクルと照合）。
    for follow in ["EXPLAIN SELECT id FROM t", "COPY t TO STDOUT"] {
        let mut txn = core.new_session_transaction();
        begin(&core, &mut session, &mut txn);
        tx_ok(&core, &mut session, &mut txn, "CREATE ROLE rx");
        tx_ok(
            &core,
            &mut session,
            &mut txn,
            "ALTER TABLE t ENABLE ROW LEVEL SECURITY",
        );
        assert_eq!(follow_code(&core, &mut session, &mut txn, follow), "ok");
        tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    }
    core.execute_sql_in_session(
        &ctx("alice"),
        &mut session,
        "CREATE INDEX t_idx ON t (body)",
    )
    .expect("seed index");
    for (label, ddls) in setups {
        for follow in ["EXPLAIN SELECT id FROM t", "COPY t TO STDOUT"] {
            let mut txn = core.new_session_transaction();
            begin(&core, &mut session, &mut txn);
            for d in ddls {
                tx_ok(&core, &mut session, &mut txn, d);
            }
            let code = if follow.starts_with("COPY") {
                core.begin_copy_in_txn(&ctx("alice"), &session, &mut txn, follow)
                    .map(|_| "ok")
                    .unwrap_or_else(|e| e.wire_code())
            } else {
                tx_code(&core, &mut session, &mut txn, follow)
            };
            assert_eq!(code, "0A000", "{label}: {follow}");
            assert_eq!(txn.status(), TransactionStatus::Failed, "{label}: {follow}");
            tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
        }
    }
}

/// 文 `follow` を実行し、wire_code（受理なら `"ok"`）を返す。`COPY` は簡易クエリの入口、それ以外は通常の実行。
fn follow_code<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    follow: &str,
) -> &'static str {
    if follow.starts_with("COPY") {
        core.begin_copy_in_txn(&ctx("alice"), session, txn, follow)
            .map(|_| "ok")
            .unwrap_or_else(|e| e.wire_code())
    } else {
        tx_as(core, "alice", session, txn, follow)
            .map(|_| "ok")
            .unwrap_or_else(|e| e.wire_code())
    }
}

const DROPPED_FOLLOWS: [&str; 5] = [
    "EXPLAIN SELECT id FROM t",
    "EXPLAIN ANALYZE SELECT id FROM t",
    "EXPLAIN INSERT INTO t (id, body) VALUES (1, 'a')",
    "COPY t TO STDOUT",
    "COPY t FROM STDIN",
];

/// #3721: `dropped` の Tx（`DROP INDEX`・別表の `DROP TABLE`）では `EXPLAIN`（`ANALYZE`・`INSERT ... VALUES` 含む）を受理し、
/// Tx は `InTransaction` のまま。
#[test]
fn explain_is_accepted_after_drop() {
    let (core, _guard) = new_core("sql3550-after-drop");
    let mut session = ddl_session();
    for ddl in [CREATE_T, "CREATE TABLE u (id BIGINT PRIMARY KEY)"] {
        core.execute_sql_in_session(&ctx("alice"), &mut session, ddl)
            .expect("create");
    }
    core.execute_sql_in_session(
        &ctx("alice"),
        &mut session,
        "CREATE INDEX t_idx ON t (body)",
    )
    .expect("seed index");
    for drop_sql in ["DROP INDEX t_idx", "DROP TABLE u"] {
        for follow in &DROPPED_FOLLOWS {
            let mut txn = core.new_session_transaction();
            begin(&core, &mut session, &mut txn);
            tx_ok(&core, &mut session, &mut txn, drop_sql);
            let code = follow_code(&core, &mut session, &mut txn, follow);
            assert_eq!(code, "ok", "{drop_sql}: {follow}");
            assert_eq!(
                txn.status(),
                TransactionStatus::InTransaction,
                "{drop_sql}: {follow}"
            );
            tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
        }
    }
}

/// 統合（#3549 × #3550）: `dropped` の Tx では `COPY ... TO`（簡易クエリ）を受理し、Tx は `InTransaction` のまま（Issue #3774）。
#[test]
fn copy_to_is_accepted_after_drop() {
    let (core, _guard) = new_core("sql3550-copy-to-after-drop");
    let mut session = ddl_session();
    for ddl in [CREATE_T, "CREATE TABLE u (id BIGINT PRIMARY KEY)"] {
        core.execute_sql_in_session(&ctx("alice"), &mut session, ddl)
            .expect("create");
    }
    core.execute_sql_in_session(
        &ctx("alice"),
        &mut session,
        "CREATE INDEX t_idx ON t (body)",
    )
    .expect("seed index");
    for drop_sql in ["DROP INDEX t_idx", "DROP TABLE u"] {
        let mut txn = core.new_session_transaction();
        begin(&core, &mut session, &mut txn);
        tx_ok(&core, &mut session, &mut txn, drop_sql);
        let code = follow_code(&core, &mut session, &mut txn, "COPY t TO STDOUT");
        assert_eq!(code, "ok", "{drop_sql}");
        assert_eq!(txn.status(), TransactionStatus::InTransaction, "{drop_sql}");
        tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    }
}

/// `dropped` の Tx では `COPY ... FROM STDIN`（簡易クエリ）を受理し、Tx は `InTransaction` のまま（Issue #3773）。
#[test]
fn copy_from_is_accepted_after_drop() {
    let (core, _guard) = new_core("sql3550-copy-from-after-drop");
    let mut session = ddl_session();
    for ddl in [CREATE_T, "CREATE TABLE u (id BIGINT PRIMARY KEY)"] {
        core.execute_sql_in_session(&ctx("alice"), &mut session, ddl)
            .expect("create");
    }
    core.execute_sql_in_session(
        &ctx("alice"),
        &mut session,
        "CREATE INDEX t_idx ON t (body)",
    )
    .expect("seed index");
    for drop_sql in ["DROP INDEX t_idx", "DROP TABLE u"] {
        let mut txn = core.new_session_transaction();
        begin(&core, &mut session, &mut txn);
        tx_ok(&core, &mut session, &mut txn, drop_sql);
        let code = follow_code(&core, &mut session, &mut txn, "COPY t FROM STDIN");
        assert_eq!(code, "ok", "{drop_sql}");
        assert_eq!(txn.status(), TransactionStatus::InTransaction, "{drop_sql}");
        tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    }
}

/// 表そのものを `DROP TABLE` した Tx では、その表への `EXPLAIN` は解析段で `42P01`（重ね見が消えた表を「無い」とする。
/// PG と同じで、他テナントの存在情報は含まない）、`COPY FROM`（Issue #3773）・`COPY TO`（Issue #3774）も宛先解決で `42P01`。消えた表は読まれない。
#[test]
fn explain_and_copy_on_the_dropped_table_itself_never_read_it() {
    let (core, _guard) = new_core("sql3550-after-drop-self");
    let mut session = ddl_session();
    core.execute_sql_in_session(&ctx("alice"), &mut session, CREATE_T)
        .expect("create");
    for follow in DROPPED_FOLLOWS {
        let mut txn = core.new_session_transaction();
        begin(&core, &mut session, &mut txn);
        tx_ok(&core, &mut session, &mut txn, "DROP TABLE t");
        let code = follow_code(&core, &mut session, &mut txn, follow);
        // `EXPLAIN`・`COPY FROM`・`COPY TO` はいずれも解決段が `42P01`。消えた表は読まない。
        assert_eq!(code, "42P01", "{follow}");
        assert_eq!(txn.status(), TransactionStatus::Failed, "{follow}");
        tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    }
}

/// DROP の前に切った savepoint へ `ROLLBACK TO` すると `dropped` が戻り、`EXPLAIN`・`COPY` がまた受理される。
/// DROP の後に切った savepoint へ戻っても `dropped` のままで、`EXPLAIN`・`COPY FROM`・`COPY TO` を受理する（#3773・#3774）。
#[test]
fn rollback_to_before_drop_restores_explain_and_copy() {
    let (core, _guard) = new_core("sql3550-drop-savepoint");
    let mut session = ddl_session();
    core.execute_sql_in_session(&ctx("alice"), &mut session, CREATE_T)
        .expect("create");
    core.execute_sql_in_session(
        &ctx("alice"),
        &mut session,
        "CREATE INDEX t_idx ON t (body)",
    )
    .expect("seed index");
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    // DDL を 1 つ積んで `has_ddl` にしてから savepoint を切る（DROP はまだ無い）。
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE TABLE v (id BIGINT PRIMARY KEY)",
    );
    tx_ok(&core, &mut session, &mut txn, "SAVEPOINT before_drop");
    tx_ok(&core, &mut session, &mut txn, "DROP INDEX t_idx");
    tx_ok(&core, &mut session, &mut txn, "SAVEPOINT after_drop");
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO after_drop");
    assert_eq!(
        follow_code(&core, &mut session, &mut txn, "EXPLAIN SELECT id FROM t"),
        "ok"
    );
    assert_eq!(
        follow_code(&core, &mut session, &mut txn, "COPY t TO STDOUT"),
        "ok"
    );
    assert_eq!(txn.status(), TransactionStatus::InTransaction);
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO after_drop");
    assert_eq!(
        follow_code(&core, &mut session, &mut txn, "COPY t FROM STDIN"),
        "ok"
    );
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO after_drop");
    // 失敗した Tx は savepoint へ戻って復帰する。
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO before_drop");
    for follow in ["EXPLAIN SELECT id FROM t", "COPY t TO STDOUT"] {
        assert_eq!(
            follow_code(&core, &mut session, &mut txn, follow),
            "ok",
            "{follow}"
        );
    }
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
}

/// `EXPLAIN INSERT ... SELECT` は DDL 済みの Tx で受理する（Issue #3722。束縛・内側の計画とも write txn を読む）。
#[test]
fn explain_insert_select_after_ddl_is_accepted() {
    let (core, _guard) = new_core("sql3550-explain-insert-select");
    let mut session = ddl_session();
    let mut txn = ddl_tx(&core, &mut session);
    // 計画の全行を絶対値で固定する（受理しただけでは、同じ Tx で作った `t` を解決した計画かどうかが分からない）。
    let SqlOutcome::Explain(plan) = tx_ok(
        &core,
        &mut session,
        &mut txn,
        "EXPLAIN INSERT INTO t (id, body) SELECT id, body FROM t",
    ) else {
        panic!("EXPLAIN INSERT ... SELECT must return a plan");
    };
    let lines: Vec<String> = plan
        .rows
        .iter()
        .map(|row| format!("{:?}", row.cells))
        .collect();
    assert_eq!(
        lines,
        [
            "[Text(\"insert\")]",
            "[Text(\"insert_source: select\")]",
            "[Text(\"on_conflict: none\")]",
            "[Text(\"returning: none\")]",
            "[Text(\"operation_id: none\")]",
            "[Text(\"-> select\")]",
            "[Text(\"     scalar_plan: plain_scan\")]",
            "[Text(\"     access_path: full_scan\")]",
        ]
    );
    assert_eq!(txn.status(), TransactionStatus::InTransaction);
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
}

/// 結合形 `UPDATE ... FROM` の `EXPLAIN` は DDL 済みの Tx で受理する（Issue #3777。write txn から計画する）。
#[test]
fn explain_update_from_after_ddl_is_accepted() {
    let (core, _guard) = new_core("sql3550-explain-update-from");
    let mut session = ddl_session();
    let mut txn = ddl_tx(&core, &mut session);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE TABLE u (id BIGINT PRIMARY KEY, body TEXT)",
    );
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "EXPLAIN UPDATE t SET body = u.body FROM u WHERE t.id = u.id",
    );
    assert_ne!(txn.status(), TransactionStatus::Failed);
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
}

/// `search_path = public, s` で同じ Tx に public の表を作ったとき、`COPY` は後順位の確定済み `s` の同名表へ書かない。
#[test]
fn copy_resolves_to_the_earlier_path_table_created_in_the_transaction() {
    let (core, _guard) = new_core("sql3550-copy-search-path");
    let mut session = ddl_session();
    for sql in [
        "CREATE SCHEMA s",
        "SET search_path TO s, public",
        "CREATE TABLE t (id BIGINT PRIMARY KEY, body TEXT)",
        "SET search_path TO public, s",
    ] {
        core.execute_sql_in_session(&ctx("alice"), &mut session, sql)
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    }
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, CREATE_T);
    let n = copy_from(
        &core,
        "alice",
        &mut session,
        &mut txn,
        "COPY t (id, body) FROM STDIN USING OPERATION_ID 'c3550-7'",
        b"1\ta\n2\tb\n",
    )
    .expect("COPY");
    assert_eq!(n, 2);
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    // 先順位の public.t に 2 行、後順位の s.t は不変（0 行）。
    assert_eq!(read_rows(&core, "alice", "SELECT id FROM public.t"), Ok(2));
    assert_eq!(read_rows(&core, "alice", "SELECT id FROM s.t"), Ok(0));
}

/// 評価後射影形ビュー経由の `EXPLAIN` は、DDL 済みの Tx でも autocommit と同じ `42601`（ビュー経由の
/// `COPY (SELECT ...) TO` も DDL の有無にかかわらず構文段で `42601`）。
#[test]
fn view_reads_via_explain_after_ddl_match_autocommit() {
    let (core, _guard) = new_core("sql3550-view");
    let mut session = ddl_session();
    for sql in [CREATE_T, "CREATE VIEW v AS SELECT id, body FROM t LIMIT 10"] {
        core.execute_sql_in_session(&ctx("alice"), &mut session, sql)
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    }
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE INDEX t_body ON t (body)",
    );
    assert_eq!(
        tx_code(
            &core,
            &mut session,
            &mut txn,
            "EXPLAIN SELECT id FROM v LIMIT 5"
        ),
        "42601"
    );
    assert_eq!(txn.status(), TransactionStatus::Failed);
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
}

/// `EXPLAIN INSERT ... VALUES ... ON CONFLICT ON CONSTRAINT <name>` の結果（`"ok"`／wire_code）。`pre` が真なら DDL を
/// autocommit で先に確定させ（DDL を積んでいない Tx）、偽なら同じ Tx で DDL を積む。`explain` が偽なら EXPLAIN なしの
/// 同じ文を実行する（比較用）。
fn conflict_constraint_code(pre: bool, explain: bool, name: &str) -> &'static str {
    let (core, _guard) = new_core(&format!("sql3550-conflict-{pre}-{explain}-{name}"));
    let mut session = ddl_session();
    let ddls = [
        "CREATE TABLE v (id BIGINT PRIMARY KEY, k INTEGER, m INTEGER, CONSTRAINT v_k_key UNIQUE (k))",
        "CREATE UNIQUE INDEX ui ON v (m)",
    ];
    if pre {
        for d in ddls {
            core.execute_sql_in_session(&ctx("alice"), &mut session, d)
                .expect("pre ddl");
        }
    }
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    if !pre {
        for d in ddls {
            tx_ok(&core, &mut session, &mut txn, d);
        }
    }
    let prefix = if explain { "EXPLAIN " } else { "" };
    let sql = format!(
        "{prefix}INSERT INTO v (id, k, m) VALUES (1, 2, 3) ON CONFLICT ON CONSTRAINT {name} DO NOTHING"
    );
    let code = follow_code(&core, &mut session, &mut txn, &sql);
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    code
}

/// 同じ Tx で作った表・索引に対する `EXPLAIN INSERT ... ON CONFLICT ON CONSTRAINT` は、EXPLAIN なしの `INSERT`・
/// DDL を積んでいない Tx の `EXPLAIN` と同じ結果になる（制約名は受理、索引由来の名前・存在しない名前は `42704`）。
#[test]
fn explain_insert_on_constraint_matches_insert_after_ddl() {
    for (name, expected) in [
        ("v_pkey", "ok"),
        ("v_k_key", "ok"),
        ("ui", "42704"),
        ("no_such_name", "42704"),
    ] {
        let explain_ddl = conflict_constraint_code(false, true, name);
        let insert_ddl = conflict_constraint_code(false, false, name);
        let explain_pre = conflict_constraint_code(true, true, name);
        assert_eq!(explain_ddl, expected, "explain after ddl: {name}");
        assert_eq!(insert_ddl, expected, "insert after ddl: {name}");
        assert_eq!(explain_pre, expected, "explain without ddl: {name}");
    }
}

/// 一意索引を DROP した Tx（`dropped`）の `EXPLAIN INSERT ... ON CONSTRAINT <消えた索引名>` は `42704`（#3721。
/// DROP を確定させた後の `EXPLAIN`・`INSERT` と一致する）。
#[test]
fn explain_insert_on_constraint_after_drop_index_matches_committed_drop() {
    let (core, _guard) = new_core("sql3550-conflict-dropped");
    let mut session = ddl_session();
    for d in [
        "CREATE TABLE v (id BIGINT PRIMARY KEY, m INTEGER)",
        "CREATE UNIQUE INDEX ui ON v (m)",
    ] {
        core.execute_sql_in_session(&ctx("alice"), &mut session, d)
            .expect("pre ddl");
    }
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "DROP INDEX ui");
    assert_eq!(
        follow_code(
            &core,
            &mut session,
            &mut txn,
            "EXPLAIN INSERT INTO v (id, m) VALUES (1, 2) ON CONFLICT ON CONSTRAINT ui DO NOTHING"
        ),
        "42704"
    );
    assert_eq!(txn.status(), TransactionStatus::Failed);
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
}
