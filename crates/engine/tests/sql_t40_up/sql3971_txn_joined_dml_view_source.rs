//! DDL を積んだ明示 Tx の `UPDATE ... FROM`・`DELETE ... USING` のビュー元の結合テスト
//! （Issue #3971。SQL-53・SQL-80 のポインタ。設計記録: `docs/design/explicit-transaction.md` の #3971 の実装記録）。
//!
//! オラクルは「同じ DDL を自動コミットで先に確定させた世界の、DDL なしの Tx」で、結果・件数・タグ・SQLSTATE・
//! 事後の状態の一致と絶対値を固定する。評価後射影形ビュー・列別名つきビュー・EXPLAIN 系は固定文言の `0A000` のまま。

use std::sync::Arc;

use engine::core::{EngineCore, PreparedSql};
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

fn show(r: Result<SqlOutcome, SqlSurfaceError>) -> String {
    match r {
        Ok(o) => format!("{o:?}"),
        Err(e) => format!("ERR {}: {e}", e.wire_code()),
    }
}

fn run<'a>(
    core: &'a EngineCore,
    tenant: &str,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> Result<SqlOutcome, SqlSurfaceError> {
    core.execute_sql_in_txn(&ctx(tenant), session, txn, sql)
}

fn run_ok<'a>(
    core: &'a EngineCore,
    tenant: &str,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> SqlOutcome {
    run(core, tenant, session, txn, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"))
}

fn auto(core: &EngineCore, tenant: &str, session: &mut SessionState, sql: &str) -> String {
    show(core.execute_sql_in_session(&ctx(tenant), session, sql))
}

fn auto_ok(core: &EngineCore, tenant: &str, session: &mut SessionState, sql: &str) {
    core.execute_sql_in_session(&ctx(tenant), session, sql)
        .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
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

fn ext_exec<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    prepared: &Arc<PreparedSql>,
) -> Result<SqlOutcome, SqlSurfaceError> {
    core.describe_prepared_in_txn(session, txn, prepared)?;
    let r = core.refresh_prepared_in_txn(session, txn, prepared)?;
    let parsed = core.bind_refreshed_in_txn(session, txn, &r, &[])?;
    core.describe_parsed_in_txn(session, txn, &parsed)?;
    core.execute_prepared_in_txn(&ctx("alice"), session, txn, &r, &parsed)
}

/// 表 `t`・`u` と行の下ごしらえ（alice。自動コミット）。
fn seed(core: &EngineCore) {
    let mut s = ddl_session();
    for sql in [
        "CREATE TABLE t (id BIGINT PRIMARY KEY, body TEXT)",
        "CREATE TABLE u (id BIGINT PRIMARY KEY, body TEXT)",
        "INSERT INTO t (id, body) VALUES (1, 'a') USING OPERATION_ID 'seed-t1'",
        "INSERT INTO t (id, body) VALUES (2, 'b') USING OPERATION_ID 'seed-t2'",
        "INSERT INTO t (id, body) VALUES (3, 'c') USING OPERATION_ID 'seed-t3'",
        "INSERT INTO u (id, body) VALUES (1, 'ua') USING OPERATION_ID 'seed-u1'",
        "INSERT INTO u (id, body) VALUES (2, 'ub') USING OPERATION_ID 'seed-u2'",
    ] {
        auto_ok(core, "alice", &mut s, sql);
    }
}

struct Case {
    label: &'static str,
    /// Tx 内（世界 A）または先に確定（世界 B）で流す DDL 列。
    ddl: &'static [&'static str],
    stmt: &'static str,
}

const READ_T: &str = "SELECT id, body FROM t ORDER BY id";
const VIEW: &str = "CREATE VIEW v AS SELECT id, body FROM u";
const NOISE: &str = "ALTER TABLE t ADD COLUMN extra TEXT";
const UPD: &str = "UPDATE t SET body = v.body FROM v WHERE t.id = v.id";

