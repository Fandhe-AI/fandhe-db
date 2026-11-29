//! Tx 内の `CREATE MATERIALIZED VIEW` を `ROLLBACK`／`ROLLBACK TO` した後に、表単位の世代が再利用される
//! ことの単体テスト（Issue #3634・SQL-80・TABLE-42 のポインタ。設計記録: `docs/design/explicit-transaction.md` V4）。
//!
//! 結合テスト `tests/table_rls/sql80_txn_matview_generation_reuse.rs` は「世代を鍵にする状態に巻き戻した内容が
//! 残らない」ことを外から固定する。その前提（巻き戻した番号が次の commit で実際に再利用されること）は、世代の
//! 読み取り口 `Storage::table_generation` が `pub(crate)` のため、crate 内のここで固定する。前提が崩れる
//! （世代が再利用されなくなる）と結合テストが検査として意味を失うため、先に本テストが落ちる。

use crate::catalog::{ColumnDef, ColumnType, TableSchema};
use crate::core::EngineCore;
use crate::kernel::CpuScalarProvider;
use crate::policy::PolicyContext;
use crate::sql::mode::SessionState;
use crate::storage::{Storage, Visibility};
use crate::test_util::temp_db::{unique_db_path, CleanupGuard};

fn alice() -> PolicyContext {
    PolicyContext::with_visibilities("alice", [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn new_core(tag: &str) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(tag);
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
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider))
        .with_materialization_contexts(vec![alice()]);
    (core, guard)
}

/// 文を明示 Tx の中で順に実行する（`BEGIN` から `ROLLBACK`／`COMMIT` までを呼び出し側が並べる）。
fn run_tx(core: &EngineCore, stmts: &[&str]) {
    let mut session = SessionState::default();
    session.allow_ddl();
    let mut txn = core.new_session_transaction();
    for sql in stmts {
        core.execute_sql_in_txn(&alice(), &mut session, &mut txn, sql)
            .unwrap_or_else(|e| panic!("{sql}: {} {e}", e.wire_code()));
    }
}

fn run_auto(core: &EngineCore, sql: &str) {
    let mut session = SessionState::default();
    session.allow_ddl();
    core.execute_sql_in_session(&alice(), &mut session, sql)
        .unwrap_or_else(|e| panic!("{sql}: {} {e}", e.wire_code()));
}

fn generation(core: &EngineCore) -> u64 {
    core.storage.table_generation("mv").expect("generation")
}

const CREATE: &str = "CREATE MATERIALIZED VIEW mv AS SELECT body FROM docs";

/// `ROLLBACK` した CREATE の世代は確定値へ戻り、次の commit が同じ番号を再び使う。
#[test]
fn rollback_returns_generation_and_the_next_commit_reuses_it() {
    let (core, _g) = new_core("gen-reuse-rb");
    let g0 = generation(&core);
    run_tx(&core, &["BEGIN", CREATE, "ROLLBACK"]);
    assert_eq!(generation(&core), g0);
    run_auto(&core, CREATE);
    assert_eq!(
        generation(&core),
        g0 + 1,
        "the rolled-back bump is reused by the next commit"
    );
}

/// `ROLLBACK TO` した CREATE の番号も、同じ Tx の作り直しと COMMIT の後で確定値 + 1 に収まる（再利用）。
#[test]
fn rollback_to_savepoint_reuses_the_generation_inside_the_same_transaction() {
    let (core, _g) = new_core("gen-reuse-rbto");
    let g0 = generation(&core);
    run_tx(
        &core,
        &[
            "BEGIN",
            "SAVEPOINT s",
            CREATE,
            "ROLLBACK TO s",
            "CREATE MATERIALIZED VIEW mv AS SELECT body FROM docs WITH NO DATA",
            "COMMIT",
        ],
    );
    assert_eq!(generation(&core), g0 + 1);
}
