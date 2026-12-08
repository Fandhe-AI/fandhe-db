//! Tx 内の public の表の `RENAME TO` の前後・COMMIT・ROLLBACK・`ROLLBACK TO` で、テーブル世代を鍵にするキャッシュ
//! （`SqlArenaCache`。KNN の結果を含む）と準備済み文の版が、古い名前の結果を返さないことの結合テスト
//! （Issue #4139。SQL-80 のポインタ。設計記録: `docs/design/explicit-transaction.md`「#4139 の実装記録」。手本は `sql4030_cache_reuse.rs`）。
//!
//! 順位は絶対値で固定する。engine に計画のキャッシュは無く、版の対象は準備済み文（`PreparedSql`）。

use std::sync::Arc;

use engine::core::EngineCore;
use engine::interrupt::install_fire_after_checks_counting_immediate;
use engine::sql::mode::SessionState;
use engine::sql::transaction::SessionTransaction;

use crate::sql3737_common::{probe_auto, probe_in_tx};
use crate::sql3746_common::*;

const KNN_T: &str = "SELECT id FROM t ORDER BY embedding <#> '[1.0, 0.0]' LIMIT 4";
const KNN_U: &str = "SELECT id FROM u ORDER BY embedding <#> '[1.0, 0.0]' LIMIT 4";
const RENAME: &str = "ALTER TABLE t RENAME TO u";
/// Tx で積む書き込み（id 1 を反対側へ。取り消されなければ順位が変わる）。
const WRITE: &str = "UPDATE u SET embedding = '[-9.0, 0.0]' WHERE id = 1";
/// 取り消した世代を再利用する別の書き込み（id 3 を反対側へ）。
const REUSE_T: &str = "UPDATE t SET embedding = '[-1.0, 0.0]' WHERE id = 3";
const REUSE_U: &str = "UPDATE u SET embedding = '[-1.0, 0.0]' WHERE id = 3";

/// 確定済みの順位。bob は同じ表に別のベクトルを持ち、carol は行を持たない。
const ALICE_RANK: &str = "3;1;2";
const BOB_RANK: &str = "3;2;1";
/// Tx の書き込みの後の alice の順位。
const WRITTEN_RANK: &str = "3;2;1";
/// 世代を再利用する書き込みの後の alice の順位。
const REUSED_RANK: &str = "1;2;3";
const NO_U: &str = "probe failed: 42P01: undefined table: u";
const NO_T: &str = "probe failed: 42P01: undefined table: t";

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

/// 順位を id の昇順に直す（bob の id は 10 を足してあるため 1 の位で読む）。
fn rank(core: &EngineCore, tenant: &str, sql: &str) -> String {
    let r = probe_auto(core, tenant, sql);
    r.split(';')
        .map(|id| match id.parse::<u32>() {
            Ok(v) if v > 10 => (v - 10).to_string(),
            _ => id.to_string(),
        })
        .collect::<Vec<_>>()
        .join(";")
}

/// 3 テナントの観測（KNN の順位）。`[alice t, alice u, bob t, bob u, carol t, carol u]`。
fn seen(core: &EngineCore) -> Vec<String> {
    let mut out = Vec::new();
    for tenant in ["alice", "bob", "carol"] {
        out.push(rank(core, tenant, KNN_T));
        out.push(rank(core, tenant, KNN_U));
    }
    out
}

fn baseline() -> Vec<String> {
    [ALICE_RANK, NO_U, BOB_RANK, NO_U, "", NO_U]
        .map(String::from)
        .to_vec()
}

/// 改名の COMMIT の後。旧名は消え、新名が同じ行を返す。
fn renamed(alice_rank: &str) -> Vec<String> {
    [NO_T, alice_rank, NO_T, BOB_RANK, NO_T, ""]
        .map(String::from)
        .to_vec()
}

fn warm(core: &EngineCore) {
    assert_eq!(seen(core), baseline());
    let before = core.sql_arena_cache_stats();
    assert_eq!(seen(core), baseline());
    let after = core.sql_arena_cache_stats();
    assert!(after.hits > before.hits, "{before:?} -> {after:?}");
}

fn no_foreign_marks(v: &[String]) {
    for o in &v[..2] {
        assert!(!o.contains("bob-") && !o.contains("carol-"), "{o}");
    }
}

