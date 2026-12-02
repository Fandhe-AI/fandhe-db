//! DDL を積んだ明示 Tx の `MERGE`（対象・元とも実表の簡易クエリ）の結合テスト
//! （Issue #3736。SQL-80 のポインタ。設計記録: `docs/design/explicit-transaction.md` の #3736 の実装記録）。
//!
//! 束縛（スキーマの引き当て）・source の照合・走査・書き込みはすべて共有 write txn を読む。オラクルは
//! 「同じ DDL を自動コミットで先に確定させた世界の、DDL なしの Tx」で、結果・コマンドタグ・SQLSTATE・文言・
//! 事後の状態が一致することを固定する。残る拒否（トリガ・ビュー・一時表・removed・SCHEMA・guarded・EXPLAIN・
//! 拡張クエリ）は固定文言の `0A000` のままで、各テストに受け皿を `tracked:` で付ける。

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
const TRIGGER_MSG: &str =
    "not supported inside an explicit transaction: this statement is not supported on a table with triggers after DDL inside a transaction block yet";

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

/// DDL 権限を持つ（運用者相当の）セッション。
fn ddl_session() -> SessionState {
    let mut session = SessionState::default();
    session.allow_ddl();
    session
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
    core.execute_sql_in_txn(&ctx(tenant), session, txn, sql)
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

fn affected(o: SqlOutcome) -> u64 {
    match o {
        SqlOutcome::Returning(r) => r.rows_affected,
        other => panic!("expected a DML outcome, got {other:?}"),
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

fn rows_dump(core: &EngineCore, tenant: &str, s: &mut SessionState, sql: &str) -> String {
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

/// 文の結果の表示・`audit` の行数（発火の有無）・`s.p`／`s.tt` の行数を返す。
fn trigger_run(i: usize, action: &str, trigger: &str, sql: &str) -> (String, usize, usize, usize) {
    let (core, _g) = new_core(&format!("sql3736-trg-{i}"));
    seed(&core);
    trigger_world(&core, action, trigger);
    let mut s = ddl_session();
    let mut txn = core.new_session_transaction();
    run_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    run_ok(&core, "alice", &mut s, &mut txn, ADD_EXTRA);
    let e = show(run(&core, "alice", &mut s, &mut txn, sql));
    let failed = txn.status() == TransactionStatus::Failed;
    run_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
    let audit = count(&core, &mut s, "SELECT n FROM audit");
    let parents = count(&core, &mut s, "SELECT id FROM s.p");
    let tts = count(&core, &mut s, "SELECT id FROM s.tt");
    assert_eq!(failed, e.starts_with("ERR"), "{trigger} / {sql}");
    (e, audit, parents, tts)
}

// tracked: #3692
#[test]
fn triggers_for_events_in_when_clauses_reject_before_any_write() {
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
    // UPDATE と DELETE が同居する WHEN 句（ビット和で DELETE の走査が落ちないことの固定。Issue #3832 の指摘）。
    let upd_del_p0 = "MERGE INTO s.p AS x USING u ON x.id = u.id AND u.id = 99 WHEN MATCHED AND u.id > 1000 THEN UPDATE SET v = 'q' WHEN MATCHED THEN DELETE";
    let ins_p = "MERGE INTO s.p AS x USING u ON x.id = u.id WHEN NOT MATCHED THEN INSERT (id, v) VALUES (u.id, u.body)";
    // (ON DELETE, トリガ DDL, 文, 拒否されるか)
    let cases: &[(&str, &str, &str, bool)] = &[
        (
            noact,
            "CREATE TRIGGER g AFTER DELETE ON s.tt FOR EACH ROW EXECUTE FUNCTION trg()",
            del_tt,
            true,
        ),
        (
            noact,
            "CREATE TRIGGER g BEFORE UPDATE ON s.tt FOR EACH STATEMENT EXECUTE FUNCTION trg()",
            upd_tt0,
            true,
        ),
        (
            noact,
            "CREATE TRIGGER g AFTER INSERT ON s.tt FOR EACH ROW EXECUTE FUNCTION trg()",
            ins_tt,
            true,
        ),
        (
            cascade,
            "CREATE TRIGGER g AFTER DELETE ON s.c FOR EACH ROW EXECUTE FUNCTION trg()",
            del_p0,
            true,
        ),
        (
            setnull,
            "CREATE TRIGGER g AFTER UPDATE ON s.c FOR EACH ROW EXECUTE FUNCTION trg()",
            del_p0,
            true,
        ),
        (
            cascade,
            "CREATE TRIGGER g AFTER DELETE ON s.c FOR EACH ROW EXECUTE FUNCTION trg()",
            upd_del_p0,
            true,
        ),
        (
            setnull,
            "CREATE TRIGGER g AFTER UPDATE ON s.c FOR EACH ROW EXECUTE FUNCTION trg()",
            upd_del_p0,
            true,
        ),
        // 文に現れないイベントのトリガ・DO NOTHING・波及しない形は拒否しない。
        (
            noact,
            "CREATE TRIGGER g AFTER INSERT ON s.tt FOR EACH ROW EXECUTE FUNCTION trg()",
            upd_tt,
            false,
        ),
        (
            noact,
            "CREATE TRIGGER g AFTER DELETE ON s.tt FOR EACH ROW EXECUTE FUNCTION trg()",
            nothing_tt,
            false,
        ),
        (
            noact,
            "CREATE TRIGGER g AFTER DELETE ON s.c FOR EACH ROW EXECUTE FUNCTION trg()",
            del_p0,
            false,
        ),
        (
            cascade,
            "CREATE TRIGGER g AFTER DELETE ON s.c FOR EACH ROW EXECUTE FUNCTION trg()",
            ins_p,
            false,
        ),
    ];
    for (i, (action, trigger, sql, rejected)) in cases.iter().enumerate() {
        let (e, audit, parents, tts) = trigger_run(i, action, trigger, sql);
        if *rejected {
            assert_eq!(e, format!("ERR 0A000: {TRIGGER_MSG}"), "{trigger} / {sql}");
        } else {
            assert!(!e.starts_with("ERR"), "{trigger} / {sql}: {e}");
        }
        assert_eq!(audit, 0, "no trigger fired: {trigger} / {sql}");
        assert_eq!((parents, tts), (1, 1), "rows untouched: {trigger} / {sql}");
    }
}

// tracked: #3691, #3697, #3694, #3533, #3713, #3782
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
            "view-target",
            &["CREATE VIEW v AS SELECT id, body FROM t"],
            ADD_EXTRA,
            "MERGE INTO v USING u ON v.id = u.id WHEN MATCHED THEN DELETE",
            None,
        ),
        (
            "view-source",
            &["CREATE VIEW v AS SELECT id, body FROM u"],
            ADD_EXTRA,
            "MERGE INTO t USING v ON t.id = v.id WHEN MATCHED THEN DELETE",
            None,
        ),
        (
            "subquery-source",
            &[],
            ADD_EXTRA,
            "MERGE INTO t USING (SELECT id, body FROM u) AS q ON t.id = q.id WHEN MATCHED THEN DELETE",
            None,
        ),
        (
            "removed",
            &["CREATE SEQUENCE q"],
            "ALTER SEQUENCE q RENAME TO q2",
            mg,
            Some(GENERIC),
        ),
        (
            "schema-changed",
            &[],
            "CREATE SCHEMA s1",
            mg,
            Some(SCHEMA_MSG),
        ),
        ("guarded", &[], "CREATE ROLE rx", mg, Some(GUARDED_MSG)),
        (
            "explain",
            &[],
            ADD_EXTRA,
            "EXPLAIN MERGE INTO t USING u ON t.id = u.id WHEN MATCHED THEN DELETE",
            None,
        ),
        (
            "explain-analyze",
            &[],
            ADD_EXTRA,
            "EXPLAIN ANALYZE MERGE INTO t USING u ON t.id = u.id WHEN MATCHED THEN DELETE",
            None,
        ),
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

// tracked: #3697
#[test]
fn extended_describe_rejects_merge_after_ddl_while_simple_query_accepts() {
    let (core, _g) = new_core("sql3736-extended");
    seed(&core);
    let mut s = ddl_session();
    let mut txn = core.new_session_transaction();
    run_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    run_ok(&core, "alice", &mut s, &mut txn, ADD_EXTRA);
    let sql = "MERGE INTO t USING u ON t.id = u.id WHEN MATCHED THEN UPDATE SET extra = u.body RETURNING t.id";
    let prepared: Arc<PreparedSql> = Arc::new(
        core.parse_sql_prepared_with_declared_in_txn(&s, &txn, sql, &[])
            .expect("parse"),
    );
    let e = core
        .describe_prepared_in_txn(&s, &txn, &prepared)
        .expect_err("describe rejected");
    assert_eq!((e.wire_code(), e.to_string().as_str()), ("0A000", GENERIC));
    let o = run_ok(&core, "alice", &mut s, &mut txn, sql);
    assert_eq!(affected(o), 2);
    run_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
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
