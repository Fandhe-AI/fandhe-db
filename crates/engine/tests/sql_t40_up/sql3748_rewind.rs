//! 空の SCHEMA を足しただけの Tx の巻き戻し（COMMIT・ROLLBACK・`SAVEPOINT` への `ROLLBACK TO`・積み直し・失敗した文）
//! （SQL-80・TABLE-27 のポインタ、Issue #3748。親 #3700）の結合テスト。
//!
//! 各ケースは Tx の中の応答と、Tx の後の autocommit の観測（表の中身・`s.t` の有無）の両方を絶対値で固定する。
//! 印は `ROLLBACK TO` で戻さない（安全側）ため、戻した後に許可が広がらないことも確かめる。

use crate::sql3748_common::{base_world, read, session_for, tx_as, verdict};

const T_ROWS: &str = "SELECT id, body FROM t ORDER BY id";
const S_T: &str = "SELECT id FROM s.t";

/// `stmts` を 1 つの Tx で順に流し、各文の表示（`[<状態>]` つき）と Tx の後の観測を返す。
fn script(label: &str, stmts: &[&str]) -> (Vec<String>, String, String) {
    let (core, _g) = base_world(label, true);
    let mut session = session_for("alice");
    let mut txn = core.new_session_transaction();
    let mut out = Vec::new();
    for sql in stmts {
        let r = tx_as(&core, "alice", &mut session, &mut txn, sql);
        out.push(format!("{} [{:?}]", verdict(&r), txn.status()));
    }
    (out, read(&core, "alice", T_ROWS), read(&core, "alice", S_T))
}

fn ids(rows: &str) -> Vec<char> {
    // `SignedInteger(<n>)` の n（1 桁）を順に拾う。
    rows.split("SignedInteger(")
        .skip(1)
        .filter_map(|p| p.chars().next())
        .collect()
}

#[test]
fn commit_makes_the_rows_and_the_schema_durable() {
    let (steps, rows, s_t) = script(
        "sql3748-rw-commit",
        &[
            "BEGIN",
            "CREATE SCHEMA s",
            "INSERT INTO t (id, body) VALUES (3, 'c')",
            "COMMIT",
        ],
    );
    assert!(steps[2].starts_with("Insert"), "{steps:?}");
    assert_eq!(ids(&rows), vec!['1', '2', '3'], "{rows}");
    assert!(s_t.starts_with("42P01|"), "{s_t}");
}

#[test]
fn rollback_leaves_neither_rows_nor_schema() {
    let (_, rows, s_t) = script(
        "sql3748-rw-rollback",
        &[
            "BEGIN",
            "CREATE SCHEMA s",
            "INSERT INTO t (id, body) VALUES (3, 'c')",
            "UPDATE t SET body = 'u' WHERE id = 1",
            "ROLLBACK",
        ],
    );
    assert_eq!(ids(&rows), vec!['1', '2'], "{rows}");
    assert!(rows.contains("Text(\"a\")") && !rows.contains("Text(\"u\")"));
    assert!(s_t.starts_with("3F000|"), "{s_t}");
}

#[test]
fn rollback_to_a_savepoint_before_the_ddl_drops_the_schema_and_its_rows() {
    let (steps, rows, s_t) = script(
        "sql3748-rw-sp-before",
        &[
            "BEGIN",
            "SAVEPOINT a",
            "CREATE SCHEMA s",
            "INSERT INTO t (id, body) VALUES (3, 'c')",
            "ROLLBACK TO a",
            "INSERT INTO t (id, body) VALUES (4, 'd')",
            "COMMIT",
        ],
    );
    assert!(steps[5].starts_with("Insert"), "{steps:?}");
    assert_eq!(ids(&rows), vec!['1', '2', '4'], "{rows}");
    assert!(s_t.starts_with("3F000|"), "{s_t}");
}

#[test]
fn rollback_to_a_savepoint_after_the_ddl_keeps_the_schema() {
    let (steps, rows, s_t) = script(
        "sql3748-rw-sp-after",
        &[
            "BEGIN",
            "CREATE SCHEMA s",
            "SAVEPOINT b",
            "INSERT INTO t (id, body) VALUES (3, 'c')",
            "ROLLBACK TO b",
            "INSERT INTO t (id, body) VALUES (4, 'd')",
            "COMMIT",
        ],
    );
    assert!(steps[5].starts_with("Insert"), "{steps:?}");
    assert_eq!(ids(&rows), vec!['1', '2', '4'], "{rows}");
    assert!(
        s_t.starts_with("3F000|") || s_t.starts_with("42P01|"),
        "{s_t}"
    );
}

#[test]
fn rolled_back_schema_is_gone_inside_the_tx_and_can_be_stacked_again() {
    let (steps, rows, s_t) = script(
        "sql3748-rw-restack",
        &[
            "BEGIN",
            "SAVEPOINT a",
            "CREATE SCHEMA s",
            "ROLLBACK TO a",
            // 取り消した SCHEMA は Tx の中でも無い（`s` の無い世界と同じ `3F000`）。
            "SELECT id FROM s.t",
            "ROLLBACK TO a",
            "CREATE SCHEMA s",
            "INSERT INTO t (id, body) VALUES (3, 'c')",
            "COMMIT",
        ],
    );
    assert!(steps[4].starts_with("3F000|"), "{steps:?}");
    assert!(steps[7].starts_with("Insert"), "{steps:?}");
    assert_eq!(ids(&rows), vec!['1', '2', '3'], "{rows}");
    assert!(s_t.starts_with("42P01|"), "{s_t}");
}

/// 印は戻さない: `ROLLBACK TO` の後も、閉じた形（表・型以外の DDL）は閉じたまま（許可が広がらない）。
// intentional: docs/design/explicit-transaction.md
#[test]
fn rollback_to_does_not_widen_what_is_accepted() {
    let (steps, _, _) = script(
        "sql3748-rw-closed",
        &[
            "BEGIN",
            "CREATE TABLE p (id BIGINT PRIMARY KEY)",
            "SAVEPOINT a",
            "CREATE SCHEMA s",
            "ROLLBACK TO a",
            "CREATE SEQUENCE q",
        ],
    );
    assert!(steps[5].starts_with("0A000|"), "{steps:?}");
    assert!(steps[5].ends_with("[Failed]"), "{steps:?}");
}

#[test]
fn a_failed_statement_aborts_the_tx_and_leaves_no_partial_effect() {
    let (steps, rows, s_t) = script(
        "sql3748-rw-failed",
        &[
            "BEGIN",
            "CREATE SCHEMA s",
            "INSERT INTO t (id, body) VALUES (3, 'c'), (1, 'dup')",
            "INSERT INTO t (id, body) VALUES (5, 'e')",
            "ROLLBACK",
        ],
    );
    assert!(steps[2].starts_with("23505|") && steps[2].ends_with("[Failed]"));
    assert!(steps[3].starts_with("25P02|"), "{steps:?}");
    assert_eq!(ids(&rows), vec!['1', '2'], "{rows}");
    assert!(s_t.starts_with("3F000|"), "{s_t}");
}
