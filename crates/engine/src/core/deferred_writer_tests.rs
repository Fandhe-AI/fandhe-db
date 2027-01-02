//! 明示トランザクションの writer 遅延取得（Issue #2400）と、暗黙トランザクションの取得の時点（開始で取る形と、
//! 最初の書き込みで取る形。Issue #2401・#4675）のクレート内テスト。
//!
//! `SessionTransaction::write_txn()`（`pub(crate)`）で writer の有無を直接観測する。対象ビヘイビアは
//! PERSIST-4・SQL-31・TABLE-3・WIRE-16（ポインタ表記のみ。設計記録は `docs/design/explicit-transaction.md`）。
//! 結合側（他セッションの待機・`55P03`）は `tests/sql_t01_39/sql31_deferred_writer.rs` が担う。

use super::EngineCore;
use crate::catalog::{ColumnDef, ColumnType, TableSchema};
use crate::kernel::CpuScalarProvider;
use crate::policy::PolicyContext;
use crate::sql::mode::SessionState;
use crate::sql::transaction::TransactionStatus;
use crate::storage::{Storage, Visibility};
use crate::test_util::temp_db::{unique_db_path, CleanupGuard};

fn new_core(tag: &str) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(tag);
    let guard = CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    for name in ["documents", "docs2"] {
        storage
            .create_table(&TableSchema::new(
                name,
                vec![
                    ColumnDef::new("embedding", ColumnType::Vector(2), false),
                    ColumnDef::new("n", ColumnType::BigInt, false),
                ],
            ))
            .expect("create table");
    }
    (
        EngineCore::from_storage(storage, Box::new(CpuScalarProvider)),
        guard,
    )
}

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn insert(id: u64, op: &str) -> String {
    format!(
        "INSERT INTO documents (id, embedding, n) VALUES ({id}, '[1.0, 0.0]', 1) \
         USING OPERATION_ID '{op}'"
    )
}

/// 読み取りだけの間は writer を持たず、最初の書き込み文で取得する（AC2）。
/// 書き込み文の種類ごとに新しい Tx で確かめる。
#[test]
fn first_write_statement_acquires_writer_for_each_dml_kind() {
    let (core, _g) = new_core("deferred-writer-kinds");
    let caller = ctx("tenant-a");
    let mut session = SessionState::default();
    core.execute_sql_in_session(&caller, &mut session, &insert(1, "seed"))
        .expect("seed");

    let writes = [
        insert(2, "w-insert"),
        "UPDATE documents SET n = 2 WHERE id = 1 USING OPERATION_ID 'w-update'".to_string(),
        "DELETE FROM documents WHERE id = 1 USING OPERATION_ID 'w-delete'".to_string(),
        "TRUNCATE TABLE documents USING OPERATION_ID 'w-trunc'".to_string(),
        "INSERT INTO docs2 (id, embedding, n) SELECT id, embedding, n FROM documents \
         USING OPERATION_ID 'w-insel'"
            .to_string(),
    ];
    for sql in &writes {
        let mut txn = core.new_session_transaction();
        core.execute_sql_in_txn(&caller, &mut session, &mut txn, "BEGIN")
            .expect("begin");
        assert!(txn.write_txn().is_none(), "BEGIN must not take the writer");
        core.execute_sql_in_txn(
            &caller,
            &mut session,
            &mut txn,
            "SELECT id FROM documents LIMIT 10",
        )
        .expect("select");
        assert!(txn.write_txn().is_none(), "a read must not take the writer");
        core.execute_sql_in_txn(&caller, &mut session, &mut txn, sql)
            .unwrap_or_else(|e| panic!("{sql} must succeed, got {e:?}"));
        assert!(txn.write_txn().is_some(), "{sql} must take the writer");
        core.execute_sql_in_txn(&caller, &mut session, &mut txn, "ROLLBACK")
            .expect("rollback");
        assert!(txn.write_txn().is_none());
    }
}

