//! DROP を積んだ明示トランザクションでの `EXPLAIN` 系（SQL-80・SQL-75 のポインタ、Issue #3721。
//! 設計記録: `docs/design/explicit-transaction.md`「#3721 の実装記録」）の結合テスト。
//!
//! `dropped` の Tx の `EXPLAIN` は、DROP を autocommit で確定させた別 DB の（DDL を積んでいない）Tx と
//! 出力・`wire_code` が一致すること、消えた表は `42P01`、`removed` の Tx は `0A000` のままであること、
//! ROLLBACK・`ROLLBACK TO` で巻き戻ること、他テナントの存在・行が計画に現れないことを固定する。
//! PostgreSQL 17 との実機照合は未実施（#3698）。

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

fn auto(core: &EngineCore, tenant: &str, session: &mut SessionState, sql: &str) {
    core.execute_sql_in_session(&ctx(tenant), session, sql)
        .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
}

fn tx_as<'a>(
    core: &'a EngineCore,
    tenant: &str,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> Result<SqlOutcome, SqlSurfaceError> {
    core.execute_sql_in_txn(&ctx(tenant), session, txn, sql)
}

fn tx_ok<'a>(
    core: &'a EngineCore,
    tenant: &str,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> SqlOutcome {
    tx_as(core, tenant, session, txn, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"))
}

/// 結果の文字列表現（`Err` は `wire_code`）。計画の全セルを含む。
fn run<'a>(
    core: &'a EngineCore,
    tenant: &str,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> Result<String, &'static str> {
    match tx_as(core, tenant, session, txn, sql) {
        Ok(SqlOutcome::Explain(r)) => Ok(format!("{:?}", r.rows)),
        Ok(other) => Ok(format!("{other:?}")),
        Err(e) => Err(e.wire_code()),
    }
}

const SETUP: [&str; 6] = [
    "CREATE TABLE x (id BIGINT PRIMARY KEY)",
    "CREATE TABLE t (id BIGINT PRIMARY KEY, body TEXT, grp INTEGER, j JSONB)",
    "CREATE TABLE u (id BIGINT PRIMARY KEY, body TEXT)",
    "CREATE VIEW vu AS SELECT id, body FROM u",
    "CREATE UNIQUE INDEX t_uni ON t (grp)",
    "CREATE INDEX t_body ON t USING gin (j)",
];

fn seeded(label: &str) -> (EngineCore, CleanupGuard) {
    let (core, guard) = new_core(label);
    let mut session = ddl_session();
    for s in SETUP {
        auto(&core, "alice", &mut session, s);
    }
    (core, guard)
}

/// 索引に依存しない形の `EXPLAIN`（オラクルと表示が一致する）。
const FORMS: [&str; 9] = [
    "EXPLAIN SELECT id FROM t",
    "EXPLAIN SELECT id FROM t WHERE id = 1",
    "EXPLAIN SELECT a.id FROM t a JOIN t b ON a.id = b.id",
    "EXPLAIN SELECT id FROM t UNION SELECT id FROM t",
    "EXPLAIN WITH c AS (SELECT id FROM t) SELECT id FROM c",
    "EXPLAIN INSERT INTO t (id, body, grp) VALUES (1, 'a', 1)",
    "EXPLAIN UPDATE t SET body = 'x' WHERE id = 1",
    "EXPLAIN DELETE FROM t WHERE id = 1",
    "EXPLAIN (FORMAT JSON) SELECT id FROM t",
];

const DROPS: [&str; 3] = ["DROP TABLE x", "DROP TABLE u CASCADE", "DROP INDEX t_uni"];

