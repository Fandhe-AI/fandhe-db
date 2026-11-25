//! 明示トランザクション内のマテリアライズドビューの DDL（`CREATE`・`REFRESH [CONCURRENTLY]`・
//! `DROP MATERIALIZED VIEW`・マテビューへの索引。SQL-80・SQL-31・SQL-23・TABLE-42・TASK-349 のポインタ、
//! Issue #3555。親: #3533。設計記録: `docs/design/explicit-transaction.md`）の結合テスト。
//!
//! `EngineCore::execute_sql_in_txn`（明示 Tx の production 入口）で、対象の DDL を共有 write txn へ積み、
//! COMMIT で原子的に確定し、ROLLBACK では痕跡を残さないことを固定する。3 テナントの行を置き、他テナントの
//! 行が内容・件数・応答に現れないこと、Tx 内で実体化の対象に別テナントの文脈が含まれる `WITH DATA` の CREATE・
//! REFRESH を走査の前に `42501` で拒否すること（#3629 の判断。autocommit は main のまま成功し、扱いは #3632）、
//! 未対応の形が `0A000` で fail-closed になること（受け皿は #3533）も固定する。
//! `sql80_txn_object_ddl.rs`・`table42_refresh_materialized_view.rs` と同じ流儀。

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

fn auto_ok(core: &EngineCore, tenant: &str, sql: &str) {
    auto(core, tenant, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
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

fn insert_sql(id: u64, body: &str) -> String {
    format!(
        "INSERT INTO docs (id, embedding, lang, body) VALUES ({id}, '[1.0, 0.0]', 'ja', '{body}') \
         USING OPERATION_ID 'op-txn-{id}'"
    )
}

const MV_BODY: &str = "CREATE MATERIALIZED VIEW mv AS SELECT body FROM docs";
const READ_MV: &str = "SELECT body FROM mv";

/// 受理: 作成して COMMIT すると対象の全文脈で実体化され、各文脈は自分が見える行だけを読む。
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
    // Public のみの文脈には alice の private 行が出ない（行は 1 件の private のみ）。
    let public = PolicyContext::new("alice").expect("valid tenant");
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

/// 同じ Tx で書いた行が `REFRESH` に反映される。COMMIT 後は新しい行が、ROLLBACK 後は旧実体のまま。
/// 他テナントの行は件数にも内容にも現れない。
#[test]
fn refresh_reflects_rows_written_in_the_same_transaction() {
    let (core, _g) = new_core("s80-mv-refresh");
    auto_ok(&core, "alice", MV_BODY);
    let before_alice = texts(&core, "alice", READ_MV);

    // ROLLBACK: 旧実体のまま。
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, &insert_sql(10, "a-new"));
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "REFRESH MATERIALIZED VIEW mv",
    );
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    assert_eq!(texts(&core, "alice", READ_MV), before_alice);

    // COMMIT: alice だけが新しい行を読み、対象外の bob・carol は 55000 のまま。
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, &insert_sql(10, "a-new"));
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
    assert_eq!(texts(&core, "alice", READ_MV).len(), 2);
    for tenant in ["bob", "carol"] {
        assert_eq!(auto_code(&core, tenant, READ_MV), "55000", "{tenant}");
    }
}

/// `WITH NO DATA` の REFRESH は実体を破棄して未実体化にする（COMMIT で確定、ROLLBACK で旧実体のまま）。
#[test]
fn refresh_with_no_data_commits_and_rolls_back() {
    let (core, _g) = new_core("s80-mv-refresh-nodata");
    auto_ok(&core, "alice", MV_BODY);
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "REFRESH MATERIALIZED VIEW mv WITH NO DATA",
    );
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    assert_eq!(texts(&core, "alice", READ_MV).len(), 1);

    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "REFRESH MATERIALIZED VIEW mv WITH NO DATA",
    );
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(auto_code(&core, "alice", READ_MV), "55000");
}

