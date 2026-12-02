//! 明示トランザクションで `public` の ENUM 型の `DROP TYPE` を積んだ後の参照
//! （SQL-80・SQL-23・TABLE-14・TABLE-27・TASK-349 のポインタ、Issue #3781。設計記録:
//! `docs/design/explicit-transaction.md`「#3781 の実装記録」）の結合テスト。
//!
//! 比較対象の世界は、同じ DDL を autocommit で先に確定させ、DDL を積まない Tx で同じ文を流す世界。
//! Tx 内の世界は、結果・タグ・SQLSTATE・文言が比較対象の世界と一致し、巻き戻しと COMMIT の後の状態も揃う。
//! 残す拒否（SCHEMA 配下の `DROP TYPE`〔#3699〕・`RENAME TO`〔#3782〕）は固定文言の `0A000` である。

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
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
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider))
        .with_write_lock_wait(std::time::Duration::from_millis(150));
    (core, CleanupGuard(path))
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

fn rows_of(cells: &[engine::sql::exec::ResultRow]) -> Vec<Vec<String>> {
    cells
        .iter()
        .map(|row| row.cells.iter().map(|c| format!("{c:?}")).collect())
        .collect()
}

/// 結果の簡約（値・タグ・SQLSTATE と文言。比較対象の世界との一致に使う）。
fn reduce(r: Result<SqlOutcome, SqlSurfaceError>) -> String {
    match r {
        Ok(SqlOutcome::Query(q)) => format!("rows:{:?}", rows_of(&q.rows)),
        Ok(SqlOutcome::Returning(q)) => format!("ret:{:?}", rows_of(&q.result.rows)),
        Ok(other) => format!("ok:{other:?}"),
        Err(e) => format!("{}:{e}", e.wire_code()),
    }
}

fn auto(core: &EngineCore, tenant: &str, sql: &str) -> Result<SqlOutcome, SqlSurfaceError> {
    core.execute_sql_in_session(&ctx(tenant), &mut ddl_session(), sql)
}

fn auto_ok(core: &EngineCore, tenant: &str, sql: &str) {
    auto(core, tenant, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
}

fn tx<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> Result<SqlOutcome, SqlSurfaceError> {
    core.execute_sql_in_txn(&ctx("alice"), session, txn, sql)
}

fn tx_ok<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) {
    tx(core, session, txn, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
}

fn tx_code<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> &'static str {
    tx(core, session, txn, sql).expect_err(sql).wire_code()
}

const SETUP: &[&str] = &[
    "CREATE TYPE mood AS ENUM ('a', 'b')",
    "CREATE TYPE mood2 AS ENUM ('x', 'y')",
    "CREATE TABLE p (id BIGINT PRIMARY KEY, n BIGINT)",
    "CREATE TABLE em (id BIGINT PRIMARY KEY, c mood2)",
    "CREATE TABLE plain (id BIGINT PRIMARY KEY)",
    "CREATE TABLE sqt (id SERIAL PRIMARY KEY, v BIGINT)",
    "INSERT INTO em (id, c) VALUES (1, 'x'), (2, 'y')",
];

fn world(label: &str) -> (EngineCore, CleanupGuard) {
    let (core, g) = new_core(label);
    for q in SETUP {
        auto_ok(&core, "alice", q);
    }
    (core, g)
}