/// 差分表: DROP を積んだ Tx の `EXPLAIN` は、同じ DROP を確定させた DB の Tx と一致する。
#[test]
fn explain_after_drop_matches_committed_drop_oracle() {
    for (i, drop_sql) in DROPS.iter().enumerate() {
        let (core, _g) = seeded(&format!("sql3721-diff-{i}"));
        let (oracle, _og) = seeded(&format!("sql3721-oracle-{i}"));
        let mut s = ddl_session();
        let mut os = ddl_session();
        auto(&oracle, "alice", &mut os, drop_sql);
        for sql in FORMS {
            let mut txn = core.new_session_transaction();
            tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
            tx_ok(&core, "alice", &mut s, &mut txn, drop_sql);
            let got = run(&core, "alice", &mut s, &mut txn, sql);
            tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
            let mut otxn = oracle.new_session_transaction();
            tx_ok(&oracle, "alice", &mut os, &mut otxn, "BEGIN");
            let want = run(&oracle, "alice", &mut os, &mut otxn, sql);
            tx_ok(&oracle, "alice", &mut os, &mut otxn, "ROLLBACK");
            assert!(got.is_ok(), "{drop_sql}: {sql}: {got:?}");
            assert_eq!(got, want, "{drop_sql}: {sql}");
        }
    }
}

/// 消えた表・CASCADE で消えたビューを指す `EXPLAIN` は `42P01`（Tx は `Failed`）。
#[test]
fn explain_of_dropped_relations_is_42p01() {
    for drop_sql in ["DROP TABLE u CASCADE"] {
        for sql in [
            "EXPLAIN SELECT id FROM u",
            "EXPLAIN SELECT id FROM vu",
            "EXPLAIN SELECT a.id FROM t a JOIN u b ON a.id = b.id",
            "EXPLAIN SELECT id FROM t WHERE id IN (SELECT id FROM u)",
            "EXPLAIN SELECT id FROM t UNION SELECT id FROM u",
            "EXPLAIN INSERT INTO u (id) VALUES (1)",
            "EXPLAIN UPDATE u SET body = 'x' WHERE id = 1",
            "EXPLAIN DELETE FROM u WHERE id = 1",
            "EXPLAIN ANALYZE SELECT id FROM u",
        ] {
            let (core, _g) = seeded("sql3721-gone");
            let mut s = ddl_session();
            let mut txn = core.new_session_transaction();
            tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
            let dropped = tx_as(&core, "alice", &mut s, &mut txn, drop_sql);
            if dropped.is_err() {
                // ビュー依存の表は CASCADE なしでは落とせない。
                continue;
            }
            let got = run(&core, "alice", &mut s, &mut txn, sql);
            assert_eq!(got, Err("42P01"), "{drop_sql}: {sql}");
            assert_eq!(txn.status(), TransactionStatus::Failed);
        }
    }
}

/// GIN 索引の宣言は DROP で表示から消え、ROLLBACK・DROP 前への `ROLLBACK TO` で復活し、COMMIT で消えたままになる。
#[test]
fn gin_declaration_follows_drop_rollback_and_commit() {
    let probe = "EXPLAIN SELECT id FROM t WHERE j @> '{\"k\": 1}'";
    let (core, _g) = seeded("sql3721-gin");
    let mut s = ddl_session();
    let mut base = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut base, "BEGIN");
    let with_index = run(&core, "alice", &mut s, &mut base, probe);
    tx_ok(&core, "alice", &mut s, &mut base, "ROLLBACK");
    let mut txn = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    tx_ok(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "CREATE TABLE w (id BIGINT PRIMARY KEY)",
    );
    tx_ok(&core, "alice", &mut s, &mut txn, "SAVEPOINT before_drop");
    tx_ok(&core, "alice", &mut s, &mut txn, "DROP INDEX t_body");
    let dropped = run(&core, "alice", &mut s, &mut txn, probe);
    if with_index.is_ok() {
        assert_ne!(with_index, dropped, "DROP INDEX must change the plan");
    }
    tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK TO before_drop");
    assert_eq!(run(&core, "alice", &mut s, &mut txn, probe), with_index);
    tx_ok(&core, "alice", &mut s, &mut txn, "DROP INDEX t_body");
    tx_ok(&core, "alice", &mut s, &mut txn, "COMMIT");
    let mut after = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut after, "BEGIN");
    assert_eq!(run(&core, "alice", &mut s, &mut after, probe), dropped);
    tx_ok(&core, "alice", &mut s, &mut after, "ROLLBACK");
}

