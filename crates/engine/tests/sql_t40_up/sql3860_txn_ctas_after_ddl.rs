//! DDL を積んだ後の明示 Tx の `CREATE TABLE ... AS`（SQL-52・SQL-80 のポインタ、Issue #3860。
//! 設計記録: `docs/design/explicit-transaction.md`「#3860 の実装記録」）の結合テスト。
//!
//! 出力列の導出・ENUM の解決・内側の評価・名前の確認が共有 write txn を読むため、同じ Tx で作った表・足した列を
//! 内側が読める。結果（作る表の列定義・行・応答の行数）は、DDL を autocommit で先に確定させた世界（オラクル）と
//! 一致する。消した表・列は同じ SQLSTATE になり、権限・SCHEMA・名前が消える DDL の後は従来どおり固定文言の `0A000`。

use engine::core::EngineCore;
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

const AFTER_DDL: &str = "this statement is not supported after DDL inside a transaction block yet";

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn ddl_session() -> SessionState {
    let mut s = SessionState::default();
    s.allow_ddl();
    s
}

fn world(label: &str) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(label);
    let storage = Storage::open(&path).expect("open storage");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider))
        .with_write_lock_wait(std::time::Duration::from_millis(150));
    auto_ok(
        &core,
        "alice",
        "CREATE TABLE src (id BIGINT PRIMARY KEY, a INTEGER, t TEXT)",
    );
    for (tenant, rows) in [
        ("alice", "(1, 10, 'a1'), (2, 20, 'a2')"),
        ("bob", "(3, 30, 'b1')"),
        ("carol", "(4, 40, 'c1'), (5, 50, 'c2'), (6, 60, 'c3')"),
    ] {
        auto_ok(
            &core,
            tenant,
            &format!("INSERT INTO src (id, a, t) VALUES {rows} USING OPERATION_ID 'seed-{tenant}'"),
        );
    }
    (core, CleanupGuard(path))
}

fn auto(core: &EngineCore, tenant: &str, sql: &str) -> Result<SqlOutcome, SqlSurfaceError> {
    core.execute_sql_in_session(&ctx(tenant), &mut ddl_session(), sql)
}

