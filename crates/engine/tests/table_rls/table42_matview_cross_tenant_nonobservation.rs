//! matview の実体化の境界（設計記録 `docs/design/matview-materialization-boundary.md` の 3.6・4 節。TABLE-42・
//! RLS-10 のポインタ。Issue #3955、親: #3632）の「他テナントの状態は実行者にも読み手にも観測されない」ことを、
//! alice・bob・carol の 3 テナントで文の種類ごとに通しで固定する結合テスト。
//!
//! 比べ方: bob・carol の状態だけを変えた複数の世界で、alice が同じ文を実行し、応答の全文（成否・SQLSTATE・
//! 文言・内容）と確認点の通過回数（`install_fire_after_checks_counting_immediate`・`checks_seen`。壁時計の
//! 代替）が一致することを assert する。変える状態は、実体量・ジョブの失敗（行数上限超過）・ジョブの停止
//! （サイクルを呼ばない）・掃除の滞留（要求を積んだまま掃除しない）・bob だけ失敗し carol は成功する非対称な状態。
//! あわせて、掃除・実体化の後に各テナントの読み手が自分の行を期待どおり（絶対値）返すことを確かめる。
//!
//! 個別の機構は別ファイルが受け持つ（#3866: `table42_matview_unique_cross_tenant`、#3948:
//! `table42_matview_no_data_expiry`、クレート内: `matview_*_tests`）。本ファイルは文の種類 × 他テナントの状態の
//! 行列と、読み手の応答が自分の文脈の状態だけで決まることを受け持つ。環境変数・壁時計・固定ポートに依存しない。
//!
//! 確認点の数は、基表の行数が同じ世界の間で比べる。基表の走査は他テナントの行も数える（matview 固有ではない
//! 基表の読みの性質で、設計記録 4 節の残る観測経路に記録した）。

use std::time::Duration;

use engine::catalog::{ColumnDef, ColumnType, TableSchema};
use engine::core::{EngineCore, MaterializationJobLimits, MatviewCleanupCycle};
use engine::interrupt::{checks_seen, install_fire_after_checks_counting_immediate};
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::recovery::required_op_id::OperationId;
use engine::row_codec::Value;
use engine::sql::exec::Cell;
use engine::sql::mode::SessionState;
use engine::sql::transaction::TransactionStatus;
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::matview_jobs::drain_materialization_jobs;
use crate::temp_db::{unique_db_path, CleanupGuard};

const TENANTS: [&str; 3] = ["alice", "bob", "carol"];
const MV: &str = "CREATE MATERIALIZED VIEW mv AS SELECT body FROM docs";
const MV_NO_DATA: &str = "CREATE MATERIALIZED VIEW mv AS SELECT body FROM docs WITH NO DATA";
const REFRESH: &str = "REFRESH MATERIALIZED VIEW mv";
/// bob・carol の行数の「多い」世界での件数。#3866 と同程度に小さく保つ。
const HEAVY: u64 = 30;
/// 「失敗」の世界の文脈ごとの行数上限。alice（1 行）・少ない世界は通り、HEAVY 行の文脈は超える。
const FAIL_LIMIT: usize = 5;

/// bob・carol の側の状態。alice の応答はどれでも同じでなければならない。
#[derive(Clone, Copy, Debug, PartialEq)]
enum Other {
    /// 基表の行が少なく、ジョブも滞留も無い。
    Light,
    /// 基表の行が多い。
    Heavy,
    /// 行数上限の超過で、bob・carol のジョブが失敗して捨てられる。
    JobFailed,
    /// 実体化サイクルを回さず、bob・carol のジョブが止まったまま。
    JobStalled,
    /// 別の matview の削除で積まれた掃除要求が、掃除されずに残る。
    CleanupBacklog,
    /// bob だけ行数上限を超えて失敗し、carol は成功する（基表の総行数は Heavy と同じ）。
    BobFailsCarolSucceeds,
}

/// 文の後に実体化・掃除を流しきった状態の種類（読み手の期待表の軸）。
#[derive(Clone, Copy, Debug)]
enum After {
    /// 実体化済み（`WITH DATA` の create・refresh の後）。
    Populated,
    /// 未実体化（`WITH NO DATA` の後）。
    Unpopulated,
    /// 削除済み。
    Dropped,
}

