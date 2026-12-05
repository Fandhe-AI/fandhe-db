//! DROP・連鎖削除が実体を消さず掃除要求を書くことを、SQL の production 経路と alice・bob・carol の 3 テナントで
//! 検証するクレート内テスト（TABLE-42。Issue #3947。設計記録: `docs/design/matview-materialization-boundary.md` 5 節）。
//!
//! 固定すること:
//! - alice の DROP の後、3 テナントのどの文脈からも `42P01`（固定文言）になり、同名で作り直した後も古い実体を返さない
//! - DROP は全文脈の実体メタ・行表を同じ txn で消さず、（名前・世代）の掃除要求を 1 件書く（物理的な削除は #3949）
//! - 共有 write txn の public の連鎖削除（`DROP TABLE ... CASCADE`）も同じ関数を通り、COMMIT で要求が残り
//!   ROLLBACK では残らない。確認点 `matview_meta_scan`・`matview_meta_remove` は通らず、実体を持つ文脈数に依存しない

use super::EngineCore;
use crate::catalog::materialized::cleanup_requests::list_cleanup_requests_page_in;
use crate::catalog::{ColumnDef, ColumnType, TableSchema};
use crate::interrupt::take_site_log;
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

/// `holders` の各テナントに private 行を 1 件ずつ置き、そのテナントだけを実体化対象にした core。
fn new_core(label: &str, holders: &[&str]) -> (EngineCore, CleanupGuard) {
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
    for (i, t) in holders.iter().enumerate() {
        seed(&storage, t, i as u64 + 1, &format!("{t}-old"));
    }
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider))
        .with_materialization_contexts(holders.iter().map(|t| ctx(t)).collect());
    (core, CleanupGuard(path))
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

fn read_all(core: &EngineCore) -> [String; 3] {
    TENANTS.map(|t| run(core, t, "SELECT body FROM mv"))
}

