//! 持ち越したカーソル（`WITH HOLD`）の `FETCH`／`MOVE` ごとの D4 再検査の結合テスト
//! （WIRE-27・RLS-7・SQL-40。設計記録: `docs/design/sql-cursor-with-hold.md` の「実装記録（#4402）」）。
//!
//! 既定の engine で受理する。

use engine::core::cursor_precedence::{BoundCursor, CursorCheck, CursorTarget};
use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::mode::SessionState;
use engine::sql::transaction::SessionTransaction;
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::temp_db;
use temp_db::{unique_db_path, CleanupGuard};

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

struct Conn<'e> {
    engine: &'e EngineCore,
    caller: PolicyContext,
    session: SessionState,
    txn: SessionTransaction<'e>,
}

impl<'e> Conn<'e> {
    /// 運用者権限つき（DDL 可・ACL を引かない）の接続。
    fn operator(engine: &'e EngineCore, tenant: &str) -> Self {
        let mut session = SessionState::default();
        session.allow_ddl();
        assert!(session.bind_resolution_tenant(tenant));
        Self::with(engine, tenant, session)
    }

    /// 初期ロール相当（ID 1 の `adm`。全権限・DDL 可）の接続。GRANT・REVOKE・DDL を流す。
    fn admin(engine: &'e EngineCore, tenant: &str) -> Self {
        Self::admin_with_id(engine, tenant, 1)
    }

    /// ロール ID は全テナントで通し番号のため、2 つ目のテナントの `adm` は ID 4。
    fn admin_with_id(engine: &'e EngineCore, tenant: &str, id: u64) -> Self {
        let mut session = SessionState::default();
        assert!(session.bind_resolution_tenant(tenant));
        session.bind_role_ids(id, id);
        session.grant_bootstrap_all_privileges();
        session.allow_ddl();
        Self::with(engine, tenant, session)
    }

    /// ロール ID `id` に束縛した ACL の対象の接続。
    fn role(engine: &'e EngineCore, tenant: &str, id: u64) -> Self {
        let mut session = SessionState::default();
        assert!(session.bind_resolution_tenant(tenant));
        session.bind_role_ids(id, id);
        Self::with(engine, tenant, session)
    }

    fn with(engine: &'e EngineCore, tenant: &str, session: SessionState) -> Self {
        Self {
            engine,
            caller: ctx(tenant),
            session,
            txn: engine.new_session_transaction(),
        }
    }

    fn run(&mut self, sql: &str) -> Result<SqlOutcome, SqlSurfaceError> {
        self.engine
            .execute_sql_in_txn(&self.caller, &mut self.session, &mut self.txn, sql)
    }

