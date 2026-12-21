//! `RESTRICT` の外部キーの検査の時点の結合テスト（Issue #4242・#4509。TABLE-17・TABLE-21 のポインタ。
//! 設計記録: `docs/design/foreign-key.md` D16・D17・D25〜D28）。
//!
//! `RESTRICT` は `NO ACTION` と区別して保存し、`DEFERRABLE` との併用を受理する。親側（参照先の DELETE・キー
//! UPDATE）の検査は `SET CONSTRAINTS ... DEFERRED` でも常に文単位で、子側（参照元の書き込み）は遅延属性に従う。
//! `NOT DEFERRABLE` は切り替えの対象外なので、名前指定の `DEFERRED` は `42809`。

use super::sql4242_common::{auto, both, ctx, ddl_session_for, new_core, rows, run, tx_ok};
use engine::core::EngineCore;

/// 子表 `cr_del`（`ON DELETE RESTRICT`）・`cr_upd`（`ON UPDATE RESTRICT`）はどちらも `NOT DEFERRABLE`。親は `p`。
fn schema(core: &EngineCore) {
    let mut s = ddl_session_for("alice");
    for q in [
        "CREATE TABLE p (id BIGINT PRIMARY KEY)",
        "CREATE TABLE cr_del (id BIGINT PRIMARY KEY, pid BIGINT, CONSTRAINT cr_del_fk FOREIGN KEY (pid) REFERENCES p ON DELETE RESTRICT)",
        "CREATE TABLE cr_upd (id BIGINT PRIMARY KEY, pid BIGINT, CONSTRAINT cr_upd_fk FOREIGN KEY (pid) REFERENCES p ON UPDATE RESTRICT)",
        "INSERT INTO p (id) VALUES (1) USING OPERATION_ID 'p1'",
        "INSERT INTO cr_del (id, pid) VALUES (1, 1) USING OPERATION_ID 'cd1'",
        "INSERT INTO cr_upd (id, pid) VALUES (1, 1) USING OPERATION_ID 'cu1'",
    ] {
        auto(core, "alice", &mut s, q);
    }
}

/// 宣言の SQLSTATE（自動コミット）。
fn declare_code(core: &EngineCore, sql: &str) -> String {
    match core.execute_sql_in_session(&ctx("alice"), &mut ddl_session_for("alice"), sql) {
        Ok(_) => "OK".to_string(),
        Err(e) => e.wire_code().to_string(),
    }
}

