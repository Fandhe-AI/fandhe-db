//! DDL 済みの Tx の点照会（`NonTableProbe`）の fail-closed と、テナント境界の単体テスト
//! （Issue #3705・SQL-80 のポインタ。親 #3533。設計記録: `docs/design/explicit-transaction.md`
//! 「#3633 の実装記録」）。
//!
//! 呼び出し元の `EngineCore::with_search_path_lookup_src` の存在判定は `txn_overlay::overlay_relation`・
//! `overlay_sequence`・`overlay_index` を呼ぶ。重ね見は `EngineCore.storage`（private）のアドレスで照合するため、
//! 結合テストではなく `core` の子モジュールのここに置く。窓口（probe）なしで呼ばれたときの固定文言の `0A000` と、
//! 他テナントの同名 SCHEMA 配下の VIEW・SEQUENCE が名前解決へ現れないことを専用に固定する。

use super::{EngineCore, PathSnap};
use crate::kernel::CpuScalarProvider;
use crate::policy::PolicyContext;
use crate::sql::allowlist::SqlSurfaceError;
use crate::sql::mode::SessionState;
use crate::sql::transaction::SessionTransaction;
use crate::sql::txn_overlay::{
    overlay_index, overlay_relation, overlay_sequence, probe_of, OverlayRelation,
    TxnCatalogOverlayScope,
};
use crate::storage::{Storage, Visibility};
use crate::test_util::temp_db::{unique_db_path, CleanupGuard};

/// 固定文言（名前・内部キー・テナント名を含まない）。
const FIXED_MESSAGE: &str =
    "name resolution after DDL inside a transaction block is not supported on this path yet";

/// Tx 内で作っていない見張り名（`ddl_mark` は同じ Tx で作るため `Present` になり使えない）。
const SECRET: &str = "zz_secret_name";

fn new_core(tag: &str) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(tag);
    let guard = CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    (
        EngineCore::from_storage(storage, Box::new(CpuScalarProvider)),
        guard,
    )
}

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("tenant")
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

/// alice が DDL 済みの Tx（`ddl_mark` を作成）を開く。確定済みのデータは Tx を開く前に作っておく（write ゲート）。
fn open_ddl_txn<'e>(core: &'e EngineCore, s: &mut SessionState) -> SessionTransaction<'e> {
    let mut txn = core.new_session_transaction();
    for sql in ["BEGIN", "CREATE TABLE ddl_mark (id BIGINT PRIMARY KEY)"] {
        core.execute_sql_in_txn(&ctx("alice"), s, &mut txn, sql)
            .unwrap_or_else(|e| panic!("{sql}: {} {e}", e.wire_code()));
    }
    txn
}

fn assert_fixed(e: &SqlSurfaceError) {
    assert_eq!(e.wire_code(), "0A000");
    let msg = e.to_string();
    assert!(msg.contains(FIXED_MESSAGE), "{msg}");
    for leak in [SECRET, "#", "alice", "bob"] {
        assert!(!msg.contains(leak), "message leaks {leak}: {msg}");
    }
}

/// 重ね見を張った区間で窓口なしだと、3 種の存在判定のどれも名前を含まない固定文言の `0A000` で閉じる。
// intentional: docs/design/explicit-transaction.md
#[test]
fn overlay_without_probe_is_a_fixed_0a000_for_every_kind() {
    let (core, _g) = new_core("probe-0a000");
    let mut s = ddl_session();
    let txn = open_ddl_txn(&core, &mut s);
    let _scope = TxnCatalogOverlayScope::enter(&core.storage, &txn, &s, "SELECT 1")
        .expect("enter")
        .expect("overlay active");

    let rel = overlay_relation(&core.storage, SECRET, None)
        .err()
        .expect("relation");
    let seq = overlay_sequence(&core.storage, SECRET, None)
        .err()
        .expect("sequence");
    let idx = overlay_index(&core.storage, SECRET, None).expect_err("index");
    for e in [&rel, &seq, &idx] {
        assert_fixed(e);
    }
    assert_eq!(rel.to_string(), seq.to_string());
    assert_eq!(seq.to_string(), idx.to_string());

    // 対照: 窓口があれば同じキーは「write txn に無い」判定になる。
    let probe = probe_of(&txn).expect("probe");
    assert!(matches!(
        overlay_relation(&core.storage, SECRET, Some(probe)),
        Ok(OverlayRelation::AbsentFromWriteTxn)
    ));
    assert!(matches!(
        overlay_sequence(&core.storage, SECRET, Some(probe)),
        Ok(OverlayRelation::DroppedInWriteTxn)
    ));
    assert!(matches!(
        overlay_index(&core.storage, SECRET, Some(probe)),
        Ok(Some(false))
    ));
    // 境界: 同じ Tx で作った表は窓口なしでも `Present`（点照会が要らない）。
    assert!(matches!(
        overlay_relation(&core.storage, "ddl_mark", None),
        Ok(OverlayRelation::Present)
    ));
}

