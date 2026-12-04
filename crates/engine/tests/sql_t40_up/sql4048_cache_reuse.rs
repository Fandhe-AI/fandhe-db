//! DDL を積んだ Tx の `EXPLAIN [ANALYZE]`（`EXPLAIN (VERBOSE)`・CTE・`UPDATE ... FROM`・`DELETE ... USING`・`MERGE`）が
//! 列・索引を足し、ANALYZE が実際に行を書いて ROLLBACK／`ROLLBACK TO`／COMMIT したとき、テーブル世代を鍵にするキャッシュ
//! （可視ビットマップ・`SqlArenaCache`。KNN の結果を含む）が取り消した内容を別セッション・別テナントへ返さないことの結合
//! テスト（Issue #4048。SQL-80・SQL-76 のポインタ。設計記録: `docs/design/explicit-transaction.md` の「#4048 の実装記録」。
//! 手本は `sql4047_cache_reuse.rs`・`sql3977_cache_reuse.rs`）。
//!
//! ROLLBACK した Tx のテーブル世代は次の commit で再利用される。書き込み txn 由来の読み取りがキャッシュへ書き込む、または
//! 世代の一致判定が緩むと、取り消した列・索引・ANALYZE が書いた行から作ったエントリが後の別セッションの読みへ返る。HNSW・
//! スカラー索引のキャッシュは opt-in の core が要るため対象外（#3977 と同じ判断）。

use crate::sql3737_common::probe_in_tx;
use crate::sql3743_common::{auto, ctx, ok, operator, owner, run, shown, world, World};
use crate::sql4048_common::*;

const KNN: &str = "SELECT id FROM vt ORDER BY embedding <#> '[1.0, 0.0]' LIMIT 4";
/// 取り消した世代を再利用する別の書き込み（id 3 を反対側へ）。
const REUSE: &str = "UPDATE vt SET embedding = '[-1.0, 0.0]' WHERE id = 3";
const ADD_INDEX: &str = "CREATE INDEX t_body ON t (body)";
/// ANALYZE が実際に書く `vt` の行（id 1 を [9, 0] へ。u の id 1 の body は `ua`）。
const ANALYZE_VT: &str = "EXPLAIN (ANALYZE, TIMING OFF, SUMMARY OFF) UPDATE vt SET embedding = '[9.0, 0.0]' FROM u WHERE vt.id = u.id AND u.body = 'ua' RETURNING vt.id";

/// 確定済みの順位（alice・bob）。bob は同じ表に別のベクトルを持つ。carol は行を持たない。
const ALICE_RANK: &str = "3;1;2";
const BOB_RANK: &str = "3;2;1";
/// Tx の中の ANALYZE の書き込みの後の順位（id 1 を [9, 0] へ）。
const WRITTEN_RANK: &str = "1;3;2";
/// 世代を再利用する書き込みの後の順位（取り消した行を含まない）。
const REUSED_RANK: &str = "1;2;3";

fn world_vt(label: &str, others: bool) -> World {
    let w = world(label);
    seed(&w, false, others);
    let mut op = operator("alice");
    for q in [
        "CREATE TABLE vt (id BIGINT PRIMARY KEY, embedding VECTOR(2) NOT NULL, tag TEXT)",
        "INSERT INTO vt (id, embedding) VALUES (1, '[1.0, 0.0]') USING OPERATION_ID 'v1'",
        "INSERT INTO vt (id, embedding) VALUES (2, '[0.0, 1.0]') USING OPERATION_ID 'v2'",
        "INSERT INTO vt (id, embedding) VALUES (3, '[5.0, 5.0]') USING OPERATION_ID 'v3'",
    ] {
        auto(&w, "alice", &mut op, q);
    }
    if others {
        // bob は alice と別の順位になるベクトルを持つ。
        let mut b = operator("bob");
        for q in [
            "INSERT INTO vt (id, embedding) VALUES (1, '[0.0, 1.0]') USING OPERATION_ID 'b1'",
            "INSERT INTO vt (id, embedding) VALUES (2, '[1.0, 0.0]') USING OPERATION_ID 'b2'",
            "INSERT INTO vt (id, embedding) VALUES (3, '[2.0, 2.0]') USING OPERATION_ID 'b3'",
        ] {
            auto(&w, "bob", &mut b, q);
        }
    }
    w
}

