//! 空の SCHEMA を足しただけの Tx（`CREATE SCHEMA s` のみ）の結合 DML（`UPDATE ... FROM`・`DELETE ... USING`・`MERGE`）と
//! その EXPLAIN の受理（SQL-80・TABLE-27 のポインタ、Issue #4035。親 #3700。設計記録: `docs/design/explicit-transaction.md`）。
//!
//! 受理する形は、`CREATE SCHEMA s` を autocommit で先に確定させた世界（オラクル）と同じ Tx に積んだ世界で、各文の結果・
//! コマンドタグ・SQLSTATE・Tx の状態・COMMIT 後の表の中身が一致することを、絶対値つきで確かめる。閉じたままの形
//! （`schema_reshaped`・populated・データ変更 CTE）は固定文言の `0A000`。

use engine::core::EngineCore;

use crate::sql3748_common::{
    auto, base_world, read, session_for, tx_as, tx_ok, verdict, wire_ext, Entry, World,
};
use crate::temp_db::CleanupGuard;

/// `sql3748_common::base_world` に、結合 DML の source にする公開の表 `u`（alice は 3 行、bob は同名の表と別の行）を足した世界。
fn joined_world(label: &str) -> (EngineCore, CleanupGuard) {
    let (core, g) = base_world(label, true);
    auto(
        &core,
        "alice",
        "CREATE TABLE u (id BIGINT PRIMARY KEY, body TEXT)",
    );
    auto(
        &core,
        "alice",
        "INSERT INTO u (id, body) VALUES (1, 'u1'), (2, 'u2'), (3, 'u3')",
    );
    auto(&core, "bob", "INSERT INTO u (id, body) VALUES (1, 'bobu')");
    (core, g)
}

/// 1 つの世界で `stmts` を 1 つの Tx で順に流す（各文の表示・`COMMIT` の表示・確定後の観測 `after`）。
fn run_world(
    label: &str,
    world: World,
    entry: Entry,
    stmts: &[&str],
    after: &[&str],
) -> Vec<String> {
    let (core, _g) = joined_world(&format!("{label}-{world:?}-{entry:?}"));
    if world == World::Oracle {
        auto(&core, "alice", "CREATE SCHEMA s");
    }
    let mut session = session_for("alice");
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut session, &mut txn, "BEGIN");
    if world == World::Target {
        tx_ok(&core, &mut session, &mut txn, "CREATE SCHEMA s");
    }
    let mut out = Vec::new();
    for sql in stmts {
        let r = match entry {
            Entry::Simple => tx_as(&core, "alice", &mut session, &mut txn, sql),
            Entry::Extended => wire_ext(&core, "alice", &mut session, &mut txn, sql),
        };
        out.push(format!("{} [{:?}]", verdict(&r), txn.status()));
    }
    let c = tx_as(&core, "alice", &mut session, &mut txn, "COMMIT");
    out.push(format!("COMMIT {}", verdict(&c)));
    for q in after {
        out.push(read(&core, "alice", q));
    }
    out
}

const AFTER: &[&str] = &[
    "SELECT id, body FROM t ORDER BY id",
    "SELECT id, body FROM s0.t ORDER BY id",
    "SELECT id, body FROM u ORDER BY id",
];

const PATH_FIRST: &str = "SET search_path = s, public";
const SCHEMA_TEXT: &str = "0A000|not supported inside an explicit transaction: this statement is not supported after SCHEMA DDL inside a transaction block yet";

/// (名前, 先に流す文, 検査する文, 最後の文の表示に含まれるべき絶対値)
type Case = (
    &'static str,
    &'static [&'static str],
    &'static str,
    &'static str,
);

