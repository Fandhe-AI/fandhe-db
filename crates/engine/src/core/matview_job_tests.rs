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
use crate::catalog::materialized::test_support::{
    current_rows_table, lineage_of, put_entity_raw, revert_to_legacy_layout,
    revert_to_pre_keyed_layout,
};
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

pub(super) const MV: &str = "CREATE MATERIALIZED VIEW mv AS SELECT body FROM docs";
pub(super) const TENANTS: [&str; 3] = ["alice", "bob", "carol"];

pub(super) fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

pub(super) fn key(tenant: &str) -> ContextKey {
    ContextKey::from_context(&ctx(tenant))
}

pub(super) fn seed(storage: &Storage, tenant: &str, id: u64, body: &str) {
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
pub(super) fn new_core_with(label: &str, injected: Option<&[&str]>) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(label);
    let storage = seeded_storage(&path);
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    let core = match injected {
        Some(list) => core.with_materialization_contexts(list.iter().map(|t| ctx(t)).collect()),
        None => core,
    };
    (core, CleanupGuard(path))
}

/// 基表 `docs`・`other` と、各テナントの private 行 1 件を持つ storage。
pub(super) fn seeded_storage(path: &std::path::Path) -> Storage {
    let storage = Storage::open(path).expect("open storage");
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
    storage
}

pub(super) fn new_core(label: &str) -> (EngineCore, CleanupGuard) {
    new_core_with(label, Some(&TENANTS))
}

pub(super) fn run(core: &EngineCore, tenant: &str, sql: &str) -> String {
    let mut session = SessionState::default();
    session.allow_ddl();
    match core.execute_sql_in_session(&ctx(tenant), &mut session, sql) {
        Ok(o) => format!("ok {o:?}"),
        Err(e) => format!("err {} {e}", e.wire_code()),
    }
}

pub(super) fn run_ok(core: &EngineCore, tenant: &str, sql: &str) {
    let out = run(core, tenant, sql);
    assert!(out.starts_with("ok"), "{sql}: {out}");
}

pub(super) fn tz() -> crate::datetime::SessionTimeZone {
    SessionState::default().time_zone().clone()
}

/// 現行の世代・版で `tenant` の印を立てる。
pub(super) fn stamp(core: &EngineCore, name: &str, tenant: &str) {
    let lineage = lineage_of(&core.storage, name);
    stamp_at(core, name, lineage, tenant);
}

pub(super) fn stamp_at(core: &EngineCore, name: &str, lineage: MatviewLineage, tenant: &str) {
    let txn = core.storage.begin_write_txn().expect("writer");
    stamp_pending_mark_in_txn(&txn, name, lineage, &key(tenant), &tz()).expect("stamp");
    crate::recovery::commit_boundary::commit(txn).expect("commit");
}

pub(super) fn set_lineage(core: &EngineCore, name: &str, lineage: MatviewLineage) {
    let txn = core.storage.begin_write_txn().expect("writer");
    store_lineage_in_txn(&txn, name, lineage).expect("store lineage");
    crate::recovery::commit_boundary::commit(txn).expect("commit");
}

pub(super) fn job(name: &str, lineage: MatviewLineage, tenant: &str) -> MaterializationJob {
    MaterializationJob {
        name: name.to_string(),
        lineage,
        context: key(tenant),
    }
}

pub(super) fn mark_exists(core: &EngineCore, name: &str, generation: u64, tenant: &str) -> bool {
    let rt = core.storage.db().begin_read().expect("read");
    read_mark_in(&rt, name, generation, &key(tenant))
        .expect("read mark")
        .is_some()
}

