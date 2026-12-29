//! 表を読む `SELECT` の `current_schema()`・`current_schemas()` を wire 越しに固定する（TABLE-27 のポインタ）。
//! 拡張クエリの Describe が公告する列名・型 OID と、Execute の値が Execute 時点の `search_path` に従うこと。

use crate::common;
use crate::temp_db;

use std::net::TcpStream;
use std::sync::Arc;

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::storage::Storage;

use common::*;

const INT8_OID: i32 = 20;
const INT4_OID: i32 = 23;
const TEXT_OID: i32 = 25;
const TEXT_ARRAY_OID: i32 = 1009;

fn setup() -> (TcpStream, temp_db::CleanupGuard) {
    let path = temp_db::unique_db_path("schema-fn-from-wire");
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

/// `s` を Describe(S) して RowDescription の列名と型 OID を返し、続けて Bind・Execute して 1 行目の値を返す。
fn describe_and_execute(stream: &mut TcpStream) -> (Vec<(String, i32)>, Vec<Option<String>>) {
    send_length_prefixed_message(stream, b'D', b"Ss\0");
    send_length_prefixed_message(stream, b'B', &bind_body("", "s"));
    send_length_prefixed_message(stream, b'E', &execute_body("", 0));
    send_length_prefixed_message(stream, b'S', &[]);
    assert_eq!(read_message(stream).0, b't', "ParameterDescription");
    let columns = read_row_description_with_oids(stream);
    assert_eq!(read_message(stream).0, b'2', "BindComplete");
    let row = read_data_row(stream);
    let _ = read_command_complete(stream);
    read_ready_for_query(stream);
    (columns, row)
}

#[test]
fn extended_query_describes_and_follows_the_current_search_path() {
    let (mut alice, _g) = setup();
    for sql in [
        "CREATE TABLE n (id BIGINT PRIMARY KEY, ns TEXT);",
        "INSERT INTO n (id, ns) VALUES (1, 'public') USING OPERATION_ID 'op-1';",
        "CREATE SCHEMA s;",
    ] {
        simple(&mut alice, sql);
    }
    let query = "SELECT current_schema(), current_schemas(false) FROM n \
                 WHERE 'public' = ANY (current_schemas(false))";
    send_length_prefixed_message(&mut alice, b'P', &parse_body("s", query, 0));
    send_length_prefixed_message(&mut alice, b'S', &[]);
    assert_eq!(read_message(&mut alice).0, b'1', "ParseComplete");
    read_ready_for_query(&mut alice);

    let columns = vec![
        ("current_schema".to_string(), TEXT_OID),
        ("current_schemas".to_string(), TEXT_ARRAY_OID),
    ];
    let row = |first: &str, all: &str| vec![Some(first.to_string()), Some(all.to_string())];
    assert_eq!(
        describe_and_execute(&mut alice),
        (columns.clone(), row("public", "{public}"))
    );
    simple(&mut alice, "SET search_path = s, public;");
    assert_eq!(
        describe_and_execute(&mut alice),
        (columns, row("s", "{s,public}"))
    );
}

/// 派生表の中の系列が `current_schemas` を使う形も、Describe と Execute が現在の `search_path` に従う。
#[test]
fn extended_query_over_a_derived_series_follows_the_current_search_path() {
    let (mut alice, _g) = setup();
    for sql in [
        "CREATE TABLE ns (id BIGINT PRIMARY KEY, nspname TEXT);",
        "INSERT INTO ns (id, nspname) VALUES (1, 'public') USING OPERATION_ID 'op-1';",
        "CREATE SCHEMA s;",
    ] {
        simple(&mut alice, sql);
    }
    let query = "SELECT n.id, r.r FROM ns AS n JOIN (SELECT s.r, \
                 (current_schemas(false))[s.r] AS nspname FROM generate_series(1, \
                 array_upper(current_schemas(false), 1)) AS s(r)) AS r USING (nspname)";
    send_length_prefixed_message(&mut alice, b'P', &parse_body("s", query, 0));
    send_length_prefixed_message(&mut alice, b'S', &[]);
    assert_eq!(read_message(&mut alice).0, b'1', "ParseComplete");
    read_ready_for_query(&mut alice);

    let columns = vec![("id".to_string(), INT8_OID), ("r".to_string(), INT4_OID)];
    let row = |position: &str| vec![Some("1".to_string()), Some(position.to_string())];
    assert_eq!(
        describe_and_execute(&mut alice),
        (columns.clone(), row("1"))
    );
    simple(&mut alice, "SET search_path = s, public;");
    assert_eq!(describe_and_execute(&mut alice), (columns, row("2")));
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

/// `COPY ... TO`・カーソル・`INSERT ... SELECT` の内側の値が wire 越しに届く。
#[test]
fn copy_cursor_and_insert_select_carry_the_resolved_value() {
    let (mut alice, _g) = setup();
    for sql in [
        "CREATE TABLE n (id BIGINT PRIMARY KEY, ns TEXT);",
        "INSERT INTO n (id, ns) VALUES (1, 'public') USING OPERATION_ID 'op-1';",
        "CREATE TABLE d (id BIGINT PRIMARY KEY, ns TEXT);",
        "CREATE SCHEMA s;",
        "SET search_path = s, public;",
    ] {
        simple(&mut alice, sql);
    }
    assert_eq!(
        collect(
            &mut alice,
            "COPY (SELECT current_schema() FROM n) TO STDOUT;"
        ),
        vec!["d:s\n".to_string()]
    );
    simple(&mut alice, "BEGIN;");
    simple(
        &mut alice,
        "DECLARE cu CURSOR FOR SELECT current_schema() FROM n;",
    );
    let fetched = collect(&mut alice, "FETCH ALL FROM cu;");
    assert!(
        fetched.len() == 1 && fetched[0].ends_with('s'),
        "{fetched:?}"
    );
    simple(&mut alice, "ROLLBACK;");
    simple(
        &mut alice,
        "INSERT INTO d (id, ns) SELECT id, current_schema() FROM n USING OPERATION_ID 'op-2';",
    );
    let rows = collect(&mut alice, "SELECT ns FROM d;");
    assert!(rows.len() == 1 && rows[0].ends_with('s'), "{rows:?}");
}

/// 書き込み文の `RETURNING`・行ロック句つき `SELECT`・JOIN も、拡張クエリで Execute 時点の値を返す。
#[test]
fn extended_query_write_and_locking_select_follow_the_current_path() {
    for query in [
        "UPDATE n SET ns = 'public' WHERE ns = 'public' RETURNING current_schema()",
        "SELECT current_schema() FROM n FOR UPDATE",
        // 結合 DML の WHERE の葉。
        "UPDATE n SET ns = 'public' FROM m WHERE n.id = m.id AND n.ns <> current_schema() \
         OR n.id = m.id AND n.ns = 'public' RETURNING current_schema()",
        // JOIN の選択リストの定数項目。
        "SELECT current_schema() FROM n a JOIN m b ON a.id = b.id",
    ] {
        let (mut alice, _g) = setup();
        for sql in [
            "CREATE TABLE n (id BIGINT PRIMARY KEY, ns TEXT);",
            "INSERT INTO n (id, ns) VALUES (1, 'public') USING OPERATION_ID 'op-1';",
            "CREATE TABLE m (id BIGINT PRIMARY KEY);",
            "INSERT INTO m (id) VALUES (1) USING OPERATION_ID 'op-m';",
            "CREATE SCHEMA s;",
        ] {
            simple(&mut alice, sql);
        }
        send_length_prefixed_message(&mut alice, b'P', &parse_body("s", query, 0));
        send_length_prefixed_message(&mut alice, b'S', &[]);
        assert_eq!(read_message(&mut alice).0, b'1', "ParseComplete: {query}");
        read_ready_for_query(&mut alice);
        let columns = vec![("current_schema".to_string(), TEXT_OID)];
        assert_eq!(
            describe_and_execute(&mut alice),
            (columns.clone(), vec![Some("public".to_string())]),
            "{query}"
        );
        simple(&mut alice, "SET search_path = s, public;");
        assert_eq!(
            describe_and_execute(&mut alice),
            (columns, vec![Some("s".to_string())]),
            "{query}"
        );
    }
}

/// 簡易クエリの JOIN の定数項目と `MERGE` の条件。
#[test]
fn simple_query_join_and_merge_resolve_the_current_path() {
    let (mut alice, _g) = setup();
    for sql in [
        "CREATE TABLE n (id BIGINT PRIMARY KEY, ns TEXT);",
        "INSERT INTO n (id, ns) VALUES (1, 's') USING OPERATION_ID 'op-1';",
        "CREATE TABLE m (id BIGINT PRIMARY KEY);",
        "INSERT INTO m (id) VALUES (1) USING OPERATION_ID 'op-m';",
        "CREATE SCHEMA s;",
        "SET search_path = s, public;",
    ] {
        simple(&mut alice, sql);
    }
    let rows = collect(
        &mut alice,
        "SELECT current_schema() FROM public.n a JOIN public.m b ON a.id = b.id;",
    );
    assert!(rows.len() == 1 && rows[0].ends_with('s'), "{rows:?}");
    simple(
        &mut alice,
        "MERGE INTO public.n USING public.m b ON n.id = b.id AND n.ns = current_schema() \
         WHEN MATCHED THEN UPDATE SET ns = 'hit';",
    );
    let rows = collect(&mut alice, "SELECT ns FROM public.n;");
    assert!(rows.len() == 1 && rows[0].ends_with("hit"), "{rows:?}");
}
