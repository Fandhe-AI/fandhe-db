//! DDL を積んだ明示 Tx の `MERGE`（対象・元とも実表の簡易クエリ）の結合テスト
//! （Issue #3736・#3829。SQL-80 のポインタ。設計記録: `docs/design/explicit-transaction.md` の #3736・#3829 の実装記録）。
//!
//! 束縛（スキーマの引き当て）・source の照合・走査・書き込みはすべて共有 write txn を読む。オラクルは
//! 「同じ DDL を自動コミットで先に確定させた世界の、DDL なしの Tx」で、結果・コマンドタグ・SQLSTATE・文言・
//! 事後の状態が一致することを固定する。残る拒否（一時表・removed・SCHEMA・guarded）は
//! 固定文言の `0A000` のままで、各テストに受け皿を `tracked:` で付ける。拡張クエリ（Parse・Describe(S)・Bind・
//! Describe(P)・Execute）は Issue #3829 で受理し、同じオラクルと一致することを固定する（Describe は共有 write txn から束縛する）。
//! 元が部分クエリの形は Issue #3972 で、内側が最上位の読み取りと同じ判定を通る形（実表・結合・集計・集合演算・定数式）に限り
//! 受理する（ビュー・matview・ルーチン呼び出しを読む内側は固定文言の `0A000` のまま）。
//! 対象がビューの形は Issue #3976 で受理した（`sql3976_txn_merge_view_target.rs`）。

use std::sync::Arc;

use engine::core::{EngineCore, PreparedSql};
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::mode::SessionState;
use engine::sql::transaction::{SessionTransaction, TransactionStatus};
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::temp_db;
use temp_db::{unique_db_path, CleanupGuard};

const GENERIC: &str = "not supported inside an explicit transaction: this statement is not supported after DDL inside a transaction block yet";
const SCHEMA_MSG: &str =
    "not supported inside an explicit transaction: this statement is not supported after SCHEMA DDL inside a transaction block yet";
const GUARDED_MSG: &str =
    "not supported inside an explicit transaction: this statement is not supported after privilege, policy, role or trigger DDL inside a transaction block yet";

pub(crate) fn new_core(label: &str) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(label);
    let storage = Storage::open(&path).expect("open storage");
    (
        EngineCore::from_storage(storage, Box::new(CpuScalarProvider)),
        CleanupGuard(path),
    )
}

pub(crate) fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

/// DDL 権限を持つ（運用者相当の）セッション。
pub(crate) fn ddl_session() -> SessionState {
    let mut session = SessionState::default();
    session.allow_ddl();
    session
}

/// 結果を「Ok なら Debug 表現、Err なら `ERR <wire_code>: <文言>`」の文字列にする（オラクルとの比較用）。
pub(crate) fn show(r: Result<SqlOutcome, SqlSurfaceError>) -> String {
    match r {
        Ok(o) => format!("{o:?}"),
        Err(e) => format!("ERR {}: {e}", e.wire_code()),
    }
}

pub(crate) fn run<'a>(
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

pub(crate) fn run_ok<'a>(
    core: &'a EngineCore,
    tenant: &str,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> SqlOutcome {
    run(core, tenant, session, txn, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"))
}

pub(crate) fn auto(
    core: &EngineCore,
    tenant: &str,
    session: &mut SessionState,
    sql: &str,
) -> String {
    show(core.execute_sql_in_session(&ctx(tenant), session, sql))
}

pub(crate) fn auto_ok(core: &EngineCore, tenant: &str, session: &mut SessionState, sql: &str) {
    core.execute_sql_in_session(&ctx(tenant), session, sql)
        .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
}

fn affected(o: SqlOutcome) -> u64 {
    match o {
        SqlOutcome::Returning(r) => r.rows_affected,
        SqlOutcome::Merge(m) => m.rows_affected,
        other => panic!("expected a DML outcome, got {other:?}"),
    }
}

/// 表 `t`・`u`・`x` と行の下ごしらえ（alice。自動コミット）。
pub(crate) fn seed(core: &EngineCore) {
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

/// 1 件の照合ケース。`stmts[0]` の結果は `expect` のとおり（`None` は受理、`Some(code)` は拒否の SQLSTATE）。
struct Case {
    label: &'static str,
    ddl: &'static str,
    pre: &'static [&'static str],
    stmts: &'static [&'static str],
    reads: &'static [&'static str],
    expect: Option<&'static str>,
}

/// 1 つの世界で `case` を流し、観測した結果（文ごとの表示・COMMIT 後の読み取り・同じ文の再送）を並べて返す。
/// `committed_ddl` が真なら DDL を先に自動コミットで確定させる（オラクル）。偽なら同じ Tx に積む。
fn observe(case: &Case, committed_ddl: bool) -> Vec<String> {
    let (core, _guard) = new_core(&format!("sql3736-{}-{committed_ddl}", case.label));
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
    for sql in case.pre.iter().chain(case.stmts).chain(case.reads) {
        out.push(show(run(&core, "alice", &mut session, &mut txn, sql)));
    }
    // 失敗した Tx の COMMIT は DDL ごと取り消すため、以降の比較は意味を持たない。Tx 内の結果だけで打ち切る。
    if out.iter().any(|r| r.starts_with("ERR")) {
        return out;
    }
    out.push(show(run(&core, "alice", &mut session, &mut txn, "COMMIT")));
    for sql in case.reads {
        out.push(auto(&core, "alice", &mut session, sql));
    }
    // 同じ文の再送（`USING OPERATION_ID` つきなら台帳が `23505` を返す）。
    out.push(auto(&core, "alice", &mut session, case.stmts[0]));
    out
}

/// 準備済み文の Parse（DDL 済みの Tx の入口。拡張クエリの Parse）。
pub(crate) fn parse<'a>(
    core: &'a EngineCore,
    session: &SessionState,
    txn: &SessionTransaction<'a>,
    sql: &str,
) -> Result<Arc<PreparedSql>, SqlSurfaceError> {
    core.parse_sql_prepared_with_declared_in_txn(session, txn, sql, &[])
        .map(Arc::new)
}

/// 拡張クエリの全入口（Describe(S) → 再解決 → Bind → Describe(P) → Execute）を通して実行する。
pub(crate) fn ext_exec<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    prepared: &Arc<PreparedSql>,
) -> Result<SqlOutcome, SqlSurfaceError> {
    ext_exec_with(core, "alice", session, txn, prepared, &[])
}

pub(crate) fn ext_exec_with<'a>(
    core: &'a EngineCore,
    tenant: &str,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    prepared: &Arc<PreparedSql>,
    values: &[Option<Vec<u8>>],
) -> Result<SqlOutcome, SqlSurfaceError> {
    core.describe_prepared_in_txn(session, txn, prepared)?;
    let r = core.refresh_prepared_in_txn(session, txn, prepared)?;
    let parsed = core.bind_refreshed_in_txn(session, txn, &r, values)?;
    core.describe_parsed_in_txn(session, txn, &parsed)?;
    core.execute_prepared_in_txn(&ctx(tenant), session, txn, &r, &parsed)
}

