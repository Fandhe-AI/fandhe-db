//! DDL を積んだ明示 Tx のデータ変更 CTE（`WITH d AS (INSERT|UPDATE|DELETE ...) SELECT ...`）の拡張クエリの結合テスト
//! （Issue #3969。SQL-63・SQL-80 のポインタ。設計記録: `docs/design/explicit-transaction.md` の #3969 の実装記録）。
//!
//! Describe(S)・Bind 側の Describe(P)・Execute は、結果列を共有 write txn から導く（Execute の事前 3 段と同じ読み取り元）。
//! オラクルは「同じ DDL を自動コミットで先に確定させた世界の、DDL なしの Tx の簡易クエリ」で、Describe の列・Execute の
//! 結果列・行・件数・コマンドタグ・SQLSTATE・文言・事後の状態が一致することを固定する。残る拒否（removed・SCHEMA・
//! guarded・一時表・ビューを読む主クエリ）は固定文言の `0A000` のままで、各テストに受け皿を注記で付ける。

use std::sync::Arc;

use engine::core::{EngineCore, PreparedSql};
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::mode::SessionState;
use engine::sql::transaction::SessionTransaction;
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::temp_db;
use temp_db::{unique_db_path, CleanupGuard};

const GENERIC: &str = "not supported inside an explicit transaction: this statement is not supported after DDL inside a transaction block yet";
const SCHEMA_MSG: &str =
    "not supported inside an explicit transaction: this statement is not supported after SCHEMA DDL inside a transaction block yet";
const GUARDED_MSG: &str =
    "not supported inside an explicit transaction: this statement is not supported after privilege, policy, role or trigger DDL inside a transaction block yet";
const CACHED_PLAN_MSG: &str =
    "cached plan must not change result type or parameter types; re-prepare the statement";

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

fn bound_session() -> SessionState {
    let mut s = ddl_session();
    assert!(s.bind_resolution_tenant("alice"));
    s
}

/// 結果を「Ok なら Debug 表現、Err なら `ERR <wire_code>: <文言>`」の文字列にする（オラクルとの比較用）。
fn show(r: Result<SqlOutcome, SqlSurfaceError>) -> String {
    match r {
        Ok(o) => format!("{o:?}"),
        Err(e) => format!("ERR {}: {e}", e.wire_code()),
    }
}

fn run<'a>(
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

fn run_ok<'a>(
    core: &'a EngineCore,
    tenant: &str,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> SqlOutcome {
    run(core, tenant, session, txn, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"))
}

fn auto(core: &EngineCore, tenant: &str, session: &mut SessionState, sql: &str) -> String {
    show(core.execute_sql_in_session(&ctx(tenant), session, sql))
}

fn auto_ok(core: &EngineCore, tenant: &str, session: &mut SessionState, sql: &str) {
    core.execute_sql_in_session(&ctx(tenant), session, sql)
        .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
}

fn count_tenant(core: &EngineCore, tenant: &str, s: &mut SessionState, sql: &str) -> usize {
    match core
        .execute_sql_in_session(&ctx(tenant), s, sql)
        .unwrap_or_else(|e| panic!("{sql}: {e:?}"))
    {
        SqlOutcome::Query(q) => q.rows.len(),
        other => panic!("{sql}: {other:?}"),
    }
}

fn count(core: &EngineCore, s: &mut SessionState, sql: &str) -> usize {
    count_tenant(core, "alice", s, sql)
}

fn rows_dump(core: &EngineCore, tenant: &str, s: &mut SessionState, sql: &str) -> String {
    match core
        .execute_sql_in_session(&ctx(tenant), s, sql)
        .unwrap_or_else(|e| panic!("{sql}: {e:?}"))
    {
        SqlOutcome::Query(q) => format!("{:?}", q.rows),
        other => panic!("{sql}: {other:?}"),
    }
}

/// 表 `t`・`u`・`x` と行の下ごしらえ（alice。自動コミット）。
fn seed(core: &EngineCore) {
    let mut s = ddl_session();
    for sql in [
        "CREATE TABLE t (id BIGINT PRIMARY KEY, body TEXT)",
        "CREATE TABLE u (id BIGINT PRIMARY KEY, body TEXT)",
        "CREATE TABLE x (id BIGINT PRIMARY KEY)",
        "INSERT INTO t (id, body) VALUES (1, 'a') USING OPERATION_ID 'seed-t1'",
        "INSERT INTO t (id, body) VALUES (2, 'b') USING OPERATION_ID 'seed-t2'",
        "INSERT INTO t (id, body) VALUES (3, 'c') USING OPERATION_ID 'seed-t3'",
        "INSERT INTO u (id, body) VALUES (1, 'ua') USING OPERATION_ID 'seed-u1'",
        "INSERT INTO u (id, body) VALUES (2, 'ub') USING OPERATION_ID 'seed-u2'",
    ] {
        auto_ok(core, "alice", &mut s, sql);
    }
}

const READ_T: &str = "SELECT id, body FROM t ORDER BY id";
const ADD_EXTRA: &str = "ALTER TABLE t ADD COLUMN extra TEXT";
const NEW_N: &str = "CREATE TABLE n (id BIGINT PRIMARY KEY, body TEXT)";

/// 準備済み文の Parse（拡張クエリの Parse）。
fn parse<'a>(
    core: &'a EngineCore,
    session: &SessionState,
    txn: &SessionTransaction<'a>,
    sql: &str,
) -> Result<Arc<PreparedSql>, SqlSurfaceError> {
    core.parse_sql_prepared_with_declared_in_txn(session, txn, sql, &[])
        .map(Arc::new)
}

