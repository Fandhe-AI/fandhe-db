//! `sql3769_*` の追加テスト（Issue #3769。SQL-80 のポインタ。設計記録: `docs/design/explicit-transaction.md` の
//! 「#3769 の実装記録」）が共有する部品。世界の組み立てと、DDL 済みの Tx の観測（世界 A）・同じ DDL を先に確定させた
//! 世界の Tx の観測（世界 B。オラクル）を持つ。入口・観測の簡約表示は `sql3743_common` を使う。

use engine::sql::mode::SessionState;

use crate::sql3743_common::{auto, observe_one, world, Entry, World};

pub(crate) const SETUP: [&str; 8] = [
    "CREATE TABLE t (id BIGINT PRIMARY KEY, body TEXT)",
    "CREATE TABLE u (id BIGINT PRIMARY KEY, body TEXT)",
    "CREATE TABLE w (id BIGINT PRIMARY KEY)",
    "INSERT INTO u (id, body) VALUES (1, 'a'), (2, 'b'), (3, 'c')",
    "CREATE MATERIALIZED VIEW mv AS SELECT id, body FROM u",
    "CREATE VIEW vw AS SELECT id, body FROM u",
    "CREATE VIEW vv AS SELECT id, body FROM u ORDER BY id LIMIT 2",
    "CREATE VIEW vc AS SELECT id, body FROM vw WHERE id > 1",
];

/// DDL 済みの Tx の世界 A と、同じ DDL を先に確定させた世界 B の対。`ddls` は A が Tx に積み、B が確定させる。
pub(crate) struct Pair {
    pub(crate) a: World,
    pub(crate) b: World,
    pub(crate) ddls: Vec<&'static str>,
}

pub(crate) fn operator_session(tenant: &str) -> SessionState {
    crate::sql3743_common::operator(tenant)
}

/// 世界を組む（`SETUP` の後、`committed` を確定させる）。
pub(crate) fn built(label: &str, committed: &[&str]) -> World {
    let w = world(label);
    let mut s = operator_session("alice");
    for q in SETUP.iter().chain(committed.iter()) {
        auto(&w, "alice", &mut s, q);
    }
    w
}

pub(crate) fn pair(label: &str, ddls: &[&'static str]) -> Pair {
    Pair {
        a: built(&format!("{label}-a"), &[]),
        b: built(&format!("{label}-b"), ddls),
        ddls: ddls.to_vec(),
    }
}

impl Pair {
    /// 世界 A（DDL を Tx に積む）の観測。
    pub(crate) fn observe_a(&self, entry: Entry, sql: &str) -> String {
        let mut s = operator_session("alice");
        observe_one(&self.a, "alice", entry, &mut s, &self.ddls, &[], sql)
    }

    /// 世界 B（DDL は確定済み。Tx に積まない）の観測。
    pub(crate) fn observe_b(&self, entry: Entry, sql: &str) -> String {
        let mut s = operator_session("alice");
        observe_one(&self.b, "alice", entry, &mut s, &[], &[], sql)
    }
}
