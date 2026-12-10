//! `RENAME COLUMN` を積んだ Tx の後で、列に依存するオブジェクト（CHECK・生成列・DEFAULT・式索引・部分索引・
//! 外部キー）が新しい列名で働き、旧い列名が `42703` になること（SQL-80 のポインタ、Issue #4236）。
//! 比較対象の世界は、同じ改名を autocommit で先に確定させた世界。

use crate::sql3782_common::{owner_session, Worlds};

const RENAME: &str = "ALTER TABLE t RENAME COLUMN a TO b";

/// 各文を別々の Tx で流し、両世界が一致することと、絶対値（`want` の接頭辞）を確かめる。
fn check(label: &str, setup: &[&str], rows: &[(&str, &str)]) {
    let w = Worlds::new(&format!("sql4236-deps-{label}"), setup, &[RENAME]);
    for (q, want) in rows {
        let oracle = w.oracle_run(&mut owner_session(), &[q]).remove(0);
        let stacked = w
            .stacked_run(&mut owner_session(), &[RENAME], &[q])
            .remove(0);
        assert_eq!(oracle, stacked, "{label}: {q}");
        assert!(stacked.starts_with(want), "{label}: {q}: {stacked}");
    }
}

/// 同じ Tx に `stmts` を順に流し、各段が両世界で一致することと、絶対値（段ごとの接頭辞）を確かめる。
/// 書き込みの後に SELECT を置いて、`RETURNING` が捨てる行の値（生成列・DEFAULT）を観測する。
fn check_seq(label: &str, setup: &[&str], steps: &[(&str, &str)]) {
    let w = Worlds::new(&format!("sql4236-deps-seq-{label}"), setup, &[RENAME]);
    let qs: Vec<&str> = steps.iter().map(|(q, _)| *q).collect();
    let oracle = w.oracle_run(&mut owner_session(), &qs);
    let stacked = w.stacked_run(&mut owner_session(), &[RENAME], &qs);
    assert_eq!(oracle, stacked, "{label}");
    for ((q, want), got) in steps.iter().zip(&stacked) {
        assert!(got.starts_with(want), "{label}: {q}: {got}");
    }
}

/// CHECK は新しい列名の違反を `23514` で拒否し、適合する値は通す。
#[test]
fn check_constraint_follows_the_new_name() {
    check(
        "check",
        &[
            "CREATE TABLE t (id INTEGER PRIMARY KEY, a INTEGER, CHECK (a > 0))",
            "INSERT INTO t (id, a) VALUES (1, 5)",
        ],
        &[
            ("INSERT INTO t (id, b) VALUES (2, -1)", "23514"),
            ("INSERT INTO t (id, b) VALUES (2, 3)", "ok INSERT 1"),
            ("UPDATE t SET b = 0 WHERE id = 1", "23514"),
            ("UPDATE t SET b = 9 WHERE id = 1", "ok UPDATE 1"),
            ("INSERT INTO t (id, a) VALUES (2, 3)", "42703"),
            ("SELECT a FROM t", "42703"),
            ("SELECT b FROM t", "ok SELECT 1 [5]"),
        ],
    );
}

/// 生成列は新しい列名の更新に追随し、旧い列名では書けない。
#[test]
fn generated_column_follows_the_new_name() {
    check(
        "gen",
        &[
            "CREATE TABLE t (id INTEGER PRIMARY KEY, a INTEGER, g INTEGER GENERATED ALWAYS AS (a * 2) STORED)",
            "INSERT INTO t (id, a) VALUES (1, 5)",
        ],
        &[
            ("SELECT g FROM t WHERE id = 1", "ok SELECT 1 [10]"),
            ("UPDATE t SET b = 7 WHERE id = 1", "ok UPDATE 1"),
            ("INSERT INTO t (id, b) VALUES (2, 4) RETURNING g", "ok"),
            ("INSERT INTO t (id, a) VALUES (2, 4)", "42703"),
            ("UPDATE t SET a = 7 WHERE id = 1", "42703"),
        ],
    );
}

/// 生成列の値は、改名後の UPDATE・INSERT の後に同じ Tx で SELECT して観測する。
#[test]
fn generated_column_values_are_observed_in_the_same_tx() {
    check_seq(
        "gen",
        &[
            "CREATE TABLE t (id INTEGER PRIMARY KEY, a INTEGER, g INTEGER GENERATED ALWAYS AS (a * 2) STORED)",
            "INSERT INTO t (id, a) VALUES (1, 5)",
        ],
        &[
            ("UPDATE t SET b = 7 WHERE id = 1", "ok UPDATE 1"),
            ("SELECT g FROM t WHERE id = 1", "ok SELECT 1 [14]"),
            ("INSERT INTO t (id, b) VALUES (2, 4)", "ok INSERT 1"),
            ("SELECT g FROM t WHERE id = 2", "ok SELECT 1 [8]"),
        ],
    );
}

/// DEFAULT（式・`nextval`）の値は、改名した列を省いた INSERT の後に同じ Tx で SELECT して観測する。
#[test]
fn default_values_are_observed_in_the_same_tx() {
    check_seq(
        "default",
        &[
            "CREATE TABLE t (id INTEGER PRIMARY KEY, a INTEGER DEFAULT 42, k INTEGER)",
            "INSERT INTO t (id, a) VALUES (1, 5)",
        ],
        &[
            ("INSERT INTO t (id) VALUES (2)", "ok INSERT 1"),
            ("SELECT b FROM t WHERE id = 2", "ok SELECT 1 [42]"),
        ],
    );
    check_seq(
        "default-seq",
        &[
            "CREATE SEQUENCE sq START 50",
            "CREATE TABLE t (id INTEGER PRIMARY KEY, a BIGINT DEFAULT nextval('sq'))",
        ],
        &[
            ("INSERT INTO t (id) VALUES (1)", "ok INSERT 1"),
            ("SELECT b FROM t WHERE id = 1", "ok SELECT 1 [50]"),
        ],
    );
}

