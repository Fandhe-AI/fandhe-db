//! 明示・暗黙トランザクション内の表・索引の DDL（SQL-80・SQL-31・WIRE-16 のポインタ、Issue #3313。
//! 設計記録: `docs/design/explicit-transaction.md`「明示トランザクション内の DDL の方式」・
//! `docs/design/wire-multi-statement.md`）を、生バイトの wire クライアント越しに検証する結合テスト。
//!
//! psql の `-f`（マイグレーション道具の通常形）は文末に `;` を付けて 1 メッセージに 1 文ずつ送る。
//! `BEGIN; CREATE TABLE ...; CREATE INDEX ...; INSERT ...; COMMIT;` が通り、COMMIT で原子的に確定し、
//! ROLLBACK・失敗では表も索引も残らないことを固定する。複数文メッセージの暗黙トランザクションでも
//! 同じ DDL が受理され、後続の文の失敗でメッセージ全体（表を含む）がロールバックされる。
//! DDL 後に実行できる文は暫定の許可リストに限る。拡張クエリ（Parse／Bind／Execute）で送る DDL 後の文は
//! Issue #3551 で受理した（簡易クエリと同じ範囲）。`sql31_trailing_semicolon.rs` と同じ流儀。

use crate::common;
use crate::temp_db;

use std::sync::Arc;

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::storage::Storage;

use common::*;

fn new_core() -> (Arc<EngineCore>, temp_db::CleanupGuard) {
    let path = temp_db::unique_db_path("sql80-txn-table-ddl-wire");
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

/// 1 文を送り、`ErrorResponse` の SQLSTATE と `ReadyForQuery` の状態バイトを返す。
fn expect_error(stream: &mut std::net::TcpStream, sql: &str, sqlstate: &str, status: u8) {
    send_simple_query(stream, sql);
    expect_error_response_with_sqlstate(stream, sqlstate);
    assert_eq!(read_ready_for_query_status(stream), status, "{sql}");
}

/// `SELECT id FROM <table>` の行数（表が無ければ `Err(SQLSTATE を含まない形)` ではなく panic するため、
/// 存在する表だけに使う）。
fn count_rows(stream: &mut std::net::TcpStream, table: &str) -> usize {
    send_simple_query(
        stream,
        &format!("SELECT id FROM {table} ORDER BY id LIMIT 10"),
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

const CREATE_T: &str = "CREATE TABLE t (id BIGINT PRIMARY KEY, body TEXT);";

#[test]
fn psql_style_migration_commits_atomically() {
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut stream, CREATE_T, "CREATE TABLE", b'T');
    expect_tag(
        &mut stream,
        "CREATE INDEX t_body ON t (body);",
        "CREATE INDEX",
        b'T',
    );
    expect_tag(
        &mut stream,
        "INSERT INTO t (id, body) VALUES (1, 'a') USING OPERATION_ID 'mig-1';",
        "INSERT 0 1",
        b'T',
    );
    // 同じ Tx で作った表の読み取り。
    assert_eq!(count_rows(&mut stream, "t"), 1);
    expect_tag(&mut stream, "COMMIT;", "COMMIT", b'I');
    assert_eq!(count_rows(&mut stream, "t"), 1);
}

#[test]
fn psql_style_migration_rolls_back_without_residue() {
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut stream, CREATE_T, "CREATE TABLE", b'T');
    expect_tag(
        &mut stream,
        "CREATE UNIQUE INDEX t_body_u ON t (body);",
        "CREATE INDEX",
        b'T',
    );
    expect_tag(&mut stream, "ROLLBACK;", "ROLLBACK", b'I');
    expect_error(&mut stream, "SELECT id FROM t LIMIT 1;", "42P01", b'I');
    // 同名の再作成が通る（カタログ・索引に残骸が無い）。
    expect_tag(&mut stream, CREATE_T, "CREATE TABLE", b'I');
}

#[test]
fn failed_ddl_in_a_transaction_needs_rollback_and_leaves_nothing() {
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut stream, CREATE_T, "CREATE TABLE", b'T');
    // 同名の再作成は `42P07`。Tx は失敗状態（`'E'`）で、COMMIT は確定せず `ROLLBACK` になる。
    expect_error(&mut stream, CREATE_T, "42P07", b'E');
    expect_error(
        &mut stream,
        "INSERT INTO t (id, body) VALUES (1, 'a') USING OPERATION_ID 'f-1';",
        "25P02",
        b'E',
    );
    expect_tag(&mut stream, "ROLLBACK;", "ROLLBACK", b'I');
    expect_error(&mut stream, "SELECT id FROM t LIMIT 1;", "42P01", b'I');
}

#[test]
fn implicit_transaction_message_with_ddl_commits_as_a_whole() {
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    send_simple_query(
        &mut stream,
        "CREATE TABLE a (id BIGINT PRIMARY KEY, body TEXT); \
         INSERT INTO a (id, body) VALUES (1, 'x') USING OPERATION_ID 'imp-1'",
    );
    assert_eq!(read_command_complete(&mut stream), "CREATE TABLE");
    assert_eq!(read_command_complete(&mut stream), "INSERT 0 1");
    assert_eq!(read_ready_for_query_status(&mut stream), b'I');
    assert_eq!(count_rows(&mut stream, "a"), 1);
}

#[test]
fn implicit_transaction_message_rolls_back_the_table_when_a_later_statement_fails() {
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    send_simple_query(
        &mut stream,
        "CREATE TABLE a (id BIGINT PRIMARY KEY, body TEXT); \
         INSERT INTO a (id, body) VALUES (1, 'x') USING OPERATION_ID 'imp-2'; \
         INSERT INTO no_such_table (id) VALUES (1) USING OPERATION_ID 'imp-3'",
    );
    assert_eq!(read_command_complete(&mut stream), "CREATE TABLE");
    assert_eq!(read_command_complete(&mut stream), "INSERT 0 1");
    expect_error_response_with_sqlstate(&mut stream, "42P01");
    assert_eq!(read_ready_for_query_status(&mut stream), b'I');
    // 表ごとロールバックされている。
    expect_error(&mut stream, "SELECT id FROM a LIMIT 1;", "42P01", b'I');
}

/// `SELECT id FROM <table>` の先頭行の `id` 文字列（行が 1 件の表だけに使う）。
fn single_id(stream: &mut std::net::TcpStream, table: &str) -> String {
    send_simple_query(stream, &format!("SELECT id FROM {table} LIMIT 10"));
    let _ = read_row_description(stream);
    let row = read_data_row(stream);
    assert_eq!(read_command_complete(stream), "SELECT 1");
    assert_eq!(read_ready_for_query_status(stream), b'I');
    row.into_iter().next().flatten().expect("id cell")
}

