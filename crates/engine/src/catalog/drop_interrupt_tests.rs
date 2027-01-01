//! `ALTER TABLE DROP COLUMN` と `DROP SEQUENCE` の中断確認点の固定テスト（Issue #3647）と、共有 write txn の
//! `DROP TABLE`・`DROP SCHEMA ... CASCADE`・`ALTER SEQUENCE ... RENAME`（連鎖削除する matview を含む）の
//! 中断確認点の固定テスト（Issue #3707）。
//! `rename_interrupt_tests` と同じ手法で、依存の数・カタログ全体・全テナント分の行に比例するループの確認点が
//! 期限切れ・切断を検出すること、最後の書き込みの後に最終確認が 1 回だけあること、中断した文が何も残さない
//! （commit_log のフレームの DDL 印も含む）ことを固定する。あわせて、自動コミット・一時表の DROP 経路が
//! 確認点を 1 つも通らないこと（挙動不変）を固定する。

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

/// 自動コミット・一時表の DROP 経路が通ってはならない確認点の名前（の接頭辞）。DROP COLUMN・DROP SEQUENCE（Issue #3647）と
/// 共有 write txn の DROP TABLE・DROP SCHEMA CASCADE・RENAME（Issue #3707）が足した確認点と、それらが呼ぶ共有の掃除の確認点。
const TXN_ONLY_SITE_PREFIXES: &[&str] = &[
    "cascade_",
    "matview_meta",
    "matview_index_defs",
    "drop_table_",
    "drop_deps_",
    "drop_closure_",
    "schema_",
    "rename_sequence_final",
    "ddl_final",
    "acl_sweep",
    "owner_sweep",
    "policy_sweep",
    "row_security_sweep",
    "trigger_sweep",
    "rowid_scan",
    "key_index_scan",
    "seq_dependents",
    "drop_seq_owned",
    "sequence_state_sweep",
    "index_defs_retain",
    "drop_sequence_final",
    "drop_view_",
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

/// [`operator`] が束縛するロール（ID 1）を、束縛しないセッションで作る。
fn create_operator_role(core: &EngineCore, sql: &str) {
    let mut s = SessionState::default();
    s.allow_ddl();
    core.execute_sql_in_session(&ctx("tenant-a"), &mut s, sql)
        .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
}

/// `tenant` の書き込みに使うセッション。ロールは `tenant-a` にだけあるので、他のテナントは束縛しない。
fn session_for(tenant: &str) -> SessionState {
    if tenant == "tenant-a" {
        return operator();
    }
    let mut s = SessionState::default();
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
        core.execute_sql_in_session(&ctx(tenant), &mut session_for(tenant), sql)
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    };
    create_operator_role(&core, "CREATE ROLE bob");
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
    assert!(sequence::sequence_exists_in_txn(&*read, "t_n_seq").expect("seq"));
}

fn sequence_s_survives(core: &EngineCore) {
    let read = core.storage_for_test().begin_write_txn().expect("begin");
    assert!(sequence::sequence_exists_in_txn(&*read, "s").expect("seq"));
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
    run: impl Fn(&Storage, &redb::WriteTransaction) -> Result<()>,
    applied: impl Fn(&redb::WriteTransaction) -> bool,
) {
    assert_last_check_is_final_in(label, setup, final_site, run, applied);
}

/// [`assert_last_check_is_final_after_all_writes`] の fixture 差し替え版。
fn assert_last_check_is_final_in(
    label: &str,
    setup: fn(&str) -> (EngineCore, CleanupGuard),
    final_site: &str,
    run: impl Fn(&Storage, &redb::WriteTransaction) -> Result<()>,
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
        run(storage, &txn).expect("calibration run");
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
    let mark_before = crate::storage::commit_log::footprint_mark(&txn);
    let _ = take_site_log();
    let err = run(storage, &txn).expect_err("the final check detects the disconnect");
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
    assert_eq!(
        crate::storage::commit_log::footprint_mark(&txn),
        mark_before
    );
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
        |_, txn| drop_column_entry(txn, "d"),
        |txn| column_gone(txn, "d"),
    );
    // SERIAL 列は所有 SEQUENCE の削除が最後の書き込みになる。
    assert_last_check_is_final_after_all_writes(
        "last-serial",
        "ddl_final",
        |_, txn| drop_column_entry(txn, "n"),
        |txn| column_gone(txn, "n") && !sequence::sequence_exists_in_txn(txn, "t_n_seq").unwrap(),
    );
}

#[test]
fn last_check_is_after_the_last_write_for_drop_sequence() {
    assert_last_check_is_final_after_all_writes(
        "last-seq",
        "drop_sequence_final",
        |_, txn| sequence::drop_sequence_checked_in_txn(txn, "s").map(|_| ()),
        |txn| !sequence::sequence_exists_in_txn(txn, "s").unwrap(),
    );
}

