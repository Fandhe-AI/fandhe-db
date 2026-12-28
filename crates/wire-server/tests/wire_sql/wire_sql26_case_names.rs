//! `AS` の無い `CASE` の既定列名（SQL-26。Issue #4608）を、簡易クエリと拡張クエリの Describe
//! （statement・portal）・実行で固定する層 A 結合テスト。列名は PostgreSQL 17 の実測の値。

use crate::common;

use crate::temp_db;

use std::net::TcpStream;
use std::sync::Arc;

use engine::catalog::{ColumnDef, ColumnType, TableSchema};
use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::mode::SessionState;
use engine::storage::{Storage, Visibility};

use common::*;

fn connect() -> (TcpStream, temp_db::CleanupGuard) {
    let path = temp_db::unique_db_path("wire-sql26-case-names");
    let guard = temp_db::CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    storage
        .create_table(&TableSchema::new(
            "t",
            vec![
                ColumnDef::new("a", ColumnType::Integer, true),
                ColumnDef::new("u", ColumnType::Text, true),
            ],
        ))
        .expect("create table");
    let core = Arc::new(EngineCore::from_storage(
        storage,
        Box::new(CpuScalarProvider),
    ));
    // wire の利用者は DDL 権限を持たないため、シーケンスは engine 側で作る。
    let ctx =
        PolicyContext::with_visibilities("tenant-a", [Visibility::Public]).expect("valid tenant");
    let mut session = SessionState::default();
    session.allow_ddl();
    core.execute_sql_in_session(&ctx, &mut session, "CREATE SEQUENCE s")
        .expect("create sequence");
    let users_path = write_user_store_file(&[("alice", "tenant-a", "correct-horse")]);
    let addr = spawn_server_with_engine(&users_path, core);
    let mut stream = authenticate_to_ready_for_query(addr, "alice", "correct-horse");
    send_simple_query(
        &mut stream,
        "INSERT INTO t (id, a, u) VALUES (1, 5, 'x') USING OPERATION_ID 'seed'",
    );
    read_command_complete(&mut stream);
    read_ready_for_query(&mut stream);
    (stream, guard)
}

const CASES: &[(&str, &str)] = &[
    ("CASE WHEN id = 1 THEN 9 ELSE a END", "a"),
    ("CASE WHEN id = 1 THEN 9 END", "case"),
    ("CASE WHEN id = 1 THEN 9 ELSE abs(a) END", "abs"),
    (
        "CASE WHEN id = 1 THEN 9 ELSE coalesce(a, 0) END",
        "coalesce",
    ),
    ("CAST(CASE WHEN id = 1 THEN 'p' ELSE u END AS TEXT)", "u"),
    ("CAST(CASE WHEN id = 1 THEN 'p' END AS TEXT)", "text"),
    ("CASE a WHEN 1 THEN 0 ELSE id END", "id"),
    ("CASE WHEN id = 1 THEN 1 ELSE CAST(a AS BIGINT) END", "a"),
    ("CASE WHEN a = 1 THEN 0 ELSE nextval('s') END", "nextval"),
    (
        "CASE WHEN id = 1 THEN 0 ELSE CASE WHEN id = 2 THEN 1 ELSE a END END",
        "a",
    ),
    ("CASE WHEN id = 1 THEN 9 ELSE 5 END", "case"),
    ("CASE WHEN id = 1 THEN 9 ELSE a + 1 END", "case"),
    ("CASE WHEN id = 1 THEN 9 ELSE CAST(5 AS BIGINT) END", "case"),
];

fn row_description_names(body: &[u8]) -> Vec<String> {
    let count = i16::from_be_bytes([body[0], body[1]]) as usize;
    let mut pos = 2;
    let mut out = Vec::new();
    for _ in 0..count {
        let end = body[pos..].iter().position(|b| *b == 0).expect("nul") + pos;
        out.push(String::from_utf8(body[pos..end].to_vec()).expect("utf8"));
        pos = end + 19;
    }
    out
}

fn named(kind: u8, name: &str) -> Vec<u8> {
    let mut b = vec![kind];
    b.extend_from_slice(name.as_bytes());
    b.push(0);
    b
}

fn expect(stream: &mut TcpStream, kind: u8) -> Vec<u8> {
    let (k, body) = read_message(stream);
    assert_eq!(k, kind, "expected message {}", kind as char);
    body
}

#[test]
fn simple_query_names_follow_the_else_expression() {
    let (mut s, _g) = connect();
    for &(expr, want) in CASES {
        send_simple_query(&mut s, &format!("SELECT {expr} FROM t LIMIT 1"));
        let names: Vec<String> = read_row_description_with_types(&mut s)
            .into_iter()
            .map(|(name, _, _)| name)
            .collect();
        assert_eq!(names, [want], "{expr}");
        read_data_row(&mut s);
        read_command_complete(&mut s);
        read_ready_for_query(&mut s);
    }
}

#[test]
fn extended_describe_matches_the_simple_query_names() {
    let (mut s, _g) = connect();
    for (n, &(expr, want)) in CASES.iter().enumerate() {
        let statement = format!("s{n}");
        let sql = format!("SELECT {expr} FROM t LIMIT 1");
        send_length_prefixed_message(&mut s, b'P', &parse_body(&statement, &sql, 0));
        send_length_prefixed_message(&mut s, b'D', &named(b'S', &statement));
        send_length_prefixed_message(&mut s, b'S', b"");
        expect(&mut s, b'1');
        expect(&mut s, b't');
        assert_eq!(row_description_names(&expect(&mut s, b'T')), [want]);
        expect(&mut s, b'Z');

        send_length_prefixed_message(&mut s, b'B', &bind_body("", &statement));
        send_length_prefixed_message(&mut s, b'D', &named(b'P', ""));
        send_length_prefixed_message(&mut s, b'E', &execute_body("", 0));
        send_length_prefixed_message(&mut s, b'S', b"");
        expect(&mut s, b'2');
        assert_eq!(row_description_names(&expect(&mut s, b'T')), [want]);
        expect(&mut s, b'D');
        expect(&mut s, b'C');
        expect(&mut s, b'Z');
    }
}

/// `$n` を `ELSE` に置く形は、パラメータ位置の許可リストの外のため Parse で `42601` になる。
// intentional: docs/design/case-coalesce-nullif.md
#[test]
fn placeholder_in_else_is_rejected_at_parse() {
    let (mut s, _g) = connect();
    let sql = "SELECT CASE WHEN id = 1 THEN 9 ELSE $1 END FROM t LIMIT 1";
    send_length_prefixed_message(&mut s, b'P', &parse_body("p", sql, 0));
    send_length_prefixed_message(&mut s, b'S', b"");
    expect_error_response_with_sqlstate(&mut s, "42601");
    read_ready_for_query(&mut s);
}
