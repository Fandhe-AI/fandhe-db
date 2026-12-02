//! `ALTER COLUMN TYPE` で `$n` の推論型が変わる文・列が消えた文を DDL 済みの Tx の拡張クエリで流したときの
//! ReadyForQuery の状態を、生バイトの wire クライアント越しに固定する結合テスト（Issue #3745。SQL-80 のポインタ。
//! 設計記録: `docs/design/explicit-transaction.md` の「#3745 の実装記録」）。
//!
//! engine は Parse・Bind・Describe の拒否では Tx を `Failed` にせず、wire-server が拡張クエリのエラーの後に Sync で
//! `E` へ落とす。ここではその 2 層の合成を絶対値で固定する。再計画して通す実装は #3697 が担う。
//! - Tx の中の拒否は ErrorResponse（`0A000`）の後に Sync で ReadyForQuery `E`。ROLLBACK の後に行は無い
//! - COMMIT の後の autocommit で、INTEGER から BIGINT への拡幅の INSERT は受理され（`INSERT 0 1`・`I`）、
//!   型の食い違い・列の削除は Execute の検証エラー（`22000`・`42703`）で `I` に戻り、行を書かない
//! - 消えた列を指す文は Tx の中で Bind が `42703`（足し直しは `42804`）。Sync で `E`、`ROLLBACK TO` で `T` に戻る（#3824）

use crate::common;
use crate::temp_db;

use std::sync::Arc;

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::storage::Storage;

use common::*;

const CREATE: &str = "CREATE TABLE t (id BIGINT PRIMARY KEY, ni INTEGER, bt BIGINT, k TEXT);";

