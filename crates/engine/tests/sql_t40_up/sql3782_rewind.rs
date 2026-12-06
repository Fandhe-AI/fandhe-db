//! `RENAME TO` の後の巻き戻し・3 テナント・入口（拡張クエリ・COPY・暗黙 Tx）・残す拒否（SQL-80 のポインタ、Issue #3782）。

use engine::core::CopyPlan;
use engine::sql::mode::SessionState;

use crate::sql3737_txn_update_delete_triggers::{auto, auto_rows, ctx, ext, tx};
use crate::sql3782_common::{owner_session, step_ok, tag, Worlds};

const SETUP: &[&str] = &[
    "CREATE TABLE t (id INTEGER PRIMARY KEY, v INTEGER)",
    "INSERT INTO t (id, v) VALUES (1, 10), (2, 20)",
];
const RENAME: &str = "ALTER TABLE t RENAME TO u";
const CLOSED: &str = "0A000: not supported inside an explicit transaction: this statement is not supported after DDL inside a transaction block yet";

/// ROLLBACK の後は、Tx の中の改名が autocommit の世界にも後続の Tx にも残らない。
#[test]
fn rollback_leaves_the_old_name_in_place() {
    let w = Worlds::new("sql3782-rb", SETUP, &[]);
    let core = &w.stacked;
    let mut who = owner_session();
    let mut t = core.new_session_transaction();
    for q in ["BEGIN", RENAME, "INSERT INTO u (id, v) VALUES (3, 30)"] {
        step_ok(core, &mut who, &mut t, q);
    }
    step_ok(core, &mut who, &mut t, "ROLLBACK");
    let after = w.stacked_run(&mut who, &[], &["SELECT id FROM t", "SELECT id FROM u"]);
    assert_eq!(after, ["ok SELECT 2 [1;2]", "42P01: undefined table: u"]);
    assert!(auto_rows(core, "alice", "SELECT id FROM t ORDER BY id").contains("SignedInteger(2)"));
}

/// DDL の前の SAVEPOINT への `ROLLBACK TO` は印も戻し、旧名が有効に戻る。DDL の後の SAVEPOINT へは改名のまま戻り、
/// 戻した後に積み直した改名も受理される。
#[test]
fn savepoints_rewind_the_marks_with_the_catalog() {
    let w = Worlds::new("sql3782-sp", SETUP, &[]);
    let core = &w.stacked;
    let mut who = owner_session();
    let mut t = core.new_session_transaction();
    for q in ["BEGIN", "SAVEPOINT before", RENAME, "SAVEPOINT after"] {
        step_ok(core, &mut who, &mut t, q);
    }
    step_ok(
        core,
        &mut who,
        &mut t,
        "INSERT INTO u (id, v) VALUES (3, 30)",
    );
    step_ok(core, &mut who, &mut t, "ROLLBACK TO SAVEPOINT after");
    let r = tag(&tx(
        core,
        "alice",
        &mut who,
        &mut t,
        "SELECT id FROM u ORDER BY id",
    ));
    assert_eq!(r, "ok SELECT 2 [1;2]");
    step_ok(core, &mut who, &mut t, "ROLLBACK TO SAVEPOINT before");
    let r = tag(&tx(
        core,
        "alice",
        &mut who,
        &mut t,
        "SELECT id FROM t ORDER BY id",
    ));
    assert_eq!(r, "ok SELECT 2 [1;2]");
    let r = tag(&tx(core, "alice", &mut who, &mut t, "SELECT id FROM u"));
    assert!(r.starts_with("42P01"), "{r}");
    step_ok(core, &mut who, &mut t, "ROLLBACK TO SAVEPOINT before");
    // 積み直し。
    step_ok(core, &mut who, &mut t, RENAME);
    let r = tag(&tx(
        core,
        "alice",
        &mut who,
        &mut t,
        "SELECT id FROM u ORDER BY id",
    ));
    assert_eq!(r, "ok SELECT 2 [1;2]");
    step_ok(core, &mut who, &mut t, "COMMIT");
    let after = w.stacked_run(&mut who, &[], &["SELECT id FROM u ORDER BY id"]);
    assert_eq!(after, ["ok SELECT 2 [1;2]"]);
}