const CASES: &[Case] = &[
    (
        "update-from",
        &[],
        "UPDATE t SET body = u.body FROM u WHERE t.id = u.id",
        "UPDATE 2",
    ),
    (
        "update-from-path-first",
        &[PATH_FIRST],
        "UPDATE t SET body = u.body FROM u WHERE t.id = u.id",
        "UPDATE 2",
    ),
    (
        "update-from-qualified-source",
        &[],
        "UPDATE t SET body = x.body FROM s0.t x WHERE t.id = x.id",
        "UPDATE 1",
    ),
    (
        "update-from-returning",
        &[],
        "UPDATE t SET body = u.body FROM u WHERE t.id = u.id RETURNING t.id, t.body",
        "u1",
    ),
    (
        "update-from-no-match",
        &[],
        "UPDATE t SET body = u.body FROM u WHERE t.id = u.id AND u.id = 99",
        "UPDATE 0",
    ),
    (
        "delete-using",
        &[],
        "DELETE FROM t USING u WHERE t.id = u.id",
        "DELETE 2",
    ),
    (
        "delete-using-path-first",
        &[PATH_FIRST],
        "DELETE FROM t USING u WHERE t.id = u.id",
        "DELETE 2",
    ),
    (
        "merge-update",
        &[],
        "MERGE INTO t USING u ON t.id = u.id WHEN MATCHED THEN UPDATE SET body = u.body",
        "",
    ),
    (
        "merge-delete",
        &[],
        "MERGE INTO t USING u ON t.id = u.id WHEN MATCHED THEN DELETE",
        "",
    ),
    (
        "merge-insert",
        &[PATH_FIRST],
        "MERGE INTO t USING u ON t.id = u.id WHEN NOT MATCHED THEN INSERT (id, body) VALUES (u.id, u.body)",
        "",
    ),
    (
        "merge-subquery-source",
        &[],
        "MERGE INTO t USING (SELECT id, body FROM u) x ON t.id = x.id WHEN MATCHED THEN UPDATE SET body = x.body",
        "",
    ),
    (
        "explain-update-from",
        &[],
        "EXPLAIN UPDATE t SET body = u.body FROM u WHERE t.id = u.id",
        "Explain",
    ),
    (
        "explain-delete-using",
        &[],
        "EXPLAIN DELETE FROM t USING u WHERE t.id = u.id",
        "Explain",
    ),
    (
        "explain-merge",
        &[],
        "EXPLAIN MERGE INTO t USING u ON t.id = u.id WHEN MATCHED THEN DELETE",
        "Explain",
    ),
    (
        "explain-analyze-update-from",
        &[],
        "EXPLAIN ANALYZE UPDATE t SET body = u.body FROM u WHERE t.id = u.id",
        "Explain",
    ),
    (
        "explain-analyze-delete-using",
        &[],
        "EXPLAIN ANALYZE DELETE FROM t USING u WHERE t.id = u.id",
        "Explain",
    ),
    (
        "explain-analyze-merge",
        &[],
        "EXPLAIN ANALYZE MERGE INTO t USING u ON t.id = u.id WHEN MATCHED THEN DELETE",
        "Explain",
    ),
    (
        "explain-verbose-update-from",
        &[],
        "EXPLAIN (VERBOSE) UPDATE t SET body = u.body FROM u WHERE t.id = u.id",
        "Explain",
    ),
    (
        "explain-json-delete-using",
        &[],
        "EXPLAIN (FORMAT JSON) DELETE FROM t USING u WHERE t.id = u.id",
        "Explain",
    ),
    // 新 SCHEMA 配下の名前は 42P01（3F000 にしない）。
    (
        "new-schema-target",
        &[],
        "UPDATE s.t SET body = u.body FROM u WHERE u.id = 1",
        "42P01",
    ),
    (
        "new-schema-source",
        &[],
        "UPDATE t SET body = x.body FROM s.t x WHERE t.id = x.id",
        "42P01",
    ),
];

fn code_only(name: &str, v: &[String]) -> Vec<String> {
    v.iter()
        .map(|l| match l.split_once('|') {
            // 未コミットの SCHEMA 名の逆引きの文言差は SQLSTATE だけ比べる。
            Some((code, _)) if name.starts_with("new-schema-") => code.to_string(),
            _ => l.clone(),
        })
        .collect()
}

