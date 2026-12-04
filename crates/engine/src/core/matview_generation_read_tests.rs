//! matview の実体のキーへの世代の組み込みと、読み取りの世代限定（TABLE-42。Issue #3937）を、SQL の production 経路
//! （`EngineCore::execute_sql_in_session`）と alice・bob・carol の 3 テナントで検証するクレート内テスト。
//!
//! 固定すること:
//! - 各文脈は自分の世代・文脈キーの実体だけを読み、他テナントの実体の有無・件数で応答が変わらない
//! - 世代が違う実体・`populated` 偽の下の実体は、物理的に残っていても読まれず、全テナントで同一の固定文言の
//!   `55000` になる。世代の導入前（v1）の実体は旧レイアウトから読み取り専用で読める（Issue #3938）
//! - 世代の導入前の DB への実体の書き込み（`REFRESH ... WITH DATA`）は固定文言の `XX000` で、テナント名・件数・世代を含まない。
//!   `WITH NO DATA` と DROP は通り、旧レイアウトが消える
//!
//! 部品は `catalog::materialized::test_support`（古い世代の残置・旧形式への巻き戻しを再現する）。

use super::EngineCore;
use crate::catalog::materialized::test_support::{
    lineage_of, put_entity_raw, remove_context_meta_raw, revert_to_legacy_layout,
};
use crate::catalog::{ColumnDef, ColumnType, TableSchema};
use crate::kernel::CpuScalarProvider;
use crate::policy::PolicyContext;
use crate::recovery::required_op_id::OperationId;
use crate::row_codec::Value;
use crate::sql::mode::SessionState;
use crate::storage::{Storage, Visibility};
use crate::test_util::temp_db::{unique_db_path, CleanupGuard};
use redb::{ReadableDatabase as _, TableHandle as _};

const MV: &str = "CREATE MATERIALIZED VIEW mv AS SELECT body FROM docs";
const TENANTS: [&str; 3] = ["alice", "bob", "carol"];

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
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

/// alice・bob・carol に private 行を 1 件ずつ置き、3 文脈を実体化対象にした core。
fn new_core(label: &str) -> (EngineCore, CleanupGuard) {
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
        .with_materialization_contexts(TENANTS.map(ctx).to_vec());
    (core, CleanupGuard(path))
}

/// 応答を `ok <debug>` または `err <wire_code> <文言>` の文字列にする（場面間の比較用）。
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

fn read_all(core: &EngineCore) -> [String; 3] {
    TENANTS.map(|t| run(core, t, "SELECT body FROM mv"))
}

fn rows_tables(core: &EngineCore) -> Vec<String> {
    let rt = core.storage.db().begin_read().expect("read");
    rt.list_tables()
        .expect("list")
        .map(|t| t.name().to_string())
        .filter(|n| n.starts_with("matview_rows/"))
        .collect()
}

#[test]
fn each_tenant_reads_only_its_own_entity_of_the_current_generation() {
    let (core, _g) = new_core("gen-read-own");
    run_ok(&core, "alice", MV);
    core.drain_materialization_jobs_for_test(10_000);
    let [a, b, c] = read_all(&core);
    assert!(
        a.contains("a1") && !a.contains("b1") && !a.contains("c1"),
        "{a}"
    );
    assert!(
        b.contains("b1") && !b.contains("a1") && !b.contains("c1"),
        "{b}"
    );
    assert!(
        c.contains("c1") && !c.contains("a1") && !c.contains("b1"),
        "{c}"
    );
    // 行表は世代つきの名前だけ（旧レイアウトの名前を作らない）。
    let generation = lineage_of(&core.storage, "mv").generation;
    assert_eq!(
        rows_tables(&core),
        vec![format!("matview_rows/mv/{generation}")]
    );
}

