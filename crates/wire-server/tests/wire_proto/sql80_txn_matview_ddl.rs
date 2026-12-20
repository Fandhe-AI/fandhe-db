//! 明示・暗黙トランザクション内の `CREATE MATERIALIZED VIEW`（SQL-80・SQL-31・WIRE-16・TABLE-42 のポインタ、
//! Issue #3555。設計記録: `docs/design/explicit-transaction.md`）を、生バイトの wire クライアント越しに検証する
//! 結合テスト。コマンドタグ（`SELECT n`・`CREATE MATERIALIZED VIEW`・`REFRESH MATERIALIZED VIEW`・`DROP MATERIALIZED VIEW`）、暗黙トランザクションの原子性（後続の文の失敗でメッセージ全体がロールバックされる）、
//! 未対応の形の `0A000`（受け皿は #3533）を固定する。`sql80_txn_table_ddl.rs` と同じ流儀。

use crate::common;
use crate::temp_db;

use std::sync::Arc;

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::storage::Storage;

use common::*;

fn new_core() -> (Arc<EngineCore>, temp_db::CleanupGuard) {
    let path = temp_db::unique_db_path("sql80-txn-matview-wire");
    let guard = temp_db::CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    (
        Arc::new(EngineCore::from_storage(
            storage,
            Box::new(CpuScalarProvider),
        )),
        guard,
    )
}

/// DDL 権限を持つユーザー `alice`（`--ddl-allowed-users` 相当）で接続する。
fn connect(core: Arc<EngineCore>) -> std::net::TcpStream {
    let users_path = write_user_store_file(&[("alice", "tenant-a", "correct-horse")]);
    let addr = spawn_server_with_engine_ddl_users(&users_path, core, &["alice"]);
    authenticate_to_ready_for_query(addr, "alice", "correct-horse")
}

fn expect_tag(stream: &mut std::net::TcpStream, sql: &str, tag: &str, status: u8) {
    send_simple_query(stream, sql);
    assert_eq!(read_command_complete(stream), tag, "{sql}");
    assert_eq!(read_ready_for_query_status(stream), status, "{sql}");
}

fn expect_error(stream: &mut std::net::TcpStream, sql: &str, sqlstate: &str, status: u8) {
    send_simple_query(stream, sql);
    expect_error_response_with_sqlstate(stream, sqlstate);
    assert_eq!(read_ready_for_query_status(stream), status, "{sql}");
}

/// `SELECT body FROM <relation>` の行数。
fn count_rows(stream: &mut std::net::TcpStream, relation: &str) -> usize {
    send_simple_query(
        stream,
        &format!("SELECT body FROM {relation} ORDER BY body LIMIT 10"),
    );
    let _ = read_row_description(stream);
    let mut n = 0;
    loop {
        let (kind, _) = read_message(stream);
        match kind {
            b'D' => n += 1,
            b'C' => {}
            b'Z' => return n,
            other => panic!("unexpected message {other}"),
        }
    }
}

fn seed(stream: &mut std::net::TcpStream) {
    expect_tag(
        stream,
        "CREATE TABLE t (id BIGINT PRIMARY KEY, body TEXT);",
        "CREATE TABLE",
        b'I',
    );
    expect_tag(
        stream,
        "INSERT INTO t (id, body) VALUES (1, 'a') USING OPERATION_ID 'mv-seed-1';",
        "INSERT 0 1",
        b'I',
    );
}

