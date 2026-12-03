//! DDL を積んだ明示 Tx の `DELETE ... USING`（対象表・USING 側とも実表の簡易クエリ）の結合テスト
//! （Issue #3735。SQL-80 のポインタ。設計記録: `docs/design/explicit-transaction.md` の #3735 の実装記録）。
//!
//! 束縛（スキーマの引き当て）・source の照合・走査・書き込みはすべて共有 write txn を読む。オラクルは
//! 「同じ DDL を自動コミットで先に確定させた世界の、DDL なしの Tx」で、結果・コマンドタグ・SQLSTATE・文言・
//! 事後の状態が一致することを固定する。拡張クエリ（Describe・Bind・Execute）も Issue #3828 で受理する（Describe は
//! 重ね見で列を導く）。トリガの発火は Issue #3980 で受理した（`sql3980_delete_using_triggers` と、本ファイルの比較）。残る拒否（ビュー・removed・
//! SCHEMA・guarded・EXPLAIN）は固定文言の `0A000` のままで、各テストに受け皿を `tracked:` で付ける。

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
    observe_with(case, committed_ddl, None)
}

/// [`observe`] の拡張クエリ版。`extended` が `Some(parse_before_ddl)` なら `stmts[0]` を Parse → Describe → Bind → Execute で流す
/// （Issue #3828。`parse_before_ddl` が真なら DDL の前に Parse する。Parse が通らなければ DDL の後に Parse する）。
fn observe_with(case: &Case, committed_ddl: bool, extended: Option<bool>) -> Vec<String> {
    let tag = extended.map_or("s".to_string(), |b| format!("e{b}"));
    let (core, _guard) = new_core(&format!("sql3735-{}-{committed_ddl}-{tag}", case.label));
    seed(&core);
    let mut session = ddl_session();
    if extended.is_some() {
        // 拡張クエリの再解決は解決テナントの束縛（実接続では必ず束縛される）を前提にする。
        assert!(session.bind_resolution_tenant("alice"));
    }
    if committed_ddl {
        auto_ok(&core, "alice", &mut session, case.ddl);
    }
    let mut txn = core.new_session_transaction();
    run_ok(&core, "alice", &mut session, &mut txn, "BEGIN");
    let before = extended
        .filter(|b| *b)
        .and_then(|_| parse(&core, &session, &txn, case.stmts[0]).ok());
    if !committed_ddl {
        run_ok(&core, "alice", &mut session, &mut txn, case.ddl);
    }
    let mut out = Vec::new();
    let n_pre = case.pre.len();
    for (i, sql) in case
        .pre
        .iter()
        .chain(case.stmts)
        .chain(case.reads)
        .enumerate()
    {
        let r = if extended.is_some() && i == n_pre {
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

/// 文の結果の表示・Tx 内の `audit` の行数（発火の有無）・ROLLBACK の後の `audit`／`s.p`／`s.tt` の行数を返す。
/// `committed_ddl` が真なら `ADD_EXTRA` を先に確定させた世界（DDL を積まない Tx。比較対象）。
fn trigger_run(
    i: usize,
    action: &str,
    trigger: &str,
    sql: &str,
    committed_ddl: bool,
) -> (String, usize, usize, usize, usize) {
    let (core, _g) = new_core(&format!("sql3735-trg-{i}-{committed_ddl}"));
    seed(&core);
    trigger_world(&core, action, trigger);
    let mut s = ddl_session();
    if committed_ddl {
        auto_ok(&core, "alice", &mut s, ADD_EXTRA);
    }
    let mut txn = core.new_session_transaction();
    run_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    if !committed_ddl {
        run_ok(&core, "alice", &mut s, &mut txn, ADD_EXTRA);
    }
    let e = show(run(&core, "alice", &mut s, &mut txn, sql));
    let failed = txn.status() == TransactionStatus::Failed;
    let in_tx = if failed {
        0
    } else {
        count_in_tx(&core, &mut s, &mut txn, "SELECT n FROM audit")
    };
    // 受理された形も ROLLBACK して、行の事後状態を比べる。
    run_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
    let audit = count(&core, &mut s, "SELECT n FROM audit");
    let parents = count(&core, &mut s, "SELECT id FROM s.p");
    let tts = count(&core, &mut s, "SELECT id FROM s.tt");
    assert_eq!(failed, e.starts_with("ERR"), "{trigger} / {sql}");
    (e, in_tx, audit, parents, tts)
}

/// トリガのある表・参照アクションの子表への `DELETE ... USING` は、DDL 済みの Tx でも比較対象の世界（同じ DDL を確定させた
/// Tx）と同じ結果・同じ発火件数になる（Issue #3980。以前は書き込みの前に固定文言の `0A000` で拒否していた）。
/// 発火件数（Tx 内の監査行数）は絶対値で固定し、ROLLBACK の後は何も残らない。
#[test]
fn delete_triggers_fire_like_the_committed_ddl_oracle() {
    let cascade = "ON DELETE CASCADE";
    let setnull = "ON DELETE SET NULL";
    let noact = "";
    let on_tt = "DELETE FROM s.tt AS x USING u WHERE x.id = u.id";
    let on_p = "DELETE FROM s.p AS x USING u WHERE x.id = u.id";
    let on_p0 = "DELETE FROM s.p AS x USING u WHERE x.id = u.id AND u.id = 99";
    // (ON DELETE, トリガ DDL, 文, Tx 内の監査行数)
    let cases: &[(&str, &str, &str, usize)] = &[
        (
            noact,
            "CREATE TRIGGER g AFTER DELETE ON s.tt FOR EACH ROW EXECUTE FUNCTION trg()",
            on_tt,
            1,
        ),
        (
            noact,
            "CREATE TRIGGER g BEFORE DELETE ON s.tt FOR EACH ROW EXECUTE FUNCTION trg()",
            "DELETE FROM s.tt AS x USING u WHERE x.id = u.id AND u.id = 99",
            0,
        ),
        (
            noact,
            "CREATE TRIGGER g AFTER DELETE ON s.tt FOR EACH STATEMENT EXECUTE FUNCTION trg()",
            "DELETE FROM s.tt AS x USING u WHERE x.id = u.id AND u.id = 99",
            1,
        ),
        (
            cascade,
            "CREATE TRIGGER g AFTER DELETE ON s.c FOR EACH ROW EXECUTE FUNCTION trg()",
            on_p,
            1,
        ),
        (
            setnull,
            "CREATE TRIGGER g AFTER UPDATE ON s.c FOR EACH ROW EXECUTE FUNCTION trg()",
            on_p,
            1,
        ),
        (
            cascade,
            "CREATE TRIGGER g AFTER DELETE ON s.c FOR EACH ROW EXECUTE FUNCTION trg()",
            on_p0,
            0,
        ),
        (
            noact,
            "CREATE TRIGGER g AFTER DELETE ON s.c FOR EACH ROW EXECUTE FUNCTION trg()",
            on_p0,
            0,
        ),
        (
            setnull,
            "CREATE TRIGGER g AFTER DELETE ON s.c FOR EACH ROW EXECUTE FUNCTION trg()",
            on_p0,
            0,
        ),
        (
            noact,
            "CREATE TRIGGER g AFTER UPDATE ON s.tt FOR EACH ROW EXECUTE FUNCTION trg()",
            on_tt,
            0,
        ),
        (
            noact,
            "CREATE TRIGGER g AFTER INSERT ON s.tt FOR EACH ROW EXECUTE FUNCTION trg()",
            on_tt,
            0,
        ),
    ];
    for (i, (action, trigger, sql, fired)) in cases.iter().enumerate() {
        let got = trigger_run(i, action, trigger, sql, false);
        let want = trigger_run(i, action, trigger, sql, true);
        assert_eq!(got, want, "{trigger} / {sql}: committed-DDL oracle");
        assert!(!got.0.starts_with("ERR"), "{trigger} / {sql}: {}", got.0);
        assert_eq!(got.1, *fired, "fired audit rows: {trigger} / {sql}");
        // ROLLBACK の後は何も残らない（監査行なし・親子表の行は初期のまま）。
        assert_eq!(
            (got.2, got.3, got.4),
            (0, 1, 1),
            "rolled back: {trigger} / {sql}"
        );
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
        // 拡張クエリ（Issue #3828）: 受理した形以外は、どの段で落ちても `0A000` で、書き込みは起きない。
        if sql.starts_with("DELETE ") {
            // 一時表は接続（セッション）に属するため、下ごしらえと同じセッションを使う。
            let _ = s.bind_resolution_tenant("alice");
            let mut txn = core.new_session_transaction();
            run_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
            run_ok(&core, "alice", &mut s, &mut txn, ddl);
            let r = parse(&core, &s, &txn, sql).and_then(|p| ext_exec(&core, &mut s, &mut txn, &p));
            let e = r.expect_err(label);
            assert_eq!(e.wire_code(), "0A000", "{label} (extended): {e}");
            if let Some(m) = message {
                assert_eq!(e.to_string(), *m, "{label} (extended)");
            }
            for needle in ["alice", "bob", "carol"] {
                assert!(!e.to_string().contains(needle), "{label} (extended): {e}");
            }
            let _ = run(&core, "alice", &mut s, &mut txn, "ROLLBACK");
            assert_eq!(
                count(&core, &mut s, "SELECT id FROM t"),
                3,
                "{label} (extended)"
            );
        }
    }
}

fn parse<'a>(
    core: &'a EngineCore,
    session: &SessionState,
    txn: &SessionTransaction<'a>,
    sql: &str,
) -> Result<Arc<PreparedSql>, SqlSurfaceError> {
    core.parse_sql_prepared_with_declared_in_txn(session, txn, sql, &[])
        .map(Arc::new)
}

/// 準備済み文を Describe(S) → Bind → Describe(P) → Execute の順に流す（Issue #3828）。どの段の失敗もそのまま返す。
fn ext_exec<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    prepared: &Arc<PreparedSql>,
) -> Result<SqlOutcome, SqlSurfaceError> {
    ext_exec_with(core, "alice", session, txn, prepared, &[])
}

fn ext_exec_with<'a>(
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

const EXT_SQL: &str = "DELETE FROM t USING u WHERE t.id = u.id";

/// DDL 済みの Tx（`ALTER TABLE` を積んだ）と `EXT_SQL` の準備済み文を作る。`parse_before_ddl` が真なら DDL の前に Parse する
/// （版が古くなる）。
fn ddl_tx_with_prepared<'a>(
    core: &'a EngineCore,
    parse_before_ddl: bool,
) -> (SessionState, SessionTransaction<'a>, Arc<PreparedSql>) {
    let mut s = ddl_session();
    assert!(s.bind_resolution_tenant("alice"));
    let mut txn = core.new_session_transaction();
    run_ok(core, "alice", &mut s, &mut txn, "BEGIN");
    let before = parse_before_ddl.then(|| parse(core, &s, &txn, EXT_SQL).expect("parse"));
    run_ok(core, "alice", &mut s, &mut txn, ADD_EXTRA);
    let prepared = before.unwrap_or_else(|| parse(core, &s, &txn, EXT_SQL).expect("parse"));
    (s, txn, prepared)
}