/// [`observe`] の拡張クエリ版。`case.stmts[0]` だけを拡張クエリで流す。`parse_before_ddl` が真なら DDL の前に
/// Parse する（版が古くなる）。
fn observe_ext(case: &Case, parse_before_ddl: bool) -> Vec<String> {
    let (core, _guard) = new_core(&format!("sql3736x-{}-{parse_before_ddl}", case.label));
    seed(&core);
    let mut session = ddl_session();
    // 拡張クエリの再解決は解決テナントの束縛（実接続では必ず束縛される）を前提にする。
    assert!(session.bind_resolution_tenant("alice"));
    let mut txn = core.new_session_transaction();
    run_ok(&core, "alice", &mut session, &mut txn, "BEGIN");
    let before = if parse_before_ddl {
        parse(&core, &session, &txn, case.stmts[0]).ok()
    } else {
        None
    };
    run_ok(&core, "alice", &mut session, &mut txn, case.ddl);
    let mut out = Vec::new();
    let n_pre = case.pre.len();
    for (i, sql) in case
        .pre
        .iter()
        .chain(case.stmts)
        .chain(case.reads)
        .enumerate()
    {
        let r = if i == n_pre {
            let prepared = match before.clone() {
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
    out.push(auto(&core, "alice", &mut session, case.stmts[0]));
    out
}

pub(crate) const CACHED_PLAN_MSG: &str =
    "cached plan must not change result type or parameter types; re-prepare the statement";

const READ_T: &str = "SELECT id, body FROM t ORDER BY id";
const ADD_EXTRA: &str = "ALTER TABLE t ADD COLUMN extra TEXT";
const NEW_N: &str = "CREATE TABLE n (id BIGINT PRIMARY KEY, body TEXT)";
const M: &str = "MERGE INTO t USING u ON t.id = u.id";

const CASES: &[Case] = &[
    Case {
        label: "matched-update-added-column",
        ddl: ADD_EXTRA,
        pre: &[],
        stmts: &["MERGE INTO t USING u ON t.id = u.id WHEN MATCHED THEN UPDATE SET extra = u.body"],
        reads: &["SELECT id, body, extra FROM t ORDER BY id"],
        expect: None,
    },
    Case {
        label: "matched-returning",
        ddl: ADD_EXTRA,
        pre: &[],
        stmts: &["MERGE INTO t USING u ON t.id = u.id WHEN MATCHED THEN UPDATE SET extra = 'z' RETURNING t.id, t.extra, u.body"],
        reads: &["SELECT id, extra FROM t ORDER BY id"],
        expect: None,
    },
    Case {
        label: "matched-delete",
        ddl: ADD_EXTRA,
        pre: &[],
        stmts: &["MERGE INTO t USING u ON t.id = u.id AND t.extra IS NULL WHEN MATCHED THEN DELETE"],
        reads: &[READ_T],
        expect: None,
    },
    Case {
        label: "not-matched-insert-from-new-table",
        ddl: NEW_N,
        pre: &["INSERT INTO n (id, body) VALUES (7, 'nb') USING OPERATION_ID 'pre-n7'"],
        stmts: &["MERGE INTO t USING n ON t.id = n.id WHEN NOT MATCHED THEN INSERT (id, body) VALUES (n.id, n.body)"],
        reads: &[READ_T],
        expect: None,
    },
    Case {
        label: "new-table-as-target",
        ddl: NEW_N,
        pre: &["INSERT INTO n (id, body) VALUES (2, 'old') USING OPERATION_ID 'pre-n2'"],
        stmts: &["MERGE INTO n USING u ON n.id = u.id WHEN MATCHED THEN UPDATE SET body = u.body WHEN NOT MATCHED THEN INSERT (id, body) VALUES (u.id, u.body) RETURNING n.id, n.body"],
        reads: &["SELECT id, body FROM n ORDER BY id"],
        expect: None,
    },
    Case {
        label: "not-matched-by-source-delete",
        ddl: ADD_EXTRA,
        pre: &[],
        stmts: &["MERGE INTO t USING u ON t.id = u.id WHEN NOT MATCHED BY SOURCE THEN DELETE"],
        reads: &[READ_T],
        expect: None,
    },
    Case {
        label: "not-matched-by-source-update-added-column",
        ddl: ADD_EXTRA,
        pre: &[],
        stmts: &["MERGE INTO t USING u ON t.id = u.id WHEN NOT MATCHED BY SOURCE THEN UPDATE SET extra = 'orphan'"],
        reads: &["SELECT id, extra FROM t ORDER BY id"],
        expect: None,
    },
    Case {
        label: "do-nothing-only",
        ddl: ADD_EXTRA,
        pre: &[],
        stmts: &["MERGE INTO t USING u ON t.id = u.id WHEN MATCHED THEN DO NOTHING"],
        reads: &[READ_T],
        expect: None,
    },
    Case {
        label: "multi-clause-with-conditions",
        ddl: ADD_EXTRA,
        pre: &[],
        stmts: &["MERGE INTO t USING u ON t.id = u.id WHEN MATCHED AND u.id = 1 THEN DELETE WHEN MATCHED THEN UPDATE SET extra = 'm' WHEN NOT MATCHED BY SOURCE THEN UPDATE SET extra = 's'"],
        reads: &["SELECT id, extra FROM t ORDER BY id"],
        expect: None,
    },
    Case {
        label: "operation-id",
        ddl: ADD_EXTRA,
        pre: &[],
        stmts: &["MERGE INTO t USING u ON t.id = u.id WHEN MATCHED THEN DELETE USING OPERATION_ID 'op-mg-1'"],
        reads: &[READ_T],
        expect: None,
    },
    Case {
        label: "after-create-index",
        ddl: "CREATE INDEX t_body_i ON t (body)",
        pre: &[],
        stmts: &["MERGE INTO t USING u ON t.id = u.id WHEN MATCHED THEN UPDATE SET body = 'q'"],
        reads: &[READ_T],
        expect: None,
    },
    Case {
        label: "after-drop-unrelated-table",
        ddl: "DROP TABLE x",
        pre: &[],
        stmts: &["MERGE INTO t USING u ON t.id = u.id WHEN MATCHED THEN DELETE"],
        reads: &[READ_T],
        expect: None,
    },
    Case {
        label: "after-drop-source-table",
        ddl: "DROP TABLE u",
        pre: &[],
        stmts: &["MERGE INTO t USING u ON t.id = u.id WHEN MATCHED THEN DELETE"],
        reads: &[],
        expect: Some("42P01"),
    },
    Case {
        label: "cardinality-violation",
        ddl: ADD_EXTRA,
        pre: &[],
        stmts: &["MERGE INTO t USING u ON t.id > 0 WHEN MATCHED THEN UPDATE SET body = u.body"],
        reads: &[],
        expect: Some("21000"),
    },
    Case {
        label: "unknown-column",
        ddl: ADD_EXTRA,
        pre: &[],
        stmts: &["MERGE INTO t USING u ON t.id = u.id WHEN MATCHED THEN UPDATE SET extra2 = u.body"],
        reads: &[],
        expect: Some("42703"),
    },
    Case {
        label: "unique-index-violation",
        ddl: "CREATE UNIQUE INDEX t_body_u ON t (body)",
        pre: &[],
        stmts: &["MERGE INTO t USING u ON t.id = u.id WHEN MATCHED THEN UPDATE SET body = 'same'"],
        reads: &[],
        expect: Some("23505"),
    },
    Case {
        label: "fk-cascade",
        ddl: ADD_EXTRA,
        pre: &[
            "CREATE TABLE p (id BIGINT PRIMARY KEY)",
            "CREATE TABLE c (id BIGINT PRIMARY KEY, pid BIGINT REFERENCES p ON DELETE CASCADE)",
            "INSERT INTO p (id) VALUES (1) USING OPERATION_ID 'pre-p1'",
            "INSERT INTO p (id) VALUES (2) USING OPERATION_ID 'pre-p2'",
            "INSERT INTO c (id, pid) VALUES (10, 1) USING OPERATION_ID 'pre-c1'",
            "INSERT INTO c (id, pid) VALUES (20, 2) USING OPERATION_ID 'pre-c2'",
        ],
        stmts: &["MERGE INTO p USING u ON p.id = u.id AND u.id = 1 WHEN MATCHED THEN DELETE"],
        reads: &["SELECT id FROM p ORDER BY id", "SELECT id, pid FROM c ORDER BY id"],
        expect: None,
    },
    Case {
        label: "fk-restrict-violation",
        ddl: ADD_EXTRA,
        pre: &[
            "CREATE TABLE p (id BIGINT PRIMARY KEY)",
            "CREATE TABLE c (id BIGINT PRIMARY KEY, pid BIGINT REFERENCES p)",
            "INSERT INTO p (id) VALUES (1) USING OPERATION_ID 'pre-p1'",
            "INSERT INTO c (id, pid) VALUES (10, 1) USING OPERATION_ID 'pre-c1'",
        ],
        stmts: &["MERGE INTO p USING u ON p.id = u.id WHEN MATCHED THEN DELETE"],
        reads: &[],
        expect: Some("23503"),
    },
];

// 受理の行列: 結果・タグ・SQLSTATE・文言・事後の状態がオラクルと一致する。
#[test]
fn merge_after_ddl_matches_the_committed_ddl_oracle() {
    for case in CASES {
        let oracle = observe(case, true);
        let world = observe(case, false);
        assert_eq!(world, oracle, "{}", case.label);
        let first = &world[case.pre.len()];
        match case.expect {
            None => assert!(!first.starts_with("ERR"), "{}: {first}", case.label),
            Some(code) => assert!(
                first.starts_with(&format!("ERR {code}:")),
                "{}: {first}",
                case.label
            ),
        }
    }
}

// Issue #3829: 拡張クエリ（Parse・Describe・Bind・Execute）も同じオラクルと一致する。DDL の前に Parse した
// `RETURNING` つきで基準列が無い文だけは、固定文言の `0A000`（意図的に厳しい側の差。PG17 は受理）を許す。
// intentional: docs/design/explicit-transaction.md
#[test]
fn extended_merge_after_ddl_matches_the_committed_ddl_oracle() {
    let mut cached_plan_rejections = 0;
    for case in CASES {
        let oracle = observe(case, true);
        for parse_before_ddl in [false, true] {
            let world = observe_ext(case, parse_before_ddl);
            if world != oracle {
                let first = &world[case.pre.len()];
                assert!(
                    parse_before_ddl
                        && case.stmts[0].contains("RETURNING")
                        && first.starts_with("ERR 0A000:")
                        && first.contains(CACHED_PLAN_MSG),
                    "{} (parse_before_ddl={parse_before_ddl}): {world:?} vs {oracle:?}",
                    case.label
                );
                cached_plan_rejections += 1;
            }
        }
    }
    assert_eq!(
        cached_plan_rejections, 1,
        "intentional cached plan rejections"
    );
}

fn count(core: &EngineCore, s: &mut SessionState, sql: &str) -> usize {
    match core
        .execute_sql_in_session(&ctx("alice"), s, sql)
        .unwrap_or_else(|e| panic!("{sql}: {e:?}"))
    {
        SqlOutcome::Query(q) => q.rows.len(),
        other => panic!("{sql}: {other:?}"),
    }
}

fn count_in_tx<'a>(
    core: &'a EngineCore,
    s: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> usize {
    match run_ok(core, "alice", s, txn, sql) {
        SqlOutcome::Query(q) => q.rows.len(),
        other => panic!("{sql}: {other:?}"),
    }
}

pub(crate) fn rows_dump(
    core: &EngineCore,
    tenant: &str,
    s: &mut SessionState,
    sql: &str,
) -> String {
    match core
        .execute_sql_in_session(&ctx(tenant), s, sql)
        .unwrap_or_else(|e| panic!("{sql}: {e:?}"))
    {
        SqlOutcome::Query(q) => format!("{:?}", q.rows),
        other => panic!("{sql}: {other:?}"),
    }
}

// 絶対値: RETURNING の件数・COMMIT 後の事後状態。
#[test]
fn accepted_merge_changes_the_expected_rows() {
    let (core, _g) = new_core("sql3736-effect");
    seed(&core);
    let mut s = ddl_session();
    let mut txn = core.new_session_transaction();
    run_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    run_ok(&core, "alice", &mut s, &mut txn, ADD_EXTRA);
    let o = run_ok(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "MERGE INTO t USING u ON t.id = u.id WHEN MATCHED THEN UPDATE SET extra = u.body \
         WHEN NOT MATCHED BY SOURCE THEN DELETE RETURNING t.id, t.extra",
    );
    assert_eq!(affected(o), 3);
    assert_eq!(count_in_tx(&core, &mut s, &mut txn, "SELECT id FROM t"), 2);
    run_ok(&core, "alice", &mut s, &mut txn, "COMMIT");
    assert_eq!(count(&core, &mut s, "SELECT id FROM t"), 2);
    let dump = rows_dump(&core, "alice", &mut s, "SELECT extra FROM t ORDER BY id");
    assert!(dump.contains("ua") && dump.contains("ub"), "{dump}");
}

// ROLLBACK TO で、書いた行・足した列がすべて元に戻り、戻した後に積み直せる。失敗した文は部分適用を残さない。
#[test]
fn savepoints_around_ddl_and_merge() {
    let (core, _g) = new_core("sql3736-savepoint");
    seed(&core);
    let mut s = ddl_session();
    let mut txn = core.new_session_transaction();
    run_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    run_ok(&core, "alice", &mut s, &mut txn, "SAVEPOINT before_ddl");
    run_ok(&core, "alice", &mut s, &mut txn, ADD_EXTRA);
    run_ok(&core, "alice", &mut s, &mut txn, "SAVEPOINT after_ddl");
    run_ok(
        &core,
        "alice",
        &mut s,
        &mut txn,
        &format!("{M} WHEN MATCHED THEN DELETE"),
    );
    assert_eq!(count_in_tx(&core, &mut s, &mut txn, "SELECT id FROM t"), 1);
    run_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK TO after_ddl");
    assert_eq!(count_in_tx(&core, &mut s, &mut txn, "SELECT id FROM t"), 3);
    // 失敗した文（21000）は Tx を Failed にし、ROLLBACK TO で復帰できる。部分適用は無い。
    let e = run(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "MERGE INTO t USING u ON t.id > 0 WHEN MATCHED THEN DELETE",
    )
    .expect_err("cardinality");
    assert_eq!(e.wire_code(), "21000");
    assert_eq!(txn.status(), TransactionStatus::Failed);
    run_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK TO after_ddl");
    assert_eq!(count_in_tx(&core, &mut s, &mut txn, "SELECT id FROM t"), 3);
    run_ok(
        &core,
        "alice",
        &mut s,
        &mut txn,
        &format!("{M} AND t.extra IS NULL WHEN MATCHED THEN UPDATE SET extra = 'again'"),
    );
    run_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK TO before_ddl");
    assert_eq!(count_in_tx(&core, &mut s, &mut txn, "SELECT id FROM t"), 3);
    assert!(
        run(&core, "alice", &mut s, &mut txn, "SELECT extra FROM t").is_err(),
        "column added after the savepoint is gone"
    );
    run_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
    assert_eq!(count(&core, &mut s, "SELECT id FROM t"), 3);
    assert!(core
        .execute_sql_in_session(&ctx("alice"), &mut s, "SELECT extra FROM t")
        .is_err());
}

// 未コミットの変更（同じ Tx で作った表・足した列・MERGE が書いた行）は、同じテナントの別セッションにも
// 他テナントにも見えない。COMMIT の後にだけ見える。
#[test]
fn uncommitted_merge_is_invisible_to_other_sessions() {
    let (core, _g) = new_core("sql3736-visibility");
    seed(&core);
    let mut s = ddl_session();
    let mut txn = core.new_session_transaction();
    run_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    run_ok(&core, "alice", &mut s, &mut txn, ADD_EXTRA);
    run_ok(&core, "alice", &mut s, &mut txn, NEW_N);
    run_ok(
        &core,
        "alice",
        &mut s,
        &mut txn,
        &format!("{M} WHEN MATCHED THEN DELETE"),
    );
    let mut other = ddl_session();
    let mut bob = ddl_session();
    assert_eq!(count(&core, &mut other, "SELECT id FROM t"), 3);
    assert!(auto(&core, "alice", &mut other, "SELECT extra FROM t").starts_with("ERR 42703"));
    assert!(auto(&core, "alice", &mut other, "SELECT id FROM n").starts_with("ERR 42P01"));
    assert_eq!(rows_dump(&core, "bob", &mut bob, "SELECT id FROM t"), "[]");
    run_ok(&core, "alice", &mut s, &mut txn, "COMMIT");
    assert_eq!(count(&core, &mut other, "SELECT id FROM t"), 1);
    assert_eq!(count(&core, &mut other, "SELECT id FROM n"), 0);
}

/// トリガの世界: SCHEMA `s` 配下の親子 `p`/`c`（`ON DELETE` は `action`）と `s.tt`、`audit` へ 1 行入れるトリガ関数 `trg()`。
fn trigger_world(core: &EngineCore, action: &str, trigger_ddl: &str) {
    let mut s = ddl_session();
    let child =
        format!("CREATE TABLE s.c (id BIGINT PRIMARY KEY, pid BIGINT REFERENCES s.p {action})");
    for sql in [
        "CREATE SCHEMA s",
        "CREATE TABLE audit (n INTEGER)",
        "CREATE TABLE s.tt (id BIGINT PRIMARY KEY, body TEXT)",
        "CREATE TABLE s.p (id BIGINT PRIMARY KEY, v TEXT)",
        child.as_str(),
        "INSERT INTO s.tt (id, body) VALUES (1, 'orig') USING OPERATION_ID 'seed-tt1'",
        "INSERT INTO s.p (id, v) VALUES (1, 'pv') USING OPERATION_ID 'seed-p1'",
        "INSERT INTO s.c (id, pid) VALUES (1, 1) USING OPERATION_ID 'seed-c1'",
        "CREATE FUNCTION trg() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO audit (n) VALUES (1); RETURN NULL; END $$",
        trigger_ddl,
    ] {
        auto_ok(core, "alice", &mut s, sql);
    }
}

/// 文の結果の表示・文の直後（Tx の中）の `audit` の行数（発火の有無）・`s.p`／`s.tt` の行数を返す。`ddl_in_tx` が偽なら
/// DDL（`ADD_EXTRA`）を自動コミットで先に確定させた世界（比較対象）で流す。文が失敗した Tx は 0 を返し、`ROLLBACK` の後に
/// 部分適用が無いこと（`audit` が 0 行・`s.p`／`s.tt` が初期の 1 行）を確かめる。
fn trigger_run(
    i: usize,
    ddl_in_tx: bool,
    action: &str,
    trigger: &str,
    sql: &str,
) -> (String, usize, usize, usize) {
    let (core, _g) = new_core(&format!("sql3736-trg-{i}-{ddl_in_tx}"));
    seed(&core);
    trigger_world(&core, action, trigger);
    let mut s = ddl_session();
    if !ddl_in_tx {
        auto_ok(&core, "alice", &mut s, ADD_EXTRA);
    }
    let mut txn = core.new_session_transaction();
    run_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    if ddl_in_tx {
        run_ok(&core, "alice", &mut s, &mut txn, ADD_EXTRA);
    }
    let e = show(run(&core, "alice", &mut s, &mut txn, sql));
    let failed = txn.status() == TransactionStatus::Failed;
    assert_eq!(failed, e.starts_with("ERR"), "{trigger} / {sql}");
    let counts = if failed {
        (0, 0, 0)
    } else {
        (
            count_in_tx(&core, &mut s, &mut txn, "SELECT n FROM audit"),
            count_in_tx(&core, &mut s, &mut txn, "SELECT id FROM s.p"),
            count_in_tx(&core, &mut s, &mut txn, "SELECT id FROM s.tt"),
        )
    };
    run_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
    // ROLLBACK の後は、発火の効果も文の効果も残らない。
    assert_eq!(count(&core, &mut s, "SELECT n FROM audit"), 0, "{sql}");
    assert_eq!(count(&core, &mut s, "SELECT id FROM s.p"), 1, "{sql}");
    assert_eq!(count(&core, &mut s, "SELECT id FROM s.tt"), 1, "{sql}");
    (e, counts.0, counts.1, counts.2)
}

/// 文の直後の (audit の行数, s.p の行数, s.tt の行数)。
type Counts = (usize, usize, usize);

/// WHEN 句に現れたイベントのトリガ（対象表と、外部キーの参照アクションで波及する子表）は、DDL を積んだ Tx でも発火し、
/// 発火の件数・行数が DDL を自動コミットで先に確定させた世界と一致する（絶対値も固定する）。
#[test]
fn triggers_for_events_in_when_clauses_match_the_committed_ddl_oracle() {
    let cascade = "ON DELETE CASCADE";
    let setnull = "ON DELETE SET NULL";
    let noact = "";
    let del_tt = "MERGE INTO s.tt AS x USING u ON x.id = u.id WHEN MATCHED THEN DELETE";
    let upd_tt0 = "MERGE INTO s.tt AS x USING u ON x.id = u.id AND u.id = 99 WHEN MATCHED THEN UPDATE SET body = 'q'";
    let ins_tt = "MERGE INTO s.tt AS x USING u ON x.id = u.id WHEN NOT MATCHED THEN INSERT (id, body) VALUES (u.id, u.body)";
    let upd_tt =
        "MERGE INTO s.tt AS x USING u ON x.id = u.id WHEN MATCHED THEN UPDATE SET body = 'q'";
    let nothing_tt = "MERGE INTO s.tt AS x USING u ON x.id = u.id WHEN MATCHED THEN DO NOTHING";
    let del_p0 =
        "MERGE INTO s.p AS x USING u ON x.id = u.id AND u.id = 99 WHEN MATCHED THEN DELETE";
    let del_p = "MERGE INTO s.p AS x USING u ON x.id = u.id WHEN MATCHED THEN DELETE";
    // UPDATE と DELETE が同居する WHEN 句（DELETE 側の子表の発火が落ちないことの固定。Issue #3832 の指摘の形）。
    let upd_del_p0 = "MERGE INTO s.p AS x USING u ON x.id = u.id AND u.id = 99 WHEN MATCHED AND u.id > 1000 THEN UPDATE SET v = 'q' WHEN MATCHED THEN DELETE";
    let upd_del_p = "MERGE INTO s.p AS x USING u ON x.id = u.id WHEN MATCHED AND u.id > 1000 THEN UPDATE SET v = 'q' WHEN MATCHED THEN DELETE";
    let ins_p = "MERGE INTO s.p AS x USING u ON x.id = u.id WHEN NOT MATCHED THEN INSERT (id, v) VALUES (u.id, u.body)";
    // (ON DELETE, トリガ DDL, 文, 文の直後の (audit の行数, s.p の行数, s.tt の行数))
    let cases: &[(&str, &str, &str, Counts)] = &[
        (
            noact,
            "CREATE TRIGGER g AFTER DELETE ON s.tt FOR EACH ROW EXECUTE FUNCTION trg()",
            del_tt,
            (1, 1, 0),
        ),
        (
            noact,
            "CREATE TRIGGER g BEFORE UPDATE ON s.tt FOR EACH STATEMENT EXECUTE FUNCTION trg()",
            upd_tt0,
            (1, 1, 1),
        ),
        (
            noact,
            "CREATE TRIGGER g AFTER INSERT ON s.tt FOR EACH ROW EXECUTE FUNCTION trg()",
            ins_tt,
            (1, 1, 2),
        ),
        (
            cascade,
            "CREATE TRIGGER g AFTER DELETE ON s.c FOR EACH ROW EXECUTE FUNCTION trg()",
            del_p0,
            (0, 1, 1),
        ),
        (
            setnull,
            "CREATE TRIGGER g AFTER UPDATE ON s.c FOR EACH ROW EXECUTE FUNCTION trg()",
            del_p0,
            (0, 1, 1),
        ),
        (
            cascade,
            "CREATE TRIGGER g AFTER DELETE ON s.c FOR EACH ROW EXECUTE FUNCTION trg()",
            upd_del_p0,
            (0, 1, 1),
        ),
        (
            setnull,
            "CREATE TRIGGER g AFTER UPDATE ON s.c FOR EACH ROW EXECUTE FUNCTION trg()",
            upd_del_p0,
            (0, 1, 1),
        ),
        (
            cascade,
            "CREATE TRIGGER g AFTER DELETE ON s.c FOR EACH ROW EXECUTE FUNCTION trg()",
            del_p,
            (1, 0, 1),
        ),
        (
            setnull,
            "CREATE TRIGGER g AFTER UPDATE ON s.c FOR EACH ROW EXECUTE FUNCTION trg()",
            del_p,
            (1, 0, 1),
        ),
        (
            cascade,
            "CREATE TRIGGER g AFTER DELETE ON s.c FOR EACH ROW EXECUTE FUNCTION trg()",
            upd_del_p,
            (1, 0, 1),
        ),
        (
            noact,
            "CREATE TRIGGER g AFTER INSERT ON s.tt FOR EACH ROW EXECUTE FUNCTION trg()",
            upd_tt,
            (0, 1, 1),
        ),
        (
            noact,
            "CREATE TRIGGER g AFTER DELETE ON s.tt FOR EACH ROW EXECUTE FUNCTION trg()",
            nothing_tt,
            (0, 1, 1),
        ),
        (
            noact,
            "CREATE TRIGGER g AFTER DELETE ON s.c FOR EACH ROW EXECUTE FUNCTION trg()",
            del_p0,
            (0, 1, 1),
        ),
        (
            cascade,
            "CREATE TRIGGER g AFTER DELETE ON s.c FOR EACH ROW EXECUTE FUNCTION trg()",
            ins_p,
            (0, 2, 1),
        ),
    ];
    for (i, (action, trigger, sql, want)) in cases.iter().enumerate() {
        let got = trigger_run(i, true, action, trigger, sql);
        let oracle = trigger_run(i, false, action, trigger, sql);
        assert_eq!(got, oracle, "{trigger} / {sql}: DDL in Tx vs committed DDL");
        assert!(!got.0.starts_with("ERR"), "{trigger} / {sql}: {}", got.0);
        assert_eq!((got.1, got.2, got.3), *want, "{trigger} / {sql}");
    }
}

// tracked: #3691, #3533, #3713, #3784
// intentional: docs/design/explicit-transaction.md
#[test]
fn forms_that_stay_rejected_after_ddl() {
    // (ラベル, 自動コミットで先に作るもの, Tx 内の DDL, 文, 期待する文言。None は SQLSTATE `0A000` のみ確認)
    type Row = (
        &'static str,
        &'static [&'static str],
        &'static str,
        &'static str,
        Option<&'static str>,
    );
    let mg = "MERGE INTO t USING u ON t.id = u.id WHEN MATCHED THEN DELETE";
    let cases: &[Row] = &[
        (
            "view-target-and-view-source",
            &[
                "CREATE VIEW v AS SELECT id, body FROM t",
                "CREATE VIEW w AS SELECT id, body FROM u",
            ],
            ADD_EXTRA,
            "MERGE INTO v USING w ON v.id = w.id WHEN MATCHED THEN DELETE",
            None,
        ),
        (
            "subquery-reading-view",
            &["CREATE VIEW v AS SELECT id, body FROM u"],
            ADD_EXTRA,
            "MERGE INTO t USING (SELECT id, body FROM v) AS q ON t.id = q.id WHEN MATCHED THEN DELETE",
            None,
        ),
        (
            "subquery-reading-matview",
            &["CREATE MATERIALIZED VIEW mv AS SELECT id, body FROM u"],
            ADD_EXTRA,
            "MERGE INTO t USING (SELECT id, body FROM mv) AS q ON t.id = q.id WHEN MATCHED THEN DELETE",
            None,
        ),
        (
            "subquery-calling-routine",
            &["CREATE FUNCTION f1() RETURNS BIGINT LANGUAGE sql AS 'SELECT 1'"],
            ADD_EXTRA,
            "MERGE INTO t USING (SELECT f1() AS id, 'z' AS body) AS q ON t.id = q.id WHEN MATCHED THEN DELETE",
            None,
        ),
        (
            "removed",
            &["CREATE SEQUENCE q"],
            "ALTER TABLE t RENAME TO t_rn ;; ALTER TABLE t_rn RENAME TO t",
            mg,
            Some(GENERIC),
        ),
        (
            "schema-changed",
            &[],
            "CREATE SCHEMA s1 CREATE TABLE s1t (k INTEGER)",
            mg,
            Some(SCHEMA_MSG),
        ),
        ("guarded", &[], "CREATE ROLE rx", mg, Some(GUARDED_MSG)),
        (
            "plpgsql-block",
            &[],
            ADD_EXTRA,
            "DO $$ BEGIN MERGE INTO t USING u ON t.id = u.id WHEN MATCHED THEN DELETE; END $$",
            None,
        ),
    ];
    for (label, setup, ddl, sql, message) in cases {
        let (core, _g) = new_core(&format!("sql3736-rej-{label}"));
        seed(&core);
        let mut s = ddl_session();
        for q in *setup {
            auto_ok(&core, "alice", &mut s, q);
        }
        let mut txn = core.new_session_transaction();
        run_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
        run_ok(&core, "alice", &mut s, &mut txn, ddl);
        let e = run(&core, "alice", &mut s, &mut txn, sql).expect_err(label);
        assert_eq!(e.wire_code(), "0A000", "{label}: {e}");
        if let Some(m) = message {
            assert_eq!(e.to_string(), *m, "{label}");
        }
        for needle in ["alice", "bob", "carol", "extra"] {
            assert!(!e.to_string().contains(needle), "{label}: {e}");
        }
        assert_eq!(txn.status(), TransactionStatus::Failed, "{label}");
        run_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
        assert_eq!(count(&core, &mut s, "SELECT id FROM t"), 3, "{label}");
    }
}

// 他テナントの行は触らず、他テナントの定義・行の有無で alice の応答が変わらない。
#[test]
fn three_tenants_do_not_cross_through_merge() {
    let mut results = Vec::new();
    for with_others in [false, true] {
        let (core, _g) = new_core(&format!("sql3736-tenants-{with_others}"));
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
        let mut s = ddl_session();
        let mut txn = core.new_session_transaction();
        run_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
        run_ok(&core, "alice", &mut s, &mut txn, ADD_EXTRA);
        let r = show(run(
            &core,
            "alice",
            &mut s,
            &mut txn,
            "MERGE INTO t USING u ON t.id = u.id WHEN MATCHED THEN UPDATE SET body = 'A' \
             WHEN NOT MATCHED BY SOURCE THEN DELETE",
        ));
        run_ok(&core, "alice", &mut s, &mut txn, "COMMIT");
        assert!(!r.starts_with("ERR"), "{r}");
        results.push(r);
        assert_eq!(count(&core, &mut s, "SELECT id FROM t"), 2);
        if with_others {
            for tenant in ["bob", "carol"] {
                let dump = rows_dump(&core, tenant, &mut b, "SELECT id, body FROM t ORDER BY id");
                assert!(
                    dump.contains('x') && dump.contains('y') && !dump.contains('A'),
                    "{tenant}: {dump}"
                );
            }
        }
        // 存在しない表を指す文の応答は、他テナントの定義の有無に依らない。
        let mut txn = core.new_session_transaction();
        run_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
        run_ok(
            &core,
            "alice",
            &mut s,
            &mut txn,
            "ALTER TABLE t ADD COLUMN e2 TEXT",
        );
        results.push(show(run(
            &core,
            "alice",
            &mut s,
            &mut txn,
            "MERGE INTO nope USING u ON nope.id = u.id WHEN MATCHED THEN DELETE",
        )));
    }
    assert_eq!(results[0], results[2]);
    assert_eq!(results[1], results[3]);
    assert!(results[1].starts_with("ERR 42P01"), "{}", results[1]);
}
/// DDL（`ADD COLUMN extra`）を積んだ Tx と、準備済み文を作る。`parse_before_ddl` が真なら DDL の前に Parse する。
fn ddl_tx_with_prepared<'a>(
    core: &'a EngineCore,
    sql: &str,
    parse_before_ddl: bool,
) -> (SessionState, SessionTransaction<'a>, Arc<PreparedSql>) {
    let mut s = ddl_session();
    assert!(s.bind_resolution_tenant("alice"));
    let mut txn = core.new_session_transaction();
    run_ok(core, "alice", &mut s, &mut txn, "BEGIN");
    let before = if parse_before_ddl {
        Some(parse(core, &s, &txn, sql).expect("parse"))
    } else {
        None
    };
    run_ok(core, "alice", &mut s, &mut txn, ADD_EXTRA);
    let prepared = before.unwrap_or_else(|| parse(core, &s, &txn, sql).expect("parse"));
    (s, txn, prepared)
}

// Issue #3829: Describe(S)・Describe(P) の列が Execute の `QueryResult.columns` と一致する（`merge_action()` を含む）。
#[test]
fn extended_describe_columns_match_execute_columns() {
    let sqls = [
        "MERGE INTO t USING u ON t.id = u.id WHEN MATCHED THEN UPDATE SET extra = u.body RETURNING t.id, t.extra",
        "MERGE INTO t USING u ON t.id = u.id WHEN MATCHED THEN UPDATE SET extra = 'x' RETURNING merge_action(), t.*",
    ];
    for sql in sqls {
        let (core, _g) = new_core("sql3736-cols");
        seed(&core);
        let (mut s, mut txn, prepared) = ddl_tx_with_prepared(&core, sql, false);
        let ds = core
            .describe_prepared_in_txn(&s, &txn, &prepared)
            .expect("describe(S)")
            .expect("columns");
        let r = core
            .refresh_prepared_in_txn(&s, &txn, &prepared)
            .expect("refresh");
        let parsed = core.bind_refreshed_in_txn(&s, &txn, &r, &[]).expect("bind");
        let dp = core
            .describe_parsed_in_txn(&s, &txn, &parsed)
            .expect("describe(P)")
            .expect("columns");
        assert_eq!(ds, dp, "{sql}");
        match core
            .execute_prepared_in_txn(&ctx("alice"), &mut s, &mut txn, &r, &parsed)
            .expect("execute")
        {
            SqlOutcome::Returning(q) => assert_eq!(q.result.columns, ds, "{sql}"),
            other => panic!("{sql}: {other:?}"),
        }
        run_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
    }
}

// Issue #3829: 同じ Tx で足した列に対する `$n`（SET・INSERT の値・`USING OPERATION_ID`）を拡張クエリで受理する。
// intentional: docs/design/explicit-transaction.md
#[test]
fn extended_merge_binds_parameters_for_added_columns() {
    let sql = "MERGE INTO t USING u ON t.id = u.id WHEN MATCHED THEN UPDATE SET extra = $1 \
               WHEN NOT MATCHED THEN INSERT (id, body, extra) VALUES (u.id, u.body, $2) \
               RETURNING t.id, t.extra USING OPERATION_ID $3";
    for parse_before_ddl in [false, true] {
        let (core, _g) = new_core(&format!("sql3736-params-{parse_before_ddl}"));
        seed(&core);
        let (mut s, mut txn, prepared) = ddl_tx_with_prepared(&core, sql, parse_before_ddl);
        let values = [
            Some(b"v1".to_vec()),
            Some(b"v2".to_vec()),
            Some(b"op-ext-1".to_vec()),
        ];
        match ext_exec_with(&core, "alice", &mut s, &mut txn, &prepared, &values) {
            Ok(o) => assert_eq!(affected(o), 2, "parse_before_ddl={parse_before_ddl}"),
            // DDL の前に Parse した `RETURNING` つきは基準列が無く、固定文言の `0A000`（意図的に厳しい側の差）。
            Err(e) => {
                assert!(parse_before_ddl, "{e}");
                assert_eq!(e.wire_code(), "0A000");
                continue;
            }
        }
        run_ok(&core, "alice", &mut s, &mut txn, "COMMIT");
        let dump = rows_dump(&core, "alice", &mut s, "SELECT extra FROM t ORDER BY id");
        assert!(dump.contains("v1"), "{dump}");
        // 台帳: 同じ operation_id を別の文で再利用すると、記録済みの内容との不一致（`22023`）になる。
        let again = auto(
            &core,
            "alice",
            &mut s,
            "MERGE INTO t USING u ON t.id = u.id WHEN MATCHED THEN DELETE USING OPERATION_ID 'op-ext-1'",
        );
        assert!(again.starts_with("ERR 22023"), "{again}");
    }
}

// Issue #3829: 拡張クエリでも残る拒否の形は固定文言の `0A000` で、書き込みは起きない（Parse が先に拒否してもよい）。
// tracked: #3691, #3533, #3713, #3784
// intentional: docs/design/explicit-transaction.md
#[test]
fn extended_forms_that_stay_rejected_after_ddl() {
    let mg = "MERGE INTO t USING u ON t.id = u.id WHEN MATCHED THEN DELETE";
    // (ラベル, 先に作るもの, Tx 内の DDL, 文)
    let cases: &[(&str, &[&str], &str, &str)] = &[
        (
            "view-target-and-view-source",
            &[
                "CREATE VIEW v AS SELECT id, body FROM t",
                "CREATE VIEW w AS SELECT id, body FROM u",
            ],
            ADD_EXTRA,
            "MERGE INTO v USING w ON v.id = w.id WHEN MATCHED THEN DELETE",
        ),
        (
            "subquery-reading-view",
            &["CREATE VIEW v AS SELECT id, body FROM u"],
            ADD_EXTRA,
            "MERGE INTO t USING (SELECT id, body FROM v) AS q ON t.id = q.id WHEN MATCHED THEN DELETE",
        ),
        (
            "subquery-reading-matview",
            &["CREATE MATERIALIZED VIEW mv AS SELECT id, body FROM u"],
            ADD_EXTRA,
            "MERGE INTO t USING (SELECT id, body FROM mv) AS q ON t.id = q.id WHEN MATCHED THEN DELETE",
        ),
        (
            "subquery-calling-routine",
            &["CREATE FUNCTION f1() RETURNS BIGINT LANGUAGE sql AS 'SELECT 1'"],
            ADD_EXTRA,
            "MERGE INTO t USING (SELECT f1() AS id, 'z' AS body) AS q ON t.id = q.id WHEN MATCHED THEN DELETE",
        ),
        (
            "removed",
            &["CREATE SEQUENCE q"],
            "ALTER TABLE t RENAME TO t_rn ;; ALTER TABLE t_rn RENAME TO t",
            mg,
        ),
        ("schema-changed", &[], "CREATE SCHEMA s1 CREATE TABLE s1t (k INTEGER)", mg),
        ("guarded", &[], "CREATE ROLE rx", mg),
    ];
    for (label, setup, ddl, sql) in cases {
        for parse_before_ddl in [false, true] {
            let (core, _g) = new_core(&format!("sql3736-xrej-{label}-{parse_before_ddl}"));
            seed(&core);
            let mut s = ddl_session();
            assert!(s.bind_resolution_tenant("alice"));
            for q in *setup {
                auto_ok(&core, "alice", &mut s, q);
            }
            let mut txn = core.new_session_transaction();
            run_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
            let before = if parse_before_ddl {
                parse(&core, &s, &txn, sql).ok()
            } else {
                None
            };
            run_ok(&core, "alice", &mut s, &mut txn, ddl);
            let prepared = match before {
                Some(p) => Ok(p),
                None => parse(&core, &s, &txn, sql),
            };
            let e = prepared
                .and_then(|p| ext_exec(&core, &mut s, &mut txn, &p))
                .expect_err(label);
            assert_eq!(e.wire_code(), "0A000", "{label}: {e}");
            for needle in ["alice", "bob", "carol", "extra"] {
                assert!(!e.to_string().contains(needle), "{label}: {e}");
            }
            let _ = run(&core, "alice", &mut s, &mut txn, "ROLLBACK");
            assert_eq!(count(&core, &mut s, "SELECT id FROM t"), 3, "{label}");
        }
    }
}

// Issue #3829・#3981: `RETURNING` 付きでトリガのある表への `MERGE` は、DDL の有無によらず実行本体が拒否する
// （`MERGE with RETURNING on a table with triggers is not supported`）。Describe・Bind は列を返し、Execute だけが書き込みの
// 前に拒否する（Tx は Failed。部分適用なし）。
// intentional: docs/design/sql-merge.md
#[test]
fn extended_merge_returning_on_trigger_table_is_rejected_only_at_execute() {
    let (core, _g) = new_core("sql3736-xtrg");
    seed(&core);
    trigger_world(
        &core,
        "",
        "CREATE TRIGGER g AFTER DELETE ON s.tt FOR EACH ROW EXECUTE FUNCTION trg()",
    );
    let mut s = ddl_session();
    assert!(s.bind_resolution_tenant("alice"));
    let mut txn = core.new_session_transaction();
    run_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    run_ok(&core, "alice", &mut s, &mut txn, ADD_EXTRA);
    let sql = "MERGE INTO s.tt AS x USING u ON x.id = u.id WHEN MATCHED THEN DELETE RETURNING x.id";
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
    let e = core
        .execute_prepared_in_txn(&ctx("alice"), &mut s, &mut txn, &r, &parsed)
        .expect_err("trigger rejected at execute");
    assert_eq!(
        format!("ERR {}: {e}", e.wire_code()),
        "ERR 0A000: feature not supported: MERGE with RETURNING on a table with triggers is not supported"
    );
    assert_eq!(txn.status(), TransactionStatus::Failed);
    run_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
    assert_eq!(count(&core, &mut s, "SELECT id FROM s.tt"), 1);
    assert_eq!(count(&core, &mut s, "SELECT n FROM audit"), 0);
}

// Issue #3829: Bind し直さない portal の直接 Execute。DDL の後に Parse した文は受理し、DDL の前に Parse・Bind した
// 文は版の食い違いで `0A000`（#3822 の意図的な差）。
// intentional: docs/design/explicit-transaction.md
#[test]
fn portal_direct_execute_after_ddl() {
    let sql = "MERGE INTO t USING u ON t.id = u.id WHEN MATCHED THEN UPDATE SET extra = u.body";
    let (core, _g) = new_core("sql3736-portal");
    seed(&core);
    let (mut s, mut txn, prepared) = ddl_tx_with_prepared(&core, sql, false);
    let r = core
        .refresh_prepared_in_txn(&s, &txn, &prepared)
        .expect("refresh");
    let parsed = core.bind_refreshed_in_txn(&s, &txn, &r, &[]).expect("bind");
    let o = core
        .execute_prepared_in_txn(&ctx("alice"), &mut s, &mut txn, &r, &parsed)
        .expect("direct execute");
    assert_eq!(affected(o), 2);
    run_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");

    // DDL の前に Bind した portal は、DDL の後の直接 Execute で版が食い違う。
    let mut s = ddl_session();
    assert!(s.bind_resolution_tenant("alice"));
    let mut txn = core.new_session_transaction();
    run_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    let p0 = parse(
        &core,
        &s,
        &txn,
        "MERGE INTO t USING u ON t.id = u.id WHEN MATCHED THEN DELETE",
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

// Issue #3829: 拡張クエリの MERGE の後の COMMIT（公開）・ROLLBACK（DDL ごと取り消し）・`ROLLBACK TO`（MERGE だけ取り消し）。
#[test]
fn extended_merge_with_transaction_control() {
    let sql = "MERGE INTO t USING u ON t.id = u.id WHEN MATCHED THEN UPDATE SET extra = u.body";
    // COMMIT
    let (core, _g) = new_core("sql3736-xcommit");
    seed(&core);
    let (mut s, mut txn, prepared) = ddl_tx_with_prepared(&core, sql, false);
    assert_eq!(
        affected(ext_exec(&core, &mut s, &mut txn, &prepared).expect("execute")),
        2
    );
    run_ok(&core, "alice", &mut s, &mut txn, "COMMIT");
    let dump = rows_dump(&core, "alice", &mut s, "SELECT extra FROM t ORDER BY id");
    assert!(dump.contains("ua") && dump.contains("ub"), "{dump}");
    // ROLLBACK（DDL ごと）
    let (core, _g) = new_core("sql3736-xrollback");
    seed(&core);
    let (mut s, mut txn, prepared) = ddl_tx_with_prepared(&core, sql, false);
    ext_exec(&core, &mut s, &mut txn, &prepared).expect("execute");
    run_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
    assert!(auto(&core, "alice", &mut s, "SELECT extra FROM t").starts_with("ERR 42703"));
    // SAVEPOINT -> MERGE -> ROLLBACK TO（MERGE だけ取り消し、DDL は残る）
    let (core, _g) = new_core("sql3736-xsavepoint");
    seed(&core);
    let (mut s, mut txn, prepared) = ddl_tx_with_prepared(&core, sql, false);
    run_ok(&core, "alice", &mut s, &mut txn, "SAVEPOINT sp");
    ext_exec(&core, &mut s, &mut txn, &prepared).expect("execute");
    run_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK TO sp");
    assert_eq!(
        count_in_tx(
            &core,
            &mut s,
            &mut txn,
            "SELECT id FROM t WHERE extra IS NOT NULL"
        ),
        0
    );
    run_ok(&core, "alice", &mut s, &mut txn, "COMMIT");
    assert_eq!(count(&core, &mut s, "SELECT extra FROM t"), 3);
}

// Issue #3829: 3 テナントの越境の試行。他テナントの行・表の有無で alice の拡張クエリの結果・文言が変わらず、
// 他テナントの行は書き換わらない。
#[test]
fn three_tenants_do_not_cross_through_extended_merge() {
    let mut results = Vec::new();
    for with_others in [false, true] {
        let (core, _g) = new_core(&format!("sql3736-xtenants-{with_others}"));
        seed(&core);
        let mut b = ddl_session();
        if with_others {
            for tenant in ["bob", "carol"] {
                for sql in [
                    "INSERT INTO t (id, body) VALUES (1, 'x') USING OPERATION_ID 'o-t1'",
                    "INSERT INTO u (id, body) VALUES (1, 'x') USING OPERATION_ID 'o-u1'",
                ] {
                    auto_ok(&core, tenant, &mut b, sql);
                }
                let own = format!("CREATE TABLE only_{tenant} (id BIGINT PRIMARY KEY)");
                auto_ok(&core, tenant, &mut b, &own);
                let row = format!(
                    "INSERT INTO only_{tenant} (id) VALUES (777) USING OPERATION_ID 'o-own'"
                );
                auto_ok(&core, tenant, &mut b, &row);
            }
        }
        let sql = "MERGE INTO t USING u ON t.id = u.id WHEN MATCHED THEN UPDATE SET body = 'A' \
                   WHEN NOT MATCHED BY SOURCE THEN DELETE RETURNING t.id";
        let (mut s, mut txn, prepared) = ddl_tx_with_prepared(&core, sql, false);
        let r = show(ext_exec(&core, &mut s, &mut txn, &prepared));
        assert!(!r.starts_with("ERR"), "{r}");
        results.push(r);
        run_ok(&core, "alice", &mut s, &mut txn, "COMMIT");
        if with_others {
            for tenant in ["bob", "carol"] {
                let dump = rows_dump(&core, tenant, &mut b, "SELECT id, body FROM t ORDER BY id");
                assert!(
                    dump.contains('x') && !dump.contains('A'),
                    "{tenant}: {dump}"
                );
            }
        }
        // 他テナントの表名を指す拡張クエリ: 他テナントの行は見えず 0 件で、他テナントの行は変わらない。
        if with_others {
            let sql = "MERGE INTO only_bob USING u ON only_bob.id = u.id WHEN MATCHED THEN DELETE";
            let mut txn = core.new_session_transaction();
            run_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
            run_ok(
                &core,
                "alice",
                &mut s,
                &mut txn,
                "ALTER TABLE t ADD COLUMN e1 TEXT",
            );
            let p = parse(&core, &s, &txn, sql).expect("parse");
            assert_eq!(
                affected(ext_exec(&core, &mut s, &mut txn, &p).expect("accepted")),
                0
            );
            run_ok(&core, "alice", &mut s, &mut txn, "COMMIT");
            let dump = rows_dump(&core, "bob", &mut b, "SELECT id FROM only_bob");
            assert!(dump.contains("777"), "{dump}");
        }
        // 存在しない表を指す拡張クエリは、他テナントの定義・行の有無に依らない。
        {
            let name = "nope";
            let sql =
                format!("MERGE INTO {name} USING u ON {name}.id = u.id WHEN MATCHED THEN DELETE");
            let mut txn = core.new_session_transaction();
            run_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
            run_ok(
                &core,
                "alice",
                &mut s,
                &mut txn,
                "ALTER TABLE t ADD COLUMN e2 TEXT",
            );
            let r = match parse(&core, &s, &txn, &sql) {
                Ok(p) => show(ext_exec(&core, &mut s, &mut txn, &p)),
                Err(e) => format!("ERR {}: {e}", e.wire_code()),
            };
            let _ = run(&core, "alice", &mut s, &mut txn, "ROLLBACK");
            assert!(r.starts_with("ERR 42P01"), "{r}");
            assert!(!r.contains("carol"), "{r}");
            results.push(r);
        }
    }
    assert_eq!(results[0], results[2]);
    assert_eq!(results[1], results[3]);
}

// Issue #3829: 一時表を持つセッションでも、永続 MERGE（`RETURNING` 無し）は DDL の前に Parse した文の再解決を
// 基準なしで通す（`SessionRouted` の永続側の包みを外して MERGE と判定する）。
// tracked: #3691
#[test]
fn extended_merge_parsed_before_ddl_passes_in_session_with_temp_table() {
    let (core, _g) = new_core("sql3829-temp-session");
    seed(&core);
    let mut s = ddl_session();
    assert!(s.bind_resolution_tenant("alice"));
    auto_ok(
        &core,
        "alice",
        &mut s,
        "CREATE TEMP TABLE tmp_m (id BIGINT)",
    );
    // Tx の外で Parse した文は基準列を持たない（write txn が無い）。
    let prepared = Arc::new(
        core.parse_sql_prepared_with_declared_in_session(
            &s,
            "MERGE INTO t USING u ON t.id = u.id WHEN MATCHED THEN UPDATE SET body = u.body",
            &[],
        )
        .expect("parse"),
    );
    let mut txn = core.new_session_transaction();
    run_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    run_ok(&core, "alice", &mut s, &mut txn, ADD_EXTRA);
    let o = ext_exec(&core, &mut s, &mut txn, &prepared).expect("must not hit cached-plan 0A000");
    assert_eq!(affected(o), 2);
}
// ---- Issue #3972: 部分クエリの元（`USING (SELECT ...) AS q`）。内側は共有 write txn から束縛・実体化する ----

const SUBQUERY_CASES: &[Case] = &[
    Case {
        label: "sq-added-column",
        ddl: ADD_EXTRA,
        pre: &[],
        stmts: &["MERGE INTO t USING (SELECT id, body AS b FROM u) AS q ON t.id = q.id WHEN MATCHED THEN UPDATE SET extra = q.b"],
        reads: &["SELECT id, body, extra FROM t ORDER BY id"],
        expect: None,
    },
    Case {
        label: "sq-new-table-insert",
        ddl: NEW_N,
        pre: &["INSERT INTO n (id, body) VALUES (10, 'n10')", "INSERT INTO n (id, body) VALUES (2, 'n2')"],
        stmts: &["MERGE INTO t USING (SELECT id, body FROM n) AS q ON t.id = q.id WHEN MATCHED THEN UPDATE SET body = q.body WHEN NOT MATCHED THEN INSERT (id, body) VALUES (q.id, q.body)"],
        reads: &[READ_T],
        expect: None,
    },
    Case {
        label: "sq-matched-delete",
        ddl: ADD_EXTRA,
        pre: &[],
        stmts: &["MERGE INTO t USING (SELECT id FROM u) AS q ON t.id = q.id WHEN MATCHED THEN DELETE"],
        reads: &[READ_T],
        expect: None,
    },
    Case {
        label: "sq-by-source",
        ddl: ADD_EXTRA,
        pre: &[],
        stmts: &["MERGE INTO t USING (SELECT id, body FROM u) AS q ON t.id = q.id WHEN MATCHED THEN UPDATE SET extra = 'm' WHEN NOT MATCHED BY SOURCE THEN DELETE"],
        reads: &["SELECT id, extra FROM t ORDER BY id"],
        expect: None,
    },
    Case {
        label: "sq-do-nothing",
        ddl: ADD_EXTRA,
        pre: &[],
        stmts: &["MERGE INTO t USING (SELECT id FROM u) AS q ON t.id = q.id WHEN MATCHED THEN DO NOTHING"],
        reads: &[READ_T],
        expect: None,
    },
    Case {
        label: "sq-conditional-clauses",
        ddl: ADD_EXTRA,
        pre: &[],
        stmts: &["MERGE INTO t USING (SELECT id, body FROM u) AS q ON t.id = q.id WHEN MATCHED AND q.id = 1 THEN DELETE WHEN MATCHED THEN UPDATE SET extra = q.body"],
        reads: &["SELECT id, extra FROM t ORDER BY id"],
        expect: None,
    },
    Case {
        label: "sq-returning",
        ddl: ADD_EXTRA,
        pre: &[],
        stmts: &["MERGE INTO t USING (SELECT id, body FROM u) AS q ON t.id = q.id WHEN MATCHED THEN UPDATE SET extra = q.body RETURNING merge_action(), t.id, t.extra, q.*"],
        reads: &["SELECT id, extra FROM t ORDER BY id"],
        expect: None,
    },
    Case {
        label: "sq-aggregate",
        ddl: ADD_EXTRA,
        pre: &[],
        stmts: &["MERGE INTO t USING (SELECT id, count(*) AS c FROM u GROUP BY id) AS q ON t.id = q.id WHEN MATCHED THEN UPDATE SET extra = 'agg'"],
        reads: &["SELECT id, extra FROM t ORDER BY id"],
        expect: None,
    },
    Case {
        label: "sq-join",
        ddl: NEW_N,
        pre: &["INSERT INTO n (id, body) VALUES (1, 'n1')"],
        stmts: &["MERGE INTO t USING (SELECT u.id AS id, n.body AS nb FROM u JOIN n ON u.id = n.id) AS q ON t.id = q.id WHEN MATCHED THEN UPDATE SET body = q.nb"],
        reads: &[READ_T],
        expect: None,
    },
    Case {
        label: "sq-union-all",
        ddl: ADD_EXTRA,
        pre: &[],
        stmts: &["MERGE INTO t USING (SELECT id FROM u UNION ALL SELECT id FROM x) AS q ON t.id = q.id WHEN MATCHED THEN UPDATE SET extra = 'un'"],
        reads: &["SELECT id, extra FROM t ORDER BY id"],
        expect: None,
    },
    Case {
        label: "sq-const-select",
        ddl: ADD_EXTRA,
        pre: &[],
        stmts: &["MERGE INTO t USING (SELECT 1 AS id, 'z' AS body) AS q ON t.id = q.id WHEN MATCHED THEN UPDATE SET extra = q.body"],
        reads: &["SELECT id, extra FROM t ORDER BY id"],
        expect: None,
    },
    Case {
        label: "sq-column-aliases",
        ddl: ADD_EXTRA,
        pre: &[],
        stmts: &["MERGE INTO t USING (SELECT id, body FROM u) AS q (k, v) ON t.id = q.k WHEN MATCHED THEN UPDATE SET extra = q.v"],
        reads: &["SELECT id, extra FROM t ORDER BY id"],
        expect: None,
    },
    Case {
        label: "sq-operation-id",
        ddl: ADD_EXTRA,
        pre: &[],
        stmts: &["MERGE INTO t USING (SELECT id, body FROM u) AS q ON t.id = q.id WHEN MATCHED THEN UPDATE SET extra = q.body USING OPERATION_ID 'sq-op1'"],
        reads: &["SELECT id, extra FROM t ORDER BY id"],
        expect: None,
    },
    Case {
        label: "sq-dropped-table",
        ddl: "DROP TABLE u",
        pre: &[],
        stmts: &["MERGE INTO t USING (SELECT id, body FROM u) AS q ON t.id = q.id WHEN MATCHED THEN DELETE"],
        reads: &[],
        expect: Some("42P01"),
    },
    Case {
        label: "sq-unrelated-drop",
        ddl: "DROP TABLE x",
        pre: &[],
        stmts: &["MERGE INTO t USING (SELECT id, body FROM u) AS q ON t.id = q.id WHEN MATCHED THEN UPDATE SET body = q.body"],
        reads: &[READ_T],
        expect: None,
    },
    Case {
        label: "sq-missing-column",
        ddl: ADD_EXTRA,
        pre: &[],
        stmts: &["MERGE INTO t USING (SELECT id, nope FROM u) AS q ON t.id = q.id WHEN MATCHED THEN DELETE"],
        reads: &[],
        expect: Some("42703"),
    },
    Case {
        label: "sq-duplicate-output-names",
        ddl: ADD_EXTRA,
        pre: &[],
        stmts: &["MERGE INTO t USING (SELECT id, id FROM u) AS q ON t.id = q.id WHEN MATCHED THEN DELETE"],
        reads: &[],
        expect: Some("42701"),
    },
    Case {
        label: "sq-ambiguous-match",
        ddl: ADD_EXTRA,
        pre: &[],
        stmts: &["MERGE INTO t USING (SELECT 1 AS id FROM u) AS q ON t.id = q.id WHEN MATCHED THEN UPDATE SET extra = 'dup'"],
        reads: &[],
        expect: Some("21000"),
    },
    Case {
        label: "sq-inner-param",
        ddl: ADD_EXTRA,
        pre: &[],
        stmts: &["MERGE INTO t USING (SELECT id FROM u WHERE id = $1) AS q ON t.id = q.id WHEN MATCHED THEN DELETE"],
        reads: &[],
        expect: Some("42601"),
    },
];

// 簡易クエリ: オラクル（同じ DDL を先に確定させた世界）と結果・タグ・SQLSTATE・事後の状態が一致する。
#[test]
fn subquery_source_after_ddl_matches_the_committed_ddl_oracle() {
    for case in SUBQUERY_CASES {
        let oracle = observe(case, true);
        let world = observe(case, false);
        assert_eq!(world, oracle, "{}", case.label);
        let first = &world[case.pre.len()];
        match case.expect {
            None => assert!(!first.starts_with("ERR"), "{}: {first}", case.label),
            Some(code) => assert!(
                first.starts_with(&format!("ERR {code}:")),
                "{}: {first}",
                case.label
            ),
        }
    }
}

// 受理した部分クエリの MERGE の件数・行の絶対値。
#[test]
fn subquery_source_accepted_changes_the_expected_rows() {
    let (core, _g) = new_core("sql3972-abs");
    seed(&core);
    let mut s = ddl_session();
    let mut txn = core.new_session_transaction();
    run_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    run_ok(&core, "alice", &mut s, &mut txn, ADD_EXTRA);
    let o = run_ok(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "MERGE INTO t USING (SELECT id, body AS b FROM u) AS q ON t.id = q.id \
         WHEN MATCHED THEN UPDATE SET extra = q.b WHEN NOT MATCHED BY SOURCE THEN DELETE",
    );
    assert_eq!(affected(o), 3);
    assert_eq!(
        count_in_tx(
            &core,
            &mut s,
            &mut txn,
            "SELECT id FROM t WHERE extra = 'ua'"
        ),
        1
    );
    run_ok(&core, "alice", &mut s, &mut txn, "COMMIT");
    assert_eq!(count(&core, &mut s, "SELECT id FROM t"), 2);
    assert_eq!(
        count(&core, &mut s, "SELECT id FROM t WHERE extra = 'ub'"),
        1
    );
}

// 拡張クエリ: DDL の前後どちらに Parse しても、差を許すのは「DDL の前に Parse した `RETURNING` つき」の固定文言だけ。
// intentional: docs/design/explicit-transaction.md
#[test]
fn extended_subquery_source_after_ddl_matches_the_committed_ddl_oracle() {
    let mut cached_plan_rejections = 0;
    for case in SUBQUERY_CASES {
        // 内側の `$n` は簡易クエリ側で固定する。
        if case.label == "sq-inner-param" {
            continue;
        }
        let oracle = observe(case, true);
        for parse_before_ddl in [false, true] {
            let world = observe_ext(case, parse_before_ddl);
            if world != oracle {
                let first = &world[case.pre.len()];
                assert!(
                    parse_before_ddl
                        && case.stmts[0].contains("RETURNING")
                        && first.starts_with("ERR 0A000:")
                        && first.contains(CACHED_PLAN_MSG),
                    "{} (parse_before_ddl={parse_before_ddl}): {world:?} vs {oracle:?}",
                    case.label
                );
                cached_plan_rejections += 1;
            }
        }
    }
    assert_eq!(
        cached_plan_rejections, 1,
        "intentional cached plan rejections"
    );
}

// Describe(S)・Describe(P) の列が Execute の結果列と一致する（部分クエリの元。`RETURNING` つき）。
#[test]
fn extended_subquery_describe_columns_match_execute_columns() {
    let sqls = [
        "MERGE INTO t USING (SELECT id, body AS b FROM u) AS q ON t.id = q.id WHEN MATCHED THEN UPDATE SET extra = q.b RETURNING t.id, t.extra, q.b",
        "MERGE INTO t USING (SELECT id, body FROM u) AS q (k, v) ON t.id = q.k WHEN MATCHED THEN UPDATE SET extra = 'x' RETURNING merge_action(), q.*",
    ];
    for sql in sqls {
        let (core, _g) = new_core("sql3972-cols");
        seed(&core);
        let (mut s, mut txn, prepared) = ddl_tx_with_prepared(&core, sql, false);
        let ds = core
            .describe_prepared_in_txn(&s, &txn, &prepared)
            .expect("describe(S)")
            .expect("columns");
        let r = core
            .refresh_prepared_in_txn(&s, &txn, &prepared)
            .expect("refresh");
        let parsed = core.bind_refreshed_in_txn(&s, &txn, &r, &[]).expect("bind");
        let dp = core
            .describe_parsed_in_txn(&s, &txn, &parsed)
            .expect("describe(P)")
            .expect("columns");
        assert_eq!(ds, dp, "{sql}");
        match core
            .execute_prepared_in_txn(&ctx("alice"), &mut s, &mut txn, &r, &parsed)
            .expect("execute")
        {
            SqlOutcome::Returning(q) => {
                assert_eq!(q.result.columns, ds, "{sql}");
                assert_eq!(q.rows_affected, 2, "{sql}");
            }
            other => panic!("{sql}: {other:?}"),
        }
        run_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
    }
}

// `$n` は外側（SET・OPERATION_ID）では使え、件数と値が一致する。
#[test]
fn extended_subquery_source_binds_outer_parameters() {
    let (core, _g) = new_core("sql3972-params");
    seed(&core);
    let mut s = ddl_session();
    assert!(s.bind_resolution_tenant("alice"));
    let mut txn = core.new_session_transaction();
    run_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    run_ok(&core, "alice", &mut s, &mut txn, ADD_EXTRA);
    let prepared = parse(
        &core,
        &s,
        &txn,
        "MERGE INTO t USING (SELECT id, body FROM u) AS q ON t.id = q.id \
         WHEN MATCHED THEN UPDATE SET extra = $1 USING OPERATION_ID $2",
    )
    .expect("parse");
    let o = ext_exec_with(
        &core,
        "alice",
        &mut s,
        &mut txn,
        &prepared,
        &[Some(b"v1".to_vec()), Some(b"sq-p1".to_vec())],
    )
    .expect("exec");
    assert_eq!(affected(o), 2);
    run_ok(&core, "alice", &mut s, &mut txn, "COMMIT");
    let dump = rows_dump(&core, "alice", &mut s, "SELECT extra FROM t ORDER BY id");
    assert!(dump.contains("v1"), "{dump}");
}

// SAVEPOINT・ROLLBACK TO・ROLLBACK の前後で部分クエリの MERGE が比較対象と同じ規則になる。
#[test]
fn subquery_source_with_savepoints_and_transaction_end() {
    let (core, _g) = new_core("sql3972-sp");
    seed(&core);
    let mut s = ddl_session();
    let mut txn = core.new_session_transaction();
    let m = "MERGE INTO t USING (SELECT id, body FROM u) AS q ON t.id = q.id WHEN MATCHED THEN UPDATE SET extra = q.body";
    run_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    run_ok(&core, "alice", &mut s, &mut txn, "SAVEPOINT before_ddl");
    run_ok(&core, "alice", &mut s, &mut txn, ADD_EXTRA);
    run_ok(&core, "alice", &mut s, &mut txn, "SAVEPOINT after_ddl");
    assert_eq!(affected(run_ok(&core, "alice", &mut s, &mut txn, m)), 2);
    // DDL の後の SAVEPOINT へ戻すと MERGE だけ取り消され、列は残る。
    run_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK TO after_ddl");
    assert_eq!(
        count_in_tx(
            &core,
            &mut s,
            &mut txn,
            "SELECT id FROM t WHERE extra IS NOT NULL"
        ),
        0
    );
    assert_eq!(affected(run_ok(&core, "alice", &mut s, &mut txn, m)), 2);
    // 未コミットの変更は他セッションから見えない。
    let mut other = ddl_session();
    assert_eq!(count(&core, &mut other, "SELECT id FROM t"), 3);
    // DDL の前の SAVEPOINT へ戻すと列が消え、足した列を読む MERGE は 42703 になる。
    run_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK TO before_ddl");
    let e = run(&core, "alice", &mut s, &mut txn, m).expect_err("column is gone");
    assert_eq!(e.wire_code(), "42703");
    run_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
    assert_eq!(count(&core, &mut s, "SELECT id FROM t"), 3);
    // 終端後の autocommit でも列は無い（42703）。
    let r = auto(&core, "alice", &mut s, m);
    assert!(r.starts_with("ERR 42703"), "{r}");
}

// 3 テナント: 部分クエリは他テナントの行・同名の表を読まず、応答は他テナントの有無で変わらない。簡易・拡張の両方。
#[test]
fn three_tenants_do_not_cross_through_merge_subquery_source() {
    for extended in [false, true] {
        let mut results = Vec::new();
        for with_others in [false, true] {
            let (core, _g) = new_core(&format!("sql3972-tenants-{extended}-{with_others}"));
            seed(&core);
            let mut b = ddl_session();
            if with_others {
                for tenant in ["bob", "carol"] {
                    for sql in [
                        "INSERT INTO t (id, body) VALUES (1, 'x') USING OPERATION_ID 'o-t1'",
                        "INSERT INTO t (id, body) VALUES (9, 'y') USING OPERATION_ID 'o-t9'",
                        "INSERT INTO u (id, body) VALUES (1, 'x') USING OPERATION_ID 'o-u1'",
                        "INSERT INTO u (id, body) VALUES (9, 'x') USING OPERATION_ID 'o-u9'",
                    ] {
                        auto_ok(&core, tenant, &mut b, sql);
                    }
                }
            }
            let mut s = ddl_session();
            assert!(s.bind_resolution_tenant("alice"));
            let mut txn = core.new_session_transaction();
            run_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
            run_ok(&core, "alice", &mut s, &mut txn, ADD_EXTRA);
            let sql = "MERGE INTO t USING (SELECT id, body FROM u) AS q ON t.id = q.id \
                       WHEN MATCHED THEN UPDATE SET body = 'A' \
                       WHEN NOT MATCHED THEN INSERT (id, body) VALUES (q.id + 100, q.body) \
                       RETURNING merge_action(), t.id";
            let r = if extended {
                show(
                    parse(&core, &s, &txn, sql).and_then(|p| ext_exec(&core, &mut s, &mut txn, &p)),
                )
            } else {
                show(run(&core, "alice", &mut s, &mut txn, sql))
            };
            assert!(!r.starts_with("ERR"), "{r}");
            results.push(r);
            run_ok(&core, "alice", &mut s, &mut txn, "COMMIT");
            results.push(rows_dump(
                &core,
                "alice",
                &mut s,
                "SELECT id, body FROM t ORDER BY id",
            ));
            if with_others {
                for tenant in ["bob", "carol"] {
                    let dump =
                        rows_dump(&core, tenant, &mut b, "SELECT id, body FROM t ORDER BY id");
                    assert!(
                        dump.contains('x') && dump.contains('y') && !dump.contains('A'),
                        "{tenant}: {dump}"
                    );
                }
            }
            // 存在しない表を読む部分クエリの応答は、他テナントの定義の有無に依らない。
            let mut txn = core.new_session_transaction();
            run_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
            run_ok(
                &core,
                "alice",
                &mut s,
                &mut txn,
                "ALTER TABLE t ADD COLUMN e2 TEXT",
            );
            let sql = "MERGE INTO t USING (SELECT id FROM nope) AS q ON t.id = q.id WHEN MATCHED THEN DELETE";
            results.push(if extended {
                show(
                    parse(&core, &s, &txn, sql).and_then(|p| ext_exec(&core, &mut s, &mut txn, &p)),
                )
            } else {
                show(run(&core, "alice", &mut s, &mut txn, sql))
            });
        }
        assert_eq!(results[0], results[3], "extended={extended}");
        assert_eq!(results[1], results[4], "extended={extended}");
        assert_eq!(results[2], results[5], "extended={extended}");
        assert!(results[2].starts_with("ERR 42P01"), "{}", results[2]);
    }
}

// トリガ付きの対象表へ、元が部分クエリの MERGE を流すと、DDL を積んだ Tx でも発火し、比較対象の世界と一致する。
#[test]
fn subquery_source_on_trigger_table_matches_the_committed_ddl_oracle() {
    let sql = "MERGE INTO s.tt AS x USING (SELECT id, body FROM u) AS q ON x.id = q.id \
               WHEN MATCHED THEN UPDATE SET body = q.body";
    let trigger = "CREATE TRIGGER g AFTER UPDATE ON s.tt FOR EACH ROW EXECUTE FUNCTION trg()";
    let got = trigger_run(9001, true, "", trigger, sql);
    assert_eq!(got, trigger_run(9001, false, "", trigger, sql));
    assert_eq!(got.1, 1, "fired once for the matched row");
    assert!(!got.0.starts_with("ERR"), "{}", got.0);
    assert_eq!((got.2, got.3), (1, 1));
}
