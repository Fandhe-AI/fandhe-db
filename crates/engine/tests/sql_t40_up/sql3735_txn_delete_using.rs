//! DDL を積んだ明示 Tx の `DELETE ... USING`（対象表・USING 側とも実表の簡易クエリ）の結合テスト
//! （Issue #3735。SQL-80 のポインタ。設計記録: `docs/design/explicit-transaction.md` の #3735 の実装記録）。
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
        SqlOutcome::Delete(d) => d.rows_affected,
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
    let (core, _guard) = new_core(&format!("sql3735-{}-{committed_ddl}", case.label));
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

const CASES: &[Case] = &[
    Case {
        label: "added-column-where",
        ddl: ADD_EXTRA,
        pre: &[],
        stmts: &["DELETE FROM t USING u WHERE t.id = u.id AND t.extra IS NULL"],
        reads: &[READ_T],
        expect: None,
    },
    Case {
        label: "added-column-returning",
        ddl: ADD_EXTRA,
        pre: &[],
        stmts: &["DELETE FROM t USING u WHERE t.id = u.id RETURNING t.id, t.extra, u.body"],
        reads: &[READ_T],
        expect: None,
    },
    Case {
        label: "added-column-on-using-side",
        ddl: "ALTER TABLE u ADD COLUMN tag TEXT",
        pre: &["UPDATE u SET tag = 'tg' WHERE id = 1"],
        stmts: &["DELETE FROM t USING u WHERE t.id = u.id AND u.tag IS NOT NULL"],
        reads: &[READ_T],
        expect: None,
    },
    Case {
        label: "new-table-as-target",
        ddl: NEW_N,
        pre: &["INSERT INTO n (id, body) VALUES (1, 'nb') USING OPERATION_ID 'pre-n1'"],
        stmts: &["DELETE FROM n USING u WHERE n.id = u.id RETURNING n.id, n.body"],
        reads: &["SELECT id, body FROM n ORDER BY id"],
        expect: None,
    },
    Case {
        label: "new-table-as-using",
        ddl: NEW_N,
        pre: &["INSERT INTO n (id, body) VALUES (2, 'nb') USING OPERATION_ID 'pre-n2'"],
        stmts: &["DELETE FROM t USING n WHERE t.id = n.id"],
        reads: &[READ_T],
        expect: None,
    },
    Case {
        label: "self-join",
        ddl: ADD_EXTRA,
        pre: &[],
        stmts: &["DELETE FROM t USING t AS o WHERE t.id = o.id AND o.id = 1"],
        reads: &[READ_T],
        expect: None,
    },
    Case {
        label: "zero-rows",
        ddl: ADD_EXTRA,
        pre: &[],
        stmts: &["DELETE FROM t USING u WHERE t.id = u.id AND u.id = 99"],
        reads: &[READ_T],
        expect: None,
    },
    Case {
        label: "operation-id",
        ddl: ADD_EXTRA,
        pre: &[],
        stmts: &["DELETE FROM t USING u WHERE t.id = u.id USING OPERATION_ID 'op-du-1'"],
        reads: &[READ_T],
        expect: None,
    },
    Case {
        label: "after-create-index",
        ddl: "CREATE INDEX t_body_i ON t (body)",
        pre: &[],
        stmts: &["DELETE FROM t USING u WHERE t.id = u.id"],
        reads: &[READ_T],
        expect: None,
    },
    Case {
        label: "after-drop-unrelated-table",
        ddl: "DROP TABLE x",
        pre: &[],
        stmts: &["DELETE FROM t USING u WHERE t.id = u.id"],
        reads: &[READ_T],
        expect: None,
    },
    Case {
        label: "after-drop-using-table",
        ddl: "DROP TABLE u",
        pre: &[],
        stmts: &["DELETE FROM t USING u WHERE t.id = u.id"],
        reads: &[READ_T],
        expect: Some("42P01"),
    },
    Case {
        label: "unknown-column",
        ddl: ADD_EXTRA,
        pre: &[],
        stmts: &["DELETE FROM t USING u WHERE t.extra2 = u.body"],
        reads: &[],
        expect: Some("42703"),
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
        stmts: &["DELETE FROM p USING u WHERE p.id = u.id AND u.id = 1"],
        reads: &[
            "SELECT id FROM p ORDER BY id",
            "SELECT id, pid FROM c ORDER BY id",
        ],
        expect: None,
    },
    Case {
        label: "fk-set-null",
        ddl: ADD_EXTRA,
        pre: &[
            "CREATE TABLE p (id BIGINT PRIMARY KEY)",
            "CREATE TABLE c (id BIGINT PRIMARY KEY, pid BIGINT REFERENCES p ON DELETE SET NULL)",
            "INSERT INTO p (id) VALUES (1) USING OPERATION_ID 'pre-p1'",
            "INSERT INTO c (id, pid) VALUES (10, 1) USING OPERATION_ID 'pre-c1'",
        ],
        stmts: &["DELETE FROM p USING u WHERE p.id = u.id RETURNING p.id"],
        reads: &["SELECT id, pid FROM c ORDER BY id"],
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
        stmts: &["DELETE FROM p USING u WHERE p.id = u.id"],
        reads: &[],
        expect: Some("23503"),
    },
];