// ---------------------------------------------------------------------------------------------------------------
// Issue #3707: 共有 write txn の `DROP TABLE`・`DROP SCHEMA ... CASCADE`・`ALTER SEQUENCE ... RENAME`。
// 共有本体は DDL 印（`note_ddl`。取り消せない）を記録せず候補を返し、各入口が最後の書き込みの後に最終確認 →
// 一括記録を 1 回だけ行う。走査・掃除のループには確認点があり、中断した文はフレームを一切変えない。
// ---------------------------------------------------------------------------------------------------------------

/// `DROP TABLE`（RESTRICT・CASCADE）・`DROP SCHEMA ... CASCADE`・`ALTER SEQUENCE ... RENAME` の対象を、2 テナント分の
/// 行・ACL・台帳・索引・ポリシーとともに持つ fixture。表 `t` は掃除対象の全種（SERIAL・キー索引・通常索引・GIN・
/// ポリシー・列 ACL・台帳）を持ち依存は無い（RESTRICT で消せる）。表 `p` は FK 子表 `ch`・ビュー `v`・matview `mv` を
/// 連鎖削除の対象として持つ。SCHEMA `sc` は表・ビュー・SEQUENCE・ENUM 型・関数・トリガを持つ。
fn setup_drop(label: &str) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(label);
    let guard = CleanupGuard(path.clone());
    let core = EngineCore::from_storage(
        Storage::open(&path).expect("open storage"),
        Box::new(CpuScalarProvider),
    );
    let run = |tenant: &str, sql: &str| {
        core.execute_sql_in_session(&ctx(tenant), &mut session_for(tenant), sql)
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    };
    create_operator_role(&core, "CREATE ROLE bob");
    run(
        "tenant-a",
        "CREATE TABLE t (id BIGINT PRIMARY KEY, n SERIAL, d INT, j JSONB)",
    );
    run("tenant-a", "CREATE INDEX t_d_idx ON t (d)");
    run("tenant-a", "CREATE INDEX t_j_idx ON t USING gin (j)");
    run("tenant-a", "GRANT SELECT (d) ON t TO bob");
    run(
        "tenant-a",
        "INSERT INTO t (id, d) VALUES (1, 1) USING OPERATION_ID 'op-t-a'",
    );
    run(
        "tenant-b",
        "INSERT INTO t (id, d) VALUES (1, 1) USING OPERATION_ID 'op-t-b'",
    );
    run("tenant-a", "ALTER TABLE t ENABLE ROW LEVEL SECURITY");
    run("tenant-a", "CREATE POLICY p ON t FOR SELECT USING (id > 0)");
    run("tenant-a", "CREATE TABLE p (id BIGINT PRIMARY KEY, d INT)");
    run(
        "tenant-a",
        "CREATE TABLE ch (id BIGINT PRIMARY KEY, pid BIGINT REFERENCES p)",
    );
    run("tenant-a", "CREATE VIEW v AS SELECT id FROM p");
    run(
        "tenant-a",
        "CREATE MATERIALIZED VIEW mv AS SELECT d FROM p WITH NO DATA",
    );
    run("tenant-a", "GRANT SELECT ON p TO bob");
    for name in ["o1", "o2", "o3"] {
        run(
            "tenant-a",
            &format!("CREATE TABLE {name} (id BIGINT PRIMARY KEY, v INT)"),
        );
    }
    run("tenant-a", "CREATE SEQUENCE s");
    run("tenant-a", "CREATE SCHEMA sc");
    run("tenant-a", "CREATE SEQUENCE sc.q");
    run("tenant-a", "CREATE TYPE sc.mood AS ENUM ('a', 'b')");
    run(
        "tenant-a",
        "CREATE TABLE sc.k (id BIGINT PRIMARY KEY, m SERIAL, z INT)",
    );
    run("tenant-a", "CREATE INDEX k_z ON sc.k (z)");
    run("tenant-a", "CREATE VIEW sc.kv AS SELECT id FROM sc.k");
    run(
        "tenant-a",
        "CREATE MATERIALIZED VIEW sc.kmv AS SELECT z FROM sc.k WITH NO DATA",
    );
    run(
        "tenant-a",
        "CREATE FUNCTION sc.trg() RETURNS trigger LANGUAGE plpgsql AS $$BEGIN RETURN NEW; END$$",
    );
    run(
        "tenant-a",
        "CREATE TRIGGER kt BEFORE INSERT ON sc.k FOR EACH ROW EXECUTE FUNCTION sc.trg()",
    );
    (core, guard)
}

/// `setup_drop` の対象がすべて残っている（中断した文が何も残さなかった）ことを確かめる。
fn drop_fixture_survives(core: &EngineCore) {
    let txn = core.storage_for_test().begin_write_txn().expect("begin");
    for table in ["t", "p", "ch", "o1", "o2", "o3"] {
        assert!(table_exists_in_txn(&txn, table).expect("table"), "{table}");
    }
    assert!(view_exists_in_txn(&txn, "v").expect("view"));
    assert!(materialized_view_exists_in_txn(&txn, "mv").expect("matview"));
    assert!(sequence::sequence_exists_in_txn(&*txn, "t_n_seq").expect("seq"));
    assert!(sequence::sequence_exists_in_txn(&*txn, "s").expect("seq"));
    let id = namespace::schema_id_in_txn(&*txn, "tenant-a", "sc")
        .expect("schema")
        .expect("schema sc survives");
    let objects = namespace::enumerate_schema_objects_in_txn(&*txn, id).expect("objects");
    assert_eq!(objects.tables.len(), 1);
    assert_eq!(objects.views.len(), 1);
    assert_eq!(objects.matviews.len(), 1);
    assert_eq!(objects.sequences.len(), 2, "q and the owned k.m sequence");
    assert_eq!(objects.enum_types.len(), 1);
}

