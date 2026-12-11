//! 明示 Tx 内の `ALTER TABLE`（改名・型変更・制約削除。Issue #3552）と `CREATE MATERIALIZED VIEW`
//! （Issue #3555）の組み合わせ（SQL-80・TABLE-42・TABLE-38 のポインタ）の結合テスト。fail-closed を固定する:
//! - 改名・型変更・制約削除の後の `CREATE MATERIALIZED VIEW` は、同じ Tx の後続文の拒否（古い判定で読まない）として
//!   `0A000` になる（受け皿 #3533）。
//! - `CREATE MATERIALIZED VIEW` の後に同じ Tx で、そのマテビューの基底表を改名・型変更するのは、マテビューが
//!   基底表を参照している間は依存オブジェクトとして拒否され（応答コードは自動コミットと同じ写像・同じ依存判定）、
//!   何も変えない。COMMIT 後もマテビューは壊れず元の基底表から読める。

use engine::catalog::{ColumnDef, ColumnType, TableSchema};
use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::recovery::required_op_id::OperationId;
use engine::row_codec::Value;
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

fn ddl_session() -> SessionState {
    let mut session = SessionState::default();
    session.allow_ddl();
    session
}

/// 基底表 `docs`（`n` は変更・改名・制約の対象）に alice の行を 1 件置き、alice の全文脈を実体化対象にした core。
fn new_core(label: &str) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(label);
    let storage = Storage::open(&path).expect("open storage");
    storage
        .create_table(&TableSchema::new(
            "docs",
            vec![
                ColumnDef::new("embedding", ColumnType::Vector(2), false),
                ColumnDef::new("body", ColumnType::Text, false),
                ColumnDef::new("n", ColumnType::Integer, false),
            ],
        ))
        .expect("create table");
    engine::tenant::insert_typed_row(
        &storage,
        "docs",
        &ctx(),
        1,
        Visibility::Private,
        &[
            Value::Vector(vec![1.0, 0.0]),
            Value::Text("a1".to_string()),
            Value::Integer(5),
        ],
        &OperationId::parse("seed-1").expect("valid operation id"),
    )
    .expect("seed row");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider))
        .with_materialization_contexts(vec![
            ctx(),
            PolicyContext::new("alice").expect("valid tenant"),
        ]);
    (core, CleanupGuard(path))
}

fn tx<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> Result<SqlOutcome, SqlSurfaceError> {
    core.execute_sql_in_txn(&ctx(), session, txn, sql)
}

fn tx_ok<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) {
    tx(core, session, txn, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
}

fn tx_code<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> &'static str {
    tx(core, session, txn, sql).expect_err(sql).wire_code()
}

fn auto_ok(core: &EngineCore, sql: &str) {
    core.execute_sql_in_session(&ctx(), &mut ddl_session(), sql)
        .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
}

fn read_rows(core: &EngineCore, sql: &str) -> Result<usize, &'static str> {
    match core.execute_sql_in_session(&ctx(), &mut SessionState::default(), sql) {
        Ok(SqlOutcome::Query(r)) => Ok(r.rows.len()),
        Ok(other) => panic!("expected Query, got {other:?}"),
        Err(e) => Err(e.wire_code()),
    }
}

/// マテビューに参照される基底表への `RENAME`・`RENAME COLUMN`・`ALTER COLUMN TYPE` の応答コード。
/// 追随が入るまでの暫定拒否（設計記録 `alter-table-rename-table.md`・`alter-table-rename-column.md`）で、
/// 自動コミットも Tx 内も固定の `0A000`（`XX000` の内部エラーにしない）。「両経路が一致する」だけの確認では
/// 両方が `XX000` でも通るため、期待値をここで直接固定する。
const MATVIEW_DEPENDENT_ALTER_CODE: &str = "0A000";

/// 同じ文を自動コミットで実行したときの応答コード（マテビュー作成済みの基底表）。Tx 内の応答と、固定の期待値の
/// 両方に突き合わせる基準にする。
fn autocommit_code(ddl: &str) -> &'static str {
    let (core, _g) = new_core("s3552-mv-auto");
    auto_ok(&core, MV);
    core.execute_sql_in_session(&ctx(), &mut ddl_session(), ddl)
        .expect_err(ddl)
        .wire_code()
}

const MV: &str = "CREATE MATERIALIZED VIEW mv AS SELECT body FROM docs";

// tracked: #3533
#[test]
fn create_matview_after_rename_or_alter_type_is_rejected_with_0a000() {
    for ddl in [
        "ALTER TABLE docs RENAME TO docs2",
        "ALTER TABLE docs RENAME COLUMN body TO body2",
        "ALTER TABLE docs ALTER COLUMN n TYPE BIGINT",
    ] {
        let (core, _g) = new_core("s3552-mv-after");
        let mut session = ddl_session();
        let mut txn = core.new_session_transaction();
        tx_ok(&core, &mut session, &mut txn, "BEGIN");
        tx_ok(&core, &mut session, &mut txn, ddl);
        let code = tx_code(&core, &mut session, &mut txn, MV);
        // 改名は古い ACL を読まない契約（#3533）で、型変更は同じ Tx の DDL の後の CREATE として、どちらも固定の `0A000`。
        assert_eq!(code, "0A000", "{ddl}");
        assert_eq!(txn.status(), TransactionStatus::Failed);
        tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
        // 何も残らない。
        assert_eq!(
            read_rows(&core, "SELECT body FROM mv"),
            Err("42P01"),
            "{ddl}"
        );
    }
}

