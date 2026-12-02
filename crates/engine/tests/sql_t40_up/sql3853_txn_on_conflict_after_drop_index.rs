//! DROP INDEX を積んだ明示トランザクションでの `ON CONFLICT (列)` の索引推論（SQL-49・SQL-80 のポインタ、
//! Issue #3853。設計記録: `docs/design/explicit-transaction.md`「#3853 の実装記録」）の結合テスト。
//!
//! 推論は `INSERT` の実行経路が write txn（重ね見）から取ったスキーマの UNIQUE 制約・主キーだけで行うため、
//! 同じ Tx で消した索引は裁定役にならない（`42P10`）。DROP を autocommit で確定させた別 DB の素の Tx と
//! 結果が一致すること、残した索引・同じ Tx で作った索引・取り直しが裁定役に残ること、ROLLBACK・
//! `ROLLBACK TO` で戻ること、他テナントの行・同名索引が推論に混ざらないことを固定する。

use engine::core::EngineCore;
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

fn ddl_session() -> SessionState {
    let mut session = SessionState::default();
    session.allow_ddl();
    session
}

fn auto(core: &EngineCore, tenant: &str, sql: &str) -> Result<String, &'static str> {
    let mut s = ddl_session();
    core.execute_sql_in_session(&ctx(tenant), &mut s, sql)
        .map(|o| format!("{o:?}"))
        .map_err(|e| e.wire_code())
}

fn auto_ok(core: &EngineCore, tenant: &str, sql: &str) {
    auto(core, tenant, sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
}

fn tx_as<'a>(
    core: &'a EngineCore,
    tenant: &str,
    s: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> Result<SqlOutcome, SqlSurfaceError> {
    core.execute_sql_in_txn(&ctx(tenant), s, txn, sql)
}

/// 結果の文字列表現（`Err` は `wire_code`）。
fn run<'a>(
    core: &'a EngineCore,
    tenant: &str,
    s: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> Result<String, &'static str> {
    tx_as(core, tenant, s, txn, sql)
        .map(|o| format!("{o:?}"))
        .map_err(|e| e.wire_code())
}

