//! Tx 対応の UDF refresh（Issue #4350。SQL-80・SQL-66・SQL-40 のポインタ。設計記録:
//! `docs/design/explicit-transaction.md`「#4350 の実装記録」）の結合テスト。
//!
//! 関数の DDL を積んだ Tx の後続文は、同じ DDL を autocommit で先に確定させた世界（オラクル）と
//! 結果・SQLSTATE が一致する。未確定の関数は他セッション・他テナントから見えない。

use engine::core::EngineCore;
use engine::sql::mode::SessionState;
use engine::sql::transaction::SessionTransaction;
use engine::sql::SqlOutcome;

use crate::sql3746_common::{ctx, ddl_session, ext, new_core};

const SETUP: &[&str] = &[
    "CREATE TABLE t (id BIGINT PRIMARY KEY)",
    "INSERT INTO t (id) VALUES (1)",
    "CREATE FUNCTION f(x) AS x + 1",
    "CREATE FUNCTION r() RETURNS BIGINT LANGUAGE sql AS $$ SELECT 1 $$",
];

const DDL_SETS: &[&[&str]] = &[
    &["CREATE FUNCTION g(x) AS x + 2"],
    &["CREATE OR REPLACE FUNCTION r() RETURNS BIGINT LANGUAGE sql AS $$ SELECT 2 $$"],
    &["DROP FUNCTION f"],
    &["CREATE FUNCTION g(x) AS x + 2", "DROP FUNCTION f"],
];

const STMTS: &[&str] = &[
    "SELECT f(1) FROM t",
    "SELECT g(1) FROM t",
    "SELECT r() FROM t",
    "INSERT INTO t (id) VALUES (5)",
    "UPDATE t SET id = 9 WHERE id = 1",
    "DELETE FROM t WHERE id = 1",
    "EXPLAIN SELECT g(1) FROM t",
];

fn obs(r: Result<SqlOutcome, engine::sql::allowlist::SqlSurfaceError>) -> String {
    match r {
        Ok(o) => format!("ok {o:?}"),
        Err(e) => format!("err {}", e.wire_code()),
    }
}

fn loaded(core: &EngineCore, tenant: &str) -> SessionState {
    let mut s = ddl_session();
    core.load_session_udfs(&ctx(tenant), &mut s).expect("load");
    s
}

fn run<'e>(
    core: &'e EngineCore,
    tenant: &str,
    s: &mut SessionState,
    txn: &mut SessionTransaction<'e>,
    sql: &str,
    extended: bool,
) -> String {
    obs(if extended {
        ext(core, tenant, s, txn, sql)
    } else {
        core.execute_sql_in_txn(&ctx(tenant), s, txn, sql)
    })
}

fn world(
    label: &str,
    ddls: &[&str],
    committed: bool,
) -> (EngineCore, crate::temp_db::CleanupGuard) {
    let (core, g) = new_core(label);
    let mut s = ddl_session();
    for q in SETUP {
        core.execute_sql_in_session(&ctx("alice"), &mut s, q)
            .unwrap_or_else(|e| panic!("{q}: {e}"));
    }
    if committed {
        for q in ddls {
            core.execute_sql_in_session(&ctx("alice"), &mut s, q)
                .unwrap_or_else(|e| panic!("{q}: {e}"));
        }
    }
    (core, g)
}

