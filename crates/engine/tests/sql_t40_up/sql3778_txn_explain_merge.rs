//! DDL を積んだ明示トランザクションでの `EXPLAIN [ANALYZE] MERGE`（SQL-80・SQL-79・SQL-75 のポインタ、Issue #3778。
//! 設計記録: `docs/design/explicit-transaction.md`「#3778 の実装記録」）の結合テスト。
//!
//! 基準（オラクル）は「同じ DDL を autocommit で先に確定させた世界の、DDL を積んでいない Tx」。両世界の一致に加え、
//! 木の行・件数・事後の行・SQLSTATE を絶対値でも固定する。残る拒否（ビュー・部分クエリの元・removed・
//! SCHEMA・guarded）は固定文言の `0A000` のままで、各行に受け皿を `tracked:` で付ける。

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
    let mut last = None;
    for part in sql.split(" ;; ") {
        let r = core.execute_sql_in_txn(&ctx(tenant), s, t, part);
        let failed = r.is_err();
        last = Some(r);
        if failed {
            break;
        }
    }
    last.expect("non-empty sql")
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

/// 観測値。計画・問い合わせの行、DML のタグ、エラーは `(SQLSTATE, 文言)`。
fn observe(r: Result<SqlOutcome, SqlSurfaceError>) -> Obs {
    match r {
        Ok(SqlOutcome::Explain(res)) => Ok(format!("{:?}", res.rows)),
        Ok(SqlOutcome::Query(res)) => Ok(format!("{:?}", res.rows)),
        Ok(other) => Ok(format!("{other:?}")),
        Err(e) => Err((e.wire_code(), e.to_string())),
    }
}

const SETUP: [&str; 4] = [
    "CREATE TABLE t (id BIGINT PRIMARY KEY, n INTEGER, body TEXT)",
    "CREATE TABLE u (id BIGINT PRIMARY KEY, body TEXT)",
    "INSERT INTO t (id, n, body) VALUES (1, 10, 'a'), (2, 20, 'b'), (3, 30, 'c') USING OPERATION_ID 'op-t'",
    "INSERT INTO u (id, body) VALUES (1, 'x'), (2, 'y') USING OPERATION_ID 'op-u'",
];

const READ_T: &str = "SELECT id, n, body FROM t ORDER BY id";

fn seeded(label: &str) -> (EngineCore, CleanupGuard) {
    let (core, g) = new_core(label);
    for s in SETUP {
        auto(&core, "alice", s);
    }
    (core, g)
}

/// write txn 上の走査は可視ビットマップのキャッシュを使わず `full_scan` と表示される（V4。sql3776 と同じ正規化）。
fn norm(o: Obs) -> Obs {
    o.map(|x| x.replace("visible_bitmap_cache", "full_scan"))
}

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
    let a = norm(in_tx_world("sql3778-tx", ddls, sql));
    let b = norm(oracle_world("sql3778-oracle", ddls, sql));
    assert_eq!(a, b, "{ddls:?} / {sql}");
    a
}

const ANALYZE: &str = "EXPLAIN (ANALYZE, TIMING OFF, SUMMARY OFF) ";
const ADD_EXTRA: &str = "ALTER TABLE t ADD COLUMN extra TEXT";
const M_UPD: &str =
    "MERGE INTO t USING u ON t.id = u.id WHEN MATCHED THEN UPDATE SET body = u.body";
const M_DEL: &str = "MERGE INTO t USING u ON t.id = u.id WHEN MATCHED THEN DELETE";
const M_INS: &str = "MERGE INTO t USING u ON t.id = u.id WHEN NOT MATCHED THEN INSERT (id, n, body) VALUES (u.id, 0, u.body)";
const M_NOTHING: &str = "MERGE INTO t USING u ON t.id = u.id WHEN MATCHED THEN DO NOTHING";
const M_BY_SRC: &str = "MERGE INTO t USING u ON t.id = u.id WHEN NOT MATCHED BY SOURCE THEN DELETE";
const M_RET: &str =
    "MERGE INTO t USING u ON t.id = u.id WHEN MATCHED THEN UPDATE SET body = u.body RETURNING t.id";
const M_COND: &str =
    "MERGE INTO t USING u ON t.id = u.id WHEN MATCHED AND u.body = 'x' THEN DELETE";

#[test]
fn every_form_agrees_with_the_committed_world_per_ddl() {
    let ddls: [&[&str]; 4] = [
        &[ADD_EXTRA],
        &["CREATE TABLE u2 (id BIGINT PRIMARY KEY, extra TEXT)"],
        &["CREATE INDEX t_body ON t (body)"],
        &["CREATE INDEX t_body2 ON t (body)", "DROP INDEX t_body2"],
    ];
    for d in ddls {
        for stmt in [M_UPD, M_DEL, M_INS, M_NOTHING, M_BY_SRC, M_RET, M_COND] {
            for pre in ["EXPLAIN ", ANALYZE, "EXPLAIN (FORMAT JSON) "] {
                let r = agree(d, &format!("{pre}{stmt}"));
                assert!(r.is_ok(), "{d:?} {pre}{stmt}: {r:?}");
            }
        }
    }
}

