//! 集計とウィンドウ関数を併用する文の `$n`（SQL-64・WIRE-12。Issue #4622）。
//!
//! `Parse`→`Describe(Statement)`→`Bind`→`Execute` の型 OID・列・行が、同じ値を直接書いた
//! 簡易クエリと一致することを固定する。条件の網羅は engine の `sql4622_grouped_window_params`。

use crate::common;

use crate::temp_db;

use std::sync::Arc;

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::storage::{Storage, Visibility};

use common::*;

const OID_INT8: i32 = 20;
const OID_UUID: i32 = 2950;

#[test]
fn describe_statement_then_execute_matches_the_inline_query() {
    let path = temp_db::unique_db_path("wire-sql4622-grouped-window");
    let _guard = temp_db::CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    let ctx =
        PolicyContext::with_visibilities("tenant-a", [Visibility::Public, Visibility::Private])
            .expect("valid tenant");
    let mut session = engine::sql::mode::SessionState::default();
    session.allow_ddl();
    let uuid = "550e8400-e29b-41d4-a716-446655440000";
    for sql in [
        "CREATE TYPE mood AS ENUM ('happy', 'sad')".to_string(),
        "CREATE TABLE p (id int PRIMARY KEY, e mood, u uuid)".to_string(),
        format!("INSERT INTO p VALUES (1, 'happy', '{uuid}')"),
        "INSERT INTO p VALUES (2, 'sad', '550e8400-e29b-41d4-a716-446655440001')".to_string(),
    ] {
        core.execute_sql_in_session(&ctx, &mut session, &sql)
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    let users = write_user_store_file(&[("alice", "tenant-a", "pw")]);
    let addr = spawn_server_with_engine(&users, Arc::new(core));
    let mut s = authenticate_to_ready_for_query(addr, "alice", "pw");

    for (column, value) in [("e", "happy"), ("u", uuid)] {
        let inline = format!(
            "SELECT {column}, row_number() OVER (ORDER BY count(*)) FROM p \
             WHERE {column} = '{value}' GROUP BY {column}"
        );
        send_simple_query(&mut s, &inline);
        let columns = read_row_description_with_oids(&mut s);
        assert_eq!(columns.len(), 2, "{inline}");
        assert_eq!(columns[1], ("row_number".to_string(), OID_INT8), "{inline}");
        let row = read_data_row(&mut s);
        assert_eq!(row, [Some(value.to_string()), Some("1".to_string())]);
        assert_eq!(read_command_complete(&mut s), "SELECT 1", "{inline}");
        read_ready_for_query(&mut s);

        let sql = inline.replace(&format!("'{value}'"), "$1");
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
        let (kind, body) = read_message(&mut s);
        assert_eq!(kind, b't', "ParameterDescription: {sql}");
        // 個数 1 と型 OID。パラメータの型は比較する列の型と同じ。
        let mut expected = 1i16.to_be_bytes().to_vec();
        expected.extend_from_slice(&columns[0].1.to_be_bytes());
        assert_eq!(body, expected, "{sql}");
        if column == "u" {
            assert_eq!(columns[0].1, OID_UUID, "{sql}");
        }
        assert_eq!(read_row_description_with_oids(&mut s), columns, "{sql}");
        assert_eq!(read_message(&mut s).0, b'2', "BindComplete: {sql}");
        assert_eq!(read_data_row(&mut s), row, "{sql}");
        assert_eq!(read_command_complete(&mut s), "SELECT 1", "{sql}");
        read_ready_for_query(&mut s);
    }
}
