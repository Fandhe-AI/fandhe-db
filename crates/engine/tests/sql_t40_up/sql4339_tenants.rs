//! Issue #4339 の受理形のテナント境界（SQL-80・TABLE-27 のポインタ）。他テナント（bob・carol）が同名の SCHEMA・表・型・
//! ビューを持つ世界と持たない世界で alice の応答と Tx の状態が一致し、未確定の DDL は他テナントと別セッションから
//! 見えないことを固定する。

use engine::core::EngineCore;

use crate::sql4339_common::*;

/// 文列。受理する形と、拒否・エラーになる形を混ぜる。
const SCENARIOS: &[&[&str]] = &[
    &[
        "CREATE OR REPLACE VIEW s.v AS SELECT id FROM s.t",
        "SELECT * FROM s.v ORDER BY id LIMIT 10",
    ],
    &["CREATE OR REPLACE VIEW s.w AS SELECT id FROM s.nosuch"],
    &["CREATE OR REPLACE VIEW bobonly.v AS SELECT id FROM s.t"],
    &["CREATE SCHEMA n", "ALTER TABLE s.t ADD COLUMN m mood"],
    &[
        "CREATE SCHEMA n",
        "ALTER TABLE bobonly.t ADD COLUMN c INTEGER",
    ],
    &[
        "ALTER SCHEMA s RENAME TO s2",
        "CREATE TABLE s2.c AS SELECT id FROM s2.t",
    ],
    &[
        "ALTER SCHEMA s RENAME TO s2",
        "CREATE TABLE c AS SELECT id FROM bobonly.t",
    ],
    &[
        "ALTER SCHEMA s RENAME TO bobonly",
        "CREATE TABLE bobonly.c AS SELECT id FROM bobonly.t",
    ],
    &[
        "DROP SCHEMA s CASCADE",
        "CREATE TABLE s.c AS SELECT id FROM t",
    ],
    &[
        "ALTER SCHEMA s RENAME TO s2",
        "ALTER TABLE s2.t ADD COLUMN m mood",
    ],
    &[
        "ALTER SCHEMA s RENAME TO bobonly",
        "ALTER TABLE bobonly.t ADD COLUMN c INTEGER",
    ],
    &[
        "CREATE SCHEMA n",
        "CREATE OR REPLACE VIEW s.w AS SELECT id FROM s.t",
    ],
    &[
        "ALTER SCHEMA s RENAME TO s2",
        "CREATE OR REPLACE VIEW s2.v AS SELECT id FROM s2.t",
    ],
    &[
        "ALTER SCHEMA s RENAME TO s2",
        "CREATE OR REPLACE VIEW s2.v AS SELECT id FROM bobonly.t",
    ],
];

fn world(label: &str, with_others: bool) -> (EngineCore, crate::temp_db::CleanupGuard) {
    let (core, g) = new_core(label);
    for q in BASE {
        auto(&core, "alice", q);
    }
    auto(&core, "alice", "CREATE TYPE s.mood AS ENUM ('a')");
    if with_others {
        for tenant in ["bob", "carol"] {
            for q in [
                "CREATE SCHEMA s",
                "CREATE TABLE s.t (id BIGINT PRIMARY KEY, body TEXT)",
                "INSERT INTO s.t (id, body) VALUES (100, 'other')",
                "CREATE TYPE s.mood AS ENUM ('z')",
                "CREATE VIEW s.v AS SELECT id FROM s.t",
                "CREATE VIEW s.w AS SELECT id FROM s.t",
                "CREATE SCHEMA bobonly",
                "CREATE TABLE bobonly.t (id BIGINT PRIMARY KEY, body TEXT)",
                "CREATE SCHEMA n",
            ] {
                auto(&core, tenant, q);
            }
        }
    }
    (core, g)
}