const ALL: [Other; 6] = [
    Other::Light,
    Other::Heavy,
    Other::JobFailed,
    Other::JobStalled,
    Other::CleanupBacklog,
    Other::BobFailsCarolSucceeds,
];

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
            Value::Text(format!("{tenant}-{id}")),
        ],
        &OperationId::parse(&format!("seed-{id}")).expect("operation id"),
    )
    .expect("seed row");
}

/// alice は常に 1 行。bob・carol の行数と行数上限を指定して core を作る（再試行 0 回・待ち 0）。
fn build(label: &str, bob: u64, carol: u64, limit: usize) -> (EngineCore, CleanupGuard) {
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
    seed(&storage, "alice", 1);
    for i in 0..bob {
        seed(&storage, "bob", 100 + i);
    }
    for i in 0..carol {
        seed(&storage, "carol", 1000 + i);
    }
    let limits = MaterializationJobLimits::new(limit, Duration::from_secs(60), 0, Duration::ZERO)
        .expect("limits");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider))
        .with_materialization_contexts(TENANTS.iter().map(|t| ctx(t)).collect())
        .with_materialization_job_limits(limits);
    (core, guard)
}

fn new_core(label: &str, other: Other) -> (EngineCore, CleanupGuard) {
    // 基表の総行数は Light 以外で 1 + 2 * HEAVY に保ち、確認点の数を世界の間で比べられるようにする。
    let (bob, carol, limit) = match other {
        Other::Light => (1, 1, usize::MAX),
        Other::Heavy | Other::JobStalled | Other::CleanupBacklog => (HEAVY, HEAVY, usize::MAX),
        Other::JobFailed => (HEAVY, HEAVY, FAIL_LIMIT),
        Other::BobFailsCarolSucceeds => (2 * HEAVY - 1, 1, FAIL_LIMIT),
    };
    build(label, bob, carol, limit)
}

/// `SELECT body FROM {name}` の行（昇順）か、失敗時の `wire_code`。
fn rows_of(core: &EngineCore, tenant: &str, name: &str) -> Result<Vec<String>, String> {
    let mut s = session();
    match core.execute_sql_in_session(&ctx(tenant), &mut s, &format!("SELECT body FROM {name}")) {
        Ok(SqlOutcome::Query(q)) => {
            let mut v: Vec<String> = q
                .rows
                .iter()
                .map(|r| match &r.cells[0] {
                    Cell::Text(t) => t.clone(),
                    other => panic!("unexpected cell {other:?}"),
                })
                .collect();
            v.sort();
            Ok(v)
        }
        Ok(other) => panic!("expected Query, got {other:?}"),
        Err(e) => Err(e.wire_code().to_string()),
    }
}

fn ids(tenant: &str, from: u64, count: u64) -> Vec<String> {
    let mut v: Vec<String> = (from..from + count)
        .map(|i| format!("{tenant}-{i}"))
        .collect();
    v.sort();
    v
}

/// 文の後に実体化・掃除を流しきったときの、各テナントの読み取りの期待値。
fn expected_after(after: After, other: Other, tenant: &str) -> Result<Vec<String>, &'static str> {
    match after {
        After::Unpopulated => Err("55000"),
        After::Dropped => Err("42P01"),
        After::Populated => match (tenant, other) {
            ("alice", _) => Ok(ids("alice", 1, 1)),
            ("bob", Other::Light) => Ok(ids("bob", 100, 1)),
            ("carol", Other::Light) => Ok(ids("carol", 1000, 1)),
            ("bob" | "carol", Other::JobFailed) | ("bob", Other::BobFailsCarolSucceeds) => {
                Err("55000")
            }
            ("carol", Other::BobFailsCarolSucceeds) => Ok(ids("carol", 1000, 1)),
            ("bob", _) => Ok(ids("bob", 100, HEAVY)),
            ("carol", _) => Ok(ids("carol", 1000, HEAVY)),
            _ => unreachable!("unknown tenant"),
        },
    }
}

fn session() -> SessionState {
    let mut s = SessionState::default();
    s.allow_ddl();
    s
}

fn run(core: &EngineCore, tenant: &str, sql: &str) -> String {
    let mut s = session();
    match core.execute_sql_in_session(&ctx(tenant), &mut s, sql) {
        Ok(o) => format!("ok {o:?}"),
        Err(e) => format!("err {} {e} / {e:?}", e.wire_code()),
    }
}

