//! 明示トランザクション内の `CREATE MATERIALIZED VIEW`（`WITH [NO] DATA`・`IF NOT EXISTS`・列別名）と、同じ Tx の
//! マテビューへの索引（SQL-80・SQL-31・SQL-23・TABLE-42・TASK-349 のポインタ、Issue #3555 の一部。親: #3533。
//! 設計記録: `docs/design/explicit-transaction.md`）の結合テスト。
//!
//! `EngineCore::execute_sql_in_txn`（明示 Tx の production 入口）で、CREATE を共有 write txn へ積み、COMMIT で
//! 原子的に確定し、ROLLBACK では痕跡を残さないことを固定する。3 テナントの行を置き、他テナントの行が内容・件数・
//! 応答に現れないことも確かめる。応答の区別（混同しないこと）:
//! - Tx 内の CREATE（`WITH NO DATA`・`IF NOT EXISTS`・存在する名前を含む全形）は、実行者が注入された全文脈を
//!   包含しない構成では、明示 Tx（`BEGIN` 後の文）では writer の取得・名前の存在判定より前に固定の `42501` で拒否される
//!   （#3629 の判断。暗黙 Tx は開始時に writer を取る既存の契約で、競合時は `55P03` が先。wire 側のテストが固定する）。
//!   包含する構成では受理される。autocommit は分離した実行境界のまま成功する。
//! - Tx 内の `REFRESH`・`DROP MATERIALIZED VIEW`（#3703）も同じ認可で、包含しない構成は固定の `42501`。
//!   同じ Tx で DDL を積んだ後・SCHEMA 配下の REFRESH は `0A000`（受け皿 #3533）。
//! - 表の DDL を積んだ後の CREATE は受理する（#4340）。権限・ポリシーの DDL の後・SCHEMA 配下などの未対応の形は `0A000`（受け皿 #3533）。
//!
//! `sql80_txn_object_ddl.rs` と同じ流儀。

use engine::catalog::{ColumnDef, ColumnType, TableSchema};
use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::recovery::required_op_id::OperationId;
use engine::result_limits::ResultLimits;
use engine::row_codec::Value;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::mode::SessionState;
use engine::sql::transaction::{SessionTransaction, TransactionStatus};
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::matview_jobs::drain_materialization_jobs;
use crate::temp_db;
use temp_db::{unique_db_path, CleanupGuard};

fn schema() -> TableSchema {
    TableSchema::new(
        "docs",
        vec![
            ColumnDef::new("embedding", ColumnType::Vector(2), false),
            ColumnDef::new("lang", ColumnType::Text, false),
            ColumnDef::new("body", ColumnType::Text, false),
        ],
    )
}

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn ddl_session() -> SessionState {
    let mut session = SessionState::default();
    session.allow_ddl();
    session
}

fn seed_row(storage: &Storage, tenant: &str, id: u64, body: &str) {
    engine::tenant::insert_typed_row(
        storage,
        "docs",
        &ctx(tenant),
        id,
        Visibility::Private,
        &[
            Value::Vector(vec![id as f32, 0.0]),
            Value::Text("ja".to_string()),
            Value::Text(body.to_string()),
        ],
        &OperationId::parse(&format!("seed-{id}")).expect("valid operation id"),
    )
    .expect("seed row");
}

/// alice の許可可視性違いの 2 文脈（Public+Private・Public のみ）を実体化対象に注入した core。各テナント
/// （alice・bob・carol）に private 行を 1 件置く（実体化は実行者が対象の全文脈を包含する場合に限る。#3629）。
fn new_core(label: &str) -> (EngineCore, CleanupGuard) {
    new_core_with(
        label,
        vec![
            ctx("alice"),
            PolicyContext::new("alice").expect("valid tenant"),
        ],
    )
}

/// 別テナントの文脈を含む注入集合の core（どの実行者でも `WITH DATA` の実体化は拒否される）。
fn new_cross_tenant_core(label: &str) -> (EngineCore, CleanupGuard) {
    new_core_with(label, vec![ctx("alice"), ctx("bob"), ctx("carol")])
}

fn new_core_with(label: &str, contexts: Vec<PolicyContext>) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(label);
    let storage = Storage::open(&path).expect("open storage");
    storage.create_table(&schema()).expect("create table");
    seed_row(&storage, "alice", 1, "a1");
    seed_row(&storage, "bob", 2, "b1");
    seed_row(&storage, "carol", 3, "c1");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider))
        .with_materialization_contexts(contexts);
    (core, CleanupGuard(path))
}

fn tx<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> Result<SqlOutcome, SqlSurfaceError> {
    core.execute_sql_in_txn(&ctx("alice"), session, txn, sql)
}

fn tx_ok<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> SqlOutcome {
    tx(core, session, txn, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"))
}

fn tx_code<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> &'static str {
    tx(core, session, txn, sql).expect_err(sql).wire_code()
}

/// `BEGIN` 済みの alice の Tx を返すためのまとめ（呼び出し側が `txn` を持つ）。
fn begin<'a>(core: &'a EngineCore, session: &mut SessionState, txn: &mut SessionTransaction<'a>) {
    assert_eq!(tx_ok(core, session, txn, "BEGIN"), SqlOutcome::Begin);
}

fn auto(core: &EngineCore, tenant: &str, sql: &str) -> Result<SqlOutcome, SqlSurfaceError> {
    let mut session = ddl_session();
    core.execute_sql_in_session(&ctx(tenant), &mut session, sql)
}

/// 成功を要求して実行する。`CREATE MATERIALIZED VIEW` の後は、commit 後に積まれた他文脈の実体化ジョブを
/// 流しきってから返す（Issue #3944。autocommit の同期範囲は実行者の文脈だけで、他文脈の実体は後続のジョブが書く。
/// Tx 側も #3945 から同じ境界で、比較は流しきった後の状態で行う）。
fn auto_ok(core: &EngineCore, tenant: &str, sql: &str) {
    auto(core, tenant, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    if sql.starts_with("CREATE MATERIALIZED VIEW") || sql.starts_with("REFRESH MATERIALIZED VIEW") {
        drain_materialization_jobs(core);
    }
}

fn auto_code(core: &EngineCore, tenant: &str, sql: &str) -> &'static str {
    auto(core, tenant, sql).expect_err(sql).wire_code()
}

/// テナント `tenant` から見た `sql` の `body` 列（先頭列）の文字列表現を整列して返す。
fn texts(core: &EngineCore, tenant: &str, sql: &str) -> Vec<String> {
    texts_with(core, &ctx(tenant), sql)
}

/// 文脈 `context` から見た `sql` の `body` 列（先頭列）の文字列表現を整列して返す。
fn texts_with(core: &EngineCore, context: &PolicyContext, sql: &str) -> Vec<String> {
    let mut session = SessionState::default();
    match core
        .execute_sql_in_session(context, &mut session, sql)
        .unwrap_or_else(|e| panic!("{sql}: {e:?}"))
    {
        SqlOutcome::Query(result) => {
            let mut v: Vec<String> = result
                .rows
                .iter()
                .map(|r| format!("{:?}", r.cells.first()))
                .collect();
            v.sort();
            v
        }
        other => panic!("expected Query for {sql}, got {other:?}"),
    }
}

/// 文脈 `context` から `sql` を読んだときのエラーの wire_code（読めたら panic）。
fn read_code_with(core: &EngineCore, context: &PolicyContext, sql: &str) -> &'static str {
    let mut session = SessionState::default();
    core.execute_sql_in_session(context, &mut session, sql)
        .expect_err(sql)
        .wire_code()
}

fn insert_sql(id: u64, body: &str) -> String {
    format!(
        "INSERT INTO docs (id, embedding, lang, body) VALUES ({id}, '[1.0, 0.0]', 'ja', '{body}') \
         USING OPERATION_ID 'op-txn-{id}'"
    )
}

const MV_BODY: &str = "CREATE MATERIALIZED VIEW mv AS SELECT body FROM docs";
const READ_MV: &str = "SELECT body FROM mv";

