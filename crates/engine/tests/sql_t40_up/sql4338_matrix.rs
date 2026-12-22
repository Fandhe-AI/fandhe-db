//! SCHEMA 配下の DROP・改名・`SET SCHEMA` の後の後続文（Issue #4338。SQL-80・TABLE-27 のポインタ）。

use crate::sql4338_common::{assert_matrix, SETUP};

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
