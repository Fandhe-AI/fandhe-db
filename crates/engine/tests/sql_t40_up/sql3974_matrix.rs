//! DDL を積んだ Tx の単純形ビューへの `INSERT`・`UPDATE`・`DELETE`（簡易クエリ・拡張クエリ・暗黙 Tx。拡張クエリは Issue #3975）の表駆動の結合テスト
//! （SQL-80・TABLE-43 のポインタ、Issue #3974。設計記録: `docs/design/explicit-transaction.md` の「#3974 の実装記録」）。
//!
//! 各ケースは世界 B（同じ DDL を先に確定させた世界の Tx。オラクル）と世界 A（DDL を同じ Tx に積んだ世界）で同じ文を流し、
//! 結果・コマンドタグ・SQLSTATE・Tx の状態・書き込み後の読みの一致を比べる。あわせて絶対値も固定する。

use crate::sql3743_common::Entry;
use crate::sql3769_common::pair;
use crate::sql3974_common::run_pair;

const ADD_COLUMN: [&str; 2] = [
    "ALTER TABLE u ADD COLUMN extra TEXT",
    "CREATE VIEW nv AS SELECT id, body, extra FROM u",
];
const ADD_DEFAULT: [&str; 2] = [
    "ALTER TABLE u ADD COLUMN d TEXT DEFAULT 'z'",
    "CREATE VIEW nd AS SELECT id, body, d FROM u",
];
const CHECK_OPTION: [&str; 1] =
    ["CREATE VIEW wco AS SELECT id, body FROM u WHERE id > 1 WITH CHECK OPTION"];
const OTHER_TABLE: [&str; 1] = ["CREATE TABLE z (id BIGINT PRIMARY KEY)"];
const DROP_TABLE: [&str; 1] = ["DROP TABLE w"];
const NEW_INDEX: [&str; 1] = ["CREATE INDEX u_body ON u (body)"];

/// `(DDL 群, 文)`。共通の文は別表。
const PLAIN: [&str; 9] = [
    "INSERT INTO vw (id, body) VALUES (10, 'n')",
    "INSERT INTO vw (id, body) VALUES (10, 'n') RETURNING id, body",
    "UPDATE vw SET body = 'x' WHERE id = 1",
    "UPDATE vw SET body = 'x' WHERE id > 1 RETURNING id, body",
    "DELETE FROM vw WHERE id = 2",
    "DELETE FROM vc WHERE id = 3 RETURNING id",
    "INSERT INTO vv (id, body) VALUES (10, 'n')",
    "INSERT INTO mv (id, body) VALUES (10, 'n')",
    "INSERT INTO vw (id, body) VALUES (1, 'dup')",
];

const READS: [&str; 1] = ["SELECT id, body FROM u ORDER BY id"];

fn check(label: &str, ddls: &[&'static str], stmts: &[&str]) {
    for (i, stmt) in stmts.iter().enumerate() {
        let (a, b) = run_pair(
            &format!("{label}-{i}"),
            ddls,
            &[stmt, "SELECT id, body FROM vw ORDER BY id", "COMMIT"],
            &READS,
        );
        assert_eq!(a, b, "{ddls:?} / {stmt}");
    }
    for stmt in stmts {
        let p = pair(&format!("{label}-e"), ddls);
        for entry in [Entry::Simple, Entry::Ext, Entry::Implicit] {
            assert_eq!(
                p.observe_a(entry, stmt),
                p.observe_b(entry, stmt),
                "{entry:?} / {stmt}"
            );
        }
    }
}

#[test]
fn plain_forms_match_the_oracle_after_each_ddl() {
    check("m3974-col", &ADD_COLUMN, &PLAIN);
    check("m3974-def", &ADD_DEFAULT, &PLAIN);
    check("m3974-tbl", &OTHER_TABLE, &PLAIN);
    check("m3974-drop", &DROP_TABLE, &PLAIN);
    check("m3974-idx", &NEW_INDEX, &PLAIN);
}

#[test]
fn view_created_in_the_same_tx_and_new_columns_match_the_oracle() {
    check(
        "m3974-nv",
        &ADD_COLUMN,
        &[
            "INSERT INTO nv (id, body, extra) VALUES (10, 'n', 'e') RETURNING id, extra",
            "UPDATE nv SET extra = 'q' WHERE id = 1 RETURNING extra",
            "DELETE FROM nv WHERE extra IS NULL AND id = 3",
        ],
    );
    check(
        "m3974-nd",
        &ADD_DEFAULT,
        &[
            "INSERT INTO nd (id, body) VALUES (10, 'n') RETURNING d",
            "UPDATE nd SET d = 'q' WHERE id = 1",
        ],
    );
}

#[test]
fn check_option_violations_match_the_oracle() {
    check(
        "m3974-wco",
        &CHECK_OPTION,
        &[
            "INSERT INTO wco (id, body) VALUES (10, 'n')",
            "INSERT INTO wco (id, body) VALUES (1, 'n')",
            "UPDATE wco SET id = 1 WHERE id = 2",
            "UPDATE wco SET body = 'x' WHERE id = 2",
        ],
    );
}

#[test]
fn absolute_values_are_fixed() {
    let (a, b) = run_pair(
        "m3974-abs",
        &ADD_COLUMN,
        &[
            "INSERT INTO nv (id, body, extra) VALUES (10, 'n', 'e') RETURNING id, extra",
            "UPDATE vw SET body = 'x' WHERE id > 1",
            "DELETE FROM vc WHERE id = 3",
            "INSERT INTO vw (id, body) VALUES (1, 'dup')",
        ],
        &READS,
    );
    assert_eq!(a, b);
    assert_eq!(
        a,
        [
            "RETURNING Insert 1 [10,e] [InTransaction]",
            "UPDATE 3 [InTransaction]",
            "DELETE 1 [InTransaction]",
            "23505: unique constraint violation [Failed]",
            "ROWS [1,a;2,b;3,c]",
        ]
    );
}
