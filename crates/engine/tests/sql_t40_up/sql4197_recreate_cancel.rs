//! Tx 内で消した名前の作り直し（表・ビュー・SEQUENCE・消したビュー名の索引・SERIAL の自動名の取り直し）の DDL 自体の中断の固定
//! （SQL-80 のポインタ、Issue #4197）。設計記録: `docs/design/explicit-transaction.md`「#4197 の実装記録」。
//!
//! DROP と CREATE のそれぞれを確認点の N 回目・poll の N 回目・既に過ぎた期限で中断し、`57014`・`Failed`・`ROLLBACK TO` での復帰・
//! 部分適用なし・再送が中断なしの結果と一致すること・`ROLLBACK TO` で作り直し前へ戻ること・確定後が autocommit の基準の世界と
//! 一致することを 3 テナントで固定する。位置は回数で決めるため時間・sleep に依存せず、束ねてよい。

use crate::sql4197_common::*;

macro_rules! targets {
    ($drop:ident, $create:ident, $shape:expr, $first:expr) => {
        const $drop: Target = Target {
            name: "drop",
            shape: &$shape,
            prefix: &[],
            stmt: $shape.drop,
            mutates: true,
            first_value_min: None,
        };
        const $create: Target = Target {
            name: "create",
            shape: &$shape,
            prefix: &[$shape.drop],
            stmt: $shape.create,
            mutates: true,
            first_value_min: $first,
        };
    };
}

targets!(TABLE_DROP, TABLE_CREATE, TABLE, None);
targets!(VIEW_DROP, VIEW_CREATE, VIEW, None);
targets!(INDEX_DROP, INDEX_CREATE, INDEX, None);
targets!(SEQ_DROP, SEQ_CREATE, SEQUENCE, Some(100));
targets!(SERIAL_DROP, SERIAL_CREATE, SERIAL, None);

#[test]
fn dropped_table_drop_cancel_sweep() {
    pin(&check(&TABLE_DROP), (82, 2));
}

#[test]
fn recreated_table_create_cancel_sweep() {
    pin(&check(&TABLE_CREATE), (0, 0));
}

#[test]
fn dropped_view_drop_cancel_sweep() {
    pin(&check(&VIEW_DROP), (0, 0));
}

#[test]
fn recreated_view_create_cancel_sweep() {
    pin(&check(&VIEW_CREATE), (0, 0));
}

#[test]
fn index_on_dropped_view_name_drop_cancel_sweep() {
    pin(&check(&INDEX_DROP), (0, 0));
}

#[test]
fn index_on_dropped_view_name_create_cancel_sweep() {
    pin(&check(&INDEX_CREATE), (0, 0));
}

#[test]
fn dropped_sequence_drop_cancel_sweep() {
    pin(&check(&SEQ_DROP), (4, 2));
}

#[test]
fn recreated_sequence_create_cancel_sweep() {
    pin(&check(&SEQ_CREATE), (0, 0));
}

#[test]
fn serial_retake_drop_cancel_sweep() {
    pin(&check(&SERIAL_DROP), (0, 0));
}

#[test]
fn serial_retake_create_cancel_sweep() {
    pin(&check(&SERIAL_CREATE), (5, 1));
}
