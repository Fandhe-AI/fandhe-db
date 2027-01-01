//! 束縛ロールの削除（Issue #4713。SQL-39・RLS-12 のポインタ）のうち、crate の内側で固定する 2 点。
//!
//! - セッションを受け取る公開入口の一覧。占有を取らない読み取りの実在確認は型で強制されないため、入口ごとに
//!   確認へ至る呼び出し（または要らない理由）を表に持つ。表に無い入口と、呼び出しが消えた入口で落ちる。
//! - 占有を待つ間の削除（`test-sync-points`）。

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// `(関数, 本体が必ず呼ぶ関数)`。右辺をたどると実在確認（[`CHECKS`]）に至る。
const CHECKED: &[(&str, &str)] = &[
    (
        "require_session_role_exists",
        "require_switched_role_exists",
    ),
    (
        "check_cursor_operation_in_txn",
        "require_switched_role_exists",
    ),
    ("refresh_prepared_in_txn", "refresh_prepared_in_txn_at"),
    ("refresh_prepared_in_txn_at", "require_switched_role_in_txn"),
    (
        "execute_parsed_in_session",
        "execute_parsed_in_session_unscrubbed",
    ),
    (
        "execute_parsed_in_session_unscrubbed",
        "execute_parsed_in_session_inner",
    ),
    (
        "execute_parsed_in_session_inner",
        "require_switched_role_for",
    ),
    (
        "execute_sql_in_session",
        "execute_sql_in_session_unscrubbed",
    ),
    (
        "execute_sql_in_session_unscrubbed",
        "execute_parsed_in_session_inner",
    ),
    ("execute_sql_in_txn", "execute_sql_in_txn_unscrubbed"),
    (
        "execute_sql_in_txn_unscrubbed",
        "execute_parsed_in_txn_inner",
    ),
    ("execute_parsed_in_txn_inner", "dispatch_parsed_in_txn"),
    ("dispatch_parsed_in_txn", "require_switched_role_for"),
    ("execute_parsed_in_txn", "execute_parsed_in_txn_expecting"),
    (
        "execute_parsed_in_txn_expecting",
        "execute_parsed_in_txn_unscrubbed",
    ),
    (
        "execute_parsed_in_txn_unscrubbed",
        "execute_parsed_in_txn_inner",
    ),
    (
        "execute_prepared_in_txn",
        "execute_prepared_in_txn_expecting",
    ),
    (
        "execute_prepared_in_txn_expecting",
        "execute_prepared_in_txn_expecting_at",
    ),
    (
        "execute_prepared_in_txn_expecting_at",
        "execute_prepared_in_txn_with_identity_at",
    ),
    (
        "execute_prepared_in_txn_with_identity_at",
        "execute_prepared_in_txn_unscrubbed",
    ),
    (
        "execute_prepared_in_txn_unscrubbed",
        "execute_parsed_in_txn_inner",
    ),
    ("describe_prepared_in_session", "require_switched_role_for"),
    ("describe_parsed_in_session", "require_switched_role_for"),
    (
        "describe_prepared_in_txn",
        "describe_prepared_in_txn_observed",
    ),
    (
        "describe_prepared_in_txn_observed",
        "describe_prepared_in_txn_at",
    ),
    (
        "describe_prepared_in_txn_at",
        "require_switched_role_in_txn",
    ),
    ("describe_parsed_in_txn", "describe_parsed_in_txn_at"),
    ("describe_parsed_in_txn_at", "require_switched_role_in_txn"),
    (
        "check_current_role_for_portal_describe",
        "require_switched_role_in_txn",
    ),
    ("begin_copy", "require_switched_role_exists"),
    ("begin_copy_in_txn", "begin_copy_in_txn_with_pin"),
    ("begin_copy_in_txn_armed", "begin_copy_in_txn_with_pin"),
    ("begin_copy_in_txn_with_pin", "require_switched_role_exists"),
    (
        "commit_copy_in_txn_in_session",
        "require_switched_role_exists",
    ),
    (
        "parse_sql_prepared_with_declared_in_session",
        "require_switched_role_for",
    ),
    (
        "parse_sql_prepared_with_declared_in_txn",
        "parse_sql_prepared_with_declared_in_txn_unscrubbed",
    ),
    (
        "parse_sql_prepared_with_declared_in_txn_unscrubbed",
        "require_switched_role_in_txn",
    ),
    ("bind_prepared_in_session", "require_switched_role_for"),
    ("bind_prepared_in_txn", "bind_prepared_in_txn_impl"),
    ("bind_refreshed_in_txn", "bind_refreshed_in_txn_at"),
    ("bind_refreshed_in_txn_at", "bind_prepared_in_txn_impl"),
    ("bind_prepared_in_txn_impl", "require_switched_role_in_txn"),
    (
        "check_prepared_before_execute_at",
        "require_switched_role_in_txn",
    ),
    (
        "recheck_prepared_privileges_for_describe_in_txn",
        "require_switched_role_in_txn",
    ),
    ("begin_sync_section_transaction", "precheck_section_writer"),
    ("precheck_section_writer", "require_switched_role_for"),
    ("restore_definition", "restore_scrubbed"),
    ("restore_statement", "restore_scrubbed"),
    ("restore_scrubbed", "restore_definition_unscrubbed"),
    (
        "restore_definition_unscrubbed",
        "execute_parsed_in_session_inner",
    ),
    (
        "execute_bound_search_in_session",
        "execute_bound_search_with_index_metric_in_session",
    ),
    (
        "execute_bound_search_with_index_metric_in_session",
        "require_table_select_privilege",
    ),
    (
        "execute_bound_plan_search_in_session",
        "require_table_select_privilege",
    ),
    (
        "explain_bound_plan_in_session",
        "require_table_select_privilege",
    ),
    (
        "execute_bound_scan_in_session",
        "require_table_select_privilege",
    ),
    (
        "execute_bound_scan_page_in_session",
        "require_table_select_privilege",
    ),
    (
        "execute_bound_aggregate_in_session",
        "require_table_select_privilege",
    ),
    (
        "explain_bound_search_in_session",
        "explain_bound_search_with_index_metric_in_session",
    ),
    (
        "explain_bound_search_with_index_metric_in_session",
        "require_table_select_privilege",
    ),
    (
        "explain_bound_scan_in_session",
        "require_table_select_privilege",
    ),
    (
        "explain_bound_aggregate_in_session",
        "require_table_select_privilege",
    ),
    (
        "require_table_select_privilege",
        "require_session_role_exists",
    ),
    ("execute_bound_insert_in_session", "begin_bound_write"),
    (
        "execute_bound_insert_returning_in_session",
        "begin_bound_write",
    ),
    ("execute_bound_upsert_in_session", "begin_bound_write"),
    ("execute_bound_update_in_session", "begin_bound_write"),
    ("execute_bound_delete_in_session", "begin_bound_write"),
    (
        "execute_bound_delete_checked_in_session",
        "begin_bound_write",
    ),
    (
        "execute_bound_predicate_update_in_session",
        "begin_bound_write",
    ),
    (
        "execute_bound_predicate_delete_in_session",
        "begin_bound_write",
    ),
    (
        "execute_bound_update_returning_in_session",
        "begin_bound_write",
    ),
    (
        "execute_bound_delete_checked_returning_in_session",
        "begin_bound_write",
    ),
    (
        "execute_bound_predicate_update_returning_in_session",
        "begin_bound_write",
    ),
    (
        "execute_bound_predicate_delete_returning_in_session",
        "begin_bound_write",
    ),
    (
        "execute_bound_partitioned_update_in_session",
        "begin_bound_write",
    ),
    (
        "execute_bound_partitioned_delete_in_session",
        "begin_bound_write",
    ),
    ("begin_bound_write", "require_session_role_exists"),
];