/// 解決テナントを束縛した明示 Tx（束縛が無いと拡張クエリの再解決が固定文言の `0A000` になる）。
fn begin<'a>(core: &'a EngineCore) -> (SessionState, SessionTransaction<'a>) {
    let (mut s, t) = begin_session(core, None);
    assert!(s.bind_resolution_tenant("alice"));
    (s, t)
}

/// ケース A: ROLLBACK。Tx の中の改名・書き込み・KNN は別セッション・他テナントに見えず、ROLLBACK の後も基準のまま。
/// 世代を再利用する別の書き込みの後も、取り消した Tx の行は出ない。
#[test]
fn rollback_leaves_no_trace_in_caches() {
    let (core, _g) = world("sql4139-ca");
    warm(&core);
    let (mut s, mut t) = begin(&core);
    tx_ok(&core, &mut s, &mut t, RENAME);
    tx_ok(&core, &mut s, &mut t, WRITE);
    let entries = core.sql_arena_cache_stats().entries;
    assert_eq!(probe_in_tx(&core, &mut s, &mut t, KNN_U), WRITTEN_RANK);
    assert_eq!(
        core.sql_arena_cache_stats().entries,
        entries,
        "tx read must not populate the cache"
    );
    assert!(probe_in_tx(&core, &mut s, &mut t, KNN_T).starts_with("probe failed: 42P01"));
    assert_eq!(seen(&core), baseline(), "during tx");
    tx_ok(&core, &mut s, &mut t, "ROLLBACK");
    assert_eq!(seen(&core), baseline(), "after ROLLBACK");
    auto_ok_as(&core, "alice", REUSE_T);
    let mut want = baseline();
    want[0] = REUSED_RANK.to_string();
    assert_eq!(seen(&core), want, "after reuse");
    // 取り消した名前を別のベクトルで作り直しても、取り消した Tx の行は出ない。
    auto_ok_as(&core, "alice", "ALTER TABLE t RENAME TO u");
    auto_ok_as(
        &core,
        "alice",
        "CREATE TABLE t (id BIGINT PRIMARY KEY, embedding VECTOR(2) NOT NULL, tag TEXT)",
    );
    auto_ok_as(
        &core,
        "alice",
        "INSERT INTO t (id, embedding, tag) VALUES (7, '[3.0, 3.0]', 'new') USING OPERATION_ID 'n7'",
    );
    assert_eq!(probe_auto(&core, "alice", KNN_T), "7");
    assert_eq!(rank(&core, "alice", KNN_U), REUSED_RANK);
    let all = seen(&core);
    no_foreign_marks(&all);
}

/// ケース B: COMMIT。COMMIT の後にだけ旧名が `42P01` になり、新名は Tx の値の順位を返す。2 回目の読みは新しい世代でヒットする。
#[test]
fn commit_binds_the_cache_to_the_new_name() {
    let (core, _g) = world("sql4139-cb");
    warm(&core);
    let (mut s, mut t) = begin(&core);
    tx_ok(&core, &mut s, &mut t, RENAME);
    tx_ok(&core, &mut s, &mut t, WRITE);
    assert_eq!(seen(&core), baseline(), "before COMMIT");
    tx_ok(&core, &mut s, &mut t, "COMMIT");
    assert_eq!(seen(&core), renamed(WRITTEN_RANK), "after COMMIT");
    let before = core.sql_arena_cache_stats();
    assert_eq!(seen(&core), renamed(WRITTEN_RANK), "second read");
    let after = core.sql_arena_cache_stats();
    assert!(after.hits > before.hits, "{before:?} -> {after:?}");
    // 旧名を別のベクトルで作り直すと、新しい行だけが返る。
    auto_ok_as(
        &core,
        "alice",
        "CREATE TABLE t (id BIGINT PRIMARY KEY, embedding VECTOR(2) NOT NULL, tag TEXT)",
    );
    auto_ok_as(
        &core,
        "alice",
        "INSERT INTO t (id, embedding, tag) VALUES (7, '[3.0, 3.0]', 'new') USING OPERATION_ID 'n7'",
    );
    assert_eq!(probe_auto(&core, "alice", KNN_T), "7");
    assert_eq!(rank(&core, "alice", KNN_U), WRITTEN_RANK);
    assert_eq!(rank(&core, "bob", KNN_U), BOB_RANK);
    assert_eq!(rank(&core, "carol", KNN_U), "");
    no_foreign_marks(&seen(&core));
}

