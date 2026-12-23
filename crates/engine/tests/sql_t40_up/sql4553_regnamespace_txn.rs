//! 明示 Tx の中の SCHEMA の DDL の後の `regnamespace`（Issue #4553）。名前と OID はその Tx の状態で解決し、
//! 照合できない形は既存の文ゲートの固定文言の `0A000` にする（古い名前を返さない）。
//! 入口は簡易クエリ・拡張クエリ（DDL の後に Parse）・拡張クエリ（DDL の前に Parse）。

use std::sync::Arc;

use engine::core::EngineCore;
use engine::sql::mode::SessionState;
use engine::sql::transaction::SessionTransaction;

use crate::sql3748_common::{base_world, ctx, read, session_for, tx_as, tx_ok, verdict, wire_ext};
use crate::sql4038_reshaped::{Entry, ENTRIES, SCHEMA_TEXT};

/// `ddl` を積んだ Tx で `sql` を流した表示。`ExtBefore` は DDL の前に Parse する。
fn observe<'a>(
    core: &'a EngineCore,
    s: &mut SessionState,
    t: &mut SessionTransaction<'a>,
    ddl: &[&str],
    sql: &str,
    entry: Entry,
) -> String {
    tx_ok(core, s, t, "BEGIN");
    let before = (entry == Entry::ExtBefore).then(|| {
        Arc::new(
            core.parse_sql_prepared_with_declared_in_txn(s, t, sql, &[])
                .unwrap_or_else(|e| panic!("parse {sql}: {e:?}")),
        )
    });
    for d in ddl {
        tx_ok(core, s, t, d);
    }
    let r = match (entry, before) {
        (Entry::Simple, _) => tx_as(core, "alice", s, t, sql),
        (Entry::ExtAfter, _) => wire_ext(core, "alice", s, t, sql),
        (Entry::ExtBefore, Some(prepared)) => {
            core.refresh_prepared_in_txn(s, t, &prepared).and_then(|p| {
                let parsed = core.bind_refreshed_in_txn(s, t, &p, &[])?;
                core.execute_prepared_in_txn(&ctx("alice"), s, t, &p, &parsed)
            })
        }
        (Entry::ExtBefore, None) => panic!("not parsed before the DDL: {sql}"),
    };
    verdict(&r)
}

/// autocommit で確定している `se` の OID。
fn se_oid(core: &EngineCore) -> String {
    let got = read(core, "alice", "SELECT 'se'::regnamespace::oid");
    let oid: String = got.chars().filter(char::is_ascii_digit).collect();
    assert!(!oid.is_empty(), "{got}");
    oid
}

/// 各入口で `ddl` の後の `sql` の表示を確かめる。`{oid}` は `se` の OID に置き換える。
fn check(label: &str, ddl: &[&str], cases: &[(&str, &str)]) {
    for entry in ENTRIES {
        let (core, _g) = base_world(&format!("{label}-{entry:?}"), true);
        let oid = se_oid(&core);
        for (sql, want) in cases {
            let sql = sql.replace("{oid}", &oid);
            let want = want.replace("{oid}", &oid);
            let mut s = session_for("alice");
            let mut t = core.new_session_transaction();
            let got = observe(&core, &mut s, &mut t, ddl, &sql, entry);
            // `text: ` は払い出し順で値が変わる OID を除いた部分一致。他は応答の完全一致。
            if want.starts_with("text: ") {
                assert!(got.contains(&want), "{entry:?} {ddl:?} {sql}: {got}");
            } else {
                assert_eq!(got, want, "{entry:?} {ddl:?} {sql}");
            }
        }
    }
}

const NAME_SE: &str = "text: \"se\"";
const OID_TEXT_SE: &str = "rows [[Text(\"se\")]]";
const OID_TEXT_NUMBER: &str = "rows [[Text(\"{oid}\")]]";

#[test]
fn created_schema_resolves_from_the_transaction() {
    check(
        "ns-txn-create",
        &["CREATE SCHEMA fresh"],
        &[
            ("SELECT 'fresh'::regnamespace", "text: \"fresh\""),
            ("SELECT 'se'::regnamespace", NAME_SE),
            ("SELECT {oid}::regnamespace::text", OID_TEXT_SE),
            (
                "SELECT 'bobonly'::regnamespace",
                "3F000|schema does not exist: bobonly",
            ),
        ],
    );
}

#[test]
fn dropped_empty_schema_is_absent_in_the_transaction() {
    check(
        "ns-txn-drop",
        &["DROP SCHEMA se"],
        &[
            (
                "SELECT 'se'::regnamespace",
                "3F000|schema does not exist: se",
            ),
            ("SELECT {oid}::regnamespace::text", OID_TEXT_NUMBER),
        ],
    );
}

