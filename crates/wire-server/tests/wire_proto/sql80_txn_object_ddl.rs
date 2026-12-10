//! 明示・暗黙トランザクション内の VIEW・SEQUENCE・SCHEMA・ENUM 型の DDL（SQL-80・SQL-31・WIRE-16 の
//! ポインタ、Issue #3315。設計記録: `docs/design/explicit-transaction.md`「明示トランザクション内の DDL の
//! 方式」・`docs/design/wire-multi-statement.md`）を、生バイトの wire クライアント越しに検証する結合テスト。
//!
//! psql の `-f` と同じく文末に `;` を付けて 1 メッセージに 1 文ずつ送り、COMMIT で原子的に確定し、
//! ROLLBACK・接続断・後続の失敗では何も残らないことを固定する。`sql80_txn_table_ddl.rs` と同じ流儀。

use crate::common;
use crate::temp_db;

use std::sync::Arc;

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::storage::Storage;

use common::*;

fn new_core() -> (Arc<EngineCore>, temp_db::CleanupGuard) {
    let path = temp_db::unique_db_path("sql80-txn-object-ddl-wire");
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

#[test]
fn psql_style_object_ddl_commits_atomically() {
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut stream, "CREATE SEQUENCE q;", "CREATE SEQUENCE", b'T');
    expect_tag(
        &mut stream,
        "CREATE TYPE mood AS ENUM ('a', 'b');",
        "CREATE TYPE",
        b'T',
    );
    expect_tag(&mut stream, "CREATE SCHEMA app;", "CREATE SCHEMA", b'T');
    // SCHEMA の DDL の後は SCHEMA の DDL 以外を拒否する（暫定。受け皿は #3311）ため最後に置く。
    expect_tag(&mut stream, "COMMIT;", "COMMIT", b'I');
    // 確定後は重複作成が拒否される（別トランザクションから見える）。
    expect_error(&mut stream, "CREATE SCHEMA app;", "42P06", b'I');
    expect_error(&mut stream, "CREATE SEQUENCE q;", "42P07", b'I');
    expect_error(
        &mut stream,
        "CREATE TYPE mood AS ENUM ('x');",
        "42710",
        b'I',
    );
}

#[test]
fn psql_style_object_ddl_rolls_back_without_residue() {
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut stream, "CREATE SEQUENCE q;", "CREATE SEQUENCE", b'T');
    expect_tag(
        &mut stream,
        "CREATE TYPE mood AS ENUM ('a');",
        "CREATE TYPE",
        b'T',
    );
    expect_tag(&mut stream, "CREATE SCHEMA app;", "CREATE SCHEMA", b'T');
    expect_tag(&mut stream, "ROLLBACK;", "ROLLBACK", b'I');
    // 同名の再作成が通る（カタログに残骸が無い）。
    expect_tag(&mut stream, "CREATE SCHEMA app;", "CREATE SCHEMA", b'I');
    expect_tag(&mut stream, "CREATE SEQUENCE q;", "CREATE SEQUENCE", b'I');
    expect_tag(
        &mut stream,
        "CREATE TYPE mood AS ENUM ('a');",
        "CREATE TYPE",
        b'I',
    );
}

