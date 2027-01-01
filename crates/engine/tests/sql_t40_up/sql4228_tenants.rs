//! トリガ関数の本体からのビュー書き込みのテナント境界と権限（RLS-10・SQL-68・TABLE-43 のポインタ、Issue #4228）。
//! alice・bob・carol が同名のビュー・基表を持つ世界と alice だけが持つ世界で alice の応答と行が同じで、
//! 他テナントの行は変わらない。束縛ロールの応答はビューへの直接の文より広く通らない。

use crate::sql3743_common::{auto, operator, owner, world, world_without_roles, World};
use crate::sql3769_common::SETUP;
use crate::sql3974_common::{read, script};

const OBJECTS: [&str; 4] = [
    "CREATE SCHEMA s",
    "CREATE TABLE s.t (id BIGINT PRIMARY KEY, body TEXT)",
    "CREATE FUNCTION fb() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN UPDATE vw SET body = 'bt' WHERE id >= 2; DELETE FROM vw WHERE id = 1; INSERT INTO vw (id, body) VALUES (40, 'tb'); RETURN NEW; END $$",
    "CREATE TRIGGER a_ins AFTER INSERT ON s.t FOR EACH ROW EXECUTE FUNCTION fb()",
];

fn tenant_world(label: &str, tenants: &[&str]) -> World {
    populate(world(label), tenants)
}

fn populate(w: World, tenants: &[&str]) -> World {
    let mut s = operator("alice");
    for q in SETUP.iter().chain(OBJECTS.iter()) {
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

const STEPS: [&str; 3] = [
    "INSERT INTO s.t (id, body) VALUES (1, 'x')",
    "COMMIT",
    "SELECT id, body FROM u ORDER BY id",
];

#[test]
fn other_tenants_neither_change_nor_leak_into_the_response() {
    let all = tenant_world("t4228-all", &["bob", "carol"]);
    let alone = tenant_world("t4228-alone", &[]);
    let a = script(&all, "alice", &mut operator("alice"), &STEPS);
    let b = script(&alone, "alice", &mut operator("alice"), &STEPS);
    assert_eq!(a, b);
    let q = "SELECT id, body FROM u ORDER BY id";
    assert_eq!(read(&all, "alice", q), "ROWS [2,bt;3,bt;40,tb]");
    // bob・carol の行は alice の本体の書き込みで変わらない。
    assert_eq!(read(&all, "bob", q), "ROWS [1,bob1;2,bob2]");
    assert_eq!(read(&all, "carol", q), "ROWS [1,carol1;2,carol2]");
}

const BODY_INSERT: &str = "CREATE OR REPLACE FUNCTION fb() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO vw (id, body) VALUES (40, 'tb'); RETURN NEW; END $$";

fn subject() -> engine::sql::mode::SessionState {
    let mut s = engine::sql::mode::SessionState::default();
    assert!(s.bind_resolution_tenant("alice"));
    s.bind_role_ids(2, 2);
    s
}

/// 付与の組ごとに、束縛ロールが本体経由で通るのは、同じ主体がビューへ直接書ける場合だけ。
#[test]
fn bound_role_never_writes_more_than_a_direct_view_write() {
    let combos: [(&str, &[&str]); 4] = [
        (
            "view-and-base",
            &[
                "GRANT SELECT, INSERT ON vw TO rb",
                "GRANT SELECT, INSERT ON u TO rb",
            ],
        ),
        ("view-only", &["GRANT SELECT, INSERT ON vw TO rb"]),
        ("base-only", &["GRANT SELECT, INSERT ON u TO rb"]),
        ("none", &[]),
    ];
    let mut passed = 0;
    for (label, grants) in combos {
        let w = populate(world_without_roles(&format!("t4228-role-{label}")), &[]);
        let mut op = operator("alice");
        auto(&w, "alice", &mut op, "CREATE ROLE ra");
        auto(&w, "alice", &mut op, "CREATE ROLE rb");
        auto(&w, "alice", &mut op, BODY_INSERT);
        let mut own = owner("alice");
        for q in ["GRANT USAGE ON SCHEMA s TO rb", "GRANT INSERT ON s.t TO rb"]
            .iter()
            .chain(grants.iter())
        {
            auto(&w, "alice", &mut own, q);
        }
        let direct = script(
            &w,
            "alice",
            &mut subject(),
            &["INSERT INTO vw (id, body) VALUES (50, 'd')"],
        );
        let via_body = script(
            &w,
            "alice",
            &mut subject(),
            &["INSERT INTO s.t (id, body) VALUES (1, 'x')"],
        );
        let u_body = read(&w, "alice", "SELECT id FROM u ORDER BY id");
        let rejected = |o: &str| o.contains("[Failed]");
        if rejected(&direct[1]) {
            assert!(rejected(&via_body[1]), "{label}: {direct:?} / {via_body:?}");
            assert!(via_body[1].starts_with("42501"), "{label}: {via_body:?}");
            assert_eq!(u_body, "ROWS [1;2;3]", "{label}");
        } else {
            assert!(
                !rejected(&via_body[1]),
                "{label}: {direct:?} / {via_body:?}"
            );
            passed += 1;
        }
    }
    assert!(passed >= 1, "at least one combination must be accepted");
}