// Issue #3828: 拡張クエリ（Describe・Bind・Execute）も受理し、簡易クエリと同じ件数になる。
#[test]
fn extended_delete_using_matches_the_simple_query_after_ddl() {
    for parse_before_ddl in [false, true] {
        let (core, _g) = new_core(&format!("sql3735-ext-{parse_before_ddl}"));
        seed(&core);
        let (mut s, mut txn, prepared) = ddl_tx_with_prepared(&core, parse_before_ddl);
        core.describe_prepared_in_txn(&s, &txn, &prepared)
            .unwrap_or_else(|e| panic!("describe (parse_before_ddl={parse_before_ddl}): {e}"));
        let r = core
            .refresh_prepared_in_txn(&s, &txn, &prepared)
            .expect("refresh");
        let parsed = core.bind_refreshed_in_txn(&s, &txn, &r, &[]).expect("bind");
        core.describe_parsed_in_txn(&s, &txn, &parsed)
            .expect("bind describe");
        let e = core
            .execute_prepared_in_txn(&ctx("alice"), &mut s, &mut txn, &r, &parsed)
            .expect("execute");
        assert_eq!(affected(e), 2, "parse_before_ddl={parse_before_ddl}");
        run_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
    }
    // 同じ Tx の簡易クエリも同じ件数。
    let (core, _g) = new_core("sql3735-ext-simple");
    seed(&core);
    let (mut s, mut txn, _p) = ddl_tx_with_prepared(&core, false);
    let o = run_ok(&core, "alice", &mut s, &mut txn, EXT_SQL);
    assert_eq!(affected(o), 2);
}

