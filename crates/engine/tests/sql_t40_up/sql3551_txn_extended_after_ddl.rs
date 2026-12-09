//! DDL を積んだ明示 Tx で、拡張クエリ（Parse／Bind／Execute）の文を受理する結合テスト（Issue #3551。
//! SQL-80・SQL-31 のポインタ。設計記録: `docs/design/explicit-transaction.md` V7）。
//!
//! wire-server の拡張クエリ経路と同じ呼び出し順（txn 対応の Parse → `refresh_prepared_in_txn` →
//! `bind_refreshed_in_txn` → `describe_parsed_in_txn` → `execute_prepared_in_txn`）で、同じ Tx の DDL の後の
//! `INSERT`・`SELECT`・`UPDATE`・`DELETE`・`TRUNCATE` が通ること、DDL の前に Parse した文が古いスキーマで実行されない
//! こと、テナント境界が簡易クエリと同じであることを固定する。照合の根拠を持たない生の `ParsedSql` を拒否する安全弁は
//! `sql80_txn_table_ddl.rs` の `extended_execute_after_ddl_is_rejected_for_everything_but_ddl` が固定する。

use std::sync::Arc;

use engine::core::{EngineCore, PreparedSql};
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::mode::SessionState;
use engine::sql::transaction::{SessionTransaction, TransactionStatus};
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::sql3737_common::probe_in_tx;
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

/// DDL 権限を持ち、解決テナントを束縛したセッション（wire-server の接続と同じ）。
fn session_for(tenant: &str) -> SessionState {
    let mut session = SessionState::default();
    session.allow_ddl();
    assert!(session.bind_resolution_tenant(tenant));
    session
}

const CREATE_T: &str = "CREATE TABLE t (id BIGINT PRIMARY KEY, body TEXT)";

/// 解決テナントを束縛しない、DDL 権限だけのセッション。wire-server の接続は認証後に必ず束縛するため、
/// engine を直接使う経路でだけ作れる（Issue #3817）。
fn unbound_session() -> SessionState {
    let mut session = SessionState::default();
    session.allow_ddl();
    session
}

fn simple<'a>(
    core: &'a EngineCore,
    tenant: &str,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> Result<SqlOutcome, SqlSurfaceError> {
    core.execute_sql_in_txn(&ctx(tenant), session, txn, sql)
}

fn simple_ok<'a>(
    core: &'a EngineCore,
    tenant: &str,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> SqlOutcome {
    simple(core, tenant, session, txn, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"))
}

fn parse<'a>(
    core: &'a EngineCore,
    session: &SessionState,
    txn: &SessionTransaction<'a>,
    sql: &str,
) -> Result<Arc<PreparedSql>, SqlSurfaceError> {
    core.parse_sql_prepared_with_declared_in_txn(session, txn, sql, &[])
        .map(Arc::new)
}

fn text(v: &str) -> Option<Vec<u8>> {
    Some(v.as_bytes().to_vec())
}

/// Bind まで（wire の Bind と同じ順）。portal に相当する `(準備済み文, 束縛済みの文)` を返す。
fn bind<'a>(
    core: &'a EngineCore,
    session: &SessionState,
    txn: &SessionTransaction<'a>,
    prepared: &Arc<PreparedSql>,
    values: &[Option<Vec<u8>>],
) -> Result<(Arc<PreparedSql>, engine::core::ParsedSql), SqlSurfaceError> {
    let refreshed = core.refresh_prepared_in_txn(session, txn, prepared)?;
    let parsed = core.bind_refreshed_in_txn(session, txn, &refreshed, values)?;
    core.describe_parsed_in_txn(session, txn, &parsed)?;
    Ok((refreshed, parsed))
}

fn execute<'a>(
    core: &'a EngineCore,
    tenant: &str,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    portal: &(Arc<PreparedSql>, engine::core::ParsedSql),
) -> Result<SqlOutcome, SqlSurfaceError> {
    core.execute_prepared_in_txn(&ctx(tenant), session, txn, &portal.0, &portal.1)
}

/// Parse → Bind → Execute を 1 回で行う。
fn ext<'a>(
    core: &'a EngineCore,
    tenant: &str,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
    values: &[Option<Vec<u8>>],
) -> Result<SqlOutcome, SqlSurfaceError> {
    let prepared = parse(core, session, txn, sql)?;
    let portal = bind(core, session, txn, &prepared, values)?;
    execute(core, tenant, session, txn, &portal)
}

fn ext_ok<'a>(
    core: &'a EngineCore,
    tenant: &str,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
    values: &[Option<Vec<u8>>],
) -> SqlOutcome {
    ext(core, tenant, session, txn, sql, values).unwrap_or_else(|e| panic!("{sql}: {e:?}"))
}

fn rows(outcome: SqlOutcome) -> usize {
    match outcome {
        SqlOutcome::Query(result) => result.rows.len(),
        other => panic!("expected Query, got {other:?}"),
    }
}

/// 自動コミット（別セッション）で件数を数える。`Err` は `wire_code`。
fn committed_rows(core: &EngineCore, tenant: &str, sql: &str) -> Result<usize, &'static str> {
    let mut s = SessionState::default();
    match core.execute_sql_in_session(&ctx(tenant), &mut s, sql) {
        Ok(outcome) => Ok(rows(outcome)),
        Err(e) => Err(e.wire_code()),
    }
}

/// 拡張クエリの結果の `wire_code`（成功は `Ok`）。
fn code(r: Result<SqlOutcome, SqlSurfaceError>) -> Result<(), &'static str> {
    r.map(|_| ()).map_err(|e| e.wire_code())
}

#[test]
fn create_table_then_extended_dml_commits_and_rolls_back() {
    for commit in [true, false] {
        let (core, _guard) = new_core("sql3551-create");
        let mut session = session_for("alice");
        let mut txn = core.new_session_transaction();
        simple_ok(&core, "alice", &mut session, &mut txn, "BEGIN");
        simple_ok(&core, "alice", &mut session, &mut txn, CREATE_T);
        for (id, body) in [("1", "a"), ("2", "b"), ("3", "c")] {
            ext_ok(
                &core,
                "alice",
                &mut session,
                &mut txn,
                &format!(
                    "INSERT INTO t (id, body) VALUES ($1, $2) USING OPERATION_ID 'op-ins-{id}'"
                ),
                &[text(id), text(body)],
            );
        }
        let n = rows(ext_ok(
            &core,
            "alice",
            &mut session,
            &mut txn,
            "SELECT id, body FROM t ORDER BY id",
            &[],
        ));
        assert_eq!(n, 3);
        ext_ok(
            &core,
            "alice",
            &mut session,
            &mut txn,
            "UPDATE t SET body = $1 WHERE id = $2",
            &[text("z"), text("1")],
        );
        ext_ok(
            &core,
            "alice",
            &mut session,
            &mut txn,
            "DELETE FROM t WHERE id = $1",
            &[text("2")],
        );
        assert_eq!(
            rows(ext_ok(
                &core,
                "alice",
                &mut session,
                &mut txn,
                "SELECT id FROM t",
                &[]
            )),
            2
        );
        if commit {
            simple_ok(&core, "alice", &mut session, &mut txn, "COMMIT");
            assert_eq!(committed_rows(&core, "alice", "SELECT id FROM t"), Ok(2));
        } else {
            simple_ok(&core, "alice", &mut session, &mut txn, "ROLLBACK");
            assert_eq!(
                committed_rows(&core, "alice", "SELECT id FROM t"),
                Err("42P01")
            );
        }
        assert_eq!(txn.status(), TransactionStatus::Idle);
    }
}

#[test]
fn truncate_after_ddl_through_extended_path() {
    let (core, _guard) = new_core("sql3551-truncate");
    let mut session = session_for("alice");
    let mut txn = core.new_session_transaction();
    simple_ok(&core, "alice", &mut session, &mut txn, "BEGIN");
    simple_ok(&core, "alice", &mut session, &mut txn, CREATE_T);
    ext_ok(
        &core,
        "alice",
        &mut session,
        &mut txn,
        "INSERT INTO t (id, body) VALUES (1, 'a') USING OPERATION_ID 'op-trunc-1'",
        &[],
    );
    ext_ok(&core, "alice", &mut session, &mut txn, "TRUNCATE t", &[]);
    assert_eq!(
        rows(ext_ok(
            &core,
            "alice",
            &mut session,
            &mut txn,
            "SELECT id FROM t",
            &[]
        )),
        0
    );
    simple_ok(&core, "alice", &mut session, &mut txn, "COMMIT");
}

#[test]
fn add_column_then_extended_insert_and_select_see_the_new_column() {
    let (core, _guard) = new_core("sql3551-add-column");
    let mut session = session_for("alice");
    let mut txn = core.new_session_transaction();
    simple_ok(&core, "alice", &mut session, &mut txn, "BEGIN");
    simple_ok(&core, "alice", &mut session, &mut txn, CREATE_T);
    simple_ok(&core, "alice", &mut session, &mut txn, "COMMIT");
    simple_ok(&core, "alice", &mut session, &mut txn, "BEGIN");
    simple_ok(
        &core,
        "alice",
        &mut session,
        &mut txn,
        "ALTER TABLE t ADD COLUMN c TEXT",
    );
    ext_ok(
        &core,
        "alice",
        &mut session,
        &mut txn,
        "INSERT INTO t (id, body, c) VALUES ($1, $2, $3) USING OPERATION_ID 'op-col-1'",
        &[text("1"), text("a"), text("x")],
    );
    assert_eq!(
        rows(ext_ok(
            &core,
            "alice",
            &mut session,
            &mut txn,
            "SELECT id, body, c FROM t ORDER BY id",
            &[]
        )),
        1
    );
    simple_ok(&core, "alice", &mut session, &mut txn, "COMMIT");
    assert_eq!(committed_rows(&core, "alice", "SELECT id, c FROM t"), Ok(1));
}

/// DDL の前に Parse した文は、DDL の後の Bind で再 Parse して照合する（古いスキーマで実行しない）。
#[test]
// intentional: docs/design/explicit-transaction.md
fn statement_parsed_before_ddl_is_replanned_or_rejected_at_bind() {
    let (core, _guard) = new_core("sql3551-replan");
    let mut session = session_for("alice");
    let mut txn = core.new_session_transaction();
    simple_ok(&core, "alice", &mut session, &mut txn, CREATE_T);
    simple_ok(&core, "alice", &mut session, &mut txn, "BEGIN");
    let insert = parse(
        &core,
        &session,
        &txn,
        "INSERT INTO t (id, body) VALUES ($1, $2) USING OPERATION_ID 'op-replan-1'",
    )
    .expect("parse insert");
    let star = parse(&core, &session, &txn, "SELECT * FROM t").expect("parse star");
    let id_only = parse(&core, &session, &txn, "SELECT id FROM t").expect("parse id");
    simple_ok(
        &core,
        "alice",
        &mut session,
        &mut txn,
        "ALTER TABLE t ADD COLUMN c TEXT",
    );
    // (a) 列リスト付きの INSERT は、同じ文のまま新しいスキーマで通る。
    let portal = bind(&core, &session, &txn, &insert, &[text("1"), text("a")]).expect("bind");
    execute(&core, "alice", &mut session, &mut txn, &portal).expect("insert after ddl");
    // (c) 関係の無い列の追加では、結果列が変わらない文は通る。
    let portal = bind(&core, &session, &txn, &id_only, &[]).expect("bind id");
    assert_eq!(
        rows(execute(&core, "alice", &mut session, &mut txn, &portal).expect("select id")),
        1
    );
    // (b) `SELECT *` は結果列が変わるため 0A000（公告済みの結果列と食い違う）。
    let err = bind(&core, &session, &txn, &star, &[]).expect_err("result type changed");
    assert_eq!(err.wire_code(), "0A000");
    simple_ok(&core, "alice", &mut session, &mut txn, "ROLLBACK");
}

#[test]
fn statement_referencing_a_dropped_column_fails_at_bind_with_42703() {
    let (core, _guard) = new_core("sql3551-drop-column");
    let mut session = session_for("alice");
    let mut txn = core.new_session_transaction();
    simple_ok(&core, "alice", &mut session, &mut txn, CREATE_T);
    simple_ok(&core, "alice", &mut session, &mut txn, "BEGIN");
    let sel = parse(&core, &session, &txn, "SELECT body FROM t").expect("parse");
    simple_ok(
        &core,
        "alice",
        &mut session,
        &mut txn,
        "ALTER TABLE t DROP COLUMN body",
    );
    let err = bind(&core, &session, &txn, &sel, &[]).expect_err("dropped column");
    assert_eq!(err.wire_code(), "42703");
    simple_ok(&core, "alice", &mut session, &mut txn, "ROLLBACK");
}

