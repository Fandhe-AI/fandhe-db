//! 改名・削除されたロールと名前を持たないセッションの実在確認が、文ごとにロールを走査しないこと（Issue #4731。
//! SQL-39・RLS-12 のポインタ）。時間ではなく走査の回数で判定する。

use redb::{ReadableDatabase, TableDefinition};

use crate::catalog::role::{role_exists_in_txn, test_scans, RoleIdMemo, ROLES_TABLE};
use crate::core::{CopyPlan, EngineCore};
use crate::kernel::CpuScalarProvider;
use crate::policy::PolicyContext;
use crate::sql::allowlist::SqlSurfaceError;
use crate::sql::mode::SessionState;
use crate::storage::{Storage, Visibility};
use crate::test_util::temp_db::{unique_db_path, CleanupGuard};

const TENANT: &str = "alice";

fn ctx() -> PolicyContext {
    PolicyContext::with_visibilities(TENANT, [Visibility::Public]).expect("tenant")
}

/// ロール `root`（ID 2）に束縛した運用者。
fn operator() -> SessionState {
    let mut s = SessionState::default();
    s.set_session_user("root");
    s.bind_role_ids(2, 2);
    s.allow_ddl();
    s.grant_bootstrap_all_privileges();
    assert!(s.bind_resolution_tenant(TENANT));
    s
}

/// `victim`（ID 1）に束縛したセッション。`name` は認証時のロール名（`None` は名前を持たない）。
fn victim(name: Option<&str>) -> SessionState {
    let mut s = SessionState::default();
    if let Some(name) = name {
        s.set_session_user(name);
    }
    s.bind_role_ids(1, 1);
    assert!(s.bind_resolution_tenant(TENANT));
    s
}

fn code<T>(result: Result<T, SqlSurfaceError>) -> String {
    match result {
        Ok(_) => "ok".to_string(),
        Err(e) => e.wire_code().to_string(),
    }
}

fn run(core: &EngineCore, s: &mut SessionState, sql: &str) -> String {
    code(core.execute_sql_in_session(&ctx(), s, sql))
}

fn admin(core: &EngineCore, sql: &str) {
    assert_eq!(run(core, &mut operator(), sql), "ok", "{sql}");
}

fn world(label: &str) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(label);
    let guard = CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    let mut unbound = SessionState::default();
    unbound.allow_ddl();
    for sql in ["CREATE ROLE victim", "CREATE ROLE root", "CREATE ROLE sw"] {
        assert_eq!(run(&core, &mut unbound, sql), "ok", "{sql}");
    }
    for sql in [
        "GRANT sw TO victim",
        "CREATE TABLE pt (id BIGINT PRIMARY KEY, n BIGINT)",
        "GRANT SELECT, INSERT ON pt TO PUBLIC",
    ] {
        admin(&core, sql);
    }
    (core, guard)
}

/// 経路を 1 回ずつ通し、`(経路, 応答)` を返す。`id` は書き込みの主キー。
fn paths(core: &EngineCore, s: &mut SessionState, id: u64) -> Vec<(&'static str, String)> {
    let select = run(core, s, "SELECT id FROM pt");
    let insert = run(core, s, &format!("INSERT INTO pt (id, n) VALUES ({id}, 1)"));
    let extended = core
        .parse_sql_prepared_with_declared_in_session(s, "SELECT id FROM pt", &[])
        .and_then(|p| core.bind_prepared_in_session(s, &p, &[]))
        .and_then(|b| core.execute_parsed_in_session(&ctx(), s, &b));
    let copy = match core.begin_copy(&ctx(), s, "COPY pt (id, n) FROM STDIN") {
        Ok(CopyPlan::From(mut copy)) => {
            copy.feed(format!("{}\t1\n", id + 1000).as_bytes())
                .expect("feed");
            let batch = copy.finish().expect("finish");
            code(core.commit_copy_in(&ctx(), batch))
        }
        other => code(other),
    };
    let mut t = core.new_session_transaction();
    let mut txn = Vec::new();
    for (path, sql) in [
        ("txn entry outside BEGIN", "SELECT id FROM pt".to_string()),
        ("begin", "BEGIN".to_string()),
        ("txn read", "SELECT id FROM pt".to_string()),
        (
            "txn first write",
            format!("INSERT INTO pt (id, n) VALUES ({}, 1)", id + 2000),
        ),
        ("txn read with writer", "SELECT id FROM pt".to_string()),
    ] {
        txn.push((path, code(core.execute_sql_in_txn(&ctx(), s, &mut t, &sql))));
    }
    let txn_copy = match core.begin_copy_in_txn(&ctx(), s, &mut t, "COPY pt (id, n) FROM STDIN") {
        Ok(CopyPlan::From(mut copy)) => {
            copy.feed(format!("{}\t1\n", id + 3000).as_bytes())
                .expect("feed");
            let batch = copy.finish().expect("finish");
            code(core.commit_copy_in_txn_in_session(&ctx(), s, &mut t, batch))
        }
        other => code(other),
    };
    txn.push(("txn copy", txn_copy));
    txn.push((
        "commit",
        code(core.execute_sql_in_txn(&ctx(), s, &mut t, "COMMIT")),
    ));
    let mut out = vec![
        ("select", select),
        ("insert", insert),
        ("extended", code(extended)),
        ("copy", copy),
        ("set role", run(core, s, "SET ROLE sw")),
        ("reset role", run(core, s, "RESET ROLE")),
    ];
    out.extend(txn);
    out
}