fn ok<'a>(
    core: &'a EngineCore,
    tenant: &str,
    s: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) {
    run(core, tenant, s, txn, sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
}

const SETUP: [&str; 3] = [
    "CREATE TABLE t (id BIGINT PRIMARY KEY, body TEXT, grp BIGINT)",
    "CREATE UNIQUE INDEX t_body_u ON t (body)",
    "INSERT INTO t (id, body, grp) VALUES (1, 'x', 1)",
];

fn seeded(label: &str) -> (EngineCore, CleanupGuard) {
    let (core, g) = new_core(label);
    for s in SETUP {
        auto_ok(&core, "alice", s);
    }
    (core, g)
}

/// 挿入値は既存行の body `'x'` と必ず重複させる（`42P10` を `23505`・黙っての挿入と区別するため）。
const FORMS: [&str; 8] = [
    "INSERT INTO t (id, body, grp) VALUES (2, 'x', 9) ON CONFLICT (body) DO NOTHING",
    "INSERT INTO t (id, body, grp) VALUES (2, 'x', 9) ON CONFLICT (body) DO UPDATE SET grp = EXCLUDED.grp",
    "INSERT INTO t (id, body, grp) VALUES (2, 'x', 9) ON CONFLICT (body) DO NOTHING RETURNING id",
    "INSERT INTO t (id, body, grp) VALUES (2, 'x', 9) ON CONFLICT (body) DO UPDATE SET grp = EXCLUDED.grp RETURNING id",
    "INSERT INTO t (id, body, grp) VALUES (2, 'x', 9), (3, 'y', 9) ON CONFLICT (body) DO NOTHING",
    "INSERT INTO t (id, body, grp) SELECT 2, 'x', 9 ON CONFLICT (body) DO NOTHING",
    "INSERT INTO t (id, body, grp) VALUES (2, 'x', 9) ON CONFLICT DO NOTHING",
    "INSERT INTO t (id, body, grp) VALUES (1, 'z', 9) ON CONFLICT (id) DO NOTHING",
];

/// 推論の読み取り源は write txn（重ね見）。DROP を確定させた別 DB の素の Tx と全形で一致する。
/// 出所: 共有 write txn（`InsertSchemaLookup::take_schema` の重ね見 → `dml_table_schema`）。
#[test]
fn on_conflict_after_drop_index_matches_committed_drop_oracle() {
    for (i, form) in FORMS.iter().enumerate() {
        let drop = "DROP INDEX t_body_u";
        let (core, _g) = seeded(&format!("sql3853-diff-{i}"));
        let (oracle, _og) = seeded(&format!("sql3853-oracle-{i}"));
        auto_ok(&oracle, "alice", drop);
        let (mut os, mut s) = (ddl_session(), ddl_session());
        let mut otxn = oracle.new_session_transaction();
        ok(&oracle, "alice", &mut os, &mut otxn, "BEGIN");
        let want = run(&oracle, "alice", &mut os, &mut otxn, form);
        let mut txn = core.new_session_transaction();
        ok(&core, "alice", &mut s, &mut txn, "BEGIN");
        ok(&core, "alice", &mut s, &mut txn, drop);
        let got = run(&core, "alice", &mut s, &mut txn, form);
        assert_eq!(got, want, "{form}");
        if form.contains("ON CONFLICT (body)") {
            assert_eq!(got, Err("42P10"), "{form}");
        }
    }
}

/// 別列の主キー・UNIQUE 制約・制約・同じ Tx で作った索引は裁定役に残る。
#[test]
fn surviving_arbiters_still_infer() {
    let (core, _g) = seeded("sql3853-survive");
    auto_ok(
        &core,
        "alice",
        "ALTER TABLE t ADD CONSTRAINT t_grp_c UNIQUE (grp)",
    );
    let (mut s, mut txn) = (ddl_session(), core.new_session_transaction());
    ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    ok(&core, "alice", &mut s, &mut txn, "DROP INDEX t_body_u");
    let gone = "INSERT INTO t (id, body, grp) VALUES (1, 'x', 1) ON CONFLICT (body) DO NOTHING";
    assert_eq!(run(&core, "alice", &mut s, &mut txn, gone), Err("42P10"));
    ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
    ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    // ROLLBACK で索引が戻っているため、DROP INDEX を取り直した状態（42P10 を起こす文は挟まない）で確認する。
    ok(&core, "alice", &mut s, &mut txn, "DROP INDEX t_body_u");
    for clause in ["(id)", "(grp)"] {
        let sql = format!(
            "INSERT INTO t (id, body, grp) VALUES (1, 'x', 1) ON CONFLICT {clause} DO UPDATE SET body = 'x' RETURNING id"
        );
        assert!(run(&core, "alice", &mut s, &mut txn, &sql).is_ok(), "{sql}");
    }
    // 同じ Tx で作った索引。
    ok(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "CREATE TABLE n (id BIGINT PRIMARY KEY, k BIGINT)",
    );
    ok(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "CREATE UNIQUE INDEX n_k ON n (k)",
    );
    ok(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "INSERT INTO n (id, k) VALUES (1, 1)",
    );
    let sql = "INSERT INTO n (id, k) VALUES (2, 1) ON CONFLICT (k) DO NOTHING";
    assert!(run(&core, "alice", &mut s, &mut txn, sql).is_ok());
    // 同じ Tx で作って消した索引。
    ok(&core, "alice", &mut s, &mut txn, "DROP INDEX n_k");
    assert_eq!(run(&core, "alice", &mut s, &mut txn, sql), Err("42P10"));
}

/// 同名・同列の取り直しは裁定役に戻る。
#[test]
fn recreated_same_name_index_is_arbiter_again() {
    let (core, _g) = seeded("sql3853-retake");
    let (mut s, mut txn) = (ddl_session(), core.new_session_transaction());
    ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    ok(&core, "alice", &mut s, &mut txn, "DROP INDEX t_body_u");
    ok(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "CREATE UNIQUE INDEX t_body_u ON t (body)",
    );
    let sql = "INSERT INTO t (id, body, grp) VALUES (2, 'x', 9) ON CONFLICT (body) DO NOTHING";
    assert!(run(&core, "alice", &mut s, &mut txn, sql).is_ok());
    ok(&core, "alice", &mut s, &mut txn, "COMMIT");
    // 裁定役が効いているので重複は挿入されない。
    // 件数は挿入前後の出力が一致することで厳密に確かめる（行 id の文字列探索はしない）。
    let count = "SELECT count(*) FROM t WHERE body = 'x'";
    let after = auto(&core, "alice", count).unwrap();
    let (core2, _g2) = seeded("sql3853-retake-base");
    let base = auto(&core2, "alice", count).unwrap();
    assert_eq!(after, base, "重複行が挿入されている");
}

/// SAVEPOINT 内の DROP は `ROLLBACK TO` で戻り、ROLLBACK 後は裁定役あり・COMMIT 後は `42P10`。
#[test]
fn savepoint_rollback_and_commit_boundaries() {
    let sql = "INSERT INTO t (id, body, grp) VALUES (2, 'x', 9) ON CONFLICT (body) DO NOTHING";
    let (core, _g) = seeded("sql3853-sp");
    let (mut s, mut txn) = (ddl_session(), core.new_session_transaction());
    ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    ok(&core, "alice", &mut s, &mut txn, "SAVEPOINT a");
    ok(&core, "alice", &mut s, &mut txn, "DROP INDEX t_body_u");
    assert_eq!(run(&core, "alice", &mut s, &mut txn, sql), Err("42P10"));
    ok(&core, "alice", &mut s, &mut txn, "ROLLBACK TO a");
    assert!(run(&core, "alice", &mut s, &mut txn, sql).is_ok());
    ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
    assert!(auto(&core, "alice", sql).is_ok());

    let mut txn = core.new_session_transaction();
    ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    ok(&core, "alice", &mut s, &mut txn, "DROP INDEX t_body_u");
    ok(&core, "alice", &mut s, &mut txn, "COMMIT");
    assert_eq!(auto(&core, "alice", sql), Err("42P10"));
}

/// 3 テナント: alice の DROP・推論が bob・carol の行・同名索引に影響せず、応答も他テナントの有無で変わらない。
#[test]
fn three_tenants_do_not_leak_into_inference() {
    let sql = "INSERT INTO t (id, body, grp) VALUES (2, 'x', 9) ON CONFLICT (body) DO NOTHING";
    let run_alice = |with_others: bool| {
        let (core, _g) = seeded(&format!("sql3853-tenant-{with_others}"));
        if with_others {
            auto_ok(&core, "bob", "CREATE SCHEMA s");
            auto_ok(
                &core,
                "bob",
                "CREATE TABLE s.t (id BIGINT PRIMARY KEY, body TEXT)",
            );
            auto_ok(&core, "bob", "CREATE UNIQUE INDEX t_body_u ON s.t (body)");
            auto_ok(&core, "bob", "INSERT INTO s.t (id, body) VALUES (1, 'x')");
            auto_ok(
                &core,
                "bob",
                "INSERT INTO t (id, body, grp) VALUES (1, 'x', 1)",
            );
            auto_ok(
                &core,
                "carol",
                "INSERT INTO t (id, body, grp) VALUES (1, 'x', 1)",
            );
        }
        let (mut s, mut txn) = (ddl_session(), core.new_session_transaction());
        ok(&core, "alice", &mut s, &mut txn, "BEGIN");
        ok(&core, "alice", &mut s, &mut txn, "DROP INDEX t_body_u");
        let got = run(&core, "alice", &mut s, &mut txn, sql);
        ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
        let after_rb = auto(&core, "alice", sql);
        if with_others {
            let upd = "INSERT INTO t (id, body, grp) VALUES (1, 'x', 7) ON CONFLICT (body) DO UPDATE SET grp = EXCLUDED.grp";
            auto_ok(&core, "alice", upd);
            for who in ["bob", "carol"] {
                let r = auto(&core, who, "SELECT grp FROM t WHERE id = 1").unwrap();
                assert!(!r.contains('7'), "{who} row must stay untouched: {r}");
            }
            assert!(auto(
                &core,
                "bob",
                "INSERT INTO s.t (id, body) VALUES (2, 'x') ON CONFLICT (body) DO NOTHING"
            )
            .is_ok());
        }
        (got, after_rb.is_ok())
    };
    let alone = run_alice(false);
    let crowded = run_alice(true);
    assert_eq!(alone, crowded);
    assert_eq!(alone.0, Err("42P10"));
    assert!(alone.1);
}
