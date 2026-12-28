//! 裸の `current_user` 等のテナント境界（SQL-37・RLS のポインタ。Issue #4609）。
//!
//! 3 テナントに同じ ID を持つ別名・同名のロールを置き、値が自テナントのロールだけから作られ、
//! 他テナントの有無・改名・削除で応答が変わらないことと、行の可視性が変わらないことを固定する。

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::mode::SessionState;
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::temp_db::{unique_db_path, CleanupGuard};

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn operator(tenant: &str) -> SessionState {
    let mut s = SessionState::default();
    s.allow_ddl();
    assert!(s.bind_resolution_tenant(tenant));
    s
}

fn bound(tenant: &str, role: u64) -> SessionState {
    let mut s = SessionState::default();
    assert!(s.bind_resolution_tenant(tenant));
    s.set_session_user("login_name");
    s.bind_role_ids(role, role);
    s
}

fn run(core: &EngineCore, tenant: &str, s: &mut SessionState, sql: &str) -> String {
    match core.execute_sql_in_session(&ctx(tenant), s, sql) {
        Ok(SqlOutcome::Query(q)) => {
            format!("{:?}", q.rows.iter().map(|r| &r.cells).collect::<Vec<_>>())
        }
        Ok(_) => "ok".to_string(),
        Err(e) => format!("{}|{e}", e.wire_code()),
    }
}

fn open(label: &str) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(label);
    let storage = Storage::open(&path).expect("open storage");
    (
        EngineCore::from_storage(storage, Box::new(CpuScalarProvider)),
        CleanupGuard(path),
    )
}

/// alice の観測。`others` は他テナント（bob・carol）にもロールと行を作る。
fn observe(label: &str, others: bool) -> Vec<String> {
    let (core, _g) = open(label);
    let tenants: &[&str] = if others {
        &["bob", "carol", "alice"]
    } else {
        &["alice"]
    };
    for &t in tenants {
        let mut op = operator(t);
        // alice と bob は同名、carol は別名。
        let role = if t == "carol" { "carol_role" } else { "member" };
        assert_eq!(run(&core, t, &mut op, &format!("CREATE ROLE {role}")), "ok");
    }
    let mut op = operator("alice");
    for sql in [
        "CREATE TABLE docs (id BIGINT PRIMARY KEY, owner TEXT)",
        "INSERT INTO docs (id, owner) VALUES (1, 'member'), (2, 'login_name') \
         USING OPERATION_ID 'a1'",
        "GRANT SELECT ON docs TO PUBLIC",
    ] {
        run(&core, "alice", &mut op, sql);
    }
    if others {
        let mut bob = operator("bob");
        run(
            &core,
            "bob",
            &mut bob,
            "INSERT INTO docs (id, owner) VALUES (7, 'member') USING OPERATION_ID 'b1'",
        );
    }
    let role_id = alice_role_id(&core);
    let mut s = bound("alice", role_id);
    let mut out = Vec::new();
    for sql in [
        "SELECT current_user, session_user FROM docs WHERE id = 1",
        "SELECT id FROM docs WHERE owner = current_user",
        "SELECT id FROM docs WHERE current_user = 'member' OR owner = current_user",
        "SELECT id FROM docs ORDER BY id",
    ] {
        out.push(run(&core, "alice", &mut s, sql));
    }
    if others {
        // 他テナントの改名・削除は alice の応答を変えない。
        for (t, sql) in [
            ("bob", "ALTER ROLE member RENAME TO renamed"),
            ("carol", "DROP ROLE carol_role"),
        ] {
            let mut op = operator(t);
            assert_eq!(run(&core, t, &mut op, sql), "ok", "{sql}");
        }
    }
    out.push(run(&core, "alice", &mut s, "SELECT current_user FROM docs"));
    let mut op = operator("alice");
    for sql in ["ALTER ROLE member RENAME TO member2", "DROP ROLE member2"] {
        assert_eq!(run(&core, "alice", &mut op, sql), "ok", "{sql}");
        out.push(run(&core, "alice", &mut s, "SELECT current_user FROM docs"));
    }
    out
}

/// alice の `member` の ID（ID の採番はテナント間で共有されうるため、束縛して名前で確かめる）。
fn alice_role_id(core: &EngineCore) -> u64 {
    (1..=8)
        .find(|id| {
            let mut s = bound("alice", *id);
            run(core, "alice", &mut s, "SELECT current_user").contains("member")
        })
        .expect("alice has the role")
}

#[test]
fn identity_values_come_only_from_the_own_tenant() {
    let alone = observe("sql4609-tenant-alone", false);
    let shared = observe("sql4609-tenant-shared", true);
    assert_eq!(alone, shared);
    assert!(alone
        .iter()
        .all(|o| !o.contains("carol") && !o.contains("renamed")));
}

/// 他テナントのロールの ID を束縛しても、そのロール名は現れない（削除済みと同じ `42501`）。
#[test]
fn a_role_id_of_another_tenant_is_not_resolved() {
    let (core, _g) = open("sql4609-tenant-foreign-id");
    let mut bob = operator("bob");
    for sql in ["CREATE ROLE bob_one", "CREATE ROLE bob_two"] {
        assert_eq!(run(&core, "bob", &mut bob, sql), "ok");
    }
    for id in 1..=2 {
        let mut s = bound("alice", id);
        let got = run(&core, "alice", &mut s, "SELECT current_user");
        assert!(got.starts_with("42501"), "{got}");
        assert!(!got.contains("bob"), "{got}");
    }
}