/// `REFRESH CONCURRENTLY` の前提検査（索引なし `55000`・未実体化 `0A000`）が Tx 内でも同じ。
/// 前提を満たすときは受理される。
#[test]
fn refresh_concurrently_preconditions_hold_inside_a_transaction() {
    let (core, _g) = new_core("s80-mv-concurrently");
    auto_ok(&core, "alice", MV_BODY);
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    assert_eq!(
        tx_code(
            &core,
            &mut session,
            &mut txn,
            "REFRESH MATERIALIZED VIEW CONCURRENTLY mv"
        ),
        "55000"
    );
    assert_eq!(txn.status(), TransactionStatus::Failed);
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    // 失敗した REFRESH は旧実体を残す。
    assert_eq!(texts(&core, "alice", READ_MV).len(), 1);

    auto_ok(&core, "alice", "CREATE UNIQUE INDEX mv_body ON mv (body)");
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "REFRESH MATERIALIZED VIEW CONCURRENTLY mv",
    );
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(texts(&core, "alice", READ_MV).len(), 1);
}

/// `DROP MATERIALIZED VIEW`: COMMIT で消え、ROLLBACK では定義も実体も残る。`IF EXISTS` の不在は no-op。
#[test]
fn drop_commits_and_rolls_back() {
    let (core, _g) = new_core("s80-mv-drop");
    auto_ok(&core, "alice", MV_BODY);
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "DROP MATERIALIZED VIEW mv");
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    assert_eq!(texts(&core, "alice", READ_MV).len(), 1);

    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    // 不在の `IF EXISTS` は no-op で、DDL の印を立てない（後続の読み取りが受理される）。
    match tx_ok(
        &core,
        &mut session,
        &mut txn,
        "DROP MATERIALIZED VIEW IF EXISTS ghost",
    ) {
        SqlOutcome::DropMaterializedView(o) => assert!(o.skipped()),
        other => panic!("unexpected {other:?}"),
    }
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "SELECT body FROM docs LIMIT 5",
    );
    tx_ok(&core, &mut session, &mut txn, "DROP MATERIALIZED VIEW mv");
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(auto_code(&core, "alice", READ_MV), "42P01");
    // 同名で作り直しても旧実体は復活しない。
    auto_ok(&core, "alice", MV_BODY);
    assert_eq!(texts(&core, "alice", READ_MV).len(), 1);
}

/// 依存する matview がある `DROP` は `2BP01`、`CASCADE` なら連鎖削除が Tx に載り ROLLBACK で戻る。
#[test]
fn drop_restrict_and_cascade_inside_a_transaction() {
    let (core, _g) = new_core("s80-mv-cascade");
    auto_ok(&core, "alice", MV_BODY);
    auto_ok(
        &core,
        "alice",
        "CREATE MATERIALIZED VIEW mv2 AS SELECT body FROM mv",
    );
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    assert_eq!(
        tx_code(&core, &mut session, &mut txn, "DROP MATERIALIZED VIEW mv"),
        "2BP01"
    );
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");

    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "DROP MATERIALIZED VIEW mv CASCADE",
    );
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    assert_eq!(texts(&core, "alice", "SELECT body FROM mv2").len(), 1);

    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "DROP MATERIALIZED VIEW mv CASCADE",
    );
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(auto_code(&core, "alice", "SELECT body FROM mv2"), "42P01");
}

/// マテビューへの `CREATE INDEX`・`DROP INDEX` は Tx 内で COMMIT・ROLLBACK に従う。
#[test]
fn matview_index_inside_a_transaction() {
    let (core, _g) = new_core("s80-mv-index");
    auto_ok(&core, "alice", MV_BODY);
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE UNIQUE INDEX mv_body ON mv (body)",
    );
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    // ROLLBACK 後は索引が無いため CONCURRENTLY は `55000`。
    assert_eq!(
        auto_code(&core, "alice", "REFRESH MATERIALIZED VIEW CONCURRENTLY mv"),
        "55000"
    );

    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE UNIQUE INDEX mv_body ON mv (body)",
    );
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    auto_ok(&core, "alice", "REFRESH MATERIALIZED VIEW CONCURRENTLY mv");

    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "DROP INDEX mv_body");
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(
        auto_code(&core, "alice", "REFRESH MATERIALIZED VIEW CONCURRENTLY mv"),
        "55000"
    );
}