/// `RESTRICT` と `DEFERRABLE` の併用は、`INITIALLY` の向きによらず、列制約・表制約・`ALTER TABLE ADD CONSTRAINT` の
/// どの宣言でも受理する。簡易・拡張のどちらの経路でも同じ。
#[test]
fn restrict_can_be_declared_deferrable() {
    let (core, _guard) = new_core("sql4242-restrict-decl");
    let mut s = ddl_session_for("alice");
    auto(
        &core,
        "alice",
        &mut s,
        "CREATE TABLE p (id BIGINT PRIMARY KEY)",
    );
    auto(
        &core,
        "alice",
        &mut s,
        "CREATE TABLE t (id BIGINT PRIMARY KEY, pid BIGINT)",
    );
    auto(
        &core,
        "alice",
        &mut s,
        "CREATE TABLE t2 (id BIGINT PRIMARY KEY, pid BIGINT)",
    );
    auto(
        &core,
        "alice",
        &mut s,
        "CREATE TABLE t3 (id BIGINT PRIMARY KEY, pid BIGINT)",
    );
    for sql in [
        "CREATE TABLE a1 (pid BIGINT REFERENCES p ON DELETE RESTRICT DEFERRABLE)",
        "CREATE TABLE a2 (pid BIGINT REFERENCES p ON UPDATE RESTRICT DEFERRABLE INITIALLY IMMEDIATE)",
        "CREATE TABLE a3 (pid BIGINT REFERENCES p ON DELETE RESTRICT DEFERRABLE INITIALLY DEFERRED)",
        "CREATE TABLE a4 (pid BIGINT, FOREIGN KEY (pid) REFERENCES p ON DELETE NO ACTION ON UPDATE RESTRICT DEFERRABLE)",
        "CREATE TABLE a5 (pid BIGINT, CONSTRAINT a5_fk FOREIGN KEY (pid) REFERENCES p ON DELETE RESTRICT DEFERRABLE INITIALLY IMMEDIATE)",
        "CREATE TABLE a6 (pid BIGINT REFERENCES p ON DELETE RESTRICT NOT DEFERRABLE)",
        "ALTER TABLE t ADD CONSTRAINT t_fk FOREIGN KEY (pid) REFERENCES p ON DELETE RESTRICT DEFERRABLE",
        "ALTER TABLE t2 ADD CONSTRAINT t_fk2 FOREIGN KEY (pid) REFERENCES p ON UPDATE RESTRICT DEFERRABLE INITIALLY DEFERRED",
    ] {
        assert_eq!(declare_code(&core, sql), "OK", "{sql}");
    }
    // 拡張クエリでも同じ（明示 Tx の中で宣言し、巻き戻して次へ進む）。
    both(|e| {
        let mut s = ddl_session_for("alice");
        let mut txn = core.new_session_transaction();
        for sql in [
            "CREATE TABLE x1 (pid BIGINT REFERENCES p ON DELETE RESTRICT DEFERRABLE)",
            "CREATE TABLE x2 (pid BIGINT REFERENCES p ON UPDATE RESTRICT DEFERRABLE INITIALLY DEFERRED)",
            "ALTER TABLE t3 ADD CONSTRAINT t_fk3 FOREIGN KEY (pid) REFERENCES p ON DELETE RESTRICT DEFERRABLE INITIALLY IMMEDIATE",
        ] {
            tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
            assert_eq!(run(&core, e, "alice", &mut s, &mut txn, sql), "OK", "{sql}");
            tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
        }
    });
}

