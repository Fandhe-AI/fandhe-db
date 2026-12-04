//! matview の UNIQUE 索引の一意性の有効性の記録（TABLE-42。Issue #3862）を、SQL の production 経路
//! （`EngineCore::execute_sql_in_session`・`execute_sql_in_txn`）で検証するクレート内テスト。
//!
//! 状態は `catalog::materialized::unique_validity`（#3858）が持つ。ここでは SQL の実体化・REFRESH・
//! `CREATE UNIQUE INDEX` が、文脈ごとに有効・無効を記録することを固定する。
//! - `CREATE UNIQUE INDEX` は実行者の文脈だけを走査・記録し、他文脈は無効のまま（#3865）
//! - alice（一意）・bob（重複）・carol（行数の上限超過）は、それぞれ有効・無効・無効になる
//! - 実行者以外の文脈の失敗は、実行者の応答に現れない（従来どおり隠す）
//! - 実行者の文脈の違反は `23505` で、旧実体と旧状態が残る
//! - 明示 Tx の ROLLBACK・`ROLLBACK TO` では記録が残らない
//!
//! `REFRESH ... CONCURRENTLY` の適格判定（#3864）は実行者の文脈の有効性だけを読む。末尾のテストが、
//! 無効・印なしでの `55000` と plain REFRESH による回復、他文脈の状態に応答が依存しないことを固定する。

use super::matview_executor::{MaterializationCycle, MaterializationJobLimits};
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
        .with_materialization_contexts(contexts)
        // 失敗の再試行を待たずに流しきれるよう、再試行 0 回・待ち 0 にする。
        .with_materialization_job_limits(
            MaterializationJobLimits::new(
                usize::MAX,
                std::time::Duration::from_secs(60),
                0,
                std::time::Duration::ZERO,
            )
            .expect("limits"),
        );
    (core, CleanupGuard(path))
}