#[test]
fn implicit_transaction_message_with_serial_table_commits_and_numbers_rows() {
    // Issue #3553: 暗黙 Tx の同一メッセージ内で SERIAL 列の表を作り、id 省略の INSERT が採番され、確定する。
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    send_simple_query(
        &mut stream,
        "CREATE TABLE a (id BIGSERIAL PRIMARY KEY, body TEXT); \
         INSERT INTO a (body) VALUES ('x') USING OPERATION_ID 'imp-s1'",
    );
    assert_eq!(read_command_complete(&mut stream), "CREATE TABLE");
    assert_eq!(read_command_complete(&mut stream), "INSERT 0 1");
    assert_eq!(read_ready_for_query_status(&mut stream), b'I');
    assert_eq!(single_id(&mut stream, "a"), "1");
    // 暗黙 SEQUENCE も表と一緒に確定している（表が所有しているため単独の DROP は依存で `2BP01`）。
    expect_error(&mut stream, "DROP SEQUENCE a_id_seq;", "2BP01", b'I');
}

#[test]
fn implicit_transaction_message_rolls_back_serial_table_and_sequence_when_a_later_statement_fails()
{
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    send_simple_query(
        &mut stream,
        "CREATE TABLE a (id BIGSERIAL PRIMARY KEY, body TEXT); \
         INSERT INTO a (body) VALUES ('x') USING OPERATION_ID 'imp-s2'; \
         INSERT INTO no_such_table (id) VALUES (1) USING OPERATION_ID 'imp-s3'",
    );
    assert_eq!(read_command_complete(&mut stream), "CREATE TABLE");
    assert_eq!(read_command_complete(&mut stream), "INSERT 0 1");
    expect_error_response_with_sqlstate(&mut stream, "42P01");
    assert_eq!(read_ready_for_query_status(&mut stream), b'I');
    // 表も暗黙 SEQUENCE も残らない。
    expect_error(&mut stream, "SELECT id FROM a LIMIT 1;", "42P01", b'I');
    expect_error(&mut stream, "DROP SEQUENCE a_id_seq;", "42P01", b'I');
}

#[test]
fn psql_style_backfill_update_delete_truncate_commit_and_rollback() {
    // Issue #3546（SQL-80）: DDL 済みの Tx の UPDATE・DELETE・TRUNCATE を文末 `;` の単独送信で受理する。
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut stream, CREATE_T, "CREATE TABLE", b'T');
    for i in 1..=3 {
        expect_tag(
            &mut stream,
            &format!("INSERT INTO t (id, body) VALUES ({i}, 'a') USING OPERATION_ID 'bf-{i}';"),
            "INSERT 0 1",
            b'T',
        );
    }
    expect_tag(
        &mut stream,
        "ALTER TABLE t ADD COLUMN note TEXT;",
        "ALTER TABLE",
        b'T',
    );
    expect_tag(
        &mut stream,
        "UPDATE t SET note = 'n' WHERE id > 0 USING OPERATION_ID 'bf-u';",
        "UPDATE 3",
        b'T',
    );
    expect_tag(
        &mut stream,
        "DELETE FROM t WHERE id = 1 USING OPERATION_ID 'bf-d';",
        "DELETE 1",
        b'T',
    );
    // ROLLBACK で表ごと全てが戻る。
    expect_tag(&mut stream, "ROLLBACK;", "ROLLBACK", b'I');
    expect_error(&mut stream, "SELECT id FROM t LIMIT 1;", "42P01", b'I');

    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut stream, CREATE_T, "CREATE TABLE", b'T');
    expect_tag(
        &mut stream,
        "INSERT INTO t (id, body) VALUES (1, 'a') USING OPERATION_ID 'bf2-1';",
        "INSERT 0 1",
        b'T',
    );
    expect_tag(
        &mut stream,
        "ALTER TABLE t ADD COLUMN note TEXT;",
        "ALTER TABLE",
        b'T',
    );
    expect_tag(
        &mut stream,
        "UPDATE t SET note = 'n' WHERE id = 1 USING OPERATION_ID 'bf2-u';",
        "UPDATE 1",
        b'T',
    );
    expect_tag(&mut stream, "COMMIT;", "COMMIT", b'I');
    assert_eq!(count_rows(&mut stream, "t"), 1);

    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(
        &mut stream,
        "ALTER TABLE t ADD COLUMN extra TEXT;",
        "ALTER TABLE",
        b'T',
    );
    expect_tag(&mut stream, "TRUNCATE t;", "TRUNCATE TABLE", b'T');
    expect_tag(&mut stream, "COMMIT;", "COMMIT", b'I');
    assert_eq!(count_rows(&mut stream, "t"), 0);
}

#[test]
fn psql_style_insert_select_and_on_conflict_on_constraint_after_ddl() {
    // Issue #3548（SQL-80）: DDL 済みの Tx の `INSERT ... SELECT`・`ON CONFLICT ON CONSTRAINT` を、文末 `;` の
    // 単独送信で受理する。コマンドタグ・SQLSTATE・Tx の状態は DDL を積んでいない Tx と同じ。
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut stream, CREATE_T, "CREATE TABLE", b'T');
    expect_tag(
        &mut stream,
        "CREATE TABLE u (id BIGINT PRIMARY KEY, body TEXT);",
        "CREATE TABLE",
        b'T',
    );
    expect_tag(
        &mut stream,
        "ALTER TABLE t ADD COLUMN note TEXT;",
        "ALTER TABLE",
        b'T',
    );
    expect_tag(
        &mut stream,
        "CREATE UNIQUE INDEX u_body ON u (body);",
        "CREATE INDEX",
        b'T',
    );
    for i in 1..=2 {
        expect_tag(
            &mut stream,
            &format!("INSERT INTO t (id, body) VALUES ({i}, 'b{i}') USING OPERATION_ID 'is-{i}';"),
            "INSERT 0 1",
            b'T',
        );
    }
    expect_tag(
        &mut stream,
        "INSERT INTO u (id, body) SELECT id, body FROM t;",
        "INSERT 0 2",
        b'T',
    );
    // 制約名（PK）への `ON CONFLICT ON CONSTRAINT` は受理し、衝突は何もしない。
    expect_tag(
        &mut stream,
        "INSERT INTO u (id, body) SELECT id, body FROM t ON CONFLICT ON CONSTRAINT u_pkey DO NOTHING;",
        "INSERT 0 0",
        b'T',
    );
    assert_eq!(count_rows(&mut stream, "u"), 2);
    // `CREATE UNIQUE INDEX` 由来の名前は制約ではない（`42704`。Tx は失敗状態）。
    expect_error(
        &mut stream,
        "INSERT INTO u (id, body) VALUES (9, 'z') ON CONFLICT ON CONSTRAINT u_body DO NOTHING;",
        "42704",
        b'E',
    );
    expect_tag(&mut stream, "ROLLBACK;", "ROLLBACK", b'I');
    expect_error(&mut stream, "SELECT id FROM u LIMIT 1;", "42P01", b'I');

    // COMMIT した場合は確定した行が見える。
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut stream, CREATE_T, "CREATE TABLE", b'T');
    expect_tag(
        &mut stream,
        "CREATE TABLE u (id BIGINT PRIMARY KEY, body TEXT);",
        "CREATE TABLE",
        b'T',
    );
    expect_tag(
        &mut stream,
        "INSERT INTO t (id, body) VALUES (1, 'a') USING OPERATION_ID 'is2-1';",
        "INSERT 0 1",
        b'T',
    );
    expect_tag(
        &mut stream,
        "INSERT INTO u (id, body) SELECT id, body FROM t;",
        "INSERT 0 1",
        b'T',
    );
    expect_tag(&mut stream, "COMMIT;", "COMMIT", b'I');
    assert_eq!(count_rows(&mut stream, "u"), 1);
}

