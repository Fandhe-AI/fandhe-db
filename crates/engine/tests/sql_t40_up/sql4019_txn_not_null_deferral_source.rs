//! DDL を積んだ Tx の `UPDATE` で、NOT NULL 検査の延期判定が確定済みの世界と同じ結果になることの結合テスト
//! （Issue #4019。SQL-80 のポインタ。親: #3699。設計記録: `docs/design/explicit-transaction.md` の
//! 「#4019 の実装記録」）。
//!
//! 方式は sql3737 と同じオラクル一致。SCHEMA 配下の表への `SET NOT NULL`・`ADD COLUMN ... NOT NULL DEFAULT` を
//! 「同じ Tx に積んだ世界」と「自動コミットで先に確定させた世界」で、確定済みのトリガ（なし・BEFORE 行・
//! `UPDATE OF`・AFTER のみ・文のみ）と SET 列・行の有無の行列を簡易・拡張クエリの両経路で動かし、結果・
//! コマンドタグ・SQLSTATE・文言が一致することを固定する。あわせて `23502` と `UPDATE 0` の差から
//! 行の存在が漏れないこと、他テナントの同名の表・トリガ・行が応答に影響しないことを固定する。
//! 延期判定は定義（カタログ）だけを読み、行は読まない。

use engine::sql::mode::SessionState;
use engine::sql::transaction::SessionTransaction;

use super::sql3737_txn_update_delete_triggers::{
    auto, ctx, ddl_session_for, ext, new_core, show, tx, tx_ok,
};

const SETUP: [&str; 4] = [
    "CREATE SCHEMA s",
    "CREATE TABLE s.nn (id BIGINT PRIMARY KEY, x INTEGER, y INTEGER NOT NULL)",
    "INSERT INTO s.nn (id, x, y) VALUES (1, 1, 1) USING OPERATION_ID 'nn1'",
    "CREATE FUNCTION fixnn() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN IF NEW.x IS NULL THEN NEW.x := 5; END IF; RETURN NEW; END $$",
];

/// Tx に積む DDL（SCHEMA 配下の表。`schema_alter_shape_allowed` が受理する形）。
const TXN_DDL: [&str; 2] = [
    "ALTER TABLE s.nn ALTER COLUMN x SET NOT NULL",
    "ALTER TABLE s.nn ADD COLUMN z INTEGER NOT NULL DEFAULT 0",
];

/// 確定済みのトリガの形（名前・定義）。`None` はトリガなし。
const TRIGGERS: [(&str, Option<&str>); 6] = [
    ("none", None),
    (
        "before_row",
        Some("CREATE TRIGGER t1 BEFORE UPDATE ON s.nn FOR EACH ROW EXECUTE FUNCTION fixnn()"),
    ),
    (
        "before_of_x",
        Some("CREATE TRIGGER t1 BEFORE UPDATE OF x ON s.nn FOR EACH ROW EXECUTE FUNCTION fixnn()"),
    ),
    (
        "before_of_y",
        Some("CREATE TRIGGER t1 BEFORE UPDATE OF y ON s.nn FOR EACH ROW EXECUTE FUNCTION fixnn()"),
    ),
    (
        "after_row",
        Some("CREATE TRIGGER t1 AFTER UPDATE ON s.nn FOR EACH ROW EXECUTE FUNCTION fixnn()"),
    ),
    (
        "before_stmt",
        Some("CREATE TRIGGER t1 BEFORE UPDATE ON s.nn FOR EACH STATEMENT EXECUTE FUNCTION fixnn()"),
    ),
];

const STMTS: [&str; 8] = [
    "UPDATE s.nn SET x = NULL WHERE id = 1",
    "UPDATE s.nn SET x = NULL WHERE id = 99",
    "UPDATE s.nn SET z = NULL WHERE id = 1",
    "UPDATE s.nn SET z = NULL WHERE id = 99",
    "UPDATE s.nn SET y = NULL WHERE id = 1",
    "UPDATE s.nn SET y = NULL WHERE id = 99",
    "UPDATE s.nn SET x = DEFAULT WHERE id = 1",
    "UPDATE s.nn SET x = DEFAULT WHERE id = 99",
];

/// 世界を組んで 1 文を流し、結果の表示を返す（失敗した Tx はそのまま ROLLBACK する）。
fn run(label: &str, ddl_in_tx: bool, extended: bool, trigger: Option<&str>, sql: &str) -> String {
    let (core, _g) = new_core(&format!("sql4019-{label}-{ddl_in_tx}-{extended}"));
    let mut session = ddl_session_for("alice");
    for q in SETUP.iter().chain(trigger.iter()) {
        auto(&core, "alice", &mut session, q);
    }
    if !ddl_in_tx {
        for q in TXN_DDL {
            auto(&core, "alice", &mut session, q);
        }
    }
    let mut txn = core.new_session_transaction();
    tx_ok(&core, "alice", &mut session, &mut txn, "BEGIN");
    if ddl_in_tx {
        for q in TXN_DDL {
            tx_ok(&core, "alice", &mut session, &mut txn, q);
        }
    }
    let r = if extended {
        ext(&core, "alice", &mut session, &mut txn, sql)
    } else {
        tx(&core, "alice", &mut session, &mut txn, sql)
    };
    let out = show(&r);
    let _ = tx(&core, "alice", &mut session, &mut txn, "ROLLBACK");
    out
}

