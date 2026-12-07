//! 非所有者 `rc` の REVOKE を積んだ Tx の COMMIT・ROLLBACK・`ROLLBACK TO` の前後で、古い権限と新しい権限の
//! どちらが効くかの固定（Issue #4041。SQL-80・SQL-40 のポインタ）。

use crate::sql4041_common::{member, observe, revoker, run_prep, step, step_ok, world, CASES};

const SEL: &str = "SELECT a FROM s.t ORDER BY a";
const REVOKE: &str = "REVOKE USAGE ON SCHEMA s FROM rb";

fn code(s: &str) -> &str {
    s.split('|').next().unwrap_or(s)
}

fn is_rows(s: &str) -> bool {
    s.starts_with("rows")
}

/// 経路 `go-direct` の前準備を済ませた世界。
fn ready(label: &str) -> (engine::core::EngineCore, crate::temp_db::CleanupGuard) {
    let (core, g) = world(label, false);
    run_prep(&core, "alice", 0, CASES[0].prep);
    (core, g)
}

/// ROLLBACK の後は古い権限、COMMIT の後は新しい権限（Tx の中・終端後の autocommit・別セッション）。
#[test]
fn commit_and_rollback_decide_the_authority_after_the_txn() {
    let (core, _g) = ready("sql4041-rw1");
    let mut r = revoker(0);
    let mut m = member(0);
    let mut txn = core.new_session_transaction();
    step_ok(&core, "alice", &mut r, &mut txn, "BEGIN");
    step_ok(&core, "alice", &mut r, &mut txn, REVOKE);
    assert_eq!(code(&step(&core, "alice", &mut m, &mut txn, SEL)), "42501");
    step_ok(&core, "alice", &mut r, &mut txn, "ROLLBACK");
    assert!(is_rows(&observe(&core, "alice", member(0), SEL)));

    let mut txn = core.new_session_transaction();
    step_ok(&core, "alice", &mut r, &mut txn, "BEGIN");
    step_ok(&core, "alice", &mut r, &mut txn, REVOKE);
    // 未コミットの剥奪は別セッションの autocommit からは見えない。
    assert!(is_rows(&observe(&core, "alice", member(0), SEL)));
    step_ok(&core, "alice", &mut r, &mut txn, "COMMIT");
    assert_eq!(code(&observe(&core, "alice", member(0), SEL)), "42501");
}

/// 付与者 `rc` 自身が BEGIN・REVOKE・COMMIT で終える形（実接続で到達する形）。`rc` は自分の USAGE を保つ。
#[test]
fn revoker_own_begin_commit_applies_the_revoke() {
    let (core, _g) = ready("sql4041-rw2");
    let mut r = revoker(0);
    let mut txn = core.new_session_transaction();
    step_ok(&core, "alice", &mut r, &mut txn, "BEGIN");
    step_ok(&core, "alice", &mut r, &mut txn, REVOKE);
    step_ok(&core, "alice", &mut r, &mut txn, "COMMIT");
    assert_eq!(code(&observe(&core, "alice", member(0), SEL)), "42501");
    // `rc` は GRANT OPTION 付きの自分の USAGE を保つ。再付与できる。
    let again = observe(&core, "alice", revoker(0), "GRANT USAGE ON SCHEMA s TO rb");
    assert!(again.starts_with("GrantRevoke"), "{again}");
    assert!(is_rows(&observe(&core, "alice", member(0), SEL)));
}

/// REVOKE の前の SAVEPOINT への `ROLLBACK TO` は古い権限、積み直すと新しい権限。
#[test]
fn rollback_to_a_savepoint_before_the_revoke_restores_the_old_authority() {
    let (core, _g) = ready("sql4041-rw3");
    let mut r = revoker(0);
    let mut m = member(0);
    let mut txn = core.new_session_transaction();
    step_ok(&core, "alice", &mut r, &mut txn, "BEGIN");
    step_ok(&core, "alice", &mut r, &mut txn, "SAVEPOINT p");
    step_ok(&core, "alice", &mut r, &mut txn, REVOKE);
    step_ok(&core, "alice", &mut r, &mut txn, "ROLLBACK TO p");
    assert!(is_rows(&step(&core, "alice", &mut m, &mut txn, SEL)));
    step_ok(&core, "alice", &mut r, &mut txn, REVOKE);
    assert_eq!(code(&step(&core, "alice", &mut m, &mut txn, SEL)), "42501");
    step_ok(&core, "alice", &mut r, &mut txn, "ROLLBACK");
}

/// REVOKE の後の SAVEPOINT から付与し直したものを `ROLLBACK TO` で戻すと、剥奪された状態に戻る。
#[test]
fn rollback_to_a_savepoint_after_the_revoke_restores_the_revoked_state() {
    let (core, _g) = ready("sql4041-rw4");
    let mut r = revoker(0);
    let mut m = member(0);
    let mut txn = core.new_session_transaction();
    step_ok(&core, "alice", &mut r, &mut txn, "BEGIN");
    step_ok(&core, "alice", &mut r, &mut txn, REVOKE);
    step_ok(&core, "alice", &mut r, &mut txn, "SAVEPOINT p");
    step_ok(
        &core,
        "alice",
        &mut r,
        &mut txn,
        "GRANT USAGE ON SCHEMA s TO rb",
    );
    assert!(is_rows(&step(&core, "alice", &mut m, &mut txn, SEL)));
    step_ok(&core, "alice", &mut r, &mut txn, "ROLLBACK TO p");
    assert_eq!(code(&step(&core, "alice", &mut m, &mut txn, SEL)), "42501");
    step_ok(&core, "alice", &mut r, &mut txn, "ROLLBACK");
}
