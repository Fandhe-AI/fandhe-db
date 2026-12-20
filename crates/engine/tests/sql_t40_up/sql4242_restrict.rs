//! `RESTRICT` の外部キーが `SET CONSTRAINTS ... DEFERRED` でも遅延しないことの結合テスト（Issue #4242。TABLE-17・
//! TABLE-21 のポインタ。設計記録: `docs/design/foreign-key.md` D17・「SET CONSTRAINTS」節の既知の差分）。
//!
//! `RESTRICT` は `NO ACTION` へ正規化して保存し区別を残さない（D17）。このため `DEFERRABLE` との併用は宣言時に
//! `42601` で拒否し、受理する `RESTRICT` の FK は `NOT DEFERRABLE` に限る。`NOT DEFERRABLE` は切り替えの対象外なので、
//! `ALL DEFERRED` でも文の実行時点で検査し、名前指定の `DEFERRED` は `42809`。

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
/// どの宣言でも `42601`。`NOT DEFERRABLE`（既定）の `RESTRICT` と、`NO ACTION` の `DEFERRABLE` は受理する。
#[test]
// intentional: docs/design/foreign-key.md
fn restrict_cannot_be_declared_deferrable() {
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
    for sql in [
        "CREATE TABLE a1 (pid BIGINT REFERENCES p ON DELETE RESTRICT DEFERRABLE)",
        "CREATE TABLE a2 (pid BIGINT REFERENCES p ON UPDATE RESTRICT DEFERRABLE INITIALLY IMMEDIATE)",
        "CREATE TABLE a3 (pid BIGINT REFERENCES p ON DELETE RESTRICT DEFERRABLE INITIALLY DEFERRED)",
        "CREATE TABLE a4 (pid BIGINT, FOREIGN KEY (pid) REFERENCES p ON DELETE NO ACTION ON UPDATE RESTRICT DEFERRABLE)",
        "CREATE TABLE a5 (pid BIGINT, CONSTRAINT a5_fk FOREIGN KEY (pid) REFERENCES p ON DELETE RESTRICT DEFERRABLE INITIALLY IMMEDIATE)",
        "ALTER TABLE t ADD CONSTRAINT t_fk FOREIGN KEY (pid) REFERENCES p ON DELETE RESTRICT DEFERRABLE",
        "ALTER TABLE t ADD CONSTRAINT t_fk FOREIGN KEY (pid) REFERENCES p ON UPDATE RESTRICT DEFERRABLE INITIALLY DEFERRED",
    ] {
        assert_eq!(declare_code(&core, sql), "42601", "{sql}");
    }
    // 併用でなければ受理する。
    for sql in [
        "CREATE TABLE b1 (pid BIGINT REFERENCES p ON DELETE RESTRICT ON UPDATE RESTRICT)",
        "CREATE TABLE b2 (pid BIGINT REFERENCES p ON DELETE RESTRICT NOT DEFERRABLE)",
        "CREATE TABLE b3 (pid BIGINT REFERENCES p ON DELETE NO ACTION DEFERRABLE INITIALLY DEFERRED)",
        "ALTER TABLE t ADD CONSTRAINT t_fk FOREIGN KEY (pid) REFERENCES p ON DELETE RESTRICT",
    ] {
        assert_eq!(declare_code(&core, sql), "OK", "{sql}");
    }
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
