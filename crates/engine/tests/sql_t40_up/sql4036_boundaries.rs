//! `CREATE SCHEMA s` だけを積んだ Tx のデータ変更 CTE・`setval`・CTAS の境界（Issue #4036。SQL-63・SQL-52・SQL-80・
//! TABLE-27 のポインタ。親 #3700）。拡張クエリ・3 テナント・残す拒否を固定する。

use crate::sql4036_common::*;

const CTE: &str =
    "WITH x AS (INSERT INTO t (id, body) VALUES (10, 'n') RETURNING id) SELECT id FROM x";
const CTAS: &str = "CREATE TABLE dst AS SELECT id FROM t";

/// 空の SCHEMA の間は、拡張クエリのデータ変更 CTE・`setval` も簡易クエリと同じ結果になる。
#[test]
fn extended_data_modifying_cte_and_setval_match_the_oracle() {
    for path in [PATH_FIRST, PATH_LAST] {
        for stmt in [CTE, "SELECT setval('q', 42)"] {
            let o = same_as_oracle("sql4036-ext", Entry::Extended, &[], &[path, stmt], &[]);
            assert!(o[1].contains("SignedInteger"), "{path} {stmt}: {o:?}");
        }
    }
}

/// 拡張クエリの CTAS は、作成先が同じ Tx の SCHEMA になる `search_path` で `public` へ黙って作らない。#4033 で拡張クエリの
/// 解析も共有 write txn から名前を引くため、同じ DDL を autocommit で先に確定した世界（オラクル）と同じく新 SCHEMA の配下へ作る。
#[test]
fn extended_ctas_never_lands_in_public_when_the_path_points_at_the_new_schema() {
    let o = same_as_oracle(
        "sql4036-ext-ctas",
        Entry::Extended,
        &[],
        &[PATH_FIRST, CTAS],
        &[
            "SELECT id FROM s.dst ORDER BY id",
            "SELECT id FROM public.dst",
        ],
    );
    assert!(o[1].starts_with("CreateTableAs("), "{o:?}");
    assert!(o[3].contains("SignedInteger"), "{o:?}");
    assert!(o[4].starts_with("42P01"), "{o:?}");
    assert!(!o[1].contains('#'), "{o:?}");
}

/// 3 テナント: 同名の表・SEQUENCE・SCHEMA を持つ bob・carol の行・採番値・存在が alice の結果に現れず、alice の変更も届かない。
#[test]
fn other_tenants_never_show_up_and_are_never_touched() {
    for ddls in [DDL_TABLE, DDL_SERIAL_P] {
        let o = same_as_oracle(
            "sql4036-tenants",
            Entry::Simple,
            ddls,
            &[
                PATH_FIRST,
                CTE,
                CTAS,
                "SELECT id, body FROM dst ORDER BY id",
                "SELECT setval('q', 42)",
            ],
            &["SELECT id, body FROM t ORDER BY id"],
        );
        let joined = o.join("\n");
        assert!(
            !joined.contains("bob") && !joined.contains("carol"),
            "{joined}"
        );
        assert!(!joined.contains('#'), "{joined}");
    }
    let (core, _g) = base_world("sql4036-tenants-after", true);
    for p in PUBLIC_PRE {
        auto(&core, "alice", p);
    }
    let mut session = session_for("alice");
    let mut txn = core.new_session_transaction();
    for sql in [
        "BEGIN",
        "CREATE SCHEMA sx",
        "WITH x AS (INSERT INTO t (id, body) VALUES (10, 'n') RETURNING id) SELECT id FROM x",
        "CREATE TABLE dst AS SELECT id, body FROM t",
        "SELECT setval('q', 42)",
        "COMMIT",
    ] {
        tx_ok(&core, &mut session, &mut txn, sql);
    }
    // bob・carol の行は変わらず、alice の行は見えない。
    assert_eq!(
        read(&core, "bob", "SELECT id, body FROM t ORDER BY id"),
        "rows [[SignedInteger(1), Text(\"bob\")], [SignedInteger(7), Text(\"bob7\")]]"
    );
    assert_eq!(
        read(&core, "carol", "SELECT id, body FROM t ORDER BY id"),
        "rows [[SignedInteger(1), Text(\"carol\")]]"
    );
    let bob_dst = read(&core, "bob", "SELECT id, body FROM dst ORDER BY id");
    assert!(
        !bob_dst.contains("Text(\"a\")") && !bob_dst.contains("Text(\"n\")"),
        "{bob_dst}"
    );
    assert_eq!(
        read(&core, "bob", "SELECT id, body FROM s.t ORDER BY id"),
        "rows [[SignedInteger(1), Text(\"bobs\")]]"
    );
    // alice の SCHEMA は bob から不在と同じ応答になる。
    assert!(read(&core, "bob", "SELECT id FROM sx.dst").starts_with("3F000|"));
}