fn request_count(core: &EngineCore) -> usize {
    let rt = core.storage.db().begin_read().expect("read");
    list_cleanup_requests_page_in(&rt, None, 256)
        .expect("list")
        .entries
        .len()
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
fn drop_is_invisible_to_every_tenant_and_a_recreated_matview_never_returns_old_entities() {
    let (core, _g) = new_core("drop-cleanup-sql", &TENANTS);
    run_ok(&core, "alice", MV);
    core.drain_materialization_jobs_for_test(10_000);
    assert!(read_all(&core).iter().all(|o| o.starts_with("ok")));
    let before = rows_tables(&core);
    run_ok(&core, "alice", "DROP MATERIALIZED VIEW mv");
    // 実体は物理的に残り（掃除ジョブ #3949 まで）、要求が 1 件だけ書かれる。
    assert_eq!(rows_tables(&core), before);
    assert_eq!(request_count(&core), 1);
    let gone = TENANTS.map(|t| run(&core, t, "SELECT body FROM mv"));
    assert!(gone.iter().all(|o| o.starts_with("err 42P01")), "{gone:?}");
    assert!(gone.iter().all(|o| o == &gone[0]), "{gone:?}");
    // 同名の作り直しは掃除の完了を待たずに成功し、新しい世代の行だけを返す。
    run_ok(
        &core,
        "alice",
        "UPDATE docs SET body = 'alice-new' WHERE id = 1",
    );
    run_ok(&core, "alice", MV);
    core.drain_materialization_jobs_for_test(10_000);
    let [a, b, c] = read_all(&core);
    assert!(a.contains("alice-new") && !a.contains("alice-old"), "{a}");
    assert!(b.contains("bob-old") && !b.contains("alice"), "{b}");
    assert!(c.contains("carol-old") && !c.contains("alice"), "{c}");
    // WITH NO DATA で作り直すと、どの文脈にも古い実体を見せず、全テナントで同一の `55000`。
    run_ok(&core, "alice", "DROP MATERIALIZED VIEW mv");
    run_ok(
        &core,
        "alice",
        "CREATE MATERIALIZED VIEW mv AS SELECT body FROM docs WITH NO DATA",
    );
    let nodata = read_all(&core);
    assert!(
        nodata.iter().all(|o| o.starts_with("err 55000")),
        "{nodata:?}"
    );
    assert!(nodata.iter().all(|o| o == &nodata[0]), "{nodata:?}");
}

/// 共有 write txn の public の連鎖削除。COMMIT は要求を残し、ROLLBACK は何も残さない。
#[test]
fn cascade_in_a_transaction_writes_the_request_only_on_commit() {
    for (end, expected) in [("COMMIT", 1usize), ("ROLLBACK", 0usize)] {
        let (core, _g) = new_core("drop-cleanup-cascade", &TENANTS);
        run_ok(&core, "alice", MV);
        core.drain_materialization_jobs_for_test(10_000);
        let before = rows_tables(&core);
        let mut session = SessionState::default();
        session.allow_ddl();
        let mut txn = core.new_session_transaction();
        let mut step = |sql: &str| {
            core.execute_sql_in_txn(&ctx("alice"), &mut session, &mut txn, sql)
                .unwrap_or_else(|e| panic!("{sql}: {e:?}"))
        };
        step("BEGIN");
        step("DROP TABLE docs CASCADE");
        step(end);
        // どちらの場合も、他文脈の行表には触れない。
        assert_eq!(rows_tables(&core), before, "{end}");
        assert_eq!(request_count(&core), expected, "{end}");
        let reads = read_all(&core);
        if expected == 1 {
            assert!(
                reads.iter().all(|o| o.starts_with("err 42P01")),
                "{reads:?}"
            );
        } else {
            assert!(reads.iter().all(|o| o.starts_with("ok")), "{reads:?}");
        }
    }
}

/// 実体を持つ文脈が 1 でも 3 でも、連鎖削除が通る確認点の集合は同じで、全文脈の実体メタの走査・削除の確認点を通らない。
#[test]
fn cascade_work_does_not_depend_on_the_number_of_contexts_holding_entities() {
    let sites = |holders: &[&str]| {
        let (core, _g) = new_core("drop-cleanup-work", holders);
        run_ok(&core, holders[0], MV);
        core.drain_materialization_jobs_for_test(10_000);
        let mut session = SessionState::default();
        session.allow_ddl();
        let mut txn = core.new_session_transaction();
        let mut step = |sql: &str| {
            core.execute_sql_in_txn(&ctx(holders[0]), &mut session, &mut txn, sql)
                .unwrap_or_else(|e| panic!("{sql}: {e:?}"))
        };
        step("BEGIN");
        let _ = take_site_log();
        step("DROP TABLE docs CASCADE");
        let fired: Vec<&'static str> = take_site_log().iter().map(|r| r.0).collect();
        step("COMMIT");
        fired
    };
    let one = sites(&["alice"]);
    let three = sites(&["alice", "bob", "carol"]);
    for site in one.iter().chain(three.iter()) {
        assert!(
            *site != "matview_meta_scan" && *site != "matview_meta_remove",
            "{site}"
        );
    }
    // 元の表の行数（ledger・行の走査）は文脈数に比例して増えるので、matview の実体に関わる確認点だけを比べる。
    let matview_sites = |v: &[&'static str]| -> Vec<&'static str> {
        v.iter()
            .copied()
            .filter(|s| s.starts_with("matview"))
            .collect()
    };
    assert_eq!(matview_sites(&one), matview_sites(&three));
}

/// 自動コミットの `DROP SCHEMA ... CASCADE`（配下の matview を連鎖削除する）も要求を 1 件書き、実体は残る。
#[test]
fn drop_schema_cascade_writes_the_request_and_keeps_the_entities() {
    let (core, _g) = new_core("drop-cleanup-schema", &TENANTS);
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
    let before = rows_tables(&core);
    run_ok(&core, "alice", "DROP SCHEMA sc CASCADE");
    assert_eq!(rows_tables(&core), before);
    assert_eq!(request_count(&core), 1);
}