fn auto_ok(core: &EngineCore, tenant: &str, sql: &str) -> SqlOutcome {
    auto(core, tenant, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"))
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

fn rows_of(o: &SqlOutcome) -> Option<u64> {
    match o {
        SqlOutcome::CreateTableAs(c) => c.rows(),
        other => panic!("expected CreateTableAs, got {other:?}"),
    }
}

/// 表の全行と列名・型の文字列表現（オラクルとの比較用）。
fn dump(core: &EngineCore, tenant: &str, table: &str) -> String {
    match auto(core, tenant, &format!("SELECT * FROM {table} ORDER BY 1")) {
        Ok(SqlOutcome::Query(r)) => {
            let cells: Vec<String> = r
                .rows
                .iter()
                .map(|row| {
                    row.cells
                        .iter()
                        .map(|c| format!("{c:?}"))
                        .collect::<Vec<_>>()
                        .join(",")
                })
                .collect();
            format!("{:?}|{}", r.columns, cells.join(";"))
        }
        other => panic!("unexpected {other:?}"),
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

/// 世界 A（DDL を autocommit で確定 → CTAS を autocommit）と世界 B（同じ列を 1 つの Tx）の結果を比べる。
fn assert_matches_oracle(label: &str, ddls: &[&str], ctas: &str) {
    let (oracle, _g1) = world(&format!("{label}-a"));
    for d in ddls {
        auto_ok(&oracle, "alice", d);
    }
    let want_rows = rows_of(&auto_ok(&oracle, "alice", ctas));
    let (core, _g2) = world(&format!("{label}-b"));
    let mut s = ddl_session();
    let mut t = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut t, "BEGIN");
    for d in ddls {
        tx_ok(&core, "alice", &mut s, &mut t, d);
    }
    let got_rows = rows_of(&tx_ok(&core, "alice", &mut s, &mut t, ctas));
    assert_eq!(got_rows, want_rows, "{label}: tag rows");
    tx_ok(&core, "alice", &mut s, &mut t, "COMMIT");
    assert_eq!(
        dump(&core, "alice", "dst"),
        dump(&oracle, "alice", "dst"),
        "{label}"
    );
}

#[test]
fn matches_the_autocommit_oracle_after_each_kind_of_ddl() {
    assert_matches_oracle(
        "sql3860-new-table",
        &[
            "CREATE TABLE fresh (id BIGINT PRIMARY KEY, n INTEGER)",
            "INSERT INTO fresh (id, n) VALUES (7, 70), (8, 80)",
        ],
        "CREATE TABLE dst AS SELECT id, n FROM fresh",
    );
    assert_matches_oracle(
        "sql3860-add-column",
        &[
            "ALTER TABLE src ADD COLUMN extra INTEGER DEFAULT 5",
            "UPDATE src SET extra = a + 1",
        ],
        "CREATE TABLE dst AS SELECT id, extra FROM src",
    );
    assert_matches_oracle(
        "sql3860-enum",
        &[
            "CREATE TYPE mood AS ENUM ('happy', 'sad')",
            "CREATE TABLE feel (id BIGINT PRIMARY KEY, m mood)",
            "INSERT INTO feel (id, m) VALUES (1, 'happy')",
        ],
        "CREATE TABLE dst AS SELECT id, m FROM feel",
    );
    assert_matches_oracle(
        "sql3860-index",
        &["CREATE INDEX src_a ON src (a)"],
        "CREATE TABLE dst AS SELECT id, a FROM src WHERE a > 10",
    );
    assert_matches_oracle(
        "sql3860-ctas-chain",
        &["CREATE TABLE first_t AS SELECT id, a FROM src"],
        "CREATE TABLE dst AS SELECT id, a FROM first_t",
    );
    assert_matches_oracle(
        "sql3860-aggregate",
        &["CREATE TABLE fresh (id BIGINT PRIMARY KEY, n INTEGER)"],
        "CREATE TABLE dst AS SELECT COUNT(*) AS c FROM src",
    );
}

#[test]
fn vanished_relations_and_columns_match_the_oracle_sqlstate() {
    for (ddl, ctas) in [
        ("DROP TABLE src", "CREATE TABLE dst AS SELECT id FROM src"),
        (
            "ALTER TABLE src DROP COLUMN a",
            "CREATE TABLE dst AS SELECT a FROM src",
        ),
    ] {
        let (oracle, _g1) = world("sql3860-gone-a");
        auto_ok(&oracle, "alice", ddl);
        let want = auto(&oracle, "alice", ctas)
            .unwrap_err()
            .wire_code()
            .to_string();
        let (core, _g2) = world("sql3860-gone-b");
        let mut s = ddl_session();
        let mut t = core.new_session_transaction();
        tx_ok(&core, "alice", &mut s, &mut t, "BEGIN");
        tx_ok(&core, "alice", &mut s, &mut t, ddl);
        let got = tx(&core, "alice", &mut s, &mut t, ctas)
            .unwrap_err()
            .wire_code()
            .to_string();
        assert_eq!(got, want, "{ddl}");
        assert_eq!(t.status(), TransactionStatus::Failed);
        tx_ok(&core, "alice", &mut s, &mut t, "ROLLBACK");
        assert_eq!(count(&core, "alice", "dst"), Err("42P01".to_string()));
    }
}

#[test]
fn name_checks_follow_the_write_txn() {
    let (core, _g) = world("sql3860-names");
    let mut s = ddl_session();
    let mut t = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut t, "BEGIN");
    tx_ok(
        &core,
        "alice",
        &mut s,
        &mut t,
        "CREATE TABLE mine (n INTEGER)",
    );
    let err = tx(
        &core,
        "alice",
        &mut s,
        &mut t,
        "CREATE TABLE mine AS SELECT id FROM src",
    )
    .unwrap_err();
    assert_eq!(err.wire_code(), "42P07");
    tx_ok(&core, "alice", &mut s, &mut t, "ROLLBACK");
}

/// 同じ Tx で DROP した名前の再作成は成功し、以降の読み取りも受理する（Issue #4335）。
#[test]
fn recreating_a_dropped_name_keeps_reads_open() {
    let (core, _g) = world("sql3860-recreate");
    auto_ok(&core, "alice", "CREATE TABLE gone_t (n INTEGER)");
    let mut s = ddl_session();
    let mut t = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut t, "BEGIN");
    tx_ok(&core, "alice", &mut s, &mut t, "DROP TABLE gone_t");
    let out = tx_ok(
        &core,
        "alice",
        &mut s,
        &mut t,
        "CREATE TABLE gone_t AS SELECT id FROM src",
    );
    assert_eq!(rows_of(&out), Some(2));
    match tx_ok(&core, "alice", &mut s, &mut t, "SELECT id FROM gone_t") {
        SqlOutcome::Query(q) => assert_eq!(q.rows.len(), 2),
        other => panic!("{other:?}"),
    }
    tx_ok(&core, "alice", &mut s, &mut t, "ROLLBACK");
}

/// 結線済みの RENAME TO の後の CTAS は受理し、新名を読む（旧名は `42P01`）。
#[test]
fn ctas_after_rename_is_accepted_and_reads_the_new_name() {
    let (core, _g) = world("sql3860-renamed");
    let mut s = ddl_session();
    let mut t = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut t, "BEGIN");
    tx_ok(
        &core,
        "alice",
        &mut s,
        &mut t,
        "ALTER TABLE src RENAME TO src2",
    );
    let out = tx_ok(
        &core,
        "alice",
        &mut s,
        &mut t,
        "CREATE TABLE dst AS SELECT id FROM src2",
    );
    assert_eq!(rows_of(&out), Some(2));
    tx_ok(&core, "alice", &mut s, &mut t, "ROLLBACK");
    assert_eq!(count(&core, "alice", "dst"), Err("42P01".to_string()));
}

