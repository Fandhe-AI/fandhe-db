//! SCHEMA 配下の DROP・改名・`SET SCHEMA` の後の後続文（Issue #4338。SQL-80・TABLE-27 のポインタ）。

use crate::sql4338_common::{assert_matrix, diff, run_in_txn, ENTRIES, SETUP};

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
// tracked: #3533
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
// intentional: docs/design/explicit-transaction.md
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
                "INSERT INTO public.u (id, body) VALUES (nextval('q2'), 'x')",
            ],
        )],
    );
}

/// 名前の変わる DDL と空の `DROP SCHEMA` の後の、結合 DML・CTAS・matview の作成・ビュー書き込み・`EXPLAIN`。
#[test]
fn joined_dml_ctas_and_explain_after_schema_ddl() {
    let mut setup = SETUP.to_vec();
    setup.push("CREATE SCHEMA e");
    const PROBES: &[&str] = &[
        "UPDATE public.u SET body = t.body FROM t WHERE u.id = 5 AND t.id = 1",
        "DELETE FROM public.u USING t WHERE t.id = 1 AND u.id = 5",
        "CREATE TABLE cta AS SELECT id FROM t",
        "EXPLAIN SELECT id FROM t LIMIT 10",
        "EXPLAIN VERBOSE SELECT id FROM t LIMIT 10",
        "WITH d AS (DELETE FROM public.u RETURNING id) SELECT id FROM d",
    ];
    assert_matrix(
        &setup,
        &[
            (&["DROP SCHEMA e"], PROBES),
            (&["DROP TABLE s.w CASCADE"], PROBES),
            (&["ALTER TABLE s.t RENAME TO r"], PROBES),
            (&["ALTER TABLE s.t SET SCHEMA s2"], PROBES),
        ],
    );
    for ddl in [
        "DROP TABLE s.w CASCADE",
        "ALTER TABLE s.t RENAME TO r",
        "ALTER TABLE s.t SET SCHEMA s2",
    ] {
        for probe in [
            "CREATE MATERIALIZED VIEW mv AS SELECT id FROM t",
            "UPDATE v SET id = 6 WHERE id = 5",
        ] {
            for entry in ENTRIES {
                assert_eq!(diff(&setup, "public, s", &[ddl], probe, entry), None);
            }
        }
    }
}

/// 空の SCHEMA の `DROP SCHEMA` の後のビュー書き込みと matview の作成は、空の SCHEMA を足した後と同じく閉じる。
// tracked: #3533
#[test]
fn view_write_and_matview_after_empty_schema_drop_stay_rejected() {
    let mut setup = SETUP.to_vec();
    setup.push("CREATE SCHEMA e");
    for probe in [
        "CREATE MATERIALIZED VIEW mv AS SELECT id FROM t",
        "UPDATE v SET id = 6 WHERE id = 5",
    ] {
        let got = run_in_txn(&setup, "public, s", &["DROP SCHEMA e"], probe);
        assert!(got.starts_with("0A000: "), "{probe}: {got}");
    }
}

/// 名前の変わる DDL の後の `TRUNCATE`・`MERGE`・後続の DDL の未修飾名は、autocommit の世界と同じ表を変える。
#[test]
fn destructive_statements_and_ddl_after_name_changes_hit_the_same_table() {
    const ON_T: &[&str] = &[
        "TRUNCATE t",
        "MERGE INTO t USING u ON t.id = u.id WHEN NOT MATCHED THEN INSERT (id, body) VALUES (u.id, u.body)",
        "DROP TABLE t",
        "ALTER TABLE t ADD COLUMN c TEXT",
        "CREATE INDEX z ON t (body)",
    ];
    const ON_U: &[&str] = &[
        "TRUNCATE u",
        "MERGE INTO u USING t ON u.id = t.id WHEN NOT MATCHED THEN INSERT (id, body) VALUES (t.id, t.body)",
        "DROP TABLE u CASCADE",
        "ALTER TABLE u ADD COLUMN c TEXT",
        "CREATE INDEX z ON u (body)",
    ];
    let mut setup = SETUP.to_vec();
    setup.push("CREATE SCHEMA e");
    assert_matrix(
        &setup,
        &[
            (&["DROP TABLE s.t"], ON_T),
            (&["ALTER TABLE s.t RENAME TO r"], ON_T),
            (&["ALTER TABLE s.t SET SCHEMA s2"], ON_T),
            (&["ALTER TABLE s.w RENAME TO u"], ON_U),
        ],
    );
}

/// 空の SCHEMA の `DROP SCHEMA` の後は、空の SCHEMA を足した後と同じ範囲の文だけを受理する。残る形は固定文言の
/// `0A000`（文言は対象の名前を含まない。設計記録「#4338 の実装記録」）。
// tracked: #3533
#[test]
fn ddl_and_session_reads_after_empty_schema_drop_stay_rejected() {
    let mut setup = SETUP.to_vec();
    setup.push("CREATE SCHEMA e");
    for probe in [
        "ALTER TABLE t ADD COLUMN c TEXT",
        "ALTER TABLE t ENABLE ROW LEVEL SECURITY",
        "DROP TABLE t",
        "CREATE INDEX z ON t (body)",
        "DROP INDEX s.i",
        "CREATE VIEW nv AS SELECT id FROM t",
        "DROP VIEW v",
        "CREATE SEQUENCE nq",
        "ALTER SEQUENCE q RESTART",
        "DROP SEQUENCE q",
        "GRANT SELECT ON t TO ra",
        "CREATE ROLE zz",
        "CREATE POLICY p ON t USING (id > 0)",
        "SELECT currval('q')",
        "DECLARE c CURSOR FOR SELECT id FROM t",
    ] {
        let got = run_in_txn(&setup, "s, public", &["DROP SCHEMA e"], probe);
        assert_eq!(
            got,
            "0A000: not supported inside an explicit transaction: this statement is not supported after SCHEMA DDL inside a transaction block yet",
            "{probe}"
        );
    }
}