/// 共有本体を直接呼び、プローブの発火位置 n を 0 から 1 つずつ進める。各 n で、文の前に別の表の DDL 印 `zz_pre` を
/// 積んでおき、中断したら commit_log のフレームが `zz_pre` だけのまま（印も水位も不変）であることと、txn を破棄した
/// 後に fixture が何も失っていないことを確かめる。最初に発火した名前付き確認点の集合と、成功した回のフレームの
/// DDL 表の一覧（昇順）を返す。
fn storage_sites_leaving_no_mark(
    core: &EngineCore,
    run: impl Fn(&Storage, &redb::WriteTransaction) -> Result<()>,
) -> (BTreeSet<&'static str>, Vec<String>) {
    let storage = core.storage_for_test();
    let mut fired_names = BTreeSet::new();
    for n in 0..5000u32 {
        let txn = storage.begin_write_txn().expect("begin");
        crate::storage::commit_log::note_ddl(&txn, "zz_pre");
        let mark = crate::storage::commit_log::footprint_mark(&txn);
        let _ = take_site_log();
        let g = install_fire_at_nth_check(n);
        let r = run(storage, &txn);
        drop(g);
        let log = take_site_log();
        match r {
            Ok(()) => {
                let mut tables =
                    crate::storage::commit_log::ddl_tables_for_test(&txn).expect("frame");
                tables.sort();
                return (fired_names, tables);
            }
            Err(CatalogError::Interrupted(_)) => {
                if let Some(rec) = log.iter().find(|rec| rec.3) {
                    fired_names.insert(rec.0);
                }
                assert_eq!(
                    crate::storage::commit_log::ddl_tables_for_test(&txn),
                    Some(vec!["zz_pre".to_string()]),
                    "n={n}: the frame holds only the preexisting mark"
                );
                assert_eq!(
                    crate::storage::commit_log::footprint_mark(&txn),
                    mark,
                    "n={n}"
                );
                drop(txn);
                drop_fixture_survives(core);
            }
            Err(e) => panic!("probe n={n}: {e:?}"),
        }
    }
    panic!("the statement never completed within 5000 checks");
}

fn drop_tables_entry(
    names: &[&str],
    behavior: DropBehavior,
) -> impl Fn(&Storage, &redb::WriteTransaction) -> Result<()> {
    let names: Vec<String> = names.iter().map(|n| (*n).to_string()).collect();
    move |storage, txn| {
        storage
            .drop_tables_in_shared_txn(txn, &names, false, behavior)
            .map(|_| ())
    }
}

fn drop_schema_entry(
    matviews: namespace::MatviewCascade,
) -> impl Fn(&Storage, &redb::WriteTransaction) -> Result<()> {
    move |storage, txn| {
        let r = storage.drop_schema_cascade_gated_in_txn(
            &txn_target::CatalogStage::Write(txn),
            "tenant-a",
            "sc",
            false,
            privilege::owner::OwnerGate::Skip,
            namespace::CascadeMode {
                matviews,
                interruptible: true,
            },
        )?;
        assert!(matches!(r, namespace::DropSchemaCascade::Dropped { .. }));
        Ok(())
    }
}

fn names(list: &[&str]) -> Vec<String> {
    list.iter().map(|n| (*n).to_string()).collect()
}

#[test]
fn drop_table_checkpoints_each_fire_and_leave_no_mark() {
    let (core, _g) = setup_drop("drop-table-sites");
    let (fired, marks) =
        storage_sites_leaving_no_mark(&core, drop_tables_entry(&["t"], DropBehavior::Restrict));
    assert_eq!(
        fired,
        set(&[
            "acl_sweep_1",
            "acl_sweep_2",
            "ddl_final",
            "drop_deps_catalog",
            "drop_deps_fk",
            "drop_deps_views",
            "drop_seq_owned_deps",
            "drop_seq_owned_remove",
            "drop_seq_owned_scan",
            "drop_table_each",
            "drop_table_fn_deps",
            "drop_table_index_defs_gin",
            "drop_table_index_defs_remove",
            "drop_table_index_defs_scan",
            "drop_table_resolve",
            "drop_table_revision_listing",
            "ledger_scan_1",
            "ledger_scan_2",
            "ledger_write_1",
            "ledger_write_2",
            "matview_scan_1",
            "owner_sweep_1",
            "owner_sweep_2",
            "policy_sweep_1",
            "policy_sweep_2",
            "row_security_sweep_1",
            "row_security_sweep_2",
            "rowid_scan_1",
            "rowid_scan_2",
            "seq_dependents_list",
            "seq_dependents_owned",
            "seq_dependents_scan",
            "sequence_state_sweep_1",
            "sequence_state_sweep_2",
            "table_listing_job",
            "table_listing_ledger",
            "table_listing_rowid",
            "trigger_sweep_1",
        ])
    );
    // 成功時の DDL 印の集合は従来と同じ（対象表だけ。事前の印を含む）。
    assert_eq!(marks, names(&["t", "zz_pre"]));
}

