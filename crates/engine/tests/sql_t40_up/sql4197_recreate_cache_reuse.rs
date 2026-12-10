//! Tx 内で消した名前を作り直した後の ROLLBACK・COMMIT・`ROLLBACK TO`・中断で、テーブル世代を鍵にするキャッシュと準備済み文の版が
//! 旧定義・新定義を別セッション・他テナントへ漏らさないことの固定（SQL-80 のポインタ、Issue #4197。手本は `sql4139_public_rename_cache_reuse.rs`）。
//! 設計記録: `docs/design/explicit-transaction.md`「#4197 の実装記録」。
//!
//! 世代番号の再利用は、Tx が進めた回数より多い autocommit の書き込みで作る。比較対象は同じ DDL・書き込みを Tx 無しで流した世界。
//! 順位は絶対値で固定する。回数で位置を決めるため時間に依存せず、束ねてよい。

use std::sync::Arc;

use engine::core::EngineCore;
use engine::interrupt::install_fire_after_checks_counting_immediate;
use engine::sql::mode::SessionState;
use engine::sql::transaction::{SessionTransaction, TransactionStatus};

use crate::sql3737_common::{probe_auto, probe_in_tx};
use crate::sql3746_common::*;
use crate::sql3782_common::tag;

const KNN: &str = "SELECT id FROM t ORDER BY embedding <#> '[1.0, 0.0]' LIMIT 4";
const TAGS: &str = "SELECT tag FROM t ORDER BY id";
const WS: &str = "SELECT w FROM t ORDER BY id";
const DROP: &str = "DROP TABLE t";
const CREATE: &str = "CREATE TABLE t (id BIGINT PRIMARY KEY, embedding VECTOR(2) NOT NULL, w TEXT)";
const NEW_ROWS: [&str; 3] = [
    "INSERT INTO t (id, embedding, w) VALUES (7, '[-1.0, 0.0]', 'n7') USING OPERATION_ID 'n7'",
    "INSERT INTO t (id, embedding, w) VALUES (8, '[5.0, 5.0]', 'n8') USING OPERATION_ID 'n8'",
    "INSERT INTO t (id, embedding, w) VALUES (9, '[1.0, 0.0]', 'n9') USING OPERATION_ID 'n9'",
];
/// 世代番号を進める autocommit の書き込み（旧定義の `t` に対して。id 1・2・3 を順に動かす）。
const REUSE: [&str; 6] = [
    "UPDATE t SET embedding = '[-1.0, 0.0]' WHERE id = 3",
    "UPDATE t SET embedding = '[6.0, 6.0]' WHERE id = 3",
    "UPDATE t SET embedding = '[-2.0, 0.0]' WHERE id = 1",
    "UPDATE t SET embedding = '[7.0, 0.0]' WHERE id = 1",
    "UPDATE t SET embedding = '[0.0, 3.0]' WHERE id = 2",
    "UPDATE t SET embedding = '[0.0, 1.0]' WHERE id = 2",
];

const ALICE_RANK: &str = "3;1;2";
const BOB_RANK: &str = "3;2;1";
const NEW_RANK: &str = "8;9;7";

