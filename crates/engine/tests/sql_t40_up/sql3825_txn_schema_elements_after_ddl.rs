//! DDL を積んだ Tx の要素つき `CREATE SCHEMA` の受理（SQL-80・TABLE-27 のポインタ、Issue #3825。設計記録:
//! `docs/design/explicit-transaction.md`「#3825 の実装記録」）の結合テスト。
//!
//! 各ケースを「同じ DDL を autocommit で確定させた世界の、DDL を積んでいない Tx」（オラクル）と比べ、
//! 絶対値（SQLSTATE）も固定する。残る拒否は固定文言の `0A000` で、対象名・他テナントの有無を含まない。

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::exec::Cell;
use engine::sql::mode::SessionState;
use engine::sql::transaction::SessionTransaction;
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

/// 1 文の観測値（成功は `Ok`、失敗は SQLSTATE と文言）。
#[derive(Debug, PartialEq, Eq, Clone)]
enum Obs {
    Ok,
    Err(&'static str, String),
}

fn obs_of<T>(r: Result<T, SqlSurfaceError>) -> Obs {
    match r {
        Ok(_) => Obs::Ok,
        Err(e) => Obs::Err(e.wire_code(), e.to_string()),
    }
}

fn auto_as(core: &EngineCore, tenant: &str, sql: &str) -> Obs {
    obs_of(core.execute_sql_in_session(&ctx(tenant), &mut ddl_session(), sql))
}

fn auto_ok(core: &EngineCore, tenant: &str, sql: &str) {
    assert_eq!(auto_as(core, tenant, sql), Obs::Ok, "{sql}");
}

fn code(o: &Obs) -> &str {
    match o {
        Obs::Ok => "ok",
        Obs::Err(c, _) => c,
    }
}

fn tx_as<'a>(
    core: &'a EngineCore,
    tenant: &str,
    s: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> Obs {
    obs_of(core.execute_sql_in_txn(&ctx(tenant), s, txn, sql))
}

fn tx_ok<'a>(
    core: &'a EngineCore,
    s: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) {
    assert_eq!(tx_as(core, "alice", s, txn, sql), Obs::Ok, "{sql}");
}

fn cell_i64(cell: &Cell) -> i64 {
    match cell {
        Cell::SignedInteger(v) => *v,
        Cell::Integer(v) => *v as i64,
        other => panic!("integer cell expected: {other:?}"),
    }
}

fn ints(core: &EngineCore, tenant: &str, sql: &str) -> Vec<i64> {
    let r = core
        .execute_sql(&ctx(tenant), sql)
        .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    let mut v: Vec<i64> = r.rows.iter().map(|row| cell_i64(&row.cells[0])).collect();
    v.sort();
    v
}

const CREATE_T: &str = "CREATE TABLE t (id BIGINT PRIMARY KEY, n BIGINT)";

/// 対象の世界: DDL を同じ Tx に積んでから 1 文を流し、成功なら COMMIT する。
fn target(label: &str, pre: &[&str], stmt: &str) -> (EngineCore, CleanupGuard, Obs) {
    let (core, g) = new_core(label);
    auto_ok(&core, "alice", "CREATE SCHEMA other");
    let mut s = ddl_session();
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    for d in pre {
        tx_ok(&core, &mut s, &mut txn, d);
    }
    let obs = tx_as(&core, "alice", &mut s, &mut txn, stmt);
    if obs == Obs::Ok {
        tx_ok(&core, &mut s, &mut txn, "COMMIT");
    } else {
        let _ = tx_as(&core, "alice", &mut s, &mut txn, "ROLLBACK");
    }
    (core, g, obs)
}

/// オラクルの世界: DDL を autocommit で確定してから、DDL なしの Tx で同じ 1 文を流す。
fn oracle(label: &str, pre: &[&str], stmt: &str) -> (EngineCore, CleanupGuard, Obs) {
    let (core, g) = new_core(label);
    auto_ok(&core, "alice", "CREATE SCHEMA other");
    for d in pre {
        auto_ok(&core, "alice", d);
    }
    let mut s = ddl_session();
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    let obs = tx_as(&core, "alice", &mut s, &mut txn, stmt);
    if obs == Obs::Ok {
        tx_ok(&core, &mut s, &mut txn, "COMMIT");
    } else {
        let _ = tx_as(&core, "alice", &mut s, &mut txn, "ROLLBACK");
    }
    (core, g, obs)
}

