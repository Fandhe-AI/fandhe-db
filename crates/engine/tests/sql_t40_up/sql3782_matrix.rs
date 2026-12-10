//! 表・SEQUENCE の単独 `RENAME TO` を積んだ Tx の後続文を、DDL を先に確定させた世界と比べる（SQL-80 のポインタ、
//! Issue #3782。設計記録: `docs/design/explicit-transaction.md`「#3782 の実装記録」）。
//! 各行は「両世界の一致」と絶対値（結果・SQLSTATE）を同時に固定する。

use crate::sql3782_common::{owner_session, Worlds};

const SETUP: &[&str] = &[
    "CREATE TABLE t (id INTEGER PRIMARY KEY, v INTEGER)",
    "INSERT INTO t (id, v) VALUES (1, 10), (2, 20)",
    "CREATE SEQUENCE s START 5",
];

/// (後続文, 期待する簡約表示)。
const TABLE_ROWS: &[(&str, &str)] = &[
    (
        "SELECT id, v FROM t ORDER BY id",
        "42P01: undefined table: t",
    ),
    ("SELECT id, v FROM u ORDER BY id", "ok SELECT 2 [1,10;2,20]"),
    (
        "INSERT INTO t (id, v) VALUES (3, 30)",
        "42P01: undefined table: t",
    ),
    ("INSERT INTO u (id, v) VALUES (3, 30)", "ok INSERT 1"),
    ("UPDATE u SET v = 0 WHERE id = 1", "ok UPDATE 1"),
    (
        "UPDATE t SET v = 0 WHERE id = 1",
        "42P01: undefined table: t",
    ),
    ("DELETE FROM u WHERE id = 2", "ok DELETE 1"),
    ("DELETE FROM t WHERE id = 2", "42P01: undefined table: t"),
    ("TRUNCATE u", "ok Truncate"),
    ("TRUNCATE t", "42P01: undefined table: t"),
    ("EXPLAIN SELECT id FROM u", "ok Explain"),
    ("EXPLAIN SELECT id FROM t", "42P01: undefined table: t"),
    (
        "INSERT INTO u (id, v) VALUES (1, 1)",
        "23505: unique constraint violation",
    ),
];

const RENAME_T: &str = "ALTER TABLE t RENAME TO u";

/// 表の `RENAME TO` の後の各後続文が、基準の世界と一致し、絶対値とも一致する。
#[test]
fn table_rename_follow_ups_match_the_committed_world() {
    let w = Worlds::new("sql3782-table", SETUP, &[RENAME_T]);
    let mut who = owner_session();
    for (sql, expect) in TABLE_ROWS {
        let a = w.oracle_run(&mut who, &[sql]);
        let b = w.stacked_run(&mut who, &[RENAME_T], &[sql]);
        assert_eq!(a, b, "{sql}");
        assert_eq!(b, vec![expect.to_string()], "{sql}");
    }
}

/// 連鎖 `t -> u -> v` の後は、中間の名前も元の名前も無く、最後の名前だけが元の行を指す。
#[test]
fn chained_renames_resolve_only_the_last_name() {
    let chain = ["ALTER TABLE t RENAME TO u", "ALTER TABLE u RENAME TO v"];
    let w = Worlds::new("sql3782-chain", SETUP, &chain);
    let mut who = owner_session();
    let stmts = [
        "SELECT id FROM t",
        "SELECT id FROM u",
        "SELECT id FROM v ORDER BY id",
        "INSERT INTO v (id, v) VALUES (9, 9)",
    ];
    let expect = [
        "42P01: undefined table: t",
        "42P01: undefined table: u",
        "ok SELECT 2 [1;2]",
        "ok INSERT 1",
    ];
    for (sql, want) in stmts.iter().zip(expect) {
        let a = w.oracle_run(&mut who, &[sql]);
        let b = w.stacked_run(&mut who, &chain, &[sql]);
        assert_eq!(a, b, "{sql}");
        assert_eq!(b, [want], "{sql}");
    }
}

