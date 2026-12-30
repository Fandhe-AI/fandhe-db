//! 条件・集計の引数の整数の算術（Issue #4647）が、簡易クエリと拡張クエリで同じ行と型 OID を返すことを
//! 実際の wire 経路で確かめる結合テスト（ポインタ: SQL-24・SQL-42・SQL-57・WIRE-11・WIRE-13）。
//! 期待する OID と値は PostgreSQL 17 の実測。

use crate::common;
use crate::temp_db;

use std::sync::Arc;

use engine::catalog::{ColumnDef, ColumnType, TableSchema};
use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::storage::{Storage, Visibility};

use common::*;

const INT4: i32 = 23;
const INT8: i32 = 20;
const NUMERIC: i32 = 1700;
const FLOAT8: i32 = 701;

fn new_core() -> (Arc<EngineCore>, temp_db::CleanupGuard) {
    let path = temp_db::unique_db_path("wire-sql4647");
    let guard = temp_db::CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    storage
        .create_table(&TableSchema::new(
            "t",
            vec![
                ColumnDef::new("a", ColumnType::Integer, true),
                ColumnDef::new("b", ColumnType::BigInt, true),
                ColumnDef::new("d", ColumnType::Double, true),
            ],
        ))
        .expect("create table");
    let core = Arc::new(EngineCore::from_storage(
        storage,
        Box::new(CpuScalarProvider),
    ));
    // `tenant-b` の行は 0 除算の種。`tenant-a` の応答に影響してはならない。
    for (tenant, id, v) in [
        ("tenant-a", 1, 3),
        ("tenant-a", 2, 2),
        ("tenant-a", 3, -3),
        ("tenant-b", 4, 0),
    ] {
        let ctx = PolicyContext::with_visibilities(tenant, [Visibility::Private]).expect("tenant");
        core.execute_insert_sql(
            &ctx,
            &format!(
                "INSERT INTO t (id, a, b, d) VALUES ({id}, {v}, {v}, {v}) \
                 USING OPERATION_ID 'seed-{id}'"
            ),
        )
        .expect("seed");
    }
    (core, guard)
}

/// 応答を同期点まで読み、(列の OID, 行のテキスト値, 最初の SQLSTATE) にまとめる。
fn collect(s: &mut std::net::TcpStream) -> (Vec<i32>, Vec<Vec<String>>, Option<String>) {
    let (mut oids, mut rows, mut code) = (Vec::new(), Vec::new(), None);
    loop {
        let (kind, body) = read_message(s);
        match kind {
            b'T' => {
                let mut rest = &body[2..];
                while !rest.is_empty() {
                    let name_end = rest.iter().position(|b| *b == 0).expect("column name") + 1;
                    let oid = &rest[name_end + 6..name_end + 10];
                    oids.push(i32::from_be_bytes(oid.try_into().expect("oid")));
                    rest = &rest[name_end + 18..];
                }
            }
            b'D' => {
                let mut row = Vec::new();
                let mut rest = &body[2..];
                while !rest.is_empty() {
                    let len = i32::from_be_bytes(rest[..4].try_into().expect("len"));
                    let end = 4 + usize::try_from(len).unwrap_or(0);
                    row.push(String::from_utf8_lossy(&rest[4..end]).into_owned());
                    rest = &rest[end..];
                }
                rows.push(row);
            }
            b'E' => {
                let text = String::from_utf8_lossy(&body).into_owned();
                code = text
                    .split('\0')
                    .find_map(|f| f.strip_prefix('C').map(str::to_string));
            }
            b'Z' => return (oids, rows, code),
            _ => {}
        }
    }
}

#[test]
fn simple_and_extended_queries_agree_on_rows_types_and_errors() {
    let (core, _g) = new_core();
    let users = write_user_store_file(&[("alice", "tenant-a", "correct-horse")]);
    let addr = spawn_server_with_engine(&users, core);
    let mut s = authenticate_to_ready_for_query(addr, "alice", "correct-horse");

    type Case = (
        &'static str,
        &'static [i32],
        &'static [&'static [&'static str]],
        Option<&'static str>,
    );
    let cases: [Case; 8] = [
        (
            "SELECT a FROM t WHERE a / 2 = 1 ORDER BY a",
            &[INT4],
            &[&["2"], &["3"]],
            None,
        ),
        (
            "SELECT sum(a / 2), sum(b / 2), avg(a / 2), min(a / 2), sum(d / 2) FROM t",
            // `bigint` の式の集計は倍精度のまま（PostgreSQL 17 は numeric。tracked: #4647）。
            &[INT8, FLOAT8, NUMERIC, INT4, FLOAT8],
            &[&["1", "1", "0.33333333333333333333", "-1", "1"]],
            None,
        ),
        (
            "SELECT count(*) FILTER (WHERE a / 2 = 1) FROM t",
            &[INT8],
            &[&["2"]],
            None,
        ),
        (
            "SELECT a FROM t GROUP BY a HAVING sum(a) / 2 = 1 ORDER BY a",
            &[INT4],
            &[&["2"], &["3"]],
            None,
        ),
        (
            "SELECT a FROM t WHERE 6 / a = 2 ORDER BY a",
            &[INT4],
            &[&["3"]],
            None,
        ),
        ("SELECT a FROM t WHERE a / 0 = 1", &[], &[], Some("22012")),
        (
            "SELECT a FROM t WHERE a + 2147483647 > 0",
            &[],
            &[],
            Some("22003"),
        ),
        ("SELECT sum(a * 2147483647) FROM t", &[], &[], Some("22003")),
    ];
    for (sql, oids, rows, code) in cases {
        send_simple_query(&mut s, sql);
        let simple = collect(&mut s);
        send_length_prefixed_message(&mut s, b'P', &parse_body("", sql, 0));
        send_length_prefixed_message(&mut s, b'B', &[0u8; 8]);
        send_length_prefixed_message(&mut s, b'D', b"P\0");
        send_length_prefixed_message(&mut s, b'E', &execute_body("", 0));
        send_length_prefixed_message(&mut s, b'S', b"");
        let extended = collect(&mut s);
        for (protocol, got) in [("simple", &simple), ("extended", &extended)] {
            assert_eq!(got.1, rows, "{protocol}: {sql}");
            assert_eq!(got.2.as_deref(), code, "{protocol}: {sql}");
            if code.is_none() {
                assert_eq!(got.0, oids, "{protocol}: {sql}");
            }
        }
    }
}
