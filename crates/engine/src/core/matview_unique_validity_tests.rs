//! matview の UNIQUE 索引の一意性の有効性の記録（TABLE-42。Issue #3862）を、SQL の production 経路
//! （`EngineCore::execute_sql_in_session`・`execute_sql_in_txn`）で検証するクレート内テスト。
//!
//! 状態は `catalog::materialized::unique_validity`（#3858）が持つ。ここでは SQL の実体化・REFRESH・
//! `CREATE UNIQUE INDEX` が、文脈ごとに有効・無効を記録することを固定する。
//! - alice（一意）・bob（重複）・carol（行数の上限超過）は、それぞれ有効・無効・無効になる
//! - 実行者以外の文脈の失敗は、実行者の応答に現れない（従来どおり隠す）
//! - 実行者の文脈の違反は `23505` で、旧実体と旧状態が残る
//! - 明示 Tx の ROLLBACK・`ROLLBACK TO` では記録が残らない
//!
//! 読み取りは `read_unique_validity`（#3864 が本番で結線するまでは、テストだけが呼ぶ）。

use super::EngineCore;
use crate::catalog::materialized::unique_validity::{read_unique_validity, UniqueValidity};
use crate::catalog::materialized::ContextKey;
use crate::catalog::{ColumnDef, ColumnType, IndexDef, TableSchema};
use crate::kernel::CpuScalarProvider;
use crate::policy::PolicyContext;
use crate::recovery::required_op_id::OperationId;
use crate::result_limits::ResultLimits;
use crate::row_codec::Value;
use crate::sql::allowlist::SqlSurfaceError;
use crate::sql::mode::SessionState;
use crate::sql::SqlOutcome;
use crate::storage::{Storage, Visibility};
use crate::test_util::temp_db::{unique_db_path, CleanupGuard};
use redb::ReadableDatabase as _;
use UniqueValidity::{Invalid, Valid};

const ROW_LIMIT: usize = 3;
const MV: &str = "CREATE MATERIALIZED VIEW mv AS SELECT body FROM docs";
const INDEX: &str = "CREATE UNIQUE INDEX mv_body ON mv (body)";

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn ddl_session() -> SessionState {
    let mut session = SessionState::default();
    session.allow_ddl();
    session
}

fn seed(storage: &Storage, tenant: &str, id: u64, body: &str) {
    crate::tenant::insert_typed_row(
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
        &OperationId::parse(&format!("seed-{id}")).expect("operation id"),
    )
    .expect("seed row");
}

/// `contexts` を実体化対象に注入した core。alice・bob・carol に一意な private 行を 1 件ずつ置く。
fn new_core(label: &str, contexts: Vec<PolicyContext>) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(label);
    let storage = Storage::open(&path).expect("open storage");
    storage
        .create_table(&TableSchema::new(
            "docs",
            vec![
                ColumnDef::new("embedding", ColumnType::Vector(2), false),
                ColumnDef::new("lang", ColumnType::Text, false),
                ColumnDef::new("body", ColumnType::Text, false),
            ],
        ))
        .expect("create table");
    seed(&storage, "alice", 1, "a1");
    seed(&storage, "bob", 2, "b1");
    seed(&storage, "carol", 3, "c1");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider))
        .with_result_limits(ResultLimits::new(ROW_LIMIT))
        .with_materialization_contexts(contexts);
    (core, CleanupGuard(path))
}

fn exec(core: &EngineCore, tenant: &str, sql: &str) -> Result<SqlOutcome, SqlSurfaceError> {
    core.execute_sql_in_session(&ctx(tenant), &mut ddl_session(), sql)
}

fn exec_ok(core: &EngineCore, tenant: &str, sql: &str) -> SqlOutcome {
    exec(core, tenant, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"))
}

fn code(core: &EngineCore, tenant: &str, sql: &str) -> &'static str {
    exec(core, tenant, sql).expect_err(sql).wire_code()
}

fn index_def(core: &EngineCore) -> IndexDef {
    core.storage
        .list_indexes()
        .expect("list")
        .into_iter()
        .find(|d| d.name == "mv_body")
        .expect("index")
}

fn validity_of(core: &EngineCore, def: &IndexDef, context: &PolicyContext) -> UniqueValidity {
    let rt = core.storage.db().begin_read().expect("read");
    read_unique_validity(&rt, def, &ContextKey::from_context(context)).expect("read validity")
}

fn validities(core: &EngineCore) -> [UniqueValidity; 3] {
    let def = index_def(core);
    ["alice", "bob", "carol"].map(|t| validity_of(core, &def, &ctx(t)))
}

/// 作成・索引作成の時点では全文脈が一意で、全文脈が有効になる（`CREATE UNIQUE INDEX` の走査の成功）。
fn prepared(label: &str) -> (EngineCore, CleanupGuard) {
    let (core, g) = new_core(label, vec![ctx("alice"), ctx("bob"), ctx("carol")]);
    exec_ok(&core, "alice", MV);
    exec_ok(&core, "alice", INDEX);
    assert_eq!(validities(&core), [Valid, Valid, Valid]);
    (core, g)
}