// Issue #3828: 未束縛の portal の Execute は受理し、DDL の前に Parse した文を Bind し直さず Execute する形は
// 版の食い違いで固定文言の `0A000` のまま（Bind 済み portal の拒否は #3822 の決定）。
// intentional: docs/design/explicit-transaction.md
#[test]
fn extended_execute_gate_accepts_delete_using_and_keeps_the_version_check() {
    for parse_before_ddl in [false, true] {
        let (core, _g) = new_core(&format!("sql3735-ext-exec-{parse_before_ddl}"));
        seed(&core);
        let (mut s, mut txn, prepared) = ddl_tx_with_prepared(&core, parse_before_ddl);
        let direct = core.execute_prepared_in_txn(
            &ctx("alice"),
            &mut s,
            &mut txn,
            &prepared,
            prepared.parsed_if_unparameterized().expect("no params"),
        );
        if parse_before_ddl {
            let d = show(direct);
            assert!(d.starts_with("ERR 0A000:"), "{d}");
            let _ = run(&core, "alice", &mut s, &mut txn, "ROLLBACK");
            let mut a = ddl_session();
            assert_eq!(count(&core, &mut a, READ_T), 3);
        } else {
            assert_eq!(affected(direct.expect("accepted")), 2);
            run_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
        }
    }
}