#[test]
fn drop_table_cascade_checkpoints_each_fire_and_leave_no_mark() {
    let (core, _g) = setup_drop("drop-table-cascade-sites");
    let (fired, marks) =
        storage_sites_leaving_no_mark(&core, drop_tables_entry(&["p"], DropBehavior::Cascade));
    assert_eq!(
        fired,
        set(&[
            "acl_sweep_1",
            "acl_sweep_2",
            "cascade_apply",
            "cascade_fk_children",
            "ddl_final",
            "drop_closure_load",
            "drop_closure_walk",
            "drop_seq_owned_scan",
            "drop_table_each",
            "drop_table_fn_deps",
            "drop_table_index_defs_scan",
            "drop_table_resolve",
            "drop_table_revision_listing",
            "drop_view_revision_listing",
            "ledger_scan_1",
            "ledger_scan_2",
            "matview_index_defs_scan",
            "owner_sweep_1",
            "owner_sweep_2",
            "policy_sweep_1",
            "row_security_sweep_1",
            "rowid_scan_1",
            "table_listing_job",
            "table_listing_ledger",
            "table_listing_rowid",
            "trigger_sweep_1",
        ])
    );
    // 連鎖削除したビュー・matview・FK を外した子表と、対象表が DDL 印の候補になる。
    assert_eq!(marks, names(&["ch", "mv", "p", "v", "zz_pre"]));
}

#[test]
fn drop_several_tables_checkpoints_each_fire_and_leave_no_mark() {
    let (core, _g) = setup_drop("drop-tables-sites");
    let (fired, marks) = storage_sites_leaving_no_mark(
        &core,
        drop_tables_entry(&["o1", "o2", "o3"], DropBehavior::Restrict),
    );
    assert_eq!(
        fired,
        set(&[
            "acl_sweep_1",
            "ddl_final",
            "drop_deps_catalog",
            "drop_deps_fk",
            "drop_deps_views",
            "drop_seq_owned_scan",
            "drop_table_each",
            "drop_table_fn_deps",
            "drop_table_index_defs_scan",
            "drop_table_resolve",
            "drop_table_revision_listing",
            "ledger_scan_1",
            "ledger_scan_2",
            "matview_scan_1",
            "owner_sweep_1",
            "owner_sweep_2",
            "policy_sweep_1",
            "row_security_sweep_1",
            "rowid_scan_1",
            "table_listing_job",
            "table_listing_ledger",
            "table_listing_rowid",
            "trigger_sweep_1",
        ])
    );
    assert_eq!(marks, names(&["o1", "o2", "o3", "zz_pre"]));
}

#[test]
// 通らないもの: `schema_trigger_*`（`public` の表のトリガは未対応で、配下の関数を実行する外側のトリガを作れない）、
// `schema_index_defs_remove`・`_gin`（配下の索引宣言は表の削除で先に消える）、`cascade_*`（外部の依存が無い）。
fn drop_schema_cascade_checkpoints_each_fire_and_leave_no_mark() {
    let (core, _g) = setup_drop("drop-schema-sites");
    // Tx からは matview があると止まる（`Reject`）ため、本体の matview ループの確認点はストレージ層で `Drop` を
    // 直接呼んで固定する。
    let (fired, marks) =
        storage_sites_leaving_no_mark(&core, drop_schema_entry(namespace::MatviewCascade::Drop));
    assert_eq!(
        fired,
        set(&[
            "acl_sweep_1",
            "ddl_final",
            "drop_closure_load",
            "drop_closure_walk",
            "drop_seq_owned_deps",
            "drop_seq_owned_remove",
            "drop_seq_owned_scan",
            "drop_table_each",
            "drop_table_fn_deps",
            "drop_table_index_defs_remove",
            "drop_table_index_defs_scan",
            "drop_table_resolve",
            "drop_table_revision_listing",
            "drop_view_revision_listing",
            "ledger_scan_1",
            "ledger_scan_2",
            "matview_index_defs_scan",
            "owner_sweep_1",
            "owner_sweep_2",
            "policy_sweep_1",
            "row_security_sweep_1",
            "rowid_scan_1",
            "schema_drop_matviews",
            "schema_drop_sequences",
            "schema_drop_views",
            "schema_enum_scan",
            "schema_function_remove",
            "schema_function_scan",
            "schema_index_defs_scan",
            "schema_objects_scan",
            "seq_dependents_list",
            "seq_dependents_owned",
            "seq_dependents_scan",
            "sequence_state_sweep_1",
            "table_listing_job",
            "table_listing_ledger",
            "table_listing_rowid",
            "trigger_sweep_1",
            "trigger_sweep_2",
        ])
    );
    assert!(marks.contains(&"zz_pre".to_string()), "{marks:?}");
    // 配下の表・ビュー・matview が DDL 印の候補になる（SEQUENCE・ENUM 型・関数は印を持たない）。
    assert_eq!(marks.len(), 4, "{marks:?}");
}

