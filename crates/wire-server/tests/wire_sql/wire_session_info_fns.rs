//! `version()`・`current_database()`・`current_setting()`・`set_config()`（SQL-43・Issue #4528）の
//! pg wire 結合テスト。棚卸しの呼び出し形を簡易クエリと拡張クエリ（Describe を含む）で固定する。

use crate::common;

use crate::temp_db;

use std::net::TcpStream;
use std::sync::Arc;

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::mode::SessionState;
use engine::storage::Storage;

use common::*;

const PASSWORD: &str = "correct-horse";

fn new_core() -> (Arc<EngineCore>, temp_db::CleanupGuard) {
    let path = temp_db::unique_db_path("wire-session-info-fns");
    let guard = temp_db::CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    let core = Arc::new(EngineCore::from_storage(
        storage,
        Box::new(CpuScalarProvider),
    ));
    (core, guard)
}

/// `database` を指定して接続し、ReadyForQuery まで読む。
fn connect(core: &Arc<EngineCore>, database: &str) -> TcpStream {
    let users = write_user_store_file(&[("alice", "tenant-a", PASSWORD)]);
    let addr = spawn_server_with_engine(&users, Arc::clone(core));
    let mut stream = TcpStream::connect(addr).expect("connect");
    send_ssl_request_and_startup(&mut stream, "alice", database);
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

fn types(msgs: &[(u8, Vec<u8>)]) -> String {
    msgs.iter().map(|(t, _)| *t as char).collect()
}

/// DataRow のセル（テキスト形式）。
fn cells(body: &[u8]) -> Vec<Option<String>> {
    let mut pos = 2;
    let count = i16::from_be_bytes(body[..2].try_into().expect("count"));
    (0..count)
        .map(|_| {
            let len = i32::from_be_bytes(body[pos..pos + 4].try_into().expect("len"));
            pos += 4;
            usize::try_from(len).ok().map(|len| {
                let text = String::from_utf8_lossy(&body[pos..pos + len]).into_owned();
                pos += len;
                text
            })
        })
        .collect()
}

/// RowDescription の（列名, 型 OID）。
fn columns(body: &[u8]) -> Vec<(String, i32)> {
    let count = i16::from_be_bytes(body[..2].try_into().expect("count"));
    let mut pos = 2;
    (0..count)
        .map(|_| {
            let end = pos + body[pos..].iter().position(|b| *b == 0).expect("nul");
            let name = String::from_utf8_lossy(&body[pos..end]).into_owned();
            let oid = i32::from_be_bytes(body[end + 7..end + 11].try_into().expect("oid"));
            pos = end + 19;
            (name, oid)
        })
        .collect()
}

fn row_of(msgs: &[(u8, Vec<u8>)]) -> Vec<Option<String>> {
    let body = msgs.iter().find(|(t, _)| *t == b'D').expect("DataRow");
    cells(&body.1)
}

fn columns_of(msgs: &[(u8, Vec<u8>)]) -> Vec<(String, i32)> {
    let body = msgs
        .iter()
        .find(|(t, _)| *t == b'T')
        .expect("RowDescription");
    columns(&body.1)
}

fn sqlstate_of(msgs: &[(u8, Vec<u8>)]) -> String {
    let body = &msgs.iter().find(|(t, _)| *t == b'E').expect("error").1;
    body.split(|b| *b == 0)
        .find(|f| f.first() == Some(&b'C'))
        .map(|f| String::from_utf8_lossy(&f[1..]).into_owned())
        .expect("sqlstate")
}

const TEXT_OID: i32 = 25;
const INT4_OID: i32 = 23;

/// 棚卸しの 1 形（SQL・列・行の値）。
type Form = (&'static str, Vec<(&'static str, i32)>, Vec<String>);

/// Parse → Describe(statement) → Bind → Execute → Sync。
fn extended(stream: &mut TcpStream, sql: &str, params: &[Option<&str>]) -> Vec<(u8, Vec<u8>)> {
    send_length_prefixed_message(stream, b'P', &parse_body("", sql, 0));
    let mut describe = vec![b'S'];
    describe.push(0);
    send_length_prefixed_message(stream, b'D', &describe);
    let mut bind = vec![0u8, 0u8];
    bind.extend_from_slice(&0i16.to_be_bytes());
    bind.extend_from_slice(&(params.len() as i16).to_be_bytes());
    for p in params {
        match p {
            Some(v) => {
                bind.extend_from_slice(&(v.len() as i32).to_be_bytes());
                bind.extend_from_slice(v.as_bytes());
            }
            None => bind.extend_from_slice(&(-1i32).to_be_bytes()),
        }
    }
    bind.extend_from_slice(&0i16.to_be_bytes());
    send_length_prefixed_message(stream, b'B', &bind);
    send_length_prefixed_message(stream, b'E', &execute_body("", 0));
    send_length_prefixed_message(stream, b'S', &[]);
    until_ready(stream)
}

