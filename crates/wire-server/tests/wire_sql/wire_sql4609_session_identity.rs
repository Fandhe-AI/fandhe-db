//! 裸の `current_user` 等を wire 越しに固定する（SQL-39 のポインタ。Issue #4609）。
//! 列名・型 OID が公告され、値が認証ユーザー名になり、引用付きの列は列のまま読まれること。

use crate::common;
use crate::temp_db;

use std::net::TcpStream;
use std::sync::Arc;

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::storage::Storage;

use common::*;

const TEXT_OID: i32 = 25;

fn setup() -> (TcpStream, temp_db::CleanupGuard) {
    let path = temp_db::unique_db_path("sql4609-identity-wire");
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

fn simple(stream: &mut TcpStream, sql: &str) {
    send_simple_query(stream, sql);
    loop {
        match read_message(stream) {
            (b'Z', _) => return,
            (b'E', body) => panic!("{sql}: {:?}", String::from_utf8_lossy(&body)),
            _ => {}
        }
    }
}

/// `s` を Describe(S)・Bind・Describe(P)・Execute して、RowDescription の列名と型 OID・1 行目の値を返す。
fn describe_and_execute(stream: &mut TcpStream) -> (Vec<(String, i32)>, Vec<Option<String>>) {
    send_length_prefixed_message(stream, b'D', b"Ss\0");
    send_length_prefixed_message(stream, b'B', &bind_body("", "s"));
    send_length_prefixed_message(stream, b'D', b"P\0");
    send_length_prefixed_message(stream, b'E', &execute_body("", 0));
    send_length_prefixed_message(stream, b'S', &[]);
    assert_eq!(read_message(stream).0, b't', "ParameterDescription");
    let columns = read_row_description_with_oids(stream);
    assert_eq!(read_message(stream).0, b'2', "BindComplete");
    assert_eq!(read_row_description_with_oids(stream), columns, "portal");
    let row = read_data_row(stream);
    let _ = read_command_complete(stream);
    read_ready_for_query(stream);
    (columns, row)
}

#[test]
fn extended_and_simple_queries_return_the_authenticated_user() {
    let (mut alice, _g) = setup();
    for sql in [
        "CREATE TABLE n (id BIGINT PRIMARY KEY, \"user\" TEXT);",
        "INSERT INTO n (id, \"user\") VALUES (1, 'stored') USING OPERATION_ID 'op-1';",
    ] {
        simple(&mut alice, sql);
    }
    let query = "SELECT current_user, \"user\" FROM n WHERE session_user = 'alice'";
    send_length_prefixed_message(&mut alice, b'P', &parse_body("s", query, 0));
    send_length_prefixed_message(&mut alice, b'S', &[]);
    assert_eq!(read_message(&mut alice).0, b'1', "ParseComplete");
    read_ready_for_query(&mut alice);
    assert_eq!(
        describe_and_execute(&mut alice),
        (
            vec![
                ("current_user".to_string(), TEXT_OID),
                ("user".to_string(), TEXT_OID),
            ],
            vec![Some("alice".to_string()), Some("stored".to_string())],
        )
    );
    send_simple_query(&mut alice, "SELECT user, current_catalog FROM n;");
    assert_eq!(
        read_row_description_with_oids(&mut alice),
        vec![
            ("user".to_string(), TEXT_OID),
            ("current_catalog".to_string(), TEXT_OID),
        ]
    );
    assert_eq!(
        read_data_row(&mut alice),
        vec![Some("alice".to_string()), Some("fandhe_db".to_string())]
    );
    let _ = read_command_complete(&mut alice);
    read_ready_for_query(&mut alice);
    // 拡張クエリの Parse も、引用付きの列名を列のまま受理する。
    for (name, sql) in [
        ("c1", "COPY n (\"user\") TO STDOUT"),
        ("c2", "COPY (SELECT \"user\" FROM n) TO STDOUT"),
    ] {
        send_length_prefixed_message(&mut alice, b'P', &parse_body(name, sql, 0));
        send_length_prefixed_message(&mut alice, b'S', &[]);
        assert_eq!(read_message(&mut alice).0, b'1', "{sql}");
        read_ready_for_query(&mut alice);
    }
    assert_eq!(
        collect(&mut alice, "COPY (SELECT \"user\" FROM n) TO STDOUT;"),
        vec!["d:stored\n".to_string()]
    );
}

/// 準備済みの `INSERT` は Describe の仮の値ではなく実行時の認証ユーザー名を書き、JOIN の
/// 選択リストの語は列名と型 OID を公告する。
#[test]
fn prepared_insert_and_join_return_the_authenticated_user() {
    let (mut alice, _g) = setup();
    for sql in [
        "CREATE TABLE n (id BIGINT PRIMARY KEY, \"user\" TEXT);",
        "CREATE TABLE m (k BIGINT PRIMARY KEY);",
        "INSERT INTO m (k) VALUES (1) USING OPERATION_ID 'op-m';",
    ] {
        simple(&mut alice, sql);
    }
    let insert = "INSERT INTO n (id, \"user\") VALUES (1, user) USING OPERATION_ID 'op-p'";
    send_length_prefixed_message(&mut alice, b'P', &parse_body("i", insert, 0));
    send_length_prefixed_message(&mut alice, b'D', b"Si\0");
    send_length_prefixed_message(&mut alice, b'B', &bind_body("", "i"));
    send_length_prefixed_message(&mut alice, b'E', &execute_body("", 0));
    send_length_prefixed_message(&mut alice, b'S', &[]);
    loop {
        match read_message(&mut alice) {
            (b'Z', _) => break,
            (b'E', body) => panic!("{:?}", String::from_utf8_lossy(&body)),
            _ => {}
        }
    }
    let query = "SELECT user, id FROM n JOIN m ON n.id = m.k WHERE \"user\" = current_user";
    send_length_prefixed_message(&mut alice, b'P', &parse_body("s", query, 0));
    send_length_prefixed_message(&mut alice, b'S', &[]);
    assert_eq!(read_message(&mut alice).0, b'1', "ParseComplete");
    read_ready_for_query(&mut alice);
    let (columns, row) = describe_and_execute(&mut alice);
    assert_eq!(columns.first(), Some(&("user".to_string(), TEXT_OID)));
    assert_eq!(row.first(), Some(&Some("alice".to_string())));
}

/// 簡易クエリを流して、`ReadyForQuery` までのエラー以外の本体（`CopyData` と `DataRow`）を集める。
fn collect(stream: &mut TcpStream, sql: &str) -> Vec<String> {
    send_simple_query(stream, sql);
    let mut out = Vec::new();
    loop {
        match read_message(stream) {
            (b'Z', _) => return out,
            (b'E', body) => panic!("{sql}: {:?}", String::from_utf8_lossy(&body)),
            (tag @ (b'd' | b'D'), body) => out.push(format!(
                "{}:{}",
                char::from(tag),
                String::from_utf8_lossy(&body)
            )),
            _ => {}
        }
    }
}
