//! DDL の前後の `SAVEPOINT`・`ROLLBACK TO`・`RELEASE` と COMMIT 後の autocommit の組み合わせの固定（SQL-80 のポインタ、
//! Issue #3821。設計記録: `docs/design/explicit-transaction.md`「#3821 の実装記録」）。

use crate::sql3746_common::{shown, tx_as};
use crate::sql3821_common::*;

const ADD_Z: &str = "ALTER TABLE t ADD COLUMN z BIGINT";
const VIEW: &str = "CREATE VIEW v (a, b) AS SELECT id, n FROM t WHERE n > 0 WITH CHECK OPTION";
const VIEW_DUP: &str = "CREATE VIEW v (a, a) AS SELECT id, n FROM t WHERE n > 0 WITH CHECK OPTION";
const VIEW_Y: &str = "CREATE VIEW v (a, b) AS SELECT id, y FROM t WHERE y > 0 WITH CHECK OPTION";

/// 手順（`BEGIN` の後・`COMMIT` の前）、期待する確定後の状態。
struct Scenario {
    name: &'static str,
    steps: &'static [&'static str],
    /// `CREATE VIEW` の文の失敗（手順の添字・SQLSTATE）。
    fail: Option<(usize, &'static str)>,
    view: bool,
    z: bool,
}

const SCENARIOS: &[Scenario] = &[
    Scenario {
        name: "rollback to before ddl drops ddl and view",
        steps: &["SAVEPOINT a", ADD_Z, VIEW, "ROLLBACK TO a"],
        fail: None,
        view: false,
        z: false,
    },
    Scenario {
        name: "rollback to after ddl keeps ddl only",
        steps: &[ADD_Z, "SAVEPOINT a", VIEW, "ROLLBACK TO a"],
        fail: None,
        view: false,
        z: true,
    },
    Scenario {
        name: "failed create view then rollback to and restack",
        steps: &[ADD_Z, "SAVEPOINT a", VIEW_DUP, "ROLLBACK TO a", VIEW],
        fail: Some((2, "42701")),
        view: true,
        z: true,
    },
    Scenario {
        name: "release keeps the definition",
        steps: &[ADD_Z, "SAVEPOINT a", VIEW, "RELEASE a"],
        fail: None,
        view: true,
        z: true,
    },
    Scenario {
        name: "precheck sees the write txn after rollback to",
        steps: &[
            ADD_Z,
            "SAVEPOINT a",
            "ALTER TABLE t ADD COLUMN y BIGINT",
            "ROLLBACK TO a",
            VIEW_Y,
        ],
        fail: Some((4, "42703")),
        view: false,
        z: false,
    },
];

/// 手順ごとの結果の列と、確定後の autocommit の断面。`CREATE VIEW` だけを入口 `entry` で流す。
fn run(s: &Scenario, entry: Entry, label: &str) -> (Vec<String>, Vec<String>) {
    let (core, _g) = world(label, false);
    let (mut session, mut txn) = begin_alice(&core);
    let mut steps = Vec::new();
    for sql in s.steps {
        let r = if sql.starts_with("CREATE VIEW") {
            run_stmt(&core, &mut session, &mut txn, entry, sql, None)
        } else {
            tx_as(&core, "alice", &mut session, &mut txn, sql)
        };
        steps.push(shown_tx(&r, &txn));
        if txn.status() == engine::sql::transaction::TransactionStatus::Failed
            && !sql.starts_with("CREATE VIEW")
        {
            break;
        }
    }
    steps.push(shown(&tx_as(
        &core,
        "alice",
        &mut session,
        &mut txn,
        "COMMIT",
    )));
    let probes = [
        "SELECT a, b FROM v ORDER BY a",
        "SELECT z FROM t",
        "INSERT INTO v (a, b) VALUES (9, -1)",
        "UPDATE v SET b = -1 WHERE a = 1",
        "CREATE VIEW v AS SELECT id FROM t",
    ]
    .iter()
    .map(|q| {
        let r = auto_as(&core, "alice", q);
        match &r {
            Ok(engine::sql::SqlOutcome::Query(q)) => {
                format!("rows[{}]", crate::sql3737_common::rows_text(q))
            }
            _ => shown(&r),
        }
    })
    .collect();
    (steps, probes)
}

fn probe_prefix(p: &str) -> &str {
    p.split(':').next().unwrap_or("")
}

#[test]
fn savepoint_combinations_leave_the_expected_state() {
    for s in SCENARIOS {
        let mut finals = Vec::new();
        for entry in [Entry::Simple, Entry::Ext] {
            let (steps, probes) = run(s, entry, "sql3821-r");
            if let Some((i, code)) = s.fail {
                assert!(
                    steps[i].starts_with(&format!("{code}: ")),
                    "{} {entry:?}: {}",
                    s.name,
                    steps[i]
                );
            } else {
                assert!(
                    steps.iter().all(|r| !r.contains(": ")),
                    "{} {entry:?}: {steps:?}",
                    s.name
                );
            }
            // 失敗が手順の最後に残る（そのまま COMMIT した）ときは何も確定しない。
            let committed = steps.last().map(String::as_str) == Some("ok");
            assert_eq!(
                committed,
                s.fail.is_none_or(|(i, _)| i != s.steps.len() - 1),
                "{}: {steps:?}",
                s.name
            );
            if committed {
                assert_eq!(
                    probe_prefix(&probes[0]) != "42P01",
                    s.view,
                    "{} {entry:?}: {probes:?}",
                    s.name
                );
                assert_eq!(
                    probe_prefix(&probes[1]) != "42703",
                    s.z,
                    "{} {entry:?}: {probes:?}",
                    s.name
                );
                if s.view {
                    assert_eq!(probe_prefix(&probes[2]), "44000", "{}", s.name);
                    assert_eq!(probe_prefix(&probes[3]), "44000", "{}", s.name);
                    assert_eq!(probe_prefix(&probes[4]), "42P07", "{}", s.name);
                }
            } else {
                assert_eq!(probe_prefix(&probes[0]), "42P01", "{}: {probes:?}", s.name);
                assert_eq!(probe_prefix(&probes[1]), "42703", "{}: {probes:?}", s.name);
            }
            finals.push(probes);
        }
        assert_eq!(finals[0], finals[1], "{}: simple vs extended", s.name);
    }
}