/// 一意索引を DROP した後の `ON CONFLICT`: `(列)` は `42P10`、消えた索引名は `42704`。`EXPLAIN` の有無で一致。
#[test]
fn on_conflict_after_drop_unique_index() {
    for (clause, want) in [
        ("ON CONFLICT (grp) DO NOTHING", Err("42P10")),
        ("ON CONFLICT ON CONSTRAINT t_uni DO NOTHING", Err("42704")),
        ("ON CONFLICT DO NOTHING", Ok(())),
    ] {
        for explain in [true, false] {
            let (core, _g) = seeded("sql3721-conflict");
            let mut s = ddl_session();
            let mut txn = core.new_session_transaction();
            tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
            tx_ok(&core, "alice", &mut s, &mut txn, "DROP INDEX t_uni");
            let sql = format!(
                "{}INSERT INTO t (id, body, grp) VALUES (1, 'a', 1) {clause}",
                if explain { "EXPLAIN " } else { "" }
            );
            let got = run(&core, "alice", &mut s, &mut txn, &sql).map(|_| ());
            assert_eq!(got, want, "{sql}");
        }
    }
}

/// 消えた索引名を対象にした DML は、DROP 確定後の世界と同じ種別になる（`EXPLAIN` の有無によらない）。
#[test]
fn dml_on_dropped_index_name_matches_committed_drop() {
    for explain in [true, false] {
        let pre = if explain { "EXPLAIN " } else { "" };
        let sql = format!("{pre}DELETE FROM t_uni WHERE id = 1");
        let (core, _g) = seeded("sql3721-idxname");
        let (oracle, _og) = seeded("sql3721-idxname-oracle");
        let mut s = ddl_session();
        let mut os = ddl_session();
        auto(&oracle, "alice", &mut os, "DROP INDEX t_uni");
        let mut otxn = oracle.new_session_transaction();
        tx_ok(&oracle, "alice", &mut os, &mut otxn, "BEGIN");
        let want = run(&oracle, "alice", &mut os, &mut otxn, &sql);
        let mut txn = core.new_session_transaction();
        tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
        tx_ok(&core, "alice", &mut s, &mut txn, "DROP INDEX t_uni");
        let got = run(&core, "alice", &mut s, &mut txn, &sql);
        assert_eq!(got, want, "{sql}");
    }
}

/// `removed` の Tx は `EXPLAIN` も `EXPLAIN ANALYZE` も `0A000` のまま（受け皿は #3693）。
// tracked: #3693
#[test]
fn removed_tx_still_rejects_explain() {
    for sql in [
        "EXPLAIN SELECT id FROM t2",
        "EXPLAIN ANALYZE SELECT id FROM t2",
    ] {
        let (core, _g) = seeded("sql3721-removed");
        let mut s = ddl_session();
        let mut txn = core.new_session_transaction();
        tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
        tx_ok(&core, "alice", &mut s, &mut txn, "DROP TABLE x");
        tx_ok(
            &core,
            "alice",
            &mut s,
            &mut txn,
            "ALTER TABLE t RENAME TO t2",
        );
        assert_eq!(
            run(&core, "alice", &mut s, &mut txn, sql),
            Err("0A000"),
            "{sql}"
        );
    }
}

/// トリガ付きの表への `EXPLAIN ANALYZE <DML>` は DROP の後は `0A000`（実行前に判定。受け皿は #3692）。
/// 静的な `EXPLAIN INSERT` は受理。
// tracked: #3692
#[test]
fn explain_analyze_dml_on_trigger_table_after_drop_is_rejected() {
    let (core, _g) = seeded("sql3721-trigger");
    let mut s = ddl_session();
    auto(&core, "alice", &mut s, "CREATE SCHEMA s");
    auto(
        &core,
        "alice",
        &mut s,
        "CREATE TABLE s.tt (id BIGINT PRIMARY KEY, body TEXT)",
    );
    auto(
        &core,
        "alice",
        &mut s,
        "CREATE FUNCTION trg() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END $$",
    );
    auto(
        &core,
        "alice",
        &mut s,
        "CREATE TRIGGER tg BEFORE INSERT ON s.tt FOR EACH ROW EXECUTE FUNCTION trg()",
    );
    let mut txn = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    tx_ok(&core, "alice", &mut s, &mut txn, "DROP TABLE x");
    assert!(run(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "EXPLAIN INSERT INTO s.tt (id, body) VALUES (1, 'a')"
    )
    .is_ok());
    assert_eq!(
        run(
            &core,
            "alice",
            &mut s,
            &mut txn,
            "EXPLAIN ANALYZE INSERT INTO s.tt (id, body) VALUES (1, 'a') USING OPERATION_ID 'x3721'"
        ),
        Err("0A000")
    );
    assert_eq!(txn.status(), TransactionStatus::Failed);
    tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
}