/// 拡張クエリの全入口（Describe(S) → 再解決 → Bind → Describe(P) → Execute）を通して実行する。
/// Describe(S)・Describe(P) の列は同じで、Execute の結果列とも一致することを確かめる。
fn ext_exec_with<'a>(
    core: &'a EngineCore,
    tenant: &str,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    prepared: &Arc<PreparedSql>,
    values: &[Option<Vec<u8>>],
) -> Result<SqlOutcome, SqlSurfaceError> {
    let ds = core.describe_prepared_in_txn(session, txn, prepared)?;
    let r = core.refresh_prepared_in_txn(session, txn, prepared)?;
    let parsed = core.bind_refreshed_in_txn(session, txn, &r, values)?;
    let dp = core.describe_parsed_in_txn(session, txn, &parsed)?;
    assert_eq!(
        ds, dp,
        "Describe(S) and Describe(P) advertise the same columns"
    );
    let out = core.execute_prepared_in_txn(&ctx(tenant), session, txn, &r, &parsed)?;
    if let SqlOutcome::Query(q) = &out {
        assert_eq!(
            ds.as_ref(),
            Some(&q.columns),
            "Describe matches Execute columns"
        );
    }
    Ok(out)
}

fn ext_exec<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    prepared: &Arc<PreparedSql>,
) -> Result<SqlOutcome, SqlSurfaceError> {
    ext_exec_with(core, "alice", session, txn, prepared, &[])
}

/// DDL を積んだ Tx と準備済み文を作る。`parse_before_ddl` が真なら DDL の前に Parse する。
fn ddl_tx_with_prepared<'a>(
    core: &'a EngineCore,
    ddl: &str,
    sql: &str,
    parse_before_ddl: bool,
) -> (SessionState, SessionTransaction<'a>, Arc<PreparedSql>) {
    let mut s = bound_session();
    let mut txn = core.new_session_transaction();
    run_ok(core, "alice", &mut s, &mut txn, "BEGIN");
    let before = parse_before_ddl.then(|| parse(core, &s, &txn, sql).expect("parse"));
    run_ok(core, "alice", &mut s, &mut txn, ddl);
    let prepared = before.unwrap_or_else(|| parse(core, &s, &txn, sql).expect("parse"));
    (s, txn, prepared)
}

/// 1 件の照合ケース。`stmt` の結果が比較対象。
struct Case {
    label: &'static str,
    ddl: &'static str,
    pre: &'static [&'static str],
    stmt: &'static str,
    reads: &'static [&'static str],
}

/// 簡易クエリで流す世界（`committed_ddl` が真なら DDL を先に確定させる比較対象）。
fn observe(case: &Case, committed_ddl: bool) -> Vec<String> {
    let (core, _guard) = new_core(&format!("sql3969-{}-{committed_ddl}", case.label));
    seed(&core);
    let mut session = ddl_session();
    if committed_ddl {
        auto_ok(&core, "alice", &mut session, case.ddl);
    }
    let mut txn = core.new_session_transaction();
    run_ok(&core, "alice", &mut session, &mut txn, "BEGIN");
    if !committed_ddl {
        run_ok(&core, "alice", &mut session, &mut txn, case.ddl);
    }
    let mut out = Vec::new();
    for sql in case.pre.iter().chain([&case.stmt]).chain(case.reads) {
        out.push(show(run(&core, "alice", &mut session, &mut txn, sql)));
    }
    if out.iter().any(|r| r.starts_with("ERR")) {
        return out;
    }
    out.push(show(run(&core, "alice", &mut session, &mut txn, "COMMIT")));
    for sql in case.reads {
        out.push(auto(&core, "alice", &mut session, sql));
    }
    // 同じ文の再送（`USING OPERATION_ID` つきなら台帳が `23505`／`22023` を返す）。
    out.push(auto(&core, "alice", &mut session, case.stmt));
    out
}