/// 親側（RESTRICT の側）は `ALL DEFERRED`・名前指定の `DEFERRED` の後でもその文で `23503`。NO ACTION の側は遅延し、
/// 子側（`INITIALLY DEFERRED`）の書き込みも COMMIT まで遅延する。autocommit は常に文単位。拒否した文は何も残さない。
#[test]
fn restrict_deferrable_checks_parent_side_immediately_and_child_side_per_attribute() {
    both(|e| {
        let (core, _guard) = new_core("sql4242-restrict-deferrable");
        let mut s = ddl_session_for("alice");
        for q in [
            "CREATE TABLE p (id BIGINT PRIMARY KEY)",
            "CREATE TABLE q (id BIGINT PRIMARY KEY)",
            "CREATE TABLE r1 (id BIGINT PRIMARY KEY, pid BIGINT, CONSTRAINT r1_fk FOREIGN KEY (pid) REFERENCES p ON DELETE RESTRICT ON UPDATE NO ACTION DEFERRABLE)",
            "CREATE TABLE r2 (id BIGINT PRIMARY KEY, pid BIGINT, CONSTRAINT r2_fk FOREIGN KEY (pid) REFERENCES q ON UPDATE RESTRICT DEFERRABLE INITIALLY DEFERRED)",
            "INSERT INTO p (id) VALUES (1) USING OPERATION_ID 'p1'",
            "INSERT INTO q (id) VALUES (1) USING OPERATION_ID 'q1'",
            "INSERT INTO r1 (id, pid) VALUES (1, 1) USING OPERATION_ID 'r1'",
            "INSERT INTO r2 (id, pid) VALUES (1, 1) USING OPERATION_ID 'r2'",
        ] {
            auto(&core, "alice", &mut s, q);
        }
        let mut txn = core.new_session_transaction();

        // (a) RESTRICT の側（r1 の ON DELETE）は、どの切り替えの後でもその文で 23503。名前指定も受理される。
        for set in [
            "SET CONSTRAINTS ALL DEFERRED",
            "SET CONSTRAINTS r1_fk DEFERRED",
            "SET CONSTRAINTS public.r1_fk DEFERRED",
        ] {
            tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
            assert_eq!(run(&core, e, "alice", &mut s, &mut txn, set), "OK", "{set}");
            assert_eq!(
                run(
                    &core,
                    e,
                    "alice",
                    &mut s,
                    &mut txn,
                    "DELETE FROM p WHERE id = 1"
                ),
                "23503",
                "{set}"
            );
            tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
            assert!(rows(&core, "alice", "SELECT id FROM p").contains("SignedInteger(1)"));
        }

        // (b) 同じ FK の NO ACTION の側（キー UPDATE）は遅延する。子を直せば COMMIT が通り、直さなければ 23503。
        tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
        assert_eq!(
            run(
                &core,
                e,
                "alice",
                &mut s,
                &mut txn,
                "SET CONSTRAINTS ALL DEFERRED"
            ),
            "OK"
        );
        assert_eq!(
            run(
                &core,
                e,
                "alice",
                &mut s,
                &mut txn,
                "UPDATE p SET id = 2 WHERE id = 1"
            ),
            "OK"
        );
        assert_eq!(
            run(
                &core,
                e,
                "alice",
                &mut s,
                &mut txn,
                "UPDATE r1 SET pid = 2 WHERE id = 1"
            ),
            "OK"
        );
        assert_eq!(run(&core, e, "alice", &mut s, &mut txn, "COMMIT"), "OK");

        tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
        assert_eq!(
            run(
                &core,
                e,
                "alice",
                &mut s,
                &mut txn,
                "SET CONSTRAINTS ALL DEFERRED"
            ),
            "OK"
        );
        assert_eq!(
            run(
                &core,
                e,
                "alice",
                &mut s,
                &mut txn,
                "UPDATE p SET id = 3 WHERE id = 2"
            ),
            "OK"
        );
        assert_eq!(run(&core, e, "alice", &mut s, &mut txn, "COMMIT"), "23503");

        // (c) INITIALLY DEFERRED の RESTRICT 子は、親の無い行の INSERT が COMMIT まで遅延する。
        tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
        assert_eq!(
            run(
                &core,
                e,
                "alice",
                &mut s,
                &mut txn,
                "INSERT INTO r2 (id, pid) VALUES (2, 99)"
            ),
            "OK"
        );
        assert_eq!(run(&core, e, "alice", &mut s, &mut txn, "COMMIT"), "23503");
        // その RESTRICT の側（ON UPDATE）は ALL DEFERRED でもその文で 23503。
        tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
        assert_eq!(
            run(
                &core,
                e,
                "alice",
                &mut s,
                &mut txn,
                "SET CONSTRAINTS ALL DEFERRED"
            ),
            "OK"
        );
        assert_eq!(
            run(
                &core,
                e,
                "alice",
                &mut s,
                &mut txn,
                "UPDATE q SET id = 2 WHERE id = 1"
            ),
            "23503"
        );
        tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");

        // (d) autocommit はどれも文単位。
        assert_eq!(
            declare_code(&core, "DELETE FROM q WHERE id = 1 USING OPERATION_ID 'dq'"),
            "23503"
        );
        assert_eq!(
            declare_code(
                &core,
                "INSERT INTO r2 (id, pid) VALUES (3, 99) USING OPERATION_ID 'r23'"
            ),
            "23503"
        );
        // (e) 拒否した文は何も残さない。
        assert!(rows(&core, "alice", "SELECT id FROM q").contains("SignedInteger(1)"));
        assert!(!rows(&core, "alice", "SELECT id FROM r2").contains("SignedInteger(3)"));
    });
}

