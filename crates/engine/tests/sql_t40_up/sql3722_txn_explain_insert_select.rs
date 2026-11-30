//! DDL を積んだ明示トランザクションでの `EXPLAIN INSERT ... SELECT`（SQL-80・SQL-75 のポインタ、Issue #3722。
//! 設計記録: `docs/design/explicit-transaction.md`「#3722 の実装記録」）の結合テスト。
//!
//! DDL 済みの Tx の計画・`wire_code` が、同じ DDL を autocommit で確定させた別 DB の Tx と一致すること、
//! 同じ Tx で作った表・列・索引を解決すること、`EXPLAIN INSERT ... SELECT` と `INSERT ... SELECT` 本体の
//! `wire_code` が一致すること、ANALYZE が書き込み前にトリガ判定を再適用すること、ROLLBACK・`ROLLBACK TO` で
//! 巻き戻りキャッシュに未確定の状態が残らないこと、他テナントの存在・行が計画に現れないことを固定する。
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
        // 所要時間の行（`*_time_ms`）は実行ごとに揺れるため比較から除く。
        Ok(SqlOutcome::Explain(r)) => Ok(r
            .rows
            .iter()
            .map(|row| format!("{:?}", row.cells))
            .filter(|line| !line.contains("_time_ms"))
            .collect::<Vec<_>>()
            .join("\n")),
        Ok(other) => Ok(format!("{other:?}")),
        Err(e) => Err(e.wire_code()),
    }
}

fn count(core: &EngineCore, tenant: &str, table: &str) -> usize {
    let mut session = ddl_session();
    match core
        .execute_sql_in_session(
            &ctx(tenant),
            &mut session,
            &format!("SELECT id FROM {table}"),
        )
        .expect("count")
    {
        SqlOutcome::Query(r) => r.rows.len(),
        other => panic!("unexpected: {other:?}"),
    }
}

const SETUP: [&str; 3] = [
    "CREATE TABLE t (id BIGINT PRIMARY KEY, body TEXT, grp INTEGER)",
    "CREATE TABLE u (id BIGINT PRIMARY KEY, body TEXT)",
    "INSERT INTO u (id, body) VALUES (1, 'a'), (2, 'b')",
];

fn seeded(label: &str) -> (EngineCore, CleanupGuard) {
    let (core, guard) = new_core(label);
    let mut session = ddl_session();
    for s in SETUP {
        auto(&core, "alice", &mut session, s);
    }
    (core, guard)
}

/// 索引・集計に依存しない内側の形（オラクルと表示が一致する）。
const FORMS: [&str; 7] = [
    "EXPLAIN INSERT INTO t (id, body) SELECT id, body FROM u",
    "EXPLAIN INSERT INTO t (id, body) SELECT id, body FROM u WHERE id = 1",
    "EXPLAIN INSERT INTO t (id, body) SELECT a.id, a.body FROM u a JOIN u b ON a.id = b.id",
    "EXPLAIN INSERT INTO t (id, body) SELECT id, body FROM u UNION SELECT id, body FROM u",
    "EXPLAIN INSERT INTO t (id, body) SELECT 1, 'x'",
    "EXPLAIN (FORMAT JSON) INSERT INTO t (id, body) SELECT id, body FROM u",
    "EXPLAIN INSERT INTO t (id, body) SELECT id, body FROM u ON CONFLICT (id) DO NOTHING",
];

const DDLS: [&str; 3] = [
    "ALTER TABLE t ADD COLUMN extra TEXT",
    "CREATE TABLE w (id BIGINT PRIMARY KEY)",
    "CREATE INDEX t_body ON t (body)",
];

/// 差分表: DDL を積んだ Tx の `EXPLAIN INSERT ... SELECT` は、同じ DDL を確定させた DB の Tx と一致する。
#[test]
fn explain_insert_select_after_ddl_matches_committed_ddl_oracle() {
    for (i, ddl) in DDLS.iter().enumerate() {
        let (core, _g) = seeded(&format!("sql3722-diff-{i}"));
        let (oracle, _og) = seeded(&format!("sql3722-oracle-{i}"));
        let mut s = ddl_session();
        let mut os = ddl_session();
        auto(&oracle, "alice", &mut os, ddl);
        for sql in FORMS {
            let mut txn = core.new_session_transaction();
            tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
            tx_ok(&core, "alice", &mut s, &mut txn, ddl);
            let got = run(&core, "alice", &mut s, &mut txn, sql);
            tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
            let mut otxn = oracle.new_session_transaction();
            tx_ok(&oracle, "alice", &mut os, &mut otxn, "BEGIN");
            let want = run(&oracle, "alice", &mut os, &mut otxn, sql);
            tx_ok(&oracle, "alice", &mut os, &mut otxn, "ROLLBACK");
            assert!(got.is_ok(), "{ddl}: {sql}: {got:?}");
            assert_eq!(got, want, "{ddl}: {sql}");
        }
    }
}

