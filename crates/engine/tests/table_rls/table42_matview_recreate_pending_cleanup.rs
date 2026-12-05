//! 同名の matview の作り直しが、掃除の未完了の間に古い世代の実体を返さず、掃除ジョブが認証構成に残る
//! テナントの古い実体・印を回収することの結合テスト（TABLE-42。設計記録:
//! `docs/design/matview-materialization-boundary.md` の 5.1・5.2 節）。
//!
//! 公開 API だけで作れる行列（作り直し・掃除の滞留・流しきり・開き直し）を扱う。再試行待ちのジョブや
//! 掃除の途中停止はクレート内の `core::matview_recreate_cleanup_tests` が受け持つ。
//! 停止は「サイクルを呼ばないこと」で表し、時計に依存しない。

use engine::core::{EngineCore, MatviewCleanupCycle};
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::recovery::required_op_id::OperationId;
use engine::row_codec::Value;
use engine::sql::mode::SessionState;
use engine::storage::{IntegrityOptions, Storage, Visibility};

use crate::matview_jobs::drain_materialization_jobs;
use crate::temp_db::{unique_db_path, CleanupGuard};
use engine::catalog::{ColumnDef, ColumnType, TableSchema};

const MV: &str = "CREATE MATERIALIZED VIEW mv AS SELECT body FROM docs";
const TENANTS: [&str; 3] = ["alice", "bob", "carol"];

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn docs_schema() -> TableSchema {
    TableSchema::new(
        "docs",
        vec![
            ColumnDef::new("embedding", ColumnType::Vector(2), false),
            ColumnDef::new("lang", ColumnType::Text, false),
            ColumnDef::new("body", ColumnType::Text, false),
        ],
    )
}

fn seed(storage: &Storage, tenant: &str, id: u64, vis: Visibility, body: &str) {
    engine::tenant::insert_typed_row(
        storage,
        "docs",
        &ctx(tenant),
        id,
        vis,
        &[
            Value::Vector(vec![id as f32, 0.0]),
            Value::Text("ja".to_string()),
            Value::Text(body.to_string()),
        ],
        &OperationId::parse(&format!("seed-{id}")).expect("operation id"),
    )
    .expect("seed row");
}

/// bob・carol に `extra` 行ずつ余分な private 行を持たせた core（alice は 1 行）。
fn new_core(label: &str, extra: u64) -> (EngineCore, std::path::PathBuf, CleanupGuard) {
    let path = unique_db_path(label);
    let guard = CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    storage.create_table(&docs_schema()).expect("create table");
    seed(&storage, "alice", 1, Visibility::Private, "alice-old");
    seed(&storage, "bob", 2, Visibility::Private, "bob-old");
    seed(&storage, "carol", 3, Visibility::Private, "carol-old");
    for i in 0..extra {
        seed(&storage, "bob", 100 + i, Visibility::Private, "bob-old");
        seed(
            &storage,
            "carol",
            1000 + i,
            Visibility::Private,
            "carol-old",
        );
    }
    let core = open_core(storage);
    (core, path, guard)
}