#[test]
fn responses_do_not_depend_on_other_tenants_and_uncommitted_ddl_is_invisible() {
    for stmts in SCENARIOS {
        for entry in [Entry::Simple, Entry::Extended] {
            let mut seen = Vec::new();
            for with_others in [false, true] {
                let (core, _g) = world("sql4339-tenants", with_others);
                let observers = || {
                    let mut out = Vec::new();
                    for tenant in ["alice", "bob", "carol"] {
                        for q in [
                            "SELECT * FROM s.t ORDER BY id LIMIT 10",
                            "SELECT * FROM s.v ORDER BY id LIMIT 10",
                            "SELECT * FROM s2.c ORDER BY id LIMIT 10",
                            "SELECT * FROM s.w ORDER BY id LIMIT 10",
                            "SELECT * FROM s2.v ORDER BY id LIMIT 10",
                        ] {
                            out.push(read(&core, tenant, q));
                        }
                    }
                    out
                };
                let before = observers();
                let mut session = session_for("alice");
                let mut txn = core.new_session_transaction();
                tx_ok(&core, &mut session, &mut txn, "BEGIN");
                let mut got = Vec::new();
                for sql in *stmts {
                    let r = match entry {
                        Entry::Simple => tx_as(&core, "alice", &mut session, &mut txn, sql),
                        Entry::Extended => wire_ext(&core, "alice", &mut session, &mut txn, sql),
                    };
                    got.push(format!("{} [{:?}]", verdict(&r), txn.status()));
                }
                // 未確定の DDL は、別セッション（alice の別接続を含む）から見えない。
                assert_eq!(observers(), before, "{stmts:?} {entry:?}");
                tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
                seen.push(got);
            }
            assert_eq!(seen[0], seen[1], "{stmts:?} {entry:?}");
        }
    }
}

/// SCHEMA の DDL の前に Bind した portal は、後の Execute で固定文言の `0A000` に閉じる。
#[test]
// tracked: #3533
fn portals_bound_before_schema_ddl_stay_closed() {
    for sql in [
        "CREATE TABLE c AS SELECT id FROM s.t",
        "ALTER TABLE s.t ADD COLUMN c INTEGER",
        "CREATE OR REPLACE VIEW s.w AS SELECT id FROM s.t",
    ] {
        let (core, _g) = world("sql4339-stale-portal", false);
        let mut session = session_for("alice");
        let mut txn = core.new_session_transaction();
        tx_ok(&core, &mut session, &mut txn, "BEGIN");
        let prepared = std::sync::Arc::new(
            core.parse_sql_prepared_with_declared_in_txn(&session, &txn, sql, &[])
                .expect("parse"),
        );
        let parsed = core
            .bind_refreshed_in_txn(&session, &txn, &prepared, &[])
            .expect("bind");
        tx_ok(&core, &mut session, &mut txn, "ALTER SCHEMA s RENAME TO s2");
        let r = core.execute_prepared_in_txn(
            &crate::sql3748_common::ctx("alice"),
            &mut session,
            &mut txn,
            &prepared,
            &parsed,
        );
        assert_fixed_text(&verdict(&r));
    }
}

/// Tx の版を持たない生の `ParsedSql`（SCHEMA の DDL の前に構文解析した文）は、後の実行で固定文言の `0A000` に閉じる。
#[test]
// intentional: docs/design/explicit-transaction.md
fn raw_statements_parsed_before_schema_ddl_stay_closed() {
    for sql in [
        "ALTER TABLE s.t ADD COLUMN c INTEGER",
        "CREATE OR REPLACE VIEW s.w AS SELECT id FROM s.t",
    ] {
        let (core, _g) = world("sql4339-raw-parsed", false);
        let mut session = session_for("alice");
        let mut txn = core.new_session_transaction();
        tx_ok(&core, &mut session, &mut txn, "BEGIN");
        let prepared = core
            .parse_sql_prepared_with_declared_in_session(&session, sql, &[])
            .expect("parse");
        let parsed = core.bind_prepared(&prepared, &[]).expect("bind");
        tx_ok(&core, &mut session, &mut txn, "ALTER SCHEMA s RENAME TO s2");
        let r = core.execute_parsed_in_txn(
            &crate::sql3748_common::ctx("alice"),
            &mut session,
            &mut txn,
            &parsed,
        );
        assert_fixed_text(&verdict(&r));
    }
}
