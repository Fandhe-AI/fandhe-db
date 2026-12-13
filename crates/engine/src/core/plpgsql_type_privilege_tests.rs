//! PL/pgSQL の `%TYPE`・`%ROWTYPE` の権限とテナント境界の固定（SQL-68・SQL-40・RLS-12 のポインタ、Issue #3630）。
//!
//! 宣言の型解決は参照先の表の SELECT 権限を要求せず、修飾名のときだけ SCHEMA の USAGE を要求する（PG17 と同じ）。
//! 束縛・非 DDL のロールでのみ権限の経路を通るため、その主体で固定する。
//! 設計記録: `docs/design/plpgsql-subset.md` の「Issue #3630 追記」。

use super::EngineCore;
use crate::catalog::role::{RoleAttributes, RoleDef};
use crate::kernel::CpuScalarProvider;
use crate::policy::PolicyContext;
use crate::sql::mode::SessionState;
use crate::storage::{Storage, Visibility};
use crate::test_util::temp_db::{unique_db_path, CleanupGuard};

fn new_core(tag: &str) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(tag);
    let guard = CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    (
        EngineCore::from_storage(storage, Box::new(CpuScalarProvider)),
        guard,
    )
}

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn mk_role(core: &EngineCore, tenant: &str, name: &str) -> u64 {
    core.storage
        .create_role(
            tenant,
            &RoleDef {
                id: 0,
                name: name.to_string(),
                attributes: RoleAttributes::default(),
                connection_limit: -1,
                valid_until: None,
                scram_verifier: Vec::new(),
                legacy_phc: Vec::new(),
            },
        )
        .expect("role")
}

/// 束縛ロールのセッション。`owner` なら DDL 権限ゲート通過済み（所有者相当）。
fn bound(id: u64, owner: bool) -> SessionState {
    let mut s = SessionState::default();
    s.bind_role_ids(id, id);
    if owner {
        s.allow_ddl();
    }
    s
}

fn ok(core: &EngineCore, tenant: &str, s: &mut SessionState, sql: &str) {
    core.execute_sql_in_session(&ctx(tenant), s, sql)
        .unwrap_or_else(|e| panic!("{sql}: {} {e}", e.wire_code()));
}

fn code(core: &EngineCore, tenant: &str, s: &mut SessionState, sql: &str) -> &'static str {
    match core.execute_sql_in_session(&ctx(tenant), s, sql) {
        Ok(o) => panic!("{sql} must fail, got {o:?}"),
        Err(e) => e.wire_code(),
    }
}

fn message(core: &EngineCore, tenant: &str, s: &mut SessionState, sql: &str) -> String {
    match core.execute_sql_in_session(&ctx(tenant), s, sql) {
        Ok(o) => panic!("{sql} must fail, got {o:?}"),
        Err(e) => e.to_string(),
    }
}

/// owner が `s.t`・public の `pt` を作り、非所有者 alice を返す。SELECT も USAGE も付与しない。
fn fixture(tag: &str) -> (EngineCore, CleanupGuard, SessionState, SessionState) {
    let (core, g) = new_core(tag);
    let owner = mk_role(&core, "t1", "owner_r");
    let alice = mk_role(&core, "t1", "alice");
    let mut o = bound(owner, true);
    ok(&core, "t1", &mut o, "CREATE SCHEMA s");
    ok(
        &core,
        "t1",
        &mut o,
        "CREATE TABLE s.t (id BIGINT PRIMARY KEY, name TEXT)",
    );
    ok(
        &core,
        "t1",
        &mut o,
        "CREATE TABLE pt (id BIGINT PRIMARY KEY, n INTEGER)",
    );
    (core, g, o, bound(alice, false))
}

fn do_decl(decl: &str) -> String {
    format!("DO $$ DECLARE {decl} BEGIN NULL; END $$")
}

// intentional: docs/design/plpgsql-subset.md
// 根拠の節: Issue #3630 追記
#[test]
fn percent_type_and_rowtype_do_not_require_table_select() {
    let (core, _g, mut o, mut a) = fixture("plpt_select");
    ok(&core, "t1", &mut o, "GRANT USAGE ON SCHEMA s TO alice");
    // 対照: alice は表の SELECT 権限を持たない（空振り防止）。
    assert_eq!(code(&core, "t1", &mut a, "SELECT id FROM s.t"), "42501");
    assert_eq!(code(&core, "t1", &mut a, "SELECT id FROM pt"), "42501");
    ok(
        &core,
        "t1",
        &mut a,
        "DO $$ DECLARE x s.t.name%TYPE; BEGIN x := 'a'; END $$",
    );
    ok(&core, "t1", &mut a, &do_decl("r s.t%ROWTYPE;"));
    ok(
        &core,
        "t1",
        &mut a,
        "DO $$ DECLARE y pt.n%TYPE; q pt%ROWTYPE; BEGIN y := 1; END $$",
    );
    // 宣言が通っても、本体で表を読む文は通常どおり SELECT 権限で拒否される。
    assert_eq!(
        code(
            &core,
            "t1",
            &mut a,
            "DO $$ DECLARE c bigint; BEGIN SELECT count(*) INTO c FROM pt; END $$"
        ),
        "42501"
    );
}

