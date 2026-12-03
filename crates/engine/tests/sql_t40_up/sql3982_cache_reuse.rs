//! `dropped` の Tx で `INSERT`・`INSERT ... SELECT`（`ON CONFLICT DO UPDATE` を含む）がベクトル表（と、トリガが書くベクトル表）
//! を書き換えて ROLLBACK／`ROLLBACK TO`／COMMIT したとき、テーブル世代を鍵にするキャッシュ（`SqlArenaCache`。KNN の結果を含む）
//! が取り消した行・並び・スキーマを別セッション・別テナントへ返さないことの結合テスト（Issue #3982。SQL-80・TABLE-45 の
//! ポインタ。設計記録: `docs/design/explicit-transaction.md` の「#3982 の実装記録」。手本は `sql3977_cache_reuse.rs`）。
//!
//! ROLLBACK した Tx のテーブル世代は次の commit で再利用される。書き込み txn 由来の読み取りがキャッシュへ書き込む、または
//! 世代の一致判定が緩むと、取り消した行から作ったエントリが後の別セッションの検索へ返る。結果は順位つきの id 列を絶対値で
//! 固定する。HNSW・スカラー索引のキャッシュは opt-in の core が要るため対象外。

use crate::sql3737_common::{probe_auto, probe_in_tx};
use crate::sql3743_common::{auto, ext, ok, operator, owner, run, shown, world, World};

const KNN: &str = "SELECT id FROM s.vt ORDER BY embedding <#> '[1.0, 0.0]' LIMIT 5";
const KNN_VA: &str = "SELECT id FROM va ORDER BY embedding <#> '[1.0, 0.0]' LIMIT 5";
const KNN_N: &str = "SELECT id FROM n ORDER BY embedding <#> '[1.0, 0.0]' LIMIT 5";
/// 取り消した世代を再利用する別の書き込み（id 3 を反対側へ）。
const REUSE: &str = "UPDATE s.vt SET embedding = '[-1.0, 0.0]' WHERE id = 3";

/// 文の 4 形（`s.vt` への挿入。`AFTER INSERT` のトリガが挿入行を `va` へ書く）。
const FORMS: [(&str, &str); 4] = [
    (
        "values",
        "INSERT INTO s.vt (id, embedding) VALUES (4, '[4.0, 4.0]'), (5, '[-1.0, 0.0]') USING OPERATION_ID 'f1'",
    ),
    (
        "select",
        "INSERT INTO s.vt (id, embedding) SELECT id, embedding FROM vs WHERE id >= 4 USING OPERATION_ID 'f1'",
    ),
    (
        "values-do-update",
        "INSERT INTO s.vt (id, embedding) VALUES (1, '[9.0, 9.0]'), (4, '[4.0, 4.0]') ON CONFLICT (id) DO UPDATE SET embedding = EXCLUDED.embedding USING OPERATION_ID 'f1'",
    ),
    (
        "select-do-update",
        "INSERT INTO s.vt (id, embedding) SELECT id, embedding FROM vs WHERE id IN (1, 4) ON CONFLICT (id) DO UPDATE SET embedding = EXCLUDED.embedding USING OPERATION_ID 'f1'",
    ),
];

/// 確定済みの順位（alice・bob）。bob は同じ表に別のベクトルを持つ。
const ALICE_RANK: &str = "3;1;2";
const BOB_RANK: &str = "3;2;1";
/// 世代を再利用する書き込みの後の順位（取り消した行・並びを含まない）。
const REUSED_RANK: &str = "1;2;3";

