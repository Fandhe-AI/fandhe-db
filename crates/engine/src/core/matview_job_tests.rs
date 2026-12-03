//! 1 文脈の実体化ジョブの本体（TABLE-42 のポインタ。Issue #3940。設計記録:
//! `docs/design/matview-materialization-boundary.md` の 3.4・3.8 節）を、alice・bob・carol の 3 テナントで検証する
//! クレート内テスト。呼び出し元の実行器は未結線（#3941）なので、印を直接立ててからジョブを呼ぶ。
//!
//! 固定すること:
//! - 再確認の 4 条件（定義と世代・`populated`・注入集合・版）ごとに、捨てる理由と印の扱い（比較つきで消す／触らない）
//! - 成功では対象文脈の実体だけが入れ替わり、他テナントのメタ・行・印・有効性がバイト一致のまま残る
//! - 失敗・捨てる経路では旧実体が残り、エラー値は固定のバリアントでテナント名・件数を持たない
//! - 実行者の期限・取り消しがジョブへ効かず、commit 記録は他テナントの Tx を `40001` にしない

use super::matview_job::{
    JobDiscard, JobFailure, MaterializationJob, MaterializationJobOutcome as Outcome,
};
use super::EngineCore;
use crate::catalog::materialized::lineage::{store_lineage_in_txn, MatviewLineage};
use crate::catalog::materialized::materialization_marks::{
    read_mark_in, stamp_pending_mark_in_txn,
};
use crate::catalog::materialized::test_support::{current_rows_table, lineage_of, put_entity_raw};
use crate::catalog::materialized::{ContextKey, MATERIALIZED_VIEWS_TABLE};
use crate::catalog::{ColumnDef, ColumnType, TableSchema};
use crate::kernel::CpuScalarProvider;
use crate::policy::PolicyContext;
use crate::recovery::required_op_id::OperationId;
use crate::result_limits::ResultLimits;
use crate::row_codec::Value;
use crate::sql::allowlist::SqlSurfaceError;
use crate::sql::mode::SessionState;
use crate::storage::{Storage, Visibility};
use crate::test_util::temp_db::{unique_db_path, CleanupGuard};
use redb::{ReadableDatabase as _, ReadableTable as _, TableDefinition};

const MV: &str = "CREATE MATERIALIZED VIEW mv AS SELECT body FROM docs";
const TENANTS: [&str; 3] = ["alice", "bob", "carol"];

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn key(tenant: &str) -> ContextKey {
    ContextKey::from_context(&ctx(tenant))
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
            Value::Text(body.to_string()),
        ],
        &OperationId::parse(&format!("seed-{id}")).expect("operation id"),
    )
    .expect("seed row");
}

/// `injected` の文脈を実体化対象にした core（`None` は注入なし）。各テナントに private 行を 1 件ずつ置く。
fn new_core_with(label: &str, injected: Option<&[&str]>) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(label);
    let storage = Storage::open(&path).expect("open storage");
    storage
        .create_table(&TableSchema::new(
            "docs",
            vec![
                ColumnDef::new("embedding", ColumnType::Vector(2), false),
                ColumnDef::new("body", ColumnType::Text, false),
            ],
        ))
        .expect("create table");
    storage
        .create_table(&TableSchema::new(
            "other",
            vec![
                ColumnDef::new("embedding", ColumnType::Vector(2), false),
                ColumnDef::new("n", ColumnType::BigInt, false),
            ],
        ))
        .expect("create other");
    seed(&storage, "alice", 1, "a1");
    seed(&storage, "bob", 2, "b1");
    seed(&storage, "carol", 3, "c1");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    let core = match injected {
        Some(list) => core.with_materialization_contexts(list.iter().map(|t| ctx(t)).collect()),
        None => core,
    };
    (core, CleanupGuard(path))
}

fn new_core(label: &str) -> (EngineCore, CleanupGuard) {
    new_core_with(label, Some(&TENANTS))
}

fn run(core: &EngineCore, tenant: &str, sql: &str) -> String {
    let mut session = SessionState::default();
    session.allow_ddl();
    match core.execute_sql_in_session(&ctx(tenant), &mut session, sql) {
        Ok(o) => format!("ok {o:?}"),
        Err(e) => format!("err {} {e}", e.wire_code()),
    }
}

