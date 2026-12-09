//! 同じ Tx で消した確定済みの名前の作り直し（表・ビュー・SEQUENCE・消したビュー名の索引・型）の後の参照
//! （SQL-80 のポインタ、Issue #3784）の結合テスト。比較対象の世界は、同じ DDL を autocommit で先に確定させ、
//! DDL を積まない Tx で同じ文を流す世界。1 文ごとに新しい Tx を張り、結果・タグ・SQLSTATE・文言の一致を確かめる。

use crate::sql3737_txn_update_delete_triggers::ddl_session;
use crate::sql3782_common::Worlds;

/// 各文を別々の Tx で流し、両世界の一致を確かめて簡約表示を返す。
fn compare(w: &Worlds, ddl: &[&str], stmts: &[&str]) -> Vec<String> {
    stmts
        .iter()
        .map(|q| {
            let oracle = w.oracle_run(&mut ddl_session(), &[q]).remove(0);
            let stacked = w.stacked_run(&mut ddl_session(), ddl, &[q]).remove(0);
            assert_eq!(oracle, stacked, "{q}");
            stacked
        })
        .collect()
}

const TABLE_SETUP: &[&str] = &[
    "CREATE TABLE t (id INTEGER PRIMARY KEY, v INTEGER)",
    "INSERT INTO t (id, v) VALUES (1, 10)",
];
const TABLE_DDL: &[&str] = &[
    "DROP TABLE t",
    "CREATE TABLE t (id INTEGER PRIMARY KEY, w TEXT DEFAULT 'd', CHECK (id > 0), UNIQUE (w))",
];

/// 表の作り直し: 旧列・旧行は見えず、新しい DEFAULT・制約が効く。
#[test]
fn recreated_table_is_the_new_definition() {
    let w = Worlds::new("sql3784-table", TABLE_SETUP, TABLE_DDL);
    let got = compare(
        &w,
        TABLE_DDL,
        &[
            "SELECT id FROM t",
            "SELECT v FROM t",
            "SELECT w FROM t",
            "INSERT INTO t (id) VALUES (1)",
            "INSERT INTO t (id) VALUES (-1)",
            "UPDATE t SET w = 'x'",
            "DELETE FROM t",
            "TRUNCATE t",
            "EXPLAIN SELECT id FROM t",
            "EXPLAIN ANALYZE SELECT id FROM t",
        ],
    );
    assert_eq!(got[0], "ok SELECT 0 []");
    assert!(got[1].starts_with("42703"), "{got:?}");
    assert_eq!(got[3], "ok INSERT 1");
    assert!(got[4].starts_with("23514"), "{got:?}");
    assert_eq!(got[5], "ok UPDATE 0");
}

/// 連鎖（DROP → 作成 → DROP → 作成）の後も、名前の指す定義は比較対象の世界と一致する。
#[test]
fn recreate_chain_matches_the_oracle() {
    let ddl = [
        "DROP TABLE t",
        "CREATE TABLE t (id INTEGER PRIMARY KEY, w TEXT)",
        "DROP TABLE t",
        "CREATE TABLE t (id INTEGER PRIMARY KEY, z INTEGER DEFAULT 7)",
    ];
    let w = Worlds::new("sql3784-chain", TABLE_SETUP, &ddl);
    let got = compare(
        &w,
        &ddl,
        &[
            "SELECT z FROM t",
            "SELECT w FROM t",
            "INSERT INTO t (id) VALUES (3)",
        ],
    );
    assert_eq!(got[0], "ok SELECT 0 []");
    assert!(got[1].starts_with("42703"), "{got:?}");
}

/// ビューの作り直し: 旧本文の列は見えない。
#[test]
fn recreated_view_is_the_new_definition() {
    let setup = [
        "CREATE TABLE b (id INTEGER PRIMARY KEY, x INTEGER)",
        "INSERT INTO b (id, x) VALUES (1, 5)",
        "CREATE VIEW vw AS SELECT id FROM b",
    ];
    let ddl = ["DROP VIEW vw", "CREATE VIEW vw AS SELECT x FROM b"];
    let w = Worlds::new("sql3784-view", &setup, &ddl);
    let got = compare(&w, &ddl, &["SELECT x FROM vw", "SELECT id FROM vw"]);
    assert_eq!(got[0], "ok SELECT 1 [5]");
    assert!(got[1].starts_with("42703"), "{got:?}");
}

/// 消したビューの名前での `CREATE INDEX`。
#[test]
fn index_taking_a_dropped_view_name_matches_the_oracle() {
    let setup = [
        "CREATE TABLE b (id INTEGER PRIMARY KEY, x INTEGER)",
        "INSERT INTO b (id, x) VALUES (1, 5)",
        "CREATE VIEW vw AS SELECT id FROM b",
    ];
    let ddl = ["DROP VIEW vw", "CREATE INDEX vw ON b (x)"];
    let w = Worlds::new("sql3784-index", &setup, &ddl);
    let got = compare(&w, &ddl, &["SELECT id FROM b", "SELECT id FROM vw"]);
    assert_eq!(got[0], "ok SELECT 1 [1]");
    assert!(got[1].starts_with("42P01"), "{got:?}");
}

/// SEQUENCE の作り直し: 旧値は引き継がず START から始まる。
#[test]
fn recreated_sequence_restarts_at_its_start() {
    let setup = [
        "CREATE TABLE p (id INTEGER PRIMARY KEY, n BIGINT)",
        "CREATE SEQUENCE sq START 5",
    ];
    let ddl = ["DROP SEQUENCE sq", "CREATE SEQUENCE sq START 100"];
    let w = Worlds::new("sql3784-seq", &setup, &ddl);
    let got = compare(
        &w,
        &ddl,
        &["INSERT INTO p (id, n) VALUES (1, nextval('sq')) RETURNING n"],
    );
    assert_eq!(got[0], "ok Returning");
}