const CASES: &[Case] = &[
    Case {
        label: "update-view",
        ddl: &[VIEW, NOISE],
        stmt: UPD,
    },
    Case {
        label: "update-view-returning",
        ddl: &[VIEW, NOISE],
        stmt: "UPDATE t SET body = v.body FROM v WHERE t.id = v.id RETURNING t.id, t.body",
    },
    Case {
        label: "delete-view",
        ddl: &[VIEW, NOISE],
        stmt: "DELETE FROM t USING v WHERE t.id = v.id",
    },
    Case {
        label: "where-view",
        ddl: &[
            "CREATE VIEW v AS SELECT id, body FROM u WHERE id = 2",
            NOISE,
        ],
        stmt: UPD,
    },
    Case {
        label: "chained-view",
        ddl: &[
            "CREATE VIEW v1 AS SELECT id, body FROM u WHERE id = 1",
            "CREATE VIEW v AS SELECT id, body FROM v1",
        ],
        stmt: "DELETE FROM t USING v WHERE t.id = v.id",
    },
    Case {
        label: "view-over-new-table",
        ddl: &[
            "CREATE TABLE w (id BIGINT PRIMARY KEY, body TEXT)",
            "CREATE VIEW v AS SELECT id, body FROM w",
        ],
        stmt: UPD,
    },
    Case {
        label: "star-view-after-add-column",
        ddl: &[
            "CREATE VIEW v AS SELECT * FROM u",
            "ALTER TABLE u ADD COLUMN extra TEXT",
        ],
        stmt: UPD,
    },
    Case {
        label: "view-as-update-target",
        ddl: &[VIEW, NOISE],
        stmt: "UPDATE v SET body = u.body FROM u WHERE v.id = u.id",
    },
    Case {
        label: "view-as-delete-target",
        ddl: &[VIEW, NOISE],
        stmt: "DELETE FROM v USING u WHERE v.id = u.id",
    },
    Case {
        label: "table-and-view-sources",
        ddl: &[VIEW, NOISE],
        stmt: "UPDATE t SET body = v.body FROM v, u WHERE t.id = v.id AND t.id = u.id",
    },
    Case {
        label: "dropped-view",
        ddl: &[VIEW, "DROP VIEW v"],
        stmt: UPD,
    },
];

/// 世界 A（`committed` が偽。DDL を Tx に積む）と世界 B（真。DDL を先に確定）で `case` を流した観測列。
/// `ext` が `Some(parse_before_ddl)` なら文を拡張クエリで流す。
fn observe(case: &Case, committed: bool, ext: Option<bool>) -> Vec<String> {
    let tag = ext.map_or("s".to_string(), |b| format!("e{b}"));
    let (core, _g) = new_core(&format!("sql3971-{}-{committed}-{tag}", case.label));
    seed(&core);
    let mut s = ddl_session();
    assert!(s.bind_resolution_tenant("alice"));
    if committed {
        for d in case.ddl {
            auto_ok(&core, "alice", &mut s, d);
        }
    }
    let mut txn = core.new_session_transaction();
    run_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    let before = if ext == Some(true) {
        parse(&core, &s, &txn, case.stmt).ok()
    } else {
        None
    };
    if !committed {
        for d in case.ddl {
            run_ok(&core, "alice", &mut s, &mut txn, d);
        }
    }
    let r = if ext.is_some() {
        let p = match before {
            Some(p) => Ok(p),
            None => parse(&core, &s, &txn, case.stmt),
        };
        p.and_then(|p| ext_exec(&core, &mut s, &mut txn, &p))
    } else {
        run(&core, "alice", &mut s, &mut txn, case.stmt)
    };
    let failed = r.is_err();
    let mut out = vec![show(r)];
    if failed {
        return out;
    }
    out.push(show(run(&core, "alice", &mut s, &mut txn, READ_T)));
    out.push(show(run(&core, "alice", &mut s, &mut txn, "COMMIT")));
    out.push(auto(&core, "alice", &mut s, READ_T));
    out
}

#[test]
fn joined_dml_view_source_matches_the_committed_ddl_oracle() {
    for case in CASES {
        for ext in [None, Some(false), Some(true)] {
            let a = observe(case, false, ext);
            let b = observe(case, true, ext);
            assert_eq!(a, b, "{} ext={ext:?}", case.label);
        }
    }
}