#[test]
fn implicit_transaction_message_with_insert_select_commits_and_rolls_back_as_a_whole() {
    // Issue #3548: 1 メッセージ内の `CREATE TABLE; INSERT ... SELECT` はコマンドタグの並びどおりに応答し、
    // 後続の文の失敗でメッセージ全体（表を含む）がロールバックされる。
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    send_simple_query(
        &mut stream,
        "CREATE TABLE a (id BIGINT PRIMARY KEY, body TEXT); \
         INSERT INTO a (id, body) VALUES (1, 'x') USING OPERATION_ID 'sel-1'; \
         CREATE TABLE b (id BIGINT PRIMARY KEY, body TEXT); \
         INSERT INTO b (id, body) SELECT id, body FROM a",
    );
    assert_eq!(read_command_complete(&mut stream), "CREATE TABLE");
    assert_eq!(read_command_complete(&mut stream), "INSERT 0 1");
    assert_eq!(read_command_complete(&mut stream), "CREATE TABLE");
    assert_eq!(read_command_complete(&mut stream), "INSERT 0 1");
    assert_eq!(read_ready_for_query_status(&mut stream), b'I');
    assert_eq!(count_rows(&mut stream, "b"), 1);

    send_simple_query(
        &mut stream,
        "CREATE TABLE c (id BIGINT PRIMARY KEY, body TEXT); \
         INSERT INTO c (id, body) SELECT id, body FROM a; \
         INSERT INTO no_such_table (id) VALUES (1) USING OPERATION_ID 'sel-2'",
    );
    assert_eq!(read_command_complete(&mut stream), "CREATE TABLE");
    assert_eq!(read_command_complete(&mut stream), "INSERT 0 1");
    expect_error_response_with_sqlstate(&mut stream, "42P01");
    assert_eq!(read_ready_for_query_status(&mut stream), b'I');
    // 表ごとロールバックされている。
    expect_error(&mut stream, "SELECT id FROM c LIMIT 1;", "42P01", b'I');
}

#[test]
fn psql_style_drop_table_then_other_table_reads_and_writes_commit_and_roll_back() {
    // Issue #3549（SQL-80）: DROP TABLE の後、残っている表への読み取り・DML を文末 `;` の単独送信で受理する。
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    for sql in [
        "CREATE TABLE a (id BIGINT PRIMARY KEY, body TEXT);",
        "CREATE TABLE b (id BIGINT PRIMARY KEY, body TEXT);",
        "INSERT INTO b (id, body) VALUES (1, 'x') USING OPERATION_ID 'dr-seed';",
    ] {
        send_simple_query(&mut stream, sql);
        let _ = read_command_complete(&mut stream);
        assert_eq!(read_ready_for_query_status(&mut stream), b'I', "{sql}");
    }
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut stream, "DROP TABLE a;", "DROP TABLE", b'T');
    assert_eq!(count_rows(&mut stream, "b"), 1);
    expect_tag(
        &mut stream,
        "INSERT INTO b (id, body) VALUES (2, 'y') USING OPERATION_ID 'dr-2';",
        "INSERT 0 1",
        b'T',
    );
    expect_tag(
        &mut stream,
        "UPDATE b SET body = 'z' WHERE id = 2 USING OPERATION_ID 'dr-u';",
        "UPDATE 1",
        b'T',
    );
    assert_eq!(count_rows(&mut stream, "b"), 2);
    expect_tag(&mut stream, "ROLLBACK;", "ROLLBACK", b'I');
    // ROLLBACK で a が戻り、b は元のまま。
    assert_eq!(count_rows(&mut stream, "a"), 0);
    assert_eq!(count_rows(&mut stream, "b"), 1);

    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut stream, "DROP TABLE a;", "DROP TABLE", b'T');
    expect_tag(
        &mut stream,
        "INSERT INTO b (id, body) VALUES (2, 'y') USING OPERATION_ID 'dr-3';",
        "INSERT 0 1",
        b'T',
    );
    expect_tag(&mut stream, "COMMIT;", "COMMIT", b'I');
    expect_error(&mut stream, "SELECT id FROM a LIMIT 1;", "42P01", b'I');
    assert_eq!(count_rows(&mut stream, "b"), 2);
}

#[test]
fn implicit_transaction_message_with_drop_table_then_other_table_commits_as_a_whole() {
    // Issue #3549: 複数文メッセージ（暗黙 Tx）でも DROP の後の他の表への DML が全体で確定し、後の文の失敗で全体が戻る。
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    for sql in [
        "CREATE TABLE a (id BIGINT PRIMARY KEY, body TEXT);",
        "CREATE TABLE b (id BIGINT PRIMARY KEY, body TEXT);",
    ] {
        send_simple_query(&mut stream, sql);
        let _ = read_command_complete(&mut stream);
        assert_eq!(read_ready_for_query_status(&mut stream), b'I', "{sql}");
    }
    send_simple_query(
        &mut stream,
        "DROP TABLE a; INSERT INTO b (id, body) VALUES (1, 'x') USING OPERATION_ID 'im-1'; \
         INSERT INTO no_such_table (id) VALUES (1) USING OPERATION_ID 'im-2'",
    );
    assert_eq!(read_command_complete(&mut stream), "DROP TABLE");
    assert_eq!(read_command_complete(&mut stream), "INSERT 0 1");
    expect_error_response_with_sqlstate(&mut stream, "42P01");
    assert_eq!(read_ready_for_query_status(&mut stream), b'I');
    assert_eq!(count_rows(&mut stream, "a"), 0);
    assert_eq!(count_rows(&mut stream, "b"), 0);
    send_simple_query(
        &mut stream,
        "DROP TABLE a; INSERT INTO b (id, body) VALUES (1, 'x') USING OPERATION_ID 'im-3'",
    );
    assert_eq!(read_command_complete(&mut stream), "DROP TABLE");
    assert_eq!(read_command_complete(&mut stream), "INSERT 0 1");
    assert_eq!(read_ready_for_query_status(&mut stream), b'I');
    expect_error(&mut stream, "SELECT id FROM a LIMIT 1;", "42P01", b'I');
    assert_eq!(count_rows(&mut stream, "b"), 1);
}