/// `ROLLBACK TO` は savepoint の後の REFRESH・DROP・CREATE を取り消し、旧実体・旧定義へ戻る。
/// savepoint が無ければ失敗した Tx から復帰できない。
#[test]
fn rollback_to_restores_the_previous_materialized_state() {
    let (core, _g) = new_core("s80-mv-savepoint");
    auto_ok(&core, "alice", MV_BODY);
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "SAVEPOINT s1");
    tx_ok(&core, &mut session, &mut txn, &insert_sql(20, "a-sp"));
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "REFRESH MATERIALIZED VIEW mv",
    );
    tx_ok(&core, &mut session, &mut txn, "DROP MATERIALIZED VIEW mv");
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO s1");
    assert_eq!(txn.status(), TransactionStatus::InTransaction);
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    // 取り消した結果、旧実体（1 行）と定義が残る。
    assert_eq!(texts(&core, "alice", READ_MV).len(), 1);

    // 失敗した REFRESH（存在しない名前）から `ROLLBACK TO` で復帰できる。
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "SAVEPOINT s2");
    assert_eq!(
        tx_code(
            &core,
            &mut session,
            &mut txn,
            "REFRESH MATERIALIZED VIEW ghost"
        ),
        "42P01"
    );
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO s2");
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "REFRESH MATERIALIZED VIEW mv",
    );
    tx_ok(&core, &mut session, &mut txn, "COMMIT");

    // savepoint が無い場合は失敗した後に文を受け付けない。
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    assert_eq!(
        tx_code(
            &core,
            &mut session,
            &mut txn,
            "REFRESH MATERIALIZED VIEW ghost"
        ),
        "42P01"
    );
    assert_eq!(
        tx_code(
            &core,
            &mut session,
            &mut txn,
            "REFRESH MATERIALIZED VIEW mv"
        ),
        "25P02"
    );
}

/// 判定順: 権限の無い主体には対象の有無を問わず `42501` だけが返る。READ ONLY の Tx は `25006`。
#[test]
fn gate_order_and_read_only() {
    let (core, _g) = new_core("s80-mv-gate");
    auto_ok(&core, "alice", MV_BODY);
    for sql in [
        MV_BODY,
        "CREATE MATERIALIZED VIEW fresh AS SELECT body FROM docs",
        "REFRESH MATERIALIZED VIEW mv",
        "REFRESH MATERIALIZED VIEW ghost",
        "DROP MATERIALIZED VIEW mv",
        "DROP MATERIALIZED VIEW ghost",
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
            "REFRESH MATERIALIZED VIEW mv"
        ),
        "25006"
    );
    assert_eq!(texts(&core, "alice", READ_MV).len(), 1);
}

/// 未対応の形は `0A000` で fail-closed になり、何も残さない（受け皿は #3533）。
// tracked: #3533
#[test]
fn unsupported_shapes_are_rejected_without_a_trace() {
    let (core, _g) = new_core("s80-mv-unsupported");
    auto_ok(&core, "alice", MV_BODY);
    let mut session = ddl_session();

    // 同じ Tx で表の DDL を積んだ後の CREATE・REFRESH（本文の束縛が確定済みカタログを読むため）。
    // tracked: #3533
    for sql in [
        "CREATE MATERIALIZED VIEW mv_late AS SELECT body FROM docs",
        "REFRESH MATERIALIZED VIEW mv",
    ] {
        let mut txn = core.new_session_transaction();
        begin(&core, &mut session, &mut txn);
        tx_ok(
            &core,
            &mut session,
            &mut txn,
            "CREATE TABLE side (note TEXT)",
        );
        assert_eq!(
            tx_code(&core, &mut session, &mut txn, sql),
            "0A000",
            "{sql}"
        );
        tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    }
    // 同じ Tx で作った matview の REFRESH も同様。
    // tracked: #3533
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE MATERIALIZED VIEW mv_new AS SELECT body FROM docs WITH NO DATA",
    );
    assert_eq!(
        tx_code(
            &core,
            &mut session,
            &mut txn,
            "REFRESH MATERIALIZED VIEW mv_new"
        ),
        "0A000"
    );
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    assert_eq!(
        auto_code(&core, "alice", "SELECT body FROM mv_new"),
        "42P01"
    );

    // 保護対象 DDL（権限・ポリシー・ロール・トリガ）の後の CREATE・REFRESH。
    // tracked: #3533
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
            "REFRESH MATERIALIZED VIEW mv"
        ),
        "0A000"
    );
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");

    // SCHEMA 配下のマテビュー。
    // tracked: #3533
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
    assert_eq!(texts(&core, "alice", READ_MV).len(), 1);
}