/// 受理: 作成して COMMIT すると、実行者の文脈は COMMIT の時点で実体化され、他文脈（Public のみの alice）は
/// COMMIT 後のジョブで実体化される（Issue #3945）。各文脈は自分が見える行だけを読む。
/// 対象外の他テナントは行も件数も得られず、固定の `55000` になる。
#[test]
fn create_commits_and_each_context_reads_only_its_own_rows() {
    let (core, _g) = new_core("s80-mv-create");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    match tx_ok(&core, &mut session, &mut txn, MV_BODY) {
        SqlOutcome::CreateMaterializedView(o) => {
            assert!(!o.skipped());
            // 応答の行数は実行者（alice）の文脈だけ。
            assert_eq!(o.own_rows(), Some(1));
        }
        other => panic!("unexpected {other:?}"),
    }
    assert_eq!(
        tx_ok(&core, &mut session, &mut txn, "COMMIT"),
        SqlOutcome::Commit
    );
    assert_eq!(texts(&core, "alice", READ_MV).len(), 1);
    // intentional: docs/design/matview-materialization-boundary.md
    // 3.6 の表（他文脈の初回待ちは固定文言の 55000。実体はジョブが書くまで無い）
    let public = PolicyContext::new("alice").expect("valid tenant");
    assert_eq!(
        read_code_with(&core, &public, READ_MV),
        "55000",
        "the other context is not evaluated in the transaction"
    );
    drain_materialization_jobs(&core);
    // Public のみの文脈には alice の private 行が出ない（行は 1 件の private のみ）。
    assert!(texts_with(&core, &public, READ_MV).is_empty());
    for tenant in ["bob", "carol"] {
        assert_eq!(auto_code(&core, tenant, READ_MV), "55000", "{tenant}");
    }
}

/// ROLLBACK では定義も実体も残らず、同名で作り直せる。
#[test]
fn create_rolls_back_without_a_trace() {
    let (core, _g) = new_core("s80-mv-create-rb");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, MV_BODY);
    assert_eq!(
        tx_ok(&core, &mut session, &mut txn, "ROLLBACK"),
        SqlOutcome::Rollback
    );
    assert_eq!(auto_code(&core, "alice", READ_MV), "42P01");
    auto_ok(&core, "alice", MV_BODY);
    assert_eq!(texts(&core, "alice", READ_MV).len(), 1);
}

/// `WITH NO DATA` は未実体化（読み取りは `55000`）。`IF NOT EXISTS` の既存は DDL の印を立てない no-op。
#[test]
fn create_with_no_data_and_if_not_exists() {
    let (core, _g) = new_core("s80-mv-nodata");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE MATERIALIZED VIEW mv AS SELECT body FROM docs WITH NO DATA",
    );
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(auto_code(&core, "alice", READ_MV), "55000");

    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    match tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE MATERIALIZED VIEW IF NOT EXISTS mv AS SELECT body FROM docs",
    ) {
        SqlOutcome::CreateMaterializedView(o) => assert!(o.skipped()),
        other => panic!("unexpected {other:?}"),
    }
    // no-op は DDL の印を立てないため、後続の読み取りが受理される。
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "SELECT body FROM docs LIMIT 5",
    );
    assert_eq!(
        tx_code(&core, &mut session, &mut txn, MV_BODY),
        "42P07",
        "a duplicate name without IF NOT EXISTS is rejected"
    );
    assert_eq!(txn.status(), TransactionStatus::Failed);
}

/// Tx 内の `REFRESH MATERIALIZED VIEW`（包含する構成。Issue #3703）。COMMIT で実行者の文脈の内容が入れ替わり、
/// ROLLBACK・`ROLLBACK TO` では旧実体・版が元のまま残る。他テナントの行は内容にも件数にも現れない。
#[test]
fn refresh_commits_and_rolls_back_in_a_transaction() {
    let (core, _g) = new_core("s80-mv-refresh");
    auto_ok(&core, "alice", MV_BODY);
    auto_ok(&core, "alice", "CREATE UNIQUE INDEX mv_u ON mv (body)");
    assert_eq!(texts(&core, "alice", READ_MV).len(), 1);

    // COMMIT: 同じ Tx の INSERT を REFRESH が読み、COMMIT で内容が入れ替わる。
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, &insert_sql(10, "a2"));
    match tx_ok(
        &core,
        &mut session,
        &mut txn,
        "REFRESH MATERIALIZED VIEW mv",
    ) {
        SqlOutcome::RefreshMaterializedView(o) => assert!(o.populated()),
        other => panic!("unexpected {other:?}"),
    }
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    drain_materialization_jobs(&core);
    assert_eq!(texts(&core, "alice", READ_MV).len(), 2);
    let public = PolicyContext::new("alice").expect("valid tenant");
    assert!(texts_with(&core, &public, READ_MV).is_empty());
    for tenant in ["bob", "carol"] {
        assert_eq!(auto_code(&core, tenant, READ_MV), "55000", "{tenant}");
    }

    // ROLLBACK: 旧実体のまま。
    let before = texts(&core, "alice", READ_MV);
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, &insert_sql(11, "a3"));
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "REFRESH MATERIALIZED VIEW mv",
    );
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    drain_materialization_jobs(&core);
    assert_eq!(texts(&core, "alice", READ_MV), before);

    // `ROLLBACK TO`: savepoint の後の REFRESH だけが取り消される。
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, &insert_sql(12, "a4"));
    tx_ok(&core, &mut session, &mut txn, "SAVEPOINT s1");
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "REFRESH MATERIALIZED VIEW mv",
    );
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO s1");
    assert_eq!(txn.status(), TransactionStatus::InTransaction);
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    drain_materialization_jobs(&core);
    assert_eq!(texts(&core, "alice", READ_MV), before);
    // 索引は残り、autocommit の CONCURRENTLY が通る。
    auto_ok(&core, "alice", "REFRESH MATERIALIZED VIEW CONCURRENTLY mv");
    assert_eq!(texts(&core, "alice", READ_MV).len(), 3);
}

/// Tx 内の `REFRESH ... WITH NO DATA` と `CONCURRENTLY`（Issue #3703）。前提の検査は autocommit と同じ固定文言。
#[test]
fn refresh_no_data_and_concurrently_in_a_transaction() {
    let (core, _g) = new_core("s80-mv-refresh-forms");
    auto_ok(&core, "alice", MV_BODY);
    // UNIQUE 索引が無い CONCURRENTLY は `55000` で Tx は復帰不可。何も変わらない。
    let before = texts(&core, "alice", READ_MV);
    assert_eq!(
        tx_once(&core, "REFRESH MATERIALIZED VIEW CONCURRENTLY mv").0,
        auto_code(&core, "alice", "REFRESH MATERIALIZED VIEW CONCURRENTLY mv")
    );
    assert_eq!(texts(&core, "alice", READ_MV), before);
    // 存在しない名前は `42P01`。
    assert_eq!(tx_once(&core, "REFRESH MATERIALIZED VIEW ghost").0, "42P01");

    auto_ok(&core, "alice", "CREATE UNIQUE INDEX mv_u ON mv (body)");
    assert_eq!(
        tx_once(&core, "REFRESH MATERIALIZED VIEW CONCURRENTLY mv").0,
        "ok"
    );

    // WITH NO DATA: COMMIT の後は全文脈で `55000`。
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    match tx_ok(
        &core,
        &mut session,
        &mut txn,
        "REFRESH MATERIALIZED VIEW mv WITH NO DATA",
    ) {
        SqlOutcome::RefreshMaterializedView(o) => assert!(!o.populated()),
        other => panic!("unexpected {other:?}"),
    }
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    drain_materialization_jobs(&core);
    assert_eq!(auto_code(&core, "alice", READ_MV), "55000");
    let public = PolicyContext::new("alice").expect("valid tenant");
    assert_eq!(read_code_with(&core, &public, READ_MV), "55000");
}

/// 同じ Tx で DDL を積んだ後・SCHEMA 配下の REFRESH は `0A000` のまま（writer を取る前。何も残さない）。
// tracked: #3533
#[test]
fn refresh_after_ddl_and_in_a_schema_stays_unsupported() {
    let (core, _g) = new_core("s80-mv-refresh-unsupported");
    auto_ok(&core, "alice", MV_BODY);
    auto_ok(&core, "alice", "CREATE SCHEMA app");
    auto_ok(&core, "alice", "CREATE TABLE app.t (note TEXT)");
    auto_ok(
        &core,
        "alice",
        "CREATE MATERIALIZED VIEW app.mv AS SELECT note FROM app.t",
    );
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE TABLE side (note TEXT)",
    );
    assert_eq!(
        tx_code(
            &core,
            &mut session,
            &mut txn,
            "REFRESH MATERIALIZED VIEW mv"
        ),
        "0A000"
    );
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    assert_eq!(
        tx_once(&core, "REFRESH MATERIALIZED VIEW app.mv").0,
        "0A000"
    );
}