#[test]
fn plan_lists_only_the_clauses_in_the_statement() {
    let r = agree(&[ADD_EXTRA], &format!("EXPLAIN {M_DEL}")).expect("ok");
    assert!(r.contains("when_clauses: 1"), "{r}");
    let r2 = agree(&[ADD_EXTRA], &format!("EXPLAIN {M_INS}")).expect("ok");
    assert_ne!(r, r2);
    assert!(r2.contains("when_clauses: 1"), "{r2}");
}

#[test]
fn analyze_reports_actual_rows_as_absolute_values() {
    // `actual_rows` は RETURNING の可視行数（無ければ 0）。
    for (stmt, rows) in [(M_UPD, 0), (M_DEL, 0), (M_RET, 2)] {
        let r = agree(&[ADD_EXTRA], &format!("{ANALYZE}{stmt}")).expect("ok");
        assert!(r.contains(&format!("actual_rows: {rows}")), "{stmt}: {r}");
    }
}

#[test]
fn same_transaction_table_and_column_are_usable_on_both_sides() {
    let ddls = [
        "CREATE TABLE v (id BIGINT PRIMARY KEY, body TEXT)",
        ADD_EXTRA,
    ];
    for sql in [
        "EXPLAIN MERGE INTO t USING v ON t.id = v.id WHEN MATCHED THEN UPDATE SET extra = v.body",
        "EXPLAIN MERGE INTO v USING t ON t.id = v.id WHEN MATCHED THEN UPDATE SET body = t.extra",
        "EXPLAIN MERGE INTO t USING v ON t.id = v.id AND t.extra IS NULL WHEN MATCHED THEN DELETE",
    ] {
        assert!(agree(&ddls, sql).is_ok(), "{sql}");
    }
    let (core, _g) = seeded("sql3778-new-col");
    let mut s = ddl_session();
    let mut t = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut t, "BEGIN");
    tx_ok(&core, &mut s, &mut t, ADD_EXTRA);
    let r = tx_obs(
        &core,
        &mut s,
        &mut t,
        &format!("{ANALYZE}MERGE INTO t USING u ON t.id = u.id WHEN MATCHED THEN UPDATE SET extra = u.body RETURNING t.id"),
    )
    .expect("analyze");
    assert!(r.contains("actual_rows: 2"), "{r}");
    let inside = tx_obs(&core, &mut s, &mut t, "SELECT id, extra FROM t ORDER BY id").expect("ok");
    assert!(
        inside.contains("Text(\"x\")") && inside.contains("Text(\"y\")"),
        "{inside}"
    );
    tx_ok(&core, &mut s, &mut t, "ROLLBACK");
    assert_eq!(
        auto_obs(&core, "alice", "SELECT extra FROM t")
            .expect_err("no column")
            .0,
        "42703"
    );
}

#[test]
fn dropped_table_is_42p01_on_both_sides() {
    for (ddl, sql) in [
        ("DROP TABLE u", format!("EXPLAIN {M_DEL}")),
        ("DROP TABLE t", format!("EXPLAIN {M_DEL}")),
        ("DROP TABLE u", format!("{ANALYZE}{M_UPD}")),
    ] {
        let e = agree(&[ddl], &sql).expect_err(&sql);
        assert_eq!(e.0, "42P01", "{sql}");
    }
}

#[test]
fn plain_explain_writes_nothing_and_leaves_the_ledger_unused() {
    let (core, _g) = seeded("sql3778-nowrite");
    let before_t = auto_obs(&core, "alice", READ_T);
    let mut s = ddl_session();
    let mut t = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut t, "BEGIN");
    tx_ok(&core, &mut s, &mut t, ADD_EXTRA);
    let sql = format!("{M_DEL} USING OPERATION_ID 'op-x'");
    assert!(tx_obs(&core, &mut s, &mut t, &format!("EXPLAIN {sql}")).is_ok());
    // 台帳を消費していないため、同じ ID の本実行が通る。
    tx_ok(&core, &mut s, &mut t, &sql);
    tx_ok(&core, &mut s, &mut t, "ROLLBACK");
    assert_eq!(auto_obs(&core, "alice", READ_T), before_t);
}