// 拡張クエリの行列: 簡易クエリ・オラクル（DDL を先に確定させた世界）と結果・タグ・SQLSTATE・文言・事後の状態が一致する。
// 例外: DDL の前に Parse した `RETURNING` つきの文のうち、Parse 時に結果列を導けなかったものは、比較の基準が無いため
// Bind の再解決が固定文言の `0A000`（再 Prepare を促す）になる（fail-closed。`RETURNING` 無しは受理）。
// intentional: docs/design/explicit-transaction.md
#[test]
fn extended_delete_using_after_ddl_matches_the_committed_ddl_oracle() {
    let mut conservative = 0;
    for case in CASES {
        let oracle = observe(case, true);
        for parse_before_ddl in [false, true] {
            let world = observe_with(case, false, Some(parse_before_ddl));
            let first = &world[case.pre.len()];
            if parse_before_ddl
                && case.stmts[0].contains("RETURNING")
                && first
                    .starts_with("ERR 0A000: feature not supported: cached plan must not change")
            {
                conservative += 1;
                continue;
            }
            // 拡張クエリの Parse・Describe・Bind の失敗はエンジン API では Tx を失敗にしない（wire 層が Sync まで扱う）ため、
            // 失敗した文は結果だけを比べ、以降は比べない。
            let upto = if first.starts_with("ERR") {
                case.pre.len() + 1
            } else {
                world.len()
            };
            assert_eq!(
                world.get(..upto),
                oracle.get(..upto),
                "{} (parse_before_ddl={parse_before_ddl})",
                case.label
            );
        }
    }
    // 例外が広がらないこと（上限を超えたら理由を調べる）。
    assert!(conservative <= 3, "conservative={conservative}");
}