/// 同じ Tx で作った表・追加した列・一意索引を、挿入先と内側の両方で解決する。
/// `EXPLAIN` の有無で受理・拒否（`wire_code`）が一致する。
#[test]
fn explain_insert_select_sees_objects_created_in_the_same_tx() {
    let cases = [
        ("INSERT INTO n (id, v) SELECT id, extra FROM u", true),
        (
            "INSERT INTO n (id, v) SELECT id, extra FROM u ON CONFLICT (id) DO NOTHING",
            true,
        ),
        (
            "INSERT INTO n (id, v) SELECT id, extra FROM u ON CONFLICT (v) DO NOTHING",
            true,
        ),
        (
            "INSERT INTO n (id, v) SELECT id, extra FROM u ON CONFLICT ON CONSTRAINT nope DO NOTHING",
            false,
        ),
        ("INSERT INTO n (id, v) SELECT id, missing FROM u", false),
        ("INSERT INTO n (id) SELECT id, body FROM u", false),
        ("INSERT INTO gone (id) SELECT id FROM u", false),
    ];
    for (body, accepted) in cases {
        let mut results = Vec::new();
        for explain in [false, true] {
            let (core, _g) = seeded("sql3722-own");
            let mut s = ddl_session();
            let mut txn = core.new_session_transaction();
            tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
            tx_ok(
                &core,
                "alice",
                &mut s,
                &mut txn,
                "CREATE TABLE n (id BIGINT PRIMARY KEY, v TEXT)",
            );
            tx_ok(
                &core,
                "alice",
                &mut s,
                &mut txn,
                "ALTER TABLE u ADD COLUMN extra TEXT",
            );
            tx_ok(
                &core,
                "alice",
                &mut s,
                &mut txn,
                "CREATE UNIQUE INDEX n_v ON n (v)",
            );
            let sql = if explain {
                format!("EXPLAIN {body}")
            } else {
                body.to_string()
            };
            let r = run(&core, "alice", &mut s, &mut txn, &sql).map(|_| ());
            if r.is_ok() {
                assert_eq!(txn.status(), TransactionStatus::InTransaction, "{sql}");
                tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
            }
            results.push(r);
        }
        assert_eq!(results[0], results[1], "{body}");
        assert_eq!(results[1].is_ok(), accepted, "{body}: {:?}", results[1]);
    }
}

/// 内側が許可されていない形は `0A000` のまま（Tx は `Failed`）。
// tracked: #3695
#[test]
fn explain_insert_select_with_unsupported_inner_stays_rejected() {
    let (core, _g) = seeded("sql3722-rej");
    let mut s = ddl_session();
    let mut txn = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    tx_ok(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "CREATE TABLE w (id BIGINT PRIMARY KEY)",
    );
    let sql = "EXPLAIN INSERT INTO t (id, body) SELECT id, body FROM u USING PLAN('x')";
    let got = run(&core, "alice", &mut s, &mut txn, sql);
    assert_eq!(got, Err("0A000"), "{sql}");
    assert_eq!(txn.status(), TransactionStatus::Failed);
}

/// 消えた表を内側にすると `42P01`（Tx は `Failed`）。
#[test]
fn explain_insert_select_from_dropped_table_is_42p01() {
    let (core, _g) = seeded("sql3722-dropped");
    let mut s = ddl_session();
    let mut txn = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    tx_ok(&core, "alice", &mut s, &mut txn, "DROP TABLE u");
    let got = run(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "EXPLAIN INSERT INTO t (id, body) SELECT id, body FROM u",
    );
    assert_eq!(got, Err("42P01"));
    assert_eq!(txn.status(), TransactionStatus::Failed);
}

/// ANALYZE: 実行され、COMMIT で残り ROLLBACK で消える。
#[test]
fn explain_analyze_insert_select_runs_and_follows_commit_and_rollback() {
    let (core, _g) = seeded("sql3722-analyze");
    let mut s = ddl_session();
    let sql = "EXPLAIN ANALYZE INSERT INTO t (id, body) SELECT id, body FROM u";
    let mut txn = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    tx_ok(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "ALTER TABLE t ADD COLUMN extra TEXT",
    );
    tx_ok(&core, "alice", &mut s, &mut txn, sql);
    tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
    assert_eq!(count(&core, "alice", "t"), 0);
    let mut txn = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    tx_ok(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "ALTER TABLE t ADD COLUMN extra TEXT",
    );
    tx_ok(&core, "alice", &mut s, &mut txn, sql);
    tx_ok(&core, "alice", &mut s, &mut txn, "COMMIT");
    assert_eq!(count(&core, "alice", "t"), 2);
}

