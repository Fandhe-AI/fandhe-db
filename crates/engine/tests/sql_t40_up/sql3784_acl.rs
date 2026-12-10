//! 作り直した表の権限判定が旧オブジェクトの ACL を引き継がないこと（SQL-80 のポインタ、Issue #3784）。
//! 所有者（運用者権限つきの束縛ロール）が DDL を積み、ACL の対象 `rb`（ID 2）が同じ Tx で後続文を流す。

use crate::sql3782_common::{acl_session, owner_session, Worlds};

const SETUP: &[&str] = &[
    "CREATE ROLE ra",
    "CREATE ROLE rb",
    "CREATE TABLE t (id INTEGER PRIMARY KEY, v INTEGER)",
    "INSERT INTO t (id, v) VALUES (1, 10)",
    "GRANT SELECT, INSERT ON t TO rb",
];
const RECREATE: [&str; 2] = [
    "DROP TABLE t",
    "CREATE TABLE t (id INTEGER PRIMARY KEY, v INTEGER)",
];

/// 旧表への付与は新しい表へ効かず、基準の世界と同じ応答になる（P0）。
#[test]
fn old_grants_do_not_reach_the_recreated_table() {
    let w = Worlds::new("sql3784-acl", SETUP, &RECREATE);
    for q in [
        "SELECT id FROM t",
        "INSERT INTO t (id, v) VALUES (2, 2)",
        "UPDATE t SET v = 1",
        "DELETE FROM t",
        "TRUNCATE t",
    ] {
        let oracle = w.oracle_run(&mut acl_session(), &[q]).remove(0);
        let stacked = w
            .stacked_split(&mut owner_session(), &mut acl_session(), &RECREATE, &[q])
            .remove(0);
        assert_eq!(oracle, stacked, "{q}");
        assert!(stacked.starts_with("42501"), "{q}: {stacked}");
    }
}

/// 所有者は作り直した表を読み書きできる。
#[test]
fn owner_keeps_working_after_recreate() {
    let w = Worlds::new("sql3784-acl-owner", SETUP, &RECREATE);
    let q = "INSERT INTO t (id, v) VALUES (2, 2)";
    let oracle = w.oracle_run(&mut owner_session(), &[q]).remove(0);
    let stacked = w
        .stacked_split(&mut owner_session(), &mut owner_session(), &RECREATE, &[q])
        .remove(0);
    assert_eq!(oracle, stacked);
    assert_eq!(stacked, "ok INSERT 1");
}
