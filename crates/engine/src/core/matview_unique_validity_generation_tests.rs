//! matview の一意性の有効性の状態が世代に結び付くこと（TABLE-42。Issue #4315）を、alice・bob・carol の 3 テナントで
//! SQL の本番経路（`execute_sql_in_session`）から検証するクレート内テスト。
//!
//! 各場面で bob が現行の世代の実体メタ（関門）を持つ状態を作り、世代の更新の前に読み取った旧世代の値を書き戻す。
//! 関門は通るので、世代の照合だけが旧世代の「有効」を止める。確かめること:
//! - `read_unique_validity` が Invalid
//! - bob の `REFRESH ... CONCURRENTLY` が固定文言の `55000`（適格判定は `ON CONFLICT` の適格と同じ入口を通る）
//! - bob の `INSERT ... ON CONFLICT` は matview への書き込みとして `42809` のまま
//! - alice の有効と `CONCURRENTLY` の成功が、他文脈の状態で変わらない
//!
//! 場面: `WITH NO DATA` の後の `WITH DATA`・同名の再作成・掃除の未完了・既存形式（v1）の値。

use super::matview_executor::MaterializationCycle;
use super::matview_job_tests::{key, new_core, run, run_ok, MV, TENANTS};
use super::EngineCore;
use crate::catalog::materialized::unique_validity::{
    put_raw_state_for_test, raw_state_for_test, read_unique_validity, v1_state_for_test,
    UniqueValidity,
};
use crate::catalog::IndexDef;
use crate::test_util::temp_db::CleanupGuard;
use redb::ReadableDatabase as _;
use UniqueValidity::{Invalid, Valid};

const INDEX: &str = "CREATE UNIQUE INDEX mv_body ON mv (body)";
const REFRESH: &str = "REFRESH MATERIALIZED VIEW mv";
const CONCURRENTLY: &str = "REFRESH MATERIALIZED VIEW CONCURRENTLY mv";
const NO_DATA: &str = "REFRESH MATERIALIZED VIEW mv WITH NO DATA";
const ON_CONFLICT: &str = "INSERT INTO mv (body) VALUES ('x') ON CONFLICT (body) DO NOTHING";

fn drain(core: &EngineCore) {
    assert_eq!(
        core.drain_materialization_jobs_for_test(10_000),
        MaterializationCycle::Idle
    );
}

/// 3 テナントとも実体化済みで、UNIQUE 索引が全文脈で有効な状態。
fn prepared(label: &str) -> (EngineCore, CleanupGuard) {
    let (core, g) = new_core(label);
    run_ok(&core, "alice", MV);
    drain(&core);
    run_ok(&core, "alice", INDEX);
    run_ok(&core, "alice", REFRESH);
    drain(&core);
    (core, g)
}

fn index_def(core: &EngineCore) -> IndexDef {
    core.storage
        .list_indexes()
        .expect("list")
        .into_iter()
        .find(|d| d.name == "mv_body")
        .expect("index")
}

fn validities(core: &EngineCore) -> [UniqueValidity; 3] {
    let def = index_def(core);
    let rt = core.storage.db().begin_read().expect("read");
    TENANTS.map(|t| read_unique_validity(&rt, &def, &key(t)).expect("validity"))
}

fn state_of(core: &EngineCore, tenant: &str) -> Vec<u8> {
    raw_state_for_test(&core.storage, "mv", &key(tenant)).expect("state")
}

/// 旧世代の値を bob へ書き戻したうえで、旧世代の「有効」が適格に使われないことを確かめる。
fn assert_old_generation_is_not_used(core: &EngineCore, old_bob: &[u8]) {
    put_raw_state_for_test(&core.storage, "mv", &key("bob"), old_bob);
    assert_eq!(validities(core), [Valid, Invalid, Valid]);
    let out = run(core, "bob", CONCURRENTLY);
    assert!(out.starts_with("err 55000"), "{out}");
    for secret in ["alice", "carol", "generation"] {
        assert!(!out.contains(secret), "{out}");
    }
    let out = run(core, "bob", ON_CONFLICT);
    assert!(out.starts_with("err 42809"), "{out}");
    // 他文脈の状態は alice の結果に影響しない。
    let out = run(core, "alice", CONCURRENTLY);
    assert!(out.starts_with("ok"), "{out}");
}