fn world_vt(label: &str, others: bool) -> World {
    let w = world(label);
    let mut op = operator("alice");
    for q in [
        "CREATE TABLE dx (k INTEGER)",
        "CREATE SCHEMA s",
        "CREATE TABLE s.vt (id BIGINT PRIMARY KEY, embedding VECTOR(2) NOT NULL)",
        "CREATE TABLE va (id BIGINT PRIMARY KEY, embedding VECTOR(2) NOT NULL)",
        "CREATE TABLE vs (id BIGINT PRIMARY KEY, embedding VECTOR(2) NOT NULL, tag TEXT)",
        "INSERT INTO s.vt (id, embedding) VALUES (1, '[1.0, 0.0]') USING OPERATION_ID 'v1'",
        "INSERT INTO s.vt (id, embedding) VALUES (2, '[0.0, 1.0]') USING OPERATION_ID 'v2'",
        "INSERT INTO s.vt (id, embedding) VALUES (3, '[5.0, 5.0]') USING OPERATION_ID 'v3'",
        "INSERT INTO vs (id, embedding, tag) VALUES (1, '[9.0, 9.0]', 'x') USING OPERATION_ID 's1'",
        "INSERT INTO vs (id, embedding, tag) VALUES (4, '[4.0, 4.0]', 'x') USING OPERATION_ID 's4'",
        "INSERT INTO vs (id, embedding, tag) VALUES (5, '[-1.0, 0.0]', 'x') USING OPERATION_ID 's5'",
    ] {
        auto(&w, "alice", &mut op, q);
    }
    if others {
        // 公開表の定義は共有で、行だけがテナントごと。bob は alice と別の順位になるベクトルを持つ。carol は行を持たない。
        for tenant in ["bob", "carol"] {
            let mut t = operator(tenant);
            for q in [
                "CREATE SCHEMA s",
                "CREATE TABLE s.vt (id BIGINT PRIMARY KEY, embedding VECTOR(2) NOT NULL)",
            ] {
                auto(&w, tenant, &mut t, q);
            }
        }
        let mut b = operator("bob");
        for q in [
            "INSERT INTO s.vt (id, embedding) VALUES (1, '[0.0, 1.0]') USING OPERATION_ID 'b1'",
            "INSERT INTO s.vt (id, embedding) VALUES (2, '[1.0, 0.0]') USING OPERATION_ID 'b2'",
            "INSERT INTO s.vt (id, embedding) VALUES (3, '[2.0, 2.0]') USING OPERATION_ID 'b3'",
        ] {
            auto(&w, "bob", &mut b, q);
        }
    }
    // トリガは確定済みの挿入の後に作る（alice・bob の初期行は `va` へ流れない）。
    for q in [
        "CREATE FUNCTION cp() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO va (id, embedding) VALUES (NEW.id, '[0.5, 0.5]'); RETURN NULL; END $$",
        "CREATE TRIGGER a_r AFTER INSERT ON s.vt FOR EACH ROW EXECUTE FUNCTION cp()",
    ] {
        auto(&w, "alice", &mut op, q);
    }
    w
}

fn knn(w: &World, tenant: &str) -> String {
    probe_auto(&w.core, tenant, KNN)
}

/// 3 テナントの確定済みの検索（alice・bob・carol の `s.vt`、alice の `va`）。
fn ranks(w: &World) -> Vec<String> {
    vec![
        knn(w, "alice"),
        knn(w, "bob"),
        knn(w, "carol"),
        probe_auto(&w.core, "alice", KNN_VA),
        probe_auto(&w.core, "bob", KNN_VA),
    ]
}

fn fire<'a>(
    w: &'a World,
    s: &mut engine::sql::mode::SessionState,
    t: &mut engine::sql::transaction::SessionTransaction<'a>,
    extended: bool,
    sql: &str,
) {
    let r = if extended {
        ext(&w.core, "alice", s, t, sql)
    } else {
        run(&w.core, "alice", s, t, sql)
    };
    assert!(r.is_ok(), "{}", shown(&r));
}

/// ケース A: ROLLBACK。Tx の中は Tx の値、Tx を持ったままの間も別セッション・別テナントは確定済みの結果、ROLLBACK の後は
/// 元の順位、同じ世代を再利用する別の書き込みを COMMIT しても取り消した行・並びを含まない。返り値は
/// `(Tx の中の s.vt・va の順位, ROLLBACK の後の ranks, 再利用の後の ranks)`。
fn case_a(form: usize, extended: bool, others: bool) -> (Vec<String>, Vec<String>, Vec<String>) {
    let w = world_vt(&format!("sql3982ca-{form}-{extended}-{others}"), others);
    // 確定済みの検索（キャッシュを温める）。
    assert_eq!(knn(&w, "alice"), ALICE_RANK);
    assert_eq!(probe_auto(&w.core, "alice", KNN_VA), "");
    if others {
        assert_eq!(knn(&w, "bob"), BOB_RANK);
        assert_eq!(knn(&w, "carol"), "");
    }
    let mut a = owner("alice");
    let mut t = w.core.new_session_transaction();
    ok(&w.core, "alice", &mut a, &mut t, "BEGIN");
    ok(&w.core, "alice", &mut a, &mut t, "DROP TABLE dx");
    fire(&w, &mut a, &mut t, extended, FORMS[form].1);
    let in_tx = vec![
        probe_in_tx(&w.core, &mut a, &mut t, KNN),
        probe_in_tx(&w.core, &mut a, &mut t, KNN_VA),
    ];
    // Tx を持ったままの間、別セッション・別テナントは確定済みの結果。
    assert_eq!(knn(&w, "alice"), ALICE_RANK, "other session during tx");
    assert_eq!(probe_auto(&w.core, "alice", KNN_VA), "", "va during tx");
    if others {
        assert_eq!(knn(&w, "bob"), BOB_RANK, "other tenant during tx");
        assert_eq!(probe_auto(&w.core, "bob", KNN_VA), "", "bob va during tx");
        assert_eq!(knn(&w, "carol"), "", "carol during tx");
    }
    ok(&w.core, "alice", &mut a, &mut t, "ROLLBACK");
    let after_rollback = ranks(&w);
    assert_eq!(after_rollback[0], ALICE_RANK, "after ROLLBACK");
    // 同じ世代を再利用する別の書き込みを COMMIT する。
    let mut c = operator("alice");
    auto(&w, "alice", &mut c, REUSE);
    let after_reuse = ranks(&w);
    (in_tx, after_rollback, after_reuse)
}

