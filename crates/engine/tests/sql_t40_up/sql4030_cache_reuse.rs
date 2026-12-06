//! Tx 内の SCHEMA 配下の `ALTER TABLE ADD COLUMN`・`CREATE INDEX`・`DROP TABLE` と行の書き込みを ROLLBACK／`ROLLBACK TO`／
//! 中断／COMMIT したとき、テーブル世代を鍵にするキャッシュ（`SqlArenaCache`。KNN の結果を含む）が、取り消した内容を別セッション・
//! 別テナントへ返さないことの結合テスト（Issue #4030。SQL-80・TABLE-27 のポインタ。設計記録: `docs/design/explicit-transaction.md`
//! 「#4030 の実装記録」。手本は `sql3982_cache_reuse.rs`）。
//!
//! 順位は絶対値で固定する。HNSW・スカラー索引のキャッシュは opt-in の core が要るため対象外。

use engine::interrupt::install_fire_after_checks_counting_immediate;

use crate::sql3737_common::{probe_auto, probe_in_tx};
use crate::sql3743_common::{auto, ok, operator, owner, run, shown, world, World};

const KNN: &str = "SELECT id FROM s.vt ORDER BY embedding <#> '[1.0, 0.0]' LIMIT 4";
/// 取り消した世代を再利用する別の書き込み（id 3 を反対側へ）。
const REUSE: &str = "UPDATE s.vt SET embedding = '[-1.0, 0.0]' WHERE id = 3";
/// Tx で積む書き込み（id 1 を反対側へ。取り消されなければ順位が変わる）。
const WRITE: &str = "UPDATE s.vt SET embedding = '[-9.0, 0.0]' WHERE id = 1";

/// 確定済みの順位。bob は同じ表に別のベクトルを持つ。carol は行を持たない。
const ALICE_RANK: &str = "3;1;2";
const BOB_RANK: &str = "3;2;1";
/// 世代を再利用する書き込みの後の alice の順位。
const REUSED_RANK: &str = "1;2;3";

fn world_vt(label: &str) -> World {
    let w = world(label);
    for (tenant, rows) in [
        (
            "alice",
            vec![
                ("1", "[1.0, 0.0]"),
                ("2", "[0.0, 1.0]"),
                ("3", "[5.0, 5.0]"),
            ],
        ),
        (
            "bob",
            vec![
                ("1", "[0.0, 1.0]"),
                ("2", "[1.0, 0.0]"),
                ("3", "[2.0, 2.0]"),
            ],
        ),
        ("carol", vec![]),
    ] {
        let mut s = operator(tenant);
        for q in [
            "CREATE SCHEMA s",
            "CREATE TABLE s.vt (id BIGINT PRIMARY KEY, embedding VECTOR(2) NOT NULL, tag TEXT)",
            "CREATE TABLE s.vt2 (k INTEGER)",
        ] {
            auto(&w, tenant, &mut s, q);
        }
        for (id, v) in rows {
            auto(
                &w,
                tenant,
                &mut s,
                &format!(
                    "INSERT INTO s.vt (id, embedding, tag) VALUES ({id}, '{v}', '{tenant}-t{id}') USING OPERATION_ID '{tenant}{id}'"
                ),
            );
        }
    }
    w
}

/// 3 テナントの観測。順位・件数・`extra` 列の有無・`vt2` の存在（確定済みの表の断面）。索引の有無は末尾の `index_probe` で調べる。
fn seen(w: &World) -> Vec<String> {
    let mut out = Vec::new();
    for t in ["alice", "bob", "carol"] {
        out.push(probe_auto(&w.core, t, KNN));
        out.push(probe_auto(&w.core, t, "SELECT count(*) FROM s.vt"));
        out.push(probe_auto(&w.core, t, "SELECT extra FROM s.vt"));
        out.push(probe_auto(&w.core, t, "SELECT count(*) FROM s.vt2"));
    }
    out
}

/// 確定済みの索引 `vt_tag` の有無。作成を試みる（世界を変えるため末尾でだけ呼ぶ）。`ok` は無かった、エラーは有った。
fn index_probe(w: &World) -> String {
    let mut s = operator("alice");
    shown(&w.core.execute_sql_in_session(
        &crate::sql3743_common::ctx("alice"),
        &mut s,
        "CREATE INDEX vt_tag ON s.vt (tag)",
    ))
}

/// Tx で積む DDL・書き込み。
fn stack<'a>(
    w: &'a World,
    a: &mut engine::sql::mode::SessionState,
    t: &mut engine::sql::transaction::SessionTransaction<'a>,
) {
    for q in [
        "ALTER TABLE s.vt ADD COLUMN extra TEXT",
        "CREATE INDEX vt_tag ON s.vt (tag)",
        WRITE,
    ] {
        ok(&w.core, "alice", a, t, q);
    }
}