/// 対象の文脈に別テナントが含まれる Tx 内の `WITH DATA` の CREATE・REFRESH は、走査・名前の判定・
/// カタログ変更の前に固定文言の `42501` で拒否される（#3629 の判断。共有の本体へ認可済みの文脈を渡す）。
/// 他テナントの行数（上限超過）を変えても応答は変わらず、拒否後に旧実体・定義は変わらない。
#[test]
fn cross_tenant_contexts_are_rejected_inside_a_transaction() {
    let (core, _g) = new_cross_tenant_core("s80-mv-cross");
    // 他テナントの文脈だけが上限（1 行）を超える状況でも応答は同一（成否・期限が他テナントの量に依存しない）。
    let core = core.with_result_limits(ResultLimits::new(1));
    let mut session = ddl_session();
    core.execute_sql_in_session(&ctx("bob"), &mut session, &insert_sql(30, "b2"))
        .expect("bob insert");
    // autocommit の `WITH NO DATA` は従来どおり受理される（Tx 内の拒否の対象は別途確かめる）。
    auto_ok(
        &core,
        "alice",
        "CREATE MATERIALIZED VIEW mv AS SELECT body FROM docs WITH NO DATA",
    );
    for sql in [
        MV_BODY,
        "CREATE MATERIALIZED VIEW fresh AS SELECT body FROM docs",
        // 本文の束縛・名前の存在判定より前に拒否される（対象の有無・本文の可否を返さない）。
        "CREATE MATERIALIZED VIEW fresh AS SELECT body FROM missing_table",
        "CREATE MATERIALIZED VIEW IF NOT EXISTS docs AS SELECT body FROM docs",
        "REFRESH MATERIALIZED VIEW mv",
        "REFRESH MATERIALIZED VIEW CONCURRENTLY mv",
        "REFRESH MATERIALIZED VIEW ghost",
    ] {
        let mut session = ddl_session();
        let mut txn = core.new_session_transaction();
        begin(&core, &mut session, &mut txn);
        let e = tx(&core, &mut session, &mut txn, sql).expect_err(sql);
        assert_eq!(e.wire_code(), "42501", "{sql}");
        let shown = format!("{e} {}", e.client_message());
        for word in ["bob", "carol"] {
            assert!(!shown.contains(word), "{sql}: {shown}");
        }
        tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    }
    // 何も変わっていない: 定義は未実体化のまま、`fresh` は作られていない。
    assert_eq!(auto_code(&core, "alice", READ_MV), "55000");
    assert_eq!(auto_code(&core, "alice", "SELECT body FROM fresh"), "42P01");
    // `WITH NO DATA` の REFRESH・DROP も同じく拒否される（旧実体の削除量が実行者の成否に表れないように。#3629）。
    for sql in [
        "REFRESH MATERIALIZED VIEW mv WITH NO DATA",
        "DROP MATERIALIZED VIEW mv",
        "DROP MATERIALIZED VIEW IF EXISTS ghost",
        "CREATE MATERIALIZED VIEW fresh AS SELECT body FROM docs WITH NO DATA",
    ] {
        assert_eq!(tx_once(&core, sql).0, "42501", "{sql}");
    }
}

