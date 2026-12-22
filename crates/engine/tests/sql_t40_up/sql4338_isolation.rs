//! SCHEMA 配下の DDL の後の後続文の、権限・テナント・古い portal・入口の確認（Issue #4338。SQL-80・TABLE-27 のポインタ）。

use engine::core::EngineCore;
use engine::sql::mode::SessionState;
use engine::sql::transaction::SessionTransaction;

use crate::sql3737_common::copy_in;
use crate::sql3737_txn_update_delete_triggers::{auto, ctx, ddl_session, new_core, tx};
use crate::sql3746_common::{ext, ext_execute, ext_parse};
use crate::sql3782_common::{acl_session, owner_session, step_ok, tag, Worlds};
use crate::sql4046_txn_dropped_extended_copy::{run_copy, Mode};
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
        // 未修飾名は `search_path` で解決させる。
        let session = |mut who: SessionState| {
            auto(&w.oracle, "alice", &mut who, "SET search_path TO s, public");
            who
        };
        for probe in [
            "SELECT id FROM s.r LIMIT 10",
            "SELECT id FROM s2.t LIMIT 10",
            "SELECT id FROM s.t LIMIT 10",
            "SELECT id FROM public.t LIMIT 10",
            "DELETE FROM public.t",
            "SELECT id FROM t LIMIT 10",
            "SELECT id FROM r LIMIT 10",
            "DELETE FROM t",
        ] {
            let want = w.oracle_run(&mut session(acl_session()), &[probe]);
            let got = w.stacked_split(
                &mut session(owner_session()),
                &mut session(acl_session()),
                &[ddl],
                &[probe],
            );
            assert_eq!(got, want, "{ddl}: {probe}");
        }
    }
}

/// DDL の後の未修飾名の `GRANT` は、autocommit で先に確定させた世界と同じ表へ付く。
#[test]
fn grant_after_name_changes_lands_on_the_same_table() {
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
    ];
    for ddl in [
        "DROP TABLE s.t",
        "ALTER TABLE s.t RENAME TO r",
        "ALTER TABLE s.t SET SCHEMA s2",
    ] {
        let w = Worlds::new("sql4338-grant", &setup, &[ddl]);
        let observe = |core: &EngineCore, stacked: &[&str]| {
            let mut own = owner_session();
            auto(core, "alice", &mut own, "SET search_path TO s, public");
            let mut t = core.new_session_transaction();
            step_ok(core, &mut own, &mut t, "BEGIN");
            for q in stacked {
                step_ok(core, &mut own, &mut t, q);
            }
            step_ok(core, &mut own, &mut t, "GRANT SELECT ON t TO rb");
            step_ok(core, &mut own, &mut t, "COMMIT");
            [
                "SELECT id FROM public.t LIMIT 10",
                "SELECT id FROM s.t LIMIT 10",
                "SELECT id FROM s.r LIMIT 10",
                "SELECT id FROM s2.t LIMIT 10",
            ]
            .map(|q| tag(&core.execute_sql_in_session(&ctx("alice"), &mut acl_session(), q)))
        };
        let want = observe(&w.oracle, &[]);
        assert!(want[0].starts_with("ok"), "{ddl}: {want:?}");
        assert_eq!(observe(&w.stacked, &[ddl]), want, "{ddl}");
    }
}

/// `COPY`（両方向。簡易クエリと拡張クエリ）は、消した・改名した・移した後も autocommit で先に確定させた世界と同じになる。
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
            let run = |in_txn: bool, extended: bool| {
                let (core, _g) = prepared_core("sql4338-copy");
                auto(&core, "alice", &mut ddl_session(), "CREATE SCHEMA e");
                if !in_txn {
                    auto(&core, "alice", &mut ddl_session(), ddl);
                }
                let (mut s, mut t) = begin(&core, "s, public");
                if in_txn {
                    step_ok(&core, &mut s, &mut t, ddl);
                }
                if extended {
                    run_copy(&core, &mut s, &mut t, Mode::Ext, None, &stmt)
                } else {
                    copy_in(&core, "alice", &mut s, &mut t, &stmt)
                }
            };
            for extended in [false, true] {
                let got = run(true, extended);
                assert_eq!(got, run(false, extended), "{ddl}: {stmt} ext={extended}");
                assert!(
                    got.starts_with("COPY "),
                    "{ddl}: {stmt} ext={extended}: {got}"
                );
            }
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
        for entry in crate::sql4338_common::ENTRIES {
            let diff =
                crate::sql4338_common::diff(SETUP, "s2, public", &["DROP SCHEMA s2"], probe, entry);
            assert_eq!(diff, None);
        }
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

