//! `removed` の残形の後の参照の入口（暗黙 Tx・`COPY`・`EXPLAIN`・拡張クエリ）・`search_path`・テナント境界・巻き戻し
//! （SQL-80 のポインタ、Issue #4335）。比較対象は同じ DDL を autocommit で先に確定させた世界。

use crate::sql3737_common::{brief, probe_auto};
use crate::sql3737_txn_update_delete_triggers::{auto, ddl_session, tx};
use crate::sql4196_common::{bind, execute, observe, parse, world, Kind};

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