#[test]
fn a_renamed_or_nameless_role_is_scanned_only_once() {
    for (label, name) in [("renamed", Some("victim")), ("nameless", None)] {
        let (core, _g) = world("sql4731-renamed");
        let mut s = victim(name);
        if name.is_some() {
            admin(&core, "ALTER ROLE victim RENAME TO renamed");
        }
        let (first, scans) = test_scans::during(|| paths(&core, &mut s, 1));
        assert!(
            first.iter().all(|(_, got)| got == "ok"),
            "{label}: {first:?}"
        );
        assert_eq!(scans, 1, "{label}");
        let (again, scans) = test_scans::during(|| paths(&core, &mut s, 2));
        assert!(
            again.iter().all(|(_, got)| got == "ok"),
            "{label}: {again:?}"
        );
        assert_eq!(scans, 0, "{label}");
        // 別のセッションも同じ覚えを使う。
        let (_, scans) = test_scans::during(|| paths(&core, &mut victim(name), 3));
        assert_eq!(scans, 0, "{label}");
        // もう一度改名すると、1 回だけ走査し直す。
        admin(
            &core,
            if name.is_some() {
                "ALTER ROLE renamed RENAME TO again"
            } else {
                "ALTER ROLE victim RENAME TO again"
            },
        );
        let (_, scans) = test_scans::during(|| paths(&core, &mut s, 4));
        assert_eq!(scans, 1, "{label}");
    }
}

#[test]
fn a_dropped_role_is_scanned_only_once() {
    for name in [Some("victim"), None] {
        let (core, _g) = world("sql4731-dropped");
        let mut s = victim(name);
        admin(&core, "REVOKE sw FROM victim");
        admin(&core, "DROP ROLE victim");
        let (first, scans) = test_scans::during(|| run(&core, &mut s, "SELECT id FROM pt"));
        assert_eq!((first.as_str(), scans), ("42501", 1));
        let (again, scans) = test_scans::during(|| paths(&core, &mut s, 1));
        // `RESET ROLE` とトランザクション制御は削除されたロールでも通る。拒否で失敗した Tx の後続は `25P02`。
        assert!(
            again.iter().all(|(path, got)| {
                got == "42501" || got == "25P02" || ["reset role", "begin", "commit"].contains(path)
            }),
            "{again:?}"
        );
        assert_eq!(scans, 0);
    }
}

/// `SET ROLE` の切り替え先が改名・削除されても、走査は 1 回だけ。
#[test]
fn a_renamed_or_dropped_switched_role_is_scanned_only_once() {
    for (changes, expected) in [
        (&["ALTER ROLE sw RENAME TO sw2"][..], "ok"),
        (&["REVOKE sw FROM victim", "DROP ROLE sw"][..], "42501"),
    ] {
        let (core, _g) = world("sql4731-switched");
        let mut s = victim(Some("victim"));
        assert_eq!(run(&core, &mut s, "SET ROLE sw"), "ok");
        for sql in changes {
            admin(&core, sql);
        }
        for scans in [1, 0] {
            let got = test_scans::during(|| run(&core, &mut s, "SELECT id FROM pt"));
            assert_eq!((got.0.as_str(), got.1), (expected, scans), "{changes:?}");
        }
    }
}

#[test]
fn a_recreated_name_does_not_pass_for_the_remembered_role() {
    let (core, _g) = world("sql4731-recreated");
    let mut s = victim(Some("victim"));
    admin(&core, "ALTER ROLE victim RENAME TO renamed");
    assert_eq!(run(&core, &mut s, "SELECT id FROM pt"), "ok");
    admin(&core, "REVOKE sw FROM renamed");
    admin(&core, "DROP ROLE renamed");
    let mut unbound = SessionState::default();
    unbound.allow_ddl();
    for sql in ["CREATE ROLE renamed", "CREATE ROLE victim"] {
        assert_eq!(run(&core, &mut unbound, sql), "ok", "{sql}");
    }
    assert_eq!(run(&core, &mut s, "SELECT id FROM pt"), "42501");
    assert_eq!(run(&core, &mut s, "SELECT id FROM pt"), "42501");
}

