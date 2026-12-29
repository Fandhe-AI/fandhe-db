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
                let ok = if got.starts_with("0A000|") {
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
