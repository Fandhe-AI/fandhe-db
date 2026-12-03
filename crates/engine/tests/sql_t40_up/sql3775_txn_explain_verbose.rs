//! DDL を積んだ明示トランザクションでの `EXPLAIN (VERBOSE)`（SQL-80・SQL-76 のポインタ、Issue #3775。
//! 設計記録: `docs/design/explicit-transaction.md`「#3775 の実装記録」）の結合テスト。
//!
//! `output:` の列導出が共有 write txn を読むこと、同じ DDL を autocommit で先に確定させた世界の Tx と
//! 結果（行・SQLSTATE・文言）が一致すること、未結線の形が固定文言の `0A000` で閉じること、巻き戻し・
//! 他テナント・別セッションに未確定の状態が漏れないことを固定する。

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

type Obs = Result<String, (&'static str, String)>;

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

fn auto_obs(core: &EngineCore, tenant: &str, sql: &str) -> Obs {
    observe(core.execute_sql_in_session(&ctx(tenant), &mut SessionState::default(), sql))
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
    s: &mut SessionState,
    t: &mut SessionTransaction<'a>,
    sql: &str,
) {
    tx(core, "alice", s, t, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
}

fn tx_obs<'a>(
    core: &'a EngineCore,
    s: &mut SessionState,
    t: &mut SessionTransaction<'a>,
    sql: &str,
) -> Obs {
    observe(tx(core, "alice", s, t, sql))
}

fn observe(r: Result<SqlOutcome, SqlSurfaceError>) -> Obs {
    match r {
        Ok(SqlOutcome::Explain(res)) => Ok(format!("{:?}", res.rows)),
        Ok(other) => panic!("expected Explain, got {other:?}"),
        Err(e) => Err((e.wire_code(), e.to_string())),
    }
}

const SETUP: [&str; 2] = [
    "CREATE TABLE t (id BIGINT PRIMARY KEY, n INTEGER, body TEXT)",
    "CREATE TABLE u (id BIGINT PRIMARY KEY, body TEXT)",
];

fn seeded(label: &str) -> (EngineCore, CleanupGuard) {
    let (core, g) = new_core(label);
    for s in SETUP {
        auto(&core, "alice", s);
    }
    (core, g)
}

/// DDL を Tx 内で積んで `sql` を流した観測値。
fn in_tx_world(label: &str, ddls: &[&str], sql: &str) -> Obs {
    let (core, _g) = seeded(label);
    let mut s = ddl_session();
    let mut t = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut t, "BEGIN");
    for d in ddls {
        tx_ok(&core, &mut s, &mut t, d);
    }
    let r = tx_obs(&core, &mut s, &mut t, sql);
    let _ = tx(&core, "alice", &mut s, &mut t, "ROLLBACK");
    r
}

/// 同じ DDL を autocommit で確定させた世界の、DDL を積んでいない Tx の観測値。
fn oracle_world(label: &str, ddls: &[&str], sql: &str) -> Obs {
    let (core, _g) = seeded(label);
    for d in ddls {
        auto(&core, "alice", d);
    }
    let mut s = ddl_session();
    let mut t = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut t, "BEGIN");
    let r = tx_obs(&core, &mut s, &mut t, sql);
    let _ = tx(&core, "alice", &mut s, &mut t, "ROLLBACK");
    r
}

fn agree(ddls: &[&str], sql: &str) -> Obs {
    // 計画本体（`access_path`）は既存の `EXPLAIN` と同じく、write txn 上では可視ビットマップのキャッシュを
    // 使わず `full_scan` になる（sql3721 と同じ正規化）。`output:` 等の VERBOSE 行は無加工で比べる。
    let norm = |o: Obs| o.map(|x| x.replace("visible_bitmap_cache", "full_scan"));
    let a = norm(in_tx_world("sql3775-tx", ddls, sql));
    let b = norm(oracle_world("sql3775-oracle", ddls, sql));
    assert_eq!(a, b, "{ddls:?} / {sql}");
    a
}

