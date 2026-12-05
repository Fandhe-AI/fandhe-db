//! `WITH NO DATA` の後の待ちの失効と旧実体の非復活の結合テスト（TABLE-42。設計記録:
//! `docs/design/matview-materialization-boundary.md` の 3.8 節）。
//!
//! 公開 API だけで作れる行列を扱う。再試行待ち・世代違いのジョブの単独実行・掃除の段階実行は
//! クレート内の `core::matview_no_data_expiry_tests` が受け持つ。停止は「サイクルを呼ばないこと」で表す。

use std::time::Duration;

use engine::catalog::{ColumnDef, ColumnType, TableSchema};
use engine::core::{
    EngineCore, MaterializationCycle, MaterializationJobLimits, MatviewCleanupCycle,
};
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::recovery::required_op_id::OperationId;
use engine::row_codec::Value;
use engine::sql::mode::SessionState;
use engine::storage::{Storage, Visibility};

use crate::matview_jobs::drain_materialization_jobs;
use crate::temp_db::{unique_db_path, CleanupGuard};

const MV: &str = "CREATE MATERIALIZED VIEW mv AS SELECT body FROM docs";
const NO_DATA: &str = "REFRESH MATERIALIZED VIEW mv WITH NO DATA";
const TENANTS: [&str; 3] = ["alice", "bob", "carol"];

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn seed(storage: &Storage, tenant: &str, id: u64, body: &str) {
    engine::tenant::insert_typed_row(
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

/// bob・carol に `extra` 行ずつ余分な行を持たせた core（待ち 0・再試行 0）。
fn new_core(label: &str, extra: u64) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(label);
    let guard = CleanupGuard(path.clone());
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
    for (t, id) in [("alice", 1), ("bob", 2), ("carol", 3)] {
        seed(&storage, t, id, &format!("{t}-old"));
    }
    for i in 0..extra {
        seed(&storage, "bob", 100 + i, "bob-old");
        seed(&storage, "carol", 1000 + i, "carol-old");
    }
    let limits =
        MaterializationJobLimits::new(usize::MAX, Duration::from_secs(60), 0, Duration::ZERO)
            .expect("limits");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider))
        .with_materialization_contexts(TENANTS.iter().map(|t| ctx(t)).collect())
        .with_materialization_job_limits(limits);
    (core, guard)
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

fn set_bodies(core: &EngineCore, suffix: &str) {
    for (t, id) in [("alice", 1), ("bob", 2), ("carol", 3)] {
        run_ok(
            core,
            t,
            &format!("UPDATE docs SET body = '{t}-{suffix}' WHERE id = {id}"),
        );
    }
}

fn drain_cleanup(core: &EngineCore) {
    for _ in 0..10_000 {
        match core.run_matview_cleanup_cycle() {
            MatviewCleanupCycle::Idle | MatviewCleanupCycle::Busy => return,
            _ => {}
        }
    }
    panic!("cleanup did not drain within the cycle limit");
}

fn assert_all_55000(outs: &[String]) {
    assert!(outs.iter().all(|o| o.starts_with("err 55000")), "{outs:?}");
    assert!(outs.iter().all(|o| o == &outs[0]), "{outs:?}");
    for secret in ["alice", "bob", "carol", "generation", "version", "-old"] {
        assert!(!outs[0].contains(secret), "{}", outs[0]);
    }
}

/// `CREATE`・`REFRESH` の `WITH NO DATA` は、どのテナントのジョブも起動しない。
// intentional: docs/design/matview-materialization-boundary.md
#[test]
fn no_data_statements_start_no_job_for_any_tenant() {
    let (core, _g) = new_core("nd-int-nojob", 0);
    run_ok(
        &core,
        "alice",
        "CREATE MATERIALIZED VIEW mv AS SELECT body FROM docs WITH NO DATA",
    );
    assert_eq!(
        core.run_materialization_cycle(Duration::ZERO),
        MaterializationCycle::Idle
    );
    assert_all_55000(&read_all(&core));
    run_ok(&core, "alice", "DROP MATERIALIZED VIEW mv");
    run_ok(&core, "alice", MV);
    drain_materialization_jobs(&core);
    run_ok(&core, "alice", NO_DATA);
    assert_eq!(
        core.run_materialization_cycle(Duration::ZERO),
        MaterializationCycle::Idle
    );
    assert_all_55000(&read_all(&core));
}

