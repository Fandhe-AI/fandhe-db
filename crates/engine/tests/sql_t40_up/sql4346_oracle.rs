//! guarded の種別を積んだ Tx で、結合 DML（`UPDATE ... FROM`・`DELETE ... USING`）・`MERGE`・データ変更 CTE とその `EXPLAIN` が、
//! 同じ DDL を autocommit で先に確定させた世界（オラクル）と結果・SQLSTATE まで一致することの固定
//! （Issue #4346。SQL-80・SQL-40・RLS-13・TABLE-45 のポインタ）。閉じる混在は固定文言の `0A000` で名前を含まない。

use crate::sql4039_common::{member, observe, owner, run_world, step, step_ok, world, World};
use crate::sql4345_guarded_mixtures::{Mix, ACCEPTED, CLOSED, REVOKE_T, USAGE};

/// 結合形のシナリオ（各シナリオは新しい Tx で `rb` として流す）。
const JOINED: &[&[&str]] = &[
    &[
        "UPDATE t SET a = 'u' FROM s.t x WHERE t.a <> x.a",
        "SELECT a FROM t ORDER BY a",
    ],
    &["UPDATE t SET a = x.a FROM t AS x WHERE t.a = x.a RETURNING t.a"],
    &[
        "DELETE FROM t USING s.t x WHERE t.a <> x.a",
        "SELECT a FROM t ORDER BY a",
    ],
    &["DELETE FROM t USING t AS x WHERE t.a = x.a RETURNING t.a"],
    &[
        "MERGE INTO t USING s.t x ON t.a = x.a WHEN MATCHED THEN UPDATE SET a = 'm' WHEN NOT MATCHED THEN INSERT (a) VALUES (x.a)",
        "SELECT a FROM t ORDER BY a",
    ],
    &["MERGE INTO t USING (SELECT a FROM s.t) x ON t.a = x.a WHEN MATCHED THEN DELETE"],
    &["WITH d AS (DELETE FROM t RETURNING a) SELECT a FROM d"],
    &[
        "WITH u AS (UPDATE t SET a = 'q' RETURNING a) SELECT a FROM u",
        "SELECT a FROM t ORDER BY a",
    ],
    &["WITH i AS (INSERT INTO t (a) VALUES ('n') RETURNING a) SELECT a FROM t"],
    &["EXPLAIN UPDATE t SET a = 'u' FROM s.t x WHERE t.a <> x.a"],
    &["EXPLAIN DELETE FROM t USING t AS x WHERE t.a = x.a"],
    &["EXPLAIN MERGE INTO t USING t AS x ON t.a = x.a WHEN MATCHED THEN DELETE"],
    &["EXPLAIN ANALYZE DELETE FROM t USING t AS x WHERE t.a = x.a"],
    &["EXPLAIN (VERBOSE) UPDATE t SET a = 'u' FROM s.t x WHERE t.a = x.a"],
];

/// 単位ごとの代表（`ACCEPTED` の混在に加えて、1 単位だけの状態）。
const SINGLE: &[Mix] = &[
    Mix {
        name: "single-privilege-revoke",
        pre: &[],
        ddls: &[REVOKE_T],
    },
    Mix {
        name: "single-usage",
        pre: &[],
        ddls: &[USAGE],
    },
    Mix {
        name: "single-role",
        pre: &[],
        ddls: &["CREATE ROLE extra"],
    },
    Mix {
        name: "single-owner",
        pre: &[],
        ddls: &["ALTER TABLE t OWNER TO rc"],
    },
    Mix {
        name: "single-rls",
        pre: &[],
        ddls: &["ALTER TABLE t ENABLE ROW LEVEL SECURITY"],
    },
    Mix {
        name: "single-policy",
        pre: &[],
        ddls: &[
            "ALTER TABLE t ENABLE ROW LEVEL SECURITY",
            "CREATE POLICY p4346 ON t USING (a <> 'p1')",
        ],
    },
    Mix {
        name: "single-trigger-create",
        pre: &[TRG_FN],
        ddls: &["CREATE TRIGGER g4346 AFTER UPDATE ON s.t FOR EACH ROW EXECUTE FUNCTION trg4346()"],
    },
    Mix {
        name: "single-trigger-drop",
        pre: &[
            TRG_FN,
            "CREATE TRIGGER g4346 AFTER UPDATE ON s.t FOR EACH ROW EXECUTE FUNCTION trg4346()",
        ],
        ddls: &["DROP TRIGGER g4346 ON s.t"],
    },
];