/// 読み取り・カーソルだけの Tx は write txn を 1 つも作らない（AC1 の構造的な証跡）。
#[test]
fn read_only_explicit_txn_creates_no_write_txn() {
    let (core, _g) = new_core("deferred-writer-readonly");
    let caller = ctx("tenant-a");
    let mut session = SessionState::default();
    core.execute_sql_in_session(&caller, &mut session, &insert(1, "seed"))
        .expect("seed");
    let before = core.storage.write_txn_creations();
    let mut txn = core.new_session_transaction();
    for sql in [
        "BEGIN",
        "SELECT id FROM documents LIMIT 10",
        "DECLARE c CURSOR FOR SELECT id FROM documents LIMIT 10",
        "FETCH 1 FROM c",
        "COMMIT",
    ] {
        core.execute_sql_in_txn(&caller, &mut session, &mut txn, sql)
            .unwrap_or_else(|e| panic!("{sql} must succeed, got {e:?}"));
    }
    assert_eq!(core.storage.write_txn_creations(), before);
    assert_eq!(txn.status(), TransactionStatus::Idle);
}

/// `BEGIN READ ONLY` の各読み取り文の後も writer を持たず、スナップショットだけを保持する
/// （Issue #1933・SQL-38）。COMMIT・ROLLBACK で両方手放す。
#[test]
fn read_only_txn_holds_only_read_snapshot() {
    let (core, _g) = new_core("deferred-writer-ro-snapshot");
    let caller = ctx("tenant-a");
    let mut session = SessionState::default();
    core.execute_sql_in_session(&caller, &mut session, &insert(1, "seed"))
        .expect("seed");
    for end in ["COMMIT", "ROLLBACK"] {
        let mut txn = core.new_session_transaction();
        for sql in [
            "BEGIN READ ONLY",
            "SELECT id FROM documents LIMIT 10",
            "DECLARE c CURSOR FOR SELECT id FROM documents LIMIT 10",
            "FETCH 1 FROM c",
            "EXPLAIN SELECT id FROM documents LIMIT 10",
        ] {
            core.execute_sql_in_txn(&caller, &mut session, &mut txn, sql)
                .unwrap_or_else(|e| panic!("{sql} must succeed, got {e:?}"));
            assert!(txn.write_txn().is_none(), "{sql} must not take the writer");
            assert!(txn.read_snapshot().is_some(), "{sql}: snapshot is held");
        }
        core.execute_sql_in_txn(&caller, &mut session, &mut txn, end)
            .expect("end");
        assert!(txn.write_txn().is_none());
        assert!(txn.read_snapshot().is_none());
    }
}

/// 別セッション（同テナント・他テナント）が書き込み・commit を繰り返す間も、`BEGIN READ ONLY` の Tx は
/// writer を取らず、`write_txn` の生成数（choke point の証跡）に寄与しない（Issue #1935・SQL-38）。
/// 書き込み文の `25006` 拒否の後も同様。対照として通常の `BEGIN` は最初の書き込み文で生成数を増やす。
/// 結合側の並行・スナップショット一貫性は `tests/sql_t01_39/sql38_read_only_concurrency.rs` が担う。
#[test]
fn read_only_txn_never_takes_writer_while_others_commit() {
    let (core, _g) = new_core("deferred-writer-ro-others");
    let caller = ctx("tenant-a");
    let mut session = SessionState::default();
    core.execute_sql_in_session(&caller, &mut session, &insert(1, "seed"))
        .expect("seed");
    let mut txn = core.new_session_transaction();
    let mut ro_session = SessionState::default();
    core.execute_sql_in_txn(&caller, &mut ro_session, &mut txn, "BEGIN READ ONLY")
        .expect("begin read only");
    let others = [
        ("tenant-a", 10u64),
        ("tenant-b", 11),
        ("tenant-a", 12),
        ("tenant-b", 13),
    ];
    for (tenant, id) in others {
        // 他セッションの書き込みは成功し、生成数を増やす。
        let before = core.storage.write_txn_creations();
        core.execute_sql_in_session(&ctx(tenant), &mut session, &insert(id, &format!("o-{id}")))
            .expect("other session write");
        assert!(core.storage.write_txn_creations() > before);

        // READ ONLY 側の読み取り・カーソル・EXPLAIN は生成数に寄与しない。
        let before = core.storage.write_txn_creations();
        for sql in [
            "SELECT id FROM documents LIMIT 10",
            "DECLARE c CURSOR FOR SELECT id FROM documents LIMIT 10",
            "FETCH 1 FROM c",
            "CLOSE c",
            "EXPLAIN SELECT id FROM documents LIMIT 10",
        ] {
            core.execute_sql_in_txn(&caller, &mut ro_session, &mut txn, sql)
                .unwrap_or_else(|e| panic!("{sql} must succeed, got {e:?}"));
            assert!(txn.write_txn().is_none(), "{sql} must not take the writer");
            assert!(txn.read_snapshot().is_some(), "{sql}: snapshot is held");
        }
        assert_eq!(core.storage.write_txn_creations(), before);
    }

    // 書き込み文は 25006 で拒否され、writer を取らない。
    let before = core.storage.write_txn_creations();
    let err = core
        .execute_sql_in_txn(&caller, &mut ro_session, &mut txn, &insert(99, "ro-w"))
        .expect_err("25006");
    assert_eq!(err.wire_code(), "25006");
    assert!(txn.write_txn().is_none());
    assert_eq!(core.storage.write_txn_creations(), before);

    core.execute_sql_in_txn(&caller, &mut ro_session, &mut txn, "ROLLBACK")
        .expect("rollback");
    assert!(txn.write_txn().is_none());
    assert!(txn.read_snapshot().is_none());

    // 対照: 通常の BEGIN は最初の書き込み文で writer を取る。
    let mut plain = core.new_session_transaction();
    let mut plain_session = SessionState::default();
    core.execute_sql_in_txn(&caller, &mut plain_session, &mut plain, "BEGIN")
        .expect("begin");
    let before = core.storage.write_txn_creations();
    core.execute_sql_in_txn(
        &caller,
        &mut plain_session,
        &mut plain,
        &insert(98, "plain-w"),
    )
    .expect("plain write");
    assert!(plain.write_txn().is_some());
    assert!(core.storage.write_txn_creations() > before);
    core.execute_sql_in_txn(&caller, &mut plain_session, &mut plain, "ROLLBACK")
        .expect("rollback");
}

