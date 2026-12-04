//! `dropped` の Tx（表を DROP した明示 Tx）の簡易クエリ `COPY ... FROM STDIN` がベクトル表へ行を取り込んで ROLLBACK／
//! `ROLLBACK TO`／COMMIT したとき、テーブル世代を鍵にするキャッシュ（`SqlArenaCache`。KNN の結果を含む）が取り消した行・
//! 消した表の不在を別セッション・別テナントへ返さないことの結合テスト（Issue #4047。SQL-80・TABLE-45 のポインタ。
//! 設計記録: `docs/design/explicit-transaction.md` の「#4047 の実装記録」。手本は `sql3977_cache_reuse.rs`）。
//!
//! ROLLBACK した Tx のテーブル世代は次の commit で再利用される。書き込み txn 由来の読み取りがキャッシュへ書き込む、または
//! 世代の一致判定が緩むと、取り消した行から作ったエントリが後の別セッションの検索へ返る。結果は順位つきの id 列を絶対値で
//! 固定する。対象はトリガの無い公開のベクトル表。

use crate::sql3737_common::{copy_in, probe_auto, probe_in_tx};
use crate::sql3743_common::{auto, ok, operator, owner, run, shown, world, World};

const KNN: &str = "SELECT id FROM vt ORDER BY embedding <#> '[1.0, 0.0]' LIMIT 4";
const KNN_D: &str = "SELECT id FROM dvt ORDER BY embedding <#> '[1.0, 0.0]' LIMIT 4";
const COPY_VT: &str =
    "COPY vt (id, embedding, tag) FROM STDIN USING OPERATION_ID 'c4047'\n4\t[9.0, 9.0]\tn\n";
/// 取り消した世代を再利用する別の書き込み（id 3 を反対側へ）。
const REUSE: &str = "UPDATE vt SET embedding = '[-1.0, 0.0]' WHERE id = 3";

/// 確定済みの順位（alice・bob）。bob は同じ表に別のベクトルを持つ。
const ALICE_RANK: &str = "3;1;2";
const BOB_RANK: &str = "3;2;1";
/// Tx の中の `COPY` 後の順位（id 4 を [9,9] で挿入）。
const COPIED_RANK: &str = "4;3;1;2";
/// 世代を再利用する書き込みの後の順位（取り消した行を含まない）。
const REUSED_RANK: &str = "1;2;3";

