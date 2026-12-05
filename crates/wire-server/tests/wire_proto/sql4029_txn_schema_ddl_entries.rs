//! pg wire 経由の SCHEMA 配下の `CREATE [UNIQUE] INDEX`・`DROP INDEX`・`DROP TABLE`・`ALTER TABLE` の入口別の固定
//! （SQL-80・TABLE-27 のポインタ、Issue #4029。設計記録: `docs/design/explicit-transaction.md`「#4029 の実装記録」）。
//! 簡易クエリの明示 Tx・複数文メッセージの暗黙 Tx・拡張クエリ（DDL の前後に Parse）・COPY の後の DDL・3 テナントを通す。

use crate::common::*;
use crate::temp_db;

use std::net::TcpStream;
use std::sync::Arc;

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::storage::Storage;

fn new_core() -> (Arc<EngineCore>, temp_db::CleanupGuard) {
    let path = temp_db::unique_db_path("sql4029-wire");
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

/// alice・bob・carol（それぞれ別テナント）の接続。
fn connect3(core: Arc<EngineCore>) -> [TcpStream; 3] {
    let users_path = write_user_store_file(&[
        ("alice", "tenant-a", "correct-horse"),
        ("bob", "tenant-b", "battery-staple"),
        ("carol", "tenant-c", "staple-battery"),
    ]);
    let addr = spawn_server_with_engine_ddl_users(&users_path, core, &["alice", "bob", "carol"]);
    [
        authenticate_to_ready_for_query(addr, "alice", "correct-horse"),
        authenticate_to_ready_for_query(addr, "bob", "battery-staple"),
        authenticate_to_ready_for_query(addr, "carol", "staple-battery"),
    ]
}

/// 応答を `ReadyForQuery` まで読み、`<タグ・エラー>|<状態>` に整える。他のメッセージ（通知・Parse/Bind の完了）は読み飛ばす。
fn drain(stream: &mut TcpStream) -> String {
    let mut parts: Vec<String> = Vec::new();
    loop {
        let (kind, body) = read_message(stream);
        match kind {
            b'C' => parts.push(String::from_utf8_lossy(&body[..body.len() - 1]).into_owned()),
            b'E' => parts.push(format!("ERR {}", sqlstate_of(&body))),
            b'Z' => {
                return format!("{}|{}", parts.join(","), body[0] as char);
            }
            _ => {}
        }
    }
}

fn sqlstate_of(body: &[u8]) -> String {
    let mut i = 0;
    while let Some(&t) = body.get(i) {
        if t == 0 {
            break;
        }
        let rest = &body[i + 1..];
        let end = rest.iter().position(|&b| b == 0).unwrap_or(rest.len());
        if t == b'C' {
            return String::from_utf8_lossy(&rest[..end]).into_owned();
        }
        i += 1 + end + 1;
    }
    "?".to_string()
}

/// 簡易クエリ 1 文（または複数文メッセージ）の応答。
fn run(stream: &mut TcpStream, sql: &str) -> String {
    send_simple_query(stream, sql);
    drain(stream)
}

fn bind_body(portal: &str, statement: &str) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(portal.as_bytes());
    body.push(0);
    body.extend_from_slice(statement.as_bytes());
    body.push(0);
    body.extend_from_slice(&0i16.to_be_bytes());
    body.extend_from_slice(&0i16.to_be_bytes());
    body.extend_from_slice(&0i16.to_be_bytes());
    body
}

fn sync(stream: &mut TcpStream) {
    send_length_prefixed_message(stream, b'S', b"");
}

/// 拡張クエリの Parse だけ（`Sync` まで読む）。
fn ext_parse(stream: &mut TcpStream, statement: &str, sql: &str) -> String {
    send_length_prefixed_message(stream, b'P', &parse_body(statement, sql, 0));
    sync(stream);
    drain(stream)
}

/// 拡張クエリの Bind・Execute（`Sync` まで読む）。
fn ext_exec(stream: &mut TcpStream, statement: &str) -> String {
    send_length_prefixed_message(stream, b'B', &bind_body("", statement));
    send_length_prefixed_message(stream, b'E', &execute_body("", 0));
    sync(stream);
    drain(stream)
}

/// 拡張クエリの 1 文（Parse → Bind → Execute）。
fn ext_run(stream: &mut TcpStream, sql: &str) -> String {
    let p = ext_parse(stream, "", sql);
    if p.starts_with('|') {
        ext_exec(stream, "")
    } else {
        p
    }
}

