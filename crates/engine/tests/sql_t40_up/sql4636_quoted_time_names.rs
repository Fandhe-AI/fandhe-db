//! 引用付きの日時の語は名前、裸の同じ語は値（SQL-37 のポインタ。Issue #4636）。名前だけを使う形の一致は
//! [`crate::sql4609_quoted_names`] が確かめ、ここでは名前と値が同じ文に並ぶ形を固定する。

use crate::sql3748_common::{new_core, session_for, tx_as, verdict, wire_ext};
use crate::sql4609_quoted_names::TIME_NAMES;

/// 列の値は `stored`。値の語はそれ以外になる。`{n}` は引用付きの名前、`{w}` は裸の語。
const MIXED: &[&str] = &[
    "SELECT {n}, {w} FROM c",
    "SELECT {n}, {w} FROM c WHERE {n} = 'stored' AND {w} IS NOT NULL",
    "SELECT {n}, {w} FROM c ORDER BY {n}, {w}",
    "SELECT max({n}), max({w}) FROM c",
    "SELECT max({n}), max({w}) FROM c UNION ALL SELECT max({n}), max({w}) FROM c",
    "SELECT {n}, {w} FROM c UNION SELECT {n}, {w} FROM c",
    "SELECT {n}, {w} FROM (SELECT {n} FROM c) q",
    "SELECT a.{w}, {w} FROM c a JOIN c b ON a.id = b.id",
    "SELECT {n}, row_number() OVER (ORDER BY {n}, {w}), {w} FROM c",
    "UPDATE c SET {n} = 'stored' WHERE {w} IS NOT NULL RETURNING {n}, {w} USING OPERATION_ID 'm1'",
    "UPDATE c SET {n} = src.x FROM src WHERE c.id = src.id AND {w} IS NOT NULL RETURNING c.{w}, {w} USING OPERATION_ID 'm2'",
    "DELETE FROM c WHERE {n} = 'none' AND {w} IS NULL RETURNING {n}, {w} USING OPERATION_ID 'm3'",
];

fn run(name: &str, extended: bool) -> Vec<String> {
    let (core, _g) = new_core(&format!("sql4636-mixed-{name}-{extended}"));
    let mut s = session_for("alice");
    let mut txn = core.new_session_transaction();
    let quoted = format!("\"{name}\"");
    let setup = [
        "CREATE TABLE c (id BIGINT PRIMARY KEY, {n} TEXT)",
        "INSERT INTO c (id, {n}) VALUES (1, 'stored') USING OPERATION_ID 's1'",
        "CREATE TABLE src (id BIGINT PRIMARY KEY, x TEXT)",
        "INSERT INTO src (id, x) VALUES (1, 'stored') USING OPERATION_ID 's2'",
    ];
    for sql in setup {
        let sql = sql.replace("{n}", &quoted);
        let r = tx_as(&core, "alice", &mut s, &mut txn, &sql);
        assert!(r.is_ok(), "{sql}: {r:?}");
    }
    MIXED
        .iter()
        .map(|t| {
            let sql = t.replace("{n}", &quoted).replace("{w}", name);
            // 修飾した列は名前。
            let sql = sql.replace(&format!(".{quoted}"), &format!(".{name}"));
            let r = if extended {
                wire_ext(&core, "alice", &mut s, &mut txn, &sql)
            } else {
                tx_as(&core, "alice", &mut s, &mut txn, &sql)
            };
            verdict(&r)
        })
        .collect()
}

/// 列の値は `stored` の 1 つ、値の語はそれ以外。`current_time`（timetz）と、名前しか受けない位置の
/// 裸の語は拒否になる。どちらも同名の列の値を返さないことを確かめる。
#[test]
// intentional: docs/design/datetime-scalar-functions.md
fn a_quoted_name_and_the_bare_value_stay_apart() {
    let mut bad = Vec::new();
    for name in TIME_NAMES {
        for extended in [false, true] {
            for (template, got) in MIXED.iter().zip(run(name, extended)) {
                // 修飾名（`a.{w}`・`c.{w}`）は列。
                let name_only = template.starts_with("SELECT a.{w}")
                    || template.contains("c.{w}")
                    || template.contains("OVER (ORDER BY {n}, {w})");
                // `a.{w}, {w}` の裸の語は、結合では列名として読むので曖昧になる。
                let ambiguous = template.starts_with("SELECT a.{w}") && got.starts_with("42702|");
                let ok = if ambiguous {
                    true
                } else if got.starts_with("0A000|") {
                    name_only || name == "current_time"
                } else {
                    !got.contains('|')
                        && !got.contains("Text(\"stored\"), Text(\"stored\")")
                        && (got.contains("Text(\"stored\")") || got.contains("rows: []"))
                };
                if !ok {
                    bad.push(format!("{name} extended={extended}: {template} => {got}"));
                }
            }
        }
    }
    assert!(bad.is_empty(), "{bad:#?}");
}