/// autocommit は別テナントの文脈を含む注入集合でも main と同じく成功し、文脈ごとの実体を作る
/// （#3629 の拒否は Tx 内だけ。autocommit の扱いは #3632 で決める）。
#[test]
fn autocommit_with_cross_tenant_contexts_is_unchanged() {
    let (core, _g) = new_cross_tenant_core("s80-mv-auto-cross");
    auto_ok(&core, "alice", MV_BODY);
    for tenant in ["alice", "bob", "carol"] {
        assert_eq!(texts(&core, tenant, READ_MV).len(), 1, "{tenant}");
    }
    assert_ne!(texts(&core, "alice", READ_MV), texts(&core, "bob", READ_MV));
    auto_ok(&core, "alice", "REFRESH MATERIALIZED VIEW mv");
    for tenant in ["alice", "bob", "carol"] {
        assert_eq!(texts(&core, tenant, READ_MV).len(), 1, "{tenant}");
    }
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

/// autocommit は、作成者以外の文脈の評価中に期限が切れても、main と同じくその文脈の失敗として隠し、
/// 成功する（`origin/main` の `matview_exec.rs` は評価失敗を作成者以外なら握りつぶし、期限の確認を持たない）。
/// 他テナントの負荷が autocommit の実行者の応答に表れないことの固定（#3632 まで main のまま）。
/// 作成者（alice）だけの実行で確認回数 m を数え、別テナントを含む構成で m 回の後の確認（作成者の評価の
/// 後、他文脈の評価中）で期限切れにする。期限切れの印は以後も残るため、他文脈はすべて評価に失敗する。
fn assert_autocommit_hides_other_context_expiry(label: &str, prepare: Option<&str>, sql: &str) {
    let run_prepare = |core: &EngineCore| {
        if let Some(p) = prepare {
            auto_ok(core, "alice", p);
        }
    };
    let (single, _g1) = new_core_with(&format!("{label}-single"), vec![ctx("alice")]);
    run_prepare(&single);
    let (result, own_checks) = autocommit_with_probe(&single, sql, u32::MAX);
    result.unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    assert!(
        own_checks >= 1,
        "{sql}: the evaluation passes no check point"
    );

    let (cross, _g2) = new_cross_tenant_core(&format!("{label}-cal"));
    run_prepare(&cross);
    let (result, all_checks) = autocommit_with_probe(&cross, sql, u32::MAX);
    result.unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    assert!(
        all_checks > own_checks,
        "{sql}: other contexts pass no check point"
    );

    let (cross, _g3) = new_cross_tenant_core(&format!("{label}-cancel"));
    run_prepare(&cross);
    let (result, _) = autocommit_with_probe(&cross, sql, own_checks);
    result.unwrap_or_else(|e| panic!("{sql}: expiry in another context must be hidden: {e:?}"));
    assert_eq!(texts(&cross, "alice", READ_MV).len(), 1, "{sql}");
    for tenant in ["bob", "carol"] {
        assert_eq!(
            auto_code(&cross, tenant, READ_MV),
            "55000",
            "{sql}: {tenant}"
        );
    }
}

#[test]
fn autocommit_create_hides_expiry_in_other_contexts_like_main() {
    assert_autocommit_hides_other_context_expiry("s80-mv-auto-exp-c", None, MV_BODY);
}

#[test]
fn autocommit_refresh_hides_expiry_in_other_contexts_like_main() {
    assert_autocommit_hides_other_context_expiry(
        "s80-mv-auto-exp-r",
        Some(MV_BODY),
        "REFRESH MATERIALIZED VIEW mv",
    );
}

/// 拒否された REFRESH は旧実体を消さない（拒否は旧実体の消去より前）。
#[test]
fn rejected_refresh_keeps_the_old_entity() {
    let path = unique_db_path("s80-mv-cross-keep");
    let _g = CleanupGuard(path.clone());
    {
        let storage = Storage::open(&path).expect("open storage");
        storage.create_table(&schema()).expect("create table");
        seed_row(&storage, "alice", 1, "a1");
        let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider))
            .with_materialization_contexts(vec![ctx("alice")]);
        auto_ok(&core, "alice", MV_BODY);
    }
    let storage = Storage::open(&path).expect("reopen storage");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider))
        .with_materialization_contexts(vec![ctx("alice"), ctx("bob")]);
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    assert_eq!(
        tx_code(
            &core,
            &mut session,
            &mut txn,
            "REFRESH MATERIALIZED VIEW mv"
        ),
        "42501"
    );
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    assert_eq!(texts(&core, "alice", READ_MV).len(), 1);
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

