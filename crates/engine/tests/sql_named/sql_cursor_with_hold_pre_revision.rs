//! relation の「定義の版」の表を持たない DB（版の導入前と同じ状態）で、持ち越したカーソルの定義の再検査を
//! SQL 経由で固定する結合テスト（WIRE-27・TASK-347・Issue #4559。設計記録:
//! `docs/design/sql-cursor-with-hold.md` の D4）。版は値なしを 0 と読み、次の DDL で初めて値が付く。

// 許可（clippy::disallowed_methods）: 版の表を消すために redb を直接開く。
#![allow(clippy::disallowed_methods)]

use std::path::Path;

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::exec::Cell;
use engine::sql::mode::SessionState;
use engine::sql::transaction::SessionTransaction;
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};
use redb::TableDefinition;

use crate::temp_db;
use temp_db::{unique_db_path, CleanupGuard};

const REVISION: TableDefinition<&str, u64> = TableDefinition::new("relation_revision");
const COUNTER: TableDefinition<&str, u64> = TableDefinition::new("relation_revision_counter");

/// ロール ID は全テナントの通し番号。テナントごとに `adm`・`ra` の順で作る。
const ALICE: (&str, u64) = ("alice", 1);
const BOB: (&str, u64) = ("bob", 3);
const CAROL: (&str, u64) = ("carol", 5);
/// 他テナントが `tb` に置く非 public の値。alice の値（1〜4）の前後に並ぶので、漏れれば最初の `FETCH` から現れる。
const FOREIGN: [((&str, u64), [i64; 2]); 2] = [(BOB, [-2, 90]), (CAROL, [-1, 91])];

struct Conn<'e> {
    engine: &'e EngineCore,
    caller: PolicyContext,
    session: SessionState,
    txn: SessionTransaction<'e>,
}

impl<'e> Conn<'e> {
    fn with(engine: &'e EngineCore, tenant: &str, session: SessionState) -> Self {
        Self {
            engine,
            caller: PolicyContext::with_visibilities(
                tenant,
                [Visibility::Public, Visibility::Private],
            )
            .expect("valid tenant"),
            session,
            txn: engine.new_session_transaction(),
        }
    }

    fn session(tenant: &str) -> SessionState {
        let mut session = SessionState::default();
        assert!(session.bind_resolution_tenant(tenant));
        session
    }

    /// テナントの `adm`（全権限・DDL 可）。
    fn admin(engine: &'e EngineCore, (tenant, id): (&str, u64)) -> Self {
        let mut session = Self::session(tenant);
        session.bind_role_ids(id, id);
        session.grant_bootstrap_all_privileges();
        session.allow_ddl();
        Self::with(engine, tenant, session)
    }

    /// テナントの `ra`（ACL の対象）。
    fn reader(engine: &'e EngineCore, (tenant, id): (&str, u64)) -> Self {
        let mut session = Self::session(tenant);
        session.bind_role_ids(id + 1, id + 1);
        Self::with(engine, tenant, session)
    }

    fn run(&mut self, sql: &str) -> Result<SqlOutcome, String> {
        self.engine
            .execute_sql_in_txn(&self.caller, &mut self.session, &mut self.txn, sql)
            .map_err(|e| e.wire_code().to_string())
    }

