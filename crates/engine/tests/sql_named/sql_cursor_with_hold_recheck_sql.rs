//! 持ち越したカーソルの D4 再検査を SQL 経由で固定する結合テスト（列単位 `REVOKE`・SCHEMA `USAGE`・`FORCE`・
//! 所有者の変更・自／他テナントのポリシー変更・行の書き込み・優先順位の行 5・6・7）。
//! WIRE-27・RLS-7・SQL-40・Issue #3341。設計記録: `docs/design/sql-cursor-with-hold.md` の D2・D4。
//!
//! 既定の engine で受理する。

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
    let path = unique_db_path("sql-cursor-with-hold-recheck-sql");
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

const DECL_TB: &str =
    "DECLARE hc_sql SCROLL CURSOR WITH HOLD FOR SELECT n FROM tb ORDER BY n LIMIT 100";
const FETCH_A: &str = "FETCH NEXT FROM hc_sql";

fn declare_and_commit(c: &mut Conn<'_>, decl: &str) {
    c.ok("BEGIN");
    c.ok(decl);
    c.ok("COMMIT");
}

/// 閉鎖の 1 回目は `code`、2 回目以降は `34000`（個体は閉じている）。
fn assert_closes_with(c: &mut Conn<'_>, stmt: &str, code: &str) {
    assert_eq!(c.code(stmt), code, "{stmt}");
    assert_eq!(c.code(stmt), "34000", "{stmt}");
}

#[test]
fn column_revoke_closes_with_42501() {
    let (engine, _g) = new_core();
    roles(&engine, "alice");
    let mut op = Conn::admin(&engine, "alice");
    op.ok("CREATE TABLE tb (n INTEGER)");
    op.ok("INSERT INTO tb (n) VALUES (1) USING OPERATION_ID 'seed-1'");
    op.ok("GRANT SELECT (n) ON tb TO ra");
    let mut r = Conn::role(&engine, "alice", 2);
    declare_and_commit(&mut r, DECL_TB);
    op.ok("REVOKE SELECT (n) ON tb FROM ra");
    assert_closes_with(&mut r, FETCH_A, "42501");
}

#[test]
fn schema_usage_revoke_closes_with_42501() {
    let (engine, _g) = new_core();
    roles(&engine, "alice");
    let mut op = Conn::admin(&engine, "alice");
    op.ok("CREATE SCHEMA sc");
    op.ok("CREATE TABLE sc.tb (n INTEGER)");
    op.ok("INSERT INTO sc.tb (n) VALUES (1) USING OPERATION_ID 'seed-1'");
    op.ok("GRANT USAGE ON SCHEMA sc TO ra");
    op.ok("GRANT SELECT ON sc.tb TO ra");
    let mut r = Conn::role(&engine, "alice", 2);
    declare_and_commit(
        &mut r,
        "DECLARE hc_sql SCROLL CURSOR WITH HOLD FOR SELECT n FROM sc.tb LIMIT 100",
    );
    op.ok("REVOKE USAGE ON SCHEMA sc FROM ra");
    assert_closes_with(&mut r, FETCH_A, "42501");
}

#[test]
fn force_row_level_security_closes_with_55000() {
    let (engine, _g) = new_core();
    world(&engine);
    let mut op = Conn::admin(&engine, "alice");
    declare_and_commit(&mut op, DECL_TB);
    let mut ddl = Conn::admin(&engine, "alice");
    ddl.ok("ALTER TABLE tb FORCE ROW LEVEL SECURITY");
    assert_closes_with(&mut op, FETCH_A, "55000");
}

#[test]
fn owner_change_closes_cursor() {
    let (engine, _g) = new_core();
    world(&engine);
    let mut op = Conn::admin(&engine, "alice");
    op.ok("GRANT SELECT ON tb TO adm");
    op.ok("ALTER TABLE tb OWNER TO ra");
    let mut r = Conn::role(&engine, "alice", 2);
    declare_and_commit(&mut r, DECL_TB);
    op.ok("ALTER TABLE tb OWNER TO rb");
    let c = r.code(FETCH_A);
    assert!(c == "55000" || c == "42501", "{c}");
    assert_eq!(r.code(FETCH_A), "34000");
}

#[test]
fn own_policy_and_row_security_change_close_with_55000() {
    for change in [
        "CREATE POLICY p2 ON tb FOR SELECT USING (n > 1)",
        "ALTER POLICY p1 ON tb USING (n > 1)",
        "ALTER TABLE tb DISABLE ROW LEVEL SECURITY",
    ] {
        let (engine, _g) = new_core();
        world(&engine);
        let mut op = Conn::admin(&engine, "alice");
        op.ok("ALTER TABLE tb ENABLE ROW LEVEL SECURITY");
        op.ok("CREATE POLICY p1 ON tb FOR SELECT USING (true)");
        let mut r = Conn::role(&engine, "alice", 2);
        declare_and_commit(&mut r, DECL_TB);
        assert_eq!(r.rows(FETCH_A), 1, "{change}");
        op.ok(change);
        assert_closes_with(&mut r, FETCH_A, "55000");
    }
}

