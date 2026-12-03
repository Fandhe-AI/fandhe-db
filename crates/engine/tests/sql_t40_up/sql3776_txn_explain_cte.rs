//! DDL を積んだ明示トランザクションでの具体化経路・再帰 CTE・CTE／派生表を入力にする JOIN の
//! 読み取りと `EXPLAIN [ANALYZE]`（SQL-75・SQL-76・SQL-80・SQL-62・SQL-35 のポインタ、Issue #3776。
//! 設計記録: `docs/design/explicit-transaction.md`「#3776 の実装記録」）の結合テスト。
//!
//! 基準（オラクル）は「同じ DDL を autocommit で先に確定させた世界の、DDL を積んでいない Tx」。各観測は 1 本の Tx の
//! 中で 1 文だけを流す。両世界の一致に加え、行の値・件数・SQLSTATE を絶対値でも固定する。

use engine::core::EngineCore;
use engine::interrupt::{DeadlineScope, StatementDeadline};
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

/// 観測値。計画の行は `|` 区切り、問い合わせは列名と行の値、エラーは `(SQLSTATE, 文言)`。
fn observe(r: Result<SqlOutcome, SqlSurfaceError>) -> Obs {
    match r {
        Ok(SqlOutcome::Explain(res)) => Ok(format!("{:?}", res.rows)),
        Ok(SqlOutcome::Query(res)) => Ok(format!("{:?}", res.rows)),
        Ok(other) => panic!("unexpected outcome {other:?}"),
        Err(e) => Err((e.wire_code(), e.to_string())),
    }
}

const SETUP: [&str; 4] = [
    "CREATE TABLE t (id BIGINT PRIMARY KEY, n INTEGER, body TEXT)",
    "CREATE TABLE u (id BIGINT PRIMARY KEY, body TEXT)",
    "INSERT INTO t (id, n, body) VALUES (1, 10, 'a'), (2, 20, 'b'), (3, 30, 'c') USING OPERATION_ID 'op-t'",
    "INSERT INTO u (id, body) VALUES (1, 'x'), (2, 'y') USING OPERATION_ID 'op-u'",
];