/// 掃除を止めたままの世界と先に流しきった世界で、同じ操作列の各時点の読み取りが一致し、旧行は復活しない。
// intentional: docs/design/matview-materialization-boundary.md
#[test]
fn with_data_after_no_data_never_revives_old_rows_regardless_of_cleanup() {
    let world = |cleanup_first: bool, label: &str| {
        let (core, _g) = new_core(label, 0);
        run_ok(&core, "alice", MV);
        drain_materialization_jobs(&core);
        run_ok(&core, "alice", NO_DATA);
        if cleanup_first {
            drain_cleanup(&core);
        }
        let mut steps = vec![read_all(&core)];
        assert_all_55000(&steps[0]);
        set_bodies(&core, "new");
        run_ok(&core, "alice", "REFRESH MATERIALIZED VIEW mv");
        let pending = read_all(&core);
        assert!(pending[0].contains("alice-new"), "{pending:?}");
        assert_all_55000(&pending[1..]);
        steps.push(pending);
        drain_materialization_jobs(&core);
        let done = read_all(&core);
        for (t, out) in TENANTS.iter().zip(&done) {
            assert!(out.contains(&format!("{t}-new")), "{t}: {out}");
            assert!(!out.contains("-old"), "{t}: {out}");
            for other in TENANTS.iter().filter(|o| *o != t) {
                assert!(!out.contains(other), "{t}: {out}");
            }
        }
        steps.push(done);
        drain_cleanup(&core);
        steps.push(read_all(&core));
        steps
    };
    assert_eq!(world(false, "nd-int-lazy"), world(true, "nd-int-eager"));
}

/// 実行者の `WITH NO DATA` の応答・確認点の数は、他テナントの実体量・印・掃除の滞留に依存しない。
// intentional: docs/design/matview-materialization-boundary.md
#[test]
fn no_data_outcome_does_not_depend_on_other_tenants_state() {
    let world = |heavy: bool, label: &str| {
        let (core, _g) = new_core(label, if heavy { 200 } else { 0 });
        run_ok(&core, "alice", MV);
        drain_materialization_jobs(&core);
        if heavy {
            run_ok(
                &core,
                "alice",
                "CREATE MATERIALIZED VIEW mv2 AS SELECT body FROM docs",
            );
            drain_materialization_jobs(&core);
            run_ok(&core, "alice", "DROP MATERIALIZED VIEW mv2");
            run_ok(&core, "alice", "REFRESH MATERIALIZED VIEW mv");
        }
        let guard = engine::interrupt::install_fire_after_checks_counting_immediate(u32::MAX);
        let outs = vec![
            run(&core, "alice", NO_DATA),
            run(
                &core,
                "alice",
                "REFRESH MATERIALIZED VIEW nope WITH NO DATA",
            ),
            run(&core, "alice", "REFRESH MATERIALIZED VIEW WITH NO DATA"),
        ];
        let seen = engine::interrupt::checks_seen();
        drop(guard);
        (outs, seen)
    };
    let (light, light_seen) = world(false, "nd-int-light");
    let (heavy, heavy_seen) = world(true, "nd-int-heavy");
    assert!(light[0].starts_with("ok"), "{light:?}");
    assert!(light[1].starts_with("err 42P01"), "{light:?}");
    assert_eq!(light, heavy);
    assert_eq!(light_seen, heavy_seen);
}

/// `CONCURRENTLY` と `WITH NO DATA` の併用は全テナントで同じ構文エラー。`WITH NO DATA` の後の
/// `CONCURRENTLY` も全テナントで同じ `0A000` で、何も変えない。
// intentional: docs/design/matview-materialization-boundary.md, docs/design/create-view.md
#[test]
fn concurrently_and_no_data_stay_as_today_for_every_tenant() {
    let (core, _g) = new_core("nd-int-concurrently", 0);
    run_ok(&core, "alice", MV);
    drain_materialization_jobs(&core);
    let reads = read_all(&core);
    let sql = "REFRESH MATERIALIZED VIEW CONCURRENTLY mv WITH NO DATA";
    let outs: Vec<String> = TENANTS.iter().map(|t| run(&core, t, sql)).collect();
    assert!(outs.iter().all(|o| o.starts_with("err 42601")), "{outs:?}");
    assert!(outs.iter().all(|o| o == &outs[0]), "{outs:?}");
    assert_eq!(read_all(&core), reads);
    run_ok(&core, "alice", NO_DATA);
    let after = read_all(&core);
    let outs: Vec<String> = TENANTS
        .iter()
        .map(|t| run(&core, t, "REFRESH MATERIALIZED VIEW CONCURRENTLY mv"))
        .collect();
    assert!(outs.iter().all(|o| o.starts_with("err 0A000")), "{outs:?}");
    assert!(outs.iter().all(|o| o == &outs[0]), "{outs:?}");
    assert_eq!(read_all(&core), after);
    assert_all_55000(&after);
}
