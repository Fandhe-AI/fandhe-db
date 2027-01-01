//! セッションに束縛したロールが別のセッションに削除された後の拒否（Issue #4713。SQL-39・SQL-40・RLS-12 の
//! ポインタ。設計記録: `docs/design/role-privilege-model.md` の「Issue #4713 実装記録」）。
//!
//! 固定する内容。
//! - 削除の確定の次の文から、主体の区分（DDL 権限・初期ロールの全権限・素のロール）に依らず固定の `42501`。
//! - `SET ROLE`・`RESET ROLE`・`DISCARD ALL`・トランザクション制御は通る。
//! - 判定はロール ID。同名で作り直したロールは別のロール、改名したロールは同じロール。
//! - ロールに束縛しないセッションは変わらない。

use engine::core::cursor_precedence::{CursorCheck, CursorTarget};
use engine::core::{CopyPlan, EngineCore};
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::mode::SessionState;
use engine::sql::transaction::{SessionTransaction, TransactionStatus};
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::temp_db::{unique_db_path, CleanupGuard};

const TENANT: &str = "alice";
const DENIED: &str = "42501";
const KINDS: [Kind; 3] = [Kind::Ddl, Kind::AllPrivileges, Kind::Plain];

#[derive(Debug, Clone, Copy)]
enum Kind {
    Ddl,
    AllPrivileges,
    Plain,
}

