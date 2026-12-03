//! 空の SCHEMA を足しただけの Tx（`CREATE SCHEMA s` のみ）の SELECT・DML・EXPLAIN の受理（SQL-80・TABLE-27 のポインタ、
//! Issue #3748。親 #3700。設計記録: `docs/design/explicit-transaction.md` の「#3748 の実装記録」）の表駆動の結合テスト。
//!
//! 各ケースは「`CREATE SCHEMA s` を autocommit で先に確定させた世界の、DDL を積んでいない Tx」（オラクル）と「同じ Tx に
//! `CREATE SCHEMA s` を積んだ世界」で同じ文を流し、各文の結果・コマンドタグ・SQLSTATE・Tx の状態・`COMMIT` 後の表の中身が
//! 一致することを確かめる。両世界が同じ理由で失敗しても検出できるよう、絶対値（行の値・件数・SQLSTATE）も持つ。
//! 入口は簡易クエリと拡張クエリ（Parse → Describe → Bind → Execute）の両方。`search_path` は 3 形（新 SCHEMA が先頭・既定・
//! 修飾名）。新 SCHEMA 配下の名前 `s.t` は `42P01`（`3F000` にしない）。`current_schema()` は確定済みの古い答えを返さず
//! 固定文言の `0A000`。

use crate::sql3748_common::{base_world, new_core};
use crate::sql3748_common::{read, run_world, session_for, tx_as, tx_ok, verdict, Entry, World};

const AFTER: &[&str] = &[
    "SELECT id, body FROM t ORDER BY id",
    "SELECT id, body FROM s0.t ORDER BY id",
];

const PATH_FIRST: &str = "SET search_path = s, public";

/// (名前, 先に流す `SET`, 検査する文, 最後の文の表示に含まれるべき絶対値)
type Case = (
    &'static str,
    &'static [&'static str],
    &'static str,
    &'static str,
);

