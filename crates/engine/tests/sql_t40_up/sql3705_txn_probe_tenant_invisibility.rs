//! DDL 済みの Tx の名前解決（点照会）で、他テナントの同名 SCHEMA 配下の VIEW・SEQUENCE が見えないことの
//! 結合テスト（SQL-80・RLS のポインタ、Issue #3705。親 #3533。設計記録: `docs/design/explicit-transaction.md`
//! 「#3633 の実装記録」）。
//!
//! 双子の世界（bob・carol が同名 SCHEMA `s` に `zz_v`・`zz_q` を持つ世界 X と、持たない世界 Y）で、alice の
//! DDL 済みの Tx の応答の要約が完全に一致することで固定する。窓口なしの `0A000` は lib 内の
//! `core/txn_overlay_probe_tests.rs` の単体テストが固定する。

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::exec::Cell;
use engine::sql::mode::SessionState;
use engine::sql::transaction::SessionTransaction;
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::temp_db;
use temp_db::{unique_db_path, CleanupGuard};

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn ddl_session() -> SessionState {
    let mut s = SessionState::default();
    s.allow_ddl();
    s
}

fn auto(core: &EngineCore, tenant: &str, sql: &str) {
    core.execute_sql_in_session(&ctx(tenant), &mut ddl_session(), sql)
        .unwrap_or_else(|e| panic!("{sql}: {} {e}", e.wire_code()));
}

/// 世界を作る。`others` のときだけ bob・carol が同名 SCHEMA `s` に VIEW・SEQUENCE を持つ。
fn world(label: &str, others: bool) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(label);
    let storage = Storage::open(&path).expect("open storage");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider))
        .with_write_lock_wait(std::time::Duration::from_millis(150));
    let g = CleanupGuard(path);
    auto(&core, "alice", "CREATE SCHEMA s");
    auto(&core, "alice", "CREATE TABLE zz_v (id BIGINT PRIMARY KEY)");
    auto(&core, "alice", "INSERT INTO zz_v (id) VALUES (1), (2)");
    auto(&core, "alice", "CREATE SEQUENCE zz_q START 100");
    auto(&core, "alice", "CREATE SEQUENCE s.zz_own_q START 500");
    auto(&core, "alice", "CREATE SEQUENCE zz_own_q START 100");
    auto(
        &core,
        "alice",
        "CREATE TABLE p (id BIGINT PRIMARY KEY, n BIGINT)",
    );
    auto(
        &core,
        "alice",
        "CREATE TABLE dropme (id BIGINT PRIMARY KEY)",
    );
    if others {
        for t in ["bob", "carol"] {
            auto(&core, t, "CREATE SCHEMA s");
            auto(&core, t, "CREATE TABLE s.base (id BIGINT PRIMARY KEY)");
            auto(&core, t, "INSERT INTO s.base (id) VALUES (900)");
            auto(&core, t, "CREATE VIEW s.zz_v AS SELECT id FROM s.base");
            auto(&core, t, "CREATE SEQUENCE s.zz_q START 900");
            auto(&core, t, "CREATE VIEW s.zz_only_w AS SELECT id FROM s.base");
            auto(&core, t, "CREATE SEQUENCE s.zz_only_r START 900");
        }
    }
    (core, g)
}

fn alice_session(core: &EngineCore) -> SessionState {
    let mut s = ddl_session();
    core.execute_sql_in_session(&ctx("alice"), &mut s, "SET search_path TO s, public")
        .expect("set search_path");
    s
}

fn cells(out: &SqlOutcome) -> String {
    let rows = match out {
        SqlOutcome::Query(r) => &r.rows,
        SqlOutcome::Returning(r) => &r.result.rows,
        other => return format!("{other:?}"),
    };
    rows.iter()
        .map(|row| {
            row.cells
                .iter()
                .map(|c| match c {
                    Cell::SignedInteger(v) => v.to_string(),
                    Cell::Integer(v) => v.to_string(),
                    other => format!("{other:?}"),
                })
                .collect::<Vec<_>>()
                .join(",")
        })
        .collect::<Vec<_>>()
        .join(";")
}

static NEXT_ID: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(1);

fn insert_probe(seq: &str) -> String {
    let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!(
        "INSERT INTO p (id, n) VALUES ({id}, nextval('{seq}')) RETURNING n USING OPERATION_ID 'op-3705-{id}'"
    )
}

/// DDL の変種（probe の前に同じ Tx で実行する。`public` の表・`dropped`・SCHEMA 配下）。
const DDL_VARIANTS: [&str; 3] = [
    "CREATE TABLE ddl_mark (id BIGINT PRIMARY KEY)",
    "DROP TABLE dropme",
    "CREATE TABLE s.t2 (id BIGINT PRIMARY KEY)",
];