// intentional: docs/design/create-view.md
// 旧世代の一意性の「有効」は、関門（現行の世代のメタ）を通っても適格に使わない（WITH NO DATA の後の WITH DATA）
#[test]
fn old_generation_validity_is_not_used_after_no_data_then_with_data() {
    let (core, _g) = prepared("uvg-no-data");
    let old_bob = state_of(&core, "bob");
    run_ok(&core, "alice", NO_DATA);
    run_ok(&core, "alice", REFRESH);
    drain(&core);
    assert_eq!(validities(&core), [Valid, Valid, Valid]);
    assert_ne!(state_of(&core, "bob"), old_bob, "世代が値に載る");
    assert_old_generation_is_not_used(&core, &old_bob);
}

// intentional: docs/design/create-view.md
// 旧世代の一意性の「有効」は、関門（現行の世代のメタ）を通っても適格に使わない（同名の再作成）
#[test]
fn old_generation_validity_is_not_used_after_recreate() {
    let (core, _g) = prepared("uvg-recreate");
    let old_bob = state_of(&core, "bob");
    run_ok(&core, "alice", "DROP MATERIALIZED VIEW mv");
    run_ok(&core, "alice", MV);
    run_ok(&core, "alice", INDEX);
    drain(&core);
    assert_eq!(validities(&core), [Valid, Valid, Valid]);
    assert_old_generation_is_not_used(&core, &old_bob);
}

// intentional: docs/design/create-view.md
// 旧世代の一意性の「有効」は、関門を通っても適格に使わない（掃除が終わっていなくても、終わった後でも同じ）
#[test]
fn old_generation_validity_is_not_used_while_cleanup_is_pending() {
    let (core, _g) = prepared("uvg-cleanup-pending");
    let old_bob = state_of(&core, "bob");
    run_ok(&core, "alice", "DROP MATERIALIZED VIEW mv");
    run_ok(&core, "alice", MV);
    run_ok(&core, "alice", INDEX);
    drain(&core);
    // 掃除を流していないので、旧世代の実体が物理的に残っている。
    {
        use redb::TableHandle as _;
        let rt = core.storage.db().begin_read().expect("read");
        let rows_tables = rt
            .list_tables()
            .expect("list")
            .filter(|t| t.name().starts_with("matview_rows/"))
            .count();
        assert!(rows_tables >= 2, "旧世代の行表が残る: {rows_tables}");
    }
    assert_old_generation_is_not_used(&core, &old_bob);
    assert!(core.drain_matview_cleanup_for_test(10_000) > 0);
    assert_eq!(validities(&core), [Valid, Invalid, Valid]);
    let out = run(&core, "bob", CONCURRENTLY);
    assert!(out.starts_with("err 55000"), "{out}");
}

// intentional: docs/design/create-view.md
// 世代を確かめられない既存形式（v1）の状態は無効と読み、plain の REFRESH で v2 に戻る
#[test]
fn legacy_v1_validity_reads_invalid_until_a_plain_refresh_rewrites_it() {
    let (core, _g) = prepared("uvg-v1");
    let v1 = v1_state_for_test(&[index_def(&core)]);
    put_raw_state_for_test(&core.storage, "mv", &key("bob"), &v1);
    assert_eq!(validities(&core), [Valid, Invalid, Valid]);
    let out = run(&core, "bob", CONCURRENTLY);
    assert!(out.starts_with("err 55000"), "{out}");
    let out = run(&core, "alice", CONCURRENTLY);
    assert!(out.starts_with("ok"), "{out}");
    run_ok(&core, "bob", REFRESH);
    assert_eq!(validities(&core), [Valid, Valid, Valid]);
    let out = run(&core, "bob", CONCURRENTLY);
    assert!(out.starts_with("ok"), "{out}");
}
