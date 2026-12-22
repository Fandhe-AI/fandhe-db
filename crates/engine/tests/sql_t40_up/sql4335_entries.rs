//! `removed` の残形の後の参照の入口（暗黙 Tx・`COPY`・`EXPLAIN`・拡張クエリ）・`search_path`・テナント境界・巻き戻し
//! （SQL-80 のポインタ、Issue #4335）。比較対象は同じ DDL を autocommit で先に確定させた世界。

use engine::core::CopyPlan;

use crate::sql3723_txn_extended_copy::{begin_extended, bind_copy, finish_from, rebind};
use crate::sql3737_common::{brief, copy_in, probe_auto, rows_text};
use crate::sql3737_txn_update_delete_triggers::{auto, ddl_session, tx};
use crate::sql4196_common::{bind, execute, observe, observe_all, parse, world, Kind};
use crate::sql4335_common::mask_timing;

const VIEW_TO_TABLE: Kind = Kind {
    name: "4335-view-to-table",
    setup: &[
        "CREATE TABLE b (id INTEGER PRIMARY KEY, x INTEGER)",
        "INSERT INTO b (id, x) VALUES (1, 5)",
        "CREATE VIEW n AS SELECT id, x FROM b",
    ],
    ddl: &[
        "DROP VIEW n",
        "CREATE TABLE n (id INTEGER PRIMARY KEY, y INTEGER)",
    ],
    probe: "SELECT id, y FROM n ORDER BY id",
    old_probe: "SELECT id, x FROM n ORDER BY id",
};

const RENAMED: Kind = Kind {
    name: "4335-renamed",
    setup: &[
        "CREATE TABLE n (id INTEGER PRIMARY KEY, x INTEGER)",
        "INSERT INTO n (id, x) VALUES (1, 5)",
    ],
    ddl: &[
        "ALTER TABLE n RENAME TO u",
        "CREATE TABLE n (id INTEGER PRIMARY KEY, y INTEGER)",
    ],
    probe: "SELECT id, y FROM n ORDER BY id",
    old_probe: "SELECT id, x FROM n ORDER BY id",
};

const REPLACED: Kind = Kind {
    name: "4335-replaced",
    setup: &[
        "CREATE TABLE b (id INTEGER PRIMARY KEY, x INTEGER)",
        "INSERT INTO b (id, x) VALUES (1, 5)",
        "CREATE VIEW n AS SELECT id FROM b",
    ],
    ddl: &["CREATE OR REPLACE VIEW n AS SELECT id, x FROM b"],
    probe: "SELECT id, x FROM n ORDER BY id",
    old_probe: "SELECT id FROM n ORDER BY id",
};

const TABLE_STMTS: &[&str] = &[
    "INSERT INTO n (id, y) VALUES (2, 20)",
    "COPY n (id, y) FROM STDIN\n3\t30\n",
    "SELECT id, y FROM n ORDER BY id",
    "COPY n TO STDOUT\n",
    "EXPLAIN SELECT id FROM n",
];

const VIEW_STMTS: &[&str] = &[
    "INSERT INTO n (id, x) VALUES (2, 20)",
    "SELECT id, x FROM n ORDER BY id",
    "EXPLAIN SELECT id FROM n",
    "UPDATE n SET x = 21 WHERE id = 2",
];

/// 明示・暗黙 Tx の両方がオラクルと一致し、他テナントの同名の有無と `search_path` の後順位の同名で応答が変わらない。
#[test]
fn entries_match_the_oracle_for_every_tenant_layout_and_search_path() {
    for (kind, stmts) in [
        (&VIEW_TO_TABLE, TABLE_STMTS),
        (&RENAMED, TABLE_STMTS),
        (&REPLACED, VIEW_STMTS),
    ] {
        let alone = observe(kind, None, stmts, false);
        let shared = observe(kind, None, stmts, true);
        assert_eq!(alone, shared, "{}", kind.name);
        assert_eq!(alone.0.last().map(String::as_str), Some("COMMIT"));
        let path = observe(kind, Some("public, s"), stmts, true);
        assert_eq!(path.1, alone.1, "{}", kind.name);
    }
}

