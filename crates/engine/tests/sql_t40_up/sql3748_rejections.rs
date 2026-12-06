//! 空の SCHEMA を足しただけの Tx で閉じたままの形（SQL-80・TABLE-27 のポインタ、Issue #3748。親 #3700）の結合テスト。
//!
//! 開く形は `sql3748_matrix.rs` が固定する。ここでは「立っている印がすべて結線済みの文だけ通す」範囲を超えて開いて
//! いないことを、固定文言の `0A000`（名前・存在・件数を含まない）で確かめる。受け皿は、表・型以外の DDL（#3749 で `CREATE TABLE`・`CREATE TYPE` は受理）が #3699、
//! 結合 DML・データ変更 CTE・CTAS が #3700、権限系 DDL が #3713。

use crate::sql3748_common::{base_world, session_for, tx_as, tx_ok, verdict, wire_ext};

const SCHEMA_TEXT: &str = "0A000|not supported inside an explicit transaction: this statement is not supported after SCHEMA DDL inside a transaction block yet";

/// `prelude` を積んだ Tx で `stmt` を流した表示（Tx の状態つき）。`extended` なら `stmt` は拡張クエリで流す。
fn run(label: &str, prelude: &[&str], stmt: &str, extended: bool) -> String {
    let (core, _g) = base_world(label, true);
    let mut session = session_for("alice");
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut session, &mut txn, "BEGIN");
    for p in prelude {
        tx_ok(&core, &mut session, &mut txn, p);
    }
    let r = if extended {
        wire_ext(&core, "alice", &mut session, &mut txn, stmt)
    } else {
        tx_as(&core, "alice", &mut session, &mut txn, stmt)
    };
    format!("{} [{:?}]", verdict(&r), txn.status())
}

fn closed(text: &str) -> String {
    format!("{text} [Failed]")
}

/// `CREATE SCHEMA s` の後に閉じたままの形（SCHEMA 以外の DDL・権限系 DDL・結合 DML・データ変更 CTE・CTAS とその EXPLAIN）。
// tracked: #3700
#[test]
fn forms_that_are_not_enumerated_stay_closed_after_create_schema() {
    for stmt in [
        // 表・型以外の DDL（`CREATE TABLE`・`CREATE TYPE` は #3749 で受理。受け皿は #3699）
        "CREATE VIEW v AS SELECT id FROM t",
        "CREATE SEQUENCE sq",
        "CREATE INDEX ti ON t (body)",
        "ALTER TABLE t ADD COLUMN c INTEGER",
        "DROP TABLE t",
        // 権限系 DDL（受け皿は #3713）
        "CREATE ROLE rx",
        // 結合 DML・データ変更 CTE・CTAS（受け皿は #3700）
        "UPDATE t SET body = u2.body FROM s0.t u2 WHERE t.id = u2.id",
        "DELETE FROM t USING s0.t u2 WHERE t.id = u2.id",
        "MERGE INTO t USING s0.t u2 ON t.id = u2.id WHEN MATCHED THEN UPDATE SET body = u2.body",
        "CREATE TABLE q2 AS SELECT id FROM t",
        "WITH x AS (DELETE FROM t WHERE id = 1 RETURNING id) SELECT id FROM x",
        "EXPLAIN UPDATE t SET body = u2.body FROM s0.t u2 WHERE t.id = u2.id",
    ] {
        let got = run("sql3748-rej", &["CREATE SCHEMA s"], stmt, false);
        assert_eq!(got, closed(SCHEMA_TEXT), "{stmt}");
    }
}

/// 閉じた形の文言は、対象の表の有無・テナントによらず一致する（名前・存在・件数を含めない）。
// tracked: #3699
#[test]
fn the_rejection_text_does_not_depend_on_the_target() {
    for tpl in [
        "CREATE INDEX ti ON {} (body)",
        "ALTER TABLE {} ADD COLUMN c INTEGER",
        "DROP TABLE {}",
    ] {
        let present = run(
            "sql3748-txt",
            &["CREATE SCHEMA s"],
            &tpl.replace("{}", "t"),
            false,
        );
        let absent = run(
            "sql3748-txt",
            &["CREATE SCHEMA s"],
            &tpl.replace("{}", "nosuch_tbl"),
            false,
        );
        // 他テナントの SCHEMA を指す名前は、誰も持たない SCHEMA 名と同じ応答（名前の綴りだけが違う。存在のオラクルにならない）。
        let other = run(
            "sql3748-txt",
            &["CREATE SCHEMA s"],
            &tpl.replace("{}", "bobonly.t"),
            false,
        );
        let nobody = run(
            "sql3748-txt",
            &["CREATE SCHEMA s"],
            &tpl.replace("{}", "nobodyxx.t"),
            false,
        );
        assert!(other.starts_with("3F000|"), "{tpl}: {other}");
        assert_eq!(other.replace("bobonly", "nobodyxx"), nobody, "{tpl}");
        assert_eq!(present, closed(SCHEMA_TEXT), "{tpl}");
        assert_eq!(present, absent, "{tpl}");
        assert!(!present.contains("nosuch"));
    }
}