/// ケース B: `ROLLBACK TO` の後に COMMIT。DROP だけが確定し（`dx` が無い）、INSERT・トリガ由来の行は COMMIT の後にも、
/// 世代を再利用する書き込みの後にも現れない。
fn case_b(form: usize, others: bool) -> Vec<String> {
    let w = world_vt(&format!("sql3982cb-{form}-{others}"), others);
    assert_eq!(knn(&w, "alice"), ALICE_RANK);
    let mut a = owner("alice");
    let mut t = w.core.new_session_transaction();
    ok(&w.core, "alice", &mut a, &mut t, "BEGIN");
    ok(&w.core, "alice", &mut a, &mut t, "DROP TABLE dx");
    ok(&w.core, "alice", &mut a, &mut t, "SAVEPOINT sp");
    ok(&w.core, "alice", &mut a, &mut t, FORMS[form].1);
    ok(&w.core, "alice", &mut a, &mut t, "ROLLBACK TO sp");
    assert_eq!(probe_in_tx(&w.core, &mut a, &mut t, KNN), ALICE_RANK);
    assert_eq!(probe_in_tx(&w.core, &mut a, &mut t, KNN_VA), "");
    ok(&w.core, "alice", &mut a, &mut t, "COMMIT");
    let mut obs = vec![probe_auto(&w.core, "alice", "SELECT k FROM dx")];
    obs.extend(ranks(&w));
    let mut c = operator("alice");
    auto(&w, "alice", &mut c, REUSE);
    obs.extend(ranks(&w));
    obs
}

/// ケース C: 同じ Tx で作った表 `n` に `INSERT ... SELECT` し、ROLLBACK した後に別セッションが同名の `n` を別のスキーマで作る。
/// `in_tx` が偽なら Tx を一度も流さない基準の世界。
fn case_c(in_tx: bool, extended: bool, others: bool) -> Vec<String> {
    let w = world_vt(&format!("sql3982cc-{in_tx}-{extended}-{others}"), others);
    let mut obs = Vec::new();
    if in_tx {
        let mut a = operator("alice");
        let mut t = w.core.new_session_transaction();
        ok(&w.core, "alice", &mut a, &mut t, "BEGIN");
        ok(&w.core, "alice", &mut a, &mut t, "DROP TABLE dx");
        ok(
            &w.core,
            "alice",
            &mut a,
            &mut t,
            "CREATE TABLE n (id BIGINT PRIMARY KEY, embedding VECTOR(2) NOT NULL, extra TEXT)",
        );
        fire(
            &w,
            &mut a,
            &mut t,
            extended,
            "INSERT INTO n (id, embedding, extra) SELECT id, embedding, tag FROM vs USING OPERATION_ID 'n1'",
        );
        assert_eq!(
            probe_in_tx(&w.core, &mut a, &mut t, KNN_N),
            "1;4;5",
            "in tx"
        );
        assert_eq!(
            probe_in_tx(
                &w.core,
                &mut a,
                &mut t,
                "SELECT id, extra FROM n ORDER BY id"
            ),
            "1,x;4,x;5,x"
        );
        // Tx を持ったままの間、他のセッション・他テナントには表 `n` が見えない。
        obs.push(probe_auto(&w.core, "alice", KNN_N));
        obs.push(probe_auto(&w.core, "bob", KNN_N));
        ok(&w.core, "alice", &mut a, &mut t, "ROLLBACK");
    }
    // 取り消した後の別セッション・他テナントの読み（表が無い）。
    obs.push(probe_auto(&w.core, "alice", KNN_N));
    obs.push(probe_auto(&w.core, "bob", "SELECT * FROM n"));
    obs.push(probe_auto(&w.core, "carol", "SELECT * FROM n"));
    // 別セッションが同名の表を別のスキーマ（列名が違う）で作る。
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
    obs.push(probe_auto(&w.core, "bob", "SELECT * FROM n"));
    obs.push(probe_auto(&w.core, "carol", "SELECT * FROM n"));
    obs
}

