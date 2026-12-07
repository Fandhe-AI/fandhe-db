//! DDL 済みの Tx の `42P01`・`42P07` の文言が、新しい SCHEMA の名前（`s.t`）で出ること（SQL-80・TABLE-27 のポインタ、
//! Issue #4037。親 #3700）。autocommit で先に SCHEMA を確定させた世界と完全一致を確かめ、内部キー（`#`）を出さない。

use crate::sql4037_common::*;

const BAD: &[&str] = &[
    "SELECT id FROM s.nosuch",
    "SELECT id FROM nosuch",
    "INSERT INTO s.nosuch (id) VALUES (1)",
    "UPDATE s.nosuch SET body = 'x'",
    "DELETE FROM s.nosuch",
    "EXPLAIN SELECT id FROM s.nosuch",
    "EXPLAIN ANALYZE INSERT INTO s.nosuch (id) VALUES (1)",
    "TRUNCATE s.nosuch",
];

/// 簡易・拡張クエリの両方で、schema_added のみ・populated の Tx の文言がオラクルと一致する。
#[test]
fn undefined_table_text_matches_the_autocommit_world() {
    for ddls in [&[][..], DDL_TABLE] {
        for entry in [Entry::Simple, Entry::Extended] {
            for pre in [&[][..], &[PATH_FIRST][..]] {
                for bad in BAD {
                    let stmts: Vec<&str> = pre.iter().copied().chain([*bad]).collect();
                    let o = run_with("s4037d", true, World::Oracle, entry, &[], ddls, &stmts, &[]);
                    let t = run_with("s4037d", true, World::Target, entry, &[], ddls, &stmts, &[]);
                    assert_eq!(o, t, "{ddls:?} {entry:?} {pre:?} {bad}");
                    let last = &t[stmts.len() - 1];
                    assert!(!last.contains('#'), "{last}");
                }
            }
        }
    }
}

/// 絶対値: 修飾名の文言は `s.nosuch`、SQLSTATE は `42P01`、Tx は `Failed`。
#[test]
fn qualified_name_is_displayed_with_its_schema() {
    for entry in [Entry::Simple, Entry::Extended] {
        let t = run_with(
            "s4037q",
            true,
            World::Target,
            entry,
            &[],
            &[],
            &["SELECT id FROM s.nosuch"],
            &[],
        );
        assert!(
            t[0].starts_with("42P01|undefined table: s.nosuch ["),
            "{entry:?}: {t:?}"
        );
    }
}

/// 二重作成の `42P07` の文言（populated の Tx）もオラクルと一致する。
#[test]
fn duplicate_table_text_matches_the_autocommit_world() {
    let stmts = ["CREATE TABLE s.t (id BIGINT PRIMARY KEY, body TEXT)"];
    let o = run_with(
        "s4037p",
        true,
        World::Oracle,
        Entry::Simple,
        &[],
        DDL_TABLE,
        &stmts,
        &[],
    );
    let t = run_with(
        "s4037p",
        true,
        World::Target,
        Entry::Simple,
        &[],
        DDL_TABLE,
        &stmts,
        &[],
    );
    assert_eq!(o, t);
    assert!(t[0].starts_with("42P07|"), "{t:?}");
    assert!(!t[0].contains('#'), "{t:?}");
}

/// SAVEPOINT 内の失敗（`FailedRecoverable`）からの文言と、`ROLLBACK TO` 後の再失敗の文言もオラクルと一致する。
#[test]
fn text_inside_a_savepoint_matches_the_autocommit_world() {
    let stmts = [
        "SAVEPOINT a",
        "SELECT id FROM s.nosuch",
        "SELECT 1",
        "ROLLBACK TO a",
        "SELECT id FROM s.nosuch2",
    ];
    for ddls in [&[][..], DDL_TABLE] {
        let o = run_with(
            "s4037s",
            true,
            World::Oracle,
            Entry::Simple,
            &[],
            ddls,
            &stmts,
            &[],
        );
        let t = run_with(
            "s4037s",
            true,
            World::Target,
            Entry::Simple,
            &[],
            ddls,
            &stmts,
            &[],
        );
        assert_eq!(o, t, "{ddls:?}");
        assert!(t.iter().all(|l| !l.contains('#')), "{t:?}");
    }
}

/// `COPY` の開始時の失敗の文言もオラクルと一致する。
#[test]
fn copy_text_matches_the_autocommit_world() {
    let run = |world: World| {
        let (core, _g) = base_world(&format!("s4037cp-{world:?}"), true);
        if world == World::Oracle {
            auto(&core, "alice", "CREATE SCHEMA s");
        }
        let mut session = session_for("alice");
        let mut txn = core.new_session_transaction();
        tx_ok(&core, &mut session, &mut txn, "BEGIN");
        if world == World::Target {
            tx_ok(&core, &mut session, &mut txn, "CREATE SCHEMA s");
        }
        let r = core
            .begin_copy_in_txn(
                &ctx("alice"),
                &session,
                &mut txn,
                "COPY s.nosuch FROM STDIN",
            )
            .map(|_| ())
            .map_err(|e| format!("{}|{e}", e.wire_code()));
        format!("{r:?} {:?}", txn.status())
    };
    let o = run(World::Oracle);
    let t = run(World::Target);
    assert_eq!(o, t);
    assert!(t.contains("s.nosuch") && !t.contains('#'), "{t}");
}
