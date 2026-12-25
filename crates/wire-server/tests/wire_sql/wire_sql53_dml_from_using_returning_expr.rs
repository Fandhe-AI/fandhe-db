//! `UPDATE ... FROM`／`DELETE ... USING` の `RETURNING` の式が FROM／USING 側の列を参照する形
//! （SQL-53・Issue #3557）の pg wire 結合テスト。
//!
//! 簡易クエリ（末尾 `;` 付きを含む）の RowDescription（列名・型 OID）・DataRow・`UPDATE n`／`DELETE n`、
//! 拡張クエリの Describe（文）と Execute が同じ列・行を返すこと、名前解決の失敗が ErrorResponse になり
//! ReadyForQuery の状態が正しいことを固定する。
//! サーバーはポート 0・一意な一時ディレクトリで独立させ、時間計測は使わない。

use crate::common;

use crate::temp_db;

use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::mode::SessionState;
use engine::storage::Storage;

use common::*;

const UPDATE_EXPR: &str = "UPDATE t SET v = 0 FROM s WHERE t.k = s.k \
     RETURNING lower(s.name), s.v + 1 AS w, s.v + 1";
const DELETE_EXPR: &str = "DELETE FROM t USING s WHERE t.k = s.k RETURNING upper(s.name) AS u";

