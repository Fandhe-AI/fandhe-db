//! 権限 DDL の後の一時表の `COPY` と、UDF を呼ぶ一時表の文（Issue #4341。SQL-80・SQL-40・WIRE-17 のポインタ。
//! 設計記録: `docs/design/explicit-transaction.md` の「#4341 の実装記録」）。
//!
//! 権限・ロール・ポリシー・トリガ・関数の DDL の後は、一時表の `COPY` がオラクルと一致する。`removed`・SCHEMA の後と、
//! UDF を呼ぶ形・判別できない形は閉じたまま。

use std::sync::Arc;

use engine::sql::mode::SessionState;

use crate::sql3737_common::copy_in;
use crate::sql4341_common::{
    auto_ok, ctx, new_core, owner, read_auto, run, run_ok, seed, show, state, Entry, State, READ1,
};

const GUARDED_STATES: &[&str] = &["privilege", "role", "policy", "trigger", "function"];

const COPIES: &[&str] = &[
    "COPY tmp1 (id, body) FROM STDIN\n4\td\n5\te\n",
    "COPY tmp1 TO STDOUT",
    "COPY (SELECT count(*) FROM tmp1) TO STDOUT",
    "COPY tmp1 TO STDOUT WITH (FORMAT csv, HEADER)",
];

fn observe_copy(st: &State, stmt: &str, committed: bool, end: &str) -> Vec<String> {
    let (core, _g) = new_core(&format!("sql4341-copy-{}-{committed}", st.name));
    let mut s = owner("alice");
    seed(&core, "alice", &mut s);
    for sql in st.pre {
        auto_ok(&core, "alice", &mut s, sql);
    }
    if committed {
        for sql in st.ddl.split(" ;; ") {
            auto_ok(&core, "alice", &mut s, sql);
        }
    }
    let mut txn = core.new_session_transaction();
    run_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    if !committed {
        run_ok(&core, "alice", &mut s, &mut txn, st.ddl);
    }
    let shown = copy_in(&core, "alice", &mut s, &mut txn, stmt);
    let mut out = vec![format!("{shown} [{:?}]", txn.status())];
    let end = if shown.starts_with("COPY ") {
        end
    } else {
        "ROLLBACK"
    };
    run_ok(&core, "alice", &mut s, &mut txn, end);
    out.push(read_auto(&core, "alice", &mut s, READ1));
    out
}

#[test]
fn temp_copy_after_privilege_like_ddl_matches_the_oracle() {
    for name in GUARDED_STATES {
        let st = state(name);
        for stmt in COPIES {
            for end in ["COMMIT", "ROLLBACK"] {
                let want = observe_copy(st, stmt, true, end);
                assert!(want[0].starts_with("COPY "), "{name} {stmt}: {}", want[0]);
                assert_eq!(
                    observe_copy(st, stmt, false, end),
                    want,
                    "{name} {stmt} {end}"
                );
            }
        }
    }
}

// `removed`・SCHEMA の後の一時表の `COPY` は閉じたまま。
// tracked: #3533
#[test]
fn temp_copy_after_removed_or_schema_ddl_stays_closed() {
    for name in [
        "removed",
        "schema-rename",
        "schema-cascade",
        "removed-and-privilege",
    ] {
        for stmt in COPIES {
            let got = observe_copy(state(name), stmt, false, "COMMIT");
            assert!(
                got[0].starts_with("0A000") && got[0].ends_with("[Failed]"),
                "{name} {stmt}: {}",
                got[0]
            );
        }
    }
}

