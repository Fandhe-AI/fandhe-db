//! DDL を積んだ Tx で `UPDATE ... FROM`・`DELETE ... USING` がベクトル表を書き換えて ROLLBACK／`ROLLBACK TO`／COMMIT したとき、
//! テーブル世代を鍵にするキャッシュ（SQL 用 arena・スカラー索引・HNSW）が取り消した行・並び・スキーマを別セッション・別テナントへ
//! 返さないことの結合テスト（Issue #4231。SQL-53・SQL-80・TABLE-45 のポインタ。設計記録: `docs/design/explicit-transaction.md` の
//! 「#4231 の実装記録」。手本は `sql3977_cache_reuse.rs`）。
//!
//! ROLLBACK した Tx のテーブル世代は次の commit で再利用される。書き込み txn 由来の読み取りがキャッシュへ書き込む、または世代の
//! 一致判定が緩むと、取り消した行から作ったエントリが後の別セッションの検索へ返る。Tx の中の読みの前後でキャッシュの統計が
//! 変わらないこと、および Tx を流さなかった世界（オラクル）と事後の結果が一致することを固定する。

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::search_engine::{self, HnswScope};
use engine::sql::mode::SessionState;
use engine::storage::Storage;

use crate::sql3737_common::{probe_auto, probe_in_tx};
use crate::sql3743_common::{ctx, ext, ok, operator, owner, run, shown};
use crate::temp_db::{unique_db_path, CleanupGuard};

const KNN: &str = "SELECT id FROM vt ORDER BY embedding <#> '[1.0, 0.0]' LIMIT 3";
const KNN_TAG: &str =
    "SELECT id FROM vt WHERE tag = 'a' ORDER BY embedding <#> '[1.0, 0.0]' LIMIT 3";
const KNN_COS: &str = "SELECT id FROM vt ORDER BY embedding <=> '[1.0, 0.0]' LIMIT 3";
const KNN_N: &str = "SELECT id FROM n ORDER BY embedding <#> '[1.0, 0.0]' LIMIT 3";
const DDL_VT: &str = "ALTER TABLE vt ADD COLUMN extra TEXT";
/// 2 形。`(名前, 文, Tx の中の順位)`。
const FORMS: [(&str, &str, &str); 2] = [
    (
        "update-from",
        "UPDATE vt SET embedding = '[9.0, 9.0]' FROM vs WHERE vt.id = vs.id AND vs.tag = 'upd'",
        "1;3;2",
    ),
    (
        "delete-using",
        "DELETE FROM vt USING vs WHERE vt.id = vs.id AND vs.tag = 'del'",
        "3;1",
    ),
];
/// 取り消した世代を再利用する別の書き込み（id 3 を反対側へ。続けて同じ行を書き直して世代をもう 1 つ進める）。
const REUSE: [&str; 2] = [
    "UPDATE vt SET embedding = '[-1.0, 0.0]' WHERE id = 3",
    "UPDATE vt SET tag = 'a' WHERE id = 1",
];

const ALICE_RANK: &str = "3;1;2";
const BOB_RANK: &str = "3;2;1";

/// 検査するキャッシュの構成。
#[derive(Clone, Copy, Debug)]
enum Kind {
    /// 既定の core（arena キャッシュ）。
    Default,
    /// 既定の core に `tag` のスカラー索引を足したもの。
    Scalar,
    /// HNSW を opt-in した core（`embedding` に HNSW 索引）。
    Hnsw,
}

