//! USAGE の DDL を積んだ Tx が、他テナント・別セッションから見えないことと、他テナントの定義の有無で応答が
//! 変わらないことの固定（Issue #4039。SQL-80・SQL-40 のポインタ）。

use engine::sql::mode::SessionState;

use crate::sql4039_common::{ctx, member, observe, owner, run, step, step_ok, world};

const SEL: &str = "SELECT a FROM s.t ORDER BY a";

/// alice の未コミットの GRANT／REVOKE は、他テナントの同名ロール・SCHEMA にも同じテナントの別セッションにも現れない。
#[test]
fn uncommitted_usage_ddl_is_invisible_to_others() {
    let (core, _g) = world("sql4039-ten1", true);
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
    assert!(step(&core, "alice", &mut m, &mut txn, SEL).starts_with("rows"));
    for (i, t) in ["alice", "bob", "carol"].iter().enumerate() {
        assert!(
            observe(&core, t, member(i), SEL).starts_with("42501"),
            "{t}"
        );
    }
    step_ok(&core, "alice", &mut a, &mut txn, "ROLLBACK");

    // 他テナントが付与済みでも、alice の REVOKE は bob の判定を変えない。
    let mut b = owner(1);
    run(&core, "bob", &mut b, "GRANT USAGE ON SCHEMA s TO rb");
    let mut txn = core.new_session_transaction();
    step_ok(&core, "alice", &mut a, &mut txn, "BEGIN");
    step_ok(
        &core,
        "alice",
        &mut a,
        &mut txn,
        "GRANT USAGE ON SCHEMA s TO rb",
    );
    step_ok(
        &core,
        "alice",
        &mut a,
        &mut txn,
        "REVOKE USAGE ON SCHEMA s FROM rb",
    );
    assert!(observe(&core, "bob", member(1), SEL).starts_with("rows"));
    step_ok(&core, "alice", &mut a, &mut txn, "ROLLBACK");
}

/// 他テナントだけにあるロール・SCHEMA を指す GRANT は、他テナントの定義が無い DB と同じ応答（バイト単位）。
#[test]
fn foreign_names_answer_like_absent_ones() {
    let sqls = [
        "GRANT USAGE ON SCHEMA bobonly TO rb",
        "GRANT USAGE ON SCHEMA s TO bobrole",
        "REVOKE USAGE ON SCHEMA bobonly FROM rb",
    ];
    let mut answers = Vec::new();
    for with_others in [true, false] {
        let (core, _g) = world(&format!("sql4039-ten2-{with_others}"), with_others);
        if with_others {
            let mut o = SessionState::default();
            o.allow_ddl();
            run(&core, "bob", &mut o, "CREATE ROLE bobrole");
            let mut b = owner(1);
            run(&core, "bob", &mut b, "CREATE SCHEMA bobonly");
        }
        let mut a = owner(0);
        let mut out = Vec::new();
        for sql in sqls {
            let mut txn = core.new_session_transaction();
            step_ok(&core, "alice", &mut a, &mut txn, "BEGIN");
            out.push(step(&core, "alice", &mut a, &mut txn, sql));
            let _ = core.execute_sql_in_txn(&ctx("alice"), &mut a, &mut txn, "ROLLBACK");
        }
        answers.push(out);
    }
    assert_eq!(answers[0], answers[1]);
    for a in &answers[0] {
        assert!(!a.starts_with("rows") && a.contains('|'), "{a}");
    }
}