#[test]
fn disconnect_inside_an_object_ddl_transaction_leaves_nothing() {
    let (core, _guard) = new_core();
    {
        let mut stream = connect(Arc::clone(&core));
        expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
        expect_tag(&mut stream, "CREATE SEQUENCE q;", "CREATE SEQUENCE", b'T');
        expect_tag(&mut stream, "CREATE SCHEMA app;", "CREATE SCHEMA", b'T');
        // COMMIT せずに切断する。
    }
    let mut stream = connect(core);
    // writer の解放を待つため、短いリトライで再作成が通ることを確かめる。
    let mut created = false;
    for _ in 0..50 {
        send_simple_query(&mut stream, "CREATE SEQUENCE q;");
        let (kind, _) = read_message(&mut stream);
        let _ = read_ready_for_query_status_after(&mut stream, kind);
        if kind == b'C' {
            created = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert!(created, "the aborted transaction must leave nothing behind");
    expect_tag(&mut stream, "CREATE SCHEMA app;", "CREATE SCHEMA", b'I');
}

/// 直前のメッセージが `CommandComplete`（`C`）／`ErrorResponse`（`E`）のとき、続く `ReadyForQuery` まで読み捨てる。
fn read_ready_for_query_status_after(stream: &mut std::net::TcpStream, _kind: u8) -> u8 {
    read_ready_for_query_status(stream)
}

#[test]
fn implicit_transaction_with_object_ddl_commits_as_a_whole() {
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    send_simple_query(
        &mut stream,
        "CREATE SEQUENCE s1; CREATE TYPE mood AS ENUM ('a')",
    );
    assert_eq!(read_command_complete(&mut stream), "CREATE SEQUENCE");
    assert_eq!(read_command_complete(&mut stream), "CREATE TYPE");
    assert_eq!(read_ready_for_query_status(&mut stream), b'I');
    expect_error(&mut stream, "CREATE SEQUENCE s1;", "42P07", b'I');
    expect_error(
        &mut stream,
        "CREATE TYPE mood AS ENUM ('x');",
        "42710",
        b'I',
    );
}

#[test]
fn implicit_transaction_failure_rolls_back_the_object_ddl() {
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    // 後続の文が失敗する（存在しない SEQUENCE の削除）と、先行の DDL もロールバックされる。
    send_simple_query(&mut stream, "CREATE SEQUENCE s1; DROP SEQUENCE ghost");
    assert_eq!(read_command_complete(&mut stream), "CREATE SEQUENCE");
    expect_error_response_with_sqlstate(&mut stream, "42P01");
    assert_eq!(read_ready_for_query_status(&mut stream), b'I');
    expect_tag(&mut stream, "CREATE SEQUENCE s1;", "CREATE SEQUENCE", b'I');
}
/// Issue #3547: 同じ Tx で作った ENUM 型を `CREATE TABLE` の列型（スカラー・配列）に使える（psql 形）。
#[test]
fn psql_style_enum_type_is_usable_by_create_table_in_the_same_txn() {
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(
        &mut stream,
        "CREATE TYPE mood AS ENUM ('happy', 'sad', 'ok');",
        "CREATE TYPE",
        b'T',
    );
    expect_tag(
        &mut stream,
        "CREATE TABLE tm (id BIGINT PRIMARY KEY, m mood DEFAULT 'ok', ms mood[4]);",
        "CREATE TABLE",
        b'T',
    );
    expect_tag(
        &mut stream,
        "INSERT INTO tm (id, m, ms) VALUES (1, 'happy', '{sad,ok}') USING OPERATION_ID 'w3547-1';",
        "INSERT 0 1",
        b'T',
    );
    expect_tag(&mut stream, "COMMIT;", "COMMIT", b'I');
    // 確定後は型が依存列つきで残り、語彙外ラベルは拒否される。
    expect_error(&mut stream, "DROP TYPE mood;", "2BP01", b'I');
    expect_error(
        &mut stream,
        "INSERT INTO tm (id, m) VALUES (2, 'nope') USING OPERATION_ID 'w3547-2';",
        "22P02",
        b'I',
    );
}

/// Issue #3547: 暗黙 Tx（複数文メッセージ）でも同じ。全体が確定する。
#[test]
fn implicit_transaction_enum_type_is_usable_by_create_table() {
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    send_simple_query(
        &mut stream,
        "CREATE TYPE mood AS ENUM ('a', 'b'); \
         CREATE TABLE tm (id BIGINT PRIMARY KEY, m mood, ms mood[]); \
         INSERT INTO tm (id, m, ms) VALUES (1, 'a', '{b}') USING OPERATION_ID 'w3547-i1'",
    );
    assert_eq!(read_command_complete(&mut stream), "CREATE TYPE");
    assert_eq!(read_command_complete(&mut stream), "CREATE TABLE");
    assert_eq!(read_command_complete(&mut stream), "INSERT 0 1");
    assert_eq!(read_ready_for_query_status(&mut stream), b'I');
    expect_error(
        &mut stream,
        "CREATE TYPE mood AS ENUM ('x');",
        "42710",
        b'I',
    );
}

/// Issue #3547: 暗黙 Tx の後続の文が失敗すると、型も表も残らない。
#[test]
fn implicit_transaction_failure_leaves_neither_enum_type_nor_table() {
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    send_simple_query(
        &mut stream,
        "CREATE TYPE mood AS ENUM ('a'); \
         CREATE TABLE tm (id BIGINT PRIMARY KEY, m mood); \
         DROP SEQUENCE ghost",
    );
    assert_eq!(read_command_complete(&mut stream), "CREATE TYPE");
    assert_eq!(read_command_complete(&mut stream), "CREATE TABLE");
    expect_error_response_with_sqlstate(&mut stream, "42P01");
    assert_eq!(read_ready_for_query_status(&mut stream), b'I');
    expect_tag(
        &mut stream,
        "CREATE TYPE mood AS ENUM ('a');",
        "CREATE TYPE",
        b'I',
    );
    expect_tag(
        &mut stream,
        "CREATE TABLE tm (id BIGINT PRIMARY KEY, m mood);",
        "CREATE TABLE",
        b'I',
    );
}
/// Issue #3621: 同じ Tx で作った ENUM 型を `ALTER TABLE ... ADD COLUMN` の列型（スカラー・配列）に使える（psql 形）。
#[test]
fn psql_style_enum_type_is_usable_by_add_column_in_the_same_txn() {
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    expect_tag(
        &mut stream,
        "CREATE TABLE ta (id BIGINT PRIMARY KEY);",
        "CREATE TABLE",
        b'I',
    );
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(
        &mut stream,
        "CREATE TYPE mood AS ENUM ('happy', 'sad', 'ok');",
        "CREATE TYPE",
        b'T',
    );
    expect_tag(
        &mut stream,
        "ALTER TABLE ta ADD COLUMN m mood DEFAULT 'ok';",
        "ALTER TABLE",
        b'T',
    );
    expect_tag(
        &mut stream,
        "ALTER TABLE ta ADD COLUMN ms mood[4];",
        "ALTER TABLE",
        b'T',
    );
    expect_tag(
        &mut stream,
        "INSERT INTO ta (id, m, ms) VALUES (1, 'happy', '{sad,ok}') USING OPERATION_ID 'w3621-1';",
        "INSERT 0 1",
        b'T',
    );
    expect_tag(&mut stream, "COMMIT;", "COMMIT", b'I');
    // 確定後は型が依存列つきで残り、語彙外ラベルは拒否される。
    expect_error(&mut stream, "DROP TYPE mood;", "2BP01", b'I');
    expect_error(
        &mut stream,
        "INSERT INTO ta (id, m) VALUES (2, 'nope') USING OPERATION_ID 'w3621-2';",
        "22P02",
        b'I',
    );
}

/// Issue #3621: 暗黙 Tx（複数文メッセージ）でも同じ。全体が確定する。
#[test]
fn implicit_transaction_enum_type_is_usable_by_add_column() {
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    expect_tag(
        &mut stream,
        "CREATE TABLE ta (id BIGINT PRIMARY KEY);",
        "CREATE TABLE",
        b'I',
    );
    send_simple_query(
        &mut stream,
        "CREATE TYPE mood AS ENUM ('a', 'b'); \
         ALTER TABLE ta ADD COLUMN m mood, ADD COLUMN ms mood[]; \
         INSERT INTO ta (id, m, ms) VALUES (1, 'a', '{b}') USING OPERATION_ID 'w3621-i1'",
    );
    assert_eq!(read_command_complete(&mut stream), "CREATE TYPE");
    assert_eq!(read_command_complete(&mut stream), "ALTER TABLE");
    assert_eq!(read_command_complete(&mut stream), "INSERT 0 1");
    assert_eq!(read_ready_for_query_status(&mut stream), b'I');
    expect_error(
        &mut stream,
        "CREATE TYPE mood AS ENUM ('x');",
        "42710",
        b'I',
    );
}

/// Issue #3621: 暗黙 Tx の後続の文が失敗すると、型も追加した列も残らない。
#[test]
fn implicit_transaction_failure_leaves_neither_enum_type_nor_added_column() {
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    expect_tag(
        &mut stream,
        "CREATE TABLE ta (id BIGINT PRIMARY KEY);",
        "CREATE TABLE",
        b'I',
    );
    send_simple_query(
        &mut stream,
        "CREATE TYPE mood AS ENUM ('a'); \
         ALTER TABLE ta ADD COLUMN m mood; \
         DROP SEQUENCE ghost",
    );
    assert_eq!(read_command_complete(&mut stream), "CREATE TYPE");
    assert_eq!(read_command_complete(&mut stream), "ALTER TABLE");
    expect_error_response_with_sqlstate(&mut stream, "42P01");
    assert_eq!(read_ready_for_query_status(&mut stream), b'I');
    expect_tag(
        &mut stream,
        "CREATE TYPE mood AS ENUM ('a');",
        "CREATE TYPE",
        b'I',
    );
    expect_tag(
        &mut stream,
        "ALTER TABLE ta ADD COLUMN m BIGINT;",
        "ALTER TABLE",
        b'I',
    );
}

/// Issue #3554: psql 形の明示 Tx で、`CREATE OR REPLACE VIEW`・`ALTER SEQUENCE ... RESTART`・要素つき
/// `CREATE SCHEMA`・`DROP SCHEMA ... CASCADE` がコマンドタグつきで通り、COMMIT で確定する。
#[test]
fn psql_style_object_ddl_forms_commit() {
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    expect_tag(
        &mut stream,
        "CREATE TABLE t (id BIGINT PRIMARY KEY, n BIGINT);",
        "CREATE TABLE",
        b'I',
    );
    expect_tag(
        &mut stream,
        "CREATE VIEW v AS SELECT id FROM t;",
        "CREATE VIEW",
        b'I',
    );
    expect_tag(&mut stream, "CREATE SEQUENCE q;", "CREATE SEQUENCE", b'I');
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(
        &mut stream,
        "CREATE OR REPLACE VIEW v AS SELECT id, n FROM t;",
        "CREATE VIEW",
        b'T',
    );
    expect_tag(
        &mut stream,
        "ALTER SEQUENCE q RESTART WITH 5;",
        "ALTER SEQUENCE",
        b'T',
    );
    expect_tag(&mut stream, "COMMIT;", "COMMIT", b'I');

    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(
        &mut stream,
        "CREATE SCHEMA app CREATE TABLE t1 (id BIGINT PRIMARY KEY);",
        "CREATE SCHEMA",
        b'T',
    );
    expect_tag(&mut stream, "COMMIT;", "COMMIT", b'I');
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut stream, "DROP SCHEMA app CASCADE;", "DROP SCHEMA", b'T');
    expect_tag(&mut stream, "ROLLBACK;", "ROLLBACK", b'I');
    expect_error(&mut stream, "CREATE SCHEMA app;", "42P06", b'I');
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut stream, "DROP SCHEMA app CASCADE;", "DROP SCHEMA", b'T');
    expect_tag(&mut stream, "COMMIT;", "COMMIT", b'I');
    expect_error(&mut stream, "DROP SCHEMA app;", "3F000", b'I');
}

