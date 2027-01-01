//! ロール・所有者の DDL だけを積んだ明示 Tx の後続文が、同じ DDL を autocommit で先に確定させた世界（オラクル）と結果・SQLSTATE・
//! 判定順で一致することの固定（Issue #4154。SQL-80・SQL-40・RLS-12・RLS-13 のポインタ）。
//! 簡易クエリ・拡張クエリ（Parse の前後）・COPY を、ACL で判定される非所有者 `rb` で観測する。

use crate::sql4039_common::{
    ctx, member, observe, owner, run_world, step, step_ok, world, World as SimpleWorld,
};
use crate::sql4040_common::{run_world_ext, Entry, ParseAt, World, PARSE_FAILED, SKIPPED};
use crate::sql4151_common::READS;
use crate::sql4152_common::WRITES;
use crate::sql4154_common::CASES;

fn all_scenarios() -> Vec<&'static [&'static str]> {
    READS.iter().chain(WRITES.iter()).copied().collect()
}

/// どのケースも、簡易クエリ（COPY の開始を含む）の結果がオラクルと一致する。
#[test]
fn simple_in_txn_matches_the_committed_oracle() {
    let scenarios = all_scenarios();
    for c in CASES {
        let oracle = run_world(
            &format!("o4154-{}", c.name),
            SimpleWorld::Oracle,
            c.pre,
            c.ddls,
            &scenarios,
        );
        let target = run_world(
            &format!("t4154-{}", c.name),
            SimpleWorld::Target,
            c.pre,
            c.ddls,
            &scenarios,
        );
        assert_eq!(oracle, target, "{}", c.name);
    }
}

/// DDL の後に Parse する拡張クエリは、オラクルの拡張クエリと一致する。DDL の前に Parse した文は、DDL の後の判定が拒否なら
/// 決して通らない（古い ACL・閉包・所有者で通さない）。
#[test]
fn extended_in_txn_matches_the_committed_oracle() {
    let scenarios = all_scenarios();
    let accepted = |v: &str| {
        v.contains("=> rows")
            || v.contains("=> copy-to ok")
            || v.contains("=> Explain")
            || v.contains("=> Insert")
            || v.contains("=> UPDATE")
            || v.contains("=> DELETE")
            || v.contains("=> Truncate")
            || v.contains("=> copy-from ok")
    };
    // 検査が実際に当たった回数。成功の出力の形が変わって `accepted` が常に偽になると、すり抜けの検査が
    // 無言で空振りするため、最後に 1 回以上当たったことを固定する。
    let mut checked = 0usize;
    // Parse の時点ごとの、後の段が拒否した組の数。
    let mut late_denials = [0usize; 2];
    for c in CASES {
        let run = |kind, parse_at| {
            run_world_ext(
                &format!("e4154-{}", c.name),
                kind,
                Entry::Extended,
                parse_at,
                c.pre,
                c.ddls,
                &scenarios,
            )
        };
        let oracle = run(World::Oracle, ParseAt::AfterDdl);
        let after = run(World::Target, ParseAt::AfterDdl);
        assert_eq!(oracle, after, "{}", c.name);
        for (late, parse_at) in late_denials
            .iter_mut()
            .zip([ParseAt::BeforeDdl, ParseAt::BeforeDdlWithUsage])
        {
            let before = run(World::Target, parse_at);
            for (rb, ra) in before.iter().zip(&after) {
                for (b, a) in rb.iter().zip(ra) {
                    if accepted(b) {
                        checked += 1;
                    }
                    // 後の段の拒否を確かめた組（Parse は通り、DDL の後の判定が拒否する）。
                    let judged = b != SKIPPED && !b.starts_with(PARSE_FAILED);
                    *late += usize::from(judged && a.contains("=> 42501|"));
                    assert!(
                        !(accepted(b) && !accepted(a)),
                        "{} {parse_at:?}: {b} / {a}",
                        c.name
                    );
                }
            }
        }
    }
    assert!(
        checked > 0,
        "no accepted output was observed; the output shape may have changed"
    );
    assert!(
        late_denials.iter().all(|n| *n > 0),
        "no denial after Parse was checked: {late_denials:?}"
    );
}

