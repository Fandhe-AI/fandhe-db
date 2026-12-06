//! 同じ Tx の `CREATE SCHEMA s` 直後の `CREATE TABLE`・`CREATE TYPE` の受理（SQL-80・TABLE-27 のポインタ、Issue #3749。親 #3700）の
//! 結合テスト。「`CREATE SCHEMA s` を autocommit で先に確定させた世界の、DDL を積んでいない Tx」（オラクル）と、
//! 作成の各文の応答・COMMIT・確定後の観測が一致することと、絶対値を固定する。

use crate::sql3748_common::{run_world, Entry, World};

const T_DEF: &str = "(id BIGINT PRIMARY KEY, body TEXT)";

struct Case {
    name: &'static str,
    /// 作成の文（Tx の中で順に流す）。
    stmts: Vec<String>,
    /// COMMIT の後の autocommit での観測。
    after: Vec<String>,
}

fn cases() -> Vec<Case> {
    let c = |name: &'static str, stmts: &[&str], after: &[&str]| Case {
        name,
        stmts: stmts.iter().map(|s| s.to_string()).collect(),
        after: after.iter().map(|s| s.to_string()).collect(),
    };
    let ct = format!("CREATE TABLE s.t {T_DEF}");
    let cq = format!("CREATE TABLE se.q {T_DEF}");
    vec![
        c(
            "qualified_table",
            &[&ct],
            &[
                "SELECT id, body FROM s.t",
                "INSERT INTO s.t (id, body) VALUES (1, 'x')",
                "SELECT id, body FROM s.t",
                "SELECT id, body FROM t ORDER BY id",
                "SELECT id, body FROM s0.t",
            ],
        ),
        c(
            "enum_and_column",
            &[
                "CREATE TYPE s.e AS ENUM ('a', 'b')",
                "CREATE TABLE s.u (id BIGINT PRIMARY KEY, k s.e)",
            ],
            &[
                "INSERT INTO s.u (id, k) VALUES (1, 'a')",
                "INSERT INTO s.u (id, k) VALUES (2, 'zzz')",
                "SELECT id, k FROM s.u",
            ],
        ),
        c(
            "foreign_key",
            &[
                &ct,
                "CREATE TABLE s.c (id BIGINT PRIMARY KEY, p BIGINT REFERENCES s.t (id))",
            ],
            &[
                "INSERT INTO s.c (id, p) VALUES (1, 9)",
                "INSERT INTO s.t (id, body) VALUES (9, 'p')",
                "INSERT INTO s.c (id, p) VALUES (1, 9)",
                "SELECT id, p FROM s.c",
            ],
        ),
        c(
            "unqualified_after_search_path_new_first",
            &[
                "SET search_path TO s, public",
                "CREATE TABLE t (id BIGINT PRIMARY KEY, extra TEXT)",
                "CREATE TYPE e AS ENUM ('x')",
            ],
            &[
                "SELECT id, extra FROM s.t",
                "SELECT id, body FROM t ORDER BY id",
                "SELECT id, body FROM s0.t",
                "CREATE TABLE s.w (id BIGINT PRIMARY KEY, k s.e)",
                "SELECT 1 FROM s.w",
            ],
        ),
        c(
            "unqualified_after_search_path_new_then_existing",
            &[
                "SET search_path TO s, s0",
                "CREATE TABLE t (id BIGINT PRIMARY KEY, extra TEXT)",
            ],
            &[
                "SELECT id, extra FROM s.t",
                "SELECT id, body FROM s0.t",
                "SELECT id, body FROM t ORDER BY id",
            ],
        ),
        c(
            "unqualified_default_search_path_goes_to_public",
            &["CREATE TABLE nn (id BIGINT PRIMARY KEY)"],
            &["SELECT id FROM nn", "SELECT id FROM s.nn"],
        ),
        c(
            "if_not_exists_on_existing_schema_then_create",
            &["CREATE SCHEMA IF NOT EXISTS se", &cq],
            &["SELECT id FROM se.q"],
        ),
    ]
}

/// 作成の各文・COMMIT・確定後の観測が、オラクルと一致する。
#[test]
fn creations_match_the_oracle_world() {
    for entry in [Entry::Simple, Entry::Extended] {
        for case in cases() {
            let mut stmts: Vec<&str> = case.stmts.iter().map(|s| s.as_str()).collect();
            // 拡張クエリは SCHEMA 配下の関係を 1 つ作った後の Execute を閉じる（#3607 の印。受け皿 #3700）。
            // 1 つ目の表・型の作成までを比べる（それ以降の拒否は `extended_execute_stays_closed_after_the_first_creation`）。
            if entry == Entry::Extended {
                if let Some(i) = stmts
                    .iter()
                    .position(|q| q.starts_with("CREATE TABLE") || q.starts_with("CREATE TYPE"))
                {
                    stmts.truncate(i + 1);
                }
            }
            let after: Vec<&str> = case.after.iter().map(|s| s.as_str()).collect();
            let label = format!("sql3749-{}", case.name);
            let oracle = run_world(&label, World::Oracle, entry, &stmts, &after);
            let target = run_world(&label, World::Target, entry, &stmts, &after);
            assert_eq!(oracle, target, "{entry:?} {}", case.name);
        }
    }
}

