//! 棚卸しの呼び出し形の wire 越し検証（SQL-62・SQL-64。ポインタ: TASK-344・WIRE-11・WIRE-12）。
//!
//! 意味（展開・番号・RLS・上限）は engine の `sql4533_srf_call_forms` が確定オラクルである。本ファイルは
//! 拡張クエリの `Describe` と簡易クエリ（末尾 `;`）の列名・型 OID・行が一致することを固定する。

use crate::common;

use crate::temp_db;

use std::net::TcpStream;
use std::sync::Arc;

use engine::catalog::{ArrayElemType, ArrayType, ColumnDef, ColumnType, TableSchema};
use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::recovery::required_op_id::OperationId;
use engine::row_codec::{ArrayValue, Value};
use engine::storage::{Storage, Visibility};

use common::*;

const OID_INT4: i32 = 23;
const OID_INT8: i32 = 20;

fn connect(name: &str) -> (TcpStream, temp_db::CleanupGuard) {
    let path = temp_db::unique_db_path(name);
    let guard = temp_db::CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    storage
        .create_table(&TableSchema::new(
            "docs",
            vec![
                ColumnDef::new("embedding", ColumnType::Vector(2), false),
                ColumnDef::new(
                    "arr",
                    ColumnType::Array(
                        ArrayType::new(ArrayElemType::Integer, 16).expect("array type"),
                    ),
                    false,
                ),
            ],
        ))
        .expect("create table");
    let ctx =
        PolicyContext::with_visibilities("tenant-a", [Visibility::Public, Visibility::Private])
            .expect("valid tenant");
    engine::tenant::insert_typed_row(
        &storage,
        "docs",
        &ctx,
        1,
        Visibility::Public,
        &[
            Value::Vector(vec![1.0, 0.0]),
            Value::Array(ArrayValue::Integer(vec![Some(7), Some(8)])),
        ],
        &OperationId::parse("seed-1").expect("valid operation_id"),
    )
    .expect("insert row");
    let core = Arc::new(EngineCore::from_storage(
        storage,
        Box::new(CpuScalarProvider),
    ));
    let users = write_user_store_file(&[("alice", "tenant-a", "pw")]);
    let addr = spawn_server_with_engine(&users, core);
    (authenticate_to_ready_for_query(addr, "alice", "pw"), guard)
}

/// `Parse`→`Describe(Statement)`→`Sync` で得る `(列名, 型 OID)`。
fn describe(stream: &mut TcpStream, sql: &str) -> Vec<(String, i32)> {
    send_length_prefixed_message(stream, b'P', &parse_body("", sql, 0));
    send_length_prefixed_message(stream, b'D', b"S\0");
    send_length_prefixed_message(stream, b'S', b"");
    assert_eq!(read_message(stream).0, b'1', "ParseComplete: {sql}");
    assert_eq!(read_message(stream).0, b't', "ParameterDescription: {sql}");
    let columns = read_row_description_with_oids(stream);
    read_ready_for_query(stream);
    columns
}

/// `(SQL, 列名と型 OID, 行)`。
type Case = (
    &'static str,
    &'static [(&'static str, i32)],
    &'static [&'static [&'static str]],
);

#[test]
fn describe_and_simple_query_agree_on_names_types_and_rows() {
    let (mut s, _g) = connect("wire-srf-call-forms");
    let cases: [Case; 3] = [
        (
            "SELECT unnest(arr), generate_subscripts(arr, 1) FROM docs ORDER BY id",
            &[("unnest", OID_INT4), ("generate_subscripts", OID_INT4)],
            &[&["7", "1"], &["8", "2"]],
        ),
        (
            "SELECT k.v, k.o FROM docs, unnest(docs.arr) WITH ORDINALITY AS k(v, o) ORDER BY k.o",
            &[("v", OID_INT4), ("o", OID_INT8)],
            &[&["7", "1"], &["8", "2"]],
        ),
        (
            "SELECT a.id, row_number() OVER (ORDER BY a.id) AS n FROM docs a JOIN docs b ON a.id = b.id",
            &[("id", 1700), ("n", OID_INT8)],
            &[&["1", "1"]],
        ),
    ];
    for (sql, columns, rows) in cases {
        let columns: Vec<(String, i32)> =
            columns.iter().map(|(n, o)| (n.to_string(), *o)).collect();
        assert_eq!(describe(&mut s, sql), columns, "{sql}");
        send_simple_query(&mut s, &format!("{sql};"));
        assert_eq!(read_row_description_with_oids(&mut s), columns, "{sql}");
        for row in rows {
            let expected: Vec<Option<String>> = row.iter().map(|c| Some(c.to_string())).collect();
            assert_eq!(read_data_row(&mut s), expected, "{sql}");
        }
        assert_eq!(
            read_command_complete(&mut s),
            format!("SELECT {}", rows.len())
        );
        read_ready_for_query(&mut s);
    }
}

/// `Parse`→`Bind`→`Describe(Portal)`→`Execute`→`Sync` の応答を `ReadyForQuery` まで集める。
fn extended(stream: &mut TcpStream, sql: &str, params: &[&str]) -> Vec<(u8, Vec<u8>)> {
    send_length_prefixed_message(stream, b'P', &parse_body("", sql, 0));
    let mut bind = vec![0u8, 0u8];
    bind.extend_from_slice(&0i16.to_be_bytes());
    bind.extend_from_slice(&(params.len() as i16).to_be_bytes());
    for value in params {
        bind.extend_from_slice(&(value.len() as i32).to_be_bytes());
        bind.extend_from_slice(value.as_bytes());
    }
    bind.extend_from_slice(&0i16.to_be_bytes());
    send_length_prefixed_message(stream, b'B', &bind);
    send_length_prefixed_message(stream, b'D', b"P\0");
    send_length_prefixed_message(stream, b'E', &execute_body("", 0));
    send_length_prefixed_message(stream, b'S', b"");
    let mut out = Vec::new();
    loop {
        let message = read_message(stream);
        if message.0 == b'Z' {
            return out;
        }
        out.push(message);
    }
}

#[test]
fn extended_execution_returns_the_simple_query_rows() {
    let (mut s, _g) = connect("wire-srf-extended");
    let sql = "SELECT unnest(arr) FROM docs";
    let out = extended(&mut s, sql, &[]);
    let kinds: Vec<u8> = out.iter().map(|m| m.0).collect();
    assert_eq!(kinds, b"12TDDC", "{sql}");
    send_simple_query(&mut s, sql);
    let _columns = read_message(&mut s);
    for extended_row in out.iter().filter(|m| m.0 == b'D') {
        assert_eq!(&read_message(&mut s), extended_row);
    }
    assert_eq!(read_command_complete(&mut s), "SELECT 2");
    read_ready_for_query(&mut s);
}

#[test]
fn a_bound_param_filters_rows_before_the_select_list_expansion() {
    let (mut s, _g) = connect("wire-srf-param");
    let sql = "SELECT unnest(arr) FROM docs WHERE id = $1";
    for (value, rows) in [("1", 2), ("2", 0)] {
        let out = extended(&mut s, sql, &[value]);
        let kinds: Vec<u8> = out.iter().map(|m| m.0).collect();
        assert_eq!(
            kinds.iter().filter(|&&k| k == b'D').count(),
            rows,
            "{value}"
        );
        assert!(!kinds.contains(&b'E'), "{value}");
    }
}
