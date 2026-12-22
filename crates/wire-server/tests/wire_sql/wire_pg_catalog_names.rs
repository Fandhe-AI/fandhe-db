//! `pg_catalog.` で修飾した組み込みの関数名・型名（Issue #4526）の wire 往復。簡易クエリと拡張クエリ
//! （Parse／Describe／Bind／Execute）の応答が未修飾と一致する。engine 側の規則は
//! `crates/engine/tests/sql_named/sql_pg_catalog_names.rs` が固定する。

use std::net::TcpStream;
use std::sync::Arc;

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::recovery::required_op_id::LedgerMode;
use engine::sql::mode::SessionState;
use engine::storage::{Storage, Visibility};

use crate::common::*;
use crate::temp_db;

fn connect(label: &str) -> (TcpStream, UserStoreFile, temp_db::CleanupGuard) {
    let path = temp_db::unique_db_path(label);
    let guard = temp_db::CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider))
        .with_ledger_mode(LedgerMode::CompareOnlyWithoutLedger);
    let ctx =
        PolicyContext::with_visibilities("tenant-a", [Visibility::Private]).expect("valid tenant");
    let mut session = SessionState::default();
    session.allow_ddl();
    for sql in [
        "CREATE TABLE t (id BIGINT PRIMARY KEY, name TEXT)",
        "INSERT INTO t (id, name) VALUES (7, 'a') USING OPERATION_ID 'seed'",
    ] {
        core.execute_sql_in_session(&ctx, &mut session, sql)
            .expect(sql);
    }
    let core = Arc::new(core);
    let users = write_user_store_file(&[("alice", "tenant-a", "pw-alice")]);
    let addr = spawn_server_with_engine(&users, core);
    let stream = authenticate_to_ready_for_query(addr, "alice", "pw-alice");
    (stream, users, guard)
}

/// `ReadyForQuery` までの全メッセージ。
fn until_ready(stream: &mut TcpStream) -> Vec<(u8, Vec<u8>)> {
    let mut out = Vec::new();
    loop {
        let m = read_message(stream);
        let done = m.0 == b'Z';
        out.push(m);
        if done {
            return out;
        }
    }
}

fn simple(stream: &mut TcpStream, sql: &str) -> Vec<(u8, Vec<u8>)> {
    send_simple_query(stream, sql);
    until_ready(stream)
}

/// Parse → Describe(statement) → Bind（text 形式の引数 1 個）→ Execute → Sync の応答。
fn extended(stream: &mut TcpStream, sql: &str, param: &str) -> Vec<(u8, Vec<u8>)> {
    send_length_prefixed_message(stream, b'P', &parse_body("", sql, 0));
    send_length_prefixed_message(stream, b'D', b"S\0");
    let mut bind = vec![0u8, 0u8];
    bind.extend_from_slice(&0i16.to_be_bytes());
    bind.extend_from_slice(&1i16.to_be_bytes());
    bind.extend_from_slice(&i32::try_from(param.len()).expect("len").to_be_bytes());
    bind.extend_from_slice(param.as_bytes());
    bind.extend_from_slice(&0i16.to_be_bytes());
    send_length_prefixed_message(stream, b'B', &bind);
    send_length_prefixed_message(stream, b'E', &execute_body("", 0));
    send_length_prefixed_message(stream, b'S', &[]);
    until_ready(stream)
}

#[test]
fn simple_query_responses_match_unqualified() {
    let (mut stream, _users, _guard) = connect("wire-pgc-simple");
    for (qualified, plain) in [
        ("SELECT pg_catalog.lower('A')", "SELECT lower('A')"),
        (
            "SELECT '1'::pg_catalog.int4, CAST('2' AS pg_catalog.oid)",
            "SELECT '1'::int4, CAST('2' AS oid)",
        ),
    ] {
        let want = simple(&mut stream, plain);
        assert!(want.iter().any(|m| m.0 == b'D'), "{plain}");
        assert_eq!(simple(&mut stream, qualified), want, "{qualified}");
    }
}

#[test]
fn extended_query_describe_and_execute_match_unqualified() {
    // `$n::型` と関数の引数の `$n` は未修飾でも未対応のため、引数は WHERE の比較だけに置く。
    let (mut stream, _users, _guard) = connect("wire-pgc-extended");
    for (qualified, plain, param) in [
        (
            "SELECT pg_catalog.upper(name) FROM t WHERE id = $1 LIMIT 1",
            "SELECT upper(name) FROM t WHERE id = $1 LIMIT 1",
            "7",
        ),
        (
            "SELECT pg_catalog.length(name), id FROM t WHERE name = $1 LIMIT 1",
            "SELECT length(name), id FROM t WHERE name = $1 LIMIT 1",
            "a",
        ),
    ] {
        let want = extended(&mut stream, plain, param);
        assert!(want.iter().any(|m| m.0 == b'D'), "{plain}: {want:?}");
        assert_eq!(extended(&mut stream, qualified, param), want, "{qualified}");
    }
}
