//! Tx 内で消した名前を作り直した後の、参照文の中断の固定（SQL-80 のポインタ、Issue #4197）。
//! 設計記録: `docs/design/explicit-transaction.md`「#4197 の実装記録」。掃引の部品は `sql4197_common.rs`。
//!
//! 作り直しは中断の外で通し、その後の 1 文を確認点の N 回目・poll の N 回目・既に過ぎた期限で中断して、
//! `57014`・`Failed`・`ROLLBACK TO` での復帰・作り直しが残ること・再送の一致・確定後が基準の世界と一致することを固定する。
//! 位置は回数で決めるため時間・sleep に依存せず、束ねてよい。

use crate::sql4197_common::*;

const T_PREFIX: &[&str] = &[
    "DROP TABLE t",
    "CREATE TABLE t (id BIGINT PRIMARY KEY, w TEXT DEFAULT 'd', embedding VECTOR(2) NOT NULL, \
     CHECK (id > 0), UNIQUE (w))",
    "INSERT INTO t (id, w, embedding) VALUES (1, 'a', '[1.0, 0.0]') USING OPERATION_ID 'p1'",
    "INSERT INTO t (id, w, embedding) VALUES (2, 'b', '[0.0, 1.0]') USING OPERATION_ID 'p2'",
];

const fn table(name: &'static str, stmt: &'static str, mutates: bool) -> Target {
    Target {
        name,
        shape: &TABLE,
        prefix: T_PREFIX,
        stmt,
        mutates,
        first_value_min: None,
    }
}

#[test]
fn recreated_table_select_cancel_sweep() {
    pin(
        &check(&table("select", "SELECT id, w FROM t ORDER BY id", false)),
        (4, 1),
    );
}

#[test]
fn recreated_table_index_select_cancel_sweep() {
    pin(
        &check(&table("index", "SELECT id FROM t WHERE w = 'a'", false)),
        (2, 1),
    );
}

#[test]
fn recreated_table_knn_cancel_sweep() {
    // 検索の前後の 2 点は、間引かずに確かめる（poll も数える）。
    pin(
        &check(&table(
            "knn",
            "SELECT id FROM t ORDER BY embedding <#> '[1.0, 0.0]' LIMIT 3",
            false,
        )),
        (4, 3),
    );
}

#[test]
fn recreated_table_explain_cancel_sweep() {
    pin(
        &check(&table(
            "explain",
            "EXPLAIN SELECT id FROM t WHERE w = 'a'",
            false,
        )),
        (0, 0),
    );
}

#[test]
fn recreated_table_insert_cancel_sweep() {
    pin(
        &check(&table(
            "insert",
            "INSERT INTO t (id, w, embedding) VALUES (4, 'q', '[2.0, 2.0]') USING OPERATION_ID 'r1'",
            true,
        )),
        (2, 1),
    );
}

#[test]
fn recreated_table_insert_select_cancel_sweep() {
    pin(
        &check(&table(
            "insert-select",
            "INSERT INTO t (id, w, embedding) SELECT id + 10, 'c' || w, embedding FROM t WHERE id = 1 \
             USING OPERATION_ID 'r2'",
            true,
        )),
        (3, 1),
    );
}

#[test]
fn recreated_table_update_cancel_sweep() {
    pin(
        &check(&table("update", "UPDATE t SET w = 'u' WHERE id = 1", true)),
        (6, 1),
    );
}

#[test]
fn recreated_table_delete_cancel_sweep() {
    pin(
        &check(&table("delete", "DELETE FROM t WHERE id = 2", true)),
        (6, 1),
    );
}

#[test]
fn recreated_table_truncate_cancel_sweep() {
    // 一意キーの索引の消去で、消すキーごとに確認する（2 行 ×（主キーと `UNIQUE (w)` の正引き 2 + 逆引き 1）+ マーカー 1 の 7 件）。
    pin(&check(&table("truncate", "TRUNCATE t", true)), (15, 2));
}

#[test]
fn recreated_view_select_cancel_sweep() {
    pin(
        &check(&Target {
            name: "select",
            shape: &VIEW,
            prefix: &[
                "DROP VIEW vw",
                "CREATE VIEW vw AS SELECT id FROM b WHERE id > 1",
            ],
            stmt: "SELECT id FROM vw ORDER BY id",
            mutates: false,
            first_value_min: None,
        }),
        (6, 1),
    );
}

#[test]
fn recreated_sequence_insert_cancel_sweep() {
    pin(
        &check(&Target {
            name: "insert",
            shape: &SEQUENCE,
            prefix: &["DROP SEQUENCE sq", "CREATE SEQUENCE sq START 100"],
            stmt: "INSERT INTO p (id, n) VALUES (1, nextval('sq')) USING OPERATION_ID 'q1'",
            mutates: true,
            first_value_min: Some(100),
        }),
        (4, 1),
    );
}

const INDEX_PREFIX: &[&str] = &["DROP VIEW vw", "CREATE INDEX vw ON b (x)"];

#[test]
fn index_on_dropped_view_name_select_cancel_sweep() {
    pin(
        &check(&Target {
            name: "select",
            shape: &INDEX,
            prefix: INDEX_PREFIX,
            stmt: "SELECT id FROM b WHERE x = 5",
            mutates: false,
            first_value_min: None,
        }),
        (4, 1),
    );
}

#[test]
fn index_on_dropped_view_name_insert_cancel_sweep() {
    pin(
        &check(&Target {
            name: "insert",
            shape: &INDEX,
            prefix: INDEX_PREFIX,
            stmt: "INSERT INTO b (id, x) VALUES (50, 1) USING OPERATION_ID 'r1'",
            mutates: true,
            first_value_min: None,
        }),
        (2, 1),
    );
}
