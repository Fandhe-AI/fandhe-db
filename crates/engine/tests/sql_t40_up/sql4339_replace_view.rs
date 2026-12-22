//! 明示 Tx の SCHEMA 配下の `CREATE OR REPLACE VIEW`（Issue #4339。SQL-80・TABLE-41 のポインタ。設計記録:
//! `docs/design/explicit-transaction.md`「#4339 の実装記録」）。基準は同じ DDL を autocommit で確定させた世界。

use crate::sql4339_common::*;

const V: &str = "CREATE VIEW s.v AS SELECT id FROM s.t";
const SELECT_V: &str = "SELECT * FROM s.v ORDER BY id LIMIT 10";
const SELECT_W: &str = "SELECT * FROM w ORDER BY id LIMIT 10";

/// DDL の有無によらず、SCHEMA 配下の `OR REPLACE VIEW` の結果と SQLSTATE が autocommit の基準と一致する。
#[test]
fn schema_or_replace_matches_autocommit() {
    let cases: [Case<'static>; 9] = [
        // 新規作成（修飾名）。
        Case {
            stmts: &["CREATE OR REPLACE VIEW s.v AS SELECT id FROM s.t", SELECT_V],
            after: &[SELECT_V],
            ..Case::default()
        },
        // 列を足す置換。
        Case {
            setup: &[V],
            stmts: &["CREATE OR REPLACE VIEW s.v AS SELECT id, body FROM s.t"],
            after: &[SELECT_V],
            ..Case::default()
        },
        // 未修飾名（`search_path` の先頭の SCHEMA へ解決し、`public.t` を指さない）。
        Case {
            path: Some("s, public"),
            stmts: &["CREATE OR REPLACE VIEW v AS SELECT id FROM t"],
            after: &[SELECT_V],
            ..Case::default()
        },
        // 互換でない置換は `42P16`。
        Case {
            setup: &["CREATE VIEW s.v AS SELECT id, body FROM s.t"],
            stmts: &["CREATE OR REPLACE VIEW s.v AS SELECT id FROM s.t"],
            after: &[SELECT_V],
            ..Case::default()
        },
        // 循環は `42P17`。
        Case {
            setup: &[V, "CREATE VIEW s.w AS SELECT id FROM s.v"],
            stmts: &["CREATE OR REPLACE VIEW s.v AS SELECT id FROM s.w"],
            ..Case::default()
        },
        // 対象が表。
        Case {
            stmts: &["CREATE OR REPLACE VIEW s.t AS SELECT id FROM s.t"],
            ..Case::default()
        },
        // 存在しない SCHEMA。
        Case {
            stmts: &["CREATE OR REPLACE VIEW nosuch.v AS SELECT id FROM s.t"],
            ..Case::default()
        },
        // 表の DDL を積んだ後は、追加した列を本文から読める。
        Case {
            setup: &[V],
            ddls: &["ALTER TABLE s.t ADD COLUMN extra TEXT"],
            stmts: &["CREATE OR REPLACE VIEW s.v AS SELECT id, extra FROM s.t"],
            after: &[SELECT_V],
            ..Case::default()
        },
        // 表を消して作り直した後・列別名と CHECK OPTION。
        Case {
            ddls: &["DROP TABLE p", "CREATE TABLE p (id BIGINT PRIMARY KEY, body TEXT)"],
            stmts: &[
                "CREATE OR REPLACE VIEW s.v (id) AS SELECT id FROM s.t WHERE id > 1 WITH CHECK OPTION",
            ],
            after: &[SELECT_V],
            ..Case::default()
        },
    ];
    // SCHEMA 配下の表を消した後は、未修飾名が `search_path` の次の `public` の表へ解決され、SCHEMA 配下のビューは
    // それに依存できない（`42501`）。
    let after_drop = Case {
        path: Some("s, public"),
        ddls: &["DROP TABLE s.t"],
        stmts: &["CREATE OR REPLACE VIEW s.v AS SELECT id FROM t"],
        after: &[SELECT_V],
        ..Case::default()
    };
    // `cases` の順の、先頭の文の期待（成功はコマンドの種類、失敗は SQLSTATE）。
    let expected = [
        "CreateView",
        "CreateView",
        "CreateView",
        "42P16|",
        "42P17|",
        "42809|",
        "3F000|",
        "CreateView",
        "CreateView",
    ];
    let all = cases.iter().zip(expected).chain([(&after_drop, "42501|")]);
    for (case, want) in all {
        for entry in [Entry::Simple, Entry::Extended] {
            let out = same_as_autocommit("sql4339-replace", entry, case);
            assert!(out[0].starts_with(want), "{:?}: {out:?}", case.stmts);
        }
    }
}