/// psql 形（文末 `;`）の明示 Tx で、各文のコマンドタグが autocommit と同じで、COMMIT で確定する。
#[test]
fn psql_style_transaction_tags_and_commit() {
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    seed(&mut stream);
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(
        &mut stream,
        "CREATE MATERIALIZED VIEW mv AS SELECT body FROM t;",
        "SELECT 1",
        b'T',
    );
    expect_tag(&mut stream, "COMMIT;", "COMMIT", b'I');
    assert_eq!(count_rows(&mut stream, "mv"), 1);

    // 別の Tx で `WITH NO DATA` を作る。
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(
        &mut stream,
        "CREATE MATERIALIZED VIEW mv_nd AS SELECT body FROM t WITH NO DATA;",
        "CREATE MATERIALIZED VIEW",
        b'T',
    );
    expect_tag(&mut stream, "COMMIT;", "COMMIT", b'I');

    // `REFRESH`・`DROP MATERIALIZED VIEW` も Tx 内で受理される（Issue #3703）。REFRESH は同じ Tx の INSERT を読み、
    // COMMIT で内容が入れ替わる。
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(
        &mut stream,
        "INSERT INTO t (id, body) VALUES (2, 'b') USING OPERATION_ID 'mv-psql-2';",
        "INSERT 0 1",
        b'T',
    );
    expect_tag(
        &mut stream,
        "REFRESH MATERIALIZED VIEW mv;",
        "REFRESH MATERIALIZED VIEW",
        b'T',
    );
    expect_tag(&mut stream, "COMMIT;", "COMMIT", b'I');
    assert_eq!(count_rows(&mut stream, "mv"), 2);

    // DROP は ROLLBACK で戻り（再度作成すると重複）、COMMIT で消える。
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(
        &mut stream,
        "DROP MATERIALIZED VIEW mv_nd;",
        "DROP MATERIALIZED VIEW",
        b'T',
    );
    expect_tag(&mut stream, "ROLLBACK;", "ROLLBACK", b'I');
    expect_error(
        &mut stream,
        "CREATE MATERIALIZED VIEW mv_nd AS SELECT body FROM t;",
        "42P07",
        b'I',
    );
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(
        &mut stream,
        "DROP MATERIALIZED VIEW mv_nd;",
        "DROP MATERIALIZED VIEW",
        b'T',
    );
    expect_tag(&mut stream, "COMMIT;", "COMMIT", b'I');
    expect_error(
        &mut stream,
        "SELECT body FROM mv_nd LIMIT 1;",
        "42P01",
        b'I',
    );
}

/// 暗黙 Tx: `INSERT; REFRESH` は 1 メッセージで反映され、後続の文の失敗では REFRESH の内容も DROP した定義も戻る。
#[test]
fn implicit_transaction_refresh_and_drop_are_atomic() {
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    seed(&mut stream);
    expect_tag(
        &mut stream,
        "CREATE MATERIALIZED VIEW mv AS SELECT body FROM t;",
        "SELECT 1",
        b'I',
    );
    send_simple_query(
        &mut stream,
        "INSERT INTO t (id, body) VALUES (2, 'b') USING OPERATION_ID 'mv-imp-r1'; \
         REFRESH MATERIALIZED VIEW mv; \
         SELECT body FROM no_such_table LIMIT 1",
    );
    assert_eq!(read_command_complete(&mut stream), "INSERT 0 1");
    assert_eq!(
        read_command_complete(&mut stream),
        "REFRESH MATERIALIZED VIEW"
    );
    expect_error_response_with_sqlstate(&mut stream, "42P01");
    assert_eq!(read_ready_for_query_status(&mut stream), b'I');
    assert_eq!(count_rows(&mut stream, "mv"), 1);
    assert_eq!(count_rows(&mut stream, "t"), 1);

    send_simple_query(
        &mut stream,
        "DROP MATERIALIZED VIEW mv; SELECT body FROM no_such_table LIMIT 1",
    );
    assert_eq!(read_command_complete(&mut stream), "DROP MATERIALIZED VIEW");
    expect_error_response_with_sqlstate(&mut stream, "42P01");
    assert_eq!(read_ready_for_query_status(&mut stream), b'I');
    assert_eq!(count_rows(&mut stream, "mv"), 1);

    send_simple_query(
        &mut stream,
        "INSERT INTO t (id, body) VALUES (2, 'b') USING OPERATION_ID 'mv-imp-r2'; \
         REFRESH MATERIALIZED VIEW mv",
    );
    assert_eq!(read_command_complete(&mut stream), "INSERT 0 1");
    assert_eq!(
        read_command_complete(&mut stream),
        "REFRESH MATERIALIZED VIEW"
    );
    assert_eq!(read_ready_for_query_status(&mut stream), b'I');
    assert_eq!(count_rows(&mut stream, "mv"), 2);
}