/// `ROLLBACK TO` で DDL を戻すと元の名前に解決し、未確定の DDL は同じテナントの別セッションから見えない。
#[test]
fn rollback_to_restores_names_and_ddl_stays_private_to_the_session() {
    let (core, _g) = prepared_core("sql4338-savepoint");
    let other = || {
        let mut s = ddl_session();
        tag(&core.execute_sql_in_session(&ctx("alice"), &mut s, "SELECT id FROM s.t LIMIT 10"))
    };
    let before = other();
    let (mut s, mut t) = begin(&core, "s, public");
    let draw = "SELECT nextval('q') FROM t LIMIT 1";
    step_ok(&core, &mut s, &mut t, "SAVEPOINT a");
    for ddl in ["DROP TABLE s.t", "ALTER SEQUENCE s.q RENAME TO z"] {
        step_ok(&core, &mut s, &mut t, ddl);
    }
    assert_eq!(other(), before);
    step_ok(&core, &mut s, &mut t, "ROLLBACK TO a");
    let rows = tag(&tx(&core, "alice", &mut s, &mut t, draw));
    assert_eq!(rows, "ok SELECT 1 [100]");
}

/// 権限・ロール・ポリシーの DDL と SCHEMA 配下の DDL の混在は、ACL の対象の後続文が autocommit の世界と一致する。
/// 閉じるのは、空の SCHEMA の `DROP SCHEMA` の後に権限・ロール・ポリシーの DDL を積む順だけ（固定文言の `0A000`）。
// tracked: #3533
#[test]
fn guarded_ddl_mixed_with_schema_ddl_matches_the_committed_world() {
    let setup = [
        "CREATE ROLE ra",
        "CREATE ROLE rb",
        "CREATE TABLE t (id BIGINT PRIMARY KEY)",
        "INSERT INTO t (id) VALUES (1)",
        "CREATE SCHEMA s",
        "CREATE SCHEMA s2",
        "CREATE SCHEMA e",
        "CREATE TABLE s.t (id BIGINT PRIMARY KEY)",
        "CREATE TABLE s.w (id BIGINT PRIMARY KEY)",
        "INSERT INTO s.t (id) VALUES (2)",
        "INSERT INTO s.w (id) VALUES (3)",
        "GRANT USAGE ON SCHEMA s TO rb",
        "GRANT USAGE ON SCHEMA s2 TO rb",
        "GRANT SELECT ON s.t TO rb",
        "GRANT SELECT ON t TO rb",
    ];
    let guarded = [
        "REVOKE SELECT ON s.t FROM rb",
        "GRANT SELECT ON s.w TO rb",
        "REVOKE USAGE ON SCHEMA s FROM rb",
        "REVOKE SELECT ON public.t FROM rb",
        "CREATE ROLE rc",
        "ALTER TABLE s.t ENABLE ROW LEVEL SECURITY",
    ];
    let schema = [
        "DROP TABLE s.w",
        "DROP TABLE s.t",
        "ALTER TABLE s.t RENAME TO r",
        "ALTER TABLE s.t SET SCHEMA s2",
        "DROP SCHEMA e",
    ];
    let probes = [
        "SELECT id FROM s.r LIMIT 10",
        "SELECT id FROM s2.t LIMIT 10",
        "SELECT id FROM s.t LIMIT 10",
        "SELECT id FROM s.w LIMIT 10",
        "SELECT id FROM public.t LIMIT 10",
        // 未修飾名は `search_path`（`s, public`）で解決させる。
        "SELECT id FROM t LIMIT 10",
    ];
    let mut failures = Vec::new();
    let (mut accepted, mut closed) = (0, 0);
    for g in guarded {
        for d in schema {
            for ddl in [[g, d], [d, g]] {
                // 片方の DDL が他方の対象を失う順は、この行列の対象外。
                let run = |in_txn: bool, probe: &str, extended: bool| {
                    let (core, _guard) = new_core("sql4338-guarded");
                    let mut own = owner_session();
                    for q in setup {
                        let who = &mut own;
                        if q.starts_with("GRANT") {
                            auto(&core, "alice", who, q);
                        } else {
                            auto(&core, "alice", &mut ddl_session(), q);
                        }
                    }
                    if !in_txn {
                        for q in ddl {
                            core.execute_sql_in_session(&ctx("alice"), &mut own, q)
                                .ok()?;
                        }
                    }
                    let mut t = core.new_session_transaction();
                    step_ok(&core, &mut own, &mut t, "BEGIN");
                    if in_txn {
                        for q in ddl {
                            if let Err(e) = tx(&core, "alice", &mut own, &mut t, q) {
                                return Some(format!("{}: {e}", e.wire_code()));
                            }
                        }
                    }
                    let mut who = acl_session();
                    auto(&core, "alice", &mut who, "SET search_path TO s, public");
                    Some(if extended {
                        tag(&ext(&core, "alice", &mut who, &mut t, probe))
                    } else {
                        tag(&tx(&core, "alice", &mut who, &mut t, probe))
                    })
                };
                for probe in probes {
                    for extended in [false, true] {
                        let Some(want) = run(false, probe, extended) else {
                            continue;
                        };
                        let got = run(true, probe, extended).expect("stacked");
                        if ddl[0] == "DROP SCHEMA e" {
                            closed += 1;
                            assert_eq!(
                                got,
                                "0A000: not supported inside an explicit transaction: this statement is not supported after SCHEMA DDL inside a transaction block yet",
                                "{ddl:?} {probe} ext={extended}"
                            );
                        } else if got == want {
                            accepted += 1;
                        } else {
                            failures.push(format!(
                                "{ddl:?} {probe} ext={extended}\n  want {want}\n  got  {got}"
                            ));
                        }
                    }
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    // 比べた組の数を固定する（autocommit で DDL が成立しない順は対象外）。
    assert_eq!((accepted, closed), (564, 72));
}

/// 名前を再利用する改名（入れ替え・元への戻し・消した名前への改名）の後も、後続の DDL と権限系の文は受理し、
/// autocommit で先に確定させた世界と同じ対象に効く（閉じるのは DML・読み取り）。
#[test]
fn ddl_after_name_reusing_renames_hits_the_same_object() {
    let setup = [
        "CREATE ROLE ra",
        "CREATE ROLE rb",
        "CREATE TABLE t (id BIGINT PRIMARY KEY, body TEXT)",
        "INSERT INTO t (id, body) VALUES (1, 'pub')",
        "CREATE SCHEMA s",
        "CREATE TABLE s.t (id BIGINT PRIMARY KEY, body TEXT)",
        "INSERT INTO s.t (id, body) VALUES (2, 't')",
        "CREATE TABLE s.w (id BIGINT PRIMARY KEY, body TEXT)",
        "INSERT INTO s.w (id, body) VALUES (3, 'w')",
        "GRANT USAGE ON SCHEMA s TO rb",
        "GRANT SELECT ON s.t TO rb",
    ];
    let reuses: [&[&str]; 3] = [
        &[
            "ALTER TABLE s.t RENAME TO tmp",
            "ALTER TABLE s.w RENAME TO t",
            "ALTER TABLE s.tmp RENAME TO w",
        ],
        &[
            "ALTER TABLE s.t RENAME TO t2",
            "ALTER TABLE s.t2 RENAME TO t",
        ],
        &["DROP TABLE s.t", "ALTER TABLE s.w RENAME TO t"],
    ];
    let follows: [&[&str]; 7] = [
        &["GRANT SELECT ON t TO rb"],
        &[
            "GRANT SELECT ON t TO rb",
            "ALTER TABLE t ENABLE ROW LEVEL SECURITY",
        ],
        &[
            "GRANT SELECT ON t TO rb",
            "ALTER TABLE t ENABLE ROW LEVEL SECURITY",
            "CREATE POLICY p ON t FOR SELECT USING (id > 2)",
        ],
        &["CREATE VIEW nv AS SELECT id FROM t"],
        &["ALTER TABLE t ADD COLUMN c TEXT"],
        &["CREATE INDEX z ON t (body)"],
        &["DROP TABLE t"],
    ];
    for ddl in reuses {
        for follow in follows {
            let w = Worlds::new("sql4338-reuse", &setup, ddl);
            let observe = |core: &EngineCore, stacked: &[&str]| {
                let mut own = owner_session();
                auto(core, "alice", &mut own, "SET search_path TO s, public");
                let mut t = core.new_session_transaction();
                step_ok(core, &mut own, &mut t, "BEGIN");
                for q in stacked.iter().chain(follow) {
                    step_ok(core, &mut own, &mut t, q);
                }
                step_ok(core, &mut own, &mut t, "COMMIT");
                let as_subject = [
                    "SELECT id FROM public.t LIMIT 10",
                    "SELECT id FROM s.t LIMIT 10",
                    "SELECT id FROM s.w LIMIT 10",
                    "SELECT id FROM s.nv LIMIT 10",
                    "SELECT id FROM public.nv LIMIT 10",
                ]
                .map(|q| tag(&core.execute_sql_in_session(&ctx("alice"), &mut acl_session(), q)));
                // `DROP INDEX` は状態を変えるため末尾に置く。
                let as_owner = [
                    "SELECT c FROM public.t LIMIT 1",
                    "SELECT c FROM s.t LIMIT 1",
                    "SELECT id FROM s.t LIMIT 10",
                    "DROP INDEX public.z",
                    "DROP INDEX s.z",
                ]
                .map(|q| tag(&core.execute_sql_in_session(&ctx("alice"), &mut ddl_session(), q)));
                (as_subject, as_owner)
            };
            let want = observe(&w.oracle, &[]);
            assert_eq!(observe(&w.stacked, ddl), want, "{ddl:?} -> {follow:?}");
        }
    }
}

/// `SET SCHEMA` の移動先が `search_path` で `public` より前にある場合、未修飾の表名と所有 SEQUENCE 名は
/// 移動先へ解決する（採番は移動前の続き。`public` の同名は進まない）。
#[test]
fn set_schema_target_on_the_path_shadows_public() {
    let setup = [
        "CREATE SCHEMA s",
        "CREATE SCHEMA s2",
        "CREATE TABLE o (id SERIAL PRIMARY KEY, body TEXT)",
        "INSERT INTO o (body) VALUES ('p1')",
        "CREATE TABLE s.o (id SERIAL PRIMARY KEY, body TEXT)",
        "INSERT INTO s.o (body) VALUES ('s1')",
        "INSERT INTO s.o (body) VALUES ('s2')",
        "INSERT INTO s.o (body) VALUES ('s3')",
    ];
    let ddl: &[&str] = &["ALTER TABLE s.o SET SCHEMA s2"];
    let probes = [
        "SELECT id, body FROM o LIMIT 10",
        "INSERT INTO o (body) VALUES ('n') RETURNING id",
        "SELECT nextval('o_id_seq')",
        "SELECT setval('o_id_seq', 50)",
    ];
    for probe in probes {
        for entry in crate::sql4338_common::ENTRIES {
            let diff = crate::sql4338_common::diff(&setup, "s2, public", ddl, probe, entry);
            assert_eq!(diff, None);
        }
        // `COMMIT` 後の状態は、この構成の表と SEQUENCE を直接見る。
        let w = Worlds::new("sql4338-shadow", &setup, ddl);
        let observe = |core: &EngineCore, stacked: &[&str]| {
            let mut own = ddl_session();
            auto(core, "alice", &mut own, "SET search_path TO s2, public");
            let mut t = core.new_session_transaction();
            step_ok(core, &mut own, &mut t, "BEGIN");
            for q in stacked {
                step_ok(core, &mut own, &mut t, q);
            }
            let first = tag(&tx(core, "alice", &mut own, &mut t, probe));
            step_ok(core, &mut own, &mut t, "COMMIT");
            let after = [
                "SELECT id, body FROM public.o LIMIT 10",
                "SELECT id, body FROM s2.o LIMIT 10",
                "SELECT nextval('public.o_id_seq')",
                "SELECT nextval('s2.o_id_seq')",
            ]
            .map(|q| tag(&core.execute_sql_in_session(&ctx("alice"), &mut ddl_session(), q)));
            (first, after)
        };
        let want = observe(&w.oracle, &[]);
        assert!(want.0.starts_with("ok"), "{probe}: {want:?}");
        assert!(
            want.1.iter().all(|r| r.starts_with("ok")),
            "{probe}: {want:?}"
        );
        assert_eq!(observe(&w.stacked, ddl), want, "{probe}");
    }
}