fn refresh_three_contexts(label: &str, refresh: &str) {
    let (core, _g) = prepared(label);
    // bob の private 行に重複、carol の private 行に行数の上限超過を入れる。
    seed(&core.storage, "bob", 11, "b1");
    for (i, body) in ["c2", "c3", "c4"].iter().enumerate() {
        seed(&core.storage, "carol", 20 + i as u64, body);
    }
    // alice の応答は、他文脈の失敗に左右されない。
    match exec_ok(&core, "alice", refresh) {
        SqlOutcome::RefreshMaterializedView(o) => assert!(o.populated()),
        other => panic!("unexpected {other:?}"),
    }
    assert_eq!(validities(&core), [Valid, Invalid, Invalid]);
    let read = "SELECT body FROM mv LIMIT 3";
    assert_eq!(code(&core, "bob", read), "55000");
    assert_eq!(code(&core, "carol", read), "55000");
}

#[test]
fn refresh_records_valid_invalid_invalid_for_alice_bob_carol() {
    refresh_three_contexts("uv-sql-refresh", "REFRESH MATERIALIZED VIEW mv");
}

#[test]
fn refresh_concurrently_records_the_same_result() {
    refresh_three_contexts(
        "uv-sql-refresh-conc",
        "REFRESH MATERIALIZED VIEW CONCURRENTLY mv",
    );
}

/// 実行者の文脈の違反は固定文言の `23505` で、旧実体と旧状態が残る。
#[test]
fn refresher_context_violation_is_23505_and_keeps_old_entity_and_state() {
    let (core, _g) = prepared("uv-sql-own");
    seed(&core.storage, "alice", 30, "a1");
    let err = exec(&core, "alice", "REFRESH MATERIALIZED VIEW mv").expect_err("duplicate");
    assert_eq!(err.wire_code(), "23505");
    let text = format!("{err:?}");
    assert!(
        !text.contains("alice") && !text.contains("a1"),
        "固定文言: {text}"
    );
    assert_eq!(validities(&core), [Valid, Valid, Valid]);
    match exec_ok(&core, "alice", "SELECT body FROM mv LIMIT 3") {
        SqlOutcome::Query(r) => assert_eq!(r.rows.len(), 1, "旧実体が読める"),
        other => panic!("unexpected {other:?}"),
    }
}

/// `WITH NO DATA` の後は全文脈が無効で、`WITH DATA` の REFRESH で一意な文脈だけが有効になる。
#[test]
fn with_no_data_invalidates_all_and_with_data_revalidates_unique_contexts() {
    let (core, _g) = prepared("uv-sql-nodata");
    exec_ok(&core, "alice", "REFRESH MATERIALIZED VIEW mv WITH NO DATA");
    assert_eq!(validities(&core), [Invalid, Invalid, Invalid]);
    seed(&core.storage, "bob", 11, "b1");
    exec_ok(&core, "alice", "REFRESH MATERIALIZED VIEW mv WITH DATA");
    assert_eq!(validities(&core), [Valid, Invalid, Valid]);
}

/// alice の許可可視性違いの 2 文脈だけを注入した core（Tx 内の実体化は実行者が全文脈を包含する構成に限る）。
fn alice_contexts(label: &str) -> (EngineCore, CleanupGuard) {
    new_core(
        label,
        vec![
            ctx("alice"),
            PolicyContext::new("alice").expect("valid tenant"),
        ],
    )
}

/// 手で組んだ宣言で 2 文脈の有効性を読む（ROLLBACK 後は索引カタログに宣言が無いため）。
fn alice_validities(core: &EngineCore) -> [UniqueValidity; 2] {
    let def = IndexDef::new(
        "mv_body".to_string(),
        "mv".to_string(),
        crate::catalog::IndexKind::Scalar,
        vec!["body".to_string()],
    )
    .with_unique(true);
    [
        ctx("alice"),
        PolicyContext::new("alice").expect("valid tenant"),
    ]
    .map(|c| validity_of(core, &def, &c))
}

fn tx<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut crate::sql::transaction::SessionTransaction<'a>,
    sql: &str,
) {
    core.execute_sql_in_txn(&ctx("alice"), session, txn, sql)
        .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
}

/// Tx 内の作成と索引は、COMMIT で全文脈が有効になり、ROLLBACK では記録が残らない。
#[test]
fn txn_commit_records_and_rollback_leaves_nothing() {
    for (end, expected) in [("COMMIT", [Valid, Valid]), ("ROLLBACK", [Invalid, Invalid])] {
        let (core, _g) = alice_contexts("uv-sql-txn");
        let mut session = ddl_session();
        let mut txn = core.new_session_transaction();
        for sql in ["BEGIN", MV, INDEX, end] {
            tx(&core, &mut session, &mut txn, sql);
        }
        assert_eq!(alice_validities(&core), expected, "{end}");
    }
}

#[test]
fn txn_rollback_to_savepoint_discards_the_index_validity() {
    let (core, _g) = alice_contexts("uv-sql-savepoint");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    for sql in [
        "BEGIN",
        MV,
        "SAVEPOINT s1",
        INDEX,
        "ROLLBACK TO s1",
        "COMMIT",
    ] {
        tx(&core, &mut session, &mut txn, sql);
    }
    // matview と実体は残るが、索引の有効性は残らない。
    assert!(matches!(
        exec_ok(&core, "alice", "SELECT body FROM mv LIMIT 3"),
        SqlOutcome::Query(_)
    ));
    assert_eq!(alice_validities(&core), [Invalid, Invalid]);
}
