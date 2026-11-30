//! DDL を積んだ Tx で行トリガつきのベクトル表を書き換えて ROLLBACK／COMMIT したとき、テーブル世代を鍵にするキャッシュ
//! （`SqlArenaCache`）が取り消した行・並びを別セッション・別テナントへ返さないことの結合テスト（Issue #3737。SQL-80・
//! TABLE-45 のポインタ。設計記録: `docs/design/explicit-transaction.md` の「#3737 の実装記録」）。
//!
//! ROLLBACK した Tx のテーブル世代は次の commit で再利用される。書き込み txn 由来の読み取りがキャッシュへ書き込む、または
//! 世代の一致判定が緩むと、取り消した行から作ったエントリが後の別セッションの検索へ返る。結果は順位つき（`ORDER BY` の距離順）の
//! id 列を絶対値で固定する。

use engine::core::EngineCore;
use engine::sql::mode::SessionState;

use crate::sql3737_common::{brief, probe_auto, probe_in_tx};
use crate::sql3737_txn_update_delete_triggers::{
    auto, ctx, ddl_session, ddl_session_for, new_core, trigger, tx, tx_ok, PUBLIC_DDL, SETUP,
};

const KNN: &str = "SELECT id FROM s.vt ORDER BY embedding <#> '[1.0, 0.0]' LIMIT 3";
const RECID: &str = "CREATE FUNCTION recid() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO audit (tg, op, o, n) VALUES (TG_NAME, TG_OP, OLD.id, NULL); RETURN NULL; END $$";

fn world(label: &str) -> (EngineCore, crate::temp_db::CleanupGuard) {
    let (core, g) = new_core(label);
    let mut s = ddl_session();
    for q in SETUP {
        auto(&core, "alice", &mut s, q);
    }
    for q in [
        "CREATE TABLE s.vt (id BIGINT PRIMARY KEY, embedding VECTOR(2) NOT NULL)",
        "INSERT INTO s.vt (id, embedding) VALUES (1, '[1.0, 0.0]') USING OPERATION_ID 'v1'",
        "INSERT INTO s.vt (id, embedding) VALUES (2, '[0.0, 1.0]') USING OPERATION_ID 'v2'",
        "INSERT INTO s.vt (id, embedding) VALUES (3, '[5.0, 5.0]') USING OPERATION_ID 'v3'",
        RECID,
        &trigger("t_u", "AFTER UPDATE", "s.vt", "ROW", "recid"),
        &trigger("t_d", "AFTER DELETE", "s.vt", "ROW", "recid"),
    ] {
        auto(&core, "alice", &mut s, q);
    }
    // bob は同名の SCHEMA・表に別のベクトルを持つ（順位が alice と異なる）。
    let mut b = ddl_session_for("bob");
    auto(&core, "bob", &mut b, "CREATE SCHEMA s");
    for q in [
        "CREATE TABLE s.vt (id BIGINT PRIMARY KEY, embedding VECTOR(2) NOT NULL)",
        "INSERT INTO s.vt (id, embedding) VALUES (1, '[0.0, 1.0]') USING OPERATION_ID 'b1'",
        "INSERT INTO s.vt (id, embedding) VALUES (2, '[1.0, 0.0]') USING OPERATION_ID 'b2'",
        "INSERT INTO s.vt (id, embedding) VALUES (3, '[2.0, 2.0]') USING OPERATION_ID 'b3'",
    ] {
        auto(&core, "bob", &mut b, q);
    }
    (core, g)
}

fn knn(core: &EngineCore, tenant: &str) -> String {
    probe_auto(core, tenant, KNN)
}

/// Tx の中の更新・削除（行トリガ発火）の後の検索は Tx の値、ROLLBACK の後に別の書き込みが同じ世代を再利用しても、
/// 別セッション・別テナントの検索は取り消した行・並びを含まない。Tx を持ったままの間も確定済みの結果。COMMIT なら新しい値。
#[test]
fn rolled_back_vector_rows_never_reach_other_sessions_through_the_reused_generation() {
    for (stmt, in_tx_rank) in [
        // id 1 を [9,9] へ: Tx の中の順位は 1・3・2。
        (
            "UPDATE s.vt SET embedding = '[9.0, 9.0]' WHERE id = 1",
            "1;3;2",
        ),
        // id 1 を削除: 3・2。
        ("DELETE FROM s.vt WHERE id = 1", "3;2"),
    ] {
        for commit in [false, true] {
            let (core, _g) = world(&format!("sql3737-arena-{commit}-{}", stmt.len()));
            // 確定済みの検索（キャッシュを温める）。
            assert_eq!(knn(&core, "alice"), "3;1;2");
            assert_eq!(knn(&core, "bob"), "3;2;1");
            let mut a = ddl_session();
            let mut txn = core.new_session_transaction();
            tx_ok(&core, "alice", &mut a, &mut txn, "BEGIN");
            tx_ok(&core, "alice", &mut a, &mut txn, PUBLIC_DDL[0]);
            let r = tx(&core, "alice", &mut a, &mut txn, stmt);
            assert!(brief(&r).ends_with(" 1"), "{}", brief(&r));
            assert_eq!(
                probe_in_tx(&core, &mut a, &mut txn, KNN),
                in_tx_rank,
                "in tx"
            );
            assert_eq!(
                probe_in_tx(&core, &mut a, &mut txn, "SELECT tg, o FROM audit"),
                if stmt.starts_with("UPDATE") {
                    "t_u,1"
                } else {
                    "t_d,1"
                }
            );
            // Tx を持ったままの間、別セッション・別テナントは確定済みの結果。
            assert_eq!(knn(&core, "alice"), "3;1;2", "other session during tx");
            assert_eq!(knn(&core, "bob"), "3;2;1", "other tenant during tx");
            if commit {
                tx_ok(&core, "alice", &mut a, &mut txn, "COMMIT");
                assert_eq!(knn(&core, "alice"), in_tx_rank, "after COMMIT");
                assert_eq!(knn(&core, "bob"), "3;2;1");
                continue;
            }
            tx_ok(&core, "alice", &mut a, &mut txn, "ROLLBACK");
            assert_eq!(knn(&core, "alice"), "3;1;2", "after ROLLBACK");
            // 同じ世代を再利用する別の書き込みを COMMIT する（id 3 を [0.5, 0.5] へ）。
            let mut c = SessionState::default();
            c.allow_ddl();
            let r = core.execute_sql_in_session(
                &ctx("alice"),
                &mut c,
                "UPDATE s.vt SET embedding = '[-1.0, 0.0]' WHERE id = 3",
            );
            assert_eq!(brief(&r), "UPDATE 1");
            // 取り消した行・並びを含まない: id 1 は [1,0] のまま先頭、id 3 は最後。
            assert_eq!(knn(&core, "alice"), "1;2;3", "after reused generation");
            assert_eq!(
                knn(&core, "bob"),
                "3;2;1",
                "other tenant after reused generation"
            );
        }
    }
}