/// Bind の後に同じ Tx で DDL が入った portal は、古いスキーマで実行せず 0A000 で Tx を失敗にする。
#[test]
// intentional: docs/design/explicit-transaction.md
// 意図的な差の記録は同ファイルの「#3822 の実装記録」。
fn portal_bound_before_ddl_is_rejected_at_execute() {
    let (core, _guard) = new_core("sql3551-stale-portal");
    let mut session = session_for("alice");
    let mut txn = core.new_session_transaction();
    simple_ok(&core, "alice", &mut session, &mut txn, CREATE_T);
    simple_ok(&core, "alice", &mut session, &mut txn, "BEGIN");
    simple_ok(
        &core,
        "alice",
        &mut session,
        &mut txn,
        "CREATE INDEX t_body ON t (body)",
    );
    let prepared = parse(&core, &session, &txn, "SELECT id FROM t").expect("parse");
    let portal = bind(&core, &session, &txn, &prepared, &[]).expect("bind");
    simple_ok(
        &core,
        "alice",
        &mut session,
        &mut txn,
        "ALTER TABLE t ADD COLUMN c TEXT",
    );
    let err = execute(&core, "alice", &mut session, &mut txn, &portal).expect_err("stale portal");
    assert_eq!(err.wire_code(), "0A000");
    assert_eq!(txn.status(), TransactionStatus::Failed);
    simple_ok(&core, "alice", &mut session, &mut txn, "ROLLBACK");
    // Bind からやり直せば通る。
    simple_ok(&core, "alice", &mut session, &mut txn, "BEGIN");
    let portal = bind(&core, &session, &txn, &prepared, &[]).expect("rebind");
    execute(&core, "alice", &mut session, &mut txn, &portal).expect("execute");
    simple_ok(&core, "alice", &mut session, &mut txn, "ROLLBACK");
}

#[test]
// intentional: docs/design/explicit-transaction.md
// 意図的な差の記録は同ファイルの「#3822 の実装記録」。
// (c) の `ROLLBACK TO` 前に Bind した portal の `0A000` が対象。(a) `42P01`・(b) `42703` は PG17 と同じ SQLSTATE。
fn rollback_and_rollback_to_invalidate_statements_parsed_in_the_ddl_window() {
    let (core, _guard) = new_core("sql3551-rollback");
    let mut session = session_for("alice");
    let mut txn = core.new_session_transaction();
    simple_ok(&core, "alice", &mut session, &mut txn, CREATE_T);
    // (a) Tx 内で作った表への Parse → ROLLBACK → 次の Tx の Bind は 42P01。
    simple_ok(&core, "alice", &mut session, &mut txn, "BEGIN");
    simple_ok(
        &core,
        "alice",
        &mut session,
        &mut txn,
        "CREATE TABLE u (id BIGINT PRIMARY KEY)",
    );
    let on_u = parse(&core, &session, &txn, "SELECT id FROM u").expect("parse in window");
    simple_ok(&core, "alice", &mut session, &mut txn, "ROLLBACK");
    simple_ok(&core, "alice", &mut session, &mut txn, "BEGIN");
    let err = bind(&core, &session, &txn, &on_u, &[]).expect_err("table is gone");
    assert_eq!(err.wire_code(), "42P01");
    simple_ok(&core, "alice", &mut session, &mut txn, "ROLLBACK");
    // (b) SAVEPOINT の後の ADD COLUMN を使う INSERT を Parse → ROLLBACK TO → Bind は 42703。
    simple_ok(&core, "alice", &mut session, &mut txn, "BEGIN");
    simple_ok(&core, "alice", &mut session, &mut txn, "SAVEPOINT sp");
    simple_ok(
        &core,
        "alice",
        &mut session,
        &mut txn,
        "ALTER TABLE t ADD COLUMN c TEXT",
    );
    let uses_c = parse(
        &core,
        &session,
        &txn,
        "INSERT INTO t (id, c) VALUES ($1, $2) USING OPERATION_ID 'op-rb-1'",
    )
    .expect("parse in window");
    let portal = bind(&core, &session, &txn, &uses_c, &[text("1"), text("x")]).expect("bind");
    simple_ok(&core, "alice", &mut session, &mut txn, "ROLLBACK TO sp");
    // (c) ROLLBACK TO の前に Bind した portal は Execute で 0A000。
    let err = execute(&core, "alice", &mut session, &mut txn, &portal).expect_err("stale portal");
    assert_eq!(err.wire_code(), "0A000");
    simple_ok(&core, "alice", &mut session, &mut txn, "ROLLBACK");
    simple_ok(&core, "alice", &mut session, &mut txn, "BEGIN");
    simple_ok(&core, "alice", &mut session, &mut txn, "SAVEPOINT sp");
    simple_ok(
        &core,
        "alice",
        &mut session,
        &mut txn,
        "ALTER TABLE t ADD COLUMN c TEXT",
    );
    let uses_c = parse(&core, &session, &txn, "SELECT c FROM t").expect("parse in window");
    simple_ok(&core, "alice", &mut session, &mut txn, "ROLLBACK TO sp");
    let err = bind(&core, &session, &txn, &uses_c, &[]).expect_err("column was rolled back");
    assert_eq!(err.wire_code(), "42703");
    simple_ok(&core, "alice", &mut session, &mut txn, "ROLLBACK");
    // (d) DDL の窓で Parse した SELECT は COMMIT の後の Bind で再 Parse され、通る（列は同じ）。
    simple_ok(&core, "alice", &mut session, &mut txn, "BEGIN");
    simple_ok(
        &core,
        "alice",
        &mut session,
        &mut txn,
        "CREATE INDEX t_body ON t (body)",
    );
    let sel = parse(&core, &session, &txn, "SELECT id, body FROM t").expect("parse in window");
    simple_ok(&core, "alice", &mut session, &mut txn, "COMMIT");
    let portal = bind(&core, &session, &txn, &sel, &[]).expect("bind after commit");
    execute(&core, "alice", &mut session, &mut txn, &portal).expect("execute after commit");
}

/// 簡易クエリと拡張クエリで、DDL 済みの Tx の各文の受理・拒否（`wire_code`）が期待値のとおりになる（2 列の期待値。
/// 現状は全ての文で両列が同じ。`UPDATE ... FROM` は Issue #3718 で簡易クエリを、Issue #3827 で拡張クエリも受理し、`MERGE` は Issue #3829 で拡張クエリも受理した）。
#[test]
fn extended_and_simple_paths_agree_after_ddl() {
    // (文, 簡易の期待, 拡張の期待)。`Ok(())` は受理、`Err(code)` は拒否の SQLSTATE。
    type Expect<'a> = Result<(), &'a str>;
    let same = |sql: &'static str, e: Expect<'static>| (sql, e, e);
    let statements: [(&str, Expect, Expect); 15] = [
        same(
            "INSERT INTO t (id, body) VALUES (5, 'e') USING OPERATION_ID 'op-diff-5'",
            Ok(()),
        ),
        same("SELECT id, body FROM t ORDER BY id", Ok(())),
        same("SELECT count(*) FROM t", Ok(())),
        same("UPDATE t SET body = 'u' WHERE id = 1", Ok(())),
        same("DELETE FROM t WHERE id = 1", Ok(())),
        same("TRUNCATE t", Ok(())),
        same("SHOW TimeZone", Ok(())),
        same("CREATE INDEX t_body_i ON t (body)", Ok(())),
        // `EXPLAIN` は #3550 で結線した形だけ受理する（簡易クエリと同じ）。
        same("EXPLAIN SELECT id FROM t", Ok(())),
        // `EXPLAIN (VERBOSE)` も Issue #3775 で受理する（`output:` の列導出が共有 write txn を読む）。
        same("EXPLAIN (VERBOSE) SELECT id FROM t", Ok(())),
        // `UPDATE ... FROM`（Issue #3827）・`DELETE ... USING`（Issue #3828）は拡張クエリも受理する（簡易クエリと同じ）。
        same(
            "UPDATE t SET body = 'x' FROM t AS o WHERE t.id = o.id",
            Ok(()),
        ),
        same(
            "DELETE FROM t USING t AS o WHERE t.id = o.id AND o.id = 0",
            Ok(()),
        ),
        // `MERGE`（実表どうし）は Issue #3829 で拡張クエリも受理する（簡易クエリと同じ）。対象・元は同じ表で足りる。
        same(
            "MERGE INTO t USING t AS o ON t.id = o.id WHEN MATCHED THEN UPDATE SET body = 'm'",
            Ok(()),
        ),
        same("SELECT id FROM no_such_table", Err("42P01")),
        same("SELECT no_such_column FROM t", Err("42703")),
    ];
    for (sql, expected_simple, expected_ext) in statements {
        let (core, _guard) = new_core("sql3551-diff");
        let mut s1 = session_for("alice");
        let mut t1 = core.new_session_transaction();
        simple_ok(&core, "alice", &mut s1, &mut t1, CREATE_T);
        simple_ok(
            &core,
            "alice",
            &mut s1,
            &mut t1,
            "INSERT INTO t (id, body) VALUES (1, 'a') USING OPERATION_ID 'op-seed-1'",
        );
        let mut views = Vec::new();
        for use_ext in [false, true] {
            let mut s = session_for("alice");
            let mut t = core.new_session_transaction();
            simple_ok(&core, "alice", &mut s, &mut t, "BEGIN");
            simple_ok(
                &core,
                "alice",
                &mut s,
                &mut t,
                "ALTER TABLE t ADD COLUMN extra TEXT",
            );
            let r = if use_ext {
                ext(&core, "alice", &mut s, &mut t, sql, &[])
            } else {
                simple(&core, "alice", &mut s, &mut t, sql)
            };
            views.push(code(r));
            let _ = simple(&core, "alice", &mut s, &mut t, "ROLLBACK");
        }
        assert_eq!(views[0], expected_simple, "simple: {sql}");
        assert_eq!(views[1], expected_ext, "extended: {sql}");
    }
}

/// 3 テナント: DDL 済みの Tx の拡張クエリでも他テナントの行・件数・存在が見えず、更新も及ばない。
#[test]
// intentional: docs/design/explicit-transaction.md
fn extended_path_keeps_the_tenant_boundary_after_ddl() {
    let (core, _guard) = new_core("sql3551-tenants");
    let mut owner = session_for("alice");
    core.execute_sql_in_session(&ctx("alice"), &mut owner, CREATE_T)
        .expect("create");
    for (tenant, id) in [("alice", 1), ("bob", 2), ("carol", 3)] {
        let mut s = session_for(tenant);
        core.execute_sql_in_session(
            &ctx(tenant),
            &mut s,
            &format!(
                "INSERT INTO t (id, body) VALUES ({id}, '{tenant}') USING OPERATION_ID 'op-{tenant}'"
            ),
        )
        .unwrap_or_else(|e| panic!("seed {tenant}: {e:?}"));
        assert_eq!(committed_rows(&core, tenant, "SELECT id FROM t"), Ok(1));
    }
    let mut session = session_for("alice");
    let mut txn = core.new_session_transaction();
    simple_ok(&core, "alice", &mut session, &mut txn, "BEGIN");
    simple_ok(
        &core,
        "alice",
        &mut session,
        &mut txn,
        "ALTER TABLE t ADD COLUMN c TEXT",
    );
    // 結果にも件数にも alice の行だけが現れる（簡易クエリと同じ出力）。
    for sql in ["SELECT * FROM t", "SELECT count(*) FROM t"] {
        let via_ext = ext_ok(&core, "alice", &mut session, &mut txn, sql, &[]);
        let via_simple = simple_ok(&core, "alice", &mut session, &mut txn, sql);
        assert_eq!(format!("{via_ext:?}"), format!("{via_simple:?}"), "{sql}");
        if sql.contains('*') && !sql.contains("count") {
            assert_eq!(rows(via_ext), 1, "{sql}");
        }
    }
    // WHERE なしの UPDATE・DELETE も alice の 1 行にしか及ばない。
    let upd = ext_ok(
        &core,
        "alice",
        &mut session,
        &mut txn,
        "UPDATE t SET body = 'z'",
        &[],
    );
    let del = ext_ok(&core, "alice", &mut session, &mut txn, "DELETE FROM t", &[]);
    assert!(format!("{upd:?}").contains('1'), "{upd:?}");
    assert!(format!("{del:?}").contains('1'), "{del:?}");
    simple_ok(&core, "alice", &mut session, &mut txn, "COMMIT");
    assert_eq!(committed_rows(&core, "alice", "SELECT id FROM t"), Ok(0));
    // bob・carol の行は変わらない。
    assert_eq!(committed_rows(&core, "bob", "SELECT id FROM t"), Ok(1));
    assert_eq!(committed_rows(&core, "carol", "SELECT id FROM t"), Ok(1));
    // bob が Parse した文を alice のセッションで Bind すると、解決テナントの照合で必ず拒否される。
    let mut bob = session_for("bob");
    let mut bob_txn = core.new_session_transaction();
    simple_ok(&core, "bob", &mut bob, &mut bob_txn, "BEGIN");
    let bobs = parse(&core, &bob, &bob_txn, "SELECT id FROM t").expect("bob parse");
    simple_ok(&core, "alice", &mut session, &mut txn, "BEGIN");
    simple_ok(
        &core,
        "alice",
        &mut session,
        &mut txn,
        "ALTER TABLE t ADD COLUMN d TEXT",
    );
    let err = bind(&core, &session, &txn, &bobs, &[]).expect_err("another tenant's statement");
    assert_eq!(err.wire_code(), "0A000");
    simple_ok(&core, "alice", &mut session, &mut txn, "ROLLBACK");
    // Tx 内で alice が作った表は、COMMIT 前の bob には存在しない。
    let mut a2 = session_for("alice");
    let mut t2 = core.new_session_transaction();
    simple_ok(&core, "alice", &mut a2, &mut t2, "BEGIN");
    simple_ok(
        &core,
        "alice",
        &mut a2,
        &mut t2,
        "CREATE TABLE secret (id BIGINT PRIMARY KEY)",
    );
    let b2 = session_for("bob");
    let t3 = core.new_session_transaction();
    let err = parse(&core, &b2, &t3, "SELECT id FROM secret").expect_err("not visible");
    assert_eq!(err.wire_code(), "42P01");
    simple_ok(&core, "alice", &mut a2, &mut t2, "ROLLBACK");
}