/// 文脈キーのバイト列にテナント名を含む項目だけを (キー, 値) で集める。表が無ければ空。
pub(super) fn dump_pairs(core: &EngineCore, table: &str, tenant: &str) -> Vec<(Vec<u8>, Vec<u8>)> {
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

pub(super) fn dump_rows(
    core: &EngineCore,
    name: &str,
    tenant: &str,
) -> Vec<(Vec<u8>, u64, Vec<u8>)> {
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
pub(super) type RawState = (
    Vec<(Vec<u8>, Vec<u8>)>,
    Vec<(Vec<u8>, u64, Vec<u8>)>,
    Vec<(Vec<u8>, Vec<u8>)>,
    Vec<(Vec<u8>, Vec<u8>)>,
);

pub(super) fn raw_state(core: &EngineCore, name: &str, tenant: &str) -> RawState {
    (
        dump_pairs(core, "matview_generation_entities", tenant),
        dump_rows(core, name, tenant),
        dump_pairs(core, "matview_materialization_marks", tenant),
        dump_pairs(core, "matview_unique_validity", tenant),
    )
}

pub(super) fn select(core: &EngineCore, tenant: &str) -> String {
    run(core, tenant, "SELECT body FROM mv")
}

/// alice・bob・carol の実体化済みの mv と、alice の追加行（a2）を用意する。
pub(super) fn prepared(label: &str) -> (EngineCore, CleanupGuard, MatviewLineage) {
    let (core, g) = new_core(label);
    run_ok(&core, "alice", MV);
    // bob・carol の実体は commit 後のジョブが書く（Issue #3944）。流しきって「実体化済み」にする。
    core.drain_materialization_jobs_for_test(10_000);
    seed(&core.storage, "alice", 10, "a2");
    let lineage = lineage_of(&core.storage, "mv");
    (core, g, lineage)
}

/// 3 テナント: alice の印から起こしたジョブで alice の実体だけが入れ替わり、bob・carol の実体・印・有効性は
/// 前後でバイト一致（SELECT の結果だけで判定しない）。alice の印は消え、表世代が 1 進む。
#[test]
fn materializes_only_the_target_context_and_leaves_other_tenants_byte_identical() {
    let (core, _g) = new_core("job-3t");
    run_ok(&core, "alice", MV);
    // UNIQUE 索引を宣言して全文脈を再実体化し、3 文脈とも一意性の有効性の記録を持たせる。
    run_ok(&core, "alice", "CREATE UNIQUE INDEX mv_body ON mv (body)");
    run_ok(&core, "alice", "REFRESH MATERIALIZED VIEW mv");
    // REFRESH が積んだ他文脈のジョブ（#3943）を流しきり、3 文脈とも新しい版の実体・有効性にそろえる。
    core.drain_materialization_jobs_for_test(10_000);
    seed(&core.storage, "alice", 10, "a2");
    let lineage = lineage_of(&core.storage, "mv");
    for t in TENANTS {
        stamp(&core, "mv", t);
    }
    let before_bob = raw_state(&core, "mv", "bob");
    let before_carol = raw_state(&core, "mv", "carol");
    for before in [&before_bob, &before_carol] {
        assert!(
            !before.0.is_empty() && !before.1.is_empty() && !before.2.is_empty(),
            "meta, rows and marks must exist"
        );
        assert!(!before.3.is_empty(), "unique validity must exist");
    }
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
    assert!(
        !raw_state(&core, "mv", "alice").3.is_empty(),
        "the replaced context records its own validity again"
    );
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
    let gen_before = core.storage.table_generation("mv").expect("generation");
    let out = core.run_materialization_job(&job("mv", lineage, "alice"));
    assert_eq!(out, Ok(Outcome::Discarded(JobDiscard::NotPopulated)));
    // 印を消す捨て方でも表世代は進めない。
    assert_eq!(
        core.storage.table_generation("mv").expect("generation"),
        gen_before
    );
    assert!(!mark_exists(&core, "mv", lineage.generation, "alice"));
    // 新しい世代には実体を書かない（旧世代の実体は掃除ジョブまで物理的に残る。Issue #3948）。
    let mut new_prefix = b"mv".to_vec();
    new_prefix.extend_from_slice(&lineage.generation.to_be_bytes());
    assert!(!dump_pairs(&core, "matview_generation_entities", "alice")
        .iter()
        .any(|(k, _)| k.starts_with(&new_prefix)));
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
    let gen_before = core.storage.table_generation("mv").expect("generation");
    let out = core.run_materialization_job(&job("mv", lineage, "alice"));
    assert_eq!(out, Ok(Outcome::Discarded(JobDiscard::MarkAbsent)));
    assert_eq!(
        core.storage.table_generation("mv").expect("generation"),
        gen_before
    );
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
    assert!(r.is_ok(), "{r:?}");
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

/// 旧レイアウトが帰属待ちの状態（定義は v2・実体は旧レイアウト・記録なし）: ジョブは書かずに
/// `LegacyLayoutPending` で失敗にし、印と各文脈の旧実体の読み取りが残る。
#[test]
fn pending_legacy_layout_fails_without_writing() {
    let (core, _g, lineage) = prepared("job-pending");
    let rows: Vec<(PolicyContext, [Vec<Value>; 1])> =
        [("alice", "a1"), ("bob", "b1"), ("carol", "c1")]
            .iter()
            .map(|(t, b)| (ctx(t), [vec![Value::Text((*b).to_string())]]))
            .collect();
    let entries: Vec<(&PolicyContext, &[Vec<Value>])> =
        rows.iter().map(|(c, r)| (c, &r[..])).collect();
    revert_to_pre_keyed_layout(&core.storage, "mv", &entries);
    let lineage = MatviewLineage {
        generation: lineage.generation,
        version: lineage_of(&core.storage, "mv").version,
    };
    stamp(&core, "mv", "alice");
    let before_meta = dump_pairs(&core, "matview_entities", "bob");
    let before = select(&core, "bob");
    assert!(before.contains("b1"), "{before}");
    let out = core.run_materialization_job(&job("mv", lineage, "alice"));
    assert_eq!(out, Err(JobFailure::LegacyLayoutPending));
    assert!(mark_exists(&core, "mv", lineage.generation, "alice"));
    assert!(dump_pairs(&core, "matview_generation_entities", "alice").is_empty());
    assert_eq!(before_meta, dump_pairs(&core, "matview_entities", "bob"));
    assert_eq!(before, select(&core, "bob"));
}

/// 帰属済みの旧レイアウト（開き直しの移行後）: ジョブは対象文脈の旧メタ・旧行だけを消して世代つきの実体へ
/// 入れ替え、他の文脈は旧レイアウトのまま自分の行を読める。
#[test]
fn attributed_legacy_layout_replaces_only_the_target_context() {
    let path = unique_db_path("job-attributed");
    let _g = CleanupGuard(path.clone());
    {
        let core = EngineCore::from_storage(seeded_storage(&path), Box::new(CpuScalarProvider))
            .with_materialization_contexts(TENANTS.map(ctx).to_vec());
        run_ok(&core, "alice", MV);
        let rows: Vec<(PolicyContext, [Vec<Value>; 1])> =
            [("alice", "a1"), ("bob", "b1"), ("carol", "c1")]
                .iter()
                .map(|(t, b)| (ctx(t), [vec![Value::Text((*b).to_string())]]))
                .collect();
        let entries: Vec<(&PolicyContext, &[Vec<Value>])> =
            rows.iter().map(|(c, r)| (c, &r[..])).collect();
        revert_to_legacy_layout(&core.storage, "mv", &entries);
    }
    let core = EngineCore::from_storage(
        Storage::open(&path).expect("reopen"),
        Box::new(CpuScalarProvider),
    )
    .with_materialization_contexts(TENANTS.map(ctx).to_vec());
    seed(&core.storage, "alice", 10, "a2");
    let lineage = lineage_of(&core.storage, "mv");
    assert!(
        lineage.generation != 0,
        "the migration attributed a generation"
    );
    stamp(&core, "mv", "alice");
    let before_bob = dump_pairs(&core, "matview_entities", "bob");
    let before_carol = dump_pairs(&core, "matview_entities", "carol");
    assert!(!before_bob.is_empty() && !before_carol.is_empty());
    assert!(!dump_pairs(&core, "matview_entities", "alice").is_empty());

    let out = core.run_materialization_job(&job("mv", lineage, "alice"));
    assert_eq!(out, Ok(Outcome::Materialized));
    assert!(dump_pairs(&core, "matview_entities", "alice").is_empty());
    assert_eq!(before_bob, dump_pairs(&core, "matview_entities", "bob"));
    assert_eq!(before_carol, dump_pairs(&core, "matview_entities", "carol"));
    let a = select(&core, "alice");
    assert!(a.contains("a1") && a.contains("a2"), "{a}");
    let b = select(&core, "bob");
    assert!(b.contains("b1") && !b.contains("a1"), "{b}");
    let c = select(&core, "carol");
    assert!(c.contains("c1") && !c.contains("a1"), "{c}");
}

/// Private を許さない（Public だけの）文脈の読み手も、自分の実体を書き換えるジョブの commit で `40001` になる
/// （足跡は可視性の許可に依らず、文脈のテナントの読み手に可視。他テナントには不可視は別のテストで固定）。
#[test]
fn public_only_reader_is_failed_by_its_own_context_job() {
    let path = unique_db_path("job-public-only");
    let _g = CleanupGuard(path.clone());
    let public_only =
        PolicyContext::with_visibilities("pubco", [Visibility::Public]).expect("valid tenant");
    let core = EngineCore::from_storage(seeded_storage(&path), Box::new(CpuScalarProvider))
        .with_materialization_contexts(vec![ctx("alice"), public_only.clone()]);
    run_ok(&core, "alice", MV);
    core.drain_materialization_jobs_for_test(10_000);
    let lineage = lineage_of(&core.storage, "mv");
    let txn_key = ContextKey::from_context(&public_only);
    {
        let txn = core.storage.begin_write_txn().expect("writer");
        stamp_pending_mark_in_txn(&txn, "mv", lineage, &txn_key, &tz()).expect("stamp");
        crate::recovery::commit_boundary::commit(txn).expect("commit");
    }
    let mut session = SessionState::default();
    let mut txn = core.new_session_transaction();
    core.execute_sql_in_txn(&public_only, &mut session, &mut txn, "BEGIN")
        .expect("begin");
    let _ = core.execute_sql_in_txn(&public_only, &mut session, &mut txn, "SELECT body FROM mv");
    let out = core.run_materialization_job(&MaterializationJob {
        name: "mv".to_string(),
        lineage,
        context: txn_key,
    });
    assert_eq!(out, Ok(Outcome::Materialized));
    let r = core.execute_sql_in_txn(
        &public_only,
        &mut session,
        &mut txn,
        "INSERT INTO other (id, embedding, n) VALUES (1, '[1.0, 0.0]', 1) USING OPERATION_ID 'job-pubco'",
    );
    assert!(
        matches!(r, Err(SqlSurfaceError::SerializationFailure)),
        "{r:?}"
    );
}

const TS_MV: &str =
    "CREATE MATERIALIZED VIEW tsmv AS SELECT body FROM tsdocs WHERE ts >= '2026-01-01 00:30:00'";
/// 2026-01-01 00:00:00 UTC（1970 起点マイクロ秒）。
const TS_2026_UTC_US: i64 = 1_767_225_600_000_000;
const HOUR_US: i64 = 3_600_000_000;

/// 各テナントに 00:00Z・01:00Z の 2 行（本文 `<tenant>-0`・`<tenant>-1`）を持つ `tsdocs` を足す。
fn seed_tsdocs(core: &EngineCore) {
    core.storage
        .create_table(&TableSchema::new(
            "tsdocs",
            vec![
                ColumnDef::new("embedding", ColumnType::Vector(2), false),
                ColumnDef::new("ts", ColumnType::TimestampTz, false),
                ColumnDef::new("body", ColumnType::Text, false),
            ],
        ))
        .expect("create tsdocs");
    for (n, t) in TENANTS.iter().enumerate() {
        for h in 0..2_i64 {
            let id = 100 + n as u64 * 10 + h as u64;
            crate::tenant::insert_typed_row(
                &core.storage,
                "tsdocs",
                &ctx(t),
                id,
                Visibility::Private,
                &[
                    Value::Vector(vec![id as f32, 0.0]),
                    Value::TimestampTz(TS_2026_UTC_US + h * HOUR_US),
                    Value::Text(format!("{t}-{h}")),
                ],
                &OperationId::parse(&format!("seed-ts-{id}")).expect("operation id"),
            )
            .expect("seed ts row");
        }
    }
}

fn tokyo() -> crate::datetime::SessionTimeZone {
    crate::datetime::SessionTimeZone::parse_setting("Asia/Tokyo").expect("tokyo")
}

fn stamp_with(core: &EngineCore, name: &str, tenant: &str, tz: &crate::datetime::SessionTimeZone) {
    let lineage = lineage_of(&core.storage, name);
    let txn = core.storage.begin_write_txn().expect("writer");
    stamp_pending_mark_in_txn(&txn, name, lineage, &key(tenant), tz).expect("stamp");
    crate::recovery::commit_boundary::commit(txn).expect("commit");
}

fn run_tsmv(core: &EngineCore, tenant: &str, tz: &crate::datetime::SessionTimeZone) -> String {
    stamp_with(core, "tsmv", tenant, tz);
    let lineage = lineage_of(&core.storage, "tsmv");
    let out = core.run_materialization_job(&job("tsmv", lineage, tenant));
    assert_eq!(out, Ok(Outcome::Materialized));
    run(core, tenant, "SELECT body FROM tsmv")
}

fn rows_of(body: &[&str]) -> String {
    let rows: Vec<String> = body
        .iter()
        .map(|b| format!("ResultRow {{ id: 0, score: 0.0, cells: [Text(\"{b}\")] }}"))
        .collect();
    format!(
        "ok Query(QueryResult {{ columns: [Scalar {{ name: \"body\", ty: Text }}], rows: [{}] }})",
        rows.join(", ")
    )
}

/// ジョブの評価区間は専用スレッドの既定値（UTC）で束縛し、呼び出し元スレッドの TimeZone を持ち込まない
/// （印が Tokyo でも同じ。印で束縛するかは未決。Issue #4413）。
#[test]
fn job_binds_literals_by_utc_regardless_of_the_callers_thread_local() {
    let (core, _g) = new_core("job-tz-observe");
    seed_tsdocs(&core);
    run_ok(&core, "alice", TS_MV);
    core.drain_materialization_jobs_for_test(10_000);
    assert_eq!(
        run(&core, "bob", "SELECT body FROM tsmv"),
        rows_of(&["bob-1"])
    );
    assert_eq!(run_tsmv(&core, "bob", &tokyo()), rows_of(&["bob-1"]));
    let scoped = {
        let _tz = crate::datetime::SessionTimeZoneScope::enter(tokyo());
        run_tsmv(&core, "bob", &tokyo())
    };
    assert_eq!(scoped, rows_of(&["bob-1"]));
    // 呼び出し元のスコープは区間を出ても Tokyo のまま戻る。
    let _tz = crate::datetime::SessionTimeZoneScope::enter(tokyo());
    assert_eq!(run_tsmv(&core, "bob", &tokyo()), rows_of(&["bob-1"]));
    assert_eq!(
        format!("{:?}", crate::datetime::current_session_time_zone()),
        format!("{:?}", tokyo())
    );
}

/// bob の基表に 2 行（b1・b2）と（`policy` なら）`body = 'b1'` のポリシーを置き、`limit` 行を上限にした core。
fn rls_world(label: &str, limit: usize, policy: bool) -> (EngineCore, CleanupGuard) {
    let (core, g) = new_core(label);
    let limits = super::matview_executor::MaterializationJobLimits::new(
        limit,
        std::time::Duration::from_secs(60),
        0,
        std::time::Duration::ZERO,
    )
    .expect("limits");
    let core = core.with_materialization_job_limits(limits);
    seed(&core.storage, "bob", 20, "b2");
    if policy {
        for sql in [
            "ALTER TABLE docs ENABLE ROW LEVEL SECURITY",
            "CREATE POLICY p ON docs AS PERMISSIVE FOR ALL USING (body = 'b1')",
        ] {
            run_ok(&core, "bob", sql);
        }
    }
    (core, g)
}

/// 呼び出し元スレッドの row_security・ロール・TimeZone の束縛はジョブへ届かず、区間を出ると元に戻る
/// （成功・失敗のどちらでも。Issue #4413）。
#[test]
fn caller_row_security_and_role_scope_do_not_reach_the_job() {
    use crate::sql::policy_applicability::{current_policy_role, current_row_security};
    let run_dirty = |core: &EngineCore| {
        stamp(core, "mv", "bob");
        let lineage = lineage_of(&core.storage, "mv");
        let _rs = crate::sql::policy_applicability::RowSecurityScope::enter(false, Some(77));
        let _tz = crate::datetime::SessionTimeZoneScope::enter(tokyo());
        let out = core.run_materialization_job(&job("mv", lineage, "bob"));
        // 呼び出しの後も汚したスコープのまま。
        assert!(!current_row_security());
        assert_eq!(current_policy_role(), Some(77));
        assert_eq!(
            format!("{:?}", crate::datetime::current_session_time_zone()),
            format!("{:?}", tokyo())
        );
        out
    };

    // 成功: bob の実体は自分のポリシーで絞られた行だけ。
    let (core, _g) = rls_world("job-scope-ok", usize::MAX, true);
    run_ok(&core, "alice", MV);
    assert_eq!(run_dirty(&core), Ok(Outcome::Materialized));
    assert_eq!(run(&core, "bob", "SELECT body FROM mv"), rows_of(&["b1"]));

    // 失敗（行数上限の超過）でも、スコープは戻る。
    let (core, _g) = rls_world("job-scope-fail", 1, false);
    run_ok(&core, "alice", MV);
    assert!(run_dirty(&core).is_err());
}
