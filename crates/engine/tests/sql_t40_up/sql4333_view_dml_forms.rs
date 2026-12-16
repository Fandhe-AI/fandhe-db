//! DDL を積んだ明示 Tx で、データ変更 CTE の主クエリがビューを読む形と `MERGE` の部分クエリ元の内側がビューの形を
//! 受理することの固定（Issue #4333。SQL-80・SQL-63 のポインタ。設計記録: `docs/design/explicit-transaction.md`）。
//!
//! 基準（オラクル）は「同じ DDL を autocommit で先に確定させた世界の、DDL を積んでいない Tx」。

use crate::sql3743_common::{operator, Entry};
use crate::sql3974_common::run_pair_with;
use crate::sql4048_common::DDL;
use crate::sql4332_txn_explain_view_forms::{is_error, observe_pair};

/// 主クエリがビューを読むデータ変更 CTE（`{V}` は `u` の上のビュー）。
const DM_CTE: &[(&str, &str)] = &[
    (
        "delete-main-view",
        "WITH d AS (DELETE FROM t WHERE id >= 1 AND id <= 1) SELECT id, body FROM {V} ORDER BY id LIMIT 10",
    ),
    (
        "insert-main-view",
        "WITH d AS (INSERT INTO t (id, n, body) VALUES (900, 1, 'x') RETURNING id) SELECT id, body FROM {V} ORDER BY id LIMIT 10",
    ),
    (
        "update-main-view",
        "WITH d AS (UPDATE t SET n = n + 1 WHERE id >= 1 AND id <= 2) SELECT id, body FROM {V} ORDER BY id LIMIT 10",
    ),
];

#[test]
fn dm_cte_main_over_view_matches_the_oracle() {
    let mut bad = Vec::new();
    for (di, ddl) in [DDL, "CREATE TABLE side (k INTEGER)"].iter().enumerate() {
        for (name, body) in DM_CTE {
            let sql = body.replace("{V}", "vw");
            for entry in [Entry::Simple, Entry::Ext] {
                let (a, b) = observe_pair(
                    &format!("s4333-dm-{di}-{name}-{entry:?}"),
                    ddl,
                    false,
                    entry,
                    &sql,
                    true,
                );
                if a != b || is_error(&a) {
                    bad.push(format!("{ddl} / {name} {entry:?}\n  A={a}\n  B={b}"));
                }
            }
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
    let _ = operator;
}

const IO_SETUP: [&str; 6] = [
    "CREATE SCHEMA s",
    "CREATE TABLE s.t (id BIGINT PRIMARY KEY, body TEXT)",
    "CREATE TABLE lg (id BIGINT, body TEXT)",
    "CREATE FUNCTION f_io() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO lg (id, body) VALUES (NEW.id, NEW.body); RETURN NEW; END $$",
    "CREATE VIEW s.v AS SELECT id, body FROM s.t",
    "CREATE TRIGGER g_i INSTEAD OF INSERT ON s.v FOR EACH ROW EXECUTE FUNCTION f_io()",
];

/// DDL を積んだ Tx の INSTEAD OF は、トリガ本体の書き込み（ログ表）までオラクルと一致し、基表には書かない。
#[test]
fn instead_of_fires_and_matches_the_oracle() {
    let (a, b) = run_pair_with(
        "s4333-io-fire",
        &IO_SETUP,
        &["ALTER TABLE u ADD COLUMN extra TEXT"],
        &["INSERT INTO s.v (id, body) VALUES (1, 'a')", "COMMIT"],
        &["SELECT id, body FROM lg", "SELECT id FROM s.t"],
    );
    assert_eq!(a, b);
    assert!(!a[0].contains("[Failed]"), "{a:?}");
    assert_eq!(a[2], "ROWS [1,a]", "{a:?}");
    assert_eq!(a[3], "ROWS []", "{a:?}");
}
