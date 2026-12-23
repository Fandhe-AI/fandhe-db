//! `removed` の残形（SCHEMA 配下を除く）の後の参照の受理（SQL-80・SQL-52・TABLE-41 のポインタ、Issue #4335。設計記録:
//! `docs/design/explicit-transaction.md`「#4335 の実装記録」）。各文を「同じ DDL を autocommit で確定させた世界」と
//! 比べ（結果・SQLSTATE・COMMIT 後の状態）、旧定義を見ないことは絶対値でも固定する。

use crate::sql3737_common::{brief, copy_in};
use crate::sql3737_txn_update_delete_triggers::{auto, ddl_session, new_core, tx};
use crate::sql4196_common::{bind, execute, parse};
use crate::sql4335_common::{assert_matches_oracle, observe, Form};

const BASE: &str = "CREATE TABLE b (id INTEGER PRIMARY KEY, x INTEGER)";
const BASE_ROW: &str = "INSERT INTO b (id, x) VALUES (1, 5)";
const PROBE_B: &str = "SELECT id, x FROM b ORDER BY id";
const PROBE_N: &str = "SELECT id, y FROM n ORDER BY id";
const NEW_N: &str = "CREATE TABLE n (id INTEGER PRIMARY KEY, y INTEGER)";
const NEW_N_ROW: &str = "INSERT INTO n (id, y) VALUES (7, 70)";

/// 表 `n` を読み書きする文。
const TABLE_STMTS: &[&str] = &[
    "SELECT id, y FROM n ORDER BY id",
    "SELECT x FROM n",
    "INSERT INTO n (id, y) VALUES (8, 80)",
    "UPDATE n SET y = 71 WHERE id = 7",
    "DELETE FROM n WHERE id = 7",
    "TRUNCATE TABLE n",
    "EXPLAIN SELECT id, y FROM n",
    "EXPLAIN ANALYZE SELECT id, y FROM n",
    "EXPLAIN UPDATE n SET y = 1 WHERE id = 7",
];

/// ビュー `n`（`b` を参照）を読み書きする文。
const VIEW_STMTS: &[&str] = &[
    "SELECT id, x FROM n ORDER BY id",
    "SELECT y FROM n",
    "INSERT INTO n (id, x) VALUES (2, 6)",
    "UPDATE n SET x = 9 WHERE id = 1",
    "DELETE FROM n WHERE id = 1",
    "TRUNCATE TABLE n",
    "EXPLAIN SELECT id FROM n",
];

const VIEW_TO_TABLE: Form = Form {
    name: "view-to-table",
    setup: &[BASE, BASE_ROW, "CREATE VIEW n AS SELECT id, x FROM b"],
    ddl: &["DROP VIEW n", NEW_N, NEW_N_ROW],
    stmts: TABLE_STMTS,
    probes: &[PROBE_B, PROBE_N],
};

const TABLE_TO_VIEW: Form = Form {
    name: "table-to-view",
    setup: &[BASE, BASE_ROW, NEW_N, NEW_N_ROW],
    ddl: &["DROP TABLE n", "CREATE VIEW n AS SELECT id, x FROM b"],
    stmts: VIEW_STMTS,
    probes: &[PROBE_B],
};

const TABLE_TO_AGGREGATE_VIEW: Form = Form {
    name: "table-to-aggregate-view",
    setup: &[BASE, BASE_ROW, NEW_N],
    ddl: &[
        "DROP TABLE n",
        "CREATE VIEW n AS SELECT count(*) AS c FROM b",
    ],
    stmts: &[
        "SELECT c FROM n",
        "INSERT INTO n (c) VALUES (1)",
        "UPDATE n SET c = 1",
        "DELETE FROM n",
    ],
    probes: &[PROBE_B],
};

const TABLE_TO_SEQUENCE: Form = Form {
    name: "table-to-sequence",
    setup: &[NEW_N, NEW_N_ROW],
    ddl: &["DROP TABLE n", "CREATE SEQUENCE n START 40"],
    stmts: &[
        "SELECT nextval('n')",
        "SELECT id, y FROM n",
        "INSERT INTO n (id, y) VALUES (1, 1)",
        "DELETE FROM n",
    ],
    probes: &["SELECT nextval('n')"],
};

const SEQUENCE_TO_TABLE: Form = Form {
    name: "sequence-to-table",
    setup: &["CREATE SEQUENCE n START 40"],
    ddl: &["DROP SEQUENCE n", NEW_N, NEW_N_ROW],
    stmts: &[
        "SELECT id, y FROM n ORDER BY id",
        "INSERT INTO n (id, y) VALUES (8, 80)",
        "UPDATE n SET y = 1",
        "SELECT nextval('n')",
        "SELECT setval('n', 5)",
    ],
    probes: &[PROBE_N],
};

const SEQUENCE_TO_VIEW: Form = Form {
    name: "sequence-to-view",
    setup: &[BASE, BASE_ROW, "CREATE SEQUENCE n"],
    ddl: &["DROP SEQUENCE n", "CREATE VIEW n AS SELECT id, x FROM b"],
    stmts: &[
        "SELECT id, x FROM n ORDER BY id",
        "INSERT INTO n (id, x) VALUES (2, 6)",
        "TRUNCATE TABLE n",
        "SELECT nextval('n')",
    ],
    probes: &[PROBE_B],
};

const INDEX_TO_TABLE: Form = Form {
    name: "index-to-table",
    setup: &[BASE, BASE_ROW, "CREATE INDEX n ON b (x)"],
    ddl: &["DROP INDEX n", NEW_N, NEW_N_ROW],
    stmts: TABLE_STMTS,
    probes: &[PROBE_B, PROBE_N],
};

