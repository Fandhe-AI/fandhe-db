//! `sql3826_*` 共通の部品（Issue #3826。SQL-80・TABLE-41 のポインタ。設計記録: `docs/design/explicit-transaction.md`
//! 「#3826 の実装記録」）。本文がビューを指す `CREATE VIEW`・`CREATE OR REPLACE VIEW` を DDL を積んだ Tx で流す世界を、
//! 同じ DDL を autocommit で確定させた世界（オラクル）と比べるための世界・ケース表・観測を持つ。

use engine::core::EngineCore;
use engine::sql::SqlOutcome;

use crate::sql3737_common::rows_text;
use crate::sql3746_common::{new_core, shown, tx_as, tx_ok};
pub(crate) use crate::sql4029_common::{
    auto_as, auto_ok_as, begin_alice, ids_of, implicit, run_stmt, shown_tx, Entry,
};
use crate::temp_db::CleanupGuard;

/// (ケース名, 先行する DDL, 1 文, 期待する SQLSTATE（成功は None）)
pub(crate) type Case = (
    &'static str,
    &'static [&'static str],
    &'static str,
    Option<&'static str>,
);

const SEQ: &str = "CREATE SEQUENCE zz";
const BASE1: &str = "CREATE VIEW base1 AS SELECT id, n FROM t";
const BASE2: &str = "CREATE VIEW base2 AS SELECT id, n FROM base1";

/// 先行する DDL は SCHEMA・関数の DDL を含まない（含むと事前検査が固定文言で閉じるため）。
pub(crate) const CASES: &[Case] = &[
    (
        "plain over view made in tx",
        &[BASE1],
        "CREATE VIEW x AS SELECT id, n FROM base1",
        None,
    ),
    (
        "alias over view made in tx",
        &[BASE1],
        "CREATE VIEW x (a, b) AS SELECT id, n FROM base1",
        None,
    ),
    (
        "check option over view made in tx",
        &[BASE1],
        "CREATE VIEW x AS SELECT id, n FROM base1 WHERE n > 0 WITH CHECK OPTION",
        None,
    ),
    (
        "local check option over view made in tx",
        &[BASE1],
        "CREATE VIEW x AS SELECT id, n FROM base1 WHERE n > 0 WITH LOCAL CHECK OPTION",
        None,
    ),
    (
        "cascaded check option over view made in tx",
        &[BASE1],
        "CREATE VIEW x AS SELECT id, n FROM base1 WHERE n > 0 WITH CASCADED CHECK OPTION",
        None,
    ),
    (
        "alias over committed view",
        &[SEQ],
        "CREATE VIEW x (a, b) AS SELECT id, n FROM v",
        None,
    ),
    (
        "check option over committed view",
        &[SEQ],
        "CREATE VIEW x AS SELECT id, n FROM v WHERE n > 0 WITH CHECK OPTION",
        None,
    ),
    (
        "alias over committed view of view",
        &[SEQ],
        "CREATE VIEW x (a, b) AS SELECT id, n FROM w2",
        None,
    ),
    (
        "alias over view of view made in tx",
        &[BASE1, BASE2],
        "CREATE VIEW x (a, b) AS SELECT id, n FROM base2",
        None,
    ),
    (
        "too many aliases over view",
        &[BASE1],
        "CREATE VIEW x (a, b, c) AS SELECT id, n FROM base1",
        Some("42601"),
    ),
    (
        "duplicate aliases over view",
        &[BASE1],
        "CREATE VIEW x (a, a) AS SELECT id, n FROM base1",
        Some("42701"),
    ),
    (
        "existing name over view",
        &[BASE1],
        "CREATE VIEW v (a, b) AS SELECT id, n FROM base1",
        Some("42P07"),
    ),
    (
        "replace body over view made in tx",
        &[BASE1],
        "CREATE OR REPLACE VIEW v AS SELECT id, n FROM base1",
        None,
    ),
    (
        "replace new over committed view",
        &[SEQ],
        "CREATE OR REPLACE VIEW fresh AS SELECT id, n FROM v",
        None,
    ),
    (
        "replace old body over view",
        &[SEQ],
        "CREATE OR REPLACE VIEW w2 AS SELECT id, n FROM t",
        None,
    ),
    (
        "replace alias over view made in tx",
        &[BASE1],
        "CREATE OR REPLACE VIEW v (a, b) AS SELECT id, n FROM base1",
        Some("42P16"),
    ),
    (
        "replace cycle through view made in tx",
        &[
            "CREATE VIEW a AS SELECT id, n FROM t",
            "CREATE VIEW b AS SELECT id, n FROM a",
        ],
        "CREATE OR REPLACE VIEW a AS SELECT id, n FROM b",
        Some("42P17"),
    ),
    (
        "replace cycle through committed views",
        &[SEQ],
        "CREATE OR REPLACE VIEW v AS SELECT id, n FROM w2",
        Some("42P17"),
    ),
    (
        "replace self reference",
        &[SEQ],
        "CREATE OR REPLACE VIEW v AS SELECT id, n FROM v",
        Some("42P17"),
    ),
    (
        "replace drops column derived through view",
        &[SEQ],
        "CREATE OR REPLACE VIEW w2 AS SELECT id FROM v",
        Some("42P16"),
    ),
    (
        "replace renames column derived through view",
        &[SEQ],
        "CREATE OR REPLACE VIEW w2 AS SELECT id, m FROM u",
        Some("42P16"),
    ),
    (
        "replace appends column after add column",
        &["ALTER TABLE t ADD COLUMN z BIGINT"],
        "CREATE OR REPLACE VIEW w2 AS SELECT id, n, z FROM t",
        None,
    ),
];

