//! 準備済みの書き込み文の Execute が、Bind 時の `RETURNING` の列と実行時の表定義の差を書き込みの前に検出する
//! ことの結合テスト（Issue #3564。ポインタ: SQL-21・SQL-31。設計記録は `docs/design/schema-tenant-namespace.md`
//! 「判定の時点（Issue #3561）」・`docs/design/sql-returning.md`）。
//!
//! 流れは Parse → Bind → Describe の後に別の接続が表を別の列の型で作り直し、Bind 時の列を渡して Execute する。
//! 同一スレッドで順に実行し、時間計測に依存しない。

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::exec::ColumnMeta;
use engine::sql::mode::SessionState;
use engine::sql::transaction::SessionTransaction;
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::legacy_table;
use crate::temp_db;
use legacy_table::LegacyExec as _;
use temp_db::{unique_db_path, CleanupGuard};

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn ok(core: &EngineCore, ctx: &PolicyContext, sql: &str) -> SqlOutcome {
    let mut session = SessionState::default();
    session.allow_ddl();
    core.execute_sql_in_session_legacy(ctx, &mut session, sql)
        .unwrap_or_else(|e| panic!("{sql} must succeed, got {e:?}"))
}

fn row_count(core: &EngineCore, table: &str) -> usize {
    match ok(
        core,
        &ctx("tenant-a"),
        &format!("SELECT id FROM {table} LIMIT 100"),
    ) {
        SqlOutcome::Query(r) => r.rows.len(),
        other => panic!("expected Query outcome, got {other:?}"),
    }
}

/// 列 `n` の型だけが異なる表 `w` を作り直す（Bind 後の定義変更の再現）。
fn recreate(core: &EngineCore, ty: &str) {
    let sys = ctx("sys");
    ok(core, &sys, "DROP TABLE w");
    ok(core, &sys, &format!("CREATE TABLE w (n {ty})"));
    ok(
        core,
        &ctx("tenant-a"),
        "INSERT INTO w (id, n) VALUES (1, 5)",
    );
}

fn fixture(label: &str) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(label);
    let guard = CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    let sys = ctx("sys");
    ok(&core, &sys, "CREATE TABLE w (n BIGINT)");
    ok(&core, &sys, "CREATE TABLE src (n BIGINT)");
    let a = ctx("tenant-a");
    ok(&core, &a, "INSERT INTO w (id, n) VALUES (1, 5)");
    ok(&core, &a, "INSERT INTO src (id, n) VALUES (1, 5)");
    (core, guard)
}

struct Conn<'e> {
    core: &'e EngineCore,
    ctx: PolicyContext,
    session: SessionState,
    txn: SessionTransaction<'e>,
}

impl<'e> Conn<'e> {
    fn new(core: &'e EngineCore) -> Self {
        Self {
            core,
            ctx: ctx("tenant-a"),
            session: SessionState::default(),
            txn: core.new_session_transaction(),
        }
    }

    fn sql(&mut self, sql: &str) {
        self.core
            .execute_sql_in_txn(&self.ctx, &mut self.session, &mut self.txn, sql)
            .unwrap_or_else(|e| panic!("{sql} must succeed in the transaction, got {e:?}"));
    }

    /// Parse → Bind → Describe(portal)。Bind 時の結果列を返す。
    fn bind(
        &mut self,
        sql: &str,
    ) -> (
        engine::core::PreparedSql,
        engine::core::ParsedSql,
        Vec<ColumnMeta>,
    ) {
        let prepared = self
            .core
            .parse_sql_prepared(sql)
            .unwrap_or_else(|e| panic!("prepare {sql}: {e:?}"));
        let bound = self
            .core
            .bind_prepared_in_txn(&self.session, &self.txn, &prepared, &[])
            .unwrap_or_else(|e| panic!("bind {sql}: {e:?}"));
        let columns = self
            .core
            .describe_parsed_in_txn(&self.session, &self.txn, &bound)
            .unwrap_or_else(|e| panic!("describe {sql}: {e:?}"))
            .expect("RETURNING columns");
        (prepared, bound, columns)
    }

    fn execute(
        &mut self,
        prepared: &engine::core::PreparedSql,
        bound: &engine::core::ParsedSql,
        expected: &[ColumnMeta],
    ) -> Result<SqlOutcome, engine::sql::allowlist::SqlSurfaceError> {
        self.core.execute_prepared_in_txn_expecting(
            &self.ctx,
            &mut self.session,
            &mut self.txn,
            prepared,
            bound,
            Some(expected),
        )
    }
}