fn run_ok(core: &EngineCore, tenant: &str, sql: &str) {
    let out = run(core, tenant, sql);
    assert!(out.starts_with("ok"), "{sql}: {out}");
}

/// 応答の全文と確認点の通過回数。発火はさせない。
fn observe(core: &EngineCore, tenant: &str, sql: &str) -> (String, u32) {
    let guard = install_fire_after_checks_counting_immediate(u32::MAX);
    let out = run(core, tenant, sql);
    let checks = checks_seen();
    drop(guard);
    (out, checks)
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

/// `other` の状態を作る。`target` が `Some` なら対象の matview 自体をその状態にし、`None` なら別の
/// matview `mv0` に状態を作る（対象の文が `CREATE` のとき）。
fn prepare(core: &EngineCore, other: Other, target: Option<&str>) {
    let name = target.unwrap_or("mv0");
    run_ok(
        core,
        "alice",
        &format!("CREATE MATERIALIZED VIEW {name} AS SELECT body FROM docs"),
    );
    if other != Other::JobStalled {
        drain_materialization_jobs(core);
    }
    if other == Other::CleanupBacklog {
        run_ok(
            core,
            "alice",
            "CREATE MATERIALIZED VIEW mv2 AS SELECT body FROM docs",
        );
        drain_materialization_jobs(core);
        run_ok(core, "alice", "DROP MATERIALIZED VIEW mv2");
    }
    assert_world_reached(core, other, name);
}

/// 状態が実際に作られたことを確かめる（作れていないと、世界の間の一致が何も検証しない）。
/// 掃除の滞留は消費せずには見えないので、別のテストが受け持つ。
fn assert_world_reached(core: &EngineCore, other: Other, name: &str) {
    let read = |t: &str| run(core, t, &format!("SELECT body FROM {name}"));
    let alice = read("alice");
    assert!(
        alice.starts_with("ok") || other == Other::JobStalled,
        "{other:?}: {alice}"
    );
    let bob = read("bob");
    match other {
        Other::Light | Other::CleanupBacklog => {
            assert!(
                bob.starts_with("ok") && bob.contains("bob-100"),
                "{other:?}: {bob}"
            );
        }
        Other::Heavy => {
            assert!(
                bob.starts_with("ok") && bob.contains("bob-129"),
                "{other:?}: {bob}"
            );
        }
        // 行数上限の超過で bob・carol のジョブが捨てられ、実体は作られない。
        Other::JobFailed => assert!(bob.starts_with("err 55000"), "{other:?}: {bob}"),
        // サイクルを回していないので、alice の分も含めて実体は無い。
        Other::JobStalled => assert!(bob.starts_with("err 55000"), "{other:?}: {bob}"),
        // bob だけ失敗し、carol は実体化されている。
        Other::BobFailsCarolSucceeds => {
            assert!(bob.starts_with("err 55000"), "{other:?}: {bob}");
            let carol = read("carol");
            assert!(
                carol.starts_with("ok") && carol.contains("carol-1000"),
                "{other:?}: {carol}"
            );
        }
    }
}

/// どの時点でも、各テナントの `mv` の読み取りは自分の行だけを返すか、固定文言のエラーで、
/// 他テナントの名前を含まない。
fn assert_readers_see_only_their_own(core: &EngineCore) {
    for t in TENANTS {
        let out = run(core, t, "SELECT body FROM mv");
        for other in TENANTS.iter().filter(|o| **o != t) {
            assert!(!out.contains(other), "{t} sees {other}: {out}");
        }
    }
}

/// 全ての世界で alice の文の観測値が Light の世界と一致することを確かめる。`exists` は対象の
/// matview を先に作る文か。文の後、ジョブ・掃除を流す前後で、各テナントの読み取りが自分の行だけを返すことも確かめる。
fn assert_statement_is_nonobservable(label: &str, exists: bool, sql: &str, after: After) {
    // 基表の走査は他テナントの行も確認点として数える（matview 固有ではない基表の読みの性質）ので、
    // 確認点の数は基表の行数が同じ世界（Light 以外）の間で比べる。応答の全文は全世界で比べる。
    let mut base: Option<String> = None;
    let mut base_checks: Option<u32> = None;
    for other in ALL {
        let (core, _g) = new_core(&format!("t42n-{label}-{other:?}"), other);
        prepare(&core, other, if exists { Some("mv") } else { None });
        let (out, checks) = observe(&core, "alice", sql);
        assert!(out.starts_with("ok"), "{label}/{other:?}: {out}");
        // 他文脈の評価は alice の文の外で行われる。流す前でも、他テナントが alice の行を見ることは無い。
        assert_readers_see_only_their_own(&core);
        drain_materialization_jobs(&core);
        assert_readers_see_only_their_own(&core);
        drain_cleanup(&core);
        assert_readers_see_only_their_own(&core);
        // 流しきった後、各読み手は自分の行だけを期待どおり返す（部分一致で緩めない）。
        for t in TENANTS {
            let want = expected_after(after, other, t).map_err(str::to_string);
            assert_eq!(rows_of(&core, t, "mv"), want, "{label}/{other:?}/{t}");
        }
        match &base {
            None => base = Some(out),
            Some(b) => assert_eq!(&out, b, "{label}/{other:?} differs from Light"),
        }
        if other != Other::Light {
            match base_checks {
                None => base_checks = Some(checks),
                Some(c) => assert_eq!(checks, c, "{label}/{other:?}: check points differ"),
            }
        }
    }
}

// --- R1: 実行者の文は他テナントの状態に依存しない ---------------------------------------------

/// autocommit の `CREATE MATERIALIZED VIEW`（`WITH DATA`・`WITH NO DATA`）。
#[test]
fn autocommit_create_does_not_observe_other_tenants_state() {
    assert_statement_is_nonobservable("create", false, MV, After::Populated);
    assert_statement_is_nonobservable("create-nd", false, MV_NO_DATA, After::Unpopulated);
}

/// `REFRESH MATERIALIZED VIEW`（`WITH DATA`・`WITH NO DATA`）。
#[test]
fn refresh_does_not_observe_other_tenants_state() {
    assert_statement_is_nonobservable("refresh", true, REFRESH, After::Populated);
    assert_statement_is_nonobservable(
        "refresh-nd",
        true,
        "REFRESH MATERIALIZED VIEW mv WITH NO DATA",
        After::Unpopulated,
    );
}

/// `DROP MATERIALIZED VIEW` は他テナントの実体の削除を実行者の文の中で行わない（削除は掃除ジョブが担う）。
#[test]
fn drop_does_not_observe_other_tenants_state() {
    assert_statement_is_nonobservable("drop", true, "DROP MATERIALIZED VIEW mv", After::Dropped);
}

/// 基表の `DROP TABLE ... CASCADE` による連鎖削除。
#[test]
fn drop_table_cascade_does_not_observe_other_tenants_state() {
    assert_statement_is_nonobservable(
        "drop-cascade",
        true,
        "DROP TABLE docs CASCADE",
        After::Dropped,
    );
}

/// `DROP SCHEMA ... CASCADE`。schema 配下の matview の文脈は作成者と同じテナントに絞られるので、
/// 他テナントの状態は public の `mv0` 側に置いたまま、alice の応答が変わらないことを比べる。
#[test]
fn drop_schema_cascade_does_not_observe_other_tenants_state() {
    let mut base: Option<(String, u32)> = None;
    for other in ALL {
        let (core, _g) = new_core(&format!("t42n-dropschema-{other:?}"), other);
        // 停止の世界の mv0 を流してしまわないよう、schema 配下の実体化を先に流しきってから他テナントの状態を作る。
        run_ok(&core, "alice", "CREATE SCHEMA sc");
        run_ok(
            &core,
            "alice",
            "CREATE TABLE sc.k (id BIGINT PRIMARY KEY, z INT)",
        );
        run_ok(
            &core,
            "alice",
            "CREATE MATERIALIZED VIEW sc.kmv AS SELECT z FROM sc.k",
        );
        drain_materialization_jobs(&core);
        prepare(&core, other, None);
        if other == Other::JobStalled {
            // 観測の直前にも、停止中の mv0 は未実体化のまま（停止の状態が解消されていない）。
            let bob = run(&core, "bob", "SELECT body FROM mv0");
            assert!(bob.starts_with("err 55000"), "{other:?}: {bob}");
        }
        let seen = observe(&core, "alice", "DROP SCHEMA sc CASCADE");
        assert!(seen.0.starts_with("ok"), "{other:?}: {seen:?}");
        for t in ["bob", "carol"] {
            let out = run(&core, t, "SELECT z FROM sc.kmv");
            assert!(!out.contains("alice"), "{t}: {out}");
        }
        drain_materialization_jobs(&core);
        drain_cleanup(&core);
        match &base {
            None => base = Some(seen),
            Some(b) => assert_eq!(&seen, b, "{other:?} differs from Light"),
        }
    }
}

/// 3 テナントを注入した構成の Tx 内の `CREATE MATERIALIZED VIEW` は、他テナントの状態によらず固定文言の
/// `42501`（#3629）で拒否され、何も書かれない。包含の関門は緩めない（据え置きと決定。設計記録の 3.7）。
// intentional: docs/design/matview-materialization-boundary.md
#[test]
fn txn_create_is_refused_with_the_same_message_in_every_world() {
    let mut base: Option<Vec<(String, u32)>> = None;
    for other in ALL {
        let (core, _g) = new_core(&format!("t42n-txn-{other:?}"), other);
        prepare(&core, other, None);
        let mut s = session();
        let mut txn = core.new_session_transaction();
        let mut seen = Vec::new();
        for sql in ["BEGIN", MV, "ROLLBACK"] {
            let guard = install_fire_after_checks_counting_immediate(u32::MAX);
            let r = core.execute_sql_in_txn(&ctx("alice"), &mut s, &mut txn, sql);
            let checks = checks_seen();
            drop(guard);
            let out = match r {
                Ok(o) => format!("ok {o:?}"),
                Err(e) => format!("err {} {e} / {e:?}", e.wire_code()),
            };
            seen.push((out, checks));
        }
        assert!(seen[1].0.starts_with("err 42501"), "{other:?}: {seen:?}");
        assert!(!seen[1].0.contains("bob") && !seen[1].0.contains("carol"));
        assert_eq!(txn.status(), TransactionStatus::Idle, "{other:?}");
        drain_materialization_jobs(&core);
        // 拒否された文は何も書かない: 他テナントの mv は存在しない。
        assert!(
            run(&core, "bob", "SELECT body FROM mv").starts_with("err"),
            "{other:?}"
        );
        match &base {
            None => base = Some(seen),
            Some(b) => assert_eq!(&seen, b, "{other:?} differs from Light"),
        }
    }
}

// --- R2: 読み手の応答は自分の文脈の状態だけで決まる -------------------------------------------

/// 読み手 bob の状態ごとに、carol（と alice）の状態を変えても bob の読み取り応答が一致する。
/// 初回の待ち・失敗・未実体化の `55000` は同じ文言。更新の待ち・失敗は bob 自身の旧実体だけを返す。
// intentional: docs/design/matview-materialization-boundary.md
#[test]
fn reader_response_depends_only_on_its_own_context_state() {
    // (bob の行数, 行数上限, 停止か): bob の状態を決める。carol の行数だけを変えて比べる。
    // 上限は carol にも掛かるので、carol の失敗の有無も同時に変わる。
    let carol_rows = [1u64, HEAVY];
    let mut results: Vec<(&str, String)> = Vec::new();
    for reader in [
        "unmaterialized",
        "first-pending",
        "first-failed",
        "refresh-pending",
        "refresh-failed",
    ] {
        // refresh-failed は旧実体を作るため、最初の実体化は上限なしで通し、更新の直前に上限を掛ける。
        let bob_rows = if reader == "first-failed" || reader == "refresh-failed" {
            HEAVY
        } else {
            1
        };
        let build_limit = if reader == "refresh-failed" {
            usize::MAX
        } else {
            FAIL_LIMIT
        };
        let mut outs = Vec::new();
        for carol in carol_rows {
            let (mut core, _g) = build(
                &format!("t42n-read-{reader}-{carol}"),
                bob_rows,
                carol,
                build_limit,
            );
            match reader {
                "unmaterialized" => run_ok(&core, "alice", MV_NO_DATA),
                "first-pending" | "first-failed" => {
                    run_ok(&core, "alice", MV);
                    if reader == "first-failed" {
                        drain_materialization_jobs(&core);
                    }
                }
                _ => {
                    // 旧実体を作ってから更新する。
                    run_ok(&core, "alice", MV);
                    drain_materialization_jobs(&core);
                    if reader == "refresh-failed" {
                        let limits = MaterializationJobLimits::new(
                            FAIL_LIMIT,
                            Duration::from_secs(60),
                            0,
                            Duration::ZERO,
                        )
                        .expect("limits");
                        core = core.with_materialization_job_limits(limits);
                    }
                    // 基表を変え、更新が成功して再構築されたなら読み取りに現れる行を作る。
                    run_ok(
                        &core,
                        "bob",
                        "INSERT INTO docs (id, embedding, body) VALUES (7777, '[1.0,0.0]', 'bob-new') \
                         USING OPERATION_ID 't42n-refresh-new'",
                    );
                    run_ok(&core, "alice", REFRESH);
                    if reader == "refresh-failed" {
                        drain_materialization_jobs(&core);
                    }
                }
            }
            let out = run(&core, "bob", "SELECT body FROM mv");
            if reader.starts_with("refresh-") {
                // 更新は反映されていない（成功して再構築されたなら bob-new が見える）。旧実体を保持している。
                assert!(
                    out.starts_with("ok") && out.contains("bob-100") && !out.contains("bob-new"),
                    "{reader}/{carol}: {out}"
                );
                // ジョブの状態: 待ちは積まれたまま、失敗は捨てられて空。
                let cycle = core.run_materialization_cycle(Duration::ZERO);
                if reader == "refresh-pending" {
                    assert!(
                        !matches!(cycle, engine::core::MaterializationCycle::Idle),
                        "{reader}/{carol}: no queued job"
                    );
                } else {
                    assert!(
                        matches!(cycle, engine::core::MaterializationCycle::Idle),
                        "{reader}/{carol}: job still queued: {cycle:?}"
                    );
                }
            }
            if reader == "first-failed" {
                // 失敗が起きていること: 上限なしの同じ世界では bob の実体が読める（上限が 55000 の原因）。
                let (ctl, _cg) = build(
                    &format!("t42n-read-ctl-{carol}"),
                    bob_rows,
                    carol,
                    usize::MAX,
                );
                run_ok(&ctl, "alice", MV);
                drain_materialization_jobs(&ctl);
                let ok = run(&ctl, "bob", "SELECT body FROM mv");
                assert!(ok.starts_with("ok") && ok.contains("bob-100"), "{ok}");
            }
            for name in ["alice", "carol"] {
                assert!(!out.contains(name), "{reader}/{carol}: {out}");
            }
            outs.push(out);
        }
        assert_eq!(
            outs[0], outs[1],
            "{reader}: bob's response varies with carol's state"
        );
        results.push((reader, outs[0].clone()));
    }
    let get = |name: &str| {
        results
            .iter()
            .find(|(r, _)| *r == name)
            .map(|(_, o)| o.clone())
            .expect("reader state")
    };
    // 初回は、待ち・失敗・未実体化のどれも同じ固定文言の `55000`。
    let refused = get("first-pending");
    assert!(refused.starts_with("err 55000"), "{refused}");
    assert_eq!(get("first-failed"), refused);
    assert_eq!(get("unmaterialized"), refused);
    // 更新の待ち・失敗は、bob 自身の旧実体だけを返す。
    for name in ["refresh-pending", "refresh-failed"] {
        let out = get(name);
        assert!(out.starts_with("ok") && out.contains("bob-100"), "{out}");
    }
}

/// 掃除の滞留の世界が実際に要求を積んでいること（最初の 1 サイクルが何かを処理し、流しきると空になる）。
/// 他の世界の一致の比較が、滞留の無い世界どうしの比較にならないための前提。
#[test]
fn cleanup_backlog_world_actually_has_pending_requests() {
    let (core, _g) = new_core("t42n-backlog-pre", Other::CleanupBacklog);
    prepare(&core, Other::CleanupBacklog, None);
    let first = core.run_matview_cleanup_cycle();
    assert!(
        matches!(
            first,
            MatviewCleanupCycle::Worked | MatviewCleanupCycle::Skipped
        ),
        "no pending cleanup request: {first:?}"
    );
    drain_cleanup(&core);
    assert!(matches!(
        core.run_matview_cleanup_cycle(),
        MatviewCleanupCycle::Idle
    ));
}