/// 拡張クエリは、DDL の後の Parse と DDL の前の Parse の後の Bind・Execute のどちらも新しい定義を読む。
#[test]
fn extended_query_reads_the_new_definition_wherever_parse_happens() {
    for kind in [&VIEW_TO_TABLE, &RENAMED, &REPLACED] {
        let (oracle, _g) = world(&format!("sql4335-x-o-{}", kind.name), kind, true, false);
        let mut s = ddl_session();
        let mut t = oracle.new_session_transaction();
        tx(&oracle, "alice", &mut s, &mut t, "BEGIN").expect("begin");
        // 旧定義・新定義の両方で束縛でき、結果の列が変わらない文。
        let sql = "SELECT id FROM n ORDER BY id";
        let want = brief(&tx(&oracle, "alice", &mut s, &mut t, sql));
        for parse_first in [false, true] {
            let (core, _g) = world(
                &format!("sql4335-x-{parse_first}-{}", kind.name),
                kind,
                false,
                false,
            );
            let mut s = ddl_session();
            let mut t = core.new_session_transaction();
            tx(&core, "alice", &mut s, &mut t, "BEGIN").expect("begin");
            let before = parse_first.then(|| parse(&core, &s, &t, sql).expect("parse"));
            for q in kind.ddl {
                tx(&core, "alice", &mut s, &mut t, q).unwrap_or_else(|e| panic!("{q}: {e:?}"));
            }
            let prepared = match before {
                Some(p) => Ok(p),
                None => parse(&core, &s, &t, sql),
            };
            let got = prepared
                .and_then(|p| bind(&core, &s, &t, &p, &[]))
                .and_then(|portal| execute(&core, &mut s, &mut t, &portal));
            assert_eq!(brief(&got), want, "{} parse_first={parse_first}", kind.name);
        }
    }
}

/// 拡張クエリの `COPY`（1 行目が文、以降が入力）を 1 本流し、表示と `COMMIT` 後の状態を返す。`parse_first` は
/// DDL の前に Parse する形で、旧定義への Parse が失敗したら `None`。呼び出し順は wire-server の `COPY` 委譲経路と同じ。
fn extended_copy(
    kind: &Kind,
    input: &str,
    stacked: bool,
    parse_first: bool,
) -> Option<(String, String)> {
    let (core, _g) = world(
        &format!("sql4335-xc-{stacked}-{parse_first}-{}", kind.name),
        kind,
        !stacked,
        false,
    );
    let (sql, data) = input.split_once('\n').unwrap_or((input, ""));
    let mut s = ddl_session();
    let mut t = core.new_session_transaction();
    tx(&core, "alice", &mut s, &mut t, "BEGIN").expect("begin");
    let before = match parse_first.then(|| parse(&core, &s, &t, sql)) {
        Some(parsed) => Some(parsed.ok()?),
        None => None,
    };
    if stacked {
        for q in kind.ddl {
            tx(&core, "alice", &mut s, &mut t, q).unwrap_or_else(|e| panic!("{q}: {e:?}"));
        }
    }
    let got = match &before {
        Some(p) => rebind(&core, &s, &t, p),
        None => bind_copy(&core, &s, &t, sql),
    }
    .and_then(|portal| {
        let plan = begin_extended(
            &core,
            "alice",
            &mut s,
            &mut t,
            &portal,
            sql,
            Some(&portal.0),
        )?;
        match plan {
            CopyPlan::From(_) => finish_from(&core, "alice", &mut s, &mut t, plan, data.as_bytes())
                .map(|n| format!("COPY {n}")),
            CopyPlan::To(format, result, options) => Ok(format!(
                "COPY {format:?} {options:?} [{}]",
                rows_text(&result)
            )),
        }
    });
    Some(match got {
        Ok(shown) => {
            tx(&core, "alice", &mut s, &mut t, "COMMIT").expect("commit");
            (shown, probe_auto(&core, "alice", kind.probe))
        }
        Err(e) => {
            t.fail();
            let _ = tx(&core, "alice", &mut s, &mut t, "ROLLBACK");
            (format!("{}: {e}", e.wire_code()), String::new())
        }
    })
}