#[test]
fn verbose_agrees_with_committed_world_per_ddl_and_shape() {
    let ddls: [&[&str]; 7] = [
        &["ALTER TABLE t ADD COLUMN extra TEXT"],
        &["ALTER TABLE t ALTER COLUMN n TYPE BIGINT"],
        &["ALTER TABLE t ADD CONSTRAINT t_n_chk CHECK (n > 0)"],
        &["CREATE TABLE u2 (id BIGINT PRIMARY KEY, extra TEXT)"],
        &["CREATE INDEX t_body ON t (body)"],
        &["CREATE INDEX t_body2 ON t (body)", "DROP INDEX t_body2"],
        &["DROP TABLE u"],
    ];
    let stmts = [
        "EXPLAIN (VERBOSE) SELECT id, n FROM t",
        "EXPLAIN (VERBOSE) SELECT * FROM t",
        "EXPLAIN (VERBOSE) SELECT count(*) FROM t",
        "EXPLAIN (VERBOSE) SELECT n, count(*) FROM t GROUP BY n",
        "EXPLAIN (VERBOSE) SELECT a.id FROM t a JOIN t b ON a.id = b.id",
        "EXPLAIN (VERBOSE) SELECT id FROM t UNION SELECT id FROM t",
        "EXPLAIN (VERBOSE) WITH c AS (SELECT id FROM t) SELECT id FROM c",
        "EXPLAIN VERBOSE SELECT id FROM t",
        "EXPLAIN (VERBOSE) SELECT id FROM u",
        "EXPLAIN (VERBOSE) UPDATE t SET n = 1 WHERE id = 1 RETURNING *",
        "EXPLAIN (VERBOSE) DELETE FROM t WHERE id = 1 RETURNING id",
        "EXPLAIN (VERBOSE, FORMAT JSON) SELECT id FROM t",
        "EXPLAIN (ANALYZE, VERBOSE) SELECT id FROM t",
    ];
    for d in ddls {
        for s in stmts {
            let _ = agree(d, s);
        }
    }
}

#[test]
fn verbose_reads_the_write_txn_catalog() {
    let added = agree(
        &["ALTER TABLE t ADD COLUMN extra TEXT"],
        "EXPLAIN (VERBOSE) SELECT * FROM t",
    )
    .expect("accepted");
    assert!(
        added.contains("output:") && added.contains("extra"),
        "{added}"
    );
    let created = agree(
        &["CREATE TABLE u2 (id BIGINT PRIMARY KEY, extra TEXT)"],
        "EXPLAIN (VERBOSE) SELECT * FROM u2",
    )
    .expect("accepted");
    assert!(created.contains("extra"), "{created}");
    let dropped = agree(&["DROP TABLE u"], "EXPLAIN (VERBOSE) SELECT id FROM u");
    assert_eq!(dropped.expect_err("dropped").0, "42P01");
    let ret = agree(
        &["ALTER TABLE t ADD COLUMN extra TEXT"],
        "EXPLAIN (VERBOSE) UPDATE t SET n = 1 WHERE id = 1 RETURNING extra",
    )
    .expect("accepted");
    assert!(ret.contains("output:") && ret.contains("extra"), "{ret}");
    // DDL を積まない世界（古い定義）とは異なる。
    let before =
        oracle_world("sql3775-before", &[], "EXPLAIN (VERBOSE) SELECT * FROM t").expect("ok");
    assert!(!before.contains("extra") && added != before);
}

// tracked: #3693
#[test]
fn unwired_forms_stay_fixed_0a000_without_leaking() {
    let cases: [(&[&str], &str); 3] = [
        // removed（DROP 後の同名再作成）。tracked: #3693
        (
            &[
                "DROP TABLE u",
                "CREATE TABLE u (id BIGINT PRIMARY KEY, body TEXT)",
            ],
            "EXPLAIN (VERBOSE) SELECT id FROM u",
        ),
        // 結合系 DML。tracked: #3694
        (
            &["ALTER TABLE t ADD COLUMN extra TEXT"],
            "EXPLAIN (VERBOSE) UPDATE t SET n = 1 FROM u WHERE t.id = u.id",
        ),
        (
            &["ALTER TABLE t ADD COLUMN extra TEXT"],
            "EXPLAIN (VERBOSE) DELETE FROM t USING u WHERE t.id = u.id",
        ),
    ];
    for (ddls, sql) in cases {
        let e = in_tx_world("sql3775-rej", ddls, sql).expect_err(sql);
        assert_eq!(e.0, "0A000", "{sql}");
        assert!(!e.1.contains("extra") && !e.1.contains(" u"), "{}", e.1);
    }
}

