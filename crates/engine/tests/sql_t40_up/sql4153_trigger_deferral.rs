//! トリガの DDL だけを積んだ Tx の `UPDATE` で、NOT NULL 検査の延期判定が write txn のトリガ定義で決まることの結合テスト
//! （Issue #4153。SQL-80・TABLE-45 のポインタ）。DDL を Tx に積んだ世界が確定させた世界（オラクル）と一致し、
//! `23502` と `UPDATE 0` の差から他テナントの行・トリガの存在が漏れないことを 3 テナントで固定する。

use engine::core::EngineCore;

use super::sql3737_txn_update_delete_triggers::{
    auto, ddl_session_for, ext, new_core, show, tx, tx_ok,
};

const SETUP: [&str; 4] = [
    "CREATE SCHEMA s",
    "CREATE TABLE s.nn (id BIGINT PRIMARY KEY, x INTEGER NOT NULL, y INTEGER)",
    "INSERT INTO s.nn (id, x, y) VALUES (1, 1, 1) USING OPERATION_ID 'nn1'",
    "CREATE FUNCTION fixnn() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN IF NEW.x IS NULL THEN NEW.x := 5; END IF; RETURN NEW; END $$",
];
const OLD_TRIGGER: &str =
    "CREATE TRIGGER old_fix BEFORE UPDATE ON s.nn FOR EACH ROW EXECUTE FUNCTION fixnn()";

/// (名前, 確定済みのトリガを置くか, Tx に積む DDL, 補正され `23502` にならないか)
const CASES: [(&str, bool, &[&str], bool); 6] = [
    (
        "create_before_row",
        false,
        &["CREATE TRIGGER t1 BEFORE UPDATE ON s.nn FOR EACH ROW EXECUTE FUNCTION fixnn()"],
        true,
    ),
    (
        "create_of_x",
        false,
        &["CREATE TRIGGER t1 BEFORE UPDATE OF x ON s.nn FOR EACH ROW EXECUTE FUNCTION fixnn()"],
        true,
    ),
    (
        "create_of_y_no_overlap",
        false,
        &["CREATE TRIGGER t1 BEFORE UPDATE OF y ON s.nn FOR EACH ROW EXECUTE FUNCTION fixnn()"],
        false,
    ),
    (
        "drop_committed",
        true,
        &["DROP TRIGGER old_fix ON s.nn"],
        false,
    ),
    (
        "replace_with_after",
        true,
        &["CREATE OR REPLACE TRIGGER old_fix AFTER UPDATE ON s.nn FOR EACH ROW EXECUTE FUNCTION fixnn()"],
        false,
    ),
    (
        "drop_then_create",
        true,
        &[
            "DROP TRIGGER old_fix ON s.nn",
            "CREATE TRIGGER old_fix BEFORE UPDATE ON s.nn FOR EACH ROW EXECUTE FUNCTION fixnn()",
        ],
        true,
    ),
];

/// NOT NULL の列へ `NULL` を代入する `UPDATE` は、延期されない限り行の走査より前に `23502` で拒否する。
/// そのため該当行の無い `id = 99` も、補正されないケースでは `23502` になり、補正されるケースで初めて `UPDATE 0` になる。
const STMTS: [&str; 3] = [
    "UPDATE s.nn SET x = NULL WHERE id = 1",
    "UPDATE s.nn SET x = NULL WHERE id = 99",
    "UPDATE s.nn SET x = NULL WHERE id > 0",
];

fn setup(core: &EngineCore, tenant: &str, committed: bool) {
    let mut s = ddl_session_for(tenant);
    for q in SETUP {
        auto(core, tenant, &mut s, q);
    }
    if committed {
        auto(core, tenant, &mut s, OLD_TRIGGER);
    }
}

/// alice で `ddls` を Tx に積む（`in_tx`）か先に確定させ、`sql` の表示を返す。
fn run(core: &EngineCore, ddls: &[&str], in_tx: bool, extended: bool, sql: &str) -> String {
    let mut s = ddl_session_for("alice");
    if !in_tx {
        for d in ddls {
            auto(core, "alice", &mut s, d);
        }
    }
    let mut txn = core.new_session_transaction();
    tx_ok(core, "alice", &mut s, &mut txn, "BEGIN");
    if in_tx {
        for d in ddls {
            tx_ok(core, "alice", &mut s, &mut txn, d);
        }
    }
    let r = if extended {
        ext(core, "alice", &mut s, &mut txn, sql)
    } else {
        tx(core, "alice", &mut s, &mut txn, sql)
    };
    let out = show(&r);
    let _ = tx(core, "alice", &mut s, &mut txn, "ROLLBACK");
    out
}

/// Tx に積んだ世界は確定させた世界と一致し、補正の有無が `23502` に反映される。
#[test]
fn deferral_follows_the_txn_trigger_definition() {
    for (name, committed, ddls, corrected) in CASES {
        for extended in [false, true] {
            for sql in STMTS {
                let (a, _ga) = new_core(&format!("sql4153-d-tx-{name}-{extended}"));
                setup(&a, "alice", committed);
                let (b, _gb) = new_core(&format!("sql4153-d-oracle-{name}-{extended}"));
                setup(&b, "alice", committed);
                let got = run(&a, ddls, true, extended, sql);
                let want = run(&b, ddls, false, extended, sql);
                assert_eq!(got, want, "{name}: {sql} extended={extended}");
                assert_eq!(
                    got.contains("23502"),
                    !corrected,
                    "{name}: {sql} extended={extended}: {got}"
                );
            }
        }
    }
}

/// bob・carol の同名の表・トリガ・行の有無が、alice の応答（`23502`・`UPDATE 0`・`UPDATE n`）に現れない。
#[test]
fn other_tenants_never_change_the_alice_response() {
    let worlds: [&[(&str, Option<bool>)]; 4] = [
        &[],
        &[("bob", Some(false)), ("carol", Some(false))],
        &[("bob", Some(true)), ("carol", None)],
        &[("bob", Some(true)), ("carol", Some(true))],
    ];
    for (name, committed, ddls, _) in CASES {
        let mut base: Option<Vec<String>> = None;
        for others in worlds {
            let (core, _g) = new_core(&format!("sql4153-d-tenants-{name}"));
            for (t, c) in others {
                if let Some(c) = c {
                    setup(&core, t, *c);
                }
            }
            setup(&core, "alice", committed);
            let mut out = Vec::new();
            for extended in [false, true] {
                for sql in STMTS {
                    out.push(run(&core, ddls, true, extended, sql));
                }
            }
            match &base {
                None => base = Some(out),
                Some(b) => assert_eq!(&out, b, "{name}: {others:?}"),
            }
        }
    }
}
