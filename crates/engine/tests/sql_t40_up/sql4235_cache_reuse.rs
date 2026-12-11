//! matview を道連れにする `CASCADE` を積んだ Tx の ROLLBACK・COMMIT・中断の後で、テーブル世代を鍵にするキャッシュが
//! Tx 内の内容を別セッション・他テナントへ漏らさないことの固定（SQL-80 のポインタ、Issue #4235。手本は
//! `sql4197_recreate_cache_reuse.rs`）。設計記録: `docs/design/explicit-transaction.md`「#4235 の実装記録」。
//!
//! 世代番号の再利用は、Tx が進めた回数より多い autocommit の書き込みで作る。比較対象は同じ書き込みだけを Tx 無しで流した世界。
//! 順位は絶対値で固定する。回数で位置を決めるため時間に依存せず、束ねてよい。HNSW のキャッシュは対象外。

use engine::core::EngineCore;
use engine::interrupt::install_fire_after_checks_counting_immediate;

use crate::sql3737_common::{probe_auto, probe_in_tx};
use crate::sql3746_common::*;

const KNN: &str = "SELECT id FROM t ORDER BY embedding <#> '[1.0, 0.0]' LIMIT 4";
const MV: &str = "SELECT id FROM mv ORDER BY id";
const CASCADE: &str = "DROP TABLE t CASCADE";
/// Tx 内で順位を変える書き込み。
const TX_WRITE: &str = "UPDATE t SET embedding = '[-9.0, 0.0]' WHERE id = 3";
/// 世代番号を進める autocommit の書き込み（Tx が進めた回数より多い）。
const REUSE: [&str; 4] = [
    "UPDATE t SET embedding = '[-1.0, 0.0]' WHERE id = 2",
    "UPDATE t SET embedding = '[0.0, 1.0]' WHERE id = 2",
    "UPDATE t SET embedding = '[0.0, 2.0]' WHERE id = 2",
    "UPDATE t SET embedding = '[0.0, 1.0]' WHERE id = 2",
];
const ALICE_RANK: &str = "3;1;2";
const BOB_RANK: &str = "3;2;1";
/// TX_WRITE の後の Tx 内の alice の順位。
const TX_RANK: &str = "1;2;3";

fn world(label: &str) -> (EngineCore, crate::temp_db::CleanupGuard) {
    let (core, g) = new_core(label);
    for q in [
        "CREATE TABLE t (id BIGINT PRIMARY KEY, embedding VECTOR(2) NOT NULL, tag TEXT)",
        "CREATE MATERIALIZED VIEW mv AS SELECT id FROM t",
    ] {
        auto_ok_as(&core, "alice", q);
    }
    for (tenant, rows) in [
        (
            "alice",
            [(1, "[1.0, 0.0]"), (2, "[0.0, 1.0]"), (3, "[5.0, 5.0]")],
        ),
        (
            "bob",
            [(11, "[0.0, 1.0]"), (12, "[1.0, 0.0]"), (13, "[2.0, 2.0]")],
        ),
    ] {
        let mut s = ddl_session();
        assert!(s.bind_resolution_tenant(tenant));
        for (id, v) in rows {
            core.execute_sql_in_session(
                &ctx(tenant),
                &mut s,
                &format!(
                    "INSERT INTO t (id, embedding, tag) VALUES ({id}, '{v}', '{tenant}-t{id}') \
                     USING OPERATION_ID '{tenant}{id}'"
                ),
            )
            .unwrap_or_else(|e| panic!("{tenant}: {e:?}"));
        }
    }
    (core, g)
}

/// 3 テナントの KNN の順位（bob の id は 10 を引く）と alice の matview の読み。
fn seen(core: &EngineCore) -> Vec<String> {
    let rank = |tenant: &str| {
        probe_auto(core, tenant, KNN)
            .split(';')
            .map(|id| match id.parse::<u32>() {
                Ok(v) if v > 10 => (v - 10).to_string(),
                _ => id.to_string(),
            })
            .collect::<Vec<_>>()
            .join(";")
    };
    vec![
        rank("alice"),
        rank("bob"),
        rank("carol"),
        probe_auto(core, "alice", MV),
    ]
}

fn baseline(core: &EngineCore) -> Vec<String> {
    let v = seen(core);
    assert_eq!(v[0], ALICE_RANK);
    assert_eq!(v[1], BOB_RANK);
    assert_eq!(v[2], "");
    v
}

