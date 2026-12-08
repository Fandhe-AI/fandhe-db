//! トリガの DDL（`CREATE`／`DROP TRIGGER`・`CREATE OR REPLACE TRIGGER`）だけを積んだ Tx の後続文（簡易・拡張・COPY）が、
//! 同じ DDL を確定済みにした別 DB（オラクル）と一致することの結合テスト
//! （Issue #4153。SQL-80・TABLE-45 のポインタ。設計記録: `docs/design/explicit-transaction.md`）。
//! 発火するトリガが同じ Tx の作成・削除に従うこと、`ROLLBACK TO` の後の状態も確かめる。

use engine::core::EngineCore;

use crate::sql3746_common::{ctx, ddl_session, new_core};
use crate::sql4150_policy_followers::{alice, run, stmt, Mode, SUBJECTS};
use crate::temp_db::CleanupGuard;

const LOG_ROW: &str = "CREATE FUNCTION logr() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO audit (tg, op) VALUES (TG_NAME, TG_OP); IF TG_OP = 'DELETE' THEN RETURN OLD; END IF; RETURN NEW; END $$";
const LOG_STMT: &str = "CREATE FUNCTION logs() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO audit (tg, op) VALUES (TG_NAME, TG_OP); RETURN NULL; END $$";
const FIX_NULL: &str = "CREATE FUNCTION fixn() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN IF NEW.x IS NULL THEN NEW.x := 5; END IF; RETURN NEW; END $$";

/// 表 `s.docs`（確定済みのトリガ `fx_old`・`lg_old`）・監査表 `audit`・挿入先 `sink`。
pub(crate) fn world(label: &str) -> (EngineCore, CleanupGuard) {
    let (core, g) = new_core(label);
    let mut op = ddl_session();
    for q in ["CREATE ROLE alice", "CREATE ROLE bob"] {
        core.execute_sql_in_session(&ctx("t1"), &mut op, q).unwrap();
    }
    let mut a = alice();
    for sql in [
        "CREATE SCHEMA s",
        "GRANT USAGE ON SCHEMA s TO bob",
        "CREATE TABLE s.docs (id BIGINT PRIMARY KEY, x INTEGER NOT NULL)",
        "CREATE TABLE audit (tg TEXT, op TEXT)",
        "CREATE TABLE sink (id BIGINT PRIMARY KEY)",
        "GRANT SELECT, INSERT, UPDATE, DELETE, TRUNCATE ON s.docs TO bob",
        "GRANT SELECT, INSERT, UPDATE, DELETE ON audit TO bob",
        "GRANT SELECT, INSERT ON sink TO bob",
        "INSERT INTO s.docs (id, x) VALUES (1, 10), (2, 20)",
        LOG_ROW,
        LOG_STMT,
        FIX_NULL,
        "CREATE TRIGGER fx_old BEFORE UPDATE ON s.docs FOR EACH ROW EXECUTE FUNCTION fixn()",
        "CREATE TRIGGER lg_old AFTER INSERT ON s.docs FOR EACH ROW EXECUTE FUNCTION logr()",
    ] {
        if let Err(e) = core.execute_sql_in_session(&ctx("t1"), &mut a, sql) {
            panic!("{sql}: {} {e}", e.wire_code());
        }
    }
    (core, g)
}

/// Tx に積むトリガの DDL の列。
const DDLS: [&[&str]; 9] = [
    &["CREATE TRIGGER lg_u AFTER UPDATE ON s.docs FOR EACH ROW EXECUTE FUNCTION logr()"],
    &["CREATE TRIGGER lg_d AFTER DELETE ON s.docs FOR EACH STATEMENT EXECUTE FUNCTION logs()"],
    &["CREATE TRIGGER lg_t AFTER TRUNCATE ON s.docs FOR EACH STATEMENT EXECUTE FUNCTION logs()"],
    &["CREATE TRIGGER lg_w AFTER INSERT ON s.docs FOR EACH ROW WHEN (NEW.id > 5) EXECUTE FUNCTION logr()"],
    &["CREATE TRIGGER lg_of AFTER UPDATE OF x ON s.docs FOR EACH ROW EXECUTE FUNCTION logr()"],
    &["DROP TRIGGER fx_old ON s.docs"],
    &["DROP TRIGGER lg_old ON s.docs"],
    &["CREATE OR REPLACE TRIGGER lg_old AFTER DELETE ON s.docs FOR EACH ROW EXECUTE FUNCTION logr()"],
    &[
        "DROP TRIGGER lg_old ON s.docs",
        "CREATE TRIGGER lg_old AFTER UPDATE ON s.docs FOR EACH ROW EXECUTE FUNCTION logr()",
    ],
];

const COPY_FROM: &str = "COPY s.docs (id, x) FROM STDIN\n7\t70\n8\t80\n";
const AUDIT: &str = "SELECT tg, op FROM audit ORDER BY tg, op";

/// 1 つの Tx で順に流す文の列（`COPY` は 1 行目が文、2 行目以降が本文）。
const SEQS: [&[&str]; 13] = [
    &["SELECT id, x FROM s.docs ORDER BY id"],
    &["INSERT INTO s.docs (id, x) VALUES (9, 90)", AUDIT],
    &["INSERT INTO s.docs (id, x) VALUES (3, 30)", AUDIT],
    &["UPDATE s.docs SET x = 11 WHERE id = 1", AUDIT],
    &[
        "UPDATE s.docs SET x = NULL WHERE id = 1",
        "SELECT id, x FROM s.docs ORDER BY id",
    ],
    &[
        "UPDATE s.docs SET x = NULL WHERE id > 0",
        "SELECT id, x FROM s.docs ORDER BY id",
    ],
    &["DELETE FROM s.docs WHERE id = 1", AUDIT],
    &["DELETE FROM s.docs WHERE id > 0", AUDIT],
    &["TRUNCATE s.docs", AUDIT],
    &[
        "INSERT INTO sink SELECT id FROM s.docs",
        "SELECT id FROM sink ORDER BY id",
    ],
    &["EXPLAIN UPDATE s.docs SET x = NULL WHERE id = 1"],
    &["COPY s.docs TO STDOUT"],
    &[COPY_FROM, AUDIT],
];