#[test]
fn rename_sequence_checkpoints_each_fire_and_leave_no_mark() {
    let (core, _g) = setup_drop("rename-seq-sites");
    let (fired, marks) = storage_sites_leaving_no_mark(&core, |_, txn| {
        sequence::rename_sequence_checked_in_txn(txn, "s", "s2")
    });
    assert_eq!(
        fired,
        set(&[
            "rename_sequence_final",
            "seq_dependents_list",
            "seq_dependents_owned",
            "seq_dependents_scan",
        ])
    );
    // この文は DDL 印を記録しない（従来どおり）。
    assert_eq!(marks, names(&["zz_pre"]));
}

fn txn_sites(sql: &str) -> BTreeSet<&'static str> {
    let (core, _g) = setup_drop("sql-sites");
    first_fired_sites(&core, sql, drop_fixture_survives)
}

#[test]
fn drop_table_in_txn_fires_as_query_canceled_and_leaves_nothing() {
    let fired = txn_sites("DROP TABLE t");
    assert_eq!(
        fired,
        set(&[
            "acl_sweep_1",
            "acl_sweep_2",
            "ddl_final",
            "drop_deps_catalog",
            "drop_deps_fk",
            "drop_deps_views",
            "drop_seq_owned_deps",
            "drop_seq_owned_remove",
            "drop_seq_owned_scan",
            "drop_table_each",
            "drop_table_fn_deps",
            "drop_table_index_defs_gin",
            "drop_table_index_defs_remove",
            "drop_table_index_defs_scan",
            "drop_table_resolve",
            "drop_table_revision_listing",
            "ledger_scan_1",
            "ledger_scan_2",
            "ledger_write_1",
            "ledger_write_2",
            "matview_scan_1",
            "owner_sweep_1",
            "owner_sweep_2",
            "policy_sweep_1",
            "policy_sweep_2",
            "row_security_sweep_1",
            "row_security_sweep_2",
            "rowid_scan_1",
            "rowid_scan_2",
            "seq_dependents_list",
            "seq_dependents_owned",
            "seq_dependents_scan",
            "sequence_state_sweep_1",
            "sequence_state_sweep_2",
            "table_listing_job",
            "table_listing_ledger",
            "table_listing_rowid",
            "trigger_sweep_1",
        ])
    );
}

#[test]
fn drop_table_cascade_in_txn_fires_as_query_canceled_and_leaves_nothing() {
    let fired = txn_sites("DROP TABLE p CASCADE");
    assert_eq!(
        fired,
        set(&[
            "acl_sweep_1",
            "acl_sweep_2",
            "cascade_apply",
            "cascade_fk_children",
            "ddl_final",
            "drop_closure_load",
            "drop_closure_walk",
            "drop_seq_owned_scan",
            "drop_table_each",
            "drop_table_fn_deps",
            "drop_table_index_defs_scan",
            "drop_table_resolve",
            "drop_table_revision_listing",
            "drop_view_revision_listing",
            "ledger_scan_1",
            "ledger_scan_2",
            "matview_index_defs_scan",
            "owner_sweep_1",
            "owner_sweep_2",
            "policy_sweep_1",
            "row_security_sweep_1",
            "rowid_scan_1",
            "table_listing_job",
            "table_listing_ledger",
            "table_listing_rowid",
            "trigger_sweep_1",
        ])
    );
}

#[test]
fn drop_schema_cascade_in_txn_fires_as_query_canceled_and_leaves_nothing() {
    // fixture の SCHEMA は matview を持つため Tx では `0A000` で止まる。matview の無い SCHEMA で確かめる。
    let (core, _g) = setup_drop("sql-schema-sites");
    core.execute_sql_in_session(
        &ctx("tenant-a"),
        &mut operator(),
        "DROP MATERIALIZED VIEW sc.kmv",
    )
    .expect("drop matview");
    let fired = first_fired_sites(&core, "DROP SCHEMA sc CASCADE", |core| {
        let txn = core.storage_for_test().begin_write_txn().expect("begin");
        assert!(namespace::schema_id_in_txn(&*txn, "tenant-a", "sc")
            .expect("schema")
            .is_some());
    });
    assert_eq!(
        fired,
        set(&[
            "acl_sweep_1",
            "ddl_final",
            "drop_closure_load",
            "drop_closure_walk",
            "drop_seq_owned_deps",
            "drop_seq_owned_remove",
            "drop_seq_owned_scan",
            "drop_table_each",
            "drop_table_fn_deps",
            "drop_table_index_defs_remove",
            "drop_table_index_defs_scan",
            "drop_table_resolve",
            "drop_table_revision_listing",
            "drop_view_revision_listing",
            "ledger_scan_1",
            "ledger_scan_2",
            "oid_ledger_forget",
            "owner_sweep_1",
            "owner_sweep_2",
            "policy_sweep_1",
            "row_security_sweep_1",
            "rowid_scan_1",
            "schema_drop_sequences",
            "schema_drop_views",
            "schema_enum_scan",
            "schema_function_remove",
            "schema_function_scan",
            "schema_index_defs_scan",
            "schema_objects_scan",
            "seq_dependents_list",
            "seq_dependents_owned",
            "seq_dependents_scan",
            "sequence_state_sweep_1",
            "table_listing_job",
            "table_listing_ledger",
            "table_listing_rowid",
            "trigger_sweep_1",
            "trigger_sweep_2",
        ])
    );
}

