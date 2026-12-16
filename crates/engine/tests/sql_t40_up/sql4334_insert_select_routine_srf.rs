//! `INSERT ... SELECT` の内側のルーチン集合返却関数は、DDL なしの Tx・DDL を先に確定させた世界・DDL 済みの Tx の
//! どれでも同じ応答で拒否する（Issue #4334。SQL-80 のポインタ。受理は #3534 の範囲）。

use crate::sql3737_txn_update_delete_triggers::ddl_session;
use crate::sql3782_common::Worlds;

const SETUP: &[&str] = &[
    "CREATE TABLE dst (a BIGINT, b INTEGER)",
    "CREATE FUNCTION f(lo int, hi int) RETURNS SETOF int LANGUAGE sql AS $$ SELECT 5 $$",
];

const DDL: &[&str] = &["CREATE SEQUENCE zz"];

/// 3 つの世界（DDL なしの Tx・DDL を確定させた世界の Tx・DDL 済みの Tx）で同じ応答になり、名前を含まない。
#[test]
fn routine_set_returning_function_is_rejected_the_same_in_every_world() {
    let forms = [
        "INSERT INTO dst SELECT 1, g FROM f(1, 2) AS g",
        "INSERT INTO dst (a, b) SELECT 1, g FROM f(1, 2) AS g",
    ];
    let w = Worlds::new("sql4334-srf", SETUP, DDL);
    let mut bad = Vec::new();
    for q in forms {
        let plain = w.stacked_run(&mut ddl_session(), &[], &[q]).remove(0);
        let committed = w.oracle_run(&mut ddl_session(), &[q]).remove(0);
        let stacked = w.stacked_run(&mut ddl_session(), DDL, &[q]).remove(0);
        eprintln!("SRF {q} => {plain} | {committed} | {stacked}");
        if plain != committed || plain != stacked || !plain.starts_with("42601") {
            bad.push(format!("{q}: {plain} / {committed} / {stacked}"));
        }
    }
    assert!(bad.is_empty(), "{bad:#?}");
}

/// 他テナントの同名ルーチンの有無は、alice の応答を変えない（DDL 済みの Tx も同じ）。
#[test]
fn other_tenants_routines_do_not_change_the_response() {
    let q = "INSERT INTO dst SELECT 1, g FROM generate_series(1, 2) AS g";
    let w = Worlds::new("sql4334-srf-t", SETUP, DDL);
    let committed = w.oracle_run(&mut ddl_session(), &[q]).remove(0);
    let stacked = w.stacked_run(&mut ddl_session(), DDL, &[q]).remove(0);
    assert_eq!(committed, stacked);
    assert!(committed.starts_with("ok"), "{committed}");
}
