//! 印の比較つき削除と注入集合の再確認の結合テスト（TABLE-42。設計記録:
//! `docs/design/matview-materialization-boundary.md` の 3.4・3.8・5 節）。
//!
//! 公開 API だけで作れる行列を扱う。古い版の単独ジョブ・失敗の注入・印の直接読みは、クレート内の
//! `core::matview_mark_cas_recheck_tests` が受け持つ。外した文脈の旧実体が実行者へ現れないことは
//! #3866（`table42_matview_unique_cross_tenant.rs` の AC1(d)）が固定済みで、ここでは再掲しない。
//! 停止は「サイクルを呼ばないこと」で表し、待ちは 0 で時計に依存しない。

use std::path::Path;
use std::time::Duration;

use engine::catalog::{ColumnDef, ColumnType, TableSchema};
use engine::core::{EngineCore, MaterializationCycle, MaterializationJobLimits};
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::recovery::required_op_id::OperationId;
use engine::row_codec::Value;
use engine::sql::mode::SessionState;
use engine::storage::{Storage, Visibility};

use crate::temp_db::{unique_db_path, CleanupGuard};

const MV: &str = "CREATE MATERIALIZED VIEW mv AS SELECT body FROM docs";
const REFRESH: &str = "REFRESH MATERIALIZED VIEW mv";
const TENANTS: [&str; 3] = ["alice", "bob", "carol"];

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn seed(storage: &Storage, tenant: &str, id: u64) {
    engine::tenant::insert_typed_row(
        storage,
        "docs",
        &ctx(tenant),
        id,
        Visibility::Private,
        &[
            Value::Vector(vec![id as f32, 0.0]),
            Value::Text(format!("{tenant}-v1")),
        ],
        &OperationId::parse(&format!("seed-{id}")).expect("operation id"),
    )
    .expect("seed row");
}

fn first_boot(path: &Path) -> EngineCore {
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
    for (t, id) in [("alice", 1), ("bob", 2), ("carol", 3)] {
        seed(&storage, t, id);
    }
    with_set(
        EngineCore::from_storage(storage, Box::new(CpuScalarProvider)),
        &TENANTS,
    )
}

fn reopen(path: &Path, injected: &[&str]) -> EngineCore {
    let storage = Storage::open(path).expect("reopen");
    with_set(
        EngineCore::from_storage(storage, Box::new(CpuScalarProvider)),
        injected,
    )
}