/// 連鎖（`CASCADE`）で消えた子を、孫が `RESTRICT DEFERRABLE INITIALLY DEFERRED` で参照していても、
/// `ALL DEFERRED` の下でその文で `23503`。
#[test]
fn restrict_grandchild_of_cascade_is_immediate() {
    both(|e| {
        let (core, _guard) = new_core("sql4242-restrict-cascade");
        let mut s = ddl_session_for("alice");
        for q in [
            "CREATE TABLE gp (id BIGINT PRIMARY KEY)",
            "CREATE TABLE c1 (id BIGINT PRIMARY KEY, pid BIGINT REFERENCES gp ON DELETE CASCADE)",
            "CREATE TABLE g (id BIGINT PRIMARY KEY, cid BIGINT REFERENCES c1 ON DELETE RESTRICT DEFERRABLE INITIALLY DEFERRED)",
            "INSERT INTO gp (id) VALUES (1) USING OPERATION_ID 'gp1'",
            "INSERT INTO c1 (id, pid) VALUES (1, 1) USING OPERATION_ID 'c11'",
            "INSERT INTO g (id, cid) VALUES (1, 1) USING OPERATION_ID 'g1'",
        ] {
            auto(&core, "alice", &mut s, q);
        }
        let mut txn = core.new_session_transaction();
        tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
        assert_eq!(
            run(
                &core,
                e,
                "alice",
                &mut s,
                &mut txn,
                "SET CONSTRAINTS ALL DEFERRED"
            ),
            "OK"
        );
        assert_eq!(
            run(
                &core,
                e,
                "alice",
                &mut s,
                &mut txn,
                "DELETE FROM gp WHERE id = 1"
            ),
            "23503"
        );
        tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
        assert!(rows(&core, "alice", "SELECT id FROM c1").contains("SignedInteger(1)"));
    });
}

/// 連鎖（`ON UPDATE CASCADE`）でキーが変わった子を、孫が `ON DELETE RESTRICT`・`ON UPDATE NO ACTION DEFERRABLE
/// INITIALLY DEFERRED` で参照していても、変更の種別は更新なので遅延でき、後続の文で孫を直せば COMMIT できる。
#[test]
fn update_cascade_does_not_make_delete_restrict_grandchild_immediate() {
    both(|e| {
        let (core, _guard) = new_core("sql4242-restrict-cascade-upd");
        let mut s = ddl_session_for("alice");
        for q in [
            "CREATE TABLE gp (id BIGINT PRIMARY KEY)",
            "CREATE TABLE c1 (id BIGINT PRIMARY KEY, pid BIGINT UNIQUE REFERENCES gp ON UPDATE CASCADE)",
            "CREATE TABLE g (id BIGINT PRIMARY KEY, cid BIGINT REFERENCES c1 (pid) ON DELETE RESTRICT ON UPDATE NO ACTION DEFERRABLE INITIALLY DEFERRED)",
            "INSERT INTO gp (id) VALUES (1) USING OPERATION_ID 'gp1'",
            "INSERT INTO c1 (id, pid) VALUES (1, 1) USING OPERATION_ID 'c11'",
            "INSERT INTO g (id, cid) VALUES (1, 1) USING OPERATION_ID 'g1'",
        ] {
            auto(&core, "alice", &mut s, q);
        }
        let mut txn = core.new_session_transaction();
        tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
        for (q, want) in [
            ("SET CONSTRAINTS ALL DEFERRED", "OK"),
            ("UPDATE gp SET id = 2 WHERE id = 1", "OK"),
            ("UPDATE g SET cid = 2 WHERE id = 1", "OK"),
            ("COMMIT", "OK"),
        ] {
            assert_eq!(run(&core, e, "alice", &mut s, &mut txn, q), want, "{q}");
        }
        assert!(rows(&core, "alice", "SELECT cid FROM g").contains("SignedInteger(2)"));
    });
}

