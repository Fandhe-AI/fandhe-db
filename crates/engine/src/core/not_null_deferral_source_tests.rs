//! UPDATE の NOT NULL 検査の延期判定が、渡された読み取り元（確定済みカタログ・共有 write txn・
//! トリガ本体の窓口）のトリガ定義に従うことの単体テスト（Issue #4019・SQL-80 のポインタ。設計記録:
//! `docs/design/explicit-transaction.md`「#4019 の実装記録」）。
//!
//! 本番の呼び出し元は書き込み先に合わせて読み取り元を選ぶ。トリガ DDL を同じ Tx に積む入口は
//! guarded（#3713）なので、ここでは catalog の関数で write txn へ直接トリガを積み、許可リストを通らない
//! 内側の振る舞いを固定する。判定は定義（カタログ）だけを読み、行は読まない。

use super::not_null_deferral::{update_triggers_defer_not_null, DeferTriggerSource};
use super::EngineCore;
use crate::catalog::trigger::{
    encode_trigger_def, TriggerDef, TriggerEvents, TriggerLevel, TriggerTiming, TRIGGERS_TABLE,
};
use crate::kernel::CpuScalarProvider;
use crate::policy::PolicyContext;
use crate::sql::mode::SessionState;
use crate::storage::{Storage, Visibility};
use crate::test_util::temp_db::{unique_db_path, CleanupGuard};
use crate::trigger::write_handle::TriggerWriteHandle;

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

fn trigger(name: &str, timing: TriggerTiming, level: TriggerLevel, bits: u8) -> TriggerDef {
    TriggerDef {
        id: 1,
        name: name.to_string(),
        timing,
        events: TriggerEvents::from_bits(bits).expect("events"),
        level,
        update_of: Vec::new(),
        function_key: "f".to_string(),
        tg_args: Vec::new(),
        when_sql: None,
    }
}

fn before_row() -> TriggerDef {
    trigger(
        "trg",
        TriggerTiming::Before,
        TriggerLevel::Row,
        TriggerEvents::UPDATE,
    )
}

fn put_in(w: &redb::WriteTransaction, key: &str, scope: &str, def: &TriggerDef) {
    let bytes = encode_trigger_def(def).expect("encode");
    w.open_table(TRIGGERS_TABLE)
        .expect("open")
        .insert((key, scope, def.name.as_str()), bytes.as_slice())
        .expect("insert");
}

fn remove_in(w: &redb::WriteTransaction, key: &str, scope: &str, name: &str) {
    w.open_table(TRIGGERS_TABLE)
        .expect("open")
        .remove((key, scope, name))
        .expect("remove");
}

/// 確定済みカタログへ直接トリガ定義を置く（別の write txn を commit する）。
fn put_committed(core: &EngineCore, key: &str, scope: &str, def: &TriggerDef) {
    let w = core.storage.db().begin_write().expect("begin");
    put_in(&w, key, scope, def);
    w.commit().expect("commit");
}

/// 共有 write txn を持つ Tx を開く（表への ALTER で writer を確保する）。
fn open_tx<'e>(
    core: &'e EngineCore,
    s: &mut SessionState,
) -> crate::sql::transaction::SessionTransaction<'e> {
    let mut txn = core.new_session_transaction();
    for sql in ["BEGIN", "ALTER TABLE t ADD COLUMN w INTEGER"] {
        core.execute_sql_in_txn(&ctx("alice"), s, &mut txn, sql)
            .unwrap_or_else(|e| panic!("{sql}: {} {e}", e.wire_code()));
    }
    txn
}

fn setup(tag: &str) -> (EngineCore, CleanupGuard, SessionState) {
    let (core, g) = new_core(tag);
    let mut s = SessionState::default();
    s.allow_ddl();
    core.execute_sql_in_session(
        &ctx("alice"),
        &mut s,
        "CREATE TABLE t (id BIGINT PRIMARY KEY, x INTEGER NOT NULL)",
    )
    .expect("create");
    (core, g, s)
}

fn deferred(
    core: &EngineCore,
    tenant: &str,
    source: DeferTriggerSource<'_>,
    key: &str,
    cols: &[&str],
) -> bool {
    core.defer_not_null_scope_for_update(&ctx(tenant), source, key, cols)
        .is_some()
}

#[test]
fn pure_rule_follows_timing_level_event_and_update_of() {
    let sets = ["x"];
    assert!(update_triggers_defer_not_null(&[before_row()], &sets));
    let mut of_x = before_row();
    of_x.update_of = vec!["x".to_string()];
    assert!(update_triggers_defer_not_null(&[of_x.clone()], &sets));
    assert!(!update_triggers_defer_not_null(&[of_x], &["y"]));
    let after = trigger(
        "a",
        TriggerTiming::After,
        TriggerLevel::Row,
        TriggerEvents::UPDATE,
    );
    let stmt = trigger(
        "s",
        TriggerTiming::Before,
        TriggerLevel::Statement,
        TriggerEvents::UPDATE,
    );
    let ins = trigger(
        "i",
        TriggerTiming::Before,
        TriggerLevel::Row,
        TriggerEvents::INSERT,
    );
    assert!(!update_triggers_defer_not_null(&[after, stmt, ins], &sets));
    assert!(!update_triggers_defer_not_null(&[], &sets));
}

