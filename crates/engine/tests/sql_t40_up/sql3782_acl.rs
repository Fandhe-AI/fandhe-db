//! `RENAME TO` の後の権限判定が新名へ追随し、旧名の ACL がどこにも効かないこと（SQL-80 のポインタ、Issue #3782）。
//! 所有者（運用者権限つきの束縛ロール）が DDL を積み、ACL の対象 `rb`（ID 2）が同じ Tx で後続文を流す。

use crate::sql3782_common::{acl_session, owner_session, Worlds};

const SETUP: &[&str] = &[
    "CREATE ROLE ra",
    "CREATE ROLE rb",
    "CREATE TABLE t (id INTEGER PRIMARY KEY, v INTEGER)",
    "INSERT INTO t (id, v) VALUES (1, 10)",
    "CREATE TABLE other (id INTEGER PRIMARY KEY)",
];
const RENAME: &str = "ALTER TABLE t RENAME TO u";

/// `grants`（旧名 `t` への付与。ロールは `SETUP` が作る）を確定させた 1 組の世界。
fn world(label: &str, grants: &[&str]) -> Worlds {
    let setup: Vec<&str> = SETUP.iter().chain(grants).copied().collect();
    Worlds::new(label, &setup, &[RENAME])
}

/// 各文を別々の Tx で流し、両世界の一致を確かめて簡約表示を返す。
fn compare(w: &Worlds, stmts: &[&str]) -> Vec<String> {
    stmts
        .iter()
        .map(|q| {
            let oracle = w.oracle_run(&mut acl_session(), &[q]).remove(0);
            let stacked = w
                .stacked_split(&mut owner_session(), &mut acl_session(), &[RENAME], &[q])
                .remove(0);
            println!("PROBE {q} => oracle {oracle:?} stacked {stacked:?}");
            assert_eq!(oracle, stacked, "{q}");
            stacked
        })
        .collect()
}

/// 付与の有無ごとに、旧名は誰にも「無い」、新名は新名への付与で判定され、基準の世界と一致する。
#[test]
fn grants_follow_the_new_name_and_the_old_name_has_no_acl() {
    let stmts = [
        "SELECT id FROM t",
        "SELECT id FROM u",
        "INSERT INTO u (id, v) VALUES (2, 2)",
        "UPDATE u SET v = 1",
        "DELETE FROM u",
        "TRUNCATE u",
        "SELECT id FROM other",
    ];
    let cases: [(&[&str], [&str; 7]); 3] = [
        (
            &[],
            [
                "42P01: undefined table: t",
                "42501: permission denied for relation",
                "42501: permission denied for relation",
                "42501: permission denied for relation",
                "42501: permission denied for relation",
                "42501: permission denied for relation",
                "42501: permission denied for relation",
            ],
        ),
        (
            &["GRANT SELECT ON t TO rb"],
            [
                "42P01: undefined table: t",
                "ok SELECT 1 [1]",
                "42501: permission denied for relation",
                "42501: permission denied for relation",
                "42501: permission denied for relation",
                "42501: permission denied for relation",
                "42501: permission denied for relation",
            ],
        ),
        (
            &["GRANT SELECT, INSERT ON t TO rb"],
            [
                "42P01: undefined table: t",
                "ok SELECT 1 [1]",
                "ok INSERT 1",
                "42501: permission denied for relation",
                "42501: permission denied for relation",
                "42501: permission denied for relation",
                "42501: permission denied for relation",
            ],
        ),
    ];
    for (i, (grants, expect)) in cases.iter().enumerate() {
        let w = world(&format!("sql3782-acl-{i}"), grants);
        assert_eq!(compare(&w, &stmts), expect, "{grants:?}");
    }
}

/// 列単位の付与も新名へ追随する（付与していない列は読めない）。
#[test]
fn column_grants_follow_the_new_name() {
    let w = world("sql3782-acl-col", &["GRANT SELECT (id) ON t TO rb"]);
    let got = compare(
        &w,
        &["SELECT id FROM u", "SELECT v FROM u", "SELECT id, v FROM u"],
    );
    assert_eq!(got[0], "ok SELECT 1 [1]");
    assert!(got[1].starts_with("42501"), "{got:?}");
    assert!(got[2].starts_with("42501"), "{got:?}");
}

/// 入れ替えの後、旧名 `t` の ACL（付与あり）が、改名して `t` を名乗った別の表 `other`（付与なし）の
/// 行へ効く経路が無い（P0）。
// intentional: docs/design/explicit-transaction.md
#[test]
fn swap_never_lets_the_old_acl_reach_another_table() {
    use crate::sql3782_common::step_ok;
    let w = world("sql3782-acl-swap", &["GRANT SELECT ON t TO rb"]);
    let core = &w.stacked;
    let mut owner = owner_session();
    let mut subject = acl_session();
    let mut t = core.new_session_transaction();
    step_ok(core, &mut owner, &mut t, "BEGIN");
    for d in [
        "ALTER TABLE t RENAME TO tmp",
        "ALTER TABLE other RENAME TO t",
    ] {
        step_ok(core, &mut owner, &mut t, d);
    }
    let r = crate::sql3782_common::tag(&crate::sql3737_txn_update_delete_triggers::tx(
        core,
        "alice",
        &mut subject,
        &mut t,
        "SELECT id FROM t",
    ));
    assert!(r.starts_with("42501"), "{r}");
}

/// 権限の DDL と同居する Tx には write txn を渡さず、従来どおり後続文を閉じる。同じ Tx の REVOKE の後に、
/// 古い付与で読めてはならない（P0）。GRANT の後は `0A000` か、付与済みの読み取りだけが通る。
#[test]
fn guarded_plus_rename_never_serves_a_revoked_grant() {
    use crate::sql3737_txn_update_delete_triggers::tx;
    for guard in ["GRANT SELECT ON u TO rb", "REVOKE SELECT ON u FROM rb"] {
        let w = world("sql3782-acl-guard", &["GRANT SELECT ON t TO rb"]);
        let core = &w.stacked;
        let mut owner = owner_session();
        let mut subject = acl_session();
        let mut t = core.new_session_transaction();
        crate::sql3782_common::step_ok(core, &mut owner, &mut t, "BEGIN");
        crate::sql3782_common::step_ok(core, &mut owner, &mut t, RENAME);
        let g = crate::sql3782_common::tag(&tx(core, "alice", &mut owner, &mut t, guard));
        println!("GUARD {guard} -> {g}");
        let r = crate::sql3782_common::tag(&tx(
            core,
            "alice",
            &mut subject,
            &mut t,
            "SELECT id FROM u",
        ));
        println!("GUARD subject -> {r}");
        if guard.starts_with("REVOKE") {
            assert!(!r.starts_with("ok"), "{guard}: {r}");
        }
    }
}