/// 運用者権限つきの束縛ロールは ACL を引かない所有者相当なので、DDL 済みの Tx の拡張クエリを受理する
/// （Issue #3744。結果は簡易クエリと同じ。網羅は `sql3744_owner_equivalent_extended_after_ddl`）。
#[test]
fn owner_equivalent_bound_role_extended_statement_after_ddl_is_accepted() {
    let (core, _guard) = new_core("sql3551-bound-role");
    let c = ctx("alice");
    let mut op = session_for("alice");
    core.execute_sql_in_session(&c, &mut op, "CREATE ROLE own")
        .expect("role");
    let mut s = SessionState::default();
    s.bind_role_ids(1, 1);
    assert!(s.bind_resolution_tenant("alice"));
    s.allow_ddl();
    let mut txn = core.new_session_transaction();
    simple_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    simple_ok(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "CREATE TABLE tb (n INTEGER, m INTEGER)",
    );
    let out = ext(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "INSERT INTO tb (n, m) VALUES (1, 1) USING OPERATION_ID 'op-bound-1'",
        &[],
    )
    .expect("owner-equivalent extended statement after DDL");
    assert!(matches!(out, SqlOutcome::Insert(_)), "{out:?}");
}

/// ACL の照会が要る主体（束縛済みで運用者権限・初期ロールの全権限を持たない）は、DDL 済みの Tx の拡張クエリを
/// 固定文言の 0A000 で拒否する（fail-closed。ACL の判定が確定済みカタログを引くため。意図的な拒否。Issue #3818）。
/// 所有者が DDL を積み、主体が同じ `SessionTransaction` で流す形はテスト上の形で、実接続では起きない（接続ごとに Tx が別）。
/// 実接続で ACL の対象が DDL 済みの Tx に到達する形は `sql3818_acl_subject_ddl_reachability` が固定する。
#[test]
// intentional: docs/design/explicit-transaction.md
// 根拠の節: 「#3818 の実装記録」
fn acl_subject_extended_statement_after_ddl_is_rejected() {
    let (core, _guard) = new_core("sql3551-acl-subject");
    let c = ctx("alice");
    let mut op = session_for("alice");
    for q in ["CREATE ROLE own", "CREATE ROLE sub"] {
        core.execute_sql_in_session(&c, &mut op, q).expect("role");
    }
    let mut owner = SessionState::default();
    owner.bind_role_ids(1, 1);
    assert!(owner.bind_resolution_tenant("alice"));
    owner.allow_ddl();
    for q in ["CREATE TABLE tc (n INTEGER)", "GRANT SELECT ON tc TO sub"] {
        core.execute_sql_in_session(&c, &mut owner, q)
            .expect("committed table and grant");
    }
    let mut subject = SessionState::default();
    subject.bind_role_ids(2, 2);
    assert!(subject.bind_resolution_tenant("alice"));
    let mut txn = core.new_session_transaction();
    simple_ok(&core, "alice", &mut owner, &mut txn, "BEGIN");
    simple_ok(
        &core,
        "alice",
        &mut owner,
        &mut txn,
        "CREATE TABLE tb (n INTEGER)",
    );
    let err = ext(
        &core,
        "alice",
        &mut subject,
        &mut txn,
        "SELECT n FROM tc",
        &[],
    )
    .expect_err("ACL subject extended statement after DDL");
    assert_eq!(err.wire_code(), "0A000");
    assert_eq!(
        err.to_string(),
        "not supported inside an explicit transaction: this statement is not supported after DDL inside a transaction block yet"
    );
}

/// 分割実行の `25001` は、DDL 後の判定より先に返す（拡張クエリの Execute でも）。
#[test]
fn partitioned_dml_through_extended_path_after_ddl_is_25001() {
    let (core, _guard) = new_core("sql3551-partitioned");
    let mut session = session_for("alice");
    let mut txn = core.new_session_transaction();
    simple_ok(&core, "alice", &mut session, &mut txn, CREATE_T);
    simple_ok(&core, "alice", &mut session, &mut txn, "BEGIN");
    simple_ok(
        &core,
        "alice",
        &mut session,
        &mut txn,
        "CREATE INDEX t_body ON t (body)",
    );
    let r = ext(
        &core,
        "alice",
        &mut session,
        &mut txn,
        "DELETE FROM t WHERE id > 0 USING OPERATION_ID 'p-d' PARTITIONED",
        &[],
    );
    assert_eq!(code(r), Err("25001"));
}

/// 取り消した・削除した列を指す INSERT は、Parse 時点の検証をすり抜けても Execute で必ず失敗し、行を書かない。
#[test]
fn insert_naming_a_rolled_back_or_dropped_column_fails_and_writes_nothing() {
    for rollback_to in [true, false] {
        let (core, _guard) = new_core("sql3551-missing-column");
        let mut session = session_for("alice");
        let mut txn = core.new_session_transaction();
        simple_ok(&core, "alice", &mut session, &mut txn, CREATE_T);
        simple_ok(
            &core,
            "alice",
            &mut session,
            &mut txn,
            "ALTER TABLE t ADD COLUMN k TEXT",
        );
        simple_ok(&core, "alice", &mut session, &mut txn, "BEGIN");
        if rollback_to {
            simple_ok(&core, "alice", &mut session, &mut txn, "SAVEPOINT sp");
            simple_ok(
                &core,
                "alice",
                &mut session,
                &mut txn,
                "ALTER TABLE t ADD COLUMN c TEXT",
            );
        }
        let column = if rollback_to { "c" } else { "k" };
        let insert = parse(
            &core,
            &session,
            &txn,
            &format!("INSERT INTO t (id, {column}) VALUES ($1, $2) USING OPERATION_ID 'op-miss'"),
        )
        .expect("parse");
        if rollback_to {
            simple_ok(&core, "alice", &mut session, &mut txn, "ROLLBACK TO sp");
        } else {
            simple_ok(
                &core,
                "alice",
                &mut session,
                &mut txn,
                "ALTER TABLE t DROP COLUMN k",
            );
        }
        let result = bind(&core, &session, &txn, &insert, &[text("1"), text("x")])
            .and_then(|portal| execute(&core, "alice", &mut session, &mut txn, &portal));
        let err = result.expect_err("the column no longer exists");
        // 列が消えると `$n` の推論型が列から外れるため、再 Parse の照合が PG17 と同じ `42703` で拒否する
        // （Issue #3824。固定文言で列名・表名は含まない。行は書かない）。
        assert_eq!(err.wire_code(), "42703", "rollback_to={rollback_to}");
        assert_eq!(
            err.to_string(),
            "column referenced by the prepared statement no longer exists; re-prepare the statement",
            "rollback_to={rollback_to}"
        );
        let _ = simple(&core, "alice", &mut session, &mut txn, "ROLLBACK");
        assert_eq!(committed_rows(&core, "alice", "SELECT id FROM t"), Ok(0));
    }
}
/// DDL の前に Parse した INSERT は、同じ Tx で作った一意索引を使って実行される（違反は 23505）。
#[test]
fn statement_parsed_before_unique_index_is_checked_against_the_new_index() {
    let (core, _guard) = new_core("sql3551-unique");
    let mut session = session_for("alice");
    let mut txn = core.new_session_transaction();
    simple_ok(&core, "alice", &mut session, &mut txn, CREATE_T);
    simple_ok(&core, "alice", &mut session, &mut txn, "BEGIN");
    let insert = parse(
        &core,
        &session,
        &txn,
        "INSERT INTO t (id, body) VALUES ($1, $2) USING OPERATION_ID 'op-uniq'",
    )
    .expect("parse");
    simple_ok(
        &core,
        "alice",
        &mut session,
        &mut txn,
        "CREATE UNIQUE INDEX t_body_u ON t (body)",
    );
    let first = bind(&core, &session, &txn, &insert, &[text("1"), text("same")]).expect("bind");
    execute(&core, "alice", &mut session, &mut txn, &first).expect("first row");
    // 同じ operation_id は Tx 内で再利用できないため、2 行目は別の文として Parse し直す。
    let second = parse(
        &core,
        &session,
        &txn,
        "INSERT INTO t (id, body) VALUES ($1, $2) USING OPERATION_ID 'op-uniq-2'",
    )
    .expect("parse");
    let portal = bind(&core, &session, &txn, &second, &[text("2"), text("same")]).expect("bind");
    let err = execute(&core, "alice", &mut session, &mut txn, &portal).expect_err("duplicate");
    assert_eq!(err.wire_code(), "23505");
    simple_ok(&core, "alice", &mut session, &mut txn, "ROLLBACK");
    assert_eq!(committed_rows(&core, "alice", "SELECT id FROM t"), Ok(0));
}

/// `ALTER COLUMN TYPE` で `$n` の推論型が変わる文は、Parse 時の型で再解析して受理する（PG17 の再計画と同じ。Issue #3823）。
/// Tx の中で行が見え、ROLLBACK で残らない。
#[test]
fn statement_whose_parameter_type_changed_by_alter_column_type_is_replanned_with_the_parse_time_types(
) {
    let (core, _guard) = new_core("sql3551-alter-type");
    let mut session = session_for("alice");
    let mut txn = core.new_session_transaction();
    simple_ok(&core, "alice", &mut session, &mut txn, CREATE_T);
    simple_ok(
        &core,
        "alice",
        &mut session,
        &mut txn,
        "ALTER TABLE t ADD COLUMN n INTEGER",
    );
    simple_ok(&core, "alice", &mut session, &mut txn, "BEGIN");
    let insert = parse(
        &core,
        &session,
        &txn,
        "INSERT INTO t (id, n) VALUES ($1, $2) USING OPERATION_ID 'op-alt'",
    )
    .expect("parse");
    simple_ok(
        &core,
        "alice",
        &mut session,
        &mut txn,
        "ALTER TABLE t ALTER COLUMN n TYPE BIGINT",
    );
    let bound = bind(&core, &session, &txn, &insert, &[text("1"), text("2")])
        .expect("replanned with the parse-time types");
    execute(&core, "alice", &mut session, &mut txn, &bound).expect("execute");
    assert_eq!(
        rows(simple_ok(
            &core,
            "alice",
            &mut session,
            &mut txn,
            "SELECT id FROM t"
        )),
        1,
        "the row is visible inside the transaction"
    );
    simple_ok(&core, "alice", &mut session, &mut txn, "ROLLBACK");
    assert_eq!(committed_rows(&core, "alice", "SELECT id FROM t"), Ok(0));
}

/// #3548（`INSERT ... SELECT` を write txn で束縛する）と #3551（拡張クエリの Parse・Bind・Describe・Execute）の統合:
/// 同じ Tx で追加した列を挿入先に含む `INSERT ... SELECT` を拡張クエリで送ると、Describe の束縛も
/// 挿入先スキーマを write txn から読み、確定済みカタログの古い表で `42703` にしない。
#[test]
fn extended_insert_select_binds_target_schema_from_the_write_txn() {
    let (core, _guard) = new_core("sql3551-insert-select-target");
    let mut session = session_for("alice");
    let mut txn = core.new_session_transaction();
    simple_ok(&core, "alice", &mut session, &mut txn, "BEGIN");
    simple_ok(&core, "alice", &mut session, &mut txn, CREATE_T);
    simple_ok(
        &core,
        "alice",
        &mut session,
        &mut txn,
        "CREATE TABLE u (id BIGINT PRIMARY KEY, body TEXT)",
    );
    simple_ok(&core, "alice", &mut session, &mut txn, "COMMIT");
    simple_ok(&core, "alice", &mut session, &mut txn, "BEGIN");
    simple_ok(
        &core,
        "alice",
        &mut session,
        &mut txn,
        "ALTER TABLE t ADD COLUMN c TEXT",
    );
    simple_ok(
        &core,
        "alice",
        &mut session,
        &mut txn,
        "INSERT INTO u (id, body) VALUES (1, 'a') USING OPERATION_ID 'op-is-seed'",
    );
    ext_ok(
        &core,
        "alice",
        &mut session,
        &mut txn,
        "INSERT INTO t (id, body, c) SELECT id, body, body FROM u USING OPERATION_ID 'op-is-1'",
        &[],
    );
    assert_eq!(
        rows(ext_ok(
            &core,
            "alice",
            &mut session,
            &mut txn,
            "SELECT id, c FROM t",
            &[]
        )),
        1
    );
    simple_ok(&core, "alice", &mut session, &mut txn, "ROLLBACK");
    assert_eq!(committed_rows(&core, "alice", "SELECT id FROM u"), Ok(0));
}

/// #3549（DROP の後の参照）と #3551 の統合: 同じ Tx で DROP した表を、拡張クエリの `INSERT ... SELECT`・`SELECT` が
/// 確定済みカタログの表として読まない（`42P01`）。失敗した Tx は `Failed` になり、何も書かれない。
#[test]
fn extended_statements_reading_a_dropped_table_fail_with_42p01() {
    for sql in [
        "INSERT INTO t (id, body) SELECT id, body FROM u USING OPERATION_ID 'op-drop-1'",
        "SELECT id FROM u",
    ] {
        let (core, _guard) = new_core("sql3551-after-drop");
        let mut session = session_for("alice");
        let mut txn = core.new_session_transaction();
        simple_ok(&core, "alice", &mut session, &mut txn, "BEGIN");
        simple_ok(&core, "alice", &mut session, &mut txn, CREATE_T);
        simple_ok(
            &core,
            "alice",
            &mut session,
            &mut txn,
            "CREATE TABLE u (id BIGINT PRIMARY KEY, body TEXT)",
        );
        simple_ok(&core, "alice", &mut session, &mut txn, "COMMIT");
        simple_ok(&core, "alice", &mut session, &mut txn, "BEGIN");
        simple_ok(&core, "alice", &mut session, &mut txn, "DROP TABLE u");
        assert_eq!(
            code(ext(&core, "alice", &mut session, &mut txn, sql, &[])),
            Err("42P01"),
            "{sql}"
        );
        simple_ok(&core, "alice", &mut session, &mut txn, "ROLLBACK");
        assert_eq!(committed_rows(&core, "alice", "SELECT id FROM t"), Ok(0));
        assert_eq!(committed_rows(&core, "alice", "SELECT id FROM u"), Ok(0));
    }
}