/// Issue #3554: 暗黙 Tx（複数文メッセージ）で 4 つの形が 1 つの原子的な単位になり、後続の失敗で全部戻る。
#[test]
fn implicit_transaction_object_ddl_forms_are_atomic() {
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    expect_tag(
        &mut stream,
        "CREATE TABLE t (id BIGINT PRIMARY KEY, n BIGINT);",
        "CREATE TABLE",
        b'I',
    );
    expect_tag(
        &mut stream,
        "CREATE VIEW v AS SELECT id FROM t;",
        "CREATE VIEW",
        b'I',
    );
    // 後続の文が失敗すると、置換も作成した SCHEMA も残らない。
    send_simple_query(
        &mut stream,
        "CREATE OR REPLACE VIEW v AS SELECT id, n FROM t; DROP SEQUENCE ghost",
    );
    assert_eq!(read_command_complete(&mut stream), "CREATE VIEW");
    expect_error_response_with_sqlstate(&mut stream, "42P01");
    assert_eq!(read_ready_for_query_status(&mut stream), b'I');

    send_simple_query(
        &mut stream,
        "CREATE SCHEMA app CREATE TABLE t1 (id BIGINT PRIMARY KEY); DROP SCHEMA ghost",
    );
    assert_eq!(read_command_complete(&mut stream), "CREATE SCHEMA");
    expect_error_response_with_sqlstate(&mut stream, "3F000");
    assert_eq!(read_ready_for_query_status(&mut stream), b'I');
    expect_error(&mut stream, "DROP SCHEMA app;", "3F000", b'I');

    // 成功すれば全部確定する。
    send_simple_query(
        &mut stream,
        "CREATE SCHEMA app CREATE TABLE t1 (id BIGINT PRIMARY KEY); DROP SCHEMA app CASCADE",
    );
    assert_eq!(read_command_complete(&mut stream), "CREATE SCHEMA");
    assert_eq!(read_command_complete(&mut stream), "DROP SCHEMA");
    assert_eq!(read_ready_for_query_status(&mut stream), b'I');
    expect_error(&mut stream, "DROP SCHEMA app;", "3F000", b'I');
}
/// 1 行 1 列の結果を返す文を送り、値・コマンドタグ・ReadyForQuery の状態を確かめる。
fn expect_scalar(stream: &mut std::net::TcpStream, sql: &str, value: &str, tag: &str, status: u8) {
    send_simple_query(stream, sql);
    let _columns = read_row_description_with_types(stream);
    assert_eq!(
        read_data_row(stream),
        vec![Some(value.to_string())],
        "{sql}"
    );
    assert_eq!(read_command_complete(stream), tag, "{sql}");
    assert_eq!(read_ready_for_query_status(stream), status, "{sql}");
}