/// 置換・新規作成は `ROLLBACK` と `ROLLBACK TO` で戻る。
#[test]
fn schema_or_replace_rewinds() {
    let case = Case {
        setup: &[V],
        stmts: &[
            "SAVEPOINT a",
            "CREATE OR REPLACE VIEW s.v AS SELECT id, body FROM s.t",
            "ROLLBACK TO a",
            SELECT_V,
            "CREATE OR REPLACE VIEW s.v AS SELECT id, body FROM s.nosuch",
            "ROLLBACK TO a",
        ],
        after: &[SELECT_V],
        ..Case::default()
    };
    let out = run("sql4339-rewind", World::Target, Entry::Simple, &case);
    assert!(out[1].starts_with("CreateView"), "{out:?}");
    assert!(out[4].starts_with("42P01"), "{out:?}");
    assert_eq!(
        out.last().map(String::as_str),
        Some(
            run(
                "sql4339-rewind-base",
                World::Oracle,
                Entry::Simple,
                &Case {
                    setup: &[V],
                    after: &[SELECT_V],
                    ..Case::default()
                }
            )
            .last()
            .expect("after")
            .as_str()
        ),
        "{out:?}"
    );
}

/// SCHEMA 配下のビューの置換の後の後続文は閉じたまま（`removed`。受け皿 #3533）。
#[test]
// tracked: #3533
fn followers_after_replacing_a_schema_view_stay_closed() {
    let case = Case {
        setup: &[V],
        ddls: &["CREATE OR REPLACE VIEW s.v AS SELECT id, body FROM s.t"],
        stmts: &["CREATE OR REPLACE VIEW s.v AS SELECT id, body FROM s.t"],
        ..Case::default()
    };
    assert_closed("sql4339-after-replace", Entry::Simple, &case);
    assert_closed(
        "sql4339-after-replace-select",
        Entry::Simple,
        &Case {
            stmts: &[SELECT_V],
            ..case
        },
    );
}

/// guarded の DDL を積んだ Tx は閉じたまま。
#[test]
// tracked: #3533
fn or_replace_after_guarded_ddl_stays_closed() {
    assert_closed(
        "sql4339-guarded",
        Entry::Simple,
        &Case {
            ddls: &["CREATE ROLE r1"],
            stmts: &["CREATE OR REPLACE VIEW s.v AS SELECT id FROM s.t"],
            ..Case::default()
        },
    );
}

/// SCHEMA の DDL を積んだ後も、SCHEMA 配下の `OR REPLACE VIEW` は autocommit と一致する。
#[test]
fn schema_or_replace_after_schema_ddl_matches_autocommit() {
    const PUBLIC_V: &str = "CREATE VIEW v AS SELECT id FROM t";
    const SEL_PUBLIC_V: &str = "SELECT * FROM public.v ORDER BY id LIMIT 10";
    const SELECT_NV: &str = "SELECT * FROM n.v ORDER BY id LIMIT 10";
    const SELECT_S2V: &str = "SELECT * FROM s2.v ORDER BY id LIMIT 10";
    let added = |stmts: &'static [&'static str]| Case {
        setup: &[V, PUBLIC_V],
        path: Some("s, public"),
        ddls: &[
            "CREATE SCHEMA n",
            "CREATE TABLE n.t (id BIGINT PRIMARY KEY)",
        ],
        stmts,
        after: &[SELECT_V, SELECT_NV, SEL_PUBLIC_V],
    };
    let renamed = |stmts: &'static [&'static str]| Case {
        setup: &[V, PUBLIC_V],
        path: Some("s2, public"),
        ddls: &["ALTER SCHEMA s RENAME TO s2"],
        stmts,
        after: &[SELECT_S2V, SEL_PUBLIC_V],
    };
    let cascaded = |stmts: &'static [&'static str]| Case {
        setup: &[V, PUBLIC_V],
        path: Some("s, public"),
        ddls: &["DROP SCHEMA s CASCADE"],
        stmts,
        after: &[SELECT_V, SEL_PUBLIC_V],
    };
    let elements = |stmts: &'static [&'static str]| Case {
        setup: &[PUBLIC_V],
        path: Some("n, public"),
        ddls: &["CREATE SCHEMA n CREATE TABLE t (id BIGINT PRIMARY KEY)"],
        stmts,
        after: &[SELECT_NV, SEL_PUBLIC_V],
    };
    let cases: [(Case<'static>, &str); 11] = [
        (
            added(&["CREATE OR REPLACE VIEW s.v AS SELECT id, body FROM s.t"]),
            "CreateView",
        ),
        (
            added(&["CREATE OR REPLACE VIEW n.v AS SELECT id FROM n.t", SELECT_NV]),
            "CreateView",
        ),
        (
            added(&["CREATE OR REPLACE VIEW v AS SELECT id, body FROM t"]),
            "CreateView",
        ),
        (
            added(&[
                "CREATE OR REPLACE VIEW s.v (id) AS SELECT id FROM s.t WHERE id > 1 WITH CHECK OPTION",
            ]),
            "CreateView",
        ),
        (
            renamed(&["CREATE OR REPLACE VIEW s2.v AS SELECT id, body FROM s2.t"]),
            "CreateView",
        ),
        (
            renamed(&["CREATE OR REPLACE VIEW v AS SELECT id, body FROM t"]),
            "CreateView",
        ),
        (
            renamed(&["CREATE OR REPLACE VIEW s.v AS SELECT id FROM s2.t"]),
            "3F000|",
        ),
        (
            renamed(&["CREATE OR REPLACE VIEW s2.v AS SELECT id FROM s.t"]),
            "3F000|",
        ),
        (
            cascaded(&["CREATE OR REPLACE VIEW s.v AS SELECT id FROM t"]),
            "3F000|",
        ),
        (
            elements(&["CREATE OR REPLACE VIEW v AS SELECT id FROM t"]),
            "CreateView",
        ),
        (
            elements(&["CREATE OR REPLACE VIEW n.v AS SELECT id FROM nosuch"]),
            "42501|",
        ),
    ];
    for (case, want) in &cases {
        for entry in [Entry::Simple, Entry::Extended] {
            let out = same_as_autocommit("sql4339-replace-schema-ddl", entry, case);
            assert!(out[0].starts_with(want), "{:?}: {out:?}", case.stmts);
        }
    }
}