fn mk(kind: Kind, label: &str, others: bool) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(label);
    let storage = Storage::open(&path).expect("open storage");
    let core = match kind {
        Kind::Hnsw => {
            let engine = search_engine::hnsw_kind(engine::hnsw::HnswParams::default())
                .expect("valid hnsw params");
            EngineCore::from_storage_with_engine(storage, engine)
                .with_hnsw_scope(HnswScope::Declared)
        }
        _ => EngineCore::from_storage(storage, Box::new(CpuScalarProvider)),
    };
    let guard = CleanupGuard(path);
    let mut op = operator("alice");
    let stmts = [
        "CREATE TABLE vt (id BIGINT PRIMARY KEY, embedding VECTOR(2) NOT NULL, tag TEXT)",
        "CREATE TABLE vs (id BIGINT PRIMARY KEY, embedding VECTOR(2) NOT NULL, tag TEXT)",
        "INSERT INTO vt (id, embedding, tag) VALUES (1, '[1.0, 0.0]', 'a') USING OPERATION_ID 'v1'",
        "INSERT INTO vt (id, embedding, tag) VALUES (2, '[0.0, 1.0]', 'b') USING OPERATION_ID 'v2'",
        "INSERT INTO vt (id, embedding, tag) VALUES (3, '[5.0, 5.0]', 'a') USING OPERATION_ID 'v3'",
        "INSERT INTO vs (id, embedding, tag) VALUES (1, '[9.0, 9.0]', 'upd') USING OPERATION_ID 's1'",
        "INSERT INTO vs (id, embedding, tag) VALUES (2, '[0.0, 1.0]', 'del') USING OPERATION_ID 's2'",
        "INSERT INTO vs (id, embedding, tag) VALUES (4, '[4.0, 4.0]', 'new') USING OPERATION_ID 's4'",
    ];
    // `owner` が束縛するロール（ID 1）。
    let mut owned: Vec<String> = vec!["CREATE ROLE owner_r".to_string()];
    owned.extend(stmts.iter().map(|q| q.to_string()));
    if !matches!(kind, Kind::Default) {
        // 索引が使われるだけの行数（上位 3 件に入らない遠いベクトル・別のタグ）を足す。
        // HNSW は 1,024 行未満では索引を使わない。
        let fill = if matches!(kind, Kind::Hnsw) {
            1100
        } else {
            400
        };
        for i in 0..fill {
            let id = 100 + i;
            owned.push(format!(
                "INSERT INTO vt (id, embedding, tag) VALUES ({id}, '[-9.0, -9.0]', 'z') USING OPERATION_ID 'fill{id}'"
            ));
        }
    }
    match kind {
        Kind::Scalar => owned.push("CREATE INDEX vt_tag ON vt (tag)".into()),
        Kind::Hnsw => owned.push("CREATE INDEX vt_hnsw ON vt USING hnsw (embedding)".into()),
        Kind::Default => {}
    }
    for q in &owned {
        core.execute_sql_in_session(&ctx("alice"), &mut op, q)
            .unwrap_or_else(|e| panic!("{q}: {e:?}"));
    }
    if others {
        // 公開表の定義は共有で、行だけがテナントごと。bob は alice と別の順位になるベクトルを持つ。carol は行を持たない。
        let mut b = operator("bob");
        for q in [
            "INSERT INTO vt (id, embedding, tag) VALUES (1, '[0.0, 1.0]', 'a') USING OPERATION_ID 'b1'",
            "INSERT INTO vt (id, embedding, tag) VALUES (2, '[1.0, 0.0]', 'b') USING OPERATION_ID 'b2'",
            "INSERT INTO vt (id, embedding, tag) VALUES (3, '[2.0, 2.0]', 'a') USING OPERATION_ID 'b3'",
        ] {
            core.execute_sql_in_session(&ctx("bob"), &mut b, q)
                .unwrap_or_else(|e| panic!("{q}: {e:?}"));
        }
    }
    (core, guard)
}

/// 確定済みの検索（alice・bob・carol の全件 KNN と、alice・bob のタグつき KNN）。
fn states(core: &EngineCore, others: bool) -> Vec<String> {
    let mut v = vec![probe_auto(core, "alice", KNN)];
    v.push(if others {
        probe_auto(core, "bob", KNN)
    } else {
        String::new()
    });
    v.push(if others {
        probe_auto(core, "carol", KNN)
    } else {
        String::new()
    });
    v.push(probe_auto(core, "alice", KNN_TAG));
    v.push(if others {
        probe_auto(core, "bob", KNN_TAG)
    } else {
        String::new()
    });
    // HNSW 索引が使われる形（コサイン距離）。
    v.push(probe_auto(core, "alice", KNN_COS));
    v.push(if others {
        probe_auto(core, "bob", KNN_COS)
    } else {
        String::new()
    });
    v
}