fn run_ok(core: &EngineCore, tenant: &str, sql: &str) {
    let out = run(core, tenant, sql);
    assert!(out.starts_with("ok"), "{sql}: {out}");
}

fn tz() -> crate::datetime::SessionTimeZone {
    SessionState::default().time_zone().clone()
}

/// 現行の世代・版で `tenant` の印を立てる。
fn stamp(core: &EngineCore, name: &str, tenant: &str) {
    let lineage = lineage_of(&core.storage, name);
    stamp_at(core, name, lineage, tenant);
}

fn stamp_at(core: &EngineCore, name: &str, lineage: MatviewLineage, tenant: &str) {
    let txn = core.storage.begin_write_txn().expect("writer");
    stamp_pending_mark_in_txn(&txn, name, lineage, &key(tenant), &tz()).expect("stamp");
    crate::recovery::commit_boundary::commit(txn).expect("commit");
}

fn set_lineage(core: &EngineCore, name: &str, lineage: MatviewLineage) {
    let txn = core.storage.begin_write_txn().expect("writer");
    store_lineage_in_txn(&txn, name, lineage).expect("store lineage");
    crate::recovery::commit_boundary::commit(txn).expect("commit");
}

fn job(name: &str, lineage: MatviewLineage, tenant: &str) -> MaterializationJob {
    MaterializationJob {
        name: name.to_string(),
        lineage,
        context: key(tenant),
    }
}

fn mark_exists(core: &EngineCore, name: &str, generation: u64, tenant: &str) -> bool {
    let rt = core.storage.db().begin_read().expect("read");
    read_mark_in(&rt, name, generation, &key(tenant))
        .expect("read mark")
        .is_some()
}

/// 文脈キーのバイト列にテナント名を含む項目だけを (キー, 値) で集める。表が無ければ空。
fn dump_pairs(core: &EngineCore, table: &str, tenant: &str) -> Vec<(Vec<u8>, Vec<u8>)> {
    let rt = core.storage.db().begin_read().expect("read");
    let def: TableDefinition<(&str, &[u8]), &[u8]> = TableDefinition::new(table);
    let Ok(t) = rt.open_table(def) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for e in t.iter().expect("iter") {
        let (k, v) = e.expect("entry");
        let (name, ctx_part) = k.value();
        if ctx_part
            .windows(tenant.len())
            .any(|w| w == tenant.as_bytes())
        {
            let mut kb = name.as_bytes().to_vec();
            kb.extend_from_slice(ctx_part);
            out.push((kb, v.value().to_vec()));
        }
    }
    out
}

fn dump_rows(core: &EngineCore, name: &str, tenant: &str) -> Vec<(Vec<u8>, u64, Vec<u8>)> {
    let rt = core.storage.db().begin_read().expect("read");
    let table_name = current_rows_table(&core.storage, name);
    let def: TableDefinition<(&[u8], u64), &[u8]> = TableDefinition::new(&table_name);
    let Ok(t) = rt.open_table(def) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for e in t.iter().expect("iter") {
        let (k, v) = e.expect("entry");
        let (c, i) = k.value();
        if c.windows(tenant.len()).any(|w| w == tenant.as_bytes()) {
            out.push((c.to_vec(), i, v.value().to_vec()));
        }
    }
    out
}

/// 1 テナントぶんの実体・印・有効性の生の状態（バイト列）。
type RawState = (
    Vec<(Vec<u8>, Vec<u8>)>,
    Vec<(Vec<u8>, u64, Vec<u8>)>,
    Vec<(Vec<u8>, Vec<u8>)>,
    Vec<(Vec<u8>, Vec<u8>)>,
);

fn raw_state(core: &EngineCore, name: &str, tenant: &str) -> RawState {
    (
        dump_pairs(core, "matview_generation_entities", tenant),
        dump_rows(core, name, tenant),
        dump_pairs(core, "matview_materialization_marks", tenant),
        dump_pairs(core, "matview_unique_validity", tenant),
    )
}

fn select(core: &EngineCore, tenant: &str) -> String {
    run(core, tenant, "SELECT body FROM mv")
}

/// alice・bob・carol の実体化済みの mv と、alice の追加行（a2）を用意する。
fn prepared(label: &str) -> (EngineCore, CleanupGuard, MatviewLineage) {
    let (core, g) = new_core(label);
    run_ok(&core, "alice", MV);
    seed(&core.storage, "alice", 10, "a2");
    let lineage = lineage_of(&core.storage, "mv");
    (core, g, lineage)
}