/// 表・索引の DDL は writer を取って共有 write txn へ積む（SQL-80・Issue #3313）。ROLLBACK で痕跡を残さない。
#[test]
fn ddl_in_explicit_txn_takes_writer_and_rolls_back_cleanly() {
    let (core, _g) = new_core("deferred-writer-ddl");
    let caller = ctx("tenant-a");
    let mut session = SessionState::default();
    session.allow_ddl();
    let mut txn = core.new_session_transaction();
    core.execute_sql_in_txn(&caller, &mut session, &mut txn, "BEGIN")
        .expect("begin");
    assert!(txn.write_txn().is_none());
    core.execute_sql_in_txn(
        &caller,
        &mut session,
        &mut txn,
        "CREATE TABLE t9 (id BIGINT PRIMARY KEY)",
    )
    .expect("DDL is accepted");
    assert!(txn.write_txn().is_some());
    assert!(txn.has_ddl());
    assert_eq!(txn.status(), TransactionStatus::InTransaction);
    core.execute_sql_in_txn(&caller, &mut session, &mut txn, "ROLLBACK")
        .expect("rollback");
    assert!(core.storage.get_table_schema("t9").is_err());
}

/// SERIAL 列を持つ `CREATE TABLE` は明示 Tx 内で受理され（SQL-80・Issue #3553。旧挙動は `0A000`）、表と暗黙
/// SEQUENCE は共有 write txn に積まれる。COMMIT で確定し、ROLLBACK では表も暗黙 SEQUENCE も残らない。
#[test]
fn serial_column_ddl_in_explicit_txn_is_accepted_and_follows_commit_or_rollback() {
    let (core, _g) = new_core("deferred-writer-ddl-serial");
    let caller = ctx("tenant-a");
    let mut session = SessionState::default();
    session.allow_ddl();

    // ROLLBACK: DDL の印と writer は立つが、表は残らない。
    let mut txn = core.new_session_transaction();
    core.execute_sql_in_txn(&caller, &mut session, &mut txn, "BEGIN")
        .expect("begin");
    core.execute_sql_in_txn(
        &caller,
        &mut session,
        &mut txn,
        "CREATE TABLE t9 (id BIGINT PRIMARY KEY, n SERIAL)",
    )
    .expect("SERIAL is accepted");
    assert!(txn.write_txn().is_some());
    assert!(txn.has_ddl());
    assert_eq!(txn.status(), TransactionStatus::InTransaction);
    core.execute_sql_in_txn(&caller, &mut session, &mut txn, "ROLLBACK")
        .expect("rollback");
    assert!(core.storage.get_table_schema("t9").is_err());

    // COMMIT: 表が確定する。
    let mut txn = core.new_session_transaction();
    core.execute_sql_in_txn(&caller, &mut session, &mut txn, "BEGIN")
        .expect("begin");
    core.execute_sql_in_txn(
        &caller,
        &mut session,
        &mut txn,
        "CREATE TABLE t9 (id BIGINT PRIMARY KEY, n SERIAL)",
    )
    .expect("SERIAL is accepted again");
    core.execute_sql_in_txn(&caller, &mut session, &mut txn, "COMMIT")
        .expect("commit");
    assert!(core.storage.get_table_schema("t9").is_ok());
}