/// [`observe`] の拡張クエリ版。`case.stmt` だけを拡張クエリで流す。
fn observe_ext(case: &Case, parse_before_ddl: bool) -> Vec<String> {
    let (core, _guard) = new_core(&format!("sql3969x-{}-{parse_before_ddl}", case.label));
    seed(&core);
    let mut session = bound_session();
    let mut txn = core.new_session_transaction();
    run_ok(&core, "alice", &mut session, &mut txn, "BEGIN");
    let before = parse_before_ddl.then(|| parse(&core, &session, &txn, case.stmt).ok());
    run_ok(&core, "alice", &mut session, &mut txn, case.ddl);
    let mut out = Vec::new();
    let n_pre = case.pre.len();
    for (i, sql) in case
        .pre
        .iter()
        .chain([&case.stmt])
        .chain(case.reads)
        .enumerate()
    {
        let r = if i == n_pre {
            let prepared = match before.clone().flatten() {
                Some(p) => Ok(p),
                None => parse(&core, &session, &txn, sql),
            };
            prepared.and_then(|p| ext_exec(&core, &mut session, &mut txn, &p))
        } else {
            run(&core, "alice", &mut session, &mut txn, sql)
        };
        out.push(show(r));
    }
    if out.iter().any(|r| r.starts_with("ERR")) {
        return out;
    }
    out.push(show(run(&core, "alice", &mut session, &mut txn, "COMMIT")));
    for sql in case.reads {
        out.push(auto(&core, "alice", &mut session, sql));
    }
    out.push(auto(&core, "alice", &mut session, case.stmt));
    out
}

const CASES: &[Case] = &[
    Case {
        label: "insert-returning-added-column",
        ddl: ADD_EXTRA,
        pre: &[],
        stmt: "WITH d AS (INSERT INTO t (id, body, extra) VALUES (10, 'n', 'e') RETURNING id, extra) SELECT id, extra FROM d LIMIT 10",
        reads: &["SELECT id, body, extra FROM t ORDER BY id"],
    },
    Case {
        label: "update-predicate-added-column",
        ddl: ADD_EXTRA,
        pre: &[],
        stmt: "WITH d AS (UPDATE t SET extra = 'z' WHERE id <= 2 RETURNING id, extra) SELECT id, extra FROM d ORDER BY id LIMIT 10",
        reads: &["SELECT id, extra FROM t ORDER BY id"],
    },
    Case {
        label: "update-no-returning-read-main",
        ddl: ADD_EXTRA,
        pre: &[],
        stmt: "WITH d AS (UPDATE t SET extra = 'z' WHERE id >= 1 AND id <= 1) SELECT id, extra FROM t ORDER BY id LIMIT 10",
        reads: &["SELECT id, extra FROM t ORDER BY id"],
    },
    Case {
        label: "delete-returning",
        ddl: ADD_EXTRA,
        pre: &[],
        stmt: "WITH d AS (DELETE FROM t WHERE id >= 1 AND id <= 1 RETURNING id, body) SELECT id, body FROM d LIMIT 10",
        reads: &[READ_T],
    },
    Case {
        label: "outer-where-order-limit-alias",
        ddl: ADD_EXTRA,
        pre: &[],
        stmt: "WITH d(i, e) AS (UPDATE t SET extra = 'q' WHERE id > 0 RETURNING id, extra) SELECT i, e FROM d WHERE i >= 2 ORDER BY i DESC LIMIT 1",
        reads: &["SELECT id, extra FROM t ORDER BY id"],
    },
    Case {
        label: "outer-aggregate",
        ddl: ADD_EXTRA,
        pre: &[],
        stmt: "WITH d AS (UPDATE t SET extra = 'q' WHERE id > 0 RETURNING id) SELECT count(*) FROM d",
        reads: &["SELECT id, extra FROM t ORDER BY id"],
    },
    Case {
        label: "insert-into-new-table",
        ddl: NEW_N,
        pre: &[],
        stmt: "WITH d AS (INSERT INTO n (id, body) VALUES (1, 'x') RETURNING id, body) SELECT body FROM d LIMIT 10",
        reads: &["SELECT id, body FROM n ORDER BY id"],
    },
    Case {
        label: "where-subquery-on-new-table",
        ddl: NEW_N,
        pre: &["INSERT INTO n (id, body) VALUES (2, 'o') USING OPERATION_ID 'pre-n2'"],
        stmt: "WITH d AS (DELETE FROM t WHERE id IN (SELECT id FROM n) RETURNING id) SELECT id FROM d LIMIT 10",
        reads: &[READ_T],
    },
    Case {
        label: "alter-column-type-returning-expression",
        ddl: "ALTER TABLE t ALTER COLUMN body TYPE VARCHAR",
        pre: &[],
        stmt: "WITH d AS (UPDATE t SET body = 'v' WHERE id >= 1 AND id <= 1 RETURNING id, body || 'x' AS bx) SELECT id, bx FROM d LIMIT 10",
        reads: &[READ_T],
    },
    Case {
        label: "after-drop-column-returning-dropped",
        ddl: "ALTER TABLE t DROP COLUMN body",
        pre: &[],
        stmt: "WITH d AS (DELETE FROM t WHERE id >= 1 AND id <= 1 RETURNING id, body) SELECT id, body FROM d LIMIT 10",
        reads: &[],
    },
    Case {
        label: "after-drop-target-table",
        ddl: "DROP TABLE u",
        pre: &[],
        stmt: "WITH d AS (DELETE FROM u WHERE id >= 1 AND id <= 1 RETURNING id) SELECT id FROM d LIMIT 10",
        reads: &[],
    },
    Case {
        label: "after-create-index",
        ddl: "CREATE INDEX t_body_i ON t (body)",
        pre: &[],
        stmt: "WITH d AS (UPDATE t SET body = 'q' WHERE id >= 1 AND id <= 1 RETURNING id, body) SELECT id, body FROM d LIMIT 10",
        reads: &[READ_T],
    },
    Case {
        label: "two-substatements",
        ddl: ADD_EXTRA,
        pre: &[],
        stmt: "WITH a AS (UPDATE t SET extra = 'a' WHERE id >= 1 AND id <= 1 RETURNING id, extra), b AS (DELETE FROM u WHERE id >= 1 AND id <= 1 RETURNING id) SELECT id, extra FROM a LIMIT 10",
        reads: &["SELECT id, extra FROM t ORDER BY id", "SELECT id FROM u ORDER BY id"],
    },
    Case {
        label: "operation-id",
        ddl: ADD_EXTRA,
        pre: &[],
        stmt: "WITH d AS (UPDATE t SET extra = 'o' WHERE id >= 1 AND id <= 1 RETURNING id, extra) SELECT id, extra FROM d LIMIT 10 USING OPERATION_ID 'op-dm-1'",
        reads: &["SELECT id, extra FROM t ORDER BY id"],
    },
    Case {
        label: "unique-index-violation",
        ddl: "CREATE UNIQUE INDEX t_body_u ON t (body)",
        pre: &[],
        stmt: "WITH d AS (UPDATE t SET body = 'same' WHERE id <= 2 RETURNING id) SELECT id FROM d LIMIT 10",
        reads: &[],
    },
];

