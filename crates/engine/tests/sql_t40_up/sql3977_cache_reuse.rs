//! DDL を積んだ Tx で `MERGE` がベクトル表を書き換えて ROLLBACK／`ROLLBACK TO`／COMMIT したとき、テーブル世代を鍵にする
//! キャッシュ（`SqlArenaCache`。KNN の結果を含む）が取り消した行・並び・スキーマを別セッション・別テナントへ返さないことの
//! 結合テスト（Issue #3977。SQL-79・SQL-80・TABLE-45 のポインタ。設計記録: `docs/design/explicit-transaction.md` の
//! 「#3977 の実装記録」。手本は `sql3737_arena_cache_reuse.rs`・`sql3743_rewind.rs`）。
//!
//! ROLLBACK した Tx のテーブル世代は次の commit で再利用される。書き込み txn 由来の読み取りがキャッシュへ書き込む、または
//! 世代の一致判定が緩むと、取り消した行から作ったエントリが後の別セッションの検索へ返る。結果は順位つきの id 列を
//! 絶対値で固定する。対象はトリガの無い公開のベクトル表（DDL 済みの Tx ではトリガつきの表への `MERGE` は事前に拒否される）。
//! HNSW・スカラー索引のキャッシュは opt-in の core が要るため対象外。

use crate::sql3737_common::{probe_auto, probe_in_tx};
use crate::sql3743_common::{auto, ext, ok, operator, owner, run, shown, world, World};

const KNN: &str = "SELECT id FROM vt ORDER BY embedding <#> '[1.0, 0.0]' LIMIT 3";
const KNN_N: &str = "SELECT id FROM n ORDER BY embedding <#> '[1.0, 0.0]' LIMIT 3";
const DDL_VT: &str = "ALTER TABLE vt ADD COLUMN extra TEXT";
const MERGE_VT: &str = "MERGE INTO vt USING vs ON vt.id = vs.id \
    WHEN MATCHED AND vs.tag = 'del' THEN DELETE \
    WHEN MATCHED THEN UPDATE SET embedding = vs.embedding \
    WHEN NOT MATCHED THEN INSERT (id, embedding, tag) VALUES (vs.id, vs.embedding, vs.tag)";
/// 取り消した世代を再利用する別の書き込み（id 3 を反対側へ）。
const REUSE: &str = "UPDATE vt SET embedding = '[-1.0, 0.0]' WHERE id = 3";

/// 確定済みの順位（alice・bob）。bob は同じ表に別のベクトルを持つ。
const ALICE_RANK: &str = "3;1;2";
const BOB_RANK: &str = "3;2;1";
/// Tx の中の `MERGE` 後の順位（id 1 を [9,9] へ更新・id 2 を削除・id 4 を [4,4] で挿入）。
const MERGED_RANK: &str = "1;3;4";
/// 世代を再利用する書き込みの後の順位（取り消した行・並びを含まない）。
const REUSED_RANK: &str = "1;2;3";

