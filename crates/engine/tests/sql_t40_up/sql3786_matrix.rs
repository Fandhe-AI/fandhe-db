//! matview を道連れにする `DROP TABLE`・`DROP VIEW` の `CASCADE` の後の参照（SQL-80 のポインタ、Issue #3786）。
//! 比較対象の世界は、同じ DDL を autocommit で先に確定させた世界。後続文の応答が一致すること、
//! 消えた matview・上のビューが `42P01` になることを固定する。

use crate::sql3737_txn_update_delete_triggers::ddl_session;
use crate::sql3782_common::Worlds;

const SETUP: &[&str] = &[
    "CREATE TABLE t (id INTEGER PRIMARY KEY, body TEXT)",
    "CREATE TABLE u (id INTEGER PRIMARY KEY, body TEXT)",
    "INSERT INTO t (id, body) VALUES (1, 'a'), (2, 'b')",
    "INSERT INTO u (id, body) VALUES (7, 'x'), (8, 'y')",
    "CREATE VIEW v AS SELECT id, body FROM t",
    "CREATE VIEW dep AS SELECT id FROM v",
    "CREATE VIEW vu AS SELECT id FROM u",
    "CREATE MATERIALIZED VIEW mv AS SELECT id FROM t",
    "CREATE MATERIALIZED VIEW mvv AS SELECT id FROM v",
    "CREATE MATERIALIZED VIEW mvd AS SELECT id FROM dep",
    "CREATE MATERIALIZED VIEW mvu AS SELECT id FROM u",
];

const DDLS: &[(&str, &[&str])] = &[
    ("drop-view-direct", &["DROP VIEW v CASCADE"]),
    ("drop-view-via-view", &["DROP VIEW dep CASCADE"]),
    ("drop-table", &["DROP TABLE t CASCADE"]),
];

const SURVIVING: &[&str] = &[
    "SELECT id FROM u",
    "SELECT id FROM vu",
    "SELECT id FROM mvu",
    "SELECT count(*) FROM mvu",
    "INSERT INTO u (id, body) VALUES (9, 'z')",
    "UPDATE u SET body = 'q' WHERE id = 7",
    "DELETE FROM u WHERE id = 8",
    "INSERT INTO u (id, body) SELECT id + 100, 'm' FROM mvu",
    "EXPLAIN SELECT id FROM u",
    "EXPLAIN SELECT id FROM mvu",
    "TRUNCATE u",
];

const GONE: &[&str] = &[
    "SELECT id FROM mv",
    "SELECT id FROM mvv",
    "SELECT id FROM mvd",
    "SELECT id FROM t",
    "INSERT INTO mv (id) VALUES (1)",
    "UPDATE mv SET id = 2",
    "DELETE FROM mv",
    "TRUNCATE mv",
    "EXPLAIN SELECT id FROM mv",
];

/// 生存側・消えた側ともオラクルと一致する。
#[test]
fn replies_match_the_committed_world() {
    for (label, ddl) in DDLS {
        let w = Worlds::new(&format!("sql3786-{label}"), SETUP, ddl);
        for q in SURVIVING.iter().chain(GONE) {
            let mut s = ddl_session();
            let stacked = w.stacked_run(&mut s, ddl, &[q]);
            let mut s = ddl_session();
            let oracle = w.oracle_run(&mut s, &[q]);
            assert_eq!(stacked, oracle, "{label}: {q}");
        }
    }
}

/// 絶対値: 生存側は成功、連鎖で消えた matview は `42P01`（消えないものは読める）。
#[test]
fn absolute_codes_are_pinned() {
    let gone: [&[&str]; 3] = [&["mvv", "mvd"], &["mvd"], &["mv", "mvv", "mvd"]];
    for ((label, ddl), gone) in DDLS.iter().zip(gone) {
        let w = Worlds::new(&format!("sql3786-abs-{label}"), SETUP, ddl);
        for q in [
            "SELECT id FROM u",
            "SELECT id FROM mvu",
            "SELECT id FROM vu",
        ] {
            let mut s = ddl_session();
            let r = w.stacked_run(&mut s, ddl, &[q]);
            assert!(r[0].starts_with("ok"), "{label}: {q}: {r:?}");
        }
        for m in ["mv", "mvv", "mvd"] {
            for q in [
                format!("SELECT id FROM {m}"),
                format!("INSERT INTO {m} (id) VALUES (1)"),
                format!("DELETE FROM {m}"),
            ] {
                let mut s = ddl_session();
                let r = w.stacked_run(&mut s, ddl, &[&q]);
                if gone.contains(&m) {
                    assert!(r[0].contains("42P01"), "{label}: {q}: {r:?}");
                } else {
                    assert!(!r[0].contains("42P01"), "{label}: {q}: {r:?}");
                }
            }
        }
    }
}