/// SCHEMA の DDL を積んだ後の public のビューの `OR REPLACE VIEW` は閉じたまま（未対応）。
#[test]
// tracked: #3533
fn public_or_replace_after_schema_ddl_stays_closed() {
    for ddl in ["CREATE SCHEMA n", "ALTER SCHEMA s RENAME TO s2"] {
        assert_closed(
            "sql4339-after-schema-ddl",
            Entry::Simple,
            &Case {
                ddls: &[ddl],
                stmts: &["CREATE OR REPLACE VIEW v AS SELECT id FROM t"],
                ..Case::default()
            },
        );
    }
}

/// 結線済みの改名（`RENAME TO`・`RENAME COLUMN`）の後の `OR REPLACE VIEW` は autocommit と一致する。改名する表は
/// `public` のため、それを読むビューは `public` に置く（SCHEMA 配下からは依存できない）。
#[test]
fn or_replace_after_wired_renames_matches_autocommit() {
    const RT: &str = "ALTER TABLE p RENAME TO p2";
    const RC: &str = "ALTER TABLE p RENAME COLUMN body TO b2";
    let cases: [Case<'static>; 8] = [
        Case {
            ddls: &[RT],
            stmts: &[
                "CREATE OR REPLACE VIEW w AS SELECT id, body FROM p2",
                SELECT_W,
            ],
            after: &[SELECT_W],
            ..Case::default()
        },
        Case {
            ddls: &[RT],
            stmts: &[
                "CREATE OR REPLACE VIEW v AS SELECT id, body FROM p2",
                "SELECT * FROM v ORDER BY id LIMIT 10",
            ],
            after: &["SELECT * FROM v ORDER BY id LIMIT 10"],
            ..Case::default()
        },
        // 旧名は不在（`42P01`）。
        Case {
            ddls: &[RT],
            stmts: &["CREATE OR REPLACE VIEW w AS SELECT id FROM p"],
            ..Case::default()
        },
        // 改名した表に依存する既存ビューの置換。
        Case {
            setup: &["CREATE VIEW v AS SELECT id FROM p"],
            ddls: &[RT],
            stmts: &["CREATE OR REPLACE VIEW v AS SELECT id, body FROM p2"],
            after: &["SELECT * FROM v ORDER BY id LIMIT 10"],
            ..Case::default()
        },
        Case {
            ddls: &[RC],
            stmts: &["CREATE OR REPLACE VIEW w AS SELECT id, b2 FROM p", SELECT_W],
            after: &[SELECT_W],
            ..Case::default()
        },
        Case {
            ddls: &[RC],
            stmts: &["CREATE OR REPLACE VIEW w AS SELECT id, body FROM p"],
            ..Case::default()
        },
        Case {
            setup: &["CREATE VIEW v AS SELECT id, body FROM p"],
            ddls: &[RC],
            stmts: &["CREATE OR REPLACE VIEW v AS SELECT id, b2 FROM p"],
            after: &["SELECT * FROM v ORDER BY id LIMIT 10"],
            ..Case::default()
        },
        Case {
            setup: &[V],
            ddls: &[RT],
            stmts: &["CREATE OR REPLACE VIEW s.v AS SELECT id, body FROM s.t"],
            after: &[SELECT_V],
            ..Case::default()
        },
    ];
    let expected = [
        "CreateView",
        "CreateView",
        "42P01|",
        "CreateView",
        "CreateView",
        // 本文の列は作成時に検査されない（autocommit と同じ）。
        "CreateView",
        "CreateView",
        "CreateView",
    ];
    for (case, want) in cases.iter().zip(expected) {
        for entry in [Entry::Simple, Entry::Extended] {
            let out = same_as_autocommit("sql4339-renamed", entry, case);
            assert!(out[0].starts_with(want), "{:?}: {out:?}", case.stmts);
        }
    }
}

