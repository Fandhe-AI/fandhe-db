//! DDL を積んだ明示 Tx のデータ変更 CTE（`WITH d AS (INSERT|UPDATE|DELETE ...) SELECT ...`。簡易クエリのみ）の結合テスト
//! （Issue #3967。SQL-63・SQL-80 のポインタ。設計記録: `docs/design/explicit-transaction.md` の #3967 の実装記録）。
//!
//! 事前 3 段（外側の事前計画・`RETURNING` の事前束縛・`WHERE` サブクエリの事前解決）・副文・台帳・主クエリの
//! 読み取りはすべて共有 write txn を読む。オラクルは「同じ DDL を自動コミットで先に確定させた世界の、DDL なしの Tx」で、
//! 結果・コマンドタグ・SQLSTATE・文言・事後の状態が一致することを固定する。残る拒否（拡張クエリ・トリガ・ビュー・
//! 一時表・removed・SCHEMA・guarded）は固定文言の `0A000` のままで、各テストに受け皿を注記で付ける。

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

/// 表 `t`・`u`・`m`・`x` と行の下ごしらえ（alice。自動コミット）。
fn seed(core: &EngineCore) {
    let mut s = ddl_session();
    for sql in [
        "CREATE TABLE t (id BIGINT PRIMARY KEY, body TEXT)",
        "CREATE TABLE u (id BIGINT PRIMARY KEY, body TEXT)",
        "CREATE TABLE m (id BIGINT PRIMARY KEY, k INTEGER)",
        "CREATE TABLE x (id BIGINT PRIMARY KEY)",
        "INSERT INTO t (id, body) VALUES (1, 'a') USING OPERATION_ID 'seed-t1'",
        "INSERT INTO t (id, body) VALUES (2, 'b') USING OPERATION_ID 'seed-t2'",
        "INSERT INTO t (id, body) VALUES (3, 'c') USING OPERATION_ID 'seed-t3'",
        "INSERT INTO u (id, body) VALUES (1, 'ua') USING OPERATION_ID 'seed-u1'",
        "INSERT INTO u (id, body) VALUES (2, 'ub') USING OPERATION_ID 'seed-u2'",
        "INSERT INTO m (id, k) VALUES (1, 10) USING OPERATION_ID 'seed-m1'",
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
    let (core, _guard) = new_core(&format!("sql3967-{}-{committed_ddl}", case.label));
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
    // 同じ文の再送（`USING OPERATION_ID` つきなら台帳が `23505`／`22023` を返す）。
    out.push(auto(&core, "alice", &mut session, case.stmts[0]));
    out
}

const READ_T: &str = "SELECT id, body FROM t ORDER BY id";
const ADD_EXTRA: &str = "ALTER TABLE t ADD COLUMN extra TEXT";
const NEW_N: &str = "CREATE TABLE n (id BIGINT PRIMARY KEY, body TEXT)";

const CASES: &[Case] = &[
    Case {
        label: "insert-returning-added-column",
        ddl: ADD_EXTRA,
        pre: &[],
        stmts: &["WITH d AS (INSERT INTO t (id, body, extra) VALUES (10, 'n', 'e') RETURNING id, extra) SELECT id, extra FROM d LIMIT 10"],
        reads: &["SELECT id, body, extra FROM t ORDER BY id"],
        expect: None,
    },
    Case {
        label: "update-predicate-added-column",
        ddl: ADD_EXTRA,
        pre: &[],
        stmts: &["WITH d AS (UPDATE t SET extra = 'z' WHERE id <= 2 RETURNING id, extra) SELECT id, extra FROM d ORDER BY id LIMIT 10"],
        reads: &["SELECT id, extra FROM t ORDER BY id"],
        expect: None,
    },
    Case {
        label: "update-no-returning-read-main",
        ddl: ADD_EXTRA,
        pre: &[],
        stmts: &["WITH d AS (UPDATE t SET extra = 'z' WHERE id >= 1 AND id <= 1) SELECT id, extra FROM t ORDER BY id LIMIT 10"],
        reads: &["SELECT id, extra FROM t ORDER BY id"],
        expect: None,
    },
    Case {
        label: "delete-returning",
        ddl: ADD_EXTRA,
        pre: &[],
        stmts: &["WITH d AS (DELETE FROM t WHERE id >= 1 AND id <= 1 RETURNING id, body) SELECT id, body FROM d LIMIT 10"],
        reads: &[READ_T],
        expect: None,
    },
    Case {
        label: "delete-read-main-after-added-column",
        ddl: ADD_EXTRA,
        pre: &[],
        stmts: &["WITH d AS (DELETE FROM t WHERE id > 1) SELECT id, extra FROM t ORDER BY id LIMIT 10"],
        reads: &[READ_T],
        expect: None,
    },
    Case {
        label: "outer-where-order-limit-alias",
        ddl: ADD_EXTRA,
        pre: &[],
        stmts: &["WITH d(i, e) AS (UPDATE t SET extra = 'q' WHERE id > 0 RETURNING id, extra) SELECT i, e FROM d WHERE i >= 2 ORDER BY i DESC LIMIT 1"],
        reads: &["SELECT id, extra FROM t ORDER BY id"],
        expect: None,
    },
    Case {
        label: "outer-aggregate",
        ddl: ADD_EXTRA,
        pre: &[],
        stmts: &["WITH d AS (UPDATE t SET extra = 'q' WHERE id > 0 RETURNING id) SELECT count(*) FROM d"],
        reads: &["SELECT id, extra FROM t ORDER BY id"],
        expect: None,
    },
    Case {
        label: "insert-into-new-table",
        ddl: NEW_N,
        pre: &[],
        stmts: &["WITH d AS (INSERT INTO n (id, body) VALUES (1, 'x') RETURNING id, body) SELECT body FROM d LIMIT 10"],
        reads: &["SELECT id, body FROM n ORDER BY id"],
        expect: None,
    },
    Case {
        label: "where-subquery-on-new-table-target",
        ddl: NEW_N,
        pre: &["INSERT INTO n (id, body) VALUES (1, 'o') USING OPERATION_ID 'pre-n1'", "INSERT INTO n (id, body) VALUES (5, 'o5') USING OPERATION_ID 'pre-n5'"],
        stmts: &["WITH d AS (UPDATE n SET body = 'q' WHERE id IN (SELECT id FROM u) RETURNING id, body) SELECT id, body FROM d LIMIT 10"],
        reads: &["SELECT id, body FROM n ORDER BY id"],
        expect: None,
    },
    Case {
        label: "where-subquery-on-new-table-inner",
        ddl: NEW_N,
        pre: &["INSERT INTO n (id, body) VALUES (2, 'o') USING OPERATION_ID 'pre-n2'"],
        stmts: &["WITH d AS (DELETE FROM t WHERE id IN (SELECT id FROM n) RETURNING id) SELECT id FROM d LIMIT 10"],
        reads: &[READ_T],
        expect: None,
    },
    Case {
        label: "where-subquery-with-added-column",
        ddl: ADD_EXTRA,
        pre: &["UPDATE t SET extra = 'k' WHERE id >= 3 AND id <= 3 USING OPERATION_ID 'pre-k3'"],
        stmts: &["WITH d AS (DELETE FROM t WHERE id IN (SELECT id FROM t WHERE extra = 'k') RETURNING id, extra) SELECT id, extra FROM d LIMIT 10"],
        reads: &[READ_T],
        expect: None,
    },
    Case {
        label: "const-select-main",
        ddl: ADD_EXTRA,
        pre: &[],
        stmts: &["WITH d AS (DELETE FROM t WHERE id > 1) SELECT 1"],
        reads: &[],
        expect: Some("42601"),
    },
    Case {
        label: "serial-omitted-on-new-table",
        ddl: "CREATE TABLE s (id BIGSERIAL PRIMARY KEY, body TEXT)",
        pre: &[],
        stmts: &["WITH d AS (INSERT INTO s (body) VALUES ('a') RETURNING id, body) SELECT id, body FROM d LIMIT 10"],
        reads: &["SELECT id, body FROM s ORDER BY id"],
        expect: None,
    },
    Case {
        label: "on-conflict",
        ddl: ADD_EXTRA,
        pre: &[],
        stmts: &["WITH d AS (INSERT INTO t (id, body, extra) VALUES (1, 'dup', 'c') ON CONFLICT (id) DO UPDATE SET extra = 'c' RETURNING id, body, extra) SELECT id, body, extra FROM d LIMIT 10"],
        reads: &["SELECT id, body, extra FROM t ORDER BY id"],
        expect: None,
    },
    Case {
        label: "alter-column-type-then-returning-expression",
        ddl: "ALTER TABLE m ALTER COLUMN k TYPE TEXT",
        pre: &[],
        stmts: &["WITH d AS (UPDATE m SET k = 'v' WHERE id >= 1 AND id <= 1 RETURNING id, k || 'x' AS kx) SELECT id, kx FROM d LIMIT 10"],
        reads: &["SELECT id, k FROM m ORDER BY id"],
        expect: None,
    },
    Case {
        label: "after-drop-column-returning-dropped",
        ddl: "ALTER TABLE t DROP COLUMN body",
        pre: &[],
        stmts: &["WITH d AS (DELETE FROM t WHERE id >= 1 AND id <= 1 RETURNING id, body) SELECT id, body FROM d LIMIT 10"],
        reads: &[],
        expect: Some("42703"),
    },
    Case {
        label: "after-drop-column-read",
        ddl: "ALTER TABLE t DROP COLUMN body",
        pre: &[],
        stmts: &["WITH d AS (DELETE FROM t WHERE id >= 1 AND id <= 1 RETURNING id) SELECT id FROM d LIMIT 10"],
        reads: &["SELECT id FROM t ORDER BY id"],
        expect: None,
    },
    Case {
        label: "after-drop-target-table",
        ddl: "DROP TABLE u",
        pre: &[],
        stmts: &["WITH d AS (DELETE FROM u WHERE id >= 1 AND id <= 1 RETURNING id) SELECT id FROM d LIMIT 10"],
        reads: &[],
        expect: Some("42P01"),
    },
    Case {
        label: "after-drop-unrelated-table",
        ddl: "DROP TABLE x",
        pre: &[],
        stmts: &["WITH d AS (DELETE FROM u WHERE id >= 1 AND id <= 1 RETURNING id) SELECT id FROM d LIMIT 10"],
        reads: &["SELECT id FROM u ORDER BY id"],
        expect: None,
    },
    Case {
        label: "unique-index-violation",
        ddl: "CREATE UNIQUE INDEX t_body_u ON t (body)",
        pre: &[],
        stmts: &["WITH d AS (UPDATE t SET body = 'same' WHERE id <= 2 RETURNING id) SELECT id FROM d LIMIT 10"],
        reads: &[],
        expect: Some("23505"),
    },
    Case {
        label: "after-create-index",
        ddl: "CREATE INDEX t_body_i ON t (body)",
        pre: &[],
        stmts: &["WITH d AS (UPDATE t SET body = 'q' WHERE id >= 1 AND id <= 1 RETURNING id, body) SELECT id, body FROM d LIMIT 10"],
        reads: &[READ_T],
        expect: None,
    },
    Case {
        label: "two-substatements",
        ddl: ADD_EXTRA,
        pre: &[],
        stmts: &["WITH a AS (UPDATE t SET extra = 'a' WHERE id >= 1 AND id <= 1 RETURNING id, extra), b AS (DELETE FROM u WHERE id >= 1 AND id <= 1 RETURNING id) SELECT id, extra FROM a LIMIT 10"],
        reads: &["SELECT id, extra FROM t ORDER BY id", "SELECT id FROM u ORDER BY id"],
        expect: None,
    },
    Case {
        label: "two-substatements-same-table",
        ddl: ADD_EXTRA,
        pre: &[],
        stmts: &["WITH a AS (UPDATE t SET extra = 'a' WHERE id >= 1 AND id <= 1 RETURNING id), b AS (DELETE FROM t WHERE id >= 2 AND id <= 2 RETURNING id, body) SELECT id, body FROM b LIMIT 10"],
        reads: &["SELECT id, extra FROM t ORDER BY id"],
        expect: None,
    },
    Case {
        label: "two-substatements-second-fails",
        ddl: "CREATE UNIQUE INDEX t_body_u ON t (body)",
        pre: &[],
        stmts: &["WITH a AS (UPDATE t SET body = 'zz' WHERE id >= 1 AND id <= 1 RETURNING id), b AS (UPDATE t SET body = 'zz' WHERE id >= 2 AND id <= 2 RETURNING id) SELECT id FROM a LIMIT 10"],
        reads: &[],
        expect: Some("23505"),
    },
    Case {
        label: "operation-id",
        ddl: ADD_EXTRA,
        pre: &[],
        stmts: &["WITH d AS (UPDATE t SET extra = 'o' WHERE id >= 1 AND id <= 1 RETURNING id, extra) SELECT id, extra FROM d LIMIT 10 USING OPERATION_ID 'op-dm-1'"],
        reads: &["SELECT id, extra FROM t ORDER BY id"],
        expect: None,
    },
    Case {
        label: "fk-cascade-two-substatements",
        ddl: ADD_EXTRA,
        pre: &[
            "CREATE TABLE p (id BIGINT PRIMARY KEY)",
            "CREATE TABLE c (id BIGINT PRIMARY KEY, pid BIGINT REFERENCES p ON DELETE CASCADE)",
            "INSERT INTO p (id) VALUES (1) USING OPERATION_ID 'pre-p1'",
            "INSERT INTO c (id, pid) VALUES (10, 1) USING OPERATION_ID 'pre-c1'",
        ],
        stmts: &["WITH a AS (DELETE FROM p WHERE id >= 1 AND id <= 1 RETURNING id), b AS (DELETE FROM u WHERE id = 1 RETURNING id) SELECT id FROM a LIMIT 10"],
        reads: &[],
        expect: Some("0A000"),
    },
    Case {
        label: "fk-cascade-single-substatement",
        ddl: ADD_EXTRA,
        pre: &[
            "CREATE TABLE p (id BIGINT PRIMARY KEY)",
            "CREATE TABLE c (id BIGINT PRIMARY KEY, pid BIGINT REFERENCES p ON DELETE CASCADE)",
            "INSERT INTO p (id) VALUES (1) USING OPERATION_ID 'pre-p1'",
            "INSERT INTO c (id, pid) VALUES (10, 1) USING OPERATION_ID 'pre-c1'",
        ],
        stmts: &["WITH a AS (DELETE FROM p WHERE id >= 1 AND id <= 1 RETURNING id) SELECT id FROM a LIMIT 10"],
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
        stmts: &["WITH a AS (DELETE FROM p WHERE id >= 1 AND id <= 1 RETURNING id) SELECT id FROM a LIMIT 10"],
        reads: &[],
        expect: Some("23503"),
    },
];

// 受理の行列: 結果・タグ・SQLSTATE・文言・事後の状態がオラクルと一致する。
#[test]
fn data_modifying_cte_after_ddl_matches_the_committed_ddl_oracle() {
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

// 副文が 2 つ以上で参照アクションの参照先を対象にする形は、DDL なしの世界と同じ固定文言の `0A000`
// （Issue #1877 の実行形のゲート。DDL 済みの Tx 固有の拒否ではない）。
// intentional: docs/design/data-modifying-cte.md
#[test]
fn unordered_referential_actions_are_rejected_like_the_oracle() {
    let case = CASES
        .iter()
        .find(|c| c.label == "fk-cascade-two-substatements")
        .expect("case");
    let world = observe(case, false);
    let first = &world[case.pre.len()];
    assert!(
        first.contains("FOREIGN KEY referential actions are not supported yet"),
        "{first}"
    );
    assert!(first.starts_with("ERR 0A000:"), "{first}");
}

// `USING OPERATION_ID` の別の文での再利用（`22023`）は、DDL を同じ Tx に積んだ世界と確定させた世界で一致する。
#[test]
fn operation_id_reuse_after_commit_matches_the_oracle() {
    let first = "WITH d AS (UPDATE t SET extra = 'o' WHERE id >= 1 AND id <= 1 RETURNING id) SELECT id FROM d LIMIT 10 USING OPERATION_ID 'op-dm-2'";
    let other = "WITH d AS (UPDATE t SET extra = 'p' WHERE id >= 2 AND id <= 2 RETURNING id) SELECT id FROM d LIMIT 10 USING OPERATION_ID 'op-dm-2'";
    let mut seen = Vec::new();
    for committed_ddl in [true, false] {
        let (core, _g) = new_core(&format!("sql3967-opid-{committed_ddl}"));
        seed(&core);
        let mut s = ddl_session();
        if committed_ddl {
            auto_ok(&core, "alice", &mut s, ADD_EXTRA);
        }
        let mut txn = core.new_session_transaction();
        run_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
        if !committed_ddl {
            run_ok(&core, "alice", &mut s, &mut txn, ADD_EXTRA);
        }
        run_ok(&core, "alice", &mut s, &mut txn, first);
        run_ok(&core, "alice", &mut s, &mut txn, "COMMIT");
        let again = auto(&core, "alice", &mut s, other);
        assert!(again.starts_with("ERR 22023"), "{again}");
        let resend = auto(&core, "alice", &mut s, first);
        assert!(resend.starts_with("ERR 23505"), "{resend}");
        seen.push((again, resend));
    }
    assert_eq!(seen[0], seen[1]);
}

fn count(core: &EngineCore, s: &mut SessionState, sql: &str) -> usize {
    count_tenant(core, "alice", s, sql)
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

// 絶対値: RETURNING の行・件数・COMMIT 後の事後状態（比較対象と一致するだけでなく、値そのものを固定する）。
#[test]
fn accepted_data_modifying_cte_returns_the_expected_rows() {
    let (core, _g) = new_core("sql3967-abs");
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
        "WITH d AS (UPDATE t SET extra = body || '!' WHERE id <= 2 RETURNING id, extra) \
         SELECT id, extra FROM d ORDER BY id LIMIT 10",
    );
    let SqlOutcome::Query(q) = o else {
        panic!("expected rows: {o:?}")
    };
    assert_eq!(q.rows.len(), 2);
    let dump = format!("{:?}", q.rows);
    assert!(
        dump.contains("a!") && dump.contains("b!") && !dump.contains("c!"),
        "{dump}"
    );
    assert_eq!(count_in_tx(&core, &mut s, &mut txn, "SELECT id FROM t"), 3);
    run_ok(&core, "alice", &mut s, &mut txn, "COMMIT");
    let dump = rows_dump(
        &core,
        "alice",
        &mut s,
        "SELECT id, extra FROM t ORDER BY id",
    );
    assert!(dump.contains("a!") && dump.contains("b!"), "{dump}");
    // 主クエリが実表を読む形は副文の削除より前の状態（2 行）を返し、文の後には削除が反映される。
    let mut txn = core.new_session_transaction();
    run_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    run_ok(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "ALTER TABLE u ADD COLUMN e2 TEXT",
    );
    let o = run_ok(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "WITH d AS (DELETE FROM u WHERE id <= 1) SELECT id, e2 FROM u ORDER BY id LIMIT 10",
    );
    let SqlOutcome::Query(q) = o else {
        panic!("expected rows: {o:?}")
    };
    assert_eq!(q.rows.len(), 2);
    assert_eq!(count_in_tx(&core, &mut s, &mut txn, "SELECT id FROM u"), 1);
    run_ok(&core, "alice", &mut s, &mut txn, "COMMIT");
    assert_eq!(count(&core, &mut s, "SELECT id FROM u"), 1);
}

const DM_UPDATE: &str =
    "WITH d AS (UPDATE t SET extra = 'dm' WHERE id >= 1 AND id <= 1 RETURNING id) SELECT id FROM d LIMIT 10";

// SAVEPOINT・ROLLBACK TO・COMMIT・ROLLBACK の後の状態を、Tx の中と終端後の autocommit の両方で固定する。
// 失敗した文は部分適用も台帳の記録も残さない。
#[test]
fn savepoints_around_ddl_and_data_modifying_cte() {
    let (core, _g) = new_core("sql3967-savepoint");
    seed(&core);
    let mut s = ddl_session();
    let mut txn = core.new_session_transaction();
    run_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    run_ok(&core, "alice", &mut s, &mut txn, "SAVEPOINT before_ddl");
    run_ok(&core, "alice", &mut s, &mut txn, ADD_EXTRA);
    run_ok(&core, "alice", &mut s, &mut txn, "SAVEPOINT after_ddl");
    let with_op = format!("{DM_UPDATE} USING OPERATION_ID 'sp-1'");
    run_ok(&core, "alice", &mut s, &mut txn, &with_op);
    assert_eq!(
        count_in_tx(
            &core,
            &mut s,
            &mut txn,
            "SELECT id FROM t WHERE extra = 'dm'"
        ),
        1
    );
    // DDL の後へ戻ると CTE の変更だけが取り消される（台帳の記録も戻るため同じ ID で再実行できる）。
    run_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK TO after_ddl");
    assert_eq!(
        count_in_tx(
            &core,
            &mut s,
            &mut txn,
            "SELECT id FROM t WHERE extra = 'dm'"
        ),
        0
    );
    run_ok(&core, "alice", &mut s, &mut txn, &with_op);
    run_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK TO after_ddl");
    // 失敗した文（2 つ目の副文の `23505`）は Tx を Failed にし、ROLLBACK TO で復帰できる。部分適用は無い。
    let e = run(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "WITH a AS (UPDATE t SET extra = 'half' WHERE id >= 1 AND id <= 1 RETURNING id), \
         b AS (INSERT INTO t (id, body, extra) VALUES (2, 'dup', 'x') RETURNING id) \
         SELECT id FROM a LIMIT 10 USING OPERATION_ID 'sp-2'",
    )
    .expect_err("duplicate key");
    assert_eq!(e.wire_code(), "23505");
    assert_eq!(txn.status(), TransactionStatus::Failed);
    run_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK TO after_ddl");
    assert_eq!(
        count_in_tx(
            &core,
            &mut s,
            &mut txn,
            "SELECT id FROM t WHERE extra = 'half'"
        ),
        0
    );
    // 失敗した文の台帳は残らない（同じ ID で別の文を実行できる）。
    run_ok(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "WITH d AS (UPDATE t SET extra = 'again' WHERE id >= 3 AND id <= 3 RETURNING id) SELECT id FROM d LIMIT 10 USING OPERATION_ID 'sp-2'",
    );
    // DDL の前へ戻ると DDL ごと取り消される。
    run_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK TO before_ddl");
    assert!(
        run(&core, "alice", &mut s, &mut txn, "SELECT extra FROM t").is_err(),
        "column added after the savepoint is gone"
    );
    run_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK TO before_ddl");
    run_ok(&core, "alice", &mut s, &mut txn, ADD_EXTRA);
    run_ok(&core, "alice", &mut s, &mut txn, &with_op);
    run_ok(&core, "alice", &mut s, &mut txn, "COMMIT");
    assert_eq!(
        count(&core, &mut s, "SELECT id FROM t WHERE extra = 'dm'"),
        1
    );
    assert_eq!(count(&core, &mut s, "SELECT id FROM t"), 3);
    // 台帳は COMMIT で確定している（再送は `23505`）。
    assert!(auto(&core, "alice", &mut s, &with_op).starts_with("ERR 23505"));
    // ROLLBACK は全部を取り消す。
    let mut txn = core.new_session_transaction();
    run_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    run_ok(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "ALTER TABLE u ADD COLUMN e2 TEXT",
    );
    run_ok(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "WITH d AS (DELETE FROM u WHERE id >= 1 AND id <= 1 RETURNING id, e2) SELECT id, e2 FROM d LIMIT 10",
    );
    run_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
    assert_eq!(count(&core, &mut s, "SELECT id FROM u"), 2);
    assert!(auto(&core, "alice", &mut s, "SELECT e2 FROM u").starts_with("ERR 42703"));
}

// キャッシュ（V4）: ROLLBACK した Tx の中身が autocommit の読み取りへ残らず、COMMIT 後は新しい状態を返す。
#[test]
fn rolled_back_data_modifying_cte_leaves_no_trace_in_later_reads() {
    let (core, _g) = new_core("sql3967-cache");
    seed(&core);
    let mut s = ddl_session();
    assert_eq!(count(&core, &mut s, "SELECT id FROM t"), 3);
    let dm = "WITH d AS (DELETE FROM t WHERE id > 1) SELECT id, extra FROM t ORDER BY id LIMIT 10";
    let mut txn = core.new_session_transaction();
    run_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    run_ok(&core, "alice", &mut s, &mut txn, ADD_EXTRA);
    run_ok(&core, "alice", &mut s, &mut txn, dm);
    assert_eq!(count_in_tx(&core, &mut s, &mut txn, "SELECT id FROM t"), 1);
    run_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
    assert_eq!(count(&core, &mut s, "SELECT id FROM t"), 3);
    assert!(auto(&core, "alice", &mut s, "SELECT extra FROM t").starts_with("ERR 42703"));
    let mut txn = core.new_session_transaction();
    run_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    run_ok(&core, "alice", &mut s, &mut txn, ADD_EXTRA);
    run_ok(&core, "alice", &mut s, &mut txn, dm);
    run_ok(&core, "alice", &mut s, &mut txn, "COMMIT");
    assert_eq!(count(&core, &mut s, "SELECT id FROM t"), 1);
    assert_eq!(count(&core, &mut s, "SELECT id, extra FROM t"), 1);
}

/// トリガの世界: SCHEMA `s` 配下の親子 `p`/`c`（参照アクションは `action`）と `s.tt`、`audit` へ 1 行入れるトリガ関数 `trg()`。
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
    let (core, _g) = new_core(&format!("sql3967-trg-{i}"));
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

// tracked: #3691
#[test]
fn triggers_on_substatement_targets_reject_before_any_write() {
    let cascade = "ON DELETE CASCADE";
    let setnull = "ON DELETE SET NULL";
    let upd_cascade = "ON UPDATE CASCADE";
    let noact = "";
    let wrap = |body: &str| format!("WITH d AS ({body}) SELECT id FROM d LIMIT 10");
    let del_tt = wrap("DELETE FROM s.tt WHERE id >= 1 AND id <= 1 RETURNING id");
    let upd_tt0 = wrap("UPDATE s.tt SET body = 'q' WHERE id >= 99 AND id <= 99 RETURNING id");
    let ins_tt = wrap("INSERT INTO s.tt (id, body) VALUES (7, 'n') RETURNING id");
    let upsert_tt = wrap(
        "INSERT INTO s.tt (id, body) VALUES (1, 'n') ON CONFLICT (id) DO UPDATE SET body = 'n' RETURNING id",
    );
    let del_p0 = wrap("DELETE FROM s.p WHERE id >= 99 AND id <= 99 RETURNING id");
    let upd_p0 = wrap("UPDATE s.p SET id = 5 WHERE id >= 99 AND id <= 99 RETURNING id");
    let ins_p = wrap("INSERT INTO s.p (id, v) VALUES (9, 'n') RETURNING id");
    let two = "WITH a AS (INSERT INTO s.p (id, v) VALUES (9, 'n') RETURNING id), b AS (DELETE FROM s.tt WHERE id >= 99 AND id <= 99 RETURNING id) SELECT id FROM a LIMIT 10".to_string();
    let upd_tt_row = wrap("UPDATE s.tt SET body = 'q' WHERE id >= 1 AND id <= 1 RETURNING id");
    let trg = |ev: &str, tbl: &str| {
        format!("CREATE TRIGGER g AFTER {ev} ON {tbl} FOR EACH ROW EXECUTE FUNCTION trg()")
    };
    // (参照アクション, トリガ DDL, 文, 拒否されるか)
    let cases: Vec<(&str, String, String, bool)> = vec![
        (noact, trg("DELETE", "s.tt"), del_tt, true),
        (
            noact,
            "CREATE TRIGGER g BEFORE UPDATE ON s.tt FOR EACH STATEMENT EXECUTE FUNCTION trg()"
                .to_string(),
            upd_tt0,
            true,
        ),
        (noact, trg("INSERT", "s.tt"), ins_tt, true),
        (noact, trg("UPDATE", "s.tt"), upsert_tt, true),
        (cascade, trg("DELETE", "s.c"), del_p0.clone(), true),
        (setnull, trg("UPDATE", "s.c"), del_p0.clone(), true),
        (upd_cascade, trg("UPDATE", "s.c"), upd_p0, true),
        // 副文が 2 つ: 片方の対象表のトリガも拒否する（副文の和で数える）。
        (noact, trg("DELETE", "s.tt"), two, true),
        // 文に現れないイベントのトリガ・波及しない形は拒否しない。
        (noact, trg("INSERT", "s.tt"), upd_tt_row, false),
        (noact, trg("DELETE", "s.c"), del_p0, false),
        (cascade, trg("DELETE", "s.c"), ins_p, false),
    ];
    for (i, (action, trigger, sql, rejected)) in cases.iter().enumerate() {
        let (e, audit, parents, tts) = trigger_run(i, action, trigger, sql);
        if *rejected {
            assert_eq!(e, format!("ERR 0A000: {TRIGGER_MSG}"), "{trigger} / {sql}");
            assert_eq!(audit, 0, "no trigger fired: {trigger} / {sql}");
            assert_eq!((parents, tts), (1, 1), "rows untouched: {trigger} / {sql}");
        } else {
            assert!(!e.starts_with("ERR"), "{trigger} / {sql}: {e}");
        }
    }
}

// 残る拒否（removed・SCHEMA・guarded・ビューを読む主クエリ）は固定文言の `0A000`。
// tracked: #3533, #3713, #3769, #3782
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
    let dm = "WITH d AS (DELETE FROM t WHERE id >= 1 AND id <= 1 RETURNING id) SELECT id FROM d LIMIT 10";
    let cases: &[Row] = &[
        (
            "removed",
            &["CREATE SEQUENCE q"],
            "ALTER SEQUENCE q RENAME TO q2",
            dm,
            Some(GENERIC),
        ),
        (
            "schema-changed",
            &[],
            "CREATE SCHEMA s1",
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
        let (core, _g) = new_core(&format!("sql3967-rej-{label}"));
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

// 拡張クエリ（Describe(S)・Bind・Describe(P)・Execute）は、DDL の前に Parse した文でも後に Parse した文でも固定文言の
// `0A000`。列を公告せず、書き込みも台帳の記録も残さない。
// tracked: #3691
#[test]
fn extended_query_stays_rejected_after_ddl() {
    let sql = "WITH d AS (UPDATE t SET extra = 'x' WHERE id >= 1 AND id <= 1 RETURNING id, extra) SELECT id, extra FROM d LIMIT 10 USING OPERATION_ID 'ext-1'";
    for parse_before_ddl in [false, true] {
        let (core, _g) = new_core(&format!("sql3967-ext-{parse_before_ddl}"));
        seed(&core);
        let mut s = ddl_session();
        assert!(s.bind_resolution_tenant("alice"));
        let mut txn = core.new_session_transaction();
        run_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
        let before = if parse_before_ddl {
            parse(&core, &s, &txn, sql).ok()
        } else {
            None
        };
        run_ok(&core, "alice", &mut s, &mut txn, ADD_EXTRA);
        let prepared = match before {
            Some(p) => Ok(p),
            None => parse(&core, &s, &txn, sql),
        };
        let mut codes: Vec<String> = Vec::new();
        match prepared {
            Err(e) => codes.push(format!("parse {}: {e}", e.wire_code())),
            Ok(p) => {
                match core.describe_prepared_in_txn(&s, &txn, &p) {
                    Err(e) => codes.push(format!("describe {}: {e}", e.wire_code())),
                    Ok(cols) => panic!("describe must not advertise columns: {cols:?}"),
                }
                let refreshed = core.refresh_prepared_in_txn(&s, &txn, &p);
                match refreshed {
                    Err(e) => codes.push(format!("refresh {}: {e}", e.wire_code())),
                    Ok(r) => match core.bind_refreshed_in_txn(&s, &txn, &r, &[]) {
                        Err(e) => codes.push(format!("bind {}: {e}", e.wire_code())),
                        Ok(parsed) => {
                            match core.describe_parsed_in_txn(&s, &txn, &parsed) {
                                Err(e) => codes.push(format!("describe-p {}: {e}", e.wire_code())),
                                Ok(cols) => panic!("describe(P) must not advertise: {cols:?}"),
                            }
                            match core.execute_prepared_in_txn(
                                &ctx("alice"),
                                &mut s,
                                &mut txn,
                                &r,
                                &parsed,
                            ) {
                                Err(e) => codes.push(format!("execute {}: {e}", e.wire_code())),
                                Ok(o) => panic!("extended execute must be rejected: {o:?}"),
                            }
                        }
                    },
                }
            }
        }
        assert!(!codes.is_empty());
        for c in &codes {
            assert!(
                c.contains(" 0A000: "),
                "parse_before_ddl={parse_before_ddl}: {c}"
            );
        }
        let _ = run(&core, "alice", &mut s, &mut txn, "ROLLBACK");
        assert_eq!(count(&core, &mut s, "SELECT id FROM t"), 3);
        // 台帳は残らない（同じ ID を別の文で使える）。
        auto_ok(
            &core,
            "alice",
            &mut s,
            "INSERT INTO t (id, body) VALUES (50, 'z') USING OPERATION_ID 'ext-1'",
        );
    }
}

// 他テナントの行は触らず、他テナントの定義・行の有無で alice の応答が変わらない。
#[test]
fn three_tenants_do_not_cross_through_data_modifying_cte() {
    let mut results = Vec::new();
    for with_others in [false, true] {
        let (core, _g) = new_core(&format!("sql3967-tenants-{with_others}"));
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
            "WITH d AS (UPDATE t SET extra = 'A' WHERE id IN (SELECT id FROM u) RETURNING id, extra) \
             SELECT id, extra FROM d ORDER BY id LIMIT 10",
        ));
        assert!(!r.starts_with("ERR"), "{r}");
        results.push(r);
        results.push(show(run(
            &core,
            "alice",
            &mut s,
            &mut txn,
            "WITH d AS (DELETE FROM t WHERE id > 8 RETURNING id) SELECT id FROM t ORDER BY id LIMIT 10",
        )));
        run_ok(&core, "alice", &mut s, &mut txn, "COMMIT");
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
            "WITH d AS (DELETE FROM nope WHERE id >= 1 AND id <= 1 RETURNING id) SELECT id FROM d LIMIT 10",
        )));
    }
    assert_eq!(results[0], results[3]);
    assert_eq!(results[1], results[4]);
    assert_eq!(results[2], results[5]);
    assert!(results[2].starts_with("ERR 42P01"), "{}", results[2]);
}

// 未コミットの変更（同じ Tx で作った表・書いた行）は、他セッション・他テナントから見えない。
#[test]
fn uncommitted_changes_are_invisible_to_other_sessions() {
    let (core, _g) = new_core("sql3967-invisible");
    seed(&core);
    let mut s = ddl_session();
    let mut txn = core.new_session_transaction();
    run_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    run_ok(&core, "alice", &mut s, &mut txn, NEW_N);
    run_ok(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "WITH d AS (INSERT INTO n (id, body) VALUES (1, 'secret') RETURNING id) SELECT id FROM d LIMIT 10",
    );
    let mut other = ddl_session();
    for tenant in ["alice", "bob"] {
        let r = auto(&core, tenant, &mut other, "SELECT id, body FROM n");
        assert!(r.starts_with("ERR 42P01"), "{tenant}: {r}");
    }
    run_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
}