/// 重ね見が無い区間と別の `Storage` では、窓口なしでもエラーにせず確定済みカタログ側へ任せる。
#[test]
fn no_overlay_or_another_storage_needs_no_probe() {
    let (core, _g) = new_core("probe-none-a");
    let (other, _g2) = new_core("probe-none-b");
    let mut s = ddl_session();
    let txn = open_ddl_txn(&core, &mut s);

    let unknown = |storage: &Storage| {
        matches!(
            overlay_relation(storage, SECRET, None),
            Ok(OverlayRelation::Unknown)
        ) && matches!(
            overlay_sequence(storage, SECRET, None),
            Ok(OverlayRelation::Unknown)
        ) && matches!(overlay_index(storage, SECRET, None), Ok(None))
    };
    assert!(unknown(&core.storage), "before the scope");
    {
        let _scope = TxnCatalogOverlayScope::enter(&core.storage, &txn, &s, "SELECT 1")
            .expect("enter")
            .expect("active");
        assert!(unknown(&other.storage), "another storage");
    }
    assert!(unknown(&core.storage), "after the scope");
}

fn resolve_path(
    core: &EngineCore,
    s: &SessionState,
    txn: &SessionTransaction<'_>,
    with_probe: bool,
    sql: &str,
) -> Result<String, SqlSurfaceError> {
    let tokens = crate::sql::lexer::tokenize(sql).expect("tokenize");
    let wt = txn.write_txn().expect("write txn");
    let probe = if with_probe { probe_of(txn) } else { None };
    core.with_search_path_lookup_src("alice", s, Some(PathSnap::Writer(wt)), probe, |l| {
        crate::sql::search_path::resolve_statement_refs(s, &tokens, &[], l)
    })
    .map(|r| format!("{:?}", r.rewrites))
}

fn path_session(core: &EngineCore) -> SessionState {
    let mut s = ddl_session();
    core.execute_sql_in_session(&ctx("alice"), &mut s, "SET search_path TO s, public")
        .expect("set search_path");
    s
}

/// 名前解決の経路（`with_search_path_lookup_src`）でも、窓口なしは固定文言の `0A000` で閉じ、窓口ありなら解決できる。
// intentional: docs/design/explicit-transaction.md
#[test]
fn search_path_lookup_without_probe_fails_closed_after_ddl() {
    let (core, _g) = new_core("probe-path-0a000");
    auto(&core, "alice", "CREATE SCHEMA s");
    let mut s = path_session(&core);
    let txn = open_ddl_txn(&core, &mut s);
    let _scope = TxnCatalogOverlayScope::enter(&core.storage, &txn, &s, "SELECT 1")
        .expect("enter")
        .expect("active");

    let sql = "SELECT id FROM zz_secret_name";
    let err = resolve_path(&core, &s, &txn, false, sql).expect_err("fail closed");
    assert_fixed(&err);
    resolve_path(&core, &s, &txn, true, sql).expect("resolves with probe");
}

/// 解決結果（書き換えの表現。誤りは `wire_code` と文言）。
fn shape(r: Result<String, SqlSurfaceError>) -> String {
    match r {
        Ok(s) => s,
        Err(e) => format!("{} {e}", e.wire_code()),
    }
}