/// 一時表の経路の準備済み文は版を刻まないため、DDL 済みの Tx の Execute は再 Bind しても拒否される。
/// 一時表の文が永続表も参照しうるので受理せず拒否したまま（fail-closed）。文言は実態（再 Bind では直らない）に合わせる。
/// 意図的な拒否（Issue #3817。wire から到達する）。代替は簡易クエリで、同じ文が DDL 済みの Tx でも通ることを末尾で固定する。
#[test]
// intentional: docs/design/explicit-transaction.md
// 根拠の節: 「#3817 の実装記録」の (1)
fn temp_table_route_statement_after_ddl_is_rejected_with_an_accurate_message() {
    let (core, _guard) = new_core("sql3551-temp-route");
    let mut session = session_for("alice");
    core.execute_sql_in_session(
        &ctx("alice"),
        &mut session,
        "CREATE TEMP TABLE tt (k BIGINT)",
    )
    .expect("temp table");
    let mut txn = core.new_session_transaction();
    simple_ok(&core, "alice", &mut session, &mut txn, "BEGIN");
    simple_ok(&core, "alice", &mut session, &mut txn, CREATE_T);
    let prepared = parse(&core, &session, &txn, "SELECT k FROM tt").expect("parse");
    let portal = bind(&core, &session, &txn, &prepared, &[]).expect("bind");
    let err = execute(&core, "alice", &mut session, &mut txn, &portal).expect_err("rejected");
    assert_eq!(err.wire_code(), "0A000");
    let message = err.to_string();
    assert!(message.contains("temporary tables"), "{message}");
    assert!(!message.contains("bind it again"), "{message}");
    assert_eq!(txn.status(), TransactionStatus::Failed);
    simple_ok(&core, "alice", &mut session, &mut txn, "ROLLBACK");
    // 代替: 簡易クエリなら同じ文が DDL 済みの Tx でも通る。
    let mut txn = core.new_session_transaction();
    simple_ok(&core, "alice", &mut session, &mut txn, "BEGIN");
    simple_ok(&core, "alice", &mut session, &mut txn, CREATE_T);
    assert_eq!(
        rows(simple_ok(
            &core,
            "alice",
            &mut session,
            &mut txn,
            "SELECT k FROM tt"
        )),
        0
    );
    simple_ok(&core, "alice", &mut session, &mut txn, "ROLLBACK");
}

/// 解決テナントを束縛しないセッションで Parse した文は、Parse の後に同じ Tx で DDL が入って版が変わると、
/// Bind・Describe(S) の `refresh_prepared_in_txn` で固定文言の `0A000` になる（Issue #3817。SQL-80 のポインタ）。
/// 再 Parse の入力（`path_stamp`）が無く、公告済みの列・`$n` と照合できないため（fail-closed の過剰拒否）。
/// wire-server は認証後に必ず解決テナントを束縛する（`handshake.rs`）ので、この形は wire からは到達しない。
/// 文言は表名・テナント名・存在の有無を含まない（完全一致で固定する）。
#[test]
// intentional: docs/design/explicit-transaction.md
// 根拠の節: 「#3817 の実装記録」の (3)
fn unbound_resolution_tenant_statement_parsed_before_ddl_is_rejected_with_a_fixed_message() {
    const WANT: &str = "feature not supported: cached plan must not change result type or parameter types; re-prepare the statement";
    let (core, _guard) = new_core("sql3817-unbound-parse");
    let mut bound = session_for("alice");
    core.execute_sql_in_session(&ctx("alice"), &mut bound, CREATE_T)
        .expect("create t");
    let mut session = unbound_session();
    let mut txn = core.new_session_transaction();
    simple_ok(&core, "alice", &mut session, &mut txn, "BEGIN");
    // 確定済みの表・同じ Tx で作る表・存在しない名前の 3 文。拒否の文言は名前にも存在にも依らない。
    let on_committed = parse(&core, &session, &txn, "SELECT id FROM t").expect("parse");
    simple_ok(
        &core,
        "alice",
        &mut session,
        &mut txn,
        "CREATE TABLE made_here (n BIGINT)",
    );
    let on_tx_local =
        parse(&core, &session, &txn, "SELECT n FROM made_here").expect("parse tx-local");
    // DDL の後の Parse は版が一致するので、拒否は「版が変わった」ことだけに依る。
    let after_ddl = ext(
        &core,
        "alice",
        &mut session,
        &mut txn,
        "SELECT id FROM t",
        &[],
    );
    assert_eq!(rows(after_ddl.expect("parse after ddl is accepted")), 0);
    simple_ok(
        &core,
        "alice",
        &mut session,
        &mut txn,
        "CREATE INDEX t_body ON t (body)",
    );
    let mut seen = Vec::new();
    for prepared in [on_committed, on_tx_local] {
        let err = bind(&core, &session, &txn, &prepared, &[]).expect_err("rejected at bind");
        seen.push((err.wire_code(), err.to_string()));
    }
    assert_eq!(seen.len(), 2);
    for (code, message) in &seen {
        assert_eq!((*code, message.as_str()), ("0A000", WANT));
    }
    // 存在しない名前は Parse 自体が拒否する（簡易クエリと同じ。Parse の段では版の話にならない）。
    let missing = parse(&core, &session, &txn, "SELECT x FROM no_such_table");
    assert!(missing.is_err_and(|e| !e.to_string().contains("re-prepare")));
    simple_ok(&core, "alice", &mut session, &mut txn, "ROLLBACK");
    // 対照: 解決テナントを束縛したセッションは同じ順序（Parse → DDL → Bind）で受理され、行が返る。
    let mut other = core.new_session_transaction();
    let mut bound = session_for("alice");
    simple_ok(&core, "alice", &mut bound, &mut other, "BEGIN");
    let prepared = parse(&core, &bound, &other, "SELECT id FROM t").expect("parse");
    simple_ok(
        &core,
        "alice",
        &mut bound,
        &mut other,
        "CREATE INDEX t_body_bound ON t (body)",
    );
    let portal = bind(&core, &bound, &other, &prepared, &[]).expect("bound session is accepted");
    assert_eq!(
        rows(execute(&core, "alice", &mut bound, &mut other, &portal).expect("execute")),
        0
    );
    simple_ok(&core, "alice", &mut bound, &mut other, "ROLLBACK");
    assert_eq!(committed_rows(&core, "alice", "SELECT id FROM t"), Ok(0));
}

/// Issue #3695 レビュー指摘: 一時表を持つセッションの DDL 済みの Tx で、一時表を挿入先にした `INSERT ... SELECT` は
/// 一時側へ振り分けられず Parse で `0A000` に拒否され（永続カタログで束縛されない）、永続表向けの文は
/// 永続側の包みを外して Describe の列が永続表で決まる（`RETURNING` の列は永続表 `t` の `id`）。
/// 一時表の挿入先の `0A000` は DDL に依らず、autocommit・DDL を積んでいない Tx も同じ SQLSTATE・文言
/// （`docs/design/insert-select.md` の「3. 内側 SELECT の検証」）。
// intentional: docs/design/insert-select.md
#[test]
fn insert_select_describe_after_ddl_with_a_temp_catalog_never_binds_the_temp_target_persistently() {
    let (core, _guard) = new_core("sql3695-temp-describe");
    let mut session = session_for("alice");
    core.execute_sql_in_session(
        &ctx("alice"),
        &mut session,
        "CREATE TEMP TABLE tt (k BIGINT)",
    )
    .expect("temp table");
    let mut txn = core.new_session_transaction();
    simple_ok(&core, "alice", &mut session, &mut txn, "BEGIN");
    simple_ok(&core, "alice", &mut session, &mut txn, CREATE_T);
    let rejected = parse(
        &core,
        &session,
        &txn,
        "INSERT INTO tt (k) SELECT k FROM tt RETURNING k",
    )
    .expect_err("temp target is rejected");
    assert_eq!(rejected.wire_code(), "0A000");
    let want = "feature not supported: this statement is not supported on temporary tables";
    assert_eq!(rejected.to_string(), want);
    // 比較対象: autocommit と、DDL を積んでいない Tx の Parse・簡易クエリも同じ拒否。
    let temp_sql = "INSERT INTO tt (k) SELECT k FROM tt RETURNING k";
    let auto = core
        .execute_sql_in_session(&ctx("alice"), &mut session, temp_sql)
        .expect_err("autocommit rejects");
    assert_eq!(
        (auto.wire_code(), auto.to_string()),
        ("0A000", want.to_string())
    );
    let mut plain = core.new_session_transaction();
    simple_ok(&core, "alice", &mut session, &mut plain, "BEGIN");
    let plain_parse = parse(&core, &session, &plain, temp_sql).expect_err("plain tx parse");
    assert_eq!(
        (plain_parse.wire_code(), plain_parse.to_string()),
        ("0A000", want.to_string())
    );
    let plain_simple =
        simple(&core, "alice", &mut session, &mut plain, temp_sql).expect_err("plain tx");
    assert_eq!(
        (plain_simple.wire_code(), plain_simple.to_string()),
        ("0A000", want.to_string())
    );
    simple_ok(&core, "alice", &mut session, &mut plain, "ROLLBACK");
    let prepared = parse(
        &core,
        &session,
        &txn,
        "INSERT INTO t (id) SELECT id FROM t RETURNING id",
    )
    .expect("parse");
    let refreshed = core
        .refresh_prepared_in_txn(&session, &txn, &prepared)
        .expect("refresh");
    let parsed = core
        .bind_refreshed_in_txn(&session, &txn, &refreshed, &[])
        .expect("bind");
    let cols = core
        .describe_parsed_in_txn(&session, &txn, &parsed)
        .expect("describe")
        .expect("returning columns");
    assert_eq!(cols.len(), 1);
    assert!(format!("{:?}", cols[0]).contains("id"), "{cols:?}");
}

/// Parse 時に保存した基準列が、巻き戻された定義のまま通らない（fail-closed）。重ね見の区間で DDL を積んで `RETURNING *` つきの
/// `INSERT ... SELECT` を Parse し、DDL の前の SAVEPOINT へ `ROLLBACK TO` してから Describe(S)・Bind する（Issue #3695）。
/// - 列を足した `ADD COLUMN` の巻き戻し: 準備済み文の公告列（3 列）と現在の列（2 列）が違うため、PostgreSQL の
///   `cached plan must not change result type` と同じ固定文言の `0A000`。古い 3 列で行を返さない。簡易クエリは今の 2 列で通る。
/// - 同じ Tx で作った表への挿入の巻き戻し: 表が無いので、Describe(S)・Bind・簡易クエリとも `42P01`。
// intentional: docs/design/explicit-transaction.md
#[test]
fn parse_time_baseline_columns_do_not_outlive_a_rolled_back_definition() {
    const CACHED_PLAN: &str =
        "0A000: feature not supported: cached plan must not change result type or parameter types; re-prepare the statement";
    let cases: [(&str, &str, &str, bool); 2] = [
        (
            "ALTER TABLE t ADD COLUMN extra TEXT",
            "t",
            CACHED_PLAN,
            true,
        ),
        (
            "CREATE TABLE n (id BIGINT PRIMARY KEY, body TEXT, extra TEXT)",
            "n",
            "42P01: undefined table: n",
            false,
        ),
    ];
    for (k, (ddl, table, want_extended, simple_ok_expected)) in cases.into_iter().enumerate() {
        let (core, _guard) = new_core(&format!("sql3551-baseline-{k}"));
        let mut session = session_for("alice");
        for q in [
            CREATE_T,
            "CREATE TABLE u (id BIGINT PRIMARY KEY, body TEXT)",
            "INSERT INTO u (id, body) VALUES (1, 'a'), (2, 'b')",
        ] {
            core.execute_sql_in_session(&ctx("alice"), &mut session, q)
                .unwrap_or_else(|e| panic!("{q}: {e:?}"));
        }
        let sql = format!("INSERT INTO {table} (id, body) SELECT id, body FROM u RETURNING *");
        let mut txn = core.new_session_transaction();
        for q in ["BEGIN", "SAVEPOINT sp", ddl] {
            simple_ok(&core, "alice", &mut session, &mut txn, q);
        }
        let prepared = parse(&core, &session, &txn, &sql).expect("parse in the overlay section");
        simple_ok(&core, "alice", &mut session, &mut txn, "ROLLBACK TO sp");
        let described = core.describe_prepared_in_txn(&session, &txn, &prepared);
        assert_eq!(
            described
                .as_ref()
                .map(|_| ())
                .map_err(|e| format!("{}: {e}", e.wire_code())),
            Err(want_extended.to_string()),
            "describe(S): {ddl}"
        );
        let bound = bind(&core, &session, &txn, &prepared, &[]);
        assert_eq!(
            bound
                .as_ref()
                .map(|_| ())
                .map_err(|e| format!("{}: {e}", e.wire_code())),
            Err(want_extended.to_string()),
            "bind: {ddl}"
        );
        // 簡易クエリ（今の定義で実行する）。
        let simple_result = simple(&core, "alice", &mut session, &mut txn, &sql);
        if simple_ok_expected {
            let text = outcome_text(&simple_result);
            assert!(text.contains(ON_CONSTRAINT_ID_BODY), "{text}");
            assert!(!text.contains("extra"), "{text}");
        } else {
            assert_eq!(outcome_text(&simple_result), want_extended);
        }
        let _ = simple(&core, "alice", &mut session, &mut txn, "ROLLBACK");
    }
}