/// ケース C: 改名の前の SAVEPOINT へ `ROLLBACK TO` してから COMMIT。Tx の中でも旧名の順位に戻り、確定後は基準のまま。
#[test]
fn rollback_to_before_the_rename_then_commit() {
    let (core, _g) = world("sql4139-cc");
    warm(&core);
    let (mut s, mut t) = begin(&core);
    tx_ok(&core, &mut s, &mut t, "SAVEPOINT a");
    tx_ok(&core, &mut s, &mut t, RENAME);
    tx_ok(&core, &mut s, &mut t, WRITE);
    assert_eq!(probe_in_tx(&core, &mut s, &mut t, KNN_U), WRITTEN_RANK);
    tx_ok(&core, &mut s, &mut t, "ROLLBACK TO a");
    assert_eq!(probe_in_tx(&core, &mut s, &mut t, KNN_T), ALICE_RANK);
    tx_ok(&core, &mut s, &mut t, "SAVEPOINT pr");
    assert!(probe_in_tx(&core, &mut s, &mut t, KNN_U).starts_with("probe failed: 42P01"));
    tx_ok(&core, &mut s, &mut t, "ROLLBACK TO pr");
    tx_ok(&core, &mut s, &mut t, "COMMIT");
    assert_eq!(seen(&core), baseline(), "after COMMIT");
    auto_ok_as(&core, "alice", REUSE_T);
    let mut want = baseline();
    want[0] = REUSED_RANK.to_string();
    assert_eq!(seen(&core), want, "after reuse");
}

/// ケース D: 改名の後の KNN・UPDATE を中断して `ROLLBACK TO` し、再送して COMMIT する。確定後の順位は基準の世界と一致する。
#[test]
fn cancelled_reference_then_commit_matches_the_oracle() {
    let (core, _g) = world("sql4139-cd");
    warm(&core);
    let (mut s, mut t) = begin(&core);
    tx_ok(&core, &mut s, &mut t, RENAME);
    tx_ok(&core, &mut s, &mut t, "SAVEPOINT sp");
    for q in [KNN_U, WRITE] {
        let r = {
            let _g = install_fire_after_checks_counting_immediate(0);
            tx(&core, &mut s, &mut t, q)
        };
        assert_eq!(r.expect_err(q).wire_code(), "57014", "{q}");
        tx_ok(&core, &mut s, &mut t, "ROLLBACK TO sp");
        assert_eq!(seen(&core), baseline(), "{q}: during tx");
        assert_eq!(probe_in_tx(&core, &mut s, &mut t, KNN_U), ALICE_RANK, "{q}");
    }
    tx_ok(&core, &mut s, &mut t, WRITE);
    tx_ok(&core, &mut s, &mut t, "COMMIT");
    assert_eq!(seen(&core), renamed(WRITTEN_RANK));
    let (oracle, _g2) = world("sql4139-cd-o");
    auto_ok_as(&oracle, "alice", RENAME);
    auto_ok_as(&oracle, "alice", WRITE);
    assert_eq!(seen(&oracle), seen(&core), "oracle");
    auto_ok_as(&core, "alice", REUSE_U);
    assert_eq!(rank(&core, "alice", KNN_U), "2;3;1");
}

fn rows(r: Result<engine::sql::SqlOutcome, engine::sql::allowlist::SqlSurfaceError>) -> String {
    crate::sql3782_common::tag(&r)
}