// `$n` つきの拡張クエリ（テキスト形式の Bind 値）。
#[test]
fn extended_delete_using_with_params_after_ddl() {
    let (core, _g) = new_core("sql3735-ext-params");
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
        "DELETE FROM t USING u WHERE t.id = u.id AND u.id = $1 AND t.extra IS NULL RETURNING t.id, t.extra",
    )
    .expect("parse");
    let o = ext_exec_with(
        &core,
        "alice",
        &mut s,
        &mut txn,
        &prepared,
        &[Some(b"2".to_vec())],
    )
    .expect("extended with params");
    match o {
        SqlOutcome::Returning(r) => {
            assert_eq!(r.rows_affected, 1);
            let dump = format!("{:?}", r.result.rows);
            assert!(dump.contains('2'), "{dump}");
        }
        other => panic!("{other:?}"),
    }
    run_ok(&core, "alice", &mut s, &mut txn, "COMMIT");
    let mut a = ddl_session();
    assert_eq!(count(&core, &mut a, READ_T), 2);
    assert_eq!(
        count(&core, &mut a, "SELECT id FROM t WHERE id = 2"),
        0,
        "the deleted row is gone after COMMIT"
    );
}

/// トリガのある表への拡張クエリ（Parse → Describe(S) → Bind → Describe(P) → Execute）の観測: (Describe の列, Execute の結果,
/// Tx 内の監査行数, ROLLBACK の後の監査行数・親・対象表の行数)。`committed_ddl` が真なら DDL を先に確定させた比較対象の世界。
fn ext_trigger_run(
    i: usize,
    action: &str,
    trigger: &str,
    sql: &str,
    committed_ddl: bool,
    parse_before_ddl: bool,
) -> (String, String, usize, (usize, usize, usize)) {
    let (core, _g) = new_core(&format!(
        "sql3735-ext-trg-{i}-{committed_ddl}-{parse_before_ddl}"
    ));
    seed(&core);
    trigger_world(&core, action, trigger);
    let mut s = ddl_session();
    assert!(s.bind_resolution_tenant("alice"));
    if committed_ddl {
        auto_ok(&core, "alice", &mut s, ADD_EXTRA);
    }
    let mut txn = core.new_session_transaction();
    run_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    let before = parse_before_ddl.then(|| parse(&core, &s, &txn, sql).expect("parse"));
    if !committed_ddl {
        run_ok(&core, "alice", &mut s, &mut txn, ADD_EXTRA);
    }
    let prepared = before.unwrap_or_else(|| parse(&core, &s, &txn, sql).expect("parse"));
    let described = format!(
        "{:?}",
        core.describe_prepared_in_txn(&s, &txn, &prepared)
            .expect("describe")
    );
    let r = core
        .refresh_prepared_in_txn(&s, &txn, &prepared)
        .expect("refresh");
    let parsed = core.bind_refreshed_in_txn(&s, &txn, &r, &[]).expect("bind");
    core.describe_parsed_in_txn(&s, &txn, &parsed)
        .expect("bind describe");
    let e = show(core.execute_prepared_in_txn(&ctx("alice"), &mut s, &mut txn, &r, &parsed));
    let in_tx = if txn.status() == TransactionStatus::Failed {
        0
    } else {
        count_in_tx(&core, &mut s, &mut txn, "SELECT n FROM audit")
    };
    run_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
    let after = (
        count(&core, &mut s, "SELECT n FROM audit"),
        count(&core, &mut s, "SELECT id FROM s.p"),
        count(&core, &mut s, "SELECT id FROM s.tt"),
    );
    (described, e, in_tx, after)
}

