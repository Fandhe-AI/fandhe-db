//! `CREATE SCHEMA s` だけを積んだ Tx のデータ変更 CTE・`setval`・CTAS の巻き戻し（Issue #4036。SQL-63・SQL-52・SQL-80・
//! TABLE-27 のポインタ。親 #3700）。COMMIT・ROLLBACK・DDL の前後の SAVEPOINT への `ROLLBACK TO` の後の状態を、Tx の中と
//! 終端後の autocommit で固定する。

use crate::sql4036_common::*;

const CTE: &str =
    "WITH x AS (INSERT INTO t (id, body) VALUES (10, 'n') RETURNING id) SELECT id FROM x";
const CTAS: &str = "CREATE TABLE s.dst AS SELECT id FROM t";
const OBS: &str =
    "INSERT INTO obs (id, n) VALUES (901, nextval('q')) RETURNING n USING OPERATION_ID 'op-901'";

/// `stmts` を 1 つのセッションで順に流した各文の表示と、終端後の観測 `after`。
fn script(stmts: &[&str], after: &[&str]) -> (Vec<String>, Vec<String>) {
    let (core, _g) = base_world("sql4036-rewind", true);
    for p in PUBLIC_PRE {
        auto(&core, "alice", p);
    }
    let mut session = session_for("alice");
    let mut txn = core.new_session_transaction();
    let mut out = Vec::new();
    for sql in stmts {
        let r = tx_as(&core, "alice", &mut session, &mut txn, sql);
        out.push(format!("{} [{:?}]", verdict(&r), txn.status()));
    }
    let seen = after.iter().map(|q| read(&core, "alice", q)).collect();
    (out, seen)
}

const AFTER: &[&str] = &[
    "SELECT id, body FROM t ORDER BY id",
    "SELECT id FROM s.dst ORDER BY id",
    OBS,
];

#[test]
fn commit_keeps_every_effect() {
    let (o, a) = script(
        &[
            "BEGIN",
            "CREATE SCHEMA s",
            CTE,
            "SELECT setval('q', 42)",
            CTAS,
            "SELECT id FROM s.dst ORDER BY id",
            "COMMIT",
        ],
        AFTER,
    );
    assert!(o[2].contains("SignedInteger(10)"), "{o:?}");
    assert!(o[3].contains("SignedInteger(42)"), "{o:?}");
    assert!(
        o[5].contains("SignedInteger(1)") && o[5].contains("SignedInteger(2)"),
        "{o:?}"
    );
    assert!(o[6].starts_with("Commit"), "{o:?}");
    assert!(a[0].contains("SignedInteger(10)"), "{a:?}");
    assert!(a[1].contains("SignedInteger(2)"), "{a:?}");
    assert!(a[2].contains("SignedInteger(43)"), "{a:?}");
}

#[test]
fn rollback_leaves_no_table_rows_or_schema() {
    let (_, a) = script(
        &["BEGIN", "CREATE SCHEMA s", CTE, CTAS, "ROLLBACK"],
        &[
            "SELECT id, body FROM t ORDER BY id",
            "SELECT id FROM s.dst",
            "SELECT id FROM public.dst",
        ],
    );
    assert_eq!(
        a[0],
        "rows [[SignedInteger(1), Text(\"a\")], [SignedInteger(2), Text(\"b\")]]"
    );
    assert!(a[1].starts_with("3F000|"), "{a:?}");
    assert!(a[2].starts_with("42P01|"), "{a:?}");
}

/// DDL の後の SAVEPOINT へ戻すと、表・行・SCHEMA は残り、CTAS の表と CTE の行は消える。
#[test]
fn rollback_to_a_savepoint_after_the_ddl_undoes_only_what_came_later() {
    let (o, a) = script(
        &[
            "BEGIN",
            "CREATE SCHEMA s",
            "SAVEPOINT b",
            CTE,
            CTAS,
            "ROLLBACK TO b",
            "SELECT id, body FROM t ORDER BY id",
            "COMMIT",
        ],
        AFTER,
    );
    assert!(!o[6].contains("SignedInteger(10)"), "{o:?}");
    assert!(o[7].starts_with("Commit"), "{o:?}");
    assert_eq!(
        a[0],
        "rows [[SignedInteger(1), Text(\"a\")], [SignedInteger(2), Text(\"b\")]]"
    );
    assert!(a[1].starts_with("42P01|"), "{a:?}");
}

/// DDL の前の SAVEPOINT へ戻すと SCHEMA ごと消え、その後の同名の CTAS も通る（印は戻らず安全側へ寄るだけ）。
#[test]
fn rollback_to_a_savepoint_before_the_ddl_removes_the_schema() {
    let (o, a) = script(
        &[
            "BEGIN",
            "SAVEPOINT a",
            "CREATE SCHEMA s",
            CTAS,
            "ROLLBACK TO a",
            "SELECT id FROM t ORDER BY id",
            "CREATE TABLE dst2 AS SELECT id FROM t",
            "COMMIT",
        ],
        &["SELECT id FROM s.dst", "SELECT id FROM dst2 ORDER BY id"],
    );
    assert!(o[3].contains("CreateTableAs"), "{o:?}");
    assert!(o[5].starts_with("rows"), "{o:?}");
    assert!(o[6].contains("CreateTableAs"), "{o:?}");
    assert!(a[0].starts_with("3F000|"), "{a:?}");
    assert!(a[1].contains("SignedInteger(2)"), "{a:?}");
}

/// `setval` は採番状態を書く。`ROLLBACK` の後の値を絶対値で固定する（オラクルと同じ）。
#[test]
fn setval_state_after_rollback_matches_the_same_script_without_the_schema() {
    let with_schema = script(
        &[
            "BEGIN",
            "CREATE SCHEMA s",
            "SELECT setval('q', 42)",
            "ROLLBACK",
        ],
        &[OBS],
    );
    let without = script(&["BEGIN", "SELECT setval('q', 42)", "ROLLBACK"], &[OBS]);
    assert_eq!(with_schema.1, without.1);
}
