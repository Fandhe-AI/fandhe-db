//! 表・ビューの作り直し（`recreated`）の後の、列別名つき・`WITH CHECK OPTION` つきの `CREATE VIEW` と
//! `CREATE OR REPLACE VIEW`（Issue #4334。SQL-80・TABLE-41・TABLE-43 のポインタ）。作り直し後の検査は旧定義の
//! 列・別名を見ず、同じ DDL を先に確定させた世界（オラクル）と結果・SQLSTATE が一致する。

use crate::sql3737_txn_update_delete_triggers::ddl_session;
use crate::sql3782_common::Worlds;

const SETUP: &[&str] = &[
    "CREATE TABLE r (id INTEGER PRIMARY KEY, v INTEGER)",
    "CREATE TABLE b (id INTEGER PRIMARY KEY)",
    "CREATE VIEW vw (k) AS SELECT id FROM b",
    "CREATE VIEW va (p) AS SELECT id FROM b",
];

/// (先行する DDL, 1 文, 期待の先頭)
const CASES: &[(&[&str], &str, &str)] = &[
    (
        &[
            "DROP TABLE r",
            "CREATE TABLE r (id INTEGER PRIMARY KEY, w TEXT)",
        ],
        "CREATE VIEW f1 (a, b) AS SELECT id, w FROM r",
        "ok",
    ),
    (
        &[
            "DROP TABLE r",
            "CREATE TABLE r (id INTEGER PRIMARY KEY, w TEXT)",
        ],
        "CREATE VIEW f1 (a, b, c) AS SELECT id, w FROM r",
        "42601",
    ),
    (
        &[
            "DROP TABLE r",
            "CREATE TABLE r (id INTEGER PRIMARY KEY, w TEXT)",
        ],
        "CREATE VIEW f1 (a, a) AS SELECT id, w FROM r",
        "42701",
    ),
    (
        &[
            "DROP TABLE r",
            "CREATE TABLE r (id INTEGER PRIMARY KEY, w TEXT)",
        ],
        "CREATE VIEW f1 (a) AS SELECT id, v FROM r",
        "ok",
    ),
    (
        &[
            "DROP TABLE r",
            "CREATE TABLE r (id INTEGER PRIMARY KEY, w TEXT)",
        ],
        "CREATE VIEW f1 AS SELECT id, w FROM r WHERE id > 0 WITH CHECK OPTION",
        "ok",
    ),
    (
        &[
            "DROP TABLE r",
            "CREATE TABLE r (id INTEGER PRIMARY KEY, w TEXT)",
        ],
        "CREATE OR REPLACE VIEW f1 (a, b) AS SELECT id, w FROM r",
        "ok",
    ),
    (
        &[
            "DROP TABLE r",
            "CREATE TABLE r (id INTEGER PRIMARY KEY, w TEXT)",
        ],
        "CREATE OR REPLACE VIEW va AS SELECT id, w FROM r",
        "",
    ),
    (
        &[
            "DROP VIEW vw",
            "CREATE VIEW vw (m, n) AS SELECT id, id FROM b",
        ],
        "CREATE VIEW f1 (a, b) AS SELECT m, n FROM vw",
        "ok",
    ),
    (
        &[
            "DROP VIEW vw",
            "CREATE VIEW vw (m, n) AS SELECT id, id FROM b",
        ],
        "CREATE VIEW f1 (a) AS SELECT k FROM vw",
        "42601",
    ),
    (
        &[
            "DROP VIEW vw",
            "CREATE VIEW vw (m, n) AS SELECT id, id FROM b",
        ],
        "CREATE OR REPLACE VIEW vw (m, n, o) AS SELECT id, id, id FROM b",
        "",
    ),
    (
        &[
            "DROP VIEW vw",
            "CREATE VIEW vw (m, n) AS SELECT id, id FROM b",
        ],
        "CREATE OR REPLACE VIEW f2 (a, b) AS SELECT m, n FROM vw",
        "ok",
    ),
];

/// 作り直しの後の各形が、オラクルと結果・SQLSTATE まで一致し、固定文言（DDL 後の未対応）に倒れない。
#[test]
fn forms_after_a_recreate_match_the_oracle() {
    let mut bad = Vec::new();
    for (i, (ddl, stmt, want)) in CASES.iter().enumerate() {
        let w = Worlds::new(&format!("sql4334-rv-{i}"), SETUP, ddl);
        let got = w.stacked_run(&mut ddl_session(), ddl, &[stmt]).remove(0);
        let oracle = w.oracle_run(&mut ddl_session(), &[stmt]).remove(0);
        eprintln!("RV {stmt} => {got} | oracle {oracle}");
        if got != oracle || got.contains("after DDL") || !got.starts_with(want) {
            bad.push(format!("{stmt}: got {got} / oracle {oracle} / want {want}"));
        }
    }
    assert!(bad.is_empty(), "{bad:#?}");
}

/// 要素つき `CREATE SCHEMA` は、作り直しの後も従来どおり閉じたまま（固定文言の `0A000`。名前を含まない）。
#[test]
fn create_schema_with_elements_stays_closed_after_a_recreate() {
    let ddl = [
        "DROP TABLE r",
        "CREATE TABLE r (id INTEGER PRIMARY KEY, w TEXT)",
    ];
    let w = Worlds::new("sql4334-rv-schema", SETUP, &ddl);
    let q = "CREATE SCHEMA secret_s CREATE TABLE zz (id INTEGER)";
    let got = w.stacked_run(&mut ddl_session(), &ddl, &[q]).remove(0);
    assert!(got.starts_with("0A000"), "{got}");
    assert!(!got.contains("secret_s") && !got.contains("zz"), "{got}");
}