/// 世代を鍵にするキャッシュの統計（件数・lookup・構築。Tx の中の読みで変わってはならない値）。
fn stats(core: &EngineCore) -> String {
    let a = core.sql_arena_cache_stats();
    let s = core.scalar_index_cache_stats();
    let h = core.hnsw_index_cache_stats();
    format!(
        "arena {} {} {} | scalar {} {} {} {} | hnsw {} {} {} {}",
        a.entries,
        a.hits,
        a.misses,
        s.entries,
        s.hits,
        s.misses,
        s.builds,
        h.hits,
        h.misses,
        h.builds,
        h.rebuilds
    )
}

fn reuse(core: &EngineCore) {
    let mut c = operator("alice");
    for q in REUSE {
        core.execute_sql_in_session(&ctx("alice"), &mut c, q)
            .unwrap_or_else(|e| panic!("{q}: {e:?}"));
    }
}

fn dml<'a>(
    core: &'a EngineCore,
    s: &mut SessionState,
    t: &mut engine::sql::transaction::SessionTransaction<'a>,
    extended: bool,
    q: &str,
) {
    let r = if extended {
        ext(core, "alice", s, t, q)
    } else {
        run(core, "alice", s, t, q)
    };
    assert!(r.is_ok(), "{q}: {}", shown(&r));
}

/// ケース A: ROLLBACK。Tx の中は Tx の値でキャッシュの統計が動かず、Tx を持ったままの間も別セッション・別テナントは確定済みの
/// 結果、ROLLBACK と世代を再利用する書き込みの後は、Tx を流さなかった世界と一致する。
fn case_a(kind: Kind, form: usize, extended: bool, others: bool) -> Vec<String> {
    let (name, stmt, in_tx_rank) = FORMS[form];
    // 追加行（スカラー索引・HNSW の世界）の遠いベクトルは、削除で空いた 3 位に入る。
    let in_tx_rank = if matches!(kind, Kind::Default) || form == 0 {
        in_tx_rank
    } else {
        "3;1;100"
    };
    let tag = format!("{kind:?}-{name}-{extended}-{others}");
    let (core, _g) = mk(kind, &format!("sql4231ca-{tag}"), others);
    // 1 回目でキャッシュ・索引を構築し、2 回目でそれを使う。
    let _ = states(&core, others);
    let w0 = states(&core, others);
    assert_eq!(w0[0], ALICE_RANK, "{tag}: warm");
    // 確定済みの読みが対象のキャッシュを実際に通っている（Tx の中の統計の不変がキャッシュ未使用による自明な成立でない）。
    match kind {
        Kind::Default => assert!(core.sql_arena_cache_stats().entries > 0, "{tag}"),
        Kind::Scalar => {
            let s = core.scalar_index_cache_stats();
            assert!(s.index_scans > 0, "{tag}: {s:?}");
        }
        Kind::Hnsw => {
            let h = core.hnsw_index_cache_stats();
            assert!(h.hits + h.builds > 0, "{tag}: {h:?}");
        }
    }
    if others {
        assert_eq!(w0[1], BOB_RANK, "{tag}: warm bob");
        assert_eq!(w0[2], "", "{tag}: warm carol");
    }
    let mut a = owner("alice");
    let mut t = core.new_session_transaction();
    ok(&core, "alice", &mut a, &mut t, "BEGIN");
    ok(&core, "alice", &mut a, &mut t, DDL_VT);
    dml(&core, &mut a, &mut t, extended, stmt);
    let before = stats(&core);
    assert_eq!(
        probe_in_tx(&core, &mut a, &mut t, KNN),
        in_tx_rank,
        "{tag}: in tx"
    );
    let _ = probe_in_tx(&core, &mut a, &mut t, KNN_TAG);
    let _ = probe_in_tx(&core, &mut a, &mut t, KNN_COS);
    assert_eq!(
        stats(&core),
        before,
        "{tag}: a tx read must not touch the caches"
    );
    assert_eq!(states(&core, others), w0, "{tag}: other sessions during tx");
    ok(&core, "alice", &mut a, &mut t, "ROLLBACK");
    assert_eq!(states(&core, others), w0, "{tag}: after ROLLBACK");
    reuse(&core);
    let got = states(&core, others);

    let (oracle, _g2) = mk(kind, &format!("sql4231cao-{tag}"), others);
    let _ = states(&oracle, others);
    reuse(&oracle);
    assert_eq!(
        got,
        states(&oracle, others),
        "{tag}: vs a world that never ran the tx"
    );
    got
}