/// Issue #3702: psql 形の明示 Tx で、`ALTER SEQUENCE ... RESTART` の後の `nextval`・`setval` が RESTART 後の値を返す。
/// ROLLBACK では共有の現在値が変わらず、COMMIT では Tx の値の続きになる。
#[test]
fn psql_style_restart_then_numbering_commits_and_rolls_back() {
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    expect_tag(
        &mut stream,
        "CREATE TABLE t (id BIGINT PRIMARY KEY, n BIGINT);",
        "CREATE TABLE",
        b'I',
    );
    expect_tag(
        &mut stream,
        "CREATE SEQUENCE q START 10;",
        "CREATE SEQUENCE",
        b'I',
    );
    expect_scalar(
        &mut stream,
        "INSERT INTO t (id, n) VALUES (1, nextval('q')) RETURNING n USING OPERATION_ID 'w-1';",
        "10",
        "INSERT 0 1",
        b'I',
    );

    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(
        &mut stream,
        "ALTER SEQUENCE q RESTART;",
        "ALTER SEQUENCE",
        b'T',
    );
    expect_scalar(
        &mut stream,
        "INSERT INTO t (id, n) VALUES (2, nextval('q')) RETURNING n USING OPERATION_ID 'w-2';",
        "10",
        "INSERT 0 1",
        b'T',
    );
    expect_scalar(
        &mut stream,
        "SELECT setval('q', 40);",
        "40",
        "SELECT 1",
        b'T',
    );
    expect_tag(&mut stream, "ROLLBACK;", "ROLLBACK", b'I');
    expect_scalar(
        &mut stream,
        "INSERT INTO t (id, n) VALUES (3, nextval('q')) RETURNING n USING OPERATION_ID 'w-3';",
        "11",
        "INSERT 0 1",
        b'I',
    );

    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(
        &mut stream,
        "ALTER SEQUENCE q RESTART;",
        "ALTER SEQUENCE",
        b'T',
    );
    expect_scalar(
        &mut stream,
        "SELECT setval('q', 40);",
        "40",
        "SELECT 1",
        b'T',
    );
    expect_scalar(
        &mut stream,
        "INSERT INTO t (id, n) VALUES (4, nextval('q')) RETURNING n USING OPERATION_ID 'w-4';",
        "41",
        "INSERT 0 1",
        b'T',
    );
    expect_tag(&mut stream, "COMMIT;", "COMMIT", b'I');
    expect_scalar(
        &mut stream,
        "INSERT INTO t (id, n) VALUES (5, nextval('q')) RETURNING n USING OPERATION_ID 'w-5';",
        "42",
        "INSERT 0 1",
        b'I',
    );
}

