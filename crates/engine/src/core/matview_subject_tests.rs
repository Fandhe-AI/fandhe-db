//! matview の評価の主体（`matview_subject`）のクレート内テスト（TABLE-42・RLS-13 のポインタ。Issue #4665）。
//! 公開の操作では作れない状態（所有者の記録が実在しないロールを指す破損）と、束縛の後始末を受け持つ。利用者の操作で
//! 作れる状態は `tests/table_rls/rls13_matview_refresh_owner_eval.rs` が確かめる。

use super::matview_job::JobFailure;
use super::matview_job_tests::{job, mark_exists, prepared, raw_state, run, stamp};
use super::matview_subject::BodySubject;
use crate::catalog::privilege::owner::set_owner_unchecked_in_txn;
use crate::catalog::privilege::PrivilegeObject;
use crate::sql::policy_applicability::{
    current_policy_role, current_row_security, RowSecurityScope,
};

/// 所有者の記録が実在しないロールを指す matview は、`REFRESH` もジョブも評価せずに失敗し、実体・印を変えない。
/// 実行者や「ロール無し」へ切り替えて評価しない（fail-closed）。文言は固定で、名前・ID を含まない。
#[test]
fn missing_owner_role_is_rejected_and_keeps_the_entity() {
    let (core, _g, lineage) = prepared("subject-missing-owner");
    let txn = core.storage.begin_write_txn().expect("writer");
    for tenant in ["alice", "bob"] {
        set_owner_unchecked_in_txn(&txn, tenant, &PrivilegeObject::Table("mv".into()), 987_654)
            .expect("owner row");
    }
    crate::catalog::bump_table_generation_in_txn(&txn, "mv").expect("bump");
    crate::storage::commit_log::note_ddl(&txn, "mv");
    crate::recovery::commit_boundary::commit(txn).expect("commit");
    stamp(&core, "mv", "bob");
    let before = (
        raw_state(&core, "mv", "alice"),
        raw_state(&core, "mv", "bob"),
    );

    let out = run(&core, "alice", "REFRESH MATERIALIZED VIEW mv");
    assert!(out.starts_with("err XX000 "), "{out}");
    assert!(!out.contains("987654") && !out.contains("mv"), "{out}");
    assert_eq!(
        core.run_materialization_job(&job("mv", lineage, "bob")),
        Err(JobFailure::Corrupt)
    );

    assert!(mark_exists(&core, "mv", lineage.generation, "bob"));
    let after = (
        raw_state(&core, "mv", "alice"),
        raw_state(&core, "mv", "bob"),
    );
    assert_eq!(before, after);
}

/// 所有者の束縛は、評価が panic で抜けても呼び出し元のロールと `row_security` へ戻る。
#[test]
fn owner_binding_is_restored_after_a_panic() {
    let subject = BodySubject::owner_for_test(7);
    let _executor = RowSecurityScope::enter(false, Some(3));
    let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _scope = subject.enter();
        assert_eq!(current_policy_role(), Some(7));
        assert!(!current_row_security());
        panic!("evaluation failed");
    }));
    assert!(caught.is_err());
    assert_eq!(current_policy_role(), Some(3));
    assert!(!current_row_security());
}

/// 占有の前の認可を通った後に `MAINTAIN` が取り消されたら、占有の後の認可が拒否し、中身は変わらない（autocommit・
/// 明示 Tx）。取り消しは、2 つの判定の間の同期点で別スレッドから確定させる。
#[cfg(feature = "test-sync-points")]
#[test]
fn privilege_revoked_between_the_two_checks_is_denied() {
    use super::matview_job_tests::{ctx, new_core_with, run_ok};
    use crate::sql::mode::SessionState;
    use crate::test_sync::SyncPoint;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Weak};

    for in_txn in [false, true] {
        // 明示 Tx の包含の認可に先に拒否されないように、文脈は注入しない。
        let (core, _g) = new_core_with("subject-toctou", None);
        let core = Arc::new(core);
        let bound = |id: u64, ddl: bool| {
            let mut s = SessionState::default();
            assert!(s.bind_resolution_tenant("alice"));
            s.bind_role_ids(id, id);
            if ddl {
                s.allow_ddl();
            }
            s
        };
        for sql in ["CREATE ROLE own", "CREATE ROLE mnt"] {
            run_ok(&core, "alice", sql);
        }
        for sql in [
            "CREATE TABLE src (id BIGINT PRIMARY KEY)",
            "CREATE MATERIALIZED VIEW m AS SELECT id FROM src",
            "GRANT MAINTAIN ON m TO mnt",
        ] {
            core.execute_sql_in_session(&ctx("alice"), &mut bound(1, true), sql)
                .unwrap_or_else(|e| panic!("{sql}: {e}"));
        }
        let before = raw_state(&core, "m", "alice");
        let calls = Arc::new(AtomicUsize::new(0));
        let (weak, seen): (Weak<_>, _) = (Arc::downgrade(&core), Arc::clone(&calls));
        core.storage.set_sync_hook(Some(Arc::new(move |p| {
            if p != SyncPoint::RefreshMaterializedViewPrechecked {
                return;
            }
            seen.fetch_add(1, Ordering::SeqCst);
            let core = weak.upgrade().expect("core");
            std::thread::spawn(move || {
                let mut own = SessionState::default();
                assert!(own.bind_resolution_tenant("alice"));
                own.bind_role_ids(1, 1);
                own.allow_ddl();
                core.execute_sql_in_session(
                    &ctx("alice"),
                    &mut own,
                    "REVOKE MAINTAIN ON m FROM mnt",
                )
                .map(|_| ())
            })
            .join()
            .expect("join")
            .expect("revoke");
        })));
        let sql = "REFRESH MATERIALIZED VIEW m";
        let mut s = bound(2, false);
        let err = if in_txn {
            let mut t = core.new_session_transaction();
            core.execute_sql_in_txn(&ctx("alice"), &mut s, &mut t, "BEGIN")
                .expect("begin");
            core.execute_sql_in_txn(&ctx("alice"), &mut s, &mut t, sql)
                .expect_err("revoked")
        } else {
            core.execute_sql_in_session(&ctx("alice"), &mut s, sql)
                .expect_err("revoked")
        };
        assert_eq!(err.wire_code(), "42501", "in_txn={in_txn}");
        assert_eq!(calls.load(Ordering::SeqCst), 1, "in_txn={in_txn}");
        assert_eq!(before, raw_state(&core, "m", "alice"));
    }
}
