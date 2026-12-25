//! 一般の設定の `SHOW`・`SET`・`RESET` と `pg_is_in_recovery()`・`client_min_messages`
//! （SQL-43・Issue #4529）の pg wire 結合テスト。

use crate::common;

use crate::temp_db;

use std::io::Write;
use std::net::TcpStream;
use std::sync::Arc;

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::storage::Storage;

use common::*;

const PASSWORD: &str = "correct-horse";
const TEXT_OID: i32 = 25;
const BOOL_OID: i32 = 16;
const RAISE_ALL: &str = "DO $$ BEGIN RAISE INFO 'i'; RAISE NOTICE 'n'; RAISE WARNING 'w'; END $$";

fn new_core() -> (Arc<EngineCore>, temp_db::CleanupGuard) {
    let path = temp_db::unique_db_path("wire-general-settings");
    let guard = temp_db::CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    let core = Arc::new(EngineCore::from_storage(
        storage,
        Box::new(CpuScalarProvider),
    ));
    (core, guard)
}

fn connect(core: &Arc<EngineCore>) -> TcpStream {
    let users = write_user_store_file(&[("alice", "tenant-a", PASSWORD)]);
    let addr = spawn_server_with_engine(&users, Arc::clone(core));
    let mut stream = TcpStream::connect(addr).expect("connect");
    send_ssl_request_and_startup(&mut stream, "alice", "app");
    authenticate(stream)
}

/// 起動パラメータを足して接続する。
fn connect_with(core: &Arc<EngineCore>, params: &[(&str, &str)]) -> TcpStream {
    let users = write_user_store_file(&[("alice", "tenant-a", PASSWORD)]);
    let addr = spawn_server_with_engine(&users, Arc::clone(core));
    let mut stream = TcpStream::connect(addr).expect("connect");
    let mut body = 0x0003_0000i32.to_be_bytes().to_vec();
    for (key, value) in [("user", "alice")].iter().chain(params) {
        for part in [key, value] {
            body.extend_from_slice(part.as_bytes());
            body.push(0);
        }
    }
    body.push(0);
    let len = i32::try_from(body.len() + 4).expect("length");
    stream.write_all(&len.to_be_bytes()).expect("write length");
    stream.write_all(&body).expect("write startup");
    authenticate(stream)
}

fn authenticate(mut stream: TcpStream) -> TcpStream {
    assert_eq!(read_auth_request_type(&mut stream), 3);
    send_password_message(&mut stream, PASSWORD);
    until_ready(&mut stream);
    stream
}

fn until_ready(stream: &mut TcpStream) -> Vec<(u8, Vec<u8>)> {
    let mut out = Vec::new();
    loop {
        let msg = read_message(stream);
        let done = msg.0 == b'Z';
        out.push(msg);
        if done {
            return out;
        }
    }
}

fn simple(stream: &mut TcpStream, sql: &str) -> Vec<(u8, Vec<u8>)> {
    send_simple_query(stream, sql);
    until_ready(stream)
}

/// Parse → Describe(statement) → Bind → Execute → Sync。
fn extended(stream: &mut TcpStream, sql: &str) -> Vec<(u8, Vec<u8>)> {
    send_length_prefixed_message(stream, b'P', &parse_body("", sql, 0));
    send_length_prefixed_message(stream, b'D', &[b'S', 0]);
    send_length_prefixed_message(stream, b'B', &[0u8; 8]);
    send_length_prefixed_message(stream, b'E', &execute_body("", 0));
    send_length_prefixed_message(stream, b'S', &[]);
    until_ready(stream)
}

/// 応答の `tag` のメッセージ本体。
fn body_of(msgs: &[(u8, Vec<u8>)], tag: u8) -> &[u8] {
    &msgs
        .iter()
        .find(|(t, _)| *t == tag)
        .unwrap_or_else(|| panic!("missing {:?} in {msgs:?}", tag as char))
        .1
}

