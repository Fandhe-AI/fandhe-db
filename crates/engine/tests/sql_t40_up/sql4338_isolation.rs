//! SCHEMA 配下の DDL の後の後続文の、権限・テナント・古い portal・入口の確認（Issue #4338。SQL-80・TABLE-27 のポインタ）。

use engine::core::EngineCore;
use engine::sql::mode::SessionState;
use engine::sql::transaction::SessionTransaction;

use crate::sql3737_common::copy_in;
use crate::sql3737_txn_update_delete_triggers::{auto, ctx, ddl_session, new_core, tx};
use crate::sql3746_common::{ext_execute, ext_parse};
use crate::sql3782_common::{acl_session, owner_session, step_ok, tag, Worlds};
use crate::sql4338_common::{assert_matrix, run_in_txn, SETUP};

fn prepared_core(label: &str) -> (EngineCore, crate::temp_db::CleanupGuard) {
    let (core, g) = new_core(label);
    let mut s = ddl_session();
    for q in SETUP {
        auto(&core, "alice", &mut s, q);
    }
    (core, g)
}

fn begin<'a>(core: &'a EngineCore, path: &str) -> (SessionState, SessionTransaction<'a>) {
    let mut s = ddl_session();
    auto(core, "alice", &mut s, &format!("SET search_path TO {path}"));
    let mut t = core.new_session_transaction();
    step_ok(core, &mut s, &mut t, "BEGIN");
    (s, t)
}

/// DDL の前に Bind した `public` 向けの portal は、SCHEMA 配下の名前が変わった後は実行しない。
// intentional: docs/design/explicit-transaction.md
#[test]
fn portal_parsed_before_the_rename_does_not_run_on_the_public_table() {
    for ddl in [
        "ALTER TABLE s.w RENAME TO u",
        "DROP TABLE s.t",
        "ALTER TABLE s.t SET SCHEMA s2",
    ] {
        for stmt in [
            "DROP TABLE u",
            "DELETE FROM u",
            "SELECT id FROM u LIMIT 10",
            "SELECT nextval('q')",
        ] {
            let (core, _g) = prepared_core("sql4338-stale");
            let (mut s, mut t) = begin(&core, "s, public");
            let prepared = ext_parse(&core, &mut s, &mut t, stmt).expect(stmt);
            let parsed = core
                .bind_refreshed_in_txn(&s, &t, &prepared, &[])
                .expect("bind");
            step_ok(&core, &mut s, &mut t, ddl);
            let r = core.execute_prepared_in_txn(&ctx("alice"), &mut s, &mut t, &prepared, &parsed);
            assert_eq!(
                tag(&r),
                "0A000: not supported inside an explicit transaction: the portal was bound before DDL in this transaction; bind it again",
                "{ddl}: {stmt}"
            );
        }
    }
}

/// DDL の前に Parse して後で Bind する文は、autocommit で先に確定させた世界と同じ表へ解決し直す。
#[test]
fn statement_parsed_before_the_rename_is_resolved_again_at_bind() {
    let count = |in_txn: bool| {
        let (core, _g) = prepared_core("sql4338-reparse");
        if !in_txn {
            auto(
                &core,
                "alice",
                &mut ddl_session(),
                "ALTER TABLE s.w RENAME TO u",
            );
        }
        let (mut s, mut t) = begin(&core, "s, public");
        let prepared = ext_parse(&core, &mut s, &mut t, "DELETE FROM public.u").expect("parse");
        let bare = ext_parse(&core, &mut s, &mut t, "SELECT id FROM u LIMIT 10").expect("parse");
        if in_txn {
            step_ok(&core, &mut s, &mut t, "ALTER TABLE s.w RENAME TO u");
        }
        let a = tag(&ext_execute(&core, "alice", &mut s, &mut t, &bare));
        let b = tag(&ext_execute(&core, "alice", &mut s, &mut t, &prepared));
        (a, b)
    };
    assert_eq!(count(true), count(false));
}