/// DDL を Tx に積んだ世界と確定させた世界が、全ての組（トリガ × 文 × 経路）で一致する。
#[test]
fn txn_ddl_world_matches_the_committed_oracle() {
    for (label, trigger) in TRIGGERS {
        for sql in STMTS {
            for extended in [false, true] {
                let want = run(label, false, extended, trigger, sql);
                let got = run(label, true, extended, trigger, sql);
                assert_eq!(got, want, "{label}: {sql} extended={extended}");
            }
        }
    }
}

/// 絶対値: 補正トリガが無い・発火しない形では、行の有無に関わらず `23502`（`UPDATE 0` にならない）。
/// NEW を補正し得る BEFORE 行トリガがあり SET 列と交差する形では、`23502` を返さない。
#[test]
fn deferral_decision_is_pinned_in_the_txn_ddl_world() {
    for extended in [false, true] {
        for (label, trigger) in TRIGGERS {
            let fires_for_x = matches!(label, "before_row" | "before_of_x");
            for id in [1, 99] {
                let sql = format!("UPDATE s.nn SET x = NULL WHERE id = {id}");
                let got = run(label, true, extended, trigger, &sql);
                assert_eq!(
                    got.contains("23502"),
                    !fires_for_x,
                    "{label}: {sql} extended={extended}: {got}"
                );
            }
        }
        // SET 列が `UPDATE OF` と交差しない、または NOT NULL 列の補正が無い形は常に `23502`。
        for id in [1, 99] {
            let sql = format!("UPDATE s.nn SET y = NULL WHERE id = {id}");
            let got = run("before_of_x", true, extended, TRIGGERS[2].1, &sql);
            assert!(got.contains("23502"), "{sql}: {got}");
        }
    }
}

fn tenant_world(
    core: &engine::core::EngineCore,
    tenant: &str,
    trigger: Option<&str>,
    with_table: bool,
) {
    let mut s = ddl_session_for(tenant);
    if !with_table {
        return;
    }
    for q in SETUP.iter().chain(trigger.iter()) {
        auto(core, tenant, &mut s, q);
    }
}

fn alice_responses(other: &[(&str, Option<&str>, bool)]) -> Vec<String> {
    let (core, _g) = new_core("sql4019-tenants");
    for (tenant, trigger, with_table) in other {
        tenant_world(&core, tenant, *trigger, *with_table);
    }
    let mut out = Vec::new();
    for extended in [false, true] {
        for id in [1, 99] {
            let mut session: SessionState = ddl_session_for("alice");
            for q in SETUP {
                auto(&core, "alice", &mut session, q);
            }
            let mut txn: SessionTransaction<'_> = core.new_session_transaction();
            tx_ok(&core, "alice", &mut session, &mut txn, "BEGIN");
            for q in TXN_DDL {
                tx_ok(&core, "alice", &mut session, &mut txn, q);
            }
            let sql = format!("UPDATE s.nn SET x = NULL WHERE id = {id}");
            let r = if extended {
                ext(&core, "alice", &mut session, &mut txn, &sql)
            } else {
                tx(&core, "alice", &mut session, &mut txn, &sql)
            };
            out.push(show(&r));
            let _ = tx(&core, "alice", &mut session, &mut txn, "ROLLBACK");
            // 次の周回のために alice の表を作り直せるよう、確定済みの表を消す。
            auto(&core, "alice", &mut session, "DROP TABLE s.nn");
            auto(&core, "alice", &mut session, "DROP FUNCTION fixnn");
            auto(&core, "alice", &mut session, "DROP SCHEMA s");
        }
    }
    let _ = ctx("alice");
    out
}

/// 3 テナント: bob・carol の同名の表・トリガ・行の有無が、alice の `23502` と `UPDATE 0` の分かれ方に現れない。
#[test]
fn other_tenants_never_change_the_alice_response() {
    let trig = TRIGGERS[1].1;
    let base = alice_responses(&[]);
    assert!(base.iter().all(|r| r.contains("23502")), "{base:?}");
    let worlds: [&[(&str, Option<&str>, bool)]; 4] = [
        &[("bob", None, true), ("carol", None, true)],
        &[("bob", trig, true), ("carol", None, false)],
        &[("bob", None, false), ("carol", trig, true)],
        &[("bob", trig, true), ("carol", trig, true)],
    ];
    for other in worlds {
        assert_eq!(alice_responses(other), base, "{other:?}");
    }
}