fn field(body: &[u8], code: u8) -> String {
    body.split(|b| *b == 0)
        .find(|f| f.first() == Some(&code))
        .map(|f| String::from_utf8_lossy(&f[1..]).into_owned())
        .expect("field")
}

/// 先頭の DataRow の先頭セル（テキスト形式）。
fn value(msgs: &[(u8, Vec<u8>)]) -> String {
    let body = body_of(msgs, b'D');
    String::from_utf8_lossy(&body[6..]).into_owned()
}

/// RowDescription の先頭列の（列名, 型 OID）。
fn column(msgs: &[(u8, Vec<u8>)]) -> (String, i32) {
    let body = body_of(msgs, b'T');
    let end = 2 + body[2..].iter().position(|b| *b == 0).expect("nul");
    let name = String::from_utf8_lossy(&body[2..end]).into_owned();
    let oid = i32::from_be_bytes(body[end + 7..end + 11].try_into().expect("oid"));
    (name, oid)
}

fn tag(msgs: &[(u8, Vec<u8>)]) -> String {
    let body = body_of(msgs, b'C');
    String::from_utf8_lossy(&body[..body.len() - 1]).into_owned()
}

/// 通知の severity の列。
fn notices(msgs: &[(u8, Vec<u8>)]) -> Vec<String> {
    msgs.iter()
        .filter(|(t, _)| *t == b'N')
        .map(|(_, body)| field(body, b'S'))
        .collect()
}

#[test]
fn show_set_reset_over_simple_and_extended_protocols() {
    let (core, _g) = new_core();
    let mut s = connect(&core);
    let run_both = [simple as fn(&mut TcpStream, &str) -> _, extended];
    for run in run_both {
        for (name, initial) in [
            ("IntervalStyle", "postgres"),
            ("transaction_read_only", "off"),
            ("standard_conforming_strings", "on"),
        ] {
            let r = run(&mut s, &format!("SHOW {name}"));
            assert_eq!(column(&r), (name.to_string(), TEXT_OID));
            assert_eq!(value(&r), initial);
            assert_eq!(tag(&r), "SHOW");
        }
        let r = run(&mut s, "SELECT pg_catalog.pg_is_in_recovery()");
        assert_eq!(column(&r), ("pg_is_in_recovery".to_string(), BOOL_OID));
        assert_eq!(value(&r), "f");

        assert_eq!(
            tag(&run(&mut s, "SET SESSION application_name TO 'w'")),
            "SET"
        );
        assert_eq!(value(&run(&mut s, "SHOW application_name")), "w");
        assert_eq!(tag(&run(&mut s, "RESET application_name")), "RESET");
        assert_eq!(value(&run(&mut s, "SHOW application_name")), "");

        let r = run(&mut s, "SHOW no_such_setting");
        assert_eq!(field(body_of(&r, b'E'), b'C'), "42704");
    }
}

/// 設定は接続の中に閉じる。
#[test]
fn settings_do_not_leak_to_other_connections() {
    let (core, _g) = new_core();
    let mut first = connect(&core);
    simple(&mut first, "SET application_name = 'first'");
    simple(&mut first, "SET client_min_messages = error");
    let mut second = connect(&core);
    assert_eq!(value(&simple(&mut second, "SHOW application_name")), "");
    assert_eq!(
        value(&simple(&mut second, "SHOW client_min_messages")),
        "notice"
    );
}

#[test]
fn client_min_messages_filters_notices_but_not_info_or_errors() {
    let (core, _g) = new_core();
    let mut s = connect(&core);
    for (level, raised, commit_warning) in [
        ("notice", vec!["INFO", "NOTICE", "WARNING"], vec!["WARNING"]),
        ("warning", vec!["INFO", "WARNING"], vec!["WARNING"]),
        ("error", vec!["INFO"], vec![]),
    ] {
        simple(&mut s, &format!("SET client_min_messages = {level}"));
        for run in [simple as fn(&mut TcpStream, &str) -> _, extended] {
            assert_eq!(notices(&run(&mut s, RAISE_ALL)), raised, "{level}");
            assert_eq!(notices(&run(&mut s, "COMMIT")), commit_warning, "{level}");
            let r = run(&mut s, "SELECT 1 / 0");
            assert_eq!(field(body_of(&r, b'E'), b'S'), "ERROR", "{level}");
        }
    }
}