// intentional: docs/design/plpgsql-subset.md
// 根拠の節: Issue #3630 追記
#[test]
fn qualified_percent_type_requires_schema_usage() {
    let (core, _g, mut o, mut a) = fixture("plpt_usage");
    // 表の SELECT があっても USAGE が無ければ止まる。
    ok(&core, "t1", &mut o, "GRANT SELECT ON s.t TO alice");
    let forms = [
        do_decl("x s.t.name%TYPE;"),
        do_decl("r s.t%ROWTYPE;"),
        // 表の有無（`42P01`）より先に USAGE で止まり、表の有無を漏らさない。
        do_decl("r s.nosuch%ROWTYPE;"),
    ];
    for sql in &forms {
        assert_eq!(code(&core, "t1", &mut a, sql), "42501", "{sql}");
    }
    ok(&core, "t1", &mut o, "GRANT USAGE ON SCHEMA s TO alice");
    ok(&core, "t1", &mut a, &forms[0]);
    ok(&core, "t1", &mut a, &forms[1]);
    assert_eq!(code(&core, "t1", &mut a, &forms[2]), "42P01");
    ok(&core, "t1", &mut o, "REVOKE USAGE ON SCHEMA s FROM alice");
    for sql in &forms {
        assert_eq!(code(&core, "t1", &mut a, sql), "42501", "{sql}");
    }
}

// intentional: docs/design/plpgsql-subset.md
// 根拠の節: Issue #3630 追記
#[test]
fn bare_percent_rowtype_does_not_resolve_through_tenant_schema_on_search_path() {
    let (core, _g, mut o, mut a) = fixture("plpt_bare");
    ok(&core, "t1", &mut o, "GRANT SELECT ON s.t TO alice");
    ok(&core, "t1", &mut a, "SET search_path = s, public");
    // 裸の名前は `search_path` 上の tenant SCHEMA を引かない（PG17 との既知の差）。
    // USAGE の有無によらず `42P01` で、`42501` にはならない。
    assert_eq!(code(&core, "t1", &mut a, &do_decl("r t%ROWTYPE;")), "42P01");
    ok(&core, "t1", &mut o, "GRANT USAGE ON SCHEMA s TO alice");
    assert_eq!(code(&core, "t1", &mut a, &do_decl("r t%ROWTYPE;")), "42P01");
}

// intentional: docs/design/plpgsql-subset.md
// 根拠の節: Issue #3630 追記
#[test]
fn percent_type_on_other_tenant_schema_is_indistinguishable_from_missing() {
    let (core, _g, _o, _a) = fixture("plpt_tenant");
    let carol = mk_role(&core, "t2", "carol");
    let mut subjects = [bound(carol, false), SessionState::default()];
    // t2 から見た t1 の実在する SCHEMA・表と、どこにも無い名前の組。どれも同じ `42P01`・同じ文言。
    let pairs = [
        ("s.t%ROWTYPE;", "nope.t%ROWTYPE;"),
        ("s.t%ROWTYPE;", "nosuch%ROWTYPE;"),
        ("s.t.name%TYPE;", "nope.t.name%TYPE;"),
        ("s.nosuch%ROWTYPE;", "nope.t%ROWTYPE;"),
    ];
    for sess in &mut subjects {
        for (real, missing) in pairs {
            let (r, m) = (
                do_decl(&format!("v {real}")),
                do_decl(&format!("v {missing}")),
            );
            assert_eq!(code(&core, "t2", sess, &r), "42P01", "{r}");
            assert_eq!(code(&core, "t2", sess, &m), "42P01", "{m}");
            let msg = message(&core, "t2", sess, &r);
            assert_eq!(msg, message(&core, "t2", sess, &m));
            for leak in ["\"t1\"", "\"t2\"", "\"s\"", "\"t\"", "\"nope\""] {
                assert!(!msg.contains(leak), "{msg}");
            }
        }
        // 素の SELECT は `3F000` だが、`%TYPE` の経路は `42P01` に寄せる。
        assert_eq!(code(&core, "t2", sess, "SELECT id FROM s.t"), "3F000");
    }
}