fn seeded(label: &str) -> (EngineCore, CleanupGuard) {
    let (core, g) = new_core(label);
    for s in SETUP {
        auto(&core, "alice", s);
    }
    (core, g)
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

/// 両世界の一致を確かめて観測値を返す。write txn 上の集計・走査は可視ビットマップのキャッシュを使わず
/// `full_scan` と表示される（V4。sql3721・sql3775 と同じ正規化）。
fn agree(ddls: &[&str], sql: &str) -> Obs {
    let norm = |o: Obs| o.map(|x| x.replace("visible_bitmap_cache", "full_scan"));
    let a = norm(in_tx_world("sql3776-tx", ddls, sql));
    let b = norm(oracle_world("sql3776-oracle", ddls, sql));
    assert_eq!(a, b, "{ddls:?} / {sql}");
    a
}

const ANALYZE: &str = "EXPLAIN (ANALYZE, TIMING OFF, SUMMARY OFF) ";

const SHAPES: [&str; 8] = [
    // 具体化 CTE（LIMIT で強制）・集計
    "WITH c AS (SELECT id, n FROM t ORDER BY n LIMIT 2) SELECT id, n FROM c ORDER BY id",
    "WITH c AS (SELECT n, count(*) AS k FROM t GROUP BY n) SELECT n, k FROM c ORDER BY n",
    // 再帰 CTE（UNION ALL・UNION）
    "WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 4) SELECT x FROM r",
    "WITH RECURSIVE r(x) AS (SELECT id FROM t UNION SELECT x + 1 FROM r WHERE x < 5) SELECT x FROM r ORDER BY x",
    // CTE・派生表を入力にする JOIN
    "WITH c AS (SELECT id, n FROM t) SELECT c.id, u.body FROM c JOIN u ON c.id = u.id",
    "SELECT d.id, u.body FROM (SELECT id, n FROM t) d JOIN u ON d.id = u.id",
    // 比較用のインライン CTE
    "WITH c AS (SELECT id, n FROM t) SELECT id, n FROM c WHERE n > 10 ORDER BY id",
    // 別表（DROP 対象）を読む具体化 CTE
    "WITH c AS (SELECT id, body FROM u ORDER BY id LIMIT 5) SELECT id FROM c",
];

#[test]
fn every_shape_agrees_with_the_committed_world_per_ddl_and_statement() {
    let ddls: [&[&str]; 6] = [
        &["ALTER TABLE t ADD COLUMN extra TEXT"],
        &["CREATE TABLE u2 (id BIGINT PRIMARY KEY, extra TEXT)"],
        &["CREATE INDEX t_body ON t (body)"],
        &["CREATE INDEX t_body2 ON t (body)", "DROP INDEX t_body2"],
        &["DROP TABLE u"],
        &["ALTER TABLE t ALTER COLUMN n TYPE BIGINT"],
    ];
    for d in ddls {
        for shape in SHAPES {
            for pre in ["", "EXPLAIN ", ANALYZE, "EXPLAIN (FORMAT JSON) "] {
                let _ = agree(d, &format!("{pre}{shape}"));
            }
        }
    }
}

#[test]
fn rows_and_counts_are_pinned_as_absolute_values() {
    let add = ["ALTER TABLE t ADD COLUMN extra TEXT"];
    let r = agree(&add, SHAPES[0]).expect("ok");
    assert!(r.contains("SignedInteger(1), SignedInteger(10)"), "{r}");
    assert!(r.contains("SignedInteger(2), SignedInteger(20)"), "{r}");
    assert!(!r.contains("SignedInteger(3)"), "{r}");
    let r = agree(&add, SHAPES[2]).expect("ok");
    assert_eq!(r.matches("SignedInteger").count(), 4, "{r}");
    let r = agree(&add, SHAPES[4]).expect("ok");
    assert!(
        r.contains("Text(\"x\")") && r.contains("Text(\"y\")"),
        "{r}"
    );
    // `EXPLAIN ANALYZE` の実行結果の行数。
    for (shape, rows) in [
        (SHAPES[0], "actual_rows: 2"),
        (SHAPES[1], "actual_rows: 3"),
        (SHAPES[2], "actual_rows: 4"),
        (SHAPES[3], "actual_rows: 5"),
        (SHAPES[4], "actual_rows: 2"),
        (SHAPES[5], "actual_rows: 2"),
        (SHAPES[6], "actual_rows: 2"),
    ] {
        let p = agree(&add, &format!("{ANALYZE}{shape}")).expect("ok");
        assert!(p.contains(rows), "{shape}: {p}");
    }
    // 計画の分類。
    let p = agree(&add, &format!("EXPLAIN {}", SHAPES[3])).expect("ok");
    assert!(
        p.contains("cte_mode: recursive") && p.contains("union: distinct"),
        "{p}"
    );
    let p = agree(&add, &format!("EXPLAIN {}", SHAPES[4])).expect("ok");
    assert!(
        p.contains("cte_mode: materialized") && p.contains("relation: 2"),
        "{p}"
    );
    let p = agree(&add, &format!("EXPLAIN {}", SHAPES[5])).expect("ok");
    assert!(p.contains("cte_source: derived_table"), "{p}");
}

#[test]
fn bodies_read_columns_and_tables_created_in_the_same_tx() {
    let col = ["ALTER TABLE t ADD COLUMN extra TEXT"];
    for pre in ["", "EXPLAIN ", ANALYZE] {
        let sql = format!(
            "{pre}WITH c AS (SELECT id, extra FROM t ORDER BY id LIMIT 2) SELECT id, extra FROM c"
        );
        let r = agree(&col, &sql).expect("ok");
        assert!(!r.is_empty());
        let join = format!(
            "{pre}WITH c AS (SELECT id, extra FROM t) SELECT c.id, u.body FROM c JOIN u ON c.id = u.id"
        );
        agree(&col, &join).expect("ok");
        let rec = format!(
            "{pre}WITH RECURSIVE r(x, e) AS (SELECT id, extra FROM t UNION ALL SELECT x + 1, e FROM r WHERE x < 3) SELECT x FROM r"
        );
        agree(&col, &rec).expect("ok");
    }
    let new_table = ["CREATE TABLE u2 (id BIGINT PRIMARY KEY, extra TEXT)"];
    for pre in ["", "EXPLAIN ", ANALYZE] {
        let sql = format!(
            "{pre}WITH c AS (SELECT id, extra FROM u2 ORDER BY id LIMIT 2) SELECT id FROM c"
        );
        agree(&new_table, &sql).expect("ok");
        let join =
            format!("{pre}SELECT d.id FROM (SELECT id, extra FROM u2) d JOIN t ON d.id = t.id");
        agree(&new_table, &join).expect("ok");
        let rec = format!(
            "{pre}WITH RECURSIVE r(x) AS (SELECT id FROM u2 UNION ALL SELECT x + 1 FROM r WHERE x < 2) SELECT x FROM r"
        );
        agree(&new_table, &rec).expect("ok");
    }
    // 古い定義の世界（DDL なし）では列が無い。
    let e = oracle_world(
        "sql3776-nocol",
        &[],
        "WITH c AS (SELECT id, extra FROM t ORDER BY id LIMIT 2) SELECT id FROM c",
    )
    .expect_err("42703");
    assert_eq!(e.0, "42703");
}

#[test]
fn dropped_table_read_by_a_cte_is_42p01() {
    let drop = ["DROP TABLE u"];
    for pre in ["", "EXPLAIN ", ANALYZE] {
        for shape in [SHAPES[4], SHAPES[5], SHAPES[7]] {
            let e = agree(&drop, &format!("{pre}{shape}")).expect_err(shape);
            assert_eq!(e.0, "42P01", "{pre}{shape}");
        }
    }
    let e = agree(
        &drop,
        "WITH RECURSIVE r(x) AS (SELECT id FROM u UNION ALL SELECT x + 1 FROM r WHERE x < 2) SELECT x FROM r",
    )
    .expect_err("42P01");
    assert_eq!(e.0, "42P01");
}

// tracked: #3694
#[test]
fn verbose_of_cte_routes_stays_fixed_0a000_without_leaking() {
    let add = ["ALTER TABLE t ADD COLUMN extra TEXT"];
    for shape in [SHAPES[0], SHAPES[1], SHAPES[2], SHAPES[4], SHAPES[5]] {
        let e = in_tx_world(
            "sql3776-verbose",
            &add,
            &format!("EXPLAIN (VERBOSE) {shape}"),
        )
        .expect_err(shape);
        assert_eq!(e.0, "0A000", "{shape}");
        assert_eq!(
            e.1,
            "not supported inside an explicit transaction: this statement is not supported after DDL inside a transaction block yet"
        );
    }
}

// tracked: #3693
#[test]
fn removed_state_stays_fixed_0a000_regardless_of_existence() {
    let removed = [
        "DROP TABLE u",
        "CREATE TABLE u (id BIGINT PRIMARY KEY, body TEXT)",
    ];
    let mut messages = Vec::new();
    for sql in [
        // 対象が有る（t）場合と無い場合で文言が一致する。
        "WITH c AS (SELECT id FROM t ORDER BY id LIMIT 2) SELECT id FROM c",
        "EXPLAIN WITH c AS (SELECT id FROM t ORDER BY id LIMIT 2) SELECT id FROM c",
        "EXPLAIN WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 2) SELECT x FROM r",
    ] {
        let e = in_tx_world("sql3776-removed", &removed, sql).expect_err(sql);
        assert_eq!(e.0, "0A000", "{sql}");
        assert!(!e.1.contains("nope") && !e.1.contains(" t "), "{}", e.1);
        messages.push(e.1);
    }
    assert!(messages.windows(2).all(|w| w[0] == w[1]), "{messages:?}");
    // 無い表を指す文は、解析段が先に決めるため DDL を積まない世界と同じ `42P01`（存在しない対象の名前は出さない）。
    let e = in_tx_world(
        "sql3776-removed-nope",
        &removed,
        "WITH c AS (SELECT id FROM nope ORDER BY id LIMIT 2) SELECT id FROM c",
    )
    .expect_err("42P01");
    assert_eq!(e.0, "42P01");
}

// tracked: #3769
#[test]
fn view_inputs_stay_fixed_0a000() {
    let (core, _g) = seeded("sql3776-view");
    auto(
        &core,
        "alice",
        "CREATE VIEW v AS SELECT id, n FROM t ORDER BY n LIMIT 2",
    );
    let mut seen = Vec::new();
    for sql in [
        "SELECT id FROM v ORDER BY id",
        "EXPLAIN SELECT id FROM v ORDER BY id",
        "EXPLAIN (ANALYZE, TIMING OFF, SUMMARY OFF) SELECT id FROM v ORDER BY id",
    ] {
        let mut s2 = ddl_session();
        let mut t2 = core.new_session_transaction();
        tx_ok(&core, &mut s2, &mut t2, "BEGIN");
        tx_ok(
            &core,
            &mut s2,
            &mut t2,
            "ALTER TABLE t ADD COLUMN extra TEXT",
        );
        let e = tx_obs(&core, &mut s2, &mut t2, sql).expect_err(sql);
        assert_eq!(e.0, "0A000", "{sql}");
        seen.push(e.1);
        let _ = tx(&core, "alice", &mut s2, &mut t2, "ROLLBACK");
    }
    assert!(seen.windows(2).all(|w| w[0] == w[1]), "{seen:?}");
}

#[test]
fn rewind_and_failure_leave_no_partial_state() {
    let (core, _g) = seeded("sql3776-rewind");
    let q = "WITH c AS (SELECT id, extra FROM t ORDER BY id LIMIT 2) SELECT id, extra FROM c";
    let mut s = ddl_session();
    let mut t = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut t, "BEGIN");
    tx_ok(&core, &mut s, &mut t, "SAVEPOINT a");
    tx_ok(&core, &mut s, &mut t, "ALTER TABLE t ADD COLUMN extra TEXT");
    assert!(tx_obs(&core, &mut s, &mut t, q).is_ok());
    assert!(tx_obs(&core, &mut s, &mut t, &format!("EXPLAIN {q}")).is_ok());
    // 失敗した文は Failed にする。
    let e = tx_obs(
        &core,
        &mut s,
        &mut t,
        "WITH RECURSIVE r(x) AS (SELECT id FROM nope UNION ALL SELECT x + 1 FROM r WHERE x < 2) SELECT x FROM r",
    )
    .expect_err("42P01");
    assert_eq!(e.0, "42P01");
    assert_eq!(t.status(), TransactionStatus::Failed);
    tx_ok(&core, &mut s, &mut t, "ROLLBACK TO a");
    assert_eq!(t.status(), TransactionStatus::InTransaction);
    let e = tx_obs(&core, &mut s, &mut t, q).expect_err("column gone");
    assert_eq!(e.0, "42703");
    tx_ok(&core, &mut s, &mut t, "ROLLBACK TO a");
    // 積み直し。
    tx_ok(
        &core,
        &mut s,
        &mut t,
        "ALTER TABLE t ADD COLUMN extra2 TEXT",
    );
    let again = tx_obs(
        &core,
        &mut s,
        &mut t,
        "WITH c AS (SELECT id, extra2 FROM t ORDER BY id LIMIT 2) SELECT id, extra2 FROM c",
    );
    assert!(again.is_ok(), "{again:?}");
    tx_ok(&core, &mut s, &mut t, "ROLLBACK");
    let e = auto_obs(&core, "alice", q).expect_err("rolled back");
    assert_eq!(e.0, "42703");
    // COMMIT の後にだけ見える。
    let mut s = ddl_session();
    let mut t = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut t, "BEGIN");
    tx_ok(&core, &mut s, &mut t, "ALTER TABLE t ADD COLUMN extra TEXT");
    assert!(tx_obs(&core, &mut s, &mut t, q).is_ok());
    tx_ok(&core, &mut s, &mut t, "COMMIT");
    assert!(auto_obs(&core, "alice", q).is_ok());
}

