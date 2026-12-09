//! DROP を積んだ明示トランザクションでの `EXPLAIN` 系（SQL-80・SQL-75 のポインタ、Issue #3721。
//! 設計記録: `docs/design/explicit-transaction.md`「#3721 の実装記録」）の結合テスト。
//!
//! `dropped` の Tx の `EXPLAIN` は、DROP を autocommit で確定させた別 DB の（DDL を積んでいない）Tx と
//! 出力・`wire_code` が一致すること、消えた表は `42P01`、`removed` の Tx は `0A000` のままであること、
//! ROLLBACK・`ROLLBACK TO` で巻き戻ること、他テナントの存在・行が計画に現れないことを固定する。
//! PostgreSQL 17 との実機照合は docs/design/explicit-transaction.md の「PG17 との差（Issue #3698）」節に記録した。

use engine::catalog::{ColumnDef, ColumnType, TableSchema};
use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::recovery::required_op_id::OperationId;
use engine::row_codec::Value;
use engine::search_engine::{self, HnswScope};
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
    let mut last = None;
    for part in sql.split(" ;; ") {
        let r = core.execute_sql_in_txn(&ctx(tenant), session, txn, part);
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
        "EXPLAIN SELECT id FROM t",
        "EXPLAIN ANALYZE SELECT id FROM t",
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
            "ALTER TABLE t RENAME TO t_rn ;; ALTER TABLE t_rn RENAME TO t",
        );
        assert_eq!(
            run(&core, "alice", &mut s, &mut txn, sql),
            Err("0A000"),
            "{sql}"
        );
    }
}

/// トリガ付きの表への `EXPLAIN ANALYZE INSERT` は DROP の後でも発火し、DROP を確定させた世界と同じ結果になる
/// （Issue #3770 で事前拒否を外した）。静的な `EXPLAIN INSERT` は書かない。
#[test]
fn explain_analyze_insert_on_trigger_table_after_drop_fires_like_oracle() {
    let setup_sql = [
        "CREATE SCHEMA s",
        "CREATE TABLE s.tt (id BIGINT PRIMARY KEY, body TEXT)",
        "CREATE FUNCTION trg() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END $$",
        "CREATE TRIGGER tg BEFORE INSERT ON s.tt FOR EACH ROW EXECUTE FUNCTION trg()",
    ];
    let analyze =
        format!("{ANALYZE} INSERT INTO s.tt (id, body) VALUES (1, 'a') USING OPERATION_ID 'x3721'");
    let mut results = Vec::new();
    for in_tx in [true, false] {
        let (core, _g) = seeded(&format!("sql3721-trigger-{in_tx}"));
        let mut s = ddl_session();
        for sql in setup_sql {
            auto(&core, "alice", &mut s, sql);
        }
        if !in_tx {
            auto(&core, "alice", &mut s, "DROP TABLE x");
        }
        let mut txn = core.new_session_transaction();
        tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
        if in_tx {
            tx_ok(&core, "alice", &mut s, &mut txn, "DROP TABLE x");
        }
        assert!(runm(
            &core,
            "alice",
            &mut s,
            &mut txn,
            "EXPLAIN INSERT INTO s.tt (id, body) VALUES (1, 'a')"
        )
        .is_ok());
        let got = runm(&core, "alice", &mut s, &mut txn, &analyze);
        assert!(got.is_ok(), "{got:?}");
        let rows = runm(
            &core,
            "alice",
            &mut s,
            &mut txn,
            "SELECT id, body FROM s.tt ORDER BY id",
        );
        assert_eq!(txn.status(), TransactionStatus::InTransaction);
        tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
        results.push((got, rows));
    }
    assert_eq!(results[0], results[1]);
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

// ---- 以降: 差分の追加固定（監査指摘への対応）。比較基準はすべてオラクル（DROP を autocommit で確定させた世界）。 ----

/// 計画の全セルまたは結果行の文字列表現。エラーは `wire_code` と文言を併せて返す（文言の一致も比較する）。
fn runm<'a>(
    core: &'a EngineCore,
    tenant: &str,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> Result<String, String> {
    match tx_as(core, tenant, session, txn, sql) {
        Ok(SqlOutcome::Explain(r)) => Ok(format!("{:?}", r.rows)),
        Ok(SqlOutcome::Query(r)) => Ok(format!("{:?}", r.rows)),
        Ok(other) => Ok(format!("{other:?}")),
        Err(e) => Err(format!("{}: {e}", e.wire_code())),
    }
}

/// Tx を開いて `drop_in_tx` を積み、`stmts` を順に流した結果を返す（`guard` が真なら各文を SAVEPOINT で囲み、
/// 失敗・成功のどちらでも文の前へ戻す。最後は COMMIT）。
fn play(
    core: &EngineCore,
    tenant: &str,
    session: &mut SessionState,
    drop_in_tx: &[&str],
    stmts: &[String],
    guard: bool,
) -> Vec<Result<String, String>> {
    let mut txn = core.new_session_transaction();
    tx_ok(core, tenant, session, &mut txn, "BEGIN");
    for d in drop_in_tx {
        tx_ok(core, tenant, session, &mut txn, d);
    }
    let mut out = Vec::new();
    for st in stmts {
        if guard {
            tx_ok(core, tenant, session, &mut txn, "SAVEPOINT g");
        }
        out.push(runm(core, tenant, session, &mut txn, st));
        if guard {
            tx_ok(core, tenant, session, &mut txn, "ROLLBACK TO g");
        }
    }
    // 失敗した Tx の COMMIT は拒否される（`25P02`）ので、結果は見ずに閉じる。
    if tx_as(core, tenant, session, &mut txn, "COMMIT").is_err() {
        tx_ok(core, tenant, session, &mut txn, "ROLLBACK");
    }
    out
}

fn strings(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

/// 自動コミットで 1 文を流した結果の文字列表現（`Err` は `wire_code` と文言）。
fn dump(core: &EngineCore, tenant: &str, sql: &str) -> Result<String, String> {
    match core.execute_sql_in_session(&ctx(tenant), &mut ddl_session(), sql) {
        Ok(SqlOutcome::Query(r)) => Ok(format!("{:?}", r.rows)),
        Ok(SqlOutcome::Explain(r)) => Ok(format!("{:?}", r.rows)),
        Ok(other) => Ok(format!("{other:?}")),
        Err(e) => Err(format!("{}: {e}", e.wire_code())),
    }
}

/// 差分表の 1 件分。`setup` は SETUP・初期行の後に autocommit で流す追加の準備、`session` は両側のセッションに
/// 流す SET、`drop_sql` はテスト側では Tx 内で、オラクル側では先に確定させて流す。
struct Spec<'s> {
    label: &'s str,
    setup: &'s [&'s str],
    session: &'s [&'s str],
    drop_sql: &'s [&'s str],
    stmts: Vec<String>,
    guard: bool,
    dumps: &'s [&'s str],
}

const SEED_ROWS: &str =
    "INSERT INTO t (id, body, grp) VALUES (1, 'a', 1), (2, 'b', 2) USING OPERATION_ID 'seed3721'";

fn bound_session() -> SessionState {
    let mut s = ddl_session();
    assert!(s.bind_resolution_tenant("alice"));
    s
}

/// [`differential_raw`] の結果。`(テスト側の結果, オラクル側の結果, テスト側の COMMIT 後の中身, オラクル側の同)`。
type Raw = (
    Vec<Result<String, String>>,
    Vec<Result<String, String>>,
    Vec<Result<String, String>>,
    Vec<Result<String, String>>,
);

/// テスト側（Tx 内で DROP）とオラクル側（DROP 確定済み）で同じ `stmts` を流し、`(テスト側, オラクル側)` の結果と
/// COMMIT 後の表の中身を返す（比較はしない）。
fn differential_raw(spec: &Spec) -> Raw {
    let mut worlds = Vec::new();
    for (name, in_tx) in [("core", true), ("oracle", false)] {
        let (core, guard) = seeded(&format!("{}-{name}", spec.label));
        let mut setup_session = ddl_session();
        auto(&core, "alice", &mut setup_session, SEED_ROWS);
        for s in spec.setup {
            auto(&core, "alice", &mut setup_session, s);
        }
        if !in_tx {
            for d in spec.drop_sql {
                auto(&core, "alice", &mut setup_session, d);
            }
        }
        let mut s = bound_session();
        for sql in spec.session {
            auto(&core, "alice", &mut s, sql);
        }
        let drops: &[&str] = if in_tx { spec.drop_sql } else { &[] };
        let results = play(&core, "alice", &mut s, drops, &spec.stmts, spec.guard);
        let dumps: Vec<_> = spec.dumps.iter().map(|d| dump(&core, "alice", d)).collect();
        worlds.push((results, dumps, guard));
    }
    let (want, want_dumps, _) = worlds.swap_remove(1);
    let (got, got_dumps, _) = worlds.swap_remove(0);
    (got, want, got_dumps, want_dumps)
}