/// 絶対値（オラクルと同じ誤りをしていないことの固定）。
#[test]
fn creations_have_the_expected_absolute_results() {
    let run = |name: &str, stmts: &[&str], after: &[&str]| {
        run_world(
            &format!("sql3749-abs-{name}"),
            World::Target,
            Entry::Simple,
            stmts,
            after,
        )
    };
    let ct = format!("CREATE TABLE s.t {T_DEF}");
    let o = run(
        "q",
        &[&ct],
        &[
            "SELECT id, body FROM s.t",
            "INSERT INTO s.t (id, body) VALUES (1, 'x')",
            "SELECT id, body FROM s.t",
            "SELECT id, body FROM t ORDER BY id",
        ],
    );
    println!("{o:?}");
    assert!(o[0].ends_with("[InTransaction]"), "{o:?}");
    assert!(o[1].starts_with("COMMIT"), "{o:?}");
    assert_eq!(o[2], "rows []");
    assert!(o[4].contains("Text(\"x\")"), "{o:?}");
    assert!(
        o[5].contains("Text(\"a\")") && !o[5].contains("Text(\"x\")"),
        "{o:?}"
    );

    // 未修飾の作成は `search_path` 先頭の新しい SCHEMA へ作られ、`public`・既存 SCHEMA へは作られない。
    let o = run(
        "path",
        &[
            "SET search_path TO s, s0",
            "CREATE TABLE t (id BIGINT PRIMARY KEY, extra TEXT)",
        ],
        &[
            "SELECT id, extra FROM s.t",
            "SELECT id, body FROM s0.t",
            "SELECT id, body FROM t ORDER BY id",
        ],
    );
    println!("{o:?}");
    assert_eq!(o[3], "rows []", "{o:?}");
    assert!(o[4].contains("z0"), "{o:?}");
    assert!(o[5].contains("Text(\"a\")"), "{o:?}");

    // ENUM の値の検査と外部キー違反（`23503`）。
    let o = run(
        "enum",
        &[
            "CREATE TYPE s.e AS ENUM ('a', 'b')",
            "CREATE TABLE s.u (id BIGINT PRIMARY KEY, k s.e)",
        ],
        &[
            "INSERT INTO s.u (id, k) VALUES (2, 'zzz')",
            "SELECT id, k FROM s.u",
        ],
    );
    println!("{o:?}");
    assert!(
        o[3].starts_with("22P02|") || o[3].starts_with("22"),
        "{o:?}"
    );
    assert_eq!(o[4], "rows []");
    let o = run(
        "fk",
        &[
            &ct,
            "CREATE TABLE s.c (id BIGINT PRIMARY KEY, p BIGINT REFERENCES s.t (id))",
        ],
        &["INSERT INTO s.c (id, p) VALUES (1, 9)"],
    );
    println!("{o:?}");
    assert!(o[3].starts_with("23503|"), "{o:?}");
}

/// 失敗した文は Tx を `Failed` にし、COMMIT は `25P02` で、`CREATE SCHEMA` ごと巻き戻る（部分適用が残らない）。
/// オラクルの世界は `s` が確定済みで食い違うため、SQLSTATE と巻き戻りの絶対値で固定する。
// tracked: #3700
#[test]
fn a_failed_creation_fails_the_tx_and_leaves_nothing() {
    let ct = format!("CREATE TABLE s.t {T_DEF}");
    let nosuch = format!("CREATE TABLE nosuch.t {T_DEF}");
    for entry in [Entry::Simple, Entry::Extended] {
        let o = run_world(
            "sql3749-dup",
            World::Target,
            entry,
            &[&ct, &ct],
            &["SELECT id FROM s.t"],
        );
        let code = if entry == Entry::Simple {
            "42P07|"
        } else {
            "0A000|"
        };
        assert!(
            o[1].starts_with(code) && o[1].ends_with("[Failed]"),
            "{o:?}"
        );
        assert!(o[2].starts_with("COMMIT 25P02|"), "{o:?}");
        assert!(o[3].starts_with("3F000|"), "{o:?}");
        let o = run_world(
            "sql3749-nosuch",
            World::Target,
            entry,
            &[&nosuch],
            &["SELECT id FROM s.t"],
        );
        assert!(o[0].starts_with("3F000|"), "{o:?}");
        if entry == Entry::Simple {
            // 拡張クエリの Parse の失敗は Tx を `Failed` にしない（wire 層が ErrorResponse を返し、利用者が ROLLBACK する）。
            assert!(o[0].ends_with("[Failed]"), "{o:?}");
            assert!(o[1].starts_with("COMMIT 25P02|"), "{o:?}");
            assert!(o[2].starts_with("3F000|"), "{o:?}");
        }
    }
}

/// 拡張クエリは、SCHEMA 配下の関係を 1 つ作った後の Execute を固定文言の `0A000` で閉じたままにする（#3607 の印）。
// tracked: #4033
#[test]
fn extended_execute_stays_closed_after_the_first_creation() {
    let o = run_world(
        "sql3749-ext-closed",
        World::Target,
        Entry::Extended,
        &[
            "CREATE TABLE s.t (id BIGINT PRIMARY KEY, body TEXT)",
            "SELECT id FROM s.t",
            "CREATE TABLE s.u (id BIGINT PRIMARY KEY)",
        ],
        &[],
    );
    assert!(o[0].starts_with("CreateTable"), "{o:?}");
    // Describe の段で閉じるため Tx は `Failed` にならない（Parse の失敗と同じ）。
    assert!(o[1].starts_with("0A000|"), "{o:?}");
    assert!(
        o[2].starts_with("0A000|") && o[2].ends_with("[Failed]"),
        "{o:?}"
    );
}