/// 3 テナント: alice の印から起こしたジョブで alice の実体だけが入れ替わり、bob・carol の実体・印・有効性は
/// 前後でバイト一致（SELECT の結果だけで判定しない）。alice の印は消え、表世代が 1 進む。
#[test]
fn materializes_only_the_target_context_and_leaves_other_tenants_byte_identical() {
    let (core, _g, lineage) = prepared("job-3t");
    for t in TENANTS {
        stamp(&core, "mv", t);
    }
    let before_bob = raw_state(&core, "mv", "bob");
    let before_carol = raw_state(&core, "mv", "carol");
    assert!(!before_bob.0.is_empty() && !before_bob.1.is_empty() && !before_bob.2.is_empty());
    let before_sel = (select(&core, "bob"), select(&core, "carol"));
    let a_before = select(&core, "alice");
    assert!(!a_before.contains("a2"), "{a_before}");
    let gen_before = core
        .storage
        .table_generation("mv")
        .expect("table generation");

    let out = core.run_materialization_job(&job("mv", lineage, "alice"));
    assert_eq!(out, Ok(Outcome::Materialized));

    let a_after = select(&core, "alice");
    assert!(
        a_after.contains("a1") && a_after.contains("a2") && !a_after.contains("b1"),
        "{a_after}"
    );
    assert_eq!(before_bob, raw_state(&core, "mv", "bob"));
    assert_eq!(before_carol, raw_state(&core, "mv", "carol"));
    assert_eq!(before_sel, (select(&core, "bob"), select(&core, "carol")));
    assert!(!mark_exists(&core, "mv", lineage.generation, "alice"));
    assert!(mark_exists(&core, "mv", lineage.generation, "bob"));
    assert!(mark_exists(&core, "mv", lineage.generation, "carol"));
    let gen_after = core.storage.table_generation("mv").expect("generation");
    assert_eq!(gen_after, gen_before + 1);
}

/// 縮小: 新しい結果が旧実体より短くても、旧行が残らず読み取りが `CorruptSchema` にならない。
#[test]
fn shrinking_result_does_not_leave_stale_rows() {
    let (core, _g) = new_core("job-shrink");
    seed(&core.storage, "alice", 11, "a2");
    seed(&core.storage, "alice", 12, "a3");
    run_ok(&core, "alice", MV);
    let lineage = lineage_of(&core.storage, "mv");
    let before = select(&core, "alice");
    assert!(before.contains("a3"), "{before}");
    // alice の行を 1 件に減らす（基表を直接作り直す代わりに DELETE）。
    run_ok(&core, "alice", "DELETE FROM docs WHERE id <> 1");
    stamp(&core, "mv", "alice");
    assert_eq!(
        core.run_materialization_job(&job("mv", lineage, "alice")),
        Ok(Outcome::Materialized)
    );
    let after = select(&core, "alice");
    assert!(
        after.starts_with("ok") && after.contains("a1") && !after.contains("a3"),
        "{after}"
    );
}

/// 再確認(1): 定義が無い（DROP 後）。印は（世代・版）が一致すれば比較つきで消え、実体を書かない。
#[test]
fn definition_missing_discards_and_removes_matching_mark() {
    let (core, _g, lineage) = prepared("job-nodef");
    stamp(&core, "mv", "alice");
    stamp(&core, "mv", "bob");
    run_ok(&core, "alice", "DROP MATERIALIZED VIEW mv");
    let out = core.run_materialization_job(&job("mv", lineage, "alice"));
    assert_eq!(out, Ok(Outcome::Discarded(JobDiscard::DefinitionMissing)));
    assert!(!mark_exists(&core, "mv", lineage.generation, "alice"));
    assert!(mark_exists(&core, "mv", lineage.generation, "bob"));
}