fn world(label: &str) -> (EngineCore, crate::temp_db::CleanupGuard) {
    let (core, g) = new_core(label);
    auto_ok_as(
        &core,
        "alice",
        "CREATE TABLE t (id BIGINT PRIMARY KEY, embedding VECTOR(2) NOT NULL, tag TEXT)",
    );
    for (tenant, rows) in [
        (
            "alice",
            [
                ("1", "[1.0, 0.0]"),
                ("2", "[0.0, 1.0]"),
                ("3", "[5.0, 5.0]"),
            ],
        ),
        (
            "bob",
            [
                ("11", "[0.0, 1.0]"),
                ("12", "[1.0, 0.0]"),
                ("13", "[2.0, 2.0]"),
            ],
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

/// 3 テナントの観測。KNN の順位（bob の id は 10 を引いて読む）と、alice の `tag`・`w` 列の読み。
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
        probe_auto(core, "alice", TAGS),
        probe_auto(core, "alice", WS),
    ]
}

fn baseline(core: &EngineCore) -> Vec<String> {
    let v = seen(core);
    assert_eq!(v[0], ALICE_RANK);
    assert_eq!(v[1], BOB_RANK);
    assert_eq!(v[2], "");
    assert!(v[3].contains("alice-t1") && !v[3].contains("bob"), "{v:?}");
    assert!(v[4].starts_with("probe failed: 42703"), "{v:?}");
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

/// 世代を鍵にするキャッシュの統計（件数と、SQL 用の lookup 回数）。
fn stats(core: &EngineCore) -> String {
    let a = core.sql_arena_cache_stats();
    format!(
        "{} {} {} {} {} {}",
        a.entries,
        a.hits,
        a.misses,
        core.visible_bitmap_cache_stats().entries,
        core.scalar_index_cache_stats().entries,
        core.prefilter_cache_stats().entries
    )
}

fn begin<'a>(core: &'a EngineCore) -> (SessionState, SessionTransaction<'a>) {
    let (mut s, t) = begin_session(core, None);
    assert!(s.bind_resolution_tenant("alice"));
    (s, t)
}

fn no_foreign(v: &[String]) {
    for o in [&v[0], &v[3], &v[4]] {
        assert!(!o.contains("bob") && !o.contains("carol"), "{o}");
    }
}

fn redefine<'a>(core: &'a EngineCore, s: &mut SessionState, t: &mut SessionTransaction<'a>) {
    tx_ok(core, s, t, DROP);
    tx_ok(core, s, t, CREATE);
    for q in NEW_ROWS {
        tx_ok(core, s, t, q);
    }
}

fn redefine_auto(core: &EngineCore) {
    auto_ok_as(core, "alice", DROP);
    auto_ok_as(core, "alice", CREATE);
    for q in NEW_ROWS {
        auto_ok_as(core, "alice", q);
    }
}

/// ケース A: ROLLBACK。Tx の中の読みはキャッシュに載らず、別セッション・他テナントは基準のまま。Tx が進めた世代番号を
/// 再び踏む autocommit の書き込みの後も、比較対象の世界と一致し、新しい定義・行は出ない。
#[test]
fn rollback_leaves_no_trace_in_caches() {
    let (core, _g) = world("sql4197-ca");
    let (oracle, _go) = world("sql4197-ca-o");
    let base = warm(&core);
    let (mut s, mut t) = begin(&core);
    redefine(&core, &mut s, &mut t);
    let st = stats(&core);
    assert_eq!(probe_in_tx(&core, &mut s, &mut t, KNN), NEW_RANK);
    assert_eq!(stats(&core), st, "tx read must not touch the caches");
    assert_eq!(seen(&core), base, "during tx");
    tx_ok(&core, &mut s, &mut t, "ROLLBACK");
    assert_eq!(seen(&core), base, "after ROLLBACK");
    for (i, q) in REUSE.iter().enumerate() {
        auto_ok_as(&core, "alice", q);
        auto_ok_as(&oracle, "alice", q);
        let got = seen(&core);
        assert_eq!(got, seen(&oracle), "reuse {i}");
        assert!(!got[0].contains('8') && !got[0].contains('9'), "{got:?}");
        assert!(got[4].starts_with("probe failed: 42703"), "{got:?}");
        no_foreign(&got);
    }
}

/// ケース A の変種: ROLLBACK の後に autocommit で同じ回数の DDL・INSERT（第 3 の定義）を流し、Tx と同じ世代番号に揃える。
/// 別セッションには第 3 の定義の行だけが返り、取り消した Tx の行は出ない。
#[test]
fn same_generation_after_rollback_shows_only_the_committed_definition() {
    let (core, _g) = world("sql4197-cv");
    warm(&core);
    let (mut s, mut t) = begin(&core);
    redefine(&core, &mut s, &mut t);
    assert_eq!(seen(&core)[0], ALICE_RANK);
    tx_ok(&core, &mut s, &mut t, "ROLLBACK");
    auto_ok_as(&core, "alice", DROP);
    auto_ok_as(
        &core,
        "alice",
        "CREATE TABLE t (id BIGINT PRIMARY KEY, embedding VECTOR(2) NOT NULL, z TEXT)",
    );
    for (id, v) in [(4, "[1.0, 0.0]"), (5, "[3.0, 3.0]"), (6, "[0.0, 1.0]")] {
        auto_ok_as(
            &core,
            "alice",
            &format!("INSERT INTO t (id, embedding, z) VALUES ({id}, '{v}', 'c{id}') USING OPERATION_ID 'c{id}'"),
        );
    }
    let got = seen(&core);
    assert_eq!(got[0], "5;4;6");
    assert!(got[4].starts_with("probe failed: 42703"), "{got:?}");
    assert_eq!(got[2], "");
    no_foreign(&got);
}

