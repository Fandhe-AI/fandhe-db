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
const OID_BOOL: i32 = 16;
const OID_TEXT: i32 = 25;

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
    let cases: [Case; 7] = [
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
        (
            "SELECT * FROM (SELECT unnest(arr) AS v, generate_subscripts(arr, 1) AS o FROM docs) t \
             ORDER BY o",
            &[("v", OID_INT4), ("o", OID_INT4)],
            &[&["7", "1"], &["8", "2"]],
        ),
        (
            "SELECT t.v, t.o FROM docs d JOIN (SELECT id, unnest(arr) AS v, \
             generate_subscripts(arr, 1) AS o FROM docs) t ON d.id = t.id ORDER BY t.o",
            &[("v", OID_INT4), ("o", OID_INT4)],
            &[&["7", "1"], &["8", "2"]],
        ),
        (
            "SELECT x.v, x.o FROM docs d JOIN (SELECT * FROM docs, unnest(docs.arr) \
             WITH ORDINALITY k(v, o)) x ON d.id = x.id ORDER BY x.o",
            &[("v", OID_INT4), ("o", OID_INT8)],
            &[&["7", "1"], &["8", "2"]],
        ),
        // 疑似列 `id` は numeric として運ぶため、配列は numeric[]。
        (
            "SELECT array_agg(t.id) FROM (SELECT id FROM docs ORDER BY id) t",
            &[("array_agg", 1231)],
            &[&["{1}"]],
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

/// ENUM・uuid・date・jsonb・配列の列を持つ 1 行の表へ接続する。
fn connect_typed(name: &str) -> (TcpStream, temp_db::CleanupGuard) {
    let path = temp_db::unique_db_path(name);
    let guard = temp_db::CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    let ctx =
        PolicyContext::with_visibilities("tenant-a", [Visibility::Public, Visibility::Private])
            .expect("valid tenant");
    let mut session = engine::sql::mode::SessionState::default();
    session.allow_ddl();
    for sql in [
        "CREATE TYPE mood AS ENUM ('happy', 'sad')",
        "CREATE TABLE p (id int PRIMARY KEY, arr int[], e mood, u uuid, d date, j jsonb, ua uuid[], bo boolean)",
        "INSERT INTO p VALUES (1, '{7,8}', 'happy', '550e8400-e29b-41d4-a716-446655440000', \
         '2026-01-02', '{\"a\":1}', '{550e8400-e29b-41d4-a716-446655440000}', true)",
    ] {
        core.execute_sql_in_session(&ctx, &mut session, sql)
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    let users = write_user_store_file(&[("alice", "tenant-a", "pw")]);
    let addr = spawn_server_with_engine(&users, Arc::new(core));
    (authenticate_to_ready_for_query(addr, "alice", "pw"), guard)
}

/// ドライバの順（`Parse`→`Describe(Statement)`→`Bind`→`Execute`→`Sync`）で、`$n` を持つ展開の形が通る。
#[test]
fn describe_statement_then_execute_accepts_typed_where_params() {
    let (mut s, _g) = connect_typed("wire-srf-describe-statement");
    let uuid = "550e8400-e29b-41d4-a716-446655440000";
    let array = format!("{{{uuid}}}");
    for (column, value) in [
        ("e", "happy"),
        ("u", uuid),
        ("d", "2026-01-02"),
        ("j", "{\"a\": 1}"),
        ("arr", "{7,8}"),
        ("ua", array.as_str()),
    ] {
        let sql = format!("SELECT unnest(arr) FROM p WHERE {column} = $1");
        send_length_prefixed_message(&mut s, b'P', &parse_body("", &sql, 0));
        send_length_prefixed_message(&mut s, b'D', b"S\0");
        let mut bind = vec![0u8, 0u8];
        bind.extend_from_slice(&0i16.to_be_bytes());
        bind.extend_from_slice(&1i16.to_be_bytes());
        bind.extend_from_slice(&(value.len() as i32).to_be_bytes());
        bind.extend_from_slice(value.as_bytes());
        bind.extend_from_slice(&0i16.to_be_bytes());
        send_length_prefixed_message(&mut s, b'B', &bind);
        send_length_prefixed_message(&mut s, b'E', &execute_body("", 0));
        send_length_prefixed_message(&mut s, b'S', b"");
        assert_eq!(read_message(&mut s).0, b'1', "ParseComplete: {sql}");
        assert_eq!(read_message(&mut s).0, b't', "ParameterDescription: {sql}");
        assert_eq!(
            read_row_description_with_oids(&mut s),
            [("unnest".to_string(), OID_INT4)],
            "{sql}"
        );
        assert_eq!(read_message(&mut s).0, b'2', "BindComplete: {sql}");
        for element in ["7", "8"] {
            assert_eq!(read_data_row(&mut s), [Some(element.to_string())], "{sql}");
        }
        assert_eq!(read_command_complete(&mut s), "SELECT 2", "{sql}");
        read_ready_for_query(&mut s);
    }
}

/// 拒否の応答（全フィールドの生バイト）に、本文の列を受ける内部名が出ない。列名は利用者のものになる。
#[test]
fn error_responses_never_carry_internal_column_names() {
    let (mut s, _g) = connect_typed("wire-srf-internal-names");
    for (sql, column) in [
        ("SELECT id, unnest(arr) FROM p ORDER BY arr", "arr"),
        ("SELECT arr, unnest(arr) FROM p ORDER BY 1", "arr"),
        (
            "SELECT a.id, row_number() OVER (ORDER BY a.arr) FROM p a JOIN p b ON a.id = b.id",
            "arr",
        ),
        (
            "SELECT a.id, row_number() OVER (PARTITION BY a.e) FROM p a JOIN p b ON a.id = b.id",
            "e",
        ),
    ] {
        for extended_query in [false, true] {
            let body = if extended_query {
                send_length_prefixed_message(&mut s, b'P', &parse_body("", sql, 0));
                send_length_prefixed_message(&mut s, b'D', b"S\0");
                send_length_prefixed_message(&mut s, b'S', b"");
                loop {
                    let (kind, body) = read_message(&mut s);
                    if kind == b'E' {
                        break body;
                    }
                    assert_ne!(kind, b'Z', "no ErrorResponse: {sql}");
                }
            } else {
                send_simple_query(&mut s, sql);
                let (kind, body) = read_message(&mut s);
                assert_eq!(kind, b'E', "{sql}");
                body
            };
            read_ready_for_query(&mut s);
            let text = String::from_utf8_lossy(&body);
            assert!(!body.contains(&1u8), "{sql}: {text:?}");
            assert!(!text.contains("srf"), "{sql}: {text:?}");
            assert!(text.contains("C22000\0"), "{sql}: {text:?}");
            assert!(text.contains(column), "{sql}: {text:?}");
        }
    }
}

/// 派生表の外側の集計は、`Describe` と実行で列名・型 OID・行が一致する。
#[test]
fn derived_outer_aggregates_describe_like_they_execute() {
    let (mut s, _g) = connect_typed("wire-srf-outer-aggregate");
    let sql = "SELECT array_agg(t.v ORDER BY t.o) AS ints, \
               array_agg(CAST(t.v AS TEXT) ORDER BY t.o DESC) AS texts, bool_and(t.b) AS every_row \
               FROM (SELECT unnest(p.arr) AS v, generate_subscripts(p.arr, 1) AS o, q.bo AS b \
               FROM p JOIN p q ON p.id = q.id) t";
    let columns =
        [("ints", 1007), ("texts", 1009), ("every_row", 16)].map(|(n, o)| (n.to_string(), o));
    assert_eq!(describe(&mut s, sql), columns);
    send_simple_query(&mut s, &format!("{sql};"));
    assert_eq!(read_row_description_with_oids(&mut s), columns);
    let row = ["{7,8}", "{8,7}", "t"].map(|c| Some(c.to_string()));
    assert_eq!(read_data_row(&mut s), row);
    assert_eq!(read_command_complete(&mut s), "SELECT 1");
    read_ready_for_query(&mut s);
}

/// 相関 `ARRAY(SELECT ...)` は、`Describe` と実行で列名・型 OID・行が一致する（配列の型 OID は PostgreSQL と同じ）。
#[test]
fn correlated_array_subquery_describes_like_it_executes() {
    let path = temp_db::unique_db_path("wire-srf-array-subquery");
    let _guard = temp_db::CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    let ctx =
        PolicyContext::with_visibilities("tenant-a", [Visibility::Public, Visibility::Private])
            .expect("valid tenant");
    let mut session = engine::sql::mode::SessionState::default();
    session.allow_ddl();
    for sql in [
        "CREATE TABLE o (id int PRIMARY KEY, keys smallint[])",
        "CREATE TABLE c (cid int PRIMARY KEY, id int, k smallint, e text)",
        "INSERT INTO o VALUES (1, '{8,7}')",
        "INSERT INTO c VALUES (1, 1, 7, 'seven'), (2, 1, 8, 'eight')",
    ] {
        core.execute_sql_in_session(&ctx, &mut session, sql)
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    let users = write_user_store_file(&[("alice", "tenant-a", "pw")]);
    let addr = spawn_server_with_engine(&users, Arc::new(core));
    let mut s = authenticate_to_ready_for_query(addr, "alice", "pw");

    let sql =
        "SELECT p.id, array(SELECT v FROM unnest(p.keys) WITH ORDINALITY u(v, n) ORDER BY u.n), \
               array(SELECT e FROM unnest(p.keys) WITH ORDINALITY u(v, n) JOIN c AS q ON u.v = q.k \
               WHERE q.id = p.id ORDER BY u.n) AS names FROM o AS p";
    let columns =
        [("id", OID_INT4), ("array", 1005), ("names", 1009)].map(|(n, o)| (n.to_string(), o));
    assert_eq!(describe(&mut s, sql), columns);
    send_simple_query(&mut s, &format!("{sql};"));
    assert_eq!(read_row_description_with_oids(&mut s), columns);
    let row = ["1", "{8,7}", "{eight,seven}"].map(|c| Some(c.to_string()));
    assert_eq!(read_data_row(&mut s), row);
    assert_eq!(read_command_complete(&mut s), "SELECT 1");
    read_ready_for_query(&mut s);
    let out = extended(&mut s, sql, &[]);
    let kinds: Vec<u8> = out.iter().map(|m| m.0).collect();
    assert_eq!(kinds, b"12TDC", "{sql}");
}

/// JOIN の順位付け窓の本文に併せる式は、`Describe` と実行で列名・型 OID・行が一致する。
#[test]
fn join_window_expressions_describe_like_they_execute() {
    let path = temp_db::unique_db_path("wire-srf-window-expr");
    let _guard = temp_db::CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    let ctx =
        PolicyContext::with_visibilities("tenant-a", [Visibility::Public, Visibility::Private])
            .expect("valid tenant");
    let mut session = engine::sql::mode::SessionState::default();
    session.allow_ddl();
    for sql in [
        "CREATE TABLE p (id int PRIMARY KEY, flag boolean, kind text)",
        "CREATE TABLE q (qid int PRIMARY KEY, id int, ok boolean)",
        "INSERT INTO p VALUES (1, false, 'd')",
        "INSERT INTO q VALUES (1, 1, true)",
    ] {
        core.execute_sql_in_session(&ctx, &mut session, sql)
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    let users = write_user_store_file(&[("alice", "tenant-a", "pw")]);
    let addr = spawn_server_with_engine(&users, Arc::new(core));
    let mut s = authenticate_to_ready_for_query(addr, "alice", "pw");

    // FROM の無い形と同じ値を返す。
    send_simple_query(&mut s, "SELECT current_database();");
    read_row_description_with_oids(&mut s);
    let database = read_data_row(&mut s);
    read_command_complete(&mut s);
    read_ready_for_query(&mut s);

    let body = "SELECT current_database(), p.flag OR (p.kind = 'd' AND q.ok), \
                nullif(p.kind, 'x') AS k, \
                row_number() OVER (ORDER BY p.id) AS n FROM p JOIN q ON p.id = q.id";
    let columns = [
        ("current_database", OID_TEXT),
        ("?column?", OID_BOOL),
        ("k", OID_TEXT),
        ("n", OID_INT8),
    ]
    .map(|(n, o)| (n.to_string(), o));
    let mut row = database;
    row.extend(["t", "d", "1"].map(|c| Some(c.to_string())));
    for sql in [body.to_string(), format!("SELECT * FROM ({body}) d")] {
        assert_eq!(describe(&mut s, &sql), columns, "{sql}");
        send_simple_query(&mut s, &format!("{sql};"));
        assert_eq!(read_row_description_with_oids(&mut s), columns, "{sql}");
        assert_eq!(read_data_row(&mut s), row, "{sql}");
        assert_eq!(read_command_complete(&mut s), "SELECT 1");
        read_ready_for_query(&mut s);
        let out = extended(&mut s, &sql, &[]);
        let kinds: Vec<u8> = out.iter().map(|m| m.0).collect();
        assert_eq!(kinds, b"12TDC", "{sql}");
    }
}