#[test]
fn rollback_to_savepoint_restores_the_resolution() {
    check(
        "ns-txn-rollback-create",
        &[
            "SAVEPOINT a",
            "CREATE SCHEMA fresh",
            "ROLLBACK TO SAVEPOINT a",
        ],
        &[
            (
                "SELECT 'fresh'::regnamespace",
                "3F000|schema does not exist: fresh",
            ),
            ("SELECT 'se'::regnamespace", NAME_SE),
        ],
    );
    // 巻き戻した改名は、元の名前で解決し新しい名前は残らない。
    check(
        "ns-txn-rollback-rename",
        &[
            "SAVEPOINT a",
            "ALTER SCHEMA se RENAME TO s9",
            "ROLLBACK TO SAVEPOINT a",
        ],
        &[
            ("SELECT 'se'::regnamespace", NAME_SE),
            ("SELECT {oid}::regnamespace::text", OID_TEXT_SE),
            (
                "SELECT 's9'::regnamespace",
                "3F000|schema does not exist: s9",
            ),
        ],
    );
}

// intentional: docs/design/explicit-transaction.md
#[test]
fn reshaping_schema_ddl_closes_later_statements_without_stale_names() {
    let shapes: [(&str, &[&str]); 4] = [
        ("rename", &["ALTER SCHEMA se RENAME TO s9"]),
        ("cascade", &["DROP SCHEMA s0 CASCADE"]),
        (
            "elements",
            &["CREATE SCHEMA fresh CREATE TABLE q (id BIGINT PRIMARY KEY)"],
        ),
        ("recreate", &["DROP SCHEMA se", "CREATE SCHEMA se"]),
    ];
    for (label, ddl) in shapes {
        check(
            &format!("ns-txn-{label}"),
            ddl,
            &[
                ("SELECT 'se'::regnamespace", SCHEMA_TEXT),
                ("SELECT 's9'::regnamespace", SCHEMA_TEXT),
                ("SELECT {oid}::regnamespace::text", SCHEMA_TEXT),
            ],
        );
    }
}

#[test]
fn rollback_to_savepoint_reopens_the_reshaping_shapes() {
    let shapes: [(&str, &[&str]); 3] = [
        ("cascade", &["DROP SCHEMA s0 CASCADE"]),
        (
            "elements",
            &["CREATE SCHEMA fresh CREATE TABLE q (id BIGINT PRIMARY KEY)"],
        ),
        ("recreate", &["DROP SCHEMA se", "CREATE SCHEMA se"]),
    ];
    for (label, ddl) in shapes {
        let mut steps = vec!["SAVEPOINT a"];
        steps.extend_from_slice(ddl);
        steps.push("ROLLBACK TO SAVEPOINT a");
        check(
            &format!("ns-txn-undo-{label}"),
            &steps,
            &[
                ("SELECT 'se'::regnamespace", NAME_SE),
                ("SELECT {oid}::regnamespace::text", OID_TEXT_SE),
                (
                    "SELECT 'fresh'::regnamespace",
                    "3F000|schema does not exist: fresh",
                ),
            ],
        );
    }
}

/// 改名は COMMIT の後に新しい名前で出て、ROLLBACK の後は元の名前へ戻る。未 commit の SCHEMA は他の
/// セッションに見えない。
#[test]
fn rename_is_visible_after_commit_and_undone_by_rollback() {
    let (core, _g) = base_world("ns-txn-end", true);
    let oid = se_oid(&core);
    let by_oid = format!("SELECT {oid}::regnamespace::text");
    for (end, name, gone) in [("ROLLBACK", "se", "s9"), ("COMMIT", "s9", "se")] {
        let mut s = session_for("alice");
        let mut t = core.new_session_transaction();
        for q in ["BEGIN", "ALTER SCHEMA se RENAME TO s9", end] {
            tx_ok(&core, &mut s, &mut t, q);
        }
        assert!(read(&core, "alice", &by_oid).contains(&format!("Text(\"{name}\")")));
        let old = read(&core, "alice", &format!("SELECT '{gone}'::regnamespace"));
        assert!(old.starts_with("3F000"), "{end}: {old}");
    }
    let mut s = session_for("alice");
    let mut t = core.new_session_transaction();
    for q in ["BEGIN", "CREATE SCHEMA pending"] {
        tx_ok(&core, &mut s, &mut t, q);
    }
    let other = read(&core, "alice", "SELECT 'pending'::regnamespace");
    assert!(other.starts_with("3F000"), "{other}");
    tx_ok(&core, &mut s, &mut t, "ROLLBACK");
}