/// 一時表と同名の設定値・設定名でも拡張クエリで実行でき、`search_path` の変更後も
/// 準備済みの `SHOW` が動く。
#[test]
fn prepared_show_survives_search_path_change_and_temp_table_names() {
    let (core, _g) = new_core();
    let mut s = connect(&core);
    send_length_prefixed_message(
        &mut s,
        b'P',
        &parse_body("p", "SHOW client_min_messages", 0),
    );
    send_length_prefixed_message(&mut s, b'S', &[]);
    until_ready(&mut s);
    simple(&mut s, "CREATE TEMP TABLE warning (a text)");
    assert_eq!(
        tag(&extended(&mut s, "SET client_min_messages TO warning")),
        "SET"
    );
    simple(&mut s, "SET search_path TO public");
    send_length_prefixed_message(&mut s, b'B', b"\0p\0\0\0\0\0\0\0");
    send_length_prefixed_message(&mut s, b'E', &execute_body("", 0));
    send_length_prefixed_message(&mut s, b'S', &[]);
    let r = until_ready(&mut s);
    assert_eq!(value(&r), "warning");
}

/// 起動パラメータ `application_name` は `SHOW`・`current_setting` が返し、`RESET`・`RESET ALL`・
/// `DISCARD ALL`・`DEFAULT` の戻り先になる（PostgreSQL 17.11 の実測と同じ）。
#[test]
fn startup_application_name_is_shown_and_is_the_reset_value() {
    let (core, _g) = new_core();
    let mut s = connect_with(&core, &[("application_name", "boot")]);
    let show = |s: &mut TcpStream| value(&simple(s, "SHOW application_name"));
    assert_eq!(show(&mut s), "boot");
    assert_eq!(
        value(&extended(
            &mut s,
            "SELECT current_setting('application_name')"
        )),
        "boot"
    );
    for reset in [
        "RESET application_name",
        "SET application_name TO DEFAULT",
        "SELECT set_config('application_name', NULL, false)",
        "RESET ALL",
        "DISCARD ALL",
    ] {
        simple(&mut s, "SET application_name = ''");
        assert_eq!(show(&mut s), "", "{reset}");
        simple(&mut s, reset);
        assert_eq!(show(&mut s), "boot", "{reset}");
    }
    // 拡張クエリでも引用の有無を見分ける。
    assert_eq!(
        tag(&extended(&mut s, "SET application_name TO \"default\"")),
        "SET"
    );
    assert_eq!(show(&mut s), "default");
    let mut other = connect(&core);
    assert_eq!(show(&mut other), "");
}

/// 起動時の値も `SET` と同じ正規化を通す。長い値・非 ASCII・制御文字・重複指定は接続を拒否しない。
#[test]
fn startup_application_name_is_cleaned_like_set_and_never_rejects() {
    let (core, _g) = new_core();
    for (params, expected) in [
        (vec![("application_name", "a".repeat(80))], "a".repeat(63)),
        (
            vec![("application_name", "é".repeat(40))],
            "\\xc3\\xa9".repeat(31),
        ),
        (
            vec![("application_name", "x\ty\n".to_string())],
            "x\\x09y\\x0a".to_string(),
        ),
        (
            vec![
                ("application_name", "first".to_string()),
                ("Application_Name", "last".to_string()),
            ],
            "last".to_string(),
        ),
    ] {
        let params: Vec<(&str, &str)> = params.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let mut s = connect_with(&core, &params);
        assert_eq!(value(&simple(&mut s, "SHOW application_name")), expected);
    }
}