#[test]
fn psql_style_scan_ddl_on_a_populated_table_commits() {
    // Issue #3314: 行のある表への一意索引・SET NOT NULL（既存行の走査を伴う DDL）が、Tx の期限の確認点つきで
    // 文末 `;` の単独送信でも通り、COMMIT で確定する。
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut stream, CREATE_T, "CREATE TABLE", b'T');
    expect_tag(
        &mut stream,
        "INSERT INTO t (id, body) VALUES (1, 'a') USING OPERATION_ID 'scan-1';",
        "INSERT 0 1",
        b'T',
    );
    expect_tag(
        &mut stream,
        "CREATE UNIQUE INDEX t_body_u ON t (body);",
        "CREATE INDEX",
        b'T',
    );
    expect_tag(
        &mut stream,
        "ALTER TABLE t ALTER COLUMN body SET NOT NULL;",
        "ALTER TABLE",
        b'T',
    );
    expect_tag(&mut stream, "COMMIT;", "COMMIT", b'I');
    expect_error(
        &mut stream,
        "INSERT INTO t (id, body) VALUES (2, 'a') USING OPERATION_ID 'scan-2';",
        "23505",
        b'I',
    );
}

#[test]
fn partitioned_dml_after_ddl_is_25001_and_leaves_nothing() {
    // Issue #3314: Tx 内で禁じる分割実行は DDL 後でも `25001`（`0A000` ではない）。Tx は失敗状態で、
    // ROLLBACK 後に表は残らない。
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut stream, CREATE_T, "CREATE TABLE", b'T');
    expect_error(
        &mut stream,
        "DELETE FROM t WHERE id > 0 USING OPERATION_ID 'p-1' PARTITIONED;",
        "25001",
        b'E',
    );
    expect_tag(&mut stream, "ROLLBACK;", "ROLLBACK", b'I');
    expect_error(&mut stream, "SELECT id FROM t LIMIT 1;", "42P01", b'I');
}

#[test]
fn partitioned_dml_in_a_ddl_message_is_rejected_before_any_statement_runs() {
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    send_simple_query(
        &mut stream,
        "CREATE TABLE a (id BIGINT PRIMARY KEY, body TEXT); \
         DELETE FROM a WHERE id > 0 USING OPERATION_ID 'p-2' PARTITIONED",
    );
    expect_error_response_with_sqlstate(&mut stream, "25001");
    assert_eq!(read_ready_for_query_status(&mut stream), b'I');
    expect_error(&mut stream, "SELECT id FROM a LIMIT 1;", "42P01", b'I');
}

#[test]
fn statement_limit_applies_to_ddl_in_explicit_and_implicit_transactions() {
    use engine::sql::transaction::TransactionLimits;
    let path = temp_db::unique_db_path("sql80-txn-ddl-limit-wire");
    let _guard = temp_db::CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    let core = Arc::new(
        EngineCore::from_storage(storage, Box::new(CpuScalarProvider)).with_transaction_limits(
            TransactionLimits {
                max_duration: std::time::Duration::from_secs(20),
                max_statements: 2,
            },
        ),
    );
    let mut stream = connect(core);
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut stream, CREATE_T, "CREATE TABLE", b'T');
    expect_tag(
        &mut stream,
        "CREATE INDEX t_body ON t (body);",
        "CREATE INDEX",
        b'T',
    );
    expect_error(&mut stream, "DROP INDEX t_body;", "54000", b'E');
    expect_tag(&mut stream, "ROLLBACK;", "ROLLBACK", b'I');
    expect_error(&mut stream, "SELECT id FROM t LIMIT 1;", "42P01", b'I');
    // 暗黙 Tx（複数文メッセージ）。超過したメッセージ全体が残らない。
    send_simple_query(
        &mut stream,
        "CREATE TABLE a (id BIGINT PRIMARY KEY); \
         CREATE INDEX a_id ON a (id); \
         DROP INDEX a_id",
    );
    let _ = read_command_complete(&mut stream);
    let _ = read_command_complete(&mut stream);
    expect_error_response_with_sqlstate(&mut stream, "54000");
    assert_eq!(read_ready_for_query_status(&mut stream), b'I');
    expect_error(&mut stream, "SELECT id FROM a LIMIT 1;", "42P01", b'I');
}

#[test]
fn psql_style_rollback_to_discards_only_the_ddl_after_the_savepoint() {
    // Issue #3317: 文末 `;` の `SAVEPOINT`・`ROLLBACK TO` が DDL の後でも通り、savepoint より前の DDL だけが残る。
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut stream, CREATE_T, "CREATE TABLE", b'T');
    expect_tag(&mut stream, "SAVEPOINT s;", "SAVEPOINT", b'T');
    expect_tag(
        &mut stream,
        "CREATE TABLE u (id BIGINT PRIMARY KEY, body TEXT);",
        "CREATE TABLE",
        b'T',
    );
    expect_tag(&mut stream, "ROLLBACK TO s;", "ROLLBACK", b'T');
    expect_tag(&mut stream, "COMMIT;", "COMMIT", b'I');
    assert_eq!(count_rows(&mut stream, "t"), 0);
    expect_error(&mut stream, "SELECT id FROM u LIMIT 1;", "42P01", b'I');
}

#[test]
fn psql_style_failed_ddl_recovers_with_rollback_to() {
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut stream, CREATE_T, "CREATE TABLE", b'T');
    expect_tag(&mut stream, "SAVEPOINT s;", "SAVEPOINT", b'T');
    expect_error(&mut stream, CREATE_T, "42P07", b'E');
    expect_tag(&mut stream, "ROLLBACK TO s;", "ROLLBACK", b'T');
    expect_tag(&mut stream, "COMMIT;", "COMMIT", b'I');
    assert_eq!(count_rows(&mut stream, "t"), 0);
}

