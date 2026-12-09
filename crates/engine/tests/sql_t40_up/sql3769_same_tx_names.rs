//! 同じ Tx で作った・置き換えた・消したビュー・matview の名前解決と、巻き戻し・他テナント境界の結合テスト
//! （SQL-80 のポインタ、Issue #3769。設計記録: `docs/design/explicit-transaction.md` の「#3769 の実装記録」）。
//!
//! ビュー・matview の定義は write txn（と同じ内容）から読み、世代を鍵にするキャッシュには載せない。
//! ROLLBACK・`ROLLBACK TO` の後は解決されず、COMMIT の後の autocommit は同じ結果になる。

use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::mode::SessionState;
use engine::sql::transaction::SessionTransaction;
use engine::sql::SqlOutcome;

use crate::sql3743_common::{auto, ctx, ext, ok, operator, run, shown, World};
use crate::sql3769_common::{built, operator_session};

fn simple<'a>(
    w: &'a World,
    s: &mut SessionState,
    t: &mut SessionTransaction<'a>,
    sql: &str,
) -> String {
    shown(&run(&w.core, "alice", s, t, sql))
}

fn read<'a>(
    w: &'a World,
    extended: bool,
    s: &mut SessionState,
    t: &mut SessionTransaction<'a>,
    sql: &str,
) -> String {
    if extended {
        shown(&ext(&w.core, "alice", s, t, sql))
    } else {
        shown(&run(&w.core, "alice", s, t, sql))
    }
}

fn autocommit(w: &World, tenant: &str, sql: &str) -> String {
    let mut s = SessionState::default();
    let r: Result<SqlOutcome, SqlSurfaceError> =
        w.core.execute_sql_in_session(&ctx(tenant), &mut s, sql);
    shown(&r)
}

const NO_NV: &str = "42P01: undefined table: nv";

/// 同じ Tx で作ったビュー・matview を、簡易クエリ・拡張クエリの双方で読める。DROP の後は消え、ROLLBACK の後は残らない。
#[test]
fn names_created_and_dropped_in_the_same_tx_resolve_against_the_write_txn() {
    for extended_entry in [false, true] {
        let w = built(&format!("s3769-names-{extended_entry}"), &[]);
        let mut s = operator_session("alice");
        let mut t = w.core.new_session_transaction();
        ok(&w.core, "alice", &mut s, &mut t, "BEGIN");
        ok(
            &w.core,
            "alice",
            &mut s,
            &mut t,
            "CREATE MATERIALIZED VIEW nm AS SELECT id, body FROM u",
        );
        assert_eq!(
            read(
                &w,
                extended_entry,
                &mut s,
                &mut t,
                "SELECT id FROM nm ORDER BY id"
            ),
            "SELECT 3 [1;2;3]"
        );
        ok(
            &w.core,
            "alice",
            &mut s,
            &mut t,
            "CREATE VIEW nv AS SELECT id, body FROM u",
        );
        assert_eq!(
            read(
                &w,
                extended_entry,
                &mut s,
                &mut t,
                "SELECT id FROM nv ORDER BY id"
            ),
            "SELECT 3 [1;2;3]"
        );
        assert_eq!(
            read(
                &w,
                extended_entry,
                &mut s,
                &mut t,
                "INSERT INTO t (id, body) SELECT id, body FROM nv"
            ),
            "Insert(InsertOutcome { rows_affected: 3, incremental: None })"
        );
        assert_eq!(
            read(
                &w,
                extended_entry,
                &mut s,
                &mut t,
                "EXPLAIN SELECT id FROM nv"
            ),
            "EXPLAIN [scalar_plan: plain_scan;access_path: full_scan]"
        );
        ok(&w.core, "alice", &mut s, &mut t, "DROP VIEW nv");
        assert_eq!(
            read(&w, extended_entry, &mut s, &mut t, "SELECT id FROM nv"),
            NO_NV.to_string()
        );
        ok(&w.core, "alice", &mut s, &mut t, "ROLLBACK");
        // ROLLBACK の後は、作った名前は残らない。
        assert_eq!(autocommit(&w, "alice", "SELECT id FROM nv"), NO_NV);
        assert_eq!(
            autocommit(&w, "alice", "SELECT id FROM vw ORDER BY id"),
            "SELECT 3 [1;2;3]"
        );
        assert_eq!(autocommit(&w, "alice", "SELECT id FROM t"), "SELECT 0 []");
    }
}

