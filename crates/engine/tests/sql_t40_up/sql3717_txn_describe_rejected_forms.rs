//! DDL を積んだ明示 Tx で、`MERGE`・`UPDATE ... FROM`・`DELETE ... USING`・データ変更 CTE の Describe が
//! Execute と同じ固定文言の `0A000` になること（Issue #3717。SQL-80 のポインタ。設計記録:
//! `docs/design/explicit-transaction.md` V7・#3717 の実装記録）を、拡張クエリの各入口（Describe(S)・Bind 側の
//! Describe・Execute）ごとに固定する結合テスト。簡易クエリの Execute をオラクルにする。
//!
//! `UPDATE ... FROM`（実表のみ）は Issue #3718 で簡易クエリを、Issue #3827 で拡張クエリの各入口も受理した。
//! `MERGE`（実表のみ）も Issue #3829 で、`DELETE ... USING`（実表のみ）も Issue #3828 で拡張クエリの各入口を受理した（`MERGE` の Describe は共有 write txn から束縛する）。データ変更 CTE も Issue #3969 で拡張クエリの各入口を受理した（Describe は共有 write txn から導く）。
//! DDL を積んでいない Tx・autocommit の Describe は従来どおり列を公告する。

use std::sync::Arc;

use engine::core::{EngineCore, PreparedSql};
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::mode::SessionState;
use engine::sql::transaction::SessionTransaction;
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

fn session_for(tenant: &str) -> SessionState {
    let mut session = SessionState::default();
    session.allow_ddl();
    assert!(session.bind_resolution_tenant(tenant));
    session
}

fn simple<'a>(
    core: &'a EngineCore,
    tenant: &str,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> Result<SqlOutcome, SqlSurfaceError> {
    let mut last = None;
    for part in sql.split(" ;; ") {
        let r = core.execute_sql_in_txn(&ctx(tenant), session, txn, part);
        let failed = r.is_err();
        last = Some(r);
        if failed {
            break;
        }
    }
    last.expect("non-empty sql")
}

