//! DDL を積んだ明示 Tx で、`MERGE`・`UPDATE ... FROM`・`DELETE ... USING`・データ変更 CTE の拡張クエリ
//! （Parse・Describe(S)・Bind・Describe(P)・Execute）を受理することを、生バイトの wire クライアント越しに固定する結合テスト
//! （Issue #3717。SQL-80 のポインタ。設計記録: `docs/design/explicit-transaction.md` V7）。
//! DDL を積んでいない Tx では従来どおり RowDescription を返す。
//!
//! `UPDATE ... FROM`（実表のみ）は Issue #3718 で簡易クエリの実行を、Issue #3827 で拡張クエリ（Describe・Bind・Execute）も受理した
//! （下の `extended_update_from_is_accepted_after_ddl`）。`DELETE ... USING`（実表のみ）も Issue #3828 で同じく受理した
//! （`extended_delete_using_is_accepted_after_ddl`）。`MERGE`（実表どうし）も Issue #3829 で受理した（`extended_merge_is_accepted_after_ddl`）。
//! データ変更 CTE は Issue #3967 で簡易クエリの実行を、Issue #3969 で拡張クエリも受理した
//! （`extended_data_modifying_cte_is_accepted_after_ddl`）。

use crate::common;
use crate::temp_db;

use std::sync::Arc;

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::storage::Storage;

use common::*;

fn connect() -> (std::net::TcpStream, temp_db::CleanupGuard) {
    let path = temp_db::unique_db_path("sql3717-describe-wire");
    let guard = temp_db::CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    let core = Arc::new(EngineCore::from_storage(
        storage,
        Box::new(CpuScalarProvider),
    ));
    let users_path = write_user_store_file(&[("alice", "tenant-a", "correct-horse")]);
    let addr = spawn_server_with_engine_ddl_users(&users_path, core, &["alice"]);
    (
        authenticate_to_ready_for_query(addr, "alice", "correct-horse"),
        guard,
    )
}

fn expect_tag(stream: &mut std::net::TcpStream, sql: &str, tag: &str, status: u8) {
    send_simple_query(stream, sql);
    assert_eq!(read_command_complete(stream), tag, "{sql}");
    assert_eq!(read_ready_for_query_status(stream), status, "{sql}");
}

fn send_sync(stream: &mut std::net::TcpStream) {
    send_length_prefixed_message(stream, b'S', b"");
}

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

fn send_describe_statement(stream: &mut std::net::TcpStream, statement: &str) {
    let mut body = vec![b'S'];
    body.extend_from_slice(statement.as_bytes());
    body.push(0);
    send_length_prefixed_message(stream, b'D', &body);
}