/// [`differential_raw`] の全文一致版。結果・COMMIT 後の表の中身のどちらかが違えば失敗する。
fn differential(spec: &Spec) -> Vec<Result<String, String>> {
    let (got, want, got_dumps, want_dumps) = differential_raw(spec);
    for (i, st) in spec.stmts.iter().enumerate() {
        assert_eq!(
            got[i],
            want[i],
            "{}: {}: {st}",
            spec.label,
            spec.drop_sql.join("; ")
        );
    }
    assert_eq!(got_dumps, want_dumps, "{}: committed contents", spec.label);
    got
}

const ANALYZE: &str = "EXPLAIN (ANALYZE, TIMING OFF, SUMMARY OFF)";

/// 3a: トリガの無い表では `EXPLAIN ANALYZE UPDATE`・`DELETE`・`INSERT` は実行され、行数・COMMIT 後の表の中身が
/// オラクルと一致する。一意索引を DROP した Tx では重複が通り、無関係な DROP では `23505` のまま（古いカタログを
/// 引いていない）。
#[test]
fn explain_analyze_dml_after_drop_matches_oracle_and_commit_applies() {
    let stmts = strings(&[
        &format!("{ANALYZE} UPDATE t SET body = 'u' WHERE id = 1"),
        &format!("{ANALYZE} DELETE FROM t WHERE id = 2"),
        &format!(
            "{ANALYZE} INSERT INTO t (id, body, grp) VALUES (3, 'c', 3) USING OPERATION_ID 'e3'"
        ),
        "SAVEPOINT dup",
        // `grp = 1` は行 1 と重複する。`t_uni` を DROP した世界では通り、そうでなければ `23505`。
        &format!(
            "{ANALYZE} INSERT INTO t (id, body, grp) VALUES (4, 'd', 1) USING OPERATION_ID 'e4'"
        ),
        "ROLLBACK TO dup",
        "SAVEPOINT dup2",
        &format!("{ANALYZE} UPDATE t SET grp = 1 WHERE id = 3"),
        "ROLLBACK TO dup2",
        "SELECT id, body, grp FROM t ORDER BY id",
    ]);
    for (i, drop_sql) in [
        &["DROP TABLE x"][..],
        &["DROP INDEX t_uni"][..],
        &["DROP INDEX t_body"][..],
    ]
    .into_iter()
    .enumerate()
    {
        let got = differential(&Spec {
            label: &format!("sql3721-a-{i}"),
            setup: &[],
            session: &[],
            drop_sql,
            stmts: stmts.clone(),
            guard: false,
            dumps: &["SELECT id, body, grp FROM t ORDER BY id"],
        });
        let unique_dropped = drop_sql[0] == "DROP INDEX t_uni";
        // 重複 INSERT（添字 4）: 一意索引を DROP した世界だけ受理される。
        assert_eq!(got[4].is_ok(), unique_dropped, "{drop_sql:?}: {:?}", got[4]);
        if !unique_dropped {
            assert!(
                got[4].as_ref().is_err_and(|e| e.starts_with("23505")),
                "{:?}",
                got[4]
            );
        }
        for r in &got[..3] {
            assert!(r.is_ok(), "{drop_sql:?}: {r:?}");
        }
    }
}

/// 3a: `ROLLBACK` した Tx の `EXPLAIN ANALYZE <DML>` は何も残さない（オラクルの ROLLBACK と一致）。
#[test]
fn explain_analyze_dml_after_drop_rolls_back_like_oracle() {
    let mut worlds = Vec::new();
    for (name, in_tx) in [("core", true), ("oracle", false)] {
        let (core, guard) = seeded(&format!("sql3721-rb-{name}"));
        let mut s = ddl_session();
        auto(&core, "alice", &mut s, SEED_ROWS);
        if !in_tx {
            auto(&core, "alice", &mut s, "DROP TABLE x");
        }
        let mut txn = core.new_session_transaction();
        tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
        if in_tx {
            tx_ok(&core, "alice", &mut s, &mut txn, "DROP TABLE x");
        }
        let mut res = Vec::new();
        for sql in [
            format!("{ANALYZE} UPDATE t SET body = 'u'"),
            format!("{ANALYZE} DELETE FROM t WHERE id = 1"),
            format!("{ANALYZE} INSERT INTO t (id, body, grp) VALUES (9, 'z', 9) USING OPERATION_ID 'rb1'"),
            "SELECT id, body FROM t ORDER BY id".to_string(),
        ] {
            res.push(runm(&core, "alice", &mut s, &mut txn, &sql));
        }
        tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
        let after = dump(&core, "alice", "SELECT id, body FROM t ORDER BY id");
        worlds.push((res, after, guard));
    }
    assert_eq!(worlds[0].0, worlds[1].0);
    assert_eq!(worlds[0].1, worlds[1].1);
    // Tx 内の SELECT は書き込みの結果を見せ、ROLLBACK 後は変更前の 2 行に戻る（見え方が異なる）。
    assert!(worlds[0].0[3].is_ok());
    assert_ne!(worlds[0].0[3], worlds[0].1);
}

/// 3a: トリガ付きの表への `EXPLAIN ANALYZE UPDATE`・`DELETE` は、DROP の後でも発火して DROP を確定させた後の Tx と
/// 同じ結果になる（Issue #3737 で事前拒否を外した）。`INSERT` は #3770 で同様に外した。
/// 静的な `EXPLAIN` は受理される。
#[test]
fn explain_analyze_dml_on_trigger_table_after_drop_fires_for_update_delete_and_insert() {
    for (event, analyze, plain) in [
        (
            "UPDATE",
            format!("{ANALYZE} UPDATE s.tt SET body = 'changed' WHERE id = 1"),
            "EXPLAIN UPDATE s.tt SET body = 'changed' WHERE id = 1",
        ),
        (
            "DELETE",
            format!("{ANALYZE} DELETE FROM s.tt WHERE id = 1"),
            "EXPLAIN DELETE FROM s.tt WHERE id = 1",
        ),
        (
            "INSERT",
            format!(
                "{ANALYZE} INSERT INTO s.tt (id, body) VALUES (2, 'n') USING OPERATION_ID 'tg3721'"
            ),
            "EXPLAIN INSERT INTO s.tt (id, body) VALUES (2, 'n')",
        ),
    ] {
        let (core, _g) = seeded(&format!("sql3721-trg-{event}"));
        let mut s = ddl_session();
        for sql in [
            "CREATE SCHEMA s",
            "CREATE TABLE s.tt (id BIGINT PRIMARY KEY, body TEXT)",
            "INSERT INTO s.tt (id, body) VALUES (1, 'x') USING OPERATION_ID 'tgseed'",
            "CREATE FUNCTION trg() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END $$",
        ] {
            auto(&core, "alice", &mut s, sql);
        }
        auto(
            &core,
            "alice",
            &mut s,
            &format!(
                "CREATE TRIGGER tg BEFORE {event} ON s.tt FOR EACH ROW EXECUTE FUNCTION trg()"
            ),
        );
        let mut txn = core.new_session_transaction();
        tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
        tx_ok(&core, "alice", &mut s, &mut txn, "DROP TABLE x");
        tx_ok(&core, "alice", &mut s, &mut txn, "SAVEPOINT g");
        assert!(
            runm(&core, "alice", &mut s, &mut txn, plain).is_ok(),
            "{plain}"
        );
        let got = runm(&core, "alice", &mut s, &mut txn, &analyze);
        // オラクル: 同じ DROP を自動コミットで確定させた世界の、DDL なしの Tx の結果と一致する。
        let (oracle, _go) = seeded(&format!("sql3721-trg-oracle-{event}"));
        let mut os = ddl_session();
        for sql in [
            "CREATE SCHEMA s",
            "CREATE TABLE s.tt (id BIGINT PRIMARY KEY, body TEXT)",
            "INSERT INTO s.tt (id, body) VALUES (1, 'x') USING OPERATION_ID 'tgseed'",
            "CREATE FUNCTION trg() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END $$",
            &format!(
                "CREATE TRIGGER tg BEFORE {event} ON s.tt FOR EACH ROW EXECUTE FUNCTION trg()"
            ),
            "DROP TABLE x",
        ] {
            auto(&oracle, "alice", &mut os, sql);
        }
        let mut otxn = oracle.new_session_transaction();
        tx_ok(&oracle, "alice", &mut os, &mut otxn, "BEGIN");
        let want = runm(&oracle, "alice", &mut os, &mut otxn, &analyze);
        assert!(got.is_ok(), "{event}: {got:?}");
        assert_eq!(got, want, "{event}");
        assert_eq!(
            runm(
                &core,
                "alice",
                &mut s,
                &mut txn,
                "SELECT id, body FROM s.tt ORDER BY id"
            ),
            runm(
                &oracle,
                "alice",
                &mut os,
                &mut otxn,
                "SELECT id, body FROM s.tt ORDER BY id"
            ),
            "{event}"
        );
        tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK TO g");
        tx_ok(&core, "alice", &mut s, &mut txn, "COMMIT");
        tx_ok(&oracle, "alice", &mut os, &mut otxn, "ROLLBACK");
        assert_eq!(
            dump(&core, "alice", "SELECT id, body FROM s.tt ORDER BY id"),
            dump_expected_single_row(),
            "{event}"
        );
    }
}