/// 改名先が確定済みの名前（`removed`）の後は従来どおり固定文言の `0A000`（表も行も残らない）。
#[test]
// intentional: docs/design/explicit-transaction.md
fn ctas_after_removed_ddl_is_rejected_with_the_fixed_message() {
    let (core, _g) = world("sql3860-removed");
    let mut s = ddl_session();
    let mut t = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut t, "BEGIN");
    tx_ok(
        &core,
        "alice",
        &mut s,
        &mut t,
        "ALTER TABLE src RENAME TO src2",
    );
    tx_ok(
        &core,
        "alice",
        &mut s,
        &mut t,
        "ALTER TABLE src2 RENAME TO src",
    );
    let err = tx(
        &core,
        "alice",
        &mut s,
        &mut t,
        "CREATE TABLE dst AS SELECT id FROM src",
    )
    .unwrap_err();
    assert_eq!(err.wire_code(), "0A000");
    assert!(err.to_string().contains(AFTER_DDL), "{err}");
    tx_ok(&core, "alice", &mut s, &mut t, "ROLLBACK");
    assert_eq!(count(&core, "alice", "dst"), Err("42P01".to_string()));
}

/// 空の SCHEMA を足しただけの Tx（`schema_added` のみ）の CTAS は受理し、SCHEMA を改名した後は固定文言の `0A000`（意図的な拒否）。
#[test]
// intentional: docs/design/explicit-transaction.md
fn ctas_after_create_schema_is_accepted_and_after_rename_is_rejected() {
    let (core, _g) = world("sql3860-schema");
    let mut s = ddl_session();
    let mut t = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut t, "BEGIN");
    tx_ok(&core, "alice", &mut s, &mut t, "CREATE SCHEMA s");
    tx_ok(
        &core,
        "alice",
        &mut s,
        &mut t,
        "CREATE TABLE dst0 AS SELECT id FROM src",
    );
    tx_ok(
        &core,
        "alice",
        &mut s,
        &mut t,
        "ALTER SCHEMA s RENAME TO s2",
    );
    let err = tx(
        &core,
        "alice",
        &mut s,
        &mut t,
        "CREATE TABLE dst AS SELECT id FROM src",
    )
    .unwrap_err();
    assert_eq!(err.wire_code(), "0A000");
    assert!(err.to_string().contains("SCHEMA DDL"), "{err}");
    tx_ok(&core, "alice", &mut s, &mut t, "ROLLBACK");
}