#[test]
fn accepted_view_source_changes_the_expected_rows() {
    let by = |label: &str| {
        let c = CASES.iter().find(|c| c.label == label).expect("case");
        observe(c, false, None)
    };
    let a = by("update-view");
    assert!(a[0].contains("rows_affected: 2"), "{a:?}");
    assert!(a[1].contains("ua") && a[1].contains("ub"), "{a:?}");
    // WHERE つきビュー: 述語（id = 2）が畳み込まれ、1 件だけ更新される。
    let w = by("where-view");
    assert!(w[0].contains("rows_affected: 1"), "{w:?}");
    assert!(w[1].contains("ub") && !w[1].contains("ua"), "{w:?}");
    // 連鎖ビュー: id = 1 だけ削除される。
    let c = by("chained-view");
    assert!(c[0].contains("rows_affected: 1"), "{c:?}");
    // DROP したビューは 42P01。
    let d = by("dropped-view");
    assert!(d[0].starts_with("ERR 42P01"), "{d:?}");
}

#[test]
fn rewind_around_view_creation_and_rollback_to() {
    let (core, _g) = new_core("sql3971-rewind");
    seed(&core);
    let mut s = ddl_session();
    let mut txn = core.new_session_transaction();
    run_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    run_ok(&core, "alice", &mut s, &mut txn, NOISE);
    run_ok(&core, "alice", &mut s, &mut txn, "SAVEPOINT sp");
    run_ok(&core, "alice", &mut s, &mut txn, VIEW);
    let o = run_ok(&core, "alice", &mut s, &mut txn, UPD);
    assert!(format!("{o:?}").contains("rows_affected: 2"), "{o:?}");
    run_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK TO sp");
    let e = run(&core, "alice", &mut s, &mut txn, UPD).expect_err("view is gone");
    assert_eq!(e.wire_code(), "42P01", "{e}");
    run_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
    let dump = auto(&core, "alice", &mut s, READ_T);
    assert!(!dump.contains("ua"), "{dump}");
    let after = auto(&core, "alice", &mut s, UPD);
    assert!(after.starts_with("ERR 42P01"), "{after}");
    // COMMIT した場合は終端後の autocommit でもビューが見える。
    let mut txn = core.new_session_transaction();
    run_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    run_ok(&core, "alice", &mut s, &mut txn, NOISE);
    run_ok(&core, "alice", &mut s, &mut txn, VIEW);
    run_ok(&core, "alice", &mut s, &mut txn, UPD);
    run_ok(&core, "alice", &mut s, &mut txn, "COMMIT");
    let again = auto(&core, "alice", &mut s, UPD);
    assert!(again.contains("rows_affected: 2"), "{again}");
}

// tracked: #3534, #4332
#[test]
fn forms_that_stay_rejected_with_view_source() {
    let cases: &[(&str, &str, &str)] = &[
        (
            "matview",
            "CREATE MATERIALIZED VIEW v AS SELECT id, body FROM u",
            UPD,
        ),
        (
            "aliased-view",
            "CREATE VIEW v (id, body) AS SELECT id, body FROM u",
            "DELETE FROM t USING v WHERE t.id = v.id",
        ),
        (
            "explain-update-from",
            VIEW,
            "EXPLAIN UPDATE t SET body = v.body FROM v WHERE t.id = v.id",
        ),
        (
            "explain-delete-using",
            VIEW,
            "EXPLAIN DELETE FROM t USING v WHERE t.id = v.id",
        ),
    ];
    for (label, view, sql) in cases {
        let (core, _g) = new_core(&format!("sql3971-rej-{label}"));
        seed(&core);
        let mut s = ddl_session();
        auto_ok(&core, "alice", &mut s, view);
        let mut txn = core.new_session_transaction();
        run_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
        run_ok(&core, "alice", &mut s, &mut txn, NOISE);
        let e = run(&core, "alice", &mut s, &mut txn, sql).expect_err(label);
        assert_eq!(e.wire_code(), "0A000", "{label}: {e}");
        for needle in ["alice", "bob", "carol"] {
            assert!(!e.to_string().contains(needle), "{label}: {e}");
        }
        assert_eq!(txn.status(), TransactionStatus::Failed, "{label}");
        run_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
        let dump = auto(&core, "alice", &mut s, READ_T);
        assert!(!dump.contains("ua"), "{label}: {dump}");
    }
}

