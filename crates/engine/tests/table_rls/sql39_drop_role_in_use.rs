//! 実行中のセッションの現在ロール・セッションロールの `DROP ROLE` を `55006` で拒否する
//! 結合テスト（SQL-39・RLS-12。設計記録は `docs/design/role-privilege-model.md`）。
//!
//! 固定する契約: 拒否した文は何も削除しない。`42501` → 名前の書いた順の `42704`／`55006` →
//! `2BP01` の順。他テナントの状態は応答に影響しない。入口は autocommit・明示 Tx・拡張クエリ。

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::mode::SessionState;
use engine::storage::{Storage, Visibility};

use crate::temp_db;
use temp_db::{unique_db_path, CleanupGuard};

const CURRENT: &str = "55006 current user cannot be dropped";

/// 新しい DB のロール ID は作成順に 1 から振られる（`setup` の作成順と対応）。
const ME: u64 = 1;

#[derive(Clone, Copy, Debug)]
enum Entry {
    Auto,
    Txn,
    Ext,
}

const ENTRIES: [Entry; 3] = [Entry::Auto, Entry::Txn, Entry::Ext];

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

/// ロール未束縛の運用者セッション。
fn operator() -> SessionState {
    let mut s = SessionState::default();
    s.allow_ddl();
    s
}

/// ロール `id` を束縛した DDL 権限つきセッション。
fn bound(id: u64) -> SessionState {
    let mut s = operator();
    s.bind_role_ids(id, id);
    s
}

fn open_core(label: &str) -> (CleanupGuard, EngineCore) {
    let path = unique_db_path(label);
    let guard = CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    (
        guard,
        EngineCore::from_storage(storage, Box::new(CpuScalarProvider)),
    )
}

fn show(e: &SqlSurfaceError) -> String {
    format!("{} {}", e.wire_code(), e.client_message())
}

fn ok(core: &EngineCore, tenant: &str, s: &mut SessionState, sql: &str) {
    if let Err(e) = core.execute_sql_in_session(&ctx(tenant), s, sql) {
        panic!("{tenant}: {sql}: {e}");
    }
}

/// `me`・`a`・`dep`（表を所有して依存を持つ）を作る。`first_id` は `me` に振られる ID
/// （ID は DB 全体で 1 から作成順に採番される）。
fn setup(core: &EngineCore, tenant: &str, first_id: u64) {
    let mut op = operator();
    for sql in ["CREATE ROLE me", "CREATE ROLE a", "CREATE ROLE dep"] {
        ok(core, tenant, &mut op, sql);
    }
    // 表名はテナントをまたいで共有されうるため、テナントごとに分ける。
    create_table_owned_by(core, tenant, first_id + 2, &format!("dep_t_{tenant}"));
}

/// ロール `id` が所有する表を作る（`DROP ROLE` の依存になる）。
fn create_table_owned_by(core: &EngineCore, tenant: &str, id: u64, table: &str) {
    let mut owner = bound(id);
    assert!(owner.bind_resolution_tenant(tenant));
    let sql = format!("CREATE TABLE {table} (id BIGINT PRIMARY KEY)");
    ok(core, tenant, &mut owner, &sql);
}

