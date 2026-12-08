//! `sql4154_*` 共通の定義（Issue #4154。SQL-80・SQL-40 のポインタ。親 #3713）。
//!
//! ロールの DDL・所有者の変更だけを積んだ明示 Tx の後続文を、同じ DDL を autocommit で先に確定させた世界の
//! DDL を積んでいない Tx（オラクル）と比べる。世界・主体・実行の補助は `sql4039_common`・`sql4040_common` を使う
//! （`rb` は ACL で判定される非所有者で `grp` のメンバー。表の権限は SELECT・INSERT・UPDATE・DELETE・TRUNCATE、SCHEMA の USAGE は無い）。

const USAGE: &str = "GRANT USAGE ON SCHEMA s TO rb";
const REVOKE_ALL_T: &str = "REVOKE SELECT, INSERT, UPDATE, DELETE, TRUNCATE ON t FROM rb";
const REVOKE_ALL_ST: &str = "REVOKE SELECT, INSERT, UPDATE, DELETE, TRUNCATE ON s.t FROM rb";
const GRANT_ALL_T_GRP: &str = "GRANT SELECT, INSERT, UPDATE, DELETE, TRUNCATE ON t TO grp";
const GRANT_ALL_ST_GRP: &str = "GRANT SELECT, INSERT, UPDATE, DELETE, TRUNCATE ON s.t TO grp";
const GRANT_ALL_T_RC: &str = "GRANT SELECT, INSERT, UPDATE, DELETE, TRUNCATE ON t TO rc";
const GRANT_ALL_ST_RC: &str = "GRANT SELECT, INSERT, UPDATE, DELETE, TRUNCATE ON s.t TO rc";

pub(crate) struct Case {
    pub(crate) name: &'static str,
    pub(crate) pre: &'static [&'static str],
    pub(crate) ddls: &'static [&'static str],
}

pub(crate) const CASES: &[Case] = &[
    Case {
        name: "owner-gain-table",
        pre: &[USAGE, REVOKE_ALL_T, REVOKE_ALL_ST],
        ddls: &["ALTER TABLE t OWNER TO rb", "ALTER TABLE s.t OWNER TO rb"],
    },
    Case {
        name: "owner-lose-table",
        pre: &[
            USAGE,
            REVOKE_ALL_T,
            REVOKE_ALL_ST,
            "ALTER TABLE t OWNER TO rb",
            "ALTER TABLE s.t OWNER TO rb",
        ],
        ddls: &["ALTER TABLE t OWNER TO rc", "ALTER TABLE s.t OWNER TO rc"],
    },
    Case {
        name: "owner-gain-schema",
        pre: &[REVOKE_ALL_T, REVOKE_ALL_ST],
        ddls: &["ALTER SCHEMA s OWNER TO rb"],
    },
    Case {
        name: "owner-lose-schema",
        pre: &[REVOKE_ALL_T, REVOKE_ALL_ST, "ALTER SCHEMA s OWNER TO rb"],
        ddls: &["ALTER SCHEMA s OWNER TO rc"],
    },
    Case {
        name: "owner-unrelated",
        pre: &[USAGE],
        ddls: &["ALTER TABLE t OWNER TO rc"],
    },
    Case {
        name: "membership-revoke",
        pre: &[
            USAGE,
            REVOKE_ALL_T,
            REVOKE_ALL_ST,
            GRANT_ALL_T_GRP,
            GRANT_ALL_ST_GRP,
        ],
        ddls: &["REVOKE grp FROM rb"],
    },
    Case {
        name: "membership-grant",
        pre: &[
            USAGE,
            REVOKE_ALL_T,
            REVOKE_ALL_ST,
            GRANT_ALL_T_RC,
            GRANT_ALL_ST_RC,
        ],
        ddls: &["GRANT rc TO rb"],
    },
    Case {
        name: "membership-revoke-then-grant",
        pre: &[USAGE, REVOKE_ALL_T, REVOKE_ALL_ST, GRANT_ALL_T_GRP],
        ddls: &["REVOKE grp FROM rb", "GRANT grp TO rb"],
    },
    Case {
        name: "noinherit",
        pre: &[USAGE, REVOKE_ALL_T, REVOKE_ALL_ST, GRANT_ALL_T_GRP],
        ddls: &["ALTER ROLE rb NOINHERIT"],
    },
    Case {
        name: "create-role-and-membership",
        pre: &[USAGE, REVOKE_ALL_T, REVOKE_ALL_ST],
        ddls: &[
            "CREATE ROLE rn",
            "GRANT SELECT, INSERT, UPDATE, DELETE, TRUNCATE ON t TO rn",
            "GRANT rn TO rb",
        ],
    },
    Case {
        name: "drop-unrelated-role",
        pre: &[USAGE, "CREATE ROLE rd"],
        ddls: &["DROP ROLE rd"],
    },
    Case {
        name: "alter-role-attributes",
        pre: &[USAGE],
        ddls: &["ALTER ROLE rb NOLOGIN"],
    },
];