#[test]
fn analyze_effects_match_the_plain_statement_and_roll_back() {
    for stmt in [M_UPD, M_DEL, M_INS, M_BY_SRC] {
        let run = |sql: &str| {
            let (core, _g) = seeded("sql3778-eff");
            let mut s = ddl_session();
            let mut t = core.new_session_transaction();
            tx_ok(&core, &mut s, &mut t, "BEGIN");
            tx_ok(&core, &mut s, &mut t, ADD_EXTRA);
            tx_ok(&core, &mut s, &mut t, sql);
            let after = tx_obs(&core, &mut s, &mut t, READ_T);
            tx_ok(&core, &mut s, &mut t, "COMMIT");
            (after, auto_obs(&core, "alice", READ_T))
        };
        assert_eq!(run(stmt), run(&format!("{ANALYZE}{stmt}")), "{stmt}");
    }
    // DELETE の ANALYZE は COMMIT の後、id=3 の 1 行だけが残る。
    let (core, _g) = seeded("sql3778-eff-del");
    let mut s = ddl_session();
    let mut t = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut t, "BEGIN");
    tx_ok(&core, &mut s, &mut t, ADD_EXTRA);
    tx_ok(&core, &mut s, &mut t, &format!("{ANALYZE}{M_DEL}"));
    tx_ok(&core, &mut s, &mut t, "COMMIT");
    let rows = auto_obs(&core, "alice", READ_T).expect("ok");
    assert_eq!(rows.matches("SignedInteger").count(), 2, "{rows}");
    assert!(rows.contains("SignedInteger(3)"), "{rows}");
    // ROLLBACK の後に痕跡が残らない。
    let (core, _g) = seeded("sql3778-eff-rb");
    let before = auto_obs(&core, "alice", READ_T);
    let mut s = ddl_session();
    let mut t = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut t, "BEGIN");
    tx_ok(&core, &mut s, &mut t, ADD_EXTRA);
    tx_ok(&core, &mut s, &mut t, &format!("{ANALYZE}{M_DEL}"));
    tx_ok(&core, &mut s, &mut t, "ROLLBACK");
    assert_eq!(auto_obs(&core, "alice", READ_T), before);
}

#[test]
fn savepoint_rollback_and_restack() {
    let (core, _g) = seeded("sql3778-sp");
    let before = auto_obs(&core, "alice", READ_T);
    let mut s = ddl_session();
    let mut t = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut t, "BEGIN");
    tx_ok(&core, &mut s, &mut t, "SAVEPOINT sp0");
    tx_ok(&core, &mut s, &mut t, ADD_EXTRA);
    tx_ok(&core, &mut s, &mut t, "SAVEPOINT sp1");
    tx_ok(&core, &mut s, &mut t, &format!("{ANALYZE}{M_DEL}"));
    // DDL の後の SAVEPOINT へ戻すと MERGE の効果だけ消え、列は残る。
    tx_ok(&core, &mut s, &mut t, "ROLLBACK TO sp1");
    let rows = tx_obs(&core, &mut s, &mut t, READ_T).expect("ok");
    assert_eq!(rows.matches("SignedInteger").count(), 6, "{rows}");
    assert!(tx_obs(&core, &mut s, &mut t, "SELECT extra FROM t").is_ok());
    // DDL の前の SAVEPOINT へ戻すと列も消え、積み直せる。
    tx_ok(&core, &mut s, &mut t, "ROLLBACK TO sp0");
    assert_eq!(
        tx_obs(&core, &mut s, &mut t, "SELECT extra FROM t")
            .expect_err("no column")
            .0,
        "42703"
    );
    // 失敗した文は Tx を `Failed` にするので、SAVEPOINT へ戻ってから積み直す。
    tx_ok(&core, &mut s, &mut t, "ROLLBACK TO sp0");
    tx_ok(&core, &mut s, &mut t, ADD_EXTRA);
    let r = tx_obs(&core, &mut s, &mut t, &format!("{ANALYZE}{M_RET}")).expect("restack");
    assert!(r.contains("actual_rows: 2"), "{r}");
    tx_ok(&core, &mut s, &mut t, "ROLLBACK");
    assert_eq!(auto_obs(&core, "alice", READ_T), before);
}