/// `s.vt2` の DROP。以後 Tx の中の読みは拒否されるため、Tx の中の観測の後に流す。
fn drop_vt2<'a>(
    w: &'a World,
    a: &mut engine::sql::mode::SessionState,
    t: &mut engine::sql::transaction::SessionTransaction<'a>,
) {
    ok(&w.core, "alice", a, t, "DROP TABLE s.vt2");
}

/// 確定前の seen。alice 3 件・bob 3 件・carol 0 件で、`extra` は無く、`vt2` は空表として在る。
fn baseline() -> Vec<String> {
    vec![
        ALICE_RANK.to_string(),
        "3".to_string(),
        "probe failed: 42703: column does not exist: extra".to_string(),
        "0".to_string(),
        BOB_RANK.to_string(),
        "3".to_string(),
        "probe failed: 42703: column does not exist: extra".to_string(),
        "0".to_string(),
        String::new(),
        "0".to_string(),
        "probe failed: 42703: column does not exist: extra".to_string(),
        "0".to_string(),
    ]
}

fn warm(w: &World) {
    assert_eq!(seen(w), baseline());
}

/// ケース A: ROLLBACK。Tx を持ったままの間も、ROLLBACK の後も、同じ世代を再利用する別の書き込みを COMMIT した後も、
/// 別セッション・他テナントは取り消した内容を読まない。
#[test]
fn rollback_leaves_no_trace_in_caches() {
    let w = world_vt("sql4030-ca");
    warm(&w);
    let mut a = owner("alice");
    let mut t = w.core.new_session_transaction();
    ok(&w.core, "alice", &mut a, &mut t, "BEGIN");
    stack(&w, &mut a, &mut t);
    // Tx の中は Tx の値（id 1 が反対側へ）。
    assert_eq!(probe_in_tx(&w.core, &mut a, &mut t, KNN), "3;2;1");
    assert_eq!(
        probe_in_tx(&w.core, &mut a, &mut t, "SELECT count(*) FROM s.vt"),
        "3"
    );
    drop_vt2(&w, &mut a, &mut t);
    assert_eq!(seen(&w), baseline(), "during tx");
    ok(&w.core, "alice", &mut a, &mut t, "ROLLBACK");
    assert_eq!(seen(&w), baseline(), "after ROLLBACK");
    let mut c = operator("alice");
    auto(&w, "alice", &mut c, REUSE);
    let mut want = baseline();
    want[0] = REUSED_RANK.to_string();
    assert_eq!(seen(&w), want, "after reuse");
    assert_eq!(
        index_probe(&w),
        "CreateIndex(CreateIndexOutcome)",
        "index was rolled back"
    );
}

/// ケース B: DDL の前の SAVEPOINT へ `ROLLBACK TO` してから COMMIT。取り消した側（列・索引・書き込み・DROP）は現れず、残した側
/// （`vt2` の DROP より前の `s.vt2` への書き込み）だけが確定する。
#[test]
fn rollback_to_then_commit_keeps_only_the_kept_side() {
    let w = world_vt("sql4030-cb");
    warm(&w);
    let mut a = owner("alice");
    let mut t = w.core.new_session_transaction();
    ok(&w.core, "alice", &mut a, &mut t, "BEGIN");
    ok(
        &w.core,
        "alice",
        &mut a,
        &mut t,
        "INSERT INTO s.vt2 (k) VALUES (1)",
    );
    ok(&w.core, "alice", &mut a, &mut t, "SAVEPOINT sp");
    stack(&w, &mut a, &mut t);
    drop_vt2(&w, &mut a, &mut t);
    ok(&w.core, "alice", &mut a, &mut t, "ROLLBACK TO sp");
    assert_eq!(probe_in_tx(&w.core, &mut a, &mut t, KNN), ALICE_RANK);
    ok(&w.core, "alice", &mut a, &mut t, "COMMIT");
    let mut want = baseline();
    want[3] = "1".to_string();
    assert_eq!(seen(&w), want, "after COMMIT");
    let mut c = operator("alice");
    auto(&w, "alice", &mut c, REUSE);
    want[0] = REUSED_RANK.to_string();
    assert_eq!(seen(&w), want, "after reuse");
    assert_eq!(
        index_probe(&w),
        "CreateIndex(CreateIndexOutcome)",
        "index was rolled back"
    );
}