/// 一時表だけを触る Tx は永続側の writer を取らない。
#[test]
fn temp_table_statements_do_not_take_persistent_writer() {
    let (core, _g) = new_core("deferred-writer-temp");
    let caller = ctx("tenant-a");
    let mut session = SessionState::default();
    session.allow_ddl();
    core.execute_sql_in_session(
        &caller,
        &mut session,
        "CREATE TEMP TABLE tt (id BIGINT PRIMARY KEY, n INTEGER)",
    )
    .expect("create temp");
    let mut txn = core.new_session_transaction();
    core.execute_sql_in_txn(&caller, &mut session, &mut txn, "BEGIN")
        .expect("begin");
    core.execute_sql_in_txn(
        &caller,
        &mut session,
        &mut txn,
        "INSERT INTO tt (id, n) VALUES (1, 1)",
    )
    .expect("temp insert");
    core.execute_sql_in_txn(
        &caller,
        &mut session,
        &mut txn,
        "SELECT id FROM tt LIMIT 10",
    )
    .expect("temp select");
    assert!(txn.write_txn().is_none());
    core.execute_sql_in_txn(&caller, &mut session, &mut txn, "COMMIT")
        .expect("commit");
}

/// 暗黙トランザクションは最初の書き込み文まで writer を取らず、取った後は取り直さない（SQL-31・WIRE-16。Issue #4675）。
#[test]
fn an_implicit_txn_takes_the_writer_at_the_first_write() {
    let (core, _g) = new_core("deferred-writer-implicit");
    let caller = ctx("tenant-a");
    let mut session = SessionState::default();
    let mut txn = core.new_session_transaction();
    core.begin_implicit_transaction(&mut txn, &session)
        .expect("begin implicit");
    assert!(txn.write_txn().is_none());
    let read = "SELECT id FROM documents LIMIT 10";
    core.execute_sql_in_txn(&caller, &mut session, &mut txn, read)
        .expect("select");
    assert!(txn.write_txn().is_none());
    let before = core.storage.write_txn_creations();
    for sql in [
        insert(2, "imp-insert"),
        "UPDATE documents SET n = 3 WHERE id = 2 USING OPERATION_ID 'imp-update'".to_string(),
        read.to_string(),
    ] {
        core.execute_sql_in_txn(&caller, &mut session, &mut txn, &sql)
            .unwrap_or_else(|e| panic!("{sql} must succeed, got {e:?}"));
        assert!(txn.write_txn().is_some(), "{sql}");
        assert_eq!(core.storage.write_txn_creations(), before + 1, "{sql}");
    }
    txn.commit_implicit(&mut session).expect("commit");
}

fn count<'e>(
    core: &'e EngineCore,
    caller: &PolicyContext,
    session: &mut SessionState,
    txn: &mut crate::sql::transaction::SessionTransaction<'e>,
) -> String {
    let sql = "SELECT COUNT(*) FROM documents";
    let out = core
        .execute_sql_in_txn(caller, session, txn, sql)
        .expect("count");
    format!("{out:?}")
}

/// 書き込みの前の暗黙トランザクションの読み取りは、ほかのセッションを待たせず、文ごとに確定済みの最新を見る。
#[test]
fn an_implicit_txn_reads_the_latest_rows_per_statement_before_the_first_write() {
    let (core, _g) = new_core("deferred-writer-implicit-latest");
    let caller = ctx("tenant-a");
    let mut session = SessionState::default();
    let mut txn = core.new_session_transaction();
    core.begin_implicit_transaction(&mut txn, &session)
        .expect("begin implicit");
    let first = count(&core, &caller, &mut session, &mut txn);
    let mut other = SessionState::default();
    core.execute_sql_in_session(&caller, &mut other, &insert(7, "other"))
        .expect("another session writes");
    assert_ne!(count(&core, &caller, &mut session, &mut txn), first);
    txn.abort_implicit();
}