/// Tx 内の `DROP MATERIALIZED VIEW`（Issue #3703）。COMMIT の後は全テナントで `42P01`、同名の作り直しで古い実体が
/// 出ない。ROLLBACK では定義・内容・索引が元のまま。`RESTRICT` は依存があれば `2BP01`、`CASCADE` は依存も消す。
#[test]
fn drop_commits_and_rolls_back_in_a_transaction() {
    let (core, _g) = new_core("s80-mv-drop");
    auto_ok(&core, "alice", MV_BODY);
    auto_ok(&core, "alice", "CREATE UNIQUE INDEX mv_u ON mv (body)");
    auto_ok(
        &core,
        "alice",
        "CREATE MATERIALIZED VIEW mv2 AS SELECT body FROM mv",
    );
    let before = texts(&core, "alice", READ_MV);
    assert_eq!(before.len(), 1);

    // RESTRICT: 依存があれば `2BP01`（Tx は復帰不可）。何も変わらない。
    assert_eq!(tx_once(&core, "DROP MATERIALIZED VIEW mv").0, "2BP01");
    assert_eq!(texts(&core, "alice", READ_MV), before);

    // ROLLBACK / `ROLLBACK TO`: 定義・内容・索引が元のまま。
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    match tx_ok(
        &core,
        &mut session,
        &mut txn,
        "DROP MATERIALIZED VIEW mv CASCADE",
    ) {
        SqlOutcome::DropMaterializedView(o) => {
            assert!(!o.skipped());
            assert_eq!(o.cascaded().len(), 1);
        }
        other => panic!("unexpected {other:?}"),
    }
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    drain_materialization_jobs(&core);
    assert_eq!(texts(&core, "alice", READ_MV), before);
    assert_eq!(texts(&core, "alice", "SELECT body FROM mv2"), before);
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "SAVEPOINT s1");
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "DROP MATERIALIZED VIEW mv, mv2",
    );
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO s1");
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(texts(&core, "alice", READ_MV), before);
    auto_ok(&core, "alice", "REFRESH MATERIALIZED VIEW CONCURRENTLY mv");

    // COMMIT: 全テナントで `42P01`。同名の作り直しは新しい内容だけ。
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "DROP MATERIALIZED VIEW mv CASCADE",
    );
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    drain_materialization_jobs(&core);
    for tenant in ["alice", "bob", "carol"] {
        assert_eq!(auto_code(&core, tenant, READ_MV), "42P01", "{tenant}");
        assert_eq!(
            auto_code(&core, tenant, "SELECT body FROM mv2"),
            "42P01",
            "{tenant}"
        );
    }
    auto_ok(&core, "alice", MV_BODY);
    assert_eq!(texts(&core, "alice", READ_MV), before);
    // 旧索引は引き継がれない（同名の索引を作り直せる）。
    auto_ok(&core, "alice", "CREATE UNIQUE INDEX mv_u ON mv (body)");
}

/// `DROP MATERIALIZED VIEW IF EXISTS`・存在しない名前・種別違い（Issue #3703）。同じ Tx で DDL を積んだ後は `0A000`。
// tracked: #3533
#[test]
fn drop_forms_in_a_transaction() {
    let (core, _g) = new_core("s80-mv-drop-forms");
    auto_ok(&core, "alice", MV_BODY);
    match tx_once_outcome(&core, "DROP MATERIALIZED VIEW IF EXISTS ghost") {
        Some(SqlOutcome::DropMaterializedView(o)) => assert!(o.skipped()),
        other => panic!("unexpected {other:?}"),
    }
    assert_eq!(tx_once(&core, "DROP MATERIALIZED VIEW ghost").0, "42P01");
    assert_eq!(tx_once(&core, "DROP MATERIALIZED VIEW docs").0, "42809");

    // 同じ Tx で DDL を積んだ後の DROP は `0A000` のまま（許可リストの外。受け皿 #3533）。
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE MATERIALIZED VIEW mv_new AS SELECT body FROM docs",
    );
    assert_eq!(
        tx_code(
            &core,
            &mut session,
            &mut txn,
            "DROP MATERIALIZED VIEW mv_new"
        ),
        "0A000"
    );
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    assert_eq!(
        auto_code(&core, "alice", "SELECT body FROM mv_new"),
        "42P01"
    );
}

/// 実行者が注入された全文脈を包含しない構成（alice・bob・carol）では、Tx 内の REFRESH・DROP の全形が名前の有無に
/// よらず同じ固定文言の `42501` で拒否され、writer を取らず、何も変えない（Issue #3703。P0）。
#[test]
fn refresh_and_drop_are_rejected_without_inclusion() {
    let statements = [
        "REFRESH MATERIALIZED VIEW mv",
        "REFRESH MATERIALIZED VIEW CONCURRENTLY mv",
        "REFRESH MATERIALIZED VIEW mv WITH NO DATA",
        "REFRESH MATERIALIZED VIEW ghost",
        "DROP MATERIALIZED VIEW mv",
        "DROP MATERIALIZED VIEW IF EXISTS mv",
        "DROP MATERIALIZED VIEW mv CASCADE",
        "DROP MATERIALIZED VIEW ghost",
        "DROP MATERIALIZED VIEW IF EXISTS ghost",
    ];
    let (core, _g) = new_cross_tenant_core("s80-mv-rd-ex");
    auto_ok(&core, "alice", MV_BODY);
    let before = texts(&core, "alice", READ_MV);
    let mut messages = Vec::new();
    for sql in statements {
        let (code, message) = tx_once(&core, sql);
        assert_eq!(code, "42501", "{sql}");
        messages.push(message);
    }
    assert!(messages.windows(2).all(|w| w[0] == w[1]), "{messages:?}");
    assert_eq!(texts(&core, "alice", READ_MV), before);
    // 明示 Tx でも writer を取らない（別セッションの書き込みが通る）。
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    assert_eq!(
        tx_code(&core, &mut session, &mut txn, "DROP MATERIALIZED VIEW mv"),
        "42501"
    );
    auto_ok(&core, "alice", &insert_sql(20, "free"));
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
}

/// 包含しない構成では、matview を含む SCHEMA の Tx 内 `DROP SCHEMA ... CASCADE` も固定の `42501` で拒否され、
/// 何も消えない（Issue #3703。P0）。matview を含まない SCHEMA は受理される。
#[test]
fn drop_schema_cascade_reaching_a_matview_is_rejected_without_inclusion() {
    let (core, _g) = new_cross_tenant_core("s80-mv-schema-ex");
    auto_ok(
        &core,
        "alice",
        "CREATE SCHEMA app CREATE TABLE t1 (id BIGINT PRIMARY KEY)",
    );
    auto_ok(
        &core,
        "alice",
        "CREATE SCHEMA plain CREATE TABLE t2 (id BIGINT PRIMARY KEY)",
    );
    auto_ok(
        &core,
        "alice",
        "CREATE MATERIALIZED VIEW app.mv AS SELECT id FROM app.t1 WITH NO DATA",
    );
    let (code, _) = tx_once(&core, "DROP SCHEMA app CASCADE");
    assert_eq!(code, "42501");
    auto_ok(&core, "alice", "SELECT id FROM app.t1");
    assert_eq!(tx_once(&core, "DROP SCHEMA plain CASCADE").0, "ok");
}

/// `ROLLBACK TO` は savepoint の後の CREATE を取り消す。
#[test]
fn rollback_to_undoes_a_create() {
    let (core, _g) = new_core("s80-mv-savepoint");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "SAVEPOINT s1");
    tx_ok(&core, &mut session, &mut txn, MV_BODY);
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO s1");
    assert_eq!(txn.status(), TransactionStatus::InTransaction);
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(auto_code(&core, "alice", READ_MV), "42P01");
    // 失敗した CREATE（既存名）から `ROLLBACK TO` で復帰できる。
    auto_ok(&core, "alice", MV_BODY);
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "SAVEPOINT s2");
    assert_eq!(tx_code(&core, &mut session, &mut txn, MV_BODY), "42P07");
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO s2");
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
}

/// 判定順: 権限の無い主体には対象の有無を問わず `42501` だけが返る。READ ONLY の Tx は `25006`。
#[test]
fn gate_order_and_read_only() {
    let (core, _g) = new_core("s80-mv-gate");
    auto_ok(&core, "alice", MV_BODY);
    for sql in [
        MV_BODY,
        "CREATE MATERIALIZED VIEW fresh AS SELECT body FROM docs",
    ] {
        let mut session = SessionState::default();
        let mut txn = core.new_session_transaction();
        begin(&core, &mut session, &mut txn);
        assert_eq!(
            tx_code(&core, &mut session, &mut txn, sql),
            "42501",
            "{sql}"
        );
    }
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut session, &mut txn, "BEGIN READ ONLY");
    assert_eq!(
        tx_code(
            &core,
            &mut session,
            &mut txn,
            "CREATE MATERIALIZED VIEW fresh AS SELECT body FROM docs"
        ),
        "25006"
    );
    assert_eq!(auto_code(&core, "alice", "SELECT body FROM fresh"), "42P01");
}