fn dump_expected_single_row() -> Result<String, String> {
    let (core, _g) = new_core("sql3721-single-row");
    let mut s = ddl_session();
    for sql in [
        "CREATE SCHEMA s",
        "CREATE TABLE s.tt (id BIGINT PRIMARY KEY, body TEXT)",
        "INSERT INTO s.tt (id, body) VALUES (1, 'x') USING OPERATION_ID 'tgseed'",
    ] {
        auto(&core, "alice", &mut s, sql);
    }
    dump(&core, "alice", "SELECT id, body FROM s.tt ORDER BY id")
}

/// 3a: `EXPLAIN ANALYZE INSERT` は COMMIT で反映される（オラクルと同じ中身）。
#[test]
fn explain_analyze_insert_after_drop_commits_like_oracle() {
    let got = differential(&Spec {
        label: "sql3721-insert-commit",
        setup: &[],
        session: &[],
        drop_sql: &["DROP TABLE x"],
        stmts: strings(&[&format!(
            "{ANALYZE} INSERT INTO t (id, body, grp) VALUES (5, 'e', 5) USING OPERATION_ID 'ic1'"
        )]),
        guard: false,
        dumps: &["SELECT id, body, grp FROM t ORDER BY id"],
    });
    assert!(got[0].is_ok(), "{got:?}");
}

/// ロールを束縛したセッション（`allow_ddl` 付き。`bind_role_ids` は作成順のロール ID）。
fn role_session(role_id: u64) -> SessionState {
    let mut s = SessionState::default();
    s.bind_role_ids(role_id, role_id);
    s.allow_ddl();
    s
}

/// 束縛ロールの世界。ロール 1（`ra`）が表 `p`（2 行）を持ち、ロール 2（`rb`）が自分の表 `mine`・`mine2` を持つ。
/// `rb` に `grants` を与えたうえで、`rb` の Tx（`drop_in_tx` なら `DROP TABLE mine2` を Tx 内で、そうでなければ
/// 先に確定）で `stmts` を SAVEPOINT 付きで流した結果と、COMMIT 後の `p` の中身を返す。
fn priv_world(
    label: &str,
    drop_in_tx: bool,
    grants: &[&str],
    stmts: &[String],
) -> (Vec<Result<String, String>>, Result<String, String>) {
    let (core, _g) = new_core(label);
    let mut op = ddl_session();
    for sql in ["CREATE ROLE ra", "CREATE ROLE rb"] {
        auto(&core, "alice", &mut op, sql);
    }
    let mut ra = role_session(1);
    let mut rb = role_session(2);
    for sql in [
        "CREATE TABLE p (id BIGINT PRIMARY KEY, v TEXT, w TEXT)",
        "INSERT INTO p (id, v, w) VALUES (1, 'a', 'x'), (2, 'b', 'y') USING OPERATION_ID 'pseed'",
    ] {
        auto(&core, "alice", &mut ra, sql);
    }
    for g in grants {
        auto(&core, "alice", &mut ra, g);
    }
    for sql in [
        "CREATE TABLE mine (id BIGINT PRIMARY KEY)",
        "CREATE TABLE mine2 (id BIGINT PRIMARY KEY)",
    ] {
        auto(&core, "alice", &mut rb, sql);
    }
    if !drop_in_tx {
        auto(&core, "alice", &mut rb, "DROP TABLE mine2");
    }
    let drops: &[&str] = if drop_in_tx {
        &["DROP TABLE mine2"]
    } else {
        &[]
    };
    let results = play(&core, "alice", &mut rb, drops, stmts, true);
    let after = dump(&core, "alice", "SELECT id, v, w FROM p ORDER BY id");
    (results, after)
}

fn priv_forms() -> Vec<String> {
    let mut out = Vec::new();
    let bodies = [
        "SELECT id FROM p",
        "SELECT v FROM p",
        "SELECT * FROM p",
        "INSERT INTO p (id, v) VALUES (9, 'n')",
        "UPDATE p SET v = 'z' WHERE id = 1",
        "UPDATE p SET w = 'z' WHERE id = 1",
        "DELETE FROM p WHERE id = 1",
    ];
    for (i, b) in bodies.iter().enumerate() {
        let op = if b.starts_with("INSERT") {
            format!(" USING OPERATION_ID 'pf{i}'")
        } else {
            String::new()
        };
        out.push(format!("EXPLAIN {b}{op}"));
        out.push(format!("{ANALYZE} {b}{op}"));
    }
    out
}

/// 3b: 束縛ロール（DDL 権限つき＝所有者相当）の `EXPLAIN`・`EXPLAIN ANALYZE`（SELECT・INSERT・UPDATE・DELETE）は、
/// 他ロールの表・列に対し DROP を積んだ Tx でもオラクルと同じ結果になり、表の中身は変わらない。付与の度合い
/// （なし・SELECT のみ・列単位）ごとに一致を取る。ACL の拒否は DDL 権限を持たないロールにだけ起き、そのロールは DROP
/// 自体が `42501` で `dropped` に到達しない（次のテストで固定）。
#[test]
fn owner_equivalent_role_explain_after_drop_matches_oracle() {
    let stmts = priv_forms();
    let grant_sets: [&[&str]; 4] = [
        &[],
        &["GRANT SELECT ON p TO rb"],
        &["GRANT SELECT (id) ON p TO rb"],
        &["GRANT SELECT ON p TO rb", "GRANT UPDATE (v) ON p TO rb"],
    ];
    for (i, grants) in grant_sets.iter().enumerate() {
        let got = priv_world(&format!("sql3721-priv-{i}-c"), true, grants, &stmts);
        let want = priv_world(&format!("sql3721-priv-{i}-o"), false, grants, &stmts);
        for (j, st) in stmts.iter().enumerate() {
            assert_eq!(got.0[j], want.0[j], "grants {grants:?}: {st}");
        }
        assert_eq!(got.1, want.1, "grants {grants:?}: contents of p");
        // DDL 権限を持つセッションは所有者相当で ACL を飛ばす設計（`SessionState::owner_equivalent`）。DROP を積んだ
        // Tx でも同じで、全形がオラクルと同じく受理される（権限の判定が DROP の有無で緩みも締まりもしない）。
        for (j, st) in stmts.iter().enumerate() {
            assert!(got.0[j].is_ok(), "grants {grants:?}: {st}: {:?}", got.0[j]);
        }
    }
}

/// 索引の有無で出力・結果が変わる形（各文は SAVEPOINT で囲んで流す）。
fn index_probes() -> Vec<String> {
    strings(&[
        "EXPLAIN SELECT id FROM t WHERE grp = 1",
        "EXPLAIN SELECT id FROM t ORDER BY grp LIMIT 1",
        "EXPLAIN INSERT INTO t (id, body, grp) VALUES (7, 'g', 7) ON CONFLICT (grp) DO NOTHING",
        "EXPLAIN INSERT INTO t (id, body, grp) VALUES (7, 'g', 7) ON CONFLICT ON CONSTRAINT t_uni DO NOTHING",
        "EXPLAIN SELECT id FROM t WHERE j @> '{\"k\": 1}'",
        &format!("{ANALYZE} INSERT INTO t (id, body, grp) VALUES (8, 'h', 1) USING OPERATION_ID 'pr8'"),
        &format!("{ANALYZE} SELECT id FROM t WHERE grp = 1"),
    ])
}

/// 同じ Tx の中で `probes` を SAVEPOINT で囲んで流す（失敗しても Tx は続く）。
fn probe<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    probes: &[String],
) -> Vec<Result<String, String>> {
    let mut out = Vec::new();
    for st in probes {
        tx_ok(core, "alice", session, txn, "SAVEPOINT pr");
        out.push(runm(core, "alice", session, txn, st));
        tx_ok(core, "alice", session, txn, "ROLLBACK TO pr");
    }
    out
}

/// オラクル（DROP 確定済み、または DROP なし）の世界で `probes` の結果を得る。
fn oracle_probe(
    label: &str,
    drop_sql: Option<&str>,
    probes: &[String],
) -> Vec<Result<String, String>> {
    let (core, _g) = seeded(label);
    let mut s = ddl_session();
    auto(&core, "alice", &mut s, SEED_ROWS);
    if let Some(d) = drop_sql {
        auto(&core, "alice", &mut s, d);
    }
    let mut txn = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    let out = probe(&core, &mut s, &mut txn, probes);
    tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
    out
}