/// Issue #3702: 暗黙 Tx（複数文メッセージ）でも RESTART の後の採番が RESTART 後の値で、後続の失敗では全部戻る。
#[test]
fn implicit_transaction_restart_then_numbering_is_atomic() {
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    expect_tag(
        &mut stream,
        "CREATE TABLE t (id BIGINT PRIMARY KEY, n BIGINT);",
        "CREATE TABLE",
        b'I',
    );
    expect_tag(
        &mut stream,
        "CREATE SEQUENCE q START 10;",
        "CREATE SEQUENCE",
        b'I',
    );
    expect_scalar(
        &mut stream,
        "INSERT INTO t (id, n) VALUES (1, nextval('q')) RETURNING n USING OPERATION_ID 'i-1';",
        "10",
        "INSERT 0 1",
        b'I',
    );
    // 後続の文が失敗すると、RESTART も採番も戻る。
    send_simple_query(
        &mut stream,
        "ALTER SEQUENCE q RESTART; INSERT INTO t (id, n) VALUES (2, nextval('q')) USING OPERATION_ID 'i-2'; DROP SEQUENCE ghost",
    );
    assert_eq!(read_command_complete(&mut stream), "ALTER SEQUENCE");
    assert_eq!(read_command_complete(&mut stream), "INSERT 0 1");
    expect_error_response_with_sqlstate(&mut stream, "42P01");
    assert_eq!(read_ready_for_query_status(&mut stream), b'I');
    expect_scalar(
        &mut stream,
        "INSERT INTO t (id, n) VALUES (3, nextval('q')) RETURNING n USING OPERATION_ID 'i-3';",
        "11",
        "INSERT 0 1",
        b'I',
    );
}