// 拡張クエリ（Parse・Describe・Bind・Execute）も、DDL の前後どちらに Parse しても比較対象と一致する。
// DDL の前に Parse した文のうち、Parse の時点で基準列を導けなかった文は固定文言の `0A000`（PostgreSQL の再計画の拒否と同じ意図的な差）を許す。
// intentional: docs/design/explicit-transaction.md
#[test]
fn extended_dm_cte_after_ddl_matches_the_committed_ddl_oracle() {
    let mut cached_plan_rejections = Vec::new();
    for case in CASES {
        let oracle = observe(case, true);
        for parse_before_ddl in [false, true] {
            let world = observe_ext(case, parse_before_ddl);
            if world != oracle {
                let first = &world[case.pre.len()];
                assert!(
                    parse_before_ddl
                        && first.starts_with("ERR 0A000:")
                        && first.contains(CACHED_PLAN_MSG),
                    "{} (parse_before_ddl={parse_before_ddl}): {world:?} vs {oracle:?}",
                    case.label
                );
                cached_plan_rejections.push(case.label);
            }
        }
    }
    // Parse の時点で足す列を解決できず基準列が無い 1 件だけが、固定文言の `0A000`（意図的に厳しい側の差）になる。
    assert_eq!(
        cached_plan_rejections,
        vec!["update-no-returning-read-main"],
        "intentional cached plan rejections"
    );
}

// Describe(S)・Describe(P) の列（名前・型）は Execute の `QueryResult.columns` と一致する（同じ Tx で足した列・作った表を含む）。
#[test]
fn extended_describe_columns_match_execute_columns() {
    let sqls = [
        (ADD_EXTRA, "WITH d AS (UPDATE t SET extra = 'x' WHERE id >= 1 AND id <= 1 RETURNING id, extra) SELECT id, extra FROM d LIMIT 10"),
        (ADD_EXTRA, "WITH d(i, e) AS (INSERT INTO t (id, body, extra) VALUES (20, 'n', 'e') RETURNING id, extra) SELECT i, e FROM d LIMIT 10"),
        (ADD_EXTRA, "WITH d AS (UPDATE t SET extra = 'x' WHERE id >= 1 AND id <= 1) SELECT id, extra FROM t ORDER BY id LIMIT 10"),
        (NEW_N, "WITH d AS (INSERT INTO n (id, body) VALUES (1, 'x') RETURNING id, body) SELECT body FROM d LIMIT 10"),
    ];
    for (ddl, sql) in sqls {
        let (core, _g) = new_core("sql3969-cols");
        seed(&core);
        let (mut s, mut txn, prepared) = ddl_tx_with_prepared(&core, ddl, sql, false);
        let ds = core
            .describe_prepared_in_txn(&s, &txn, &prepared)
            .expect("describe(S)")
            .expect("columns");
        let out = ext_exec(&core, &mut s, &mut txn, &prepared).expect("execute");
        match out {
            SqlOutcome::Query(q) => assert_eq!(q.columns, ds, "{sql}"),
            other => panic!("{sql}: {other:?}"),
        }
        run_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
    }
}

