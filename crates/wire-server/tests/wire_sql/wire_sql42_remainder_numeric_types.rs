//! 小数リテラルの `%` の結果を算術・`COALESCE`・関数引数へ渡した式（SQL-42 のポインタのみ。
//! Issue #4359）の結果型が numeric（OID 1700・typlen -1）で公告され、テキスト値が
//! PostgreSQL 17 と一致することを簡易クエリで固定する層 A 結合テスト。

use crate::common;
use crate::temp_db;

use std::net::TcpStream;
use std::sync::Arc;

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::storage::Storage;

use common::*;

fn connect() -> (TcpStream, temp_db::CleanupGuard) {
    let path = temp_db::unique_db_path("wire-sql42-rem-numeric-types");
    let guard = temp_db::CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    let core = Arc::new(EngineCore::from_storage(
        storage,
        Box::new(CpuScalarProvider),
    ));
    let users_path = write_user_store_file(&[("alice", "tenant-a", "correct-horse")]);
    let addr = spawn_server_with_engine(&users_path, core);
    let stream = authenticate_to_ready_for_query(addr, "alice", "correct-horse");
    (stream, guard)
}

#[test]
fn composed_remainder_is_advertised_as_numeric_with_pg17_values() {
    let (mut s, _g) = connect();
    for (sql, name, want) in [
        ("SELECT 7.5 % 2 + 1", "?column?", "2.5"),
        ("SELECT COALESCE(7.5 % 2, 0)", "coalesce", "1.5"),
        ("SELECT round(7.25 % 2, 1)", "round", "1.3"),
        ("SELECT 7.5 % CAST(2 AS numeric(5,2))", "?column?", "1.50"),
    ] {
        send_simple_query(&mut s, sql);
        assert_eq!(
            read_row_description_with_types(&mut s),
            vec![(name.to_string(), 1700, -1)],
            "{sql}"
        );
        assert_eq!(read_data_row(&mut s), vec![Some(want.to_string())], "{sql}");
        assert_eq!(read_command_complete(&mut s), "SELECT 1");
        assert_eq!(read_ready_for_query_status(&mut s), b'I');
    }
}

/// 残す形（fail-closed）は固定の SQLSTATE で拒否する。
///
/// tracked: #3534
#[test]
fn rejected_forms_use_fixed_sqlstates() {
    let (mut s, _g) = connect();
    for (sql, state) in [
        ("SELECT (7.5 % 2) % 0", "22012"),
        ("SELECT sqrt(7.5 % 2)", "0A000"),
        ("SELECT 1e-50 % 1", "0A000"),
    ] {
        send_simple_query(&mut s, sql);
        expect_error_response_with_sqlstate(&mut s, state);
        read_ready_for_query(&mut s);
    }
}
