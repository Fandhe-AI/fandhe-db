//! 作り直しの後の巻き戻し・COMMIT・他セッションからの不可視（SQL-80 のポインタ、Issue #3784）。

use crate::sql3737_txn_update_delete_triggers::{auto_rows, ddl_session, tx};
use crate::sql3782_common::{step_ok, tag, Worlds};

const SETUP: &[&str] = &[
    "CREATE TABLE t (id INTEGER PRIMARY KEY, v INTEGER)",
    "INSERT INTO t (id, v) VALUES (1, 10)",
];
const DROP: &str = "DROP TABLE t";
const CREATE: &str = "CREATE TABLE t (id INTEGER PRIMARY KEY, w TEXT)";

/// 未コミットの作り直しは別セッションに見えず、ROLLBACK で旧定義が戻る。
#[test]
fn uncommitted_recreate_is_invisible_and_rollback_restores_the_old_table() {
    let w = Worlds::new("sql3784-rb", SETUP, &[]);
    let core = &w.stacked;
    let mut who = ddl_session();
    let mut t = core.new_session_transaction();
    for q in ["BEGIN", DROP, CREATE] {
        step_ok(core, &mut who, &mut t, q);
    }
    assert!(auto_rows(core, "alice", "SELECT v FROM t").contains("SignedInteger(10)"));
    step_ok(core, &mut who, &mut t, "ROLLBACK");
    assert_eq!(
        w.stacked_run(&mut who, &[], &["SELECT v FROM t"]),
        ["ok SELECT 1 [10]"]
    );
}

/// `ROLLBACK TO` の 3 位置（DROP の前・DROP と作成の間・作成の後）の定義が期待と一致し、積み直せる。
#[test]
fn rollback_to_each_position_matches_the_expected_definition() {
    let w = Worlds::new("sql3784-sp", SETUP, &[]);
    let core = &w.stacked;
    let mut who = ddl_session();
    let mut t = core.new_session_transaction();
    for q in [
        "BEGIN",
        "SAVEPOINT a",
        DROP,
        "SAVEPOINT b",
        CREATE,
        "SAVEPOINT c",
    ] {
        step_ok(core, &mut who, &mut t, q);
    }
    step_ok(core, &mut who, &mut t, "ROLLBACK TO SAVEPOINT c");
    let r = tag(&tx(core, "alice", &mut who, &mut t, "SELECT w FROM t"));
    assert_eq!(r, "ok SELECT 0 []");
    step_ok(core, &mut who, &mut t, "ROLLBACK TO SAVEPOINT b");
    let r = tag(&tx(core, "alice", &mut who, &mut t, "SELECT w FROM t"));
    assert!(r.starts_with("42P01"), "{r}");
    step_ok(core, &mut who, &mut t, "ROLLBACK TO SAVEPOINT a");
    let r = tag(&tx(core, "alice", &mut who, &mut t, "SELECT v FROM t"));
    assert_eq!(r, "ok SELECT 1 [10]");
    step_ok(core, &mut who, &mut t, DROP);
    step_ok(core, &mut who, &mut t, CREATE);
    let r = tag(&tx(core, "alice", &mut who, &mut t, "SELECT w FROM t"));
    assert_eq!(r, "ok SELECT 0 []");
    step_ok(core, &mut who, &mut t, "COMMIT");
    assert_eq!(
        w.stacked_run(&mut who, &[], &["SELECT w FROM t"]),
        ["ok SELECT 0 []"]
    );
}