// 字句解析できない文・永続表との混在・`USING OPERATION_ID` の `COPY` は、権限 DDL の後も受理しない。
// intentional: docs/design/explicit-transaction.md
#[test]
fn unclassifiable_and_mixed_copy_forms_stay_closed() {
    for stmt in [
        "COPY tmp1 TO STDOUT 'unterminated",
        "COPY (SELECT tmp1.id FROM tmp1 JOIN t ON tmp1.id = t.id) TO STDOUT",
        "COPY tmp1 (id, body) FROM STDIN USING OPERATION_ID 'op-1'",
    ] {
        let got = observe_copy(state("privilege"), stmt, false, "COMMIT");
        // 判別できない文は字句の誤り（`42601`）へ進めず、DDL 後の固定文言で閉じる。
        assert!(got[0].starts_with("0A000"), "{stmt}: {}", got[0]);
        assert!(got[0].ends_with("[Failed]"), "{stmt}: {}", got[0]);
        assert!(got[1].contains("\"a\""), "{stmt}: {}", got[1]);
    }
}

/// `rb`（ACL で判定される主体）のセッションで、一時表と UDF を用意する。
fn member(core: &engine::core::EngineCore) -> SessionState {
    let mut m = SessionState::default();
    assert!(m.bind_resolution_tenant("alice"));
    m.bind_role_ids(2, 2);
    for sql in [
        "CREATE TEMP TABLE mt (x INTEGER)",
        "INSERT INTO mt (x) VALUES (1)",
    ] {
        auto_ok(core, "alice", &mut m, sql);
    }
    core.load_session_udfs(&ctx("alice"), &mut m)
        .expect("load udfs");
    m
}

// 同じ Tx の `REVOKE EXECUTE`・関数の削除の後に、UDF を呼ぶ一時表の文は古い権限で通らない（`removed` を積んだ混在を含む）。
// tracked: #3533
// intentional: docs/design/explicit-transaction.md
#[test]
fn udf_calls_over_temp_tables_never_use_stale_privileges() {
    const REMOVED: &str = "ALTER TABLE t RENAME TO t_rn ;; ALTER TABLE t_rn RENAME TO t";
    for removed in [false, true] {
        for ddl in [
            "REVOKE EXECUTE ON FUNCTION d FROM PUBLIC",
            "DROP FUNCTION d",
        ] {
            for stmt in [
                "SELECT d(x) FROM mt",
                "UPDATE mt SET x = 3 WHERE d(x) = 2",
                "INSERT INTO mt (x) VALUES (2) RETURNING d(x)",
                "COPY (SELECT d(x) FROM mt) TO STDOUT",
            ] {
                let (core, _g) = new_core("sql4341-udf");
                let mut s = owner("alice");
                seed(&core, "alice", &mut s);
                auto_ok(&core, "alice", &mut s, "CREATE FUNCTION d(a int) AS a + 1");
                let mut m = member(&core);
                let mut txn = core.new_session_transaction();
                run_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
                if removed {
                    run_ok(&core, "alice", &mut s, &mut txn, REMOVED);
                }
                run_ok(&core, "alice", &mut s, &mut txn, ddl);
                core.refresh_session_udfs_in_txn(&ctx("alice"), &mut m, &mut txn)
                    .expect("refresh udfs");
                let got = if stmt.starts_with("COPY") {
                    copy_in(&core, "alice", &mut m, &mut txn, stmt)
                } else {
                    match run(&core, "alice", &mut m, &mut txn, stmt) {
                        Ok(o) => format!("{o:?}"),
                        Err(e) => format!("{}: {e}", e.wire_code()),
                    }
                };
                assert!(
                    ["0A000", "42501", "42883"]
                        .iter()
                        .any(|c| got.starts_with(c)),
                    "removed={removed} {ddl} / {stmt}: {got}"
                );
            }
        }
    }
}

/// 引用なしの名前と、引用付きのときだけ関数名にできる語（字句段が識別子とは別のトークンにするため、呼び出しの検出が
/// 落ちやすい）。
const CALL_NAMES: &[&str] = &[
    "d",
    "\"default\"",
    "\"null\"",
    "\"array\"",
    "\"current_date\"",
];