/// ACL の対象の主体は、消した・改名した・移した後も autocommit で先に確定させた世界と同じ判定になる。
#[test]
fn acl_subject_matches_the_committed_world() {
    let setup = [
        "CREATE ROLE ra",
        "CREATE ROLE rb",
        "CREATE TABLE t (id BIGINT PRIMARY KEY)",
        "INSERT INTO t (id) VALUES (1)",
        "CREATE SCHEMA s",
        "CREATE SCHEMA s2",
        "CREATE TABLE s.t (id BIGINT PRIMARY KEY)",
        "INSERT INTO s.t (id) VALUES (2)",
        "GRANT USAGE ON SCHEMA s TO rb",
        "GRANT USAGE ON SCHEMA s2 TO rb",
        "GRANT SELECT ON s.t TO rb",
    ];
    for ddl in [
        "DROP TABLE s.t",
        "ALTER TABLE s.t RENAME TO r",
        "ALTER TABLE s.t SET SCHEMA s2",
    ] {
        let w = Worlds::new("sql4338-acl", &setup, &[ddl]);
        for probe in [
            "SELECT id FROM s.r LIMIT 10",
            "SELECT id FROM s2.t LIMIT 10",
            "SELECT id FROM s.t LIMIT 10",
            "SELECT id FROM public.t LIMIT 10",
            "DELETE FROM public.t",
        ] {
            let want = w.oracle_run(&mut acl_session(), &[probe]);
            let got = w.stacked_split(&mut owner_session(), &mut acl_session(), &[ddl], &[probe]);
            assert_eq!(got, want, "{ddl}: {probe}");
        }
    }
}

/// `COPY`（両方向）は、消した・改名した・移した後も autocommit で先に確定させた世界と同じになる。
// intentional: docs/design/explicit-transaction.md
#[test]
fn copy_matches_the_committed_world() {
    let cases: [(&str, &str); 5] = [
        ("DROP TABLE s.t", "t"),
        ("DROP INDEX s.i", "s.t"),
        ("ALTER TABLE s.t RENAME TO r", "s.r"),
        ("ALTER TABLE s.t SET SCHEMA s2", "s2.t"),
        ("DROP SCHEMA e", "s.t"),
    ];
    for (ddl, table) in cases {
        for stmt in [
            format!("COPY {table} (id, body) FROM STDIN\n50\tn50\n"),
            format!("COPY {table} (id, body) TO STDOUT\n"),
        ] {
            let run = |in_txn: bool| {
                let (core, _g) = prepared_core("sql4338-copy");
                auto(&core, "alice", &mut ddl_session(), "CREATE SCHEMA e");
                if !in_txn {
                    auto(&core, "alice", &mut ddl_session(), ddl);
                }
                let (mut s, mut t) = begin(&core, "s, public");
                if in_txn {
                    step_ok(&core, &mut s, &mut t, ddl);
                }
                copy_in(&core, "alice", &mut s, &mut t, &stmt)
            };
            let got = run(true);
            assert_eq!(got, run(false), "{ddl}: {stmt}");
            assert!(!got.starts_with("0A000"), "{ddl}: {stmt}: {got}");
        }
    }
}