const MATVIEW_TO_TABLE: Form = Form {
    name: "matview-to-table",
    setup: &[
        BASE,
        BASE_ROW,
        "CREATE MATERIALIZED VIEW n AS SELECT id, x FROM b",
    ],
    ddl: &["DROP MATERIALIZED VIEW n", NEW_N, NEW_N_ROW],
    stmts: TABLE_STMTS,
    probes: &[PROBE_B, PROBE_N],
};

const RENAMED_TABLE: Form = Form {
    name: "renamed-then-table",
    setup: &[
        "CREATE TABLE n (id INTEGER PRIMARY KEY, x INTEGER)",
        "INSERT INTO n (id, x) VALUES (1, 5)",
    ],
    ddl: &["ALTER TABLE n RENAME TO u", NEW_N, NEW_N_ROW],
    stmts: &[
        "SELECT id, y FROM n ORDER BY id",
        "SELECT x FROM n",
        "SELECT id, x FROM u ORDER BY id",
        "INSERT INTO n (id, y) VALUES (8, 80)",
        "INSERT INTO u (id, x) VALUES (2, 6)",
        "UPDATE n SET y = 71 WHERE id = 7",
        "DELETE FROM u WHERE id = 1",
        "TRUNCATE TABLE n",
        "EXPLAIN SELECT id FROM n",
    ],
    probes: &[PROBE_N, "SELECT id, x FROM u ORDER BY id"],
};

const RENAMED_VIEW: Form = Form {
    name: "renamed-then-view",
    setup: &[
        BASE,
        BASE_ROW,
        "CREATE TABLE n (id INTEGER PRIMARY KEY, y INTEGER)",
        "INSERT INTO n (id, y) VALUES (7, 70)",
    ],
    ddl: &[
        "ALTER TABLE n RENAME TO u",
        "CREATE VIEW n AS SELECT id, x FROM b",
    ],
    stmts: VIEW_STMTS,
    probes: &[PROBE_B, "SELECT id, y FROM u ORDER BY id"],
};

const RENAMED_CTAS: Form = Form {
    name: "renamed-then-ctas",
    setup: &[NEW_N, NEW_N_ROW],
    ddl: &[
        "ALTER TABLE n RENAME TO u",
        "CREATE TABLE n AS SELECT id, y FROM u",
    ],
    stmts: &[
        "SELECT id, y FROM n ORDER BY id",
        "INSERT INTO n (id, y) VALUES (8, 80)",
        "SELECT id, y FROM u ORDER BY id",
    ],
    probes: &[
        "SELECT id, y FROM n ORDER BY id",
        "SELECT id, y FROM u ORDER BY id",
    ],
};

const RENAMED_SEQUENCE: Form = Form {
    name: "renamed-sequence",
    setup: &["CREATE SEQUENCE n START 5"],
    ddl: &[
        "ALTER SEQUENCE n RENAME TO u",
        "CREATE SEQUENCE n START 100",
    ],
    stmts: &["SELECT nextval('n')", "SELECT nextval('u')"],
    probes: &["SELECT nextval('n')", "SELECT nextval('u')"],
};

const RENAMED_AUTO_NAME: Form = Form {
    name: "renamed-auto-name",
    setup: &["CREATE SEQUENCE n_k_seq START 50"],
    ddl: &[
        "ALTER SEQUENCE n_k_seq RENAME TO z",
        "CREATE TABLE n (k SERIAL, y INTEGER)",
    ],
    stmts: &[
        "INSERT INTO n (y) VALUES (1)",
        "SELECT nextval('n_k_seq')",
        "SELECT nextval('z')",
        "SELECT k, y FROM n",
    ],
    probes: &["SELECT k, y FROM n ORDER BY k", "SELECT nextval('z')"],
};

const SEQUENCE_TO_INDEX: Form = Form {
    name: "sequence-to-index",
    setup: &[BASE, BASE_ROW, "CREATE SEQUENCE n"],
    ddl: &["DROP SEQUENCE n", "CREATE INDEX n ON b (x)"],
    stmts: &[
        "SELECT id, x FROM b ORDER BY id",
        "INSERT INTO b (id, x) VALUES (2, 6)",
        "SELECT nextval('n')",
    ],
    probes: &[PROBE_B],
};

const REPLACE_ADDS_COLUMN: Form = Form {
    name: "replace-adds-column",
    setup: &[BASE, BASE_ROW, "CREATE VIEW n AS SELECT id FROM b"],
    ddl: &["CREATE OR REPLACE VIEW n AS SELECT id, x FROM b"],
    stmts: VIEW_STMTS,
    probes: &[PROBE_B],
};

const REPLACE_TO_NOT_UPDATABLE: Form = Form {
    name: "replace-to-not-updatable",
    setup: &[BASE, BASE_ROW, "CREATE VIEW n AS SELECT id FROM b"],
    ddl: &["CREATE OR REPLACE VIEW n AS SELECT DISTINCT id FROM b"],
    stmts: &[
        "SELECT id FROM n",
        "INSERT INTO n (id) VALUES (2)",
        "UPDATE n SET id = 2",
        "DELETE FROM n",
    ],
    probes: &[PROBE_B],
};

const REPLACE_TO_UPDATABLE: Form = Form {
    name: "replace-to-updatable",
    setup: &[BASE, BASE_ROW, "CREATE VIEW n AS SELECT DISTINCT id FROM b"],
    ddl: &["CREATE OR REPLACE VIEW n AS SELECT id FROM b"],
    stmts: &[
        "SELECT id FROM n",
        "INSERT INTO n (id) VALUES (2)",
        "UPDATE n SET id = 3 WHERE id = 1",
        "DELETE FROM n WHERE id = 1",
    ],
    probes: &[PROBE_B],
};