/// (ケース名, 先行する DDL, 1 文, 期待する SQLSTATE（成功は "ok"）)
type Case = (
    &'static str,
    &'static [&'static str],
    &'static str,
    &'static str,
);

const OT: &str = "CREATE TABLE other.t (id BIGINT PRIMARY KEY, n BIGINT)";

const CASES: &[Case] = &[
    (
        "nextval default over sequence created in tx",
        &["CREATE SEQUENCE other.q"],
        "CREATE SCHEMA s CREATE TABLE c (id BIGINT DEFAULT nextval('other.q') PRIMARY KEY)",
        "ok",
    ),
    (
        "view over table created in tx",
        &[OT],
        "CREATE SCHEMA s CREATE VIEW v AS SELECT id FROM other.t",
        "ok",
    ),
    (
        "table with fk to table created in tx",
        &[OT],
        "CREATE SCHEMA s CREATE TABLE c (id BIGINT PRIMARY KEY, p BIGINT REFERENCES other.t (id))",
        "ok",
    ),
    (
        "view over added column",
        &[OT, "ALTER TABLE other.t ADD COLUMN m BIGINT"],
        "CREATE SCHEMA s CREATE VIEW v AS SELECT id, m FROM other.t",
        "ok",
    ),
    (
        "view after index",
        &[OT, "CREATE INDEX t_n ON other.t (n)"],
        "CREATE SCHEMA s CREATE VIEW v AS SELECT id FROM other.t",
        "ok",
    ),
    (
        "missing schema qualifier",
        &[OT],
        "CREATE SCHEMA s CREATE VIEW v AS SELECT id FROM nosuch.t",
        "3F000",
    ),
    (
        "existing schema name",
        &[OT],
        "CREATE SCHEMA other CREATE VIEW v AS SELECT id FROM other.t",
        "42P06",
    ),
    (
        "duplicate element name",
        &[OT],
        "CREATE SCHEMA s CREATE TABLE a (id BIGINT PRIMARY KEY) CREATE TABLE a (id BIGINT PRIMARY KEY)",
        "42P07",
    ),
    (
        "element refers to public table",
        &[CREATE_T],
        "CREATE SCHEMA s CREATE VIEW v AS SELECT id FROM public.t",
        "42501",
    ),
];

#[test]
fn accepted_and_rejected_forms_match_the_oracle() {
    for (i, (name, pre, stmt, expected)) in CASES.iter().enumerate() {
        let (_c1, _g1, got) = target(&format!("sql3825-t{i}"), pre, stmt);
        let (_c2, _g2, want) = oracle(&format!("sql3825-o{i}"), pre, stmt);
        assert_eq!(got, want, "{name}");
        assert_eq!(code(&got), *expected, "{name}: {got:?}");
    }
}

#[test]
fn unqualified_name_does_not_fall_back_to_public() {
    let (core, _g) = new_core("sql3825-fail-open");
    auto_ok(&core, "alice", "CREATE SCHEMA other");
    auto_ok(&core, "alice", CREATE_T);
    auto_ok(
        &core,
        "alice",
        "INSERT INTO t (id, n) VALUES (1, 10) USING OPERATION_ID 'op-p'",
    );
    let mut s = ddl_session();
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    tx_ok(&core, &mut s, &mut txn, "SET search_path = other, public");
    tx_ok(
        &core,
        &mut s,
        &mut txn,
        "CREATE TABLE other.t (id BIGINT PRIMARY KEY, n BIGINT)",
    );
    tx_ok(
        &core,
        &mut s,
        &mut txn,
        "CREATE SCHEMA s CREATE VIEW v AS SELECT id FROM t",
    );
    tx_ok(&core, &mut s, &mut txn, "COMMIT");
    auto_ok(
        &core,
        "alice",
        "INSERT INTO other.t (id, n) VALUES (2, 20) USING OPERATION_ID 'op-o'",
    );
    // ビューは other.t（2 行目だけ）へ束縛され、public.t（1 行目）へは落ちない。
    assert_eq!(ints(&core, "alice", "SELECT id FROM s.v"), vec![2]);
}

