//! `ALTER TABLE DROP COLUMN` と `DROP SEQUENCE` の中断確認点の固定テスト（Issue #3647）。
//! `rename_interrupt_tests` と同じ手法で、依存の数・カタログ全体・全テナント分の行に比例するループの確認点が
//! 期限切れ・切断を検出すること、最後の書き込みの後に最終確認が 1 回だけあること、中断した文が何も残さないことを
//! 固定する。あわせて、同じ共有本体を通る他の DROP 経路（`DROP TABLE`・`DROP SCHEMA CASCADE`・
//! `ALTER SEQUENCE RENAME`）が新しい確認点を通らないこと（中断した文が DDL 印を残す退行の防止）を固定する。

use super::*;
use crate::core::EngineCore;
use crate::interrupt::{install_fire_at_nth_check, take_site_log, InterruptReason, InterruptScope};
use crate::kernel::CpuScalarProvider;
use crate::policy::PolicyContext;
use crate::sql::allowlist::SqlSurfaceError;
use crate::sql::mode::SessionState;
use crate::sql::transaction::TransactionStatus;
use crate::storage::Visibility;
use crate::test_util::temp_db::{unique_db_path, CleanupGuard};
use std::collections::BTreeSet;

/// 今回足した確認点の名前（他の DROP 経路がこれを通ってはならない）。
const NEW_SITES: &[&str] = &[
    "drop_seq_owned_scan",
    "drop_seq_owned_deps",
    "drop_seq_owned_remove",
    "seq_dependents_owned",
    "seq_dependents_list",
    "seq_dependents_scan",
    "sequence_state_sweep_1",
    "sequence_state_sweep_2",
    "index_defs_retain_scan",
    "index_defs_retain_remove",
    "index_defs_retain_gin",
    "drop_sequence_final",
];

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn operator() -> SessionState {
    let mut s = SessionState::default();
    s.bind_role_ids(1, 1);
    s.allow_ddl();
    s
}

/// 依存確認の表ループが複数回まわるよう無関係な表を置き、DROP COLUMN の対象（索引・列 ACL・所有 SEQUENCE）と
/// DROP SEQUENCE の対象（状態行を 2 テナント分・ACL）を持つ fixture。
fn setup(label: &str) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(label);
    let guard = CleanupGuard(path.clone());
    let core = EngineCore::from_storage(
        Storage::open(&path).expect("open storage"),
        Box::new(CpuScalarProvider),
    );
    let run = |tenant: &str, sql: &str| {
        core.execute_sql_in_session(&ctx(tenant), &mut operator(), sql)
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    };
    run("tenant-a", "CREATE ROLE bob");
    run(
        "tenant-a",
        "CREATE TABLE t (id BIGINT PRIMARY KEY, n SERIAL, d INT, e INT, j JSONB)",
    );
    run("tenant-a", "CREATE INDEX t_d_idx ON t (d)");
    run("tenant-a", "CREATE INDEX t_j_idx ON t USING gin (j)");
    run("tenant-a", "GRANT SELECT (d) ON t TO bob");
    run("tenant-a", "ALTER TABLE t ENABLE ROW LEVEL SECURITY");
    run("tenant-a", "CREATE POLICY p ON t FOR SELECT USING (id > 0)");
    for name in ["o1", "o2", "o3"] {
        run(
            "tenant-a",
            &format!("CREATE TABLE {name} (id BIGINT PRIMARY KEY, v INT)"),
        );
    }
    run("tenant-a", "CREATE SEQUENCE s");
    run(
        "tenant-a",
        "INSERT INTO o1 (id, v) VALUES (nextval('s'), 1) USING OPERATION_ID 'op-a'",
    );
    run(
        "tenant-b",
        "INSERT INTO o1 (id, v) VALUES (nextval('s'), 1) USING OPERATION_ID 'op-b'",
    );
    run("tenant-a", "GRANT USAGE ON SEQUENCE s TO bob");
    (core, guard)
}