fn show_time_zone(stream: &mut TcpStream) -> String {
    row_of(&simple(stream, "SHOW TimeZone"))[0]
        .clone()
        .expect("value")
}

#[test]
fn inventory_forms_work_in_simple_and_extended_query() {
    let (core, _g) = new_core();
    let mut s = connect(&core, "app_db");
    let version = "PostgreSQL 14.0 (fandhe-db)".to_string();
    let forms: [Form; 4] = [
        (
            "select pg_catalog.version()",
            vec![("version", TEXT_OID)],
            vec![version.clone()],
        ),
        (
            "SELECT version();",
            vec![("version", TEXT_OID)],
            vec![version.clone()],
        ),
        (
            "SELECT version(), current_setting('server_version_num')::integer as numeric_version",
            vec![("version", TEXT_OID), ("numeric_version", INT4_OID)],
            vec![version.clone(), "140000".to_string()],
        ),
        (
            "select current_database()",
            vec![("current_database", TEXT_OID)],
            vec!["app_db".to_string()],
        ),
    ];
    for (sql, want_columns, want_row) in forms {
        let want_columns: Vec<(String, i32)> = want_columns
            .into_iter()
            .map(|(n, o)| (n.to_string(), o))
            .collect();
        let want_row: Vec<Option<String>> = want_row.into_iter().map(Some).collect();
        let msgs = simple(&mut s, sql);
        assert_eq!(types(&msgs), "TDCZ", "{sql}");
        assert_eq!(columns_of(&msgs), want_columns, "{sql}");
        assert_eq!(row_of(&msgs), want_row, "{sql}");

        let msgs = extended(&mut s, sql, &[]);
        assert_eq!(types(&msgs), "1tT2DCZ", "{sql}");
        assert_eq!(columns_of(&msgs), want_columns, "{sql}");
        assert_eq!(row_of(&msgs), want_row, "{sql}");
    }
}

#[test]
fn invalid_database_name_falls_back_to_the_fixed_value() {
    let (core, _g) = new_core();
    let mut s = connect(&core, "tenant-b");
    let msgs = simple(&mut s, "SELECT current_database()");
    assert_eq!(row_of(&msgs), vec![Some("fandhe_db".to_string())]);
}

/// 別テナント名と同じ `database` は表示値になるだけで、見える行は変わらない。
#[test]
fn database_naming_another_tenant_does_not_change_visible_rows() {
    let (core, _g) = new_core();
    let mut owner = SessionState::default();
    owner.allow_ddl();
    for (tenant, sql) in [
        ("tenant-a", "CREATE TABLE t (id BIGINT PRIMARY KEY, a TEXT)"),
        (
            "tenant-a",
            "INSERT INTO t (id, a) VALUES (1, 'mine') USING OPERATION_ID 'a1'",
        ),
        (
            "tenant_b",
            "INSERT INTO t (id, a) VALUES (2, 'theirs') USING OPERATION_ID 'b1'",
        ),
    ] {
        let ctx = PolicyContext::new(tenant).expect("tenant");
        core.execute_sql_in_session(&ctx, &mut owner, sql)
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    }
    let rows = |s: &mut TcpStream| {
        simple(s, "SELECT a FROM t LIMIT 10")
            .iter()
            .filter(|(t, _)| *t == b'D')
            .map(|(_, body)| cells(body))
            .collect::<Vec<_>>()
    };
    let mut plain = connect(&core, "app_db");
    let mut named = connect(&core, "tenant_b");
    let msgs = simple(&mut named, "SELECT current_database()");
    assert_eq!(row_of(&msgs), [Some("tenant_b".to_string())]);
    let visible = rows(&mut named);
    assert_eq!(visible, rows(&mut plain));
    assert!(!visible.contains(&vec![Some("theirs".to_string())]));
}