#[test]
fn commit_makes_objects_usable_and_rollback_leaves_nothing() {
    let (core, _g) = new_core("sql3825-commit-rollback");
    let stmt = "CREATE SCHEMA s CREATE TABLE c (id BIGINT PRIMARY KEY, n BIGINT) \
                CREATE VIEW v AS SELECT id FROM c";
    let mut s = ddl_session();
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    tx_ok(&core, &mut s, &mut txn, CREATE_T);
    tx_ok(&core, &mut s, &mut txn, stmt);
    tx_ok(&core, &mut s, &mut txn, "ROLLBACK");
    assert_eq!(code(&auto_as(&core, "alice", "DROP SCHEMA s")), "3F000");
    assert_eq!(code(&auto_as(&core, "alice", "SELECT id FROM t")), "42P01");

    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    tx_ok(&core, &mut s, &mut txn, CREATE_T);
    tx_ok(&core, &mut s, &mut txn, stmt);
    tx_ok(&core, &mut s, &mut txn, "COMMIT");
    auto_ok(
        &core,
        "alice",
        "INSERT INTO s.c (id, n) VALUES (7, 1) USING OPERATION_ID 'op-c'",
    );
    assert_eq!(ints(&core, "alice", "SELECT id FROM s.v"), vec![7]);
    auto_ok(&core, "alice", "SELECT id FROM t");
}

#[test]
fn rollback_to_savepoint_leaves_no_partial_schema() {
    let (core, _g) = new_core("sql3825-rollback-to");
    // (a) 成功した要素つき作成を ROLLBACK TO で戻す。
    let mut s = ddl_session();
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    tx_ok(&core, &mut s, &mut txn, CREATE_T);
    tx_ok(&core, &mut s, &mut txn, "SAVEPOINT p");
    tx_ok(
        &core,
        &mut s,
        &mut txn,
        "CREATE SCHEMA s CREATE TABLE c (id BIGINT PRIMARY KEY)",
    );
    tx_ok(&core, &mut s, &mut txn, "ROLLBACK TO p");
    tx_ok(&core, &mut s, &mut txn, "COMMIT");
    auto_ok(&core, "alice", "SELECT id FROM t");
    assert_eq!(code(&auto_as(&core, "alice", "DROP SCHEMA s")), "3F000");

    // (b) 作成中の失敗（2 つ目の要素の 42P07）の後の ROLLBACK TO。
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    tx_ok(
        &core,
        &mut s,
        &mut txn,
        "CREATE TABLE u (id BIGINT PRIMARY KEY)",
    );
    tx_ok(&core, &mut s, &mut txn, "SAVEPOINT p");
    let dup = tx_as(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "CREATE SCHEMA s CREATE TABLE a (id BIGINT PRIMARY KEY) CREATE TABLE a (id BIGINT PRIMARY KEY)",
    );
    assert_eq!(code(&dup), "42P07");
    tx_ok(&core, &mut s, &mut txn, "ROLLBACK TO p");
    tx_ok(&core, &mut s, &mut txn, "COMMIT");
    auto_ok(&core, "alice", "SELECT id FROM u");
    assert_eq!(code(&auto_as(&core, "alice", "DROP SCHEMA s")), "3F000");

    // (c) 事前検査の失敗（3F000）の後も Tx は継続できる。
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    tx_ok(
        &core,
        &mut s,
        &mut txn,
        "CREATE TABLE w (id BIGINT PRIMARY KEY)",
    );
    tx_ok(&core, &mut s, &mut txn, "SAVEPOINT p");
    let miss = tx_as(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "CREATE SCHEMA s CREATE VIEW v AS SELECT id FROM nosuch.t",
    );
    assert_eq!(code(&miss), "3F000");
    tx_ok(&core, &mut s, &mut txn, "ROLLBACK TO p");
    tx_ok(&core, &mut s, &mut txn, "COMMIT");
    auto_ok(&core, "alice", "SELECT id FROM w");
}

