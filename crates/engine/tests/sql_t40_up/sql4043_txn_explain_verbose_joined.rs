//! DDL を積んだ明示トランザクションでの結合形 DML・`MERGE` の `EXPLAIN (VERBOSE)`（SQL-80・SQL-76 のポインタ、
//! Issue #4043。設計記録: `docs/design/explicit-transaction.md`「#4043 の実装記録」）の結合テスト。
//!
//! 基準（オラクル）は「同じ DDL を autocommit で先に確定させた世界の、DDL を積んでいない Tx」。`output:` の列導出が
//! 共有 write txn を読むことと、世代キャッシュへ載らないこと（V4）・3 テナントの非交差・残る拒否の固定文言を確かめる。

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
    let a = norm(in_tx_world("sql4043-tx", ddls, sql));
    let b = norm(oracle_world("sql4043-oracle", ddls, sql));
    assert_eq!(a, b, "{ddls:?} / {sql}");
    a
}
const ADD_EXTRA: &str = "ALTER TABLE t ADD COLUMN extra TEXT";
const V: &str = "EXPLAIN (VERBOSE) ";
const UPD_RET: &str =
    "UPDATE t SET extra = u.body FROM u WHERE t.id = u.id RETURNING t.id, t.extra";
const DEL_RET: &str = "DELETE FROM t USING u WHERE t.id = u.id RETURNING t.extra";
const M_RET: &str = "MERGE INTO t USING u ON t.id = u.id WHEN MATCHED THEN UPDATE SET extra = u.body RETURNING t.id, t.extra";
const M_DEL: &str = "MERGE INTO t USING u ON t.id = u.id WHEN MATCHED THEN DELETE";
const M_INS: &str = "MERGE INTO t USING u ON t.id = u.id WHEN NOT MATCHED THEN INSERT (id, n, body) VALUES (u.id, 0, u.body)";

/// 計画の行を 1 行ずつ Debug 文字列で取り出す。
fn rows<'a>(
    core: &'a EngineCore,
    s: &mut SessionState,
    t: &mut SessionTransaction<'a>,
    sql: &str,
) -> Vec<String> {
    match tx(core, "alice", s, t, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}")) {
        SqlOutcome::Explain(res) => res.rows.iter().map(|r| format!("{r:?}")).collect(),
        other => panic!("{sql}: {other:?}"),
    }
}

#[test]
fn verbose_agrees_with_committed_world_per_ddl() {
    let ddls: [&[&str]; 4] = [
        &[ADD_EXTRA],
        &["CREATE TABLE u2 (id BIGINT PRIMARY KEY, extra TEXT)"],
        &["CREATE INDEX t_body ON t (body)"],
        &["CREATE INDEX t_body2 ON t (body)", "DROP INDEX t_body2"],
    ];
    let stmts = [
        "UPDATE t SET body = u.body FROM u WHERE t.id = u.id",
        "UPDATE t SET body = u.body FROM u WHERE t.id = u.id RETURNING t.id, u.body",
        "DELETE FROM t USING u WHERE t.id = u.id",
        "DELETE FROM t USING u WHERE t.id = u.id RETURNING t.id",
        M_DEL,
        M_INS,
        "MERGE INTO t USING u ON t.id = u.id WHEN MATCHED THEN UPDATE SET body = u.body RETURNING t.id",
    ];
    for ddl in ddls {
        for stmt in stmts {
            for prefix in [V, "EXPLAIN VERBOSE "] {
                let r = agree(ddl, &format!("{prefix}{stmt}"));
                assert!(r.is_ok(), "{ddl:?} / {stmt}: {r:?}");
            }
        }
    }
}

#[test]
fn output_lists_columns_added_in_the_same_transaction() {
    for stmt in [UPD_RET, DEL_RET, M_RET] {
        let sql = format!("{V}{stmt}");
        let r = agree(&[ADD_EXTRA], &sql).expect("ok");
        assert!(r.contains("output:") && r.contains("extra"), "{sql}: {r}");
        // 確定済みカタログ（DDL なし）には extra が無い。黙って古い列を読んでいない対照。
        let before = oracle_world("sql4043-before", &[], &sql).expect_err(&sql);
        assert_eq!(before.0, "42703", "{sql}");
    }
    // 同じ Tx で作った表を source・対象の両側に使う。
    let ddl = ["CREATE TABLE v (id BIGINT PRIMARY KEY, extra TEXT)"];
    for stmt in [
        "UPDATE v SET extra = u.body FROM u WHERE v.id = u.id RETURNING v.extra",
        "DELETE FROM v USING t WHERE v.id = t.id RETURNING v.extra",
        "UPDATE t SET body = v.extra FROM v WHERE t.id = v.id RETURNING t.body",
        "MERGE INTO v USING u ON v.id = u.id WHEN MATCHED THEN UPDATE SET extra = u.body RETURNING v.extra",
        "MERGE INTO t USING v ON t.id = v.id WHEN MATCHED THEN UPDATE SET body = v.extra RETURNING t.body",
    ] {
        let r = agree(&ddl, &format!("{V}{stmt}")).expect("ok");
        assert!(r.contains("output:"), "{stmt}: {r}");
    }
}

