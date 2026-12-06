//! ACL ゲートの読み取り元を write txn にしたときの、巻き戻し・テナント境界・別セッションの単体テスト
//! （SQL-80・SQL-40・Issue #3752）。helper は `acl_write_txn_tests` を共有する。

use super::acl_write_txn_tests::{
    code, exec, fixture, fixture_for, gate, gate_in, member, open_txn, operator, run, ALICE, BOB,
    SELECT, TENANT,
};
use super::EngineCore;
use crate::sql::privilege_gate::read::AclSource;
use crate::sql::transaction::TransactionStatus;

const SQL: &str = "SELECT * FROM docs";

fn latest(core: &EngineCore) -> &'static str {
    code(gate(
        core,
        &member(BOB),
        AclSource::Latest,
        SELECT,
        SQL,
        &[],
    ))
}

fn writer(
    core: &EngineCore,
    txn: &crate::sql::transaction::SessionTransaction<'_>,
) -> &'static str {
    let w = txn.write_txn().expect("writer");
    code(gate(
        core,
        &member(BOB),
        AclSource::Writer(w),
        SELECT,
        SQL,
        &[],
    ))
}

/// COMMIT・ROLLBACK・SAVEPOINT の前後の `ROLLBACK TO`・戻した後の積み直し。Tx 内（Writer）と Tx の後（Latest）。
#[test]
fn rewinds_are_reflected_in_writer_and_in_the_following_autocommit() {
    let (core, _g) = fixture("aclw_rewind");
    let mut a = operator(ALICE);
    let grant = "GRANT SELECT ON docs TO bob";

    // COMMIT
    let mut txn = open_txn(&core, TENANT, &mut a, &[grant]);
    assert_eq!(writer(&core, &txn), "ok");
    exec(&core, TENANT, &mut a, &mut txn, "COMMIT");
    assert_eq!(latest(&core), "ok");
    run(&core, TENANT, &mut a, "REVOKE SELECT ON docs FROM bob");

    // ROLLBACK
    let mut txn = open_txn(&core, TENANT, &mut a, &[grant]);
    assert_eq!(writer(&core, &txn), "ok");
    exec(&core, TENANT, &mut a, &mut txn, "ROLLBACK");
    assert_eq!(latest(&core), "42501");

    // DDL の前の SAVEPOINT への ROLLBACK TO、続けて積み直す。
    let mut txn = open_txn(&core, TENANT, &mut a, &["SAVEPOINT sp", grant]);
    assert_eq!(writer(&core, &txn), "ok");
    exec(&core, TENANT, &mut a, &mut txn, "ROLLBACK TO sp");
    assert_eq!(writer(&core, &txn), "42501");
    assert_eq!(latest(&core), "42501");
    exec(&core, TENANT, &mut a, &mut txn, grant);
    assert_eq!(writer(&core, &txn), "ok");
    exec(&core, TENANT, &mut a, &mut txn, "COMMIT");
    assert_eq!(latest(&core), "ok");
    run(&core, TENANT, &mut a, "REVOKE SELECT ON docs FROM bob");

    // DDL の後の SAVEPOINT への ROLLBACK TO（それ以前の DDL は残り、後の DDL だけ戻る）。
    let mut txn = open_txn(
        &core,
        TENANT,
        &mut a,
        &[grant, "SAVEPOINT sp", "REVOKE SELECT ON docs FROM bob"],
    );
    assert_eq!(writer(&core, &txn), "42501");
    exec(&core, TENANT, &mut a, &mut txn, "ROLLBACK TO sp");
    assert_eq!(writer(&core, &txn), "ok");
    assert_eq!(latest(&core), "42501");
    exec(&core, TENANT, &mut a, &mut txn, "COMMIT");
    assert_eq!(latest(&core), "ok");
}

/// 失敗した文は Tx を `Failed` にし、部分適用を残さない。
#[test]
fn failed_statement_leaves_no_partial_grant() {
    let (core, _g) = fixture("aclw_failed");
    let mut a = operator(ALICE);
    let mut txn = open_txn(&core, TENANT, &mut a, &["GRANT SELECT ON docs TO bob"]);
    assert_eq!(writer(&core, &txn), "ok");
    let err = core
        .execute_sql_in_txn(
            &super::acl_write_txn_tests::ctx(TENANT),
            &mut a,
            &mut txn,
            "GRANT SELECT ON docs TO nosuchrole",
        )
        .expect_err("unknown role");
    assert_eq!(err.wire_code(), "42704");
    assert_eq!(txn.status(), TransactionStatus::Failed);
    exec_rollback(&core, &mut a, &mut txn);
    assert_eq!(latest(&core), "42501");
}

fn exec_rollback<'a>(
    core: &'a EngineCore,
    a: &mut crate::sql::mode::SessionState,
    txn: &mut crate::sql::transaction::SessionTransaction<'a>,
) {
    exec(core, TENANT, a, txn, "ROLLBACK");
}

