//! pg wire 経由の、Tx 内の `SET SCHEMA` と中身の無い SCHEMA の `DROP SCHEMA`（RESTRICT）の後の後続文（SQL-80・
//! TABLE-27 のポインタ、Issue #4338。設計記録: `docs/design/explicit-transaction.md`「#4338 の実装記録」）。
//! psql 形（簡易クエリの明示 Tx・複数文メッセージの暗黙 Tx）と拡張クエリ・`COPY` を通し、行数で `public` の同名の表と
//! 見分ける。

use crate::common::*;
use crate::temp_db;

use std::net::TcpStream;
use std::sync::Arc;

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::storage::Storage;

/// `public.t` は 3 行、`s.t` は 2 行。`s2`・`e` は空。`search_path` は `s, public`。
fn session() -> (TcpStream, temp_db::CleanupGuard) {
    let path = temp_db::unique_db_path("sql4338-wire");
    let guard = temp_db::CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    let core = Arc::new(EngineCore::from_storage(
        storage,
        Box::new(CpuScalarProvider),
    ));
    let users_path = write_user_store_file(&[("alice", "tenant-a", "correct-horse")]);
    let addr = spawn_server_with_engine_ddl_users(&users_path, core, &["alice"]);
    let mut stream = authenticate_to_ready_for_query(addr, "alice", "correct-horse");
    for sql in [
        "CREATE TABLE t (id BIGINT PRIMARY KEY, body TEXT)",
        "CREATE SCHEMA s",
        "CREATE SCHEMA s2",
        "CREATE SCHEMA e",
        "CREATE TABLE s.t (id BIGINT PRIMARY KEY, body TEXT)",
    ] {
        assert!(run(&mut stream, sql).ends_with("|I"), "{sql}");
    }
    for (table, id) in [("public.t", 1), ("public.t", 2), ("public.t", 3)]
        .into_iter()
        .chain([("s.t", 1), ("s.t", 2)])
    {
        let sql = format!("INSERT INTO {table} (id, body) VALUES ({id}, 'x')");
        assert_eq!(run(&mut stream, &sql), "INSERT 0 1|I", "{sql}");
    }
    assert!(run(&mut stream, "SET search_path TO s, public").ends_with("|I"));
    (stream, guard)
}

/// 応答を `ReadyForQuery` まで読み、`<タグ・エラー>|<状態>` に整える。
fn drain(stream: &mut TcpStream) -> String {
    let mut parts: Vec<String> = Vec::new();
    loop {
        let (kind, body) = read_message(stream);
        match kind {
            b'C' => parts.push(String::from_utf8_lossy(&body[..body.len() - 1]).into_owned()),
            b'E' => {
                let sqlstate = body
                    .split(|&b| b == 0)
                    .find_map(|f| f.strip_prefix(b"C"))
                    .map(|c| String::from_utf8_lossy(c).into_owned());
                parts.push(format!("ERR {}", sqlstate.unwrap_or_default()));
            }
            b'Z' => return format!("{}|{}", parts.join(","), body[0] as char),
            _ => {}
        }
    }
}

fn run(stream: &mut TcpStream, sql: &str) -> String {
    send_simple_query(stream, sql);
    drain(stream)
}

/// 拡張クエリの 1 文（Parse → Bind → Execute → Sync）。
fn ext_run(stream: &mut TcpStream, sql: &str) -> String {
    send_length_prefixed_message(stream, b'P', &parse_body("", sql, 0));
    // 無名の portal・statement、書式・引数・結果書式はいずれも 0 個。
    send_length_prefixed_message(stream, b'B', &[0; 8]);
    send_length_prefixed_message(stream, b'E', &execute_body("", 0));
    send_length_prefixed_message(stream, b'S', b"");
    drain(stream)
}

/// 拡張クエリの `COPY ... FROM STDIN`。取り込み中に届いた Sync は無視されるため、`CopyDone` の後にもう 1 つ送る。
fn ext_copy_in_row(stream: &mut TcpStream, sql: &str) -> String {
    send_length_prefixed_message(stream, b'P', &parse_body("", sql, 0));
    send_length_prefixed_message(stream, b'B', &[0; 8]);
    send_length_prefixed_message(stream, b'E', &execute_body("", 0));
    send_length_prefixed_message(stream, b'S', b"");
    loop {
        match read_message(stream).0 {
            b'1' | b'2' => {}
            kind => {
                assert_eq!(kind, b'G', "CopyInResponse for {sql}");
                break;
            }
        }
    }
    send_length_prefixed_message(stream, b'd', b"51\tn51\n");
    send_length_prefixed_message(stream, b'c', b"");
    send_length_prefixed_message(stream, b'S', b"");
    drain(stream)
}

fn copy_in_row(stream: &mut TcpStream, sql: &str) -> String {
    send_simple_query(stream, sql);
    let (kind, _) = read_message(stream);
    assert_eq!(kind, b'G', "CopyInResponse for {sql}");
    send_length_prefixed_message(stream, b'd', b"50\tn50\n");
    send_length_prefixed_message(stream, b'c', b"");
    drain(stream)
}

/// `(DDL, タグ, DDL の後の未修飾 `t` の行数, SCHEMA 側の表の名前)`。
const CASES: &[(&str, &str, usize, &str)] = &[
    ("ALTER TABLE s.t SET SCHEMA s2", "ALTER TABLE", 3, "s2.t"),
    ("DROP SCHEMA e", "DROP SCHEMA", 2, "s.t"),
];

#[test]
fn psql_style_follow_statements_after_set_schema_and_empty_schema_drop() {
    for (ddl, tag, unqualified, moved) in CASES {
        let (mut a, _g) = session();
        assert_eq!(run(&mut a, "BEGIN"), "BEGIN|T");
        assert_eq!(run(&mut a, ddl), format!("{tag}|T"), "{ddl}");
        let bare = format!("SELECT {unqualified}|T");
        assert_eq!(run(&mut a, "SELECT id FROM t LIMIT 10"), bare, "{ddl}");
        assert_eq!(ext_run(&mut a, "SELECT id FROM t LIMIT 10"), bare, "{ddl}");
        let qualified = format!("SELECT id FROM {moved} LIMIT 10");
        assert_eq!(run(&mut a, &qualified), "SELECT 2|T", "{ddl}");
        let insert = format!("INSERT INTO {moved} (id, body) VALUES (9, 'n')");
        assert_eq!(run(&mut a, &insert), "INSERT 0 1|T", "{ddl}");
        let copy = format!("COPY {moved} (id, body) FROM STDIN");
        assert_eq!(copy_in_row(&mut a, &copy), "COPY 1|T", "{ddl}");
        assert_eq!(ext_copy_in_row(&mut a, &copy), "COPY 1|T", "{ddl}");
        assert_eq!(run(&mut a, "COMMIT"), "COMMIT|I");
        assert_eq!(run(&mut a, &qualified), "SELECT 5|I", "{ddl}");
        assert_eq!(
            run(&mut a, "SELECT id FROM public.t LIMIT 10"),
            "SELECT 3|I",
            "{ddl}"
        );
    }
}

#[test]
fn implicit_transaction_messages_after_set_schema_and_empty_schema_drop() {
    for (ddl, tag, unqualified, _) in CASES {
        let (mut a, _g) = session();
        let message = format!("{ddl}; SELECT id FROM t LIMIT 10");
        assert_eq!(
            run(&mut a, &message),
            format!("{tag},SELECT {unqualified}|I"),
            "{ddl}"
        );
    }
}