/// トリガのある表（参照アクションで波及する子表を含む）への拡張クエリは、Parse が DDL の前でも後でも、比較対象の世界と
/// Describe の列・Execute の結果・発火件数が一致する（Issue #3980）。`RETURNING` なしは発火し、`RETURNING` 付きは DDL の有無によらない
/// 既存の拒否（結合形の `RETURNING` は通過証を持たない）が比較対象と同じ文言で残る。
// intentional: docs/design/trigger-execution-model.md
#[test]
fn extended_delete_using_on_a_table_with_triggers_matches_the_oracle() {
    let tt_trg = "CREATE TRIGGER g AFTER DELETE ON s.tt FOR EACH ROW EXECUTE FUNCTION trg()";
    let cascade_trg = "CREATE TRIGGER g AFTER DELETE ON s.c FOR EACH ROW EXECUTE FUNCTION trg()";
    let setnull_trg = "CREATE TRIGGER g AFTER UPDATE ON s.c FOR EACH ROW EXECUTE FUNCTION trg()";
    // (ON DELETE, トリガ DDL, 文, Tx 内の監査行数、または比較対象でも拒否される形の文言)
    let cases: &[(&str, &str, &str, Result<usize, &str>)] = &[
        (
            "",
            tt_trg,
            "DELETE FROM s.tt AS x USING u WHERE x.id = u.id",
            Ok(1),
        ),
        (
            "ON DELETE CASCADE",
            cascade_trg,
            "DELETE FROM s.p AS x USING u WHERE x.id = u.id",
            Ok(1),
        ),
        (
            "ON DELETE SET NULL",
            setnull_trg,
            "DELETE FROM s.p AS x USING u WHERE x.id = u.id",
            Ok(1),
        ),
        (
            "",
            tt_trg,
            "DELETE FROM s.tt AS x USING u WHERE x.id = u.id RETURNING x.id",
            Err("triggers are not supported for this write path"),
        ),
        (
            "ON DELETE CASCADE",
            cascade_trg,
            "DELETE FROM s.p AS x USING u WHERE x.id = u.id RETURNING x.id",
            Err("triggers on tables affected by referential actions are not supported"),
        ),
    ];
    for (i, (action, trigger, sql, fired)) in cases.iter().enumerate() {
        let want = ext_trigger_run(i, action, trigger, sql, true, false);
        for parse_before_ddl in [false, true] {
            let got = ext_trigger_run(i, action, trigger, sql, false, parse_before_ddl);
            assert_eq!(
                got, want,
                "{trigger} / {sql}: parse_before_ddl={parse_before_ddl}"
            );
            match fired {
                Ok(n) => {
                    assert!(!got.1.starts_with("ERR"), "{trigger} / {sql}: {}", got.1);
                    assert_eq!(got.2, *n, "fired audit rows: {trigger} / {sql}");
                }
                Err(msg) => {
                    assert_eq!(
                        got.1,
                        format!("ERR 0A000: feature not supported: {msg}"),
                        "{trigger} / {sql}"
                    );
                }
            }
            // ROLLBACK の後は何も残らない。
            assert_eq!(got.3, (0, 1, 1), "{trigger} / {sql}");
        }
    }
}