/// ROLLBACK では作成した matview が残らない。
#[test]
fn psql_style_transaction_rolls_back_create() {
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    seed(&mut stream);
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(
        &mut stream,
        "CREATE MATERIALIZED VIEW mv AS SELECT body FROM t;",
        "SELECT 1",
        b'T',
    );
    expect_tag(&mut stream, "ROLLBACK;", "ROLLBACK", b'I');
    expect_error(&mut stream, "SELECT body FROM mv LIMIT 1;", "42P01", b'I');
}

/// 暗黙 Tx: `INSERT; CREATE MATERIALIZED VIEW` は 1 メッセージで原子的に反映され、後続の文の失敗では両方
/// ロールバックされる。
#[test]
fn implicit_transaction_is_atomic() {
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    seed(&mut stream);
    send_simple_query(
        &mut stream,
        "INSERT INTO t (id, body) VALUES (2, 'b') USING OPERATION_ID 'mv-imp-1'; \
         CREATE MATERIALIZED VIEW mv AS SELECT body FROM t",
    );
    assert_eq!(read_command_complete(&mut stream), "INSERT 0 1");
    assert_eq!(read_command_complete(&mut stream), "SELECT 2");
    assert_eq!(read_ready_for_query_status(&mut stream), b'I');
    assert_eq!(count_rows(&mut stream, "mv"), 2);

    // 後続の文が失敗すれば、INSERT も CREATE もロールバックされる。
    send_simple_query(
        &mut stream,
        "INSERT INTO t (id, body) VALUES (3, 'c') USING OPERATION_ID 'mv-imp-2'; \
         CREATE MATERIALIZED VIEW mv2 AS SELECT body FROM t; \
         SELECT body FROM no_such_table LIMIT 1",
    );
    assert_eq!(read_command_complete(&mut stream), "INSERT 0 1");
    assert_eq!(read_command_complete(&mut stream), "SELECT 3");
    expect_error_response_with_sqlstate(&mut stream, "42P01");
    assert_eq!(read_ready_for_query_status(&mut stream), b'I');
    expect_error(&mut stream, "SELECT body FROM mv2 LIMIT 1;", "42P01", b'I');
    assert_eq!(count_rows(&mut stream, "t"), 2);
}

/// 表の DDL を積んだ後の CREATE は受理され（Issue #4340）、COMMIT で確定し、ROLLBACK では何も残らない。
/// 閉じたままの形（ポリシーの DDL の後。受け皿 #3533）は `0A000` で、Tx は失敗状態になり ROLLBACK で戻る。
// tracked: #3533
#[test]
fn create_after_table_ddl_is_accepted_and_policy_ddl_stays_closed() {
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    seed(&mut stream);
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(
        &mut stream,
        "CREATE TABLE side (note TEXT);",
        "CREATE TABLE",
        b'T',
    );
    expect_tag(
        &mut stream,
        "CREATE MATERIALIZED VIEW mv AS SELECT body FROM t;",
        "SELECT 1",
        b'T',
    );
    expect_tag(&mut stream, "COMMIT;", "COMMIT", b'I');
    assert_eq!(count_rows(&mut stream, "mv"), 1);

    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(
        &mut stream,
        "CREATE TABLE side2 (note TEXT);",
        "CREATE TABLE",
        b'T',
    );
    expect_tag(
        &mut stream,
        "CREATE MATERIALIZED VIEW mv2 AS SELECT body FROM t;",
        "SELECT 1",
        b'T',
    );
    expect_tag(&mut stream, "ROLLBACK;", "ROLLBACK", b'I');
    expect_error(&mut stream, "SELECT body FROM mv2 LIMIT 1;", "42P01", b'I');

    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(
        &mut stream,
        "CREATE POLICY p_all ON t USING (true);",
        "CREATE POLICY",
        b'T',
    );
    expect_error(
        &mut stream,
        "CREATE MATERIALIZED VIEW mv3 AS SELECT body FROM t;",
        "0A000",
        b'E',
    );
    expect_tag(&mut stream, "ROLLBACK;", "ROLLBACK", b'I');
    expect_error(&mut stream, "SELECT body FROM mv3 LIMIT 1;", "42P01", b'I');
}