/// Issue #3741・#3785: psql 形の明示 Tx で、消したビュー名を SERIAL の暗黙 SEQUENCE が取り直しても後続の文は受理され
/// （Tx は `T`）、ROLLBACK で旧ビューが戻る。COMMIT では旧ビューが消えて新しい表が残る。
#[test]
fn psql_style_dropped_name_reused_by_serial_is_accepted_and_rolls_back() {
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    expect_tag(
        &mut stream,
        "CREATE TABLE u (id BIGINT PRIMARY KEY);",
        "CREATE TABLE",
        b'I',
    );
    expect_tag(
        &mut stream,
        "CREATE VIEW x_n_seq AS SELECT id FROM u;",
        "CREATE VIEW",
        b'I',
    );
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut stream, "DROP VIEW x_n_seq;", "DROP VIEW", b'T');
    expect_tag(
        &mut stream,
        "CREATE TABLE x (n SERIAL PRIMARY KEY);",
        "CREATE TABLE",
        b'T',
    );
    expect_scalar(
        &mut stream,
        "SELECT COUNT(*) FROM u;",
        "0",
        "SELECT 1",
        b'T',
    );
    expect_tag(&mut stream, "ROLLBACK;", "ROLLBACK", b'I');
    // ROLLBACK 後は旧ビューが読め、新しい表は無い。
    expect_scalar(
        &mut stream,
        "SELECT COUNT(*) FROM x_n_seq;",
        "0",
        "SELECT 1",
        b'I',
    );
    expect_error(&mut stream, "SELECT n FROM x;", "42P01", b'I');
    // COMMIT では旧ビューが消え、新しい表が読める。
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut stream, "DROP VIEW x_n_seq;", "DROP VIEW", b'T');
    expect_tag(
        &mut stream,
        "CREATE TABLE x (n SERIAL PRIMARY KEY);",
        "CREATE TABLE",
        b'T',
    );
    expect_tag(&mut stream, "COMMIT;", "COMMIT", b'I');
    expect_error(&mut stream, "SELECT id FROM x_n_seq;", "42P01", b'I');
    expect_scalar(
        &mut stream,
        "SELECT COUNT(*) FROM x;",
        "0",
        "SELECT 1",
        b'I',
    );
    // 取り直しだけ（DROP を積まない）の Tx は COMMIT で確定する。
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(
        &mut stream,
        "CREATE TABLE y (n SERIAL PRIMARY KEY);",
        "CREATE TABLE",
        b'T',
    );
    expect_tag(&mut stream, "COMMIT;", "COMMIT", b'I');
}