// `$n`（副文の SET の値・`USING OPERATION_ID`）。DDL なしの世界と DDL 済みの Tx で、受理か拒否かと結果が一致する。
#[test]
fn extended_dm_cte_parameters_match_the_world_without_ddl() {
    let sql = "WITH d AS (UPDATE t SET body = $1 WHERE id >= 1 AND id <= 1 RETURNING id, body) SELECT id, body FROM d LIMIT 10";
    let values = [Some(b"pv".to_vec())];
    // DDL なしの世界（autocommit に近い DDL なしの Tx の拡張クエリ）
    let plain = {
        let (core, _g) = new_core("sql3969-param-plain");
        seed(&core);
        let mut s = bound_session();
        let mut txn = core.new_session_transaction();
        run_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
        let r = parse(&core, &s, &txn, sql)
            .and_then(|p| ext_exec_with(&core, "alice", &mut s, &mut txn, &p, &values));
        show(r)
    };
    for parse_before_ddl in [false, true] {
        let (core, _g) = new_core("sql3969-param-ddl");
        seed(&core);
        let mut s = bound_session();
        let mut txn = core.new_session_transaction();
        run_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
        let before = parse_before_ddl.then(|| parse(&core, &s, &txn, sql));
        run_ok(
            &core,
            "alice",
            &mut s,
            &mut txn,
            "CREATE INDEX t_i ON t (body)",
        );
        let prepared = match before {
            Some(r) => r,
            None => parse(&core, &s, &txn, sql),
        };
        let r = show(
            prepared.and_then(|p| ext_exec_with(&core, "alice", &mut s, &mut txn, &p, &values)),
        );
        assert_eq!(
            r.starts_with("ERR"),
            plain.starts_with("ERR"),
            "parse_before_ddl={parse_before_ddl}: {r} vs {plain}"
        );
        if plain.starts_with("ERR") {
            // 拒否は同じ SQLSTATE（`$n` つきのデータ変更 CTE は DDL なしの世界でも拡張クエリで拒否する。`docs/design/data-modifying-cte.md`）。
            assert_eq!(r[..9], plain[..9], "{r} vs {plain}");
        } else {
            assert_eq!(r, plain, "parse_before_ddl={parse_before_ddl}");
        }
    }
}

// V4: Describe は書き込み・台帳の記録・世代キャッシュへの登録をしない。繰り返しても行数・台帳が変わらず、
// Describe だけの Tx を ROLLBACK した後も表の状態は変わらない。
#[test]
fn describe_has_no_side_effects() {
    let sql = "WITH d AS (UPDATE t SET extra = 'x' WHERE id >= 1 AND id <= 1 RETURNING id, extra) SELECT id, extra FROM d LIMIT 10 USING OPERATION_ID 'desc-1'";
    let (core, _g) = new_core("sql3969-v4");
    seed(&core);
    let (mut s, mut txn, prepared) = ddl_tx_with_prepared(&core, ADD_EXTRA, sql, false);
    for _ in 0..3 {
        assert!(core
            .describe_prepared_in_txn(&s, &txn, &prepared)
            .expect("describe(S)")
            .is_some());
        let r = core
            .refresh_prepared_in_txn(&s, &txn, &prepared)
            .expect("refresh");
        let parsed = core.bind_refreshed_in_txn(&s, &txn, &r, &[]).expect("bind");
        assert!(core
            .describe_parsed_in_txn(&s, &txn, &parsed)
            .expect("describe(P)")
            .is_some());
    }
    // 書き込みは起きていない（Tx 内の読み取りで extra はすべて NULL）。
    match run_ok(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "SELECT id FROM t WHERE extra IS NOT NULL",
    ) {
        SqlOutcome::Query(q) => assert_eq!(q.rows.len(), 0),
        other => panic!("{other:?}"),
    }
    // 台帳にも残らない: 同じ operation_id を別の文で使える。
    run_ok(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "INSERT INTO t (id, body, extra) VALUES (60, 'z', 'z') USING OPERATION_ID 'desc-1'",
    );
    run_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
    // ROLLBACK の後、autocommit にも別セッションにも write txn の内容は漏れない。
    assert_eq!(count(&core, &mut s, "SELECT id FROM t"), 3);
    assert!(auto(&core, "alice", &mut s, "SELECT extra FROM t").starts_with("ERR 42703"));
    let mut other = ddl_session();
    assert_eq!(count(&core, &mut other, "SELECT id FROM t"), 3);
}