/// 3 テナント: 応答は bob・carol の同名の SCHEMA の関係の有無で変わらず、未確定の DDL は他テナントから見えない。
#[test]
fn responses_do_not_depend_on_other_tenants_and_ddl_stays_private() {
    let observe = |ddl: &str, probe: &str, others: bool| {
        let (core, _g) = prepared_core("sql4338-tenants");
        if others {
            for tenant in ["bob", "carol"] {
                let mut s = crate::sql3737_txn_update_delete_triggers::ddl_session_for(tenant);
                for q in ["CREATE SCHEMA s", "CREATE SCHEMA s2", "CREATE SCHEMA e"] {
                    auto(&core, tenant, &mut s, q);
                }
                for q in [
                    "CREATE TABLE s.r (id BIGINT PRIMARY KEY, body TEXT)",
                    "CREATE TABLE s2.t (id BIGINT PRIMARY KEY, body TEXT)",
                    "CREATE TABLE e.t (id BIGINT PRIMARY KEY, body TEXT)",
                ] {
                    auto(&core, tenant, &mut s, q);
                }
            }
        }
        auto(&core, "alice", &mut ddl_session(), "CREATE SCHEMA e");
        let bob = |core: &EngineCore| {
            let mut s = SessionState::default();
            assert!(s.bind_resolution_tenant("bob"));
            tag(&core.execute_sql_in_session(&ctx("bob"), &mut s, "SELECT id FROM t LIMIT 10"))
        };
        let before = bob(&core);
        let (mut s, mut t) = begin(&core, "s, public");
        step_ok(&core, &mut s, &mut t, ddl);
        assert_eq!(bob(&core), before, "{ddl}");
        let r = tag(&tx(&core, "alice", &mut s, &mut t, probe));
        (r, format!("{:?}", t.status()))
    };
    for ddl in [
        "DROP TABLE s.t",
        "ALTER TABLE s.t RENAME TO r",
        "ALTER TABLE s.t SET SCHEMA s2",
        "DROP SCHEMA e",
    ] {
        for probe in [
            "SELECT id FROM t LIMIT 10",
            "SELECT id FROM s.r LIMIT 10",
            "SELECT id FROM s2.t LIMIT 10",
            "SELECT id FROM e.t LIMIT 10",
        ] {
            assert_eq!(
                observe(ddl, probe, false),
                observe(ddl, probe, true),
                "{ddl}: {probe}"
            );
        }
    }
}

/// 空の SCHEMA の `DROP SCHEMA`: 中身を消してから消す形と、`search_path` に消した SCHEMA が在る形。
#[test]
fn empty_schema_drop_resolves_like_autocommit() {
    let mut setup = SETUP.to_vec();
    setup.extend([
        "CREATE SCHEMA e",
        "CREATE TABLE e.t (id BIGINT PRIMARY KEY)",
    ]);
    assert_matrix(
        &setup,
        &[(
            &["DROP TABLE e.t", "DROP SCHEMA e"],
            &["SELECT id FROM t LIMIT 10", "SELECT id FROM e.t LIMIT 10"],
        )],
    );
    for probe in [
        "SELECT current_schema()",
        "SELECT current_schemas(false)",
        "SELECT id FROM t LIMIT 10",
    ] {
        let diff = crate::sql4338_common::diff(SETUP, "s2, public", &["DROP SCHEMA s2"], probe);
        assert_eq!(diff, None);
    }
}

/// 同じ名前の SCHEMA の作り直しと、空の SCHEMA の `CASCADE` は閉じたまま。
// intentional: docs/design/explicit-transaction.md
#[test]
fn recreated_or_cascaded_schema_drop_stays_rejected() {
    for ddl in [
        &["DROP SCHEMA s2", "CREATE SCHEMA s2"][..],
        &["DROP SCHEMA s2 CASCADE"][..],
    ] {
        let got = run_in_txn(SETUP, "s, public", ddl, "SELECT id FROM t LIMIT 10");
        assert!(got.starts_with("0A000: "), "{ddl:?}: {got}");
    }
}

/// `SET SCHEMA` の後も、移動前の遅延 FK 違反は `COMMIT` で `23503` になり、制約ごとの `SET CONSTRAINTS` が効く。
#[test]
fn deferred_constraints_follow_the_moved_table() {
    let (core, _g) = prepared_core("sql4338-fk");
    let mut s = ddl_session();
    auto(
        &core,
        "alice",
        &mut s,
        "CREATE TABLE s.c (id BIGINT PRIMARY KEY, p BIGINT, CONSTRAINT c_fk FOREIGN KEY (p) \
         REFERENCES s.t (id) DEFERRABLE INITIALLY IMMEDIATE)",
    );
    let (mut s, mut t) = begin(&core, "public");
    for q in [
        "SET CONSTRAINTS s.c_fk DEFERRED",
        "ALTER TABLE s.c SET SCHEMA s2",
        "INSERT INTO s2.c (id, p) VALUES (1, 999)",
    ] {
        step_ok(&core, &mut s, &mut t, q);
    }
    let r = tag(&tx(&core, "alice", &mut s, &mut t, "COMMIT"));
    assert!(r.starts_with("23503"), "{r}");
}