/// ケース B: COMMIT。COMMIT の前は基準のまま、後は新しい定義。2 回目の読みは新しい世代でヒットし、基準の世界と一致する。
#[test]
fn commit_binds_the_cache_to_the_new_definition() {
    let (core, _g) = world("sql4197-cb");
    let (oracle, _go) = world("sql4197-cb-o");
    let base = warm(&core);
    let (mut s, mut t) = begin(&core);
    redefine(&core, &mut s, &mut t);
    assert_eq!(seen(&core), base, "before COMMIT");
    tx_ok(&core, &mut s, &mut t, "COMMIT");
    redefine_auto(&oracle);
    let got = seen(&core);
    assert_eq!(got, seen(&oracle));
    assert_eq!(got[0], NEW_RANK);
    assert!(got[3].starts_with("probe failed: 42703"), "{got:?}");
    assert_eq!(got[4], "n7;n8;n9");
    let before = core.sql_arena_cache_stats();
    assert_eq!(seen(&core), got, "second read");
    assert!(core.sql_arena_cache_stats().hits > before.hits);
    no_foreign(&got);
}

/// ケース C: `ROLLBACK TO`。DROP の前へ戻して COMMIT すれば基準のまま。CREATE の後へ戻した Tx 内の読みは空で、DROP の後へ戻して COMMIT すればその断面（消えたまま）が確定する。
#[test]
fn rollback_to_each_point_then_commit() {
    let (core, _g) = world("sql4197-cc");
    let (oracle, _go) = world("sql4197-cc-o");
    let base = warm(&core);
    let (mut s, mut t) = begin(&core);
    tx_ok(&core, &mut s, &mut t, "SAVEPOINT a");
    redefine(&core, &mut s, &mut t);
    tx_ok(&core, &mut s, &mut t, "ROLLBACK TO a");
    assert_eq!(probe_in_tx(&core, &mut s, &mut t, KNN), ALICE_RANK);
    tx_ok(&core, &mut s, &mut t, "COMMIT");
    assert_eq!(seen(&core), base, "after COMMIT");
    for (i, q) in REUSE.iter().enumerate() {
        auto_ok_as(&core, "alice", q);
        auto_ok_as(&oracle, "alice", q);
        assert_eq!(seen(&core), seen(&oracle), "reuse {i}");
    }

    // DROP と CREATE の間・CREATE の後へ戻す。
    let (core, _g) = world("sql4197-cc2");
    warm(&core);
    let (mut s, mut t) = begin(&core);
    tx_ok(&core, &mut s, &mut t, DROP);
    tx_ok(&core, &mut s, &mut t, "SAVEPOINT b");
    tx_ok(&core, &mut s, &mut t, CREATE);
    tx_ok(&core, &mut s, &mut t, "SAVEPOINT c");
    tx_ok(&core, &mut s, &mut t, NEW_ROWS[0]);
    tx_ok(&core, &mut s, &mut t, "ROLLBACK TO c");
    assert_eq!(probe_in_tx(&core, &mut s, &mut t, KNN), "");
    tx_ok(&core, &mut s, &mut t, "ROLLBACK TO b");
    tx_ok(&core, &mut s, &mut t, "SAVEPOINT pr");
    assert!(probe_in_tx(&core, &mut s, &mut t, KNN).starts_with("probe failed: 42P01"));
    tx_ok(&core, &mut s, &mut t, "ROLLBACK TO pr");
    assert_eq!(seen(&core), baseline(&core), "during tx");
    tx_ok(&core, &mut s, &mut t, "COMMIT");
    let (oracle2, _g2) = world("sql4197-cc2-o");
    auto_ok_as(&oracle2, "alice", DROP);
    assert_eq!(seen(&core), seen(&oracle2));
    assert!(seen(&core)[0].starts_with("probe failed: 42P01"));
}