#[test]
fn other_tenant_policy_and_acl_change_does_not_close() {
    let (engine, _g) = new_core();
    world(&engine);
    let mut r = Conn::role(&engine, "alice", 2);
    declare_and_commit(&mut r, DECL_TB);
    roles(&engine, "bob");
    let mut other = Conn::admin_with_id(&engine, "bob", 4);
    other.ok("CREATE TABLE tb_bob (n INTEGER)");
    other.ok("INSERT INTO tb_bob (n) VALUES (7) USING OPERATION_ID 'w-b'");
    other.ok("ALTER TABLE tb_bob ENABLE ROW LEVEL SECURITY");
    other.ok("CREATE POLICY pb ON tb_bob FOR SELECT USING (true)");
    other.ok("ALTER POLICY pb ON tb_bob USING (false)");
    other.ok("ALTER TABLE tb_bob FORCE ROW LEVEL SECURITY");
    assert_eq!(r.rows(FETCH_A), 1);
}

#[test]
fn delete_and_update_of_declared_rows_keep_result() {
    let (engine, _g) = new_core();
    world(&engine);
    let mut r = Conn::role(&engine, "alice", 2);
    declare_and_commit(&mut r, DECL_TB);
    let mut op = Conn::admin(&engine, "alice");
    op.ok("DELETE FROM tb WHERE n = 2");
    op.ok("UPDATE tb SET n = 30 WHERE n = 3");
    assert_eq!(r.rows("FETCH ALL FROM hc_sql"), 3);
}

/// 行 6 は `CLOSE` に掛からない: 権限を失った後でも `CLOSE` は成功する。
#[test]
fn row6_does_not_apply_to_close_which_succeeds_after_revoke() {
    let (engine, _g) = new_core();
    world(&engine);
    let mut r = Conn::role(&engine, "alice", 2);
    declare_and_commit(&mut r, DECL_TB);
    let mut op = Conn::admin(&engine, "alice");
    op.ok("REVOKE SELECT ON tb FROM ra");
    r.ok("CLOSE hc_sql");
    assert_eq!(r.code(FETCH_A), "34000");
}

/// 行 5（`SET ROLE` による不一致）は行 6（権限の喪失）より先: 戻した後で初めて `42501`。
#[test]
fn row5_beats_row6_set_role_and_revoke() {
    let (engine, _g) = new_core();
    world(&engine);
    let mut op = Conn::admin(&engine, "alice");
    op.ok("GRANT rb TO ra");
    let mut r = Conn::role(&engine, "alice", 2);
    declare_and_commit(&mut r, DECL_TB);
    op.ok("REVOKE SELECT ON tb FROM ra");
    r.ok("SET ROLE rb");
    assert_eq!(r.code(FETCH_A), "34000");
    r.ok("RESET ROLE");
    assert_closes_with(&mut r, FETCH_A, "42501");
}

/// 行 6（権限の喪失）は行 7（前提の変化）より先: 権限が無ければ NO SCROLL の後退も `42501`。
#[test]
fn row6_beats_row7_revoke_and_backward_on_no_scroll() {
    let (engine, _g) = new_core();
    world(&engine);
    let mut r = Conn::role(&engine, "alice", 2);
    declare_and_commit(
        &mut r,
        "DECLARE hc_sql NO SCROLL CURSOR WITH HOLD FOR SELECT n FROM tb ORDER BY n LIMIT 100",
    );
    assert_eq!(r.rows("FETCH 2 FROM hc_sql"), 2);
    let mut op = Conn::admin(&engine, "alice");
    op.ok("REVOKE SELECT ON tb FROM ra");
    assert_closes_with(&mut r, "FETCH BACKWARD 1 FROM hc_sql", "42501");
}