/// 関数 DDL を積んだ Tx の後続文は、DDL を先に確定させた世界と結果・SQLSTATE が一致する（簡易・拡張）。
#[test]
fn followers_match_the_committed_world() {
    for ddls in DDL_SETS {
        for stmt in STMTS {
            for extended in [false, true] {
                let label = format!("sql4350-{}-{extended}", stmt.len());
                let (core, _g) = world(&format!("{label}-tx"), ddls, false);
                let mut s = loaded(&core, "alice");
                let mut txn = core.new_session_transaction();
                run(&core, "alice", &mut s, &mut txn, "BEGIN", false);
                for d in *ddls {
                    let r = run(&core, "alice", &mut s, &mut txn, d, false);
                    assert!(r.starts_with("ok"), "{d}: {r}");
                }
                let got = run(&core, "alice", &mut s, &mut txn, stmt, extended);
                run(&core, "alice", &mut s, &mut txn, "ROLLBACK", false);

                let (core, _g) = world(&format!("{label}-oracle"), ddls, true);
                let mut s = loaded(&core, "alice");
                let mut txn = core.new_session_transaction();
                run(&core, "alice", &mut s, &mut txn, "BEGIN", false);
                let want = run(&core, "alice", &mut s, &mut txn, stmt, extended);
                assert_eq!(got, want, "{ddls:?} / {stmt} ext={extended}");
            }
        }
    }
}

/// ROLLBACK の後は消した関数が戻り、作った関数が消える。COMMIT の後は逆で、別セッションからも見える。
#[test]
fn rollback_and_commit_settle_the_registry() {
    for commit in [false, true] {
        let (core, _g) = world(&format!("sql4350-end-{commit}"), &[], false);
        let mut s = loaded(&core, "alice");
        let mut txn = core.new_session_transaction();
        for q in ["BEGIN", "CREATE FUNCTION g(x) AS x + 2", "DROP FUNCTION f"] {
            let r = run(&core, "alice", &mut s, &mut txn, q, false);
            assert!(r.starts_with("ok"), "{q}: {r}");
        }
        run(
            &core,
            "alice",
            &mut s,
            &mut txn,
            if commit { "COMMIT" } else { "ROLLBACK" },
            false,
        );
        for session in [&mut s, &mut loaded(&core, "alice")] {
            core.refresh_session_udfs(&ctx("alice"), session);
            let f = obs(core.execute_sql_in_session(&ctx("alice"), session, "SELECT f(1) FROM t"));
            let g = obs(core.execute_sql_in_session(&ctx("alice"), session, "SELECT g(1) FROM t"));
            if commit {
                assert_eq!((f.as_str(), g.starts_with("ok")), ("err 42883", true));
            } else {
                assert_eq!((f.starts_with("ok"), g.as_str()), (true, "err 42883"));
            }
        }
    }
}

/// 3 テナント: 未確定の関数は他セッション・他テナントから見えず、alice の応答は他テナントの有無で変わらない。
#[test]
fn other_tenants_neither_see_nor_change_uncommitted_functions() {
    let mut seen = Vec::new();
    for others in [false, true] {
        let (core, _g) = world(&format!("sql4350-tenants-{others}"), &[], false);
        if others {
            for tenant in ["bob", "carol"] {
                let mut s = ddl_session();
                for q in [
                    "CREATE FUNCTION f(x) AS x + 1000",
                    "CREATE FUNCTION g(x) AS x + 2000",
                ] {
                    core.execute_sql_in_session(&ctx(tenant), &mut s, q)
                        .unwrap_or_else(|e| panic!("{tenant} {q}: {e}"));
                }
            }
        }
        let mut a = loaded(&core, "alice");
        let mut txn = core.new_session_transaction();
        let mut trace = Vec::new();
        for q in [
            "BEGIN",
            "CREATE FUNCTION g(x) AS x + 2",
            "DROP FUNCTION f",
            "SELECT g(1) FROM t",
        ] {
            trace.push(run(&core, "alice", &mut a, &mut txn, q, false));
        }
        // Tx の途中で、他テナントと alice の別セッションが refresh・実行しても、未確定の関数は見えない。
        let mut sessions = vec![("alice", loaded(&core, "alice"))];
        if others {
            sessions.push(("bob", loaded(&core, "bob")));
            sessions.push(("carol", loaded(&core, "carol")));
        }
        for (tenant, s) in &mut sessions {
            core.refresh_session_udfs(&ctx(tenant), s);
            let g = obs(core.execute_sql_in_session(&ctx(tenant), s, "SELECT g(1) FROM t"));
            let f = obs(core.execute_sql_in_session(&ctx(tenant), s, "SELECT f(1) FROM t"));
            if *tenant == "alice" {
                assert_eq!(g, "err 42883");
                assert!(f.starts_with("ok"), "{f}");
            } else {
                assert!(
                    g.starts_with("ok") && f.starts_with("ok"),
                    "{tenant}: {g} {f}"
                );
            }
        }
        trace.push(run(&core, "alice", &mut a, &mut txn, "ROLLBACK", false));
        seen.push(trace);
    }
    assert_eq!(seen[0], seen[1]);
}

