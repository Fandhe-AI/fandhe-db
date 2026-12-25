//! guarded の種別の混在と、表・SCHEMA・`dropped`・改名の DDL との混在を受理した Tx の後続文が、同じ DDL を autocommit で
//! 先に確定させた世界（オラクル）と結果・SQLSTATE・状態まで一致することの固定（Issue #4345。SQL-80・SQL-40・RLS-13・TABLE-45 のポインタ）。
//! `removed`・SCHEMA の改名／削除を含む混在は固定文言の `0A000` のまま。他テナントの有無で応答は変わらない。

use crate::sql4039_common::{member, observe, owner, run_world, step, step_ok, world, World};
use crate::sql4151_common::READS;
use crate::sql4152_common::WRITES;

pub(crate) struct Mix {
    pub(crate) name: &'static str,
    pub(crate) pre: &'static [&'static str],
    pub(crate) ddls: &'static [&'static str],
}

pub(crate) const REVOKE_T: &str = "REVOKE SELECT ON t FROM rb";
const REVOKE_ALL_T: &str = "REVOKE SELECT, INSERT, UPDATE, DELETE, TRUNCATE ON t FROM rb";
pub(crate) const USAGE: &str = "GRANT USAGE ON SCHEMA s TO rb";

/// 受理する混在（オラクルと完全一致を要求する）。
pub(crate) const ACCEPTED: &[Mix] = &[
    Mix {
        name: "usage-revoke-and-add-column",
        pre: &[USAGE],
        ddls: &[
            "REVOKE USAGE ON SCHEMA s FROM rb",
            "ALTER TABLE t ADD COLUMN z TEXT",
        ],
    },
    Mix {
        name: "usage-grant-and-create-table",
        pre: &[],
        ddls: &[USAGE, "CREATE TABLE late (a TEXT)"],
    },
    Mix {
        name: "privilege-revoke-and-role",
        pre: &[],
        ddls: &[REVOKE_T, "CREATE ROLE extra"],
    },
    Mix {
        name: "privilege-revoke-and-policy",
        pre: &[],
        ddls: &[REVOKE_ALL_T, "ALTER TABLE t ENABLE ROW LEVEL SECURITY"],
    },
    Mix {
        name: "privilege-and-usage",
        pre: &[],
        ddls: &[USAGE, "REVOKE SELECT ON s.t FROM rb"],
    },
    Mix {
        name: "privilege-and-table",
        pre: &[],
        ddls: &[REVOKE_T, "CREATE TABLE late (a TEXT)"],
    },
    Mix {
        name: "privilege-and-add-column",
        pre: &[],
        ddls: &[REVOKE_ALL_T, "ALTER TABLE t ADD COLUMN z TEXT"],
    },
    Mix {
        name: "owner-and-role",
        pre: &[],
        ddls: &["ALTER TABLE t OWNER TO rc", "CREATE ROLE extra"],
    },
    Mix {
        name: "privilege-and-schema-added",
        pre: &[],
        ddls: &[REVOKE_T, "CREATE SCHEMA fresh"],
    },
    Mix {
        name: "usage-and-schema-added",
        pre: &[],
        ddls: &[USAGE, "CREATE SCHEMA fresh"],
    },
    Mix {
        name: "privilege-and-dropped",
        pre: &[],
        ddls: &[REVOKE_T, "CREATE TABLE late (a TEXT)", "DROP TABLE late"],
    },
    Mix {
        name: "privilege-and-rename-table",
        pre: &["CREATE TABLE old (a TEXT)"],
        ddls: &[REVOKE_T, "ALTER TABLE old RENAME TO fresh"],
    },
    Mix {
        name: "privilege-and-rename-column",
        pre: &[],
        ddls: &[REVOKE_ALL_T, "ALTER TABLE t RENAME COLUMN a TO b"],
    },
    Mix {
        name: "privilege-and-drop-function",
        pre: &["CREATE FUNCTION f4345() RETURNS INT LANGUAGE sql AS $$ SELECT 1 $$"],
        ddls: &[REVOKE_T, "DROP FUNCTION f4345"],
    },
    Mix {
        name: "privilege-and-create-function",
        pre: &[],
        ddls: &[
            "CREATE FUNCTION g4345() RETURNS INT LANGUAGE sql AS $$ SELECT 1 $$",
            REVOKE_T,
        ],
    },
];

/// 閉じたままの混在（`removed`・SCHEMA の改名／削除）。
pub(crate) const CLOSED: &[Mix] = &[
    Mix {
        name: "privilege-and-drop-schema",
        pre: &["CREATE SCHEMA gone"],
        ddls: &[REVOKE_T, "DROP SCHEMA gone CASCADE"],
    },
    Mix {
        name: "usage-and-drop-schema",
        pre: &["CREATE SCHEMA gone"],
        ddls: &[USAGE, "DROP SCHEMA gone CASCADE"],
    },
    Mix {
        name: "privilege-and-rename-schema",
        pre: &["CREATE SCHEMA gone"],
        ddls: &[REVOKE_T, "ALTER SCHEMA gone RENAME TO gone2"],
    },
];