fn warm(core: &EngineCore) -> Vec<String> {
    let b = baseline(core);
    let before = core.sql_arena_cache_stats();
    assert_eq!(seen(core), b);
    let after = core.sql_arena_cache_stats();
    assert!(after.hits > before.hits, "{before:?} -> {after:?}");
    b
}

fn no_foreign(v: &[String]) {
    for o in [&v[0], &v[3]] {
        assert!(!o.contains("bob") && !o.contains("carol"), "{o}");
    }
}

fn reuse_matches_oracle(core: &EngineCore, oracle: &EngineCore, base: &[String]) {
    for (i, q) in REUSE.iter().enumerate() {
        auto_ok_as(core, "alice", q);
        auto_ok_as(oracle, "alice", q);
        let got = seen(core);
        assert_eq!(got, seen(oracle), "reuse {i}");
        no_foreign(&got);
        assert_eq!(got[2], base[2]);
        if i == REUSE.len() - 1 {
            assert_eq!(got, base, "final");
        }
    }
}

/// A: CASCADE と書き込みを積んで ROLLBACK。Tx 内の読みはキャッシュに載らず、世代番号を再び踏む autocommit の書き込みの後も
/// 比較対象の世界と一致し、Tx 内の順位は出ない。
#[test]
fn rollback_leaves_no_trace_in_caches() {
    let (core, _g) = world("sql4235-ca");
    let (oracle, _go) = world("sql4235-ca-o");
    let base = warm(&core);
    let (mut s, mut t) = begin_session(&core, None);
    tx_ok(&core, &mut s, &mut t, TX_WRITE);
    let st = core.sql_arena_cache_stats();
    assert_eq!(probe_in_tx(&core, &mut s, &mut t, KNN), TX_RANK);
    assert_eq!(core.sql_arena_cache_stats().entries, st.entries);
    tx_ok(&core, &mut s, &mut t, CASCADE);
    assert_eq!(core.sql_arena_cache_stats().entries, st.entries);
    assert_eq!(seen(&core), base, "during tx");
    tx_ok(&core, &mut s, &mut t, "ROLLBACK");
    assert_eq!(seen(&core), base, "after ROLLBACK");
    reuse_matches_oracle(&core, &oracle, &base);
}

/// B: `DROP VIEW` 形ではなく表の CASCADE を COMMIT した後、別セッション・他テナントの読みは基準の世界と一致する。
#[test]
fn commit_is_visible_to_other_sessions_exactly_like_autocommit() {
    let (core, _g) = world("sql4235-cb");
    let (oracle, _go) = world("sql4235-cb-o");
    warm(&core);
    let (mut s, mut t) = begin_session(&core, None);
    tx_ok(&core, &mut s, &mut t, CASCADE);
    tx_ok(&core, &mut s, &mut t, "COMMIT");
    auto_ok_as(&oracle, "alice", CASCADE);
    for tenant in ["alice", "bob", "carol"] {
        assert_eq!(
            probe_auto(&core, tenant, KNN),
            probe_auto(&oracle, tenant, KNN),
            "{tenant}"
        );
        assert_eq!(
            probe_auto(&core, tenant, MV),
            probe_auto(&oracle, tenant, MV),
            "{tenant}"
        );
    }
}

/// D: CASCADE を中断して ROLLBACK した後の再利用でも、読みは比較対象の世界と一致する。
#[test]
fn cancelled_cascade_leaves_no_trace_in_caches() {
    let (core, _g) = world("sql4235-cd");
    let (oracle, _go) = world("sql4235-cd-o");
    let base = warm(&core);
    let (mut s, mut t) = begin_session(&core, None);
    tx_ok(&core, &mut s, &mut t, TX_WRITE);
    let st = core.sql_arena_cache_stats();
    assert_eq!(probe_in_tx(&core, &mut s, &mut t, KNN), TX_RANK);
    assert_eq!(core.sql_arena_cache_stats().entries, st.entries);
    {
        let _g = install_fire_after_checks_counting_immediate(0);
        let e = tx(&core, &mut s, &mut t, CASCADE).expect_err("cancelled");
        assert_eq!(e.wire_code(), "57014");
    }
    assert_eq!(seen(&core), base, "during tx");
    tx_ok(&core, &mut s, &mut t, "ROLLBACK");
    assert_eq!(seen(&core), base, "after ROLLBACK");
    reuse_matches_oracle(&core, &oracle, &base);
}
