//! DDL を積んだ明示 Tx の `UPDATE ... FROM`（対象表・FROM 側とも実表の簡易クエリ）の結合テスト
//! （Issue #3718。SQL-80 のポインタ。設計記録: `docs/design/explicit-transaction.md` の #3718 の実装記録）。
//!
//! 束縛（スキーマの引き当て）・source の照合・走査・書き込みはすべて共有 write txn を読む。オラクルは
//! 「同じ DDL を自動コミットで先に確定させた世界の、DDL なしの Tx」で、結果・コマンドタグ・SQLSTATE・文言・
//! 事後の状態が一致することを固定する。拡張クエリ（Describe・Bind・Execute）も Issue #3827 で受理する。残る拒否（ビュー・removed・SCHEMA・
//! guarded・EXPLAIN）は固定文言の `0A000` のままで、各テストに受け皿を `tracked:` で付ける。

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
        SqlOutcome::Update(u) => u.rows_affected,
        SqlOutcome::Returning(r) => r.rows_affected,
        other => panic!("expected a DML outcome, got {other:?}"),
    }
}

/// 表 `t`・`u`・`x`・SEQUENCE `q` と行の下ごしらえ（alice。自動コミット）。
fn seed(core: &EngineCore) {
    let mut s = ddl_session();
    for sql in [
        "CREATE TABLE t (id BIGINT PRIMARY KEY, body TEXT)",
        "CREATE TABLE u (id BIGINT PRIMARY KEY, body TEXT)",
        "CREATE TABLE x (id BIGINT PRIMARY KEY)",
        "CREATE SEQUENCE q",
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
/// （Issue #3827。`parse_before_ddl` が真なら DDL の前に Parse する。Parse が通らなければ DDL の後に Parse する）。
fn observe_with(case: &Case, committed_ddl: bool, extended: Option<bool>) -> Vec<String> {
    let tag = extended.map_or("s".to_string(), |b| format!("e{b}"));
    let (core, _guard) = new_core(&format!("sql3718-{}-{committed_ddl}-{tag}", case.label));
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
    // 文が失敗した Tx は `Failed` で、COMMIT は DDL ごと取り消す（オラクルの世界は DDL を先に確定済みで取り消されない）。
    // 以降の比較は意味を持たないため、Tx 内の結果だけで打ち切る。
    if out.iter().any(|r| r.starts_with("ERR")) {
        return out;
    }
    out.push(show(run(&core, "alice", &mut session, &mut txn, "COMMIT")));
    for sql in case.reads {
        out.push(auto(&core, "alice", &mut session, sql));
    }
    // 同じ文の再送（`USING OPERATION_ID` つきなら台帳が `23505` を返す。なければ同じ更新がもう一度当たる）。
    out.push(auto(&core, "alice", &mut session, case.stmts[0]));
    out
}

const READ_T: &str = "SELECT id, body FROM t ORDER BY id";

const CASES: &[Case] = &[
    Case {
        label: "added-column-set",
        ddl: "ALTER TABLE t ADD COLUMN extra TEXT",
        pre: &[],
        stmts: &["UPDATE t SET extra = u.body FROM u WHERE t.id = u.id"],
        reads: &["SELECT id, extra FROM t ORDER BY id"],
        expect: None,
    },
    Case {
        label: "added-column-returning",
        ddl: "ALTER TABLE t ADD COLUMN extra TEXT",
        pre: &[],
        stmts: &[
            "UPDATE t SET extra = u.body FROM u WHERE t.id = u.id RETURNING t.id, t.extra, u.body",
        ],
        reads: &["SELECT id, extra FROM t ORDER BY id"],
        expect: None,
    },
    Case {
        label: "added-column-where",
        ddl: "ALTER TABLE t ADD COLUMN extra TEXT",
        pre: &[],
        stmts: &["UPDATE t SET body = 'z' FROM u WHERE t.id = u.id AND t.extra IS NULL"],
        reads: &[READ_T],
        expect: None,
    },
    Case {
        label: "added-column-on-from-side",
        ddl: "ALTER TABLE u ADD COLUMN tag TEXT",
        pre: &["UPDATE u SET tag = 'tg' WHERE id = 1"],
        stmts: &["UPDATE t SET body = u.tag FROM u WHERE t.id = u.id AND u.tag IS NOT NULL"],
        reads: &[READ_T],
        expect: None,
    },
    Case {
        label: "new-table-as-target",
        ddl: "CREATE TABLE n (id BIGINT PRIMARY KEY, body TEXT)",
        pre: &["INSERT INTO n (id, body) VALUES (1, 'nb') USING OPERATION_ID 'pre-n1'"],
        stmts: &["UPDATE n SET body = u.body FROM u WHERE n.id = u.id RETURNING n.id, n.body"],
        reads: &["SELECT id, body FROM n ORDER BY id"],
        expect: None,
    },
    Case {
        label: "new-table-as-source",
        ddl: "CREATE TABLE n (id BIGINT PRIMARY KEY, body TEXT)",
        pre: &["INSERT INTO n (id, body) VALUES (2, 'nb') USING OPERATION_ID 'pre-n2'"],
        stmts: &["UPDATE t SET body = n.body FROM n WHERE t.id = n.id"],
        reads: &[READ_T],
        expect: None,
    },
    Case {
        label: "new-table-join-in-from",
        ddl: "CREATE TABLE n (id BIGINT PRIMARY KEY, body TEXT)",
        pre: &["INSERT INTO n (id, body) VALUES (1, 'nb') USING OPERATION_ID 'pre-n3'"],
        stmts: &["UPDATE t SET body = n.body FROM n JOIN u ON n.id = u.id WHERE t.id = n.id"],
        reads: &[READ_T],
        expect: None,
    },
    Case {
        label: "self-join",
        ddl: "ALTER TABLE t ADD COLUMN extra TEXT",
        pre: &[],
        stmts: &["UPDATE t SET body = o.body FROM t AS o WHERE t.id = o.id AND o.id = 1"],
        reads: &[READ_T],
        expect: None,
    },
    Case {
        label: "zero-rows",
        ddl: "ALTER TABLE t ADD COLUMN extra TEXT",
        pre: &[],
        stmts: &["UPDATE t SET extra = u.body FROM u WHERE t.id = u.id AND u.id = 99"],
        reads: &["SELECT id, extra FROM t ORDER BY id"],
        expect: None,
    },
    Case {
        label: "operation-id",
        ddl: "ALTER TABLE t ADD COLUMN extra TEXT",
        pre: &[],
        stmts: &[
            "UPDATE t SET extra = u.body FROM u WHERE t.id = u.id USING OPERATION_ID 'op-uf-1'",
        ],
        reads: &["SELECT id, extra FROM t ORDER BY id"],
        expect: None,
    },
    Case {
        label: "after-create-index",
        ddl: "CREATE INDEX t_body_i ON t (body)",
        pre: &[],
        stmts: &["UPDATE t SET body = u.body FROM u WHERE t.id = u.id"],
        reads: &[READ_T],
        expect: None,
    },
    Case {
        label: "after-drop-unrelated-table",
        ddl: "DROP TABLE x",
        pre: &[],
        stmts: &["UPDATE t SET body = u.body FROM u WHERE t.id = u.id"],
        reads: &[READ_T],
        expect: None,
    },
    Case {
        label: "after-drop-source-table",
        ddl: "DROP TABLE u",
        pre: &[],
        stmts: &["UPDATE t SET body = u.body FROM u WHERE t.id = u.id"],
        reads: &[READ_T],
        expect: Some("42P01"),
    },
    Case {
        label: "after-drop-target-table",
        ddl: "DROP TABLE t",
        pre: &[],
        stmts: &["UPDATE t SET body = u.body FROM u WHERE t.id = u.id"],
        reads: &[],
        expect: Some("42P01"),
    },
    Case {
        label: "type-mismatch-on-added-column",
        ddl: "ALTER TABLE t ADD COLUMN extra BIGINT",
        pre: &[],
        stmts: &["UPDATE t SET extra = u.body FROM u WHERE t.id = u.id"],
        reads: &["SELECT id, extra FROM t ORDER BY id"],
        expect: Some("42804"),
    },
    Case {
        label: "unknown-column",
        ddl: "ALTER TABLE t ADD COLUMN extra TEXT",
        pre: &[],
        stmts: &["UPDATE t SET extra2 = u.body FROM u WHERE t.id = u.id"],
        reads: &[],
        expect: Some("42703"),
    },
];

// 受理の行列: 結果・タグ・SQLSTATE・文言・事後の状態がオラクルと一致する。
#[test]
fn update_from_after_ddl_matches_the_committed_ddl_oracle() {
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

// 同じ Tx 内での `USING OPERATION_ID` の再利用の拒否は、オラクルと同じ SQLSTATE・文言になる。COMMIT 後の再送は
// `update_from_after_ddl_matches_the_committed_ddl_oracle`（`operation-id`）が `23505` で固定する。
#[test]
fn operation_id_reuse_in_the_same_txn_matches_the_oracle() {
    let case = Case {
        label: "operation-id-reuse",
        ddl: "ALTER TABLE t ADD COLUMN extra TEXT",
        pre: &[],
        stmts: &[
            "UPDATE t SET extra = u.body FROM u WHERE t.id = u.id USING OPERATION_ID 'op-uf-2'",
            "UPDATE t SET extra = u.body FROM u WHERE t.id = u.id USING OPERATION_ID 'op-uf-2'",
        ],
        reads: &[],
        expect: None,
    };
    let oracle = observe(&case, true);
    let world = observe(&case, false);
    // Tx 内の 2 文（受理・再利用の拒否）だけを比べる（失敗した Tx の COMMIT は DDL を取り消すため以降は世界で異なる）。
    assert_eq!(world[..2], oracle[..2]);
    assert!(!world[0].starts_with("ERR"), "{}", world[0]);
    assert!(world[1].starts_with("ERR"), "{}", world[1]);
}

// 受理される形は、実際に行を更新する（0 件の一致で素通りしていない）。
#[test]
fn accepted_update_from_changes_the_expected_rows() {
    let (core, _g) = new_core("sql3718-effect");
    seed(&core);
    let mut s = ddl_session();
    let mut txn = core.new_session_transaction();
    run_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    run_ok(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "ALTER TABLE t ADD COLUMN extra TEXT",
    );
    let o = run_ok(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "UPDATE t SET extra = u.body FROM u WHERE t.id = u.id",
    );
    assert_eq!(affected(o), 2);
    let o = run_ok(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "UPDATE t SET extra = t.extra || '!' FROM u WHERE t.id = u.id RETURNING t.id, t.extra",
    );
    match o {
        SqlOutcome::Returning(r) => {
            assert_eq!(r.rows_affected, 2);
            let dump = format!("{:?}", r.result.rows);
            assert!(dump.contains("ua!") && dump.contains("ub!"), "{dump}");
        }
        other => panic!("{other:?}"),
    }
    run_ok(&core, "alice", &mut s, &mut txn, "COMMIT");
    let dump = auto(
        &core,
        "alice",
        &mut s,
        "SELECT id, extra FROM t ORDER BY id",
    );
    assert!(dump.contains("ua!") && dump.contains("ub!"), "{dump}");
}

// COMMIT で反映し、ROLLBACK では行の変更・作った表・足した列がすべて消える。
#[test]
fn rollback_leaves_nothing_and_commit_publishes_everything() {
    let (core, _g) = new_core("sql3718-boundary");
    seed(&core);
    let mut s = ddl_session();
    let mut txn = core.new_session_transaction();
    run_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    for sql in [
        "ALTER TABLE t ADD COLUMN extra TEXT",
        "CREATE TABLE n (id BIGINT PRIMARY KEY, body TEXT)",
        "INSERT INTO n (id, body) VALUES (1, 'nb') USING OPERATION_ID 'rb-n1'",
        "UPDATE t SET extra = u.body FROM u WHERE t.id = u.id",
        "UPDATE n SET body = u.body FROM u WHERE n.id = u.id",
        "ROLLBACK",
    ] {
        run_ok(&core, "alice", &mut s, &mut txn, sql);
    }
    assert!(auto(&core, "alice", &mut s, "SELECT extra FROM t").starts_with("ERR 42703"));
    assert!(auto(&core, "alice", &mut s, "SELECT id FROM n").starts_with("ERR 42P01"));
    let dump = auto(&core, "alice", &mut s, READ_T);
    assert!(!dump.contains("ua") && !dump.contains("ub"), "{dump}");
    // 世代を再利用させても、取り消した列の型（TEXT）が古いスキーマとして残らない。
    auto_ok(
        &core,
        "alice",
        &mut s,
        "ALTER TABLE t ADD COLUMN extra BIGINT",
    );
    let o = {
        let mut txn = core.new_session_transaction();
        run_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
        let o = run_ok(
            &core,
            "alice",
            &mut s,
            &mut txn,
            "UPDATE t SET extra = u.id FROM u WHERE t.id = u.id",
        );
        run_ok(&core, "alice", &mut s, &mut txn, "COMMIT");
        o
    };
    assert_eq!(affected(o), 2);
    // 他テナントの読み取りにも、取り消した列・値は出ない。
    for tenant in ["bob", "carol"] {
        let mut other = ddl_session();
        let dump = auto(&core, tenant, &mut other, "SELECT id, extra FROM t");
        assert!(
            !dump.contains("ua") && !dump.contains("ub"),
            "{tenant}: {dump}"
        );
    }
}

// SAVEPOINT: DDL の前への ROLLBACK TO は DDL も更新も消し、DDL の後への ROLLBACK TO は更新だけを消す。
#[test]
fn rollback_to_savepoint_around_ddl_and_update_from() {
    let (core, _g) = new_core("sql3718-savepoint");
    seed(&core);
    let mut s = ddl_session();
    let mut txn = core.new_session_transaction();
    run_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    run_ok(&core, "alice", &mut s, &mut txn, "SAVEPOINT s0");
    run_ok(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "ALTER TABLE t ADD COLUMN extra TEXT",
    );
    assert_eq!(
        affected(run_ok(
            &core,
            "alice",
            &mut s,
            &mut txn,
            "UPDATE t SET extra = u.body FROM u WHERE t.id = u.id"
        )),
        2
    );
    run_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK TO s0");
    // DDL ごと消えた（列が無い）。
    let err = show(run(&core, "alice", &mut s, &mut txn, "SELECT extra FROM t"));
    assert!(err.starts_with("ERR 42703"), "{err}");
    run_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK TO s0");
    // 積み直しても更新できる。
    run_ok(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "ALTER TABLE t ADD COLUMN extra TEXT",
    );
    run_ok(&core, "alice", &mut s, &mut txn, "SAVEPOINT s1");
    assert_eq!(
        affected(run_ok(
            &core,
            "alice",
            &mut s,
            &mut txn,
            "UPDATE t SET extra = u.body FROM u WHERE t.id = u.id"
        )),
        2
    );
    run_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK TO s1");
    // DDL は残り、更新だけが消えた。
    let dump = show(run(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "SELECT id, extra FROM t ORDER BY id",
    ));
    assert!(!dump.starts_with("ERR") && !dump.contains("ua"), "{dump}");
    assert_eq!(
        affected(run_ok(
            &core,
            "alice",
            &mut s,
            &mut txn,
            "UPDATE t SET extra = u.body FROM u WHERE t.id = u.id"
        )),
        2
    );
    run_ok(&core, "alice", &mut s, &mut txn, "COMMIT");
    let dump = auto(
        &core,
        "alice",
        &mut s,
        "SELECT id, extra FROM t ORDER BY id",
    );
    assert!(dump.contains("ua") && dump.contains("ub"), "{dump}");
}

/// 行数を返す（自動コミットの読み取り）。
fn count(core: &EngineCore, s: &mut SessionState, sql: &str) -> usize {
    match core
        .execute_sql_in_session(&ctx("alice"), s, sql)
        .unwrap_or_else(|e| panic!("{sql}: {e:?}"))
    {
        SqlOutcome::Query(q) => q.rows.len(),
        other => panic!("{sql}: {other:?}"),
    }
}

/// 拒否された文の Tx の後始末: `Failed` になり、ROLLBACK すると確定済みの状態が変わらず、トリガも発火していない。
fn assert_failed_and_clean<'a>(
    core: &'a EngineCore,
    s: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
) {
    assert_eq!(txn.status(), TransactionStatus::Failed);
    run_ok(core, "alice", s, txn, "ROLLBACK");
    let dump = auto(core, "alice", s, "SELECT id, body FROM s.tt ORDER BY id");
    assert!(dump.contains("orig") && !dump.contains("ua"), "{dump}");
    let dump = auto(core, "alice", s, "SELECT id, v FROM s.p ORDER BY id");
    assert!(dump.contains("pv") && !dump.contains("ua"), "{dump}");
    assert_eq!(count(core, s, "SELECT n FROM audit"), 0, "no trigger fired");
}

/// トリガの世界: SCHEMA `s` 配下の表 `tt`・親子 `p`/`c`（`ON UPDATE CASCADE`）と、`audit` へ 1 行入れるトリガ関数
/// `trg()`。トリガ DDL を自動コミットで確定させる（共有の公開表にはトリガを付けられないため SCHEMA 配下を使う）。
fn trigger_world(core: &EngineCore, trigger_ddl: &str) {
    let mut s = ddl_session();
    for sql in [
        "CREATE SCHEMA s",
        "CREATE TABLE audit (n INTEGER)",
        "CREATE TABLE s.tt (id BIGINT PRIMARY KEY, body TEXT)",
        "CREATE TABLE s.p (id BIGINT PRIMARY KEY, v TEXT)",
        "CREATE TABLE s.c (id BIGINT PRIMARY KEY, pid BIGINT REFERENCES s.p ON UPDATE CASCADE)",
        "INSERT INTO s.tt (id, body) VALUES (1, 'orig') USING OPERATION_ID 'seed-tt1'",
        "INSERT INTO s.p (id, v) VALUES (1, 'pv') USING OPERATION_ID 'seed-p1'",
        "INSERT INTO s.c (id, pid) VALUES (1, 1) USING OPERATION_ID 'seed-c1'",
        "CREATE FUNCTION trg() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO audit (n) VALUES (1); RETURN NULL; END $$",
        trigger_ddl,
    ] {
        auto_ok(core, "alice", &mut s, sql);
    }
}

/// 比較対象の世界（同じ DDL を自動コミットで先に確定させた世界の、DDL なしの Tx）で文を流した結果（`show` 形式）。
fn oracle_result(trigger: &str, sql: &str, label: &str) -> String {
    let (core, _g) = new_core(&format!("sql3718-oracle-{label}"));
    seed(&core);
    trigger_world(&core, trigger);
    let mut s = ddl_session();
    auto_ok(
        &core,
        "alice",
        &mut s,
        "ALTER TABLE t ADD COLUMN extra TEXT",
    );
    let mut txn = core.new_session_transaction();
    run_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    show(run(&core, "alice", &mut s, &mut txn, sql))
}

// 対象表・外部キーの ON UPDATE CASCADE で波及する子表の行トリガは、0 件でも DDL 済みの Tx で受理され
// （Issue #3979 で事前拒否を外した）、比較対象の世界と同じ結果になる。
#[test]
fn update_row_triggers_fire_like_the_committed_ddl_oracle() {
    let cases: &[(&str, &str)] = &[
        (
            "CREATE TRIGGER g AFTER UPDATE ON s.tt FOR EACH ROW EXECUTE FUNCTION trg()",
            "UPDATE s.tt AS x SET body = u.body FROM u WHERE x.id = u.id",
        ),
        (
            "CREATE TRIGGER g BEFORE UPDATE ON s.tt FOR EACH ROW EXECUTE FUNCTION trg()",
            "UPDATE s.tt AS x SET body = u.body FROM u WHERE x.id = u.id AND u.id = 99",
        ),
        (
            "CREATE TRIGGER g AFTER UPDATE ON s.c FOR EACH ROW EXECUTE FUNCTION trg()",
            "UPDATE s.p AS x SET v = u.body FROM u WHERE x.id = u.id AND u.id = 99",
        ),
    ];
    for (i, (trigger, sql)) in cases.iter().enumerate() {
        let (core, _g) = new_core(&format!("sql3718-trg-{i}"));
        seed(&core);
        trigger_world(&core, trigger);
        let mut s = ddl_session();
        let mut txn = core.new_session_transaction();
        run_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
        run_ok(
            &core,
            "alice",
            &mut s,
            &mut txn,
            "ALTER TABLE t ADD COLUMN extra TEXT",
        );
        let got = show(run(&core, "alice", &mut s, &mut txn, sql));
        assert!(!got.starts_with("ERR"), "{trigger} / {sql}: {got}");
        assert_eq!(
            got,
            oracle_result(trigger, sql, &i.to_string()),
            "{trigger} / {sql}"
        );
        assert_eq!(txn.status(), TransactionStatus::InTransaction);
    }
}

// 結合形 UPDATE の文トリガは、DDL の有無によらず同じ文言の `0A000` で拒否される（0 件でも。比較対象の世界と一致）。
// Tx は `Failed` になり、部分適用を残さない。
// intentional: docs/design/trigger-statement-truncate.md
#[test]
fn update_statement_triggers_reject_like_the_committed_ddl_oracle() {
    let trigger = "CREATE TRIGGER g AFTER UPDATE ON s.tt FOR EACH STATEMENT EXECUTE FUNCTION trg()";
    let sql = "UPDATE s.tt AS x SET body = u.body FROM u WHERE x.id = u.id AND u.id = 99";
    let (core, _g) = new_core("sql3718-trg-stmt");
    seed(&core);
    trigger_world(&core, trigger);
    let mut s = ddl_session();
    let mut txn = core.new_session_transaction();
    run_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    run_ok(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "ALTER TABLE t ADD COLUMN extra TEXT",
    );
    let got = show(run(&core, "alice", &mut s, &mut txn, sql));
    assert_eq!(
        got,
        "ERR 0A000: feature not supported: statement-level triggers are not supported for this write path"
    );
    assert_eq!(got, oracle_result(trigger, sql, "stmt"));
    assert_failed_and_clean(&core, &mut s, &mut txn);
}

#[test]
fn triggers_for_other_events_do_not_block_update_from() {
    for (i, trigger) in [
        "CREATE TRIGGER g AFTER INSERT ON s.tt FOR EACH ROW EXECUTE FUNCTION trg()",
        "CREATE TRIGGER g AFTER DELETE ON s.tt FOR EACH ROW EXECUTE FUNCTION trg()",
    ]
    .iter()
    .enumerate()
    {
        let (core, _g) = new_core(&format!("sql3718-trg-other-{i}"));
        seed(&core);
        trigger_world(&core, trigger);
        let mut s = ddl_session();
        let mut txn = core.new_session_transaction();
        run_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
        run_ok(
            &core,
            "alice",
            &mut s,
            &mut txn,
            "ALTER TABLE t ADD COLUMN extra TEXT",
        );
        let o = run_ok(
            &core,
            "alice",
            &mut s,
            &mut txn,
            "UPDATE s.tt AS x SET body = u.body FROM u WHERE x.id = u.id",
        );
        assert_eq!(affected(o), 1, "{trigger}");
        run_ok(&core, "alice", &mut s, &mut txn, "COMMIT");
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
    let cases: &[Row] = &[
        (
            "view-source",
            &["CREATE VIEW v AS SELECT id, body FROM u"],
            "ALTER TABLE t ADD COLUMN extra TEXT",
            "UPDATE t SET body = v.body FROM v WHERE t.id = v.id",
            None,
        ),
        (
            "removed",
            &[],
            "ALTER SEQUENCE q RENAME TO q2",
            "UPDATE t SET body = u.body FROM u WHERE t.id = u.id",
            Some(GENERIC),
        ),
        (
            "schema-changed",
            &[],
            "CREATE SCHEMA s1",
            "UPDATE t SET body = u.body FROM u WHERE t.id = u.id",
            Some(SCHEMA_MSG),
        ),
        (
            "guarded",
            &[],
            "CREATE ROLE rx",
            "UPDATE t SET body = u.body FROM u WHERE t.id = u.id",
            Some(GUARDED_MSG),
        ),
        (
            "explain",
            &[],
            "ALTER TABLE t ADD COLUMN extra TEXT",
            "EXPLAIN UPDATE t SET body = u.body FROM u WHERE t.id = u.id",
            None,
        ),
        (
            "explain-analyze",
            &[],
            "ALTER TABLE t ADD COLUMN extra TEXT",
            "EXPLAIN ANALYZE UPDATE t SET body = u.body FROM u WHERE t.id = u.id",
            None,
        ),
        (
            "plpgsql-block",
            &[],
            "ALTER TABLE t ADD COLUMN extra TEXT",
            "DO $$ BEGIN UPDATE t SET body = u.body FROM u WHERE t.id = u.id; END $$",
            None,
        ),
    ];
    for (label, setup, ddl, sql, message) in cases {
        let (core, _g) = new_core(&format!("sql3718-rej-{label}"));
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
        let dump = auto(&core, "alice", &mut s, READ_T);
        assert!(
            !dump.contains("ua") && !dump.contains("ub"),
            "{label}: {dump}"
        );
        // 拡張クエリ（Issue #3827）: 受理した形以外は、どの段で落ちても `0A000` で、書き込みは起きない。
        if sql.starts_with("UPDATE ") {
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
            let _ = run(&core, "alice", &mut s, &mut txn, "ROLLBACK");
            let dump = auto(&core, "alice", &mut s, READ_T);
            assert!(
                !dump.contains("ua") && !dump.contains("ub"),
                "{label} (extended): {dump}"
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

/// 準備済み文を Describe(S) → Bind → Describe(P) → Execute の順に流す（Issue #3827）。どの段の失敗もそのまま返す。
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

const EXT_SQL: &str = "UPDATE t SET body = u.body FROM u WHERE t.id = u.id";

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
    run_ok(
        core,
        "alice",
        &mut s,
        &mut txn,
        "ALTER TABLE t ADD COLUMN extra TEXT",
    );
    let prepared = before.unwrap_or_else(|| parse(core, &s, &txn, EXT_SQL).expect("parse"));
    (s, txn, prepared)
}

// Issue #3827: 拡張クエリ（Describe・Bind・Execute）も受理し、簡易クエリと同じ件数になる。
#[test]
fn extended_update_from_matches_the_simple_query_after_ddl() {
    for parse_before_ddl in [false, true] {
        let (core, _g) = new_core(&format!("sql3718-ext-{parse_before_ddl}"));
        seed(&core);
        let (mut s, mut txn, prepared) = ddl_tx_with_prepared(&core, parse_before_ddl);
        // Describe(S)（RETURNING 無しは列なし）。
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
    let (core, _g) = new_core("sql3718-ext-simple");
    seed(&core);
    let (mut s, mut txn, _p) = ddl_tx_with_prepared(&core, false);
    let o = run_ok(&core, "alice", &mut s, &mut txn, EXT_SQL);
    assert_eq!(affected(o), 2);
}

// Issue #3827: 未束縛の portal の Execute は受理し、DDL の前に Parse した文を Bind し直さず Execute する形は
// 版の食い違いで固定文言の `0A000` のまま（Bind 済み portal の拒否は #3822 の決定）。
// intentional: docs/design/explicit-transaction.md
#[test]
fn extended_execute_gate_accepts_update_from_and_keeps_the_version_check() {
    for parse_before_ddl in [false, true] {
        let (core, _g) = new_core(&format!("sql3718-ext-exec-{parse_before_ddl}"));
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
            let dump = auto(&core, "alice", &mut a, READ_T);
            assert!(!dump.contains("ua") && !dump.contains("ub"), "{dump}");
        } else {
            assert_eq!(affected(direct.expect("accepted")), 2);
            run_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
        }
    }
}

// 拡張クエリの行列: 簡易クエリ・オラクル（DDL を先に確定させた世界）と結果・タグ・SQLSTATE・文言・事後の状態が一致する。
// 例外: DDL の前に Parse した `RETURNING` つきの文のうち、Parse 時に結果列を導けなかった（同じ Tx で足す列・作る表を指す）ものは、
// 比較の基準が無いため Bind の再解決が固定文言の `0A000`（再 Prepare を促す）になる（fail-closed。`RETURNING` 無しは受理）。
// intentional: docs/design/explicit-transaction.md
#[test]
fn extended_update_from_after_ddl_matches_the_committed_ddl_oracle() {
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
            // 失敗した文は結果だけを比べ、以降（失敗した Tx の読み取り）は比べない。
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
fn extended_update_from_with_params_after_ddl() {
    let (core, _g) = new_core("sql3718-ext-params");
    seed(&core);
    let mut s = ddl_session();
    assert!(s.bind_resolution_tenant("alice"));
    let mut txn = core.new_session_transaction();
    run_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    run_ok(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "ALTER TABLE t ADD COLUMN extra TEXT",
    );
    let prepared = parse(
        &core,
        &s,
        &txn,
        "UPDATE t SET extra = $1 FROM u WHERE t.id = u.id AND u.id = $2 RETURNING t.id, t.extra",
    )
    .expect("parse");
    let o = ext_exec_with(
        &core,
        "alice",
        &mut s,
        &mut txn,
        &prepared,
        &[Some(b"zz".to_vec()), Some(b"2".to_vec())],
    )
    .expect("extended with params");
    match o {
        SqlOutcome::Returning(r) => {
            assert_eq!(r.rows_affected, 1);
            let dump = format!("{:?}", r.result.rows);
            assert!(dump.contains("zz"), "{dump}");
        }
        other => panic!("{other:?}"),
    }
    run_ok(&core, "alice", &mut s, &mut txn, "COMMIT");
    let mut a = ddl_session();
    let dump = auto(
        &core,
        "alice",
        &mut a,
        "SELECT id, extra FROM t ORDER BY id",
    );
    assert!(dump.contains("zz"), "{dump}");
}

// トリガのある表の `RETURNING` 付き結合形 UPDATE: Describe・Bind は列を返し、Execute は比較対象の世界と同じ
// `0A000`（結合形の `RETURNING` はトリガの通過証が無い）で拒否する（Issue #3979 で DDL 済み固有の事前拒否を外した）。
// intentional: docs/design/trigger-execution-model.md
#[test]
fn extended_update_from_returning_on_a_table_with_triggers_matches_the_oracle_rejection() {
    let (core, _g) = new_core("sql3718-ext-trg");
    seed(&core);
    trigger_world(
        &core,
        "CREATE TRIGGER g AFTER UPDATE ON s.tt FOR EACH ROW EXECUTE FUNCTION trg()",
    );
    let mut s = ddl_session();
    assert!(s.bind_resolution_tenant("alice"));
    let mut txn = core.new_session_transaction();
    run_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    run_ok(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "ALTER TABLE t ADD COLUMN extra TEXT",
    );
    let prepared = parse(
        &core,
        &s,
        &txn,
        "UPDATE s.tt AS x SET body = u.body FROM u WHERE x.id = u.id RETURNING x.id",
    )
    .expect("parse");
    core.describe_prepared_in_txn(&s, &txn, &prepared)
        .expect("describe");
    let r = core
        .refresh_prepared_in_txn(&s, &txn, &prepared)
        .expect("refresh");
    let parsed = core.bind_refreshed_in_txn(&s, &txn, &r, &[]).expect("bind");
    core.describe_parsed_in_txn(&s, &txn, &parsed)
        .expect("bind describe");
    let e = show(core.execute_prepared_in_txn(&ctx("alice"), &mut s, &mut txn, &r, &parsed));
    assert_eq!(
        e,
        "ERR 0A000: feature not supported: triggers are not supported for this write path"
    );
    assert_eq!(
        e,
        oracle_result(
            "CREATE TRIGGER g AFTER UPDATE ON s.tt FOR EACH ROW EXECUTE FUNCTION trg()",
            "UPDATE s.tt AS x SET body = u.body FROM u WHERE x.id = u.id RETURNING x.id",
            "ext",
        )
    );
    assert_failed_and_clean(&core, &mut s, &mut txn);
}

// COMMIT・ROLLBACK・ROLLBACK TO の後の状態（拡張クエリで更新した場合）。
#[test]
fn extended_update_from_respects_commit_rollback_and_savepoint() {
    // ROLLBACK: DDL も更新も残らない。
    let (core, _g) = new_core("sql3718-ext-rb");
    seed(&core);
    let (mut s, mut txn, prepared) = ddl_tx_with_prepared(&core, false);
    ext_exec(&core, &mut s, &mut txn, &prepared).expect("extended");
    run_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
    let mut a = ddl_session();
    let dump = auto(&core, "alice", &mut a, READ_T);
    assert!(!dump.contains("ua") && !dump.contains("ub"), "{dump}");
    // COMMIT: 更新が公開される。
    let (core, _g) = new_core("sql3718-ext-commit");
    seed(&core);
    let (mut s, mut txn, prepared) = ddl_tx_with_prepared(&core, false);
    ext_exec(&core, &mut s, &mut txn, &prepared).expect("extended");
    run_ok(&core, "alice", &mut s, &mut txn, "COMMIT");
    let mut a = ddl_session();
    let dump = auto(&core, "alice", &mut a, READ_T);
    assert!(dump.contains("ua") && dump.contains("ub"), "{dump}");
    // ROLLBACK TO: savepoint 以降の DDL と更新が消え、Tx は継続できる。
    let (core, _g) = new_core("sql3718-ext-sp");
    seed(&core);
    let mut s = ddl_session();
    assert!(s.bind_resolution_tenant("alice"));
    let mut txn = core.new_session_transaction();
    run_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    run_ok(&core, "alice", &mut s, &mut txn, "SAVEPOINT sp");
    run_ok(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "ALTER TABLE t ADD COLUMN extra TEXT",
    );
    let p = parse(&core, &s, &txn, EXT_SQL).expect("parse");
    ext_exec(&core, &mut s, &mut txn, &p).expect("extended");
    run_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK TO sp");
    let e = show(run(&core, "alice", &mut s, &mut txn, "SELECT extra FROM t"));
    assert!(e.starts_with("ERR 42703:"), "{e}");
}
/// `SELECT id, body, extra2, extra3 FROM t ORDER BY id` の期待する出力（`show` の表示）を行の列から組み立てる。
fn want_t(rows: &[(i64, &str, Option<&str>, Option<&str>)]) -> String {
    let text = |v: &str| format!("Text(\"{v}\")");
    let opt = |v: &Option<&str>| v.map_or("Null".to_string(), text);
    let cells: Vec<String> = rows
        .iter()
        .map(|(id, body, e2, e3)| {
            format!(
                "ResultRow {{ id: 0, score: 0.0, cells: [SignedInteger({id}), {}, {}, {}] }}",
                text(body),
                opt(e2),
                opt(e3)
            )
        })
        .collect();
    format!(
        "Query(QueryResult {{ columns: [Scalar {{ name: \"id\", ty: BigInt }}, Scalar {{ name: \"body\", ty: Text }}, Scalar {{ name: \"extra2\", ty: Text }}, Scalar {{ name: \"extra3\", ty: Text }}], rows: [{}] }})",
        cells.join(", ")
    )
}

// 3 テナント: DDL 済みの Tx の UPDATE ... FROM は自テナントの行だけを対象・結合相手にする。
#[test]
fn three_tenants_do_not_cross_through_update_from() {
    let (core, _g) = new_core("sql3718-tenants");
    let mut owner = ddl_session();
    for sql in [
        "CREATE TABLE t (id BIGINT PRIMARY KEY, body TEXT)",
        "CREATE TABLE u (id BIGINT PRIMARY KEY, body TEXT)",
        "CREATE TABLE sh (id BIGINT PRIMARY KEY, body TEXT)",
        "CREATE TABLE bob_only (id BIGINT PRIMARY KEY)",
    ] {
        auto_ok(&core, "alice", &mut owner, sql);
    }
    // (テナント, 表, id, 値)。alice の `t` の id（11・12）と結合キーが衝突する行を、bob・carol の `u`・`sh` にも置く。
    // alice が自分の `u`・`sh` だけを使えば id=11 の 1 件だけが更新され、他テナントの行が混ざれば 2 件目（id=12）も
    // 更新される（値も他テナントのものになる）ため、結果が必ず異なる。
    let rows = [
        ("alice", "t", 11, "at11"),
        ("alice", "t", 12, "at12"),
        ("alice", "u", 11, "au11"),
        ("alice", "sh", 11, "as11"),
        ("bob", "t", 11, "bt11"),
        ("bob", "t", 21, "bt21"),
        ("bob", "u", 11, "bob-u-11"),
        ("bob", "u", 12, "bob-u-12"),
        ("bob", "sh", 11, "bob-sh-11"),
        ("bob", "sh", 12, "bob-sh-12"),
        ("carol", "t", 12, "ct12"),
        ("carol", "t", 31, "ct31"),
        ("carol", "u", 11, "carol-u-11"),
        ("carol", "u", 12, "carol-u-12"),
        ("carol", "u", 31, "carol-u-31"),
        ("carol", "sh", 12, "carol-sh-12"),
        ("carol", "sh", 31, "carol-sh-31"),
    ];
    for (i, (tenant, table, id, body)) in rows.iter().enumerate() {
        let mut s = ddl_session();
        auto_ok(
            &core,
            tenant,
            &mut s,
            &format!("INSERT INTO {table} (id, body) VALUES ({id}, '{body}') USING OPERATION_ID 'seed-{i}'"),
        );
    }
    {
        let mut s = ddl_session();
        auto_ok(
            &core,
            "bob",
            &mut s,
            "INSERT INTO bob_only (id) VALUES (777) USING OPERATION_ID 'seed-bob-only'",
        );
    }
    let mut s = ddl_session();
    let mut txn = core.new_session_transaction();
    run_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    run_ok(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "ALTER TABLE t ADD COLUMN extra TEXT",
    );
    // 結合相手に bob・carol の `u`（id=11・12）が見えるなら 2 件以上になる。
    let o = run_ok(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "UPDATE t SET extra = u.body FROM u WHERE t.id = u.id RETURNING t.id, u.body",
    );
    match o {
        SqlOutcome::Returning(r) => {
            assert_eq!(r.rows_affected, 1);
            let dump = format!("{:?}", r.result.rows);
            assert!(dump.contains("au11"), "{dump}");
            for secret in ["bob-u-", "carol-u-"] {
                assert!(!dump.contains(secret), "{dump}");
            }
        }
        other => panic!("{other:?}"),
    }
    // 他テナントが作った行を持つ表を対象にしても 0 件（行も存在も見えない）。
    let o = run_ok(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "UPDATE bob_only SET id = 1 FROM u WHERE bob_only.id = u.id",
    );
    assert_eq!(affected(o), 0);
    // 存在しない表の拒否は他テナントの名前を含まない。
    let e = show(run(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "UPDATE no_such SET id = 1 FROM u WHERE no_such.id = u.id",
    ));
    assert!(e.starts_with("ERR 42P01"), "{e}");
    for needle in ["bob", "carol"] {
        assert!(!e.contains(needle), "{e}");
    }
    let _ = run(&core, "alice", &mut s, &mut txn, "ROLLBACK");
    // 確定後の更新も alice の行だけに及ぶ。
    let mut txn = core.new_session_transaction();
    run_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    for sql in [
        "ALTER TABLE t ADD COLUMN extra2 TEXT",
        "ALTER TABLE t ADD COLUMN extra3 TEXT",
    ] {
        run_ok(&core, "alice", &mut s, &mut txn, sql);
    }
    // 自分の行数（`u`・`sh` とも alice は id=11 の 1 件だけが結合する）で件数を絶対値固定する。
    let o = run_ok(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "UPDATE t SET extra2 = u.body FROM u WHERE t.id = u.id",
    );
    assert_eq!(affected(o), 1);
    // 共有の公開表 `sh` を FROM 側に置いても、結合に使われるのは alice の行だけ。
    let o = run_ok(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "UPDATE t SET extra3 = sh.body FROM sh WHERE t.id = sh.id",
    );
    assert_eq!(affected(o), 1);
    run_ok(&core, "alice", &mut s, &mut txn, "COMMIT");
    // 各テナントの `t` 全体を絶対値で固定する（alice は id=11 だけ更新・id=12 は NULL のまま、bob・carol は不変）。
    for (tenant, want) in [
        (
            "alice",
            want_t(&[
                (11, "at11", Some("au11"), Some("as11")),
                (12, "at12", None, None),
            ]),
        ),
        (
            "bob",
            want_t(&[(11, "bt11", None, None), (21, "bt21", None, None)]),
        ),
        (
            "carol",
            want_t(&[(12, "ct12", None, None), (31, "ct31", None, None)]),
        ),
    ] {
        let mut other = ddl_session();
        let dump = auto(
            &core,
            tenant,
            &mut other,
            "SELECT id, body, extra2, extra3 FROM t ORDER BY id",
        );
        assert_eq!(dump, want, "{tenant}");
    }
    let mut b = ddl_session();
    let dump = auto(&core, "bob", &mut b, "SELECT id FROM bob_only");
    assert!(dump.contains("777"), "{dump}");
}

// 運用者権限つきの束縛ロールも、DDL 済みの Tx の UPDATE ... FROM の結果がオラクルと一致する。
// （ACL の対象になる主体は表の DDL を積めない（42501）ため、同じ Tx で作った表への ACL 判定は到達不能。）
#[test]
fn operator_bound_role_matches_the_committed_ddl_oracle() {
    let results: Vec<Vec<String>> = [true, false]
        .into_iter()
        .map(|committed_ddl| {
            let (core, _g) = new_core(&format!("sql3718-role-{committed_ddl}"));
            let c = ctx("alice");
            let mut op = ddl_session();
            assert!(op.bind_resolution_tenant("alice"));
            core.execute_sql_in_session(&c, &mut op, "CREATE ROLE own")
                .expect("role");
            let mut s = SessionState::default();
            s.bind_role_ids(1, 1);
            assert!(s.bind_resolution_tenant("alice"));
            s.allow_ddl();
            let ddls = [
                "CREATE TABLE tb (id BIGINT PRIMARY KEY, body TEXT)",
                "CREATE TABLE tc (id BIGINT PRIMARY KEY, body TEXT)",
            ];
            let setup = [
                "INSERT INTO tb (id, body) VALUES (1, 'b') USING OPERATION_ID 'role-b1'",
                "INSERT INTO tc (id, body) VALUES (1, 'c') USING OPERATION_ID 'role-c1'",
            ];
            let mut out = Vec::new();
            if committed_ddl {
                for q in ddls {
                    core.execute_sql_in_session(&c, &mut s, q).expect(q);
                }
            }
            let mut txn = core.new_session_transaction();
            out.push(show(run(&core, "alice", &mut s, &mut txn, "BEGIN")));
            if !committed_ddl {
                for q in ddls {
                    out.push(show(run(&core, "alice", &mut s, &mut txn, q)));
                }
            }
            for q in setup.iter().chain(&[
                "UPDATE tb SET body = tc.body FROM tc WHERE tb.id = tc.id RETURNING tb.body",
                "SELECT body FROM tb",
            ]) {
                out.push(show(run(&core, "alice", &mut s, &mut txn, q)));
            }
            out
        })
        .collect();
    // DDL の行（Tx 内の `CREATE TABLE` の応答）は世界で異なるため、更新以降だけを比べる。
    let tail = |v: &Vec<String>| v[v.len() - 4..].to_vec();
    assert_eq!(tail(&results[0]), tail(&results[1]));
    assert!(!tail(&results[1])[2].starts_with("ERR"), "{:?}", results[1]);
}