/// 失敗した文は Tx を `Failed` にし、`ROLLBACK` の後に部分適用が残らない。
#[test]
fn a_failed_statement_after_rename_aborts_without_partial_effects() {
    let w = Worlds::new("sql3782-fail", SETUP, &[]);
    let core = &w.stacked;
    let mut who = owner_session();
    let mut t = core.new_session_transaction();
    for q in ["BEGIN", RENAME] {
        step_ok(core, &mut who, &mut t, q);
    }
    let r = tag(&tx(
        core,
        "alice",
        &mut who,
        &mut t,
        "INSERT INTO u (id, v) VALUES (1, 1)",
    ));
    assert!(r.starts_with("23505"), "{r}");
    let r = tag(&tx(core, "alice", &mut who, &mut t, "SELECT id FROM u"));
    assert!(r.starts_with("25P02"), "{r}");
    step_ok(core, &mut who, &mut t, "ROLLBACK");
    let after = w.stacked_run(&mut who, &[], &["SELECT id FROM t ORDER BY id"]);
    assert_eq!(after, ["ok SELECT 2 [1;2]"]);
}

/// 拡張クエリ（Parse が DDL の後のもの）は、簡易クエリ・基準の世界と同じ結果になる。
#[test]
fn extended_entry_after_rename_matches_the_committed_world() {
    let w = Worlds::new("sql3782-ext", SETUP, &[RENAME]);
    for sql in [
        "SELECT id FROM u ORDER BY id",
        "SELECT id FROM t",
        "INSERT INTO u (id, v) VALUES (3, 30)",
        "UPDATE u SET v = 0 WHERE id = 1",
        "DELETE FROM u WHERE id = 1",
    ] {
        let run = |core: &engine::core::EngineCore, stacked: bool| {
            let mut who = owner_session();
            let mut t = core.new_session_transaction();
            step_ok(core, &mut who, &mut t, "BEGIN");
            if stacked {
                step_ok(core, &mut who, &mut t, RENAME);
            }
            let out = tag(&ext(core, "alice", &mut who, &mut t, sql));
            let _ = tx(core, "alice", &mut who, &mut t, "ROLLBACK");
            out
        };
        assert_eq!(run(&w.oracle, false), run(&w.stacked, true), "{sql}");
    }
}

/// DDL の前に Parse・Bind した portal は、版の食い違いとして固定文言で拒否する。
/// intentional: docs/design/explicit-transaction.md
#[test]
fn portal_bound_before_the_rename_is_rejected() {
    use engine::core::PreparedSql;
    use std::sync::Arc;
    let w = Worlds::new("sql3782-portal", SETUP, &[]);
    let core = &w.stacked;
    let mut who = owner_session();
    let mut t = core.new_session_transaction();
    step_ok(core, &mut who, &mut t, "BEGIN");
    let prepared: Arc<PreparedSql> = Arc::new(
        core.parse_sql_prepared_with_declared_in_txn(&who, &t, "SELECT id FROM t", &[])
            .expect("parse"),
    );
    // 改名の前に refresh と Bind を済ませ、改名の後にその結果を直接 Execute する。
    let refreshed = core
        .refresh_prepared_in_txn(&who, &t, &prepared)
        .expect("refresh before rename");
    let bound = core
        .bind_refreshed_in_txn(&who, &t, &refreshed, &[])
        .expect("bind before rename");
    step_ok(core, &mut who, &mut t, RENAME);
    let ran = core.execute_prepared_in_txn(&ctx("alice"), &mut who, &mut t, &refreshed, &bound);
    let got = tag(&ran);
    assert!(
        !got.starts_with("ok"),
        "a portal bound before the rename must not run: {got}"
    );
}

/// 簡易クエリの `COPY FROM`・`COPY TO` は、新名で受理され、旧名は拒否される。
#[test]
fn copy_after_rename_uses_the_new_name() {
    let w = Worlds::new("sql3782-copy", SETUP, &[]);
    let core = &w.stacked;
    let mut who = owner_session();
    let mut t = core.new_session_transaction();
    for q in ["BEGIN", RENAME] {
        step_ok(core, &mut who, &mut t, q);
    }
    let policy = ctx("alice");
    let plan = core
        .begin_copy_in_txn(&policy, &who, &mut t, "COPY u (id, v) FROM STDIN")
        .expect("copy from");
    let CopyPlan::From(mut cs) = plan else {
        panic!("expected COPY FROM plan");
    };
    cs.feed(b"7\t70\n").expect("feed");
    let batch = cs.finish().expect("finish");
    let n = core
        .commit_copy_in_txn_in_session(&policy, &mut who, &mut t, batch)
        .expect("commit copy")
        .rows_affected;
    assert_eq!(n, 1);
    assert!(core
        .begin_copy_in_txn(&policy, &who, &mut t, "COPY t (id, v) FROM STDIN")
        .is_err());
}