/// 改名の後の列別名・`WITH CHECK OPTION` つきの `OR REPLACE VIEW` も、結果・SQLSTATE・確定後の状態（`CHECK OPTION`
/// の強制を含む）が autocommit と一致する。
#[test]
fn or_replace_with_aliases_and_check_option_after_renames_matches_autocommit() {
    const RT: &str = "ALTER TABLE p RENAME TO p2";
    const RC: &str = "ALTER TABLE p RENAME COLUMN body TO b2";
    // 確定後の観測。`id = 0` の行は条件つきのビューなら `44000`。
    const AFTER_V: &[&str] = &[
        "SELECT * FROM v ORDER BY 1 LIMIT 10",
        "INSERT INTO v (a, b) VALUES (0, 'no')",
    ];
    const AFTER_SV: &[&str] = &[SELECT_V, "INSERT INTO s.v (a) VALUES (0)"];
    const OLD_V: &str = "CREATE VIEW v (a, b) AS SELECT id, body FROM p";
    let cases: [(Case<'static>, &str); 11] = [
        (
            Case {
                ddls: &[RT],
                stmts: &[
                    "CREATE OR REPLACE VIEW v (a, b) AS SELECT id, body FROM p2 WHERE id > 1 WITH CHECK OPTION",
                ],
                after: AFTER_V,
                ..Case::default()
            },
            "CreateView",
        ),
        (
            Case {
                setup: &[OLD_V],
                ddls: &[RT],
                stmts: &[
                    "CREATE OR REPLACE VIEW v (a, b) AS SELECT id, body FROM p2 WHERE id > 1 WITH CHECK OPTION",
                ],
                after: AFTER_V,
                ..Case::default()
            },
            "CreateView",
        ),
        (
            Case {
                ddls: &[RC],
                stmts: &[
                    "CREATE OR REPLACE VIEW v (a, b) AS SELECT id, b2 FROM p WHERE b2 = 'p3' WITH CHECK OPTION",
                ],
                after: AFTER_V,
                ..Case::default()
            },
            "CreateView",
        ),
        (
            Case {
                ddls: &[RT],
                stmts: &[
                    "CREATE OR REPLACE VIEW s.v (a) AS SELECT id FROM s.t WHERE id > 1 WITH CHECK OPTION",
                ],
                after: AFTER_SV,
                ..Case::default()
            },
            "CreateView",
        ),
        // SCHEMA 配下で改名した表を、SCHEMA 配下のビューが読む。
        (
            Case {
                setup: &["CREATE VIEW s.v (a) AS SELECT id FROM s.t"],
                ddls: &["ALTER TABLE s.t RENAME TO r"],
                stmts: &[
                    "CREATE OR REPLACE VIEW s.v (a) AS SELECT id FROM s.r WHERE id > 1 WITH CHECK OPTION",
                ],
                after: AFTER_SV,
                ..Case::default()
            },
            "CreateView",
        ),
        (
            Case {
                ddls: &["ALTER TABLE s.t RENAME TO r"],
                stmts: &["CREATE OR REPLACE VIEW s.v (a) AS SELECT id FROM s.t WITH CHECK OPTION"],
                ..Case::default()
            },
            "42P01|",
        ),
        // 旧表名・旧列名は不在。
        (
            Case {
                ddls: &[RT],
                stmts: &["CREATE OR REPLACE VIEW v (a) AS SELECT id FROM p WITH CHECK OPTION"],
                ..Case::default()
            },
            "42P01|",
        ),
        (
            Case {
                ddls: &[RC],
                stmts: &[
                    "CREATE OR REPLACE VIEW v (a) AS SELECT id FROM p WHERE body = 'p3' WITH CHECK OPTION",
                ],
                ..Case::default()
            },
            "42703|",
        ),
        // 列別名の重複・超過。
        (
            Case {
                ddls: &[RT],
                stmts: &["CREATE OR REPLACE VIEW v (a, a) AS SELECT id, body FROM p2"],
                ..Case::default()
            },
            "42701|",
        ),
        (
            Case {
                ddls: &[RT],
                stmts: &["CREATE OR REPLACE VIEW v (a, b) AS SELECT id FROM p2"],
                ..Case::default()
            },
            "42601|",
        ),
        // 列名が変わる置換。
        (
            Case {
                setup: &[OLD_V],
                ddls: &[RT],
                stmts: &["CREATE OR REPLACE VIEW v (x, y) AS SELECT id, body FROM p2"],
                ..Case::default()
            },
            "42P16|",
        ),
    ];
    for (case, want) in &cases {
        for entry in [Entry::Simple, Entry::Extended] {
            let out = same_as_autocommit("sql4339-renamed-alias", entry, case);
            assert!(out[0].starts_with(want), "{:?}: {out:?}", case.stmts);
            // 確定後の観測の末尾は、条件に合わない行の `INSERT`。
            if !case.after.is_empty() {
                let last = out.last().map(String::as_str).unwrap_or_default();
                assert!(last.starts_with("44000|"), "{:?}: {out:?}", case.stmts);
            }
        }
    }
}

/// SCHEMA 配下の表の改名・`SET SCHEMA` の後は、移動先の名前を本文から読める。改名した表に依存するビューも置換できる。
#[test]
fn or_replace_after_schema_relation_moves_matches_autocommit() {
    const RENAME_ST: &str = "ALTER TABLE s.t RENAME TO r";
    const MOVE_ST: &str = "ALTER TABLE s.t SET SCHEMA s3";
    let cases: [Case<'static>; 5] = [
        Case {
            ddls: &[RENAME_ST],
            stmts: &["CREATE OR REPLACE VIEW s.v AS SELECT id, body FROM s.r"],
            after: &[SELECT_V],
            ..Case::default()
        },
        Case {
            ddls: &[RENAME_ST],
            stmts: &["CREATE OR REPLACE VIEW s.v AS SELECT id FROM s.t"],
            ..Case::default()
        },
        Case {
            setup: &[V],
            ddls: &[RENAME_ST],
            stmts: &["CREATE OR REPLACE VIEW s.v AS SELECT id, body FROM s.r"],
            after: &[SELECT_V],
            ..Case::default()
        },
        Case {
            setup: &["CREATE SCHEMA s3"],
            ddls: &[MOVE_ST],
            stmts: &["CREATE OR REPLACE VIEW s.v AS SELECT id, body FROM s3.t"],
            after: &[SELECT_V],
            ..Case::default()
        },
        Case {
            setup: &["CREATE SCHEMA s3", V],
            ddls: &[MOVE_ST],
            stmts: &["CREATE OR REPLACE VIEW s.v AS SELECT id, body FROM s3.t"],
            after: &[SELECT_V],
            ..Case::default()
        },
    ];
    let expected = [
        "CreateView",
        "42P01|",
        "CreateView",
        "CreateView",
        "CreateView",
    ];
    for (case, want) in cases.iter().zip(expected) {
        for entry in [Entry::Simple, Entry::Extended] {
            let out = same_as_autocommit("sql4339-moved", entry, case);
            assert!(out[0].starts_with(want), "{:?}: {out:?}", case.stmts);
        }
    }
}

/// 改名の入れ替え・元の名前への戻し・消した名前への改名が絡む形は意図的な拒否。
#[test]
// intentional: docs/design/explicit-transaction.md
fn or_replace_after_name_reusing_renames_stays_closed() {
    let chains: [&[&str]; 3] = [
        &[
            "ALTER TABLE p RENAME TO tmp",
            "ALTER TABLE t RENAME TO p",
            "ALTER TABLE tmp RENAME TO t",
        ],
        &["ALTER TABLE p RENAME TO p2", "ALTER TABLE p2 RENAME TO p"],
        &["DROP TABLE t", "ALTER TABLE p RENAME TO t"],
    ];
    for ddls in chains {
        assert_closed(
            "sql4339-name-reuse",
            Entry::Simple,
            &Case {
                ddls,
                stmts: &["CREATE OR REPLACE VIEW s.v AS SELECT id FROM s.t"],
                ..Case::default()
            },
        );
    }
}