/// 拡張クエリの `COPY`（両方向。DDL の前・後の Parse）が、取り直し・改名後の取り直し・置換の後もオラクルと一致する。
/// 置換後のビューを直接対象にする `COPY` は DDL の有無に依らず拒否されるため、ここでは拒否の一致だけを見る。
#[test]
fn extended_copy_matches_the_oracle_wherever_parse_happens() {
    let mut unparsable = Vec::new();
    for (kind, inputs) in [
        (
            &VIEW_TO_TABLE,
            &["COPY n (id, y) FROM STDIN\n3\t30\n", "COPY n TO STDOUT"][..],
        ),
        (
            &RENAMED,
            &["COPY n (id, y) FROM STDIN\n3\t30\n", "COPY n TO STDOUT"][..],
        ),
        (
            &REPLACED,
            &["COPY n (id, x) FROM STDIN\n3\t30\n", "COPY n TO STDOUT"][..],
        ),
    ] {
        for input in inputs {
            let want = extended_copy(kind, input, false, false);
            for parse_first in [false, true] {
                match extended_copy(kind, input, true, parse_first) {
                    Some(got) => assert_eq!(
                        Some(got),
                        want,
                        "{} {input:?} parse_first={parse_first}",
                        kind.name
                    ),
                    None => unparsable.push(kind.name),
                }
            }
        }
    }
    // DDL の前の名前がビューの形は、Parse の段で `COPY` が失敗するため、DDL の後の Parse だけを比べる。
    let views = [VIEW_TO_TABLE.name, REPLACED.name];
    assert_eq!(unparsable, views.map(|n| [n, n]).concat());
}

/// 置換後のビューを読む `COPY (SELECT ...) TO STDOUT` は、簡易クエリは新しい定義を返し、拡張クエリは DDL 後の
/// ビュー読み取りの閉鎖で拒否する（置換に限らない従来の範囲）。
// tracked: #3533
#[test]
fn copy_query_over_the_replaced_view_is_unsupported_in_extended_query_only() {
    let input = "COPY (SELECT id, x FROM n) TO STDOUT";
    let simple = |stacked: bool| {
        let (core, _g) = world(&format!("sql4335-cq-{stacked}"), &REPLACED, !stacked, false);
        let mut s = ddl_session();
        let mut t = core.new_session_transaction();
        tx(&core, "alice", &mut s, &mut t, "BEGIN").expect("begin");
        if stacked {
            for q in REPLACED.ddl {
                tx(&core, "alice", &mut s, &mut t, q).expect(q);
            }
        }
        copy_in(&core, "alice", &mut s, &mut t, input)
    };
    assert_eq!(simple(true), simple(false));
    let (got, _) = extended_copy(&REPLACED, input, true, false).expect("parse after ddl");
    assert_eq!(
        got,
        "0A000: not supported inside an explicit transaction: reading a view after DDL inside a transaction block is not supported yet"
    );
}