fn scenarios() -> Vec<&'static [&'static str]> {
    READS.iter().chain(WRITES.iter()).copied().collect()
}

fn first_word(v: &str) -> &str {
    v.split(['|', ' ']).next().unwrap_or("")
}

#[test]
fn accepted_mixtures_match_the_oracle() {
    let sc = scenarios();
    let mut observed_denied = 0usize;
    for c in ACCEPTED {
        let o = run_world(
            &format!("o4345-{}", c.name),
            World::Oracle,
            c.pre,
            c.ddls,
            &sc,
        );
        let t = run_world(
            &format!("t4345-{}", c.name),
            World::Target,
            c.pre,
            c.ddls,
            &sc,
        );
        for (i, (ro, rt)) in o.iter().zip(&t).enumerate() {
            assert_eq!(ro, rt, "{} {:?}", c.name, sc[i]);
            observed_denied += ro.iter().filter(|v| first_word(v) == "42501").count();
        }
    }
    assert!(observed_denied > 0, "no denied cell observed");
}

// tracked: #3533
// intentional: docs/design/explicit-transaction.md
#[test]
fn closed_mixtures_keep_the_fixed_rejection_without_names() {
    let sc = scenarios();
    for c in CLOSED {
        let t = run_world(
            &format!("c4345-{}", c.name),
            World::Target,
            c.pre,
            c.ddls,
            &sc,
        );
        for (i, rt) in t.iter().enumerate() {
            let first = &rt[0];
            if first_word(first) == "0A000" {
                for banned in ["f4345", "g4345", "gone", "fresh", "alice", "bob", "carol"] {
                    assert!(!first.contains(banned), "{} {:?}: {first}", c.name, sc[i]);
                }
            }
        }
        // 受理されるセルがある場合、結果はオラクルと一致するか固定文言の 0A000 のどちらか。
        let o = run_world(
            &format!("co4345-{}", c.name),
            World::Oracle,
            c.pre,
            c.ddls,
            &sc,
        );
        for (i, (ro, rt)) in o.iter().zip(&t).enumerate() {
            for (vo, vt) in ro.iter().zip(rt) {
                if first_word(vt) == "0A000" {
                    break;
                }
                // 確定済みの ACL を引く側は、オラクルが通す文を拒否側（`42501`）へ倒すだけで、通さない文を通さない。
                if vo != vt {
                    assert_eq!(
                        first_word(vt),
                        "42501",
                        "{} {:?}: {vo} / {vt}",
                        c.name,
                        sc[i]
                    );
                    break;
                }
            }
        }
        // 権限のある後続の書き込みは必ず閉じる（removed を含む混在は受理を増やさない）。
        let write = &t[READS.len()][0];
        assert_eq!(first_word(write), "0A000", "{}: {write}", c.name);
    }
}

/// 未確定の DDL は他セッションから見えず、他テナントの有無で応答が変わらない。
#[test]
fn uncommitted_mixture_is_invisible_and_tenants_do_not_matter() {
    let mut seen = Vec::new();
    for others in [false, true] {
        let (core, _g) = world("sql4345-tenants", others);
        let mut a = owner(0);
        let mut m = member(0);
        let mut txn = core.new_session_transaction();
        step_ok(&core, "alice", &mut a, &mut txn, "BEGIN");
        for sql in [REVOKE_T, "CREATE TABLE late (a TEXT)", "CREATE ROLE extra"] {
            step_ok(&core, "alice", &mut a, &mut txn, sql);
        }
        let inside = [
            step(&core, "alice", &mut m, &mut txn, "SELECT a FROM t"),
            step(&core, "alice", &mut m, &mut txn, "SELECT a FROM late"),
        ];
        let outside = [
            observe(&core, "alice", member(0), "SELECT a FROM t ORDER BY a"),
            observe(&core, "alice", member(0), "SELECT a FROM late"),
        ];
        assert!(outside[0].starts_with("rows"), "{outside:?}");
        assert!(outside[1].starts_with("42P01"), "{outside:?}");
        for banned in ["bob", "carol"] {
            assert!(inside.iter().all(|s| !s.contains(banned)));
        }
        let mut others_view = Vec::new();
        if others {
            for (i, t) in ["bob", "carol"].iter().enumerate() {
                for q in ["SELECT a FROM t ORDER BY a", "SELECT a FROM late"] {
                    others_view.push(observe(&core, t, member(i + 1), q));
                }
            }
            assert!(others_view.iter().any(|v| v.starts_with("42P01")));
            assert!(!others_view
                .iter()
                .any(|v| v.contains("late") && v.starts_with("rows")));
        }
        seen.push(inside);
    }
    assert_eq!(seen[0], seen[1]);
}
