//! DDL を積んだ明示トランザクションでの具体化経路・再帰 CTE・CTE／派生表を入力にする JOIN の `EXPLAIN (VERBOSE)`
//! （SQL-80・SQL-76・SQL-62・SQL-35 のポインタ、Issue #4044。設計記録: `docs/design/explicit-transaction.md`
//! 「#4044 の実装記録」）の結合テスト。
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
    let a = norm(in_tx_world("sql4044-tx", ddls, sql));
    let b = norm(oracle_world("sql4044-oracle", ddls, sql));
    assert_eq!(a, b, "{ddls:?} / {sql}");
    a
}
const ADD_EXTRA: &str = "ALTER TABLE t ADD COLUMN extra TEXT";
const V: &str = "EXPLAIN (VERBOSE) ";

const SHAPES: [&str; 7] = [
    "WITH c AS (SELECT id, n FROM t ORDER BY n LIMIT 2) SELECT id, n FROM c ORDER BY id",
    "WITH c AS (SELECT n, count(*) AS k FROM t GROUP BY n) SELECT n, k FROM c ORDER BY n",
    "WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 4) SELECT x FROM r",
    "WITH RECURSIVE r(x) AS (SELECT id FROM t UNION SELECT x + 1 FROM r WHERE x < 5) SELECT x FROM r ORDER BY x",
    "WITH c AS (SELECT id, n FROM t) SELECT c.id, u.body FROM c JOIN u ON c.id = u.id",
    "SELECT d.id, u.body FROM (SELECT id, n FROM t) d JOIN u ON d.id = u.id",
    "WITH c AS (SELECT id, body FROM u ORDER BY id LIMIT 5) SELECT id FROM c",
];

/// `ADD COLUMN extra` の後でだけ通る、新列を読む形（`output:` に `extra` が出る）。
const EXTRA_SHAPES: [&str; 5] = [
    "WITH c AS (SELECT id, extra FROM t ORDER BY id LIMIT 2) SELECT id, extra FROM c",
    "WITH c AS (SELECT extra, count(*) AS k FROM t GROUP BY extra) SELECT extra, k FROM c",
    "WITH RECURSIVE r(x, extra) AS (SELECT id, extra FROM t UNION ALL SELECT x + 1, extra FROM r WHERE x < 4) SELECT x, extra FROM r",
    "WITH c AS (SELECT id, extra FROM t) SELECT c.id, c.extra FROM c JOIN u ON c.id = u.id",
    "SELECT d.extra FROM (SELECT id, extra FROM t) d JOIN u ON d.id = u.id",
];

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
fn verbose_agrees_with_committed_world_per_ddl_and_shape() {
    let ddls: [&[&str]; 6] = [
        &[ADD_EXTRA],
        &["CREATE TABLE u2 (id BIGINT PRIMARY KEY, extra TEXT)"],
        &["CREATE INDEX t_body ON t (body)"],
        &["CREATE INDEX t_body2 ON t (body)", "DROP INDEX t_body2"],
        &["DROP TABLE u"],
        &["ALTER TABLE t ALTER COLUMN n TYPE BIGINT"],
    ];
    for ddl in ddls {
        for shape in SHAPES {
            for prefix in [V, "EXPLAIN VERBOSE "] {
                let _ = agree(ddl, &format!("{prefix}{shape}"));
            }
        }
    }
    for shape in SHAPES {
        let r = agree(&[ADD_EXTRA], &format!("{V}{shape}")).expect(shape);
        assert!(r.contains("output:"), "{shape}: {r}");
    }
}

#[test]
fn output_lists_columns_added_in_the_same_transaction() {
    for shape in EXTRA_SHAPES {
        let sql = format!("{V}{shape}");
        let r = agree(&[ADD_EXTRA], &sql).expect(shape);
        assert!(r.contains("output:") && r.contains("extra"), "{sql}: {r}");
        // 確定済みカタログ（DDL なし）には extra が無い。黙って古い列を読んでいない対照。
        let before = oracle_world("sql4044-before", &[], &sql).expect_err(&sql);
        assert_eq!(before.0, "42703", "{sql}");
    }
    // 同じ Tx で作った表を本文に置く。
    let ddl = ["CREATE TABLE u2 (id BIGINT PRIMARY KEY, extra TEXT)"];
    for shape in [
        "WITH c AS (SELECT id, extra FROM u2 ORDER BY id LIMIT 2) SELECT id, extra FROM c",
        "WITH c AS (SELECT id, extra FROM u2) SELECT c.extra FROM c JOIN u ON c.id = u.id",
    ] {
        let r = agree(&ddl, &format!("{V}{shape}")).expect(shape);
        assert!(r.contains("output:") && r.contains("extra"), "{shape}: {r}");
    }
}