/// `COPY ... FROM STDIN` を送り、`CopyInResponse` ならデータ・`CopyDone` まで進めて応答を返す。拒否ならその応答。
fn copy(stream: &mut TcpStream, sql: &str, data: &[u8]) -> String {
    send_simple_query(stream, sql);
    let (kind, body) = read_message(stream);
    if kind == b'E' {
        return format!("ERR {}|{}", sqlstate_of(&body), {
            let (_, z) = read_message(stream);
            z[0] as char
        });
    }
    assert_eq!(kind, b'G', "CopyInResponse for {sql}");
    send_length_prefixed_message(stream, b'd', data);
    send_length_prefixed_message(stream, b'c', b"");
    drain(stream)
}

fn count_rows(stream: &mut TcpStream, table: &str) -> String {
    run(
        stream,
        &format!("SELECT id FROM {table} ORDER BY id LIMIT 10;"),
    )
}

/// SCHEMA `s`（表 `t` に 2 行・索引 `i`）を autocommit で用意する。
fn seed(stream: &mut TcpStream, rows: &[(i64, &str)]) {
    for sql in [
        "CREATE SCHEMA s;",
        "CREATE TABLE s.t (id BIGINT PRIMARY KEY, body TEXT);",
        "CREATE INDEX i ON s.t (body);",
    ] {
        assert!(run(stream, sql).ends_with("|I"), "{sql}");
    }
    for (id, body) in rows {
        let sql = format!("INSERT INTO s.t (id, body) VALUES ({id}, '{body}');");
        assert_eq!(run(stream, &sql), "INSERT 0 1|I", "{sql}");
    }
}

const ROWS: &[(i64, &str)] = &[(1, "a"), (2, "b")];

/// (名前, DDL, タグ, 確定後に同じ DDL を再実行したときのエラー)。
const DDLS: &[(&str, &str, &str, Option<&str>)] = &[
    (
        "create_index",
        "CREATE INDEX i2 ON s.t (body);",
        "CREATE INDEX",
        Some("42P07"),
    ),
    (
        "create_unique_index",
        "CREATE UNIQUE INDEX u ON s.t (id);",
        "CREATE INDEX",
        Some("42P07"),
    ),
    ("drop_index", "DROP INDEX s.i;", "DROP INDEX", Some("42704")),
    ("drop_table", "DROP TABLE s.t;", "DROP TABLE", Some("42P01")),
    (
        "alter_add_column",
        "ALTER TABLE s.t ADD COLUMN c2 INTEGER DEFAULT 7;",
        "ALTER TABLE",
        Some("42701"),
    ),
    (
        "alter_drop_column",
        "ALTER TABLE s.t DROP COLUMN body;",
        "ALTER TABLE",
        Some("42703"),
    ),
    (
        "alter_set_not_null",
        "ALTER TABLE s.t ALTER COLUMN body SET NOT NULL;",
        "ALTER TABLE",
        None,
    ),
    (
        "alter_add_unique",
        "ALTER TABLE s.t ADD CONSTRAINT u1 UNIQUE (body);",
        "ALTER TABLE",
        Some("42P07"),
    ),
];

/// psql 形の明示 Tx: 各 DDL は `T` のまま受理され、ROLLBACK では何も残らず（同じ DDL が autocommit で通る）、COMMIT では
/// 確定する（同じ DDL を再実行すると既存・不在のエラーになる）。
#[test]
fn psql_style_ddl_commits_and_rolls_back_for_every_form() {
    for (name, ddl, tag, again) in DDLS {
        let (core, _g) = new_core();
        let [mut a, _, _] = connect3(core);
        seed(&mut a, ROWS);
        assert_eq!(run(&mut a, "BEGIN;"), "BEGIN|T");
        assert_eq!(run(&mut a, ddl), format!("{tag}|T"), "{name}");
        assert_eq!(run(&mut a, "ROLLBACK;"), "ROLLBACK|I");
        assert_eq!(count_rows(&mut a, "s.t"), "SELECT 2|I", "{name}");
        assert_eq!(
            run(&mut a, ddl),
            format!("{tag}|I"),
            "{name}: nothing remained"
        );

        let (core, _g) = new_core();
        let [mut a, _, _] = connect3(core);
        seed(&mut a, ROWS);
        assert_eq!(run(&mut a, "BEGIN;"), "BEGIN|T");
        assert_eq!(run(&mut a, ddl), format!("{tag}|T"), "{name}");
        assert_eq!(run(&mut a, "COMMIT;"), "COMMIT|I");
        match again {
            Some(code) => assert_eq!(run(&mut a, ddl), format!("ERR {code}|I"), "{name}"),
            None => assert_eq!(run(&mut a, ddl), format!("{tag}|I"), "{name}"),
        }
    }
}