#[test]
fn alter_sequence_rename_in_txn_fires_as_query_canceled_and_leaves_nothing() {
    let fired = txn_sites("ALTER SEQUENCE s RENAME TO s2");
    assert_eq!(
        fired,
        set(&[
            "rename_sequence_final",
            "seq_dependents_list",
            "seq_dependents_owned",
            "seq_dependents_scan",
        ])
    );
}

#[test]
fn last_check_is_after_the_last_write_for_drop_table_schema_and_rename() {
    assert_last_check_is_final_in(
        "last-drop-table",
        setup_drop,
        "ddl_final",
        |storage, txn| {
            storage
                .drop_tables_in_shared_txn(txn, &names(&["t"]), false, DropBehavior::Restrict)
                .map(|_| ())
        },
        |txn| {
            !table_exists_in_txn(txn, "t").unwrap()
                && !sequence::sequence_exists_in_txn(txn, "t_n_seq").unwrap()
        },
    );
    assert_last_check_is_final_in(
        "last-drop-cascade",
        setup_drop,
        "ddl_final",
        |storage, txn| {
            storage
                .drop_tables_in_shared_txn(txn, &names(&["p"]), false, DropBehavior::Cascade)
                .map(|_| ())
        },
        |txn| {
            !table_exists_in_txn(txn, "p").unwrap()
                && !view_exists_in_txn(txn, "v").unwrap()
                && !materialized_view_exists_in_txn(txn, "mv").unwrap()
        },
    );
    assert_last_check_is_final_in(
        "last-drop-view-cascade",
        setup_drop_view,
        "ddl_final",
        drop_view_cascade_entry,
        |txn| {
            !view_exists_in_txn(txn, "v").unwrap()
                && !view_exists_in_txn(txn, "vd0").unwrap()
                && !materialized_view_exists_in_txn(txn, "mvd1").unwrap()
        },
    );
    assert_last_check_is_final_in(
        "last-drop-schema",
        setup_drop,
        "ddl_final",
        |storage, txn| drop_schema_entry(namespace::MatviewCascade::Drop)(storage, txn),
        |txn| {
            namespace::schema_id_in_txn(txn, "tenant-a", "sc")
                .unwrap()
                .is_none()
        },
    );
    assert_last_check_is_final_in(
        "last-rename-seq",
        setup_drop,
        "rename_sequence_final",
        |_, txn| sequence::rename_sequence_checked_in_txn(txn, "s", "s2"),
        |txn| {
            sequence::sequence_exists_in_txn(txn, "s2").unwrap()
                && !sequence::sequence_exists_in_txn(txn, "s").unwrap()
        },
    );
}

/// 自動コミット（`DROP VIEW ... CASCADE` を含む）・一時表の DROP 経路は、確認点を 1 つも通らない
/// （挙動不変。中断できない版のまま）。成功時の結果は従来どおり。
#[test]
fn autocommit_drop_paths_pass_no_checkpoint() {
    let (core, _g) = setup_drop("autocommit-paths");
    let run = |sql: &str| {
        let _ = take_site_log();
        core.execute_sql_in_session(&ctx("tenant-a"), &mut operator(), sql)
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        let passed: Vec<&str> = take_site_log().iter().map(|r| r.0).collect();
        for site in &passed {
            assert!(
                !TXN_ONLY_SITE_PREFIXES.iter().any(|p| site.starts_with(p)),
                "{sql}: passed {site}: {passed:?}"
            );
        }
    };
    run("ALTER SEQUENCE s RENAME TO s3");
    run("DROP TABLE t");
    run("CREATE VIEW vd AS SELECT id FROM v");
    run("CREATE MATERIALIZED VIEW mvd AS SELECT id FROM v WITH NO DATA");
    run("DROP VIEW v CASCADE");
    run("DROP TABLE p CASCADE");
    run("DROP TABLE o1, o2");
    run("CREATE MATERIALIZED VIEW mv2 AS SELECT v FROM o3 WITH NO DATA");
    run("DROP MATERIALIZED VIEW mv2");
    run("DROP SCHEMA sc CASCADE");
}