/// 残す拒否は固定文言の `0A000`（名前・存在・件数を含まない）。Tx は `Failed` になり、状態は残らない。
// intentional: docs/design/explicit-transaction.md
#[test]
fn forms_that_stay_closed_are_rejected_with_the_fixed_message() {
    for stmt in [
        // `current_schema()` 系は確定済みカタログの古い答えを返さないよう拒否する（意図的な拒否）。
        "CREATE TABLE dst AS SELECT current_schema() AS c",
        "CREATE TABLE dst AS SELECT current_schemas(false)::text AS c",
        // 一時表の CTAS。
        "CREATE TEMP TABLE tmpd AS SELECT id FROM t",
    ] {
        let o = run(
            "sql4036-closed",
            World::Target,
            Entry::Simple,
            &[],
            &[stmt],
            &["SELECT id FROM dst"],
        );
        assert!(o[0].starts_with("0A000|"), "{stmt}: {o:?}");
        assert!(o[0].ends_with("[Failed]"), "{stmt}: {o:?}");
        assert!(o[2].starts_with("42P01"), "{stmt}: {o:?}");
    }
    // SCHEMA を削除・改名した Tx のデータ変更 CTE と SEQUENCE の関数は固定文言で閉じる（CTAS は受理する）。
    for stmt in [CTE, "SELECT setval('q', 42)"] {
        let (core, _g) = base_world("sql4036-reshaped", true);
        auto(&core, "alice", "CREATE SEQUENCE q");
        let mut session = session_for("alice");
        let mut txn = core.new_session_transaction();
        for p in ["BEGIN", "CREATE SCHEMA s", "ALTER SCHEMA s RENAME TO s2"] {
            tx_ok(&core, &mut session, &mut txn, p);
        }
        let r = tx_as(&core, "alice", &mut session, &mut txn, stmt);
        assert_eq!(verdict(&r), FIXED_TEXT, "{stmt}");
    }
}

/// データ変更 CTE の主クエリが `current_schema()`・`current_schemas()` を含む形の拒否の固定（簡易・拡張クエリ）。
/// FROM ありは固定の `0A000`（`current_schema()` は FROM なしの SELECT だけ）、FROM なしは構文の `42601` で拒否する。
/// いずれも #4036 の許可ゲート（`schema_added_write_form_allowed` の `stmt_uses_schema_fn`）より手前の層の拒否で、
/// ゲートの分岐は現状では到達しない多重防御。簡易クエリは Tx が `Failed`、拡張クエリは `InTransaction` のまま。
/// ROLLBACK の後に INSERT の行は残らない。
// intentional: docs/design/explicit-transaction.md
#[test]
fn data_modifying_cte_with_schema_fn_main_is_rejected_without_side_effects() {
    const FROM_MSG: &str =
        "0A000|feature not supported: current_schema() is only supported in a SELECT without FROM";
    const NO_FROM_MSG: &str = "42601|unsupported SQL syntax: expected keyword From, got None";
    let cte = "WITH x AS (INSERT INTO t (id, body) VALUES (10, 'n') RETURNING id) ";
    for (entry, state) in [
        (Entry::Simple, "Failed"),
        (Entry::Extended, "InTransaction"),
    ] {
        for (main, msg) in [
            ("SELECT current_schema() FROM t LIMIT 1", FROM_MSG),
            (
                "SELECT current_schemas(true)::text FROM t LIMIT 1",
                FROM_MSG,
            ),
            ("SELECT current_schema()", NO_FROM_MSG),
        ] {
            let stmt = format!("{cte}{main}");
            let o = run(
                "sql4036-cte-schema-fn",
                World::Target,
                entry,
                &[],
                &[stmt.as_str(), "ROLLBACK"],
                &["SELECT id FROM t WHERE id = 10"],
            );
            let ctx = format!("{entry:?} {main}: {o:?}");
            assert_eq!(o[0], format!("{msg} [{state}]"), "{ctx}");
            assert_eq!(o[1], "Rollback [Idle]", "{ctx}");
            assert_eq!(o[3], "rows []", "{ctx}");
        }
    }
}

const FIXED_TEXT: &str = "0A000|not supported inside an explicit transaction: this statement is not supported after SCHEMA DDL inside a transaction block yet";