/// 後続の `SELECT`（簡易・DDL の後に Parse した拡張・DDL の前に Parse した拡張）の応答。
/// 閉じる印の無い DDL は受理（2 行）。索引の作成の後の拡張クエリは固定文言（受け皿 #3700）、`DROP INDEX` の後はどの入口も固定文言、
/// `DROP TABLE` の後は表が無い（`42P01`）。
fn follow_traces(ddl: &str) -> [String; 3] {
    let mut out = Vec::new();
    for mode in ["simple", "ext", "ext-before"] {
        let (core, _g) = new_core();
        let [mut a, _, _] = connect3(core);
        seed(&mut a, ROWS);
        run(&mut a, "BEGIN;");
        if mode == "ext-before" {
            let p = ext_parse(&mut a, "pre", "SELECT id FROM s.t ORDER BY id");
            assert_eq!(p, "|T");
        }
        assert!(run(&mut a, ddl).ends_with("|T"));
        out.push(match mode {
            "simple" => count_rows(&mut a, "s.t"),
            "ext" => ext_run(&mut a, "SELECT id FROM s.t ORDER BY id"),
            _ => ext_exec(&mut a, "pre"),
        });
    }
    let [x, y, z] = <[String; 3]>::try_from(out).expect("3");
    [x, y, z]
}

#[test]
fn follow_statements_per_entry_match_the_documented_matrix() {
    let ok = "SELECT 2|T".to_string();
    for ddl in [
        "ALTER TABLE s.t ADD COLUMN c2 INTEGER DEFAULT 7;",
        "ALTER TABLE s.t ALTER COLUMN body SET NOT NULL;",
        "ALTER TABLE s.t ADD CONSTRAINT u1 UNIQUE (body);",
    ] {
        assert_eq!(
            follow_traces(ddl),
            [ok.clone(), ok.clone(), ok.clone()],
            "{ddl}"
        );
    }
    let [s, e, b] = follow_traces("DROP TABLE s.t;");
    for t in [&s, &e, &b] {
        assert_eq!(t, "ERR 42P01|E");
    }
}

/// 索引の作成の後の拡張クエリは固定文言で閉じる（簡易クエリは受理）。
// tracked: #3700
#[test]
fn extended_follow_after_create_index_is_closed() {
    for ddl in [
        "CREATE INDEX i2 ON s.t (body);",
        "CREATE UNIQUE INDEX u ON s.t (id);",
    ] {
        let [s, e, b] = follow_traces(ddl);
        assert_eq!(s, "SELECT 2|T", "{ddl}");
        for t in [&e, &b] {
            assert!(
                t.starts_with("ERR 0A000") && t.ends_with("|E"),
                "{ddl}: {t}"
            );
        }
    }
}

/// `DROP INDEX` の後の非 DDL 文は、どの入口でも固定文言で閉じ、ROLLBACK で戻る。
// intentional: docs/design/explicit-transaction.md
#[test]
fn follow_after_drop_index_is_closed_for_every_entry() {
    let [s, e, b] = follow_traces("DROP INDEX s.i;");
    for t in [&s, &e, &b] {
        assert!(t.starts_with("ERR 0A000") && t.ends_with("|E"), "{t}");
    }
}

/// 暗黙 Tx（`DDL; SELECT` の複数文メッセージ）。受理される組は一体で確定し、拒否される組はメッセージ全体が戻る。
// intentional: docs/design/explicit-transaction.md
#[test]
fn implicit_transaction_messages_commit_or_roll_back_as_a_whole() {
    for (name, ddl, tag, _) in DDLS {
        let (core, _g) = new_core();
        let [mut a, _, _] = connect3(core);
        seed(&mut a, ROWS);
        let msg = format!("{ddl} SELECT id FROM s.t ORDER BY id");
        let got = run(&mut a, &msg);
        match *name {
            "drop_index" => {
                assert!(
                    got.contains("ERR 0A000") && got.ends_with("|I"),
                    "{name}: {got}"
                );
                // 全体が戻る: 索引はまだ在り、もう一度 DROP できる。
                assert_eq!(run(&mut a, ddl), format!("{tag}|I"), "{name}");
            }
            "drop_table" => {
                assert!(
                    got.contains("ERR 42P01") && got.ends_with("|I"),
                    "{name}: {got}"
                );
                assert_eq!(count_rows(&mut a, "s.t"), "SELECT 2|I", "{name}");
            }
            _ => assert_eq!(got, format!("{tag},SELECT 2|I"), "{name}"),
        }
    }
}

