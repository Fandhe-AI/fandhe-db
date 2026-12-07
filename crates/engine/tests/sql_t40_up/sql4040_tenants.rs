//! 他テナントの同名 SCHEMA・ロールの付与状態が、USAGE の DDL だけの Tx の拡張クエリの公告・結果・エラーに現れないことの固定
//! （Issue #4040。SQL-80・SQL-40 のポインタ）。

use std::sync::Arc;

use crate::sql4040_common::{ctx, ext_stages, member, owner, run, step_ok, world};

const STMTS: &[&str] = &[
    "SELECT a FROM s.t ORDER BY a",
    "INSERT INTO s.t (a) VALUES ('n')",
    "SELECT a FROM s.nosuch",
    "SELECT a FROM nosuch.t",
    "SELECT a FROM public.t ORDER BY a",
];

/// alice が自テナントに `ddls` を積んだ Tx で、各文を拡張クエリで流した表示。
fn alice_view(core: &engine::core::EngineCore, ddls: &[&str]) -> Vec<String> {
    let mut out = Vec::new();
    for sql in STMTS {
        let mut a = owner(0);
        let mut m = member(0);
        assert!(m.bind_resolution_tenant("alice"));
        let mut txn = core.new_session_transaction();
        step_ok(core, "alice", &mut a, &mut txn, "BEGIN");
        for d in ddls {
            step_ok(core, "alice", &mut a, &mut txn, d);
        }
        let prepared = core
            .parse_sql_prepared_with_declared_in_txn(&m, &txn, sql, &[])
            .map(Arc::new);
        let (cols, v) = ext_stages(core, "alice", &mut m, &mut txn, prepared, sql);
        out.push(format!("{cols} => {v}"));
        let _ = core.execute_sql_in_txn(&ctx("alice"), &mut a, &mut txn, "ROLLBACK");
    }
    out
}

/// bob・carol の同名 SCHEMA `s` とロール `rb` の付与状態を変えても、alice の観測は変わらない。
#[test]
fn other_tenants_usage_state_never_shows_in_alices_extended_queries() {
    let (core, _g) = world("sql4040-tenants", true);
    let cases: [&[&str]; 3] = [
        &[],
        &["GRANT USAGE ON SCHEMA s TO rb"],
        &[
            "GRANT USAGE ON SCHEMA s TO rb",
            "REVOKE USAGE ON SCHEMA s FROM rb",
        ],
    ];
    let before: Vec<Vec<String>> = cases.iter().map(|d| alice_view(&core, d)).collect();
    // bob は自テナントの `s` を付与・carol は付与後に取り消す（いずれも確定済み）。
    for (i, t) in ["bob", "carol"].iter().enumerate() {
        let mut o = owner(i + 1);
        run(&core, t, &mut o, "GRANT USAGE ON SCHEMA s TO rb");
        run(&core, t, &mut o, "GRANT USAGE ON SCHEMA s TO PUBLIC");
        if i == 1 {
            run(&core, t, &mut o, "REVOKE USAGE ON SCHEMA s FROM PUBLIC");
        }
    }
    let after: Vec<Vec<String>> = cases.iter().map(|d| alice_view(&core, d)).collect();
    assert_eq!(before, after);
    // 付与なし・取り消し後は alice 自身の状態どおりに拒否され、付与後は受理される。
    assert!(before[0][0].contains("42501"), "{before:?}");
    assert!(before[1][0].contains("rows"), "{before:?}");
    assert!(before[2][0].contains("42501"), "{before:?}");
}