/// 絶対値。所有者を失う・メンバーシップを剥奪される・継承を切ると `42501`、得ると成功する。
#[test]
fn losing_access_rejects_with_42501_and_gaining_accepts() {
    let sel: &[&[&str]] = &[
        &["SELECT a FROM t ORDER BY a"],
        &["INSERT INTO t (a) VALUES ('n')"],
        &["COPY t TO STDOUT"],
    ];
    for (name, denied) in [
        ("owner-lose-table", true),
        ("owner-gain-table", false),
        ("membership-revoke", true),
        ("membership-grant", false),
        ("create-role-and-membership", false),
    ] {
        let c = CASES.iter().find(|c| c.name == name).expect("case");
        let rows = run_world("a4154", SimpleWorld::Target, c.pre, c.ddls, sel);
        for row in &rows {
            assert_eq!(row[0].starts_with("42501"), denied, "{name}: {rows:?}");
        }
        assert_eq!(rows[0][0].starts_with("rows"), !denied, "{name}: {rows:?}");
        for parse_at in [ParseAt::AfterDdl, ParseAt::BeforeDdl] {
            let ext = run_world_ext(
                "ae4154",
                World::Target,
                Entry::Extended,
                parse_at,
                c.pre,
                c.ddls,
                sel,
            );
            if denied {
                for row in &ext {
                    assert!(!row[0].contains("=> rows"), "{name}: {parse_at:?}: {ext:?}");
                }
            } else if parse_at == ParseAt::AfterDdl {
                assert!(ext[0][0].contains("=> rows"), "{name}: {ext:?}");
            }
        }
    }
}

/// `SET ROLE`・`RESET ROLE` は、ロール・所有者の DDL を積んだ Tx で受理し、同じ Tx の未確定のメンバーシップで
/// 判定する（Issue #4354）。剥奪の後に古いメンバーシップで切り替えない。文は切り替える本人（`rb`）が流す。
#[test]
fn set_role_reads_the_memberships_of_the_same_transaction() {
    let (core, _g) = world("sql4154-setrole", false);
    for (ddl, expected) in [
        ("REVOKE grp FROM rb", "42501|"),
        ("ALTER TABLE t OWNER TO rb", "SetRole"),
        ("CREATE ROLE rn", "SetRole"),
    ] {
        for stmt in ["SET ROLE grp", "RESET ROLE"] {
            let mut a = owner(0);
            let mut m = member(0);
            let mut txn = core.new_session_transaction();
            step_ok(&core, "alice", &mut a, &mut txn, "BEGIN");
            step_ok(&core, "alice", &mut a, &mut txn, ddl);
            let r = step(&core, "alice", &mut m, &mut txn, stmt);
            let want = if stmt == "RESET ROLE" {
                "SetRole"
            } else {
                expected
            };
            assert!(r.starts_with(want), "{ddl} / {stmt}: {r}");
            assert!(
                !r.contains("grp") && !r.contains("rb"),
                "{ddl} / {stmt}: {r}"
            );
            let _ = core.execute_sql_in_txn(&ctx("alice"), &mut a, &mut txn, "ROLLBACK");
        }
    }
}

/// 他の種別・DDL との混在は受理し（結果はオラクルと一致: `sql4345_guarded_mixtures`）、カーソルは固定文言の `0A000` で閉じたまま。
// tracked: #3533
#[test]
fn mixtures_are_accepted_and_unlisted_forms_stay_closed() {
    let mixes: &[&[&str]] = &[
        &["CREATE ROLE rn", "ALTER TABLE t ENABLE ROW LEVEL SECURITY"],
        &["ALTER TABLE t OWNER TO rc", "CREATE TABLE late (a TEXT)"],
        &["ALTER TABLE t OWNER TO rc", "ALTER TABLE t RENAME TO t2"],
        &["CREATE ROLE rn", "CREATE SCHEMA s2"],
    ];
    for ddls in mixes {
        let (core, _g) = world("sql4154-mix", false);
        let mut a = owner(0);
        let mut txn = core.new_session_transaction();
        step_ok(&core, "alice", &mut a, &mut txn, "BEGIN");
        for d in *ddls {
            step_ok(&core, "alice", &mut a, &mut txn, d);
        }
        let r = step(&core, "alice", &mut a, &mut txn, "SELECT a FROM s.t");
        assert!(r.starts_with("rows"), "{ddls:?}: {r}");
    }
    {
        let stmt = "DECLARE c CURSOR FOR SELECT a FROM t";
        let (core, _g) = world("sql4154-unlisted", false);
        let mut a = owner(0);
        let mut txn = core.new_session_transaction();
        step_ok(&core, "alice", &mut a, &mut txn, "BEGIN");
        step_ok(&core, "alice", &mut a, &mut txn, "CREATE ROLE rn");
        let r = step(&core, "alice", &mut a, &mut txn, stmt);
        assert!(r.starts_with("0A000|"), "{stmt}: {r}");
    }
}