#[test]
fn uncommitted_state_is_invisible_to_other_sessions_and_tenants() {
    let (core, _g) = seeded("sql3776-vis");
    for tenant in ["bob", "carol"] {
        auto(
            &core,
            tenant,
            &format!(
                "INSERT INTO t (id, n, body) VALUES (1, 99, 'z') USING OPERATION_ID 'op-{tenant}'"
            ),
        );
    }
    let q = "WITH c AS (SELECT id, extra FROM t ORDER BY id LIMIT 2) SELECT id, extra FROM c";
    let mut s = ddl_session();
    let mut t = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut t, "BEGIN");
    tx_ok(&core, &mut s, &mut t, "ALTER TABLE t ADD COLUMN extra TEXT");
    let inside = tx_obs(&core, &mut s, &mut t, q).expect("ok");
    assert!(inside.contains("SignedInteger(1)") && inside.contains("SignedInteger(2)"));
    assert!(!inside.contains("99"), "{inside}");
    for tenant in ["alice", "bob", "carol"] {
        let e = auto_obs(&core, tenant, q).expect_err("column not visible");
        assert_eq!(e.0, "42703", "{tenant}");
    }
    tx_ok(&core, &mut s, &mut t, "COMMIT");
    assert!(auto_obs(&core, "alice", q).is_ok());
    // 表の定義は全テナント共通のため COMMIT の後は bob にも見え、行は bob 自身の 1 行だけ。
    let bob = auto_obs(&core, "bob", q).expect("bob");
    assert_eq!(bob.matches("SignedInteger").count(), 1, "{bob}");
}