fn set(names: &[&'static str]) -> BTreeSet<&'static str> {
    names.iter().copied().collect()
}

/// `sql` を Tx 内で実行し（最後は ROLLBACK）、プローブの発火位置 n を 0 から 1 つずつ進めて、最初に発火した
/// 名前付き確認点の集合を返す。各 n で ROLLBACK の後に `verify` を呼び、何も残っていないことを確かめさせる。
fn first_fired_sites(
    core: &EngineCore,
    sql: &str,
    verify: impl Fn(&EngineCore),
) -> BTreeSet<&'static str> {
    let mut session = operator();
    let mut fired_names = BTreeSet::new();
    for n in 0..5000u32 {
        let mut txn = core.new_session_transaction();
        core.execute_sql_in_txn(&ctx("tenant-a"), &mut session, &mut txn, "BEGIN")
            .expect("begin");
        let _ = take_site_log();
        let g = install_fire_at_nth_check(n);
        let r = core.execute_sql_in_txn(&ctx("tenant-a"), &mut session, &mut txn, sql);
        drop(g);
        let log = take_site_log();
        let completed = match r {
            Ok(_) => true,
            Err(SqlSurfaceError::QueryCanceled { .. }) => {
                assert_eq!(txn.status(), TransactionStatus::Failed, "n={n}");
                if let Some(rec) = log.iter().find(|rec| rec.3) {
                    fired_names.insert(rec.0);
                }
                false
            }
            Err(e) => panic!("{sql}: probe n={n}: {e:?}"),
        };
        core.execute_sql_in_txn(&ctx("tenant-a"), &mut session, &mut txn, "ROLLBACK")
            .expect("rollback");
        verify(core);
        if completed {
            return fired_names;
        }
    }
    panic!("{sql}: the statement never completed within 5000 checks");
}

fn column_d_survives(core: &EngineCore) {
    let schema = core.storage_for_test().get_table_schema("t").expect("t");
    assert!(schema.columns.iter().any(|c| c.name == "d"));
    assert!(schema.columns.iter().any(|c| c.name == "n"));
    let read = core.storage_for_test().begin_write_txn().expect("begin");
    assert!(sequence::sequence_exists_in_txn(&read, "t_n_seq").expect("seq"));
}

fn sequence_s_survives(core: &EngineCore) {
    let read = core.storage_for_test().begin_write_txn().expect("begin");
    assert!(sequence::sequence_exists_in_txn(&read, "s").expect("seq"));
}

// 期待は fixture で到達する名前付き確認点の全集合（確認点を消す・名前を変えると集合が変わって落ちる）。
// 通らないもの: UPDATE OF トリガの走査（fixture にトリガが無い）、状態行を持たない所有 SEQUENCE の
// `sequence_state_sweep_2`、GIN 索引を持たない列の `index_defs_retain_gin`。

#[test]
fn drop_column_checkpoints_each_fire_and_leave_nothing() {
    let (core, _g) = setup("drop-col-sites");
    let fired = first_fired_sites(&core, "ALTER TABLE t DROP COLUMN d", column_d_survives);
    assert_eq!(
        fired,
        set(&[
            "acl_sweep_1",
            "acl_sweep_2",
            "ddl_final",
            "drop_seq_owned_scan",
            "index_defs_retain_remove",
            "index_defs_retain_scan",
            "policy_sweep_5",
        ])
    );
}

#[test]
fn drop_gin_indexed_column_reaches_the_gin_table_delete_check() {
    let (core, _g) = setup("drop-col-gin");
    let fired = first_fired_sites(&core, "ALTER TABLE t DROP COLUMN j", column_d_survives);
    assert!(fired.contains("index_defs_retain_gin"), "{fired:?}");
}

#[test]
fn drop_serial_column_checkpoints_each_fire_and_leave_nothing() {
    let (core, _g) = setup("drop-serial-sites");
    let fired = first_fired_sites(&core, "ALTER TABLE t DROP COLUMN n", column_d_survives);
    assert_eq!(
        fired,
        set(&[
            "acl_sweep_1",
            "ddl_final",
            "drop_seq_owned_deps",
            "drop_seq_owned_remove",
            "drop_seq_owned_scan",
            "index_defs_retain_scan",
            "policy_sweep_5",
            "seq_dependents_list",
            "seq_dependents_owned",
            "seq_dependents_scan",
            "sequence_state_sweep_1",
        ])
    );
}

#[test]
fn drop_sequence_in_txn_checkpoints_each_fire_and_leave_nothing() {
    let (core, _g) = setup("drop-seq-sites");
    let fired = first_fired_sites(&core, "DROP SEQUENCE s", sequence_s_survives);
    assert_eq!(
        fired,
        set(&[
            "acl_sweep_1",
            "acl_sweep_2",
            "drop_sequence_final",
            "seq_dependents_list",
            "seq_dependents_owned",
            "seq_dependents_scan",
            "sequence_state_sweep_1",
            "sequence_state_sweep_2",
        ])
    );
}

#[test]
fn autocommit_drop_sequence_fires_as_query_canceled_and_leaves_nothing() {
    let (core, _g) = setup("drop-seq-auto");
    let mut completed = false;
    for n in 0..5000u32 {
        let _ = take_site_log();
        let g = install_fire_at_nth_check(n);
        let r = core.execute_sql_in_session(&ctx("tenant-a"), &mut operator(), "DROP SEQUENCE s");
        drop(g);
        match r {
            Ok(_) => {
                completed = true;
                break;
            }
            Err(SqlSurfaceError::QueryCanceled { .. }) => sequence_s_survives(&core),
            Err(e) => panic!("probe n={n}: {e:?}"),
        }
    }
    assert!(
        completed,
        "the statement completes once past the last check"
    );
}

/// 最後の確認（間引きなし）で `ClientGone` を返す。確認回数を数えて、最後の確認だけで中断させる。
fn assert_last_check_is_final_after_all_writes(
    label: &str,
    final_site: &str,
    run: impl Fn(&redb::WriteTransaction) -> Result<()>,
    applied: impl Fn(&redb::WriteTransaction) -> bool,
) {
    use std::cell::Cell;
    use std::rc::Rc;
    let (core, _g) = setup(label);
    let storage = core.storage_for_test();
    let calls = Rc::new(Cell::new(0u32));
    let total = {
        let c = Rc::clone(&calls);
        let _scope = InterruptScope::install(Box::new(move || {
            c.set(c.get() + 1);
            None
        }));
        let txn = storage.begin_write_txn().expect("begin");
        let _ = take_site_log();
        run(&txn).expect("calibration run");
        let log: Vec<&str> = take_site_log().iter().map(|r| r.0).collect();
        assert_eq!(
            log.iter().filter(|n| **n == final_site).count(),
            1,
            "{label}: exactly one final check: {log:?}"
        );
        assert_eq!(log.last().copied(), Some(final_site), "{label}: {log:?}");
        assert!(applied(&txn), "{label}: the statement applied on success");
        calls.get()
    };
    let seen = Rc::new(Cell::new(0u32));
    let c = Rc::clone(&seen);
    let _scope = InterruptScope::install(Box::new(move || {
        c.set(c.get() + 1);
        (c.get() == total).then_some(InterruptReason::ClientGone)
    }));
    let txn = storage.begin_write_txn().expect("begin");
    let mark_before = crate::storage::commit_log::ddl_mark(&txn);
    let _ = take_site_log();
    let err = run(&txn).expect_err("the final check detects the disconnect");
    assert!(
        matches!(err, CatalogError::Interrupted(InterruptReason::ClientGone)),
        "{label}: {err:?}"
    );
    let fired: Vec<&str> = take_site_log()
        .iter()
        .filter(|r| r.3)
        .map(|r| r.0)
        .collect();
    assert_eq!(
        fired.first().copied(),
        Some(final_site),
        "{label}: {fired:?}"
    );
    assert!(
        applied(&txn),
        "{label}: every write precedes the final check"
    );
    assert_eq!(
        crate::storage::commit_log::ddl_tables_for_test(&txn),
        Some(Vec::new()),
        "{label}: the frame is unchanged"
    );
    assert_eq!(crate::storage::commit_log::ddl_mark(&txn), mark_before);
}

fn drop_column_entry(txn: &redb::WriteTransaction, column: &str) -> Result<()> {
    Storage::alter_table_drop_column_with_behavior_in_txn(
        txn,
        "t",
        column,
        DropBehavior::Restrict,
        false,
        true,
    )?;
    bump_table_generation_in_txn(txn, "t")?;
    confirm_ddl_then_note(txn, "t")
}

fn column_gone(txn: &redb::WriteTransaction, column: &str) -> bool {
    get_table_schema_in_txn_impl(txn, "t", false)
        .is_ok_and(|s| !s.columns.iter().any(|c| c.name == column))
}

#[test]
fn last_check_is_after_the_last_write_for_drop_column() {
    assert_last_check_is_final_after_all_writes(
        "last-col",
        "ddl_final",
        |txn| drop_column_entry(txn, "d"),
        |txn| column_gone(txn, "d"),
    );
    // SERIAL 列は所有 SEQUENCE の削除が最後の書き込みになる。
    assert_last_check_is_final_after_all_writes(
        "last-serial",
        "ddl_final",
        |txn| drop_column_entry(txn, "n"),
        |txn| column_gone(txn, "n") && !sequence::sequence_exists_in_txn(txn, "t_n_seq").unwrap(),
    );
}

#[test]
fn last_check_is_after_the_last_write_for_drop_sequence() {
    assert_last_check_is_final_after_all_writes(
        "last-seq",
        "drop_sequence_final",
        |txn| sequence::drop_sequence_checked_in_txn(txn, "s").map(|_| ()),
        |txn| !sequence::sequence_exists_in_txn(txn, "s").unwrap(),
    );
}

/// 共有本体を通る他の DROP 経路は、新しい確認点を通らない（中断した文が DDL 印を残さないため）。
#[test]
fn other_drop_paths_do_not_pass_the_new_sites() {
    let (core, _g) = setup("other-paths");
    let run = |sql: &str| {
        let _ = take_site_log();
        core.execute_sql_in_session(&ctx("tenant-a"), &mut operator(), sql)
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        let names: Vec<&str> = take_site_log().iter().map(|r| r.0).collect();
        for site in NEW_SITES {
            assert!(!names.contains(site), "{sql}: passed {site}: {names:?}");
        }
    };
    run("CREATE SEQUENCE s2");
    run("ALTER SEQUENCE s2 RENAME TO s3");
    run("CREATE SCHEMA sc");
    run("CREATE SEQUENCE sc.q");
    run("CREATE TABLE sc.k (id BIGINT PRIMARY KEY, m SERIAL, z INT)");
    run("CREATE INDEX k_z ON sc.k (z)");
    run("DROP SCHEMA sc CASCADE");
    run("DROP TABLE t");
}
