//! `search_path = public, s` と他テナントの有無で、作り直した名前への参照が変わらないことの固定
//! （SQL-80 のポインタ、Issue #4196）。未修飾の `t` は先順位の `public.t`（作り直した定義）へ解決し、
//! 後順位の `s.t` は読みも書きもしない。他テナントの同名オブジェクト・同じキーの行・同名の SCHEMA は応答に出ない。

use crate::sql3737_common::probe_auto;
use crate::sql4196_common::{observe, world, Entry, Kind, INDEX, OTHERS, SEQ, TABLE, VIEW};

const PATH: &str = "public, s";

const PATH_TABLE: Kind = Kind {
    name: "path",
    setup: &[
        "CREATE SCHEMA s",
        "CREATE TABLE s.t (id BIGINT PRIMARY KEY, body TEXT)",
        "INSERT INTO s.t (id, body) VALUES (1, 's-row')",
        "CREATE TABLE t (id INTEGER PRIMARY KEY, v INTEGER)",
        "INSERT INTO t (id, v) VALUES (1, 10)",
    ],
    ddl: &[
        "DROP TABLE t",
        "CREATE TABLE t (id INTEGER PRIMARY KEY, w TEXT)",
    ],
    probe: "SELECT id, w FROM t ORDER BY id",
    old_probe: "SELECT id, v FROM t ORDER BY id",
};

const S_ROWS: &str = "SELECT id, body FROM s.t ORDER BY id";

#[test]
fn later_schema_is_never_read_or_written() {
    let cases: [(&str, &str, &str); 7] = [
        ("INSERT INTO t (id, w) VALUES (2, 'n')", "Insert(", "2,n"),
        ("UPDATE t SET w = 'u'", "UPDATE 0", ""),
        ("DELETE FROM t", "DELETE 0", ""),
        ("SELECT w FROM t", "ROWS []", ""),
        ("SELECT body FROM t", "42703", ""),
        ("COPY t (id, w) FROM STDIN\n5\tc\n", "COPY 1", "5,c"),
        ("EXPLAIN SELECT w FROM t", "Explain(", ""),
    ];
    for (q, want, st) in cases {
        let (got, _) = observe(&PATH_TABLE, Some(PATH), &[q], false);
        assert!(got[0].starts_with(want), "{q}: {got:?}");
        // 作り直した `public.t` にだけ書かれ、`s.t` は 1 行のまま。
        let (core, _g) = world("sql4196-path-after", &PATH_TABLE, false, false);
        let out =
            crate::sql4196_common::run(&core, Entry::Implicit, Some(PATH), PATH_TABLE.ddl, &[q]);
        if out.last().map(String::as_str) == Some("COMMIT") {
            assert_eq!(probe_auto(&core, "alice", PATH_TABLE.probe), st, "{q}");
        }
        assert_eq!(probe_auto(&core, "alice", S_ROWS), "1,s-row", "{q}");
    }
}

#[test]
fn explicit_and_implicit_entries_agree_with_other_tenants_present() {
    for others in [false, true] {
        let (got, _) = observe(
            &PATH_TABLE,
            Some(PATH),
            &["INSERT INTO t (id, w) VALUES (2, 'n')", "SELECT w FROM t"],
            others,
        );
        assert_eq!(got[1], "ROWS [n]", "{others}");
        assert_eq!(got.last().map(String::as_str), Some("COMMIT"));
    }
}

/// 他テナントの有無で alice の応答が変わらない。応答に他テナントの値・名前が出ない。
#[test]
fn responses_do_not_depend_on_other_tenants() {
    let t: &[&str] = &[
        "SELECT w FROM t",
        "SELECT v FROM t",
        "INSERT INTO t (id) VALUES (1)",
        "INSERT INTO t (id) VALUES (-1)",
        "TRUNCATE t",
        "EXPLAIN SELECT v FROM t",
        "COPY t (id, w) FROM STDIN\n1\ta\n",
        "COPY t TO STDOUT",
    ];
    let v: &[&str] = &[
        "SELECT x FROM vw",
        "SELECT id FROM vw",
        "COPY (SELECT x FROM vw) TO STDOUT",
        "EXPLAIN SELECT id FROM vw",
    ];
    let q: &[&str] = &["INSERT INTO p (id, n) VALUES (1, nextval('sq')) RETURNING n"];
    let i: &[&str] = &[
        "SELECT id FROM vw",
        "SELECT id FROM b",
        "EXPLAIN SELECT id FROM vw",
    ];
    for (kind, stmts) in [(&TABLE, t), (&VIEW, v), (&SEQ, q), (&INDEX, i)] {
        for s in stmts {
            for sp in [None, Some(PATH)] {
                let (alone, st_alone) = observe(kind, sp, &[s], false);
                let (crowded, st_crowded) = observe(kind, sp, &[s], true);
                assert_eq!(alone, crowded, "{} {s}", kind.name);
                assert_eq!(st_alone, st_crowded, "{} {s}", kind.name);
                for line in &crowded {
                    for name in OTHERS {
                        assert!(!line.contains(name), "{line}");
                    }
                    assert!(!line.contains("'x'"), "{line}");
                }
            }
        }
    }
}
