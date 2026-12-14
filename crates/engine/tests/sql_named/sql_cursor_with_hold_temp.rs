//! 一時表を含む `DECLARE ... WITH HOLD` の拒否（`0A000`）と、持ち越した後に同名の一時表を作っても
//! カーソルの行と照合が変わらないことの結合テスト（WIRE-27・TASK-347。設計記録: `docs/design/sql-cursor-with-hold.md`）。
//!
//! 受理は `accept_with_hold_cursors_for_tests` で開けた engine だけで通る（本番では閉じている）。

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::mode::SessionState;
use engine::sql::transaction::{SessionTransaction, TransactionStatus};
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::temp_db;
use temp_db::{unique_db_path, CleanupGuard};

fn ctx() -> PolicyContext {
    PolicyContext::with_visibilities("alice", [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn op_session() -> SessionState {
    let mut s = SessionState::default();
    s.allow_ddl();
    assert!(s.bind_resolution_tenant("alice"));
    s
}

struct Conn<'e> {
    engine: &'e EngineCore,
    session: SessionState,
    txn: SessionTransaction<'e>,
}

impl<'e> Conn<'e> {
    fn new(engine: &'e EngineCore) -> Self {
        Self {
            engine,
            session: op_session(),
            txn: engine.new_session_transaction(),
        }
    }

    fn run(&mut self, sql: &str) -> Result<SqlOutcome, SqlSurfaceError> {
        self.engine
            .execute_sql_in_txn(&ctx(), &mut self.session, &mut self.txn, sql)
    }

    fn ok(&mut self, sql: &str) {
        self.run(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }

    /// 拒否の `(wire_code, 文言)`。
    fn rejected(&mut self, sql: &str) -> (String, String) {
        let e = self.run(sql).expect_err(sql);
        (e.wire_code().to_string(), e.to_string())
    }

    fn code(&mut self, sql: &str) -> String {
        self.rejected(sql).0
    }

    fn ns(&mut self, sql: &str) -> Vec<String> {
        match self.run(sql).unwrap_or_else(|e| panic!("{sql}: {e}")) {
            SqlOutcome::Fetch(r) => r.rows.iter().map(|row| format!("{row:?}")).collect(),
            other => panic!("{sql}: {other:?}"),
        }
    }
}

fn new_core() -> (EngineCore, CleanupGuard) {
    let path = unique_db_path("sql-cursor-with-hold-temp");
    let storage = Storage::open(&path).expect("open storage");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider))
        .accept_with_hold_cursors_for_tests();
    let mut op = Conn::new(&core);
    op.ok("CREATE TABLE tb (n INTEGER)");
    for i in 1..=3 {
        op.ok(&format!(
            "INSERT INTO tb (n) VALUES ({i}) USING OPERATION_ID 'seed-{i}'"
        ));
    }
    op.ok("CREATE VIEW vb AS SELECT n FROM tb");
    (core, CleanupGuard(path))
}

const TEMP_REJECT: &str =
    "feature not supported: this statement is not supported on temporary tables";

// intentional: docs/design/sql-cursor-with-hold.md
// 一時表の項（D4）。一時表を含む `WITH HOLD` は受理せず、固定文言の `0A000` で拒否する。
#[test]
fn declare_with_hold_over_temp_tables_is_rejected_with_0a000() {
    let (core, _g) = new_core();
    let mut c = Conn::new(&core);
    c.ok("CREATE TEMP TABLE tt (a INTEGER)");
    c.ok("INSERT INTO tt (a) VALUES (1)");
    let shapes = [
        "DECLARE hc CURSOR WITH HOLD FOR SELECT a FROM tt LIMIT 10",
        "DECLARE hc CURSOR WITH HOLD FOR SELECT tb.n FROM tb JOIN tt ON tb.n = tt.a LIMIT 10",
    ];
    for sql in shapes {
        let (code, msg) = c.rejected(sql);
        assert_eq!(
            (code.as_str(), msg.as_str()),
            ("0A000", TEMP_REJECT),
            "{sql}"
        );
        // カーソルは作られない。
        assert_eq!(c.code("FETCH ALL FROM hc"), "34000", "{sql}");
    }
    // `pg_temp.` 修飾は別の固定文言の `0A000`（一時表の schema を引かない）。
    let (code, msg) =
        c.rejected("DECLARE hc CURSOR WITH HOLD FOR SELECT a FROM pg_temp.tt LIMIT 10");
    assert_eq!(
        (code.as_str(), msg.as_str()),
        (
            "0A000",
            "feature not supported: relations in this schema are not supported"
        )
    );
    assert_eq!(c.code("FETCH ALL FROM hc"), "34000");
    // 明示 Tx の中では Tx が `Failed` になる。
    c.ok("BEGIN");
    assert_eq!(c.code(shapes[0]), "0A000");
    assert_eq!(c.txn.status(), TransactionStatus::Failed);
    c.ok("ROLLBACK");
    // 拒否は登録を残さない（同名の再宣言が `22000` にならない）。
    c.ok("DROP TABLE tt");
    c.ok("DECLARE hc CURSOR WITH HOLD FOR SELECT n FROM tb LIMIT 10");
}

// intentional: docs/design/sql-cursor-with-hold.md
// 一時表の項（D4）。永続表を隠す同名の一時表を含む形も拒否する。
#[test]
fn declare_with_hold_over_shadowing_temp_table_is_rejected() {
    let (core, _g) = new_core();
    let mut c = Conn::new(&core);
    c.ok("CREATE TEMP TABLE tb (n INTEGER)");
    let (code, msg) = c.rejected("DECLARE hc CURSOR WITH HOLD FOR SELECT n FROM tb LIMIT 10");
    assert_eq!((code.as_str(), msg.as_str()), ("0A000", TEMP_REJECT));
    assert_eq!(c.code("FETCH ALL FROM hc"), "34000");
}

fn held_cursor_ignores_later_temp_table(in_txn: bool) {
    let (core, _g) = new_core();
    let mut c = Conn::new(&core);
    if in_txn {
        c.ok("BEGIN");
    }
    c.ok("DECLARE hc SCROLL CURSOR WITH HOLD FOR SELECT n FROM vb LIMIT 100");
    if in_txn {
        c.ok("COMMIT");
    }
    assert_eq!(c.ns("FETCH NEXT FROM hc").len(), 1);
    c.ok("CREATE TEMP TABLE vb (n INTEGER)");
    c.ok("CREATE TEMP TABLE tb (n INTEGER)");
    c.ok("INSERT INTO tb (n) VALUES (9)");
    // 宣言時の行と位置のまま続き、閉じない。
    c.ok("MOVE NEXT FROM hc");
    assert_eq!(c.ns("FETCH NEXT FROM hc").len(), 1);
    c.ok("DROP TABLE tb");
    c.ok("DROP TABLE vb");
    assert_eq!(c.ns("FETCH PRIOR FROM hc").len(), 1);
    // 照合先は永続の relation のまま。置換が確定すると閉じる。
    let mut other = Conn::new(&core);
    other.ok("CREATE OR REPLACE VIEW vb AS SELECT n FROM tb WHERE n > 1");
    assert_eq!(c.code("FETCH NEXT FROM hc"), "55000");
    assert_eq!(c.code("FETCH NEXT FROM hc"), "34000");
}

#[test]
fn held_cursor_declared_outside_txn_ignores_later_temp_table() {
    held_cursor_ignores_later_temp_table(false);
}

#[test]
fn held_cursor_carried_over_commit_ignores_later_temp_table() {
    held_cursor_ignores_later_temp_table(true);
}