#[test]
fn other_tenants_entities_do_not_change_what_alice_observes() {
    let (core_all, _ga) = new_core("gen-obs-all");
    run_ok(&core_all, "alice", MV);
    core_all.drain_materialization_jobs_for_test(10_000);
    let (core_alone, _gb) = new_core("gen-obs-alone");
    run_ok(&core_alone, "alice", MV);
    core_alone.drain_materialization_jobs_for_test(10_000);
    // bob の実体を消し、carol の基表の行を増やす（実体は古いまま）。alice の観測は変わらない。
    remove_context_meta_raw(&core_alone.storage, "mv", &ctx("bob"));
    seed(&core_alone.storage, "carol", 30, "c2");
    seed(&core_alone.storage, "carol", 31, "c3");
    let before = read_all(&core_all);
    let after = read_all(&core_alone);
    assert_eq!(before[0], after[0]);
    // 実体を消された bob は未実体化（55000）で、carol は実体のまま。
    assert!(after[1].starts_with("err 55000"), "{}", after[1]);
    assert_eq!(before[2], after[2]);
}

// intentional: docs/design/matview-materialization-boundary.md
// 3.6 の表（未実体化・世代不一致・populated 偽は固定文言の 55000）
#[test]
fn a_leftover_entity_of_an_older_generation_is_not_read_by_any_tenant() {
    let (core, _g) = new_core("gen-leftover");
    run_ok(&core, "alice", MV);
    core.drain_materialization_jobs_for_test(10_000);
    let old_generation = lineage_of(&core.storage, "mv").generation;
    run_ok(&core, "alice", "DROP MATERIALIZED VIEW mv");
    run_ok(
        &core,
        "alice",
        "CREATE MATERIALIZED VIEW mv AS SELECT body FROM docs WITH NO DATA",
    );
    let clean = read_all(&core);
    assert!(
        clean.iter().all(|o| o.starts_with("err 55000")),
        "{clean:?}"
    );
    // 掃除の済んでいない旧世代の実体を、alice だけ・全員で残しても、応答は 1 字も変わらない。
    put_entity_raw(
        &core.storage,
        "mv",
        old_generation,
        1,
        &ctx("alice"),
        &[vec![Value::Text("a1".to_string())]],
    );
    assert_eq!(read_all(&core), clean);
    for who in ["bob", "carol"] {
        put_entity_raw(
            &core.storage,
            "mv",
            old_generation,
            1,
            &ctx(who),
            &[vec![Value::Text(format!("{who}-old"))]],
        );
    }
    assert_eq!(read_all(&core), clean);
    // 現行の世代を実体化すれば、現行の世代の実体だけが読める（旧世代の実体は混ざらない）。
    run_ok(&core, "alice", "REFRESH MATERIALIZED VIEW mv");
    // 他文脈の実体は commit 後のジョブが書く（#3943）。流しきるまで bob・carol は未実体化の 55000。
    let [_, b0, c0] = read_all(&core);
    assert!(
        b0.starts_with("err 55000") && c0.starts_with("err 55000"),
        "{b0} {c0}"
    );
    core.drain_materialization_jobs_for_test(10_000);
    let [a, b, c] = read_all(&core);
    assert!(a.contains("a1") && !a.contains("old"), "{a}");
    assert!(b.contains("b1") && !b.contains("old"), "{b}");
    assert!(c.contains("c1") && !c.contains("old"), "{c}");
}

// intentional: docs/design/matview-materialization-boundary.md
// 3.6 の表（未実体化・世代不一致・populated 偽は固定文言の 55000）
#[test]
fn an_unpopulated_definition_hides_a_current_generation_entity_from_every_tenant() {
    let (core, _g) = new_core("gen-unpopulated");
    run_ok(&core, "alice", MV);
    core.drain_materialization_jobs_for_test(10_000);
    run_ok(&core, "alice", "REFRESH MATERIALIZED VIEW mv WITH NO DATA");
    let clean = read_all(&core);
    assert!(
        clean.iter().all(|o| o.starts_with("err 55000")),
        "{clean:?}"
    );
    // 現行の世代へ実体が残っていても（部品で再現）、`populated` を先に見るので全文脈で同じ応答。
    let generation = lineage_of(&core.storage, "mv").generation;
    for who in TENANTS {
        put_entity_raw(
            &core.storage,
            "mv",
            generation,
            1,
            &ctx(who),
            &[vec![Value::Text(format!("{who}-row"))]],
        );
    }
    assert_eq!(read_all(&core), clean);
}