#[test]
fn write_txn_added_trigger_defers_but_committed_does_not() {
    let (core, _g, mut s) = setup("nnd-add");
    let txn = open_tx(&core, &mut s);
    let w = txn.write_txn().expect("writer");
    put_in(w, "t", "alice", &before_row());
    assert!(deferred(
        &core,
        "alice",
        DeferTriggerSource::WriteTxn(w),
        "t",
        &["x"]
    ));
    assert!(!deferred(
        &core,
        "alice",
        DeferTriggerSource::Committed,
        "t",
        &["x"]
    ));
}

#[test]
fn write_txn_dropped_trigger_does_not_defer_but_committed_does() {
    let (core, _g, mut s) = setup("nnd-drop");
    put_committed(&core, "t", "alice", &before_row());
    let txn = open_tx(&core, &mut s);
    let w = txn.write_txn().expect("writer");
    remove_in(w, "t", "alice", "trg");
    assert!(!deferred(
        &core,
        "alice",
        DeferTriggerSource::WriteTxn(w),
        "t",
        &["x"]
    ));
    assert!(deferred(
        &core,
        "alice",
        DeferTriggerSource::Committed,
        "t",
        &["x"]
    ));
    drop(txn);
    // V4: 中断した write txn の内容は確定済みの判定に残らない。
    assert!(deferred(
        &core,
        "alice",
        DeferTriggerSource::Committed,
        "t",
        &["x"]
    ));
}

#[test]
fn write_txn_rekeyed_trigger_follows_the_new_key_only() {
    let (core, _g, mut s) = setup("nnd-rekey");
    put_committed(&core, "t", "alice", &before_row());
    let txn = open_tx(&core, &mut s);
    let w = txn.write_txn().expect("writer");
    crate::catalog::trigger::rename_table_in_txn(w, "t", "t2").expect("rename");
    assert!(deferred(
        &core,
        "alice",
        DeferTriggerSource::WriteTxn(w),
        "t2",
        &["x"]
    ));
    assert!(!deferred(
        &core,
        "alice",
        DeferTriggerSource::WriteTxn(w),
        "t",
        &["x"]
    ));
    assert!(deferred(
        &core,
        "alice",
        DeferTriggerSource::Committed,
        "t",
        &["x"]
    ));
    assert!(!deferred(
        &core,
        "alice",
        DeferTriggerSource::Committed,
        "t2",
        &["x"]
    ));
}

#[test]
fn other_tenant_triggers_never_change_the_decision() {
    let (core, _g, mut s) = setup("nnd-tenant");
    put_committed(&core, "t", "bob", &before_row());
    let txn = open_tx(&core, &mut s);
    let w = txn.write_txn().expect("writer");
    put_in(w, "t", "carol", &before_row());
    assert!(!deferred(
        &core,
        "alice",
        DeferTriggerSource::WriteTxn(w),
        "t",
        &["x"]
    ));
    assert!(!deferred(
        &core,
        "alice",
        DeferTriggerSource::Committed,
        "t",
        &["x"]
    ));
}

#[test]
fn unreadable_write_txn_does_not_defer_and_does_not_fall_back_to_committed() {
    let (core, _g, mut s) = setup("nnd-failclosed");
    put_committed(&core, "t", "alice", &before_row());
    let txn = open_tx(&core, &mut s);
    let w = txn.write_txn().expect("writer");
    w.open_table(TRIGGERS_TABLE)
        .expect("open")
        .insert(("t", "alice", "trg"), [0xffu8, 0, 0].as_slice())
        .expect("insert garbage");
    assert!(!deferred(
        &core,
        "alice",
        DeferTriggerSource::WriteTxn(w),
        "t",
        &["x"]
    ));
    assert!(deferred(
        &core,
        "alice",
        DeferTriggerSource::Committed,
        "t",
        &["x"]
    ));
}

#[test]
fn trigger_handle_reads_the_outer_write_txn() {
    let (core, _g, mut s) = setup("nnd-handle");
    let txn = open_tx(&core, &mut s);
    let w = txn.write_txn().expect("writer");
    let c = ctx("alice");
    let handle = TriggerWriteHandle::new(w, &c, None);
    assert!(!deferred(
        &core,
        "alice",
        DeferTriggerSource::TriggerHandle(&handle),
        "t",
        &["x"]
    ));
    put_in(w, "t", "alice", &before_row());
    assert!(deferred(
        &core,
        "alice",
        DeferTriggerSource::TriggerHandle(&handle),
        "t",
        &["x"]
    ));
}