/// 未対応の形は `0A000` で fail-closed になり、何も残さない（受け皿は #3533）。表の DDL・先行する CREATE の後は
/// Issue #4340 で受理する。
// tracked: #3533
#[test]
fn unsupported_shapes_are_rejected_without_a_trace() {
    let (core, _g) = new_core("s80-mv-unsupported");
    let mut session = ddl_session();

    // 表の DDL を積んだ後の CREATE は受理する（Issue #4340。束縛・評価とも write txn を読む）。
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE TABLE side (note TEXT)",
    );
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE MATERIALIZED VIEW mv_late AS SELECT body FROM docs",
    );
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    assert_eq!(
        auto_code(&core, "alice", "SELECT body FROM mv_late"),
        "42P01"
    );
    // 権限・ポリシーの DDL を積んだ後は閉じたまま（受け皿は #3533）。
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE POLICY p_all ON docs USING (true)",
    );
    assert_eq!(
        tx_code(
            &core,
            &mut session,
            &mut txn,
            "CREATE MATERIALIZED VIEW mv_late AS SELECT body FROM docs"
        ),
        "0A000"
    );
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    // 同じ Tx で 2 つ目の CREATE も受理する。
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE MATERIALIZED VIEW mv_new AS SELECT body FROM docs WITH NO DATA",
    );
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE MATERIALIZED VIEW mv_new2 AS SELECT body FROM docs WITH NO DATA",
    );
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    assert_eq!(
        auto_code(&core, "alice", "SELECT body FROM mv_new"),
        "42P01"
    );
    assert_eq!(
        auto_code(&core, "alice", "SELECT body FROM mv_new2"),
        "42P01"
    );

    // SCHEMA 配下のマテビュー。
    // SCHEMA 配下のマテビューは #3699 の対象外（受け皿は #3533 の F5）。
    core.execute_sql_in_session(&ctx("alice"), &mut session, "CREATE SCHEMA app")
        .expect("create schema");
    core.execute_sql_in_session(
        &ctx("alice"),
        &mut session,
        "CREATE TABLE app.t (note TEXT)",
    )
    .expect("create schema table");
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    assert_eq!(
        tx_code(
            &core,
            &mut session,
            &mut txn,
            "CREATE MATERIALIZED VIEW app.mv AS SELECT note FROM app.t"
        ),
        "0A000"
    );
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
}

/// 新しい Tx で `sql` を 1 文だけ実行して ROLLBACK し、`(SQLSTATE（成功は "ok"）, エラーの全文言)` を返す。
fn tx_once(core: &EngineCore, sql: &str) -> (&'static str, String) {
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(core, &mut session, &mut txn);
    let result = tx(core, &mut session, &mut txn, sql);
    tx_ok(core, &mut session, &mut txn, "ROLLBACK");
    match result {
        Ok(_) => ("ok", String::new()),
        Err(e) => (e.wire_code(), format!("{e} {}", e.client_message())),
    }
}

/// 新しい Tx で `sql` を 1 文だけ実行して ROLLBACK し、成功ならその応答を返す。
fn tx_once_outcome(core: &EngineCore, sql: &str) -> Option<SqlOutcome> {
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(core, &mut session, &mut txn);
    let result = tx(core, &mut session, &mut txn, sql).ok();
    tx_ok(core, &mut session, &mut txn, "ROLLBACK");
    result
}

/// Tx 内の CREATE の全形（`WITH DATA`・`WITH NO DATA`・`IF NOT EXISTS`・別名・存在する名前・しない名前）。
const TX_CREATE_STATEMENTS: [&str; 6] = [
    "CREATE MATERIALIZED VIEW mv_new AS SELECT body FROM docs",
    "CREATE MATERIALIZED VIEW mv_new AS SELECT body FROM docs WITH NO DATA",
    "CREATE MATERIALIZED VIEW mv_new (b) AS SELECT body FROM docs WITH DATA",
    "CREATE MATERIALIZED VIEW mv AS SELECT body FROM docs",
    "CREATE MATERIALIZED VIEW IF NOT EXISTS mv AS SELECT body FROM docs",
    "CREATE MATERIALIZED VIEW IF NOT EXISTS mv_new AS SELECT body FROM docs",
];

/// 実行者が注入された全文脈を包含する構成では、Tx 内の CREATE の全形が通常どおり受理される（既存名は
/// `42P07`）。包含しない構成では、全形が名前の有無によらず同じ固定文言の `42501` で拒否され、何も変わらない
/// （#3629）。拒否は `WITH NO DATA`・`IF NOT EXISTS` の no-op・存在する名前を含めて、明示 Tx の writer の取得より前。
#[test]
fn every_create_form_in_a_transaction_is_accepted_or_rejected_by_inclusion() {
    let expected_inclusive = ["ok", "ok", "ok", "42P07", "ok", "ok"];
    let (inclusive, _g1) = new_core("s80-mv-matrix-in");
    auto_ok(&inclusive, "alice", MV_BODY);
    for (sql, expected) in TX_CREATE_STATEMENTS.iter().zip(expected_inclusive) {
        assert_eq!(tx_once(&inclusive, sql).0, expected, "inclusive: {sql}");
    }

    let (exclusive, _g2) = new_cross_tenant_core("s80-mv-matrix-ex");
    auto_ok(&exclusive, "alice", MV_BODY);
    let mut messages = Vec::new();
    for sql in TX_CREATE_STATEMENTS {
        let (code, message) = tx_once(&exclusive, sql);
        assert_eq!(code, "42501", "exclusive: {sql}");
        for word in ["bob", "carol", "mv"] {
            assert!(!message.contains(word), "{sql}: {message}");
        }
        messages.push(message);
    }
    // 名前の有無（存在する・しない）・WITH DATA／NO DATA・IF NOT EXISTS で応答が変わらない。
    assert!(messages.windows(2).all(|w| w[0] == w[1]), "{messages:?}");
    // 何も変わっていない。
    assert_eq!(texts(&exclusive, "alice", READ_MV).len(), 1);
    assert_eq!(
        auto_code(&exclusive, "alice", "SELECT body FROM mv_new"),
        "42P01"
    );
    // 他テナントの行数（上限超過）を変えても応答は同一（成否が他テナントの量に依存しない）。
    let (limited, _g3) = new_cross_tenant_core("s80-mv-matrix-limit");
    let limited = limited.with_result_limits(ResultLimits::new(1));
    let mut session = ddl_session();
    limited
        .execute_sql_in_session(&ctx("bob"), &mut session, &insert_sql(30, "b2"))
        .expect("bob insert");
    assert_eq!(tx_once(&limited, TX_CREATE_STATEMENTS[0]).1, messages[0]);
}

/// autocommit は別テナントの文脈を含む注入集合でも main と同じく成功し、文脈ごとの実体を作る
/// （#3629 の拒否は Tx 内だけ。autocommit は分離した実行境界のまま）。
#[test]
fn autocommit_with_cross_tenant_contexts_is_unchanged() {
    let (core, _g) = new_cross_tenant_core("s80-mv-auto-cross");
    auto_ok(&core, "alice", MV_BODY);
    for tenant in ["alice", "bob", "carol"] {
        assert_eq!(texts(&core, tenant, READ_MV).len(), 1, "{tenant}");
    }
    assert_ne!(texts(&core, "alice", READ_MV), texts(&core, "bob", READ_MV));
    auto_ok(&core, "alice", "REFRESH MATERIALIZED VIEW mv");
    auto_ok(&core, "alice", "DROP MATERIALIZED VIEW mv");
}

/// autocommit で `sql` を実行し、結果と確認回数（`fire_after` 回通過した後の確認で期限切れにする。
/// `u32::MAX` なら発火せず数えるだけ）を返す。
fn autocommit_with_probe(
    core: &EngineCore,
    sql: &str,
    fire_after: u32,
) -> (Result<SqlOutcome, SqlSurfaceError>, u32) {
    let mut session = ddl_session();
    let _probe = engine::interrupt::install_fire_after_checks(fire_after);
    let result = core.execute_sql_in_session(&ctx("alice"), &mut session, sql);
    (result, engine::interrupt::checks_seen())
}

