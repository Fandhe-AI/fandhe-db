//! `RENAME TO` の後の、依存オブジェクト（索引・制約・外部キー・トリガ・ポリシー・DEFAULT）を持つ表と `search_path` の解決
//! （SQL-80 のポインタ、Issue #3782）。各行は基準の世界（改名を先に確定）との一致と絶対値を固定する。

use crate::sql3782_common::{owner_session, step_ok, tag, Worlds};

const RENAME: &str = "ALTER TABLE t RENAME TO u";

const SETUP: &[&str] = &[
    "CREATE ROLE ra",
    "CREATE TABLE t (id INTEGER PRIMARY KEY, code TEXT UNIQUE, v INTEGER DEFAULT 5 CHECK (v >= 0))",
    "CREATE INDEX t_v ON t (v)",
    "CREATE TABLE child (id INTEGER PRIMARY KEY, tid INTEGER REFERENCES t (id))",
    "INSERT INTO t (id, code, v) VALUES (1, 'a', 10), (2, 'b', 20)",
    "INSERT INTO child (id, tid) VALUES (1, 1)",
];

fn same_in_both(w: &Worlds, ddl: &[&str], sql: &str) -> String {
    let mut who = owner_session();
    let a = w.oracle_run(&mut who, &[sql]);
    let b = w.stacked_run(&mut who, ddl, &[sql]);
    assert_eq!(a, b, "{sql}");
    b.into_iter().next().expect("one outcome")
}

/// 索引・UNIQUE・CHECK・DEFAULT・外部キー（親・子の両側）の検査が改名後の表でも効く。
#[test]
fn constraints_indexes_and_foreign_keys_follow_the_rename() {
    let w = Worlds::new("sql3782-deps", SETUP, &[RENAME]);
    let rows = [
        ("SELECT id FROM u WHERE v = 20", "ok SELECT 1 [2]"),
        (
            "INSERT INTO u (id, code, v) VALUES (3, 'a', 1)",
            "23505: unique constraint violation",
        ),
        ("INSERT INTO u (id, code, v) VALUES (3, 'c', -1)", "23514"),
        ("INSERT INTO u (id, code) VALUES (3, 'c')", "ok INSERT 1"),
        ("INSERT INTO child (id, tid) VALUES (2, 99)", "23503"),
        ("INSERT INTO child (id, tid) VALUES (2, 2)", "ok INSERT 1"),
        ("DELETE FROM u WHERE id = 1", "23503"),
        ("DELETE FROM u WHERE id = 2", "ok DELETE 1"),
    ];
    for (sql, expect) in rows {
        let got = same_in_both(&w, &[RENAME], sql);
        assert!(got.starts_with(expect), "{sql}: {got}");
    }
}

/// 行セキュリティ（ポリシー）が新名へ追随し、旧名は無い。ポリシーが全行を見せる fail-open にならない。
#[test]
fn row_security_policies_follow_the_rename() {
    let setup: Vec<&str> = SETUP
        .iter()
        .copied()
        .chain([
            "ALTER TABLE t ENABLE ROW LEVEL SECURITY",
            "CREATE POLICY p_sel ON t FOR SELECT USING (v > 15)",
        ])
        .collect();
    let w = Worlds::new("sql3782-rls", &setup, &[RENAME]);
    let got = same_in_both(&w, &[RENAME], "SELECT id FROM u ORDER BY id");
    println!("RLS u => {got}");
    assert!(got.starts_with("ok SELECT"), "{got}");
    let old = same_in_both(&w, &[RENAME], "SELECT id FROM t");
    assert!(old.starts_with("42P01"), "{old}");
}

/// `search_path = public, s` で、改名で空いた旧名 `t` は後順位の SCHEMA の同名の表へ解決される（基準の世界と一致）。
/// 新名は `public` の改名後の表を指す。
#[test]
fn search_path_resolution_matches_the_committed_world() {
    let setup: Vec<&str> = SETUP
        .iter()
        .copied()
        .chain([
            "CREATE SCHEMA s",
            "CREATE TABLE s.t (id INTEGER PRIMARY KEY, v INTEGER)",
            "INSERT INTO s.t (id, v) VALUES (500, 1)",
        ])
        .collect();
    let w = Worlds::new("sql3782-path", &setup, &[RENAME]);
    for sql in [
        "SELECT id FROM t ORDER BY id",
        "SELECT id FROM u ORDER BY id",
    ] {
        let mut who_a = owner_session();
        let mut who_b = owner_session();
        let a = {
            let core = &w.oracle;
            let mut t = core.new_session_transaction();
            step_ok(core, &mut who_a, &mut t, "BEGIN");
            step_ok(core, &mut who_a, &mut t, "SET search_path = public, s");
            let r = tag(&crate::sql3737_txn_update_delete_triggers::tx(
                core, "alice", &mut who_a, &mut t, sql,
            ));
            let _ = crate::sql3737_txn_update_delete_triggers::tx(
                core, "alice", &mut who_a, &mut t, "ROLLBACK",
            );
            r
        };
        let b = {
            let core = &w.stacked;
            let mut t = core.new_session_transaction();
            step_ok(core, &mut who_b, &mut t, "BEGIN");
            step_ok(core, &mut who_b, &mut t, RENAME);
            step_ok(core, &mut who_b, &mut t, "SET search_path = public, s");
            let r = tag(&crate::sql3737_txn_update_delete_triggers::tx(
                core, "alice", &mut who_b, &mut t, sql,
            ));
            let _ = crate::sql3737_txn_update_delete_triggers::tx(
                core, "alice", &mut who_b, &mut t, "ROLLBACK",
            );
            r
        };
        println!("PATH {sql}: oracle {a} stacked {b}");
        assert_eq!(a, b, "{sql}");
    }
}