/// DROP の後に同名の表を作り直した Tx（`recreated`。Issue #3784）の拡張クエリは、簡易クエリと同じく新しい表を読む。
/// 種類の違う取り直し（表 → ビュー。`removed`）は両経路とも `0A000` で拒否する。
#[test]
// tracked: #3693
fn extended_statement_after_drop_and_recreate_of_the_same_name_follows_simple_query() {
    let (core, _guard) = new_core("sql3551-recreate");
    let mut session = session_for("alice");
    let mut txn = core.new_session_transaction();
    simple_ok(&core, "alice", &mut session, &mut txn, "BEGIN");
    simple_ok(&core, "alice", &mut session, &mut txn, CREATE_T);
    simple_ok(&core, "alice", &mut session, &mut txn, "COMMIT");
    simple_ok(&core, "alice", &mut session, &mut txn, "BEGIN");
    simple_ok(&core, "alice", &mut session, &mut txn, "DROP TABLE t");
    simple_ok(&core, "alice", &mut session, &mut txn, CREATE_T);
    let simple_code = code(simple(
        &core,
        "alice",
        &mut session,
        &mut txn,
        "SELECT id FROM t",
    ));
    assert_eq!(simple_code, Ok(()));
    assert_eq!(
        code(ext(
            &core,
            "alice",
            &mut session,
            &mut txn,
            "SELECT id FROM t",
            &[]
        )),
        Ok(())
    );
    simple_ok(&core, "alice", &mut session, &mut txn, "ROLLBACK");
    // 種類の違う取り直し（表 → ビュー）は閉じたまま。
    let mut txn2 = core.new_session_transaction();
    let mut session2 = session_for("alice");
    simple_ok(&core, "alice", &mut session2, &mut txn2, "BEGIN");
    simple_ok(
        &core,
        "alice",
        &mut session2,
        &mut txn2,
        "CREATE TABLE w (id BIGINT PRIMARY KEY)",
    );
    simple_ok(&core, "alice", &mut session2, &mut txn2, "DROP TABLE t");
    simple_ok(
        &core,
        "alice",
        &mut session2,
        &mut txn2,
        "CREATE VIEW t AS SELECT id FROM w",
    );
    assert_eq!(
        code(ext(
            &core,
            "alice",
            &mut session2,
            &mut txn2,
            "SELECT id FROM t",
            &[]
        )),
        Err("0A000")
    );
}

/// Describe（Bind の中の `describe_parsed_in_txn`）の `INSERT ... SELECT ... ON CONFLICT ON CONSTRAINT` は、
/// DDL 済みの Tx の重ね見の区間でも索引名の判定を write txn で行い、簡易クエリと同じ結果になる（Issue #3695）。
/// 主キー制約名は受理され実行まで通る。一意索引名・存在しない名前は簡易クエリと同じ `42704`。
#[test]
fn describe_of_insert_select_on_conflict_on_constraint_after_ddl_follows_simple_query() {
    let (core, _guard) = new_core("sql3551-on-constraint");
    let mut session = session_for("alice");
    // 同じ DDL を積んだ新しい Tx を開く（失敗した文の後は ROLLBACK して作り直す）。
    fn begin_world<'a>(core: &'a EngineCore, session: &mut SessionState) -> SessionTransaction<'a> {
        let mut txn = core.new_session_transaction();
        for sql in [
            "BEGIN",
            CREATE_T,
            "CREATE TABLE u (id BIGINT PRIMARY KEY, body TEXT)",
            "CREATE UNIQUE INDEX t_body_uq ON t (body)",
            "INSERT INTO u (id, body) VALUES (1, 'a'), (2, 'b') USING OPERATION_ID 'op-oc-seed'",
        ] {
            simple_ok(core, "alice", session, &mut txn, sql);
        }
        txn
    }
    for (name, want) in [
        ("t_pkey", Ok(())),
        ("t_body_uq", Err("42704")),
        ("no_such_constraint", Err("42704")),
    ] {
        let sql = format!(
            "INSERT INTO t (id, body) SELECT id, body FROM u ON CONFLICT ON CONSTRAINT {name} DO NOTHING \
             USING OPERATION_ID 'op-oc-{name}'"
        );
        // 簡易クエリ（実行本体が同じ判定を write txn で行う）。
        let mut txn = begin_world(&core, &mut session);
        let simple_code = simple(&core, "alice", &mut session, &mut txn, &sql)
            .map(|_| ())
            .map_err(|e| e.wire_code());
        assert_eq!(simple_code, want, "simple: {name}");
        let _ = simple(&core, "alice", &mut session, &mut txn, "ROLLBACK");
        // 拡張クエリ（Bind の中の Describe）も同じ結果。
        let mut txn = begin_world(&core, &mut session);
        let prepared = parse(&core, &session, &txn, &sql);
        let outcome = prepared.and_then(|p| bind(&core, &session, &txn, &p, &[]).map(|_| ()));
        assert_eq!(outcome.map_err(|e| e.wire_code()), want, "extended: {name}");
        let _ = simple(&core, "alice", &mut session, &mut txn, "ROLLBACK");
    }
    // 受理された主キー制約名は実行まで通り、2 行が入る。
    let mut txn = begin_world(&core, &mut session);
    let inserted = ext_ok(
        &core,
        "alice",
        &mut session,
        &mut txn,
        "INSERT INTO t (id, body) SELECT id, body FROM u ON CONFLICT ON CONSTRAINT t_pkey DO NOTHING \
         USING OPERATION_ID 'op-oc-run'",
        &[],
    );
    assert!(matches!(inserted, SqlOutcome::Insert(ref o) if o.rows_affected == 2));
    simple_ok(&core, "alice", &mut session, &mut txn, "ROLLBACK");
}

/// `ON CONFLICT ON CONSTRAINT` の検証用の世界（DDL 済みの Tx。`t`・`u`・一意索引 `t_body_uq`・`u` の 2 行）を作る。
fn on_constraint_world<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
) -> SessionTransaction<'a> {
    let mut txn = core.new_session_transaction();
    for sql in [
        "BEGIN",
        CREATE_T,
        "CREATE TABLE u (id BIGINT PRIMARY KEY, body TEXT)",
        "CREATE UNIQUE INDEX t_body_uq ON t (body)",
        "INSERT INTO u (id, body) VALUES (1, 'a'), (2, 'b')",
    ] {
        simple_ok(core, "alice", session, &mut txn, sql);
    }
    txn
}

/// 結果の簡約表示（`{:?}`。列メタ・行を含む）。
fn outcome_text(r: &Result<SqlOutcome, SqlSurfaceError>) -> String {
    match r {
        Ok(o) => format!("{o:?}"),
        Err(e) => format!("{}: {e}", e.wire_code()),
    }
}

const ON_CONSTRAINT_ID_BODY: &str =
    "[Scalar { name: \"id\", ty: BigInt }, Scalar { name: \"body\", ty: Text }]";

/// Parse を DDL より前（重ね見の区間）に行った `INSERT ... SELECT ... ON CONFLICT ON CONSTRAINT` も、後続の DDL の後の
/// Describe(S)（`describe_prepared_in_txn`）と Bind（再解決・公告列の照合）が write txn で索引名を判定し、受理される
/// （Issue #3695）。`RETURNING` なしは列を持たず（`None`）、挿入は 2 行で、簡易クエリと結果が一致する。
/// `RETURNING` つきは Parse 時に write txn から基準の列を保存するため、版が古くなった後の再解決でも通る。
#[test]
fn parse_before_ddl_then_describe_and_bind_of_on_constraint_insert_select_is_accepted() {
    let (core, _guard) = new_core("sql3551-on-constraint-late");
    let mut session = session_for("alice");
    for (returning, want_cols) in [
        ("", "None".to_string()),
        (
            " RETURNING id, body",
            format!("Some({ON_CONSTRAINT_ID_BODY})"),
        ),
    ] {
        let sql = format!(
            "INSERT INTO t (id, body) SELECT id, body FROM u ON CONFLICT ON CONSTRAINT t_pkey DO NOTHING{returning}"
        );
        // 簡易クエリ（基準）。
        let mut txn = on_constraint_world(&core, &mut session);
        let want = simple(&core, "alice", &mut session, &mut txn, &sql);
        assert!(want.is_ok(), "simple: {}", outcome_text(&want));
        let want = outcome_text(&want);
        assert_eq!(
            probe_in_tx(
                &core,
                &mut session,
                &mut txn,
                "SELECT id, body FROM t ORDER BY id"
            ),
            "1,a;2,b"
        );
        simple_ok(&core, "alice", &mut session, &mut txn, "ROLLBACK");
        // 拡張クエリ: Parse の後にもう 1 つ DDL を挟んで、準備済み文の版を古くする。
        let mut txn = on_constraint_world(&core, &mut session);
        let prepared = parse(&core, &session, &txn, &sql).expect("parse");
        simple_ok(
            &core,
            "alice",
            &mut session,
            &mut txn,
            "CREATE TABLE z (id BIGINT PRIMARY KEY)",
        );
        let described = core
            .describe_prepared_in_txn(&session, &txn, &prepared)
            .expect("describe(S) after ddl");
        assert_eq!(format!("{described:?}"), want_cols, "describe(S): {sql}");
        let portal = bind(&core, &session, &txn, &prepared, &[]).expect("bind after ddl");
        let bound = core
            .describe_parsed_in_txn(&session, &txn, &portal.1)
            .expect("describe(bound)");
        assert_eq!(format!("{bound:?}"), want_cols, "describe(bound): {sql}");
        let outcome = execute(&core, "alice", &mut session, &mut txn, &portal);
        assert_eq!(outcome_text(&outcome), want, "extended vs simple: {sql}");
        assert_eq!(
            probe_in_tx(
                &core,
                &mut session,
                &mut txn,
                "SELECT id, body FROM t ORDER BY id"
            ),
            "1,a;2,b"
        );
        simple_ok(&core, "alice", &mut session, &mut txn, "ROLLBACK");
    }
    // 一意索引名・存在しない名前は、Parse の後に DDL を挟んだ Describe(S)・Bind も簡易クエリと同じ `42704`。
    for name in ["t_body_uq", "no_such_constraint"] {
        let sql = format!(
            "INSERT INTO t (id, body) SELECT id, body FROM u ON CONFLICT ON CONSTRAINT {name} DO NOTHING RETURNING id"
        );
        let mut txn = on_constraint_world(&core, &mut session);
        let want = simple(&core, "alice", &mut session, &mut txn, &sql);
        assert_eq!(
            outcome_text(&want).split(':').next(),
            Some("42704"),
            "simple: {name}"
        );
        simple_ok(&core, "alice", &mut session, &mut txn, "ROLLBACK");
        let mut txn = on_constraint_world(&core, &mut session);
        // Parse は受理される（Parse 時の列の導出が失敗した文は基準を持たない）。基準なしの再解決でも、再検証エラーは
        // 固定文言の `0A000` に化けず、簡易クエリと同じ `42704`（`refresh_prepared_src_view` の `view_stale` の緩和）。
        let prepared = parse(&core, &session, &txn, &sql).expect("parse is accepted");
        simple_ok(
            &core,
            "alice",
            &mut session,
            &mut txn,
            "CREATE TABLE z (id BIGINT PRIMARY KEY)",
        );
        let d = core.describe_prepared_in_txn(&session, &txn, &prepared);
        assert_eq!(
            d.as_ref().err().map(|e| e.wire_code()),
            Some("42704"),
            "describe(S): {name}"
        );
        let b = bind(&core, &session, &txn, &prepared, &[]);
        assert_eq!(
            b.err().map(|e| e.wire_code()),
            Some("42704"),
            "bind: {name}"
        );
        simple_ok(&core, "alice", &mut session, &mut txn, "ROLLBACK");
    }
}