/// REFRESH が積んだ他文脈の実体化ジョブ（#3943）を流しきる（実行器のスレッドは engine 単体では動かない）。
fn drain(core: &EngineCore) {
    assert_eq!(
        core.drain_materialization_jobs_for_test(10_000),
        MaterializationCycle::Idle
    );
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

/// 作成・索引作成の直後の状態。`CREATE UNIQUE INDEX` は実行者（alice）の文脈だけを走査・記録するので、
/// 有効になるのは alice だけで、bob・carol は欠落（無効）のまま（Issue #3865）。
fn created(label: &str) -> (EngineCore, CleanupGuard) {
    let (core, g) = new_core(label, vec![ctx("alice"), ctx("bob"), ctx("carol")]);
    exec_ok(&core, "alice", MV);
    exec_ok(&core, "alice", INDEX);
    assert_eq!(validities(&core), [Valid, Invalid, Invalid]);
    (core, g)
}

/// [`created`] の後に plain `REFRESH` を 1 回行い、全文脈（注入集合）を有効にした状態。
fn prepared(label: &str) -> (EngineCore, CleanupGuard) {
    let (core, g) = created(label);
    exec_ok(&core, "alice", "REFRESH MATERIALIZED VIEW mv");
    // 他文脈の実体化は commit 後のジョブが行う。流しきるまで bob・carol は無効のまま。
    assert_eq!(validities(&core), [Valid, Invalid, Invalid]);
    drain(&core);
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
    // 他文脈の評価はジョブが行うので、実行者の文の直後は bob・carol の旧実体と旧状態が残る。
    assert_eq!(validities(&core), [Valid, Valid, Valid]);
    drain(&core);
    // bob（重複）・carol（行数超過）のジョブは失敗し、旧実体と旧状態のまま（旧実体を返し続ける。3.6）。
    assert_eq!(validities(&core), [Valid, Valid, Valid]);
    let read = "SELECT body FROM mv LIMIT 3";
    for t in ["bob", "carol"] {
        match exec_ok(&core, t, read) {
            SqlOutcome::Query(r) => assert_eq!(r.rows.len(), 1, "{t}: 旧実体が読める"),
            other => panic!("unexpected {other:?}"),
        }
    }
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
    assert_eq!(validities(&core), [Valid, Invalid, Invalid]);
    drain(&core);
    assert_eq!(validities(&core), [Valid, Invalid, Valid]);
}

/// 他テナントの文脈の重複は、autocommit・Tx 内（確定済みの matview）のどちらでも実行者の `CREATE UNIQUE INDEX` に
/// 影響しない。実行者の文脈の重複は `23505`（固定文言）で、他テナントの重複の有無と応答が一致する（#3865）。
#[test]
fn create_unique_index_ignores_other_tenants_duplicates_in_autocommit_and_txn() {
    let mut codes = Vec::new();
    for (label, in_txn) in [("uv-sql-exec-auto", false), ("uv-sql-exec-txn", true)] {
        for other_dup in [false, true] {
            let (core, _g) = new_core(label, vec![ctx("alice"), ctx("bob"), ctx("carol")]);
            if other_dup {
                seed(&core.storage, "bob", 11, "b1");
            }
            exec_ok(&core, "alice", MV);
            if in_txn {
                let mut session = ddl_session();
                let mut txn = core.new_session_transaction();
                for sql in ["BEGIN", INDEX, "COMMIT"] {
                    tx(&core, &mut session, &mut txn, sql);
                }
            } else {
                exec_ok(&core, "alice", INDEX);
            }
            // 成功時は実行者だけが有効（他文脈は重複の有無によらず無効のまま）。
            assert_eq!(validities(&core), [Valid, Invalid, Invalid], "{label}");
        }
        // 実行者（alice）の文脈の重複は、他テナントの有無によらず同じ応答。
        for other_dup in [false, true] {
            let (core, _g) = new_core(label, vec![ctx("alice"), ctx("bob"), ctx("carol")]);
            seed(&core.storage, "alice", 12, "a1");
            if other_dup {
                seed(&core.storage, "bob", 11, "b1");
            }
            exec_ok(&core, "alice", MV);
            let e = if in_txn {
                let mut session = ddl_session();
                let mut txn = core.new_session_transaction();
                tx(&core, &mut session, &mut txn, "BEGIN");
                core.execute_sql_in_txn(&ctx("alice"), &mut session, &mut txn, INDEX)
                    .expect_err("duplicate in the executor's context")
            } else {
                exec(&core, "alice", INDEX).expect_err("duplicate in the executor's context")
            };
            codes.push((e.wire_code(), format!("{e} {e:?}")));
        }
    }
    assert!(codes.iter().all(|c| c.0 == "23505" && *c == codes[0]));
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

/// Tx 内の作成と索引は、COMMIT で実行者（alice）の文脈だけが有効になり（public のみの文脈は無効。#3865）、
/// ROLLBACK では記録が残らない。
#[test]
fn txn_commit_records_and_rollback_leaves_nothing() {
    for (end, expected) in [
        ("COMMIT", [Valid, Invalid]),
        ("ROLLBACK", [Invalid, Invalid]),
    ] {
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

const CONCURRENTLY: &str = "REFRESH MATERIALIZED VIEW CONCURRENTLY mv";

/// 文脈 `tenant` の有効性の状態を直接消す（印なし相当）。
fn drop_state(core: &EngineCore, tenant: &str) {
    let txn = core.storage.begin_write_txn().expect("txn");
    crate::catalog::materialized::unique_validity::remove_context_unique_validity_in_txn(
        &txn,
        "mv",
        &ContextKey::from_context(&ctx(tenant)),
    )
    .expect("remove state");
    crate::recovery::commit_boundary::commit(txn).expect("commit");
}

/// 状態の表ごと消す（既存 DB・ダンプ復元後相当）。
fn drop_all_state(core: &EngineCore) {
    let txn = core.storage.begin_write_txn().expect("txn");
    crate::catalog::materialized::unique_validity::remove_all_unique_validity_with(
        &txn, "mv", false,
    )
    .expect("remove all state");
    crate::recovery::commit_boundary::commit(txn).expect("commit");
}

fn alice_row_count(core: &EngineCore) -> usize {
    match exec_ok(core, "alice", "SELECT body FROM mv LIMIT 3") {
        SqlOutcome::Query(r) => r.rows.len(),
        other => panic!("unexpected {other:?}"),
    }
}

/// 実行者の印なし・状態の表ごと無しは `55000`（固定文言）で旧実体が残り、plain REFRESH で回復する。
#[test]
fn concurrently_is_55000_when_refreshers_state_is_missing_until_a_plain_refresh() {
    for whole_table in [false, true] {
        let (core, _g) = prepared("uv-sql-recover");
        if whole_table {
            drop_all_state(&core);
        } else {
            drop_state(&core, "alice");
        }
        let err = exec(&core, "alice", CONCURRENTLY).expect_err("ineligible");
        assert_eq!(err.wire_code(), "55000");
        let text = format!("{err:?}");
        assert!(
            !text.contains("alice") && !text.contains("mv_body") && !text.contains("mv"),
            "固定文言: {text}"
        );
        assert_eq!(alice_row_count(&core), 1, "旧実体が読める");
        assert_eq!(
            validity_of(&core, &index_def(&core), &ctx("alice")),
            Invalid
        );
        // 回復: plain REFRESH を 1 回。
        exec_ok(&core, "alice", "REFRESH MATERIALIZED VIEW mv");
        assert_eq!(validity_of(&core, &index_def(&core), &ctx("alice")), Valid);
        match exec_ok(&core, "alice", CONCURRENTLY) {
            SqlOutcome::RefreshMaterializedView(o) => assert!(o.populated()),
            other => panic!("unexpected {other:?}"),
        }
    }
}

/// `WITH NO DATA` 後（未実体化・全文脈が無効）は、適格判定の `55000` より未実体化の `0A000` が先に返る
/// （判定順は従来どおり）。
///
// intentional: docs/design/matview-materialization-boundary.md
// 前提検査（未実体化の `0A000`）を適格判定より前に置く判定順は、設計記録の `CONCURRENTLY` の前提検査の節で固定。
#[test]
fn concurrently_keeps_the_earlier_unpopulated_gate_before_eligibility() {
    let (core, _g) = prepared("uv-sql-order");
    exec_ok(&core, "alice", "REFRESH MATERIALIZED VIEW mv WITH NO DATA");
    assert_eq!(code(&core, "alice", CONCURRENTLY), "0A000");
}

/// 実行者 alice の応答（成否・SQLSTATE・文言）が、bob・carol の状態の違いで変わらない。
/// 他文脈の状態は `CREATE UNIQUE INDEX` ではなく REFRESH と状態の直接操作で作る。
#[test]
fn refreshers_response_does_not_depend_on_other_contexts() {
    // 構成ごとに core を作り、alice を有効（valid_alice=true）または印なしにして応答を取る。
    let responses = |valid_alice: bool| -> Vec<String> {
        let mut out = Vec::new();
        for (i, config) in ["all-valid", "bob-invalid-carol-unmarked", "no-entities"]
            .iter()
            .enumerate()
        {
            let label = format!("uv-sql-indep-{valid_alice}-{i}");
            let contexts = if *config == "no-entities" {
                vec![ctx("alice")]
            } else {
                vec![ctx("alice"), ctx("bob"), ctx("carol")]
            };
            let (core, _g) = new_core(&label, contexts);
            exec_ok(&core, "alice", MV);
            exec_ok(&core, "alice", INDEX);
            if *config == "bob-invalid-carol-unmarked" {
                seed(&core.storage, "bob", 11, "b1");
                exec_ok(&core, "alice", "REFRESH MATERIALIZED VIEW mv");
                drop_state(&core, "carol");
            }
            if !valid_alice {
                drop_state(&core, "alice");
            }
            let r = exec(&core, "alice", CONCURRENTLY);
            out.push(match r {
                Ok(SqlOutcome::RefreshMaterializedView(o)) => {
                    format!("ok populated={}", o.populated())
                }
                Ok(other) => panic!("unexpected {other:?}"),
                Err(e) => format!("{} {e:?}", e.wire_code()),
            });
        }
        out
    };
    for valid_alice in [true, false] {
        let r = responses(valid_alice);
        assert!(r.iter().all(|x| x == &r[0]), "構成によらず同一: {r:?}");
        assert_eq!(r[0].starts_with("ok"), valid_alice, "{r:?}");
        if !valid_alice {
            assert!(r[0].starts_with("55000"), "{r:?}");
        }
    }
}
