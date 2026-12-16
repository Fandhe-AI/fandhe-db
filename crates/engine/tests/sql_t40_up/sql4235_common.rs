//! matview を道連れにする `DROP TABLE`・`DROP VIEW` の `CASCADE` の後の参照を、巻き戻し・テナント・入口・中断・世代キャッシュの
//! 各軸で固定する共有部品（SQL-80 のポインタ、Issue #4235）。設計記録: `docs/design/explicit-transaction.md`「#4235 の実装記録」。
//!
//! 世界は `sql3786_matrix` と同形。比較対象は同じ DDL を autocommit で先に確定させた世界。

use crate::sql4197_common::Shape;

pub(crate) const SETUP: &[&str] = &[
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
];

pub(crate) const CASCADE_VIEW_DIRECT: &str = "DROP VIEW v CASCADE";
pub(crate) const CASCADE_VIEW_VIA_VIEW: &str = "DROP VIEW dep CASCADE";
pub(crate) const CASCADE_TABLE: &str = "DROP TABLE t CASCADE";

/// `(名前, CASCADE, 消える matview)`。
pub(crate) const FORMS: [(&str, &str, &[&str]); 3] = [
    ("drop-view-direct", CASCADE_VIEW_DIRECT, &["mvv", "mvd"]),
    ("drop-view-via-view", CASCADE_VIEW_VIA_VIEW, &["mvd"]),
    ("drop-table", CASCADE_TABLE, &["mv", "mvv", "mvd"]),
];

/// 生存側の参照（CASCADE の後も成功する）。
pub(crate) const SURVIVING: &[&str] = &[
    "SELECT id FROM u ORDER BY id",
    "SELECT id FROM vu ORDER BY id",
    "SELECT id FROM mvu ORDER BY id",
    "SELECT count(*) FROM mvu",
    "INSERT INTO u (id, body) VALUES (9, 'z')",
    "UPDATE u SET body = 'q' WHERE id = 7",
    "DELETE FROM u WHERE id = 8",
    "INSERT INTO u (id, body) SELECT id + 100, 'm' FROM mvu",
    "EXPLAIN SELECT id FROM u",
    "EXPLAIN SELECT id FROM u WHERE id > 0",
    "TRUNCATE u",
];

/// 消えた側の参照（形によって成否が変わる。成否はオラクルとの一致で固定する）。
pub(crate) const GONE: &[&str] = &[
    "SELECT id FROM mv",
    "SELECT id FROM mvv",
    "SELECT id FROM mvd",
    "SELECT id FROM t",
    "INSERT INTO mv (id) VALUES (1)",
    "DELETE FROM mvv",
    "TRUNCATE mvd",
    "EXPLAIN SELECT id FROM mv",
];

const READS: &[&str] = &[
    "SELECT id, body FROM u ORDER BY id",
    "SELECT id FROM mvu ORDER BY id",
    "SELECT id FROM mv ORDER BY id",
    "SELECT id FROM mvv ORDER BY id",
    "SELECT id FROM mvd ORDER BY id",
    "SELECT id FROM t ORDER BY id",
];

const WRITES: &[&str] = &[
    "INSERT INTO u (id, body) VALUES (90, 'z')",
    "INSERT INTO mv (id) VALUES (1)",
    "DELETE FROM mvv",
];

const OTHER_INSERT: &str = "INSERT INTO u (id, body) VALUES ({id}, 'x-{tenant}')";

const fn shape(name: &'static str, cascade: &'static str) -> Shape {
    Shape {
        name,
        world: SETUP,
        other_insert: OTHER_INSERT,
        drop: cascade,
        create: "",
        reads: READS,
        writes: WRITES,
    }
}

pub(crate) const S_VIEW_DIRECT: Shape = shape("cascade-view-direct", CASCADE_VIEW_DIRECT);
pub(crate) const S_VIEW_VIA_VIEW: Shape = shape("cascade-view-via-view", CASCADE_VIEW_VIA_VIEW);
pub(crate) const S_TABLE: Shape = shape("cascade-table", CASCADE_TABLE);

/// 中断の掃引専用。他テナントが `t` へ行を入れ、消える側のビュー・matview（v・dep・mvv・mvd）を他テナントからも観測する
/// （中断の前後で他テナントの見え方が変わらないことを非空の検査にする）。他の `sql4235_*` は上の形を使う。
const OTHER_INSERT_T: &str = "INSERT INTO t (id, body) VALUES ({id}, 'x-{tenant}')";

const READS_VIEWS: &[&str] = &[
    "SELECT id, body FROM u ORDER BY id",
    "SELECT id FROM mvu ORDER BY id",
    "SELECT id FROM mv ORDER BY id",
    "SELECT id FROM mvv ORDER BY id",
    "SELECT id FROM mvd ORDER BY id",
    "SELECT id FROM t ORDER BY id",
    "SELECT id FROM v ORDER BY id",
    "SELECT id FROM dep ORDER BY id",
    "SELECT id FROM vu ORDER BY id",
];

const fn cancel_shape(name: &'static str, cascade: &'static str) -> Shape {
    Shape {
        name,
        world: SETUP,
        other_insert: OTHER_INSERT_T,
        drop: cascade,
        create: "",
        reads: READS_VIEWS,
        writes: WRITES,
    }
}

pub(crate) const S_CANCEL_VIEW_DIRECT: Shape =
    cancel_shape("cancel-view-direct", CASCADE_VIEW_DIRECT);
pub(crate) const S_CANCEL_VIEW_VIA_VIEW: Shape =
    cancel_shape("cancel-view-via-view", CASCADE_VIEW_VIA_VIEW);