#[test]
fn connection_drop_after_ddl_and_savepoint_leaves_nothing_and_frees_the_writer() {
    let (core, _guard) = new_core();
    let mut first = connect(Arc::clone(&core));
    expect_tag(&mut first, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut first, CREATE_T, "CREATE TABLE", b'T');
    expect_tag(&mut first, "SAVEPOINT s;", "SAVEPOINT", b'T');
    expect_tag(
        &mut first,
        "CREATE TABLE u (id BIGINT PRIMARY KEY);",
        "CREATE TABLE",
        b'T',
    );
    // 接続断（ソケットを閉じる）。
    drop(first);
    let mut second = connect(core);
    // writer が解放され、表は残っていない（同名の再作成が通る。解放は非同期のため短く再試行する）。
    let mut created = false;
    for _ in 0..50 {
        send_simple_query(&mut second, CREATE_T);
        let (kind, _) = read_message(&mut second);
        let _ = read_ready_for_query_status(&mut second);
        if kind == b'C' {
            created = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert!(created, "writer was not released after the connection drop");
    expect_error(&mut second, "SELECT id FROM u LIMIT 1;", "42P01", b'I');
}
/// SQL-80・Issue #3316: 関数・ポリシー・行セキュリティ・ロールの DDL も、psql 形（末尾 `;` 付きを 1 文ずつ単独送信）の
/// 明示 Tx で通り、COMMIT で原子的に確定する。積んだ後の読み取りは write txn の判定で受理され（Issue #4345）、
/// `ROLLBACK` の後に何も残らない。
#[test]
fn psql_style_security_ddl_commits_and_guards_followers() {
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    expect_tag(&mut stream, CREATE_T, "CREATE TABLE", b'I');
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut stream, "CREATE ROLE reader;", "CREATE ROLE", b'T');
    expect_tag(
        &mut stream,
        "CREATE POLICY p ON t FOR SELECT USING (body = 'x');",
        "CREATE POLICY",
        b'T',
    );
    expect_tag(
        &mut stream,
        "ALTER TABLE t ENABLE ROW LEVEL SECURITY;",
        "ALTER TABLE",
        b'T',
    );
    // 積んだ後の読み取りは受理される（Tx は `T` のまま）。
    assert_eq!(count_rows(&mut stream, "t"), 0);
    expect_tag(&mut stream, "ROLLBACK;", "ROLLBACK", b'I');
    // ROLLBACK では何も残らない（同名の再作成が通る）。
    expect_tag(&mut stream, "CREATE ROLE reader;", "CREATE ROLE", b'I');
    expect_tag(&mut stream, "DROP ROLE reader;", "DROP ROLE", b'I');
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut stream, "CREATE ROLE reader;", "CREATE ROLE", b'T');
    expect_tag(
        &mut stream,
        "CREATE POLICY p ON t FOR SELECT USING (body = 'x');",
        "CREATE POLICY",
        b'T',
    );
    expect_tag(&mut stream, "COMMIT;", "COMMIT", b'I');
    // COMMIT で確定している（重複は `42710`）。
    expect_error(&mut stream, "CREATE ROLE reader;", "42710", b'I');
    expect_error(
        &mut stream,
        "CREATE POLICY p ON t FOR SELECT USING (body = 'x');",
        "42710",
        b'I',
    );
}

/// ソケット切断（Tx の drop）では、積んだロール・ポリシーの DDL は何も残らない。
#[test]
fn dropped_connection_discards_security_ddl() {
    let (core, _guard) = new_core();
    {
        let mut stream = connect(core.clone());
        expect_tag(&mut stream, CREATE_T, "CREATE TABLE", b'I');
        expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
        expect_tag(&mut stream, "CREATE ROLE ghost;", "CREATE ROLE", b'T');
        expect_tag(
            &mut stream,
            "CREATE POLICY p ON t FOR SELECT USING (body = 'x');",
            "CREATE POLICY",
            b'T',
        );
        // 切断（Tx は commit されずに drop される）。
    }
    let mut stream = connect(core);
    // writer の解放を待って、同名の作成が通る。
    expect_tag(&mut stream, "CREATE ROLE ghost;", "CREATE ROLE", b'I');
    expect_tag(
        &mut stream,
        "CREATE POLICY p ON t FOR SELECT USING (body = 'x');",
        "CREATE POLICY",
        b'I',
    );
}
// ---------------------------------------------------------------------------
// 拡張クエリ（Parse／Bind／Execute）の受理（Issue #3551。V7）
// ---------------------------------------------------------------------------

/// `$n` の text 値を持つ `Bind`（'B'）本体。結果 format は text のまま。
fn bind_with_params(portal: &str, statement: &str, values: &[&str]) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(portal.as_bytes());
    body.push(0);
    body.extend_from_slice(statement.as_bytes());
    body.push(0);
    body.extend_from_slice(&0i16.to_be_bytes());
    body.extend_from_slice(&(values.len() as i16).to_be_bytes());
    for v in values {
        body.extend_from_slice(&(v.len() as i32).to_be_bytes());
        body.extend_from_slice(v.as_bytes());
    }
    body.extend_from_slice(&0i16.to_be_bytes());
    body
}

fn send_sync(stream: &mut std::net::TcpStream) {
    send_length_prefixed_message(stream, b'S', b"");
}

/// Parse して `ParseComplete`（'1'）を確認する。
fn ext_parse(stream: &mut std::net::TcpStream, statement: &str, sql: &str) {
    send_length_prefixed_message(stream, b'P', &parse_body(statement, sql, 0));
    let (kind, body) = read_message(stream);
    assert_eq!(
        kind,
        b'1',
        "ParseComplete for {sql}: {}",
        String::from_utf8_lossy(&body)
    );
}

/// Bind して `BindComplete`（'2'）を確認する。
fn ext_bind(stream: &mut std::net::TcpStream, portal: &str, statement: &str, values: &[&str]) {
    send_length_prefixed_message(stream, b'B', &bind_with_params(portal, statement, values));
    let (kind, body) = read_message(stream);
    assert_eq!(
        kind,
        b'2',
        "BindComplete: {}",
        String::from_utf8_lossy(&body)
    );
}

/// Execute して、`DataRow` の数と `CommandComplete` のタグを返す。
fn ext_execute(stream: &mut std::net::TcpStream, portal: &str) -> (usize, String) {
    send_length_prefixed_message(stream, b'E', &execute_body(portal, 0));
    let mut rows = 0;
    loop {
        let (kind, body) = read_message(stream);
        match kind {
            b'D' => rows += 1,
            b'C' => {
                let tag = String::from_utf8_lossy(&body[..body.len() - 1]).into_owned();
                return (rows, tag);
            }
            other => panic!("unexpected message {}", other as char),
        }
    }
}

/// Parse → Bind → Execute → Sync を 1 文ぶん行い、`ReadyForQuery` の状態を確認する。
fn ext_run(
    stream: &mut std::net::TcpStream,
    sql: &str,
    values: &[&str],
    status: u8,
) -> (usize, String) {
    ext_parse(stream, "", sql);
    ext_bind(stream, "", "", values);
    let out = ext_execute(stream, "");
    send_sync(stream);
    assert_eq!(read_ready_for_query_status(stream), status, "{sql}");
    out
}

#[test]
fn extended_dml_and_select_after_create_table_commit() {
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut stream, CREATE_T, "CREATE TABLE", b'T');
    let (_, tag) = ext_run(
        &mut stream,
        "INSERT INTO t (id, body) VALUES ($1, $2) USING OPERATION_ID 'ext-1'",
        &["1", "a"],
        b'T',
    );
    assert_eq!(tag, "INSERT 0 1");
    let (rows, _) = ext_run(&mut stream, "SELECT id, body FROM t", &[], b'T');
    assert_eq!(rows, 1);
    expect_tag(&mut stream, "COMMIT;", "COMMIT", b'I');
    assert_eq!(count_rows(&mut stream, "t"), 1);
}

