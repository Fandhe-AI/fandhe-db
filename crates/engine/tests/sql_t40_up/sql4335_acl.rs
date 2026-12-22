//! 作り直した名前は旧オブジェクトの GRANT（列単位を含む）・ポリシーを引き継がず、置換は GRANT を保つ（SQL-80 のポインタ、Issue #4335）。比較対象は同じ DDL を autocommit で確定させた世界。

use crate::sql3782_common::{acl_session, owner_session, Worlds};

const SETUP: &[&str] = &[
    "CREATE ROLE ra",
    "CREATE ROLE rb",
    "CREATE TABLE b (id INTEGER PRIMARY KEY, x INTEGER)",
    "INSERT INTO b (id, x) VALUES (1, 5)",
    "CREATE TABLE t (id INTEGER PRIMARY KEY, x INTEGER)",
    "CREATE TABLE p (id INTEGER PRIMARY KEY, x INTEGER)",
    "CREATE VIEW vw AS SELECT id FROM b",
    "GRANT SELECT ON t TO rb",
    "GRANT SELECT (id) ON p TO rb",
    "GRANT SELECT ON vw TO rb",
];

fn check(label: &str, ddl: &[&str], stmts: &[&str]) -> Vec<String> {
    let w = Worlds::new(label, SETUP, ddl);
    let want = w.oracle_run(&mut acl_session(), stmts);
    let got = w.stacked_split(&mut owner_session(), &mut acl_session(), ddl, stmts);
    assert_eq!(got, want, "{label}");
    got
}

#[test]
fn retaken_names_do_not_inherit_old_grants() {
    for (label, ddl, stmt) in [
        (
            "table-to-view",
            &["DROP TABLE t", "CREATE VIEW t AS SELECT id, x FROM b"][..],
            "SELECT id FROM t",
        ),
        (
            "view-to-table",
            &[
                "DROP VIEW vw",
                "CREATE TABLE vw (id INTEGER PRIMARY KEY, x INTEGER)",
            ][..],
            "SELECT id FROM vw",
        ),
        (
            "renamed-table",
            &[
                "ALTER TABLE t RENAME TO u",
                "CREATE TABLE t (id INTEGER PRIMARY KEY, x INTEGER)",
            ][..],
            "SELECT id FROM t",
        ),
        (
            "renamed-column-grant",
            &[
                "ALTER TABLE p RENAME TO u",
                "CREATE TABLE p (id INTEGER PRIMARY KEY, x INTEGER)",
            ][..],
            "SELECT id FROM p",
        ),
    ] {
        let got = check(&format!("sql4335-acl-{label}"), ddl, &[stmt]);
        assert!(got[0].starts_with("42501"), "{label}: {got:?}");
    }
}

/// CTAS・matview・SEQUENCE・改名後のビューによる取り直しも、旧 GRANT を引き継がない。
#[test]
fn retaken_names_of_other_kinds_do_not_inherit_old_grants() {
    let mut setup = SETUP.to_vec();
    setup.extend([
        "CREATE MATERIALIZED VIEW mv AS SELECT id, x FROM b",
        "CREATE SEQUENCE sq",
        "GRANT SELECT ON mv TO rb",
        "GRANT SELECT ON SEQUENCE sq TO rb",
        "GRANT UPDATE ON t TO rb",
    ]);
    for (label, ddl, stmt) in [
        (
            "drop-ctas",
            &["DROP TABLE t", "CREATE TABLE t AS SELECT id, x FROM b"][..],
            "SELECT id FROM t",
        ),
        (
            "rename-ctas",
            &[
                "ALTER TABLE t RENAME TO u",
                "CREATE TABLE t AS SELECT id, x FROM b",
            ][..],
            "SELECT id FROM t",
        ),
        (
            "matview-to-table",
            &[
                "DROP MATERIALIZED VIEW mv",
                "CREATE TABLE mv (id INTEGER PRIMARY KEY, x INTEGER)",
            ][..],
            "SELECT id FROM mv",
        ),
        (
            "sequence-to-table",
            &[
                "DROP SEQUENCE sq",
                "CREATE TABLE sq (id INTEGER PRIMARY KEY, x INTEGER)",
            ][..],
            "SELECT id FROM sq",
        ),
        (
            "table-to-sequence",
            &["DROP TABLE t", "CREATE SEQUENCE t"][..],
            "SELECT nextval('t')",
        ),
        (
            "renamed-table-to-view",
            &[
                "ALTER TABLE t RENAME TO u",
                "CREATE VIEW t AS SELECT id, x FROM b",
            ][..],
            "SELECT id FROM t",
        ),
    ] {
        let w = Worlds::new(&format!("sql4335-acl-{label}"), &setup, ddl);
        let want = w.oracle_run(&mut acl_session(), &[stmt]);
        let got = w.stacked_split(&mut owner_session(), &mut acl_session(), ddl, &[stmt]);
        assert_eq!(got, want, "{label}");
        assert!(got[0].starts_with("42501"), "{label}: {got:?}");
    }
}

