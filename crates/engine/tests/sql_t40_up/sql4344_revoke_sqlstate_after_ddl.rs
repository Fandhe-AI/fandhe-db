//! 同じ Tx の `REVOKE`・メンバーシップの剥奪・所有者の変更に、結線していない DDL（表の列追加・種別の混在）を重ねた Tx で、
//! 権限を失った主体 `rb` の簡易クエリ・COPY の SQLSTATE が、同じ DDL を autocommit で確定させた世界（オラクル）と
//! 一致することの固定（Issue #4344。SQL-80・SQL-40 のポインタ。親 #3533）。

use crate::sql4039_common::{member, observe, owner, run_world, step, step_ok, world, World};
use crate::sql4151_common::READS;
use crate::sql4152_common::WRITES;

const REVOKE_ALL_T: &str = "REVOKE SELECT, INSERT, UPDATE, DELETE, TRUNCATE ON t FROM rb";
const REVOKE_ALL_ST: &str = "REVOKE SELECT, INSERT, UPDATE, DELETE, TRUNCATE ON s.t FROM rb";
const GRANT_ALL_T_GRP: &str = "GRANT SELECT, INSERT, UPDATE, DELETE, TRUNCATE ON t TO grp";

struct Mixed {
    name: &'static str,
    pre: &'static [&'static str],
    ddls: &'static [&'static str],
}

const MIXED: &[Mixed] = &[
    Mixed {
        name: "revoke-after-add-column",
        pre: &[],
        ddls: &["ALTER TABLE t ADD COLUMN z TEXT", REVOKE_ALL_T],
    },
    Mixed {
        name: "revoke-before-add-column",
        pre: &[],
        ddls: &[REVOKE_ALL_T, "ALTER TABLE t ADD COLUMN z TEXT"],
    },
    Mixed {
        name: "revoke-both-after-create-table",
        pre: &[],
        ddls: &["CREATE TABLE late (a TEXT)", REVOKE_ALL_T, REVOKE_ALL_ST],
    },
    Mixed {
        name: "membership-revoke-after-add-column",
        pre: &[REVOKE_ALL_T, REVOKE_ALL_ST, GRANT_ALL_T_GRP],
        ddls: &["ALTER TABLE t ADD COLUMN z TEXT", "REVOKE grp FROM rb"],
    },
    Mixed {
        name: "owner-lose-after-add-column",
        pre: &[REVOKE_ALL_T, "ALTER TABLE t OWNER TO rb"],
        ddls: &[
            "ALTER TABLE t ADD COLUMN z TEXT",
            "ALTER TABLE t OWNER TO rc",
        ],
    },
];

fn scenarios() -> Vec<&'static [&'static str]> {
    READS.iter().chain(WRITES.iter()).copied().collect()
}

fn first_word(v: &str) -> &str {
    v.split(['|', ' ']).next().unwrap_or("")
}

/// どのセルも、オラクルが `42501` なら `42501`。オラクルが受理する文は受理に化けず、固定文言の `0A000` かオラクルと同じ結果。
#[test]
// tracked: #4345
fn revoked_principal_gets_the_oracle_sqlstate() {
    let sc = scenarios();
    let mut denied = 0usize;
    for c in MIXED {
        let o = run_world(
            &format!("o4344-{}", c.name),
            World::Oracle,
            c.pre,
            c.ddls,
            &sc,
        );
        let t = run_world(
            &format!("t4344-{}", c.name),
            World::Target,
            c.pre,
            c.ddls,
            &sc,
        );
        for (i, (ro, rt)) in o.iter().zip(&t).enumerate() {
            for (j, (vo, vt)) in ro.iter().zip(rt).enumerate() {
                if first_word(vo) == "42501" {
                    denied += 1;
                    assert_eq!(
                        first_word(vt),
                        "42501",
                        "{} {:?}[{j}]: {vo} / {vt}",
                        c.name,
                        sc[i]
                    );
                    assert_eq!(vo, vt, "{} {:?}[{j}]", c.name, sc[i]);
                } else {
                    assert!(
                        vo == vt || first_word(vt) == "0A000",
                        "{} {:?}[{j}]: {vo} / {vt}",
                        c.name,
                        sc[i]
                    );
                }
            }
        }
    }
    assert!(denied > 0, "no denied cell observed");
}