/// 未確定の作り直しは別セッション・他テナントから見えず、`ROLLBACK`・`ROLLBACK TO` で旧定義へ戻る。
#[test]
fn uncommitted_retake_is_invisible_and_rewinds() {
    for kind in [&VIEW_TO_TABLE, &RENAMED, &REPLACED] {
        let (core, _g) = world(&format!("sql4335-rw-{}", kind.name), kind, false, false);
        let old = probe_auto(&core, "alice", kind.old_probe);
        let old_bob = probe_auto(&core, "bob", kind.old_probe);
        let mut s = ddl_session();
        let mut t = core.new_session_transaction();
        tx(&core, "alice", &mut s, &mut t, "BEGIN").expect("begin");
        tx(&core, "alice", &mut s, &mut t, "SAVEPOINT a").expect("savepoint");
        for q in kind.ddl {
            tx(&core, "alice", &mut s, &mut t, q).expect(q);
        }
        tx(&core, "alice", &mut s, &mut t, kind.probe).expect("new definition");
        assert_eq!(probe_auto(&core, "alice", kind.old_probe), old);
        assert_eq!(probe_auto(&core, "bob", kind.old_probe), old_bob);
        tx(&core, "alice", &mut s, &mut t, "ROLLBACK TO a").expect("rollback to");
        assert_eq!(
            brief(&tx(&core, "alice", &mut s, &mut t, kind.old_probe)),
            {
                let mut o = core.new_session_transaction();
                let mut os = ddl_session();
                tx(&core, "alice", &mut os, &mut o, "BEGIN").expect("begin");
                brief(&tx(&core, "alice", &mut os, &mut o, kind.old_probe))
            }
        );
        for q in kind.ddl {
            tx(&core, "alice", &mut s, &mut t, q).expect(q);
        }
        tx(&core, "alice", &mut s, &mut t, "ROLLBACK").expect("rollback");
        assert_eq!(probe_auto(&core, "alice", kind.old_probe), old);
        auto(&core, "alice", &mut s, kind.old_probe);
    }
}

const MATVIEW_TO_VIEW: Kind = Kind {
    name: "4335-matview-to-view",
    setup: &[
        "CREATE TABLE b (id INTEGER PRIMARY KEY, x INTEGER)",
        "INSERT INTO b (id, x) VALUES (1, 5)",
        "CREATE MATERIALIZED VIEW n AS SELECT id, x FROM b",
    ],
    ddl: &[
        "DROP MATERIALIZED VIEW n",
        "CREATE VIEW n AS SELECT id, x FROM b",
    ],
    probe: "SELECT id, x FROM b ORDER BY id",
    old_probe: "SELECT id, x FROM n ORDER BY id",
};

/// matview の名前をビューが取り直した後の `COPY FROM` は、旧 matview 定義による `42809` にならない。
#[test]
fn copy_from_a_view_retaking_a_matview_name_does_not_see_the_matview() {
    let input = "COPY n (id, x) FROM STDIN\n3\t30\n";
    let (got, _) = observe_all(&MATVIEW_TO_VIEW, None, &[input]);
    assert!(got[0].starts_with("42P01"), "{got:?}");
    let want = extended_copy(&MATVIEW_TO_VIEW, input, false, false);
    assert_eq!(extended_copy(&MATVIEW_TO_VIEW, input, true, false), want);
}

const CHANGES_BASE: Kind = Kind {
    name: "4335-changes-base",
    setup: &[
        "CREATE TABLE b (id INTEGER PRIMARY KEY, x INTEGER)",
        "INSERT INTO b (id, x) VALUES (1, 5)",
        "CREATE TABLE c (id INTEGER PRIMARY KEY, x INTEGER)",
        "INSERT INTO c (id, x) VALUES (1, 50)",
        "CREATE VIEW n AS SELECT id, x FROM b",
    ],
    ddl: &["CREATE OR REPLACE VIEW n AS SELECT id, x FROM c"],
    probe: "SELECT id, x FROM c ORDER BY id",
    old_probe: "SELECT id, x FROM b ORDER BY id",
};

const TO_NOT_UPDATABLE: Kind = Kind {
    name: "4335-to-not-updatable",
    setup: &[
        "CREATE TABLE b (id INTEGER PRIMARY KEY, x INTEGER)",
        "INSERT INTO b (id, x) VALUES (1, 5)",
        "CREATE VIEW n AS SELECT id FROM b",
    ],
    ddl: &["CREATE OR REPLACE VIEW n AS SELECT DISTINCT id FROM b"],
    probe: "SELECT id, x FROM b ORDER BY id",
    old_probe: "SELECT id, x FROM b ORDER BY id",
};

