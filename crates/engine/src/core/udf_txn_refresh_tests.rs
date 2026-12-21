//! Tx 対応の UDF refresh（Issue #4350。SQL-80・SQL-66・SQL-40 のポインタ。設計記録:
//! `docs/design/explicit-transaction.md`「#4350 の実装記録」）の単体テスト。
//!
//! Tx 内の関数 DDL の後は、レジストリを write txn から読み、確定済みカタログの世代（遅れて届く bump）で
//! 上書きしない。COMMIT・ROLLBACK の後は確定済みカタログの状態へ戻る。

use super::EngineCore;
use crate::kernel::CpuScalarProvider;
use crate::policy::PolicyContext;
use crate::sql::mode::SessionState;
use crate::sql::transaction::SessionTransaction;
use crate::storage::{Storage, Visibility};
use crate::test_util::temp_db::{unique_db_path, CleanupGuard};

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
        .expect("valid tenant")
}

fn loaded_session(core: &EngineCore, tenant: &str) -> SessionState {
    let mut s = SessionState::default();
    s.allow_ddl();
    core.load_session_udfs(&ctx(tenant), &mut s)
        .expect("load udfs");
    s
}

fn auto(core: &EngineCore, tenant: &str, sql: &str) {
    let mut s = loaded_session(core, tenant);
    core.execute_sql_in_session(&ctx(tenant), &mut s, sql)
        .unwrap_or_else(|e| panic!("{sql}: {} {e}", e.wire_code()));
}

fn tx<'e>(
    core: &'e EngineCore,
    tenant: &str,
    s: &mut SessionState,
    txn: &mut SessionTransaction<'e>,
    sql: &str,
) -> Result<(), String> {
    core.execute_sql_in_txn(&ctx(tenant), s, txn, sql)
        .map(|_| ())
        .map_err(|e| e.wire_code().to_string())
}

const CALL_F: &str = "SELECT f(1) FROM t";
const CALL_G: &str = "SELECT g(1) FROM t";

fn setup(core: &EngineCore) {
    auto(core, "alice", "CREATE TABLE t (id BIGINT PRIMARY KEY)");
    auto(core, "alice", "INSERT INTO t (id) VALUES (1)");
    auto(core, "alice", "CREATE FUNCTION f(x) AS x + 1");
}

/// 遅れて届く世代の bump を再現しても、Tx 内の DROP・CREATE は保たれる（従来の入口でも `_in_txn` でも）。
#[test]
fn delayed_generation_bump_does_not_resurrect_dropped_functions() {
    let (core, _g) = new_core("udf-txn-refresh-bump");
    setup(&core);
    let mut s = loaded_session(&core, "alice");
    let mut txn = core.new_session_transaction();
    tx(&core, "alice", &mut s, &mut txn, "BEGIN").unwrap();
    tx(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "CREATE FUNCTION g(x) AS x + 2",
    )
    .unwrap();
    tx(&core, "alice", &mut s, &mut txn, "DROP FUNCTION f").unwrap();
    assert!(s.udfs().catalog_is_txn_bound());
    core.storage.bump_function_generation("alice");
    core.refresh_session_udfs(&ctx("alice"), &mut s);
    core.refresh_session_udfs_in_txn(&ctx("alice"), &mut s, &mut txn)
        .expect("refresh in txn");
    assert_eq!(tx(&core, "alice", &mut s, &mut txn, CALL_G), Ok(()));
    assert_eq!(
        tx(&core, "alice", &mut s, &mut txn, CALL_F),
        Err("42883".into())
    );
    tx(&core, "alice", &mut s, &mut txn, "ROLLBACK").unwrap();
}

/// ROLLBACK の後は消した関数が戻り、作った関数が消える。他セッションは未確定の関数を見ない。
#[test]
fn rollback_restores_committed_functions_and_hides_uncommitted_ones() {
    let (core, _g) = new_core("udf-txn-refresh-rollback");
    setup(&core);
    let mut s = loaded_session(&core, "alice");
    let mut other = loaded_session(&core, "alice");
    let mut bob = loaded_session(&core, "bob");
    let mut txn = core.new_session_transaction();
    tx(&core, "alice", &mut s, &mut txn, "BEGIN").unwrap();
    tx(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "CREATE FUNCTION g(x) AS x + 2",
    )
    .unwrap();
    tx(&core, "alice", &mut s, &mut txn, "DROP FUNCTION f").unwrap();
    core.refresh_session_udfs(&ctx("alice"), &mut other);
    core.refresh_session_udfs(&ctx("bob"), &mut bob);
    assert!(core
        .execute_sql_in_session(&ctx("alice"), &mut other, CALL_G)
        .is_err());
    assert!(core
        .execute_sql_in_session(&ctx("alice"), &mut other, CALL_F)
        .is_ok());
    tx(&core, "alice", &mut s, &mut txn, "ROLLBACK").unwrap();
    core.refresh_session_udfs(&ctx("alice"), &mut s);
    assert!(core
        .execute_sql_in_session(&ctx("alice"), &mut s, CALL_F)
        .is_ok());
    assert_eq!(
        core.execute_sql_in_session(&ctx("alice"), &mut s, CALL_G)
            .expect_err("g rolled back")
            .wire_code(),
        "42883"
    );
}