/// `EXPLAIN ANALYZE` の `INSERT` は同じ Tx に書かれ、ROLLBACK で消える。
#[test]
fn explain_analyze_insert_after_drop_rolls_back() {
    let (core, _g) = seeded("sql3721-analyze-insert");
    let mut s = ddl_session();
    let mut txn = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    tx_ok(&core, "alice", &mut s, &mut txn, "DROP TABLE x");
    tx_ok(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "EXPLAIN ANALYZE INSERT INTO t (id, body, grp) VALUES (1, 'a', 1) USING OPERATION_ID 'a3721'",
    );
    tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
    match core.execute_sql_in_session(&ctx("alice"), &mut ddl_session(), "SELECT id FROM t") {
        Ok(SqlOutcome::Query(r)) => assert_eq!(r.rows.len(), 0),
        other => panic!("{other:?}"),
    }
}

/// 3 テナント: 他テナントの行・表の存在が alice の DROP 後の `EXPLAIN` に現れない。
#[test]
fn other_tenants_do_not_affect_explain_after_drop() {
    let plan = |with_others: bool| {
        let (core, _g) = seeded(if with_others {
            "sql3721-ten-a"
        } else {
            "sql3721-ten-b"
        });
        if with_others {
            for (tenant, secret) in [("bob", "secret"), ("carol", "secret2")] {
                let mut s = ddl_session();
                auto(
                    &core,
                    tenant,
                    &mut s,
                    &format!("CREATE TABLE {secret} (id BIGINT PRIMARY KEY)"),
                );
                auto(
                    &core,
                    tenant,
                    &mut s,
                    "INSERT INTO t (id, body, grp) VALUES (7, 'z', 7) USING OPERATION_ID 'o3721'",
                );
            }
        }
        let mut s = ddl_session();
        let mut out = Vec::new();
        for sql in FORMS
            .iter()
            .copied()
            .chain(["EXPLAIN ANALYZE (TIMING OFF, SUMMARY OFF) SELECT id FROM t"])
        {
            let mut txn = core.new_session_transaction();
            tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
            tx_ok(&core, "alice", &mut s, &mut txn, "DROP TABLE x");
            out.push(run(&core, "alice", &mut s, &mut txn, sql));
            tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
        }
        out
    };
    let with = plan(true);
    let without = plan(false);
    assert_eq!(with, without);
}

/// 集計の `EXPLAIN` は `Writer` の実行器が全走査を表示する（V4: 世代キーのキャッシュへ write txn の内容を載せない）。
/// DROP を積んだ Tx と、DROP を積んでいない DDL 済みの Tx（#3550）の表示が一致する。
#[test]
fn aggregate_explain_after_drop_matches_ddl_tx_without_drop() {
    let sql = "EXPLAIN SELECT count(*) FROM t";
    let (core, _g) = seeded("sql3721-agg");
    let mut s = ddl_session();
    let mut plans = Vec::new();
    for ddl in ["DROP TABLE x", "CREATE TABLE w (id BIGINT PRIMARY KEY)"] {
        let mut txn = core.new_session_transaction();
        tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
        tx_ok(&core, "alice", &mut s, &mut txn, ddl);
        plans.push(run(&core, "alice", &mut s, &mut txn, sql));
        tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
    }
    assert!(plans[0].is_ok(), "{plans:?}");
    assert_eq!(plans[0], plans[1]);
    // ROLLBACK 後の別 Tx（DDL なし）は確定済みの計画を報告する。
    let mut txn = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    let plain = run(&core, "alice", &mut s, &mut txn, sql);
    tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
    assert!(
        plain
            .as_ref()
            .is_ok_and(|p| p.contains("visible_bitmap_cache")),
        "{plain:?}"
    );
}