/// ケース E: 準備済み文の版。改名の前に Parse した文は改名の後の再照合で旧名の行を返さず、改名の後に Parse した文は
/// 版が一致して再利用される。`ROLLBACK TO`・COMMIT・ROLLBACK を越えて持ち越しても旧名の結果を返さない。
/// 改名の前に Bind した portal の拒否は `sql3782_rewind.rs` が固定済み。
#[test]
fn prepared_statements_follow_the_catalog_version() {
    let (core, _g) = world("sql4139-ce");
    let old_sql = "SELECT id FROM t ORDER BY id";
    let new_sql = "SELECT id FROM u ORDER BY id";
    let (mut s, mut t) = begin(&core);
    let old = ext_parse(&core, &mut s, &mut t, old_sql).expect("parse old");
    assert_eq!(
        rows(ext_execute(&core, "alice", &mut s, &mut t, &old)),
        "ok SELECT 3 [1;2;3]"
    );
    tx_ok(&core, &mut s, &mut t, "SAVEPOINT a");
    tx_ok(&core, &mut s, &mut t, RENAME);
    let stale = rows(ext_execute(&core, "alice", &mut s, &mut t, &old));
    assert!(!stale.starts_with("ok"), "{stale}");
    assert!(!stale.contains("bob-"), "{stale}");
    tx_ok(&core, &mut s, &mut t, "ROLLBACK TO a");
    assert_eq!(
        t.status(),
        engine::sql::transaction::TransactionStatus::InTransaction
    );
    assert_eq!(
        rows(ext_execute(&core, "alice", &mut s, &mut t, &old)),
        "ok SELECT 3 [1;2;3]",
        "after ROLLBACK TO"
    );
    tx_ok(&core, &mut s, &mut t, RENAME);
    let fresh = ext_parse(&core, &mut s, &mut t, new_sql).expect("parse new");
    let first = rows(ext_execute(&core, "alice", &mut s, &mut t, &fresh));
    let second = rows(ext_execute(&core, "alice", &mut s, &mut t, &fresh));
    assert_eq!(first, "ok SELECT 3 [1;2;3]");
    assert_eq!(first, second);
    let a = core
        .refresh_prepared_in_txn(&s, &t, &fresh)
        .expect("refresh");
    let b = core
        .refresh_prepared_in_txn(&s, &t, &fresh)
        .expect("refresh");
    assert!(Arc::ptr_eq(&a, &b), "matching version is reused");
    tx_ok(&core, &mut s, &mut t, "COMMIT");

    // COMMIT の後の新しい Tx へ持ち越す。
    let (mut s2, mut t2) = begin(&core);
    assert_eq!(
        rows(ext_execute(&core, "alice", &mut s2, &mut t2, &fresh)),
        "ok SELECT 3 [1;2;3]"
    );
    let stale = rows(ext_execute(&core, "alice", &mut s2, &mut t2, &old));
    assert!(!stale.starts_with("ok"), "{stale}");
    assert!(stale.contains("42P01"), "{stale}");
    tx_ok(&core, &mut s2, &mut t2, "ROLLBACK");
}

/// ケース E の ROLLBACK 版。改名を ROLLBACK した後は、新名の文が拒否され旧名の文が通る。
#[test]
fn prepared_statements_after_rollback_use_the_old_name() {
    let (core, _g) = world("sql4139-cf");
    let (mut s, mut t) = begin(&core);
    tx_ok(&core, &mut s, &mut t, RENAME);
    let fresh = ext_parse(&core, &mut s, &mut t, "SELECT id FROM u ORDER BY id").expect("parse");
    assert_eq!(
        rows(ext_execute(&core, "alice", &mut s, &mut t, &fresh)),
        "ok SELECT 3 [1;2;3]"
    );
    tx_ok(&core, &mut s, &mut t, "ROLLBACK");
    let (mut s2, mut t2) = begin(&core);
    let r = rows(ext_execute(&core, "alice", &mut s2, &mut t2, &fresh));
    assert!(r.contains("42P01"), "{r}");
    tx_ok(&core, &mut s2, &mut t2, "ROLLBACK");
    let (mut s3, mut t3) = begin(&core);
    assert_eq!(
        rows(ext(
            &core,
            "alice",
            &mut s3,
            &mut t3,
            "SELECT id FROM t ORDER BY id"
        )),
        "ok SELECT 3 [1;2;3]"
    );
    tx_ok(&core, &mut s3, &mut t3, "ROLLBACK");
    for tenant in ["bob", "carol"] {
        let r = rows(core.execute_sql_in_session(
            &ctx(tenant),
            &mut SessionState::default(),
            "SELECT id FROM u",
        ));
        assert!(r.contains("42P01") && !r.contains("alice"), "{tenant}: {r}");
    }
}
