//! `sql4038_reshaped` の拒否が、他テナント（bob・carol）の同名 SCHEMA の有無で変わらないことと、
//! 他テナントの行・SCHEMA を動かさないことの固定（SQL-80・TABLE-27 のポインタ、Issue #4038）。

use crate::sql3748_common::{base_world, read, session_for, tx_as, tx_ok};
use crate::sql4038_reshaped::{observe, COPY_TEXT, ENTRIES, SCHEMA_TEXT};

const REPR: &[&str] = &[
    "SELECT id FROM t",
    "INSERT INTO t (id, body) VALUES (9, 'n')",
    "EXPLAIN SELECT id FROM t",
    "COPY t (id, body) FROM STDIN USING OPERATION_ID 'c4038t'",
];

/// 文言は名前・存在・件数を含まず、他テナントの同名 SCHEMA の有無で変わらない。
// intentional: docs/design/explicit-transaction.md
#[test]
fn rejection_text_is_the_same_with_or_without_other_tenants_schemas() {
    for ddl in [
        "DROP SCHEMA s0 CASCADE",
        "ALTER SCHEMA s0 RENAME TO s9",
        "ALTER SCHEMA se RENAME TO s9",
    ] {
        for stmt in REPR {
            for e in ENTRIES {
                let with = observe("sql4038-t1", true, ddl, stmt, e);
                let without = observe("sql4038-t2", false, ddl, stmt, e);
                assert_eq!(with, without, "{ddl}: {stmt}: {e:?}");
                let text = if stmt.starts_with("COPY") {
                    COPY_TEXT
                } else {
                    SCHEMA_TEXT
                };
                assert_eq!(with, format!("{text} [Failed]"), "{ddl}: {stmt}: {e:?}");
                for name in ["s0", "s9", "se", "bobonly"] {
                    assert!(!with.contains(&format!(" {name}")), "{with}");
                }
            }
        }
    }
}

/// 空の SCHEMA の `DROP SCHEMA` の後は受理し、応答は他テナントの同名 SCHEMA の有無で変わらない。
// intentional: docs/design/explicit-transaction.md
#[test]
fn empty_drop_responses_do_not_depend_on_other_tenants() {
    for stmt in REPR {
        for e in ENTRIES {
            let with = observe("sql4038-t3", true, "DROP SCHEMA se", stmt, e);
            let without = observe("sql4038-t4", false, "DROP SCHEMA se", stmt, e);
            assert_eq!(with, without, "{stmt}: {e:?}");
            assert!(!with.starts_with("0A000"), "{stmt}: {e:?}: {with}");
        }
    }
}

/// alice の未コミットの DROP・RENAME は他テナントから見えず、ROLLBACK 後は alice の行・SCHEMA も不変。
// intentional: docs/design/explicit-transaction.md
#[test]
fn reshape_is_invisible_to_other_tenants_and_rolls_back_cleanly() {
    let qs = ["SELECT id, body FROM t", "SELECT id, body FROM s.t"];
    for ddl in [
        "DROP SCHEMA s0 CASCADE",
        "ALTER SCHEMA s0 RENAME TO s9",
        "DROP SCHEMA se",
    ] {
        let (core, _g) = base_world("sql4038-t5", true);
        let before: Vec<String> = qs.iter().map(|q| read(&core, "bob", q)).collect();
        let carol = read(&core, "carol", qs[0]);
        let alice_s0 = read(&core, "alice", "SELECT id, body FROM s0.t");
        let mut s = session_for("alice");
        let mut t = core.new_session_transaction();
        tx_ok(&core, &mut s, &mut t, "BEGIN");
        tx_ok(&core, &mut s, &mut t, ddl);
        let _ = tx_as(
            &core,
            "alice",
            &mut s,
            &mut t,
            "INSERT INTO t (id, body) VALUES (9, 'n')",
        );
        for (q, b) in qs.iter().zip(&before) {
            assert_eq!(&read(&core, "bob", q), b, "{ddl}: {q}");
        }
        assert_eq!(read(&core, "carol", qs[0]), carol, "{ddl}");
        assert!(read(&core, "bob", "SELECT id FROM bobonly.t").starts_with("rows"));
        let _ = tx_as(&core, "alice", &mut s, &mut t, "ROLLBACK");
        assert_eq!(
            read(&core, "alice", "SELECT id, body FROM s0.t"),
            alice_s0,
            "{ddl}"
        );
        let n = read(&core, "alice", "SELECT id FROM t WHERE id = 9");
        assert_eq!(n, "rows []", "{ddl}");
    }
}