    fn ok(&mut self, sql: &str) {
        self.run(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }

    /// `FETCH`・`SELECT` が返した `n` の値（返した順）。
    fn values(&mut self, sql: &str) -> Vec<i64> {
        let rows = match self.run(sql).unwrap_or_else(|e| panic!("{sql}: {e}")) {
            SqlOutcome::Fetch(r) => r.rows,
            SqlOutcome::Query(r) => r.rows,
            other => panic!("{sql}: {other:?}"),
        };
        rows.iter()
            .map(|row| match row.cells.as_slice() {
                [Cell::SignedInteger(n)] => *n,
                other => panic!("{sql}: {other:?}"),
            })
            .collect()
    }
}

fn open(path: &Path) -> EngineCore {
    let storage = Storage::open(path).expect("open storage");
    EngineCore::from_storage(storage, Box::new(CpuScalarProvider))
}

fn create_roles(engine: &EngineCore, tenant: &str) {
    let mut session = Conn::session(tenant);
    session.allow_ddl();
    let mut op = Conn::with(engine, tenant, session);
    for role in ["adm", "ra"] {
        op.ok(&format!("CREATE ROLE {role}"));
    }
}

/// 表 `tb`（3 行）を作り `ra` に読ませる。`round` は作り直しの投入で operation_id を分ける。
fn create_table(op: &mut Conn<'_>, round: u32) {
    op.ok("CREATE TABLE tb (n INTEGER)");
    for i in 1..=3 {
        op.ok(&format!(
            "INSERT INTO tb (n) VALUES ({i}) USING OPERATION_ID 'seed-{round}-{i}'"
        ));
    }
    op.ok("GRANT SELECT ON tb TO ra");
}

/// 表 `tb`（alice の 3 行と [`FOREIGN`] の行）とビュー `vb` を SQL で作った後、版の 2 表を消して開き直す。
fn pre_revision_core() -> (EngineCore, CleanupGuard) {
    let path = unique_db_path("sql-cursor-with-hold-pre-revision");
    let guard = CleanupGuard(path.clone());
    {
        let engine = open(&path);
        create_roles(&engine, ALICE.0);
        let mut op = Conn::admin(&engine, ALICE);
        create_table(&mut op, 0);
        op.ok("CREATE VIEW vb AS SELECT n FROM tb");
        op.ok("GRANT SELECT ON vb TO ra");
        for (who, values) in FOREIGN {
            create_roles(&engine, who.0);
            let mut other = Conn::admin(&engine, who);
            for n in values {
                other.ok(&format!(
                    "INSERT INTO tb (n) VALUES ({n}) USING OPERATION_ID '{}-{n}'",
                    who.0
                ));
            }
            // 陽性対照: 行は実在し、持ち主には読める。
            let own = other.values("SELECT n FROM tb ORDER BY n LIMIT 100");
            assert_eq!(own, values, "{}", who.0);
        }
    }
    {
        let db = redb::Database::open(&path).expect("open redb");
        let txn = db.begin_write().expect("begin write");
        assert!(txn.delete_table(REVISION).expect("delete revisions"));
        assert!(txn.delete_table(COUNTER).expect("delete counter"));
        txn.commit().expect("commit");
    }
    (open(&path), guard)
}

/// `ra` が `relation` の持ち越しカーソル `h` を宣言し、1 行読んだ状態を作る。
fn declare<'e>(engine: &'e EngineCore, relation: &str) -> Conn<'e> {
    let mut r = Conn::reader(engine, ALICE);
    r.ok("BEGIN");
    r.ok(&format!(
        "DECLARE h CURSOR WITH HOLD FOR SELECT n FROM {relation} ORDER BY n LIMIT 100"
    ));
    r.ok("COMMIT");
    assert_eq!(r.values("FETCH 1 FROM h"), [1], "{relation}");
    r
}

fn assert_closed_with_55000(r: &mut Conn<'_>) {
    assert_eq!(r.run("FETCH 1 FROM h").err().as_deref(), Some("55000"));
    assert_eq!(r.run("FETCH 1 FROM h").err().as_deref(), Some("34000"));
}

#[test]
fn unchanged_definition_and_row_writes_keep_the_cursor() {
    for relation in ["tb", "vb"] {
        let (engine, _g) = pre_revision_core();
        let mut r = declare(&engine, relation);
        assert_eq!(r.values("FETCH 1 FROM h"), [2], "{relation}");
        let mut op = Conn::admin(&engine, ALICE);
        op.ok("INSERT INTO tb (n) VALUES (4) USING OPERATION_ID 'w-1'");
        op.ok("DELETE FROM tb WHERE n = 2");
        assert_eq!(r.values("FETCH ALL FROM h"), [3], "{relation}");
    }
}

#[test]
fn recreating_the_same_definition_closes_with_55000() {
    let (engine, _g) = pre_revision_core();
    let mut op = Conn::admin(&engine, ALICE);
    op.ok("DROP VIEW vb");
    let mut r = declare(&engine, "tb");
    op.ok("DROP TABLE tb");
    create_table(&mut op, 1);
    assert_closed_with_55000(&mut r);
}

#[test]
fn add_column_closes_with_55000() {
    let (engine, _g) = pre_revision_core();
    let mut r = declare(&engine, "tb");
    Conn::admin(&engine, ALICE).ok("ALTER TABLE tb ADD COLUMN m INTEGER");
    assert_closed_with_55000(&mut r);
}

#[test]
fn replacing_a_view_with_the_same_definition_closes_with_55000() {
    let (engine, _g) = pre_revision_core();
    let mut r = declare(&engine, "vb");
    Conn::admin(&engine, ALICE).ok("CREATE OR REPLACE VIEW vb AS SELECT n FROM tb");
    assert_closed_with_55000(&mut r);
}

#[test]
fn other_tenants_ddl_and_writes_keep_the_cursor() {
    for relation in ["tb", "vb"] {
        let (engine, _g) = pre_revision_core();
        let mut r = declare(&engine, relation);
        for ((who, _), table) in FOREIGN.into_iter().zip(["tb_bob", "tb_carol"]) {
            let mut other = Conn::admin(&engine, who);
            other.ok(&format!(
                "INSERT INTO tb (n) VALUES (0) USING OPERATION_ID 'late-{table}'"
            ));
            other.ok(&format!("CREATE TABLE {table} (n INTEGER)"));
            other.ok(&format!(
                "INSERT INTO {table} (n) VALUES (7) USING OPERATION_ID 'w-{table}'"
            ));
            other.ok(&format!("ALTER TABLE {table} ADD COLUMN m INTEGER"));
            other.ok(&format!("DROP TABLE {table}"));
        }
        assert_eq!(r.values("FETCH ALL FROM h"), [2, 3], "{relation}");
    }
}
