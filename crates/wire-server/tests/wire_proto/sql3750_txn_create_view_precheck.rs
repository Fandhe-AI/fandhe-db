//! pg wire 経由の DDL 済みの Tx の列別名つき・`WITH CHECK OPTION` つき `CREATE VIEW` の固定（SQL-80 のポインタ、
//! Issue #3821。設計記録: `docs/design/explicit-transaction.md`「#3821 の実装記録」）。簡易クエリの明示 Tx・psql `\bind` 形・
//! DDL の前に Parse した名前付き文・複数文メッセージの暗黙 Tx・`SAVEPOINT`・3 テナントを通す。

use crate::common::*;
use crate::temp_db;

use std::net::TcpStream;
use std::sync::Arc;

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::storage::Storage;

fn new_core() -> (Arc<EngineCore>, temp_db::CleanupGuard) {
    let path = temp_db::unique_db_path("sql3750-wire");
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

/// 応答を `ReadyForQuery` まで読み、`<タグ・エラー>|<状態>` に整える。他のメッセージは読み飛ばす。
fn drain(stream: &mut TcpStream) -> String {
    let mut parts: Vec<String> = Vec::new();
    loop {
        let (kind, body) = read_message(stream);
        match kind {
            b'C' => parts.push(String::from_utf8_lossy(&body[..body.len() - 1]).into_owned()),
            b'E' => parts.push(format!("ERR {}", sqlstate_of(&body))),
            b'Z' => {
                return format!(
                    "{}|{}",
                    parts.join(","),
                    body.first().map_or('?', |b| *b as char)
                )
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

fn describe_body(kind: u8, name: &str) -> Vec<u8> {
    let mut b = vec![kind];
    b.extend_from_slice(name.as_bytes());
    b.push(0);
    b
}

/// psql `\bind` 相当: unnamed の Parse・Bind・Describe(Portal)・Execute・Sync を一括で送る。
fn bind_shape(s: &mut TcpStream, sql: &str) -> String {
    send_length_prefixed_message(s, b'P', &parse_body("", sql, 0));
    send_length_prefixed_message(s, b'B', &bind_body("", ""));
    send_length_prefixed_message(s, b'D', &describe_body(b'P', ""));
    send_length_prefixed_message(s, b'E', &execute_body("", 0));
    send_length_prefixed_message(s, b'S', b"");
    drain(s)
}

fn parse_only(s: &mut TcpStream, name: &str, sql: &str) -> String {
    send_length_prefixed_message(s, b'P', &parse_body(name, sql, 0));
    send_length_prefixed_message(s, b'S', b"");
    drain(s)
}

fn bind_exec(s: &mut TcpStream, name: &str) -> String {
    send_length_prefixed_message(s, b'B', &bind_body("", name));
    send_length_prefixed_message(s, b'D', &describe_body(b'P', ""));
    send_length_prefixed_message(s, b'E', &execute_body("", 0));
    send_length_prefixed_message(s, b'S', b"");
    drain(s)
}

/// 共有の表 `t`（alice が作り、各テナントが自分の行を入れる）と、各テナントの行。
fn seed(core: Arc<EngineCore>) -> [TcpStream; 3] {
    let mut c = connect3(core);
    assert_eq!(
        run(
            &mut c[0],
            "CREATE TABLE t (id BIGINT PRIMARY KEY, n BIGINT);"
        ),
        "CREATE TABLE|I"
    );
    for (i, base) in [0i64, 1000, 2000].iter().enumerate() {
        let sql = format!(
            "INSERT INTO t (id, n) VALUES ({}, 10), ({}, 20);",
            base + 1,
            base + 2
        );
        assert_eq!(run(&mut c[i], &sql), "INSERT 0 2|I", "{sql}");
    }
    c
}

const ADD_Z: &str = "ALTER TABLE t ADD COLUMN z BIGINT;";
const ALIAS: &str =
    "CREATE VIEW v (a, b, c) AS SELECT id, n, z FROM t WHERE n > 0 WITH CHECK OPTION;";

/// (名前, 先行 DDL, 1 文, 期待する SQLSTATE（受理は None）)
const CASES: &[(&str, &str, &str, Option<&str>)] = &[
    ("alias and check option", ADD_Z, ALIAS, None),
    (
        "check option cascaded",
        "CREATE SEQUENCE zz;",
        "CREATE VIEW v AS SELECT id, n FROM t WHERE n > 0 WITH CASCADED CHECK OPTION;",
        None,
    ),
    (
        "too many aliases",
        ADD_Z,
        "CREATE VIEW v (a, b, c, d) AS SELECT id, n, z FROM t;",
        Some("42601"),
    ),
    (
        "duplicate aliases",
        ADD_Z,
        "CREATE VIEW v (a, a) AS SELECT id, n FROM t;",
        Some("42701"),
    ),
    (
        "dropped column",
        "ALTER TABLE t DROP COLUMN n;",
        "CREATE VIEW v AS SELECT id FROM t WHERE n > 0 WITH CHECK OPTION;",
        Some("42703"),
    ),
];

/// 簡易クエリの明示 Tx と `\bind` 形が同じ応答になる。受理は `T` のまま・COMMIT で確定、拒否は `E`・ROLLBACK で何も残らない。
#[test]
fn psql_style_create_view_commits_or_rolls_back() {
    for (name, ddl, stmt, expect) in CASES {
        for bind in [false, true] {
            let (core, _g) = new_core();
            let mut c = seed(core);
            let a = &mut c[0];
            assert_eq!(run(a, "BEGIN;"), "BEGIN|T");
            assert!(run(a, ddl).ends_with("|T"), "{name}");
            let r = if bind {
                bind_shape(a, stmt)
            } else {
                run(a, stmt)
            };
            match expect {
                None => {
                    assert_eq!(r, "CREATE VIEW|T", "{name} bind={bind}");
                    assert_eq!(run(a, "COMMIT;"), "COMMIT|I");
                    assert_eq!(
                        run(a, "SELECT * FROM v;"),
                        "SELECT 2|I",
                        "{name} bind={bind}"
                    );
                    assert_eq!(run(a, "CREATE VIEW v AS SELECT id FROM t;"), "ERR 42P07|I");
                }
                Some(code) => {
                    assert_eq!(r, format!("ERR {code}|E"), "{name} bind={bind}");
                    assert_eq!(run(a, "ROLLBACK;"), "ROLLBACK|I");
                    assert_eq!(
                        run(a, "SELECT a FROM v;"),
                        "ERR 42P01|I",
                        "{name} bind={bind}"
                    );
                    assert_eq!(
                        run(a, "CREATE VIEW v AS SELECT id FROM t;"),
                        "CREATE VIEW|I"
                    );
                }
            }
        }
    }
}

/// DDL の前に名前付きで Parse した文を、DDL の後に Bind・Execute する。
#[test]
fn named_statement_parsed_before_ddl_runs_after_it() {
    let (core, _g) = new_core();
    let mut c = seed(core);
    let a = &mut c[0];
    assert_eq!(run(a, "BEGIN;"), "BEGIN|T");
    assert_eq!(parse_only(a, "p1", ALIAS), "|T");
    assert_eq!(run(a, ADD_Z), "ALTER TABLE|T");
    assert_eq!(bind_exec(a, "p1"), "CREATE VIEW|T");
    assert_eq!(run(a, "COMMIT;"), "COMMIT|I");
    assert_eq!(run(a, "SELECT a FROM v;"), "SELECT 2|I");
}

/// `SAVEPOINT`・失敗・`ROLLBACK TO`・積み直し・COMMIT と、COMMIT 後の autocommit。
#[test]
fn savepoint_rewind_over_the_wire() {
    let (core, _g) = new_core();
    let mut c = seed(core);
    let a = &mut c[0];
    assert_eq!(run(a, "BEGIN;"), "BEGIN|T");
    assert_eq!(run(a, ADD_Z), "ALTER TABLE|T");
    assert_eq!(run(a, "SAVEPOINT sp;"), "SAVEPOINT|T");
    assert_eq!(
        run(a, "CREATE VIEW v (a, a) AS SELECT id, n FROM t;"),
        "ERR 42701|E"
    );
    assert_eq!(run(a, "ROLLBACK TO sp;"), "ROLLBACK|T");
    assert_eq!(bind_shape(a, ALIAS), "CREATE VIEW|T");
    assert_eq!(run(a, "COMMIT;"), "COMMIT|I");
    assert_eq!(run(a, "SELECT a FROM v;"), "SELECT 2|I");
    // CHECK OPTION に反する INSERT は 44000。
    assert_eq!(
        run(a, "INSERT INTO v (a, b, c) VALUES (50, -5, 3);"),
        "ERR 44000|I"
    );
    assert_eq!(
        run(a, "INSERT INTO v (a, b, c) VALUES (50, 5, 3);"),
        "INSERT 0 1|I"
    );
    // `ROLLBACK TO` の後に COMMIT すると、ビューは残らず DDL だけが残る。
    let (core, _g) = new_core();
    let mut c = seed(core);
    let a = &mut c[0];
    assert_eq!(run(a, "BEGIN;"), "BEGIN|T");
    assert_eq!(run(a, ADD_Z), "ALTER TABLE|T");
    assert_eq!(run(a, "SAVEPOINT sp;"), "SAVEPOINT|T");
    assert_eq!(run(a, ALIAS), "CREATE VIEW|T");
    assert_eq!(run(a, "ROLLBACK TO sp;"), "ROLLBACK|T");
    assert_eq!(run(a, "COMMIT;"), "COMMIT|I");
    assert_eq!(run(a, "SELECT a FROM v;"), "ERR 42P01|I");
    assert_eq!(run(a, "SELECT z FROM t;"), "SELECT 2|I");
}

/// 複数文メッセージ（暗黙 Tx）は受理ならメッセージ一体で確定し、拒否ならメッセージ全体が戻る。
#[test]
fn implicit_transaction_message_commits_or_rolls_back_as_a_whole() {
    let (core, _g) = new_core();
    let mut c = seed(core);
    let a = &mut c[0];
    assert_eq!(
        run(a, &format!("{ADD_Z} {ALIAS}")),
        "ALTER TABLE,CREATE VIEW|I"
    );
    assert_eq!(run(a, "SELECT a FROM v;"), "SELECT 2|I");
    let (core, _g) = new_core();
    let mut c = seed(core);
    let a = &mut c[0];
    assert_eq!(
        run(
            a,
            &format!("{ADD_Z} CREATE VIEW v (a, a) AS SELECT id, n FROM t;")
        ),
        "ALTER TABLE,ERR 42701|I"
    );
    assert_eq!(run(a, "SELECT a FROM v;"), "ERR 42P01|I");
    assert_eq!(
        run(a, "SELECT z FROM t;"),
        "ERR 42703|I",
        "the leading ddl is rolled back"
    );
}

/// alice の応答は他テナントの表・SCHEMA の有無で変わらず、bob・carol の行も変わらない。他テナントの SCHEMA を指す文は
/// 誰も持たない世界と同じ応答になる。
#[test]
fn responses_do_not_depend_on_other_tenants() {
    let forms = [
        "CREATE VIEW v (a) AS SELECT id FROM bobonly.t;",
        "CREATE VIEW v AS SELECT id FROM bobonly.t WHERE id > 0 WITH CHECK OPTION;",
    ];
    let observe = |others: bool, form: &str| {
        let (core, _g) = new_core();
        let mut c = if others {
            let mut c = seed(core);
            assert_eq!(run(&mut c[1], "CREATE SCHEMA bobonly;"), "CREATE SCHEMA|I");
            assert_eq!(
                run(&mut c[1], "CREATE TABLE bobonly.t (id BIGINT PRIMARY KEY);"),
                "CREATE TABLE|I"
            );
            c
        } else {
            let mut c = connect3(core);
            assert_eq!(
                run(
                    &mut c[0],
                    "CREATE TABLE t (id BIGINT PRIMARY KEY, n BIGINT);"
                ),
                "CREATE TABLE|I"
            );
            c
        };
        let mut out = Vec::new();
        for bind in [false, true] {
            let a = &mut c[0];
            out.push(run(a, "BEGIN;"));
            out.push(run(a, ADD_Z));
            out.push(if bind {
                bind_shape(a, form)
            } else {
                run(a, form)
            });
            out.push(run(a, "ROLLBACK;"));
        }
        out.push(run(&mut c[0], &format!("{ADD_Z} {form}")));
        out.push(run(&mut c[0], "SELECT z FROM t;"));
        if others {
            assert_eq!(run(&mut c[1], "SELECT id FROM t;"), "SELECT 2|I");
            assert_eq!(run(&mut c[2], "SELECT id FROM t;"), "SELECT 2|I");
        }
        out
    };
    for form in forms {
        let with = observe(true, form);
        let without = observe(false, form);
        assert_eq!(with[..with.len()], without[..without.len()], "{form}");
        assert!(with[2].starts_with("ERR "), "{form}: {with:?}");
    }
}