/// autocommit の CREATE は、作成者以外の文脈の本文を実行者の文の中で評価しない（Issue #3944。設計記録 3.1）。
/// 他テナントの負荷が実行者の応答・確認回数に表れないことの固定。作成者（alice）だけの実行の確認回数と、
/// 別テナントを含む構成の確認回数は等しい（以前は他文脈の評価ぶんだけ多かった。主張を強めている）。
/// 実行者の文の確認回数の途中で期限切れにしても、他文脈には評価が無いので発火せず成功し、他文脈はジョブの完了まで
/// 初回待ちの `55000`、ジョブは `interrupt::suppressed` なので実行者のプローブの影響を受けず完了後は自分の行を読む。
#[test]
fn autocommit_create_does_not_evaluate_other_contexts_in_the_executors_statement() {
    let (single, _g1) = new_core_with("s80-mv-auto-exp-single", vec![ctx("alice")]);
    let (result, own_checks) = autocommit_with_probe(&single, MV_BODY, u32::MAX);
    result.unwrap_or_else(|e| panic!("{e:?}"));
    assert!(own_checks >= 1, "the evaluation passes no check point");

    let (cross, _g2) = new_cross_tenant_core("s80-mv-auto-exp-cal");
    let (result, all_checks) = autocommit_with_probe(&cross, MV_BODY, u32::MAX);
    result.unwrap_or_else(|e| panic!("{e:?}"));
    assert_eq!(
        all_checks, own_checks,
        "other contexts pass check points in the executor's statement"
    );

    let (cross, _g3) = new_cross_tenant_core("s80-mv-auto-exp-cancel");
    let (result, _) = autocommit_with_probe(&cross, MV_BODY, own_checks);
    result.unwrap_or_else(|e| panic!("no other context is evaluated in the statement: {e:?}"));
    assert_eq!(texts(&cross, "alice", READ_MV).len(), 1);
    // intentional: docs/design/matview-materialization-boundary.md
    // 3.6 の表（初回待ちは固定文言の 55000）
    for tenant in ["bob", "carol"] {
        assert_eq!(auto_code(&cross, tenant, READ_MV), "55000", "{tenant}");
    }
    drain_materialization_jobs(&cross);
    for tenant in ["bob", "carol"] {
        assert_eq!(texts(&cross, tenant, READ_MV).len(), 1, "{tenant}");
    }
}

/// `sql` を確認回数 `fire_after` の後で期限切れにする Tx 内で実行し、応答の SQLSTATE（成功なら `ok`）を返す。
/// 失敗した Tx は復帰不可で、最後に ROLLBACK する（痕跡が残らないことは呼び出し側が確かめる）。
fn tx_expiring_after(core: &EngineCore, sql: &str, fire_after: u32) -> &'static str {
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(core, &mut session, &mut txn);
    let code = {
        let _probe = engine::interrupt::install_fire_after_checks(fire_after);
        tx(core, &mut session, &mut txn, sql)
            .map(|_| "ok")
            .unwrap_or_else(|e| e.wire_code())
    };
    if code != "ok" {
        assert_eq!(txn.status(), TransactionStatus::Failed, "{sql}");
    }
    tx_ok(core, &mut session, &mut txn, "ROLLBACK");
    code
}

/// Tx 内の CREATE は、期限切れ（`57014`）で成功へ進まず、Tx は復帰不可になって痕跡を残さない（`WITH NO DATA`・
/// `IF NOT EXISTS` の no-op を含む。SQL-71 のポインタ）。プローブは最初の確認で発火させる。
#[test]
fn expiry_inside_a_create_transaction_never_succeeds_and_leaves_no_trace() {
    let (core, _g) = new_core("s80-mv-expiry");
    auto_ok(&core, "alice", MV_BODY);
    let before = texts(&core, "alice", READ_MV);
    for sql in [
        "CREATE MATERIALIZED VIEW mv_x AS SELECT body FROM docs",
        "CREATE MATERIALIZED VIEW mv_x AS SELECT body FROM docs WITH NO DATA",
    ] {
        assert_eq!(tx_expiring_after(&core, sql, 0), "57014", "{sql}");
        assert_eq!(auto_code(&core, "alice", "SELECT body FROM mv_x"), "42P01");
    }
    assert_eq!(
        tx_expiring_after(
            &core,
            "CREATE MATERIALIZED VIEW IF NOT EXISTS mv AS SELECT body FROM docs",
            0
        ),
        "57014"
    );
    assert_eq!(texts(&core, "alice", READ_MV), before);
}

/// DDL を積んだ後の確定済みの matview の読み取りは受理される（matview の葉は write txn 上の実体を読み手の文脈で読む。#3769）。
#[test]
fn matview_read_after_ddl_in_a_transaction_follows_the_post_ddl_rules() {
    let (core, _g) = new_core("s80-mv-read-after-ddl");
    auto_ok(&core, "alice", MV_BODY);
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE TABLE side (note TEXT)",
    );
    let code = tx(&core, &mut session, &mut txn, "SELECT body FROM mv")
        .map(|_| "ok")
        .unwrap_or_else(|e| e.wire_code());
    assert_eq!(
        code, "ok",
        "a matview read after DDL in the same transaction is accepted (check_view_read_shape)"
    );
}

/// 実行者の許可可視性が対象の文脈より狭いなら、同一テナントでも Tx 内で拒否される（#3629）。
#[test]
fn executor_narrower_than_a_target_context_is_rejected_inside_a_transaction() {
    let (core, _g) = new_core("s80-mv-narrow");
    let narrow = PolicyContext::new("alice").expect("valid tenant");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    core.execute_sql_in_txn(&narrow, &mut session, &mut txn, "BEGIN")
        .expect("begin");
    let e = core
        .execute_sql_in_txn(&narrow, &mut session, &mut txn, MV_BODY)
        .expect_err("narrower executor must be rejected");
    assert_eq!(e.wire_code(), "42501");
    core.execute_sql_in_txn(&narrow, &mut session, &mut txn, "ROLLBACK")
        .expect("rollback");
    assert_eq!(auto_code(&core, "alice", READ_MV), "42P01");
}

/// 期限切れを確認点ごとに順に起こす（`fire_after` を 0 から増やし、全確認点を回す）。どの確認点でも `57014` で
/// 失敗し、定義も実体も確定しない（呼び出し側の `settled` が痕跡の無さを確かめる）。最初に成功する回数（= その文が
/// 通る確認点の数）を返す。実行者の文脈の評価中と、最後のカタログ変更後の最終確認点も、ここで回る（他文脈は評価しない）。
fn expire_at_every_check_point(core: &EngineCore, sql: &str, settled: impl Fn()) -> u32 {
    for fire_after in 0..200 {
        let code = tx_expiring_after(core, sql, fire_after);
        if code == "ok" {
            settled();
            return fire_after;
        }
        assert_eq!(code, "57014", "{sql}: fire_after={fire_after}");
        settled();
    }
    panic!("{sql}: the statement never passed every check point");
}

/// 名前の存在確認は writer 取得後の確定済みスナップショットの点引きで行うため、先行する文が write txn に
/// 何も積んでいない（何もしない DDL の no-op・savepoint で巻き戻した DDL・失敗した CREATE から戻った後）ときだけ
/// 受理される。DDL を積んだ後の CREATE は write txn 上で名前を確認する（Issue #4340。既存の名前は `42P07`）。最終的な衝突判定は
/// write txn 上（`begin_streamed_create_in_txn`）。
#[test]
fn snapshot_name_check_agrees_with_the_write_txn_for_prior_statements() {
    let (core, _g) = new_core("s80-mv-snapshot-check");
    let mut session = ddl_session();
    // 何もしない DDL（`IF NOT EXISTS` の no-op）を 2 回挟んでも、DDL の印は立たず CREATE が通る。
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    for _ in 0..2 {
        tx_ok(
            &core,
            &mut session,
            &mut txn,
            "CREATE TABLE IF NOT EXISTS docs (id BIGINT PRIMARY KEY, body TEXT)",
        );
    }
    match tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE MATERIALIZED VIEW IF NOT EXISTS docs AS SELECT body FROM docs",
    ) {
        SqlOutcome::CreateMaterializedView(o) => assert!(o.skipped()),
        other => panic!("unexpected {other:?}"),
    }
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE MATERIALIZED VIEW mv_n AS SELECT body FROM docs",
    );
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(texts(&core, "alice", "SELECT body FROM mv_n").len(), 1);

    // savepoint で巻き戻した DDL の名前は、巻き戻し後の CREATE が使える。
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "SAVEPOINT s");
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE TABLE side (note TEXT)",
    );
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO s");
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE MATERIALIZED VIEW side AS SELECT body FROM docs",
    );
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(texts(&core, "alice", "SELECT body FROM side").len(), 1);

    // 同じ Tx で DDL を積んだ後は、同じ名前の CREATE は write txn 上の確認で `42P07`（オラクルと同じ）。
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE TABLE side2 (note TEXT)",
    );
    assert_eq!(
        tx_code(
            &core,
            &mut session,
            &mut txn,
            "CREATE MATERIALIZED VIEW side2 AS SELECT body FROM docs"
        ),
        "42P07"
    );
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");

    // 失敗した CREATE（既存名）から `ROLLBACK TO` で戻った後は、`IF NOT EXISTS` が skip で成功する。
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "SAVEPOINT s2");
    assert_eq!(
        tx_code(
            &core,
            &mut session,
            &mut txn,
            "CREATE MATERIALIZED VIEW mv_n AS SELECT body FROM docs"
        ),
        "42P07"
    );
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO s2");
    match tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE MATERIALIZED VIEW IF NOT EXISTS mv_n AS SELECT body FROM docs",
    ) {
        SqlOutcome::CreateMaterializedView(o) => assert!(o.skipped()),
        other => panic!("unexpected {other:?}"),
    }
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
}