/// 再確認(1): 世代が違う。版が一致する印は消え、版が違う印は残る。
#[test]
fn generation_mismatch_removes_only_version_matching_mark() {
    let (core, _g, lineage) = prepared("job-gen");
    stamp(&core, "mv", "alice");
    stamp(&core, "mv", "bob");
    let next = MatviewLineage {
        generation: lineage.generation + 7,
        version: lineage.version,
    };
    set_lineage(&core, "mv", next);
    let before = raw_state(&core, "mv", "carol");
    let out = core.run_materialization_job(&job("mv", lineage, "alice"));
    assert_eq!(out, Ok(Outcome::Discarded(JobDiscard::GenerationMismatch)));
    assert!(!mark_exists(&core, "mv", lineage.generation, "alice"));
    // 版の違うジョブは、同じ世代の印に触らない。
    let newer = MatviewLineage {
        generation: lineage.generation,
        version: lineage.version + 1,
    };
    let out = core.run_materialization_job(&job("mv", newer, "bob"));
    assert_eq!(out, Ok(Outcome::Discarded(JobDiscard::GenerationMismatch)));
    assert!(mark_exists(&core, "mv", lineage.generation, "bob"));
    assert_eq!(before, raw_state(&core, "mv", "carol"));
}

/// 再確認(2): `populated` が偽。印が比較つきで消え、実体を書かない。
#[test]
fn not_populated_discards_and_removes_matching_mark() {
    let (core, _g, _l) = prepared("job-unpop");
    run_ok(&core, "alice", "REFRESH MATERIALIZED VIEW mv WITH NO DATA");
    let lineage = lineage_of(&core.storage, "mv");
    stamp(&core, "mv", "alice");
    let out = core.run_materialization_job(&job("mv", lineage, "alice"));
    assert_eq!(out, Ok(Outcome::Discarded(JobDiscard::NotPopulated)));
    assert!(!mark_exists(&core, "mv", lineage.generation, "alice"));
    assert!(dump_pairs(&core, "matview_generation_entities", "alice").is_empty());
}

/// 再確認(3): 注入集合の外（および注入なし）。印は消え、対象の実体に触れない。
#[test]
fn context_outside_injected_set_is_discarded() {
    let (core, _g) = new_core_with("job-notinj", Some(&["alice", "bob"]));
    run_ok(&core, "alice", MV);
    let lineage = lineage_of(&core.storage, "mv");
    stamp(&core, "mv", "carol");
    stamp(&core, "mv", "bob");
    let carol_before = raw_state(&core, "mv", "carol");
    let out = core.run_materialization_job(&job("mv", lineage, "carol"));
    assert_eq!(out, Ok(Outcome::Discarded(JobDiscard::ContextNotInjected)));
    assert!(!mark_exists(&core, "mv", lineage.generation, "carol"));
    assert!(mark_exists(&core, "mv", lineage.generation, "bob"));
    assert!(dump_pairs(&core, "matview_generation_entities", "carol").is_empty());
    assert!(carol_before.0.is_empty() && carol_before.1.is_empty());

    let (core, _g2) = new_core_with("job-noinj", None);
    run_ok(&core, "alice", MV);
    let lineage = lineage_of(&core.storage, "mv");
    stamp(&core, "mv", "alice");
    let out = core.run_materialization_job(&job("mv", lineage, "alice"));
    assert_eq!(out, Ok(Outcome::Discarded(JobDiscard::ContextNotInjected)));
    assert!(!mark_exists(&core, "mv", lineage.generation, "alice"));
}

/// 再確認(4): 版の不一致。新しい版の印と実体を残し、続けて新しい版のジョブで実体化できる。
#[test]
fn version_mismatch_leaves_newer_mark_and_entity() {
    let (core, _g, lineage) = prepared("job-ver");
    let v2 = MatviewLineage {
        generation: lineage.generation,
        version: lineage.version + 1,
    };
    set_lineage(&core, "mv", v2);
    stamp_at(&core, "mv", v2, "alice");
    let before = raw_state(&core, "mv", "alice");
    let out = core.run_materialization_job(&job("mv", lineage, "alice"));
    assert_eq!(out, Ok(Outcome::Discarded(JobDiscard::VersionMismatch)));
    assert!(mark_exists(&core, "mv", lineage.generation, "alice"));
    assert_eq!(before, raw_state(&core, "mv", "alice"));
    let out = core.run_materialization_job(&job("mv", v2, "alice"));
    assert_eq!(out, Ok(Outcome::Materialized));
    assert!(!mark_exists(&core, "mv", lineage.generation, "alice"));
    assert!(select(&core, "alice").contains("a2"));
}