/// 連鎖（`ON DELETE CASCADE`）の事後検証は、連鎖で失われたキーだけを即時検証する。孫（`RESTRICT DEFERRABLE`）に
/// 連鎖と無関係な未解決の行（親キー 99）があっても、後続の文で直せるトランザクションを拒否しない。
#[test]
fn cascade_delete_does_not_reject_unrelated_deferred_orphan_grandchild() {
    both(|e| {
        let (core, _guard) = new_core("sql4242-restrict-cascade-orphan");
        let mut s = ddl_session_for("alice");
        for q in [
            "CREATE TABLE gp (id BIGINT PRIMARY KEY)",
            "CREATE TABLE c1 (id BIGINT PRIMARY KEY, pid BIGINT UNIQUE REFERENCES gp ON DELETE CASCADE)",
            "CREATE TABLE g (id BIGINT PRIMARY KEY, cid BIGINT REFERENCES c1 (pid) ON DELETE RESTRICT ON UPDATE RESTRICT DEFERRABLE INITIALLY DEFERRED)",
            "INSERT INTO gp (id) VALUES (1) USING OPERATION_ID 'gp1'",
            "INSERT INTO c1 (id, pid) VALUES (1, 1) USING OPERATION_ID 'c11'",
        ] {
            auto(&core, "alice", &mut s, q);
        }
        let mut txn = core.new_session_transaction();
        tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
        for (q, want) in [
            (
                "INSERT INTO g (id, cid) VALUES (1, 99) USING OPERATION_ID 'g1'",
                "OK",
            ),
            ("DELETE FROM gp WHERE id = 1", "OK"),
            ("UPDATE g SET cid = NULL WHERE id = 1", "OK"),
            ("COMMIT", "OK"),
        ] {
            assert_eq!(run(&core, e, "alice", &mut s, &mut txn, q), want, "{q}");
        }
        assert!(!rows(&core, "alice", "SELECT id FROM c1").contains("SignedInteger(1)"));
    });
}

/// 連鎖で失われたキーを参照する RESTRICT の孫は、遅延属性があっても即時に拒否する。
#[test]
fn cascade_delete_still_rejects_restrict_grandchild_of_lost_key() {
    both(|e| {
        let (core, _guard) = new_core("sql4242-restrict-cascade-lost");
        let mut s = ddl_session_for("alice");
        for q in [
            "CREATE TABLE gp (id BIGINT PRIMARY KEY)",
            "CREATE TABLE c1 (id BIGINT PRIMARY KEY, pid BIGINT UNIQUE REFERENCES gp ON DELETE CASCADE)",
            "CREATE TABLE g (id BIGINT PRIMARY KEY, cid BIGINT REFERENCES c1 (pid) ON DELETE RESTRICT DEFERRABLE INITIALLY DEFERRED)",
            "INSERT INTO gp (id) VALUES (1) USING OPERATION_ID 'gp1'",
            "INSERT INTO c1 (id, pid) VALUES (1, 1) USING OPERATION_ID 'c11'",
            "INSERT INTO g (id, cid) VALUES (1, 1) USING OPERATION_ID 'g1'",
        ] {
            auto(&core, "alice", &mut s, q);
        }
        let mut txn = core.new_session_transaction();
        tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
        let _ = run(
            &core,
            e,
            "alice",
            &mut s,
            &mut txn,
            "SET CONSTRAINTS ALL DEFERRED",
        );
        let out = run(
            &core,
            e,
            "alice",
            &mut s,
            &mut txn,
            "DELETE FROM gp WHERE id = 1",
        );
        assert_ne!(
            out, "OK",
            "lost key referenced by RESTRICT must be rejected immediately"
        );
    });
}