fn world_vt(label: &str, others: bool) -> World {
    let w = world(label);
    let mut op = operator("alice");
    for q in [
        "CREATE TABLE vt (id BIGINT PRIMARY KEY, embedding VECTOR(2) NOT NULL, tag TEXT)",
        "CREATE TABLE vs (id BIGINT PRIMARY KEY, embedding VECTOR(2) NOT NULL, tag TEXT)",
        "INSERT INTO vt (id, embedding) VALUES (1, '[1.0, 0.0]') USING OPERATION_ID 'v1'",
        "INSERT INTO vt (id, embedding) VALUES (2, '[0.0, 1.0]') USING OPERATION_ID 'v2'",
        "INSERT INTO vt (id, embedding) VALUES (3, '[5.0, 5.0]') USING OPERATION_ID 'v3'",
        "INSERT INTO vs (id, embedding, tag) VALUES (1, '[9.0, 9.0]', 'upd') USING OPERATION_ID 's1'",
        "INSERT INTO vs (id, embedding, tag) VALUES (2, '[0.0, 1.0]', 'del') USING OPERATION_ID 's2'",
        "INSERT INTO vs (id, embedding, tag) VALUES (4, '[4.0, 4.0]', 'new') USING OPERATION_ID 's4'",
    ] {
        auto(&w, "alice", &mut op, q);
    }
    if others {
        // 公開表の定義は共有で、行だけがテナントごと。bob は alice と別の順位になるベクトルを持つ。carol は行を持たない。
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

fn knn(w: &World, tenant: &str) -> String {
    probe_auto(&w.core, tenant, KNN)
}

/// 3 テナントの確定済みの検索（alice・bob・carol）。
fn ranks(w: &World, others: bool) -> [String; 3] {
    [
        knn(w, "alice"),
        if others { knn(w, "bob") } else { String::new() },
        if others {
            knn(w, "carol")
        } else {
            String::new()
        },
    ]
}

/// ケース A: ROLLBACK。Tx の中は Tx の値、Tx を持ったままの間も別セッション・別テナントは確定済みの結果、ROLLBACK の後は元の順位、
/// 同じ世代を再利用する別の書き込みを COMMIT しても取り消した行・並びを含まない。`extended` なら `MERGE` を拡張クエリで流す。
fn case_a(extended: bool, others: bool) -> Vec<String> {
    let w = world_vt(&format!("sql3977ca-{extended}-{others}"), others);
    let mut obs = Vec::new();
    // 確定済みの検索（キャッシュを温める）。
    assert_eq!(knn(&w, "alice"), ALICE_RANK);
    if others {
        assert_eq!(knn(&w, "bob"), BOB_RANK);
        assert_eq!(knn(&w, "carol"), "");
    }
    let mut a = owner("alice");
    let mut t = w.core.new_session_transaction();
    ok(&w.core, "alice", &mut a, &mut t, "BEGIN");
    ok(&w.core, "alice", &mut a, &mut t, DDL_VT);
    let r = if extended {
        ext(&w.core, "alice", &mut a, &mut t, MERGE_VT)
    } else {
        run(&w.core, "alice", &mut a, &mut t, MERGE_VT)
    };
    assert!(r.is_ok(), "{}", shown(&r));
    assert_eq!(
        probe_in_tx(&w.core, &mut a, &mut t, KNN),
        MERGED_RANK,
        "in tx"
    );
    // Tx を持ったままの間、別セッション・別テナントは確定済みの結果。
    assert_eq!(knn(&w, "alice"), ALICE_RANK, "other session during tx");
    if others {
        assert_eq!(knn(&w, "bob"), BOB_RANK, "other tenant during tx");
    }
    ok(&w.core, "alice", &mut a, &mut t, "ROLLBACK");
    assert_eq!(knn(&w, "alice"), ALICE_RANK, "after ROLLBACK");
    obs.extend(ranks(&w, others));
    // 同じ世代を再利用する別の書き込みを COMMIT する。
    let mut c = operator("alice");
    auto(&w, "alice", &mut c, REUSE);
    assert_eq!(knn(&w, "alice"), REUSED_RANK, "after reused generation");
    if others {
        assert_eq!(
            knn(&w, "bob"),
            BOB_RANK,
            "other tenant after reused generation"
        );
    }
    obs.extend(ranks(&w, others));
    obs
}

/// ケース B: `ROLLBACK TO` の後に COMMIT。`ROLLBACK TO` の後の Tx の中の検索は `MERGE` の前の順位、COMMIT の後は DDL の列だけが
/// 確定し（`MERGE` を含まない）、その後に世代を再利用する書き込みを COMMIT しても取り消した内容は現れない。
fn case_b(others: bool) -> Vec<String> {
    let w = world_vt(&format!("sql3977cb-{others}"), others);
    assert_eq!(knn(&w, "alice"), ALICE_RANK);
    let mut a = owner("alice");
    let mut t = w.core.new_session_transaction();
    ok(&w.core, "alice", &mut a, &mut t, "BEGIN");
    ok(&w.core, "alice", &mut a, &mut t, DDL_VT);
    ok(&w.core, "alice", &mut a, &mut t, "SAVEPOINT sp");
    ok(&w.core, "alice", &mut a, &mut t, MERGE_VT);
    assert_eq!(
        probe_in_tx(&w.core, &mut a, &mut t, KNN),
        MERGED_RANK,
        "in tx"
    );
    ok(&w.core, "alice", &mut a, &mut t, "ROLLBACK TO sp");
    assert_eq!(
        probe_in_tx(&w.core, &mut a, &mut t, KNN),
        ALICE_RANK,
        "after ROLLBACK TO"
    );
    ok(&w.core, "alice", &mut a, &mut t, "COMMIT");
    let mut obs = Vec::new();
    assert_eq!(knn(&w, "alice"), ALICE_RANK, "after COMMIT");
    let mut c = operator("alice");
    // DDL の列だけが確定している（`MERGE` の行は無い）。
    obs.push(shown(&w.core.execute_sql_in_session(
        &crate::sql3743_common::ctx("alice"),
        &mut c,
        "SELECT id, extra FROM vt ORDER BY id",
    )));
    obs.extend(ranks(&w, others));
    auto(&w, "alice", &mut c, REUSE);
    assert_eq!(knn(&w, "alice"), REUSED_RANK, "after reused generation");
    obs.extend(ranks(&w, others));
    obs
}

/// ケース C: 同じ Tx で作った表 `n` に `MERGE` し、ROLLBACK した後に別セッションが同名の `n` を別のスキーマで作る。
/// 取り消した表のスキーマ・行が別セッション・別テナントの読みへ出ない。`in_tx` が偽なら Tx を一度も流さない基準の世界。
fn case_c(in_tx: bool, extended: bool, others: bool) -> Vec<String> {
    let w = world_vt(&format!("sql3977cc-{in_tx}-{extended}-{others}"), others);
    let mut obs = Vec::new();
    if in_tx {
        let mut a = operator("alice");
        let mut t = w.core.new_session_transaction();
        ok(&w.core, "alice", &mut a, &mut t, "BEGIN");
        ok(
            &w.core,
            "alice",
            &mut a,
            &mut t,
            "CREATE TABLE n (id BIGINT PRIMARY KEY, embedding VECTOR(2) NOT NULL, extra TEXT)",
        );
        let m = "MERGE INTO n USING vs ON n.id = vs.id \
            WHEN NOT MATCHED THEN INSERT (id, embedding, extra) VALUES (vs.id, vs.embedding, vs.tag)";
        let r = if extended {
            ext(&w.core, "alice", &mut a, &mut t, m)
        } else {
            run(&w.core, "alice", &mut a, &mut t, m)
        };
        assert!(r.is_ok(), "{}", shown(&r));
        assert_eq!(
            probe_in_tx(&w.core, &mut a, &mut t, KNN_N),
            "1;4;2",
            "in tx"
        );
        assert_eq!(
            probe_in_tx(
                &w.core,
                &mut a,
                &mut t,
                "SELECT id, extra FROM n ORDER BY id"
            ),
            "1,upd;2,del;4,new"
        );
        // Tx を持ったままの間、他のセッション・他テナントには表 `n` が見えない。
        obs.push(probe_auto(&w.core, "alice", KNN_N));
        if others {
            obs.push(probe_auto(&w.core, "bob", KNN_N));
        }
        ok(&w.core, "alice", &mut a, &mut t, "ROLLBACK");
    }
    // 取り消した後の別セッション・他テナントの読み（表が無い）。
    obs.push(probe_auto(&w.core, "alice", KNN_N));
    obs.push(probe_auto(&w.core, "alice", "SELECT * FROM n"));
    if others {
        obs.push(probe_auto(&w.core, "bob", "SELECT * FROM n"));
        obs.push(probe_auto(&w.core, "carol", "SELECT * FROM n"));
    }
    // 別セッションが同名の表を別のスキーマ（列名が違う・次元は同じ）で作る。
    let mut c = operator("alice");
    for q in [
        "CREATE TABLE n (id BIGINT PRIMARY KEY, embedding VECTOR(2) NOT NULL, label TEXT)",
        "INSERT INTO n (id, embedding, label) VALUES (7, '[1.0, 0.0]', 'l7') USING OPERATION_ID 'n7'",
        "INSERT INTO n (id, embedding, label) VALUES (8, '[0.0, 3.0]', 'l8') USING OPERATION_ID 'n8'",
    ] {
        auto(&w, "alice", &mut c, q);
    }
    obs.push(probe_auto(&w.core, "alice", KNN_N));
    obs.push(probe_auto(&w.core, "alice", "SELECT * FROM n ORDER BY id"));
    obs.push(probe_auto(&w.core, "alice", "SELECT extra FROM n"));
    if others {
        obs.push(probe_auto(&w.core, "bob", "SELECT * FROM n"));
        obs.push(probe_auto(&w.core, "carol", "SELECT * FROM n"));
    }
    obs
}

/// ケース A（簡易・拡張）: 取り消した行・並びが世代の再利用を通じて漏れない。他テナントの有無で alice の観測は変わらず、
/// bob の検索は常に確定済みの順位のまま。
#[test]
fn rolled_back_merge_rows_never_reach_other_sessions_through_the_reused_generation() {
    for extended in [false, true] {
        let without = case_a(extended, false);
        let with = case_a(extended, true);
        // alice の観測（先頭の要素）は他テナントの有無で一致する。
        assert_eq!(without[0], with[0], "ext={extended}");
        assert_eq!(without[3], with[3], "ext={extended}");
        assert_eq!(with[0], ALICE_RANK);
        assert_eq!(with[1], BOB_RANK);
        assert_eq!(with[2], "");
        assert_eq!(with[3], REUSED_RANK);
        assert_eq!(with[4], BOB_RANK);
        assert_eq!(with[5], "");
    }
}

/// ケース B: `ROLLBACK TO` で巻き戻した `MERGE` は COMMIT の後にも現れず、DDL の列だけが確定する。
#[test]
fn savepoint_rolled_back_merge_never_appears_after_commit() {
    let without = case_b(false);
    let with = case_b(true);
    assert_eq!(without[0], "SELECT 3 [1,NULL;2,NULL;3,NULL]");
    assert_eq!(without[0], with[0]);
    assert_eq!(without[1], with[1]);
    assert_eq!(with[1], ALICE_RANK);
    assert_eq!(with[2], BOB_RANK);
    assert_eq!(with[4], REUSED_RANK);
    assert_eq!(with[5], BOB_RANK);
}

/// ケース C: 同じ Tx で作った表 `n` のスキーマ・行・KNN の結果は、ROLLBACK の後に別セッションが作った同名の表へ漏れない。
/// Tx を一度も流さない基準の世界と観測が完全に一致し、他テナントの有無でも変わらない。
#[test]
fn rolled_back_table_schema_never_reaches_a_recreated_table() {
    for extended in [false, true] {
        for others in [false, true] {
            let base = case_c(false, extended, others);
            let world = case_c(true, extended, others);
            // Tx を持ったままの間の観測（先頭の 1〜2 要素）を除いた残りが基準と一致する。
            let skip = if others { 2 } else { 1 };
            assert_eq!(world[skip..], base[..], "ext={extended} others={others}");
            // Tx を持ったままの間、別セッション・他テナントの `n` の KNN は未コミットの表が無い読み（表が無い失敗）と
            // 一致し、未コミットの行・表が見えていない。基準との比較とは独立に固定する。
            assert!(base[0].starts_with("probe failed"), "{}", base[0]);
            for (i, seen) in world[..skip].iter().enumerate() {
                assert_eq!(
                    *seen, base[0],
                    "in-tx leak i={i} ext={extended} others={others}"
                );
            }
        }
        let alice_only = case_c(true, extended, false);
        let with = case_c(true, extended, true);
        assert_eq!(alice_only[0], with[0]);
        assert!(
            alice_only[0].starts_with("probe failed"),
            "{}",
            alice_only[0]
        );
        // 新しい定義の内容だけが出る（取り消した表の列 `extra`・行は出ない）。
        let tail = &with[with.len() - 5..];
        assert_eq!(tail[0], "7;8");
        assert_eq!(tail[1], "7,Vector([1.0, 0.0]),l7;8,Vector([0.0, 3.0]),l8");
        assert!(tail[2].starts_with("probe failed: 42703"), "{}", tail[2]);
    }
}