// COMMIT・ROLLBACK・ROLLBACK TO の後の状態（拡張クエリで削除した場合）。
#[test]
fn extended_delete_using_respects_commit_rollback_and_savepoint() {
    // ROLLBACK: DDL も削除も残らない。
    let (core, _g) = new_core("sql3735-ext-rb");
    seed(&core);
    let (mut s, mut txn, prepared) = ddl_tx_with_prepared(&core, false);
    ext_exec(&core, &mut s, &mut txn, &prepared).expect("extended");
    run_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
    let mut a = ddl_session();
    assert_eq!(count(&core, &mut a, READ_T), 3);
    // COMMIT: 削除が公開される。
    let (core, _g) = new_core("sql3735-ext-commit");
    seed(&core);
    let (mut s, mut txn, prepared) = ddl_tx_with_prepared(&core, false);
    ext_exec(&core, &mut s, &mut txn, &prepared).expect("extended");
    run_ok(&core, "alice", &mut s, &mut txn, "COMMIT");
    let mut a = ddl_session();
    assert_eq!(count(&core, &mut a, READ_T), 1);
    // ROLLBACK TO: savepoint 以降の DDL と削除が消え、Tx は継続できる。
    let (core, _g) = new_core("sql3735-ext-sp");
    seed(&core);
    let mut s = ddl_session();
    assert!(s.bind_resolution_tenant("alice"));
    let mut txn = core.new_session_transaction();
    run_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    run_ok(&core, "alice", &mut s, &mut txn, "SAVEPOINT sp");
    run_ok(&core, "alice", &mut s, &mut txn, ADD_EXTRA);
    let p = parse(&core, &s, &txn, EXT_SQL).expect("parse");
    ext_exec(&core, &mut s, &mut txn, &p).expect("extended");
    run_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK TO sp");
    let e = show(run(&core, "alice", &mut s, &mut txn, "SELECT extra FROM t"));
    assert!(e.starts_with("ERR 42703:"), "{e}");
    run_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
    assert_eq!(count(&core, &mut s, "SELECT id FROM t"), 3);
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
// Issue #3828: 拡張クエリの各段（Parse・Describe・Bind・Execute）の結果・文言は、bob・carol の行・SCHEMA・表の有無に依らない。
#[test]
fn three_tenants_extended_delete_using_is_existence_independent() {
    let stmts = [
        "DELETE FROM t USING u WHERE t.id = u.id RETURNING t.id, u.body",
        "DELETE FROM bob_only USING u WHERE bob_only.id = u.id",
        "DELETE FROM t USING bob_only WHERE t.id = bob_only.id",
        "DELETE FROM nope USING u WHERE nope.id = u.id",
        "DELETE FROM bs.secret USING u WHERE bs.secret.id = u.id",
    ];
    let mut worlds: Vec<Vec<String>> = Vec::new();
    for with_others in [false, true] {
        let (core, _g) = new_core(&format!("sql3735-ext-tenants-{with_others}"));
        seed(&core);
        let mut owner = ddl_session();
        auto_ok(
            &core,
            "alice",
            &mut owner,
            "CREATE TABLE bob_only (id BIGINT PRIMARY KEY)",
        );
        if with_others {
            for tenant in ["bob", "carol"] {
                let mut b = ddl_session();
                for sql in [
                    "INSERT INTO t (id, body) VALUES (1, 'x') USING OPERATION_ID 'o-t1'",
                    "INSERT INTO u (id, body) VALUES (1, 'secret-u') USING OPERATION_ID 'o-u1'",
                    "INSERT INTO bob_only (id) VALUES (1) USING OPERATION_ID 'o-b1'",
                ] {
                    auto_ok(&core, tenant, &mut b, sql);
                }
            }
            let mut b = ddl_session();
            for sql in [
                "CREATE SCHEMA bs",
                "CREATE TABLE bs.secret (id BIGINT PRIMARY KEY)",
            ] {
                auto_ok(&core, "bob", &mut b, sql);
            }
        }
        let mut out = Vec::new();
        for sql in stmts {
            let mut s = ddl_session();
            assert!(s.bind_resolution_tenant("alice"));
            let mut txn = core.new_session_transaction();
            run_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
            run_ok(&core, "alice", &mut s, &mut txn, ADD_EXTRA);
            let r = show(
                parse(&core, &s, &txn, sql).and_then(|p| ext_exec(&core, &mut s, &mut txn, &p)),
            );
            // 自分が送った識別子のエコー（例: `schema does not exist: bs`）は許容する。送っていない他テナント固有の語だけを禁止する。
            for needle in ["bob", "carol", "secret", "bs"] {
                if sql.contains(needle) {
                    continue;
                }
                assert!(!r.contains(needle), "{sql}: {r}");
            }
            out.push(r);
            let _ = run(&core, "alice", &mut s, &mut txn, "ROLLBACK");
        }
        // 他テナントの行は不変。
        if with_others {
            for tenant in ["bob", "carol"] {
                let mut b = ddl_session();
                for table in ["t", "u", "bob_only"] {
                    let n = count_for(&core, tenant, &mut b, &format!("SELECT id FROM {table}"));
                    assert_eq!(n, 1, "{tenant}.{table}");
                }
            }
        }
        worlds.push(out);
    }
    assert_eq!(worlds[0], worlds[1]);
    // 絶対値: 自分の表の削除は alice の 2 行だけ。
    assert!(
        worlds[0][0].contains("rows_affected: 2"),
        "{}",
        worlds[0][0]
    );
    assert!(worlds[0][3].starts_with("ERR 42P01"), "{}", worlds[0][3]);
}

fn count_for(core: &EngineCore, tenant: &str, s: &mut SessionState, sql: &str) -> usize {
    match core
        .execute_sql_in_session(&ctx(tenant), s, sql)
        .unwrap_or_else(|e| panic!("{sql}: {e:?}"))
    {
        SqlOutcome::Query(q) => q.rows.len(),
        other => panic!("{sql}: {other:?}"),
    }
}