const CHECKS: &[&str] = &[
    "require_switched_role_exists",
    "require_switched_role_for",
    "require_switched_role_in_txn",
];

/// 確認を持たない公開入口。どれも利用者の行・名前を返さない。
const EXEMPT: &[(&str, &str)] = &[
    (
        "require_session_current",
        "compares the session's own search_path epoch",
    ),
    (
        "begin_implicit_transaction",
        "opens a transaction; each statement is checked",
    ),
    (
        "begin_implicit_transaction_for",
        "opens a transaction; each statement is checked",
    ),
    (
        "sync_section_starts_with",
        "classifies the parsed statement",
    ),
    (
        "load_session_udfs",
        "loads function definitions into the session at authentication",
    ),
    (
        "refresh_session_udfs",
        "reloads the session function registry; returns no data",
    ),
    (
        "refresh_session_udfs_in_txn",
        "reloads the session function registry; returns no data",
    ),
    (
        "open_autocommit_read_point",
        "opens an opaque snapshot handle",
    ),
    (
        "check_conflict_inference_at_bind",
        "verdict on a statement already checked at Bind",
    ),
    (
        "check_conflict_inference_at_bind_at",
        "verdict on a statement already checked at Bind",
    ),
    (
        "recheck_prepared_read_privileges_in_txn",
        "permission verdict; can only refuse",
    ),
    (
        "recheck_prepared_read_privileges_in_txn_at",
        "permission verdict; can only refuse",
    ),
    (
        "recheck_prepared_schema_usage",
        "permission verdict; can only refuse",
    ),
    (
        "recheck_prepared_schema_usage_in_txn",
        "permission verdict; can only refuse",
    ),
    (
        "recheck_prepared_schema_usage_in_txn_at",
        "permission verdict; can only refuse",
    ),
    (
        "prepared_relation_identity_in_txn",
        "returns an opaque identity for a later comparison",
    ),
    (
        "prepared_relation_identity_in_txn_at",
        "returns an opaque identity for a later comparison",
    ),
    (
        "check_prepared_relation_identity",
        "compares opaque identities",
    ),
    (
        "check_prepared_relation_identity_at",
        "compares opaque identities",
    ),
    (
        "check_prepared_relation_identity_at_bind",
        "compares opaque identities",
    ),
    (
        "require_copy_target_current",
        "verdict on whether a COPY target moved",
    ),
    (
        "arm_copy_target",
        "records a COPY target; execution is checked afterwards",
    ),
];

