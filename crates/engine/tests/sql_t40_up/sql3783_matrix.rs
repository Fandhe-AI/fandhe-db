//! `RENAME COLUMN` を積んだ Tx の後続文を、DDL を先に確定させた世界と比べる（SQL-80 のポインタ、Issue #3783）。

use crate::sql3737_txn_update_delete_triggers::tx;
use crate::sql3782_common::{owner_session, step_ok, tag, Worlds};

const SETUP: &[&str] = &[
    "CREATE TABLE t (id INTEGER PRIMARY KEY, a INTEGER, v INTEGER)",
    "CREATE UNIQUE INDEX t_a_key ON t (a)",
    "INSERT INTO t (id, a, v) VALUES (1, 10, 100)",
    "INSERT INTO t (id, a, v) VALUES (2, 20, 200)",
];
const RENAME: &str = "ALTER TABLE t RENAME COLUMN a TO b";
const READD: &str = "ALTER TABLE t ADD COLUMN a INTEGER DEFAULT 7";

/// 各文を別々の Tx で流し、両世界が一致することと、絶対値（`want` の接頭辞）を確かめる。
fn check(w: &Worlds, ddl: &[&str], rows: &[(&str, &str)]) {
    for (q, want) in rows {
        let oracle = w.oracle_run(&mut owner_session(), &[q]).remove(0);
        let stacked = w.stacked_run(&mut owner_session(), ddl, &[q]).remove(0);
        assert_eq!(oracle, stacked, "{q}");
        assert!(stacked.starts_with(want), "{q}: {stacked}");
    }
}

/// 旧列名は `42703`、新列名は新しい定義を指し、結果・タグ・SQLSTATE が基準の世界と一致する。
#[test]
fn follow_ups_match_the_committed_world() {
    let w = Worlds::new("sql3783-matrix", SETUP, &[RENAME]);
    check(
        &w,
        &[RENAME],
        &[
            ("SELECT a FROM t", "42703"),
            ("SELECT b FROM t WHERE id = 1", "ok SELECT 1 [10]"),
            ("SELECT id, b, v FROM t", "ok SELECT 2"),
            (
                "INSERT INTO t (id, b, v) VALUES (3, 30, 300)",
                "ok INSERT 1",
            ),
            ("INSERT INTO t (id, a, v) VALUES (3, 30, 300)", "42703"),
            (
                "INSERT INTO t (id, b, v) VALUES (3, 30, 300) RETURNING b",
                "ok Returning",
            ),
            (
                "INSERT INTO t (id, b, v) VALUES (9, 10, 0) ON CONFLICT (b) DO NOTHING",
                "ok INSERT 0",
            ),
            (
                "INSERT INTO t (id, b, v) VALUES (9, 10, 0) ON CONFLICT (a) DO NOTHING",
                "42P10",
            ),
            ("INSERT INTO t (id, b, v) VALUES (9, 10, 0)", "23505"),
            ("UPDATE t SET b = 11 WHERE id = 1", "ok UPDATE 1"),
            ("UPDATE t SET a = 11 WHERE id = 1", "42703"),
            ("DELETE FROM t WHERE b = 10", "ok DELETE 1"),
            ("DELETE FROM t WHERE a = 10", "42703"),
            ("TRUNCATE t", "ok"),
            ("EXPLAIN SELECT b FROM t", "ok"),
            ("EXPLAIN SELECT a FROM t", "42703"),
        ],
    );
}