/// 一時カタログを持つセッションでも、永続表向けの `INSERT ... SELECT ... ON CONFLICT ON CONSTRAINT` の Describe(S)
/// （`describe_prepared_in_txn`）と Bind 後の Describe は、同じ write txn の束縛（`insert_select_writer_target`）で
/// 受理され、列・結果が簡易クエリと一致する（Issue #3695。永続側の包み〔`SessionRouted`〕を外す処理を 2 経路で共有する）。
#[test]
fn describe_of_on_constraint_insert_select_with_a_temp_catalog_matches_simple_query() {
    let (core, _guard) = new_core("sql3551-on-constraint-temp");
    let mut session = session_for("alice");
    core.execute_sql_in_session(
        &ctx("alice"),
        &mut session,
        "CREATE TEMP TABLE tt (k BIGINT)",
    )
    .expect("temp table");
    let sql = "INSERT INTO t (id, body) SELECT id, body FROM u ON CONFLICT ON CONSTRAINT t_pkey DO NOTHING RETURNING id, body";
    let mut txn = on_constraint_world(&core, &mut session);
    let want = simple(&core, "alice", &mut session, &mut txn, sql);
    assert!(want.is_ok(), "simple: {}", outcome_text(&want));
    let want = outcome_text(&want);
    simple_ok(&core, "alice", &mut session, &mut txn, "ROLLBACK");
    for parse_late in [false, true] {
        let mut txn = on_constraint_world(&core, &mut session);
        let mut prepared = parse(&core, &session, &txn, sql).expect("parse");
        if parse_late {
            simple_ok(
                &core,
                "alice",
                &mut session,
                &mut txn,
                "CREATE TABLE z (id BIGINT PRIMARY KEY)",
            );
            prepared = parse(&core, &session, &txn, sql).expect("parse after ddl");
        }
        let want_cols = format!("Some({ON_CONSTRAINT_ID_BODY})");
        let described = core
            .describe_prepared_in_txn(&session, &txn, &prepared)
            .expect("describe(S)");
        assert_eq!(
            format!("{described:?}"),
            want_cols,
            "describe(S) late={parse_late}"
        );
        let portal = bind(&core, &session, &txn, &prepared, &[]).expect("bind");
        let bound = core
            .describe_parsed_in_txn(&session, &txn, &portal.1)
            .expect("describe(bound)");
        assert_eq!(
            format!("{bound:?}"),
            want_cols,
            "describe(bound) late={parse_late}"
        );
        let outcome = execute(&core, "alice", &mut session, &mut txn, &portal);
        assert_eq!(outcome_text(&outcome), want, "late={parse_late}");
        simple_ok(&core, "alice", &mut session, &mut txn, "ROLLBACK");
    }
    // 一意索引名は、Describe(S) も Bind 後の Describe も `42704`（一時カタログの有無で変わらない）。
    let sql = "INSERT INTO t (id, body) SELECT id, body FROM u ON CONFLICT ON CONSTRAINT t_body_uq DO NOTHING RETURNING id";
    let mut txn = on_constraint_world(&core, &mut session);
    let prepared = parse(&core, &session, &txn, sql).expect("parse");
    let d = core.describe_prepared_in_txn(&session, &txn, &prepared);
    assert_eq!(d.err().map(|e| e.wire_code()), Some("42704"));
    let b = bind(&core, &session, &txn, &prepared, &[]);
    assert_eq!(b.err().map(|e| e.wire_code()), Some("42704"));
    simple_ok(&core, "alice", &mut session, &mut txn, "ROLLBACK");
}

/// 同じ Tx で作った表・追加した列を対象にした、窓関数つき（内側が集計）の `INSERT ... SELECT` の Describe は、
/// 集計の本体も write txn で束縛する（確定済みカタログに無い表・列を見失わない。Issue #3695）。
/// Describe(S)・Bind 後の Describe の列メタ（`SUM(COUNT(*)) OVER ()` の型を含む）・挿入した行・結果が、簡易クエリと一致する。
/// `describe_parsed_in_session_src` の writer ゲート（`wired`）から `GroupedWindow` の腕を外すと、簡易クエリも
/// Describe も固定文言で拒否されて落ちる（実測）。`BufferedView` の腕が内側の集計文へ writer を渡す処理（`body_writer`）は、
/// 重ね見（`describe_schema_overlaid`）が同じ表・列を引くため、この形では観測できない（外しても結果が変わらない防御の層）。
#[test]
fn grouped_window_insert_select_after_ddl_sees_tx_local_tables_and_columns() {
    let (core, _guard) = new_core("sql3551-grouped-window");
    let mut session = session_for("alice");
    fn world<'a>(core: &'a EngineCore, session: &mut SessionState) -> SessionTransaction<'a> {
        let mut txn = core.new_session_transaction();
        for sql in [
            "BEGIN",
            "CREATE TABLE g (id BIGINT PRIMARY KEY, k BIGINT)",
            "CREATE TABLE o (k BIGINT, c BIGINT, s BIGINT)",
            "ALTER TABLE g ADD COLUMN extra BIGINT",
            "INSERT INTO g (id, k, extra) VALUES (1, 1, 5), (2, 1, 6), (3, 2, 7)",
        ] {
            simple_ok(core, "alice", session, &mut txn, sql);
        }
        txn
    }
    let sql = "INSERT INTO o (k, c, s) SELECT extra, COUNT(*), SUM(COUNT(*)) OVER () FROM g GROUP BY extra \
               RETURNING k, c, s";
    // 簡易クエリ（基準）。
    let mut txn = world(&core, &mut session);
    let want = simple(&core, "alice", &mut session, &mut txn, sql);
    let want_rows = probe_in_tx(
        &core,
        &mut session,
        &mut txn,
        "SELECT k, c, s FROM o ORDER BY k",
    );
    assert_eq!(want_rows, "5,1,3;6,1,3;7,1,3");
    simple_ok(&core, "alice", &mut session, &mut txn, "ROLLBACK");
    let want = outcome_text(&want);
    assert!(want.starts_with("Returning("), "{want}");
    // 拡張クエリ（Describe(S)・Bind・Execute）。
    let mut txn = world(&core, &mut session);
    let prepared = parse(&core, &session, &txn, sql).expect("parse");
    let described = core
        .describe_prepared_in_txn(&session, &txn, &prepared)
        .expect("describe(S)");
    let portal = bind(&core, &session, &txn, &prepared, &[]).expect("bind");
    let bound = core
        .describe_parsed_in_txn(&session, &txn, &portal.1)
        .expect("describe(bound)");
    assert_eq!(described, bound);
    let cols = format!("{described:?}");
    assert_eq!(
        cols, GROUPED_WINDOW_COLS,
        "SUM(COUNT(*)) OVER () の列メタを含む完全一致"
    );
    let outcome = execute(&core, "alice", &mut session, &mut txn, &portal);
    assert_eq!(outcome_text(&outcome), want);
    assert_eq!(
        probe_in_tx(
            &core,
            &mut session,
            &mut txn,
            "SELECT k, c, s FROM o ORDER BY k"
        ),
        "5,1,3;6,1,3;7,1,3"
    );
    simple_ok(&core, "alice", &mut session, &mut txn, "ROLLBACK");
}

const GROUPED_WINDOW_COLS: &str = "Some([Scalar { name: \"k\", ty: BigInt }, Scalar { name: \"c\", ty: BigInt }, Scalar { name: \"s\", ty: BigInt }])";

/// DDL 済みの Tx の拡張クエリで、`INSERT ... SELECT` の内側が matview の形は受理され（2 行が入る）、ルーチン呼び出しは
/// 簡易クエリと同じ `0A000`（本体の段の拒否。DDL を先に確定させた世界と同じ。Issue #3695）。
// intentional: docs/design/explicit-transaction.md
#[test]
fn extended_insert_select_inner_forms_after_ddl_follow_simple_query() {
    let (core, _guard) = new_core("sql3551-inner-forms");
    let mut session = session_for("alice");
    for sql in [
        CREATE_T,
        "CREATE TABLE u (id BIGINT PRIMARY KEY, body TEXT)",
        "INSERT INTO u (id, body) VALUES (1, 'a'), (2, 'b')",
        "CREATE MATERIALIZED VIEW mv AS SELECT id, body FROM u",
        "CREATE FUNCTION one() RETURNS BIGINT LANGUAGE sql AS $$ SELECT 1 $$",
    ] {
        core.execute_sql_in_session(&ctx("alice"), &mut session, sql)
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    }
    let want_all: [(&str, Result<u64, &str>); 2] = [
        ("SELECT id, body FROM mv", Ok(2)),
        ("SELECT one(), 'x'", Err("0A000")),
    ];
    for (inner, want) in want_all {
        let sql = format!("INSERT INTO t (id, body) {inner}");
        let got = inner_form_results(&core, &mut session, &sql);
        assert_eq!(got[0], got[1], "{sql}");
        assert_eq!(got[1], want, "{sql}");
    }
}

/// 評価後射影形でない単純形ビュー経由の内側は、DDL 済みの Tx の拡張クエリも簡易クエリも受理する（2 行を挿入）。
#[test]
fn extended_insert_select_view_inner_after_ddl_is_accepted_like_simple_query() {
    let (core, _guard) = new_core("sql3551-inner-view");
    let mut session = session_for("alice");
    for sql in [
        CREATE_T,
        "CREATE TABLE u (id BIGINT PRIMARY KEY, body TEXT)",
        "INSERT INTO u (id, body) VALUES (1, 'a'), (2, 'b')",
        "CREATE VIEW vw AS SELECT id, body FROM u",
    ] {
        core.execute_sql_in_session(&ctx("alice"), &mut session, sql)
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    }
    let sql = "INSERT INTO t (id, body) SELECT id, body FROM vw";
    let got = inner_form_results(&core, &mut session, sql);
    assert_eq!(got[0], Ok(2), "simple");
    assert_eq!(got[1], Ok(2), "extended");
}

/// `ALTER TABLE u ADD COLUMN` を積んだ Tx で `sql` を簡易クエリ・拡張クエリの順に流した、挿入行数または `wire_code`。
fn inner_form_results(
    core: &EngineCore,
    session: &mut SessionState,
    sql: &str,
) -> Vec<Result<u64, &'static str>> {
    let mut got = Vec::new();
    for extended in [false, true] {
        let mut txn = core.new_session_transaction();
        simple_ok(core, "alice", session, &mut txn, "BEGIN");
        simple_ok(
            core,
            "alice",
            session,
            &mut txn,
            "ALTER TABLE u ADD COLUMN extra TEXT",
        );
        let r = if extended {
            ext(core, "alice", session, &mut txn, sql, &[])
        } else {
            simple(core, "alice", session, &mut txn, sql)
        };
        got.push(match r {
            Ok(SqlOutcome::Insert(o)) => Ok(o.rows_affected),
            Ok(other) => panic!("unexpected: {other:?}"),
            Err(e) => Err(e.wire_code()),
        });
        let _ = simple(core, "alice", session, &mut txn, "ROLLBACK");
    }
    got
}

/// SCHEMA 配下の表 `q1.<name>` を作る（自動コミット）。
fn create_schema_table(core: &EngineCore, session: &mut SessionState, name: &str) {
    for sql in [
        "CREATE SCHEMA IF NOT EXISTS q1".to_string(),
        format!("CREATE TABLE q1.{name} (id BIGINT PRIMARY KEY, body TEXT)"),
    ] {
        core.execute_sql_in_session(&ctx("alice"), session, &sql)
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    }
}

/// エラーが利用者向けの名前 `q1.<name>` を含み、内部キー（`#<id>.<name>`）を含まないこと。
fn assert_scrubbed(err: &SqlSurfaceError, name: &str) {
    let message = err.to_string();
    assert!(!message.contains('#'), "{message}");
    assert!(message.contains(&format!("q1.{name}")), "{message}");
}

/// 公開 API の `bind_prepared_in_txn`（`refresh=true`。DDL 済みの Tx の再 Parse の経路）の失敗は、SCHEMA 配下の表の
/// 内部キー（`#<id>.<name>`）を文言に出さず `<schema>.<name>` へ戻す。Parse の後に別接続が表を DROP し、
/// 同じ Tx が DDL を積んでから Bind すると、再 Parse が内部キーつきの `UndefinedTable` で失敗する。
#[test]
fn bind_prepared_in_txn_reparse_failure_names_the_schema_table_not_the_internal_key() {
    let (core, _guard) = new_core("sql3551-scrub-refresh");
    let mut session = session_for("alice");
    create_schema_table(&core, &mut session, "a");
    let mut txn = core.new_session_transaction();
    simple_ok(&core, "alice", &mut session, &mut txn, "BEGIN");
    let prepared = parse(&core, &session, &txn, "SELECT id FROM q1.a").expect("parse");
    let mut other = session_for("alice");
    core.execute_sql_in_session(&ctx("alice"), &mut other, "DROP TABLE q1.a")
        .expect("drop");
    simple_ok(&core, "alice", &mut session, &mut txn, CREATE_T);
    let err = core
        .bind_prepared_in_txn(&session, &txn, &prepared, &[])
        .expect_err("table dropped after parse");
    assert_eq!(err.wire_code(), "42P01");
    assert_scrubbed(&err, "a");
}

/// wire-server の Bind と同じ順（`refresh_prepared_in_txn` → `bind_refreshed_in_txn`。`refresh=false`）の失敗も
/// 同じく scrub する。refresh の後に別接続が表を DROP すると、Bind の再 Parse が内部キーつきで失敗する。
#[test]
fn bind_refreshed_in_txn_failure_names_the_schema_table_not_the_internal_key() {
    let (core, _guard) = new_core("sql3551-scrub-refreshed");
    let mut session = session_for("alice");
    create_schema_table(&core, &mut session, "b");
    let txn = core.new_session_transaction();
    let prepared = parse(&core, &session, &txn, "SELECT id FROM q1.b").expect("parse");
    let refreshed = core
        .refresh_prepared_in_txn(&session, &txn, &prepared)
        .expect("refresh");
    let mut other = session_for("alice");
    core.execute_sql_in_session(&ctx("alice"), &mut other, "DROP TABLE q1.b")
        .expect("drop");
    let err = core
        .bind_refreshed_in_txn(&session, &txn, &refreshed, &[])
        .expect_err("table dropped after refresh");
    assert_eq!(err.wire_code(), "42P01");
    assert_scrubbed(&err, "b");
}

