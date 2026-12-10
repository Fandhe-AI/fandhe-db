//! ENUM 列（スカラー・配列）の結果列の型 OID を text（25, typlen -1）のまま据え置く判断の固定
//! （SQL-80・WIRE-13 のポインタ、Issue #3797。設計記録: `docs/design/wire-type-oid-mapping.md`
//! 「Issue #3797 追記」）。autocommit・Tx・拡張クエリ・3 テナントの越境で同じ応答になることを見る。

use crate::common;
use crate::temp_db;

use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::storage::Storage;

use common::*;

fn new_core() -> (Arc<EngineCore>, temp_db::CleanupGuard) {
    let path = temp_db::unique_db_path("sql3797-enum-result-oid");
    let guard = temp_db::CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    (
        Arc::new(EngineCore::from_storage(
            storage,
            Box::new(CpuScalarProvider),
        )),
        guard,
    )
}

const USERS: [(&str, &str, &str); 3] = [
    ("alice", "tenant-a", "pw-a"),
    ("bob", "tenant-b", "pw-b"),
    ("carol", "tenant-c", "pw-c"),
];

fn spawn(core: Arc<EngineCore>) -> SocketAddr {
    let users_path = write_user_store_file(&USERS);
    spawn_server_with_engine_ddl_users(&users_path, core, &["alice", "bob", "carol"])
}

fn connect(addr: SocketAddr, user: &str) -> TcpStream {
    let pw = USERS.iter().find(|u| u.0 == user).expect("user").2;
    authenticate_to_ready_for_query(addr, user, pw)
}

fn expect_tag(stream: &mut TcpStream, sql: &str, tag: &str, status: u8) {
    send_simple_query(stream, sql);
    assert_eq!(read_command_complete(stream), tag, "{sql}");
    assert_eq!(read_ready_for_query_status(stream), status, "{sql}");
}

fn expect_err(stream: &mut TcpStream, sql: &str, sqlstate: &str, status: u8) {
    send_simple_query(stream, sql);
    expect_error_response_with_sqlstate(stream, sqlstate);
    assert_eq!(read_ready_for_query_status(stream), status, "{sql}");
}

type Cols = Vec<(String, i32, i16)>;
type Rows = Vec<Vec<Option<String>>>;

/// 簡易クエリの SELECT 1 本の (RowDescription, 全行, タグ, ReadyForQuery の状態)。
fn select(stream: &mut TcpStream, sql: &str, rows: usize) -> (Cols, Rows, String, u8) {
    send_simple_query(stream, sql);
    let cols = read_row_description_with_types(stream);
    let data = (0..rows).map(|_| read_data_row(stream)).collect();
    let tag = read_command_complete(stream);
    let status = read_ready_for_query_status(stream);
    (cols, data, tag, status)
}

fn enum_cols() -> Cols {
    vec![
        ("id".into(), 23, 4),
        ("m".into(), 25, -1),
        ("ms".into(), 25, -1),
    ]
}

fn row(id: &str, m: &str, ms: &str) -> Vec<Option<String>> {
    vec![Some(id.into()), Some(m.into()), Some(ms.into())]
}

const SELECT_T: &str = "SELECT id, m, ms FROM t ORDER BY id;";
const CREATE_T: &str = "CREATE TABLE t (id INTEGER PRIMARY KEY, m mood, ms mood[]);";
const CREATE_MOOD: &str = "CREATE TYPE mood AS ENUM ('a', 'b');";
const INSERT_T: &str = "INSERT INTO t (id, m, ms) VALUES (1, 'a', '{a,b}');";

fn assert_select_t(stream: &mut TcpStream, status: u8) {
    let (cols, data, tag, st) = select(stream, SELECT_T, 1);
    assert_eq!(cols, enum_cols());
    assert_eq!(data, vec![row("1", "a", "{a,b}")]);
    assert_eq!(tag, "SELECT 1");
    assert_eq!(st, status);
}

fn seed_public(stream: &mut TcpStream) {
    expect_tag(stream, CREATE_MOOD, "CREATE TYPE", b'I');
    expect_tag(stream, CREATE_T, "CREATE TABLE", b'I');
    expect_tag(stream, INSERT_T, "INSERT 0 1", b'I');
}

// tracked: #3562
// 型固有の OID の公告は #3562 の U7 で決める。それまでは text（25）。
#[test]
fn enum_columns_announce_text_oid_in_autocommit() {
    let (core, _g) = new_core();
    let mut s = connect(spawn(core), "alice");
    seed_public(&mut s);
    assert_select_t(&mut s, b'I');
}