/// 確認回数の単調性（`fire_after` が総確認数以上なら成功する）を使い、総確認数を二分探索で求める。行数が多く
/// 確認点が増えた場合でも全点を回さずに済む。
fn total_check_points(core: &EngineCore, sql: &str) -> u32 {
    let (mut lo, mut hi) = (0u32, 1_000_000u32);
    assert_eq!(tx_expiring_after(core, sql, hi), "ok", "{sql}");
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if tx_expiring_after(core, sql, mid) == "ok" {
            hi = mid;
        } else {
            lo = mid + 1;
        }
    }
    lo
}

/// 行数が間引き間隔（`CHECK_STRIDE` = 1024）を超えても、Tx 内の CREATE の符号化・一意性検査・挿入の各行ループで
/// 期限切れが検出される（確認が行数に比例して増え、どの確認点で切れても `57014` で定義・実体が確定しない）。
/// 確認は実行者の文脈の評価だけに掛かる（他文脈は同期で評価せず、その期限切れが実行者へ伝わる経路は無い。Issue #3945）。
#[test]
fn expiry_inside_the_row_loops_of_a_create_is_detected_and_propagated() {
    let (core, _g) = new_core("s80-mv-expiry-rows");
    // alice の可視行を 1100 行にする（1 文の複数行 INSERT）。
    let values: Vec<String> = (10..1110)
        .map(|id| format!("({id}, '[1.0, 0.0]', 'ja', 'r{id}')"))
        .collect();
    auto_ok(
        &core,
        "alice",
        &format!(
            "INSERT INTO docs (id, embedding, lang, body) VALUES {} USING OPERATION_ID 'op-bulk-expiry'",
            values.join(", ")
        ),
    );
    let sql = "CREATE MATERIALIZED VIEW mv_rows AS SELECT body FROM docs";
    let total = total_check_points(&core, sql);
    // 行ごとの確認（走査・変換・符号化・一意性検査・挿入）が足されているため、確認数は 1 行あたり 4 を超える
    // （Issue #3945 で他文脈の走査の確認が無くなり、旧実測の 5 から 4 になった）。
    assert!(total > 4 * 1100, "total check points: {total}");
    let absent = || {
        assert_eq!(
            auto_code(&core, "alice", "SELECT body FROM mv_rows"),
            "42P01"
        )
    };
    for fire_after in [
        0,
        1,
        2,
        total / 4,
        total / 2,
        total - 3,
        total - 2,
        total - 1,
    ] {
        assert_eq!(
            tx_expiring_after(&core, sql, fire_after),
            "57014",
            "fire_after={fire_after} of {total}"
        );
        absent();
    }
    assert_eq!(tx_expiring_after(&core, sql, total), "ok");
}

/// 実行者の文脈の評価中・最後のカタログ変更後の最終確認点を含む全確認点で、Tx 内の CREATE は期限切れで
/// 失敗し（`57014`）、定義と実体が確定しない。`WITH DATA` は実行者の文脈の本文を評価するため、
/// 通る確認点の数が `WITH NO DATA` より多い（他文脈は評価しない。Issue #3945）。
#[test]
fn expiry_at_every_check_point_of_a_create_leaves_no_definition_or_entity() {
    let (core, _g) = new_core("s80-mv-expiry-all");
    auto_ok(&core, "alice", MV_BODY);
    let before = texts(&core, "alice", READ_MV);
    let absent = || assert_eq!(auto_code(&core, "alice", "SELECT body FROM mv_x"), "42P01");
    let with_data = expire_at_every_check_point(
        &core,
        "CREATE MATERIALIZED VIEW mv_x AS SELECT body FROM docs",
        absent,
    );
    let no_data = expire_at_every_check_point(
        &core,
        "CREATE MATERIALIZED VIEW mv_x AS SELECT body FROM docs WITH NO DATA",
        absent,
    );
    assert!(with_data > no_data, "{with_data} vs {no_data}");
    assert!(no_data >= 1, "the final check point must exist");
    expire_at_every_check_point(
        &core,
        "CREATE MATERIALIZED VIEW IF NOT EXISTS mv AS SELECT body FROM docs",
        || assert_eq!(texts(&core, "alice", READ_MV), before),
    );
}

/// 別の Tx が writer を保持している間も、包含しない構成の Tx 内の CREATE は、writer の待ち（`55P03`）より先に
/// 固定の `42501` で拒否される（明示 Tx では認可は writer の取得より前。#3629）。対照として、包含する構成では同じ状況が
/// `55P03` になる（writer が実際に保持されている）ことが、順序の証拠になる。時間は計測しない。
#[test]
fn rejection_precedes_the_writer_wait_when_another_transaction_holds_the_writer() {
    let build = |label: &str, contexts: Vec<PolicyContext>| {
        let path = unique_db_path(label);
        let storage = Storage::open(&path)
            .expect("open storage")
            .with_write_lock_wait(std::time::Duration::from_millis(50));
        storage.create_table(&schema()).expect("create table");
        seed_row(&storage, "alice", 1, "a1");
        let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider))
            .with_materialization_contexts(contexts);
        (core, CleanupGuard(path))
    };
    let (exclusive, _g1) = build("s80-mv-writer-ex", vec![ctx("alice"), ctx("bob")]);
    let (inclusive, _g2) = build("s80-mv-writer-in", vec![ctx("alice")]);
    for (label, core, expected) in [
        ("exclusive", &exclusive, "42501"),
        ("inclusive", &inclusive, "55P03"),
    ] {
        // 保持者: 最初の書き込み文で writer を取得したままの Tx。
        let mut holder_session = ddl_session();
        let mut holder = core.new_session_transaction();
        begin(core, &mut holder_session, &mut holder);
        tx_ok(
            core,
            &mut holder_session,
            &mut holder,
            &insert_sql(50, "held"),
        );

        let mut session = ddl_session();
        let mut txn = core.new_session_transaction();
        begin(core, &mut session, &mut txn);
        let code = tx_code(core, &mut session, &mut txn, MV_BODY);
        assert_eq!(code, expected, "{label}");
        tx_ok(core, &mut session, &mut txn, "ROLLBACK");
        tx_ok(core, &mut holder_session, &mut holder, "ROLLBACK");
    }
}

/// 注入された文脈の数が上限（`MAX_MATVIEW_CONTEXTS`）を超える構成でも、包含しない実行者の Tx 内の CREATE は
/// 全形で、上限の `54000` ではなく固定の `42501` を返す（包含の判定を上限検査より先に行う。#3629）。autocommit
/// は main のまま（`WITH DATA` は上限の `54000`）。
#[test]
fn inclusion_is_checked_before_the_context_count_limit_inside_a_transaction() {
    let mut contexts = vec![ctx("alice")];
    for i in 0..10_000 {
        contexts.push(ctx(&format!("t{i}")));
    }
    let (core, _g) = new_core_with("s80-mv-ctx-limit", contexts);
    for sql in TX_CREATE_STATEMENTS {
        assert_eq!(tx_once(&core, sql).0, "42501", "{sql}");
    }
    assert_eq!(auto_code(&core, "alice", MV_BODY), "54000");
}