/// ルーチンを呼ぶ定数 SELECT を内側にした CTAS は、DDL を積んだ Tx では拒否する（#3854 の決定に沿う意図的な拒否）。
#[test]
// intentional: docs/design/explicit-transaction.md
fn routine_calling_const_select_is_rejected_after_ddl() {
    let (core, _g) = world("sql3860-routine");
    // ルーチンは作ったセッションの登録簿に載るため、同じセッションで作る。
    let mut s = ddl_session();
    core.execute_sql_in_session(
        &ctx("alice"),
        &mut s,
        "CREATE FUNCTION fone() RETURNS int LANGUAGE sql AS $$ SELECT 1 $$",
    )
    .expect("create function");
    let mut t = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut t, "BEGIN");
    tx_ok(
        &core,
        "alice",
        &mut s,
        &mut t,
        "CREATE TABLE early (n INTEGER)",
    );
    let err = tx(
        &core,
        "alice",
        &mut s,
        &mut t,
        "CREATE TABLE dst AS SELECT fone() AS x",
    )
    .unwrap_err();
    assert_eq!(err.wire_code(), "0A000");
    assert!(err.to_string().contains(AFTER_DDL), "{err}");
    assert_eq!(t.status(), TransactionStatus::Failed);
    tx_ok(&core, "alice", &mut s, &mut t, "ROLLBACK");
    assert_eq!(count(&core, "alice", "dst"), Err("42P01".to_string()));
}

#[test]
fn commit_rollback_and_savepoint_behave_atomically() {
    let (core, _g) = world("sql3860-atomic");
    let mut s = ddl_session();
    let mut t = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut t, "BEGIN");
    tx_ok(
        &core,
        "alice",
        &mut s,
        &mut t,
        "CREATE TABLE early (n INTEGER)",
    );
    tx_ok(&core, "alice", &mut s, &mut t, "SAVEPOINT sp");
    tx_ok(
        &core,
        "alice",
        &mut s,
        &mut t,
        "CREATE TABLE dst AS SELECT id FROM src",
    );
    tx_ok(&core, "alice", &mut s, &mut t, "ROLLBACK TO sp");
    tx_ok(
        &core,
        "alice",
        &mut s,
        &mut t,
        "CREATE TABLE dst2 AS SELECT id FROM src",
    );
    tx_ok(&core, "alice", &mut s, &mut t, "COMMIT");
    assert_eq!(count(&core, "alice", "early"), Ok(0));
    assert_eq!(count(&core, "alice", "dst"), Err("42P01".to_string()));
    assert_eq!(count(&core, "alice", "dst2"), Ok(2));

    let mut t = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut t, "BEGIN");
    tx_ok(
        &core,
        "alice",
        &mut s,
        &mut t,
        "CREATE TABLE early2 (n INTEGER)",
    );
    tx_ok(
        &core,
        "alice",
        &mut s,
        &mut t,
        "CREATE TABLE dst3 AS SELECT id FROM src",
    );
    tx_ok(&core, "alice", &mut s, &mut t, "ROLLBACK");
    assert_eq!(count(&core, "alice", "dst3"), Err("42P01".to_string()));
    assert_eq!(count(&core, "alice", "early2"), Err("42P01".to_string()));
}

/// 3 テナント: 他テナントの行・COMMIT 前の表が作る表・件数・エラーに現れない。ROLLBACK 後に同名の表を作っても漏れない。
#[test]
fn tenants_do_not_cross_and_rollback_does_not_leak() {
    let (core, _g) = world("sql3860-tenants");
    for (tenant, want) in [("alice", 2), ("bob", 1), ("carol", 3)] {
        let mut s = ddl_session();
        let mut t = core.new_session_transaction();
        tx_ok(&core, tenant, &mut s, &mut t, "BEGIN");
        tx_ok(
            &core,
            tenant,
            &mut s,
            &mut t,
            "CREATE TABLE early (n INTEGER)",
        );
        let out = tx_ok(
            &core,
            tenant,
            &mut s,
            &mut t,
            "CREATE TABLE dst AS SELECT id FROM src",
        );
        assert_eq!(rows_of(&out), Some(want), "{tenant}");
        // COMMIT 前の表は他セッションからは一度も作られていない名前と同じ。
        assert_eq!(count(&core, "bob", "dst"), Err("42P01".to_string()));
        tx_ok(&core, tenant, &mut s, &mut t, "ROLLBACK");
    }
    assert_eq!(count(&core, "alice", "dst"), Err("42P01".to_string()));
    auto_ok(&core, "carol", "CREATE TABLE dst (id BIGINT PRIMARY KEY)");
    assert_eq!(count(&core, "carol", "dst"), Ok(0));
    assert_eq!(count(&core, "alice", "early"), Err("42P01".to_string()));
}
