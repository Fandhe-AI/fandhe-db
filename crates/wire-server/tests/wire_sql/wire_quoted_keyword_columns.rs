//! 引用付きの列 `"null"` を式の中で列参照として読むことの、簡易・拡張クエリでの確認
//! （SQL-25・SQL-26・Issue #4620）。期待値は PostgreSQL 17 の結果。

use std::net::TcpStream;
use std::sync::Arc;

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::storage::Storage;

use crate::common;
use crate::temp_db;
use common::*;

const CASES: [(&str, &[&str]); 3] = [
    (
        r#"SELECT coalesce("null", 'z') FROM qk ORDER BY n"#,
        &["n1", "n2", "z"],
    ),
    (
        r#"SELECT CASE WHEN n < 3 THEN "null" ELSE 'z' END FROM qk ORDER BY n"#,
        &["n1", "n2", "z"],
    ),
    (
        r#"WITH c AS (SELECT DISTINCT ON (coalesce("null", 'z')) n FROM qk) SELECT n FROM c ORDER BY n"#,
        &["1", "2", "3"],
    ),
];

/// `ReadyForQuery` まで読み、各行の 1 列目を返す（`ErrorResponse` は失敗）。
fn first_cells(s: &mut TcpStream, sql: &str) -> Vec<String> {
    let mut cells = Vec::new();
    loop {
        let (ty, body) = read_message(s);
        match ty {
            b'D' => {
                // 列数（2 バイト）・長さ（4 バイト）・値。NULL は長さ -1。
                let len = body
                    .get(2..6)
                    .and_then(|b| <[u8; 4]>::try_from(b).ok())
                    .map(i32::from_be_bytes)
                    .expect("length");
                let value = usize::try_from(len)
                    .ok()
                    .and_then(|len| body.get(6..6 + len));
                cells.push(value.map_or_else(
                    || "-".to_string(),
                    |v| String::from_utf8_lossy(v).into_owned(),
                ));
            }
            b'E' => panic!("{sql}: {}", String::from_utf8_lossy(&body)),
            b'Z' => return cells,
            _ => {}
        }
    }
}

#[test]
fn quoted_null_column_is_read_as_a_column_in_both_protocols() {
    let path = temp_db::unique_db_path("wire-sql4620");
    let _guard = temp_db::CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    let core = Arc::new(EngineCore::from_storage(
        storage,
        Box::new(CpuScalarProvider),
    ));
    let users = write_user_store_file(&[("alice", "tenant-a", "pw-alice")]);
    let addr = spawn_server_with_engine_ddl_users(&users, core, &["alice"]);
    let mut s = authenticate_to_ready_for_query(addr, "alice", "pw-alice");
    for sql in [
        r#"CREATE TABLE qk (n int PRIMARY KEY, "null" text)"#,
        "INSERT INTO qk (n, \"null\") VALUES (1, 'n1'), (2, 'n2'), (3, NULL) USING OPERATION_ID 'w-4620'",
    ] {
        send_simple_query(&mut s, sql);
        first_cells(&mut s, sql);
    }
    for (sql, want) in CASES {
        send_simple_query(&mut s, sql);
        assert_eq!(first_cells(&mut s, sql), want, "simple: {sql}");

        let mut parse = vec![0u8];
        parse.extend_from_slice(sql.as_bytes());
        parse.extend_from_slice(&[0, 0, 0]);
        send_length_prefixed_message(&mut s, b'P', &parse);
        send_length_prefixed_message(&mut s, b'B', &[0, 0, 0, 0, 0, 0, 0, 0]);
        send_length_prefixed_message(&mut s, b'E', &[0, 0, 0, 0, 0]);
        send_length_prefixed_message(&mut s, b'S', &[]);
        assert_eq!(first_cells(&mut s, sql), want, "extended: {sql}");
    }

    // 引用付きの語の表名と別名を使う DML を、拡張クエリのパラメータ付きで実行する。
    let sql = r#"CREATE TABLE "true" (id int PRIMARY KEY, v int)"#;
    send_simple_query(&mut s, sql);
    first_cells(&mut s, sql);
    let sql = r#"INSERT INTO "true" (id, v) VALUES (1, 0) USING OPERATION_ID 'w-4620-t'"#;
    send_simple_query(&mut s, sql);
    first_cells(&mut s, sql);
    let sql = r#"UPDATE "true" x SET v = $1 WHERE x.id = $2 USING OPERATION_ID 'w-4620-u'"#;
    let mut parse = vec![0u8];
    parse.extend_from_slice(sql.as_bytes());
    parse.extend_from_slice(&[0, 0, 0]);
    send_length_prefixed_message(&mut s, b'P', &parse);
    // 無名ポータル・テキスト形式の値 2 個（`7` と `1`）。
    let mut bind = vec![0u8, 0, 0, 0, 0, 2];
    for value in [b"7", b"1"] {
        bind.extend_from_slice(&1i32.to_be_bytes());
        bind.extend_from_slice(value);
    }
    bind.extend_from_slice(&[0, 0]);
    send_length_prefixed_message(&mut s, b'B', &bind);
    send_length_prefixed_message(&mut s, b'E', &[0, 0, 0, 0, 0]);
    send_length_prefixed_message(&mut s, b'S', &[]);
    first_cells(&mut s, sql);
    let sql = r#"SELECT v FROM "true""#;
    send_simple_query(&mut s, sql);
    assert_eq!(first_cells(&mut s, sql), ["7"]);
}