/// 3c: DROP の後の savepoint へ戻っても DROP は有効（受理のまま・DROP 確定後の世界と同じ）。DROP の前の savepoint へ
/// 戻ると DROP 前の計画・索引が見える（DDL を積んでいない世界と同じ）。
#[test]
fn rollback_to_savepoints_around_drop_index_match_oracles() {
    let probes = index_probes();
    let dropped = oracle_probe("sql3721-rt-dropped", Some("DROP INDEX t_uni"), &probes);
    let intact = oracle_probe("sql3721-rt-intact", None, &probes);
    assert_ne!(dropped, intact, "DROP INDEX must change at least one probe");
    let (core, _g) = seeded("sql3721-rt-core");
    let mut s = ddl_session();
    auto(&core, "alice", &mut s, SEED_ROWS);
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
    tx_ok(&core, "alice", &mut s, &mut txn, "DROP INDEX t_uni");
    tx_ok(&core, "alice", &mut s, &mut txn, "SAVEPOINT after_drop");
    assert_eq!(
        probe(&core, &mut s, &mut txn, &probes),
        dropped,
        "after DROP"
    );
    tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK TO after_drop");
    assert_eq!(txn.status(), TransactionStatus::InTransaction);
    assert_eq!(
        probe(&core, &mut s, &mut txn, &probes),
        dropped,
        "after ROLLBACK TO after_drop"
    );
    tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK TO before_drop");
    assert_eq!(
        probe(&core, &mut s, &mut txn, &probes),
        intact,
        "after ROLLBACK TO before_drop"
    );
    // もう一度 DROP して COMMIT すると、確定後の別 Tx は DROP 後の世界と一致する。
    tx_ok(&core, "alice", &mut s, &mut txn, "DROP INDEX t_uni");
    tx_ok(&core, "alice", &mut s, &mut txn, "COMMIT");
    let mut after = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut after, "BEGIN");
    assert_eq!(
        probe(&core, &mut s, &mut after, &probes),
        dropped,
        "after COMMIT"
    );
    tx_ok(&core, "alice", &mut s, &mut after, "ROLLBACK");
}

/// 3d: `search_path = public, s`（`s` は自テナントの SCHEMA）で、DROP した public の表・索引と同名の関係が `s` に
/// ある／ない形の `EXPLAIN` は、オラクルと出力・文言が一致する（`s` の同名の表へ解決し直されるだけで古い表を引かない）。
#[test]
fn search_path_with_same_named_relations_in_schema_matches_oracle() {
    let setups: [(&str, &[&str]); 4] = [
        ("none", &["CREATE SCHEMA s"]),
        (
            "same-table",
            &[
                "CREATE SCHEMA s",
                "CREATE TABLE s.t (id BIGINT PRIMARY KEY, other TEXT)",
            ],
        ),
        (
            "same-table-and-index",
            &[
                "CREATE SCHEMA s",
                "CREATE TABLE s.t (id BIGINT PRIMARY KEY, grp INTEGER)",
                "CREATE UNIQUE INDEX t_uni ON s.t (grp)",
            ],
        ),
        (
            "same-index-only",
            &[
                "CREATE SCHEMA s",
                "CREATE TABLE s.t2 (id BIGINT PRIMARY KEY, grp INTEGER)",
                "CREATE UNIQUE INDEX t_uni ON s.t2 (grp)",
            ],
        ),
    ];
    let stmts = strings(&[
        "EXPLAIN SELECT id FROM t",
        "EXPLAIN SELECT id, body FROM t",
        "EXPLAIN SELECT id FROM t WHERE grp = 1",
        "EXPLAIN INSERT INTO t (id, grp) VALUES (7, 7)",
        "EXPLAIN UPDATE t SET grp = 3 WHERE id = 1",
        "EXPLAIN DELETE FROM t_uni WHERE id = 1",
        "EXPLAIN INSERT INTO t (id, grp) VALUES (7, 7) ON CONFLICT ON CONSTRAINT t_uni DO NOTHING",
        "EXPLAIN SELECT id FROM s.t",
        "EXPLAIN SELECT id FROM public.t",
        &format!("{ANALYZE} SELECT id FROM t"),
    ]);
    for (name, setup) in setups {
        for drop_sql in [&["DROP TABLE t"][..], &["DROP INDEX t_uni"][..]] {
            let got = differential(&Spec {
                label: &format!("sql3721-sp-{name}"),
                setup,
                session: &["SET search_path TO public, s"],
                drop_sql,
                stmts: stmts.clone(),
                guard: true,
                dumps: &["SELECT id FROM t ORDER BY id"],
            });
            // 消えた public.t を明示した形は、オラクルと同じ拒否になる（`42P01` ほか。比較は differential 済み）。
            if drop_sql[0] == "DROP TABLE t" && name == "same-table" {
                // 消えた public.t の代わりに `s.t` へ解決され、読み取りは受理される（オラクルと一致済み）。
                assert!(got[0].is_ok(), "{name}: {:?}", got[0]);
            }
            if drop_sql[0] == "DROP TABLE t" {
                assert!(
                    got[8].is_err(),
                    "{name}: public.t must not resolve: {:?}",
                    got[8]
                );
            }
        }
    }
}

/// 3d: 他テナントの SCHEMA に同名の表・索引がある core と無い core で、alice の出力・文言が同一（3 テナント）。
/// alice 自身に `s` が無い形（`search_path` の `s` は読み飛ばされる）と、ある形の両方。
#[test]
fn search_path_never_resolves_into_another_tenants_schema() {
    let run_world = |label: &str, others: bool, alice_schema: bool, drop_sql: &str| {
        let (core, _g) = seeded(label);
        let mut s = ddl_session();
        auto(&core, "alice", &mut s, SEED_ROWS);
        if alice_schema {
            auto(&core, "alice", &mut s, "CREATE SCHEMA s");
            auto(
                &core,
                "alice",
                &mut s,
                "CREATE TABLE s.t (id BIGINT PRIMARY KEY, other TEXT)",
            );
        }
        if others {
            for tenant in ["bob", "carol"] {
                let mut os = ddl_session();
                assert!(os.bind_resolution_tenant(tenant));
                for sql in [
                    "CREATE SCHEMA s",
                    "CREATE TABLE s.t (id BIGINT PRIMARY KEY, body TEXT, grp INTEGER)",
                    "CREATE UNIQUE INDEX t_uni ON s.t (grp)",
                ] {
                    auto(&core, tenant, &mut os, sql);
                }
            }
        }
        let mut sess = bound_session();
        auto(&core, "alice", &mut sess, "SET search_path TO public, s");
        let stmts = strings(&[
            "EXPLAIN SELECT id FROM t",
            "EXPLAIN SELECT id, body FROM t",
            "EXPLAIN SELECT id, grp FROM t WHERE grp = 1",
            "EXPLAIN DELETE FROM t_uni WHERE id = 1",
            "EXPLAIN INSERT INTO t (id, grp) VALUES (7, 7) ON CONFLICT ON CONSTRAINT t_uni DO NOTHING",
            "EXPLAIN SELECT id FROM s.t",
        ]);
        play(&core, "alice", &mut sess, &[drop_sql], &stmts, true)
    };
    for alice_schema in [false, true] {
        for (k, drop_sql) in ["DROP TABLE t", "DROP INDEX t_uni"].into_iter().enumerate() {
            let with = run_world(
                &format!("sql3721-sp3-w-{alice_schema}-{k}"),
                true,
                alice_schema,
                drop_sql,
            );
            let without = run_world(
                &format!("sql3721-sp3-n-{alice_schema}-{k}"),
                false,
                alice_schema,
                drop_sql,
            );
            assert_eq!(with, without, "alice_schema={alice_schema}: {drop_sql}");
        }
    }
}

/// 3e: `DROP INDEX i` の後に同じ名前の表を作った Tx は `removed` 相当へ倒れ、その名前を対象にした DML・`EXPLAIN` 系
/// はもちろん、無関係な表への DML も `0A000`（fail-closed。オラクルは全て受理）。何も実行・反映されず、COMMIT 後の
/// 表の中身は変わらない。受け皿は #3693（`removed` の Tx）。
// tracked: #3693
#[test]
fn dml_on_a_table_reusing_a_dropped_index_name_is_rejected_without_effect() {
    let stmts = strings(&[
        "INSERT INTO t_uni (id, v) VALUES (1, 'a') USING OPERATION_ID 'ru1'",
        "EXPLAIN INSERT INTO t_uni (id, v) VALUES (2, 'b')",
        &format!("{ANALYZE} INSERT INTO t_uni (id, v) VALUES (3, 'c') USING OPERATION_ID 'ru3'"),
        "EXPLAIN UPDATE t_uni SET v = 'z' WHERE id = 1",
        &format!("{ANALYZE} DELETE FROM t_uni WHERE id = 3"),
        "INSERT INTO t (id, body, grp) VALUES (9, 'n', 9) USING OPERATION_ID 'ru9'",
        // `removed` の Tx は無関係な読み取りの `EXPLAIN` も拒否する（`removed_tx_still_rejects_explain` と同じ）。
        "EXPLAIN SELECT id FROM t",
    ]);
    let spec = Spec {
        label: "sql3721-reuse-table",
        setup: &[],
        session: &[],
        drop_sql: &[
            "DROP INDEX t_uni",
            "CREATE TABLE t_uni (id BIGINT PRIMARY KEY, v TEXT)",
        ],
        stmts,
        guard: true,
        dumps: &["SELECT id, body, grp FROM t ORDER BY id"],
    };
    let (got, want, got_dumps, _) = differential_raw(&spec);
    for (i, st) in spec.stmts.iter().enumerate() {
        assert!(
            got[i].as_ref().is_err_and(|e| e.starts_with("0A000")),
            "{st}: {:?}",
            got[i]
        );
        assert!(want[i].is_ok(), "oracle: {st}: {:?}", want[i]);
    }
    // 何も反映されない: COMMIT 後の `t` は初期の 2 行のまま。
    let (core, _g) = seeded("sql3721-reuse-table-base");
    auto(&core, "alice", &mut ddl_session(), SEED_ROWS);
    assert_eq!(
        got_dumps,
        vec![dump(
            &core,
            "alice",
            "SELECT id, body, grp FROM t ORDER BY id"
        )]
    );
}

