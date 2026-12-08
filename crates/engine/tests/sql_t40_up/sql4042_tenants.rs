//! Tx 内の SCHEMA の DDL（作成・配下への作成・改名・削除）の後の後続文が、他テナント（bob・carol）の同名 SCHEMA・表・型の
//! 有無で変わらないことと、他テナントの SCHEMA・行を解決・変更しないことの横断固定（SQL-80・TABLE-27 のポインタ、Issue #4042。親 #3700）。

use crate::sql3748_common::{auto, base_world, read, session_for, tx_as, tx_ok};
use crate::sql4038_reshaped::{observe, COPY_TEXT, ENTRIES, SCHEMA_TEXT};

const DDLS: &[&str] = &[
    "CREATE SCHEMA s",
    "CREATE SCHEMA s9",
    "CREATE TABLE s0.n (id BIGINT PRIMARY KEY, body TEXT)",
    "CREATE TYPE s0.mood AS ENUM ('a', 'b')",
    "DROP SCHEMA se",
    "DROP SCHEMA s0 CASCADE",
    "ALTER SCHEMA s0 RENAME TO s9",
];

const STMTS: &[&str] = &[
    "SELECT id FROM t",
    "SELECT id FROM s0.t",
    "SELECT current_schema()",
    "SELECT current_schemas(true)",
    "INSERT INTO t (id, body) VALUES (9, 'n')",
    "EXPLAIN SELECT id FROM t",
    "COPY t (id, body) FROM STDIN USING OPERATION_ID 'c4042'",
];

/// 応答（タグ・文言・SQLSTATE・Tx の状態・`current_schemas()` の値）は他テナントの有無で 1 バイトも変わらず、他テナントの名前・行を含まない。
// intentional: docs/design/explicit-transaction.md
#[test]
fn responses_after_schema_ddl_do_not_depend_on_other_tenants() {
    for ddl in DDLS {
        for stmt in STMTS {
            for e in ENTRIES {
                let with = observe("sql4042-w", true, ddl, stmt, e);
                let without = observe("sql4042-a", false, ddl, stmt, e);
                assert_eq!(with, without, "{ddl}: {stmt}: {e:?}");
                for leak in ["bobonly", "bobs", "bob7", "'bob'", "carol"] {
                    assert!(!with.contains(leak), "{ddl}: {stmt}: {e:?}: {with}");
                }
            }
        }
    }
}

/// 閉じる形の固定文言は絶対値で固定する（SELECT・DML・EXPLAIN は SCHEMA の文言、COPY は DDL の文言）。
// intentional: docs/design/explicit-transaction.md
#[test]
fn closed_forms_keep_the_fixed_text_for_every_entry() {
    for ddl in [
        "DROP SCHEMA s0 CASCADE",
        "ALTER SCHEMA s0 RENAME TO s9",
        "DROP SCHEMA se",
    ] {
        // 消えた・改名された名前の修飾名は SQLSTATE が入口で変わる（`sql4038_reshaped` が固定）。
        for stmt in STMTS.iter().filter(|q| !q.contains("s0.t")) {
            for e in ENTRIES {
                let text = if stmt.starts_with("COPY") {
                    COPY_TEXT
                } else {
                    SCHEMA_TEXT
                };
                let got = observe("sql4042-c", true, ddl, stmt, e);
                assert_eq!(got, format!("{text} [Failed]"), "{ddl}: {stmt}: {e:?}");
            }
        }
    }
}

/// alice の未コミットの SCHEMA の DDL と後続文は、他テナントの SCHEMA・行・型を動かさず、ROLLBACK で alice の断面も元に戻る。
// intentional: docs/design/explicit-transaction.md
#[test]
fn other_tenants_snapshots_are_untouched_by_alices_schema_ddl() {
    let probes = [
        "SELECT id, body FROM t",
        "SELECT id, body FROM s.t",
        "SELECT id FROM bobonly.t",
        "SELECT id, body FROM s0.t",
        "SELECT id, body FROM s0.n",
        "SELECT id FROM s9.t",
        "SELECT 'a'::s0.mood",
        "SELECT 'a'::s9.mood",
        "SELECT 1 FROM se.t",
    ];
    for ddl in DDLS {
        let (core, _g) = base_world("sql4042-s", true);
        // alice の DDL が触る名前（s0・s9・se・s0.n・s0.mood）を bob・carol にも同名で作る。
        for who in ["bob", "carol"] {
            for q in [
                "CREATE SCHEMA s0",
                "CREATE SCHEMA s9",
                "CREATE SCHEMA se",
                "CREATE TABLE s0.t (id BIGINT PRIMARY KEY, body TEXT)",
                "INSERT INTO s0.t (id, body) VALUES (1, 'z-other')",
                "CREATE TABLE s0.n (id BIGINT PRIMARY KEY, body TEXT)",
                "CREATE TABLE s9.t (id BIGINT PRIMARY KEY, body TEXT)",
                "CREATE TABLE se.t (id BIGINT PRIMARY KEY, body TEXT)",
                "CREATE TYPE s0.mood AS ENUM ('a', 'b')",
                "CREATE TYPE s9.mood AS ENUM ('a', 'b')",
            ] {
                auto(&core, who, q);
            }
        }
        let bob: Vec<String> = probes.iter().map(|q| read(&core, "bob", q)).collect();
        let carol: Vec<String> = probes.iter().map(|q| read(&core, "carol", q)).collect();
        let alice: Vec<String> = ["SELECT id, body FROM t", "SELECT id, body FROM s0.t"]
            .iter()
            .map(|q| read(&core, "alice", q))
            .collect();
        let mut s = session_for("alice");
        let mut t = core.new_session_transaction();
        tx_ok(&core, &mut s, &mut t, "BEGIN");
        tx_ok(&core, &mut s, &mut t, ddl);
        for stmt in STMTS.iter().filter(|q| !q.starts_with("COPY")) {
            let _ = tx_as(&core, "alice", &mut s, &mut t, stmt);
        }
        for (q, b) in probes.iter().zip(&bob) {
            assert_eq!(&read(&core, "bob", q), b, "{ddl}: {q}");
        }
        for (q, c) in probes.iter().zip(&carol) {
            assert_eq!(&read(&core, "carol", q), c, "{ddl}: {q}");
        }
        let _ = tx_as(&core, "alice", &mut s, &mut t, "ROLLBACK");
        let after: Vec<String> = ["SELECT id, body FROM t", "SELECT id, body FROM s0.t"]
            .iter()
            .map(|q| read(&core, "alice", q))
            .collect();
        assert_eq!(after, alice, "{ddl}");
        for (q, b) in probes.iter().zip(&bob) {
            assert_eq!(&read(&core, "bob", q), b, "{ddl}: {q}");
        }
        for (q, c) in probes.iter().zip(&carol) {
            assert_eq!(&read(&core, "carol", q), c, "{ddl}: {q}");
        }
    }
}