/// 書き込みトランザクションで分かった不在と名前は覚えない。払い出し前の ID の不在も覚えない。SQL では自分の
/// 使用中のロールを削除・改名できないため、カタログの関数を直接呼ぶ。
#[test]
fn only_committed_and_allocated_ids_are_remembered() {
    let (core, _g) = world("sql4731-writer");
    let memo = RoleIdMemo::default();
    let exists_in_writer = |name: &str| {
        let write = core.storage.db().begin_write().expect("write");
        {
            let mut roles = write.open_table(ROLES_TABLE).expect("roles");
            let blob = roles
                .remove((TENANT, "victim"))
                .expect("remove")
                .map(|v| v.value().to_vec())
                .expect("victim");
            if !name.is_empty() {
                roles
                    .insert((TENANT, name), blob.as_slice())
                    .expect("insert");
            }
        }
        let found = role_exists_in_txn(&write, TENANT, 1, None, Some(&memo)).expect("exists");
        write.abort().expect("abort");
        found
    };
    let exists = |id: u64| {
        let read = core.storage.db().begin_read().expect("read");
        test_scans::during(|| {
            role_exists_in_txn(&read, TENANT, id, None, Some(&memo)).expect("exists")
        })
    };
    assert!(!exists_in_writer(""));
    assert!(exists_in_writer("moved"));
    // どちらも覚えていないので、確定済みの確認は走査して実在を返す。
    assert_eq!(exists(1), (true, 1));
    assert_eq!(exists(1), (true, 0));
    assert_eq!(exists(99), (false, 1));
    assert_eq!(exists(99), (false, 1));
    // 次に払い出される ID（この準備では 4）も、払い出し前なので覚えない。
    assert_eq!(exists(4), (false, 1));
    assert_eq!(exists(4), (false, 1));
}

/// 削除済みと覚えた後でも、ロール表を読めなければ `XX000`（名前の有無の両方）。名前を持たないセッションは 1 件引きを
/// 通らないので、覚えの側の確認が読み取りの失敗を返す。
#[test]
fn an_unreadable_role_table_is_not_answered_from_memory() {
    for name in [Some("victim"), None] {
        let (core, _g) = world("sql4731-unreadable");
        let mut s = victim(name);
        admin(&core, "REVOKE sw FROM victim");
        admin(&core, "DROP ROLE victim");
        assert_eq!(run(&core, &mut s, "SELECT id FROM pt"), "42501");
        let write = core.storage.db().begin_write().expect("write");
        assert!(write.delete_table(ROLES_TABLE).expect("delete"));
        write
            .open_table(TableDefinition::<u64, u64>::new("roles"))
            .expect("redefine");
        write.commit().expect("commit");
        assert_eq!(run(&core, &mut s, "SELECT id FROM pt"), "XX000", "{name:?}");
    }
}

/// 別のロールの行が読めないとき、覚えが当たる確認は走査しない（改名後は ID の一致を確かめて通り、削除済みは `42501`）。
/// 覚えが無ければ走査して `XX000`。
// intentional: docs/design/role-privilege-model.md
#[test]
fn a_remembered_role_is_answered_without_reading_other_rows() {
    for (changes, remembered) in [
        (&["ALTER ROLE victim RENAME TO renamed"][..], "ok"),
        (&["REVOKE sw FROM victim", "DROP ROLE victim"][..], "42501"),
    ] {
        let (core, guard) = world("sql4731-other-row");
        let mut unbound = SessionState::default();
        unbound.allow_ddl();
        assert_eq!(run(&core, &mut unbound, "CREATE ROLE other"), "ok");
        let mut s = victim(Some("victim"));
        for sql in changes {
            admin(&core, sql);
        }
        assert_eq!(run(&core, &mut s, "SELECT id FROM pt"), remembered);
        let write = core.storage.db().begin_write().expect("write");
        write
            .open_table(ROLES_TABLE)
            .expect("roles")
            .insert((TENANT, "other"), [0xff_u8].as_slice())
            .expect("corrupt");
        write.commit().expect("commit");
        assert_eq!(run(&core, &mut s, "SELECT id FROM pt"), remembered);
        // 開き直すと覚えは無い。
        drop(core);
        let storage = Storage::open(&guard.0).expect("reopen");
        let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
        assert_eq!(
            run(&core, &mut s, "SELECT id FROM pt"),
            "XX000",
            "{changes:?}"
        );
    }
}