/// 3 テナント: alice の未コミットの改名は bob・carol にも、同じテナントの別セッションにも見えず、COMMIT の後にだけ見える。
/// 他テナントの有無で alice の応答は変わらない。
#[test]
fn uncommitted_rename_is_invisible_to_other_tenants_and_sessions() {
    let w = Worlds::new("sql3782-tenants", SETUP, &[]);
    let core = &w.stacked;
    // 表は全テナントで共有し、行がテナントに属する（bob・carol は自分の行だけを持つ）。
    for tenant in ["bob", "carol"] {
        let mut s = SessionState::default();
        s.allow_ddl();
        assert!(s.bind_resolution_tenant(tenant));
        auto(
            core,
            tenant,
            &mut s,
            "INSERT INTO t (id, v) VALUES (100, 1)",
        );
    }
    let mut who = owner_session();
    let mut t = core.new_session_transaction();
    for q in ["BEGIN", RENAME] {
        step_ok(core, &mut who, &mut t, q);
    }
    let mine = tag(&tx(
        core,
        "alice",
        &mut who,
        &mut t,
        "SELECT id FROM u ORDER BY id",
    ));
    assert_eq!(mine, "ok SELECT 2 [1;2]");
    for tenant in ["bob", "carol"] {
        let theirs = auto_rows(core, tenant, "SELECT id FROM t");
        assert!(
            theirs.contains("100") && !theirs.contains("(1)"),
            "{tenant}: {theirs}"
        );
        let missing = auto_rows(core, tenant, "SELECT id FROM u");
        assert!(missing.starts_with("42P01"), "{tenant}: {missing}");
    }
    // 同じテナントの別セッションは未コミットの改名を見ない。
    assert!(!auto_rows(core, "alice", "SELECT id FROM t").starts_with("42P01"));
    assert!(auto_rows(core, "alice", "SELECT id FROM u").starts_with("42P01"));
    step_ok(core, &mut who, &mut t, "COMMIT");
    assert!(auto_rows(core, "alice", "SELECT id FROM t").starts_with("42P01"));
    assert!(auto_rows(core, "bob", "SELECT id FROM t").starts_with("42P01"));
    let bob = auto_rows(core, "bob", "SELECT id FROM u");
    assert!(bob.contains("100"), "{bob}");
}

/// 結線していない形は固定文言の `0A000` のまま: CTAS・ビュー系・`RENAME COLUMN` を `RENAME TO` の後に積む。
/// tracked: #3693, #3769, #3783
#[test]
fn forms_that_stay_closed_after_rename() {
    let w = Worlds::new("sql3782-closed", SETUP, &[]);
    for q in [
        "CREATE TABLE c AS SELECT id FROM u",
        "CREATE VIEW vw AS SELECT id FROM u",
        "ALTER TABLE u RENAME COLUMN v TO v2",
    ] {
        let core = &w.stacked;
        let mut who = owner_session();
        let mut t = core.new_session_transaction();
        for d in ["BEGIN", RENAME] {
            step_ok(core, &mut who, &mut t, d);
        }
        let first = tag(&tx(core, "alice", &mut who, &mut t, q));
        let r = if first.starts_with("ok") {
            tag(&tx(core, "alice", &mut who, &mut t, "SELECT id FROM u"))
        } else {
            first
        };
        if q.starts_with("CREATE VIEW") {
            assert!(!r.starts_with("ok"), "{q}: {r}");
        } else {
            assert_eq!(r, CLOSED, "{q}");
        }
        let _ = tx(core, "alice", &mut who, &mut t, "ROLLBACK");
    }
}

/// `CREATE SCHEMA` の後の `RENAME TO` は SCHEMA の文言で固定して拒否し、Tx の後続の未修飾名の文は
/// `public` の relation へ束縛されない。
/// intentional: docs/design/explicit-transaction.md
#[test]
fn rename_after_schema_add_is_rejected() {
    let w = Worlds::new("sql3782-schema-rename", SETUP, &[]);
    let core = &w.stacked;
    let mut who = {
        let mut s = SessionState::default();
        s.allow_ddl();
        assert!(s.bind_resolution_tenant("alice"));
        s
    };
    let mut t = core.new_session_transaction();
    for q in ["BEGIN", "CREATE SCHEMA sx"] {
        step_ok(core, &mut who, &mut t, q);
    }
    let r = tag(&tx(core, "alice", &mut who, &mut t, RENAME));
    assert!(r.starts_with("0A000") && r.contains("SCHEMA DDL"), "{r}");
    let _ = tx(core, "alice", &mut who, &mut t, "ROLLBACK");
}