/// 1 文を入口ごとに実行し、応答を `OK` か `<SQLSTATE> <文言>` にする。`Txn` は後続文の応答も返す。
fn run(
    core: &EngineCore,
    tenant: &str,
    s: &mut SessionState,
    entry: Entry,
    sql: &str,
) -> (String, Option<String>) {
    let c = ctx(tenant);
    // 拡張クエリの入口は解決テナントの束縛を要する。
    assert!(s.bind_resolution_tenant(tenant));
    let fmt = |r: Result<(), SqlSurfaceError>| match r {
        Ok(()) => "OK".to_string(),
        Err(e) => show(&e),
    };
    match entry {
        Entry::Auto => (fmt(core.execute_sql_in_session(&c, s, sql).map(drop)), None),
        Entry::Ext => {
            let r = core
                .parse_sql_prepared_with_declared_in_session(s, sql, &[])
                .and_then(|p| core.bind_prepared_in_session(s, &p, &[]))
                .and_then(|b| core.execute_parsed_in_session(&c, s, &b).map(drop));
            (fmt(r), None)
        }
        Entry::Txn => {
            let mut txn = core.new_session_transaction();
            let mut step = |s: &mut SessionState, sql: &str| {
                fmt(core.execute_sql_in_txn(&c, s, &mut txn, sql).map(drop))
            };
            assert_eq!(step(s, "BEGIN"), "OK");
            let first = step(s, sql);
            let next = step(s, "CREATE ROLE after_probe");
            assert_eq!(step(s, "ROLLBACK"), "OK");
            (first, Some(next))
        }
    }
}

/// ロールが残っていること（`CREATE ROLE` が重複で失敗する）。
fn assert_roles_exist(core: &EngineCore, tenant: &str, names: &[&str]) {
    for name in names {
        let e = core
            .execute_sql_in_session(
                &ctx(tenant),
                &mut operator(),
                &format!("CREATE ROLE {name}"),
            )
            .expect_err("role must still exist");
        assert_eq!(e.wire_code(), "42710", "{name}");
    }
}

/// 全入口で同じ拒否になり、ロールが 1 件も消えないこと。
fn assert_rejected(core: &EngineCore, mk: &dyn Fn() -> SessionState, sql: &str, want: &str) {
    for entry in ENTRIES {
        let (got, next) = run(core, "alice", &mut mk(), entry, sql);
        assert_eq!(got, want, "{entry:?}: {sql}");
        if let Some(next) = next {
            assert!(next.starts_with("25P02 "), "{sql}: {next}");
        }
    }
    assert_roles_exist(core, "alice", &["me", "a", "dep"]);
}

// intentional: docs/design/role-privilege-model.md
#[test]
fn dropping_the_own_role_is_55006_and_removes_nothing() {
    let (_g, core) = open_core("sql39-drop-self");
    setup(&core, "alice", 1);
    for sql in [
        "DROP ROLE me",
        "DROP USER me",
        "DROP ROLE IF EXISTS me",
        "DROP ROLE a, me",
        "DROP ROLE me, a",
    ] {
        assert_rejected(&core, &|| bound(ME), sql, CURRENT);
    }
}

// intentional: docs/design/role-privilege-model.md
#[test]
fn names_are_checked_in_written_order_before_dependencies() {
    let (_g, core) = open_core("sql39-drop-order");
    setup(&core, "alice", 1);
    let nosuch = "42704 role \"nosuch\" does not exist";
    for (sql, want) in [
        ("DROP ROLE me, nosuch", CURRENT),
        ("DROP ROLE nosuch, me", nosuch),
        ("DROP ROLE IF EXISTS nosuch, me", CURRENT),
        ("DROP ROLE dep, me", CURRENT),
        ("DROP ROLE me, dep", CURRENT),
        ("DROP ROLE dep, nosuch", nosuch),
        ("DROP ROLE a, a", "42704 role \"a\" does not exist"),
        (
            "DROP ROLE dep",
            "2BP01 role \"dep\" cannot be dropped because some objects depend on it",
        ),
    ] {
        assert_rejected(&core, &|| bound(ME), sql, want);
    }
    // `IF EXISTS` の同名 2 回指定は成功する（ロール束縛の有無で変わらない）。
    let (got, _) = run(
        &core,
        "alice",
        &mut bound(ME),
        Entry::Auto,
        "DROP ROLE IF EXISTS a, a",
    );
    assert_eq!(got, "OK");
    ok(&core, "alice", &mut operator(), "CREATE ROLE a");
    // 依存を持つロール自身の DROP は依存検査より先に拒否する。
    create_table_owned_by(&core, "alice", ME, "me_t");
    assert_rejected(&core, &|| bound(ME), "DROP ROLE me", CURRENT);
}