// tracked: #3562
#[test]
fn enum_columns_announce_text_oid_in_extended_query() {
    let (core, _g) = new_core();
    let mut s = connect(spawn(core), "alice");
    seed_public(&mut s);
    send_length_prefixed_message(&mut s, b'P', &parse_body("st", SELECT_T, 0));
    send_length_prefixed_message(&mut s, b'D', b"Sst\0");
    send_length_prefixed_message(&mut s, b'B', &bind_body("", "st"));
    send_length_prefixed_message(&mut s, b'D', b"P\0");
    send_length_prefixed_message(&mut s, b'E', &execute_body("", 0));
    send_length_prefixed_message(&mut s, b'S', &[]);
    assert_eq!(read_message(&mut s).0, b'1');
    // Describe S: ParameterDescription の後に RowDescription。
    assert_eq!(read_message(&mut s).0, b't');
    assert_eq!(read_row_description_with_types(&mut s), enum_cols());
    assert_eq!(read_message(&mut s).0, b'2');
    // Describe P。
    assert_eq!(read_row_description_with_types(&mut s), enum_cols());
    assert_eq!(read_data_row(&mut s), row("1", "a", "{a,b}"));
    assert_eq!(read_command_complete(&mut s), "SELECT 1");
    assert_eq!(read_ready_for_query_status(&mut s), b'I');
}

// tracked: #3562
#[test]
fn enum_columns_announce_text_oid_inside_tx_after_ddl() {
    let (core, _g) = new_core();
    let mut s = connect(spawn(core), "alice");
    // COMMIT 後。
    expect_tag(&mut s, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut s, CREATE_MOOD, "CREATE TYPE", b'T');
    expect_tag(&mut s, CREATE_T, "CREATE TABLE", b'T');
    expect_tag(&mut s, INSERT_T, "INSERT 0 1", b'T');
    assert_select_t(&mut s, b'T');
    expect_tag(&mut s, "COMMIT;", "COMMIT", b'I');
    assert_select_t(&mut s, b'I');
    expect_tag(&mut s, "DROP TABLE t;", "DROP TABLE", b'I');
    expect_tag(&mut s, "DROP TYPE mood;", "DROP TYPE", b'I');

    // ROLLBACK 後は型も表も無い。
    expect_tag(&mut s, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut s, CREATE_MOOD, "CREATE TYPE", b'T');
    expect_tag(&mut s, CREATE_T, "CREATE TABLE", b'T');
    expect_tag(&mut s, INSERT_T, "INSERT 0 1", b'T');
    assert_select_t(&mut s, b'T');
    expect_tag(&mut s, "ROLLBACK;", "ROLLBACK", b'I');
    expect_err(&mut s, SELECT_T, "42P01", b'I');

    // DDL の前の SAVEPOINT へ戻すと消え、作り直した型の列も 25。
    expect_tag(&mut s, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut s, "SAVEPOINT sp0;", "SAVEPOINT", b'T');
    expect_tag(&mut s, CREATE_MOOD, "CREATE TYPE", b'T');
    expect_tag(&mut s, CREATE_T, "CREATE TABLE", b'T');
    expect_tag(&mut s, "ROLLBACK TO sp0;", "ROLLBACK", b'T');
    expect_err(&mut s, SELECT_T, "42P01", b'E');
    expect_tag(&mut s, "ROLLBACK TO sp0;", "ROLLBACK", b'T');
    expect_tag(&mut s, CREATE_MOOD, "CREATE TYPE", b'T');
    expect_tag(&mut s, CREATE_T, "CREATE TABLE", b'T');
    expect_tag(&mut s, INSERT_T, "INSERT 0 1", b'T');
    assert_select_t(&mut s, b'T');

    // DDL の後の SAVEPOINT へ戻すと残る。
    expect_tag(&mut s, "SAVEPOINT sp1;", "SAVEPOINT", b'T');
    expect_tag(
        &mut s,
        "INSERT INTO t (id, m, ms) VALUES (2, 'b', '{b}');",
        "INSERT 0 1",
        b'T',
    );
    expect_tag(&mut s, "ROLLBACK TO sp1;", "ROLLBACK", b'T');
    assert_select_t(&mut s, b'T');
    expect_tag(&mut s, "ROLLBACK;", "ROLLBACK", b'I');
}

