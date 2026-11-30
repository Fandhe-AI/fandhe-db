//! DDL を積んだ明示トランザクションでの `EXPLAIN INSERT ... SELECT`（SQL-80・SQL-75 のポインタ、Issue #3722。
//! 設計記録: `docs/design/explicit-transaction.md`「#3722 の実装記録」）の結合テスト。
//!
//! DDL 済みの Tx の計画・`wire_code` が、同じ DDL を autocommit で確定させた別 DB の Tx と一致すること、
//! 同じ Tx で作った表・列・索引を解決すること、`EXPLAIN INSERT ... SELECT` と `INSERT ... SELECT` 本体の
//! `wire_code` が一致すること、ANALYZE が書き込み前にトリガ判定を再適用すること、ROLLBACK・`ROLLBACK TO` で
//! 巻き戻りキャッシュに未確定の状態が残らないこと、他テナントの存在・行が計画に現れないことを固定する。
//! 補強: ANALYZE がトリガ判定を書き込みの前に再適用すること（`dropped` の Tx は拒否・そうでない DDL 済みの Tx は
//! 発火してオラクルと一致）、本体が拒否する形（ルーチン呼び出し・評価後射影形ビュー・集合返却関数・再帰 CTE）の
//! `wire_code`・文言が本体と一致すること、確認点の掃引による中断（`57014`）、他テナントだけが持つ対象が
//! 誰も持たない世界と区別できないことを、計画・状態の絶対値で固定する。
//! PostgreSQL 17 との実機照合は未実施（#3698）。

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::mode::SessionState;
use engine::sql::transaction::{SessionTransaction, TransactionStatus};
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::sql3737_common::{brief, cell, probe_auto, probe_in_tx};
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

/// 結果の全文表現（成功は計画の各行〔`*_time_ms` を除く〕、失敗は `<SQLSTATE>: <文言>`）。
fn plan_text<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> Result<Vec<String>, String> {
    match tx_as(core, "alice", session, txn, sql) {
        Ok(SqlOutcome::Explain(r)) => Ok(r
            .rows
            .iter()
            .filter_map(|row| row.cells.first().map(cell))
            .filter(|line| !line.contains("_time_ms"))
            .collect()),
        Ok(other) => Err(format!("not an EXPLAIN: {}", brief(&Ok(other)))),
        Err(e) => Err(format!("{}: {e}", e.wire_code())),
    }
}

/// 本体（`INSERT ... SELECT`）の結果の全文表現（`Insert` は影響行数、失敗は `<SQLSTATE>: <文言>`）。
fn body_text<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> String {
    brief(&tx_as(core, "alice", session, txn, sql))
}

/// `INSERT INTO <挿入先> (id, body) SELECT id, body FROM u`（`u` は 2 行）の素の `EXPLAIN` の計画。
const PLAN_BASIC: [&str; 8] = [
    "insert",
    "insert_source: select",
    "on_conflict: none",
    "returning: none",
    "operation_id: none",
    "-> select",
    "     scalar_plan: plain_scan",
    "     access_path: full_scan",
];

/// 同じ文の `EXPLAIN ANALYZE`（所要時間の行を除く）。`actual_rows` は INSERT ノード自身の出力行数（RETURNING なしで 0）。
const PLAN_ANALYZE_BASIC: [&str; 10] = [
    "insert",
    "insert_source: select",
    "on_conflict: none",
    "returning: none",
    "operation_id: none",
    "actual_rows: 0",
    "actual_loops: 1",
    "-> select",
    "     scalar_plan: plain_scan",
    "     access_path: full_scan",
];