/// DDL の前後の SAVEPOINT への `ROLLBACK TO` と、戻した後の積み直し。COMMIT の後の autocommit は同じ結果になる。
#[test]
fn rewind_around_view_ddl_and_commit() {
    let w = built("s3769-rewind", &[]);
    let mut s = operator_session("alice");
    let mut t = w.core.new_session_transaction();
    ok(&w.core, "alice", &mut s, &mut t, "BEGIN");
    ok(&w.core, "alice", &mut s, &mut t, "SAVEPOINT before");
    ok(
        &w.core,
        "alice",
        &mut s,
        &mut t,
        "CREATE VIEW nv AS SELECT id, body FROM u",
    );
    ok(&w.core, "alice", &mut s, &mut t, "SAVEPOINT after");
    assert_eq!(
        simple(&w, &mut s, &mut t, "SELECT id FROM nv ORDER BY id"),
        "SELECT 3 [1;2;3]"
    );
    // DDL の後の SAVEPOINT へ戻っても名前は解決される。
    ok(&w.core, "alice", &mut s, &mut t, "ROLLBACK TO after");
    assert_eq!(
        simple(&w, &mut s, &mut t, "SELECT id FROM nv ORDER BY id"),
        "SELECT 3 [1;2;3]"
    );
    // DDL の前へ戻すと名前は消える。
    ok(&w.core, "alice", &mut s, &mut t, "ROLLBACK TO before");
    assert_eq!(
        simple(&w, &mut s, &mut t, "SELECT id FROM nv"),
        NO_NV.to_string()
    );
    ok(&w.core, "alice", &mut s, &mut t, "ROLLBACK TO before");
    // 積み直した別の本文が読まれる（巻き戻す前の本文を引きずらない）。
    ok(
        &w.core,
        "alice",
        &mut s,
        &mut t,
        "CREATE VIEW nv AS SELECT id, body FROM u WHERE id = 3",
    );
    assert_eq!(
        simple(&w, &mut s, &mut t, "SELECT id FROM nv"),
        "SELECT 1 [3]"
    );
    ok(&w.core, "alice", &mut s, &mut t, "COMMIT");
    assert_eq!(autocommit(&w, "alice", "SELECT id FROM nv"), "SELECT 1 [3]");
}

/// 他テナントの行・matview の実体の有無で、alice の DDL 済みの Tx の応答（行・文言）が変わらない（ビューも matview の実体も
/// 読み手の文脈の行だけを返す）。alice の Tx で作ったビューは、Tx の外の別テナントからは見えない。
#[test]
fn other_tenants_rows_do_not_change_responses() {
    let probe = |others: bool| {
        let w = built(&format!("s3769-ten-{others}"), &[]);
        if others {
            for tenant in ["bob", "carol"] {
                let mut s = operator(tenant);
                for q in [
                    "INSERT INTO u (id, body) VALUES (9, 'z')",
                    "REFRESH MATERIALIZED VIEW mv",
                ] {
                    auto(&w, tenant, &mut s, q);
                }
            }
        }
        let mut out = Vec::new();
        for sql in [
            "SELECT id FROM vw ORDER BY id",
            "SELECT id FROM vv ORDER BY id",
            "SELECT id FROM mv ORDER BY id",
            "INSERT INTO t (id, body) SELECT id, body FROM mv",
            "SELECT id FROM nv",
        ] {
            let mut t = w.core.new_session_transaction();
            let mut s = operator_session("alice");
            ok(&w.core, "alice", &mut s, &mut t, "BEGIN");
            ok(
                &w.core,
                "alice",
                &mut s,
                &mut t,
                "ALTER TABLE u ADD COLUMN extra TEXT",
            );
            out.push(simple(&w, &mut s, &mut t, sql));
            let _ = run(&w.core, "alice", &mut s, &mut t, "ROLLBACK");
        }
        out
    };
    let base = probe(false);
    assert_eq!(probe(true), base);
    assert_eq!(base[0], "SELECT 3 [1;2;3]");
    assert_eq!(base[1], "SELECT 2 [1;2]");
    assert_eq!(base[2], "SELECT 3 [1;2;3]");
    assert_eq!(
        base[3],
        "Insert(InsertOutcome { rows_affected: 3, incremental: None })"
    );
    assert_eq!(base[4], NO_NV);

    let w = built("s3769-ten-vis", &[]);
    let mut s = operator_session("alice");
    let mut t = w.core.new_session_transaction();
    ok(&w.core, "alice", &mut s, &mut t, "BEGIN");
    ok(
        &w.core,
        "alice",
        &mut s,
        &mut t,
        "CREATE VIEW nv AS SELECT id, body FROM u",
    );
    assert_eq!(
        simple(&w, &mut s, &mut t, "SELECT id FROM nv ORDER BY id"),
        "SELECT 3 [1;2;3]"
    );
    assert_eq!(autocommit(&w, "bob", "SELECT id FROM nv"), NO_NV);
    ok(&w.core, "alice", &mut s, &mut t, "ROLLBACK");
}
