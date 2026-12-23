//! `OPERATOR(pg_catalog.~)` と `COLLATE pg_catalog.default`（Issue #4527。ポインタ: SQL-55・
//! WIRE-12）を、拡張クエリ（Parse・Describe・Bind・Execute）の実 wire 経路で固定する。

use crate::common;

use crate::temp_db;

use std::sync::Arc;

use engine::catalog::{ColumnDef, ColumnType, TableSchema};
use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::mode::SessionState;
use engine::storage::Storage;

use common::*;

type Stream = std::net::TcpStream;

const OID_TEXT: i32 = 25;

fn connect() -> (Stream, temp_db::CleanupGuard) {
    let path = temp_db::unique_db_path("wire-sql55-operator-syntax");
    let guard = temp_db::CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    storage
        .create_table(&TableSchema::new(
            "t",
            vec![ColumnDef::new("s", ColumnType::Text, true)],
        ))
        .expect("create table");
    let core = Arc::new(EngineCore::from_storage(
        storage,
        Box::new(CpuScalarProvider),
    ));
    let mut session = SessionState::default();
    for (id, s) in [(1, "abc"), (2, "xy")] {
        core.execute_sql_in_session(
            &PolicyContext::new("tenant-a").expect("tenant"),
            &mut session,
            &format!("INSERT INTO t (id, s) VALUES ({id}, '{s}') USING OPERATION_ID 'seed-{id}'"),
        )
        .expect("seed insert");
    }
    let users = write_user_store_file(&[("alice", "tenant-a", "correct-horse")]);
    let addr = spawn_server_with_engine(&users, core);
    (
        authenticate_to_ready_for_query(addr, "alice", "correct-horse"),
        guard,
    )
}

/// 名前なし文を Parse → Describe(S) → Bind → Execute → Sync し、
/// `(ParameterDescription の本体, DataRow 数, SQLSTATE)` を返す。
fn run(s: &mut Stream, sql: &str, value: Option<&str>) -> (Vec<u8>, usize, Option<String>) {
    send_length_prefixed_message(s, b'P', &parse_body("", sql, 0));
    send_length_prefixed_message(s, b'D', b"S\0");
    let mut bind = vec![0u8, 0, 0, 0];
    bind.extend_from_slice(&1i16.to_be_bytes());
    match value {
        None => bind.extend_from_slice(&(-1i32).to_be_bytes()),
        Some(v) => {
            bind.extend_from_slice(&i32::try_from(v.len()).expect("len").to_be_bytes());
            bind.extend_from_slice(v.as_bytes());
        }
    }
    bind.extend_from_slice(&0i16.to_be_bytes());
    send_length_prefixed_message(s, b'B', &bind);
    send_length_prefixed_message(s, b'E', b"\0\0\0\0\0");
    send_length_prefixed_message(s, b'S', b"");
    let (mut params, mut rows, mut sqlstate) = (Vec::new(), 0, None);
    loop {
        let (kind, body) = read_message(s);
        match kind {
            b't' => params = body,
            b'D' => rows += 1,
            b'E' if sqlstate.is_none() => {
                sqlstate = String::from_utf8_lossy(&body)
                    .split('\0')
                    .find_map(|f| f.strip_prefix('C').map(str::to_string));
            }
            b'Z' => return (params, rows, sqlstate),
            _ => {}
        }
    }
}

#[test]
fn qualified_regex_operator_accepts_text_parameter() {
    let (mut s, _guard) = connect();
    let mut one_text_param = 1i16.to_be_bytes().to_vec();
    one_text_param.extend_from_slice(&OID_TEXT.to_be_bytes());
    for sql in [
        "SELECT id FROM t WHERE s OPERATOR(pg_catalog.~) $1 LIMIT 5",
        "SELECT id FROM t WHERE s OPERATOR(pg_catalog.~) $1 COLLATE pg_catalog.default LIMIT 5",
    ] {
        assert_eq!(
            run(&mut s, sql, Some("^abc$")),
            (one_text_param.clone(), 1, None),
            "{sql}"
        );
        assert_eq!(
            run(&mut s, sql, None),
            (one_text_param.clone(), 0, None),
            "{sql}"
        );
    }
}
