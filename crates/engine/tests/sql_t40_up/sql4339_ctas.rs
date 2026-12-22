//! SCHEMA の削除・改名・要素つき作成の後の `CREATE TABLE ... AS`（Issue #4339。SQL-52・SQL-80・TABLE-27 のポインタ）。
//! 基準は同じ DDL を autocommit で確定させた世界。本文と作成先は Tx の write txn の `search_path` で解決する。

use crate::sql4339_common::*;

const RENAME: &str = "ALTER SCHEMA s RENAME TO s2";
const ELEMENTS: &str = "CREATE SCHEMA n CREATE TABLE zq (k INTEGER)";
const CASCADE: &str = "DROP SCHEMA s CASCADE";

fn case<'a>(
    path: Option<&'a str>,
    ddls: &'a [&'a str],
    stmts: &'a [&'a str],
    after: &'a [&'a str],
) -> Case<'a> {
    Case {
        setup: &["CREATE SCHEMA e"],
        path,
        ddls,
        stmts,
        after,
    }
}

fn check(cases: &[Case<'_>]) {
    for c in cases {
        for entry in [Entry::Simple, Entry::Extended] {
            let out = same_as_oracle("sql4339-ctas", entry, c);
            assert!(!out[0].starts_with("0A000"), "{:?}: {out:?}", c.stmts);
        }
    }
}

/// SCHEMA の改名の後は新しい名前だけが解決でき、旧名は不在と同じ。`public` の同名の表へ落ちない。
#[test]
fn ctas_after_schema_rename_matches_autocommit() {
    check(&[
        case(
            None,
            &[RENAME],
            &["CREATE TABLE s2.c AS SELECT id, body FROM s2.t"],
            &["SELECT * FROM s2.c ORDER BY id LIMIT 10"],
        ),
        case(
            None,
            &[RENAME],
            &["CREATE TABLE c AS SELECT id FROM s2.t"],
            &["SELECT * FROM c ORDER BY id LIMIT 10"],
        ),
        case(
            Some("s2, public"),
            &[RENAME],
            &["CREATE TABLE c AS SELECT id, body FROM t"],
            &["SELECT * FROM s2.c ORDER BY id LIMIT 10"],
        ),
        case(
            Some("s, public"),
            &[RENAME],
            &["CREATE TABLE c AS SELECT id, body FROM t"],
            &["SELECT * FROM public.c ORDER BY id LIMIT 10"],
        ),
        case(
            None,
            &[RENAME],
            &["CREATE TABLE c AS SELECT id FROM s.t"],
            &[],
        ),
        case(
            None,
            &[RENAME],
            &["CREATE TABLE s.c AS SELECT id FROM t"],
            &[],
        ),
        case(
            None,
            &[RENAME],
            &["CREATE TABLE s2.t AS SELECT id FROM t"],
            &[],
        ),
        case(
            None,
            &[RENAME],
            &["CREATE TABLE IF NOT EXISTS s2.t AS SELECT id FROM t"],
            &[],
        ),
        case(
            None,
            &[RENAME],
            &["CREATE TABLE s2.c AS SELECT id FROM s2.t USING OPERATION_ID 'o1'"],
            &["SELECT * FROM s2.c ORDER BY id LIMIT 10"],
        ),
        case(
            None,
            &[RENAME],
            &["CREATE TABLE c AS SELECT id FROM s2.nosuch"],
            &[],
        ),
    ]);
}

/// 要素つき `CREATE SCHEMA` の後は、配下の表を読み、配下へ作れる。
#[test]
fn ctas_after_create_schema_with_elements_matches_autocommit() {
    check(&[
        case(
            None,
            &[ELEMENTS],
            &["CREATE TABLE n.c AS SELECT k FROM n.zq"],
            &["SELECT * FROM n.c LIMIT 10"],
        ),
        case(
            Some("n, public"),
            &[ELEMENTS],
            &["CREATE TABLE c AS SELECT k FROM zq"],
            &["SELECT * FROM n.c LIMIT 10"],
        ),
        case(
            Some("n, public"),
            &[ELEMENTS],
            &["CREATE TABLE c AS SELECT id, body FROM t"],
            &["SELECT * FROM n.c ORDER BY id LIMIT 10"],
        ),
        case(
            None,
            &[ELEMENTS],
            &["CREATE TABLE c AS SELECT id FROM s.t"],
            &["SELECT * FROM c ORDER BY id LIMIT 10"],
        ),
        case(
            None,
            &[ELEMENTS],
            &["CREATE TABLE n.zq AS SELECT id FROM s.t"],
            &[],
        ),
    ]);
}

/// `DROP SCHEMA ... CASCADE` の後は消えた SCHEMA と配下が不在で、`public` の同名の表は `search_path` の順で引く。
/// 同名の SCHEMA の作り直しも同じ。
#[test]
fn ctas_after_drop_schema_cascade_matches_autocommit() {
    check(&[
        case(
            None,
            &[CASCADE],
            &["CREATE TABLE c AS SELECT id, body FROM t"],
            &["SELECT * FROM c ORDER BY id LIMIT 10"],
        ),
        case(
            Some("s, public"),
            &[CASCADE],
            &["CREATE TABLE c AS SELECT id, body FROM t"],
            &["SELECT * FROM public.c ORDER BY id LIMIT 10"],
        ),
        case(
            None,
            &[CASCADE],
            &["CREATE TABLE c AS SELECT id FROM s.t"],
            &[],
        ),
        case(
            None,
            &[CASCADE],
            &["CREATE TABLE s.c AS SELECT id FROM t"],
            &[],
        ),
        case(
            Some("s, public"),
            &[CASCADE, "CREATE SCHEMA s"],
            &["CREATE TABLE c AS SELECT id, body FROM t"],
            &["SELECT * FROM s.c ORDER BY id LIMIT 10"],
        ),
        case(
            None,
            &[CASCADE, "CREATE SCHEMA s"],
            &["CREATE TABLE c AS SELECT id FROM s.t"],
            &[],
        ),
    ]);
}

/// 空の SCHEMA の作り直しと、SCHEMA 配下の表を消した後の改名も同じ。
#[test]
fn ctas_after_recreating_a_schema_or_dropping_its_table_matches_autocommit() {
    const DROP_ST: &str = "DROP TABLE s.t";
    check(&[
        case(
            Some("e, public"),
            &["DROP SCHEMA e", "CREATE SCHEMA e"],
            &["CREATE TABLE c AS SELECT id, body FROM t"],
            &["SELECT * FROM e.c ORDER BY id LIMIT 10"],
        ),
        case(
            Some("s2, public"),
            &[DROP_ST, RENAME],
            &["CREATE TABLE c AS SELECT id, body FROM t"],
            &["SELECT * FROM s2.c ORDER BY id LIMIT 10"],
        ),
        case(
            None,
            &[DROP_ST, RENAME],
            &["CREATE TABLE c AS SELECT id FROM s2.t"],
            &[],
        ),
    ]);
}

/// `ROLLBACK TO` は作成した表と台帳を戻し、失敗した文の後も復帰できる。
#[test]
fn ctas_after_rename_rewinds() {
    let out = run(
        "sql4339-ctas-rewind",
        World::Target,
        Entry::Simple,
        &case(
            None,
            &[RENAME],
            &[
                "SAVEPOINT a",
                "CREATE TABLE s2.c AS SELECT id FROM s2.t",
                "ROLLBACK TO a",
                "CREATE TABLE s2.c AS SELECT id FROM s.t",
                "ROLLBACK TO a",
                "CREATE TABLE s2.c AS SELECT body FROM s2.t",
            ],
            &["SELECT * FROM s2.c ORDER BY body LIMIT 10"],
        ),
    );
    assert!(out[5].starts_with("CreateTableAs"), "{out:?}");
    assert!(out.last().is_some_and(|v| v.starts_with("rows")), "{out:?}");
}

/// 本文の `current_schema()`・SEQUENCE の関数は閉じたまま。
#[test]
// tracked: #3533
fn unwired_ctas_bodies_stay_closed_after_schema_reshape() {
    for stmt in [
        "CREATE TABLE c AS SELECT current_schema()",
        "CREATE TABLE c AS SELECT nextval('sq')",
    ] {
        for ddl in [RENAME, ELEMENTS, CASCADE] {
            let out = run(
                "sql4339-ctas-closed",
                World::Target,
                Entry::Simple,
                &Case {
                    setup: &["CREATE SEQUENCE sq"],
                    ddls: &[ddl],
                    stmts: &[stmt],
                    ..Case::default()
                },
            );
            assert!(out[0].starts_with("0A000|"), "{ddl} / {stmt}: {out:?}");
        }
    }
}

/// guarded の DDL と併せた Tx は閉じたまま。
#[test]
// tracked: #3533
fn ctas_after_guarded_and_reshaping_ddl_stays_closed() {
    assert_closed(
        "sql4339-ctas-guarded",
        Entry::Simple,
        &case(
            None,
            &["CREATE ROLE r1", RENAME],
            &["CREATE TABLE c AS SELECT id FROM t"],
            &[],
        ),
    );
}