/// 表 `t`・`u` を作り、`BEGIN` して `ALTER TABLE`（DDL）を積む。
fn begin_with_ddl(stream: &mut std::net::TcpStream) {
    expect_tag(
        stream,
        "CREATE TABLE t (id BIGINT PRIMARY KEY, body TEXT);",
        "CREATE TABLE",
        b'I',
    );
    expect_tag(
        stream,
        "CREATE TABLE u (id BIGINT PRIMARY KEY, body TEXT);",
        "CREATE TABLE",
        b'I',
    );
    expect_tag(stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(
        stream,
        "ALTER TABLE t ADD COLUMN extra TEXT;",
        "ALTER TABLE",
        b'T',
    );
}

// 簡易クエリのデータ変更 CTE は、DDL 済みの Tx（同じ Tx で足した列を `RETURNING` で返し、外側で参照する形）で受理される
// （Issue #3967。拡張クエリは `extended_data_modifying_cte_is_accepted_after_ddl`）。RowDescription・DataRow・`SELECT n` を返し、Tx は `T` のまま。
#[test]
fn simple_data_modifying_cte_is_accepted_after_ddl() {
    let (mut stream, _guard) = connect();
    begin_with_ddl(&mut stream);
    expect_tag(
        &mut stream,
        "INSERT INTO t (id, body) VALUES (1, 'a') USING OPERATION_ID 'wire-dm1';",
        "INSERT 0 1",
        b'T',
    );
    send_simple_query(
        &mut stream,
        "WITH d AS (UPDATE t SET extra = body || '!' WHERE id >= 1 AND id <= 1 RETURNING id, extra) SELECT extra FROM d LIMIT 10;",
    );
    assert_eq!(read_row_description(&mut stream), vec!["extra".to_string()]);
    let (kind, _) = read_message(&mut stream);
    assert_eq!(kind, b'D', "DataRow");
    assert_eq!(read_command_complete(&mut stream), "SELECT 1");
    assert_eq!(read_ready_for_query_status(&mut stream), b'T');
    expect_tag(&mut stream, "COMMIT;", "COMMIT", b'I');
}

// 複数文の簡易クエリ（暗黙 Tx）でも、同じメッセージ内の DDL の後のデータ変更 CTE が受理される（Issue #3967）。
#[test]
fn multi_statement_message_accepts_data_modifying_cte_after_ddl() {
    let (mut stream, _guard) = connect();
    for sql in [
        "CREATE TABLE t (id BIGINT PRIMARY KEY, body TEXT);",
        "CREATE TABLE u (id BIGINT PRIMARY KEY, body TEXT);",
    ] {
        expect_tag(&mut stream, sql, "CREATE TABLE", b'I');
    }
    send_simple_query(
        &mut stream,
        "ALTER TABLE t ADD COLUMN extra TEXT; WITH d AS (UPDATE t SET extra = 'x' WHERE id >= 1 AND id <= 1 RETURNING extra) SELECT extra FROM d LIMIT 10;",
    );
    assert_eq!(read_command_complete(&mut stream), "ALTER TABLE");
    assert_eq!(read_row_description(&mut stream), vec!["extra".to_string()]);
    assert_eq!(read_command_complete(&mut stream), "SELECT 0");
    assert_eq!(read_ready_for_query_status(&mut stream), b'I');
}

// 簡易クエリの `UPDATE ... FROM` は、DDL 済みの Tx（同じ Tx で足した列を使う形）で受理される（Issue #3718）。
// `RETURNING` つきは RowDescription・DataRow・`UPDATE n`、なしは `UPDATE n` だけを返し、Tx は `T` のまま。
#[test]
fn simple_update_from_is_accepted_after_ddl() {
    let (mut stream, _guard) = connect();
    begin_with_ddl(&mut stream);
    expect_tag(
        &mut stream,
        "INSERT INTO t (id, body) VALUES (1, 'a') USING OPERATION_ID 'wire-t1';",
        "INSERT 0 1",
        b'T',
    );
    expect_tag(
        &mut stream,
        "INSERT INTO u (id, body) VALUES (1, 'ua') USING OPERATION_ID 'wire-u1';",
        "INSERT 0 1",
        b'T',
    );
    expect_tag(
        &mut stream,
        "UPDATE t SET extra = u.body FROM u WHERE t.id = u.id;",
        "UPDATE 1",
        b'T',
    );
    send_simple_query(
        &mut stream,
        "UPDATE t SET extra = u.body || '!' FROM u WHERE t.id = u.id RETURNING t.extra;",
    );
    assert_eq!(read_row_description(&mut stream), vec!["extra".to_string()]);
    let (kind, _) = read_message(&mut stream);
    assert_eq!(kind, b'D', "DataRow");
    assert_eq!(read_command_complete(&mut stream), "UPDATE 1");
    assert_eq!(read_ready_for_query_status(&mut stream), b'T');
    expect_tag(&mut stream, "COMMIT;", "COMMIT", b'I');
}

// 複数文の簡易クエリ（暗黙 Tx）でも、同じメッセージ内で足した列を使う `UPDATE ... FROM` が受理される。
#[test]
fn multi_statement_message_accepts_update_from_after_ddl() {
    let (mut stream, _guard) = connect();
    expect_tag(
        &mut stream,
        "CREATE TABLE t (id BIGINT PRIMARY KEY, body TEXT);",
        "CREATE TABLE",
        b'I',
    );
    expect_tag(
        &mut stream,
        "CREATE TABLE u (id BIGINT PRIMARY KEY, body TEXT);",
        "CREATE TABLE",
        b'I',
    );
    send_simple_query(
        &mut stream,
        "ALTER TABLE t ADD COLUMN extra TEXT; UPDATE t SET extra = u.body FROM u WHERE t.id = u.id;",
    );
    assert_eq!(read_command_complete(&mut stream), "ALTER TABLE");
    assert_eq!(read_command_complete(&mut stream), "UPDATE 0");
    assert_eq!(read_ready_for_query_status(&mut stream), b'I');
}

// 簡易クエリの `DELETE ... USING` も DDL 済みの Tx で受理される（Issue #3735）。足した列を WHERE・`RETURNING` で使う。
#[test]
fn simple_delete_using_is_accepted_after_ddl() {
    let (mut stream, _guard) = connect();
    begin_with_ddl(&mut stream);
    expect_tag(
        &mut stream,
        "INSERT INTO t (id, body) VALUES (1, 'a') USING OPERATION_ID 'wire-dt1';",
        "INSERT 0 1",
        b'T',
    );
    expect_tag(
        &mut stream,
        "INSERT INTO u (id, body) VALUES (1, 'ua') USING OPERATION_ID 'wire-du1';",
        "INSERT 0 1",
        b'T',
    );
    send_simple_query(
        &mut stream,
        "DELETE FROM t USING u WHERE t.id = u.id AND t.extra IS NULL RETURNING t.extra;",
    );
    assert_eq!(read_row_description(&mut stream), vec!["extra".to_string()]);
    let (kind, _) = read_message(&mut stream);
    assert_eq!(kind, b'D', "DataRow");
    assert_eq!(read_command_complete(&mut stream), "DELETE 1");
    assert_eq!(read_ready_for_query_status(&mut stream), b'T');
    expect_tag(
        &mut stream,
        "DELETE FROM t USING u WHERE t.id = u.id;",
        "DELETE 0",
        b'T',
    );
    expect_tag(&mut stream, "COMMIT;", "COMMIT", b'I');
}

// 複数文の簡易クエリ（暗黙 Tx）でも、同じメッセージ内の DDL の後の `DELETE ... USING` が受理される。
#[test]
fn multi_statement_message_accepts_delete_using_after_ddl() {
    let (mut stream, _guard) = connect();
    for sql in [
        "CREATE TABLE t (id BIGINT PRIMARY KEY, body TEXT);",
        "CREATE TABLE u (id BIGINT PRIMARY KEY, body TEXT);",
    ] {
        expect_tag(&mut stream, sql, "CREATE TABLE", b'I');
    }
    send_simple_query(
        &mut stream,
        "ALTER TABLE t ADD COLUMN extra TEXT; DELETE FROM t USING u WHERE t.id = u.id AND t.extra IS NULL;",
    );
    assert_eq!(read_command_complete(&mut stream), "ALTER TABLE");
    assert_eq!(read_command_complete(&mut stream), "DELETE 0");
    assert_eq!(read_ready_for_query_status(&mut stream), b'I');
}

// 簡易クエリの `MERGE` も DDL 済みの Tx で受理される（Issue #3736）。足した列を ON・SET・`RETURNING` で使う。
#[test]
fn simple_merge_is_accepted_after_ddl() {
    let (mut stream, _guard) = connect();
    begin_with_ddl(&mut stream);
    expect_tag(
        &mut stream,
        "INSERT INTO t (id, body) VALUES (1, 'a') USING OPERATION_ID 'wire-mt1';",
        "INSERT 0 1",
        b'T',
    );
    expect_tag(
        &mut stream,
        "INSERT INTO u (id, body) VALUES (1, 'ua') USING OPERATION_ID 'wire-mu1';",
        "INSERT 0 1",
        b'T',
    );
    send_simple_query(
        &mut stream,
        "MERGE INTO t USING u ON t.id = u.id AND t.extra IS NULL WHEN MATCHED THEN UPDATE SET extra = u.body RETURNING t.extra;",
    );
    assert_eq!(read_row_description(&mut stream), vec!["extra".to_string()]);
    let (kind, _) = read_message(&mut stream);
    assert_eq!(kind, b'D', "DataRow");
    assert_eq!(read_command_complete(&mut stream), "MERGE 1");
    assert_eq!(read_ready_for_query_status(&mut stream), b'T');
    expect_tag(&mut stream, "COMMIT;", "COMMIT", b'I');
}

// 複数文の簡易クエリ（暗黙 Tx）でも、同じメッセージ内の DDL の後の `MERGE` が受理される。
#[test]
fn multi_statement_message_accepts_merge_after_ddl() {
    let (mut stream, _guard) = connect();
    for sql in [
        "CREATE TABLE t (id BIGINT PRIMARY KEY, body TEXT);",
        "CREATE TABLE u (id BIGINT PRIMARY KEY, body TEXT);",
    ] {
        expect_tag(&mut stream, sql, "CREATE TABLE", b'I');
    }
    send_simple_query(
        &mut stream,
        "ALTER TABLE t ADD COLUMN extra TEXT; MERGE INTO t USING u ON t.id = u.id AND t.extra IS NULL WHEN MATCHED THEN DELETE;",
    );
    assert_eq!(read_command_complete(&mut stream), "ALTER TABLE");
    assert_eq!(read_command_complete(&mut stream), "MERGE 0");
    assert_eq!(read_ready_for_query_status(&mut stream), b'I');
}

/// 同じ Tx で足した列（`extra`）を使う `UPDATE ... FROM`。Issue #3827 で拡張クエリの全入口が受理する。
const TX_LOCAL_FORM: &str =
    "UPDATE t SET extra = u.body FROM u WHERE t.id = u.id RETURNING t.extra";

fn send_describe_portal(stream: &mut std::net::TcpStream, portal: &str) {
    let mut body = vec![b'P'];
    body.extend_from_slice(portal.as_bytes());
    body.push(0);
    send_length_prefixed_message(stream, b'D', &body);
}

fn send_execute_portal(stream: &mut std::net::TcpStream, portal: &str) {
    let mut body = Vec::new();
    body.extend_from_slice(portal.as_bytes());
    body.push(0);
    body.extend_from_slice(&0i32.to_be_bytes());
    send_length_prefixed_message(stream, b'E', &body);
}

/// 表 `t`・`u` に行を入れ、`begin_with_ddl` の後の Tx（`T`）で使える状態にする。
fn seed_rows_in_tx(stream: &mut std::net::TcpStream) {
    expect_tag(
        stream,
        "INSERT INTO t (id, body) VALUES (1, 'a') USING OPERATION_ID 'wire-xt1';",
        "INSERT 0 1",
        b'T',
    );
    expect_tag(
        stream,
        "INSERT INTO u (id, body) VALUES (1, 'ua') USING OPERATION_ID 'wire-xu1';",
        "INSERT 0 1",
        b'T',
    );
}

// Issue #3827: DDL 済みの Tx の `UPDATE ... FROM` は拡張クエリ（Parse → Describe(S) → Bind → Describe(P) → Execute）も受理する。
// DDL の後に Parse した文・DDL の前に Parse した文の両方で、同じ Tx で足した列を公告し、更新は COMMIT で公開される。
#[test]
fn extended_update_from_is_accepted_after_ddl() {
    for parse_before_ddl in [false, true] {
        let (mut stream, _guard) = connect();
        expect_tag(
            &mut stream,
            "CREATE TABLE t (id BIGINT PRIMARY KEY, body TEXT);",
            "CREATE TABLE",
            b'I',
        );
        expect_tag(
            &mut stream,
            "CREATE TABLE u (id BIGINT PRIMARY KEY, body TEXT);",
            "CREATE TABLE",
            b'I',
        );
        expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
        // DDL の前に Parse できるのは、足す列を指さない文だけ（列は DDL の後に解決される）。
        let sql = if parse_before_ddl {
            "UPDATE t SET body = u.body FROM u WHERE t.id = u.id RETURNING t.id"
        } else {
            TX_LOCAL_FORM
        };
        if parse_before_ddl {
            ext_parse(&mut stream, "s", sql);
        }
        expect_tag(
            &mut stream,
            "ALTER TABLE t ADD COLUMN extra TEXT;",
            "ALTER TABLE",
            b'T',
        );
        seed_rows_in_tx(&mut stream);
        if !parse_before_ddl {
            ext_parse(&mut stream, "s", sql);
        }
        send_describe_statement(&mut stream, "s");
        send_length_prefixed_message(&mut stream, b'B', &bind_body("", "s"));
        send_describe_portal(&mut stream, "");
        send_execute_portal(&mut stream, "");
        send_sync(&mut stream);
        let (kind, _) = read_message(&mut stream);
        assert_eq!(kind, b't', "ParameterDescription");
        let expected = if parse_before_ddl { "id" } else { "extra" };
        assert_eq!(
            read_row_description(&mut stream),
            vec![expected.to_string()],
            "describe(S) parse_before_ddl={parse_before_ddl}"
        );
        let (kind, body) = read_message(&mut stream);
        assert_eq!(
            kind,
            b'2',
            "BindComplete: {}",
            String::from_utf8_lossy(&body)
        );
        assert_eq!(
            read_row_description(&mut stream),
            vec![expected.to_string()],
            "describe(P) parse_before_ddl={parse_before_ddl}"
        );
        let (kind, _) = read_message(&mut stream);
        assert_eq!(kind, b'D', "DataRow");
        assert_eq!(read_command_complete(&mut stream), "UPDATE 1");
        assert_eq!(read_ready_for_query_status(&mut stream), b'T');
        expect_tag(&mut stream, "COMMIT;", "COMMIT", b'I');
        send_simple_query(&mut stream, "SELECT id, body, extra FROM t;");
        assert_eq!(
            read_row_description(&mut stream),
            vec!["id".to_string(), "body".to_string(), "extra".to_string()]
        );
        let row = read_data_row(&mut stream);
        // 更新された列（DDL の前に Parse した文は body、DDL の後に Parse した文は同じ Tx で足した extra）が公開される。
        let idx = if parse_before_ddl { 1 } else { 2 };
        assert_eq!(row.get(idx), Some(&Some("ua".to_string())), "{row:?}");
        assert_eq!(read_command_complete(&mut stream), "SELECT 1");
        assert_eq!(read_ready_for_query_status(&mut stream), b'I');
    }
}

// Issue #3827: ROLLBACK では拡張クエリの更新も DDL も残らない。
#[test]
fn extended_update_from_is_rolled_back_with_the_transaction() {
    let (mut stream, _guard) = connect();
    expect_tag(
        &mut stream,
        "CREATE TABLE t (id BIGINT PRIMARY KEY, body TEXT);",
        "CREATE TABLE",
        b'I',
    );
    expect_tag(
        &mut stream,
        "CREATE TABLE u (id BIGINT PRIMARY KEY, body TEXT);",
        "CREATE TABLE",
        b'I',
    );
    expect_tag(
        &mut stream,
        "INSERT INTO t (id, body) VALUES (1, 'a') USING OPERATION_ID 'wire-rb-t';",
        "INSERT 0 1",
        b'I',
    );
    expect_tag(
        &mut stream,
        "INSERT INTO u (id, body) VALUES (1, 'ua') USING OPERATION_ID 'wire-rb-u';",
        "INSERT 0 1",
        b'I',
    );
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(
        &mut stream,
        "ALTER TABLE t ADD COLUMN extra TEXT;",
        "ALTER TABLE",
        b'T',
    );
    ext_parse(
        &mut stream,
        "s",
        "UPDATE t SET body = u.body FROM u WHERE t.id = u.id",
    );
    send_length_prefixed_message(&mut stream, b'B', &bind_body("", "s"));
    send_execute_portal(&mut stream, "");
    send_sync(&mut stream);
    let (kind, _) = read_message(&mut stream);
    assert_eq!(kind, b'2', "BindComplete");
    assert_eq!(read_command_complete(&mut stream), "UPDATE 1");
    assert_eq!(read_ready_for_query_status(&mut stream), b'T');
    expect_tag(&mut stream, "ROLLBACK;", "ROLLBACK", b'I');
    send_simple_query(&mut stream, "SELECT body FROM t;");
    assert_eq!(read_row_description(&mut stream), vec!["body".to_string()]);
    let row = read_data_row(&mut stream);
    assert_eq!(row.first(), Some(&Some("a".to_string())), "{row:?}");
    assert_eq!(read_command_complete(&mut stream), "SELECT 1");
    assert_eq!(read_ready_for_query_status(&mut stream), b'I');
}

// Issue #3828: DDL 済みの Tx の `DELETE ... USING` も拡張クエリ（Parse → Describe(S) → Bind → Describe(P) → Execute）を受理する。
// DDL の後に Parse した文・DDL の前に Parse した文の両方で、同じ Tx で足した列を使え、削除は COMMIT で公開される。
#[test]
fn extended_delete_using_is_accepted_after_ddl() {
    for parse_before_ddl in [false, true] {
        let (mut stream, _guard) = connect();
        expect_tag(
            &mut stream,
            "CREATE TABLE t (id BIGINT PRIMARY KEY, body TEXT);",
            "CREATE TABLE",
            b'I',
        );
        expect_tag(
            &mut stream,
            "CREATE TABLE u (id BIGINT PRIMARY KEY, body TEXT);",
            "CREATE TABLE",
            b'I',
        );
        expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
        // DDL の前に Parse できるのは、足す列を指さない文だけ（列は DDL の後に解決される）。
        let sql = if parse_before_ddl {
            "DELETE FROM t USING u WHERE t.id = u.id RETURNING t.id"
        } else {
            "DELETE FROM t USING u WHERE t.id = u.id AND t.extra IS NULL RETURNING t.extra"
        };
        if parse_before_ddl {
            ext_parse(&mut stream, "s", sql);
        }
        expect_tag(
            &mut stream,
            "ALTER TABLE t ADD COLUMN extra TEXT;",
            "ALTER TABLE",
            b'T',
        );
        seed_rows_in_tx(&mut stream);
        if !parse_before_ddl {
            ext_parse(&mut stream, "s", sql);
        }
        send_describe_statement(&mut stream, "s");
        send_length_prefixed_message(&mut stream, b'B', &bind_body("", "s"));
        send_describe_portal(&mut stream, "");
        send_execute_portal(&mut stream, "");
        send_sync(&mut stream);
        let (kind, _) = read_message(&mut stream);
        assert_eq!(kind, b't', "ParameterDescription");
        let expected = if parse_before_ddl { "id" } else { "extra" };
        assert_eq!(
            read_row_description(&mut stream),
            vec![expected.to_string()],
            "describe(S) parse_before_ddl={parse_before_ddl}"
        );
        let (kind, body) = read_message(&mut stream);
        assert_eq!(
            kind,
            b'2',
            "BindComplete: {}",
            String::from_utf8_lossy(&body)
        );
        assert_eq!(
            read_row_description(&mut stream),
            vec![expected.to_string()],
            "describe(P) parse_before_ddl={parse_before_ddl}"
        );
        let (kind, _) = read_message(&mut stream);
        assert_eq!(kind, b'D', "DataRow");
        assert_eq!(read_command_complete(&mut stream), "DELETE 1");
        assert_eq!(read_ready_for_query_status(&mut stream), b'T');
        expect_tag(&mut stream, "COMMIT;", "COMMIT", b'I');
        // 削除が公開される（行は 0 件）。
        send_simple_query(&mut stream, "SELECT id FROM t;");
        assert_eq!(read_row_description(&mut stream), vec!["id".to_string()]);
        assert_eq!(read_command_complete(&mut stream), "SELECT 0");
        assert_eq!(read_ready_for_query_status(&mut stream), b'I');
    }
}

// Issue #3828: ROLLBACK では拡張クエリの削除も DDL も残らない。
#[test]
fn extended_delete_using_is_rolled_back_with_the_transaction() {
    let (mut stream, _guard) = connect();
    expect_tag(
        &mut stream,
        "CREATE TABLE t (id BIGINT PRIMARY KEY, body TEXT);",
        "CREATE TABLE",
        b'I',
    );
    expect_tag(
        &mut stream,
        "CREATE TABLE u (id BIGINT PRIMARY KEY, body TEXT);",
        "CREATE TABLE",
        b'I',
    );
    expect_tag(
        &mut stream,
        "INSERT INTO t (id, body) VALUES (1, 'a') USING OPERATION_ID 'wire-drb-t';",
        "INSERT 0 1",
        b'I',
    );
    expect_tag(
        &mut stream,
        "INSERT INTO u (id, body) VALUES (1, 'ua') USING OPERATION_ID 'wire-drb-u';",
        "INSERT 0 1",
        b'I',
    );
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(
        &mut stream,
        "ALTER TABLE t ADD COLUMN extra TEXT;",
        "ALTER TABLE",
        b'T',
    );
    ext_parse(&mut stream, "s", "DELETE FROM t USING u WHERE t.id = u.id");
    send_length_prefixed_message(&mut stream, b'B', &bind_body("", "s"));
    send_execute_portal(&mut stream, "");
    send_sync(&mut stream);
    let (kind, _) = read_message(&mut stream);
    assert_eq!(kind, b'2', "BindComplete");
    assert_eq!(read_command_complete(&mut stream), "DELETE 1");
    assert_eq!(read_ready_for_query_status(&mut stream), b'T');
    expect_tag(&mut stream, "ROLLBACK;", "ROLLBACK", b'I');
    send_simple_query(&mut stream, "SELECT body FROM t;");
    assert_eq!(read_row_description(&mut stream), vec!["body".to_string()]);
    let row = read_data_row(&mut stream);
    assert_eq!(row.first(), Some(&Some("a".to_string())), "{row:?}");
    assert_eq!(read_command_complete(&mut stream), "SELECT 1");
    assert_eq!(read_ready_for_query_status(&mut stream), b'I');
}
/// 同じ Tx で足した列（`extra`）を使う `MERGE`。Issue #3829 で拡張クエリの全入口が受理する。
const TX_LOCAL_MERGE: &str =
    "MERGE INTO t USING u ON t.id = u.id WHEN MATCHED THEN UPDATE SET extra = u.body RETURNING t.extra";

// Issue #3829: DDL 済みの Tx の `MERGE`（実表どうし）は拡張クエリ（Parse → Describe(S) → Bind → Describe(P) → Execute）も受理する。
// DDL の後に Parse した文・DDL の前に Parse した文の両方で、同じ Tx で足した列を公告し、更新は COMMIT で公開される。
#[test]
fn extended_merge_is_accepted_after_ddl() {
    for parse_before_ddl in [false, true] {
        let (mut stream, _guard) = connect();
        expect_tag(
            &mut stream,
            "CREATE TABLE t (id BIGINT PRIMARY KEY, body TEXT);",
            "CREATE TABLE",
            b'I',
        );
        expect_tag(
            &mut stream,
            "CREATE TABLE u (id BIGINT PRIMARY KEY, body TEXT);",
            "CREATE TABLE",
            b'I',
        );
        expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
        // DDL の前に Parse できるのは、足す列を指さない文だけ（列は DDL の後に解決される）。
        let sql = if parse_before_ddl {
            "MERGE INTO t USING u ON t.id = u.id WHEN MATCHED THEN UPDATE SET body = u.body RETURNING t.id"
        } else {
            TX_LOCAL_MERGE
        };
        if parse_before_ddl {
            ext_parse(&mut stream, "s", sql);
        }
        expect_tag(
            &mut stream,
            "ALTER TABLE t ADD COLUMN extra TEXT;",
            "ALTER TABLE",
            b'T',
        );
        seed_rows_in_tx(&mut stream);
        if !parse_before_ddl {
            ext_parse(&mut stream, "s", sql);
        }
        send_describe_statement(&mut stream, "s");
        send_length_prefixed_message(&mut stream, b'B', &bind_body("", "s"));
        send_describe_portal(&mut stream, "");
        send_execute_portal(&mut stream, "");
        send_sync(&mut stream);
        let (kind, _) = read_message(&mut stream);
        assert_eq!(kind, b't', "ParameterDescription");
        let expected = if parse_before_ddl { "id" } else { "extra" };
        assert_eq!(
            read_row_description(&mut stream),
            vec![expected.to_string()],
            "describe(S) parse_before_ddl={parse_before_ddl}"
        );
        let (kind, body) = read_message(&mut stream);
        assert_eq!(
            kind,
            b'2',
            "BindComplete: {}",
            String::from_utf8_lossy(&body)
        );
        assert_eq!(
            read_row_description(&mut stream),
            vec![expected.to_string()],
            "describe(P) parse_before_ddl={parse_before_ddl}"
        );
        let (kind, _) = read_message(&mut stream);
        assert_eq!(kind, b'D', "DataRow");
        assert_eq!(read_command_complete(&mut stream), "MERGE 1");
        assert_eq!(read_ready_for_query_status(&mut stream), b'T');
        expect_tag(&mut stream, "COMMIT;", "COMMIT", b'I');
        send_simple_query(&mut stream, "SELECT id, body, extra FROM t;");
        assert_eq!(
            read_row_description(&mut stream),
            vec!["id".to_string(), "body".to_string(), "extra".to_string()]
        );
        let row = read_data_row(&mut stream);
        // 更新された列（DDL の前に Parse した文は body、DDL の後に Parse した文は同じ Tx で足した extra）が公開される。
        let idx = if parse_before_ddl { 1 } else { 2 };
        assert_eq!(row.get(idx), Some(&Some("ua".to_string())), "{row:?}");
        assert_eq!(read_command_complete(&mut stream), "SELECT 1");
        assert_eq!(read_ready_for_query_status(&mut stream), b'I');
    }
}

// Issue #3829: ROLLBACK では拡張クエリの MERGE も DDL も残らない。
#[test]
fn extended_merge_is_rolled_back_with_the_transaction() {
    let (mut stream, _guard) = connect();
    expect_tag(
        &mut stream,
        "CREATE TABLE t (id BIGINT PRIMARY KEY, body TEXT);",
        "CREATE TABLE",
        b'I',
    );
    expect_tag(
        &mut stream,
        "CREATE TABLE u (id BIGINT PRIMARY KEY, body TEXT);",
        "CREATE TABLE",
        b'I',
    );
    expect_tag(
        &mut stream,
        "INSERT INTO t (id, body) VALUES (1, 'a') USING OPERATION_ID 'wire-rb-t';",
        "INSERT 0 1",
        b'I',
    );
    expect_tag(
        &mut stream,
        "INSERT INTO u (id, body) VALUES (1, 'ua') USING OPERATION_ID 'wire-rb-u';",
        "INSERT 0 1",
        b'I',
    );
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(
        &mut stream,
        "ALTER TABLE t ADD COLUMN extra TEXT;",
        "ALTER TABLE",
        b'T',
    );
    ext_parse(
        &mut stream,
        "s",
        "MERGE INTO t USING u ON t.id = u.id WHEN MATCHED THEN UPDATE SET body = u.body",
    );
    send_length_prefixed_message(&mut stream, b'B', &bind_body("", "s"));
    send_execute_portal(&mut stream, "");
    send_sync(&mut stream);
    let (kind, _) = read_message(&mut stream);
    assert_eq!(kind, b'2', "BindComplete");
    assert_eq!(read_command_complete(&mut stream), "MERGE 1");
    assert_eq!(read_ready_for_query_status(&mut stream), b'T');
    expect_tag(&mut stream, "ROLLBACK;", "ROLLBACK", b'I');
    send_simple_query(&mut stream, "SELECT body FROM t;");
    assert_eq!(read_row_description(&mut stream), vec!["body".to_string()]);
    let row = read_data_row(&mut stream);
    assert_eq!(row.first(), Some(&Some("a".to_string())), "{row:?}");
    assert_eq!(read_command_complete(&mut stream), "SELECT 1");
    assert_eq!(read_ready_for_query_status(&mut stream), b'I');
}

/// 対照: DDL を積んでいない Tx では、`RETURNING` つきの形は従来どおり RowDescription を返す。
#[test]
fn describe_statement_still_returns_columns_without_ddl() {
    let (mut stream, _guard) = connect();
    expect_tag(
        &mut stream,
        "CREATE TABLE t (id BIGINT PRIMARY KEY, body TEXT);",
        "CREATE TABLE",
        b'I',
    );
    expect_tag(
        &mut stream,
        "CREATE TABLE u (id BIGINT PRIMARY KEY, body TEXT);",
        "CREATE TABLE",
        b'I',
    );
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    ext_parse(
        &mut stream,
        "s",
        "UPDATE t SET body = u.body FROM u WHERE t.id = u.id RETURNING t.id",
    );
    send_describe_statement(&mut stream, "s");
    send_sync(&mut stream);
    let (kind, _) = read_message(&mut stream);
    assert_eq!(kind, b't', "ParameterDescription");
    let columns = read_row_description(&mut stream);
    assert_eq!(columns, vec!["id".to_string()]);
    assert_eq!(read_ready_for_query_status(&mut stream), b'T');
    expect_tag(&mut stream, "ROLLBACK;", "ROLLBACK", b'I');
}

/// DDL の後に Parse する文（足した列 `extra` を `RETURNING` で返し、外側で参照する）と、DDL の前に Parse できる文
/// （足す列を指さない）。
const DM_CTE_AFTER: &str = "WITH d AS (UPDATE t SET extra = body || '!' WHERE id >= 1 AND id <= 1 RETURNING id, extra) SELECT id, extra FROM d LIMIT 10";
const DM_CTE_BEFORE: &str = "WITH d AS (UPDATE t SET body = body || '!' WHERE id >= 1 AND id <= 1 RETURNING id, body) SELECT id, body FROM d LIMIT 10";

// Issue #3969: DDL 済みの Tx のデータ変更 CTE は拡張クエリ（Parse → Describe(S) → Bind → Describe(P) → Execute）も受理する。
// DDL の後に Parse した文・DDL の前に Parse した文の両方で、Describe(S)・Describe(P) が Execute と同じ列を公告し、
// DataRow・`SELECT 1`・`ReadyForQuery`（`T`）を返す。更新は COMMIT で公開される。
#[test]
fn extended_data_modifying_cte_is_accepted_after_ddl() {
    for parse_before_ddl in [false, true] {
        let (mut stream, _guard) = connect();
        expect_tag(
            &mut stream,
            "CREATE TABLE t (id BIGINT PRIMARY KEY, body TEXT);",
            "CREATE TABLE",
            b'I',
        );
        expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
        let sql = if parse_before_ddl {
            DM_CTE_BEFORE
        } else {
            DM_CTE_AFTER
        };
        if parse_before_ddl {
            ext_parse(&mut stream, "s", sql);
        }
        expect_tag(
            &mut stream,
            "ALTER TABLE t ADD COLUMN extra TEXT;",
            "ALTER TABLE",
            b'T',
        );
        expect_tag(
            &mut stream,
            "INSERT INTO t (id, body) VALUES (1, 'a') USING OPERATION_ID 'wire-dmx1';",
            "INSERT 0 1",
            b'T',
        );
        if !parse_before_ddl {
            ext_parse(&mut stream, "s", sql);
        }
        send_describe_statement(&mut stream, "s");
        send_length_prefixed_message(&mut stream, b'B', &bind_body("", "s"));
        send_describe_portal(&mut stream, "");
        send_execute_portal(&mut stream, "");
        send_sync(&mut stream);
        let expected: Vec<String> = if parse_before_ddl {
            vec!["id".to_string(), "body".to_string()]
        } else {
            vec!["id".to_string(), "extra".to_string()]
        };
        let (kind, _) = read_message(&mut stream);
        assert_eq!(kind, b't', "ParameterDescription");
        assert_eq!(
            read_row_description(&mut stream),
            expected,
            "describe(S) parse_before_ddl={parse_before_ddl}"
        );
        let (kind, body) = read_message(&mut stream);
        assert_eq!(
            kind,
            b'2',
            "BindComplete: {}",
            String::from_utf8_lossy(&body)
        );
        assert_eq!(
            read_row_description(&mut stream),
            expected,
            "describe(P) parse_before_ddl={parse_before_ddl}"
        );
        let (kind, _) = read_message(&mut stream);
        assert_eq!(kind, b'D', "DataRow");
        assert_eq!(read_command_complete(&mut stream), "SELECT 1");
        assert_eq!(read_ready_for_query_status(&mut stream), b'T');
        expect_tag(&mut stream, "COMMIT;", "COMMIT", b'I');
        send_simple_query(&mut stream, "SELECT id, body FROM t;");
        assert_eq!(
            read_row_description(&mut stream),
            vec!["id".to_string(), "body".to_string()]
        );
        let _ = read_data_row(&mut stream);
        assert_eq!(read_command_complete(&mut stream), "SELECT 1");
        assert_eq!(read_ready_for_query_status(&mut stream), b'I');
    }
}

// Issue #3969: 拡張クエリのデータ変更 CTE を実行した Tx を ROLLBACK すると、DDL ごと取り消される（足した列も更新も残らない）。
#[test]
fn extended_data_modifying_cte_is_rolled_back_with_the_transaction() {
    let (mut stream, _guard) = connect();
    expect_tag(
        &mut stream,
        "CREATE TABLE t (id BIGINT PRIMARY KEY, body TEXT);",
        "CREATE TABLE",
        b'I',
    );
    expect_tag(
        &mut stream,
        "INSERT INTO t (id, body) VALUES (1, 'a') USING OPERATION_ID 'wire-dmx2';",
        "INSERT 0 1",
        b'I',
    );
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(
        &mut stream,
        "ALTER TABLE t ADD COLUMN extra TEXT;",
        "ALTER TABLE",
        b'T',
    );
    ext_parse(&mut stream, "s", DM_CTE_AFTER);
    send_length_prefixed_message(&mut stream, b'B', &bind_body("", "s"));
    send_execute_portal(&mut stream, "");
    send_sync(&mut stream);
    let (kind, _) = read_message(&mut stream);
    assert_eq!(kind, b'2', "BindComplete");
    let (kind, _) = read_message(&mut stream);
    assert_eq!(kind, b'D', "DataRow");
    assert_eq!(read_command_complete(&mut stream), "SELECT 1");
    assert_eq!(read_ready_for_query_status(&mut stream), b'T');
    expect_tag(&mut stream, "ROLLBACK;", "ROLLBACK", b'I');
    send_simple_query(&mut stream, "SELECT extra FROM t;");
    expect_error_response_with_sqlstate(&mut stream, "42703");
    assert_eq!(read_ready_for_query_status(&mut stream), b'I');
    send_simple_query(&mut stream, "SELECT body FROM t;");
    assert_eq!(read_row_description(&mut stream), vec!["body".to_string()]);
    let _ = read_data_row(&mut stream);
    assert_eq!(read_command_complete(&mut stream), "SELECT 1");
    assert_eq!(read_ready_for_query_status(&mut stream), b'I');
}