/// 他テナントの有無で応答と他テナントの観測が変わらず、文言に他テナント名を含まない。
#[test]
fn other_tenants_do_not_change_the_response() {
    let observe_others = |core: &engine::core::EngineCore| {
        let mut out = Vec::new();
        for (i, t) in ["bob", "carol"].iter().enumerate() {
            for q in ["SELECT a FROM t ORDER BY a", "SELECT a FROM s.t ORDER BY a"] {
                out.push(observe(core, t, member(i + 1), q));
            }
        }
        out
    };
    let mut seen = Vec::new();
    for others in [false, true] {
        let (core, _g) = world("sql4344-tenants", others);
        let before = if others {
            observe_others(&core)
        } else {
            vec![]
        };
        let mut a = owner(0);
        let mut txn = core.new_session_transaction();
        step_ok(&core, "alice", &mut a, &mut txn, "BEGIN");
        for d in ["ALTER TABLE t ADD COLUMN z TEXT", REVOKE_ALL_T] {
            step_ok(&core, "alice", &mut a, &mut txn, d);
        }
        let mut m = member(0);
        let r = step(&core, "alice", &mut m, &mut txn, "SELECT a FROM t");
        assert!(r.starts_with("42501"), "{r}");
        assert!(!r.contains("bob") && !r.contains("carol"), "{r}");
        seen.push(r);
        if others {
            assert_eq!(before, observe_others(&core));
        }
        step_ok(&core, "alice", &mut a, &mut txn, "ROLLBACK");
        if others {
            assert_eq!(before, observe_others(&core));
        }
    }
    assert_eq!(seen[0], seen[1]);
}

/// 未確定の `REVOKE` は他セッションから見えない（確定済みの権限のまま）。
#[test]
fn uncommitted_revoke_is_invisible_to_other_sessions() {
    let (core, _g) = world("sql4344-invisible", false);
    let before = observe(&core, "alice", member(0), "SELECT a FROM t ORDER BY a");
    let mut a = owner(0);
    let mut txn = core.new_session_transaction();
    step_ok(&core, "alice", &mut a, &mut txn, "BEGIN");
    for d in ["ALTER TABLE t ADD COLUMN z TEXT", REVOKE_ALL_T] {
        step_ok(&core, "alice", &mut a, &mut txn, d);
    }
    assert_eq!(
        before,
        observe(&core, "alice", member(0), "SELECT a FROM t ORDER BY a")
    );
    assert!(before.starts_with("rows"), "{before}");
    step_ok(&core, "alice", &mut a, &mut txn, "ROLLBACK");
}

/// SCHEMA の USAGE の剥奪は、結線していない表の DDL との混在では固定文言の `0A000` のまま閉じる（オラクルは `42501`）。
/// 古い USAGE で受理には化けない。
// tracked: #4345
#[test]
fn usage_revoke_mixed_with_table_ddl_stays_closed() {
    let sc = scenarios();
    let pre: &[&str] = &["GRANT USAGE ON SCHEMA s TO rb"];
    let ddls: &[&str] = &[
        "ALTER TABLE t ADD COLUMN z TEXT",
        "REVOKE USAGE ON SCHEMA s FROM rb",
    ];
    let o = run_world("o4344-usage", World::Oracle, pre, ddls, &sc);
    let t = run_world("t4344-usage", World::Target, pre, ddls, &sc);
    let mut closed = 0usize;
    for (ro, rt) in o.iter().zip(&t) {
        for (vo, vt) in ro.iter().zip(rt) {
            if first_word(vo) == "42501" {
                assert!(vt.contains("|") && !vt.starts_with("rows"), "{vo} / {vt}");
                closed += usize::from(first_word(vt) == "0A000");
            } else {
                assert!(
                    vo == vt || matches!(first_word(vt), "0A000" | "25P02"),
                    "{vo} / {vt}"
                );
            }
        }
    }
    assert!(closed > 0, "the closed form was not observed");
}
