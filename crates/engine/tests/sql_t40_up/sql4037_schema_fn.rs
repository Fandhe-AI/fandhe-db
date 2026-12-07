//! DDL 済みの Tx の `current_schema()`・`current_schemas()` が、同じ Tx で作った SCHEMA を write txn から引いて
//! autocommit で先に確定させた世界と同じ値を返すこと（SQL-80・TABLE-27 のポインタ、Issue #4037。親 #3700）の表駆動の
//! 結合テスト。値の一致に加えて絶対値（返る SCHEMA 名・Tx の状態）を持ち、両世界が同じ理由で失敗しても検出する。

use crate::sql4037_common::*;

const PATHS: &[&[&str]] = &[
    &[],
    &[PATH_FIRST],
    &["SET search_path = public, s"],
    &["SET search_path = nosuch, s, public"],
    &["SET search_path = \"$user\", s"],
    &["SET search_path = s0, s, public"],
];

const STMTS: &[&str] = &[
    "SELECT current_schema()",
    "SELECT current_schemas(true)",
    "SELECT current_schemas(false)",
    "INSERT INTO t (id, body) SELECT 9, current_schema()",
    "INSERT INTO t (id, body) SELECT 10, current_schemas(false)::text",
    "EXPLAIN INSERT INTO t (id, body) SELECT 11, current_schema()",
    "EXPLAIN ANALYZE INSERT INTO t (id, body) SELECT 12, current_schema()",
    "MERGE INTO t USING (SELECT 1 AS id, current_schemas(true)::text AS body) x ON t.id = x.id WHEN MATCHED THEN UPDATE SET body = x.body",
];

const AFTER: &[&str] = &["SELECT id, body FROM t ORDER BY id"];

/// 空の SCHEMA・表を作った後・型を作った後の Tx（簡易クエリ）で、値・結果・COMMIT 後の表が両世界で一致する。
#[test]
fn values_match_the_autocommit_world() {
    for ddls in [&[][..], DDL_TABLE, DDL_TYPE] {
        for pre in PATHS {
            for stmt in STMTS {
                // 表を作った後の結合 DML は閉じたまま（受け皿は #3700）。
                if !ddls.is_empty() && stmt.starts_with("MERGE") {
                    continue;
                }
                let stmts: Vec<&str> = pre.iter().copied().chain([*stmt]).collect();
                let o = run_with(
                    "s4037v",
                    true,
                    World::Oracle,
                    Entry::Simple,
                    &[],
                    ddls,
                    &stmts,
                    AFTER,
                );
                let t = run_with(
                    "s4037v",
                    true,
                    World::Target,
                    Entry::Simple,
                    &[],
                    ddls,
                    &stmts,
                    AFTER,
                );
                assert_eq!(o, t, "{ddls:?} {pre:?} {stmt}");
                let last = &t[stmts.len() - 1];
                if !pre.iter().any(|p| p.contains("$user")) {
                    assert!(last.ends_with("[InTransaction]"), "{pre:?} {stmt}: {last}");
                }
                assert!(!last.contains('#'), "{last}");
            }
        }
    }
}

/// `schema_added` のみの Tx は拡張クエリでも同じ値になる（表・型を作った後の拡張クエリは #4033 の受け皿）。
#[test]
fn values_match_in_the_extended_protocol() {
    for pre in PATHS {
        for stmt in &STMTS[..3] {
            let stmts: Vec<&str> = pre.iter().copied().chain([*stmt]).collect();
            let o = run_with(
                "s4037x",
                true,
                World::Oracle,
                Entry::Simple,
                &[],
                &[],
                &stmts,
                &[],
            );
            let ext = |w| run_with("s4037x", true, w, Entry::Extended, &[], &[], &stmts, &[]);
            let _ = o;
            assert_eq!(ext(World::Oracle), ext(World::Target), "{pre:?} {stmt}");
        }
    }
}

/// 絶対値: 新しい SCHEMA が先頭なら `s`、後ろなら `public`。`current_schemas(false)` は暗黙の `pg_catalog` を含まず、
/// `true` は含む。不在の名前は飛ばす。
#[test]
fn absolute_values() {
    let run = |pre: &[&str], stmt: &str| {
        let stmts: Vec<&str> = pre.iter().copied().chain([stmt]).collect();
        let t = run_with(
            "s4037a",
            true,
            World::Target,
            Entry::Simple,
            &[],
            &[],
            &stmts,
            &[],
        );
        t[stmts.len() - 1].clone()
    };
    assert_eq!(
        run(&[PATH_FIRST], "SELECT current_schema()"),
        "rows [[Text(\"s\")]] [InTransaction]"
    );
    assert_eq!(
        run(&["SET search_path = public, s"], "SELECT current_schema()"),
        "rows [[Text(\"public\")]] [InTransaction]"
    );
    let all = run(
        &["SET search_path = nosuch, s, public"],
        "SELECT current_schemas(true)",
    );
    assert!(
        all.contains("Some(\"pg_catalog\"), Some(\"s\"), Some(\"public\")"),
        "{all}"
    );
    let some = run(
        &["SET search_path = nosuch, s, public"],
        "SELECT current_schemas(false)",
    );
    assert!(
        !some.contains("pg_catalog") && !some.contains("nosuch"),
        "{some}"
    );
    assert!(some.contains("Some(\"s\"), Some(\"public\")"), "{some}");
}

/// COMMIT 後に表へ入った値は、Tx 内で見えた `search_path` 先頭の SCHEMA 名。
#[test]
fn inserted_value_survives_commit() {
    let t = run_with(
        "s4037c",
        true,
        World::Target,
        Entry::Simple,
        &[],
        &[],
        &[
            PATH_FIRST,
            "INSERT INTO t (id, body) SELECT 9, current_schema()",
        ],
        &["SELECT body FROM t WHERE id = 9"],
    );
    assert!(t[1].starts_with("Insert"), "{t:?}");
    assert_eq!(t[3], "rows [[Text(\"s\")]]", "{t:?}");
}

/// 確定済みの表のトリガ本体が `current_schema()` を評価しても、オラクルと同じ値になる（発火元の write txn から引く）。
#[test]
fn trigger_body_matches_the_autocommit_world() {
    let setup = [
        "CREATE FUNCTION trg() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN NEW.body := current_schema(); RETURN NEW; END $$",
        "CREATE TRIGGER tt BEFORE INSERT ON s0.t FOR EACH ROW EXECUTE FUNCTION trg()",
    ];
    let stmts = [PATH_FIRST, "INSERT INTO s0.t (id, body) VALUES (9, 'x')"];
    let after = ["SELECT body FROM s0.t WHERE id = 9"];
    let o = run_with(
        "s4037g",
        true,
        World::Oracle,
        Entry::Simple,
        &setup,
        &[],
        &stmts,
        &after,
    );
    let t = run_with(
        "s4037g",
        true,
        World::Target,
        Entry::Simple,
        &setup,
        &[],
        &stmts,
        &after,
    );
    assert_eq!(o, t, "{o:?} {t:?}");
    assert_eq!(
        t.last().map(String::as_str),
        Some("rows [[Text(\"s\")]]"),
        "{t:?}"
    );
}