/// DEFAULT（式・`nextval`）は改名した列を省いた INSERT でも入る。
#[test]
fn default_follows_the_new_name() {
    check(
        "default",
        &[
            "CREATE TABLE t (id INTEGER PRIMARY KEY, a INTEGER DEFAULT 42, k INTEGER)",
            "INSERT INTO t (id, a) VALUES (1, 5)",
        ],
        &[
            ("INSERT INTO t (id) VALUES (2) RETURNING b", "ok Returning"),
            ("INSERT INTO t (id, b) VALUES (2, DEFAULT)", "ok INSERT 1"),
            ("INSERT INTO t (id, a) VALUES (2, DEFAULT)", "42703"),
            ("SELECT b FROM t WHERE id = 1", "ok SELECT 1 [5]"),
        ],
    );
    check(
        "default-seq",
        &[
            "CREATE SEQUENCE sq START 50",
            "CREATE TABLE t (id INTEGER PRIMARY KEY, a BIGINT DEFAULT nextval('sq'))",
        ],
        &[
            ("INSERT INTO t (id) VALUES (1) RETURNING b", "ok Returning"),
            ("INSERT INTO t (id) VALUES (1)", "ok INSERT 1"),
            ("INSERT INTO t (id, a) VALUES (1, 1)", "42703"),
        ],
    );
}

/// 式索引・部分索引・UNIQUE 部分索引は新しい列名で働く。
#[test]
fn expression_and_partial_indexes_follow_the_new_name() {
    check(
        "index",
        &[
            "CREATE TABLE t (id INTEGER PRIMARY KEY, a INTEGER, v INTEGER)",
            "CREATE INDEX t_expr ON t ((a + 1))",
            "CREATE UNIQUE INDEX t_part ON t (v) WHERE a > 0",
            "INSERT INTO t (id, a, v) VALUES (1, 5, 100)",
            "INSERT INTO t (id, a, v) VALUES (2, -5, 100)",
        ],
        &[
            ("SELECT id FROM t WHERE b + 1 = 6", "ok SELECT 1 [1]"),
            ("SELECT id FROM t WHERE a + 1 = 6", "42703"),
            ("EXPLAIN SELECT id FROM t WHERE b + 1 = 6", "ok"),
            ("SELECT id FROM t WHERE b > 0", "ok SELECT 1 [1]"),
            ("INSERT INTO t (id, b, v) VALUES (3, 1, 100)", "23505"),
            (
                "INSERT INTO t (id, b, v) VALUES (3, -1, 100)",
                "ok INSERT 1",
            ),
            ("INSERT INTO t (id, a, v) VALUES (3, 1, 100)", "42703"),
        ],
    );
}

/// ポリシーが参照する列の改名は autocommit と同じ `0A000` で拒否され、参照しない列の改名は受理される。
// intentional: docs/design/explicit-transaction.md
#[test]
fn policy_referenced_column_rename_is_refused_like_autocommit() {
    use crate::sql3737_txn_update_delete_triggers::{ctx, tx};
    use crate::sql3782_common::{step_ok, tag};
    let setup = [
        "CREATE TABLE t (id INTEGER PRIMARY KEY, a INTEGER, o INTEGER)",
        "ALTER TABLE t ENABLE ROW LEVEL SECURITY",
        "CREATE POLICY p ON t FOR ALL USING (a > 0)",
    ];
    let w = Worlds::new("sql4236-deps-policy", &setup, &[]);
    for (q, refused) in [
        (RENAME, true),
        ("ALTER TABLE t RENAME COLUMN o TO o2", false),
    ] {
        // 基準は明示 Tx を張らない autocommit。
        let auto_got =
            tag(&w
                .oracle
                .execute_sql_in_session(&ctx("alice"), &mut owner_session(), q));
        let mut s = owner_session();
        let mut t = w.stacked.new_session_transaction();
        step_ok(&w.stacked, &mut s, &mut t, "BEGIN");
        let stacked = tag(&tx(&w.stacked, "alice", &mut s, &mut t, q));
        let _ = tx(&w.stacked, "alice", &mut s, &mut t, "ROLLBACK");
        assert_eq!(auto_got, stacked, "{q}");
        if refused {
            assert!(stacked.starts_with("0A000"), "{q}: {stacked}");
        } else {
            assert!(stacked.starts_with("ok"), "{q}: {stacked}");
        }
    }
}

/// 外部キー（親側）は新しい列名で働く。
#[test]
fn foreign_keys_follow_the_new_name() {
    check(
        "fk",
        &[
            "CREATE TABLE t (id INTEGER PRIMARY KEY, a INTEGER UNIQUE)",
            "INSERT INTO t (id, a) VALUES (1, 10)",
            "CREATE TABLE child (id INTEGER PRIMARY KEY, c INTEGER REFERENCES t (a))",
            "INSERT INTO child (id, c) VALUES (1, 10)",
        ],
        &[
            ("INSERT INTO child (id, c) VALUES (2, 10)", "ok INSERT 1"),
            ("INSERT INTO child (id, c) VALUES (2, 99)", "23503"),
            ("DELETE FROM t WHERE b = 10", "23503"),
            ("UPDATE t SET b = 11 WHERE id = 1", "23503"),
            (
                "INSERT INTO t (id, b) VALUES (1, 10) ON CONFLICT (b) DO NOTHING",
                "ok INSERT 0",
            ),
            (
                "INSERT INTO t (id, b) VALUES (1, 10) ON CONFLICT (a) DO NOTHING",
                "42P10",
            ),
        ],
    );
}