/// `DROP FUNCTION ... CASCADE` は依存するトリガも消す。後続の INSERT は、DDL を先に確定させた世界と同じ結果になる
/// （消えたトリガは発火しない）。ROLLBACK の後は両方が戻る。
#[test]
fn drop_function_cascade_removes_the_trigger_like_the_committed_world() {
    const TRG_SETUP: &[&str] = &[
        "CREATE SCHEMA sa",
        "CREATE TABLE sa.tg (id BIGINT PRIMARY KEY)",
        "CREATE FUNCTION trg() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NULL; END $$",
        "CREATE TRIGGER g BEFORE INSERT ON sa.tg FOR EACH ROW EXECUTE FUNCTION trg()",
    ];
    let observe = |label: &str, committed: bool| {
        let (core, _g) = new_core(label);
        let mut s = ddl_session();
        for q in TRG_SETUP {
            core.execute_sql_in_session(&ctx("alice"), &mut s, q)
                .unwrap_or_else(|e| panic!("{q}: {e}"));
        }
        if committed {
            core.execute_sql_in_session(&ctx("alice"), &mut s, "DROP FUNCTION trg CASCADE")
                .expect("cascade");
        }
        let mut s = loaded(&core, "alice");
        let mut txn = core.new_session_transaction();
        let mut trace = vec![run(&core, "alice", &mut s, &mut txn, "BEGIN", false)];
        if !committed {
            trace.push(run(
                &core,
                "alice",
                &mut s,
                &mut txn,
                "DROP FUNCTION trg CASCADE",
                false,
            ));
        }
        for q in ["INSERT INTO sa.tg (id) VALUES (1)", "SELECT id FROM sa.tg"] {
            trace.push(run(&core, "alice", &mut s, &mut txn, q, false));
        }
        trace.push(run(&core, "alice", &mut s, &mut txn, "ROLLBACK", false));
        let mut after = loaded(&core, "alice");
        let ins = core.execute_sql_in_session(
            &ctx("alice"),
            &mut after,
            "INSERT INTO sa.tg (id) VALUES (7)",
        );
        assert!(ins.is_ok());
        let rows =
            obs(core.execute_sql_in_session(&ctx("alice"), &mut after, "SELECT id FROM sa.tg"));
        (trace, rows)
    };
    let (tx_trace, tx_rows) = observe("sql4350-cascade-tx", false);
    let (or_trace, or_rows) = observe("sql4350-cascade-or", true);
    // 先頭 2 つ（BEGIN・DROP）を除く INSERT・SELECT の結果が一致する。
    assert_eq!(tx_trace[2..4], or_trace[1..3]);
    assert!(tx_trace[1].starts_with("ok"), "{}", tx_trace[1]);
    // 消えたトリガは発火せず、INSERT の行が見える。
    assert!(!tx_trace[3].contains("rows: []"), "{}", tx_trace[3]);
    // ROLLBACK の後はトリガが戻って発火する（行は入らない）。オラクルは確定済みのためトリガ無しで行が入る。
    assert!(tx_rows.contains("rows: []"), "{tx_rows}");
    assert!(!or_rows.contains("rows: []"), "{or_rows}");
}