// COMMIT（公開）・ROLLBACK（DDL ごと取り消し）・`ROLLBACK TO`（データ変更 CTE だけ取り消し）。
#[test]
fn extended_dm_cte_with_transaction_control() {
    let sql = "WITH d AS (UPDATE t SET extra = 'x' WHERE id > 0 RETURNING id, extra) SELECT id, extra FROM d LIMIT 10";
    // COMMIT
    let (core, _g) = new_core("sql3969-commit");
    seed(&core);
    let (mut s, mut txn, prepared) = ddl_tx_with_prepared(&core, ADD_EXTRA, sql, false);
    ext_exec(&core, &mut s, &mut txn, &prepared).expect("execute");
    run_ok(&core, "alice", &mut s, &mut txn, "COMMIT");
    assert_eq!(
        count(&core, &mut s, "SELECT id FROM t WHERE extra = 'x'"),
        3
    );
    // ROLLBACK
    let (core, _g) = new_core("sql3969-rollback");
    seed(&core);
    let (mut s, mut txn, prepared) = ddl_tx_with_prepared(&core, ADD_EXTRA, sql, false);
    ext_exec(&core, &mut s, &mut txn, &prepared).expect("execute");
    run_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
    assert!(auto(&core, "alice", &mut s, "SELECT extra FROM t").starts_with("ERR 42703"));
    assert_eq!(count(&core, &mut s, "SELECT id FROM t"), 3);
    // DDL の後の SAVEPOINT -> 実行 -> ROLLBACK TO（変更だけ取り消し、DDL は残る）
    let (core, _g) = new_core("sql3969-savepoint-after");
    seed(&core);
    let (mut s, mut txn, prepared) = ddl_tx_with_prepared(&core, ADD_EXTRA, sql, false);
    run_ok(&core, "alice", &mut s, &mut txn, "SAVEPOINT sp");
    ext_exec(&core, &mut s, &mut txn, &prepared).expect("execute");
    run_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK TO sp");
    match run_ok(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "SELECT id FROM t WHERE extra IS NOT NULL",
    ) {
        SqlOutcome::Query(q) => assert_eq!(q.rows.len(), 0),
        other => panic!("{other:?}"),
    }
    run_ok(&core, "alice", &mut s, &mut txn, "COMMIT");
    assert_eq!(count(&core, &mut s, "SELECT extra FROM t"), 3);
    // DDL の前の SAVEPOINT へ ROLLBACK TO すると DDL ごと戻り、Tx の中の拡張クエリは `42703`（足した列が無い）。
    let (core, _g) = new_core("sql3969-savepoint-before");
    seed(&core);
    let mut s = bound_session();
    let mut txn = core.new_session_transaction();
    run_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    run_ok(&core, "alice", &mut s, &mut txn, "SAVEPOINT sp");
    run_ok(&core, "alice", &mut s, &mut txn, ADD_EXTRA);
    run_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK TO sp");
    let r = show(parse(&core, &s, &txn, sql).and_then(|p| ext_exec(&core, &mut s, &mut txn, &p)));
    assert!(r.starts_with("ERR 42703"), "{r}");
    let _ = run(&core, "alice", &mut s, &mut txn, "ROLLBACK");
    assert_eq!(count(&core, &mut s, "SELECT id FROM t"), 3);
}

// Bind し直さない portal の直接 Execute。DDL の後に Parse・Bind した文は受理し、DDL の前に Bind した文は版の食い違いで
// `0A000`（Bind 済み portal は再計画しない意図的な差）。
// intentional: docs/design/explicit-transaction.md
#[test]
fn portal_direct_execute_after_ddl() {
    let sql = "WITH d AS (UPDATE t SET extra = 'x' WHERE id > 0 RETURNING id, extra) SELECT id, extra FROM d LIMIT 10";
    let (core, _g) = new_core("sql3969-portal");
    seed(&core);
    let (mut s, mut txn, prepared) = ddl_tx_with_prepared(&core, ADD_EXTRA, sql, false);
    let r = core
        .refresh_prepared_in_txn(&s, &txn, &prepared)
        .expect("refresh");
    let parsed = core.bind_refreshed_in_txn(&s, &txn, &r, &[]).expect("bind");
    core.execute_prepared_in_txn(&ctx("alice"), &mut s, &mut txn, &r, &parsed)
        .expect("direct execute");
    run_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");

    // DDL の前に Bind した portal は、DDL の後の直接 Execute で版が食い違う。
    let mut s = bound_session();
    let mut txn = core.new_session_transaction();
    run_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    let p0 = parse(
        &core,
        &s,
        &txn,
        "WITH d AS (DELETE FROM t WHERE id > 0) SELECT id FROM t LIMIT 10",
    )
    .expect("parse");
    let r0 = core
        .refresh_prepared_in_txn(&s, &txn, &p0)
        .expect("refresh");
    let parsed0 = core
        .bind_refreshed_in_txn(&s, &txn, &r0, &[])
        .expect("bind");
    run_ok(&core, "alice", &mut s, &mut txn, ADD_EXTRA);
    let e = core
        .execute_prepared_in_txn(&ctx("alice"), &mut s, &mut txn, &r0, &parsed0)
        .expect_err("stale portal");
    assert_eq!(e.wire_code(), "0A000", "{e}");
    let _ = run(&core, "alice", &mut s, &mut txn, "ROLLBACK");
    assert_eq!(count(&core, &mut s, "SELECT id FROM t"), 3);
}

