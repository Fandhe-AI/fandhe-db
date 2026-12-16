//! 結線済みの `RENAME TO`・`RENAME COLUMN` の後の `CREATE TABLE ... AS`（SQL-52・SQL-80 のポインタ、Issue #4336）。
//! 結果・SQLSTATE・COMMIT 後の状態は、DDL を先に確定させた世界（オラクル）と一致する。

use crate::sql3737_txn_update_delete_triggers::{auto, auto_rows, ddl_session, tx};
use crate::sql3782_common::{step_ok, tag, Worlds};

const SETUP: &[&str] = &[
    "CREATE TABLE t (id INTEGER PRIMARY KEY, a INTEGER, v INTEGER)",
    "INSERT INTO t (id, a, v) VALUES (1, 10, 100), (2, 20, 200)",
];
const RENAME_TO: &str = "ALTER TABLE t RENAME TO u";
const RENAME_COL: &str = "ALTER TABLE t RENAME COLUMN a TO b";
const CLOSED: &str = "0A000: not supported inside an explicit transaction: this statement is not supported after DDL inside a transaction block yet";

/// オラクルと一致し、先頭が `want` であること（CTAS の後に `follow` の読み取りも比べる）。
fn check(w: &Worlds, ddl: &[&str], stmts: &[(&str, &str)]) {
    let qs: Vec<&str> = stmts.iter().map(|(q, _)| *q).collect();
    let oracle = w.oracle_run(&mut ddl_session(), &qs);
    let stacked = w.stacked_run(&mut ddl_session(), ddl, &qs);
    assert_eq!(oracle, stacked, "{qs:?}");
    for ((q, want), got) in stmts.iter().zip(&stacked) {
        assert!(got.starts_with(want), "{q}: {got}");
    }
}

#[test]
fn ctas_after_rename_to_matches_the_committed_world() {
    let w = Worlds::new("sql4336-to", SETUP, &[RENAME_TO]);
    check(
        &w,
        &[RENAME_TO],
        &[
            ("CREATE TABLE c AS SELECT id, v FROM u", "ok"),
            (
                "SELECT id, v FROM c ORDER BY id",
                "ok SELECT 2 [1,100;2,200]",
            ),
        ],
    );
    check(
        &w,
        &[RENAME_TO],
        &[("CREATE TABLE c AS SELECT id FROM t", "42P01")],
    );
    check(
        &w,
        &[RENAME_TO],
        &[
            ("CREATE TABLE c AS SELECT id FROM u WHERE v > 100", "ok"),
            ("SELECT COUNT(*) FROM c", "ok SELECT 1"),
        ],
    );
    check(
        &w,
        &[RENAME_TO],
        &[
            ("CREATE TABLE c AS SELECT id FROM u WITH NO DATA", "ok"),
            ("SELECT COUNT(*) FROM c", "ok SELECT 1 [0]"),
        ],
    );
    check(
        &w,
        &[RENAME_TO],
        &[("CREATE TABLE IF NOT EXISTS u AS SELECT id FROM u", "ok")],
    );
}

#[test]
fn ctas_after_rename_column_matches_the_committed_world() {
    let w = Worlds::new("sql4336-col", SETUP, &[RENAME_COL]);
    check(
        &w,
        &[RENAME_COL],
        &[
            ("CREATE TABLE c AS SELECT * FROM t", "ok"),
            (
                "SELECT id, b, v FROM c ORDER BY id",
                "ok SELECT 2 [1,10,100;2,20,200]",
            ),
        ],
    );
    check(
        &w,
        &[RENAME_COL],
        &[("CREATE TABLE c AS SELECT b FROM t WHERE b = 10", "ok")],
    );
    check(
        &w,
        &[RENAME_COL],
        &[("CREATE TABLE c AS SELECT a FROM t", "42703")],
    );
    check(
        &w,
        &[RENAME_COL],
        &[("CREATE TABLE c AS SELECT id FROM nosuch", "42P01")],
    );
}