/// ケース D: 作り直しの後の KNN・INSERT を中断して `ROLLBACK TO`・再送・COMMIT。確定後は基準の世界と一致し、
/// 世代を再利用する書き込みの後も一致する。
#[test]
fn cancelled_reference_then_commit_matches_the_oracle() {
    let (core, _g) = world("sql4197-cd");
    let (oracle, _go) = world("sql4197-cd-o");
    let base = warm(&core);
    let (mut s, mut t) = begin(&core);
    redefine(&core, &mut s, &mut t);
    tx_ok(&core, &mut s, &mut t, "SAVEPOINT sp");
    let insert =
        "INSERT INTO t (id, embedding, w) VALUES (4, '[2.0, 2.0]', 'n4') USING OPERATION_ID 'n4'";
    for q in [KNN, insert] {
        let r = {
            let _g = install_fire_after_checks_counting_immediate(0);
            tx(&core, &mut s, &mut t, q)
        };
        assert_eq!(r.expect_err(q).wire_code(), "57014", "{q}");
        assert_eq!(t.status(), TransactionStatus::Failed);
        tx_ok(&core, &mut s, &mut t, "ROLLBACK TO sp");
        assert_eq!(seen(&core), base, "{q}: during tx");
        assert_eq!(probe_in_tx(&core, &mut s, &mut t, KNN), NEW_RANK, "{q}");
    }
    tx_ok(&core, &mut s, &mut t, insert);
    tx_ok(&core, &mut s, &mut t, "COMMIT");
    redefine_auto(&oracle);
    auto_ok_as(&oracle, "alice", insert);
    assert_eq!(seen(&core), seen(&oracle));
    let upd = "UPDATE t SET embedding = '[-9.0, 0.0]' WHERE id = 8";
    auto_ok_as(&core, "alice", upd);
    auto_ok_as(&oracle, "alice", upd);
    assert_eq!(seen(&core), seen(&oracle));
}

const VIEW_WORLD: [&str; 1] = ["CREATE VIEW vw AS SELECT id FROM t"];
const VIEW_READ: &str = "SELECT id FROM vw ORDER BY id";

fn view_seen(core: &EngineCore) -> Vec<String> {
    ["alice", "bob", "carol"]
        .iter()
        .map(|t| format!("{t} {}", tag(&auto_as(core, t, VIEW_READ))))
        .collect()
}

/// ケース E: ビュー。Tx の中の作り直しは別セッション・他テナントへ漏れず、COMMIT の後は新しい定義になる。基表への世代再利用の
/// 書き込みの後も、新旧の定義が混ざらない。
#[test]
fn view_recreation_does_not_leak_through_caches() {
    let (core, _g) = world("sql4197-ce");
    let (oracle, _go) = world("sql4197-ce-o");
    for c in [&core, &oracle] {
        auto_ok_as(c, "alice", VIEW_WORLD[0]);
    }
    let base = view_seen(&core);
    assert_eq!(view_seen(&core), base);
    let new_view = "CREATE VIEW vw AS SELECT id FROM t WHERE id > 1";
    let (mut s, mut t) = begin(&core);
    tx_ok(&core, &mut s, &mut t, "DROP VIEW vw");
    tx_ok(&core, &mut s, &mut t, new_view);
    let st = stats(&core);
    let inside = tag(&tx(&core, &mut s, &mut t, VIEW_READ));
    assert_ne!(inside, base[0].trim_start_matches("alice "));
    assert_eq!(stats(&core), st, "tx read must not touch the caches");
    assert_eq!(view_seen(&core), base, "during tx");
    tx_ok(&core, &mut s, &mut t, "ROLLBACK");
    assert_eq!(view_seen(&core), base, "after ROLLBACK");
    for q in REUSE {
        auto_ok_as(&core, "alice", q);
        auto_ok_as(&oracle, "alice", q);
        assert_eq!(view_seen(&core), view_seen(&oracle));
    }
    let (mut s, mut t) = begin(&core);
    tx_ok(&core, &mut s, &mut t, "DROP VIEW vw");
    tx_ok(&core, &mut s, &mut t, new_view);
    tx_ok(&core, &mut s, &mut t, "COMMIT");
    auto_ok_as(&oracle, "alice", "DROP VIEW vw");
    auto_ok_as(&oracle, "alice", new_view);
    let got = view_seen(&core);
    assert_eq!(got, view_seen(&oracle));
    assert_ne!(got, base);
    assert!(!got[0].contains("alice-t"), "{got:?}");
}

