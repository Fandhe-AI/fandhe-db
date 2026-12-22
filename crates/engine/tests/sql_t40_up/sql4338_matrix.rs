//! SCHEMA 配下の DROP・改名・`SET SCHEMA` の後の後続文（Issue #4338。SQL-80・TABLE-27 のポインタ）。

use crate::sql4338_common::{assert_matrix, run_in_txn, SETUP};

/// 表を読み書きする後続文。`t`・`u` は `search_path` で解決させる。
const TABLE_PROBES: &[&str] = &[
    "SELECT id, body FROM t LIMIT 100",
    "SELECT id, body FROM u LIMIT 100",
    "SELECT id, body FROM s.t LIMIT 100",
    "INSERT INTO t (id, body) VALUES (9, 'new')",
    "UPDATE t SET body = 'upd' WHERE id = 1 OR id = 2",
    "DELETE FROM u WHERE id = 5",
    "INSERT INTO u (id, body) VALUES (8, 'newu')",
    "EXPLAIN SELECT id FROM t LIMIT 10",
    "INSERT INTO u (id, body) SELECT id, body FROM t LIMIT 10",
];

#[test]
fn drop_table_in_schema() {
    assert_matrix(SETUP, &[(&["DROP TABLE s.t"], TABLE_PROBES)]);
}

#[test]
fn drop_view_and_index_in_schema() {
    assert_matrix(
        SETUP,
        &[
            (
                &["DROP VIEW s.v"],
                &[
                    "SELECT id FROM v LIMIT 10",
                    "SELECT id FROM s.v LIMIT 10",
                    "INSERT INTO t (id, body) VALUES (9, 'new')",
                ],
            ),
            (&["DROP INDEX s.i"], TABLE_PROBES),
        ],
    );
}

#[test]
fn drop_sequence_in_schema() {
    assert_matrix(
        SETUP,
        &[(
            &["DROP SEQUENCE s.q"],
            &[
                "SELECT nextval('q')",
                "SELECT nextval('s.q')",
                "SELECT setval('q', 500)",
                "SELECT nextval('public.q')",
                "SELECT id FROM t LIMIT 10",
            ],
        )],
    );
}

#[test]
fn rename_table_in_schema() {
    assert_matrix(SETUP, &[(&["ALTER TABLE s.t RENAME TO r"], TABLE_PROBES)]);
    assert_matrix(
        SETUP,
        &[(
            &["ALTER TABLE s.w RENAME TO u"],
            &[
                "SELECT id, body FROM u LIMIT 100",
                "SELECT id, body FROM s.u LIMIT 100",
                "INSERT INTO u (id, body) VALUES (8, 'newu')",
                "DELETE FROM u WHERE id = 5",
            ],
        )],
    );
}

#[test]
fn rename_sequence_in_schema() {
    assert_matrix(
        SETUP,
        &[(
            &["ALTER SEQUENCE s.q RENAME TO q2"],
            &[
                "SELECT nextval('q2')",
                "SELECT nextval('q')",
                "SELECT nextval('s.q2')",
                "SELECT setval('q2', 700)",
                "SELECT nextval('public.q2')",
                "SELECT id FROM t LIMIT 10",
            ],
        )],
    );
}

#[test]
fn set_schema() {
    assert_matrix(
        SETUP,
        &[(
            &["ALTER TABLE s.t SET SCHEMA s2"],
            &[
                "SELECT id, body FROM t LIMIT 100",
                "SELECT id, body FROM s2.t LIMIT 100",
                "INSERT INTO t (id, body) VALUES (9, 'new')",
                "INSERT INTO s2.t (id, body) VALUES (9, 'new')",
            ],
        )],
    );
}

#[test]
fn drop_empty_schema() {
    assert_matrix(
        SETUP,
        &[(
            &["DROP SCHEMA s2"],
            &[
                "SELECT id, body FROM t LIMIT 100",
                "SELECT id, body FROM s2.t LIMIT 100",
                "SELECT id, body FROM s.t LIMIT 100",
                "INSERT INTO t (id, body) VALUES (9, 'new')",
                "CREATE TABLE s2.n (id BIGINT PRIMARY KEY)",
                "SELECT current_schemas(false)",
            ],
        )],
    );
}

