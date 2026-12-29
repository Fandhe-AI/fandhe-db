//! [`ParsedSql::returns_rows`] の静的な分類が Describe の `Some`／`None` と一致すること（WIRE-11・Issue #4583）。

use super::recreated_table_identity_tests::{ctx, fx, Fx};
use super::{EngineCore, PreparedSql};
use crate::sql::mode::SessionState;
use crate::sql::transaction::SessionTransaction;

/// 権限を強制しない DDL 可のセッション。
fn session() -> SessionState {
    let mut s = SessionState::default();
    assert!(s.bind_resolution_tenant("tenant-a"));
    s.allow_ddl();
    s
}

fn run(core: &EngineCore, s: &mut SessionState, sql: &str) {
    core.execute_sql_in_session(&ctx(), s, sql)
        .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
}

fn world(label: &str) -> (Fx, SessionState) {
    let f = fx(label);
    let mut s = session();
    for sql in [
        "CREATE TABLE rr (id BIGINT PRIMARY KEY, n BIGINT)",
        "CREATE TABLE rr_src (id BIGINT PRIMARY KEY, n BIGINT)",
        "CREATE VIEW rr_v AS SELECT id, n FROM rr",
        "CREATE TEMP TABLE rr_tmp (id BIGINT PRIMARY KEY, n BIGINT)",
        "CREATE SEQUENCE rr_seq",
    ] {
        run(&f.core, &mut s, sql);
    }
    (f, s)
}

fn parse(f: &Fx, s: &SessionState, txn: &SessionTransaction<'_>, sql: &str) -> PreparedSql {
    f.core
        .parse_sql_prepared_with_declared_in_txn(s, txn, sql, &[])
        .unwrap_or_else(|e| panic!("parse {sql}: {e:?}"))
}

const ROWS: &[&str] = &[
    "SELECT n FROM rr",
    "SELECT n FROM rr WHERE n = $1",
    "SELECT count(*) FROM rr",
    "SELECT 1",
    "SELECT id FROM rr FOR UPDATE",
    "SELECT n FROM rr UNION SELECT n FROM rr_src",
    "SELECT a.n FROM rr a JOIN rr_src b ON a.id = b.id",
    "SELECT n FROM rr_tmp",
    "SELECT nextval('rr_seq')",
    "EXPLAIN SELECT n FROM rr",
    "EXPLAIN (FORMAT JSON) SELECT n FROM rr",
    "EXPLAIN (VERBOSE) SELECT n FROM rr",
    "EXPLAIN ANALYZE SELECT n FROM rr",
    "EXPLAIN INSERT INTO rr (id, n) VALUES (1, 1)",
    "EXPLAIN UPDATE rr SET n = 1 WHERE n = 1",
    "SHOW search_path",
    "SHOW TimeZone",
    "INSERT INTO rr (id, n) VALUES (1, 1) RETURNING n",
    "INSERT INTO rr (id, n) SELECT id, n FROM rr_src RETURNING n",
    "INSERT INTO rr_tmp (id, n) VALUES (1, 1) RETURNING n",
    "UPDATE rr SET n = $1 WHERE id = 1 RETURNING n",
    "UPDATE rr SET n = 1 WHERE n = 1 RETURNING n",
    "DELETE FROM rr WHERE id = 1 RETURNING n",
    "DELETE FROM rr WHERE n = $1 RETURNING n",
    "INSERT INTO rr_v (id, n) VALUES (1, 1) RETURNING n",
    "UPDATE rr_v SET n = 1 WHERE id = 1 RETURNING n",
    "DELETE FROM rr_v WHERE id = 1 RETURNING n",
    "UPDATE rr SET n = s.n FROM rr_src s WHERE rr.id = s.id RETURNING rr.n",
    "DELETE FROM rr USING rr_src s WHERE rr.id = s.id RETURNING rr.n",
    "MERGE INTO rr USING rr_src s ON rr.id = s.id WHEN MATCHED THEN DELETE RETURNING rr.n",
    "WITH d AS (DELETE FROM rr WHERE n = 1 RETURNING n) SELECT n FROM d",
    "FETCH 1 FROM rr_cur",
];

const NO_ROWS: &[&str] = &[
    "INSERT INTO rr (id, n) VALUES (1, 1)",
    "INSERT INTO rr (id, n) VALUES ($1, $2)",
    "INSERT INTO rr (id, n) SELECT id, n FROM rr_src",
    "INSERT INTO rr_tmp (id, n) VALUES (1, 1)",
    "UPDATE rr SET n = 1 WHERE id = 1",
    "UPDATE rr SET n = 1 WHERE n = $1",
    "DELETE FROM rr WHERE id = 1",
    "DELETE FROM rr WHERE n = $1",
    "INSERT INTO rr_v (id, n) VALUES (1, 1)",
    "UPDATE rr_v SET n = 1 WHERE id = 1",
    "DELETE FROM rr_v WHERE id = 1",
    "UPDATE rr SET n = s.n FROM rr_src s WHERE rr.id = s.id",
    "DELETE FROM rr USING rr_src s WHERE rr.id = s.id",
    "MERGE INTO rr USING rr_src s ON rr.id = s.id WHEN MATCHED THEN DELETE",
    "TRUNCATE TABLE rr USING OPERATION_ID 'op-4583'",
    "SET search_path TO public",
    "SET search_mode = 'exact'",
    "RESET ALL",
    "BEGIN",
    "COMMIT",
    "ROLLBACK",
    "SAVEPOINT sp",
    "CREATE TABLE rr_new (a BIGINT)",
    "CREATE TEMP TABLE rr_tmp2 (a BIGINT)",
    "DROP TABLE rr",
    "ALTER TABLE rr ADD COLUMN extra TEXT",
    "CREATE VIEW rr_v2 AS SELECT n FROM rr",
    "DECLARE c CURSOR FOR SELECT n FROM rr",
    "MOVE 1 IN rr_cur",
    "CLOSE rr_cur",
    "CLOSE ALL",
    "DEALLOCATE ALL",
    "DISCARD ALL",
];

#[test]
fn returns_rows_agrees_with_describe() {
    let (f, mut s) = world("returns-rows-agree");
    let mut txn = f.core.new_session_transaction();
    for sql in [
        "BEGIN",
        "DECLARE rr_cur CURSOR FOR SELECT n FROM rr ORDER BY id",
    ] {
        f.core
            .execute_sql_in_txn(&ctx(), &mut s, &mut txn, sql)
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    }
    for (expected, sqls) in [(true, ROWS), (false, NO_ROWS)] {
        for sql in sqls {
            let prepared = parse(&f, &s, &txn, sql);
            let columns = f
                .core
                .describe_prepared_in_txn(&s, &txn, &prepared)
                .unwrap_or_else(|e| panic!("describe {sql}: {e:?}"));
            assert_eq!(columns.is_some(), expected, "describe {sql}");
            assert_eq!(prepared.returns_rows(), expected, "returns_rows {sql}");
        }
    }
}

/// 列の導出が失敗する文も、分類は導出に依らない。
#[test]
fn returns_rows_does_not_depend_on_column_derivation() {
    let (f, s) = world("returns-rows-undefined");
    let txn = f.core.new_session_transaction();
    let prepared = parse(&f, &s, &txn, "SELECT nope FROM rr");
    assert!(f
        .core
        .describe_prepared_in_txn(&s, &txn, &prepared)
        .is_err());
    assert!(prepared.returns_rows());
}