/// ビューの列単位の権限は未対応のため、置換後も関係単位の GRANT がそのまま効くことだけを固定する。
#[test]
fn replaced_view_keeps_grants() {
    let got = check(
        "sql4335-acl-replace",
        &["CREATE OR REPLACE VIEW vw AS SELECT id, x FROM b"],
        &["SELECT id, x FROM vw"],
    );
    assert!(got[0].starts_with("ok"), "{got:?}");
}

/// 改名した表の RLS・ポリシーは、旧名を取り直した表へ効かない（所有者が読む行がオラクルと一致する）。
#[test]
fn retaken_name_does_not_inherit_the_policy() {
    let mut setup = SETUP.to_vec();
    setup.extend([
        "ALTER TABLE t ENABLE ROW LEVEL SECURITY",
        "CREATE POLICY none ON t FOR SELECT USING (id < 0)",
    ]);
    let ddl = [
        "ALTER TABLE t RENAME TO u",
        "CREATE TABLE t (id INTEGER PRIMARY KEY, x INTEGER)",
        "INSERT INTO t (id, x) VALUES (9, 9)",
    ];
    let w = Worlds::new("sql4335-acl-policy", &setup, &ddl);
    let stmts = ["SELECT id FROM t"];
    let want = w.oracle_run(&mut owner_session(), &stmts);
    let got = w.stacked_run(&mut owner_session(), &ddl, &stmts);
    assert_eq!(got, want);
    assert_eq!(got[0], "ok SELECT 1 [9]");
}

/// トリガ本体からの書き込みも、取り直した表へ旧表の GRANT を引き継がない（plpgsql の ACL の読み取り元）。
#[test]
fn trigger_body_write_does_not_inherit_old_grants() {
    let mut setup = SETUP.to_vec();
    setup.extend([
        "CREATE SCHEMA s",
        "CREATE TABLE s.tt (id INTEGER PRIMARY KEY)",
        "GRANT USAGE ON SCHEMA s TO rb",
        "GRANT INSERT ON s.tt TO rb",
        "GRANT INSERT ON t TO rb",
        "CREATE FUNCTION rec() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO t (id) VALUES (NEW.id); RETURN NEW; END $$",
        "CREATE TRIGGER tg AFTER INSERT ON s.tt FOR EACH ROW EXECUTE FUNCTION rec()",
    ]);
    let ddl = [
        "ALTER TABLE t RENAME TO u",
        "CREATE TABLE t (id INTEGER PRIMARY KEY, x INTEGER)",
    ];
    let w = Worlds::new("sql4335-acl-trigger", &setup, &ddl);
    let stmts = ["INSERT INTO s.tt (id) VALUES (3)"];
    let want = w.oracle_run(&mut acl_session(), &stmts);
    let got = w.stacked_split(&mut owner_session(), &mut acl_session(), &ddl, &stmts);
    assert_eq!(got, want);
    assert!(got[0].starts_with("42501"), "{got:?}");
}
