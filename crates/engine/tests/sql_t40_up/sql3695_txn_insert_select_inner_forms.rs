//! DDL を積んだ明示トランザクションの `INSERT ... SELECT` の内側 SELECT が、許可リスト外だった形を受理する
//! 結合テスト（SQL-80 のポインタ、Issue #3695。設計記録: `docs/design/explicit-transaction.md`「#3695 の実装記録」）。
//!
//! 各形（ルーチン呼び出し・matview・`USING PLAN`・集合返却関数・再帰 CTE）の本体・`EXPLAIN`・`EXPLAIN ANALYZE` が、
//! 同じ DDL を autocommit で先に確定させた世界の Tx（オラクル）と同じ結果・SQLSTATE・文言になること、同じ Tx で
//! 作った matview を読めること、他テナントの matview の実体が混ざらないこと、失敗した文が部分適用を残さないことを固定する。
//! ビュー経由・同じ Tx で作った matview の名前解決は、解析の段の重ね見のゲートが閉じたまま（受け皿 #3769）であることを固定する。
//! `USING PLAN`・集合返却関数・再帰 CTE は autocommit でも同じ拒否で、DDL 済みの Tx が比較対象の世界と一致することを固定する。
//! PostgreSQL 17 との実機照合は未実施（#3698）。

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::mode::SessionState;
use engine::sql::transaction::{SessionTransaction, TransactionStatus};
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::sql3737_common::{brief, probe_auto, probe_in_tx};
use crate::temp_db::{unique_db_path, CleanupGuard};

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn ddl_session() -> SessionState {
    let mut session = SessionState::default();
    session.allow_ddl();
    session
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
) {
    tx_as(core, tenant, session, txn, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
}

fn auto(core: &EngineCore, tenant: &str, session: &mut SessionState, sql: &str) {
    core.execute_sql_in_session(&ctx(tenant), session, sql)
        .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
}

/// 受理なら結果の簡約表示（EXPLAIN は計画の全行を含む）、拒否なら `<SQLSTATE>: <文言>`。所要時間の行は除く。
fn verdict<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> String {
    match tx_as(core, "alice", session, txn, sql) {
        Ok(SqlOutcome::Explain(r)) => {
            let lines: Vec<String> = r
                .rows
                .iter()
                .map(|row| format!("{:?}", row.cells))
                .filter(|l| !l.contains("_time_ms"))
                .collect();
            format!("explain[{}]", lines.join("|"))
        }
        Ok(other) => brief(&Ok(other)),
        Err(e) => format!("{}: {e}", e.wire_code()),
    }
}

const SETUP: [&str; 9] = [
    "CREATE TABLE t (id BIGINT PRIMARY KEY, body TEXT)",
    "CREATE TABLE u (id BIGINT PRIMARY KEY, body TEXT)",
    "CREATE TABLE w (id BIGINT PRIMARY KEY)",
    "INSERT INTO u (id, body) VALUES (1, 'a'), (2, 'b')",
    "CREATE MATERIALIZED VIEW mv AS SELECT id, body FROM u",
    "CREATE VIEW vw AS SELECT id, body FROM u",
    "CREATE VIEW vv AS SELECT id, body FROM u ORDER BY id LIMIT 5",
    "CREATE FUNCTION one() RETURNS BIGINT LANGUAGE sql AS $$ SELECT 1 $$",
    "CREATE FUNCTION sf() RETURNS SETOF BIGINT LANGUAGE sql AS $$ SELECT 5 $$",
];

/// 世界を組む。`committed_ddl` が `Some` なら DDL を autocommit で先に確定させた世界（オラクル）。
fn world(label: &str, committed_ddl: Option<&str>) -> (EngineCore, CleanupGuard, SessionState) {
    let path = unique_db_path(label);
    let core = EngineCore::from_storage(
        Storage::open(&path).expect("open storage"),
        Box::new(CpuScalarProvider),
    );
    let mut session = ddl_session();
    for q in SETUP {
        auto(&core, "alice", &mut session, q);
    }
    if let Some(ddl) = committed_ddl {
        auto(&core, "alice", &mut session, ddl);
    }
    (core, CleanupGuard(path), session)
}

const ROUTINE_BODY: &str = "0A000: feature not supported: calling a LANGUAGE sql or plpgsql function is not supported in this context";
const USING_PLAN: &str =
    "0A000: feature not supported: INSERT ... SELECT with USING PLAN is not supported";
const SRF: &str = "42601: unsupported SQL syntax: unexpected trailing tokens after statement (multiple statements are not supported)";
const RECURSIVE: &str = "0A000: feature not supported: WITH RECURSIVE is supported only in a top-level SELECT statement";
const VIEW_GATE: &str = "0A000: not supported inside an explicit transaction: reading a view after DDL inside a transaction block is not supported yet";
const MV_EXPLAIN: &str =
    "42601: unsupported SQL syntax: EXPLAIN is not supported for a view with an aggregate/LIMIT body";
const INSERTED_2: &str = "Insert(InsertOutcome { rows_affected: 2, incremental: None })";

/// 本体・`EXPLAIN`・`EXPLAIN ANALYZE` の結果が、DDL 済みの Tx（`dropped` の Tx を含む）とオラクルで一致し、絶対値も固定する。
/// 受理される形の本体は 2 行を書き、拒否される形は Tx を `Failed` にして何も書かない（`ROLLBACK TO` で復帰）。
/// 拒否（ルーチン呼び出し・`USING PLAN`・集合返却関数・再帰 CTE）は、SQLSTATE と文言（`to_string()`）が比較対象の世界の Tx と
/// 一致する（`got == want_oracle`）。autocommit でも同じ拒否のため意図的な拒否として固定する。
// intentional: docs/design/insert-select.md, docs/design/explicit-transaction.md
#[test]
fn inner_forms_after_ddl_match_the_committed_ddl_oracle() {
    // (内側, 本体の結果, EXPLAIN の結果〔"explain" は計画が返ること〕, EXPLAIN ANALYZE の結果)
    let cases: [(&str, &str, &str, &str); 5] = [
        (
            "(id, body) SELECT one(), 'x'",
            ROUTINE_BODY,
            "explain",
            ROUTINE_BODY,
        ),
        (
            "(id, body) SELECT id, body FROM mv",
            INSERTED_2,
            MV_EXPLAIN,
            MV_EXPLAIN,
        ),
        (
            "(id, body) SELECT id, body FROM u USING PLAN('x')",
            USING_PLAN,
            USING_PLAN,
            USING_PLAN,
        ),
        ("(id) SELECT * FROM sf()", SRF, SRF, SRF),
        (
            "(id) WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r WHERE n < 3) SELECT n FROM r",
            RECURSIVE,
            RECURSIVE,
            RECURSIVE,
        ),
    ];
    for (k, ddl) in [
        "ALTER TABLE u ADD COLUMN extra TEXT",
        "CREATE TABLE w2 (id BIGINT PRIMARY KEY)",
        "DROP TABLE w",
    ]
    .iter()
    .enumerate()
    {
        for (j, (inner, body_want, explain_want, analyze_want)) in cases.iter().enumerate() {
            let body = format!("INSERT INTO t {inner}");
            let sqls = [
                (body.clone(), *body_want),
                (format!("EXPLAIN {body}"), *explain_want),
                (format!("EXPLAIN ANALYZE {body}"), *analyze_want),
            ];
            let (core, _g, mut s) = world(&format!("sql3695-in-{k}-{j}"), None);
            let (oracle, _og, mut os) = world(&format!("sql3695-or-{k}-{j}"), Some(ddl));
            for (sql, want) in &sqls {
                let mut txn = core.new_session_transaction();
                tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
                tx_ok(&core, "alice", &mut s, &mut txn, ddl);
                tx_ok(&core, "alice", &mut s, &mut txn, "SAVEPOINT sp");
                let got = verdict(&core, &mut s, &mut txn, sql);
                let mut otxn = oracle.new_session_transaction();
                tx_ok(&oracle, "alice", &mut os, &mut otxn, "BEGIN");
                let want_oracle = verdict(&oracle, &mut os, &mut otxn, sql);
                assert_eq!(got, want_oracle, "{ddl}: {sql}");
                if *want == "explain" {
                    assert!(got.starts_with("explain["), "{ddl}: {sql}: {got}");
                } else {
                    assert_eq!(&got, want, "{ddl}: {sql}");
                }
                if txn.status() == TransactionStatus::Failed {
                    tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK TO sp");
                }
                // 部分適用（行）が残らない。
                assert_eq!(
                    probe_in_tx(&core, &mut s, &mut txn, "SELECT id FROM t ORDER BY id"),
                    if got == INSERTED_2 { "1;2" } else { "" },
                    "{ddl}: {sql}"
                );
                tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
                tx_ok(&oracle, "alice", &mut os, &mut otxn, "ROLLBACK");
                assert_eq!(probe_auto(&core, "alice", "SELECT id FROM t"), "");
            }
        }
    }
}

/// 評価後射影形ビュー・単純形ビュー経由は、解析の段の重ね見のゲートが閉じたまま（固定文言。受け皿は #3769。
/// オラクルは受理）。
// tracked: #3769
#[test]
fn view_inner_forms_after_ddl_stay_rejected_while_the_oracle_accepts() {
    let (core, _g, mut s) = world("sql3695-view", None);
    let (oracle, _og, mut os) = world(
        "sql3695-view-oracle",
        Some("ALTER TABLE u ADD COLUMN extra TEXT"),
    );
    for view in ["vw", "vv"] {
        let sql = format!("INSERT INTO t (id, body) SELECT id, body FROM {view}");
        let mut txn = core.new_session_transaction();
        tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
        tx_ok(
            &core,
            "alice",
            &mut s,
            &mut txn,
            "ALTER TABLE u ADD COLUMN extra TEXT",
        );
        assert_eq!(verdict(&core, &mut s, &mut txn, &sql), VIEW_GATE, "{sql}");
        assert_eq!(txn.status(), TransactionStatus::Failed);
        tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
        let mut otxn = oracle.new_session_transaction();
        tx_ok(&oracle, "alice", &mut os, &mut otxn, "BEGIN");
        assert_eq!(
            verdict(&oracle, &mut os, &mut otxn, &sql),
            INSERTED_2,
            "{sql}"
        );
        tx_ok(&oracle, "alice", &mut os, &mut otxn, "ROLLBACK");
    }
    assert_eq!(probe_auto(&core, "alice", "SELECT id FROM t"), "");
}

/// 同じ Tx で作った matview 名は、解析の段が確定済みカタログから引くため `42P01` のまま（オラクルは受理。受け皿 #3769）。
/// 拒否された Tx は部分適用を残さず、`ROLLBACK TO` で復帰できる。
// tracked: #3769
#[test]
fn matview_created_in_the_same_transaction_is_not_resolved_yet() {
    let (core, _g, mut s) = world("sql3695-same-tx", None);
    let mut txn = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    tx_ok(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "CREATE MATERIALIZED VIEW mv2 AS SELECT id, body FROM u",
    );
    tx_ok(&core, "alice", &mut s, &mut txn, "SAVEPOINT sp");
    assert_eq!(
        verdict(
            &core,
            &mut s,
            &mut txn,
            "INSERT INTO t (id, body) SELECT id, body FROM mv2"
        ),
        "42P01: undefined table: mv2"
    );
    assert_eq!(txn.status(), TransactionStatus::Failed);
    tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK TO sp");
    assert_eq!(probe_in_tx(&core, &mut s, &mut txn, "SELECT id FROM t"), "");
    tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
}

/// 他テナントの同名の matview の実体は読まれない（読み手の文脈の実体だけが材料になる）。表は共有で、行はテナントごと。
#[test]
fn matview_inner_form_reads_only_the_readers_materialization() {
    let (core, _g, mut s) = world("sql3695-tenants", None);
    let mut bs = ddl_session();
    for q in [
        "INSERT INTO u (id, body) VALUES (9, 'z')",
        "REFRESH MATERIALIZED VIEW mv",
    ] {
        auto(&core, "bob", &mut bs, q);
    }
    // 実体は読み手の文脈ごと。alice の実体は bob の行（id 9）を含まない。
    auto(&core, "alice", &mut s, "REFRESH MATERIALIZED VIEW mv");
    assert_eq!(
        probe_auto(&core, "alice", "SELECT id FROM mv ORDER BY id"),
        "1;2"
    );
    let mut txn = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    tx_ok(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "ALTER TABLE u ADD COLUMN extra TEXT",
    );
    assert_eq!(
        verdict(
            &core,
            &mut s,
            &mut txn,
            "INSERT INTO t (id, body) SELECT id, body FROM mv"
        ),
        INSERTED_2
    );
    assert_eq!(
        probe_in_tx(
            &core,
            &mut s,
            &mut txn,
            "SELECT id, body FROM t ORDER BY id"
        ),
        "1,a;2,b"
    );
    tx_ok(&core, "alice", &mut s, &mut txn, "COMMIT");
    assert_eq!(probe_auto(&core, "bob", "SELECT id FROM t"), "");
    assert_eq!(
        probe_auto(&core, "alice", "SELECT id FROM t ORDER BY id"),
        "1;2"
    );
}

/// DDL の前に張った SAVEPOINT へ `ROLLBACK TO` して DDL が巻き戻る（`has_ddl` が `false` に戻る）と、解析の段のゲートの
/// 切り替えも戻る: DDL 済みの区間ではビュー経由の内側は固定文言で拒否され、巻き戻した後は DDL を積んでいない Tx と同じく
/// 受理され、再び DDL を積むと再び拒否される（ゲートが前の区間の状態を引きずらない）。
// tracked: #3769
#[test]
fn rollback_to_a_savepoint_before_ddl_switches_the_view_gate_back_and_forth() {
    let (core, _g, mut s) = world("sql3695-sp-gate", None);
    let sql = "INSERT INTO t (id, body) SELECT id, body FROM vw";
    let mut txn = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    tx_ok(&core, "alice", &mut s, &mut txn, "SAVEPOINT sp");
    tx_ok(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "ALTER TABLE u ADD COLUMN extra TEXT",
    );
    assert_eq!(verdict(&core, &mut s, &mut txn, sql), VIEW_GATE);
    assert_eq!(txn.status(), TransactionStatus::Failed);
    // DDL ごと巻き戻る: ゲートが開き、DDL を積んでいない Tx と同じ結果になる。
    tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK TO sp");
    assert_eq!(txn.status(), TransactionStatus::InTransaction);
    assert_eq!(verdict(&core, &mut s, &mut txn, sql), INSERTED_2);
    assert_eq!(
        probe_in_tx(
            &core,
            &mut s,
            &mut txn,
            "SELECT id, body FROM t ORDER BY id"
        ),
        "1,a;2,b"
    );
    // 再び DDL を積むと、再びゲートが閉じる。
    tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK TO sp");
    tx_ok(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "ALTER TABLE u ADD COLUMN extra2 TEXT",
    );
    assert_eq!(verdict(&core, &mut s, &mut txn, sql), VIEW_GATE);
    tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
    assert_eq!(probe_auto(&core, "alice", "SELECT id FROM t"), "");
}