/// 既定の分離レベルが `REPEATABLE READ` のセッションは変えない。
#[test]
fn a_repeatable_read_default_is_unchanged() {
    let (core, _g) = new_core("deferred-writer-implicit-rr");
    let caller = ctx("tenant-a");
    let mut session = SessionState::default();
    let set = "SET SESSION CHARACTERISTICS AS TRANSACTION ISOLATION LEVEL REPEATABLE READ";
    let mut plain = core.new_session_transaction();
    core.execute_sql_in_txn(&caller, &mut session, &mut plain, set)
        .expect("set default");
    let mut txn = core.new_session_transaction();
    core.begin_implicit_transaction(&mut txn, &session)
        .expect("begin implicit");
    assert!(txn.write_txn().is_some());
    txn.abort_implicit();
}

/// テナント A の読み取りだけの Tx 中にテナント B が書いても、B の書き込みは待たされず成功する。
#[test]
fn other_tenant_write_during_read_only_txn_is_not_blocked() {
    let (core, _g) = new_core("deferred-writer-tenant");
    let a = ctx("tenant-a");
    let b = ctx("tenant-b");
    let mut session_a = SessionState::default();
    let mut session_b = SessionState::default();
    let mut txn = core.new_session_transaction();
    core.execute_sql_in_txn(&a, &mut session_a, &mut txn, "BEGIN")
        .expect("begin");
    core.execute_sql_in_txn(
        &a,
        &mut session_a,
        &mut txn,
        "SELECT id FROM documents LIMIT 10",
    )
    .expect("select");
    core.execute_sql_in_session(&b, &mut session_b, &insert(7, "b-1"))
        .expect("tenant-b write is not blocked");
    core.execute_sql_in_txn(&a, &mut session_a, &mut txn, "COMMIT")
        .expect("commit");
}

/// 暗黙 Tx の開始直後の読み取りスナップショットは、新たに開いた確定済み読み取りと同じ世代を指す
/// （Issue #2401。snapshot は writer 取得後に開かれる）。
#[test]
fn implicit_txn_snapshot_matches_committed_state_at_begin() {
    use redb::ReadableDatabase;
    let (core, _g) = new_core("deferred-writer-implicit-gen");
    let caller = ctx("tenant-a");
    let mut session = SessionState::default();
    core.execute_sql_in_session(&caller, &mut session, &insert(1, "seed"))
        .expect("seed");
    let mut txn = core.new_session_transaction();
    core.begin_implicit_transaction(&mut txn, &session)
        .expect("begin implicit");
    let read_gen = |r: &redb::ReadTransaction| {
        r.open_table(crate::storage::GENERATION_TABLE)
            .expect("open generation table")
            .get("generation")
            .expect("get")
            .map(|v| v.value())
    };
    let fresh = core.storage.db().begin_read().expect("begin_read");
    let snapshot = txn.read_snapshot().expect("snapshot");
    assert_eq!(read_gen(snapshot), read_gen(&fresh));
    txn.abort_implicit();
}

/// 読み取り源の三分岐（SQL-19・SQL-31・Issue #2403）。取得前は `BEGIN` 時点のスナップショット、
/// 書き込み後は共有 write txn、`Idle` は fail-closed（`XX000`）。
#[test]
fn read_source_switches_between_begin_snapshot_and_writer() {
    use crate::sql::transaction::TxnReadSource;
    let (core, _g) = new_core("deferred-writer-read-source");
    let caller = ctx("tenant-a");
    let mut session = SessionState::default();
    let mut txn = core.new_session_transaction();
    assert_eq!(
        txn.read_source().err().map(|e| e.wire_code().to_string()),
        Some("XX000".to_string()),
        "Idle must fail closed"
    );
    core.execute_sql_in_txn(&caller, &mut session, &mut txn, "BEGIN")
        .expect("begin");
    assert!(matches!(
        txn.read_source(),
        Ok(TxnReadSource::BeginSnapshot(_))
    ));
    core.execute_sql_in_txn(&caller, &mut session, &mut txn, &insert(1, "w1"))
        .expect("insert");
    assert!(matches!(txn.read_source(), Ok(TxnReadSource::Writer(_))));
    core.execute_sql_in_txn(&caller, &mut session, &mut txn, "ROLLBACK")
        .expect("rollback");
    assert!(txn.read_source().is_err());
}

