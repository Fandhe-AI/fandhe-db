//! DDL 済みの Tx で matview を道連れにする `CASCADE` 自体と、その後の生存側の参照の中断の固定（SQL-80 のポインタ、Issue #4235）。
//! 設計記録: `docs/design/explicit-transaction.md`「#4235 の実装記録」。
//!
//! 確認点の N 回目・poll の N 回目・既に過ぎた期限で中断し、`57014`・`Failed`・`ROLLBACK TO` での復帰・部分適用なし・再送一致・
//! 確定後が autocommit の基準の世界と一致することを 3 テナントで固定する。位置は回数で決めるため時間に依存せず、束ねてよい。

use crate::sql4197_common::*;
use crate::sql4235_common::*;

macro_rules! cascade {
    ($c:ident, $shape:expr) => {
        const $c: Target = Target {
            name: "cascade",
            shape: &$shape,
            prefix: &[],
            stmt: $shape.drop,
            mutates: true,
            first_value_min: None,
        };
    };
}

cascade!(C_VIEW_DIRECT, S_VIEW_DIRECT);
cascade!(C_VIEW_VIA_VIEW, S_VIEW_VIA_VIEW);
cascade!(C_TABLE, S_TABLE);

// 連鎖の DROP VIEW は確認点を持たず期限切れでも中断されない。確認点の追加は #3533 の受け皿。
// tracked: #3533
#[test]
fn drop_view_direct_cascade_cancel_sweep() {
    pin(&check(&C_VIEW_DIRECT), (0, 0));
}

// tracked: #3533
#[test]
fn drop_view_via_view_cascade_cancel_sweep() {
    pin(&check(&C_VIEW_VIA_VIEW), (0, 0));
}

#[test]
fn drop_table_cascade_cancel_sweep() {
    pin(&check(&C_TABLE), (94, 2));
}

macro_rules! after {
    ($c:ident, $shape:expr, $stmt:expr, $mutates:expr) => {
        const $c: Target = Target {
            name: "after",
            shape: &$shape,
            prefix: &[$shape.drop],
            stmt: $stmt,
            mutates: $mutates,
            first_value_min: None,
        };
    };
}

after!(A_SEL_MVU, S_TABLE, "SELECT id FROM mvu", false);
after!(
    A_INS_U,
    S_TABLE,
    "INSERT INTO u (id, body) VALUES (9, 'z')",
    true
);
after!(
    A_UPD_U,
    S_TABLE,
    "UPDATE u SET body = 'q' WHERE id = 7",
    true
);
after!(A_DEL_U, S_TABLE, "DELETE FROM u WHERE id = 8", true);
after!(A_EXPLAIN, S_TABLE, "EXPLAIN SELECT id FROM u", false);
after!(A_TRUNC_U, S_TABLE, "TRUNCATE u", true);
after!(
    A_VIEW_INS,
    S_VIEW_DIRECT,
    "INSERT INTO u (id, body) VALUES (9, 'z')",
    true
);

#[test]
fn surviving_references_after_cascade_cancel_sweep() {
    for (t, cal) in [
        (&A_SEL_MVU, (4, 1)),
        (&A_INS_U, (4, 1)),
        (&A_UPD_U, (7, 1)),
        (&A_DEL_U, (8, 1)),
        (&A_EXPLAIN, (2, 1)),
        (&A_TRUNC_U, (10, 2)),
        (&A_VIEW_INS, (5, 1)),
    ] {
        pin(&check(t), cal);
    }
}