fn open_core(storage: Storage) -> EngineCore {
    EngineCore::from_storage(storage, Box::new(CpuScalarProvider))
        .with_materialization_contexts(TENANTS.iter().map(|t| ctx(t)).collect())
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

fn read_all(core: &EngineCore) -> Vec<String> {
    TENANTS
        .iter()
        .map(|t| run(core, t, "SELECT body FROM mv"))
        .collect()
}

/// 掃除要求が無くなるまで掃除を流しきる（最大回数つき）。
fn drain_cleanup(core: &EngineCore) {
    for _ in 0..10_000 {
        match core.run_matview_cleanup_cycle() {
            MatviewCleanupCycle::Idle | MatviewCleanupCycle::Busy => return,
            _ => {}
        }
    }
    panic!("cleanup did not drain within the cycle limit");
}

/// 整合検査が一貫していて、掃除待ち・孤児の報告が無い。
fn assert_clean(storage: &Storage) {
    let report = storage
        .verify_integrity(&IntegrityOptions::default())
        .expect("verify");
    assert!(report.is_consistent());
    let n = report
        .findings
        .iter()
        .filter(|f| f.kind.code().starts_with("matview") || f.kind.code().starts_with("orphan"))
        .count();
    assert_eq!(n, 0);
}

/// 世代 1 を作り（bob・carol の実体）、REFRESH で待ちの印を残し、DROP → 全テナントの行変更 → 作り直す。
/// 掃除もジョブも回さない。
fn recreate_while_cleanup_is_pending(core: &EngineCore) {
    run_ok(core, "alice", MV);
    drain_materialization_jobs(core);
    run_ok(core, "alice", "REFRESH MATERIALIZED VIEW mv");
    run_ok(core, "alice", "DROP MATERIALIZED VIEW mv");
    for (t, id) in [("alice", 1), ("bob", 2), ("carol", 3)] {
        run_ok(
            core,
            t,
            &format!("UPDATE docs SET body = '{t}-new' WHERE id = {id}"),
        );
    }
    run_ok(core, "alice", MV);
}

fn assert_new_generation_only(core: &EngineCore) {
    for (t, out) in TENANTS.iter().zip(read_all(core)) {
        assert!(out.starts_with("ok"), "{t}: {out}");
        assert!(out.contains(&format!("{t}-new")), "{t}: {out}");
        assert!(!out.contains("-old"), "{t}: {out}");
        for other in TENANTS.iter().filter(|o| *o != t) {
            assert!(!out.contains(other), "{t}: {out}");
        }
    }
}

/// 掃除を止めたまま作り直しても古い世代の実体は返らず、他文脈はジョブの完了まで固定文言の `55000` になる。
/// 掃除を流しきると認証構成の bob・carol の古い実体・印が回収され、読み取りは変わらない。
#[test]
fn recreate_never_returns_the_old_generation_and_cleanup_reclaims_other_tenants() {
    let (core, path, _g) = new_core("recreate-pending", 0);
    recreate_while_cleanup_is_pending(&core);
    let alice = run(&core, "alice", "SELECT body FROM mv");
    assert!(
        alice.contains("alice-new") && !alice.contains("-old"),
        "{alice}"
    );
    let mut messages = Vec::new();
    for t in ["bob", "carol"] {
        let out = run(&core, t, "SELECT body FROM mv");
        // intentional: docs/design/matview-materialization-boundary.md
        assert!(out.starts_with("err 55000"), "{t}: {out}");
        assert!(!out.contains("-old") && !out.contains("-new"), "{t}: {out}");
        messages.push(out);
    }
    assert_eq!(messages[0], messages[1]);
    // ジョブの完了で新しい世代だけが読める（古い実体はまだ物理的に残っている）。
    drain_materialization_jobs(&core);
    assert_new_generation_only(&core);
    let before = read_all(&core);
    drain_cleanup(&core);
    assert_eq!(read_all(&core), before);
    assert_eq!(core.run_matview_cleanup_cycle(), MatviewCleanupCycle::Idle);
    drop(core);
    let storage = Storage::open(&path).expect("reopen");
    assert_clean(&storage);
    drop(storage);
    let core = open_core(Storage::open(&path).expect("reopen"));
    assert_new_generation_only(&core);
}

/// alice の作り直しの応答は、掃除を待つ bob・carol の古い実体の量に依存しない。
#[test]
fn alices_recreate_does_not_depend_on_the_cleanup_backlog() {
    let responses = |extra: u64, label: &str| {
        let (core, _p, _g) = new_core(label, extra);
        run_ok(&core, "alice", MV);
        drain_materialization_jobs(&core);
        let mut out = vec![
            run(&core, "alice", "DROP MATERIALIZED VIEW mv"),
            run(
                &core,
                "alice",
                "UPDATE docs SET body = 'alice-new' WHERE id = 1",
            ),
            run(&core, "alice", MV),
            run(&core, "alice", "SELECT body FROM mv"),
        ];
        drain_cleanup(&core);
        out.push(run(&core, "alice", "SELECT body FROM mv"));
        out
    };
    let small = responses(1, "recreate-backlog-small");
    let large = responses(60, "recreate-backlog-large");
    assert_eq!(small, large);
    assert!(small.iter().all(|o| o.starts_with("ok")), "{small:?}");
}

/// autocommit の `DROP SCHEMA ... CASCADE` の後の作り直しでも、古い世代の実体は返らず、掃除の後に整合する。
#[test]
fn drop_schema_cascade_then_recreate_never_returns_the_old_generation() {
    let (core, path, _g) = new_core("recreate-schema", 0);
    let setup = |body: &str| {
        run_ok(&core, "alice", "CREATE SCHEMA sc");
        run_ok(
            &core,
            "alice",
            "CREATE TABLE sc.k (id BIGINT PRIMARY KEY, z TEXT)",
        );
        run_ok(
            &core,
            "alice",
            &format!("INSERT INTO sc.k (id, z) VALUES (1, '{body}')"),
        );
        run_ok(
            &core,
            "alice",
            "CREATE MATERIALIZED VIEW sc.kmv AS SELECT z FROM sc.k",
        );
    };
    setup("schema-old");
    drain_materialization_jobs(&core);
    run_ok(&core, "alice", "REFRESH MATERIALIZED VIEW sc.kmv");
    run_ok(&core, "alice", "DROP SCHEMA sc CASCADE");
    setup("schema-new");
    drain_materialization_jobs(&core);
    let alice = run(&core, "alice", "SELECT z FROM sc.kmv");
    assert!(
        alice.contains("schema-new") && !alice.contains("schema-old"),
        "{alice}"
    );
    for t in ["bob", "carol"] {
        let out = run(&core, t, "SELECT z FROM sc.kmv");
        assert!(!out.contains("schema-"), "{t}: {out}");
    }
    drain_cleanup(&core);
    let after = run(&core, "alice", "SELECT z FROM sc.kmv");
    assert_eq!(alice, after);
    drop(core);
    assert_clean(&Storage::open(&path).expect("reopen"));
}