#[test]
fn extended_insert_after_add_column_rolls_back_without_residue() {
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    expect_tag(&mut stream, CREATE_T, "CREATE TABLE", b'I');
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(
        &mut stream,
        "ALTER TABLE t ADD COLUMN c TEXT;",
        "ALTER TABLE",
        b'T',
    );
    let (_, tag) = ext_run(
        &mut stream,
        "INSERT INTO t (id, body, c) VALUES ($1, $2, $3) USING OPERATION_ID 'ext-2'",
        &["1", "a", "x"],
        b'T',
    );
    assert_eq!(tag, "INSERT 0 1");
    expect_tag(&mut stream, "ROLLBACK;", "ROLLBACK", b'I');
    assert_eq!(count_rows(&mut stream, "t"), 0);
    expect_error(&mut stream, "SELECT c FROM t LIMIT 1;", "42703", b'I');
}

/// DDL の前に Parse した `SELECT *` は、同じ Tx の `ADD COLUMN` の後の Bind で `0A000`（結果の型が変わる）。
#[test]
// intentional: docs/design/explicit-transaction.md
fn extended_statement_parsed_before_ddl_is_rejected_at_bind() {
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    expect_tag(&mut stream, CREATE_T, "CREATE TABLE", b'I');
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    ext_parse(&mut stream, "star", "SELECT * FROM t");
    expect_tag(
        &mut stream,
        "ALTER TABLE t ADD COLUMN c TEXT;",
        "ALTER TABLE",
        b'T',
    );
    send_length_prefixed_message(&mut stream, b'B', &bind_with_params("", "star", &[]));
    expect_error_response_with_sqlstate(&mut stream, "0A000");
    send_sync(&mut stream);
    assert_eq!(read_ready_for_query_status(&mut stream), b'E');
    expect_tag(&mut stream, "ROLLBACK;", "ROLLBACK", b'I');
}

/// Describe(S) は同じ Tx で追加した列を含む `RowDescription` を返す。
#[test]
fn extended_describe_sees_columns_added_in_the_same_transaction() {
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    expect_tag(&mut stream, CREATE_T, "CREATE TABLE", b'I');
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(
        &mut stream,
        "ALTER TABLE t ADD COLUMN c TEXT;",
        "ALTER TABLE",
        b'T',
    );
    ext_parse(&mut stream, "star", "SELECT * FROM t");
    let mut describe = vec![b'S'];
    describe.extend_from_slice(b"star\0");
    send_length_prefixed_message(&mut stream, b'D', &describe);
    let (kind, _) = read_message(&mut stream);
    assert_eq!(kind, b't', "ParameterDescription");
    let columns = read_row_description(&mut stream);
    assert!(columns.iter().any(|c| c == "c"), "columns: {columns:?}");
    send_sync(&mut stream);
    assert_eq!(read_ready_for_query_status(&mut stream), b'T');
    expect_tag(&mut stream, "ROLLBACK;", "ROLLBACK", b'I');
}
/// 名前付きの `COMMIT`・`ROLLBACK` を DDL の前に Parse し、DDL の後に Bind・Execute しても通る
/// （Tx 制御は照合の対象外ではなく、再 Parse の後に同じ受理範囲で実行される）。
#[test]
fn extended_commit_and_rollback_parsed_before_ddl_still_work() {
    for commit in [true, false] {
        let (core, _guard) = new_core();
        let mut stream = connect(core);
        expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
        let control = if commit { "COMMIT" } else { "ROLLBACK" };
        ext_parse(&mut stream, "ctl", control);
        expect_tag(&mut stream, CREATE_T, "CREATE TABLE", b'T');
        ext_bind(&mut stream, "", "ctl", &[]);
        let (_, tag) = ext_execute(&mut stream, "");
        assert_eq!(tag, control);
        send_sync(&mut stream);
        assert_eq!(read_ready_for_query_status(&mut stream), b'I');
        if commit {
            assert_eq!(count_rows(&mut stream, "t"), 0);
        } else {
            expect_error(&mut stream, "SELECT id FROM t LIMIT 1;", "42P01", b'I');
        }
    }
}

/// Bind が `0A000` で失敗して Tx が `Failed` になっても、拡張クエリの `ROLLBACK` で回復できる。
#[test]
// intentional: docs/design/explicit-transaction.md
fn extended_rollback_recovers_a_failed_transaction_after_ddl() {
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    expect_tag(&mut stream, CREATE_T, "CREATE TABLE", b'I');
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    ext_parse(&mut stream, "star", "SELECT * FROM t");
    expect_tag(
        &mut stream,
        "ALTER TABLE t ADD COLUMN c TEXT;",
        "ALTER TABLE",
        b'T',
    );
    send_length_prefixed_message(&mut stream, b'B', &bind_with_params("", "star", &[]));
    expect_error_response_with_sqlstate(&mut stream, "0A000");
    send_sync(&mut stream);
    assert_eq!(read_ready_for_query_status(&mut stream), b'E');
    let (_, tag) = ext_run(&mut stream, "ROLLBACK", &[], b'I');
    assert_eq!(tag, "ROLLBACK");
    // DDL は残っていない。
    expect_error(&mut stream, "SELECT c FROM t LIMIT 1;", "42703", b'I');
}

/// 3 接続（別テナント）: 一方が DDL 済みの Tx で拡張クエリを実行しても、他方の行は数えられず、
/// COMMIT 前の表は他方から見えない。
#[test]
fn extended_path_after_ddl_does_not_cross_tenants() {
    let (core, _guard) = new_core();
    let users_path = write_user_store_file(&[
        ("alice", "tenant-a", "correct-horse"),
        ("bob", "tenant-b", "battery-staple"),
    ]);
    let addr = spawn_server_with_engine_ddl_users(&users_path, core, &["alice", "bob"]);
    let mut a = authenticate_to_ready_for_query(addr, "alice", "correct-horse");
    let mut b = authenticate_to_ready_for_query(addr, "bob", "battery-staple");
    expect_tag(&mut a, CREATE_T, "CREATE TABLE", b'I');
    expect_tag(
        &mut a,
        "INSERT INTO t (id, body) VALUES (1, 'a') USING OPERATION_ID 'x-a-1';",
        "INSERT 0 1",
        b'I',
    );
    expect_tag(
        &mut b,
        "INSERT INTO t (id, body) VALUES (2, 'b') USING OPERATION_ID 'x-b-1';",
        "INSERT 0 1",
        b'I',
    );
    expect_tag(&mut a, "BEGIN;", "BEGIN", b'T');
    expect_tag(
        &mut a,
        "ALTER TABLE t ADD COLUMN c TEXT;",
        "ALTER TABLE",
        b'T',
    );
    // alice の拡張クエリは alice の行だけを数える。
    let (rows, _) = ext_run(&mut a, "SELECT id FROM t", &[], b'T');
    assert_eq!(rows, 1);
    expect_tag(&mut a, CREATE_U, "CREATE TABLE", b'T');
    // COMMIT 前の表は bob から存在も見えない。
    expect_error(&mut b, "SELECT id FROM u LIMIT 1;", "42P01", b'I');
    // bob の行は alice の DELETE の影響を受けない。
    let (_, tag) = ext_run(&mut a, "DELETE FROM t", &[], b'T');
    assert_eq!(tag, "DELETE 1");
    expect_tag(&mut a, "COMMIT;", "COMMIT", b'I');
    assert_eq!(count_rows(&mut b, "t"), 1);
    assert_eq!(count_rows(&mut a, "t"), 0);
}