const CASES: &[Case] = &[
    // ---- 読み取り（path の 3 形） ----
    (
        "select-default",
        &[],
        "SELECT id, body FROM t ORDER BY id",
        "Text(\"a\")",
    ),
    (
        "select-path-first",
        &[PATH_FIRST],
        "SELECT id, body FROM t ORDER BY id",
        "Text(\"b\")",
    ),
    (
        "select-qualified-public",
        &[],
        "SELECT id, body FROM public.t ORDER BY id",
        "Text(\"a\")",
    ),
    (
        "select-qualified-existing-schema",
        &[],
        "SELECT id, body FROM s0.t ORDER BY id",
        "Text(\"z0\")",
    ),
    (
        "select-path-first-existing-schema",
        &[PATH_FIRST],
        "SELECT id, body FROM s0.t",
        "Text(\"z0\")",
    ),
    (
        "join",
        &[PATH_FIRST],
        "SELECT t.id, u.body FROM t JOIN s0.t u ON t.id = u.id",
        "Text(\"z0\")",
    ),
    ("aggregate", &[PATH_FIRST], "SELECT count(*) FROM t", "2"),
    ("const-select", &[], "SELECT 1", "1"),
    // ---- DML ----
    (
        "insert",
        &[PATH_FIRST],
        "INSERT INTO t (id, body) VALUES (3, 'c')",
        "Insert",
    ),
    (
        "insert-qualified",
        &[],
        "INSERT INTO s0.t (id, body) VALUES (2, 'z2')",
        "Insert",
    ),
    (
        "insert-select",
        &[PATH_FIRST],
        "INSERT INTO t (id, body) SELECT id + 10, body FROM s0.t",
        "Insert",
    ),
    (
        "update",
        &[PATH_FIRST],
        "UPDATE t SET body = 'u' WHERE id = 1",
        "UPDATE 1",
    ),
    (
        "update-qualified",
        &[],
        "UPDATE s0.t SET body = 'u' WHERE id = 1",
        "UPDATE 1",
    ),
    (
        "delete",
        &[PATH_FIRST],
        "DELETE FROM t WHERE id = 2",
        "DELETE 1",
    ),
    ("truncate", &[PATH_FIRST], "TRUNCATE t", "Truncate"),
    (
        "insert-duplicate-key",
        &[],
        "INSERT INTO t (id, body) VALUES (1, 'dup')",
        "23505",
    ),
    // ---- EXPLAIN ----
    (
        "explain-select",
        &[PATH_FIRST],
        "EXPLAIN SELECT id FROM t",
        "Explain",
    ),
    (
        "explain-insert",
        &[PATH_FIRST],
        "EXPLAIN INSERT INTO t (id, body) VALUES (5, 'x')",
        "Explain",
    ),
    (
        "explain-update",
        &[PATH_FIRST],
        "EXPLAIN UPDATE t SET body = 'u' WHERE id = 1",
        "Explain",
    ),
    (
        "explain-delete",
        &[PATH_FIRST],
        "EXPLAIN DELETE FROM t WHERE id = 1",
        "Explain",
    ),
    (
        "explain-analyze-select",
        &[PATH_FIRST],
        "EXPLAIN ANALYZE SELECT id FROM t",
        "Explain",
    ),
    (
        "explain-analyze-insert",
        &[PATH_FIRST],
        "EXPLAIN ANALYZE INSERT INTO t (id, body) VALUES (5, 'x')",
        "Explain",
    ),
    (
        "explain-analyze-update",
        &[PATH_FIRST],
        "EXPLAIN ANALYZE UPDATE t SET body = 'u' WHERE id = 1",
        "Explain",
    ),
    (
        "explain-analyze-delete",
        &[PATH_FIRST],
        "EXPLAIN ANALYZE DELETE FROM t WHERE id = 1",
        "Explain",
    ),
    (
        "explain-verbose",
        &[PATH_FIRST],
        "EXPLAIN (VERBOSE) SELECT id FROM t",
        "Explain",
    ),
    (
        "explain-json",
        &[PATH_FIRST],
        "EXPLAIN (FORMAT JSON) SELECT id FROM t",
        "Explain",
    ),
    // ---- 新 SCHEMA 配下の名前は 42P01（3F000 にしない） ----
    ("new-schema-select", &[], "SELECT id FROM s.t", "42P01"),
    (
        "new-schema-insert",
        &[],
        "INSERT INTO s.t (id, body) VALUES (1, 'x')",
        "42P01",
    ),
    (
        "new-schema-update",
        &[],
        "UPDATE s.t SET body = 'x' WHERE id = 1",
        "42P01",
    ),
    (
        "new-schema-delete",
        &[],
        "DELETE FROM s.t WHERE id = 1",
        "42P01",
    ),
    ("new-schema-truncate", &[], "TRUNCATE s.t", "42P01"),
    (
        "new-schema-explain",
        &[],
        "EXPLAIN SELECT id FROM s.t",
        "42P01",
    ),
    (
        "unknown-schema-select",
        &[],
        "SELECT id FROM nosuch.t",
        "3F000",
    ),
];

fn run_case(entry: Entry, (name, pre, stmt, want): &Case) {
    let mut stmts: Vec<&str> = pre.to_vec();
    stmts.push(stmt);
    let label = format!("sql3748-{name}");
    let oracle = run_world(&label, World::Oracle, entry, &stmts, AFTER);
    let target = run_world(&label, World::Target, entry, &stmts, AFTER);
    // 新 SCHEMA 配下の名前の `42P01` は SQLSTATE まで一致させる。文言は、エラー文言の表示用の逆引き（確定済みカタログの
    // SCHEMA 名）が未コミットの SCHEMA を知らないため、`s.t` が `t` と出る差がある（名前を増やさず減らす側。受け皿は #3700）。
    let code_only = |v: &[String]| -> Vec<String> {
        v.iter()
            .map(|l| match l.split_once('|') {
                Some((code, _)) if name.starts_with("new-schema-") => code.to_string(),
                _ => l.clone(),
            })
            .collect()
    };
    assert_eq!(
        code_only(&oracle),
        code_only(&target),
        "{name} {entry:?}: oracle vs target"
    );
    let last = &target[stmts.len() - 1];
    assert!(last.contains(want), "{name} {entry:?}: {last}");
    // 簡易クエリは名前解決の失敗でも Tx が `Failed`。拡張クエリは Parse の失敗では Tx を `Failed` にしない（実行の失敗だけ）。
    let failed = last.ends_with("[Failed]");
    let name_error = want.starts_with("42P01") || want.starts_with("3F000");
    assert_eq!(
        failed,
        want.starts_with("23505") || (name_error && entry == Entry::Simple),
        "{name} {entry:?}: {last}"
    );
}