/// トリガの `WHEN` は、値の位置の裸の日時の語を現在時刻の式として拒否する（精度つきの形も同じ）。
#[test]
// intentional: docs/design/datetime-scalar-functions.md
fn trigger_when_rejects_bare_time_words() {
    let (core, _g) = new_core("sql4636-trigger-when");
    let mut s = session_for("alice");
    let mut txn = core.new_session_transaction();
    for sql in [
        "CREATE SCHEMA s",
        "CREATE TABLE s.t (id BIGINT PRIMARY KEY, d DATE)",
        "CREATE FUNCTION trg() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END $$",
    ] {
        let r = tx_as(&core, "alice", &mut s, &mut txn, sql);
        assert!(r.is_ok(), "{sql}: {r:?}");
    }
    // 対照: 語を含まない条件は作成できる（拒否が条件の語によることを示す）。
    let ok = tx_as(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "CREATE TRIGGER ok BEFORE INSERT ON s.t FOR EACH ROW WHEN (NEW.d IS NULL) EXECUTE FUNCTION trg()",
    );
    assert!(ok.is_ok(), "{ok:?}");
    const BARE: &str = "0A000|feature not supported: trigger WHEN conditions must reference columns as NEW.<column> or OLD.<column>";
    const CALL: &str =
        "0A000|feature not supported: trigger WHEN conditions may only call built-in functions";
    let mut cases: Vec<(String, &str)> = TIME_NAMES
        .iter()
        .map(|w| (format!("NEW.d::text < {w}"), BARE))
        .collect();
    for w in [
        "current_time",
        "current_timestamp",
        "localtime",
        "localtimestamp",
    ] {
        cases.push((format!("{w}(3) IS NOT NULL"), CALL));
    }
    // 裸の `current_user` 等も、同じ入口で従来の文言のまま拒否する。
    cases.push((
        "NEW.id = current_user".to_string(),
        "0A000|feature not supported: current_user and similar values are not supported in this context",
    ));
    let mut bad = Vec::new();
    for (i, (cond, want)) in cases.iter().enumerate() {
        let sql = format!(
            "CREATE TRIGGER g{i} BEFORE INSERT ON s.t FOR EACH ROW WHEN ({cond}) EXECUTE FUNCTION trg()"
        );
        let got = verdict(&tx_as(&core, "alice", &mut s, &mut txn, &sql));
        if got != *want {
            bad.push(format!("{cond} => {got}"));
        }
    }
    assert!(bad.is_empty(), "{bad:#?}");
}

/// 定数式（`VALUES`・`DEFAULT`）の引用付きの語は、普通の名前 `"zz"` と同じ結果になる。裸の語は値の扱いの
/// まま。PL/pgSQL の同名の変数は `VALUES` に書ける。
#[test]
// intentional: docs/design/datetime-scalar-functions.md
fn constant_expressions_read_a_quoted_name_as_a_name() {
    const TEMPLATES: &[&str] = &[
        "INSERT INTO d (id, v) VALUES (2, {w}) USING OPERATION_ID 'k2'",
        "INSERT INTO d (id, v) VALUES (3, ({w})) USING OPERATION_ID 'k3'",
        "INSERT INTO d (id, v) VALUES (4, upper({w})) USING OPERATION_ID 'k4'",
        "CREATE TABLE e1 (id BIGINT PRIMARY KEY, x TEXT DEFAULT {w})",
        "CREATE TABLE e2 (id BIGINT PRIMARY KEY, x TEXT DEFAULT ({w}))",
    ];
    let mut bad = Vec::new();
    for name in TIME_NAMES {
        let (core, _g) = new_core(&format!("sql4636-const-{name}"));
        let mut s = session_for("alice");
        let mut txn = core.new_session_transaction();
        let r = tx_as(
            &core,
            "alice",
            &mut s,
            &mut txn,
            "CREATE TABLE d (id BIGINT PRIMARY KEY, v TEXT)",
        );
        assert!(r.is_ok(), "{r:?}");
        let mut run = |sql: String| verdict(&tx_as(&core, "alice", &mut s, &mut txn, &sql));
        let quoted = format!("\"{name}\"");
        for template in TEMPLATES {
            let got = run(template.replace("{w}", &quoted));
            if !got.starts_with("42703|") {
                bad.push(format!("quoted {name}: {template} => {got}"));
            }
        }
        // 裸の語は名前にならない。単独の要素は現在時刻の関数の経路、式の中は `42601`。
        for template in &TEMPLATES[1..3] {
            let got = run(template.replace("{w}", name));
            if !got.starts_with("42601|") {
                bad.push(format!("bare {name}: {template} => {got}"));
            }
        }
        let create = format!(
            "CREATE FUNCTION f() RETURNS int LANGUAGE plpgsql AS 'DECLARE {quoted} int := 7; \
             BEGIN INSERT INTO d (id, v) VALUES (9, ''a'') ON CONFLICT DO NOTHING; \
             INSERT INTO d (id, v) VALUES ({quoted} + 3, ''b''); RETURN ({quoted}); END'"
        );
        for (sql, want) in [(create, ""), ("SELECT f()".to_string(), "SignedInteger(7)")] {
            let got = run(sql.clone());
            if got.contains('|') || !got.contains(want) {
                bad.push(format!("{sql} => {got}"));
            }
        }
        let got = run("SELECT v FROM d WHERE id = 10".to_string());
        if !got.contains("Text(\"b\")") {
            bad.push(format!("{name}: variable value not used => {got}"));
        }
    }
    assert!(bad.is_empty(), "{bad:#?}");
}