/// `setup_drop` に、ビュー `v` へ依存するビュー `vd{i}` と matview `mvd{i}` を `k` 組足す。
fn add_view_dependents(core: &EngineCore, k: usize) {
    for i in 0..k {
        for sql in [
            format!("CREATE VIEW vd{i} AS SELECT id FROM v"),
            format!("CREATE MATERIALIZED VIEW mvd{i} AS SELECT id FROM v WITH NO DATA"),
        ] {
            core.execute_sql_in_session(&ctx("tenant-a"), &mut operator(), &sql)
                .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        }
    }
}

fn setup_drop_view(label: &str) -> (EngineCore, CleanupGuard) {
    let (core, g) = setup_drop(label);
    add_view_dependents(&core, 2);
    (core, g)
}

fn drop_view_cascade_entry(_: &Storage, txn: &redb::WriteTransaction) -> Result<()> {
    Storage::drop_view_with_behavior_in_txn(txn, "v", DropBehavior::Cascade, true).map(|_| ())
}

/// Tx 内の `DROP VIEW ... CASCADE`: 依存の列挙・連鎖削除・根の掃除・最終確認の各確認点で中断でき、
/// 中断した文は DDL 印を残さない。成功時の印の集合は従来と同じ（道連れのビュー・matview と根）。
#[test]
fn drop_view_cascade_in_txn_checkpoints_each_fire_and_leave_no_mark() {
    let (core, _g) = setup_drop_view("drop-view-sites");
    let (fired, marks) = storage_sites_leaving_no_mark(&core, drop_view_cascade_entry);
    assert_eq!(
        fired,
        set(&[
            "acl_sweep_1",
            "cascade_apply",
            "ddl_final",
            "drop_closure_load",
            "drop_closure_walk",
            "drop_view_revision_listing",
            "matview_index_defs_scan",
            "owner_sweep_1",
            "owner_sweep_2",
            "trigger_sweep_1",
        ])
    );
    assert_eq!(marks, names(&["mvd0", "mvd1", "v", "vd0", "vd1", "zz_pre"]));
}

/// 確認点の数は道連れのオブジェクト数に比例して増え、`cascade_apply` は道連れ 1 件につき 1 回通る。
#[test]
fn drop_view_cascade_checkpoints_grow_with_dependents() {
    let count = |k: usize| {
        let (core, _g) = setup_drop("drop-view-prop");
        add_view_dependents(&core, k);
        let storage = core.storage_for_test();
        let txn = storage.begin_write_txn().expect("begin");
        let _ = take_site_log();
        drop_view_cascade_entry(storage, &txn).expect("drop");
        let log: Vec<&str> = take_site_log().iter().map(|r| r.0).collect();
        let apply = log.iter().filter(|n| **n == "cascade_apply").count();
        (log.len(), apply)
    };
    let (total1, apply1) = count(1);
    let (total3, apply3) = count(3);
    assert_eq!(apply1, 2);
    assert_eq!(apply3, 6);
    assert!(total3 > total1, "{total1} -> {total3}");
}

/// 一時表の `ON COMMIT` 等が使う `drop_tables_in_txn` は確認点を 1 つも通らず、DDL 印は従来どおり記録する（挙動不変）。
#[test]
fn drop_tables_in_txn_for_temp_tables_passes_no_checkpoint() {
    let (core, _g) = setup_drop("temp-path");
    let storage = core.storage_for_test();
    let txn = storage.begin_write_txn().expect("begin");
    let _ = take_site_log();
    let report = storage
        .drop_tables_in_txn(&txn, &names(&["o3"]), false, DropBehavior::Restrict)
        .expect("drop");
    assert_eq!(report.dropped, 1);
    let passed: Vec<&str> = take_site_log().iter().map(|r| r.0).collect();
    for site in &passed {
        assert!(
            !TXN_ONLY_SITE_PREFIXES.iter().any(|p| site.starts_with(p)),
            "passed {site}: {passed:?}"
        );
    }
    assert_eq!(
        crate::storage::commit_log::ddl_tables_for_test(&txn),
        Some(names(&["o3"]))
    );
}

fn run_in_txn<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut crate::sql::transaction::SessionTransaction<'a>,
    sql: &str,
) -> std::result::Result<crate::sql::SqlOutcome, SqlSurfaceError> {
    core.execute_sql_in_txn(&ctx("tenant-a"), session, txn, sql)
}