/// 期限切れ（`57014`）は成功へ進まず、Tx は復帰不可になって痕跡を残さない（`WITH NO DATA` の CREATE・
/// REFRESH と DROP を含む。SQL-71 のポインタ）。プローブは確認回数を数えず最初の確認で発火させる
/// （評価ループを通らない `WITH NO DATA` と DROP では、本体の最後の確認がその確認になる）。
#[test]
fn expiry_inside_a_matview_ddl_transaction_never_succeeds_and_leaves_no_trace() {
    let (core, _g) = new_core("s80-mv-expiry");
    auto_ok(&core, "alice", MV_BODY);
    let before = texts(&core, "alice", READ_MV);
    let create = "CREATE MATERIALIZED VIEW mv_x AS SELECT body FROM docs";
    let create_no_data = "CREATE MATERIALIZED VIEW mv_x AS SELECT body FROM docs WITH NO DATA";

    for sql in [create, create_no_data] {
        assert_eq!(tx_expiring_after(&core, sql, 0), "57014", "{sql}");
        assert_eq!(auto_code(&core, "alice", "SELECT body FROM mv_x"), "42P01");
    }
    for sql in [
        "REFRESH MATERIALIZED VIEW mv",
        "REFRESH MATERIALIZED VIEW mv WITH NO DATA",
        "DROP MATERIALIZED VIEW mv",
        "DROP MATERIALIZED VIEW IF EXISTS ghost",
        "CREATE MATERIALIZED VIEW IF NOT EXISTS mv AS SELECT body FROM docs",
    ] {
        assert_eq!(tx_expiring_after(&core, sql, 0), "57014", "{sql}");
        assert_eq!(texts(&core, "alice", READ_MV), before, "{sql}");
    }

    assert_eq!(texts(&core, "alice", READ_MV), before);
    assert_eq!(auto_code(&core, "alice", "SELECT body FROM mv_x"), "42P01");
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

/// Tx 内の matview の 3 文（`WITH DATA`・`WITH NO DATA`・`IF [NOT] EXISTS`・存在する名前・しない名前）。
const TX_MATVIEW_STATEMENTS: [&str; 11] = [
    "CREATE MATERIALIZED VIEW mv_new AS SELECT body FROM docs",
    "CREATE MATERIALIZED VIEW mv_new AS SELECT body FROM docs WITH NO DATA",
    "CREATE MATERIALIZED VIEW mv AS SELECT body FROM docs",
    "CREATE MATERIALIZED VIEW IF NOT EXISTS mv AS SELECT body FROM docs",
    "REFRESH MATERIALIZED VIEW mv",
    "REFRESH MATERIALIZED VIEW mv WITH NO DATA",
    "REFRESH MATERIALIZED VIEW ghost",
    "DROP MATERIALIZED VIEW mv",
    "DROP MATERIALIZED VIEW IF EXISTS mv",
    "DROP MATERIALIZED VIEW ghost",
    "DROP MATERIALIZED VIEW IF EXISTS ghost",
];

/// 実行者が注入された全文脈を包含する構成では、Tx 内の 11 文が通常どおり受理される（存在の有無による
/// `42P07`・`42P01` は従来どおり）。包含しない構成では、11 文のすべて（`WITH NO DATA`・`DROP`・`IF [NOT] EXISTS`
/// の no-op・存在しない名前を含む）が、名前の有無によらず同じ固定文言の `42501` で拒否され、何も変わらない（#3629）。
#[test]
fn every_matview_statement_in_a_transaction_is_accepted_or_rejected_by_inclusion() {
    let expected_inclusive = [
        "ok", "ok", "42P07", "ok", "ok", "ok", "42P01", "ok", "ok", "42P01", "ok",
    ];
    let (inclusive, _g1) = new_core("s80-mv-matrix-in");
    auto_ok(&inclusive, "alice", MV_BODY);
    for (sql, expected) in TX_MATVIEW_STATEMENTS.iter().zip(expected_inclusive) {
        assert_eq!(tx_once(&inclusive, sql).0, expected, "inclusive: {sql}");
    }

    let (exclusive, _g2) = new_cross_tenant_core("s80-mv-matrix-ex");
    auto_ok(&exclusive, "alice", MV_BODY);
    let mut messages = Vec::new();
    for sql in TX_MATVIEW_STATEMENTS {
        let (code, message) = tx_once(&exclusive, sql);
        assert_eq!(code, "42501", "exclusive: {sql}");
        for word in ["bob", "carol", "ghost", "mv"] {
            assert!(!message.contains(word), "{sql}: {message}");
        }
        messages.push(message);
    }
    // 名前の有無（存在する・しない）・WITH DATA／NO DATA・IF [NOT] EXISTS で応答が変わらない。
    assert!(messages.windows(2).all(|w| w[0] == w[1]), "{messages:?}");
    // 何も変わっていない。
    assert_eq!(texts(&exclusive, "alice", READ_MV).len(), 1);
    assert_eq!(
        auto_code(&exclusive, "alice", "SELECT body FROM mv_new"),
        "42P01"
    );
}

/// 認証構成から外した文脈（bob）の旧実体が残っているとき、全文脈を包含する構成（alice だけ）でも、Tx 内の
/// REFRESH（`WITH NO DATA` を含む）・DROP・DROP CASCADE は、削除より前に固定の `42501` で拒否される
/// （#3629）。`CASCADE` の依存先の matview だけに旧実体がある形も同じ。拒否後は実体・定義が不変で、
/// autocommit は main と同じく成功する。旧実体が無ければ従来どおり受理される。
// intentional: docs/design/explicit-transaction.md
#[test]
fn stale_entities_of_uncovered_contexts_reject_refresh_and_drop_inside_a_transaction() {
    let path = unique_db_path("s80-mv-stale");
    let _g = CleanupGuard(path.clone());
    {
        let storage = Storage::open(&path).expect("open storage");
        storage.create_table(&schema()).expect("create table");
        seed_row(&storage, "alice", 1, "a1");
        seed_row(&storage, "bob", 2, "b1");
        let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider))
            .with_materialization_contexts(vec![ctx("alice"), ctx("bob")]);
        auto_ok(&core, "alice", MV_BODY);
        auto_ok(
            &core,
            "alice",
            "CREATE MATERIALIZED VIEW mv2 AS SELECT body FROM mv",
        );
    }
    // bob を認証構成から外して開き直す。alice の REFRESH で `mv` の旧実体は alice だけになり、
    // `mv2` には bob の旧実体が残る（依存先だけに旧実体がある形）。
    let storage = Storage::open(&path).expect("reopen storage");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider))
        .with_materialization_contexts(vec![ctx("alice")]);
    auto_ok(&core, "alice", "REFRESH MATERIALIZED VIEW mv");
    let before = texts(&core, "alice", READ_MV);
    let before2 = texts(&core, "alice", "SELECT body FROM mv2");

    let mut codes = Vec::new();
    for sql in [
        "REFRESH MATERIALIZED VIEW mv2",
        "REFRESH MATERIALIZED VIEW mv2 WITH NO DATA",
        "DROP MATERIALIZED VIEW mv2",
        "DROP MATERIALIZED VIEW IF EXISTS mv2",
        "DROP MATERIALIZED VIEW mv CASCADE",
    ] {
        codes.push((sql, tx_once(&core, sql)));
    }
    for (sql, (code, message)) in &codes {
        assert_eq!(*code, "42501", "{sql}");
        assert!(!message.contains("bob"), "{sql}: {message}");
    }
    // 包含する構成での既存の応答（不在・種別違い・旧実体が無い matview）は変わらない。
    assert_eq!(tx_once(&core, "REFRESH MATERIALIZED VIEW ghost").0, "42P01");
    assert_eq!(tx_once(&core, "DROP MATERIALIZED VIEW ghost").0, "42P01");
    assert_eq!(tx_once(&core, "REFRESH MATERIALIZED VIEW mv").0, "ok");
    assert_eq!(
        tx_once(&core, "DROP MATERIALIZED VIEW mv RESTRICT").0,
        "2BP01"
    );
    // 拒否のあとも実体・定義は不変。
    assert_eq!(texts(&core, "alice", READ_MV), before);
    assert_eq!(texts(&core, "alice", "SELECT body FROM mv2"), before2);
    // autocommit は main と同じく成功する（認可は Tx 内のみ。扱いは #3632）。
    auto_ok(&core, "alice", "DROP MATERIALIZED VIEW mv CASCADE");
    assert_eq!(auto_code(&core, "alice", "SELECT body FROM mv2"), "42P01");
}

/// DDL を積んだ後の matview の読み取りは `0A000` で拒否される（設計記録の記述を `check_post_ddl_statement` の
/// 実装と照合する。受け皿は #3533）。
// tracked: #3533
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
        code, "0A000",
        "a matview read after DDL in the same transaction is rejected (check_post_ddl_statement)"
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
