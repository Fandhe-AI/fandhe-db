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