#[test]
fn other_tenants_objects_do_not_change_alice_answers() {
    let stmts = [
        "WITH c AS (SELECT id FROM s.t ORDER BY id LIMIT 2) SELECT id FROM c",
        "EXPLAIN WITH c AS (SELECT id FROM s.t ORDER BY id LIMIT 2) SELECT id FROM c",
        "EXPLAIN (ANALYZE, TIMING OFF, SUMMARY OFF) WITH RECURSIVE r(x) AS (SELECT id FROM s.t UNION ALL SELECT x + 1 FROM r WHERE x < 2) SELECT x FROM r",
        "WITH c AS (SELECT id FROM s.t) SELECT c.id FROM c JOIN u ON c.id = u.id",
        "WITH c AS (SELECT id, n FROM t ORDER BY id LIMIT 5) SELECT id, n FROM c ORDER BY id",
        "EXPLAIN (ANALYZE, TIMING OFF, SUMMARY OFF) WITH c AS (SELECT id, n FROM t ORDER BY id LIMIT 5) SELECT id, n FROM c ORDER BY id",
    ];
    let ddl = "ALTER TABLE t ADD COLUMN extra TEXT";
    let run_world = |label: &str, others: bool| -> Vec<Obs> {
        let (core, _g) = seeded(label);
        if others {
            for tenant in ["bob", "carol"] {
                auto(&core, tenant, "CREATE SCHEMA s");
                auto(
                    &core,
                    tenant,
                    "CREATE TABLE s.t (id BIGINT PRIMARY KEY, n INTEGER)",
                );
                auto(
                    &core,
                    tenant,
                    &format!("INSERT INTO t (id, n, body) VALUES (1, 77, 'o'), (9, 78, 'p') USING OPERATION_ID 'op-{tenant}'"),
                );
            }
        }
        stmts
            .iter()
            .map(|sql| {
                let mut s = ddl_session();
                let mut t = core.new_session_transaction();
                tx_ok(&core, &mut s, &mut t, "BEGIN");
                tx_ok(&core, &mut s, &mut t, ddl);
                let r = tx_obs(&core, &mut s, &mut t, sql);
                let _ = tx(&core, "alice", &mut s, &mut t, "ROLLBACK");
                r
            })
            .collect()
    };
    let alone = run_world("sql3776-alone", false);
    let crowd = run_world("sql3776-crowd", true);
    assert_eq!(alone, crowd);
    // 他テナントの SCHEMA のオブジェクトを指した文は、誰も持たない世界と同じ失敗になる。
    for r in &alone[..3] {
        assert_eq!(r.as_ref().expect_err("no such schema object").0, "3F000");
    }
    // 結合の入力に SCHEMA 修飾の本文を置く形は構文の段で拒否される（DDL・他テナントの有無によらない）。
    assert_eq!(alone[3].as_ref().expect_err("syntax").0, "42601");
    let rows = alone[4].as_ref().expect("ok");
    assert_eq!(rows.matches("SignedInteger").count(), 6, "{rows}");
    assert!(!rows.contains("77") && !rows.contains("78"), "{rows}");
    assert!(alone[5].as_ref().expect("ok").contains("actual_rows: 3"));
}

