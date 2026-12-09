//! DDL を積んだ Tx のビュー書き込みで閉じたままの形（SQL-80・TABLE-43 のポインタ、Issue #3974）。
//! INSTEAD OF トリガを持つビュー・結線していない DDL の後・PL/pgSQL 本体は固定文言の `0A000`、autocommit と同じ拒否
//! （自動更新不可の `55000`・matview の `42809`）は世界 B（同じ DDL を先に確定させた世界）と一致する。

use crate::sql3743_common::operator;
use crate::sql3769_common::built;
use crate::sql3974_common::{read, run_pair_with, script};

const FIXED: &str = "0A000: not supported inside an explicit transaction: this statement is not supported after DDL inside a transaction block yet [Failed]";
const ADD_COLUMN: &str = "ALTER TABLE u ADD COLUMN extra TEXT";

const INSTEAD_OF: [&str; 8] = [
    "CREATE SCHEMA s",
    "CREATE TABLE s.t (id BIGINT PRIMARY KEY, body TEXT)",
    "CREATE FUNCTION f_io() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NULL; END $$",
    "CREATE VIEW s.v AS SELECT id, body FROM s.t",
    "CREATE VIEW s.vx AS SELECT id, body FROM s.t LIMIT 2",
    "CREATE TRIGGER g_i INSTEAD OF INSERT ON s.v FOR EACH ROW EXECUTE FUNCTION f_io()",
    "CREATE TRIGGER g_u INSTEAD OF UPDATE ON s.vx FOR EACH ROW EXECUTE FUNCTION f_io()",
    "CREATE TRIGGER g_d INSTEAD OF DELETE ON s.v FOR EACH ROW EXECUTE FUNCTION f_io()",
];

// tracked: #3691
#[test]
fn instead_of_triggers_are_rejected_without_side_effects() {
    let w = built("r3974-io", &INSTEAD_OF);
    for stmt in [
        "INSERT INTO s.v (id, body) VALUES (1, 'a')",
        "UPDATE s.vx SET body = 'x' WHERE id = 1",
        "DELETE FROM s.v WHERE id = 1",
    ] {
        let out = script(&w, "alice", &mut operator("alice"), &[ADD_COLUMN, stmt]);
        assert_eq!(out[2], FIXED, "{stmt}");
        assert!(!out[2].contains("s.v") && !out[2].contains("g_"), "{stmt}");
        assert_eq!(read(&w, "alice", "SELECT id FROM s.t"), "ROWS []", "{stmt}");
    }
}

// intentional: docs/design/explicit-transaction.md
#[test]
fn rejections_shared_with_autocommit_match_the_oracle() {
    for (i, stmt) in [
        "INSERT INTO vv (id, body) VALUES (10, 'n')",
        "UPDATE vv SET body = 'x' WHERE id = 1",
        "DELETE FROM vv WHERE id = 1",
        "INSERT INTO mv (id, body) VALUES (10, 'n')",
        "DELETE FROM vw WHERE id IN (SELECT id FROM t)",
    ]
    .iter()
    .enumerate()
    {
        let (a, b) = run_pair_with(&format!("r3974-same-{i}"), &[], &[ADD_COLUMN], &[stmt], &[]);
        assert_eq!(a, b, "{stmt}");
        assert!(a[0].contains(": "), "{stmt}: {a:?}");
    }
}

// tracked: #3691, #3693
// intentional: docs/design/explicit-transaction.md
// 根拠の節: 「#4155 の整理記録」
#[test]
fn unwired_ddl_keeps_view_writes_closed() {
    for (label, ddls) in [
        (
            "renamed",
            vec!["DROP TABLE t", "CREATE TABLE t (id BIGINT PRIMARY KEY)"],
        ),
        ("schema", vec!["CREATE SCHEMA q"]),
        (
            "policy",
            vec![
                "ALTER TABLE u ENABLE ROW LEVEL SECURITY",
                "CREATE POLICY p ON u FOR SELECT USING (id > 0)",
            ],
        ),
    ] {
        let w = built(&format!("r3974-{label}"), &[]);
        let mut steps = ddls.clone();
        steps.push("INSERT INTO vw (id, body) VALUES (10, 'n')");
        let out = script(&w, "alice", &mut operator("alice"), &steps);
        let (last, done) = out.split_last().expect("output");
        assert!(
            done.iter().all(|o| !o.contains("[Failed]")),
            "{label}: {out:?}"
        );
        assert!(last.starts_with("0A000"), "{label}: {last}");
        assert_eq!(
            read(&w, "alice", "SELECT id FROM u ORDER BY id"),
            "ROWS [1;2;3]",
            "{label}"
        );
    }
}

// tracked: #3691
#[test]
fn trigger_bodies_cannot_write_through_a_view_after_ddl() {
    let w = built(
        "r3974-body",
        &[
            "CREATE SCHEMA s",
            "CREATE TABLE s.t (id BIGINT PRIMARY KEY, body TEXT)",
            "CREATE FUNCTION fb() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO vw (id, body) VALUES (40, 'tb'); RETURN NEW; END $$",
            "CREATE TRIGGER a_ins AFTER INSERT ON s.t FOR EACH ROW EXECUTE FUNCTION fb()",
        ],
    );
    let plain = script(
        &w,
        "alice",
        &mut operator("alice"),
        &["INSERT INTO s.t (id, body) VALUES (1, 'x')"],
    );
    // トリガ本体のビュー書き込みは DDL の有無によらず拒否される（本体は印の無い解析で、許可リストが閉じる）。
    assert!(plain[1].starts_with("0A000"), "{plain:?}");
    let out = script(
        &w,
        "alice",
        &mut operator("alice"),
        &[ADD_COLUMN, "INSERT INTO s.t (id, body) VALUES (2, 'y')"],
    );
    assert_eq!(out[2], plain[1], "{out:?}");
    assert_eq!(
        read(&w, "alice", "SELECT id FROM u ORDER BY id"),
        "ROWS [1;2;3]"
    );
}
