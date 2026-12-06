//! `sql3821_*` 共通の部品（Issue #3821。SQL-80 のポインタ。設計記録: `docs/design/explicit-transaction.md`
//! 「#3821 の実装記録」）。DDL を積んだ Tx の列別名つき・`WITH CHECK OPTION` つき `CREATE VIEW` を、入口別・主体別に、
//! 同じ DDL を autocommit で確定させた世界（オラクル）と比べるための世界・ケース表・観測を持つ。

use engine::core::EngineCore;
use engine::sql::SqlOutcome;

use crate::sql3737_common::rows_text;
use crate::sql3746_common::new_core;
use crate::sql3746_common::shown;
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

/// 先行する DDL は SCHEMA の DDL を含まない（含むと事前検査が固定文言で閉じるため）。
pub(crate) const CASES: &[Case] = &[
    (
        "alias after sequence",
        &["CREATE SEQUENCE zz"],
        "CREATE VIEW v (a, b) AS SELECT id, n FROM t",
        None,
    ),
    (
        "alias over table created in tx",
        &["CREATE TABLE w (id BIGINT PRIMARY KEY, k BIGINT)"],
        "CREATE VIEW v (a, b) AS SELECT id, k FROM w",
        None,
    ),
    (
        "alias over added column",
        &["ALTER TABLE t ADD COLUMN z BIGINT"],
        "CREATE VIEW v (a, b, c) AS SELECT id, n, z FROM t",
        None,
    ),
    (
        "too many aliases after add column",
        &["ALTER TABLE t ADD COLUMN z BIGINT"],
        "CREATE VIEW v (a, b, c, d) AS SELECT id, n, z FROM t",
        Some("42601"),
    ),
    (
        "too many aliases",
        &["CREATE SEQUENCE zz"],
        "CREATE VIEW v (a, b, c) AS SELECT id, n FROM t",
        Some("42601"),
    ),
    (
        "duplicate aliases",
        &["CREATE SEQUENCE zz"],
        "CREATE VIEW v (a, a) AS SELECT id, n FROM t",
        Some("42701"),
    ),
    (
        "alias over dropped column",
        &["ALTER TABLE t DROP COLUMN n"],
        "CREATE VIEW v (a, b) AS SELECT id, n FROM t",
        None,
    ),
    (
        "check option over added column",
        &["ALTER TABLE t ADD COLUMN z BIGINT"],
        "CREATE VIEW v AS SELECT id, n, z FROM t WHERE z > 0 WITH CHECK OPTION",
        None,
    ),
    (
        "check option over dropped column",
        &["ALTER TABLE t DROP COLUMN n"],
        "CREATE VIEW v AS SELECT id FROM t WHERE n > 0 WITH CHECK OPTION",
        Some("42703"),
    ),
    (
        "check option local",
        &["CREATE SEQUENCE zz"],
        "CREATE VIEW v AS SELECT id, n FROM t WHERE n > 0 WITH LOCAL CHECK OPTION",
        None,
    ),
    (
        "check option cascaded",
        &["CREATE SEQUENCE zz"],
        "CREATE VIEW v AS SELECT id, n FROM t WHERE n > 0 WITH CASCADED CHECK OPTION",
        None,
    ),
    (
        "alias over dropped table",
        &["DROP TABLE u"],
        "CREATE VIEW v (a, b) AS SELECT id, m FROM u",
        Some("42P01"),
    ),
];

const TENANTS: &[(&str, i64)] = &[("alice", 0), ("bob", 1000), ("carol", 2000)];

/// 共有の表 `t (id, n)`（id 1・2）と `u (id, m)`（id 3）を持つ。`others` が真なら bob・carol も同名の表を
/// 別の行で持ち、bob だけが SCHEMA `bobonly` と表 `bobonly.t` を持つ。
pub(crate) fn world(label: &str, others: bool) -> (EngineCore, CleanupGuard) {
    let (core, g) = new_core(label);
    for (tenant, base) in TENANTS {
        if *tenant != "alice" && !others {
            continue;
        }
        // 既定の SCHEMA の表は全テナントで共有され、行がテナントで分かれる。
        let mut qs = Vec::new();
        if *tenant == "alice" {
            qs.push("CREATE TABLE t (id BIGINT PRIMARY KEY, n BIGINT)".to_string());
            qs.push("CREATE TABLE u (id BIGINT PRIMARY KEY, m BIGINT)".to_string());
        }
        qs.push(format!(
            "INSERT INTO t (id, n) VALUES ({}, 10), ({}, 20)",
            base + 1,
            base + 2
        ));
        qs.push(format!("INSERT INTO u (id, m) VALUES ({}, 30)", base + 3));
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

/// テナントの確定済みの状態の断面。`SELECT * FROM v` の列と行・`t` の行・同名の再作成の応答（世界を変えるため最後に探る）。
pub(crate) fn state(core: &EngineCore, tenant: &str) -> String {
    let v = match auto_as(core, tenant, "SELECT * FROM v") {
        Ok(SqlOutcome::Query(q)) => format!("cols={:?} rows=[{}]", q.columns, rows_text(&q)),
        other => shown(&other),
    };
    let recreate = shown(&auto_as(core, tenant, "CREATE VIEW v AS SELECT id FROM t"));
    format!(
        "v={v} t={:?} recreate={recreate}",
        ids_of(core, tenant, "t")
    )
}

/// 先行 DDL の残存の探り: `t` の列・表 `w` の有無・SEQUENCE `zz` の有無（世界を変えるため `state` の後に呼ぶ）。
pub(crate) fn residue(core: &EngineCore, tenant: &str) -> String {
    let t = match auto_as(core, tenant, "SELECT * FROM t") {
        Ok(SqlOutcome::Query(q)) => format!("{:?}", q.columns),
        other => shown(&other),
    };
    let w = shown(&auto_as(core, tenant, "SELECT * FROM w"));
    let zz = shown(&auto_as(core, tenant, "CREATE SEQUENCE zz"));
    format!("t={t} w={w} zz={zz}")
}