/// 同じ Tx で作った matview への `CREATE [UNIQUE] INDEX` は、確定済みの matview への索引（main で受理済み）と
/// 同じく write txn 上で解決され、正しく働く。作成者は注入された全文脈を包含している（認可済み）ため、走査する
/// 実体は包含される文脈のものだけで、別テナントの実体の走査は起きない。COMMIT 後の `REFRESH CONCURRENTLY`・
/// UNIQUE 違反の判定（`23505`）・ROLLBACK／`ROLLBACK TO` で索引が残らないことを固定する。
#[test]
fn index_on_a_matview_created_in_the_same_transaction_works() {
    let (core, _g) = new_core("s80-mv-same-tx-index");
    let mut session = ddl_session();

    // COMMIT で定義・実体・索引が確定し、REFRESH CONCURRENTLY の前提（適格な UNIQUE 索引）を満たす。
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, MV_BODY);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE UNIQUE INDEX mv_body ON mv (body)",
    );
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE INDEX mv_body2 ON mv (body)",
    );
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    auto_ok(&core, "alice", "REFRESH MATERIALIZED VIEW CONCURRENTLY mv");
    assert_eq!(texts(&core, "alice", READ_MV).len(), 1);
    // 索引宣言は確定している（同名は 42P07）。DROP INDEX で外せる。
    assert_eq!(
        auto_code(&core, "alice", "CREATE INDEX mv_body2 ON mv (body)"),
        "42P07"
    );
    auto_ok(&core, "alice", "DROP INDEX mv_body2");

    // UNIQUE 違反: alice の可視行に body の重複があれば、同じ Tx で作った matview への一意索引は 23505。
    auto_ok(&core, "alice", &insert_sql(10, "a1"));
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE MATERIALIZED VIEW mv_dup AS SELECT body FROM docs",
    );
    let (code, message) = {
        let result = tx(
            &core,
            &mut session,
            &mut txn,
            "CREATE UNIQUE INDEX mv_dup_u ON mv_dup (body)",
        );
        let e = result.expect_err("duplicate in the entity");
        (e.wire_code(), format!("{e} {}", e.client_message()))
    };
    assert_eq!(code, "23505");
    assert!(
        !message.contains("bob") && !message.contains("a1"),
        "{message}"
    );
    assert_eq!(txn.status(), TransactionStatus::Failed);
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    // ROLLBACK で定義・実体・索引宣言のどれも残らない（同名で作り直せ、索引名も再利用できる）。
    assert_eq!(
        auto_code(&core, "alice", "SELECT body FROM mv_dup"),
        "42P01"
    );
    auto_ok(
        &core,
        "alice",
        "CREATE MATERIALIZED VIEW mv_dup AS SELECT body FROM docs",
    );
    auto_ok(&core, "alice", "CREATE INDEX mv_dup_u ON mv_dup (body)");
    auto_ok(&core, "alice", "DROP MATERIALIZED VIEW mv_dup");

    // ROLLBACK TO: 索引だけが取り消され、savepoint より前の CREATE は残る。
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE MATERIALIZED VIEW mv_sp AS SELECT body FROM docs",
    );
    tx_ok(&core, &mut session, &mut txn, "SAVEPOINT s1");
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE INDEX mv_sp_i ON mv_sp (body)",
    );
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO s1");
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE INDEX mv_sp_i ON mv_sp (body)",
    );
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(texts(&core, "alice", "SELECT body FROM mv_sp").len(), 2);
    assert_eq!(
        auto_code(&core, "alice", "CREATE INDEX mv_sp_i ON mv_sp (body)"),
        "42P07"
    );
}

/// CREATE MATERIALIZED VIEW の後に同じ Tx で許可リストを通る他の DDL の応答（設計記録の表と一致させる）。
/// 食い違いを残さないため、各文の応答（と COMMIT の可否）を固定する。
// tracked: #3533
#[test]
fn ddl_after_create_matview_in_the_same_transaction_matches_the_documented_table() {
    // (名前, CREATE の後に続ける文, 期待する各応答, COMMIT 後も Tx が生きているか)
    let cases: [(&str, &[&str], &[&str]); 19] = [
        ("index", &["CREATE INDEX ix ON mv (body)"], &["ok"]),
        (
            "unique index",
            &["CREATE UNIQUE INDEX ux ON mv (body)"],
            &["ok"],
        ),
        (
            "index then drop",
            &["CREATE INDEX ix ON mv (body)", "DROP INDEX ix"],
            &["ok", "ok"],
        ),
        (
            "view over the matview",
            &["CREATE VIEW v AS SELECT body FROM mv"],
            &["42P01"],
        ),
        ("table", &["CREATE TABLE side (note TEXT)"], &["ok"]),
        ("drop base RESTRICT", &["DROP TABLE docs"], &["2BP01"]),
        ("drop base CASCADE", &["DROP TABLE docs CASCADE"], &["ok"]),
        (
            "add base column",
            &["ALTER TABLE docs ADD COLUMN x TEXT"],
            &["ok"],
        ),
        (
            "drop base column",
            &["ALTER TABLE docs DROP COLUMN lang"],
            &["2BP01"],
        ),
        (
            "rename base column",
            &["ALTER TABLE docs RENAME COLUMN lang TO language"],
            &["0A000"],
        ),
        (
            "alter matview as table",
            &["ALTER TABLE mv ADD COLUMN x TEXT"],
            &["42809"],
        ),
        ("drop matview as table", &["DROP TABLE mv"], &["42809"]),
        ("drop matview as view", &["DROP VIEW mv"], &["42809"]),
        ("read the matview", &["SELECT body FROM mv"], &["ok"]),
        (
            "write the matview",
            &["INSERT INTO mv (body) VALUES ('x') USING OPERATION_ID 'p-1'"],
            &["42P01"],
        ),
        (
            "create sequence / type / schema",
            &[
                "CREATE SEQUENCE s1",
                "CREATE TYPE ty AS ENUM ('a')",
                "CREATE SCHEMA sc",
            ],
            &["ok", "ok", "ok"],
        ),
        (
            "second create",
            &["CREATE MATERIALIZED VIEW mvb AS SELECT body FROM mv"],
            &["ok"],
        ),
        (
            "refresh the matview",
            &["REFRESH MATERIALIZED VIEW mv"],
            &["0A000"],
        ),
        (
            "drop the matview",
            &["DROP MATERIALIZED VIEW mv"],
            &["0A000"],
        ),
    ];
    for (n, (label, statements, expected)) in cases.iter().enumerate() {
        let (core, _g) = new_core(&format!("s80-mv-after-create-{n}"));
        let mut session = ddl_session();
        let mut txn = core.new_session_transaction();
        begin(&core, &mut session, &mut txn);
        tx_ok(&core, &mut session, &mut txn, MV_BODY);
        for (sql, expected) in statements.iter().zip(expected.iter()) {
            let code = tx(&core, &mut session, &mut txn, sql)
                .map(|_| "ok")
                .unwrap_or_else(|e| e.wire_code());
            assert_eq!(code, *expected, "{label}: {sql}");
        }
        if txn.status() == TransactionStatus::Failed {
            tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
            assert_eq!(auto_code(&core, "alice", READ_MV), "42P01", "{label}");
        } else {
            tx_ok(&core, &mut session, &mut txn, "COMMIT");
        }
    }
}
/// 確定済みの matview を持つ public の表を、Tx 内で `DROP TABLE ... CASCADE` した後の応答を固定する
/// （設計記録 `matview-materialization-boundary.md` の 6 節の表の該当行の根拠。TABLE-42・SQL-80。#3951）。
/// 6.1 の (a)（現状のまま受理）を固定するもので、拒否の固定ではない。
/// アサーションは利用者から見える結果（SQLSTATE・読み取った行）だけに限り、実体の物理的な有無や
/// 掃除要求の有無には依存しない（連鎖削除の置き換え #3947 の後も変えずに通る）。
/// Tx 内では DROP と終了だけを実行し、読み取りは Tx の外で行う。
#[test]
fn drop_base_table_cascade_in_a_transaction_removes_a_committed_matview() {
    for (shape, end, end_outcome) in [
        ("commit", "COMMIT", SqlOutcome::Commit),
        ("rollback", "ROLLBACK", SqlOutcome::Rollback),
    ] {
        let (core, _g) = new_cross_tenant_core(&format!("s80-mv-drop-base-cascade-{shape}"));
        auto_ok(&core, "alice", MV_BODY);
        let before: Vec<Vec<String>> = ["alice", "bob", "carol"]
            .iter()
            .map(|t| texts(&core, t, READ_MV))
            .collect();
        for (i, rows) in before.iter().enumerate() {
            assert_eq!(rows.len(), 1, "{shape}: tenant #{i}");
            for (j, other) in before.iter().enumerate().filter(|(j, _)| *j != i) {
                assert_ne!(rows, other, "{shape}: tenant #{i} vs #{j}");
            }
        }

        let mut session = ddl_session();
        let mut txn = core.new_session_transaction();
        begin(&core, &mut session, &mut txn);
        tx_ok(&core, &mut session, &mut txn, "DROP TABLE docs CASCADE");
        assert_eq!(
            tx_ok(&core, &mut session, &mut txn, end),
            end_outcome,
            "{shape}"
        );

        if shape == "commit" {
            for tenant in ["alice", "bob", "carol"] {
                assert_eq!(auto_code(&core, tenant, READ_MV), "42P01", "{tenant}");
                assert_eq!(
                    auto_code(&core, tenant, "SELECT body FROM docs"),
                    "42P01",
                    "{tenant}"
                );
            }
        } else {
            for (tenant, rows) in ["alice", "bob", "carol"].iter().zip(&before) {
                assert_eq!(&texts(&core, tenant, READ_MV), rows, "{tenant}");
                assert_eq!(texts(&core, tenant, "SELECT body FROM docs").len(), 1);
            }
        }
    }
}
/// alice の可視行を `rows` 件足す（1 文の複数行 INSERT。operation id は `op` で一意にする）。
fn seed_alice_rows(core: &EngineCore, rows: u64, op: &str) {
    // 1 文のトークン数に上限があるため、1000 行ずつの INSERT に分ける。
    let ids: Vec<u64> = (10..10 + rows).collect();
    for (n, chunk) in ids.chunks(1000).enumerate() {
        let values: Vec<String> = chunk
            .iter()
            .map(|id| format!("({id}, '[1.0, 0.0]', 'ja', 'r{id}')"))
            .collect();
        auto_ok(
            core,
            "alice",
            &format!(
                "INSERT INTO docs (id, embedding, lang, body) VALUES {} USING OPERATION_ID '{op}-{n}'",
                values.join(", ")
            ),
        );
    }
}