/// 暗黙 Tx: `CREATE TABLE; CREATE MATERIALIZED VIEW` は 1 メッセージで受理され（Issue #4340）、後続の文の失敗では
/// 両方ロールバックされる。
#[test]
fn implicit_transaction_after_table_ddl_is_accepted_and_atomic() {
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    seed(&mut stream);
    send_simple_query(
        &mut stream,
        "CREATE TABLE side (note TEXT); \
         CREATE MATERIALIZED VIEW mv AS SELECT body FROM t;",
    );
    assert_eq!(read_command_complete(&mut stream), "CREATE TABLE");
    assert_eq!(read_command_complete(&mut stream), "SELECT 1");
    assert_eq!(read_ready_for_query_status(&mut stream), b'I');
    assert_eq!(count_rows(&mut stream, "mv"), 1);

    send_simple_query(
        &mut stream,
        "CREATE TABLE side2 (note TEXT); \
         CREATE MATERIALIZED VIEW mv2 AS SELECT body FROM t; \
         SELECT body FROM no_such_table LIMIT 1",
    );
    assert_eq!(read_command_complete(&mut stream), "CREATE TABLE");
    assert_eq!(read_command_complete(&mut stream), "SELECT 1");
    expect_error_response_with_sqlstate(&mut stream, "42P01");
    assert_eq!(read_ready_for_query_status(&mut stream), b'I');
    expect_error(&mut stream, "SELECT body FROM mv2 LIMIT 1;", "42P01", b'I');
    expect_error(
        &mut stream,
        "SELECT note FROM side2 LIMIT 1;",
        "42P01",
        b'I',
    );
}

/// 実体化対象を tenant-a の 2 文脈（Public+Private・Public のみ）にした core（実行者が他文脈を包含する構成。
/// 単一テナントの導出だけでは他文脈が無く、他文脈の印が立たない。Issue #3945）。
fn new_core_with_public_context() -> (Arc<EngineCore>, temp_db::CleanupGuard) {
    let path = temp_db::unique_db_path("sql80-txn-matview-wire-public");
    let guard = temp_db::CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    let full = engine::policy::PolicyContext::with_visibilities(
        "tenant-a",
        [
            engine::storage::Visibility::Public,
            engine::storage::Visibility::Private,
        ],
    )
    .expect("valid tenant");
    let public = engine::policy::PolicyContext::new("tenant-a").expect("valid tenant");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider))
        .with_materialization_contexts(vec![full, public]);
    (Arc::new(core), guard)
}

/// Public のみの tenant-a の文脈から `mv` を読めるか（`Ok` なら読めた。`Err` は wire_code）。
fn read_mv_as_public(core: &EngineCore) -> Result<(), &'static str> {
    let public = engine::policy::PolicyContext::new("tenant-a").expect("valid tenant");
    let mut session = engine::sql::mode::SessionState::default();
    core.execute_sql_in_session(&public, &mut session, "SELECT body FROM mv")
        .map(|_| ())
        .map_err(|e| e.wire_code())
}