/// 名前つきの準備済み文は、実行のたびに現在の値を返す。
#[test]
fn prepared_current_setting_returns_the_value_at_execution() {
    let (core, _g) = new_core();
    let mut s = connect(&core, "app_db");
    send_length_prefixed_message(
        &mut s,
        b'P',
        &parse_body("q", "SELECT current_setting('TimeZone')", 0),
    );
    send_length_prefixed_message(&mut s, b'S', &[]);
    assert_eq!(types(&until_ready(&mut s)), "1Z");
    for tz in ["UTC", "Asia/Tokyo"] {
        simple(&mut s, &format!("SET TIME ZONE '{tz}'"));
        send_length_prefixed_message(&mut s, b'B', &bind_body("", "q"));
        send_length_prefixed_message(&mut s, b'E', &execute_body("", 0));
        send_length_prefixed_message(&mut s, b'S', &[]);
        let msgs = until_ready(&mut s);
        assert_eq!(row_of(&msgs), [Some(tz.to_string())]);
    }
}

#[test]
fn set_config_after_ddl_in_a_transaction_matches_set_in_extended_query() {
    let (core, _g) = new_core();
    let users = write_user_store_file(&[("alice", "tenant-a", PASSWORD)]);
    let addr = spawn_server_with_engine_ddl_users(&users, Arc::clone(&core), &["alice"]);
    let mut s = authenticate_to_ready_for_query(addr, "alice", PASSWORD);
    simple(&mut s, "BEGIN");
    simple(&mut s, "CREATE TABLE d (id INTEGER PRIMARY KEY)");
    for sql in [
        "SET TIME ZONE 'Asia/Tokyo'",
        "SELECT set_config('TimeZone', 'Asia/Tokyo', false)",
    ] {
        let msgs = extended(&mut s, sql, &[]);
        assert!(
            msgs.iter().all(|(t, _)| *t != b'E'),
            "{sql}: {}",
            types(&msgs)
        );
    }
    simple(&mut s, "ROLLBACK");
    assert_eq!(show_time_zone(&mut s), "UTC");
}

#[test]
fn set_config_reports_time_zone_before_ready_for_query() {
    let (core, _g) = new_core();
    let mut s = connect(&core, "app_db");
    // Django の形（リテラルと、サーバー側バインドの `$1`）。
    let msgs = simple(&mut s, "SELECT set_config('TimeZone', 'Asia/Tokyo', false)");
    assert_eq!(types(&msgs), "TDCSZ");
    assert_eq!(columns_of(&msgs), [("set_config".to_string(), TEXT_OID)]);
    assert_eq!(row_of(&msgs), [Some("Asia/Tokyo".to_string())]);
    assert_eq!(msgs[3].1, b"TimeZone\0Asia/Tokyo\0");

    let msgs = extended(
        &mut s,
        "SELECT set_config('TimeZone', $1, false)",
        &[Some("UTC")],
    );
    assert_eq!(types(&msgs), "1tT2DCSZ");
    // 引数は 1 個で text。
    assert_eq!(
        msgs[1].1,
        [&1i16.to_be_bytes()[..], &TEXT_OID.to_be_bytes()[..]].concat()
    );
    assert_eq!(row_of(&msgs), [Some("UTC".to_string())]);
    assert_eq!(show_time_zone(&mut s), "UTC");
}

#[test]
fn describe_alone_does_not_apply_set_config() {
    let (core, _g) = new_core();
    let mut s = connect(&core, "app_db");
    send_length_prefixed_message(
        &mut s,
        b'P',
        &parse_body("", "SELECT set_config('TimeZone', 'Asia/Tokyo', false)", 0),
    );
    send_length_prefixed_message(&mut s, b'D', b"S\0");
    send_length_prefixed_message(&mut s, b'S', &[]);
    assert_eq!(types(&until_ready(&mut s)), "1tTZ");
    assert_eq!(show_time_zone(&mut s), "UTC");
}

