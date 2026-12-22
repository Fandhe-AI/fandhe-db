//! `removed` の残形（SCHEMA 配下を除く）の後の参照の受理（SQL-80・SQL-52・TABLE-41 のポインタ、Issue #4335。設計記録:
//! `docs/design/explicit-transaction.md`「#4335 の実装記録」）。各文を「同じ DDL を autocommit で確定させた世界」と
//! 比べ（結果・SQLSTATE・COMMIT 後の状態）、旧定義を見ないことは絶対値でも固定する。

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
