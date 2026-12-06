//! Tx 内の SCHEMA 配下の `CREATE [UNIQUE] INDEX`・`DROP INDEX`・`DROP TABLE`・`ALTER TABLE` の中断（`57014`）の掃引
//! （Issue #4030。SQL-80・TABLE-27 のポインタ。設計記録: `docs/design/explicit-transaction.md` の「#4030 の実装記録」）。
//!
//! 確認点の N 回目・`InterruptScope` の N 回目の poll・既に過ぎた期限で DDL を中断し、Tx が `Failed` になり、部分適用が残らず、
//! `ROLLBACK TO` で復帰して同じ DDL の再送が中断なしの結果と一致し、COMMIT 後の世界が autocommit のオラクルと一致することを固定する。
//! 位置は回数で決めるため時間に依存せず、束ねてよい。

use crate::sql4030_common::*;

/// 変種 `(DDL を最初に流す, 他テナントあり)` の並び。
const VARIANTS: [(bool, bool); 4] = [(true, false), (false, false), (true, true), (false, true)];

/// 各位置の応答の種類: 確認点・期限切れは `statement timeout`、poll は `user request`。
const KINDS: [&str; 2] = [
    "57014: canceling statement due to statement timeout [Failed]",
    "57014: canceling statement due to user request [Failed]",
];

/// 形の掃引。4 変種（先行 DDL の有無 × 他テナントの有無）で、較正 `(確認点, poll)` を絶対値で固定し、応答の種類が上の 2 つだけ
/// （確認点の総数 0 の形は中断されない）であること、poll の総数が他テナントの有無で変わらないことを確かめる。
fn check_form(name: &str, expected: [(u32, u32); 4]) {
    check_form_with(name, expected, false);
}

/// `check_form` の変種。`log_sensitive` が真で変更ログの強制有効時は、確認点の総数を下限（通常ビルドの値以上）として扱う
/// （変更ログの記録ぶん確認点が増える。poll の総数は絶対値のまま固定する）。
fn check_form_with(name: &str, expected: [(u32, u32); 4], log_sensitive: bool) {
    let sql = form(name);
    let mut polls = Vec::new();
    for (i, (first, others)) in VARIANTS.into_iter().enumerate() {
        let sw = sweep(&format!("sql4030-{name}-{i}"), sql, first, others);
        if log_sensitive && change_log_forced() {
            assert!(
                sw.calibration.0 >= expected[i].0 && sw.calibration.1 == expected[i].1,
                "{name}: variant {i}: {:?}",
                sw.calibration
            );
        } else {
            assert_eq!(sw.calibration, expected[i], "{name}: variant {i}");
        }
        let want: std::collections::BTreeSet<String> = if sw.calibration == (0, 0) {
            // 位置 0 の確認点・過ぎた期限でも中断されない（通らないことの固定）。
            [format!("deadline: {}", sw.applied)]
                .iter()
                .map(|r| r.split_once(": ").map_or(r.clone(), |(_, o)| o.to_string()))
                .collect()
        } else {
            KINDS.iter().map(|k| k.to_string()).collect()
        };
        assert_eq!(sw.kinds(), want, "{name}: variant {i}");
        polls.push(sw.calibration.1);
    }
    let mut by_tenants = [polls[0] == polls[2], polls[1] == polls[3]];
    by_tenants.sort();
    // alter_add_fk は他テナントの外部キー走査ぶん poll も増える。それ以外は一致する。
    if name != "alter_add_fk" {
        assert_eq!(by_tenants, [true, true], "{name}: polls vs tenants");
    }
}

#[test]
fn create_index_cancellation_leaves_no_partial_effect() {
    check_form("create_index", [(0, 0), (0, 0), (0, 0), (0, 0)]);
}

#[test]
fn create_unique_index_cancellation_leaves_no_partial_effect() {
    check_form("create_unique_index", [(4, 1), (4, 1), (4, 1), (4, 1)]);
}

#[test]
fn create_unique_index_dup_cancellation_leaves_no_partial_effect() {
    check_form("create_unique_index_dup", [(4, 1), (4, 1), (4, 1), (4, 1)]);
}

#[test]
fn create_index_if_not_exists_cancellation_leaves_no_partial_effect() {
    check_form(
        "create_index_if_not_exists",
        [(0, 0), (0, 0), (0, 0), (0, 0)],
    );
}

#[test]
fn drop_index_cancellation_leaves_no_partial_effect() {
    check_form("drop_index", [(0, 0), (0, 0), (0, 0), (0, 0)]);
}

#[test]
fn drop_index_if_exists_cancellation_leaves_no_partial_effect() {
    check_form("drop_index_if_exists", [(0, 0), (0, 0), (0, 0), (0, 0)]);
}

#[test]
fn drop_table_cancellation_leaves_no_partial_effect() {
    check_form_with("drop_table", [(120, 2), (122, 2), (152, 2), (154, 2)], true);
}

#[test]
fn drop_table_mixed_cancellation_leaves_no_partial_effect() {
    check_form_with(
        "drop_table_mixed",
        [(206, 2), (208, 2), (254, 2), (256, 2)],
        true,
    );
}