/// 旧名への CTAS は受理され、以降の非 DDL 文は `removed` の固定文言のまま（tracked: #4335）。
#[test]
fn ctas_into_the_old_name_closes_the_rest() {
    let w = Worlds::new("sql4336-old", SETUP, &[]);
    let r = w.stacked_run(
        &mut ddl_session(),
        &[RENAME_TO],
        &["CREATE TABLE t AS SELECT id FROM u", "SELECT id FROM u"],
    );
    assert!(r[0].starts_with("ok"), "{r:?}");
    assert_eq!(r[1], CLOSED);
}

#[test]
fn rollback_and_commit_states() {
    let w = Worlds::new("sql4336-state", SETUP, &[]);
    let core = &w.stacked;
    let mut who = ddl_session();
    let mut t = core.new_session_transaction();
    for q in ["BEGIN", RENAME_TO, "CREATE TABLE c AS SELECT id FROM u"] {
        step_ok(core, &mut who, &mut t, q);
    }
    // 未確定の間、別セッションには c も u も見えない。
    assert!(auto_rows(core, "alice", "SELECT id FROM c").starts_with("42P01"));
    assert!(auto_rows(core, "bob", "SELECT id FROM u").starts_with("42P01"));
    step_ok(core, &mut who, &mut t, "ROLLBACK");
    assert!(auto_rows(core, "alice", "SELECT id FROM c").starts_with("42P01"));
    assert!(!auto_rows(core, "alice", "SELECT id FROM t").starts_with("42P01"));

    let mut t = core.new_session_transaction();
    for q in [
        "BEGIN",
        RENAME_TO,
        "CREATE TABLE c AS SELECT id FROM u",
        "COMMIT",
    ] {
        step_ok(core, &mut who, &mut t, q);
    }
    let mut s = ddl_session();
    auto(&w.oracle, "alice", &mut s, RENAME_TO);
    auto(
        &w.oracle,
        "alice",
        &mut s,
        "CREATE TABLE c AS SELECT id FROM u",
    );
    for q in [
        "SELECT id FROM c ORDER BY id",
        "SELECT id FROM u",
        "SELECT id FROM t",
    ] {
        assert_eq!(
            auto_rows(core, "alice", q),
            auto_rows(&w.oracle, "alice", q),
            "{q}"
        );
    }
}

#[test]
fn savepoints_rewind_the_ctas_and_the_rename() {
    let w = Worlds::new("sql4336-sp", SETUP, &[]);
    let core = &w.stacked;
    let mut who = ddl_session();
    let mut t = core.new_session_transaction();
    for q in [
        "BEGIN",
        "SAVEPOINT s0",
        RENAME_TO,
        "SAVEPOINT s1",
        "CREATE TABLE c AS SELECT id FROM u",
    ] {
        step_ok(core, &mut who, &mut t, q);
    }
    step_ok(core, &mut who, &mut t, "ROLLBACK TO s1");
    assert!(
        tag(&tx(core, "alice", &mut who, &mut t, "SELECT id FROM u")).starts_with("ok SELECT 2")
    );
    assert!(tag(&tx(core, "alice", &mut who, &mut t, "SELECT id FROM c")).starts_with("42P01"));
    step_ok(core, &mut who, &mut t, "ROLLBACK TO s0");
    assert!(
        tag(&tx(core, "alice", &mut who, &mut t, "SELECT id FROM t")).starts_with("ok SELECT 2")
    );
    let _ = tx(core, "alice", &mut who, &mut t, "ROLLBACK");
}

/// RENAME TO の後の CREATE VIEW とその読み取りも、オラクルと一致する。
#[test]
fn view_over_the_new_name_matches_the_committed_world() {
    let w = Worlds::new("sql4336-view", SETUP, &[RENAME_TO]);
    check(
        &w,
        &[RENAME_TO],
        &[
            ("CREATE VIEW vw AS SELECT id FROM u", "ok"),
            ("SELECT id FROM vw", "ok SELECT 2 [1;2]"),
        ],
    );
}