/// DROP TYPE の後に流す文（型名を使う文・他の型の列・組み込み型の表・採番）。
fn follow_ups() -> Vec<String> {
    [
        "CREATE TABLE x (id BIGINT PRIMARY KEY, c mood)",
        "ALTER TABLE p ADD COLUMN c mood",
        "ALTER TABLE p ADD COLUMN c mood2",
        "SELECT 'a'::mood",
        "SELECT id, c FROM em ORDER BY c",
        "SELECT id FROM em WHERE c = 'x'",
        "SELECT id FROM p",
        "INSERT INTO em (id, c) VALUES (3, 'x') USING OPERATION_ID 'f1'",
        "INSERT INTO em (id, c) VALUES (3, 'zz') USING OPERATION_ID 'f2'",
        "INSERT INTO p (id, n) VALUES (1, 1) USING OPERATION_ID 'f3'",
        "INSERT INTO sqt (v) VALUES (1) RETURNING id USING OPERATION_ID 'f4'",
        "UPDATE em SET c = 'y' WHERE id = 1",
        "DELETE FROM em WHERE id = 1",
        "TRUNCATE TABLE em",
        "TRUNCATE TABLE plain",
        "INSERT INTO plain SELECT id FROM p",
        "EXPLAIN SELECT id, c FROM em",
        "EXPLAIN INSERT INTO sqt (v) VALUES (1)",
        "SELECT lastval()",
        "INSERT INTO p (id, n) VALUES (7, nextval('sqt_id_seq')) RETURNING n USING OPERATION_ID 'op-7'",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}

const DDLS: &[&str] = &[
    "DROP TYPE mood",
    "DROP TYPE IF EXISTS mood",
    "DROP TYPE IF EXISTS nosuch",
];

/// 各 DDL・各後続文について、Tx 内の世界の応答が比較対象の世界と一致する（結果・タグ・SQLSTATE・文言）。
#[test]
fn follow_ups_match_the_committed_oracle() {
    let mut accepted = 0usize;
    for ddl in DDLS {
        for q in follow_ups() {
            let (oracle, _g0) = world("sql3781-oracle");
            auto_ok(&oracle, "alice", ddl);
            let mut os = ddl_session();
            let mut otxn = oracle.new_session_transaction();
            tx_ok(&oracle, &mut os, &mut otxn, "BEGIN");
            let want = reduce(tx(&oracle, &mut os, &mut otxn, &q));

            let (core, _g1) = world("sql3781-tx");
            let mut s = ddl_session();
            let mut txn = core.new_session_transaction();
            tx_ok(&core, &mut s, &mut txn, "BEGIN");
            tx_ok(&core, &mut s, &mut txn, ddl);
            let got = reduce(tx(&core, &mut s, &mut txn, &q));
            assert_eq!(got, want, "{ddl} / {q}");
            if !got.contains("after DDL inside a transaction block") {
                accepted += 1;
            }
        }
    }
    // 固定文言の拒否で閉じていない（受理側へ倒れている）。
    assert!(accepted > DDLS.len() * 15, "accepted={accepted}");
}

/// 絶対値の固定: 消えた型は `42704`、他の型の列・組み込み型の表は読み書きできる。
#[test]
fn absolute_responses_after_the_drop() {
    let (core, _g) = world("sql3781-abs");
    let mut s = ddl_session();
    let mut txn = core.new_session_transaction();
    for (q, code) in [
        ("CREATE TABLE x (id BIGINT PRIMARY KEY, c mood)", "42704"),
        ("ALTER TABLE p ADD COLUMN c mood", "42704"),
        ("SELECT 'a'::mood", "42704"),
    ] {
        tx_ok(&core, &mut s, &mut txn, "BEGIN");
        tx_ok(&core, &mut s, &mut txn, "DROP TYPE mood");
        assert_eq!(tx_code(&core, &mut s, &mut txn, q), code, "{q}");
        assert_eq!(txn.status(), TransactionStatus::Failed, "{q}");
        tx_ok(&core, &mut s, &mut txn, "ROLLBACK");
    }
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    tx_ok(&core, &mut s, &mut txn, "DROP TYPE mood");
    let r = reduce(tx(&core, &mut s, &mut txn, "SELECT id FROM em ORDER BY id"));
    assert!(r.starts_with("rows:"), "{r}");
    tx_ok(
        &core,
        &mut s,
        &mut txn,
        "INSERT INTO em (id, c) VALUES (3, 'y') USING OPERATION_ID 'a1'",
    );
    tx_ok(
        &core,
        &mut s,
        &mut txn,
        "INSERT INTO p (id, n) VALUES (1, 1) USING OPERATION_ID 'a2'",
    );
    assert_eq!(txn.status(), TransactionStatus::InTransaction);
    tx_ok(&core, &mut s, &mut txn, "ROLLBACK");
}

const RECREATE: [&str; 4] = [
    "DROP TYPE mood",
    "CREATE TYPE mood AS ENUM ('z', 'y', 'x')",
    "CREATE TABLE x (id BIGINT PRIMARY KEY, c mood)",
    "INSERT INTO x (id, c) VALUES (1, 'x'), (2, 'z'), (3, 'y') USING OPERATION_ID 'r1'",
];

/// 再作成: 同じ Tx で作り直した型は新しい値の集合・並び順を指し、旧定義を読まない。
#[test]
fn recreated_type_uses_the_new_definition() {
    // 旧だけにあるラベルは `22P02`。
    let (core, _g) = world("sql3781-recreate");
    let mut s = ddl_session();
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    for d in RECREATE {
        tx_ok(&core, &mut s, &mut txn, d);
    }
    assert_eq!(
        tx_code(
            &core,
            &mut s,
            &mut txn,
            "INSERT INTO x (id, c) VALUES (4, 'a') USING OPERATION_ID 'r2'"
        ),
        "22P02"
    );
    assert_eq!(txn.status(), TransactionStatus::Failed);
    tx_ok(&core, &mut s, &mut txn, "ROLLBACK");

    // 並び順（新定義は z < y < x）と等値比較は、比較対象の世界と一致する。
    for q in [
        "SELECT id FROM x ORDER BY c",
        "SELECT id FROM x WHERE c = 'x' ORDER BY id",
    ] {
        let (oracle, _g0) = world("sql3781-rc-o");
        for d in RECREATE {
            auto_ok(&oracle, "alice", d);
        }
        let mut os = ddl_session();
        let mut otxn = oracle.new_session_transaction();
        tx_ok(&oracle, &mut os, &mut otxn, "BEGIN");
        let want = reduce(tx(&oracle, &mut os, &mut otxn, q));

        let (core, _g1) = world("sql3781-rc-t");
        let mut s = ddl_session();
        let mut txn = core.new_session_transaction();
        tx_ok(&core, &mut s, &mut txn, "BEGIN");
        for d in RECREATE {
            tx_ok(&core, &mut s, &mut txn, d);
        }
        let got = reduce(tx(&core, &mut s, &mut txn, q));
        assert_eq!(got, want, "{q}");
        assert!(got.starts_with("rows:"), "{got}");
    }
    // 絶対値: ORDER BY c は 2(z), 3(y), 1(x)。
    let (core, _g) = world("sql3781-rc-abs");
    let mut s = ddl_session();
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    for d in RECREATE {
        tx_ok(&core, &mut s, &mut txn, d);
    }
    let r = reduce(tx(&core, &mut s, &mut txn, "SELECT id FROM x ORDER BY c"));
    let digits: String = r.chars().filter(char::is_ascii_digit).collect();
    assert_eq!(digits, "231", "{r}");
}

/// 依存列の残る型の `DROP TYPE` は比較対象の世界と同じ `2BP01` で、Tx は `Failed`、`ROLLBACK TO` で復帰する。
#[test]
fn dependent_column_fails_like_autocommit_and_recovers() {
    let (oracle, _g0) = world("sql3781-dep-o");
    let want = reduce(auto(&oracle, "alice", "DROP TYPE mood2"));
    assert!(want.starts_with("2BP01"), "{want}");

    let (core, _g) = world("sql3781-dep");
    let mut s = ddl_session();
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    tx_ok(&core, &mut s, &mut txn, "SAVEPOINT sp");
    let got = reduce(tx(&core, &mut s, &mut txn, "DROP TYPE mood2"));
    assert_eq!(got, want);
    assert_eq!(txn.status(), TransactionStatus::Failed);
    tx_ok(&core, &mut s, &mut txn, "ROLLBACK TO sp");
    assert_eq!(txn.status(), TransactionStatus::InTransaction);
    tx_ok(&core, &mut s, &mut txn, "ROLLBACK");
    assert!(reduce(auto(&core, "alice", "SELECT id FROM em")).starts_with("rows:"));
}

/// 列を落としてから型を作り直す形: 旧ラベルは `22P02`、新ラベルは受理され、比較対象の世界と一致する。
#[test]
fn drop_column_then_recreate_type_matches_the_oracle() {
    let prep = [
        "ALTER TABLE e DROP COLUMN c",
        "DROP TYPE mood",
        "CREATE TYPE mood AS ENUM ('z', 'y')",
        "ALTER TABLE e ADD COLUMN c mood",
    ];
    let probes = [
        "INSERT INTO e (id, c) VALUES (2, 'a') USING OPERATION_ID 'o1'",
        "INSERT INTO e (id, c) VALUES (2, 'z') USING OPERATION_ID 'o2'",
        "SELECT id, c FROM e ORDER BY id",
    ];
    let mk = |label: &str| {
        let (core, g) = new_core(label);
        auto_ok(&core, "alice", "CREATE TYPE mood AS ENUM ('a', 'b')");
        auto_ok(
            &core,
            "alice",
            "CREATE TABLE e (id BIGINT PRIMARY KEY, c mood)",
        );
        auto_ok(
            &core,
            "alice",
            "INSERT INTO e (id, c) VALUES (1, 'a') USING OPERATION_ID 'o0'",
        );
        (core, g)
    };
    for q in probes {
        let (oracle, _g0) = mk("sql3781-dc-o");
        for d in prep {
            auto_ok(&oracle, "alice", d);
        }
        let mut os = ddl_session();
        let mut otxn = oracle.new_session_transaction();
        tx_ok(&oracle, &mut os, &mut otxn, "BEGIN");
        let want = reduce(tx(&oracle, &mut os, &mut otxn, q));

        let (core, _g1) = mk("sql3781-dc-t");
        let mut s = ddl_session();
        let mut txn = core.new_session_transaction();
        tx_ok(&core, &mut s, &mut txn, "BEGIN");
        for d in prep {
            tx_ok(&core, &mut s, &mut txn, d);
        }
        assert_eq!(reduce(tx(&core, &mut s, &mut txn, q)), want, "{q}");
    }
    let (core, _g) = mk("sql3781-dc-abs");
    let mut s = ddl_session();
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    for d in prep {
        tx_ok(&core, &mut s, &mut txn, d);
    }
    assert_eq!(tx_code(&core, &mut s, &mut txn, probes[0]), "22P02");
}

/// `search_path` の後順位の SCHEMA に同名の型があるとき、`public.mood` の DROP の後の参照は比較対象の世界と一致する。
#[test]
fn search_path_falls_through_to_a_later_schema_type() {
    for path in ["public, s", "s, public"] {
        for q in [
            "CREATE TABLE x (id BIGINT PRIMARY KEY, c mood)",
            "ALTER TABLE p ADD COLUMN c mood",
            "SELECT 'a'::mood",
            "SELECT id FROM em",
        ] {
            let prep = |core: &EngineCore| {
                auto_ok(core, "alice", "CREATE SCHEMA s");
                auto_ok(core, "alice", "CREATE TYPE s.mood AS ENUM ('q', 'r')");
            };
            let (oracle, _g0) = world("sql3781-sp-o");
            prep(&oracle);
            auto_ok(&oracle, "alice", "DROP TYPE public.mood");
            let mut os = ddl_session();
            let mut otxn = oracle.new_session_transaction();
            tx_ok(&oracle, &mut os, &mut otxn, "BEGIN");
            tx_ok(
                &oracle,
                &mut os,
                &mut otxn,
                &format!("SET search_path = {path}"),
            );
            let want = reduce(tx(&oracle, &mut os, &mut otxn, q));

            let (core, _g1) = world("sql3781-sp-t");
            prep(&core);
            let mut s = ddl_session();
            let mut txn = core.new_session_transaction();
            tx_ok(&core, &mut s, &mut txn, "BEGIN");
            tx_ok(
                &core,
                &mut s,
                &mut txn,
                &format!("SET search_path = {path}"),
            );
            tx_ok(&core, &mut s, &mut txn, "DROP TYPE public.mood");
            let got = reduce(tx(&core, &mut s, &mut txn, q));
            assert_eq!(got, want, "{path} / {q}");
        }
    }
}

/// COMMIT・ROLLBACK・SAVEPOINT の前後と積み直し。
#[test]
fn commit_rollback_and_savepoints_around_the_drop() {
    let (core, _g) = world("sql3781-rb");
    let mut s = ddl_session();
    let mut txn = core.new_session_transaction();
    let mk = "CREATE TABLE x (id BIGINT PRIMARY KEY, c mood)";

    // ROLLBACK: 型は戻る。
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    tx_ok(&core, &mut s, &mut txn, "DROP TYPE mood");
    assert_eq!(tx_code(&core, &mut s, &mut txn, mk), "42704");
    tx_ok(&core, &mut s, &mut txn, "ROLLBACK");
    auto_ok(&core, "alice", mk);
    auto_ok(&core, "alice", "DROP TABLE x");

    // SAVEPOINT の前後への ROLLBACK TO と積み直し。
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    tx_ok(&core, &mut s, &mut txn, "SAVEPOINT a");
    tx_ok(&core, &mut s, &mut txn, "DROP TYPE mood");
    tx_ok(&core, &mut s, &mut txn, "SAVEPOINT b");
    tx_ok(&core, &mut s, &mut txn, "CREATE TYPE mood AS ENUM ('z')");
    assert_eq!(
        tx_code(&core, &mut s, &mut txn, "SELECT 'a'::mood"),
        "42704"
    );
    tx_ok(&core, &mut s, &mut txn, "ROLLBACK TO b");
    assert_eq!(tx_code(&core, &mut s, &mut txn, mk), "42704");
    tx_ok(&core, &mut s, &mut txn, "ROLLBACK TO b");
    tx_ok(&core, &mut s, &mut txn, "ROLLBACK TO a");
    tx_ok(&core, &mut s, &mut txn, mk);
    tx_ok(&core, &mut s, &mut txn, "DROP TABLE x");
    tx_ok(&core, &mut s, &mut txn, "DROP TYPE mood");
    tx_ok(&core, &mut s, &mut txn, "ROLLBACK");
    auto_ok(&core, "alice", mk);
    auto_ok(&core, "alice", "DROP TABLE x");

    // COMMIT: 公開される。
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    tx_ok(&core, &mut s, &mut txn, "DROP TYPE mood");
    tx_ok(
        &core,
        &mut s,
        &mut txn,
        "CREATE TYPE mood AS ENUM ('z', 'y')",
    );
    tx_ok(&core, &mut s, &mut txn, "COMMIT");
    auto_ok(&core, "alice", mk);
    auto_ok(
        &core,
        "alice",
        "INSERT INTO x (id, c) VALUES (1, 'z') USING OPERATION_ID 'c1'",
    );
    assert_eq!(
        auto(
            &core,
            "alice",
            "INSERT INTO x (id, c) VALUES (2, 'a') USING OPERATION_ID 'c2'"
        )
        .expect_err("old label")
        .wire_code(),
        "22P02"
    );
}

/// 3 テナント: alice の DROP は bob・carol の行・SCHEMA 配下の同名の型に触れず、alice の応答も変わらない。
#[test]
fn three_tenants_do_not_cross() {
    let run = |others: bool| -> Vec<String> {
        let (core, _g) = world("sql3781-tenants");
        if others {
            for t in ["bob", "carol"] {
                auto_ok(&core, t, "CREATE SCHEMA bs");
                auto_ok(&core, t, "CREATE TYPE bs.mood AS ENUM ('q')");
                auto_ok(
                    &core,
                    t,
                    "INSERT INTO em (id, c) VALUES (9, 'y') USING OPERATION_ID 'o9'",
                );
            }
        }
        let mut s = ddl_session();
        let mut txn = core.new_session_transaction();
        let mut out = Vec::new();
        for q in [
            "SELECT id, c FROM em ORDER BY id",
            "SELECT 'q'::bs.mood",
            "CREATE TABLE x (id BIGINT PRIMARY KEY, c bs.mood)",
            "CREATE TABLE x (id BIGINT PRIMARY KEY, c mood)",
            "INSERT INTO em (id, c) VALUES (3, 'x') USING OPERATION_ID 'o3'",
        ] {
            tx_ok(&core, &mut s, &mut txn, "BEGIN");
            tx_ok(&core, &mut s, &mut txn, "DROP TYPE mood");
            out.push(reduce(tx(&core, &mut s, &mut txn, q)));
            tx_ok(&core, &mut s, &mut txn, "ROLLBACK");
        }
        if others {
            for t in ["bob", "carol"] {
                let r = reduce(auto(&core, t, "SELECT id, c FROM em WHERE id = 9"));
                assert!(r.starts_with("rows:") && r.contains('9'), "{t}: {r}");
            }
        }
        out
    };
    assert_eq!(run(false), run(true));
}

/// 未コミットの DROP・再作成は別セッションから見えない（V4: ROLLBACK を繰り返しても write txn の内容が漏れない）。
/// COMMIT の後にだけ見える。
#[test]
fn uncommitted_drop_is_invisible_to_other_sessions() {
    let (core, _g) = new_core("sql3781-invisible");
    auto_ok(&core, "alice", "CREATE TYPE mood AS ENUM ('a', 'b')");
    auto_ok(
        &core,
        "alice",
        "CREATE TABLE e (id BIGINT PRIMARY KEY, c mood)",
    );
    auto_ok(
        &core,
        "alice",
        "INSERT INTO e (id, c) VALUES (1, 'a') USING OPERATION_ID 'v1'",
    );
    let mut s = ddl_session();
    let mut txn = core.new_session_transaction();
    let stack = [
        "ALTER TABLE e DROP COLUMN c",
        "DROP TYPE mood",
        "CREATE TYPE mood AS ENUM ('z')",
    ];
    for round in 0..3 {
        tx_ok(&core, &mut s, &mut txn, "BEGIN");
        for d in stack {
            tx_ok(&core, &mut s, &mut txn, d);
        }
        let r = reduce(auto(&core, "alice", "SELECT id, c FROM e"));
        assert!(r.starts_with("rows:") && r.contains('a'), "{round}: {r}");
        tx_ok(&core, &mut s, &mut txn, "ROLLBACK");
        let r = reduce(auto(&core, "alice", "SELECT id, c FROM e"));
        assert!(r.starts_with("rows:") && r.contains('a'), "{round}: {r}");
    }
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    for d in stack {
        tx_ok(&core, &mut s, &mut txn, d);
    }
    tx_ok(&core, &mut s, &mut txn, "COMMIT");
    assert!(reduce(auto(&core, "alice", "SELECT id FROM e")).starts_with("rows:"));
    assert_eq!(
        auto(&core, "alice", "SELECT c FROM e")
            .expect_err("dropped")
            .wire_code(),
        "42703"
    );
}

/// 確定済みカタログに残る旧型を、DROP の後の各文が引かない（消えた型は `42704`）。
#[test]
fn no_stale_catalog_path() {
    let (core, _g) = world("sql3781-stale");
    for q in [
        "CREATE TABLE x (id BIGINT PRIMARY KEY, c mood)",
        "ALTER TABLE p ADD COLUMN c mood",
        "SELECT 'a'::mood",
        "SELECT CAST('b' AS mood)",
    ] {
        let mut s = ddl_session();
        let mut txn = core.new_session_transaction();
        tx_ok(&core, &mut s, &mut txn, "BEGIN");
        tx_ok(&core, &mut s, &mut txn, "DROP TYPE mood");
        assert_eq!(tx_code(&core, &mut s, &mut txn, q), "42704", "{q}");
        tx_ok(&core, &mut s, &mut txn, "ROLLBACK");
    }
}

/// この形だけ印を変える: 残す拒否は固定文言の `0A000` のまま。文言は対象の有無で変わらず、名前を含まない。
// tracked: #3699, #3782
#[test]
fn only_this_form_changes_the_mark() {
    let (core, _g) = world("sql3781-keep");
    auto_ok(&core, "alice", "CREATE SCHEMA s");
    auto_ok(&core, "alice", "CREATE TYPE s.sm AS ENUM ('q')");
    let mut shown = Vec::new();
    for ddls in [
        vec!["DROP TYPE s.sm"],
        vec!["DROP TYPE s.nosuchtype"],
        vec!["ALTER TABLE plain RENAME TO plain2"],
    ] {
        let mut s = ddl_session();
        let mut txn = core.new_session_transaction();
        tx_ok(&core, &mut s, &mut txn, "BEGIN");
        // DDL 自体が拒否された形はその応答、受理された形は後続の SELECT の応答を見る。
        let mut r = String::new();
        for d in &ddls {
            r = reduce(tx(&core, &mut s, &mut txn, d));
        }
        if r.starts_with("ok:") {
            r = reduce(tx(&core, &mut s, &mut txn, "SELECT id FROM p"));
        }
        shown.push((ddls.join(";"), r));
        let _ = tx(&core, &mut s, &mut txn, "ROLLBACK");
    }
    for (d, r) in &shown {
        assert!(r.starts_with("0A000"), "{d}: {r}");
        assert!(!r.contains("sm") && !r.contains("plain"), "{d}: {r}");
    }
}