fn world_vt(label: &str, others: bool) -> World {
    let w = world(label);
    let mut op = operator("alice");
    for q in [
        "CREATE TABLE vt (id BIGINT PRIMARY KEY, embedding VECTOR(2) NOT NULL, tag TEXT)",
        "CREATE TABLE dvt (id BIGINT PRIMARY KEY, embedding VECTOR(2) NOT NULL, tag TEXT)",
        "INSERT INTO vt (id, embedding) VALUES (1, '[1.0, 0.0]') USING OPERATION_ID 'v1'",
        "INSERT INTO vt (id, embedding) VALUES (2, '[0.0, 1.0]') USING OPERATION_ID 'v2'",
        "INSERT INTO vt (id, embedding) VALUES (3, '[5.0, 5.0]') USING OPERATION_ID 'v3'",
        "INSERT INTO dvt (id, embedding) VALUES (1, '[1.0, 0.0]') USING OPERATION_ID 'd1'",
        "INSERT INTO dvt (id, embedding) VALUES (2, '[3.0, 0.0]') USING OPERATION_ID 'd2'",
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

fn knn(w: &World, tenant: &str, q: &str) -> String {
    probe_auto(&w.core, tenant, q)
}

/// 3 テナントの確定済みの検索（`vt`）と、alice の `dvt`。
fn ranks(w: &World, others: bool) -> Vec<String> {
    let mut v = vec![knn(w, "alice", KNN), knn(w, "alice", KNN_D)];
    if others {
        v.push(knn(w, "bob", KNN));
        v.push(knn(w, "carol", KNN));
    }
    v
}

/// ケース A: ROLLBACK。Tx の中は Tx の値、Tx を持ったままの間も別セッション・別テナントは確定済みの結果、ROLLBACK の後は
/// 元の順位、同じ世代を再利用する別の書き込みを COMMIT しても取り消した行を含まず、消した表 `dvt` も確定済みのまま。
fn case_a(others: bool) -> Vec<String> {
    let w = world_vt(&format!("sql4047ca-{others}"), others);
    let mut obs = Vec::new();
    // 確定済みの検索（キャッシュを温める）。
    assert_eq!(knn(&w, "alice", KNN), ALICE_RANK);
    assert_eq!(knn(&w, "alice", KNN_D), "2;1");
    if others {
        assert_eq!(knn(&w, "bob", KNN), BOB_RANK);
        assert_eq!(knn(&w, "carol", KNN), "");
    }
    let mut a = owner("alice");
    let mut t = w.core.new_session_transaction();
    ok(&w.core, "alice", &mut a, &mut t, "BEGIN");
    ok(&w.core, "alice", &mut a, &mut t, "DROP TABLE dvt");
    assert_eq!(copy_in(&w.core, "alice", &mut a, &mut t, COPY_VT), "COPY 1");
    assert_eq!(
        probe_in_tx(&w.core, &mut a, &mut t, KNN),
        COPIED_RANK,
        "in tx"
    );
    // Tx を持ったままの間、別セッション・別テナントは確定済みの結果（`dvt` も見える）。
    assert_eq!(knn(&w, "alice", KNN), ALICE_RANK, "other session during tx");
    assert_eq!(knn(&w, "alice", KNN_D), "2;1", "dropped table during tx");
    if others {
        assert_eq!(knn(&w, "bob", KNN), BOB_RANK, "other tenant during tx");
    }
    ok(&w.core, "alice", &mut a, &mut t, "ROLLBACK");
    assert_eq!(knn(&w, "alice", KNN), ALICE_RANK, "after ROLLBACK");
    assert_eq!(knn(&w, "alice", KNN_D), "2;1", "dvt after ROLLBACK");
    obs.extend(ranks(&w, others));
    // 同じ世代を再利用する別の書き込みを COMMIT する。
    let mut c = operator("alice");
    auto(&w, "alice", &mut c, REUSE);
    assert_eq!(
        knn(&w, "alice", KNN),
        REUSED_RANK,
        "after reused generation"
    );
    assert_eq!(
        knn(&w, "alice", KNN_D),
        "2;1",
        "dvt after reused generation"
    );
    if others {
        assert_eq!(knn(&w, "bob", KNN), BOB_RANK, "other tenant after reuse");
    }
    obs.extend(ranks(&w, others));
    obs
}

/// ケース B: `ROLLBACK TO` の後に COMMIT。DROP の後の SAVEPOINT へ戻すと `COPY` の行は現れず `dvt` は消えたまま、DROP の前の
/// SAVEPOINT へ戻すと `dvt` も残る。COMMIT の後に世代を再利用する書き込みを COMMIT しても取り消した内容は現れない。
fn case_b(drop_before_savepoint: bool, others: bool) -> Vec<String> {
    let w = world_vt(
        &format!("sql4047cb-{drop_before_savepoint}-{others}"),
        others,
    );
    assert_eq!(knn(&w, "alice", KNN), ALICE_RANK);
    let mut a = owner("alice");
    let mut t = w.core.new_session_transaction();
    ok(&w.core, "alice", &mut a, &mut t, "BEGIN");
    if drop_before_savepoint {
        ok(&w.core, "alice", &mut a, &mut t, "DROP TABLE dvt");
        ok(&w.core, "alice", &mut a, &mut t, "SAVEPOINT sp");
    } else {
        ok(&w.core, "alice", &mut a, &mut t, "SAVEPOINT sp");
        ok(&w.core, "alice", &mut a, &mut t, "DROP TABLE dvt");
    }
    assert_eq!(copy_in(&w.core, "alice", &mut a, &mut t, COPY_VT), "COPY 1");
    assert_eq!(probe_in_tx(&w.core, &mut a, &mut t, KNN), COPIED_RANK);
    ok(&w.core, "alice", &mut a, &mut t, "ROLLBACK TO sp");
    assert_eq!(
        probe_in_tx(&w.core, &mut a, &mut t, KNN),
        ALICE_RANK,
        "after ROLLBACK TO"
    );
    ok(&w.core, "alice", &mut a, &mut t, "COMMIT");
    assert_eq!(knn(&w, "alice", KNN), ALICE_RANK, "after COMMIT");
    let mut obs = ranks(&w, others);
    let mut c = operator("alice");
    auto(&w, "alice", &mut c, REUSE);
    assert_eq!(
        knn(&w, "alice", KNN),
        REUSED_RANK,
        "after reused generation"
    );
    obs.extend(ranks(&w, others));
    obs
}

/// ケース C: Tx の中で `COPY` した直後に、別セッションが同じ世代を読む検索・件数は確定済みの値のまま。
#[test]
fn uncommitted_copy_is_invisible_to_other_sessions() {
    for others in [false, true] {
        let w = world_vt(&format!("sql4047cc-{others}"), others);
        assert_eq!(knn(&w, "alice", KNN), ALICE_RANK);
        let mut a = owner("alice");
        let mut t = w.core.new_session_transaction();
        ok(&w.core, "alice", &mut a, &mut t, "BEGIN");
        ok(&w.core, "alice", &mut a, &mut t, "DROP TABLE dvt");
        assert_eq!(copy_in(&w.core, "alice", &mut a, &mut t, COPY_VT), "COPY 1");
        assert_eq!(probe_auto(&w.core, "alice", "SELECT count(*) FROM vt"), "3");
        assert_eq!(
            shown(&run(
                &w.core,
                "alice",
                &mut a,
                &mut t,
                "SELECT count(*) FROM vt"
            )),
            "SELECT 1 [4]"
        );
        assert_eq!(knn(&w, "alice", KNN), ALICE_RANK);
        ok(&w.core, "alice", &mut a, &mut t, "ROLLBACK");
    }
}

#[test]
fn rollback_does_not_leak_copied_rows_or_dropped_table_absence() {
    let base = case_a(false);
    assert_eq!(base, ["3;1;2", "2;1", "1;2;3", "2;1"]);
    // 他テナントの有無で alice の観測は変わらず、bob・carol は自分の値のまま。
    let with_others = case_a(true);
    assert_eq!(with_others[..2], base[..2]);
    assert_eq!(with_others[2..4], ["3;2;1", ""]);
    assert_eq!(with_others[4..6], base[2..4]);
    assert_eq!(with_others[6..8], ["3;2;1", ""]);
}

#[test]
fn rollback_to_does_not_leak_copied_rows() {
    for drop_before in [true, false] {
        let base = case_b(drop_before, false);
        // 取り消した行は現れない。DROP は ROLLBACK TO の位置で残る・消えるが、確定した検索結果は同じ。
        assert_eq!(base[0], ALICE_RANK, "{drop_before}");
        assert_eq!(base[2], REUSED_RANK, "{drop_before}");
        let with_others = case_b(drop_before, true);
        // DROP の後の SAVEPOINT へ戻すと表は消えたまま（42P01）、DROP の前へ戻すと表は残る（順位「2;1」）。COMMIT の後も、
        // 世代を再利用する書き込みの後も同じ。
        let dvt = [
            (&base, 1, "after COMMIT"),
            (&base, 3, "after reused generation"),
            (&with_others, 1, "after COMMIT (others)"),
            (&with_others, 5, "after reused generation (others)"),
        ];
        for (obs, i, what) in dvt {
            if drop_before {
                assert!(obs[i].contains("42P01"), "{what}: {obs:?}");
            } else {
                assert_eq!(obs[i], "2;1", "{what}: {obs:?}");
            }
        }
        assert_eq!(with_others[0], base[0]);
        assert_eq!(with_others[1], base[1]);
        assert_eq!(with_others[2], BOB_RANK);
        assert_eq!(with_others[3], "");
    }
}