// intentional: docs/design/explicit-transaction.md
#[test]
fn statements_after_creation_stay_closed() {
    let (core, _g) = new_core("sql3825-after");
    let mut s = ddl_session();
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    tx_ok(&core, &mut s, &mut txn, CREATE_T);
    tx_ok(
        &core,
        &mut s,
        &mut txn,
        "CREATE SCHEMA s CREATE TABLE c (id BIGINT PRIMARY KEY)",
    );
    let again = tx_as(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "CREATE SCHEMA s2 CREATE TABLE c (id BIGINT PRIMARY KEY)",
    );
    assert_eq!(code(&again), "0A000");
    let _ = tx_as(&core, "alice", &mut s, &mut txn, "ROLLBACK");
}

// tracked: #4339
// intentional: docs/design/explicit-transaction.md
#[test]
fn blocked_prerequisites_keep_a_fixed_message() {
    const STMT: &str = "CREATE SCHEMA s CREATE TABLE c (id BIGINT PRIMARY KEY)";
    let blocked: &[&[&str]] = &[
        &["CREATE ROLE r"],
        &[CREATE_T, "ALTER TABLE t RENAME TO t2"],
        &["CREATE SCHEMA first"],
    ];
    let mut messages = Vec::new();
    for (i, pre) in blocked.iter().enumerate() {
        let (core, _g) = new_core(&format!("sql3825-blocked{i}"));
        let mut s = ddl_session();
        let mut txn = core.new_session_transaction();
        tx_ok(&core, &mut s, &mut txn, "BEGIN");
        for d in *pre {
            let _ = tx_as(&core, "alice", &mut s, &mut txn, d);
        }
        match tx_as(&core, "alice", &mut s, &mut txn, STMT) {
            Obs::Err("0A000", m) => messages.push(m),
            other => panic!("{pre:?}: {other:?}"),
        }
        let _ = tx_as(&core, "alice", &mut s, &mut txn, "ROLLBACK");
    }
    assert!(
        messages.iter().all(|m| m == &messages[0]),
        "fixed message: {messages:?}"
    );
}

/// `CREATE FUNCTION` の後の要素つき `CREATE SCHEMA` は受理する（Issue #4350）。
#[test]
fn schema_with_elements_is_accepted_after_create_function() {
    let (core, _g) = new_core("sql3825-fn");
    let mut s = ddl_session();
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    tx_ok(
        &core,
        &mut s,
        &mut txn,
        "CREATE FUNCTION f() RETURNS BIGINT LANGUAGE SQL AS 'SELECT 1'",
    );
    tx_ok(
        &core,
        &mut s,
        &mut txn,
        "CREATE SCHEMA s CREATE TABLE c (id BIGINT PRIMARY KEY)",
    );
    let _ = tx_as(&core, "alice", &mut s, &mut txn, "ROLLBACK");
}

#[test]
fn session_without_ddl_privilege_gets_42501_before_anything_else() {
    let (core, _g) = new_core("sql3825-privilege");
    let mut s = ddl_session();
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    tx_ok(&core, &mut s, &mut txn, CREATE_T);
    let mut plain = SessionState::default();
    let o = tx_as(
        &core,
        "alice",
        &mut plain,
        &mut txn,
        "CREATE SCHEMA s CREATE VIEW v AS SELECT id FROM t",
    );
    assert_eq!(code(&o), "42501");
    let _ = tx_as(&core, "alice", &mut s, &mut txn, "ROLLBACK");
}