fn start() -> (SocketAddr, temp_db::CleanupGuard) {
    let path = temp_db::unique_db_path("wire-sql53-returning-expr");
    let guard = temp_db::CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    let core = Arc::new(EngineCore::from_storage(
        storage,
        Box::new(CpuScalarProvider),
    ));
    let mut s = SessionState::default();
    s.allow_ddl();
    let ctx = PolicyContext::with_visibilities(
        "tenant-a",
        [
            engine::storage::Visibility::Public,
            engine::storage::Visibility::Private,
        ],
    )
    .expect("tenant");
    for sql in [
        "CREATE TABLE t (k BIGINT PRIMARY KEY, v BIGINT)",
        "CREATE TABLE s (k BIGINT PRIMARY KEY, v BIGINT, name TEXT)",
        "INSERT INTO t (k, v) VALUES (1, 10)",
        "INSERT INTO s (k, v, name) VALUES (1, 100, 'Abc')",
    ] {
        core.execute_sql_in_session(&ctx, &mut s, sql)
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    let users_path = write_user_store_file(&[("alice", "tenant-a", "correct-horse")]);
    let addr = spawn_server_with_engine(&users_path, core);
    (addr, guard)
}

fn client(addr: SocketAddr) -> TcpStream {
    authenticate_to_ready_for_query(addr, "alice", "correct-horse")
}

fn value_of_t(s: &mut TcpStream) -> String {
    send_simple_query(s, "SELECT v FROM t");
    read_row_description(s);
    let row = read_data_row(s);
    let _tag = read_command_complete(s);
    read_ready_for_query(s);
    row.first().cloned().flatten().expect("v")
}

fn send_sync(s: &mut TcpStream) {
    send_length_prefixed_message(s, b'S', &[]);
}

/// 拡張クエリの 1 往復の結果（受信したメッセージ種別の列・最後の CommandComplete のタグ・ErrorResponse の
/// SQLSTATE・最後の ReadyForQuery の状態）。
struct Round {
    types: Vec<u8>,
    tag: Option<String>,
    code: Option<String>,
    status: u8,
}

fn read_round(s: &mut TcpStream) -> Round {
    let mut r = Round {
        types: Vec::new(),
        tag: None,
        code: None,
        status: 0,
    };
    loop {
        let (ty, body) = read_message(s);
        r.types.push(ty);
        match ty {
            b'E' => {
                let text = String::from_utf8_lossy(&body).to_string();
                r.code = text
                    .split('\0')
                    .find_map(|f| f.strip_prefix('C').map(str::to_string));
            }
            b'C' => {
                r.tag = Some(
                    String::from_utf8_lossy(&body)
                        .trim_end_matches('\0')
                        .to_string(),
                );
            }
            b'Z' => {
                r.status = body.first().copied().unwrap_or(0);
                return r;
            }
            _ => {}
        }
    }
}

// 簡易クエリ: 末尾 `;` 付きの単独送信も同じ。列名・型 OID・DataRow・`UPDATE 1`・ReadyForQuery `I`。
#[test]
fn simple_query_returns_expression_rows_and_tags() {
    let (addr, _g) = start();
    let mut s = client(addr);
    send_simple_query(&mut s, &format!("{UPDATE_EXPR};"));
    let (cols, oids): (Vec<_>, Vec<_>) = read_row_description_with_oids(&mut s).into_iter().unzip();
    assert_eq!(cols, ["lower", "w", "?column?"]);
    assert_eq!(oids, [25, 20, 20]);
    assert_eq!(
        read_data_row(&mut s),
        [
            Some("abc".to_string()),
            Some("101".to_string()),
            Some("101".to_string())
        ]
    );
    assert_eq!(read_command_complete(&mut s), "UPDATE 1");
    assert_eq!(read_ready_for_query_status(&mut s), b'I');
    assert_eq!(value_of_t(&mut s), "0");

    send_simple_query(&mut s, &format!("{DELETE_EXPR};"));
    assert_eq!(read_row_description(&mut s), ["u"]);
    assert_eq!(read_data_row(&mut s), [Some("ABC".to_string())]);
    assert_eq!(read_command_complete(&mut s), "DELETE 1");
    assert_eq!(read_ready_for_query_status(&mut s), b'I');
}

// 拡張クエリ: Describe（文）は Execute と同じ列を返し、Execute は DataRow と `UPDATE 1` を返す。
#[test]
fn extended_query_describes_and_executes_expression_returning() {
    let (addr, _g) = start();
    let mut s = client(addr);
    send_length_prefixed_message(&mut s, b'P', &parse_body("u1", UPDATE_EXPR, 0));
    let mut describe = vec![b'S'];
    describe.extend_from_slice(b"u1\0");
    send_length_prefixed_message(&mut s, b'D', &describe);
    send_sync(&mut s);
    let r = read_round(&mut s);
    assert_eq!(r.code, None);
    assert_eq!(r.types, [b'1', b't', b'T', b'Z']);
    assert_eq!(value_of_t(&mut s), "10");

    send_length_prefixed_message(&mut s, b'B', &bind_body("p1", "u1"));
    send_length_prefixed_message(&mut s, b'E', &execute_body("p1", 0));
    send_sync(&mut s);
    let r = read_round(&mut s);
    assert_eq!(r.code, None);
    assert_eq!(r.types, [b'2', b'D', b'C', b'Z']);
    assert_eq!(r.tag.as_deref(), Some("UPDATE 1"));
    assert_eq!(value_of_t(&mut s), "0");
}

// 名前解決の失敗は ErrorResponse になり、ReadyForQuery の状態が正しい（autocommit は `I`、明示 Tx は `E`）。
#[test]
fn name_resolution_errors_return_an_error_and_a_correct_ready_status() {
    let (addr, _g) = start();
    let mut s = client(addr);
    for (sql, code) in [
        (
            "DELETE FROM t USING s WHERE t.k = s.k RETURNING lower(s.nope)",
            "42703",
        ),
        (
            "DELETE FROM t USING s WHERE t.k = s.k RETURNING lower(z.name)",
            "42P01",
        ),
        (
            "DELETE FROM t USING s WHERE t.k = s.k RETURNING v + 1",
            "42702",
        ),
    ] {
        send_simple_query(&mut s, sql);
        expect_error_response_with_sqlstate(&mut s, code);
        assert_eq!(read_ready_for_query_status(&mut s), b'I', "{sql}");
        assert_eq!(value_of_t(&mut s), "10", "{sql}");
    }
    send_simple_query(&mut s, "BEGIN");
    assert_eq!(read_command_complete(&mut s), "BEGIN");
    read_ready_for_query(&mut s);
    send_simple_query(
        &mut s,
        "DELETE FROM t USING s WHERE t.k = s.k RETURNING lower(s.nope)",
    );
    expect_error_response_with_sqlstate(&mut s, "42703");
    assert_eq!(read_ready_for_query_status(&mut s), b'E');
    send_simple_query(&mut s, "ROLLBACK");
    assert_eq!(read_command_complete(&mut s), "ROLLBACK");
    read_ready_for_query(&mut s);
}

fn start_vector() -> (SocketAddr, temp_db::CleanupGuard) {
    let path = temp_db::unique_db_path("wire-sql4588-returning-vector");
    let guard = temp_db::CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    let core = Arc::new(EngineCore::from_storage(
        storage,
        Box::new(CpuScalarProvider),
    ));
    let mut s = SessionState::default();
    s.allow_ddl();
    let ctx = PolicyContext::with_visibilities(
        "tenant-a",
        [
            engine::storage::Visibility::Public,
            engine::storage::Visibility::Private,
        ],
    )
    .expect("tenant");
    for sql in [
        "CREATE TABLE t (k BIGINT PRIMARY KEY, v BIGINT)",
        "CREATE TABLE sv (k BIGINT PRIMARY KEY, embedding VECTOR(3))",
        "CREATE TABLE si (k BIGINT PRIMARY KEY, i INT8VEC(3))",
        "CREATE TABLE sb (k BIGINT PRIMARY KEY, b BIT(4))",
        "INSERT INTO t (k, v) VALUES (1, 10)",
        "INSERT INTO sv (k, embedding) VALUES (1, '[1,2,2]')",
        "INSERT INTO si (k, i) VALUES (1, '[1,2,3]')",
        "INSERT INTO sb (k, b) VALUES (1, '1010')",
    ] {
        core.execute_sql_in_session(&ctx, &mut s, sql)
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    let users_path = write_user_store_file(&[("alice", "tenant-a", "correct-horse")]);
    let addr = spawn_server_with_engine(&users_path, core);
    (addr, guard)
}

const VECTOR_EXPR: &str = "UPDATE t SET v = 0 FROM sv AS a, si AS c, sb AS d \
     WHERE t.k = a.k AND t.k = c.k AND t.k = d.k \
     RETURNING vector_dims(a.embedding), binary_quantize(a.embedding), c.i <-> '[1,2,3]' AS dist, \
     d.b <~> '1111'";

// VECTOR・INT8VEC・BIT の source を読む式（Issue #4588）。簡易クエリの型 OID・DataRow と、拡張クエリの
// Describe／Execute の一致、拒否時の ErrorResponse と ReadyForQuery の状態を固定する。
// intentional: docs/design/sql-returning.md
#[test]
fn vector_and_bit_source_expressions_over_both_protocols() {
    let (addr, _g) = start_vector();
    let mut s = client(addr);
    send_simple_query(&mut s, VECTOR_EXPR);
    let (cols, oids): (Vec<_>, Vec<_>) = read_row_description_with_oids(&mut s).into_iter().unzip();
    assert_eq!(
        cols,
        ["vector_dims", "binary_quantize", "dist", "hamming_distance"]
    );
    assert_eq!(oids, [23, 1560, 701, 701]);
    assert_eq!(
        read_data_row(&mut s),
        ["3", "111", "0", "2"].map(|v| Some(v.to_string()))
    );
    assert_eq!(read_command_complete(&mut s), "UPDATE 1");
    assert_eq!(read_ready_for_query_status(&mut s), b'I');

    send_simple_query(
        &mut s,
        "MERGE INTO t USING sv AS a ON t.k = a.k WHEN MATCHED THEN UPDATE SET v = 0 \
         RETURNING vector_dims(a.embedding);",
    );
    assert_eq!(read_row_description(&mut s), ["vector_dims"]);
    assert_eq!(read_data_row(&mut s), [Some("3".to_string())]);
    assert_eq!(read_command_complete(&mut s), "MERGE 1");
    assert_eq!(read_ready_for_query_status(&mut s), b'I');

    send_length_prefixed_message(&mut s, b'P', &parse_body("v1", VECTOR_EXPR, 0));
    let mut describe = vec![b'S'];
    describe.extend_from_slice(b"v1\0");
    send_length_prefixed_message(&mut s, b'D', &describe);
    send_length_prefixed_message(&mut s, b'B', &bind_body("p1", "v1"));
    send_length_prefixed_message(&mut s, b'E', &execute_body("p1", 0));
    send_sync(&mut s);
    let r = read_round(&mut s);
    assert_eq!(r.code, None);
    assert_eq!(r.types, [b'1', b't', b'T', b'2', b'D', b'C', b'Z']);
    assert_eq!(r.tag.as_deref(), Some("UPDATE 1"));

    send_simple_query(
        &mut s,
        "DELETE FROM t USING sb AS d WHERE t.k = d.k RETURNING bit_length(d.b)",
    );
    expect_error_response_with_sqlstate(&mut s, "0A000");
    assert_eq!(read_ready_for_query_status(&mut s), b'I');
    assert_eq!(value_of_t(&mut s), "0");
}