#[test]
fn failed_message_and_sync_section_revert_set_config_like_set() {
    let (core, _g) = new_core();
    let mut s = connect(&core, "app_db");
    // 同じ簡易クエリ・同じ Sync 区間の後続の失敗で、`SET TimeZone` と同じく戻る。
    let via_set = {
        simple(&mut s, "SET TIME ZONE 'Asia/Tokyo'; SELECT 1 / 0");
        let tz = show_time_zone(&mut s);
        simple(&mut s, "SET TIME ZONE 'UTC'");
        tz
    };
    let msgs = simple(
        &mut s,
        "SELECT set_config('TimeZone', 'Asia/Tokyo', false); SELECT 1 / 0",
    );
    assert_eq!(sqlstate_of(&msgs), "22012");
    assert_eq!(show_time_zone(&mut s), via_set);
    simple(&mut s, "SET TIME ZONE 'UTC'");

    for sql in [
        "SELECT set_config('TimeZone', 'Asia/Tokyo', false)",
        "SELECT 1 / 0",
    ] {
        send_length_prefixed_message(&mut s, b'P', &parse_body("", sql, 0));
        send_length_prefixed_message(&mut s, b'B', &bind_body("", ""));
        send_length_prefixed_message(&mut s, b'E', &execute_body("", 0));
    }
    send_length_prefixed_message(&mut s, b'S', &[]);
    assert_eq!(sqlstate_of(&until_ready(&mut s)), "22012");
    assert_eq!(show_time_zone(&mut s), "UTC");
}

/// intentional: docs/design/system-catalog-tenant-boundary.md
#[test]
fn rejections_are_identical_for_forbidden_and_unknown_keys() {
    let (core, _g) = new_core();
    let mut s = connect(&core, "app_db");
    let error_body = |msgs: Vec<(u8, Vec<u8>)>| {
        msgs.into_iter()
            .find(|(t, _)| *t == b'E')
            .map(|(_, body)| body)
            .expect("error")
    };
    let a = error_body(simple(&mut s, "SELECT current_setting('fandhe_db.tenant')"));
    let b = error_body(simple(&mut s, "SELECT current_setting('no_such_key')"));
    assert_eq!(a, b);
    let a = error_body(simple(
        &mut s,
        "SELECT set_config('fandhe_db.tenant', 'x', false)",
    ));
    let b = error_body(simple(
        &mut s,
        "SELECT set_config('no_such_key', 'x', false)",
    ));
    assert_eq!(a, b);
    for (sql, code) in [
        ("SELECT set_config('role', 'bob', false)", "42601"),
        ("SELECT set_config($1, 'x', false)", "42601"),
        ("SELECT current_setting($1)", "42601"),
    ] {
        assert_eq!(sqlstate_of(&extended(&mut s, sql, &[])), code, "{sql}");
    }
    // 再帰 CTE の定数アンカーは Describe の時点で拒否し、列定義を返さない。
    for call in ["version()", "current_database()"] {
        let sql = format!(
            "WITH RECURSIVE r(a) AS (SELECT {call} UNION ALL \
             SELECT a FROM r WHERE a = 'x') SELECT a FROM r"
        );
        let msgs = extended(&mut s, &sql, &[]);
        assert_eq!(sqlstate_of(&msgs), "0A000", "{sql}");
        assert!(!types(&msgs).contains('T'), "{sql}: {}", types(&msgs));
    }
}

/// 引数の引用付きの語は列参照として拒否し、設定を変えない（簡易・拡張クエリ。Issue #4597）。
/// intentional: docs/design/system-catalog-tenant-boundary.md
#[test]
fn quoted_keyword_arguments_are_rejected_without_applying() {
    let (core, _g) = new_core();
    let mut s = connect(&core, "app_db");
    simple(&mut s, "SET TIME ZONE 'Asia/Tokyo'");
    for (sql, code) in [
        ("SELECT set_config('TimeZone', \"null\", false)", "42601"),
        ("SELECT set_config('TimeZone', 'UTC', \"false\")", "42601"),
        ("SELECT current_setting(\"null\")", "42703"),
    ] {
        assert_eq!(sqlstate_of(&simple(&mut s, sql)), code, "{sql}");
        assert_eq!(sqlstate_of(&extended(&mut s, sql, &[])), code, "{sql}");
        assert_eq!(show_time_zone(&mut s), "Asia/Tokyo", "{sql}");
    }
    // `$1` は定数のまま。同じ文の引用付きの語は Describe の前に拒否する。
    let bound = "SELECT set_config('TimeZone', $1, false)";
    for value in [Some("UTC"), None] {
        let msgs = extended(&mut s, bound, &[value]);
        assert!(msgs.iter().all(|(t, _)| *t != b'E'), "{}", types(&msgs));
    }
    let quoted = "SELECT set_config('TimeZone', $1, \"false\")";
    let before = show_time_zone(&mut s);
    let msgs = extended(&mut s, quoted, &[Some("Asia/Tokyo")]);
    assert_eq!(sqlstate_of(&msgs), "42601");
    assert!(!types(&msgs).contains('T'), "{}", types(&msgs));
    assert_eq!(show_time_zone(&mut s), before);
}
