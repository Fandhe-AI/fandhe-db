//! `sql4151_*` 共通の定義（Issue #4151。SQL-80・SQL-40 のポインタ。親 #3713）。
//!
//! 権限の `GRANT`／`REVOKE`・`ALTER DEFAULT PRIVILEGES` だけを積んだ明示 Tx の読み取り系の後続文を、「同じ DDL を autocommit で
//! 先に確定させた世界の、DDL を積んでいない Tx」（オラクル）と比べる。世界・主体・実行の補助は `sql4039_common`・`sql4040_common`
//! を使う（`rb` は ACL で判定される非所有者。運用者・所有者のセッションは ACL を引かず、観測が素通りになるため使わない）。

pub(crate) use crate::sql4039_common::{ctx, member, observe, owner, run, step, step_ok, world};

/// オラクルとの比較に使う、受理される読み取り系の文。
pub(crate) const READS: &[&[&str]] = &[
    &["SELECT a FROM s.t ORDER BY a"],
    &["SELECT a FROM t ORDER BY a"],
    &["SELECT count(*) FROM t"],
    &["EXPLAIN SELECT a FROM s.t"],
    &["EXPLAIN SELECT a FROM t"],
    &["EXPLAIN ANALYZE SELECT a FROM t"],
    &["EXPLAIN (VERBOSE) SELECT a FROM t"],
    &["EXPLAIN (FORMAT JSON) SELECT a FROM s.t"],
    &["COPY s.t TO STDOUT"],
    &["COPY t TO STDOUT"],
    &["COPY (SELECT a FROM t) TO STDOUT"],
    &["SET search_path TO s, public", "SELECT a FROM t ORDER BY a"],
    &["SET search_path TO s, public", "COPY t TO STDOUT"],
    &["SELECT a FROM nosuch.t"],
    &["SELECT a FROM s.nosuch"],
    &["SELECT a FROM public.t ORDER BY a"],
];

pub(crate) struct Case {
    pub(crate) name: &'static str,
    pub(crate) pre: &'static [&'static str],
    pub(crate) ddls: &'static [&'static str],
}

const USAGE: &str = "GRANT USAGE ON SCHEMA s TO rb";
const REVOKE_T: &str = "REVOKE SELECT ON t FROM rb";

pub(crate) const CASES: &[Case] = &[
    Case {
        name: "revoke-table",
        pre: &[USAGE],
        ddls: &["REVOKE SELECT ON s.t FROM rb"],
    },
    Case {
        name: "grant-table",
        pre: &[USAGE, "REVOKE SELECT ON s.t FROM rb"],
        ddls: &["GRANT SELECT ON s.t TO rb"],
    },
    Case {
        name: "revoke-public-schema-table",
        pre: &[],
        ddls: &[REVOKE_T],
    },
    Case {
        name: "grant-public-schema-table",
        pre: &[REVOKE_T],
        ddls: &["GRANT SELECT ON t TO rb"],
    },
    Case {
        name: "grant-to-public",
        pre: &[REVOKE_T],
        ddls: &["GRANT SELECT ON t TO PUBLIC"],
    },
    Case {
        name: "grant-via-group",
        pre: &[REVOKE_T],
        ddls: &["GRANT SELECT ON t TO grp"],
    },
    Case {
        name: "revoke-via-group",
        pre: &[REVOKE_T, "GRANT SELECT ON t TO grp"],
        ddls: &["REVOKE SELECT ON t FROM grp"],
    },
    Case {
        name: "grant-column",
        pre: &[REVOKE_T],
        ddls: &["GRANT SELECT (a) ON t TO rb"],
    },
    Case {
        name: "revoke-column",
        pre: &[REVOKE_T, "GRANT SELECT (a) ON t TO rb"],
        ddls: &["REVOKE SELECT (a) ON t FROM rb"],
    },
    Case {
        name: "grant-schema-all",
        pre: &[],
        ddls: &["GRANT ALL ON SCHEMA s TO rb"],
    },
    Case {
        name: "revoke-schema-all",
        pre: &["GRANT ALL ON SCHEMA s TO rb"],
        ddls: &["REVOKE ALL ON SCHEMA s FROM rb"],
    },
    Case {
        name: "grant-usage-with-grant-option",
        pre: &[],
        ddls: &["GRANT USAGE ON SCHEMA s TO rb WITH GRANT OPTION"],
    },
    Case {
        name: "grant-then-revoke",
        pre: &[REVOKE_T],
        ddls: &["GRANT SELECT ON t TO rb", REVOKE_T],
    },
    Case {
        name: "revoke-then-grant",
        pre: &[],
        ddls: &[REVOKE_T, "GRANT SELECT ON t TO rb"],
    },
    Case {
        name: "grant-other-role",
        pre: &[REVOKE_T],
        ddls: &["GRANT SELECT ON t TO rc"],
    },
    Case {
        name: "revoke-all-tables-in-schema",
        pre: &[USAGE],
        ddls: &["REVOKE SELECT ON ALL TABLES IN SCHEMA s FROM rb"],
    },
    Case {
        name: "default-privileges",
        pre: &[],
        ddls: &["ALTER DEFAULT PRIVILEGES GRANT SELECT ON TABLES TO rb"],
    },
];