const CREATE_U: &str = "CREATE TABLE u (id BIGINT PRIMARY KEY);";

/// SCHEMA 配下の表の `CREATE TABLE` を、psql 形（文末 `;`）の `BEGIN`／`COMMIT` と `ROLLBACK` で通す
/// （Issue #3607）。COMMIT で確定し、ROLLBACK では表が残らない。存在しない SCHEMA は `3F000` で Tx が失敗する。
#[test]
fn psql_style_create_table_inside_a_schema_commits_and_rolls_back() {
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    expect_tag(&mut stream, "CREATE SCHEMA s;", "CREATE SCHEMA", b'I');
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(
        &mut stream,
        "CREATE TABLE s.t (id BIGINT PRIMARY KEY, body TEXT);",
        "CREATE TABLE",
        b'T',
    );
    expect_tag(
        &mut stream,
        "INSERT INTO s.t (id, body) VALUES (1, 'x');",
        "INSERT 0 1",
        b'T',
    );
    expect_tag(&mut stream, "COMMIT;", "COMMIT", b'I');
    assert_eq!(count_rows(&mut stream, "s.t"), 1);

    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(
        &mut stream,
        "CREATE TABLE s.u (id BIGINT PRIMARY KEY);",
        "CREATE TABLE",
        b'T',
    );
    expect_tag(&mut stream, "ROLLBACK;", "ROLLBACK", b'I');
    expect_error(&mut stream, "SELECT id FROM s.u LIMIT 1;", "42P01", b'I');

    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_error(
        &mut stream,
        "CREATE TABLE nosuch.x (id BIGINT PRIMARY KEY);",
        "3F000",
        b'E',
    );
    expect_tag(&mut stream, "ROLLBACK;", "ROLLBACK", b'I');
}

/// 暗黙トランザクション（複数文メッセージ）でも SCHEMA 配下の表の作成と挿入が 1 つの単位で確定する。
#[test]
fn implicit_transaction_message_with_a_schema_table_commits_as_a_whole() {
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    expect_tag(&mut stream, "CREATE SCHEMA s;", "CREATE SCHEMA", b'I');
    send_simple_query(
        &mut stream,
        "CREATE TABLE s.a (id BIGINT PRIMARY KEY, body TEXT); \
         INSERT INTO s.a (id, body) VALUES (1, 'x') USING OPERATION_ID 'imp-schema-1'",
    );
    assert_eq!(read_command_complete(&mut stream), "CREATE TABLE");
    assert_eq!(read_command_complete(&mut stream), "INSERT 0 1");
    assert_eq!(read_ready_for_query_status(&mut stream), b'I');
    assert_eq!(count_rows(&mut stream, "s.a"), 1);
}
/// SCHEMA 配下の表への `CREATE [UNIQUE] INDEX`・`DROP INDEX` を、psql 形（文末 `;`）の `BEGIN`／`SAVEPOINT`／
/// `ROLLBACK TO`／`COMMIT` で通す（Issue #3725）。COMMIT で確定した一意索引は強制され、ROLLBACK した索引は残らない。
#[test]
fn psql_style_index_ddl_inside_a_schema_commits_and_rolls_back() {
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    expect_tag(&mut stream, "CREATE SCHEMA s;", "CREATE SCHEMA", b'I');
    expect_tag(
        &mut stream,
        "CREATE TABLE s.t (id BIGINT PRIMARY KEY, body TEXT);",
        "CREATE TABLE",
        b'I',
    );
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut stream, "SAVEPOINT a;", "SAVEPOINT", b'T');
    expect_tag(
        &mut stream,
        "CREATE INDEX tmp_i ON s.t (body);",
        "CREATE INDEX",
        b'T',
    );
    expect_tag(&mut stream, "ROLLBACK TO a;", "ROLLBACK", b'T');
    expect_tag(
        &mut stream,
        "CREATE UNIQUE INDEX u ON s.t (body);",
        "CREATE INDEX",
        b'T',
    );
    expect_tag(&mut stream, "COMMIT;", "COMMIT", b'I');
    expect_tag(
        &mut stream,
        "INSERT INTO s.t (id, body) VALUES (1, 'x');",
        "INSERT 0 1",
        b'I',
    );
    expect_error(
        &mut stream,
        "INSERT INTO s.t (id, body) VALUES (2, 'x');",
        "23505",
        b'I',
    );
    // ROLLBACK TO で消した名前は作り直せ、確定した一意索引の名前は衝突する。
    expect_tag(
        &mut stream,
        "CREATE INDEX tmp_i ON s.t (body);",
        "CREATE INDEX",
        b'I',
    );
    expect_error(&mut stream, "CREATE INDEX u ON s.t (body);", "42P07", b'I');

    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut stream, "DROP INDEX s.u;", "DROP INDEX", b'T');
    expect_tag(&mut stream, "ROLLBACK;", "ROLLBACK", b'I');
    expect_error(&mut stream, "CREATE INDEX u ON s.t (body);", "42P07", b'I');
}

/// SCHEMA 配下の ENUM 型の `CREATE TYPE` と、それを列型に使う `CREATE TABLE` を、psql 形（文末 `;`）の
/// `BEGIN`／`COMMIT` と `ROLLBACK` で通す（Issue #3609）。COMMIT で型も表も確定し、ROLLBACK では残らない。
#[test]
fn psql_style_create_type_and_table_with_it_inside_a_schema_commits_and_rolls_back() {
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    expect_tag(&mut stream, "CREATE SCHEMA s;", "CREATE SCHEMA", b'I');
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(
        &mut stream,
        "CREATE TYPE s.mood AS ENUM ('a', 'b');",
        "CREATE TYPE",
        b'T',
    );
    expect_tag(
        &mut stream,
        "CREATE TABLE s.t (id BIGINT PRIMARY KEY, m s.mood);",
        "CREATE TABLE",
        b'T',
    );
    expect_tag(
        &mut stream,
        "INSERT INTO s.t (id, m) VALUES (1, 'a');",
        "INSERT 0 1",
        b'T',
    );
    expect_tag(&mut stream, "COMMIT;", "COMMIT", b'I');
    assert_eq!(count_rows(&mut stream, "s.t"), 1);
    expect_error(
        &mut stream,
        "INSERT INTO s.t (id, m) VALUES (2, 'zzz');",
        "22P02",
        b'I',
    );

    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(
        &mut stream,
        "CREATE TYPE s.other AS ENUM ('x');",
        "CREATE TYPE",
        b'T',
    );
    expect_tag(
        &mut stream,
        "CREATE TABLE s.u (id BIGINT PRIMARY KEY, o s.other);",
        "CREATE TABLE",
        b'T',
    );
    expect_tag(&mut stream, "ROLLBACK;", "ROLLBACK", b'I');
    expect_error(&mut stream, "SELECT id FROM s.u LIMIT 1;", "42P01", b'I');
    expect_tag(
        &mut stream,
        "CREATE TYPE s.other AS ENUM ('x');",
        "CREATE TYPE",
        b'I',
    );
}

