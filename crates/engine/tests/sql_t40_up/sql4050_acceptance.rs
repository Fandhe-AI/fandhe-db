//! autocommit と DDL を積んだ明示 Tx で、`EXPLAIN` のどの形を受理しどれを拒否するかの対比表の固定（Issue #4050。SQL-80・SQL-76・
//! SQL-79 のポインタ。設計記録: `docs/design/explicit-transaction.md` の「#4050 の実装記録」の受理範囲の表と 1 対 1）。
//!
//! 行は本体の形、列は `EXPLAIN` の書き方 6 通り。各セルを独立の世界で実測し、autocommit と DDL 済みの Tx（`ALTER TABLE t ADD COLUMN
//! extra TEXT` を積んだ Tx）の結果（`OK` か SQLSTATE）が表と一致することを確かめる。受理のセルは、同じ DDL を先に確定させた世界の
//! Tx の結果とも一致する。`guarded`・`removed`・`schema_changed` の Tx は列に入れない（`sql4050_rejections.rs` と既存のテストが担う）。

use engine::sql::mode::SessionState;

use crate::sql3743_common::{ctx, operator, run, World};
use crate::sql4048_common::{seed, DDL};

/// 列の `EXPLAIN` の書き方。
pub(crate) const PREFIXES: [&str; 6] = [
    "EXPLAIN ",
    "EXPLAIN (ANALYZE, TIMING OFF, SUMMARY OFF) ",
    "EXPLAIN (FORMAT JSON) ",
    "EXPLAIN (VERBOSE) ",
    "EXPLAIN (ANALYZE, VERBOSE) ",
    "EXPLAIN (VERBOSE, FORMAT JSON) ",
];

/// 観測する世界の位置づけ。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Mode {
    /// BEGIN なし（暗黙の単文）。
    Auto,
    /// `BEGIN` して DDL を積んだ Tx。
    DdlTx,
    /// DDL を先に確定させた世界の、DDL を積んでいない Tx。
    CommittedTx,
}

/// 受理は `OK`、拒否は SQLSTATE。1 つの世界で 1 文だけを流す。
pub(crate) fn observe(label: &str, mode: Mode, sql: &str) -> String {
    let w: World = crate::sql3743_common::world(&format!("sql4050-acc-{label}-{mode:?}"));
    seed(&w, mode == Mode::CommittedTx, false);
    let mut s: SessionState = operator("alice");
    for q in [
        "CREATE VIEW vw AS SELECT id, body FROM u",
        "CREATE MATERIALIZED VIEW mv AS SELECT id, n FROM t",
    ] {
        crate::sql3743_common::auto(&w, "alice", &mut s, q);
    }
    let code = |r: &Result<engine::sql::SqlOutcome, engine::sql::allowlist::SqlSurfaceError>| {
        crate::sql3743_common::code(r).to_string()
    };
    match mode {
        Mode::Auto => code(&w.core.execute_sql_in_session(&ctx("alice"), &mut s, sql)),
        Mode::DdlTx | Mode::CommittedTx => {
            let mut t = w.core.new_session_transaction();
            crate::sql3743_common::ok(&w.core, "alice", &mut s, &mut t, "BEGIN");
            if mode == Mode::DdlTx {
                crate::sql3743_common::ok(&w.core, "alice", &mut s, &mut t, DDL);
            }
            let r = run(&w.core, "alice", &mut s, &mut t, sql);
            let out = code(&r);
            let _ = run(&w.core, "alice", &mut s, &mut t, "ROLLBACK");
            out
        }
    }
}