/// ケース C: COMMIT。COMMIT の後にだけ、列・索引・書いた順位・消した表の不在が見え、他テナントは変わらない。
#[test]
fn commit_makes_the_stack_visible_only_after_commit() {
    let w = world_vt("sql4030-cc");
    warm(&w);
    let mut a = owner("alice");
    let mut t = w.core.new_session_transaction();
    ok(&w.core, "alice", &mut a, &mut t, "BEGIN");
    stack(&w, &mut a, &mut t);
    drop_vt2(&w, &mut a, &mut t);
    assert_eq!(seen(&w), baseline(), "before COMMIT");
    ok(&w.core, "alice", &mut a, &mut t, "COMMIT");
    let got = seen(&w);
    assert_eq!(got[0], "3;2;1", "alice rank");
    assert_eq!(got[1], "3");
    assert_eq!(got[2], "NULL;NULL;NULL", "extra column exists, all NULL");
    assert!(got[3].starts_with("probe failed: 42P01"), "{}", got[3]);
    assert_eq!(&got[4..], &baseline()[4..], "other tenants unchanged");
    assert!(index_probe(&w).starts_with("42P07"), "index exists");
}

/// ケース D: DDL を途中で中断し `ROLLBACK TO` してから ROLLBACK。確定済みのまま。
#[test]
fn cancelled_ddl_then_rollback_leaves_no_trace_in_caches() {
    let w = world_vt("sql4030-cd");
    warm(&w);
    let mut a = owner("alice");
    let mut t = w.core.new_session_transaction();
    ok(&w.core, "alice", &mut a, &mut t, "BEGIN");
    ok(&w.core, "alice", &mut a, &mut t, "SAVEPOINT sp");
    for q in ["DROP TABLE s.vt", "ALTER TABLE s.vt ADD COLUMN extra TEXT"] {
        let r = {
            let _g = install_fire_after_checks_counting_immediate(0);
            run(&w.core, "alice", &mut a, &mut t, q)
        };
        assert_eq!(r.expect_err(q).wire_code(), "57014", "{q}");
        ok(&w.core, "alice", &mut a, &mut t, "ROLLBACK TO sp");
        assert_eq!(seen(&w), baseline(), "{q}: during tx");
    }
    ok(&w.core, "alice", &mut a, &mut t, WRITE);
    ok(&w.core, "alice", &mut a, &mut t, "ROLLBACK");
    assert_eq!(seen(&w), baseline(), "after ROLLBACK");
    let mut c = operator("alice");
    auto(&w, "alice", &mut c, REUSE);
    let mut want = baseline();
    want[0] = REUSED_RANK.to_string();
    assert_eq!(seen(&w), want, "after reuse");
}

/// ケース E: ROLLBACK した Tx で足した列・行と同名の列を、別セッションが別の定義で足しても、取り消した値は出ない。
/// 応答に他テナントの印（`bob-`・`carol-`）は現れない。
#[test]
fn same_name_column_added_later_does_not_resurrect_rolled_back_values() {
    let w = world_vt("sql4030-ce");
    warm(&w);
    let mut a = owner("alice");
    let mut t = w.core.new_session_transaction();
    ok(&w.core, "alice", &mut a, &mut t, "BEGIN");
    stack(&w, &mut a, &mut t);
    ok(
        &w.core,
        "alice",
        &mut a,
        &mut t,
        "UPDATE s.vt SET extra = 'rolled-back' WHERE id = 1",
    );
    drop_vt2(&w, &mut a, &mut t);
    ok(&w.core, "alice", &mut a, &mut t, "ROLLBACK");
    let mut c = operator("alice");
    auto(
        &w,
        "alice",
        &mut c,
        "ALTER TABLE s.vt ADD COLUMN extra INTEGER",
    );
    auto(
        &w,
        "alice",
        &mut c,
        "UPDATE s.vt SET extra = 7 WHERE id = 2",
    );
    let rows = probe_auto(&w.core, "alice", "SELECT id, extra FROM s.vt ORDER BY id");
    assert_eq!(rows, "1,NULL;2,7;3,NULL");
    assert_eq!(probe_auto(&w.core, "alice", KNN), ALICE_RANK);
    for t in ["bob", "carol"] {
        let r = probe_auto(&w.core, t, "SELECT extra FROM s.vt");
        assert!(r.starts_with("probe failed: 42703"), "{t}: {r}");
    }
    assert_eq!(probe_auto(&w.core, "bob", KNN), BOB_RANK);
    assert_eq!(probe_auto(&w.core, "carol", KNN), "");
    for o in seen(&w).iter().take(4) {
        assert!(!o.contains("bob-") && !o.contains("carol-"), "{o}");
    }
}
