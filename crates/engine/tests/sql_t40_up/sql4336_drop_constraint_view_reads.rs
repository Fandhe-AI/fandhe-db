//! `DROP CONSTRAINT` を積んだ Tx のビュー読み取り（SQL-52・SQL-80 のポインタ、Issue #4336）。
//! 外した制約を前提にせず、重複行を取りこぼさない。結果はオラクル（DROP を先に確定させた世界）と一致する。

use crate::sql3737_txn_update_delete_triggers::ddl_session;
use crate::sql3782_common::Worlds;

const SETUP: &[&str] = &[
    "CREATE TABLE t (id INTEGER PRIMARY KEY, code TEXT, CONSTRAINT t_code UNIQUE (code))",
    "INSERT INTO t (id, code) VALUES (1, 'c1'), (2, 'c2')",
    "CREATE VIEW vw AS SELECT id, code FROM t",
    "CREATE MATERIALIZED VIEW mv AS SELECT id, count(*) AS c FROM t GROUP BY id",
];
const DROP: &str = "ALTER TABLE t DROP CONSTRAINT t_code";

#[test]
fn view_reads_after_drop_constraint_return_duplicates() {
    let w = Worlds::new("sql4336-dc", SETUP, &[DROP]);
    let stmts = [
        "SELECT id FROM vw WHERE code = 'c1' ORDER BY id",
        "INSERT INTO t (id, code) VALUES (3, 'c1')",
        "SELECT id FROM vw WHERE code = 'c1' ORDER BY id",
        "SELECT code, count(*) FROM vw GROUP BY code ORDER BY code",
        "SELECT id, c FROM mv ORDER BY id",
    ];
    let oracle = w.oracle_run(&mut ddl_session(), &stmts);
    let stacked = w.stacked_run(&mut ddl_session(), &[DROP], &stmts);
    assert_eq!(oracle, stacked);
    assert_eq!(stacked[2], "ok SELECT 2 [1;3]");
    for r in &stacked {
        assert!(!r.starts_with("0A000"), "{r}");
    }
}
