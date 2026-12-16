//! `INSERT ... SELECT` の内側のルーチン集合返却関数は、DDL なしの Tx・DDL を先に確定させた世界・DDL 済みの Tx の
//! どれでも同じ応答で拒否する（Issue #4334。SQL-80 のポインタ。受理は #3534 の範囲）。

use crate::sql3737_txn_update_delete_triggers::{auto, ddl_session, ddl_session_for};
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
        if plain != committed || plain != stacked || !plain.starts_with("42601") {
            bad.push(format!("{q}: {plain} / {committed} / {stacked}"));
        }
    }
    assert!(bad.is_empty(), "{bad:#?}");
}

/// 他テナントの同名ルーチンの有無は、alice の応答を変えない（DDL 済みの Tx も同じ）。
/// bob が同名のルーチン（組み込みの `generate_series` と `f`）を持つ世界と持たない世界で、alice の応答を比べる。
#[test]
fn other_tenants_routines_do_not_change_the_response() {
    let qs = [
        "INSERT INTO dst SELECT 1, g FROM generate_series(1, 2) AS g",
        "INSERT INTO dst SELECT 1, g FROM f(1, 2) AS g",
    ];
    let w = Worlds::new("sql4334-srf-t", SETUP, DDL);
    let without_oracle = w.oracle_run(&mut ddl_session(), &qs);
    let without_stacked = w.stacked_run(&mut ddl_session(), DDL, &qs);
    assert_eq!(without_oracle, without_stacked);
    assert!(without_oracle[0].starts_with("ok"), "{without_oracle:?}");
    for core in [&w.oracle, &w.stacked] {
        let mut sb = ddl_session_for("bob");
        for q in [
            "CREATE FUNCTION generate_series(lo int, hi int) RETURNS SETOF int LANGUAGE sql AS $$ SELECT 5 $$",
            "CREATE FUNCTION f(lo int, hi int) RETURNS SETOF int LANGUAGE sql AS $$ SELECT 7 $$",
        ] {
            auto(core, "bob", &mut sb, q);
        }
    }
    let with_oracle = w.oracle_run(&mut ddl_session(), &qs);
    let with_stacked = w.stacked_run(&mut ddl_session(), DDL, &qs);
    assert_eq!(with_oracle, without_oracle);
    assert_eq!(with_stacked, without_stacked);
}