fn run_case(entry: Entry, (name, pre, stmt, want): &Case) {
    let mut stmts: Vec<&str> = pre.to_vec();
    stmts.push(stmt);
    let label = format!("sql4035-{name}");
    let oracle = run_world(&label, World::Oracle, entry, &stmts, AFTER);
    let target = run_world(&label, World::Target, entry, &stmts, AFTER);
    assert_eq!(
        code_only(name, &oracle),
        code_only(name, &target),
        "{name} {entry:?}: oracle vs target"
    );
    let last = &target[stmts.len() - 1];
    assert!(last.contains(want), "{name} {entry:?}: {last}");
    // 受理した形は Tx を `Failed` にしない。名前解決の失敗は簡易クエリでだけ `Failed`。
    let failed = last.ends_with("[Failed]");
    assert_eq!(
        failed,
        *want == "42P01" && entry == Entry::Simple,
        "{name} {entry:?}: {last}"
    );
    assert!(
        *want == "42P01" || !last.contains("0A000"),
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

/// 受理した結合 DML の絶対値: COMMIT の後の表の中身。
#[test]
fn committed_joined_dml_has_the_expected_rows() {
    let stmts = [
        "UPDATE t SET body = u.body FROM u WHERE t.id = u.id",
        "DELETE FROM t USING u WHERE t.id = u.id AND u.id = 2",
    ];
    for entry in [Entry::Simple, Entry::Extended] {
        let target = run_world("sql4035-abs", World::Target, entry, &stmts, AFTER);
        assert!(target[0].starts_with("UPDATE 2"), "{target:?}");
        assert!(target[1].starts_with("DELETE 1"), "{target:?}");
        assert!(target[2].starts_with("COMMIT"), "{target:?}");
        assert_eq!(
            target[3], "rows [[SignedInteger(1), Text(\"u1\")]]",
            "{entry:?} {target:?}"
        );
        assert_eq!(
            target,
            run_world("sql4035-abs", World::Oracle, entry, &stmts, AFTER)
        );
    }
}

fn closed(text: &str) -> String {
    format!("{text} [Failed]")
}

fn run_closed(label: &str, prelude: &[&str], stmt: &str, extended: bool) -> String {
    let (core, _g) = joined_world(label);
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

const JOINED: &[&str] = &[
    "UPDATE t SET body = u.body FROM u WHERE t.id = u.id",
    "DELETE FROM t USING u WHERE t.id = u.id",
    "MERGE INTO t USING u ON t.id = u.id WHEN MATCHED THEN DELETE",
    "EXPLAIN UPDATE t SET body = u.body FROM u WHERE t.id = u.id",
    "EXPLAIN ANALYZE DELETE FROM t USING u WHERE t.id = u.id",
    "EXPLAIN (VERBOSE) MERGE INTO t USING u ON t.id = u.id WHEN MATCHED THEN DELETE",
    "EXPLAIN (FORMAT JSON) UPDATE t SET body = u.body FROM u WHERE t.id = u.id",
];

/// SCHEMA の削除・改名・要素つき作成（`schema_reshaped`）を積んだ Tx は、前後どちらの順でも結合 DML を閉じたままにする。
// tracked: #3700
#[test]
fn reshaped_stays_closed_for_joined_dml() {
    let preludes: &[&[&str]] = &[
        &["CREATE SCHEMA s", "DROP SCHEMA se"],
        &["DROP SCHEMA se", "CREATE SCHEMA s"],
        &["CREATE SCHEMA s", "ALTER SCHEMA se RENAME TO s9"],
        &["CREATE SCHEMA s CREATE TABLE zq (k INTEGER)"],
    ];
    for prelude in preludes {
        for stmt in JOINED {
            let got = run_closed("sql4035-reshaped", prelude, stmt, false);
            assert_eq!(got, closed(SCHEMA_TEXT), "{prelude:?} {stmt}");
        }
    }
}

/// 追加した SCHEMA の配下へ表を作った後（populated）は、結合 DML とその EXPLAIN を簡易・拡張とも閉じたままにする。
// tracked: #3700
#[test]
fn populated_stays_closed_for_joined_dml() {
    for extended in [false, true] {
        for stmt in JOINED {
            let got = run_closed(
                "sql4035-populated",
                &["CREATE SCHEMA s", "CREATE TABLE s.x (k INTEGER)"],
                stmt,
                extended,
            );
            assert!(got.starts_with("0A000|"), "{extended} {stmt}: {got}");
            assert!(!got.contains("alice") && !got.contains("bob"), "{got}");
        }
    }
}

/// `MERGE` の部分クエリの元が `current_schema()`・`current_schemas()` を含むときも、autocommit で先に SCHEMA を
/// 確定させた世界と同じ結果で受理する（Issue #4037。簡易・拡張とも）。
#[test]
fn schema_functions_inside_merge_source_match_the_autocommit_world() {
    use crate::sql3748_common::{run_world, Entry, World};
    for entry in [Entry::Simple, Entry::Extended] {
        for stmt in [
            "MERGE INTO t USING (SELECT 1 AS id, current_schema() AS body) x ON t.id = x.id WHEN MATCHED THEN UPDATE SET body = x.body",
            "MERGE INTO t USING (SELECT 1 AS id, current_schemas(false)::text AS body) x ON t.id = x.id WHEN MATCHED THEN UPDATE SET body = x.body",
        ] {
            let stmts = ["SET search_path = s, public", stmt];
            let after = ["SELECT id, body FROM t ORDER BY id"];
            let o = run_world("sql4035-mergefn", World::Oracle, entry, &stmts, &after);
            let t = run_world("sql4035-mergefn", World::Target, entry, &stmts, &after);
            assert_eq!(o, t, "{entry:?} {stmt}");
            assert!(t[1].ends_with("[InTransaction]"), "{entry:?} {stmt}: {t:?}");
        }
    }
}

/// データ変更 CTE は閉じたまま（受け皿は #4036）。
// tracked: #4036
#[test]
fn data_modifying_cte_stays_closed() {
    let got = run_closed(
        "sql4035-cte",
        &["CREATE SCHEMA s"],
        "WITH x AS (DELETE FROM t WHERE id = 1 RETURNING id) SELECT id FROM x",
        false,
    );
    assert_eq!(got, closed(SCHEMA_TEXT));
}

/// 巻き戻し: COMMIT・ROLLBACK・DDL の前後の SAVEPOINT への `ROLLBACK TO`。
#[test]
fn rewind_leaves_the_expected_state() {
    const UPD: &str = "UPDATE t SET body = u.body FROM u WHERE t.id = u.id";
    let script = |stmts: &[&str]| -> (Vec<String>, String) {
        let (core, _g) = joined_world("sql4035-rewind");
        let mut session = session_for("alice");
        let mut txn = core.new_session_transaction();
        let mut out = Vec::new();
        for sql in stmts {
            let r = tx_as(&core, "alice", &mut session, &mut txn, sql);
            out.push(format!("{} [{:?}]", verdict(&r), txn.status()));
        }
        (
            out,
            read(&core, "alice", "SELECT id, body FROM t ORDER BY id"),
        )
    };
    let (_, rows) = script(&["BEGIN", "CREATE SCHEMA s", UPD, "COMMIT"]);
    assert!(rows.contains("u1"), "{rows}");
    let (_, rows) = script(&["BEGIN", "CREATE SCHEMA s", UPD, "ROLLBACK"]);
    assert!(rows.contains("\"a\"") && !rows.contains("u1"), "{rows}");
    // DDL の前の SAVEPOINT へ戻すと SCHEMA も更新も消える。
    let (out, rows) = script(&[
        "BEGIN",
        "SAVEPOINT sp",
        "CREATE SCHEMA s",
        UPD,
        "ROLLBACK TO sp",
        "SELECT id FROM s.t",
        "ROLLBACK",
    ]);
    assert!(out[4].contains("InTransaction"), "{out:?}");
    assert!(out[5].starts_with("3F000|"), "{out:?}");
    assert!(rows.contains("\"a\""), "{rows}");
    // DDL の後の SAVEPOINT へ戻すと更新だけが消え、SCHEMA は残る。
    let (out, rows) = script(&[
        "BEGIN",
        "CREATE SCHEMA s",
        "SAVEPOINT sp",
        UPD,
        "ROLLBACK TO sp",
        "SELECT id, body FROM t ORDER BY id",
        "COMMIT",
    ]);
    assert!(
        out[5].contains("\"a\"") && !out[5].contains("u1"),
        "{out:?}"
    );
    assert!(rows.contains("\"a\"") && !rows.contains("u1"), "{rows}");
}

/// 3 テナント: 他テナントの行・同名の表は結果・件数に現れない。
#[test]
fn other_tenants_rows_never_appear() {
    let (core, _g) = joined_world("sql4035-tenants");
    let mut session = session_for("alice");
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut session, &mut txn, "BEGIN");
    tx_ok(&core, &mut session, &mut txn, "CREATE SCHEMA s");
    let r = tx_as(
        &core,
        "alice",
        &mut session,
        &mut txn,
        "UPDATE t SET body = u.body FROM u WHERE t.id = u.id RETURNING t.id, t.body",
    );
    let v = verdict(&r);
    assert!(
        v.contains("u1") && !v.contains("bob") && !v.contains("carol"),
        "{v}"
    );
    let r = tx_as(
        &core,
        "alice",
        &mut session,
        &mut txn,
        "DELETE FROM t USING u WHERE t.id = u.id",
    );
    assert_eq!(verdict(&r), "DELETE 2");
    // bob の `s.t` は alice に解決されない。
    let r = tx_as(
        &core,
        "alice",
        &mut session,
        &mut txn,
        "DELETE FROM s.t USING u WHERE u.id = 1",
    );
    let v = verdict(&r);
    assert!(v.starts_with("42P01|") && !v.contains("bobs"), "{v}");
    let _ = tx_as(&core, "alice", &mut session, &mut txn, "ROLLBACK");
    auto(&core, "alice", "SELECT 1");
    // 他テナントの行は変わらない。
    for t in ["bob", "carol"] {
        let v = read(&core, t, "SELECT id, body FROM t ORDER BY id");
        assert!(!v.contains("u1"), "{t}: {v}");
    }
}