const REPLACE_CHANGES_BASE: Form = Form {
    name: "replace-changes-base",
    setup: &[
        BASE,
        BASE_ROW,
        "CREATE TABLE c (id INTEGER PRIMARY KEY, x INTEGER)",
        "INSERT INTO c (id, x) VALUES (3, 30)",
        "CREATE VIEW n AS SELECT id, x FROM b",
    ],
    ddl: &["CREATE OR REPLACE VIEW n AS SELECT id, x FROM c"],
    stmts: VIEW_STMTS,
    probes: &[PROBE_B, "SELECT id, x FROM c ORDER BY id"],
};

const DROP_THEN_REPLACE: Form = Form {
    name: "drop-then-replace",
    setup: &[BASE, BASE_ROW, "CREATE VIEW n AS SELECT id FROM b"],
    ddl: &[
        "DROP VIEW n",
        "CREATE OR REPLACE VIEW n AS SELECT id, x FROM b",
    ],
    stmts: VIEW_STMTS,
    probes: &[PROBE_B],
};

/// トリガ関数の本体が取り直した名前へ書く・置換したビューを通して書く形（トリガは SCHEMA 配下の表に張る）。
const TRIGGER_SETUP_FN: &str = "CREATE FUNCTION rec() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO n (id) VALUES (NEW.id); RETURN NEW; END $$";
const TRIGGER_DDL: &str =
    "CREATE TRIGGER tg AFTER INSERT ON s.tt FOR EACH ROW EXECUTE FUNCTION rec()";

const TRIGGER_BODY_TABLE: Form = Form {
    name: "trigger-body-view-to-table",
    setup: &[
        BASE,
        "CREATE VIEW n AS SELECT id FROM b",
        "CREATE SCHEMA s",
        "CREATE TABLE s.tt (id INTEGER PRIMARY KEY)",
        TRIGGER_SETUP_FN,
        TRIGGER_DDL,
    ],
    ddl: &["DROP VIEW n", "CREATE TABLE n (id INTEGER PRIMARY KEY)"],
    stmts: &["INSERT INTO s.tt (id) VALUES (3)"],
    probes: &["SELECT id FROM n", PROBE_B],
};

const TRIGGER_BODY_REPLACED_VIEW: Form = Form {
    name: "trigger-body-replaced-view",
    setup: &[
        BASE,
        "CREATE TABLE c (id INTEGER PRIMARY KEY, x INTEGER)",
        "CREATE VIEW n AS SELECT id, x FROM b",
        "CREATE SCHEMA s",
        "CREATE TABLE s.tt (id INTEGER PRIMARY KEY)",
        TRIGGER_SETUP_FN,
        TRIGGER_DDL,
    ],
    ddl: &["CREATE OR REPLACE VIEW n AS SELECT id, x FROM c"],
    stmts: &["INSERT INTO s.tt (id) VALUES (3)"],
    probes: &["SELECT id FROM c", PROBE_B],
};

const MATVIEW_TO_VIEW: Form = Form {
    name: "matview-to-view",
    setup: &[
        BASE,
        BASE_ROW,
        "CREATE MATERIALIZED VIEW n AS SELECT id, x FROM b",
    ],
    ddl: &[
        "DROP MATERIALIZED VIEW n",
        "CREATE VIEW n AS SELECT id, x FROM b",
    ],
    stmts: VIEW_STMTS,
    probes: &[PROBE_B],
};

const MATVIEW_TO_AUTO_NAME: Form = Form {
    name: "matview-to-auto-name",
    setup: &[
        BASE,
        BASE_ROW,
        "CREATE MATERIALIZED VIEW n_id_seq AS SELECT id, x FROM b",
    ],
    ddl: &[
        "DROP MATERIALIZED VIEW n_id_seq",
        "CREATE TABLE n (id SERIAL PRIMARY KEY, y INTEGER)",
    ],
    stmts: &[
        "INSERT INTO n (y) VALUES (1)",
        "SELECT nextval('n_id_seq')",
        "SELECT x FROM n_id_seq",
    ],
    probes: &[PROBE_N],
};

const FORMS: &[&Form] = &[
    &MATVIEW_TO_AUTO_NAME,
    &MATVIEW_TO_VIEW,
    &TRIGGER_BODY_TABLE,
    &TRIGGER_BODY_REPLACED_VIEW,
    &VIEW_TO_TABLE,
    &TABLE_TO_VIEW,
    &TABLE_TO_AGGREGATE_VIEW,
    &TABLE_TO_SEQUENCE,
    &SEQUENCE_TO_TABLE,
    &SEQUENCE_TO_VIEW,
    &INDEX_TO_TABLE,
    &MATVIEW_TO_TABLE,
    &RENAMED_TABLE,
    &RENAMED_VIEW,
    &RENAMED_CTAS,
    &RENAMED_SEQUENCE,
    &RENAMED_AUTO_NAME,
    &SEQUENCE_TO_INDEX,
    &REPLACE_ADDS_COLUMN,
    &REPLACE_TO_NOT_UPDATABLE,
    &REPLACE_TO_UPDATABLE,
    &REPLACE_CHANGES_BASE,
    &DROP_THEN_REPLACE,
    &JOIN_VIEW_TO_TABLE,
    &JOIN_RENAMED_TABLE,
    &JOIN_TABLE_TO_VIEW,
    &JOIN_RENAMED_VIEW,
    &JOIN_REPLACE_CHANGES_BASE,
    &JOIN_REPLACE_ADDS_COLUMN,
    &JOIN_DROP_THEN_REPLACE,
];