/// 各形の Tx の中の順位（絶対値）。`(s.vt, va)`。
const IN_TX: [(&str, &str); 4] = [
    ("3;4;1;2;5", "4;5"),
    ("3;4;1;2;5", "4;5"),
    ("1;3;4;2", "4"),
    ("1;3;4;2", "4"),
];

/// ケース A: 取り消した行・並びが世代の再利用を通じて漏れない。他テナントの有無で alice の観測は変わらず、bob の検索は常に
/// 確定済みの順位のまま。簡易・拡張とも同じ観測になる。
#[test]
#[allow(clippy::needless_range_loop)]
fn rolled_back_insert_rows_never_reach_other_sessions_through_the_reused_generation() {
    for form in 0..FORMS.len() {
        let base = case_a(form, false, true);
        for extended in [false, true] {
            let without = case_a(form, extended, false);
            let with = case_a(form, extended, true);
            assert_eq!(without.0, with.0, "in tx: {form} ext={extended}");
            assert_eq!(without.0, base.0, "ext vs simple: {form}");
            // alice の観測（先頭の要素と `va`）は他テナントの有無で一致する。
            assert_eq!(without.1[0], with.1[0]);
            assert_eq!(without.1[3], with.1[3]);
            assert_eq!(without.2[0], with.2[0]);
            // ROLLBACK の後: 元の順位・`va` は空。
            assert_eq!(
                with.1,
                [ALICE_RANK, BOB_RANK, "", "", ""],
                "after rollback: {form} ext={extended}"
            );
            // 世代を再利用する書き込みの後: 取り消した行・並びを含まず、他テナントは変わらない。
            assert_eq!(
                with.2,
                [REUSED_RANK, BOB_RANK, "", "", ""],
                "after reuse: {form} ext={extended}"
            );
            assert_eq!((with.0[0].as_str(), with.0[1].as_str()), IN_TX[form]);
        }
    }
}

/// ケース B: `ROLLBACK TO` で巻き戻した INSERT・トリガ由来の行は COMMIT の後にも現れず、DROP だけが確定する。
#[test]
fn savepoint_rolled_back_insert_never_appears_after_commit() {
    for form in 0..FORMS.len() {
        let without = case_b(form, false);
        let with = case_b(form, true);
        assert!(
            with[0].starts_with("probe failed: 42P01"),
            "dx dropped: {}",
            with[0]
        );
        assert_eq!(without[0], with[0]);
        // COMMIT の後（ranks）と、再利用の後（ranks）。
        assert_eq!(
            with[1..6],
            [ALICE_RANK, BOB_RANK, "", "", ""],
            "form {form}"
        );
        assert_eq!(
            with[6..11],
            [REUSED_RANK, BOB_RANK, "", "", ""],
            "form {form}"
        );
        assert_eq!(without[1], with[1]);
        assert_eq!(without[6], with[6]);
    }
}

/// ケース C: 同じ Tx で作った表 `n` のスキーマ・行・KNN の結果は、ROLLBACK の後に別セッションが作った同名の表へ漏れない。
/// Tx を一度も流さない基準の世界と観測が完全に一致し、他テナントの有無でも変わらない。
#[test]
fn rolled_back_table_schema_never_reaches_a_recreated_table() {
    for extended in [false, true] {
        for others in [false, true] {
            let base = case_c(false, extended, others);
            let world = case_c(true, extended, others);
            // Tx を持ったままの間の観測（先頭の 2 要素）を除いた残りが基準と一致する。
            assert_eq!(world[2..], base[..], "ext={extended} others={others}");
            // Tx を持ったままの間、別セッション・他テナントの `n` は未コミットの表が無い読み（表が無い失敗）と一致する。
            assert!(base[0].starts_with("probe failed"), "{}", base[0]);
            for (i, seen) in world[..2].iter().enumerate() {
                assert_eq!(*seen, base[0], "in-tx leak i={i} ext={extended}");
            }
            // 新しい定義の内容だけが出る（取り消した表の列 `extra`・行は出ない）。
            let tail = &world[world.len() - 5..];
            assert_eq!(tail[0], "7;8");
            assert_eq!(tail[1], "7,Vector([1.0, 0.0]),l7;8,Vector([0.0, 3.0]),l8");
            assert!(tail[2].starts_with("probe failed: 42703"), "{}", tail[2]);
        }
    }
}