/// 双子の DB。bob が同名 SCHEMA `s` に VIEW・SEQUENCE を持つ（`others`）かどうか以外は同じ。
fn twin(tag: &str, others: bool) -> (EngineCore, CleanupGuard) {
    let (core, g) = new_core(tag);
    auto(&core, "alice", "CREATE SCHEMA s");
    auto(&core, "alice", "CREATE TABLE zz_v (id BIGINT PRIMARY KEY)");
    auto(&core, "alice", "CREATE SEQUENCE zz_q START 100");
    if others {
        auto(&core, "bob", "CREATE SCHEMA s");
        auto(&core, "bob", "CREATE TABLE s.base (id BIGINT PRIMARY KEY)");
        auto(&core, "bob", "CREATE VIEW s.zz_v AS SELECT id FROM s.base");
        auto(&core, "bob", "CREATE SEQUENCE s.zz_q START 900");
    }
    (core, g)
}

fn resolutions(core: &EngineCore) -> Vec<String> {
    let mut s = path_session(core);
    let txn = open_ddl_txn(core, &mut s);
    let _scope = TxnCatalogOverlayScope::enter(&core.storage, &txn, &s, "SELECT 1")
        .expect("enter")
        .expect("active");
    [
        "SELECT id FROM zz_v",
        "SELECT nextval('zz_q')",
        "SELECT id FROM zz_nobody_has",
    ]
    .iter()
    .map(|sql| shape(resolve_path(core, &s, &txn, true, sql)))
    .collect()
}

/// 他テナントの同名 SCHEMA 配下の VIEW・SEQUENCE の有無は、alice の点照会の解決結果を変えない。
#[test]
fn point_probe_never_resolves_to_another_tenants_schema_view_or_sequence() {
    let (x, _gx) = twin("probe-tenant-x", true);
    let (y, _gy) = twin("probe-tenant-y", false);
    let rx = resolutions(&x);
    let ry = resolutions(&y);
    assert_eq!(rx, ry, "other tenants' objects must be invisible");
    // alice の public の表・SEQUENCE の裸のキーへ解決される（SCHEMA の内部キーではない）。
    assert!(!rx[0].contains('#'), "{}", rx[0]);
    assert!(!rx[1].contains('#'), "{}", rx[1]);
}

/// 陽性対照: alice 自身の SCHEMA 配下の SEQUENCE は点照会で見つかり、内部キー（`#` 始まり）へ解決される。
#[test]
fn point_probe_finds_alices_own_schema_sequence() {
    let (core, _g) = new_core("probe-own-seq");
    auto(&core, "alice", "CREATE SCHEMA s");
    auto(&core, "alice", "CREATE SEQUENCE s.zz_own_q START 500");
    auto(&core, "alice", "CREATE SEQUENCE zz_own_q START 100");
    let mut s = path_session(&core);
    let txn = open_ddl_txn(&core, &mut s);
    let _scope = TxnCatalogOverlayScope::enter(&core.storage, &txn, &s, "SELECT 1")
        .expect("enter")
        .expect("active");
    let r = resolve_path(&core, &s, &txn, true, "SELECT nextval('zz_own_q')").expect("resolve");
    assert!(r.contains('#'), "resolved to the schema-resident key: {r}");
}

/// 同じ Tx で `DROP VIEW` した名前を表が取り直しても、確定済みのビューは「無い」と判定する（Issue #4335）。
#[test]
fn dropped_view_stays_absent_after_a_table_takes_its_name() {
    let (core, _g) = new_core("probe-view-absent");
    auto(&core, "alice", "CREATE TABLE b (id BIGINT PRIMARY KEY)");
    auto(&core, "alice", "CREATE VIEW n AS SELECT id FROM b");
    let mut s = ddl_session();
    let mut txn = open_ddl_txn(&core, &mut s);
    for sql in ["DROP VIEW n", "CREATE TABLE n (id BIGINT PRIMARY KEY)"] {
        core.execute_sql_in_txn(&ctx("alice"), &mut s, &mut txn, sql)
            .unwrap_or_else(|e| panic!("{sql}: {} {e}", e.wire_code()));
    }
    let _scope = TxnCatalogOverlayScope::enter(&core.storage, &txn, &s, "SELECT id FROM n")
        .expect("enter")
        .expect("overlay active");
    assert!(crate::sql::txn_overlay::overlay_view_absent(
        &core.storage,
        "n"
    ));
}