/// Parse の失敗（`parse_sql_prepared_with_declared_in_txn`）も同じく scrub する。
#[test]
fn parse_in_txn_failure_names_the_schema_table_not_the_internal_key() {
    let (core, _guard) = new_core("sql3551-scrub-parse");
    let mut session = session_for("alice");
    create_schema_table(&core, &mut session, "c");
    core.execute_sql_in_session(&ctx("alice"), &mut session, "DROP TABLE q1.c")
        .expect("drop");
    let mut txn = core.new_session_transaction();
    simple_ok(&core, "alice", &mut session, &mut txn, "BEGIN");
    let err = parse(&core, &session, &txn, "SELECT id FROM q1.c").expect_err("no such table");
    assert_eq!(err.wire_code(), "42P01");
    assert_scrubbed(&err, "c");
}

/// `describe_schemas_overlaid` の回帰: DDL 済みの Tx で、ALTER した表と変更していない表を混ぜた JOIN・UNION の
/// Describe は、列名・型がそれぞれ正しい表のものになる（変更した表は write txn、していない表は確定済みの
/// 同一スナップショットから取る）。
#[test]
fn describe_of_join_and_union_mixes_altered_and_unchanged_tables() {
    let (core, _guard) = new_core("sql3551-describe-mixed");
    let mut session = session_for("alice");
    let mut txn = core.new_session_transaction();
    simple_ok(&core, "alice", &mut session, &mut txn, "BEGIN");
    simple_ok(&core, "alice", &mut session, &mut txn, CREATE_T);
    simple_ok(
        &core,
        "alice",
        &mut session,
        &mut txn,
        "CREATE TABLE u (id BIGINT PRIMARY KEY, n BIGINT)",
    );
    simple_ok(&core, "alice", &mut session, &mut txn, "COMMIT");
    simple_ok(&core, "alice", &mut session, &mut txn, "BEGIN");
    simple_ok(
        &core,
        "alice",
        &mut session,
        &mut txn,
        "ALTER TABLE t ADD COLUMN extra TEXT",
    );
    let describe =
        |core: &EngineCore, session: &SessionState, txn: &SessionTransaction<'_>, sql| {
            let prepared = parse(core, session, txn, sql)?;
            let (_, parsed) = bind(core, session, txn, &prepared, &[])?;
            core.describe_parsed_in_txn(session, txn, &parsed)
        };
    let join = describe(
        &core,
        &session,
        &txn,
        "SELECT t.extra, u.n FROM t JOIN u ON t.id = u.id",
    )
    .expect("join describe")
    .expect("columns");
    let join = format!("{join:?}");
    assert!(join.contains("extra") && join.contains('n'), "{join}");
    // 同じ型の列同士の UNION は通り、列名は左の枝（変更した表の追加列）のものになる。
    let union_ok = describe(
        &core,
        &session,
        &txn,
        "SELECT id, extra FROM t UNION SELECT id, extra FROM t",
    )
    .expect("union describe")
    .expect("columns");
    assert!(format!("{union_ok:?}").contains("extra"));
    // 追加した TEXT 列と未変更の表の BIGINT 列は、正しい型で比較されて型不一致になる
    // （古い定義を読んで列が無い `42703` にも、型を取り違えて通ることにもならない）。
    let mismatch = describe(
        &core,
        &session,
        &txn,
        "SELECT id, extra FROM t UNION SELECT id, n FROM u",
    )
    .expect_err("TEXT vs BIGINT");
    assert_eq!(mismatch.wire_code(), "42804");
    simple_ok(&core, "alice", &mut session, &mut txn, "ROLLBACK");
}

/// #3550（`EXPLAIN` 系の DDL 済みの Tx の許可）と #3551（拡張クエリの Execute）の統合: 同じ文を簡易クエリと拡張クエリで
/// 送ったときの受理・拒否（`wire_code`）が一致する（拡張クエリ経路が `EXPLAIN` の許可判定を緩めも締めもしない）。
/// DROP の後（`dropped`。#3721 で受理）・`removed` の後も同じ。
#[test]
// tracked: #3693
fn explain_after_ddl_agrees_between_simple_and_extended_paths() {
    let setups: [&[&str]; 3] = [
        &["ALTER TABLE t ADD COLUMN extra TEXT"],
        &["DROP TABLE u"],
        // 種類の違う取り直し（表 → ビュー）。同じ種類の作り直しは Issue #3784 で受理した（`sql3784_matrix.rs`）。
        &["DROP TABLE t", "CREATE VIEW t AS SELECT id FROM u"],
    ];
    let statements = [
        "EXPLAIN SELECT id FROM t",
        "EXPLAIN SELECT a.id FROM t a JOIN t b ON a.id = b.id",
        "EXPLAIN INSERT INTO t (id, body) VALUES (1, 'a')",
        "EXPLAIN INSERT INTO t (id, body) SELECT id, body FROM u",
        "EXPLAIN UPDATE t SET body = 'x' WHERE id = 1",
        "EXPLAIN ANALYZE SELECT id FROM t",
        "EXPLAIN (FORMAT JSON) SELECT id FROM t",
        "EXPLAIN (VERBOSE) SELECT id FROM t",
        "EXPLAIN SELECT id FROM u",
    ];
    // 両経路が同時に fail-open（または同時に拒否しすぎ）になっても一致だけでは検知できないため、代表の点は期待値を
    // 明示する（結果は `code` の `wire_code`。`Ok(())` は受理）。
    let pinned: std::collections::HashMap<(usize, &str), Result<(), &str>> =
        std::collections::HashMap::from([
            ((0, "EXPLAIN SELECT id FROM t"), Ok(())),
            ((0, "EXPLAIN (VERBOSE) SELECT id FROM t"), Ok(())),
            ((1, "EXPLAIN SELECT id FROM u"), Err("42P01")),
            ((1, "EXPLAIN SELECT id FROM t"), Ok(())),
            (
                (1, "EXPLAIN INSERT INTO t (id, body) VALUES (1, 'a')"),
                Ok(()),
            ),
            ((1, "EXPLAIN UPDATE t SET body = 'x' WHERE id = 1"), Ok(())),
            (
                (0, "EXPLAIN INSERT INTO t (id, body) SELECT id, body FROM u"),
                Ok(()),
            ),
            (
                (1, "EXPLAIN INSERT INTO t (id, body) SELECT id, body FROM u"),
                Err("42P01"),
            ),
            // 挿入先がビューの名前（表 → ビューの取り直し）のため、解析段が `0A000` の前に `42P01` を返す。
            (
                (2, "EXPLAIN INSERT INTO t (id, body) SELECT id, body FROM u"),
                Err("42P01"),
            ),
            ((1, "EXPLAIN ANALYZE SELECT id FROM t"), Ok(())),
            ((1, "EXPLAIN (FORMAT JSON) SELECT id FROM t"), Ok(())),
            ((1, "EXPLAIN (VERBOSE) SELECT id FROM t"), Ok(())),
            ((2, "EXPLAIN SELECT id FROM t"), Err("0A000")),
            // `removed`（DROP 後の同名再作成）の後は VERBOSE も固定文言の `0A000`（#3693 の担当）。
            ((2, "EXPLAIN (VERBOSE) SELECT id FROM t"), Err("0A000")),
        ]);
    for (i, setup) in setups.iter().enumerate() {
        for sql in statements {
            let mut results = Vec::new();
            for extended in [false, true] {
                let (core, _guard) = new_core(&format!("sql3551-explain-{i}-{extended}"));
                let mut session = session_for("alice");
                let mut txn = core.new_session_transaction();
                simple_ok(&core, "alice", &mut session, &mut txn, "BEGIN");
                simple_ok(&core, "alice", &mut session, &mut txn, CREATE_T);
                simple_ok(
                    &core,
                    "alice",
                    &mut session,
                    &mut txn,
                    "CREATE TABLE u (id BIGINT PRIMARY KEY, body TEXT)",
                );
                simple_ok(&core, "alice", &mut session, &mut txn, "COMMIT");
                simple_ok(&core, "alice", &mut session, &mut txn, "BEGIN");
                for ddl in *setup {
                    simple_ok(&core, "alice", &mut session, &mut txn, ddl);
                }
                let r = if extended {
                    ext(&core, "alice", &mut session, &mut txn, sql, &[])
                } else {
                    simple(&core, "alice", &mut session, &mut txn, sql)
                };
                results.push(code(r));
            }
            assert_eq!(results[0], results[1], "setup {i}: {sql}");
            if let Some(expected) = pinned.get(&(i, sql)) {
                assert_eq!(results[0], *expected, "simple, setup {i}: {sql}");
                assert_eq!(results[1], *expected, "extended, setup {i}: {sql}");
            }
        }
    }
}
/// 名前解決が要らない文の拡張クエリ（Parse／Bind／Describe／Execute）は、DDL 済みの Tx でも非表の関係の存在判定を
/// 引かない（Issue #3633）。判定の点照会は中断確認の poll 回数で観測する: `SELECT 1` は 0 回、未修飾の関係名を持つ文は
/// 点照会で 1 回以上。同じ Tx で作った表への未修飾名の解決結果は変わらない。
#[test]
fn name_free_extended_statements_do_not_probe_the_catalog_after_ddl() {
    use engine::interrupt::InterruptScope;
    use std::cell::Cell;
    use std::rc::Rc;
    let (core, _guard) = new_core("sql3551-no-probe");
    let mut session = session_for("alice");
    for sql in [CREATE_T, "CREATE SCHEMA s", "SET search_path TO s, public"] {
        core.execute_sql_in_session(&ctx("alice"), &mut session, sql)
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    }
    let mut txn = core.new_session_transaction();
    simple_ok(&core, "alice", &mut session, &mut txn, "BEGIN");
    // DDL を積む（`public` の `t` は `search_path = s, public` で未修飾名のまま `public` へ解決される）。
    simple_ok(
        &core,
        "alice",
        &mut session,
        &mut txn,
        "ALTER TABLE t ADD COLUMN z INTEGER",
    );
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
        let r = ext(core, "alice", session, txn, sql, &[]);
        assert!(r.is_ok(), "{sql}: {r:?}");
        calls.get()
    }
    assert_eq!(polls(&core, &mut session, &mut txn, "SELECT 1"), 0);
    assert!(polls(&core, &mut session, &mut txn, "SELECT id FROM t") >= 1);
    assert_eq!(txn.status(), TransactionStatus::InTransaction);
    simple_ok(&core, "alice", &mut session, &mut txn, "ROLLBACK");
}

/// 結果（計画の行・結果行）の文字列表現。`Err` は `wire_code` と文言。
fn shown(r: Result<SqlOutcome, SqlSurfaceError>) -> Result<String, String> {
    match r {
        Ok(SqlOutcome::Explain(x)) => Ok(format!("{:?}", x.rows)),
        Ok(SqlOutcome::Query(x)) => Ok(format!("{:?}", x.rows)),
        Ok(other) => Ok(format!("{other:?}")),
        Err(e) => Err(format!("{}: {e}", e.wire_code())),
    }
}

/// #3721: 簡易クエリ・DROP の前に Parse した文の Bind／Execute・DROP の後に Parse した文の Execute が、
/// DROP を確定させた世界の簡易クエリと同じ結果（計画・`wire_code`・文言）になることを `forms` ごとに検査する。
fn ext_matrix(setup_sql: &[&str], drops: &[&str], forms: &[&str]) {
    let setup = |core: &EngineCore, session: &mut SessionState| {
        for sql in setup_sql {
            core.execute_sql_in_session(&ctx("alice"), session, sql)
                .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        }
    };
    for drop_sql in drops {
        // オラクル: DROP を確定させた世界の簡易クエリ。
        let (oracle, _og) = new_core("sql3721-ext-oracle");
        let mut os = session_for("alice");
        setup(&oracle, &mut os);
        oracle
            .execute_sql_in_session(&ctx("alice"), &mut os, drop_sql)
            .expect("drop");
        let mut otxn = oracle.new_session_transaction();
        simple_ok(&oracle, "alice", &mut os, &mut otxn, "BEGIN");
        let want: Vec<_> = forms
            .iter()
            .map(|f| {
                simple_ok(&oracle, "alice", &mut os, &mut otxn, "SAVEPOINT g");
                let r = shown(simple(&oracle, "alice", &mut os, &mut otxn, f));
                simple_ok(&oracle, "alice", &mut os, &mut otxn, "ROLLBACK TO g");
                r
            })
            .collect();
        simple_ok(&oracle, "alice", &mut os, &mut otxn, "ROLLBACK");

        let (core, _g) = new_core("sql3721-ext-core");
        let mut s = session_for("alice");
        setup(&core, &mut s);
        let mut txn = core.new_session_transaction();
        simple_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
        // DROP の前に Parse した文（Describe 相当は bind 内）。
        let early: Vec<_> = forms.iter().map(|f| parse(&core, &s, &txn, f)).collect();
        simple_ok(&core, "alice", &mut s, &mut txn, drop_sql);
        simple_ok(&core, "alice", &mut s, &mut txn, "SAVEPOINT g");
        for (i, f) in forms.iter().enumerate() {
            // DROP の後に Parse → Execute。
            let late = shown(ext(&core, "alice", &mut s, &mut txn, f, &[]));
            simple_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK TO g");
            assert_eq!(late, want[i], "{drop_sql}: parsed after DROP: {f}");
            // 簡易クエリ。
            let simple_r = shown(simple(&core, "alice", &mut s, &mut txn, f));
            simple_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK TO g");
            assert_eq!(simple_r, want[i], "{drop_sql}: simple: {f}");
            // DROP の前に Parse した文の Bind → Execute。DROP の前の世界で Parse 自体が拒否される形（ビューへの
            // `EXPLAIN INSERT` 等）は、DROP の後の応答と比べる対象ではないので飛ばす（上の 2 経路が比較済み）。
            if let Ok(p) = &early[i] {
                let early_r = shown(
                    bind(&core, &s, &txn, p, &[])
                        .and_then(|portal| execute(&core, "alice", &mut s, &mut txn, &portal)),
                );
                simple_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK TO g");
                assert_eq!(early_r, want[i], "{drop_sql}: parsed before DROP: {f}");
            }
        }
        simple_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
    }
}