/// 実体のメタの版がジョブの版より新しい: 書かず、印を残す。
#[test]
fn newer_entity_version_is_not_overwritten() {
    let (core, _g, lineage) = prepared("job-newer");
    put_entity_raw(
        &core.storage,
        "mv",
        lineage.generation,
        lineage.version + 1,
        &ctx("alice"),
        &[vec![Value::Text("newer".to_string())]],
    );
    stamp(&core, "mv", "alice");
    let before = raw_state(&core, "mv", "alice");
    let out = core.run_materialization_job(&job("mv", lineage, "alice"));
    assert_eq!(out, Ok(Outcome::Discarded(JobDiscard::EntityNewer)));
    assert_eq!(before, raw_state(&core, "mv", "alice"));
}

/// 印が無い: 書かない。
#[test]
fn absent_mark_is_discarded_without_writing() {
    let (core, _g, lineage) = prepared("job-nomark");
    let before = raw_state(&core, "mv", "alice");
    let out = core.run_materialization_job(&job("mv", lineage, "alice"));
    assert_eq!(out, Ok(Outcome::Discarded(JobDiscard::MarkAbsent)));
    assert_eq!(before, raw_state(&core, "mv", "alice"));
}

/// 本文の出力列が定義と合わない（基表への `ADD COLUMN`）: 失敗。旧実体と印が残る。
#[test]
fn changed_source_columns_fail_and_keep_old_entity() {
    let (core, _g) = new_core("job-cols");
    run_ok(
        &core,
        "alice",
        "CREATE MATERIALIZED VIEW mv AS SELECT * FROM docs",
    );
    let lineage = lineage_of(&core.storage, "mv");
    run_ok(&core, "alice", "ALTER TABLE docs ADD COLUMN extra TEXT");
    stamp(&core, "mv", "alice");
    let before = raw_state(&core, "mv", "alice");
    let out = core.run_materialization_job(&job("mv", lineage, "alice"));
    assert_eq!(out, Err(JobFailure::ColumnsChanged));
    assert_eq!(before, raw_state(&core, "mv", "alice"));
    assert!(mark_exists(&core, "mv", lineage.generation, "alice"));
}

/// 行数上限の超過: 失敗。旧実体と印が残り、エラー値にテナント名・件数が含まれない。
#[test]
fn row_limit_exceeded_fails_without_disclosure() {
    let (core, _g) = new_core("job-cap");
    run_ok(&core, "alice", MV);
    let lineage = lineage_of(&core.storage, "mv");
    for i in 0..6 {
        seed(&core.storage, "alice", 100 + i, "extra");
    }
    let core = core.with_result_limits(ResultLimits::new(2));
    stamp(&core, "mv", "alice");
    let before = raw_state(&core, "mv", "alice");
    let out = core.run_materialization_job(&job("mv", lineage, "alice"));
    assert_eq!(out, Err(JobFailure::EvaluationFailed));
    let text = format!("{out:?}");
    assert!(
        !text.contains("alice") && !text.contains('7') && !text.contains('6'),
        "{text}"
    );
    assert_eq!(before, raw_state(&core, "mv", "alice"));
    assert!(mark_exists(&core, "mv", lineage.generation, "alice"));
}

/// 実行者の期限・取り消しは掛からない。ガードの後の通常の文は従来どおり `57014` になる。
#[test]
fn caller_interrupt_scope_does_not_affect_the_job() {
    let (core, _g, lineage) = prepared("job-intr");
    stamp(&core, "mv", "alice");
    let guard = crate::interrupt::InterruptScope::install(Box::new(|| {
        Some(crate::interrupt::InterruptReason::ClientGone)
    }));
    let out = core.run_materialization_job(&job("mv", lineage, "alice"));
    assert_eq!(out, Ok(Outcome::Materialized));
    let blocked = select(&core, "alice");
    assert!(blocked.starts_with("err 57014"), "{blocked}");
    drop(guard);
    assert!(select(&core, "alice").contains("a2"));
}