/// 拡張クエリの 1 文（Parse → Bind → Describe → Execute）を流し、表示と確定後の `probes` を返す。`parse_first` は
/// DDL の前に Parse する形で、旧定義への Parse が失敗したら `None`。
fn extended_stmt(
    kind: &Kind,
    sql: &str,
    stacked: bool,
    parse_first: bool,
) -> Option<(String, Vec<String>)> {
    let (core, _g) = world(
        &format!("sql4335-xs-{stacked}-{parse_first}-{}", kind.name),
        kind,
        !stacked,
        false,
    );
    let mut s = ddl_session();
    let mut t = core.new_session_transaction();
    tx(&core, "alice", &mut s, &mut t, "BEGIN").expect("begin");
    let before = match parse_first.then(|| parse(&core, &s, &t, sql)) {
        Some(parsed) => Some(parsed.ok()?),
        None => None,
    };
    if stacked {
        for q in kind.ddl {
            tx(&core, "alice", &mut s, &mut t, q).unwrap_or_else(|e| panic!("{q}: {e:?}"));
        }
    }
    let got = before
        .map_or_else(|| parse(&core, &s, &t, sql), Ok)
        .and_then(|p| bind(&core, &s, &t, &p, &[]))
        .and_then(|portal| execute(&core, &mut s, &mut t, &portal));
    let failed = got.is_err();
    let shown = mask_timing(brief(&got));
    let end = if failed { "ROLLBACK" } else { "COMMIT" };
    let _ = tx(&core, "alice", &mut s, &mut t, end);
    let probes: &[&str] = if failed {
        &[]
    } else {
        &[kind.probe, kind.old_probe]
    };
    let after = probes
        .iter()
        .map(|q| probe_auto(&core, "alice", q))
        .collect();
    Some((shown, after))
}

/// 拡張クエリの DML・`EXPLAIN`（DDL の前・後の Parse）が、置換・取り直しの後もオラクルと一致する。
#[test]
fn extended_dml_and_explain_match_the_oracle_wherever_parse_happens() {
    const VIEW_DML: &[&str] = &[
        "INSERT INTO n (id) VALUES (2)",
        "UPDATE n SET id = 9 WHERE id = 1",
        "DELETE FROM n WHERE id = 1",
        "EXPLAIN SELECT id FROM n",
    ];
    const TABLE_DML: &[&str] = &[
        "INSERT INTO n (id, y) VALUES (2, 20)",
        "UPDATE n SET id = 9 WHERE id = 1",
        "DELETE FROM n WHERE id = 1",
        "EXPLAIN SELECT id FROM n",
    ];
    let mut diverged = Vec::new();
    for (kind, stmts) in [
        (&CHANGES_BASE, VIEW_DML),
        (&TO_NOT_UPDATABLE, VIEW_DML),
        (&REPLACED, VIEW_DML),
        (&VIEW_TO_TABLE, TABLE_DML),
        (&RENAMED, TABLE_DML),
    ] {
        for sql in stmts {
            let want = extended_stmt(kind, sql, false, false);
            for parse_first in [false, true] {
                let got = extended_stmt(kind, sql, true, parse_first);
                // 旧定義に無い列を書く文は、DDL の前の Parse が失敗しうる。
                if got.is_none() && sql.contains("(id, y)") {
                    continue;
                }
                if got != want {
                    diverged.push(format!(
                        "{} {sql} parse_first={parse_first}\n   want {want:?}\n   got  {got:?}",
                        kind.name
                    ));
                }
            }
        }
    }
    assert!(diverged.is_empty(), "{}", diverged.join("\n"));
}

/// DDL の前に Parse した DML が旧定義で書かないことの絶対値（オラクルと同じく壊れていても一致してしまう形を防ぐ）。
#[test]
fn extended_dml_parsed_before_replace_uses_the_new_definition() {
    let (shown, after) = extended_stmt(
        &CHANGES_BASE,
        "UPDATE n SET id = 9 WHERE id = 1",
        true,
        true,
    )
    .expect("parse before ddl");
    // `after` は `c`（新しい基表）・`b`（旧基表）の順。
    assert!(
        after[0].contains('9') && !after[1].contains('9'),
        "{shown} {after:?}"
    );
    let (shown, _) = extended_stmt(
        &TO_NOT_UPDATABLE,
        "INSERT INTO n (id) VALUES (2)",
        true,
        true,
    )
    .expect("parse before ddl");
    assert!(shown.starts_with("55000"), "{shown}");
}