/// 3e: 消えた索引名を、同じ名前で作り直した別の索引（表ではない）へ向けた DML は、オラクルと同じ拒否になる。
#[test]
fn dml_on_a_recreated_index_name_matches_oracle() {
    let got = differential(&Spec {
        label: "sql3721-reuse-index",
        setup: &[],
        session: &[],
        drop_sql: &["DROP INDEX t_uni", "CREATE INDEX t_uni ON t (body)"],
        stmts: strings(&[
            "DELETE FROM t_uni WHERE id = 1",
            "EXPLAIN DELETE FROM t_uni WHERE id = 1",
            &format!("{ANALYZE} DELETE FROM t_uni WHERE id = 1"),
            "INSERT INTO t_uni (id) VALUES (1) USING OPERATION_ID 'ri1'",
            "EXPLAIN INSERT INTO t_uni (id) VALUES (1)",
            "EXPLAIN INSERT INTO t (id, body, grp) VALUES (7, 'g', 7) ON CONFLICT ON CONSTRAINT t_uni DO NOTHING",
        ]),
        guard: true,
        dumps: &["SELECT id, body, grp FROM t ORDER BY id"],
    });
    assert!(got.iter().all(|r| r.is_err()), "{got:?}");
}

/// 3f: 集計・スカラー索引・GIN・HNSW 宣言の形。結果行（`SELECT`・`EXPLAIN ANALYZE` の行）はオラクルと一致する。
/// 計画の表示が違うのは集計だけ（全走査表示。#3550 の V4 から既存で、世代キーのキャッシュへ write txn の内容を載せ
/// ないため）で、DROP を積んだ Tx は「DDL を積んだ（DROP なし）Tx」と表示まで一致し、`access_path` の 1 行以外は
/// オラクルと同じ。
#[test]
fn aggregate_and_index_shapes_match_oracle_results() {
    let setup = [
        "CREATE TABLE vt (id BIGINT PRIMARY KEY, embedding VECTOR(2) NOT NULL)",
        "CREATE INDEX vt_h ON vt USING hnsw (embedding)",
        "INSERT INTO vt (id, embedding) VALUES (1, '[1,0]'), (2, '[0,1]') USING OPERATION_ID 'vt3721'",
    ];
    let results = strings(&[
        "SELECT count(*) FROM t",
        "SELECT grp, count(*) FROM t GROUP BY grp ORDER BY grp",
        "SELECT sum(grp), min(grp), max(grp) FROM t",
        "SELECT id FROM t WHERE grp = 2",
        "SELECT id FROM t ORDER BY grp LIMIT 1",
        "SELECT id FROM vt ORDER BY embedding <=> '[1,0]' LIMIT 1",
        "SELECT count(*) FROM vt",
    ]);
    let plans: Vec<String> = results.iter().map(|r| format!("EXPLAIN {r}")).collect();
    let analyzes: Vec<String> = results.iter().map(|r| format!("{ANALYZE} {r}")).collect();
    let all: Vec<String> = results
        .iter()
        .chain(&plans)
        .chain(&analyzes)
        .cloned()
        .collect();
    let norm = |r: &Result<String, String>| {
        r.as_ref()
            .map(|x| x.replace("visible_bitmap_cache", "full_scan"))
            .map_err(|e| e.clone())
    };
    let drops: [&'static [&'static str]; 3] = [
        &["DROP TABLE x"],
        &["DROP INDEX t_uni"],
        &["DROP INDEX t_body"],
    ];
    for drop_sql in drops {
        let mk = |drop_sql: &'static [&'static str]| Spec {
            label: "sql3721-shapes",
            setup: &setup,
            session: &[],
            drop_sql,
            stmts: all.clone(),
            guard: true,
            dumps: &[],
        };
        let (got, want, _, _) = differential_raw(&mk(drop_sql));
        let (ddl_only, _, _, _) =
            differential_raw(&mk(&["CREATE TABLE w (id BIGINT PRIMARY KEY)"]));
        let mut differing = 0;
        for (i, st) in all.iter().enumerate() {
            assert!(got[i].is_ok(), "{drop_sql:?}: {st}: {:?}", got[i]);
            // 表示以外は一致する（`access_path` の表示だけ正規化する）。
            assert_eq!(norm(&got[i]), norm(&want[i]), "{drop_sql:?}: {st}");
            if got[i] != want[i] {
                differing += 1;
                assert!(
                    st.contains("count(") || st.contains("sum("),
                    "only aggregates differ: {st}"
                );
                // 差のある形は「DDL を積んだ Tx（DROP なし）」と表示まで同じ。
                assert_eq!(got[i], ddl_only[i], "{drop_sql:?}: {st}");
            }
        }
        assert!(
            differing > 0,
            "{drop_sql:?}: expected aggregate display differences"
        );
        // 結果行（`SELECT`）自体はどれも完全一致する（差は計画の表示だけ）。
        for i in 0..results.len() {
            assert_eq!(got[i], want[i], "{}", results[i]);
        }
    }
}

/// 3h: alice の Tx が DROP を保持している間も、別接続（同じテナント・別テナント）の `EXPLAIN` は確定済みのカタログを
/// 見て従来どおり（Tx 開始前と同じ）。COMMIT 後は DROP が見え、ROLLBACK 後は元のまま。
#[test]
fn other_connections_keep_seeing_committed_catalog_while_drop_is_pending() {
    let probes = [
        "EXPLAIN SELECT id FROM x",
        "EXPLAIN SELECT id FROM t WHERE grp = 1",
        "EXPLAIN INSERT INTO t (id, body, grp) VALUES (7, 'g', 7) ON CONFLICT (grp) DO NOTHING",
        "EXPLAIN (ANALYZE, TIMING OFF, SUMMARY OFF) SELECT id FROM t",
    ];
    let observe = |core: &EngineCore, tenant: &str| -> Vec<Result<String, String>> {
        probes.iter().map(|p| dump(core, tenant, p)).collect()
    };
    for finish in ["ROLLBACK", "COMMIT"] {
        let (core, _g) = seeded(&format!("sql3721-other-{finish}"));
        let mut s = ddl_session();
        auto(&core, "alice", &mut s, SEED_ROWS);
        let before = observe(&core, "alice");
        let bob_before = observe(&core, "bob");
        assert!(
            before[0].is_ok() && before[1].is_ok() && before[3].is_ok(),
            "{before:?}"
        );
        let mut txn = core.new_session_transaction();
        tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
        tx_ok(&core, "alice", &mut s, &mut txn, "DROP TABLE x");
        tx_ok(&core, "alice", &mut s, &mut txn, "DROP INDEX t_uni");
        assert_eq!(
            observe(&core, "alice"),
            before,
            "same tenant, other connection"
        );
        // 他テナントの接続も Tx 中は確定済みのカタログを見る（alice の未確定の DROP を見ない）。
        assert_eq!(bob_before.len(), before.len());
        assert_eq!(
            observe(&core, "bob"),
            bob_before,
            "other tenant, pending DROP"
        );
        tx_ok(&core, "alice", &mut s, &mut txn, finish);
        let after = observe(&core, "alice");
        if finish == "ROLLBACK" {
            assert_eq!(after, before);
            assert_eq!(observe(&core, "bob"), bob_before);
        } else {
            assert_eq!(
                after[0].as_ref().err().map(|e| &e[..5]),
                Some("42P01"),
                "{after:?}"
            );
            assert_eq!(
                after[2].as_ref().err().map(|e| &e[..5]),
                Some("42P10"),
                "{after:?}"
            );
            // 確定した DROP はカタログを共有する別テナントにも見える（ANALYZE の実行行数は行の持ち主ごとに違うので除く）。
            assert_eq!(
                observe(&core, "bob")[..3],
                after[..3],
                "COMMIT is visible to every connection"
            );
        }
    }
}