#[test]
fn simple_query_matches_the_autocommit_schema_world() {
    for case in CASES {
        run_case(Entry::Simple, case);
    }
}

#[test]
fn extended_query_matches_the_autocommit_schema_world() {
    for case in CASES {
        run_case(Entry::Extended, case);
    }
}

/// 受理した DML の絶対値: COMMIT の後の表の中身（オラクルとの一致は上で見ている）。
#[test]
fn committed_dml_is_visible_after_commit_with_absolute_values() {
    let stmts = [
        PATH_FIRST,
        "INSERT INTO t (id, body) VALUES (3, 'c')",
        "UPDATE t SET body = 'u' WHERE id = 1",
        "DELETE FROM t WHERE id = 2",
    ];
    let after = &["SELECT id, body FROM t ORDER BY id"];
    let got = run_world("sql3748-abs", World::Target, Entry::Simple, &stmts, after);
    let rows = got.last().expect("after");
    assert!(
        rows.contains("Text(\"u\")")
            && rows.contains("Text(\"c\")")
            && !rows.contains("Text(\"b\")"),
        "{rows}"
    );
}

/// `current_schema()`・`current_schemas()` は確定済みの古い答えを返さず固定文言の `0A000`（Tx は `Failed`）。
/// 文言は名前・存在を含まない。
// tracked: #3700
#[test]
fn current_schema_functions_are_rejected_with_the_fixed_text() {
    for sql in [
        "SELECT current_schema()",
        "SELECT current_schemas(true)",
        "SELECT current_schemas(false)",
    ] {
        for pre in [&[][..], &[PATH_FIRST][..]] {
            let (core, _g) = base_world("sql3748-cur", true);
            let mut session = session_for("alice");
            let mut txn = core.new_session_transaction();
            tx_ok(&core, &mut session, &mut txn, "BEGIN");
            tx_ok(&core, &mut session, &mut txn, "CREATE SCHEMA s");
            for p in pre {
                tx_ok(&core, &mut session, &mut txn, p);
            }
            let v = verdict(&tx_as(&core, "alice", &mut session, &mut txn, sql));
            assert_eq!(
                v,
                "0A000|not supported inside an explicit transaction: this statement is not supported after SCHEMA DDL inside a transaction block yet",
                "{sql}"
            );
            assert_eq!(format!("{:?}", txn.status()), "Failed", "{sql}");
        }
    }
}

/// 失敗した文は Tx を `Failed` にし、部分適用を残さない。
#[test]
fn a_failed_statement_leaves_no_partial_effect() {
    let (core, _g) = new_core("sql3748-failed");
    let mut session = session_for("alice");
    for q in [
        "CREATE TABLE t (id BIGINT PRIMARY KEY, body TEXT)",
        "INSERT INTO t (id, body) VALUES (1, 'a')",
    ] {
        crate::sql3748_common::auto(&core, "alice", q);
    }
    let before = read(&core, "alice", "SELECT id FROM t");
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut session, &mut txn, "BEGIN");
    tx_ok(&core, &mut session, &mut txn, "CREATE SCHEMA s");
    let r = tx_as(
        &core,
        "alice",
        &mut session,
        &mut txn,
        "INSERT INTO t (id, body) VALUES (2, 'b'), (1, 'dup')",
    );
    assert!(verdict(&r).starts_with("23505|"), "{}", verdict(&r));
    assert_eq!(format!("{:?}", txn.status()), "Failed");
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    assert_eq!(read(&core, "alice", "SELECT id FROM t"), before);
}