fn nextval(core: &EngineCore) -> String {
    tag(&auto_as(core, "alice", "SELECT nextval('sq')"))
}

/// ケース F: SEQUENCE。Tx の中で作り直した SEQUENCE の採番は別セッションに出ない。COMMIT の後は START から始まる。
#[test]
fn sequence_recreation_does_not_leak() {
    let (core, _g) = world("sql4197-cf");
    auto_ok_as(&core, "alice", "CREATE SEQUENCE sq START 5");
    let (mut s, mut t) = begin(&core);
    tx_ok(&core, &mut s, &mut t, "DROP SEQUENCE sq");
    tx_ok(&core, &mut s, &mut t, "CREATE SEQUENCE sq START 100");
    assert_eq!(
        tag(&tx(&core, &mut s, &mut t, "SELECT nextval('sq')")),
        "ok SELECT 1 [100]"
    );
    tx_ok(&core, &mut s, &mut t, "ROLLBACK");
    assert_eq!(nextval(&core), "ok SELECT 1 [5]");
    for tenant in ["bob", "carol"] {
        let r = tag(&auto_as(&core, tenant, "SELECT nextval('sq')"));
        assert!(!r.contains("100") && !r.contains("alice"), "{tenant}: {r}");
    }
    let (mut s, mut t) = begin(&core);
    tx_ok(&core, &mut s, &mut t, "DROP SEQUENCE sq");
    tx_ok(&core, &mut s, &mut t, "CREATE SEQUENCE sq START 100");
    tx_ok(&core, &mut s, &mut t, "COMMIT");
    assert_eq!(nextval(&core), "ok SELECT 1 [100]");
}

fn rows(r: Result<engine::sql::SqlOutcome, engine::sql::allowlist::SqlSurfaceError>) -> String {
    tag(&r)
}

/// ケース H: 準備済み文の版。作り直しの前に Parse した文は、COMMIT の後は旧定義の行を返さず、ROLLBACK の後は旧定義のまま通る。
/// 作り直しの後に Parse した文は版が一致して再利用される。
#[test]
fn prepared_statements_follow_the_recreated_definition() {
    for commit in [true, false] {
        let (core, _g) = world(&format!("sql4197-ch-{commit}"));
        let (mut sb, mut tb) = begin(&core);
        let old = ext_parse(&core, &mut sb, &mut tb, TAGS).expect("parse");
        let old_ids =
            ext_parse(&core, &mut sb, &mut tb, "SELECT id FROM t ORDER BY id").expect("parse");
        tx_ok(&core, &mut sb, &mut tb, "ROLLBACK");

        let (mut s, mut t) = begin(&core);
        redefine(&core, &mut s, &mut t);
        let fresh =
            ext_parse(&core, &mut s, &mut t, "SELECT id FROM t ORDER BY id").expect("parse");
        let a = core
            .refresh_prepared_in_txn(&s, &t, &fresh)
            .expect("refresh");
        let b = core
            .refresh_prepared_in_txn(&s, &t, &fresh)
            .expect("refresh");
        assert!(Arc::ptr_eq(&a, &b), "matching version is reused");
        assert_eq!(
            rows(ext_execute(&core, "alice", &mut s, &mut t, &fresh)),
            "ok SELECT 3 [7;8;9]"
        );
        tx_ok(
            &core,
            &mut s,
            &mut t,
            if commit { "COMMIT" } else { "ROLLBACK" },
        );

        let (mut s2, mut t2) = begin(&core);
        let r_tag = rows(ext_execute(&core, "alice", &mut s2, &mut t2, &old));
        let r_ids = rows(ext_execute(&core, "alice", &mut s2, &mut t2, &old_ids));
        if commit {
            assert!(
                !r_tag.starts_with("ok") && !r_tag.contains("alice-t"),
                "{r_tag}"
            );
            assert_eq!(r_ids, "ok SELECT 3 [7;8;9]");
        } else {
            assert!(
                r_tag.starts_with("ok SELECT 3") && r_tag.contains("alice-t1"),
                "{r_tag}"
            );
            assert_eq!(r_ids, "ok SELECT 3 [1;2;3]");
        }
        for r in [&r_tag, &r_ids] {
            assert!(!r.contains("bob") && !r.contains("carol"), "{r}");
        }
    }
}