/// 確定済みの読み（別セッションの autocommit）。キャッシュを使う読み（KNN・件数・可視ビットマップを通る `EXPLAIN`）と、
/// 列・索引の有無が分かる読みを並べる。
fn snap(w: &World, tenant: &str) -> Vec<String> {
    [
        KNN,
        "SELECT count(*) FROM t",
        "EXPLAIN (ANALYZE, TIMING OFF, SUMMARY OFF) SELECT count(*) FROM t",
        "EXPLAIN (VERBOSE) SELECT * FROM t",
        "EXPLAIN SELECT id FROM t WHERE body = 'a'",
        "SELECT extra FROM t",
    ]
    .iter()
    .map(|q| {
        let mut s = operator(tenant);
        shown(&w.core.execute_sql_in_session(&ctx(tenant), &mut s, q))
    })
    .collect()
}

/// 確定済みの `t` の全行（別セッションの autocommit。`extra` を除く列）と、`SELECT *` の全列の値。
fn t_rows(w: &World, tenant: &str) -> Vec<String> {
    [
        "SELECT id, n, body FROM t ORDER BY id",
        "SELECT * FROM t ORDER BY id",
    ]
    .iter()
    .map(|q| {
        let mut s = operator(tenant);
        norm(shown(&w.core.execute_sql_in_session(
            &ctx(tenant),
            &mut s,
            q,
        )))
    })
    .collect()
}

fn all_snaps(w: &World, others: bool) -> Vec<Vec<String>> {
    let mut v = vec![snap(w, "alice")];
    if others {
        v.push(snap(w, "bob"));
        v.push(snap(w, "carol"));
    }
    v
}

/// 確定済みの観測の絶対値（alice）。列・索引は無く、`extra` は 42703。
fn assert_committed(s: &[String], rank: &str, what: &str) {
    assert_eq!(
        s[0],
        format!("SELECT {} [{}]", rank.split(';').count(), rank),
        "{what}: knn"
    );
    assert_eq!(s[1], "SELECT 1 [3]", "{what}: count");
    assert!(!s[3].contains("extra"), "{what}: verbose {}", s[3]);
    assert!(s[5].starts_with("42703"), "{what}: extra {}", s[5]);
}

/// Tx の中で DDL を積み、ANALYZE の形を流す（行を書く形を含む）。
fn work<'a>(
    w: &'a World,
    a: &mut engine::sql::mode::SessionState,
    t: &mut engine::sql::transaction::SessionTransaction<'a>,
) {
    ok(&w.core, "alice", a, t, DDL);
    ok(&w.core, "alice", a, t, ADD_INDEX);
    ok(&w.core, "alice", a, t, ANALYZE_VT);
    for (_, sql) in FORMS {
        ok(&w.core, "alice", a, t, sql);
    }
}

/// 同じ Tx の中では Tx の値が見える（列・索引・ANALYZE が書いた行）。
fn assert_in_tx<'a>(
    w: &'a World,
    a: &mut engine::sql::mode::SessionState,
    t: &mut engine::sql::transaction::SessionTransaction<'a>,
) {
    assert_eq!(probe_in_tx(&w.core, a, t, KNN), WRITTEN_RANK, "in tx knn");
    let r = shown(&run(&w.core, "alice", a, t, "SELECT extra FROM t LIMIT 1"));
    assert!(!r.starts_with("42703"), "in tx extra: {r}");
}