fn simple_ok<'a>(
    core: &'a EngineCore,
    tenant: &str,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) {
    simple(core, tenant, session, txn, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
}

/// 表 `t`・`u`・`x` と SEQUENCE `q` を commit 済みにする下ごしらえ。
fn setup(core: &EngineCore, tenant: &str) {
    let mut session = session_for(tenant);
    let mut txn = core.new_session_transaction();
    for sql in [
        "BEGIN",
        "CREATE TABLE t (id BIGINT PRIMARY KEY, body TEXT)",
        "CREATE TABLE u (id BIGINT PRIMARY KEY, body TEXT)",
        "CREATE TABLE x (id BIGINT PRIMARY KEY, w INTEGER)",
        "CREATE SEQUENCE q",
        "COMMIT",
    ] {
        simple_ok(core, tenant, &mut session, &mut txn, sql);
    }
}

/// 4 形 × `RETURNING` あり・なし（データ変更 CTE は主クエリが結果列を決める）。
const FORMS: &[&str] = &[
    "MERGE INTO t USING u ON t.id = u.id WHEN MATCHED THEN UPDATE SET body = u.body",
    "MERGE INTO t USING u ON t.id = u.id WHEN MATCHED THEN UPDATE SET body = u.body RETURNING t.id, t.body",
    "UPDATE t SET body = u.body FROM u WHERE t.id = u.id",
    "UPDATE t SET body = u.body FROM u WHERE t.id = u.id RETURNING t.id",
    "DELETE FROM t USING u WHERE t.id = u.id",
    "DELETE FROM t USING u WHERE t.id = u.id RETURNING t.id",
    "WITH d AS (DELETE FROM t WHERE id >= 1 AND id <= 1 RETURNING id) SELECT id FROM d",
    "WITH d AS (INSERT INTO t (id, body) VALUES (9, 'x') RETURNING id) SELECT id FROM d",
];

/// `$n` を含む形（Describe(S) が束縛前の準備済み文を引く入口を通す）。
const PARAM_FORMS: &[&str] = &[
    "MERGE INTO t USING u ON t.id = u.id WHEN MATCHED THEN UPDATE SET extra = $1 RETURNING t.id",
    "UPDATE t SET body = $1 FROM u WHERE t.id = u.id RETURNING t.id",
    "DELETE FROM t USING u WHERE t.id = u.id AND t.body = $1 RETURNING t.id",
];

const GENERIC: &str = "not supported inside an explicit transaction: this statement is not supported after DDL inside a transaction block yet";
const SCHEMA_MSG: &str =
    "not supported inside an explicit transaction: this statement is not supported after SCHEMA DDL inside a transaction block yet";

/// (DDL, 期待する固定文言)。文言は DDL の種類だけで決まる。
const DDLS: &[(&str, &str)] = &[
    ("ALTER TABLE t ADD COLUMN extra TEXT", GENERIC),
    ("CREATE TABLE n (id BIGINT PRIMARY KEY)", GENERIC),
    ("DROP TABLE x", GENERIC),
    ("CREATE SCHEMA s1", SCHEMA_MSG),
    ("CREATE SCHEMA s2 CREATE TABLE s2t (k INTEGER)", SCHEMA_MSG),
    (
        "ALTER TABLE x RENAME TO x_rn ;; ALTER TABLE x_rn RENAME TO x",
        GENERIC,
    ),
];

type Coded = Result<(), (&'static str, String)>;

/// 簡易クエリだけでなく拡張クエリも受理する形（`UPDATE ... FROM`〔Issue #3718〕・`DELETE ... USING`〔Issue #3735〕・
/// `MERGE`〔Issue #3736〕）か。データ変更 CTE は含まない（[`is_data_modifying_cte`]）。
fn is_update_from(sql: &str) -> bool {
    (sql.starts_with("UPDATE ") && sql.contains(" FROM "))
        || (sql.starts_with("DELETE FROM ") && sql.contains(" USING ") && !sql.starts_with("WITH"))
        || sql.starts_with("MERGE INTO ")
}

/// データ変更 CTE（簡易クエリは Issue #3967、拡張クエリは Issue #3969 で受理）。
fn is_data_modifying_cte(sql: &str) -> bool {
    sql.starts_with("WITH ")
}

/// 簡易クエリの Execute が受理される組か（Issue #3718・#3967）。`UPDATE ... FROM` とデータ変更 CTE は、SCHEMA の DDL
/// （`SCHEMA_MSG`）と名前が戻る DDL（`RENAME TO` の往復。`removed`）を除き受理する。
fn simple_accepts(ddl: &str, sql: &str) -> bool {
    if ddl == "CREATE SCHEMA s1" {
        // Issue #4035・#4036: 空の SCHEMA だけを足した Tx は結合 DML とデータ変更 CTE を受理する。
        return is_update_from(sql) || is_data_modifying_cte(sql);
    }
    (is_update_from(sql) || is_data_modifying_cte(sql))
        && !(ddl.starts_with("CREATE SCHEMA") || ddl.contains("RENAME TO"))
}

/// 拡張クエリも受理する形か（`UPDATE ... FROM` は Issue #3827、`DELETE ... USING` は Issue #3828、`MERGE` は Issue #3829、
/// データ変更 CTE は Issue #3969。形ごとに 1 行で足す）。
fn extended_accepts(sql: &str) -> bool {
    is_update_from(sql) || is_data_modifying_cte(sql)
}

/// 簡易クエリの結果（オラクル）を検査し、拡張クエリの各入口が返すべき結果を返す。簡易クエリが受理される組
/// （[`simple_accepts`]）のうち拡張クエリも受理する形（[`extended_accepts`]）は `Ok`、残りは固定文言の `0A000`、
/// それ以外は簡易クエリと同じ結果。
fn extended_expectation(ddl: &str, sql: &str, oracle: &Coded, message: &str) -> Coded {
    if simple_accepts(ddl, sql) {
        assert_eq!(oracle, &Ok(()), "{ddl} / {sql}: simple query is accepted");
        if extended_accepts(sql) {
            Ok(())
        } else {
            Err(("0A000", GENERIC.to_string()))
        }
    } else {
        let (c, m) = oracle.clone().expect_err(&format!("{ddl} / {sql}"));
        assert_eq!(c, "0A000", "{ddl} / {sql}");
        assert_eq!(m.as_str(), message, "{ddl} / {sql}");
        oracle.clone()
    }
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

fn coded<T>(r: Result<T, SqlSurfaceError>) -> Coded {
    r.map(|_| ()).map_err(|e| (e.wire_code(), e.to_string()))
}

/// 拡張クエリの各入口の結果。順は (Describe(S), Bind 側の Describe, Execute)。
/// Bind 側の Describe と Execute は `$n` を含まない文だけ（束縛値が要るため）。
fn extended_results<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    prepared: &Arc<PreparedSql>,
) -> Vec<Coded> {
    let mut out = vec![coded(core.describe_prepared_in_txn(session, txn, prepared))];
    if prepared.param_count() == 0 {
        match core.refresh_prepared_in_txn(session, txn, prepared) {
            Err(e) => out.push(coded::<()>(Err(e))),
            Ok(r) => match core.bind_refreshed_in_txn(session, txn, &r, &[]) {
                Err(e) => out.push(coded::<()>(Err(e))),
                Ok(parsed) => {
                    out.push(coded(core.describe_parsed_in_txn(session, txn, &parsed)));
                    out.push(coded(core.execute_prepared_in_txn(
                        &ctx("alice"),
                        session,
                        txn,
                        &r,
                        &parsed,
                    )));
                }
            },
        }
    }
    out
}

// intentional: docs/design/explicit-transaction.md
#[test]
fn describe_is_rejected_like_execute_after_every_ddl_kind() {
    for (ddl, message) in DDLS {
        for sql in FORMS {
            let (core, _g) = new_core("sql3717-matrix");
            setup(&core, "alice");
            // オラクル: 簡易クエリの Execute。
            let oracle = {
                let mut s = session_for("alice");
                let mut t = core.new_session_transaction();
                simple_ok(&core, "alice", &mut s, &mut t, "BEGIN");
                simple_ok(&core, "alice", &mut s, &mut t, ddl);
                coded(simple(&core, "alice", &mut s, &mut t, sql))
            };
            let expected = extended_expectation(ddl, sql, &oracle, message);
            // 拡張クエリ: DDL の後に Parse した文（版が現在と一致する）。
            let mut s = session_for("alice");
            let mut t = core.new_session_transaction();
            simple_ok(&core, "alice", &mut s, &mut t, "BEGIN");
            simple_ok(&core, "alice", &mut s, &mut t, ddl);
            match parse(&core, &s, &t, sql) {
                Ok(prepared) => {
                    let results = extended_results(&core, &mut s, &mut t, &prepared);
                    assert!(!results.is_empty(), "{ddl} / {sql} (Parse after DDL)");
                    for r in results {
                        assert_eq!(r, expected, "{ddl} / {sql} (Parse after DDL)");
                    }
                }
                // Parse 自体が拒否される場合も、期待と同じ SQLSTATE・文言であること。
                Err(e) => assert_eq!(
                    coded::<()>(Err(e)),
                    expected,
                    "{ddl} / {sql} (Parse after DDL rejected)"
                ),
            }
            // 受理された Execute が書き込み Tx を保持したままにしない（次の Tx が write lock を取れるよう終える）。
            let _ = simple(&core, "alice", &mut s, &mut t, "ROLLBACK");
            drop(t);
            // 拡張クエリ: DDL の前に Parse した文（版が古い）。
            let mut s = session_for("alice");
            let mut t = core.new_session_transaction();
            simple_ok(&core, "alice", &mut s, &mut t, "BEGIN");
            let prepared = parse(&core, &s, &t, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
            simple_ok(&core, "alice", &mut s, &mut t, ddl);
            for r in extended_results(&core, &mut s, &mut t, &prepared) {
                assert_eq!(r, expected, "{ddl} / {sql} (Parse before DDL)");
            }
        }
    }
}

// Issue #3827・#3828: `$n` つきの `UPDATE ... FROM`・`DELETE ... USING` は Describe(S) も受理する。
#[test]
fn describe_of_param_forms_is_accepted_after_ddl() {
    for sql in PARAM_FORMS {
        let (core, _g) = new_core("sql3717-param");
        setup(&core, "alice");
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
        let prepared = parse(&core, &s, &t, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        let r = coded(core.describe_prepared_in_txn(&s, &t, &prepared));
        assert!(extended_accepts(sql), "{sql}");
        assert_eq!(r, Ok(()), "{sql}");
    }
}

/// 同じ Tx で足した列・作った表を参照する形（確定済みカタログでは引けない名前を含む）。
/// (DDL, 文)。`UPDATE ... FROM`・`DELETE ... USING`・`MERGE`・データ変更 CTE は拡張クエリの全入口も受理する
/// （Issue #3718・#3967・#3969。Describe は共有 write txn から導く）。
const TX_LOCAL_FORMS: &[(&str, &str)] = &[
    (
        "ALTER TABLE t ADD COLUMN extra TEXT",
        "UPDATE t SET extra = u.body FROM u WHERE t.id = u.id RETURNING t.extra",
    ),
    (
        "ALTER TABLE t ADD COLUMN extra TEXT",
        "DELETE FROM t USING u WHERE t.id = u.id RETURNING t.extra",
    ),
    (
        "ALTER TABLE t ADD COLUMN extra TEXT",
        "MERGE INTO t USING u ON t.id = u.id WHEN MATCHED THEN UPDATE SET extra = u.body RETURNING t.extra",
    ),
    (
        "ALTER TABLE t ADD COLUMN extra TEXT",
        "WITH d AS (UPDATE t SET extra = 'x' WHERE id >= 1 AND id <= 1 RETURNING extra) SELECT extra FROM d",
    ),
    (
        "CREATE TABLE n (id BIGINT PRIMARY KEY, body TEXT)",
        "UPDATE n SET body = u.body FROM u WHERE n.id = u.id RETURNING n.body",
    ),
    (
        "CREATE TABLE n (id BIGINT PRIMARY KEY, body TEXT)",
        "UPDATE t SET body = n.body FROM n WHERE t.id = n.id RETURNING t.id",
    ),
    (
        "CREATE TABLE n (id BIGINT PRIMARY KEY, body TEXT)",
        "DELETE FROM n USING u WHERE n.id = u.id RETURNING n.id",
    ),
    (
        "CREATE TABLE n (id BIGINT PRIMARY KEY, body TEXT)",
        "DELETE FROM t USING n WHERE t.id = n.id RETURNING t.id",
    ),
    (
        "CREATE TABLE n (id BIGINT PRIMARY KEY, body TEXT)",
        "MERGE INTO n USING u ON n.id = u.id WHEN MATCHED THEN UPDATE SET body = u.body RETURNING n.id",
    ),
    (
        "CREATE TABLE n (id BIGINT PRIMARY KEY, body TEXT)",
        "MERGE INTO t USING n ON t.id = n.id WHEN MATCHED THEN UPDATE SET body = n.body RETURNING t.id",
    ),
    (
        "CREATE TABLE n (id BIGINT PRIMARY KEY, body TEXT)",
        "WITH d AS (DELETE FROM n WHERE id >= 1 AND id <= 1 RETURNING id) SELECT id FROM d",
    ),
    (
        "CREATE TABLE n (id BIGINT PRIMARY KEY, body TEXT)",
        "WITH d AS (UPDATE t SET body = 'y' WHERE id IN (SELECT id FROM n) RETURNING id) SELECT id FROM d",
    ),
];

#[test]
fn describe_matches_execute_for_forms_using_tx_local_columns_and_tables() {
    for (ddl, sql) in TX_LOCAL_FORMS {
        let (core, _g) = new_core("sql3717-txlocal");
        setup(&core, "alice");
        let oracle = {
            let mut s = session_for("alice");
            let mut t = core.new_session_transaction();
            simple_ok(&core, "alice", &mut s, &mut t, "BEGIN");
            simple_ok(&core, "alice", &mut s, &mut t, ddl);
            coded(simple(&core, "alice", &mut s, &mut t, sql))
        };
        let expected = extended_expectation(ddl, sql, &oracle, GENERIC);
        let mut s = session_for("alice");
        let mut t = core.new_session_transaction();
        simple_ok(&core, "alice", &mut s, &mut t, "BEGIN");
        simple_ok(&core, "alice", &mut s, &mut t, ddl);
        match parse(&core, &s, &t, sql) {
            Ok(prepared) => {
                let results = extended_results(&core, &mut s, &mut t, &prepared);
                assert!(!results.is_empty(), "{ddl} / {sql}");
                for r in results {
                    assert_eq!(r, expected, "{ddl} / {sql}");
                }
            }
            Err(e) => assert_eq!(coded::<()>(Err(e)), expected, "{ddl} / {sql} (Parse)"),
        }
    }
}

#[test]
fn describe_is_unchanged_without_ddl() {
    for sql in FORMS {
        let (core, _g) = new_core("sql3717-control");
        setup(&core, "alice");
        let has_returning = sql.contains("RETURNING");
        let mut s = session_for("alice");
        let mut t = core.new_session_transaction();
        simple_ok(&core, "alice", &mut s, &mut t, "BEGIN");
        let prepared = parse(&core, &s, &t, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        let cols = core
            .describe_prepared_in_txn(&s, &t, &prepared)
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        assert_eq!(cols.is_some(), has_returning, "{sql}");
        // DDL ではない DML だけを積んだ Tx でも変わらない。
        simple_ok(
            &core,
            "alice",
            &mut s,
            &mut t,
            "INSERT INTO x (id) VALUES (100) USING OPERATION_ID 'op-3717-ctl'",
        );
        assert!(
            core.describe_prepared_in_txn(&s, &t, &prepared).is_ok(),
            "{sql}"
        );
    }
}

fn begin_ddl(core: &EngineCore) -> (SessionState, SessionTransaction<'_>) {
    let mut s = session_for("alice");
    let mut t = core.new_session_transaction();
    simple_ok(core, "alice", &mut s, &mut t, "BEGIN");
    simple_ok(
        core,
        "alice",
        &mut s,
        &mut t,
        "ALTER TABLE t ADD COLUMN extra TEXT",
    );
    (s, t)
}

#[test]
fn describe_does_not_leak_other_tenants() {
    let (core, _g) = new_core("sql3717-tenants");
    setup(&core, "alice");
    // bob・carol にだけある表（表名は DB 全体で一意）。
    for (tenant, table) in [("bob", "bob_only"), ("carol", "carol_only")] {
        let mut s = session_for(tenant);
        let mut t = core.new_session_transaction();
        for sql in [
            "BEGIN",
            &format!("CREATE TABLE {table} (id BIGINT PRIMARY KEY)"),
            &format!("INSERT INTO {table} (id) VALUES (777) USING OPERATION_ID 'op-3717-{tenant}'"),
            "COMMIT",
        ] {
            simple_ok(&core, tenant, &mut s, &mut t, sql);
        }
    }
    // データ変更 CTE（Issue #3967・#3969）: 他テナントの表を指しても簡易クエリも拡張クエリも受理され、他テナントの行は
    // 見えず 0 行・0 件で、Describe(S) は自テナントの列だけを返す。他テナントの行は変わらない。
    {
        let sql = "WITH d AS (DELETE FROM bob_only WHERE id >= 777 AND id <= 777 RETURNING id) SELECT id FROM d LIMIT 10";
        let (mut s1, mut t1) = begin_ddl(&core);
        let simple_out = simple(&core, "alice", &mut s1, &mut t1, sql).expect("simple accepts");
        let simple_dump = format!("{simple_out:?}");
        let _ = simple(&core, "alice", &mut s1, &mut t1, "ROLLBACK");
        let (mut s2, mut t2) = begin_ddl(&core);
        let prepared = parse(&core, &s2, &t2, sql).expect("parse");
        assert_eq!(
            coded(core.describe_prepared_in_txn(&s2, &t2, &prepared)),
            Ok(()),
            "{sql}"
        );
        let r = core
            .refresh_prepared_in_txn(&s2, &t2, &prepared)
            .expect("refresh");
        let parsed = core.bind_refreshed_in_txn(&s2, &t2, &r, &[]).expect("bind");
        let ext_out = core
            .execute_prepared_in_txn(&ctx("alice"), &mut s2, &mut t2, &r, &parsed)
            .expect("extended accepts");
        assert_eq!(format!("{ext_out:?}"), simple_dump, "{sql}");
        match ext_out {
            SqlOutcome::Query(q) => assert!(q.rows.is_empty(), "{sql}"),
            other => panic!("{sql}: {other:?}"),
        }
    }
    // 存在しない表を指すデータ変更 CTE: 拡張クエリが簡易クエリと同じ SQLSTATE・文言で、他テナントの名前を含まない。
    {
        let sql = "WITH d AS (DELETE FROM no_such_tbl WHERE id >= 1 AND id <= 1 RETURNING id) SELECT id FROM d LIMIT 10";
        let a = {
            let (mut s1, mut t1) = begin_ddl(&core);
            coded(simple(&core, "alice", &mut s1, &mut t1, sql))
        };
        let b = {
            let (s2, t2) = begin_ddl(&core);
            match parse(&core, &s2, &t2, sql) {
                Ok(prepared) => coded(core.describe_prepared_in_txn(&s2, &t2, &prepared)),
                Err(e) => coded::<()>(Err(e)),
            }
        };
        assert_eq!(a, b, "{sql}");
        let (_, msg) = a.unwrap_err();
        for needle in ["alice", "bob", "carol", "bob_only", "carol_only"] {
            assert!(!msg.contains(needle), "{msg}");
        }
    }
    // `DELETE ... USING`（Issue #3735・#3828）: `UPDATE ... FROM` と同じく簡易クエリも拡張クエリも受理され、他テナントの行は
    // 見えず 0 行・0 件で、他テナントの行は変わらない。Describe(S) は自テナントの列だけを返す。
    {
        let sql = "DELETE FROM bob_only USING u WHERE bob_only.id = u.id RETURNING bob_only.id";
        let (mut s1, mut t1) = begin_ddl(&core);
        match simple(&core, "alice", &mut s1, &mut t1, sql).expect("simple accepts") {
            SqlOutcome::Returning(r) => {
                assert_eq!(r.rows_affected, 0, "{sql}");
                assert!(r.result.rows.is_empty(), "{sql}");
            }
            other => panic!("{sql}: {other:?}"),
        }
        let _ = simple(&core, "alice", &mut s1, &mut t1, "ROLLBACK");
        let (mut s2, mut t2) = begin_ddl(&core);
        let prepared = parse(&core, &s2, &t2, sql).expect("parse");
        assert_eq!(
            coded(core.describe_prepared_in_txn(&s2, &t2, &prepared)),
            Ok(()),
            "{sql}"
        );
        let r = core
            .refresh_prepared_in_txn(&s2, &t2, &prepared)
            .expect("refresh");
        let parsed = core.bind_refreshed_in_txn(&s2, &t2, &r, &[]).expect("bind");
        match core
            .execute_prepared_in_txn(&ctx("alice"), &mut s2, &mut t2, &r, &parsed)
            .expect("extended accepts")
        {
            SqlOutcome::Returning(r) => {
                assert_eq!(r.rows_affected, 0, "{sql}");
                assert!(r.result.rows.is_empty(), "{sql}");
            }
            other => panic!("{sql}: {other:?}"),
        }
    }
    // `UPDATE ... FROM`（Issue #3718・#3827）: 簡易クエリも拡張クエリも受理され、他テナントの行は見えず 0 行・0 件で、
    // 他テナントの行は変わらない。Describe(S) は自テナントの列だけを返す。
    {
        let sql =
            "UPDATE bob_only SET id = 1 FROM u WHERE bob_only.id = u.id RETURNING bob_only.id";
        let (mut s1, mut t1) = begin_ddl(&core);
        match simple(&core, "alice", &mut s1, &mut t1, sql).expect("simple accepts") {
            SqlOutcome::Returning(r) => {
                assert_eq!(r.rows_affected, 0, "{sql}");
                assert!(r.result.rows.is_empty(), "{sql}");
            }
            other => panic!("{sql}: {other:?}"),
        }
        let _ = simple(&core, "alice", &mut s1, &mut t1, "ROLLBACK");
        let (mut s2, mut t2) = begin_ddl(&core);
        let prepared = parse(&core, &s2, &t2, sql).expect("parse");
        assert_eq!(
            coded(core.describe_prepared_in_txn(&s2, &t2, &prepared)),
            Ok(()),
            "{sql}"
        );
        // 拡張クエリの Bind・Execute も 0 件で、他テナントの行に触れない。
        let r = core
            .refresh_prepared_in_txn(&s2, &t2, &prepared)
            .expect("refresh");
        let parsed = core.bind_refreshed_in_txn(&s2, &t2, &r, &[]).expect("bind");
        match core
            .execute_prepared_in_txn(&ctx("alice"), &mut s2, &mut t2, &r, &parsed)
            .expect("extended accepts")
        {
            SqlOutcome::Returning(r) => {
                assert_eq!(r.rows_affected, 0, "{sql}");
                assert!(r.result.rows.is_empty(), "{sql}");
            }
            other => panic!("{sql}: {other:?}"),
        }
    }
    // 存在しない表: 簡易クエリの Execute と Describe(S) が同じ SQLSTATE・文言で、他テナントの名前を含まない。
    {
        let sql =
            "DELETE FROM no_such_tbl USING u WHERE no_such_tbl.id = u.id RETURNING no_such_tbl.id";
        let a = {
            let (mut s1, mut t1) = begin_ddl(&core);
            coded(simple(&core, "alice", &mut s1, &mut t1, sql))
        };
        let b = {
            let (s2, t2) = begin_ddl(&core);
            match parse(&core, &s2, &t2, sql) {
                Ok(prepared) => coded(core.describe_prepared_in_txn(&s2, &t2, &prepared)),
                Err(e) => coded::<()>(Err(e)),
            }
        };
        assert_eq!(a, b, "{sql}");
        let (_, msg) = a.unwrap_err();
        for needle in ["alice", "bob", "carol", "bob_only", "carol_only"] {
            assert!(!msg.contains(needle), "{msg}");
        }
    }
    // 拒否の後も bob・carol の確定済みの行は変わらない。
    for (tenant, table) in [("bob", "bob_only"), ("carol", "carol_only")] {
        let mut sx = session_for(tenant);
        match core
            .execute_sql_in_session(&ctx(tenant), &mut sx, &format!("SELECT id FROM {table}"))
            .expect("select")
        {
            SqlOutcome::Query(q) => {
                assert_eq!(q.rows.len(), 1, "{tenant}");
                assert!(
                    format!("{:?}", q.rows).contains("777"),
                    "{tenant}: row unchanged"
                );
            }
            other => panic!("{other:?}"),
        }
    }
}

/// 同じ Tx の DDL で参照先の表を消す・改名したあと、DDL 前に Parse した 4 形の再 Parse は `42P01` で失敗する。
/// このとき Describe(S)・Bind 側・簡易クエリの Execute・「同じ DDL を先に確定した世界」の Execute が
/// 全て同じ `42P01`（存在しない表。表名は自テナントの識別子のみ）で一致し、ゲートの `0A000` に化けないことを固定する
/// （再 Parse の失敗はゲートより前に返るが、Execute も同じ解決失敗を返すため食い違わない。Issue #3717）。
#[test]
fn describe_after_reparse_failure_matches_execute() {
    // (表を消す・改名する DDL, 文, 期待する表名)
    let cases: &[(&str, &str, &str)] = &[
        ("DROP TABLE u", FORMS[0], "u"),
        ("DROP TABLE u", FORMS[3], "u"),
        ("DROP TABLE u", FORMS[4], "u"),
        ("DROP TABLE t", FORMS[6], "t"),
        ("DROP TABLE t", FORMS[7], "t"),
        ("ALTER TABLE u RENAME TO u2", FORMS[2], "u"),
        ("ALTER TABLE u RENAME TO u2", FORMS[5], "u"),
    ];
    for (ddl, sql, name) in cases {
        let (core, _g) = new_core("sql3717-reparse");
        setup(&core, "alice");
        let want = format!("undefined table: {name}");
        // 同じ Tx の簡易クエリ。
        let oracle = {
            let mut s = session_for("alice");
            let mut t = core.new_session_transaction();
            simple_ok(&core, "alice", &mut s, &mut t, "BEGIN");
            simple_ok(&core, "alice", &mut s, &mut t, ddl);
            coded(simple(&core, "alice", &mut s, &mut t, sql))
        };
        assert_eq!(
            oracle.clone().unwrap_err(),
            ("42P01", want.clone()),
            "{ddl} / {sql}"
        );
        // DDL 前に Parse した文の拡張クエリ（Describe(S)・Bind 側）。
        let mut s = session_for("alice");
        let mut t = core.new_session_transaction();
        simple_ok(&core, "alice", &mut s, &mut t, "BEGIN");
        let prepared = parse(&core, &s, &t, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        simple_ok(&core, "alice", &mut s, &mut t, ddl);
        let results = extended_results(&core, &mut s, &mut t, &prepared);
        assert_eq!(results.len(), 2, "{ddl} / {sql}");
        for r in results {
            assert_eq!(r.unwrap_err(), ("42P01", want.clone()), "{ddl} / {sql}");
        }
        // Tx は失敗状態にならず（Describe は読み取り）、続けて DDL を積める。
        simple_ok(
            &core,
            "alice",
            &mut s,
            &mut t,
            "CREATE TABLE after_fail (id BIGINT PRIMARY KEY)",
        );
        // 「同じ DDL を先に確定した世界」: DDL を commit してから別の DDL を積んだ Tx の Execute・Describe も同じ。
        let (core2, _g2) = new_core("sql3717-reparse-committed");
        setup(&core2, "alice");
        let mut s = session_for("alice");
        let mut t = core2.new_session_transaction();
        for q in [
            "BEGIN",
            ddl,
            "COMMIT",
            "BEGIN",
            "CREATE TABLE n (id BIGINT PRIMARY KEY)",
        ] {
            simple_ok(&core2, "alice", &mut s, &mut t, q);
        }
        assert_eq!(
            coded(simple(&core2, "alice", &mut s, &mut t, sql)).unwrap_err(),
            ("42P01", want.clone()),
            "{ddl} / {sql} (committed)"
        );
        match parse(&core2, &s, &t, sql) {
            Ok(p) => assert_eq!(
                coded(core2.describe_prepared_in_txn(&s, &t, &p)).unwrap_err(),
                ("42P01", want.clone()),
                "{ddl} / {sql} (committed, Describe)"
            ),
            Err(e) => assert_eq!(
                coded::<()>(Err(e)).unwrap_err(),
                ("42P01", want.clone()),
                "{ddl} / {sql} (committed, Parse)"
            ),
        }
    }
}