/// RENAME の前に旧名へ書き、後に新名へ書いて COMMIT すると、両方の行が新名で見える。
#[test]
fn writes_before_and_after_rename_commit_under_the_new_name() {
    use crate::sql3737_txn_update_delete_triggers::tx;
    let w = Worlds::new("sql3782-commit", SETUP, &[]);
    let core = &w.stacked;
    let mut who = owner_session();
    let mut t = core.new_session_transaction();
    for q in [
        "BEGIN",
        "INSERT INTO t (id, v) VALUES (3, 30)",
        RENAME_T,
        "INSERT INTO u (id, v) VALUES (4, 40)",
        "COMMIT",
    ] {
        tx(core, "alice", &mut who, &mut t, q).unwrap_or_else(|e| panic!("{q}: {e:?}"));
    }
    let after = w.stacked_run(
        &mut who,
        &[],
        &["SELECT id FROM u ORDER BY id", "SELECT id FROM t"],
    );
    assert_eq!(
        after,
        ["ok SELECT 4 [1;2;3;4]", "42P01: undefined table: t"]
    );
}

/// 入れ替え・元の名前への戻し・消した名前への改名・旧名の取り直しは、確定済みカタログの名前が別のオブジェクトを
/// 指しうるため固定文言の `0A000` で閉じたまま（対象の有無で文言が変わらない）。
/// tracked: #3533
#[test]
fn renames_onto_committed_names_stay_closed() {
    use crate::sql3737_txn_update_delete_triggers::tx;
    use crate::sql3782_common::{step_ok, tag};
    let setup = [
        "CREATE ROLE ra",
        "CREATE TABLE t (id INTEGER PRIMARY KEY, v INTEGER)",
        "CREATE TABLE o (id INTEGER PRIMARY KEY, v INTEGER)",
    ];
    let w = Worlds::new("sql3782-closed", &setup, &[]);
    let mut who = owner_session();
    let closed = "0A000: not supported inside an explicit transaction: this statement is not supported after DDL inside a transaction block yet";
    let cases: [(&[&str], &str); 4] = [
        (
            &["ALTER TABLE t RENAME TO tmp", "ALTER TABLE o RENAME TO t"],
            "SELECT id FROM t",
        ),
        (
            &["DROP TABLE o", "ALTER TABLE t RENAME TO o"],
            "SELECT id FROM o",
        ),
        (
            &["ALTER TABLE t RENAME TO u", "CREATE TABLE t (id INTEGER)"],
            "SELECT id FROM t",
        ),
        (
            &["ALTER TABLE t RENAME TO u", "ALTER TABLE u RENAME TO t"],
            "SELECT id FROM t",
        ),
    ];
    for (i, (ddl, q)) in cases.iter().enumerate() {
        let mut t = w.stacked.new_session_transaction();
        step_ok(&w.stacked, &mut who, &mut t, "BEGIN");
        for d in *ddl {
            step_ok(&w.stacked, &mut who, &mut t, d);
        }
        let last = tag(&tx(&w.stacked, "alice", &mut who, &mut t, q));
        let _ = tx(&w.stacked, "alice", &mut who, &mut t, "ROLLBACK");
        assert_eq!(last, closed, "case {i}");
    }
}

/// SEQUENCE の `RENAME TO`。旧名は無く、新名の `nextval`・`setval` は基準と一致する。
#[test]
fn sequence_rename_follow_ups_match_the_committed_world() {
    let rn = "ALTER SEQUENCE s RENAME TO s2";
    let setup = [
        "CREATE SEQUENCE s START 5",
        "CREATE TABLE p (id BIGINT PRIMARY KEY, n BIGINT)",
    ];
    let w = Worlds::new("sql3782-seq", &setup, &[rn]);
    let mut who = owner_session();
    let ins = |seq: &str| {
        format!(
            "INSERT INTO p (id, n) VALUES (1, nextval('{seq}')) RETURNING n USING OPERATION_ID 'op-1'"
        )
    };
    let (old, new) = (ins("s"), ins("s2"));
    let rows = [
        old.as_str(),
        new.as_str(),
        "SELECT setval('s2', 50)",
        "SELECT setval('s', 50)",
    ];
    for sql in rows {
        let a = w.oracle_run(&mut who, &[sql]);
        let b = w.stacked_run(&mut who, &[rn], &[sql]);
        println!("SEQ {sql} => {b:?}");
        assert_eq!(a, b, "{sql}");
    }
    let new_out = w.stacked_run(&mut who, &[rn], &[new.as_str()]);
    assert!(new_out[0].starts_with("ok"), "{new_out:?}");
    let old_out = w.stacked_run(&mut who, &[rn], &[old.as_str()]);
    assert!(old_out[0].starts_with("42P01"), "{old_out:?}");
}