/// 暗黙トランザクション（複数文メッセージ）でも SCHEMA 配下の型・その型を使う表の作成・挿入が 1 つの単位で確定する。
#[test]
fn implicit_transaction_message_with_a_schema_enum_commits_as_a_whole() {
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    expect_tag(&mut stream, "CREATE SCHEMA s;", "CREATE SCHEMA", b'I');
    send_simple_query(
        &mut stream,
        "CREATE TYPE s.mood AS ENUM ('a', 'b'); \
         CREATE TABLE s.a (id BIGINT PRIMARY KEY, m s.mood); \
         INSERT INTO s.a (id, m) VALUES (1, 'a') USING OPERATION_ID 'imp-schema-enum-1'",
    );
    assert_eq!(read_command_complete(&mut stream), "CREATE TYPE");
    assert_eq!(read_command_complete(&mut stream), "CREATE TABLE");
    assert_eq!(read_command_complete(&mut stream), "INSERT 0 1");
    assert_eq!(read_ready_for_query_status(&mut stream), b'I');
    assert_eq!(count_rows(&mut stream, "s.a"), 1);
}

// ---------------------------------------------------------------------------
// SCHEMA 配下の `DROP TABLE`（Issue #3746。SQL-80・TABLE-27 のポインタ。設計記録:
// `docs/design/explicit-transaction.md`「#3746 の実装記録」）
// ---------------------------------------------------------------------------

/// SCHEMA `s`（表 `t` に 1 行）と public の `t`（1 行）を autocommit で用意する。
fn prepare_schema_and_public_t(stream: &mut std::net::TcpStream) {
    for (sql, tag) in [
        ("CREATE SCHEMA s;", "CREATE SCHEMA"),
        (
            "CREATE TABLE s.t (id BIGINT PRIMARY KEY, body TEXT);",
            "CREATE TABLE",
        ),
        (
            "INSERT INTO s.t (id, body) VALUES (1, 'a') USING OPERATION_ID 'sd-1';",
            "INSERT 0 1",
        ),
        (
            "CREATE TABLE public.t (id BIGINT PRIMARY KEY, body TEXT);",
            "CREATE TABLE",
        ),
        (
            "INSERT INTO public.t (id, body) VALUES (100, 'p') USING OPERATION_ID 'sd-2';",
            "INSERT 0 1",
        ),
    ] {
        expect_tag(stream, sql, tag, b'I');
    }
}

/// psql 形（簡易クエリ）: `search_path = s, public` で `s.t` を消した後は `s.t` が `42P01`（`E`）で、ROLLBACK で戻る。
/// COMMIT の後は `s.t` が無く、未修飾の `t` は public の表になる。
#[test]
fn psql_style_schema_drop_table_accepts_later_statements_and_commits_or_rolls_back() {
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    prepare_schema_and_public_t(&mut stream);

    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut stream, "SET search_path TO s, public;", "SET", b'T');
    expect_tag(&mut stream, "DROP TABLE t;", "DROP TABLE", b'T');
    send_simple_query(&mut stream, "SELECT id FROM s.t;");
    expect_error_response_with_sqlstate(&mut stream, "42P01");
    assert_eq!(read_ready_for_query_status(&mut stream), b'E');
    expect_tag(&mut stream, "ROLLBACK;", "ROLLBACK", b'I');
    assert_eq!(count_rows(&mut stream, "s.t"), 1);
    assert_eq!(count_rows(&mut stream, "public.t"), 1);

    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut stream, "DROP TABLE s.t;", "DROP TABLE", b'T');
    expect_tag(&mut stream, "COMMIT;", "COMMIT", b'I');
    expect_error(&mut stream, "SELECT id FROM s.t LIMIT 1;", "42P01", b'I');
    assert_eq!(count_rows(&mut stream, "public.t"), 1);
}

/// 暗黙 Tx（複数文メッセージ）: `DROP TABLE s.t` の後の消した名前の参照は `42P01` で全体が戻り、DROP だけのメッセージは確定する。
#[test]
fn implicit_transaction_message_with_schema_drop_table_commits_or_rolls_back_as_a_whole() {
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    prepare_schema_and_public_t(&mut stream);

    send_simple_query(
        &mut stream,
        "SET search_path TO s, public; DROP TABLE t; SELECT id FROM s.t",
    );
    assert_eq!(read_command_complete(&mut stream), "SET");
    assert_eq!(read_command_complete(&mut stream), "DROP TABLE");
    expect_error_response_with_sqlstate(&mut stream, "42P01");
    assert_eq!(read_ready_for_query_status(&mut stream), b'I');
    assert_eq!(count_rows(&mut stream, "s.t"), 1);

    send_simple_query(&mut stream, "DROP TABLE s.t; SELECT id FROM s.t");
    assert_eq!(read_command_complete(&mut stream), "DROP TABLE");
    expect_error_response_with_sqlstate(&mut stream, "42P01");
    assert_eq!(read_ready_for_query_status(&mut stream), b'I');
    assert_eq!(count_rows(&mut stream, "s.t"), 1);

    expect_tag(&mut stream, "DROP TABLE s.t;", "DROP TABLE", b'I');
    expect_error(&mut stream, "SELECT id FROM s.t LIMIT 1;", "42P01", b'I');
    assert_eq!(count_rows(&mut stream, "public.t"), 1);
}

/// 拡張クエリ: DROP の前に Parse した未修飾の `SELECT` は、DROP の後の Bind で解決し直して `public.t` を読む。
#[test]
fn extended_statement_parsed_before_schema_drop_is_resolved_again_after_it() {
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    prepare_schema_and_public_t(&mut stream);
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut stream, "SET search_path TO s, public;", "SET", b'T');
    ext_parse(&mut stream, "sel", "SELECT id FROM t");
    expect_tag(&mut stream, "DROP TABLE t;", "DROP TABLE", b'T');
    send_length_prefixed_message(&mut stream, b'B', &bind_with_params("", "sel", &[]));
    let (tag, _) = read_message(&mut stream);
    assert_eq!(tag, b'2', "BindComplete");
    send_length_prefixed_message(&mut stream, b'E', &execute_body("", 0));
    assert_eq!(read_data_row(&mut stream), vec![Some("100".to_string())]);
    assert_eq!(read_command_complete(&mut stream), "SELECT 1");
    send_sync(&mut stream);
    assert_eq!(read_ready_for_query_status(&mut stream), b'T');
    expect_tag(&mut stream, "ROLLBACK;", "ROLLBACK", b'I');
    assert_eq!(count_rows(&mut stream, "s.t"), 1);
    assert_eq!(count_rows(&mut stream, "public.t"), 1);
}
