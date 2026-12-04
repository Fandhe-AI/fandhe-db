//! `sql4048_*` の追加テスト（Issue #4048。SQL-80・SQL-76 のポインタ。設計記録: `docs/design/explicit-transaction.md` の
//! 「#4048 の実装記録」）が共有する部品。DDL 済みの明示 Tx の `EXPLAIN` の残形（#3775 の `EXPLAIN (VERBOSE)`、#3776 の
//! 具体化 CTE・再帰 CTE・CTE を入力にする JOIN、#3777 の `UPDATE ... FROM`・`DELETE ... USING`、#3778 の `MERGE`）を、
//! 中断（`57014`）と世代キャッシュの 2 方向から固定するための世界の下ごしらえ・形の定数・probe を持つ。
//!
//! 入口・簡約表示は `sql3743_common` の部品を再利用する。基準（オラクル）は「同じ DDL を autocommit で先に確定させた世界の、
//! DDL を積んでいない Tx」。

use engine::sql::mode::SessionState;
use engine::sql::transaction::{SessionTransaction, TransactionLimits};

use crate::sql3743_common::{auto, ctx, ok, operator, owner, run, shown, world_with_limits, World};

/// 同じ Tx に積む DDL（列の追加）。
pub(crate) const DDL: &str = "ALTER TABLE t ADD COLUMN extra TEXT";

/// 4 つの子の形。`(名前, 文)`。ANALYZE の形は実際に行を書くため、中断の後始末の検査対象になる。
pub(crate) const FORMS: [(&str, &str); 8] = [
    ("verbose", "EXPLAIN (VERBOSE) SELECT * FROM t"),
    (
        "verbose-dml",
        "EXPLAIN (VERBOSE) UPDATE t SET n = 1 WHERE id = 1 RETURNING extra",
    ),
    (
        "cte-materialized",
        "EXPLAIN (ANALYZE, TIMING OFF, SUMMARY OFF) WITH c AS (SELECT id, extra FROM t ORDER BY id LIMIT 2) SELECT id, extra FROM c",
    ),
    (
        "cte-recursive",
        "EXPLAIN (ANALYZE, TIMING OFF, SUMMARY OFF) WITH RECURSIVE r(x) AS (SELECT id FROM t UNION ALL SELECT x + 10 FROM r WHERE x < 30) SELECT x FROM r",
    ),
    (
        "cte-join",
        "EXPLAIN (ANALYZE, TIMING OFF, SUMMARY OFF) WITH c AS (SELECT id, extra FROM t) SELECT c.id, u.body FROM c JOIN u ON c.id = u.id",
    ),
    (
        "update-from",
        "EXPLAIN (ANALYZE, TIMING OFF, SUMMARY OFF) UPDATE t SET extra = u.body FROM u WHERE t.id = u.id RETURNING t.id",
    ),
    (
        "delete-using",
        "EXPLAIN (ANALYZE, TIMING OFF, SUMMARY OFF) DELETE FROM t USING u WHERE t.id = u.id RETURNING t.id",
    ),
    (
        "merge",
        "EXPLAIN (ANALYZE, TIMING OFF, SUMMARY OFF) MERGE INTO t USING u ON t.id = u.id \
         WHEN MATCHED AND u.body = 'del' THEN DELETE \
         WHEN MATCHED THEN UPDATE SET extra = u.body \
         WHEN NOT MATCHED THEN INSERT (id, n, body, extra) VALUES (u.id, 0, u.body, u.body) \
         RETURNING t.id",
    ),
];

pub(crate) const READ_T: &str = "SELECT id, n, body, extra FROM t ORDER BY id";
pub(crate) const READ_U: &str = "SELECT id, body FROM u ORDER BY id";