/// `(形の名前, 本体の文, autocommit の 6 列, DDL 済みの Tx の 6 列)`。列は [`PREFIXES`] の並び。
/// docs の表と同じ並び・同じ名前。
type Row = (
    &'static str,
    &'static str,
    [&'static str; 6],
    [&'static str; 6],
);

pub(crate) const BODIES: &[Row] = &[
("update-from", "UPDATE t SET body = u.body FROM u WHERE t.id = u.id", ["OK", "OK", "OK", "OK", "0A000", "0A000"], ["OK", "OK", "OK", "OK", "0A000", "0A000"]),
("update-from-returning", "UPDATE t SET body = u.body FROM u WHERE t.id = u.id RETURNING t.id", ["OK", "OK", "OK", "OK", "0A000", "0A000"], ["OK", "OK", "OK", "OK", "0A000", "0A000"]),
("delete-using", "DELETE FROM t USING u WHERE t.id = u.id", ["OK", "OK", "OK", "OK", "0A000", "0A000"], ["OK", "OK", "OK", "OK", "0A000", "0A000"]),
("delete-using-returning", "DELETE FROM t USING u WHERE t.id = u.id RETURNING t.id", ["OK", "OK", "OK", "OK", "0A000", "0A000"], ["OK", "OK", "OK", "OK", "0A000", "0A000"]),
("merge-table-source", "MERGE INTO t USING u ON t.id = u.id WHEN MATCHED THEN DELETE", ["OK", "OK", "OK", "OK", "0A000", "0A000"], ["OK", "OK", "OK", "OK", "0A000", "0A000"]),
("merge-subquery-source", "MERGE INTO t USING (SELECT id, body FROM u) AS q ON t.id = q.id WHEN MATCHED THEN DELETE", ["OK", "OK", "OK", "OK", "0A000", "0A000"], ["0A000", "0A000", "0A000", "0A000", "0A000", "0A000"]),
("merge-view-target", "MERGE INTO vw USING u ON vw.id = u.id WHEN MATCHED THEN DELETE", ["OK", "OK", "OK", "OK", "0A000", "0A000"], ["0A000", "0A000", "0A000", "0A000", "0A000", "0A000"]),
("merge-view-source", "MERGE INTO t USING vw ON t.id = vw.id WHEN MATCHED THEN DELETE", ["OK", "OK", "OK", "OK", "0A000", "0A000"], ["0A000", "0A000", "0A000", "0A000", "0A000", "0A000"]),
("cte-materialized", "WITH c AS (SELECT id FROM t ORDER BY id LIMIT 2) SELECT id FROM c", ["OK", "OK", "OK", "OK", "0A000", "0A000"], ["OK", "OK", "OK", "OK", "0A000", "0A000"]),
("cte-recursive", "WITH RECURSIVE r(x) AS (SELECT id FROM t UNION ALL SELECT x + 10 FROM r WHERE x < 30) SELECT x FROM r", ["OK", "OK", "OK", "OK", "0A000", "0A000"], ["OK", "OK", "OK", "OK", "0A000", "0A000"]),
("cte-join", "WITH c AS (SELECT id FROM t) SELECT c.id, u.body FROM c JOIN u ON c.id = u.id", ["OK", "OK", "OK", "OK", "0A000", "0A000"], ["OK", "OK", "OK", "OK", "0A000", "0A000"]),
("view-select", "SELECT id FROM vw ORDER BY id", ["OK", "OK", "OK", "OK", "0A000", "0A000"], ["0A000", "0A000", "0A000", "0A000", "0A000", "0A000"]),
("matview-select", "SELECT id, n FROM mv ORDER BY id", ["42601", "42601", "42601", "42601", "42601", "42601"], ["42601", "42601", "42601", "42601", "42601", "42601"]),
("predicate-update", "UPDATE t SET n = 1 WHERE id = 1", ["OK", "OK", "OK", "OK", "0A000", "0A000"], ["OK", "OK", "OK", "OK", "0A000", "0A000"]),
("predicate-delete", "DELETE FROM t WHERE id = 1", ["OK", "OK", "OK", "OK", "0A000", "0A000"], ["OK", "OK", "OK", "OK", "0A000", "0A000"]),
("insert-select", "INSERT INTO u (id, body) SELECT id + 100, body FROM t", ["OK", "OK", "OK", "0A000", "0A000", "0A000"], ["OK", "OK", "OK", "0A000", "0A000", "0A000"]),
("select", "SELECT id, n FROM t ORDER BY id", ["OK", "OK", "OK", "OK", "0A000", "0A000"], ["OK", "OK", "OK", "OK", "0A000", "0A000"]),
];

// tracked: #3691, #3769
// intentional: docs/design/explicit-transaction.md, docs/design/explain-search-engine-exposure.md
// `(ANALYZE, VERBOSE)`・`(VERBOSE, FORMAT JSON)` の列と `INSERT ... SELECT` の VERBOSE は DDL の有無によらない拒否（#4052 の実装記録）。
#[test]
fn explain_acceptance_table_autocommit_vs_ddl_tx() {
    for (name, sql, want_auto, want_ddl) in BODIES {
        for (i, p) in PREFIXES.iter().enumerate() {
            let full = format!("{p}{sql}");
            assert_eq!(
                &observe(&format!("{name}{i}"), Mode::Auto, &full),
                want_auto[i],
                "{name} {p}: autocommit"
            );
            let got = observe(&format!("{name}{i}"), Mode::DdlTx, &full);
            assert_eq!(&got, want_ddl[i], "{name} {p}: ddl tx");
            if got == "OK" {
                assert_eq!(
                    observe(&format!("{name}{i}"), Mode::CommittedTx, &full),
                    "OK",
                    "{name} {p}: committed-DDL oracle"
                );
            }
        }
    }
}