/// `EngineCore` の実装ファイルの、4 字下げの関数の `(名前, 公開か, シグネチャ, 本体)`。
fn functions() -> Vec<(String, bool, String, String)> {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut paths = vec![src.join("core.rs")];
    for entry in std::fs::read_dir(src.join("core")).expect("read dir") {
        let path = entry.expect("entry").path();
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        if name.ends_with(".rs") && !name.contains("tests") {
            paths.push(path);
        }
    }
    let mut out = Vec::new();
    for path in paths {
        let text = std::fs::read_to_string(path).expect("read source");
        let mut lines = text.lines();
        while let Some(line) = lines.next() {
            let Some(rest) = line.strip_prefix("    ").filter(|l| !l.starts_with(' ')) else {
                continue;
            };
            let public = rest.starts_with("pub fn ");
            let rest = match rest.strip_prefix("pub") {
                Some(r) => r.split_once(' ').map_or("", |(_, r)| r),
                None => rest,
            };
            let Some(rest) = rest.strip_prefix("fn ") else {
                continue;
            };
            let name: String = rest
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect();
            let mut item = line.to_string();
            for next in lines.by_ref() {
                item.push('\n');
                item.push_str(next);
                if next == "    }" {
                    break;
                }
            }
            let (signature, body) = item.split_once(" {\n").unwrap_or((item.as_str(), ""));
            out.push((name, public, signature.to_string(), body.to_string()));
        }
    }
    out
}