    fn ok(&mut self, sql: &str) {
        self.run(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }

    fn err(&mut self, sql: &str) -> SqlSurfaceError {
        self.run(sql).expect_err(sql)
    }

    fn code(&mut self, sql: &str) -> String {
        self.err(sql).wire_code().to_string()
    }

    fn rows(&mut self, sql: &str) -> usize {
        match self.run(sql).unwrap_or_else(|e| panic!("{sql}: {e}")) {
            SqlOutcome::Fetch(r) => r.rows.len(),
            other => panic!("{sql}: {other:?}"),
        }
    }
}

fn new_core() -> (EngineCore, CleanupGuard) {
    let path = unique_db_path("sql-cursor-with-hold-recheck");
    let storage = Storage::open(&path).expect("open storage");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    (core, CleanupGuard(path))
}

/// 世界: ロール `adm`（ID 1）・`ra`（ID 2）・`rb`（ID 3）と、`ra` に `SELECT` を付与した表 `tb`（3 行）・ビュー `vb`。
fn roles(engine: &EngineCore, tenant: &str) {
    let mut op = Conn::operator(engine, tenant);
    for r in ["adm", "ra", "rb"] {
        op.ok(&format!("CREATE ROLE {r}"));
    }
}

fn world(engine: &EngineCore) {
    roles(engine, "alice");
    let mut op = Conn::admin(engine, "alice");
    op.ok("CREATE TABLE tb (n INTEGER)");
    for i in 1..=3 {
        op.ok(&format!(
            "INSERT INTO tb (n) VALUES ({i}) USING OPERATION_ID 'seed-{i}'"
        ));
    }
    op.ok("GRANT SELECT ON tb TO ra");
    op.ok("CREATE VIEW vb AS SELECT n FROM tb");
    op.ok("GRANT SELECT ON vb TO ra");
}

const DECL_TB: &str = "DECLARE hc_recheck_a SCROLL CURSOR WITH HOLD FOR SELECT n FROM tb LIMIT 100";
const FETCH_A: &str = "FETCH NEXT FROM hc_recheck_a";
const MOVE_A: &str = "MOVE NEXT FROM hc_recheck_a";

fn declare_and_commit(c: &mut Conn<'_>, decl: &str) {
    c.ok("BEGIN");
    c.ok(decl);
    c.ok("COMMIT");
}

#[test]
fn unchanged_world_keeps_serving_rows() {
    let (engine, _g) = new_core();
    world(&engine);
    let mut r = Conn::role(&engine, "alice", 2);
    declare_and_commit(&mut r, DECL_TB);
    assert_eq!(r.rows(FETCH_A), 1);
    r.ok(MOVE_A);
    assert_eq!(r.rows(FETCH_A), 1);
}

#[test]
fn table_revoke_commit_closes_cursor_with_42501() {
    for stmt in [FETCH_A, MOVE_A] {
        let (engine, _g) = new_core();
        world(&engine);
        let mut r = Conn::role(&engine, "alice", 2);
        declare_and_commit(&mut r, DECL_TB);
        let mut op = Conn::admin(&engine, "alice");
        op.ok("REVOKE SELECT ON tb FROM ra");
        assert_eq!(r.code(stmt), "42501", "{stmt}");
        assert_eq!(r.code(stmt), "34000", "{stmt}");
    }
}

#[test]
fn row_writes_do_not_close_the_cursor() {
    let (engine, _g) = new_core();
    world(&engine);
    let mut r = Conn::role(&engine, "alice", 2);
    declare_and_commit(&mut r, DECL_TB);
    let mut op = Conn::admin(&engine, "alice");
    op.ok("INSERT INTO tb (n) VALUES (9) USING OPERATION_ID 'w-1'");
    op.ok("DELETE FROM tb WHERE n = 1");
    roles(&engine, "bob");
    let mut other = Conn::admin_with_id(&engine, "bob", 4);
    other.ok("CREATE TABLE tb_bob (n INTEGER)");
    other.ok("INSERT INTO tb_bob (n) VALUES (7) USING OPERATION_ID 'w-2'");
    assert_eq!(r.rows("FETCH ALL FROM hc_recheck_a"), 3);
}

#[test]
fn other_tenant_acl_changes_do_not_close_the_cursor() {
    let (engine, _g) = new_core();
    world(&engine);
    let mut r = Conn::role(&engine, "alice", 2);
    declare_and_commit(&mut r, DECL_TB);
    roles(&engine, "bob");
    let mut other = Conn::admin_with_id(&engine, "bob", 4);
    other.ok("CREATE TABLE tb_bob (n INTEGER)");
    other.ok("GRANT SELECT ON tb_bob TO ra");
    other.ok("REVOKE SELECT ON tb_bob FROM ra");
    assert_eq!(r.rows(FETCH_A), 1);
}

#[test]
fn role_mismatch_is_34000_same_as_absent_and_keeps_cursor() {
    let (engine, _g) = new_core();
    world(&engine);
    let mut op = Conn::admin(&engine, "alice");
    op.ok("GRANT rb TO ra");
    op.ok("GRANT SELECT ON tb TO rb");
    let mut r = Conn::role(&engine, "alice", 2);
    declare_and_commit(&mut r, DECL_TB);
    assert_eq!(r.rows(FETCH_A), 1);
    r.ok("SET ROLE rb");
    let absent = r.err("FETCH NEXT FROM hc_recheck_absent_zz");
    let mismatch = r.err(FETCH_A);
    assert_eq!(mismatch.wire_code(), "34000");
    assert_eq!(mismatch.wire_code(), absent.wire_code());
    assert_eq!(mismatch.to_string().replace("hc_recheck_a", "N"), {
        absent.to_string().replace("hc_recheck_absent_zz", "N")
    });
    assert_eq!(r.code(MOVE_A), "34000");
    r.ok("RESET ROLE");
    assert_eq!(r.rows(FETCH_A), 1);
}

#[test]
fn close_by_other_role_is_34000_and_keeps_cursor() {
    let (engine, _g) = new_core();
    world(&engine);
    let mut op = Conn::admin(&engine, "alice");
    op.ok("GRANT rb TO ra");
    op.ok("GRANT SELECT ON tb TO rb");
    let mut r = Conn::role(&engine, "alice", 2);
    declare_and_commit(&mut r, DECL_TB);
    r.ok("SET ROLE rb");
    assert_eq!(r.code("CLOSE hc_recheck_a"), "34000");
    r.ok("RESET ROLE");
    assert_eq!(r.rows(FETCH_A), 1);
    r.ok("CLOSE hc_recheck_a");
    assert_eq!(r.code(FETCH_A), "34000");
}

#[test]
fn switched_role_membership_revoke_is_42501() {
    let (engine, _g) = new_core();
    world(&engine);
    let mut op = Conn::admin(&engine, "alice");
    op.ok("GRANT rb TO ra");
    op.ok("GRANT SELECT ON tb TO rb");
    let mut r = Conn::role(&engine, "alice", 2);
    r.ok("SET ROLE rb");
    declare_and_commit(&mut r, DECL_TB);
    op.ok("REVOKE rb FROM ra");
    assert_eq!(r.code(FETCH_A), "42501");
    assert_eq!(r.code(FETCH_A), "34000");
}

#[test]
fn snapshot_txn_sees_committed_revoke_and_closure_survives_rollback() {
    let (engine, _g) = new_core();
    world(&engine);
    let mut r = Conn::role(&engine, "alice", 2);
    declare_and_commit(&mut r, DECL_TB);
    r.ok("BEGIN");
    let mut op = Conn::admin(&engine, "alice");
    op.ok("REVOKE SELECT ON tb FROM ra");
    assert_eq!(r.code(FETCH_A), "42501");
    r.ok("ROLLBACK");
    assert_eq!(r.code(FETCH_A), "34000");
}

#[test]
fn tx_registry_cursor_is_not_rechecked_until_commit() {
    let (engine, _g) = new_core();
    world(&engine);
    let mut r = Conn::role(&engine, "alice", 2);
    r.ok("BEGIN");
    r.ok(DECL_TB);
    let mut op = Conn::admin(&engine, "alice");
    op.ok("REVOKE SELECT ON tb FROM ra");
    assert_eq!(r.rows(FETCH_A), 1);
    r.ok("COMMIT");
    assert_eq!(r.code(FETCH_A), "42501");
}

// 同じ Tx で DDL を積んだ後の FETCH は再検査より前に 0A000 とする（D4 の読み取り源の節）。
// intentional: docs/design/sql-cursor-with-hold.md
#[test]
fn fetch_after_ddl_in_the_same_txn_is_0a000_before_the_recheck() {
    let (engine, _g) = new_core();
    world(&engine);
    let mut c = Conn::admin(&engine, "alice");
    declare_and_commit(&mut c, DECL_TB);
    c.ok("BEGIN");
    c.ok("CREATE OR REPLACE VIEW vb AS SELECT n FROM tb WHERE n > 1");
    assert_eq!(c.code(FETCH_A), "0A000");
    c.ok("ROLLBACK");
    assert_eq!(c.rows(FETCH_A), 1);
}

#[test]
fn own_commit_of_replacement_closes_at_first_operation_after_commit() {
    let (engine, _g) = new_core();
    world(&engine);
    let mut c = Conn::admin(&engine, "alice");
    declare_and_commit(
        &mut c,
        "DECLARE hc_recheck_a SCROLL CURSOR WITH HOLD FOR SELECT n FROM vb LIMIT 100",
    );
    c.ok("BEGIN");
    c.ok("CREATE OR REPLACE VIEW vb AS SELECT n FROM tb WHERE n > 1");
    c.ok("COMMIT");
    assert_eq!(c.code(MOVE_A), "55000");
}

#[test]
fn definition_changes_close_with_55000() {
    let (engine, _g) = new_core();
    world(&engine);
    let mut op = Conn::admin(&engine, "alice");
    let mut r = Conn::role(&engine, "alice", 2);
    declare_and_commit(
        &mut r,
        "DECLARE hc_recheck_a SCROLL CURSOR WITH HOLD FOR SELECT n FROM vb LIMIT 100",
    );
    op.ok("CREATE OR REPLACE VIEW vb AS SELECT n FROM tb WHERE n > 1");
    assert_eq!(r.code(FETCH_A), "55000");

    // 元の定義へ戻しても、置換前に宣言したカーソルは閉じたまま（作り直しの版の結線）。
    let mut r2 = Conn::role(&engine, "alice", 2);
    declare_and_commit(
        &mut r2,
        "DECLARE hc_recheck_b SCROLL CURSOR WITH HOLD FOR SELECT n FROM vb LIMIT 100",
    );
    op.ok("CREATE OR REPLACE VIEW vb AS SELECT n FROM tb");
    op.ok("CREATE OR REPLACE VIEW vb AS SELECT n FROM tb WHERE n > 1");
    assert_eq!(r2.code("MOVE NEXT FROM hc_recheck_b"), "55000");
}

#[test]
fn drop_and_recreate_closes_with_55000() {
    let (engine, _g) = new_core();
    world(&engine);
    let mut op = Conn::admin(&engine, "alice");
    let mut r = Conn::role(&engine, "alice", 2);
    declare_and_commit(&mut r, DECL_TB);
    op.ok("DROP VIEW vb");
    op.ok("DROP TABLE tb");
    op.ok("CREATE TABLE tb (n INTEGER)");
    op.ok("GRANT SELECT ON tb TO ra");
    assert_eq!(r.code(FETCH_A), "55000");
}

#[test]
fn no_scroll_backward_is_55000_and_keeps_cursor() {
    let (engine, _g) = new_core();
    world(&engine);
    let mut r = Conn::role(&engine, "alice", 2);
    declare_and_commit(
        &mut r,
        "DECLARE hc_recheck_a NO SCROLL CURSOR WITH HOLD FOR SELECT n FROM tb LIMIT 100",
    );
    assert_eq!(r.rows(FETCH_A), 1);
    assert_eq!(r.code("FETCH BACKWARD FROM hc_recheck_a"), "55000");
    assert_eq!(r.rows(FETCH_A), 1);
    let mut op = Conn::admin(&engine, "alice");
    op.ok("REVOKE SELECT ON tb FROM ra");
    assert_eq!(r.code("FETCH BACKWARD FROM hc_recheck_a"), "42501");
    assert_eq!(r.code(FETCH_A), "34000");
}

#[test]
fn errors_do_not_leak_cursor_name_or_counts() {
    let (engine, _g) = new_core();
    world(&engine);
    let mut r = Conn::role(&engine, "alice", 2);
    declare_and_commit(&mut r, DECL_TB);
    let mut op = Conn::admin(&engine, "alice");
    op.ok("REVOKE SELECT ON tb FROM ra");
    let msg = r.err(FETCH_A).to_string();
    for leak in ["hc_recheck_a", "alice", "tb", "3"] {
        assert!(!msg.contains(leak), "{leak} in {msg}");
    }
}

#[test]
fn bypassrls_cannot_be_granted() {
    let (engine, _g) = new_core();
    world(&engine);
    let mut op = Conn::admin(&engine, "alice");
    assert_eq!(op.code("ALTER ROLE ra BYPASSRLS"), "42501");
}

// --- portal 束縛の入口（#4405）---

const NAME_A: &str = "hc_recheck_a";

impl Conn<'_> {
    fn use_check(&mut self, expected_id: u64) -> Result<(), SqlSurfaceError> {
        self.engine.check_cursor_operation_in_txn(
            &self.caller,
            &self.session,
            &mut self.txn,
            CursorCheck::Resume,
            &CursorTarget {
                name: NAME_A,
                bound: Some(BoundCursor {
                    id: expected_id,
                    generation_ok: true,
                }),
            },
        )
    }