/// 別のロールへ切り替えている間は、切り替え先のロールで権限を判定する（Issue #4676。`postgres:17.11` で、`CREATEROLE` の無い
/// ロールへ切り替えた後の実測と同じ）。使用中・使用中でない・不在の区別なく `42501` で、何も削除しない。
#[test]
fn drop_role_is_denied_while_the_role_is_switched() {
    let (_g, core) = open_core("sql39-drop-set-role");
    setup(&core, "alice", 1);
    ok(&core, "alice", &mut bound(ME), "GRANT a TO me");
    let switched = || {
        let mut s = bound(ME);
        ok(&core, "alice", &mut s, "SET ROLE a");
        s
    };
    for sql in [
        "DROP ROLE a",
        "DROP ROLE me",
        "DROP ROLE me, a",
        "DROP ROLE nosuch",
        "DROP ROLE IF EXISTS nosuch",
    ] {
        assert_rejected(&core, &switched, sql, "42501 permission denied");
    }

    // `RESET ROLE` の後は、直前まで使っていたロールを削除できる。
    let mut s = switched();
    ok(&core, "alice", &mut s, "RESET ROLE");
    ok(&core, "alice", &mut s, "DROP ROLE a");
}

// intentional: docs/design/role-privilege-model.md
#[test]
fn rejection_inside_a_transaction_rolls_back_with_the_savepoint_and_commit() {
    let (_g, core) = open_core("sql39-drop-self-txn");
    setup(&core, "alice", 1);
    let c = ctx("alice");
    // `Failed` の Tx の `COMMIT` は `25P02` で確定せず、`ROLLBACK` で閉じる。
    for rewind in [true, false] {
        let mut s = bound(ME);
        let mut txn = core.new_session_transaction();
        let mut step = |sql: &str| {
            core.execute_sql_in_txn(&c, &mut s, &mut txn, sql)
                .map(drop)
                .map_err(|e| show(&e))
        };
        step("BEGIN").expect("begin");
        step("SAVEPOINT s").expect("savepoint");
        step("DROP ROLE a").expect("drop other role");
        assert_eq!(step("DROP ROLE me"), Err(CURRENT.to_string()));
        let after = step("CREATE ROLE after_probe").expect_err("failed tx");
        assert!(after.starts_with("25P02 "), "{after}");
        if rewind {
            step("ROLLBACK TO s").expect("rollback to savepoint");
            step("COMMIT").expect("commit");
        } else {
            let commit = step("COMMIT").expect_err("failed tx cannot commit");
            assert!(commit.starts_with("25P02 "), "{commit}");
            step("ROLLBACK").expect("rollback");
        }
        assert_roles_exist(&core, "alice", &["me", "a"]);
    }
}

#[test]
fn ddl_permission_gate_precedes_the_in_use_check() {
    let (_g, core) = open_core("sql39-drop-gate");
    setup(&core, "alice", 1);
    let no_ddl = || {
        let mut s = SessionState::default();
        s.bind_role_ids(ME, ME);
        s
    };
    for sql in ["DROP ROLE me", "DROP ROLE nosuch", "DROP ROLE a"] {
        for entry in ENTRIES {
            let (got, _) = run(&core, "alice", &mut no_ddl(), entry, sql);
            assert!(got.starts_with("42501 "), "{entry:?}: {sql}: {got}");
        }
    }
}

#[test]
fn other_sessions_can_drop_the_role() {
    let (_g, core) = open_core("sql39-drop-other-session");
    setup(&core, "alice", 1);
    // 未束縛の運用者セッション。
    ok(&core, "alice", &mut operator(), "DROP ROLE me");
    // 別のロールを束縛したセッション。
    ok(&core, "alice", &mut operator(), "CREATE ROLE me");
    ok(&core, "alice", &mut bound(2), "DROP ROLE me");
}