#[test]
fn rollback_leaves_no_partial_state() {
    let (core, _g) = seeded("sql3775-rollback");
    let mut s = ddl_session();
    let mut t = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut t, "BEGIN");
    tx_ok(&core, &mut s, &mut t, "SAVEPOINT a");
    tx_ok(&core, &mut s, &mut t, "ALTER TABLE t ADD COLUMN extra TEXT");
    let v = tx_obs(&core, &mut s, &mut t, "EXPLAIN (VERBOSE) SELECT * FROM t").expect("ok");
    assert!(v.contains("extra"));
    // 失敗した文は Failed にし、ROLLBACK TO で復帰する。
    let e = tx_obs(
        &core,
        &mut s,
        &mut t,
        "EXPLAIN (VERBOSE) SELECT id FROM nope",
    )
    .expect_err("42P01");
    assert_eq!(e.0, "42P01");
    assert_eq!(t.status(), TransactionStatus::Failed);
    tx_ok(&core, &mut s, &mut t, "ROLLBACK TO a");
    assert_eq!(t.status(), TransactionStatus::InTransaction);
    let after = tx_obs(&core, &mut s, &mut t, "EXPLAIN (VERBOSE) SELECT * FROM t").expect("ok");
    assert!(!after.contains("extra"), "{after}");
    // 積み直し。
    tx_ok(
        &core,
        &mut s,
        &mut t,
        "ALTER TABLE t ADD COLUMN extra2 TEXT",
    );
    let again = tx_obs(&core, &mut s, &mut t, "EXPLAIN (VERBOSE) SELECT * FROM t").expect("ok");
    assert!(again.contains("extra2"));
    tx_ok(&core, &mut s, &mut t, "ROLLBACK");
    let r = auto_obs(&core, "alice", "EXPLAIN (VERBOSE) SELECT * FROM t").expect("ok");
    assert!(!r.contains("extra"), "{r}");
}

#[test]
fn uncommitted_columns_are_invisible_to_other_sessions_and_tenants() {
    let (core, _g) = seeded("sql3775-vis");
    auto(
        &core,
        "bob",
        "INSERT INTO t (id, n, body) VALUES (1, 1, 'b') USING OPERATION_ID 'op-bob-1'",
    );
    let mut s = ddl_session();
    let mut t = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut t, "BEGIN");
    tx_ok(&core, &mut s, &mut t, "ALTER TABLE t ADD COLUMN extra TEXT");
    let alice_in = tx_obs(&core, &mut s, &mut t, "EXPLAIN (VERBOSE) SELECT * FROM t").expect("ok");
    assert!(alice_in.contains("extra"), "{alice_in}");
    for tenant in ["alice", "bob"] {
        let o = auto_obs(&core, tenant, "EXPLAIN (VERBOSE) SELECT * FROM t").expect("ok");
        assert!(!o.contains("extra"), "{tenant}: {o}");
    }
    tx_ok(&core, &mut s, &mut t, "COMMIT");
    let o = auto_obs(&core, "alice", "EXPLAIN (VERBOSE) SELECT * FROM t").expect("ok");
    assert!(o.contains("extra"), "{o}");
}

#[test]
fn other_tenants_definitions_do_not_change_alice_answers() {
    let sql = "EXPLAIN (VERBOSE) SELECT * FROM t";
    let ddl = "ALTER TABLE t ADD COLUMN extra TEXT";
    let alone = in_tx_world("sql3775-alone", &[ddl], sql);
    let (core, _g) = seeded("sql3775-crowd");
    for (tenant, op) in [("bob", "op-bob-1"), ("carol", "op-carol-1")] {
        auto(
            &core,
            tenant,
            &format!("INSERT INTO t (id, n, body) VALUES (1, 1, 'x') USING OPERATION_ID '{op}'"),
        );
    }
    let mut s = ddl_session();
    let mut t = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut t, "BEGIN");
    tx_ok(&core, &mut s, &mut t, ddl);
    let crowd = tx_obs(&core, &mut s, &mut t, sql);
    assert_eq!(alone, crowd);
    let _ = tx(&core, "alice", &mut s, &mut t, "ROLLBACK");
}
