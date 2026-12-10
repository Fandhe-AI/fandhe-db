//! COMMIT・ROLLBACK・`ROLLBACK TO` の後の状態の固定（SQL-80 のポインタ、Issue #3826。設計記録:
//! `docs/design/explicit-transaction.md`「#3826 の実装記録」）。本文がビューを指す `CREATE [OR REPLACE] VIEW` が対象。

use engine::sql::transaction::TransactionStatus;

use crate::sql3746_common::{shown, tx_as, tx_ok};
use crate::sql3826_common::*;

const BASE1: &str = "CREATE VIEW base1 AS SELECT id, n FROM t";
const CHECKED: &str =
    "CREATE VIEW x (a, b) AS SELECT id, n FROM base1 WHERE n > 0 WITH CHECK OPTION";

fn code_of(sql: &str, core: &engine::core::EngineCore) -> String {
    shown(&auto_as(core, "alice", sql))
        .split(':')
        .next()
        .unwrap_or("")
        .to_string()
}

/// COMMIT の後は定義が効き、CHECK OPTION の違反は `44000`。
#[test]
fn commit_makes_the_definitions_effective() {
    let (core, _g) = world("sql3826-w-c", false);
    let (mut s, mut txn) = begin_alice(&core);
    tx_ok(&core, &mut s, &mut txn, BASE1);
    tx_ok(&core, &mut s, &mut txn, CHECKED);
    tx_ok(
        &core,
        &mut s,
        &mut txn,
        "CREATE OR REPLACE VIEW v AS SELECT id, n FROM base1",
    );
    tx_ok(&core, &mut s, &mut txn, "COMMIT");
    assert_eq!(
        code_of("INSERT INTO x (a, b) VALUES (9, -1)", &core),
        "44000"
    );
    assert_eq!(code_of("SELECT a, b FROM x", &core), "ok");
    assert_eq!(ids_of(&core, "alice", "t"), Ok(vec![1, 2]));
    // v は base1 を経由して読み、base1 は消せない（依存が確定している）。
    assert_ne!(code_of("DROP VIEW base1", &core), "ok");
}

/// ROLLBACK の後は何も残らず、置換は旧定義のまま。
#[test]
fn rollback_leaves_nothing() {
    let (core, _g) = world("sql3826-w-r", false);
    let before = state(&core, "alice");
    let (mut s, mut txn) = begin_alice(&core);
    tx_ok(&core, &mut s, &mut txn, BASE1);
    tx_ok(&core, &mut s, &mut txn, CHECKED);
    tx_ok(
        &core,
        &mut s,
        &mut txn,
        "CREATE OR REPLACE VIEW v AS SELECT id, n FROM base1",
    );
    tx_ok(&core, &mut s, &mut txn, "ROLLBACK");
    assert_eq!(state(&core, "alice"), before);
}

/// 失敗は印の前に返り、`ROLLBACK TO` で復帰して積み直せる。
#[test]
fn rollback_to_recovers_after_view_body_failures() {
    for (bad, code) in [
        ("CREATE OR REPLACE VIEW v AS SELECT id FROM base1", "42P16"),
        (
            "CREATE OR REPLACE VIEW base1 AS SELECT id, n FROM base1",
            "42P17",
        ),
        ("CREATE VIEW x (a, a) AS SELECT id, n FROM base1", "42701"),
    ] {
        let (core, _g) = world("sql3826-w-s", false);
        let (mut s, mut txn) = begin_alice(&core);
        tx_ok(&core, &mut s, &mut txn, "CREATE SEQUENCE zz");
        tx_ok(&core, &mut s, &mut txn, "SAVEPOINT sp");
        tx_ok(&core, &mut s, &mut txn, BASE1);
        let r = tx_as(&core, "alice", &mut s, &mut txn, bad);
        assert_eq!(r.err().map(|e| e.wire_code()), Some(code), "{bad}");
        assert_eq!(txn.status(), TransactionStatus::Failed);
        tx_ok(&core, &mut s, &mut txn, "ROLLBACK TO sp");
        assert_eq!(txn.status(), TransactionStatus::InTransaction);
        tx_ok(&core, &mut s, &mut txn, BASE1);
        tx_ok(&core, &mut s, &mut txn, CHECKED);
        tx_ok(
            &core,
            &mut s,
            &mut txn,
            "CREATE OR REPLACE VIEW v AS SELECT id, n FROM base1",
        );
        tx_ok(&core, &mut s, &mut txn, "COMMIT");
        assert_eq!(
            code_of("INSERT INTO x (a, b) VALUES (9, -1)", &core),
            "44000"
        );
        assert!(state(&core, "alice").contains("base1=cols="), "{bad}");
    }
}