#[test]
fn a_pre_generation_database_is_read_only_readable_and_hides_other_tenants_holdings() {
    // 旧実体を持つのが alice だけの場面と、全員の場面で、各テナントの応答は自分の旧実体の有無だけで決まる
    // （他テナントの有無・件数に依存しない）。持つ文脈は旧実体を読み、持たない文脈は固定文言の `55000`。
    let observe = |label: &str, holders: &[&str]| -> [String; 3] {
        let (core, _g) = new_core(label);
        run_ok(&core, "alice", MV);
        core.drain_materialization_jobs_for_test(10_000);
        let contexts: Vec<PolicyContext> = holders.iter().map(|t| ctx(t)).collect();
        let rows = [vec![Value::Text("legacy".to_string())]];
        let entries: Vec<(&PolicyContext, &[Vec<Value>])> =
            contexts.iter().map(|c| (c, &rows[..])).collect();
        revert_to_legacy_layout(&core.storage, "mv", &entries);
        read_all(&core)
    };
    let only_alice = observe("gen-legacy-one", &["alice"]);
    let everyone = observe("gen-legacy-all", &["alice", "bob", "carol"]);
    assert!(only_alice[0].starts_with("ok") && only_alice[0].contains("legacy"));
    assert_eq!(only_alice[0], everyone[0]);
    assert!(only_alice[1].starts_with("err 55000"), "{only_alice:?}");
    assert_eq!(only_alice[1], only_alice[2]);
    assert!(everyone.iter().all(|o| o == &everyone[0]), "{everyone:?}");
}

#[test]
fn writing_entities_into_a_pre_generation_database_fails_closed_without_disclosure() {
    let (core, _g) = new_core("gen-legacy-write");
    run_ok(&core, "alice", MV);
    core.drain_materialization_jobs_for_test(10_000);
    let rows = [vec![Value::Text("legacy".to_string())]];
    revert_to_legacy_layout(&core.storage, "mv", &[(&ctx("alice"), &rows[..])]);
    for who in TENANTS {
        let out = run(&core, who, "REFRESH MATERIALIZED VIEW mv");
        assert!(out.starts_with("err XX000"), "{who}: {out}");
        for secret in ["alice", "bob", "carol", "legacy", "generation "] {
            assert!(!out.contains(secret), "{who}: {out}");
        }
    }
    // 失敗した REFRESH は何も変えない（旧レイアウトは残り、現行の世代の行表も作られない）。
    assert!(rows_tables(&core).contains(&"matview_rows/mv".to_string()));
    // `WITH NO DATA` は通り、旧レイアウトを消す。DROP も通る。
    run_ok(&core, "alice", "REFRESH MATERIALIZED VIEW mv WITH NO DATA");
    assert!(!rows_tables(&core).contains(&"matview_rows/mv".to_string()));
    revert_to_legacy_layout(&core.storage, "mv", &[(&ctx("alice"), &rows[..])]);
    run_ok(&core, "alice", "DROP MATERIALIZED VIEW mv");
    // 旧レイアウトは DROP の txn で消さず、掃除要求が覆う（掃除ジョブ #3949 まで物理的に残る。Issue #3947）。
    assert!(rows_tables(&core).contains(&"matview_rows/mv".to_string()));
    for who in TENANTS {
        assert!(run(&core, who, "SELECT * FROM mv").starts_with("err 42P01"));
    }
}