/// alice の `t`（3 行）・`u`（3 行）を作る。`ddl_committed` が真なら DDL を先に確定させる（基準の世界）。`others` が真なら
/// bob・carol も同じ表（公開表の定義は共有で行だけがテナントごと）に同じ主キーと別の値の行を持つ。
pub(crate) fn seed(w: &World, ddl_committed: bool, others: bool) {
    let mut op = operator("alice");
    for q in [
        "CREATE TABLE t (id BIGINT PRIMARY KEY, n INTEGER, body TEXT)",
        "CREATE TABLE u (id BIGINT PRIMARY KEY, body TEXT)",
        "INSERT INTO t (id, n, body) VALUES (1, 10, 'a'), (2, 20, 'b'), (3, 30, 'c') USING OPERATION_ID 'st'",
        "INSERT INTO u (id, body) VALUES (1, 'ua'), (2, 'del'), (9, 'new') USING OPERATION_ID 'su'",
    ] {
        auto(w, "alice", &mut op, q);
    }
    if ddl_committed {
        auto(w, "alice", &mut op, DDL);
    }
    if others {
        for tenant in ["bob", "carol"] {
            let mut s = operator(tenant);
            for q in [
                format!("INSERT INTO t (id, n, body) VALUES (1, 99, '{tenant}-a'), (9, 99, '{tenant}-z') USING OPERATION_ID '{tenant}-t'"),
                format!("INSERT INTO u (id, body) VALUES (1, '{tenant}-ua'), (7, '{tenant}-n') USING OPERATION_ID '{tenant}-u'"),
            ] {
                auto(w, tenant, &mut s, &q);
            }
        }
    }
}

/// bob・carol の確定済みの読み（`extra` 列は持たない）。
pub(crate) fn other_tenant_reads(w: &World, tenant: &str) -> Vec<String> {
    let mut s = operator(tenant);
    [
        "SELECT id, n, body FROM t ORDER BY id",
        READ_U,
        "SELECT count(*) FROM t",
    ]
    .iter()
    .map(|q| shown(&w.core.execute_sql_in_session(&ctx(tenant), &mut s, q)))
    .collect()
}

/// 掃引用の世界。Tx の文数の上限に当たらないよう上限を外す。
pub(crate) fn sweep_world(label: &str) -> World {
    world_with_limits(
        label,
        TransactionLimits {
            max_duration: std::time::Duration::from_secs(300),
            max_statements: u32::MAX,
        },
    )
}

pub(crate) fn owner_session() -> SessionState {
    owner("alice")
}

/// `BEGIN` し、`ddl_in_tx` が真なら DDL を同じ Tx に積む。
pub(crate) fn begin_with_ddl<'a>(
    w: &'a World,
    s: &mut SessionState,
    ddl_in_tx: bool,
) -> SessionTransaction<'a> {
    let mut t = w.core.new_session_transaction();
    ok(&w.core, "alice", s, &mut t, "BEGIN");
    if ddl_in_tx {
        let r = run(&w.core, "alice", s, &mut t, DDL);
        assert!(r.is_ok(), "DDL stage: {}", shown(&r));
    }
    t
}

/// write txn 上の走査は可視ビットマップのキャッシュを使わず `full_scan` と表示される（sql3721・sql3775〜3778 と同じ正規化）。
pub(crate) fn norm(s: String) -> String {
    s.replace("visible_bitmap_cache", "full_scan")
}

/// 文を流し、簡約表示と Tx の状態を返す（正規化済み）。
pub(crate) fn fire<'a>(
    w: &'a World,
    s: &mut SessionState,
    t: &mut SessionTransaction<'a>,
    sql: &str,
) -> String {
    let r = run(&w.core, "alice", s, t, sql);
    norm(format!("{} [{:?}]", shown(&r), t.status()))
}

/// 部分適用の検査用 probe（行・件数・列の有無）。
pub(crate) fn probes<'a>(
    w: &'a World,
    s: &mut SessionState,
    t: &mut SessionTransaction<'a>,
) -> Vec<String> {
    [
        READ_T,
        READ_U,
        "SELECT count(*) FROM t",
        "EXPLAIN (VERBOSE) SELECT * FROM t",
    ]
    .iter()
    .map(|q| norm(shown(&run(&w.core, "alice", s, t, q))))
    .collect()
}