#[test]
fn rollback_reuse_of_a_generation_does_not_leak_to_other_sessions() {
    let (core, _g) = seeded("sql3776-v4");
    let q = "WITH c AS (SELECT id, extra FROM t ORDER BY id LIMIT 2) SELECT id, extra FROM c";
    let plan = format!("EXPLAIN {q}");
    for _ in 0..2 {
        let mut s = ddl_session();
        let mut t = core.new_session_transaction();
        tx_ok(&core, &mut s, &mut t, "BEGIN");
        tx_ok(&core, &mut s, &mut t, "ALTER TABLE t ADD COLUMN extra TEXT");
        assert!(tx_obs(&core, &mut s, &mut t, &plan).is_ok());
        assert!(tx_obs(&core, &mut s, &mut t, q).is_ok());
        tx_ok(&core, &mut s, &mut t, "ROLLBACK");
        for sql in [q, plan.as_str()] {
            assert_eq!(auto_obs(&core, "alice", sql).expect_err(sql).0, "42703");
        }
    }
}

#[test]
fn expired_deadline_on_recursive_analyze_leaves_no_partial_effect() {
    let (core, _g) = seeded("sql3776-cancel");
    let probe = "WITH c AS (SELECT id, extra FROM t ORDER BY id LIMIT 3) SELECT id, extra FROM c";
    let heavy = "EXPLAIN (ANALYZE, TIMING OFF, SUMMARY OFF) WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 50) SELECT x FROM r";
    let mut s = ddl_session();
    let mut t = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut t, "BEGIN");
    tx_ok(&core, &mut s, &mut t, "ALTER TABLE t ADD COLUMN extra TEXT");
    tx_ok(&core, &mut s, &mut t, "SAVEPOINT sp");
    let before = tx_obs(&core, &mut s, &mut t, probe);
    assert!(before.is_ok());
    let r = {
        let _g = DeadlineScope::install(StatementDeadline::at(std::time::Instant::now()));
        tx_obs(&core, &mut s, &mut t, heavy)
    };
    let e = r.expect_err("deadline");
    assert_eq!(e.0, "57014");
    assert_eq!(t.status(), TransactionStatus::Failed);
    tx_ok(&core, &mut s, &mut t, "ROLLBACK TO sp");
    assert_eq!(t.status(), TransactionStatus::InTransaction);
    assert_eq!(tx_obs(&core, &mut s, &mut t, probe), before);
    let done = tx_obs(&core, &mut s, &mut t, heavy).expect("completes without a deadline");
    assert!(done.contains("actual_rows: 50"), "{done}");
    tx_ok(&core, &mut s, &mut t, "ROLLBACK");
}
/// 拡張クエリ（Parse → Bind → Describe → Execute）の観測値と Describe の列。
fn extended_world(
    label: &str,
    ddl_in_tx: bool,
    ddl: &str,
    sql: &str,
) -> (Obs, Result<String, String>) {
    let (core, _g) = seeded(label);
    let mut s = ddl_session();
    assert!(s.bind_resolution_tenant("alice"));
    if !ddl_in_tx {
        auto(&core, "alice", ddl);
    }
    let mut t = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut t, "BEGIN");
    if ddl_in_tx {
        tx_ok(&core, &mut s, &mut t, ddl);
    }
    let fail = |e: SqlSurfaceError| (e.wire_code(), e.to_string());
    let steps = (|| {
        let prepared = std::sync::Arc::new(
            core.parse_sql_prepared_with_declared_in_txn(&s, &t, sql, &[])
                .map_err(fail)?,
        );
        let refreshed = core
            .refresh_prepared_in_txn(&s, &t, &prepared)
            .map_err(fail)?;
        let parsed = core
            .bind_refreshed_in_txn(&s, &t, &refreshed, &[])
            .map_err(fail)?;
        core.describe_parsed_in_txn(&s, &t, &parsed).map_err(fail)?;
        let d = core
            .describe_prepared_in_txn(&s, &t, &refreshed)
            .map(|c| format!("{c:?}"))
            .map_err(|e| format!("{}: {e}", e.wire_code()));
        Ok::<_, (&'static str, String)>((refreshed, parsed, d))
    })();
    let out = match steps {
        Ok((refreshed, parsed, d)) => {
            let r =
                core.execute_prepared_in_txn(&ctx("alice"), &mut s, &mut t, &refreshed, &parsed);
            (observe(r), d)
        }
        Err(e) => {
            let d = Err(format!("{}: {}", e.0, e.1));
            (Err(e), d)
        }
    };
    let _ = tx(&core, "alice", &mut s, &mut t, "ROLLBACK");
    out
}

#[test]
fn extended_query_agrees_with_the_committed_world() {
    let ddl = "ALTER TABLE t ADD COLUMN extra TEXT";
    let norm = |o: Obs| o.map(|x| x.replace("visible_bitmap_cache", "full_scan"));
    for shape in SHAPES {
        for pre in ["", "EXPLAIN ", ANALYZE] {
            let sql = format!("{pre}{shape}");
            let (a, da) = extended_world("sql3776-ext-tx", true, ddl, &sql);
            let (b, db) = extended_world("sql3776-ext-oracle", false, ddl, &sql);
            assert_eq!(norm(a.clone()), norm(b), "{sql}");
            assert_eq!(da, db, "describe: {sql}");
            assert!(a.is_ok(), "{sql}: {a:?}");
        }
    }
}