/// `COPY ... FROM STDIN` の後に DDL を流す（同じ Tx）。重複本文を入れた後の一意索引・一意制約は `23505` で Tx が失敗し、
/// ROLLBACK で COPY ごと戻る。それ以外は COMMIT で COPY の行と DDL が確定する。
#[test]
fn ddl_after_copy_commits_or_fails_the_whole_transaction() {
    for (name, ddl, tag, _) in DDLS {
        let (core, _g) = new_core();
        let [mut a, _, _] = connect3(core);
        seed(&mut a, ROWS);
        run(&mut a, "BEGIN;");
        assert_eq!(
            copy(&mut a, "COPY s.t (id, body) FROM STDIN;", b"50\tn50\n"),
            "COPY 1|T",
            "{name}"
        );
        assert_eq!(run(&mut a, ddl), format!("{tag}|T"), "{name}");
        assert_eq!(run(&mut a, "COMMIT;"), "COMMIT|I");
        let want = if *name == "drop_table" {
            "ERR 42P01|I"
        } else {
            "SELECT 3|I"
        };
        assert_eq!(count_rows(&mut a, "s.t"), want, "{name}");
    }
    for ddl in [
        "CREATE UNIQUE INDEX ub ON s.t (body);",
        "ALTER TABLE s.t ADD CONSTRAINT u1 UNIQUE (body);",
    ] {
        let (core, _g) = new_core();
        let [mut a, _, _] = connect3(core);
        seed(&mut a, ROWS);
        run(&mut a, "BEGIN;");
        assert_eq!(
            copy(&mut a, "COPY s.t (id, body) FROM STDIN;", b"50\ta\n"),
            "COPY 1|T"
        );
        assert_eq!(run(&mut a, ddl), "ERR 23505|E", "{ddl}");
        assert_eq!(run(&mut a, "ROLLBACK;"), "ROLLBACK|I");
        assert_eq!(count_rows(&mut a, "s.t"), "SELECT 2|I", "{ddl}");
    }
}

/// DDL の後の `COPY ... FROM STDIN`: `DROP INDEX`・`DROP TABLE` の後は固定文言で閉じ、それ以外は受理される。
// tracked: #3693
// intentional: docs/design/explicit-transaction.md
#[test]
fn copy_after_ddl_matrix() {
    for (name, ddl, tag, _) in DDLS {
        let (core, _g) = new_core();
        let [mut a, _, _] = connect3(core);
        seed(&mut a, ROWS);
        run(&mut a, "BEGIN;");
        assert_eq!(run(&mut a, ddl), format!("{tag}|T"), "{name}");
        let got = copy(&mut a, "COPY s.t (id, body) FROM STDIN;", b"50\tn50\n");
        match *name {
            "drop_index" | "drop_table" => {
                assert_eq!(got, "ERR 0A000|E", "{name}");
            }
            "alter_drop_column" => assert_eq!(got, "ERR 42703|E", "{name}"),
            _ => assert_eq!(got, "COPY 1|T", "{name}"),
        }
        let end = run(&mut a, "ROLLBACK;");
        assert!(end.ends_with("|I"), "{name}: {end}");
    }
}

/// 3 テナントが同名の SCHEMA・表・索引を持つ世界。alice の応答の列は、bob・carol の有無で変わらない。
fn alice_trace(with_others: bool) -> Vec<String> {
    let mut out = Vec::new();
    let mut ddls: Vec<&str> = DDLS.iter().map(|d| d.1).collect();
    ddls.extend([
        "DROP TABLE bobonly.t;",
        "CREATE INDEX x ON bobonly.t (id);",
        "ALTER TABLE bobonly.t ADD COLUMN c INTEGER;",
        "DROP INDEX bobonly.i;",
    ]);
    for ddl in ddls {
        let (core, _g) = new_core();
        let [mut a, mut b, mut c] = connect3(core);
        seed(&mut a, ROWS);
        if with_others {
            seed(&mut b, &[(1, "a"), (2, "b"), (11, "bb")]);
            seed(&mut c, &[(21, "cc")]);
            for sql in [
                "CREATE SCHEMA bobonly;",
                "CREATE TABLE bobonly.t (id BIGINT PRIMARY KEY);",
            ] {
                assert!(run(&mut b, sql).ends_with("|I"));
            }
        }
        out.push(run(&mut a, "BEGIN;"));
        out.push(run(&mut a, ddl));
        out.push(ext_run(&mut a, "SELECT id FROM s.t ORDER BY id"));
        out.push(run(&mut a, "ROLLBACK;"));
        out.push(run(&mut a, ddl));
        out.push(run(&mut a, &format!("{ddl} SELECT id FROM s.t")));
        out.push(count_rows(&mut a, "s.t"));
        if with_others {
            // bob・carol の行は alice の DDL で変わらない。
            assert_eq!(count_rows(&mut b, "s.t"), "SELECT 3|I", "{ddl}");
            assert_eq!(count_rows(&mut c, "s.t"), "SELECT 1|I", "{ddl}");
        }
    }
    out
}

#[test]
fn responses_do_not_depend_on_other_tenants_objects() {
    let with = alice_trace(true);
    let without = alice_trace(false);
    assert_eq!(with, without);
    for line in &with {
        assert!(!line.contains("bob") && !line.contains("carol"), "{line}");
    }
}