#[test]
fn verbose_plan_matches_plain_explain() {
    let (core, _g) = seeded("sql4044-plain");
    let mut s = ddl_session();
    let mut t = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut t, "BEGIN");
    tx_ok(&core, &mut s, &mut t, ADD_EXTRA);
    for shape in EXTRA_SHAPES {
        let plain = rows(&core, &mut s, &mut t, &format!("EXPLAIN {shape}"));
        let verbose = rows(&core, &mut s, &mut t, &format!("{V}{shape}"));
        let stripped: Vec<String> = verbose
            .iter()
            .filter(|l| !l.contains("output:"))
            .cloned()
            .collect();
        assert!(verbose.len() > stripped.len(), "{shape}: {verbose:?}");
        assert_eq!(stripped, plain, "{shape}");
    }
    tx_ok(&core, &mut s, &mut t, "ROLLBACK");
}

#[test]
fn dropped_table_and_column_agree() {
    for shape in [SHAPES[4], SHAPES[5], SHAPES[6]] {
        let r = agree(&["DROP TABLE u"], &format!("{V}{shape}"));
        assert_eq!(r.expect_err(shape).0, "42P01", "{shape}");
    }
    let r = agree(
        &["ALTER TABLE t DROP COLUMN body"],
        &format!(
            "{V}WITH c AS (SELECT id, body FROM t ORDER BY id LIMIT 2) SELECT id, body FROM c"
        ),
    );
    assert_eq!(r.expect_err("dropped column").0, "42703");
}

#[test]
fn generation_cache_is_not_polluted() {
    let sql = format!("{V}{}", EXTRA_SHAPES[0]);
    let (core, _g) = seeded("sql4044-v4");
    let baseline = auto_obs(&core, "alice", &sql);
    assert!(baseline.is_err());
    let mut s = ddl_session();
    let mut t = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut t, "BEGIN");
    tx_ok(&core, &mut s, &mut t, ADD_EXTRA);
    for shape in EXTRA_SHAPES {
        let r = tx_obs(&core, &mut s, &mut t, &format!("{V}{shape}")).expect("in tx");
        assert!(r.contains("extra"), "{r}");
    }
    tx_ok(&core, &mut s, &mut t, "ROLLBACK");
    assert_eq!(auto_obs(&core, "alice", &sql), baseline);
    // 新しい Tx（DDL なし）にも extra は見えない。
    let mut s2 = SessionState::default();
    let mut t2 = core.new_session_transaction();
    tx_ok(&core, &mut s2, &mut t2, "BEGIN");
    let r = tx_obs(&core, &mut s2, &mut t2, &sql).expect_err("no extra");
    assert_eq!(r.0, "42703");
    let _ = tx(&core, "alice", &mut s2, &mut t2, "ROLLBACK");
    // SAVEPOINT の巻き戻しで extra が消える。
    let mut s = ddl_session();
    let mut t = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut t, "BEGIN");
    tx_ok(&core, &mut s, &mut t, "SAVEPOINT sp0");
    tx_ok(&core, &mut s, &mut t, ADD_EXTRA);
    let r = tx_obs(&core, &mut s, &mut t, &sql).expect("with extra");
    assert!(r.contains("extra"), "{r}");
    tx_ok(&core, &mut s, &mut t, "ROLLBACK TO sp0");
    let r = tx_obs(&core, &mut s, &mut t, &sql);
    assert!(r.is_err(), "{r:?}");
    let _ = tx(&core, "alice", &mut s, &mut t, "ROLLBACK");
}

#[test]
fn three_tenants_do_not_cross() {
    let stmts = [
        "WITH c AS (SELECT id FROM s.t ORDER BY id LIMIT 2) SELECT id FROM c",
        "WITH RECURSIVE r(x) AS (SELECT id FROM s.t UNION ALL SELECT x + 1 FROM r WHERE x < 2) SELECT x FROM r",
        "WITH c AS (SELECT id FROM s.t) SELECT c.id FROM c JOIN u ON c.id = u.id",
        EXTRA_SHAPES[0],
        EXTRA_SHAPES[2],
        EXTRA_SHAPES[3],
    ];
    let mut results = Vec::new();
    for with_others in [false, true] {
        let (core, _g) = seeded(&format!("sql4044-ten-{with_others}"));
        if with_others {
            for tenant in ["bob", "carol"] {
                auto(&core, tenant, "CREATE SCHEMA s");
                auto(
                    &core,
                    tenant,
                    "CREATE TABLE s.t (id BIGINT PRIMARY KEY, n INTEGER, secret_col TEXT)",
                );
                auto(
                    &core,
                    tenant,
                    &format!("INSERT INTO t (id, n, body) VALUES (1, 99, 'z') USING OPERATION_ID 'o-{tenant}'"),
                );
            }
        }
        let obs: Vec<Obs> = stmts
            .iter()
            .map(|st| {
                let mut s = ddl_session();
                let mut t = core.new_session_transaction();
                tx_ok(&core, &mut s, &mut t, "BEGIN");
                tx_ok(&core, &mut s, &mut t, ADD_EXTRA);
                let r = tx_obs(&core, &mut s, &mut t, &format!("{V}{st}"));
                let _ = tx(&core, "alice", &mut s, &mut t, "ROLLBACK");
                r
            })
            .collect();
        for o in &obs {
            let text = match o {
                Ok(x) => x.clone(),
                Err((_, m)) => m.clone(),
            };
            for needle in ["secret_col", "bob", "carol"] {
                assert!(!text.contains(needle), "{text}");
            }
        }
        results.push(obs);
    }
    assert_eq!(results[0], results[1]);
    // 自分の s.t が無い世界では、s を指す形は成功しない。
    assert!(
        results[0][..3].iter().all(|o| o.is_err()),
        "{:?}",
        results[0]
    );
    assert!(results[0][3..].iter().all(|o| o.is_ok()));
}