// UDF を呼ぶ一時表の文は、同じ Tx の `REVOKE EXECUTE`・関数の削除の後に、拡張クエリ（DDL の前に Bind した portal・
// DDL の後に Parse した文）でも通らない。引用付きの語の名前は簡易クエリと `COPY` も固定する。
// tracked: #3533
// intentional: docs/design/explicit-transaction.md
#[test]
fn udf_calls_over_temp_tables_stay_closed_on_every_entry_after_ddl() {
    for name in CALL_NAMES {
        let select = format!("SELECT {name}(x) FROM mt");
        let copy = format!("COPY (SELECT {name}(x) FROM mt) TO STDOUT");
        for (stmt, entry, ddl) in [
            (&select, Entry::Simple),
            (&copy, Entry::Simple),
            (&select, Entry::BoundBeforeDdl),
            (&select, Entry::ParsedAfterDdl),
        ]
        .into_iter()
        .flat_map(|(stmt, entry)| {
            [
                format!("REVOKE EXECUTE ON FUNCTION {name} FROM PUBLIC"),
                format!("DROP FUNCTION {name}"),
            ]
            .map(|ddl| (stmt, entry, ddl))
        }) {
            let (core, _g) = new_core("sql4341-udf-entries");
            let mut s = owner("alice");
            seed(&core, "alice", &mut s);
            auto_ok(
                &core,
                "alice",
                &mut s,
                &format!("CREATE FUNCTION {name}(a int) AS a + 1"),
            );
            let mut m = member(&core);
            let mut txn = core.new_session_transaction();
            run_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
            let bound = (entry == Entry::BoundBeforeDdl).then(|| {
                let p = Arc::new(
                    core.parse_sql_prepared_with_declared_in_txn(&m, &txn, stmt, &[])
                        .expect("parse before DDL"),
                );
                let parsed = core
                    .bind_refreshed_in_txn(&m, &txn, &p, &[])
                    .expect("bind before DDL");
                (p, parsed)
            });
            run_ok(&core, "alice", &mut s, &mut txn, &ddl);
            core.refresh_session_udfs_in_txn(&ctx("alice"), &mut m, &mut txn)
                .expect("refresh udfs");
            let got = match entry {
                Entry::Simple if stmt.starts_with("COPY") => {
                    copy_in(&core, "alice", &mut m, &mut txn, stmt)
                }
                Entry::Simple => show(run(&core, "alice", &mut m, &mut txn, stmt)),
                Entry::BoundBeforeDdl => {
                    let (p, parsed) = bound.expect("bound");
                    show(core.execute_prepared_in_txn(&ctx("alice"), &mut m, &mut txn, &p, &parsed))
                }
                Entry::ParsedAfterDdl => show(
                    core.parse_sql_prepared_with_declared_in_txn(&m, &txn, stmt, &[])
                        .map(Arc::new)
                        .and_then(|p| {
                            let parsed = core.bind_refreshed_in_txn(&m, &txn, &p, &[])?;
                            core.execute_prepared_in_txn(
                                &ctx("alice"),
                                &mut m,
                                &mut txn,
                                &p,
                                &parsed,
                            )
                        }),
                ),
            };
            // 削除の後は、関数が無いことの `42883` も閉じた結果。権限の剥奪は `0A000`。
            assert!(
                got.contains("0A000") || (ddl.starts_with("DROP") && got.contains("42883")),
                "{entry:?} {ddl} / {stmt}: {got}"
            );
        }
    }
}