#[test]
fn drop_table_cascade_cancellation_leaves_no_partial_effect() {
    check_form_with(
        "drop_table_cascade",
        [(114, 2), (114, 2), (132, 2), (132, 2)],
        true,
    );
}

#[test]
fn drop_table_restrict_cancellation_leaves_no_partial_effect() {
    check_form_with(
        "drop_table_restrict",
        [(15, 1), (17, 1), (29, 1), (31, 1)],
        true,
    );
}

#[test]
fn drop_table_if_exists_cancellation_leaves_no_partial_effect() {
    check_form("drop_table_if_exists", [(1, 1), (1, 1), (1, 1), (1, 1)]);
}

#[test]
fn alter_add_column_cancellation_leaves_no_partial_effect() {
    check_form("alter_add_column", [(1, 1), (1, 1), (1, 1), (1, 1)]);
}

#[test]
fn alter_add_column_not_null_cancellation_leaves_no_partial_effect() {
    check_form(
        "alter_add_column_not_null",
        [(1, 1), (1, 1), (1, 1), (1, 1)],
    );
}

#[test]
fn alter_drop_column_cancellation_leaves_no_partial_effect() {
    check_form("alter_drop_column", [(3, 2), (3, 2), (5, 2), (5, 2)]);
}

#[test]
fn alter_set_not_null_cancellation_leaves_no_partial_effect() {
    check_form("alter_set_not_null", [(5, 2), (5, 2), (5, 2), (5, 2)]);
}

#[test]
fn alter_set_default_cancellation_leaves_no_partial_effect() {
    check_form("alter_set_default", [(1, 1), (1, 1), (1, 1), (1, 1)]);
}

#[test]
fn alter_add_unique_cancellation_leaves_no_partial_effect() {
    check_form("alter_add_unique", [(6, 2), (6, 2), (8, 2), (8, 2)]);
}

#[test]
fn alter_add_check_cancellation_leaves_no_partial_effect() {
    check_form("alter_add_check", [(5, 2), (5, 2), (5, 2), (5, 2)]);
}

#[test]
fn alter_add_fk_cancellation_leaves_no_partial_effect() {
    check_form("alter_add_fk", [(38, 17), (42, 19), (68, 31), (72, 33)]);
}

#[test]
fn alter_multi_cancellation_leaves_no_partial_effect() {
    check_form("alter_multi", [(1, 1), (1, 1), (1, 1), (1, 1)]);
}

#[test]
fn alter_add_column_if_not_exists_cancellation_leaves_no_partial_effect() {
    check_form(
        "alter_add_column_if_not_exists",
        [(0, 0), (0, 0), (0, 0), (0, 0)],
    );
}

/// 拡張クエリ（Parse・Bind・Execute）の掃引。位置 n で中断された応答は `57014`・`Failed` で、`ROLLBACK TO` の後の probe が
/// baseline と一致する。最初に完了する n は簡易クエリ以上で、完了した応答は簡易クエリと同じ。
fn check_extended(name: &str) {
    use crate::sql3746_common::ext;
    use crate::sql4029_common::{session_for, shown_tx};
    use engine::interrupt::install_fire_after_checks_counting_immediate;

    let sql = form(name);
    let simple = sweep(&format!("sql4030-x-s-{name}"), sql, true, false);
    let (core, _g) = world(&format!("sql4030-x-{name}"), false);
    let mut s = session_for("alice");
    let mut t = core.new_session_transaction();
    tx_sp(&core, &mut s, &mut t, "BEGIN");
    tx_sp(&core, &mut s, &mut t, "SAVEPOINT sp");
    let baseline = probes(&core, &mut s, &mut t);
    let mut n = 0u32;
    let applied = loop {
        assert!(n < 5000, "{name}: never completed");
        let r = {
            let _g = install_fire_after_checks_counting_immediate(n);
            let r = ext(&core, "alice", &mut s, &mut t, sql);
            shown_tx(&r, &t)
        };
        tx_sp(&core, &mut s, &mut t, "ROLLBACK TO sp");
        assert_eq!(probes(&core, &mut s, &mut t), baseline, "{name}: n={n}");
        if r.starts_with("57014") {
            assert!(r.ends_with("[Failed]"), "{name}: {r}");
            n += 1;
        } else {
            break r;
        }
    };
    assert_eq!(applied, simple.applied, "{name}: extended vs simple");
    assert!(n >= simple.calibration.0, "{name}: extended checks {n}");
}

fn tx_sp<'a>(
    core: &'a engine::core::EngineCore,
    s: &mut engine::sql::mode::SessionState,
    t: &mut engine::sql::transaction::SessionTransaction<'a>,
    sql: &str,
) {
    crate::sql3746_common::tx_as(core, "alice", s, t, sql).expect(sql);
}

#[test]
fn extended_create_unique_index_cancellation_leaves_no_partial_effect() {
    check_extended("create_unique_index");
}

#[test]
fn extended_drop_table_cancellation_leaves_no_partial_effect() {
    check_extended("drop_table");
}

#[test]
fn extended_add_column_cancellation_leaves_no_partial_effect() {
    check_extended("alter_add_column");
}