/// SCHEMA 配下の消した名前の取り直しと `RENAME COLUMN` は対象外で、後続文は固定文言の `0A000` のまま。
// tracked: #4355
#[test]
fn retake_and_rename_column_in_schema_stay_rejected() {
    const RETAKE: &[&str] = &[
        "DROP TABLE s.t",
        "CREATE TABLE s.t (id BIGINT PRIMARY KEY, body TEXT)",
    ];
    const RENAME_COLUMN: &[&str] = &["ALTER TABLE s.t RENAME COLUMN body TO note"];
    for ddl in [RETAKE, RENAME_COLUMN] {
        let got = run_in_txn(SETUP, "s, public", ddl, "SELECT id FROM s.t LIMIT 10");
        assert!(got.starts_with("0A000: "), "{ddl:?}: {got}");
    }
}

/// 改名の入れ替え・元の名前への戻し・消した名前への改名は意図的な拒否（設計記録「#4338 の実装記録」）。
// intentional: docs/design/explicit-transaction.md
#[test]
fn name_reusing_renames_in_schema_stay_rejected() {
    let cases: [&[&str]; 5] = [
        &[
            "ALTER TABLE s.t RENAME TO t2",
            "ALTER TABLE s.t2 RENAME TO t",
        ],
        &[
            "ALTER TABLE s.t RENAME TO tmp",
            "ALTER TABLE s.w RENAME TO t",
        ],
        &["DROP TABLE s.t", "ALTER TABLE s.w RENAME TO t"],
        &[
            "DROP INDEX s.i",
            "ALTER TABLE s.t SET SCHEMA s2",
            "ALTER TABLE s2.t RENAME TO i",
            "ALTER TABLE s2.i SET SCHEMA s",
        ],
        &[
            "ALTER SEQUENCE s.q RENAME TO q9",
            "ALTER SEQUENCE s.q9 RENAME TO q",
        ],
    ];
    for ddl in cases {
        let got = run_in_txn(SETUP, "s, public", ddl, "SELECT id FROM u LIMIT 10");
        assert!(got.starts_with("0A000: "), "{ddl:?}: {got}");
        // 文言は固定で、対象の名前を含まない。
        for banned in ["s2", "tmp", "q9", "alice"] {
            assert!(!got.contains(banned), "{ddl:?}: {got}");
        }
    }
}

/// `SET SCHEMA` の移動先で、同じ Tx で消した索引名を取り直す形は閉じる。
// tracked: #4355
#[test]
fn set_schema_onto_a_dropped_index_name_stays_rejected() {
    let mut setup = SETUP.to_vec();
    setup.extend([
        "CREATE TABLE s2.x (id BIGINT PRIMARY KEY, body TEXT)",
        "CREATE INDEX i ON s2.x (body)",
    ]);
    let got = run_in_txn(
        &setup,
        "s, public",
        &["DROP INDEX s2.i", "ALTER TABLE s.t SET SCHEMA s2"],
        "SELECT id FROM u LIMIT 10",
    );
    assert!(got.starts_with("0A000: "), "{got}");
}

/// SEQUENCE の関数は、関数本体・拡張クエリ（DDL の前後に Parse）からも改名先へ解決し、`public` の同名を進めない。
#[test]
fn sequence_functions_follow_the_rename_from_every_entry() {
    let mut setup = SETUP.to_vec();
    setup.push("CREATE FUNCTION draw() RETURNS BIGINT LANGUAGE sql AS $$ SELECT nextval('q2') $$");
    let ddl: &[&str] = &["ALTER SEQUENCE s.q RENAME TO q2"];
    assert_matrix(
        &setup,
        &[(
            ddl,
            &[
                "SELECT draw()",
                "SELECT nextval('q2') FROM t LIMIT 1",
                "INSERT INTO u (id, body) VALUES (nextval('q2'), 'x')",
            ],
        )],
    );
}