/// 他テナントの子行は RESTRICT の親の削除を阻止せず、違反の文言は他テナントの存在を漏らさない。
#[test]
fn restrict_is_scoped_to_the_tenant() {
    both(|e| {
        let (core, _guard) = new_core("sql4242-restrict-tenant");
        let mut sa = ddl_session_for("alice");
        for q in [
            "CREATE TABLE p (id BIGINT PRIMARY KEY)",
            "CREATE TABLE c (id BIGINT PRIMARY KEY, pid BIGINT REFERENCES p ON DELETE RESTRICT DEFERRABLE)",
        ] {
            auto(&core, "alice", &mut sa, q);
        }
        let mut sb = ddl_session_for("bob");
        for q in [
            "INSERT INTO p (id) VALUES (1) USING OPERATION_ID 'bp1'",
            "INSERT INTO c (id, pid) VALUES (1, 1) USING OPERATION_ID 'bc1'",
        ] {
            auto(&core, "bob", &mut sb, q);
        }
        auto(
            &core,
            "alice",
            &mut sa,
            "INSERT INTO p (id) VALUES (1) USING OPERATION_ID 'ap1'",
        );
        let mut txn = core.new_session_transaction();
        tx_ok(&core, "alice", &mut sa, &mut txn, "BEGIN");
        assert_eq!(
            run(
                &core,
                e,
                "alice",
                &mut sa,
                &mut txn,
                "SET CONSTRAINTS ALL DEFERRED"
            ),
            "OK"
        );
        assert_eq!(
            run(
                &core,
                e,
                "alice",
                &mut sa,
                &mut txn,
                "DELETE FROM p WHERE id = 1"
            ),
            "OK"
        );
        assert_eq!(run(&core, e, "alice", &mut sa, &mut txn, "COMMIT"), "OK");
        assert!(rows(&core, "bob", "SELECT id FROM p").contains("SignedInteger(1)"));

        // bob 自身の子行は阻止する。文言に他テナント名は出ない。
        let mut txn = core.new_session_transaction();
        tx_ok(&core, "bob", &mut sb, &mut txn, "BEGIN");
        let full = super::sql4242_common::run_full(
            &core,
            e,
            "bob",
            &mut sb,
            &mut txn,
            "DELETE FROM p WHERE id = 1",
        );
        assert!(full.starts_with("23503"), "{full}");
        assert!(!full.contains("alice"), "{full}");
        tx_ok(&core, "bob", &mut sb, &mut txn, "ROLLBACK");
    });
}

/// `NOT DEFERRABLE` の `RESTRICT` は `SET CONSTRAINTS ALL DEFERRED` の後でも、親の DELETE・UPDATE をその文で
/// `23503` にする。名前指定の `DEFERRED` は `42809`。どの場合も拒否された文は何も残さない。
#[test]
fn restrict_stays_immediate_under_deferred_all_and_rejects_by_name() {
    both(|e| {
        let (core, _guard) = new_core("sql4242-restrict-imm");
        schema(&core);
        let mut s = ddl_session_for("alice");
        let mut txn = core.new_session_transaction();
        for (set, stmt, code) in [
            (
                "SET CONSTRAINTS ALL DEFERRED",
                "DELETE FROM p WHERE id = 1",
                "23503",
            ),
            (
                "SET CONSTRAINTS ALL DEFERRED",
                "UPDATE p SET id = 2 WHERE id = 1",
                "23503",
            ),
            ("SET CONSTRAINTS cr_del_fk DEFERRED", "SELECT 1", "42809"),
            (
                "SET CONSTRAINTS public.cr_upd_fk DEFERRED",
                "SELECT 1",
                "42809",
            ),
            (
                "SET CONSTRAINTS cr_del_fk, cr_upd_fk DEFERRED",
                "SELECT 1",
                "42809",
            ),
        ] {
            tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
            let set_code = run(&core, e, "alice", &mut s, &mut txn, set);
            if code == "42809" {
                assert_eq!(set_code, "42809", "{set}");
            } else {
                assert_eq!(set_code, "OK", "{set}");
                assert_eq!(
                    run(&core, e, "alice", &mut s, &mut txn, stmt),
                    code,
                    "{stmt}"
                );
            }
            tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
            assert!(rows(&core, "alice", "SELECT id FROM p").contains("SignedInteger(1)"));
        }
    });
}