// intentional: docs/design/explicit-transaction.md
/// 全 DDL × 主体 × 文の列 × 入口で、オラクルと一致する（ACL の照会が要る主体の拡張クエリを除く）。結果が旧定義と変わる組み合わせがある。
#[test]
fn every_entry_matches_the_oracle() {
    let mut changed = 0;
    let (core, _g) = world("sql4153_follow");
    let (old, _og2) = world("sql4153_old");
    for ddls in DDLS {
        let (oracle, _og) = world("sql4153_oracle");
        let mut a = alice();
        for ddl in ddls {
            oracle
                .execute_sql_in_session(&ctx("t1"), &mut a, ddl)
                .unwrap_or_else(|e| panic!("{ddl}: {e}"));
        }
        for (name, subject) in SUBJECTS {
            for seq in SEQS {
                for mode in [Mode::Simple, Mode::Ext] {
                    let want = run(&oracle, &[], subject, seq, mode);
                    let got = run(&core, ddls, subject, seq, mode);
                    let before = run(&old, &[], subject, seq, mode);
                    let what = format!("{ddls:?} / {name} / {seq:?} / {mode:?}");
                    // ACL の照会が要る主体の拡張クエリは、DDL 済みの Tx で意図的に閉じたまま（#3818）。
                    if got.contains("not supported after DDL inside") {
                        assert!(name == "bob" && mode == Mode::Ext, "{what}: {got}");
                        continue;
                    }
                    assert_eq!(got, want, "{what}");
                    assert!(!got.contains("not supported after"), "{what}: {got}");
                    if got != before {
                        changed += 1;
                    }
                }
            }
        }
    }
    assert!(
        changed > 0,
        "some result must differ from the old definition"
    );
}

/// Tx 内で作ったトリガは発火し、消したトリガは発火しない（確定済みの定義へ戻らない）。
#[test]
fn firing_follows_the_txn_definition() {
    let (core, _g) = world("sql4153_fire");
    let seq: &[&str] = &["UPDATE s.docs SET x = 11 WHERE id = 1", AUDIT];
    let confirmed = run(&core, &[], alice, seq, Mode::Simple);
    let created = run(&core, DDLS[0], alice, seq, Mode::Simple);
    assert_ne!(created, confirmed);
    assert!(created.contains("lg_u"), "{created}");
    assert!(!confirmed.contains("lg_u"), "{confirmed}");
    let ins: &[&str] = &["INSERT INTO s.docs (id, x) VALUES (3, 30)", AUDIT];
    let dropped = run(&core, DDLS[6], alice, ins, Mode::Simple);
    assert!(!dropped.contains("lg_old"), "{dropped}");
    assert!(run(&core, &[], alice, ins, Mode::Simple).contains("lg_old"));
    // ROLLBACK の後は確定済みの定義のまま。
    assert_eq!(run(&core, &[], alice, seq, Mode::Simple), confirmed);
}

/// `ROLLBACK TO` は savepoint の後の DDL だけを戻し、前の DDL は残る。COMMIT の後はオラクルと一致する。
#[test]
fn rollback_to_and_commit_match_the_oracle() {
    let (core, _g) = world("sql4153_rb");
    let (plain, _pg) = world("sql4153_rb_p");
    let (oracle, _og) = world("sql4153_rb_o");
    let first = DDLS[0][0];
    let second = DDLS[6][0];
    let mut a = alice();
    oracle
        .execute_sql_in_session(&ctx("t1"), &mut a, first)
        .unwrap();
    let q = "INSERT INTO s.docs (id, x) VALUES (3, 30)";
    let mut s = alice();
    let mut txn = core.new_session_transaction();
    for sql in ["BEGIN", first, "SAVEPOINT sp", second, "ROLLBACK TO sp"] {
        core.execute_sql_in_txn(&ctx("t1"), &mut s, &mut txn, sql)
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    core.execute_sql_in_txn(&ctx("t1"), &mut s, &mut txn, "SAVEPOINT p")
        .unwrap();
    let mut b = alice();
    let got = stmt(&core, &mut b, &mut txn, Mode::Simple, q);
    core.execute_sql_in_txn(&ctx("t1"), &mut s, &mut txn, "ROLLBACK TO p")
        .unwrap();
    let mut oa = alice();
    let mut otx = oracle.new_session_transaction();
    oracle
        .execute_sql_in_txn(&ctx("t1"), &mut oa, &mut otx, "BEGIN")
        .unwrap();
    assert_eq!(got, stmt(&oracle, &mut oa, &mut otx, Mode::Simple, q));
    oracle
        .execute_sql_in_txn(&ctx("t1"), &mut oa, &mut otx, "ROLLBACK")
        .unwrap();
    core.execute_sql_in_txn(&ctx("t1"), &mut s, &mut txn, "COMMIT")
        .unwrap();
    let seq: &[&str] = &["UPDATE s.docs SET x = 12 WHERE id = 1", AUDIT];
    assert_eq!(
        run(&core, &[], alice, seq, Mode::Simple),
        run(&oracle, &[], alice, seq, Mode::Simple)
    );
    assert_ne!(
        run(&core, &[], alice, seq, Mode::Simple),
        run(&plain, &[], alice, seq, Mode::Simple)
    );
}