/// 積まれた実体化ジョブを `Idle` まで流しきる（常駐スレッドの無い構成のため、テストが同期サイクルを回す）。
fn drain_jobs(core: &EngineCore) {
    for _ in 0..10_000 {
        match core.run_materialization_cycle(std::time::Duration::ZERO) {
            engine::core::MaterializationCycle::Idle => return,
            engine::core::MaterializationCycle::Worked => {}
            engine::core::MaterializationCycle::Deferred => {
                std::thread::sleep(std::time::Duration::from_millis(5))
            }
        }
    }
    panic!("materialization jobs did not drain");
}

/// 明示 Tx: COMMIT で確定し、他文脈の実体は COMMIT 後のジョブが書く（実行者の応答は `SELECT 1`）。ROLLBACK では
/// 何も残らずジョブも起きない（Issue #3945）。
#[test]
fn explicit_transaction_wakes_the_job_only_after_commit() {
    let (core, _guard) = new_core_with_public_context();
    let mut stream = connect(Arc::clone(&core));
    seed(&mut stream);
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(
        &mut stream,
        "CREATE MATERIALIZED VIEW mv AS SELECT body FROM t;",
        "SELECT 1",
        b'T',
    );
    expect_tag(&mut stream, "ROLLBACK;", "ROLLBACK", b'I');
    drain_jobs(&core);
    expect_error(&mut stream, "SELECT body FROM mv LIMIT 1;", "42P01", b'I');
    assert_eq!(read_mv_as_public(&core), Err("42P01"));

    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(
        &mut stream,
        "CREATE MATERIALIZED VIEW mv AS SELECT body FROM t;",
        "SELECT 1",
        b'T',
    );
    expect_tag(&mut stream, "COMMIT;", "COMMIT", b'I');
    assert_eq!(count_rows(&mut stream, "mv"), 1);
    assert_eq!(read_mv_as_public(&core), Err("55000"));
    drain_jobs(&core);
    assert_eq!(read_mv_as_public(&core), Ok(()));
}

/// 暗黙 Tx: 成功したメッセージの COMMIT の後にだけ他文脈のジョブが起き、後続の文の失敗でメッセージ全体が
/// ロールバックされたときは何も残らず、ジョブも起きない（Issue #3945）。
#[test]
fn implicit_transaction_wakes_the_job_only_after_commit() {
    let (core, _guard) = new_core_with_public_context();
    let mut stream = connect(Arc::clone(&core));
    seed(&mut stream);
    send_simple_query(
        &mut stream,
        "INSERT INTO t (id, body) VALUES (3, 'c') USING OPERATION_ID 'mv-imp-job-1'; \
         CREATE MATERIALIZED VIEW mv AS SELECT body FROM t; \
         SELECT body FROM no_such_table LIMIT 1",
    );
    assert_eq!(read_command_complete(&mut stream), "INSERT 0 1");
    assert_eq!(read_command_complete(&mut stream), "SELECT 2");
    expect_error_response_with_sqlstate(&mut stream, "42P01");
    assert_eq!(read_ready_for_query_status(&mut stream), b'I');
    drain_jobs(&core);
    expect_error(&mut stream, "SELECT body FROM mv LIMIT 1;", "42P01", b'I');
    assert_eq!(read_mv_as_public(&core), Err("42P01"));

    send_simple_query(
        &mut stream,
        "INSERT INTO t (id, body) VALUES (4, 'd') USING OPERATION_ID 'mv-imp-job-2'; \
         CREATE MATERIALIZED VIEW mv AS SELECT body FROM t",
    );
    assert_eq!(read_command_complete(&mut stream), "INSERT 0 1");
    assert_eq!(read_command_complete(&mut stream), "SELECT 2");
    assert_eq!(read_ready_for_query_status(&mut stream), b'I');
    assert_eq!(read_mv_as_public(&core), Err("55000"));
    drain_jobs(&core);
    assert_eq!(read_mv_as_public(&core), Ok(()));
}