// tracked: #3691, #3784
// intentional: docs/design/explicit-transaction.md
#[test]
fn remaining_rejections_are_fixed_0a000_without_leaking() {
    type Row<'a> = (&'a str, &'a [&'a str], &'a str, String);
    let cases: Vec<Row> = vec![
        // tracked: #3691
        (
            "view-target",
            &["CREATE VIEW vw AS SELECT id, body FROM t"],
            ADD_EXTRA,
            "EXPLAIN MERGE INTO vw USING u ON vw.id = u.id WHEN MATCHED THEN DELETE".to_string(),
        ),
        // tracked: #3691
        (
            "view-source",
            &["CREATE VIEW vw AS SELECT id, body FROM u"],
            ADD_EXTRA,
            "EXPLAIN MERGE INTO t USING vw ON t.id = vw.id WHEN MATCHED THEN DELETE".to_string(),
        ),
        // tracked: #3691
        (
            "subquery-source",
            &[],
            ADD_EXTRA,
            "EXPLAIN MERGE INTO t USING (SELECT id, body FROM u) AS q ON t.id = q.id WHEN MATCHED THEN DELETE"
                .to_string(),
        ),
        // tracked: #3784
        (
            "removed",
            &["CREATE SEQUENCE q"],
            "ALTER TABLE t RENAME TO t_rn ;; ALTER TABLE t_rn RENAME TO t",
            format!("EXPLAIN {M_DEL}"),
        ),
        // intentional: docs/design/explicit-transaction.md
        ("schema-changed", &[], "CREATE SCHEMA s1 CREATE TABLE s1t (k INTEGER)", format!("EXPLAIN {M_DEL}")),
        // intentional: docs/design/explicit-transaction.md
        ("guarded", &[], "CREATE ROLE rx", format!("EXPLAIN {M_DEL}")),
    ];
    for (label, setup, ddl, sql) in cases {
        let run = |seed_rows: bool| {
            let (core, _g) = new_core(&format!("sql3778-rej-{label}-{seed_rows}"));
            for s in SETUP.iter().take(2) {
                auto(&core, "alice", s);
            }
            if seed_rows {
                auto(
                    &core,
                    "bob",
                    "INSERT INTO t (id, n, body) VALUES (1, 1, 'bob') USING OPERATION_ID 'b1'",
                );
            }
            for q in setup {
                auto(&core, "alice", q);
            }
            let mut s = ddl_session();
            let mut t = core.new_session_transaction();
            tx_ok(&core, &mut s, &mut t, "BEGIN");
            tx_ok(&core, &mut s, &mut t, ddl);
            let e = tx(&core, "alice", &mut s, &mut t, &sql).expect_err(label);
            assert_eq!(t.status(), TransactionStatus::Failed, "{label}");
            let _ = tx(&core, "alice", &mut s, &mut t, "ROLLBACK");
            (e.wire_code(), e.to_string())
        };
        let (code, msg) = run(false);
        assert_eq!(code, "0A000", "{label}: {msg}");
        assert_eq!((code, msg.clone()), run(true), "{label}");
        for needle in ["alice", "bob", "carol", "extra"] {
            assert!(!msg.contains(needle), "{label}: {msg}");
        }
    }
}

#[test]
fn three_tenants_do_not_cross_and_uncommitted_state_is_invisible() {
    let mut results = Vec::new();
    for with_others in [false, true] {
        let (core, _g) = seeded(&format!("sql3778-ten-{with_others}"));
        if with_others {
            for tenant in ["bob", "carol"] {
                for sql in [
                    "INSERT INTO t (id, n, body) VALUES (1, 99, 'z') USING OPERATION_ID 'o-t1'",
                    "INSERT INTO t (id, n, body) VALUES (9, 99, 'z') USING OPERATION_ID 'o-t9'",
                    "INSERT INTO u (id, body) VALUES (1, 'z') USING OPERATION_ID 'o-u1'",
                ] {
                    auto(&core, tenant, sql);
                }
            }
        }
        let mut s = ddl_session();
        let mut t = core.new_session_transaction();
        tx_ok(&core, &mut s, &mut t, "BEGIN");
        tx_ok(&core, &mut s, &mut t, ADD_EXTRA);
        let by_src = tx_obs(
            &core,
            &mut s,
            &mut t,
            &format!("{ANALYZE}{M_BY_SRC} RETURNING t.id"),
        )
        .expect("analyze");
        let upd = tx_obs(&core, &mut s, &mut t, &format!("{ANALYZE}{M_RET}")).expect("analyze");
        // 未コミットの変更は別セッション・別テナントから見えない。
        for tenant in ["alice", "bob", "carol"] {
            let e = auto_obs(&core, tenant, "SELECT extra FROM t").expect_err("invisible");
            assert_eq!(e.0, "42703", "{tenant}");
        }
        tx_ok(&core, &mut s, &mut t, "COMMIT");
        assert!(auto_obs(&core, "alice", "SELECT extra FROM t").is_ok());
        let after_alice = auto_obs(&core, "alice", READ_T);
        if with_others {
            // 他テナントの行は消えない。
            for tenant in ["bob", "carol"] {
                let rows = auto_obs(&core, tenant, "SELECT id FROM t ORDER BY id").expect("ok");
                assert_eq!(rows.matches("SignedInteger").count(), 2, "{tenant}: {rows}");
            }
        }
        results.push((by_src, upd, after_alice));
    }
    assert_eq!(
        results[0], results[1],
        "alice's response depends on other tenants"
    );
}