#[test]
// intentional: docs/design/alter-table-rename-table.md, docs/design/alter-table-rename-column.md
fn alter_base_table_after_create_matview_is_refused_and_leaves_the_matview_intact() {
    for ddl in [
        "ALTER TABLE docs RENAME TO docs2",
        "ALTER TABLE docs RENAME COLUMN body TO body2",
        "ALTER TABLE docs ALTER COLUMN n TYPE BIGINT",
    ] {
        let code = autocommit_code(ddl);
        let (core, _g) = new_core("s3552-mv-then");
        let mut session = ddl_session();
        let mut txn = core.new_session_transaction();
        tx_ok(&core, &mut session, &mut txn, "BEGIN");
        tx_ok(&core, &mut session, &mut txn, MV);
        let got = tx_code(&core, &mut session, &mut txn, ddl);
        assert_eq!(got, MATVIEW_DEPENDENT_ALTER_CODE, "tx: {ddl}");
        assert_eq!(code, MATVIEW_DEPENDENT_ALTER_CODE, "autocommit: {ddl}");
        assert_eq!(txn.status(), TransactionStatus::Failed);
        tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
        assert_eq!(
            read_rows(&core, "SELECT body FROM mv"),
            Err("42P01"),
            "{ddl}"
        );
    }
}

/// マテビューを COMMIT で確定した後、別の Tx での基底表の改名・型変更も依存として拒否され、マテビューは
/// 元の基底表から読めるまま残る（取り込みで結合した 2 つの機能が、確定後のマテビューを壊さない）。
#[test]
// intentional: docs/design/alter-table-rename-table.md, docs/design/alter-table-rename-column.md
fn committed_matview_survives_refused_alter_of_its_base_table() {
    let (core, _g) = new_core("s3552-mv-committed");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut session, &mut txn, "BEGIN");
    tx_ok(&core, &mut session, &mut txn, MV);
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(read_rows(&core, "SELECT body FROM mv"), Ok(1));
    for ddl in [
        "ALTER TABLE docs RENAME TO docs2",
        "ALTER TABLE docs RENAME COLUMN body TO body2",
        "ALTER TABLE docs ALTER COLUMN n TYPE BIGINT",
    ] {
        let mut txn = core.new_session_transaction();
        tx_ok(&core, &mut session, &mut txn, "BEGIN");
        let code = tx_code(&core, &mut session, &mut txn, ddl);
        assert_eq!(code, MATVIEW_DEPENDENT_ALTER_CODE, "tx: {ddl}");
        assert_eq!(
            autocommit_code(ddl),
            MATVIEW_DEPENDENT_ALTER_CODE,
            "autocommit: {ddl}"
        );
        tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
        assert_eq!(read_rows(&core, "SELECT body FROM mv"), Ok(1), "{ddl}");
        assert_eq!(read_rows(&core, "SELECT body FROM docs"), Ok(1), "{ddl}");
    }
    auto_ok(&core, "SELECT body FROM mv");
}

/// 依存するマテビューの名前（固定文言にも基底表名にも部分一致しない）。
const SECRET_MV: &str = "secret_dep_mv";

/// 依存による暫定拒否の応答は、依存するオブジェクトの名前を含まない（存在の漏えいを避ける固定文言）。
#[test]
// intentional: docs/design/alter-table-rename-table.md, docs/design/alter-table-rename-column.md
fn matview_dependent_alter_refusal_does_not_name_the_dependent() {
    let mv_sql = format!("CREATE MATERIALIZED VIEW {SECRET_MV} AS SELECT body FROM docs");
    for ddl in [
        "ALTER TABLE docs RENAME TO docs2",
        "ALTER TABLE docs RENAME COLUMN body TO body2",
        "ALTER TABLE docs ALTER COLUMN n TYPE BIGINT",
    ] {
        let (core, _g) = new_core("s3638-mv-auto");
        auto_ok(&core, &mv_sql);
        let auto_err = core
            .execute_sql_in_session(&ctx(), &mut ddl_session(), ddl)
            .expect_err(ddl);

        let (core2, _g2) = new_core("s3638-mv-tx");
        let mut session = ddl_session();
        let mut txn = core2.new_session_transaction();
        tx_ok(&core2, &mut session, &mut txn, "BEGIN");
        tx_ok(&core2, &mut session, &mut txn, &mv_sql);
        let tx_err = tx(&core2, &mut session, &mut txn, ddl).expect_err(ddl);
        assert_eq!(txn.status(), TransactionStatus::Failed, "{ddl}");

        for (path, err) in [("autocommit", &auto_err), ("tx", &tx_err)] {
            assert_eq!(
                err.wire_code(),
                MATVIEW_DEPENDENT_ALTER_CODE,
                "{path}: {ddl}"
            );
            for shown in [err.to_string(), format!("{err:?}")] {
                assert!(!shown.contains(SECRET_MV), "{path}: {ddl}: {shown}");
            }
        }
        tx_ok(&core2, &mut session, &mut txn, "ROLLBACK");
        assert_eq!(
            read_rows(&core, &format!("SELECT body FROM {SECRET_MV}")),
            Ok(1),
            "{ddl}"
        );
        assert_eq!(read_rows(&core, "SELECT body FROM docs"), Ok(1), "{ddl}");
    }
}
