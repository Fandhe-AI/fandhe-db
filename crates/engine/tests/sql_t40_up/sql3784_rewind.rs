//! 作り直しの後の巻き戻し・COMMIT・他セッションからの不可視（SQL-80 のポインタ、Issue #3784）。

use crate::sql3737_txn_update_delete_triggers::{auto_rows, ddl_session, tx};
use crate::sql3782_common::{step_ok, tag, Worlds};

const SETUP: &[&str] = &[
    "CREATE TABLE t (id INTEGER PRIMARY KEY, v INTEGER)",
    "INSERT INTO t (id, v) VALUES (1, 10)",
];
const DROP: &str = "DROP TABLE t";
const CREATE: &str = "CREATE TABLE t (id INTEGER PRIMARY KEY, w TEXT)";

/// 未コミットの作り直しは別セッションに見えず、ROLLBACK で旧定義が戻る。
#[test]
fn uncommitted_recreate_is_invisible_and_rollback_restores_the_old_table() {
    let w = Worlds::new("sql3784-rb", SETUP, &[]);
    let core = &w.stacked;
    let mut who = ddl_session();
    let mut t = core.new_session_transaction();
    for q in ["BEGIN", DROP, CREATE] {
        step_ok(core, &mut who, &mut t, q);
    }
    assert!(auto_rows(core, "alice", "SELECT v FROM t").contains("SignedInteger(10)"));
    step_ok(core, &mut who, &mut t, "ROLLBACK");
    assert_eq!(
        w.stacked_run(&mut who, &[], &["SELECT v FROM t"]),
        ["ok SELECT 1 [10]"]
    );
}

/// `ROLLBACK TO` の 3 位置（DROP の前・DROP と作成の間・作成の後）の定義が期待と一致し、積み直せる。
#[test]
fn rollback_to_each_position_matches_the_expected_definition() {
    let w = Worlds::new("sql3784-sp", SETUP, &[]);
    let core = &w.stacked;
    let mut who = ddl_session();
    let mut t = core.new_session_transaction();
    for q in [
        "BEGIN",
        "SAVEPOINT a",
        DROP,
        "SAVEPOINT b",
        CREATE,
        "SAVEPOINT c",
    ] {
        step_ok(core, &mut who, &mut t, q);
    }
    step_ok(core, &mut who, &mut t, "ROLLBACK TO SAVEPOINT c");
    let r = tag(&tx(core, "alice", &mut who, &mut t, "SELECT w FROM t"));
    assert_eq!(r, "ok SELECT 0 []");
    step_ok(core, &mut who, &mut t, "ROLLBACK TO SAVEPOINT b");
    let r = tag(&tx(core, "alice", &mut who, &mut t, "SELECT w FROM t"));
    assert!(r.starts_with("42P01"), "{r}");
    step_ok(core, &mut who, &mut t, "ROLLBACK TO SAVEPOINT a");
    let r = tag(&tx(core, "alice", &mut who, &mut t, "SELECT v FROM t"));
    assert_eq!(r, "ok SELECT 1 [10]");
    step_ok(core, &mut who, &mut t, DROP);
    step_ok(core, &mut who, &mut t, CREATE);
    let r = tag(&tx(core, "alice", &mut who, &mut t, "SELECT w FROM t"));
    assert_eq!(r, "ok SELECT 0 []");
    step_ok(core, &mut who, &mut t, "COMMIT");
    assert_eq!(
        w.stacked_run(&mut who, &[], &["SELECT w FROM t"]),
        ["ok SELECT 0 []"]
    );
}

/// 1 つの位置での観測。各文の簡約表示を返す。
fn observe<'a>(
    core: &'a engine::core::EngineCore,
    who: &mut engine::sql::mode::SessionState,
    t: &mut engine::sql::transaction::SessionTransaction<'a>,
    stmts: &[&str],
) -> Vec<String> {
    stmts
        .iter()
        .map(|q| tag(&tx(core, "alice", who, t, q)))
        .collect()
}