/// Tx 内の CREATE は、本文の結果を行値へ変換する区間（`eval_matview_body_for`）でも行ごとに期限・切断を確認する
/// （Issue #3555。SQL-80・TABLE-42 のポインタ）。行数を 1100 と 2200 にした総確認数の差が、1 行あたり
/// 変換区間の 1 回分を含む値以上であることで固定する（変換区間の確認を外すと差が下回る）。
/// どの確認点で切れても `57014` で成功へ進まず、定義と実体が残らない。
#[test]
fn expiry_in_the_conversion_loop_of_a_create_is_detected() {
    let sql = "CREATE MATERIALIZED VIEW mv_conv AS SELECT body FROM docs";
    let (small, _g1) = new_core("s80-mv-conv-small");
    seed_alice_rows(&small, 1100, "op-conv-small");
    let (large, _g2) = new_core("s80-mv-conv-large");
    seed_alice_rows(&large, 2200, "op-conv-large");
    let total_small = total_check_points(&small, sql);
    let total_large = total_check_points(&large, sql);
    eprintln!("conv totals: small={total_small} large={total_large}");
    let per_row_diff = total_large - total_small;
    assert!(
        per_row_diff >= 1100 * CHECKS_PER_ROW,
        "check points per row: diff={per_row_diff}"
    );
    for fire_after in [total_small / 3, total_small / 2, total_small - 5] {
        assert_eq!(
            tx_expiring_after(&small, sql, fire_after),
            "57014",
            "fire_after={fire_after}"
        );
        assert_eq!(
            auto_code(&small, "alice", "SELECT body FROM mv_conv"),
            "42P01"
        );
    }
}

/// autocommit の CREATE・REFRESH の行数あたりの確認回数は、main と変わらない（変換区間の確認は Tx 内の CREATE
/// だけ。autocommit は分離した実行境界のまま）。
#[test]
fn autocommit_check_count_per_row_is_unchanged_by_the_conversion_loop_check() {
    let (small, _g1) = new_core("s80-mv-conv-auto-small");
    seed_alice_rows(&small, 1100, "op-auto-small");
    let (large, _g2) = new_core("s80-mv-conv-auto-large");
    seed_alice_rows(&large, 2200, "op-auto-large");
    let create = "CREATE MATERIALIZED VIEW mv_conv AS SELECT body FROM docs";
    let (r1, create_small) = autocommit_with_probe(&small, create, u32::MAX);
    r1.unwrap_or_else(|e| panic!("{e:?}"));
    let (r2, create_large) = autocommit_with_probe(&large, create, u32::MAX);
    r2.unwrap_or_else(|e| panic!("{e:?}"));
    let refresh = "REFRESH MATERIALIZED VIEW mv_conv";
    let (r3, refresh_small) = autocommit_with_probe(&small, refresh, u32::MAX);
    r3.unwrap_or_else(|e| panic!("{e:?}"));
    let (r4, refresh_large) = autocommit_with_probe(&large, refresh, u32::MAX);
    r4.unwrap_or_else(|e| panic!("{e:?}"));
    eprintln!(
        "auto diffs: create={} refresh={}",
        create_large - create_small,
        refresh_large - refresh_small
    );
    assert_eq!(create_large - create_small, AUTOCOMMIT_CREATE_DIFF);
    assert_eq!(refresh_large - refresh_small, AUTOCOMMIT_REFRESH_DIFF);
}

/// 変換区間を含めた Tx 内の CREATE の、1 行あたりの確認数の下限。実行者の文脈だけを評価する境界（Issue #3945）での
/// 実測は 4（他文脈の走査の確認が無くなる前は 5。変換区間の確認を外すと 3 になり、下限を下回る）。
const CHECKS_PER_ROW: u32 = 4;
/// autocommit の CREATE の、1100 行の差に対する確認回数の差（main の実測値。2 文脈ぶんで 1 行あたり 2）。
const AUTOCOMMIT_CREATE_DIFF: u32 = 1100;
/// autocommit の REFRESH ... WITH DATA の同様の差。実行者の文脈だけを同期で評価し、他文脈は commit 後のジョブが
/// 評価する（TABLE-42・#3943）ので、1 行あたり 1（他文脈の評価が実行者の文に乗らない）。
const AUTOCOMMIT_REFRESH_DIFF: u32 = 1100;
/// 3 テナント（alice・bob・carol）の注入構成: Tx 内の CREATE は固定の `42501` で、定義も印もジョブも残らない
/// （Issue #3945。境界を autocommit と揃えても、包含の認可は変わらない）。どのテナントからも `42P01`、実行器は
/// 何も積まれていない `Idle`。
#[test]
fn cross_tenant_create_leaves_no_definition_mark_or_job_after_rollback() {
    let (core, _g) = new_cross_tenant_core("s80-mv-3t-nojob");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    assert_eq!(tx_code(&core, &mut session, &mut txn, MV_BODY), "42501");
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    for tenant in ["alice", "bob", "carol"] {
        assert_eq!(auto_code(&core, tenant, READ_MV), "42P01", "{tenant}");
    }
    assert_eq!(
        core.run_materialization_cycle(std::time::Duration::ZERO),
        engine::core::MaterializationCycle::Idle
    );
}

/// 同一テナントで包含する構成: COMMIT の時点で実体になるのは実行者の文脈だけで、Public のみの文脈は COMMIT 後の
/// ジョブで実体になる（Issue #3945）。ROLLBACK では何も残らない。bob・carol は注入外なので常に固定文言の `55000`。
// intentional: docs/design/matview-materialization-boundary.md
#[test]
fn inclusive_create_materializes_other_contexts_only_after_commit_and_rollback_leaves_nothing() {
    let public = PolicyContext::new("alice").expect("valid tenant");
    let (core, _g) = new_core("s80-mv-incl-job");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, MV_BODY);
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    assert_eq!(auto_code(&core, "alice", READ_MV), "42P01");
    assert_eq!(
        core.run_materialization_cycle(std::time::Duration::ZERO),
        engine::core::MaterializationCycle::Idle
    );

    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, MV_BODY);
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(texts(&core, "alice", READ_MV), ["Some(Text(\"a1\"))"]);
    assert_eq!(read_code_with(&core, &public, READ_MV), "55000");
    drain_materialization_jobs(&core);
    assert!(texts_with(&core, &public, READ_MV).is_empty());
    for tenant in ["bob", "carol"] {
        assert_eq!(auto_code(&core, tenant, READ_MV), "55000", "{tenant}");
    }
}

/// Tx 内の CREATE の確認点の数は、実行者の文脈だけで決まる。Public 行を多数置いた 2 文脈の構成でも、実行者だけの
/// 構成と等しい（他文脈の評価の確認が実行者の文に乗らない。Issue #3945。autocommit 版の対）。
#[test]
fn tx_create_check_points_do_not_depend_on_other_contexts() {
    let build = |label: &str, contexts: Vec<PolicyContext>| {
        let path = unique_db_path(label);
        let storage = Storage::open(&path).expect("open storage");
        storage.create_table(&schema()).expect("create table");
        seed_row(&storage, "alice", 1, "a1");
        for id in 10..1210u64 {
            engine::tenant::insert_typed_row(
                &storage,
                "docs",
                &ctx("alice"),
                id,
                Visibility::Public,
                &[
                    Value::Vector(vec![id as f32, 0.0]),
                    Value::Text("ja".to_string()),
                    Value::Text(format!("p{id}")),
                ],
                &OperationId::parse(&format!("seed-pub-{id}")).expect("valid operation id"),
            )
            .expect("seed public row");
        }
        let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider))
            .with_materialization_contexts(contexts);
        (core, CleanupGuard(path))
    };
    let (own_only, _g1) = build("s80-mv-chk-own", vec![ctx("alice")]);
    let (with_public, _g2) = build(
        "s80-mv-chk-pub",
        vec![
            ctx("alice"),
            PolicyContext::new("alice").expect("valid tenant"),
        ],
    );
    assert_eq!(
        total_check_points(&own_only, MV_BODY),
        total_check_points(&with_public, MV_BODY),
        "other contexts must not pass check points in the executor's statement"
    );
}