/// DDL も明示 Tx も無い自動コミットでも、matview 元の `UPDATE ... FROM`・列別名つきビュー元の `DELETE ... USING` は
/// 固定文言の `0A000` で拒否される（Tx 固有ではない拒否）。
// tracked: #3534
#[test]
fn matview_and_aliased_view_sources_are_rejected_in_autocommit_too() {
    let cases: &[(&str, &str, &str)] = &[
        (
            "matview",
            "CREATE MATERIALIZED VIEW v AS SELECT id, body FROM u",
            UPD,
        ),
        (
            "aliased-view",
            "CREATE VIEW v (id, body) AS SELECT id, body FROM u",
            "DELETE FROM t USING v WHERE t.id = v.id",
        ),
    ];
    for (label, view, sql) in cases {
        let (core, _g) = new_core(&format!("sql3971-auto-rej-{label}"));
        seed(&core);
        let mut s = ddl_session();
        auto_ok(&core, "alice", &mut s, view);
        let got = auto(&core, "alice", &mut s, sql);
        assert!(got.starts_with("ERR 0A000"), "{label}: {got}");
        for needle in ["alice", "bob", "carol"] {
            assert!(!got.contains(needle), "{label}: {got}");
        }
        let dump = auto(&core, "alice", &mut s, READ_T);
        assert!(!dump.contains("ua"), "{label}: {dump}");
    }
}

#[test]
fn three_tenants_do_not_cross_through_view_source() {
    let (core, _g) = new_core("sql3971-tenants");
    let mut owner = ddl_session();
    for sql in [
        "CREATE TABLE t (id BIGINT PRIMARY KEY, body TEXT)",
        "CREATE TABLE u (id BIGINT PRIMARY KEY, body TEXT)",
        "CREATE VIEW v AS SELECT id, body FROM u WHERE id < 100",
    ] {
        auto_ok(&core, "alice", &mut owner, sql);
    }
    let rows = [
        ("alice", "t", 11, "at11"),
        ("alice", "t", 12, "at12"),
        ("alice", "u", 11, "au11"),
        ("bob", "t", 11, "bt11"),
        ("bob", "u", 11, "bob-u-11"),
        ("bob", "u", 12, "bob-u-12"),
        ("carol", "t", 12, "ct12"),
        ("carol", "u", 11, "carol-u-11"),
        ("carol", "u", 12, "carol-u-12"),
    ];
    for (i, (tenant, table, id, body)) in rows.iter().enumerate() {
        let mut s = ddl_session();
        auto_ok(
            &core,
            tenant,
            &mut s,
            &format!(
                "INSERT INTO {table} (id, body) VALUES ({id}, '{body}') USING OPERATION_ID 'seed-{i}'"
            ),
        );
    }
    let mut s = ddl_session();
    let mut txn = core.new_session_transaction();
    run_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    run_ok(&core, "alice", &mut s, &mut txn, NOISE);
    let o = run_ok(&core, "alice", &mut s, &mut txn, UPD);
    assert!(format!("{o:?}").contains("rows_affected: 1"), "{o:?}");
    let d = run_ok(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "DELETE FROM t USING v WHERE t.id = v.id",
    );
    assert!(format!("{d:?}").contains("rows_affected: 1"), "{d:?}");
    run_ok(&core, "alice", &mut s, &mut txn, "COMMIT");
    for (tenant, own) in [("bob", "bt11"), ("carol", "ct12")] {
        let mut s = ddl_session();
        let dump = auto(&core, tenant, &mut s, READ_T);
        assert!(dump.contains(own), "{tenant}: {dump}");
        assert!(
            !dump.contains("au11") && !dump.contains("at1"),
            "{tenant}: {dump}"
        );
    }
}