/// 元に戻す変更（ABA）も、宣言時と最終状態が同じだけでは通さず `55000` で閉じる（Issue #4503）。
#[test]
fn reverted_changes_close_with_55000() {
    let cases: [&[&str]; 4] = [
        &[
            "ALTER TABLE tb DISABLE ROW LEVEL SECURITY",
            "ALTER TABLE tb ENABLE ROW LEVEL SECURITY",
        ],
        &[
            "ALTER TABLE tb FORCE ROW LEVEL SECURITY",
            "ALTER TABLE tb NO FORCE ROW LEVEL SECURITY",
        ],
        &[
            "DROP POLICY p1 ON tb",
            "CREATE POLICY p1 ON tb FOR SELECT USING (true)",
        ],
        &[
            "ALTER POLICY p1 ON tb USING (n > 1)",
            "ALTER POLICY p1 ON tb USING (true)",
        ],
    ];
    for changes in cases {
        let (engine, _g) = new_core();
        world(&engine);
        let mut op = Conn::admin(&engine, "alice");
        op.ok("ALTER TABLE tb ENABLE ROW LEVEL SECURITY");
        op.ok("CREATE POLICY p1 ON tb FOR SELECT USING (true)");
        let mut r = Conn::role(&engine, "alice", 2);
        declare_and_commit(&mut r, DECL_TB);
        assert_eq!(r.rows(FETCH_A), 1, "{changes:?}");
        for change in changes {
            op.ok(change);
        }
        assert_closes_with(&mut r, FETCH_A, "55000");
    }
}

/// 冪等な `ENABLE`・`WITH CHECK` だけの変更・書き込み専用ポリシー・他テナントの変更では閉じない。
#[test]
fn idempotent_and_write_only_changes_keep_cursor() {
    let (engine, _g) = new_core();
    world(&engine);
    let mut op = Conn::admin(&engine, "alice");
    op.ok("ALTER TABLE tb ENABLE ROW LEVEL SECURITY");
    op.ok("CREATE POLICY p1 ON tb FOR ALL USING (true) WITH CHECK (true)");
    let mut r = Conn::role(&engine, "alice", 2);
    declare_and_commit(&mut r, DECL_TB);
    op.ok("ALTER TABLE tb ENABLE ROW LEVEL SECURITY");
    op.ok("ALTER POLICY p1 ON tb WITH CHECK (n > 0)");
    op.ok("CREATE POLICY pw ON tb FOR INSERT WITH CHECK (true)");
    op.ok("DROP POLICY pw ON tb");
    assert_eq!(r.rows(FETCH_A), 1);
}

#[test]
fn other_tenant_reverted_changes_do_not_close() {
    let (engine, _g) = new_core();
    world(&engine);
    let mut op = Conn::admin(&engine, "alice");
    op.ok("ALTER TABLE tb ENABLE ROW LEVEL SECURITY");
    op.ok("CREATE POLICY p1 ON tb FOR SELECT USING (true)");
    let mut r = Conn::role(&engine, "alice", 2);
    declare_and_commit(&mut r, DECL_TB);
    roles(&engine, "bob");
    let mut other = Conn::admin_with_id(&engine, "bob", 4);
    other.ok("CREATE TABLE tb_bob (n INTEGER)");
    other.ok("ALTER TABLE tb_bob ENABLE ROW LEVEL SECURITY");
    other.ok("ALTER TABLE tb_bob DISABLE ROW LEVEL SECURITY");
    other.ok("ALTER TABLE tb_bob ENABLE ROW LEVEL SECURITY");
    other.ok("CREATE POLICY pb ON tb_bob FOR SELECT USING (true)");
    other.ok("DROP POLICY pb ON tb_bob");
    other.ok("CREATE POLICY pb ON tb_bob FOR SELECT USING (true)");
    assert_eq!(r.rows(FETCH_A), 1);
}

/// 所有者ロールを INHERIT で継承するメンバーが、直接の `SELECT` を持ったままメンバーシップを外されると、
/// 権限の段は通っても可視性の段で `55000` で閉じる。INHERIT FALSE の辺は所有者に届かないので閉じない。
#[test]
fn inherited_owner_membership_revoke_closes_with_55000() {
    let (engine, _g) = new_core();
    world(&engine);
    let mut op = Conn::admin(&engine, "alice");
    op.ok("ALTER TABLE tb OWNER TO rb");
    op.ok("GRANT rb TO ra");
    let mut r = Conn::role(&engine, "alice", 2);
    declare_and_commit(&mut r, DECL_TB);
    assert_eq!(r.rows(FETCH_A), 1);
    op.ok("REVOKE rb FROM ra");
    assert_closes_with(&mut r, FETCH_A, "55000");
}

#[test]
fn noinherit_owner_membership_revoke_keeps_cursor() {
    let (engine, _g) = new_core();
    world(&engine);
    let mut op = Conn::admin(&engine, "alice");
    op.ok("ALTER TABLE tb OWNER TO rb");
    op.ok("GRANT rb TO ra WITH INHERIT FALSE");
    let mut r = Conn::role(&engine, "alice", 2);
    declare_and_commit(&mut r, DECL_TB);
    op.ok("REVOKE rb FROM ra");
    assert_eq!(r.rows(FETCH_A), 1);
}