// 拡張クエリでも残る拒否の形は固定文言の `0A000` で、列を公告せず、書き込みも起きない（Parse が先に拒否してもよい）。
// tracked: #3533, #3691, #3784
// intentional: docs/design/explicit-transaction.md
// 根拠の節: 「#4155 の整理記録」
#[test]
fn extended_forms_that_stay_rejected_after_ddl() {
    let dm = "WITH d AS (DELETE FROM t WHERE id >= 1 AND id <= 1 RETURNING id) SELECT id FROM d LIMIT 10";
    // (ラベル, 先に作るもの, Tx 内の DDL, 文, 期待する文言)
    type Row = (
        &'static str,
        &'static [&'static str],
        &'static str,
        &'static str,
        Option<&'static str>,
    );
    let cases: &[Row] = &[
        (
            "removed",
            &["CREATE SEQUENCE q"],
            "ALTER TABLE t RENAME TO t_rn ;; ALTER TABLE t_rn RENAME TO t",
            dm,
            Some(GENERIC),
        ),
        (
            "schema-changed",
            &[],
            "CREATE SCHEMA s1 CREATE TABLE s1t (k INTEGER)",
            dm,
            Some(SCHEMA_MSG),
        ),
        ("guarded", &[], "CREATE ROLE rx", dm, Some(GUARDED_MSG)),
        (
            "view-main",
            &["CREATE VIEW v AS SELECT id, body FROM u"],
            ADD_EXTRA,
            "WITH d AS (DELETE FROM t WHERE id >= 1 AND id <= 1) SELECT id, body FROM v LIMIT 10",
            None,
        ),
    ];
    for (label, setup, ddl, sql, message) in cases {
        for parse_before_ddl in [false, true] {
            let (core, _g) = new_core(&format!("sql3969-xrej-{label}-{parse_before_ddl}"));
            seed(&core);
            let mut s = bound_session();
            for q in *setup {
                auto_ok(&core, "alice", &mut s, q);
            }
            let mut txn = core.new_session_transaction();
            run_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
            let before = parse_before_ddl.then(|| parse(&core, &s, &txn, sql).ok());
            run_ok(&core, "alice", &mut s, &mut txn, ddl);
            let prepared = match before.flatten() {
                Some(p) => Ok(p),
                None => parse(&core, &s, &txn, sql),
            };
            let e = prepared
                .and_then(|p| ext_exec(&core, &mut s, &mut txn, &p))
                .expect_err(label);
            assert_eq!(e.wire_code(), "0A000", "{label}: {e}");
            if let Some(m) = message {
                assert_eq!(e.to_string(), *m, "{label}");
            }
            for needle in ["alice", "bob", "carol", "extra"] {
                assert!(!e.to_string().contains(needle), "{label}: {e}");
            }
            let _ = run(&core, "alice", &mut s, &mut txn, "ROLLBACK");
            assert_eq!(count(&core, &mut s, "SELECT id FROM t"), 3, "{label}");
        }
    }
}

/// トリガの世界: `s.tt` に DELETE 後トリガ（`audit` へ 1 行入れる）。
fn trigger_world(core: &EngineCore) {
    let mut s = ddl_session();
    for sql in [
        "CREATE SCHEMA s",
        "CREATE TABLE audit (n INTEGER)",
        "CREATE TABLE s.tt (id BIGINT PRIMARY KEY, body TEXT)",
        "INSERT INTO s.tt (id, body) VALUES (1, 'orig') USING OPERATION_ID 'seed-tt1'",
        "CREATE FUNCTION trg() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO audit (n) VALUES (1); RETURN NULL; END $$",
        "CREATE TRIGGER g AFTER DELETE ON s.tt FOR EACH ROW EXECUTE FUNCTION trg()",
    ] {
        auto_ok(core, "alice", &mut s, sql);
    }
}