#[test]
fn verbose_plan_matches_plain_explain() {
    let (core, _g) = seeded("sql4043-plain");
    let mut s = ddl_session();
    let mut t = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut t, "BEGIN");
    tx_ok(&core, &mut s, &mut t, ADD_EXTRA);
    for stmt in [UPD_RET, DEL_RET, M_RET] {
        let plain = rows(&core, &mut s, &mut t, &format!("EXPLAIN {stmt}"));
        let verbose = rows(&core, &mut s, &mut t, &format!("{V}{stmt}"));
        let stripped: Vec<String> = verbose
            .iter()
            .filter(|l| !l.contains("output:"))
            .cloned()
            .collect();
        assert!(verbose.len() > stripped.len(), "{stmt}: {verbose:?}");
        assert_eq!(stripped, plain, "{stmt}");
    }
    tx_ok(&core, &mut s, &mut t, "ROLLBACK");
}

#[test]
fn dropped_table_and_column_agree() {
    let r = agree(&["DROP TABLE u"], &format!("{V}{DEL_RET}"));
    assert_eq!(r.expect_err("dropped").0, "42P01");
    let r = agree(&["DROP TABLE u"], &format!("{V}{M_DEL}"));
    assert_eq!(r.expect_err("dropped").0, "42P01");
    let r = agree(
        &["ALTER TABLE t DROP COLUMN body"],
        &format!("{V}UPDATE t SET n = 1 FROM u WHERE t.id = u.id RETURNING t.body"),
    );
    assert_eq!(r.expect_err("dropped column").0, "42703");
}

#[test]
fn generation_cache_is_not_polluted() {
    let (core, _g) = seeded("sql4043-v4");
    let baseline: Vec<Obs> = [UPD_RET, M_RET]
        .iter()
        .map(|st| auto_obs(&core, "alice", &format!("{V}{st}")))
        .collect();
    assert!(baseline.iter().all(|b| b.is_err()));
    let mut s = ddl_session();
    let mut t = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut t, "BEGIN");
    tx_ok(&core, &mut s, &mut t, ADD_EXTRA);
    for st in [UPD_RET, DEL_RET, M_RET] {
        let r = tx_obs(&core, &mut s, &mut t, &format!("{V}{st}")).expect("in tx");
        assert!(r.contains("extra"), "{r}");
    }
    tx_ok(&core, &mut s, &mut t, "ROLLBACK");
    let after: Vec<Obs> = [UPD_RET, M_RET]
        .iter()
        .map(|st| auto_obs(&core, "alice", &format!("{V}{st}")))
        .collect();
    assert_eq!(after, baseline);
    // 新しい Tx（DDL なし）にも extra は見えない。
    let mut s2 = SessionState::default();
    let mut t2 = core.new_session_transaction();
    tx_ok(&core, &mut s2, &mut t2, "BEGIN");
    let r = tx_obs(&core, &mut s2, &mut t2, &format!("{V}{UPD_RET}")).expect_err("no extra");
    assert_eq!(r.0, "42703");
    let _ = tx(&core, "alice", &mut s2, &mut t2, "ROLLBACK");
    // SAVEPOINT の巻き戻しで extra が消える。
    let mut s = ddl_session();
    let mut t = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut t, "BEGIN");
    tx_ok(&core, &mut s, &mut t, "SAVEPOINT sp0");
    tx_ok(&core, &mut s, &mut t, ADD_EXTRA);
    let r = tx_obs(&core, &mut s, &mut t, &format!("{V}{DEL_RET}")).expect("with extra");
    assert!(r.contains("extra"), "{r}");
    tx_ok(&core, &mut s, &mut t, "ROLLBACK TO sp0");
    let r = tx_obs(&core, &mut s, &mut t, &format!("{V}{DEL_RET}"));
    assert!(r.is_err(), "{r:?}");
    let _ = tx(&core, "alice", &mut s, &mut t, "ROLLBACK");
}