fn connect() -> (std::net::TcpStream, temp_db::CleanupGuard) {
    let path = temp_db::unique_db_path("sql3745-param-type-wire");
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

/// テキスト形式の値つき Bind（名前なしポータル）。
fn send_bind_values(stream: &mut std::net::TcpStream, statement: &str, values: &[&str]) {
    let mut body = vec![0u8];
    body.extend_from_slice(statement.as_bytes());
    body.push(0);
    body.extend_from_slice(&0i16.to_be_bytes());
    body.extend_from_slice(&(values.len() as i16).to_be_bytes());
    for v in values {
        body.extend_from_slice(&(v.len() as i32).to_be_bytes());
        body.extend_from_slice(v.as_bytes());
    }
    body.extend_from_slice(&0i16.to_be_bytes());
    send_length_prefixed_message(stream, b'B', &body);
}

fn insert_sql(col: &str) -> String {
    format!("INSERT INTO t (id, {col}) VALUES ($1, $2) USING OPERATION_ID 'o1'")
}

/// 確定済みの行数（`SELECT` のタグ `SELECT n`）。
fn committed_rows(stream: &mut std::net::TcpStream) -> String {
    send_simple_query(stream, "SELECT id FROM t;");
    loop {
        let (kind, body) = read_message(stream);
        match kind {
            b'C' => {
                let tag = String::from_utf8_lossy(&body)
                    .trim_end_matches('\0')
                    .to_string();
                assert_eq!(read_ready_for_query_status(stream), b'I');
                return tag;
            }
            b'T' | b'D' => {}
            other => panic!("unexpected message {}", other as char),
        }
    }
}

/// Tx の中: ALTER の後の Bind・Describe(S) は `0A000` で、Sync の後の ReadyForQuery は `E`。ROLLBACK の後に行は無い。
// tracked: #3697
#[test]
fn bind_and_describe_after_alter_column_type_are_0a000_and_ready_for_query_is_e() {
    for describe in [false, true] {
        let (mut stream, _guard) = connect();
        expect_tag(&mut stream, CREATE, "CREATE TABLE", b'I');
        expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
        ext_parse(&mut stream, "s", &insert_sql("ni"));
        expect_tag(
            &mut stream,
            "ALTER TABLE t ALTER COLUMN ni TYPE BIGINT;",
            "ALTER TABLE",
            b'T',
        );
        if describe {
            send_describe_statement(&mut stream, "s");
        } else {
            send_bind_values(&mut stream, "s", &["2", "5"]);
        }
        send_sync(&mut stream);
        expect_error_response_with_sqlstate(&mut stream, "0A000");
        assert_eq!(
            read_ready_for_query_status(&mut stream),
            b'E',
            "describe={describe}"
        );
        expect_tag(&mut stream, "ROLLBACK;", "ROLLBACK", b'I');
        assert_eq!(committed_rows(&mut stream), "SELECT 0");
    }
}

/// 簡易クエリの同じ文（リテラル）は、ALTER の後の新しい型で受理される。
#[test]
fn simple_query_after_alter_column_type_inserts_with_the_new_type() {
    let (mut stream, _guard) = connect();
    expect_tag(&mut stream, CREATE, "CREATE TABLE", b'I');
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(
        &mut stream,
        "ALTER TABLE t ALTER COLUMN ni TYPE BIGINT;",
        "ALTER TABLE",
        b'T',
    );
    expect_tag(
        &mut stream,
        "INSERT INTO t (id, ni) VALUES (2, 5) USING OPERATION_ID 'o1';",
        "INSERT 0 1",
        b'T',
    );
    expect_tag(&mut stream, "ROLLBACK;", "ROLLBACK", b'I');
    assert_eq!(committed_rows(&mut stream), "SELECT 0");
}

/// COMMIT の後の autocommit: BEGIN の前に Parse した文を流す。拡幅の INSERT は受理されて行を書き（`I`）、
/// 型の食い違いは Execute の検証エラーで `I` に戻り、行を書かない（列の削除は下の専用テスト）。
// tracked: #3697
#[test]
#[allow(clippy::type_complexity)] // ケース表の型
fn autocommit_after_commit_runs_a_statement_parsed_before_the_ddl() {
    // (列, DDL, 値, 期待: Ok なら CommandComplete のタグ、Err なら SQLSTATE)
    let cases: [(&str, &str, [&str; 2], Result<&str, &str>); 2] = [
        (
            "ni",
            "ALTER TABLE t ALTER COLUMN ni TYPE BIGINT;",
            ["2", "5"],
            Ok("INSERT 0 1"),
        ),
        (
            "bt",
            "ALTER TABLE t ALTER COLUMN bt TYPE TEXT;",
            ["2", "5"],
            Err("22000"),
        ),
    ];
    for (col, ddl, vals, want) in cases {
        let (mut stream, _guard) = connect();
        expect_tag(&mut stream, CREATE, "CREATE TABLE", b'I');
        ext_parse(&mut stream, "s", &insert_sql(col));
        expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
        expect_tag(&mut stream, ddl, "ALTER TABLE", b'T');
        expect_tag(&mut stream, "COMMIT;", "COMMIT", b'I');
        send_bind_values(&mut stream, "s", &vals);
        send_length_prefixed_message(&mut stream, b'E', &execute_body("", 0));
        send_sync(&mut stream);
        let (kind, _) = read_message(&mut stream);
        assert_eq!(kind, b'2', "BindComplete for {col}");
        match want {
            Ok(tag) => {
                assert_eq!(read_command_complete(&mut stream), tag, "{col}");
                assert_eq!(read_ready_for_query_status(&mut stream), b'I', "{col}");
                assert_eq!(committed_rows(&mut stream), "SELECT 1", "{col}");
            }
            Err(state) => {
                expect_error_response_with_sqlstate(&mut stream, state);
                assert_eq!(read_ready_for_query_status(&mut stream), b'I', "{col}");
                assert_eq!(committed_rows(&mut stream), "SELECT 0", "{col}");
            }
        }
    }
}

/// COMMIT の後の autocommit で、BEGIN の前に Parse した文が `DROP COLUMN k` の後の `k` を指す。Bind は成功し、Execute が
/// `42703` で `I` に戻り、行を書かない。PG17 は Bind で `42703` にするため、SQLSTATE は一致し段だけが違う
/// （Issue #3824 の意図的な差。理由は設計記録）。
// intentional: docs/design/explicit-transaction.md
#[test]
fn autocommit_after_commit_dropped_column_fails_at_execute_with_42703() {
    let (mut stream, _guard) = connect();
    expect_tag(&mut stream, CREATE, "CREATE TABLE", b'I');
    ext_parse(&mut stream, "s", &insert_sql("k"));
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(
        &mut stream,
        "ALTER TABLE t DROP COLUMN k;",
        "ALTER TABLE",
        b'T',
    );
    expect_tag(&mut stream, "COMMIT;", "COMMIT", b'I');
    send_bind_values(&mut stream, "s", &["2", "x"]);
    send_length_prefixed_message(&mut stream, b'E', &execute_body("", 0));
    send_sync(&mut stream);
    let (kind, _) = read_message(&mut stream);
    assert_eq!(kind, b'2', "BindComplete");
    expect_error_response_with_sqlstate(&mut stream, "42703");
    assert_eq!(read_ready_for_query_status(&mut stream), b'I');
    assert_eq!(committed_rows(&mut stream), "SELECT 0");
}

/// Tx の中: 消えた列を指す文の Bind・Describe(S) は、足し直し無しなら `42703`、同名を BIGINT で足し直した形なら
/// `42804`（Bind は PG17 と一致。Describe(S) は PG17 が成功する意図的な差）。Sync の後は `E`、`ROLLBACK TO` で `T` に戻り、
/// 戻した Tx で書いた行だけが確定する（拒否した文の部分適用は無い。Issue #3824）。
// intentional: docs/design/explicit-transaction.md
#[test]
fn vanished_column_in_a_transaction_is_42703_or_42804_and_rollback_to_recovers() {
    for describe in [false, true] {
        for readd in [false, true] {
            let label = format!("describe={describe}/readd={readd}");
            let (mut stream, _guard) = connect();
            expect_tag(&mut stream, CREATE, "CREATE TABLE", b'I');
            expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
            expect_tag(&mut stream, "SAVEPOINT sp;", "SAVEPOINT", b'T');
            ext_parse(&mut stream, "s", &insert_sql("k"));
            expect_tag(
                &mut stream,
                "ALTER TABLE t DROP COLUMN k;",
                "ALTER TABLE",
                b'T',
            );
            if readd {
                expect_tag(
                    &mut stream,
                    "ALTER TABLE t ADD COLUMN k BIGINT;",
                    "ALTER TABLE",
                    b'T',
                );
            }
            if describe {
                send_describe_statement(&mut stream, "s");
            } else {
                send_bind_values(&mut stream, "s", &["2", "x"]);
            }
            send_sync(&mut stream);
            expect_error_response_with_sqlstate(&mut stream, if readd { "42804" } else { "42703" });
            assert_eq!(read_ready_for_query_status(&mut stream), b'E', "{label}");
            expect_tag(&mut stream, "ROLLBACK TO sp;", "ROLLBACK", b'T');
            expect_tag(
                &mut stream,
                "INSERT INTO t (id, ni) VALUES (7, 70) USING OPERATION_ID 'after';",
                "INSERT 0 1",
                b'T',
            );
            expect_tag(&mut stream, "COMMIT;", "COMMIT", b'I');
            assert_eq!(committed_rows(&mut stream), "SELECT 1", "{label}");
        }
    }
}