#[test]
fn verbose_writes_nothing() {
    let (core, _g) = seeded("sql4044-ledger");
    let before = auto_obs(&core, "alice", READ_T);
    let mut s = ddl_session();
    let mut t = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut t, "BEGIN");
    tx_ok(&core, &mut s, &mut t, ADD_EXTRA);
    for shape in EXTRA_SHAPES {
        tx_ok(&core, &mut s, &mut t, &format!("{V}{shape}"));
    }
    tx_ok(&core, &mut s, &mut t, "ROLLBACK");
    assert_eq!(auto_obs(&core, "alice", READ_T), before);
}

/// ビューを JOIN の入力にする形は DDL 済みの Tx でも autocommit と同じ `42601`。
#[test]
fn verbose_view_join_matches_autocommit() {
    let (core, _g) = new_core("sql4044-view-join");
    for s in SETUP.iter().take(2) {
        auto(&core, "alice", s);
    }
    auto(&core, "alice", "CREATE VIEW vw AS SELECT id, body FROM u");
    let sql = format!(
        "{V}WITH c AS (SELECT id FROM t) SELECT c.id, vw.body FROM c JOIN vw ON c.id = vw.id"
    );
    let mut s = ddl_session();
    let mut t = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut t, "BEGIN");
    tx_ok(&core, &mut s, &mut t, ADD_EXTRA);
    let e = tx(&core, "alice", &mut s, &mut t, &sql).expect_err("42601");
    assert_eq!(e.wire_code(), "42601");
    let _ = tx(&core, "alice", &mut s, &mut t, "ROLLBACK");
}

// intentional: docs/design/explicit-transaction.md
#[test]
fn remaining_verbose_rejections_are_fixed_0a000_without_leaking() {
    type Row<'a> = (&'a str, &'a [&'a str], &'a [&'a str], String);
    let cases: Vec<Row> = vec![
        // intentional: docs/design/explicit-transaction.md
        (
            "removed",
            &[],
            &[
                "ALTER TABLE u RENAME TO u_tmp",
                "ALTER TABLE u_tmp RENAME TO u",
            ],
            format!("{V}{}", SHAPES[0]),
        ),
        // intentional: docs/design/explicit-transaction.md
        (
            "schema",
            &[],
            &["CREATE SCHEMA s1", "DROP SCHEMA s1 CASCADE"],
            format!("{V}{}", SHAPES[0]),
        ),
    ];
    for (label, setup, ddl, sql) in cases {
        let run = |seed_rows: bool| {
            let (core, _g) = new_core(&format!("sql4044-rej-{label}-{seed_rows}"));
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
            for d in ddl {
                tx_ok(&core, &mut s, &mut t, d);
            }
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

/// 結線済みの guarded の混在（ロールとポリシー）の Tx の VERBOSE は、同じ DDL を先に確定させた世界（オラクル）と一致する（Issue #4345）。
#[test]
fn guarded_mixture_matches_the_committed_ddl_oracle() {
    let ddls = ["CREATE ROLE rx", "ALTER TABLE t ENABLE ROW LEVEL SECURITY"];
    let sql = format!("{V}{}", SHAPES[4]);
    let observe = |label: &str, in_tx: bool| {
        let (core, _g) = new_core(label);
        for s in SETUP.iter().take(2) {
            auto(&core, "alice", s);
        }
        let mut s = ddl_session();
        if !in_tx {
            for d in ddls {
                auto(&core, "alice", d);
            }
        }
        let mut t = core.new_session_transaction();
        tx_ok(&core, &mut s, &mut t, "BEGIN");
        if in_tx {
            for d in ddls {
                tx_ok(&core, &mut s, &mut t, d);
            }
        }
        let r = tx(&core, "alice", &mut s, &mut t, &sql);
        let out = format!("{r:?} {:?}", t.status());
        let _ = tx(&core, "alice", &mut s, &mut t, "ROLLBACK");
        out
    };
    let got = observe("sql4044-gm-tx", true);
    assert_eq!(got, observe("sql4044-gm-oracle", false));
    assert!(!got.contains("after privilege"), "{got}");
}