#[test]
fn every_form_matches_the_oracle() {
    let failures: Vec<String> = FORMS
        .iter()
        .filter_map(|f| {
            std::panic::catch_unwind(|| assert_matches_oracle(f))
                .err()
                .map(|e| {
                    e.downcast_ref::<String>()
                        .cloned()
                        .unwrap_or_else(|| f.name.to_string())
                })
        })
        .collect();
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

/// 旧定義を見ないことの絶対値（オラクルと同じく壊れていても一致してしまう形を防ぐ）。
#[test]
fn follow_ups_see_only_the_new_definition() {
    let cases: &[(&Form, &str, &str)] = &[
        (&VIEW_TO_TABLE, "SELECT x FROM n", "42703"),
        (&TABLE_TO_VIEW, "SELECT y FROM n", "42703"),
        (
            &TABLE_TO_AGGREGATE_VIEW,
            "INSERT INTO n (c) VALUES (1)",
            "55000",
        ),
        (&TABLE_TO_SEQUENCE, "SELECT id, y FROM n", "42"),
        (&SEQUENCE_TO_TABLE, "SELECT nextval('n')", "42"),
        (
            &REPLACE_TO_NOT_UPDATABLE,
            "INSERT INTO n (id) VALUES (2)",
            "55000",
        ),
    ];
    for (form, stmt, prefix) in cases {
        let got = observe(form, stmt, true).stmt;
        assert!(got.starts_with(prefix), "{}: {stmt}: {got}", form.name);
    }
    let got = observe(&RENAMED_SEQUENCE, "SELECT nextval('n')", true).stmt;
    assert!(got.contains("100"), "{got}");
    let got = observe(
        &REPLACE_CHANGES_BASE,
        "SELECT id, x FROM n ORDER BY id",
        true,
    )
    .stmt;
    assert!(got.contains("30") && !got.contains('5'), "{got}");
}

/// 同じ Tx で作った索引名への書き込みは、解析段が確定済みカタログだけを引くため `42P01`（確定させた世界は `42809`）。
/// 取り直しに限らず新規の索引でも同じで、本 Issue の対象外。
// tracked: #3533
#[test]
fn write_to_an_index_created_in_the_same_transaction_is_undefined_table() {
    let stmt = "INSERT INTO n (id) VALUES (1)";
    assert!(observe(&SEQUENCE_TO_INDEX, stmt, true)
        .stmt
        .starts_with("42P01"));
    assert!(observe(&SEQUENCE_TO_INDEX, stmt, false)
        .stmt
        .starts_with("42809"));
}

/// 結合して書く文の相手。`id` はどの形の行とも一致する値を持つ。
const M: &str = "CREATE TABLE m (id INTEGER PRIMARY KEY, z INTEGER)";
const M_ROWS: &str = "INSERT INTO m (id, z) VALUES (1, 100), (3, 300), (7, 700)";
const PROBE_M: &str = "SELECT id, z FROM m ORDER BY id";

/// 取り直した表 `n` を対象・ソースの両方に置く文。
const TABLE_JOIN_STMTS: &[&str] = &[
    "MERGE INTO n USING m ON n.id = m.id WHEN MATCHED THEN UPDATE SET y = m.z RETURNING n.id, n.y",
    "MERGE INTO m USING n ON m.id = n.id WHEN MATCHED THEN UPDATE SET z = n.y RETURNING m.id, m.z",
    "UPDATE n SET y = m.z FROM m WHERE n.id = m.id RETURNING n.id, n.y",
    "UPDATE m SET z = n.y FROM n WHERE m.id = n.id RETURNING m.id, m.z",
    "DELETE FROM n USING m WHERE n.id = m.id RETURNING n.id",
    "DELETE FROM m USING n WHERE m.id = n.id RETURNING m.id",
    "WITH d AS (UPDATE n SET y = 72 WHERE id >= 7 AND id <= 7 RETURNING id, y) SELECT id, y FROM d",
    "WITH d AS (UPDATE m SET z = 1 WHERE id IN (SELECT id FROM n) RETURNING id, z) SELECT id, z FROM d",
    "DECLARE c CURSOR FOR SELECT id, y FROM n ORDER BY id\nFETCH 5 FROM c",
    "EXPLAIN (VERBOSE) SELECT id, y FROM n",
    "EXPLAIN (VERBOSE) WITH d AS (SELECT id, y FROM n) SELECT id, y FROM d",
];

/// 取り直した・置換したビュー `n`（`id`・`x`）を対象・ソースの両方に置く文。
const VIEW_JOIN_STMTS: &[&str] = &[
    "MERGE INTO n USING m ON n.id = m.id WHEN MATCHED THEN UPDATE SET x = m.z",
    "MERGE INTO m USING n ON m.id = n.id WHEN MATCHED THEN UPDATE SET z = n.x RETURNING m.id, m.z",
    "UPDATE n SET x = m.z FROM m WHERE n.id = m.id",
    "UPDATE m SET z = n.x FROM n WHERE m.id = n.id RETURNING m.id, m.z",
    "DELETE FROM n USING m WHERE n.id = m.id",
    "DELETE FROM m USING n WHERE m.id = n.id RETURNING m.id",
    "WITH d AS (UPDATE n SET x = 72 WHERE id >= 1 AND id <= 9 RETURNING id, x) SELECT id, x FROM d",
    "DECLARE c CURSOR FOR SELECT id, x FROM n ORDER BY id\nFETCH 5 FROM c",
    "EXPLAIN (VERBOSE) SELECT id, x FROM n",
    "EXPLAIN (VERBOSE) WITH d AS (SELECT id, x FROM n) SELECT id, x FROM d",
];

const JOIN_VIEW_TO_TABLE: Form = Form {
    name: "join-view-to-table",
    setup: &[
        BASE,
        BASE_ROW,
        "CREATE VIEW n AS SELECT id, x FROM b",
        M,
        M_ROWS,
    ],
    stmts: TABLE_JOIN_STMTS,
    probes: &[PROBE_N, PROBE_M],
    ..VIEW_TO_TABLE
};

const JOIN_RENAMED_TABLE: Form = Form {
    name: "join-renamed-then-table",
    setup: &[
        "CREATE TABLE n (id INTEGER PRIMARY KEY, x INTEGER)",
        "INSERT INTO n (id, x) VALUES (1, 5)",
        M,
        M_ROWS,
    ],
    stmts: TABLE_JOIN_STMTS,
    probes: &[PROBE_N, PROBE_M, "SELECT id, x FROM u ORDER BY id"],
    ..RENAMED_TABLE
};

const JOIN_TABLE_TO_VIEW: Form = Form {
    name: "join-table-to-view",
    setup: &[BASE, BASE_ROW, NEW_N, NEW_N_ROW, M, M_ROWS],
    stmts: VIEW_JOIN_STMTS,
    probes: &[PROBE_B, PROBE_M],
    ..TABLE_TO_VIEW
};

const JOIN_RENAMED_VIEW: Form = Form {
    name: "join-renamed-then-view",
    setup: &[BASE, BASE_ROW, NEW_N, NEW_N_ROW, M, M_ROWS],
    stmts: VIEW_JOIN_STMTS,
    probes: &[PROBE_B, PROBE_M, "SELECT id, y FROM u ORDER BY id"],
    ..RENAMED_VIEW
};

const JOIN_REPLACE_CHANGES_BASE: Form = Form {
    name: "join-replace-changes-base",
    setup: &[
        BASE,
        BASE_ROW,
        "CREATE TABLE c (id INTEGER PRIMARY KEY, x INTEGER)",
        "INSERT INTO c (id, x) VALUES (3, 30)",
        "CREATE VIEW n AS SELECT id, x FROM b",
        M,
        M_ROWS,
    ],
    stmts: VIEW_JOIN_STMTS,
    probes: &[PROBE_B, "SELECT id, x FROM c ORDER BY id", PROBE_M],
    ..REPLACE_CHANGES_BASE
};

const JOIN_REPLACE_ADDS_COLUMN: Form = Form {
    name: "join-replace-adds-column",
    setup: &[
        BASE,
        BASE_ROW,
        "CREATE VIEW n AS SELECT id FROM b",
        M,
        M_ROWS,
    ],
    stmts: VIEW_JOIN_STMTS,
    probes: &[PROBE_B, PROBE_M],
    ..REPLACE_ADDS_COLUMN
};

const JOIN_DROP_THEN_REPLACE: Form = Form {
    name: "join-drop-then-replace",
    setup: &[
        BASE,
        BASE_ROW,
        "CREATE VIEW n AS SELECT id FROM b",
        M,
        M_ROWS,
    ],
    stmts: VIEW_JOIN_STMTS,
    probes: &[PROBE_B, PROBE_M],
    ..DROP_THEN_REPLACE
};

/// 受理する 1 文の期待値（文の番号・応答に含む文字列・確定後の `probes` の先頭からの値）。
type Accepted = (usize, &'static str, &'static [&'static str]);

/// `m`（結合の相手）の初期値。
const M_KEPT: &str = "1,100;3,300;7,700";

const TABLE_ACCEPTED: &[Accepted] = &[
    (0, "RETURNING Merge 1 [7,700]", &["7,700", M_KEPT]),
    (1, "RETURNING Merge 1 [7,70]", &["7,70", "1,100;3,300;7,70"]),
    (2, "RETURNING Update 1 [7,700]", &["7,700", M_KEPT]),
    (
        3,
        "RETURNING Update 1 [7,70]",
        &["7,70", "1,100;3,300;7,70"],
    ),
    (4, "RETURNING Delete 1 [7]", &["", M_KEPT]),
    (5, "RETURNING Delete 1 [7]", &["7,70", "1,100;3,300"]),
    (6, "ROWS [7,72]", &["7,72", M_KEPT]),
    (7, "ROWS [7,1]", &["7,70", "1,100;3,300;7,1"]),
    (8, "SignedInteger(7), SignedInteger(70)", &["7,70", M_KEPT]),
    (9, "output: id, y", &["7,70", M_KEPT]),
    (10, "output: id, y", &["7,70", M_KEPT]),
];

/// `b` の行 (1,5) を読むビュー。
const VIEW_OF_B_ACCEPTED: &[Accepted] = &[
    (0, "rows_affected: 1", &["1,100", M_KEPT]),
    (1, "RETURNING Merge 1 [1,5]", &["1,5", "1,5;3,300;7,700"]),
    (3, "RETURNING Update 1 [1,5]", &["1,5", "1,5;3,300;7,700"]),
    (5, "RETURNING Delete 1 [1]", &["1,5", "3,300;7,700"]),
    (7, "SignedInteger(1), SignedInteger(5)", &["1,5", M_KEPT]),
    (8, "output: id, x", &["1,5", M_KEPT]),
    (9, "output: id, x", &["1,5", M_KEPT]),
];

/// 元を `c` の行 (3,30) へ置換したビュー（`probes` は `b`・`c`・`m` の順）。
const VIEW_OF_C_ACCEPTED: &[Accepted] = &[
    (0, "rows_affected: 1", &["1,5", "3,300", M_KEPT]),
    (
        1,
        "RETURNING Merge 1 [3,30]",
        &["1,5", "3,30", "1,100;3,30;7,700"],
    ),
    (
        3,
        "RETURNING Update 1 [3,30]",
        &["1,5", "3,30", "1,100;3,30;7,700"],
    ),
    (5, "RETURNING Delete 1 [3]", &["1,5", "3,30", "1,100;7,700"]),
    (
        7,
        "SignedInteger(3), SignedInteger(30)",
        &["1,5", "3,30", M_KEPT],
    ),
    (8, "output: id, x", &["1,5", "3,30", M_KEPT]),
    (9, "output: id, x", &["1,5", "3,30", M_KEPT]),
];

/// 結合・CTE・カーソル・`EXPLAIN (VERBOSE)` は、オラクルと同じく拒否になっても一致してしまうため、受理と値を固定する。
#[test]
fn join_follow_ups_are_accepted_with_the_new_definition() {
    let groups: [(&[&Form], &[Accepted]); 3] = [
        (&[&JOIN_VIEW_TO_TABLE, &JOIN_RENAMED_TABLE], TABLE_ACCEPTED),
        (
            &[
                &JOIN_TABLE_TO_VIEW,
                &JOIN_RENAMED_VIEW,
                &JOIN_REPLACE_ADDS_COLUMN,
                &JOIN_DROP_THEN_REPLACE,
            ],
            VIEW_OF_B_ACCEPTED,
        ),
        (&[&JOIN_REPLACE_CHANGES_BASE], VIEW_OF_C_ACCEPTED),
    ];
    for (forms, cases) in groups {
        for form in forms {
            for (index, shown, after) in cases {
                let stmt = form.stmts[*index];
                let got = observe(form, stmt, true);
                let label = format!("{}: {stmt}: {got:?}", form.name);
                assert!(got.stmt.contains(shown), "{label}");
                assert_eq!(got.after.len(), form.probes.len(), "{label}");
                assert_eq!(&got.after[..after.len()], *after, "{label}");
            }
        }
    }
    // 改名した旧い表は、取り直した名前への書き込みで変わらない。
    let got = observe(&JOIN_RENAMED_TABLE, JOIN_RENAMED_TABLE.stmts[0], true);
    assert_eq!(got.after.last().map(String::as_str), Some("1,5"));
}

/// ビューを対象にする `UPDATE ... FROM`・`DELETE ... USING`・データ変更 CTE は、DDL の有無によらず拒否する。
// tracked: #3534
#[test]
fn view_target_join_writes_and_cte_stay_0a000_like_autocommit() {
    for form in [
        &JOIN_TABLE_TO_VIEW,
        &JOIN_RENAMED_VIEW,
        &JOIN_REPLACE_CHANGES_BASE,
        &JOIN_REPLACE_ADDS_COLUMN,
        &JOIN_DROP_THEN_REPLACE,
    ] {
        for (index, message) in [
            (2, "does not support a view as the target"),
            (4, "does not support a view as the target"),
            (6, "a data-modifying CTE cannot target a view yet"),
        ] {
            let stmt = form.stmts[index];
            for stacked in [false, true] {
                let got = observe(form, stmt, stacked).stmt;
                assert!(got.starts_with("0A000") && got.contains(message), "{got}");
            }
        }
    }
}

/// 述語の部分クエリがビュー `n` を読む文。
const VIEW_SUBQUERY_STMTS: &[&str] = &[
    "SELECT id FROM m WHERE id IN (SELECT id FROM n)",
    "SELECT id FROM m WHERE EXISTS (SELECT id FROM n)",
    "SELECT id FROM m WHERE id = (SELECT id FROM n)",
    "UPDATE m SET z = 1 WHERE id IN (SELECT id FROM n)",
    "UPDATE m SET z = 1 WHERE EXISTS (SELECT id FROM n)",
    "UPDATE m SET z = 1 WHERE id = (SELECT id FROM n)",
    "DELETE FROM m WHERE id IN (SELECT id FROM n)",
    "DELETE FROM m WHERE EXISTS (SELECT id FROM n)",
    "DELETE FROM m WHERE id = (SELECT id FROM n)",
    "WITH d AS (UPDATE m SET z = 1 WHERE id IN (SELECT id FROM n) RETURNING id, z) SELECT id, z FROM d",
    "EXPLAIN SELECT id FROM m WHERE id IN (SELECT id FROM n)",
];

/// DDL の後のビュー読み取りを閉じる応答（名前を含まない）。
const VIEW_READ_CLOSED: &str = "0A000: not supported inside an explicit transaction: \
                                reading a view after DDL inside a transaction block is not supported yet";

/// 同じ Tx で初めて作るビュー（取り直しではない）。
const NEW_VIEW: Form = Form {
    name: "new-view",
    setup: &[BASE, BASE_ROW, M, M_ROWS],
    ddl: &["CREATE VIEW n AS SELECT id, x FROM b"],
    stmts: VIEW_SUBQUERY_STMTS,
    probes: &[PROBE_M],
};

/// 述語の部分クエリがビューを読む文は、DDL 済みの Tx では受理しない（確定させた世界は受理）。同じ Tx で作った
/// ビュー（取り直しを含む）でも「無い」とは答えず、名前を含まない固定文言の `0A000` を返す。簡易・拡張の両方。
// tracked: #3533
#[test]
fn view_subquery_stays_fixed_0a000_after_ddl() {
    const NO_SUBQUERY_SHAPE: &str =
        "42601: unsupported SQL syntax: subquery is not supported for this statement shape";
    for form in [
        &NEW_VIEW,
        &JOIN_TABLE_TO_VIEW,
        &JOIN_RENAMED_VIEW,
        &JOIN_REPLACE_CHANGES_BASE,
        &JOIN_REPLACE_ADDS_COLUMN,
        &JOIN_DROP_THEN_REPLACE,
    ] {
        for stmt in VIEW_SUBQUERY_STMTS {
            let label = format!("{}: {stmt}", form.name);
            assert_eq!(observe(form, stmt, true).stmt, VIEW_READ_CLOSED, "{label}");
            let want = observe(form, stmt, false).stmt;
            assert!(!want.starts_with(char::is_numeric), "{label}: {want}");
            // 拡張クエリは、最上位の読み取りの部分クエリを DDL の有無によらず構文の形で拒否する。
            let extended = if stmt.starts_with("SELECT") {
                NO_SUBQUERY_SHAPE
            } else {
                VIEW_READ_CLOSED
            };
            assert_eq!(
                extended_after_ddl(form, stmt, true),
                extended,
                "extended {label}"
            );
            if extended == NO_SUBQUERY_SHAPE {
                assert_eq!(
                    extended_after_ddl(form, stmt, false),
                    extended,
                    "committed {label}"
                );
            }
        }
    }
}

/// `base` の DDL の後に、版の差分の上限（1024）を超える改名を足した形。FK の子表は親の改名 1 文で版がすべて進む。
fn over_revision_diff_limit(base: &Form) -> Form {
    let leak = |q: String| &*Box::leak(q.into_boxed_str());
    let mut setup: Vec<&'static str> = base.setup.to_vec();
    setup.push("CREATE TABLE fp (id INTEGER PRIMARY KEY)");
    setup.extend((0..1100).map(|i| {
        leak(format!(
            "CREATE TABLE r{i} (id INTEGER PRIMARY KEY, p INTEGER REFERENCES fp (id))"
        ))
    }));
    // 改名は最後に積む（上限超過の後は matview の `DROP` などが閉じるため）。
    let mut ddl: Vec<&'static str> = base.ddl.to_vec();
    ddl.push("ALTER TABLE fp RENAME TO fq");
    Form {
        name: base.name,
        setup: Box::leak(setup.into_boxed_slice()),
        ddl: Box::leak(ddl.into_boxed_slice()),
        stmts: base.stmts,
        probes: base.probes,
    }
}

/// 上限超過の区間は重ね見がビューの定義を持たない。同じ Tx で作った・置換したビューへの文は、確定済みの定義で
/// 検査せず（旧定義の列の有無を返さない）、「無い」とも答えず固定文言で閉じる。
// tracked: #3533
#[test]
fn view_statements_stay_fixed_0a000_over_the_revision_diff_limit() {
    const STMTS: &[&str] = &[
        "SELECT id, x FROM n",
        "INSERT INTO n (id, x) VALUES (9, 9)",
        "INSERT INTO n (id, y) VALUES (9, 9)",
        "UPDATE n SET x = 1",
        "DELETE FROM n",
        "EXPLAIN SELECT id FROM n",
        "EXPLAIN UPDATE n SET x = 1",
        "MERGE INTO m USING n ON m.id = n.id WHEN MATCHED THEN UPDATE SET z = n.x",
        "MERGE INTO n USING m ON n.id = m.id WHEN MATCHED THEN UPDATE SET x = m.z",
        "UPDATE m SET z = n.x FROM n WHERE m.id = n.id",
        "INSERT INTO m (id, z) SELECT id + 50, x FROM n",
        "SELECT id FROM m WHERE id IN (SELECT id FROM n)",
        "UPDATE m SET z = 1 WHERE id IN (SELECT id FROM n)",
    ];
    // 3 形目は確定済みカタログに置換前の定義が残る。`TRUNCATE` はビューの種別の拒否が先に出る。
    let cases = [
        (
            &JOIN_TABLE_TO_VIEW,
            VIEW_READ_CLOSED,
            "SignedInteger(1), SignedInteger(5)",
        ),
        (
            &JOIN_REPLACE_CHANGES_BASE,
            "42809: wrong object type: n",
            "SignedInteger(3), SignedInteger(30)",
        ),
        (
            &JOIN_DROP_THEN_REPLACE,
            "42809: wrong object type: n",
            "SignedInteger(1), SignedInteger(5)",
        ),
    ];
    for (base, truncate, fetched) in cases {
        let form = over_revision_diff_limit(base);
        for stmt in STMTS {
            let label = format!("{}: {stmt}", form.name);
            assert_eq!(observe(&form, stmt, true).stmt, VIEW_READ_CLOSED, "{label}");
            if !stmt.contains("IN (SELECT") {
                let got = extended_after_ddl(&form, stmt, true);
                assert_eq!(got, VIEW_READ_CLOSED, "extended {label}");
            }
        }
        assert_eq!(
            observe(&form, "TRUNCATE TABLE n", true).stmt,
            truncate,
            "{}",
            form.name
        );
        // カーソルは write txn の定義を読む（確定させた世界と同じ）。
        let got = observe(&form, CURSOR_OVER_VIEW, true);
        assert_eq!(
            got.stmt,
            observe(&form, CURSOR_OVER_VIEW, false).stmt,
            "{}",
            form.name
        );
        assert!(got.stmt.contains(fetched), "{}: {got:?}", form.name);
    }
}

const CURSOR_OVER_VIEW: &str = "DECLARE c CURSOR FOR SELECT id, x FROM n\nFETCH 5 FROM c";

/// 上限超過でも、DDL の前に Parse した文と `COPY` は置換前の `b` を読み書きしない。
// tracked: #3533
#[test]
fn replaced_view_entries_do_not_reach_the_old_definition_over_the_limit() {
    let form = over_revision_diff_limit(&JOIN_REPLACE_CHANGES_BASE);
    let begin = |label: &str| {
        let (core, g) = new_core(label);
        let mut s = ddl_session();
        for q in form.setup {
            auto(&core, "alice", &mut s, q);
        }
        (core, g, s)
    };
    for stmt in [
        "INSERT INTO n (id, x) VALUES (9, 9)",
        "UPDATE n SET x = 42",
        "DELETE FROM n",
        "SELECT id, x FROM n",
    ] {
        let (core, _g, mut s) = begin("sql4335-over-parse-first");
        let mut t = core.new_session_transaction();
        tx(&core, "alice", &mut s, &mut t, "BEGIN").expect("begin");
        let parsed = parse(&core, &s, &t, stmt).expect("parse before ddl");
        for q in form.ddl {
            tx(&core, "alice", &mut s, &mut t, q).expect("ddl");
        }
        let got = bind(&core, &s, &t, &parsed, &[])
            .and_then(|portal| execute(&core, &mut s, &mut t, &portal));
        assert_eq!(brief(&got), VIEW_READ_CLOSED, "{stmt}");
    }
    let (core, _g, mut s) = begin("sql4335-over-copy");
    let mut t = core.new_session_transaction();
    tx(&core, "alice", &mut s, &mut t, "BEGIN").expect("begin");
    for q in form.ddl {
        tx(&core, "alice", &mut s, &mut t, q).expect("ddl");
    }
    let read = copy_in(
        &core,
        "alice",
        &mut s,
        &mut t,
        "COPY (SELECT id, x FROM n) TO STDOUT",
    );
    assert!(
        read.starts_with("COPY 1 ") && read.ends_with("[3,30]"),
        "{read}"
    );
    // ビューへの `COPY FROM` は DDL の有無によらず `42P01`。
    let write = copy_in(&core, "alice", &mut s, &mut t, "COPY n FROM STDIN\n9\t9\n");
    assert_eq!(write, "42P01: undefined table: n");
}

/// 上限超過でも、ビューの名前を表が取った形は新しい表を読み書きし、旧定義の `b` は変わらない。
#[test]
fn table_retaking_a_view_name_uses_the_table_over_the_revision_diff_limit() {
    let form = over_revision_diff_limit(&VIEW_TO_TABLE);
    for stmt in [
        "SELECT id, y FROM n ORDER BY id",
        "SELECT x FROM n",
        "INSERT INTO n (id, y) VALUES (8, 80)",
        "UPDATE n SET y = 71 WHERE id = 7",
        "DELETE FROM n WHERE id = 7",
        "TRUNCATE TABLE n",
    ] {
        let got = observe(&form, stmt, true);
        assert_eq!(got, observe(&form, stmt, false), "{stmt}");
        // 列の無い `x` だけが拒否で、他は受理される。
        let accepted = !got.stmt.starts_with(char::is_numeric);
        assert_eq!(accepted, stmt != "SELECT x FROM n", "{stmt}: {got:?}");
        assert_eq!(
            got.after.first().is_some_and(|b| b == "1,5"),
            accepted,
            "{stmt}: {got:?}"
        );
    }
}

/// 拡張クエリ（Parse → Bind → Execute）の応答の簡約表示。`stacked` なら DDL を同じ Tx に積み、偽なら先に確定させる。
fn extended_after_ddl(form: &Form, stmt: &str, stacked: bool) -> String {
    let (core, _g) = new_core(&format!("sql4335-x-{}", form.name));
    let mut s = ddl_session();
    for q in form.setup {
        auto(&core, "alice", &mut s, q);
    }
    if !stacked {
        for q in form.ddl {
            auto(&core, "alice", &mut s, q);
        }
    }
    let mut t = core.new_session_transaction();
    tx(&core, "alice", &mut s, &mut t, "BEGIN").expect("begin");
    if stacked {
        for q in form.ddl {
            tx(&core, "alice", &mut s, &mut t, q).expect("ddl");
        }
    }
    let got = parse(&core, &s, &t, stmt)
        .and_then(|p| bind(&core, &s, &t, &p, &[]))
        .and_then(|portal| execute(&core, &mut s, &mut t, &portal));
    let _ = tx(&core, "alice", &mut s, &mut t, "ROLLBACK");
    brief(&got)
}

/// SCHEMA 配下の改名・`SET SCHEMA` と、同じ Tx の public の名前の取り直し。
const SCHEMA_MOVE_FORMS: &[Form] = &[
    Form {
        name: "set-schema-then-public-retake",
        setup: &[
            "CREATE SCHEMA s",
            "CREATE SCHEMA s2",
            "CREATE TABLE s.a (id INTEGER PRIMARY KEY)",
            BASE,
            BASE_ROW,
            NEW_N,
            NEW_N_ROW,
        ],
        ddl: &[
            "ALTER TABLE s.a SET SCHEMA s2",
            "DROP TABLE n",
            "CREATE VIEW n AS SELECT id, x FROM b",
        ],
        stmts: VIEW_STMTS,
        probes: &[PROBE_B],
    },
    Form {
        name: "schema-rename-then-public-retake",
        setup: &[
            "CREATE SCHEMA s",
            "CREATE TABLE s.a (id INTEGER PRIMARY KEY)",
            BASE,
            BASE_ROW,
            NEW_N,
            NEW_N_ROW,
        ],
        ddl: &[
            "ALTER TABLE s.a RENAME TO c",
            "DROP TABLE n",
            "CREATE VIEW n AS SELECT id, x FROM b",
        ],
        stmts: VIEW_STMTS,
        probes: &[PROBE_B],
    },
    Form {
        name: "schema-sequence-rename-then-public-retake",
        setup: &[
            "CREATE SCHEMA s",
            "CREATE SEQUENCE s.q",
            "CREATE SEQUENCE n START 40",
        ],
        ddl: &[
            "ALTER SEQUENCE s.q RENAME TO r",
            "DROP SEQUENCE n",
            NEW_N,
            NEW_N_ROW,
        ],
        stmts: &[
            "SELECT id, y FROM n ORDER BY id",
            "SELECT nextval('n')",
            "SELECT nextval('s.r')",
            "SELECT nextval('s.q')",
        ],
        probes: &[PROBE_N],
    },
];

#[test]
fn retakes_after_schema_moves_match_autocommit() {
    for form in SCHEMA_MOVE_FORMS {
        assert_matches_oracle(form);
    }
}