/// 連鎖・入れ替え・取り直しも基準の世界と一致する（取り直した `a` は新しい列で、旧列の値を引き継がない）。
#[test]
fn chains_swaps_and_re_adds_match_the_committed_world() {
    let cases: [&[&str]; 4] = [
        &[RENAME, "ALTER TABLE t RENAME COLUMN b TO c"],
        &[RENAME, "ALTER TABLE t RENAME COLUMN b TO a"],
        &[RENAME, READD],
        &[
            "ALTER TABLE t RENAME COLUMN a TO tmp",
            "ALTER TABLE t RENAME COLUMN v TO a",
            "ALTER TABLE t RENAME COLUMN tmp TO v",
        ],
    ];
    let reads = [
        "SELECT a FROM t WHERE id = 1",
        "SELECT b FROM t WHERE id = 1",
        "SELECT c FROM t WHERE id = 1",
        "SELECT v FROM t WHERE id = 1",
        "SELECT id, a, v FROM t",
    ];
    for (i, ddl) in cases.iter().enumerate() {
        let w = Worlds::new(&format!("sql3783-chain-{i}"), SETUP, ddl);
        for q in reads {
            let oracle = w.oracle_run(&mut owner_session(), &[q]).remove(0);
            let stacked = w.stacked_run(&mut owner_session(), ddl, &[q]).remove(0);
            assert_eq!(oracle, stacked, "{ddl:?}: {q}");
        }
    }
    let w = Worlds::new("sql3783-readd", SETUP, &[RENAME, READD]);
    let got = w
        .stacked_run(
            &mut owner_session(),
            &[RENAME, READD],
            &["SELECT a FROM t WHERE id = 1"],
        )
        .remove(0);
    assert_eq!(got, "ok SELECT 1 [7]");
}

/// 結線しない形は固定文言の `0A000` のまま（CTAS）。CTAS の文言は対象の有無で変わらない。
/// tracked: #3693
#[test]
fn forms_that_stay_closed_after_rename_column() {
    let w = Worlds::new("sql3783-closed", SETUP, &[]);
    let core = &w.stacked;
    let mut seen = Vec::new();
    for q in [
        "CREATE TABLE c AS SELECT id FROM t",
        "CREATE TABLE c AS SELECT id FROM nosuch",
    ] {
        let mut who = owner_session();
        let mut t = core.new_session_transaction();
        step_ok(core, &mut who, &mut t, "BEGIN");
        step_ok(core, &mut who, &mut t, RENAME);
        let r = tag(&tx(core, "alice", &mut who, &mut t, q));
        assert!(r.starts_with("0A000"), "{q}: {r}");
        seen.push(r);
        let _ = tx(core, "alice", &mut who, &mut t, "ROLLBACK");
    }
    assert_eq!(seen[0], seen[1]);
}

/// 巻き戻し: DDL 前の `SAVEPOINT` への `ROLLBACK TO` で旧列名へ戻り、`ROLLBACK` の後も残らない。
#[test]
fn rollback_restores_the_old_column_name() {
    let w = Worlds::new("sql3783-rewind", SETUP, &[]);
    let core = &w.stacked;
    let mut who = owner_session();
    let mut t = core.new_session_transaction();
    step_ok(core, &mut who, &mut t, "BEGIN");
    step_ok(core, &mut who, &mut t, "SAVEPOINT s0");
    step_ok(core, &mut who, &mut t, RENAME);
    let r = tag(&tx(
        core,
        "alice",
        &mut who,
        &mut t,
        "SELECT b FROM t WHERE id = 1",
    ));
    assert_eq!(r, "ok SELECT 1 [10]");
    step_ok(core, &mut who, &mut t, "ROLLBACK TO s0");
    let r = tag(&tx(
        core,
        "alice",
        &mut who,
        &mut t,
        "SELECT a FROM t WHERE id = 1",
    ));
    assert_eq!(r, "ok SELECT 1 [10]");
    let r = tag(&tx(core, "alice", &mut who, &mut t, "SELECT b FROM t"));
    assert!(r.starts_with("42703"), "{r}");
    let _ = tx(core, "alice", &mut who, &mut t, "ROLLBACK");
    let after = w.oracle_run(&mut owner_session(), &["SELECT a FROM t WHERE id = 1"]);
    assert_eq!(after[0], "ok SELECT 1 [10]");
}
