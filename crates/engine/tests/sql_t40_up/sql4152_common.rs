//! `sql4152_*` 共通の定義（Issue #4152。SQL-80・SQL-40 のポインタ。親 #3713）。
//!
//! 権限の DDL だけを積んだ明示 Tx の書き込み系の後続文を、同じ DDL を autocommit で先に確定させた世界の
//! DDL を積んでいない Tx（オラクル）と比べる。世界・主体・実行の補助は `sql4039_common`・`sql4040_common` を使う
//! （`rb` は ACL で判定される非所有者。表の権限は SELECT・INSERT・UPDATE・DELETE・TRUNCATE、SCHEMA の USAGE は無い）。

const USAGE: &str = "GRANT USAGE ON SCHEMA s TO rb";

/// オラクルとの比較に使う書き込み系のシナリオ。拒否された Tx は中断状態になるため、後続の文は `25P02` になる。
pub(crate) const WRITES: &[&[&str]] = &[
    &[
        "INSERT INTO t (a) VALUES ('n')",
        "SELECT a FROM t ORDER BY a",
    ],
    &[
        "INSERT INTO s.t (a) VALUES ('n')",
        "SELECT a FROM s.t ORDER BY a",
    ],
    &["INSERT INTO t VALUES ('n')"],
    &["INSERT INTO t (a) VALUES ('n') RETURNING a"],
    &["INSERT INTO t (a) SELECT a FROM t"],
    &["UPDATE t SET a = 'u'", "SELECT a FROM t ORDER BY a"],
    &["UPDATE t SET a = 'u' WHERE a = 'p1'"],
    &["UPDATE s.t SET a = 'u'"],
    &["DELETE FROM t", "SELECT a FROM t ORDER BY a"],
    &["DELETE FROM t WHERE a = 'p1'"],
    &["DELETE FROM s.t"],
    &["TRUNCATE t", "SELECT a FROM t ORDER BY a"],
    &["TRUNCATE s.t"],
    &["EXPLAIN INSERT INTO t (a) VALUES ('n')"],
    &["EXPLAIN UPDATE t SET a = 'u'"],
    &["EXPLAIN ANALYZE DELETE FROM t"],
    &["COPY t FROM STDIN"],
    &["COPY s.t FROM STDIN"],
    &["COPY t (a) FROM STDIN"],
    &[
        "SET search_path TO s, public",
        "INSERT INTO t (a) VALUES ('n')",
    ],
    &["SET search_path TO s, public", "COPY t FROM STDIN"],
    &["INSERT INTO nosuch.t (a) VALUES ('n')"],
];

pub(crate) struct Case {
    pub(crate) name: &'static str,
    pub(crate) pre: &'static [&'static str],
    pub(crate) ddls: &'static [&'static str],
}

pub(crate) const CASES: &[Case] = &[
    Case {
        name: "revoke-insert",
        pre: &[USAGE],
        ddls: &["REVOKE INSERT ON t FROM rb", "REVOKE INSERT ON s.t FROM rb"],
    },
    Case {
        name: "revoke-update",
        pre: &[USAGE],
        ddls: &["REVOKE UPDATE ON t FROM rb", "REVOKE UPDATE ON s.t FROM rb"],
    },
    Case {
        name: "revoke-delete",
        pre: &[USAGE],
        ddls: &["REVOKE DELETE ON t FROM rb", "REVOKE DELETE ON s.t FROM rb"],
    },
    Case {
        name: "revoke-truncate",
        pre: &[USAGE],
        ddls: &[
            "REVOKE TRUNCATE ON t FROM rb",
            "REVOKE TRUNCATE ON s.t FROM rb",
        ],
    },
    Case {
        name: "revoke-select",
        pre: &[USAGE],
        ddls: &["REVOKE SELECT ON t FROM rb", "REVOKE SELECT ON s.t FROM rb"],
    },
    Case {
        name: "grant-insert",
        pre: &[
            USAGE,
            "REVOKE INSERT ON t FROM rb",
            "REVOKE INSERT ON s.t FROM rb",
        ],
        ddls: &["GRANT INSERT ON t TO rb", "GRANT INSERT ON s.t TO rb"],
    },
    Case {
        name: "grant-update",
        pre: &[
            USAGE,
            "REVOKE UPDATE ON t FROM rb",
            "REVOKE UPDATE ON s.t FROM rb",
        ],
        ddls: &["GRANT UPDATE ON t TO rb", "GRANT UPDATE ON s.t TO rb"],
    },
    Case {
        name: "grant-delete-truncate",
        pre: &[
            USAGE,
            "REVOKE DELETE, TRUNCATE ON t FROM rb",
            "REVOKE DELETE, TRUNCATE ON s.t FROM rb",
        ],
        ddls: &[
            "GRANT DELETE, TRUNCATE ON t TO rb",
            "GRANT DELETE, TRUNCATE ON s.t TO rb",
        ],
    },
    Case {
        name: "revoke-all-then-grant-column-insert",
        pre: &[USAGE],
        ddls: &["REVOKE ALL ON t FROM rb", "GRANT INSERT (a) ON t TO rb"],
    },
    Case {
        name: "revoke-all-then-grant-column-update",
        pre: &[USAGE],
        ddls: &["REVOKE ALL ON t FROM rb", "GRANT UPDATE (a) ON t TO rb"],
    },
    Case {
        name: "revoke-all-grant-update-only",
        pre: &[USAGE],
        ddls: &["REVOKE ALL ON t FROM rb", "GRANT UPDATE ON t TO rb"],
    },
    Case {
        name: "grant-to-public",
        pre: &[USAGE, "REVOKE INSERT ON t FROM rb"],
        ddls: &["GRANT INSERT ON t TO PUBLIC"],
    },
    Case {
        name: "grant-via-group",
        pre: &[USAGE, "REVOKE INSERT ON t FROM rb"],
        ddls: &["GRANT INSERT ON t TO grp"],
    },
    Case {
        name: "revoke-via-group",
        pre: &[
            USAGE,
            "REVOKE INSERT ON t FROM rb",
            "GRANT INSERT ON t TO grp",
        ],
        ddls: &["REVOKE INSERT ON t FROM grp"],
    },
    Case {
        name: "grant-then-revoke",
        pre: &[USAGE, "REVOKE INSERT ON t FROM rb"],
        ddls: &["GRANT INSERT ON t TO rb", "REVOKE INSERT ON t FROM rb"],
    },
    Case {
        name: "revoke-then-grant",
        pre: &[USAGE],
        ddls: &["REVOKE INSERT ON t FROM rb", "GRANT INSERT ON t TO rb"],
    },
    Case {
        name: "grant-other-role",
        pre: &[USAGE, "REVOKE INSERT ON t FROM rb"],
        ddls: &["GRANT INSERT ON t TO rc"],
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
        name: "revoke-all-tables-in-schema",
        pre: &[USAGE],
        ddls: &["REVOKE ALL ON ALL TABLES IN SCHEMA s FROM rb"],
    },
    Case {
        name: "default-privileges",
        pre: &[USAGE],
        ddls: &["ALTER DEFAULT PRIVILEGES GRANT INSERT ON TABLES TO rb"],
    },
];