// tracked: #3562
#[test]
fn enum_columns_announce_text_oid_for_schema_type_in_tx() {
    let (core, _g) = new_core();
    let mut s = connect(spawn(core), "alice");
    expect_tag(&mut s, "CREATE SCHEMA s0;", "CREATE SCHEMA", b'I');
    expect_tag(&mut s, "BEGIN;", "BEGIN", b'T');
    expect_tag(
        &mut s,
        "CREATE TYPE s0.mood AS ENUM ('a', 'b');",
        "CREATE TYPE",
        b'T',
    );
    expect_tag(
        &mut s,
        "CREATE TABLE s0.t (id INTEGER PRIMARY KEY, m s0.mood DEFAULT 'a');",
        "CREATE TABLE",
        b'T',
    );
    expect_tag(
        &mut s,
        "INSERT INTO s0.t (id) VALUES (1);",
        "INSERT 0 1",
        b'T',
    );
    let (cols, data, tag, st) = select(&mut s, "SELECT id, m FROM s0.t;", 1);
    assert_eq!(cols, vec![("id".into(), 23, 4), ("m".into(), 25, -1)]);
    assert_eq!(data, vec![vec![Some("1".into()), Some("a".into())]]);
    assert_eq!((tag.as_str(), st), ("SELECT 1", b'T'));
    expect_tag(&mut s, "ROLLBACK;", "ROLLBACK", b'I');
    expect_err(&mut s, "SELECT id, m FROM s0.t;", "42P01", b'I');
}

type AliceView = (Cols, Rows, String, u8, Cols, String);

/// alice の応答一式。`seed_others` なら bob・carol が別名の型・別名の表（別の語彙・行）を先に作る。
fn alice_view(core: Arc<EngineCore>, seed_others: bool) -> AliceView {
    let addr = spawn(core);
    if seed_others {
        for (user, ty, labels, insert) in [
            ("bob", "mood_b", "('x', 'y')", true),
            ("carol", "mood_c", "('p', 'q', 'r')", false),
        ] {
            let mut o = connect(addr, user);
            expect_tag(
                &mut o,
                &format!("CREATE TYPE {ty} AS ENUM {labels};"),
                "CREATE TYPE",
                b'I',
            );
            expect_tag(
                &mut o,
                &format!("CREATE TABLE t_{ty} (id INTEGER PRIMARY KEY, m {ty});"),
                "CREATE TABLE",
                b'I',
            );
            if insert {
                expect_tag(
                    &mut o,
                    "INSERT INTO t_mood_b (id, m) VALUES (1, 'x'), (2, 'y');",
                    "INSERT 0 2",
                    b'I',
                );
            }
        }
    }
    let mut a = connect(addr, "alice");
    seed_public(&mut a);
    let (c1, d1, t1, s1) = select(&mut a, SELECT_T, 1);
    assert_eq!(d1, vec![row("1", "a", "{a,b}")]);
    expect_tag(&mut a, "BEGIN;", "BEGIN", b'T');
    expect_tag(
        &mut a,
        "CREATE TYPE mood2 AS ENUM ('z');",
        "CREATE TYPE",
        b'T',
    );
    expect_tag(&mut a, "CREATE TABLE t2 (m mood2);", "CREATE TABLE", b'T');
    expect_tag(
        &mut a,
        "INSERT INTO t2 (m) VALUES ('z');",
        "INSERT 0 1",
        b'T',
    );
    let (c2, d2, t2, _) = select(&mut a, "SELECT m FROM t2;", 1);
    assert_eq!(d2, vec![vec![Some("z".to_string())]]);
    expect_tag(&mut a, "ROLLBACK;", "ROLLBACK", b'I');
    // 他テナントの語彙は alice の型では語彙外。
    expect_err(
        &mut a,
        "INSERT INTO t (id, m, ms) VALUES (9, 'x', '{x}');",
        "22P02",
        b'I',
    );
    (c1, d1, t1, s1, c2, t2)
}

// tracked: #3562
#[test]
fn enum_result_oid_and_response_do_not_depend_on_other_tenants() {
    let (core_a, _ga) = new_core();
    let (core_b, _gb) = new_core();
    let a = alice_view(core_a, false);
    let b = alice_view(core_b, true);
    assert_eq!(a, b);
    assert_eq!(a.0, enum_cols());
    assert_eq!(a.4, vec![("m".to_string(), 25, -1)]);
}