    fn caller_check(&mut self) -> Result<(), SqlSurfaceError> {
        self.engine.check_cursor_operation_in_txn(
            &self.caller,
            &self.session,
            &mut self.txn,
            CursorCheck::Bind,
            &CursorTarget::named(NAME_A),
        )
    }
}

#[test]
fn cursor_identity_is_visible_while_idle_and_active_but_not_when_failed() {
    let (engine, _g) = new_core();
    world(&engine);
    let mut r = Conn::role(&engine, "alice", 2);
    declare_and_commit(&mut r, DECL_TB);
    let (id, hold) = r.txn.cursor_identity(NAME_A).expect("idle held");
    assert!(hold);
    assert_eq!(r.txn.cursor_id(NAME_A), Some(id));
    r.ok("BEGIN");
    assert_eq!(r.txn.cursor_identity(NAME_A), Some((id, true)));
    let _ = r.err("SELECT * FROM no_such_relation_zz");
    assert_eq!(r.txn.cursor_id(NAME_A), None);
}

#[test]
fn use_check_rejects_a_swapped_individual_with_34000_without_closing() {
    let (engine, _g) = new_core();
    world(&engine);
    let mut r = Conn::role(&engine, "alice", 2);
    declare_and_commit(&mut r, DECL_TB);
    let (id, _) = r.txn.cursor_identity(NAME_A).expect("held");
    assert!(r.use_check(id).is_ok());
    r.ok(&format!("CLOSE {NAME_A}"));
    declare_and_commit(&mut r, DECL_TB);
    let err = r.use_check(id).expect_err("swapped");
    assert_eq!(err.wire_code(), "34000");
    assert_eq!(r.rows(FETCH_A), 1, "the new individual is untouched");
}