/// RETURNING つきの書き込み 6 形（INSERT の単一行・複数行・UPSERT・`INSERT ... SELECT`、DELETE・UPDATE の
/// 単一行形と述語形）。実行時に列 `n` の型が変わった表では、同じ文の結果列が Bind 時と食い違う。
const FORMS: &[&str] = &[
    "INSERT INTO w (id, n) VALUES (2, 7) RETURNING n",
    "INSERT INTO w (id, n) VALUES (2, 7), (3, 8) RETURNING n",
    "INSERT INTO w (id, n) VALUES (1, 7) ON CONFLICT (id) DO UPDATE SET n = 9 RETURNING n",
    "INSERT INTO w (id, n) SELECT n, n FROM src RETURNING n",
    "DELETE FROM w WHERE id = 1 RETURNING n",
    "DELETE FROM w WHERE n = 5 RETURNING n",
    "UPDATE w SET n = 7 WHERE id = 1 RETURNING n",
    "UPDATE w SET n = 7 WHERE n = 5 RETURNING n",
];

// intentional: docs/design/schema-tenant-namespace.md
// 根拠の節: 判定の時点（Issue #3561）。Bind 後の定義変更は書き込みの前に固定文言の 0A000 で拒否する
#[test]
fn definition_change_after_bind_is_rejected_before_write() {
    for (i, sql) in FORMS.iter().enumerate() {
        for explicit in [false, true] {
            let (core, _g) = fixture(&format!("sql31-rexp-{i}-{explicit}"));
            let mut c = Conn::new(&core);
            if explicit {
                c.sql("BEGIN");
            }
            let (prepared, bound, columns) = c.bind(sql);
            recreate(&core, "DOUBLE PRECISION");
            let err = c
                .execute(&prepared, &bound, &columns)
                .expect_err(&format!("{sql} (explicit={explicit}) must be rejected"));
            assert_eq!(
                err.wire_code(),
                "0A000",
                "{sql} (explicit={explicit}): {err}"
            );
            assert!(
                err.to_string().contains("re-prepare the statement"),
                "{sql}: {err}"
            );
            if explicit {
                c.sql("ROLLBACK");
            }
            // 行の書き込みは起きていない（再作成後の 1 行のまま）。
            assert_eq!(row_count(&core, "w"), 1, "{sql} (explicit={explicit})");
        }
    }
}

/// 陰性対照: 定義が変わっていなければ同じ入口で成功する（自動コミット・明示 Tx）。
#[test]
fn unchanged_definition_executes_with_expected_columns() {
    for (i, sql) in FORMS.iter().enumerate() {
        for explicit in [false, true] {
            let (core, _g) = fixture(&format!("sql31-rexp-ok-{i}-{explicit}"));
            let mut c = Conn::new(&core);
            if explicit {
                c.sql("BEGIN");
            }
            let (prepared, bound, columns) = c.bind(sql);
            let outcome = c
                .execute(&prepared, &bound, &columns)
                .unwrap_or_else(|e| panic!("{sql} (explicit={explicit}): {e:?}"));
            assert!(matches!(outcome, SqlOutcome::Returning(_)), "{sql}");
            if explicit {
                c.sql("COMMIT");
            }
        }
    }
}

/// 再作成の後に Describe・Bind をやり直した文は、新しい定義の列で成功する。
#[test]
fn rebound_statement_after_recreate_executes() {
    let (core, _g) = fixture("sql31-rexp-rebind");
    let mut c = Conn::new(&core);
    recreate(&core, "DOUBLE PRECISION");
    let (prepared, bound, columns) = c.bind("INSERT INTO w (id, n) VALUES (2, 7) RETURNING n");
    assert!(format!("{columns:?}").contains("Double"), "{columns:?}");
    c.execute(&prepared, &bound, &columns).expect("execute");
    assert_eq!(row_count(&core, "w"), 2);
}

/// データ変更 CTE は期待値の対象外（トップレベルの書き込み 6 形ではない）。期待値を渡しても照合されない。
#[test]
fn data_modifying_cte_ignores_expected_columns() {
    let (core, _g) = fixture("sql31-rexp-cte");
    let mut c = Conn::new(&core);
    let sql = "WITH d AS (DELETE FROM w WHERE id = 1 RETURNING n) SELECT n FROM d";
    let prepared = core.parse_sql_prepared(sql).expect("prepare");
    let bound = core
        .bind_prepared_in_txn(&c.session, &c.txn, &prepared, &[])
        .expect("bind");
    c.execute(&prepared, &bound, &[]).expect("execute");
    assert_eq!(row_count(&core, "w"), 0);
}