/// 3b: DDL 権限を持たない束縛ロール（ACL が効く側）は DROP 自体が `42501` で、`dropped` の状態に到達しない。
/// 失敗した Tx では後続の `EXPLAIN` は `25P02` で、権限の無い表の計画は現れない。
#[test]
fn acl_enforced_role_cannot_reach_the_dropped_state() {
    let (core, _g) = new_core("sql3721-acl-drop");
    let mut op = ddl_session();
    for sql in ["CREATE ROLE ra", "CREATE ROLE rb"] {
        auto(&core, "alice", &mut op, sql);
    }
    let mut ra = role_session(1);
    for sql in [
        "CREATE TABLE p (id BIGINT PRIMARY KEY, v TEXT)",
        "CREATE INDEX pi ON p (v)",
        "GRANT SELECT ON p TO rb",
    ] {
        auto(&core, "alice", &mut ra, sql);
    }
    let mut rb = SessionState::default();
    rb.bind_role_ids(2, 2);
    // 所有者（DDL 権限なし）も同じで、自分の表・索引の DROP にも DDL 権限が要る。
    let mut owner = SessionState::default();
    owner.bind_role_ids(1, 1);
    for (who, drop_sql) in [
        ("rb", "DROP INDEX pi"),
        ("rb", "DROP TABLE p"),
        ("owner", "DROP INDEX pi"),
        ("owner", "DROP TABLE p"),
    ] {
        let sess = if who == "rb" { &mut rb } else { &mut owner };
        let mut txn = core.new_session_transaction();
        tx_ok(&core, "alice", sess, &mut txn, "BEGIN");
        let r = runm(&core, "alice", sess, &mut txn, drop_sql);
        assert!(
            r.as_ref().is_err_and(|e| e.starts_with("42501")),
            "{who}: {drop_sql}: {r:?}"
        );
        assert_eq!(txn.status(), TransactionStatus::Failed);
        let e = runm(&core, "alice", sess, &mut txn, "EXPLAIN SELECT id FROM p");
        assert!(e.as_ref().is_err_and(|e| e.starts_with("25P02")), "{e:?}");
        tx_ok(&core, "alice", sess, &mut txn, "ROLLBACK");
    }
}

/// HNSW（`--hnsw-scope declared`）の opt-in core に `docs`（1,100 行）と索引宣言 3 つを用意する。
fn docs_core(label: &str) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(label);
    let guard = CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    storage
        .create_table(&TableSchema::new(
            "docs",
            vec![
                ColumnDef::new("embedding", ColumnType::Vector(4), false),
                ColumnDef::new("kind", ColumnType::Text, false),
                ColumnDef::new("topic", ColumnType::Text, false),
            ],
        ))
        .expect("create table");
    let policy = ctx("alice");
    for i in 0..1_100u64 {
        let op_id = OperationId::parse(&format!("seed-docs-{i}")).expect("operation id");
        engine::tenant::insert_typed_row(
            &storage,
            "docs",
            &policy,
            i,
            Visibility::Public,
            &[
                // 近さの同順位が出ない配置（結果行の比較を決定的にする）。
                Value::Vector(vec![
                    1.0 + i as f32 * 0.001,
                    (i % 17) as f32 * 0.37 + 0.1,
                    ((i * 7) % 13) as f32 * 0.21 + 0.05,
                    0.5,
                ]),
                Value::Text(if i % 2 == 0 { "a" } else { "b" }.to_string()),
                Value::Text(if i % 3 == 0 { "x" } else { "y" }.to_string()),
            ],
            &op_id,
        )
        .expect("insert row");
    }
    let kind =
        search_engine::hnsw_kind(engine::hnsw::HnswParams::default()).expect("valid hnsw params");
    let core =
        EngineCore::from_storage_with_engine(storage, kind).with_hnsw_scope(HnswScope::Declared);
    let mut s = ddl_session();
    for sql in [
        "CREATE INDEX idx_kind ON docs (kind)",
        "CREATE INDEX idx_topic ON docs (topic)",
        "CREATE INDEX idx_vec ON docs USING hnsw (embedding)",
    ] {
        auto(&core, "alice", &mut s, sql);
    }
    (core, guard)
}

/// `docs_core` の世界で `drop_sql` を Tx 内（`in_tx`）または先に確定させて、`stmts` を流す。
fn docs_run(
    label: &str,
    drop_sql: &[&str],
    in_tx: bool,
    stmts: &[String],
) -> Vec<Result<String, String>> {
    let (core, _g) = docs_core(label);
    let mut s = ddl_session();
    if !in_tx {
        for d in drop_sql {
            auto(&core, "alice", &mut s, d);
        }
    }
    let drops: &[&str] = if in_tx { drop_sql } else { &[] };
    play(&core, "alice", &mut s, drops, stmts, true)
}

/// 出力のセル文字列を行ごとに取り出す（`Debug` 表現から `Text("...")` を拾う）。
fn text_cells(r: &Result<String, String>) -> Result<Vec<String>, String> {
    r.as_ref()
        .map(|v| {
            v.split("Text(\"")
                .skip(1)
                .filter_map(|t| t.split('"').next().map(str::to_string))
                .collect()
        })
        .map_err(|e| e.clone())
}

/// 3f: スカラー索引（等価・積集合）と HNSW 宣言を持つ表（`--hnsw-scope declared`）。結果行（上位 5 件）は、HNSW 宣言も
/// 消した確定済みの世界（厳密な全走査）と一致する。HNSW 宣言が残る確定済みの世界の近似結果とは異なる（`Writer` の実行器は
/// 常に厳密。DDL 済みの Tx の既存の挙動で、近似より良い側）。`EXPLAIN ANALYZE` の実行行数はオラクルと一致する。計画の表示は、`Writer` の実行器が全走査のため `ann_plan:`・
/// `scalar_plan:` の 2 行が `plain_scan_engine`／`plain_scan` になり、`ANALYZE` の `hnsw_index_cache:`・`hnsw_exact_scan:` の
/// 2 行が出ないだけで、DROP を積まない DDL 済みの Tx（#3550）と表示まで一致する（既存の V4 由来）。その行以外はオラクルと完全一致する。
#[test]
fn scalar_and_hnsw_shapes_match_oracle_results_and_ddl_tx_display() {
    let queries = [
        "SELECT id FROM docs ORDER BY embedding <=> '[1,0.5,0.2,0.5]' LIMIT 5",
        "SELECT id FROM docs WHERE kind = 'a' ORDER BY embedding <=> '[1,0.5,0.2,0.5]' LIMIT 5",
        "SELECT id FROM docs WHERE kind = 'a' AND topic = 'x' ORDER BY embedding <=> '[1,0.5,0.2,0.5]' LIMIT 5",
    ];
    let mut stmts: Vec<String> = queries.iter().map(|q| q.to_string()).collect();
    stmts.extend(queries.iter().map(|q| format!("EXPLAIN {q}")));
    stmts.extend(queries.iter().map(|q| format!("{ANALYZE} {q}")));
    let ddl_only = docs_run(
        "sql3721-docs-ddl",
        &["CREATE TABLE w (id BIGINT PRIMARY KEY)"],
        true,
        &stmts,
    );
    let plan_only = |l: &String| {
        // 索引・HNSW の使用を表示する行（`Writer` の実行器は全走査のため出さない・変わる）。
        [
            "ann_plan:",
            "scalar_plan:",
            "hnsw_index_cache:",
            "hnsw_exact_scan:",
        ]
        .iter()
        .any(|p| l.starts_with(p))
    };
    let mut oracle_differs = 0;
    for (k, drop_sql) in [
        &["DROP INDEX idx_kind"][..],
        &["DROP INDEX idx_vec"][..],
        &["DROP INDEX idx_topic"][..],
    ]
    .into_iter()
    .enumerate()
    {
        let got = docs_run(&format!("sql3721-docs-c{k}"), drop_sql, true, &stmts);
        let want = docs_run(&format!("sql3721-docs-o{k}"), drop_sql, false, &stmts);
        // 結果行の基準は、HNSW 宣言も消した（厳密な全走査になる）世界。`Writer` の実行器は近似でなく厳密に探すため、
        // HNSW 宣言が残る確定済みの世界の近似結果とは一致しない（V4・#3550 から既存。下の注記参照）。
        let mut exact_drops = drop_sql.to_vec();
        if !exact_drops.contains(&"DROP INDEX idx_vec") {
            exact_drops.push("DROP INDEX idx_vec");
        }
        let exact = docs_run(&format!("sql3721-docs-e{k}"), &exact_drops, false, &stmts);
        for (i, st) in stmts.iter().enumerate() {
            assert!(got[i].is_ok(), "{drop_sql:?}: {st}: {:?}", got[i]);
            if i < queries.len() {
                assert_eq!(got[i], exact[i], "{drop_sql:?}: result rows: {st}");
                continue;
            }
            let (g, w) = (text_cells(&got[i]).unwrap(), text_cells(&want[i]).unwrap());
            let rest = |v: &[String]| {
                v.iter()
                    .filter(|l| !plan_only(l))
                    .cloned()
                    .collect::<Vec<_>>()
            };
            assert_eq!(
                rest(&g),
                rest(&w),
                "{drop_sql:?}: lines other than the plan rows: {st}"
            );
            assert_eq!(
                got[i], ddl_only[i],
                "{drop_sql:?}: same display as a DDL-only Tx: {st}"
            );
            assert!(
                g.iter().any(|l| l == "ann_plan: plain_scan_engine"),
                "{g:?}"
            );
            assert!(g.iter().any(|l| l == "scalar_plan: plain_scan"), "{g:?}");
            oracle_differs += usize::from(g != w);
        }
    }
    assert!(
        oracle_differs > 0,
        "the oracle must show index plans for at least one shape"
    );
}