/// COMMIT の後は出所が `Stale` になり、次の refresh が確定済みカタログを読み直す。
#[test]
fn commit_marks_the_binding_stale() {
    let (core, _g) = new_core("udf-txn-refresh-commit");
    setup(&core);
    let mut s = loaded_session(&core, "alice");
    let mut txn = core.new_session_transaction();
    tx(&core, "alice", &mut s, &mut txn, "BEGIN").unwrap();
    tx(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "CREATE FUNCTION g(x) AS x + 2",
    )
    .unwrap();
    tx(&core, "alice", &mut s, &mut txn, "COMMIT").unwrap();
    assert!(!s.udfs().catalog_is_txn_bound());
    core.refresh_session_udfs(&ctx("alice"), &mut s);
    assert!(core
        .execute_sql_in_session(&ctx("alice"), &mut s, CALL_G)
        .is_ok());
}

/// write txn の関数の表が壊れていると、入れ直しは固定文言の `XX000` で、確定済みカタログへは落ちず、
/// Tx は失敗状態になる（登録は空のまま）。
#[test]
fn txn_read_failure_is_fixed_internal_and_fails_the_txn() {
    let (core, _g) = new_core("udf-txn-refresh-fail");
    setup(&core);
    let mut s = loaded_session(&core, "alice");
    let mut txn = core.new_session_transaction();
    tx(&core, "alice", &mut s, &mut txn, "BEGIN").unwrap();
    tx(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "CREATE FUNCTION g(x) AS x + 2",
    )
    .unwrap();
    {
        let w = txn.write_txn().expect("writer");
        let mut table = w
            .open_table(crate::catalog::function::FUNCTIONS_TABLE)
            .expect("table");
        table
            .insert(("alice", "broken", ""), b"SECRETFRAGMENT".as_slice())
            .expect("insert");
    }
    let e = core
        .execute_sql_in_txn(&ctx("alice"), &mut s, &mut txn, "DROP FUNCTION f")
        .expect_err("reload fails");
    assert_eq!(e.wire_code(), "XX000");
    assert!(!e.to_string().contains("SECRET"));
    assert_eq!(
        txn.status(),
        crate::sql::transaction::TransactionStatus::Failed
    );
    assert!(s.udfs().get("f").is_none() && s.udfs().get("g").is_none());
}

/// 束縛した scope と異なるテナントの ctx では、カタログ由来を全部消して固定文言の `XX000`。
#[test]
fn other_tenant_ctx_clears_catalog_entries() {
    let (core, _g) = new_core("udf-txn-refresh-scope");
    setup(&core);
    let mut s = loaded_session(&core, "alice");
    let mut txn = core.new_session_transaction();
    tx(&core, "alice", &mut s, &mut txn, "BEGIN").unwrap();
    tx(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "CREATE FUNCTION g(x) AS x + 2",
    )
    .unwrap();
    s.udfs_mut().mark_catalog_stale();
    let e = core
        .refresh_session_udfs_in_txn(&ctx("bob"), &mut s, &mut txn)
        .expect_err("scope mismatch");
    assert_eq!(e.wire_code(), "XX000");
    assert!(s.udfs().get("f").is_none() && s.udfs().get("g").is_none());
}

/// Txn 束縛済みでも、別テナントの ctx では登録を消して固定文言の `XX000`、Tx は失敗状態になる。
#[test]
fn other_tenant_ctx_clears_txn_bound_entries() {
    let (core, _g) = new_core("udf-txn-refresh-scope-bound");
    setup(&core);
    let mut s = loaded_session(&core, "alice");
    let mut txn = core.new_session_transaction();
    tx(&core, "alice", &mut s, &mut txn, "BEGIN").unwrap();
    tx(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "CREATE FUNCTION g(x) AS x + 2",
    )
    .unwrap();
    core.refresh_session_udfs_in_txn(&ctx("alice"), &mut s, &mut txn)
        .unwrap();
    assert!(s.udfs().catalog_is_txn_bound());
    let e = core
        .refresh_session_udfs_in_txn(&ctx("bob"), &mut s, &mut txn)
        .expect_err("scope mismatch");
    assert_eq!(e.wire_code(), "XX000");
    assert!(s.udfs().get("f").is_none() && s.udfs().get("g").is_none());
    assert_eq!(
        txn.status(),
        crate::sql::transaction::TransactionStatus::Failed
    );
}