/// トリガ DDL の単位用の関数（両世界で先に確定させる）。
const TRG_FN: &str =
    "CREATE FUNCTION trg4346() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NULL; END $$";

fn first_word(v: &str) -> &str {
    v.split(['|', ' ']).next().unwrap_or("")
}

#[test]
fn joined_forms_match_the_oracle_for_every_accepted_state() {
    let mut accepted_cells = 0usize;
    let mut denied = 0usize;
    for c in ACCEPTED.iter().chain(SINGLE) {
        let o = run_world(
            &format!("o4346-{}", c.name),
            World::Oracle,
            c.pre,
            c.ddls,
            JOINED,
        );
        let t = run_world(
            &format!("t4346-{}", c.name),
            World::Target,
            c.pre,
            c.ddls,
            JOINED,
        );
        for (i, (ro, rt)) in o.iter().zip(&t).enumerate() {
            assert_eq!(ro, rt, "{} {:?}", c.name, JOINED[i]);
            accepted_cells += ro.iter().filter(|v| v.starts_with("rows")).count();
            denied += ro.iter().filter(|v| first_word(v) == "42501").count();
        }
    }
    assert!(accepted_cells > 0, "no accepted cell observed");
    assert!(denied > 0, "no denied cell observed");
}

/// `removed`・SCHEMA の改名／削除との混在は、結合形も固定文言の `0A000`（名前なし）のまま。
// tracked: #4338
// intentional: docs/design/explicit-transaction.md
#[test]
fn closed_mixtures_keep_joined_forms_rejected_without_names() {
    let removed = Mix {
        name: "policy-and-removed",
        pre: &[],
        ddls: &[
            "ALTER TABLE t ENABLE ROW LEVEL SECURITY",
            "ALTER TABLE t RENAME TO t2",
            "ALTER TABLE t2 RENAME TO t",
        ],
    };
    let mut rejected = 0usize;
    for c in CLOSED.iter().chain([&removed]) {
        let t = run_world(
            &format!("c4346-{}", c.name),
            World::Target,
            c.pre,
            c.ddls,
            JOINED,
        );
        for (i, rt) in t.iter().enumerate() {
            let first = &rt[0];
            // 結合形は受理側（オラクルと同じ結果）へ漏れない。権限の無い主体は ACL の `42501` が先に返る。
            let w = first_word(first);
            assert!(
                matches!(w, "0A000" | "42501"),
                "{} {:?}: {first}",
                c.name,
                JOINED[i]
            );
            rejected += usize::from(w == "0A000");
            for banned in ["f4345", "g4345", "gone", "fresh", "alice", "bob", "carol"] {
                assert!(
                    !first.contains(banned),
                    "{} {:?}: {first}",
                    c.name,
                    JOINED[i]
                );
            }
        }
    }
    assert!(rejected > 0);
}

/// 未確定の DDL と結合形の書き込みは他セッションから見えず、他テナントの有無で応答が変わらない。
#[test]
fn joined_writes_are_invisible_and_tenants_do_not_matter() {
    let mut seen = Vec::new();
    for others in [false, true] {
        let (core, _g) = world("sql4346-tenants", others);
        let mut a = owner(0);
        let mut m = member(0);
        let mut txn = core.new_session_transaction();
        step_ok(&core, "alice", &mut a, &mut txn, "BEGIN");
        step_ok(&core, "alice", &mut a, &mut txn, "CREATE ROLE extra");
        let inside = [
            step(
                &core,
                "alice",
                &mut m,
                &mut txn,
                "UPDATE t SET a = 'u' FROM s.t x WHERE t.a <> x.a",
            ),
            step(
                &core,
                "alice",
                &mut m,
                &mut txn,
                "SELECT a FROM t ORDER BY a",
            ),
        ];
        let outside = observe(&core, "alice", member(0), "SELECT a FROM t ORDER BY a");
        assert!(outside.starts_with("rows"), "{outside}");
        assert!(
            !outside.contains("'u'") && !outside.contains("|u"),
            "{outside}"
        );
        for banned in ["bob", "carol"] {
            assert!(inside.iter().all(|s| !s.contains(banned)));
        }
        seen.push(inside);
    }
    assert_eq!(seen[0], seen[1]);
}