#[test]
fn every_public_session_entry_checks_the_bound_role() {
    let functions = functions();
    let entries: BTreeSet<&str> = functions
        .iter()
        .filter(|(_, public, signature, _)| *public && signature.contains("SessionState"))
        .map(|(name, ..)| name.as_str())
        .collect();
    let checked: BTreeMap<&str, &str> = CHECKED.iter().copied().collect();
    let exempt: BTreeSet<&str> = EXEMPT.iter().map(|(name, _)| *name).collect();
    for name in &entries {
        assert!(
            checked.contains_key(name) != exempt.contains(name),
            "{name}: list it in exactly one of CHECKED / EXEMPT"
        );
    }
    for name in &exempt {
        assert!(entries.contains(name), "{name}: stale EXEMPT entry");
    }
    for (name, callee) in &checked {
        let calls = [format!("{callee}("), format!("{callee}::<")];
        assert!(
            functions
                .iter()
                .any(|(n, _, _, body)| n == name && calls.iter().any(|c| body.contains(c))),
            "{name}: no call to {callee}"
        );
        let mut at = *callee;
        for _ in 0..checked.len() {
            match checked.get(at) {
                Some(next) => at = next,
                None => break,
            }
        }
        assert!(CHECKS.contains(&at), "{name}: ends at {at}");
    }
}