/// Issue #3741（#3733 から送られた番号なしの wire 層）: psql 形（文末 `;`）の明示 Tx で `DROP VIEW` の後に、消したビューは
/// `42P01`（Tx は `E`）、基表は受理される。ROLLBACK で旧ビューが戻り、COMMIT ではビューが消える。
#[test]
fn psql_style_reference_after_drop_view_matches_autocommit() {
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    expect_tag(
        &mut stream,
        "CREATE TABLE u (id BIGINT PRIMARY KEY);",
        "CREATE TABLE",
        b'I',
    );
    expect_tag(
        &mut stream,
        "CREATE VIEW v AS SELECT id FROM u;",
        "CREATE VIEW",
        b'I',
    );
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut stream, "DROP VIEW v;", "DROP VIEW", b'T');
    expect_scalar(
        &mut stream,
        "SELECT COUNT(*) FROM u;",
        "0",
        "SELECT 1",
        b'T',
    );
    expect_error(&mut stream, "SELECT id FROM v;", "42P01", b'E');
    expect_tag(&mut stream, "ROLLBACK;", "ROLLBACK", b'I');
    expect_scalar(
        &mut stream,
        "SELECT COUNT(*) FROM v;",
        "0",
        "SELECT 1",
        b'I',
    );
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut stream, "DROP VIEW v;", "DROP VIEW", b'T');
    expect_tag(&mut stream, "COMMIT;", "COMMIT", b'I');
    expect_error(&mut stream, "SELECT id FROM v;", "42P01", b'I');
}

/// Issue #3741（同上）: BEGIN を含まない複数文メッセージ（暗黙 Tx）で `DROP VIEW` の後の参照。基表は受理され全体が確定し、
/// 消したビューの参照は `42P01` で全体が巻き戻る（ビューは残る）。
#[test]
fn implicit_transaction_reference_after_drop_view_is_atomic() {
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    expect_tag(
        &mut stream,
        "CREATE TABLE u (id BIGINT PRIMARY KEY);",
        "CREATE TABLE",
        b'I',
    );
    expect_tag(
        &mut stream,
        "CREATE VIEW v AS SELECT id FROM u;",
        "CREATE VIEW",
        b'I',
    );
    // 失敗: 消したビューの参照で `DROP VIEW` も巻き戻る。
    send_simple_query(&mut stream, "DROP VIEW v; SELECT id FROM v");
    assert_eq!(read_command_complete(&mut stream), "DROP VIEW");
    expect_error_response_with_sqlstate(&mut stream, "42P01");
    assert_eq!(read_ready_for_query_status(&mut stream), b'I');
    expect_scalar(
        &mut stream,
        "SELECT COUNT(*) FROM v;",
        "0",
        "SELECT 1",
        b'I',
    );
    // 成功: 基表の参照は受理され、DROP VIEW が確定する。
    send_simple_query(&mut stream, "DROP VIEW v; SELECT COUNT(*) FROM u");
    assert_eq!(read_command_complete(&mut stream), "DROP VIEW");
    let _columns = read_row_description_with_types(&mut stream);
    assert_eq!(read_data_row(&mut stream), vec![Some("0".to_string())]);
    assert_eq!(read_command_complete(&mut stream), "SELECT 1");
    assert_eq!(read_ready_for_query_status(&mut stream), b'I');
    expect_error(&mut stream, "SELECT id FROM v;", "42P01", b'I');
}