/// SCHEMA 配下: 別テナント（bob）の印は、alice の SCHEMA の matview では注入集合の外として捨てられ、
/// bob の実体を書かない。alice の文脈は実体化される。
#[test]
fn schema_scoped_matview_does_not_materialize_other_tenants_context() {
    let (core, _g) = new_core("job-schema");
    run_ok(&core, "alice", "CREATE SCHEMA s");
    run_ok(
        &core,
        "alice",
        "CREATE TABLE s.sdocs (embedding VECTOR(2), body TEXT)",
    );
    run_ok(
        &core,
        "alice",
        "INSERT INTO s.sdocs (embedding, body) VALUES ('[1.0, 0.0]', 's1') USING OPERATION_ID 'job-schema-1'",
    );
    run_ok(
        &core,
        "alice",
        "CREATE MATERIALIZED VIEW s.mv AS SELECT body FROM s.sdocs",
    );
    let name = {
        let rt = core.storage.db().begin_read().expect("read");
        let t = rt.open_table(MATERIALIZED_VIEWS_TABLE).expect("defs");
        let found = t
            .iter()
            .expect("iter")
            .map(|e| e.expect("entry").0.value().to_string())
            .find(|n| n.starts_with('#'));
        found.expect("schema-scoped matview")
    };
    let lineage = lineage_of(&core.storage, &name);
    stamp(&core, &name, "bob");
    stamp(&core, &name, "alice");
    let out = core.run_materialization_job(&job(&name, lineage, "bob"));
    assert_eq!(out, Ok(Outcome::Discarded(JobDiscard::ContextNotInjected)));
    assert!(!mark_exists(&core, &name, lineage.generation, "bob"));
    assert!(dump_pairs(&core, "matview_generation_entities", "bob").is_empty());
    let out = core.run_materialization_job(&job(&name, lineage, "alice"));
    assert_eq!(out, Ok(Outcome::Materialized));
}

fn step<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut crate::sql::transaction::SessionTransaction<'a>,
    who: &str,
    sql: &str,
) -> Result<(), SqlSurfaceError> {
    core.execute_sql_in_txn(&ctx(who), session, txn, sql)
        .map(|_| ())
}

/// commit 記録: ジョブの commit は拒否されず、他テナント（bob）の明示 Tx の後続の書き込みを `40001` にしない
/// （DDL ではなく alice の `Private` の行足跡として積むため）。
#[test]
fn job_commit_does_not_serialize_fail_other_tenants_transactions() {
    let (core, _g, lineage) = prepared("job-40001");
    stamp(&core, "mv", "alice");
    let mut bob_session = SessionState::default();
    let mut bob_txn = core.new_session_transaction();
    step(&core, &mut bob_session, &mut bob_txn, "bob", "BEGIN").expect("begin");
    step(
        &core,
        &mut bob_session,
        &mut bob_txn,
        "bob",
        "SELECT body FROM mv",
    )
    .expect("bob reads mv");

    let out = core.run_materialization_job(&job("mv", lineage, "alice"));
    assert_eq!(out, Ok(Outcome::Materialized));

    let r = step(
        &core,
        &mut bob_session,
        &mut bob_txn,
        "bob",
        "INSERT INTO other (id, embedding, n) VALUES (1, '[1.0, 0.0]', 1) USING OPERATION_ID 'job-40001-bob'",
    );
    assert!(
        !matches!(r, Err(SqlSurfaceError::SerializationFailure)),
        "{r:?}"
    );
    step(&core, &mut bob_session, &mut bob_txn, "bob", "COMMIT").expect("bob commit");
}

/// 対照: 同じテナント（alice）の明示 Tx は、mv を読んだあとにジョブが commit すると `40001` になる（mv は
/// 読み取り集合に入る）。偽陽性はそのテナント内に閉じ、上のテストのとおり bob には波及しない。
#[test]
fn same_tenant_transaction_observation_is_pinned() {
    let (core, _g, lineage) = prepared("job-40001-own");
    stamp(&core, "mv", "alice");
    let mut session = SessionState::default();
    let mut txn = core.new_session_transaction();
    step(&core, &mut session, &mut txn, "alice", "BEGIN").expect("begin");
    step(
        &core,
        &mut session,
        &mut txn,
        "alice",
        "SELECT body FROM mv",
    )
    .expect("read mv");
    assert_eq!(
        core.run_materialization_job(&job("mv", lineage, "alice")),
        Ok(Outcome::Materialized)
    );
    let r = step(
        &core,
        &mut session,
        &mut txn,
        "alice",
        "INSERT INTO other (id, embedding, n) VALUES (1, '[1.0, 0.0]', 1) USING OPERATION_ID 'job-40001-alice'",
    );
    assert!(
        matches!(r, Err(SqlSurfaceError::SerializationFailure)),
        "{r:?}"
    );
}