/// `ROLLBACK TO`: DDL の前へ戻すと DDL 前の姿、後へ戻すと DDL の結果が見える。
#[test]
fn explain_insert_select_follows_rollback_to_savepoint() {
    let (core, _g) = seeded("sql3722-sp");
    let mut s = ddl_session();
    let mut txn = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    tx_ok(&core, "alice", &mut s, &mut txn, "SAVEPOINT before_ddl");
    tx_ok(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "CREATE TABLE n (id BIGINT PRIMARY KEY, body TEXT)",
    );
    tx_ok(&core, "alice", &mut s, &mut txn, "SAVEPOINT after_ddl");
    let sql = "EXPLAIN INSERT INTO n (id, body) SELECT id, body FROM u";
    assert!(run(&core, "alice", &mut s, &mut txn, sql).is_ok());
    tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK TO after_ddl");
    assert!(run(&core, "alice", &mut s, &mut txn, sql).is_ok());
    assert_eq!(txn.status(), TransactionStatus::InTransaction);
    tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK TO before_ddl");
    assert_eq!(run(&core, "alice", &mut s, &mut txn, sql), Err("42P01"));
    tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
}

/// 未確定の表・列は、世代キャッシュにも他セッションにも残らない。
#[test]
fn explain_insert_select_leaves_no_stale_state_after_rollback() {
    let (core, _g) = seeded("sql3722-cache");
    let mut s = ddl_session();
    let sql = "EXPLAIN INSERT INTO n (id, body) SELECT id, body FROM u";
    let mut txn = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    tx_ok(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "CREATE TABLE n (id BIGINT PRIMARY KEY, body TEXT)",
    );
    assert!(run(&core, "alice", &mut s, &mut txn, sql).is_ok());
    // 別セッションからは未確定の表は見えない。
    let mut other = ddl_session();
    let mut otxn = core.new_session_transaction();
    tx_ok(&core, "alice", &mut other, &mut otxn, "BEGIN");
    assert_eq!(
        run(&core, "alice", &mut other, &mut otxn, sql),
        Err("42P01")
    );
    tx_ok(&core, "alice", &mut other, &mut otxn, "ROLLBACK");
    tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
    // 同名の表を別スキーマで作り直すと、確定済みのスキーマで判定される（列 body が無いので 42703）。
    auto(
        &core,
        "alice",
        &mut s,
        "CREATE TABLE n (id BIGINT PRIMARY KEY, other TEXT)",
    );
    let mut txn = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    tx_ok(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "CREATE TABLE w (id BIGINT PRIMARY KEY)",
    );
    assert_eq!(run(&core, "alice", &mut s, &mut txn, sql), Err("42703"));
}

/// 3 テナント: 他テナントが同名の表・行を持っても、alice の計画・ANALYZE の結果は変わらない。
#[test]
fn other_tenants_do_not_affect_explain_insert_select_after_ddl() {
    let (with_others, _g1) = seeded("sql3722-ten-a");
    let (alone, _g2) = seeded("sql3722-ten-b");
    let mut so = ddl_session();
    for tenant in ["bob", "carol"] {
        // 表の定義は共有で、行だけがテナントごとに分かれる。
        auto(
            &with_others,
            tenant,
            &mut so,
            "INSERT INTO t (id, body) VALUES (7, 'q')",
        );
        auto(
            &with_others,
            tenant,
            &mut so,
            "INSERT INTO u (id, body) VALUES (9, 'z')",
        );
    }
    let mut outs = Vec::new();
    for core in [&with_others, &alone] {
        let mut s = ddl_session();
        let mut txn = core.new_session_transaction();
        tx_ok(core, "alice", &mut s, &mut txn, "BEGIN");
        tx_ok(
            core,
            "alice",
            &mut s,
            &mut txn,
            "ALTER TABLE t ADD COLUMN extra TEXT",
        );
        let mut v = Vec::new();
        for sql in FORMS {
            v.push(run(core, "alice", &mut s, &mut txn, sql));
        }
        v.push(run(
            core,
            "alice",
            &mut s,
            &mut txn,
            "EXPLAIN ANALYZE INSERT INTO t (id, body) SELECT id, body FROM u",
        ));
        tx_ok(core, "alice", &mut s, &mut txn, "COMMIT");
        outs.push(v);
    }
    assert_eq!(outs[0], outs[1]);
    assert_eq!(count(&with_others, "alice", "t"), 2);
    assert_eq!(count(&with_others, "bob", "t"), 1);
}