/// ケース B: `ROLLBACK TO` の後に COMMIT。Tx の中の検索は結合 DML の前の順位に戻り、COMMIT の後は DDL の列だけが確定する
/// （結合 DML を含まない）。その後に世代を再利用する書き込みを COMMIT しても取り消した内容は現れない。
fn case_b(kind: Kind, form: usize, extended: bool, others: bool) -> Vec<String> {
    let (name, stmt, in_tx_rank) = FORMS[form];
    // 追加行（スカラー索引・HNSW の世界）の遠いベクトルは、削除で空いた 3 位に入る。
    let in_tx_rank = if matches!(kind, Kind::Default) || form == 0 {
        in_tx_rank
    } else {
        "3;1;100"
    };
    let tag = format!("{kind:?}-{name}-{extended}-{others}");
    let (core, _g) = mk(kind, &format!("sql4231cb-{tag}"), others);
    // 1 回目でキャッシュ・索引を構築し、2 回目でそれを使う。
    let _ = states(&core, others);
    let w0 = states(&core, others);
    let mut a = owner("alice");
    let mut t = core.new_session_transaction();
    ok(&core, "alice", &mut a, &mut t, "BEGIN");
    ok(&core, "alice", &mut a, &mut t, DDL_VT);
    ok(&core, "alice", &mut a, &mut t, "SAVEPOINT sp");
    dml(&core, &mut a, &mut t, extended, stmt);
    assert_eq!(
        probe_in_tx(&core, &mut a, &mut t, KNN),
        in_tx_rank,
        "{tag}: in tx"
    );
    ok(&core, "alice", &mut a, &mut t, "ROLLBACK TO sp");
    assert_eq!(
        probe_in_tx(&core, &mut a, &mut t, KNN),
        ALICE_RANK,
        "{tag}: after ROLLBACK TO"
    );
    ok(&core, "alice", &mut a, &mut t, "COMMIT");
    assert_eq!(states(&core, others), w0, "{tag}: after COMMIT");
    let col = probe_auto(
        &core,
        "alice",
        "SELECT id, extra FROM vt WHERE id < 10 ORDER BY id",
    );
    assert_eq!(col, "1,NULL;2,NULL;3,NULL", "{tag}: column");
    reuse(&core);
    let got = states(&core, others);

    let (oracle, _g2) = mk(kind, &format!("sql4231cbo-{tag}"), others);
    let mut op = operator("alice");
    oracle
        .execute_sql_in_session(&ctx("alice"), &mut op, DDL_VT)
        .expect("ddl");
    let _ = states(&oracle, others);
    reuse(&oracle);
    assert_eq!(
        got,
        states(&oracle, others),
        "{tag}: vs the committed-ddl world"
    );
    got
}

