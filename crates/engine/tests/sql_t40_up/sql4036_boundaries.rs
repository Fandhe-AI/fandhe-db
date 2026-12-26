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
        "CREATE TABLE dst AS SELECT current_schema() AS c FROM t",
        "CREATE TABLE dst AS SELECT id FROM t WHERE body = current_schema()",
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

/// データ変更 CTE の主クエリが表を読みつつ `current_schema()`・`current_schemas()` を含む形は、DDL を積んだ Tx でも
/// 受理し、値は同じ Tx の SCHEMA と `search_path` に従う（簡易・拡張クエリ）。`ROLLBACK` 後に行は残らない。
#[test]
fn data_modifying_cte_with_schema_fn_main_reads_the_transaction_schema() {
    let cte = "WITH x AS (INSERT INTO public.t (id, body) VALUES (10, 'n') RETURNING id) ";
    let count = "SELECT id FROM public.t WHERE id = 10";
    for entry in [Entry::Simple, Entry::Extended] {
        for main in [
            "SELECT current_schema() FROM public.t WHERE id = 1",
            "SELECT current_schemas(false) FROM public.t WHERE id = 1",
            "SELECT id FROM public.t WHERE body <> current_schema() ORDER BY id",
        ] {
            let stmt = format!("{cte}{main}");
            for ddls in [&[][..], DDL_TABLE] {
                let o = same_as_oracle(
                    "sql4036-cte-schema-fn",
                    entry,
                    ddls,
                    &[PATH_FIRST, stmt.as_str()],
                    &[count],
                );
                let ctx = format!("{entry:?} {main}: {o:?}");
                assert!(o[1].starts_with("rows "), "{ctx}");
                assert!(o[1].ends_with("[InTransaction]"), "{ctx}");
                if main.starts_with("SELECT current_schema()") {
                    assert!(o[1].contains("Text(\"s\")"), "{ctx}");
                }
                assert_eq!(o[3], "rows [[SignedInteger(10)]]", "{ctx}");
            }
        }
    }
    let (core, _g) = base_world("sql4036-cte-schema-fn-rollback", true);
    let mut session = session_for("alice");
    let mut txn = core.new_session_transaction();
    let stmt = format!("{cte}SELECT current_schema() FROM public.t WHERE id = 1");
    for sql in ["BEGIN", "CREATE SCHEMA s", PATH_FIRST, &stmt, "ROLLBACK"] {
        tx_ok(&core, &mut session, &mut txn, sql);
    }
    assert_eq!(read(&core, "alice", count), "rows []");
}

/// FROM なしの主クエリは構文の `42601` で拒否し、副文の行は残らない。
// tracked: #4530
// intentional: docs/design/explicit-transaction.md
#[test]
fn data_modifying_cte_with_fromless_main_is_rejected_without_side_effects() {
    const NO_FROM_MSG: &str = "42601|unsupported SQL syntax: expected keyword From, got None";
    let stmt = "WITH x AS (INSERT INTO t (id, body) VALUES (10, 'n') RETURNING id) \
                SELECT current_schema()";
    for (entry, state) in [
        (Entry::Simple, "Failed"),
        (Entry::Extended, "InTransaction"),
    ] {
        let o = run(
            "sql4036-cte-fromless",
            World::Target,
            entry,
            &[],
            &[stmt, "ROLLBACK"],
            &["SELECT id FROM t WHERE id = 10"],
        );
        assert_eq!(o[0], format!("{NO_FROM_MSG} [{state}]"), "{o:?}");
        assert_eq!(o[1], "Rollback [Idle]", "{o:?}");
        assert_eq!(o[3], "rows []", "{o:?}");
    }
}

const FIXED_TEXT: &str = "0A000|not supported inside an explicit transaction: this statement is not supported after SCHEMA DDL inside a transaction block yet";