// 受理の行列: 結果・タグ・SQLSTATE・文言・事後の状態がオラクルと一致する。
#[test]
fn delete_using_after_ddl_matches_the_committed_ddl_oracle() {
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

// 絶対値: 削除される行・RETURNING・COMMIT 後の事後状態。
#[test]
fn accepted_delete_using_changes_the_expected_rows() {
    let (core, _g) = new_core("sql3735-effect");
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
        "DELETE FROM t USING u WHERE t.id = u.id AND u.id = 1 RETURNING t.id, u.body",
    );
    match o {
        SqlOutcome::Returning(r) => {
            assert_eq!(r.rows_affected, 1);
            let dump = format!("{:?}", r.result.rows);
            assert!(dump.contains("ua"), "{dump}");
        }
        other => panic!("{other:?}"),
    }
    let o = run_ok(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "DELETE FROM t USING u WHERE t.id = u.id",
    );
    assert_eq!(affected(o), 1);
    run_ok(&core, "alice", &mut s, &mut txn, "COMMIT");
    assert_eq!(count(&core, &mut s, "SELECT id FROM t"), 1);
    let dump = auto(&core, "alice", &mut s, "SELECT body FROM t");
    assert!(dump.contains('c'), "{dump}");
}

// ROLLBACK TO で、削除・足した列がすべて元に戻り、戻した後に積み直せる。
#[test]
fn savepoints_around_ddl_and_delete_using() {
    let (core, _g) = new_core("sql3735-savepoint");
    seed(&core);
    let mut s = ddl_session();
    let mut txn = core.new_session_transaction();
    run_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    run_ok(&core, "alice", &mut s, &mut txn, "SAVEPOINT before_ddl");
    run_ok(&core, "alice", &mut s, &mut txn, ADD_EXTRA);
    run_ok(&core, "alice", &mut s, &mut txn, "SAVEPOINT after_ddl");
    let o = run_ok(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "DELETE FROM t USING u WHERE t.id = u.id",
    );
    assert_eq!(affected(o), 2);
    run_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK TO after_ddl");
    assert_eq!(count_in_tx(&core, &mut s, &mut txn, "SELECT id FROM t"), 3);
    let o = run_ok(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "DELETE FROM t USING u WHERE t.id = u.id AND t.extra IS NULL",
    );
    assert_eq!(affected(o), 2);
    run_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK TO before_ddl");
    assert_eq!(count_in_tx(&core, &mut s, &mut txn, "SELECT id FROM t"), 3);
    assert!(
        run(&core, "alice", &mut s, &mut txn, "SELECT extra FROM t").is_err(),
        "column added after the savepoint is gone"
    );
    run_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
    assert_eq!(count(&core, &mut s, "SELECT id FROM t"), 3);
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
    let (core, _g) = new_core(&format!("sql3735-trg-{i}"));
    seed(&core);
    trigger_world(&core, action, trigger);
    let mut s = ddl_session();
    let mut txn = core.new_session_transaction();
    run_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    run_ok(&core, "alice", &mut s, &mut txn, ADD_EXTRA);
    let e = show(run(&core, "alice", &mut s, &mut txn, sql));
    let failed = txn.status() == TransactionStatus::Failed;
    // 受理された形も ROLLBACK して、行の事後状態は拒否の有無だけで判定する。
    run_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
    let audit = count(&core, &mut s, "SELECT n FROM audit");
    let parents = count(&core, &mut s, "SELECT id FROM s.p");
    let tts = count(&core, &mut s, "SELECT id FROM s.tt");
    assert_eq!(failed, e.starts_with("ERR"), "{trigger} / {sql}");
    (e, audit, parents, tts)
}