/// `ROLLBACK TO`・`ROLLBACK` の後は古い所有者・メンバーシップへ戻る。
#[test]
fn rewinds_follow_the_acl_catalog_state() {
    let (core, _g) = world("sql4154-rw", false);
    let mut a = owner(0);
    let mut m = member(0);
    let revoke_all = "REVOKE SELECT, INSERT, UPDATE, DELETE, TRUNCATE ON t FROM rb";
    let sel = "SELECT a FROM t ORDER BY a";
    let mut txn = core.new_session_transaction();
    step_ok(&core, "alice", &mut a, &mut txn, "BEGIN");
    step_ok(&core, "alice", &mut a, &mut txn, "SAVEPOINT p");
    step_ok(&core, "alice", &mut a, &mut txn, revoke_all);
    step_ok(
        &core,
        "alice",
        &mut a,
        &mut txn,
        "ALTER TABLE t OWNER TO rb",
    );
    assert!(step(&core, "alice", &mut m, &mut txn, sel).starts_with("rows"));
    step_ok(&core, "alice", &mut a, &mut txn, "ROLLBACK TO p");
    assert!(step(&core, "alice", &mut m, &mut txn, sel).starts_with("rows"));
    step_ok(&core, "alice", &mut a, &mut txn, revoke_all);
    assert!(step(&core, "alice", &mut m, &mut txn, sel).starts_with("42501"));
    step_ok(&core, "alice", &mut a, &mut txn, "ROLLBACK");
    let mut txn = core.new_session_transaction();
    step_ok(&core, "alice", &mut a, &mut txn, "BEGIN");
    assert!(step(&core, "alice", &mut m, &mut txn, sel).starts_with("rows"));
    step_ok(&core, "alice", &mut a, &mut txn, "ROLLBACK");
}

/// alice の Tx の所有者変更・メンバーシップの剥奪は、bob・carol の応答を変えない。文言に他テナントの名前を含めない。
#[test]
fn other_tenants_are_unaffected() {
    let (core, _g) = world("sql4154-tenants", true);
    let observe_others = |core: &engine::core::EngineCore| {
        let mut out = Vec::new();
        for (i, t) in ["bob", "carol"].iter().enumerate() {
            for q in ["SELECT a FROM t ORDER BY a", "SELECT a FROM s.t ORDER BY a"] {
                out.push(observe(core, t, member(i + 1), q));
            }
        }
        out
    };
    let before = observe_others(&core);
    let mut a = owner(0);
    let mut txn = core.new_session_transaction();
    step_ok(&core, "alice", &mut a, &mut txn, "BEGIN");
    step_ok(
        &core,
        "alice",
        &mut a,
        &mut txn,
        "REVOKE SELECT, INSERT, UPDATE, DELETE, TRUNCATE ON t FROM rb",
    );
    step_ok(
        &core,
        "alice",
        &mut a,
        &mut txn,
        "ALTER TABLE t OWNER TO rc",
    );
    step_ok(&core, "alice", &mut a, &mut txn, "REVOKE grp FROM rb");
    step_ok(&core, "alice", &mut a, &mut txn, "CREATE ROLE rn");
    let mut m = member(0);
    let r = step(&core, "alice", &mut m, &mut txn, "SELECT a FROM t");
    assert!(r.starts_with("42501"), "{r}");
    assert!(!r.contains("bob") && !r.contains("carol"), "{r}");
    assert_eq!(before, observe_others(&core));
    step_ok(&core, "alice", &mut a, &mut txn, "ROLLBACK");
    assert_eq!(before, observe_others(&core));
}
