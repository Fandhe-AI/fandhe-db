//! USAGE の DDL を積んだ Tx の COMMIT・ROLLBACK・SAVEPOINT の `ROLLBACK TO` の前後で、古い権限と新しい権限の
//! どちらが効くかの固定（Issue #4039。SQL-80・SQL-40 のポインタ）。

use crate::sql4039_common::{member, observe, owner, step, step_ok, world};

const SEL: &str = "SELECT a FROM s.t ORDER BY a";

fn code(s: &str) -> &str {
    s.split('|').next().unwrap_or(s)
}

fn is_rows(s: &str) -> bool {
    s.starts_with("rows")
}

/// ROLLBACK の後は古い権限、COMMIT の後は新しい権限（Tx の中と終端後の autocommit の両方）。
#[test]
fn commit_and_rollback_decide_the_authority_after_the_txn() {
    let (core, _g) = world("sql4039-rw1", false);
    let mut a = owner(0);
    let mut m = member(0);
    let mut txn = core.new_session_transaction();
    step_ok(&core, "alice", &mut a, &mut txn, "BEGIN");
    step_ok(
        &core,
        "alice",
        &mut a,
        &mut txn,
        "GRANT USAGE ON SCHEMA s TO rb",
    );
    assert!(is_rows(&step(&core, "alice", &mut m, &mut txn, SEL)));
    step_ok(&core, "alice", &mut a, &mut txn, "ROLLBACK");
    assert_eq!(code(&observe(&core, "alice", member(0), SEL)), "42501");

    let mut txn = core.new_session_transaction();
    step_ok(&core, "alice", &mut a, &mut txn, "BEGIN");
    step_ok(
        &core,
        "alice",
        &mut a,
        &mut txn,
        "GRANT USAGE ON SCHEMA s TO rb",
    );
    assert_eq!(code(&observe(&core, "alice", member(0), SEL)), "42501");
    step_ok(&core, "alice", &mut a, &mut txn, "COMMIT");
    assert!(is_rows(&observe(&core, "alice", member(0), SEL)));

    let mut txn = core.new_session_transaction();
    step_ok(&core, "alice", &mut a, &mut txn, "BEGIN");
    step_ok(
        &core,
        "alice",
        &mut a,
        &mut txn,
        "REVOKE USAGE ON SCHEMA s FROM rb",
    );
    assert_eq!(code(&step(&core, "alice", &mut m, &mut txn, SEL)), "42501");
    step_ok(&core, "alice", &mut a, &mut txn, "ROLLBACK");
    assert!(is_rows(&observe(&core, "alice", member(0), SEL)));
}

/// DDL の前の SAVEPOINT への `ROLLBACK TO` は古い権限、積み直すと新しい権限。
#[test]
fn rollback_to_a_savepoint_before_the_ddl_restores_the_old_authority() {
    let (core, _g) = world("sql4039-rw2", false);
    let mut a = owner(0);
    let mut m = member(0);
    let grant = "GRANT USAGE ON SCHEMA s TO rb";
    let mut txn = core.new_session_transaction();
    step_ok(&core, "alice", &mut a, &mut txn, "BEGIN");
    step_ok(&core, "alice", &mut a, &mut txn, "SAVEPOINT p");
    step_ok(&core, "alice", &mut a, &mut txn, grant);
    assert!(is_rows(&step(&core, "alice", &mut m, &mut txn, SEL)));
    step_ok(&core, "alice", &mut a, &mut txn, "ROLLBACK TO p");
    assert_eq!(code(&step(&core, "alice", &mut m, &mut txn, SEL)), "42501");
    step_ok(&core, "alice", &mut a, &mut txn, "ROLLBACK");

    let mut txn = core.new_session_transaction();
    step_ok(&core, "alice", &mut a, &mut txn, "BEGIN");
    step_ok(&core, "alice", &mut a, &mut txn, "SAVEPOINT p");
    step_ok(&core, "alice", &mut a, &mut txn, grant);
    step_ok(&core, "alice", &mut a, &mut txn, "ROLLBACK TO p");
    step_ok(&core, "alice", &mut a, &mut txn, grant);
    assert!(is_rows(&step(&core, "alice", &mut m, &mut txn, SEL)));
    step_ok(&core, "alice", &mut a, &mut txn, "ROLLBACK");
}

/// DDL の後の SAVEPOINT への `ROLLBACK TO` は、その時点の権限へ戻す。
#[test]
fn rollback_to_a_savepoint_after_the_ddl_restores_the_granted_state() {
    let (core, _g) = world("sql4039-rw3", false);
    let mut a = owner(0);
    let mut m = member(0);
    let mut txn = core.new_session_transaction();
    step_ok(&core, "alice", &mut a, &mut txn, "BEGIN");
    step_ok(
        &core,
        "alice",
        &mut a,
        &mut txn,
        "GRANT USAGE ON SCHEMA s TO rb",
    );
    step_ok(&core, "alice", &mut a, &mut txn, "SAVEPOINT p");
    step_ok(
        &core,
        "alice",
        &mut a,
        &mut txn,
        "REVOKE USAGE ON SCHEMA s FROM rb",
    );
    step_ok(&core, "alice", &mut a, &mut txn, "ROLLBACK TO p");
    assert!(is_rows(&step(&core, "alice", &mut m, &mut txn, SEL)));
    step_ok(&core, "alice", &mut a, &mut txn, "COMMIT");
    assert!(is_rows(&observe(&core, "alice", member(0), SEL)));
}