// intentional: docs/design/role-privilege-model.md
#[test]
fn a_recreated_role_of_the_same_name_is_not_protected_and_the_stale_session_is_refused() {
    let (_g, core) = open_core("sql39-drop-recreated");
    setup(&core, "alice", 1);
    let mut stale = bound(ME);
    ok(&core, "alice", &mut operator(), "DROP ROLE me");
    ok(&core, "alice", &mut operator(), "CREATE ROLE me");
    // 削除されたロールのセッションは拒否する。作り直した同名のロールは使用中ではないので削除できる。
    let refused = core.execute_sql_in_session(&ctx("alice"), &mut stale, "DROP ROLE me");
    assert_eq!(refused.err().map(|e| e.wire_code()), Some("42501"));
    ok(&core, "alice", &mut operator(), "DROP ROLE me");
}

// intentional: docs/design/role-privilege-model.md
#[test]
fn in_use_protection_follows_the_role_id_not_the_name() {
    let (_g, core) = open_core("sql39-drop-by-id");
    setup(&core, "alice", 1);
    let stale = || {
        let mut s = bound(ME);
        s.set_session_user("me");
        s
    };
    ok(
        &core,
        "alice",
        &mut operator(),
        "ALTER ROLE me RENAME TO kept",
    );
    ok(&core, "alice", &mut operator(), "CREATE ROLE me");
    // 認証時の名前を持つ新しいロールは使用中でない。改名された束縛中のロールは削除できない。
    ok(&core, "alice", &mut stale(), "DROP ROLE me");
    ok(&core, "alice", &mut operator(), "CREATE ROLE me");
    assert_rejected(&core, &stale, "DROP ROLE kept", CURRENT);
}

// intentional: docs/design/role-privilege-model.md
#[test]
fn responses_do_not_depend_on_other_tenants_state() {
    let tenants = ["alice", "bob", "carol"];
    let sqls = [
        "DROP ROLE me",
        "DROP ROLE IF EXISTS a, me",
        "DROP ROLE theirs",
        "DROP ROLE theirs, me",
        "DROP ROLE a",
    ];
    for (i, observer) in tenants.iter().enumerate() {
        let worlds: Vec<_> = [false, true]
            .into_iter()
            .map(|foreign| {
                let (g, core) = open_core("sql39-drop-tenants");
                setup(&core, observer, 1);
                if foreign {
                    // 観測側が 1〜3、以降のテナントは `theirs` を含め 4 件ずつ。
                    for (other, first_id) in [(tenants[(i + 1) % 3], 4), (tenants[(i + 2) % 3], 8)]
                    {
                        setup(&core, other, first_id);
                        ok(&core, other, &mut operator(), "CREATE ROLE theirs");
                    }
                }
                (g, core, foreign)
            })
            .collect();
        for sql in sqls {
            for entry in ENTRIES {
                // `DROP ROLE a` は成功するため、毎回作り直してから比べる。
                let got: Vec<_> = worlds
                    .iter()
                    .map(|(_, core, _)| {
                        let out = run(core, observer, &mut bound(ME), entry, sql);
                        let _ = core.execute_sql_in_session(
                            &ctx(observer),
                            &mut operator(),
                            "CREATE ROLE a",
                        );
                        out
                    })
                    .collect();
                assert_eq!(got[0], got[1], "{observer} {entry:?}: {sql}");
                let text = &got[0].0;
                for tenant in tenants {
                    assert!(!text.contains(tenant), "{text}");
                }
                if text.starts_with("55006 ") {
                    assert_eq!(text, CURRENT, "{observer} {entry:?}: {sql}");
                }
            }
        }
        for (_, core, foreign) in &worlds {
            assert_roles_exist(core, observer, &["me", "a", "dep"]);
            if *foreign {
                for other in [tenants[(i + 1) % 3], tenants[(i + 2) % 3]] {
                    assert_roles_exist(core, other, &["me", "a", "dep", "theirs"]);
                }
            }
        }
    }
}