/// ケース A: ROLLBACK。Tx を持ったままの間も、ROLLBACK の後も、世代を再利用する別の書き込みの後も、取り消した列・索引・
/// ANALYZE が書いた行は現れない。
fn case_a(others: bool) -> Vec<Vec<String>> {
    let w = world_vt(&format!("sql4048ca-{others}"), others);
    let warm = all_snaps(&w, others);
    assert_committed(&warm[0], ALICE_RANK, "warm");
    if others {
        assert!(warm[1][0].contains(BOB_RANK), "{:?}", warm[1]);
        assert_eq!(warm[2][0], "SELECT 0 []");
    }
    let mut a = owner("alice");
    let mut t = w.core.new_session_transaction();
    ok(&w.core, "alice", &mut a, &mut t, "BEGIN");
    work(&w, &mut a, &mut t);
    assert_in_tx(&w, &mut a, &mut t);
    assert_eq!(all_snaps(&w, others), warm, "during tx");
    ok(&w.core, "alice", &mut a, &mut t, "ROLLBACK");
    assert_eq!(all_snaps(&w, others), warm, "after ROLLBACK");
    // 同じ世代を再利用する別の書き込みを COMMIT する。
    let mut c = operator("alice");
    auto(&w, "alice", &mut c, REUSE);
    let after = all_snaps(&w, others);
    assert_committed(&after[0], REUSED_RANK, "after reuse");
    assert_eq!(after[0][1..], warm[0][1..], "alice non-knn after reuse");
    if others {
        assert_eq!(after[1], warm[1], "bob after reuse");
        assert_eq!(after[2], warm[2], "carol after reuse");
    }
    // 取り消した索引名・列は catalog にも残らない（同名の索引・列を確定済みの世界で作り直せる）。
    auto(&w, "alice", &mut c, ADD_INDEX);
    auto(&w, "alice", &mut c, DDL);
    after
}

/// Tx の中の `extra` 全行の値と `t_body` 索引を使う計画の有無（`extra`・索引が無ければエラー応答がそのまま入る）。
fn sp_state<'a>(
    w: &'a World,
    a: &mut engine::sql::mode::SessionState,
    t: &mut engine::sql::transaction::SessionTransaction<'a>,
) -> Vec<String> {
    [
        "SELECT * FROM t ORDER BY id",
        "EXPLAIN SELECT id FROM t WHERE body = 'a'",
    ]
    .iter()
    .map(|q| norm(shown(&run(&w.core, "alice", a, t, q))))
    .collect()
}