#[cfg(feature = "test-sync-points")]
mod waiting {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Weak};

    use super::super::matview_job_tests::{ctx, new_core_with};
    use super::super::EngineCore;
    use crate::sql::mode::SessionState;
    use crate::test_sync::SyncPoint;

    fn operator() -> SessionState {
        let mut s = SessionState::default();
        s.bind_role_ids(2, 2);
        s.allow_ddl();
        s.grant_bootstrap_all_privileges();
        assert!(s.bind_resolution_tenant("alice"));
        s
    }

    fn victim(ddl: bool) -> SessionState {
        let mut s = SessionState::default();
        s.set_session_user("victim");
        s.bind_role_ids(1, 1);
        assert!(s.bind_resolution_tenant("alice"));
        if ddl {
            s.allow_ddl();
        }
        s
    }

    fn admin(core: &EngineCore, sql: &str) {
        core.execute_sql_in_session(&ctx("alice"), &mut operator(), sql)
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    }

    /// `victim`（ID 1）と、[`operator`] が束縛する `root`（ID 2）。
    fn create_roles(core: &EngineCore) {
        let mut unbound = SessionState::default();
        unbound.allow_ddl();
        for sql in ["CREATE ROLE victim", "CREATE ROLE root"] {
            core.execute_sql_in_session(&ctx("alice"), &mut unbound, sql)
                .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        }
    }

    /// 最初に占有を待ち始めた時点で、別の接続が `victim` を削除する。
    fn drop_at_wait(core: &Arc<EngineCore>) -> Arc<AtomicUsize> {
        let seen = Arc::new(AtomicUsize::new(0));
        let (weak, count): (Weak<_>, _) = (Arc::downgrade(core), Arc::clone(&seen));
        core.storage.set_sync_hook(Some(Arc::new(move |p| {
            if p != SyncPoint::WriterWaiting || count.fetch_add(1, Ordering::SeqCst) != 0 {
                return;
            }
            let core = weak.upgrade().expect("core");
            std::thread::spawn(move || {
                core.execute_sql_in_session(&ctx("alice"), &mut operator(), "DROP ROLE victim")
                    .expect("drop");
            })
            .join()
            .expect("join");
        })));
        seen
    }

    /// 占有を他が持っていても、削除されたロールは区間の開始で待たずに拒否する。
    #[test]
    fn a_dropped_role_does_not_wait_for_the_writer() {
        let (core, _g) = new_core_with("sql4713-no-wait", None);
        create_roles(&core);
        admin(&core, "CREATE TABLE pt (id BIGINT PRIMARY KEY, n BIGINT)");
        admin(&core, "GRANT DELETE ON pt TO PUBLIC");
        let core = Arc::new(core);
        let s = victim(false);
        let parsed = {
            let p = core
                .parse_sql_prepared_with_declared_in_session(&s, "DELETE FROM pt", &[])
                .expect("parse");
            core.bind_prepared_in_session(&s, &p, &[]).expect("bind")
        };
        admin(&core, "DROP ROLE victim");
        let mut holder = core.new_session_transaction();
        let mut op = operator();
        for sql in ["BEGIN", "INSERT INTO pt (id, n) VALUES (1, 1)"] {
            core.execute_sql_in_txn(&ctx("alice"), &mut op, &mut holder, sql)
                .expect("hold writer");
        }
        let seen = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&seen);
        core.storage.set_sync_hook(Some(Arc::new(move |p| {
            if p == SyncPoint::WriterWaiting {
                count.fetch_add(1, Ordering::SeqCst);
            }
        })));
        let mut t = core.new_session_transaction();
        let got = core
            .begin_sync_section_transaction(&mut t, &s, &parsed)
            .map_err(|e| e.wire_code());
        assert_eq!(got, Err("42501"));
        assert_eq!(seen.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_session_role_dropped_while_waiting_for_the_writer_is_refused() {
        const STATEMENTS: &[(&str, bool)] = &[
            ("INSERT INTO pt (id, n) VALUES (9, 9)", false),
            ("UPDATE pt SET n = 2", false),
            ("DELETE FROM pt", false),
            ("TRUNCATE pt", false),
            ("SELECT id FROM pt FOR UPDATE", false),
            ("SELECT nextval('ps')", false),
            ("CREATE TABLE made (id BIGINT PRIMARY KEY)", true),
        ];
        let mut failures = Vec::new();
        for entry in ["autocommit", "txn", "implicit", "extended", "copy"] {
            for &(sql, ddl_only) in STATEMENTS {
                for ddl in [false, true] {
                    if (ddl_only && !ddl) || (entry == "copy" && !sql.starts_with("INSERT")) {
                        continue;
                    }
                    let (core, _g) = new_core_with("sql4713-waiting", None);
                    let core = Arc::new(core);
                    create_roles(&core);
                    for setup in [
                        "CREATE TABLE pt (id BIGINT PRIMARY KEY, n BIGINT)",
                        "INSERT INTO pt (id, n) VALUES (1, 1)",
                        "GRANT SELECT, INSERT, UPDATE, DELETE, TRUNCATE ON pt TO PUBLIC",
                        "CREATE SEQUENCE ps",
                        "GRANT USAGE, UPDATE ON SEQUENCE ps TO PUBLIC",
                    ] {
                        admin(&core, setup);
                    }
                    let mut s = victim(ddl);
                    let mut t = core.new_session_transaction();
                    let c = ctx("alice");
                    if entry == "txn" {
                        core.execute_sql_in_txn(&c, &mut s, &mut t, "BEGIN")
                            .expect("begin");
                    }
                    let prepared = (entry == "extended").then(|| {
                        let p = core
                            .parse_sql_prepared_with_declared_in_session(&s, sql, &[])
                            .expect("parse");
                        let parsed = core.bind_prepared_in_session(&s, &p, &[]).expect("bind");
                        (p, parsed)
                    });
                    let seen = drop_at_wait(&core);
                    let answer = match (entry, &prepared) {
                        ("autocommit", _) => core.execute_sql_in_session(&c, &mut s, sql).map(drop),
                        ("implicit", _) => core
                            .begin_implicit_transaction_for(&mut t, &s, &[sql, "SELECT 1"])
                            .and_then(|()| core.execute_sql_in_txn(&c, &mut s, &mut t, sql))
                            .map(drop),
                        ("extended", Some((p, parsed))) => core
                            .execute_prepared_in_txn(&c, &mut s, &mut t, p, parsed)
                            .map(drop),
                        ("copy", _) => (|| {
                            let sql = "COPY pt (id, n) FROM STDIN";
                            let crate::core::CopyPlan::From(mut copy) =
                                core.begin_copy_in_txn(&c, &s, &mut t, sql)?
                            else {
                                panic!("expected COPY FROM");
                            };
                            copy.feed(b"9\t9\n")?;
                            let batch = copy.finish()?;
                            core.commit_copy_in_txn_in_session(&c, &mut s, &mut t, batch)
                                .map(drop)
                        })(),
                        _ => core.execute_sql_in_txn(&c, &mut s, &mut t, sql).map(drop),
                    };
                    let got = answer.map_or_else(|e| e.wire_code().to_string(), |()| "ok".into());
                    let reached = seen.load(Ordering::SeqCst) >= 1;
                    if !reached || got != "42501" {
                        failures.push(format!("{entry} ddl={ddl} {sql}: reached={reached} {got}"));
                    }
                }
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }
}
