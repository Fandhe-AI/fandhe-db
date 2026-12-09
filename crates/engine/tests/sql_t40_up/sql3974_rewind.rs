//! DDL を積んだ Tx のビュー書き込みの終端と巻き戻し（SQL-80・TABLE-43 のポインタ、Issue #3974）。COMMIT・ROLLBACK・
//! `ROLLBACK TO` の後の状態を、Tx の中と終端後の autocommit の両方で、同じ DDL を先に確定させた世界と比べる。
//! DDL 済みの Tx では指紋の不一致による再試行（`55P03`）が起きない。

use crate::sql3743_common::operator;
use crate::sql3769_common::built;
use crate::sql3974_common::{run_pair, script};

const DDL: [&str; 1] = ["ALTER TABLE u ADD COLUMN extra TEXT"];
const READS: [&str; 1] = ["SELECT id, body FROM u ORDER BY id"];
const INSERT: &str = "INSERT INTO vw (id, body) VALUES (10, 'n')";
const SELECT: &str = "SELECT id, body FROM vw ORDER BY id";

#[test]
fn commit_publishes_the_write_and_rollback_leaves_no_trace() {
    let (a, b) = run_pair("w3974-commit", &DDL, &[INSERT, SELECT, "COMMIT"], &READS);
    assert_eq!(a, b);
    assert_eq!(
        a,
        [
            "Insert(InsertOutcome { rows_affected: 1, incremental: None }) [InTransaction]",
            "ROWS [1,a;2,b;3,c;10,n] [InTransaction]",
            "Commit [Idle]",
            "ROWS [1,a;2,b;3,c;10,n]",
        ]
    );
    let (a, b) = run_pair("w3974-rollback", &DDL, &[INSERT, "ROLLBACK"], &READS);
    assert_eq!(a, b);
    assert_eq!(a.last().map(String::as_str), Some("ROWS [1,a;2,b;3,c]"));
}

#[test]
fn savepoint_after_the_ddl_rewinds_only_the_later_write() {
    let rest = [
        "SAVEPOINT s",
        INSERT,
        "ROLLBACK TO s",
        "INSERT INTO vw (id, body) VALUES (11, 'm')",
        "COMMIT",
    ];
    let (a, b) = run_pair("w3974-sp-after", &DDL, &rest, &READS);
    assert_eq!(a, b);
    assert_eq!(
        a.last().map(String::as_str),
        Some("ROWS [1,a;2,b;3,c;11,m]")
    );
}

#[test]
fn savepoint_before_the_ddl_rewinds_the_ddl_and_the_write() {
    let a = built("w3974-sp-before-a", &[]);
    let b = built("w3974-sp-before-b", &DDL);
    let tail = [
        INSERT,
        "ROLLBACK TO s",
        "INSERT INTO vw (id, body) VALUES (11, 'm')",
        SELECT,
        "COMMIT",
    ];
    let mut steps_a = vec!["SAVEPOINT s", DDL[0]];
    steps_a.extend(tail);
    let mut steps_b = vec!["SAVEPOINT s"];
    steps_b.extend(tail);
    let mut out_a = script(&a, "alice", &mut operator("alice"), &steps_a);
    out_a.remove(2);
    let out_b = script(&b, "alice", &mut operator("alice"), &steps_b);
    assert_eq!(out_a, out_b);
    assert_eq!(
        crate::sql3974_common::read(&a, "alice", READS[0]),
        "ROWS [1,a;2,b;3,c;11,m]"
    );
}

#[test]
fn no_fingerprint_retry_surfaces_after_the_ddl() {
    let (a, _) = run_pair(
        "w3974-retry",
        &DDL,
        &[
            "UPDATE vw SET body = 'x' WHERE id = 1",
            "INSERT INTO vw (id, body) VALUES (1, 'dup')",
        ],
        &READS,
    );
    assert_eq!(a[0], "UPDATE 1 [InTransaction]");
    assert_eq!(a[1], "23505: unique constraint violation [Failed]");
    assert!(a.iter().all(|o| !o.contains("55P03")), "{a:?}");
    assert_eq!(a[2], "ROWS [1,a;2,b;3,c]");
}