#[test]
fn explain_through_extended_path_after_drop_matches_simple_and_oracle() {
    ext_matrix(
        &[
            CREATE_T,
            "CREATE TABLE u (id BIGINT PRIMARY KEY, body TEXT)",
            "CREATE UNIQUE INDEX t_uq ON t (body)",
        ],
        &["DROP INDEX t_uq", "DROP TABLE u"],
        &[
            "EXPLAIN SELECT id FROM t",
            "EXPLAIN SELECT id FROM t WHERE body = 'a'",
            "EXPLAIN INSERT INTO t (id, body) VALUES (1, 'a') ON CONFLICT ON CONSTRAINT t_uq DO NOTHING",
            "EXPLAIN UPDATE t SET body = 'x' WHERE id = 1",
            "EXPLAIN (ANALYZE, TIMING OFF, SUMMARY OFF) SELECT id FROM t",
            "EXPLAIN SELECT id FROM u",
        ],
    );
}

/// #3720 × #3721: `DROP VIEW` の後も同じ。消えたビューは `42P01`（DROP の前に Parse した文も Bind／Execute で拒否）、
/// 基表の `EXPLAIN` は受理され、簡易・拡張・オラクルの 3 者が一致する。
#[test]
fn explain_through_extended_path_after_drop_view_matches_simple_and_oracle() {
    ext_matrix(
        &[
            CREATE_T,
            "CREATE TABLE u (id BIGINT PRIMARY KEY, body TEXT)",
            "CREATE VIEW vw AS SELECT id, body FROM u",
        ],
        &["DROP VIEW vw"],
        &[
            "EXPLAIN SELECT id FROM vw",
            "EXPLAIN (ANALYZE, TIMING OFF, SUMMARY OFF) SELECT id FROM vw",
            "EXPLAIN SELECT id FROM public.vw",
            "EXPLAIN INSERT INTO vw (id, body) VALUES (1, 'a')",
            "EXPLAIN SELECT id FROM t",
            "EXPLAIN (ANALYZE, TIMING OFF, SUMMARY OFF) SELECT id FROM t",
            "EXPLAIN INSERT INTO t (id, body) VALUES (1, 'a')",
            "EXPLAIN UPDATE t SET body = 'x' WHERE id = 1",
        ],
    );
}

/// #3721: 拡張クエリの `EXPLAIN ANALYZE INSERT` は DROP を積んだ Tx に書かれ、ROLLBACK で消え、COMMIT で残る。
#[test]
fn extended_explain_analyze_insert_after_drop_follows_rollback_and_commit() {
    for commit in [false, true] {
        let (core, _g) = new_core("sql3721-ext-insert");
        let mut s = session_for("alice");
        for sql in [CREATE_T, "CREATE TABLE u (id BIGINT PRIMARY KEY)"] {
            core.execute_sql_in_session(&ctx("alice"), &mut s, sql)
                .expect("create");
        }
        let mut txn = core.new_session_transaction();
        simple_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
        simple_ok(&core, "alice", &mut s, &mut txn, "DROP TABLE u");
        ext_ok(
            &core,
            "alice",
            &mut s,
            &mut txn,
            "EXPLAIN (ANALYZE, TIMING OFF, SUMMARY OFF) INSERT INTO t (id, body) VALUES (1, 'a') USING OPERATION_ID 'x3721'",
            &[],
        );
        simple_ok(
            &core,
            "alice",
            &mut s,
            &mut txn,
            if commit { "COMMIT" } else { "ROLLBACK" },
        );
        assert_eq!(
            committed_rows(&core, "alice", "SELECT id FROM t"),
            Ok(usize::from(commit))
        );
    }
}

/// 索引名を書き込み・EXPLAIN の対象にした文（種別違いの検査用）。
const INDEX_NAME_STMTS: [&str; 8] = [
    "INSERT INTO t_uq (id, body) VALUES (1, 'a')",
    "UPDATE t_uq SET body = 'x' WHERE id = 1",
    "DELETE FROM t_uq WHERE id = 1",
    "TRUNCATE t_uq",
    "EXPLAIN DELETE FROM t_uq WHERE id = 1",
    "EXPLAIN INSERT INTO t_uq (id, body) VALUES (1, 'a')",
    "EXPLAIN (ANALYZE, TIMING OFF, SUMMARY OFF) DELETE FROM t_uq WHERE id = 1",
    "EXPLAIN (ANALYZE, TIMING OFF, SUMMARY OFF) UPDATE t_uq SET body = 'x' WHERE id = 1",
];

/// 簡易・拡張それぞれの入口で `stmt` を流した結果（Tx が壊れても続けられるよう SAVEPOINT で囲む）。
fn index_name_outcomes<'a>(
    core: &'a EngineCore,
    s: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    stmt: &str,
) -> (Result<String, String>, Result<String, String>) {
    simple_ok(core, "alice", s, txn, "SAVEPOINT ix");
    let a = shown(simple(core, "alice", s, txn, stmt));
    simple_ok(core, "alice", s, txn, "ROLLBACK TO ix");
    let b = shown(ext(core, "alice", s, txn, stmt, &[]));
    simple_ok(core, "alice", s, txn, "ROLLBACK TO ix");
    (a, b)
}

/// `DROP INDEX i` の後に `i` を書き込み・EXPLAIN の対象にした文は、拡張クエリの Parse でも
/// 簡易クエリと同じ `42P01`（DROP を確定させた世界と一致）になる。確定済みの索引（DROP していない）・
/// `ROLLBACK TO` で戻った索引・無関係な DDL だけを積んだ Tx は `42809` のまま。
#[test]
fn dropped_index_name_has_the_same_error_through_simple_and_extended_parse() {
    let mk = |label: &str, drop: Option<&str>| {
        let (core, g) = new_core(label);
        let mut s = session_for("alice");
        for sql in [
            CREATE_T,
            "CREATE UNIQUE INDEX t_uq ON t (body)",
            "CREATE SCHEMA s",
        ] {
            core.execute_sql_in_session(&ctx("alice"), &mut s, sql)
                .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        }
        if let Some(d) = drop {
            core.execute_sql_in_session(&ctx("alice"), &mut s, d)
                .expect("drop");
        }
        (core, g)
    };
    let (oracle, _og) = mk("sql3551-ix-oracle", Some("DROP INDEX t_uq"));
    let (intact, _ig) = mk("sql3551-ix-intact", None);
    let (core, _g) = mk("sql3551-ix-core", None);
    let probe_world = |core: &EngineCore| {
        let mut s = session_for("alice");
        let mut txn = core.new_session_transaction();
        simple_ok(core, "alice", &mut s, &mut txn, "BEGIN");
        let out: Vec<_> = INDEX_NAME_STMTS
            .iter()
            .map(|st| index_name_outcomes(core, &mut s, &mut txn, st))
            .collect();
        simple_ok(core, "alice", &mut s, &mut txn, "ROLLBACK");
        out
    };
    let want = probe_world(&oracle);
    let kept = probe_world(&intact);
    for (i, st) in INDEX_NAME_STMTS.iter().enumerate() {
        // 絶対値: オラクルは簡易・拡張とも `42P01`、確定済みの索引は `42809`。
        for r in [&want[i].0, &want[i].1] {
            assert!(
                r.as_ref().is_err_and(|e| e.starts_with("42P01")),
                "oracle: {st}: {r:?}"
            );
        }
        for r in [&kept[i].0, &kept[i].1] {
            assert!(
                r.as_ref().is_err_and(|e| e.starts_with("42809")),
                "intact: {st}: {r:?}"
            );
        }
    }
    let mut s = session_for("alice");
    let mut txn = core.new_session_transaction();
    simple_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    // DDL を 1 つ積んだだけ（索引は残る）。
    simple_ok(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "CREATE TABLE w (id BIGINT PRIMARY KEY)",
    );
    simple_ok(&core, "alice", &mut s, &mut txn, "SAVEPOINT before_drop");
    // DROP の前に Parse した文（索引名は種別違いで Parse 自体が `42809`）。
    for st in INDEX_NAME_STMTS {
        let r = shown(parse(&core, &s, &txn, st).map(|_| SqlOutcome::Begin));
        assert!(
            r.as_ref().is_err_and(|e| e.starts_with("42809")),
            "before DROP: {st}: {r:?}"
        );
    }
    for (i, st) in INDEX_NAME_STMTS.iter().enumerate() {
        let got = index_name_outcomes(&core, &mut s, &mut txn, st);
        assert_eq!(got, kept[i].clone(), "unrelated DDL only: {st}");
    }
    simple_ok(&core, "alice", &mut s, &mut txn, "DROP INDEX t_uq");
    for (i, st) in INDEX_NAME_STMTS.iter().enumerate() {
        let got = index_name_outcomes(&core, &mut s, &mut txn, st);
        assert_eq!(got, want[i].clone(), "after DROP INDEX: {st}");
    }
    // DROP の前へ戻ると索引が戻り、再び `42809`。
    simple_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK TO before_drop");
    for (i, st) in INDEX_NAME_STMTS.iter().enumerate() {
        let got = index_name_outcomes(&core, &mut s, &mut txn, st);
        assert_eq!(got, kept[i].clone(), "after ROLLBACK TO: {st}");
    }
    // 他のテナント（bob・carol）の応答は alice の未確定の DROP に影響されない。
    simple_ok(&core, "alice", &mut s, &mut txn, "DROP INDEX t_uq");
    for tenant in ["bob", "carol"] {
        let mut os = session_for(tenant);
        let mut otxn = core.new_session_transaction();
        simple_ok(&core, tenant, &mut os, &mut otxn, "BEGIN");
        for (i, st) in INDEX_NAME_STMTS.iter().enumerate() {
            simple_ok(&core, tenant, &mut os, &mut otxn, "SAVEPOINT ix");
            let a = shown(simple(&core, tenant, &mut os, &mut otxn, st));
            simple_ok(&core, tenant, &mut os, &mut otxn, "ROLLBACK TO ix");
            assert_eq!(a, kept[i].0, "{tenant}: {st}");
        }
        simple_ok(&core, tenant, &mut os, &mut otxn, "ROLLBACK");
    }
    simple_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
}

/// `search_path = public, s` の形: 消えた索引と同名の表が `s` にあれば、簡易・拡張とも DROP 確定後の世界と同じく
/// その表へ解決され（受理）、無ければ `42P01`。確定済みの索引のままなら `42809`。
#[test]
fn dropped_index_name_with_search_path_agrees_between_entries_and_oracle() {
    for (label, shadow) in [("with", true), ("without", false)] {
        let mk = |tag: &str, drop: bool| {
            let (core, g) = new_core(&format!("sql3551-ixsp-{label}-{tag}"));
            let mut s = session_for("alice");
            let mut setup = vec![
                CREATE_T,
                "CREATE UNIQUE INDEX t_uq ON t (body)",
                "CREATE SCHEMA s",
            ];
            if shadow {
                setup.push("CREATE TABLE s.t_uq (id BIGINT PRIMARY KEY, body TEXT)");
            }
            setup.push("SET search_path TO public, s");
            for sql in setup {
                core.execute_sql_in_session(&ctx("alice"), &mut s, sql)
                    .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
            }
            if drop {
                core.execute_sql_in_session(&ctx("alice"), &mut s, "DROP INDEX t_uq")
                    .expect("drop");
            }
            (core, s, g)
        };
        let run = |core: &EngineCore, mut s: SessionState, drop_in_tx: bool| {
            let mut txn = core.new_session_transaction();
            simple_ok(core, "alice", &mut s, &mut txn, "BEGIN");
            if drop_in_tx {
                simple_ok(core, "alice", &mut s, &mut txn, "DROP INDEX t_uq");
            }
            let out: Vec<_> = INDEX_NAME_STMTS
                .iter()
                .map(|st| index_name_outcomes(core, &mut s, &mut txn, st))
                .collect();
            simple_ok(core, "alice", &mut s, &mut txn, "ROLLBACK");
            out
        };
        let (oc, os, _g1) = mk("o", true);
        let want = run(&oc, os, false);
        let (cc, cs, _g2) = mk("c", false);
        let got = run(&cc, cs, true);
        assert_eq!(got, want, "{label}");
        for (i, st) in INDEX_NAME_STMTS.iter().enumerate() {
            // 簡易と拡張が一致する（絶対値: 無ければ `42P01`）。
            assert_eq!(got[i].0, got[i].1, "{label}: {st}");
            if !shadow {
                assert!(
                    got[i].0.as_ref().is_err_and(|e| e.starts_with("42P01")),
                    "{label}: {st}: {:?}",
                    got[i].0
                );
            }
        }
        let (ic, is, _g3) = mk("i", false);
        let kept = run(&ic, is, false);
        if shadow {
            // `s` に同名の表があれば、索引は表の解決に現れないので、索引が残っていても同じ表へ解決される。
            assert_eq!(kept, want, "{label}: intact");
        } else {
            for (i, st) in INDEX_NAME_STMTS.iter().enumerate() {
                assert!(
                    kept[i].0.as_ref().is_err_and(|e| e.starts_with("42809"))
                        && kept[i].0 == kept[i].1,
                    "{label}: intact: {st}: {:?}",
                    kept[i]
                );
            }
        }
    }
}