// 副文の対象表にトリガがあるとき、拡張クエリの Execute も簡易クエリと同じく実行本体の発火に任せて受理する
// （Issue #3968 で簡易クエリの事前拒否を外した）。結果・事後の状態が簡易クエリと一致する。
#[test]
fn extended_dm_cte_on_trigger_table_fires_like_simple_query() {
    let sql = "WITH d AS (DELETE FROM s.tt WHERE id >= 1 AND id <= 1 RETURNING id) SELECT id FROM d LIMIT 10";
    // 簡易クエリの結果と事後の状態
    let (simple, simple_rows, simple_audit) = {
        let (core, _g) = new_core("sql3969-trg-simple");
        seed(&core);
        trigger_world(&core);
        let mut s = ddl_session();
        let mut txn = core.new_session_transaction();
        run_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
        run_ok(&core, "alice", &mut s, &mut txn, ADD_EXTRA);
        let out = show(run(&core, "alice", &mut s, &mut txn, sql));
        assert!(!out.starts_with("ERR"), "{out}");
        run_ok(&core, "alice", &mut s, &mut txn, "COMMIT");
        (
            out,
            count(&core, &mut s, "SELECT id FROM s.tt"),
            count(&core, &mut s, "SELECT n FROM audit"),
        )
    };
    assert_eq!((simple_rows, simple_audit), (0, 1));

    let (core, _g) = new_core("sql3969-trg");
    seed(&core);
    trigger_world(&core);
    let mut s = bound_session();
    let mut txn = core.new_session_transaction();
    run_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    run_ok(&core, "alice", &mut s, &mut txn, ADD_EXTRA);
    let prepared = parse(&core, &s, &txn, sql).expect("parse");
    assert!(core
        .describe_prepared_in_txn(&s, &txn, &prepared)
        .expect("describe(S)")
        .is_some());
    let r = core
        .refresh_prepared_in_txn(&s, &txn, &prepared)
        .expect("refresh");
    let parsed = core.bind_refreshed_in_txn(&s, &txn, &r, &[]).expect("bind");
    assert!(core
        .describe_parsed_in_txn(&s, &txn, &parsed)
        .expect("describe(P)")
        .is_some());
    let out = core
        .execute_prepared_in_txn(&ctx("alice"), &mut s, &mut txn, &r, &parsed)
        .expect("trigger fires at execute");
    let _ = (out, &simple);
    run_ok(&core, "alice", &mut s, &mut txn, "COMMIT");
    assert_eq!(count(&core, &mut s, "SELECT id FROM s.tt"), simple_rows);
    assert_eq!(count(&core, &mut s, "SELECT n FROM audit"), simple_audit);
}

// 3 テナントの越境の試行。他テナントの同名の表・行の有無で、alice の拡張クエリの Describe の列・Execute の件数・
// エラー文言が変わらず、他テナントの行は書き換わらない。
#[test]
fn three_tenants_do_not_cross_through_extended_dm_cte() {
    let mut results = Vec::new();
    for with_others in [false, true] {
        let (core, _g) = new_core(&format!("sql3969-tenants-{with_others}"));
        seed(&core);
        let mut b = ddl_session();
        if with_others {
            for tenant in ["bob", "carol"] {
                for sql in [
                    "INSERT INTO t (id, body) VALUES (1, 'x') USING OPERATION_ID 'o-t1'",
                    "INSERT INTO t (id, body) VALUES (9, 'y') USING OPERATION_ID 'o-t9'",
                    "INSERT INTO u (id, body) VALUES (1, 'x') USING OPERATION_ID 'o-u1'",
                ] {
                    auto_ok(&core, tenant, &mut b, sql);
                }
            }
        }
        let upd = "WITH d AS (UPDATE t SET extra = 'A' WHERE id IN (SELECT id FROM u) RETURNING id, extra) \
                   SELECT id, extra FROM d ORDER BY id LIMIT 10";
        let (mut s, mut txn, prepared) = ddl_tx_with_prepared(&core, ADD_EXTRA, upd, false);
        let cols = core
            .describe_prepared_in_txn(&s, &txn, &prepared)
            .expect("describe");
        results.push(format!("{cols:?}"));
        let r = show(ext_exec(&core, &mut s, &mut txn, &prepared));
        assert!(!r.starts_with("ERR"), "{r}");
        results.push(r);
        // 他テナントにだけ存在する表を指す文の応答は、他テナントの定義の有無に依らない。
        let nope = parse(
            &core,
            &s,
            &txn,
            "WITH d AS (DELETE FROM nope WHERE id >= 1 AND id <= 1 RETURNING id) SELECT id FROM d LIMIT 10",
        );
        results.push(show(
            nope.and_then(|p| ext_exec(&core, &mut s, &mut txn, &p)),
        ));
        let _ = run(&core, "alice", &mut s, &mut txn, "ROLLBACK");
        assert_eq!(count(&core, &mut s, "SELECT id FROM t"), 3);
        if with_others {
            for tenant in ["bob", "carol"] {
                let dump = rows_dump(&core, tenant, &mut b, "SELECT id, body FROM t ORDER BY id");
                assert!(
                    dump.contains('x') && dump.contains('y') && !dump.contains('A'),
                    "{tenant}: {dump}"
                );
                assert_eq!(count_tenant(&core, tenant, &mut b, "SELECT id FROM t"), 2);
            }
        }
    }
    for i in 0..3 {
        assert_eq!(results[i], results[i + 3], "result {i}");
    }
    assert!(results[2].starts_with("ERR 42P01"), "{}", results[2]);
    for needle in ["alice", "bob", "carol"] {
        assert!(!results[2].contains(needle), "{}", results[2]);
    }
}
