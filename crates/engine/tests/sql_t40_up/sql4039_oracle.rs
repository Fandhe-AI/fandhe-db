//! SCHEMA の USAGE の `GRANT`／`REVOKE` だけを積んだ明示 Tx の後続文が、同じ DDL を autocommit で先に確定させた世界
//! （オラクル）と、結果・SQLSTATE・判定順で一致することの固定（Issue #4039。SQL-80・SQL-40 のポインタ）。

use crate::sql4039_common::{run_world, World};

pub(crate) const SCENARIOS: &[&[&str]] = &[
    &["SELECT a FROM s.t ORDER BY a"],
    &[
        "INSERT INTO s.t (a) VALUES ('n')",
        "SELECT a FROM s.t ORDER BY a",
    ],
    &["UPDATE s.t SET a = 'u'"],
    &["DELETE FROM s.t"],
    &["TRUNCATE s.t"],
    &["INSERT INTO t (a) SELECT a FROM s.t"],
    &["EXPLAIN SELECT a FROM s.t"],
    &["COPY s.t TO STDOUT"],
    &["COPY s.t FROM STDIN"],
    &["SET search_path TO s, public", "SELECT a FROM t ORDER BY a"],
    &[
        "SET search_path TO s, public",
        "INSERT INTO t (a) VALUES ('q')",
    ],
    &[
        "SET search_path TO s, public",
        "SELECT current_schemas(false)",
    ],
    &["SELECT a FROM nosuch.t"],
    &["SELECT a FROM s.nosuch"],
    &["SELECT a FROM public.t ORDER BY a"],
];

pub(crate) struct Case {
    pub(crate) name: &'static str,
    pub(crate) pre: &'static [&'static str],
    pub(crate) ddls: &'static [&'static str],
}

pub(crate) const CASES: &[Case] = &[
    Case {
        name: "grant",
        pre: &[],
        ddls: &["GRANT USAGE ON SCHEMA s TO rb"],
    },
    Case {
        name: "grant-public",
        pre: &[],
        ddls: &["GRANT USAGE ON SCHEMA s TO PUBLIC"],
    },
    Case {
        name: "grant-group",
        pre: &[],
        ddls: &["GRANT USAGE ON SCHEMA s TO grp"],
    },
    Case {
        name: "grant-other-role",
        pre: &[],
        ddls: &["GRANT USAGE ON SCHEMA s TO rc"],
    },
    Case {
        name: "revoke",
        pre: &["GRANT USAGE ON SCHEMA s TO rb"],
        ddls: &["REVOKE USAGE ON SCHEMA s FROM rb"],
    },
    Case {
        name: "revoke-public",
        pre: &["GRANT USAGE ON SCHEMA s TO PUBLIC"],
        ddls: &["REVOKE USAGE ON SCHEMA s FROM PUBLIC"],
    },
    Case {
        name: "revoke-group",
        pre: &["GRANT USAGE ON SCHEMA s TO grp"],
        ddls: &["REVOKE USAGE ON SCHEMA s FROM grp"],
    },
    Case {
        name: "grant-then-revoke",
        pre: &[],
        ddls: &[
            "GRANT USAGE ON SCHEMA s TO rb",
            "REVOKE USAGE ON SCHEMA s FROM rb",
        ],
    },
    Case {
        name: "revoke-then-grant",
        pre: &["GRANT USAGE ON SCHEMA s TO rb"],
        ddls: &[
            "REVOKE USAGE ON SCHEMA s FROM rb",
            "GRANT USAGE ON SCHEMA s TO rb",
        ],
    },
    Case {
        name: "two-roles",
        pre: &[],
        ddls: &[
            "GRANT USAGE ON SCHEMA s TO rc",
            "GRANT USAGE ON SCHEMA s TO rb",
        ],
    },
];

/// どのケースも、Tx で積んだ結果がオラクルと一致する。
#[test]
fn usage_ddl_in_txn_matches_the_committed_oracle() {
    for c in CASES {
        let oracle = run_world(
            &format!("o4039-{}", c.name),
            World::Oracle,
            c.pre,
            c.ddls,
            SCENARIOS,
        );
        let target = run_world(
            &format!("t4039-{}", c.name),
            World::Target,
            c.pre,
            c.ddls,
            SCENARIOS,
        );
        assert_eq!(oracle, target, "{}", c.name);
    }
}

/// 期待値の固定（オラクルとの一致だけでは、双方が同じ誤りでも通るため）。
#[test]
fn usage_grant_accepts_and_revoke_rejects_with_42501() {
    let sel: &[&[&str]] = &[&["SELECT a FROM s.t ORDER BY a"]];
    let granted = run_world(
        "p4039-g",
        World::Target,
        &[],
        &["GRANT USAGE ON SCHEMA s TO rb"],
        sel,
    );
    assert!(granted[0][0].starts_with("rows"), "{granted:?}");
    let none = run_world("p4039-n", World::Target, &[], &[], sel);
    assert!(none[0][0].starts_with("42501"), "{none:?}");
    let revoked = run_world(
        "p4039-r",
        World::Target,
        &["GRANT USAGE ON SCHEMA s TO rb"],
        &["REVOKE USAGE ON SCHEMA s FROM rb"],
        sel,
    );
    assert!(revoked[0][0].starts_with("42501"), "{revoked:?}");
}