const TENANTS: &[(&str, i64)] = &[("alice", 0), ("bob", 1000), ("carol", 2000)];

/// 共有の表 `t (id, n)`（id 1・2）・`u`・確定済みのビュー `v`（`t` を指す）と `w2`（`v` を指す）を持つ。`others` が真なら
/// bob・carol も同名の表に別の行を持ち、bob だけが SCHEMA `bobonly` と表 `bobonly.t` を持つ。
pub(crate) fn world(label: &str, others: bool) -> (EngineCore, CleanupGuard) {
    let (core, g) = new_core(label);
    for (tenant, base) in TENANTS {
        if *tenant != "alice" && !others {
            continue;
        }
        let mut qs = Vec::new();
        if *tenant == "alice" {
            qs.push("CREATE TABLE t (id BIGINT PRIMARY KEY, n BIGINT)".to_string());
            qs.push("CREATE TABLE u (id BIGINT PRIMARY KEY, m BIGINT)".to_string());
            qs.push("CREATE VIEW v AS SELECT id, n FROM t".to_string());
            qs.push("CREATE VIEW w2 AS SELECT id, n FROM v".to_string());
        }
        qs.push(format!(
            "INSERT INTO t (id, n) VALUES ({}, 10), ({}, 20)",
            base + 1,
            base + 2
        ));
        for q in qs {
            auto_ok_as(&core, tenant, &q);
        }
    }
    if others {
        auto_ok_as(&core, "bob", "CREATE SCHEMA bobonly");
        auto_ok_as(
            &core,
            "bob",
            "CREATE TABLE bobonly.t (id BIGINT PRIMARY KEY)",
        );
        auto_ok_as(&core, "bob", "INSERT INTO bobonly.t (id) VALUES (777)");
    }
    (core, g)
}

/// 観測するビュー名。
const PROBES: &[&str] = &["x", "v", "w2", "fresh", "a", "b", "base1", "base2"];

fn view_text(core: &EngineCore, tenant: &str, name: &str) -> String {
    match auto_as(
        core,
        tenant,
        &format!("SELECT * FROM {name} ORDER BY id LIMIT 1000"),
    ) {
        Ok(SqlOutcome::Query(q)) => format!("cols={:?} rows=[{}]", q.columns, rows_text(&q)),
        other => shown(&other),
    }
}

/// テナントの確定済みの状態の断面。各ビューの列と行・`t` の行。
pub(crate) fn state(core: &EngineCore, tenant: &str) -> String {
    let mut out = String::new();
    for name in PROBES {
        out.push_str(&format!("{name}={} ", view_text(core, tenant, name)));
    }
    out.push_str(&format!("t={:?}", ids_of(core, tenant, "t")));
    out
}

/// 対象（DDL を積んだ Tx）かオラクル（DDL を確定させた世界の DDL なし Tx）で 1 文を流した観測の列
/// （文の結果・`COMMIT` の結果・確定後の状態）。
pub(crate) fn observe(
    case: &Case,
    entry: Entry,
    target: bool,
    label: &str,
    others: bool,
) -> Vec<String> {
    let (_name, setups, stmt, _) = case;
    let (core, _g) = world(label, others);
    if !target {
        for d in *setups {
            auto_ok_as(&core, "alice", d);
        }
    }
    let (mut session, mut txn) = begin_alice(&core);
    if target {
        for d in *setups {
            tx_ok(&core, &mut session, &mut txn, d);
        }
    }
    let r = run_stmt(&core, &mut session, &mut txn, entry, stmt, None);
    let mut out = vec![shown_tx(&r, &txn)];
    let c = tx_as(&core, "alice", &mut session, &mut txn, "COMMIT");
    out.push(shown(&c));
    out.push(state(&core, "alice"));
    out
}