/// 1 本の probe の応答の要約（成功は行、失敗は `wire_code` と文言）。
fn summarize(core: &EngineCore, ddl: &str, probe: &str) -> String {
    let mut s = alice_session(core);
    let mut txn: SessionTransaction<'_> = core.new_session_transaction();
    let mut run = |sql: &str| core.execute_sql_in_txn(&ctx("alice"), &mut s, &mut txn, sql);
    run("BEGIN").expect("BEGIN");
    run(ddl).unwrap_or_else(|e| panic!("{ddl}: {} {e}", e.wire_code()));
    let r = match run(probe) {
        Ok(o) => format!("ok {}", cells(&o)),
        Err(e) => format!("err {} {e}", e.wire_code()),
    };
    let _ = run("ROLLBACK");
    r
}

/// 他テナントの同名 VIEW・SEQUENCE の有無は、alice の DDL 済みの Tx の応答（行・採番値・エラー文言）を変えない。
#[test]
fn others_same_named_view_and_sequence_never_change_alices_resolution() {
    let (x, _gx) = world("sql3705-x", true);
    let (y, _gy) = world("sql3705-y", false);
    let probes = [
        "SELECT id FROM zz_v ORDER BY id".to_string(),
        insert_probe("zz_q"),
        "SELECT id FROM zz_only_w".to_string(),
        insert_probe("zz_only_r"),
    ];
    let mut attempts = 0;
    for ddl in DDL_VARIANTS {
        for probe in &probes {
            let rx = summarize(&x, ddl, probe);
            let ry = summarize(&y, ddl, probe);
            assert_eq!(rx, ry, "{ddl} / {probe}");
            for leak in ["zz_only", "s.", "#", "bob", "carol", "900"] {
                if probe.contains("zz_only") && leak == "zz_only" {
                    continue;
                }
                assert!(!rx.contains(leak), "{ddl} / {probe}: leaks {leak}: {rx}");
            }
            attempts += 1;
        }
    }
    assert_eq!(attempts, 12);
    // 成功系は絶対値も固定する（bob・carol の 900 が出ない）。
    let ddl = DDL_VARIANTS[0];
    assert_eq!(summarize(&x, ddl, &probes[0]), "ok 1;2");
    // 採番は ROLLBACK でも進みうるため起点そのものではなく、public の `zz_q`（100 起点）の範囲で固定する。
    let seq = summarize(&x, ddl, &probes[1]);
    let n: i64 = seq
        .strip_prefix("ok ")
        .and_then(|v| v.parse().ok())
        .unwrap_or_else(|| panic!("unexpected: {seq}"));
    assert!((100..200).contains(&n), "public sequence value: {n}");
}

/// 陽性対照: alice 自身の SCHEMA の SEQUENCE は、DDL 済みの Tx の点照会で見つかり、世界によらず同じ値になる。
#[test]
fn alices_own_schema_sequence_is_found_by_the_point_probe() {
    let (x, _gx) = world("sql3705-own-x", true);
    let (y, _gy) = world("sql3705-own-y", false);
    let probe = insert_probe("zz_own_q");
    let ddl = DDL_VARIANTS[0];
    let rx = summarize(&x, ddl, &probe);
    assert_eq!(rx, summarize(&y, ddl, &probe));
    assert_eq!(rx, "ok 500", "resolved to the schema-resident sequence");
}

/// alice の DDL 済みの Tx の採番・COMMIT の後も、bob の SEQUENCE・VIEW は手つかずのまま。
#[test]
fn other_tenants_objects_are_untouched_after_alices_commit() {
    let (core, _g) = world("sql3705-commit", true);
    auto(
        &core,
        "bob",
        "CREATE TABLE s.bp (id BIGINT PRIMARY KEY, n BIGINT)",
    );
    let mut s = alice_session(&core);
    let mut txn = core.new_session_transaction();
    for sql in [
        "BEGIN",
        DDL_VARIANTS[0],
        insert_probe("zz_q").as_str(),
        "COMMIT",
    ] {
        core.execute_sql_in_txn(&ctx("alice"), &mut s, &mut txn, sql)
            .unwrap_or_else(|e| panic!("{sql}: {} {e}", e.wire_code()));
    }
    let out = core
        .execute_sql_in_session(
            &ctx("bob"),
            &mut ddl_session(),
            "INSERT INTO s.bp (id, n) VALUES (1, nextval('s.zz_q')) RETURNING n USING OPERATION_ID 'op-3705-bob'",
        )
        .expect("bob nextval");
    assert_eq!(cells(&out), "900", "bob's sequence is untouched");
    let out = core
        .execute_sql_in_session(&ctx("bob"), &mut ddl_session(), "SELECT id FROM s.zz_v")
        .expect("bob view");
    assert_eq!(cells(&out), "900");
}
