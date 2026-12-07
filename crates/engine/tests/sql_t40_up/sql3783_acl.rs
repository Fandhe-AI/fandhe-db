//! `RENAME COLUMN` の後の列単位の権限判定が新列名へ追随し、旧列名の ACL がどこにも効かないこと（SQL-80 のポインタ、Issue #3783）。
//! 所有者（運用者権限つきの束縛ロール）が DDL を積み、ACL の対象 `rb`（ID 2）が同じ Tx で後続文を流す。

use crate::sql3737_txn_update_delete_triggers::tx;
use crate::sql3782_common::{acl_session, owner_session, step_ok, tag, Worlds};

const SETUP: &[&str] = &[
    "CREATE ROLE ra",
    "CREATE ROLE rb",
    "CREATE TABLE t (id INTEGER PRIMARY KEY, a INTEGER, v INTEGER)",
    "INSERT INTO t (id, a, v) VALUES (1, 10, 100)",
];
const RENAME: &str = "ALTER TABLE t RENAME COLUMN a TO b";

fn world(label: &str, grants: &[&str], ddl: &[&str]) -> Worlds {
    let setup: Vec<&str> = SETUP.iter().chain(grants).copied().collect();
    Worlds::new(label, &setup, ddl)
}

/// 各文を別々の Tx で流し、両世界の一致を確かめて簡約表示を返す。
fn compare(w: &Worlds, ddl: &[&str], stmts: &[&str]) -> Vec<String> {
    stmts
        .iter()
        .map(|q| {
            let oracle = w.oracle_run(&mut acl_session(), &[q]).remove(0);
            let stacked = w
                .stacked_split(&mut owner_session(), &mut acl_session(), ddl, &[q])
                .remove(0);
            assert_eq!(oracle, stacked, "{q}");
            stacked
        })
        .collect()
}

/// 列の付与は新列名へ追随し、他の列の付与は新列名に効かない（`Any` への倒れの回帰）。
#[test]
fn column_grants_follow_the_new_column_name() {
    let w = world(
        "sql3783-acl-follow",
        &["GRANT SELECT (a) ON t TO rb"],
        &[RENAME],
    );
    let got = compare(
        &w,
        &[RENAME],
        &["SELECT b FROM t", "SELECT v FROM t", "SELECT a FROM t"],
    );
    assert_eq!(got[0], "ok SELECT 1 [10]");
    assert!(got[1].starts_with("42501"), "{got:?}");
    assert!(!got[2].starts_with("ok"), "{got:?}");

    let w = world(
        "sql3783-acl-other",
        &["GRANT SELECT (v) ON t TO rb"],
        &[RENAME],
    );
    let got = compare(&w, &[RENAME], &["SELECT b FROM t", "SELECT v FROM t"]);
    assert!(got[0].starts_with("42501"), "{got:?}");
    assert_eq!(got[1], "ok SELECT 1 [100]");
}

/// 取り直した `a`・入れ替えた列に旧付与が効かない（P0。基準の世界と一致する）。
#[test]
fn old_grants_never_reach_a_re_added_or_swapped_column() {
    let grants = ["GRANT SELECT (a) ON t TO rb"];
    let readd = [RENAME, "ALTER TABLE t ADD COLUMN a INTEGER DEFAULT 7"];
    let w = world("sql3783-acl-readd", &grants, &readd);
    let got = compare(&w, &readd, &["SELECT a FROM t", "SELECT b FROM t"]);
    assert!(got[0].starts_with("42501"), "{got:?}");

    let swap = [
        "ALTER TABLE t RENAME COLUMN a TO tmp",
        "ALTER TABLE t RENAME COLUMN v TO a",
        "ALTER TABLE t RENAME COLUMN tmp TO v",
    ];
    let w = world("sql3783-acl-swap", &grants, &swap);
    let got = compare(&w, &swap, &["SELECT a FROM t", "SELECT v FROM t"]);
    // 付与は列の同一性（旧 `a` = 今の `v`）に追随し、今の `a`（旧 `v`）には効かない。
    assert!(got[0].starts_with("42501"), "{got:?}");
    assert_eq!(got[1], "ok SELECT 1 [10]");
}

/// 権限の DDL と同居する Tx では、同じ Tx の REVOKE の後に古い付与で読めない。
/// 存在しない列と同じ種類の拒否（列の有無を権限の無い主体へ返さない）。
#[test]
fn guarded_plus_rename_column_never_serves_a_revoked_grant() {
    let w = world("sql3783-acl-guard", &["GRANT SELECT (a) ON t TO rb"], &[]);
    let core = &w.stacked;
    let mut owner = owner_session();
    let mut subject = acl_session();
    let mut t = core.new_session_transaction();
    step_ok(core, &mut owner, &mut t, "BEGIN");
    step_ok(core, &mut owner, &mut t, "REVOKE SELECT (a) ON t FROM rb");
    step_ok(core, &mut owner, &mut t, RENAME);
    let r = tag(&tx(core, "alice", &mut subject, &mut t, "SELECT b FROM t"));
    assert!(!r.starts_with("ok"), "{r}");
}