/// Issue #3780: SERIAL の所有 SEQUENCE を道連れにする `DROP TABLE t` を各確認点で中断させ、`ROLLBACK TO` で
/// 復帰して `dropped`（`removed` でない）の印のまま積み直せること。復帰した Tx は他の表を読め、中断した試行の
/// 部分適用（SEQUENCE の欠落・印）が残らない。最後の ROLLBACK で fixture が何も失わない。
#[test]
fn drop_table_owned_sequence_interrupt_recovers_via_rollback_to_and_redrops() {
    let (core, _g) = setup_drop("drop-owned-seq-recover");
    let mut session = operator();
    let mut fired_any = false;
    for n in 0..5000u32 {
        let mut txn = core.new_session_transaction();
        run_in_txn(&core, &mut session, &mut txn, "BEGIN").expect("begin");
        run_in_txn(&core, &mut session, &mut txn, "SAVEPOINT sp").expect("savepoint");
        let _ = take_site_log();
        let g = install_fire_at_nth_check(n);
        let r = run_in_txn(&core, &mut session, &mut txn, "DROP TABLE t");
        drop(g);
        let _ = take_site_log();
        let completed = match r {
            Ok(_) => true,
            Err(SqlSurfaceError::QueryCanceled { .. }) => {
                fired_any = true;
                assert_eq!(txn.status(), TransactionStatus::Failed, "n={n}");
                run_in_txn(&core, &mut session, &mut txn, "ROLLBACK TO sp").expect("rollback to");
                assert_eq!(txn.status(), TransactionStatus::InTransaction, "n={n}");
                assert!(!txn.ddl_removed() && !txn.ddl_dropped(), "n={n}");
                // 中断した試行の部分適用が残っていれば、積み直しも後続の読み取りも通らない。
                run_in_txn(&core, &mut session, &mut txn, "DROP TABLE t").expect("redrop");
                false
            }
            Err(e) => panic!("probe n={n}: {e:?}"),
        };
        assert!(txn.ddl_dropped() && !txn.ddl_removed(), "n={n}");
        run_in_txn(&core, &mut session, &mut txn, "SELECT id FROM o1")
            .expect("other table readable");
        run_in_txn(&core, &mut session, &mut txn, "ROLLBACK").expect("rollback");
        drop_fixture_survives(&core);
        if completed {
            assert!(fired_any, "at least one checkpoint fired");
            return;
        }
    }
    panic!("the statement never completed within 5000 checks");
}
/// Issue #3781: `DROP TYPE` の後に作り直した型を引く `CREATE TABLE`（型名の解決は共有 write txn の
/// `get_enum_type_in_shared_txn` の確認点を通る）を各確認点で中断させ、`ROLLBACK TO` で復帰して積み直せること。
/// 中断した試行の部分適用（表の欠落・印）が残らず、積み直した表は新しい定義の列を持つ。`DROP TYPE` は印を立てない。
#[test]
fn create_table_with_recreated_type_interrupt_recovers_via_rollback_to() {
    let (core, _g) = setup_drop("drop-type-recover");
    let mut session = operator();
    core.execute_sql_in_session(
        &ctx("tenant-a"),
        &mut session,
        "CREATE TYPE mood AS ENUM ('a', 'b')",
    )
    .expect("create type");
    let create = "CREATE TABLE x781 (id BIGINT PRIMARY KEY, c mood)";
    let mut fired_any = false;
    for n in 0..5000u32 {
        let mut txn = core.new_session_transaction();
        run_in_txn(&core, &mut session, &mut txn, "BEGIN").expect("begin");
        run_in_txn(&core, &mut session, &mut txn, "DROP TYPE mood").expect("drop type");
        run_in_txn(&core, &mut session, &mut txn, "SAVEPOINT a").expect("savepoint a");
        let recreate = "CREATE TYPE mood AS ENUM ('z', 'y')";
        run_in_txn(&core, &mut session, &mut txn, recreate).expect("recreate");
        run_in_txn(&core, &mut session, &mut txn, "SAVEPOINT b").expect("savepoint b");
        let _ = take_site_log();
        let g = install_fire_at_nth_check(n);
        let r = run_in_txn(&core, &mut session, &mut txn, create);
        drop(g);
        let _ = take_site_log();
        let completed = match r {
            Ok(_) => true,
            Err(e) if e.wire_code() == "57014" => {
                fired_any = true;
                assert_eq!(txn.status(), TransactionStatus::Failed, "n={n}");
                run_in_txn(&core, &mut session, &mut txn, "ROLLBACK TO b").expect("rollback to");
                assert_eq!(txn.status(), TransactionStatus::InTransaction, "n={n}");
                run_in_txn(&core, &mut session, &mut txn, create).expect("redo");
                false
            }
            Err(e) => panic!("probe n={n}: {e:?}"),
        };
        assert!(!txn.ddl_removed() && !txn.ddl_dropped(), "n={n}");
        let insert = "INSERT INTO x781 (id, c) VALUES (1, 'z') USING OPERATION_ID 'i781'";
        run_in_txn(&core, &mut session, &mut txn, insert).expect("new label accepted");
        run_in_txn(&core, &mut session, &mut txn, "ROLLBACK").expect("rollback");
        // 確定済みの世界には表も新しい型も残らない。
        run_in_txn(&core, &mut session, &mut txn, "BEGIN").expect("begin");
        assert!(
            run_in_txn(&core, &mut session, &mut txn, "SELECT id FROM x781").is_err(),
            "n={n}"
        );
        run_in_txn(&core, &mut session, &mut txn, "ROLLBACK").expect("rollback");
        if completed {
            assert!(fired_any, "at least one checkpoint fired");
            return;
        }
    }
    panic!("the statement never completed within 5000 checks");
}