#[test]
fn tenants_do_not_observe_each_other() {
    let (core, _g) = new_core("sql3825-tenants");
    auto_ok(&core, "bob", "CREATE SCHEMA s");
    auto_ok(&core, "bob", "CREATE SCHEMA other");
    auto_ok(
        &core,
        "bob",
        "CREATE TABLE s.t (id BIGINT PRIMARY KEY, n BIGINT)",
    );
    auto_ok(
        &core,
        "bob",
        "INSERT INTO s.t (id, n) VALUES (9, 9) USING OPERATION_ID 'op-b'",
    );

    // alice は bob と同名の s を作れる。bob の other は alice からは不在と同じ。
    let mut s = ddl_session();
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    tx_ok(&core, &mut s, &mut txn, CREATE_T);
    let miss = tx_as(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "CREATE SCHEMA a1 CREATE VIEW v AS SELECT id FROM other.t",
    );
    let _ = tx_as(&core, "alice", &mut s, &mut txn, "ROLLBACK");

    // bob が other を持たない世界と文言が同一。
    let (core2, _g2) = new_core("sql3825-tenants-empty");
    let mut s2 = ddl_session();
    let mut txn2 = core2.new_session_transaction();
    tx_ok(&core2, &mut s2, &mut txn2, "BEGIN");
    tx_ok(&core2, &mut s2, &mut txn2, CREATE_T);
    let miss2 = tx_as(
        &core2,
        "alice",
        &mut s2,
        &mut txn2,
        "CREATE SCHEMA a1 CREATE VIEW v AS SELECT id FROM other.t",
    );
    assert_eq!(miss, miss2);
    assert_eq!(code(&miss), "3F000");

    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    tx_ok(&core, &mut s, &mut txn, CREATE_T);
    tx_ok(
        &core,
        &mut s,
        &mut txn,
        "CREATE SCHEMA s CREATE TABLE c (id BIGINT PRIMARY KEY)",
    );
    tx_ok(&core, &mut s, &mut txn, "COMMIT");
    assert_eq!(ints(&core, "bob", "SELECT id FROM s.t"), vec![9]);
    assert_eq!(code(&auto_as(&core, "carol", "DROP SCHEMA s")), "3F000");
    auto_ok(&core, "alice", "SELECT id FROM s.c");
    assert_eq!(code(&auto_as(&core, "bob", "SELECT id FROM s.c")), "42P01");
}

/// ENUM 型の解決（作成本体の読み取り元）。同じ Tx で作った型を使え、DDL を積んでいない Tx と結果が一致する。
#[test]
fn enum_column_over_type_created_in_the_txn_matches_the_oracle() {
    const PRE: &[&str] = &[
        "SET search_path = other, public",
        "CREATE TYPE other.mood AS ENUM ('a', 'b')",
    ];
    const STMT: &str = "CREATE SCHEMA s CREATE TABLE c (id BIGINT PRIMARY KEY, m mood, k mood[])";
    let (core, _g) = new_core("sql3825-enum-tx");
    auto_ok(&core, "alice", "CREATE SCHEMA other");
    let mut s = ddl_session();
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    for d in PRE {
        tx_ok(&core, &mut s, &mut txn, d);
    }
    let got = tx_as(&core, "alice", &mut s, &mut txn, STMT);
    tx_ok(&core, &mut s, &mut txn, "COMMIT");

    let (core2, _g2) = new_core("sql3825-enum-oracle");
    auto_ok(&core2, "alice", "CREATE SCHEMA other");
    let mut s2 = ddl_session();
    let mut txn2 = core2.new_session_transaction();
    tx_ok(&core2, &mut s2, &mut txn2, "BEGIN");
    for d in &PRE[..1] {
        tx_ok(&core2, &mut s2, &mut txn2, d);
    }
    tx_ok(&core2, &mut s2, &mut txn2, "COMMIT");
    auto_ok(&core2, "alice", PRE[1]);
    let mut txn2 = core2.new_session_transaction();
    tx_ok(&core2, &mut s2, &mut txn2, "BEGIN");
    let want = tx_as(&core2, "alice", &mut s2, &mut txn2, STMT);
    tx_ok(&core2, &mut s2, &mut txn2, "COMMIT");
    assert_eq!(got, want);
    assert_eq!(got, Obs::Ok);
    auto_ok(&core, "alice", "SELECT id FROM s.c");
}