/// ビュー・SEQUENCE・消したビュー名の索引でも、`ROLLBACK TO` の 3 位置（作り直しの後・DROP と作り直しの間・
/// DROP の前）で名前の指す定義が期待どおりで、戻した後に積み直せて、COMMIT 後は基準の世界と一致する。
#[test]
fn rollback_to_each_position_for_view_sequence_and_index() {
    struct Case {
        label: &'static str,
        drop: &'static str,
        create: &'static str,
        /// 作り直しの後・DROP と作り直しの間・DROP の前の順の、観測する文と期待（先頭の文だけが失敗しうる）。
        probe: &'static [&'static str],
        created: &'static [&'static str],
        dropped_state: &'static [&'static str],
        original: &'static [&'static str],
    }
    let setup = [
        "CREATE TABLE b (id INTEGER PRIMARY KEY)",
        "INSERT INTO b (id) VALUES (7)",
        "CREATE VIEW vw AS SELECT id FROM b",
        "CREATE SEQUENCE sq START 5",
        "CREATE TABLE p (id INTEGER PRIMARY KEY, n BIGINT)",
    ];
    let cases = [
        Case {
            label: "view",
            drop: "DROP VIEW vw",
            create: "CREATE VIEW vw AS SELECT id FROM b WHERE id > 100",
            probe: &["SELECT id FROM vw"],
            created: &["ok SELECT 0 []"],
            dropped_state: &["42P01: undefined table: vw"],
            original: &["ok SELECT 1 [7]"],
        },
        Case {
            label: "index",
            drop: "DROP VIEW vw",
            create: "CREATE INDEX vw ON b (id)",
            probe: &["SELECT id FROM vw"],
            created: &["42P01: undefined table: vw"],
            dropped_state: &["42P01: undefined table: vw"],
            original: &["ok SELECT 1 [7]"],
        },
        Case {
            label: "sequence",
            drop: "DROP SEQUENCE sq",
            create: "CREATE SEQUENCE sq START 100",
            probe: &[
                "INSERT INTO p (id, n) VALUES (1, nextval('sq'))",
                "SELECT n FROM p",
            ],
            created: &["ok INSERT 1", "ok SELECT 1 [100]"],
            dropped_state: &["42P01: undefined table: sq"],
            original: &["ok INSERT 1", "ok SELECT 1 [5]"],
        },
    ];
    for c in cases {
        let w = Worlds::new(&format!("sql3784-sp-{}", c.label), &setup, &[]);
        let core = &w.stacked;
        let mut who = ddl_session();
        let mut t = core.new_session_transaction();
        for q in [
            "BEGIN",
            "SAVEPOINT a",
            c.drop,
            "SAVEPOINT b",
            c.create,
            "SAVEPOINT c",
        ] {
            step_ok(core, &mut who, &mut t, q);
        }
        let got = observe(core, &mut who, &mut t, c.probe);
        assert_eq!(got, c.created, "{} created", c.label);
        step_ok(core, &mut who, &mut t, "ROLLBACK TO SAVEPOINT b");
        let got = observe(core, &mut who, &mut t, c.probe);
        assert!(
            got[0].starts_with(&c.dropped_state[0][..5]),
            "{} dropped: {got:?}",
            c.label
        );
        step_ok(core, &mut who, &mut t, "ROLLBACK TO SAVEPOINT a");
        let got = observe(core, &mut who, &mut t, c.probe);
        assert_eq!(got, c.original, "{} original", c.label);
        // 戻した後の積み直し。
        step_ok(core, &mut who, &mut t, "ROLLBACK TO SAVEPOINT a");
        step_ok(core, &mut who, &mut t, c.drop);
        step_ok(core, &mut who, &mut t, c.create);
        let got = observe(core, &mut who, &mut t, c.probe);
        assert_eq!(got, c.created, "{} restacked", c.label);
        // 観測の書き込み（INSERT）を残さないよう、もう一度戻して積み直してから COMMIT する。
        step_ok(core, &mut who, &mut t, "ROLLBACK TO SAVEPOINT a");
        step_ok(core, &mut who, &mut t, c.drop);
        step_ok(core, &mut who, &mut t, c.create);
        step_ok(core, &mut who, &mut t, "COMMIT");
        // COMMIT の後（Tx の外）の状態が、同じ DDL を autocommit で確定させた世界と一致する。
        let oracle = Worlds::new(
            &format!("sql3784-sp-or-{}", c.label),
            &setup,
            &[c.drop, c.create],
        );
        let (mut a, mut b) = (ddl_session(), ddl_session());
        assert_eq!(
            oracle.oracle_run(&mut a, c.probe),
            w.stacked_run(&mut b, &[], c.probe),
            "{} committed",
            c.label
        );
    }
}