#[test]
fn three_tenants_do_not_cross() {
    let mut results = Vec::new();
    for with_others in [false, true] {
        let (core, _g) = seeded(&format!("sql4043-ten-{with_others}"));
        if with_others {
            for tenant in ["bob", "carol"] {
                for sql in [
                    "INSERT INTO t (id, n, body) VALUES (1, 99, 'z') USING OPERATION_ID 'o-t1'",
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
        let obs: Vec<Obs> = [UPD_RET, DEL_RET, M_RET]
            .iter()
            .map(|st| tx_obs(&core, &mut s, &mut t, &format!("{V}{st}")))
            .collect();
        let _ = tx(&core, "alice", &mut s, &mut t, "ROLLBACK");
        // 未コミットの列は別セッション（autocommit）から見えない。
        let e = auto_obs(&core, "alice", "SELECT extra FROM t").expect_err("invisible");
        assert_eq!(e.0, "42703");
        results.push(obs);
    }
    assert_eq!(results[0], results[1]);
    assert!(results[0].iter().all(|o| o.is_ok()));
}

#[test]
fn verbose_writes_nothing_and_leaves_the_ledger_unused() {
    let (core, _g) = seeded("sql4043-ledger");
    let before = auto_obs(&core, "alice", READ_T);
    let mut s = ddl_session();
    let mut t = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut t, "BEGIN");
    tx_ok(&core, &mut s, &mut t, ADD_EXTRA);
    tx_ok(
        &core,
        &mut s,
        &mut t,
        &format!("{V}DELETE FROM t USING u WHERE t.id = u.id USING OPERATION_ID 'op-v'"),
    );
    tx_ok(
        &core,
        &mut s,
        &mut t,
        "DELETE FROM t USING u WHERE t.id = u.id USING OPERATION_ID 'op-v'",
    );
    tx_ok(&core, &mut s, &mut t, "ROLLBACK");
    assert_eq!(auto_obs(&core, "alice", READ_T), before);
}

// tracked: #3691, #3533, #3784
// intentional: docs/design/explicit-transaction.md
#[test]
fn remaining_verbose_rejections_are_fixed_0a000_without_leaking() {
    type Row<'a> = (&'a str, &'a [&'a str], &'a str, String);
    let jd = "UPDATE t SET body = u.body FROM u WHERE t.id = u.id";
    let cases: Vec<Row> = vec![
        // tracked: #3691
        (
            "subquery-source",
            &[],
            ADD_EXTRA,
            format!("{V}MERGE INTO t USING (SELECT id, body FROM u) AS q ON t.id = q.id WHEN MATCHED THEN DELETE"),
        ),
        // tracked: #3691
        (
            "view-target",
            &["CREATE VIEW vw AS SELECT id, body FROM t"],
            ADD_EXTRA,
            format!("{V}MERGE INTO vw USING u ON vw.id = u.id WHEN MATCHED THEN DELETE"),
        ),
        // tracked: #3691
        (
            "view-source",
            &["CREATE VIEW vw AS SELECT id, body FROM u"],
            ADD_EXTRA,
            format!("{V}UPDATE t SET body = vw.body FROM vw WHERE t.id = vw.id"),
        ),
        // tracked: #3784
        (
            "removed-join",
            &["CREATE SEQUENCE q"],
            "ALTER TABLE t RENAME TO t_rn ;; ALTER TABLE t_rn RENAME TO t",
            format!("{V}{jd}"),
        ),
        // tracked: #3784
        (
            "removed-merge",
            &["CREATE SEQUENCE q"],
            "ALTER TABLE t RENAME TO t_rn ;; ALTER TABLE t_rn RENAME TO t",
            format!("{V}{M_DEL}"),
        ),
        // intentional: docs/design/explicit-transaction.md
        ("schema-join", &[], "CREATE SCHEMA s1 CREATE TABLE s1t (k INTEGER)", format!("{V}{jd}")),
        // intentional: docs/design/explicit-transaction.md
        ("schema-merge", &[], "CREATE SCHEMA s1 CREATE TABLE s1t (k INTEGER)", format!("{V}{M_DEL}")),
        // intentional: docs/design/explicit-transaction.md
        ("guarded-join", &[], "CREATE ROLE rx", format!("{V}{jd}")),
        // intentional: docs/design/explicit-transaction.md
        ("guarded-merge", &[], "CREATE ROLE rx", format!("{V}{M_DEL}")),
    ];
    for (label, setup, ddl, sql) in cases {
        let run = |seed_rows: bool| {
            let (core, _g) = new_core(&format!("sql4043-rej-{label}-{seed_rows}"));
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