/// ケース B: `ROLLBACK TO` の後に COMMIT。DDL の後の SAVEPOINT へ戻すと列・索引は COMMIT 後に確定し ANALYZE の行は消える。
/// DDL の前の SAVEPOINT へ戻すと全部消える。
fn case_b(ddl_before_savepoint: bool, others: bool) -> Vec<Vec<String>> {
    let w = world_vt(
        &format!("sql4048cb-{ddl_before_savepoint}-{others}"),
        others,
    );
    let warm = all_snaps(&w, others);
    let mut a = owner("alice");
    let mut t = w.core.new_session_transaction();
    ok(&w.core, "alice", &mut a, &mut t, "BEGIN");
    // SAVEPOINT 時点の全列の値・索引の有無（ROLLBACK TO の後に同じであるべき値）。
    let at_sp;
    if ddl_before_savepoint {
        ok(&w.core, "alice", &mut a, &mut t, DDL);
        ok(&w.core, "alice", &mut a, &mut t, ADD_INDEX);
        ok(&w.core, "alice", &mut a, &mut t, "SAVEPOINT sp");
        at_sp = sp_state(&w, &mut a, &mut t);
    } else {
        ok(&w.core, "alice", &mut a, &mut t, "SAVEPOINT sp");
        at_sp = sp_state(&w, &mut a, &mut t);
        ok(&w.core, "alice", &mut a, &mut t, DDL);
        ok(&w.core, "alice", &mut a, &mut t, ADD_INDEX);
    }
    ok(&w.core, "alice", &mut a, &mut t, ANALYZE_VT);
    for (_, sql) in FORMS {
        ok(&w.core, "alice", &mut a, &mut t, sql);
    }
    assert_in_tx(&w, &mut a, &mut t);
    ok(&w.core, "alice", &mut a, &mut t, "ROLLBACK TO sp");
    // ANALYZE が書いた行は消える。列・索引は SAVEPOINT の位置で残る・消える。
    assert_eq!(
        probe_in_tx(&w.core, &mut a, &mut t, KNN),
        ALICE_RANK,
        "after ROLLBACK TO"
    );
    // `UPDATE ... FROM` が書いた `extra` の値は全行で元に戻り、索引の有無も SAVEPOINT 時点のまま。
    assert_eq!(
        sp_state(&w, &mut a, &mut t),
        at_sp,
        "extra values and index after ROLLBACK TO"
    );
    ok(&w.core, "alice", &mut a, &mut t, "COMMIT");
    let committed = all_snaps(&w, others);
    // 確定後の `t` の全行・全列の値は SAVEPOINT 時点と一致する（`UPDATE ... FROM`・`MERGE` の書き込みは残らない）。
    let rows = t_rows(&w, "alice");
    assert_eq!(rows[1], at_sp[0], "alice t rows after COMMIT");
    assert_eq!(
        rows[0], "SELECT 3 [1,10,a;2,20,b;3,30,c]",
        "alice t rows (id,n,body) after COMMIT"
    );
    assert_eq!(committed[0][0], warm[0][0], "knn after COMMIT");
    assert_eq!(committed[0][1], "SELECT 1 [3]", "count after COMMIT");
    if ddl_before_savepoint {
        assert!(committed[0][3].contains("extra"), "{}", committed[0][3]);
        assert!(!committed[0][5].starts_with("42703"), "{}", committed[0][5]);
    } else {
        assert_eq!(committed[0], warm[0], "everything is gone");
    }
    if others {
        // bob・carol の応答は自分の確定済みの値のまま（列・索引の定義は共有でも、他テナントの行・順位は変わらない）。
        assert_eq!(committed[1][0], warm[1][0]);
        assert_eq!(committed[2][0], warm[2][0]);
        for tenant in ["bob", "carol"] {
            assert_eq!(
                t_rows(&w, tenant)[0],
                format!("SELECT 2 [1,99,{tenant}-a;9,99,{tenant}-z]"),
                "{tenant} t rows after COMMIT"
            );
        }
    }
    // `t_body` の残存を直接確かめる: DDL の前の SAVEPOINT に戻した場合は索引が残り重複で拒否される。後の場合は無く作れる。
    let mut c = operator("alice");
    let dup = shown(
        &w.core
            .execute_sql_in_session(&ctx("alice"), &mut c, ADD_INDEX),
    );
    if ddl_before_savepoint {
        assert!(
            !dup.starts_with("CreateIndex("),
            "t_body must remain: {dup}"
        );
    } else {
        assert!(
            dup.starts_with("CreateIndex("),
            "t_body must be gone: {dup}"
        );
        auto(&w, "alice", &mut c, "DROP INDEX t_body");
    }
    auto(&w, "alice", &mut c, REUSE);
    let after = all_snaps(&w, others);
    assert_eq!(
        after[0][0],
        format!("SELECT 3 [{REUSED_RANK}]"),
        "after reuse"
    );
    assert_eq!(
        after[0][1..],
        committed[0][1..],
        "alice non-knn after reuse"
    );
    after
}

#[test]
fn rollback_does_not_leak_columns_indexes_or_analyze_writes() {
    let base = case_a(false);
    let with_others = case_a(true);
    // 他テナントの有無で alice の観測は変わらない。
    assert_eq!(with_others[0], base[0]);
    // bob は自分の順位のまま、carol は行を持たない。
    assert_eq!(with_others[1][0], format!("SELECT 3 [{BOB_RANK}]"));
    assert_eq!(with_others[2][0], "SELECT 0 []");
}

#[test]
fn rollback_to_does_not_leak_analyze_writes() {
    for before in [true, false] {
        let base = case_b(before, false);
        let with_others = case_b(before, true);
        assert_eq!(with_others[0], base[0], "{before}");
        assert_eq!(
            with_others[1][0],
            format!("SELECT 3 [{BOB_RANK}]"),
            "{before}"
        );
        assert_eq!(with_others[2][0], "SELECT 0 []", "{before}");
    }
}

/// Tx を持ったまま、別セッションが同じ世代を読む KNN・件数・EXPLAIN は確定済みの値のまま（3 テナント）。
#[test]
fn uncommitted_analyze_writes_are_invisible_to_other_sessions_and_tenants() {
    let w = world_vt("sql4048cc", true);
    let warm = all_snaps(&w, true);
    let mut a = owner("alice");
    let mut t = w.core.new_session_transaction();
    ok(&w.core, "alice", &mut a, &mut t, "BEGIN");
    work(&w, &mut a, &mut t);
    for _ in 0..2 {
        assert_eq!(all_snaps(&w, true), warm);
    }
    ok(&w.core, "alice", &mut a, &mut t, "ROLLBACK");
}
