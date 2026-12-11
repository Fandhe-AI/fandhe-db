//! matview を道連れにする `CASCADE` の後の、消えた matview の索引名への書き込みの共有部品（SQL-80 のポインタ、Issue #4237）。
//! 設計記録: `docs/design/explicit-transaction.md`「#4237 の実装記録」。
//!
//! 世界は `sql4235_common` の `SETUP` に matview の索引を足した形。比較対象は同じ DDL を autocommit で先に確定させた世界。

use crate::sql4196_common::Kind;
use crate::sql4235_common::{CASCADE_TABLE, CASCADE_VIEW_DIRECT, CASCADE_VIEW_VIA_VIEW};

/// 世界の構築文（`sql4235_common::SETUP` と同形の表・ビュー・matview に、matview の索引を足したもの）。
pub(crate) const WORLD: &[&str] = &[
    "CREATE TABLE t (id INTEGER PRIMARY KEY, body TEXT)",
    "CREATE TABLE u (id INTEGER PRIMARY KEY, body TEXT)",
    "INSERT INTO t (id, body) VALUES (1, 'a'), (2, 'b')",
    "INSERT INTO u (id, body) VALUES (7, 'x'), (8, 'y')",
    "CREATE VIEW v AS SELECT id, body FROM t",
    "CREATE VIEW dep AS SELECT id FROM v",
    "CREATE VIEW vu AS SELECT id FROM u",
    "CREATE MATERIALIZED VIEW mv AS SELECT id FROM t",
    "CREATE MATERIALIZED VIEW mvv AS SELECT id FROM v",
    "CREATE MATERIALIZED VIEW mvd AS SELECT id FROM dep",
    "CREATE MATERIALIZED VIEW mvu AS SELECT id FROM u",
    "CREATE UNIQUE INDEX mv_uidx ON mv (id)",
    "CREATE INDEX mvv_idx ON mvv (id)",
    "CREATE INDEX mvd_idx ON mvd (id)",
    "CREATE INDEX mvu_idx ON mvu (id)",
];

macro_rules! kind {
    ($name:expr, $cascade:expr) => {
        Kind {
            name: $name,
            setup: WORLD,
            ddl: &[$cascade],
            probe: "SELECT id FROM u ORDER BY id",
            old_probe: "SELECT id FROM mvu ORDER BY id",
        }
    };
}

pub(crate) const K_DIRECT: Kind = kind!("idx-direct", CASCADE_VIEW_DIRECT);
pub(crate) const K_VIA: Kind = kind!("idx-via", CASCADE_VIEW_VIA_VIEW);
pub(crate) const K_TABLE: Kind = kind!("idx-table", CASCADE_TABLE);

/// `(形, Kind, CASCADE, 消える索引名)`。
pub(crate) const FORMS: [(&str, &Kind, &str, &[&str]); 3] = [
    (
        "drop-view-direct",
        &K_DIRECT,
        CASCADE_VIEW_DIRECT,
        &["mvv_idx", "mvd_idx"],
    ),
    (
        "drop-view-via-view",
        &K_VIA,
        CASCADE_VIEW_VIA_VIEW,
        &["mvd_idx"],
    ),
    (
        "drop-table",
        &K_TABLE,
        CASCADE_TABLE,
        &["mv_uidx", "mvv_idx", "mvd_idx"],
    ),
];

/// 全形で生き残る索引（対照）。
pub(crate) const SURVIVING_INDEX: &str = "mvu_idx";

/// 索引名 `{x}` への書き込み文。
pub(crate) const STMTS: &[&str] = &[
    "INSERT INTO {x} (id) VALUES (1)",
    "UPDATE {x} SET id = 2",
    "DELETE FROM {x}",
    "DELETE FROM {x} WHERE id = 1",
    "COPY {x} (id) FROM STDIN\n1\n",
    "EXPLAIN INSERT INTO {x} (id) VALUES (1)",
    "EXPLAIN DELETE FROM {x}",
];

pub(crate) fn stmt(tpl: &str, x: &str) -> String {
    tpl.replace("{x}", x)
}