#[test]
fn use_check_keeps_the_cursor_on_role_mismatch_and_closes_on_revoke() {
    let (engine, _g) = new_core();
    world(&engine);
    let mut op = Conn::admin(&engine, "alice");
    op.ok("GRANT rb TO ra");
    let mut r = Conn::role(&engine, "alice", 2);
    declare_and_commit(&mut r, DECL_TB);
    let (id, _) = r.txn.cursor_identity(NAME_A).expect("held");
    r.ok("SET ROLE rb");
    assert_eq!(r.use_check(id).expect_err("role").wire_code(), "34000");
    assert_eq!(r.caller_check().expect_err("role").wire_code(), "34000");
    r.ok("RESET ROLE");
    assert!(r.caller_check().is_ok());
    op.ok("REVOKE SELECT ON tb FROM ra");
    assert!(r.caller_check().is_ok(), "the caller check never closes");
    assert_eq!(r.use_check(id).expect_err("revoked").wire_code(), "42501");
    assert!(r.txn.cursor_identity(NAME_A).is_none(), "closed");
}

#[test]
fn use_check_closes_on_definition_change_with_55000() {
    let (engine, _g) = new_core();
    world(&engine);
    let mut r = Conn::role(&engine, "alice", 2);
    declare_and_commit(
        &mut r,
        "DECLARE hc_recheck_a CURSOR WITH HOLD FOR SELECT n FROM vb",
    );
    let (id, _) = r.txn.cursor_identity(NAME_A).expect("held");
    let mut op = Conn::admin(&engine, "alice");
    op.ok("CREATE OR REPLACE VIEW vb AS SELECT n FROM tb WHERE n > 0");
    assert_eq!(r.use_check(id).expect_err("changed").wire_code(), "55000");
    assert!(r.txn.cursor_identity(NAME_A).is_none());
}

#[test]
fn use_check_skips_the_recheck_for_a_tx_registry_cursor() {
    let (engine, _g) = new_core();
    world(&engine);
    let mut r = Conn::role(&engine, "alice", 2);
    r.ok("BEGIN");
    r.ok(DECL_TB);
    let (id, _) = r.txn.cursor_identity(NAME_A).expect("tx registry");
    let mut op = Conn::admin(&engine, "alice");
    op.ok("REVOKE SELECT ON tb FROM ra");
    assert!(r.use_check(id).is_ok());
}