/// Issue #3714: Tx で作った ENUM 型を `ALTER COLUMN TYPE` の型に使うと、確定済みの同名の型ではなく Tx の型へ解決される
/// （`search_path` が `s, public` のとき `s.mood` へ解決して依存規則の `42501`）。ENUM への変更は `42804`。
#[test]
fn psql_style_alter_column_type_resolves_the_enum_type_of_the_txn() {
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    for (sql, tag) in [
        ("CREATE SCHEMA s;", "CREATE SCHEMA"),
        ("CREATE TYPE public.mood AS ENUM ('p');", "CREATE TYPE"),
        (
            "CREATE TABLE pt (id BIGINT PRIMARY KEY, c INT);",
            "CREATE TABLE",
        ),
        ("SET search_path TO s, public;", "SET"),
    ] {
        expect_tag(&mut stream, sql, tag, b'I');
    }
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(
        &mut stream,
        "CREATE TYPE s.mood AS ENUM ('s');",
        "CREATE TYPE",
        b'T',
    );
    expect_error(
        &mut stream,
        "ALTER TABLE pt ALTER COLUMN c TYPE mood;",
        "42501",
        b'E',
    );
    expect_tag(&mut stream, "ROLLBACK;", "ROLLBACK", b'I');
    // public の型だけを作った Tx では、その型へ解決され ENUM への変更は `42804`。
    expect_tag(&mut stream, "SET search_path TO public;", "SET", b'I');
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(
        &mut stream,
        "CREATE TYPE mood2 AS ENUM ('a');",
        "CREATE TYPE",
        b'T',
    );
    expect_error(
        &mut stream,
        "ALTER TABLE pt ALTER COLUMN c TYPE mood2;",
        "42804",
        b'E',
    );
    expect_tag(&mut stream, "ROLLBACK;", "ROLLBACK", b'I');
}

/// Issue #3714: SCHEMA 配下の表への ENUM 型の列の追加は Tx 内で受理され、値は Tx で作った型の語彙で検査される。
#[test]
fn psql_style_schema_table_enum_column_is_usable_in_the_same_txn() {
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    expect_tag(&mut stream, "CREATE SCHEMA s;", "CREATE SCHEMA", b'I');
    expect_tag(
        &mut stream,
        "CREATE TABLE s.t (id BIGINT PRIMARY KEY);",
        "CREATE TABLE",
        b'I',
    );
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(
        &mut stream,
        "CREATE TYPE s.mood AS ENUM ('a', 'b');",
        "CREATE TYPE",
        b'T',
    );
    expect_tag(
        &mut stream,
        "ALTER TABLE s.t ADD COLUMN m s.mood;",
        "ALTER TABLE",
        b'T',
    );
    expect_tag(
        &mut stream,
        "INSERT INTO s.t (id, m) VALUES (1, 'a') USING OPERATION_ID 'w3714-1';",
        "INSERT 0 1",
        b'T',
    );
    expect_error(
        &mut stream,
        "INSERT INTO s.t (id, m) VALUES (2, 'zz') USING OPERATION_ID 'w3714-2';",
        "22P02",
        b'E',
    );
    expect_tag(&mut stream, "ROLLBACK;", "ROLLBACK", b'I');
    expect_error(&mut stream, "SELECT m FROM s.t;", "42703", b'I');
}