fn ctx() -> PolicyContext {
    PolicyContext::with_visibilities(TENANT, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

/// 専用のロール `root`（ID 3）に束縛した運用者（権限の付与に束縛ロールが要る）。
fn operator() -> SessionState {
    let mut s = SessionState::default();
    s.bind_role_ids(3, 3);
    s.allow_ddl();
    s.grant_bootstrap_all_privileges();
    assert!(s.bind_resolution_tenant(TENANT));
    s
}

/// `victim`（ID 1）に束縛したセッション。
fn victim(kind: Kind) -> SessionState {
    let mut s = SessionState::default();
    s.set_session_user("victim");
    s.bind_role_ids(1, 1);
    assert!(s.bind_resolution_tenant(TENANT));
    match kind {
        Kind::Ddl => s.allow_ddl(),
        Kind::AllPrivileges => s.grant_bootstrap_all_privileges(),
        Kind::Plain => {}
    }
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

fn step<'a>(
    core: &'a EngineCore,
    s: &mut SessionState,
    t: &mut SessionTransaction<'a>,
    sql: &str,
) -> String {
    code(core.execute_sql_in_txn(&ctx(), s, t, sql))
}

fn admin(core: &EngineCore, sql: &str) {
    assert_eq!(run(core, &mut operator(), sql), "ok", "{sql}");
}

/// 表の権限は `PUBLIC` への付与だけで、素のロールも削除の前は通る（拒否が権限の不足に由来しない）。
fn world(label: &str) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(label);
    let guard = CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    let mut unbound = SessionState::default();
    unbound.allow_ddl();
    for sql in ["CREATE ROLE victim", "CREATE ROLE sw", "CREATE ROLE root"] {
        assert_eq!(run(&core, &mut unbound, sql), "ok", "{sql}");
    }
    for sql in [
        "GRANT sw TO victim",
        "CREATE TABLE pt (id BIGINT PRIMARY KEY, n BIGINT)",
        "INSERT INTO pt (id, n) VALUES (1, 1), (2, 2)",
        "GRANT SELECT, INSERT, UPDATE, DELETE ON pt TO PUBLIC",
    ] {
        admin(&core, sql);
    }
    (core, guard)
}

const STATEMENTS: &[&str] = &[
    "SELECT 1",
    "SELECT id FROM pt",
    "INSERT INTO pt (id, n) VALUES (9, 9)",
    "UPDATE pt SET n = 5",
    "DELETE FROM pt",
    "CREATE TABLE made (id BIGINT PRIMARY KEY)",
    "CREATE ROLE made",
    "GRANT SELECT ON pt TO sw",
    "SHOW search_path",
    "SET search_path = public",
    // 解析に失敗する文も同じ応答。
    "SELECT id FROM missing",
    "SELECT missing FROM pt",
    "SELECT FROM WHERE",
    "not a statement",
];

#[test]
fn every_statement_is_refused_after_the_role_is_dropped() {
    let mut failures = Vec::new();
    for kind in KINDS {
        let (core, _g) = world("sql4713-statements");
        let mut s = victim(kind);
        assert_eq!(run(&core, &mut s, "SELECT id FROM pt"), "ok", "{kind:?}");
        admin(&core, "DROP ROLE victim");
        for sql in STATEMENTS {
            let mut check = |entry: &str, got: String| {
                if got != DENIED {
                    failures.push(format!("{kind:?} {entry} {sql}: {got}"));
                }
            };
            check("session", run(&core, &mut s, sql));
            let mut t = core.new_session_transaction();
            check("txn-idle", step(&core, &mut s, &mut t, sql));
            check(
                "parse",
                code(core.parse_sql_prepared_with_declared_in_session(&s, sql, &[])),
            );
        }
        for sql in ["COPY pt TO STDOUT", "COPY pt (id, n) FROM STDIN"] {
            let got = code(core.begin_copy(&ctx(), &s, sql));
            assert_eq!(got, DENIED, "{kind:?} {sql}");
        }
        // 抜ける文と Tx の制御は通り、束縛ロールへ戻った後も拒否が続く。
        for sql in ["RESET ROLE", "DISCARD ALL"] {
            let mut t = core.new_session_transaction();
            assert_eq!(step(&core, &mut s, &mut t, sql), "ok", "{kind:?} {sql}");
        }
        assert_eq!(run(&core, &mut s, "SELECT 1"), DENIED, "{kind:?}");
        let mut t = core.new_session_transaction();
        for end in ["COMMIT", "ROLLBACK"] {
            assert_eq!(step(&core, &mut s, &mut t, "BEGIN"), "ok", "{kind:?}");
            assert_eq!(step(&core, &mut s, &mut t, end), "ok", "{kind:?} {end}");
        }
        assert_eq!(run(&core, &mut operator(), "SELECT id FROM made"), "42P01");
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn prepared_statements_cursors_and_open_transactions_are_refused() {
    for kind in KINDS {
        let (core, _g) = world("sql4713-prepared");
        let mut s = victim(kind);
        let prepared = core
            .parse_sql_prepared_with_declared_in_session(&s, "SELECT id FROM pt", &[])
            .expect("parse");
        let parsed = core
            .bind_prepared_in_session(&s, &prepared, &[])
            .expect("bind");
        let mut held = core.new_session_transaction();
        let mut t = core.new_session_transaction();
        for sql in [
            "BEGIN",
            "DECLARE h CURSOR WITH HOLD FOR SELECT id FROM pt",
            "COMMIT",
        ] {
            assert_eq!(step(&core, &mut s, &mut held, sql), "ok", "{sql}");
        }
        for sql in [
            "BEGIN",
            "DECLARE c CURSOR FOR SELECT id FROM pt",
            "FETCH 1 FROM c",
        ] {
            assert_eq!(step(&core, &mut s, &mut t, sql), "ok", "{sql}");
        }

        admin(&core, "DROP ROLE victim");

        assert_eq!(step(&core, &mut s, &mut held, "FETCH 1 FROM h"), DENIED);
        assert_eq!(step(&core, &mut s, &mut t, "FETCH 1 FROM c"), DENIED);
        assert_eq!(t.status(), TransactionStatus::Failed, "{kind:?}");
        assert_eq!(step(&core, &mut s, &mut t, "ROLLBACK"), "ok");
        assert_eq!(
            code(core.bind_prepared_in_session(&s, &prepared, &[])),
            DENIED
        );
        assert_eq!(
            code(core.describe_prepared_in_session(&s, &prepared)),
            DENIED
        );
        assert_eq!(
            code(core.execute_parsed_in_session(&ctx(), &mut s, &parsed)),
            DENIED
        );
        let mut fresh = core.new_session_transaction();
        assert_eq!(
            code(core.execute_prepared_in_txn(&ctx(), &mut s, &mut fresh, &prepared, &parsed)),
            DENIED,
            "{kind:?}"
        );
    }
}

/// 明示 Tx の中でも、削除の確定の次の文から拒否する（Tx の読み取り時点に固定しない）。
#[test]
fn an_open_transaction_refuses_the_next_statement() {
    for kind in KINDS {
        for first in [
            "SELECT id FROM pt",
            "INSERT INTO pt (id, n) VALUES (9, 9)",
            "CREATE TABLE in_tx (id BIGINT PRIMARY KEY)",
        ] {
            let (core, _g) = world("sql4713-open-tx");
            let mut s = victim(kind);
            let mut t = core.new_session_transaction();
            assert_eq!(step(&core, &mut s, &mut t, "BEGIN"), "ok");
            assert_eq!(step(&core, &mut s, &mut t, "SELECT id FROM pt"), "ok");
            admin(&core, "DROP ROLE victim");
            assert_eq!(
                step(&core, &mut s, &mut t, first),
                DENIED,
                "{kind:?} {first}"
            );
            assert_eq!(step(&core, &mut s, &mut t, "ROLLBACK"), "ok");
            let seen = run(&core, &mut operator(), "SELECT id FROM in_tx");
            assert_eq!(seen, "42P01", "{kind:?} {first}");
        }
    }
}

/// 値の束縛の誤り・解析の誤り・一時表でも、削除されたロールへの応答は同じ。
#[test]
fn failed_bind_failed_parse_and_temp_tables_answer_alike() {
    for kind in KINDS {
        let (core, _g) = world("sql4713-failed");
        let mut s = victim(kind);
        let prepared = core
            .parse_sql_prepared_with_declared_in_session(&s, "SELECT id FROM pt WHERE id = $1", &[])
            .expect("parse");
        let mut temp = core.new_session_transaction();
        for sql in [
            "CREATE TEMP TABLE tmp (id BIGINT PRIMARY KEY)",
            "INSERT INTO tmp (id) VALUES (1)",
        ] {
            assert_eq!(step(&core, &mut s, &mut temp, sql), "ok", "{kind:?} {sql}");
        }
        let mut t = core.new_session_transaction();
        assert_eq!(step(&core, &mut s, &mut t, "BEGIN"), "ok");
        admin(&core, "DROP ROLE victim");
        let bad = [Some(b"not a number".to_vec())];
        assert_eq!(
            code(core.bind_prepared_in_session(&s, &prepared, &bad)),
            DENIED,
            "{kind:?}"
        );
        assert_eq!(step(&core, &mut s, &mut t, "SELECT FROM WHERE"), DENIED);
        assert_eq!(step(&core, &mut s, &mut t, "ROLLBACK"), "ok");
        for sql in [
            "SELECT id FROM tmp",
            "INSERT INTO tmp (id) VALUES (2)",
            "UPDATE tmp SET id = 3",
        ] {
            assert_eq!(run(&core, &mut s, sql), DENIED, "{kind:?} {sql}");
            assert_eq!(
                step(&core, &mut s, &mut temp, sql),
                DENIED,
                "{kind:?} {sql}"
            );
        }
    }
}

/// `ctx` を受け取らない Parse は解決テナントで実在を確かめる。束縛しているのに解決テナントが無ければ拒否する。
#[test]
fn parse_without_a_resolution_tenant_is_refused_for_a_bound_session() {
    for kind in KINDS {
        let (core, _g) = world("sql4713-no-tenant");
        let mut s = victim(kind);
        let sql = "SELECT id FROM pt";
        let parse =
            |s: &SessionState| code(core.parse_sql_prepared_with_declared_in_session(s, sql, &[]));
        assert_eq!(parse(&s), "ok", "{kind:?}");
        s = SessionState::default();
        s.bind_role_ids(1, 1);
        assert_eq!(parse(&s), DENIED, "{kind:?}");
    }
}

/// HTTP 表層が使う bound API。ACL を見ない主体（DDL 権限・全権限）でも、束縛（`bind`）より前に拒否する。
#[test]
fn bound_entries_refuse_before_binding() {
    let never = || SqlSurfaceError::InFailedSqlTransaction;
    for kind in KINDS {
        let (core, _g) = world("sql4713-bound");
        let s = victim(kind);
        let c = ctx();
        let read = |core: &EngineCore| {
            [
                code(core.execute_bound_scan_in_session(&c, &s, "pt", |_, _| Err(never()))),
                code(core.execute_bound_scan_page_in_session(&c, &s, "pt", |_, _| Err(never()))),
                code(core.execute_bound_aggregate_in_session(&c, &s, "pt", |_, _| Err(never()))),
                code(core.execute_bound_search_in_session(&c, &s, "pt", |_, _| Err(never()))),
                code(core.explain_bound_scan_in_session(&c, &s, "pt", |_, _| Err(never()))),
                code(core.explain_bound_aggregate_in_session(&c, &s, "pt", |_, _| Err(never()))),
                // 存在しない表も同じ応答。
                code(core.execute_bound_scan_in_session(&c, &s, "missing", |_, _| Err(never()))),
            ]
        };
        let write = |core: &EngineCore| {
            [
                code(core.execute_bound_insert_in_session(&c, &s, "pt", 1, None, |_| Err(never()))),
                code(
                    core.execute_bound_update_in_session(&c, &s, "pt", &["n"], None, |_| {
                        Err(never())
                    }),
                ),
                code(
                    core.execute_bound_insert_in_session(&c, &s, "missing", 1, None, |_| {
                        Err(never())
                    }),
                ),
            ]
        };
        assert!(read(&core)[0] != DENIED, "{kind:?}: before the drop");
        if !matches!(kind, Kind::Plain) {
            for got in write(&core) {
                assert_ne!(got, DENIED, "{kind:?}: before the drop");
            }
        }
        admin(&core, "DROP ROLE victim");
        for got in read(&core).iter().chain(write(&core).iter()) {
            assert_eq!(got, DENIED, "{kind:?}");
        }
    }
}

/// カーソルの確認だけの入口（wire の Bind・Describe が呼ぶ）も、削除されたロールを拒否する。
#[test]
fn cursor_operation_checks_refuse_a_dropped_role() {
    for kind in KINDS {
        let (core, _g) = world("sql4713-cursor-check");
        let s = victim(kind);
        let mut t = core.new_session_transaction();
        let mut check = || {
            let target = CursorTarget {
                name: "missing",
                bound: None,
            };
            code(core.check_cursor_operation_in_txn(
                &ctx(),
                &s,
                &mut t,
                CursorCheck::DescribeStatement,
                &target,
            ))
        };
        assert_eq!(check(), "ok", "{kind:?}: before the drop");
        admin(&core, "DROP ROLE victim");
        assert_eq!(check(), DENIED, "{kind:?}");
    }
}

/// 削除の後の `SET ROLE <名前>` は、名前の有無に依らず同じ応答（`SET ROLE NONE`・`RESET ROLE` は通る）。
#[test]
fn set_role_answers_alike_for_any_name_after_the_drop() {
    for kind in KINDS {
        let (core, _g) = world("sql4713-set-role-name");
        let mut s = victim(kind);
        assert_eq!(run(&core, &mut s, "SET ROLE missing"), "42704", "{kind:?}");
        let mut t = core.new_session_transaction();
        assert_eq!(step(&core, &mut s, &mut t, "BEGIN"), "ok");
        admin(&core, "DROP ROLE victim");
        for sql in ["SET ROLE sw", "SET ROLE missing"] {
            assert_eq!(step(&core, &mut s, &mut t, sql), DENIED, "{kind:?} {sql}");
            assert_eq!(step(&core, &mut s, &mut t, "ROLLBACK"), "ok");
            assert_eq!(run(&core, &mut s, sql), DENIED, "{kind:?} {sql}");
            assert_eq!(step(&core, &mut s, &mut t, "BEGIN"), "ok");
        }
        for sql in ["SET ROLE NONE", "RESET ROLE"] {
            assert_eq!(run(&core, &mut s, sql), "ok", "{kind:?} {sql}");
        }
    }
}

/// `session_user` が識別子の形でない組み込み利用でも、ロールは ID で確かめる。
#[test]
fn a_session_user_outside_the_identifier_rule_is_not_used_as_a_name() {
    for kind in KINDS {
        let (core, _g) = world("sql4713-login-name");
        let mut s = victim(kind);
        s.set_session_user("a@b");
        assert_eq!(run(&core, &mut s, "SELECT id FROM pt"), "ok", "{kind:?}");
        admin(&core, "DROP ROLE victim");
        assert_eq!(run(&core, &mut s, "SELECT id FROM pt"), DENIED, "{kind:?}");
    }
}

/// 行を書かないまま占有を持つ区間で `SET ROLE <名前>` を流しても、`SAVEPOINT` へ戻れる。
#[test]
fn savepoints_stay_usable_after_set_role_in_the_transaction() {
    let mut failures = Vec::new();
    for switched in [false, true] {
        let (core, _g) = world("sql4713-savepoint-set-role");
        let mut s = victim(Kind::Plain);
        if switched {
            assert_eq!(run(&core, &mut s, "SET ROLE sw"), "ok");
        }
        let mut t = core.new_session_transaction();
        for sql in [
            "SELECT id FROM pt FOR UPDATE",
            "BEGIN",
            "SET ROLE sw",
            "SAVEPOINT p",
            "SELECT id FROM pt",
            "ROLLBACK TO SAVEPOINT p",
            "COMMIT",
        ] {
            let got = section_step(&core, &mut s, &mut t, sql);
            if got != "ok" {
                failures.push(format!("switched={switched} {sql}: {got}"));
                break;
            }
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

/// ビューを読み書きする文も、所有者の権限の判定より先にロールの実在を確かめる（文言まで表を読まない文と同じ）。
#[test]
fn statements_through_views_answer_like_any_statement_after_the_drop() {
    let answer = |r: Result<SqlOutcome, SqlSurfaceError>| match r {
        Ok(_) => "ok".to_string(),
        Err(e) => format!("{} {}", e.wire_code(), e.client_message()),
    };
    for kind in KINDS {
        let (core, _g) = world("sql4713-view");
        for sql in [
            "CREATE TABLE hidden (id BIGINT PRIMARY KEY)",
            "CREATE VIEW readable AS SELECT id FROM pt",
            "CREATE VIEW owner_denied AS SELECT id FROM hidden",
            "GRANT SELECT, INSERT, UPDATE, DELETE ON readable TO PUBLIC",
            "GRANT SELECT, INSERT, UPDATE, DELETE ON owner_denied TO PUBLIC",
            "ALTER VIEW owner_denied OWNER TO sw",
        ] {
            admin(&core, sql);
        }
        let mut s = victim(kind);
        let autocommit =
            |s: &mut SessionState, sql: &str| answer(core.execute_sql_in_session(&ctx(), s, sql));
        assert_eq!(autocommit(&mut s, "SELECT id FROM readable"), "ok");
        let owner_denied = autocommit(&mut s, "SELECT id FROM owner_denied");
        assert!(owner_denied.starts_with(DENIED), "{kind:?}: {owner_denied}");
        admin(&core, "DROP ROLE victim");
        let dropped = autocommit(&mut s, "SELECT 1");
        assert!(dropped.starts_with(DENIED), "{kind:?}: {dropped}");
        assert_ne!(dropped, owner_denied, "{kind:?}");
        let mut t = core.new_session_transaction();
        for view in ["readable", "owner_denied", "missing"] {
            for sql in [
                format!("SELECT id FROM {view}"),
                format!("INSERT INTO {view} (id) VALUES (9)"),
                format!("UPDATE {view} SET id = 9"),
                format!("DELETE FROM {view}"),
                format!("CREATE TABLE copied AS SELECT id FROM {view}"),
            ] {
                assert_eq!(autocommit(&mut s, &sql), dropped, "{kind:?} {sql}");
                let mut step =
                    |sql: &str| answer(core.execute_sql_in_txn(&ctx(), &mut s, &mut t, sql));
                assert_eq!(step("BEGIN"), "ok");
                assert_eq!(step(&sql), dropped, "{kind:?} in transaction: {sql}");
                assert_eq!(step("ROLLBACK"), "ok");
            }
            let sql = format!("SELECT id FROM {view}");
            let parsed = match core.parse_sql_prepared_with_declared_in_session(&s, &sql, &[]) {
                Ok(_) => "ok".to_string(),
                Err(e) => format!("{} {}", e.wire_code(), e.client_message()),
            };
            assert_eq!(parsed, dropped, "{kind:?} parse {view}");
        }
    }
}

/// 行のある `COPY` の確定の後も、その前に置いた `SAVEPOINT` へ戻れる。
#[test]
fn copy_commit_can_be_rolled_back_to_an_earlier_savepoint() {
    let (core, _g) = world("sql4713-copy-savepoint");
    let mut s = victim(Kind::Plain);
    let mut t = core.new_session_transaction();
    ok(&core, &mut s, &mut t, "BEGIN");
    ok(&core, &mut s, &mut t, "SAVEPOINT p");
    let sql = "COPY pt (id, n) FROM STDIN";
    let Ok(CopyPlan::From(mut copy)) = core.begin_copy_in_txn(&ctx(), &s, &mut t, sql) else {
        panic!("expected COPY FROM");
    };
    copy.feed(b"9\t9\n").expect("feed");
    let batch = copy.finish().expect("finish");
    let committed = core.commit_copy_in_txn_in_session(&ctx(), &mut s, &mut t, batch);
    assert_eq!(code(committed), "ok");
    ok(&core, &mut s, &mut t, "ROLLBACK TO SAVEPOINT p");
    ok(&core, &mut s, &mut t, "COMMIT");
    // 取り消した行は残らないので、同じ主キーを入れられる。
    let insert = "INSERT INTO pt (id, n) VALUES (9, 9)";
    assert_eq!(run(&core, &mut s, insert), "ok");
}

/// 同じ Tx の付与・剥奪は、`COPY` の確定の権限の判定に反映する。データの無い `COPY` は受け付けず、
/// `SAVEPOINT` を壊さない。
#[test]
fn copy_commit_sees_privilege_changes_of_the_transaction() {
    for change in ["revoke", "grant"] {
        let (core, _g) = world("sql4713-copy-acl");
        let mut s = victim(Kind::Plain);
        let mut op = operator();
        let mut t = core.new_session_transaction();
        assert_eq!(step(&core, &mut s, &mut t, "BEGIN"), "ok");
        let table = if change == "revoke" {
            "pt"
        } else {
            admin(
                &core,
                "CREATE TABLE locked (id BIGINT PRIMARY KEY, n BIGINT)",
            );
            let grant = "GRANT INSERT ON locked TO PUBLIC";
            assert_eq!(step(&core, &mut op, &mut t, grant), "ok");
            "locked"
        };
        let sql = format!("COPY {table} (id, n) FROM STDIN");
        let mut copy = match core.begin_copy_in_txn(&ctx(), &s, &mut t, &sql) {
            Ok(CopyPlan::From(copy)) => copy,
            other => panic!("{change}: {}", code(other.map(|_| ()))),
        };
        copy.feed(b"9\t9\n").expect("feed");
        let batch = copy.finish().expect("finish");
        if change == "revoke" {
            let revoke = "REVOKE INSERT ON pt FROM PUBLIC";
            assert_eq!(step(&core, &mut op, &mut t, revoke), "ok");
        }
        let got = code(core.commit_copy_in_txn_in_session(&ctx(), &mut s, &mut t, batch));
        let want = if change == "revoke" { DENIED } else { "ok" };
        assert_eq!(got, want, "{change}");
    }

    let (core, _g) = world("sql4713-copy-empty");
    let mut s = victim(Kind::Plain);
    let mut t = core.new_session_transaction();
    for sql in ["SELECT id FROM pt FOR UPDATE", "BEGIN"] {
        assert_eq!(section_step(&core, &mut s, &mut t, sql), "ok", "{sql}");
    }
    let sql = "COPY pt (id, n) FROM STDIN";
    let Ok(CopyPlan::From(copy)) = core.begin_copy_in_txn(&ctx(), &s, &mut t, sql) else {
        panic!("expected COPY FROM");
    };
    assert_eq!(code(copy.finish()), "22000");
    for sql in [
        "SAVEPOINT p",
        "SELECT id FROM pt",
        "ROLLBACK TO SAVEPOINT p",
        "COMMIT",
    ] {
        assert_eq!(section_step(&core, &mut s, &mut t, sql), "ok", "{sql}");
    }
}

#[test]
fn a_recreated_role_is_a_different_role_and_a_renamed_role_is_the_same() {
    for kind in KINDS {
        let (core, _g) = world("sql4713-identity");
        let mut s = victim(kind);
        admin(&core, "ALTER ROLE victim RENAME TO renamed");
        assert_eq!(run(&core, &mut s, "SELECT id FROM pt"), "ok", "{kind:?}");
        admin(&core, "DROP ROLE renamed");
        admin(&core, "CREATE ROLE victim");
        admin(&core, "GRANT SELECT ON pt TO victim");
        assert_eq!(run(&core, &mut s, "SELECT id FROM pt"), DENIED, "{kind:?}");
    }
}

/// `SET ROLE` で切り替え中にセッションロールだけが削除された場合も拒否する。
#[test]
fn a_dropped_session_role_is_refused_while_switched() {
    for kind in KINDS {
        let (core, _g) = world("sql4713-switched");
        let mut s = victim(kind);
        assert_eq!(run(&core, &mut s, "SET ROLE sw"), "ok");
        assert_eq!(run(&core, &mut s, "SELECT id FROM pt"), "ok");
        admin(&core, "DROP ROLE victim");
        for sql in ["SELECT id FROM pt", "SELECT 1", "SELECT FROM WHERE"] {
            assert_eq!(run(&core, &mut s, sql), DENIED, "{kind:?} {sql}");
        }
        assert_eq!(run(&core, &mut s, "SET ROLE sw"), DENIED, "{kind:?}");
        assert_eq!(run(&core, &mut s, "RESET ROLE"), "ok", "{kind:?}");
        assert_eq!(run(&core, &mut s, "SELECT id FROM pt"), DENIED, "{kind:?}");
    }
}

#[test]
fn sessions_without_a_role_are_unchanged() {
    let (core, _g) = world("sql4713-unbound");
    let mut op = SessionState::default();
    op.allow_ddl();
    assert!(op.bind_resolution_tenant(TENANT));
    let mut plain = SessionState::default();
    assert!(plain.bind_resolution_tenant(TENANT));
    admin(&core, "DROP ROLE victim");
    admin(&core, "DROP ROLE sw");
    for s in [&mut op, &mut plain] {
        assert_eq!(run(&core, s, "SELECT id FROM pt"), "ok");
        match core.begin_copy(&ctx(), s, "COPY pt TO STDOUT") {
            Ok(CopyPlan::To(..)) => {}
            other => panic!("expected COPY TO: {}", code(other.map(|_| ()))),
        }
    }
    assert_eq!(
        run(&core, &mut op, "CREATE TABLE still (id BIGINT PRIMARY KEY)"),
        "ok"
    );
}

/// 拡張クエリの `Sync` 区間の中の 1 文（区間が無ければ開く）。
fn section_step<'a>(
    core: &'a EngineCore,
    s: &mut SessionState,
    t: &mut SessionTransaction<'a>,
    sql: &str,
) -> String {
    code((|| {
        let prepared = core.parse_sql_prepared_with_declared_in_txn(s, t, sql, &[])?;
        if !t.is_implicit_active() && t.status() == TransactionStatus::Idle {
            let parsed = core.bind_prepared_in_txn(s, t, &prepared, &[])?;
            core.begin_sync_section_transaction(t, &s.clone(), &parsed)?;
        }
        let parsed = core.bind_prepared_in_txn(s, t, &prepared, &[])?;
        core.execute_prepared_in_txn(&ctx(), s, t, &prepared, &parsed)
    })())
}

/// 占有を持ったまま文の入口でロールを確かめても、`SAVEPOINT` へ戻れる（束縛だけ・`SET ROLE` 中の両方）。
#[test]
fn savepoints_stay_usable_while_the_role_is_checked() {
    let mut failures = Vec::new();
    for switched in [false, true] {
        for entry in ["explicit", "section"] {
            let (core, _g) = world("sql4713-savepoint");
            let mut s = victim(Kind::Plain);
            if switched {
                assert_eq!(run(&core, &mut s, "SET ROLE sw"), "ok");
            }
            let mut t = core.new_session_transaction();
            let statements = [
                ("SELECT id FROM pt", "ok"),
                ("BEGIN", "ok"),
                ("SAVEPOINT p", "ok"),
                ("SELECT missing FROM pt", "42703"),
                ("ROLLBACK TO SAVEPOINT p", "ok"),
                ("SAVEPOINT q", "ok"),
                ("INSERT INTO pt (id, n) VALUES (9, 9)", "ok"),
                ("ROLLBACK TO SAVEPOINT q", "ok"),
                ("COMMIT", "ok"),
            ];
            for (sql, want) in statements {
                let got = if entry == "section" {
                    section_step(&core, &mut s, &mut t, sql)
                } else if entry == "explicit" && sql == "SELECT id FROM pt" {
                    continue;
                } else {
                    step(&core, &mut s, &mut t, sql)
                };
                if got != want {
                    failures.push(format!("switched={switched} {entry} {sql}: {got}"));
                    break;
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

fn ok<'a>(core: &'a EngineCore, s: &mut SessionState, t: &mut SessionTransaction<'a>, sql: &str) {
    assert_eq!(step(core, s, t, sql), "ok", "{sql}");
}

/// この Tx がロールの定義を変えた後は write txn の側で確かめ、`ROLLBACK TO` で戻した後は確定済みへ戻る。
#[test]
fn role_changes_in_the_transaction_are_seen_by_the_check() {
    let (core, _g) = world("sql4713-own-tx");
    let mut op = operator();
    let mut user = victim(Kind::Plain);
    let mut t = core.new_session_transaction();
    ok(&core, &mut op, &mut t, "BEGIN");
    ok(&core, &mut op, &mut t, "SAVEPOINT before_drop");
    ok(&core, &mut op, &mut t, "DROP ROLE victim");
    // 同じ Tx を別のロールのセッションで使う（削除は未確定）。
    assert_eq!(step(&core, &mut user, &mut t, "SELECT id FROM pt"), DENIED);
    ok(&core, &mut op, &mut t, "ROLLBACK TO SAVEPOINT before_drop");
    ok(&core, &mut user, &mut t, "SELECT id FROM pt");
    ok(&core, &mut user, &mut t, "SAVEPOINT after_check");
    ok(
        &core,
        &mut user,
        &mut t,
        "ROLLBACK TO SAVEPOINT after_check",
    );

    // 確定済みに居る切り替え先を、同じ Tx で削除する。
    ok(&core, &mut op, &mut t, "SAVEPOINT before_target_drop");
    ok(&core, &mut user, &mut t, "SET ROLE sw");
    ok(&core, &mut op, &mut t, "DROP ROLE sw");
    assert_eq!(step(&core, &mut user, &mut t, "SELECT id FROM pt"), DENIED);
    ok(
        &core,
        &mut op,
        &mut t,
        "ROLLBACK TO SAVEPOINT before_target_drop",
    );
    ok(&core, &mut user, &mut t, "SELECT id FROM pt");
    ok(&core, &mut user, &mut t, "RESET ROLE");

    // 同じ Tx で作って切り替えたロール。作成を取り消すと拒否する。
    ok(&core, &mut op, &mut t, "SAVEPOINT before_create");
    ok(&core, &mut op, &mut t, "CREATE ROLE made");
    ok(&core, &mut op, &mut t, "GRANT made TO root");
    ok(&core, &mut op, &mut t, "SET ROLE made");
    ok(&core, &mut op, &mut t, "SELECT id FROM pt");
    ok(
        &core,
        &mut op,
        &mut t,
        "ROLLBACK TO SAVEPOINT before_create",
    );
    ok(&core, &mut op, &mut t, "SELECT id FROM pt");
    ok(&core, &mut op, &mut t, "ROLLBACK");
}
