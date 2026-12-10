//! `RENAME COLUMN` を積んだ Tx の未確定の間・巻き戻し後・確定後に、他テナントの応答が alice の改名の
//! 状態だけで変わること（SQL-80 のポインタ、Issue #4236）。表の定義は全テナント共有で、行はテナントごと。

use engine::core::EngineCore;

use crate::sql3737_txn_update_delete_triggers::{
    auto, auto_rows, ddl_session, ddl_session_for, new_core, tx,
};
use crate::sql3782_common::{step_ok, tag};
use crate::temp_db::CleanupGuard;

const RENAME: &str = "ALTER TABLE t RENAME COLUMN a TO b";
const TENANTS: [&str; 3] = ["alice", "bob", "carol"];

/// テナントごとに一意な行の識別値（行の取り違えを検知する）。
fn marker(i: usize) -> usize {
    (i + 1) * 10
}

fn world(label: &str) -> (EngineCore, CleanupGuard) {
    let (core, g) = new_core(label);
    let mut s = ddl_session();
    auto(
        &core,
        "alice",
        &mut s,
        "CREATE TABLE t (id INTEGER PRIMARY KEY, a INTEGER)",
    );
    for (i, t) in TENANTS.iter().enumerate() {
        let mut o = ddl_session_for(t);
        let q = format!("INSERT INTO t (id, a) VALUES (1, {})", marker(i));
        auto(&core, t, &mut o, &q);
    }
    (core, g)
}

fn reads(core: &EngineCore) -> Vec<String> {
    TENANTS
        .iter()
        .flat_map(|t| {
            ["SELECT a FROM t", "SELECT b FROM t"]
                .map(|q| format!("{t} {q}: {}", auto_rows(core, t, q)))
        })
        .collect()
}

/// 未確定の間と ROLLBACK の後は他テナントの応答が変わらず、COMMIT の後は全員が新しい列名を読む。
#[test]
fn uncommitted_rename_is_invisible_and_commit_publishes_it() {
    let (core, _g) = world("sql4236-tn");
    let before = reads(&core);
    for (i, t) in TENANTS.iter().enumerate() {
        assert!(
            before[i * 2].contains(&marker(i).to_string()),
            "{t}: {before:?}"
        );
        assert!(before[i * 2 + 1].contains("42703"), "{t}: {before:?}");
    }
    // 他テナント名が応答に出ない。
    for r in &before {
        let who = r.split(' ').next().unwrap();
        for other in TENANTS.iter().filter(|o| **o != who) {
            assert!(!r.contains(other), "{r}");
        }
    }

    let mut s = ddl_session();
    let mut t = core.new_session_transaction();
    step_ok(&core, &mut s, &mut t, "BEGIN");
    step_ok(&core, &mut s, &mut t, RENAME);
    assert!(tag(&tx(&core, "alice", &mut s, &mut t, "SELECT b FROM t")).starts_with("ok SELECT 1"));
    assert!(tag(&tx(&core, "alice", &mut s, &mut t, "SELECT a FROM t")).starts_with("42703"));
    assert_eq!(reads(&core), before, "未確定の改名が他セッションから見える");
    let _ = tx(&core, "alice", &mut s, &mut t, "ROLLBACK");
    assert_eq!(reads(&core), before, "ROLLBACK の後に改名が残る");

    let mut s = ddl_session();
    let mut t = core.new_session_transaction();
    step_ok(&core, &mut s, &mut t, "BEGIN");
    step_ok(&core, &mut s, &mut t, RENAME);
    step_ok(&core, &mut s, &mut t, "COMMIT");
    let after = reads(&core);
    for (i, t) in TENANTS.iter().enumerate() {
        assert!(after[i * 2].contains("42703"), "{t}: {after:?}");
        assert!(!after[i * 2 + 1].contains("42703"), "{t}: {after:?}");
        assert!(
            after[i * 2 + 1].contains(&marker(i).to_string()),
            "{t}: {after:?}"
        );
    }
}