const VIEW_SETUP: [&str; 13] = [
    "CREATE VIEW va AS SELECT id, body FROM t",
    "CREATE VIEW vn AS SELECT id, count(*) AS c FROM t GROUP BY id",
    "CREATE VIEW vb AS SELECT id FROM va",
    "CREATE SCHEMA s",
    "CREATE TABLE s.bt (id BIGINT PRIMARY KEY, body TEXT)",
    "INSERT INTO s.bt (id, body) VALUES (1, 'x') USING OPERATION_ID 'sbt1'",
    "CREATE VIEW s.vauto AS SELECT id, body FROM s.bt",
    "CREATE VIEW s.vagg AS SELECT id, count(*) AS c FROM s.bt GROUP BY id",
    "CREATE FUNCTION f_io() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NULL; END $$",
    "CREATE TRIGGER g_i INSTEAD OF INSERT ON s.vagg FOR EACH ROW EXECUTE FUNCTION f_io()",
    "CREATE TRIGGER g_u INSTEAD OF UPDATE ON s.vagg FOR EACH ROW EXECUTE FUNCTION f_io()",
    "CREATE TRIGGER g_d INSTEAD OF DELETE ON s.vagg FOR EACH ROW EXECUTE FUNCTION f_io()",
    "CREATE TABLE s.dummy (id BIGINT PRIMARY KEY)",
];

/// `DROP VIEW` の後の、ビューを対象にした `EXPLAIN` 系・実行の全形（SELECT・INSERT・UPDATE・DELETE）。
fn dropped_view_forms(v: &str, cols: &str, vals: &str, set: &str) -> Vec<String> {
    let mut out = Vec::new();
    for body in [
        format!("SELECT id FROM {v}"),
        format!("INSERT INTO {v} ({cols}) VALUES ({vals}) USING OPERATION_ID 'dv-{v}'"),
        format!("UPDATE {v} SET {set} WHERE id = 1"),
        format!("DELETE FROM {v} WHERE id = 1"),
    ] {
        out.push(format!("EXPLAIN {body}"));
        out.push(format!("{ANALYZE} {body}"));
        out.push(body);
    }
    out
}

/// #3720 × #3721: `DROP VIEW` の後の、消えたビューへの `EXPLAIN`・`EXPLAIN ANALYZE`（SELECT・INSERT・UPDATE・DELETE）と
/// 実行は、修飾名（`public.`）も含め `42P01` で、DROP を確定させた世界と文言まで一致する。
#[test]
fn explain_of_a_dropped_view_is_42p01_like_oracle() {
    for (label, drop_sql, names) in [("pub", "DROP VIEW vn", &["vn", "public.vn"][..])] {
        let mut stmts = Vec::new();
        for n in names {
            stmts.extend(dropped_view_forms(n, "id, c", "11, 1", "c = 3"));
        }
        let got = differential(&Spec {
            label: &format!("sql3721-dv-{label}"),
            setup: &VIEW_SETUP,
            session: &[],
            drop_sql: &[drop_sql],
            stmts: stmts.clone(),
            guard: true,
            dumps: &["SELECT id, body, grp FROM t ORDER BY id"],
        });
        for (i, st) in stmts.iter().enumerate() {
            assert!(
                got[i].as_ref().is_err_and(|e| e.starts_with("42P01")),
                "{label}: {st}: {:?}",
                got[i]
            );
        }
    }
}

/// `search_path = public, s` で、消えた public のビューと同名の表が `s` にあると、その表の計画・結果になる（オラクルと一致）。
/// 同名の表が `s` に無ければ `42P01`。
#[test]
fn dropped_view_name_falls_through_to_a_later_search_path_table_like_oracle() {
    let stmts = strings(&[
        "EXPLAIN SELECT id FROM vp",
        "EXPLAIN SELECT id, other FROM vp",
        "EXPLAIN SELECT body FROM vp",
        &format!("{ANALYZE} SELECT id FROM vp"),
        "SELECT id, other FROM vp ORDER BY id",
        &format!("{ANALYZE} INSERT INTO vp (id, other) VALUES (5, 'o') USING OPERATION_ID 'fp5'"),
        &format!("{ANALYZE} UPDATE vp SET other = 'q' WHERE id = 1"),
        &format!("{ANALYZE} DELETE FROM vp WHERE id = 1"),
        "EXPLAIN SELECT id FROM public.vp",
    ]);
    for (name, extra, shadow) in [
        (
            "with",
            &["CREATE TABLE s.vp (id BIGINT PRIMARY KEY, other TEXT)"][..],
            true,
        ),
        ("without", &[][..], false),
    ] {
        let mut setup = vec![
            "CREATE SCHEMA s",
            "CREATE VIEW vp AS SELECT id, body FROM t",
        ];
        setup.extend_from_slice(extra);
        let got = differential(&Spec {
            label: &format!("sql3721-fall-{name}"),
            setup: &setup,
            session: &["SET search_path TO public, s"],
            drop_sql: &["DROP VIEW vp"],
            stmts: stmts.clone(),
            guard: true,
            dumps: &["SELECT id FROM t ORDER BY id"],
        });
        assert_eq!(got[0].is_ok(), shadow, "{name}: {:?}", got[0]);
        assert!(
            !got[8].is_ok(),
            "{name}: public.vp must stay gone: {:?}",
            got[8]
        );
        assert!(got[8].as_ref().is_err_and(|e| e.starts_with("42P01")));
        if !shadow {
            assert!(
                got[0].as_ref().is_err_and(|e| e.starts_with("42P01")),
                "{:?}",
                got[0]
            );
        }
    }
}

/// 基表の `EXPLAIN`・`EXPLAIN ANALYZE`・実行は、`DROP VIEW` の後もオラクルと一致する（集計を含まない形）。
#[test]
fn base_table_explain_after_drop_view_matches_oracle() {
    let mut stmts: Vec<String> = FORMS.iter().map(|f| f.to_string()).collect();
    stmts.extend([
        format!("{ANALYZE} UPDATE t SET body = 'u' WHERE id = 1"),
        format!("{ANALYZE} DELETE FROM t WHERE id = 2"),
        format!(
            "{ANALYZE} INSERT INTO t (id, body, grp) VALUES (3, 'c', 3) USING OPERATION_ID 'bt3'"
        ),
        format!("{ANALYZE} SELECT id FROM t WHERE id = 1"),
        "SELECT id, body, grp FROM t ORDER BY id".to_string(),
    ]);
    let got = differential(&Spec {
        label: "sql3721-dv-base",
        setup: &VIEW_SETUP,
        session: &[],
        drop_sql: &["DROP VIEW vn"],
        stmts: stmts.clone(),
        guard: false,
        dumps: &["SELECT id, body, grp FROM t ORDER BY id"],
    });
    assert!(got.iter().all(|r| r.is_ok()), "{got:?}");
}

/// `CASCADE` の連鎖（`va` の依存先 `vb` も消える）は `dropped` のまま、両方 `42P01`・基表は受理。matview を道連れにした
/// CASCADE は `removed` のまま、基表の `EXPLAIN` も `0A000`（受け皿は #3693）。
// tracked: #3693
#[test]
fn drop_view_cascade_chain_and_matview_cascade() {
    let stmts = strings(&[
        "EXPLAIN SELECT id FROM va",
        "EXPLAIN SELECT id FROM vb",
        &format!("{ANALYZE} SELECT id FROM vb"),
        "EXPLAIN SELECT id FROM t",
        &format!("{ANALYZE} SELECT id FROM t"),
    ]);
    let got = differential(&Spec {
        label: "sql3721-dv-cascade",
        setup: &VIEW_SETUP,
        session: &[],
        drop_sql: &["DROP VIEW va CASCADE"],
        stmts: stmts.clone(),
        guard: true,
        dumps: &[],
    });
    assert!(
        got[0].as_ref().is_err_and(|e| e.starts_with("42P01")),
        "{:?}",
        got[0]
    );
    assert!(
        got[1].as_ref().is_err_and(|e| e.starts_with("42P01")),
        "{:?}",
        got[1]
    );
    assert!(
        got[2].as_ref().is_err_and(|e| e.starts_with("42P01")),
        "{:?}",
        got[2]
    );
    assert!(got[3].is_ok() && got[4].is_ok(), "{got:?}");
    // matview を道連れにする形。
    let mut setup = VIEW_SETUP.to_vec();
    setup.push("CREATE MATERIALIZED VIEW mv AS SELECT id FROM va");
    let (got, want, _, _) = differential_raw(&Spec {
        label: "sql3721-dv-matview",
        setup: &setup,
        session: &[],
        drop_sql: &["DROP VIEW va CASCADE"],
        stmts: stmts.clone(),
        guard: true,
        dumps: &[],
    });
    for i in 0..stmts.len() {
        assert!(
            got[i].as_ref().is_err_and(|e| e.starts_with("0A000")),
            "{}: {:?}",
            stmts[i],
            got[i]
        );
    }
    assert!(want[3].is_ok() && want[0].is_err(), "oracle: {want:?}");
}