/// 暗黙 Tx の時間の上限は、占有を待った時間だけ起点を後ろへずらす。ずらすのは 1 回で、占有を持つ時間は延びない
/// （Issue #4675）。
#[test]
fn the_wait_for_the_writer_is_not_counted_in_the_duration_limit() {
    use crate::interrupt::advance_clock;
    use std::time::Duration;
    const LIMIT: Duration = Duration::from_millis(1500);
    let (core, _g) = new_core("deferred-writer-implicit-wait");
    let core = core
        .with_write_lock_wait(Duration::from_secs(30))
        .with_transaction_limits(crate::sql::transaction::TransactionLimits {
            max_duration: LIMIT,
            ..Default::default()
        });
    let caller = ctx("tenant-a");
    let mut session = SessionState::default();
    let mut txn = core.new_session_transaction();
    core.begin_implicit_transaction(&mut txn, &session)
        .expect("begin implicit");
    // 占有の印は最初の書き込みで張り、期限はずらした後の起点から数える（Issue #4714 の送信の期限が読む）。
    let hold = txn.writer_hold();
    assert!(
        hold.deadline().is_none(),
        "no writer before the first write"
    );
    let began = std::time::Instant::now();
    let (held_tx, held_rx) = std::sync::mpsc::channel();
    std::thread::scope(|s| {
        s.spawn(|| {
            let holder = core.storage.begin_write_txn().expect("holder");
            held_tx.send(()).expect("signal");
            std::thread::sleep(LIMIT + Duration::from_millis(500));
            drop(holder);
        });
        held_rx.recv().expect("held");
        core.execute_sql_in_txn(&caller, &mut session, &mut txn, &insert(2, "waited"))
            .expect("the wait is not counted");
    });
    assert!(hold.deadline().expect("held") > began + LIMIT);
    core.execute_sql_in_txn(&caller, &mut session, &mut txn, &insert(3, "next"))
        .expect("within the limit");
    let _late = advance_clock(LIMIT);
    let err = core
        .execute_sql_in_txn(&caller, &mut session, &mut txn, &insert(4, "late"))
        .expect_err("the limit still applies while the writer is held");
    assert_eq!(err.wire_code(), "54000");
}

/// 最初の書き込みが DDL の暗黙 Tx も、占有の待ち切れは `55P03`（Tx の上限より待機の上限が長くても `54000` に
/// しない。待ちは上限に数えないため。Issue #4675）。
#[test]
fn a_ddl_first_write_of_an_implicit_txn_times_out_with_55p03() {
    use std::time::Duration;
    const LIMIT: Duration = Duration::from_millis(500);
    let (core, _g) = new_core("deferred-writer-implicit-ddl-wait");
    let core = core
        .with_write_lock_wait(LIMIT * 2)
        .with_transaction_limits(crate::sql::transaction::TransactionLimits {
            max_duration: LIMIT,
            ..Default::default()
        });
    let caller = ctx("tenant-a");
    let mut session = SessionState::default();
    session.allow_ddl();
    let mut txn = core.new_session_transaction();
    core.begin_implicit_transaction(&mut txn, &session)
        .expect("begin implicit");
    let (held_tx, held_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let err = std::thread::scope(|s| {
        let storage = &core.storage;
        s.spawn(move || {
            let holder = storage.begin_write_txn().expect("holder");
            held_tx.send(()).expect("signal");
            release_rx.recv().expect("release");
            drop(holder);
        });
        held_rx.recv().expect("held");
        let sql = "CREATE TABLE made (id BIGINT PRIMARY KEY)";
        let result = core.execute_sql_in_txn(&caller, &mut session, &mut txn, sql);
        release_tx.send(()).expect("release");
        result.expect_err("the writer is held")
    });
    assert_eq!(err.wire_code(), "55P03");
}

/// 書きうる文（ルーチン・採番を呼ぶ文と `DO`）は、本体や行を読む前に占有を取る。
#[test]
fn a_statement_that_may_write_takes_the_writer_before_it_reads() {
    let (core, _g) = new_core("deferred-writer-implicit-may-write");
    let caller = ctx("tenant-a");
    let mut session = SessionState::default();
    session.allow_ddl();
    for sql in ["CREATE SEQUENCE s", &insert(1, "seed")] {
        core.execute_sql_in_session(&caller, &mut session, sql)
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    for sql in [
        "SELECT nextval('s'), n FROM documents LIMIT 1",
        "DO 'BEGIN PERFORM 1; END'",
    ] {
        let mut txn = core.new_session_transaction();
        core.begin_implicit_transaction(&mut txn, &session)
            .expect("begin implicit");
        core.execute_sql_in_txn(&caller, &mut session, &mut txn, sql)
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
        assert!(txn.write_txn().is_some(), "{sql}");
        txn.abort_implicit();
    }
}
