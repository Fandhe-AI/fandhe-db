//! `DROP SEQUENCE`・`ALTER SEQUENCE` を積んだ Tx の後続文の、ACL の判定順・`search_path` の解決・範囲外の
//! 採番の絶対値（SQL-80 のポインタ、Issue #4236）。比較対象の世界は、同じ DDL を autocommit で先に確定させた世界。

use crate::sql3782_common::{owner_session, Worlds};
use crate::sql3784_inherit::{ddl_role, role, RB};

const BASE: &[&str] = &[
    "CREATE ROLE ra",
    "CREATE ROLE rb",
    "CREATE ROLE rc",
    "CREATE SEQUENCE sq START 10",
    "CREATE SEQUENCE other START 100",
    "GRANT USAGE ON SEQUENCE other TO rc",
];
const RC: u64 = 3;

/// 消した名前は存在の判定が権限より先に効き、どの主体にも `42P01`。残る SEQUENCE は USAGE の無い主体だけ `42501`。
#[test]
fn acl_order_after_drop_and_alter() {
    for (label, ddl) in [
        ("drop", "DROP SEQUENCE sq"),
        ("alter", "ALTER SEQUENCE sq INCREMENT BY 3"),
    ] {
        let w = Worlds::new(&format!("sql4236-acl-{label}"), BASE, &[ddl]);
        for (who, id) in [("rb", RB), ("rc", RC)] {
            for q in ["SELECT nextval('sq')", "SELECT nextval('other')"] {
                let oracle = w.oracle_run(&mut role(id), &[q]).remove(0);
                let stacked = w
                    .stacked_split(&mut ddl_role(1), &mut role(id), &[ddl], &[q])
                    .remove(0);
                assert_eq!(oracle, stacked, "{label} {who}: {q}");
                let want = match (label, q.contains("other"), who) {
                    ("drop", false, _) => "42P01",
                    (_, true, "rb") | ("alter", false, _) => "42501",
                    _ => "ok SELECT 1",
                };
                assert!(stacked.starts_with(want), "{label} {who}: {q}: {stacked}");
                // 権限エラーの文言に他テナント・他 SCHEMA の存在を含めない。
                assert!(!stacked.contains("bob") && !stacked.contains("carol"));
            }
        }
    }
}

/// 同名の SEQUENCE が後順位の SCHEMA にあるとき、`DROP SEQUENCE public.sq` の後の解決は基準の世界と一致する。
#[test]
fn search_path_resolution_after_drop_sequence() {
    let setup: Vec<&str> = BASE
        .iter()
        .copied()
        .chain(["CREATE SCHEMA s", "CREATE SEQUENCE s.sq START 500"])
        .collect();
    let ddl = "DROP SEQUENCE public.sq";
    let w = Worlds::new("sql4236-sp", &setup, &[ddl]);
    for path in ["public, s", "s, public"] {
        for q in [
            "SELECT nextval('sq')",
            "SELECT setval('sq', 5)",
            "SELECT currval('sq')",
        ] {
            let pre = format!("SET search_path = {path}");
            let oracle = w.oracle_run(&mut owner_session(), &[&pre, q]).remove(1);
            let stacked = w
                .stacked_run(&mut owner_session(), &[ddl], &[&pre, q])
                .remove(1);
            assert_eq!(oracle, stacked, "{path}: {q}");
        }
    }
}

/// 範囲外の採番の絶対値（Tx 内の世界と基準の世界が一致し、値の並びが固定される）。
#[test]
fn out_of_range_numbering_is_pinned() {
    let n = "SELECT nextval('sq')";
    let cases: [(&str, &[&str], [&str; 3]); 4] = [
        (
            "no-cycle",
            &["ALTER SEQUENCE sq MAXVALUE 11 NO CYCLE"],
            ["ok SELECT 1 [10]", "ok SELECT 1 [11]", "2200H"],
        ),
        (
            "cycle",
            &["ALTER SEQUENCE sq MAXVALUE 11 MINVALUE 1 CYCLE"],
            ["ok SELECT 1 [10]", "ok SELECT 1 [11]", "ok SELECT 1 [1]"],
        ),
        (
            "negative",
            &["ALTER SEQUENCE sq INCREMENT BY -4 MINVALUE 1 MAXVALUE 20"],
            ["ok SELECT 1 [10]", "ok SELECT 1 [6]", "ok SELECT 1 [2]"],
        ),
        (
            "setval-range",
            &["ALTER SEQUENCE sq MINVALUE 5 MAXVALUE 40"],
            ["22003", "25P02", "25P02"],
        ),
    ];
    for (label, ddl, want) in cases {
        let w = Worlds::new(&format!("sql4236-range-{label}"), BASE, ddl);
        let stmts: [&str; 3] = if label == "setval-range" {
            ["SELECT setval('sq', 99)", n, n]
        } else {
            [n, n, n]
        };
        let oracle = w.oracle_run(&mut owner_session(), &stmts);
        let stacked = w.stacked_run(&mut owner_session(), ddl, &stmts);
        assert_eq!(oracle, stacked, "{label}");
        for (got, w) in stacked.iter().zip(want) {
            assert!(got.starts_with(w), "{label}: {stacked:?}");
        }
    }
}
