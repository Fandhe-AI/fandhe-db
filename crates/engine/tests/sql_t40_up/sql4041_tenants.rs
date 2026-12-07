//! 非所有者 `rc` の REVOKE を積んだ Tx が、他テナントの判定を変えないことと、他テナントの定義の有無で応答が
//! 変わらないことの固定（Issue #4041。SQL-80・SQL-40 のポインタ）。

use engine::core::EngineCore;
use engine::sql::mode::SessionState;

use crate::sql4041_common::{
    ctx, member, observe, owner, revoker, run, run_prep, step, step_ok, world, CASES, TENANT_NAMES,
};

const SEL: &str = "SELECT a FROM s.t ORDER BY a";
const REVOKE: &str = "REVOKE USAGE ON SCHEMA s FROM rb";

/// 3 テナントへ同じ経路の付与を確定させる。
fn grant_all(core: &EngineCore) {
    for (i, t) in TENANT_NAMES.iter().enumerate() {
        run_prep(core, t, i, CASES[0].prep);
    }
}

/// alice の未コミットの REVOKE は bob・carol の判定を変えない。逆に bob の確定済みの剥奪は alice の Tx の判定を変えない。
#[test]
fn revoke_in_one_tenant_does_not_touch_the_others() {
    let (core, _g) = world("sql4041-ten1", true);
    grant_all(&core);
    let mut r = revoker(0);
    let mut m = member(0);
    let mut txn = core.new_session_transaction();
    step_ok(&core, "alice", &mut r, &mut txn, "BEGIN");
    step_ok(&core, "alice", &mut r, &mut txn, REVOKE);
    assert!(step(&core, "alice", &mut m, &mut txn, SEL).starts_with("42501"));
    for (i, t) in TENANT_NAMES.iter().enumerate().skip(1) {
        assert!(observe(&core, t, member(i), SEL).starts_with("rows"), "{t}");
    }
    step_ok(&core, "alice", &mut r, &mut txn, "ROLLBACK");

    // bob が剥奪を確定させても、alice の（REVOKE を積まない）Tx の判定は alice の ACL のまま。
    run(&core, "bob", &mut revoker(1), REVOKE);
    assert!(observe(&core, "bob", member(1), SEL).starts_with("42501"));
    let mut txn = core.new_session_transaction();
    step_ok(&core, "alice", &mut r, &mut txn, "BEGIN");
    assert!(step(&core, "alice", &mut m, &mut txn, SEL).starts_with("rows"));
    step_ok(&core, "alice", &mut r, &mut txn, REVOKE);
    assert!(step(&core, "alice", &mut m, &mut txn, SEL).starts_with("42501"));
    step_ok(&core, "alice", &mut r, &mut txn, "ROLLBACK");
    assert!(observe(&core, "carol", member(2), SEL).starts_with("rows"));
}

/// 他テナントにだけある SCHEMA・ロールを足した世界。`with_others` が偽なら足さない。
fn foreign_world(label: &str, with_others: bool) -> (EngineCore, crate::temp_db::CleanupGuard) {
    let (core, g) = world(label, with_others);
    if with_others {
        let mut o = SessionState::default();
        o.allow_ddl();
        run(&core, "bob", &mut o, "CREATE ROLE otherrole");
        run(&core, "bob", &mut owner(1), "CREATE SCHEMA otheronly");
        run(
            &core,
            "bob",
            &mut owner(1),
            "CREATE TABLE otheronly.t (a TEXT)",
        );
    }
    run_prep(&core, "alice", 0, CASES[0].prep);
    (core, g)
}

fn one_txn(
    core: &EngineCore,
    by: &mut SessionState,
    as_: &mut SessionState,
    sqls: &[&str],
) -> String {
    let mut txn = core.new_session_transaction();
    step_ok(core, "alice", by, &mut txn, "BEGIN");
    let out = sqls
        .iter()
        .map(|s| step(core, "alice", as_, &mut txn, s))
        .collect::<Vec<_>>()
        .join(" ; ");
    let _ = core.execute_sql_in_txn(&ctx("alice"), by, &mut txn, "ROLLBACK");
    out
}

/// 剥奪された `rb` の応答は、他テナントの SCHEMA・ロールの有無で変わらず、付与者や他テナントの名前を含まない。
#[test]
fn revoked_member_answers_do_not_depend_on_other_tenants() {
    let probes: [&[&str]; 4] = [
        &["SELECT a FROM s.t"],
        &["SELECT a FROM otheronly.t"],
        &["SELECT a FROM nosuch.t"],
        &["SET search_path TO otheronly, s, public", "SELECT a FROM t"],
    ];
    let mut answers = Vec::new();
    for with_others in [true, false] {
        let (core, _g) = foreign_world(&format!("sql4041-ten2-{with_others}"), with_others);
        let mut out = Vec::new();
        for p in probes {
            let mut r = revoker(0);
            let mut m = member(0);
            let mut txn = core.new_session_transaction();
            step_ok(&core, "alice", &mut r, &mut txn, "BEGIN");
            step_ok(&core, "alice", &mut r, &mut txn, REVOKE);
            let ans = p
                .iter()
                .map(|s| step(&core, "alice", &mut m, &mut txn, s))
                .collect::<Vec<_>>()
                .join(" ; ");
            let _ = core.execute_sql_in_txn(&ctx("alice"), &mut r, &mut txn, "ROLLBACK");
            out.push(ans);
        }
        answers.push(out);
    }
    assert_eq!(answers[0], answers[1]);
    for a in &answers[0] {
        for needle in ["bob", "carol", "gq", "\"rc\"", "'rc'"] {
            assert!(!a.contains(needle), "{needle} leaked: {a}");
        }
    }
    // 他テナントの SCHEMA は自テナントに無い名前と同じ扱い（存在しない SCHEMA）。
    assert_eq!(
        answers[0][1].split('|').next(),
        answers[0][2].split('|').next()
    );
}

/// 他テナントにだけあるロール・SCHEMA を指す `rc` の REVOKE は、他テナントの定義が無い DB と同じ応答（バイト単位）。
#[test]
fn foreign_names_in_revoke_answer_like_absent_ones() {
    let sqls = [
        "REVOKE USAGE ON SCHEMA s FROM otherrole",
        "REVOKE USAGE ON SCHEMA otheronly FROM rb",
    ];
    let mut answers = Vec::new();
    for with_others in [true, false] {
        let (core, _g) = foreign_world(&format!("sql4041-ten3-{with_others}"), with_others);
        let out: Vec<String> = sqls
            .iter()
            .map(|s| one_txn(&core, &mut revoker(0), &mut revoker(0), &[s]))
            .collect();
        answers.push(out);
    }
    assert_eq!(answers[0], answers[1]);
    for a in &answers[0] {
        assert!(a.contains('|'), "must be rejected: {a}");
    }
}