/// 未コミットの GRANT は、同じテナントの別セッションにも別テナントにも見えず、COMMIT の後にだけ見える。
#[test]
fn uncommitted_grant_is_invisible_to_other_sessions_until_commit() {
    let (core, _g) = fixture_for(&["t1", "t2"], "aclw_sessions");
    let mut a = operator(ALICE);
    let mut txn = open_txn(&core, TENANT, &mut a, &["GRANT SELECT ON docs TO bob"]);
    assert_eq!(writer(&core, &txn), "ok");
    // 別セッションの autocommit（読み取りだけ）。
    let mut other = member(BOB);
    let r = core.execute_sql_in_session(&super::acl_write_txn_tests::ctx(TENANT), &mut other, SQL);
    assert_eq!(r.expect_err("denied").wire_code(), "42501");
    // 別テナントの同名の表・同名のロール（ID は作成順で 6）にも現れない。
    let r = gate_in(&core, "t2", &member(6), AclSource::Latest, SELECT, SQL, &[]);
    assert_eq!(code(r), "42501");
    let w = txn.write_txn().expect("writer");
    let r = gate_in(
        &core,
        "t2",
        &member(6),
        AclSource::Writer(w),
        SELECT,
        SQL,
        &[],
    );
    assert_eq!(code(r), "42501");
    // t1 のロール ID（2）を t2 で使っても、不在のロール ID と同じ結果・同じ文言になる。
    let foreign = gate_in(
        &core,
        "t2",
        &member(BOB),
        AclSource::Writer(w),
        SELECT,
        SQL,
        &[],
    )
    .expect_err("denied");
    let absent = gate_in(
        &core,
        "t2",
        &member(999),
        AclSource::Writer(w),
        SELECT,
        SQL,
        &[],
    )
    .expect_err("denied");
    assert_eq!(foreign.to_string(), absent.to_string());
    exec(&core, TENANT, &mut a, &mut txn, "COMMIT");
    let mut other = member(BOB);
    core.execute_sql_in_session(&super::acl_write_txn_tests::ctx(TENANT), &mut other, SQL)
        .expect("visible after commit");
    let r = gate_in(&core, "t2", &member(6), AclSource::Latest, SELECT, SQL, &[]);
    assert_eq!(code(r), "42501");
}

/// 他テナントの SCHEMA を指す文は、誰も持たない世界と同じ SQLSTATE・文言になり、他テナントの有無で
/// alice の応答が変わらない。拒否は固定文言で、対象の有無で一致する。
#[test]
fn other_tenants_do_not_change_the_responses() {
    let (solo, _g1) = fixture_for(&["t1"], "aclw_solo");
    let (multi, _g2) = fixture_for(&["t1", "t2", "t3"], "aclw_multi");
    let mut a1 = operator(ALICE);
    let mut a2 = operator(ALICE);
    run(&multi, "t2", &mut operator(6), "CREATE SCHEMA only_t2");
    let probes = [
        SQL,
        "SELECT * FROM s.t",
        "SELECT * FROM only_t2.t",
        "SELECT * FROM nosuch",
    ];
    let parsed = ["docs".to_string()];
    let txn_solo = open_txn(&solo, "t1", &mut a1, &["GRANT SELECT ON docs TO bob"]);
    let txn_multi = open_txn(&multi, "t1", &mut a2, &["GRANT SELECT ON docs TO bob"]);
    let ws = txn_solo.write_txn().expect("writer");
    let wm = txn_multi.write_txn().expect("writer");
    for sql in probes {
        let rs = gate_in(
            &solo,
            "t1",
            &member(BOB),
            AclSource::Writer(ws),
            SELECT,
            sql,
            &parsed,
        );
        let rm = gate_in(
            &multi,
            "t1",
            &member(BOB),
            AclSource::Writer(wm),
            SELECT,
            sql,
            &parsed,
        );
        assert_eq!(
            rs.as_ref().err().map(|e| (e.wire_code(), e.to_string())),
            rm.as_ref().err().map(|e| (e.wire_code(), e.to_string())),
            "{sql}"
        );
    }
    // t2 だけの SCHEMA は、t1 から見ると存在しない SCHEMA と同じ応答（3F000・同じ文言の形）。
    let t1_view = gate_in(
        &multi,
        "t1",
        &member(BOB),
        AclSource::Writer(wm),
        SELECT,
        "SELECT * FROM only_t2.t",
        &[],
    )
    .expect_err("absent");
    let missing = gate_in(
        &multi,
        "t1",
        &member(BOB),
        AclSource::Writer(wm),
        SELECT,
        "SELECT * FROM only_t3.t",
        &[],
    )
    .expect_err("absent");
    assert_eq!(t1_view.wire_code(), missing.wire_code());
    // 権限不足の文言は固定で、表の有無・名前を含まない。
    let deny_a = gate_in(
        &multi,
        "t1",
        &member(3),
        AclSource::Writer(wm),
        SELECT,
        SQL,
        &[],
    )
    .expect_err("denied");
    let deny_b = gate_in(
        &multi,
        "t1",
        &member(999),
        AclSource::Writer(wm),
        SELECT,
        SQL,
        &[],
    )
    .expect_err("denied");
    assert_eq!(deny_a.wire_code(), "42501");
    assert_eq!(deny_a.to_string(), deny_b.to_string());
    assert!(!deny_a.to_string().contains("docs"));
}