fn with_set(core: EngineCore, injected: &[&str]) -> EngineCore {
    let limits =
        MaterializationJobLimits::new(usize::MAX, Duration::from_secs(60), 0, Duration::ZERO)
            .expect("limits");
    core.with_materialization_contexts(injected.iter().map(|t| ctx(t)).collect())
        .with_materialization_job_limits(limits)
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

fn select(core: &EngineCore, tenant: &str) -> String {
    run(core, tenant, "SELECT body FROM mv")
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

/// 回数の上限つきで `Idle` まで流しきる。`Deferred`（待ち）が出たら panic する（待ちは 0 のはず）。
fn drain(core: &EngineCore) {
    for _ in 0..10_000 {
        match core.run_materialization_cycle(Duration::ZERO) {
            MaterializationCycle::Idle => return,
            MaterializationCycle::Worked => {}
            MaterializationCycle::Deferred => panic!("unexpected deferred work"),
        }
    }
    panic!("materialization jobs did not drain within the cycle limit");
}

/// 本文 `<t>-<suffix>` だけを読み、他テナントの本文を含まない。
fn reads_only(out: &str, t: &str, suffix: &str) {
    assert!(out.contains(&format!("{t}-{suffix}")), "{t}: {out}");
    for other in TENANTS.iter().filter(|o| **o != t) {
        assert!(!out.contains(other), "{t}: {out}");
    }
}

/// alice が作成して流しきり、`-v2`（alice の REFRESH）・`-v3`（`second` の REFRESH）まで進める。ジョブは流さない。
fn refreshed_twice(core: &EngineCore, second: &str) {
    set_bodies(core, "v1");
    run_ok(core, "alice", MV);
    drain(core);
    set_bodies(core, "v2");
    run_ok(core, "alice", REFRESH);
    set_bodies(core, "v3");
    run_ok(core, second, REFRESH);
}

/// 2 回続けた REFRESH の後、流す前は他文脈が旧実体を返し、流しきると `-v3` だけを返す。
// intentional: docs/design/matview-materialization-boundary.md
#[test]
fn two_refreshes_in_a_row_converge_to_the_newest_version() {
    for second in ["alice", "bob"] {
        let path = unique_db_path(&format!("cas-int-two-{second}"));
        let _g = CleanupGuard(path.clone());
        let core = first_boot(&path);
        refreshed_twice(&core, second);
        for t in TENANTS.iter().filter(|t| **t != second) {
            let out = select(&core, t);
            // alice の 1 回目の REFRESH の実体（v2）を読む alice 以外は、作成時の旧実体（v1）のまま。
            let old = if *t == "alice" { "v2" } else { "v1" };
            assert!(out.contains(&format!("{t}-{old}")), "{t}: {out}");
            assert!(!out.contains("-v3"), "{t}: {out}");
        }
        drain(&core);
        for t in TENANTS {
            reads_only(&select(&core, t), t, "v3");
        }
    }
}

/// 展開（サイクル 1 回）の後に打ち直しても、古い版のジョブは新しい版の実体化を止めない。
// intentional: docs/design/matview-materialization-boundary.md
#[test]
fn restamp_after_expansion_still_materializes_the_newest_version() {
    let path = unique_db_path("cas-int-expanded");
    let _g = CleanupGuard(path.clone());
    let core = first_boot(&path);
    set_bodies(&core, "v1");
    run_ok(&core, "alice", MV);
    drain(&core);
    set_bodies(&core, "v2");
    run_ok(&core, "alice", REFRESH);
    assert_eq!(
        core.run_materialization_cycle(Duration::ZERO),
        MaterializationCycle::Worked
    );
    set_bodies(&core, "v3");
    run_ok(&core, "bob", REFRESH);
    drain(&core);
    for t in TENANTS {
        reads_only(&select(&core, t), t, "v3");
    }
}

/// 流さずに開き直しても、印だけから新しい版が実体化される（起動の順序で掃除 → 再開）。
// intentional: docs/design/matview-materialization-boundary.md
#[test]
fn reopen_resumes_the_newest_version_from_marks() {
    let path = unique_db_path("cas-int-reopen");
    let _g = CleanupGuard(path.clone());
    {
        let core = first_boot(&path);
        refreshed_twice(&core, "alice");
    }
    let core = reopen(&path, &TENANTS);
    core.request_matview_startup_sweep();
    core.request_materialization_resume();
    drain(&core);
    for t in TENANTS {
        reads_only(&select(&core, t), t, "v3");
    }
}

/// carol を外した後の掃除と再開の順序（A: 掃除 → 再開、B: 逆）で、alice・bob の読み取りが一致し、
/// carol は掃除の後に書き直されず `55000` のまま。他テナントの本文は混ざらない。
// intentional: docs/design/matview-materialization-boundary.md
#[test]
fn removed_context_stays_unmaterialized_in_either_order() {
    let world = |label: &str, sweep_first: bool| {
        let path = unique_db_path(label);
        let _g = CleanupGuard(path.clone());
        {
            let core = first_boot(&path);
            refreshed_twice(&core, "alice");
        }
        let core = reopen(&path, &["alice", "bob"]);
        set_bodies(&core, "v4");
        run_ok(&core, "alice", REFRESH);
        if sweep_first {
            core.request_matview_startup_sweep();
            drain(&core);
            core.request_materialization_resume();
            drain(&core);
        } else {
            core.request_materialization_resume();
            drain(&core);
            core.request_matview_startup_sweep();
            drain(&core);
        }
        let reads: Vec<String> = TENANTS.iter().map(|t| select(&core, t)).collect();
        assert!(reads[2].starts_with("err 55000"), "{}", reads[2]);
        for secret in ["alice", "bob", "carol", "-v"] {
            assert!(!reads[2].contains(secret), "{}", reads[2]);
        }
        reads_only(&reads[0], "alice", "v4");
        reads_only(&reads[1], "bob", "v4");
        // 続く REFRESH とジョブの流しきりでも carol は書かれない。
        set_bodies(&core, "v5");
        run_ok(&core, "alice", REFRESH);
        drain(&core);
        assert!(select(&core, "carol").starts_with("err 55000"));
        reads_only(&select(&core, "bob"), "bob", "v5");
        reads
    };
    assert_eq!(
        world("cas-int-order-a", true),
        world("cas-int-order-b", false)
    );
}
