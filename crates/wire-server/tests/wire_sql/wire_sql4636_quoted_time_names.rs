//! 引用付きの日時の語の名前を wire 越しに固定する（SQL-37 のポインタ。Issue #4636）。
//! 集合演算の枝・`MERGE` の元表の解決・SCHEMA 配下の作成を、簡易と拡張クエリの両方で確かめる。

use crate::common;
use crate::temp_db;

use std::net::TcpStream;
use std::sync::Arc;

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::storage::Storage;

use common::*;

const NAMES: [&str; 5] = [
    "current_date",
    "current_time",
    "current_timestamp",
    "localtime",
    "localtimestamp",
];

fn setup(label: &str) -> (TcpStream, temp_db::CleanupGuard) {
    let path = temp_db::unique_db_path(label);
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

/// `ReadyForQuery` までの `DataRow` の先頭列を集める。エラー応答は失敗にする。
fn rows_until_ready(stream: &mut TcpStream, sql: &str) -> Vec<String> {
    let mut out = Vec::new();
    loop {
        match read_message(stream) {
            (b'Z', _) => return out,
            (b'E', body) => panic!("{sql}: {:?}", String::from_utf8_lossy(&body)),
            // 列数(2)・長さ(4) の後が先頭列の値。
            (b'D', body) => {
                out.push(String::from_utf8_lossy(body.get(6..).unwrap_or_default()).into())
            }
            _ => {}
        }
    }
}

fn run(stream: &mut TcpStream, sql: &str, extended: bool) -> Vec<String> {
    if extended {
        send_length_prefixed_message(stream, b'P', &parse_body("", sql, 0));
        send_length_prefixed_message(stream, b'D', b"S\0");
        send_length_prefixed_message(stream, b'B', &bind_body("", ""));
        send_length_prefixed_message(stream, b'E', &execute_body("", 0));
        send_length_prefixed_message(stream, b'S', &[]);
    } else {
        send_simple_query(stream, sql);
    }
    rows_until_ready(stream, sql)
}

#[test]
fn quoted_time_names_match_ordinary_names() {
    for name in NAMES {
        for extended in [false, true] {
            let (mut c, _g) = setup(&format!("sql4636-wire-{name}-{extended}"));
            let q = format!("\"{name}\"");
            let mut go = |sql: &str| run(&mut c, &sql.replace("{n}", &q), extended);
            go("CREATE TABLE c (id BIGINT PRIMARY KEY, {n} TEXT)");
            go("INSERT INTO c (id, {n}) VALUES (1, 'x'), (2, 'y') USING OPERATION_ID 'o1'");
            assert_eq!(
                go("SELECT max({n}) FROM c UNION ALL SELECT max({n}) FROM c"),
                ["y", "y"],
                "{name} extended={extended}"
            );

            go("CREATE TABLE src (id BIGINT PRIMARY KEY, x TEXT)");
            go("INSERT INTO src (id, x) VALUES (1, 'public') USING OPERATION_ID 'o2'");
            go("CREATE SCHEMA s");
            go("SET search_path TO s, public");
            go("CREATE TABLE src (id BIGINT PRIMARY KEY, x TEXT)");
            go("INSERT INTO src (id, x) VALUES (1, 'schema') USING OPERATION_ID 'o3'");
            go("CREATE TABLE {n} (id BIGINT PRIMARY KEY, x TEXT)");
            go("INSERT INTO {n} (id, x) VALUES (1, 'a') USING OPERATION_ID 'o4'");
            go("MERGE INTO {n} AS u USING src ON u.id = src.id \
                WHEN MATCHED THEN UPDATE SET x = src.x USING OPERATION_ID 'o5'");
            assert_eq!(
                go(&format!("SELECT x FROM s.{name}")),
                ["schema"],
                "{name} extended={extended}"
            );
        }
    }
}
