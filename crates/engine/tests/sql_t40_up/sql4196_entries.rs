//! 作り直した名前への参照を、暗黙 Tx（複数文メッセージ）・簡易クエリの COPY・EXPLAIN で固定する
//! （SQL-80 のポインタ、Issue #4196。設計記録: `docs/design/explicit-transaction.md`「#4196 の実装記録」）。
//!
//! 比較対象の世界・明示 Tx・暗黙 Tx の 3 つで、簡約表示と確定後の状態が一致することを `observe_all` が確かめる。
//! 一致に加えて、先頭の応答の絶対値（SQLSTATE・件数・行）を固定する。

use crate::sql4196_common::{observe_all, run, state, world, Entry, Kind, INDEX, SEQ, TABLE, VIEW};

const COPY_ROWS: &str = "COPY t (id, w) FROM STDIN\n1\ta\n2\tb\n";

/// `(文, 先頭の応答の接頭辞, 確定後の状態)`。状態が `None` の文は失敗して全体が戻る（状態は比べない）。
type Case = (&'static str, &'static str, Option<&'static str>);

fn check(kind: &Kind, cases: &[Case]) {
    for (q, want_prefix, want_state) in cases {
        let (got, st) = observe_all(kind, None, &[q]);
        assert!(got[0].starts_with(want_prefix), "{q}: {got:?}");
        match want_state {
            Some(s) => {
                assert_eq!(got.last().map(String::as_str), Some("COMMIT"), "{q}");
                assert_eq!(&st, s, "{q}");
            }
            None => assert_eq!(got.last().map(String::as_str), Some("ABORT"), "{q}"),
        }
    }
}

const COPY_ROWS_AFTER: &str = "COPY t (id, w) FROM STDIN\n2\tb\n3\tc\n";

#[test]
fn table_references_after_recreate() {
    check(
        &TABLE,
        &[
            ("SELECT id FROM t", "ROWS []", Some("")),
            ("SELECT w FROM t", "ROWS []", Some("")),
            ("SELECT v FROM t", "42703", None),
            (
                "INSERT INTO t (id) VALUES (1)",
                "Insert(InsertOutcome { rows_affected: 1",
                Some("1,d"),
            ),
            ("INSERT INTO t (id) VALUES (-1)", "23514", None),
            ("UPDATE t SET w = 'x'", "UPDATE 0", Some("")),
            ("DELETE FROM t", "DELETE 0", Some("")),
            ("TRUNCATE t", "Truncate", Some("")),
            (COPY_ROWS, "COPY 2", Some("1,a;2,b")),
            ("COPY t (v) FROM STDIN\n1\n", "42703", None),
            ("COPY t TO STDOUT", "COPY 0 Text", Some("")),
            ("COPY (SELECT w FROM t) TO STDOUT", "COPY 0 Text", Some("")),
        ],
    );
}

#[test]
fn table_explain_after_recreate_reads_the_new_definition() {
    check(
        &TABLE,
        &[
            ("EXPLAIN SELECT v FROM t", "42703", None),
            ("EXPLAIN SELECT w FROM t", "Explain(", Some("")),
            (
                "EXPLAIN INSERT INTO t (id) VALUES (1)",
                "Explain(",
                Some(""),
            ),
            ("EXPLAIN UPDATE t SET w = 'x'", "Explain(", Some("")),
            ("EXPLAIN DELETE FROM t", "Explain(", Some("")),
            ("EXPLAIN ANALYZE SELECT w FROM t", "Explain(", Some("")),
            (
                "EXPLAIN ANALYZE INSERT INTO t (id) VALUES (1)",
                "Explain(",
                Some("1,d"),
            ),
        ],
    );
}

#[test]
fn view_references_after_recreate() {
    check(
        &VIEW,
        &[
            ("SELECT x FROM vw", "ROWS [5]", Some("5")),
            ("SELECT id FROM vw", "42703", None),
            ("EXPLAIN SELECT x FROM vw", "Explain(", Some("5")),
            ("EXPLAIN SELECT id FROM vw", "42703", None),
            (
                "COPY (SELECT x FROM vw) TO STDOUT",
                "COPY 1 Text",
                Some("5"),
            ),
            ("COPY (SELECT id FROM vw) TO STDOUT", "42703", None),
            ("COPY vw FROM STDIN\n1\n", "42P01", None),
        ],
    );
}

#[test]
fn sequence_references_after_recreate_start_at_the_new_start() {
    check(
        &SEQ,
        &[
            (
                "INSERT INTO p (id, n) VALUES (1, nextval('sq')) RETURNING n",
                "RETURNING Insert 1 [100]",
                Some("1,100"),
            ),
            (
                "EXPLAIN INSERT INTO p (id, n) VALUES (1, nextval('sq'))",
                "Explain(",
                Some(""),
            ),
            ("COPY p (id, n) FROM STDIN\n1\t7\n", "COPY 1", Some("1,7")),
        ],
    );
}

#[test]
fn index_taking_a_dropped_view_name_after_recreate() {
    check(
        &INDEX,
        &[
            ("SELECT id FROM b", "ROWS [1]", Some("1,5")),
            ("SELECT id FROM vw", "42P01", None),
            ("EXPLAIN SELECT id FROM vw", "42P01", None),
            ("EXPLAIN SELECT id FROM b", "Explain(", Some("1,5")),
            (
                "COPY (SELECT id FROM b) TO STDOUT",
                "COPY 1 Text",
                Some("1,5"),
            ),
            ("COPY (SELECT id FROM vw) TO STDOUT", "42P01", None),
        ],
    );
}

/// 複数の参照を 1 つのメッセージに並べても、3 つの世界で一致する。
#[test]
fn several_references_in_one_message_match() {
    let (got, st) = observe_all(
        &TABLE,
        None,
        &[
            "INSERT INTO t (id) VALUES (1)",
            "UPDATE t SET w = 'u'",
            "SELECT w FROM t",
            COPY_ROWS_AFTER,
        ],
    );
    assert_eq!(got.last().map(String::as_str), Some("COMMIT"), "{got:?}");
    assert_eq!(got[2], "ROWS [u]");
    assert_eq!(got[3], "COPY 2");
    assert_eq!(st, "1,u;2,b;3,c");
}

/// 途中で失敗した複数文メッセージは全体が戻る。旧定義は確定済みのカタログに残り、続く autocommit で旧定義のとおり読める。
#[test]
fn failing_message_restores_the_old_definition() {
    for kind in [&TABLE, &VIEW, &SEQ, &INDEX] {
        let untouched = {
            let (core, _g) = world(&format!("sql4196-old-{}", kind.name), kind, false, false);
            state(&core, kind.old_probe)
        };
        let (core, _g) = world(&format!("sql4196-fail-{}", kind.name), kind, false, false);
        // SEQUENCE は作り直した採番を 1 つ消費した後に失敗させ、全体が戻ることを見る。
        let msg: &[&str] = match kind.name {
            "table" => &["SELECT v FROM t"],
            "view" | "index" => &["SELECT id FROM vw"],
            _ => &[
                "INSERT INTO p (id, n) VALUES (1, nextval('sq'))",
                "SELECT id FROM nope",
            ],
        };
        let implicit = run(&core, Entry::Implicit, None, kind.ddl, msg);
        let (core2, _g2) = world(&format!("sql4196-failx-{}", kind.name), kind, false, false);
        let explicit = run(&core2, Entry::Explicit, None, kind.ddl, msg);
        let failed = &implicit[msg.len() - 1];
        if kind.name == "table" || kind.name == "view" {
            // 旧定義（`v`・`id`）は DDL の後では見えない。
            assert!(failed.starts_with("42703"), "{implicit:?}");
        } else {
            assert!(failed.starts_with("42P01"), "{implicit:?}");
        }
        assert_eq!(implicit, explicit, "{}", kind.name);
        assert_eq!(implicit.last().map(String::as_str), Some("ABORT"));
        assert_eq!(state(&core, kind.old_probe), untouched, "{}", kind.name);
        assert_eq!(state(&core2, kind.old_probe), untouched, "{}", kind.name);
        if kind.name == "sequence" {
            // SEQUENCE 自体が旧定義（START 5）へ戻り、作り直した定義（START 100）の採番が残らない。
            let (fresh, _g3) = world("sql4196-seqfresh", kind, false, false);
            let want = state(&fresh, "SELECT nextval('sq')");
            assert_eq!(state(&core, "SELECT nextval('sq')"), want);
            assert_eq!(state(&core2, "SELECT nextval('sq')"), want);
        }
    }
}