/// ケース C: 同じ Tx で作った表 `n` に結合 DML し、ROLLBACK した後に別セッションが同名の `n` を別のスキーマで作る。
/// 取り消した表のスキーマ・行が別セッション・別テナントの読みへ出ない（Tx を一度も流さない世界と一致）。
fn case_c(in_tx: bool, form: usize, extended: bool) -> Vec<String> {
    let (core, _g) = mk(
        Kind::Default,
        &format!("sql4231cc-{in_tx}-{form}-{extended}"),
        true,
    );
    let mut obs = Vec::new();
    if in_tx {
        let mut a = operator("alice");
        let mut t = core.new_session_transaction();
        ok(&core, "alice", &mut a, &mut t, "BEGIN");
        for q in [
            "CREATE TABLE n (id BIGINT PRIMARY KEY, embedding VECTOR(2) NOT NULL, extra TEXT)",
            "INSERT INTO n (id, embedding, extra) VALUES (1, '[1.0, 0.0]', 'x') USING OPERATION_ID 'n1'",
            "INSERT INTO n (id, embedding, extra) VALUES (2, '[0.0, 1.0]', 'y') USING OPERATION_ID 'n2'",
        ] {
            ok(&core, "alice", &mut a, &mut t, q);
        }
        let q = if form == 0 {
            "UPDATE n SET embedding = '[3.0, 3.0]' FROM vs WHERE n.id = vs.id AND vs.tag = 'del'"
        } else {
            "DELETE FROM n USING vs WHERE n.id = vs.id AND vs.tag = 'del'"
        };
        dml(&core, &mut a, &mut t, extended, q);
        let in_rank = probe_in_tx(&core, &mut a, &mut t, KNN_N);
        assert_eq!(in_rank, if form == 0 { "2;1" } else { "1" }, "in tx");
        // Tx を持ったままの間、別セッション・他テナントには表 `n` が見えない。
        for tenant in ["alice", "bob"] {
            let seen = probe_auto(&core, tenant, KNN_N);
            assert!(seen.starts_with("probe failed"), "{tenant}: {seen}");
        }
        ok(&core, "alice", &mut a, &mut t, "ROLLBACK");
    }
    obs.push(probe_auto(&core, "alice", KNN_N));
    obs.push(probe_auto(&core, "bob", "SELECT * FROM n"));
    let mut c = operator("alice");
    for q in [
        "CREATE TABLE n (id BIGINT PRIMARY KEY, embedding VECTOR(2) NOT NULL, label TEXT)",
        "INSERT INTO n (id, embedding, label) VALUES (7, '[1.0, 0.0]', 'l7') USING OPERATION_ID 'n7'",
        "INSERT INTO n (id, embedding, label) VALUES (8, '[0.0, 3.0]', 'l8') USING OPERATION_ID 'n8'",
    ] {
        core.execute_sql_in_session(&ctx("alice"), &mut c, q)
            .unwrap_or_else(|e| panic!("{q}: {e:?}"));
    }
    obs.push(probe_auto(&core, "alice", KNN_N));
    obs.push(probe_auto(&core, "alice", "SELECT * FROM n ORDER BY id"));
    obs.push(probe_auto(&core, "alice", "SELECT extra FROM n"));
    obs.push(probe_auto(&core, "bob", "SELECT * FROM n"));
    obs
}

/// ケース A（arena・スカラー索引・HNSW × 2 形 × 簡易・拡張）: 取り消した行・並びが世代の再利用を通じて漏れない。
/// 他テナントの有無で alice の観測は変わらない。
#[test]
fn rolled_back_joined_dml_never_reaches_other_sessions_through_the_reused_generation() {
    for kind in [Kind::Default, Kind::Scalar, Kind::Hnsw] {
        for form in 0..2 {
            for extended in [false, true] {
                let without = case_a(kind, form, extended, false);
                let with = case_a(kind, form, extended, true);
                assert_eq!(without[0], with[0], "{kind:?} f={form} ext={extended}");
                assert_eq!(without[3], with[3], "{kind:?} f={form} ext={extended}");
                assert_eq!(with[2], "", "carol has no rows");
            }
        }
    }
}

/// ケース A の絶対値（既定の core）: 世代を再利用する書き込みの後の順位に、取り消した行・並びを含まない。
#[test]
fn reused_generation_ranks_are_pinned_for_the_default_core() {
    for form in 0..2 {
        let v = case_a(Kind::Default, form, false, true);
        assert_eq!(v[0], "1;2;3", "alice");
        assert_eq!(v[1], BOB_RANK, "bob");
        assert_eq!(v[2], "", "carol");
    }
}

/// ケース B: `ROLLBACK TO` で巻き戻した結合 DML は COMMIT の後にも現れず、DDL の列だけが確定する。
#[test]
fn savepoint_rolled_back_joined_dml_never_appears_after_commit() {
    for kind in [Kind::Default, Kind::Scalar, Kind::Hnsw] {
        for form in 0..2 {
            for extended in [false, true] {
                let without = case_b(kind, form, extended, false);
                let with = case_b(kind, form, extended, true);
                assert_eq!(without[0], with[0], "{kind:?} f={form} ext={extended}");
            }
        }
    }
}

/// ケース C: 同じ Tx で作った表 `n` のスキーマ・行・KNN の結果は、ROLLBACK の後に別セッションが作った同名の表へ漏れない。
#[test]
fn rolled_back_table_schema_never_reaches_a_recreated_table() {
    for form in 0..2 {
        for extended in [false, true] {
            let base = case_c(false, form, extended);
            let world = case_c(true, form, extended);
            assert_eq!(world, base, "f={form} ext={extended}");
            assert!(base[0].starts_with("probe failed"), "{}", base[0]);
            assert_eq!(base[2], "7;8");
            assert!(base[4].starts_with("probe failed: 42703"), "{}", base[4]);
        }
    }
}
