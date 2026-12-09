//! DDL を積んだ Tx のビュー書き込みのテナント境界（SQL-80・TABLE-43 のポインタ、Issue #3974）。alice・bob・carol が同名の
//! ビュー・基表を持つ世界と alice だけが持つ世界で、alice の応答が同じで、他テナントの行が変わらない。
//! 束縛ロール（所有者）の応答はオラクルより広く通らない。

use crate::sql3743_common::{auto, observe_one, operator, owner, world, Entry};
use crate::sql3769_common::{pair, SETUP};
use crate::sql3974_common::{read, script};

const STEPS: [&str; 5] = [
    "ALTER TABLE u ADD COLUMN extra TEXT",
    "INSERT INTO vw (id, body) VALUES (10, 'n') RETURNING id",
    "UPDATE vw SET body = 'x' WHERE id > 1",
    "DELETE FROM vw WHERE id = 1",
    "SELECT id, body FROM vw ORDER BY id",
];

fn tenant_world(label: &str, tenants: &[&str]) -> crate::sql3743_common::World {
    // カタログ（表・ビュー）は共有で、行がテナントごとに分かれる。
    let w = world(label);
    let mut s = operator("alice");
    for q in SETUP {
        auto(&w, "alice", &mut s, q);
    }
    for t in tenants {
        let mut s = operator(t);
        auto(
            &w,
            t,
            &mut s,
            &format!("INSERT INTO u (id, body) VALUES (1, '{t}1'), (2, '{t}2')"),
        );
    }
    w
}

#[test]
fn other_tenants_neither_change_nor_leak_into_the_response() {
    let all = tenant_world("t3974-all", &["bob", "carol"]);
    let alone = tenant_world("t3974-alone", &[]);
    let a = script(&all, "alice", &mut operator("alice"), &STEPS);
    let b = script(&alone, "alice", &mut operator("alice"), &STEPS);
    assert_eq!(a, b);
    assert_eq!(a[2], "RETURNING Insert 1 [10] [InTransaction]");
    let q = "SELECT id, body FROM vw ORDER BY id";
    let before: Vec<String> = ["bob", "carol"].iter().map(|t| read(&all, t, q)).collect();
    assert_eq!(before[0], "ROWS [1,bob1;2,bob2]");
    // 確定した後の alice の書き込みは bob・carol へ及ばない。
    let mut steps = STEPS.to_vec();
    steps.push("COMMIT");
    script(&all, "alice", &mut operator("alice"), &steps);
    assert_eq!(read(&all, "alice", q), "ROWS [2,x;3,x;10,x]");
    let after: Vec<String> = ["bob", "carol"].iter().map(|t| read(&all, t, q)).collect();
    assert_eq!(before, after);
}

#[test]
fn bound_role_never_writes_more_than_the_oracle() {
    let p = pair("t3974-role", &["ALTER TABLE u ADD COLUMN extra TEXT"]);
    let rejected =
        |o: &str| o.contains(": ") && !o.starts_with("Insert") && !o.starts_with("Update");
    for entry in [Entry::Simple, Entry::Implicit] {
        for sql in [
            "INSERT INTO vw (id, body) VALUES (10, 'n')",
            "UPDATE vw SET body = 'x' WHERE id = 1",
            "DELETE FROM vw WHERE id = 2",
        ] {
            let mut sa = owner("alice");
            let a = observe_one(&p.a, "alice", entry, &mut sa, &p.ddls, &[], sql);
            let mut sb = owner("alice");
            let b = observe_one(&p.b, "alice", entry, &mut sb, &[], &[], sql);
            if !rejected(&a) {
                assert_eq!(a, b, "{entry:?} / {sql}");
            }
            if rejected(&b) {
                assert!(rejected(&a), "{entry:?} / {sql}: {a}");
            }
        }
    }
}