// 関数の削除を積んだ後: UDF を呼ばない一時表の文は通り、呼ぶ文は固定文言の `0A000` で閉じる。
// tracked: #3533
// intentional: docs/design/explicit-transaction.md
#[test]
fn function_drop_keeps_udf_calling_temp_statements_closed() {
    let (core, _g) = new_core("sql4341-fnddl");
    let mut s = owner("alice");
    seed(&core, "alice", &mut s);
    for sql in [
        "CREATE FUNCTION d(a bigint) AS a + 1",
        "CREATE FUNCTION gg(a int) AS a + 1",
    ] {
        auto_ok(&core, "alice", &mut s, sql);
    }
    core.load_session_udfs(&ctx("alice"), &mut s)
        .expect("load udfs");
    for (stmt, accepted) in [
        ("SELECT id FROM tmp1", true),
        ("SELECT d(id) FROM tmp1", false),
        ("UPDATE tmp1 SET body = 'z' WHERE d(id) = 2", false),
    ] {
        let mut txn = core.new_session_transaction();
        run_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
        run_ok(&core, "alice", &mut s, &mut txn, "DROP FUNCTION gg");
        match run(&core, "alice", &mut s, &mut txn, stmt) {
            Ok(_) => assert!(accepted, "{stmt}"),
            Err(e) => {
                assert!(!accepted, "{stmt}: {e}");
                assert_eq!(e.wire_code(), "0A000", "{stmt}: {e}");
            }
        }
        run_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
    }
}

// 版の照合から除外する一時表の結合 DML も、同じ Tx の `REVOKE EXECUTE`・関数の削除の後は通らない。
// tracked: #3533
// intentional: docs/design/explicit-transaction.md
#[test]
fn udf_calling_temp_joined_dml_never_uses_stale_privileges() {
    for stmt in [
        "UPDATE mt SET x = 3 FROM mt2 WHERE mt.x = mt2.x RETURNING d(mt.x)",
        "DELETE FROM mt USING mt2 WHERE mt.x = mt2.x RETURNING d(mt.x)",
    ] {
        for ddl in [
            "REVOKE EXECUTE ON FUNCTION d FROM PUBLIC",
            "DROP FUNCTION d",
        ] {
            for entry in [Entry::Simple, Entry::BoundBeforeDdl, Entry::ParsedAfterDdl] {
                let (core, _g) = new_core("sql4341-udf-joined");
                let mut s = owner("alice");
                seed(&core, "alice", &mut s);
                auto_ok(&core, "alice", &mut s, "CREATE FUNCTION d(a int) AS a + 1");
                let mut m = member(&core);
                auto_ok(&core, "alice", &mut m, "CREATE TEMP TABLE mt2 (x INTEGER)");
                auto_ok(&core, "alice", &mut m, "INSERT INTO mt2 (x) VALUES (1)");
                let mut txn = core.new_session_transaction();
                run_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
                let parse = |m: &SessionState, txn: &_| {
                    let p = Arc::new(core.parse_sql_prepared_with_declared_in_txn(
                        m,
                        txn,
                        stmt,
                        &[],
                    )?);
                    let parsed = core.bind_refreshed_in_txn(m, txn, &p, &[])?;
                    Ok::<_, engine::sql::allowlist::SqlSurfaceError>((p, parsed))
                };
                let bound = (entry == Entry::BoundBeforeDdl)
                    .then(|| parse(&m, &txn).expect("bind before DDL"));
                run_ok(&core, "alice", &mut s, &mut txn, ddl);
                core.refresh_session_udfs_in_txn(&ctx("alice"), &mut m, &mut txn)
                    .expect("refresh udfs");
                let got =
                    match entry {
                        Entry::Simple => show(run(&core, "alice", &mut m, &mut txn, stmt)),
                        _ => show(bound.map_or_else(|| parse(&m, &txn), Ok).and_then(
                            |(p, parsed)| {
                                core.execute_prepared_in_txn(
                                    &ctx("alice"),
                                    &mut m,
                                    &mut txn,
                                    &p,
                                    &parsed,
                                )
                            },
                        )),
                    };
                assert!(
                    ["ERR 0A000", "ERR 42501", "ERR 42883"]
                        .iter()
                        .any(|c| got.starts_with(c)),
                    "{entry:?} {ddl} / {stmt}: {got}"
                );
            }
        }
    }
}