/// 生存ビュー（自動更新可・不可・INSTEAD OF トリガ付きの SCHEMA 配下のビュー）は、`DROP VIEW`・`DROP TABLE`・
/// `DROP INDEX` の後、書き込み（`EXPLAIN ANALYZE` を含む）は実行前に閉じる。読み取りはオラクルと一致するときだけ受理し、
/// オラクルが受理する形で受理しないものは `0A000` で、トリガ付きのビューへの INSERT・UPDATE・DELETE もトリガを素通りして
/// 実行されない（書き込みの反映は最後の dump で検査する）。
// tracked: #3691, #3533
#[test]
fn surviving_views_stay_closed_after_drop_and_never_bypass_triggers() {
    let mut stmts = Vec::new();
    for (v, cols, vals, set) in [
        ("va", "id, body", "11, 'n'", "body = 'z'"),
        ("vn", "id, c", "11, 1", "c = 3"),
        ("s.vauto", "id, body", "11, 'n'", "body = 'z'"),
        ("s.vagg", "id, c", "11, 1", "c = 3"),
    ] {
        stmts.extend(dropped_view_forms(v, cols, vals, set));
    }
    for drop_sql in ["DROP VIEW vb", "DROP TABLE x", "DROP INDEX t_uni"] {
        let (got, want, got_dumps, _) = differential_raw(&Spec {
            label: "sql3721-surv",
            setup: &VIEW_SETUP,
            session: &[],
            drop_sql: &[drop_sql],
            stmts: stmts.clone(),
            guard: true,
            dumps: &[
                "SELECT id, body FROM s.bt ORDER BY id",
                "SELECT id, body, grp FROM t ORDER BY id",
            ],
        });
        for (i, st) in stmts.iter().enumerate() {
            // 受理した文はオラクルと同じ結果でなければならない（書き込みの反映は下の dump が検査する）。
            let Err(g) = got[i].as_ref() else {
                assert_eq!(got[i], want[i], "{drop_sql}: {st}");
                continue;
            };
            if got[i] != want[i] {
                assert!(g.starts_with("0A000"), "{drop_sql}: {st}: {g}");
            }
            // オラクルが受理する形は、必ず `0A000` で閉じる。
            if want[i].is_ok() {
                assert!(g.starts_with("0A000"), "{drop_sql}: {st}: {g}");
            }
        }
        // 何も反映されない（COMMIT 後も初期のまま）。
        let (core, _g) = seeded("sql3721-surv-base");
        let mut sess = ddl_session();
        auto(&core, "alice", &mut sess, SEED_ROWS);
        for s in VIEW_SETUP {
            auto(&core, "alice", &mut sess, s);
        }
        assert_eq!(
            got_dumps,
            vec![
                dump(&core, "alice", "SELECT id, body FROM s.bt ORDER BY id"),
                dump(&core, "alice", "SELECT id, body, grp FROM t ORDER BY id"),
            ],
            "{drop_sql}"
        );
    }
}

/// `ROLLBACK`・DROP の前後の savepoint への `ROLLBACK TO`: DROP の後へ戻っても DROP は有効（`42P01` のまま・オラクルと一致）、
/// DROP の前へ戻るとビューが戻る（DROP なしの世界と一致）。ROLLBACK した後の別 Tx も元のまま。
/// DROP の前へ戻した Tx は DDL 済みの Tx に戻り、集計ビューの `EXPLAIN` は autocommit と同じ `42601`。
#[test]
fn rollback_and_rollback_to_around_drop_view_match_oracles() {
    let probes = strings(&[
        "EXPLAIN SELECT id FROM vn",
        &format!("{ANALYZE} SELECT id FROM vn"),
        "SELECT id FROM vn",
        "EXPLAIN SELECT id FROM t",
        &format!("{ANALYZE} SELECT id FROM t"),
        &format!(
            "{ANALYZE} INSERT INTO t (id, body, grp) VALUES (9, 'z', 9) USING OPERATION_ID 'rv9'"
        ),
    ]);
    let oracle = |label: &str, drop_sql: Option<&str>| {
        let (core, _g) = seeded(label);
        let mut s = ddl_session();
        auto(&core, "alice", &mut s, SEED_ROWS);
        for v in VIEW_SETUP {
            auto(&core, "alice", &mut s, v);
        }
        if let Some(d) = drop_sql {
            auto(&core, "alice", &mut s, d);
        }
        let mut txn = core.new_session_transaction();
        tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
        let out = probe(&core, &mut s, &mut txn, &probes);
        tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
        out
    };
    let dropped = oracle("sql3721-rv-d", Some("DROP VIEW vn"));
    // DROP の前へ戻した後は、DDL を積んだ（DROP なし）Tx。集計ビューの `EXPLAIN` は `42601`（基準はその Tx）。
    let intact = {
        let (core, _g) = seeded("sql3721-rv-i");
        let mut s = ddl_session();
        auto(&core, "alice", &mut s, SEED_ROWS);
        for v in VIEW_SETUP {
            auto(&core, "alice", &mut s, v);
        }
        let mut txn = core.new_session_transaction();
        tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
        tx_ok(
            &core,
            "alice",
            &mut s,
            &mut txn,
            "CREATE TABLE w (id BIGINT PRIMARY KEY)",
        );
        let out = probe(&core, &mut s, &mut txn, &probes);
        tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
        out
    };
    assert_ne!(dropped, intact);
    assert!(
        intact[0].as_ref().is_err_and(|e| e.starts_with("42601")),
        "{:?}",
        intact[0]
    );
    let (core, _g) = seeded("sql3721-rv-core");
    let mut s = ddl_session();
    auto(&core, "alice", &mut s, SEED_ROWS);
    for v in VIEW_SETUP {
        auto(&core, "alice", &mut s, v);
    }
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
    tx_ok(&core, "alice", &mut s, &mut txn, "DROP VIEW vn");
    tx_ok(&core, "alice", &mut s, &mut txn, "SAVEPOINT after_drop");
    assert_eq!(
        probe(&core, &mut s, &mut txn, &probes),
        dropped,
        "after DROP VIEW"
    );
    tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK TO after_drop");
    assert_eq!(
        probe(&core, &mut s, &mut txn, &probes),
        dropped,
        "after ROLLBACK TO after_drop"
    );
    tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK TO before_drop");
    assert_eq!(
        probe(&core, &mut s, &mut txn, &probes),
        intact,
        "after ROLLBACK TO before_drop"
    );
    tx_ok(&core, "alice", &mut s, &mut txn, "DROP VIEW vn");
    tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
    let mut after = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut after, "BEGIN");
    assert_eq!(
        probe(&core, &mut s, &mut after, &probes),
        oracle("sql3721-rv-i2", None),
        "after ROLLBACK"
    );
    tx_ok(&core, "alice", &mut s, &mut after, "ROLLBACK");
}

/// 3 テナント: 他テナントの SCHEMA `hidden` に同名の表・ビュー（`hidden.v`）がある core と無い core で、alice の
/// `DROP VIEW` の後の `EXPLAIN` 系の応答（文言まで）が同一。alice 自身に `hidden` が無い形・有る形の両方。
#[test]
fn other_tenants_hidden_schema_does_not_change_responses_after_drop_view() {
    let world = |label: &str, others: bool, own_hidden: bool| {
        let (core, _g) = seeded(label);
        let mut s = ddl_session();
        auto(&core, "alice", &mut s, SEED_ROWS);
        for v in VIEW_SETUP {
            auto(&core, "alice", &mut s, v);
        }
        if own_hidden {
            auto(&core, "alice", &mut s, "CREATE SCHEMA hidden");
            auto(
                &core,
                "alice",
                &mut s,
                "CREATE TABLE hidden.v (id BIGINT PRIMARY KEY, n TEXT)",
            );
        }
        if others {
            for tenant in ["bob", "carol"] {
                let mut os = ddl_session();
                assert!(os.bind_resolution_tenant(tenant));
                for sql in [
                    "CREATE SCHEMA hidden",
                    "CREATE TABLE hidden.bt (id BIGINT PRIMARY KEY, n TEXT)",
                    "CREATE VIEW hidden.v AS SELECT id, n FROM hidden.bt",
                ] {
                    auto(&core, tenant, &mut os, sql);
                }
            }
        }
        let mut sess = bound_session();
        auto(
            &core,
            "alice",
            &mut sess,
            "SET search_path TO public, hidden",
        );
        let mut stmts = strings(&[
            "EXPLAIN SELECT id FROM hidden.v",
            "EXPLAIN SELECT id FROM v",
            "EXPLAIN SELECT id FROM vn",
            &format!("{ANALYZE} SELECT id FROM vn"),
            "EXPLAIN SELECT id FROM t",
        ]);
        stmts.extend(dropped_view_forms("hidden.v", "id, n", "1, 'a'", "n = 'b'"));
        play(&core, "alice", &mut sess, &["DROP VIEW vn"], &stmts, true)
    };
    for own_hidden in [false, true] {
        let with = world(&format!("sql3721-hid-w-{own_hidden}"), true, own_hidden);
        let without = world(&format!("sql3721-hid-n-{own_hidden}"), false, own_hidden);
        assert_eq!(with, without, "own_hidden={own_hidden}");
        // 自分に `hidden` が無いなら、`hidden.v` は他テナントの有無によらず「SCHEMA が無い」（`3F000`）。
        if !own_hidden {
            assert!(
                with[0].as_ref().is_err_and(|e| e.starts_with("3F000")),
                "{:?}",
                with[0]
            );
        }
    }
}