fn strs(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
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
const FORMS: [&str; 8] = [
    "EXPLAIN INSERT INTO t (id, body) SELECT id, body FROM u",
    "EXPLAIN INSERT INTO t (id, body) SELECT id, body FROM u WHERE id = 1",
    "EXPLAIN INSERT INTO t (id, body) SELECT a.id, a.body FROM u a JOIN u b ON a.id = b.id",
    "EXPLAIN INSERT INTO t (id, body) SELECT id, body FROM u UNION SELECT id, body FROM u",
    "EXPLAIN INSERT INTO t (id, body) SELECT 1, 'x'",
    "EXPLAIN (FORMAT JSON) INSERT INTO t (id, body) SELECT id, body FROM u",
    "EXPLAIN INSERT INTO t (id, body) SELECT id, body FROM u ON CONFLICT (id) DO NOTHING",
    "EXPLAIN INSERT INTO t (id, grp) SELECT id, COUNT(*) FROM u GROUP BY id",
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

/// ANALYZE: 実行され（計画の全行・書かれた行の内容が絶対値どおり）、COMMIT で残り ROLLBACK で消える。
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
    assert_eq!(
        plan_text(&core, &mut s, &mut txn, sql),
        Ok(strs(&PLAN_ANALYZE_BASIC))
    );
    // 同じ Tx の中では書かれた行（内容まで）が見え、他の列は NULL のまま。
    assert_eq!(
        probe_in_tx(
            &core,
            &mut s,
            &mut txn,
            "SELECT id, body, extra FROM t ORDER BY id"
        ),
        "1,a,NULL;2,b,NULL"
    );
    tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
    assert_eq!(count(&core, "alice", "t"), 0);
    assert_eq!(probe_auto(&core, "alice", "SELECT id, body FROM t"), "");
    let mut txn = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    tx_ok(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "ALTER TABLE t ADD COLUMN extra TEXT",
    );
    assert_eq!(
        plan_text(&core, &mut s, &mut txn, sql),
        Ok(strs(&PLAN_ANALYZE_BASIC))
    );
    tx_ok(&core, "alice", &mut s, &mut txn, "COMMIT");
    assert_eq!(count(&core, "alice", "t"), 2);
    assert_eq!(
        probe_auto(&core, "alice", "SELECT id, body, extra FROM t ORDER BY id"),
        "1,a,NULL;2,b,NULL"
    );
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
    assert_eq!(
        plan_text(&core, &mut s, &mut txn, sql),
        Ok(strs(&PLAN_BASIC))
    );
    tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK TO after_ddl");
    assert_eq!(
        plan_text(&core, &mut s, &mut txn, sql),
        Ok(strs(&PLAN_BASIC))
    );
    assert_eq!(txn.status(), TransactionStatus::InTransaction);
    tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK TO before_ddl");
    // DDL の前へ戻すと表 `n` は無い。計画も本体も同じ SQLSTATE・文言で拒否し、Tx は `Failed` になる。
    assert_eq!(
        plan_text(&core, &mut s, &mut txn, sql),
        Err("42P01: undefined table: n".to_string())
    );
    assert_eq!(txn.status(), TransactionStatus::Failed);
    tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK TO before_ddl");
    assert_eq!(txn.status(), TransactionStatus::InTransaction);
    assert_eq!(
        body_text(
            &core,
            &mut s,
            &mut txn,
            "INSERT INTO n (id, body) SELECT id, body FROM u"
        ),
        "42P01: undefined table: n"
    );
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
    assert_eq!(
        plan_text(&core, &mut s, &mut txn, sql),
        Ok(strs(&PLAN_BASIC))
    );
    // 別セッションからは未確定の表は見えない。
    let mut other = ddl_session();
    let mut otxn = core.new_session_transaction();
    tx_ok(&core, "alice", &mut other, &mut otxn, "BEGIN");
    assert_eq!(
        plan_text(&core, &mut other, &mut otxn, sql),
        Err("42P01: undefined table: n".to_string())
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

// ---- 補強: トリガ判定の再適用・本体と同じ拒否・中断・越境 ----

/// `dropped` の Tx のトリガ判定の拒否（`INSERT` のトリガを持つ表への `INSERT ... SELECT` 本体と同じ文言）。
const TRIGGER_GATE: &str = "0A000: not supported inside an explicit transaction: this statement is not supported on a table with triggers after DDL inside a transaction block yet";
/// 入口の許可リストの拒否（内側が許可外の形）。
const SHAPE_GATE: &str = "0A000: not supported inside an explicit transaction: this statement is not supported after DDL inside a transaction block yet";
/// DDL 済みの Tx でビューを読む形の拒否。
const VIEW_GATE: &str = "0A000: not supported inside an explicit transaction: reading a view after DDL inside a transaction block is not supported yet";

const AUDIT_FN: &str = "CREATE FUNCTION trg_ins() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO audit (tg, op, n) VALUES (TG_NAME, TG_OP, NEW.id); RETURN NEW; END $$";

/// 挿入先の組: `s.t`（AFTER INSERT のトリガ）・`s.t2`（トリガなし）・`s.t3`（AFTER UPDATE のトリガだけ）。`w` は DROP 用。
const TRG_SETUP: [&str; 9] = [
    "CREATE SCHEMA s",
    "CREATE TABLE s.t (id BIGINT PRIMARY KEY, body TEXT)",
    "CREATE TABLE s.t2 (id BIGINT PRIMARY KEY, body TEXT)",
    "CREATE TABLE s.t3 (id BIGINT PRIMARY KEY, body TEXT)",
    "CREATE TABLE audit (tg TEXT, op TEXT, n BIGINT)",
    "CREATE TABLE w (id BIGINT PRIMARY KEY)",
    AUDIT_FN,
    "CREATE TRIGGER t_ai AFTER INSERT ON s.t FOR EACH ROW EXECUTE FUNCTION trg_ins()",
    "CREATE TRIGGER t3_au AFTER UPDATE ON s.t3 FOR EACH ROW EXECUTE FUNCTION trg_ins()",
];

/// 本体が拒否する形の材料（ルーチン・集合返却関数。ルーチンはセッションの登録簿に載るため、Tx を流すセッションで作る）。
const FORM_FUNCTIONS: [&str; 2] = [
    "CREATE FUNCTION one() RETURNS BIGINT LANGUAGE sql AS $$ SELECT 1 $$",
    "CREATE FUNCTION sf() RETURNS SETOF BIGINT LANGUAGE sql AS $$ SELECT 5 $$",
];

fn trigger_world(label: &str, committed_ddl: Option<&str>) -> (EngineCore, CleanupGuard) {
    let (core, guard) = seeded(label);
    let mut session = ddl_session();
    // 評価後射影形ビュー（永続のカタログに載る）。
    auto(
        &core,
        "alice",
        &mut session,
        "CREATE VIEW vv AS SELECT id, body FROM u ORDER BY id LIMIT 5",
    );
    for q in TRG_SETUP.iter() {
        auto(&core, "alice", &mut session, q);
    }
    if let Some(ddl) = committed_ddl {
        auto(&core, "alice", &mut session, ddl);
    }
    (core, guard)
}

/// 観測する 4 つ（`s.t`・`s.t2`・`s.t3` の行と監査）。
const STATE: [&str; 4] = [
    "SELECT id, body FROM s.t ORDER BY id",
    "SELECT id, body FROM s.t2 ORDER BY id",
    "SELECT id, body FROM s.t3 ORDER BY id",
    "SELECT tg, op, n FROM audit ORDER BY n, tg, op",
];

const EMPTY: [&str; 4] = ["", "", "", ""];

fn state_tx<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
) -> Vec<String> {
    STATE
        .iter()
        .map(|q| probe_in_tx(core, session, txn, q))
        .collect()
}

fn state_auto(core: &EngineCore) -> Vec<String> {
    STATE.iter().map(|q| probe_auto(core, "alice", q)).collect()
}

/// 受理なら `accepted`、拒否なら `<SQLSTATE>: <文言>`。
fn verdict<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> String {
    match tx_as(core, "alice", session, txn, sql) {
        Ok(_) => "accepted".to_string(),
        Err(e) => format!("{}: {e}", e.wire_code()),
    }
}

const ANALYZE_INTO_T: &str = "EXPLAIN ANALYZE INSERT INTO s.t (id, body) SELECT id, body FROM u";

/// ANALYZE のトリガ判定の再適用（`dropped` の Tx）: INSERT のトリガを持つ表（`ON CONFLICT DO UPDATE` では UPDATE の
/// トリガだけを持つ表も）への `EXPLAIN ANALYZE INSERT ... SELECT` は、本体と同じ `0A000`・文言で書き込みの前に拒否される。
/// 行も監査も残らず（部分適用なし）、Tx は `Failed`、`ROLLBACK TO` で復帰する。素の `EXPLAIN` は行もトリガの副作用も残さない。
/// トリガを持たない表・UPDATE のトリガだけの表への `DO NOTHING` は受理されて書かれる（対照）。
// tracked: #3692
#[test]
fn explain_analyze_insert_select_on_dropped_tx_is_rejected_before_any_write() {
    let (core, _g) = trigger_world("sql3722-trg-drop", None);
    let mut s = ddl_session();
    let mut txn = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    tx_ok(&core, "alice", &mut s, &mut txn, "DROP TABLE w");
    tx_ok(&core, "alice", &mut s, &mut txn, "SAVEPOINT sp");
    // 素の EXPLAIN: 受理され、行も監査も残らない。
    assert_eq!(
        plan_text(
            &core,
            &mut s,
            &mut txn,
            "EXPLAIN INSERT INTO s.t (id, body) SELECT id, body FROM u"
        ),
        Ok(strs(&PLAN_BASIC))
    );
    assert_eq!(state_tx(&core, &mut s, &mut txn), EMPTY.to_vec());
    let rejected = [
        ANALYZE_INTO_T,
        "EXPLAIN (ANALYZE, TIMING OFF, SUMMARY OFF) INSERT INTO s.t (id, body) SELECT id, body FROM u",
        "EXPLAIN ANALYZE INSERT INTO s.t (id, body) SELECT id, body FROM u ON CONFLICT (id) DO NOTHING",
        "EXPLAIN ANALYZE INSERT INTO s.t (id, body) SELECT id, body FROM u ON CONFLICT (id) DO UPDATE SET body = 'z'",
        "EXPLAIN ANALYZE INSERT INTO s.t3 (id, body) SELECT id, body FROM u ON CONFLICT (id) DO UPDATE SET body = 'z'",
        // 本体も同じ判定（EXPLAIN ANALYZE が本体より緩くない）。
        "INSERT INTO s.t (id, body) SELECT id, body FROM u",
        "INSERT INTO s.t3 (id, body) SELECT id, body FROM u ON CONFLICT (id) DO UPDATE SET body = 'z'",
    ];
    for sql in rejected {
        assert_eq!(verdict(&core, &mut s, &mut txn, sql), TRIGGER_GATE, "{sql}");
        assert_eq!(txn.status(), TransactionStatus::Failed, "{sql}");
        tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK TO sp");
        assert_eq!(txn.status(), TransactionStatus::InTransaction, "{sql}");
        assert_eq!(
            state_tx(&core, &mut s, &mut txn),
            EMPTY.to_vec(),
            "partial application: {sql}"
        );
    }
    // 対照: トリガの無い表は受理され、行が書かれる（監査は空のまま）。
    assert_eq!(
        plan_text(
            &core,
            &mut s,
            &mut txn,
            "EXPLAIN ANALYZE INSERT INTO s.t2 (id, body) SELECT id, body FROM u"
        ),
        Ok(strs(&PLAN_ANALYZE_BASIC))
    );
    assert_eq!(
        state_tx(&core, &mut s, &mut txn),
        ["", "1,a;2,b", "", ""].map(String::from).to_vec()
    );
    tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK TO sp");
    // 対照: UPDATE のトリガだけの表への DO NOTHING は INSERT のトリガに当たらない。
    assert_eq!(
        verdict(
            &core,
            &mut s,
            &mut txn,
            "EXPLAIN ANALYZE INSERT INTO s.t3 (id, body) SELECT id, body FROM u ON CONFLICT (id) DO NOTHING"
        ),
        "accepted"
    );
    assert_eq!(
        state_tx(&core, &mut s, &mut txn),
        ["", "", "1,a;2,b", ""].map(String::from).to_vec()
    );
    tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
    assert_eq!(state_auto(&core), EMPTY.to_vec());
    // 対照: DDL を確定させた世界の Tx は同じ文を受理して発火する（拒否は `dropped` の Tx だけの厳格側）。
    let (oracle, _og) = trigger_world("sql3722-trg-drop-oracle", Some("DROP TABLE w"));
    let mut os = ddl_session();
    let mut otxn = oracle.new_session_transaction();
    tx_ok(&oracle, "alice", &mut os, &mut otxn, "BEGIN");
    assert_eq!(
        verdict(&oracle, &mut os, &mut otxn, ANALYZE_INTO_T),
        "accepted"
    );
    assert_eq!(
        state_tx(&oracle, &mut os, &mut otxn),
        ["1,a;2,b", "", "", "t_ai,INSERT,1;t_ai,INSERT,2"]
            .map(String::from)
            .to_vec()
    );
    tx_ok(&oracle, "alice", &mut os, &mut otxn, "ROLLBACK");
}

/// ANALYZE のトリガ判定の再適用（`dropped` でない DDL 済みの Tx）: 受理されてトリガが発火し、計画・書かれた行・監査が
/// DDL を確定させた世界と一致する（絶対値も固定）。素の `EXPLAIN` は行もトリガの副作用も残さない。`ROLLBACK TO` で全部戻り、
/// COMMIT で行と監査が残る。
#[test]
fn explain_analyze_insert_select_on_ddl_tx_fires_triggers_like_the_oracle() {
    const FIRED: [&str; 4] = ["1,a;2,b", "", "", "t_ai,INSERT,1;t_ai,INSERT,2"];
    for (i, ddl) in [
        "ALTER TABLE u ADD COLUMN extra TEXT",
        "CREATE TABLE zz (id BIGINT PRIMARY KEY)",
    ]
    .iter()
    .enumerate()
    {
        let (core, _g) = trigger_world(&format!("sql3722-trg-alter-{i}"), None);
        let (oracle, _og) = trigger_world(&format!("sql3722-trg-alter-o{i}"), Some(ddl));
        let mut s = ddl_session();
        let mut os = ddl_session();
        let mut txn = core.new_session_transaction();
        let mut otxn = oracle.new_session_transaction();
        tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
        tx_ok(&oracle, "alice", &mut os, &mut otxn, "BEGIN");
        tx_ok(&core, "alice", &mut s, &mut txn, ddl);
        for (c, ss, t) in [(&core, &mut s, &mut txn), (&oracle, &mut os, &mut otxn)] {
            tx_ok(c, "alice", ss, t, "SAVEPOINT sp");
            // 素の EXPLAIN: 行も監査も残らない。
            assert_eq!(
                plan_text(
                    c,
                    ss,
                    t,
                    "EXPLAIN INSERT INTO s.t (id, body) SELECT id, body FROM u"
                ),
                Ok(strs(&PLAN_BASIC)),
                "{ddl}"
            );
            assert_eq!(state_tx(c, ss, t), EMPTY.to_vec(), "{ddl}");
            // ANALYZE: 計画の全行・行・監査が絶対値どおり（DDL を積んだ側とオラクルで同じ）。
            assert_eq!(
                plan_text(c, ss, t, ANALYZE_INTO_T),
                Ok(strs(&PLAN_ANALYZE_BASIC)),
                "{ddl}"
            );
            assert_eq!(state_tx(c, ss, t), FIRED.to_vec(), "{ddl}");
            tx_ok(c, "alice", ss, t, "ROLLBACK TO sp");
            assert_eq!(t.status(), TransactionStatus::InTransaction, "{ddl}");
            assert_eq!(state_tx(c, ss, t), EMPTY.to_vec(), "{ddl}");
            assert_eq!(
                plan_text(c, ss, t, ANALYZE_INTO_T),
                Ok(strs(&PLAN_ANALYZE_BASIC)),
                "{ddl}"
            );
            // 2 回目の書き込みは主キー衝突（本体と同じ SQLSTATE・文言）で、Tx は Failed のまま行は増えない。
            let again = verdict(c, ss, t, ANALYZE_INTO_T);
            assert!(again.starts_with("23505"), "{ddl}: {again}");
            assert_eq!(t.status(), TransactionStatus::Failed, "{ddl}");
            tx_ok(c, "alice", ss, t, "ROLLBACK TO sp");
            assert_eq!(state_tx(c, ss, t), EMPTY.to_vec(), "{ddl}");
            assert_eq!(
                plan_text(c, ss, t, ANALYZE_INTO_T),
                Ok(strs(&PLAN_ANALYZE_BASIC)),
                "{ddl}"
            );
        }
        tx_ok(&core, "alice", &mut s, &mut txn, "COMMIT");
        tx_ok(&oracle, "alice", &mut os, &mut otxn, "COMMIT");
        assert_eq!(state_auto(&core), FIRED.to_vec(), "{ddl}");
        assert_eq!(state_auto(&oracle), FIRED.to_vec(), "{ddl}");
    }
}

/// 本体が拒否する形（ルーチン呼び出し・評価後射影形ビュー・集合返却関数・再帰 CTE）は、DDL 済みの Tx で
/// `EXPLAIN`・`EXPLAIN ANALYZE`・本体の 3 つが同じ SQLSTATE・文言で拒否され（`dropped` の Tx も同じ）、Tx は `Failed`、
/// 行も監査も書かれない。ルーチン・ビューは DDL を確定させた世界では素の `EXPLAIN` が受理・本体の拒否と食い違うため、
/// 対照として固定する（許可する形を広げるのは #3695）。
// tracked: #3695
#[test]
fn explain_insert_select_shapes_the_body_rejects_are_rejected_with_the_same_message() {
    const RECURSIVE: &str = "0A000: feature not supported: WITH RECURSIVE is supported only in a top-level SELECT statement";
    const SRF: &str = "42601: unsupported SQL syntax: unexpected trailing tokens after statement (multiple statements are not supported)";
    const ROUTINE_BODY: &str = "0A000: feature not supported: calling a LANGUAGE sql or plpgsql function is not supported in this context";
    const VIEW_EXPLAIN: &str = "42601: unsupported SQL syntax: EXPLAIN is not supported for a view with an aggregate/LIMIT body";
    // (内側, DDL 済みの Tx での拒否)
    let shapes = [
        ("(id, body) SELECT one(), 'x'", SHAPE_GATE),
        ("(id, body) SELECT id, body FROM vv", VIEW_GATE),
        ("(id) SELECT * FROM sf()", SRF),
        (
            "(id) WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r WHERE n < 3) SELECT n FROM r",
            RECURSIVE,
        ),
    ];
    for (k, ddl) in ["ALTER TABLE u ADD COLUMN extra TEXT", "DROP TABLE w"]
        .iter()
        .enumerate()
    {
        for (j, (inner, want)) in shapes.iter().enumerate() {
            let (core, _g) = trigger_world(&format!("sql3722-shape-{k}-{j}"), None);
            let mut s = ddl_session();
            for q in FORM_FUNCTIONS {
                auto(&core, "alice", &mut s, q);
            }
            let mut txn = core.new_session_transaction();
            tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
            tx_ok(&core, "alice", &mut s, &mut txn, ddl);
            tx_ok(&core, "alice", &mut s, &mut txn, "SAVEPOINT sp");
            let body = format!("INSERT INTO s.t2 {inner}");
            for sql in [
                format!("EXPLAIN {body}"),
                format!("EXPLAIN ANALYZE {body}"),
                body.clone(),
            ] {
                assert_eq!(
                    verdict(&core, &mut s, &mut txn, &sql),
                    *want,
                    "{ddl}: {sql}"
                );
                assert_eq!(txn.status(), TransactionStatus::Failed, "{ddl}: {sql}");
                tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK TO sp");
                assert_eq!(
                    state_tx(&core, &mut s, &mut txn),
                    EMPTY.to_vec(),
                    "partial application: {ddl}: {sql}"
                );
            }
            tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
        }
    }
    // 対照（DDL を確定させた世界の Tx）: ルーチンは素の EXPLAIN だけ受理・本体と ANALYZE は拒否。
    // 評価後射影形ビューは素の EXPLAIN が 42601・本体は受理。
    let (oracle, _og) = trigger_world(
        "sql3722-shape-oracle",
        Some("ALTER TABLE u ADD COLUMN extra TEXT"),
    );
    let mut os = ddl_session();
    for q in FORM_FUNCTIONS {
        auto(&oracle, "alice", &mut os, q);
    }
    let mut otxn = oracle.new_session_transaction();
    tx_ok(&oracle, "alice", &mut os, &mut otxn, "BEGIN");
    let routine = "INSERT INTO s.t2 (id, body) SELECT one(), 'x'";
    assert_eq!(
        verdict(&oracle, &mut os, &mut otxn, &format!("EXPLAIN {routine}")),
        "accepted"
    );
    assert_eq!(verdict(&oracle, &mut os, &mut otxn, routine), ROUTINE_BODY);
    tx_ok(&oracle, "alice", &mut os, &mut otxn, "ROLLBACK");
    let mut otxn = oracle.new_session_transaction();
    tx_ok(&oracle, "alice", &mut os, &mut otxn, "BEGIN");
    let view = "INSERT INTO s.t2 (id, body) SELECT id, body FROM vv";
    assert_eq!(
        verdict(&oracle, &mut os, &mut otxn, &format!("EXPLAIN {view}")),
        VIEW_EXPLAIN
    );
    tx_ok(&oracle, "alice", &mut os, &mut otxn, "ROLLBACK");
    let mut otxn = oracle.new_session_transaction();
    tx_ok(&oracle, "alice", &mut os, &mut otxn, "BEGIN");
    assert_eq!(verdict(&oracle, &mut os, &mut otxn, view), "accepted");
    assert_eq!(
        probe_in_tx(
            &oracle,
            &mut os,
            &mut otxn,
            "SELECT id, body FROM s.t2 ORDER BY id"
        ),
        "1,a;2,b"
    );
    tx_ok(&oracle, "alice", &mut os, &mut otxn, "ROLLBACK");
}