/// 閉じた形は拡張クエリでも同じ。Parse の段で拒否される形は Parse の失敗、通る形は Execute で固定文言になる。
// tracked: #3700
#[test]
fn closed_forms_stay_closed_for_the_extended_protocol() {
    for stmt in [
        "UPDATE t SET body = u2.body FROM s0.t u2 WHERE t.id = u2.id",
        "DELETE FROM t USING s0.t u2 WHERE t.id = u2.id",
        "CREATE VIEW v AS SELECT id FROM t",
        "CREATE ROLE rx",
    ] {
        let got = run("sql3748-rej-ext", &["CREATE SCHEMA s"], stmt, true);
        assert!(got.starts_with("0A000|"), "{stmt}: {got}");
        assert!(got.contains("SCHEMA DDL"), "{stmt}: {got}");
    }
}

/// SCHEMA の削除・改名・要素つき作成（`schema_reshaped`）を、`CREATE SCHEMA s` の前後どちらの順で積んでも閉じたまま。
// tracked: #3700
// intentional: docs/design/explicit-transaction.md
// 空の DROP と要素つき作成が tracked、RENAME が intentional。
#[test]
fn reshaped_in_either_order_stays_closed() {
    let cases: &[(&str, &[&str])] = &[
        ("drop-after", &["CREATE SCHEMA s", "DROP SCHEMA se"]),
        ("drop-before", &["DROP SCHEMA se", "CREATE SCHEMA s"]),
        (
            "alter-after",
            &["CREATE SCHEMA s", "ALTER SCHEMA se RENAME TO s9"],
        ),
        (
            "alter-before",
            &["ALTER SCHEMA se RENAME TO s9", "CREATE SCHEMA s"],
        ),
        (
            "elements-before",
            &[
                "CREATE SCHEMA s2 CREATE TABLE zq (k INTEGER)",
                "CREATE SCHEMA s",
            ],
        ),
    ];
    for (name, prelude) in cases {
        for stmt in [
            "SELECT id FROM t",
            "INSERT INTO t (id, body) VALUES (9, 'x')",
        ] {
            let got = run("sql3748-reshaped", prelude, stmt, false);
            assert_eq!(got, closed(SCHEMA_TEXT), "{name}: {stmt}");
        }
    }
}

/// 保護対象 DDL（`guarded`）・名前を消す DDL（`removed`）との組み合わせは閉じたまま（SCHEMA の文言）。
// tracked: #3713
#[test]
fn guarded_and_removed_combinations_stay_closed() {
    let cases: &[(&str, &[&str])] = &[
        ("guarded-before", &["CREATE ROLE rg", "CREATE SCHEMA s"]),
        (
            "removed-before",
            &[
                "CREATE TABLE u (id BIGINT PRIMARY KEY)",
                "ALTER TABLE u RENAME TO u2",
                "CREATE SCHEMA s",
            ],
        ),
    ];
    for (name, prelude) in cases {
        let got = run("sql3748-combo", prelude, "SELECT id FROM t", false);
        assert_eq!(got, closed(SCHEMA_TEXT), "{name}");
    }
    // `CREATE SCHEMA` の後に権限系 DDL は積めない（閉じている）。
    let got = run(
        "sql3748-combo2",
        &["CREATE SCHEMA s"],
        "CREATE ROLE rg",
        false,
    );
    assert_eq!(got, closed(SCHEMA_TEXT));
}

/// `current_schema()`・`current_schemas()` を内側に持つ `INSERT ... SELECT`・`EXPLAIN [ANALYZE] INSERT ... SELECT` も、
/// 確定済みカタログの古い答えを返さないよう固定文言の `0A000` で拒否する。
// tracked: #3700
#[test]
fn schema_functions_inside_insert_select_are_closed() {
    for stmt in [
        "INSERT INTO t (id, body) SELECT 9, current_schema()",
        "INSERT INTO t (id, body) SELECT 9, current_schemas(false)::text",
        "EXPLAIN INSERT INTO t (id, body) SELECT 9, current_schema()",
        "EXPLAIN ANALYZE INSERT INTO t (id, body) SELECT 9, current_schema()",
    ] {
        let got = run("sql3748-fn", &["CREATE SCHEMA s"], stmt, false);
        assert_eq!(got, closed(SCHEMA_TEXT), "{stmt}");
    }
}

/// `guarded`・`removed` と組み合わさった Tx では、新しい SCHEMA 配下の修飾名の解決に共有 write txn を使わない
/// （`42501` 等が出ない。固定文言の `0A000` か、確定済みカタログの `3F000` のどちらか）。
// tracked: #3713
#[test]
fn guarded_and_removed_do_not_expose_the_writer_to_qualified_names() {
    let cases: &[(&str, &[&str])] = &[
        ("guarded", &["CREATE ROLE rg", "CREATE SCHEMA s"]),
        (
            "removed",
            &[
                "CREATE TABLE u (id BIGINT PRIMARY KEY)",
                "ALTER TABLE u RENAME TO u2",
                "CREATE SCHEMA s",
            ],
        ),
    ];
    for (name, prelude) in cases {
        let got = run("sql3748-qual", prelude, "SELECT id FROM s.t", false);
        assert!(
            got.starts_with("0A000|") || got.starts_with("3F000|"),
            "{name}: {got}"
        );
        assert!(got.ends_with("[Failed]"), "{name}: {got}");
    }
}