// tracked: #3692
#[test]
fn delete_triggers_reject_before_any_write_even_with_zero_rows() {
    let cascade = "ON DELETE CASCADE";
    let setnull = "ON DELETE SET NULL";
    let noact = "";
    let on_tt = "DELETE FROM s.tt AS x USING u WHERE x.id = u.id";
    let on_p0 = "DELETE FROM s.p AS x USING u WHERE x.id = u.id AND u.id = 99";
    // (ON DELETE, トリガ DDL, 文, 拒否されるか)
    let cases: &[(&str, &str, &str, bool)] = &[
        (
            noact,
            "CREATE TRIGGER g AFTER DELETE ON s.tt FOR EACH ROW EXECUTE FUNCTION trg()",
            on_tt,
            true,
        ),
        (
            noact,
            "CREATE TRIGGER g BEFORE DELETE ON s.tt FOR EACH ROW EXECUTE FUNCTION trg()",
            "DELETE FROM s.tt AS x USING u WHERE x.id = u.id AND u.id = 99",
            true,
        ),
        (
            noact,
            "CREATE TRIGGER g AFTER DELETE ON s.tt FOR EACH STATEMENT EXECUTE FUNCTION trg()",
            "DELETE FROM s.tt AS x USING u WHERE x.id = u.id AND u.id = 99",
            true,
        ),
        (
            cascade,
            "CREATE TRIGGER g AFTER DELETE ON s.c FOR EACH ROW EXECUTE FUNCTION trg()",
            on_p0,
            true,
        ),
        (
            setnull,
            "CREATE TRIGGER g AFTER UPDATE ON s.c FOR EACH ROW EXECUTE FUNCTION trg()",
            on_p0,
            true,
        ),
        (
            noact,
            "CREATE TRIGGER g AFTER DELETE ON s.c FOR EACH ROW EXECUTE FUNCTION trg()",
            on_p0,
            false,
        ),
        (
            setnull,
            "CREATE TRIGGER g AFTER DELETE ON s.c FOR EACH ROW EXECUTE FUNCTION trg()",
            on_p0,
            false,
        ),
        (
            noact,
            "CREATE TRIGGER g AFTER UPDATE ON s.tt FOR EACH ROW EXECUTE FUNCTION trg()",
            on_tt,
            false,
        ),
        (
            noact,
            "CREATE TRIGGER g AFTER INSERT ON s.tt FOR EACH ROW EXECUTE FUNCTION trg()",
            on_tt,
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

// tracked: #3691, #3694, #3533, #3782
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
    let del = "DELETE FROM t USING u WHERE t.id = u.id";
    let cases: &[Row] = &[
        (
            "view-source",
            &["CREATE VIEW v AS SELECT id, body FROM u"],
            ADD_EXTRA,
            "DELETE FROM t USING v WHERE t.id = v.id",
            None,
        ),
        (
            "removed",
            &["CREATE SEQUENCE q"],
            "ALTER SEQUENCE q RENAME TO q2",
            del,
            Some(GENERIC),
        ),
        (
            "schema-changed",
            &[],
            "CREATE SCHEMA s1",
            del,
            Some(SCHEMA_MSG),
        ),
        ("guarded", &[], "CREATE ROLE rx", del, Some(GUARDED_MSG)),
        (
            "explain",
            &[],
            ADD_EXTRA,
            "EXPLAIN DELETE FROM t USING u WHERE t.id = u.id",
            None,
        ),
        (
            "explain-analyze",
            &[],
            ADD_EXTRA,
            "EXPLAIN ANALYZE DELETE FROM t USING u WHERE t.id = u.id",
            None,
        ),
        (
            "temp-table-only",
            &["CREATE TEMP TABLE tmp1 (id BIGINT PRIMARY KEY, body TEXT)"],
            ADD_EXTRA,
            "DELETE FROM tmp1 USING tmp1 AS o WHERE tmp1.id = o.id",
            None,
        ),
        (
            "plpgsql-block",
            &[],
            ADD_EXTRA,
            "DO $$ BEGIN DELETE FROM t USING u WHERE t.id = u.id; END $$",
            None,
        ),
    ];
    for (label, setup, ddl, sql, message) in cases {
        let (core, _g) = new_core(&format!("sql3735-rej-{label}"));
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
        for needle in ["alice", "bob", "carol"] {
            assert!(!e.to_string().contains(needle), "{label}: {e}");
        }
        assert_eq!(txn.status(), TransactionStatus::Failed, "{label}");
        run_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
        assert_eq!(count(&core, &mut s, "SELECT id FROM t"), 3, "{label}");
    }
}

// tracked: #3691
#[test]
fn extended_describe_rejects_delete_using_after_ddl_while_simple_query_accepts() {
    let (core, _g) = new_core("sql3735-extended");
    seed(&core);
    let mut s = ddl_session();
    let mut txn = core.new_session_transaction();
    run_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    run_ok(&core, "alice", &mut s, &mut txn, ADD_EXTRA);
    let prepared: Arc<PreparedSql> = Arc::new(
        core.parse_sql_prepared_with_declared_in_txn(
            &s,
            &txn,
            "DELETE FROM t USING u WHERE t.id = u.id RETURNING t.id",
            &[],
        )
        .expect("parse"),
    );
    let e = core
        .describe_prepared_in_txn(&s, &txn, &prepared)
        .expect_err("describe rejected");
    assert_eq!((e.wire_code(), e.to_string().as_str()), ("0A000", GENERIC));
    let o = run_ok(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "DELETE FROM t USING u WHERE t.id = u.id RETURNING t.id",
    );
    assert_eq!(affected(o), 2);
    run_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
}

// 他テナントの行は触らず、他テナントの定義の有無で alice の応答が変わらない。
#[test]
fn three_tenants_do_not_cross_through_delete_using() {
    let mut results = Vec::new();
    for with_others in [false, true] {
        let (core, _g) = new_core(&format!("sql3735-tenants-{with_others}"));
        seed(&core);
        // 表の定義は共有で、行がテナントごとに分かれる（同じキーの行を他テナントが持つ）。
        let mut b = ddl_session();
        if with_others {
            for tenant in ["bob", "carol"] {
                for sql in [
                    "INSERT INTO t (id, body) VALUES (1, 'x') USING OPERATION_ID 'o-t1'",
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
            "DELETE FROM t USING u WHERE t.id = u.id",
        ));
        run_ok(&core, "alice", &mut s, &mut txn, "COMMIT");
        assert_eq!(r, "Delete(DeleteOutcome { rows_affected: 2 })");
        if with_others {
            for tenant in ["bob", "carol"] {
                let n = match core
                    .execute_sql_in_session(&ctx(tenant), &mut b, "SELECT id FROM t")
                    .expect("select")
                {
                    SqlOutcome::Query(q) => q.rows.len(),
                    other => panic!("{other:?}"),
                };
                assert_eq!(n, 1, "{tenant}'s rows must be untouched");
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
            "DELETE FROM nope USING u WHERE nope.id = u.id",
        )));
    }
    assert_eq!(results[0], results[1]);
    assert!(results[0].starts_with("ERR 42P01"), "{}", results[0]);
}
